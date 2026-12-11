use std::{env, net::IpAddr, path::PathBuf};

use config::{Config, ConfigError, Environment, File};
use observability::normalize_otlp_traces_endpoint;
use serde::Deserialize;
use server_utils::contracts::webrtc::{IceMode, IceServerConfig};

use crate::{
    cli::AppCli,
    errors::{AppError, AppResult},
};

#[derive(Debug, Clone, Deserialize)]
pub struct LoggerSection {
    #[serde(default = "default_log_level")]
    pub level: String,
    #[serde(default = "default_log_dir")]
    pub dir: PathBuf,
}

fn default_log_level() -> String {
    "info".to_owned()
}

fn default_log_dir() -> PathBuf {
    PathBuf::from("./logs/")
}

impl Default for LoggerSection {
    fn default() -> Self {
        Self {
            level: default_log_level(),
            dir: default_log_dir(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[allow(unused)]
pub(crate) struct RtmpServer {
    pub(crate) enable: bool,
    pub(crate) address: IpAddr,
    pub(crate) port: u16,
    pub(crate) chunk_size: u32,
    pub(crate) write_timeout_ms: u64,
    pub(crate) read_timeout_ms: u64,
}

#[derive(Debug, Deserialize)]
#[allow(unused)]
pub(crate) struct HttpServer {
    pub(crate) enable: bool,
    pub(crate) address: IpAddr,
    pub(crate) port: u16,
    pub(crate) workers: u64,
}

#[derive(Debug, Deserialize)]
#[allow(unused)]
pub(crate) struct RtspServer {
    pub(crate) enable: bool,
    pub(crate) address: IpAddr,
    pub(crate) port: u16,
}

#[derive(Debug, Deserialize)]
#[allow(unused)]
pub(crate) struct WebRtcServer {
    #[serde(default)]
    pub(crate) enable: bool,
    #[serde(default = "default_webrtc_address")]
    pub(crate) address: IpAddr,
    #[serde(default = "default_webrtc_port")]
    pub(crate) port: u16,
    #[serde(default = "default_webrtc_candidate_ips")]
    pub(crate) candidate_ips: String,
    #[serde(default)]
    pub(crate) announced_ips: String,
    #[serde(default = "default_webrtc_ice_mode")]
    pub(crate) ice_mode: String,
    #[serde(default = "default_webrtc_enable_tcp")]
    pub(crate) enable_tcp: bool,
    #[serde(default = "default_webrtc_ice_timeout_ms")]
    pub(crate) ice_timeout_ms: u64,
    #[serde(default)]
    pub(crate) ice_servers: String,
}

fn default_webrtc_address() -> IpAddr {
    IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED)
}

fn default_webrtc_port() -> u16 {
    8000
}

fn default_webrtc_candidate_ips() -> String {
    "auto".to_string()
}

fn default_webrtc_ice_mode() -> String {
    "lite".to_string()
}

fn default_webrtc_enable_tcp() -> bool {
    true
}

fn default_webrtc_ice_timeout_ms() -> u64 {
    30_000
}

impl Default for WebRtcServer {
    fn default() -> Self {
        Self {
            enable: false,
            address: default_webrtc_address(),
            port: default_webrtc_port(),
            candidate_ips: default_webrtc_candidate_ips(),
            announced_ips: String::new(),
            ice_mode: default_webrtc_ice_mode(),
            enable_tcp: default_webrtc_enable_tcp(),
            ice_timeout_ms: default_webrtc_ice_timeout_ms(),
            ice_servers: String::new(),
        }
    }
}

impl WebRtcServer {
    pub(crate) fn parsed_ice_servers(&self) -> Vec<IceServerConfig> {
        self.ice_servers
            .split(',')
            .filter_map(IceServerConfig::parse_entry)
            .collect()
    }
    pub(crate) fn parsed_announced_ips(&self) -> Vec<IpAddr> {
        self.announced_ips
            .split(',')
            .filter_map(|s| s.trim().parse::<IpAddr>().ok())
            .collect()
    }
    pub(crate) fn parsed_ice_mode(&self) -> IceMode {
        self.ice_mode.parse::<IceMode>().unwrap_or_default()
    }
    pub(crate) fn parsed_candidate_ips(&self) -> Vec<IpAddr> {
        let trimmed = self.candidate_ips.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("auto") {
            return webrtc_server::config::detect_default_candidate_ips();
        }
        let ips: Vec<IpAddr> = trimmed
            .split(',')
            .filter_map(|s| s.trim().parse::<IpAddr>().ok())
            .collect();
        if ips.is_empty() {
            webrtc_server::config::detect_default_candidate_ips()
        } else {
            ips
        }
    }
}

#[derive(Debug, Deserialize)]
#[allow(unused)]
pub(crate) struct MoqServer {
    #[serde(default)]
    pub(crate) enable: bool,
    #[serde(default = "default_moq_address")]
    pub(crate) address: IpAddr,
    #[serde(default = "default_moq_port")]
    pub(crate) port: u16,
    #[serde(default = "default_moq_webtransport_path")]
    pub(crate) webtransport_path: String,
    #[serde(default)]
    pub(crate) cert_path: Option<PathBuf>,
    #[serde(default)]
    pub(crate) key_path: Option<PathBuf>,
    #[serde(default = "default_moq_max_sessions")]
    pub(crate) max_concurrent_sessions: usize,
    #[serde(default = "default_moq_max_pending_video_groups")]
    pub(crate) max_pending_video_groups: usize,
    #[serde(default = "default_moq_setup_timeout_ms")]
    pub(crate) setup_timeout_ms: u64,
    #[serde(default = "default_moq_idle_timeout_ms")]
    pub(crate) idle_timeout_ms: u64,
}

fn default_moq_address() -> IpAddr {
    IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED)
}

fn default_moq_port() -> u16 {
    4443
}

fn default_moq_webtransport_path() -> String {
    "/moq".to_owned()
}

fn default_moq_max_sessions() -> usize {
    2048
}

fn default_moq_max_pending_video_groups() -> usize {
    2
}

fn default_moq_setup_timeout_ms() -> u64 {
    5_000
}

fn default_moq_idle_timeout_ms() -> u64 {
    30_000
}

impl Default for MoqServer {
    fn default() -> Self {
        Self {
            enable: false,
            address: default_moq_address(),
            port: default_moq_port(),
            webtransport_path: default_moq_webtransport_path(),
            cert_path: None,
            key_path: None,
            max_concurrent_sessions: default_moq_max_sessions(),
            max_pending_video_groups: default_moq_max_pending_video_groups(),
            setup_timeout_ms: default_moq_setup_timeout_ms(),
            idle_timeout_ms: default_moq_idle_timeout_ms(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct ObservabilitySection {
    #[serde(default = "default_otlp_enable")]
    pub otlp_enable: bool,
    #[serde(default = "default_otlp_endpoint")]
    pub otlp_endpoint: String,
    #[serde(default = "default_service_name")]
    pub service_name: String,
    #[serde(default = "default_prometheus_url")]
    pub prometheus_url: String,
    #[serde(default = "default_grafana_url")]
    pub grafana_url: String,
    #[serde(default = "default_grafana_embed_url")]
    pub grafana_embed_url: String,
    #[serde(default = "default_jaeger_url")]
    pub jaeger_url: String,
}

fn default_otlp_enable() -> bool {
    true
}

fn default_otlp_endpoint() -> String {
    "http://127.0.0.1:4318/v1/traces".to_owned()
}

fn default_service_name() -> String {
    "yam_server".to_owned()
}

fn default_prometheus_url() -> String {
    "http://127.0.0.1:9090".to_owned()
}

fn default_grafana_url() -> String {
    "http://127.0.0.1:3000".to_owned()
}

fn default_grafana_embed_url() -> String {
    "http://127.0.0.1:3000/d/yams-overview/yams-media-server?orgId=1&kiosk".to_owned()
}

fn default_jaeger_url() -> String {
    "http://127.0.0.1:16686".to_owned()
}

impl Default for ObservabilitySection {
    fn default() -> Self {
        Self {
            otlp_enable: default_otlp_enable(),
            otlp_endpoint: default_otlp_endpoint(),
            service_name: default_service_name(),
            prometheus_url: default_prometheus_url(),
            grafana_url: default_grafana_url(),
            grafana_embed_url: default_grafana_embed_url(),
            jaeger_url: default_jaeger_url(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct AuthSection {
    #[serde(default = "default_auth_mode")]
    pub mode: String,
    #[serde(default)]
    pub tokens: Vec<String>,
}

fn default_auth_mode() -> String {
    "none".to_owned()
}

impl Default for AuthSection {
    fn default() -> Self {
        Self {
            mode: default_auth_mode(),
            tokens: Vec::new(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[allow(unused)]
pub struct AppConfig {
    #[serde(default)]
    pub logger: LoggerSection,
    pub(crate) rtmp_server: RtmpServer,
    pub(crate) http_server: HttpServer,
    pub(crate) rtsp_server: RtspServer,
    #[serde(default)]
    pub(crate) webrtc_server: WebRtcServer,
    #[serde(default)]
    pub(crate) moq_server: MoqServer,
    #[serde(default)]
    pub observability: ObservabilitySection,
    #[serde(default)]
    pub auth: AuthSection,
}

impl AppConfig {
    pub fn new(config_path: Option<String>) -> AppResult<Self> {
        let config_path_composed = config_path.or_else(|| env::var("YAM_CONFIG").ok());
        let Some(cfg_file) = config_path_composed else {
            return Err(AppError::ConfigError(ConfigError::NotFound(
                "no config file is provided (pass `--config <FILE>` or set `YAM_CONFIG`)"
                    .to_owned(),
            )));
        };
        let result = Config::builder()
            .add_source(File::with_name(cfg_file.as_str()))
            .add_source(
                Environment::with_prefix("YAM")
                    .prefix_separator("_")
                    .separator("__"),
            )
            .build()?;
        let mut config: Self = result.try_deserialize()?;
        config.observability.otlp_endpoint =
            normalize_otlp_traces_endpoint(&config.observability.otlp_endpoint);
        Ok(config)
    }

    pub fn apply(&mut self, cli_args: AppCli) -> AppResult<()> {
        if let Some(level) = cli_args.log_level.filter(|s| !s.trim().is_empty()) {
            self.logger.level = level;
        }
        if let Some(dir) = cli_args.log_dir {
            self.logger.dir = dir;
        }

        if let Some(port) = cli_args.rtmp_port {
            self.rtmp_server.port = port;
        }
        if let Some(port) = cli_args.http_port {
            self.http_server.port = port;
        }
        if let Some(port) = cli_args.rtsp_port {
            self.rtsp_server.port = port;
        }
        if let Some(port) = cli_args.webrtc_port {
            self.webrtc_server.port = port;
        }
        if let Some(ips) = cli_args
            .webrtc_candidate_ips
            .filter(|s| !s.trim().is_empty())
        {
            self.webrtc_server.candidate_ips = ips;
        }
        if let Some(ips) = cli_args.webrtc_announced_ips {
            self.webrtc_server.announced_ips = ips;
        }
        if let Some(mode) = cli_args.webrtc_ice_mode.filter(|s| !s.trim().is_empty()) {
            self.webrtc_server.ice_mode = mode;
        }
        if let Some(enable_tcp) = cli_args.webrtc_enable_tcp {
            self.webrtc_server.enable_tcp = enable_tcp;
        }
        if let Some(servers) = cli_args.webrtc_ice_servers {
            self.webrtc_server.ice_servers = servers;
        }
        if let Some(enable) = cli_args.moq_enable {
            self.moq_server.enable = enable;
        }
        if let Some(port) = cli_args.moq_port {
            self.moq_server.port = port;
        }
        if let Some(cert_path) = cli_args.moq_cert_path {
            self.moq_server.cert_path = Some(cert_path);
        }
        if let Some(key_path) = cli_args.moq_key_path {
            self.moq_server.key_path = Some(key_path);
        }

        if let Some(enable) = cli_args.otlp_enable {
            self.observability.otlp_enable = enable;
        } else if let Some(disabled) = cli_args.otlp_sdk_disabled
            && disabled
        {
            self.observability.otlp_enable = false;
        }

        if let Some(ep) = cli_args.otlp_endpoint.filter(|s| !s.trim().is_empty()) {
            self.observability.otlp_endpoint = normalize_otlp_traces_endpoint(&ep);
        } else if let Some(base) = cli_args.otlp_base_endpoint.filter(|s| !s.trim().is_empty()) {
            self.observability.otlp_endpoint = normalize_otlp_traces_endpoint(&base);
        }

        if let Some(svc) = cli_args.otlp_service_name.filter(|s| !s.trim().is_empty()) {
            self.observability.service_name = svc;
        }
        if let Some(url) = cli_args.prometheus_url.filter(|s| !s.trim().is_empty()) {
            self.observability.prometheus_url = url;
        }
        if let Some(url) = cli_args.grafana_url.filter(|s| !s.trim().is_empty()) {
            self.observability.grafana_url = url;
        }
        if let Some(url) = cli_args.grafana_embed_url {
            self.observability.grafana_embed_url = url;
        }
        if let Some(url) = cli_args.jaeger_url.filter(|s| !s.trim().is_empty()) {
            self.observability.jaeger_url = url;
        }

        Ok(())
    }

    pub fn validate(&self) -> AppResult<()> {
        self.webrtc_server
            .ice_mode
            .parse::<IceMode>()
            .map_err(|msg| AppError::ConfigError(ConfigError::Message(msg)))?;
        match self.auth.mode.trim().to_ascii_lowercase().as_str() {
            "none" => {}
            "bearer" => {
                if self.auth.tokens.iter().all(|t| t.trim().is_empty()) {
                    return Err(AppError::ConfigError(ConfigError::Message(
                        "auth.mode = \"bearer\" requires at least one non-empty token in auth.tokens"
                            .to_owned(),
                    )));
                }
            }
            other => {
                return Err(AppError::ConfigError(ConfigError::Message(format!(
                    "unsupported auth.mode '{other}' (expected \"none\" or \"bearer\")"
                ))));
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn cli_and_observability_overrides_apply_cleanly() {
        let mut cfg = AppConfig {
            logger: LoggerSection::default(),
            rtmp_server: RtmpServer {
                enable: true,
                address: "0.0.0.0".parse().unwrap(),
                port: 1935,
                chunk_size: 60000,
                write_timeout_ms: 10000,
                read_timeout_ms: 10000,
            },
            http_server: HttpServer {
                enable: true,
                address: "0.0.0.0".parse().unwrap(),
                port: 8000,
                workers: 4,
            },
            rtsp_server: RtspServer {
                enable: true,
                address: "0.0.0.0".parse().unwrap(),
                port: 8554,
            },
            webrtc_server: WebRtcServer::default(),
            moq_server: MoqServer::default(),
            observability: ObservabilitySection::default(),
            auth: AuthSection::default(),
        };

        let cli = AppCli::try_parse_from([
            "yam_server",
            "--log-level",
            "debug",
            "--http-port",
            "8080",
            "--webrtc-candidate-ips",
            "10.0.0.5",
            "--otlp-base-endpoint",
            "http://otel-collector:4318",
            "--otlp-service-name",
            "yams-edge-01",
            "--otlp-sdk-disabled",
            "true",
            "--prometheus-url",
            "http://prom.internal:9090",
            "--grafana-url",
            "http://grafana.internal:3000",
            "--jaeger-url",
            "http://jaeger.internal:16686",
        ])
        .unwrap();

        cfg.apply(cli).unwrap();
        assert_eq!(cfg.logger.level, "debug");
        assert_eq!(cfg.http_server.port, 8080);
        assert_eq!(cfg.webrtc_server.candidate_ips, "10.0.0.5");
        assert!(!cfg.observability.otlp_enable);
        assert_eq!(
            cfg.observability.otlp_endpoint,
            "http://otel-collector:4318/v1/traces"
        );
        assert_eq!(cfg.observability.service_name, "yams-edge-01");
        assert_eq!(
            cfg.observability.prometheus_url,
            "http://prom.internal:9090"
        );
        assert_eq!(
            cfg.observability.grafana_url,
            "http://grafana.internal:3000"
        );
        assert_eq!(cfg.observability.jaeger_url, "http://jaeger.internal:16686");
    }

    #[test]
    fn auth_section_validation_enforces_valid_modes_and_bearer_tokens() {
        let base_cfg = || AppConfig {
            logger: LoggerSection::default(),
            rtmp_server: RtmpServer {
                enable: false,
                address: "127.0.0.1".parse().unwrap(),
                port: 1935,
                chunk_size: 4096,
                write_timeout_ms: 5000,
                read_timeout_ms: 5000,
            },
            http_server: HttpServer {
                enable: false,
                address: "127.0.0.1".parse().unwrap(),
                port: 8000,
                workers: 1,
            },
            rtsp_server: RtspServer {
                enable: false,
                address: "127.0.0.1".parse().unwrap(),
                port: 8554,
            },
            webrtc_server: WebRtcServer::default(),
            moq_server: MoqServer::default(),
            observability: ObservabilitySection::default(),
            auth: AuthSection::default(),
        };

        let ok_none = base_cfg();
        assert!(ok_none.validate().is_ok());

        let mut empty_bearer = base_cfg();
        empty_bearer.auth.mode = "bearer".to_owned();
        assert!(empty_bearer.validate().is_err());

        let mut valid_bearer = base_cfg();
        valid_bearer.auth.mode = "bearer".to_owned();
        valid_bearer.auth.tokens = vec!["secret-token".to_owned()];
        assert!(valid_bearer.validate().is_ok());
    }
}
