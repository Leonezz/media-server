//! Bind sockets and register all signaling handlers before starting a client.
use std::net::Ipv4Addr;

use http_server::server::HttpServer;
use observability::ObservabilityHub;
use stream_center::stream_center::StreamCenter;
use tokio::net::TcpListener;
use webrtc_server::{config::WebRtcServerConfig, server::WebRtcServer};

#[path = "../../../servers/utils/tests/support/services.rs"]
mod services_owner;
use services_owner::ServiceTasks;

pub(super) fn config() -> WebRtcServerConfig {
    WebRtcServerConfig {
        address: "127.0.0.1".parse().unwrap(),
        port: 0,
        candidate_ips: "127.0.0.1".parse().unwrap(),
        ice_tcp: webrtc_server::config::IceTcp::BestEffort,
        ice_timeout_ms: 10_000,
        ..Default::default()
    }
}

pub(super) struct Services {
    pub port: u16,
    pub center: stream_center::stream_center::StreamCenterHandle,
    pub tasks: ServiceTasks,
}

pub(super) async fn start() -> Services {
    let hub = ObservabilityHub::with_defaults();
    start_with(hub, config(), |http| http).await
}

pub(super) async fn start_with(
    hub: ObservabilityHub,
    config: WebRtcServerConfig,
    configure_http: impl FnOnce(HttpServer) -> HttpServer,
) -> Services {
    start_authorized(
        hub,
        config,
        server_utils::auth::AdmissionService::local_development(),
        configure_http,
    )
    .await
}

pub(super) async fn start_authorized(
    hub: ObservabilityHub,
    config: WebRtcServerConfig,
    auth: server_utils::auth::AdmissionService,
    configure_http: impl FnOnce(HttpServer) -> HttpServer,
) -> Services {
    let center = StreamCenter::with_observability(hub.clone());
    let sc_tx = center.handle();
    let mut tasks = ServiceTasks::new(center);
    let server = WebRtcServer::new(config, sc_tx.clone())
        .with_observability(hub.clone())
        .prepare()
        .await
        .unwrap();
    let bus = server.signaling();
    tasks.start(|stop| server.run_until(stop));

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let http = HttpServer::try_new(listener, sc_tx.clone(), Some(bus), auth)
        .unwrap()
        .with_observability(hub);
    let http = configure_http(http);
    tasks.start(|stop| http.run_until(stop));
    Services {
        port,
        center: sc_tx,
        tasks,
    }
}
