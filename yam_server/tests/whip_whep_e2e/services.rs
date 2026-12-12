//! Bind sockets and register all signaling handlers before starting a client.
use std::net::Ipv4Addr;

use http_server::{config::HttpServerConfig, server::HttpServer};
use observability::ObservabilityHub;
use server_utils::service_bus::ServiceBus;
use stream_center::stream_center::StreamCenter;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use webrtc_server::{config::WebRtcServerConfig, server::WebRtcServer};

pub(super) fn config() -> WebRtcServerConfig {
    WebRtcServerConfig {
        enable: true,
        address: Ipv4Addr::LOCALHOST.to_string(),
        port: 0,
        candidate_ips: vec![Ipv4Addr::LOCALHOST.into()],
        enable_tcp: true,
        ice_timeout_ms: 10_000,
        ..Default::default()
    }
}

pub(super) async fn start() -> u16 {
    let (hub, _layer) = ObservabilityHub::with_defaults();
    start_with(hub, config(), |http| http).await
}

pub(super) async fn start_with(
    hub: ObservabilityHub,
    config: WebRtcServerConfig,
    configure_http: impl FnOnce(HttpServer) -> HttpServer,
) -> u16 {
    let mut center = StreamCenter::with_observability(hub.clone());
    let sc_tx = center.get_event_sender();
    tokio::spawn(async move { center.run().await.unwrap() });
    let bus = ServiceBus::new();
    let server = WebRtcServer::new(config, sc_tx.clone(), bus.clone())
        .unwrap()
        .with_observability(hub.clone())
        .prepare()
        .await
        .unwrap();
    tokio::spawn(server.run_until(CancellationToken::new()));

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let http = HttpServer::new(
        HttpServerConfig {
            address: Ipv4Addr::LOCALHOST.into(),
            port,
            workers: 2,
        },
        sc_tx,
        bus,
    )
    .with_observability(hub);
    let http = configure_http(http);
    tokio::spawn(async move { http.serve_with_listener(listener).await.unwrap() });
    port
}
