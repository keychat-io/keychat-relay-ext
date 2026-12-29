use super::*;
use futures::{stream, StreamExt};
use std::time::Instant;

const LOAD_SIZE: u64 = 10_000;
const BATCH_SIZE: usize = 50;
const CONCURRENCY: usize = 32;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "10,000-payment SQLite and loopback Stamp mint load test"]
async fn stamp_queue_admits_rebuilds_and_settles_10000() {
    let total_start = Instant::now();
    let unit = CurrencyUnit::custom("stamp");
    let (w, mint, url, dir, server) = fixture(unit.clone(), 0).await;
    let cfg = BatchConfig {
        enabled: true,
        size: BATCH_SIZE,
        max_pending: LOAD_SIZE as usize,
        ..BatchConfig::default()
    };
    w.wallet(&url, &unit)
        .unwrap()
        .keysets(KeysetLoadPolicy::Refresh)
        .await
        .unwrap();
    w.initialize_batch(&cfg).await.unwrap();

    let start = Instant::now();
    {
        let admissions = stream::iter(0..LOAD_SIZE).map(|id| {
            let (w, mint, url, cfg) = (&w, &mint, &url, &cfg);
            async move {
                let ticket = parsed(&mint.token(url, 1));
                (id, w.enqueue(event(id), ticket, 1, cfg).await)
            }
        });
        let mut admissions = admissions.buffer_unordered(CONCURRENCY);
        while let Some((id, result)) = admissions.next().await {
            result.unwrap_or_else(|e| panic!("admission {id} failed: {e:#}"));
        }
    }
    eprintln!(
        "Stamp load admission: {LOAD_SIZE} payments at concurrency {CONCURRENCY} in {:.3}s",
        start.elapsed().as_secs_f64()
    );
    assert_eq!(mint.requests.load(Ordering::SeqCst), 0);
    assert_eq!(
        w.registration.lock().await.pending.len(),
        LOAD_SIZE as usize
    );

    let start = Instant::now();
    let overflow_event = event(LOAD_SIZE);
    let overflow = mint.token(&url, 1);
    let replay_event = event(0);
    let original = w.load(&replay_event).await.unwrap().unwrap();
    let error = w
        .enqueue(overflow_event.clone(), parsed(&overflow), 1, &cfg)
        .await
        .unwrap_err();
    assert!(error.is::<QueueFull>());
    assert!(w.load(&overflow_event).await.unwrap().is_none());
    w.enqueue(replay_event.clone(), parsed(&mint.token(&url, 1)), 1, &cfg)
        .await
        .unwrap();
    let replay = w.load(&replay_event).await.unwrap().unwrap();
    assert_eq!(replay.input_ys, original.input_ys);
    assert_eq!(replay.queued_at, original.queued_at);
    eprintln!(
        "Stamp load full queue and replay: {:.3}s",
        start.elapsed().as_secs_f64()
    );

    let start = Instant::now();
    drop(w);
    let w = reopen(&dir, &url, unit.clone()).await;
    w.initialize_batch(&cfg).await.unwrap();
    assert_eq!(
        w.registration.lock().await.pending.len(),
        LOAD_SIZE as usize
    );
    assert_eq!(w.admission_status(&replay_event).await.unwrap(), Some(true));
    let error = w
        .enqueue(overflow_event.clone(), parsed(&overflow), 1, &cfg)
        .await
        .unwrap_err();
    assert!(error.is::<QueueFull>());
    assert_eq!(mint.requests.load(Ordering::SeqCst), 0);
    eprintln!(
        "Stamp load SQLite reopen and queue rebuild: {:.3}s",
        start.elapsed().as_secs_f64()
    );

    let start = Instant::now();
    let worker = w.start_batch_worker(cfg.clone());
    tokio::time::timeout(Duration::from_secs(180), async {
        while !w.registration.lock().await.pending.is_empty() {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("Stamp settlement did not drain the queue within 180 seconds");
    let batch_count = LOAD_SIZE as usize / BATCH_SIZE;
    assert_eq!(mint.requests.load(Ordering::SeqCst), batch_count);
    assert_eq!(mint.swaps.load(Ordering::SeqCst), batch_count);
    assert!(w.registration.lock().await.batches.is_empty());
    assert!(w.db.get_incomplete_sagas().await.unwrap().is_empty());
    eprintln!(
        "Stamp load settlement: {batch_count} swaps of {BATCH_SIZE} payments in {:.3}s",
        start.elapsed().as_secs_f64()
    );

    let start = Instant::now();
    let mut members_by_tx = BTreeMap::<String, BTreeSet<String>>::new();
    for id in 0..LOAD_SIZE {
        let receipt = w.load(&event(id)).await.unwrap().unwrap();
        assert!(
            receipt.paid && receipt.failure.is_none() && receipt.batch_id.is_some(),
            "payment {id}"
        );
        assert_eq!(receipt.input_ys.len(), 1);
        assert!(members_by_tx
            .entry(receipt.transaction_id.unwrap())
            .or_default()
            .insert(receipt.input_ys[0].clone()));
    }
    assert_eq!(members_by_tx.len(), batch_count);
    let txs =
        w.db.list_transactions(Some(url.clone()), None, None)
            .await
            .unwrap();
    assert_eq!(txs.len(), batch_count);
    let mut settled_ys = BTreeSet::new();
    for tx in txs {
        assert_eq!(tx.status, TransactionStatus::Completed);
        assert_eq!(tx.direction, TransactionDirection::Incoming);
        assert_eq!(tx.unit, unit);
        assert_eq!(u64::from(tx.amount), BATCH_SIZE as u64);
        assert_eq!(tx.ys.len(), BATCH_SIZE);
        let ys: BTreeSet<_> = tx.ys.iter().map(ToString::to_string).collect();
        assert_eq!(members_by_tx.remove(&tx.id().to_string()), Some(ys.clone()));
        assert!(ys.into_iter().all(|y| settled_ys.insert(y)));
    }
    assert_eq!(settled_ys.len(), LOAD_SIZE as usize);
    assert!(members_by_tx.is_empty());
    assert_eq!(
        w.db.get_balance(Some(url.clone()), Some(unit), Some(vec![State::Unspent]))
            .await
            .unwrap(),
        LOAD_SIZE
    );
    eprintln!(
        "Stamp load persisted receipt and custody verification: {:.3}s",
        start.elapsed().as_secs_f64()
    );

    worker.abort();
    assert!(worker.await.unwrap_err().is_cancelled());
    w.enqueue(overflow_event.clone(), parsed(&overflow), 1, &cfg)
        .await
        .unwrap();
    assert!(w.load(&overflow_event).await.unwrap().is_some());
    assert_eq!(w.registration.lock().await.pending.len(), 1);
    assert_eq!(mint.requests.load(Ordering::SeqCst), batch_count);
    eprintln!(
        "Stamp load completed in {:.3}s",
        total_start.elapsed().as_secs_f64()
    );
    server.abort();
}
