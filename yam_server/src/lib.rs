use http_server::{
    config::{
        HttpServerConfig, MonitoringEndpointsInfo, ProtocolEndpointInfo, ServerProtocolsInfo,
    },
    server::HttpServer,
};
use observability::ObservabilityHub;
use rtsp_server::server::RtspServer;
use server_utils::{auth::noop_auth_middleware, service_bus::ServiceBus};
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
    let auth_middleware = noop_auth_middleware();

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
        let webrtc_cfg = webrtc_server::config::WebRtcServerConfig {
            enable: config.webrtc_server.enable,
            address: config.webrtc_server.address.to_string(),
            port: config.webrtc_server.port,
            candidate_ips: config.webrtc_server.parsed_candidate_ips(),
            announced_ips: config.webrtc_server.parsed_announced_ips(),
            ice_mode: config.webrtc_server.parsed_ice_mode(),
            enable_tcp: config.webrtc_server.enable_tcp,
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
