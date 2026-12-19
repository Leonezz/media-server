use std::fmt;

use tokio_util::bytes::Bytes;
use url::{Position, Url};

use crate::errors::{ClientUtilsError, ClientUtilsResult, HttpProtocolError};

/// The protocol suggested by an HTTP entry point. Child requests use the
/// manifest's resource role, never extension-based detection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpMediaRoute {
    Flv,
    Fmp4,
    /// A generic MP4/CMAF resource can be an upload or a download.
    Cmaf,
    Hls,
    Dash,
    Whip,
    Whep,
    MoqWebTransport,
}

impl HttpMediaRoute {
    pub fn from_url(url: &Url) -> Option<Self> {
        if !matches!(url.scheme(), "http" | "https") {
            return None;
        }
        let path = url.path().to_ascii_lowercase();
        let segments: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();

        // Step A: Structured YAMS route shapes take precedence regardless of
        // application/stream names or dots embedded in those names.
        if url.scheme() == "https" && matches!(segments.first(), Some(&"moq")) {
            return Some(Self::MoqWebTransport);
        }
        match segments.as_slice() {
            ["webrtc", "v1", "whip", ..] => return Some(Self::Whip),
            ["webrtc", "v1", "whep", ..] => return Some(Self::Whep),
            ["live_stream", "v1", _, _] => return Some(Self::Flv),
            ["fmp4", "v1", _, _] => return Some(Self::Fmp4),
            ["cmaf", "v1", _, _] => return Some(Self::Cmaf),
            _ => {}
        }

        // Step B: Concrete media file extension on the final segment wins over
        // directory names such as /hls/ or /dash/.
        if let Some(ext) = segments
            .last()
            .and_then(|seg| seg.rsplit_once('.'))
            .map(|(_, ext)| ext)
        {
            match ext {
                "flv" => return Some(Self::Flv),
                "m3u8" => return Some(Self::Hls),
                "mpd" => return Some(Self::Dash),
                "mp4" | "m4s" | "fmp4" | "cmfa" | "cmfv" | "cmfs" | "cmf" | "m4a" | "m4v"
                | "mov" => return Some(Self::Cmaf),
                _ => {}
            }
        }

        // Step C: Generic external routes match only when a single distinct
        // route keyword appears among the path segments.
        let mut matched: Option<Self> = None;
        for segment in &segments {
            let candidate = match *segment {
                "fmp4" => Self::Fmp4,
                "live_stream" => Self::Flv,
                "hls" => Self::Hls,
                "dash" => Self::Dash,
                "cmaf" => Self::Cmaf,
                "whip" => Self::Whip,
                "whep" => Self::Whep,
                _ => continue,
            };
            match matched {
                None => matched = Some(candidate),
                Some(prev) if prev == candidate => {}
                Some(_) => return None,
            }
        }
        matched
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HttpMethod {
    Get,
    Post,
    Patch,
    Delete,
    Head,
    Options,
    Put,
}

impl HttpMethod {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Patch => "PATCH",
            Self::Delete => "DELETE",
            Self::Head => "HEAD",
            Self::Options => "OPTIONS",
            Self::Put => "PUT",
        }
    }
}

impl fmt::Display for HttpMethod {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Parsed HTTP/HTTPS connection target and origin-form request path.
#[derive(Clone, PartialEq, Eq)]
pub struct HttpEndpoint {
    pub is_tls: bool,
    pub host: String,
    pub port: u16,
    pub host_header: String,
    pub path_and_query: String,
}

impl fmt::Debug for HttpEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpEndpoint")
            .field("is_tls", &self.is_tls)
            .field("port", &self.port)
            .finish_non_exhaustive()
    }
}

impl HttpEndpoint {
    pub fn from_url(url: &Url) -> ClientUtilsResult<Self> {
        let is_tls = match url.scheme() {
            "http" => false,
            "https" => true,
            other => {
                return Err(ClientUtilsError::InvalidUrl(format!(
                    "unsupported HTTP scheme '{other}'"
                )));
            }
        };
        let (host, host_for_header) = match url.host() {
            Some(url::Host::Domain(d)) if !d.is_empty() => (d.to_owned(), d.to_owned()),
            Some(url::Host::Ipv4(ip4)) => {
                let s = ip4.to_string();
                (s.clone(), s)
            }
            Some(url::Host::Ipv6(ip6)) => (ip6.to_string(), format!("[{ip6}]")),
            _ => return Err(ClientUtilsError::InvalidUrl("URL missing host".into())),
        };
        let default_port = if is_tls { 443 } else { 80 };
        let port = url.port().unwrap_or(default_port);
        let host_header = if port == default_port {
            host_for_header
        } else {
            format!("{host_for_header}:{port}")
        };
        let mut path_and_query = if url.path().is_empty() {
            "/".to_owned()
        } else {
            url.path().to_owned()
        };
        if let Some(q) = url.query() {
            path_and_query.push('?');
            path_and_query.push_str(q);
        }
        Ok(Self {
            is_tls,
            host,
            port,
            host_header,
            path_and_query,
        })
    }

    pub fn same_origin(&self, other: &Self) -> bool {
        self.is_tls == other.is_tls
            && self.port == other.port
            && self.host.eq_ignore_ascii_case(&other.host)
    }
}

#[derive(Clone)]
pub struct HttpRequest {
    pub method: HttpMethod,
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub body: Bytes,
}

impl fmt::Debug for HttpRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpRequest")
            .field("method", &self.method)
            .field("body_len", &self.body.len())
            .finish_non_exhaustive()
    }
}

impl HttpRequest {
    pub fn new(method: HttpMethod, target: impl Into<String>) -> Self {
        Self {
            method,
            target: target.into(),
            headers: Vec::new(),
            body: Bytes::new(),
        }
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    pub fn set_header(&mut self, name: &str, value: impl Into<String>) {
        self.headers.retain(|(k, _)| !k.eq_ignore_ascii_case(name));
        self.headers.push((name.to_owned(), value.into()));
    }

    pub fn has_header(&self, name: &str) -> bool {
        self.headers
            .iter()
            .any(|(k, _)| k.eq_ignore_ascii_case(name))
    }

    pub fn with_body(mut self, body: impl Into<Bytes>) -> Self {
        self.body = body.into();
        self
    }
}

/// Keep every response field, including obs-text. Silently dropping one
/// non-ASCII Location would turn an ambiguous target into an accepted one.
/// Raw capture is independent of this text projection.
pub(super) fn response_header_value(name: &str, raw: &[u8]) -> ClientUtilsResult<String> {
    if !raw.is_ascii()
        && ["Content-Length", "Transfer-Encoding", "Connection"]
            .iter()
            .any(|field| name.eq_ignore_ascii_case(field))
    {
        return Err(ClientUtilsError::HttpProtocol(
            "non-ASCII HTTP framing field".into(),
        ));
    }
    let value = raw.trim_ascii();
    Ok(match std::str::from_utf8(value) {
        Ok(text) => text.to_owned(),
        Err(_) => value.iter().copied().map(char::from).collect(),
    })
}

#[derive(Clone)]
pub struct HttpResponseHead {
    pub version: String,
    pub status: u16,
    pub reason: String,
    pub headers: Vec<(String, String)>,
}

impl fmt::Debug for HttpResponseHead {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpResponseHead")
            .field("status", &self.status)
            .finish_non_exhaustive()
    }
}

impl HttpResponseHead {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn header_values<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> {
        self.headers
            .iter()
            .filter(move |(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// A response must not offer competing redirect or resource targets.
    pub fn location(&self) -> ClientUtilsResult<Option<&str>> {
        let mut values = self.header_values("Location");
        let location = values.next();
        if values.next().is_some() {
            return Err(ClientUtilsError::HttpProtocol(
                HttpProtocolError::AmbiguousLocation,
            ));
        }
        Ok(location)
    }

    pub fn is_redirect(&self) -> bool {
        matches!(self.status, 301 | 302 | 303 | 307 | 308)
    }
}

/// Format a stream target for diagnostics without copying a stream key.
/// The path, query, fragment and user info may all carry credentials.
pub fn redact_url_for_debug(url: &Url) -> String {
    if !url.has_host() {
        return INVALID_STREAM_URL.to_owned();
    }
    format!(
        "{}://{}",
        url.scheme(),
        &url[Position::BeforeHost..Position::AfterPort]
    )
}

const INVALID_STREAM_URL: &str = "[invalid stream URL]";

/// Never reconstruct an authority by splitting malformed input on delimiters.
pub fn redact_url(raw: &str) -> String {
    match Url::parse(raw) {
        Ok(url) => redact_url_for_debug(&url),
        Err(_) => INVALID_STREAM_URL.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_route_distinguishes_entry_points_from_files_and_ignores_secrets() {
        use HttpMediaRoute::*;
        for (path, expected) in [
            ("/hls/live", Hls),
            ("/dash", Dash),
            ("/hls/v1/s/INIT.MP4", Cmaf),
            ("/dash/v1/s/seg_1.m4s", Cmaf),
            ("/dash/s.cmfs", Cmaf),
            ("/fmp4/v1/live/s.mp4", Fmp4),
            ("/cmaf/v1/live/s", Cmaf),
            ("/cmaf/live/index.m3u8", Hls),
            ("/hls/live/index.mpd", Dash),
            ("/live_stream/v1/hls/s.flv", Flv),
            ("/moq/live/s.mp4", MoqWebTransport),
            ("/webrtc/v1/whip/hls/s.mp4", Whip),
            ("/webrtc/v1/whep/dash/s", Whep),
        ] {
            let url = Url::parse(&format!("https://example.test{path}?name=a.flv#/dash/")).unwrap();
            assert_eq!(HttpMediaRoute::from_url(&url), Some(expected), "{path}");
        }
        for url in [
            "https://example.test/file?x=foo.mpd",
            "rtsp://host/hls/s.mp4",
            "http://example.test/whep/live/whip",
            "http://example.test/whip/live/whep",
            "http://example.test/hls/live/whip",
            "http://example.test/cmaf/live/hls",
        ] {
            assert_eq!(
                HttpMediaRoute::from_url(&Url::parse(url).unwrap()),
                None,
                "{url}"
            );
        }

        // Structured YAMS routes stay invariant under colliding app/stream
        // names, extensions, query parameters, fragments, and percent-encoding.
        for (path, expected) in [
            ("/webrtc/v1/whep/live/whip", Whep),
            ("/webrtc/v1/whep/whip/whep", Whep),
            ("/webrtc/v1/whep/hls/cmaf", Whep),
            ("/webrtc/v1/whep/live/camera.mp4", Whep),
            ("/webrtc/v1/whep/live/%77hip", Whep),
            ("/webrtc/v1/whep/live/a%2Fwhip", Whep),
            ("/webrtc/v1/whip/live/whep", Whip),
            ("/webrtc/v1/whip/whep/whip", Whip),
            ("/webrtc/v1/whip/hls/cmaf", Whip),
            ("/webrtc/v1/whip/live/camera.mp4", Whip),
            ("/webrtc/v1/whip/live/%77hep", Whip),
            ("/live_stream/v1/whep/whip", Flv),
            ("/fmp4/v1/whip/hls", Fmp4),
            ("/cmaf/v1/whep/dash", Cmaf),
            ("/vod/camera.mp4", Cmaf),
            ("/live/stream.flv", Flv),
            ("/live/index.m3u8", Hls),
            ("/live/manifest.mpd", Dash),
            ("/api/whep", Whep),
            ("/api/whip", Whip),
            ("/v1.mp4/whep", Whep),
        ] {
            let url =
                Url::parse(&format!("http://127.0.0.1:8000{path}?token=secret#/whip/")).unwrap();
            assert_eq!(HttpMediaRoute::from_url(&url), Some(expected), "{path}");
        }
    }

    #[test]
    fn debug_omits_raw_targets_headers_and_payloads() {
        let url = Url::parse("https://test.example/path?token=marker").unwrap();
        let endpoint = HttpEndpoint::from_url(&url).unwrap();
        let request = HttpRequest::new(HttpMethod::Post, url.as_str())
            .with_header("Authorization", "Bearer marker")
            .with_body("marker");
        let response = HttpResponseHead {
            version: "HTTP/1.1".into(),
            status: 401,
            reason: "marker".into(),
            headers: vec![("Location".into(), url.to_string())],
        };
        assert!(!format!("{endpoint:?} {request:?} {response:?}").contains("marker"));
    }

    #[test]
    fn diagnostics_keep_only_the_stream_endpoint() {
        for (raw, expected) in [
            (
                "https://user:s3cr3t@cdn.example.com:8443/PRIVATE_KEY/index.m3u8?sig=secret#frag",
                "https://cdn.example.com:8443",
            ),
            ("http://127.0.0.1:8000/PRIVATE_KEY", "http://127.0.0.1:8000"),
            (
                "rtsp://user:pass@[::1]:8554/private%2Ftoken",
                "rtsp://[::1]:8554",
            ),
            ("rtmp://example.test/live/PRIVATE", "rtmp://example.test"),
            ("moq://[::1]/PRIVATE_KEY", "moq://[::1]"),
            ("rtsp:PRIVATE", INVALID_STREAM_URL),
            ("https://user:password@[/stream", INVALID_STREAM_URL),
            ("PRIVATE", INVALID_STREAM_URL),
        ] {
            assert_eq!(redact_url(raw), expected);
            if let Ok(url) = Url::parse(raw) {
                assert_eq!(redact_url_for_debug(&url), expected);
            }
        }
    }

    #[test]
    fn test_ipv6_endpoint_strips_brackets_for_dial_and_tls_keeps_host_header() {
        let ep_http = HttpEndpoint::from_url(&Url::parse("http://[::1]:8080/live").unwrap())
            .expect("valid IPv6 HTTP URL");
        assert_eq!(ep_http.host, "::1");
        assert_eq!(ep_http.port, 8080);
        assert_eq!(ep_http.host_header, "[::1]:8080");
        assert_eq!(ep_http.path_and_query, "/live");

        let ep_https = HttpEndpoint::from_url(&Url::parse("https://[::1]/live?a=1").unwrap())
            .expect("valid IPv6 HTTPS URL");
        assert_eq!(ep_https.host, "::1");
        assert_eq!(ep_https.port, 443);
        assert_eq!(ep_https.host_header, "[::1]");
        assert_eq!(ep_https.path_and_query, "/live?a=1");
        assert!(rustls::pki_types::ServerName::try_from(ep_https.host).is_ok());
    }
}
