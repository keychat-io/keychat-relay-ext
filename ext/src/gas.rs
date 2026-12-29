#[macro_use]
extern crate anyhow;
#[macro_use]
extern crate serde;
#[macro_use]
extern crate tracing;
#[rustfmt::skip]
#[path = "../proto/nauthz.rs"] pub mod ga;
#[rustfmt::skip]
#[path = "../proto/gas.rs"] pub mod gas;
pub mod cashu;
pub mod config;
pub mod metrics;
use cashu::{CashuWallet, InvalidTicket, QueueFull};
use config::{Config, Opts};
use futures::StreamExt;
use ga::{
    authorization_server::{Authorization, AuthorizationServer},
    EventReply, EventRequest,
};
use gas::{
    subscription_server::{Subscription, SubscriptionServer},
    EventInfo, EventInfos, EventTag, EventTags, EventsRequest,
};
use metrics::{AdmissionRejection, LimiterState, Metric, MetricsMpmc};
use std::{net::IpAddr, sync::Arc};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    use clap::Parser;
    let opts = Opts::parse();
    let fmt = tracing_subscriber::fmt().with_line_number(true);
    if std::env::var("RUST_LOG").is_ok() {
        fmt.init();
    } else {
        fmt.with_max_level(opts.log()).init();
    }
    let config = opts.parse_config()?;
    config.validate_gas()?;
    let addr = config.listen;
    let s = State::new(config).await?;
    let h = Handler { state: Arc::new(s) };
    info!(%addr, "grpc authorization server listening");
    metrics::start_show_metrics(h.state.clone());
    tonic::transport::Server::builder()
        .concurrency_limit_per_connection(64)
        .add_service(authorization_service(h.clone()))
        .add_service(SubscriptionServer::new(h))
        .serve(addr)
        .await?;
    Ok(())
}
// Keep tonic's existing 4 MiB envelope limit. Token-specific bounds belong in
// parse_token; tightening the whole request would also reject valid event content.
fn authorization_service(handler: Handler) -> AuthorizationServer<Handler> {
    AuthorizationServer::new(handler)
}

pub struct State {
    config: Config,
    wallet: Arc<CashuWallet>,
    metrics: MetricsMpmc,
    limiter: LimiterState,
    events: (
        tokio::sync::broadcast::Sender<EventInfos>,
        tokio::sync::broadcast::Receiver<EventInfos>,
    ),
}
impl State {
    async fn new(config: Config) -> anyhow::Result<Self> {
        let wallet = CashuWallet::new(&config, true).await?;
        Ok(Self {
            config,
            wallet,
            metrics: flume::unbounded(),
            limiter: LimiterState::with_capacity(10000),
            events: tokio::sync::broadcast::channel(5000),
        })
    }
}
#[derive(Clone)]
pub struct Handler {
    state: Arc<State>,
}
// Match Keychat's outer clientv discovery hint. It cannot identify the sender.
fn has_clientv2(event: &ga::Event) -> bool {
    event.tags.iter().any(|tag| {
        matches!(tag.values.as_slice(), [name, value, ..]
            if name == "clientv" && value.parse::<u32>().is_ok_and(|v| v >= 2))
    })
}

fn ticket(event: &ga::Event) -> Option<&str> {
    event.cashu.as_deref().filter(|s| !s.is_empty())
}

// Ticket contents, user identifiers, IPs and wallet errors must stay out of this log.
fn deny(request: &EventRequest, reason: &'static str, message: &str) -> EventReply {
    let event = request.event.as_ref();
    let event_ref = event
        .filter(|e| e.id.len() == 32)
        .map(|e| faster_hex::hex_string(&e.id[..4]));
    info!(
        kind = event.map(|e| e.kind),
        event_ref = %event_ref.as_deref().unwrap_or("unknown"),
        reason = %reason,
        clientv2 = event.is_some_and(has_clientv2),
        has_cashu = event.and_then(ticket).is_some(),
        has_auth = request.auth_pubkey.as_ref().is_some_and(|key| key.len() == 32),
        "gas admission rejected"
    );

    EventReply {
        decision: 2,
        message: Some(message.into()),
    }
}

const QUEUE_FULL_RETRY: &str = "payment queue is full; retry the same event";
const QUEUE_OVERLOADED_RETRY: &str = "payment queue is overloaded; retry the same event";
const ADMISSION_UNAVAILABLE_RETRY: &str = "payment admission unavailable; retry the same event";

#[derive(Debug)]
struct QueueOverloaded;

impl std::fmt::Display for QueueOverloaded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(QUEUE_OVERLOADED_RETRY)
    }
}

impl std::error::Error for QueueOverloaded {}

impl Handler {
    fn wallet_rejection(
        &self,
        request: &EventRequest,
        ip: Option<&str>,
        error: anyhow::Error,
        retry_message: &str,
    ) -> EventReply {
        if let Some(ticket) = error.downcast_ref::<InvalidTicket>() {
            if let Some(ip) = ip {
                self.state
                    .limiter
                    .cashu_failed_count(ip, &self.state.config.limits);
            }
            let reason = match ticket {
                InvalidTicket::AlreadyClaimed => "ticket_reused",
                InvalidTicket::InsufficientAmount => "insufficient_amount",
                InvalidTicket::Invalid(_) => "invalid_ticket",
            };
            return deny(request, reason, "invalid cashu token");
        }
        let (cause, reason, message) = if error.is::<QueueFull>() {
            (
                AdmissionRejection::QueueFull,
                "queue_full",
                QUEUE_FULL_RETRY,
            )
        } else if error.is::<QueueOverloaded>() {
            (
                AdmissionRejection::Overloaded,
                "queue_overloaded",
                QUEUE_OVERLOADED_RETRY,
            )
        } else {
            let reason = if error.is::<cashu::KeysetUnavailable>() {
                "keyset_unavailable"
            } else {
                "backend_unavailable"
            };
            (
                AdmissionRejection::BackendUnavailable,
                reason,
                retry_message,
            )
        };
        self.state.limiter.record_admission_rejection(cause);
        deny(request, reason, message)
    }

    async fn admit(&self, request: &EventRequest) -> EventReply {
        let Some(event) = request.event.as_ref() else {
            return deny(request, "missing_event", "empty event");
        };
        if event.id.len() != 32 {
            return deny(
                request,
                "invalid_event_id",
                "event ID must contain 32 bytes",
            );
        }
        let conf = &self.state.config;
        let id = faster_hex::hex_string(&event.id);
        // Free kinds never consume an attached ticket. Disabled gas fails closed
        // for configured paid kinds; it is not a free-publication switch.
        if conf.charged(event.kind) {
            if !conf.enabled {
                return deny(
                    request,
                    "admission_disabled",
                    "payment admission unavailable",
                );
            }
            let status = match self.state.wallet.admission_status(&id).await {
                Ok(Some(false)) if !conf.batch.enabled => {
                    self.state.wallet.status(id.clone(), conf.timeout_ms).await
                }
                local => local,
            };
            match status {
                Ok(Some(true)) => {
                    return EventReply {
                        decision: 1,
                        message: None,
                    }
                }
                Ok(Some(false)) => {
                    return deny(
                        request,
                        "payment_unresolved",
                        "original payment unresolved; retry the same event",
                    )
                }
                Ok(None) => {}
                Err(_) => {
                    self.state
                        .limiter
                        .record_admission_rejection(AdmissionRejection::BackendUnavailable);
                    return deny(
                        request,
                        "status_unavailable",
                        "payment status unavailable; retry the same event",
                    );
                }
            }
            let Some(token) = ticket(event) else {
                return deny(request, "missing_ticket", "please pay by cashu");
            };
            let parsed = match cashu::parse_token(token, &conf.input) {
                Ok(p) => p,
                Err(_) => return deny(request, "malformed_ticket", "invalid cashu token"),
            };
            let price = match conf.price_for(event.kind, &parsed.mint, &parsed.unit.to_string()) {
                Ok(p) => p,
                Err(_) => {
                    return deny(
                        request,
                        "unsupported_payment",
                        "payment mint, unit or kind is not accepted",
                    )
                }
            };
            let mint = parsed.mint.to_string();
            let unit = parsed.unit.to_string();
            let ip = request.ip_addr().parse::<IpAddr>().ok();
            let failure_key = ip.map(|addr| addr.to_canonical().to_string());
            if failure_key
                .as_deref()
                .is_some_and(|key| self.state.limiter.cashu_failed_check(key, &conf.limits))
            {
                return deny(request, "rate_limited", "payment rate limit exceeded");
            }
            if conf.batch.enabled {
                if let Err(error) = self
                    .state
                    .wallet
                    .enqueue_with_admission(id, parsed, price, &conf.batch, |pressure, episode| {
                        if self.state.limiter.queue_source_allowed(
                            pressure,
                            episode,
                            (&mint, &unit),
                            request.auth_pubkey.as_deref(),
                            ip,
                        ) {
                            Ok(())
                        } else {
                            Err(QueueOverloaded.into())
                        }
                    })
                    .await
                {
                    return self.wallet_rejection(
                        request,
                        failure_key.as_deref(),
                        error,
                        ADMISSION_UNAVAILABLE_RETRY,
                    );
                }
                return EventReply {
                    decision: 1,
                    message: None,
                };
            }
            let start = std::time::Instant::now();
            match self
                .state
                .wallet
                .pay(id.clone(), parsed, price, conf.timeout_ms)
                .await
            {
                Ok(amount) => {
                    if amount > 0 {
                        let _ = self.state.metrics.0.send(Metric {
                            costms: start.elapsed().as_millis().try_into().unwrap_or(u64::MAX),
                            amount,
                            mint,
                            unit,
                        });
                    }
                }
                Err(error) => {
                    return self.wallet_rejection(
                        request,
                        failure_key.as_deref(),
                        error,
                        "payment unconfirmed; retry the same event",
                    );
                }
            }
        }
        EventReply {
            decision: 1,
            message: None,
        }
    }
}
#[tonic::async_trait]
impl Authorization for Handler {
    async fn event_admit(
        &self,
        request: tonic::Request<EventRequest>,
    ) -> Result<tonic::Response<EventReply>, tonic::Status> {
        let eventr = request.get_ref();
        let reply = self.admit(eventr).await;
        if reply.decision == 1 {
            if let Some(event) = eventr.event.as_ref() {
                if let Some(tag) = event
                    .tags
                    .iter()
                    .find(|t| t.values.len() > 1 && t.values[0] == "p")
                {
                    let _ = self.state.events.0.send(EventInfos {
                        items: vec![EventInfo {
                            id: faster_hex::hex_string(&event.id),
                            to: tag.values[1..].to_vec(),
                            // Keep out-of-range relay kinds from wrapping to a valid Nostr kind.
                            kind: Some(u32::try_from(event.kind).unwrap_or(u32::MAX)),
                            mute: Some(is_muted_gift_wrap(event)),
                            tags: Some(EventTags {
                                entries: event
                                    .tags
                                    .iter()
                                    .map(|tag| EventTag {
                                        values: tag.values.clone(),
                                    })
                                    .collect(),
                            }),
                            author_pubkey: (event.kind == 1059 && event.pubkey.len() == 32)
                                .then(|| event.pubkey.clone()),
                        }],
                    });
                }
            }
        }
        Ok(tonic::Response::new(reply))
    }
}

fn is_muted_gift_wrap(event: &ga::Event) -> bool {
    if event.kind != 1059 {
        return false;
    }

    let mut mute_tags = event
        .tags
        .iter()
        .map(|tag| tag.values.as_slice())
        .filter(|values| values.first().is_some_and(|name| name == "mute"));
    matches!(mute_tags.next(), Some([_, value]) if value == "1") && mute_tags.next().is_none()
}

#[allow(clippy::result_large_err)] // tonic requires Status as the stream error
#[tonic::async_trait]
impl Subscription for Handler {
    type EventsStream =
        std::pin::Pin<Box<dyn futures::Stream<Item = Result<EventInfos, tonic::Status>> + Send>>;
    async fn events(
        &self,
        request: tonic::Request<EventsRequest>,
    ) -> Result<tonic::Response<Self::EventsStream>, tonic::Status> {
        info!(
            "{} events {}",
            format!("{:?}", request.remote_addr()),
            request.get_ref().client
        );
        let mc = self.state.events.0.subscribe();
        let stream = tokio_stream::wrappers::BroadcastStream::new(mc);
        let map = stream.map(|res| {
            // info!("subscribe.map: {:?}", res);

            match res {
                Ok(v) => Ok(v),
                Err(_e) => Err(tonic::Status::aborted("eof")),
            }
        });

        Ok(tonic::Response::new(Box::pin(map)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cdk::nuts::CurrencyUnit;
    use futures::FutureExt;

    fn event(kind: u64, tags: &[&[&str]]) -> ga::Event {
        ga::Event {
            id: vec![7; 32],
            kind,
            tags: tags
                .iter()
                .map(|values| ga::event::TagEntry {
                    values: values.iter().map(|value| (*value).to_owned()).collect(),
                })
                .collect(),
            ..Default::default()
        }
    }

    fn request(kind: u64, token: Option<String>) -> EventRequest {
        EventRequest {
            event: Some(ga::Event {
                id: vec![7; 32],
                kind,
                cashu: token,
                tags: vec![ga::event::TagEntry {
                    values: vec!["p".into(), "recipient".into()],
                }],
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    fn paid_request(id: u64, token: String, ip: &str) -> EventRequest {
        let mut request = request(4, Some(token));
        let event = request.event.as_mut().unwrap();
        event.id[..8].copy_from_slice(&id.to_le_bytes());
        request.ip_addr = Some(ip.into());
        request
    }

    async fn warm_admission(wallet: &Arc<CashuWallet>, token: String) {
        let token = cashu::parse_token(&token, &config::InputLimits::default()).unwrap();
        wallet
            .pay(format!("{:064x}", u64::MAX), token, 1, 3_000)
            .await
            .unwrap();
    }

    #[test]
    fn clientv2_matches_numeric_discovery_tags_only() {
        assert!(!has_clientv2(&event(
            1059,
            &[
                &[],
                &["clientv"],
                &["client", "v2"],
                &["clientv", "1", "2"],
                &["clientv", "v2"],
                &["ClientV", "2"],
                &["clientv", "4294967296"]
            ]
        )));
        assert!(has_clientv2(&event(1059, &[&["clientv", "2"]])));
        assert!(has_clientv2(&event(
            1059,
            &[&["clientv", "1"], &["clientv", "3", "extra"]]
        )));
    }

    #[tokio::test]
    async fn admission_logs_classify_rejections_without_leaking_payment_or_identity() {
        let (wallet, mint, url, _dir, server) =
            cashu::tests::fixture(CurrencyUnit::Sat, 1000).await;
        let mut config: Config = toml::from_str(include_str!("../gas.toml")).unwrap();
        config.fee.mints = vec![url.clone()];
        config.limits.cashu_failed.allow = 1;
        let h = Handler {
            state: Arc::new(State {
                config,
                wallet,
                limiter: LimiterState::with_capacity(10),
                metrics: flume::unbounded(),
                events: tokio::sync::broadcast::channel(10),
            }),
        };
        let file = tempfile::NamedTempFile::new().unwrap();
        let subscriber = tracing_subscriber::fmt()
            .with_ansi(false)
            .without_time()
            .with_target(false)
            .with_writer(file.reopen().unwrap())
            .finish();
        // With a single thread-local dispatcher, tracing 0.1 can cache the
        // interest of a parallel test that first calls deny() without it.
        // Keep both dispatchers registered so interest is checked per thread.
        let _silent = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let _guard = tracing::subscriber::set_default(subscriber);
        let mut missing = request(1059, None);
        missing.ip_addr = Some("192.0.2.3".into());
        missing.event.as_mut().unwrap().content = "private-content".into();
        missing.event.as_mut().unwrap().pubkey = vec![0xab; 32];
        assert_eq!(
            h.admit(&missing).await.message.as_deref(),
            Some("please pay by cashu")
        );
        let mut empty = request(1059, Some(String::new()));
        empty.auth_pubkey = Some(vec![0xcd; 32]);
        empty
            .event
            .as_mut()
            .unwrap()
            .tags
            .push(ga::event::TagEntry {
                values: vec!["clientv".into(), "2".into(), "private-tag".into()],
            });
        assert_eq!(
            h.admit(&empty).await.message.as_deref(),
            Some("please pay by cashu")
        );
        let mut malformed = request(1059, Some("cashuBsecret".into()));
        malformed.auth_pubkey = Some(vec![0xef; 31]);
        assert_eq!(h.admit(&malformed).await.decision, 2);
        let token = mint.token(&url, 2);
        let good = paid_request(1, token.clone(), "192.0.2.2");
        assert_eq!(h.admit(&good).await.decision, 2);
        warm_admission(&h.state.wallet, mint.token(&url, 2)).await;
        assert_eq!(h.admit(&good).await.decision, 1);
        assert_eq!(h.admit(&good).await.decision, 1);
        let reused = paid_request(2, token, "192.0.2.2");
        assert_eq!(
            h.admit(&reused).await.message.as_deref(),
            Some("invalid cashu token")
        );
        let limited = paid_request(3, mint.token(&url, 2), "192.0.2.2");
        assert_eq!(h.admit(&limited).await.decision, 2);
        let small = paid_request(4, mint.token(&url, 1), "192.0.2.4");
        assert_eq!(
            h.admit(&small).await.message.as_deref(),
            Some("invalid cashu token")
        );
        for error in [
            anyhow!("secret backend error"),
            QueueFull.into(),
            QueueOverloaded.into(),
            InvalidTicket::Invalid("private details").into(),
        ] {
            assert_eq!(
                h.wallet_rejection(&missing, None, error, ADMISSION_UNAVAILABLE_RETRY)
                    .decision,
                2
            );
        }
        let logs = std::fs::read_to_string(file.path()).unwrap();
        let rows: Vec<_> = logs
            .lines()
            .filter(|l| l.contains("gas admission rejected"))
            .collect();
        let reasons = [
            "missing_ticket",
            "missing_ticket",
            "malformed_ticket",
            "keyset_unavailable",
            "ticket_reused",
            "rate_limited",
            "insufficient_amount",
            "backend_unavailable",
            "queue_full",
            "queue_overloaded",
            "invalid_ticket",
        ];
        assert_eq!(rows.len(), reasons.len());
        assert!(rows[0].contains("kind=1059 event_ref=07070707"));
        for (i, (line, reason)) in rows.iter().zip(reasons).enumerate() {
            let flags = match i {
                1 => "clientv2=true has_cashu=false has_auth=true",
                2..=6 => "clientv2=false has_cashu=true has_auth=false",
                _ => "clientv2=false has_cashu=false has_auth=false",
            };
            assert!(line.ends_with(&format!("reason={reason} {flags}")));
            for secret in [
                "abababab",
                "cdcdcdcd",
                "205, 205",
                "192.0.2.",
                "private",
                "secret",
                "cashuB",
                "recipient",
                "0707070707",
            ] {
                assert!(!line.contains(secret));
            }
        }
        server.abort();
    }

    #[tokio::test]
    async fn retries_and_full_queue_do_not_penalize_valid_tickets_or_block_replays() {
        let (wallet, mint, url, _dir, server) = cashu::tests::fixture(CurrencyUnit::Sat, 0).await;
        let mut config: Config = toml::from_str(include_str!("../gas.toml")).unwrap();
        config.fee.mints = vec![url.clone()];
        config.batch.size = 1;
        config.batch.max_pending = 2;
        config.limits.cashu_failed.allow = 1;
        let handler = Handler {
            state: Arc::new(State {
                config,
                wallet,
                limiter: LimiterState::with_capacity(10),
                metrics: flume::unbounded(),
                events: tokio::sync::broadcast::channel(10),
            }),
        };
        let claimed = mint.token(&url, 1);
        let first = paid_request(1, claimed.clone(), "192.0.2.1");
        for _ in 0..3 {
            let reply = handler.admit(&first).await;
            assert_eq!(reply.decision, 2);
            assert_eq!(reply.message.as_deref(), Some(ADMISSION_UNAVAILABLE_RETRY));
        }
        warm_admission(&handler.state.wallet, mint.token(&url, 1)).await;
        assert_eq!(handler.admit(&first).await.decision, 1);

        let mut duplicate_proof = paid_request(2, claimed, "192.0.2.1");
        let reply = handler.admit(&duplicate_proof).await;
        assert_eq!(reply.message.as_deref(), Some("invalid cashu token"));
        let new_payment = paid_request(3, mint.token(&url, 1), "192.0.2.1");
        let reply = handler.admit(&new_payment).await;
        assert_eq!(
            reply.message.as_deref(),
            Some("payment rate limit exceeded")
        );

        duplicate_proof.ip_addr = None;
        let reply = handler.admit(&duplicate_proof).await;
        assert_eq!(reply.message.as_deref(), Some("invalid cashu token"));
        let mut second = paid_request(4, mint.token(&url, 1), "");
        second.ip_addr = None;
        assert_eq!(handler.admit(&second).await.decision, 1);
        let excess = paid_request(5, mint.token(&url, 1), "192.0.2.2");
        for _ in 0..3 {
            let reply = handler.admit(&excess).await;
            assert_eq!(reply.decision, 2);
            assert_eq!(reply.message.as_deref(), Some(QUEUE_FULL_RETRY));
        }
        let mut replay = first;
        replay.event.as_mut().unwrap().cashu = None;
        assert_eq!(handler.admit(&replay).await.decision, 1);
        let mut free = new_payment;
        free.event.as_mut().unwrap().kind = 1;
        assert_eq!(handler.admit(&free).await.decision, 1);
        server.abort();
    }

    #[tokio::test]
    async fn synchronous_payment_timeout_and_bad_ticket_have_distinct_penalties() {
        use std::{sync::atomic::Ordering, time::Duration};

        let (wallet, mint, url, _dir, server) =
            cashu::tests::fixture(CurrencyUnit::Sat, 1_000).await;
        let mut config: Config = toml::from_str(include_str!("../gas.toml")).unwrap();
        config.batch.enabled = false;
        config.fee.mints = vec![url.clone()];
        config.timeout_ms = 500;
        config.limits.cashu_failed.allow = 1;
        let handler = Handler {
            state: Arc::new(State {
                config,
                wallet,
                limiter: LimiterState::with_capacity(10),
                metrics: flume::unbounded(),
                events: tokio::sync::broadcast::channel(10),
            }),
        };
        let first = paid_request(1, mint.token(&url, 2), "192.0.2.1");
        mint.mode.store(8, Ordering::SeqCst);
        let reply = handler.admit(&first).await;
        assert_eq!(
            reply.message.as_deref(),
            Some("payment unconfirmed; retry the same event")
        );
        mint.mode.store(0, Ordering::SeqCst);
        mint.release_swap.notify_one();
        let id = faster_hex::hex_string(&first.event.as_ref().unwrap().id);
        assert!(
            tokio::time::timeout(Duration::from_secs(5), handler.state.wallet.confirmed(&id))
                .await
                .unwrap()
                .unwrap()
        );

        let bad = paid_request(2, mint.token(&url, 1), "::ffff:192.0.2.1");
        let reply = handler.admit(&bad).await;
        assert_eq!(reply.message.as_deref(), Some("invalid cashu token"));
        let next = paid_request(3, mint.token(&url, 2), "192.0.2.1");
        let reply = handler.admit(&next).await;
        assert_eq!(
            reply.message.as_deref(),
            Some("payment rate limit exceeded")
        );
        let mut replay = first;
        replay.event.as_mut().unwrap().cashu = None;
        assert_eq!(handler.admit(&replay).await.decision, 1);
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn congested_admission_contains_concurrent_sources_with_room_for_nat_peers() {
        let mut config: Config = toml::from_str(include_str!("../gas.toml")).unwrap();
        let budget = cdk::wallet::RateLimitConfig::try_new(
            config.batch.stamp_burst,
            config.batch.stamp_requests_per_minute,
        )
        .unwrap();
        let (wallet, mint, url, _dir, server) =
            cashu::tests::fixture_with_rate_limit(CurrencyUnit::custom("stamp"), 0, Some(budget))
                .await;
        config.stamp.as_mut().unwrap().mint = url.clone();
        config.batch.max_pending = 400;
        config.limits.cashu_failed.allow = 1;
        warm_admission(&wallet, mint.token(&url, 1)).await;
        let handler = Handler {
            state: Arc::new(State {
                config,
                wallet,
                limiter: LimiterState::with_capacity(10),
                metrics: flume::unbounded(),
                events: tokio::sync::broadcast::channel(10),
            }),
        };
        for id in 0..320 {
            let request = paid_request(id, mint.token(&url, 1), "192.0.2.1");
            assert_eq!(handler.admit(&request).await.decision, 1);
        }
        let mut attempts = tokio::task::JoinSet::new();
        for id in 320..384 {
            let handler = handler.clone();
            let mut request = paid_request(id, mint.token(&url, 1), "192.0.2.1");
            request.auth_pubkey = Some(vec![1; 32]);
            // The event author can change independently of the authenticated session.
            request.event.as_mut().unwrap().pubkey = vec![id as u8; 32];
            attempts.spawn(async move { handler.admit(&request).await });
        }
        let mut accepted = 0;
        let mut overloaded = 0;
        while let Some(reply) = attempts.join_next().await {
            let reply = reply.unwrap();
            match (reply.decision, reply.message.as_deref()) {
                (1, None) => accepted += 1,
                (2, Some(QUEUE_OVERLOADED_RETRY)) => overloaded += 1,
                _ => panic!("unexpected admission reply: {reply:?}"),
            }
        }
        assert!(accepted >= 30);
        assert!(overloaded > 0);
        let mut peer = paid_request(384, mint.token(&url, 1), "192.0.2.1");
        peer.auth_pubkey = Some(vec![2; 32]);
        assert_eq!(handler.admit(&peer).await.decision, 1);
        let mut free = paid_request(385, mint.token(&url, 1), "192.0.2.1");
        free.event.as_mut().unwrap().kind = 1;
        free.auth_pubkey = Some(vec![1; 32]);
        assert_eq!(handler.admit(&free).await.decision, 1);
        let mut replay = paid_request(0, mint.token(&url, 1), "192.0.2.1");
        replay.event.as_mut().unwrap().cashu = None;
        replay.auth_pubkey = Some(vec![1; 32]);
        assert_eq!(handler.admit(&replay).await.decision, 1);
        let worker = handler
            .state
            .wallet
            .start_batch_worker(handler.state.config.batch.clone());
        tokio::time::timeout(std::time::Duration::from_secs(15), async {
            use cdk_common::wallet::{TransactionDirection, TransactionStatus};
            loop {
                let merged = handler
                    .state
                    .wallet
                    .db
                    .list_transactions(
                        Some(url.clone()),
                        Some(TransactionDirection::Incoming),
                        Some(CurrencyUnit::custom("stamp")),
                    )
                    .await
                    .unwrap()
                    .into_iter()
                    .filter(|t| {
                        t.status == TransactionStatus::Completed && u64::from(t.amount) == 50
                    })
                    .count();
                if merged >= 2 {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
            }
            // Wait for the serialized settlement worker to finalize its local updates.
            assert!(handler
                .state
                .wallet
                .confirmed(&format!("{:064x}", u64::MAX))
                .await
                .unwrap());
        })
        .await
        .expect("Stamp batches should settle with the configured HTTP budget");
        let mut recovered = paid_request(386, mint.token(&url, 1), "192.0.2.1");
        recovered.auth_pubkey = Some(vec![1; 32]);
        assert_eq!(handler.admit(&recovered).await.decision, 1);
        worker.abort();
        server.abort();
    }

    #[tokio::test]
    async fn gas_forwards_outer_metadata_on_the_existing_subscription() {
        let (wallet, _mint, url, _dir, server) = cashu::tests::fixture(CurrencyUnit::Sat, 0).await;
        let mut config: Config = toml::from_str(include_str!("../gas.toml")).unwrap();
        config.fee.mints = vec![url];
        config.kinds = Some(vec![4]);
        config.stamp.as_mut().unwrap().enabled = false;
        let handler = Handler {
            state: Arc::new(State {
                config,
                wallet,
                limiter: LimiterState::with_capacity(10),
                metrics: flume::unbounded(),
                events: tokio::sync::broadcast::channel(10),
            }),
        };
        let mut events = handler
            .events(tonic::Request::new(EventsRequest::default()))
            .await
            .unwrap()
            .into_inner();

        let author = vec![0x8f; 32];
        let auth_pubkey = vec![0x42; 32];
        let cases: &[(u64, &[&[&str]], bool)] = &[
            (1059, &[&["mute", "1"]], true),
            (
                1059,
                &[
                    &["future", "", "é"],
                    &[],
                    &["Mute", "1"],
                    &["mute", "1"],
                    &[
                        "push_filter",
                        "5d5e1838db231f09e817d448aed85a32187d46a2e489063caebb720f71729df5",
                    ],
                    &["future", "", "é"],
                ],
                true,
            ),
            (1, &[&["mute", "1"]], false),
            (u64::from(u32::MAX) + 1 + 1059, &[&["mute", "1"]], false),
            (1059, &[], false),
            (1059, &[&["Mute", "1"]], false),
            (1059, &[&["mute"]], false),
            (1059, &[&["mute", "true"]], false),
            (1059, &[&["mute", " 1"]], false),
            (1059, &[&["mute", "1", "extra"]], false),
            (1059, &[&["mute", "1"], &["mute", "1"]], false),
            (1059, &[&["mute", "1"], &["mute"]], false),
            (1059, &[&["mute"], &["mute", "1"]], false),
        ];
        for &(kind, mute_tags, mute) in cases {
            let mut tags = vec![&["p"][..], &["p", "first", "second"], &["p", "ignored"]];
            tags.extend_from_slice(mute_tags);
            let mut event = event(kind, &tags);
            event.pubkey = author.clone();
            let reply = handler
                .event_admit(tonic::Request::new(EventRequest {
                    event: Some(event),
                    auth_pubkey: Some(auth_pubkey.clone()),
                    ..Default::default()
                }))
                .await
                .unwrap()
                .into_inner();
            assert_eq!(reply.decision, 1);
            let batch = events.next().now_or_never().unwrap().unwrap().unwrap();
            assert_eq!(batch.items.len(), 1);
            let info = &batch.items[0];
            assert_eq!(info.id, "07".repeat(32));
            assert_eq!(info.to, ["first", "second"]);
            assert_eq!(info.kind, Some(kind.min(u64::from(u32::MAX)) as u32));
            assert_eq!(info.mute, Some(mute), "kind {kind}");
            assert_eq!(
                info.author_pubkey.as_deref(),
                (kind == 1059).then_some(author.as_slice())
            );
            let forwarded = info.tags.as_ref().unwrap();
            assert_eq!(forwarded.entries.len(), tags.len());
            for (index, (actual, expected)) in forwarded.entries.iter().zip(&tags).enumerate() {
                assert!(
                    actual
                        .values
                        .iter()
                        .map(String::as_str)
                        .eq(expected.iter().copied()),
                    "forwarded tag differs at index {index}"
                );
            }
        }

        for len in [0, 31, 33, 64] {
            let mut event = event(1059, &[&["p", "recipient"]]);
            event.pubkey = vec![b'a'; len];
            let reply = handler
                .event_admit(tonic::Request::new(EventRequest {
                    event: Some(event),
                    auth_pubkey: Some(auth_pubkey.clone()),
                    ..Default::default()
                }))
                .await
                .unwrap()
                .into_inner();
            assert_eq!(reply.decision, 1);
            let batch = events.next().now_or_never().unwrap().unwrap().unwrap();
            assert_eq!(batch.items[0].author_pubkey, None, "key length {len}");
        }

        for (event, decision) in [
            (event(4, &[&["p", "recipient"], &["mute", "1"]]), 2),
            (event(1059, &[&["p"], &["mute", "1"]]), 1),
        ] {
            let reply = handler
                .event_admit(tonic::Request::new(EventRequest {
                    event: Some(event),
                    ..Default::default()
                }))
                .await
                .unwrap()
                .into_inner();
            assert_eq!(reply.decision, decision);
            assert!(events.next().now_or_never().is_none());
        }
        server.abort();
    }
    #[tokio::test]
    async fn gas_requires_confirmed_payment_preserves_free_kinds_and_subscription() {
        for unit in [CurrencyUnit::Sat, CurrencyUnit::custom("stamp")] {
            let (wallet, mint, url, _dir, server) = cashu::tests::fixture(unit.clone(), 0).await;
            let mut config: Config = toml::from_str(include_str!("../gas.toml")).unwrap();
            config.batch.enabled = false;
            config.fee.mints = vec![url.clone()];
            config.stamp.as_mut().unwrap().mint = url.clone();
            let state = Arc::new(State {
                config,
                wallet,
                limiter: LimiterState::with_capacity(10),
                metrics: flume::unbounded(),
                events: tokio::sync::broadcast::channel(100),
            });
            let h = Handler { state };
            let mut sub = h.state.events.0.subscribe();
            let denied = h
                .event_admit(tonic::Request::new(request(4, None)))
                .await
                .unwrap()
                .into_inner();
            assert_eq!(denied.decision, 2);
            assert!(sub.try_recv().is_err());
            let token = mint.token(&url, 1);
            let free = h
                .event_admit(tonic::Request::new(request(1, Some(token.clone()))))
                .await
                .unwrap()
                .into_inner();
            assert_eq!(free.decision, 1);
            sub.try_recv().unwrap();
            let permit = h
                .event_admit(tonic::Request::new(request(4, Some(token))))
                .await
                .unwrap()
                .into_inner();
            assert_eq!(permit.decision, 1);
            let event = sub.try_recv().unwrap();
            assert_eq!(event.items[0].id, "07".repeat(32));
            assert_eq!(event.items[0].to, vec!["recipient"]);
            // Full event receipt survives a lost permit response, with no token.
            assert_eq!(h.admit(&request(4, None)).await.decision, 1);
            server.abort();
        }
    }
    #[tokio::test]
    async fn batched_handler_permits_new_and_replay_during_stalled_swap_and_notifies_subscribers() {
        use std::sync::atomic::Ordering;
        use std::time::Duration;
        let (wallet, mint, url, _dir, server) = cashu::tests::fixture(CurrencyUnit::Sat, 0).await;
        let mut config: Config = toml::from_str(include_str!("../gas.toml")).unwrap();
        config.batch.size = 1;
        config.fee.mints = vec![url.clone()];
        let worker = wallet.start_batch_worker(config.batch.clone());
        let h = Handler {
            state: Arc::new(State {
                config,
                wallet,
                limiter: LimiterState::with_capacity(10),
                metrics: flume::unbounded(),
                events: tokio::sync::broadcast::channel(10),
            }),
        };
        let mut sub = h.state.events.0.subscribe();
        mint.mode.store(8, Ordering::SeqCst);
        let first = request(4, Some(mint.token(&url, 1)));
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if h.event_admit(tonic::Request::new(first.clone()))
                    .await
                    .unwrap()
                    .into_inner()
                    .decision
                    == 1
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            while mint.requests.load(Ordering::SeqCst) == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        sub.try_recv().unwrap();
        let mut second = request(4, Some(mint.token(&url, 1)));
        second.event.as_mut().unwrap().id = vec![8; 32];
        tokio::time::timeout(Duration::from_millis(500), async {
            for r in [request(4, None), second] {
                let reply = h
                    .event_admit(tonic::Request::new(r))
                    .await
                    .unwrap()
                    .into_inner();
                assert_eq!(reply.decision, 1);
                sub.try_recv().unwrap();
            }
        })
        .await
        .expect("Handler admission waited for stalled wallet network");
        assert_eq!(mint.requests.load(Ordering::SeqCst), 1);
        mint.mode.store(0, Ordering::SeqCst);
        mint.release_swap.notify_one();
        tokio::time::timeout(
            Duration::from_secs(5),
            h.state.wallet.confirmed(&"07".repeat(32)),
        )
        .await
        .unwrap()
        .unwrap();
        worker.abort();
        server.abort();
    }

    #[tokio::test]
    async fn disabled_batch_mode_replays_terminal_accepted_failure_without_new_charge() {
        use std::sync::atomic::Ordering;
        use std::time::Duration;
        let (wallet, mint, url, _dir, server) = cashu::tests::fixture(CurrencyUnit::Sat, 0).await;
        let mut config: Config = toml::from_str(include_str!("../gas.toml")).unwrap();
        config.batch.size = 1;
        config.fee.mints = vec![url.clone()];
        let worker = wallet.start_batch_worker(config.batch.clone());
        let mut h = Handler {
            state: Arc::new(State {
                config,
                wallet,
                limiter: LimiterState::with_capacity(10),
                metrics: flume::unbounded(),
                events: tokio::sync::broadcast::channel(10),
            }),
        };
        let mut bad = mint.proof(1);
        bad.c = mint.proof(1).c;
        let token = cdk::nuts::Token::new(url, vec![bad], None, CurrencyUnit::Sat).to_string();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if h.admit(&request(4, Some(token.clone()))).await.decision == 1 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            loop {
                if h.state
                    .wallet
                    .initialize_batch(&config::BatchConfig::default())
                    .await
                    .is_ok()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        worker.abort();
        Arc::get_mut(&mut h.state).unwrap().config.batch.enabled = false;
        let attempts = mint.requests.load(Ordering::SeqCst);
        assert_eq!(h.admit(&request(4, None)).await.decision, 1);
        assert_eq!(mint.requests.load(Ordering::SeqCst), attempts);
        server.abort();
    }

    #[tokio::test]
    async fn malformed_missing_disabled_and_pending_bypass_are_denied() {
        let (wallet, _mint, _url, _dir, server) = cashu::tests::fixture(CurrencyUnit::Sat, 0).await;
        let mut config: Config = toml::from_str(include_str!("../gas.toml")).unwrap();
        config.allow_pending = true;
        config.enabled = false;
        let h = Handler {
            state: Arc::new(State {
                config,
                wallet,
                limiter: LimiterState::with_capacity(10),
                metrics: flume::unbounded(),
                events: tokio::sync::broadcast::channel(10),
            }),
        };
        assert_eq!(h.admit(&EventRequest::default()).await.decision, 2);
        let mut r = request(4, None);
        r.event.as_mut().unwrap().id = vec![0];
        assert_eq!(h.admit(&r).await.decision, 2);
        assert_eq!(
            h.admit(&request(4, Some("cashuBinvalid".into())))
                .await
                .decision,
            2
        );
        assert_eq!(h.admit(&request(1, None)).await.decision, 1);
        server.abort();
    }
}

#[cfg(test)]
mod transport_tests {
    use super::*;
    #[tokio::test]
    async fn grpc_keeps_existing_event_envelope_capacity() {
        let (wallet, _mint, _url, _dir, mint_server) =
            cashu::tests::fixture(cdk::nuts::CurrencyUnit::Sat, 0).await;
        let config: Config = toml::from_str(include_str!("../gas.toml")).unwrap();
        let handler = Handler {
            state: Arc::new(State {
                config,
                wallet,
                limiter: LimiterState::with_capacity(10),
                metrics: flume::unbounded(),
                events: tokio::sync::broadcast::channel(10),
            }),
        };
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let incoming = futures::stream::try_unfold(listener, |listener| async {
            let (stream, _) = listener.accept().await?;
            Ok::<_, std::io::Error>(Some((stream, listener)))
        });
        let server = tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(authorization_service(handler))
                .serve_with_incoming(incoming)
                .await
                .unwrap();
        });
        let channel = tonic::transport::Endpoint::from_shared(format!("http://{addr}"))
            .unwrap()
            .connect()
            .await
            .unwrap();
        let mut client = tonic::client::Grpc::new(channel);
        client.ready().await.unwrap();
        let request = EventRequest {
            event: Some(ga::Event {
                id: vec![3; 32],
                kind: 1,
                content: "x".repeat(300_000),
                ..Default::default()
            }),
            ..Default::default()
        };
        let reply: tonic::Response<EventReply> = client
            .unary(
                tonic::Request::new(request),
                http::uri::PathAndQuery::from_static("/nauthz.Authorization/EventAdmit"),
                tonic::codec::ProstCodec::default(),
            )
            .await
            .unwrap();
        assert_eq!(reply.into_inner().decision, 1);
        server.abort();
        mint_server.abort();
    }
}

#[cfg(test)]
#[path = "gas_tags_tests.rs"]
mod gas_tags_tests;
