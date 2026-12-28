use super::*;
use cashu_wallet::store::impl_redb::{redb, Redb};
use cashu_wallet::wallet::HttpOptions;
use futures::FutureExt;
use prost::Message;
use tonic::transport::server::TcpConnectInfo;

fn request<T>(message: T) -> tonic::Request<T> {
    let mut request = tonic::Request::new(message);
    request.extensions_mut().insert(TcpConnectInfo {
        local_addr: None,
        remote_addr: Some("127.0.0.1:12345".parse().unwrap()),
    });
    request
}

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

#[tokio::test]
async fn event_admit_forwards_outer_metadata_on_the_existing_subscription() {
    let config = toml::from_str(
        r#"
        listen = "127.0.0.1:0"
        enabled = true
        database = "unused"
        timeout_ms = 100
        kinds = [4]

        [fee]
        unit = "sat"
        mints = []
        maxsize = 100
        prices = [{ min = 0, max = 100, price = 1 }]

        [limits.cashu_failed]
        secs = 1
        allow = 3
        "#,
    )
    .unwrap();
    let database = redb::Database::builder()
        .create_with_backend(redb::backends::InMemoryBackend::new())
        .unwrap();
    let wallet = UniWallet::new(
        Redb::new(database, Default::default()).unwrap(),
        HttpOptions::new(),
    );
    let handler = Handler {
        state: Arc::new(State {
            config,
            wallet,
            metrics: flume::unbounded(),
            limiter: LimiterState::with_capacity(10),
            events: tokio::sync::broadcast::channel(10),
        }),
    };
    let mut events = handler
        .events(request(EventsRequest::default()))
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
            .event_admit(request(EventRequest {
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
            .event_admit(request(EventRequest {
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
            .event_admit(request(EventRequest {
                event: Some(event),
                ..Default::default()
            }))
            .await
            .unwrap()
            .into_inner();
        assert_eq!(reply.decision, decision);
        assert!(events.next().now_or_never().is_none());
    }
}

#[derive(Clone, PartialEq, Message)]
struct LegacyEventInfos {
    #[prost(message, repeated, tag = "1")]
    items: Vec<LegacyEventInfo>,
}

#[derive(Clone, PartialEq, Message)]
struct LegacyEventInfo {
    #[prost(string, tag = "1")]
    id: String,
    #[prost(string, repeated, tag = "2")]
    to: Vec<String>,
}

#[test]
fn subscription_event_info_preserves_wire_compatibility_and_presence() {
    let legacy = LegacyEventInfos {
        items: vec![LegacyEventInfo {
            id: "id".into(),
            to: vec!["first".into(), "second".into()],
        }],
    };
    let mut batch = EventInfos::decode(legacy.encode_to_vec().as_slice()).unwrap();
    assert_eq!(batch.items[0].id, legacy.items[0].id);
    assert_eq!(batch.items[0].to, legacy.items[0].to);
    assert_eq!(batch.items[0].kind, None);
    assert_eq!(batch.items[0].mute, None);
    assert!(batch.items[0].tags.is_none());
    assert!(batch.items[0].author_pubkey.is_none());

    for (kind, mute) in [(1059, true), (0, false)] {
        batch.items[0].kind = Some(kind);
        batch.items[0].mute = Some(mute);
        batch.items[0].author_pubkey = (kind == 1059).then(|| vec![0xab; 32]);
        let wire = batch.encode_to_vec();
        assert_eq!(EventInfos::decode(wire.as_slice()).unwrap(), batch);
        assert_eq!(LegacyEventInfos::decode(wire.as_slice()).unwrap(), legacy);
    }
}
