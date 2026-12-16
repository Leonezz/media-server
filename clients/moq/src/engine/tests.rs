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
    primitives::{ALPN_H3, ALPN_MOQT},
    transport::messages::FetchMode,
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
            None,
        );
        let mut srv_conn_slot: Option<(ConnectionHandle, QuicMoqConnectionDriver)> = None;

        let cli_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 51000);
        let srv_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 4443);
        let ns = TrackNamespace::from_yams_stream("live", "sans_io");
        let now = Instant::now();

        let tap = MemoryTap::new();
        let mut cli = MoqClientEngine::connect(
            now,
            quic_client_cfg,
            MoqClientEngineParams {
                local_addr: cli_addr,
                remote_addr: srv_addr,
                server_name: "localhost".to_owned(),
                authority: "localhost:4443".to_owned(),
                transport_path: "/moq".to_owned(),
                namespace: ns.clone(),
                mode: MoqSessionMode::PullSubscribe {
                    want_video: true,
                    want_audio: true,
                    filter: SubscriptionFilter::LatestObject,
                    group_order: GroupOrder::Ascending,
                },
                auth: Some(AuthToken::UseValue {
                    token_type: 7,
                    token_value: Bytes::from_static(b"PRIVATE_MOQ_WIRE"),
                }),
                moqt_cfg: MoqtEngineConfig::default(),
            },
            tap.clone(),
        )
        .unwrap();

        let mut srv_egress = MoqEgressEngine::new(2);
        let _ = srv_egress
            .push_frame(&MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(VideoConfig::Vp8(Default::default())),
                layer_id: None,
            })
            .unwrap();
        let _ = srv_egress
            .push_frame(&MediaFrame::AudioConfig {
                timestamp_nano: 0,
                audio_format: AudioFormat {
                    sample_rate: SampleRate::Hz48000,
                    sample_format: SampleFormat::S16,
                    channels: ChannelLayout::Stereo,
                },
                config: Box::new(AudioConfig::Opus(OpusConfig::default())),
            })
            .unwrap();
        let _ = srv_egress
            .push_frame(&MediaFrame::Video {
                frame_info: codec_common::video::VideoFrameInfo::new(
                    codec_common::video::VideoCodecCommon::VP8,
                    FrameType::KeyFrame,
                    codec_common::MediaFrameTimestamp::with_timestamp_nano(0),
                ),
                payload: codec_common::video::VideoFrameUnit::Vp8 {
                    frame: make_synthetic_vp8_keyframe(),
                },
            })
            .unwrap();
        let _ = srv_egress
            .push_frame(&MediaFrame::Audio {
                frame_info: AudioFrameInfo::new(
                    AudioCodecCommon::OPUS,
                    FrameType::CodedFrames,
                    SampleRate::Hz48000,
                    SampleFormat::S16,
                    ChannelLayout::Stereo,
                    20_000_000,
                ),
                payload: Bytes::from_static(b"\x84\xff\xfe"),
            })
            .unwrap();

        let mut tx_buf = Vec::with_capacity(65536);
        let mut srv_resp_buf = Vec::with_capacity(4096);
        let mut received_frames = Vec::new();
        let mut video_tracks = Vec::new();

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
                            QuicMoqConnectionDriver::new(conn, "/moq", MoqtEngineConfig::default()),
                        ));
                    }
                    Some(DatagramEvent::ConnectionEvent(_, cev)) => {
                        if let Some((_, drv)) = &mut srv_conn_slot {
                            drv.handle_connection_event(cev);
                        }
                    }
                    _ => {}
                }
            }

            if let Some((srv_ch, srv_drv)) = &mut srv_conn_slot {
                let poll = srv_drv.drive(now);
                for ep_ev in poll.endpoint_events {
                    if let Some(rev) = srv_ep.handle_event(*srv_ch, ep_ev) {
                        srv_drv.handle_connection_event(rev);
                    }
                }
                for ev in poll.moqt_events {
                    if let MoqtSessionEvent::SubscribeRequested { request, .. } = ev
                        && let Some(kind) =
                            MoqStandardTrackKind::from_track_name(&request.track.name)
                        && let Some(moqt) = srv_drv.moqt_mut()
                    {
                        let alias = moqt.accept_subscribe(
                            request.request_id,
                            &request.track,
                            kind.default_publisher_priority(),
                        );
                        for obj in srv_egress.latest_cached_group(kind) {
                            moqt.send_subgroup_object(alias, &obj, GroupOrder::Ascending);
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

        assert!(
            cli.send_fetch(
                now,
                FetchMode::Standalone {
                    track: FullTrackName::new(
                        TrackNamespace::from_yams_stream("live", "another"),
                        "video"
                    ),
                    start: Location::ZERO,
                    end: Location::ZERO,
                },
                GroupOrder::Ascending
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
        assert!(
            tap_events.iter().any(|(_, e)| matches!(
                e,
                TapEvent::Signaling(TapSignalingEvent::MsfCatalog { .. })
            ))
        );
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
    use moq_formats::msf::{MSF_CATALOG_VERSION, MsfCatalog, MsfCatalogDocument, MsfPackaging};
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

    let catalog = MsfCatalog {
        version: MSF_CATALOG_VERSION,
        generated_at: None,
        is_complete: Some(true),
        tracks: vec![
            MsfTrack {
                namespace: None,
                name: "video_low".to_owned(),
                packaging: MsfPackaging::Loc,
                role: Some(MsfTrackRole::Video),
                is_live: true,
                stream_mapping: None,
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
                samplerate: None,
                channel_config: None,
                init_data: None,
                render_group: Some(1),
                alt_group: None,
                depends: Vec::new(),
            }
            .with_init_data_bytes(&avcc_bytes),
            MsfTrack {
                namespace: None,
                name: "video_high".to_owned(),
                packaging: MsfPackaging::Loc,
                role: Some(MsfTrackRole::Video),
                is_live: true,
                stream_mapping: None,
                codec: Some("vp09.00.31.08".parse().unwrap()),
                width: Some(1280),
                height: Some(720),
                framerate: Some(60.0),
                bitrate: Some(2_500_000),
                timescale: Some(1_000_000),
                samplerate: None,
                channel_config: None,
                init_data: None,
                render_group: Some(1),
                alt_group: None,
                depends: Vec::new(),
            },
        ],
    };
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
        None,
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
                filter: SubscriptionFilter::LatestObject,
                group_order: GroupOrder::Ascending,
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
                            QuicMoqConnectionDriver::new(conn, "/moq", MoqtEngineConfig::default()),
                        ));
                    }
                    Some(DatagramEvent::ConnectionEvent(_, cev)) => {
                        if let Some((_, drv)) = srv_conn_slot {
                            drv.handle_connection_event(cev);
                        }
                    }
                    _ => {}
                }
            }
            if let Some((srv_ch, srv_drv)) = srv_conn_slot {
                let poll = srv_drv.drive(now);
                for ep_ev in poll.endpoint_events {
                    if let Some(rev) = srv_ep.handle_event(*srv_ch, ep_ev) {
                        srv_drv.handle_connection_event(rev);
                    }
                }
                for ev in poll.moqt_events {
                    if let MoqtSessionEvent::SubscribeRequested { request, .. } = ev
                        && let Some(moqt) = srv_drv.moqt_mut()
                    {
                        let alias = moqt.accept_subscribe(
                            request.request_id,
                            &request.track,
                            PublisherPriority(0),
                        );
                        if request.track.name == FullTrackName::CATALOG_TRACK_NAME {
                            moqt.send_subgroup_object(alias, &cat_obj, GroupOrder::Ascending);
                        } else if request.track.name == "video_low" {
                            moqt.send_subgroup_object(alias, &low_idr_obj, GroupOrder::Ascending);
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
        None,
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
                audio_over_datagram: false,
            },
            auth: None,
            moqt_cfg: MoqtEngineConfig::default(),
        },
        tap,
    )
    .unwrap();
    (t0, cli_addr, srv_addr, cli, srv_ep)
}

#[tokio::test]
async fn publish_drain_ignores_ping_acks_with_blackholed_streams_and_renews_on_slow_stream_acks() {
    let pump_setup_and_accept_publish = |now: Instant,
                                         cli_addr: SocketAddr,
                                         srv_addr: SocketAddr,
                                         cli: &mut MoqClientEngine<NoopTap>,
                                         srv_ep: &mut Endpoint,
                                         srv_slot: &mut Option<(
        ConnectionHandle,
        QuicMoqConnectionDriver,
    )>| {
        let mut tx_buf = Vec::with_capacity(65536);
        let mut srv_resp_buf = Vec::with_capacity(4096);
        for _ in 0..30 {
            let mut moved = false;
            while let Some((_, size)) = cli.poll_transmit(now, &mut tx_buf) {
                moved = true;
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
                    Some(DatagramEvent::NewConnection(inc)) => {
                        let (ch, conn) = srv_ep.accept(inc, now, &mut srv_resp_buf, None).unwrap();
                        *srv_slot = Some((
                            ch,
                            QuicMoqConnectionDriver::new(conn, "/moq", MoqtEngineConfig::default()),
                        ));
                    }
                    Some(DatagramEvent::ConnectionEvent(_, cev)) => {
                        if let Some((_, drv)) = srv_slot {
                            drv.handle_connection_event(cev);
                        }
                    }
                    _ => {}
                }
            }
            if let Some((ch, drv)) = srv_slot {
                let poll = drv.drive(now);
                for ep_ev in poll.endpoint_events {
                    if let Some(rev) = srv_ep.handle_event(*ch, ep_ev) {
                        drv.handle_connection_event(rev);
                    }
                }
                for ev in poll.moqt_events {
                    if let MoqtSessionEvent::PublishRequested { request, .. } = ev
                        && let Some(moqt) = drv.moqt_mut()
                    {
                        moqt.accept_publish(request.request_id, request.track, request.track_alias);
                    }
                }
                let _ = drv.drive(now);
                while let Some(tx) = drv.poll_transmit(now, 1, &mut tx_buf) {
                    moved = true;
                    cli.handle_datagram(now, srv_addr, BytesMut::from(&tx_buf[..tx.size]));
                }
            }
            let _ = cli.poll_events();
            if !moved {
                break;
            }
        }
    };

    // Case 1: Blackholed STREAM (> 100B) + alive keep-alive PING (<= 100B) MUST NOT renew drain!
    {
        let (mut now, cli_addr, srv_addr, mut cli, mut srv_ep) = publisher_and_server(
            MoqPublishMode::PublishTracks,
            Some(Duration::from_millis(400)),
            NoopTap,
        )
        .await;
        let mut srv_slot = None;
        pump_setup_and_accept_publish(
            now,
            cli_addr,
            srv_addr,
            &mut cli,
            &mut srv_ep,
            &mut srv_slot,
        );
        assert!(cli.is_setup_completed());

        cli.push_frame(
            now,
            &MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(VideoConfig::Vp8(Default::default())),
                layer_id: None,
            },
        )
        .unwrap();
        pump_setup_and_accept_publish(
            now,
            cli_addr,
            srv_addr,
            &mut cli,
            &mut srv_ep,
            &mut srv_slot,
        );

        // Push a large VP8 keyframe (~4 KiB) and begin drain, then blackhole all large STREAM datagrams
        // while allowing small keep-alive PINGs and all server ACKs through!
        let mut big_vp8 = make_synthetic_vp8_keyframe().to_vec();
        big_vp8.resize(4096, 0x33);
        cli.push_frame(
            now,
            &MediaFrame::Video {
                frame_info: codec_common::video::VideoFrameInfo::new(
                    VideoCodecCommon::VP8,
                    FrameType::KeyFrame,
                    codec_common::MediaFrameTimestamp::with_timestamp_nano(0),
                ),
                payload: codec_common::video::VideoFrameUnit::Vp8 {
                    frame: Bytes::from(big_vp8),
                },
            },
        )
        .unwrap();
        // Accept the video PUBLISH first before draining its media stream:
        let mut tx_buf = Vec::with_capacity(65536);
        let mut srv_resp_buf = Vec::with_capacity(4096);
        while let Some((_, size)) = cli.poll_transmit(now, &mut tx_buf) {
            if let Some(DatagramEvent::ConnectionEvent(_, cev)) = srv_ep.handle(
                now,
                cli_addr,
                Some(srv_addr.ip()),
                None,
                BytesMut::from(&tx_buf[..size]),
                &mut srv_resp_buf,
            ) && let Some((_, drv)) = &mut srv_slot
            {
                drv.handle_connection_event(cev);
            }
        }
        if let Some((_, drv)) = &mut srv_slot {
            let poll = drv.drive(now);
            for ev in poll.moqt_events {
                if let MoqtSessionEvent::PublishRequested { request, .. } = ev
                    && let Some(moqt) = drv.moqt_mut()
                {
                    moqt.accept_publish(request.request_id, request.track, request.track_alias);
                }
            }
            let _ = drv.drive(now);
            while let Some(tx) = drv.poll_transmit(now, 1, &mut tx_buf) {
                cli.handle_datagram(now, srv_addr, BytesMut::from(&tx_buf[..tx.size]));
            }
        }
        cli.begin_graceful_push_drain(now);
        // Drain initial STREAM packets and DROP them (simulating MTU / stream blackhole!)
        while cli.poll_transmit(now, &mut tx_buf).is_some() {}
        let drain_start = now;
        let idle = Duration::from_millis(1200);
        let initial_deadline = cli.drain_deadline(now, idle).unwrap().unwrap();
        assert_eq!(initial_deadline, drain_start + idle);

        let mut ping_acks_seen = 0u64;
        let prev_acks = cli.driver.connection().stats().frame_rx.acks;
        for _ in 0..20 {
            now += Duration::from_millis(100);
            cli.handle_timeout(now);
            if let Some((_, drv)) = &mut srv_slot {
                drv.handle_timeout(now);
                let _ = drv.drive(now);
            }
            while let Some((_, size)) = cli.poll_transmit(now, &mut tx_buf) {
                // Only pass small keep-alive PING packets (<= 90 bytes); drop STREAM packets!
                if size <= 90
                    && let Some(DatagramEvent::ConnectionEvent(_, cev)) = srv_ep.handle(
                        now,
                        cli_addr,
                        Some(srv_addr.ip()),
                        None,
                        BytesMut::from(&tx_buf[..size]),
                        &mut srv_resp_buf,
                    )
                    && let Some((_, drv)) = &mut srv_slot
                {
                    drv.handle_connection_event(cev);
                    let _ = drv.drive(now);
                }
            }
            if let Some((_, drv)) = &mut srv_slot {
                while let Some(tx) = drv.poll_transmit(now, 1, &mut tx_buf) {
                    cli.handle_datagram(now, srv_addr, BytesMut::from(&tx_buf[..tx.size]));
                }
            }
            ping_acks_seen = cli
                .driver
                .connection()
                .stats()
                .frame_rx
                .acks
                .saturating_sub(prev_acks);
        }
        assert!(
            ping_acks_seen > 0,
            "keep-alive PINGs must have been ACKed during the blackhole window"
        );
        assert!(!cli.is_push_drain_complete());
        let final_deadline = cli.drain_deadline(now, idle).unwrap().unwrap();
        assert_eq!(
            final_deadline, initial_deadline,
            "PING ACKs + STREAM PTOs must NOT extend PublishDrain deadline"
        );
        assert!(now >= final_deadline);
    }

    // Case 2: Already-transmitted multi-packet STREAM window receiving slow steady ACKs DOES renew drain!
    {
        let (mut now, cli_addr, srv_addr, mut cli, mut srv_ep) =
            publisher_and_server(MoqPublishMode::PublishTracks, None, NoopTap).await;
        let mut srv_slot = None;
        pump_setup_and_accept_publish(
            now,
            cli_addr,
            srv_addr,
            &mut cli,
            &mut srv_ep,
            &mut srv_slot,
        );
        cli.push_frame(
            now,
            &MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(VideoConfig::Vp8(Default::default())),
                layer_id: None,
            },
        )
        .unwrap();
        let mut first_vp8 = make_synthetic_vp8_keyframe().to_vec();
        first_vp8.resize(256, 0x22);
        cli.push_frame(
            now,
            &MediaFrame::Video {
                frame_info: codec_common::video::VideoFrameInfo::new(
                    VideoCodecCommon::VP8,
                    FrameType::KeyFrame,
                    codec_common::MediaFrameTimestamp::with_timestamp_nano(0),
                ),
                payload: codec_common::video::VideoFrameUnit::Vp8 {
                    frame: Bytes::from(first_vp8),
                },
            },
        )
        .unwrap();
        pump_setup_and_accept_publish(
            now,
            cli_addr,
            srv_addr,
            &mut cli,
            &mut srv_ep,
            &mut srv_slot,
        );

        // Now video track is already Accepted. Push an 8 KiB keyframe (~7 QUIC packets),
        // begin drain, and capture all transmitted UDP datagrams upfront at `now`!
        let mut large_vp8 = make_synthetic_vp8_keyframe().to_vec();
        large_vp8.resize(8192, 0x44);
        cli.push_frame(
            now,
            &MediaFrame::Video {
                frame_info: codec_common::video::VideoFrameInfo::new(
                    VideoCodecCommon::VP8,
                    FrameType::KeyFrame,
                    codec_common::MediaFrameTimestamp::with_timestamp_ms(33),
                ),
                payload: codec_common::video::VideoFrameUnit::Vp8 {
                    frame: Bytes::from(large_vp8),
                },
            },
        )
        .unwrap();
        cli.begin_graceful_push_drain(now);

        let mut tx_buf = Vec::with_capacity(65536);
        let mut srv_resp_buf = Vec::with_capacity(4096);
        let mut wire_flight = VecDeque::new();
        while let Some((_, size)) = cli.poll_transmit(now, &mut tx_buf) {
            wire_flight.push_back(BytesMut::from(&tx_buf[..size]));
        }
        assert!(
            wire_flight.len() >= 5,
            "expected >=5 QUIC packets in flight, got {}",
            wire_flight.len()
        );

        let idle = Duration::from_millis(800);
        let start = now;
        let _ = cli.drain_deadline(now, idle).unwrap();
        // Deliver 1 packet every 500ms (total > 2.5s > 3 * idle_timeout) WITHOUT transmitting any new client packets!
        while let Some(pkt) = wire_flight.pop_front() {
            now += Duration::from_millis(500);
            if let Some(DatagramEvent::ConnectionEvent(_, cev)) = srv_ep.handle(
                now,
                cli_addr,
                Some(srv_addr.ip()),
                None,
                pkt,
                &mut srv_resp_buf,
            ) && let Some((_, drv)) = &mut srv_slot
            {
                drv.handle_connection_event(cev);
                // Flush delayed ACK timer on server for each single delivered packet
                drv.handle_timeout(now + Duration::from_millis(30));
                let _ = drv.drive(now);
                while let Some(tx) = drv.poll_transmit(now, 1, &mut tx_buf) {
                    cli.handle_datagram(now, srv_addr, BytesMut::from(&tx_buf[..tx.size]));
                }
            }
            if !cli.is_push_drain_complete() {
                let dl = cli.drain_deadline(now, idle).unwrap().unwrap();
                assert!(
                    dl > now,
                    "slow steady stream ACKs must renew PublishDrain deadline (now={now:?}, dl={dl:?})"
                );
            }
        }
        assert!(now.duration_since(start) > idle * 2);
        assert!(cli.is_push_drain_complete());
    }
}

#[tokio::test]
async fn publish_negotiation_deadline_queue_bound_and_publish_namespace_drain() {
    let run_handshake = async |mode| {
        let (now, cli_addr, srv_addr, mut cli, mut srv_ep) =
            publisher_and_server(mode, None, NoopTap).await;
        let mut srv_slot: Option<(ConnectionHandle, QuicMoqConnectionDriver)> = None;
        let mut tx_buf = Vec::with_capacity(65536);
        let mut srv_resp_buf = Vec::with_capacity(4096);
        for _ in 0..20 {
            let mut moved = false;
            while let Some((_, size)) = cli.poll_transmit(now, &mut tx_buf) {
                moved = true;
                match srv_ep.handle(
                    now,
                    cli_addr,
                    Some(srv_addr.ip()),
                    None,
                    BytesMut::from(&tx_buf[..size]),
                    &mut srv_resp_buf,
                ) {
                    Some(DatagramEvent::NewConnection(inc)) => {
                        let (ch, conn) = srv_ep.accept(inc, now, &mut srv_resp_buf, None).unwrap();
                        srv_slot = Some((
                            ch,
                            QuicMoqConnectionDriver::new(conn, "/moq", MoqtEngineConfig::default()),
                        ));
                    }
                    Some(DatagramEvent::ConnectionEvent(_, cev)) => {
                        if let Some((_, drv)) = &mut srv_slot {
                            drv.handle_connection_event(cev);
                        }
                    }
                    _ => {}
                }
            }
            if let Some((ch, drv)) = &mut srv_slot {
                let poll = drv.drive(now);
                for ep_ev in poll.endpoint_events {
                    if let Some(rev) = srv_ep.handle_event(*ch, ep_ev) {
                        drv.handle_connection_event(rev);
                    }
                }
                // Complete SETUP only — withhold PUBLISH_OK / REQUEST_OK initially!
                while let Some(tx) = drv.poll_transmit(now, 1, &mut tx_buf) {
                    moved = true;
                    cli.handle_datagram(now, srv_addr, BytesMut::from(&tx_buf[..tx.size]));
                }
            }
            if !moved {
                break;
            }
        }
        assert!(cli.is_setup_completed());
        (now, cli_addr, srv_addr, cli, srv_ep, srv_slot.unwrap())
    };

    // 1. PublishTracks: unanswered PUBLISH arms publish_negotiation_deadline & bounds PendingAccept
    {
        let (now, _, _, mut cli, _, _) = run_handshake(MoqPublishMode::PublishTracks).await;
        assert!(
            cli.publish_negotiation_deadline(Duration::from_secs(5))
                .unwrap()
                .is_none()
        );
        cli.push_frame(
            now,
            &MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(VideoConfig::Vp8(Default::default())),
                layer_id: None,
            },
        )
        .unwrap();
        assert_eq!(
            cli.publish_negotiation_deadline(Duration::from_secs(5))
                .unwrap(),
            Some(now + Duration::from_secs(5))
        );

        let mut big = make_synthetic_vp8_keyframe().to_vec();
        big.resize(64 * 1024, 0x55);
        let vf = MediaFrame::Video {
            frame_info: codec_common::video::VideoFrameInfo::new(
                VideoCodecCommon::VP8,
                FrameType::KeyFrame,
                codec_common::MediaFrameTimestamp::with_timestamp_nano(0),
            ),
            payload: codec_common::video::VideoFrameUnit::Vp8 {
                frame: Bytes::from(big),
            },
        };
        let mut hit_soft_backpressure = false;
        let mut hit_hard_cap = false;
        for _ in 0..400 {
            if !cli.can_accept_push_frame() {
                hit_soft_backpressure = true;
            }
            if matches!(
                cli.push_frame(now, &vf),
                Err(MoqClientError::PublishFailed(PublishFailure::QueueFull))
            ) {
                hit_hard_cap = true;
                break;
            }
        }
        assert!(hit_soft_backpressure);
        assert!(hit_hard_cap);
    }

    // A namespace must be accepted even for an empty source. When media exists,
    // drain waits for at least one media track subscription (bounded by drain_deadline),
    // without requiring every produced track to have a subscriber.
    for (has_media, video_subscriber) in [(false, false), (true, false), (true, true)] {
        let (mut now, cli_addr, srv_addr, mut cli, mut srv_ep, (_ch, mut srv_drv)) =
            run_handshake(MoqPublishMode::PublishNamespace).await;
        assert_eq!(
            cli.publish_negotiation_deadline(Duration::from_secs(5))
                .unwrap(),
            Some(now + Duration::from_secs(5))
        );
        if has_media {
            cli.push_frame(
                now,
                &MediaFrame::VideoConfig {
                    timestamp_nano: 0,
                    config: Box::new(VideoConfig::Vp8(Default::default())),
                    layer_id: None,
                },
            )
            .unwrap();
            cli.push_frame(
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
            cli.push_frame(
                now,
                &MediaFrame::Video {
                    frame_info: codec_common::video::VideoFrameInfo::new(
                        VideoCodecCommon::VP8,
                        FrameType::KeyFrame,
                        codec_common::MediaFrameTimestamp::with_timestamp_nano(0),
                    ),
                    payload: codec_common::video::VideoFrameUnit::Vp8 {
                        frame: make_synthetic_vp8_keyframe(),
                    },
                },
            )
            .unwrap();
            cli.push_frame(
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
        }
        let idle = Duration::from_millis(200);
        cli.begin_graceful_push_drain(now);
        let _ = cli.drain_deadline(now, idle).unwrap();
        assert!(!cli.is_push_drain_complete(), "must wait for REQUEST_OK");
        assert!(!cli.can_accept_push_frame());
        assert!(matches!(
            cli.push_frame(
                now,
                &MediaFrame::VideoConfig {
                    timestamp_nano: 0,
                    config: Box::new(VideoConfig::Vp8(Default::default())),
                    layer_id: None,
                }
            ),
            Err(MoqClientError::PublishFailed(PublishFailure::InputClosed))
        ));
        let mut tx_buf = Vec::with_capacity(65536);
        let mut srv_resp_buf = Vec::with_capacity(4096);
        srv_drv
            .moqt_mut()
            .unwrap()
            .accept_publish_namespace(RequestId(0));
        if video_subscriber {
            srv_drv
                .moqt_mut()
                .unwrap()
                .send_server_subscribe(
                    FullTrackName::new(cli.namespace.clone(), "catalog"),
                    moq_formats::primitives::SubscriberPriority(0),
                )
                .unwrap();
            srv_drv
                .moqt_mut()
                .unwrap()
                .send_server_subscribe(
                    FullTrackName::new(cli.namespace.clone(), "video"),
                    moq_formats::primitives::SubscriberPriority(32),
                )
                .unwrap();
        } else if has_media {
            // Even when RTT 1 subscribes to "catalog" and its FIN is ACKed, the
            // publisher must not prematurely seal subgroups before media SUBSCRIBE
            // or drain_deadline.
            srv_drv
                .moqt_mut()
                .unwrap()
                .send_server_subscribe(
                    FullTrackName::new(cli.namespace.clone(), "catalog"),
                    moq_formats::primitives::SubscriberPriority(0),
                )
                .unwrap();
        }
        let mut received = Vec::new();
        for _ in 0..10 {
            now += Duration::from_millis(35);
            srv_drv.handle_timeout(now);
            cli.handle_timeout(now);
            for event in srv_drv.drive(now).moqt_events {
                if let MoqtSessionEvent::InboundObject { track, .. } = event {
                    received.push(track.name);
                }
            }
            while let Some(tx) = srv_drv.poll_transmit(now, 1, &mut tx_buf) {
                cli.handle_datagram(now, srv_addr, BytesMut::from(&tx_buf[..tx.size]));
            }
            while let Some((_, size)) = cli.poll_transmit(now, &mut tx_buf) {
                if let Some(DatagramEvent::ConnectionEvent(_, cev)) = srv_ep.handle(
                    now,
                    cli_addr,
                    Some(srv_addr.ip()),
                    None,
                    BytesMut::from(&tx_buf[..size]),
                    &mut srv_resp_buf,
                ) {
                    srv_drv.handle_connection_event(cev);
                }
            }
            let _ = cli.drain_deadline(now, idle).unwrap();
        }
        assert!(
            cli.publish_negotiation_deadline(Duration::from_secs(5))
                .unwrap()
                .is_none()
        );
        match (has_media, video_subscriber) {
            (false, false) => {
                assert!(received.is_empty());
                assert!(cli.is_push_drain_complete());
            }
            (true, true) => {
                assert_eq!(received, ["catalog", "video"]);
                assert!(
                    cli.is_push_drain_complete(),
                    "single-track subscriber must complete drain once subscribed track FINs are ACKed"
                );
            }
            (true, false) => {
                assert_eq!(received, ["catalog"]);
                assert!(
                    !cli.is_push_drain_complete(),
                    "must wait for 2nd-RTT media SUBSCRIBEs instead of finishing after catalog-only"
                );
                assert!(
                    cli.drain_deadline(now, idle).unwrap().unwrap() <= now,
                    "drain_deadline must expire cleanly when peer never subscribes to any media track"
                );
            }
            (false, true) => unreachable!(),
        }
    }
}

#[tokio::test]
async fn publish_namespace_short_one_gop_delivers_second_rtt_media_subscribes() {
    let (mut now, cli_addr, srv_addr, mut cli, mut srv_ep) =
        publisher_and_server(MoqPublishMode::PublishNamespace, None, NoopTap).await;
    // Queue 1 GOP + immediate EOF before RTT 1 even finishes.
    cli.push_frame(
        now,
        &MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::Vp8(Default::default())),
            layer_id: None,
        },
    )
    .unwrap();
    cli.push_frame(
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
    cli.push_frame(
        now,
        &MediaFrame::Video {
            frame_info: codec_common::video::VideoFrameInfo::new(
                VideoCodecCommon::VP8,
                FrameType::KeyFrame,
                codec_common::MediaFrameTimestamp::with_timestamp_nano(0),
            ),
            payload: codec_common::video::VideoFrameUnit::Vp8 {
                frame: make_synthetic_vp8_keyframe(),
            },
        },
    )
    .unwrap();
    cli.push_frame(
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
    cli.begin_graceful_push_drain(now);

    let mut srv_slot: Option<(ConnectionHandle, QuicMoqConnectionDriver)> = None;
    let mut tx_buf = Vec::with_capacity(65536);
    let mut srv_resp_buf = Vec::with_capacity(4096);
    let mut received = Vec::new();
    let mut catalog_acked_before_media = false;
    let mut media_subscribed = false;

    let pump_step = |now: Instant,
                     cli: &mut MoqClientEngine<NoopTap>,
                     srv_ep: &mut Endpoint,
                     srv_slot: &mut Option<(ConnectionHandle, QuicMoqConnectionDriver)>,
                     tx_buf: &mut Vec<u8>,
                     srv_resp_buf: &mut Vec<u8>,
                     received: &mut Vec<String>| {
        while let Some((_, size)) = cli.poll_transmit(now, tx_buf) {
            srv_resp_buf.clear();
            match srv_ep.handle(
                now,
                cli_addr,
                Some(srv_addr.ip()),
                None,
                BytesMut::from(&tx_buf[..size]),
                srv_resp_buf,
            ) {
                Some(DatagramEvent::NewConnection(inc)) => {
                    let (ch, conn) = srv_ep.accept(inc, now, srv_resp_buf, None).unwrap();
                    *srv_slot = Some((
                        ch,
                        QuicMoqConnectionDriver::new(conn, "/moq", MoqtEngineConfig::default()),
                    ));
                }
                Some(DatagramEvent::ConnectionEvent(_, cev)) => {
                    if let Some((_, drv)) = srv_slot {
                        drv.handle_connection_event(cev);
                    }
                }
                _ => {}
            }
        }
        if let Some((ch, drv)) = srv_slot {
            let poll = drv.drive(now);
            for ep_ev in poll.endpoint_events {
                if let Some(rev) = srv_ep.handle_event(*ch, ep_ev) {
                    drv.handle_connection_event(rev);
                }
            }
            for ev in poll.moqt_events {
                match ev {
                    MoqtSessionEvent::PublishNamespaceRequested { request, .. } => {
                        let moqt = drv.moqt_mut().unwrap();
                        moqt.accept_publish_namespace(request.request_id);
                        // RTT 1: server subscribes only to "catalog" first!
                        moqt.send_server_subscribe(
                            FullTrackName::new(request.namespace, "catalog"),
                            moq_formats::primitives::SubscriberPriority(0),
                        )
                        .unwrap();
                    }
                    MoqtSessionEvent::InboundObject { track, .. } => {
                        received.push(track.name);
                    }
                    _ => {}
                }
            }
            let _ = drv.drive(now);
            while let Some(tx) = drv.poll_transmit(now, 1, tx_buf) {
                cli.handle_datagram(now, srv_addr, BytesMut::from(&tx_buf[..tx.size]));
            }
        }
    };

    for _ in 0..24 {
        now += Duration::from_millis(20);
        cli.handle_timeout(now);
        if let Some((_, drv)) = &mut srv_slot {
            drv.handle_timeout(now);
        }
        pump_step(
            now,
            &mut cli,
            &mut srv_ep,
            &mut srv_slot,
            &mut tx_buf,
            &mut srv_resp_buf,
            &mut received,
        );

        // Once "catalog" has arrived AND its FIN ACK has reached the client, verify
        // the client has NOT prematurely sealed subgroups before RTT 2 media SUBSCRIBEs!
        if received == ["catalog"] && !cli.driver.has_pending_subgroups() && !media_subscribed {
            catalog_acked_before_media = true;
            assert!(
                !cli.is_push_drain_complete(),
                "must stay open for 2nd-RTT media SUBSCRIBEs after catalog FIN ACK"
            );
            let (_, drv) = srv_slot.as_mut().unwrap();
            let moqt = drv.moqt_mut().unwrap();
            moqt.send_server_subscribe(
                FullTrackName::new(cli.namespace.clone(), "video"),
                moq_formats::primitives::SubscriberPriority(32),
            )
            .unwrap();
            moqt.send_server_subscribe(
                FullTrackName::new(cli.namespace.clone(), "audio"),
                moq_formats::primitives::SubscriberPriority(16),
            )
            .unwrap();
            let _ = drv.drive(now);
            media_subscribed = true;
        }
    }

    assert!(catalog_acked_before_media);
    assert!(media_subscribed);
    assert_eq!(received, ["catalog", "video", "audio"]);
    assert!(cli.is_push_drain_complete());
}
