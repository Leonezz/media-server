use std::{sync::Arc, time::Duration};

use http_server::{
    config::{
        HttpServerConfig, MonitoringEndpointsInfo, MoqEndpointInfo, ProtocolEndpointInfo,
        ServerProtocolsInfo,
    },
    server::HttpServer,
};
use observability::ObservabilityHub;
use rtsp_server::server::RtspServer;
use server_utils::{
    auth::{BearerTokenAuthMiddleware, SharedAuthMiddleware, noop_auth_middleware},
    service_bus::ServiceBus,
};
use stream_center::stream_center;
use tokio::{signal, task::JoinSet, time};
use tokio_util::sync::CancellationToken;
use tracing::{self};

pub mod cli;
pub mod config;
mod errors;

use config::AppConfig;

const SERVER_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
const STREAM_CENTER_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

/// Wait for an OS termination signal (`SIGINT` on all platforms, plus `SIGTERM` on Unix).
pub async fn shutdown_signal() {
    #[cfg(unix)]
    {
        match signal::unix::signal(signal::unix::SignalKind::terminate()) {
            Ok(mut sigterm) => {
                tokio::select! {
                    _ = signal::ctrl_c() => {
                        tracing::info!("received SIGINT; initiating graceful shutdown");
                    }
                    _ = sigterm.recv() => {
                        tracing::info!("received SIGTERM; initiating graceful shutdown");
                    }
                }
            }
            Err(err) => {
                tracing::warn!(
                    "failed to install SIGTERM handler: {}; falling back to Ctrl-C",
                    err
                );
                let _ = signal::ctrl_c().await;
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = signal::ctrl_c().await;
        tracing::info!("received Ctrl-C; initiating graceful shutdown");
    }
}

pub async fn app_run(config: AppConfig) {
    let (obs_hub, _layer) = ObservabilityHub::with_defaults();
    let _ = obs_hub.install_prometheus_recorder();
    app_run_with_observability(config, obs_hub).await;
}

pub async fn app_run_with_observability(config: AppConfig, obs_hub: ObservabilityHub) {
    let shutdown = CancellationToken::new();
    let signal_token = shutdown.clone();
    tokio::spawn(async move {
        shutdown_signal().await;
        signal_token.cancel();
    });
    if let Err(err) = app_run_with_shutdown(config, obs_hub, shutdown).await {
        tracing::error!("yam_server stopped with error: {}", err);
    }
}

pub async fn app_run_with_shutdown(
    config: AppConfig,
    obs_hub: ObservabilityHub,
    shutdown: CancellationToken,
) -> Result<(), String> {
    {
        let msg = format!("yam_server is starting with config: {:?}", config);
        tracing::info!(msg);
        println!("{}", msg);
    }

    let stream_center_token = CancellationToken::new();
    let servers_token = shutdown.child_token();

    let mut stream_center = stream_center::StreamCenter::with_observability(obs_hub.clone())
        .with_shutdown(stream_center_token.clone());
    let stream_center_tx = stream_center.get_event_sender();
    let service_bus = ServiceBus::new();
    let auth_middleware = build_auth_middleware(&config);

    // 1. Pre-bind all enabled listeners before spawning server tasks (fail fast on bind error,
    // and only log "started" once each socket is actually listening).
    let mut prepared_moq = if config.moq_server.enable {
        let moq_cfg = moq_server::config::MoqServerConfig {
            enable: config.moq_server.enable,
            address: config.moq_server.address,
            port: config.moq_server.port,
            webtransport_path: config.moq_server.webtransport_path.clone(),
            cert_path: config.moq_server.cert_path.clone(),
            key_path: config.moq_server.key_path.clone(),
            max_concurrent_sessions: config.moq_server.max_concurrent_sessions,
            max_pending_video_groups: config.moq_server.max_pending_video_groups,
            setup_timeout_ms: config.moq_server.setup_timeout_ms,
            idle_timeout_ms: config.moq_server.idle_timeout_ms,
        };
        let mut srv = moq_server::server::MoqServer::new(moq_cfg, stream_center_tx.clone())
            .map_err(|err| format!("failed to initialize moq server: {err}"))?
            .with_observability(obs_hub.clone())
            .with_auth(auth_middleware.clone())
            .with_shutdown(servers_token.clone());
        let bound_port = srv
            .bind()
            .map_err(|err| format!("failed to bind moq server UDP socket: {err}"))?;
        Some((srv, bound_port))
    } else {
        None
    };

    let prepared_rtmp = if config.rtmp_server.enable {
        let mut rtmp_server = rtmp_server::server::RtmpServer::new(
            rtmp_server::config::RtmpServerConfig {
                address: config.rtmp_server.address,
                port: config.rtmp_server.port,
                chunk_size: config.rtmp_server.chunk_size,
                write_timeout_ms: config.rtmp_server.write_timeout_ms,
                read_timeout_ms: config.rtmp_server.read_timeout_ms,
            },
            stream_center_tx.clone(),
        )
        .with_observability(obs_hub.clone())
        .with_auth(auth_middleware.clone())
        .with_shutdown(servers_token.clone());
        let bound_addr = rtmp_server
            .bind()
            .await
            .map_err(|err| format!("failed to bind rtmp server: {err}"))?;
        Some((rtmp_server, bound_addr))
    } else {
        None
    };

    let prepared_http = if config.http_server.enable {
        let moq_hashes_handle = prepared_moq
            .as_ref()
            .map(|(srv, _)| srv.cert_hashes_handle());
        let moq_bound_port = prepared_moq
            .as_ref()
            .map_or(config.moq_server.port, |(_, p)| *p);
        let moq_info = MoqEndpointInfo {
            enabled: prepared_moq.is_some(),
            port: moq_bound_port,
            webtransport_path: config.moq_server.webtransport_path.clone(),
            cert_sha256_hashes: moq_hashes_handle
                .as_ref()
                .map_or_else(Vec::new, |h| h.current_sha256_hashes()),
        };

        let mut http_server = HttpServer::new(
            HttpServerConfig {
                address: config.http_server.address,
                port: config.http_server.port,
                workers: config.http_server.workers,
            },
            stream_center_tx.clone(),
            service_bus.clone(),
        )
        .with_observability(obs_hub.clone())
        .with_auth(auth_middleware.clone())
        .with_ice_servers(config.webrtc_server.parsed_ice_servers())
        .with_shutdown(servers_token.clone());

        if let Some(handle) = moq_hashes_handle {
            http_server = http_server
                .with_moq_cert_hashes_getter(Arc::new(move || handle.current_sha256_hashes()));
        }

        let bound_addr = http_server
            .bind()
            .await
            .map_err(|err| format!("failed to bind http server: {err}"))?;
        let protocols_info = ServerProtocolsInfo {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            http: ProtocolEndpointInfo {
                enabled: config.http_server.enable,
                port: bound_addr.port(),
            },
            rtmp: ProtocolEndpointInfo {
                enabled: config.rtmp_server.enable,
                port: prepared_rtmp
                    .as_ref()
                    .map_or(config.rtmp_server.port, |(_, a)| a.port()),
            },
            rtsp: ProtocolEndpointInfo {
                enabled: config.rtsp_server.enable,
                port: config.rtsp_server.port,
            },
            webrtc_udp: ProtocolEndpointInfo {
                enabled: config.webrtc_server.enable,
                port: config.webrtc_server.port,
            },
            moq: moq_info,
            monitoring: Some(MonitoringEndpointsInfo {
                service_name: config.observability.service_name.clone(),
                otlp_enable: config.observability.otlp_enable,
                otlp_endpoint: config.observability.otlp_endpoint.clone(),
                prometheus_url: config.observability.prometheus_url.clone(),
                grafana_url: config.observability.grafana_url.clone(),
                grafana_embed_url: config.observability.grafana_embed_url.clone(),
                jaeger_url: config.observability.jaeger_url.clone(),
            }),
        };
        http_server = http_server.with_protocols_info(protocols_info);
        Some((http_server, bound_addr))
    } else {
        None
    };

    let prepared_rtsp = if config.rtsp_server.enable {
        let mut rtsp_server = RtspServer::new(
            stream_center_tx.clone(),
            rtsp_server::config::RtspServerConfig {
                address: config.rtsp_server.address,
                port: config.rtsp_server.port,
            },
        )
        .with_observability(obs_hub.clone())
        .with_auth(auth_middleware.clone())
        .with_shutdown(servers_token.clone());
        let bound_addr = rtsp_server
            .bind()
            .await
            .map_err(|err| format!("failed to bind rtsp server: {err}"))?;
        Some((rtsp_server, bound_addr))
    } else {
        None
    };

    let prepared_webrtc = if config.webrtc_server.enable {
        let http_bound_port = prepared_http
            .as_ref()
            .map_or(config.http_server.port, |(_, a)| a.port());
        let enable_ice_tcp = if config.webrtc_server.enable_tcp
            && config.http_server.enable
            && config.webrtc_server.port != 0
            && config.webrtc_server.port == http_bound_port
            && (config.webrtc_server.address == config.http_server.address
                || config.webrtc_server.address.is_unspecified()
                || config.http_server.address.is_unspecified())
        {
            tracing::warn!(
                "disabling WebRTC ICE-TCP on port {} because http_server is bound to the same TCP port; set a distinct [webrtc_server] port (e.g. 8080) to enable ICE-TCP alongside HTTP",
                config.webrtc_server.port
            );
            false
        } else {
            config.webrtc_server.enable_tcp
        };
        let webrtc_cfg = webrtc_server::config::WebRtcServerConfig {
            enable: config.webrtc_server.enable,
            address: config.webrtc_server.address.to_string(),
            port: config.webrtc_server.port,
            candidate_ips: config.webrtc_server.parsed_candidate_ips(),
            announced_ips: config.webrtc_server.parsed_announced_ips(),
            ice_mode: config.webrtc_server.parsed_ice_mode(),
            enable_tcp: enable_ice_tcp,
            ice_servers: config.webrtc_server.parsed_ice_servers(),
            ice_timeout_ms: config.webrtc_server.ice_timeout_ms,
        };
        let mut webrtc_server = webrtc_server::server::WebRtcServer::new(
            webrtc_cfg,
            stream_center_tx.clone(),
            service_bus.clone(),
        )
        .map_err(|err| format!("failed to initialize webrtc server: {err}"))?
        .with_observability(obs_hub.clone())
        .with_shutdown(servers_token.clone());
        let bound_ports = webrtc_server
            .bind()
            .map_err(|err| format!("failed to bind webrtc server: {err}"))?;
        Some((webrtc_server, bound_ports))
    } else {
        None
    };

    // 2. Spawn StreamCenter first, then spawn all pre-bound protocol servers into a JoinSet.
    let mut stream_center_handle = tokio::spawn(async move { stream_center.run().await });
    let mut server_tasks: JoinSet<(&'static str, Result<(), String>)> = JoinSet::new();

    if let Some((rtmp_server, bound_addr)) = prepared_rtmp {
        server_tasks
            .spawn(async move { ("rtmp", rtmp_server.run().await.map_err(|e| e.to_string())) });
        let msg = format!(
            "rtmp server is started on {}, config: {:?}",
            bound_addr, config.rtmp_server
        );
        tracing::info!(msg);
        println!("{}", msg);
    }

    if let Some((http_server, bound_addr)) = prepared_http {
        server_tasks
            .spawn(async move { ("http", http_server.run().await.map_err(|e| e.to_string())) });
        let msg = format!(
            "http server is started on {}, config: {:?}",
            bound_addr, config.http_server
        );
        tracing::info!(msg);
        println!("{}", msg);
    }

    if let Some((moq_server, bound_port)) = prepared_moq.take() {
        server_tasks
            .spawn(async move { ("moq", moq_server.run().await.map_err(|e| e.to_string())) });
        let msg = format!(
            "moq server is started on port {}, config: {:?}",
            bound_port, config.moq_server
        );
        tracing::info!(msg);
        println!("{}", msg);
    }

    if let Some((rtsp_server, bound_addr)) = prepared_rtsp {
        server_tasks
            .spawn(async move { ("rtsp", rtsp_server.run().await.map_err(|e| e.to_string())) });
        let msg = format!(
            "rtsp server is started on {}, config: {:?}",
            bound_addr, config.rtsp_server
        );
        tracing::info!(msg);
        println!("{}", msg);
    }

    if let Some((webrtc_server, (udp_port, tcp_port))) = prepared_webrtc {
        server_tasks.spawn(async move {
            (
                "webrtc",
                webrtc_server.run().await.map_err(|e| e.to_string()),
            )
        });
        let msg = format!(
            "webrtc server is started on udp_port={}, tcp_port={:?}, config: {:?}",
            udp_port, tcp_port, config.webrtc_server
        );
        tracing::info!(msg);
        println!("{}", msg);
    }

    {
        let msg = "stream center is started\nall servers are started".to_string();
        tracing::info!(msg);
        println!("{}", msg);
    }

    // 3. Supervise shutdown signal, protocol servers, and StreamCenter in lockstep.
    let supervisor_result: Result<(), String> = tokio::select! {
        _ = shutdown.cancelled() => {
            tracing::info!("shutdown requested; draining protocol servers before stopping StreamCenter");
            servers_token.cancel();
            drain_server_tasks(&mut server_tasks).await;
            stream_center_token.cancel();
            drain_stream_center(&mut stream_center_handle).await;
            Ok(())
        }
        Some(join_res) = server_tasks.join_next() => {
            let reason = match join_res {
                Ok((name, Ok(()))) => format!("{name} server exited unexpectedly"),
                Ok((name, Err(err))) => format!("{name} server exited with error: {err}"),
                Err(join_err) => format!("protocol server task panicked/cancelled: {join_err}"),
            };
            tracing::error!("{}; shutting down remaining servers", reason);
            servers_token.cancel();
            drain_server_tasks(&mut server_tasks).await;
            stream_center_token.cancel();
            drain_stream_center(&mut stream_center_handle).await;
            Err(reason)
        }
        sc_res = &mut stream_center_handle => {
            let reason = match sc_res {
                Ok(Ok(())) => "stream center exited unexpectedly".to_owned(),
                Ok(Err(err)) => format!("stream center exited with error: {err}"),
                Err(join_err) => format!("stream center task panicked/cancelled: {join_err}"),
            };
            tracing::error!("{}; shutting down protocol servers", reason);
            servers_token.cancel();
            drain_server_tasks(&mut server_tasks).await;
            Err(reason)
        }
    };

    supervisor_result
}

async fn drain_server_tasks(server_tasks: &mut JoinSet<(&'static str, Result<(), String>)>) {
    let deadline = time::Instant::now() + SERVER_DRAIN_TIMEOUT;
    while !server_tasks.is_empty() {
        let remaining = deadline.saturating_duration_since(time::Instant::now());
        if remaining.is_zero() {
            tracing::warn!(
                remaining_tasks = server_tasks.len(),
                "timed out waiting for protocol servers to drain; aborting remaining tasks"
            );
            server_tasks.shutdown().await;
            return;
        }
        match time::timeout(remaining, server_tasks.join_next()).await {
            Ok(Some(Ok((name, Ok(()))))) => {
                tracing::debug!("{name} server drained cleanly");
            }
            Ok(Some(Ok((name, Err(err))))) => {
                tracing::warn!("{name} server exited with error during shutdown: {err}");
            }
            Ok(Some(Err(join_err))) => {
                tracing::warn!("protocol server task error during shutdown: {join_err}");
            }
            Ok(None) => return,
            Err(_) => {
                tracing::warn!(
                    remaining_tasks = server_tasks.len(),
                    "timed out waiting for protocol servers to drain; aborting remaining tasks"
                );
                server_tasks.shutdown().await;
                return;
            }
        }
    }
}

async fn drain_stream_center(
    handle: &mut tokio::task::JoinHandle<::stream_center::errors::StreamCenterResult<()>>,
) {
    if handle.is_finished() {
        return;
    }
    if time::timeout(STREAM_CENTER_DRAIN_TIMEOUT, &mut *handle)
        .await
        .is_err()
    {
        tracing::warn!("timed out waiting for StreamCenter to drain; aborting task");
        handle.abort();
    }
}

fn build_auth_middleware(config: &AppConfig) -> SharedAuthMiddleware {
    match config.auth.mode.trim().to_ascii_lowercase().as_str() {
        "bearer" => BearerTokenAuthMiddleware::shared(config.auth.tokens.clone()),
        _ => {
            let non_loopback_exposed = (config.rtmp_server.enable
                && !config.rtmp_server.address.is_loopback())
                || (config.http_server.enable && !config.http_server.address.is_loopback())
                || (config.rtsp_server.enable && !config.rtsp_server.address.is_loopback())
                || (config.webrtc_server.enable && !config.webrtc_server.address.is_loopback())
                || (config.moq_server.enable && !config.moq_server.address.is_loopback());
            if non_loopback_exposed {
                tracing::warn!(
                    "yam_server authentication is disabled (auth.mode = \"none\") while binding non-loopback listener(s); configure [auth] mode = \"bearer\" for production deployments"
                );
            }
            noop_auth_middleware()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{
        AuthSection, HttpServer as HttpCfg, LoggerSection, MoqServer as MoqCfg,
        ObservabilitySection, RtmpServer as RtmpCfg, RtspServer as RtspCfg,
        WebRtcServer as WebRtcCfg,
    };

    fn ephemeral_loopback_config(enable_all: bool) -> AppConfig {
        let loopback: std::net::IpAddr = "127.0.0.1".parse().unwrap();
        AppConfig {
            logger: LoggerSection::default(),
            rtmp_server: RtmpCfg {
                enable: enable_all,
                address: loopback,
                port: 0,
                chunk_size: 4096,
                write_timeout_ms: 5000,
                read_timeout_ms: 5000,
            },
            http_server: HttpCfg {
                enable: enable_all,
                address: loopback,
                port: 0,
                workers: 1,
            },
            rtsp_server: RtspCfg {
                enable: enable_all,
                address: loopback,
                port: 0,
            },
            webrtc_server: WebRtcCfg {
                enable: enable_all,
                address: loopback,
                port: 0,
                ..WebRtcCfg::default()
            },
            moq_server: MoqCfg {
                enable: enable_all,
                address: loopback,
                port: 0,
                ..MoqCfg::default()
            },
            observability: ObservabilitySection::default(),
            auth: AuthSection::default(),
        }
    }

    #[tokio::test]
    async fn app_run_with_shutdown_starts_all_protocols_and_drains_cleanly() {
        let cfg = ephemeral_loopback_config(true);
        let (obs_hub, _layer) = ObservabilityHub::with_defaults();
        let shutdown = CancellationToken::new();
        let shutdown_trigger = shutdown.clone();

        let task = tokio::spawn(async move { app_run_with_shutdown(cfg, obs_hub, shutdown).await });

        tokio::time::sleep(Duration::from_millis(80)).await;
        shutdown_trigger.cancel();

        let res = tokio::time::timeout(Duration::from_secs(3), task)
            .await
            .expect("app_run_with_shutdown must drain and exit promptly after cancellation")
            .unwrap();
        assert!(res.is_ok(), "expected clean shutdown Ok(()), got: {res:?}");
    }

    #[tokio::test]
    async fn app_run_with_shutdown_fails_fast_when_listener_bind_conflicts() {
        let occupied = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let conflict_port = occupied.local_addr().unwrap().port();

        let mut cfg = ephemeral_loopback_config(false);
        cfg.http_server.enable = true;
        cfg.rtmp_server.enable = true;
        cfg.rtmp_server.port = conflict_port;

        let (obs_hub, _layer) = ObservabilityHub::with_defaults();
        let shutdown = CancellationToken::new();
        let res = tokio::time::timeout(
            Duration::from_secs(2),
            app_run_with_shutdown(cfg, obs_hub, shutdown),
        )
        .await
        .expect("port bind conflict must fail fast");
        assert!(res.is_err(), "expected Err on occupied port, got Ok(())");
    }
}
