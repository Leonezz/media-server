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
use rtp_formats::{
    header::{PayloadType, RtpHeaderBuilder},
    packet::RtpTrivialPacket,
    payload_types::RtpVideoCodec,
};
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

use super::{
    RtpGapSummary, RtpSequenceGap, WebRtcClientEngine, WebRtcClientEvent, tracks::ClientMedia,
};

#[test]
fn selected_ice_pair_does_not_forward_addresses_or_unknown_sdp_tokens() {
    use webrtc_formats::sdp_extension::rfc8445::CandidateType;
    use webrtc_proto::ice::SelectedPair;

    let pair = super::SelectedIcePair::from(&SelectedPair {
        transport_id: TransportId::Tcp(42),
        peer_addr: "[2001:db8::5]:8123".parse().unwrap(),
        local_type: CandidateType::Host,
        remote_type: CandidateType::Unknown("PRIVATE_CANDIDATE".into()),
        nominated: true,
    });
    assert_eq!((pair.family, pair.transport), ("ipv6", "tcp"));
    assert_eq!((pair.local_type, pair.remote_type), ("host", "unknown"));
    let rendered = format!("{pair:?}");
    for forbidden in ["2001:db8", "8123", "PRIVATE_CANDIDATE"] {
        assert!(!rendered.contains(forbidden));
    }
}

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
    connect_whep_with_options(
        mtu,
        enable_trickle,
        true,
        false,
        RtpVideoCodec::Vp8,
        OfferExtensions::default(),
        tap,
    )
}

fn connect_whep_av<T: WireTap>(tap: T) -> WhepPair<T> {
    connect_whep_with_options(
        1200,
        false,
        true,
        true,
        RtpVideoCodec::Vp8,
        OfferExtensions::default(),
        tap,
    )
}

fn connect_whep_with_options<T: WireTap>(
    mtu: usize,
    enable_trickle: bool,
    rtcp_rsize: bool,
    audio: bool,
    video_codec: RtpVideoCodec,
    extensions: OfferExtensions<'_>,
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
            want_audio: audio,
            preferred_video_codec: Some(video_codec),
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
        has_audio: audio,
        whep_msid: WhepMsidConfig {
            preferred_video_codec: Some(video_codec.into()),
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
fn credential_scope_restart_response_installs_the_media_override() {
    let WhepPair {
        mut cli_engine,
        now,
        ..
    } = connect_whep(1200, true, client_utils::tap::NoopTap);
    let request = cli_engine.prepare_ice_restart(now, None);
    let previous = cli_engine.negotiated().clone();
    let wrong_mid = "m=audio 9 RTP/AVP 0\r\na=mid:unnegotiated\r\n\
        a=ice-ufrag:other\r\na=ice-pwd:unexpectedPassword1234567890\r\n\
        a=candidate:1 1 udp 2130706431 192.0.2.10 51234 typ host\r\n";
    assert!(matches!(
        cli_engine.apply_ice_restart_response(now, wrong_mid),
        Err(crate::errors::WebRtcClientError::InvalidIceRestartFragment(
            _
        ))
    ));
    assert!(cli_engine.negotiated().remote_ufrag == previous.remote_ufrag);
    assert!(cli_engine.negotiated().remote_pwd == previous.remote_pwd);
    assert!(cli_engine.negotiated().remote_candidates == previous.remote_candidates);
    let fragment = format!(
        "a=ice-ufrag:defaults\r\na=ice-pwd:sessionPassword1234567890\r\n\
         m=audio 9 RTP/AVP 0\r\na=mid:{}\r\n\
         a=ice-ufrag:answer\r\na=ice-pwd:answerPassword1234567890\r\n",
        request.mid.unwrap()
    );
    cli_engine
        .apply_ice_restart_response(now, &fragment)
        .unwrap();
    let active = cli_engine.ice().remote_credentials().unwrap();
    assert!(active.ufrag == "answer" && active.pwd == "answerPassword1234567890");
    assert!(cli_engine.negotiated().remote_ufrag == active.ufrag);
    assert!(cli_engine.negotiated().remote_pwd == active.pwd);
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
fn whep_reports_only_installed_receivers_and_never_reuses_a_rebuilt_binding() {
    use client_utils::tap::{TapRtpCodec, TapRtpMapSource};

    let tap = MemoryTap::new();
    let WhepPair {
        cli_engine, now, ..
    } = connect_whep_av(tap.clone());
    let negotiated = cli_engine.negotiated();
    let video = negotiated.video.as_ref().unwrap();
    let audio = negotiated.audio.as_ref().unwrap();
    let configs = || {
        tap.snapshot()
            .into_iter()
            .filter_map(|(_, event)| match event {
                TapEvent::Qos(TapQosEvent::RtpTrackConfigured(config)) => Some(config),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    let first = configs();
    let [v, a] = first.as_slice() else {
        panic!("expected one binding per receiver")
    };
    assert_eq!(v.negotiation, a.negotiation);
    assert_ne!(v.track_key, a.track_key);
    assert_eq!(v.track_key, u64::from(video.ssrc));
    assert_eq!(a.track_key, u64::from(audio.ssrc));
    assert_eq!(v.media_index, video.remote_source.unwrap().media_index);
    assert_eq!(a.media_index, audio.remote_source.unwrap().media_index);
    assert_eq!(v.codec, TapRtpCodec::Video(video.codec.as_sdp_name()));
    assert_eq!(a.codec, TapRtpCodec::Audio(audio.codec.as_sdp_name()));
    assert!(!v.initial_config);
    assert!(a.initial_config);
    assert!(a.rtx.is_none());
    let rtx = v.rtx.unwrap();
    let repair = video.rtx.unwrap();
    let remote = repair.remote_source.unwrap();
    assert_eq!(rtx.apt, remote.apt);
    assert_eq!(rtx.apt, v.primary.payload_type);
    assert_eq!(rtx.rtx_time_ms, repair.rtx_time_ms);
    assert_eq!(rtx.payload.payload_type, repair.payload_type);
    assert_eq!(rtx.payload.format_index, remote.payload.format_index);
    assert!(matches!(rtx.payload.rtpmap, TapRtpMapSource::Attribute(_)));
    assert_eq!(rtx.payload.fmtp_index, remote.payload.fmtp_index);
    assert!(rtx.payload.fmtp_index.is_some());

    let rebuild = |session| {
        WebRtcClientEngine::new(
            now,
            ClockAnchor::new(now, UNIX_EPOCH),
            IceAgent::new(now, IceAgentConfig::default()),
            WebRtcCertificate::generate().unwrap(),
            session,
            1200,
            tap.clone(),
        )
    };
    // The video reader has been prepared when the second mapping fails.
    let mut bad = negotiated.clone();
    bad.audio.as_mut().unwrap().clock_rate = 0;
    assert!(rebuild(bad).is_err());
    assert_eq!(configs(), first);
    let _rebuilt = rebuild(negotiated.clone()).unwrap();
    let all = configs();
    assert_eq!(all.len(), 4);
    for (old, new) in first.iter().zip(&all[2..]) {
        assert_ne!(old.negotiation, new.negotiation);
        assert_eq!(old.track_key, new.track_key);
        assert_eq!(old.primary, new.primary);
    }
}

#[test]
fn sans_io_whep_client_engine_rtx_recovery_frame_lineage_and_keylog_gating() {
    let capture = MemoryTap::new();
    let mut next_unit = 0;
    let mut next_frame = 0;
    for export_keylog in [false, true] {
        let tap = capture.clone().with_keylog(export_keylog);
        let start = tap.len();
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
        assert_eq!(cli_engine.video_rtp_gaps, RtpGapSummary::default());
        assert_eq!(cli_engine.rtp_sequence_gaps(), 0);

        // Verify WireTap telemetry: keylog gating, RtxRecovered, SequenceGap, and 3-unit FrameLineage!
        // Rebuilding the engine changes the negotiation but this capture
        // must retain unambiguous packet and frame identities across both.
        let events = &tap.snapshot()[start..];
        for (_, event) in events {
            match event {
                TapEvent::TransportUnit { id, .. } => {
                    assert_eq!(id.0, next_unit);
                    next_unit += 1;
                }
                TapEvent::Qos(TapQosEvent::FrameLineage { frame_seq, .. }) => {
                    assert_eq!(*frame_seq, next_frame);
                    next_frame += 1;
                }
                _ => {}
            }
        }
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
        let config = events
            .iter()
            .find_map(|(_, event)| match event {
                TapEvent::Qos(TapQosEvent::RtpTrackConfigured(config)) => Some(config),
                _ => None,
            })
            .unwrap();
        assert!(events.iter().any(|(_, ev)| matches!(
            ev,
            TapEvent::Qos(TapQosEvent::RtxRecovered { source, .. })
                if source.negotiation == Some(config.negotiation) && source.track_key == config.track_key
        )));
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

fn playout_video(pts: u64) -> MediaFrame {
    MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::VP8,
            FrameType::KeyFrame,
            MediaFrameTimestamp::with_timestamp_ms(pts),
        ),
        payload: VideoFrameUnit::Vp8 {
            frame: Bytes::from_static(&[0x10, 0, 0, 0x9d, 0x01, 0x2a, 0x40, 0x01, 0xf0, 0x00]),
        },
    }
}

fn playout_audio(pts: u64) -> MediaFrame {
    use codec_common::audio::{
        AudioCodecCommon, AudioFrameInfo, ChannelLayout, SampleFormat, SampleRate,
    };
    MediaFrame::Audio {
        frame_info: AudioFrameInfo::new(
            AudioCodecCommon::OPUS,
            FrameType::CodedFrames,
            SampleRate::Hz48000,
            SampleFormat::S16,
            ChannelLayout::Stereo,
            pts * 1_000_000,
        ),
        payload: Bytes::from_static(&[0xfc, 0xff, 0xfe]),
    }
}

#[test]
fn whep_close_notify_drains_both_reorder_windows_before_playout_and_closed() {
    use client_utils::sink::{RtpSync, RtpSyncFallback};
    use webrtc_proto::peer::CloseReason;

    for reason in [CloseReason::CloseNotify, CloseReason::ConsentExpired] {
        let WhepPair {
            mut cli_engine,
            mut srv_engine,
            srv_addr,
            mut now,
            ..
        } = connect_whep_av(client_utils::tap::NoopTap);

        // Without sender reports the first AUs are still in playout. Drop the
        // middle packet of each track so its complete last AU waits for a gap.
        for ms in [0, 20, 40] {
            now += Duration::from_millis(20);
            for frame in [playout_video(ms), playout_audio(ms)] {
                srv_engine.push_egress_frame(now, frame).unwrap();
                while let Some(tx) = srv_engine.pop_transmit() {
                    if tx.history.is_some() && ms != 20 {
                        cli_engine
                            .handle_packet(now, TransportId::UdpV4, srv_addr, &tx.bytes)
                            .unwrap();
                    }
                }
            }
        }
        let ClientMedia::Play(rx) = &cli_engine.media else {
            unreachable!()
        };
        for track in [rx.video.as_ref().unwrap(), rx.audio.as_ref().unwrap()] {
            assert!(track.ingest.poll_timeout().unwrap() > now);
        }
        assert_eq!(cli_engine.rtp_sync(), Some(RtpSync::Waiting));
        while let Some(event) = cli_engine.pop_event() {
            assert!(!matches!(event, WebRtcClientEvent::MediaFrame(_)));
        }

        cli_engine.on_transport_closed(now, reason);
        assert_eq!(cli_engine.rtp_sequence_gaps(), 0);
        let mut video = Vec::new();
        let mut audio = Vec::new();
        let mut gaps = Vec::new();
        let mut last_seq = None;
        loop {
            match cli_engine.pop_event().expect("missing terminal event") {
                WebRtcClientEvent::MediaFrame(item) => {
                    assert!(
                        last_seq
                            .replace(item.frame_seq)
                            .is_none_or(|n| n < item.frame_seq)
                    );
                    let pts = item.frame.get_presentation_timestamp_ms();
                    match item.frame {
                        MediaFrame::Video { .. } => video.push(pts),
                        MediaFrame::Audio { .. } => audio.push(pts),
                        _ => {}
                    }
                }
                WebRtcClientEvent::RtpDiscontinuity {
                    video: is_video,
                    cause,
                } => {
                    assert!(matches!(
                        cause,
                        rtp_formats::errors::ReassemblyError::SequenceGap { .. }
                    ));
                    assert_eq!(audio, [0]);
                    assert_eq!(video, if is_video { &[0][..] } else { &[0, 40][..] });
                    gaps.push(is_video);
                }
                WebRtcClientEvent::Closed(actual) => {
                    assert_eq!(actual, reason);
                    break;
                }
                other => panic!("unexpected event {other:?}"),
            }
        }
        assert!(cli_engine.pop_event().is_none());
        assert_eq!(cli_engine.rtp_sequence_gaps(), gaps.len() as u64);
        let expected: &[u64] = if reason == CloseReason::CloseNotify {
            &[0, 40]
        } else {
            &[0]
        };
        assert_eq!(audio, expected);
        assert_eq!(video, expected);
        assert_eq!(
            gaps,
            if reason == CloseReason::CloseNotify {
                &[true, false][..]
            } else {
                &[][..]
            }
        );
        assert_eq!(
            cli_engine.rtp_sync(),
            Some(RtpSync::Fallback {
                reason: if reason == CloseReason::CloseNotify {
                    RtpSyncFallback::SequenceGap
                } else {
                    RtpSyncFallback::End
                }
            })
        );
    }
}

fn vp8_packet(pt: u8, ssrc: u32, seq: u16, timestamp: u32) -> RtpTrivialPacket {
    RtpTrivialPacket::new(
        RtpHeaderBuilder::new(PayloadType::try_from(pt).unwrap())
            .ssrc(ssrc)
            .sequence_number(seq)
            .timestamp(timestamp)
            .marker(true)
            .build(),
        Bytes::from_static(&[0x10, 0x10, 0, 0, 0x9d, 0x01, 0x2a, 0x40, 0x01, 0xf0, 0]),
    )
}

impl<T: WireTap> WebRtcClientEngine<T> {
    /// Give the session driver the real WHEP event sequence at clean EOF,
    /// including every bounded continuation released by the reorder window.
    pub(crate) fn queue_whep_vp8_close(&mut self, now: Instant, seqs: &[u16]) {
        self.events.push_back(WebRtcClientEvent::MediaEstablished);
        let video = self.negotiated.video.as_ref().unwrap();
        let (pt, ssrc) = (video.payload_type, video.remote_ssrc.unwrap_or(42));
        for &seq in seqs {
            let pkt = vp8_packet(pt, ssrc, seq, u32::from(seq) * 1800);
            self.handle_incoming_whep_rtp(now, pkt, false, TapUnitId(u64::from(seq)))
                .unwrap();
        }
        self.on_transport_closed(now, webrtc_proto::peer::CloseReason::CloseNotify);
    }
}

#[test]
fn whep_watchdog_reports_loss_before_recovering_at_the_next_keyframe() {
    use rtp_formats::errors::ReassemblyError;
    let WhepPair {
        mut cli_engine,
        now,
        ..
    } = connect_whep(1200, false, client_utils::tap::NoopTap);
    let video = cli_engine.negotiated.video.as_ref().unwrap();
    let (pt, ssrc) = (video.payload_type, video.remote_ssrc.unwrap());
    let packet = |seq| {
        let mut pkt = vp8_packet(pt, ssrc, seq, u32::from(seq) * 1800);
        if matches!(seq, 12 | 13) {
            pkt.payload = Bytes::from_static(&[0x10, 0x11, 0, 0, 1]);
        }
        pkt
    };
    for seq in [10, 12] {
        cli_engine
            .handle_incoming_whep_rtp(now, packet(seq), false, TapUnitId(u64::from(seq)))
            .unwrap();
    }
    let deadline = cli_engine.media_deadline().unwrap();
    cli_engine
        .poll_watchdogs(deadline - Duration::from_nanos(1))
        .unwrap();
    let mut samples = Vec::new();
    while let Some(event) = cli_engine.pop_event() {
        assert!(!matches!(event, WebRtcClientEvent::RtpDiscontinuity { .. }));
        if let WebRtcClientEvent::MediaFrame(item) = event
            && matches!(item.frame, MediaFrame::Video { .. })
        {
            samples.push(item.frame.get_presentation_timestamp_ms());
        }
    }
    assert_eq!(samples, [0]);
    cli_engine.poll_watchdogs(deadline).unwrap();
    assert_eq!(cli_engine.video_rtp_gaps, RtpGapSummary::default());
    assert!(matches!(
        cli_engine.pop_event(),
        Some(WebRtcClientEvent::RtpDiscontinuity {
            video: true,
            cause: ReassemblyError::SequenceGap {
                expected: 11,
                received: 12
            },
        })
    ));
    assert!(cli_engine.pop_event().is_none());
    // A second poll, a late repair and a duplicate cannot reopen this gap.
    cli_engine.poll_watchdogs(deadline).unwrap();
    for seq in [11, 12, 13, 14] {
        cli_engine
            .handle_incoming_whep_rtp(deadline, packet(seq), false, TapUnitId(u64::from(seq)))
            .unwrap();
    }
    while let Some(event) = cli_engine.pop_event() {
        if let WebRtcClientEvent::MediaFrame(item) = event
            && matches!(item.frame, MediaFrame::Video { .. })
        {
            samples.push(item.frame.get_presentation_timestamp_ms());
        }
    }
    assert_eq!(samples, [0, 80]);
    assert_eq!(cli_engine.rtp_sequence_gaps(), 1);
    assert_eq!(
        cli_engine.video_rtp_gaps,
        RtpGapSummary {
            events: 1,
            last: Some(RtpSequenceGap {
                expected: 11,
                received: 12,
            }),
        }
    );
    assert!(cli_engine.media_deadline().is_none());
}

#[test]
fn whep_padding_cannot_rebind_a_track_or_leave_a_hole_on_the_primary_ssrc() {
    use webrtc_proto::negotiate::{NegotiatedAudioFec, NegotiatedVideoFec};

    let tap = MemoryTap::new();
    let WhepPair {
        mut cli_engine,
        now,
        ..
    } = connect_whep_av(tap.clone());
    cli_engine.negotiated.video_fec = Some(NegotiatedVideoFec::RedUlpFec {
        red_pt: 116,
        ulpfec_pt: 117,
    });
    cli_engine.negotiated.audio_fec = Some(NegotiatedAudioFec { red_pt: 63 });
    for video in [true, false] {
        let (pt, ssrc, red) = if video {
            let v = cli_engine.negotiated.video.as_ref().unwrap();
            (v.payload_type, v.remote_ssrc.unwrap(), 116)
        } else {
            let a = cli_engine.negotiated.audio.as_ref().unwrap();
            (a.payload_type, a.remote_ssrc.unwrap(), 63)
        };
        let primary = |seq, ts| {
            let mut pkt = vp8_packet(pt, ssrc, seq, ts);
            if !video {
                pkt.payload = Bytes::from_static(&[0xfc, 0xff, 0xfe]);
            }
            pkt
        };
        let probe = |pt, source, seq| {
            let mut pkt = vp8_packet(pt, source, seq, 9000);
            pkt.payload = Bytes::new();
            pkt.with_padding(8)
        };
        let foreign = ssrc.wrapping_add(7);
        for pkt in [
            probe(pt, foreign, 1),
            primary(10, 9000),
            probe(pt, foreign, 11),
            probe(red, foreign, 11),
            probe(pt, ssrc, 11),
            probe(red, ssrc, 12),
            primary(13, 10800),
        ] {
            let unit = TapUnitId(u64::from(pkt.header.sequence_number));
            cli_engine
                .handle_incoming_whep_rtp(now, pkt, false, unit)
                .unwrap();
            let track = cli_engine.media.receive_track(video).unwrap();
            assert_eq!(track.remote_ssrc, Some(ssrc));
            assert_ne!(track.ingest.primary_ssrc(), Some(foreign));
        }
        assert!(cli_engine.media_deadline().is_none());
    }
    cli_engine.on_transport_closed(now, webrtc_proto::peer::CloseReason::CloseNotify);
    let mut samples = (0, 0);
    while let Some(ev) = cli_engine.pop_event() {
        if let WebRtcClientEvent::MediaFrame(frame) = ev {
            match frame.frame {
                MediaFrame::Video { .. } => samples.0 += 1,
                MediaFrame::Audio { .. } => samples.1 += 1,
                _ => {}
            }
        }
    }
    assert_eq!(samples, (2, 2));
    assert_eq!(cli_engine.rtp_sequence_gaps(), 0);
    for (_, event) in tap.snapshot() {
        match event {
            TapEvent::Qos(TapQosEvent::SequenceGap { .. }) => panic!("padding reported as loss"),
            TapEvent::Qos(TapQosEvent::FrameLineage {
                units,
                missing_fragments,
                ..
            }) => {
                assert_eq!(missing_fragments, 0);
                assert!(units.iter().all(|unit| matches!(unit.0, 10 | 13)));
            }
            _ => {}
        }
    }
}

fn whep_mid(mut packet: RtpTrivialPacket, mid: &str) -> RtpTrivialPacket {
    use rtp_formats::header::{RtpHeaderExtension, RtpHeaderExtensionEntry};
    packet.header.set_extension(
        RtpHeaderExtension::from_entries(&[RtpHeaderExtensionEntry {
            id: 1,
            payload: Bytes::copy_from_slice(mid.as_bytes()),
        }])
        .unwrap(),
    );
    packet
}

fn receive_whep(
    engine: &mut WebRtcClientEngine<MemoryTap>,
    now: Instant,
    packet: RtpTrivialPacket,
) {
    use wire_codec::WireEncode;
    let wire = packet.encode_to_bytes().unwrap();
    let packet = RtpMuxedEngine::parse_incoming_rtp(&wire).unwrap().unwrap();
    let rtx = engine
        .negotiated
        .video
        .as_ref()
        .and_then(|v| v.rtx)
        .is_some_and(|r| r.payload_type == packet.header.payload_type());
    let unit = TapUnitId(u64::from(packet.header.sequence_number));
    engine
        .handle_incoming_whep_rtp(now, packet, rtx, unit)
        .unwrap();
}

fn audio_red_receiver() -> (WebRtcClientEngine<MemoryTap>, Instant, u8, u32) {
    use webrtc_proto::negotiate::NegotiatedAudioFec;
    let WhepPair {
        mut cli_engine,
        now,
        ..
    } = connect_whep_av(MemoryTap::new());
    cli_engine.negotiated.extmap.mid = Some(1);
    cli_engine.negotiated.audio_fec = Some(NegotiatedAudioFec { red_pt: 63 });
    let a = cli_engine.negotiated.audio.as_ref().unwrap();
    let (pt, ssrc) = (a.payload_type, a.remote_ssrc.unwrap());
    cli_engine.media.receive_track(false).unwrap().fec_rx =
        Some(rtp_session::fec::FecReceiver::new(Some(ssrc)).with_media_pt(pt));
    (cli_engine, now, pt, ssrc)
}

fn opus_sample(pt: u8, source: u32, seq: u16) -> RtpTrivialPacket {
    let mut packet = vp8_packet(pt, source, seq, u32::from(seq) * 960);
    packet.payload = Bytes::from_static(&[0xfc, 0xff, 0xfe]);
    packet
}

fn whep_padding(pt: u8, ssrc: u32, seq: u16) -> RtpTrivialPacket {
    let mut packet = vp8_packet(pt, ssrc, seq, 0);
    packet.payload = Bytes::new();
    packet.with_padding(8)
}

#[test]
fn whep_early_padding_waits_for_media_on_the_announced_track() {
    let tap = MemoryTap::new();
    let WhepPair {
        cli_engine: mut engine,
        now,
        ..
    } = connect_whep_av(tap.clone());
    for video in [true, false] {
        let (pt, ssrc, local) = if video {
            let v = engine.negotiated.video.as_ref().unwrap();
            (v.payload_type, v.remote_ssrc.unwrap(), v.ssrc)
        } else {
            let a = engine.negotiated.audio.as_ref().unwrap();
            (a.payload_type, a.remote_ssrc.unwrap(), a.ssrc)
        };
        let media = |seq| {
            if video {
                vp8_packet(pt, ssrc, seq, u32::from(seq) * 1800)
            } else {
                opus_sample(pt, ssrc, seq)
            }
        };
        for seq in [90, 11, 11] {
            receive_whep(&mut engine, now, whep_padding(pt, ssrc, seq));
        }
        let track = engine.media.receive_track(video).unwrap();
        assert_eq!(track.ingest.primary_ssrc(), None);
        assert_eq!(engine.media_deadline(), None);
        receive_whep(&mut engine, now, media(10));
        assert_eq!(engine.media_deadline(), None);
        assert!(!engine.mux_engine.has_pending_loss(ssrc));
        receive_whep(&mut engine, now, media(12));
        assert_eq!(engine.media_deadline(), None);
        assert!(!engine.mux_engine.has_pending_loss(ssrc));
        let rr = engine
            .mux_engine
            .inspect_inbound_track(local, Some(ssrc), now)
            .unwrap();
        assert_eq!(
            (rr.extended_max_seq, rr.packets_rx, rr.cumulative_lost),
            (12, 2, 0)
        );
        assert_eq!((rr.rtx_repaired_pkts, rr.fec_repaired_pkts), (0, 0));
    }
    engine.on_transport_closed(now, webrtc_proto::peer::CloseReason::CloseNotify);
    let mut samples = (0, 0);
    while let Some(event) = engine.pop_event() {
        if let WebRtcClientEvent::MediaFrame(item) = event {
            match item.frame {
                MediaFrame::Video { .. } => samples.0 += 1,
                MediaFrame::Audio { .. } => samples.1 += 1,
                _ => {}
            }
        }
    }
    assert_eq!(samples, (2, 2));
    assert_eq!(engine.rtp_sequence_gaps(), 0);
    for (_, event) in tap.snapshot() {
        match event {
            TapEvent::Qos(TapQosEvent::SequenceGap { .. }) => panic!("padding reported as loss"),
            TapEvent::Qos(TapQosEvent::FrameLineage {
                units,
                missing_fragments,
                ..
            }) => {
                assert_eq!(missing_fragments, 0);
                assert!(units.iter().all(|unit| matches!(unit.0, 10 | 12)));
            }
            _ => {}
        }
    }
}

#[test]
fn whep_early_padding_can_be_confirmed_by_padding_without_resetting_the_window() {
    let (mut engine, now, _, _) = audio_red_receiver();
    let video = engine.negotiated.video.as_ref().unwrap();
    let (pt, ssrc) = (video.payload_type, video.remote_ssrc.unwrap());
    let media = |seq| vp8_packet(pt, ssrc, seq, u32::from(seq) * 1800);
    for packet in [
        whep_padding(pt, ssrc, 11),
        media(10),
        whep_padding(pt, ssrc, 12),
    ] {
        receive_whep(&mut engine, now, packet);
    }
    assert_eq!(engine.media_deadline(), None);
    assert!(!engine.mux_engine.has_pending_loss(ssrc));
    receive_whep(&mut engine, now, media(14));
    let deadline = engine.media_deadline().unwrap();
    engine.poll_watchdogs(deadline).unwrap();
    while engine.pop_event().is_some() {}
    assert_eq!(engine.rtp_sequence_gaps(), 1);
    for seq in [13, 30_000, 50_000] {
        receive_whep(&mut engine, deadline, whep_padding(pt, ssrc, seq));
    }
    assert!(!engine.mux_engine.has_pending_loss(ssrc));
    receive_whep(&mut engine, deadline, media(15));
    assert_eq!(engine.media_deadline(), None);
    while engine.pop_event().is_some() {}
    assert_eq!(engine.rtp_sequence_gaps(), 1);
}

#[test]
fn whep_early_padding_rejects_expired_and_misrouted_probes() {
    let (mut engine, start, pt, source) = audio_red_receiver();
    let stale = whep_padding(pt, source, 11);
    receive_whep(&mut engine, start, stale.clone());
    receive_whep(&mut engine, start + Duration::from_millis(100), stale);
    let now = start + Duration::from_millis(120);
    for packet in [
        whep_mid(whep_padding(pt, source, 12), "foreign"),
        whep_padding(127, source, 13),
        whep_padding(pt, source.wrapping_add(1), 14),
        whep_padding(pt, source, 15),
        opus_sample(pt, source, 10),
        opus_sample(pt, source, 16),
    ] {
        receive_whep(&mut engine, now, packet);
    }
    let ingest = &engine.media.receive_track(false).unwrap().ingest;
    for seq in 11..=14 {
        assert!(
            ingest.is_missing_sequence(seq),
            "real hole {seq} suppressed"
        );
    }
    assert!(!ingest.is_missing_sequence(15));
    assert!(engine.media_deadline().is_some());
}

#[test]
fn whep_rr_counts_late_original_opus_after_red_once_per_wire_packet() {
    use rtp_formats::codec::red::wrap_red_packet;

    let (mut engine, now, pt, source) = audio_red_receiver();
    let local = engine.negotiated.audio.as_ref().unwrap().ssrc;
    let opus = |seq| opus_sample(pt, source, seq);
    let red_pt = 63u8.try_into().unwrap();
    let red = wrap_red_packet(&opus(13), red_pt, &[(pt, 960, &opus(12).payload)]).unwrap();
    let late = wrap_red_packet(&opus(12), red_pt, &[]).unwrap();
    let bytes = (opus(11).encoded_len() + red.encoded_len()) as u64;
    let rr = |engine: &WebRtcClientEngine<MemoryTap>| {
        engine
            .mux_engine
            .inspect_inbound_track(local, Some(source), now)
            .unwrap()
    };
    for packet in [opus(10), opus(11), red] {
        receive_whep(&mut engine, now, packet);
    }
    // The redundant block restored sample 12, but its wire packet has not arrived.
    let before = rr(&engine);
    assert_eq!(
        (before.packets_rx, before.cumulative_lost, before.bytes_rx),
        (2, 1, bytes)
    );
    assert_eq!(before.fec_repaired_pkts, 1);
    receive_whep(&mut engine, now, whep_mid(late.clone(), "foreign"));
    receive_whep(&mut engine, now, vp8_packet(127, source, 12, 0));
    assert_eq!(rr(&engine).packets_rx, 2);
    receive_whep(&mut engine, now, late.clone());
    let after = rr(&engine);
    assert_eq!((after.packets_rx, after.cumulative_lost), (3, 0));
    assert_eq!(after.bytes_rx, bytes + late.encoded_len() as u64);
    assert_eq!(after.fec_repaired_pkts, 1);
    engine.on_transport_closed(now, webrtc_proto::peer::CloseReason::CloseNotify);
    let frames = std::iter::from_fn(|| engine.pop_event())
        .filter(|event| matches!(event, WebRtcClientEvent::MediaFrame(item) if matches!(item.frame, MediaFrame::Audio { .. })))
        .count();
    assert_eq!(frames, 4);
    assert_eq!(engine.rtp_sequence_gaps(), 0);
}

#[test]
fn whep_early_padding_handles_opus_red_across_wrap() {
    use rtp_formats::codec::red::wrap_red_packet;
    let (mut engine, now, pt, source) = audio_red_receiver();
    receive_whep(&mut engine, now, whep_padding(63, source, 0));
    for (seq, timestamp) in [(u16::MAX, 0), (1, 1920)] {
        let mut audio = opus_sample(pt, source, seq);
        audio.header.timestamp = timestamp;
        let red = wrap_red_packet(&audio, 63u8.try_into().unwrap(), &[]).unwrap();
        receive_whep(&mut engine, now, red);
        assert_eq!(engine.media_deadline(), None);
    }
    engine.on_transport_closed(now, webrtc_proto::peer::CloseReason::CloseNotify);
    let mut samples = 0;
    while let Some(event) = engine.pop_event() {
        if let WebRtcClientEvent::MediaFrame(item) = event
            && matches!(item.frame, MediaFrame::Audio { .. })
        {
            samples += 1;
        }
    }
    assert_eq!(samples, 2);
    assert_eq!(engine.rtp_sequence_gaps(), 0);
}

#[test]
fn whep_gap_summaries_count_events_per_track_across_wrap_and_reordering() {
    let WhepPair {
        cli_engine: mut engine,
        now,
        ..
    } = connect_whep_av(MemoryTap::new());
    let video = engine.negotiated.video.as_ref().unwrap();
    let (pt, ssrc) = (video.payload_type, video.remote_ssrc.unwrap());
    // One gap spans 65535 and 0, then another spans 2 and 3. Duplicate
    // sequence 1 must neither split the first gap nor create a new one.
    for (seq, timestamp) in [(u16::MAX - 1, 0), (1, 5400), (1, 5400), (4, 10800)] {
        receive_whep(&mut engine, now, vp8_packet(pt, ssrc, seq, timestamp));
    }
    let audio = engine.negotiated.audio.as_ref().unwrap();
    let (pt, ssrc) = (audio.payload_type, audio.remote_ssrc.unwrap());
    // Sequence 0 arrives out of order and repairs the wrap. Only 2 is absent.
    for (seq, timestamp) in [(u16::MAX, 0), (1, 1920), (0, 960), (3, 3840)] {
        let mut packet = opus_sample(pt, ssrc, seq);
        packet.header.timestamp = timestamp;
        receive_whep(&mut engine, now, packet);
    }
    engine.on_transport_closed(now, webrtc_proto::peer::CloseReason::CloseNotify);
    assert_eq!(engine.rtp_sequence_gaps(), 0);
    let mut snapshots = Vec::new();
    while let Some(event) = engine.pop_event() {
        if matches!(event, WebRtcClientEvent::RtpDiscontinuity { .. }) {
            snapshots.push((engine.video_rtp_gaps, engine.audio_rtp_gaps));
        }
    }
    let summary = |events, expected, received| RtpGapSummary {
        events,
        last: Some(RtpSequenceGap { expected, received }),
    };
    let no_gap = RtpGapSummary::default();
    assert_eq!(
        snapshots,
        [
            (summary(1, u16::MAX, 1), no_gap),
            (summary(2, 2, 4), no_gap),
            (summary(2, 2, 4), summary(1, 2, 3)),
        ]
    );
    assert_eq!(engine.rtp_sequence_gaps(), 3);
}

fn whep_663_first_tone(declared: bool, foreign_tone: bool, switch: bool) {
    use rtp_formats::codec::{red::wrap_red_packet, telephone_event::TelephoneEventFmtp};
    use webrtc_proto::negotiate::NegotiatedTelephoneEvent;
    let (mut engine, now, pt, source) = audio_red_receiver();
    let a = engine.negotiated.audio.as_mut().unwrap();
    a.telephone_event = Some(NegotiatedTelephoneEvent {
        payload_type: 101,
        clock_rate: 48_000,
        events: TelephoneEventFmtp::implicit_dtmf(),
    });
    a.remote_ssrc = declared.then_some(source);
    let track = engine.media.receive_track(false).unwrap();
    track.ingest = track
        .ingest
        .prepare_source()
        .unwrap()
        .with_telephone_event_pt(101, 48_000);
    track.remote_ssrc = a.remote_ssrc;
    track.fec_rx = Some(rtp_session::fec::FecReceiver::new(a.remote_ssrc).with_media_pt(pt));
    let other = 42;
    let mut tone = opus_sample(101, if foreign_tone { other } else { source }, 9);
    tone.payload = Bytes::from_static(&[1, 0x0a, 0, 80]);
    receive_whep(&mut engine, now, tone);
    if declared && foreign_tone {
        assert_eq!(
            engine
                .media
                .receive_track(false)
                .unwrap()
                .ingest
                .primary_ssrc(),
            None
        );
    }
    let remote = if switch { other } else { source };
    let red = wrap_red_packet(&opus_sample(pt, remote, 10), 63u8.try_into().unwrap(), &[]).unwrap();
    receive_whep(&mut engine, now, red);
    assert_eq!(
        engine.media.receive_track(false).unwrap().remote_ssrc,
        Some(remote)
    );
    receive_whep(&mut engine, now, opus_sample(pt, remote, 11));
    engine.on_transport_closed(now, webrtc_proto::peer::CloseReason::CloseNotify);
    let mut received = Vec::new();
    while let Some(event) = engine.pop_event() {
        if let WebRtcClientEvent::MediaFrame(item) = event {
            match item.frame {
                MediaFrame::AudioConfig { .. } => received.push("config"),
                MediaFrame::Audio { .. } => received.push("opus"),
                _ => {}
            }
        }
    }
    assert_eq!(received, ["config", "opus", "opus"]);
}

#[test]
fn whep_binding_663_rejects_foreign_tone_before_audio() {
    whep_663_first_tone(true, true, true);
}

#[test]
fn whep_binding_663_first_media_commits_an_unannounced_audio_source() {
    whep_663_first_tone(false, false, false);
}

#[test]
fn whep_binding_663_tone_does_not_consume_first_audio_configuration() {
    whep_663_first_tone(true, false, true);
    whep_663_first_tone(true, false, false);
}

#[test]
fn whep_binding_audio_red_tracks_bare_and_wrapped_source_switches() {
    use rtp_formats::codec::red::wrap_red_packet;
    for bare in [false, true] {
        let (mut engine, now, pt, first) = audio_red_receiver();
        let second = 42;
        let red_pt = PayloadType::try_from(63).unwrap();
        let red =
            |source, seq| wrap_red_packet(&opus_sample(pt, source, seq), red_pt, &[]).unwrap();
        receive_whep(&mut engine, now, red(first, 51));
        let next = if bare {
            opus_sample(pt, second, 50)
        } else {
            red(second, 50)
        };
        receive_whep(&mut engine, now, next);
        assert_eq!(
            engine.media.receive_track(false).unwrap().remote_ssrc,
            Some(second)
        );
        // Both generations use sequence 51. Late source A may neither return nor
        // suppress recovery of that sequence in the active source's cache.
        receive_whep(&mut engine, now, red(first, 52));
        let repair = wrap_red_packet(
            &opus_sample(pt, second, 52),
            red_pt,
            &[(pt, 960, &[0xfc, 0xff, 0xfe])],
        )
        .unwrap();
        receive_whep(&mut engine, now, repair);
        let track = engine.media.receive_track(false).unwrap();
        assert_eq!(track.remote_ssrc, Some(second));
        assert_eq!(track.ingest.primary_ssrc(), Some(second));
        assert_eq!(track.fec_rx.as_ref().unwrap().stats().fec_repaired_pkts, 1);
        assert!(engine.media_deadline().is_none());
        engine.on_transport_closed(now, webrtc_proto::peer::CloseReason::CloseNotify);
        let mut received = 0;
        while let Some(event) = engine.pop_event() {
            if let WebRtcClientEvent::MediaFrame(item) = event
                && matches!(item.frame, MediaFrame::Audio { .. })
            {
                received += 1;
            }
        }
        assert_eq!(received, 4);
        assert_eq!(engine.rtp_sequence_gaps(), 0);
    }
}

#[test]
fn whep_binding_invalid_or_conflicting_audio_keeps_the_active_gap() {
    use rtp_formats::codec::red::wrap_red_packet;
    let (mut engine, now, pt, first) = audio_red_receiver();
    let video = engine.negotiated.video.as_ref().unwrap();
    let (video_id, video_mid) = (video.remote_ssrc.unwrap(), video.mid.clone());
    let red_pt = PayloadType::try_from(63).unwrap();
    let red = |p: &RtpTrivialPacket| wrap_red_packet(p, red_pt, &[]).unwrap();
    for seq in [10, 12] {
        receive_whep(&mut engine, now, red(&opus_sample(pt, first, seq)));
    }
    let deadline = engine.media_deadline().unwrap();
    let mut invalid = opus_sample(pt, 42, 50);
    invalid.payload = Bytes::from_static(&[0x03]); // missing Opus frame count
    let embedded = wrap_red_packet(&invalid, red_pt, &[(pt, 960, &[0xfc, 0xff, 0xfe])]).unwrap();
    for wrong in [
        embedded,
        red(&opus_sample(pt, video_id, 50)),
        whep_mid(red(&opus_sample(pt, first, 11)), &video_mid),
        whep_mid(opus_sample(pt, first, 11), &video_mid),
        opus_sample(pt, video_id, 50),
        invalid,
    ] {
        receive_whep(&mut engine, now, wrong);
        let track = engine.media.receive_track(false).unwrap();
        assert_eq!(track.remote_ssrc, Some(first));
        assert_eq!(track.ingest.primary_ssrc(), Some(first));
        assert_eq!(engine.media_deadline(), Some(deadline));
    }
    receive_whep(&mut engine, now, red(&opus_sample(pt, first, 11)));
    assert!(engine.media_deadline().is_none());
}

#[test]
fn whep_binding_rtx_requires_the_negotiated_source_and_mid_before_repair() {
    use rtp_formats::codec::rtx::wrap_rtx_packet;
    let (mut engine, now, _, audio) = audio_red_receiver();
    let audio_mid = engine.negotiated.audio.as_ref().unwrap().mid.clone();
    let video = engine.negotiated.video.as_mut().unwrap();
    let (pt, source, local, mid) = (
        video.payload_type,
        video.remote_ssrc.unwrap(),
        video.ssrc,
        video.mid.clone(),
    );
    let rtx = video.rtx.as_mut().unwrap();
    let rtx_pt = PayloadType::try_from(rtx.payload_type).unwrap();
    let fid = 43;
    rtx.remote_ssrc = Some(fid);
    engine
        .mux_engine
        .configure_inbound_rtx(local, rtx.payload_type, Some(fid));
    for seq in [10u16, 12] {
        receive_whep(
            &mut engine,
            now,
            vp8_packet(pt, source, seq, u32::from(seq) * 1800),
        );
    }
    let deadline = engine.media_deadline().unwrap();
    let repair = |ssrc, seq| wrap_rtx_packet(&vp8_packet(pt, source, 11, 19800), rtx_pt, ssrc, seq);
    for wrong in [
        repair(audio, 1),
        repair(44, 2),
        whep_mid(repair(fid, 3), &audio_mid),
        repair(source, 11),
    ] {
        receive_whep(&mut engine, now, wrong);
        assert_eq!(engine.media_deadline(), Some(deadline));
        assert!(engine.mux_engine.has_pending_loss(source));
    }
    let mut padding = repair(fid, 4);
    padding.payload = Bytes::new();
    receive_whep(&mut engine, now, padding.with_padding(8));
    assert_eq!(engine.media_deadline(), Some(deadline));
    receive_whep(&mut engine, now, whep_mid(repair(fid, 5), &mid));
    assert!(engine.media_deadline().is_none());
    assert!(!engine.mux_engine.has_pending_loss(source));
    let stats = engine
        .mux_engine
        .inspect_inbound_track(local, Some(source), now)
        .unwrap();
    assert_eq!(stats.rtx_ssrc, Some(fid));
    assert_eq!(
        (
            stats.rtx_packets_rx,
            stats.rtx_padding_pkts,
            stats.rtx_repaired_pkts
        ),
        (2, 1, 1)
    );
}

fn whep_rtx_receiver(fid: Option<u32>) -> (WebRtcClientEngine<MemoryTap>, Instant) {
    let WhepPair {
        cli_engine: mut engine,
        now,
        ..
    } = connect_whep(1200, false, MemoryTap::new());
    let video = engine.negotiated.video.as_mut().unwrap();
    let rtx = video.rtx.as_mut().unwrap();
    rtx.remote_ssrc = fid;
    engine
        .mux_engine
        .configure_inbound_rtx(video.ssrc, rtx.payload_type, fid);
    (engine, now)
}

#[test]
fn whep_stale_rtx_cannot_reset_the_primary_reorder_window() {
    use rtp_formats::codec::rtx::wrap_rtx_packet;

    for fid in [Some(43), None] {
        let (mut engine, now) = whep_rtx_receiver(fid);
        let video = engine.negotiated.video.as_ref().unwrap();
        let (pt, source, local) = (video.payload_type, video.remote_ssrc.unwrap(), video.ssrc);
        let rtx_pt = PayloadType::try_from(video.rtx.unwrap().payload_type).unwrap();
        let media = |seq| vp8_packet(pt, source, seq, u32::from(seq) * 1800);
        let repair = |osn, seq| wrap_rtx_packet(&media(osn), rtx_pt, 43, seq);
        receive_whep(&mut engine, now, media(1023));
        receive_whep(&mut engine, now, media(1025));
        receive_whep(&mut engine, now, repair(1024, 1));
        assert!(engine.media_deadline().is_none());
        assert!(!engine.mux_engine.has_pending_loss(source));

        // Expected 1026. OSN 1 lies one step beyond the primary reset
        // threshold. Resetting to 2 would strand 1026 behind a false gap.
        receive_whep(&mut engine, now, repair(1, 2));
        receive_whep(&mut engine, now, media(1026));
        assert!(engine.media_deadline().is_none(), "fid={fid:?}");
        let mut pts = Vec::new();
        while let Some(event) = engine.pop_event() {
            if let WebRtcClientEvent::MediaFrame(item) = event
                && matches!(item.frame, MediaFrame::Video { .. })
            {
                pts.push(item.frame.get_presentation_timestamp_ms());
            }
        }
        assert_eq!(pts, [0, 20, 40, 60]);
        assert_eq!(engine.rtp_sequence_gaps(), 0);
        let stats = engine
            .mux_engine
            .inspect_inbound_track(local, Some(source), now)
            .unwrap();
        assert_eq!(stats.rtx_ssrc, Some(43));
        assert_eq!(stats.rtx_repaired_pkts, 1);
    }
}

#[test]
fn whep_rr_counts_late_originals_after_rtx_in_buffer_and_after_delivery() {
    use rtp_formats::codec::rtx::wrap_rtx_packet;

    let (mut engine, now) = whep_rtx_receiver(Some(43));
    let video = engine.negotiated.video.as_ref().unwrap();
    let (pt, source, local) = (video.payload_type, video.remote_ssrc.unwrap(), video.ssrc);
    let rtx_pt = PayloadType::try_from(video.rtx.unwrap().payload_type).unwrap();
    let media = |seq| vp8_packet(pt, source, seq, u32::from(seq) * 1800);
    let repair = |osn, seq| wrap_rtx_packet(&media(osn), rtx_pt, 43, seq);
    let rr = |engine: &WebRtcClientEngine<MemoryTap>| {
        engine
            .mux_engine
            .inspect_inbound_track(local, Some(source), now)
            .unwrap()
    };
    for packet in [media(10), media(11), media(14), repair(13, 1)] {
        receive_whep(&mut engine, now, packet);
    }
    // RFC 3550 §6.4.1 counts physical primary packets after probation.
    // The RTX packet filled sequence 13 but did not arrive on the primary SSRC.
    let before = rr(&engine);
    assert_eq!((before.packets_rx, before.cumulative_lost), (2, 2));
    assert_eq!((before.rtx_packets_rx, before.rtx_repaired_pkts), (1, 1));
    let deadline = engine.media_deadline().unwrap();
    receive_whep(&mut engine, now, media(13));
    let buffered = rr(&engine);
    assert_eq!((buffered.packets_rx, buffered.cumulative_lost), (3, 1));
    assert!(engine.mux_engine.has_pending_loss(source));
    assert_eq!(engine.media_deadline(), Some(deadline));
    receive_whep(&mut engine, now, repair(12, 2));
    assert_eq!(rr(&engine).packets_rx, 3);
    assert!(!engine.mux_engine.has_pending_loss(source));
    // Sequence 12 is now behind the media cursor. Exercise a duplicate at
    // the decrypted RTP boundary as well, independently of SRTP filtering.
    for (packets, lost) in [(4, 0), (5, -1)] {
        receive_whep(&mut engine, now, media(12));
        let after = rr(&engine);
        assert_eq!((after.packets_rx, after.cumulative_lost), (packets, lost));
        assert_eq!(after.bytes_rx, packets * media(12).encoded_len() as u64);
        assert_eq!((after.rtx_packets_rx, after.rtx_repaired_pkts), (2, 2));
        assert!(!engine.mux_engine.has_pending_loss(source));
        assert!(engine.media_deadline().is_none());
    }
    let mut pts = Vec::new();
    while let Some(event) = engine.pop_event() {
        if let WebRtcClientEvent::MediaFrame(item) = event
            && matches!(item.frame, MediaFrame::Video { .. })
        {
            pts.push(item.frame.get_presentation_timestamp_ms());
        }
    }
    assert_eq!(pts, [0, 20, 40, 60, 80]);
    assert_eq!(engine.rtp_sequence_gaps(), 0);
}

#[test]
fn whep_rr_counts_late_original_after_watchdog_and_settles_only_its_nack() {
    // Without FEC the first NACK and the media watchdog start together,
    // so both missing packets age out at the very next feedback poll.
    let WhepPair {
        cli_engine: mut engine,
        now,
        ..
    } = connect_whep_with_options(
        1200,
        false,
        true,
        false,
        RtpVideoCodec::Vp8,
        OfferExtensions {
            video_fec: true,
            ..Default::default()
        },
        MemoryTap::new(),
    );
    assert!(engine.negotiated.video_fec.is_some());
    let video = engine.negotiated.video.as_ref().unwrap();
    let (pt, source, local) = (video.payload_type, video.remote_ssrc.unwrap(), video.ssrc);
    let media = |seq| vp8_packet(pt, source, seq, u32::from(seq) * 1800);
    for seq in [10, 11, 14] {
        receive_whep(&mut engine, now, media(seq));
    }
    let deadline = engine.media_deadline().unwrap();
    // Start actual feedback after the negotiated holdoff. Both NACKs
    // are still live when the reorder window abandons sequences 12–13.
    let feedback = now + super::tracks::FEC_NACK_HOLDOFF;
    assert!(feedback < deadline);
    engine.maybe_send_video_nack(feedback).unwrap();
    let stats = engine
        .mux_engine
        .inspect_inbound_track(local, Some(source), feedback)
        .unwrap();
    assert_eq!(stats.nack_tx_count, 1);
    engine.poll_watchdogs(deadline).unwrap();
    while engine.pop_event().is_some() {}
    assert_eq!(engine.rtp_sequence_gaps(), 1);
    assert!(engine.mux_engine.has_pending_loss(source));
    for (seq, packets, lost) in [(12, 3, 1), (13, 4, 0)] {
        receive_whep(&mut engine, deadline, media(seq));
        let rr = engine
            .mux_engine
            .inspect_inbound_track(local, Some(source), deadline)
            .unwrap();
        assert_eq!((rr.packets_rx, rr.cumulative_lost), (packets, lost));
        assert_eq!(engine.mux_engine.has_pending_loss(source), lost != 0);
        assert_eq!((rr.rtx_repaired_pkts, rr.fec_repaired_pkts), (0, 0));
        assert!(engine.pop_event().is_none());
    }
    assert_eq!(engine.rtp_sequence_gaps(), 1);
}

#[test]
fn whep_late_rtx_after_watchdog_only_counts_as_received() {
    use rtp_formats::codec::rtx::wrap_rtx_packet;

    let (mut engine, now) = whep_rtx_receiver(Some(43));
    let video = engine.negotiated.video.as_ref().unwrap();
    let (pt, source, local) = (video.payload_type, video.remote_ssrc.unwrap(), video.ssrc);
    let rtx_pt = PayloadType::try_from(video.rtx.unwrap().payload_type).unwrap();
    let media = |seq| vp8_packet(pt, source, seq, u32::from(seq) * 1800);
    receive_whep(&mut engine, now, media(10));
    receive_whep(&mut engine, now, media(12));
    let deadline = engine.media_deadline().unwrap();
    engine.poll_watchdogs(deadline).unwrap();
    while engine.pop_event().is_some() {}
    assert_eq!(engine.rtp_sequence_gaps(), 1);
    // The media cursor has committed 12 before the next feedback poll.
    assert!(engine.mux_engine.has_pending_loss(source));
    receive_whep(
        &mut engine,
        deadline,
        wrap_rtx_packet(&media(11), rtx_pt, 43, 1),
    );
    assert!(engine.pop_event().is_none());
    assert!(!engine.mux_engine.has_pending_loss(source));
    let stats = engine
        .mux_engine
        .inspect_inbound_track(local, Some(source), deadline)
        .unwrap();
    assert_eq!((stats.rtx_packets_rx, stats.rtx_repaired_pkts), (1, 0));
}

#[test]
fn whep_binding_early_fid_repair_does_not_open_a_later_nack() {
    use rtp_formats::codec::rtx::wrap_rtx_packet;
    let (mut engine, now, _, _) = audio_red_receiver();
    let video = engine.negotiated.video.as_mut().unwrap();
    let (pt, source, local) = (video.payload_type, video.remote_ssrc.unwrap(), video.ssrc);
    let rtx = video.rtx.as_mut().unwrap();
    let fid = 43;
    rtx.remote_ssrc = Some(fid);
    let rtx_pt = PayloadType::try_from(rtx.payload_type).unwrap();
    engine
        .mux_engine
        .configure_inbound_rtx(local, rtx.payload_type, Some(fid));
    let media = |seq| vp8_packet(pt, source, seq, u32::from(seq) * 1800);
    receive_whep(&mut engine, now, media(10));
    // Retransmission and a duplicate both beat the next original packet.
    for rtx_seq in [1, 2] {
        receive_whep(
            &mut engine,
            now,
            wrap_rtx_packet(&media(11), rtx_pt, fid, rtx_seq),
        );
    }
    receive_whep(&mut engine, now, media(12));
    assert!(engine.media_deadline().is_none());
    assert!(!engine.mux_engine.has_pending_loss(source));
    let stats = engine
        .mux_engine
        .inspect_inbound_track(local, Some(source), now)
        .unwrap();
    assert_eq!((stats.rtx_packets_rx, stats.rtx_repaired_pkts), (2, 0));

    // A subsequent real gap must still be detected and repaired once.
    receive_whep(&mut engine, now, media(14));
    assert!(engine.mux_engine.has_pending_loss(source));
    receive_whep(
        &mut engine,
        now,
        wrap_rtx_packet(&media(13), rtx_pt, fid, 3),
    );
    assert!(engine.media_deadline().is_none());
    assert!(!engine.mux_engine.has_pending_loss(source));
    let stats = engine
        .mux_engine
        .inspect_inbound_track(local, Some(source), now)
        .unwrap();
    assert_eq!(stats.rtx_repaired_pkts, 1);
}

#[test]
fn whep_binding_learns_no_fid_from_media_only_and_retires_it_on_switch() {
    use rtp_formats::codec::rtx::wrap_rtx_packet;
    let (mut engine, now, _, _) = audio_red_receiver();
    let video = engine.negotiated.video.as_mut().unwrap();
    let (pt, first, local) = (video.payload_type, video.remote_ssrc.unwrap(), video.ssrc);
    let rtx = video.rtx.as_mut().unwrap();
    rtx.remote_ssrc = None;
    let rtx_pt = PayloadType::try_from(rtx.payload_type).unwrap();
    engine
        .mux_engine
        .configure_inbound_rtx(local, rtx.payload_type, None);
    let repair =
        |source, ssrc, seq| wrap_rtx_packet(&vp8_packet(pt, source, 11, 19800), rtx_pt, ssrc, seq);
    for payload in [&[][..], &[0], &[0, 11]] {
        let mut probe = repair(first, 40, 1);
        probe.payload = Bytes::copy_from_slice(payload);
        receive_whep(&mut engine, now, probe.with_padding(8));
        let stats = engine
            .mux_engine
            .inspect_inbound_track(local, Some(first), now)
            .unwrap();
        assert_eq!(stats.rtx_ssrc, None);
    }
    for (source, valid, wrong) in [(first, 41, 40), (42, 43, 41)] {
        for seq in [10u16, 12] {
            receive_whep(
                &mut engine,
                now,
                vp8_packet(pt, source, seq, u32::from(seq) * 1800),
            );
        }
        let deadline = engine.media_deadline().unwrap();
        if source != first {
            receive_whep(&mut engine, now, repair(source, wrong, 2));
            assert_eq!(engine.media_deadline(), Some(deadline));
        }
        receive_whep(&mut engine, now, repair(source, valid, 3));
        assert!(engine.media_deadline().is_none());
        for seq in [14u16, 13] {
            let packet = vp8_packet(pt, source, seq, u32::from(seq) * 1800);
            if seq == 14 {
                receive_whep(&mut engine, now, packet);
            } else {
                receive_whep(&mut engine, now, wrap_rtx_packet(&packet, rtx_pt, wrong, 4));
                assert!(engine.media_deadline().is_some());
                receive_whep(&mut engine, now, wrap_rtx_packet(&packet, rtx_pt, valid, 5));
            }
        }
        assert!(engine.media_deadline().is_none());
        let stats = engine
            .mux_engine
            .inspect_inbound_track(local, Some(source), now)
            .unwrap();
        assert_eq!(stats.rtx_ssrc, Some(valid));
    }
}

#[test]
fn whep_late_retired_source_does_not_redirect_feedback_or_rtx() {
    let WhepPair {
        mut cli_engine,
        now,
        ..
    } = connect_whep(1200, false, client_utils::tap::NoopTap);
    let video = cli_engine.negotiated.video.as_ref().unwrap();
    let (pt, first) = (video.payload_type, video.remote_ssrc.unwrap());
    let rtx = video.rtx.unwrap();
    let second = first.wrapping_add(7);
    for (source, seq) in [(first, 10), (second, 50), (second, 52), (first, 11)] {
        cli_engine
            .handle_incoming_whep_rtp(
                now,
                vp8_packet(pt, source, seq, u32::from(seq) * 1800),
                false,
                TapUnitId(u64::from(seq)),
            )
            .unwrap();
    }
    let track = cli_engine.media.receive_track(true).unwrap();
    assert_eq!(track.ingest.primary_ssrc(), Some(second));
    assert_eq!(track.remote_ssrc, Some(second));
    let repair = rtp_formats::codec::rtx::wrap_rtx_packet(
        &vp8_packet(pt, second, 51, 51 * 1800),
        PayloadType::try_from(rtx.payload_type).unwrap(),
        rtx.remote_ssrc.unwrap_or(77),
        1,
    );
    cli_engine
        .handle_incoming_whep_rtp(now, repair, true, TapUnitId(90))
        .unwrap();
    assert!(cli_engine.media_deadline().is_none());
    let mut samples = 0;
    while let Some(ev) = cli_engine.pop_event() {
        if let WebRtcClientEvent::MediaFrame(frame) = ev
            && matches!(frame.frame, MediaFrame::Video { .. })
        {
            samples += 1;
        }
    }
    assert_eq!(samples, 4);
    assert_eq!(cli_engine.rtp_sequence_gaps(), 0);
}

#[test]
fn whep_red_parity_consumes_a_sequence_number_but_is_not_a_video_fragment() {
    use rtp_session::fec::{VideoFecMode, VideoFecSender};

    let tap = MemoryTap::new();
    let (mut cli_engine, now, pt, ssrc) = whep_red_receiver(tap.clone());
    let (red_pt, ulpfec_pt) = (116, 117);
    let mut fec = VideoFecSender::new(
        VideoFecMode::RedUlpFec {
            red_pt: PayloadType::try_from(red_pt).unwrap(),
            ulpfec_pt: PayloadType::try_from(ulpfec_pt).unwrap(),
        },
        1,
    );
    let first = vp8_packet(pt, ssrc, 10, 9000);
    let mut frame = rtp_session::fec::VideoFecFrame::new(RtpVideoCodec::Vp8);
    let parity = fec
        .on_media_packet(&mut frame, &first, || 11)
        .unwrap()
        .unwrap();
    for pkt in [first, parity, vp8_packet(pt, ssrc, 12, 10800)] {
        let unit = TapUnitId(u64::from(pkt.header.sequence_number));
        cli_engine
            .handle_incoming_whep_rtp(now, pkt, false, unit)
            .unwrap();
    }
    assert!(
        cli_engine.media_deadline().is_none(),
        "parity is not missing media"
    );
    let mut frames = 0;
    while let Some(ev) = cli_engine.pop_event() {
        if let WebRtcClientEvent::MediaFrame(frame) = ev
            && matches!(frame.frame, MediaFrame::Video { .. })
        {
            frames += 1;
        }
    }
    assert_eq!(frames, 2);
    let events = tap.snapshot();
    assert!(
        !events
            .iter()
            .any(|(_, ev)| matches!(ev, TapEvent::Qos(TapQosEvent::SequenceGap { .. })))
    );
    for (_, event) in events {
        if let TapEvent::Qos(TapQosEvent::FrameLineage {
            units,
            missing_fragments,
            ..
        }) = event
        {
            assert_eq!(missing_fragments, 0);
            assert!(!units.contains(&TapUnitId(11)));
        }
    }
}

fn whep_red_receiver(tap: MemoryTap) -> (WebRtcClientEngine<MemoryTap>, Instant, u8, u32) {
    let WhepPair {
        mut cli_engine,
        now,
        ..
    } = connect_whep(1200, false, tap);
    let (pt, ssrc) = enable_whep_red(&mut cli_engine);
    (cli_engine, now, pt, ssrc)
}

fn enable_whep_red(cli_engine: &mut WebRtcClientEngine<MemoryTap>) -> (u8, u32) {
    use webrtc_proto::negotiate::NegotiatedVideoFec;

    let video = cli_engine.negotiated.video.as_ref().unwrap();
    let (pt, ssrc) = (video.payload_type, video.remote_ssrc.unwrap());
    let fec = Some(NegotiatedVideoFec::RedUlpFec {
        red_pt: 116,
        ulpfec_pt: 117,
    });
    cli_engine.negotiated.video_fec = fec;
    let receiver = cli_engine
        .negotiated
        .extmap
        .video_fec_receiver(fec, Some(ssrc), pt);
    cli_engine.media.receive_track(true).unwrap().fec_rx = receiver;
    (pt, ssrc)
}

fn whep_fec_receiver(flex: bool) -> (WebRtcClientEngine<MemoryTap>, Instant, u8, u32) {
    let (mut engine, now, pt, source) = whep_red_receiver(MemoryTap::new());
    if flex {
        let fec = Some(webrtc_proto::negotiate::NegotiatedVideoFec::FlexFec {
            payload_type: 118,
            ssrc: 0x9000,
            remote_ssrc: Some(0x9001),
            repair_window_us: 200_000,
        });
        engine.negotiated.video_fec = fec;
        let receiver = engine
            .negotiated
            .extmap
            .video_fec_receiver(fec, Some(source), pt);
        engine.media.receive_track(true).unwrap().fec_rx = receiver;
    }
    (engine, now, pt, source)
}

fn whep_parity(flex: bool, seq: u16, protected: &[&RtpTrivialPacket]) -> RtpTrivialPacket {
    use rtp_formats::codec::{
        flexfec::generate_flexfec, red::wrap_red_packet, ulpfec::generate_ulpfec,
    };

    let header = &protected[0].header;
    let (pt, source) = if flex {
        (118, 0x9001)
    } else {
        (117, header.ssrc)
    };
    let mut packet = vp8_packet(pt, source, seq, header.timestamp);
    packet.header.marker = false;
    if flex {
        packet.payload = generate_flexfec(header.ssrc, protected)
            .unwrap()
            .encode_to_bytes()
            .unwrap();
        packet
    } else {
        packet.payload = generate_ulpfec(protected)
            .unwrap()
            .encode_to_bytes()
            .unwrap();
        wrap_red_packet(&packet, 116u8.try_into().unwrap(), &[]).unwrap()
    }
}

fn check_whep_repair_startup(rtx: bool, genuine_gap: bool) {
    use rtp_formats::codec::rtx::wrap_rtx_packet;

    let (mut engine, now, pt, source) = whep_fec_receiver(true);
    let video = engine.negotiated.video.as_mut().unwrap();
    let local = video.ssrc;
    let binding = video.rtx.as_mut().unwrap();
    binding.remote_ssrc = Some(43);
    let rtx_pt = PayloadType::try_from(binding.payload_type).unwrap();
    engine
        .mux_engine
        .configure_inbound_rtx(local, binding.payload_type, Some(43));
    let media = |seq| vp8_packet(pt, source, seq, u32::from(seq) * 1800);
    let repair = |seq, wire| {
        if rtx {
            wrap_rtx_packet(&media(seq), rtx_pt, 43, wire)
        } else {
            whep_parity(true, wire, &[&media(seq)])
        }
    };

    receive_whep(&mut engine, now, repair(10, 1));
    assert_eq!(
        engine
            .mux_engine
            .inspect_inbound_track(local, Some(source), now)
            .unwrap()
            .packets_rx,
        0
    );
    if genuine_gap {
        receive_whep(&mut engine, now, media(12));
        assert!(engine.media_deadline().is_some());
        assert!(engine.mux_engine.has_pending_loss(source), "rtx={rtx}");
        receive_whep(&mut engine, now, repair(11, 2));
    } else {
        receive_whep(&mut engine, now, repair(12, 2));
        receive_whep(&mut engine, now, media(11));
    }
    receive_whep(&mut engine, now, media(13));
    assert!(!engine.mux_engine.has_pending_loss(source), "rtx={rtx}");
    assert_eq!(engine.media_deadline(), None);
    let mut pts = Vec::new();
    while let Some(event) = engine.pop_event() {
        if let WebRtcClientEvent::MediaFrame(item) = event
            && matches!(item.frame, MediaFrame::Video { .. })
        {
            pts.push(item.frame.get_presentation_timestamp_ms());
        }
    }
    assert_eq!(pts, [0, 20, 40, 60]);
    assert_eq!(engine.rtp_sequence_gaps(), 0);
}

#[test]
fn whep_repair_startup_detects_the_next_real_gap() {
    for rtx in [false, true] {
        check_whep_repair_startup(rtx, true);
    }
}

#[test]
fn whep_repair_startup_remembers_subsequent_early_repairs() {
    for rtx in [false, true] {
        check_whep_repair_startup(rtx, false);
    }
}

#[test]
fn whep_repair_startup_detects_gaps_before_the_first_wire_primary() {
    for flex in [true, false] {
        let (mut engine, now, pt, source) = whep_fec_receiver(flex);
        let media = |seq| vp8_packet(pt, source, seq, u32::from(seq) * 1800);
        if flex {
            // The first wire primary also reconstructs an earlier media packet.
            receive_whep(
                &mut engine,
                now,
                whep_parity(true, 1, &[&media(10), &media(12)]),
            );
            receive_whep(&mut engine, now, media(12));
        } else {
            // A pending same-SSRC parity marker is released by a pure recovery.
            receive_whep(
                &mut engine,
                now,
                whep_parity(false, 13, &[&media(11), &media(12)]),
            );
            receive_whep(&mut engine, now, whep_parity(false, 14, &[&media(10)]));
        }
        assert!(engine.media_deadline().is_some());
        assert!(engine.mux_engine.has_pending_loss(source), "flex={flex}");
        receive_whep(&mut engine, now, media(11));
        assert_eq!(engine.media_deadline(), None);
        assert!(!engine.mux_engine.has_pending_loss(source));
    }
}

#[test]
fn whep_repair_startup_orders_a_parity_only_chain_before_delivery() {
    for flex in [true, false] {
        for base in [10u16, u16::MAX] {
            let (mut engine, now, pt, source) = whep_fec_receiver(flex);
            let media =
                |i: u16| vp8_packet(pt, source, base.wrapping_add(i), 9000 + u32::from(i) * 1800);
            let (a, b) = (media(0), media(1));
            let repair_seq = if flex { 50 } else { base.wrapping_add(2) };
            // The second repair yields b first, then unlocks a in the same batch.
            for packet in [
                whep_parity(flex, repair_seq, &[&a, &b]),
                whep_parity(flex, repair_seq.wrapping_add(1), &[&b]),
                a,
                b,
                vp8_packet(
                    pt,
                    source,
                    base.wrapping_add(if flex { 2 } else { 4 }),
                    12600,
                ),
            ] {
                receive_whep(&mut engine, now, packet);
            }
            let mut pts = Vec::new();
            while let Some(event) = engine.pop_event() {
                if let WebRtcClientEvent::MediaFrame(item) = event
                    && matches!(item.frame, MediaFrame::Video { .. })
                {
                    pts.push(item.frame.get_presentation_timestamp_ms());
                }
            }
            assert_eq!(pts, [0, 20, 40], "flex={flex}, base={base}");
            let track = engine.media.receive_track(true).unwrap();
            assert_eq!(track.fec_rx.as_ref().unwrap().stats().fec_repaired_pkts, 2);
            assert_eq!(engine.media_deadline(), None);
            assert!(!engine.mux_engine.has_pending_loss(source));
            assert_eq!(engine.rtp_sequence_gaps(), 0);
        }
    }
}

#[test]
fn whep_fec_and_rtx_release_early_padding_before_the_recovered_frame() {
    use rtp_formats::codec::rtx::wrap_rtx_packet;

    for rtx in [false, true] {
        let (mut engine, now, pt, source) = whep_fec_receiver(true);
        let video = engine.negotiated.video.as_mut().unwrap();
        let local = video.ssrc;
        let binding = video.rtx.as_mut().unwrap();
        binding.remote_ssrc = Some(43);
        let rtx_pt = PayloadType::try_from(binding.payload_type).unwrap();
        engine
            .mux_engine
            .configure_inbound_rtx(local, binding.payload_type, Some(43));
        let media = |seq| vp8_packet(pt, source, seq, u32::from(seq) * 1800);
        let repair = |seq, wire| {
            if rtx {
                wrap_rtx_packet(&media(seq), rtx_pt, 43, wire)
            } else {
                whep_parity(true, wire, &[&media(seq)])
            }
        };
        receive_whep(&mut engine, now, whep_padding(pt, source, 11));
        receive_whep(&mut engine, now, media(10));
        receive_whep(&mut engine, now, repair(12, 1));
        assert_eq!(engine.media_deadline(), None, "rtx={rtx}");
        assert!(
            engine
                .media
                .receive_track(true)
                .unwrap()
                .early_padding
                .is_empty()
        );
        receive_whep(&mut engine, now, media(13));
        assert!(!engine.mux_engine.has_pending_loss(source));
        let events = engine.tap.snapshot();
        assert!(!events.iter().any(|(_, event)| matches!(
            event,
            TapEvent::Qos(
                TapQosEvent::SequenceGap { .. }
                    | TapQosEvent::RtxRecovered {
                        repaired_gap: true,
                        ..
                    }
            )
        )));
        let early = events
            .iter()
            .filter_map(|(_, event)| match event {
                TapEvent::Qos(TapQosEvent::RtxRecovered {
                    source,
                    recovered_seq,
                    repaired_gap,
                    ..
                }) => Some((source.unit, *recovered_seq, *repaired_gap)),
                _ => None,
            })
            .collect::<Vec<_>>();
        assert_eq!(
            early,
            if rtx {
                vec![(TapUnitId(1), 12, false)]
            } else {
                Vec::new()
            }
        );
        // The deferred padding retains its own wire identity. An anonymous
        // FEC recovery advances the sequence without claiming the parity unit.
        let mut admitted = Vec::new();
        let mut pictures = Vec::new();
        for (_, event) in &events {
            match event {
                TapEvent::Qos(TapQosEvent::RtpAdmission {
                    source,
                    seq,
                    decision,
                }) => {
                    assert_eq!(*decision, client_utils::tap::TapRtpAdmission::Accepted);
                    assert_eq!(source.generation, Some(TapUnitId(10)));
                    admitted.push((source.unit.0, *seq));
                }
                TapEvent::Qos(TapQosEvent::FrameLineage {
                    is_keyframe: true,
                    units,
                    ..
                }) => {
                    pictures.push(units.to_vec());
                }
                _ => {}
            }
        }
        let mut expected = vec![(10, 10), (11, 11)];
        if rtx {
            expected.push((1, 12));
        }
        expected.push((13, 13));
        assert_eq!(admitted, expected);
        assert_eq!(
            pictures,
            [
                vec![TapUnitId(10)],
                if rtx { vec![TapUnitId(1)] } else { vec![] },
                vec![TapUnitId(13)],
            ]
        );
        // A later, genuine hole remains eligible for exactly one repair.
        receive_whep(&mut engine, now, media(15));
        assert!(engine.media_deadline().is_some());
        assert!(engine.mux_engine.has_pending_loss(source));
        receive_whep(&mut engine, now, repair(14, 2));
        assert_eq!(engine.media_deadline(), None);
        assert!(!engine.mux_engine.has_pending_loss(source));
        let stats = engine
            .mux_engine
            .inspect_inbound_track(local, Some(source), now)
            .unwrap();
        assert_eq!(
            (stats.rtx_repaired_pkts, stats.fec_repaired_pkts),
            (u64::from(rtx), u64::from(!rtx))
        );
        let mut pts = Vec::new();
        while let Some(event) = engine.pop_event() {
            if let WebRtcClientEvent::MediaFrame(item) = event
                && matches!(item.frame, MediaFrame::Video { .. })
            {
                pts.push(item.frame.get_presentation_timestamp_ms());
            }
        }
        assert_eq!(pts, [0, 40, 60, 80, 100]);
        assert_eq!(engine.rtp_sequence_gaps(), 0);
    }
}

#[test]
fn whep_fec_does_not_use_early_padding_from_a_replaced_source() {
    let (mut engine, now, pt, first) = whep_fec_receiver(true);
    let second = 42;
    let media = |source, seq| vp8_packet(pt, source, seq, u32::from(seq) * 1800);
    receive_whep(&mut engine, now, whep_padding(pt, first, 11));
    receive_whep(&mut engine, now, media(second, 10));
    receive_whep(&mut engine, now, whep_parity(true, 1, &[&media(first, 11)]));
    receive_whep(
        &mut engine,
        now,
        whep_parity(true, 2, &[&media(second, 12)]),
    );
    let track = engine.media.receive_track(true).unwrap();
    assert_eq!(track.remote_ssrc, Some(second));
    assert!(track.early_padding.is_empty());
    assert!(track.ingest.is_missing_sequence(11));
    assert_eq!(track.fec_rx.as_ref().unwrap().stats().fec_repaired_pkts, 1);
    receive_whep(&mut engine, now, media(second, 13));
    assert!(engine.mux_engine.has_pending_loss(second));
    receive_whep(&mut engine, now, media(second, 11));
    assert!(!engine.mux_engine.has_pending_loss(second));
    assert_eq!(engine.media_deadline(), None);
}

#[test]
fn whep_fec_stale_recovery_cannot_reset_the_primary_window() {
    for flex in [true, false] {
        let (mut engine, now, pt, source) = whep_fec_receiver(flex);
        let media = |seq| vp8_packet(pt, source, seq, u32::from(seq) * 1800);
        receive_whep(&mut engine, now, media(1025));
        // Expected 1026. A single-packet group can reconstruct 1 without
        // referencing a single entry from the current media cache.
        receive_whep(&mut engine, now, whep_parity(flex, 1026, &[&media(1)]));
        receive_whep(&mut engine, now, media(if flex { 1026 } else { 1027 }));
        assert!(engine.media_deadline().is_none(), "flex={flex}");
        let track = engine.media.receive_track(true).unwrap();
        let stats = track.fec_rx.as_ref().unwrap().stats();
        assert_eq!((stats.fec_packets_rx, stats.fec_repaired_pkts), (1, 0));
        while engine.pop_event().is_some() {}
        assert_eq!(engine.rtp_sequence_gaps(), 0);
    }
}

#[test]
fn whep_fec_watchdog_expiry_only_counts_received_parity() {
    for flex in [true, false] {
        let (mut engine, now, pt, source) = whep_fec_receiver(flex);
        let local = engine.negotiated.video.as_ref().unwrap().ssrc;
        let media = |seq| vp8_packet(pt, source, seq, u32::from(seq) * 1800);
        receive_whep(&mut engine, now, media(10));
        receive_whep(&mut engine, now, media(12));
        let deadline = engine.media_deadline().unwrap();
        engine.poll_watchdogs(deadline).unwrap();
        while engine.pop_event().is_some() {}
        assert_eq!(engine.rtp_sequence_gaps(), 1);
        assert!(engine.mux_engine.has_pending_loss(source));
        receive_whep(&mut engine, deadline, whep_parity(flex, 13, &[&media(11)]));
        assert!(engine.pop_event().is_none());
        assert!(!engine.mux_engine.has_pending_loss(source));
        let stats = engine
            .mux_engine
            .inspect_inbound_track(local, Some(source), deadline)
            .unwrap();
        assert_eq!((stats.fec_packets_rx, stats.fec_repaired_pkts), (1, 0));
        let track = engine.media.receive_track(true).unwrap();
        assert_eq!(track.fec_rx.as_ref().unwrap().stats().fec_repaired_pkts, 0);
    }
}

#[test]
fn whep_fec_old_red_parity_cannot_reset_even_when_deferred() {
    for (early, first) in [(false, 1025), (true, 1025), (true, 10)] {
        let (mut engine, now, pt, source) = whep_red_receiver(MemoryTap::new());
        let media = |seq| vp8_packet(pt, source, seq, u32::from(seq) * 1800);
        let parity = whep_parity(false, 1, &[&media(65534), &media(65535)]);
        let anchor = media(first);
        for packet in if early {
            [parity, anchor]
        } else {
            [anchor, parity]
        } {
            receive_whep(&mut engine, now, packet);
        }
        receive_whep(&mut engine, now, media(first + 1));
        assert!(engine.media_deadline().is_none(), "early={early}");
        assert!(!engine.mux_engine.has_pending_loss(source), "first={first}");
        let track = engine.media.receive_track(true).unwrap();
        let stats = track.fec_rx.as_ref().unwrap().stats();
        assert_eq!((stats.fec_packets_rx, stats.fec_repaired_pkts), (1, 0));
    }
}

#[test]
fn whep_fec_skipped_or_occupied_positions_preserve_the_real_gap() {
    for flex in [true, false] {
        for skipped in [true, false] {
            let (mut engine, now, pt, source) = whep_fec_receiver(flex);
            let media = |seq| vp8_packet(pt, source, seq, u32::from(seq) * 1800);
            receive_whep(&mut engine, now, media(10));
            receive_whep(&mut engine, now, media(13));
            let deadline = engine.media_deadline().unwrap();
            if skipped {
                let track = engine.media.receive_track(true).unwrap();
                track.ingest.mark_abandoned(now, &[12]).unwrap();
            } else {
                receive_whep(&mut engine, now, whep_padding(pt, source, 12));
            }
            // Both positions are absent from the FEC cache. Only the
            // primary sequence window knows that 12 is already settled.
            receive_whep(&mut engine, now, whep_parity(flex, 14, &[&media(12)]));
            assert_eq!(engine.media_deadline(), Some(deadline));
            assert!(engine.mux_engine.has_pending_loss(source));
            let track = engine.media.receive_track(true).unwrap();
            assert_eq!(track.fec_rx.as_ref().unwrap().stats().fec_repaired_pkts, 0);
            receive_whep(&mut engine, now, whep_parity(flex, 15, &[&media(11)]));
            // A skipped 12 separates the valid prefix at 11 from the gap event.
            engine.poll_watchdogs(now).unwrap();
            assert_eq!(engine.media_deadline(), None);
            assert!(!engine.mux_engine.has_pending_loss(source));
            let track = engine.media.receive_track(true).unwrap();
            let stats = track.fec_rx.as_ref().unwrap().stats();
            assert_eq!((stats.fec_packets_rx, stats.fec_repaired_pkts), (2, 1));
            while engine.pop_event().is_some() {}
            assert_eq!(engine.rtp_sequence_gaps(), u64::from(skipped));
        }
    }
}

#[test]
fn whep_fec_pending_or_embedded_recovery_respects_expired_positions() {
    use rtp_formats::codec::{red::wrap_red_packet, ulpfec::generate_ulpfec};

    for embedded in [false, true] {
        let (mut engine, now, pt, source) = whep_red_receiver(MemoryTap::new());
        let media = |seq| vp8_packet(pt, source, seq, u32::from(seq) * 1800);
        receive_whep(&mut engine, now, media(10));
        receive_whep(&mut engine, now, media(12));
        let deadline = engine.media_deadline().unwrap();
        engine.poll_watchdogs(deadline).unwrap();
        let protected = [&media(11), &media(13)];
        let primary = if embedded {
            let parity = generate_ulpfec(&protected)
                .unwrap()
                .encode_to_bytes()
                .unwrap();
            wrap_red_packet(&media(13), 116u8.try_into().unwrap(), &[(117, 0, &parity)]).unwrap()
        } else {
            receive_whep(&mut engine, deadline, whep_parity(false, 14, &protected));
            media(13)
        };
        receive_whep(&mut engine, deadline, primary);
        assert_eq!(engine.media_deadline(), None);
        assert!(!engine.mux_engine.has_pending_loss(source));
        let track = engine.media.receive_track(true).unwrap();
        let stats = track.fec_rx.as_ref().unwrap().stats();
        assert_eq!((stats.fec_packets_rx, stats.fec_repaired_pkts), (1, 0));
    }
}

#[test]
fn whep_red_early_parity_recovers_either_primary_across_rollover() {
    use rtp_formats::codec::{red::wrap_red_packet, ulpfec::generate_ulpfec};

    for lose_first in [true, false] {
        let (mut engine, now, pt, ssrc) = whep_red_receiver(MemoryTap::new());
        let red_pt = PayloadType::try_from(116).unwrap();
        let first = vp8_packet(pt, ssrc, u16::MAX, 9000);
        let second = vp8_packet(pt, ssrc, 0, 10800);
        let mut parity = vp8_packet(117, ssrc, 1, 10800);
        parity.header.marker = false;
        parity.payload = generate_ulpfec(&[&first, &second])
            .unwrap()
            .encode_to_bytes()
            .unwrap();
        let early = wrap_red_packet(&parity, red_pt, &[]).unwrap();
        engine
            .handle_incoming_whep_rtp(now, early, false, TapUnitId(1))
            .unwrap();
        let track = engine.media.receive_track(true).unwrap();
        assert_eq!(track.ingest.primary_ssrc(), None);
        assert!(engine.media_deadline().is_none());

        let (present, late) = if lose_first {
            (second, first)
        } else {
            (first, second)
        };
        let bare = vp8_packet(pt, ssrc, 2, 12600);
        let lost = vp8_packet(pt, ssrc, 3, 14400);
        let last = vp8_packet(pt, ssrc, 4, 16200);
        let embedded = generate_ulpfec(&[&bare, &lost])
            .unwrap()
            .encode_to_bytes()
            .unwrap();
        for packet in [
            wrap_red_packet(&present, red_pt, &[]).unwrap(),
            late,
            bare,
            wrap_red_packet(&last, red_pt, &[(117, 1800, &embedded)]).unwrap(),
        ] {
            let unit = TapUnitId(u64::from(packet.header.sequence_number));
            engine
                .handle_incoming_whep_rtp(now, packet, false, unit)
                .unwrap();
        }
        let mut pts = Vec::new();
        while let Some(event) = engine.pop_event() {
            if let WebRtcClientEvent::MediaFrame(item) = event
                && matches!(item.frame, MediaFrame::Video { .. })
            {
                pts.push(item.frame.get_presentation_timestamp_ms());
            }
        }
        assert_eq!(pts, [0, 20, 40, 60, 80], "lose_first={lose_first}");
        assert_eq!(engine.rtp_sequence_gaps(), 0);
        assert!(engine.media_deadline().is_none());
        let track = engine.media.receive_track(true).unwrap();
        let stats = track.fec_rx.as_ref().unwrap().stats();
        assert_eq!((stats.fec_packets_rx, stats.fec_repaired_pkts), (2, 2));
    }
}

#[test]
fn whep_red_rejects_invalid_primaries_and_isolates_source_changes() {
    use rtp_formats::codec::{red::wrap_red_packet, ulpfec::generate_ulpfec};

    let tap = MemoryTap::new();
    let (mut engine, now, pt, first) = whep_red_receiver(tap.clone());
    let second = first.wrapping_add(7);
    let red_pt = PayloadType::try_from(116).unwrap();
    let red = |p: &RtpTrivialPacket| wrap_red_packet(p, red_pt, &[]).unwrap();
    let initial = vp8_packet(pt, first, 10, 9000);
    let replacement = vp8_packet(pt, second, 10, 18000);
    let lost = vp8_packet(pt, second, 11, 19800);
    let mut parity = vp8_packet(117, second, 12, 19800);
    parity.header.marker = false;
    parity.payload = generate_ulpfec(&[&replacement, &lost])
        .unwrap()
        .encode_to_bytes()
        .unwrap();
    let wrong = vp8_packet(111, first, 10, 9000);
    let invalid = wrap_red_packet(&wrong, red_pt, &[(117, 0, &parity.payload)]).unwrap();
    let malformed = wrap_red_packet(&replacement, red_pt, &[(117, 0, &[0])]).unwrap();
    for packet in [
        invalid,
        malformed,
        red(&parity),
        red(&vp8_packet(111, second, 10, 18000)),
    ] {
        engine
            .handle_incoming_whep_rtp(now, packet, false, TapUnitId(1))
            .unwrap();
        let track = engine.media.receive_track(true).unwrap();
        assert_eq!(track.remote_ssrc, Some(first));
        assert_eq!(track.ingest.primary_ssrc(), None);
        assert_eq!(track.fec_rx.as_ref().unwrap().stats(), Default::default());
    }

    for packet in [
        red(&initial),
        red(&replacement),
        red(&vp8_packet(pt, first, 11, 10800)), // retired source
        red(&parity),
        vp8_packet(pt, second, 13, 21600),
    ] {
        let unit = TapUnitId(u64::from(packet.header.sequence_number));
        engine
            .handle_incoming_whep_rtp(now, packet, false, unit)
            .unwrap();
    }
    let track = engine.media.receive_track(true).unwrap();
    assert_eq!(track.remote_ssrc, Some(second));
    assert_eq!(track.ingest.primary_ssrc(), Some(second));
    let stats = track.fec_rx.as_ref().unwrap().stats();
    assert_eq!((stats.fec_packets_rx, stats.fec_repaired_pkts), (1, 1));
    assert!(engine.media_deadline().is_none());
    let mut samples = 0;
    while let Some(event) = engine.pop_event() {
        if let WebRtcClientEvent::MediaFrame(item) = event
            && matches!(item.frame, MediaFrame::Video { .. })
        {
            samples += 1;
        }
    }
    assert_eq!(samples, 4);
    assert_eq!(engine.rtp_sequence_gaps(), 0);
    assert!(
        !tap.snapshot()
            .iter()
            .any(|(_, ev)| matches!(ev, TapEvent::Qos(TapQosEvent::SequenceGap { .. })))
    );
}

fn whep_startup_playout(announced: bool) -> client_utils::sink::RtpPlayout {
    use client_utils::sink::{RtpPlayout, RtpPlayoutTrack};

    RtpPlayout::new(
        RtpPlayoutTrack::new(announced.then_some(1), 48_000),
        RtpPlayoutTrack::new(announced.then_some(2), 90_000),
        super::RTCP_REPORT_INTERVAL,
    )
}

fn whep_startup_sr(
    ssrc: u32,
    ts: u32,
    cname: &str,
) -> rtp_formats::rtcp::compound_packet::RtcpCompoundPacket {
    use rtp_formats::rtcp::{
        RtcpPacket, compound_packet::RtcpCompoundPacket, sdes::RtcpSourceDescriptionPacket,
        sender_report::RtcpSenderReport,
    };

    RtcpCompoundPacket::builder()
        .packet(RtcpPacket::SenderReport(
            RtcpSenderReport::builder()
                .ssrc(ssrc)
                .ntp((10u64 << 32).into())
                .rtp_timestamp(ts)
                .build(),
        ))
        .packet(RtcpPacket::SourceDescription(
            RtcpSourceDescriptionPacket::builder()
                .cname(ssrc, cname.to_owned())
                .unwrap()
                .build()
                .unwrap(),
        ))
        .build()
        .unwrap()
}

fn whep_startup_pair(
    playout: &mut client_utils::sink::RtpPlayout,
    received_at: Instant,
    output: &mut std::collections::VecDeque<client_utils::sink::SequencedMediaFrame>,
) {
    for (ssrc, timestamp, frame) in [(1, 1200, playout_audio(0)), (2, 90_000, playout_video(0))] {
        playout.push(
            client_utils::sink::SequencedMediaFrame {
                frame_seq: u64::from(ssrc),
                received_at,
                frame,
            },
            Some(ssrc),
            Some(timestamp),
            output,
        );
    }
}

#[test]
fn whep_changed_cname_cannot_reassociate_a_sampled_ssrc_with_a_new_sender() {
    use client_utils::sink::{RtpSync, RtpSyncFallback};
    let now = Instant::now();
    let mut playout = whep_startup_playout(true);
    let mut output = std::collections::VecDeque::new();
    whep_startup_pair(&mut playout, now, &mut output);
    playout.on_report(now, &whep_startup_sr(1, 1200, "old"), &mut output);
    playout.on_report(now, &whep_startup_sr(2, 90_000, "new"), &mut output);
    assert!(output.is_empty());
    playout.on_report(now, &whep_startup_sr(1, 0, "new"), &mut output);
    assert_eq!(
        playout.sync(),
        Some(RtpSync::Fallback {
            reason: RtpSyncFallback::SourceChanged
        })
    );
    playout.on_report(now, &whep_startup_sr(2, 91_800, "new"), &mut output);
    playout.finish(&mut output);
    assert_eq!(
        output
            .iter()
            .map(|item| (item.frame_seq, item.frame.get_presentation_timestamp_ns()))
            .collect::<Vec<_>>(),
        [(1, 0), (2, 0)]
    );
    assert!(playout.deadline().is_none());
}

#[test]
fn whep_transport_error_preserves_the_complete_playout_prefix_once() {
    let mut pair = connect_whep_av(client_utils::tap::NoopTap);
    pair.srv_engine
        .push_egress_frame(pair.now, playout_audio(0))
        .unwrap();
    while let Some(tx) = pair.srv_engine.pop_transmit() {
        if let Some(packet) = tx.history {
            pair.srv_engine.record_sent_rtp(&packet, pair.now);
            pair.cli_engine
                .handle_packet(pair.now, TransportId::UdpV4, pair.srv_addr, &tx.bytes)
                .unwrap();
        }
    }
    assert_eq!(
        pair.cli_engine.rtp_sync(),
        Some(client_utils::sink::RtpSync::Waiting)
    );
    assert!(
        !pair
            .cli_engine
            .events
            .iter()
            .any(|e| matches!(e, WebRtcClientEvent::MediaFrame(_)))
    );
    let prefix = pair.cli_engine.take_playout_prefix();
    assert_eq!(
        prefix
            .iter()
            .filter(|item| matches!(item.frame, MediaFrame::Audio { .. }))
            .count(),
        1
    );
    assert!(pair.cli_engine.take_playout_prefix().is_empty());
}

#[test]
fn whep_changed_cname_after_live_audio_cannot_retime_the_first_video() {
    use client_utils::sink::{RtpSync, RtpSyncFallback};
    use webrtc_proto::peer::ReceivedMedia;
    use wire_codec::WireEncode;

    let mut pair = connect_whep_av(client_utils::tap::NoopTap);
    let send = |pair: &mut WhepPair<_>, frame| {
        pair.srv_engine.push_egress_frame(pair.now, frame).unwrap();
        let mut primary = None;
        while let Some(tx) = pair.srv_engine.pop_transmit() {
            if let Some(packet) = tx.history {
                pair.srv_engine.record_sent_rtp(&packet, pair.now);
                primary = Some((packet.header.ssrc, packet.header.timestamp));
                pair.cli_engine
                    .handle_packet(pair.now, TransportId::UdpV4, pair.srv_addr, &tx.bytes)
                    .unwrap();
            }
        }
        primary.unwrap()
    };
    let report = |pair: &mut WhepPair<_>, ssrc, timestamp, name| {
        let raw = whep_startup_sr(ssrc, timestamp, name)
            .encode_to_bytes()
            .unwrap();
        pair.cli_engine
            .handle_media(
                pair.now,
                ReceivedMedia {
                    transport_id: TransportId::UdpV4,
                    src_addr: pair.srv_addr,
                    raw_len: raw.len(),
                    is_rtcp: true,
                    plaintext: Ok(raw.to_vec()),
                },
            )
            .unwrap();
    };
    let drain = |pair: &mut WhepPair<_>| {
        std::iter::from_fn(|| pair.cli_engine.pop_event())
            .filter_map(|event| match event {
                WebRtcClientEvent::MediaFrame(item)
                    if matches!(
                        item.frame,
                        MediaFrame::Audio { .. } | MediaFrame::Video { .. }
                    ) =>
                {
                    Some((
                        item.frame_seq,
                        item.frame.is_video(),
                        item.frame.get_presentation_timestamp_ns(),
                    ))
                }
                _ => None,
            })
            .collect::<Vec<_>>()
    };

    let (audio, audio_ts) = send(&mut pair, playout_audio(0));
    report(&mut pair, audio, audio_ts, "old");
    pair.now = pair.cli_engine.playout.deadline().unwrap();
    pair.cli_engine.handle_timeout(pair.now).unwrap();
    let prefix = drain(&mut pair);
    assert!(matches!(prefix.as_slice(), [(_, false, 0)]));
    pair.now += Duration::from_millis(10);
    let (video, video_ts) = send(&mut pair, playout_video(25));
    report(&mut pair, video, video_ts, "new");
    assert!(drain(&mut pair).is_empty());
    report(&mut pair, audio, audio_ts.wrapping_add(1200), "new");
    assert_eq!(
        pair.cli_engine.rtp_sync(),
        Some(RtpSync::Fallback {
            reason: RtpSyncFallback::SourceChanged
        })
    );
    let suffix = drain(&mut pair);
    assert!(matches!(suffix.as_slice(), [(seq, true, 0)] if *seq > prefix[0].0));
    assert!(pair.cli_engine.playout.deadline().is_none());
}

#[test]
fn whep_early_sender_reports_expire_independently_before_the_first_au() {
    use client_utils::sink::RtpSync;
    let now = Instant::now();
    let wait = super::RTCP_REPORT_INTERVAL;
    let later = now + Duration::from_millis(30);
    for announced in [false, true] {
        let mut playout = whep_startup_playout(announced);
        let mut output = std::collections::VecDeque::new();
        playout.on_report(now, &whep_startup_sr(1, 2160, "pair"), &mut output);
        playout.on_report(later, &whep_startup_sr(2, 90_000, "pair"), &mut output);
        assert_eq!(playout.deadline(), Some(now + wait));
        playout.expire(now + wait, &mut output);
        assert_eq!(playout.deadline(), Some(later + wait));
        whep_startup_pair(&mut playout, now + wait, &mut output);
        assert_eq!(playout.sync(), Some(RtpSync::Waiting));
        assert!(output.is_empty());
        assert_eq!(playout.deadline(), Some(now + wait + wait));
        playout.on_report(later + wait, &whep_startup_sr(1, 0, "pair"), &mut output);
        assert_eq!(
            playout.sync(),
            Some(RtpSync::Aligned {
                audio_minus_video_ns: 25_000_000
            })
        );
        assert_eq!(
            output
                .iter()
                .map(|item| (item.frame_seq, item.frame.get_presentation_timestamp_ns()))
                .collect::<Vec<_>>(),
            [(1, 25_000_000), (2, 0)]
        );
        assert!(playout.deadline().is_none());
    }
}

#[test]
fn whep_unsampled_identity_can_change_but_a_duplicate_sr_cannot_extend_its_lease() {
    use client_utils::sink::RtpSync;

    let now = Instant::now();
    let wait = super::RTCP_REPORT_INTERVAL;
    let later = now + Duration::from_millis(30);
    let mut playout = whep_startup_playout(true);
    let mut output = std::collections::VecDeque::new();
    playout.on_report(now, &whep_startup_sr(1, 1200, "old"), &mut output);
    playout.on_report(later, &whep_startup_sr(1, 0, "pair"), &mut output);
    playout.on_report(
        later + Duration::from_millis(1),
        &whep_startup_sr(1, 2160, "pair"),
        &mut output,
    );
    assert_eq!(playout.deadline(), Some(later + wait));
    whep_startup_pair(&mut playout, now + wait, &mut output);
    playout.on_report(now + wait, &whep_startup_sr(2, 90_000, "pair"), &mut output);
    assert_eq!(
        playout.sync(),
        Some(RtpSync::Aligned {
            audio_minus_video_ns: 25_000_000
        })
    );
    assert_eq!(output.len(), 2);
}

#[test]
fn whep_bye_retires_the_sample_and_late_reports_cannot_retime_it() {
    use client_utils::sink::RtpSync;
    use rtp_formats::rtcp::{RtcpPacket, bye::RtcpByePacket, compound_packet::RtcpCompoundPacket};

    let now = Instant::now();
    let mut playout = whep_startup_playout(true);
    let mut output = std::collections::VecDeque::new();
    whep_startup_pair(&mut playout, now, &mut output);
    playout.on_report(now, &whep_startup_sr(1, 0, "old"), &mut output);
    let bye = RtcpCompoundPacket::builder()
        .packet(RtcpPacket::Bye(
            RtcpByePacket::builder().ssrc(1).build().unwrap(),
        ))
        .build_reduced()
        .unwrap();
    playout.on_report(now, &bye, &mut output);
    assert_eq!(playout.sync(), Some(RtpSync::Waiting));
    assert!(playout.deadline().is_none());
    playout.on_report(now, &whep_startup_sr(2, 90_000, "old"), &mut output);
    assert_eq!(playout.sync(), Some(RtpSync::Waiting));
    assert_eq!(
        output
            .iter()
            .map(|item| (item.frame_seq, item.frame.get_presentation_timestamp_ns()))
            .collect::<Vec<_>>(),
        [(1, 0), (2, 0)]
    );
}

#[test]
fn whep_report_at_the_media_deadline_does_not_reopen_or_extend_the_prefix() {
    use client_utils::sink::{RtpSync, RtpSyncFallback};

    let now = Instant::now();
    let deadline = now + super::RTCP_REPORT_INTERVAL;
    let mut playout = whep_startup_playout(false);
    let mut output = std::collections::VecDeque::new();
    whep_startup_pair(&mut playout, now, &mut output);
    playout.on_report(
        deadline - Duration::from_millis(1),
        &whep_startup_sr(1, 0, "pair"),
        &mut output,
    );
    assert!(output.is_empty());
    assert_eq!(playout.deadline(), Some(deadline));
    playout.on_report(deadline, &whep_startup_sr(2, 90_000, "pair"), &mut output);
    assert_eq!(
        playout.sync(),
        Some(RtpSync::Fallback {
            reason: RtpSyncFallback::Deadline
        })
    );
    assert!(playout.deadline().is_none());
    assert_eq!(
        output
            .iter()
            .map(|item| (item.frame_seq, item.frame.get_presentation_timestamp_ns()))
            .collect::<Vec<_>>(),
        [(1, 0), (2, 0)]
    );
}

#[test]
fn missing_reports_release_the_original_prefix_at_the_playout_capacity() {
    use client_utils::sink::{
        RtpPlayout, RtpPlayoutTrack, RtpSync, RtpSyncFallback, SequencedMediaFrame,
    };
    let mut playout = RtpPlayout::new(
        RtpPlayoutTrack::new(Some(1), 48_000),
        RtpPlayoutTrack::new(Some(2), 90_000),
        Duration::from_secs(1),
    );
    let received_at = Instant::now();
    let mut output = std::collections::VecDeque::<SequencedMediaFrame>::new();
    let max_frames = media_core::delivery::DeliveryPolicy::live()
        .limits()
        .max_frames();
    for seq in 0..=max_frames {
        let frame_seq = seq as u64;
        let (ssrc, frame) = if seq == 0 {
            (2, playout_video(0))
        } else {
            (1, playout_audio(frame_seq * 20))
        };
        assert!(output.is_empty());
        playout.push(
            SequencedMediaFrame {
                frame_seq,
                received_at,
                frame,
            },
            Some(ssrc),
            Some((seq as u32).wrapping_mul(960)),
            &mut output,
        );
    }
    assert_eq!(
        playout.sync(),
        Some(RtpSync::Fallback {
            reason: RtpSyncFallback::Capacity
        })
    );
    assert!(playout.deadline().is_none());
    assert_eq!(output.len(), max_frames + 1);
    for (seq, item) in output.iter().enumerate() {
        assert_eq!(item.frame_seq, seq as u64);
        assert_eq!(
            item.frame.get_presentation_timestamp_ns(),
            seq as u64 * 20_000_000
        );
    }
}

#[test]
fn whip_first_dtmf_sender_report_uses_the_common_media_clock() {
    check_first_dtmf_sender_report(true);
}

#[test]
fn whep_first_dtmf_sender_report_uses_the_common_media_clock() {
    check_first_dtmf_sender_report(false);
}

fn check_first_dtmf_sender_report(whip: bool) {
    use client_utils::tap::{TapDir, TapTransportKind};
    use rtp_formats::{
        payload_types::RtpAudioCodec,
        rtcp::{RtcpPacket, compound_packet::RtcpCompoundPacket},
    };
    use wire_codec::WireDecode;

    let WhepPair {
        mut cli_engine,
        mut srv_engine,
        srv_addr,
        now,
        ..
    } = connect_whep_av(MemoryTap::new());
    if whip {
        // Reuse the established ICE/DTLS transport, with a fresh WHIP
        // publisher and its own negotiated SSRCs, sequence spaces and tap.
        let ice = cli_engine.transport.ice_mut();
        let negotiated = build_whip_client_offer(WhipClientOfferParams {
            local_ufrag: ice.local_ufrag(),
            local_pwd: ice.local_pwd(),
            cert_fingerprint: &cli_engine.cert.sha256_fingerprint,
            local_candidates: &[],
            stream_id: "dtmf-clock",
            video_codec: Some(RtpVideoCodec::Vp8),
            video_fmtp: None,
            enable_video_rtx: false,
            simulcast_layers: &[],
            audio_codec: Some(RtpAudioCodec::Opus),
            enable_trickle: false,
        })
        .unwrap();
        cli_engine.mux_engine = RtpMuxedEngine::with_clock_anchor(cli_engine.clock_anchor);
        cli_engine.media =
            ClientMedia::new(now, &negotiated, &mut cli_engine.mux_engine, 1200).unwrap();
        cli_engine.negotiated = negotiated;
    }
    let tone = MediaFrame::Metadata {
        timestamp_nano: 1_000_000_000,
        metadata: Box::new(media_core::StreamMetadata {
            dtmf: Some(media_core::DtmfEventInfo {
                event: 5,
                volume_dbm0: 10,
                duration_ticks: 960,
                clock_rate: 48_000,
                end: true,
            }),
            ..Default::default()
        }),
    };
    // Video and the tone share a PTS. Audio's first transport write is 80 ms
    // later, and the first Opus AU arrives after the automatic initial SR.
    // Exclude the WHEP handshake's initial reduced-size keyframe request.
    let setup_events = cli_engine.tap().len();
    let mut packets = Vec::new();
    for (ms, frame) in [
        (0, playout_video(1000)),
        (80, tone),
        (100, playout_audio(1020)),
    ] {
        let at = now + Duration::from_millis(ms);
        if whip {
            cli_engine.push_media_frame(at, frame).unwrap();
            while let Some(tx) = cli_engine.pop_transmit() {
                if let Some(rtp) = tx.history {
                    cli_engine.record_sent_rtp(&rtp, at);
                    packets.push(rtp.header);
                }
            }
            cli_engine.handle_timeout(at).unwrap();
        } else {
            srv_engine.push_egress_frame(at, frame).unwrap();
            while let Some(tx) = srv_engine.pop_transmit() {
                if let Some(rtp) = tx.history {
                    srv_engine.record_sent_rtp(&rtp, at);
                    packets.push(rtp.header);
                }
            }
            srv_engine.handle_timeout(at).unwrap();
            while let Some(tx) = srv_engine.pop_transmit() {
                if rtp_session::mux::is_rtcp_packet(&tx.bytes) {
                    cli_engine
                        .handle_packet(at, TransportId::UdpV4, srv_addr, &tx.bytes)
                        .unwrap();
                }
            }
        }
    }
    let [video, tone, repeat, last, opus] = packets.as_slice() else {
        panic!("expected one video, three tone and one Opus packet");
    };
    assert_ne!(tone.ssrc, video.ssrc);
    assert_eq!(tone.ssrc, opus.ssrc);
    assert_ne!(tone.payload_type(), opus.payload_type());
    assert_eq!(
        (repeat.timestamp, last.timestamp),
        (tone.timestamp, tone.timestamp)
    );
    assert_eq!(opus.timestamp.wrapping_sub(tone.timestamp), 960);
    let mut reports = Vec::new();
    for (at, event) in cli_engine.tap().snapshot().into_iter().skip(setup_events) {
        if let TapEvent::TransportUnit {
            direction,
            kind: TapTransportKind::Rtcp { .. },
            payload,
            ..
        } = event
            && direction == if whip { TapDir::Tx } else { TapDir::Rx }
        {
            let compound = RtcpCompoundPacket::decode_exact(payload).unwrap();
            if let RtcpPacket::SenderReport(report) = &compound.packets()[0]
                && report.sender_ssrc == tone.ssrc
            {
                reports.push((
                    at.duration_since(now),
                    report.sender_info.sender_packet_count,
                    report
                        .sender_info
                        .rtp_timestamp
                        .wrapping_sub(tone.timestamp),
                ));
            }
        }
    }
    assert_eq!(reports, [(Duration::from_millis(80), 3, 3840)]);
}

#[test]
fn whep_reordered_sender_reports_and_late_fallback_preserve_the_delivered_prefix() {
    for (late, video_delay_ms, phase_ms) in [
        (false, 510, 23),
        (true, 510, 23),
        // The first live IDR arrives after the audio prefix's deadline.
        (false, 1561, 1526),
        (true, 1561, 1526),
    ] {
        let WhepPair {
            mut cli_engine,
            mut srv_engine,
            srv_addr,
            mut now,
            ..
        } = connect_whep_av(client_utils::tap::NoopTap);
        let mut reports = Vec::new();
        let mut audio_times = Vec::new();
        let mut last_seq = None;
        for (i, frame) in [playout_audio(1000), playout_video(1000 + phase_ms)]
            .into_iter()
            .enumerate()
        {
            // Make the two socket writes very different from the media phase.
            now += Duration::from_millis(if i == 0 { 10 } else { video_delay_ms });
            if i == 1 && video_delay_ms > 1000 {
                let deadline = cli_engine.playout.deadline().unwrap();
                assert!(deadline < now);
                cli_engine.handle_timeout(deadline).unwrap();
                assert!(cli_engine.playout.deadline().is_none());
                while let Some(ev) = cli_engine.pop_event() {
                    if let WebRtcClientEvent::MediaFrame(item) = ev {
                        assert!(item.frame.is_audio());
                        last_seq = Some(item.frame_seq);
                        if !item.frame.is_sequence_header() {
                            audio_times.push(item.frame.get_presentation_timestamp_ns());
                        }
                    }
                }
                assert_eq!(audio_times, [0]);
            }
            srv_engine.push_egress_frame(now, frame).unwrap();
            while let Some(tx) = srv_engine.pop_transmit() {
                if let Some(packet) = tx.history {
                    srv_engine.record_sent_rtp(&packet, now);
                    cli_engine
                        .handle_packet(now, TransportId::UdpV4, srv_addr, &tx.bytes)
                        .unwrap();
                }
            }
            assert!(
                srv_engine
                    .poll_timeout()
                    .is_some_and(|deadline| deadline <= now)
            );
            srv_engine.handle_timeout(now).unwrap();
            while let Some(tx) = srv_engine.pop_transmit() {
                if rtp_session::mux::is_rtcp_packet(&tx.bytes) {
                    reports.push(tx.bytes);
                }
            }
        }
        assert!(!reports.is_empty());
        let deadline = cli_engine
            .playout
            .deadline()
            .expect("waiting for A/V reports");
        assert_eq!(
            cli_engine.rtp_sync(),
            Some(client_utils::sink::RtpSync::Waiting)
        );
        assert!(deadline > now);
        while let Some(ev) = cli_engine.pop_event() {
            assert!(!matches!(ev, WebRtcClientEvent::MediaFrame(_)));
        }
        if late {
            now = deadline;
            cli_engine.handle_timeout(now).unwrap();
            assert!(cli_engine.playout.deadline().is_none());
        }
        for bytes in reports.iter().rev() {
            cli_engine
                .handle_packet(now, TransportId::UdpV4, srv_addr, bytes)
                .unwrap();
        }
        assert!(cli_engine.playout.deadline().is_none());
        now += Duration::from_millis(20);
        srv_engine
            .push_egress_frame(now, playout_video(1040 + phase_ms))
            .unwrap();
        while let Some(tx) = srv_engine.pop_transmit() {
            if tx.is_media {
                cli_engine
                    .handle_packet(now, TransportId::UdpV4, srv_addr, &tx.bytes)
                    .unwrap();
            }
        }
        let mut video_times = Vec::new();
        while let Some(ev) = cli_engine.pop_event() {
            if let WebRtcClientEvent::MediaFrame(item) = ev {
                assert!(
                    last_seq
                        .replace(item.frame_seq)
                        .is_none_or(|last| last < item.frame_seq)
                );
                let pts = item.frame.get_presentation_timestamp_ns();
                match item.frame {
                    MediaFrame::Video { .. } => video_times.push(pts),
                    MediaFrame::Audio { .. } => audio_times.push(pts),
                    _ => {}
                }
            }
        }
        assert_eq!(audio_times, [0]);
        assert_eq!(video_times.len(), 2);
        assert_eq!(video_times[1] - video_times[0], 40_000_000);
        let expected = if late { 0 } else { phase_ms * 1_000_000 };
        use client_utils::sink::{RtpSync, RtpSyncFallback};
        assert_eq!(
            cli_engine.rtp_sync(),
            Some(if late {
                RtpSync::Fallback {
                    reason: RtpSyncFallback::Deadline,
                }
            } else {
                RtpSync::Aligned {
                    audio_minus_video_ns: -(video_times[0] as i64),
                }
            })
        );
        assert!(
            video_times[0].abs_diff(expected) <= 16_000,
            "{video_times:?}"
        );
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

fn video_fragment(
    pt: u8,
    ssrc: u32,
    seq: u16,
    timestamp: u32,
    marker: bool,
    payload: &[u8],
) -> RtpTrivialPacket {
    let mut packet = vp8_packet(pt, ssrc, seq, timestamp);
    packet.header.marker = marker;
    packet.payload = Bytes::copy_from_slice(payload);
    packet
}

#[test]
fn whep_reordered_padding_and_media_do_not_leave_phantom_missing_fragments() {
    let (mut engine, now) = whep_rtx_receiver(Some(43));
    let video = engine.negotiated().video.as_ref().unwrap();
    let (pt, ssrc) = (video.payload_type, video.remote_ssrc.unwrap());
    let fragment = |seq, end, payload: &[u8]| video_fragment(pt, ssrc, seq, 100, end, payload);
    for packet in [
        fragment(10, false, &[0x10, 0x10, 0, 0, 0x9d, 1, 0x2a]),
        fragment(13, false, &[0, 0x42]),
        whep_padding(pt, ssrc, 11),
        fragment(12, false, &[0, 0x40, 1, 0xf0, 0]),
        fragment(14, true, &[0, 0x42, 0x42, 0x42]),
        vp8_packet(pt, ssrc, 16, 200),
        whep_padding(pt, ssrc, 15),
    ] {
        receive_whep(&mut engine, now, packet);
    }
    assert_eq!(engine.media_deadline(), None);
    let mut gaps = Vec::new();
    let mut frames = Vec::new();
    for (_, event) in engine.tap.snapshot() {
        match event {
            TapEvent::Qos(TapQosEvent::SequenceGap {
                expected_seq,
                actual_seq,
                ..
            }) => {
                gaps.push((expected_seq, actual_seq));
            }
            TapEvent::Qos(TapQosEvent::FrameLineage {
                units,
                missing_fragments,
                is_keyframe: true,
                ..
            }) => {
                assert_eq!(missing_fragments, 0);
                frames.push(units.into_iter().map(|unit| unit.0).collect::<Vec<_>>());
            }
            _ => {}
        }
    }
    // Arrival gaps are observable. Only the ordered media bytes contribute
    // to a picture, even when a later probe releases the next picture.
    assert_eq!(gaps, [(11, 13), (15, 16)]);
    assert_eq!(frames, [vec![10, 12, 13, 14], vec![16]]);
    let delivered = std::iter::from_fn(|| engine.pop_event())
        .filter(|event| matches!(event, WebRtcClientEvent::MediaFrame(item) if matches!(item.frame, MediaFrame::Video { .. })))
        .count();
    assert_eq!(delivered, 2);
    assert_eq!(engine.rtp_sequence_gaps(), 0);
}

#[test]
fn lineage_distinguishes_inband_config_and_consumes_repaired_frame_once() {
    use rtp_formats::codec::rtx::wrap_rtx_packet;

    let (mut engine, now) = whep_rtx_receiver(Some(43));
    let video = engine.negotiated().video.as_ref().unwrap();
    let (pt, ssrc) = (video.payload_type, video.remote_ssrc.unwrap());
    let rtx_pt = PayloadType::try_from(video.rtx.unwrap().payload_type).unwrap();
    let fragment = |seq, end, payload: &[u8]| video_fragment(pt, ssrc, seq, 20, end, payload);
    let middle = fragment(0, false, &[0, 0x40, 1, 0xf0, 0]);
    for packet in [
        fragment(u16::MAX, false, &[0x10, 0x10, 0, 0, 0x9d, 1, 0x2a]),
        fragment(1, true, &[0, 0x42, 0x42, 0x42, 0x42]),
        wrap_rtx_packet(&middle, rtx_pt, 43, 12),
        wrap_rtx_packet(&middle, rtx_pt, 43, 13),
    ] {
        receive_whep(&mut engine, now, packet);
    }
    let mut gaps = Vec::new();
    let mut frames = Vec::new();
    for (_, event) in engine.tap.snapshot() {
        match event {
            TapEvent::Qos(TapQosEvent::SequenceGap {
                expected_seq,
                actual_seq,
                ..
            }) => {
                gaps.push((expected_seq, actual_seq));
            }
            TapEvent::Qos(TapQosEvent::FrameLineage {
                frame_seq,
                units,
                missing_fragments,
                ..
            }) => {
                assert_eq!(missing_fragments, 0);
                frames.push((frame_seq, units.to_vec()));
            }
            _ => {}
        }
    }
    assert_eq!(gaps, [(0, 1)]);
    let emitted = std::iter::from_fn(|| engine.pop_event())
        .filter_map(|event| match event {
            WebRtcClientEvent::MediaFrame(frame) => Some(frame),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(emitted.len(), 2);
    assert!(matches!(emitted[0].frame, MediaFrame::VideoConfig { .. }));
    assert!(matches!(emitted[1].frame, MediaFrame::Video { .. }));
    // An inferred configuration may use cached parameters. Only the AU is
    // attributed to these ordered packet bytes, once across sequence wrap.
    assert_eq!(
        frames,
        [
            (emitted[0].frame_seq, vec![]),
            (
                emitted[1].frame_seq,
                vec![TapUnitId(u64::from(u16::MAX)), TapUnitId(12), TapUnitId(1)]
            ),
        ]
    );
}

#[test]
fn whep_keeps_picture_origin_completeness_separate_from_repaired_media() {
    use client_utils::tap::{TapFrameSource, TapRtpVideoRecord};

    for repair in [false, true] {
        let tap = MemoryTap::new();
        let WhepPair {
            mut cli_engine,
            now,
            ..
        } = connect_whep_with_options(
            1200,
            false,
            true,
            false,
            RtpVideoCodec::H264,
            OfferExtensions::default(),
            tap.clone(),
        );
        let (pt, ssrc) = enable_whep_red(&mut cli_engine);
        let mut receive = |packet, unit| {
            cli_engine
                .handle_incoming_whep_rtp(now, packet, false, TapUnitId(unit))
                .unwrap();
        };
        let fragment = |seq, marker, data: &[u8]| video_fragment(pt, ssrc, seq, 300, marker, data);
        receive(
            video_fragment(
                pt,
                ssrc,
                10,
                100,
                true,
                &[0x67, 0x42, 0, 0x1e, 0xda, 5, 7, 0xe4],
            ),
            1,
        );
        receive(
            video_fragment(pt, ssrc, 11, 200, true, &[0x68, 0xce, 0x3c, 0x80]),
            2,
        );
        receive(fragment(12, false, &[0x7c, 0x85, 0xb8]), 3);
        if repair {
            let middle = fragment(13, false, &[0x7c, 0x05, 0x4a]);
            receive(fragment(14, true, &[0x7c, 0x45, 0x80]), 5);
            receive(whep_parity(false, 15, &[&middle]), 6);
        } else {
            receive(fragment(13, true, &[0x7c, 0x45, 0x4a, 0x80]), 5);
        }
        let result = tap.snapshot().into_iter().find_map(|(_, event)| {
            if let TapEvent::Qos(TapQosEvent::FrameLineage {
                source: Some(TapFrameSource::RtpVideo(source)),
                units,
                missing_fragments,
                ..
            }) = event
                && let TapRtpVideoRecord::Picture { incomplete, .. } = source.record
            {
                Some((units, missing_fragments, incomplete))
            } else {
                None
            }
        });
        let (units, missing, incomplete) = result.expect("complete IDR");
        assert_eq!(units.as_slice(), &[TapUnitId(3), TapUnitId(5)]);
        assert_eq!(missing, 0);
        assert_eq!(incomplete, repair);
    }
}

#[test]
fn whep_parameter_origins_never_assign_recovered_sps_bytes_to_the_parity_packet() {
    use client_utils::tap::{TapFrameSource, TapRtpParameter, TapRtpVideoRecord};

    for fragmented in [false, true] {
        let tap = MemoryTap::new();
        let WhepPair {
            mut cli_engine,
            now,
            ..
        } = connect_whep_with_options(
            1200,
            false,
            true,
            false,
            RtpVideoCodec::H264,
            OfferExtensions::default(),
            tap.clone(),
        );
        let (pt, ssrc) = enable_whep_red(&mut cli_engine);
        let sps = |seq, marker, body: &[u8]| video_fragment(pt, ssrc, seq, 100, marker, body);
        let mut receive = |packet, unit| {
            cli_engine
                .handle_incoming_whep_rtp(now, packet, false, TapUnitId(unit))
                .unwrap();
        };
        let next = if fragmented {
            receive(sps(10, false, &[0x7c, 0x87, 0x42, 0]), 40);
            let middle = sps(11, false, &[0x7c, 7, 0x1e, 0xda, 5]);
            receive(sps(12, true, &[0x7c, 0x47, 7, 0xe4]), 41);
            receive(whep_parity(false, 13, &[&middle]), 42);
            14
        } else {
            let first = sps(10, true, &[0x67, 0x42, 0, 0x1e, 0xda, 5, 7, 0xe4]);
            receive(whep_parity(false, 11, &[&first]), 42);
            12
        };
        receive(
            video_fragment(pt, ssrc, next, 200, true, &[0x68, 0xce, 0x3c, 0x80]),
            43,
        );
        receive(
            video_fragment(pt, ssrc, next + 1, 300, true, &[0x65, 0xb8, 0x4a, 0x80]),
            44,
        );
        let (units, source) = tap
            .snapshot()
            .into_iter()
            .find_map(|(_, event)| match event {
                TapEvent::Qos(TapQosEvent::FrameLineage {
                    source: Some(TapFrameSource::RtpVideo(source)),
                    units,
                    missing_fragments: 0,
                    ..
                }) if source.record == TapRtpVideoRecord::Configuration => Some((units, source)),
                _ => None,
            })
            .expect("the repaired configuration was released");
        assert_eq!(source.table, TapUnitId(if fragmented { 40 } else { 42 }));
        assert!(!units.contains(&TapUnitId(42)));
        if fragmented {
            assert_eq!(
                units.as_slice(),
                [TapUnitId(40), TapUnitId(41), TapUnitId(43)]
            );
            assert!(matches!(&source.parameters[0].1,
                TapRtpParameter::Packets { units, incomplete: true, .. }
                    if units.as_slice() == [TapUnitId(40), TapUnitId(41)]));
        } else {
            assert_eq!(units.as_slice(), [TapUnitId(43)]);
            assert_eq!(source.parameters[0].1, TapRtpParameter::NoUniquePacket);
        }
    }
}

#[test]
fn whep_parameter_origins_use_only_the_admitted_rtx_fragment() {
    use client_utils::tap::{
        TapDir, TapFrameSource, TapRtpParameter, TapRtpVideoRecord, TapTransportKind,
    };
    use rtp_formats::codec::rtx::wrap_rtx_packet;

    let tap = MemoryTap::new();
    let WhepPair {
        mut cli_engine,
        now,
        srv_addr,
        ..
    } = connect_whep_with_options(
        1200,
        false,
        true,
        false,
        RtpVideoCodec::H264,
        OfferExtensions::default(),
        tap.clone(),
    );
    let video = cli_engine.negotiated().video.as_ref().unwrap();
    let (pt, ssrc) = (video.payload_type, video.remote_ssrc.unwrap());
    let rtx = video.rtx.unwrap();
    let fragment =
        |seq, marker, payload: &[u8]| video_fragment(pt, ssrc, seq, 100, marker, payload);
    let repair = |packet: &RtpTrivialPacket, seq| {
        wrap_rtx_packet(
            packet,
            rtx.payload_type.try_into().unwrap(),
            rtx.remote_ssrc.unwrap_or_else(|| ssrc.wrapping_add(1)),
            seq,
        )
    };
    // One SPS in FU-A, an already buffered repair, a successful repair
    // and a late repeat with an identical payload and original sequence.
    let start = fragment(10, false, &[0x7c, 0x87, 0x42, 0]);
    let middle = fragment(11, false, &[0x7c, 7, 0x1e, 0xda, 5]);
    let end = fragment(12, true, &[0x7c, 0x47, 7, 0xe4]);
    for packet in [
        start,
        end.clone(),
        repair(&end, 50),
        repair(&middle, 51),
        repair(&middle, 52),
        video_fragment(pt, ssrc, 13, 200, true, &[0x68, 0xce, 0x3c, 0x80]),
        video_fragment(pt, ssrc, 14, 300, true, &[0x65, 0xb8, 0x4a, 0x80]),
    ] {
        cli_engine
            .handle_media(now, decrypted_rtp(srv_addr, &packet))
            .unwrap();
    }
    let events = tap.snapshot();
    let received: Vec<_> = events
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
        .collect();
    let [first, last, _, repaired, _, pps, idr] = received.as_slice() else {
        panic!("expected seven wire datagrams")
    };
    let frames: Vec<_> = events
        .iter()
        .filter_map(|(_, event)| match event {
            TapEvent::Qos(TapQosEvent::FrameLineage {
                units,
                source: Some(TapFrameSource::RtpVideo(source)),
                missing_fragments: 0,
                ..
            }) => Some((units.as_slice(), source.as_ref())),
            _ => None,
        })
        .collect();
    let [(config, source), (picture, picture_source)] = frames.as_slice() else {
        panic!("expected a configuration and picture, got {frames:?}")
    };
    assert_eq!(source.record, TapRtpVideoRecord::Configuration);
    assert_eq!(*config, [*first, *repaired, *last, *pps]);
    assert_eq!(*picture, [*idr]);
    assert_eq!(
        picture_source.record,
        TapRtpVideoRecord::Picture {
            inserted_prefix: 2,
            incomplete: false
        }
    );
    assert!(matches!(source.parameters.as_slice(),
        [(0, TapRtpParameter::Packets { units: s, packet_nal: 0, incomplete: false }),
         (1, TapRtpParameter::Packets { units: p, packet_nal: 0, incomplete: false })]
        if s.as_slice() == [*first, *repaired, *last] && p.as_slice() == [*pps]));
}

#[test]
fn whep_separates_rtx_decapsulation_admission_and_frame_contributors() {
    use client_utils::tap::{TapDir, TapRtpAdmission, TapRtxSkip, TapTransportKind};
    use rtp_formats::codec::rtx::wrap_rtx_packet;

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
        video_fragment(pt, ssrc, seq, timestamp, marker, payload)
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

    // Time out 13. Its late RTX can retire an outstanding NACK, but cannot
    // repair the gap once the ordered stream has already released 14.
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
            (6, 13, false),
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

    // An RTX OSN cannot move the primary cursor outside the repair window.
    // Decapsulation and rejection both belong to the current generation.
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
        repaired_gap: false,
        ..
    }) = decisions.next()
    else {
        panic!("missing RTX recovery");
    };
    assert_ne!(source.unit, inputs[0]);
    assert_eq!(source.generation, Some(inputs[0]));
    assert!(matches!(
        decisions.next(),
        Some(TapQosEvent::RtpAdmission {
            source: admitted,
            seq: 3000,
            decision: TapRtpAdmission::AuxiliaryRejected,
        }) if admitted == source
    ));
    assert!(decisions.next().is_none());

    // A primary at the very same position starts a new generation. Its
    // admission and the next retransmission must refer to that new window.
    feed(&mut cli_engine, deadline, packet(3000, 400, true, &single));
    feed(
        &mut cli_engine,
        deadline,
        repair(&packet(3001, 500, true, &single), 58),
    );
    let after = tap.snapshot();
    let mut next = after[events.len()..]
        .iter()
        .filter_map(|(_, event)| match event {
            TapEvent::Qos(
                qos @ (TapQosEvent::RtpAdmission { .. } | TapQosEvent::RtxRecovered { .. }),
            ) => Some(qos),
            _ => None,
        });
    let Some(TapQosEvent::RtpAdmission {
        source: primary,
        seq: 3000,
        decision: TapRtpAdmission::Resynchronized,
    }) = next.next()
    else {
        panic!("primary did not start a new window");
    };
    assert_ne!(primary.unit, source.unit);
    assert_eq!(primary.generation, Some(primary.unit));
    let Some(TapQosEvent::RtxRecovered {
        source: repair,
        rtx_seq: 58,
        recovered_seq: 3001,
        ..
    }) = next.next()
    else {
        panic!("missing next-window RTX recovery");
    };
    assert_eq!(repair.generation, Some(primary.unit));
    assert!(matches!(
        next.next(),
        Some(TapQosEvent::RtpAdmission {
            source: admitted,
            seq: 3001,
            decision: TapRtpAdmission::Accepted,
        }) if admitted == repair
    ));
    assert!(next.next().is_none());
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
        true,
        RtpVideoCodec::Vp8,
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
    // Dual-track playout waits for video or a deadline. Clean EOF flushes
    // the original audio prefix through the same ordering and delivery path.
    cli_engine.on_transport_closed(now, webrtc_proto::peer::CloseReason::CloseNotify);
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
        let ClientMedia::Publish(tx) = ClientMedia::new(now, &session, &mut mux, 1200).unwrap()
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
        false,
        RtpVideoCodec::Vp8,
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

#[test]
fn whip_red_keeps_h264_fu_a_contiguous_across_batches() {
    check_whip_red_fragmentation(RtpVideoCodec::H264);
}

#[test]
fn whip_red_keeps_hevc_fu_contiguous_across_batches() {
    check_whip_red_fragmentation(RtpVideoCodec::H265);
}

#[test]
fn whip_red_discards_deferred_repairs_when_an_unfinished_fu_is_cancelled() {
    let codec = RtpVideoCodec::H264;
    let (mut engine, now) = whip_red_sender(codec);
    let media_pt = engine.negotiated.video.as_ref().unwrap().payload_type;
    engine
        .push_media_frame(now, whip_red_video_frame(codec, "low", 0, 48 * 1024))
        .unwrap();
    assert!(engine.has_pending_media());
    while engine.pop_transmit().is_some() {}
    // Force the first packet of batch two to fail SRTP's MTU check after
    // the packetizer has accepted the frame and generated several RED groups.
    engine.mtu = 256;
    assert!(matches!(
        engine.advance_media(now + Duration::from_millis(1)),
        Err(crate::errors::WebRtcClientError::Proto(
            webrtc_proto::errors::WebRtcProtoError::RtpFormat(
                rtp_formats::errors::RtpError::MTUTooSmall(256)
            )
        ))
    ));
    engine.mtu = WHIP_RED_MTU;
    assert!(!engine.has_pending_media());
    assert_eq!(engine.frames_published(), 0);
    assert!(engine.pop_transmit().is_none());

    assert!(
        !engine
            .tap()
            .snapshot()
            .iter()
            .any(|(_, event)| matches!(event, TapEvent::Qos(TapQosEvent::FrameLineage { .. })))
    );
    let start = engine.tap().len();
    engine
        .push_media_frame(
            now + Duration::from_millis(2),
            whip_red_video_frame(codec, "low", 1, 100),
        )
        .unwrap();
    assert!(!engine.has_pending_media());
    assert_eq!(engine.frames_published(), 1);
    let packets = whip_published_rtp_since(&engine, start);
    assert_eq!(
        packets.len(),
        2,
        "cancelled FU left stale repairs on its RID"
    );
    let media = &packets[0].header;
    let repair = &packets[1].header;
    assert_eq!(media.payload_type(), media_pt);
    assert!(media.marker);
    assert_eq!(repair.payload_type(), WHIP_RED_PT);
    assert_eq!(repair.timestamp, media.timestamp);
    assert_eq!(repair.ssrc, media.ssrc);
    assert_eq!(
        repair.sequence_number,
        media.sequence_number.wrapping_add(1)
    );
}

const WHIP_RED_MTU: usize = 1200;
const WHIP_RED_PT: u8 = 116;
const WHIP_ULPFEC_PT: u8 = 117;

fn whip_red_sender(codec: RtpVideoCodec) -> (WebRtcClientEngine<MemoryTap>, Instant) {
    use webrtc_proto::negotiate::NegotiatedVideoFec;

    // Reuse only the established in-memory ICE/DTLS transport. Build a WHIP
    // publisher with its own packetizers, sequence spaces and RTP extensions.
    let WhepPair {
        mut cli_engine,
        now,
        ..
    } = connect_whep(WHIP_RED_MTU, false, MemoryTap::new());
    let layers = [
        WhipSimulcastLayerSpec::new("low", 11, None),
        WhipSimulcastLayerSpec::new("high", 21, None),
    ];
    let ice = cli_engine.transport.ice_mut();
    let mut negotiated = build_whip_client_offer(WhipClientOfferParams {
        local_ufrag: ice.local_ufrag(),
        local_pwd: ice.local_pwd(),
        cert_fingerprint: &cli_engine.cert.sha256_fingerprint,
        local_candidates: &[],
        stream_id: "whip-red",
        video_codec: Some(codec),
        video_fmtp: None,
        enable_video_rtx: false,
        simulcast_layers: &layers,
        audio_codec: None,
        enable_trickle: false,
    })
    .unwrap();
    negotiated.video_fec = Some(NegotiatedVideoFec::RedUlpFec {
        red_pt: WHIP_RED_PT,
        ulpfec_pt: WHIP_ULPFEC_PT,
    });
    cli_engine.mux_engine = RtpMuxedEngine::with_clock_anchor(cli_engine.clock_anchor);
    cli_engine.media =
        ClientMedia::new(now, &negotiated, &mut cli_engine.mux_engine, WHIP_RED_MTU).unwrap();
    cli_engine.negotiated = negotiated;
    while cli_engine.pop_transmit().is_some() {}

    (cli_engine, now)
}

fn whip_red_video_frame(
    codec: RtpVideoCodec,
    rid: &str,
    ordinal: usize,
    size: usize,
) -> MediaFrame {
    use codec_hevc::nalu::{HevcNalUnit, HevcNaluHeader, HevcNaluType};
    use wire_codec::WireDecode;

    let mut body = vec![0x42 + ordinal as u8; size];
    let payload = match codec {
        RtpVideoCodec::H264 => {
            body[..3].copy_from_slice(&[0x65, 0x88, 0x84]);
            VideoFrameUnit::H264 {
                nal_units: vec![
                    codec_h264::nalu::NalUnit::decode_exact(Bytes::from(body)).unwrap(),
                ],
            }
        }
        RtpVideoCodec::H265 => VideoFrameUnit::Hevc {
            nal_units: vec![HevcNalUnit::new(
                HevcNaluHeader::new(HevcNaluType::IdrWRadl),
                body.into(),
            )],
        },
        _ => unreachable!(),
    };
    MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            codec.into(),
            FrameType::KeyFrame,
            MediaFrameTimestamp::with_timestamp_ms(33 * (ordinal as u64 + 1)),
        )
        .with_layer(Some(rid.to_owned())),
        payload,
    }
}

fn whip_published_rtp_since(
    cli_engine: &WebRtcClientEngine<MemoryTap>,
    start: usize,
) -> Vec<RtpTrivialPacket> {
    use client_utils::tap::{TapDir, TapTransportKind};
    use wire_codec::WireDecode;

    let mut packets = Vec::new();
    let mut media_ids = Vec::new();
    let mut committed = false;
    for (_, event) in cli_engine.tap().snapshot().into_iter().skip(start) {
        match event {
            TapEvent::TransportUnit {
                id,
                direction: TapDir::Tx,
                kind: TapTransportKind::Rtp { payload_type, .. },
                payload,
            } => {
                assert!(!committed, "RTP sent after frame lineage was committed");
                assert_eq!(payload_type, WHIP_RED_PT);
                let wire = RtpTrivialPacket::decode_exact(payload).unwrap();
                assert_eq!(wire.header.payload_type(), WHIP_RED_PT);
                let (primary, other) = rtp_formats::codec::red::unwrap_red_packet(&wire).unwrap();
                assert!(other.is_empty());
                if primary.header.payload_type() == WHIP_ULPFEC_PT {
                    packets.push(wire);
                } else {
                    assert_eq!(
                        primary.header.payload_type(),
                        cli_engine.negotiated.video.as_ref().unwrap().payload_type
                    );
                    media_ids.push(id);
                    packets.push(primary);
                }
            }
            TapEvent::Qos(TapQosEvent::FrameLineage {
                units,
                missing_fragments,
                ..
            }) => {
                assert!(!committed, "duplicate frame lineage");
                assert_eq!(units.as_slice(), media_ids.as_slice());
                assert_eq!(missing_fragments, 0);
                committed = true;
            }
            _ => {}
        }
    }
    assert!(committed);
    packets
}

fn check_whip_red_fragmentation(codec: RtpVideoCodec) {
    use rtp_formats::codec::{
        h264::{RtpH264NalUnit, fragmented::FragmentedUnit},
        hevc::HevcRtpPacket,
    };
    use rtp_session::fec::FecReceiver;
    use wire_codec::{WireDecode, WireEncode};

    const BATCH: usize = rtp_adapter::RtpEgressTrackEngine::TRANSPORT_BATCH_PACKETS;

    let (mut cli_engine, mut now) = whip_red_sender(codec);
    let media_pt = cli_engine.negotiated.video.as_ref().unwrap().payload_type;
    let mut last_low = None::<u16>;
    for (ordinal, (rid, ssrc)) in [("low", 11), ("high", 21), ("low", 11)]
        .into_iter()
        .enumerate()
    {
        // The high layer also needs a separate driver turn to drain the last repairs.
        let size = if rid == "high" { 60 * 1024 } else { 48 * 1024 };
        let frame = whip_red_video_frame(codec, rid, ordinal, size);
        let start = cli_engine.tap().len();
        cli_engine.push_media_frame(now, frame).unwrap();
        assert!(cli_engine.has_pending_media());
        assert_eq!(cli_engine.frames_published(), ordinal as u64);
        let mut sent = 0;
        let mut batches = Vec::new();
        for _ in 0..3 {
            let before = sent;
            while let Some(tx) = cli_engine.pop_transmit() {
                assert!(tx.is_media && tx.bytes.len() <= WHIP_RED_MTU);
                sent += 1;
            }
            batches.push(sent - before);
            assert!(
                sent - before <= BATCH,
                "repair traffic must respect the batch limit"
            );
            if !cli_engine.has_pending_media() {
                break;
            }
            assert_eq!(cli_engine.frames_published(), ordinal as u64);
            // Even after the marker, a queued repair-only batch still owns
            // the publisher and must reject another RID until it drains.
            if rid == "high" && batches.len() == 2 {
                assert!(matches!(
                    cli_engine.push_media_frame(
                        now,
                        whip_red_video_frame(codec, "low", ordinal + 1, 100)
                    ),
                    Err(crate::errors::WebRtcClientError::RtpAdapter(
                        rtp_adapter::errors::RtpAdapterError::PendingSample
                    ))
                ));
            }
            now += Duration::from_millis(1);
            cli_engine.advance_media(now).unwrap();
        }
        assert!(!cli_engine.has_pending_media());
        assert_eq!(cli_engine.frames_published(), ordinal as u64 + 1);

        let packets = whip_published_rtp_since(&cli_engine, start);
        assert_eq!(packets.len(), sent);
        let media = packets
            .iter()
            .filter(|p| p.header.payload_type() == media_pt)
            .count();
        assert!(media > BATCH, "the FU must span several send batches");
        let first_repair = packets
            .iter()
            .position(|p| p.header.payload_type() == WHIP_RED_PT)
            .expect("RED parity");
        assert_eq!(
            first_repair, media,
            "{codec:?} RID {rid}: same-SSRC RED interrupted the fragmented NAL"
        );
        assert_eq!(packets.len() - media, media.div_ceil(4));
        if rid == "high" {
            assert!(
                media < 2 * BATCH && packets.len() > 2 * BATCH,
                "expected a repair-only batch"
            );
            assert_eq!(batches, [BATCH, BATCH, packets.len() - 2 * BATCH]);
        }
        let first_seq = packets[0].header.sequence_number;
        if rid == "low" {
            if let Some(prev) = last_low {
                assert_eq!(first_seq, prev.wrapping_add(1));
            }
            last_low = Some(packets.last().unwrap().header.sequence_number);
        }
        let mutable_ids = cli_engine.negotiated.extmap.fec_mutable_ids();
        let mut rx = FecReceiver::new(Some(ssrc))
            .with_media_pt(media_pt)
            .with_mutable_extensions(mutable_ids.clone());
        let mut recovered = Vec::new();
        for (i, packet) in packets.iter().enumerate() {
            assert_eq!(packet.header.ssrc, ssrc);
            assert_eq!(
                packet.header.sequence_number,
                first_seq.wrapping_add(i as u16)
            );
            assert_eq!(packet.header.timestamp, packets[0].header.timestamp);
            assert_eq!(packet.header.marker, i + 1 == media);
            if i >= media {
                assert_eq!(packet.header.payload_type(), WHIP_RED_PT);
                let (primary, repair) = rx.on_red_packet(packet, Some(WHIP_ULPFEC_PT)).unwrap();
                assert!(primary.is_none());
                recovered.extend(repair);
                continue;
            }
            let (start, end) = match codec {
                RtpVideoCodec::H264 => {
                    let RtpH264NalUnit::Fragmented(FragmentedUnit::FuA(fu)) =
                        RtpH264NalUnit::decode_exact(packet.payload.clone()).unwrap()
                    else {
                        panic!("expected FU-A");
                    };
                    (fu.fu_header.start_bit, fu.fu_header.end_bit)
                }
                RtpVideoCodec::H265 => {
                    let HevcRtpPacket::Fragmentation { fu_header, .. } =
                        HevcRtpPacket::decode_payload(packet.payload.clone()).unwrap()
                    else {
                        panic!("expected HEVC FU");
                    };
                    (fu_header.start, fu_header.end)
                }
                _ => unreachable!(),
            };
            assert_eq!((start, end), (i == 0, i + 1 == media));
            // Lose one packet in each of the two adjacent protection groups
            // on opposite sides of the packetizer batch boundary.
            if ![BATCH - 1, BATCH].contains(&i) {
                recovered.extend(rx.on_media_packet(packet));
            }
        }
        assert_eq!(recovered.len(), 2);
        for i in [BATCH - 1, BATCH] {
            let mut original = packets[i].clone();
            if let Some(ext) = original.header.extension() {
                original
                    .header
                    .set_extension(ext.zeroed_values(&mutable_ids).unwrap());
            }
            let repair = recovered
                .iter()
                .find(|p| p.header.sequence_number == original.header.sequence_number)
                .unwrap();
            assert_eq!(
                repair.encode_to_bytes().unwrap(),
                original.encode_to_bytes().unwrap()
            );
        }
    }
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
    let mut headers = Vec::new();
    while let Some(packet) = cli_engine.pop_transmit() {
        if let Some(rtp) = packet.history {
            headers.push(rtp.header);
        }
    }
    assert!(!headers.is_empty());
    assert!(headers.iter().all(|h| !h.marker));
    let nominated = std::mem::replace(
        cli_engine.transport.ice_mut(),
        IceAgent::new(now, IceAgentConfig::default()),
    );
    assert!(cli_engine.is_srtp_ready());
    assert!(!cli_engine.can_send_media());
    cli_engine.advance_media(now).unwrap();
    assert!(cli_engine.has_pending_media());
    assert!(cli_engine.pop_transmit().is_none());
    assert_eq!(cli_engine.frames_published(), 0);
    *cli_engine.transport.ice_mut() = nominated;
    while cli_engine.has_pending_media() {
        now += Duration::from_millis(1);
        cli_engine.advance_media(now).unwrap();
        while let Some(packet) = cli_engine.pop_transmit() {
            if let Some(rtp) = packet.history {
                headers.push(rtp.header);
            }
        }
    }
    assert_eq!(cli_engine.frames_published(), 1);
    assert!(headers.last().unwrap().marker);
    for pair in headers.windows(2) {
        assert!(!pair[0].marker);
        assert_eq!(pair[0].timestamp, pair[1].timestamp);
        assert_eq!(
            pair[0].sequence_number.wrapping_add(1),
            pair[1].sequence_number
        );
    }
}
