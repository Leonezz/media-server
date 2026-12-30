//! Full ICE with real local TURN allocations on both ends.
use ice_formats::{IceMode, IceServerConfig, IceWireTransport};
use std::{
    net::{Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6},
    sync::Arc,
};

use super::{
    http::{extract_resource_id_from_tap, send_http_request, wait_for_session},
    opus::{Loopback, Output},
    services,
};
use client_utils::{
    http::HttpClientConfig,
    tap::{MemoryTap, TapDir, TapEvent, TapSignalingEvent, TapTransportKind},
    tls::ClientTlsConfig,
};
use rtp_formats::rtcp::{RtcpPacket, compound_packet::RtcpCompoundPacket};
use tokio::net::{TcpListener, UdpSocket};
use webrtc_client::client::{IceTransportPolicy, WebRtcClientConfig};
use webrtc_server::config::WebRtcServerConfig;
use wire_codec::WireDecode;

// A locally packetized frame alone does not confirm a tunnel write. Match the
// sender report to the peer's observed SSRC and require a usable clock identity.
fn has_sender_report(tap: &MemoryTap, direction: TapDir, ssrc: u32) -> bool {
    tap.snapshot().into_iter().any(|(_, event)| {
        let TapEvent::TransportUnit {
            direction: actual,
            kind: TapTransportKind::Rtcp { .. },
            payload,
            ..
        } = event else {
            return false;
        };
        if actual != direction {
            return false;
        }
        let Ok(compound) = RtcpCompoundPacket::decode_exact(payload) else {
            return false;
        };
        let packets = compound.packets();
        packets.iter().any(|packet| matches!(packet,
            RtcpPacket::SenderReport(sr) if sr.sender_ssrc == ssrc
                && sr.sender_info.sender_packet_count > 0
                && sr.sender_info.sender_octet_count > 0
                && u64::from(sr.sender_info.ntp_timestamp) != 0
        )) && packets.iter().any(|packet| matches!(packet,
            RtcpPacket::SourceDescription(sdes) if sdes.get_cname_of(ssrc).is_some_and(|name| !name.is_empty())
        ))
    })
}

pub(super) async fn relay_only(wire: IceWireTransport) {
    use observability::ObservabilityHub;
    use server_utils::auth::{StunAuthError, StunCredential, StunCredentialProvider};
    use server_utils::tls::{CertificateSource, ServerTlsConfig};
    use turn_server::server::TurnServer;

    let hub = ObservabilityHub::with_defaults();

    // Only one TURN listener is advertised, so a tunnel cannot fall back to UDP.
    #[derive(Debug)]
    struct TurnLongTermAuth;

    impl StunCredentialProvider for TurnLongTermAuth {
        fn lookup<'a>(
            &'a self,
            request: &'a server_utils::auth::StunAuthRequest,
        ) -> server_utils::auth::StunAuthFuture<'a> {
            Box::pin(async move {
                match &request.credential {
                    StunCredential {
                        username: Some(u), ..
                    } if u == "alice" => Ok(server_utils::auth::StunDecision::Verify(
                        server_utils::auth::StunSecret::long_term_from_password(
                            "alice",
                            "yams.local",
                            "nonce-e2e",
                            "secret",
                        ),
                    )),
                    _ => Err(StunAuthError::challenge("yams.local", "nonce-e2e")),
                }
            })
        }
    }

    let mut turn_srv = TurnServer::new(
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
        SocketAddrV6::new(Ipv6Addr::LOCALHOST, 0, 0, 0),
        Arc::new(TurnLongTermAuth),
    )
    .with_peer_policy(turn_server::allocation_engine::RelayPeerPolicy::AllowLoopback)
    .with_observability(hub.clone());

    let mut ice_tls = ClientTlsConfig::default();
    if matches!(wire, IceWireTransport::Tls | IceWireTransport::Dtls) {
        let acceptor = ServerTlsConfig::new(CertificateSource::Ephemeral)
            .with_san_names(vec!["localhost".to_owned()])
            .prepare()
            .await
            .unwrap();
        let certificate = acceptor.resolver().current_dtls_certificate().unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(rustls_pki_types::CertificateDer::from(
                certificate.certificate.clone(),
            ))
            .unwrap();
        ice_tls = ClientTlsConfig::with_roots(Arc::new(roots));
        turn_srv = if wire == IceWireTransport::Tls {
            turn_srv.with_tls(acceptor)
        } else {
            turn_srv.with_dtls(certificate)
        };
    }
    let bind = (Ipv4Addr::LOCALHOST, 0);
    let turn_srv = match wire {
        IceWireTransport::Udp | IceWireTransport::Dtls => {
            turn_srv.from_udp(UdpSocket::bind(bind).await.unwrap())
        }
        IceWireTransport::Tcp | IceWireTransport::Tls => {
            turn_srv.from_tcp(TcpListener::bind(bind).await.unwrap())
        }
    };
    let turn_addr = turn_srv.local_addr().unwrap();
    let url = match wire {
        IceWireTransport::Udp => format!("turn:{turn_addr}"),
        IceWireTransport::Tcp => format!("turn:{turn_addr}?transport=tcp"),
        IceWireTransport::Tls => format!("turns:{turn_addr}?transport=tcp"),
        IceWireTransport::Dtls => format!("turns:{turn_addr}?transport=udp"),
    };
    let turn_cfg = IceServerConfig::turn(url, "alice", "secret");

    assert_eq!(turn_cfg.wire_transport().unwrap(), wire);
    let config = WebRtcServerConfig {
        ice_mode: IceMode::Full,
        ice_tls: ice_tls.clone(),
        ice_tcp: webrtc_server::config::IceTcp::Disabled,
        ice_servers: vec![turn_cfg.clone()].try_into().unwrap(),
        ..services::config()
    };
    let mut services = services::start_with(hub, config, |http| {
        http.with_client_ice_servers(vec![turn_cfg])
    })
    .await;
    let http_port = services.port;

    services.tasks.start(|stop| turn_srv.serve(stop));
    // Both clients learn the endpoint from OPTIONS, with only relay candidates.
    let relay_cfg = WebRtcClientConfig {
        http: HttpClientConfig {
            tls: ice_tls,
            ..Default::default()
        },
        bind_address: Ipv4Addr::LOCALHOST.into(),
        transport_policy: IceTransportPolicy::RelayOnly,
        preflight_options: true,
        ..Default::default()
    };

    let mut live = Loopback::connect(
        services,
        "full_turn",
        relay_cfg.clone(),
        relay_cfg,
        Output::TokioChannel,
    )
    .await;
    live.expect_opus(b"FULL_ICE_OPUS").await;
    let pub_tap = live.publisher_tap();

    // In Full mode, server Answer MUST NOT contain `a=ice-lite`!
    assert!(pub_tap.snapshot().iter().any(|(_, ev)| matches!(
        ev,
        TapEvent::Signaling(TapSignalingEvent::Sdp {
            kind: "whip-answer",
            direction: TapDir::Rx,
            sdp_text,
            negotiation: None,
        }) if !sdp_text.contains("a=ice-lite")
    )));

    // This fixture has one Opus track. Check both directions across the
    // network, including the server's receipt of the WHIP sender report.
    for (tap, direction, packets, reports) in [
        (pub_tap, TapDir::Tx, "packets_rx", "sr_rx_count"),
        (live.player_tap(), TapDir::Rx, "packets_tx", "sr_tx_count"),
    ] {
        let id = extract_resource_id_from_tap(tap);
        let sess = wait_for_session(http_port, &id, |report| {
            let track = &report["snapshot"]["media"]["tracks"][0];
            track[packets].as_u64().is_some_and(|n| n > 0)
                && track[reports].as_u64().is_some_and(|n| n > 0)
                && track["ssrc"]
                    .as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .is_some_and(|ssrc| has_sender_report(tap, direction, ssrc))
        })
        .await;
        assert_eq!(sess["snapshot"]["ice"]["mode"], "full");
        assert_eq!(sess["snapshot"]["ice"]["state"], "completed");
        assert_eq!(sess["snapshot"]["ice"]["nominated"], true);
        assert!(sess["snapshot"]["ice"]["checklist"].is_object());
    }

    let (code, _, ov_body) =
        send_http_request(http_port, "GET", "/rest/v1/overview", None, "").await;
    assert_eq!(code, 200);
    let ov: serde_json::Value = serde_json::from_str(&ov_body).unwrap();
    assert!(
        ov["active_nodes_by_kind"]["turn_allocation"]
            .as_u64()
            .unwrap_or(0)
            >= 2,
        "WebRtcServer and RelayOnly WebRtcClient must allocate live relays on TurnServer, got: {ov}"
    );

    let (publisher, player) = live.stop().await;
    assert!(publisher.packetized.audio && player.received.audio);
    for report in [publisher, player] {
        let pair = report.selected_ice_pair.expect("no selected ICE pair");
        assert!(pair.nominated);
        assert_eq!(pair.local_type, "relay", "{wire:?}");
    }
}
