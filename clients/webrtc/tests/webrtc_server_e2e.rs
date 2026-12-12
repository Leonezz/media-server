//! End-to-end `webrtc-client` (`push` + `pull`) <-> `http-server` + `webrtc-server` + `turn-server`
//! + `StreamCenter` closed-loop integration tests.
//!
//! Verifies:
//! 1. All 5 WebRTC video codecs (`H.264/AVC` fragmented FU-A, `HEVC`, `AV1`, `VP9`, `VP8`) + `Opus`
//!    across both compile-time HTTP signaling backends (`NativeHttp1Backend` & `HyperHttpBackend`),
//!    asserting multi-packet `TapQosEvent::FrameLineage`, `HttpRawHead`, `Sdp`, and plaintext
//!    decrypted `TapTransportKind::Rtp`.
//! 2. WHEP Server-Offer mode (empty `POST` -> `201` Server Offer -> `PATCH application/sdp` Client
//!    Answer -> `204`) + HTTP `Bearer` token authentication (`401` rejection without token).
//! 3. Full-ICE + in-process `TurnServer` (`IceTransportPolicy::RelayOnly` + `OPTIONS` RFC 9725
//!    `Link: <turn:...>; rel="ice-server"` discovery + Trickle ICE `PATCH` + 100% TURN relay media).
//! 4. RFC 6544 / RFC 4571 `ICE-TCP` (`IceTransportPolicy::TcpOnly`) active-to-passive media path.
//! 5. 3-layer H.264 Simulcast WHIP (`h`/`m`/`l`) + targeted RTCP `PLI` callback + WHEP
//!    `ClientControl::SelectLayer` (`PATCH /layer` & `DELETE /layer`) switching.
//! 6. Live zero-downtime client UDP port rebind + RFC 9725 `PATCH` (`If-Match: <etag>`) ICE Restart.
//! 7. Ordered WHEP delivery and prompt cancellation while a media sink is blocked.

#[path = "webrtc_server_e2e/backpressure.rs"]
mod backpressure;
#[path = "webrtc_server_e2e/codecs.rs"]
mod codecs;
#[path = "webrtc_server_e2e/environment.rs"]
mod environment;
#[path = "webrtc_server_e2e/fallback.rs"]
mod fallback;
#[path = "webrtc_server_e2e/ice.rs"]
mod ice;
#[path = "webrtc_server_e2e/media.rs"]
mod media;
#[path = "webrtc_server_e2e/simulcast.rs"]
mod simulcast;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_whip_to_whep_all_5_video_codecs_plus_opus_native_http_backend() {
    codecs::run_multicodec_suite_on_backend::<client_utils::http::native::NativeHttp1Backend>(
        "native",
    )
    .await;
}

#[cfg(feature = "hyper-client")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_whip_to_whep_all_5_video_codecs_plus_opus_hyper_http_backend() {
    use client_utils::http::hyper_backend::HyperHttpBackend;
    codecs::run_multicodec_suite_on_backend::<HyperHttpBackend>("hyper").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_whep_server_offer_mode_and_bearer_auth_e2e() {
    codecs::server_offer_and_bearer_auth().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_full_ice_turn_relay_only_with_options_link_discovery_and_ice_tcp_e2e() {
    ice::turn_relay_and_tcp().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_whip_simulcast_layer_switch_and_zero_downtime_udp_rebind_ice_restart_e2e() {
    simulcast::layer_switch_and_udp_restart().await;
}

#[tokio::test]
async fn test_webrtc_default_udp_and_tcp_falls_back_to_tcp_when_udp_blocked() {
    fallback::udp_blocked().await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_whep_stop_cancels_a_blocked_sink_without_reordering_frames() {
    backpressure::stop_during_delivery().await;
}
