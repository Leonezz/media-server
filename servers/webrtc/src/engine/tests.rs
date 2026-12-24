use ice_formats::IceMode;
use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::{Duration, Instant, UNIX_EPOCH},
};

use codec_common::{
    FrameType, MediaFrameTimestamp,
    video::{VideoCodecCommon, VideoFrameInfo, VideoFrameUnit},
};
use rtp_formats::{header::RtpHeaderBuilder, packet::RtpTrivialPacket};
use rtp_session::clock::ClockAnchor;
use stream_center::gop::MediaFrame;
use stun_formats::{
    attributes::{
        rfc8445::{IceControlling, Priority, UseCandidate},
        rfc8489::Username,
    },
    builder::Signing,
    header::{MessageClass, TransactionId},
    message::Message as StunMessage,
    methods::StunMethod,
};
use tokio_util::bytes::Bytes;
use wire_codec::{WireDecode, WireEncode};

use super::{WebRtcPeerEngine, WebRtcPeerEvent};
use crate::{
    cert::ServerCertificate,
    dtls::DtlsSession,
    ice::{IceAgent, IceAgentConfig, IceRole},
    negotiate::{NegotiateParams, SessionRole, WhepMsidConfig, negotiate_sdp},
    obs::WebRtcSessionObs,
    transport::TransportId,
};

#[test]
fn peer_event_debug_omits_rotated_and_retired_ice_credentials() {
    for event in [
        WebRtcPeerEvent::UfragRotated("PRIVATE_NEXT".into()),
        WebRtcPeerEvent::UfragRetired("PRIVATE_PREVIOUS".into()),
    ] {
        let text = format!("{event:?} {event:#?}");
        assert!(text.contains("Ufrag"));
        assert!(!text.contains("PRIVATE_"));
    }
}

fn make_stun_binding_request(local_ufrag: &str, remote_ufrag: &str, local_pwd: &str) -> Vec<u8> {
    StunMessage::request(StunMethod::BINDING, TransactionId::new_random())
        .attr(&Username(format!("{local_ufrag}:{remote_ufrag}")))
        .unwrap()
        .attr(&Priority(0x6e00_1eff))
        .unwrap()
        .attr(&IceControlling(42))
        .unwrap()
        .attr(&UseCandidate)
        .unwrap()
        .finish(Signing::fingerprint().with_short_term_integrity(local_pwd))
        .unwrap()
        .encode()
        .unwrap()
        .to_vec()
}

#[test]
fn sans_io_whip_to_whep_full_stun_dtls_srtp_vp8_and_simulcast_switch_in_memory() {
    let t0 = Instant::now();
    let anchor = ClockAnchor::new(t0, UNIX_EPOCH + Duration::from_secs(1_750_000_000));
    let srv_cert = ServerCertificate::generate().unwrap();
    let pub_cert = ServerCertificate::generate().unwrap();
    let play_cert = ServerCertificate::generate().unwrap();
    let pub_addr: SocketAddr = "127.0.0.1:41000".parse().unwrap();
    let play_addr: SocketAddr = "127.0.0.1:42000".parse().unwrap();

    let make_offer = |fp: &str, ufrag: &str| {
        format!(
            "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
a=group:BUNDLE 0\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 96\r\n\
c=IN IP4 0.0.0.0\r\n\
a=mid:0\r\n\
a=ice-ufrag:{ufrag}\r\n\
a=ice-pwd:clientPassword123456789012\r\n\
a=fingerprint:sha-256 {fp}\r\n\
a=setup:actpass\r\n\
a=sendrecv\r\n\
a=rtcp-mux\r\n\
a=rtpmap:96 VP8/90000\r\n"
        )
    };

    let hub = observability::ObservabilityHub::new(observability::ObservabilityConfig::default());

    // 1. Build pure Sans-I/O WHIP publisher peer engine (zero sockets!)
    let mut whip_ice = IceAgent::new(t0, IceAgentConfig::default());
    let whip_offer = make_offer(&pub_cert.sha256_fingerprint, "pubUfrag");
    let whip_neg = negotiate_sdp(NegotiateParams {
        role: SessionRole::WhipPublish,
        offer_sdp: &whip_offer,
        local_ufrag: whip_ice.local_ufrag(),
        local_pwd: whip_ice.local_pwd(),
        cert_fingerprint: &srv_cert.sha256_fingerprint,
        candidate_ips: &[IpAddr::V4(Ipv4Addr::LOCALHOST)],
        udp_port: 8080,
        tcp_port: None,
        ice_mode: IceMode::Lite,
        has_video: true,
        has_audio: false,
        whep_msid: WhepMsidConfig::default(),
    })
    .unwrap();
    whip_ice.set_remote_credentials(whip_neg.remote_ufrag.clone(), whip_neg.remote_pwd.clone());
    let whip_ufrag = whip_ice.local_ufrag().to_owned();
    let whip_pwd = whip_ice.local_pwd().to_owned();
    let whip_obs = WebRtcSessionObs::register(
        &hub,
        "whip-sans-io".into(),
        "live/vp8".into(),
        IceMode::Lite,
        IceRole::Controlled,
        &whip_neg,
        &[],
        8080,
    );
    let mut whip_engine = WebRtcPeerEngine::new(
        "whip-sans-io".into(),
        anchor,
        whip_ice,
        srv_cert.dtls_cert.clone(),
        whip_neg,
        (Vec::new(), None),
        whip_obs,
    )
    .unwrap();
    whip_engine.start(t0).unwrap();

    // STUN Binding -> nominates `pub_addr`
    let stun_req = make_stun_binding_request(&whip_ufrag, "pubUfrag", &whip_pwd);
    whip_engine
        .handle_packet(t0, TransportId::UdpV4, pub_addr, &stun_req)
        .unwrap();
    let stun_tx = whip_engine.pop_transmit().expect("STUN Binding Response");
    assert_eq!(stun_tx.dst, pub_addr);
    let stun_msg = StunMessage::decode(&stun_tx.bytes).unwrap();
    assert_eq!(stun_msg.message_class(), MessageClass::SuccessResponse);
    assert!(matches!(
        whip_engine.pop_event(),
        Some(WebRtcPeerEvent::PeerAddrBound(a)) if a == pub_addr
    ));

    // DTLS 1.2 handshake in memory
    let mut pub_dtls = DtlsSession::new_client(pub_cert.dtls_cert, t0).unwrap();
    let mut c2s = pub_dtls.handle_timeout(t0).unwrap().outgoing_packets;
    let mut pub_keys = None;
    let mut now = t0;
    for _ in 0..16 {
        now += Duration::from_millis(2);
        for pkt in c2s.drain(..) {
            whip_engine
                .handle_packet(now, TransportId::UdpV4, pub_addr, &pkt)
                .unwrap();
        }
        while let Some(tx) = whip_engine.pop_transmit() {
            let res = pub_dtls.handle_packet(now, &tx.bytes).unwrap();
            if let Some(k) = res.srtp_keys {
                pub_keys = Some(k);
            }
            c2s.extend(res.outgoing_packets);
        }
        if whip_engine.is_srtp_ready() && pub_keys.is_some() {
            break;
        }
    }
    assert!(whip_engine.is_srtp_ready());
    let (pkm, pprof) = pub_keys.unwrap();
    let mut pub_srtp =
        webrtc_proto::srtp::from_dimpl_dtls_keying_material(&pkm, pprof, false).unwrap();

    // A rejected frame ahead of the real timeline must not leave the first
    // valid keyframe with a negative presentation time.
    let mut send = |peer: &mut WebRtcPeerEngine, seq, ts, marker, at, payload| {
        let packet = RtpTrivialPacket::new(
            RtpHeaderBuilder::new(96u8.try_into().unwrap())
                .marker(marker)
                .sequence_number(seq)
                .timestamp(ts)
                .ssrc(0xCAFE_0001)
                .build(),
            Bytes::from_static(payload),
        )
        .encode_to_bytes()
        .unwrap();
        let encrypted = pub_srtp.outbound.protect_rtp(&packet).unwrap();
        peer.handle_packet(at, TransportId::UdpV4, pub_addr, &encrypted)
            .unwrap();
    };
    send(&mut whip_engine, 9, 180_000, true, now, &[0x80]);
    assert_eq!(
        whip_engine.ingress.video_layers[0].rejected_packets.total(),
        1
    );
    assert!(whip_engine.ingress.video_layers[0].ts_anchor.is_none());

    let start = now + Duration::from_millis(5);
    send(
        &mut whip_engine,
        10,
        90_000,
        false,
        start,
        &[0x10, 0x10, 0x00, 0x00, 0x9D, 0x01, 0x2A],
    );
    let layer = &whip_engine.ingress.video_layers[0];
    assert_eq!(layer.first_fragment, Some((90_000, start)));
    assert!(layer.ts_anchor.is_none());
    send(
        &mut whip_engine,
        11,
        90_000,
        true,
        now + Duration::from_millis(10),
        &[0, 0x40, 0x01, 0xF0, 0x00, 0x77],
    );
    let layer = &whip_engine.ingress.video_layers[0];
    assert!(layer.first_fragment.is_none());
    assert!(layer.ts_anchor.is_some());

    let mut ingested = Vec::new();
    while let Some(ev) = whip_engine.pop_event() {
        if let WebRtcPeerEvent::IngressMediaFrame(f) = ev {
            ingested.push(f);
        }
    }
    assert_eq!(ingested.len(), 2);
    assert!(matches!(ingested[0], MediaFrame::VideoConfig { .. }));
    assert!(matches!(ingested[1], MediaFrame::Video { .. }));
    assert_eq!(ingested[1].get_presentation_timestamp_ns(), 0);

    // 2. Build pure Sans-I/O WHEP player peer engine and verify Simulcast layer switch + SRTP output!
    let mut whep_ice = IceAgent::new(now, IceAgentConfig::default());
    let whep_offer = make_offer(&play_cert.sha256_fingerprint, "playUfrag");
    let whep_neg = negotiate_sdp(NegotiateParams {
        role: SessionRole::WhepPlay,
        offer_sdp: &whep_offer,
        local_ufrag: whep_ice.local_ufrag(),
        local_pwd: whep_ice.local_pwd(),
        cert_fingerprint: &srv_cert.sha256_fingerprint,
        candidate_ips: &[IpAddr::V4(Ipv4Addr::LOCALHOST)],
        udp_port: 8080,
        tcp_port: None,
        ice_mode: IceMode::Lite,
        has_video: true,
        has_audio: false,
        whep_msid: WhepMsidConfig::default(),
    })
    .unwrap();
    whep_ice.set_remote_credentials(whep_neg.remote_ufrag.clone(), whep_neg.remote_pwd.clone());
    let whep_ufrag = whep_ice.local_ufrag().to_owned();
    let whep_pwd = whep_ice.local_pwd().to_owned();
    let whep_obs = WebRtcSessionObs::register(
        &hub,
        "whep-sans-io".into(),
        "live/vp8".into(),
        IceMode::Lite,
        IceRole::Controlled,
        &whep_neg,
        &[],
        8080,
    );
    let mut whep_engine = WebRtcPeerEngine::new(
        "whep-sans-io".into(),
        anchor,
        whep_ice,
        srv_cert.dtls_cert,
        whep_neg,
        (vec!["h".into(), "l".into()], Some("h".into())),
        whep_obs,
    )
    .unwrap();
    whep_engine.start(now).unwrap();
    let before = hub
        .get_node(Some("webrtc_session"), "whep-sans-io", false)
        .unwrap();
    assert!(before.snapshot["media"].get("delivery_stall").is_none());

    let play_stun = make_stun_binding_request(&whep_ufrag, "playUfrag", &whep_pwd);
    whep_engine
        .handle_packet(now, TransportId::UdpV4, play_addr, &play_stun)
        .unwrap();
    let _ = whep_engine.pop_transmit();
    let _ = whep_engine.pop_event();

    let mut play_dtls = DtlsSession::new_client(play_cert.dtls_cert, now).unwrap();
    let mut p_c2s = play_dtls.handle_timeout(now).unwrap().outgoing_packets;
    let mut play_keys = None;
    for _ in 0..16 {
        now += Duration::from_millis(2);
        for pkt in p_c2s.drain(..) {
            whep_engine
                .handle_packet(now, TransportId::UdpV4, play_addr, &pkt)
                .unwrap();
        }
        while let Some(tx) = whep_engine.pop_transmit() {
            let res = play_dtls.handle_packet(now, &tx.bytes).unwrap();
            if let Some(k) = res.srtp_keys {
                play_keys = Some(k);
            }
            p_c2s.extend(res.outgoing_packets);
        }
        if whep_engine.is_srtp_ready() && play_keys.is_some() {
            break;
        }
    }
    assert!(whep_engine.is_srtp_ready());
    assert!(matches!(
        whep_engine.pop_event(),
        Some(WebRtcPeerEvent::RequestKeyFrame)
    ));
    let (ekm, eprof) = play_keys.unwrap();
    let mut play_srtp =
        webrtc_proto::srtp::from_dimpl_dtls_keying_material(&ekm, eprof, false).unwrap();

    // Push frame from layer "h" at ts=100ms, then switch to layer "l" at ts=100ms (non-increasing):
    // engine must rewrite second frame's timestamp monotonically (> first)!
    let make_kf = |ts_ms: u64, rid: &str| {
        MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::VP8,
                FrameType::KeyFrame,
                MediaFrameTimestamp::with_timestamp_ms(ts_ms),
            ),
            payload: VideoFrameUnit::Vp8 {
                frame: Bytes::from_static(&[
                    0x10, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x01, 0xF0, 0x00,
                ]),
            },
        }
        .with_video_layer(Some(rid.to_owned()))
    };

    whep_engine
        .push_egress_frame(now + Duration::from_millis(20), make_kf(100, "h"))
        .unwrap();
    let tx1 = whep_engine.pop_transmit().expect("SRTP packet 1");
    assert!(tx1.is_media);
    let dec1 =
        RtpTrivialPacket::decode_exact(&play_srtp.inbound.unprotect_rtp(&tx1.bytes).unwrap()[..])
            .unwrap();

    whep_engine
        .push_egress_frame(now + Duration::from_millis(40), make_kf(100, "l"))
        .unwrap();
    let tx2 = whep_engine.pop_transmit().expect("SRTP packet 2");
    let dec2 =
        RtpTrivialPacket::decode_exact(&play_srtp.inbound.unprotect_rtp(&tx2.bytes).unwrap()[..])
            .unwrap();

    assert_eq!(
        dec2.header.sequence_number,
        dec1.header.sequence_number.wrapping_add(1)
    );
    assert!(
        dec2.header.timestamp == dec1.header.timestamp.wrapping_add(1),
        "Simulcast layer switch must preserve strictly increasing RTP timestamp"
    );

    // A new media sample cannot overtake the unfinished keyframe. STUN must
    // still be handled immediately between batches, before the last marker.
    let mut large = make_kf(140, "l");
    let MediaFrame::Video {
        payload: VideoFrameUnit::Vp8 { frame },
        ..
    } = &mut large
    else {
        unreachable!();
    };
    let mut payload = frame.to_vec();
    payload.resize(48 * 1024, 0x42);
    *frame = payload.into();
    now += Duration::from_millis(70);
    whep_engine.push_egress_frame(now, large).unwrap();
    assert!(whep_engine.has_pending_egress());
    assert!(
        whep_engine
            .push_egress_frame(now, make_kf(180, "l"))
            .is_err()
    );
    let mut seq = dec2.header.sequence_number;
    for _ in 0..32 {
        let tx = whep_engine.pop_transmit().unwrap();
        assert!(tx.is_media && tx.bytes.len() <= 1200);
        let raw = play_srtp.inbound.unprotect_rtp(&tx.bytes).unwrap();
        let packet = RtpTrivialPacket::decode_exact(&raw[..]).unwrap();
        seq = seq.wrapping_add(1);
        assert_eq!(packet.header.sequence_number, seq);
        assert!(!packet.header.marker);
    }
    assert!(whep_engine.pop_transmit().is_none());
    let check = make_stun_binding_request(&whep_ufrag, "playUfrag", &whep_pwd);
    whep_engine
        .handle_packet(now, TransportId::UdpV4, play_addr, &check)
        .unwrap();
    let response = whep_engine.pop_transmit().unwrap();
    assert_eq!(
        StunMessage::decode(&response.bytes)
            .unwrap()
            .message_class(),
        MessageClass::SuccessResponse
    );
    assert!(whep_engine.has_pending_egress());
    whep_engine.advance_egress(now).unwrap();
    assert!(!whep_engine.has_pending_egress());
    let mut ended = false;
    while let Some(tx) = whep_engine.pop_transmit() {
        assert!(!ended);
        let raw = play_srtp.inbound.unprotect_rtp(&tx.bytes).unwrap();
        let packet = RtpTrivialPacket::decode_exact(&raw[..]).unwrap();
        seq = seq.wrapping_add(1);
        assert_eq!(packet.header.sequence_number, seq);
        ended = packet.header.marker;
    }
    assert!(ended);
}

#[test]
fn whep_patch_only_keeps_accepted_mux_tracks_and_video_feedback() {
    use crate::negotiate::{
        ServerDescriptionParams, WhepClientAnswerParams, generate_whep_offer,
        negotiate_whep_server_offer_as_client,
    };
    use rtp_session::mux::RtpFeedbackEvent;
    let now = Instant::now();
    let cert = ServerCertificate::generate().unwrap();
    let client = ServerCertificate::generate().unwrap();
    for want_video in [false, true] {
        let ice = IceAgent::new(now, IceAgentConfig::default());
        let offer = generate_whep_offer(ServerDescriptionParams {
            local_ufrag: ice.local_ufrag(),
            local_pwd: ice.local_pwd(),
            cert_fingerprint: &cert.sha256_fingerprint,
            candidate_ips: &[],
            udp_port: 8000,
            tcp_port: None,
            ice_mode: IceMode::Lite,
            has_video: true,
            has_audio: true,
            whep_msid: WhepMsidConfig::default(),
        })
        .unwrap();
        let video = offer.video.as_ref().unwrap().ssrc;
        let rtx = offer.video.as_ref().unwrap().rtx.unwrap().ssrc;
        let audio = offer.audio.as_ref().unwrap().ssrc;
        let answer = negotiate_whep_server_offer_as_client(WhepClientAnswerParams {
            server_offer_sdp: &offer.answer_sdp,
            local_ufrag: "playerUfrag",
            local_pwd: "playerPassword123456789012",
            cert_fingerprint: &client.sha256_fingerprint,
            local_candidates: &[],
            want_video,
            want_audio: !want_video,
        })
        .unwrap();
        let obs = WebRtcSessionObs::register(
            &observability::ObservabilityHub::noop(),
            "whep-answer".into(),
            "live/patch".into(),
            IceMode::Lite,
            IceRole::Controlled,
            &offer,
            &[],
            8000,
        );
        let mut peer = WebRtcPeerEngine::new(
            "whep-answer".into(),
            ClockAnchor::new(now, UNIX_EPOCH),
            ice,
            cert.dtls_cert.clone(),
            offer,
            (vec!["high".into()], Some("high".into())),
            obs,
        )
        .unwrap();
        assert!(peer.prepare_answer(None, "invalid").is_err());
        assert!(peer.negotiated.remote_ufrag.is_empty());
        for ssrc in [audio, video, rtx] {
            assert!(
                !peer.mux_engine.has_track(ssrc),
                "offer was registered before answer"
            );
        }
        let accepted = peer.prepare_answer(None, &answer.local_sdp).unwrap();
        assert!(peer.negotiated.remote_ufrag.is_empty());
        peer.commit_answer(now, accepted).unwrap();
        assert_eq!(peer.mux_engine.has_track(video), want_video);
        assert_eq!(peer.mux_engine.has_track(rtx), want_video);
        assert_eq!(peer.mux_engine.has_track(audio), !want_video);

        for media_ssrc in [audio, video] {
            let expected = want_video && media_ssrc == video;
            for feedback in [
                RtpFeedbackEvent::Pli {
                    sender_ssrc: 7,
                    media_ssrc,
                },
                RtpFeedbackEvent::Fir {
                    sender_ssrc: 7,
                    media_ssrc,
                    seq_nr: 1,
                },
            ] {
                peer.handle_rtcp_feedback(now, feedback).unwrap();
                assert_eq!(
                    matches!(peer.pop_event(), Some(WebRtcPeerEvent::RequestKeyFrame)),
                    expected
                );
            }
        }
    }
}

#[test]
fn rtcp_parse_failure_is_separate_from_srtp_auth_failure_and_feedback_honors_rtcp_rsize() {
    use crate::negotiate::{
        ServerDescriptionParams, WhepClientAnswerParams, generate_whep_offer,
        negotiate_whep_server_offer_as_client,
    };
    use rtp_formats::rtcp::{
        RtcpPacket, compound_packet::RtcpCompoundPacket, feedback::RtcpFeedbackPacket,
        receiver_report::RtcpReceiverReport,
    };
    use webrtc_proto::peer::ReceivedMedia;

    let now = Instant::now();
    for with_rsize in [false, true] {
        let cert = ServerCertificate::generate().unwrap();
        let client = ServerCertificate::generate().unwrap();
        let mut ice = IceAgent::new(now, IceAgentConfig::default());
        let offer = generate_whep_offer(ServerDescriptionParams {
            local_ufrag: ice.local_ufrag(),
            local_pwd: ice.local_pwd(),
            cert_fingerprint: &cert.sha256_fingerprint,
            candidate_ips: &[IpAddr::V4(Ipv4Addr::LOCALHOST)],
            udp_port: 8000,
            tcp_port: None,
            ice_mode: IceMode::Lite,
            has_video: true,
            has_audio: false,
            whep_msid: WhepMsidConfig::default(),
        })
        .unwrap();
        let mut answer = negotiate_whep_server_offer_as_client(WhepClientAnswerParams {
            server_offer_sdp: &offer.answer_sdp,
            local_ufrag: "playerUfrag",
            local_pwd: "playerPassword123456789012",
            cert_fingerprint: &client.sha256_fingerprint,
            local_candidates: &[],
            want_video: true,
            want_audio: false,
        })
        .unwrap();
        if !with_rsize {
            answer.local_sdp = answer.local_sdp.replace("a=rtcp-rsize\r\n", "");
        }
        ice.set_remote_credentials("playerUfrag".into(), "playerPassword123456789012".into());
        let hub =
            observability::ObservabilityHub::new(observability::ObservabilityConfig::default());
        let session_id = format!("rsize-{with_rsize}");
        let obs = WebRtcSessionObs::register(
            &hub,
            session_id.clone(),
            "live/rsize".into(),
            IceMode::Lite,
            IceRole::Controlled,
            &offer,
            &[],
            8000,
        );
        let mut peer = WebRtcPeerEngine::new(
            session_id.clone(),
            ClockAnchor::new(now, UNIX_EPOCH),
            ice,
            cert.dtls_cert.clone(),
            offer,
            (Vec::new(), None),
            obs,
        )
        .unwrap();
        let accepted = peer.prepare_answer(None, &answer.local_sdp).unwrap();
        assert_eq!(accepted.rtcp_rsize, with_rsize);
        peer.commit_answer(now, accepted).unwrap();

        let video_ssrc = peer.negotiated.video.as_ref().unwrap().ssrc;
        let feedback = RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Pli(
            rtp_session::mux::RtpMuxedEngine::build_pli(video_ssrc, 0x9999),
        ));
        let built = peer
            .mux_engine
            .build_feedback_packet(video_ssrc, feedback)
            .unwrap()
            .unwrap();
        if with_rsize {
            assert_eq!(built.packets().len(), 1);
            assert!(matches!(built.packets()[0], RtcpPacket::PayloadFeedback(_)));
        } else {
            assert_eq!(built.packets().len(), 3);
            assert!(matches!(
                &built.packets()[0],
                RtcpPacket::ReceiverReport(rr) if rr.report_blocks().is_empty()
            ));
            assert!(matches!(
                &built.packets()[1],
                RtcpPacket::SourceDescription(_)
            ));
            assert!(matches!(
                &built.packets()[2],
                RtcpPacket::PayloadFeedback(RtcpFeedbackPacket::Pli(_))
            ));
            assert_eq!(
                peer.mux_engine
                    .inspect_outbound_track(video_ssrc, now)
                    .unwrap()
                    .sr_tx_count,
                0
            );
            assert_eq!(
                peer.mux_engine
                    .inspect_inbound_track(video_ssrc, None, now)
                    .unwrap()
                    .rr_tx_count,
                0
            );
        }

        // Complete an in-memory STUN + DTLS 1.2 + SRTP handshake so real SRTCP packets hit handle_packet.
        let peer_addr: SocketAddr = "127.0.0.1:40000".parse().unwrap();
        let srv_ufrag = peer.transport.ice().local_ufrag().to_owned();
        let srv_pwd = peer.transport.ice().local_pwd().to_owned();
        peer.start(now).unwrap();
        let stun_req = make_stun_binding_request(&srv_ufrag, "playerUfrag", &srv_pwd);
        peer.handle_packet(now, TransportId::UdpV4, peer_addr, &stun_req)
            .unwrap();
        while peer.pop_transmit().is_some() {}

        let mut cli_dtls = DtlsSession::new_client(client.dtls_cert, now).unwrap();
        let mut c2s = cli_dtls.handle_timeout(now).unwrap().outgoing_packets;
        let mut cli_keys = None;
        let mut dtls_now = now;
        for _ in 0..16 {
            dtls_now += Duration::from_millis(2);
            for pkt in c2s.drain(..) {
                peer.handle_packet(dtls_now, TransportId::UdpV4, peer_addr, &pkt)
                    .unwrap();
            }
            while let Some(tx) = peer.pop_transmit() {
                let res = cli_dtls.handle_packet(dtls_now, &tx.bytes).unwrap();
                if let Some(k) = res.srtp_keys {
                    cli_keys = Some(k);
                }
                c2s.extend(res.outgoing_packets);
            }
            if peer.is_srtp_ready() && cli_keys.is_some() {
                break;
            }
        }
        assert!(peer.is_srtp_ready());
        let (ckm, cprof) = cli_keys.unwrap();
        let mut cli_srtp =
            webrtc_proto::srtp::from_dimpl_dtls_keying_material(&ckm, cprof, false).unwrap();

        let standalone_rr = RtcpCompoundPacket::builder()
            .packet(RtcpPacket::ReceiverReport(
                RtcpReceiverReport::builder().ssrc(0x5555_6666).build(),
            ))
            .build_reduced()
            .unwrap()
            .encode_to_bytes()
            .unwrap();
        let protected_rr = cli_srtp.outbound.protect_rtcp(&standalone_rr).unwrap();
        let result = peer.handle_packet(dtls_now, TransportId::UdpV4, peer_addr, &protected_rr);
        let snap = hub
            .get_node(Some("webrtc_session"), &session_id, false)
            .unwrap()
            .snapshot;
        assert_eq!(snap["srtp"]["rtcp_ok"], 1);
        assert_eq!(snap["srtp"]["rtcp_auth_fail"], 0);
        assert_eq!(snap["signaling"]["rtcp_rsize"], with_rsize);
        if with_rsize {
            assert!(result.is_ok());
            assert_eq!(snap["srtp"]["rtcp_parse_fail"], 0);
        } else {
            assert!(result.is_err());
            assert_eq!(snap["srtp"]["rtcp_parse_fail"], 1);
        }

        // Tampered SRTCP auth tag increments rtcp_auth_fail without touching rtcp_ok or rtcp_parse_fail.
        let mut tampered = cli_srtp.outbound.protect_rtcp(&standalone_rr).unwrap();
        let last = tampered.len() - 1;
        tampered[last] ^= 0xFF;
        assert!(
            peer.handle_packet(dtls_now, TransportId::UdpV4, peer_addr, &tampered)
                .is_err()
        );
        // Replay of packet #1 also increments rtcp_auth_fail only.
        assert!(
            peer.handle_packet(dtls_now, TransportId::UdpV4, peer_addr, &protected_rr)
                .is_err()
        );
        let snap = hub
            .get_node(Some("webrtc_session"), &session_id, false)
            .unwrap()
            .snapshot;
        assert_eq!(snap["srtp"]["rtcp_ok"], 1);
        assert_eq!(snap["srtp"]["rtcp_auth_fail"], 2);
        let expected_parse_fail = if with_rsize { 0 } else { 1 };
        assert_eq!(snap["srtp"]["rtcp_parse_fail"], expected_parse_fail);

        if with_rsize {
            // Non-4-byte-aligned TWCC(P=0, zero-padded) + RR over real SRTCP succeeds.
            let mut twcc_plus_rr = vec![
                0x8f, 205, 0x00, 0x05, 0x55, 0x55, 0x66, 0x66, 0x00, 0x00, 0x00, 0x02, 0x00, 0x10,
                0x00, 0x01, 0x00, 0x00, 0x01, 0x07, 0x20, 0x01, 0x04, 0x00,
            ];
            twcc_plus_rr.extend_from_slice(&standalone_rr);
            let protected_twcc = cli_srtp.outbound.protect_rtcp(&twcc_plus_rr).unwrap();
            peer.handle_packet(dtls_now, TransportId::UdpV4, peer_addr, &protected_twcc)
                .unwrap();
            let snap = hub
                .get_node(Some("webrtc_session"), &session_id, false)
                .unwrap()
                .snapshot;
            assert_eq!(snap["srtp"]["rtcp_ok"], 2);
            assert_eq!(snap["srtp"]["rtcp_parse_fail"], 0);
        } else {
            // 4 more parse failures (including empty decrypted RTCP) -> 5 total, 3 power-of-two events [1, 2, 4].
            for _ in 0..3 {
                let protected = cli_srtp.outbound.protect_rtcp(&standalone_rr).unwrap();
                assert!(
                    peer.handle_packet(dtls_now, TransportId::UdpV4, peer_addr, &protected)
                        .is_err()
                );
            }
            assert!(
                peer.handle_media(
                    dtls_now,
                    ReceivedMedia {
                        transport_id: TransportId::UdpV4,
                        src_addr: peer_addr,
                        is_rtcp: true,
                        raw_len: 10,
                        plaintext: Ok(Vec::new()),
                    },
                )
                .is_err()
            );
            let snap = hub
                .get_node(Some("webrtc_session"), &session_id, false)
                .unwrap()
                .snapshot;
            assert_eq!(snap["srtp"]["rtcp_parse_fail"], 5);
            let page = hub.read_events(&observability::EventQuery::default());
            let counts: Vec<u64> = page
                .events
                .iter()
                .filter(|ev| {
                    ev.kind == "rtcp.parse_failed" && ev.node.as_deref() == Some(&session_id)
                })
                .filter_map(|ev| ev.fields.get("count").and_then(|v| v.as_u64()))
                .collect();
            assert_eq!(counts, vec![1, 2, 4]);
        }
    }
}
