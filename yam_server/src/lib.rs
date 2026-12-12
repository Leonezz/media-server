use std::{error::Error, io, net::IpAddr, sync::Arc, time::Duration};

use http_server::{
    config::{
        HttpServerConfig, MonitoringEndpointsInfo, MoqEndpointInfo, ProtocolEndpointInfo,
        ServerProtocolsInfo,
    },
    server::HttpServer,
};
use observability::ObservabilityHub;
use rtsp_server::server::RtspServer;
use server_utils::{auth::noop_auth_middleware, service_bus::ServiceBus};
use stream_center::stream_center::StreamCenter;
use tokio::{net::TcpListener, signal, sync::watch, task::JoinSet, time::timeout};
use tokio_util::sync::CancellationToken;

pub mod cli;
pub mod config;
pub mod errors;

use config::AppConfig;
use errors::{AppError, AppResult};

const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

pub async fn app_run(config: AppConfig) -> AppResult<()> {
    let (obs_hub, _layer) = ObservabilityHub::with_defaults();
    let _ = obs_hub.install_prometheus_recorder();
    app_run_with_observability(config, obs_hub).await
}

pub async fn app_run_with_observability(
    config: AppConfig,
    obs_hub: ObservabilityHub,
) -> AppResult<()> {
    Application::start(config, obs_hub)
        .await?
        .run_until(shutdown_signal())
        .await
}

async fn shutdown_signal() -> io::Result<()> {
    #[cfg(unix)]
    {
        let mut term = signal::unix::signal(signal::unix::SignalKind::terminate())?;
        tokio::select! {
            result = signal::ctrl_c() => result,
            _ = term.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    signal::ctrl_c().await
}

type Services = JoinSet<AppResult<&'static str>>;

// The center must remain available while the protocol tasks close their sessions.
struct Application {
    protocols: Services,
    center: Services,
    stop_protocols: CancellationToken,
    stop_center: CancellationToken,
    discovery: watch::Sender<ServerProtocolsInfo>,
}

async fn bind_tcp(
    name: &'static str,
    enabled: bool,
    address: IpAddr,
    port: u16,
) -> AppResult<(Option<TcpListener>, ProtocolEndpointInfo)> {
    if !enabled {
        return Ok((None, ProtocolEndpointInfo { enabled, port }));
    }
    let listener = TcpListener::bind((address, port))
        .await
        .map_err(AppError::service(name))?;
    let port = listener
        .local_addr()
        .map_err(AppError::service(name))?
        .port();
    Ok((Some(listener), ProtocolEndpointInfo { enabled, port }))
}

fn spawn_service<E: Error + Send + Sync + 'static>(
    services: &mut Services,
    name: &'static str,
    serve: impl Future<Output = Result<(), E>> + Send + 'static,
) {
    services.spawn(async move {
        serve.await.map_err(AppError::service(name))?;
        Ok(name)
    });
}

impl Application {
    async fn start(config: AppConfig, obs_hub: ObservabilityHub) -> AppResult<Self> {
        let mut stream_center = StreamCenter::with_observability(obs_hub.clone());
        let tx = stream_center.handle();
        let service_bus = ServiceBus::new();
        let auth = noop_auth_middleware();

        // Every explicitly enabled endpoint is required. Keep the bound handles local until
        // preparation succeeds, so any early return rolls the whole startup back.
        let (rtmp_listener, rtmp) = bind_tcp(
            "RTMP",
            config.rtmp_server.enable,
            config.rtmp_server.address,
            config.rtmp_server.port,
        )
        .await?;
        let (rtsp_listener, rtsp) = bind_tcp(
            "RTSP",
            config.rtsp_server.enable,
            config.rtsp_server.address,
            config.rtsp_server.port,
        )
        .await?;
        let (http_listener, http) = bind_tcp(
            "HTTP",
            config.http_server.enable,
            config.http_server.address,
            config.http_server.port,
        )
        .await?;

        let moq = if config.moq_server.enable {
            let moq = &config.moq_server;
            let cfg = moq_server::config::MoqServerConfig {
                enable: true,
                address: moq.address,
                port: moq.port,
                webtransport_path: moq.webtransport_path.clone(),
                cert_path: moq.cert_path.clone(),
                key_path: moq.key_path.clone(),
                max_concurrent_sessions: moq.max_concurrent_sessions,
                max_pending_video_groups: moq.max_pending_video_groups,
                setup_timeout_ms: moq.setup_timeout_ms,
                idle_timeout_ms: moq.idle_timeout_ms,
            };
            let mut server = moq_server::server::MoqServer::new(cfg, tx.clone())
                .map_err(AppError::service("MoQ"))?
                .with_observability(obs_hub.clone())
                .with_auth(auth.clone());
            server.bind().map_err(AppError::service("MoQ"))?;
            Some(server)
        } else {
            None
        };

        let ice_servers = config.webrtc_server.parsed_ice_servers();
        let webrtc = if config.webrtc_server.enable {
            let rtc = &config.webrtc_server;
            let cfg = webrtc_server::config::WebRtcServerConfig {
                enable: true,
                address: rtc.address.to_string(),
                port: rtc.port,
                candidate_ips: rtc.parsed_candidate_ips(),
                announced_ips: rtc.parsed_announced_ips(),
                ice_mode: rtc.parsed_ice_mode(),
                // HTTP is already bound. The ICE driver can fall back to an ephemeral TCP
                // port on an actual collision, including when either side requested port 0.
                enable_tcp: rtc.enable_tcp,
                ice_servers: ice_servers.clone(),
                ice_timeout_ms: rtc.ice_timeout_ms,
            };
            Some(
                webrtc_server::server::WebRtcServer::new(cfg, tx.clone(), service_bus.clone())
                    .map_err(AppError::service("WebRTC"))?
                    .with_observability(obs_hub.clone())
                    .prepare()
                    .await
                    .map_err(AppError::service("WebRTC"))?,
            )
        } else {
            None
        };

        let hashes = moq.as_ref().map(|s| s.cert_hashes_handle());
        let info = ServerProtocolsInfo {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            rtmp,
            rtsp,
            http,
            webrtc_udp: ProtocolEndpointInfo {
                enabled: webrtc.is_some(),
                port: webrtc
                    .as_ref()
                    .map_or(config.webrtc_server.port, |s| s.bound_port()),
            },
            moq: MoqEndpointInfo {
                enabled: moq.is_some(),
                port: moq
                    .as_ref()
                    .map_or(config.moq_server.port, |s| s.bound_port()),
                webtransport_path: config.moq_server.webtransport_path,
                cert_sha256_hashes: hashes
                    .as_ref()
                    .map_or_else(Vec::new, |h| h.current_sha256_hashes()),
            },
            monitoring: Some(MonitoringEndpointsInfo {
                service_name: config.observability.service_name,
                otlp_enable: config.observability.otlp_enable,
                otlp_endpoint: config.observability.otlp_endpoint,
                prometheus_url: config.observability.prometheus_url,
                grafana_url: config.observability.grafana_url,
                grafana_embed_url: config.observability.grafana_embed_url,
                jaeger_url: config.observability.jaeger_url,
            }),
        };
        let (discovery, endpoints) = watch::channel(info);
        let mut app = Self {
            protocols: JoinSet::new(),
            center: JoinSet::new(),
            stop_protocols: CancellationToken::new(),
            stop_center: CancellationToken::new(),
            discovery,
        };

        let stop = app.stop_center.clone();
        spawn_service(&mut app.center, "StreamCenter", async move {
            stream_center.run_until(stop.cancelled()).await
        });

        if let Some(listener) = rtmp_listener {
            let server = rtmp_server::server::RtmpServer::new(
                rtmp_server::config::RtmpServerConfig {
                    address: config.rtmp_server.address,
                    port: rtmp.port,
                    chunk_size: config.rtmp_server.chunk_size,
                    write_timeout_ms: config.rtmp_server.write_timeout_ms,
                    read_timeout_ms: config.rtmp_server.read_timeout_ms,
                },
                tx.clone(),
            )
            .with_observability(obs_hub.clone())
            .with_auth(auth.clone());
            let stop = app.stop_protocols.clone();
            spawn_service(&mut app.protocols, "RTMP", async move {
                server.serve_until(listener, stop).await
            });
        }
        if let Some(listener) = rtsp_listener {
            let server = RtspServer::new(
                tx.clone(),
                rtsp_server::config::RtspServerConfig {
                    address: config.rtsp_server.address,
                    port: rtsp.port,
                },
            )
            .with_observability(obs_hub.clone())
            .with_auth(auth.clone());
            let stop = app.stop_protocols.clone();
            spawn_service(&mut app.protocols, "RTSP", async move {
                server.serve_until(listener, stop).await
            });
        }
        if let Some(server) = moq {
            spawn_service(
                &mut app.protocols,
                "MoQ",
                server.run_until(app.stop_protocols.clone()),
            );
        }
        if let Some(server) = webrtc {
            spawn_service(
                &mut app.protocols,
                "WebRTC",
                server.run_until(app.stop_protocols.clone()),
            );
        }
        if let Some(listener) = http_listener {
            let mut server = HttpServer::new(
                HttpServerConfig {
                    address: config.http_server.address,
                    port: http.port,
                    workers: config.http_server.workers,
                },
                tx,
                service_bus,
            )
            .with_protocols_watch(endpoints)
            .with_observability(obs_hub)
            .with_auth(auth)
            .with_ice_servers(ice_servers);
            if let Some(handle) = hashes {
                server = server
                    .with_moq_cert_hashes_getter(Arc::new(move || handle.current_sha256_hashes()));
            }
            let stop = app.stop_protocols.clone();
            spawn_service(&mut app.protocols, "HTTP", async move {
                server.serve_until(listener, stop).await
            });
        }
        let endpoints = {
            let info = app.discovery.borrow();
            [
                ("HTTP", http.enabled.then_some(http.port)),
                ("RTMP", rtmp.enabled.then_some(rtmp.port)),
                ("RTSP", rtsp.enabled.then_some(rtsp.port)),
                (
                    "WebRTC UDP",
                    info.webrtc_udp.enabled.then_some(info.webrtc_udp.port),
                ),
                ("MoQ UDP", info.moq.enabled.then_some(info.moq.port)),
            ]
            .into_iter()
            .filter_map(|(name, port)| port.map(|port| format!("{name} {port}")))
            .collect::<Vec<_>>()
            .join(", ")
        };
        tracing::info!(%endpoints, "enabled services ready");
        println!("YAMS ready ({endpoints})");
        Ok(app)
    }

    async fn run_until(mut self, stop: impl Future<Output = io::Result<()>>) -> AppResult<()> {
        let result = tokio::select! {
            signal = stop => signal.map_err(AppError::Signal),
            Some(exit) = self.protocols.join_next() => Err(unexpected_exit(exit)),
            Some(exit) = self.center.join_next() => Err(unexpected_exit(exit)),
        };

        self.discovery.send_modify(|info| {
            info.http.enabled = false;
            info.rtmp.enabled = false;
            info.rtsp.enabled = false;
            info.webrtc_udp.enabled = false;
            info.moq.enabled = false;
        });
        let drained = timeout(SHUTDOWN_TIMEOUT, async {
            let mut first_error = None;
            for (stop, tasks) in [
                (&self.stop_protocols, &mut self.protocols),
                (&self.stop_center, &mut self.center),
            ] {
                stop.cancel();
                while let Some(exit) = tasks.join_next().await {
                    if let Err(err) = exit.map_err(AppError::Task).and_then(|out| out) {
                        tracing::error!(%err, "service failed during shutdown");
                        first_error.get_or_insert(err);
                    }
                }
            }
            first_error.map_or(Ok(()), Err)
        })
        .await;
        if drained.is_err() {
            tracing::warn!("shutdown deadline reached, aborting remaining services");
            self.protocols.shutdown().await;
            self.center.shutdown().await;
        }
        result.and(drained.unwrap_or(Err(AppError::ShutdownTimeout)))
    }
}

fn unexpected_exit(exit: Result<AppResult<&'static str>, tokio::task::JoinError>) -> AppError {
    match exit {
        Err(err) => AppError::Task(err),
        Ok(Err(err)) => err,
        Ok(Ok(name)) => AppError::UnexpectedExit(name),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use server_utils::contracts::webrtc::{WhepPlayRequest, WhipPublishRequest};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        net::{TcpStream, UdpSocket},
    };

    const LOCAL: &str = "127.0.0.1";

    fn local_config() -> AppConfig {
        serde_json::from_value(serde_json::json!({
            "rtmp_server": { "enable": true, "address": LOCAL, "port": 0, "chunk_size": 4096,
                "write_timeout_ms": 30000, "read_timeout_ms": 30000 },
            "rtsp_server": { "enable": true, "address": LOCAL, "port": 0 },
            "http_server": { "enable": true, "address": LOCAL, "port": 0, "workers": 1 },
            "webrtc_server": { "enable": true, "address": LOCAL, "port": 0, "candidate_ips": LOCAL },
            "moq_server": { "enable": true, "address": LOCAL, "port": 0 }
        })).unwrap()
    }

    async fn request(port: u16, request_line: &str) -> String {
        timeout(Duration::from_secs(3), async {
            let mut conn = TcpStream::connect((LOCAL, port)).await.unwrap();
            conn.write_all(format!("{request_line} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\nContent-Length: 0\r\n\r\n").as_bytes()).await.unwrap();
            let mut response = String::new();
            conn.read_to_string(&mut response).await.unwrap();
            response
        }).await.expect("request did not complete")
    }

    #[tokio::test]
    async fn ephemeral_endpoints_are_ready_and_shutdown_releases_sessions_and_listeners() {
        let (hub, _layer) = ObservabilityHub::with_defaults();
        let app = Application::start(local_config(), hub).await.unwrap();
        let state = app.discovery.subscribe();
        let actual = state.borrow().clone();
        let port = actual.http.port;
        // No sleep or readiness polling. A missing stream proves the WHEP handler ran.
        let answer = request(port, "POST /webrtc/v1/whep/live/missing").await;
        assert!(answer.starts_with("HTTP/1.1 404"), "{answer}");
        let response = request(port, "GET /rest/v1/server-info").await;
        let (_, body) = response.split_once("\r\n\r\n").unwrap();
        let info: ServerProtocolsInfo = serde_json::from_str(body).unwrap();
        assert_eq!(info.http.port, port);
        assert!(!info.moq.cert_sha256_hashes.is_empty());
        for endpoint in [info.http, info.rtsp, info.rtmp, info.webrtc_udp] {
            assert!(endpoint.enabled && endpoint.port > 0);
        }
        assert!(info.moq.enabled && info.moq.port > 0);
        assert!(
            UdpSocket::bind((LOCAL, info.webrtc_udp.port))
                .await
                .is_err()
        );
        assert!(UdpSocket::bind((LOCAL, info.moq.port)).await.is_err());

        let mut rtmp = TcpStream::connect((LOCAL, info.rtmp.port)).await.unwrap();
        let mut rtsp = TcpStream::connect((LOCAL, info.rtsp.port)).await.unwrap();
        let mut sse = TcpStream::connect((LOCAL, port)).await.unwrap();
        sse.write_all(b"GET /rest/v1/events/stream HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .await
            .unwrap();
        let mut first = [0; 12];
        timeout(Duration::from_secs(3), sse.read_exact(&mut first))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&first, b"HTTP/1.1 200");
        timeout(Duration::from_secs(3), app.run_until(async { Ok(()) }))
            .await
            .unwrap()
            .unwrap();
        assert!(!state.borrow().webrtc_udp.enabled);
        assert!(!state.borrow().http.enabled);

        for conn in [&mut rtmp, &mut rtsp, &mut sse] {
            let result = timeout(Duration::from_secs(1), conn.read_to_end(&mut Vec::new()))
                .await
                .unwrap();
            assert!(result.is_ok() || result.unwrap_err().kind() == io::ErrorKind::ConnectionReset);
        }
        for port in [port, info.rtmp.port, info.rtsp.port] {
            TcpListener::bind((LOCAL, port)).await.unwrap();
        }
        for port in [info.webrtc_udp.port, info.moq.port] {
            UdpSocket::bind((LOCAL, port)).await.unwrap();
        }
    }

    #[tokio::test]
    async fn failed_bind_rolls_back_previously_prepared_listeners() {
        let reserved = TcpListener::bind((LOCAL, 0)).await.unwrap();
        let mut config = local_config();
        config.http_server.port = reserved.local_addr().unwrap().port();
        let first = TcpListener::bind((LOCAL, 0)).await.unwrap();
        let rtmp_port = first.local_addr().unwrap().port();
        config.rtmp_server.port = rtmp_port;
        drop(first);
        let result = Application::start(config, ObservabilityHub::noop()).await;
        assert!(matches!(
            result,
            Err(AppError::Service { name: "HTTP", .. })
        ));
        TcpListener::bind((LOCAL, rtmp_port)).await.unwrap();
    }

    #[tokio::test]
    async fn service_exit_stops_other_listeners_and_clears_discovery() {
        let mut app = Application::start(local_config(), ObservabilityHub::noop())
            .await
            .unwrap();
        let state = app.discovery.subscribe();
        let port = state.borrow().http.port;
        app.protocols.spawn(async { Ok("test service") });
        let result = timeout(
            Duration::from_secs(3),
            app.run_until(std::future::pending()),
        )
        .await
        .unwrap();
        assert!(matches!(
            result,
            Err(AppError::UnexpectedExit("test service"))
        ));
        assert!(!state.borrow().rtmp.enabled);
        TcpListener::bind((LOCAL, port)).await.unwrap();
    }

    #[tokio::test]
    async fn partial_registration_only_releases_handlers_owned_by_this_server() {
        let bus = ServiceBus::new();
        let existing = bus.register::<WhepPlayRequest>().await.unwrap();
        let center = StreamCenter::new();
        let tx = center.handle();
        let build = || {
            webrtc_server::server::WebRtcServer::new(
                webrtc_server::config::WebRtcServerConfig {
                    address: LOCAL.into(),
                    candidate_ips: vec![LOCAL.parse().unwrap()],
                    port: 0,
                    ..Default::default()
                },
                tx.clone(),
                bus.clone(),
            )
            .unwrap()
        };
        assert!(build().prepare().await.is_err());
        assert!(!bus.has_service::<WhipPublishRequest>().await);
        assert!(bus.has_service::<WhepPlayRequest>().await);
        drop(existing);
        let prepared = build().prepare().await.unwrap();
        assert!(bus.has_service::<WhipPublishRequest>().await);
        drop(prepared);
        assert!(!bus.has_service::<WhipPublishRequest>().await);
        assert!(!bus.has_service::<WhepPlayRequest>().await);
    }
}
