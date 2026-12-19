use std::{collections::HashSet, path::Path, sync::Arc};

use client_utils::{
    auth::ClientAuth,
    http::{
        DefaultHttpBackend, HttpClient, HttpClientConfig, HttpClientConnection, HttpMediaRoute,
        HttpMethod, redact_url_for_debug,
    },
    tap::NoopTap,
    tls::ClientTlsConfig,
};
use moq_client::client::MoqUnderlayPreference;
use moq_proto::tls::MoqCertVerification;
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
    Hls,
    Dash,
    Cmaf,
    Whip,
    Whep,
    MoqRawQuic,
    MoqWebTransport,
}

impl From<ProtocolChoice> for ProtocolKind {
    fn from(value: ProtocolChoice) -> Self {
        match value {
            ProtocolChoice::Rtmp => Self::Rtmp,
            ProtocolChoice::Rtsp => Self::Rtsp,
            ProtocolChoice::Httpflv => Self::HttpFlv,
            ProtocolChoice::Httpfmp4 => Self::Httpfmp4,
            ProtocolChoice::Hls => Self::Hls,
            ProtocolChoice::Dash => Self::Dash,
            ProtocolChoice::Cmaf => Self::Cmaf,
            ProtocolChoice::Whip => Self::Whip,
            ProtocolChoice::Whep => Self::Whep,
            ProtocolChoice::MoqQuic => Self::MoqRawQuic,
            ProtocolChoice::MoqWt => Self::MoqWebTransport,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    Push,
    Pull,
}

/// Redact userinfo (`user:pass@`), query string (`?...`), and fragment (`#...`) from a URL string
/// for safe inclusion in CLI JSON/text reports and diagnostic error messages.
pub fn redact_url_str(raw: &str) -> String {
    if let Ok(parsed) = Url::parse(raw) {
        return redact_url_for_debug(&parsed);
    }
    let without_frag = raw.split('#').next().unwrap_or(raw);
    let (base, had_query) = match without_frag.split_once('?') {
        Some((b, _)) => (b, true),
        None => (without_frag, false),
    };
    let stripped = if let Some((scheme, rest)) = base.split_once("://") {
        let authority_end = rest.find('/').unwrap_or(rest.len());
        let authority = &rest[..authority_end];
        let tail = &rest[authority_end..];
        let host_port = authority.rsplit_once('@').map_or(authority, |(_, hp)| hp);
        format!("{scheme}://{host_port}{tail}")
    } else {
        base.to_owned()
    };
    if had_query {
        format!("{stripped}?[REDACTED]")
    } else {
        stripped
    }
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
            | ProtocolKind::Hls
            | ProtocolKind::Dash
            | ProtocolKind::Whep,
        ) => Err(ClientError::InvalidArgument(format!(
            "protocol {kind:?} is playback/egress-only and cannot be used for push target"
        ))),
        (Direction::Pull, ProtocolKind::Cmaf | ProtocolKind::Whip) => {
            Err(ClientError::InvalidArgument(format!(
                "protocol {kind:?} is ingest-only and cannot be used as pull source"
            )))
        }
        _ => Ok(kind),
    }
}

pub fn detect_protocol(
    raw_url: &str,
    override_kind: Option<ProtocolChoice>,
    direction: Direction,
) -> ClientResult<ProtocolKind> {
    if let Some(kind) = override_kind {
        return validate_protocol_direction(kind.into(), direction);
    }
    let url = Url::parse(raw_url)?;
    let detected = match url.scheme() {
        "rtmp" | "rtmps" => ProtocolKind::Rtmp,
        "rtsp" | "rtsps" => ProtocolKind::Rtsp,
        "moqt" | "moq" | "quic" => ProtocolKind::MoqRawQuic,
        "wt" => ProtocolKind::MoqWebTransport,
        "http" | "https" => match HttpMediaRoute::from_url(&url) {
            Some(HttpMediaRoute::Flv) => ProtocolKind::HttpFlv,
            Some(HttpMediaRoute::Fmp4) => ProtocolKind::Httpfmp4,
            Some(HttpMediaRoute::Cmaf) => match direction {
                Direction::Push => ProtocolKind::Cmaf,
                Direction::Pull => ProtocolKind::Httpfmp4,
            },
            Some(HttpMediaRoute::Hls) => ProtocolKind::Hls,
            Some(HttpMediaRoute::Dash) => ProtocolKind::Dash,
            Some(HttpMediaRoute::Whip) => ProtocolKind::Whip,
            Some(HttpMediaRoute::Whep) => ProtocolKind::Whep,
            Some(HttpMediaRoute::MoqWebTransport) => ProtocolKind::MoqWebTransport,
            None => {
                return match direction {
                    Direction::Push => Err(ClientError::InvalidArgument("cannot infer push protocol, pass --protocol whip, --protocol cmaf, or --protocol moq-wt".into())),
                    Direction::Pull => Err(ClientError::InvalidArgument("cannot infer pull protocol, pass --protocol httpflv, --protocol httpfmp4, --protocol hls, --protocol dash, --protocol whep, or --protocol moq-wt".into())),
                };
            }
        },
        _ => {
            return Err(ClientError::InvalidArgument(
                "unsupported URL scheme".into(),
            ));
        }
    };
    validate_protocol_direction(detected, direction)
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

fn native_root_certs() -> &'static [CertificateDer<'static>] {
    static NATIVE_CERTS: std::sync::OnceLock<Vec<CertificateDer<'static>>> =
        std::sync::OnceLock::new();
    NATIVE_CERTS.get_or_init(|| rustls_native_certs::load_native_certs().certs)
}

pub fn load_root_cert_store(ca_cert: Option<&Path>) -> ClientResult<Arc<RootCertStore>> {
    static DEFAULT_ROOT_STORE: std::sync::OnceLock<Arc<RootCertStore>> = std::sync::OnceLock::new();
    if ca_cert.is_none() {
        return Ok(DEFAULT_ROOT_STORE
            .get_or_init(|| {
                let mut roots = RootCertStore::empty();
                for cert in native_root_certs() {
                    let _ = roots.add(cert.clone());
                }
                Arc::new(roots)
            })
            .clone());
    }
    let mut roots = RootCertStore::empty();
    for cert in native_root_certs() {
        let _ = roots.add(cert.clone());
    }
    if let Some(path) = ca_cert {
        let iter = CertificateDer::pem_file_iter(path)
            .ctx(ClientError::Certificate, |_| frame!("client.read_ca_cert"))?;
        for (index, item) in iter.enumerate() {
            let cert = item.ctx(ClientError::Certificate, |_| {
                frame!("client.parse_ca_cert", entry = index + 1)
            })?;
            roots.add(cert).ctx(ClientError::Certificate, |_| {
                frame!("client.add_ca_cert", entry = index + 1)
            })?;
        }
    }
    Ok(Arc::new(roots))
}

pub fn build_tls_config(global: &GlobalOpts) -> ClientResult<ClientTlsConfig> {
    if global.insecure {
        return Ok(ClientTlsConfig::insecure());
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
    }
}

pub fn map_moq_underlay(
    choice: MoqUnderlayChoice,
    protocol: ProtocolKind,
) -> MoqUnderlayPreference {
    match choice {
        MoqUnderlayChoice::Quic => MoqUnderlayPreference::RawQuic,
        MoqUnderlayChoice::Webtransport => MoqUnderlayPreference::WebTransport,
        MoqUnderlayChoice::Auto => match protocol {
            ProtocolKind::MoqRawQuic => MoqUnderlayPreference::RawQuic,
            ProtocolKind::MoqWebTransport => MoqUnderlayPreference::WebTransport,
            _ => MoqUnderlayPreference::AutoUrl,
        },
    }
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
    let url = Url::parse(url_str)?;
    let client = HttpClient::<DefaultHttpBackend>::new(cfg.clone(), &url)?;
    let (_final_url, head, mut conn) = client
        .execute_with_tap(
            &url,
            HttpMethod::Get,
            Vec::new(),
            bytes::Bytes::new(),
            Arc::new(std::sync::Mutex::new(NoopTap)),
        )
        .await?;
    let body = conn.collect_body(2 * 1024 * 1024).await?;
    if head.status < 200 || head.status >= 300 {
        return Err(ClientError::DiscoveryStatus {
            status: head.status,
        });
    }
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
    let trimmed = base_or_endpoint.trim_end_matches('/');
    let url = if trimmed.ends_with("/rest/v1/server-info") {
        trimmed.to_owned()
    } else {
        format!("{trimmed}/rest/v1/server-info")
    };
    let val = http_get_json(&url, cfg).await?;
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
    fn detects_protocols_from_urls_and_overrides() {
        assert_eq!(
            detect_protocol("rtmp://127.0.0.1:1935/live/s", None, Direction::Push).unwrap(),
            ProtocolKind::Rtmp
        );
        assert_eq!(
            detect_protocol("rtsp://127.0.0.1:8554/live/s", None, Direction::Pull).unwrap(),
            ProtocolKind::Rtsp
        );
        assert_eq!(
            detect_protocol(
                "http://127.0.0.1:8000/live_stream/v1/live/s.flv?flv=enhanced",
                None,
                Direction::Pull
            )
            .unwrap(),
            ProtocolKind::HttpFlv
        );
        assert_eq!(
            detect_protocol(
                "http://127.0.0.1:8000/fmp4/v1/live/s.mp4",
                None,
                Direction::Pull
            )
            .unwrap(),
            ProtocolKind::Httpfmp4
        );
        assert_eq!(
            detect_protocol(
                "http://127.0.0.1:8000/hls/v1/live/s/master.m3u8",
                None,
                Direction::Pull
            )
            .unwrap(),
            ProtocolKind::Hls
        );
        assert_eq!(
            detect_protocol(
                "http://127.0.0.1:8000/dash/v1/live/s/manifest.mpd",
                None,
                Direction::Pull
            )
            .unwrap(),
            ProtocolKind::Dash
        );
        assert_eq!(
            detect_protocol(
                "http://127.0.0.1:8000/cmaf/v1/live/s",
                None,
                Direction::Push
            )
            .unwrap(),
            ProtocolKind::Cmaf
        );
        assert_eq!(
            detect_protocol(
                "http://127.0.0.1:8000/cmaf/live/index.m3u8",
                None,
                Direction::Pull
            )
            .unwrap(),
            ProtocolKind::Hls
        );
        assert_eq!(
            detect_protocol(
                "http://127.0.0.1:8000/cmaf/live/manifest.mpd",
                None,
                Direction::Pull
            )
            .unwrap(),
            ProtocolKind::Dash
        );
        assert_eq!(
            detect_protocol(
                "http://127.0.0.1:8000/cmaf/v1/live/s",
                None,
                Direction::Pull
            )
            .unwrap(),
            ProtocolKind::Httpfmp4
        );
        assert_eq!(
            detect_protocol(
                "http://127.0.0.1:8000/webrtc/v1/whip/live/s",
                None,
                Direction::Push
            )
            .unwrap(),
            ProtocolKind::Whip
        );
        assert_eq!(
            detect_protocol(
                "http://127.0.0.1:8000/webrtc/v1/whep/live/s",
                None,
                Direction::Pull
            )
            .unwrap(),
            ProtocolKind::Whep
        );
        assert_eq!(
            detect_protocol("moqt://127.0.0.1:4443/live/s", None, Direction::Push).unwrap(),
            ProtocolKind::MoqRawQuic
        );
        assert_eq!(
            detect_protocol("https://127.0.0.1:4443/moq/live/s", None, Direction::Pull).unwrap(),
            ProtocolKind::MoqWebTransport
        );
        assert_eq!(
            detect_protocol(
                "https://127.0.0.1:8443/custom",
                Some(ProtocolChoice::Whip),
                Direction::Push
            )
            .unwrap(),
            ProtocolKind::Whip
        );
        assert_eq!(
            detect_protocol("https://host/moq/live/s.mp4", None, Direction::Pull).unwrap(),
            ProtocolKind::MoqWebTransport
        );
        assert!(detect_protocol("http://host/fmp4/v1/live/s.mp4", None, Direction::Push).is_err());
        for ext in [".fmp4", ".cmfv", ".cmfa", ".cmfs", ".cmf"] {
            let u = format!("http://127.0.0.1:8000/stream{ext}");
            assert_eq!(
                detect_protocol(&u, None, Direction::Pull).unwrap(),
                ProtocolKind::Httpfmp4
            );
            assert_eq!(
                detect_protocol(&u, None, Direction::Push).unwrap(),
                ProtocolKind::Cmaf
            );
        }

        // Direction mismatches are rejected upfront!
        assert!(
            detect_protocol(
                "http://127.0.0.1:8000/hls/v1/live/s/master.m3u8",
                None,
                Direction::Push
            )
            .is_err()
        );
        assert!(
            detect_protocol(
                "http://127.0.0.1:8000/dash/v1/live/s/manifest.mpd",
                None,
                Direction::Push
            )
            .is_err()
        );
        assert!(
            detect_protocol(
                "http://127.0.0.1:8000/fmp4/v1/live/s.mp4",
                None,
                Direction::Push
            )
            .is_err()
        );
        assert!(
            detect_protocol(
                "http://127.0.0.1:8000/live_stream/v1/live/s.flv",
                None,
                Direction::Push
            )
            .is_err()
        );
        assert!(
            detect_protocol(
                "http://127.0.0.1:8000/webrtc/v1/whep/live/s",
                None,
                Direction::Push
            )
            .is_err()
        );
        assert!(
            detect_protocol(
                "http://127.0.0.1:8000/webrtc/v1/whip/live/s",
                None,
                Direction::Pull
            )
            .is_err()
        );
        assert!(
            detect_protocol(
                "http://127.0.0.1:8000/cmaf/v1/live/s",
                Some(ProtocolChoice::Cmaf),
                Direction::Pull
            )
            .is_err()
        );
    }
}
