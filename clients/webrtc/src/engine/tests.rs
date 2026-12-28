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
        NegotiateParams, OfferExtensions, SessionRole, WhepClientOfferParams, WhepMsidConfig,
        WhipClientOfferParams, WhipSimulcastLayerSpec, apply_client_offer_answer,
        build_client_local_candidates, build_whep_client_offer_with_extensions,
        build_whip_client_offer, negotiate_sdp,
    },
    transport::TransportId,
    types::IceMode,
};
use webrtc_server::{
    engine::{WebRtcPeerEngine, WebRtcPeerEvent},
    obs::WebRtcSessionObs,
};

use super::{WebRtcClientEngine, WebRtcClientEvent, tracks::ClientMedia};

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
    connect_whep_with_options(mtu, enable_trickle, true, OfferExtensions::default(), tap)
}

fn connect_whep_with_options<T: WireTap>(
    mtu: usize,
    enable_trickle: bool,
    rtcp_rsize: bool,
    extensions: OfferExtensions,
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

    let mut cli_neg = build_whep_client_offer_with_extensions(
        WhepClientOfferParams {
            local_ufrag: cli_ice.local_ufrag(),
            local_pwd: cli_ice.local_pwd(),
            cert_fingerprint: &cli_cert.sha256_fingerprint,
            local_candidates: &cli_cands,
            want_video: true,
            want_audio: extensions.audio_red,
            preferred_video_codec: Some(RtpVideoCodec::Vp8),
            enable_trickle,
        },
        extensions,
    )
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
        has_audio: extensions.audio_red,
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

fn decrypted_rtp(
    src_addr: SocketAddr,
    packet: &rtp_formats::packet::RtpTrivialPacket,
) -> webrtc_proto::peer::ReceivedMedia {
    use wire_codec::WireEncode;

    let raw = packet.encode_to_bytes().unwrap();
    webrtc_proto::peer::ReceivedMedia {
        transport_id: TransportId::UdpV4,
        src_addr,
        raw_len: raw.len(),
        is_rtcp: false,
        plaintext: Ok(raw.to_vec()),
    }
}

#[test]
fn whep_separates_rtx_decapsulation_admission_and_frame_contributors() {
    use client_utils::tap::{TapDir, TapRtpAdmission, TapRtxSkip, TapTransportKind};
    use rtp_formats::{
        codec::rtx::wrap_rtx_packet, header::RtpHeaderBuilder, packet::RtpTrivialPacket,
    };

    let tap = MemoryTap::new();
    let WhepPair {
        mut cli_engine,
        srv_addr,
        now,
        ..
    } = connect_whep(1200, true, tap.clone());
    let video = cli_engine.negotiated().video.as_ref().unwrap();
    let (local, ssrc, pt) = (
        video.ssrc,
        video.remote_ssrc.expect("negotiated video source"),
        video.payload_type,
    );
    let rtx = video.rtx.unwrap();
    let packet = |seq, timestamp, marker, payload: &[u8]| {
        let header = RtpHeaderBuilder::new(pt.try_into().unwrap())
            .ssrc(ssrc)
            .sequence_number(seq)
            .timestamp(timestamp)
            .marker(marker)
            .build();
        RtpTrivialPacket::new(header, Bytes::copy_from_slice(payload))
    };
    let repair = |packet: &RtpTrivialPacket, seq| {
        wrap_rtx_packet(
            packet,
            rtx.payload_type.try_into().unwrap(),
            rtx.remote_ssrc.unwrap_or_else(|| ssrc.wrapping_add(1)),
            seq,
        )
    };
    // Exercise the actual decrypted ingress, including the remote SSRC's
    // loss detector, PT-based RTX routing and the session's unit allocator.
    let feed = |engine: &mut WebRtcClientEngine<MemoryTap>, now, packet: RtpTrivialPacket| {
        engine
            .handle_media(now, decrypted_rtp(srv_addr, &packet))
            .unwrap();
    };
    // One valid VP8 keyframe in three fragments. A duplicate of 12 is
    // decapsulated before the true repair of 11, and another 11 arrives late.
    let first = packet(10, 100, false, &[0x10, 0x10, 0, 0, 0x9d, 1, 0x2a]);
    let middle = packet(11, 100, false, &[0, 0x40, 1, 0xf0, 0]);
    let end = packet(12, 100, true, &[0, 0x42, 0x42, 0x42, 0x42]);
    for pkt in [
        first,
        end.clone(),
        repair(&end, 50),
        repair(&middle, 51),
        repair(&middle, 52),
    ] {
        feed(&mut cli_engine, now, pkt);
    }

    // Time out 13. The loss detector can still mark its later RTX repaired
    // while the ordered stream has already released 14.
    let single = [0x10, 0x10, 0, 0, 0x9d, 1, 0x2a, 0x40, 1, 0xf0, 0, 0x42];
    feed(&mut cli_engine, now, packet(14, 200, true, &single));
    let deadline = cli_engine.media_deadline().expect("gap watchdog");
    cli_engine.poll_watchdogs(deadline).unwrap();
    let late = repair(&packet(13, 200, true, &single), 53);
    feed(&mut cli_engine, deadline, late);
    // 15 passes the reorder window, but a VP8 continuation without a start
    // never contributes to 16, even when the timestamp is reused.
    let orphan = repair(&packet(15, 300, true, &[0, 0x42]), 54);
    feed(&mut cli_engine, deadline, orphan);
    feed(&mut cli_engine, deadline, packet(16, 300, true, &single));
    // An OSN without a media body is an RTX probe. One byte cannot hold the OSN.
    for (seq, payload) in [(55, &[0, 11][..]), (56, &[0x42][..])] {
        let mut skipped = repair(&middle, seq);
        skipped.payload = Bytes::copy_from_slice(payload);
        feed(&mut cli_engine, deadline, skipped);
    }

    let events = tap.snapshot();
    let inputs = events
        .iter()
        .filter_map(|(_, event)| match event {
            TapEvent::TransportUnit {
                id,
                direction: TapDir::Rx,
                kind: TapTransportKind::Rtp { .. },
                ..
            } => Some(*id),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(inputs.len(), 11);
    let arrival = |unit: &TapUnitId| {
        inputs
            .iter()
            .position(|id| id == unit)
            .expect("observed datagram")
    };
    let mut gaps = Vec::new();
    let mut recovered = Vec::new();
    let mut skipped = Vec::new();
    let mut admissions = Vec::new();
    let mut contributors = Vec::new();
    for (_, event) in &events {
        match event {
            TapEvent::Qos(TapQosEvent::SequenceGap {
                source,
                expected_seq,
                actual_seq,
            }) => {
                gaps.push((arrival(&source.unit), *expected_seq, *actual_seq));
            }
            TapEvent::Qos(TapQosEvent::RtxRecovered {
                source,
                recovered_seq,
                repaired_gap,
                ..
            }) => {
                recovered.push((arrival(&source.unit), *recovered_seq, *repaired_gap));
            }
            TapEvent::Qos(TapQosEvent::RtxSkipped { source, reason, .. }) => {
                skipped.push((arrival(&source.unit), *reason));
            }
            TapEvent::Qos(TapQosEvent::RtpAdmission {
                source,
                seq,
                decision,
            }) => {
                assert_eq!(source.media_ssrc, Some(ssrc));
                assert_eq!(source.track_key, u64::from(local));
                assert_eq!(source.generation, Some(inputs[0]));
                admissions.push((arrival(&source.unit), *seq, *decision));
            }
            TapEvent::Qos(TapQosEvent::FrameLineage {
                units,
                missing_fragments,
                is_keyframe: true,
                ..
            }) => {
                assert_eq!(*missing_fragments, 0);
                contributors.push(units.iter().map(arrival).collect::<Vec<_>>());
            }
            _ => {}
        }
    }
    assert_eq!(gaps, [(1, 11, 12), (5, 13, 14)]);
    assert_eq!(
        recovered,
        [
            (2, 12, false),
            (3, 11, true),
            (4, 11, false),
            (6, 13, true),
            (7, 15, false)
        ]
    );
    assert_eq!(
        skipped,
        [(9, TapRtxSkip::PaddingProbe), (10, TapRtxSkip::Malformed)]
    );
    use TapRtpAdmission::{Accepted, AlreadyBuffered, BehindWindow};
    assert_eq!(
        admissions,
        [
            (0, 10, Accepted),
            (1, 12, Accepted),
            (2, 12, AlreadyBuffered),
            (3, 11, Accepted),
            (4, 11, BehindWindow),
            (5, 14, Accepted),
            (6, 13, BehindWindow),
            (7, 15, Accepted),
            (8, 16, Accepted),
        ]
    );
    assert_eq!(contributors, [vec![0, 3, 1], vec![5], vec![8]]);

    // The repaired OSN starts a new window despite having the same SSRC.
    // Both decisions must point at this RTX input, not the preceding window.
    let jump = repair(&packet(3000, 400, true, &single), 57);
    feed(&mut cli_engine, deadline, jump);
    let events = tap.snapshot();
    let mut decisions = events
        .iter()
        .filter_map(|(_, event)| match event {
            TapEvent::Qos(qos) => Some(qos),
            _ => None,
        })
        .skip_while(|event| !matches!(event, TapQosEvent::RtxRecovered { rtx_seq: 57, .. }));
    let Some(TapQosEvent::RtxRecovered {
        source,
        recovered_seq: 3000,
        ..
    }) = decisions.next()
    else {
        panic!("missing RTX recovery");
    };
    assert_ne!(source.unit, inputs[0]);
    assert_eq!(source.generation, Some(source.unit));
    assert!(matches!(
        decisions.next(),
        Some(TapQosEvent::RtpAdmission {
            source: admitted,
            seq: 3000,
            decision: TapRtpAdmission::Resynchronized,
        }) if admitted == source
    ));
}

#[test]
fn whep_audio_red_attributes_both_blocks_to_one_received_datagram() {
    use client_utils::tap::{TapDir, TapRtpAdmission, TapTransportKind};
    use rtp_formats::{header::RtpHeaderBuilder, packet::RtpTrivialPacket};
    use rtp_session::fec::AudioRedSender;

    let tap = MemoryTap::new();
    let WhepPair {
        mut cli_engine,
        srv_addr,
        now,
        ..
    } = connect_whep_with_options(
        1200,
        true,
        true,
        OfferExtensions {
            audio_red: true,
            ..Default::default()
        },
        tap.clone(),
    );
    let audio = cli_engine.negotiated().audio.as_ref().unwrap();
    let ssrc = audio.remote_ssrc.expect("negotiated audio source");
    let pt = audio.payload_type;
    let red_pt = cli_engine.negotiated().audio_fec.unwrap().red_pt;
    let packet = |seq: u16| {
        let header = RtpHeaderBuilder::new(pt.try_into().unwrap())
            .ssrc(ssrc)
            .sequence_number(seq)
            .timestamp(u32::from(seq) * 960)
            .build();
        RtpTrivialPacket::new(header, Bytes::from_static(&[0xf8, 0, 0xfe]))
    };
    let mut sender = AudioRedSender::new(red_pt.try_into().unwrap(), 1200, 1);
    // Lose the first datagram. Only the next one carries both Opus frames.
    let _lost = sender.wrap(&packet(10)).unwrap();
    let red = sender.wrap(&packet(11)).unwrap();
    for received in [red, packet(12)] {
        cli_engine
            .handle_media(now, decrypted_rtp(srv_addr, &received))
            .unwrap();
    }
    let mut inputs = Vec::new();
    let mut admissions = Vec::new();
    let mut lineage = Vec::new();
    for (_, event) in tap.snapshot() {
        match event {
            TapEvent::TransportUnit {
                id,
                direction: TapDir::Rx,
                kind:
                    TapTransportKind::Rtp {
                        seq, payload_type, ..
                    },
                ..
            } => inputs.push((id, seq, payload_type)),
            TapEvent::Qos(TapQosEvent::RtpAdmission {
                source,
                seq,
                decision,
            }) => {
                assert_eq!(decision, TapRtpAdmission::Accepted);
                assert_eq!(source.media_ssrc, Some(ssrc));
                assert_eq!(source.generation, Some(inputs[0].0));
                admissions.push((source.unit, seq));
            }
            TapEvent::Qos(TapQosEvent::FrameLineage {
                frame_seq, units, ..
            }) => {
                lineage.push((frame_seq, units.to_vec()));
            }
            _ => {}
        }
    }
    assert_eq!(inputs.len(), 2);
    let (red, direct) = (inputs[0].0, inputs[1].0);
    assert_ne!(red, direct);
    assert_eq!(inputs, [(red, 11, red_pt), (direct, 12, pt)]);
    assert_eq!(admissions, [(red, 10), (red, 11), (direct, 12)]);
    let frames = std::iter::from_fn(|| cli_engine.pop_event())
        .filter_map(|event| match event {
            WebRtcClientEvent::MediaFrame(frame) => Some(frame),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(frames.len(), 4);
    assert!(matches!(frames[0].frame, MediaFrame::AudioConfig { .. }));
    assert!(
        frames[1..]
            .iter()
            .all(|frame| matches!(frame.frame, MediaFrame::Audio { .. }))
    );
    assert_eq!(
        lineage,
        [
            (frames[0].frame_seq, vec![]),
            (frames[1].frame_seq, vec![red]),
            (frames[2].frame_seq, vec![red]),
            (frames[3].frame_seq, vec![direct]),
        ]
    );
}

#[test]
fn rtp_receive_untagged_repair_and_failed_ingest_do_not_create_false_links() {
    use client_utils::{rtp::RtpReceiveTap, tap::TapRtpAdmission};
    use rtp_adapter::engine::RtpIngestTrackEngine;
    use rtp_formats::{
        header::RtpHeaderBuilder,
        packet::{RtpTrivialPacket, sequencer::PacketOrigins},
    };
    use sdp_formats::{attributes::rtpmap::RtpMap, session::SDPMediaType};

    let now = Instant::now();
    let mut ingest = RtpIngestTrackEngine::from_sdp(
        SDPMediaType::Audio,
        &RtpMap {
            payload_type: 111,
            encoding_name: "opus".into(),
            clock_rate: 48_000,
            encoding_params: Some(2),
        },
        None,
        64,
        Duration::from_millis(100),
    )
    .unwrap();
    let mut lineage = RtpReceiveTap::new(7);
    let mut tap = MemoryTap::new();
    let packet = |seq| {
        let header = RtpHeaderBuilder::new(111.try_into().unwrap())
            .ssrc(1)
            .sequence_number(seq)
            .timestamp(u32::from(seq) * 960)
            .marker(true)
            .build();
        RtpTrivialPacket::new(header, Bytes::from_static(&[0xf8, 0, 0xfe]))
    };
    let mut push = |unit: Option<u64>, packet| {
        lineage.push_rtp(now, unit.map(TapUnitId), packet, &mut ingest, &mut tap)
    };
    push(Some(70), packet(10)).unwrap();
    let mut repaired = packet(11);
    repaired.header.origins = PacketOrigins::single(70);
    let anonymous = push(None, repaired).unwrap();
    assert_eq!(anonymous.frames.len(), 1);
    assert!(anonymous.frames[0].origins.units().is_empty());
    let accepted = push(Some(71), packet(12)).unwrap();
    assert_eq!(accepted.frames[0].origins.units(), &[71]);

    // A packet larger than the reorder byte budget never enters the window.
    let mut oversized = packet(13);
    oversized.payload = vec![0; 8 * 1024 * 1024].into();
    assert!(push(Some(72), oversized).is_err());
    assert!(push(Some(73), packet(14)).unwrap().frames.is_empty());
    let events = tap.snapshot();
    let gaps = events
        .iter()
        .filter_map(|(_, event)| match event {
            TapEvent::Qos(TapQosEvent::SequenceGap {
                source,
                expected_seq,
                actual_seq,
            }) => Some((source.unit.0, *expected_seq, *actual_seq)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(gaps, [(73, 13, 14)]);
    assert!(events.iter().any(|(_, event)| matches!(
        event,
        TapEvent::Qos(TapQosEvent::RtpAdmission {
            source,
            seq: 13,
            decision: TapRtpAdmission::IngestFailed,
        }) if source.unit == TapUnitId(72) && source.generation == Some(TapUnitId(70))
    )));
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
    } = connect_whep_with_options(
        1200,
        false,
        false,
        OfferExtensions::default(),
        MemoryTap::new(),
    );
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
