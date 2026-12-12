//! Full ICE with real local TURN allocations on both ends.
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6};

use super::{
    http::{extract_resource_id_from_tap, send_http_request},
    opus::{Loopback, Output},
    services,
};
use client_utils::tap::{TapDir, TapEvent, TapSignalingEvent};
use webrtc_client::client::{IceTransportPolicy, WebRtcClientConfig};
use webrtc_server::config::WebRtcServerConfig;

pub(super) async fn relay_only() {
    use iana_formats::protocol_numbers::{ProtocolNumberStatic, UDP};
    use observability::ObservabilityHub;
    use server_utils::{
        auth::{AuthCredential, AuthDecision, AuthMiddleware},
        contracts::webrtc::{IceMode, IceServerConfig},
    };
    use turn_server::server::TurnServer;

    let (hub, _layer) = ObservabilityHub::with_defaults();

    // 1. Start in-process TurnServer on loopback UDP with generic `AuthMiddleware`!
    #[derive(Debug)]
    struct TurnLongTermAuth;

    impl AuthMiddleware for TurnLongTermAuth {
        fn authenticate<'a>(
            &'a self,
            _request: &'a server_utils::auth::AuthRequest,
        ) -> server_utils::auth::AuthFuture<'a> {
            Box::pin(async { AuthDecision::unauthorized("turn long-term credentials required") })
        }

        fn authenticate_stun<'a>(
            &'a self,
            request: &'a server_utils::auth::AuthRequest,
        ) -> server_utils::auth::StunAuthFuture<'a> {
            Box::pin(async move {
                match &request.credential {
                    AuthCredential::Stun {
                        username: Some(u), ..
                    } if u == "alice" => Ok(Some(
                        server_utils::auth::StunSecret::long_term_from_password(
                            "alice",
                            "yams.local",
                            "nonce-e2e",
                            "secret",
                        ),
                    )),
                    _ => Err(AuthDecision::stun_challenge(
                        "missing credentials",
                        "yams.local",
                        "nonce-e2e",
                    )),
                }
            })
        }
    }

    let turn_sock = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let turn_addr = turn_sock.local_addr().unwrap();
    let turn_srv = TurnServer::new(
        UDP::PROTOCOL,
        turn_addr,
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
        SocketAddrV6::new(Ipv6Addr::LOCALHOST, 0, 0, 0),
    )
    .unwrap()
    .with_auth(std::sync::Arc::new(TurnLongTermAuth))
    .with_observability(hub.clone());
    tokio::spawn(async move {
        let _ = turn_srv.serve_udp_with_socket(turn_sock).await;
    });

    // 2. Start WebRtcServer in `IceMode::Full` configured to gather `relay` from `turn_srv`!
    let turn_cfg = IceServerConfig::turn(format!("turn:{turn_addr}"), "alice", "secret");

    let config = WebRtcServerConfig {
        ice_mode: IceMode::Full,
        enable_tcp: false,
        ice_servers: vec![turn_cfg.clone()],
        ..services::config()
    };
    let http_port =
        services::start_with(hub, config, |http| http.with_ice_servers(vec![turn_cfg])).await;

    // 3. Drive Full-ICE WHIP -> WHEP via `WebRtcClient` (`RelayOnly` + `OPTIONS` `Link` TURN discovery)!
    let relay_cfg = WebRtcClientConfig {
        transport_policy: IceTransportPolicy::RelayOnly,
        preflight_options: true,
        ..Default::default()
    };

    let mut live = Loopback::connect(
        http_port,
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
        }) if !sdp_text.contains("a=ice-lite")
    )));

    // Verify both WebRTC Full-ICE observability AND TurnServer allocation observability!
    let whip_id = extract_resource_id_from_tap(pub_tap);
    let (code, _, sess_body) = send_http_request(
        http_port,
        "GET",
        &format!("/rest/v1/sessions/{whip_id}"),
        None,
        "",
    )
    .await;
    assert_eq!(code, 200);
    let sess: serde_json::Value = serde_json::from_str(&sess_body).unwrap();
    assert_eq!(sess["snapshot"]["ice"]["mode"], "full");
    assert_eq!(sess["snapshot"]["ice"]["state"], "completed");
    assert_eq!(sess["snapshot"]["ice"]["nominated"], true);
    assert!(sess["snapshot"]["ice"]["checklist"].is_object());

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

    live.stop().await;
}
