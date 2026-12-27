//! RTSP / RTSPS target URL parsing and RFC 2326 §C.1.1 `a=control:` URI resolution.

use rtsp_formats::sdp_extension::control::RtspSDPControl;
use url::Url;

use crate::errors::{RtspClientError, RtspClientResult};

pub const DEFAULT_RTSP_PORT: u16 = 554;
pub const DEFAULT_RTSPS_PORT: u16 = 322;

#[derive(Clone, PartialEq, Eq)]
pub struct RtspTargetUrl {
    pub(crate) is_tls: bool,
    pub(crate) host: String,
    pub(crate) port: u16,
    /// Sanitized presentation URL (with userinfo stripped) sent in RTSP request lines.
    pub(crate) request_uri: Url,
    /// Optional `(username, password)` extracted from URL userinfo (`rtsp://user:pass@host/...`).
    pub(crate) url_credentials: Option<(String, String)>,
}

impl std::fmt::Debug for RtspTargetUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RtspTargetUrl")
            .field("is_tls", &self.is_tls)
            .field("port", &self.port)
            .finish_non_exhaustive()
    }
}

impl RtspTargetUrl {
    pub fn is_tls(&self) -> bool {
        self.is_tls
    }
    pub fn host(&self) -> &str {
        &self.host
    }
    pub fn port(&self) -> u16 {
        self.port
    }
    pub fn request_uri(&self) -> &Url {
        &self.request_uri
    }

    pub fn parse(raw: &str) -> RtspClientResult<Self> {
        let parsed = Url::parse(raw)?;
        let is_tls = match parsed.scheme() {
            "rtsp" => false,
            "rtsps" => true,
            _ => {
                return Err(RtspClientError::InvalidUrl(
                    "expected rtsp:// or rtsps://".into(),
                ));
            }
        };

        let host = parsed
            .host_str()
            .filter(|h| !h.is_empty())
            .map(|h| h.trim_start_matches('[').trim_end_matches(']'))
            .filter(|h| !h.is_empty())
            .ok_or_else(|| RtspClientError::InvalidUrl("missing host".into()))?
            .to_owned();
        let default_port = if is_tls {
            DEFAULT_RTSPS_PORT
        } else {
            DEFAULT_RTSP_PORT
        };
        let port = parsed.port().unwrap_or(default_port);
        if port == 0 || parsed.fragment().is_some() {
            return Err(RtspClientError::InvalidUrl(
                "invalid RTSP port or fragment".into(),
            ));
        }

        let url_credentials = if !parsed.username().is_empty() || parsed.password().is_some() {
            let user = percent_decode(parsed.username());
            let pass = parsed.password().map(percent_decode).unwrap_or_default();
            Some((user, pass))
        } else {
            None
        };

        let mut request_uri = parsed;
        request_uri
            .set_username("")
            .map_err(|()| RtspClientError::InvalidUrl("invalid authority".into()))?;
        request_uri
            .set_password(None)
            .map_err(|()| RtspClientError::InvalidUrl("invalid authority".into()))?;

        Ok(Self {
            is_tls,
            host,
            port,
            request_uri,
            url_credentials,
        })
    }
}

/// Resolve an SDP media or session `a=control:` attribute against the presentation base URL
/// (`Content-Base`, `Content-Location`, or original `DESCRIBE`/`ANNOUNCE` URI) following
/// RFC 2326 §C.1.1 and standard RTSP server (`FFmpeg` / `Live555` / `yam_server`) conventions.
pub fn resolve_rtsp_control_url(
    base_url: &Url,
    control: Option<&RtspSDPControl>,
) -> RtspClientResult<Url> {
    let mut sanitized_base = base_url.clone();
    let _ = sanitized_base.set_username("");
    let _ = sanitized_base.set_password(None);

    let Some(ctrl) = control else {
        return Ok(sanitized_base);
    };

    match ctrl {
        RtspSDPControl::Asterisk => Ok(sanitized_base),
        RtspSDPControl::Absolute(abs_url) => {
            let mut clean = abs_url.clone();
            let _ = clean.set_username("");
            let _ = clean.set_password(None);
            Ok(clean)
        }
        RtspSDPControl::Relative(rel_raw) => {
            let rel = rel_raw.trim();
            if rel.is_empty() || rel == "*" {
                return Ok(sanitized_base);
            }

            if let Some(query_only) = rel.strip_prefix('?') {
                let merged_query = match sanitized_base.query() {
                    Some(existing) if !existing.is_empty() => format!("{existing}&{query_only}"),
                    _ => query_only.to_owned(),
                };
                sanitized_base.set_query(Some(&merged_query));
                return Ok(sanitized_base);
            }

            let (rel_path, rel_query) = match rel.split_once('?') {
                Some((p, q)) => (p, Some(q)),
                None => (rel, None),
            };

            if rel_path.starts_with('/') {
                sanitized_base.set_path(rel_path);
            } else {
                let base_path = sanitized_base.path().trim_end_matches('/');
                let combined_path = if base_path.is_empty() {
                    format!("/{rel_path}")
                } else {
                    format!("{base_path}/{rel_path}")
                };
                sanitized_base.set_path(&combined_path);
            }

            if let Some(rq) = rel_query
                && !rq.is_empty()
            {
                let merged_query = match sanitized_base.query() {
                    Some(existing) if !existing.is_empty() => format!("{existing}&{rq}"),
                    _ => rq.to_owned(),
                };
                sanitized_base.set_query(Some(&merged_query));
            }

            Ok(sanitized_base)
        }
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut idx = 0;
    while idx < bytes.len() {
        if bytes[idx] == b'%'
            && idx + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[idx + 1]), hex_val(bytes[idx + 2]))
        {
            out.push((hi << 4) | lo);
            idx += 3;
            continue;
        }
        out.push(bytes[idx]);
        idx += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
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
    fn parse_rtsp_and_rtsps_urls_and_strip_userinfo() {
        let plain =
            RtspTargetUrl::parse("rtsp://alice:p%40ss@127.0.0.1:8554/live/cam1?token=xyz").unwrap();
        assert!(!plain.is_tls());
        for invalid in ["rtsp://host:0/live/cam", "rtsp://host/live/cam#private"] {
            assert!(matches!(
                RtspTargetUrl::parse(invalid),
                Err(RtspClientError::InvalidUrl(_))
            ));
        }
        for secret in ["alice", "p@ss", "xyz"] {
            assert!(!format!("{plain:?}").contains(secret));
        }
        let error = RtspTargetUrl::parse("https://never_log:password@localhost").unwrap_err();
        assert!(!format!("{error:?}").contains("never_log"));
        let error = RtspTargetUrl::parse("rtsp://PRIVATE:user@[invalid").unwrap_err();
        assert!(yams_diagnostics::find_source::<url::ParseError>(&error).is_some());
        assert!(!format!("{error} {error:?}").contains("PRIVATE"));
        assert_eq!(plain.host(), "127.0.0.1");
        assert_eq!(plain.port(), 8554);
        assert_eq!(
            plain.url_credentials,
            Some(("alice".to_owned(), "p@ss".to_owned()))
        );
        assert_eq!(
            plain.request_uri().as_str(),
            "rtsp://127.0.0.1:8554/live/cam1?token=xyz"
        );

        let tls = RtspTargetUrl::parse("rtsps://media.example.com/app/stream").unwrap();
        assert!(tls.is_tls);
        assert_eq!(tls.port, DEFAULT_RTSPS_PORT);
        assert!(tls.url_credentials.is_none());
    }

    #[test]
    fn resolve_control_urls_with_and_without_trailing_slash_and_queries() {
        let base_no_slash: Url = "rtsp://127.0.0.1:8554/live/cam1?token=sec".parse().unwrap();
        let base_slash: Url = "rtsp://127.0.0.1:8554/live/cam1/".parse().unwrap();

        let rel_ctrl: RtspSDPControl = "control=video".parse().unwrap();
        assert_eq!(
            resolve_rtsp_control_url(&base_no_slash, Some(&rel_ctrl))
                .unwrap()
                .as_str(),
            "rtsp://127.0.0.1:8554/live/cam1/control=video?token=sec"
        );
        assert_eq!(
            resolve_rtsp_control_url(&base_slash, Some(&rel_ctrl))
                .unwrap()
                .as_str(),
            "rtsp://127.0.0.1:8554/live/cam1/control=video"
        );

        let star_ctrl: RtspSDPControl = "*".parse().unwrap();
        assert_eq!(
            resolve_rtsp_control_url(&base_no_slash, Some(&star_ctrl))
                .unwrap()
                .as_str(),
            "rtsp://127.0.0.1:8554/live/cam1?token=sec"
        );

        let query_ctrl: RtspSDPControl = "?trackID=1".parse().unwrap();
        assert_eq!(
            resolve_rtsp_control_url(&base_no_slash, Some(&query_ctrl))
                .unwrap()
                .as_str(),
            "rtsp://127.0.0.1:8554/live/cam1?token=sec&trackID=1"
        );

        let abs_ctrl: RtspSDPControl = "rtsp://127.0.0.1:8554/live/cam1/trackID=0".parse().unwrap();
        assert_eq!(
            resolve_rtsp_control_url(&base_no_slash, Some(&abs_ctrl))
                .unwrap()
                .as_str(),
            "rtsp://127.0.0.1:8554/live/cam1/trackID=0"
        );
    }
}
