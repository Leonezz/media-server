use std::{num::NonZeroU64, str::FromStr, time::Duration};

use tokio_util::bytes::{Bytes, BytesMut};
use wire_codec::{
    ByteReader, ByteWriter, NodeStatus, RefRole, WireDecode, WireDecodeWith, WireEncode,
    WireEncodeWith, WireInspect, WireInspectWith,
};

use crate::{
    codec_id::WebCodecsCodec,
    errors::MoqFormatError,
    loc::{AudioLevel, LocHeaderView, LocProperty, VideoFrameMarking},
    msf::{MsfCatalog, MsfCatalogDelta, MsfCatalogDocument, MsfOperation, MsfTrackRemoveRef},
    primitives::{
        FullTrackName, GroupId, Location, ObjectId, PublisherPriority, RequestId, SubgroupId,
        SubscriberPriority, TrackAlias, TrackNamespace,
    },
    transport::{
        data_streams::{
            FetchHeader, FetchObjectRecord, FetchRangeKind, FetchStreamState, ObjectDatagram,
            ObjectStatus, SubgroupHeader, SubgroupIdMode, SubgroupObjectRecord, UniStreamHeader,
        },
        error_codes::{RequestErrorCode, SessionErrorCode},
        kvp::{RawKeyValuePair, decode_single_stream_kvps, encode_single_stream_kvps},
        messages::{
            ControlStreamMessage, FetchRequest, GoawayMessage, PublishNamespaceRequest,
            PublishRequest, RequestErrorMessage, RequestOkMessage, RequestStreamMessage,
            RequestUpdateMessage, SetupMessage, SubscribeOkMessage, SubscribeRequest,
        },
        params::{
            AuthToken, GroupOrder, LocationFilter, MessageParameter, SetupOption,
            TrackPropertySummary,
        },
    },
    varint::{QUIC_VARINT_MAX, QuicVarInt},
    webtransport::{
        H3Frame, MAX_FIELD_SECTION_SIZE, WebTransportConnectRequest, WebTransportConnectResponse,
        WebTransportVersion, decode_wt_datagram, encode_wt_datagram,
        qpack::{HeaderField, decode_qpack_headers},
    },
};

// Hand-written draft-23 wire inputs shared with Studio. Decimal strings keep
// the full unsigned domain exact in both serde_json and JavaScript.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct InteropVectors {
    vi64: Vec<(String, Vec<u8>)>,
    non_minimal_vi64: Vec<(String, Vec<u8>)>,
    pub(crate) setup: Vec<u8>,
    pub(crate) studio_setup: Vec<u8>,
    pub(crate) setup_max: Vec<u8>,
    pub(crate) setup_size_trailing: Vec<u8>,
    pub(crate) truncated_setup: Vec<Vec<u8>>,
    pub(crate) goaway: Vec<u8>,
    missing_goaway_timeout: Vec<u8>,
    pub(crate) subscribe: Vec<u8>,
    pub(crate) publish: Vec<u8>,
    pub(crate) fill_update: Vec<u8>,
    pub(crate) subscribe_ok: Vec<u8>,
    pub(crate) non_minimal_subscribe_ok: Vec<u8>,
    pub(crate) request_ok: Vec<u8>,
    pub(crate) request_error: Vec<u8>,
    pub(crate) publish_done: Vec<u8>,
    pub(crate) invalid_subscribe_ok: Vec<u8>,
    pub(crate) oversized_request: Vec<u8>,
    pub(crate) truncated_request: Vec<u8>,
    subgroup_header: Vec<u8>,
    subgroup_object: Vec<u8>,
    status_with_properties: Vec<u8>,
    invalid_subgroups: Vec<Vec<u8>>,
    fetch_object: Vec<u8>,
    pub(crate) fetch_header: Vec<u8>,
    pub(crate) fetch_records: [Vec<u8>; 7],
    immutable_datagram: Vec<u8>,
    invalid_datagram_status: Vec<u8>,
}

pub(crate) static INTEROP: std::sync::LazyLock<InteropVectors> = std::sync::LazyLock::new(|| {
    serde_json::from_str(include_str!("../../../studio/tests/fixtures/moqt-23.json")).unwrap()
});

#[test]
fn shared_vi64_boundaries_include_all_nine_widths_and_non_minimal_inputs() {
    for (number, raw) in &INTEROP.vi64 {
        let mut output = BytesMut::new();
        ByteWriter::new(&mut output).write_vi64(number.parse().unwrap());
        assert_eq!(output.as_ref(), raw, "{number}");
    }
    for (number, raw) in INTEROP.vi64.iter().chain(&INTEROP.non_minimal_vi64) {
        let value = number.parse::<u64>().unwrap();
        for cut in 0..raw.len() {
            let (prefix, suffix) = raw.split_at(cut);
            let mut truncated = ByteReader::from_slice(prefix);
            assert_eq!(truncated.try_read_vi64(), None);
            assert_eq!(truncated.remaining(), cut);
            let mut input = ByteReader::new(crate::transport::SplitBytes(prefix, suffix));
            assert_eq!(input.peek_vi64().unwrap(), (value, raw.len()));
            assert_eq!(input.read_vi64().unwrap(), value);
            assert_eq!(input.remaining(), 0);
        }
    }
}

#[test]
fn field_errors_keep_the_wire_location_and_drop_untrusted_text() {
    use yams_diagnostics::{Diagnostic, DiagnosticReport, find_source};

    let err = FullTrackName::decode_exact(Bytes::from_static(&[0, 3, b'x'])).unwrap_err();
    assert!(matches!(
        find_source::<wire_codec::WireCodecError>(&err),
        Some(wire_codec::WireCodecError::UnexpectedEof {
            needed: 3,
            remaining: 1,
            ..
        })
    ));
    let reason = err.diagnostic().unwrap();
    assert!(reason.origin().is_some());
    let report = DiagnosticReport::capture(&err).with_fallback(reason);
    assert!(report.to_string().contains("field=full_track_name.name"));

    let err =
        RequestStreamMessage::decode_exact(Bytes::from_static(b"\x05\x0b\x00\x00\x08PRIVATE\xff"))
            .unwrap_err();
    assert_eq!(
        find_source::<std::str::Utf8Error>(&err)
            .unwrap()
            .valid_up_to(),
        7
    );
    assert!(!format!("{err:?} {err}").contains("PRIVATE"));

    let error =
        MsfCatalogDocument::from_json_slice(br#"{"version":{"PRIVATE":"wrong type"},"tracks":[]}"#)
            .unwrap_err();
    assert!(find_source::<serde_json::Error>(&error).is_some());
    assert!(!format!("{error:?} {error}").contains("PRIVATE"));
    let mut snapshot = MsfCatalog::default();
    let failure = snapshot
        .apply_delta(&MsfCatalogDelta {
            generated_at: 1,
            delta_update: vec![MsfOperation::Remove(vec![MsfTrackRemoveRef {
                namespace: None,
                name: "PRIVATE".into(),
            }])],
        })
        .unwrap_err();
    assert!(matches!(
        failure,
        MoqFormatError::MissingTrack {
            action: "remove",
            index: 0
        }
    ));
    assert!(!format!("{failure:?} {failure}").contains("PRIVATE"));
}

#[test]
fn test_varint_boundaries_and_overflow() {
    let cases = [
        (0u64, 1usize),
        (63, 1),
        (64, 2),
        (16383, 2),
        (16384, 4),
        ((1 << 30) - 1, 4),
        (1 << 30, 8),
        (QUIC_VARINT_MAX, 8),
    ];
    for (val, expected_len) in cases {
        let vi = QuicVarInt::new(val).unwrap();
        assert_eq!(QuicVarInt::encoded_len(val), expected_len);
        let buf = vi.encode_to_bytes().unwrap();
        assert_eq!(buf.len(), expected_len);

        // Partial slice yields None without panicking
        let mut partial = ByteReader::from_slice(&buf[..expected_len - 1]);
        assert!(QuicVarInt::try_read(&mut partial).is_none());

        assert_eq!(QuicVarInt::decode_exact(buf).unwrap(), vi);
    }

    assert!(matches!(
        QuicVarInt::new(QUIC_VARINT_MAX + 1),
        Err(MoqFormatError::VarIntOverflow(_))
    ));
}

#[test]
fn test_delta_kvp_odd_even_enforcement_and_sorting() {
    // Reject mismatched parity
    assert!(RawKeyValuePair::even(0x01, 42).is_err());
    assert!(RawKeyValuePair::odd(0x02, Bytes::from_static(b"bad")).is_err());

    // Unsorted input is automatically sorted and delta-encoded
    let pairs = vec![
        RawKeyValuePair::odd(0x07, Bytes::from_static(b"yams")).unwrap(),
        RawKeyValuePair::even(0x02, 64).unwrap(),
        RawKeyValuePair::odd(0x01, Bytes::from_static(b"/moq")).unwrap(),
    ];
    let mut buf = BytesMut::new();
    encode_single_stream_kvps(&pairs, &mut ByteWriter::new(&mut buf)).unwrap();
    // Independent vector. There is no count and 64 is one vi64 byte.
    assert_eq!(&buf[..], b"\x01\x04/moq\x01\x40\x05\x04yams");

    let mut reader = ByteReader::from_bytes(buf.freeze());
    let decoded = decode_single_stream_kvps(&mut reader, "test").unwrap();
    assert_eq!(decoded.len(), 3);
    assert_eq!(decoded[0].key, 0x01);
    assert_eq!(decoded[1].key, 0x02);
    assert_eq!(decoded[2].key, 0x07);
}

#[test]
fn test_control_and_request_messages_streaming_roundtrip() {
    let setup = ControlStreamMessage::Setup(SetupMessage {
        options: vec![
            SetupOption::Path("/moq".to_owned()),
            SetupOption::AuthorizationToken(AuthToken::UseValue {
                token_type: 1,
                token_value: Bytes::from_static(b"secret-cat"),
            }),
            SetupOption::MoqtImplementation("yams/0.1.0".into()),
            SetupOption::MaxRequestUpdates(100),
        ],
    });
    let goaway = ControlStreamMessage::Goaway(GoawayMessage {
        new_session_uri: "moqt://backup.example.com:4443/moq".to_owned(),
        timeout: Some(Duration::from_millis(5000)),
    });

    let mut wire = BytesMut::new();
    {
        let mut w = ByteWriter::new(&mut wire);
        setup.encode(&mut w).unwrap();
        goaway.encode(&mut w).unwrap();
    }

    // Feed 1 byte at a time to verify Sans-I/O partial frame safety
    let mut rx = BytesMut::new();
    let mut decoded_msgs = Vec::new();
    for b in wire {
        rx.extend_from_slice(&[b]);
        while let Some(m) = ControlStreamMessage::try_decode(&mut rx).unwrap() {
            decoded_msgs.push(m);
        }
    }
    assert_eq!(decoded_msgs, vec![setup, goaway]);

    // Test bidirectional request stream messages
    let ns = TrackNamespace::from_yams_stream("live", "cam01");
    assert_eq!(ns.to_yams_stream(), Some(("live", "cam01")));

    let req_msgs = vec![
        RequestStreamMessage::Subscribe(SubscribeRequest {
            request_id: RequestId(0),
            track: FullTrackName::new(ns.clone(), "video"),
            parameters: vec![
                MessageParameter::SubscriberPriority(SubscriberPriority(32)),
                MessageParameter::LocationFilter(LocationFilter::AbsoluteStart {
                    start: Location {
                        group: GroupId(10),
                        object: ObjectId(0),
                    },
                }),
                MessageParameter::GroupOrder(GroupOrder::Descending),
            ],
        }),
        RequestStreamMessage::SubscribeOk(SubscribeOkMessage {
            track_alias: TrackAlias(1),
            parameters: vec![],
            track_properties: vec![
                RawKeyValuePair::even(TrackPropertySummary::DEFAULT_PUBLISHER_PRIORITY, 64)
                    .unwrap(),
            ],
        }),
        RequestStreamMessage::PublishNamespace(PublishNamespaceRequest {
            request_id: RequestId(2),
            namespace: ns.clone(),
            parameters: vec![],
        }),
        RequestStreamMessage::Publish(PublishRequest {
            request_id: RequestId(4),
            track: FullTrackName::new(ns.clone(), "audio"),
            track_alias: TrackAlias(2),
            parameters: vec![
                MessageParameter::LargestObject(Location {
                    group: GroupId(5),
                    object: ObjectId(12),
                }),
                MessageParameter::GroupOrder(GroupOrder::Ascending),
            ],
            track_properties: vec![],
        }),
        RequestStreamMessage::Fetch(FetchRequest {
            request_id: RequestId(6),
            track: FullTrackName::new(ns, "video"),
            parameters: vec![
                MessageParameter::SubscriberPriority(SubscriberPriority(16)),
                MessageParameter::LocationFilter(LocationFilter::AbsoluteRange {
                    start: Location {
                        group: GroupId(8),
                        object: ObjectId(0),
                    },
                    end: Location {
                        group: GroupId(9),
                        object: ObjectId(30),
                    },
                }),
                MessageParameter::GroupOrder(GroupOrder::Ascending),
            ],
        }),
        RequestStreamMessage::RequestUpdate(RequestUpdateMessage {
            request_id: RequestId(8),
            parameters: vec![MessageParameter::Paused(true)],
        }),
        RequestStreamMessage::RequestOk(RequestOkMessage::default()),
        RequestStreamMessage::RequestError(RequestErrorMessage {
            error_code: RequestErrorCode::DoesNotExist,
            retry_interval_ms: Some(1500),
            reason_phrase: "stream offline".to_owned(),
            details: vec![],
        }),
    ];

    let mut req_wire = BytesMut::new();
    {
        let mut w = ByteWriter::new(&mut req_wire);
        for m in &req_msgs {
            m.encode(&mut w).unwrap();
        }
    }
    let mut out = Vec::new();
    while let Some(m) = RequestStreamMessage::try_decode(&mut req_wire).unwrap() {
        out.push(m);
    }
    assert_eq!(out, req_msgs);
}

#[test]
fn test_subgroup_stream_loc_properties_and_datagram_roundtrip() {
    let header = SubgroupHeader {
        track_alias: TrackAlias(7),
        group_id: GroupId(42),
        subgroup_id_mode: SubgroupIdMode::Explicit(SubgroupId(3)),
        publisher_priority: Some(PublisherPriority(96)),
        has_properties: true,
        end_of_group_on_fin: true,
        first_object: false,
    };

    let props = vec![
        LocProperty::Timescale(NonZeroU64::new(1_000_000).unwrap()),
        LocProperty::VideoFrameMarking(VideoFrameMarking::keyframe()),
        LocProperty::VideoConfig(Bytes::from_static(&[0x01, 0x64, 0x00, 0x1f])),
        LocProperty::Timestamp(33_333),
        LocProperty::CodecString(WebCodecsCodec::from_str("avc1.64001f").unwrap()),
    ];

    let obj0 = SubgroupObjectRecord {
        object_id_delta: 0,
        properties: props.clone(),
        status: ObjectStatus::Normal,
        payload: Bytes::from_static(&[0x00, 0x00, 0x00, 0x02, 0x65, 0x88]),
    };
    let obj_eog = SubgroupObjectRecord {
        object_id_delta: 0,
        properties: vec![],
        status: ObjectStatus::EndOfGroup,
        payload: Bytes::new(),
    };

    let mut stream_bytes = BytesMut::new();
    {
        let mut w = ByteWriter::new(&mut stream_bytes);
        header.encode(&mut w).unwrap();
        obj0.encode_with(&mut w, header.has_properties).unwrap();
        obj_eog.encode_with(&mut w, header.has_properties).unwrap();
    }

    // Incremental byte-by-byte stream feed
    let mut rx = BytesMut::new();
    let mut parsed_header = None;
    let mut parsed_objs = Vec::new();
    for b in stream_bytes {
        rx.extend_from_slice(&[b]);
        if parsed_header.is_none()
            && let Some(UniStreamHeader::Subgroup(h)) =
                UniStreamHeader::try_decode(&mut rx).unwrap()
        {
            parsed_header = Some(h);
        }
        if let Some(h) = parsed_header {
            while let Some(o) = SubgroupObjectRecord::try_decode(h.has_properties, &mut rx).unwrap()
            {
                parsed_objs.push(o);
            }
        }
    }

    assert_eq!(parsed_header, Some(header));
    assert_eq!(parsed_objs, vec![obj0, obj_eog]);

    let view = LocHeaderView::from_object_properties(&parsed_objs[0].properties).unwrap();
    assert_eq!(view.timestamp_ns(None), Some(33_333_000));
    assert!(view.video_frame_marking.unwrap().independent);

    // Fetch stream roundtrip
    let mut fetch_buf = BytesMut::new();
    let fobj = FetchObjectRecord::Object {
        group_id: GroupId(1),
        subgroup_id: Some(SubgroupId(0)),
        object_id: ObjectId(2),
        publisher_priority: PublisherPriority(64),
        properties: vec![LocProperty::AudioLevel(AudioLevel::new(true, 18).unwrap())],
        payload: Bytes::from_static(b"opus-frame"),
    };
    {
        let mut w = ByteWriter::new(&mut fetch_buf);
        FetchHeader {
            request_id: RequestId(8),
        }
        .encode(&mut w)
        .unwrap();
        FetchStreamState::new(GroupOrder::Ascending)
            .encode(&fobj, &mut w)
            .unwrap();
    }
    assert_eq!(
        UniStreamHeader::try_decode(&mut fetch_buf).unwrap(),
        Some(UniStreamHeader::Fetch(FetchHeader {
            request_id: RequestId(8)
        }))
    );
    assert_eq!(
        FetchStreamState::new(GroupOrder::Ascending)
            .try_decode(&mut fetch_buf)
            .unwrap(),
        Some(fobj)
    );

    // Datagram roundtrip
    let dgram = ObjectDatagram {
        track_alias: TrackAlias(2),
        group_id: GroupId(9),
        object_id: Some(ObjectId(4)),
        publisher_priority: Some(PublisherPriority(10)),
        end_of_group: false,
        properties: vec![LocProperty::Timestamp(20_000)],
        status: ObjectStatus::Normal,
        payload: Bytes::from_static(b"dgram-audio"),
    };
    let dbuf = dgram.encode_to_bytes().unwrap();
    assert_eq!(ObjectDatagram::decode_exact(dbuf).unwrap(), dgram);
}

#[test]
fn test_msf_catalog_snapshot_and_delta_evolution() {
    let raw = br#"{"version":"draft-02","tracks":[
        {"name":"main","packaging":"loc","isLive":true,"codec":"vp8","bitrate":500000}
    ]}"#;
    let MsfCatalogDocument::Snapshot(mut catalog) =
        MsfCatalogDocument::from_json_slice(raw).unwrap()
    else {
        panic!("expected independent catalog");
    };
    let raw = br#"{"generatedAt":123,"deltaUpdate":[
        {"op":"clone","tracks":[{"parentName":"main","name":"low","bitrate":250000}]},
        {"op":"remove","tracks":[{"name":"main"}]}
    ]}"#;
    let document = MsfCatalogDocument::from_json_slice(raw).unwrap();
    assert_eq!(
        MsfCatalogDocument::from_json_slice(&document.to_json_vec().unwrap()).unwrap(),
        document
    );
    let MsfCatalogDocument::Delta(delta) = document else {
        panic!("expected ordered catalog update");
    };
    catalog.apply_delta(&delta).unwrap();
    assert_eq!(catalog.generated_at, Some(123));
    assert_eq!(catalog.tracks.len(), 1);
    assert_eq!(catalog.tracks[0].name, "low");
    assert_eq!(catalog.tracks[0].bitrate, Some(250_000));
}

#[test]
fn test_h3_webtransport_qpack_and_huffman() {
    // Verify Huffman decoding on RFC 7541 Appendix C.4.1 vector ("www.example.com"):
    // f1 e3 c2 e5 f2 3a 6b a0 ab 90 f4 ff
    let mut qpack_huff = Vec::new();
    qpack_huff.extend_from_slice(&[0x00, 0x00]); // Required Insert Count=0, Base=0
    // Static name ref index 0 (:authority): 0b01_0_1_0000 = 0x50
    qpack_huff.push(0x50);
    // Value with H=1, len=12: 0x80 | 12 = 0x8C
    qpack_huff.push(0x8C);
    qpack_huff.extend_from_slice(&[
        0xf1, 0xe3, 0xc2, 0xe5, 0xf2, 0x3a, 0x6b, 0xa0, 0xab, 0x90, 0xf4, 0xff,
    ]);
    let fields = decode_qpack_headers(&mut ByteReader::from_slice(&qpack_huff)).unwrap();
    assert_eq!(
        fields,
        vec![HeaderField::new(":authority", "www.example.com")]
    );

    // Full Extended CONNECT request frame roundtrip
    let connect_headers = vec![
        HeaderField::new(":method", "CONNECT"),
        HeaderField::new(":protocol", "webtransport-h3"),
        HeaderField::new(":scheme", "https"),
        HeaderField::new(":authority", "localhost:4443"),
        HeaderField::new(":path", "/moq"),
        HeaderField::new("wt-available-protocols", "\"moqt-23\""),
    ];
    let mut frame_buf = BytesMut::from(
        H3Frame::Headers(connect_headers)
            .encode_to_bytes()
            .unwrap()
            .as_ref(),
    );
    let Some(H3Frame::Headers(decoded_hdrs)) = H3Frame::try_decode(&mut frame_buf).unwrap() else {
        panic!("expected H3 HEADERS frame");
    };
    let req = WebTransportConnectRequest::from_headers(&decoded_hdrs, WebTransportVersion::Draft17)
        .unwrap();
    assert_eq!(req.path, "/moq");
    assert_eq!(req.available_protocols, vec!["moqt-23"]);

    let mut resp_buf = BytesMut::from(
        WebTransportConnectResponse::encode(
            200,
            Some("moqt-23"),
            MAX_FIELD_SECTION_SIZE,
            WebTransportVersion::Draft17,
        )
        .unwrap()
        .as_ref(),
    );
    let Some(H3Frame::Headers(resp_hdrs)) = H3Frame::try_decode(&mut resp_buf).unwrap() else {
        panic!("expected response headers");
    };
    assert!(resp_hdrs.contains(&HeaderField::new(":status", "200")));

    // Datagram framing
    let dgram = encode_wt_datagram(0, b"hello").unwrap();
    let (sid, body) = decode_wt_datagram(dgram).unwrap();
    assert_eq!(sid, 0);
    assert_eq!(&body[..], b"hello");

    // Error code mapping check
    assert_eq!(
        MoqFormatError::MalformedPath("bad".into()).session_error_code(),
        SessionErrorCode::MalformedPath
    );
}

#[test]
fn malformed_webcodecs_identifiers_roundtrip_as_custom_without_slicing_utf8() {
    for invalid in [
        "avc1.\u{2603}xyz",
        "avc3.FF\u{2603}F",
        "avc1.+2001f",
        "av01.0.\u{2603}.08",
    ] {
        let parsed = WebCodecsCodec::from_str(invalid).unwrap();
        assert_eq!(parsed, WebCodecsCodec::Custom(invalid.to_owned()));
        assert_eq!(parsed.to_string(), invalid);
    }
}

#[test]
fn test_webcodecs_codec_concrete_rfc6381_parsing_and_display() {
    for valid in [
        "hvc1.1.6.L120.B0",
        "hev1.2.4.H153.B0",
        "vp09.00.31.08.00.01.01.01.00",
        "av01.0.08M.08",
        "av01.0.13H.10.0.112.09.16.09.0",
    ] {
        let parsed = WebCodecsCodec::from_str(valid).unwrap();
        assert!(!matches!(parsed, WebCodecsCodec::Custom(_)), "{valid}");
        assert_eq!(parsed.to_string(), valid);
    }

    // Invalid AV1 High tier on Level < 4.0 falls back to Custom rather than constructing a malformed Av01
    assert!(matches!(
        WebCodecsCodec::from_str("av01.0.05H.08").unwrap(),
        WebCodecsCodec::Custom(_)
    ));
}

#[test]
fn object_lengths_are_bounded_before_waiting_or_reserving() {
    for fetch in [false, true] {
        let encode_len = |value| {
            let mut buf = BytesMut::new();
            ByteWriter::new(&mut buf).write_vi64(value);
            buf.freeze()
        };
        let huge = encode_len(u64::MAX);
        let limit = encode_len(wire_codec::DEFAULT_MAX_WIRE_FRAME_LEN as u64);
        let header: &[u8] = if fetch { &[0x3c, 0, 0, 0] } else { &[0] };
        let decode = |buf: &mut BytesMut| {
            if fetch {
                FetchStreamState::new(GroupOrder::Ascending)
                    .try_decode(buf)
                    .map(|r| r.is_some())
            } else {
                SubgroupObjectRecord::try_decode(true, buf).map(|r| r.is_some())
            }
        };
        for length in [&huge, &limit] {
            for properties in [true, false] {
                let mut buf = BytesMut::from(header);
                if !properties {
                    buf.extend_from_slice(&[0]);
                }
                buf.extend_from_slice(length);
                let before = buf.clone();
                assert!(decode(&mut buf).is_err());
                assert_eq!(buf, before);
            }
        }
        let mut buf = BytesMut::from(header);
        buf.extend_from_slice(&[0]);
        buf.extend_from_slice(&encode_len(65536));
        let capacity = buf.capacity();
        assert!(!decode(&mut buf).unwrap());
        assert_eq!(buf.capacity(), capacity);
    }
}

#[test]
fn control_framing_and_goaway_timeout_cite_the_same_draft() {
    let goaway_bytes = ControlStreamMessage::Goaway(GoawayMessage {
        new_session_uri: "moqt://backup.example.com:4443/moq".to_owned(),
        timeout: Some(Duration::from_millis(5000)),
    })
    .encode_to_bytes()
    .unwrap();
    let goaway_report = ControlStreamMessage::inspect_slice(&goaway_bytes);
    assert!(goaway_report.parsed.is_ok());
    let msg_len = goaway_report.tree.find_by_path("message_length").unwrap();
    assert_eq!(msg_len.desc.unit, Some("bytes"));
    let framing = media_standards::MOQT_23.reference(RefRole::Syntax, Some("9"));
    assert!(msg_len.semantics().refs().eq([&framing]));
    let timeout = goaway_report
        .tree
        .find_by_path("message_payload.timeout")
        .unwrap();
    assert_eq!(timeout.desc.unit, Some("ms"));
    assert_eq!(
        *timeout.semantics().refs().next().unwrap(),
        media_standards::MOQT_23.reference(RefRole::Syntax, Some("9.2"))
    );

    // A SETUP containing only MAX_CONTROL_MESSAGE_SIZE. The odd key
    // length-delimits the encoded vi64 in the option value.
    let report = ControlStreamMessage::inspect_slice(&INTEROP.setup_max);
    assert!(report.parsed.is_ok());
    let limit = report
        .tree
        .find_by_path("message_payload.options.entry[0].value.max_control_message_size")
        .unwrap();
    assert_eq!(limit.span, wire_codec::BitSpan::from_byte_range(5, 8));
    assert_eq!(limit.desc.unit, Some("bytes"));
    assert_eq!(
        *limit.semantics().refs().next().unwrap(),
        media_standards::MOQT_23.reference(RefRole::Syntax, Some("9.1.8"))
    );
}

#[test]
fn subscribe_separates_framing_from_track_naming() {
    let framing = media_standards::MOQT_23.reference(RefRole::Syntax, Some("9"));
    let ns = TrackNamespace::from_yams_stream("live", "cam01");
    let sub_bytes = RequestStreamMessage::Subscribe(SubscribeRequest {
        request_id: RequestId(0),
        track: FullTrackName::new(ns, "video"),
        parameters: vec![],
    })
    .encode_to_bytes()
    .unwrap();
    let sub_report = RequestStreamMessage::inspect_slice(&sub_bytes);
    assert!(sub_report.parsed.is_ok());
    assert!(
        sub_report
            .tree
            .find_by_path("message_length")
            .unwrap()
            .semantics()
            .refs()
            .eq([&framing])
    );
    let track_node = sub_report
        .tree
        .find_by_path("message_payload.track")
        .unwrap();
    assert_eq!(
        track_node.semantics().refs().next().unwrap().citation(),
        "draft-ietf-moq-transport §2.4"
    );
    let ns_count = sub_report
        .tree
        .find_by_path("message_payload.track.namespace.count")
        .unwrap();
    assert_eq!(
        ns_count.semantics().refs().next().unwrap().role,
        RefRole::Constraint
    );
    assert_eq!(
        ns_count.semantics().refs().next().unwrap().citation(),
        "draft-ietf-moq-transport §8.7"
    );
    let name_len = sub_report
        .tree
        .find_by_path("message_payload.track.name_len")
        .unwrap();
    assert_eq!(name_len.desc.unit, Some("bytes"));
}

#[test]
fn publish_parameters_and_location_filter_cite_their_definitions() {
    let bytes = [0x1d, 11, 4, 0, 1, b'a', 7, 1, 0x21, 3, 2, 1, 3];
    let report = RequestStreamMessage::inspect_slice(&bytes);
    assert!(report.parsed.is_ok(), "{:?}", report.parsed);
    for (path, clause) in [
        ("message_payload.parameters", "9.19"),
        (
            "message_payload.parameters.parameter[0].value.filter_type",
            "9.19.9",
        ),
        ("message_payload.parameters.parameter[0].value.start", "8.2"),
    ] {
        let node = report.tree.find_by_path(path).unwrap();
        assert_eq!(
            *node.semantics().refs().next().unwrap(),
            media_standards::MOQT_23.reference(RefRole::Syntax, Some(clause)),
        );
    }
}

#[test]
fn request_error_exposes_retry_units_and_reason_phrase_source() {
    let err_bytes = RequestStreamMessage::RequestError(RequestErrorMessage {
        error_code: RequestErrorCode::DoesNotExist,
        details: vec![],
        retry_interval_ms: Some(1500),
        reason_phrase: "offline".to_owned(),
    })
    .encode_to_bytes()
    .unwrap();
    let err_report = RequestStreamMessage::inspect_slice(&err_bytes);
    assert!(err_report.parsed.is_ok());
    let retry = err_report
        .tree
        .find_by_path("message_payload.retry_interval")
        .unwrap();
    assert_eq!(retry.desc.unit, Some("ms"));
    assert_eq!(
        retry.semantics().refs().next().unwrap().citation(),
        "draft-ietf-moq-transport §9.4.1"
    );
    let reason = err_report
        .tree
        .find_by_path("message_payload.reason")
        .unwrap();
    assert_eq!(
        reason.semantics().refs().next().unwrap().citation(),
        "draft-ietf-moq-transport §8.5"
    );
}

#[test]
fn unidirectional_headers_inherit_only_the_selected_layout() {
    let sg_hdr_bytes = UniStreamHeader::Subgroup(SubgroupHeader {
        track_alias: TrackAlias(7),
        group_id: GroupId(42),
        subgroup_id_mode: SubgroupIdMode::Explicit(SubgroupId(3)),
        publisher_priority: Some(PublisherPriority(96)),
        has_properties: true,
        end_of_group_on_fin: true,
        first_object: false,
    })
    .encode_to_bytes()
    .unwrap();
    let sg_hdr_report = UniStreamHeader::inspect_slice(&sg_hdr_bytes);
    assert!(sg_hdr_report.parsed.is_ok());
    assert_eq!(
        sg_hdr_report
            .tree
            .find_by_path("track_alias")
            .unwrap()
            .semantics()
            .refs()
            .map(|r| r.citation())
            .collect::<Vec<_>>(),
        ["draft-ietf-moq-transport §11.3.1"]
    );

    let fetch_hdr_bytes = UniStreamHeader::Fetch(FetchHeader {
        request_id: RequestId(8),
    })
    .encode_to_bytes()
    .unwrap();
    let fetch_hdr_report = UniStreamHeader::inspect_slice(&fetch_hdr_bytes);
    assert!(fetch_hdr_report.parsed.is_ok());
    assert_eq!(
        fetch_hdr_report
            .tree
            .find_by_path("request_id")
            .unwrap()
            .semantics()
            .refs()
            .map(|r| r.citation())
            .collect::<Vec<_>>(),
        [
            "draft-ietf-moq-transport §11.4.1",
            "draft-ietf-moq-transport §3.4",
        ]
    );
}

#[test]
fn status_codes_follow_the_object_layout() {
    for (code, expected) in [(3, ObjectStatus::EndOfGroup), (4, ObjectStatus::EndOfTrack)] {
        let raw = [0, 0, code];
        let report = SubgroupObjectRecord::inspect_slice_with(&raw, false);
        let record = report.parsed.unwrap();
        assert_eq!(record.status, expected);
        let mut out = BytesMut::new();
        record
            .encode_with(&mut ByteWriter::new(&mut out), false)
            .unwrap();
        assert_eq!(out[..], raw);

        let datagram = [0x2c, 1, 2, code];
        let object = ObjectDatagram::decode_exact(&datagram[..]).unwrap();
        assert_eq!(object.status, expected);
        assert_eq!(object.encode_to_bytes().unwrap()[..], datagram);
    }
    // An explicit FETCH gap is a complete indicator with an inclusive endpoint.
    let state = FetchStreamState::new(GroupOrder::Ascending);
    let gap = FetchObjectRecord::inspect_slice_with(&[0x80, 0x8c, 1, 2], &state);
    assert_eq!(
        gap.parsed.unwrap(),
        FetchObjectRecord::EndOfRange {
            kind: FetchRangeKind::NonExistent,
            end: Location {
                group: GroupId(1),
                object: ObjectId(2),
            },
        }
    );
    for code in [1, 2, 5, 6] {
        assert!(
            SubgroupObjectRecord::inspect_slice_with(&[0, 0, code], false)
                .parsed
                .is_err()
        );
        assert!(
            ObjectDatagram::inspect_slice(&[0x2c, 1, 2, code])
                .parsed
                .is_err()
        );
        // No trailing status is consumed after a zero-length FETCH payload.
        assert!(
            FetchObjectRecord::inspect_slice_with(&[0x1c, 1, 2, 64, 0, code], &state)
                .parsed
                .is_err()
        );
    }
}

#[test]
fn status_objects_reject_incompatible_flags_and_content() {
    for raw in [
        &[0x2e, 1, 2, 3][..],
        &[0x2d, 1, 2, 0, 3],
        &[0x2c, 1, 2, 3, 0],
    ] {
        assert!(ObjectDatagram::decode_exact(raw).is_err());
        assert!(ObjectDatagram::inspect_slice(raw).parsed.is_err());
    }
    let mut object = ObjectDatagram::decode_exact(&[0x2c, 1, 2, 3][..]).unwrap();
    object.end_of_group = true;
    assert!(object.encode_to_bytes().is_err());
    object.end_of_group = false;
    object.payload = Bytes::from_static(b"x");
    assert!(object.encode_to_bytes().is_err());
    object.payload = Bytes::new();
    object.properties.push(LocProperty::Timestamp(7));
    assert!(object.encode_to_bytes().is_err());

    let mut record = SubgroupObjectRecord {
        object_id_delta: 0,
        properties: object.properties,
        status: ObjectStatus::EndOfGroup,
        payload: Bytes::new(),
    };
    let mut buf = BytesMut::from(&[0xab][..]);
    assert!(
        record
            .encode_with(&mut ByteWriter::new(&mut buf), true)
            .is_err()
    );
    record.status = ObjectStatus::Normal;
    assert!(
        record
            .encode_with(&mut ByteWriter::new(&mut buf), false)
            .is_err()
    );
    assert_eq!(buf[..], [0xab]);
}

#[test]
fn frame_marking_layer_id_is_an_octet() {
    let raw = RawKeyValuePair::odd(
        LocProperty::ID_VIDEO_FRAME_MARKING,
        Bytes::from_static(&[0xea, 7, 8, 9]),
    )
    .unwrap();
    let extended = LocProperty::from_raw(raw.clone()).unwrap();
    assert_eq!(extended.to_raw().unwrap(), raw);
    for layer in [0x01, 0x40, 0xff] {
        let raw = [0xea, layer, 11];
        let decoded = VideoFrameMarking::from_bytes(&raw).unwrap();
        assert_eq!(decoded.spatial_layer_id, Some(layer));
        assert_eq!(decoded.to_bytes().unwrap()[..], raw);
    }
}

#[test]
fn goaway_always_carries_a_timeout() {
    let msg = ControlStreamMessage::Goaway(GoawayMessage {
        new_session_uri: String::new(),
        timeout: None,
    });
    let bytes = INTEROP.goaway.as_slice();
    assert_eq!(msg.encode_to_bytes().unwrap().as_ref(), bytes);
    assert_eq!(ControlStreamMessage::decode_exact(bytes).unwrap(), msg);
    assert!(
        ControlStreamMessage::inspect_slice(&INTEROP.missing_goaway_timeout)
            .parsed
            .is_err()
    );
    let raw = [0x10, 2, 0, 127];
    let msg = ControlStreamMessage::decode_exact(&raw[..]).unwrap();
    assert!(
        matches!(&msg, ControlStreamMessage::Goaway(g) if g.timeout == Some(Duration::from_millis(127)))
    );
    assert_eq!(msg.encode_to_bytes().unwrap()[..], raw);
    let sub_millisecond = ControlStreamMessage::Goaway(GoawayMessage {
        new_session_uri: String::new(),
        timeout: Some(Duration::from_nanos(1)),
    });
    assert_eq!(
        &sub_millisecond.encode_to_bytes().unwrap()[..],
        &[0x10, 2, 0, 1]
    );
    for (len, timeout) in [(8193, None), (0, Some(Duration::MAX))] {
        let msg = ControlStreamMessage::Goaway(GoawayMessage {
            new_session_uri: "x".repeat(len),
            timeout,
        });
        let mut buf = BytesMut::from(&[1][..]);
        assert!(msg.encode(&mut ByteWriter::new(&mut buf)).is_err());
        assert_eq!(&buf[..], &[1]);
    }
}

#[test]
fn namespace_and_track_elements_are_bounded_opaque_bytes() {
    for raw in [&[0, 1, 0xff][..], &[1, 1, 0xf9, 1, 0]] {
        let name = FullTrackName::decode_exact(raw).unwrap();
        assert_eq!(name.encode_to_bytes().unwrap(), raw);
        assert_eq!(FullTrackName::inspect_slice(raw).parsed.unwrap(), name);
    }
    for raw in [&[1, 0, 1, b'a'][..], &[1, 1, b'a', 0], &[33]] {
        assert!(FullTrackName::decode_exact(raw).is_err());
    }
}

#[test]
fn subgroup_first_object_and_vi64_keep_their_wire_boundaries() {
    // First Object | Default Priority | SUBGROUP. Alias 64 fits in one octet.
    let bytes = INTEROP.subgroup_header.as_slice();
    let report = UniStreamHeader::inspect_slice(bytes);
    let header = report.parsed.unwrap();
    assert!(
        matches!(header, UniStreamHeader::Subgroup(h) if h.first_object && h.track_alias == TrackAlias(64) && h.group_id == GroupId(128))
    );
    assert_eq!(header.encode_to_bytes().unwrap().as_ref(), bytes);
    for cut in 0..bytes.len() {
        let mut buf = BytesMut::from(&bytes[..cut]);
        assert!(UniStreamHeader::try_decode(&mut buf).unwrap().is_none());
        assert_eq!(&buf[..], &bytes[..cut]);
    }
    let truncated = UniStreamHeader::inspect_slice(&bytes[..3]);
    let group = truncated.tree.find_by_path("group_id").unwrap();
    assert_eq!(group.status, NodeStatus::Truncated);
    assert_eq!(group.span, wire_codec::BitSpan::from_byte_range(2, 3));
    assert_eq!(group.coding, wire_codec::BitCoding::Vi64);
    let mut raw = vec![0xff; 9];
    raw.extend_from_slice(&[0, 3]);
    let record = SubgroupObjectRecord::inspect_slice_with(&raw, false)
        .parsed
        .unwrap();
    assert_eq!(record.object_id(None).unwrap(), ObjectId(u64::MAX));
    for base in [ObjectId(0), ObjectId(u64::MAX)] {
        assert_eq!(
            record
                .object_id(Some(base))
                .unwrap_err()
                .session_error_code(),
            SessionErrorCode::DeltaEncodingOverflow
        );
    }
}

#[test]
fn subgroup_and_fetch_share_property_deltas_and_vi64() {
    let properties = vec![
        LocProperty::Timescale(NonZeroU64::new(64).unwrap()),
        LocProperty::Timestamp(128),
    ];
    // Both layouts encode keys 8 then 16 as 8 followed by a delta of 8.
    let subgroup = INTEROP.subgroup_object.as_slice();
    let record = SubgroupObjectRecord::inspect_slice_with(subgroup, true)
        .parsed
        .unwrap();
    assert_eq!(record.properties, properties);
    let mut buf = BytesMut::new();
    record
        .encode_with(&mut ByteWriter::new(&mut buf), true)
        .unwrap();
    assert_eq!(&buf[..], subgroup);
    assert_eq!(record.payload.as_ref(), b"x");
    let fetch = INTEROP.fetch_object.as_slice();
    let mut state = FetchStreamState::new(GroupOrder::Ascending);
    let record = FetchObjectRecord::inspect_slice_with(fetch, &state)
        .parsed
        .unwrap();
    assert!(matches!(&record, FetchObjectRecord::Object {
            group_id: GroupId(1), object_id: ObjectId(2), properties: actual, payload, ..
        } if *actual == properties && payload.as_ref() == b"x"));
    let mut buf = BytesMut::new();
    state
        .encode(&record, &mut ByteWriter::new(&mut buf))
        .unwrap();
    assert_eq!(&buf[..], fetch);

    let mut raw = vec![16, 0xff];
    raw.extend_from_slice(&u64::MAX.to_be_bytes());
    let mut reader = ByteReader::from_slice(&raw);
    assert_eq!(
        LocProperty::decode_object_properties_body(&mut reader).unwrap(),
        [LocProperty::Timestamp(u64::MAX)]
    );
    let mut raw = vec![2, 0, 0xff];
    raw.extend_from_slice(&u64::MAX.to_be_bytes());
    let err =
        LocProperty::decode_object_properties_body(&mut ByteReader::from_slice(&raw)).unwrap_err();
    assert_eq!(err.session_error_code().to_code(), 0x400);
    let odd = [9, 0xc1, 0, 0]; // length 65,536, with no body
    let err =
        LocProperty::decode_object_properties_body(&mut ByteReader::from_slice(&odd)).unwrap_err();
    assert_eq!(err.session_error_code().to_code(), 0x401);
}

#[test]
fn shared_datagram_preserves_immutable_bytes_and_resolves_the_nested_timestamp() {
    let raw = INTEROP.immutable_datagram.as_slice();
    let packet = ObjectDatagram::decode_exact(raw).unwrap();
    assert_eq!(ObjectDatagram::inspect_slice(raw).parsed.unwrap(), packet);
    assert_eq!(packet.track_alias, TrackAlias(u64::MAX));
    assert_eq!(packet.group_id, GroupId(1));
    assert_eq!(packet.object_id, Some(ObjectId(0)));
    assert_eq!(packet.payload.as_ref(), b"c");
    let view = LocHeaderView::from_object_properties(&packet.properties).unwrap();
    assert_eq!(view.timestamp, Some(5));
    assert_eq!(packet.encode_to_bytes().unwrap().as_ref(), raw);
}

#[test]
fn shared_invalid_and_truncated_subgroups_fail_at_the_record_boundary() {
    for raw in &INTEROP.invalid_subgroups {
        let plain = SubgroupObjectRecord::decode_with_exact(raw.as_slice(), true).unwrap_err();
        let report = SubgroupObjectRecord::inspect_slice_with(raw, true);
        assert_eq!(
            plain.session_error_code(),
            report.parsed.unwrap_err().session_error_code(),
            "{raw:02x?}"
        );
    }
}

#[test]
fn object_status_errors_point_to_the_field_and_keep_the_session_code() {
    let report = ObjectDatagram::inspect_slice(&INTEROP.invalid_datagram_status);
    assert_eq!(
        report.parsed.unwrap_err().session_error_code().to_code(),
        0x202
    );
    let status = report.tree.find_by_path("status").unwrap();
    assert_eq!(status.status, NodeStatus::Invalid);
    assert_eq!(status.span, wire_codec::BitSpan::from_byte_range(3, 4));
    assert!(status.value_info().is_none());
    let state = FetchStreamState::new(GroupOrder::Ascending);
    let report = FetchObjectRecord::inspect_slice_with(&[0x80, 0x82], &state);
    assert_eq!(
        report.parsed.unwrap_err().session_error_code().to_code(),
        0x201
    );
    let flags = report.tree.find_by_path("serialization_flags").unwrap();
    assert_eq!(flags.status, NodeStatus::Invalid);
    assert_eq!(flags.span, wire_codec::BitSpan::from_byte_range(0, 2));
    let report = ObjectDatagram::inspect_slice(&[0x2e, 1, 2, 3]);
    assert_eq!(
        report.parsed.unwrap_err().session_error_code().to_code(),
        0x200
    );
    assert_eq!(
        report.tree.find_by_path("flags").unwrap().status,
        NodeStatus::Invalid
    );
    // End markers cannot carry properties, even on a stream that supports them.
    let report = SubgroupObjectRecord::inspect_slice_with(&INTEROP.status_with_properties, true);
    assert_eq!(
        report.parsed.unwrap_err().session_error_code().to_code(),
        0x202
    );
    let report = FetchObjectRecord::inspect_slice_with(&[0x3c, 1, 2, 64, 2, 16, 1, 0], &state);
    assert!(report.parsed.is_ok());
    assert!(report.tree.find_by_path("status").is_none());
}

#[test]
fn full_track_length_excludes_prefixes_and_is_bounded_before_reading() {
    let ns = TrackNamespace::new(vec![Bytes::from_static(b"app")]).unwrap();
    let full = FullTrackName::new(ns.clone(), vec![0xfe; 4093]);
    let raw = full.encode_to_bytes().unwrap();
    assert_eq!(FullTrackName::decode_exact(raw).unwrap(), full);
    assert_eq!(
        FullTrackName::new(ns, vec![1; 4094])
            .encode_to_bytes()
            .unwrap_err()
            .session_error_code()
            .to_code(),
        0x401
    );
    let report = FullTrackName::inspect_slice(&[1, 3, b'a', b'p', b'p', 0x8f, 0xfe]);
    assert_eq!(
        report.parsed.unwrap_err().session_error_code().to_code(),
        0x401
    );
    assert_eq!(
        report.tree.find_by_path("name_len").unwrap().status,
        NodeStatus::Invalid
    );
    assert_eq!(
        TrackNamespace::decode_exact(&[1, 0][..])
            .unwrap_err()
            .session_error_code()
            .to_code(),
        0x302
    );
    assert!(TrackNamespace::new(vec![Bytes::from_static(b"x"); 32]).is_ok());
    assert!(TrackNamespace::new(vec![Bytes::from_static(b"x"); 33]).is_err());
}

#[test]
fn group_order_is_a_single_octet_with_request_specific_defaults() {
    for invalid in [0, 3, 0x80, 0xff] {
        let bytes = [0x16, 7, 1, 0, 1, b't', 1, 0x22, invalid];
        let report = RequestStreamMessage::inspect_slice(&bytes);
        assert!(matches!(
            report.parsed,
            Err(MoqFormatError::InvalidParameter(0x22))
        ));
        let order = report
            .tree
            .find_by_path("message_payload.parameters.parameter[0].value")
            .unwrap();
        assert_eq!(order.status, NodeStatus::Invalid);
        assert_eq!(order.span, wire_codec::BitSpan::from_byte_range(8, 9));
    }
    let fetch = [0x16, 5, 1, 0, 1, b't', 0];
    let subscribe = [3, 5, 1, 0, 1, b't', 0];
    assert!(matches!(
        RequestStreamMessage::decode_exact(&fetch[..]).unwrap(),
        RequestStreamMessage::Fetch(m) if m.group_order() == GroupOrder::Ascending
    ));
    assert!(matches!(
        RequestStreamMessage::decode_exact(&subscribe[..]).unwrap(),
        RequestStreamMessage::Subscribe(m) if m.group_order().is_none()
    ));
    let raw = [0x16, 7, 1, 0, 1, b't', 1, 0x22, 2];
    let response = RequestStreamMessage::decode_exact(&raw[..]).unwrap();
    assert_eq!(response.encode_to_bytes().unwrap()[..], raw);
    assert!(matches!(
        response,
        RequestStreamMessage::Fetch(m) if m.group_order() == GroupOrder::Descending
    ));
}

#[test]
fn object_properties_and_status_distinguish_fetch_and_subgroup_layouts() {
    let mut sg_obj_buf = BytesMut::new();
    SubgroupObjectRecord {
        object_id_delta: 0,
        properties: vec![LocProperty::Timestamp(20_000)],
        status: ObjectStatus::Normal,
        payload: Bytes::new(),
    }
    .encode_with(&mut ByteWriter::new(&mut sg_obj_buf), true)
    .unwrap();
    let sg_obj_report = SubgroupObjectRecord::inspect_slice_with(&sg_obj_buf, true);
    assert!(sg_obj_report.parsed.is_ok());
    let sg_props = sg_obj_report.tree.find_by_path("properties").unwrap();
    let sg_prop_cites: Vec<_> = sg_props.semantics().refs().map(|r| r.citation()).collect();
    assert_eq!(
        sg_prop_cites,
        [
            "draft-ietf-moq-transport §11.1.2",
            "draft-ietf-moq-loc §2.3",
            "draft-ietf-moq-transport §11.3.1",
        ]
    );
    let sg_status = sg_obj_report.tree.find_by_path("status").unwrap();
    assert_eq!(
        sg_status.semantics().refs().copied().collect::<Vec<_>>(),
        [
            media_standards::MOQT_23.reference(RefRole::ValueTable, Some("11.1.1")),
            media_standards::MOQT_23.reference(RefRole::Semantics, Some("11.1.1")),
            media_standards::MOQT_23.reference(RefRole::Syntax, Some("11.3.1")),
        ]
    );
    assert_eq!(sg_status.value_info().unwrap().label, "Normal");

    let fetch_obj = FetchObjectRecord::Object {
        group_id: GroupId(1),
        subgroup_id: Some(SubgroupId(0)),
        object_id: ObjectId(2),
        publisher_priority: PublisherPriority(64),
        properties: vec![LocProperty::Timestamp(10_000)],
        payload: Bytes::from_static(b"opus"),
    };
    let state = FetchStreamState::new(GroupOrder::Ascending);
    let mut fetch_obj_bytes = BytesMut::new();
    state
        .clone()
        .encode(&fetch_obj, &mut ByteWriter::new(&mut fetch_obj_bytes))
        .unwrap();
    let fetch_obj_report = FetchObjectRecord::inspect_slice_with(&fetch_obj_bytes, &state);
    assert_eq!(fetch_obj_report.parsed.unwrap(), fetch_obj);
    let group = fetch_obj_report.tree.find_by_path("group_id").unwrap();
    assert!(group.semantics().refs().copied().eq([
        media_standards::MOQT_23.reference(RefRole::Semantics, Some("11.4.1.1")),
        media_standards::MOQT_23.reference(RefRole::Semantics, Some("11.4.2.1")),
        media_standards::MOQT_23.reference(RefRole::Syntax, Some("11.4.1")),
    ]));
    let props = fetch_obj_report.tree.find_by_path("properties").unwrap();
    assert!(props.semantics().refs().copied().eq([
        media_standards::MOQT_23.reference(RefRole::Syntax, Some("11.1.2")),
        media_standards::LOC_05.reference(RefRole::Semantics, Some("2.3")),
        media_standards::MOQT_23.reference(RefRole::Syntax, Some("11.4.1")),
    ]));
    assert!(fetch_obj_report.tree.find_by_path("status").is_none());
}

#[test]
fn datagram_flags_expose_their_constraint() {
    let dgram_bytes = ObjectDatagram {
        track_alias: TrackAlias(2),
        group_id: GroupId(9),
        object_id: Some(ObjectId(4)),
        publisher_priority: Some(PublisherPriority(10)),
        end_of_group: false,
        properties: vec![LocProperty::Timestamp(20_000)],
        status: ObjectStatus::Normal,
        payload: Bytes::from_static(b"dgram"),
    }
    .encode_to_bytes()
    .unwrap();
    let dgram_report = ObjectDatagram::inspect_slice(&dgram_bytes);
    assert!(dgram_report.parsed.is_ok());
    let dgram_flags = dgram_report.tree.find_by_path("flags").unwrap();
    assert_eq!(
        dgram_flags.semantics().refs().next().unwrap().role,
        RefRole::Constraint
    );
    assert_eq!(
        dgram_flags.semantics().refs().next().unwrap().citation(),
        "draft-ietf-moq-transport §11.2.1"
    );
}

#[test]
fn marking_flags_retain_both_rfc_and_loc_roles() {
    let vfm_bytes = VideoFrameMarking {
        start_of_frame: true,
        end_of_frame: true,
        independent: true,
        discardable: false,
        base_layer_sync: true,
        temporal_layer_id: 2,
        spatial_layer_id: Some(5),
        tl0_pic_idx: Some(11),
    }
    .to_bytes()
    .unwrap();
    let vfm_report = VideoFrameMarking::inspect_slice(&vfm_bytes);
    assert!(vfm_report.parsed.is_ok());
    let ind = vfm_report.tree.find_by_path("flags.independent").unwrap();
    let vfm_cites: Vec<_> = ind.semantics().refs().map(|r| r.citation()).collect();
    assert_eq!(
        vfm_cites,
        [
            "RFC 9626 §3.1",
            "RFC 9626 §3.1",
            "draft-ietf-moq-loc §2.3.2.2"
        ]
    );
    let lid = vfm_report.tree.find_by_path("spatial_layer_id").unwrap();
    assert_eq!(vfm_bytes[..], [0xea, 5, 11]);
    assert_eq!(lid.value, wire_codec::SyntaxValue::UInt(5));
}

#[test]
fn http3_settings_and_goaway_retain_webtransport_context() {
    let control_init = H3Frame::encode_server_control_stream_init(true);
    let settings_report = H3Frame::inspect_slice(&control_init[1..]);
    assert!(settings_report.parsed.is_ok());
    let setting_id = settings_report
        .tree
        .find_by_path("frame_payload.setting_id")
        .unwrap();
    let setting_cites: Vec<_> = setting_id
        .semantics()
        .refs()
        .map(|r| (r.spec, r.clause, r.role))
        .collect();
    use media_standards::{
        RFC9114, WEBTRANSPORT_HTTP3_02, WEBTRANSPORT_HTTP3_07, WEBTRANSPORT_HTTP3_17,
    };
    assert_eq!(
        setting_cites,
        [
            (&RFC9114, Some("7.2.4"), RefRole::Syntax),
            (&RFC9114, Some("7.2.4.1"), RefRole::Constraint),
            (&WEBTRANSPORT_HTTP3_17, Some("3.1"), RefRole::Semantics),
            (&WEBTRANSPORT_HTTP3_07, Some("8.2"), RefRole::ValueTable),
            (&WEBTRANSPORT_HTTP3_02, Some("8.2"), RefRole::ValueTable),
            (&RFC9114, Some("7.1"), RefRole::Syntax),
        ]
    );

    let h3_goaway_bytes = H3Frame::Goaway(4).encode_to_bytes().unwrap();
    let h3_goaway_report = H3Frame::inspect_slice(&h3_goaway_bytes);
    assert!(h3_goaway_report.parsed.is_ok());
    let goaway_id = h3_goaway_report
        .tree
        .find_by_path("frame_payload.goaway_id")
        .unwrap();
    assert_eq!(goaway_id.status, NodeStatus::Ok);
    assert_eq!(
        goaway_id.semantics().refs().next().unwrap().citation(),
        "RFC 9114 §7.2.6"
    );
}
