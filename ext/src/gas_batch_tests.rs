use super::*;
use crate::cashu::tests::{
    fixture_batch as fixture, inject_database, reopen_batch as reopen, test_wallet,
};
use std::sync::atomic::Ordering;

fn config(size: usize) -> BatchConfig {
    BatchConfig {
        enabled: true,
        size,
        max_wait_seconds: 30,
        ..Default::default()
    }
}
fn event(n: u64) -> String {
    format!("{n:064x}")
}
fn parsed(token: &str) -> ParsedToken {
    parse_token(token, &InputLimits::default()).unwrap()
}
async fn warm(w: &CashuWallet, url: &MintUrl, unit: &CurrencyUnit) {
    w.wallet(url, unit)
        .unwrap()
        .keysets(KeysetLoadPolicy::Refresh)
        .await
        .unwrap();
    w.initialize_batch(&config(10)).await.unwrap();
}

async fn add_wallet(w: &mut Arc<CashuWallet>, url: &MintUrl, unit: CurrencyUnit) {
    let transport = batch_transport::BatchMintTransport::new(Duration::from_secs(10));
    let wallet = test_wallet(&w.db, url, unit.clone(), [42; 64], Some(transport.clone()));
    let key = bucket_key(url, &unit);
    let service = Arc::get_mut(w).unwrap();
    service.wallets.insert(key.clone(), wallet);
    service.batch_mint_transports.insert(key, transport);
    w.wallet(url, &unit)
        .unwrap()
        .keysets(KeysetLoadPolicy::Refresh)
        .await
        .unwrap();
}
async fn wait_for(mut predicate: impl AsyncFnMut() -> bool) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !predicate().await {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn scheduler_wakes_on_tenth_unique_event_one_real_merged_swap() {
    let (w, m, url, _dir, server) = fixture(CurrencyUnit::Sat, 0).await;
    warm(&w, &url, &CurrencyUnit::Sat).await;
    let cfg = config(10);
    let worker = w.start_batch_worker(cfg.clone());
    for i in 0..9 {
        w.enqueue(event(i), parsed(&m.token(&url, 1)), 1, &cfg)
            .await
            .unwrap();
    }
    for _ in 0..10 {
        w.enqueue(event(0), parsed(&m.token(&url, 1)), 1, &cfg)
            .await
            .unwrap();
    }
    tokio::time::sleep(Duration::from_millis(40)).await;
    assert_eq!(m.requests.load(Ordering::SeqCst), 0);
    w.enqueue(event(9), parsed(&m.token(&url, 1)), 1, &cfg)
        .await
        .unwrap();
    wait_for(async || w.load(&event(9)).await.unwrap().unwrap().paid).await;
    assert_eq!(m.swaps.load(Ordering::SeqCst), 1);
    let txs = w.db.list_transactions(None, None, None).await.unwrap();
    assert_eq!(txs.len(), 1);
    assert_eq!(txs[0].ys.len(), 10);
    worker.abort();
    server.abort();
}

#[tokio::test]
async fn worker_rebuilds_registration_after_a_scheduler_panic() {
    let (w, m, url, _dir, server) = fixture(CurrencyUnit::Sat, 0).await;
    warm(&w, &url, &CurrencyUnit::Sat).await;
    let cfg = config(1);
    w.enqueue(event(1), parsed(&m.token(&url, 1)), 1, &cfg)
        .await
        .unwrap();
    {
        // The invalid bucket panics before a swap. Only a rebuild restores the
        // real admission to the runnable index.
        let mut state = w.registration.lock().await;
        state.pending.runnable.clear();
        state
            .pending
            .waiting
            .insert((0, ("missing bucket".into(), "sat".into())));
    }
    let worker = w.start_batch_worker(cfg);
    wait_for(async || w.load(&event(1)).await.unwrap().unwrap().paid).await;
    assert_eq!(m.swaps.load(Ordering::SeqCst), 1);
    assert!(w.registration.lock().await.pending.is_empty());
    assert!(!worker.is_finished());
    worker.abort();
    server.abort();
}

#[tokio::test]
async fn tail_flush_29_not_30_yes_replay_keeps_age_across_restart() {
    let (w, m, url, dir, server) = fixture(CurrencyUnit::Sat, 0).await;
    warm(&w, &url, &CurrencyUnit::Sat).await;
    let cfg = config(10);
    for i in 0..9 {
        w.enqueue_at(event(i), parsed(&m.token(&url, 1)), 1, &cfg, 100)
            .await
            .unwrap();
    }
    w.enqueue_at(event(0), parsed(&m.token(&url, 1)), 1, &cfg, 120)
        .await
        .unwrap();
    w.batch_tick(&cfg, 129).await.unwrap();
    assert_eq!(m.requests.load(Ordering::SeqCst), 0);
    drop(w);
    let w = reopen(&dir, &url, CurrencyUnit::Sat).await;
    w.initialize_batch(&cfg).await.unwrap();
    assert_eq!(
        w.load(&event(0)).await.unwrap().unwrap().queued_at,
        Some(100)
    );
    w.batch_tick(&cfg, 130).await.unwrap();
    assert!(w.load(&event(0)).await.unwrap().unwrap().paid);
    assert_eq!(m.swaps.load(Ordering::SeqCst), 1);
    server.abort();
}

#[tokio::test]
async fn stalled_swap_does_not_delay_new_or_replayed_local_admissions_and_bounds_inflight() {
    let (w, m, url, _dir, server) = fixture(CurrencyUnit::Sat, 0).await;
    warm(&w, &url, &CurrencyUnit::Sat).await;
    let cfg = BatchConfig {
        max_pending: 2,
        ..config(1)
    };
    m.mode.store(8, Ordering::SeqCst);
    w.enqueue(event(1), parsed(&m.token(&url, 1)), 1, &cfg)
        .await
        .unwrap();
    let worker = w.start_batch_worker(cfg.clone());
    wait_for(async || m.requests.load(Ordering::SeqCst) == 1).await;
    tokio::time::timeout(
        Duration::from_millis(500),
        w.start_batch_worker(cfg.clone()),
    )
    .await
    .expect("duplicate worker failed to exit promptly")
    .unwrap();
    tokio::time::timeout(Duration::from_millis(500), async {
        assert_eq!(w.admission_status(&event(1)).await.unwrap(), Some(true));
        w.enqueue(event(1), parsed(&m.token(&url, 1)), 1, &cfg)
            .await
            .unwrap();
        w.enqueue(event(2), parsed(&m.token(&url, 1)), 1, &cfg)
            .await
            .unwrap();
    })
    .await
    .expect("admission waited for network gate");
    assert!(w
        .enqueue(event(3), parsed(&m.token(&url, 1)), 1, &cfg)
        .await
        .is_err());
    assert_eq!(m.requests.load(Ordering::SeqCst), 1);
    m.mode.store(0, Ordering::SeqCst);
    m.release_swap.notify_one();
    wait_for(async || w.load(&event(2)).await.unwrap().unwrap().paid).await;
    assert_eq!(m.swaps.load(Ordering::SeqCst), 2);
    worker.abort();
    server.abort();
}

#[tokio::test]
async fn unknown_keyset_is_retryable_and_canonical_claim_race_has_one_winner() {
    let (w, m, url, _dir, server) = fixture(CurrencyUnit::Sat, 0).await;
    let cfg = config(10);
    assert!(w
        .enqueue(event(1), parsed(&m.token(&url, 1)), 1, &cfg)
        .await
        .is_err());
    assert!(w.load(&event(1)).await.unwrap().is_none());
    assert_eq!(m.requests.load(Ordering::SeqCst), 0);
    warm(&w, &url, &CurrencyUnit::Sat).await;
    let token = m.token(&url, 1);
    let a = parsed(&token).token.to_v3_string();
    let (a, b) = tokio::join!(
        w.enqueue(event(1), parsed(&a), 1, &cfg),
        w.enqueue(event(2), parsed(&token), 1, &cfg)
    );
    assert_ne!(a.is_ok(), b.is_ok());
    assert_eq!(w.registration.lock().await.pending.len(), 1);
    server.abort();
}

#[tokio::test]
async fn partial_admission_manifest_receive_and_finalization_recover_once() {
    use super::super::fault_db::CrashPoint::*;
    for unit in [CurrencyUnit::Sat, CurrencyUnit::custom("stamp")] {
        for point in [
            Intent,
            FirstClaim,
            AfterManifest,
            AfterAssignment,
            AfterSaga,
            AfterPendingTx,
            AfterOutputs,
            AfterCompletedTx,
            BeforePaid,
            BeforeMemberPaid,
        ] {
            let (mut w, m, url, dir, server) = fixture(unit.clone(), 0).await;
            warm(&w, &url, &unit).await;
            let cfg = config(2);
            let admission_fault = matches!(point, Intent | FirstClaim);
            let fault = if admission_fault {
                Some(inject_database(&mut w, &url, unit.clone(), point))
            } else {
                None
            };
            let original = m.token(&url, 1);
            let result = w
                .enqueue_at(event(1), parsed(&original), 1, &cfg, 100)
                .await;
            if admission_fault {
                assert!(result.is_err());
            } else {
                result.unwrap();
            }
            if !admission_fault {
                w.enqueue_at(event(2), parsed(&m.token(&url, 1)), 1, &cfg, 100)
                    .await
                    .unwrap();
            }
            let fault = fault.unwrap_or_else(|| inject_database(&mut w, &url, unit.clone(), point));
            if !admission_fault {
                let _ = w.batch_tick(&cfg, 130).await;
            }
            assert!(fault.fired.load(Ordering::SeqCst));
            drop(fault);
            drop(w);
            let w = reopen(&dir, &url, unit.clone()).await;
            w.initialize_batch(&cfg).await.unwrap();
            assert_eq!(w.admission_status(&event(1)).await.unwrap(), Some(true));
            assert!(w
                .enqueue(event(3), parsed(&original), 1, &cfg)
                .await
                .is_err());
            w.batch_tick(&cfg, 130).await.unwrap();
            assert!(w.load(&event(1)).await.unwrap().unwrap().paid);
            assert_eq!(m.swaps.load(Ordering::SeqCst), 1);
            drop(w);
            let w = reopen(&dir, &url, unit.clone()).await;
            w.initialize_batch(&cfg).await.unwrap();
            w.batch_tick(&cfg, 1000).await.unwrap();
            assert_eq!(m.swaps.load(Ordering::SeqCst), 1);
            server.abort();
        }
    }
}

#[tokio::test]
async fn lost_batch_response_recovers_fixed_original_without_second_swap() {
    for mode in [1, 3] {
        let (w, m, url, _dir, server) = fixture(CurrencyUnit::Sat, 0).await;
        warm(&w, &url, &CurrencyUnit::Sat).await;
        let cfg = config(2);
        m.mode.store(mode, Ordering::SeqCst);
        for i in 0..2 {
            w.enqueue_at(event(i), parsed(&m.token(&url, 1)), 1, &cfg, 100)
                .await
                .unwrap();
        }
        assert_eq!(w.batch_tick(&cfg, 100).await.unwrap(), BatchTick::Retry);
        assert_eq!(m.swaps.load(Ordering::SeqCst), 1);
        for i in 2..4 {
            w.enqueue_at(event(i), parsed(&m.token(&url, 1)), 1, &cfg, 100)
                .await
                .unwrap();
        }
        m.mode.store(4, Ordering::SeqCst);
        assert_eq!(w.batch_tick(&cfg, 101).await.unwrap(), BatchTick::Drain);
        assert!(!w.load(&event(0)).await.unwrap().unwrap().paid);
        assert!(w.load(&event(2)).await.unwrap().unwrap().batch_id.is_none());
        m.mode.store(0, Ordering::SeqCst);
        assert_eq!(w.batch_tick(&cfg, 102).await.unwrap(), BatchTick::Retry);
        assert!(w.load(&event(2)).await.unwrap().unwrap().paid);
        assert!(!w.load(&event(0)).await.unwrap().unwrap().paid);
        m.mode.store(mode, Ordering::SeqCst);
        w.batch_tick(&cfg, 103).await.unwrap();
        assert_eq!(w.load(&event(0)).await.unwrap().unwrap().paid, mode == 1);
        assert_eq!(w.admission_status(&event(0)).await.unwrap(), Some(true));
        assert_eq!(m.swaps.load(Ordering::SeqCst), 2);
        server.abort();
    }
}

#[tokio::test]
async fn bounded_same_mint_operations_recover_only_their_own_saga() {
    let unit = CurrencyUnit::custom("stamp");
    let (wallet, mint, url, _dir, server) = fixture(unit.clone(), 0).await;
    warm(&wallet, &url, &unit).await;
    let cfg = config(1);
    let cap = MAX_ACTIVE_GAS_RECEIVES;
    let mut paused_inputs = Vec::new();
    for id in 0..=cap as u64 {
        wallet
            .enqueue_at(event(id), parsed(&mint.token(&url, 1)), 1, &cfg, 100)
            .await
            .unwrap();
        let receipt = wallet.load(&event(id)).await.unwrap().unwrap();
        paused_inputs.push(receipt.input_ys[0].clone());
    }
    mint.set_pending_checkstate(paused_inputs.iter().take(cap).cloned());
    mint.mode.store(1, Ordering::SeqCst);
    for _ in 0..cap {
        wallet.batch_tick(&cfg, 100).await.unwrap();
    }
    mint.mode.store(0, Ordering::SeqCst);
    assert_eq!(
        wallet.batch_tick(&cfg, 100).await.unwrap(),
        BatchTick::Retry
    );
    let initial_sagas = wallet.db.get_incomplete_sagas().await.unwrap();
    assert_eq!(initial_sagas.len(), cap);
    assert_eq!(mint.requests.load(Ordering::SeqCst), cap);
    assert!(wallet
        .load(&event(cap as u64))
        .await
        .unwrap()
        .unwrap()
        .batch_id
        .is_none());

    let recovered_batch = wallet
        .load(&event(0))
        .await
        .unwrap()
        .unwrap()
        .batch_id
        .unwrap();
    let mut unaffected = BTreeSet::new();
    for saga in initial_sagas {
        let owner = wallet.gas_saga_owner(&saga).await.unwrap().unwrap();
        if owner.event != recovered_batch {
            unaffected.insert(saga.id);
        }
    }
    assert_eq!(unaffected.len(), cap - 1);

    mint.set_pending_checkstate(paused_inputs.iter().skip(1).take(cap - 1).cloned());
    for _ in 0..=cap {
        wallet.batch_tick(&cfg, 101).await.unwrap();
    }
    assert!(wallet.load(&event(0)).await.unwrap().unwrap().paid);
    assert!(wallet.load(&event(cap as u64)).await.unwrap().unwrap().paid);
    for id in 1..cap as u64 {
        let receipt = wallet.load(&event(id)).await.unwrap().unwrap();
        assert!(!receipt.paid && receipt.failure.is_none());
    }
    assert_eq!(
        wallet
            .db
            .get_incomplete_sagas()
            .await
            .unwrap()
            .iter()
            .map(|saga| saga.id)
            .collect::<BTreeSet<_>>(),
        unaffected
    );
    assert_eq!(mint.requests.load(Ordering::SeqCst), cap + 2);
    assert_eq!(mint.swaps.load(Ordering::SeqCst), cap + 1);
    assert_eq!(
        wallet
            .db
            .get_balance(Some(url), Some(unit), Some(vec![State::Unspent]))
            .await
            .unwrap(),
        2
    );
    server.abort();
}

#[tokio::test]
async fn definitively_bad_member_is_isolated_without_replacing_or_losing_good_payment() {
    let (w, m, url, _dir, server) = fixture(CurrencyUnit::Sat, 0).await;
    warm(&w, &url, &CurrencyUnit::Sat).await;
    let cfg = config(2);
    let mut bad = m.proof(1);
    bad.c = m.proof(1).c;
    let bad = Token::new(url.clone(), vec![bad], None, CurrencyUnit::Sat).to_string();
    w.enqueue(event(1), parsed(&bad), 1, &cfg).await.unwrap();
    w.enqueue(event(2), parsed(&m.token(&url, 1)), 1, &cfg)
        .await
        .unwrap();
    w.batch_tick(&cfg, now()).await.unwrap();
    let bad = w.load(&event(1)).await.unwrap().unwrap();
    let good = w.load(&event(2)).await.unwrap().unwrap();
    assert!(bad.failure.is_some() && !bad.paid);
    assert!(good.paid);
    assert_eq!(m.swaps.load(Ordering::SeqCst), 1);
    assert_eq!(m.requests.load(Ordering::SeqCst), 3);
    assert_eq!(w.admission_status(&event(1)).await.unwrap(), Some(true));
    w.enqueue(event(1), parsed(&m.token(&url, 1)), 1, &cfg)
        .await
        .unwrap();
    w.batch_tick(&cfg, now() + 100).await.unwrap();
    assert_eq!(m.requests.load(Ordering::SeqCst), 3);
    server.abort();
}

#[tokio::test]
async fn mode_switch_and_legacy_receipts_preserve_original_semantics() {
    let (w, m, url, _dir, server) = fixture(CurrencyUnit::Sat, 0).await;
    warm(&w, &url, &CurrencyUnit::Sat).await;
    w.pay(event(0), parsed(&m.token(&url, 1)), 1, 3000)
        .await
        .unwrap();
    assert_eq!(w.admission_status(&event(0)).await.unwrap(), Some(true));
    m.mode.store(4, Ordering::SeqCst);
    assert!(w
        .pay(event(1), parsed(&m.token(&url, 1)), 1, 3000)
        .await
        .is_err());
    assert_eq!(w.admission_status(&event(1)).await.unwrap(), Some(false));
    assert!(w
        .enqueue(event(1), parsed(&m.token(&url, 1)), 1, &config(10))
        .await
        .is_err());
    w.enqueue(event(2), parsed(&m.token(&url, 1)), 1, &config(10))
        .await
        .unwrap();
    assert!(w.initialize_batch(&BatchConfig::default()).await.is_err());
    assert_eq!(w.admission_status(&event(2)).await.unwrap(), Some(true));
    server.abort();
}
#[tokio::test]
async fn singleton_rejection_finishes_and_disabling_after_fallback_is_safe() {
    let (w, m, url, dir, server) = fixture(CurrencyUnit::Sat, 0).await;
    warm(&w, &url, &CurrencyUnit::Sat).await;
    let cfg = config(1);
    let mut bad = m.proof(1);
    bad.c = m.proof(1).c;
    let bad = Token::new(url.clone(), vec![bad], None, CurrencyUnit::Sat).to_string();
    w.enqueue(event(1), parsed(&bad), 1, &cfg).await.unwrap();
    w.batch_tick(&cfg, now()).await.unwrap();
    assert!(w.load(&event(1)).await.unwrap().unwrap().failure.is_some());
    assert_eq!(m.requests.load(Ordering::SeqCst), 2);
    drop(w);
    let w = reopen(&dir, &url, CurrencyUnit::Sat).await;
    w.initialize_batch(&BatchConfig::default()).await.unwrap();
    assert_eq!(w.admission_status(&event(1)).await.unwrap(), Some(true));
    w.batch_tick(&cfg, now()).await.unwrap();
    assert_eq!(m.requests.load(Ordering::SeqCst), 2);
    server.abort();
}

#[tokio::test]
async fn definitive_local_preparation_failure_does_not_poison_good_members() {
    let (w, m, url, _dir, server) = fixture(CurrencyUnit::Sat, 0).await;
    warm(&w, &url, &CurrencyUnit::Sat).await;
    let cfg = config(2);
    let mut bad = m.proof(1);
    bad.dleq = Some(cdk::nuts::ProofDleq::new(
        cdk::nuts::SecretKey::generate(),
        cdk::nuts::SecretKey::generate(),
        cdk::nuts::SecretKey::generate(),
    ));
    let bad = Token::new(url.clone(), vec![bad], None, CurrencyUnit::Sat).to_string();
    w.enqueue(event(1), parsed(&bad), 1, &cfg).await.unwrap();
    w.enqueue(event(2), parsed(&m.token(&url, 1)), 1, &cfg)
        .await
        .unwrap();
    w.batch_tick(&cfg, now()).await.unwrap();
    assert!(w.load(&event(1)).await.unwrap().unwrap().failure.is_some());
    assert!(w.load(&event(2)).await.unwrap().unwrap().paid);
    assert_eq!(m.requests.load(Ordering::SeqCst), 1);
    assert_eq!(m.swaps.load(Ordering::SeqCst), 1);
    server.abort();
}

#[tokio::test]
async fn unknown_metadata_refresh_runs_in_worker_then_retry_admits() {
    let (w, m, url, _dir, server) = fixture(CurrencyUnit::Sat, 0).await;
    let cfg = config(10);
    let token = m.token(&url, 1);
    assert!(w.enqueue(event(1), parsed(&token), 1, &cfg).await.is_err());
    let worker = w.start_batch_worker(cfg.clone());
    wait_for(async || w.db.get_mint_keysets(url.clone()).await.unwrap().is_some()).await;
    w.enqueue(event(1), parsed(&token), 1, &cfg).await.unwrap();
    assert_eq!(m.requests.load(Ordering::SeqCst), 0);
    worker.abort();
    server.abort();
}

#[tokio::test]
async fn mint_unit_buckets_do_not_share_threshold_and_net_fee_is_per_input() {
    let (mut w, m, url, _dir, server) = fixture(CurrencyUnit::Sat, 0).await;
    let (_other, m2, url2, _dir2, server2) = fixture(CurrencyUnit::Sat, 0).await;
    let (_stamp, m3, url3, _dir3, server3) = fixture(CurrencyUnit::custom("stamp"), 1000).await;
    for (url, unit) in [
        (&url2, CurrencyUnit::Sat),
        (&url3, CurrencyUnit::custom("stamp")),
    ] {
        add_wallet(&mut w, url, unit).await;
    }
    warm(&w, &url, &CurrencyUnit::Sat).await;
    let cfg = config(10);
    for i in 0..9 {
        w.enqueue_at(event(i), parsed(&m.token(&url, 1)), 1, &cfg, 100)
            .await
            .unwrap();
    }
    w.enqueue_at(event(20), parsed(&m2.token(&url2, 1)), 1, &cfg, 100)
        .await
        .unwrap();
    w.enqueue_at(event(30), parsed(&m3.token(&url3, 2)), 1, &cfg, 100)
        .await
        .unwrap();
    w.batch_tick(&cfg, 129).await.unwrap();
    assert_eq!(
        m.requests.load(Ordering::SeqCst)
            + m2.requests.load(Ordering::SeqCst)
            + m3.requests.load(Ordering::SeqCst),
        0
    );
    w.enqueue_at(event(9), parsed(&m.token(&url, 1)), 1, &cfg, 100)
        .await
        .unwrap();
    w.batch_tick(&cfg, 129).await.unwrap();
    assert_eq!(m.swaps.load(Ordering::SeqCst), 1);
    assert_eq!(
        m2.swaps.load(Ordering::SeqCst) + m3.swaps.load(Ordering::SeqCst),
        0
    );
    assert_eq!(w.batch_tick(&cfg, 130).await.unwrap(), BatchTick::Drain);
    assert_eq!(w.batch_tick(&cfg, 130).await.unwrap(), BatchTick::Idle);
    assert_eq!(m2.swaps.load(Ordering::SeqCst), 1);
    assert_eq!(m3.swaps.load(Ordering::SeqCst), 1);
    let transactions =
        w.db.list_transactions(Some(url3), None, None)
            .await
            .unwrap();
    assert_eq!(u64::from(transactions[0].amount), 1);
    server.abort();
    server2.abort();
    server3.abort();
}

#[tokio::test]
async fn aggregate_bounds_flush_smaller_groups_without_hiding_multiple_swaps() {
    let (mut w, m, url, _dir, server) = fixture(CurrencyUnit::Sat, 0).await;
    Arc::get_mut(&mut w).unwrap().input_limits.max_amount = 3;
    warm(&w, &url, &CurrencyUnit::Sat).await;
    let cfg = config(10);
    for i in 0..10 {
        w.enqueue_at(event(i), parsed(&m.token(&url, 1)), 1, &cfg, 100)
            .await
            .unwrap();
    }
    w.batch_tick(&cfg, 100).await.unwrap();
    assert_eq!(m.swaps.load(Ordering::SeqCst), 1);
    // Remaining seven haven't reached the ten-event threshold or age.
    assert_eq!(w.batch_tick(&cfg, 130).await.unwrap(), BatchTick::Drain);
    assert_eq!(w.batch_tick(&cfg, 130).await.unwrap(), BatchTick::Drain);
    assert_eq!(w.batch_tick(&cfg, 130).await.unwrap(), BatchTick::Idle);
    assert_eq!(m.swaps.load(Ordering::SeqCst), 4);
    for tx in w.db.list_transactions(None, None, None).await.unwrap() {
        assert!(u64::from(tx.amount) <= 3);
    }
    server.abort();
}

#[test]
fn pressure_uses_exact_thresholds_and_rounds_up_for_small_queues() {
    use QueuePressure::*;
    for (pending, expected) in [
        (4_999, Normal),
        (5_000, Half),
        (7_999, Half),
        (8_000, High),
        (9_499, High),
        (9_500, Critical),
        (9_999, Critical),
        (10_000, Full),
        (12_000, Full),
    ] {
        assert_eq!(QueuePressure::at(pending, 10_000), expected);
    }
    assert_eq!(QueuePressure::at(4, 9), Normal);
    assert_eq!(QueuePressure::at(5, 9), Half);
    assert_eq!(QueuePressure::at(7, 9), Half);
    assert_eq!(QueuePressure::at(8, 9), High);
    assert_eq!(QueuePressure::at(9, 9), Full);
}

#[tokio::test]
async fn half_pressure_flushes_early_and_overload_epoch_resets_only_after_draining() {
    let (w, m, url, _dir, server) = fixture(CurrencyUnit::Sat, 0).await;
    warm(&w, &url, &CurrencyUnit::Sat).await;
    let cfg = BatchConfig {
        max_pending: 10,
        ..config(10)
    };
    let key = bucket_key(&url, &CurrencyUnit::Sat);
    for i in 0..4 {
        w.enqueue_at(event(i), parsed(&m.token(&url, 1)), 1, &cfg, 100)
            .await
            .unwrap();
    }
    assert_eq!(w.batch_tick(&cfg, 100).await.unwrap(), BatchTick::Idle);
    assert_eq!(m.swaps.load(Ordering::SeqCst), 0);
    w.enqueue_at(event(4), parsed(&m.token(&url, 1)), 1, &cfg, 100)
        .await
        .unwrap();
    assert_eq!(w.batch_tick(&cfg, 100).await.unwrap(), BatchTick::Idle);
    assert_eq!(m.swaps.load(Ordering::SeqCst), 1);

    let mut previous_epoch = 0;
    for offset in [10, 30] {
        for i in 0..10 {
            w.enqueue_checked(
                event(offset + i),
                parsed(&m.token(&url, 1)),
                1,
                &cfg,
                100,
                |pressure, epoch| {
                    assert_eq!(pressure, QueuePressure::at(i as usize, 10));
                    if i < 8 {
                        assert_eq!(epoch, 0);
                    } else if i == 8 {
                        assert!(epoch > previous_epoch);
                        previous_epoch = epoch;
                    } else {
                        assert_eq!(epoch, previous_epoch);
                    }
                    Ok(())
                },
            )
            .await
            .unwrap();
        }
        let state = w.registration.lock().await;
        assert_eq!(
            state.pending.pressure(&key, 10),
            (QueuePressure::Full, previous_epoch)
        );
        drop(state);
        w.enqueue_with_admission(event(offset), parsed(&m.token(&url, 1)), 1, &cfg, |_, _| {
            panic!("full-queue replay must bypass the source gate")
        })
        .await
        .unwrap();
        let error = w
            .enqueue_with_admission(event(50), parsed(&m.token(&url, 1)), 1, &cfg, |_, _| {
                panic!("full queue must reject before checking the source gate")
            })
            .await
            .unwrap_err();
        assert!(error.is::<QueueFull>());
        w.batch_tick(&cfg, 100).await.unwrap();
        assert!(w.registration.lock().await.pending.is_empty());
    }
    assert_eq!(m.swaps.load(Ordering::SeqCst), 3);
    server.abort();
}

#[tokio::test]
async fn an_unbuildable_group_rotates_behind_another_mint() {
    let (mut w, m, url, _dir, server) = fixture(CurrencyUnit::Sat, 0).await;
    let (_other, other_mint, other_url, _other_dir, other_server) =
        fixture(CurrencyUnit::Sat, 0).await;
    add_wallet(&mut w, &other_url, CurrencyUnit::Sat).await;
    warm(&w, &url, &CurrencyUnit::Sat).await;
    let cfg = config(2);
    for i in 0..2 {
        w.enqueue_at(event(i), parsed(&m.token(&url, 2)), 1, &cfg, 100)
            .await
            .unwrap();
    }
    for i in 2..4 {
        w.enqueue_at(
            event(i),
            parsed(&other_mint.token(&other_url, 1)),
            1,
            &cfg,
            100,
        )
        .await
        .unwrap();
    }
    // Simulate tighter input limits after these earlier admissions.
    Arc::get_mut(&mut w).unwrap().input_limits.max_amount = 1;
    assert_eq!(w.batch_tick(&cfg, 100).await.unwrap(), BatchTick::Drain);
    assert_eq!(m.requests.load(Ordering::SeqCst), 0);
    w.batch_tick(&cfg, 100).await.unwrap();
    assert!(w.load(&event(2)).await.unwrap().unwrap().paid);
    assert_eq!(other_mint.swaps.load(Ordering::SeqCst), 1);
    server.abort();
    other_server.abort();
}

#[tokio::test]
async fn a_cached_but_rotated_keyset_still_requests_metadata_refresh() {
    let (w, current, url, _dir, server) = fixture(CurrencyUnit::Sat, 0).await;
    let (other, _stale, old_url, _other_dir, other_server) = fixture(CurrencyUnit::Sat, 0).await;
    warm(&other, &old_url, &CurrencyUnit::Sat).await;
    let stale_metadata = other.db.get_mint_keysets(old_url).await.unwrap().unwrap();
    w.db.add_mint(url.clone(), None).await.unwrap();
    w.db.add_mint_keysets(url.clone(), stale_metadata)
        .await
        .unwrap();

    let cfg = config(10);
    let token = current.token(&url, 1);
    let error = w
        .enqueue(event(1), parsed(&token), 1, &cfg)
        .await
        .unwrap_err();
    assert!(!error.is::<InvalidTicket>());
    assert!(w
        .registration
        .lock()
        .await
        .refresh
        .contains(&bucket_key(&url, &CurrencyUnit::Sat)));
    w.batch_tick(&cfg, 100).await.unwrap();
    w.enqueue(event(1), parsed(&token), 1, &cfg).await.unwrap();
    assert_eq!(current.requests.load(Ordering::SeqCst), 0);
    server.abort();
    other_server.abort();
}

#[path = "gas_batch_load_tests.rs"]
mod load;

#[tokio::test]
async fn transient_proxy_responses_retry_the_same_stamp_batch_across_restart() {
    let unit = CurrencyUnit::custom("stamp");
    for status in [422, 429, 503] {
        let (wallet, mint, url, dir, server) = fixture(unit.clone(), 0).await;
        warm(&wallet, &url, &unit).await;
        let cfg = config(2);
        for id in 1..=2 {
            wallet
                .enqueue(event(id), parsed(&mint.token(&url, 1)), 1, &cfg)
                .await
                .unwrap();
        }
        mint.set_swap_reply(status, "temporary upstream error");
        wallet.batch_tick(&cfg, 100).await.unwrap();
        let original = wallet.db.get_incomplete_sagas().await.unwrap().remove(0);
        let tx_id = TransactionId::from_saga_id(original.id);
        for tick in [100, 101, 102] {
            wallet.batch_tick(&cfg, tick).await.unwrap();
        }
        assert_eq!(mint.requests.load(Ordering::SeqCst), 2);
        assert_eq!(wallet.db.get_incomplete_sagas().await.unwrap(), [original]);
        assert_eq!(wallet.registration.lock().await.pending.len(), 2);
        assert_eq!(
            wallet
                .db
                .get_transaction(tx_id)
                .await
                .unwrap()
                .unwrap()
                .status,
            TransactionStatus::Pending
        );
        drop(wallet);

        mint.clear_swap_reply();
        let wallet = reopen(&dir, &url, unit.clone()).await;
        wallet.initialize_batch(&cfg).await.unwrap();
        wallet.batch_tick(&cfg, 103).await.unwrap();
        for id in 1..=2 {
            let receipt = wallet.load(&event(id)).await.unwrap().unwrap();
            assert!(receipt.paid && receipt.failure.is_none());
            assert_eq!(receipt.transaction_id, Some(tx_id.to_string()));
        }
        assert!(wallet.db.get_incomplete_sagas().await.unwrap().is_empty());
        assert!(wallet.registration.lock().await.pending.is_empty());
        assert_eq!(mint.swaps.load(Ordering::SeqCst), 1);
        assert_eq!(mint.requests.load(Ordering::SeqCst), 3);
        server.abort();
    }
}
