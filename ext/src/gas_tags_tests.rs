use super::gas::{EventInfos, EventTag, EventTags};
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
