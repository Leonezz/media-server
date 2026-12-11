use std::sync::Arc;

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
use tokio::signal;
use tracing::{self};

pub mod cli;
pub mod config;
mod errors;

use config::AppConfig;

pub async fn app_run(config: AppConfig) {
    let (obs_hub, _layer) = ObservabilityHub::with_defaults();
    let _ = obs_hub.install_prometheus_recorder();
    app_run_with_observability(config, obs_hub).await;
}

pub async fn app_run_with_observability(config: AppConfig, obs_hub: ObservabilityHub) {
    {
        let msg = format!("yam_server is starting with config: {:?}", config);
        tracing::info!(msg);
        println!("{}", msg);
    }
    let mut stream_center = stream_center::StreamCenter::with_observability(obs_hub.clone());
    let service_bus = ServiceBus::new();
    let auth_middleware = build_auth_middleware(&config);

    // Pre-initialize MoQ server so its bound port and ephemeral ECDSA P-256 SHA-256 cert hashes
    // can be exposed immediately via HttpServer's `/rest/v1/server-info` endpoint.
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
        match moq_server::server::MoqServer::new(moq_cfg, stream_center.get_event_sender()) {
            Ok(mut srv) => match srv.bind() {
                Ok(_) => Some(
                    srv.with_observability(obs_hub.clone())
                        .with_auth(auth_middleware.clone()),
                ),
                Err(err) => {
                    tracing::error!("failed to bind moq server UDP socket: {:?}", err);
                    None
                }
            },
            Err(err) => {
                tracing::error!("failed to initialize moq server: {:?}", err);
                None
            }
        }
    } else {
        None
    };

    if config.rtmp_server.enable {
        let mut rtmp_server = rtmp_server::server::RtmpServer::new(
            rtmp_server::config::RtmpServerConfig {
                address: config.rtmp_server.address,
                port: config.rtmp_server.port,
                chunk_size: config.rtmp_server.chunk_size,
                write_timeout_ms: config.rtmp_server.write_timeout_ms,
                read_timeout_ms: config.rtmp_server.read_timeout_ms,
            },
            stream_center.get_event_sender(),
        )
        .with_observability(obs_hub.clone())
        .with_auth(auth_middleware.clone());
        tokio::spawn(async move {
            if let Err(err) = rtmp_server.run().await {
                tracing::error!("rtmp server thread exit with err: {:?}", err);
            }
        });

        {
            let msg = format!(
                "rtmp server is started with config: {:?}",
                config.rtmp_server
            );
            tracing::info!(msg);
            println!("{}", msg);
        }
    }

    if config.http_server.enable {
        let moq_hashes_handle = prepared_moq
            .as_ref()
            .map(moq_server::server::MoqServer::cert_hashes_handle);
        let moq_info = MoqEndpointInfo {
            enabled: prepared_moq.is_some(),
            port: prepared_moq.as_ref().map_or(
                config.moq_server.port,
                moq_server::server::MoqServer::bound_port,
            ),
            webtransport_path: config.moq_server.webtransport_path.clone(),
            cert_sha256_hashes: moq_hashes_handle
                .as_ref()
                .map_or_else(Vec::new, |h| h.current_sha256_hashes()),
        };

        let protocols_info = ServerProtocolsInfo {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            http: ProtocolEndpointInfo {
                enabled: config.http_server.enable,
                port: config.http_server.port,
            },
            rtmp: ProtocolEndpointInfo {
                enabled: config.rtmp_server.enable,
                port: config.rtmp_server.port,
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
        let mut http_server = HttpServer::new(
            HttpServerConfig {
                address: config.http_server.address,
                port: config.http_server.port,
                workers: config.http_server.workers,
            },
            stream_center.get_event_sender(),
            service_bus.clone(),
        )
        .with_protocols_info(protocols_info)
        .with_observability(obs_hub.clone())
        .with_auth(auth_middleware.clone())
        .with_ice_servers(config.webrtc_server.parsed_ice_servers());

        if let Some(handle) = moq_hashes_handle {
            http_server = http_server
                .with_moq_cert_hashes_getter(Arc::new(move || handle.current_sha256_hashes()));
        }

        tokio::spawn(async move {
            if let Err(err) = http_server.run().await {
                tracing::error!("http server thread exit with err: {:?}", err);
            }
        });

        {
            let msg = format!(
                "http server is started with config: {:?}",
                config.http_server
            );
            tracing::info!(msg);
            println!("{}", msg);
        }
    }

    if let Some(moq_server) = prepared_moq.take() {
        tokio::spawn(async move {
            if let Err(err) = moq_server.run().await {
                tracing::error!("moq server thread exit with err: {:?}", err);
            }
        });
        let msg = format!("moq server is started with config: {:?}", config.moq_server);
        tracing::info!(msg);
        println!("{}", msg);
    }

    if config.rtsp_server.enable {
        let rtsp_server = RtspServer::new(
            stream_center.get_event_sender(),
            rtsp_server::config::RtspServerConfig {
                address: config.rtsp_server.address,
                port: config.rtsp_server.port,
            },
        )
        .with_observability(obs_hub.clone())
        .with_auth(auth_middleware.clone());
        tokio::spawn(async move {
            if let Err(err) = rtsp_server.run().await {
                tracing::error!("rtsp server thread exit with err: {:?}", err);
            }
        });

        {
            let msg = format!(
                "rtsp server is started with config: {:?}",
                config.rtsp_server
            );
            tracing::info!(msg);
            println!("{}", msg);
        }
    }

    if config.webrtc_server.enable {
        let enable_ice_tcp = if config.webrtc_server.enable_tcp
            && config.http_server.enable
            && config.webrtc_server.port == config.http_server.port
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
        match webrtc_server::server::WebRtcServer::new(
            webrtc_cfg,
            stream_center.get_event_sender(),
            service_bus.clone(),
        ) {
            Ok(webrtc_server) => {
                let webrtc_server = webrtc_server.with_observability(obs_hub.clone());
                tokio::spawn(async move {
                    if let Err(err) = webrtc_server.run().await {
                        tracing::error!("webrtc server thread exit with err: {:?}", err);
                    }
                });
                let msg = format!(
                    "webrtc server is started with config: {:?}",
                    config.webrtc_server
                );
                tracing::info!(msg);
                println!("{}", msg);
            }
            Err(err) => {
                tracing::error!("failed to initialize webrtc server: {:?}", err);
            }
        }
    }

    tokio::spawn(async move {
        if let Err(err) = stream_center.run().await {
            tracing::error!("stream center thread exit with err: {:?}", err);
        }
    });
    {
        let msg = "stream center is started\nall servers are started".to_string();
        tracing::info!(msg);
        println!("{}", msg);
    }
    let _ = signal::ctrl_c().await;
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
