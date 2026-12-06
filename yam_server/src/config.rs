use std::{env, net::IpAddr};

use config::{Config, ConfigError, Environment, File};
use serde::Deserialize;
use server_utils::contracts::webrtc::IceServerConfig;

use crate::{
    cli::AppCli,
    errors::{AppError, AppResult},
};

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
            ice_timeout_ms: default_webrtc_ice_timeout_ms(),
            ice_servers: String::new(),
        }
    }
}

impl WebRtcServer {
    pub(crate) fn parsed_ice_servers(&self) -> Vec<IceServerConfig> {
        self.ice_servers
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(IceServerConfig::stun)
            .collect()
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

#[derive(Debug, Clone, Deserialize)]
pub struct ObservabilitySection {
    #[serde(default = "default_otlp_enable")]
    pub otlp_enable: bool,
    #[serde(default = "default_otlp_endpoint")]
    pub otlp_endpoint: String,
    #[serde(default = "default_service_name")]
    pub service_name: String,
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

impl Default for ObservabilitySection {
    fn default() -> Self {
        Self {
            otlp_enable: default_otlp_enable(),
            otlp_endpoint: default_otlp_endpoint(),
            service_name: default_service_name(),
        }
    }
}

#[derive(Debug, Deserialize)]
#[allow(unused)]
pub struct AppConfig {
    pub(crate) rtmp_server: RtmpServer,
    pub(crate) http_server: HttpServer,
    pub(crate) rtsp_server: RtspServer,
    #[serde(default)]
    pub(crate) webrtc_server: WebRtcServer,
    #[serde(default)]
    pub observability: ObservabilitySection,
}

impl AppConfig {
    pub fn new(config_path: Option<String>) -> AppResult<Self> {
        let config_path_composed = config_path
            .map(|v| v.to_owned())
            .or_else(|| env::var("YAM_CONFIG").ok());
        if config_path_composed.is_none() {
            return Err(AppError::ConfigError(ConfigError::NotFound(
                "no config file is provided".to_owned(),
            )));
        }
        let result = Config::builder()
            .add_source(File::with_name(config_path_composed.unwrap().as_str()))
            .add_source(Environment::with_prefix("yam"))
            .build()?;
        let config = result.try_deserialize()?;
        Ok(config)
    }

    pub fn apply(&mut self, cli_args: AppCli) -> AppResult<()> {
        if cli_args.rtmp_port.is_some() {
            self.rtmp_server.port = cli_args.rtmp_port.unwrap();
        }

        if cli_args.http_port.is_some() {
            self.http_server.port = cli_args.http_port.unwrap();
        }

        if cli_args.rtsp_port.is_some() {
            self.rtsp_server.port = cli_args.rtsp_port.unwrap();
        }

        if let Some(port) = cli_args.webrtc_port {
            self.webrtc_server.port = port;
        }
        Ok(())
    }

    pub fn validate(&self) -> AppResult<()> {
        Ok(())
    }
}
