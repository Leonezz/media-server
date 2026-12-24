use std::sync::Arc;

use serde::{Deserialize, Serialize};

pub type DynamicCertHashesGetter = Arc<dyn Fn() -> Vec<String> + Send + Sync>;

/// A bounded, local snapshot. Remote targets, credentials and transport
/// errors must never enter the HTTP server's read model.
pub type RelayStatusGetter = Arc<dyn Fn() -> Vec<RelayJobInfo> + Send + Sync>;

#[derive(Serialize)]
pub struct RelayJobInfo {
    pub id: String,
    pub direction: &'static str,
    pub protocol: &'static str,
    pub app: String,
    pub stream: String,
    pub phase: &'static str,
    pub attempts: u64,
    pub retries: u64,
    pub session_id: Option<String>,
    pub publication_id: Option<String>,
    pub samples: u64,
    pub last_error: Option<&'static str>,
    pub retry_in_ms: Option<u64>,
}

#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize)]
pub struct ProtocolEndpointInfo {
    pub enabled: bool,
    pub port: u16,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct MoqEndpointInfo {
    pub enabled: bool,
    pub port: u16,
    pub webtransport_path: String,
    #[serde(default)]
    pub cert_sha256_hashes: Vec<String>,
}

#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct MonitoringEndpointsInfo {
    pub service_name: String,
    pub otlp_enable: bool,
    pub otlp_endpoint: String,
    pub prometheus_url: String,
    pub grafana_url: String,
    pub grafana_embed_url: String,
    pub jaeger_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerProtocolsInfo {
    pub version: String,
    pub http: ProtocolEndpointInfo,
    pub rtmp: ProtocolEndpointInfo,
    pub rtsp: ProtocolEndpointInfo,
    pub webrtc_udp: ProtocolEndpointInfo,
    #[serde(default)]
    pub moq: MoqEndpointInfo,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monitoring: Option<MonitoringEndpointsInfo>,
}

impl ServerProtocolsInfo {
    pub fn from_http_port(http_port: u16) -> Self {
        Self {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            http: ProtocolEndpointInfo {
                enabled: true,
                port: http_port,
            },
            rtmp: ProtocolEndpointInfo::default(),
            rtsp: ProtocolEndpointInfo::default(),
            webrtc_udp: ProtocolEndpointInfo::default(),
            moq: MoqEndpointInfo::default(),
            monitoring: None,
        }
    }
}
