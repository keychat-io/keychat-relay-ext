use super::gas::{EventInfo, EventInfos, EventTag, EventTags};
use prost::Message;

#[derive(Clone, PartialEq, Message)]
struct PreviousEventInfos {
    #[prost(message, repeated, tag = "1")]
    items: Vec<PreviousEventInfo>,
}

#[derive(Clone, PartialEq, Message)]
struct PreviousEventInfo {
    #[prost(string, tag = "1")]
    id: String,
    #[prost(string, repeated, tag = "2")]
    to: Vec<String>,
    #[prost(uint32, optional, tag = "3")]
    kind: Option<u32>,
    #[prost(bool, optional, tag = "4")]
    mute: Option<bool>,
}

#[test]
fn subscription_tags_preserve_presence_and_previous_wire_fields() {
    let previous = PreviousEventInfos {
        items: vec![PreviousEventInfo {
            id: "id".into(),
            to: vec!["recipient".into()],
            kind: Some(1059),
            mute: Some(true),
        }],
    };
    let mut batch = EventInfos::decode(previous.encode_to_vec().as_slice()).unwrap();
    assert!(batch.items[0].tags.is_none());

    for tags in [
        EventTags::default(),
        EventTags {
            entries: vec![EventTag::default()],
        },
    ] {
        batch.items[0].tags = Some(tags);
        let wire = batch.encode_to_vec();
        assert!(EventInfos::decode(wire.as_slice()).unwrap() == batch);
        assert_eq!(
            PreviousEventInfos::decode(wire.as_slice()).unwrap(),
            previous
        );
    }
}

#[derive(Clone, PartialEq, Message)]
struct PreviousTaggedEventInfo {
    #[prost(string, tag = "1")]
    id: String,
    #[prost(string, repeated, tag = "2")]
    to: Vec<String>,
    #[prost(uint32, optional, tag = "3")]
    kind: Option<u32>,
    #[prost(bool, optional, tag = "4")]
    mute: Option<bool>,
    #[prost(message, optional, tag = "5")]
    tags: Option<EventTags>,
}

#[test]
fn subscription_author_is_raw_field_six_and_preserves_previous_wire_fields() {
    let previous = PreviousTaggedEventInfo {
        id: "id".into(),
        to: vec!["recipient".into()],
        kind: Some(1059),
        mute: Some(true),
        tags: Some(EventTags {
            entries: vec![EventTag {
                values: vec!["p".into(), "recipient".into()],
            }],
        }),
    };
    let old_wire = previous.encode_to_vec();
    let mut info = EventInfo::decode(old_wire.as_slice()).unwrap();
    assert_eq!(info.author_pubkey, None);
    assert_eq!(info.encode_to_vec(), old_wire);

    let author: Vec<u8> = (0xe0..=0xff).collect();
    let mut expected_wire = old_wire;
    expected_wire.extend([0x32, 32]); // Field 6, length-delimited, 32 bytes.
    expected_wire.extend(&author);
    info.author_pubkey = Some(author);
    let wire = info.encode_to_vec();
    assert_eq!(wire, expected_wire);
    assert_eq!(EventInfo::decode(wire.as_slice()).unwrap(), info);
    assert_eq!(
        PreviousTaggedEventInfo::decode(wire.as_slice()).unwrap(),
        previous
    );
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
