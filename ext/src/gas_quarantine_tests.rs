use super::*;
use crate::cashu::{
    fault_db::CrashPoint,
    tests::{fixture_batch, inject_database, reopen_batch},
};
use cdk_common::wallet::{ProofInfo, ReceiveOperationData, WalletSaga};
use std::sync::atomic::Ordering;

fn event(n: u64) -> String {
    format!("{n:064x}")
}

#[tokio::test]
async fn legacy_spent_stamp_batch_quarantine_survives_commit_error_and_restart() {
    let unit = CurrencyUnit::custom("stamp");
    let (mut gas, mint, url, dir, server) = fixture_batch(unit.clone(), 0).await;
    gas.wallet(&url, &unit)
        .unwrap()
        .keysets(KeysetLoadPolicy::Refresh)
        .await
        .unwrap();
    let cfg = BatchConfig {
        enabled: true,
        size: 2,
        max_pending: 2,
        ..Default::default()
    };
    gas.initialize_batch(&cfg).await.unwrap();
    let tokens = [mint.token(&url, 1), mint.token(&url, 1)];
    let members = vec![event(1), event(2)];
    for (id, token) in members.iter().zip(&tokens) {
        gas.enqueue(
            id.clone(),
            parse_token(token, &gas.input_limits).unwrap(),
            1,
            &cfg,
        )
        .await
        .unwrap();
    }
    let batch_id = {
        let mut state = gas.registration.lock().await;
        gas.make_batch(&mut state, members.clone()).await.unwrap()
    };

    // Match the old database shape after recovery discarded the saga. CDK may
    // rebuild a transaction without metadata. Its status alone proves no custody.
    let mut batch = gas.load(&batch_id).await.unwrap().unwrap();
    let expected = [mint.proof(1), mint.proof(1)];
    batch.recovery_attempted = true;
    batch.recovery_outputs = Some(
        expected
            .iter()
            .map(|p| (p.y().unwrap().to_string(), 1))
            .collect(),
    );
    gas.save(&batch).await.unwrap();
    let saga_id = uuid::Uuid::new_v4();
    let tx = Transaction {
        mint_url: url.clone(),
        direction: TransactionDirection::Incoming,
        amount: 2.into(),
        fee: 0.into(),
        unit: unit.clone(),
        ys: gas.original_proofs(&batch).await.unwrap().ys().unwrap(),
        timestamp: 1,
        memo: None,
        metadata: Default::default(),
        quote_id: None,
        payment_request: None,
        payment_proof: None,
        payment_method: None,
        saga_id: Some(saga_id),
        status: TransactionStatus::Completed,
    };
    gas.db.add_transaction(tx.clone()).await.unwrap();

    let external_db =
        cdk_sqlite::WalletSqliteDatabase::new(dir.path().join("external.cdk018.sqlite"))
            .await
            .unwrap();
    let external = WalletBuilder::new()
        .mint_url(url.clone())
        .unit(unit.clone())
        .seed([17; 64])
        .localstore(Arc::new(external_db))
        .without_rate_limiting()
        .build()
        .unwrap();
    gas.batch_tick(&cfg, 1).await.unwrap();
    assert!(!gas.batch_is_quarantined(&batch).await.unwrap());
    external
        .receive(&tokens[0], ReceiveOptions::default())
        .await
        .unwrap();
    gas.batch_tick(&cfg, 2).await.unwrap();
    assert!(!gas.batch_is_quarantined(&batch).await.unwrap());
    external
        .receive(&tokens[1], ReceiveOptions::default())
        .await
        .unwrap();

    mint.mode.store(6, Ordering::SeqCst); // mint checkstate temporarily unavailable
    gas.batch_tick(&cfg, 4).await.unwrap();
    assert!(!gas.batch_is_quarantined(&batch).await.unwrap());
    mint.mode.store(0, Ordering::SeqCst);

    let partial = ProofInfo::new(
        expected[0].clone(),
        url.clone(),
        State::Unspent,
        unit.clone(),
    )
    .unwrap();
    let partial_y = partial.y;
    gas.db.update_proofs(vec![partial], vec![]).await.unwrap();
    gas.batch_tick(&cfg, 8).await.unwrap();
    assert!(!gas.batch_is_quarantined(&batch).await.unwrap());
    gas.db.update_proofs(vec![], vec![partial_y]).await.unwrap();

    let saga = WalletSaga::new(
        saga_id,
        WalletSagaState::Receive(ReceiveSagaState::SwapRequested),
        tx.amount,
        url.clone(),
        unit.clone(),
        OperationData::Receive(ReceiveOperationData {
            token: Some(batch.original.as_ref().unwrap().token.clone()),
            counter_start: None,
            counter_end: None,
            amount: Some(tx.amount),
            blinded_messages: None,
        }),
    );
    gas.db.add_saga(saga).await.unwrap();
    assert!(gas
        .batch_quarantine_evidence(&batch)
        .await
        .unwrap()
        .is_none());
    gas.db.delete_saga(&saga_id).await.unwrap();
    assert_eq!(gas.registration.lock().await.pending.len(), 2);
    assert_eq!(mint.requests.load(Ordering::SeqCst), 2);

    let fault = inject_database(&mut gas, &url, unit.clone(), CrashPoint::AfterQuarantine);
    assert_eq!(gas.batch_tick(&cfg, 16).await.unwrap(), BatchTick::Retry);
    assert!(fault.fired.load(Ordering::SeqCst));
    assert!(!gas.registration.lock().await.ready);
    assert!(gas.batch_is_quarantined(&batch).await.unwrap());
    // The failed write call committed. A fresh admission rebuilds without any
    // more requests for this manifest and still enforces its proof claims.
    assert_eq!(gas.admission_status(&event(1)).await.unwrap(), Some(true));
    assert!(gas.registration.lock().await.pending.is_empty());
    assert!(gas
        .enqueue(
            event(3),
            parse_token(&tokens[0], &gas.input_limits).unwrap(),
            1,
            &cfg
        )
        .await
        .unwrap_err()
        .is::<InvalidTicket>());
    gas.enqueue(
        event(3),
        parse_token(&mint.token(&url, 1), &gas.input_limits).unwrap(),
        1,
        &cfg,
    )
    .await
    .unwrap();
    gas.batch_tick(&cfg, 17).await.unwrap();
    assert!(gas.load(&event(3)).await.unwrap().unwrap().paid);
    assert_eq!(mint.requests.load(Ordering::SeqCst), 3);

    drop(fault);
    drop(gas);
    server.abort();
    let _ = server.await;
    let gas = reopen_batch(&dir, &url, unit).await;
    let disabled = BatchConfig {
        enabled: false,
        ..cfg
    };
    gas.initialize_batch(&disabled).await.unwrap();
    assert!(gas.registration.lock().await.pending.is_empty());
    assert!(gas.registration.lock().await.batches.is_empty());
    assert!(gas.batch_is_quarantined(&batch).await.unwrap());
    assert_eq!(
        gas.db
            .get_transaction(tx.id())
            .await
            .unwrap()
            .unwrap()
            .status,
        TransactionStatus::Completed
    );
    let persisted = gas.load(&batch_id).await.unwrap().unwrap();
    assert_eq!(persisted.recovery_outputs, batch.recovery_outputs);
    assert!(!persisted.paid && persisted.failure.is_none());
    assert!(!gas.reconcile(&batch_id).await.unwrap());
    for id in members {
        assert_eq!(gas.admission_status(&id).await.unwrap(), Some(true));
        let receipt = gas.load(&id).await.unwrap().unwrap();
        assert!(!receipt.paid && receipt.failure.is_none());
        assert_eq!(receipt.batch_id.as_ref(), Some(&batch_id));
        assert!(!gas.reconcile(&id).await.unwrap());
    }
}

#[tokio::test]
async fn receive_with_lost_response_quarantines_only_after_consistent_empty_restore() {
    let unit = CurrencyUnit::custom("stamp");
    let (gas, mint, url, _dir, server) = fixture_batch(unit.clone(), 0).await;
    gas.wallet(&url, &unit)
        .unwrap()
        .keysets(KeysetLoadPolicy::Refresh)
        .await
        .unwrap();
    let cfg = BatchConfig {
        enabled: true,
        size: 2,
        max_pending: 2,
        ..Default::default()
    };
    gas.initialize_batch(&cfg).await.unwrap();
    // The merged receive needs two outputs. An incomplete restore can return
    // one signature without demonstrating custody of the whole batch.
    for amount in [1, 2] {
        gas.enqueue(
            event(amount),
            parse_token(&mint.token(&url, amount), &gas.input_limits).unwrap(),
            1,
            &cfg,
        )
        .await
        .unwrap();
    }
    mint.mode.store(3, Ordering::SeqCst);
    assert_eq!(gas.batch_tick(&cfg, 1).await.unwrap(), BatchTick::Retry);
    let batch_id = gas
        .registration
        .lock()
        .await
        .batches
        .first()
        .unwrap()
        .clone();
    let input = gas.load(&batch_id).await.unwrap().unwrap();
    assert!(!input.paid && input.failure.is_none());
    assert_eq!(mint.swaps.load(Ordering::SeqCst), 1);

    mint.mode.store(11, Ordering::SeqCst); // incomplete restore
    assert_eq!(gas.batch_tick(&cfg, 2).await.unwrap(), BatchTick::Retry);
    let partial = gas.load(&batch_id).await.unwrap().unwrap();
    assert!(!partial.paid && partial.failure.is_none());
    assert!(!gas.batch_is_quarantined(&partial).await.unwrap());
    assert_eq!(gas.db.get_incomplete_sagas().await.unwrap().len(), 1);
    assert_eq!(gas.registration.lock().await.pending.len(), 2);

    mint.mode.store(3, Ordering::SeqCst); // consistent empty restore
    assert_eq!(gas.batch_tick(&cfg, 4).await.unwrap(), BatchTick::Idle);
    let unresolved = gas.load(&batch_id).await.unwrap().unwrap();
    assert!(!unresolved.paid && unresolved.failure.is_none());
    assert!(gas.batch_is_quarantined(&unresolved).await.unwrap());
    assert!(gas.db.get_incomplete_sagas().await.unwrap().is_empty());
    assert!(gas.registration.lock().await.pending.is_empty());
    assert_eq!(mint.swaps.load(Ordering::SeqCst), 1);
    assert_eq!(mint.requests.load(Ordering::SeqCst), 3);
    server.abort();
}

#[tokio::test]
async fn legacy_review_preserves_receipts_and_claims_and_only_skips_marked_events() {
    let unit = CurrencyUnit::custom("stamp");
    let (gas, mint, url, dir, server) = fixture_batch(unit.clone(), 0).await;
    gas.wallet(&url, &unit)
        .unwrap()
        .keysets(KeysetLoadPolicy::Refresh)
        .await
        .unwrap();
    let cfg = BatchConfig {
        enabled: true,
        size: 1,
        ..Default::default()
    };
    let mut originals = Vec::new();
    for n in 1..=7 {
        let mut r = gas
            .original_receipt(
                event(n),
                url.clone(),
                unit.clone(),
                vec![mint.proof(1)],
                1,
                1,
            )
            .unwrap();
        r.recovery_attempted = true;
        r.recovery_outputs = Some(vec![(mint.proof(1).y().unwrap().to_string(), 1)]);
        gas.save(&r).await.unwrap();
        gas.claim_original(&r).await.unwrap();
        if n == 7 {
            continue;
        }
        let raw = gas
            .db
            .kv_read(NS, &gas.scope, &r.event)
            .await
            .unwrap()
            .unwrap();
        let record = serde_json::json!({
            "reason":"spent_inputs_missing_custody",
            "receipt_digest":hash(&[gas.scope.as_bytes(),r.event.as_bytes(),&raw]),
            "observed_at":123
        });
        gas.db
            .kv_write(
                LEGACY_QUARANTINE_NS,
                &gas.scope,
                &r.event,
                &serde_json::to_vec(&record).unwrap(),
            )
            .await
            .unwrap();
        originals.push((r.event.clone(), raw));
    }
    drop(gas);
    let gas = reopen_batch(&dir, &url, unit).await;
    for _ in 0..2 {
        gas.initialize_batch(&cfg).await.unwrap();
        let state = gas.registration.lock().await;
        assert!(state.review_reported);
        assert_eq!(state.legacy, BTreeSet::from([event(7)]));
        assert!(state.pending.is_empty());
    }
    for (id, raw) in originals {
        assert_eq!(gas.admission_status(&id).await.unwrap(), Some(false));
        assert!(!gas.reconcile(&id).await.unwrap());
        assert_eq!(
            gas.db.kv_read(NS, &gas.scope, &id).await.unwrap().unwrap(),
            raw
        );
        let r = gas.load(&id).await.unwrap().unwrap();
        let token = &r.original.as_ref().unwrap().token;
        assert!(gas
            .enqueue(
                event(80),
                parse_token(token, &gas.input_limits).unwrap(),
                1,
                &cfg
            )
            .await
            .unwrap_err()
            .is::<InvalidTicket>());
    }
    assert_eq!(mint.requests.load(Ordering::SeqCst), 0);
    gas.enqueue(
        event(99),
        parse_token(&mint.token(&url, 1), &gas.input_limits).unwrap(),
        1,
        &cfg,
    )
    .await
    .unwrap();
    gas.batch_tick(&cfg, now() + 1).await.unwrap();
    assert!(gas.load(&event(99)).await.unwrap().unwrap().paid);
    assert_eq!(mint.swaps.load(Ordering::SeqCst), 1);
    assert_eq!(gas.registration.lock().await.retries.legacy.len(), 1);
    let marker = gas
        .db
        .kv_read(LEGACY_QUARANTINE_NS, &gas.scope, &event(1))
        .await
        .unwrap()
        .unwrap();
    gas.db
        .kv_write(LEGACY_QUARANTINE_NS, &gas.scope, &event(7), &marker)
        .await
        .unwrap();
    assert!(gas.initialize_batch(&cfg).await.is_err());
    server.abort();
}
