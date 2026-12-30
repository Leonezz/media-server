//! Independent -23 vectors. Do not generate the expected bytes with the
//! writer under test, especially for the vi64 transitions at 64 and 128.
use bytes::{Bytes, BytesMut};
use wire_codec::{
    BitHit, BitSpan, ByteWriter, NodeStatus, SyntaxTree, SyntaxValue, WireCodecError, WireDecode,
    WireEncode, WireFrame, WireInspect,
};

use crate::{
    errors::MoqFormatError,
    primitives::{
        GroupId, Location, ObjectId, PublisherPriority, RequestId, SubscriberPriority, TrackAlias,
    },
    tests::INTEROP,
    transport::{
        error_codes::{PublishDoneCode, RequestErrorCode, SessionErrorCode, StreamResetErrorCode},
        kvp::RawKeyValuePair,
        params::{
            AuthToken, GroupOrder, LocationFilter, MessageParameter, SetupOption,
            TrackPropertySummary,
        },
    },
};

use super::*;

fn coverage(tree: &SyntaxTree, len: usize) {
    assert_eq!(tree.root().unwrap().span, BitSpan::from_byte_range(0, len));
    assert!(!tree.is_partial());
    for parent in &tree.nodes {
        let mut end = parent.span.start;
        for child in tree
            .nodes
            .iter()
            .filter(|n| n.parent == Some(parent.id) && n.span.wire_bits() != 0)
        {
            assert_eq!(child.span.start, end, "gap at {}", tree.node_path(child.id));
            assert!(child.span.end <= parent.span.end);
            end = child.span.end;
        }
        if end != parent.span.start {
            assert_eq!(
                end,
                parent.span.end,
                "unclaimed tail at {}",
                tree.node_path(parent.id)
            );
        }
    }
}

fn check_request(raw: &[u8]) -> RequestStreamMessage {
    let message = RequestStreamMessage::decode_exact(raw).unwrap();
    let inspected = RequestStreamMessage::inspect_slice(raw);
    assert_eq!(inspected.parsed.unwrap(), message);
    coverage(&inspected.tree, raw.len());
    assert_eq!(message.encode_to_bytes().unwrap().as_ref(), raw);
    for split in 0..raw.len() {
        let prefix = &raw[..split];
        let mut rx = BytesMut::from(prefix);
        assert_eq!(RequestStreamMessage::try_decode(&mut rx).unwrap(), None);
        assert_eq!(rx.as_ref(), prefix);
        let error = RequestStreamMessage::decode_exact(prefix).unwrap_err();
        let report = RequestStreamMessage::inspect_slice(prefix);
        assert_eq!(
            report.parsed.unwrap_err().session_error_code(),
            error.session_error_code()
        );
        assert_eq!(
            RequestStreamMessage::decode_exact(crate::transport::SplitBytes(prefix, &raw[split..]))
                .unwrap(),
            message
        );
    }
    let extended = Bytes::from([raw, INTEROP.request_ok.as_slice()].concat());
    assert_eq!(
        RequestStreamMessage::peek_frame_len(&extended).unwrap(),
        Some(raw.len())
    );
    let (parsed, rest) = RequestStreamMessage::decode_prefix(extended.clone()).unwrap();
    let (report, suffix) = RequestStreamMessage::inspect_prefix(extended.clone());
    assert_eq!(report.parsed.unwrap(), parsed);
    assert_eq!(parsed, message);
    assert_eq!(suffix, rest);
    assert_eq!(rest.as_ref(), INTEROP.request_ok.as_slice());
    assert!(RequestStreamMessage::decode_exact(extended.clone()).is_err());
    assert!(
        RequestStreamMessage::inspect_slice(&extended)
            .parsed
            .is_err()
    );
    message
}

fn invalid_request(raw: &[u8], expected: SessionErrorCode) {
    let report = RequestStreamMessage::inspect_slice(raw);
    for error in [
        RequestStreamMessage::decode_exact(raw).unwrap_err(),
        report.parsed.unwrap_err(),
    ] {
        assert_eq!(error.session_error_code(), expected, "{raw:02x?}, {error}");
    }
}

#[test]
fn setup_options_are_delta_kvps_bounded_by_the_entire_frame() {
    for raw in [
        INTEROP.setup.as_slice(),
        INTEROP.studio_setup.as_slice(),
        INTEROP.setup_max.as_slice(),
        &[0xaf, 0, 3, 7, 1, 0xff],
        &[0xaf, 0, 9, 6, 1, 2, 2, 1, 3, 0xc0, 0xff, 0xff],
        &[0xaf, 0, 11, 1, 2, b'/', b'a', 4, 2, b'a', b'b', 2, 1, b'v'],
    ] {
        let report = ControlStreamMessage::inspect_slice(raw);
        let msg = report.parsed.unwrap();
        coverage(&report.tree, raw.len());
        assert_eq!(ControlStreamMessage::decode_exact(raw).unwrap(), msg);
        assert_eq!(msg.encode_to_bytes().unwrap().as_ref(), raw);
        for split in 0..raw.len() {
            let (prefix, rest) = raw.split_at(split);
            let mut rx = BytesMut::from(prefix);
            assert_eq!(ControlStreamMessage::try_decode(&mut rx).unwrap(), None);
            assert_eq!(&rx[..], prefix);
            assert_eq!(
                ControlStreamMessage::decode_exact(crate::transport::SplitBytes(prefix, rest))
                    .unwrap(),
                msg
            );
            assert_eq!(
                ControlStreamMessage::inspect_slice(prefix)
                    .parsed
                    .unwrap_err()
                    .session_error_code(),
                ControlStreamMessage::decode_exact(prefix)
                    .unwrap_err()
                    .session_error_code()
            );
        }
        let ControlStreamMessage::Setup(setup) = msg else {
            panic!()
        };
        assert_eq!(setup.max_control_message_size(), 65535);
        assert_eq!(setup.max_auth_token_cache_size(), 0);
        assert_eq!(setup.max_request_updates(), if raw[2] == 9 { 2 } else { 0 });
        assert_eq!(setup.max_filter_ranges(), if raw[2] == 9 { 1 } else { 0 });
        if raw == INTEROP.studio_setup {
            assert_eq!(setup.implementation(), Some("yams-studio-web/0.1.0"));
            assert!(setup.path().is_none() && setup.authority().is_none());
        }
        if raw[2] == 3 {
            assert_eq!(setup.implementation(), None);
            assert!(matches!(setup.options.as_slice(), [
                SetupOption::MoqtImplementation(s)
            ] if s.as_ref() == [0xff]));
        }
        if raw[2] == 11 {
            assert_eq!(setup.path(), Some("/a"));
            assert_eq!(setup.authority(), Some("ab"));
            let authority = report
                .tree
                .find_by_path("message_payload.options.entry[1].resolved_key")
                .unwrap();
            assert_eq!(authority.meaning.as_deref(), Some("AUTHORITY"));
            assert_eq!(setup.implementation(), Some("v"));
        }
    }
    for raw in &INTEROP.truncated_setup {
        let mut pending = BytesMut::from(raw.as_slice());
        assert_eq!(
            ControlStreamMessage::try_decode(&mut pending).unwrap(),
            None
        );
        assert_eq!(pending.as_ref(), raw);
        assert!(ControlStreamMessage::decode_exact(raw.as_slice()).is_err());
        assert!(ControlStreamMessage::inspect_slice(raw).parsed.is_err());
    }
    // Unknown options MUST be ignored even when repeated.
    let raw = [0xaf, 0, 4, 2, 1, 0, 2];
    let ControlStreamMessage::Setup(setup) = ControlStreamMessage::decode_exact(&raw[..]).unwrap()
    else {
        panic!()
    };
    assert!(matches!(
        setup.options.as_slice(),
        [SetupOption::Unknown(_), SetupOption::Unknown(_)]
    ));
    assert_eq!(setup.max_filter_ranges(), 0);
    for (raw, expected) in [
        (
            &[0xaf, 0, 3, 9, 1, 0][..],
            SessionErrorCode::MalformedKeyValue,
        ),
        (
            INTEROP.setup_size_trailing.as_slice(),
            SessionErrorCode::MalformedKeyValue,
        ),
        (&[0xaf, 0, 4, 8, 1, 0, 2], SessionErrorCode::InvalidField),
        (
            &[0xaf, 0, 4, 1, 2, b'/', b'%'],
            SessionErrorCode::MalformedPath,
        ),
        (
            &[0xaf, 0, 5, 5, 3, b'a', b':', b'x'],
            SessionErrorCode::MalformedAuthority,
        ),
        (
            &[0xaf, 0, 4, 3, 2, 2, 0x80],
            SessionErrorCode::MalformedAuthToken,
        ),
        (&[0x15, 1, 1], SessionErrorCode::UnexpectedMessage),
        (&[0x10, 3, 0, 0, 0], SessionErrorCode::MalformedMessage),
    ] {
        let err = ControlStreamMessage::decode_exact(raw).unwrap_err();
        assert_eq!(err.session_error_code(), expected, "{raw:02x?}");
        assert_eq!(
            ControlStreamMessage::inspect_slice(raw)
                .parsed
                .unwrap_err()
                .session_error_code(),
            expected
        );
    }
}

#[test]
fn token_type_zero_selects_an_unregistered_format_by_agreement() {
    let raw = [3, 0, 0xff];
    let report = AuthToken::inspect_slice(&raw);
    assert_eq!(
        report.parsed.unwrap(),
        AuthToken::decode_exact(&raw[..]).unwrap()
    );
    coverage(&report.tree, raw.len());
    let kind = report.tree.find_by_path("token_type").unwrap();
    assert_eq!(kind.span, BitSpan::from_byte_range(1, 2));
    let info = kind.value_info().unwrap();
    assert_eq!(info.status, wire_codec::ValueStatus::Reserved);
    let summary = info.summary.unwrap();
    assert!(summary.contains("unregistered") && summary.contains("out of band"));
    let table = kind.desc.semantics.values.unwrap();
    assert!(table.lookup(1).is_none());
    assert_eq!(
        table.lookup(0x9d).unwrap().status,
        wire_codec::ValueStatus::Reserved
    );
}

#[test]
fn nested_authorization_tokens_are_bounded_and_redacted() {
    for raw in [
        &[0, 0x80, 0x80][..],
        &[1, 9, 1, b'a', b'b'],
        &[2, 7],
        &[3, 1, b'c'],
    ] {
        let token = AuthToken::decode_exact(raw).unwrap();
        assert_eq!(token.encode_to_bytes().unwrap().as_ref(), raw);
        let report = AuthToken::inspect_slice(raw);
        assert_eq!(report.parsed.unwrap(), token);
        let operation = report
            .tree
            .find_by_path("alias_type")
            .unwrap()
            .value_info()
            .unwrap();
        assert_eq!(
            operation.label,
            ["DELETE", "REGISTER", "USE_ALIAS", "USE_VALUE"][raw[0] as usize]
        );
        coverage(&report.tree, raw.len());
    }
    let setup = b"\xaf\x00\x0b\x03\x09\x03\x01PRIVATE";
    let inspected = ControlStreamMessage::inspect_slice(setup);
    let message = inspected.parsed.unwrap();
    assert!(!format!("{message:?}").contains("PRIVATE"));
    coverage(&inspected.tree, setup.len());
    let credential = inspected
        .tree
        .find_by_path("message_payload.options.entry[0].value.token_value")
        .unwrap();
    assert_eq!(credential.coding, wire_codec::BitCoding::Blob);
    assert_eq!(
        credential.desc.semantics.domain,
        Some(wire_codec::ValueDomain::Bytes)
    );
    assert_eq!(
        credential.value,
        SyntaxValue::BytesRange { start: 7, len: 7 }
    );
    assert!(credential.meaning.is_none());
    assert!(!format!("{:?}", inspected.tree).contains("PRIVATE"));
    let node = inspected
        .tree
        .find_by_path("message_payload.options.entry[0].value.token_type")
        .unwrap();
    assert_eq!(node.span, BitSpan::from_byte_range(6, 7));
    assert_eq!(
        inspected.tree.node_at_bit(node.span.start),
        BitHit::Node(node.id)
    );
    // Two legal AUTHORIZATION_TOKEN instances, with different values.
    let msg = check_request(&[2, 12, 0, 2, 3, 3, 3, 9, b'a', 0, 3, 3, 9, b'b']);
    assert_eq!(msg.parameters().len(), 2);
    invalid_request(
        &[2, 7, 0, 1, 3, 3, 2, 1, 0],
        SessionErrorCode::MalformedAuthToken,
    );
}

#[test]
fn every_request_initiator_carries_a_request_id() {
    for (raw, expected) in [
        (&[3, 5, 64, 0, 1, b't', 0][..], MSG_SUBSCRIBE),
        (&[6, 3, 64, 0, 0], MSG_PUBLISH_NAMESPACE),
        (&[0x50, 3, 64, 0, 0], MSG_SUBSCRIBE_NAMESPACE),
        (&[0x51, 3, 64, 0, 0], MSG_SUBSCRIBE_TRACKS),
        (&[0x1d, 6, 64, 0, 1, b't', 7, 0], MSG_PUBLISH),
        (&[0x16, 5, 64, 0, 1, b't', 0], MSG_FETCH),
        (&[0x0d, 5, 64, 0, 1, b't', 0], MSG_TRACK_STATUS),
    ] {
        let msg = check_request(raw);
        assert_eq!(msg.request_id(), Some(RequestId(64)));
        assert!(msg.is_request_initiator());
        assert_eq!(msg.message_type(), expected);
    }
    let update = check_request(&[2, 3, 0x80, 0x80, 0]);
    assert_eq!(update.request_id(), Some(RequestId(128)));
    assert!(!update.is_request_initiator());
}

#[test]
fn namespace_discovery_retains_opaque_prefixes_suffixes_and_filter_scopes() {
    // SUBSCRIBE_TRACKS #128, ["a", 0x0062], DYNAMIC_GROUPS in [1, 1],
    // with INCLUDE_PROPERTIES disabled. The second key is a delta of 12.
    let raw = [
        0x51, 17, 0x80, 0x80, 2, 1, b'a', 2, 0, b'b', 2, 0x29, 4, 7, 0x30, 1, 0, 12, 0,
    ];
    let message = check_request(&raw);
    assert_eq!(message.message_name(), "SUBSCRIBE_TRACKS");
    assert_eq!(message.validate_filter_ranges(1), Ok(()));
    let RequestStreamMessage::SubscribeTracks(request) = &message else {
        panic!()
    };
    assert_eq!(request.request_id, RequestId(128));
    assert_eq!(request.namespace_prefix.0[1].as_ref(), [0, b'b']);
    assert!(!request.include_properties());
    let MessageParameter::TrackPropertyFilter(Some(filter)) = &request.parameters[0] else {
        panic!()
    };
    assert_eq!(filter.set_id, 7);
    assert_eq!(filter.property_type, Some(0x30));
    assert!(filter.matches(1) && !filter.matches(0) && !filter.matches(2));
    let report = RequestStreamMessage::inspect_slice(&raw);
    assert_eq!(report.parsed.unwrap(), message);
    for (path, offset, expected) in [
        (
            "message_payload.namespace_prefix.segment[1]",
            8,
            &[0, b'b'][..],
        ),
        (
            "message_payload.parameters.parameter[0].value.set_id",
            13,
            &[7],
        ),
        (
            "message_payload.parameters.parameter[0].value.property_type",
            14,
            &[0x30],
        ),
        (
            "message_payload.parameters.parameter[0].value.ranges[0].start_delta",
            15,
            &[1],
        ),
        (
            "message_payload.parameters.parameter[0].value.ranges[0].end_delta",
            16,
            &[0],
        ),
        (
            "message_payload.parameters.parameter[1].type_delta",
            17,
            &[12],
        ),
    ] {
        let node = report
            .tree
            .find_by_path(path)
            .unwrap_or_else(|| panic!("missing {path}"));
        assert_eq!(
            node.span,
            BitSpan::from_byte_range(offset, offset + expected.len())
        );
        assert_eq!(&raw[node.span.byte_range()], expected);
        assert_eq!(
            report.tree.node_at_bit(node.span.start),
            BitHit::Node(node.id)
        );
    }

    let RequestStreamMessage::Namespace(added) = check_request(&[8, 5, 1, 2, 0xff, 0, 0]) else {
        panic!()
    };
    let RequestStreamMessage::NamespaceDone(removed) = check_request(&[0x0e, 4, 1, 2, 0xff, 0])
    else {
        panic!()
    };
    let skipped = [0x0f, 7, 1, 2, 0xff, 0, 2, b'x', b'v'];
    let RequestStreamMessage::PublishSkipped(skipped_message) = check_request(&skipped) else {
        panic!()
    };
    assert_eq!(removed.namespace_suffix, added.namespace_suffix);
    assert_eq!(
        skipped_message.track_suffix.namespace,
        added.namespace_suffix
    );
    assert_eq!(skipped_message.track_suffix.name.as_ref(), b"xv");
    let report = RequestStreamMessage::inspect_slice(&skipped);
    for (path, range) in [
        ("message_payload.track_suffix.namespace.segment[0]", 4..6),
        ("message_payload.track_suffix.name", 7..9),
    ] {
        let node = report
            .tree
            .find_by_path(path)
            .unwrap_or_else(|| panic!("missing {path}"));
        assert_eq!(node.span.byte_range(), range);
        assert_eq!(
            report.tree.node_at_bit(node.span.start),
            BitHit::Node(node.id)
        );
    }
    let update = [2, 8, 2, 1, 0x34, 2, 1, 0, 1, 0xff];
    let RequestStreamMessage::RequestUpdate(update) = check_request(&update) else {
        panic!()
    };
    assert!(update.validate_for(MSG_SUBSCRIBE_NAMESPACE).is_ok());
    assert!(update.validate_for(MSG_SUBSCRIBE_TRACKS).is_ok());
    assert!(matches!(update.parameters.as_slice(),[
        MessageParameter::TrackNamespacePrefix(prefix)
    ] if prefix.0[0].as_ref()==[0] && prefix.0[1].as_ref()==[0xff]));
    invalid_request(&[0x0e, 2, 1, 0], SessionErrorCode::InvalidTrackNamespace);
    invalid_request(
        &[0x51, 3, 0, 33, 0],
        SessionErrorCode::InvalidTrackNamespace,
    );
    invalid_request(
        &[0x50, 5, 0, 0, 1, 0x29, 0],
        SessionErrorCode::InvalidParameter,
    );
    invalid_request(
        &[2, 5, 2, 1, 0x34, 1, 0],
        SessionErrorCode::InvalidTrackNamespace,
    );
}

#[test]
fn parameter_widths_and_defaults_follow_their_defining_messages() {
    use MessageParameter as P;
    use std::time::Duration;

    // Priority 128 is one octet. A timeout of 128 is a two-octet vi64.
    let raw = [
        3, 23, 0, 0, 1, b't', 8, 2, 0x80, 0x80, 2, 0, 2, 0x80, 0xff, 0x0b, 1, 0x0f, 0x80, 2, 1,
        0x10, 64, 3, 0,
    ];
    let RequestStreamMessage::Subscribe(sub) = check_request(&raw) else {
        panic!()
    };
    assert_eq!(
        sub.parameters,
        [
            P::ObjectDeliveryTimeout(Duration::from_millis(128)),
            P::RendezvousTimeout(Duration::ZERO),
            P::SubgroupDeliveryTimeout(Duration::from_millis(255)),
            P::Paused(true),
            P::SubscriberPriority(SubscriberPriority(128)),
            P::GroupOrder(GroupOrder::Ascending),
            P::NewGroupRequest(64),
            P::IncludeProperties(false),
        ]
    );
    assert_eq!(sub.group_order(), Some(GroupOrder::Ascending));
    assert!(sub.paused() && !sub.include_properties());
    let RequestStreamMessage::Subscribe(sub) = check_request(&[3, 5, 0, 0, 1, b't', 0]) else {
        panic!()
    };
    assert_eq!(sub.group_order(), None);
    assert!(sub.include_properties() && !sub.paused());
    assert_eq!(sub.filter(), LocationFilter::None);
    let RequestStreamMessage::Fetch(fetch) = check_request(&[0x16, 7, 0, 0, 1, b't', 1, 10, 0])
    else {
        panic!()
    };
    assert_eq!(fetch.group_order(), GroupOrder::Ascending);
    assert_eq!(fetch.parameters, [P::FillTimeout(Duration::ZERO)]);
    let raw = [
        0x1d, 15, 1, 0, 1, b't', 7, 3, 8, 0x80, 0x81, 1, 1, 2, 0x2d, 0x80, 0x80,
    ];
    let RequestStreamMessage::Publish(publish) = check_request(&raw) else {
        panic!()
    };
    assert_eq!(
        publish.parameters,
        [
            P::Expires(Duration::from_millis(129)),
            P::LargestObject(Location {
                group: GroupId(1),
                object: ObjectId(2)
            }),
            P::SubscribeTracksId(RequestId(128)),
        ]
    );
}

#[test]
fn studio_requests_keep_priority_octets_distinct_from_vi64_ids_and_nested_filters() {
    use crate::primitives::{FullTrackName, TrackNamespace};
    use MessageParameter as P;

    let track = FullTrackName::new(
        TrackNamespace::new(vec![Bytes::from_static(b"a")]).unwrap(),
        "b",
    );
    let fill = P::FillParameters(vec![P::LocationFilter(LocationFilter::RelativeStart {
        groups: 1,
    })]);
    let RequestStreamMessage::Subscribe(sub) = check_request(&INTEROP.subscribe) else {
        panic!()
    };
    assert_eq!(sub.request_id, RequestId(128));
    assert_eq!(sub.track, track);
    assert_eq!(
        sub.parameters,
        [
            P::SubscriberPriority(SubscriberPriority(128)),
            P::LocationFilter(LocationFilter::NextObject),
            P::GroupOrder(GroupOrder::Ascending),
            fill.clone(),
        ]
    );
    let RequestStreamMessage::Publish(publish) = check_request(&INTEROP.publish) else {
        panic!()
    };
    assert_eq!(publish.request_id, RequestId(128));
    assert_eq!(publish.track, track);
    assert_eq!(publish.track_alias, TrackAlias(64));
    assert!(publish.parameters.is_empty() && publish.track_properties.is_empty());

    let RequestStreamMessage::RequestUpdate(update) = check_request(&INTEROP.fill_update) else {
        panic!()
    };
    assert_eq!(update.request_id, RequestId(2));
    assert_eq!(
        update.parameters,
        [P::LocationFilter(LocationFilter::NextObject), fill]
    );
    update.validate_for(MSG_SUBSCRIBE).unwrap();
}

#[test]
fn shared_frame_lengths_are_consumed_at_their_encoded_width_and_bounded_before_buffering() {
    let wire = &*INTEROP;
    let mut stream = BytesMut::from(wire.non_minimal_subscribe_ok.as_slice());
    stream.extend_from_slice(&wire.request_ok);
    let response = RequestStreamMessage::try_decode(&mut stream)
        .unwrap()
        .unwrap();
    assert_eq!(stream.as_ref(), wire.request_ok.as_slice());
    assert_eq!(
        response.encode_to_bytes().unwrap().as_ref(),
        wire.subscribe_ok.as_slice()
    );
    assert!(matches!(
        response,
        RequestStreamMessage::SubscribeOk(SubscribeOkMessage {
            track_alias: TrackAlias(64),
            ..
        })
    ));
    invalid_request(
        &wire.invalid_subscribe_ok,
        SessionErrorCode::InvalidParameter,
    );
    invalid_request(
        &wire.oversized_request,
        SessionErrorCode::FieldLengthExceeded,
    );
    let mut pending = BytesMut::from(wire.truncated_request.as_slice());
    assert_eq!(
        RequestStreamMessage::try_decode(&mut pending).unwrap(),
        None
    );
    assert_eq!(pending.as_ref(), wire.truncated_request.as_slice());
    assert!(RequestStreamMessage::decode_exact(wire.truncated_request.as_slice()).is_err());
    assert!(
        RequestStreamMessage::inspect_slice(&wire.truncated_request)
            .parsed
            .is_err()
    );
}

#[test]
fn responses_and_notifications_are_correlated_only_by_stream() {
    for (raw, expected) in [
        (INTEROP.subscribe_ok.as_slice(), MSG_SUBSCRIBE_OK),
        (INTEROP.request_ok.as_slice(), MSG_REQUEST_OK),
        (INTEROP.request_error.as_slice(), MSG_REQUEST_ERROR),
        (&[8, 4, 1, 1, b'a', 0], MSG_NAMESPACE),
        (&[0x0e, 1, 0], MSG_NAMESPACE_DONE),
        (&[0x0f, 3, 0, 1, b't'], MSG_PUBLISH_SKIPPED),
        (INTEROP.publish_done.as_slice(), MSG_PUBLISH_DONE),
        (&[0x22, 4, 1, 9, 3, 7], MSG_PUBLISH_STATE_NOTIFY),
        (INTEROP.goaway.as_slice(), MSG_GOAWAY),
    ] {
        let msg = check_request(raw);
        assert_eq!(msg.request_id(), None);
        assert!(!msg.is_request_initiator());
        assert_eq!(msg.message_type(), expected);
    }
    for kind in [0x01, 0x18, 0x1e, 0x20, 0x21, 0x40, 0x41] {
        let report = RequestStreamMessage::inspect_slice(&[kind, 0]);
        assert!(report.parsed.is_err());
        let entry = report
            .tree
            .find_by_path("message_type")
            .unwrap()
            .value_info()
            .unwrap();
        assert_eq!(entry.status, wire_codec::ValueStatus::Reserved);
        invalid_request(&[kind, 0], SessionErrorCode::UnexpectedMessage);
    }
    invalid_request(&INTEROP.setup, SessionErrorCode::UnexpectedMessage);
    invalid_request(&[0x0b, 4, 2, 0, 0, 1], SessionErrorCode::MalformedMessage);
}

#[test]
fn counted_fill_parameters_reset_the_type_delta_and_do_not_share_the_location_filter() {
    let raw = [3, 14, 0, 1, 1, b'a', 1, b'b', 2, 0x21, 5, 2, 1, 0x21, 1, 1];
    let RequestStreamMessage::Subscribe(sub) = check_request(&raw) else {
        panic!()
    };
    assert_eq!(sub.filter(), LocationFilter::NextObject);
    assert_eq!(
        sub.fill_parameters(),
        Some(
            &[MessageParameter::LocationFilter(
                LocationFilter::RelativeStart { groups: 1 }
            )][..]
        )
    );
    assert!(!sub.paused());
    assert!(sub.include_properties());
    let report = RequestStreamMessage::inspect_slice(&raw);
    for (path, byte, value) in [
        (
            "message_payload.parameters.parameter[0].value.filter_type",
            10,
            5,
        ),
        ("message_payload.parameters.parameter[1].type_delta", 11, 2),
        ("message_payload.parameters.parameter[1].value.count", 12, 1),
        (
            "message_payload.parameters.parameter[1].value.parameter[0].type_delta",
            13,
            0x21,
        ),
        (
            "message_payload.parameters.parameter[1].value.parameter[0].value.filter_type",
            14,
            1,
        ),
    ] {
        let node = report
            .tree
            .find_by_path(path)
            .unwrap_or_else(|| panic!("missing {path}"));
        assert_eq!(node.span, BitSpan::from_byte_range(byte, byte + 1));
        assert_eq!(node.value, SyntaxValue::UInt(value));
        assert_eq!(
            report.tree.node_at_bit(node.span.start),
            BitHit::Node(node.id)
        );
    }
    // FILL_PARAMETERS with no overrides still requests a fill.
    let RequestStreamMessage::Subscribe(sub) = check_request(&[3, 7, 0, 0, 1, b'a', 1, 0x23, 0])
    else {
        panic!()
    };
    assert_eq!(sub.fill_parameters(), Some(&[][..]));
}

#[test]
fn location_filter_forms_have_explicit_delta_and_open_end_semantics() {
    let start = Location {
        group: GroupId(4),
        object: ObjectId(5),
    };
    let end = Location {
        group: GroupId(7),
        object: ObjectId(6),
    };
    for (raw, expected) in [
        (&[0][..], LocationFilter::None),
        (&[1, 2], LocationFilter::RelativeStart { groups: 2 }),
        (&[2, 4, 5], LocationFilter::AbsoluteStart { start }),
        (
            &[3, 4, 5, 3],
            LocationFilter::AbsoluteGroupRange {
                start,
                end_group: GroupId(7),
            },
        ),
        (
            &[4, 4, 5, 3, 6],
            LocationFilter::AbsoluteRange { start, end },
        ),
        (&[5], LocationFilter::NextObject),
    ] {
        assert_eq!(LocationFilter::decode_exact(raw).unwrap(), expected);
        assert_eq!(LocationFilter::inspect_slice(raw).parsed.unwrap(), expected);
        assert_eq!(expected.encode_to_bytes().unwrap().as_ref(), raw);
    }
    let RequestStreamMessage::Fetch(fetch) =
        check_request(&[0x16, 13, 1, 0, 1, b't', 2, 0x20, 0xff, 1, 4, 4, 5, 3, 6])
    else {
        panic!()
    };
    assert_eq!(fetch.subscriber_priority(), SubscriberPriority(255));
    assert_eq!(fetch.filter(), LocationFilter::AbsoluteRange { start, end });
    let raw = [
        3, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0, 1,
    ];
    let err = LocationFilter::decode_exact(&raw[..]).unwrap_err();
    assert_eq!(
        err.session_error_code(),
        SessionErrorCode::DeltaEncodingOverflow
    );
}

#[test]
fn scopes_reject_unknown_duplicate_and_invalid_values_on_the_correct_field() {
    for raw in [
        &[2, 4, 0, 1, 0x30, 0][..],            // unassigned message parameter
        &[2, 6, 0, 2, 0x11, 1, 0, 1],          // duplicate PAUSED
        &[2, 4, 0, 1, 0x11, 2],                // PAUSED is not a bit mask
        &[2, 4, 0, 1, 0x21, 6],                // unknown Location Filter form
        &[2, 6, 0, 1, 0x23, 1, 0x23, 0],       // nested FILL_PARAMETERS
        &[2, 6, 0, 1, 0x23, 1, 0x11, 0],       // PAUSED is not a fill setting
        &[0x16, 7, 0, 0, 1, b't', 1, 0x23, 0], // FETCH cannot request a fill
        &[0x0d, 7, 0, 0, 1, b't', 1, 0x20, 0], // TRACK_STATUS has no priority
        &[0x50, 5, 0, 0, 1, 0x35, 1],          // SUBSCRIBE_NAMESPACE cannot select properties
        &[0x51, 5, 0, 0, 1, 0x35, 2],          // invalid INCLUDE_PROPERTIES value
        &[4, 4, 0, 1, 0x11, 0],                // SUBSCRIBE_OK cannot set PAUSED
    ] {
        invalid_request(raw, SessionErrorCode::InvalidParameter);
    }
    let raw = [2, 6, 0, 2, 0x11, 1, 0, 1];
    let report = RequestStreamMessage::inspect_slice(&raw);
    let node = report
        .tree
        .find_by_path("message_payload.parameters.parameter[1].type_delta")
        .unwrap();
    assert_eq!(node.status, NodeStatus::Invalid);
    assert_eq!(node.span, BitSpan::from_byte_range(6, 7));
    assert_eq!(
        report
            .tree
            .find_by_path("message_payload.request_id")
            .unwrap()
            .value,
        SyntaxValue::UInt(0)
    );
    invalid_request(
        &[
            2, 13, 0, 2, 0x11, 1, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff,
        ],
        SessionErrorCode::DeltaEncodingOverflow,
    );
}

#[test]
fn request_binding_restricts_updates_and_ok_bodies() {
    let RequestStreamMessage::RequestUpdate(update) = check_request(&[2, 4, 2, 1, 0x34, 0]) else {
        panic!()
    };
    assert!(update.validate_for(MSG_SUBSCRIBE_NAMESPACE).is_ok());
    assert!(update.validate_for(MSG_SUBSCRIBE_TRACKS).is_ok());
    for kind in [
        MSG_SUBSCRIBE,
        MSG_PUBLISH,
        MSG_FETCH,
        MSG_TRACK_STATUS,
        MSG_PUBLISH_NAMESPACE,
    ] {
        assert!(update.validate_for(kind).is_err());
    }
    let RequestStreamMessage::RequestOk(ok) = check_request(&[7, 4, 1, 9, 3, 4]) else {
        panic!()
    };
    assert_eq!(
        ok.largest_object(),
        Some(Location {
            group: GroupId(3),
            object: ObjectId(4)
        })
    );
    for kind in [MSG_FETCH, MSG_TRACK_STATUS, MSG_REQUEST_UPDATE] {
        assert!(ok.validate_for(kind).is_ok());
    }
    for kind in [
        MSG_SUBSCRIBE,
        MSG_PUBLISH,
        MSG_PUBLISH_NAMESPACE,
        MSG_SUBSCRIBE_TRACKS,
    ] {
        assert!(ok.validate_for(kind).is_err());
    }
    let RequestStreamMessage::RequestOk(ok) = check_request(&[7, 3, 0, 0x30, 1]) else {
        panic!()
    };
    assert!(ok.validate_for(MSG_FETCH).is_ok());
    assert!(ok.validate_for(MSG_TRACK_STATUS).is_ok());
    assert!(matches!(
        ok.validate_for(MSG_REQUEST_UPDATE),
        Err(MoqFormatError::InvalidField(_))
    ));
}

#[test]
fn range_filter_errors_are_rejected_on_the_affected_request_only() {
    // §8.6 example, ranges 3..=5 and 10..=15.
    let raw = [2, 9, 7, 1, 0x25, 5, 1, 3, 2, 5, 5];
    let msg = check_request(&raw);
    assert!(msg.validate_filter_ranges(2).is_ok());
    assert_eq!(
        msg.validate_filter_ranges(1),
        Err(RequestErrorCode::InvalidFilter)
    );
    let [MessageParameter::SubgroupFilter(Some(filter))] = msg.parameters() else {
        panic!()
    };
    for value in 0..20 {
        assert_eq!(
            filter.matches(value),
            (3..=5).contains(&value) || (10..=15).contains(&value)
        );
    }
    // A missing final end means open-ended.
    let bytes = [2, 6, 7, 1, 0x26, 2, 9, 4];
    let open = check_request(&bytes);
    let report = RequestStreamMessage::inspect_slice(&bytes);
    let kind = report
        .tree
        .find_by_path("message_payload.parameters.parameter[0].parameter_type")
        .unwrap();
    assert_eq!(kind.value, SyntaxValue::UInt(0x26));
    assert_eq!(kind.meaning.as_deref(), Some("OBJECTID_FILTER"));
    assert_eq!(kind.value_info().unwrap().label, "OBJECTID_FILTER");
    let [MessageParameter::ObjectIdFilter(Some(filter))] = open.parameters() else {
        panic!()
    };
    assert!(filter.matches(u64::MAX));
    let clear = check_request(&[2, 4, 7, 1, 0x25, 0]);
    assert_eq!(
        clear.parameters(),
        &[MessageParameter::SubgroupFilter(None)]
    );
    assert!(clear.validate_filter_ranges(1).is_ok());
    assert_eq!(
        clear.validate_filter_ranges(0),
        Err(RequestErrorCode::InvalidFilter)
    );
    for raw in [
        &[2, 10, 7, 2, 0x25, 2, 1, 1, 0, 2, 1, 2][..], // repeated (type, set)
        &[2, 7, 7, 1, 0x27, 3, 1, 0x81, 0],            // start priority 256
        &[2, 7, 7, 1, 0x28, 3, 1, 3, 1],               // odd property key
        &[
            2, 15, 7, 1, 0x25, 11, 1, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 1,
        ],
    ] {
        let msg = RequestStreamMessage::decode_exact(raw).unwrap();
        assert_eq!(msg.request_id(), Some(RequestId(7)));
        assert_eq!(
            msg.validate_filter_ranges(32),
            Err(RequestErrorCode::InvalidFilter)
        );
        assert!(msg.encode_to_bytes().is_err());
    }
}

#[test]
fn generic_kvp_keys_do_not_assume_a_registry() {
    use wire_codec::{ByteCursor, ByteReader, RefRole, StructSchema, ValueDomain};

    use crate::transport::kvp::decode_single_stream_kvps;

    // No key registry is implied by the KVP wire grammar alone.
    struct Pairs(Vec<RawKeyValuePair>);
    impl WireInspect for Pairs {
        type Error = MoqFormatError;
        const SCHEMA: &'static StructSchema = &RawKeyValuePair::SCHEMA;

        fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
            decode_single_stream_kvps(c, "raw").map(Self)
        }
    }
    let raw = &[2, 1, 15, 3, b'v', b'p', b'8'][..];
    let generic = Pairs::inspect_slice(raw);
    assert_eq!(
        generic.parsed.unwrap().0,
        Pairs::decode_wire(&mut ByteReader::from_slice(raw))
            .unwrap()
            .0
    );
    for (i, key) in [(0, 2), (1, 17)] {
        let node = generic
            .tree
            .find_by_path(&format!("entry[{i}].resolved_key"))
            .unwrap();
        assert_eq!(node.value, SyntaxValue::UInt(key));
        assert_eq!(node.desc.semantics.domain, Some(ValueDomain::Contextual));
        assert!(node.desc.semantics.values.is_none() && node.meaning.is_none());
        assert!(
            !node
                .semantics()
                .refs()
                .any(|r| r.role == RefRole::ValueTable)
        );
    }
}

#[test]
fn resolved_kvp_keys_use_only_the_enclosing_registry() {
    use wire_codec::{InspectValues, RefRole, ValueDomain};

    // Key 2 is unassigned in SETUP, an object delivery timeout in a
    // property block and an unsupported property in REQUEST_ERROR.
    let setup = ControlStreamMessage::inspect_slice(&[0xaf, 0, 2, 2, 1]);
    let properties = RequestStreamMessage::inspect_slice(&[7, 3, 0, 2, 1]);
    let details = RequestStreamMessage::inspect_slice(&[5, 7, 0x33, 1, 0, 2, 1, 0, 2]);
    assert!(setup.parsed.is_ok() && properties.parsed.is_ok() && details.parsed.is_ok());
    for (tree, path, label, clause) in [
        (
            &setup.tree,
            "message_payload.options.entry[0]",
            None,
            "16.4",
        ),
        (
            &properties.tree,
            "message_payload.track_properties.entry[0]",
            Some("OBJECT_DELIVERY_TIMEOUT"),
            "16.8",
        ),
        (
            &details.tree,
            "message_payload.details.entry[1]",
            Some("UNSUPPORTED_PROPERTY"),
            "16.11",
        ),
    ] {
        let resolved = tree.find_by_path(&format!("{path}.resolved_key")).unwrap();
        assert_eq!(resolved.value, SyntaxValue::UInt(2));
        assert_eq!(resolved.desc.semantics.domain, Some(ValueDomain::Code));
        assert_eq!(resolved.meaning.as_deref(), label);
        assert_eq!(resolved.value_info().map(|v| v.label), label);
        let semantics = resolved.semantics();
        let mut refs = semantics.refs().filter(|r| r.role == RefRole::ValueTable);
        let source = refs.next().unwrap();
        assert_eq!(source.spec, &media_standards::MOQT_23);
        assert_eq!(source.clause, Some(clause));
        assert!(refs.next().is_none());
        let delta = tree.find_by_path(&format!("{path}.key")).unwrap();
        assert_eq!(delta.desc.semantics.domain, Some(ValueDomain::Numeric));
        assert!(delta.value_info().is_none());
    }
    let last = details
        .tree
        .find_by_path("message_payload.details.entry[1].key")
        .unwrap();
    assert_eq!(last.value, SyntaxValue::UInt(0));
    assert_eq!(SetupOption::TABLE.lookup(1).unwrap().label, "PATH");
    assert!(SetupOption::TABLE.lookup(2).is_none());
    assert_eq!(ErrorDetail::TABLE.lookup(1).unwrap().label, "REDIRECT");
    assert_eq!(
        ErrorDetail::TABLE.lookup(2).unwrap().label,
        "UNSUPPORTED_PROPERTY"
    );
}

#[test]
fn property_filter_codes_include_provisional_and_private_assignments() {
    use wire_codec::ValueStatus::{Private, Reserved};

    let report = RequestStreamMessage::inspect_slice(&[2, 7, 7, 1, 0x28, 3, 1, 0x0a, 1]);
    assert!(report.parsed.is_ok());
    let ty = report
        .tree
        .find_by_path("message_payload.parameters.parameter[0].value.property_type")
        .unwrap();
    assert_eq!(ty.value_info().unwrap().label, "ENCRYPTED_LIST");
    let table = ty.desc.semantics.values.unwrap();
    assert!(
        table
            .lookup(0x11)
            .unwrap()
            .refs
            .iter()
            .any(|r| r.spec == &media_standards::LOC_05 && r.clause == Some("6.1"))
    );
    assert_eq!(table.lookup(0x32).unwrap().label, "PADDING");
    assert_eq!(table.lookup(0x78).unwrap().status, Private);
    assert_eq!(table.lookup(0x7f).unwrap().status, Private);
    assert!(table.lookup(0x80).is_none());
    for code in 0x3800..=0x3fff {
        let expected = if (code - 0x9d) % 0x7f == 0 {
            Reserved
        } else {
            Private
        };
        assert_eq!(table.lookup(code).unwrap().status, expected, "{code:#x}");
    }
    assert!(table.lookup(0x4000).is_none());
}

#[test]
fn properties_follow_parameters_in_a_separate_delta_scope() {
    let raw = [4, 11, 7, 1, 9, 1, 2, 0x0e, 17, 0x14, 2, 0x0e, 1];
    let RequestStreamMessage::SubscribeOk(ok) = check_request(&raw) else {
        panic!()
    };
    assert_eq!(ok.track_alias, TrackAlias(7));
    assert_eq!(ok.track_properties.len(), 3);
    let summary = ok.properties().unwrap();
    assert_eq!(summary.default_publisher_priority, PublisherPriority(17));
    assert_eq!(summary.default_group_order, GroupOrder::Descending);
    assert!(summary.dynamic_groups);
    assert!(!summary.malformed);
    // Immutable properties are searched as well as mutable ones. Preserve
    // their exact serialization, including a non-minimal vi64.
    let raw = [7, 6, 0, 0x0b, 3, 0x30, 0x80, 1];
    let RequestStreamMessage::RequestOk(ok) = check_request(&raw) else {
        panic!()
    };
    assert!(ok.properties().unwrap().dynamic_groups);
    let report = RequestStreamMessage::inspect_slice(&raw);
    let node = report
        .tree
        .find_by_path("message_payload.track_properties.entry[0].value.entry[0].value")
        .unwrap();
    assert_eq!(node.span, BitSpan::from_byte_range(6, 8));
    assert_eq!(node.value, SyntaxValue::UInt(1));
    assert_eq!(
        report.tree.node_at_bit(node.span.start),
        BitHit::Node(node.id)
    );
    // The immutable block starts a new delta history. Here a delta of
    // 0x0f means CODEC_STRING (0x11), not AUDIO_CONFIG (0x0f).
    let raw = [7, 10, 0, 0x0b, 7, 2, 1, 0x0f, 3, b'v', b'p', b'8'];
    let message = check_request(&raw);
    let report = RequestStreamMessage::inspect_slice(&raw);
    assert_eq!(report.parsed.unwrap(), message);
    let inner = "message_payload.track_properties.entry[0].value.entry[1]";
    let delta = report.tree.find_by_path(&format!("{inner}.key")).unwrap();
    assert_eq!(delta.value, SyntaxValue::UInt(0x0f));
    assert!(delta.value_info().is_none());
    let key = report
        .tree
        .find_by_path(&format!("{inner}.resolved_key"))
        .unwrap();
    assert_eq!(key.value, SyntaxValue::UInt(0x11));
    assert_eq!(key.value_info().unwrap().label, "CODEC_STRING");
    for raw in [
        &[7, 5, 0, 0x30, 1, 0, 1][..], // duplicate DYNAMIC_GROUPS
        &[7, 5, 0, 0x0b, 2, 0x0b, 0],  // nested immutable properties
        &[7, 4, 0, 0x0b, 1, 0x80],     // truncated inner KVP
        &[7, 3, 0, 0x3c, 1],           // object-only property
    ] {
        let RequestStreamMessage::RequestOk(ok) = RequestStreamMessage::decode_exact(raw).unwrap()
        else {
            panic!()
        };
        assert!(ok.properties().unwrap().malformed);
        let inspected = RequestStreamMessage::inspect_slice(raw);
        assert_eq!(
            inspected.parsed.unwrap(),
            RequestStreamMessage::RequestOk(ok)
        );
    }
    for raw in [
        &[7, 3, 0, 0x30, 2][..],
        &[7, 3, 0, 0x22, 0],
        &[7, 4, 0, 0x0e, 0x81, 0],
        &[7, 5, 0, 0x0b, 2, 0x30, 2],
    ] {
        invalid_request(raw, SessionErrorCode::MalformedKeyValue);
        let report = RequestStreamMessage::inspect_slice(raw);
        let path = if raw[3] == 0x0b {
            "message_payload.track_properties.entry[0].value.entry[0].value"
        } else {
            "message_payload.track_properties.entry[0].value"
        };
        let node = report.tree.find_by_path(path).unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(node.span.end, BitSpan::from_byte_range(0, raw.len()).end);
    }
    let mandatory = RawKeyValuePair::even(0x4000, 0).unwrap();
    let summary = TrackPropertySummary::parse(&[mandatory]).unwrap();
    assert_eq!(summary.mandatory_types, [0x4000]);
    assert!(!TrackPropertySummary::is_mandatory(0x9d + 0x7f * 130));
}

#[test]
fn error_details_obey_the_error_code_and_request_binding() {
    let raw = [5, 10, 0x34, 0, 0, 1, 5, 0, 1, 1, b'a', 0];
    let RequestStreamMessage::RequestError(err) = check_request(&raw) else {
        panic!()
    };
    assert_eq!(err.error_code, RequestErrorCode::Redirect);
    assert_eq!(err.retry_interval_ms, None);
    let redirect = err.redirect().unwrap();
    assert_eq!(redirect.namespace.0[0], &b"a"[..]);
    assert!(redirect.connect_uri.is_empty());
    assert!(err.validate_for(MSG_SUBSCRIBE_NAMESPACE).is_ok());
    assert!(err.validate_for(MSG_SUBSCRIBE).is_err());
    invalid_request(&[5, 3, 0x34, 0, 0], SessionErrorCode::MalformedMessage);
    // A second redirect with a zero type delta is not an alternative target.
    invalid_request(
        &[
            5, 17, 0x34, 0, 0, 1, 5, 0, 1, 1, b'a', 0, 0, 5, 0, 1, 1, b'b', 0,
        ],
        SessionErrorCode::MalformedMessage,
    );
    for code in [0x31, 0x35] {
        let RequestStreamMessage::RequestError(err) = check_request(&[5, 3, code, 0, 0]) else {
            panic!()
        };
        assert!(err.validate_for(MSG_SUBSCRIBE_TRACKS).is_ok());
        assert_eq!(
            err.validate_for(MSG_SUBSCRIBE_NAMESPACE).is_ok(),
            code == 0x31
        );
        assert!(err.validate_for(MSG_SUBSCRIBE).is_err());
    }
    // Repeated UNSUPPORTED_PROPERTY details have zero delta for the second key.
    let raw = [5, 11, 0x33, 1, 0, 2, 0xc0, 0x40, 0, 0, 0xc0, 0x40, 1];
    let RequestStreamMessage::RequestError(err) = check_request(&raw) else {
        panic!()
    };
    assert_eq!(err.retry_interval_ms, Some(0));
    assert_eq!(
        err.details,
        [
            ErrorDetail::UnsupportedProperty(0x4000),
            ErrorDetail::UnsupportedProperty(0x4001)
        ]
    );
    // Ignore both an inapplicable REDIRECT (even with an unusable target)
    // and a repeated unrecognized detail.
    let raw = [5, 9, 0x10, 0, 0, 1, 0, 3, 1, 0, 1];
    let RequestStreamMessage::RequestError(err) =
        RequestStreamMessage::decode_exact(&raw[..]).unwrap()
    else {
        panic!()
    };
    assert!(err.redirect().is_none());
    assert!(
        err.details
            .iter()
            .all(|d| matches!(d, ErrorDetail::Ignored(_)))
    );
}

#[test]
fn truncated_parameter_values_keep_wire_cause_and_session_code() {
    use yams_diagnostics::{Diagnostic, DiagnosticReport, find_source};

    for (raw, key, offset, needed, remaining) in [
        (&[2, 5, 0, 1, 3, 3, b'a'][..], 3, 3, 3, 1),
        (&[2, 4, 0, 1, 2, 0x80], 2, 2, 2, 1),
        (&[2, 6, 0, 2, 2, 7, 1, 0x80], 3, 4, 2, 1),
        (b"\x02\x0b\0\x01\x03\x08PRIVATE", 3, 3, 8, 7),
    ] {
        let inspected = RequestStreamMessage::inspect_slice(raw);
        assert!(
            inspected
                .tree
                .find_by_path("message_payload.parameters")
                .is_some()
        );
        for err in [
            RequestStreamMessage::decode_exact(raw).unwrap_err(),
            inspected.parsed.unwrap_err(),
        ] {
            assert!(matches!(err, MoqFormatError::TruncatedParameter { .. }));
            assert_eq!(err.session_error_code(), SessionErrorCode::MalformedMessage);
            let source = find_source::<WireCodecError>(&err).expect("parameter wire cause");
            assert!(matches!(source, WireCodecError::UnexpectedEof {
                needed: n, remaining: r, unit: "bytes", ..
            } if (*n, *r) == (needed, remaining)));
            let reason = err.diagnostic().unwrap();
            assert_eq!(reason.origin(), source.diagnostic().unwrap().origin());
            let report = DiagnosticReport::capture(&err).with_fallback(reason);
            assert_eq!(report.code(), "wire.unexpected_eof");
            assert!(!report.truncated());
            let text = report.to_string();
            assert!(text.contains(&format!("needed={needed} remaining={remaining} unit=bytes")));
            assert!(text.contains(&format!("key={key}")));
            assert!(text.contains(&format!("block_offset={offset}")));
            assert!(!format!("{text} {err} {err:?}").contains("PRIVATE"));
        }
    }
    assert!(matches!(
        ControlStreamMessage::decode_exact(&[0xaf, 0, 2, 2, 0x80][..]),
        Err(MoqFormatError::TruncatedKeyValue {
            field: "setup.options",
            key: 2,
            block_offset: 1,
            source: WireCodecError::UnexpectedEof {
                needed: 2,
                remaining: 1,
                ..
            },
        })
    ));
}

#[test]
fn invalid_encodes_restore_the_previous_buffer() {
    let mut buf = BytesMut::from(&b"prefix"[..]);
    let mut writer = ByteWriter::new(&mut buf);
    for msg in [
        RequestStreamMessage::RequestOk(RequestOkMessage {
            parameters: vec![MessageParameter::Paused(false)],
            ..Default::default()
        }),
        RequestStreamMessage::RequestError(RequestErrorMessage {
            error_code: RequestErrorCode::InternalError,
            retry_interval_ms: Some(u64::MAX),
            reason_phrase: String::new(),
            details: vec![],
        }),
        RequestStreamMessage::PublishDone(PublishDoneMessage {
            status_code: PublishDoneCode::GoingAway,
            stream_count: 0,
            reason_phrase: "x".repeat(1_025),
        }),
        RequestStreamMessage::RequestUpdate(RequestUpdateMessage {
            request_id: RequestId(0),
            parameters: vec![MessageParameter::FillParameters(vec![
                MessageParameter::FillParameters(vec![]),
            ])],
        }),
    ] {
        assert!(msg.encode(&mut writer).is_err());
        assert_eq!(writer.as_slice(), b"prefix");
    }
}

#[test]
fn error_registries_are_independent_and_preserve_unknown_codes() {
    assert_eq!(RequestErrorCode::from_code(2), RequestErrorCode::Timeout);
    assert_eq!(PublishDoneCode::from_code(2), PublishDoneCode::TrackEnded);
    assert_eq!(
        StreamResetErrorCode::from_code(2),
        StreamResetErrorCode::DeliveryTimeout
    );
    assert_eq!(
        SessionErrorCode::from_code(2),
        SessionErrorCode::Unauthorized
    );
    let unknown = u64::MAX;
    assert_eq!(SessionErrorCode::from_code(unknown).to_code(), unknown);
    assert_eq!(RequestErrorCode::from_code(unknown).to_code(), unknown);
    assert_eq!(PublishDoneCode::from_code(unknown).to_code(), unknown);
    assert_eq!(StreamResetErrorCode::from_code(unknown).to_code(), unknown);
    assert_eq!(
        RequestErrorCode::from_code(unknown).effective(),
        RequestErrorCode::InternalError
    );
    assert_eq!(
        SessionErrorCode::from_code(unknown).effective(),
        SessionErrorCode::InternalError
    );
    assert_eq!(
        PublishDoneCode::from_code(unknown).effective(),
        PublishDoneCode::InternalError
    );
    assert_eq!(
        StreamResetErrorCode::from_code(unknown).effective(),
        StreamResetErrorCode::InternalError
    );
    assert_eq!(
        SessionErrorCode::NoError.effective(),
        SessionErrorCode::NoError
    );
}
