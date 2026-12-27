use std::{num::NonZeroU64, str::FromStr, time::Duration};

use bytes::{Bytes, BytesMut};
use wire_codec::{
    ByteReader, ByteWriter, NodeStatus, RefRole, WireDecode, WireEncode, WireEncodeWith,
    WireInspect, WireInspectWith,
};

use crate::{
    codec_id::WebCodecsCodec,
    errors::MoqFormatError,
    loc::{AudioLevel, LocHeaderView, LocProperty, VideoFrameMarking},
    msf::{
        MsfCatalog, MsfCatalogDelta, MsfCatalogDocument, MsfPackaging, MsfSFrameConfig,
        MsfStreamMapping, MsfTrack, MsfTrackClone, MsfTrackRemoveRef, MsfTrackRole,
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
                sframe: Some(MsfSFrameConfig {
                    cipher_suite: 0x0001,
                    key_id: 7,
                }),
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
            sframe: None,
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

    // Reject unsupported SFrame cipher suite IDs on catalog parse.
    let mut bad = snap;
    bad.tracks[0].sframe = Some(MsfSFrameConfig {
        cipher_suite: 0x0099,
        key_id: 1,
    });
    let bad_json = MsfCatalogDocument::Snapshot(bad).to_json_vec().unwrap();
    assert!(matches!(
        MsfCatalogDocument::from_json_slice(&bad_json),
        Err(MoqFormatError::UnsupportedSFrameCipherSuite(0x0099))
    ));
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
    for fetch in [false, true] {
        let encode_len = |value| {
            let mut buf = BytesMut::new();
            let mut writer = ByteWriter::new(&mut buf);
            if fetch {
                writer.write_quic_varint(value).unwrap();
            } else {
                writer.write_vi64(value);
            }
            buf.freeze()
        };
        let huge = encode_len(if fetch { QUIC_VARINT_MAX } else { u64::MAX });
        let limit = encode_len(wire_codec::DEFAULT_MAX_WIRE_FRAME_LEN as u64);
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
        buf.extend_from_slice(&encode_len(65536));
        let capacity = buf.capacity();
        assert!(!decode(&mut buf).unwrap());
        assert_eq!(buf.capacity(), capacity);
    }
}

#[test]
fn control_framing_and_goaway_timeout_cite_different_drafts() {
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
    let framing = media_standards::MOQT_16.reference(RefRole::Syntax, Some("9"));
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

    let max_req_bytes = ControlStreamMessage::MaxRequestId(RequestId(42))
        .encode_to_bytes()
        .unwrap();
    let max_req_report = ControlStreamMessage::inspect_slice(&max_req_bytes);
    assert!(max_req_report.parsed.is_ok());
    let req_id = max_req_report
        .tree
        .find_by_path("message_payload.request_id")
        .unwrap();
    assert!(req_id.semantics().refs().copied().eq([
        media_standards::MOQT_16.reference(RefRole::Syntax, Some("9.5")),
        media_standards::MOQT_16.reference(RefRole::Syntax, Some("9.6")),
    ]));
}

#[test]
fn subscribe_separates_framing_from_track_naming() {
    let framing = media_standards::MOQT_16.reference(RefRole::Syntax, Some("9"));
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
fn publish_ok_distinguishes_inline_layout_from_filter_syntax() {
    use crate::transport::messages::PublishOkMessage;

    let pub_ok_bytes = RequestStreamMessage::PublishOk(PublishOkMessage {
        request_id: RequestId(4),
        forward: true,
        subscriber_priority: SubscriberPriority(16),
        group_order: GroupOrder::Ascending,
        filter: SubscriptionFilter::AbsoluteRange {
            start: Location {
                group: GroupId(2),
                object: ObjectId(1),
            },
            end_group: GroupId(5),
        },
        parameters: vec![],
    })
    .encode_to_bytes()
    .unwrap();
    let pub_ok_report = RequestStreamMessage::inspect_slice(&pub_ok_bytes);
    assert!(pub_ok_report.parsed.is_ok());
    let filter = pub_ok_report
        .tree
        .find_by_path("message_payload.filter")
        .unwrap();
    assert!(
        filter
            .semantics()
            .refs()
            .copied()
            .eq([media_standards::MOQT_14.reference(RefRole::Syntax, Some("9.14"))])
    );
    let filter_start = pub_ok_report
        .tree
        .find_by_path("message_payload.filter.start")
        .unwrap();
    assert_eq!(
        *filter_start.semantics().refs().next().unwrap(),
        media_standards::MOQT_16.reference(RefRole::Syntax, Some("1.4.1"))
    );
    let filter_type = pub_ok_report
        .tree
        .find_by_path("message_payload.filter.filter_type")
        .unwrap();
    assert_eq!(
        *filter_type.semantics().refs().next().unwrap(),
        media_standards::MOQT_16.reference(RefRole::Syntax, Some("5.1.2"))
    );
}

#[test]
fn request_error_exposes_retry_units_and_reason_phrase_source() {
    let err_bytes = RequestStreamMessage::RequestError(RequestErrorMessage {
        request_id: RequestId(6),
        error_code: RequestErrorCode::TrackDoesNotExist,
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
        ["draft-ietf-moq-transport §11.4.1"]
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
        let fetch = [1, 0, 2, 64, 0, 0, code];
        assert_eq!(
            FetchObjectRecord::decode_exact(&fetch[..]).unwrap().status,
            expected
        );
    }
    let missing = [1, 0, 2, 64, 0, 0, 1];
    let mut fetch = FetchObjectRecord::decode_exact(&missing[..]).unwrap();
    assert_eq!(fetch.status, ObjectStatus::ObjectDoesNotExist);
    fetch.properties.push(LocProperty::Timestamp(0));
    assert!(fetch.encode_to_bytes().is_err());
    fetch.properties.clear();
    fetch.payload = Bytes::from_static(b"x");
    assert!(fetch.encode_to_bytes().is_err());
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
        if code != 1 {
            assert!(
                FetchObjectRecord::inspect_slice(&[1, 0, 2, 64, 0, 0, code])
                    .parsed
                    .is_err()
            );
        }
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
    let bytes = [0x10, 0, 2, 0, 0];
    assert_eq!(msg.encode_to_bytes().unwrap()[..], bytes);
    assert_eq!(ControlStreamMessage::decode_exact(&bytes[..]).unwrap(), msg);
    assert!(
        ControlStreamMessage::inspect_slice(&[0x10, 0, 1, 0])
            .parsed
            .is_err()
    );
    let raw = [0x10, 0, 2, 0, 127];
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
        &[0x10, 0, 2, 0, 1]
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
    let bytes = [0x70, 0x40, 0x80, 0x80];
    let report = UniStreamHeader::inspect_slice(&bytes);
    let header = report.parsed.unwrap();
    assert!(
        matches!(header, UniStreamHeader::Subgroup(h) if h.first_object && h.track_alias == TrackAlias(64) && h.group_id == GroupId(128))
    );
    assert_eq!(header.encode_to_bytes().unwrap()[..], bytes);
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
fn properties_share_the_bounded_parent_cursor_and_preserve_their_layout() {
    use wire_codec::{BitHit, BitSpan, SyntaxValue, WireDecodeWith};
    // VI64 keys 8, then delta 1. One marking octet, followed by the media length and payload.
    let raw = [0, 5, 8, 64, 1, 1, 0xe0, 1, b'x'];
    let report = SubgroupObjectRecord::inspect_slice_with(&raw, true);
    let record = report.parsed.unwrap();
    assert_eq!(
        record,
        SubgroupObjectRecord::decode_with_exact(&raw[..], true).unwrap()
    );
    assert_eq!(record.encode_with_to_bytes(true).unwrap().as_ref(), &raw);
    let tree = report.tree;
    let node = |path| {
        tree.find_by_path(path)
            .unwrap_or_else(|| panic!("missing {path}"))
    };
    assert_eq!(
        node("properties.entry[0].value").span,
        BitSpan::from_byte_range(3, 4)
    );
    assert_eq!(node("properties.entry[1].key").value, SyntaxValue::UInt(1));
    assert_eq!(
        node("properties.entry[1].resolved_key").value,
        SyntaxValue::UInt(9)
    );
    assert_eq!(
        node("properties.entry[1].length").span,
        BitSpan::from_byte_range(5, 6)
    );
    let marker = node("properties.entry[1].value.flags.independent");
    assert_eq!(marker.span.byte_range(), 6..7);
    assert_eq!(tree.node_at_bit(marker.span.start), BitHit::Node(marker.id));
    assert_eq!(node("properties").span, BitSpan::from_byte_range(2, 7));
    assert_eq!(node("payload_len").span, BitSpan::from_byte_range(7, 8));

    let fetch = [1, 0, 2, 64, 6, 8, 0x40, 64, 9, 1, 0xe0, 1, b'x'];
    let report = FetchObjectRecord::inspect_slice(&fetch);
    assert_eq!(report.parsed.unwrap().properties, record.properties);
    let node = report.tree.find_by_path("properties.entry[1].key").unwrap();
    assert_eq!(node.value, SyntaxValue::UInt(9));
    assert_eq!(node.span, BitSpan::from_byte_range(8, 9));
    assert!(
        report
            .tree
            .find_by_path("properties.entry[1].resolved_key")
            .is_none()
    );
    let datagram = [0x0d, 1, 2, 5, 8, 64, 1, 1, 0xe0, b'x'];
    let report = ObjectDatagram::inspect_slice(&datagram);
    let parsed = report.parsed.unwrap();
    assert_eq!(parsed.properties, record.properties);
    assert_eq!(parsed.payload.as_ref(), b"x");
    let node = report
        .tree
        .find_by_path("properties.entry[1].value.flags.independent")
        .unwrap();
    assert_eq!(node.span.byte_range(), 8..9);
    for end in 0..raw.len() {
        assert!(
            SubgroupObjectRecord::inspect_slice_with(&raw[..end], true)
                .parsed
                .is_err()
        );
        assert!(SubgroupObjectRecord::decode_with_exact(&raw[..end], true).is_err());
    }

    // A two-octet value cannot consume the following length or payload.
    let truncated = [0, 3, 9, 2, 0xe0, 1, b'x'];
    for error in [
        SubgroupObjectRecord::inspect_slice_with(&truncated, true)
            .parsed
            .unwrap_err(),
        SubgroupObjectRecord::decode_with_exact(&truncated[..], true).unwrap_err(),
    ] {
        assert!(
            matches!(
                error,
                crate::errors::MoqFormatError::TruncatedKeyValue {
                    key: 9,
                    block_offset: 2,
                    ..
                }
            ),
            "{error:?}"
        );
    }
    let invalid = [0, 2, 8, 0, 1, b'x'];
    let report = SubgroupObjectRecord::inspect_slice_with(&invalid, true);
    assert!(report.parsed.is_err());
    let node = report
        .tree
        .find_by_path("properties.entry[0].value")
        .unwrap();
    assert_eq!(node.status, NodeStatus::Invalid);
    assert_eq!(node.span, BitSpan::from_byte_range(3, 4));
    let unknown = [0, 6, 9, 4, 1, 2, 3, 4, 1, b'x'];
    let record = SubgroupObjectRecord::inspect_slice_with(&unknown, true)
        .parsed
        .unwrap();
    assert!(matches!(
        record.properties.as_slice(),
        [LocProperty::Unknown(_)]
    ));
    assert_eq!(
        record.encode_with_to_bytes(true).unwrap().as_ref(),
        &unknown
    );
}

#[test]
fn properties_and_fetch_extensions_have_distinct_type_and_integer_encodings() {
    let properties = vec![
        LocProperty::Timescale(NonZeroU64::new(64).unwrap()),
        LocProperty::Timestamp(128),
    ];
    // Properties use type deltas and vi64. FETCH extensions carry absolute types and QUIC integers.
    let subgroup = [0, 5, 8, 64, 8, 0x80, 0x80, 1, b'x'];
    let record = SubgroupObjectRecord::inspect_slice_with(&subgroup, true)
        .parsed
        .unwrap();
    assert_eq!(record.properties, properties);
    let mut buf = BytesMut::new();
    record
        .encode_with(&mut ByteWriter::new(&mut buf), true)
        .unwrap();
    assert_eq!(&buf[..], &subgroup);
    let fetch = [1, 0, 2, 64, 6, 8, 0x40, 64, 16, 0x40, 128, 1, b'x'];
    let record = FetchObjectRecord::decode_exact(&fetch[..]).unwrap();
    assert_eq!(record.properties, properties);
    assert_eq!(&record.encode_to_bytes().unwrap()[..], &fetch);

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
fn object_status_errors_point_to_the_field_and_keep_the_session_code() {
    let report = ObjectDatagram::inspect_slice(&[0x2c, 1, 2, 1]);
    assert_eq!(
        report.parsed.unwrap_err().session_error_code().to_code(),
        0x202
    );
    let status = report.tree.find_by_path("status").unwrap();
    assert_eq!(status.status, NodeStatus::Invalid);
    assert_eq!(status.span, wire_codec::BitSpan::from_byte_range(3, 4));
    assert!(status.value_info().is_none());
    let report = FetchObjectRecord::inspect_slice(&[1, 0, 2, 64, 0, 0, 1]);
    let status = report.tree.find_by_path("status").unwrap();
    assert_eq!(status.value_info().unwrap().label, "Object Does Not Exist");
    assert_eq!(status.status, NodeStatus::Ok);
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
    let report = SubgroupObjectRecord::inspect_slice_with(&[0, 2, 16, 1, 0, 3], true);
    assert_eq!(
        report.parsed.unwrap_err().session_error_code().to_code(),
        0x202
    );
    assert!(FetchObjectRecord::decode_exact(&[1, 0, 2, 64, 2, 16, 1, 0, 3][..]).is_ok());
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
fn group_order_is_a_single_octet_and_responses_must_be_explicit() {
    for invalid in [
        &[0x18, 0, 7, 1, 0x40, 1, 0, 0, 0, 0][..],
        &[0x18, 0, 6, 1, 0, 0, 0, 0, 0],
    ] {
        let report = RequestStreamMessage::inspect_slice(invalid);
        assert!(report.parsed.is_err());
        let order = report
            .tree
            .find_by_path("message_payload.group_order")
            .unwrap();
        assert_eq!(order.status, NodeStatus::Invalid);
        assert_eq!(order.span, wire_codec::BitSpan::from_byte_range(4, 5));
    }
    let raw = [0x18, 0, 6, 1, 2, 0, 0, 0, 0];
    let mut response = RequestStreamMessage::decode_exact(&raw[..]).unwrap();
    assert_eq!(response.encode_to_bytes().unwrap()[..], raw);
    let RequestStreamMessage::FetchOk(ok) = &mut response else {
        panic!()
    };
    ok.group_order = GroupOrder::Default;
    assert!(response.encode_to_bytes().is_err());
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
            "draft-ietf-moq-loc",
            "draft-ietf-moq-transport §11.3.1",
        ]
    );
    let sg_status = sg_obj_report.tree.find_by_path("status").unwrap();
    assert_eq!(
        *sg_status.semantics().refs().next().unwrap(),
        media_standards::MOQT_23.reference(RefRole::Semantics, Some("11.1.1"))
    );
    assert_eq!(sg_status.value_info().unwrap().label, "Normal");

    let fetch_obj_bytes = FetchObjectRecord {
        group_id: GroupId(1),
        subgroup_id: SubgroupId(0),
        object_id: ObjectId(2),
        publisher_priority: PublisherPriority(64),
        properties: vec![LocProperty::Timestamp(10_000)],
        status: ObjectStatus::Normal,
        payload: Bytes::from_static(b"opus"),
    }
    .encode_to_bytes()
    .unwrap();
    let fetch_obj_report = FetchObjectRecord::inspect_slice(&fetch_obj_bytes);
    assert!(fetch_obj_report.parsed.is_ok());
    let group = fetch_obj_report.tree.find_by_path("group_id").unwrap();
    assert!(
        group
            .semantics()
            .refs()
            .copied()
            .eq([media_standards::MOQT_14.reference(RefRole::Syntax, Some("10.4.4"))])
    );
    let props = fetch_obj_report.tree.find_by_path("properties").unwrap();
    assert!(props.semantics().refs().copied().eq([
        media_standards::MOQT_14.reference(RefRole::Syntax, Some("1.4.2")),
        media_standards::MOQT_14.reference(RefRole::Semantics, Some("10.2.1.2")),
        media_standards::LOC_05.reference(RefRole::Semantics, None),
    ]));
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
    let control_init = H3Frame::encode_control_stream_init();
    let settings_report = H3Frame::inspect_slice(&control_init[1..]);
    assert!(settings_report.parsed.is_ok());
    let setting_id = settings_report
        .tree
        .find_by_path("frame_payload.setting_id")
        .unwrap();
    let setting_cites: Vec<_> = setting_id
        .semantics()
        .refs()
        .map(|r| (r.citation(), r.role))
        .collect();
    assert_eq!(
        setting_cites,
        [
            ("RFC 9114 §7.2.4".to_owned(), RefRole::Syntax),
            ("RFC 9114 §7.2.4.1".to_owned(), RefRole::Constraint),
            (
                "draft-ietf-webtrans-http3 §3.1".to_owned(),
                RefRole::Semantics
            ),
            ("RFC 9114 §7.1".to_owned(), RefRole::Syntax),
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

#[test]
fn msf_member_names_and_extensions_roundtrip_by_object_ordinal() {
    use wire_codec::{BitHit, NodeStatus, TextInspect};
    let raw = r#"{"version":1, "PRIVATE\u0020一":"重复", "tr\u0061cks":[{"name":"一","vendor":42,"packaging":"loc","isLive":true, "extra":42}], "vendor":"重复"}"#;
    let report = MsfCatalogDocument::inspect_text(raw);
    let parsed = report.parsed.unwrap();
    assert_eq!(
        parsed,
        MsfCatalogDocument::from_json_slice(raw.as_bytes()).unwrap()
    );
    let mut last_end = 0;
    for (path, expected) in [
        ("member_name[0]", r#""version""#),
        ("member_name[1]", r#""PRIVATE\u0020一""#),
        ("extension[1]", r#""重复""#),
        ("member_name[2]", r#""tr\u0061cks""#),
        ("tracks.item[0].member_name[0]", r#""name""#),
        ("tracks.item[0].member_name[1]", r#""vendor""#),
        ("tracks.item[0].extension[1]", "42"),
        ("tracks.item[0].member_name[4]", r#""extra""#),
        ("tracks.item[0].extension[4]", "42"),
        ("member_name[3]", r#""vendor""#),
        ("extension[3]", r#""重复""#),
    ] {
        let node = report
            .tree
            .find_by_path(path)
            .unwrap_or_else(|| panic!("{path}"));
        assert!(last_end <= node.span.byte_range().start);
        last_end = node.span.byte_range().end;
        assert_eq!(&raw[node.span.byte_range()], expected);
        assert_eq!(report.tree.node_path(node.id), path);
        assert_eq!(
            report.tree.node_at_bit(node.span.start),
            BitHit::Node(node.id)
        );
    }
    for node in &report.tree.nodes {
        let path = report.tree.node_path(node.id);
        assert_eq!(
            report.tree.find_by_path(&path).unwrap().id,
            node.id,
            "{path}"
        );
    }
    assert!(!format!("{:?}", report.tree).contains("PRIVATE"));

    let duplicate = r#"{"version":1,"tracks":[],"ver\u0073ion":2}"#;
    let report = MsfCatalogDocument::inspect_text(duplicate);
    assert!(report.parsed.is_err());
    assert!(MsfCatalogDocument::from_json_slice(duplicate.as_bytes()).is_err());
    let key = report.tree.find_by_path("member_name[2]").unwrap();
    assert_eq!(key.status, NodeStatus::Invalid);
    assert_eq!(&duplicate[key.span.byte_range()], r#""ver\u0073ion""#);
    assert_eq!(report.tree.diagnostics[0].node_id, key.id);
}

#[test]
fn msf_snapshot_fields_retain_order_escapes_and_original_byte_positions() {
    use wire_codec::{BitHit, TextInspect};
    let raw = r#" {
        "tracks": [
          {"name":"PRIVATE\u0020一","packaging":"loc","isLive":true,
           "namespace":["PRIVATE","cam"],"initData":"PRIVATE_DATA",
           "frame\u0072ate":29.97,"width":1920,"sframe":{"keyId":42,"cipherSuite":2}},
          {"name":"二","packaging":"loc","isLive":false,"width":1920,"depends":["PRIVATE\u0020一"]}
        ],
        "vendor":{"token":"PRIVATE_KEY"},"version":1,"generatedAt":null
    } "#;
    let r = MsfCatalogDocument::inspect_text(raw);
    let parsed = r.parsed.unwrap();
    assert_eq!(
        parsed,
        MsfCatalogDocument::from_json_slice(raw.as_bytes()).unwrap()
    );
    let MsfCatalogDocument::Snapshot(snapshot) = &parsed else {
        panic!()
    };
    assert_eq!(snapshot.tracks[0].name, "PRIVATE 一");
    assert_eq!(
        snapshot.tracks[1].depends,
        [snapshot.tracks[0].name.clone()]
    );
    assert_eq!(snapshot.tracks[0].framerate, Some(29.97));
    assert_eq!(*snapshot, serde_json::from_str::<MsfCatalog>(raw).unwrap());
    assert!(!format!("{parsed:?}{:?}", r.tree).contains("PRIVATE"));
    let mut last = 0;
    for (path, expected) in [
        ("tracks.item[0].name", r#""PRIVATE\u0020一""#),
        ("tracks.item[0].namespace.item[1]", "\"cam\""),
        ("tracks.item[0].initData", "\"PRIVATE_DATA\""),
        ("tracks.item[0].framerate", "29.97"),
        ("tracks.item[0].width", "1920"),
        ("tracks.item[0].sframe.keyId", "42"),
        ("tracks.item[1].width", "1920"),
        ("version", "1"),
    ] {
        let n = r
            .tree
            .find_by_path(path)
            .unwrap_or_else(|| panic!("{path}"));
        let range = n.span.byte_range();
        assert!(last <= range.start);
        last = range.end;
        assert_eq!(&raw[range], expected);
        assert_eq!(
            r.tree.node_at_bit(n.span.start),
            BitHit::Node(n.id),
            "{path}"
        );
    }
    let encoded = parsed.to_json_vec().unwrap();
    assert_eq!(
        MsfCatalogDocument::from_json_slice(&encoded).unwrap(),
        parsed
    );
}

#[test]
fn msf_late_discriminator_and_delta_array_members_share_the_same_grammar() {
    use wire_codec::TextInspect;
    let raw = r#"{"cloneTracks":[{"name":"child","parentName":"video","width":320}],"removeTracks":[{"name":"old"}],"addTracks":[{"name":"video","packaging":"loc","isLive":true}],"deltaUpdate":true}"#;
    let report = MsfCatalogDocument::inspect_text(raw);
    let parsed = report.parsed.unwrap();
    let MsfCatalogDocument::Delta(delta) = &parsed else {
        panic!()
    };
    assert_eq!(delta.clone_tracks[0].width, Some(320));
    assert_eq!(
        *delta,
        serde_json::from_str::<MsfCatalogDelta>(raw).unwrap()
    );
    for (path, expected) in [
        ("cloneTracks.item[0].parentName", "\"video\""),
        ("removeTracks.item[0].name", "\"old\""),
        ("addTracks.item[0].isLive", "true"),
        ("deltaUpdate", "true"),
    ] {
        let node = report
            .tree
            .find_by_path(path)
            .unwrap_or_else(|| panic!("{path}"));
        assert_eq!(&raw[node.span.byte_range()], expected);
    }
    assert_eq!(
        MsfCatalogDocument::from_json_slice(raw.as_bytes()).unwrap(),
        parsed
    );
    for end in 0..raw.len() {
        assert!(
            MsfCatalogDocument::from_json_slice(&raw.as_bytes()[..end]).is_err(),
            "{end}"
        );
        assert!(
            MsfCatalogDocument::inspect_text(&raw[..end])
                .parsed
                .is_err(),
            "{end}"
        );
    }
}

#[test]
fn msf_bad_members_preserve_prefix_and_fail_in_both_entry_points() {
    use wire_codec::{NodeStatus, TextInspect};
    for raw in [
        r#"{"version":1,"ver\u0073ion":1,"tracks":[]}"#,
        r#"{"version":1,"tracks":[{"name":"a","name":"b","packaging":"loc","isLive":true}]}"#,
        r#"{"version":1,"tracks":[],"deltaUpdate":"true"}"#,
        r#"{"version":1,"tracks":[]} {}"#,
        r#"{"version":1,"tracks":["#,
    ] {
        let r = MsfCatalogDocument::inspect_text(raw);
        assert!(r.parsed.is_err(), "{raw}");
        assert!(MsfCatalogDocument::from_json_slice(raw.as_bytes()).is_err());
        assert!(serde_json::from_str::<MsfCatalog>(raw).is_err());
        assert!(r.tree.find_by_path("version").is_some(), "{raw}");
    }
    for (raw, path, expected) in [
        (r#"{"version":2,"tracks":[]}"#, "version", "2"),
        (
            r#"{"version":1,"tracks":[{"name":"a","packaging":"loc","isLive":true,"width":"PRIVATE"}]}"#,
            "tracks.item[0].width",
            "\"PRIVATE\"",
        ),
        (
            r#"{"addTracks":[{"name":"a","packaging":"loc","isLive":true,"sframe":{"cipherSuite":9,"keyId":2}}],"deltaUpdate":true}"#,
            "addTracks.item[0].sframe.cipherSuite",
            "9",
        ),
    ] {
        let r = MsfCatalogDocument::inspect_text(raw);
        let err = r.parsed.unwrap_err();
        let ordinary = MsfCatalogDocument::from_json_slice(raw.as_bytes()).unwrap_err();
        assert_eq!(
            std::mem::discriminant(&ordinary),
            std::mem::discriminant(&err)
        );
        let n = r
            .tree
            .find_by_path(path)
            .unwrap_or_else(|| panic!("{path}"));
        assert_eq!(n.status, NodeStatus::Invalid);
        assert_eq!(&raw[n.span.byte_range()], expected);
        assert!(!format!("{err:?}{err}{:?}", r.tree).contains("PRIVATE"));
    }
    assert!(MsfCatalogDocument::from_json_slice(&[0xff]).is_err());
}
