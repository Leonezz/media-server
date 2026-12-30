//! ONVIF SOAP 1.2 HTTP client with WS-Security `UsernameToken`, same-origin SSRF/downgrade checks,
//! atomic service validation, Profile T -> Profile S fallback, PTZ control, and RTSP media pull delegation.

use std::{
    fmt,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use bytes::Bytes;
use client_utils::{
    auth::ClientAuth,
    http::{
        DefaultHttpBackend, HttpClient, HttpClientBackend, HttpClientConfig, HttpClientConnection,
        HttpMethod,
    },
    sink::{ClientControl, FrameSink, PlaybackTracks},
    tap::{NoopTap, WireTap},
    tls::ClientTlsConfig,
};
use onvif_formats::{
    DeviceInformation, MediaProfile, MediaProfileVersion, OnvifFormatError, OnvifService,
    SoapResponseBody, SoapResponseEnvelope, UsernameToken, body_continuous_move,
    body_get_device_information, body_get_profiles, body_get_services, body_get_stream_uri,
    body_goto_preset, body_ptz_stop, build_soap_request,
};
use rand::RngCore;
use rtsp_client::client::{RtspClient, RtspClientConfig, RtspSessionReport};
use url::Url;

use crate::errors::{OnvifClientError, OnvifClientResult};

const MAX_SOAP_RESPONSE_BYTES: usize = 256 * 1024;
const MEDIA_VER20_NS: &str = "http://www.onvif.org/ver20/media/wsdl";
const MEDIA_VER10_NS: &str = "http://www.onvif.org/ver10/media/wsdl";
const PTZ_NS: &str = "http://www.onvif.org/ver20/ptz/wsdl";

#[derive(Clone)]
pub struct OnvifClientConfig {
    pub device_url: Url,
    pub username: Option<String>,
    pub password: Option<String>,
    pub connect_timeout: Duration,
    /// Absolute budget per SOAP call, including connect, challenge retry and the response body.
    pub soap_timeout: Duration,
    pub tls: ClientTlsConfig,
    /// Explicitly allow `GetServices` XAddrs / `GetStreamUri` RTSP URLs pointing at a different host.
    /// Defaults to `false` to prevent SSRF and cross-origin credential leakage.
    /// Even when `true`, WS-Security credentials are never forwarded to a different origin.
    pub allow_cross_host: bool,
    /// Explicitly allow `https://` ONVIF devices to return plaintext `rtsp://` media URLs.
    /// Defaults to `false` to prevent silent transport downgrade.
    pub allow_media_downgrade: bool,
}

impl fmt::Debug for OnvifClientConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("OnvifClientConfig")
            .field("device_host", &self.device_url.host_str())
            .field("device_port", &self.device_url.port_or_known_default())
            .field(
                "has_credentials",
                &(self.username.is_some() || self.password.is_some()),
            )
            .field("connect_timeout", &self.connect_timeout)
            .field("soap_timeout", &self.soap_timeout)
            .field("allow_cross_host", &self.allow_cross_host)
            .field("allow_media_downgrade", &self.allow_media_downgrade)
            .finish()
    }
}

impl OnvifClientConfig {
    pub fn new(device_url: Url) -> Self {
        Self {
            device_url,
            username: None,
            password: None,
            connect_timeout: Duration::from_secs(5),
            soap_timeout: Duration::from_secs(15),
            tls: ClientTlsConfig::default(),
            allow_cross_host: false,
            allow_media_downgrade: false,
        }
    }
}

#[derive(Clone)]
pub struct OnvifClient<B: HttpClientBackend = DefaultHttpBackend, T: WireTap = NoopTap> {
    cfg: OnvifClientConfig,
    http: HttpClient<B>,
    tap: Arc<Mutex<T>>,
    media_t_url: Option<Url>,
    media_s_url: Option<Url>,
    ptz_url: Option<Url>,
}

impl<B: HttpClientBackend> OnvifClient<B, NoopTap> {
    pub fn try_new(mut cfg: OnvifClientConfig) -> OnvifClientResult<Self> {
        if !matches!(cfg.device_url.scheme(), "http" | "https" | "onvif") {
            return Err(OnvifClientError::InvalidUrl(
                "expected http, https, or onvif scheme",
            ));
        }
        if cfg.device_url.scheme() == "onvif" {
            let Some(rest) = cfg.device_url.as_str().strip_prefix("onvif://") else {
                return Err(OnvifClientError::InvalidUrl("expected onvif:// URL"));
            };
            if rest.is_empty() || rest.starts_with('/') {
                return Err(OnvifClientError::InvalidUrl("invalid onvif:// URL"));
            }
            cfg.device_url = Url::parse(&format!("http://{rest}"))
                .map_err(|_| OnvifClientError::InvalidUrl("invalid onvif:// URL"))?;
        }
        if cfg.device_url.path().is_empty() || cfg.device_url.path() == "/" {
            cfg.device_url.set_path("/onvif/device_service");
        }
        // Extract optional URL userinfo into WS-Security fields and strip from request URLs.
        if cfg.username.is_none() && !cfg.device_url.username().is_empty() {
            cfg.username = Some(
                percent_decode_strict(cfg.device_url.username())
                    .map_err(OnvifClientError::InvalidUrl)?,
            );
        }
        if cfg.password.is_none()
            && let Some(raw_pass) = cfg.device_url.password()
        {
            cfg.password =
                Some(percent_decode_strict(raw_pass).map_err(OnvifClientError::InvalidUrl)?);
        }
        let _ = cfg.device_url.set_username("");
        let _ = cfg.device_url.set_password(None);

        media_core::delivery::validate_duration(cfg.soap_timeout)
            .map_err(|_| client_utils::errors::ClientUtilsError::InvalidTimeout)?;
        let http_cfg =
            HttpClientConfig {
                auth: cfg.username.as_ref().zip(cfg.password.as_ref()).map(
                    |(username, password)| ClientAuth::UsernamePassword {
                        username: username.clone(),
                        password: password.clone(),
                    },
                ),
                connect_timeout: cfg.connect_timeout,
                max_redirects: 0, // Refuse redirects to prevent SSRF / credential forwarding.
                tls: cfg.tls.clone(),
                ..Default::default()
            };
        let http = HttpClient::new(http_cfg, &cfg.device_url)?;
        Ok(Self {
            cfg,
            http,
            tap: Arc::new(Mutex::new(NoopTap)),
            media_t_url: None,
            media_s_url: None,
            ptz_url: None,
        })
    }
}

impl<B: HttpClientBackend, T: WireTap> OnvifClient<B, T> {
    pub fn with_tap<U: WireTap>(self, tap: U) -> OnvifClient<B, U> {
        OnvifClient {
            cfg: self.cfg,
            http: self.http,
            tap: Arc::new(Mutex::new(tap)),
            media_t_url: self.media_t_url,
            media_s_url: self.media_s_url,
            ptz_url: self.ptz_url,
        }
    }

    pub fn validate_target_url(
        &self,
        candidate: &str,
        allowed_schemes: &[&str],
    ) -> OnvifClientResult<Url> {
        let url =
            Url::parse(candidate).map_err(|_| OnvifClientError::InvalidUrl("malformed URL"))?;
        if !url.has_host()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
        {
            return Err(OnvifClientError::CrossOriginRejected {
                detail: "a host without userinfo or fragment is required",
            });
        }
        if !allowed_schemes.contains(&url.scheme()) {
            return Err(OnvifClientError::CrossOriginRejected {
                detail: "unexpected URL scheme",
            });
        }
        let is_soap_target =
            allowed_schemes.contains(&"http") || allowed_schemes.contains(&"https");
        if self.cfg.device_url.scheme() == "https" {
            if is_soap_target && url.scheme() != "https" {
                return Err(OnvifClientError::CrossOriginRejected {
                    detail: "HTTPS device cannot downgrade SOAP endpoint to HTTP",
                });
            }
            if allowed_schemes.contains(&"rtsps")
                && url.scheme() != "rtsps"
                && !self.cfg.allow_media_downgrade
            {
                return Err(OnvifClientError::CrossOriginRejected {
                    detail: "HTTPS device cannot downgrade media endpoint to plaintext RTSP",
                });
            }
        }
        if !self.cfg.allow_cross_host {
            if url.host_str() != self.cfg.device_url.host_str() {
                return Err(OnvifClientError::CrossOriginRejected {
                    detail: "host mismatch with configured ONVIF device",
                });
            }
            if is_soap_target
                && url.port_or_known_default() != self.cfg.device_url.port_or_known_default()
            {
                return Err(OnvifClientError::CrossOriginRejected {
                    detail: "SOAP port mismatch with configured ONVIF device",
                });
            }
        }
        Ok(url)
    }

    fn is_same_origin(&self, endpoint: &Url) -> bool {
        endpoint.scheme() == self.cfg.device_url.scheme()
            && endpoint.host_str() == self.cfg.device_url.host_str()
            && endpoint.port_or_known_default() == self.cfg.device_url.port_or_known_default()
    }

    fn make_security_token(&self, endpoint: &Url) -> Option<UsernameToken> {
        if !self.is_same_origin(endpoint) {
            return None;
        }
        let (Some(user), Some(pass)) = (&self.cfg.username, &self.cfg.password) else {
            return None;
        };
        let mut nonce = [0u8; 16];
        rand::rng().fill_bytes(&mut nonce);
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        let created = format_iso_utc(secs);
        Some(UsernameToken::new_digest(user, pass, &nonce, created))
    }

    async fn call_soap(
        &self,
        endpoint: &Url,
        body_xml: &str,
    ) -> OnvifClientResult<SoapResponseBody> {
        let deadline = tokio::time::Instant::now() + self.cfg.soap_timeout;
        let token = self.make_security_token(endpoint);
        let payload = build_soap_request(token.as_ref(), body_xml)?;
        let headers = vec![
            (
                "Content-Type".to_owned(),
                "application/soap+xml; charset=utf-8".to_owned(),
            ),
            ("Connection".to_owned(), "close".to_owned()),
        ];
        // A discovered XAddr may be explicitly allowed without inheriting the
        // device's credential scope. Redirects stay disabled in both cases.
        let anonymous;
        let http = if self.is_same_origin(endpoint) {
            &self.http
        } else {
            self.validate_target_url(endpoint.as_str(), &["http", "https"])?;
            anonymous = HttpClient::<B>::new(
                HttpClientConfig {
                    auth: None,
                    ..self.http.config().clone()
                },
                endpoint,
            )?;
            &anonymous
        };
        let (head, raw) = tokio::time::timeout_at(deadline, async {
            let (_, head, mut conn) = http
                .execute_with_tap(
                    endpoint,
                    HttpMethod::Post,
                    headers,
                    Bytes::from(payload),
                    Arc::clone(&self.tap),
                )
                .await?;
            let raw = conn.collect_body(MAX_SOAP_RESPONSE_BYTES).await?;
            Ok::<_, OnvifClientError>((head, raw))
        })
        .await
        .map_err(|_| OnvifClientError::Timeout)??;
        let text = std::str::from_utf8(&raw)
            .map_err(|_| OnvifFormatError::InvalidXml("SOAP response is not UTF-8"))?;
        if !(200..300).contains(&head.status) {
            // Surface structured SOAP 1.2 Fault when present.
            if let Err(err @ OnvifFormatError::SoapFault { .. }) = SoapResponseEnvelope::parse(text)
            {
                return Err(err.into());
            }
            return Err(OnvifClientError::HttpStatus {
                status: head.status,
            });
        }
        Ok(SoapResponseEnvelope::parse(text)?.body)
    }

    pub async fn get_device_information(&self) -> OnvifClientResult<DeviceInformation> {
        match self
            .call_soap(&self.cfg.device_url, body_get_device_information())
            .await?
        {
            SoapResponseBody::DeviceInformation(info) => Ok(info),
            _ => Err(OnvifClientError::UnexpectedResponse),
        }
    }

    pub async fn get_services(&mut self) -> OnvifClientResult<Vec<OnvifService>> {
        let services = match self
            .call_soap(&self.cfg.device_url, body_get_services())
            .await?
        {
            SoapResponseBody::Services(svcs) => svcs,
            _ => return Err(OnvifClientError::UnexpectedResponse),
        };
        // Validate every entry atomically before committing any endpoint URL to self.
        let mut next_media_t = None;
        let mut next_media_s = None;
        let mut next_ptz = None;
        for svc in &services {
            let validated = self.validate_target_url(&svc.xaddr, &["http", "https"])?;
            if svc.namespace == MEDIA_VER20_NS {
                next_media_t = Some(validated);
            } else if svc.namespace == MEDIA_VER10_NS {
                next_media_s = Some(validated);
            } else if svc.namespace == PTZ_NS {
                next_ptz = Some(validated);
            }
        }
        if let Some(url) = next_media_t {
            self.media_t_url = Some(url);
        }
        if let Some(url) = next_media_s {
            self.media_s_url = Some(url);
        }
        if let Some(url) = next_ptz {
            self.ptz_url = Some(url);
        }
        Ok(services)
    }

    /// Queries Media Profile T (`tr2`) first and automatically falls back to Profile S (`trt`)
    /// only when `GetServices` or Profile T reports an unsupported-action/namespace SOAP Fault
    /// (or returns an empty profile list). Auth, SSRF, HTTP, and timeout errors propagate immediately.
    pub async fn get_profiles(&mut self) -> OnvifClientResult<Vec<MediaProfile>> {
        if self.media_t_url.is_none() && self.media_s_url.is_none() {
            match self.get_services().await {
                Ok(_) => {}
                Err(err) if is_unsupported_soap_action(&err) => {}
                Err(err) => return Err(err),
            }
        }
        if let Some(url) = self.media_t_url.clone() {
            match self
                .call_soap(&url, body_get_profiles(MediaProfileVersion::ProfileT))
                .await
            {
                Ok(SoapResponseBody::Profiles(ps)) if !ps.is_empty() => return Ok(ps),
                Ok(SoapResponseBody::Profiles(_)) => {}
                Err(err) if is_unsupported_soap_action(&err) => {}
                Err(err) => return Err(err),
                _ => return Err(OnvifClientError::UnexpectedResponse),
            }
        }
        let s_url = self
            .media_s_url
            .clone()
            .unwrap_or_else(|| self.cfg.device_url.clone());
        match self
            .call_soap(&s_url, body_get_profiles(MediaProfileVersion::ProfileS))
            .await?
        {
            SoapResponseBody::Profiles(ps) => Ok(ps),
            _ => Err(OnvifClientError::UnexpectedResponse),
        }
    }

    pub async fn get_stream_uri(&self, profile: &MediaProfile) -> OnvifClientResult<Url> {
        let endpoint = match profile.version {
            MediaProfileVersion::ProfileT => self
                .media_t_url
                .as_ref()
                .or(self.media_s_url.as_ref())
                .unwrap_or(&self.cfg.device_url),
            MediaProfileVersion::ProfileS => {
                self.media_s_url.as_ref().unwrap_or(&self.cfg.device_url)
            }
        };
        let body = body_get_stream_uri(profile.version, &profile.token)?;
        let raw_uri = match self.call_soap(endpoint, &body).await? {
            SoapResponseBody::StreamUri(u) => u.uri,
            _ => return Err(OnvifClientError::UnexpectedResponse),
        };
        self.validate_target_url(&raw_uri, &["rtsp", "rtsps"])
    }

    pub async fn continuous_move(
        &self,
        profile_token: &str,
        pan_x: f32,
        tilt_y: f32,
        zoom_x: f32,
    ) -> OnvifClientResult<()> {
        let endpoint = self.ptz_url.as_ref().unwrap_or(&self.cfg.device_url);
        let body = body_continuous_move(profile_token, pan_x, tilt_y, zoom_x)?;
        let _ = self.call_soap(endpoint, &body).await?;
        Ok(())
    }

    pub async fn ptz_stop(
        &self,
        profile_token: &str,
        pan_tilt: bool,
        zoom: bool,
    ) -> OnvifClientResult<()> {
        let endpoint = self.ptz_url.as_ref().unwrap_or(&self.cfg.device_url);
        let body = body_ptz_stop(profile_token, pan_tilt, zoom)?;
        let _ = self.call_soap(endpoint, &body).await?;
        Ok(())
    }

    pub async fn goto_preset(
        &self,
        profile_token: &str,
        preset_token: &str,
    ) -> OnvifClientResult<()> {
        let endpoint = self.ptz_url.as_ref().unwrap_or(&self.cfg.device_url);
        let body = body_goto_preset(profile_token, preset_token)?;
        let _ = self.call_soap(endpoint, &body).await?;
        Ok(())
    }

    /// Resolve the first compatible profile's validated RTSP URI for `rtsp-client` media pull.
    pub async fn resolve_rtsp_uri(
        &mut self,
        profile_token: Option<&str>,
    ) -> OnvifClientResult<Url> {
        let profiles = self.get_profiles().await?;
        let chosen = match profile_token {
            Some(tok) => profiles
                .iter()
                .find(|p| p.token == tok)
                .ok_or(OnvifClientError::NoProfiles)?,
            None => profiles.first().ok_or(OnvifClientError::NoProfiles)?,
        };
        self.get_stream_uri(chosen).await
    }

    fn rtsp_config(
        &self,
        url: &Url,
        mut cfg: RtspClientConfig,
    ) -> OnvifClientResult<RtspClientConfig> {
        self.validate_target_url(url.as_str(), &["rtsp", "rtsps"])?;
        cfg.connect_timeout = self.cfg.connect_timeout;
        cfg.tls = self.cfg.tls.clone();
        let same_host = url
            .host_str()
            .zip(self.cfg.device_url.host_str())
            .is_some_and(|(media, device)| media.eq_ignore_ascii_case(device));
        let downgrade = self.cfg.device_url.scheme() == "https" && url.scheme() != "rtsps";
        if !same_host || downgrade {
            cfg.engine.auth = None;
        } else if cfg.engine.auth.is_none() {
            cfg.engine.auth = self.http.config().auth.clone();
        }
        Ok(cfg)
    }

    /// Keep credential selection and the dial bound to the same validated media URL.
    pub async fn pull_rtsp<S: FrameSink>(
        &self,
        url: &Url,
        cfg: RtspClientConfig,
        sink: &mut S,
        control: Option<&mut tokio::sync::mpsc::Receiver<ClientControl>>,
    ) -> OnvifClientResult<RtspSessionReport> {
        self.pull_rtsp_with_selection(url, cfg, sink, control, None)
            .await
    }

    /// Forward the negotiated tracks while keeping URL validation and
    /// credential scope on the same ONVIF media endpoint as the dial.
    pub async fn pull_rtsp_with_selection<S: FrameSink>(
        &self,
        url: &Url,
        cfg: RtspClientConfig,
        sink: &mut S,
        control: Option<&mut tokio::sync::mpsc::Receiver<ClientControl>>,
        selection: Option<tokio::sync::watch::Sender<Option<PlaybackTracks>>>,
    ) -> OnvifClientResult<RtspSessionReport> {
        let client = RtspClient::new(self.rtsp_config(url, cfg)?).with_tap(Arc::clone(&self.tap));
        let target = rtsp_client::url::RtspTargetUrl::parse(url.as_str())?;
        Ok(client
            .pull_target_with_selection(target, sink, control, selection)
            .await?)
    }
}

fn is_unsupported_soap_action(err: &OnvifClientError) -> bool {
    matches!(
        err,
        OnvifClientError::Format(OnvifFormatError::SoapFault { subcode, .. })
            if subcode.as_deref().is_some_and(|s| {
                let lower = s.to_ascii_lowercase();
                lower.contains("actionnotsupported")
                    || lower.contains("unknownaction")
                    || lower.contains("notimplemented")
                    || lower.contains("notsupported")
            })
    )
}

fn format_iso_utc(epoch_secs: u64) -> String {
    // Simple civil date conversion from UNIX epoch seconds (Howard Hinnant's algorithm).
    let days = (epoch_secs / 86_400) as i64 + 719_468;
    let era = if days >= 0 { days } else { days - 146_096 } / 146_097;
    let doe = (days - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    let sod = epoch_secs % 86_400;
    format!(
        "{year:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
        sod / 3600,
        (sod % 3600) / 60,
        sod % 60
    )
}

fn percent_decode_strict(input: &str) -> Result<String, &'static str> {
    if !input.as_bytes().contains(&b'%') {
        return Ok(input.to_owned());
    }
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'%' {
            if idx + 2 >= bytes.len() {
                return Err("invalid percent-encoding in URL credentials");
            }
            let hi =
                hex_digit(bytes[idx + 1]).ok_or("invalid percent-encoding in URL credentials")?;
            let lo =
                hex_digit(bytes[idx + 2]).ok_or("invalid percent-encoding in URL credentials")?;
            out.push((hi << 4) | lo);
            idx += 3;
        } else {
            out.push(bytes[idx]);
            idx += 1;
        }
    }
    String::from_utf8(out).map_err(|_| "invalid UTF-8 in URL credentials")
}

fn hex_digit(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_target_url_blocks_downgrade_userinfo_fragment_and_port_mismatch() {
        let mut cfg = OnvifClientConfig::new(
            Url::parse("https://cam.local:8443/onvif/device_service").unwrap(),
        );
        let client = OnvifClient::<DefaultHttpBackend>::try_new(cfg.clone()).unwrap();

        assert!(
            client
                .validate_target_url("https://cam.local:8443/onvif/media2", &["http", "https"])
                .is_ok()
        );
        assert!(
            client
                .validate_target_url("http://cam.local:8443/onvif/media2", &["http", "https"])
                .is_err()
        );
        assert!(
            client
                .validate_target_url("https://cam.local:9999/onvif/media2", &["http", "https"])
                .is_err()
        );
        assert!(
            client
                .validate_target_url(
                    "https://user:pass@cam.local:8443/onvif/media2",
                    &["http", "https"]
                )
                .is_err()
        );
        assert!(
            client
                .validate_target_url(
                    "https://cam.local:8443/onvif/media2#frag",
                    &["http", "https"]
                )
                .is_err()
        );
        assert!(
            client
                .validate_target_url("rtsp://cam.local:554/stream", &["rtsp", "rtsps"])
                .is_err()
        );
        assert!(
            client
                .validate_target_url("rtsps://cam.local:322/stream", &["rtsp", "rtsps"])
                .is_ok()
        );

        cfg.allow_media_downgrade = true;
        let downgraded = OnvifClient::<DefaultHttpBackend>::try_new(cfg.clone()).unwrap();
        assert!(
            downgraded
                .validate_target_url("rtsp://cam.local:554/stream", &["rtsp", "rtsps"])
                .is_ok()
        );

        // Cross-origin credentials must never be forwarded even with allow_cross_host = true.
        cfg.allow_cross_host = true;
        cfg.username = Some("admin".to_owned());
        cfg.password = Some("secret".to_owned());
        let cross = OnvifClient::<DefaultHttpBackend>::try_new(cfg).unwrap();
        assert!(
            cross
                .make_security_token(&Url::parse("https://other.local:8443/onvif/media2").unwrap())
                .is_none()
        );
        assert!(
            cross
                .make_security_token(&Url::parse("https://cam.local:8443/onvif/media2").unwrap())
                .is_some()
        );
    }

    async fn request(listener: &tokio::net::TcpListener) -> (tokio::net::TcpStream, String) {
        use tokio::io::AsyncReadExt;
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut bytes = Vec::new();
        loop {
            let mut buf = [0u8; 2048];
            let n = stream.read(&mut buf).await.unwrap();
            assert!(n > 0 && bytes.len() + n < 32 * 1024);
            bytes.extend_from_slice(&buf[..n]);
            let Some(pos) = bytes.windows(4).position(|w| w == b"\r\n\r\n") else {
                continue;
            };
            let head = std::str::from_utf8(&bytes[..pos]).unwrap();
            let len: usize = head
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse().unwrap())
                })
                .unwrap();
            if bytes.len() >= pos + 4 + len {
                return (stream, String::from_utf8(bytes).unwrap());
            }
        }
    }

    #[tokio::test]
    async fn soap_challenges_are_scoped_to_the_device_origin() {
        use tokio::{io::AsyncWriteExt, net::TcpListener};
        const CHALLENGE: &[u8] = b"HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Digest realm=\"camera\", nonce=\"n1\", qop=\"auth\"\r\nContent-Length: 0\r\n\r\n";
        let device = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let other = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let device_url = Url::parse(&format!(
            "http://user:pass@{}/device",
            device.local_addr().unwrap()
        ))
        .unwrap();
        let xaddr = Url::parse(&format!("http://{}/media", other.local_addr().unwrap())).unwrap();
        let mut cfg = OnvifClientConfig::new(device_url);
        cfg.allow_cross_host = true;
        let client = OnvifClient::<DefaultHttpBackend>::try_new(cfg).unwrap();
        let responder = async {
            let (mut first, req) = request(&device).await;
            assert!(req.contains("UsernameToken"));
            assert!(!req.to_ascii_lowercase().contains("\r\nauthorization:"));
            first.write_all(CHALLENGE).await.unwrap();
            drop(first);
            let (mut retry, req) = request(&device).await;
            assert!(
                req.to_ascii_lowercase()
                    .contains("\r\nauthorization: digest ")
            );
            assert!(req.contains("uri=\"/device\""));
            retry
                .write_all(
                    b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await
                .unwrap();
            let (mut foreign, req) = request(&other).await;
            assert!(!req.contains("UsernameToken"));
            assert!(!req.to_ascii_lowercase().contains("\r\nauthorization:"));
            foreign.write_all(CHALLENGE).await.unwrap();
        };
        let calls = async {
            assert!(matches!(
                client.get_device_information().await,
                Err(OnvifClientError::HttpStatus { status: 403 })
            ));
            assert!(matches!(
                client.call_soap(&xaddr, body_get_services()).await,
                Err(OnvifClientError::HttpStatus { status: 401 })
            ));
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(responder, calls);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn soap_deadline_includes_an_incomplete_body() {
        use tokio::io::AsyncWriteExt;
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!("http://{}/device", server.local_addr().unwrap())).unwrap();
        let mut cfg = OnvifClientConfig::new(url);
        cfg.soap_timeout = Duration::from_millis(400);
        let client = OnvifClient::<DefaultHttpBackend>::try_new(cfg).unwrap();
        let response = async {
            let (mut stream, _) = request(&server).await;
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 128\r\n\r\n<")
                .await
                .unwrap();
            stream
        };
        let (_stream, result) = tokio::join!(response, client.get_device_information());
        assert!(matches!(result, Err(OnvifClientError::Timeout)));
    }

    #[test]
    fn media_credentials_are_bound_to_the_validated_host_and_transport() {
        let mut cfg = OnvifClientConfig::new(Url::parse("https://user:pass@cam.local").unwrap());
        cfg.allow_cross_host = true;
        cfg.allow_media_downgrade = true;
        let client = OnvifClient::<DefaultHttpBackend>::try_new(cfg).unwrap();
        let auth = client
            .rtsp_config(
                &Url::parse("rtsps://cam.local:322/live").unwrap(),
                RtspClientConfig::default(),
            )
            .unwrap()
            .engine
            .auth;
        assert!(matches!(auth, Some(ClientAuth::UsernamePassword { .. })));
        for raw in ["rtsps://other.local/live", "rtsp://cam.local/live"] {
            let mut cfg = RtspClientConfig::default();
            cfg.engine.auth = Some(ClientAuth::Bearer {
                token: "private".into(),
            });
            assert!(
                client
                    .rtsp_config(&Url::parse(raw).unwrap(), cfg)
                    .unwrap()
                    .engine
                    .auth
                    .is_none()
            );
        }
    }

    #[test]
    fn onvif_scheme_normalizes_to_http_and_extracts_credentials() {
        let cfg =
            OnvifClientConfig::new(Url::parse("onvif://admin:secret@192.168.5.120:18090").unwrap());
        let client = OnvifClient::<DefaultHttpBackend>::try_new(cfg).unwrap();
        assert_eq!(
            client.cfg.device_url.as_str(),
            "http://192.168.5.120:18090/onvif/device_service"
        );
        assert_eq!(client.cfg.username.as_deref(), Some("admin"));
        assert_eq!(client.cfg.password.as_deref(), Some("secret"));

        // Percent-decoded credentials (%40, %3A, %20).
        let enc_cfg = OnvifClientConfig::new(
            Url::parse("onvif://user%40dom:p%3Ass%20word@192.168.5.120:18090").unwrap(),
        );
        let enc_client = OnvifClient::<DefaultHttpBackend>::try_new(enc_cfg).unwrap();
        assert_eq!(enc_client.cfg.username.as_deref(), Some("user@dom"));
        assert_eq!(enc_client.cfg.password.as_deref(), Some("p:ss word"));

        // Malformed onvif URLs without `//` or with empty host must fail cleanly without panicking.
        for bad in [
            "onvif:",
            "onvif:a",
            "onvif:/192.168.1.1",
            "onvif://",
            "onvif:///192.168.1.1",
            "onvif://admin%ZZ:pass@192.168.5.120:18090",
            "onvif://admin:bad%2@192.168.5.120:18090",
            "onvif://admin:bad%FF@192.168.5.120:18090",
        ] {
            if let Ok(url) = Url::parse(bad) {
                assert!(
                    OnvifClient::<DefaultHttpBackend>::try_new(OnvifClientConfig::new(url))
                        .is_err(),
                    "expected invalid URL rejection for {bad}"
                );
            }
        }
    }
}
