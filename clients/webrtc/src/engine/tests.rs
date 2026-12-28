use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::{Duration, Instant, UNIX_EPOCH},
};

use client_utils::tap::{MemoryTap, TapEvent, TapHandshakeEvent, TapQosEvent, TapUnitId, WireTap};
use codec_common::{
    FrameType, MediaFrameTimestamp,
    video::{VideoCodecCommon, VideoFrameInfo, VideoFrameUnit},
};
use media_core::MediaFrame;
use observability::ObservabilityHub;
use rtp_formats::payload_types::RtpVideoCodec;
use rtp_session::{clock::ClockAnchor, mux::RtpMuxedEngine};
use tokio_util::bytes::Bytes;
use webrtc_proto::{
    cert::WebRtcCertificate,
    ice::{IceAgent, IceAgentConfig, IceRole},
    negotiate::{
        NegotiateParams, SessionRole, WhepClientOfferParams, WhepMsidConfig, WhipClientOfferParams,
        WhipSimulcastLayerSpec, apply_client_offer_answer, build_client_local_candidates,
        build_whep_client_offer, build_whip_client_offer, negotiate_sdp,
    },
    transport::TransportId,
    types::IceMode,
};
use webrtc_server::{
    engine::{WebRtcPeerEngine, WebRtcPeerEvent},
    obs::WebRtcSessionObs,
};

use super::{
    WebRtcClientEngine, WebRtcClientEvent, lineage::TrackLineageRing, tracks::ClientMedia,
};

#[test]
fn client_event_debug_omits_candidates_media_and_rids() {
    use client_utils::sink::SequencedMediaFrame;
    use webrtc_formats::sdp_extension::rfc8445::Candidate;

    let candidate = Candidate::udp_host("PRIVATE_CANDIDATE", "192.0.2.7".parse().unwrap(), 50000);
    let frame = SequencedMediaFrame {
        frame_seq: 42,
        received_at: Instant::now(),
        frame: MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::VP8,
                FrameType::KeyFrame,
                MediaFrameTimestamp::with_timestamp_ms(100),
            ),
            payload: VideoFrameUnit::Vp8 {
                frame: Bytes::from_static(b"PRIVATE_PAYLOAD"),
            },
        },
    };
    for (event, expected) in [
        (
            WebRtcClientEvent::TrickleLocalCandidate(candidate),
            "TrickleLocalCandidate(..)",
        ),
        (WebRtcClientEvent::MediaEstablished, "MediaEstablished"),
        (
            WebRtcClientEvent::MediaFrame(Box::new(frame)),
            "MediaFrame(..)",
        ),
        (
            WebRtcClientEvent::KeyframeRequested {
                media_ssrc: 1234,
                rid: Some("PRIVATE_RID".into()),
            },
            "KeyframeRequested(..)",
        ),
        (
            WebRtcClientEvent::Closed(webrtc_proto::peer::CloseReason::CloseNotify),
            "Closed(..)",
        ),
    ] {
        assert_eq!(format!("{event:?}"), expected);
        assert_eq!(format!("{event:#?}"), expected);
    }
}

struct WhepPair<T: WireTap> {
    cli_engine: WebRtcClientEngine<T>,
    srv_engine: WebRtcPeerEngine,
    cli_addr: SocketAddr,
    srv_addr: SocketAddr,
    now: Instant,
}

fn connect_whep<T: WireTap>(mtu: usize, enable_trickle: bool, tap: T) -> WhepPair<T> {
    connect_whep_with_rsize(mtu, enable_trickle, true, tap)
}

fn connect_whep_with_rsize<T: WireTap>(
    mtu: usize,
    enable_trickle: bool,
    rtcp_rsize: bool,
    tap: T,
) -> WhepPair<T> {
    let t0 = Instant::now();
    let anchor = ClockAnchor::new(t0, UNIX_EPOCH + Duration::from_secs(1_750_000_000));
    let cli_addr: SocketAddr = "127.0.0.1:51000".parse().unwrap();
    let srv_addr: SocketAddr = "127.0.0.1:8080".parse().unwrap();
    let ips = [IpAddr::V4(Ipv4Addr::LOCALHOST)];

    let cli_cert = WebRtcCertificate::generate().unwrap();
    let srv_cert = WebRtcCertificate::generate().unwrap();

    let mut cli_ice = IceAgent::new(
        t0,
        IceAgentConfig {
            mode: IceMode::Full,
            initial_role: IceRole::Controlling,
            ..Default::default()
        },
    );
    cli_ice.add_local_host_candidates(&ips, cli_addr.port(), None);
    let cli_cands = build_client_local_candidates(&ips, Some(cli_addr.port()), false);

    let mut cli_neg = build_whep_client_offer(WhepClientOfferParams {
        local_ufrag: cli_ice.local_ufrag(),
        local_pwd: cli_ice.local_pwd(),
        cert_fingerprint: &cli_cert.sha256_fingerprint,
        local_candidates: &cli_cands,
        want_video: true,
        want_audio: false,
        preferred_video_codec: Some(RtpVideoCodec::Vp8),
        enable_trickle,
    })
    .unwrap();

    let mut srv_ice = IceAgent::new(t0, IceAgentConfig::default());
    srv_ice.add_local_host_candidates(&ips, srv_addr.port(), None);
    let offer_sdp = if rtcp_rsize {
        cli_neg.local_sdp.clone()
    } else {
        cli_neg.local_sdp.replace("a=rtcp-rsize\r\n", "")
    };
    let srv_neg = negotiate_sdp(NegotiateParams {
        role: SessionRole::WhepPlay,
        offer_sdp: &offer_sdp,
        local_ufrag: srv_ice.local_ufrag(),
        local_pwd: srv_ice.local_pwd(),
        cert_fingerprint: &srv_cert.sha256_fingerprint,
        candidate_ips: &ips,
        udp_port: srv_addr.port(),
        tcp_port: None,
        ice_mode: IceMode::Lite,
        has_video: true,
        has_audio: false,
        whep_msid: WhepMsidConfig {
            preferred_video_codec: Some(VideoCodecCommon::VP8),
            ..Default::default()
        },
    })
    .unwrap();
    srv_ice.set_remote_credentials(srv_neg.remote_ufrag.clone(), srv_neg.remote_pwd.clone());
    apply_client_offer_answer(&mut cli_neg, &srv_neg.answer_sdp).unwrap();

    let mut cli_engine =
        WebRtcClientEngine::new(t0, anchor, cli_ice, cli_cert, cli_neg, mtu, tap).unwrap();
    // DTLS must stay dormant until ICE selects a candidate pair.
    let t1 = t0 + Duration::from_millis(1);
    cli_engine.handle_timeout(t1).unwrap();
    if let Some(next_dl) = cli_engine.poll_timeout() {
        assert!(
            next_dl > t1,
            "poll_timeout must not return an already-expired initial DTLS deadline {t0:?} at {t1:?}: got {next_dl:?}"
        );
    }

    let hub = ObservabilityHub::noop();
    let srv_obs = WebRtcSessionObs::register(
        &hub,
        "srv-whep".into(),
        "live/vp8".into(),
        IceMode::Lite,
        IceRole::Controlled,
        &srv_neg,
        &ips,
        srv_addr.port(),
    );
    let mut srv_engine = WebRtcPeerEngine::new(
        "srv-whep".into(),
        anchor,
        srv_ice,
        srv_cert.dtls_cert,
        srv_neg,
        (Vec::new(), None),
        srv_obs,
    )
    .unwrap();
    srv_engine.start(t0).unwrap();

    // Exchange STUN and DTLS in memory until both endpoints are ready.
    let mut now = t1;
    for _ in 0..20 {
        now += Duration::from_millis(2);
        while let Some(tx) = cli_engine.pop_transmit() {
            srv_engine
                .handle_packet(now, TransportId::UdpV4, cli_addr, &tx.bytes)
                .unwrap();
        }
        while let Some(tx) = srv_engine.pop_transmit() {
            cli_engine
                .handle_packet(now, TransportId::UdpV4, srv_addr, &tx.bytes)
                .unwrap();
        }
        if cli_engine.is_srtp_ready() && srv_engine.is_srtp_ready() {
            break;
        }
    }
    assert!(cli_engine.is_srtp_ready() && srv_engine.is_srtp_ready());
    while let Some(ev) = srv_engine.pop_event() {
        assert!(!matches!(ev, WebRtcPeerEvent::Closed(_)));
    }

    WhepPair {
        cli_engine,
        srv_engine,
        cli_addr,
        srv_addr,
        now,
    }
}

#[test]
fn malformed_restart_fragment_never_returns_remote_credentials_or_candidate() {
    let WhepPair {
        mut cli_engine,
        now,
        ..
    } = connect_whep(1200, true, client_utils::tap::NoopTap);
    let old_pwd = cli_engine.negotiated().remote_pwd.clone();
    let marker = "PRIVATE_ICE_CANDIDATE_MARKER";
    let fragment = format!("a=ice-ufrag:test\r\na=ice-pwd:{marker}\r\na=candidate:{marker}\r\n");
    let error = cli_engine
        .apply_ice_restart_response(now, &fragment)
        .unwrap_err();
    assert!(matches!(
        error,
        crate::errors::WebRtcClientError::InvalidIceRestartFragment(_)
    ));
    assert!(matches!(
        yams_diagnostics::find_source::<sdp_formats::errors::SDPError>(&error),
        Some(sdp_formats::errors::SDPError::InvalidAttributeExtension(
            "candidate"
        ))
    ));
    let report = yams_diagnostics::DiagnosticReport::capture(&error);
    assert_eq!(report.code(), "sdp.invalid_extension");
    assert_eq!(report.frames()[0].operation(), "ice.restart_response");
    assert!(!format!("{error:?} {error} {report}").contains(marker));
    assert_eq!(cli_engine.negotiated().remote_pwd, old_pwd);
}

#[test]
fn sans_io_whep_client_engine_rtx_recovery_frame_lineage_and_keylog_gating() {
    for export_keylog in [false, true] {
        let tap = MemoryTap::new().with_keylog(export_keylog);
        let WhepPair {
            mut cli_engine,
            mut srv_engine,
            cli_addr,
            srv_addr,
            mut now,
        } = connect_whep(300, true, tap.clone());

        // Server sends a large 3000-byte VP8 keyframe split across 3 SRTP packets.
        let mut raw_vp8 = vec![0x10, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x01, 0xF0, 0x00];
        raw_vp8.resize(3000, 0x42);
        let kf = MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::VP8,
                FrameType::KeyFrame,
                MediaFrameTimestamp::with_timestamp_ms(100),
            ),
            payload: VideoFrameUnit::Vp8 {
                frame: Bytes::from(raw_vp8.clone()),
            },
        };
        now += Duration::from_millis(10);
        srv_engine.push_egress_frame(now, kf).unwrap();

        let mut srtp_pkts = Vec::new();
        while let Some(tx) = srv_engine.pop_transmit() {
            if tx.is_media {
                // The simulated network accepts each write before losing a fragment.
                srv_engine.record_sent_rtp(tx.history.as_deref().unwrap(), now);
                srtp_pkts.push(tx.bytes);
            }
        }
        assert_eq!(srtp_pkts.len(), 3);

        // Dropping the middle fragment must trigger an immediate NACK and RTX repair.
        cli_engine
            .handle_packet(now, TransportId::UdpV4, srv_addr, &srtp_pkts[0])
            .unwrap();
        cli_engine
            .handle_packet(
                now + Duration::from_millis(2),
                TransportId::UdpV4,
                srv_addr,
                &srtp_pkts[2],
            )
            .unwrap();

        // Forward the NACK and deliver the retransmission.
        now += Duration::from_millis(5);
        while let Some(tx) = cli_engine.pop_transmit() {
            srv_engine
                .handle_packet(now, TransportId::UdpV4, cli_addr, &tx.bytes)
                .unwrap();
        }
        let mut rtx_delivered = 0;
        while let Some(tx) = srv_engine.pop_transmit() {
            rtx_delivered += 1;
            cli_engine
                .handle_packet(now, TransportId::UdpV4, srv_addr, &tx.bytes)
                .unwrap();
        }
        assert!(rtx_delivered >= 1, "server must emit RTX retransmission");

        let mut received_video = Vec::new();
        while let Some(ev) = cli_engine.pop_event() {
            if let WebRtcClientEvent::MediaFrame(seq_frame) = ev
                && let MediaFrame::Video {
                    payload: VideoFrameUnit::Vp8 { frame },
                    ..
                } = seq_frame.frame
            {
                received_video.push((seq_frame.frame_seq, frame));
            }
        }
        assert_eq!(received_video.len(), 1);
        assert_eq!(received_video[0].1.as_ref(), raw_vp8.as_slice());

        // Verify WireTap telemetry: keylog gating, RtxRecovered, SequenceGap, and 3-unit FrameLineage!
        let events = tap.snapshot();
        let dtls_ev = events
            .iter()
            .find_map(|(_, ev)| match ev {
                TapEvent::Handshake(TapHandshakeEvent::DtlsEstablished {
                    srtp_keying_material,
                    ..
                }) => Some(srtp_keying_material.is_some()),
                _ => None,
            })
            .expect("DtlsEstablished event");
        assert_eq!(dtls_ev, export_keylog);

        assert!(
            events
                .iter()
                .any(|(_, ev)| matches!(ev, TapEvent::Qos(TapQosEvent::SequenceGap { .. })))
        );
        assert!(
            events
                .iter()
                .any(|(_, ev)| matches!(ev, TapEvent::Qos(TapQosEvent::RtxRecovered { .. })))
        );
        let kf_frame_seq = received_video[0].0;
        let lineage = events
            .iter()
            .find_map(|(_, ev)| match ev {
                TapEvent::Qos(TapQosEvent::FrameLineage {
                    source: None,
                    frame_seq,
                    units,
                    missing_fragments,
                    is_keyframe,
                }) if *frame_seq == kf_frame_seq => {
                    Some((units.len(), *missing_fragments, *is_keyframe))
                }
                _ => None,
            })
            .expect("FrameLineage for recovered VP8 keyframe");
        assert_eq!(lineage, (3, 0, true));
    }
}

#[test]
fn whep_samples_fec_failures_again_after_a_quiet_minute() {
    use rtp_formats::{
        header::{PayloadType, RtpHeaderBuilder},
        packet::RtpTrivialPacket,
    };
    use rtp_session::fec::FecReceiver;
    use webrtc_proto::negotiate::NegotiatedVideoFec;

    let WhepPair {
        mut cli_engine,
        now,
        ..
    } = connect_whep(1200, false, client_utils::tap::NoopTap);
    let red_pt = 116;
    cli_engine.negotiated.video_fec = Some(NegotiatedVideoFec::RedUlpFec {
        red_pt,
        ulpfec_pt: 117,
    });
    let video = cli_engine.media.receive_track(true).unwrap();
    video.fec_rx = Some(FecReceiver::new(video.remote_ssrc));
    let header = RtpHeaderBuilder::new(PayloadType::try_from(red_pt).unwrap())
        .ssrc(video.remote_ssrc.unwrap_or(1))
        .build();
    let empty_red = RtpTrivialPacket::new(header, Bytes::new());
    let logs = yams_diagnostics::testing::LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(logs.writer())
        .finish();
    let _guard = yams_diagnostics::testing::set_default!(subscriber);

    for seconds in [0, 0, 0, 0, 0, 60] {
        cli_engine
            .handle_incoming_whep_rtp(
                now + Duration::from_secs(seconds),
                empty_red.clone(),
                false,
                TapUnitId(1),
            )
            .unwrap();
    }
    let report = logs.contents();
    let samples: Vec<_> = report
        .lines()
        .filter(|line| line.contains("whep.fec"))
        .collect();
    assert_eq!(samples.len(), 4, "{report}");
    assert!(samples.last().unwrap().contains("count=6"), "{report}");
}

#[test]
fn replayed_or_invalid_srtp_packet_is_dropped_without_closing_session() {
    let WhepPair {
        mut cli_engine,
        mut srv_engine,
        srv_addr,
        mut now,
        ..
    } = connect_whep(1200, false, client_utils::tap::NoopTap);

    // Send a keyframe, then a duplicate, a corrupted copy and a fresh keyframe.
    let mut raw_vp8 = vec![0x10, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x01, 0xF0, 0x00];
    raw_vp8.resize(200, 0x42);
    let make_kf = |ts_ms: u64| MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::VP8,
            FrameType::KeyFrame,
            MediaFrameTimestamp::with_timestamp_ms(ts_ms),
        ),
        payload: VideoFrameUnit::Vp8 {
            frame: Bytes::from(raw_vp8.clone()),
        },
    };
    now += Duration::from_millis(10);
    srv_engine.push_egress_frame(now, make_kf(100)).unwrap();
    let pkt1 = std::iter::from_fn(|| srv_engine.pop_transmit())
        .find(|tx| tx.is_media)
        .expect("server sent no video")
        .bytes;

    // First delivery succeeds
    cli_engine
        .handle_packet(now, TransportId::UdpV4, srv_addr, &pkt1)
        .unwrap();
    // SRTP replay detection must leave the session open.
    cli_engine
        .handle_packet(now, TransportId::UdpV4, srv_addr, &pkt1)
        .unwrap();
    // Corrupted packets must also be dropped.
    let mut bad_pkt = pkt1.to_vec();
    *bad_pkt.last_mut().unwrap() ^= 0xFF;
    cli_engine
        .handle_packet(now, TransportId::UdpV4, srv_addr, &bad_pkt)
        .unwrap();
    assert!(!cli_engine.is_closed());

    // A subsequent fresh packet still produces a frame.
    now += Duration::from_millis(33);
    srv_engine.push_egress_frame(now, make_kf(133)).unwrap();
    while let Some(tx) = srv_engine.pop_transmit() {
        if tx.is_media {
            cli_engine
                .handle_packet(now, TransportId::UdpV4, srv_addr, &tx.bytes)
                .unwrap();
        }
    }
    let mut video_count = 0usize;
    while let Some(ev) = cli_engine.pop_event() {
        if let WebRtcClientEvent::MediaFrame(sf) = ev
            && matches!(sf.frame, MediaFrame::Video { .. })
        {
            video_count += 1;
        }
    }
    assert_eq!(video_count, 2);
}

#[test]
fn lineage_shares_inband_config_and_consumes_repaired_frame_once() {
    let mut ring = TrackLineageRing::default();
    let mut tap = MemoryTap::new();
    let now = Instant::now();
    ring.record_primary_packet(42, u16::MAX, 20, TapUnitId(10), now, &mut tap);
    ring.record_primary_packet(42, 1, 20, TapUnitId(11), now, &mut tap);
    ring.record_rtx_repaired_unit(20, TapUnitId(12));
    let (config, missing) = ring.for_frame(Some(20), true);
    assert_eq!(config.as_slice(), &[TapUnitId(10)]);
    assert_eq!(missing, 0);
    let (frame, missing) = ring.for_frame(Some(20), false);
    assert_eq!(
        frame.as_slice(),
        &[TapUnitId(10), TapUnitId(11), TapUnitId(12)]
    );
    assert_eq!(missing, 0);
    assert!(ring.for_frame(Some(20), false).0.is_empty());
    assert!(matches!(
        tap.snapshot().as_slice(),
        [(
            _,
            TapEvent::Qos(TapQosEvent::SequenceGap {
                track_key: 42,
                expected_seq: 0,
                actual_seq: 1
            })
        )]
    ));
}

#[test]
fn video_only_whip_rejects_late_unsupported_audio_before_transport_is_ready() {
    use crate::errors::WebRtcClientError;
    use codec_common::audio::AudioCodecCommon;
    use media_core::StreamMetadata;
    use webrtc_proto::errors::WebRtcProtoError;

    let now = Instant::now();
    let cert = WebRtcCertificate::generate().unwrap();
    let ice = IceAgent::new(now, IceAgentConfig::default());
    let offer = build_whip_client_offer(WhipClientOfferParams {
        local_ufrag: ice.local_ufrag(),
        local_pwd: ice.local_pwd(),
        cert_fingerprint: &cert.sha256_fingerprint,
        local_candidates: &[],
        stream_id: "stream",
        video_codec: Some(RtpVideoCodec::Vp8),
        video_fmtp: None,
        enable_video_rtx: false,
        simulcast_layers: &[],
        audio_codec: None,
        enable_trickle: false,
    })
    .unwrap();
    let mut engine = WebRtcClientEngine::new(
        now,
        ClockAnchor::new(now, UNIX_EPOCH),
        ice,
        cert,
        offer,
        1200,
        MemoryTap::new(),
    )
    .unwrap();
    for codec in [AudioCodecCommon::MP3, AudioCodecCommon::AC3] {
        let frame = MediaFrame::Metadata {
            timestamp_nano: 0,
            metadata: Box::new(StreamMetadata {
                audio_codec: Some(codec),
                ..Default::default()
            }),
        };
        assert!(matches!(
            engine.push_media_frame(now, frame),
            Err(WebRtcClientError::Proto(WebRtcProtoError::UnsupportedWhipAudio(c))) if c == codec
        ));
        assert!(!engine.has_pending_media());
    }
}

#[test]
fn whip_track_setup_registers_only_negotiated_repair_streams() {
    let now = Instant::now();
    let layers = [
        WhipSimulcastLayerSpec::new("low", 11, Some(12)),
        WhipSimulcastLayerSpec::new("high", 21, None),
    ];
    for enable_video_rtx in [false, true] {
        let session = build_whip_client_offer(WhipClientOfferParams {
            local_ufrag: "test",
            local_pwd: "password1234567890123456",
            cert_fingerprint: "11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00",
            local_candidates: &[],
            stream_id: "stream",
            video_codec: Some(RtpVideoCodec::Vp8),
            video_fmtp: None,
            enable_video_rtx,
            simulcast_layers: &layers,
            audio_codec: None,
            enable_trickle: false,
        }).unwrap();
        let mut mux = RtpMuxedEngine::with_clock_anchor(ClockAnchor::new(now, UNIX_EPOCH));
        let ClientMedia::Publish(tx) =
            ClientMedia::new(now, &session, &mut mux, "test", 1200).unwrap()
        else {
            panic!("WHIP offer must create a publisher");
        };
        assert_eq!(tx.rid(11), Some("low"));
        assert_eq!(tx.rid(21), Some("high"));
        assert!(mux.has_track(11) && mux.has_track(21));
        assert_eq!(mux.has_track(12), enable_video_rtx);
        assert!(!mux.has_track(22));
        assert_eq!(tx.layers[0].rtx_ssrc, enable_video_rtx.then_some(12));
        assert_eq!(tx.layers[1].rtx_ssrc, None);
    }
}

#[test]
fn client_without_rtcp_rsize_wraps_feedback_in_minimal_compound_and_drops_standalone_rr() {
    use client_utils::tap::{TapDir, TapTransportKind};
    use rtp_formats::rtcp::{
        RtcpPacket, compound_packet::RtcpCompoundPacket, feedback::RtcpFeedbackPacket,
        receiver_report::RtcpReceiverReport,
    };
    use webrtc_proto::peer::ReceivedMedia;
    use wire_codec::{WireDecode, WireEncode};

    let WhepPair {
        mut cli_engine,
        mut srv_engine,
        cli_addr,
        srv_addr,
        mut now,
    } = connect_whep_with_rsize(1200, false, false, MemoryTap::new());
    assert!(!cli_engine.negotiated().rtcp_rsize);

    // Deliver one VP8 keyframe so the client learns the server's remote video SSRC.
    let mut raw_vp8 = vec![0x10, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x01, 0xF0, 0x00];
    raw_vp8.resize(200, 0x42);
    let kf = MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::VP8,
            FrameType::KeyFrame,
            MediaFrameTimestamp::with_timestamp_ms(100),
        ),
        payload: VideoFrameUnit::Vp8 {
            frame: Bytes::from(raw_vp8),
        },
    };
    now += Duration::from_millis(10);
    srv_engine.push_egress_frame(now, kf).unwrap();
    while let Some(tx) = srv_engine.pop_transmit() {
        if tx.is_media {
            cli_engine
                .handle_packet(now, TransportId::UdpV4, srv_addr, &tx.bytes)
                .unwrap();
        }
    }

    // Request keyframe -> WireTap records strict RFC 3550 minimal compound [RR(rc=0), SDES, PLI].
    cli_engine.request_keyframe(now).unwrap();
    let rtcp_payload = cli_engine
        .tap()
        .snapshot()
        .into_iter()
        .find_map(|(_, ev)| match ev {
            TapEvent::TransportUnit {
                direction: TapDir::Tx,
                kind: TapTransportKind::Rtcp { .. },
                payload,
                ..
            } => Some(payload),
            _ => None,
        })
        .expect("client must emit Tx RTCP tap for minimal compound PLI");
    let decoded = RtcpCompoundPacket::decode_exact(rtcp_payload).unwrap();
    assert_eq!(decoded.packets().len(), 3);
    assert!(matches!(
        &decoded.packets()[0],
        RtcpPacket::ReceiverReport(rr) if rr.report_blocks().is_empty()
    ));
    assert!(matches!(
        &decoded.packets()[1],
        RtcpPacket::SourceDescription(_)
    ));
    assert!(matches!(
        &decoded.packets()[2],
        RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Pli(_))
    ));

    // Deliver the encrypted SRTCP compound PLI to the server and verify it triggers RequestKeyFrame.
    while let Some(ev) = srv_engine.pop_event() {
        let _ = ev;
    }
    let tx = cli_engine.pop_transmit().expect("encrypted compound PLI");
    srv_engine
        .handle_packet(now, TransportId::UdpV4, cli_addr, &tx.bytes)
        .unwrap();
    assert!(
        std::iter::from_fn(|| srv_engine.pop_event())
            .any(|ev| matches!(ev, WebRtcPeerEvent::RequestKeyFrame)),
        "server must accept minimal compound PLI and emit RequestKeyFrame"
    );

    // Decrypted standalone reduced-size RR is dropped cleanly without closing and increments invalid_rtcp.
    let standalone_rr = RtcpCompoundPacket::builder()
        .packet(RtcpPacket::ReceiverReport(
            RtcpReceiverReport::builder().ssrc(0x5555_6666).build(),
        ))
        .build_reduced()
        .unwrap()
        .encode_to_bytes()
        .unwrap();
    cli_engine
        .handle_media(
            now,
            ReceivedMedia {
                transport_id: TransportId::UdpV4,
                src_addr: srv_addr,
                is_rtcp: true,
                raw_len: standalone_rr.len() + 10,
                plaintext: Ok(standalone_rr.to_vec()),
            },
        )
        .unwrap();
    assert!(!cli_engine.is_closed());
    assert_eq!(cli_engine.invalid_rtcp.total(), 1);
}

fn connect_whip(
    layers: &[WhipSimulcastLayerSpec],
    answer: impl FnOnce(&str) -> String,
) -> (WebRtcClientEngine, Instant) {
    use codec_common::video::{VideoConfig, Vp8VideoConfig};

    let t0 = Instant::now();
    let anchor = ClockAnchor::new(t0, UNIX_EPOCH + Duration::from_secs(1_750_000_000));
    let cli_addr: SocketAddr = "127.0.0.1:51010".parse().unwrap();
    let srv_addr: SocketAddr = "127.0.0.1:8090".parse().unwrap();
    let ips = [IpAddr::V4(Ipv4Addr::LOCALHOST)];

    let cli_cert = WebRtcCertificate::generate().unwrap();
    let srv_cert = WebRtcCertificate::generate().unwrap();

    let mut cli_ice = IceAgent::new(
        t0,
        IceAgentConfig {
            mode: IceMode::Full,
            initial_role: IceRole::Controlling,
            ..Default::default()
        },
    );
    cli_ice.add_local_host_candidates(&ips, cli_addr.port(), None);
    let cli_cands = build_client_local_candidates(&ips, Some(cli_addr.port()), false);

    let mut cli_neg = build_whip_client_offer(WhipClientOfferParams {
        local_ufrag: cli_ice.local_ufrag(),
        local_pwd: cli_ice.local_pwd(),
        cert_fingerprint: &cli_cert.sha256_fingerprint,
        local_candidates: &cli_cands,
        stream_id: "whip-stream",
        video_codec: Some(RtpVideoCodec::Vp8),
        video_fmtp: None,
        enable_video_rtx: !layers.is_empty(),
        simulcast_layers: layers,
        audio_codec: None,
        enable_trickle: false,
    })
    .unwrap();

    let mut srv_ice = IceAgent::new(t0, IceAgentConfig::default());
    srv_ice.add_local_host_candidates(&ips, srv_addr.port(), None);
    let srv_neg = negotiate_sdp(NegotiateParams {
        role: SessionRole::WhipPublish,
        offer_sdp: &cli_neg.local_sdp,
        local_ufrag: srv_ice.local_ufrag(),
        local_pwd: srv_ice.local_pwd(),
        cert_fingerprint: &srv_cert.sha256_fingerprint,
        candidate_ips: &ips,
        udp_port: srv_addr.port(),
        tcp_port: None,
        ice_mode: IceMode::Lite,
        has_video: true,
        has_audio: false,
        whep_msid: WhepMsidConfig::default(),
    })
    .unwrap();
    srv_ice.set_remote_credentials(srv_neg.remote_ufrag.clone(), srv_neg.remote_pwd.clone());
    apply_client_offer_answer(&mut cli_neg, &answer(&srv_neg.answer_sdp)).unwrap();

    let mut cli_engine = WebRtcClientEngine::new(
        t0,
        anchor,
        cli_ice,
        cli_cert,
        cli_neg,
        1200,
        client_utils::tap::NoopTap,
    )
    .unwrap();

    // Pre-DTLS VideoConfig caching does not count as a published media frame.
    cli_engine
        .push_media_frame(
            t0,
            MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(VideoConfig::Vp8(Vp8VideoConfig::default())),
                layer_id: None,
            },
        )
        .unwrap();
    assert_eq!(cli_engine.frames_published(), 0);

    let hub = ObservabilityHub::noop();
    let srv_obs = WebRtcSessionObs::register(
        &hub,
        "srv-whip".into(),
        "live/vp8".into(),
        IceMode::Lite,
        IceRole::Controlled,
        &srv_neg,
        &ips,
        srv_addr.port(),
    );
    let mut srv_engine = WebRtcPeerEngine::new(
        "srv-whip".into(),
        anchor,
        srv_ice,
        srv_cert.dtls_cert,
        srv_neg,
        (Vec::new(), None),
        srv_obs,
    )
    .unwrap();
    srv_engine.start(t0).unwrap();

    let mut now = t0 + Duration::from_millis(1);
    cli_engine.handle_timeout(now).unwrap();
    for _ in 0..20 {
        now += Duration::from_millis(2);
        while let Some(tx) = cli_engine.pop_transmit() {
            srv_engine
                .handle_packet(now, TransportId::UdpV4, cli_addr, &tx.bytes)
                .unwrap();
        }
        while let Some(tx) = srv_engine.pop_transmit() {
            cli_engine
                .handle_packet(now, TransportId::UdpV4, srv_addr, &tx.bytes)
                .unwrap();
        }
        if cli_engine.is_srtp_ready() && srv_engine.is_srtp_ready() {
            break;
        }
    }
    assert!(cli_engine.can_send_media());

    (cli_engine, now)
}

fn whip_video_frame(layer: Option<&str>) -> MediaFrame {
    MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::VP8,
            FrameType::KeyFrame,
            MediaFrameTimestamp::with_timestamp_ms(33),
        ),
        payload: VideoFrameUnit::Vp8 {
            frame: Bytes::from_static(&[0x10, 0, 0, 0x9D, 1, 0x2A, 0x40, 1, 0xF0, 0]),
        },
    }
    .with_video_layer(layer.map(str::to_owned))
}

fn assert_sent_whip_layers(client: &mut WebRtcClientEngine, expected: &[WhipSimulcastLayerSpec]) {
    let id = client.negotiated().extmap.rtp_stream_id.unwrap();
    let mut sent = std::iter::from_fn(|| client.pop_transmit()).filter_map(|tx| tx.history);
    for layer in expected {
        let packet = sent.next().expect("missing WHIP RTP packet");
        assert_eq!(packet.header.ssrc, layer.ssrc);
        assert_eq!(
            packet.header.get_extension_payload(id).as_deref(),
            Some(layer.rid.as_bytes())
        );
    }
    assert!(sent.next().is_none());
}

#[test]
fn whip_simulcast_publishes_only_answered_layers() {
    use webrtc_proto::negotiate::MAX_SIMULCAST_LAYERS;

    let layers: Vec<_> = (0..=MAX_SIMULCAST_LAYERS)
        .map(|i| {
            let ssrc = 1000 + i as u32 * 10;
            WhipSimulcastLayerSpec::new(format!("r{i}"), ssrc, Some(ssrc + 1))
        })
        .collect();
    let (mut client, now) = connect_whip(&layers, str::to_owned);
    let video = client.negotiated().video.as_ref().unwrap();
    assert_eq!(video.simulcast_layers.len(), MAX_SIMULCAST_LAYERS);
    assert_eq!(video.rids.len(), MAX_SIMULCAST_LAYERS);
    assert_eq!(
        video.simulcast.as_ref().unwrap().send.len(),
        MAX_SIMULCAST_LAYERS
    );
    let rejected = layers.last().unwrap();
    assert!(!client.mux_engine.has_track(rejected.ssrc));
    assert!(!client.mux_engine.has_track(rejected.rtx_ssrc.unwrap()));
    for rid in [Some(rejected.rid.as_str()), Some("unknown"), None] {
        client.push_media_frame(now, whip_video_frame(rid)).unwrap();
        assert_eq!(client.frames_published(), 0);
        assert!(!client.has_pending_media());
    }
    assert!(!std::iter::from_fn(|| client.pop_transmit()).any(|tx| tx.is_media));
    for accepted in &layers[..MAX_SIMULCAST_LAYERS] {
        assert!(client.mux_engine.has_track(accepted.ssrc));
        assert!(client.mux_engine.has_track(accepted.rtx_ssrc.unwrap()));
        client
            .push_media_frame(now, whip_video_frame(Some(&accepted.rid)))
            .unwrap();
    }
    assert_eq!(client.frames_published(), MAX_SIMULCAST_LAYERS as u64);
    assert_sent_whip_layers(&mut client, &layers[..MAX_SIMULCAST_LAYERS]);
}

#[test]
fn whip_simulcast_single_accepted_rid_keeps_its_source_and_repair_track() {
    let layers = [
        WhipSimulcastLayerSpec::new("low", 11, Some(12)),
        WhipSimulcastLayerSpec::new("high", 21, Some(22)),
    ];
    for pause_first in [false, true] {
        let (mut client, now) = connect_whip(&layers, |sdp| {
            if pause_first {
                sdp.replace("a=simulcast:recv low;high", "a=simulcast:recv ~low;high")
            } else {
                sdp.replace("a=rid:low recv\r\n", "")
                    .replace("a=simulcast:recv low;high", "a=simulcast:recv high")
            }
        });
        let video = client.negotiated().video.as_ref().unwrap();
        assert_eq!(video.ssrc, 21);
        assert_eq!(video.rtx.unwrap().ssrc, 22);
        assert!(!client.mux_engine.has_track(11) && !client.mux_engine.has_track(12));
        assert!(client.mux_engine.has_track(21) && client.mux_engine.has_track(22));
        let ClientMedia::Publish(tx) = &client.media else {
            unreachable!()
        };
        assert_eq!(tx.layers.len(), 1);
        assert_eq!(tx.rid(21), Some("high"));
        for rid in [Some("low"), Some("other"), None] {
            client.push_media_frame(now, whip_video_frame(rid)).unwrap();
        }
        assert_eq!(client.frames_published(), 0);
        client
            .push_media_frame(now, whip_video_frame(Some("high")))
            .unwrap();
        assert_eq!(client.frames_published(), 1);
        assert_sent_whip_layers(&mut client, &layers[1..]);
    }
}

#[test]
fn whip_single_unlabelled_track_can_publish_a_locally_labelled_source() {
    let (mut client, now) = connect_whip(&[], str::to_owned);
    client
        .push_media_frame(now, whip_video_frame(Some("local")))
        .unwrap();
    assert_eq!(client.frames_published(), 1);
}

#[test]
fn whip_frames_published_excludes_config_unnegotiated_and_unfinished_batches() {
    use codec_common::{
        audio::{
            AudioCodecCommon, AudioConfig, AudioFormat, AudioFrameInfo, ChannelLayout, OpusConfig,
            SampleFormat, SampleRate,
        },
        video::{VideoConfig, Vp8VideoConfig},
    };
    use media_core::StreamMetadata;

    let (mut cli_engine, mut now) = connect_whip(&[], str::to_owned);
    // Metadata, AudioConfig, VideoConfig, and unnegotiated Audio frames do not increment frames_published.
    for ignored in [
        MediaFrame::Metadata {
            timestamp_nano: 0,
            metadata: Box::new(StreamMetadata::default()),
        },
        MediaFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format: AudioFormat {
                sample_rate: SampleRate::Hz48000,
                sample_format: SampleFormat::S16,
                channels: ChannelLayout::Stereo,
            },
            config: Box::new(AudioConfig::Opus(OpusConfig::default())),
        },
        MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::Vp8(Vp8VideoConfig::default())),
            layer_id: None,
        },
        MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::OPUS,
                FrameType::CodedFrames,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                20_000_000,
            ),
            payload: Bytes::from_static(&[0xfc, 0xff, 0xfe]),
        },
    ] {
        cli_engine.push_media_frame(now, ignored).unwrap();
    }
    assert_eq!(cli_engine.frames_published(), 0);

    // Multi-batch keyframe (> 64 KiB) only counts once the final RTP batch completes.
    let mut raw_vp8 = vec![0x10, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x01, 0xF0, 0x00];
    raw_vp8.resize(100_000, 0x42);
    let large_kf = MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::VP8,
            FrameType::KeyFrame,
            MediaFrameTimestamp::with_timestamp_ms(33),
        ),
        payload: VideoFrameUnit::Vp8 {
            frame: Bytes::from(raw_vp8),
        },
    };
    cli_engine.push_media_frame(now, large_kf).unwrap();
    assert!(cli_engine.has_pending_media());
    assert_eq!(cli_engine.frames_published(), 0);
    while cli_engine.has_pending_media() {
        now += Duration::from_millis(1);
        cli_engine.advance_media(now).unwrap();
    }
    assert_eq!(cli_engine.frames_published(), 1);
}
