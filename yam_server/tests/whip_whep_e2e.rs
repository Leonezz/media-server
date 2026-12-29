//! WHIP/WHEP signaling, transport, media delivery and observability on loopback.
#[path = "common/h264.rs"]
mod h264;
#[path = "whip_whep_e2e/http.rs"]
mod http;
#[path = "whip_whep_e2e/opus.rs"]
mod opus;
#[path = "whip_whep_e2e/peer.rs"]
mod peer;
#[path = "whip_whep_e2e/restart.rs"]
mod restart;
#[path = "whip_whep_e2e/rtx.rs"]
mod rtx;
#[path = "whip_whep_e2e/services.rs"]
mod services;
#[path = "whip_whep_e2e/signaling.rs"]
mod signaling;
#[path = "whip_whep_e2e/simulcast.rs"]
mod simulcast;
#[path = "whip_whep_e2e/turn.rs"]
mod turn;

use http::{extract_header, extract_resource_id_from_tap, send_http_request, wait_for_session};
use peer::{WHEP_OFFER, WHIP_OFFER};

#[test]
fn test_example_config_parses_webrtc_section() {
    let manifest_dir = env!("CARGO_MANIFEST_DIR");
    let path = format!("{}/../config/config.example.ini", manifest_dir);
    let cfg = yam_server::config::AppConfig::load(yam_server::cli::AppCli {
        config: Some(path.into()),
        ..Default::default()
    })
    .unwrap();
    assert!(cfg.webrtc().is_some());
}

#[tokio::test]
async fn test_whip_whep_http_signaling_end_to_end() {
    signaling::negotiation().await;
}

#[tokio::test]
async fn test_whip_to_whep_full_media_plane_opus_loopback() {
    let mut live = opus::Loopback::start(
        "media",
        Default::default(),
        Default::default(),
        opus::Output::FuturesSink,
    )
    .await;
    live.expect_opus(b"OPUS_LIVE_E2E_VERIFIED_987654").await;
    live.stop().await;
}

#[tokio::test]
async fn test_observability_endpoints_and_topology_e2e() {
    use observability::ObservabilityHub;

    let hub = ObservabilityHub::with_defaults();
    let _telemetry = observability::TelemetryRuntime::start(&hub);

    let services = services::start_with(hub, services::config(), |http| http).await;
    let http_port = services.port;

    // 1. Publish WHIP + subscribe WHEP
    let (code, whip_head, _) = send_http_request(
        http_port,
        "POST",
        "/webrtc/v1/whip/live/obs_e2e",
        Some("application/sdp"),
        WHIP_OFFER,
    )
    .await;
    assert_eq!(code, 201);
    let whip_loc = extract_header(&whip_head, "location").unwrap();
    let whip_id = whip_loc.rsplit('/').next().unwrap();

    let (code, whep_head, _) = send_http_request(
        http_port,
        "POST",
        "/webrtc/v1/whep/live/obs_e2e",
        Some("application/sdp"),
        &WHEP_OFFER,
    )
    .await;
    assert_eq!(code, 201);
    let whep_loc = extract_header(&whep_head, "location").unwrap();
    let whep_id = whep_loc.rsplit('/').next().unwrap();

    // 2. Verify /metrics (Prometheus text)
    let (code, _, prom_body) = send_http_request(http_port, "GET", "/metrics", None, "").await;
    assert_eq!(code, 200);
    assert!(prom_body.contains("yams_webrtc_signaling_requests_total"));
    assert!(prom_body.contains("yams_streams_active"));

    // 3. Verify /rest/v1/overview
    let (code, _, ov_body) =
        send_http_request(http_port, "GET", "/rest/v1/overview", None, "").await;
    assert_eq!(code, 200);
    let ov: serde_json::Value = serde_json::from_str(&ov_body).unwrap();
    assert_eq!(ov["active_nodes_by_kind"]["stream"], 1);
    assert_eq!(ov["active_nodes_by_kind"]["webrtc_session"], 2);

    // 4. Verify /rest/v1/streams/live/obs_e2e topology links publisher & subscriber session_ids
    let (code, _, stream_body) =
        send_http_request(http_port, "GET", "/rest/v1/streams/live/obs_e2e", None, "").await;
    assert_eq!(code, 200);
    let stream_rep: serde_json::Value = serde_json::from_str(&stream_body).unwrap();
    assert_eq!(
        stream_rep["snapshot"]["topology"]["publisher"]["session_id"],
        whip_id
    );
    assert_eq!(
        stream_rep["snapshot"]["topology"]["subscribers"][0]["session_id"],
        whep_id
    );

    // 5. Verify /rest/v1/sessions/{whip_id}
    let (code, _, sess_body) = send_http_request(
        http_port,
        "GET",
        &format!("/rest/v1/sessions/{whip_id}"),
        None,
        "",
    )
    .await;
    assert_eq!(code, 200);
    let sess_rep: serde_json::Value = serde_json::from_str(&sess_body).unwrap();
    assert_eq!(sess_rep["snapshot"]["role"], "whip_publish");
    assert_eq!(sess_rep["lifecycle"]["state"], "active");

    // 6. Verify /rest/v1/events
    let (code, _, ev_body) = send_http_request(http_port, "GET", "/rest/v1/events", None, "").await;
    assert_eq!(code, 200);
    let events: serde_json::Value = serde_json::from_str(&ev_body).unwrap();
    assert!(
        events["events"]
            .as_array()
            .is_some_and(|arr| !arr.is_empty())
    );

    // 7. DELETE WHIP session and verify post-mortem RecentClosedRing lookup!
    let (code, _, _) = send_http_request(http_port, "DELETE", &whip_loc, None, "").await;
    assert_eq!(code, 200);

    let closed_rep = wait_for_session(http_port, whip_id, |report| {
        report["lifecycle"]["state"] == "closed"
    })
    .await;
    assert_eq!(closed_rep["lifecycle"]["state"], "closed");
    assert_eq!(closed_rep["lifecycle"]["reason"], "client_delete");
    services.tasks.shutdown().await;
}

#[tokio::test]
async fn test_whip_whep_phase1_conflict_link_headers_and_auth_middleware() {
    signaling::authorization().await;
}

#[tokio::test]
async fn test_zero_downtime_ice_restart_during_live_media() {
    restart::migrate_publisher().await;
}

#[tokio::test]
async fn test_whep_empty_post_server_offer_and_patch_sdp_answer_e2e() {
    use client_utils::tap::{TapDir, TapEvent, TapSignalingEvent};
    use webrtc_client::client::WhepSignalingMode;

    let mut live = opus::Loopback::start(
        "srv_offer",
        Default::default(),
        WhepSignalingMode::ServerOffer,
        opus::Output::TokioChannel,
    )
    .await;
    live.expect_opus(b"SERVER_OFFER_WHEP_OPUS_OK").await;
    let events = live.player_tap().snapshot();
    live.stop().await;
    assert!(events.iter().any(|(_, ev)| {
        matches!(
            ev,
            TapEvent::Signaling(TapSignalingEvent::Sdp {
                kind: "whep-server-offer",
                direction: TapDir::Rx,
                sdp_text,
                negotiation: Some(_),
            }) if sdp_text.contains("a=setup:actpass") && sdp_text.contains("a=sendonly")
        )
    }));
    assert!(events.iter().any(|(_, ev)| {
        matches!(
            ev,
            TapEvent::Signaling(TapSignalingEvent::Sdp {
                kind: "whep-client-answer",
                direction: TapDir::Tx,
                ..
            })
        )
    }));
}

#[tokio::test]
async fn test_ice_tcp_rfc4571_full_media_loopback_e2e() {
    use webrtc_client::client::IceTransportPolicy;

    let mut live = opus::Loopback::start(
        "tcp_media",
        IceTransportPolicy::TcpOnly,
        Default::default(),
        opus::Output::TokioChannel,
    )
    .await;
    live.expect_opus(b"ICE_TCP_RFC4571_LIVE_OPUS").await;

    // Inspect the selected transport while the WHIP session is still active.
    let whip_id = extract_resource_id_from_tap(live.publisher_tap());
    let (code, _, snap_body) = send_http_request(
        live.http_port,
        "GET",
        &format!("/rest/v1/sessions/{whip_id}"),
        None,
        "",
    )
    .await;
    assert_eq!(code, 200);
    let snap: serde_json::Value = serde_json::from_str(&snap_body).unwrap();
    assert_eq!(snap["snapshot"]["ice"]["selected_transport"], "tcp");

    live.stop().await;
}

#[tokio::test]
async fn test_full_ice_cascading_with_in_process_turn_server_e2e() {
    turn::relay_only(ice_formats::IceWireTransport::Udp).await;
}

#[tokio::test]
async fn test_full_ice_turn_tcp_media_and_sender_reports() {
    turn::relay_only(ice_formats::IceWireTransport::Tcp).await;
}

#[tokio::test]
async fn test_full_ice_turn_tls_media_and_sender_reports() {
    turn::relay_only(ice_formats::IceWireTransport::Tls).await;
}

#[tokio::test]
async fn test_full_ice_turn_dtls_media_and_sender_reports() {
    turn::relay_only(ice_formats::IceWireTransport::Dtls).await;
}

#[tokio::test]
async fn test_whip_whep_rfc4588_rtx_bidirectional_loss_recovery_e2e() {
    rtx::recover_loss().await;
}

#[tokio::test]
async fn test_whip_to_whep_rfc8830_msid_passthrough_and_observability_e2e() {
    signaling::msid().await;
}

#[tokio::test]
async fn test_whip_whep_simulcast_three_layers_and_seamless_layer_switch_e2e() {
    simulcast::switch_layers(true).await;
}

#[tokio::test]
async fn simulcast_waits_for_target_idr_while_malformed_opus_is_rejected() {
    simulcast::switch_layers(false).await;
}
