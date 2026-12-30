//! RTMP / RTMPS URL parsing into `(host, port, is_tls, tc_url, app, stream_target)`.

use std::fmt;

use url::Url;

use crate::errors::{RtmpClientError, RtmpClientResult};

pub const DEFAULT_RTMP_PORT: u16 = 1935;
pub const DEFAULT_RTMPS_PORT: u16 = 443;

#[derive(Clone, PartialEq, Eq)]
pub struct RtmpTargetUrl {
    pub is_tls: bool,
    pub host: String,
    pub port: u16,
    /// Full NetConnection `tcUrl` without credentials.
    pub tc_url: String,
    /// NetConnection `app` name (e.g. `live`).
    pub app: String,
    /// NetStream play/publish target name including optional stream query string (e.g. `test?token=123`).
    pub stream_target: String,
}

// The app and stream target can independently carry credentials.
impl fmt::Debug for RtmpTargetUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RtmpTargetUrl")
            .field("is_tls", &self.is_tls)
            .field("port", &self.port)
            .finish_non_exhaustive()
    }
}

/// A peer-suggested connection address, returned only to the reconnect caller.
#[derive(Clone)]
pub struct ReconnectTarget(Url);

impl ReconnectTarget {
    pub(crate) fn parse(raw: &str) -> Option<Self> {
        let mut url = Url::parse(raw).ok()?;
        if !matches!(url.scheme(), "rtmp" | "rtmps")
            || url.host_str().is_none()
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return None;
        }
        url.set_query(None);
        url.set_fragment(None);
        Some(Self(url))
    }

    pub fn as_url(&self) -> &Url {
        &self.0
    }
}

impl fmt::Debug for ReconnectTarget {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ReconnectTarget { .. }")
    }
}

impl RtmpTargetUrl {
    /// Parse a standard `rtmp://host[:port]/app/stream[?query]` or `rtmps://...` URL.
    pub fn parse(raw: &str) -> RtmpClientResult<Self> {
        let parsed =
            Url::parse(raw).map_err(|_| RtmpClientError::InvalidUrl("invalid URL syntax"))?;
        Self::from_url(&parsed)
    }

    pub fn from_url(url: &Url) -> RtmpClientResult<Self> {
        let is_tls = match url.scheme() {
            "rtmp" => false,
            "rtmps" => true,
            _ => return Err(RtmpClientError::InvalidUrl("expected rtmp or rtmps")),
        };
        if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
            return Err(RtmpClientError::InvalidUrl(
                "userinfo and fragments are not supported",
            ));
        }
        let host = client_utils::host::url_dial_host(url)
            .ok_or(RtmpClientError::InvalidUrl("URL missing host"))?
            .to_owned();
        let default_port = if is_tls {
            DEFAULT_RTMPS_PORT
        } else {
            DEFAULT_RTMP_PORT
        };
        let port = url.port().unwrap_or(default_port);

        let mut segments = url
            .path_segments()
            .ok_or(RtmpClientError::InvalidUrl("missing path"))?;
        let app = segments.next().unwrap_or_default().to_owned();
        let mut stream_target = segments.next().unwrap_or_default().to_owned();
        if app.is_empty() || stream_target.is_empty() || segments.next().is_some() {
            return Err(RtmpClientError::InvalidUrl("expected /<app>/<stream>"));
        }
        if let Some(q) = url.query() {
            stream_target.push('?');
            stream_target.push_str(q);
        }

        let scheme = url.scheme();
        let host_authority = &url[url::Position::BeforeHost..url::Position::AfterPort];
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
    fn ipv6_dial_host_and_tc_url_have_distinct_authorities() {
        for (raw, expected) in [
            ("rtmp://[::1]/live/feed", "rtmp://[::1]/live"),
            ("rtmps://[::1]:1443/live/feed", "rtmps://[::1]:1443/live"),
        ] {
            let target = RtmpTargetUrl::parse(raw).unwrap();
            assert_eq!(target.host, "::1");
            assert_eq!(target.tc_url, expected);
        }
    }

    #[test]
    fn ipv6_dial_address_is_unbracketed_but_tc_url_preserves_authority() {
        for (url, dial, port, tc_url) in [
            (
                "rtmp://[::1]:1935/live/cam?x=1",
                "::1",
                1935,
                "rtmp://[::1]:1935/live",
            ),
            (
                "rtmps://[2001:db8::1]/live/cam",
                "2001:db8::1",
                443,
                "rtmps://[2001:db8::1]/live",
            ),
        ] {
            let target = RtmpTargetUrl::parse(url).unwrap();
            assert_eq!(target.host, dial);
            assert_eq!(target.port, port);
            assert_eq!(target.tc_url, tc_url);
        }
    }

    #[test]
    fn parses_targets_without_copying_query_into_tc_url_or_diagnostics() {
        let t1 = RtmpTargetUrl::parse("rtmp://127.0.0.1:19350/live/camera_01?token=abc").unwrap();
        assert!(!t1.is_tls);
        assert_eq!(t1.host, "127.0.0.1");
        assert_eq!(t1.port, 19350);
        assert_eq!(t1.app, "live");
        assert_eq!(t1.tc_url, "rtmp://127.0.0.1:19350/live");
        assert_eq!(t1.stream_target, "camera_01?token=abc");

        assert!(!format!("{t1:?}").contains("abc"));
        let err = RtmpTargetUrl::parse("rtmp://host/live?token=PRIVATE").unwrap_err();
        assert!(!format!("{err:?} {err}").contains("PRIVATE"));
        assert!(RtmpTargetUrl::parse("rtmp://host/live/extra/stream").is_err());
        let reconnect = ReconnectTarget::parse("rtmp://host/live?token=PRIVATE").unwrap();
        assert_eq!(reconnect.as_url().as_str(), "rtmp://host/live");
        assert!(!format!("{reconnect:?}").contains("rtmp://"));

        let t2 = RtmpTargetUrl::parse("rtmps://ingest.example.com/org/stream_hd").unwrap();
        assert!(t2.is_tls);
        assert_eq!(t2.port, 443);
        assert_eq!(t2.app, "org");
        assert_eq!(t2.tc_url, "rtmps://ingest.example.com/org");
        assert_eq!(t2.stream_target, "stream_hd");
    }
}
