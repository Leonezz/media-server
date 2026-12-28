//! TURN allocation, relay-only ICE restart and direct ICE-TCP media paths.
use ice_formats::{IceMode, IceServerConfig};
use std::{
    net::{Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6},
    sync::Arc,
    time::Duration,
};

use client_utils::{
    sink::{ClientControl, frame_channel},
    tap::{
        MemoryTap, RtpWireTransport, TapDir, TapEvent, TapQosEvent, TapSignalingEvent,
        TapTransportKind,
    },
};
use codec_common::video::VideoCodecCommon;
use futures::StreamExt;
use media_core::MediaFrame;
use server_utils::auth::{
    StunAuthError, StunAuthFuture, StunAuthRequest, StunCredential, StunCredentialProvider,
    StunSecret,
};
use tokio::{net::UdpSocket, sync::mpsc, time::timeout};
use turn_server::server::TurnServer;
use webrtc_client::client::{IceTransportPolicy, WebRtcClient, WebRtcClientConfig, WebRtcControl};
use webrtc_formats::sdp_extension::{rfc8445::CandidateType, rfc8840::TrickleIceSdpFrag};

use super::environment::{Player, Publisher, TestWebRtcEnv};

// Correlate the decoded frame with the actual local relay used by its RTP
// packets. An older queued frame or a TURN control packet alone cannot pass.
fn frame_used_rebound_relay(tap: &MemoryTap, seq: u64) -> bool {
    let events = tap.snapshot();
    let mut original = Vec::new();
    let mut restarted = false;
    let mut relays = Vec::new();
    let mut received = Vec::new();
    for (_, event) in &events {
        match event {
            TapEvent::Signaling(TapSignalingEvent::Sdp { kind, sdp_text, .. }) => match *kind {
                "ice-restart-request" => assert!(
                    TrickleIceSdpFrag::parse(sdp_text)
                        .unwrap()
                        .candidates
                        .is_empty(),
                    "relay-only restart advertised a direct or stale candidate"
                ),
                "ice-restart-response" => restarted = true,
                "trickle-ice-sdpfrag" => {
                    for candidate in TrickleIceSdpFrag::parse(sdp_text).unwrap().candidates {
                        assert_eq!(candidate.candidate_type, CandidateType::Relay);
                        assert!(candidate.rel_addr.is_none() && candidate.rel_port.is_none());
                        let addr = candidate.socket_addr().unwrap();
                        if restarted {
                            assert!(!original.contains(&addr), "reused the old TURN allocation");
                            relays.push(addr);
                        } else {
                            original.push(addr);
                        }
                    }
                }
                _ => {}
            },
            TapEvent::TransportUnit {
                id,
                direction: TapDir::Rx,
                kind:
                    TapTransportKind::Rtp {
                        transport: RtpWireTransport::Udp { local, .. },
                        ..
                    },
                ..
            } if relays.contains(local) => received.push(*id),
            TapEvent::Qos(TapQosEvent::FrameLineage {
                frame_seq, units, ..
            }) if *frame_seq == seq => {
                return !units.is_empty() && units.iter().all(|unit| received.contains(unit));
            }
            _ => {}
        }
    }
    false
}

#[tokio::test]
async fn tcp_publication_eof_includes_the_first_sender_report_for_a_single_packet() {
    use rtp_formats::rtcp::{RtcpPacket, compound_packet::RtcpCompoundPacket};
    use wire_codec::WireDecode;

    let env = TestWebRtcEnv::start(IceMode::Lite, true, Vec::new(), None).await;
    let tap = MemoryTap::new();
    let client = WebRtcClient::new(WebRtcClientConfig {
        transport_policy: IceTransportPolicy::TcpOnly,
        ..Default::default()
    })
    .with_tap(tap.clone());
    let (input, frames) = mpsc::channel(1);
    input
        .send(super::media::make_opus_frame(0, 1))
        .await
        .unwrap();
    drop(input);
    let url = env.whip_url("live", "tcp_single_packet");
    let report = timeout(Duration::from_secs(5), client.push(&url, frames, None))
        .await
        .expect("the last TCP receipt did not settle")
        .unwrap();
    assert_eq!(report.frames_published, 1);
    let mut source = None;
    let mut reports = Vec::new();
    for (_, event) in tap.snapshot() {
        let TapEvent::TransportUnit {
            direction: TapDir::Tx,
            kind,
            payload,
            ..
        } = event
        else {
            continue;
        };
        match kind {
            TapTransportKind::Rtp {
                transport: RtpWireTransport::TcpInterleaved { .. },
                ssrc,
                ..
            } => {
                assert!(source.replace(ssrc).is_none());
            }
            TapTransportKind::Rtcp {
                transport: RtpWireTransport::TcpInterleaved { .. },
            } => {
                let compound = RtcpCompoundPacket::decode_exact(payload).unwrap();
                for packet in compound.packets() {
                    if let RtcpPacket::SenderReport(sr) = packet {
                        assert_eq!(Some(sr.sender_ssrc), source);
                        reports.push(sr.sender_info.sender_packet_count);
                    }
                }
            }
            _ => {}
        }
    }
    assert_eq!(reports, [1]);
    env.tasks.shutdown().await;
}

pub(super) async fn turn_relay_and_tcp() {
    #[derive(Debug)]
    struct TurnLongTermAuth;

    impl StunCredentialProvider for TurnLongTermAuth {
        fn lookup<'a>(&'a self, request: &'a StunAuthRequest) -> StunAuthFuture<'a> {
            Box::pin(async move {
                match &request.credential {
                    StunCredential {
                        username: Some(u), ..
                    } if u == "alice" => Ok(server_utils::auth::StunDecision::Verify(
                        StunSecret::long_term_from_password(
                            "alice",
                            "yams.local",
                            "nonce-turn-e2e",
                            "turnpass",
                        ),
                    )),
                    _ => Err(StunAuthError::challenge("yams.local", "nonce-turn-e2e")),
                }
            })
        }
    }

    // 1. Start in-process TurnServer on loopback UDP
    let turn_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let turn_addr = turn_sock.local_addr().unwrap();
    let turn_srv = TurnServer::new(
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
        SocketAddrV6::new(Ipv6Addr::LOCALHOST, 0, 0, 0),
        Arc::new(TurnLongTermAuth),
    )
    .with_peer_policy(turn_server::allocation_engine::RelayPeerPolicy::AllowLoopback);

    let turn_cfg = IceServerConfig::turn(format!("turn:{turn_addr}"), "alice", "turnpass");
    let mut env = TestWebRtcEnv::start(IceMode::Full, true, vec![turn_cfg], None).await;

    env.tasks
        .start(|stop| turn_srv.from_udp(turn_sock).serve(stop));
    // 2. RelayOnly WHIP -> WHEP where clients have ZERO preconfigured `ice_servers` and discover
    //    `turn:127.0.0.1:<port>` + credentials dynamically from RFC 9725 `OPTIONS` `Link` headers!
    {
        let whip_url = env.whip_url("live", "turn_relay_only");
        let whep_url = env.whep_url("live", "turn_relay_only");

        let relay_cfg = WebRtcClientConfig {
            transport_policy: IceTransportPolicy::RelayOnly,
            preflight_options: true,
            ..Default::default()
        };
        let pub_tap = MemoryTap::new();
        let play_tap = MemoryTap::new();
        let pub_client = WebRtcClient::new(relay_cfg.clone()).with_tap(pub_tap.clone());
        let play_client = WebRtcClient::new(relay_cfg).with_tap(play_tap.clone());

        let publisher = Publisher::start(pub_client, whip_url, VideoCodecCommon::VP8, 64).await;

        let (sink, mut play_rx) = frame_channel(64);
        let player = Player::start(play_client, whep_url, sink, 4, |client, url, sink, rx| {
            Box::pin(client.pull_with_webrtc_control(url, sink, Some(rx)))
        });

        let mut next_ts_ms = 0u64;
        let mut tick = tokio::time::interval(Duration::from_millis(25));
        let got_relayed_video = timeout(Duration::from_secs(8), async {
            loop {
                tokio::select! {
                    maybe_f = play_rx.next() => {
                        let Some(f) = maybe_f else { return false; };
                        if matches!(f.frame, MediaFrame::Video { .. }) {
                            return true;
                        }
                    }
                    _ = tick.tick() => {
                        next_ts_ms += 40;
                        publisher.tick(next_ts_ms, 3);
                    }
                }
            }
        })
        .await
        .unwrap_or(false);
        assert!(
            got_relayed_video,
            "RelayOnly WHEP client must receive video relayed through in-process TurnServer"
        );

        // A relay-only restart must gather a new allocation for the rebound
        // socket without advertising direct host candidates in the PATCH.
        let control = player.control();
        control
            .send(WebRtcControl::RebindUdpAndRestart)
            .await
            .unwrap();
        timeout(Duration::from_secs(6), async {
            loop {
                tokio::select! {
                    frame = play_rx.next() => {
                        let Some(frame) = frame else { panic!("relay session ended during restart") };
                        if matches!(frame.frame, MediaFrame::Video { .. })
                            && frame_used_rebound_relay(&play_tap, frame.frame_seq)
                        {
                            break;
                        }
                    }
                    _ = tick.tick() => {
                        next_ts_ms += 40;
                        publisher.tick(next_ts_ms, 4);
                    }
                }
            }
        }).await.expect("video via TURN after UDP rebind");
        let _ = control
            .send(WebRtcControl::Client(ClientControl::Stop))
            .await;
        let pub_report = publisher.stop().await;
        let play_report = player.join().await;
        assert!(pub_report.frames_published > 0 && pub_report.bytes_sent > 0);
        assert!(play_report.frames_delivered > 0 && play_report.bytes_received > 0);
        assert_eq!(play_report.ice_restarts, 1);
        for report in [pub_report, play_report] {
            let pair = report.selected_ice_pair.expect("TURN pair");
            assert_eq!(pair.transport, "turn-udp");
            assert_eq!(pair.local_type, "relay");
            assert!(pair.nominated);
        }

        let play_events = play_tap.snapshot();
        assert!(
            play_events.iter().any(|(_, ev)| matches!(
                ev,
                TapEvent::TransportUnit {
                    kind: TapTransportKind::TurnData { .. },
                    ..
                }
            )),
            "RelayOnly WireTap must record unwrapped TurnData units"
        );
    }

    env.tasks.shutdown().await;
    // 3. RFC 6544 / RFC 4571 ICE-TCP (`IceTransportPolicy::TcpOnly`) active-to-passive WHIP -> WHEP!
    {
        let env_tcp = TestWebRtcEnv::start(IceMode::Lite, true, Vec::new(), None).await;
        let whip_url = env_tcp.whip_url("live", "ice_tcp_only");
        let whep_url = env_tcp.whep_url("live", "ice_tcp_only");

        let tcp_cfg = WebRtcClientConfig {
            transport_policy: IceTransportPolicy::TcpOnly,
            ..Default::default()
        };
        let play_tap = MemoryTap::new();
        let pub_client = WebRtcClient::new(tcp_cfg.clone());
        let play_client = WebRtcClient::new(tcp_cfg).with_tap(play_tap.clone());

        let publisher = Publisher::start(pub_client, whip_url, VideoCodecCommon::VP8, 64).await;

        let (play_tx, mut play_rx) = mpsc::channel(64);
        let player = Player::start(
            play_client,
            whep_url,
            play_tx,
            4,
            |client, url, sink, rx| Box::pin(client.pull(url, sink.clone(), Some(rx))),
        );

        let mut next_ts_ms = 0u64;
        let mut tick = tokio::time::interval(Duration::from_millis(25));
        let got_tcp_video = timeout(Duration::from_secs(8), async {
            loop {
                tokio::select! {
                    maybe_f = play_rx.recv() => {
                        let Some(f) = maybe_f else { return false; };
                        if matches!(f, MediaFrame::Video { .. }) {
                            return true;
                        }
                    }
                    _ = tick.tick() => {
                        next_ts_ms += 40;
                        publisher.tick(next_ts_ms, 4);
                    }
                }
            }
        })
        .await
        .unwrap_or(false);
        assert!(
            got_tcp_video,
            "TcpOnly WHEP client must receive video over RFC 4571 ICE-TCP"
        );

        let _ = player.control().send(ClientControl::Stop).await;
        let pub_report = publisher.stop().await;
        let play_report = player.join().await;
        assert!(pub_report.frames_published > 0 && pub_report.bytes_sent > 0);
        assert!(play_report.frames_delivered > 0 && play_report.bytes_received > 0);
        for report in [pub_report, play_report] {
            let pair = report.selected_ice_pair.expect("ICE-TCP pair");
            assert_eq!(pair.transport, "tcp");
            assert!(pair.nominated);
        }

        let play_events = play_tap.snapshot();
        assert!(play_events.iter().any(|(_, ev)| matches!(
            ev,
            TapEvent::TransportUnit {
                kind: TapTransportKind::Rtp {
                    transport: RtpWireTransport::TcpInterleaved { .. },
                    ..
                },
                ..
            }
        )));
        env_tcp.tasks.shutdown().await;
    }
}
