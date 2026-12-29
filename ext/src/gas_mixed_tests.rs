use super::*;
use crate::cashu::{
    fault_db::CrashPoint,
    mixed::MANUAL_REVIEW,
    tests::{fixture_batch, inject_database, reopen_batch, TestMint},
};
use cdk::nuts::Proof;
use std::sync::atomic::Ordering;

fn config(size: usize) -> BatchConfig {
    BatchConfig {
        enabled: true,
        size,
        ..Default::default()
    }
}

fn event(id: u64) -> String {
    format!("{id:064x}")
}

fn parsed(url: &MintUrl, unit: &CurrencyUnit, proofs: Vec<Proof>) -> ParsedToken {
    parse_token(
        &Token::new(url.clone(), proofs, None, unit.clone()).to_string(),
        &InputLimits::default(),
    )
    .unwrap()
}

async fn prepare(w: &CashuWallet, url: &MintUrl, unit: &CurrencyUnit, config: &BatchConfig) {
    w.wallet(url, unit)
        .unwrap()
        .keysets(KeysetLoadPolicy::Refresh)
        .await
        .unwrap();
    w.initialize_batch(config).await.unwrap();
}

async fn external_spend(
    dir: &tempfile::TempDir,
    url: &MintUrl,
    unit: &CurrencyUnit,
    proofs: Vec<Proof>,
) {
    let db = Arc::new(
        cdk_sqlite::WalletSqliteDatabase::new(dir.path().join("external.cdk018.sqlite"))
            .await
            .unwrap(),
    );
    let external = WalletBuilder::new()
        .mint_url(url.clone())
        .unit(unit.clone())
        .seed([17; 64])
        .localstore(db)
        .without_rate_limiting()
        .build()
        .unwrap();
    external
        .receive(
            &Token::new(url.clone(), proofs, None, unit.clone()).to_string(),
            ReceiveOptions::default(),
        )
        .await
        .unwrap();
}

async fn start_rejected_parent(w: &CashuWallet, ids: Vec<String>) -> String {
    let parent = {
        let mut state = w.registration.lock().await;
        w.make_batch(&mut state, ids).await.unwrap()
    };
    assert!(w.reconcile(&parent).await.is_err());
    assert_eq!(w.db.get_incomplete_sagas().await.unwrap().len(), 1);
    parent
}

#[tokio::test]
async fn spent_minority_and_majority_preserve_admission_collect_eligible_and_drain_next_batch() {
    let unit = CurrencyUnit::custom("stamp");
    for spent_count in [1, 49] {
        let (wallet, mint, url, dir, server) = fixture_batch(unit.clone(), 0).await;
        let config = config(50);
        prepare(&wallet, &url, &unit, &config).await;
        let inputs: Vec<_> = (0..50).map(|_| mint.proof(1)).collect();
        for (offset, proof) in inputs.iter().enumerate() {
            wallet
                .enqueue(
                    event(offset as u64 + 1),
                    parsed(&url, &unit, vec![proof.clone()]),
                    1,
                    &config,
                )
                .await
                .unwrap();
        }
        external_spend(&dir, &url, &unit, inputs[..spent_count].to_vec()).await;
        let parent = start_rejected_parent(&wallet, (1..=50).map(event).collect()).await;
        drop(wallet);
        let wallet = reopen_batch(&dir, &url, unit.clone()).await;
        wallet.initialize_batch(&config).await.unwrap();
        for id in 51..=100 {
            wallet
                .enqueue(
                    event(id),
                    parsed(&url, &unit, vec![mint.proof(1)]),
                    1,
                    &config,
                )
                .await
                .unwrap();
        }
        for _ in 0..5 {
            wallet.batch_tick(&config, now() + 100).await.unwrap();
        }
        assert!(wallet.registration.lock().await.pending.is_empty());
        let parent = wallet.load(&parent).await.unwrap().unwrap();
        assert!(!parent.paid && parent.failure.is_some());
        assert!(wallet.db.get_incomplete_sagas().await.unwrap().is_empty());
        for id in 1..=100 {
            let r = wallet.load(&event(id)).await.unwrap().unwrap();
            assert_eq!(r.paid, id > spent_count as u64, "receipt {id}");
            assert_eq!(
                r.failure.as_deref(),
                (id <= spent_count as u64).then_some(MANUAL_REVIEW)
            );
        }
        assert_eq!(
            wallet.admission_status(&event(1)).await.unwrap(),
            Some(true)
        );
        assert!(wallet
            .enqueue(
                event(101),
                parsed(&url, &unit, vec![inputs[0].clone()]),
                1,
                &config
            )
            .await
            .is_err());
        let expected_swaps = 1 + 50 - spent_count + 1;
        assert_eq!(mint.swaps.load(Ordering::SeqCst), expected_swaps);
        drop(wallet);
        let wallet = reopen_batch(&dir, &url, unit.clone()).await;
        wallet.initialize_batch(&config).await.unwrap();
        wallet.batch_tick(&config, now() + 100).await.unwrap();
        assert_eq!(mint.swaps.load(Ordering::SeqCst), expected_swaps);
        server.abort();
    }
}

async fn two_members(
    wallet: &CashuWallet,
    mint: &TestMint,
    url: &MintUrl,
    unit: &CurrencyUnit,
    config: &BatchConfig,
) -> Proof {
    let spent = mint.proof(1);
    // One spent proof leaves the entire two-proof member in review.
    wallet
        .enqueue(
            event(1),
            parsed(url, unit, vec![spent.clone(), mint.proof(1)]),
            2,
            config,
        )
        .await
        .unwrap();
    wallet
        .enqueue(event(2), parsed(url, unit, vec![mint.proof(1)]), 1, config)
        .await
        .unwrap();
    spent
}

#[tokio::test]
async fn mixed_journal_resumes_each_lost_write_reply_without_collecting_affected_member() {
    let unit = CurrencyUnit::custom("stamp");
    for point in [
        CrashPoint::AfterIsolationJournal,
        CrashPoint::AfterIsolationFailed,
        CrashPoint::AfterIsolationInputs,
        CrashPoint::AfterIsolationSagaDelete,
        CrashPoint::AfterIsolationMemberReview,
    ] {
        let (mut wallet, mint, url, dir, server) = fixture_batch(unit.clone(), 0).await;
        let config = config(2);
        prepare(&wallet, &url, &unit, &config).await;
        let spent = two_members(&wallet, &mint, &url, &unit, &config).await;
        let spent_y = spent.y().unwrap().to_string();
        external_spend(&dir, &url, &unit, vec![spent]).await;
        let parent = start_rejected_parent(&wallet, vec![event(1), event(2)]).await;
        let fault = inject_database(&mut wallet, &url, unit.clone(), point);
        let mut r = wallet.load(&parent).await.unwrap().unwrap();
        assert!(wallet.resolve_mixed_receive(&mut r).await.is_err());
        assert!(fault.fired.load(Ordering::SeqCst));
        drop(wallet);
        let wallet = reopen_batch(&dir, &url, unit.clone()).await;
        wallet.initialize_batch(&config).await.unwrap();
        let clock = Instant::now();
        if matches!(point, CrashPoint::AfterIsolationJournal) {
            mint.set_pending_checkstate([spent_y]);
            wallet
                .settlement_tick(&config, now() + 100, || clock)
                .await
                .unwrap();
            let saga = wallet.db.get_incomplete_sagas().await.unwrap().remove(0);
            assert_eq!(
                wallet.db.get_reserved_proofs(&saga.id).await.unwrap().len(),
                3
            );
            assert_eq!(mint.swaps.load(Ordering::SeqCst), 1);
            mint.set_pending_checkstate([]);
        }
        for attempt in 1..=3 {
            wallet
                .settlement_tick(&config, now() + 100, || {
                    clock + Duration::from_secs(120 * attempt)
                })
                .await
                .unwrap();
        }
        assert!(wallet.db.get_incomplete_sagas().await.unwrap().is_empty());
        let manual = wallet.load(&event(1)).await.unwrap().unwrap();
        assert!(!manual.paid);
        assert_eq!(manual.failure.as_deref(), Some(MANUAL_REVIEW));
        assert!(wallet.load(&event(2)).await.unwrap().unwrap().paid);
        assert!(wallet.registration.lock().await.pending.is_empty());
        assert_eq!(mint.swaps.load(Ordering::SeqCst), 2);
        server.abort();
    }
}

#[tokio::test]
async fn ambiguous_states_and_restore_keep_original_operation_and_reservations() {
    let unit = CurrencyUnit::custom("stamp");
    let (wallet, mint, url, dir, server) = fixture_batch(unit.clone(), 0).await;
    let config = config(2);
    prepare(&wallet, &url, &unit, &config).await;
    let spent = two_members(&wallet, &mint, &url, &unit, &config).await;
    external_spend(&dir, &url, &unit, vec![spent]).await;
    let parent = start_rejected_parent(&wallet, vec![event(1), event(2)]).await;
    let saga = wallet.db.get_incomplete_sagas().await.unwrap().remove(0);
    let unspent = wallet.load(&event(2)).await.unwrap().unwrap().input_ys;
    mint.set_pending_checkstate(unspent);
    let start = Instant::now();
    wallet
        .settlement_tick(&config, now() + 100, || start)
        .await
        .unwrap();
    mint.set_pending_checkstate([]);
    for (attempt, mode) in [(1, 16), (2, 17)] {
        mint.mode.store(mode, Ordering::SeqCst);
        wallet
            .settlement_tick(&config, now() + 100, || {
                start + Duration::from_secs(120 * attempt)
            })
            .await
            .unwrap();
        let r = wallet.load(&parent).await.unwrap().unwrap();
        assert!(!wallet.mixed_resolution_pending(&r).await.unwrap());
    }
    let tx_id = TransactionId::from_saga_id(saga.id);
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
    assert_eq!(
        wallet.db.get_reserved_proofs(&saga.id).await.unwrap().len(),
        3
    );
    assert!(wallet.db.get_saga(&saga.id).await.unwrap().is_some());
    assert_eq!(mint.swaps.load(Ordering::SeqCst), 1);

    mint.mode.store(0, Ordering::SeqCst);
    wallet
        .settlement_tick(&config, now() + 100, || start + Duration::from_secs(360))
        .await
        .unwrap();
    assert_eq!(
        wallet
            .load(&event(1))
            .await
            .unwrap()
            .unwrap()
            .failure
            .as_deref(),
        Some(MANUAL_REVIEW)
    );
    assert!(wallet.load(&event(2)).await.unwrap().unwrap().paid);
    server.abort();
}

#[tokio::test]
async fn compensated_failed_parent_with_saved_outputs_can_fall_back_to_original_members() {
    let unit = CurrencyUnit::custom("stamp");
    let (wallet, mint, url, dir, server) = fixture_batch(unit.clone(), 0).await;
    let config = config(2);
    prepare(&wallet, &url, &unit, &config).await;
    two_members(&wallet, &mint, &url, &unit, &config).await;

    mint.set_swap_reply(503, r#"{"code":11007,"detail":"transient"}"#);
    let parent = start_rejected_parent(&wallet, vec![event(1), event(2)]).await;
    let saga = wallet.db.get_incomplete_sagas().await.unwrap().remove(0);
    mint.set_swap_reply(400, r#"{"code":11007,"detail":"duplicate inputs"}"#);
    assert!(!wallet.reconcile(&parent).await.unwrap());
    assert!(wallet.db.get_incomplete_sagas().await.unwrap().is_empty());
    let tx = wallet
        .db
        .get_transaction(TransactionId::from_saga_id(saga.id))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(tx.status, TransactionStatus::Failed);
    assert!(wallet
        .load(&parent)
        .await
        .unwrap()
        .unwrap()
        .recovery_outputs
        .is_some());
    mint.clear_swap_reply();
    drop(wallet);

    let wallet = reopen_batch(&dir, &url, unit.clone()).await;
    wallet.initialize_batch(&config).await.unwrap();
    wallet.batch_tick(&config, now() + 100).await.unwrap();
    assert!(wallet.load(&event(1)).await.unwrap().unwrap().paid);
    assert!(wallet.load(&event(2)).await.unwrap().unwrap().paid);
    assert_eq!(mint.swaps.load(Ordering::SeqCst), 2);
    server.abort();
}

#[tokio::test]
async fn external_spend_after_parent_failure_isolates_ambiguous_child_and_collects_sibling() {
    let unit = CurrencyUnit::custom("stamp");
    for child_proof_count in [1, 2] {
        let (wallet, mint, url, dir, server) = fixture_batch(unit.clone(), 0).await;
        let config = config(2);
        prepare(&wallet, &url, &unit, &config).await;
        let child_inputs: Vec<_> = (0..child_proof_count).map(|_| mint.proof(1)).collect();
        wallet
            .enqueue(
                event(1),
                parsed(&url, &unit, child_inputs.clone()),
                child_proof_count,
                &config,
            )
            .await
            .unwrap();
        wallet
            .enqueue(
                event(2),
                parsed(&url, &unit, vec![mint.proof(1)]),
                1,
                &config,
            )
            .await
            .unwrap();

        let parent = {
            let mut state = wallet.registration.lock().await;
            wallet
                .make_batch(&mut state, vec![event(1), event(2)])
                .await
                .unwrap()
        };
        mint.set_swap_reply(400, r#"{"code":11007,"detail":"duplicate inputs"}"#);
        assert!(wallet.reconcile(&parent).await.is_err());
        let mut parent = wallet.load(&parent).await.unwrap().unwrap();
        assert!(wallet.definitively_failed(&parent).await.unwrap());
        parent.failure =
            Some("definitively rejected; collecting original members separately".into());
        wallet.save(&parent).await.unwrap();
        mint.clear_swap_reply();
        external_spend(&dir, &url, &unit, vec![child_inputs[0].clone()]).await;
        assert!(wallet.reconcile(&event(1)).await.is_err());
        assert_eq!(wallet.db.get_incomplete_sagas().await.unwrap().len(), 1);
        wallet.batch_tick(&config, now() + 100).await.unwrap();
        let manual = wallet.load(&event(1)).await.unwrap().unwrap();
        assert_eq!(manual.failure.as_deref(), Some(MANUAL_REVIEW));
        assert!(!manual.paid);
        assert!(wallet.load(&event(2)).await.unwrap().unwrap().paid);
        assert!(wallet.db.get_incomplete_sagas().await.unwrap().is_empty());
        assert_eq!(mint.swaps.load(Ordering::SeqCst), 2);
        server.abort();
    }
}

#[tokio::test]
async fn restart_finalizes_parent_when_every_member_already_needs_review() {
    let unit = CurrencyUnit::custom("stamp");
    let (mut wallet, mint, url, dir, server) = fixture_batch(unit.clone(), 0).await;
    let config = config(1);
    prepare(&wallet, &url, &unit, &config).await;
    let spent = mint.proof(1);
    wallet
        .enqueue(
            event(1),
            parsed(&url, &unit, vec![spent.clone(), mint.proof(1)]),
            2,
            &config,
        )
        .await
        .unwrap();
    external_spend(&dir, &url, &unit, vec![spent]).await;
    let parent = start_rejected_parent(&wallet, vec![event(1)]).await;
    let fault = inject_database(
        &mut wallet,
        &url,
        unit.clone(),
        CrashPoint::AfterIsolationMemberReview,
    );
    let mut loaded = wallet.load(&parent).await.unwrap().unwrap();
    assert!(wallet.resolve_mixed_receive(&mut loaded).await.is_err());
    assert!(fault.fired.load(Ordering::SeqCst));
    drop(wallet);

    let wallet = reopen_batch(&dir, &url, unit.clone()).await;
    wallet.initialize_batch(&config).await.unwrap();
    assert!(wallet.registration.lock().await.pending.is_empty());
    assert!(wallet.registration.lock().await.batches.contains(&parent));
    wallet.batch_tick(&config, now() + 100).await.unwrap();
    let parent = wallet.load(&parent).await.unwrap().unwrap();
    assert!(parent.failure.is_some() && !parent.paid);
    assert!(wallet.registration.lock().await.batches.is_empty());
    assert_eq!(mint.swaps.load(Ordering::SeqCst), 1);
    server.abort();
}
