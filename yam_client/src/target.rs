use std::{collections::HashSet, path::Path, sync::Arc};

use client_utils::{
    auth::ClientAuth,
    http::{
        DefaultHttpBackend, HttpClient, HttpClientConfig, HttpClientConnection, HttpMediaRoute,
        HttpMethod,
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
    get_discovery_json(&discovery_url(url_str)?, cfg).await
}

fn discovery_url(input: &str) -> ClientResult<Url> {
    Url::parse(input).ctx(ClientError::DiscoveryUrl, |_| {
        frame!("client.parse_discovery_url")
    })
}

async fn get_discovery_json(url: &Url, cfg: &HttpClientConfig) -> ClientResult<serde_json::Value> {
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
        // In particular a 404 confirms stream removal. Do not let an error
        // body, which we never consume, obscure the final HTTP status.
        if !(200..300).contains(&head.status) {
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
    let val = get_discovery_json(&url, cfg).await?;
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

    #[test]
    fn route_detection_handles_colliding_names_encodings_and_ambiguity() {
        // Exact regression from issue #154.
        assert_eq!(
            detect_protocol(
                "http://127.0.0.1:8000/webrtc/v1/whep/live/whip",
                None,
                Direction::Pull
            )
            .unwrap(),
            ProtocolKind::Whep
        );

        for (url, direction, expected) in [
            // Structured WHIP / WHEP routes with colliding names and suffixes.
            (
                "http://127.0.0.1:8000/webrtc/v1/whep/whip/whip?token=SECRET#frag",
                Direction::Pull,
                ProtocolKind::Whep,
            ),
            (
                "http://127.0.0.1:8000/webrtc/v1/whep/hls/cmaf",
                Direction::Pull,
                ProtocolKind::Whep,
            ),
            (
                "http://127.0.0.1:8000/webrtc/v1/whep/live/camera.mp4",
                Direction::Pull,
                ProtocolKind::Whep,
            ),
            (
                "http://127.0.0.1:8000/webrtc/v1/whep/live/%77hip",
                Direction::Pull,
                ProtocolKind::Whep,
            ),
            (
                "http://127.0.0.1:8000/webrtc/v1/whep/live/a%2Fwhip",
                Direction::Pull,
                ProtocolKind::Whep,
            ),
            (
                "http://127.0.0.1:8000/webrtc/v1/whip/whep/whep?token=SECRET#frag",
                Direction::Push,
                ProtocolKind::Whip,
            ),
            (
                "http://127.0.0.1:8000/webrtc/v1/whip/hls/cmaf",
                Direction::Push,
                ProtocolKind::Whip,
            ),
            (
                "http://127.0.0.1:8000/webrtc/v1/whip/live/camera.mp4",
                Direction::Push,
                ProtocolKind::Whip,
            ),
            // Generic external media URLs.
            (
                "http://127.0.0.1:8000/vod/camera.mp4",
                Direction::Pull,
                ProtocolKind::Httpfmp4,
            ),
            (
                "http://127.0.0.1:8000/vod/camera.mp4",
                Direction::Push,
                ProtocolKind::Cmaf,
            ),
            (
                "http://127.0.0.1:8000/live/stream.flv",
                Direction::Pull,
                ProtocolKind::HttpFlv,
            ),
            (
                "http://127.0.0.1:8000/live/index.m3u8",
                Direction::Pull,
                ProtocolKind::Hls,
            ),
            (
                "http://127.0.0.1:8000/live/manifest.mpd",
                Direction::Pull,
                ProtocolKind::Dash,
            ),
            (
                "http://127.0.0.1:8000/api/whep",
                Direction::Pull,
                ProtocolKind::Whep,
            ),
            (
                "http://127.0.0.1:8000/api/whip",
                Direction::Push,
                ProtocolKind::Whip,
            ),
        ] {
            assert_eq!(
                detect_protocol(url, None, direction).unwrap(),
                expected,
                "{url}"
            );
        }

        // Ambiguous external routes require --protocol and never leak secrets.
        for (url, direction) in [
            (
                "http://user:PRIVATE@127.0.0.1:8000/whep/live/whip?token=PRIVATE",
                Direction::Pull,
            ),
            (
                "http://user:PRIVATE@127.0.0.1:8000/whip/live/whep?token=PRIVATE",
                Direction::Push,
            ),
            (
                "http://user:PRIVATE@127.0.0.1:8000/hls/live/whip?token=PRIVATE",
                Direction::Pull,
            ),
        ] {
            let err = detect_protocol(url, None, direction).unwrap_err();
            assert!(
                matches!(err, ClientError::InvalidArgument(_)),
                "{url}: {err:?}"
            );
            assert!(
                !format!("{err} {err:?}").contains("PRIVATE"),
                "error leaked secret for {url}"
            );
        }

        // Explicit overrides still work on ambiguous routes and honor direction checks.
        assert_eq!(
            detect_protocol(
                "http://127.0.0.1:8000/whep/live/whip",
                Some(ProtocolChoice::Whep),
                Direction::Pull
            )
            .unwrap(),
            ProtocolKind::Whep
        );
        assert!(
            detect_protocol(
                "http://127.0.0.1:8000/webrtc/v1/whep/live/whip",
                Some(ProtocolChoice::Whip),
                Direction::Pull
            )
            .is_err()
        );
        assert!(
            detect_protocol(
                "http://127.0.0.1:8000/webrtc/v1/whep/live/whip",
                None,
                Direction::Push
            )
            .is_err()
        );
    }
}
