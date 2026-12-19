use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    path::PathBuf,
    time::Duration,
};

use http_server::sessions::{
    cmaf_packager::{CmafPackagerConfig, CmafPackagerConfigError},
    httpfmp4::session::HttpFmp4SessionConfig,
};
use moq_server::config::{CertificateSource, MoqServerConfig};
use mp4_adapter::{cmaf::CmafSegmenterConfig, live::FragmentMode};
use observability::{OtlpConfig, OtlpEndpoint};
use rtmp_server::config::RtmpSessionConfig;
use server_utils::auth::{AdmissionService, PlayIntent};
use webrtc_server::config::{ExplicitIps, WebRtcServerConfig};
use yams_diagnostics::Diagnostic;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum TcpEndpoint {
    Http,
    Rtmp,
    Rtsp,
}

pub struct AppConfig {
    pub(crate) listeners: std::collections::BTreeMap<TcpEndpoint, tokio::net::TcpListener>,
    access: Option<AdmissionService>,
    logger: LoggerSection,
    pub(crate) rtmp_server: Service<SocketAddr>,
    pub(crate) rtmp_session: RtmpSessionConfig,
    pub(crate) http_server: Service<SocketAddr>,
    pub(crate) httpfmp4_config: HttpFmp4SessionConfig,
    pub(crate) cmaf_packager: CmafPackagerConfig,
    pub(crate) rtsp_server: Service<SocketAddr>,
    pub(crate) webrtc_server: Service<WebRtcServerConfig>,
    pub(crate) moq_server: Service<MoqServerConfig>,
    pub(crate) observability: ObservabilitySection,
}

impl AppConfig {
    /// Transfer a bound socket to this application. Port zero accepts the actual
    /// port, while the configured address and family must match exactly.
    pub fn with_tcp_listener(
        mut self,
        endpoint: TcpEndpoint,
        listener: tokio::net::TcpListener,
    ) -> AppResult<Self> {
        let expected = match endpoint {
            TcpEndpoint::Http => &self.http_server,
            TcpEndpoint::Rtmp => &self.rtmp_server,
            TcpEndpoint::Rtsp => &self.rtsp_server,
        };
        let actual = listener
            .local_addr()
            .map_err(|error| AppError::service("TCP", "adopt_listener", error))?;
        if self.listeners.contains_key(&endpoint)
            || !expected.enable
            || actual.ip() != expected.config.ip()
            || (expected.config.port() != 0 && actual.port() != expected.config.port())
        {
            return Err(AppError::InvalidConfig {
                field: format!("{endpoint:?}"),
                origin: "adopted TCP listener",
                reason: "listener is disabled, duplicate, or incompatible with the selected address",
                source: None,
            });
        }
        self.listeners.insert(endpoint, listener);
        Ok(self)
    }

    /// Embedded deployments supply their own credential verifier and policy.
    pub fn with_admission(mut self, service: AdmissionService) -> Self {
        self.access = Some(service);
        self
    }

    pub fn with_cmaf_packager_config(mut self, config: CmafPackagerConfig) -> Self {
        self.cmaf_packager = config;
        self
    }

    pub fn with_httpfmp4_config(mut self, config: HttpFmp4SessionConfig) -> Self {
        self.httpfmp4_config = config;
        self
    }

    /// Check the composition before starting telemetry or opening listeners.
    pub fn validate(&self) -> AppResult<()> {
        self.admission().map(|_| ())
    }

    pub(crate) fn admission(&self) -> AppResult<AdmissionService> {
        let invalid = |field: &str, reason| AppError::InvalidConfig {
            field: field.into(),
            origin: "service composition",
            reason,
            source: None,
        };
        if ![
            self.http_server.enable,
            self.rtmp_server.enable,
            self.rtsp_server.enable,
            self.webrtc_server.enable,
            self.moq_server.enable,
        ]
        .into_iter()
        .any(|e| e)
        {
            return Err(invalid("services", "at least one service is required"));
        }
        if self.webrtc_server.enable && !self.http_server.enable {
            return Err(invalid(
                "webrtc_server.enable",
                "WebRTC requires the HTTP signaling endpoint",
            ));
        }
        let Some(access) = &self.access else {
            return Err(invalid(
                "access.mode",
                "configure admission before starting services",
            ));
        };
        let service = access.clone();
        for ip in [&self.rtmp_server, &self.rtsp_server, &self.http_server]
            .into_iter()
            .filter(|s| s.enable)
            .map(|s| s.config.ip())
            .chain(self.webrtc().map(|s| s.address))
            .chain(self.moq().map(|s| s.address))
        {
            service.check_listener(ip).map_err(|_| {
                invalid(
                    "access.mode",
                    "local development requires loopback listeners",
                )
            })?;
        }
        Ok(service)
    }

    pub fn load(cli: AppCli) -> AppResult<Self> {
        Self::load_with_env(cli, |key| std::env::var_os(key))
    }

    pub(crate) fn load_with_env(
        cli: AppCli,
        env: impl Fn(&str) -> Option<std::ffi::OsString>,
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
        let access = match raw.value("access.mode") {
            None => None,
            Some("local-development") => Some(
                AdmissionService::local_development_with_origins(
                    raw.value("access.local_browser_origins")
                        .unwrap_or_default(),
                )
                .map_err(|_| {
                    raw.error(
                        "access.local_browser_origins",
                        "expected comma-separated HTTP(S) origins without paths or credentials",
                    )
                })?,
            ),
            Some("public-playback") => {
                let invalid = || {
                    raw.error(
                        "access.streams",
                        "expected comma-separated app/stream pairs",
                    )
                };
                let streams = raw
                    .value("access.streams")
                    .ok_or_else(invalid)?
                    .split(',')
                    .map(|pair| {
                        let (app, stream) = pair.trim().split_once('/').ok_or_else(invalid)?;
                        Ok(PlayIntent {
                            stream: stream_types::StreamIdentifier::new(
                                app.to_owned(),
                                stream.to_owned(),
                            )
                            .map_err(|_| invalid())?,
                            options: Default::default(),
                        })
                    })
                    .collect::<AppResult<Vec<_>>>()?;
                Some(AdmissionService::public_playback(streams).map_err(|_| invalid())?)
            }
            Some(_) => {
                return Err(raw.error(
                    "access.mode",
                    "expected local-development or public-playback",
                ));
            }
        };
        let any = IpAddr::V4(if raw.value("access.mode") == Some("local-development") {
            Ipv4Addr::LOCALHOST
        } else {
            Ipv4Addr::UNSPECIFIED
        });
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
            access,
            listeners: Default::default(),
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
            httpfmp4_config: raw.httpfmp4()?,
            cmaf_packager: raw.cmaf_packager()?,
            rtsp_server: Service {
                enable: raw.get("rtsp_server.enable", true)?,
                config: SocketAddr::new(
                    raw.get("rtsp_server.address", any)?,
                    raw.get("rtsp_server.port", 8554)?,
                ),
            },
            webrtc_server: Service {
                enable: raw.get("webrtc_server.enable", false)?,
                config: raw.webrtc(any)?,
            },
            moq_server: Service {
                enable: raw.get("moq_server.enable", false)?,
                config: raw.moq(any)?,
            },
            observability: raw.observability()?,
        })
    }
}

impl RawAppConfig {
    fn httpfmp4(&self) -> AppResult<HttpFmp4SessionConfig> {
        let max_frag_ms: u64 = self.get("http_server.fmp4_max_fragment_duration_ms", 200)?;
        let max_fragment_duration_ns = max_frag_ms.saturating_mul(1_000_000);
        HttpFmp4SessionConfig::try_new(FragmentMode::LowLatency {
            max_fragment_duration_ns,
            flush_on_video_frame: true,
        })
        .map_err(|err| self.error("http_server.fmp4_max_fragment_duration_ms", err.reason()))?;
        let mode = match self.value("http_server.fmp4_fragment_mode") {
            None | Some("low-latency") => FragmentMode::LowLatency {
                max_fragment_duration_ns,
                flush_on_video_frame: true,
            },
            Some("every-keyframe") => FragmentMode::EveryKeyframe,
            Some(_) => {
                return Err(self.error(
                    "http_server.fmp4_fragment_mode",
                    "expected low-latency or every-keyframe",
                ));
            }
        };
        HttpFmp4SessionConfig::try_new(mode)
            .map_err(|err| self.error("http_server.fmp4_max_fragment_duration_ms", err.reason()))
    }

    fn cmaf_packager(&self) -> AppResult<CmafPackagerConfig> {
        let defaults = CmafPackagerConfig::default();
        let window_segments: usize = self.get(
            "http_server.cmaf_window_segments",
            defaults.window_segments(),
        )?;
        let target_ms: u64 = self.get("http_server.cmaf_target_segment_duration_ms", 2000)?;
        let part_ms: u64 = self.get("http_server.cmaf_part_target_duration_ms", 250)?;
        let min_idle_ms = target_ms.saturating_mul(2);
        let default_idle_ms = min_idle_ms.max(defaults.idle_timeout().as_millis() as u64);
        let idle_timeout_ms: u64 = self.get("http_server.cmaf_idle_timeout_ms", default_idle_ms)?;
        let eos_grace_ms: u64 = self.get(
            "http_server.cmaf_eos_grace_ms",
            defaults.eos_grace().as_millis() as u64,
        )?;
        let target_ns = target_ms.saturating_mul(1_000_000);
        let part_ns = part_ms.saturating_mul(1_000_000);
        let block_timeout = Duration::from_millis((target_ms.saturating_mul(3)).max(6_000));
        CmafPackagerConfig::builder()
            .window_segments(window_segments)
            .idle_timeout(Duration::from_millis(idle_timeout_ms))
            .eos_grace(Duration::from_millis(eos_grace_ms))
            .block_timeout(block_timeout)
            .segmenter(CmafSegmenterConfig {
                min_segment_duration_ns: (target_ns / 4).max(200_000_000),
                target_segment_duration_ns: target_ns,
                part_target_duration_ns: part_ns,
                max_segment_duration_ns: defaults
                    .segmenter()
                    .max_segment_duration_ns
                    .max(target_ns),
                ..defaults.segmenter()
            })
            .build()
            .map_err(|err| {
                let field = match err {
                    CmafPackagerConfigError::InvalidWindowSegments => {
                        "http_server.cmaf_window_segments"
                    }
                    CmafPackagerConfigError::InvalidTargetSegmentDuration
                    | CmafPackagerConfigError::InvalidMaxSegmentDuration => {
                        "http_server.cmaf_target_segment_duration_ms"
                    }
                    CmafPackagerConfigError::InvalidPartTargetDuration => {
                        "http_server.cmaf_part_target_duration_ms"
                    }
                    CmafPackagerConfigError::InvalidIdleTimeout => {
                        "http_server.cmaf_idle_timeout_ms"
                    }
                    CmafPackagerConfigError::InvalidEosGrace => "http_server.cmaf_eos_grace_ms",
                    CmafPackagerConfigError::InvalidMaxPackagers
                    | CmafPackagerConfigError::InvalidInitTimeout
                    | CmafPackagerConfigError::InvalidBlockTimeout => "http_server",
                };
                self.error(field, err.reason())
            })
    }

    fn webrtc(&self, address: IpAddr) -> AppResult<WebRtcServerConfig> {
        let defaults = WebRtcServerConfig::default();
        let announced_ips = self
            .value("webrtc_server.announced_ips")
            .filter(|v| !v.is_empty())
            .map(|raw| raw.parse::<ExplicitIps>())
            .transpose()
            .map_err(|error| {
                let cause = error.diagnostic_or("webrtc.invalid_address");
                self.invalid_value(
                    "webrtc_server.announced_ips",
                    "expected unicast IP addresses",
                    error,
                    cause,
                )
            })?;
        Ok(WebRtcServerConfig {
            address: self.get("webrtc_server.address", address)?,
            port: self.get("webrtc_server.port", defaults.port)?,
            candidate_ips: self.get("webrtc_server.candidate_ips", defaults.candidate_ips)?,
            announced_ips,
            ice_mode: self.get("webrtc_server.ice_mode", defaults.ice_mode)?,
            ice_tcp: self.get("webrtc_server.ice_tcp", defaults.ice_tcp)?,
            allow_tcp_fallback: self.get(
                "webrtc_server.allow_tcp_fallback",
                defaults.allow_tcp_fallback,
            )?,
            require_dual_stack: self.get(
                "webrtc_server.require_dual_stack",
                defaults.require_dual_stack,
            )?,
            ice_timeout_ms: self.get("webrtc_server.ice_timeout_ms", defaults.ice_timeout_ms)?,
            ice_servers: self.get("webrtc_server.ice_servers", defaults.ice_servers)?,
        })
    }

    fn moq(&self, address: IpAddr) -> AppResult<MoqServerConfig> {
        let defaults = MoqServerConfig::default();
        let cert = self.value("moq_server.cert_path").filter(|v| !v.is_empty());
        let key = self.value("moq_server.key_path").filter(|v| !v.is_empty());
        let certificate = CertificateSource::try_from((cert.map(Into::into), key.map(Into::into)))
            .map_err(|_| {
                let field = if cert.is_none() {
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
            address: self.get("moq_server.address", address)?,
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
            .map_err(|error| {
                let cause = error.diagnostic_or("otlp.endpoint");
                self.invalid_value(
                    "observability.otlp_endpoint",
                    "expected a valid HTTP collector URL without credentials or fragment",
                    error,
                    cause,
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
