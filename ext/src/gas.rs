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
use cashu::CashuWallet;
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
use metrics::{LimiterState, Metric, MetricsMpmc};
use std::sync::Arc;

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
fn deny(message: &str) -> EventReply {
    EventReply {
        decision: 2,
        message: Some(message.into()),
    }
}
impl Handler {
    async fn admit(&self, request: &EventRequest) -> EventReply {
        let Some(event) = request.event.as_ref() else {
            return deny("empty event");
        };
        if event.id.len() != 32 {
            return deny("event ID must contain 32 bytes");
        }
        let conf = &self.state.config;
        let id = faster_hex::hex_string(&event.id);
        // Free kinds never consume an attached ticket. Disabled gas fails closed
        // for configured paid kinds; it is not a free-publication switch.
        if conf.charged(event.kind) {
            if !conf.enabled {
                return deny("payment admission unavailable");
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
                    return deny("original payment unresolved; retry the same event")
                }
                Ok(None) => {}
                Err(_) => return deny("payment status unavailable"),
            }
            let Some(token) = event.cashu.as_ref().filter(|t| !t.is_empty()) else {
                return deny("please pay by cashu");
            };
            let parsed = match cashu::parse_token(token, &conf.input) {
                Ok(p) => p,
                Err(_) => return deny("invalid cashu token"),
            };
            let price = match conf.price_for(event.kind, &parsed.mint, &parsed.unit.to_string()) {
                Ok(p) => p,
                Err(_) => return deny("payment mint, unit or kind is not accepted"),
            };
            let mint = parsed.mint.to_string();
            let unit = parsed.unit.to_string();
            let ip = request.ip_addr();
            if self.state.limiter.cashu_failed_check(ip, &conf.limits) {
                return deny("payment rate limit exceeded");
            }
            if conf.batch.enabled {
                if self
                    .state
                    .wallet
                    .enqueue(id, parsed, price, &conf.batch)
                    .await
                    .is_err()
                {
                    self.state.limiter.cashu_failed_count(ip, &conf.limits);
                    return deny("payment admission unavailable; retry the same event");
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
                Err(_) => {
                    self.state.limiter.cashu_failed_count(ip, &conf.limits);
                    return deny("payment unconfirmed; retry the same event");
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
