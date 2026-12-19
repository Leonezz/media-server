use std::{num::NonZeroU64, str::FromStr, time::Duration};

use tokio_util::bytes::{Bytes, BytesMut};
use wire_codec::{ByteReader, ByteWriter, WireDecode, WireEncode, WireEncodeWith};

use crate::{
    codec_id::WebCodecsCodec,
    errors::MoqFormatError,
    loc::{AudioLevel, LocHeaderView, LocProperty, VideoFrameMarking},
    msf::{
        MsfCatalog, MsfCatalogDelta, MsfCatalogDocument, MsfPackaging, MsfStreamMapping, MsfTrack,
        MsfTrackClone, MsfTrackRemoveRef, MsfTrackRole,
    },
    primitives::{
        FullTrackName, GroupId, Location, ObjectId, PublisherPriority, RequestId, SubgroupId,
        SubscriberPriority, TrackAlias, TrackNamespace,
    },
    transport::{
        data_streams::{
            FetchHeader, FetchObjectRecord, ObjectDatagram, ObjectStatus, SubgroupHeader,
            SubgroupIdMode, SubgroupObjectRecord, UniStreamHeader,
        },
        error_codes::{RequestErrorCode, SessionErrorCode},
        kvp::{RawKeyValuePair, decode_counted_kvps, encode_counted_kvps},
        messages::{
            ControlStreamMessage, FetchMode, FetchRequest, GoawayMessage, PublishNamespaceRequest,
            PublishRequest, RequestErrorMessage, RequestOkMessage, RequestStreamMessage,
            RequestUpdateMessage, SetupMessage, SubscribeOkMessage, SubscribeRequest,
        },
        params::{AuthToken, GroupOrder, MessageParameter, SetupOption, SubscriptionFilter},
    },
    varint::{QUIC_VARINT_MAX, QuicVarInt},
    webtransport::{
        H3Frame, WebTransportConnectRequest, decode_wt_datagram, encode_wt_datagram,
        qpack::{HeaderField, decode_qpack_headers},
    },
};

#[test]
fn field_errors_keep_the_wire_location_and_drop_untrusted_text() {
    use yams_diagnostics::{Diagnostic, DiagnosticReport, find_source};

    let mut reader = ByteReader::new(Bytes::from_static(&[3, b'x']));
    let err = crate::varint::read_varint_string(&mut reader, "track.name").unwrap_err();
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
    assert!(report.to_string().contains("field=track.name"));

    let mut reader = ByteReader::new(Bytes::from_static(b"\x08PRIVATE\xff"));
    let err = crate::varint::read_varint_string(&mut reader, "track.name").unwrap_err();
    assert_eq!(
        find_source::<std::str::Utf8Error>(&err)
            .unwrap()
            .valid_up_to(),
        7
    );
    assert!(!format!("{err:?} {err}").contains("PRIVATE"));

    let error =
        MsfCatalogDocument::from_json_slice(br#"{"version":"PRIVATE","tracks":[]}"#).unwrap_err();
    assert!(find_source::<serde_json::Error>(&error).is_some());
    assert!(!format!("{error:?} {error}").contains("PRIVATE"));
    let mut snapshot = MsfCatalog::default();
    let failure = snapshot
        .apply_delta(&MsfCatalogDelta {
            delta_update: true,
            generated_at: None,
            add_tracks: vec![],
            remove_tracks: vec![MsfTrackRemoveRef {
                namespace: None,
                name: "PRIVATE".into(),
            }],
            clone_tracks: vec![],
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
    encode_counted_kvps(&pairs, &mut ByteWriter::new(&mut buf)).unwrap();

    let mut reader = ByteReader::from_bytes(buf.freeze());
    let decoded = decode_counted_kvps(&mut reader, "test").unwrap();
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
            SetupOption::MaxRequestId(RequestId(100)),
            SetupOption::AuthorizationToken(AuthToken::UseValue {
                token_type: 1,
                token_value: Bytes::from_static(b"secret-cat"),
            }),
            SetupOption::MoqtImplementation("yams/0.1.0".to_owned()),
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
                MessageParameter::SubscriptionFilter(SubscriptionFilter::AbsoluteStart {
                    start: Location {
                        group: GroupId(10),
                        object: ObjectId(0),
                    },
                }),
                MessageParameter::GroupOrder(GroupOrder::Descending),
            ],
        }),
        RequestStreamMessage::SubscribeOk(SubscribeOkMessage {
            request_id: RequestId(0),
            track_alias: TrackAlias(1),
            parameters: vec![MessageParameter::PublisherPriority(PublisherPriority(64))],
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
            group_order: GroupOrder::Ascending,
            largest_location: Some(Location {
                group: GroupId(5),
                object: ObjectId(12),
            }),
            forward: true,
            parameters: vec![],
        }),
        RequestStreamMessage::Fetch(FetchRequest {
            request_id: RequestId(6),
            subscriber_priority: SubscriberPriority(16),
            group_order: GroupOrder::Ascending,
            mode: FetchMode::Standalone {
                track: FullTrackName::new(ns, "video"),
                start: Location {
                    group: GroupId(8),
                    object: ObjectId(0),
                },
                end: Location {
                    group: GroupId(9),
                    object: ObjectId(30),
                },
            },
            parameters: vec![],
        }),
        RequestStreamMessage::RequestUpdate(RequestUpdateMessage {
            request_id: RequestId(0),
            parameters: vec![MessageParameter::Forward(true)],
        }),
        RequestStreamMessage::RequestOk(RequestOkMessage {
            request_id: RequestId(2),
            parameters: vec![],
        }),
        RequestStreamMessage::RequestError(RequestErrorMessage {
            request_id: RequestId(6),
            error_code: RequestErrorCode::TrackDoesNotExist,
            retry_interval_ms: Some(1500),
            reason_phrase: "stream offline".to_owned(),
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

    let view = LocHeaderView::from_properties(&parsed_objs[0].properties);
    assert_eq!(view.timestamp_ns(None), Some(33_333_000));
    assert!(view.video_frame_marking.unwrap().independent);

    // Fetch stream roundtrip
    let mut fetch_buf = BytesMut::new();
    let fobj = FetchObjectRecord {
        group_id: GroupId(1),
        subgroup_id: SubgroupId(0),
        object_id: ObjectId(2),
        publisher_priority: PublisherPriority(64),
        properties: vec![LocProperty::AudioLevel(AudioLevel::new(true, 18).unwrap())],
        status: ObjectStatus::Normal,
        payload: Bytes::from_static(b"opus-frame"),
    };
    {
        let mut w = ByteWriter::new(&mut fetch_buf);
        FetchHeader {
            request_id: RequestId(8),
        }
        .encode(&mut w)
        .unwrap();
        fobj.encode(&mut w).unwrap();
    }
    assert_eq!(
        UniStreamHeader::try_decode(&mut fetch_buf).unwrap(),
        Some(UniStreamHeader::Fetch(FetchHeader {
            request_id: RequestId(8)
        }))
    );
    assert_eq!(
        FetchObjectRecord::try_decode(&mut fetch_buf).unwrap(),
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
    let snap = MsfCatalog {
        version: 1,
        generated_at: Some(1_700_000_000_000),
        is_complete: Some(true),
        tracks: vec![
            MsfTrack {
                namespace: None,
                name: "video-1080".to_owned(),
                packaging: MsfPackaging::Loc,
                role: Some(MsfTrackRole::Video),
                is_live: true,
                stream_mapping: Some(MsfStreamMapping::Group),
                codec: Some(WebCodecsCodec::Avc1 {
                    profile_idc: 0x64,
                    constraint_flags: 0x00,
                    level_idc: 0x28,
                }),
                width: Some(1920),
                height: Some(1080),
                framerate: Some(30.0),
                bitrate: Some(4_000_000),
                timescale: Some(1_000_000),
                samplerate: None,
                channel_config: None,
                init_data: None,
                render_group: Some(1),
                alt_group: Some(1),
                depends: vec![],
            }
            .with_init_data_bytes(&[1, 2, 3, 4]),
        ],
    };

    let json = MsfCatalogDocument::Snapshot(snap.clone())
        .to_json_vec()
        .unwrap();
    let MsfCatalogDocument::Snapshot(mut parsed) =
        MsfCatalogDocument::from_json_slice(&json).unwrap()
    else {
        panic!("expected snapshot");
    };
    assert_eq!(parsed, snap);
    assert_eq!(
        parsed.tracks[0].decoded_init_data().unwrap().unwrap(),
        vec![1, 2, 3, 4]
    );

    let delta = MsfCatalogDelta {
        delta_update: true,
        generated_at: Some(1_700_000_001_000),
        add_tracks: vec![MsfTrack {
            namespace: None,
            name: "audio".to_owned(),
            packaging: MsfPackaging::Loc,
            role: Some(MsfTrackRole::Audio),
            is_live: true,
            stream_mapping: Some(MsfStreamMapping::Group),
            codec: Some(WebCodecsCodec::Opus),
            width: None,
            height: None,
            framerate: None,
            bitrate: Some(128_000),
            timescale: Some(1_000_000),
            samplerate: Some(48_000),
            channel_config: Some("2".to_owned()),
            init_data: None,
            render_group: Some(1),
            alt_group: None,
            depends: vec![],
        }],
        remove_tracks: vec![],
        clone_tracks: vec![MsfTrackClone {
            parent_name: "video-1080".to_owned(),
            name: "video-720".to_owned(),
            codec: None,
            width: Some(1280),
            height: Some(720),
            framerate: None,
            bitrate: Some(1_800_000),
            init_data: None,
        }],
    };
    let delta_json = MsfCatalogDocument::Delta(delta).to_json_vec().unwrap();
    let MsfCatalogDocument::Delta(parsed_delta) =
        MsfCatalogDocument::from_json_slice(&delta_json).unwrap()
    else {
        panic!("expected delta");
    };
    parsed.apply_delta(&parsed_delta).unwrap();
    assert_eq!(parsed.tracks.len(), 3);
    assert_eq!(parsed.tracks[2].name, "video-720");
    assert_eq!(parsed.tracks[2].width, Some(1280));

    // Remove video-1080
    parsed
        .apply_delta(&MsfCatalogDelta {
            delta_update: true,
            generated_at: None,
            add_tracks: vec![],
            remove_tracks: vec![MsfTrackRemoveRef {
                namespace: None,
                name: "video-1080".to_owned(),
            }],
            clone_tracks: vec![],
        })
        .unwrap();
    assert_eq!(parsed.tracks.len(), 2);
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
        HeaderField::new(":protocol", "webtransport"),
        HeaderField::new(":scheme", "https"),
        HeaderField::new(":authority", "localhost:4443"),
        HeaderField::new(":path", "/moq"),
        HeaderField::new("wt-available-protocols", "\"moqt\", \"moqt-23\""),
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
    let req = WebTransportConnectRequest::from_headers(&decoded_hdrs).unwrap();
    assert_eq!(req.path, "/moq");
    assert_eq!(req.available_protocols, vec!["moqt", "moqt-23"]);

    let mut resp_buf = BytesMut::from(
        WebTransportConnectRequest::encode_accept_response(Some("moqt"))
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
    let huge = QuicVarInt::new(QUIC_VARINT_MAX)
        .unwrap()
        .encode_to_bytes()
        .unwrap();
    let limit = QuicVarInt::new(wire_codec::DEFAULT_MAX_WIRE_FRAME_LEN as u64)
        .unwrap()
        .encode_to_bytes()
        .unwrap();
    for fetch in [false, true] {
        let header: &[u8] = if fetch { &[0, 0, 0, 0] } else { &[0] };
        let decode = |buf: &mut BytesMut| {
            if fetch {
                FetchObjectRecord::try_decode(buf).map(|r| r.is_some())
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
        buf.extend_from_slice(&QuicVarInt::new(65536).unwrap().encode_to_bytes().unwrap());
        let capacity = buf.capacity();
        assert!(!decode(&mut buf).unwrap());
        assert_eq!(buf.capacity(), capacity);
    }
}
