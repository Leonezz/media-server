use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::PathBuf,
    time::Duration,
};

use moq_server::config::{CertificateSource, MoqServerConfig};
use observability::{OtlpConfig, OtlpEndpoint};
use rtmp_server::config::RtmpSessionConfig;
use webrtc_server::config::WebRtcServerConfig;

use crate::{
    cli::AppCli,
    errors::{AppError, AppResult},
};

mod input;
#[cfg(test)]
mod tests;
use input::RawAppConfig;

pub struct LoggerSection {
    pub level: tracing::Level,
    pub dir: PathBuf,
}

pub struct ObservabilitySection {
    pub otlp: OtlpConfig,
    pub prometheus_url: String,
    pub grafana_url: String,
    pub grafana_embed_url: String,
    pub jaeger_url: String,
}

pub(crate) struct Service<T> {
    pub enable: bool,
    pub config: T,
}

pub struct AppConfig {
    logger: LoggerSection,
    pub(crate) rtmp_server: Service<SocketAddr>,
    pub(crate) rtmp_session: RtmpSessionConfig,
    pub(crate) http_server: Service<SocketAddr>,
    pub(crate) rtsp_server: Service<SocketAddr>,
    pub(crate) webrtc_server: Service<WebRtcServerConfig>,
    pub(crate) moq_server: Service<MoqServerConfig>,
    pub(crate) observability: ObservabilitySection,
}

impl AppConfig {
    pub fn load(cli: AppCli) -> AppResult<Self> {
        Self::load_with_env(cli, |key| std::env::var(key).ok())
    }

    pub(crate) fn load_with_env(
        cli: AppCli,
        env: impl Fn(&str) -> Option<String>,
    ) -> AppResult<Self> {
        RawAppConfig::load(cli, env)?.try_into()
    }

    pub fn logger(&self) -> &LoggerSection {
        &self.logger
    }

    pub fn otlp(&self) -> &OtlpConfig {
        &self.observability.otlp
    }

    pub fn moq(&self) -> Option<&MoqServerConfig> {
        self.moq_server.enable.then_some(&self.moq_server.config)
    }

    pub fn webrtc(&self) -> Option<&WebRtcServerConfig> {
        self.webrtc_server
            .enable
            .then_some(&self.webrtc_server.config)
    }
}

impl TryFrom<RawAppConfig> for AppConfig {
    type Error = AppError;

    fn try_from(raw: RawAppConfig) -> AppResult<Self> {
        let any = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
        let chunk_size = raw.get("rtmp_server.chunk_size", 60_000)?;
        if !(1..=0x7fff_ffff).contains(&chunk_size) {
            return Err(raw.error(
                "rtmp_server.chunk_size",
                "expected a positive 31-bit chunk size",
            ));
        }
        let dir = raw.get("logger.dir", PathBuf::from("./logs/"))?;
        if dir.as_os_str().is_empty() {
            return Err(raw.error("logger.dir", "empty log directory"));
        }
        Ok(Self {
            logger: LoggerSection {
                level: raw.get("logger.level", tracing::Level::INFO)?,
                dir,
            },
            rtmp_server: Service {
                enable: raw.get("rtmp_server.enable", true)?,
                config: SocketAddr::new(
                    raw.get("rtmp_server.address", any)?,
                    raw.get("rtmp_server.port", 1935)?,
                ),
            },
            rtmp_session: RtmpSessionConfig {
                chunk_size,
                write_timeout_ms: raw.get("rtmp_server.write_timeout_ms", 10_000)?,
                read_timeout_ms: raw.get("rtmp_server.read_timeout_ms", 10_000)?,
            },
            http_server: Service {
                enable: raw.get("http_server.enable", true)?,
                config: SocketAddr::new(
                    raw.get("http_server.address", any)?,
                    raw.get("http_server.port", 8000)?,
                ),
            },
            rtsp_server: Service {
                enable: raw.get("rtsp_server.enable", true)?,
                config: SocketAddr::new(
                    raw.get("rtsp_server.address", any)?,
                    raw.get("rtsp_server.port", 8554)?,
                ),
            },
            webrtc_server: Service {
                enable: raw.get("webrtc_server.enable", false)?,
                config: raw.webrtc()?,
            },
            moq_server: Service {
                enable: raw.get("moq_server.enable", false)?,
                config: raw.moq()?,
            },
            observability: raw.observability()?,
        })
    }
}

impl RawAppConfig {
    fn webrtc(&self) -> AppResult<WebRtcServerConfig> {
        let defaults = WebRtcServerConfig::default();
        let announced_ips = self
            .value("webrtc_server.announced_ips")
            .filter(|v| !v.is_empty())
            .map(|raw| raw.parse())
            .transpose()
            .map_err(|reason| self.error("webrtc_server.announced_ips", reason))?;
        Ok(WebRtcServerConfig {
            address: self.get("webrtc_server.address", defaults.address)?,
            port: self.get("webrtc_server.port", defaults.port)?,
            candidate_ips: self.get("webrtc_server.candidate_ips", defaults.candidate_ips)?,
            announced_ips,
            ice_mode: self.get("webrtc_server.ice_mode", defaults.ice_mode)?,
            enable_tcp: self.get("webrtc_server.enable_tcp", defaults.enable_tcp)?,
            ice_timeout_ms: self.get("webrtc_server.ice_timeout_ms", defaults.ice_timeout_ms)?,
            ice_servers: self.get("webrtc_server.ice_servers", defaults.ice_servers)?,
        })
    }

    fn moq(&self) -> AppResult<MoqServerConfig> {
        let defaults = MoqServerConfig::default();
        let cert = self.value("moq_server.cert_path");
        let key = self.value("moq_server.key_path");
        let certificate = CertificateSource::try_from((cert.map(Into::into), key.map(Into::into)))
            .map_err(|_| {
                let field = if cert.is_none() || key == Some("") {
                    "moq_server.key_path"
                } else {
                    "moq_server.cert_path"
                };
                self.error(
                    field,
                    "specify both certificate and private key paths or neither",
                )
            })?;
        let idle_timeout = match self.value("moq_server.idle_timeout_ms") {
            None => defaults.idle_timeout,
            Some(value) => value
                .parse()
                .ok()
                .map(Duration::from_millis)
                .and_then(|d| d.try_into().ok())
                .ok_or_else(|| {
                    self.error("moq_server.idle_timeout_ms", "invalid QUIC idle timeout")
                })?,
        };
        Ok(MoqServerConfig {
            address: self.get("moq_server.address", defaults.address)?,
            port: self.get("moq_server.port", defaults.port)?,
            webtransport_path: self
                .get("moq_server.webtransport_path", defaults.webtransport_path)?,
            certificate,
            max_concurrent_sessions: self.get(
                "moq_server.max_concurrent_sessions",
                defaults.max_concurrent_sessions,
            )?,
            max_pending_video_groups: self.get(
                "moq_server.max_pending_video_groups",
                defaults.max_pending_video_groups,
            )?,
            setup_timeout: match self.value("moq_server.setup_timeout_ms") {
                None => defaults.setup_timeout,
                Some(raw) => raw
                    .parse()
                    .map(Duration::from_millis)
                    .map_err(|_| self.error("moq_server.setup_timeout_ms", "invalid timeout"))?,
            },
            idle_timeout,
        })
    }

    fn observability(&self) -> AppResult<ObservabilitySection> {
        let defaults = OtlpConfig::default();
        let endpoint = if let Some(url) = self.value("observability.otlp_endpoint") {
            if self.otlp_base {
                OtlpEndpoint::from_base(url)
            } else {
                OtlpEndpoint::from_traces(url)
            }
            .map_err(|_| {
                self.error(
                    "observability.otlp_endpoint",
                    "expected a valid HTTP collector URL without credentials or fragment",
                )
            })?
        } else {
            defaults.endpoint
        };
        Ok(ObservabilitySection {
            otlp: OtlpConfig {
                enabled: self.get("observability.otlp_enable", defaults.enabled)?,
                endpoint,
                service_name: self.get("observability.service_name", defaults.service_name)?,
            },
            prometheus_url: self.get(
                "observability.prometheus_url",
                "http://127.0.0.1:9090".into(),
            )?,
            grafana_url: self.get("observability.grafana_url", "http://127.0.0.1:3000".into())?,
            grafana_embed_url: self.get(
                "observability.grafana_embed_url",
                "http://127.0.0.1:3000/d/yams-overview/yams-media-server?orgId=1&kiosk".into(),
            )?,
            jaeger_url: self.get("observability.jaeger_url", "http://127.0.0.1:16686".into())?,
        })
    }
}
