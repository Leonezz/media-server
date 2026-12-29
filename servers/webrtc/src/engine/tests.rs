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
use stream_center::{events::LayerSelectionResult, gop::MediaFrame};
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

fn vp8_offer(fp: &str, ufrag: &str) -> String {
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
}

fn whep_vp8_player(
    hub: &observability::ObservabilityHub,
    anchor: ClockAnchor,
    srv_cert: ServerCertificate,
    play_addr: SocketAddr,
    mut now: Instant,
) -> (WebRtcPeerEngine, crate::srtp::SrtpContextPair, Instant) {
    let play_cert = ServerCertificate::generate().unwrap();
    let mut whep_ice = IceAgent::new(now, IceAgentConfig::default());
    let whep_offer = vp8_offer(&play_cert.sha256_fingerprint, "playUfrag");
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
        hub,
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
    assert!(!whep_engine.can_send_media());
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
    assert!(whep_engine.can_send_media());
    assert!(matches!(
        whep_engine.pop_event(),
        Some(WebRtcPeerEvent::RequestKeyFrame)
    ));
    let (ekm, eprof) = play_keys.unwrap();
    let play_srtp =
        webrtc_proto::srtp::from_dimpl_dtls_keying_material(&ekm, eprof, false).unwrap();
    (whep_engine, play_srtp, now)
}

fn vp8_keyframe(ts_ms: u64, rid: &str) -> MediaFrame {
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
}

fn large_vp8_keyframe(ts_ms: u64, rid: &str) -> MediaFrame {
    let mut large = vp8_keyframe(ts_ms, rid);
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
    large
}

#[test]
fn sans_io_whip_to_whep_full_stun_dtls_srtp_vp8_and_simulcast_switch_in_memory() {
    let t0 = Instant::now();
    let anchor = ClockAnchor::new(t0, UNIX_EPOCH + Duration::from_secs(1_750_000_000));
    let srv_cert = ServerCertificate::generate().unwrap();
    let pub_cert = ServerCertificate::generate().unwrap();
    let pub_addr: SocketAddr = "127.0.0.1:41000".parse().unwrap();
    let play_addr: SocketAddr = "127.0.0.1:42000".parse().unwrap();

    let hub = observability::ObservabilityHub::new(observability::ObservabilityConfig::default());

    // 1. Build pure Sans-I/O WHIP publisher peer engine (zero sockets!)
    let mut whip_ice = IceAgent::new(t0, IceAgentConfig::default());
    let whip_offer = vp8_offer(&pub_cert.sha256_fingerprint, "pubUfrag");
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

    let (mut whep_engine, mut play_srtp, mut now) =
        whep_vp8_player(&hub, anchor, srv_cert, play_addr, now);

    // Push frame from layer "h" at ts=100ms, then switch to layer "l" at ts=100ms (non-increasing):
    // engine must rewrite second frame's timestamp monotonically (> first)!

    whep_engine
        .push_egress_frame(now + Duration::from_millis(20), vp8_keyframe(100, "h"))
        .unwrap();
    let tx1 = whep_engine.pop_transmit().expect("SRTP packet 1");
    assert!(tx1.is_media);
    let dec1 =
        RtpTrivialPacket::decode_exact(&play_srtp.inbound.unprotect_rtp(&tx1.bytes).unwrap()[..])
            .unwrap();

    whep_engine
        .push_egress_frame(now + Duration::from_millis(40), vp8_keyframe(100, "l"))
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
    let large = large_vp8_keyframe(140, "l");
    now += Duration::from_millis(70);
    whep_engine.push_egress_frame(now, large).unwrap();
    assert!(whep_engine.has_pending_egress());
    assert!(
        whep_engine
            .push_egress_frame(now, vp8_keyframe(180, "l"))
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
    // Lose nomination between batches without losing the established SRTP
    // context. No packet may be consumed, cancelled or numbered twice.
    let nominated = std::mem::replace(
        whep_engine.ice_mut(),
        IceAgent::new(now, IceAgentConfig::default()),
    );
    assert!(whep_engine.is_srtp_ready());
    assert!(!whep_engine.can_send_media());
    whep_engine.advance_egress(now).unwrap();
    assert!(whep_engine.has_pending_egress());
    assert!(whep_engine.pop_transmit().is_none());
    *whep_engine.ice_mut() = nominated;
    let check = make_stun_binding_request(
        whep_engine.ice().local_ufrag(),
        "playUfrag",
        whep_engine.ice().local_pwd(),
    );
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

    // In contrast, a real media drop needs exactly one recovery request and
    // must not expose dependent video before the replacement random access.
    whep_engine.on_tcp_media_dropped(Some(&dec2));
    whep_engine.on_tcp_media_dropped(Some(&dec2));
    assert!(matches!(
        whep_engine.pop_event(),
        Some(WebRtcPeerEvent::RequestKeyFrame)
    ));
    assert!(whep_engine.pop_event().is_none());
    let mut inter = vp8_keyframe(200, "l");
    if let MediaFrame::Video { frame_info, .. } = &mut inter {
        frame_info.frame_type = FrameType::CodedFrames;
    }
    whep_engine.push_egress_frame(now, inter).unwrap();
    assert!(whep_engine.pop_transmit().is_none());
    whep_engine
        .push_egress_frame(now, vp8_keyframe(240, "l"))
        .unwrap();
    assert!(whep_engine.pop_transmit().unwrap().is_media);
}

fn layer_result(active: &str, target: Option<&str>, switch_count: u64) -> LayerSelectionResult {
    LayerSelectionResult {
        active_layer: Some(active.to_owned()),
        target_layer: target.map(str::to_owned),
        available_layers: vec!["h".into(), "l".into()],
        switch_count,
    }
}

struct WhepLayers {
    hub: observability::ObservabilityHub,
    peer: WebRtcPeerEngine,
    start: Instant,
}

impl WhepLayers {
    fn new() -> Self {
        let hub =
            observability::ObservabilityHub::new(observability::ObservabilityConfig::default());
        let now = Instant::now();
        let (peer, _, start) = whep_vp8_player(
            &hub,
            ClockAnchor::new(now, UNIX_EPOCH),
            ServerCertificate::generate().unwrap(),
            "127.0.0.1:42000".parse().unwrap(),
            now,
        );
        Self { hub, peer, start }
    }

    fn keyframe(&mut self, ts_ms: u64, rid: &str) {
        self.peer
            .push_egress_frame(
                self.start + Duration::from_millis(ts_ms),
                vp8_keyframe(ts_ms, rid),
            )
            .unwrap();
        assert!(self.peer.pop_transmit().unwrap().is_media);
    }

    fn assert_egress(&self, active: Option<&str>, target: Option<&str>, switches: u64) {
        let report = self
            .hub
            .get_node(Some("webrtc_session"), self.peer.session_id(), false)
            .unwrap();
        let media = &report.snapshot["media"];
        assert_eq!(media["active_layer"].as_str(), active);
        assert_eq!(media["target_layer"].as_str(), target);
        assert_eq!(media["layer_switches"].as_u64(), Some(switches));
    }
}

#[test]
fn whep_layer_rejected_keyframe_keeps_active_rid_and_switch_count() {
    let mut player = WhepLayers::new();
    player.keyframe(20, "h");
    player
        .peer
        .apply_selected_layer_result(&layer_result("h", Some("l"), 0));
    let mut invalid = vp8_keyframe(40, "l");
    let MediaFrame::Video {
        payload: VideoFrameUnit::Vp8 { frame },
        ..
    } = &mut invalid
    else {
        unreachable!()
    };
    *frame = Bytes::from_static(&[0x10]);
    let result = player
        .peer
        .push_egress_frame(player.start + Duration::from_millis(40), invalid);
    assert!(matches!(
        result,
        Err(crate::errors::WebRtcServerError::RtpAdapter(
            rtp_adapter::errors::RtpAdapterError::PacketizeSample(_)
        ))
    ));
    assert!(player.peer.pop_transmit().is_none());
    player.assert_egress(Some("h"), Some("l"), 0);
    player.keyframe(60, "h");
    player.assert_egress(Some("h"), Some("l"), 0);
    player.keyframe(80, "l");
    player.assert_egress(Some("l"), Some("l"), 1);
}

#[test]
fn whep_layer_partial_keyframe_waits_for_the_final_media_batch_or_cancels() {
    let mut player = WhepLayers::new();
    player.keyframe(20, "h");
    player
        .peer
        .apply_selected_layer_result(&layer_result("h", None, 0));
    for (ms, cancel) in [(40, true), (80, false)] {
        let now = player.start + Duration::from_millis(ms);
        player
            .peer
            .push_egress_frame(now, large_vp8_keyframe(ms, "l"))
            .unwrap();
        assert!(player.peer.has_pending_egress());
        let first = player.peer.pop_transmit().unwrap().history.unwrap();
        assert!(!first.header.marker);
        while let Some(tx) = player.peer.pop_transmit() {
            assert!(!tx.history.unwrap().header.marker);
        }
        player.assert_egress(Some("h"), None, 0);

        if cancel {
            player.peer.on_tcp_media_dropped(Some(&first));
            assert!(!player.peer.has_pending_egress());
            assert!(matches!(
                player.peer.pop_event(),
                Some(WebRtcPeerEvent::RequestKeyFrame)
            ));
            let mut inter = vp8_keyframe(60, "l");
            if let MediaFrame::Video { frame_info, .. } = &mut inter {
                frame_info.frame_type = FrameType::CodedFrames;
            }
            player.peer.push_egress_frame(now, inter).unwrap();
            assert!(player.peer.pop_transmit().is_none());
            player.assert_egress(Some("h"), None, 0);
            continue;
        }

        // Temporary loss of nomination postpones the final batch.
        let route = std::mem::replace(
            player.peer.ice_mut(),
            IceAgent::new(now, IceAgentConfig::default()),
        );
        player.peer.advance_egress(now).unwrap();
        assert!(player.peer.has_pending_egress());
        assert!(player.peer.pop_transmit().is_none());
        player.assert_egress(Some("h"), None, 0);
        *player.peer.ice_mut() = route;
        player.peer.advance_egress(now).unwrap();
        assert!(!player.peer.has_pending_egress());
        let last = std::iter::from_fn(|| player.peer.pop_transmit())
            .last()
            .unwrap();
        assert!(last.history.unwrap().header.marker);
        player.assert_egress(Some("l"), None, 1);
    }
    player.keyframe(100, "l");
    player.assert_egress(Some("l"), None, 1);
    player.keyframe(120, "h");
    player.assert_egress(Some("h"), None, 2);
}

#[test]
fn whep_layer_unavailable_relay_does_not_commit_unqueued_media() {
    let mut player = WhepLayers::new();
    player.keyframe(20, "h");
    let now = player.start + Duration::from_millis(40);
    let check = make_stun_binding_request(
        player.peer.ice().local_ufrag(),
        "playUfrag",
        player.peer.ice().local_pwd(),
    );
    // Model a selected route whose TURN allocation has already retired.
    let route = TransportId::TurnRelay(0);
    let addr = "127.0.0.1:42000".parse().unwrap();
    let _ = player
        .peer
        .ice_mut()
        .handle_packet(now, route, addr, &check);
    assert_eq!(player.peer.selected_transport(), Some(route));
    assert!(player.peer.can_send_media());
    assert!(matches!(
        player.peer.push_egress_frame(now, vp8_keyframe(40, "l")),
        Err(crate::errors::WebRtcServerError::MediaNotReady)
    ));
    assert!(player.peer.pop_transmit().is_none());
    assert!(!player.peer.has_pending_egress());
    player.assert_egress(Some("h"), Some("h"), 0);
    assert!(matches!(
        player.peer.pop_event(),
        Some(WebRtcPeerEvent::RequestKeyFrame)
    ));
}

#[test]
fn whep_layer_reply_after_keyframe_cannot_rewind_or_count_the_switch_twice() {
    let mut player = WhepLayers::new();
    player.keyframe(20, "h");
    player.assert_egress(Some("h"), Some("h"), 0);
    // The source took this snapshot before enqueueing the low keyframe.
    let selection = layer_result("h", Some("l"), 0);
    player.keyframe(40, "l");
    let reply = player.peer.apply_selected_layer_result(&selection);
    player.assert_egress(Some("l"), Some("l"), 1);
    player.keyframe(60, "l");
    player.assert_egress(Some("l"), Some("l"), 1);
    assert_eq!(reply.active_layer, selection.active_layer);
    assert_eq!(reply.target_layer, selection.target_layer);
    assert_eq!(reply.available_layers, selection.available_layers);
    assert_eq!(reply.switch_count, selection.switch_count);
}

#[test]
fn whep_layer_reply_before_queued_keyframe_cannot_skip_an_egress_switch() {
    let mut player = WhepLayers::new();
    player.keyframe(20, "h");
    player
        .peer
        .apply_selected_layer_result(&layer_result("h", Some("l"), 0));
    player.assert_egress(Some("h"), Some("l"), 0);
    // The source has queued l but the blocked egress still shows h when
    // the second selection returns. Both keyframes must count in order.
    let selection = layer_result("l", Some("h"), 1);
    let reply = player.peer.apply_selected_layer_result(&selection);
    player.assert_egress(Some("h"), Some("h"), 0);
    player.keyframe(40, "l");
    player.assert_egress(Some("l"), Some("h"), 1);
    player.keyframe(60, "h");
    player.assert_egress(Some("h"), Some("h"), 2);
    assert_eq!(reply.active_layer, selection.active_layer);
    assert_eq!(reply.switch_count, selection.switch_count);
    let auto = player
        .peer
        .apply_selected_layer_result(&layer_result("h", None, 2));
    assert_eq!(auto.target_layer, None);
    player.assert_egress(Some("h"), None, 2);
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

        if !want_video {
            let reply = peer.apply_selected_layer_result(&layer_result("l", Some("h"), 1));
            assert_eq!(reply.active_layer, None);
            assert_eq!(reply.target_layer, None);
            assert!(reply.available_layers.is_empty());
            assert_eq!(reply.switch_count, 0);
        }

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

fn whep_fec_wire_packets(payload: VideoFrameUnit, use_flex: bool) -> (u32, Vec<RtpTrivialPacket>) {
    use rtp_formats::payload_types::RtpVideoCodec;

    use crate::negotiate::{NegotiatedExtMap, NegotiatedTrack, NegotiatedVideoFec};

    let codec = RtpVideoCodec::try_from(payload.codec_id()).unwrap();
    let t0 = Instant::now();
    let anchor = ClockAnchor::new(t0, UNIX_EPOCH + Duration::from_secs(1_750_000_000));
    let srv_cert = ServerCertificate::generate().unwrap();
    let cli_cert = ServerCertificate::generate().unwrap();
    let cli_addr: SocketAddr = "127.0.0.1:43000".parse().unwrap();

    let mut srv_ice = IceAgent::new(t0, IceAgentConfig::default());
    let mut cli_ice = IceAgent::new(t0, IceAgentConfig::default());
    cli_ice.set_role(IceRole::Controlling);
    srv_ice.set_remote_credentials(
        cli_ice.local_ufrag().to_owned(),
        cli_ice.local_pwd().to_owned(),
    );
    cli_ice.set_remote_credentials(
        srv_ice.local_ufrag().to_owned(),
        srv_ice.local_pwd().to_owned(),
    );
    let cli_ufrag = cli_ice.local_ufrag().to_owned();
    let srv_ufrag = srv_ice.local_ufrag().to_owned();
    let srv_pwd = srv_ice.local_pwd().to_owned();

    let video_ssrc = 0x5555_1000u32;
    let video_fec = if use_flex {
        NegotiatedVideoFec::FlexFec {
            payload_type: 118,
            ssrc: 0x5555_1002,
            remote_ssrc: None,
            repair_window_us: 200_000,
        }
    } else {
        NegotiatedVideoFec::RedUlpFec {
            red_pt: 116,
            ulpfec_pt: 117,
        }
    };
    let negotiated = crate::negotiate::NegotiatedSession {
        role: SessionRole::WhepPlay,
        local_cname: "test-whep".into(),
        local_ice: crate::negotiate::LocalIce {
            bundle_tag: "0".into(),
            attributes: Default::default(),
        },
        remote_ufrag: cli_ufrag.clone(),
        remote_pwd: cli_ice.local_pwd().to_owned(),
        remote_fingerprint: Some(cli_cert.sha256_fingerprint.clone()),
        remote_candidates: vec![],
        dtls_setup: webrtc_formats::sdp_extension::rfc8122::SetupRole::Passive,
        transport_cc: true,
        rtcp_rsize: true,
        extmap: NegotiatedExtMap {
            mid: Some(1),
            abs_send_time: Some(3),
            transport_wide_cc: Some(5),
            ..Default::default()
        },
        msid_semantic: webrtc_formats::sdp_extension::rfc8830::MsidSemantic::wms_empty(),
        video: Some(NegotiatedTrack {
            mid: "0".into(),
            payload_type: 96,
            remote_source: None,
            clock_rate: 90_000,
            channels: None,
            ssrc: video_ssrc,
            remote_ssrc: None,
            codec,
            fmtp: (codec == RtpVideoCodec::H264).then(|| "packetization-mode=1".into()),
            rtx: None,
            telephone_event: None,
            msids: vec![],
            rids: vec![],
            simulcast: None,
            simulcast_layers: vec![],
        }),
        audio: None,
        video_fec: Some(video_fec),
        audio_fec: None,
        datachannel: None,
        answer_sdp: String::new(),
    };
    let hub = observability::ObservabilityHub::noop();
    let sess_id = if use_flex { "flex-mtu" } else { "red-mtu" };
    let obs = WebRtcSessionObs::register(
        &hub,
        sess_id.into(),
        "live/fec".into(),
        IceMode::Lite,
        IceRole::Controlled,
        &negotiated,
        &[],
        8080,
    );
    let mut peer = WebRtcPeerEngine::new(
        sess_id.into(),
        anchor,
        srv_ice,
        srv_cert.dtls_cert.clone(),
        negotiated,
        (vec![], None),
        obs,
    )
    .unwrap();

    let stun = make_stun_binding_request(&srv_ufrag, &cli_ufrag, &srv_pwd);
    peer.handle_packet(t0, TransportId::UdpV4, cli_addr, &stun)
        .unwrap();
    while peer.pop_transmit().is_some() {}

    let mut cli_dtls = DtlsSession::new_client(cli_cert.dtls_cert.clone(), t0).unwrap();
    let mut c2s = cli_dtls.handle_timeout(t0).unwrap().outgoing_packets;
    let mut cli_keys = None;
    let mut now = t0;
    for _ in 0..20 {
        now += Duration::from_millis(2);
        for pkt in c2s.drain(..) {
            peer.handle_packet(now, TransportId::UdpV4, cli_addr, &pkt)
                .unwrap();
        }
        while let Some(tx) = peer.pop_transmit() {
            let res = cli_dtls.handle_packet(now, &tx.bytes).unwrap();
            if let Some(k) = res.srtp_keys {
                cli_keys = Some(k);
            }
            c2s.extend(res.outgoing_packets);
        }
        if peer.is_srtp_ready() && cli_keys.is_some() {
            break;
        }
    }
    assert!(peer.is_srtp_ready(), "DTLS-SRTP must establish");
    let (ckm, cprof) = cli_keys.unwrap();
    let mut cli_srtp =
        webrtc_proto::srtp::from_dimpl_dtls_keying_material(&ckm, cprof, false).unwrap();

    peer.push_egress_frame(
        now,
        MediaFrame::Video {
            frame_info: VideoFrameInfo {
                codec_id: payload.codec_id(),
                frame_type: FrameType::KeyFrame,
                timestamp: MediaFrameTimestamp::with_timestamp_ms(33),
                ingested_at: now,
                layer_id: None,
            },
            payload,
        },
    )
    .unwrap();
    while peer.has_pending_egress() {
        peer.advance_egress(now).unwrap();
    }

    let mut wire_packets = Vec::new();
    while let Some(tx) = peer.pop_transmit() {
        assert!(
            tx.bytes.len() <= super::egress::WEBRTC_MTU,
            "wire packet {} bytes exceeds WEBRTC_MTU (flex={use_flex})",
            tx.bytes.len()
        );
        let plain = cli_srtp.inbound.unprotect_rtp(&tx.bytes).unwrap();
        wire_packets.push(RtpTrivialPacket::decode_exact(Bytes::from(plain)).unwrap());
    }

    (video_ssrc, wire_packets)
}

fn whep_red_primary(packet: &RtpTrivialPacket) -> RtpTrivialPacket {
    assert_eq!(
        packet.header.payload_type(),
        116,
        "unwrapped video on the wire"
    );
    let (primary, other) = rtp_formats::codec::red::unwrap_red_packet(packet).unwrap();
    assert!(other.is_empty());
    assert!(matches!(primary.header.payload_type(), 96 | 117));
    primary
}

#[test]
fn whep_egress_multi_packet_flexfec_and_red_ulpfec_fit_mtu_unique_seq_and_recover() {
    use std::collections::HashSet;

    use rtp_session::fec::FecReceiver;

    // >3.8 KiB VP8 keyframe payload (guarantees 4+ RTP packets even under 1200B MTU).
    let mut vp8_kf = vec![0x10, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x80, 0x02, 0xE0, 0x01];
    vp8_kf.extend((0..3800).map(|i| ((i * 31) & 0xFF) as u8));

    for use_flex in [true, false] {
        let (video_ssrc, wire_packets) = whep_fec_wire_packets(
            VideoFrameUnit::Vp8 {
                frame: Bytes::from(vp8_kf.clone()),
            },
            use_flex,
        );
        let media_pkts: Vec<_> = wire_packets
            .iter()
            .filter(|p| {
                p.header.ssrc == video_ssrc
                    && if use_flex {
                        p.header.payload_type() == 96
                    } else {
                        whep_red_primary(p).header.payload_type() == 96
                    }
            })
            .collect();
        assert!(
            media_pkts.len() >= 3,
            "expected >3 media packets for >3.5KiB VP8 keyframe"
        );

        if use_flex {
            let repair_pkts: Vec<_> = wire_packets
                .iter()
                .filter(|p| p.header.payload_type() == 118)
                .collect();
            assert!(!repair_pkts.is_empty(), "expected FlexFEC repair packet");
            let mut rx = FecReceiver::new(Some(video_ssrc)).with_media_pt(96);
            let lost_seq = media_pkts[1].header.sequence_number;
            let mut recovered = Vec::new();
            for p in &wire_packets {
                if p.header.payload_type() == 96 && p.header.sequence_number == lost_seq {
                    continue;
                }
                if p.header.payload_type() == 118 {
                    recovered.extend(rx.on_flexfec_packet(p).unwrap());
                } else {
                    recovered.extend(rx.on_media_packet(p));
                }
            }
            assert!(
                recovered
                    .iter()
                    .any(|r| r.header.sequence_number == lost_seq),
                "expected FlexFEC to recover seq {lost_seq}"
            );
        } else {
            // Every packet on media SSRC (media + RED/ULPFEC) must have unique monotonic seq!
            let mut seen = HashSet::new();
            let mut repair_count = 0usize;
            for p in &wire_packets {
                assert_eq!(p.header.ssrc, video_ssrc);
                assert!(
                    seen.insert(p.header.sequence_number),
                    "duplicate seq {} on media SSRC",
                    p.header.sequence_number
                );
                if whep_red_primary(p).header.payload_type() == 117 {
                    repair_count += 1;
                }
            }
            let seqs: Vec<u16> = wire_packets
                .iter()
                .map(|p| p.header.sequence_number)
                .collect();
            for w in seqs.windows(2) {
                assert_eq!(
                    w[1],
                    w[0].wrapping_add(1),
                    "expected monotonic seqs, got {seqs:?}"
                );
            }
            assert!(repair_count > 0, "expected RED+ULPFEC repair packet");

            let mut rx = FecReceiver::new(Some(video_ssrc))
                .with_media_pt(96)
                .with_mutable_extensions(vec![3, 5]);
            let lost_seq = media_pkts[1].header.sequence_number;
            let mut recovered = Vec::new();
            for p in &wire_packets {
                if p.header.sequence_number == lost_seq {
                    continue;
                }
                let (_, rec) = rx.on_red_packet(p, Some(117)).unwrap();
                recovered.extend(rec);
            }
            assert!(
                recovered
                    .iter()
                    .any(|r| r.header.sequence_number == lost_seq),
                "expected RED+ULPFEC to recover seq {lost_seq}"
            );
        }
    }
}

fn large_idr(prefix: &[u8]) -> Bytes {
    let mut nal = prefix.to_vec();
    // Vary the fragment contents without introducing an Annex B start code.
    nal.extend((prefix.len()..50 * 1024).map(|i| (i % 251 + 1) as u8));
    Bytes::from(nal)
}

#[test]
fn whep_egress_red_ulpfec_keeps_h264_fu_a_contiguous_across_batches() {
    check_whep_fragmented_red(VideoFrameUnit::H264 {
        nal_units: vec![WireDecode::decode_exact(large_idr(&[0x65, 0x88, 0x84])).unwrap()],
    });
}

#[test]
fn whep_egress_red_ulpfec_keeps_h265_fu_contiguous_across_batches() {
    check_whep_fragmented_red(VideoFrameUnit::Hevc {
        nal_units: vec![WireDecode::decode_exact(large_idr(&[0x26, 0x01, 0xac])).unwrap()],
    });
}

fn check_whep_fragmented_red(payload: VideoFrameUnit) {
    use rtp_formats::codec::{
        h264::{RtpH264NalUnit, fragmented::FragmentedUnit},
        hevc::HevcRtpPacket,
    };

    let body = match &payload {
        VideoFrameUnit::H264 { nal_units } => nal_units[0].body.clone(),
        VideoFrameUnit::Hevc { nal_units } => nal_units[0].payload.clone(),
        _ => unreachable!(),
    };
    let codec = payload.codec_id();
    let (ssrc, wire) = whep_fec_wire_packets(payload, false);
    let packets: Vec<_> = wire.iter().map(whep_red_primary).collect();
    let media_count = packets
        .iter()
        .filter(|p| p.header.payload_type() == 96)
        .count();
    assert!(
        media_count > 32,
        "{codec:?} fixture must span multiple batches"
    );
    for (index, pkt) in packets.iter().enumerate() {
        assert_eq!(pkt.header.ssrc, ssrc);
        assert_eq!(pkt.header.timestamp, packets[0].header.timestamp);
        assert_eq!(
            pkt.header.sequence_number,
            packets[0].header.sequence_number.wrapping_add(index as u16)
        );
        if index < media_count {
            assert_eq!(
                pkt.header.payload_type(),
                96,
                "{codec:?}: repair at index {index} splits {media_count} FU packets"
            );
        } else {
            assert_eq!(pkt.header.payload_type(), 117);
        }
    }
    let media = &packets[..media_count];
    let mut remaining = body.as_ref();
    for (index, pkt) in media.iter().enumerate() {
        let (start, end, fragment) = match codec {
            VideoCodecCommon::AVC => {
                let RtpH264NalUnit::Fragmented(FragmentedUnit::FuA(fu)) =
                    RtpH264NalUnit::decode_exact(pkt.payload.clone()).unwrap()
                else {
                    panic!("expected FU-A at {index}");
                };
                (fu.fu_header.start_bit, fu.fu_header.end_bit, fu.payload)
            }
            VideoCodecCommon::HEVC => {
                let HevcRtpPacket::Fragmentation {
                    fu_header,
                    fragment,
                    ..
                } = HevcRtpPacket::decode_payload(pkt.payload.clone()).unwrap()
                else {
                    panic!("expected HEVC FU at {index}");
                };
                (fu_header.start, fu_header.end, fragment)
            }
            _ => unreachable!(),
        };
        assert_eq!((start, end), (index == 0, index + 1 == media_count));
        assert_eq!(pkt.header.marker, end);
        remaining = remaining
            .strip_prefix(fragment.as_ref())
            .expect("FU payload differs from input");
    }
    assert!(remaining.is_empty(), "incomplete NAL after the final batch");
    check_whep_red_groups(ssrc, &wire[..media_count], &wire[media_count..]);
}

fn check_whep_red_groups(ssrc: u32, media: &[RtpTrivialPacket], repairs: &[RtpTrivialPacket]) {
    use rtp_formats::codec::{red::unwrap_red_packet, ulpfec::UlpFecPacket};
    use rtp_session::fec::FecReceiver;

    // Drop the last packet of each four-packet group, including the short
    // final group with the FU end bit and RTP marker. Receive in wire order.
    let groups = media.chunks(4);
    assert_eq!(repairs.len(), groups.len());
    let mut rx = FecReceiver::new(Some(ssrc))
        .with_media_pt(96)
        .with_mutable_extensions(vec![3, 5]);
    for group in groups.clone() {
        for pkt in &group[..group.len() - 1] {
            let (primary, repaired) = rx.on_red_packet(pkt, Some(117)).unwrap();
            assert!(primary.is_some() && repaired.is_empty());
        }
    }
    for (group, red) in groups.zip(repairs) {
        let (primary, _) = unwrap_red_packet(red).unwrap();
        assert_eq!(primary.header.payload_type(), 117);
        let fec = UlpFecPacket::decode_exact(primary.payload).unwrap();
        assert_eq!(
            fec.protected_sequences(),
            group
                .iter()
                .map(|p| p.header.sequence_number)
                .collect::<Vec<_>>()
        );
        let (primary, recovered) = rx.on_red_packet(red, Some(117)).unwrap();
        assert!(primary.is_none());
        assert_eq!(recovered.len(), 1);
        let mut lost = whep_red_primary(group.last().unwrap());
        let ext = lost
            .header
            .extension()
            .unwrap()
            .zeroed_values(&[3, 5])
            .unwrap();
        lost.header.set_extension(ext);
        assert!(
            recovered[0].encode_to_bytes().unwrap() == lost.encode_to_bytes().unwrap(),
            "recovered RTP packet differs at sequence {}",
            lost.header.sequence_number
        );
    }
}

#[test]
fn whip_dtmf_rejects_mismatched_audio_ssrc() {
    use rtp_formats::codec::telephone_event::DtmfEventPayload;

    let t0 = Instant::now();
    let srv_cert = ServerCertificate::generate().unwrap();
    let pub_cert = ServerCertificate::generate().unwrap();
    let hub = observability::ObservabilityHub::new(observability::ObservabilityConfig::default());
    let anchor = ClockAnchor::new(t0, UNIX_EPOCH);
    let offer = format!(
        "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=WhipDtmf\r\n\
t=0 0\r\n\
a=group:BUNDLE 0\r\n\
m=audio 9 UDP/TLS/RTP/SAVPF 0 101\r\n\
c=IN IP4 127.0.0.1\r\n\
a=mid:0\r\n\
a=sendonly\r\n\
a=rtcp-mux\r\n\
a=ice-ufrag:pubUfrag\r\n\
a=ice-pwd:pubPassword123456789012\r\n\
a=fingerprint:sha-256 {}\r\n\
a=setup:actpass\r\n\
a=rtpmap:0 PCMU/8000/1\r\n\
a=rtpmap:101 telephone-event/8000\r\n\
a=fmtp:101 0-16\r\n\
a=ssrc:1001 cname:audio\r\n",
        pub_cert.sha256_fingerprint
    );
    let mut ice = IceAgent::new(t0, IceAgentConfig::default());
    let neg = negotiate_sdp(NegotiateParams {
        role: SessionRole::WhipPublish,
        offer_sdp: &offer,
        local_ufrag: ice.local_ufrag(),
        local_pwd: ice.local_pwd(),
        cert_fingerprint: &srv_cert.sha256_fingerprint,
        candidate_ips: &[IpAddr::V4(Ipv4Addr::LOCALHOST)],
        udp_port: 8080,
        tcp_port: None,
        ice_mode: IceMode::Lite,
        has_video: false,
        has_audio: true,
        whep_msid: WhepMsidConfig::default(),
    })
    .unwrap();
    ice.set_remote_credentials(neg.remote_ufrag.clone(), neg.remote_pwd.clone());
    let obs = WebRtcSessionObs::register(
        &hub,
        "whip-dtmf-ssrc".into(),
        "live/dtmf".into(),
        IceMode::Lite,
        IceRole::Controlled,
        &neg,
        &[],
        8080,
    );
    let mut engine = WebRtcPeerEngine::new(
        "whip-dtmf-ssrc".into(),
        anchor,
        ice,
        srv_cert.dtls_cert.clone(),
        neg,
        (Vec::new(), None),
        obs,
    )
    .unwrap();
    // Drain initial AudioConfig event.
    while engine.pop_event().is_some() {}

    let make_dtmf = |ssrc: u32, seq: u16, event: u8| {
        let mut hdr = RtpHeaderBuilder::new(101u8.try_into().unwrap())
            .ssrc(ssrc)
            .build();
        hdr.sequence_number = seq;
        hdr.timestamp = 8_000;
        let payload = DtmfEventPayload::new(event, true, 10, 160)
            .unwrap()
            .encode_to_bytes()
            .unwrap();
        RtpTrivialPacket::new(hdr, payload)
    };

    // Wrong SSRC (2002 != 1001) must be rejected cleanly with zero emitted events.
    engine.handle_incoming_whip_rtp(t0, make_dtmf(2002, 1, 5));
    assert!(engine.pop_event().is_none());

    // Matching SSRC (1001) must emit the DTMF metadata frame.
    engine.handle_incoming_whip_rtp(t0, make_dtmf(1001, 2, 5));
    assert!(matches!(
        engine.pop_event(),
        Some(WebRtcPeerEvent::IngressMediaFrame(MediaFrame::Metadata { metadata, .. }))
            if metadata.dtmf.is_some_and(|d| d.event == 5 && d.end)
    ));
}

#[test]
fn whip_ignores_unnegotiated_simulcast_rids_even_on_bound_sources() {
    let t0 = Instant::now();
    let anchor = ClockAnchor::new(t0, UNIX_EPOCH + Duration::from_secs(1_750_000_000));
    let srv_cert = ServerCertificate::generate().unwrap();
    let pub_cert = ServerCertificate::generate().unwrap();
    let hub = observability::ObservabilityHub::new(observability::ObservabilityConfig::default());

    let offer = format!(
        "v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
a=group:BUNDLE 0\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 96\r\n\
c=IN IP4 0.0.0.0\r\n\
a=mid:0\r\n\
a=rtcp-mux\r\n\
a=ice-ufrag:pubUfrag\r\n\
a=ice-pwd:pubPassword123456789012\r\n\
a=fingerprint:sha-256 {}\r\n\
a=setup:actpass\r\n\
a=rtpmap:96 VP8/90000\r\n",
        pub_cert.sha256_fingerprint
    );
    let mut ice = IceAgent::new(t0, IceAgentConfig::default());
    let neg = negotiate_sdp(NegotiateParams {
        role: SessionRole::WhipPublish,
        offer_sdp: &offer,
        local_ufrag: ice.local_ufrag(),
        local_pwd: ice.local_pwd(),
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
    ice.set_remote_credentials(neg.remote_ufrag.clone(), neg.remote_pwd.clone());
    let obs = WebRtcSessionObs::register(
        &hub,
        "whip-rid-cap".into(),
        "live/rid".into(),
        IceMode::Lite,
        IceRole::Controlled,
        &neg,
        &[],
        8080,
    );
    let mut engine = WebRtcPeerEngine::new(
        "whip-rid-cap".into(),
        anchor,
        ice,
        srv_cert.dtls_cert.clone(),
        neg,
        (Vec::new(), None),
        obs,
    )
    .unwrap();
    assert_eq!(engine.ingress.video_layers.len(), 1);
    for i in 0..100u32 {
        assert!(
            engine
                .resolve_primary_layer_index(t0, 0x5000 + i, Some(&format!("evil-{i}")))
                .is_none()
        );
    }
    assert_eq!(engine.ingress.video_layers.len(), 1);

    assert_eq!(
        engine.resolve_primary_layer_index(t0, 11, Some("main")),
        None
    );
    assert_eq!(engine.resolve_primary_layer_index(t0, 11, None), Some(0));
    assert_eq!(
        engine.resolve_primary_layer_index(t0, 11, Some("unknown")),
        None
    );
    assert_eq!(engine.ingress.video_layers[0].primary_ssrc, Some(11));
}

#[test]
fn whep_commits_only_the_extensions_accepted_by_the_answer() {
    use crate::negotiate::{
        OfferExtensions, ServerDescriptionParams, WhepClientAnswerParams,
        generate_whep_offer_with_extensions, negotiate_whep_server_offer_as_client,
    };
    let now = Instant::now();
    let cert = ServerCertificate::generate().unwrap();
    let client = ServerCertificate::generate().unwrap();
    for keep_audio_and_data in [false, true] {
        let ice = IceAgent::new(now, IceAgentConfig::default());
        let offer = generate_whep_offer_with_extensions(
            ServerDescriptionParams {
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
            },
            OfferExtensions {
                video_fec: true,
                audio_red: true,
                datachannel: true,
                aac: None,
            },
        )
        .unwrap();
        let answer = negotiate_whep_server_offer_as_client(WhepClientAnswerParams {
            server_offer_sdp: &offer.answer_sdp,
            local_ufrag: "playerUfrag",
            local_pwd: "playerPassword123456789012",
            cert_fingerprint: &client.sha256_fingerprint,
            local_candidates: &[],
            want_video: true,
            want_audio: true,
        })
        .unwrap();
        let obs = WebRtcSessionObs::register(
            &observability::ObservabilityHub::noop(),
            "whep-ext".into(),
            "live/ext".into(),
            IceMode::Lite,
            IceRole::Controlled,
            &offer,
            &[],
            8000,
        );
        let mut peer = WebRtcPeerEngine::new(
            "whep-ext".into(),
            ClockAnchor::new(now, UNIX_EPOCH),
            ice,
            cert.dtls_cert.clone(),
            offer,
            (Vec::new(), None),
            obs,
        )
        .unwrap();
        assert_eq!(peer.egress.has_extension_tx(), (true, true, true));
        assert!(peer.sctp.is_some());
        peer.sctp_drain_pending = Some(now);

        let mut accepted = peer.prepare_answer(None, &answer.local_sdp).unwrap();
        assert!(accepted.video.is_some() && accepted.audio.is_some());
        accepted.video_fec = None;
        if !keep_audio_and_data {
            accepted.audio_fec = None;
            accepted.audio.as_mut().unwrap().telephone_event = None;
            accepted.datachannel = None;
        }
        peer.commit_answer(now, accepted).unwrap();
        assert_eq!(
            peer.egress.has_extension_tx(),
            (false, keep_audio_and_data, keep_audio_and_data)
        );
        assert_eq!(peer.sctp.is_some(), keep_audio_and_data);
        assert_eq!(peer.sctp_drain_pending.is_some(), keep_audio_and_data);
    }
}
