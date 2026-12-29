use crate::cashu::{CashuWallet, QueuePressure};
use crate::config::{Config, Limits};
use dashmap::DashMap;
use parking_lot::Mutex;
use std::{
    collections::{hash_map::Entry, BTreeMap, HashMap, VecDeque},
    hash::{BuildHasher, RandomState},
    net::IpAddr,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

pub type MetricsMpmc = (flume::Sender<Metric>, flume::Receiver<Metric>);
pub trait StateTrait {
    fn as_wallet(&self) -> &CashuWallet;
    fn as_config(&self) -> &Config;
    fn as_metrics(&self) -> &MetricsMpmc;
    fn as_limits(&self) -> &LimiterState;
}
pub struct LimiterState {
    instant: Instant,
    store: DashMap<String, Mutex<VecDeque<u64>>>,
    pressure_keys: RandomState,
    pressure_sources: Mutex<PressureSources>,
    admission_rejections: AdmissionRejections,
}
impl LimiterState {
    pub fn with_capacity(cap: usize) -> Self {
        Self {
            instant: Instant::now(),
            store: DashMap::with_capacity(cap),
            pressure_keys: RandomState::new(),
            pressure_sources: Mutex::new(PressureSources::default()),
            admission_rejections: AdmissionRejections::default(),
        }
    }
    pub fn cashu_failed_check(&self, key: &str, limits: &Limits) -> bool {
        let now = self.instant.elapsed().as_secs();
        self.store.get(key).is_some_and(|v| {
            v.lock()
                .iter()
                .filter(|t| now.saturating_sub(**t) <= u64::from(limits.cashu_failed.secs))
                .count()
                >= limits.cashu_failed.allow
        })
    }
    pub fn cashu_failed_count(&self, key: &str, limits: &Limits) {
        let v = self.store.entry(key.into()).or_default();
        let mut q = v.lock();
        if q.len() >= limits.cashu_failed.allow {
            q.pop_front();
        }
        q.push_back(self.instant.elapsed().as_secs());
    }
    pub fn cashu_failed_clear(&self, limits: &Limits) {
        let now = self.instant.elapsed().as_secs();
        self.store.retain(|_, v| {
            v.lock()
                .iter()
                .any(|t| now.saturating_sub(*t) <= u64::from(limits.cashu_failed.secs))
        });
    }

    pub fn queue_source_allowed(
        &self,
        pressure: QueuePressure,
        episode: u64,
        bucket: (&str, &str),
        auth_pubkey: Option<&[u8]>,
        ip: Option<IpAddr>,
    ) -> bool {
        let (auth_rate, ip_rate) = match pressure {
            QueuePressure::High => (HIGH_AUTH, HIGH_IP),
            QueuePressure::Critical => (CRITICAL_AUTH, CRITICAL_IP),
            QueuePressure::Full => return false,
            QueuePressure::Normal | QueuePressure::Half => return true,
        };
        // This RPC receives the relay's NIP-42 session result. In particular,
        // a gift wrap's outer signing key does not identify its connection.
        let auth = auth_pubkey.and_then(|key| <&[u8; 32]>::try_from(key).ok());
        let ip = ip.map(|addr| addr.to_canonical());
        if auth.is_none() && ip.is_none() {
            return true;
        }
        // Use process-local keyed hashes and discard activity after the window.
        // Each new congestion episode has a fresh budget even if no caller saw
        // the queue fall below the threshold.
        let auth = auth.map(|key| {
            (
                self.pressure_keys.hash_one((bucket, episode, key)),
                auth_rate,
            )
        });
        let ip = ip.map(|ip| (self.pressure_keys.hash_one((bucket, episode, ip)), ip_rate));
        let mut sources = self.pressure_sources.lock();
        sources.allowed(auth, ip, self.instant.elapsed())
    }

    pub fn record_admission_rejection(&self, cause: AdmissionRejection) {
        let rejections = &self.admission_rejections;
        let counter = match cause {
            AdmissionRejection::QueueFull => &rejections.full,
            AdmissionRejection::Overloaded => &rejections.overloaded,
            AdmissionRejection::BackendUnavailable => &rejections.backend,
        };
        counter.fetch_add(1, Ordering::Relaxed);
    }

    fn report_admission_rejections(&self) {
        let rejections = &self.admission_rejections;
        let queue_full = rejections.full.swap(0, Ordering::Relaxed);
        let queue_overloaded = rejections.overloaded.swap(0, Ordering::Relaxed);
        let backend_unavailable = rejections.backend.swap(0, Ordering::Relaxed);
        if queue_full != 0 || queue_overloaded != 0 || backend_unavailable != 0 {
            info!(
                queue_full,
                queue_overloaded,
                backend_unavailable,
                "gas admission retries in reporting interval"
            );
        }
        self.pressure_sources.lock().sweep(self.instant.elapsed());
    }
}

pub enum AdmissionRejection {
    QueueFull,
    Overloaded,
    BackendUnavailable,
}

#[derive(Default)]
struct AdmissionRejections {
    full: AtomicU64,
    overloaded: AtomicU64,
    backend: AtomicU64,
}

#[derive(Clone, Copy)]
struct SourceRate {
    burst: f64,
    per_minute: f64,
}

const HIGH_AUTH: SourceRate = SourceRate {
    burst: 30.0,
    per_minute: 60.0,
};
const CRITICAL_AUTH: SourceRate = SourceRate {
    burst: 10.0,
    per_minute: 30.0,
};
// A shared IP gets a wider budget for distinct sessions behind a NAT.
const HIGH_IP: SourceRate = SourceRate {
    burst: 120.0,
    per_minute: 240.0,
};
const CRITICAL_IP: SourceRate = SourceRate {
    burst: 60.0,
    per_minute: 120.0,
};
const MAX_PRESSURE_SOURCES: usize = 10_000;
const SOURCE_IDLE: Duration = Duration::from_secs(60);
const SOURCE_SWEEP: Duration = Duration::from_secs(10);

#[derive(Default)]
struct PressureSources {
    auth: HashMap<u64, SourceCredits>,
    ip: HashMap<u64, SourceCredits>,
    last_sweep: Duration,
}

struct SourceCredits {
    remaining: f64,
    updated: Duration,
}

impl PressureSources {
    fn sweep(&mut self, now: Duration) {
        if now.saturating_sub(self.last_sweep) >= SOURCE_SWEEP {
            self.auth
                .retain(|_, v| now.saturating_sub(v.updated) < SOURCE_IDLE);
            self.ip
                .retain(|_, v| now.saturating_sub(v.updated) < SOURCE_IDLE);
            self.last_sweep = now;
        }
    }

    fn refill(
        sources: &mut HashMap<u64, SourceCredits>,
        source: Option<(u64, SourceRate)>,
        now: Duration,
    ) -> Option<&mut SourceCredits> {
        let (key, rate) = source?;
        let has_space = sources.len() < MAX_PRESSURE_SOURCES;
        let credits = match sources.entry(key) {
            Entry::Occupied(entry) => entry.into_mut(),
            Entry::Vacant(entry) if has_space => entry.insert(SourceCredits {
                remaining: rate.burst,
                updated: now,
            }),
            // Keep the budgets for existing sources. An untracked source still
            // has any applicable second budget and the queue's hard capacity.
            Entry::Vacant(_) => return None,
        };
        let elapsed = now.saturating_sub(credits.updated).as_secs_f64();
        credits.remaining = (credits.remaining + elapsed * rate.per_minute / 60.0).min(rate.burst);
        credits.updated = now;
        Some(credits)
    }

    fn allowed(
        &mut self,
        auth: Option<(u64, SourceRate)>,
        ip: Option<(u64, SourceRate)>,
        now: Duration,
    ) -> bool {
        self.sweep(now);
        let budgets = [
            Self::refill(&mut self.auth, auth, now),
            Self::refill(&mut self.ip, ip, now),
        ];
        if budgets
            .iter()
            .flatten()
            .any(|budget| budget.remaining < 1.0)
        {
            return false;
        }
        for budget in budgets.into_iter().flatten() {
            budget.remaining -= 1.0;
        }
        true
    }
}
impl AsRef<crate::State> for crate::State {
    fn as_ref(&self) -> &Self {
        self
    }
}
impl<T: AsRef<crate::State>> StateTrait for T {
    fn as_wallet(&self) -> &CashuWallet {
        &self.as_ref().wallet
    }
    fn as_config(&self) -> &Config {
        &self.as_ref().config
    }
    fn as_metrics(&self) -> &MetricsMpmc {
        &self.as_ref().metrics
    }
    fn as_limits(&self) -> &LimiterState {
        &self.as_ref().limiter
    }
}
#[derive(Debug, Clone)]
pub struct Metric {
    pub costms: u64,
    pub amount: u64,
    pub mint: String,
    pub unit: String,
}
pub fn start_show_metrics<S: StateTrait + Send + Sync + 'static>(state: Arc<S>) {
    tokio::spawn(async move {
        let mut totals: BTreeMap<(String, String), (u64, u64)> = BTreeMap::new();
        let mut ticks = tokio::time::interval(std::time::Duration::from_secs(60));
        loop {
            tokio::select! {
                msg = state.as_metrics().1.recv_async() => match msg {
                    Ok(m) => { let t = totals.entry((m.mint, m.unit)).or_default(); t.0 = t.0.saturating_add(m.amount); t.1 = t.1.saturating_add(1); debug!(cost_ms=m.costms, "confirmed receive"); },
                    Err(_) => break,
                },
                _ = ticks.tick() => {
                    info!(?totals, "confirmed receipts by mint and unit");
                    state.as_limits().cashu_failed_clear(&state.as_config().limits);
                    state.as_limits().report_admission_rejections();
                }
            }
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pressure_limits_respect_episode_bucket_session_and_shared_ip() {
        let limiter = LimiterState::with_capacity(10);
        let stamp = ("mint-a", "stamp");
        let sat = ("mint-a", "sat");
        let alice = Some(&[1; 32][..]);
        let bob = Some(&[2; 32][..]);
        let shared_ip = "192.0.2.1".parse().ok();
        for _ in 0..30 {
            assert!(limiter.queue_source_allowed(QueuePressure::High, 1, stamp, alice, shared_ip));
        }
        assert!(!limiter.queue_source_allowed(QueuePressure::High, 1, stamp, alice, shared_ip));
        assert!(limiter.queue_source_allowed(QueuePressure::High, 1, stamp, bob, shared_ip));
        assert!(limiter.queue_source_allowed(QueuePressure::High, 1, sat, alice, shared_ip));
        assert!(limiter.queue_source_allowed(QueuePressure::Half, 0, stamp, alice, shared_ip));
        assert!(limiter.queue_source_allowed(QueuePressure::High, 2, stamp, alice, shared_ip));

        let critical = QueuePressure::Critical;
        for _ in 0..10 {
            assert!(limiter.queue_source_allowed(critical, 2, stamp, bob, shared_ip));
        }
        assert!(!limiter.queue_source_allowed(critical, 2, stamp, bob, shared_ip));
        for _ in 0..50 {
            assert!(limiter.queue_source_allowed(critical, 2, stamp, None, shared_ip));
        }
        // IPv4 and IPv4-mapped IPv6 share the budget despite changes in session key.
        let carol = Some(&[3; 32][..]);
        assert!(!limiter.queue_source_allowed(
            critical,
            2,
            stamp,
            carol,
            "::ffff:192.0.2.1".parse().ok()
        ));
        assert!(limiter.queue_source_allowed(critical, 2, stamp, carol, "192.0.2.2".parse().ok()));
        for _ in 0..61 {
            assert!(limiter.queue_source_allowed(critical, 2, stamp, Some(&[3; 31]), None));
        }
    }

    #[test]
    fn source_credits_refill_and_tracking_stays_bounded() {
        let mut sources = PressureSources::default();
        let auth = Some((0, CRITICAL_AUTH));
        let now = Duration::ZERO;
        for _ in 0..10 {
            assert!(sources.allowed(auth, None, now));
        }
        assert!(!sources.allowed(auth, None, now));
        assert!(!sources.allowed(auth, None, Duration::from_secs(1)));
        assert!(sources.allowed(auth, None, Duration::from_secs(2)));
        for key in 1..=(MAX_PRESSURE_SOURCES as u64) {
            assert!(sources.allowed(Some((key, CRITICAL_AUTH)), None, now));
        }
        assert_eq!(sources.auth.len(), MAX_PRESSURE_SOURCES);
        assert!(sources.allowed(auth, None, SOURCE_IDLE + SOURCE_SWEEP));
        assert_eq!(sources.auth.len(), 1);
    }
}
