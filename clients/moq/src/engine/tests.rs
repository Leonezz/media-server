use std::net::{IpAddr, Ipv4Addr};

use client_utils::tap::MemoryTap;
use codec_common::{
    FrameType,
    audio::{
        AudioCodecCommon, AudioConfig, AudioFormat, AudioFrameInfo, ChannelLayout, OpusConfig,
        SampleFormat, SampleRate,
    },
    video::{VideoCodecCommon, VideoConfig},
};
use codec_vp8::frame::Vp8FrameHeader;
use moq_adapter::egress::{MoqEgressEngine, MoqStandardTrackKind, PackagedMoqObject};
use moq_formats::{
    codec_id::WebCodecsCodec,
    msf::{MsfTrack, MsfTrackRole},
    primitives::{ALPN_H3, ALPN_MOQT, ObjectId, PublisherPriority},
};
use moq_proto::tls::{MoqCertVerification, build_quic_client_config};
use moq_server::{cert::build_quic_server_config, config::MoqServerConfig};

use super::*;

fn make_synthetic_vp8_keyframe() -> Bytes {
    // RFC 6386 3-byte uncompressed tag (keyframe=0, version=0, show_frame=1, part0_len=4)
    // + start code 0x9d 0x01 0x2a + width=64 (0x0040) + height=64 (0x0040) + dummy partition
    let raw = vec![
        0x90, 0x00, 0x00, 0x9d, 0x01, 0x2a, 0x40, 0x00, 0x40, 0x00, 0x00, 0x11, 0x22, 0x33,
    ];
    assert!(Vp8FrameHeader::inspect(&raw).unwrap().is_keyframe());
    Bytes::from(raw)
}

#[tokio::test]
async fn test_sans_io_moq_client_engine_in_memory_dual_underlay_and_wire_tap() {
    for alpn in [ALPN_MOQT, ALPN_H3] {
        let srv_cfg_raw = MoqServerConfig::default();
        let (quic_server_cfg, cert_resolver) =
            build_quic_server_config(&srv_cfg_raw).await.unwrap();
        let pinned_hashes = cert_resolver.hashes_handle().current_sha256_hashes();

        let quic_client_cfg = build_quic_client_config(
            &[alpn.to_vec()],
            MoqCertVerification::PinnedSha256Hex(pinned_hashes),
            Duration::from_secs(10),
            None,
        )
        .unwrap();

        let mut srv_ep = Endpoint::new(
            Arc::new(EndpointConfig::default()),
            Some(Arc::new(quic_server_cfg)),
            true,
        );
        let mut srv_conn_slot: Option<(ConnectionHandle, QuicMoqConnectionDriver)> = None;

        let cli_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 51000);
        let srv_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 4443);
        let ns = TrackNamespace::from_yams_stream("live", "sans_io");
        let now = Instant::now();

        let tap = MemoryTap::new();
        let params = MoqClientEngineParams {
            local_addr: cli_addr,
            remote_addr: srv_addr,
            server_name: "localhost".to_owned(),
            authority: "localhost:4443".to_owned(),
            transport_path: "/moq".to_owned(),
            namespace: ns.clone(),
            mode: MoqSessionMode::PullSubscribe {
                want_video: true,
                want_audio: true,
                filter: LocationFilter::NextObject,
                fill: Some(LocationFilter::RelativeStart { groups: 1 }),
                group_order: None,
            },
            auth: Some(AuthToken::UseValue {
                token_type: 7,
                token_value: Bytes::from_static(b"PRIVATE_MOQ_WIRE"),
            }),
            moqt_cfg: MoqtEngineConfig::default(),
        };
        let debug = format!("{params:?} {params:#?}");
        for secret in ["sans_io", "PRIVATE_MOQ_WIRE", "/moq"] {
            assert!(!debug.contains(secret));
        }
        assert!(debug.contains("subscribe"));
        let mut cli = MoqClientEngine::connect(now, quic_client_cfg, params, tap.clone()).unwrap();

        let mut srv_egress = MoqEgressEngine::new(2);
        let _ = srv_egress
            .push_frame(
                now,
                &MediaFrame::VideoConfig {
                    timestamp_nano: 0,
                    config: Box::new(VideoConfig::Vp8(Default::default())),
                    layer_id: None,
                },
            )
            .unwrap();
        let _ = srv_egress
            .push_frame(
                now,
                &MediaFrame::AudioConfig {
                    timestamp_nano: 0,
                    audio_format: AudioFormat {
                        sample_rate: SampleRate::Hz48000,
                        sample_format: SampleFormat::S16,
                        channels: ChannelLayout::Stereo,
                    },
                    config: Box::new(AudioConfig::Opus(OpusConfig::default())),
                },
            )
            .unwrap();
        let _ = srv_egress
            .push_frame(
                now,
                &MediaFrame::Video {
                    frame_info: codec_common::video::VideoFrameInfo::new(
                        codec_common::video::VideoCodecCommon::VP8,
                        FrameType::KeyFrame,
                        codec_common::MediaFrameTimestamp::with_timestamp_nano(0),
                    ),
                    payload: codec_common::video::VideoFrameUnit::Vp8 {
                        frame: make_synthetic_vp8_keyframe(),
                    },
                },
            )
            .unwrap();
        let _ = srv_egress
            .push_frame(
                now,
                &MediaFrame::Audio {
                    frame_info: AudioFrameInfo::new(
                        AudioCodecCommon::OPUS,
                        FrameType::CodedFrames,
                        SampleRate::Hz48000,
                        SampleFormat::S16,
                        ChannelLayout::Stereo,
                        20_000_000,
                    ),
                    payload: Bytes::from_static(b"\x84\xff\xfe"),
                },
            )
            .unwrap();

        let mut tx_buf = Vec::with_capacity(65536);
        let mut srv_resp_buf = Vec::with_capacity(4096);
        let mut received_frames = Vec::new();
        let mut video_tracks = Vec::new();
        let mut audio_subscription = None;

        for _ in 0..40 {
            let mut progressed = false;

            while let Some((_, size)) = cli.poll_transmit(now, &mut tx_buf) {
                progressed = true;
                let pkt = BytesMut::from(&tx_buf[..size]);
                srv_resp_buf.clear();
                match srv_ep.handle(
                    now,
                    cli_addr,
                    Some(srv_addr.ip()),
                    None,
                    pkt,
                    &mut srv_resp_buf,
                ) {
                    Some(DatagramEvent::NewConnection(incoming)) => {
                        let (ch, conn) = srv_ep
                            .accept(incoming, now, &mut srv_resp_buf, None)
                            .unwrap();
                        srv_conn_slot = Some((
                            ch,
                            QuicMoqConnectionDriver::new(
                                now,
                                conn,
                                "/moq",
                                MoqtEngineConfig::default(),
                            ),
                        ));
                    }
                    Some(DatagramEvent::ConnectionEvent(_, cev)) => {
                        if let Some((_, drv)) = &mut srv_conn_slot {
                            drv.handle_connection_event(now, cev);
                        }
                    }
                    _ => {}
                }
            }

            if let Some((srv_ch, srv_drv)) = &mut srv_conn_slot {
                let poll = srv_drv.drive(now);
                for ep_ev in poll.endpoint_events {
                    if let Some(rev) = srv_ep.handle_event(*srv_ch, ep_ev) {
                        srv_drv.handle_connection_event(now, rev);
                    }
                }
                for ev in poll.moqt_events {
                    if let MoqtSessionEvent::SubscribeRequested { request, .. } = ev
                        && let Some(kind) = request
                            .track
                            .name_str()
                            .and_then(MoqStandardTrackKind::from_track_name)
                        && let Some(moqt) = srv_drv.moqt_mut()
                    {
                        assert_eq!(request.filter(), LocationFilter::NextObject);
                        assert_eq!(
                            request.fill_parameters(),
                            Some(
                                [MessageParameter::LocationFilter(
                                    LocationFilter::RelativeStart { groups: 1 }
                                )]
                                .as_slice()
                            )
                        );
                        let largest = srv_egress.largest_location(kind);
                        let alias = moqt
                            .accept_subscribe(
                                request.request_id,
                                &request.track,
                                largest,
                                kind.track_properties(true),
                            )
                            .unwrap();
                        if kind == MoqStandardTrackKind::Audio {
                            audio_subscription =
                                Some((request.request_id, request.track.clone(), alias));
                        }
                        assert!(moqt.fulfill_fill(
                            request.request_id,
                            GroupOrder::Ascending,
                            &moq_adapter::egress::FetchWindow::from_objects(
                                srv_egress.latest_cached_group(kind)
                            )
                        ));
                    }
                }
                let _ = srv_drv.drive(now);

                while let Some(tx) = srv_drv.poll_transmit(now, 1, &mut tx_buf) {
                    progressed = true;
                    cli.handle_datagram(now, srv_addr, BytesMut::from(&tx_buf[..tx.size]));
                }
            }

            for ev in cli.poll_events() {
                match ev {
                    MoqClientEngineEvent::Frame(f) => received_frames.push(f),
                    MoqClientEngineEvent::VideoTrack { active } => video_tracks.push(active),
                    _ => {}
                }
            }

            if !progressed {
                break;
            }
        }

        assert_eq!(video_tracks, [true]);
        assert!(
            received_frames
                .iter()
                .any(|f| matches!(f.frame, MediaFrame::Video { .. })),
            "missing VP8 video frame over ALPN {:?}",
            std::str::from_utf8(alpn)
        );
        assert!(
            received_frames
                .iter()
                .any(|f| matches!(f.frame, MediaFrame::Audio { .. })),
            "missing Opus audio frame over ALPN {:?}",
            std::str::from_utf8(alpn)
        );

        // An old datagram cannot change the active Opus clock. Exercise
        // the same event boundary after both actual transport handshakes.
        let (request_id, track, track_alias) = audio_subscription.unwrap();
        assert_eq!(cli.first_late_object(), None);
        for (group, object, pts) in [
            (9, 0, Some(90_000)),
            (7, 13, Some(70_000)),
            (9, 1, None),
            (6, 4, Some(60_000)),
        ] {
            cli.process_moqt_event(
                now,
                MoqtSessionEvent::InboundObject {
                    request_id,
                    track: track.clone(),
                    track_alias,
                    group_id: GroupId(group),
                    subgroup_id: SubgroupId(0),
                    object_id: ObjectId(object),
                    status: ObjectStatus::Normal,
                    properties: pts.map(LocProperty::Timestamp).into_iter().collect(),
                    raw_properties: Bytes::new(),
                    payload: Bytes::from_static(&[0xf8, 0xff, 0xfe]),
                    from_datagram: true,
                },
            );
        }
        let events = cli.poll_events();
        let times: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                MoqClientEngineEvent::Frame(item)
                    if matches!(item.frame, MediaFrame::Audio { .. }) =>
                {
                    Some(item.frame.get_presentation_timestamp_ms())
                }
                _ => None,
            })
            .collect();
        assert_eq!(times, [90, 110], "{events:?}");
        assert_eq!(cli.late_objects(), 2);
        assert_eq!(
            cli.first_late_object(),
            Some(MoqLateObject {
                track: Some(MoqStandardTrackKind::Audio),
                alias: track_alias,
                location: Location {
                    group: GroupId(7),
                    object: ObjectId(13),
                },
                subgroup: None,
                newer_group: GroupId(9),
            })
        );
        let error = events
            .iter()
            .find_map(|event| match event {
                MoqClientEngineEvent::ObjectRejected {
                    error,
                    needs_video_keyframe: false,
                } if matches!(
                    error.as_ref(),
                    ObjectFailure::LateGroup {
                        group: GroupId(7),
                        subgroup: None,
                        newer: GroupId(9),
                        ..
                    }
                ) =>
                {
                    Some(error)
                }
                _ => None,
            })
            .expect("late group on a datagram");
        let reason = yams_diagnostics::Diagnostic::diagnostic(error.as_ref()).unwrap();
        assert!(!reason.fields().iter().any(|field| field.key == "subgroup"));
        assert!(reason.fields().contains(&yams_diagnostics::Field {
            key: "datagram",
            value: true.into(),
        }));
        assert!(
            cli.request_fill(
                now,
                &FullTrackName::new(TrackNamespace::from_yams_stream("live", "another"), "video"),
                LocationFilter::None,
                None
            )
            .is_none()
        );
        let tap_events = tap.snapshot();
        // Explicit raw capture retains the actual credential on media
        // requests, never on the connection's SETUP.
        let mut saw_subscribe = false;
        for (_, event) in &tap_events {
            if let TapEvent::Signaling(TapSignalingEvent::MoqtControl {
                direction: TapDir::Tx,
                msg_kind,
                raw_bytes,
                ..
            }) = event
            {
                let has_token = raw_bytes
                    .windows(b"PRIVATE_MOQ_WIRE".len())
                    .any(|w| w == b"PRIVATE_MOQ_WIRE");
                match *msg_kind {
                    "SETUP" => assert!(!has_token),
                    "SUBSCRIBE" => {
                        assert!(has_token);
                        saw_subscribe = true;
                    }
                    _ => {}
                }
            }
        }
        assert!(saw_subscribe);
        assert!(tap_events.iter().any(|(_, e)| matches!(
            e,
            TapEvent::Handshake(TapHandshakeEvent::QuicEstablished { .. })
        )));
        assert!(tap_events.iter().any(|(_, e)| matches!(
            e,
            TapEvent::Signaling(TapSignalingEvent::MoqtControl {
                msg_kind: "SETUP",
                ..
            })
        )));
        assert!(tap_events.iter().any(|(_, e)| matches!(
            e,
            TapEvent::Signaling(TapSignalingEvent::MsfCatalog {
                direction: TapDir::Rx,
                ..
            })
        )));
        assert!(tap_events.iter().any(|(_, e)| matches!(
            e,
            TapEvent::TransportUnit {
                kind: TapTransportKind::MoqObject { .. },
                ..
            }
        )));
        assert!(
            tap_events
                .iter()
                .any(|(_, e)| matches!(e, TapEvent::Qos(TapQosEvent::FrameLineage { .. })))
        );
    }
}

#[tokio::test]
async fn test_multirate_catalog_emits_selected_video_config_and_reemits_on_switch() {
    use codec_h264::{
        avc_decoder_configuration_record::AvcDecoderConfigurationRecord,
        nalu::NalUnit,
        pps::Pps,
        sps::{Sps, chroma_format_idc::ChromaFormatIdc},
    };
    use moq_formats::msf::{MsfCatalog, MsfCatalogDocument, MsfPackaging};
    use wire_codec::{WireDecode as _, WireEncode as _};

    // Baseline 320x192 H.264 SPS & PPS
    let sps = NalUnit::decode_exact(Bytes::from_static(&[
        0x67, 0x42, 0xC0, 0x1E, 0xD9, 0x01, 0x41, 0xFB, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10,
        0x00, 0x00, 0x03, 0x03, 0xC0, 0xF1, 0x42, 0x99, 0x60,
    ]))
    .unwrap();
    let pps = NalUnit::decode_exact(Bytes::from_static(&[0x68, 0xCB, 0x83, 0xCB, 0x20])).unwrap();
    let parsed_sps = Sps::try_from(&sps).unwrap();
    let parsed_pps = Pps::try_from((ChromaFormatIdc::Chroma420, &pps)).unwrap();
    let avcc = AvcDecoderConfigurationRecord::try_from((&parsed_sps, &parsed_pps)).unwrap();
    let avcc_bytes = avcc.encode_to_bytes().unwrap();

    let mut catalog = MsfCatalog {
        tracks: vec![
            MsfTrack {
                role: Some(MsfTrackRole::Video),
                codec: Some(WebCodecsCodec::Avc1 {
                    profile_idc: 0x42,
                    constraint_flags: 0xC0,
                    level_idc: 0x1E,
                }),
                width: Some(320),
                height: Some(192),
                framerate: Some(30.0),
                bitrate: Some(400_000),
                timescale: Some(1_000_000),
                render_group: Some(1.into()),
                ..MsfTrack::new("video_low", MsfPackaging::Loc, true)
            },
            MsfTrack {
                role: Some(MsfTrackRole::Video),
                codec: Some("vp09.00.31.08".parse().unwrap()),
                width: Some(1280),
                height: Some(720),
                framerate: Some(60.0),
                bitrate: Some(2_500_000),
                timescale: Some(1_000_000),
                render_group: Some(1.into()),
                ..MsfTrack::new("video_high", MsfPackaging::Loc, true)
            },
        ],
        ..MsfCatalog::default()
    };
    catalog.set_inline_init_data(0, &avcc_bytes).unwrap();
    let cat_json = Bytes::from(MsfCatalogDocument::Snapshot(catalog).to_json_vec().unwrap());

    let srv_cfg_raw = MoqServerConfig::default();
    let (quic_server_cfg, cert_resolver) = build_quic_server_config(&srv_cfg_raw).await.unwrap();
    let pinned_hashes = cert_resolver.hashes_handle().current_sha256_hashes();
    let quic_client_cfg = build_quic_client_config(
        &[ALPN_MOQT.to_vec()],
        MoqCertVerification::PinnedSha256Hex(pinned_hashes),
        Duration::from_secs(10),
        None,
    )
    .unwrap();

    let mut srv_ep = Endpoint::new(
        Arc::new(EndpointConfig::default()),
        Some(Arc::new(quic_server_cfg)),
        true,
    );
    let mut srv_conn_slot: Option<(ConnectionHandle, QuicMoqConnectionDriver)> = None;

    let cli_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 51010);
    let srv_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 4443);
    let ns = TrackNamespace::from_yams_stream("live", "multirate");
    let now = Instant::now();

    let mut cli = MoqClientEngine::connect(
        now,
        quic_client_cfg,
        MoqClientEngineParams {
            local_addr: cli_addr,
            remote_addr: srv_addr,
            server_name: "localhost".to_owned(),
            authority: "localhost:4443".to_owned(),
            transport_path: "/moq".to_owned(),
            namespace: ns,
            mode: MoqSessionMode::PullSubscribe {
                want_video: true,
                want_audio: false,
                filter: LocationFilter::NextObject,
                fill: Some(LocationFilter::RelativeStart { groups: 1 }),
                group_order: None,
            },
            auth: None,
            moqt_cfg: MoqtEngineConfig::default(),
        },
        NoopTap,
    )
    .unwrap();

    // AVCC length-prefixed IDR NALU WITHOUT inline LocProperty::VideoConfig
    let idr_nal = [0x65u8, 0x88, 0x84, 0x00, 0x10];
    let mut avcc_idr = Vec::with_capacity(4 + idr_nal.len());
    avcc_idr.extend_from_slice(&(idr_nal.len() as u32).to_be_bytes());
    avcc_idr.extend_from_slice(&idr_nal);

    let cat_obj = PackagedMoqObject {
        track: MoqStandardTrackKind::Catalog,
        group_id: GroupId(0),
        object_id: ObjectId(0),
        publisher_priority: PublisherPriority(0),
        properties: Vec::new(),
        payload: cat_json,
        is_keyframe: true,
    };
    let low_idr_obj = PackagedMoqObject {
        track: MoqStandardTrackKind::Video,
        group_id: GroupId(0),
        object_id: ObjectId(0),
        publisher_priority: PublisherPriority(96),
        properties: vec![
            LocProperty::Timestamp(0),
            LocProperty::VideoFrameMarking(moq_formats::loc::VideoFrameMarking::keyframe()),
        ],
        payload: Bytes::from(avcc_idr),
        is_keyframe: true,
    };

    let mut tx_buf = Vec::with_capacity(65536);
    let mut srv_resp_buf = Vec::with_capacity(4096);
    let mut initial_frames = Vec::new();
    let mut pump = |cli: &mut MoqClientEngine<NoopTap>,
                    srv_conn_slot: &mut Option<(ConnectionHandle, QuicMoqConnectionDriver)>,
                    out_frames: &mut Vec<MediaFrame>| {
        for _ in 0..25 {
            let mut progressed = false;
            while let Some((_, size)) = cli.poll_transmit(now, &mut tx_buf) {
                progressed = true;
                let pkt = BytesMut::from(&tx_buf[..size]);
                srv_resp_buf.clear();
                match srv_ep.handle(
                    now,
                    cli_addr,
                    Some(srv_addr.ip()),
                    None,
                    pkt,
                    &mut srv_resp_buf,
                ) {
                    Some(DatagramEvent::NewConnection(incoming)) => {
                        let (ch, conn) = srv_ep
                            .accept(incoming, now, &mut srv_resp_buf, None)
                            .unwrap();
                        *srv_conn_slot = Some((
                            ch,
                            QuicMoqConnectionDriver::new(
                                now,
                                conn,
                                "/moq",
                                MoqtEngineConfig::default(),
                            ),
                        ));
                    }
                    Some(DatagramEvent::ConnectionEvent(_, cev)) => {
                        if let Some((_, drv)) = srv_conn_slot {
                            drv.handle_connection_event(now, cev);
                        }
                    }
                    _ => {}
                }
            }
            if let Some((srv_ch, srv_drv)) = srv_conn_slot {
                let poll = srv_drv.drive(now);
                for ep_ev in poll.endpoint_events {
                    if let Some(rev) = srv_ep.handle_event(*srv_ch, ep_ev) {
                        srv_drv.handle_connection_event(now, rev);
                    }
                }
                for ev in poll.moqt_events {
                    if let MoqtSessionEvent::SubscribeRequested { request, .. } = ev
                        && let Some(moqt) = srv_drv.moqt_mut()
                    {
                        let alias = moqt
                            .accept_subscribe(request.request_id, &request.track, None, Vec::new())
                            .unwrap();
                        if request.track.name == FullTrackName::CATALOG_TRACK_NAME {
                            moqt.send_subgroup_object(alias, &cat_obj, GroupOrder::Ascending)
                                .unwrap();
                        } else if request.track.name == "video_low" {
                            moqt.send_subgroup_object(alias, &low_idr_obj, GroupOrder::Ascending)
                                .unwrap();
                        }
                    }
                }
                let _ = srv_drv.drive(now);
                while let Some(tx) = srv_drv.poll_transmit(now, 1, &mut tx_buf) {
                    progressed = true;
                    cli.handle_datagram(now, srv_addr, BytesMut::from(&tx_buf[..tx.size]));
                }
            }
            for ev in cli.poll_events() {
                if let MoqClientEngineEvent::Frame(sf) = ev {
                    out_frames.push(sf.frame);
                }
            }
            if !progressed {
                break;
            }
        }
    };

    pump(&mut cli, &mut srv_conn_slot, &mut initial_frames);

    // Must emit ONLY `video_low`'s H264 config (NEVER `video_high`'s VP9 config!)
    let vcfgs: Vec<&VideoConfig> = initial_frames
        .iter()
        .filter_map(|f| match f {
            MediaFrame::VideoConfig { config, .. } => Some(config.as_ref()),
            _ => None,
        })
        .collect();
    assert_eq!(
        vcfgs.len(),
        1,
        "expected exactly 1 VideoConfig for selected rendition"
    );
    assert!(matches!(vcfgs[0], VideoConfig::H264(_)));
    assert!(!initial_frames.iter().any(|f| matches!(
        f,
        MediaFrame::VideoConfig { config, .. } if matches!(config.as_ref(), VideoConfig::Vp9(_))
    )));
    assert!(initial_frames.iter().any(|f| matches!(
        f,
        MediaFrame::Video { frame_info, .. } if frame_info.codec_id == VideoCodecCommon::AVC
    )));

    // Switching to `video_high` must cancel `video_low`, subscribe `video_high`, and immediately emit VP9 config!
    let mut switch_frames = Vec::new();
    cli.select_video_track(now, "video_high");
    let mut withdrawn = false;
    for ev in cli.poll_events() {
        match ev {
            MoqClientEngineEvent::VideoTrack { active: false } => withdrawn = true,
            MoqClientEngineEvent::Frame(sf) => {
                assert!(
                    withdrawn,
                    "retire the previous video before delivering new config"
                );
                switch_frames.push(sf.frame);
            }
            _ => {}
        }
    }
    assert!(switch_frames.iter().any(|f| matches!(
        f,
        MediaFrame::VideoConfig { config, .. }
            if matches!(config.as_ref(), VideoConfig::Vp9(c) if c.width == Some(1280) && c.height == Some(720))
    )));
}

#[test]
fn history_preflight_checks_the_combined_name_budget_and_absolute_filter() {
    let ns = TrackNamespace::from_yams_stream("live", "video");
    let validate = |track_name: &str, range| {
        MoqSessionMode::PullFetch {
            track_name: track_name.to_owned(),
            range,
            group_order: GroupOrder::Ascending,
        }
        .validate(&ns, None)
    };
    let oversized = "v".repeat(TrackNamespace::MAX_NAME_BYTES as usize);
    assert!(matches!(
        validate(&oversized, MoqFetchRange::LatestGroup),
        Err(MoqClientError::Format(
            MoqFormatError::FieldLengthExceeded { .. }
        ))
    ));
    assert!(validate("", MoqFetchRange::Absolute(LocationFilter::None)).is_err());
    for filter in [
        LocationFilter::NextObject,
        LocationFilter::RelativeStart { groups: 1 },
        LocationFilter::AbsoluteRange {
            start: Location {
                group: GroupId(0),
                object: ObjectId(1),
            },
            end: Location::ZERO,
        },
    ] {
        assert!(matches!(
            validate("video", MoqFetchRange::Absolute(filter)),
            Err(MoqClientError::Format(MoqFormatError::InvalidFilter))
        ));
    }
    assert!(
        validate(
            "video",
            MoqFetchRange::Absolute(LocationFilter::AbsoluteRange {
                start: Location::ZERO,
                end: Location::ZERO
            })
        )
        .is_ok()
    );
}

#[test]
fn connect_keeps_the_quinn_error_without_exporting_the_authority_or_stream() {
    assert!(matches!(
        build_quic_client_config(
            &[ALPN_MOQT.to_vec()],
            MoqCertVerification::PinnedSha256Hex(Vec::new()),
            Duration::from_secs(30),
            None,
        ),
        Err(moq_proto::errors::MoqProtoError::EmptyPins)
    ));
    let config = build_quic_client_config(
        &[ALPN_MOQT.to_vec()],
        MoqCertVerification::SkipVerification,
        Duration::from_secs(30),
        None,
    )
    .unwrap();
    let error = MoqClientEngine::connect(
        Instant::now(),
        config,
        MoqClientEngineParams {
            local_addr: (Ipv4Addr::LOCALHOST, 5000).into(),
            remote_addr: (Ipv4Addr::LOCALHOST, 0).into(),
            server_name: "PRIVATE.example".into(),
            authority: "PRIVATE.example".into(),
            transport_path: "/moq".into(),
            namespace: TrackNamespace::from_yams_stream("live", "PRIVATE"),
            mode: MoqSessionMode::Push {
                publish_mode: MoqPublishMode::PublishTracks,
                started_at: SystemTime::UNIX_EPOCH,
            },
            auth: None,
            moqt_cfg: MoqtEngineConfig::default(),
        },
        MemoryTap::new(),
    )
    .err()
    .unwrap();
    let report = yams_diagnostics::DiagnosticReport::capture(&error);
    assert_eq!(report.code(), "moq.connect");
    assert!(yams_diagnostics::find_source::<moq_quinn_proto::ConnectError>(&error).is_some());
    assert!(!format!("{error:?} {error} {report}").contains("PRIVATE"));
}

#[test]
fn invalid_quic_idle_timeout_is_not_silently_ignored() {
    assert!(matches!(
        build_quic_client_config(
            &[ALPN_MOQT.to_vec()],
            MoqCertVerification::SkipVerification,
            Duration::MAX,
            None
        ),
        Err(moq_proto::errors::MoqProtoError::TimeoutOverflow("idle"))
    ));
}

#[test]
fn invalid_quic_keep_alive_is_rejected_before_connect() {
    assert!(matches!(
        build_quic_client_config(
            &[ALPN_MOQT.to_vec()],
            MoqCertVerification::SkipVerification,
            Duration::from_secs(30),
            Some(Duration::MAX)
        ),
        Err(moq_proto::errors::MoqProtoError::TimeoutOverflow(
            "keep-alive"
        ))
    ));
}

mod publish_transport;
mod pull_transport;
mod transport;

#[tokio::test]
async fn oversized_request_token_keeps_the_encoding_error() {
    use moq_formats::errors::MoqFormatError;
    use yams_diagnostics::{DiagnosticReport, find_source};

    let config = MediaFrame::VideoConfig {
        timestamp_nano: 0,
        config: Box::new(VideoConfig::Vp8(Default::default())),
        layer_id: None,
    };
    for (kind, mode) in [
        (
            "SUBSCRIBE",
            MoqSessionMode::PullSubscribe {
                want_video: true,
                want_audio: false,
                filter: LocationFilter::NextObject,
                fill: Some(LocationFilter::RelativeStart { groups: 1 }),
                group_order: None,
            },
        ),
        (
            "FETCH",
            MoqSessionMode::PullFetch {
                track_name: FullTrackName::CATALOG_TRACK_NAME.into(),
                range: MoqFetchRange::Absolute(LocationFilter::None),
                group_order: GroupOrder::Ascending,
            },
        ),
        (
            "PUBLISH_NAMESPACE",
            MoqSessionMode::Push {
                publish_mode: MoqPublishMode::PublishNamespace,
                started_at: SystemTime::UNIX_EPOCH,
            },
        ),
        (
            "PUBLISH",
            MoqSessionMode::Push {
                publish_mode: MoqPublishMode::PublishTracks,
                started_at: SystemTime::UNIX_EPOCH,
            },
        ),
    ] {
        let auth = AuthToken::UseValue {
            token_type: 0,
            token_value: Bytes::from("PRIVATE_CREDENTIAL".repeat(4096)),
        };
        let mut link = transport::QuicLink::connect(mode, false, Some(auth)).await;
        link.complete_setup();
        let error = if kind == "PUBLISH" {
            link.client.push_frame(link.now, &config).unwrap_err()
        } else {
            let events = link.client.poll_events();
            match events.as_slice() {
                [
                    MoqClientEngineEvent::SetupCompleted { .. },
                    MoqClientEngineEvent::ProtocolError(cause),
                ] => MoqClientError::Proto(cause.clone()),
                [
                    MoqClientEngineEvent::SetupCompleted { .. },
                    MoqClientEngineEvent::PublishFailed(cause),
                ] => MoqClientError::PublishFailed(cause.clone()),
                _ => panic!("expected one terminal request failure for {kind}"),
            }
        };
        match &error {
            MoqClientError::PublishFailed(PublishFailure::Request(first)) => {
                assert!(!link.client.can_accept_push_frame());
                assert!(matches!(
                    link.client.push_frame(link.now, &config),
                    Err(MoqClientError::PublishFailed(PublishFailure::Request(again)))
                        if Arc::ptr_eq(first, &again)
                ));
            }
            MoqClientError::Proto(cause) => {
                assert!(matches!(cause.as_ref(), MoqProtoError::EncodeRequest(_)));
                link.client.drive(link.now);
                assert!(link.client.poll_events().is_empty());
            }
            _ => panic!("wrong error class for {kind}"),
        }
        assert!(
            matches!(find_source::<MoqFormatError>(&error),
                Some(MoqFormatError::MessageTooLarge(bytes)) if *bytes > usize::from(u16::MAX)
            ),
            "{kind} lost its original encoding failure"
        );
        let report = DiagnosticReport::capture(&error);
        assert_eq!(report.code(), "moq.message_too_large");
        assert_eq!(report.frames()[0].operation(), "moq.encode_request");
        assert!(report.to_string().contains(&format!("method={kind}")));
        assert!(!format!("{error:?} {error} {report}").contains("PRIVATE_CREDENTIAL"));
        assert_eq!(link.client.driver.moqt().unwrap().requests_tx(), 0);
        assert!(
            link.peer
                .streams()
                .accept(moq_quinn_proto::Dir::Bi)
                .is_none()
        );
        assert!(!link.client.is_push_drain_complete());
        assert!(!link.client.can_accept_clean_upstream_eof());
    }
}

async fn publisher_and_server<T: WireTap>(
    publish_mode: MoqPublishMode,
    keep_alive: Option<Duration>,
    tap: T,
) -> (
    Instant,
    SocketAddr,
    SocketAddr,
    MoqClientEngine<T>,
    Endpoint,
) {
    let srv_cfg_raw = MoqServerConfig::default();
    let (quic_server_cfg, cert_resolver) = build_quic_server_config(&srv_cfg_raw).await.unwrap();
    let pinned_hashes = cert_resolver.hashes_handle().current_sha256_hashes();
    let quic_client_cfg = build_quic_client_config(
        &[ALPN_MOQT.to_vec()],
        MoqCertVerification::PinnedSha256Hex(pinned_hashes),
        Duration::from_secs(30),
        keep_alive,
    )
    .unwrap();
    let srv_ep = Endpoint::new(
        Arc::new(EndpointConfig::default()),
        Some(Arc::new(quic_server_cfg)),
        true,
    );
    let cli_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 51020);
    let srv_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 4443);
    let t0 = Instant::now();
    let cli = MoqClientEngine::connect(
        t0,
        quic_client_cfg,
        MoqClientEngineParams {
            local_addr: cli_addr,
            remote_addr: srv_addr,
            server_name: "localhost".to_owned(),
            authority: "localhost:4443".to_owned(),
            transport_path: "/moq".to_owned(),
            namespace: TrackNamespace::from_yams_stream("live", "drain_test"),
            mode: MoqSessionMode::Push {
                publish_mode,
                started_at: SystemTime::UNIX_EPOCH,
            },
            auth: None,
            moqt_cfg: MoqtEngineConfig::default(),
        },
        tap,
    )
    .unwrap();
    (t0, cli_addr, srv_addr, cli, srv_ep)
}

mod announce;
mod publish_drain;
