//! Gas-only durable admission and one bounded settlement scheduler.
use super::*;
use crate::config::BatchConfig;
use futures::FutureExt;
use std::{
    collections::{BTreeSet, HashMap},
    fmt,
    ops::Bound::{Excluded, Unbounded},
    panic::AssertUnwindSafe,
};
use tokio::time::Instant;

#[path = "gas_batch_health.rs"]
mod health;
pub(super) use health::BatchHealth;

#[path = "gas_quarantine.rs"]
mod quarantine;
pub(super) const QUARANTINE_NS: &str = "keychat-gas-quarantine-v1";
pub(super) const LEGACY_QUARANTINE_NS: &str = "keychat-gas-legacy-quarantine-v1";

#[path = "gas_batch_retry.rs"]
mod retry;
use retry::{RetryKey, RetrySchedule};

type BucketKey = (String, String);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum QueuePressure {
    Normal,
    Half,
    High,
    Critical,
    Full,
}

impl QueuePressure {
    fn at(pending: usize, capacity: usize) -> Self {
        let (pending, capacity) = (pending as u128, capacity as u128);
        if pending >= capacity {
            Self::Full
        } else if pending * 100 >= capacity * 95 {
            Self::Critical
        } else if pending * 100 >= capacity * 80 {
            Self::High
        } else if pending * 2 >= capacity {
            Self::Half
        } else {
            Self::Normal
        }
    }

    fn threshold(self) -> u8 {
        match self {
            Self::Normal => 0,
            Self::Half => 50,
            Self::High => 80,
            Self::Critical => 95,
            Self::Full => 100,
        }
    }
}

#[derive(Debug)]
pub struct QueueFull;

impl fmt::Display for QueueFull {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("pending payment queue is full")
    }
}

impl std::error::Error for QueueFull {}

#[derive(Clone, Copy, PartialEq, Eq)]
struct BatchSchedule {
    size: usize,
    capacity: usize,
}

#[derive(Clone, Copy)]
enum BucketSchedule {
    Waiting(u64), // age of the oldest unassigned event
    Runnable { order: u64, aged: bool },
}

#[derive(Default)]
struct PendingBucket {
    pending: usize,
    unassigned: BTreeSet<(u64, String)>,
    schedule: Option<BucketSchedule>,
    overload_epoch: u64,
}

// The original tokens and proof lists remain durable. Only one group of full
// receipts is loaded for assignment, irrespective of the size of the backlog.
struct PendingReceipt {
    bucket: BucketKey,
    at: u64,
    assigned: bool,
    proof_count: usize,
    token_bytes: usize,
    amount: u64,
}

#[derive(Default)]
struct PendingQueue {
    receipts: BTreeMap<String, PendingReceipt>,
    buckets: BTreeMap<BucketKey, PendingBucket>,
    waiting: BTreeSet<(u64, BucketKey)>,
    runnable: BTreeSet<(u64, BucketKey)>,
    schedule: Option<BatchSchedule>,
    ready_sequence: u64,
    overload_sequence: u64,
}

fn bucket_key(mint: &MintUrl, unit: &CurrencyUnit) -> BucketKey {
    (mint.to_string(), unit.to_string())
}

impl PendingQueue {
    fn len(&self) -> usize {
        self.receipts.len()
    }

    fn is_empty(&self) -> bool {
        self.receipts.is_empty()
    }

    fn pressure(&self, key: &BucketKey, capacity: usize) -> (QueuePressure, u64) {
        let (pending, epoch) = self
            .buckets
            .get(key)
            .map_or((0, 0), |bucket| (bucket.pending, bucket.overload_epoch));
        (QueuePressure::at(pending, capacity), epoch)
    }

    fn configure(&mut self, config: &BatchConfig) {
        let schedule = BatchSchedule {
            size: config.size,
            capacity: config.max_pending,
        };
        if self.schedule != Some(schedule) {
            self.schedule = Some(schedule);
            let keys: Vec<_> = self.buckets.keys().cloned().collect();
            for key in keys {
                self.reschedule(&key, false);
            }
        }
    }

    fn reschedule(&mut self, key: &BucketKey, rotate: bool) {
        let Some(schedule) = self.schedule else {
            return;
        };
        let bucket = self.buckets.get_mut(key).unwrap();
        let pressure = QueuePressure::at(bucket.pending, schedule.capacity);
        if pressure < QueuePressure::High {
            bucket.overload_epoch = 0;
        } else if bucket.overload_epoch == 0 {
            self.overload_sequence += 1;
            bucket.overload_epoch = self.overload_sequence;
        }
        let old = bucket.schedule.take();
        match old {
            Some(BucketSchedule::Waiting(at)) => self.waiting.remove(&(at, key.clone())),
            Some(BucketSchedule::Runnable { order, .. }) => {
                self.runnable.remove(&(order, key.clone()))
            }
            None => false,
        };
        let Some((at, _)) = bucket.unassigned.first() else {
            return;
        };
        let aged = !rotate && matches!(old, Some(BucketSchedule::Runnable { aged: true, .. }));
        if aged || bucket.unassigned.len() >= schedule.size || pressure >= QueuePressure::Half {
            let order = match old {
                Some(BucketSchedule::Runnable { order, .. }) if !rotate => order,
                _ => {
                    self.ready_sequence += 1;
                    self.ready_sequence
                }
            };
            bucket.schedule = Some(BucketSchedule::Runnable { order, aged });
            self.runnable.insert((order, key.clone()));
        } else {
            bucket.schedule = Some(BucketSchedule::Waiting(*at));
            self.waiting.insert((*at, key.clone()));
        }
    }

    fn insert(&mut self, receipt: &Receipt) {
        let key = bucket_key(&receipt.mint, &receipt.unit);
        let bucket = self.buckets.entry(key.clone()).or_default();
        let at = receipt.queued_at.unwrap();
        bucket.pending += 1;
        if receipt.batch_id.is_none() {
            bucket.unassigned.insert((at, receipt.event.clone()));
        }
        self.receipts.insert(
            receipt.event.clone(),
            PendingReceipt {
                bucket: key.clone(),
                at,
                assigned: receipt.batch_id.is_some(),
                proof_count: receipt.input_ys.len(),
                token_bytes: receipt.original.as_ref().map_or(0, |r| r.token.len()),
                amount: receipt.amount,
            },
        );
        self.reschedule(&key, false);
    }

    fn assign(&mut self, id: &str) {
        let Some(receipt) = self.receipts.get_mut(id) else {
            return;
        };
        receipt.assigned = true;
        self.buckets
            .get_mut(&receipt.bucket)
            .unwrap()
            .unassigned
            .remove(&(receipt.at, id.to_owned()));
    }

    fn remove(&mut self, id: &str) {
        let Some(receipt) = self.receipts.remove(id) else {
            return;
        };
        let key = receipt.bucket;
        let bucket = self.buckets.get_mut(&key).unwrap();
        bucket.pending -= 1;
        if !receipt.assigned {
            bucket.unassigned.remove(&(receipt.at, id.to_owned()));
        }
        let empty = bucket.pending == 0;
        self.reschedule(&key, false);
        if empty {
            self.buckets.remove(&key);
        }
    }

    fn has_runnable(&self, at: u64, wait: u64, eligible: impl Fn(&BucketKey) -> bool) -> bool {
        self.runnable.iter().any(|(_, key)| eligible(key))
            || self
                .waiting
                .iter()
                .take_while(|(oldest, _)| at.saturating_sub(*oldest) >= wait)
                .any(|(_, key)| eligible(key))
    }

    fn bucket_runnable(&self, key: &BucketKey) -> bool {
        matches!(
            self.buckets.get(key).and_then(|bucket| bucket.schedule),
            Some(BucketSchedule::Runnable { .. })
        )
    }

    fn next_bucket(
        &mut self,
        at: u64,
        wait: u64,
        eligible: impl Fn(&BucketKey) -> bool,
    ) -> Option<BucketKey> {
        // Promote a due tail ahead of future turns for hot buckets. Promoting
        // one per tick bounds lock time even with many configured mint/units.
        let due_tail = self
            .waiting
            .iter()
            .take_while(|(oldest, _)| at.saturating_sub(*oldest) >= wait)
            .find(|(_, key)| eligible(key))
            .cloned();
        if let Some((oldest, key)) = due_tail {
            self.waiting.remove(&(oldest, key.clone()));
            self.ready_sequence += 1;
            self.buckets.get_mut(&key).unwrap().schedule = Some(BucketSchedule::Runnable {
                order: self.ready_sequence,
                aged: true,
            });
            self.runnable.insert((self.ready_sequence, key));
        }
        let (order, key) = self.runnable.iter().find(|(_, key)| eligible(key))?.clone();
        self.runnable.remove(&(order, key.clone()));
        let bucket = self.buckets.get_mut(&key).unwrap();
        let aged = matches!(
            bucket.schedule,
            Some(BucketSchedule::Runnable { aged: true, .. })
        );
        // Rotate before any fallible work so an invalid oldest group cannot
        // hold up an otherwise ready mint or unit on the following tick.
        self.ready_sequence += 1;
        bucket.schedule = Some(BucketSchedule::Runnable {
            order: self.ready_sequence,
            aged,
        });
        self.runnable.insert((self.ready_sequence, key.clone()));
        Some(key)
    }

    fn report_pressure(&self, key: &BucketKey, previous: QueuePressure, at: u64) {
        let capacity = self.schedule.unwrap().capacity;
        let Some(bucket) = self.buckets.get(key) else {
            return;
        };
        let pressure = QueuePressure::at(bucket.pending, capacity);
        if pressure > previous {
            let mint_bucket = hash(&[key.0.as_bytes()]);
            warn!(
                mint_bucket = %&mint_bucket[..12],
                unit = %key.1,
                threshold_percent = pressure.threshold(),
                pending = bucket.pending,
                assigned = bucket.pending - bucket.unassigned.len(),
                max_pending = capacity,
                oldest_unassigned_seconds = bucket.unassigned.first().map_or(0, |(t, _)| at.saturating_sub(*t)),
                "gas queue pressure threshold reached"
            );
        }
    }
}

#[derive(Default)]
pub(super) struct Registration {
    ready: bool,
    // Only unfinished admissions/manifests are indexed. History stays on disk.
    pending: PendingQueue,
    batches: BTreeSet<String>,
    review_reported: bool,
    last_batch: Option<String>,
    last_legacy: Option<String>,
    prefer_existing: bool,
    last_maintenance_at: Option<u64>,
    legacy: BTreeSet<String>,
    refresh: BTreeSet<BucketKey>,
    retries: RetrySchedule,
}

#[derive(Debug, PartialEq, Eq)]
enum BatchTick {
    Idle,
    Drain,
    Retry,
}

#[derive(Default)]
struct SagaWork {
    active: bool,
    may_start: bool,
    batches: BTreeSet<String>,
    legacy: BTreeSet<String>,
}

impl Registration {
    fn next_batch(&self, work: &SagaWork, at: Instant) -> Option<String> {
        next_key(&self.batches, self.last_batch.as_deref(), |id| {
            (work.may_start || work.batches.contains(id))
                && self.retries.ready(RetryKey::Batch(id), at)
        })
    }

    fn after_tick(
        &self,
        config: &BatchConfig,
        at: u64,
        instant: Instant,
        work: &SagaWork,
    ) -> BatchTick {
        if !self.ready {
            return BatchTick::Retry;
        }
        let ready_bucket = work.may_start
            && self
                .pending
                .has_runnable(at, config.max_wait_seconds, |bucket| {
                    self.retries.ready(RetryKey::Bucket(bucket), instant)
                });
        if ready_bucket || self.next_batch(work, instant).is_some() {
            BatchTick::Drain
        } else if work.active || !self.batches.is_empty() {
            BatchTick::Retry
        } else {
            BatchTick::Idle
        }
    }
}

fn next_key(
    keys: &BTreeSet<String>,
    previous: Option<&str>,
    eligible: impl Fn(&str) -> bool,
) -> Option<String> {
    previous
        .and_then(|id| {
            keys.range::<str, _>((Excluded(id), Unbounded))
                .find(|key| eligible(key))
        })
        .or_else(|| keys.iter().find(|key| eligible(key)))
        .cloned()
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

impl CashuWallet {
    /// One local reconstruction before serving; also used after a failed KV write.
    async fn rebuild_registration(&self, state: &mut Registration) -> anyhow::Result<()> {
        state.ready = false;
        let mut pending = PendingQueue {
            schedule: state.pending.schedule,
            overload_sequence: state.pending.overload_sequence,
            ..PendingQueue::default()
        };
        let mut manifests = Vec::new();
        let mut assignments = BTreeSet::new();
        let mut legacy = BTreeSet::new();
        let mut isolated: HashSet<_> = self
            .db
            .kv_list(LEGACY_QUARANTINE_NS, &self.scope)
            .await?
            .into_iter()
            .collect();
        let legacy_review = isolated.len();
        for event in self.db.kv_list(NS, &self.scope).await? {
            let r = self
                .load(&event)
                .await?
                .ok_or_else(|| anyhow!("missing receipt"))?;
            if isolated.remove(&event) {
                ensure!(
                    self.legacy_is_quarantined(&r).await?,
                    "missing legacy quarantine record"
                );
                self.claim_original(&r).await?;
                continue;
            }
            if r.members.is_some() {
                manifests.push(event);
                continue;
            }
            // Receipt-first ordering recovers a crash before any/all claims.
            self.claim_original(&r).await?;
            if r.queued_at.is_some() && !r.paid && r.failure.is_none() {
                pending.insert(&r);
            } else if r.queued_at.is_none() && !r.paid {
                legacy.insert(event.clone());
            }
            if r.batch_id.is_some() {
                assignments.insert(event);
            }
        }
        ensure!(isolated.is_empty(), "missing quarantined legacy receipt");
        // The manifest is authoritative if assignment stopped halfway through.
        let mut ownership = BTreeSet::new();
        let mut repairs = Vec::new();
        let mut batches = BTreeSet::new();
        let mut quarantine_ids: HashSet<_> = self
            .db
            .kv_list(QUARANTINE_NS, &self.scope)
            .await?
            .into_iter()
            .collect();
        let quarantined = quarantine_ids.len();
        let mut batch_members = 0usize;
        for id in manifests {
            let r = self
                .load(&id)
                .await?
                .ok_or_else(|| anyhow!("missing batch"))?;
            self.validate_batch(&r).await?;
            let is_quarantined = quarantine_ids.remove(&id);
            if is_quarantined {
                ensure!(
                    self.batch_is_quarantined(&r).await?,
                    "missing batch quarantine record"
                );
            }
            let members = r.members.as_ref().unwrap();
            if is_quarantined {
                batch_members += members.len();
            }
            for member in members {
                ensure!(
                    ownership.insert(member.clone()),
                    "event in multiple batches"
                );
                if !assignments.remove(member) {
                    repairs.push((member.clone(), id.clone()));
                }
                if is_quarantined {
                    pending.remove(member);
                }
            }
            if !is_quarantined
                && (members.iter().any(|id| pending.receipts.contains_key(id))
                    || (!r.paid
                        && r.failure.is_none()
                        && self.mixed_resolution_pending(&r).await?))
            {
                batches.insert(id);
            }
        }
        ensure!(assignments.is_empty(), "missing batch manifest");
        ensure!(
            quarantine_ids.is_empty(),
            "missing quarantined batch manifest"
        );
        drop(ownership);
        for (member, batch) in repairs {
            let mut r = self
                .load(&member)
                .await?
                .ok_or_else(|| anyhow!("missing member"))?;
            r.batch_id = Some(batch);
            self.save(&r).await?;
            if pending.receipts.contains_key(&member) {
                pending.assign(&member);
                pending.reschedule(&bucket_key(&r.mint, &r.unit), true);
            }
        }
        if let Some(schedule) = pending.schedule {
            for (key, bucket) in &mut pending.buckets {
                let (_, previous_epoch) = state.pending.pressure(key, schedule.capacity);
                if bucket.overload_epoch != 0 && previous_epoch != 0 {
                    bucket.overload_epoch = previous_epoch;
                }
            }
            for key in pending.buckets.keys() {
                let (previous, _) = state.pending.pressure(key, schedule.capacity);
                pending.report_pressure(key, previous, now());
            }
        }
        state.pending = pending;
        state.batches = batches;
        state.legacy = legacy;
        state
            .retries
            .batches
            .retain(|id, _| state.batches.contains(id));
        state
            .retries
            .legacy
            .retain(|id, _| state.legacy.contains(id));
        state
            .retries
            .buckets
            .retain(|bucket, _| state.pending.buckets.contains_key(bucket));
        if !state.review_reported && legacy_review + batch_members > 0 {
            info!(
                quarantined,
                batch_members,
                legacy_review,
                total = legacy_review + batch_members,
                "gas quarantined receipts at startup"
            );
            state.review_reported = true;
        }
        state.ready = true;
        self.batch_health.set_pending(state.pending.len());
        Ok(())
    }

    pub async fn initialize_batch(&self, config: &BatchConfig) -> anyhow::Result<()> {
        let mut state = self.registration.lock().await;
        state.pending.configure(config);
        self.rebuild_registration(&mut state).await?;
        ensure!(
            config.enabled || (state.pending.is_empty() && state.batches.is_empty()),
            "batching cannot be disabled while asynchronous collection is outstanding"
        );
        Ok(())
    }

    /// Pending async receipts replay their original permit; legacy intents do not.
    pub async fn admission_status(&self, event: &str) -> anyhow::Result<Option<bool>> {
        let mut state = self.registration.lock().await;
        if !state.ready {
            self.rebuild_registration(&mut state).await?;
        }
        Ok(self
            .load(event)
            .await?
            .map(|r| r.paid || r.queued_at.is_some()))
    }

    async fn cached_proofs(&self, parsed: &ParsedToken) -> anyhow::Result<Proofs> {
        self.wallet(&parsed.mint, &parsed.unit)?;
        let keysets = self
            .db
            .get_mint_keysets(parsed.mint.clone())
            .await?
            .ok_or(KeysetUnavailable)?;
        let proofs = parsed
            .token
            .proofs(&keysets)
            .map_err(|_| KeysetUnavailable)?;
        for proof in &proofs {
            let mut matching = keysets
                .iter()
                .filter(|key| key.id == proof.keyset_id)
                .peekable();
            ensure!(matching.peek().is_some(), KeysetUnavailable);
            ensure!(
                matching.any(|key| key.unit == parsed.unit),
                InvalidTicket::Invalid("proof keyset unit mismatch")
            );
        }
        Ok(proofs)
    }

    async fn cached_fee(&self, mint: &MintUrl, proofs: &Proofs) -> anyhow::Result<u64> {
        let keysets = self
            .db
            .get_mint_keysets(mint.clone())
            .await?
            .ok_or(KeysetUnavailable)?;
        let fees: HashMap<_, _> = keysets
            .into_iter()
            .map(|k| (k.id, k.input_fee_ppk))
            .collect();
        Ok(cdk::fees::calculate_fee(&proofs.count_by_keyset(), &fees)?
            .total
            .into())
    }

    pub(super) fn original_receipt(
        &self,
        event: String,
        mint: MintUrl,
        unit: CurrencyUnit,
        proofs: Proofs,
        amount: u64,
        price: u64,
    ) -> anyhow::Result<Receipt> {
        let ys = canonical_ys(&proofs)?;
        let fingerprint = hash(&[mint.to_string().as_bytes(), ys.join(",").as_bytes()]);
        let token = Token::new(mint.clone(), proofs, None, unit.clone()).to_string();
        let mut r = Receipt {
            event,
            fingerprint,
            mint,
            unit,
            input_ys: ys,
            amount,
            price,
            paid: false,
            transaction_id: None,
            recovery_outputs: None,
            original: None,
            recovery_attempted: false,
            queued_at: None,
            batch_id: None,
            members: None,
            failure: None,
        };
        r.original = Some(OriginalReceive {
            scope: self.scope.clone(),
            binding: self.original_binding(&r, &token),
            token,
        });
        Ok(r)
    }

    #[cfg(test)]
    async fn enqueue(
        &self,
        event: String,
        parsed: ParsedToken,
        price: u64,
        config: &BatchConfig,
    ) -> anyhow::Result<()> {
        self.enqueue_with_admission(event, parsed, price, config, |_, _| Ok(()))
            .await
    }

    pub async fn enqueue_with_admission(
        &self,
        event: String,
        parsed: ParsedToken,
        price: u64,
        config: &BatchConfig,
        admission: impl FnOnce(QueuePressure, u64) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        self.enqueue_checked(event, parsed, price, config, now(), admission)
            .await
    }

    #[cfg(test)]
    async fn enqueue_at(
        &self,
        event: String,
        parsed: ParsedToken,
        price: u64,
        config: &BatchConfig,
        accepted_at: u64,
    ) -> anyhow::Result<()> {
        self.enqueue_checked(event, parsed, price, config, accepted_at, |_, _| Ok(()))
            .await
    }

    async fn enqueue_checked(
        &self,
        event: String,
        parsed: ParsedToken,
        price: u64,
        config: &BatchConfig,
        accepted_at: u64,
        admission: impl FnOnce(QueuePressure, u64) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        ensure!(config.enabled, "batching is disabled");
        // Real gas IDs are full 32-byte hex; synthetic receipts cannot collide.
        ensure!(
            event.len() == 64 && event.bytes().all(|b| b.is_ascii_hexdigit()),
            InvalidTicket::Invalid("invalid gas event ID")
        );
        let mut state = self.registration.lock().await;
        state.pending.configure(config);
        if !state.ready {
            self.rebuild_registration(&mut state).await?;
        }
        if let Some(r) = self.load(&event).await? {
            ensure!(r.paid || r.queued_at.is_some(), "legacy payment unresolved");
            return Ok(());
        }
        let bucket = bucket_key(&parsed.mint, &parsed.unit);
        let (pressure, overload_epoch) = state.pending.pressure(&bucket, config.max_pending);
        ensure!(pressure != QueuePressure::Full, QueueFull);
        let proofs = match self.cached_proofs(&parsed).await {
            Ok(proofs) => proofs,
            Err(error) => {
                if !error.is::<InvalidTicket>() && self.wallets.contains_key(&bucket) {
                    state.refresh.insert(bucket);
                    self.batch_wake.notify_one();
                }
                return Err(error);
            }
        };
        let fee = self.cached_fee(&parsed.mint, &proofs).await?;
        ensure!(
            parsed
                .amount
                .checked_sub(fee)
                .is_some_and(|net| net >= price),
            InvalidTicket::InsufficientAmount
        );
        let mut r = self.original_receipt(
            event,
            parsed.mint,
            parsed.unit,
            proofs,
            parsed.amount,
            price,
        )?;
        ensure!(
            r.original.as_ref().unwrap().token.len() <= self.input_limits.max_token_bytes
                && r.input_ys.len() <= self.input_limits.max_proofs
                && r.amount <= self.input_limits.max_amount,
            InvalidTicket::Invalid("canonical admission exceeds input limits")
        );
        for y in &r.input_ys {
            let key = hash(&[r.mint.to_string().as_bytes(), y.as_bytes()]);
            ensure!(
                self.db.kv_read(NS, "proof-claims", &key).await?.is_none(),
                InvalidTicket::AlreadyClaimed
            );
        }
        admission(pressure, overload_epoch)?;
        r.queued_at = Some(accepted_at);
        // A failed write may have committed: force reconstruction before any
        // later registration, including if this future is cancelled mid-write.
        state.ready = false;
        self.save(&r).await?;
        self.claim_original(&r).await?;
        let was_runnable = state.pending.bucket_runnable(&bucket);
        state.pending.insert(&r);
        state.ready = true;
        self.batch_health.set_pending(state.pending.len());
        state
            .pending
            .report_pressure(&bucket, pressure, accepted_at);
        if !was_runnable && state.pending.bucket_runnable(&bucket) {
            self.batch_wake.notify_one();
        }
        debug!(
            accepted = 1,
            pending = state.pending.len(),
            "gas admission accepted"
        );
        Ok(())
    }

    pub(super) async fn validate_batch(&self, batch: &Receipt) -> anyhow::Result<()> {
        let members = batch
            .members
            .as_ref()
            .ok_or_else(|| anyhow!("missing batch members"))?;
        ensure!(
            batch.event.starts_with("gas_batch_") && !members.is_empty(),
            "invalid batch namespace"
        );
        let mut ids = members.clone();
        ids.sort();
        ids.dedup();
        ensure!(ids.len() == members.len(), "duplicate batch members");
        let expected = format!(
            "gas_batch_{}",
            hash(&[
                self.scope.as_bytes(),
                batch.mint.to_string().as_bytes(),
                batch.unit.to_string().as_bytes(),
                ids.join(",").as_bytes()
            ])
        );
        ensure!(batch.event == expected, "batch member binding mismatch");
        let mut ys = Vec::new();
        let mut member_proofs = Vec::new();
        let mut amount = 0u64;
        let mut price = 0u64;
        for id in members {
            let r = self
                .load(id)
                .await?
                .ok_or_else(|| anyhow!("missing batch member"))?;
            ensure!(
                r.queued_at.is_some()
                    && r.members.is_none()
                    && r.mint == batch.mint
                    && r.unit == batch.unit
                    && r.batch_id.as_ref().is_none_or(|b| b == &batch.event),
                "invalid batch member"
            );
            member_proofs.extend(self.original_proofs(&r).await?);
            for y in &r.input_ys {
                let key = hash(&[r.mint.to_string().as_bytes(), y.as_bytes()]);
                ensure!(
                    self.db.kv_read(NS, "proof-claims", &key).await?.as_deref()
                        == Some(id.as_bytes()),
                    "batch proof owner mismatch"
                );
            }
            ys.extend(r.input_ys);
            amount = amount
                .checked_add(r.amount)
                .ok_or_else(|| anyhow!("batch amount overflow"))?;
            price = price
                .checked_add(r.price)
                .ok_or_else(|| anyhow!("batch price overflow"))?;
        }
        ys.sort();
        ensure!(
            ys == batch.input_ys
                && amount == batch.amount
                && price == batch.price
                && amount <= i64::MAX as u64,
            "batch aggregate binding mismatch"
        );
        // Validate the merged original itself, independently of member metadata.
        let batch_proofs = self.original_proofs(batch).await?;
        ensure!(
            batch_proofs.len() == member_proofs.len()
                && batch_proofs.iter().all(|p| member_proofs.contains(p)),
            "batch proofs differ from member originals"
        );
        Ok(())
    }

    async fn make_batch(
        &self,
        state: &mut Registration,
        members: Vec<String>,
    ) -> anyhow::Result<String> {
        let mut receipts = Vec::with_capacity(members.len());
        for id in &members {
            let receipt = self
                .load(id)
                .await?
                .ok_or_else(|| anyhow!("missing admission"))?;
            ensure!(receipt.batch_id.is_none(), "admission already assigned");
            receipts.push(receipt);
        }
        let first = &receipts[0];
        let mint = first.mint.clone();
        let unit = first.unit.clone();
        let key = bucket_key(&mint, &unit);
        let mut proofs = Vec::new();
        let mut amount = 0u64;
        let mut price = 0u64;
        for r in &receipts {
            proofs.extend(self.original_proofs(r).await?);
            amount = amount
                .checked_add(r.amount)
                .ok_or_else(|| anyhow!("batch amount overflow"))?;
            price = price
                .checked_add(r.price)
                .ok_or_else(|| anyhow!("batch price overflow"))?;
        }
        ensure!(
            amount <= i64::MAX as u64,
            "batch amount exceeds SQLite range"
        );
        let fee = self.cached_fee(&mint, &proofs).await?;
        ensure!(
            amount.checked_sub(fee).is_some_and(|net| net >= price),
            "batch net amount insufficient"
        );
        let mut ids = members.clone();
        ids.sort();
        let id = format!(
            "gas_batch_{}",
            hash(&[
                self.scope.as_bytes(),
                mint.to_string().as_bytes(),
                unit.to_string().as_bytes(),
                ids.join(",").as_bytes()
            ])
        );
        let mut batch = self.original_receipt(id.clone(), mint, unit, proofs, amount, price)?;
        batch.members = Some(members);
        state.ready = false;
        // Manifest first; reconstruction finishes assignments before any swap.
        self.save(&batch).await?;
        for mut r in receipts {
            r.batch_id = Some(id.clone());
            self.save(&r).await?;
            state.pending.assign(&r.event);
        }
        state.pending.reschedule(&key, true);
        state.batches.insert(id.clone());
        state.ready = true;
        Ok(id)
    }

    /// Only CDK's durable Failed + compensated operation authorizes fallback.
    /// A network error, spent response, or missing saga by itself never does.
    pub(super) async fn definitively_failed(&self, r: &Receipt) -> anyhow::Result<bool> {
        if r.paid || r.recovery_outputs.is_some() {
            return Ok(false);
        }
        let async_gas = r.members.is_some() || r.queued_at.is_some();
        let matching = if async_gas {
            self.gas_receive_transactions(r).await?
        } else {
            self.related_transactions(r)
                .await?
                .into_iter()
                .filter(|tx| {
                    let mut ys: Vec<_> = tx.ys.iter().map(ToString::to_string).collect();
                    ys.sort();
                    tx.direction == TransactionDirection::Incoming
                        && tx.unit == r.unit
                        && ys == r.input_ys
                })
                .collect()
        };
        let [tx] = matching.as_slice() else {
            return Ok(false);
        };
        if tx.status != TransactionStatus::Failed
            || (async_gas && !self.bound_gas_transaction(r, tx))
            || tx.metadata.get("keychat_event") != Some(&r.event)
            || tx.metadata.get("keychat_scope") != Some(&self.scope)
        {
            return Ok(false);
        }
        self.validate_transaction_binding(r, tx)?;
        let Some(op) = tx.saga_id else {
            return Ok(false);
        };
        if self.db.get_saga(&op).await?.is_some()
            || !self.db.get_reserved_proofs(&op).await?.is_empty()
        {
            return Ok(false);
        }
        let ys = r
            .input_ys
            .iter()
            .map(|y| y.parse())
            .collect::<Result<Vec<_>, _>>()?;
        Ok(self.db.get_proofs_by_ys(ys).await?.is_empty())
    }

    async fn locally_rejected(
        &self,
        r: &Receipt,
        error: Option<&anyhow::Error>,
    ) -> anyhow::Result<bool> {
        let Some(error) = error.and_then(|e| e.downcast_ref::<cdk::Error>()) else {
            return Ok(false);
        };
        // These errors come from checking the original proof or its spending
        // conditions. Metadata and transport failures are retryable.
        if !matches!(
            error,
            cdk::Error::NUT11(_) | cdk::Error::NUT12(_) | cdk::Error::PreimageNotProvided
        ) || r.paid
            || r.recovery_outputs.is_some()
            || r.transaction_id.is_some()
            || !self
                .gas_can_continue_with_sagas(r, &self.db.get_incomplete_sagas().await?, None)
                .await?
        {
            return Ok(false);
        }
        if !self.gas_receive_transactions(r).await?.is_empty() {
            return Ok(false);
        }
        let ys = r
            .input_ys
            .iter()
            .map(|y| y.parse())
            .collect::<Result<Vec<_>, _>>()?;
        Ok(self.db.get_proofs_by_ys(ys).await?.is_empty())
    }

    async fn finalize_batch(
        &self,
        state: &mut Registration,
        batch: &Receipt,
    ) -> anyhow::Result<usize> {
        ensure!(batch.paid, "batch not collected");
        if !state.ready {
            self.rebuild_registration(state).await?;
        }
        state.ready = false;
        // Batch.paid is durable BEFORE members. Partial finalization is resumed.
        for id in batch.members.as_ref().unwrap() {
            let mut r = self
                .load(id)
                .await?
                .ok_or_else(|| anyhow!("missing member"))?;
            let newly_paid = !r.paid;
            r.paid = true;
            r.transaction_id = batch.transaction_id.clone();
            self.save(&r).await?;
            if newly_paid {
                self.batch_health.collected();
            }
            state.pending.remove(id);
            self.batch_health.set_pending(state.pending.len());
        }
        state.batches.remove(&batch.event);
        state.ready = true;
        Ok(state.pending.len())
    }

    async fn resolve_mixed_for_scheduler(&self, receipt: &mut Receipt) -> anyhow::Result<bool> {
        let result = self.resolve_mixed_receive(receipt).await;
        if result.is_err() && self.mixed_resolution_pending(receipt).await.unwrap_or(true) {
            // Child outcomes can be written only once the journal is durable.
            self.registration.lock().await.ready = false;
        }
        result
    }

    async fn settle_batch(&self, mut batch: Receipt) -> anyhow::Result<()> {
        let id = batch.event.clone();
        self.validate_batch(&batch).await?;
        if self.batch_is_quarantined(&batch).await? {
            return Ok(());
        }
        let resolved_mixed = !batch.paid && self.resolve_mixed_for_scheduler(&mut batch).await?;
        if !resolved_mixed && batch.failure.is_none() && !batch.paid {
            // Reconcile also starts a truly unstarted fixed original operation.
            let result = self.reconcile(&id).await;
            batch = self
                .load(&id)
                .await?
                .ok_or_else(|| anyhow!("missing batch"))?;
            let resolved_mixed =
                !batch.paid && self.resolve_mixed_for_scheduler(&mut batch).await?;
            if !resolved_mixed
                && !batch.paid
                && (self.definitively_failed(&batch).await?
                    || self.locally_rejected(&batch, result.as_ref().err()).await?)
            {
                batch.failure =
                    Some("definitively rejected; collecting original members separately".into());
                self.save(&batch).await?;
            } else if !resolved_mixed && !batch.paid {
                ensure!(!result?, "reconciled batch receipt is still unpaid");
                if let Some(record) = self.batch_quarantine_evidence(&batch).await? {
                    let mut state = self.registration.lock().await;
                    if !state.ready {
                        self.rebuild_registration(&mut state).await?;
                    }
                    // Rebuild first if the write is interrupted or may have committed.
                    state.ready = false;
                    self.save_batch_quarantine(&record).await?;
                    for member in batch.members.as_ref().unwrap() {
                        state.pending.remove(member);
                    }
                    state.batches.remove(&id);
                    state.ready = true;
                    self.batch_health.set_pending(state.pending.len());
                    record.alert(&batch, state.pending.len());
                }
                return Ok(());
            }
        }
        if batch.paid {
            let pending = {
                let mut state = self.registration.lock().await;
                self.finalize_batch(&mut state, &batch).await?
            };
            let amount = self
                .matching_transaction(&batch)
                .await?
                .map(|tx| u64::from(tx.amount))
                .unwrap_or(0);
            let mint_bucket = hash(&[batch.mint.to_string().as_bytes()]);
            info!(
                amount,
                mint_bucket = %&mint_bucket[..12],
                unit = %batch.unit,
                collected = batch.members.as_ref().unwrap().len(),
                pending,
                "gas batch collected"
            );
            return Ok(());
        }
        // The resolved failed parent remains immutable. Each child still uses
        // its own original, claims and recovery guards; never a replacement.
        for id in batch.members.as_ref().unwrap() {
            let mut r = self
                .load(id)
                .await?
                .ok_or_else(|| anyhow!("missing member"))?;
            if r.paid || r.failure.is_some() {
                let mut state = self.registration.lock().await;
                state.pending.remove(id);
                self.batch_health.set_pending(state.pending.len());
                continue;
            }
            let result = if self.resolve_mixed_for_scheduler(&mut r).await? {
                Ok(false)
            } else {
                let result = self.reconcile(id).await;
                r = self
                    .load(id)
                    .await?
                    .ok_or_else(|| anyhow!("missing member"))?;
                if !r.paid && r.failure.is_none() {
                    self.resolve_mixed_for_scheduler(&mut r).await?;
                }
                result
            };
            if r.paid {
                self.batch_health.collected();
            }
            if !r.paid
                && r.failure.is_none()
                && (self.definitively_failed(&r).await?
                    || self.locally_rejected(&r, result.as_ref().err()).await?)
            {
                r.failure = Some("original payment definitively rejected".into());
                self.save(&r).await?;
                warn!(failed = 1, "gas accepted payment collection failed");
            } else if !r.paid && r.failure.is_none() {
                ensure!(!result?, "reconciled child receipt is still unpaid");
                let quarantined = self.quarantine_member_without_custody(&mut r).await;
                if quarantined.is_err() && r.failure.is_some() {
                    self.registration.lock().await.ready = false;
                }
                if !quarantined? {
                    // Once started, retry this child on the manifest's next turn.
                    return Ok(());
                }
            }
            if r.paid || r.failure.is_some() {
                let pending = {
                    let mut state = self.registration.lock().await;
                    state.pending.remove(id);
                    self.batch_health.set_pending(state.pending.len());
                    state.pending.len()
                };
                if r.paid {
                    let amount = self
                        .matching_transaction(&r)
                        .await?
                        .map(|tx| u64::from(tx.amount))
                        .unwrap_or(0);
                    let mint_bucket = hash(&[r.mint.to_string().as_bytes()]);
                    info!(collected = 1, amount, mint_bucket = %&mint_bucket[..12], unit = %r.unit, pending, "gas original member collected");
                }
            }
        }
        let mut state = self.registration.lock().await;
        if batch
            .members
            .as_ref()
            .unwrap()
            .iter()
            .all(|id| !state.pending.receipts.contains_key(id))
        {
            state.batches.remove(&batch.event);
        }
        Ok(())
    }

    fn select_members(
        &self,
        pending: &PendingQueue,
        bucket: &BucketKey,
        size: usize,
    ) -> anyhow::Result<Vec<String>> {
        let mut members = Vec::new();
        let mut proof_count = 0usize;
        let mut amount = 0u64;
        let mut bytes = 0usize;
        for (_, id) in pending.buckets[bucket].unassigned.iter().take(size) {
            let member = &pending.receipts[id];
            let next_proofs = proof_count
                .checked_add(member.proof_count)
                .ok_or_else(|| anyhow!("proof count overflow"))?;
            let next_amount = amount
                .checked_add(member.amount)
                .ok_or_else(|| anyhow!("amount overflow"))?;
            let next_bytes = bytes
                .checked_add(member.token_bytes)
                .ok_or_else(|| anyhow!("token bytes overflow"))?;
            if next_proofs > self.input_limits.max_proofs
                || next_amount > self.input_limits.max_amount
                || next_bytes > self.input_limits.max_token_bytes
            {
                break;
            }
            members.push(id.clone());
            proof_count = next_proofs;
            amount = next_amount;
            bytes = next_bytes;
        }
        ensure!(
            !members.is_empty(),
            "admission exceeds aggregate input limits"
        );
        Ok(members)
    }

    // An early saga can be durable before its transaction exists. Its claim
    // and exact proof set can route it to recovery without authorizing new work.
    async fn incomplete_recovery_owner(
        &self,
        saga: &cdk_common::wallet::WalletSaga,
    ) -> anyhow::Result<Option<(String, bool)>> {
        let OperationData::Receive(data) = &saga.data else {
            return Ok(None);
        };
        let Some(token) = &data.token else {
            return Ok(None);
        };
        let keys = self
            .db
            .get_mint_keysets(saga.mint_url.clone())
            .await?
            .unwrap_or_default();
        let ys = canonical_ys(&Token::from_str(token)?.proofs(&keys)?)?;
        let Some(first) = ys.first() else {
            return Ok(None);
        };
        let claim = hash(&[saga.mint_url.to_string().as_bytes(), first.as_bytes()]);
        let Some(owner) = self.db.kv_read(NS, "proof-claims", &claim).await? else {
            return Ok(None);
        };
        let Some(receipt) = self.load(std::str::from_utf8(&owner)?).await? else {
            return Ok(None);
        };
        if saga.mint_url != receipt.mint || saga.unit != receipt.unit {
            return Ok(None);
        }
        if let Some(parent) = receipt.batch_id.as_ref() {
            let batch = self
                .load(parent)
                .await?
                .ok_or_else(|| anyhow!("missing batch"))?;
            if batch.mint == receipt.mint
                && batch.unit == receipt.unit
                && (ys == batch.input_ys || (batch.failure.is_some() && ys == receipt.input_ys))
            {
                return Ok(Some((parent.clone(), true)));
            }
        } else if receipt.queued_at.is_none() && receipt.members.is_none() && ys == receipt.input_ys
        {
            return Ok(Some((receipt.event, false)));
        }
        Ok(None)
    }

    async fn saga_work(&self) -> anyhow::Result<SagaWork> {
        let sagas = self.db.get_incomplete_sagas().await?;
        let mut work = SagaWork {
            active: !sagas.is_empty(),
            may_start: sagas.len() < MAX_ACTIVE_GAS_RECEIVES,
            ..SagaWork::default()
        };
        for saga in &sagas {
            if let Some(owner) = self.gas_saga_owner(saga).await? {
                work.batches.insert(owner.batch_id.unwrap_or(owner.event));
            } else {
                // Legacy and unknown operations retain the existing wallet barrier.
                work.may_start = false;
                match self.incomplete_recovery_owner(saga).await? {
                    Some((id, true)) => {
                        work.batches.insert(id);
                    }
                    Some((id, false)) => {
                        work.legacy.insert(id);
                    }
                    None => {
                        if self
                            .batch_health
                            .warn_retry(health::RetryWarning::UnownedSaga)
                        {
                            warn!("gas collection constrained by an unowned wallet operation");
                        }
                    }
                }
            }
        }
        Ok(work)
    }

    /// One pass materializes at most one new manifest and does all mint work
    /// outside the admission lock. Backoff starts when the attempt finishes.
    async fn settlement_tick(
        &self,
        config: &BatchConfig,
        at: u64,
        clock: impl Fn() -> Instant,
    ) -> anyhow::Result<BatchTick> {
        let _gate = self.gate.lock().await;
        let (refresh, maintenance_due) = {
            let mut state = self.registration.lock().await;
            state.pending.configure(config);
            if !state.ready {
                self.rebuild_registration(&mut state).await?;
            }
            if state.last_maintenance_at == Some(at) {
                (BTreeSet::new(), false)
            } else {
                state.last_maintenance_at = Some(at);
                (std::mem::take(&mut state.refresh), true)
            }
        };
        self.batch_health.progressed();
        for bucket in refresh {
            if let Some(wallet) = self.wallets.get(&bucket) {
                if wallet.keysets(KeysetLoadPolicy::Refresh).await.is_err() {
                    self.registration.lock().await.refresh.insert(bucket);
                }
                self.batch_health.progressed();
            }
        }

        let mut work = self.saga_work().await?;
        let legacy = {
            let mut state = self.registration.lock().await;
            let legacy = next_key(&state.legacy, state.last_legacy.as_deref(), |id| {
                ((!work.active && maintenance_due) || work.legacy.contains(id))
                    && state.retries.ready(RetryKey::Legacy(id), clock())
            });
            if legacy.is_some() {
                state.last_legacy.clone_from(&legacy);
            }
            legacy
        };
        if let Some(id) = legacy {
            let collected = self.reconcile(&id).await.unwrap_or(false);
            let mut state = self.registration.lock().await;
            let key = RetryKey::Legacy(&id);
            if collected {
                state.legacy.remove(&id);
                state.retries.remove(key);
            } else {
                let retry = state.retries.defer(key, clock());
                if self.batch_health.warn_retry(health::RetryWarning::Legacy) {
                    warn!(
                        attempts = retry.attempts,
                        retry_in_seconds = retry.delay.as_secs(),
                        "gas legacy receipt reconciliation unresolved"
                    );
                }
            }
            drop(state);
            work = self.saga_work().await?;
        }

        let id = {
            let mut state = self.registration.lock().await;
            if !state.ready {
                self.rebuild_registration(&mut state).await?;
            }
            let instant = clock();
            let existing = state.next_batch(&work, instant);
            let new_bucket = if !work.may_start || (state.prefer_existing && existing.is_some()) {
                None
            } else {
                let Registration {
                    pending, retries, ..
                } = &mut *state;
                pending.next_bucket(at, config.max_wait_seconds, |bucket| {
                    retries.ready(RetryKey::Bucket(bucket), instant)
                })
            };
            if let Some(bucket) = new_bucket {
                let members = self.select_members(&state.pending, &bucket, config.size);
                let built = match members {
                    Ok(members) => self.make_batch(&mut state, members).await,
                    Err(error) => Err(error),
                };
                let key = RetryKey::Bucket(&bucket);
                match built {
                    Ok(id) => {
                        state.retries.remove(key);
                        state.prefer_existing = true;
                        id
                    }
                    Err(_) => {
                        let retry = state.retries.defer(key, clock());
                        if self
                            .batch_health
                            .warn_retry(health::RetryWarning::Assignment)
                        {
                            let mint_bucket = hash(&[bucket.0.as_bytes()]);
                            warn!(mint_bucket = %&mint_bucket[..12], unit = %bucket.1, attempts = retry.attempts, retry_in_seconds = retry.delay.as_secs(), "gas batch assignment unresolved");
                        }
                        return Ok(state.after_tick(config, at, clock(), &work));
                    }
                }
            } else if let Some(id) = existing {
                state.last_batch = Some(id.clone());
                state.prefer_existing = false;
                id
            } else {
                return Ok(state.after_tick(config, at, clock(), &work));
            }
        };

        self.attempt_batch(config, at, &clock, &work, id).await
    }

    async fn attempt_batch(
        &self,
        config: &BatchConfig,
        at: u64,
        clock: &impl Fn() -> Instant,
        work: &SagaWork,
        id: String,
    ) -> anyhow::Result<BatchTick> {
        self.batch_health.progressed();
        let (result, mint_error) = match self.load(&id).await {
            Ok(Some(batch)) => {
                let transport = self.batch_mint_transport(&batch.mint, &batch.unit);
                if let Some(transport) = transport {
                    transport.take_diagnostic();
                }
                let result = self.settle_batch(batch).await;
                let mint_error = transport.and_then(|transport| transport.take_diagnostic());
                (result, mint_error)
            }
            Ok(None) => (Err(anyhow!("missing batch")), None),
            Err(error) => (Err(error), None),
        };
        let mut state = self.registration.lock().await;
        let key = RetryKey::Batch(&id);
        if state.batches.contains(&id) {
            let retry = state.retries.defer(key, clock());
            if self.batch_health.warn_retry(health::RetryWarning::Batch) {
                let batch_ref = id
                    .strip_prefix("gas_batch_")
                    .and_then(|id| id.get(..12))
                    .unwrap_or("invalid");
                let reason = if mint_error.is_some() {
                    "mint_request"
                } else if result.is_err() {
                    "reconciliation_error"
                } else {
                    "unresolved_receive"
                };
                warn!(batch_ref, attempts = retry.attempts, retry_in_seconds = retry.delay.as_secs(), reason, mint_error = ?mint_error, "gas batch collection unresolved");
            }
        } else {
            state.retries.remove(key);
        }
        if !state.ready || !work.batches.contains(&id) {
            return Ok(state.after_tick(config, at, clock(), work));
        }
        drop(state);
        let updated_work = self.saga_work().await?;
        let state = self.registration.lock().await;
        Ok(state.after_tick(config, at, clock(), &updated_work))
    }

    #[cfg(test)]
    async fn batch_tick(&self, config: &BatchConfig, at: u64) -> anyhow::Result<BatchTick> {
        static ORIGIN: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();
        let instant = *ORIGIN.get_or_init(Instant::now) + Duration::from_secs(at);
        self.settlement_tick(config, at, || instant).await
    }

    pub fn start_batch_worker(
        self: &Arc<Self>,
        config: BatchConfig,
    ) -> tokio::task::JoinHandle<()> {
        let weak = Arc::downgrade(self);
        let health = self.batch_health.clone();
        tokio::spawn(async move {
            let Some(_worker) = health.start(Duration::from_secs(config.max_wait_seconds)) else {
                return;
            };
            let mut prewarm = true;
            loop {
                let Some(this) = weak.upgrade() else {
                    break;
                };
                health.begin_attempt();
                let run = async {
                    // Request prewarm outside admission. Unknown keysets are retryable.
                    if prewarm {
                        this.registration
                            .lock()
                            .await
                            .refresh
                            .extend(this.wallets.keys().cloned());
                        prewarm = false;
                    }
                    this.settlement_tick(&config, now(), Instant::now).await
                };
                let result = AssertUnwindSafe(run).catch_unwind().await;
                let tick = match result {
                    Ok(Ok(tick)) => tick,
                    Ok(Err(_)) => {
                        if health.warn_retry(health::RetryWarning::Scheduler) {
                            warn!("gas batch scheduler requires retry");
                        }
                        BatchTick::Retry
                    }
                    Err(_) => {
                        if health.warn_panic() {
                            tracing::error!(
                                "gas batch worker panicked and will rebuild registration"
                            );
                        }
                        // The failed attempt has released the gate and registration lock.
                        // Durable receipts and sagas must drive the next attempt.
                        this.registration.lock().await.ready = false;
                        prewarm = true;
                        BatchTick::Retry
                    }
                };
                health.finish_attempt();
                if Arc::strong_count(&this) == 1 {
                    break;
                }
                match tick {
                    BatchTick::Drain => tokio::task::yield_now().await,
                    BatchTick::Idle | BatchTick::Retry => {
                        tokio::select! {
                            _ = this.batch_wake.notified() => {},
                            _ = tokio::time::sleep(Duration::from_secs(1)) => {},
                        }
                    }
                }
            }
        })
    }
}

#[cfg(test)]
#[path = "gas_batch_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "gas_quarantine_tests.rs"]
mod quarantine_tests;

#[cfg(test)]
#[path = "gas_mixed_tests.rs"]
mod mixed_tests;
