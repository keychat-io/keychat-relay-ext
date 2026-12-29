use std::{
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    time::Duration,
};
use tokio::{task::JoinHandle, time::Instant};

const STALL_AFTER: Duration = Duration::from_secs(60);
const ALERT_INTERVAL: Duration = Duration::from_secs(300);
const RETRY_WARNING_INTERVAL: Duration = Duration::from_secs(60);

#[derive(Default)]
pub(in crate::cashu) struct BatchHealth {
    active: AtomicBool,
    status: parking_lot::Mutex<Status>,
}

#[derive(Default)]
struct Status {
    pending: usize,
    collecting: Option<Watch>,
    attempt: Option<Watch>,
    last_retry_warnings: [Option<Instant>; RetryWarning::Count as usize],
    last_panic_warning: Option<Instant>,
}

#[repr(usize)]
pub(super) enum RetryWarning {
    Batch,
    Assignment,
    Legacy,
    UnownedSaga,
    Scheduler,
    Count,
}

struct Watch {
    since: Instant,
    last_warning: Option<Instant>,
}

impl Watch {
    fn new(at: Instant) -> Self {
        Self {
            since: at,
            last_warning: None,
        }
    }

    fn warning(&mut self, at: Instant, threshold: Duration) -> Option<u64> {
        let age = at.saturating_duration_since(self.since);
        if age >= threshold && warning_due(&mut self.last_warning, at, ALERT_INTERVAL) {
            Some(age.as_secs())
        } else {
            None
        }
    }
}

fn warning_due(last: &mut Option<Instant>, at: Instant, interval: Duration) -> bool {
    if last.is_some_and(|last| at.saturating_duration_since(last) < interval) {
        return false;
    }
    *last = Some(at);
    true
}

impl Status {
    fn set_pending(&mut self, pending: usize, at: Instant) {
        if pending == 0 {
            self.collecting = None;
        } else if self.pending == 0 {
            self.collecting = Some(Watch::new(at));
        }
        if pending < self.pending {
            self.progressed(at);
        }
        self.pending = pending;
    }

    fn collected(&mut self, at: Instant) {
        if let Some(collecting) = self.collecting.as_mut() {
            *collecting = Watch::new(at);
        }
        self.progressed(at);
    }

    fn progressed(&mut self, at: Instant) {
        if let Some(attempt) = self.attempt.as_mut() {
            *attempt = Watch::new(at);
        }
    }
}

pub(super) struct WorkerLease {
    health: Arc<BatchHealth>,
    monitor: JoinHandle<()>,
}

impl Drop for WorkerLease {
    fn drop(&mut self) {
        self.monitor.abort();
        self.health.finish_attempt();
        self.health.active.store(false, Ordering::Release);
    }
}

impl BatchHealth {
    pub(super) fn start(self: &Arc<Self>, max_wait: Duration) -> Option<WorkerLease> {
        self.active
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()?;
        let health = self.clone();
        let monitor = tokio::spawn(async move { health.monitor(max_wait).await });
        Some(WorkerLease {
            health: self.clone(),
            monitor,
        })
    }

    pub(super) fn set_pending(&self, pending: usize) {
        self.status.lock().set_pending(pending, Instant::now());
    }

    pub(super) fn collected(&self) {
        self.status.lock().collected(Instant::now());
    }

    pub(super) fn progressed(&self) {
        self.status.lock().progressed(Instant::now());
    }

    pub(super) fn begin_attempt(&self) {
        self.status.lock().attempt = Some(Watch::new(Instant::now()));
    }

    pub(super) fn finish_attempt(&self) {
        self.status.lock().attempt = None;
    }

    pub(super) fn warn_retry(&self, reason: RetryWarning) -> bool {
        warning_due(
            &mut self.status.lock().last_retry_warnings[reason as usize],
            Instant::now(),
            RETRY_WARNING_INTERVAL,
        )
    }

    pub(super) fn warn_panic(&self) -> bool {
        warning_due(
            &mut self.status.lock().last_panic_warning,
            Instant::now(),
            RETRY_WARNING_INTERVAL,
        )
    }

    async fn monitor(&self, max_wait: Duration) {
        let collection_threshold = max_wait.saturating_add(STALL_AFTER);
        let mut checks = tokio::time::interval(Duration::from_secs(1));
        checks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            checks.tick().await;
            let (pending, stalled, uncollected) = {
                let mut status = self.status.lock();
                let at = Instant::now();
                (
                    status.pending,
                    status
                        .attempt
                        .as_mut()
                        .and_then(|attempt| attempt.warning(at, STALL_AFTER)),
                    status
                        .collecting
                        .as_mut()
                        .and_then(|collecting| collecting.warning(at, collection_threshold)),
                )
            };
            if let Some(seconds_without_progress) = stalled {
                tracing::warn!(
                    pending,
                    seconds_without_progress,
                    "gas batch worker attempt stalled"
                );
            }
            if let Some(seconds_without_collection) = uncollected {
                tracing::error!(
                    pending,
                    seconds_without_collection,
                    "gas collection stalled with payments pending"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_admissions_and_failed_removals_do_not_postpone_a_collection_alert() {
        let start = Instant::now();
        let wait = Duration::from_secs(90);
        let threshold = wait + STALL_AFTER;
        let mut status = Status::default();
        status.set_pending(1, start);
        status.set_pending(4, start + wait);
        status.set_pending(3, start + threshold - Duration::from_secs(1));
        let watching = status.collecting.as_mut().unwrap();
        assert_eq!(watching.warning(start + wait, threshold), None);
        let due = start + threshold;
        assert_eq!(watching.warning(due, threshold), Some(150));
        assert_eq!(
            watching.warning(due + RETRY_WARNING_INTERVAL, threshold),
            None
        );
        assert_eq!(watching.warning(due + ALERT_INTERVAL, threshold), Some(450));
        status.set_pending(0, due + ALERT_INTERVAL);
        assert!(status.collecting.is_none());
    }

    #[test]
    fn collection_advances_both_watches_even_when_pending_grows() {
        let start = Instant::now();
        let collected = start + STALL_AFTER - Duration::from_secs(1);
        let mut status = Status::default();
        status.set_pending(2, start);
        status.attempt = Some(Watch::new(start));
        status.collected(collected);
        status.set_pending(3, collected);
        for watch in [&mut status.collecting, &mut status.attempt] {
            let watch = watch.as_mut().unwrap();
            assert_eq!(watch.warning(start + STALL_AFTER, STALL_AFTER), None);
            assert_eq!(
                watch.warning(collected + STALL_AFTER, STALL_AFTER),
                Some(60)
            );
        }
    }

    #[tokio::test]
    async fn worker_lease_is_exclusive_and_stops_its_monitor_on_release() {
        let health = Arc::new(BatchHealth::default());
        let max_wait = Duration::from_secs(10);
        let lease = health.start(max_wait).unwrap();
        assert!(health.start(max_wait).is_none());
        let monitor = lease.monitor.abort_handle();
        drop(lease);
        tokio::time::timeout(Duration::from_secs(1), async {
            while !monitor.is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(health.start(max_wait).is_some());
    }
}
