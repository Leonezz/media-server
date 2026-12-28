use std::{collections::HashSet, path::Path, sync::Arc};

use client_utils::{
    auth::ClientAuth,
    http::{
        DefaultHttpBackend, HttpClient, HttpClientConfig, HttpClientConnection, HttpMethod,
        redact_url_for_debug,
    },
    tap::NoopTap,
    tls::ClientTlsConfig,
};
use moq_client::{
    client::{MoqCertVerification, MoqUnderlayPreference},
    url::MoqTargetUrl,
};
use moq_proto::underlay_engine::MoqUnderlayKind;
use rtsp_client::url::RtspTargetUrl;
use rustls::RootCertStore;
use rustls_pki_types::{CertificateDer, pem::PemObject};
use serde::Deserialize;
use url::Url;
use webrtc_client::client::{IceTransportPolicy, WhepSignalingMode};
use webrtc_proto::types::IceServerConfig;

use yams_diagnostics::{ContextError, Diagnostic, ResultExt, frame, reason};

use crate::{
    cli::{
        GlobalOpts, IcePolicyChoice, MoqUnderlayChoice, ProtocolChoice, RtspTransportMode,
        WhepModeChoice,
    },
    errors::{ClientError, ClientResult},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProtocolKind {
    Rtmp,
    Rtsp,
    HttpFlv,
    Httpfmp4,
    HttpTs,
    UdpTs,
    RtpTs,
    Srt,
    Rist,
    Hls,
    Dash,
    Cmaf,
    Whip,
    Whep,
    MoqRawQuic,
    MoqWebTransport,
    Gb28181,
    Onvif,
}

impl ProtocolKind {
    pub fn accepts_scheme(self, scheme: &str) -> bool {
        match self {
            Self::Rtmp => matches!(scheme, "rtmp" | "rtmps"),
            Self::Rtsp => matches!(scheme, "rtsp" | "rtsps"),
            Self::HttpFlv | Self::Httpfmp4 => matches!(scheme, "http" | "https" | "ws" | "wss"),
            Self::HttpTs | Self::Hls | Self::Dash | Self::Cmaf | Self::Whip | Self::Whep => {
                matches!(scheme, "http" | "https")
            }
            Self::UdpTs => scheme == "udp",
            Self::RtpTs => scheme == "rtp",
            Self::Srt => scheme == "srt",
            Self::Rist => scheme == "rist",
            Self::MoqRawQuic => matches!(scheme, "moqt" | "moq" | "quic"),
            Self::MoqWebTransport => matches!(scheme, "https" | "wt"),
            Self::Gb28181 => scheme == "sip",
            Self::Onvif => matches!(scheme, "onvif" | "http" | "https"),
        }
    }

    pub const fn expected_schemes(self) -> &'static str {
        match self {
            Self::Rtmp => "rtmp:// or rtmps://",
            Self::Rtsp => "rtsp:// or rtsps://",
            Self::HttpFlv | Self::Httpfmp4 => "http://, https://, ws://, or wss://",
            Self::HttpTs | Self::Hls | Self::Dash | Self::Cmaf | Self::Whip | Self::Whep => {
                "http:// or https://"
            }
            Self::UdpTs => "udp://",
            Self::RtpTs => "rtp://",
            Self::Srt => "srt://",
            Self::Rist => "rist://",
            Self::MoqRawQuic => "moqt://, moq://, or quic://",
            Self::MoqWebTransport => "https:// or wt://",
            Self::Gb28181 => "sip://",
            Self::Onvif => "onvif://, http://, or https://",
        }
    }
}

impl From<ProtocolChoice> for ProtocolKind {
    fn from(value: ProtocolChoice) -> Self {
        match value {
            ProtocolChoice::Rtmp => Self::Rtmp,
            ProtocolChoice::Rtsp => Self::Rtsp,
            ProtocolChoice::Httpflv => Self::HttpFlv,
            ProtocolChoice::Httpfmp4 => Self::Httpfmp4,
            ProtocolChoice::Httpts => Self::HttpTs,
            ProtocolChoice::Udpts => Self::UdpTs,
            ProtocolChoice::Rtpts => Self::RtpTs,
            ProtocolChoice::Srt => Self::Srt,
            ProtocolChoice::Rist => Self::Rist,
            ProtocolChoice::Hls => Self::Hls,
            ProtocolChoice::Dash => Self::Dash,
            ProtocolChoice::Cmaf => Self::Cmaf,
            ProtocolChoice::Whip => Self::Whip,
            ProtocolChoice::Whep => Self::Whep,
            ProtocolChoice::MoqQuic => Self::MoqRawQuic,
            ProtocolChoice::MoqWt => Self::MoqWebTransport,
            ProtocolChoice::Gb28181 => Self::Gb28181,
            ProtocolChoice::Onvif => Self::Onvif,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Push,
    Pull,
}

pub fn validate_protocol_direction(
    kind: ProtocolKind,
    direction: Direction,
) -> ClientResult<ProtocolKind> {
    match (direction, kind) {
        (
            Direction::Push,
            ProtocolKind::HttpFlv
            | ProtocolKind::Httpfmp4
            | ProtocolKind::HttpTs
            | ProtocolKind::UdpTs
            | ProtocolKind::RtpTs
            | ProtocolKind::Hls
            | ProtocolKind::Dash
            | ProtocolKind::Whep
            | ProtocolKind::Onvif,
        ) => Err(ClientError::InvalidArgument(format!(
            "protocol {kind:?} is playback/egress-only and cannot be used for push target"
        ))),
        (Direction::Pull, ProtocolKind::Cmaf | ProtocolKind::Whip | ProtocolKind::Gb28181) => {
            Err(ClientError::InvalidArgument(format!(
                "protocol {kind:?} is ingest-only and cannot be used as pull source"
            )))
        }
        _ => Ok(kind),
    }
}

pub fn resolve_protocol(
    raw_url: &str,
    explicit: Option<ProtocolChoice>,
    direction: Direction,
) -> ClientResult<ProtocolKind> {
    resolve_kind(&Url::parse(raw_url)?, explicit.map(Into::into), direction)
}

fn resolve_kind(
    url: &Url,
    explicit: Option<ProtocolKind>,
    direction: Direction,
) -> ClientResult<ProtocolKind> {
    if let Some(choice) = explicit {
        let kind = validate_protocol_direction(choice, direction)?;
        if !kind.accepts_scheme(url.scheme()) {
            return Err(ClientError::InvalidArgument(format!(
                "protocol {kind:?} requires a {} URL",
                kind.expected_schemes()
            )));
        }
        return Ok(kind);
    }
    let resolved = match url.scheme() {
        "rtmp" | "rtmps" => ProtocolKind::Rtmp,
        "rtsp" | "rtsps" => ProtocolKind::Rtsp,
        "udp" => ProtocolKind::UdpTs,
        "rtp" => ProtocolKind::RtpTs,
        "srt" => ProtocolKind::Srt,
        "rist" => ProtocolKind::Rist,
        "moqt" | "moq" | "quic" => ProtocolKind::MoqRawQuic,
        "wt" => ProtocolKind::MoqWebTransport,
        "sip" => ProtocolKind::Gb28181,
        "onvif" => ProtocolKind::Onvif,
        "ws" | "wss" => {
            let path = url.path();
            if path.contains("/ws/v1/flv/") || path.ends_with(".flv") {
                ProtocolKind::HttpFlv
            } else if path.contains("/ws/v1/fmp4/")
                || path.contains("/fmp4/")
                || path.ends_with(".mp4")
            {
                ProtocolKind::Httpfmp4
            } else {
                return Err(ClientError::InvalidArgument(
                    "WebSocket URLs require an explicit protocol (--protocol / --in-protocol: httpflv or httpfmp4)".into(),
                ));
            }
        }
        "http" => {
            return match direction {
                Direction::Push => Err(ClientError::InvalidArgument(
                    "HTTP URLs require an explicit protocol (--protocol / --out-protocol: whip or cmaf)".into(),
                )),
                Direction::Pull => Err(ClientError::InvalidArgument(
                    "HTTP URLs require an explicit protocol (--protocol / --in-protocol: httpflv, httpfmp4, httpts, hls, dash, or whep)".into(),
                )),
            };
        }
        "https" => {
            return match direction {
                Direction::Push => Err(ClientError::InvalidArgument(
                    "HTTPS URLs require an explicit protocol (--protocol / --out-protocol: whip, cmaf, or moq-wt)".into(),
                )),
                Direction::Pull => Err(ClientError::InvalidArgument(
                    "HTTPS URLs require an explicit protocol (--protocol / --in-protocol: httpflv, httpfmp4, httpts, hls, dash, whep, or moq-wt)".into(),
                )),
            };
        }
        _ => {
            return Err(ClientError::InvalidArgument(
                "unsupported URL scheme".into(),
            ));
        }
    };
    validate_protocol_direction(resolved, direction)
}

/// A checked endpoint ready to move into the corresponding protocol driver.
/// The original wire spelling matters to MoQ, including before URL normalization.
#[derive(Clone)]
pub struct PreparedTarget {
    pub(crate) endpoint: Endpoint,
    pub(crate) display: String,
}

crate::cli::debug_options!(PreparedTarget, display);

#[derive(Clone)]
pub(crate) enum Endpoint {
    Rtmp(String),
    Rtsp(RtspTargetUrl),
    HttpFlv(Url),
    Httpfmp4(Url),
    HttpTs(Url),
    UdpTs(Url),
    RtpTs(Url),
    Srt(srt_proto::SrtTargetUrl),
    Rist(rist_proto::RistTargetUrl),
    Hls(Url),
    Dash(Url),
    Cmaf(Url),
    Whip(String),
    Whep(String),
    Moq(MoqTargetUrl),
    Gb28181(gb28181_client::Gb28181TargetUrl),
    Onvif(Url),
}

impl PreparedTarget {
    pub fn parse(
        raw: &str,
        explicit: Option<ProtocolKind>,
        direction: Direction,
    ) -> ClientResult<Self> {
        let normalized = if raw.starts_with("srt://") {
            srt_proto::normalize_srt_url(raw)
        } else if raw.starts_with("rist://") {
            rist_proto::normalize_rist_url(raw).1
        } else {
            raw.to_owned()
        };
        let url = Url::parse(&normalized)?;
        let protocol = resolve_kind(&url, explicit, direction)?;
        let display = redact_url_for_debug(&url);
        let endpoint = match protocol {
            ProtocolKind::Rtmp => Endpoint::Rtmp(raw.to_owned()),
            ProtocolKind::Rtsp => Endpoint::Rtsp(RtspTargetUrl::parse(raw)?),
            ProtocolKind::HttpFlv => Endpoint::HttpFlv(url),
            ProtocolKind::Httpfmp4 => Endpoint::Httpfmp4(url),
            ProtocolKind::HttpTs => Endpoint::HttpTs(url),
            ProtocolKind::UdpTs => Endpoint::UdpTs(url),
            ProtocolKind::RtpTs => Endpoint::RtpTs(url),
            ProtocolKind::Srt => Endpoint::Srt(srt_proto::SrtTargetUrl::parse(raw)?),
            ProtocolKind::Rist => Endpoint::Rist(rist_proto::RistTargetUrl::parse(raw)?),
            ProtocolKind::Hls => Endpoint::Hls(url),
            ProtocolKind::Dash => Endpoint::Dash(url),
            ProtocolKind::Cmaf => Endpoint::Cmaf(url),
            ProtocolKind::Whip => Endpoint::Whip(raw.to_owned()),
            ProtocolKind::Whep => Endpoint::Whep(raw.to_owned()),
            ProtocolKind::MoqRawQuic | ProtocolKind::MoqWebTransport => {
                Endpoint::Moq(MoqTargetUrl::parse(raw)?)
            }
            ProtocolKind::Gb28181 => {
                Endpoint::Gb28181(gb28181_client::Gb28181TargetUrl::parse(raw)?)
            }
            ProtocolKind::Onvif => Endpoint::Onvif(url),
        };
        Ok(Self { endpoint, display })
    }
}

pub fn build_client_auth(global: &GlobalOpts) -> ClientResult<Option<ClientAuth>> {
    if let Some(token) = &global.bearer {
        return Ok(Some(ClientAuth::Bearer {
            token: token.clone(),
        }));
    }
    if let Some(basic) = &global.basic {
        let (username, password) = basic.split_once(':').ok_or_else(|| {
            ClientError::InvalidArgument("--basic must be formatted as USER:PASS".into())
        })?;
        return Ok(Some(ClientAuth::UsernamePassword {
            username: username.to_owned(),
            password: password.to_owned(),
        }));
    }
    Ok(None)
}

pub fn parse_headers(raw_headers: &[String]) -> ClientResult<Vec<(String, String)>> {
    let mut out = Vec::with_capacity(raw_headers.len());
    for (index, item) in raw_headers.iter().enumerate() {
        let (k, v) = item.split_once(':').ok_or_else(|| {
            ClientError::InvalidArgument(format!(
                "invalid --header #{}: expected Key:Value",
                index + 1
            ))
        })?;
        let key = k.trim();
        if key.is_empty() {
            return Err(ClientError::InvalidArgument(format!(
                "invalid --header #{}: header name cannot be empty",
                index + 1
            )));
        }
        out.push((key.to_owned(), v.trim().to_owned()));
    }
    Ok(out)
}

pub fn load_root_cert_store(ca_cert: Option<&Path>) -> ClientResult<Arc<RootCertStore>> {
    let Some(path) = ca_cert else {
        return Ok(client_utils::tls::try_system_root_store()
            .map_err(client_utils::errors::ClientUtilsError::Network)?);
    };
    let mut roots = (*client_utils::tls::system_root_store_or_empty()).clone();
    let iter = CertificateDer::pem_file_iter(path)
        .ctx(ClientError::Certificate, |_| frame!("client.read_ca_cert"))?;
    let mut added = 0usize;
    for (index, item) in iter.enumerate() {
        let cert = item.ctx(ClientError::Certificate, |_| {
            frame!("client.parse_ca_cert", entry = index + 1)
        })?;
        roots.add(cert).ctx(ClientError::Certificate, |_| {
            frame!("client.add_ca_cert", entry = index + 1)
        })?;
        added += 1;
    }
    if added == 0 {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "CA certificate file contained no PEM certificates",
        ))
        .ctx(ClientError::Certificate, |_| {
            frame!("client.parse_ca_cert").with_reason(reason!("client.empty_ca_cert"))
        });
    }
    Ok(Arc::new(roots))
}

pub fn build_tls_config(global: &GlobalOpts) -> ClientResult<ClientTlsConfig> {
    if global.insecure {
        return Ok(ClientTlsConfig::insecure());
    }
    if global.ca_cert.is_none() {
        return Ok(ClientTlsConfig::default());
    }
    let roots = load_root_cert_store(global.ca_cert.as_deref())?;
    Ok(ClientTlsConfig::with_roots(roots))
}

pub fn build_http_config(global: &GlobalOpts) -> ClientResult<HttpClientConfig> {
    Ok(HttpClientConfig {
        connect_timeout: global.connect_timeout,
        auth: build_client_auth(global)?,
        tls: build_tls_config(global)?,
        ..Default::default()
    })
}

pub fn build_moq_cert_verification(
    global: &GlobalOpts,
    discovered_hashes: &[String],
) -> ClientResult<MoqCertVerification> {
    if global.insecure {
        return Ok(MoqCertVerification::SkipVerification);
    }
    let mut hashes: Vec<String> = Vec::new();
    let mut seen = HashSet::new();
    for h in global.cert_sha256.iter().chain(discovered_hashes.iter()) {
        let normalized = h.trim().to_ascii_lowercase();
        if !normalized.is_empty() && seen.insert(normalized.clone()) {
            hashes.push(normalized);
        }
    }
    if !hashes.is_empty() {
        return Ok(MoqCertVerification::PinnedSha256Hex(hashes));
    }
    if global.ca_cert.is_none() {
        return Ok(MoqCertVerification::SystemRoots);
    }
    let roots = load_root_cert_store(global.ca_cert.as_deref())?;
    Ok(MoqCertVerification::RootStore(roots))
}

pub fn parse_ice_servers(raw: &[String]) -> ClientResult<Vec<IceServerConfig>> {
    raw.iter()
        .enumerate()
        .map(|(index, entry)| {
            IceServerConfig::parse_entry(entry).map_err(|error| {
                let number = index + 1;
                let frame = frame!("client.ice_server", number).with_reason(error.diagnostic());
                ClientError::IceServer {
                    number,
                    source: ContextError::with_frame(error, frame),
                }
            })
        })
        .collect()
}

pub fn map_ice_policy(choice: IcePolicyChoice) -> IceTransportPolicy {
    match choice {
        IcePolicyChoice::UdpAndTcp => IceTransportPolicy::UdpAndTcp,
        IcePolicyChoice::UdpOnly => IceTransportPolicy::UdpOnly,
        IcePolicyChoice::TcpOnly => IceTransportPolicy::TcpOnly,
        IcePolicyChoice::RelayOnly => IceTransportPolicy::RelayOnly,
    }
}

pub fn map_whep_mode(choice: WhepModeChoice) -> WhepSignalingMode {
    match choice {
        WhepModeChoice::ClientOffer => WhepSignalingMode::ClientOffer,
        WhepModeChoice::ServerOffer => WhepSignalingMode::ServerOffer,
    }
}

pub fn map_rtsp_transport(
    choice: RtspTransportMode,
) -> rtsp_client::engine::RtspTransportPreference {
    match choice {
        RtspTransportMode::Tcp => rtsp_client::engine::RtspTransportPreference::TcpInterleaved,
        RtspTransportMode::Udp => rtsp_client::engine::RtspTransportPreference::UdpUnicast,
        RtspTransportMode::UdpFallbackTcp => {
            rtsp_client::engine::RtspTransportPreference::UdpWithTcpFallback
        }
        RtspTransportMode::UdpMulticast => {
            rtsp_client::engine::RtspTransportPreference::UdpMulticast
        }
    }
}

pub(crate) fn moq_underlay_and_report_kind(
    choice: MoqUnderlayChoice,
    target: &MoqTargetUrl,
    direction: Direction,
) -> (MoqUnderlayPreference, &'static str) {
    let preference = match choice {
        MoqUnderlayChoice::Quic => MoqUnderlayPreference::RawQuic,
        MoqUnderlayChoice::Webtransport => MoqUnderlayPreference::WebTransport,
        MoqUnderlayChoice::Auto => MoqUnderlayPreference::AutoUrl,
    };
    let kind = match (direction, preference.resolve(target.default_underlay())) {
        (Direction::Push, MoqUnderlayKind::RawQuic) => "moq-quic-push",
        (Direction::Push, MoqUnderlayKind::WebTransport) => "moq-wt-push",
        (Direction::Pull, MoqUnderlayKind::RawQuic) => "moq-quic",
        (Direction::Pull, MoqUnderlayKind::WebTransport) => "moq-wt",
    };
    (preference, kind)
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ProtocolEndpointInfo {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub port: u16,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct MoqEndpointInfo {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub port: u16,
    #[serde(default)]
    pub webtransport_path: String,
    #[serde(default)]
    pub cert_sha256_hashes: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct ServerInfo {
    #[serde(default)]
    pub version: String,
    #[serde(default)]
    pub http: ProtocolEndpointInfo,
    #[serde(default)]
    pub rtmp: ProtocolEndpointInfo,
    #[serde(default)]
    pub rtsp: ProtocolEndpointInfo,
    #[serde(default)]
    pub webrtc_udp: ProtocolEndpointInfo,
    #[serde(default)]
    pub moq: MoqEndpointInfo,
}

pub async fn http_get_json(
    url_str: &str,
    cfg: &HttpClientConfig,
) -> ClientResult<serde_json::Value> {
    get_json_for_status(&discovery_url(url_str)?, cfg, 200..=299).await
}

fn discovery_url(input: &str) -> ClientResult<Url> {
    Url::parse(input).ctx(ClientError::DiscoveryUrl, |_| {
        frame!("client.parse_discovery_url")
    })
}

pub(crate) async fn get_json_for_status(
    url: &Url,
    cfg: &HttpClientConfig,
    expected: std::ops::RangeInclusive<u16>,
) -> ClientResult<serde_json::Value> {
    const BODY_LIMIT: usize = 2 * 1024 * 1024;
    let client = HttpClient::<DefaultHttpBackend>::new(cfg.clone(), url)
        .ctx(ClientError::DiscoveryUrl, |e| {
            frame!("client.discovery_scope").with_reason(e.reason())
        })?;
    // Both matrix and MoQ discovery must finish within one setup budget,
    // including redirects and a peer that stops after sending the headers.
    let mut stage = "request";
    let body = tokio::time::timeout(cfg.connect_timeout, async {
        let (_, head, mut conn) = client
            .execute_with_tap(
                url,
                HttpMethod::Get,
                Vec::new(),
                bytes::Bytes::new(),
                Arc::new(std::sync::Mutex::new(NoopTap)),
            )
            .await
            .ctx(ClientError::DiscoveryRequest, |e| {
                frame!("client.discovery_request").with_reason(e.reason())
            })?;
        // Inspect a rejection body only for a probe explicitly expecting it.
        // A 404 in ordinary discovery still confirms removal immediately.
        if !expected.contains(&head.status) {
            return Err(ClientError::DiscoveryStatus {
                status: head.status,
            });
        }
        stage = "body";
        conn.collect_body(BODY_LIMIT)
            .await
            .ctx(ClientError::DiscoveryBody, |e| {
                frame!(
                    "client.discovery_body",
                    status = head.status,
                    limit = BODY_LIMIT
                )
                .with_reason(e.reason())
            })
    })
    .await
    .ctx(ClientError::DiscoveryTimeout, |_| {
        frame!(
            "client.discovery_timeout",
            stage,
            timeout_ms = u64::try_from(cfg.connect_timeout.as_millis()).unwrap_or(u64::MAX)
        )
        .with_reason(reason!("client.timeout"))
    })??;
    serde_json::from_slice(&body).ctx(ClientError::DiscoveryJson, |err| {
        frame!("client.decode_discovery", response_bytes = body.len()).with_reason(reason!(
            "client.invalid_json",
            line = err.line(),
            column = err.column()
        ))
    })
}

pub async fn fetch_server_info(
    base_or_endpoint: &str,
    cfg: &HttpClientConfig,
) -> ClientResult<ServerInfo> {
    const ENDPOINT: &str = "/rest/v1/server-info";
    let mut url = discovery_url(base_or_endpoint)?;
    // Retain the exact query (including repeated or signed parameters).
    // CredentialScope still validates the full URL before network access.
    let base = url.path().trim_end_matches('/');
    let path = if base.ends_with(ENDPOINT) {
        base.to_owned()
    } else {
        format!("{base}{ENDPOINT}")
    };
    url.set_path(&path);
    let val = get_json_for_status(&url, cfg, 200..=299).await?;
    serde_json::from_value(val).ctx(ClientError::DiscoveryJson, |_| {
        frame!("client.parse_server_info")
    })
}

pub async fn discover_moq_hashes(global: &GlobalOpts) -> ClientResult<Vec<String>> {
    let Some(endpoint) = &global.moq_server_info else {
        return Ok(Vec::new());
    };
    let cfg = build_http_config(global)?;
    let info = fetch_server_info(endpoint, &cfg).await?;
    Ok(info.moq.cert_sha256_hashes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prepared_targets_keep_driver_semantics_and_redact_their_debug_output() {
        for scheme in ["rtsp", "rtsps"] {
            let url = format!("{scheme}://viewer:PRIVATE@127.0.0.1/live/PRIVATE?sig=PRIVATE");
            let prepared = PreparedTarget::parse(&url, None, Direction::Pull).unwrap();
            assert!(!format!("{prepared:?}").contains("PRIVATE"));
            let Endpoint::Rtsp(target) = prepared.endpoint else {
                panic!("expected an RTSP endpoint");
            };
            assert_eq!(target, RtspTargetUrl::parse(&url).unwrap());
        }
        for (scheme, choice, transport, push, pull) in [
            (
                "moqt",
                MoqUnderlayChoice::Auto,
                MoqUnderlayKind::RawQuic,
                "moq-quic-push",
                "moq-quic",
            ),
            (
                "https",
                MoqUnderlayChoice::Auto,
                MoqUnderlayKind::WebTransport,
                "moq-wt-push",
                "moq-wt",
            ),
            (
                "wt",
                MoqUnderlayChoice::Quic,
                MoqUnderlayKind::RawQuic,
                "moq-quic-push",
                "moq-quic",
            ),
            (
                "quic",
                MoqUnderlayChoice::Webtransport,
                MoqUnderlayKind::WebTransport,
                "moq-wt-push",
                "moq-wt",
            ),
        ] {
            let url = format!("{scheme}://127.0.0.1/moq/live/PRIVATE");
            let explicit = (scheme == "https").then_some(ProtocolKind::MoqWebTransport);
            for (direction, expected) in [(Direction::Push, push), (Direction::Pull, pull)] {
                let prepared = PreparedTarget::parse(&url, explicit, direction).unwrap();
                assert!(!format!("{prepared:?}").contains("PRIVATE"));
                let Endpoint::Moq(target) = prepared.endpoint else {
                    panic!("expected a MoQ endpoint");
                };
                let (preference, kind) = moq_underlay_and_report_kind(choice, &target, direction);
                assert_eq!(preference.resolve(target.default_underlay()), transport);
                assert_eq!(kind, expected);
            }
        }
    }

    #[tokio::test]
    async fn invalid_endpoints_fail_before_discovery_files_and_sibling_outputs() {
        use std::net::TcpListener;

        use clap::Parser;
        use futures::FutureExt;
        use moq_client::errors::MoqClientError;
        use rtsp_client::errors::RtspClientError;

        use crate::cli::ClientCli;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let discovery = format!("http://{address}/?sig=PRIVATE");
        let sibling = format!("rtsp://{address}/live/sibling");
        let dir = tempfile::tempdir().unwrap();
        let tap = dir.path().join("capture.tap");
        let missing = dir.path().join("missing").join("capture.tap");
        let file = dir.path().join("recording.flv");
        std::fs::write(&file, b"previous recording").unwrap();
        let path = file.to_str().unwrap();
        let moq = "moqt://127.0.0.1:0/moq/live/PRIVATE";
        let rtsp = "rtsps://viewer:PRIVATE@127.0.0.1/live/demo#PRIVATE";
        let cases: &[(&[&str], ProtocolKind)] = &[
            (&["push", moq], ProtocolKind::MoqRawQuic),
            (&["pull", moq, "--output", path], ProtocolKind::MoqRawQuic),
            (
                &["pull", moq, "--moq-fetch", "standalone"],
                ProtocolKind::MoqRawQuic,
            ),
            (
                &[
                    "pull",
                    "wt://127.0.0.1/moq/PRIVATE",
                    "--request-keyframe-after",
                    "1s",
                ],
                ProtocolKind::MoqWebTransport,
            ),
            (
                &[
                    "push",
                    "https://127.0.0.1/moq/live/PRIVATE/../demo",
                    "--protocol",
                    "moq-wt",
                ],
                ProtocolKind::MoqWebTransport,
            ),
            (&["push", rtsp], ProtocolKind::Rtsp),
            (
                &["pull", "rtsp://viewer:PRIVATE@127.0.0.1:0/live/demo"],
                ProtocolKind::Rtsp,
            ),
            (
                &[
                    "pipe",
                    "-i",
                    "synthetic",
                    "-o",
                    &sibling,
                    "-o",
                    path,
                    "-o",
                    moq,
                ],
                ProtocolKind::MoqRawQuic,
            ),
            (
                &["pipe", "-i", rtsp, "-o", path, "-o", &sibling],
                ProtocolKind::Rtsp,
            ),
        ];
        for (args, kind) in cases {
            // A missing tap directory would fail if output preparation ran first.
            for (endpoint, output) in [(None, &missing), (Some(discovery.clone()), &tap)] {
                let mut cli = ClientCli::try_parse_from(
                    std::iter::once("yam_client").chain(args.iter().copied()),
                )
                .unwrap();
                cli.global.moq_server_info = endpoint;
                cli.global.tap_out = Some(output.clone());
                let error = crate::run(cli)
                    .now_or_never()
                    .expect("static target errors must return synchronously")
                    .unwrap_err();
                match kind {
                    ProtocolKind::Rtsp => {
                        assert!(matches!(
                            error,
                            ClientError::Rtsp(RtspClientError::InvalidUrl(_))
                        ));
                        assert_eq!(error.reason().code(), "rtsp.url");
                    }
                    _ => {
                        assert!(matches!(
                            error,
                            ClientError::Moq(MoqClientError::InvalidUrl(_))
                        ));
                        assert_eq!(error.reason().code(), "moq.invalid_url");
                    }
                }
                let diagnostic = format!("{error:?} {error} {}", error.public_message());
                assert!(!diagnostic.contains("PRIVATE"));
                assert!(!diagnostic.contains("://"));
                assert!(!output.exists());
                assert_eq!(std::fs::read(&file).unwrap(), b"previous recording");
            }
        }
        tokio::task::yield_now().await;
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[tokio::test]
    async fn discovery_appends_the_path_once_without_changing_the_signed_query() {
        use client_utils::http::serve_get_responses;
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/api%2F1", listener.local_addr().unwrap());
        let query = "?k=%2B%2F&k=test&sig=PRIVATE+/=";
        let path = format!("/api%2F1/rest/v1/server-info{query}");
        let reply = br#"{"moq":{"cert_sha256_hashes":["pin"]}}"#;
        let responses: &[(&str, &[u8])] = &[(&path, reply), (&path, reply)];
        let run = async {
            for suffix in ["///", "/rest/v1/server-info/"] {
                let global = GlobalOpts {
                    moq_server_info: Some(format!("{base}{suffix}{query}")),
                    ..Default::default()
                };
                assert_eq!(discover_moq_hashes(&global).await.unwrap(), ["pin"]);
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(4), async {
            tokio::join!(serve_get_responses(listener, responses), run);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn discovery_classifies_status_before_the_body_and_retains_stage_and_cause() {
        use std::time::Duration;
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt},
            net::TcpListener,
        };
        use yams_diagnostics::find_source;

        async fn failed_reply(reply: &[u8], stall: bool) -> ClientError {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let endpoint = format!("http://{}/?sig=PRIVATE", listener.local_addr().unwrap());
            let config = HttpClientConfig {
                connect_timeout: Duration::from_millis(500),
                ..Default::default()
            };
            let server = async {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = [0; 4096];
                let mut len = 0;
                while !request[..len].ends_with(b"\r\n\r\n") {
                    let read = socket.read(&mut request[len..]).await.unwrap();
                    assert!(read > 0);
                    len += read;
                }
                socket.write_all(reply).await.unwrap();
                // Keep the connection alive beyond the reply when requested.
                if stall { Some(socket) } else { None }
            };
            let (_, response) = tokio::time::timeout(Duration::from_secs(3), async {
                tokio::join!(server, fetch_server_info(&endpoint, &config))
            })
            .await
            .unwrap();
            let error = response.unwrap_err();
            assert!(!format!("{error:?} {}", error.public_message()).contains("PRIVATE"));
            error
        }

        let status = failed_reply(
            b"HTTP/1.1 404 PRIVATE\r\nContent-Length: 9999999\r\n\r\n",
            true,
        )
        .await;
        assert!(matches!(
            status,
            ClientError::DiscoveryStatus { status: 404 }
        ));
        let stalled = failed_reply(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\n{", true).await;
        assert!(matches!(stalled, ClientError::DiscoveryTimeout(_)));
        assert!(find_source::<tokio::time::error::Elapsed>(&stalled).is_some());
        let message = stalled.public_message();
        for field in ["client.timeout", "stage=body", "timeout_ms=500"] {
            assert!(message.contains(field), "{message}");
        }
        for (reply, operation) in [
            (&b"PRIVATE\r\n\r\n"[..], "client.discovery_request"),
            (
                &b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\n{"[..],
                "client.discovery_body",
            ),
        ] {
            let error = failed_reply(reply, false).await;
            assert!(find_source::<client_utils::errors::ClientUtilsError>(&error).is_some());
            let message = error.public_message();
            assert!(message.contains(operation), "{message}");
        }
        let invalid = failed_reply(
            b"HTTP/1.1 200 OK\r\nContent-Length: 7\r\n\r\nPRIVATE",
            false,
        )
        .await;
        assert!(matches!(invalid, ClientError::DiscoveryJson(_)));
        assert!(find_source::<serde_json::Error>(&invalid).is_some());
        let cfg = HttpClientConfig::default();
        for raw in [
            "http://PRIVATE:bad",
            "http://PRIVATE@localhost/",
            "http://localhost/#PRIVATE",
        ] {
            let err = fetch_server_info(raw, &cfg).await.unwrap_err();
            assert!(matches!(err, ClientError::DiscoveryUrl(_)));
            assert!(err.public_message().contains("client.invalid_url"));
            assert!(!format!("{err:?} {}", err.public_message()).contains("PRIVATE"));
        }
    }

    #[test]
    fn bad_options_identify_the_entry_without_printing_credentials() {
        for bad in ["PRIVATE_TOKEN", ": PRIVATE_HEADER"] {
            let err = parse_headers(&["Accept: */*".into(), bad.into()]).unwrap_err();
            assert!(!format!("{err:?} {err}").contains("PRIVATE_"));
            assert!(err.to_string().contains("--header #2"));
        }
        let err = parse_ice_servers(&["stun:localhost".into(), " ".into()]).unwrap_err();
        assert!(err.to_string().contains("--ice-server #2"));
        let err = parse_ice_servers(&[
            "stun:localhost".into(),
            "turn:user:PRIVATE_KEY@PRIVATE_HOST:bad".into(),
        ])
        .unwrap_err();
        assert!(matches!(err, ClientError::IceServer { number: 2, .. }));
        assert!(yams_diagnostics::find_source::<std::num::ParseIntError>(&err).is_some());
        let message = err.public_message();
        assert!(
            message.contains("--ice-server #2")
                && message.contains("ice.port")
                && message.contains("target.rs:"),
            "{message}"
        );
        assert!(!format!("{err} {err:?} {message}").contains("PRIVATE"));
    }

    #[test]
    fn resolves_protocols_from_schemes_and_explicit_flags() {
        // Non-HTTP schemes resolve uniquely without an explicit protocol flag.
        for (url, expected) in [
            ("rtmp://127.0.0.1:1935/live/s", ProtocolKind::Rtmp),
            ("rtmps://127.0.0.1:1936/live/s", ProtocolKind::Rtmp),
            ("rtsp://127.0.0.1:8554/live/s", ProtocolKind::Rtsp),
            ("rtsps://127.0.0.1:8555/live/s", ProtocolKind::Rtsp),
            ("moqt://127.0.0.1:4443/live/s", ProtocolKind::MoqRawQuic),
            ("moq://127.0.0.1:4443/live/s", ProtocolKind::MoqRawQuic),
            ("quic://127.0.0.1:4443/live/s", ProtocolKind::MoqRawQuic),
            (
                "wt://127.0.0.1:4443/moq/live/s",
                ProtocolKind::MoqWebTransport,
            ),
        ] {
            for direction in [Direction::Push, Direction::Pull] {
                assert_eq!(resolve_protocol(url, None, direction).unwrap(), expected);
            }
        }

        // All HTTP(S) URLs reject implicit inference without leaking secrets.
        for url in [
            "http://user:pass@127.0.0.1:8000/webrtc/v1/whep/live/whip?token=PRIVATE",
            "http://127.0.0.1:8000/live_stream/v1/live/PRIVATE.flv?flv=enhanced",
            "http://127.0.0.1:8000/fmp4/v1/live/PRIVATE.mp4",
            "http://127.0.0.1:8000/hls/v1/live/PRIVATE/master.m3u8",
            "http://127.0.0.1:8000/dash/v1/live/PRIVATE/manifest.mpd",
            "http://127.0.0.1:8000/cmaf/v1/live/PRIVATE",
            "http://127.0.0.1:8000/webrtc/v1/whip/live/PRIVATE",
            "https://127.0.0.1:4443/moq/live/PRIVATE?token=secret",
            "https://127.0.0.1:8443/PRIVATE.m3u8",
        ] {
            for direction in [Direction::Push, Direction::Pull] {
                let err = resolve_protocol(url, None, direction).unwrap_err();
                assert!(
                    matches!(err, ClientError::InvalidArgument(_)),
                    "{url}: {err}"
                );
                let rendered = format!("{err} {err:?} {}", err.public_message());
                for secret in ["PRIVATE", "pass", "token", "secret"] {
                    assert!(!rendered.contains(secret), "{url}: {rendered}");
                }
            }
        }

        // Issue #154 URL works strictly according to the explicit flag and direction.
        let whep_whip = "http://127.0.0.1:8000/webrtc/v1/whep/live/whip";
        assert_eq!(
            resolve_protocol(whep_whip, Some(ProtocolChoice::Whep), Direction::Pull).unwrap(),
            ProtocolKind::Whep
        );
        assert!(resolve_protocol(whep_whip, Some(ProtocolChoice::Whep), Direction::Push).is_err());

        // Explicit flags accept any matching HTTP(S) path regardless of colliding names.
        for (url, choice, direction, expected) in [
            (
                "http://127.0.0.1:8000/hls/whip/camera.mp4",
                ProtocolChoice::Httpflv,
                Direction::Pull,
                ProtocolKind::HttpFlv,
            ),
            (
                "https://127.0.0.1:8443/whep/live/stream.flv",
                ProtocolChoice::Httpfmp4,
                Direction::Pull,
                ProtocolKind::Httpfmp4,
            ),
            (
                "http://127.0.0.1:8000/cmaf/live/camera.mp4",
                ProtocolChoice::Hls,
                Direction::Pull,
                ProtocolKind::Hls,
            ),
            (
                "https://127.0.0.1:8443/hls/live/index.m3u8",
                ProtocolChoice::Dash,
                Direction::Pull,
                ProtocolKind::Dash,
            ),
            (
                "https://127.0.0.1:8443/custom",
                ProtocolChoice::Whip,
                Direction::Push,
                ProtocolKind::Whip,
            ),
            (
                "http://127.0.0.1:8000/fmp4/v1/live/s.mp4",
                ProtocolChoice::Cmaf,
                Direction::Push,
                ProtocolKind::Cmaf,
            ),
            (
                "https://127.0.0.1:4443/moq/live/s",
                ProtocolChoice::MoqWt,
                Direction::Pull,
                ProtocolKind::MoqWebTransport,
            ),
            (
                "https://127.0.0.1:4443/custom/whip",
                ProtocolChoice::MoqWt,
                Direction::Push,
                ProtocolKind::MoqWebTransport,
            ),
        ] {
            assert_eq!(
                resolve_protocol(url, Some(choice), direction).unwrap(),
                expected,
                "{url}"
            );
        }

        // Direction mismatches are rejected upfront.
        for choice in [
            ProtocolChoice::Httpflv,
            ProtocolChoice::Httpfmp4,
            ProtocolChoice::Hls,
            ProtocolChoice::Dash,
            ProtocolChoice::Whep,
        ] {
            assert!(
                resolve_protocol("https://127.0.0.1:8443/s", Some(choice), Direction::Push)
                    .is_err(),
                "{choice:?}"
            );
        }
        for choice in [ProtocolChoice::Cmaf, ProtocolChoice::Whip] {
            assert!(
                resolve_protocol("https://127.0.0.1:8443/s", Some(choice), Direction::Pull)
                    .is_err(),
                "{choice:?}"
            );
        }

        // Scheme mismatches and unknown schemes are rejected upfront without echoing secrets.
        for (url, choice, direction) in [
            (
                "http://127.0.0.1:4443/PRIVATE",
                Some(ProtocolChoice::MoqWt),
                Direction::Pull,
            ),
            (
                "http://127.0.0.1:1935/PRIVATE",
                Some(ProtocolChoice::Rtmp),
                Direction::Push,
            ),
            (
                "rtmp://127.0.0.1:1935/PRIVATE",
                Some(ProtocolChoice::Whip),
                Direction::Push,
            ),
            (
                "secret://user:pass@host/PRIVATE",
                Some(ProtocolChoice::Httpflv),
                Direction::Pull,
            ),
            ("secret://user:pass@host/PRIVATE", None, Direction::Pull),
        ] {
            let err = resolve_protocol(url, choice, direction).unwrap_err();
            assert!(
                matches!(err, ClientError::InvalidArgument(_)),
                "{url}: {err}"
            );
            let rendered = format!("{err} {err:?} {}", err.public_message());
            for secret in ["secret", "pass", "PRIVATE"] {
                assert!(!rendered.contains(secret), "{url}: {rendered}");
            }
        }
    }

    #[test]
    fn tls_and_moq_verification_default_to_system_roots_and_reject_empty_ca_pem() {
        let default_opts = GlobalOpts::default();
        let tls = build_tls_config(&default_opts).unwrap();
        assert!(matches!(
            tls.verification,
            client_utils::tls::TlsCertVerification::SystemRoots
        ));

        let moq = build_moq_cert_verification(&default_opts, &[]).unwrap();
        assert!(matches!(moq, MoqCertVerification::SystemRoots));

        let dir = tempfile::tempdir().unwrap();
        let empty_pem = dir.path().join("empty.pem");
        std::fs::write(&empty_pem, b"").unwrap();
        let err = build_tls_config(&GlobalOpts {
            ca_cert: Some(empty_pem),
            ..default_opts
        })
        .unwrap_err();
        assert!(matches!(err, ClientError::Certificate(_)), "{err:?}");
        assert!(err.public_message().contains("client.empty_ca_cert"));
    }
}
