//! ONVIF SOAP 1.2 HTTP client with WS-Security `UsernameToken`, same-origin SSRF checks,
//! Profile T -> Profile S fallback, PTZ control, and RTSP media pull delegation.

use std::{
    fmt,
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use bytes::Bytes;
use client_utils::{
    http::{
        HttpClient, HttpClientConfig, HttpClientConnection, HttpMethod, native::NativeHttp1Backend,
    },
    tap::NoopTap,
};
use onvif_formats::{
    DeviceInformation, MediaProfile, MediaProfileVersion, OnvifFormatError, OnvifService,
    SoapResponseBody, SoapResponseEnvelope, UsernameToken, body_continuous_move,
    body_get_device_information, body_get_profiles, body_get_services, body_get_stream_uri,
    body_goto_preset, body_ptz_stop, build_soap_request,
};
use rand::RngCore;
use rtsp_client::client::{RtspClient, RtspClientConfig};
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
    /// Explicitly allow `GetServices` XAddrs / `GetStreamUri` RTSP URLs pointing at a different host.
    /// Defaults to `false` to prevent SSRF and cross-origin credential leakage.
    pub allow_cross_host: bool,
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
            .field("allow_cross_host", &self.allow_cross_host)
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
            allow_cross_host: false,
        }
    }
}

#[derive(Clone)]
pub struct OnvifClient {
    cfg: OnvifClientConfig,
    http: HttpClient<NativeHttp1Backend>,
    media_t_url: Option<Url>,
    media_s_url: Option<Url>,
    ptz_url: Option<Url>,
}

impl OnvifClient {
    pub fn try_new(mut cfg: OnvifClientConfig) -> OnvifClientResult<Self> {
        if !matches!(cfg.device_url.scheme(), "http" | "https" | "onvif") {
            return Err(OnvifClientError::InvalidUrl(
                "expected http, https, or onvif scheme",
            ));
        }
        if cfg.device_url.scheme() == "onvif" {
            let _ = cfg.device_url.set_scheme("http");
        }
        if cfg.device_url.path().is_empty() || cfg.device_url.path() == "/" {
            cfg.device_url.set_path("/onvif/device_service");
        }
        // Extract optional URL userinfo into WS-Security fields and strip from request URLs.
        if cfg.username.is_none() && !cfg.device_url.username().is_empty() {
            cfg.username = Some(cfg.device_url.username().to_owned());
        }
        if cfg.password.is_none() {
            cfg.password = cfg.device_url.password().map(ToOwned::to_owned);
        }
        let _ = cfg.device_url.set_username("");
        let _ = cfg.device_url.set_password(None);

        let http_cfg = HttpClientConfig {
            connect_timeout: cfg.connect_timeout,
            max_redirects: 0, // Refuse redirects to prevent SSRF / credential forwarding.
            ..Default::default()
        };
        let http = HttpClient::new(http_cfg, &cfg.device_url)?;
        Ok(Self {
            cfg,
            http,
            media_t_url: None,
            media_s_url: None,
            ptz_url: None,
        })
    }

    pub fn validate_target_url(
        &self,
        candidate: &str,
        allowed_schemes: &[&str],
    ) -> OnvifClientResult<Url> {
        let url =
            Url::parse(candidate).map_err(|_| OnvifClientError::InvalidUrl("malformed URL"))?;
        if !allowed_schemes.contains(&url.scheme()) {
            return Err(OnvifClientError::CrossOriginRejected {
                detail: "unexpected URL scheme",
            });
        }
        if !self.cfg.allow_cross_host && url.host_str() != self.cfg.device_url.host_str() {
            return Err(OnvifClientError::CrossOriginRejected {
                detail: "host mismatch with configured ONVIF device",
            });
        }
        Ok(url)
    }

    fn make_security_token(&self) -> Option<UsernameToken> {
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
        let token = self.make_security_token();
        let payload = build_soap_request(token.as_ref(), body_xml)?;
        let headers = vec![
            (
                "Content-Type".to_owned(),
                "application/soap+xml; charset=utf-8".to_owned(),
            ),
            ("Connection".to_owned(), "close".to_owned()),
        ];
        let tap = Arc::new(Mutex::new(NoopTap));
        let (_, head, mut conn) = self
            .http
            .execute_with_tap(
                endpoint,
                HttpMethod::Post,
                headers,
                Bytes::from(payload),
                tap,
            )
            .await?;
        let raw = conn.collect_body(MAX_SOAP_RESPONSE_BYTES).await?;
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
        for svc in &services {
            let validated = self.validate_target_url(&svc.xaddr, &["http", "https"])?;
            if svc.namespace == MEDIA_VER20_NS {
                self.media_t_url = Some(validated);
            } else if svc.namespace == MEDIA_VER10_NS {
                self.media_s_url = Some(validated);
            } else if svc.namespace == PTZ_NS {
                self.ptz_url = Some(validated);
            }
        }
        Ok(services)
    }

    /// Queries Media Profile T (`tr2`) first and automatically falls back to Profile S (`trt`).
    pub async fn get_profiles(&mut self) -> OnvifClientResult<Vec<MediaProfile>> {
        if self.media_t_url.is_none() && self.media_s_url.is_none() {
            let _ = self.get_services().await;
        }
        if let Some(url) = self.media_t_url.clone()
            && let Ok(SoapResponseBody::Profiles(ps)) = self
                .call_soap(&url, body_get_profiles(MediaProfileVersion::ProfileT))
                .await
            && !ps.is_empty()
        {
            return Ok(ps);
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

    pub fn build_rtsp_client(&self, mut cfg: RtspClientConfig) -> RtspClient {
        cfg.connect_timeout = self.cfg.connect_timeout;
        RtspClient::new(cfg)
    }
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
