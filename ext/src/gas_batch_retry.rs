use super::{BucketKey, Instant};
use std::{collections::BTreeMap, time::Duration};

const FIRST_DELAY: Duration = Duration::from_secs(1);
const MAX_DELAY: Duration = Duration::from_secs(60);

#[derive(Clone, Copy)]
pub(super) enum RetryKey<'a> {
    Batch(&'a str),
    Legacy(&'a str),
    Bucket(&'a BucketKey),
}

pub(super) struct Retry {
    pub(super) attempts: u32,
    pub(super) delay: Duration,
    due_at: Instant,
}

#[derive(Default)]
pub(super) struct RetrySchedule {
    pub(super) batches: BTreeMap<String, Retry>,
    pub(super) legacy: BTreeMap<String, Retry>,
    pub(super) buckets: BTreeMap<BucketKey, Retry>,
}

impl RetrySchedule {
    pub(super) fn ready(&self, key: RetryKey<'_>, now: Instant) -> bool {
        let retry = match key {
            RetryKey::Batch(id) => self.batches.get(id),
            RetryKey::Legacy(id) => self.legacy.get(id),
            RetryKey::Bucket(bucket) => self.buckets.get(bucket),
        };
        retry.is_none_or(|retry| retry.due_at <= now)
    }

    pub(super) fn defer(&mut self, key: RetryKey<'_>, now: Instant) -> &Retry {
        let slot = match key {
            RetryKey::Batch(id) => self
                .batches
                .entry(id.to_owned())
                .or_insert_with(|| Retry::new(now)),
            RetryKey::Legacy(id) => self
                .legacy
                .entry(id.to_owned())
                .or_insert_with(|| Retry::new(now)),
            RetryKey::Bucket(bucket) => self
                .buckets
                .entry(bucket.clone())
                .or_insert_with(|| Retry::new(now)),
        };
        slot.attempts = slot.attempts.saturating_add(1);
        slot.delay = (slot.delay * 2).max(FIRST_DELAY).min(MAX_DELAY);
        slot.due_at = now + slot.delay;
        slot
    }

    pub(super) fn remove(&mut self, key: RetryKey<'_>) {
        match key {
            RetryKey::Batch(id) => self.batches.remove(id),
            RetryKey::Legacy(id) => self.legacy.remove(id),
            RetryKey::Bucket(bucket) => self.buckets.remove(bucket),
        };
    }
}

impl Retry {
    fn new(now: Instant) -> Self {
        Self {
            attempts: 0,
            delay: Duration::ZERO,
            due_at: now,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retries_double_to_the_cap_and_only_delay_the_failed_work() {
        let mut retries = RetrySchedule::default();
        let mut now = Instant::now();
        let failed = RetryKey::Batch("failed");
        for (attempt, seconds) in [1, 2, 4, 8, 16, 32, 60, 60].into_iter().enumerate() {
            assert!(retries.ready(failed, now));
            let retry = retries.defer(failed, now);
            assert_eq!(retry.attempts, attempt as u32 + 1);
            assert_eq!(retry.delay, Duration::from_secs(seconds));
            now = retry.due_at;
            assert!(!retries.ready(failed, now - Duration::from_millis(1)));
            assert!(retries.ready(RetryKey::Batch("unrelated"), now - Duration::from_millis(1)));
        }
        retries.remove(failed);
        assert!(retries.ready(failed, now - Duration::from_secs(1)));
    }
}
