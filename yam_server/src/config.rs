use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    num::NonZeroU16,
    path::PathBuf,
    sync::Arc,
    time::Duration,
};

use gb28181_server::Gb28181ServerConfig;
use http_server::sessions::{
    cmaf_packager::{CmafPackagerConfig, CmafPackagerConfigError},
    httpfmp4::session::HttpFmp4SessionConfig,
    vod::VodArchiveConfig,
};
use moq_server::config::MoqServerConfig;
use mp4_adapter::{
    cenc::{CencKey, CencProtectionConfig, parse_kid_uuid},
    cmaf::CmafSegmenterConfig,
    live::FragmentMode,
};
use observability::{OtlpConfig, OtlpEndpoint};
use rist_proto::RistProfile;
use rist_server::{RistServerConfig, RistServerMode};
use rtmp_server::config::{ChunkSize, RtmpSessionConfig};
use rtsp_server::multicast::RtspMulticastConfig;
use rustls::RootCertStore;
use rustls_pki_types::{CertificateDer, pem::PemObject};
use server_utils::{
    auth::{AdmissionService, PlayIntent},
    tls::CertificateSource,
};
use srt_formats::KmKeyLen;
use srt_proto::Passphrase;
use srt_server::SrtServerConfig;
use stream_relay::{RelayListener, RelayPlan};
use webrtc_server::config::{ExplicitIps, WebRtcServerConfig};
use yams_diagnostics::{Diagnostic, reason};
use yams_net::tls::ClientTlsConfig;

use crate::{
    cli::AppCli,
    errors::{AppError, AppResult},
};

mod input;
mod relay;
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
    Https,
    Rtmp,
    Rtmps,
    Rtsp,
    Rtsps,
}

pub(crate) struct TlsEndpointConfig {
    pub addr: SocketAddr,
    pub certificate: CertificateSource,
}

pub(crate) struct HttpsEndpointConfig {
    pub addr: SocketAddr,
    pub certificate: CertificateSource,
    pub http3_enable: bool,
}

pub struct AppConfig {
    pub(crate) listeners: std::collections::BTreeMap<TcpEndpoint, tokio::net::TcpListener>,
    access: Option<AdmissionService>,
    pub(crate) relays: RelayPlan,
    pub(crate) media_events: media_event_dispatch::Reporter,
    pub(crate) state_reader: Option<tokio::sync::oneshot::Sender<crate::ServerReader>>,
    relay_origin: &'static str,
    logger: LoggerSection,
    pub(crate) rtmp_server: Service<SocketAddr>,
    pub(crate) rtmps_server: Service<TlsEndpointConfig>,
    pub(crate) rtmp_session: RtmpSessionConfig,
    pub(crate) http_server: Service<SocketAddr>,
    pub(crate) https_server: Service<HttpsEndpointConfig>,
    pub(crate) httpfmp4_config: HttpFmp4SessionConfig,
    pub(crate) cmaf_packager: CmafPackagerConfig,
    pub(crate) vod_archive: Option<VodArchiveConfig>,
    pub(crate) rtsp_server: Service<SocketAddr>,
    pub(crate) rtsps_server: Service<TlsEndpointConfig>,
    pub(crate) rtsp_multicast: Option<RtspMulticastConfig>,
    pub(crate) gb28181_server: Service<Gb28181ServerConfig>,
    pub(crate) webrtc_server: Service<WebRtcServerConfig>,
    pub(crate) webrtc_ice_ca_cert: Option<PathBuf>,
    pub(crate) moq_server: Service<MoqServerConfig>,
    pub(crate) srt_server: Service<SrtServerConfig>,
    pub(crate) rist_server: Service<RistServerConfig>,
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
        let (enabled, expected_addr) = match endpoint {
            TcpEndpoint::Http => (self.http_server.enable, self.http_server.config),
            TcpEndpoint::Https => (self.https_server.enable, self.https_server.config.addr),
            TcpEndpoint::Rtmp => (self.rtmp_server.enable, self.rtmp_server.config),
            TcpEndpoint::Rtmps => (self.rtmps_server.enable, self.rtmps_server.config.addr),
            TcpEndpoint::Rtsp => (self.rtsp_server.enable, self.rtsp_server.config),
            TcpEndpoint::Rtsps => (self.rtsps_server.enable, self.rtsps_server.config.addr),
        };
        let actual = listener
            .local_addr()
            .map_err(|error| AppError::service("TCP", "adopt_listener", error))?;
        if self.listeners.contains_key(&endpoint)
            || !enabled
            || actual.ip() != expected_addr.ip()
            || (expected_addr.port() != 0 && actual.port() != expected_addr.port())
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

    /// Share one set of event routes across this server, its center and its
    /// relay supervisor. The caller retains the inboxes and their loss signals.
    #[must_use]
    pub fn with_media_events(mut self, events: media_event_dispatch::Reporter) -> Self {
        self.media_events = events;
        self
    }

    /// Deliver read-only capabilities once startup has committed. Failed or
    /// cancelled startup closes the sender. A dropped receiver never blocks
    /// startup or changes the server lifetime.
    #[must_use]
    pub fn with_state_reader(
        mut self,
        sender: tokio::sync::oneshot::Sender<crate::ServerReader>,
    ) -> Self {
        self.state_reader = Some(sender);
        self
    }

    /// Trusted embedded deployments may install a checked static plan.
    pub fn with_relays(mut self, plan: RelayPlan) -> Self {
        self.relays = plan;
        self.relay_origin = "embedded";
        self
    }

    pub(crate) fn check_relay_listener(&self, listener: RelayListener) -> AppResult<()> {
        self.relays.check_listener(listener).map_err(|error| {
            let cause = error.diagnostic_or("relay.local_listener");
            input::invalid_source(
                "relay.jobs",
                self.relay_origin,
                "relay points at a local listener",
                error,
                cause,
            )
        })
    }

    pub(crate) fn check_moq_listeners(
        &self,
        address: IpAddr,
        media_port: u16,
        object_relay_port: Option<u16>,
    ) -> AppResult<()> {
        for port in std::iter::once(media_port).chain(object_relay_port) {
            self.check_relay_listener(RelayListener::Moq(SocketAddr::new(address, port)))?;
        }
        Ok(())
    }

    pub fn with_cmaf_packager_config(mut self, config: CmafPackagerConfig) -> Self {
        self.cmaf_packager = config;
        self
    }

    pub fn with_vod_archive(mut self, config: VodArchiveConfig) -> Self {
        self.vod_archive = Some(config);
        self
    }

    pub fn with_httpfmp4_config(mut self, config: HttpFmp4SessionConfig) -> Self {
        self.httpfmp4_config = config;
        self
    }

    pub fn with_rtsp_multicast(mut self, config: RtspMulticastConfig) -> Self {
        self.rtsp_multicast = Some(config);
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
            self.https_server.enable,
            self.rtmp_server.enable,
            self.rtmps_server.enable,
            self.rtsp_server.enable,
            self.rtsps_server.enable,
            self.gb28181_server.enable,
            self.webrtc_server.enable,
            self.moq_server.enable,
            self.srt_server.enable,
            self.rist_server.enable,
            !self.relays.is_empty(),
        ]
        .into_iter()
        .any(|e| e)
        {
            return Err(invalid("services", "at least one service is required"));
        }
        if self.webrtc_server.enable && !self.http_server.enable && !self.https_server.enable {
            return Err(invalid(
                "webrtc_server.enable",
                "WebRTC requires the HTTP or HTTPS signaling endpoint",
            ));
        }
        let Some(access) = &self.access else {
            return Err(invalid(
                "access.mode",
                "configure admission before starting services",
            ));
        };
        let service = access.clone();
        if (self.rtsp_server.enable || self.rtsps_server.enable)
            && self.rtsp_multicast.is_some()
            && service.is_local_development()
        {
            return Err(invalid(
                "rtsp_server.multicast.enable",
                "local-development mode forbids RTSP multicast output",
            ));
        }
        if !self.rtsp_server.enable && self.rtsps_server.enable && self.rtsp_multicast.is_some() {
            return Err(invalid(
                "rtsp_server.multicast.enable",
                "multicast requires a plain RTSP listener, RTSPS rejects multicast SETUP",
            ));
        }
        let tcp = [
            ("rtmp", self.rtmp_server.enable, self.rtmp_server.config),
            (
                "rtmps",
                self.rtmps_server.enable,
                self.rtmps_server.config.addr,
            ),
            ("rtsp", self.rtsp_server.enable, self.rtsp_server.config),
            (
                "rtsps",
                self.rtsps_server.enable,
                self.rtsps_server.config.addr,
            ),
            ("http", self.http_server.enable, self.http_server.config),
            (
                "https",
                self.https_server.enable,
                self.https_server.config.addr,
            ),
        ];
        for (_, enabled, addr) in tcp.iter() {
            if *enabled {
                self.check_relay_listener(RelayListener::Tcp(*addr))?;
            }
        }
        if let Some(moq) = self.moq() {
            self.check_moq_listeners(moq.address, moq.port, moq.object_relay_port)?;
        }
        if let Some(srt) = self.srt() {
            self.check_relay_listener(RelayListener::Srt(SocketAddr::new(srt.address, srt.port)))?;
        }
        if let Some(rist) = self.rist() {
            self.check_relay_listener(RelayListener::Rist(SocketAddr::new(
                rist.address,
                rist.port,
            )))?;
            if rist.profile == RistProfile::Simple
                && rist.port != 0
                && let Some(rtcp_port) = rist.port.checked_add(1)
            {
                self.check_relay_listener(RelayListener::Rist(SocketAddr::new(
                    rist.address,
                    rtcp_port,
                )))?;
            }
        }
        for (protocol, ip) in tcp
            .into_iter()
            .filter(|(_, enabled, _)| *enabled)
            .map(|(name, _, addr)| (name, addr.ip()))
            .chain(self.webrtc().map(|s| ("webrtc", s.address)))
            .chain(
                self.gb28181_server
                    .enable
                    .then_some(("gb28181", self.gb28181_server.config.address)),
            )
            .chain(self.moq().map(|s| ("moq", s.address)))
            .chain(self.srt().map(|s| ("srt", s.address)))
            .chain(self.rist().map(|s| ("rist", s.address)))
        {
            service.check_listener(ip).map_err(|error| {
                let cause = error
                    .diagnostic_or("access.listener")
                    .field("protocol", protocol);
                input::invalid_source(
                    "access.mode",
                    "composition",
                    "local development requires loopback listeners",
                    error,
                    cause,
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

    pub fn srt(&self) -> Option<&SrtServerConfig> {
        self.srt_server.enable.then_some(&self.srt_server.config)
    }

    pub fn rist(&self) -> Option<&RistServerConfig> {
        self.rist_server.enable.then_some(&self.rist_server.config)
    }

    pub fn webrtc(&self) -> Option<&WebRtcServerConfig> {
        self.webrtc_server
            .enable
            .then_some(&self.webrtc_server.config)
    }

    /// Asynchronously load and validate `webrtc_server.ice_ca_cert` during server `prepare()`.
    pub async fn prepare_webrtc_ice_tls(&self) -> AppResult<ClientTlsConfig> {
        let Some(path) = self.webrtc_ice_ca_cert.as_deref() else {
            return Ok(self.webrtc_server.config.ice_tls.clone());
        };
        let invalid =
            |msg: &'static str, code: yams_diagnostics::Reason, source| AppError::InvalidConfig {
                field: "webrtc_server.ice_ca_cert".to_owned(),
                origin: "configured",
                reason: msg,
                source: Some(yams_diagnostics::ContextError::with_frame(
                    source,
                    yams_diagnostics::frame!("config.value", field = "webrtc_server.ice_ca_cert")
                        .with_reason(Some(code)),
                )),
            };
        let bytes = server_utils::tls::read_pem_file(path, "webrtc_ice_ca_cert")
            .await
            .map_err(|error| {
                let code = error.diagnostic().unwrap_or_else(|| reason!("io.failure"));
                invalid("could not read CA certificate file", code, error)
            })?;
        let mut roots = RootCertStore::empty();
        for entry in CertificateDer::pem_slice_iter(&bytes) {
            let cert = entry.map_err(|_| {
                invalid(
                    "invalid PEM certificate",
                    reason!("tls.invalid_chain"),
                    server_utils::tls::ServerTlsError::EmptyChain,
                )
            })?;
            roots.add(cert).map_err(|_| {
                invalid(
                    "invalid CA certificate",
                    reason!("tls.invalid_chain"),
                    server_utils::tls::ServerTlsError::EmptyChain,
                )
            })?;
        }
        if roots.is_empty() {
            return Err(invalid(
                "CA certificate file contains no certificates",
                reason!("tls.empty_chain"),
                server_utils::tls::ServerTlsError::EmptyChain,
            ));
        }
        Ok(ClientTlsConfig::with_roots(Arc::new(roots)))
    }
}

impl TryFrom<RawAppConfig> for AppConfig {
    type Error = AppError;

    fn try_from(raw: RawAppConfig) -> AppResult<Self> {
        let relay_control = raw.get("access.local_relay_control", false)?;
        if relay_control && raw.value("access.mode") != Some("local-development") {
            return Err(raw.error(
                "access.local_relay_control",
                "requires local-development mode",
            ));
        }
        let access = match raw.value("access.mode") {
            None => None,
            Some("local-development") => Some(
                AdmissionService::local_development_with_relays(
                    raw.value("access.local_browser_origins")
                        .unwrap_or_default(),
                    relay_control,
                )
                .map_err(|error| {
                    raw.invalid_value(
                        "access.local_browser_origins",
                        "expected comma-separated HTTP(S) origins without paths or credentials",
                        error,
                        reason!("access.browser_origin"),
                    )
                })?,
            ),
            Some("public-playback") => {
                const EXPECTED: &str = "expected comma-separated app/stream pairs";
                let streams = raw
                    .value("access.streams")
                    .ok_or_else(|| raw.error("access.streams", EXPECTED))?
                    .split(',')
                    .enumerate()
                    .map(|(index, pair)| {
                        let stream = pair
                            .trim()
                            .split_once('/')
                            .ok_or(stream_types::InvalidStreamValue::Target)
                            .and_then(|(app, stream)| {
                                stream_types::StreamIdentifier::new(app.into(), stream.into())
                            })
                            .map_err(|error| {
                                raw.invalid_value(
                                    "access.streams",
                                    EXPECTED,
                                    error,
                                    reason!("access.stream", number = index + 1),
                                )
                            })?;
                        Ok(PlayIntent {
                            stream,
                            options: Default::default(),
                        })
                    })
                    .collect::<AppResult<Vec<_>>>()?;
                Some(AdmissionService::public_playback(streams).map_err(|error| {
                    raw.invalid_value(
                        "access.streams",
                        EXPECTED,
                        error,
                        reason!("access.public_playback"),
                    )
                })?)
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
        let chunk_size =
            ChunkSize::try_from(raw.get("rtmp_server.chunk_size", 60_000)?).map_err(|error| {
                let cause = error
                    .diagnostic()
                    .unwrap_or_else(|| reason!("rtmp.invalid_chunk_size"));
                raw.invalid_value(
                    "rtmp_server.chunk_size",
                    "expected a positive 31-bit chunk size",
                    error,
                    cause,
                )
            })?;
        let dir = raw.get("logger.dir", PathBuf::from("./logs/"))?;
        if dir.as_os_str().is_empty() {
            return Err(raw.error("logger.dir", "empty log directory"));
        }
        Ok(Self {
            access,
            relays: raw.relay_plan()?,
            media_events: Default::default(),
            state_reader: None,
            relay_origin: raw.origin("relay.jobs"),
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
            rtmps_server: Service {
                enable: raw.get("rtmps_server.enable", false)?,
                config: TlsEndpointConfig {
                    addr: SocketAddr::new(
                        raw.get("rtmps_server.address", any)?,
                        raw.get("rtmps_server.port", 1936)?,
                    ),
                    certificate: raw
                        .certificate_source("rtmps_server.cert_path", "rtmps_server.key_path")?,
                },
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
            https_server: Service {
                enable: raw.get("https_server.enable", false)?,
                config: HttpsEndpointConfig {
                    addr: SocketAddr::new(
                        raw.get("https_server.address", any)?,
                        raw.get("https_server.port", 8443)?,
                    ),
                    certificate: raw
                        .certificate_source("https_server.cert_path", "https_server.key_path")?,
                    http3_enable: raw.get("https_server.http3_enable", false)?,
                },
            },
            httpfmp4_config: raw.httpfmp4()?,
            cmaf_packager: raw.cmaf_packager()?,
            vod_archive: raw.vod_archive()?,
            rtsp_server: Service {
                enable: raw.get("rtsp_server.enable", true)?,
                config: SocketAddr::new(
                    raw.get("rtsp_server.address", any)?,
                    raw.get("rtsp_server.port", 8554)?,
                ),
            },
            rtsps_server: Service {
                enable: raw.get("rtsps_server.enable", false)?,
                config: TlsEndpointConfig {
                    addr: SocketAddr::new(
                        raw.get("rtsps_server.address", any)?,
                        raw.get("rtsps_server.port", 322)?,
                    ),
                    certificate: raw
                        .certificate_source("rtsps_server.cert_path", "rtsps_server.key_path")?,
                },
            },
            rtsp_multicast: raw.rtsp_multicast()?,
            gb28181_server: {
                let enable = raw.get("gb28181_server.enable", false)?;
                Service {
                    enable,
                    config: raw.gb28181(any, enable)?,
                }
            },
            webrtc_server: Service {
                enable: raw.get("webrtc_server.enable", false)?,
                config: raw.webrtc(any)?,
            },
            webrtc_ice_ca_cert: raw
                .value("webrtc_server.ice_ca_cert")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from),
            moq_server: Service {
                enable: raw.get("moq_server.enable", false)?,
                config: raw.moq(any)?,
            },
            srt_server: Service {
                enable: raw.get("srt_server.enable", false)?,
                config: raw.srt(any)?,
            },
            rist_server: Service {
                enable: raw.get("rist_server.enable", false)?,
                config: raw.rist(any)?,
            },
            observability: raw.observability()?,
        })
    }
}

fn parse_hex_16(raw: &str) -> Option<[u8; 16]> {
    let s = raw.trim();
    if s.len() != 32 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    let bytes = s.as_bytes();
    let mut out = [0u8; 16];
    for (i, slot) in out.iter_mut().enumerate() {
        let hi = (bytes[i * 2] as char).to_digit(16)? as u8;
        let lo = (bytes[i * 2 + 1] as char).to_digit(16)? as u8;
        *slot = (hi << 4) | lo;
    }
    Some(out)
}

impl RawAppConfig {
    fn httpfmp4(&self) -> AppResult<HttpFmp4SessionConfig> {
        let max_frag_ms: u64 = self.get("http_server.fmp4_max_fragment_duration_ms", 200)?;
        let max_fragment_duration_ns = max_frag_ms.saturating_mul(1_000_000);
        let low_latency = HttpFmp4SessionConfig::try_new(FragmentMode::LowLatency {
            max_fragment_duration_ns,
            flush_on_video_frame: true,
        })
        .map_err(|err| {
            self.invalid_value(
                "http_server.fmp4_max_fragment_duration_ms",
                err.reason(),
                err,
                reason!("http.fmp4_duration", duration_ms = max_frag_ms),
            )
        })?;
        match self.value("http_server.fmp4_fragment_mode") {
            None | Some("low-latency") => Ok(low_latency),
            Some("every-keyframe") => HttpFmp4SessionConfig::try_new(FragmentMode::EveryKeyframe)
                .map_err(|err| {
                    self.invalid_value(
                        "http_server.fmp4_fragment_mode",
                        err.reason(),
                        err,
                        reason!("http.fmp4_mode"),
                    )
                }),
            Some(_) => Err(self.error(
                "http_server.fmp4_fragment_mode",
                "expected low-latency or every-keyframe",
            )),
        }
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
        let mut config = CmafPackagerConfig::builder()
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
                self.invalid_value(
                    field,
                    err.reason(),
                    err,
                    reason!(
                        "cmaf.config",
                        window_segments,
                        target_ms,
                        part_ms,
                        idle_timeout_ms,
                        eos_grace_ms
                    ),
                )
            })?;
        if let Some(cenc) = self.cmaf_cenc()? {
            let key_uri = self
                .value("http_server.cmaf_cenc_key_uri")
                .filter(|v| !v.is_empty())
                .map(str::to_owned);
            config = config.with_cenc(cenc, key_uri).map_err(|err| {
                self.invalid_value(
                    "http_server.cmaf_cenc_scheme",
                    "invalid CMAF CENC configuration",
                    err,
                    reason!("cmaf.cenc_config"),
                )
            })?;
        }
        Ok(config)
    }

    fn cmaf_cenc(&self) -> AppResult<Option<CencProtectionConfig>> {
        let scheme_raw = self
            .value("http_server.cmaf_cenc_scheme")
            .filter(|v| !v.is_empty());
        let kid_raw = self
            .value("http_server.cmaf_cenc_kid")
            .filter(|v| !v.is_empty());
        let key_raw = self
            .value("http_server.cmaf_cenc_key_hex")
            .filter(|v| !v.is_empty());
        let iv_raw = self
            .value("http_server.cmaf_cenc_constant_iv_hex")
            .filter(|v| !v.is_empty());
        let key_uri_raw = self
            .value("http_server.cmaf_cenc_key_uri")
            .filter(|v| !v.is_empty());

        let any_set = scheme_raw.is_some()
            || kid_raw.is_some()
            || key_raw.is_some()
            || iv_raw.is_some()
            || key_uri_raw.is_some();
        if !any_set {
            return Ok(None);
        }
        let scheme = scheme_raw.ok_or_else(|| {
            self.error(
                "http_server.cmaf_cenc_scheme",
                "cmaf_cenc_scheme is required when CENC options are set",
            )
        })?;
        let kid_str = kid_raw.ok_or_else(|| {
            self.error(
                "http_server.cmaf_cenc_kid",
                "cmaf_cenc_kid is required when CENC is enabled",
            )
        })?;
        let key_str = key_raw.ok_or_else(|| {
            self.error(
                "http_server.cmaf_cenc_key_hex",
                "cmaf_cenc_key_hex is required when CENC is enabled",
            )
        })?;
        let kid = parse_kid_uuid(kid_str).map_err(|_| {
            self.error(
                "http_server.cmaf_cenc_kid",
                "expected 32-hex-digit KID or UUID",
            )
        })?;
        // Never echo secret key bytes in errors or logs.
        let key_bytes = parse_hex_16(key_str).ok_or_else(|| {
            self.error(
                "http_server.cmaf_cenc_key_hex",
                "expected exactly 32 hexadecimal digits",
            )
        })?;
        let key = CencKey::new(kid, key_bytes);
        let cfg = match scheme {
            "cenc" => {
                if iv_raw.is_some() {
                    return Err(self.error(
                        "http_server.cmaf_cenc_constant_iv_hex",
                        "constant_iv is not valid for AES-128-CTR (cenc)",
                    ));
                }
                CencProtectionConfig::cenc(key)
            }
            "cbcs" => {
                let iv_str = iv_raw.ok_or_else(|| {
                    self.error(
                        "http_server.cmaf_cenc_constant_iv_hex",
                        "cbcs requires a 32-hex-digit constant IV",
                    )
                })?;
                let iv = parse_hex_16(iv_str).ok_or_else(|| {
                    self.error(
                        "http_server.cmaf_cenc_constant_iv_hex",
                        "expected exactly 32 hexadecimal digits",
                    )
                })?;
                CencProtectionConfig::cbcs(key, iv)
            }
            _ => {
                return Err(self.error("http_server.cmaf_cenc_scheme", "expected `cenc` or `cbcs`"));
            }
        };
        Ok(Some(cfg))
    }

    fn vod_archive(&self) -> AppResult<Option<VodArchiveConfig>> {
        let root_raw = self
            .value("http_server.vod_root_dir")
            .filter(|v| !v.is_empty());
        let has_other = self.value("http_server.vod_max_recording_bytes").is_some()
            || self.value("http_server.vod_max_total_bytes").is_some()
            || self.value("http_server.vod_record_live_cmaf").is_some();
        let Some(root) = root_raw else {
            if has_other {
                return Err(self.error(
                    "http_server.vod_root_dir",
                    "vod_root_dir is required when VOD archive options are set",
                ));
            }
            return Ok(None);
        };
        let default_rec = 512 * 1024 * 1024u64;
        let default_total = 4 * 1024 * 1024 * 1024u64;
        let max_rec_raw: u64 = self.get("http_server.vod_max_recording_bytes", default_rec)?;
        let max_total_raw: u64 = self.get("http_server.vod_max_total_bytes", default_total)?;
        let max_rec = std::num::NonZeroU64::new(max_rec_raw).ok_or_else(|| {
            self.error(
                "http_server.vod_max_recording_bytes",
                "expected a positive byte limit",
            )
        })?;
        let max_total = std::num::NonZeroU64::new(max_total_raw).ok_or_else(|| {
            self.error(
                "http_server.vod_max_total_bytes",
                "expected a positive byte limit",
            )
        })?;
        let record_live = self.get("http_server.vod_record_live_cmaf", false)?;
        let cfg = VodArchiveConfig::try_new(PathBuf::from(root), max_rec, max_total, record_live)
            .map_err(|err| {
            self.invalid_value(
                "http_server.vod_root_dir",
                "invalid VOD archive configuration",
                err,
                reason!("vod.config"),
            )
        })?;
        Ok(Some(cfg))
    }

    fn certificate_source(
        &self,
        cert_key: &'static str,
        key_key: &'static str,
    ) -> AppResult<CertificateSource> {
        let cert = self.value(cert_key).filter(|v| !v.is_empty());
        let key = self.value(key_key).filter(|v| !v.is_empty());
        CertificateSource::try_from((cert.map(Into::into), key.map(Into::into))).map_err(|error| {
            let field = if cert.is_none() { key_key } else { cert_key };
            self.invalid_value(
                field,
                "specify both certificate and private key paths or neither",
                error,
                reason!("tls.certificate_pair"),
            )
        })
    }

    fn rtsp_multicast(&self) -> AppResult<Option<RtspMulticastConfig>> {
        if !self.get("rtsp_server.multicast.enable", false)? {
            return Ok(None);
        }
        let base_group: Ipv4Addr = self.get(
            "rtsp_server.multicast.base_group",
            Ipv4Addr::new(239, 1, 0, 1),
        )?;
        let group_count_raw: u16 = self.get("rtsp_server.multicast.group_count", 16)?;
        let group_count = NonZeroU16::new(group_count_raw).ok_or_else(|| {
            self.error(
                "rtsp_server.multicast.group_count",
                "must be between 1 and 65535",
            )
        })?;
        let base_port: u16 = self.get("rtsp_server.multicast.base_port", 20_000)?;
        let ttl: u8 = self.get("rtsp_server.multicast.ttl", 1)?;
        let interface: Ipv4Addr =
            self.get("rtsp_server.multicast.interface", Ipv4Addr::UNSPECIFIED)?;
        let loopback: bool = self.get("rtsp_server.multicast.loopback", false)?;
        let cfg = RtspMulticastConfig::try_new(
            base_group,
            group_count,
            base_port,
            ttl,
            interface,
            loopback,
        )
        .map_err(|error| {
            self.invalid_value(
                "rtsp_server.multicast",
                "invalid RTSP multicast configuration",
                error,
                reason!("rtsp.multicast_config", base_port, ttl),
            )
        })?;
        Ok(Some(cfg))
    }

    fn gb28181(&self, address: IpAddr, enabled: bool) -> AppResult<Gb28181ServerConfig> {
        let mut cfg = Gb28181ServerConfig::default();
        cfg.address = self.get("gb28181_server.address", address)?;
        cfg.sip_port = self.get("gb28181_server.port", cfg.sip_port)?;
        const MEDIA_IP: &str = "gb28181_server.announced_media_ip";
        cfg.announced_media_ip = self
            .value(MEDIA_IP)
            .filter(|v| !v.is_empty())
            .map(|_| self.get(MEDIA_IP, cfg.address))
            .transpose()?;
        if let Some(id_str) = self.value("gb28181_server.server_id") {
            cfg.server_id = id_str.parse().map_err(|error| {
                self.invalid_value(
                    "gb28181_server.server_id",
                    "expected 20-digit GB/T 28181 server ID",
                    error,
                    reason!("gb28181.server_id"),
                )
            })?;
        }
        cfg.domain = self.get("gb28181_server.domain", cfg.domain)?;
        cfg.realm = self.get("gb28181_server.realm", cfg.domain.clone())?;
        cfg.shared_password = self
            .value("gb28181_server.password")
            .filter(|v| !v.is_empty())
            .map(ToOwned::to_owned);
        cfg.auto_invite_channels = self.get(
            "gb28181_server.auto_invite_channels",
            cfg.auto_invite_channels,
        )?;
        if let Some(mode) = self.value("gb28181_server.media_transport") {
            cfg.preferred_media_transport = match mode.to_ascii_lowercase().as_str() {
                "udp" => gb28181_server::GbMediaTransport::Udp,
                "tcp" | "tcp-passive" => gb28181_server::GbMediaTransport::TcpPassive,
                _ => {
                    return Err(self.error(
                        "gb28181_server.media_transport",
                        "expected udp or tcp-passive",
                    ));
                }
            };
        }
        if enabled {
            cfg.validate().map_err(|error| {
                self.invalid_value(
                    "gb28181_server",
                    "invalid GB/T 28181 server configuration",
                    error,
                    reason!("gb28181.config"),
                )
            })?;
        }
        Ok(cfg)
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
        let ice_insecure = self.get("webrtc_server.ice_insecure", false)?;
        let ice_ca_cert = self
            .value("webrtc_server.ice_ca_cert")
            .filter(|v| !v.is_empty());
        if ice_insecure && ice_ca_cert.is_some() {
            return Err(self.error(
                "webrtc_server.ice_ca_cert",
                "cannot combine ice_ca_cert with ice_insecure",
            ));
        }
        let ice_tls = if ice_insecure {
            ClientTlsConfig::insecure()
        } else {
            ClientTlsConfig::default()
        };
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
            ice_tls,
        })
    }

    fn moq(&self, address: IpAddr) -> AppResult<MoqServerConfig> {
        let defaults = MoqServerConfig::default();
        let cert = self.value("moq_server.cert_path").filter(|v| !v.is_empty());
        let key = self.value("moq_server.key_path").filter(|v| !v.is_empty());
        let certificate = CertificateSource::try_from((cert.map(Into::into), key.map(Into::into)))
            .map_err(|error| {
                let field = if cert.is_none() {
                    "moq_server.key_path"
                } else {
                    "moq_server.cert_path"
                };
                self.invalid_value(
                    field,
                    "specify both certificate and private key paths or neither",
                    error,
                    reason!("moq.certificate_pair"),
                )
            })?;
        let idle_timeout = match self.value("moq_server.idle_timeout_ms") {
            None => defaults.idle_timeout,
            Some(value) => {
                let millis = value.parse().map_err(|error| {
                    self.invalid_value(
                        "moq_server.idle_timeout_ms",
                        "invalid QUIC idle timeout",
                        error,
                        reason!("config.integer"),
                    )
                })?;
                Duration::from_millis(millis).try_into().map_err(|error| {
                    self.invalid_value(
                        "moq_server.idle_timeout_ms",
                        "QUIC idle timeout out of range",
                        error,
                        reason!("moq.idle_timeout", millis),
                    )
                })?
            }
        };
        let config = MoqServerConfig {
            address: self.get("moq_server.address", address)?,
            port: self.get("moq_server.port", defaults.port)?,
            object_relay_port: self.optional("moq_server.object_relay_port")?,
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
                Some(raw) => raw.parse().map(Duration::from_millis).map_err(|error| {
                    self.invalid_value(
                        "moq_server.setup_timeout_ms",
                        "invalid timeout",
                        error,
                        reason!("config.integer"),
                    )
                })?,
            },
            idle_timeout,
        };
        if config.has_port_conflict() {
            return Err(self.error(
                "moq_server.object_relay_port",
                "object relay and media require distinct UDP ports",
            ));
        }
        Ok(config)
    }

    fn srt(&self, address: IpAddr) -> AppResult<SrtServerConfig> {
        let defaults = SrtServerConfig::default();
        let passphrase = match self
            .value("srt_server.passphrase")
            .filter(|v| !v.is_empty())
        {
            None => None,
            Some(raw_pass) => Some(Passphrase::try_new(raw_pass).map_err(|_| {
                self.error("srt_server.passphrase", "passphrase must be 10..=79 bytes")
            })?),
        };
        let key_len_bytes: usize = self.get("srt_server.pbkeylen", defaults.key_len.as_bytes())?;
        let key_len = KmKeyLen::from_bytes(key_len_bytes)
            .map_err(|_| self.error("srt_server.pbkeylen", "expected 16, 24, or 32"))?;
        let cfg = SrtServerConfig {
            address: self.get("srt_server.address", address)?,
            port: self.get("srt_server.port", defaults.port)?,
            default_app: self.get("srt_server.default_app", defaults.default_app)?,
            default_stream: self
                .value("srt_server.default_stream")
                .filter(|v| !v.is_empty())
                .map(str::to_owned),
            require_encryption: self.get("srt_server.require_encryption", passphrase.is_some())?,
            passphrase,
            key_len,
            latency_ms: self.get("srt_server.latency_ms", defaults.latency_ms)?,
            max_sessions: self.get("srt_server.max_sessions", defaults.max_sessions)?,
            idle_timeout: Duration::from_millis(self.get(
                "srt_server.idle_timeout_ms",
                defaults.idle_timeout.as_millis() as u64,
            )?),
            tlpktdrop: self.get("srt_server.tlpktdrop", defaults.tlpktdrop)?,
            egress_mux: defaults.egress_mux,
        };
        cfg.validate()
            .map_err(|_| self.error("srt_server", "invalid SRT server configuration"))?;
        Ok(cfg)
    }

    fn rist(&self, address: IpAddr) -> AppResult<RistServerConfig> {
        let defaults = RistServerConfig::default();
        let profile = match self.value("rist_server.profile").unwrap_or("main") {
            "simple" | "0" => RistProfile::Simple,
            "main" | "1" => RistProfile::Main,
            _ => return Err(self.error("rist_server.profile", "expected simple or main")),
        };
        let mode = match self.value("rist_server.mode").unwrap_or("ingest") {
            "ingest" => RistServerMode::Ingest,
            "egress" => RistServerMode::Egress,
            _ => return Err(self.error("rist_server.mode", "expected ingest or egress")),
        };
        let cfg = RistServerConfig {
            address: self.get("rist_server.address", address)?,
            port: self.get("rist_server.port", defaults.port)?,
            profile,
            mode,
            app: self.get("rist_server.app", defaults.app)?,
            stream: self.get("rist_server.stream", defaults.stream)?,
            virt_dst_port: self.get("rist_server.virt_dst_port", defaults.virt_dst_port)?,
            buffer_ms: self.get("rist_server.buffer_ms", defaults.buffer_ms)?,
            egress_mux: defaults.egress_mux,
            max_sessions: self.get("rist_server.max_sessions", defaults.max_sessions)?,
            idle_timeout: Duration::from_millis(self.get(
                "rist_server.idle_timeout_ms",
                defaults.idle_timeout.as_millis() as u64,
            )?),
        };
        cfg.validate()
            .map_err(|_| self.error("rist_server", "invalid RIST server configuration"))?;
        Ok(cfg)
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
        let prometheus_url =
            self.monitoring_url("observability.prometheus_url", "http://127.0.0.1:9090")?;
        let grafana_url =
            self.monitoring_url("observability.grafana_url", "http://127.0.0.1:3000")?;
        let grafana_embed_url = self.monitoring_url(
            "observability.grafana_embed_url",
            "http://127.0.0.1:3000/d/yams-overview/yams-media-server?orgId=1&kiosk",
        )?;
        let jaeger_url =
            self.monitoring_url("observability.jaeger_url", "http://127.0.0.1:16686")?;
        Ok(ObservabilitySection {
            otlp: OtlpConfig {
                enabled: self.get("observability.otlp_enable", defaults.enabled)?,
                endpoint,
                service_name: self.get("observability.service_name", defaults.service_name)?,
            },
            prometheus_url,
            grafana_url,
            grafana_embed_url,
            jaeger_url,
        })
    }

    fn monitoring_url(&self, field: &'static str, default: &str) -> AppResult<String> {
        let raw: String = self.get(field, default.to_owned())?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Ok(String::new());
        }
        let parsed = url::Url::parse(trimmed).map_err(|error| {
            self.invalid_value(
                field,
                "expected an http:// or https:// URL without embedded credentials",
                error,
                reason!("config.monitoring_url"),
            )
        })?;
        if !matches!(parsed.scheme(), "http" | "https")
            || parsed.host_str().is_none()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
        {
            return Err(self.error(
                field,
                "expected an http:// or https:// URL without embedded credentials",
            ));
        }
        Ok(trimmed.to_owned())
    }
}
