//! RTMP / RTMPS URL parsing into `(host, port, is_tls, tc_url, app, stream_target)`.

use url::Url;

use crate::errors::{RtmpClientError, RtmpClientResult};

pub const DEFAULT_RTMP_PORT: u16 = 1935;
pub const DEFAULT_RTMPS_PORT: u16 = 443;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RtmpTargetUrl {
    pub is_tls: bool,
    pub host: String,
    pub port: u16,
    /// Full NetConnection `tcUrl` (e.g. `rtmp://example.com:1935/live` or with connection query).
    pub tc_url: String,
    /// NetConnection `app` name (e.g. `live`).
    pub app: String,
    /// NetStream play/publish target name including optional stream query string (e.g. `test?token=123`).
    pub stream_target: String,
}

impl RtmpTargetUrl {
    /// Parse a standard `rtmp://host[:port]/app/stream[?query]` or `rtmps://...` URL.
    ///
    /// For multi-segment paths (`/a/b/stream`), the last non-empty path segment is treated as the
    /// `stream` name and leading segments form `app` (`a/b`), matching FFmpeg/librtmp conventions.
    /// Callers with custom layouts can override fields or use [`Self::with_explicit`].
    pub fn parse(raw: &str) -> RtmpClientResult<Self> {
        let parsed =
            Url::parse(raw).map_err(|e| RtmpClientError::InvalidUrl(format!("{raw}: {e}")))?;
        Self::from_url(&parsed)
    }

    pub fn from_url(url: &Url) -> RtmpClientResult<Self> {
        let is_tls = match url.scheme() {
            "rtmp" => false,
            "rtmps" => true,
            other => {
                return Err(RtmpClientError::InvalidUrl(format!(
                    "unsupported scheme '{other}' (expected rtmp or rtmps)"
                )));
            }
        };
        let host = url
            .host_str()
            .ok_or_else(|| RtmpClientError::InvalidUrl("URL missing host".to_owned()))?
            .to_owned();
        let default_port = if is_tls {
            DEFAULT_RTMPS_PORT
        } else {
            DEFAULT_RTMP_PORT
        };
        let port = url.port().unwrap_or(default_port);

        let segments: Vec<&str> = url
            .path()
            .trim_matches('/')
            .split('/')
            .filter(|s| !s.is_empty())
            .collect();
        if segments.len() < 2 {
            return Err(RtmpClientError::InvalidUrl(format!(
                "RTMP URL path '{}' must contain at least /<app>/<stream>",
                url.path()
            )));
        }

        let app = segments[..segments.len() - 1].join("/");
        let mut stream_target = segments[segments.len() - 1].to_owned();
        if let Some(q) = url.query()
            && !q.is_empty()
        {
            stream_target.push('?');
            stream_target.push_str(q);
        }

        let scheme = url.scheme();
        let host_authority = if url.port().is_some() || port != default_port {
            format!("{host}:{port}")
        } else {
            host.clone()
        };
        let tc_url = format!("{scheme}://{host_authority}/{app}");

        Ok(Self {
            is_tls,
            host,
            port,
            tc_url,
            app,
            stream_target,
        })
    }

    pub fn with_explicit(
        is_tls: bool,
        host: impl Into<String>,
        port: u16,
        tc_url: impl Into<String>,
        app: impl Into<String>,
        stream_target: impl Into<String>,
    ) -> Self {
        Self {
            is_tls,
            host: host.into(),
            port,
            tc_url: tc_url.into(),
            app: app.into(),
            stream_target: stream_target.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_rtmp_and_rtmps_urls_with_queries_and_multi_segment_apps() {
        let t1 = RtmpTargetUrl::parse("rtmp://127.0.0.1:19350/live/camera_01?token=abc").unwrap();
        assert!(!t1.is_tls);
        assert_eq!(t1.host, "127.0.0.1");
        assert_eq!(t1.port, 19350);
        assert_eq!(t1.app, "live");
        assert_eq!(t1.tc_url, "rtmp://127.0.0.1:19350/live");
        assert_eq!(t1.stream_target, "camera_01?token=abc");

        let t2 = RtmpTargetUrl::parse("rtmps://ingest.example.com/org/room1/stream_hd").unwrap();
        assert!(t2.is_tls);
        assert_eq!(t2.port, 443);
        assert_eq!(t2.app, "org/room1");
        assert_eq!(t2.tc_url, "rtmps://ingest.example.com/org/room1");
        assert_eq!(t2.stream_target, "stream_hd");
    }
}
