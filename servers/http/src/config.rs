use std::sync::Arc;

use serde::{Deserialize, Serialize};

pub type DynamicCertHashesGetter = Arc<dyn Fn() -> Vec<String> + Send + Sync>;

/// HTTP never sees remote addresses or client credentials. The host maps
/// registry decisions into this bounded management projection.
pub trait RelayManagement: Send + Sync {
    fn jobs(&self) -> Vec<RelayJobInfo>;
    fn execute(&self, action: RelayCommand, deadline: tokio::time::Instant) -> RelayReply<'_>;
}

pub type RelayReply<'a> = futures::future::BoxFuture<'a, Result<RelayJobInfo, RelayRejection>>;

pub enum RelayCommand {
    Create { id: String, template: String },
    Start { id: String, revision: uuid::Uuid },
    Stop { id: String, revision: uuid::Uuid },
    Delete { id: String, revision: uuid::Uuid },
}

#[derive(Debug, thiserror::Error)]
#[error("relay management request rejected")]
pub struct RelayRejection {
    #[source]
    pub source: Box<dyn std::error::Error + Send + Sync>,
    pub kind: RelayRejectionKind,
    pub code: &'static str,
}

#[derive(Debug)]
pub enum RelayRejectionKind {
    Invalid,
    Missing,
    Stale,
    Conflict,
    Busy,
    Expired,
    Unconfirmed,
    Unknown,
}

#[derive(Serialize)]
pub struct RelayJobInfo {
    pub id: String,
    pub revision: uuid::Uuid,
    pub managed: bool,
    pub demand: Option<usize>,
    /// Operator-assigned public ID. Never project the template's endpoint.
    pub template: Option<String>,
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
    /// Bound object relay port, available only in management discovery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub object_relay_port: Option<u16>,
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
    #[serde(default)]
    pub https: ProtocolEndpointInfo,
    #[serde(default)]
    pub http3: ProtocolEndpointInfo,
    pub rtmp: ProtocolEndpointInfo,
    #[serde(default)]
    pub rtmps: ProtocolEndpointInfo,
    pub rtsp: ProtocolEndpointInfo,
    #[serde(default)]
    pub rtsps: ProtocolEndpointInfo,
    pub webrtc_udp: ProtocolEndpointInfo,
    #[serde(default)]
    pub moq: MoqEndpointInfo,
    #[serde(default)]
    pub srt: ProtocolEndpointInfo,
    #[serde(default)]
    pub rist: ProtocolEndpointInfo,
    #[serde(default)]
    pub gb28181: ProtocolEndpointInfo,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub monitoring: Option<MonitoringEndpointsInfo>,
}

impl ServerProtocolsInfo {
    pub(crate) fn has_http_media(&self) -> bool {
        self.http.enabled || self.https.enabled || self.http3.enabled
    }

    pub fn from_http_port(http_port: u16) -> Self {
        Self {
            version: env!("CARGO_PKG_VERSION").to_owned(),
            http: ProtocolEndpointInfo {
                enabled: true,
                port: http_port,
            },
            https: ProtocolEndpointInfo::default(),
            http3: ProtocolEndpointInfo::default(),
            rtmp: ProtocolEndpointInfo::default(),
            rtmps: ProtocolEndpointInfo::default(),
            rtsp: ProtocolEndpointInfo::default(),
            rtsps: ProtocolEndpointInfo::default(),
            webrtc_udp: ProtocolEndpointInfo::default(),
            moq: MoqEndpointInfo::default(),
            srt: ProtocolEndpointInfo::default(),
            rist: ProtocolEndpointInfo::default(),
            gb28181: ProtocolEndpointInfo::default(),
            monitoring: None,
        }
    }
}
