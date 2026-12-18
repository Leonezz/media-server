use tokio_util::bytes::{Bytes, BytesMut};
use wire_codec::{WireDecode, WireEncode, WireFrame};

use crate::{
    errors::MoqFormatError,
    primitives::{GroupId, Location, ObjectId, SubscriberPriority},
    transport::{
        error_codes::RequestErrorCode,
        params::{GroupOrder, SubscriptionFilter},
    },
};

use super::*;

#[test]
fn raw_extraction_and_frame_decoder_agree_on_partial_headers_and_payloads() {
    // Two-byte SETUP type, u16 payload length, payload, then another frame.
    let data = [0x6f, 0x00, 0, 2, 0, 0, 0x15, 0, 1, 42];
    for len in 0..6 {
        let mut buf = BytesMut::from(&data[..len]);
        let expected = (len >= 4).then_some(6);
        assert_eq!(
            ControlStreamMessage::peek_frame_len(&buf).unwrap(),
            expected
        );
        assert!(try_extract_raw_frame(&mut buf).unwrap().is_none());
        assert_eq!(buf.as_ref(), &data[..len]);
    }
    let mut buf = BytesMut::from(&data[..]);
    let (kind, payload) = try_extract_raw_frame(&mut buf).unwrap().unwrap();
    assert_eq!(kind, MSG_SETUP);
    assert_eq!(&payload[..], &[0, 0]);
    assert_eq!(
        ControlStreamMessage::try_decode(&mut buf).unwrap(),
        Some(ControlStreamMessage::MaxRequestId(RequestId(42)))
    );
    assert!(buf.is_empty());
}

#[test]
fn malformed_bounded_payloads_keep_stream_and_field_context() {
    assert!(matches!(
        ControlStreamMessage::decode_exact(Bytes::from_static(&[0x15, 0, 2, 5])),
        Err(MoqFormatError::UnexpectedEof {
            field: "control.message_payload",
            ..
        })
    ));
    assert!(matches!(
        RequestStreamMessage::decode_exact(Bytes::from_static(&[0x16, 0, 0])),
        Err(MoqFormatError::UnexpectedEof {
            field: "fetch.request_id",
            ..
        })
    ));
    assert!(matches!(
        RequestStreamMessage::decode_exact(Bytes::from_static(&[0x1e,0,2,0,2])),
        Err(MoqFormatError::ProtocolViolation(reason)) if reason.contains("publish_ok.forward")
    ));
    assert!(matches!(
        ControlStreamMessage::decode_exact(Bytes::from_static(&[0x15,0,2,5,6])),
        Err(MoqFormatError::ProtocolViolation(reason)) if reason.contains("trailing bytes in control")
    ));
    assert!(matches!(
        RequestStreamMessage::decode_exact(Bytes::from_static(&[0x0b,0,5,1,0,0,0,1])),
        Err(MoqFormatError::ProtocolViolation(reason)) if reason.contains("trailing bytes in request")
    ));
}

#[test]
fn joining_fetch_and_publish_responses_keep_wire_types_and_request_ids() {
    let request_id = RequestId(80);
    let joining_request_id = RequestId(13);
    let fetch = |mode| {
        RequestStreamMessage::Fetch(FetchRequest {
            request_id,
            subscriber_priority: SubscriberPriority(16),
            group_order: GroupOrder::Ascending,
            mode,
            parameters: vec![],
        })
    };
    for (kind, message) in [
        (
            MSG_FETCH,
            fetch(FetchMode::RelativeJoining {
                joining_request_id,
                joining_start_offset: 200,
            }),
        ),
        (
            MSG_FETCH,
            fetch(FetchMode::AbsoluteJoining {
                joining_request_id,
                joining_start_group: GroupId(10),
            }),
        ),
        (
            MSG_FETCH_OK,
            RequestStreamMessage::FetchOk(FetchOkMessage {
                request_id,
                group_order: GroupOrder::Descending,
                end_of_track: true,
                end_location: Location {
                    group: GroupId(9),
                    object: ObjectId(42),
                },
                parameters: vec![],
            }),
        ),
        (
            MSG_PUBLISH_OK,
            RequestStreamMessage::PublishOk(PublishOkMessage {
                request_id,
                forward: false,
                subscriber_priority: SubscriberPriority(16),
                group_order: GroupOrder::Ascending,
                filter: SubscriptionFilter::LatestObject,
                parameters: vec![],
            }),
        ),
        (
            MSG_PUBLISH_DONE,
            RequestStreamMessage::PublishDone(PublishDoneMessage {
                request_id,
                status_code: RequestErrorCode::GoingAway,
                stream_count: 6,
                reason_phrase: "closed".into(),
            }),
        ),
    ] {
        let wire = message.encode_to_bytes().unwrap();
        assert_eq!(u64::from(wire[0]), kind);
        assert_eq!(&wire[3..5], &[0x40, 80]);
        let decoded = RequestStreamMessage::decode_exact(wire).unwrap();
        assert_eq!(decoded.request_id(), request_id);
        assert_eq!(decoded, message);
    }
}
