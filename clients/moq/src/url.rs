use moq_formats::primitives::TrackNamespace;
use moq_proto::underlay_engine::MoqUnderlayKind;
use url::{Host, Url};

use crate::errors::{MoqClientError, MoqClientResult};

/// Default UDP port for native Raw QUIC MOQT endpoints (`moqt://`, `moq://`, `quic://`).
pub const DEFAULT_MOQ_RAW_QUIC_PORT: u16 = 4443;

/// Default UDP port for WebTransport over HTTP/3 endpoints (`https://`, `wt://`).
pub const DEFAULT_MOQ_WEBTRANSPORT_PORT: u16 = 443;

/// Parsed target endpoint, SNI server name, HTTP/3 `:authority` & `:path`, default underlay,
/// and canonical YAMS [`TrackNamespace`] extracted from a MoQ URL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MoqTargetUrl {
    /// Clean host or IP literal without IPv6 brackets (suitable for DNS lookup and TLS 1.3 SNI).
    pub host: String,
    pub port: u16,
    /// HTTP/3 `:authority` / MOQT `SETUP` `Authority` (`host:port` or `[ipv6]:port`).
    pub authority: String,
    /// HTTP/3 `:path` / MOQT `SETUP` `Path` including any query string (`?token=...`).
    pub path_and_query: String,
    /// Canonical [`TrackNamespace`] derived from the URL path (`["yams", app, stream]`).
    pub namespace: TrackNamespace,
    /// Default underlay implied by the URL scheme (`https`/`wt` -> `WebTransport`, `moqt`/`moq`/`quic` -> `RawQuic`).
    pub default_underlay: MoqUnderlayKind,
}

impl MoqTargetUrl {
    pub fn parse(raw_url: &str) -> MoqClientResult<Self> {
        let parsed = Url::parse(raw_url)
            .map_err(|e| MoqClientError::InvalidUrl(format!("'{raw_url}': {e}")))?;

        let (default_underlay, default_port) = match parsed.scheme() {
            "https" | "wt" => (MoqUnderlayKind::WebTransport, DEFAULT_MOQ_WEBTRANSPORT_PORT),
            "moqt" | "moq" | "quic" => (MoqUnderlayKind::RawQuic, DEFAULT_MOQ_RAW_QUIC_PORT),
            other => {
                return Err(MoqClientError::InvalidUrl(format!(
                    "unsupported scheme '{other}' (expected https, wt, moqt, moq, or quic)"
                )));
            }
        };

        let port = parsed.port().unwrap_or(default_port);
        let (host, authority) = match parsed.host() {
            Some(Host::Domain(d)) if !d.is_empty() => (d.to_owned(), format!("{d}:{port}")),
            Some(Host::Ipv4(ip4)) => (ip4.to_string(), format!("{ip4}:{port}")),
            Some(Host::Ipv6(ip6)) => (ip6.to_string(), format!("[{ip6}]:{port}")),
            _ => {
                return Err(MoqClientError::InvalidUrl(format!(
                    "missing host in '{raw_url}'"
                )));
            }
        };

        let raw_path = if parsed.path().is_empty() {
            "/"
        } else {
            parsed.path()
        };
        let path_and_query = match parsed.query() {
            Some(q) if !q.is_empty() => format!("{raw_path}?{q}"),
            _ => raw_path.to_owned(),
        };

        let namespace = derive_namespace_from_path(raw_path)?;

        Ok(Self {
            host,
            port,
            authority,
            path_and_query,
            namespace,
            default_underlay,
        })
    }

    pub fn socket_lookup_target(&self) -> (&str, u16) {
        (self.host.as_str(), self.port)
    }
}

fn derive_namespace_from_path(path: &str) -> MoqClientResult<TrackNamespace> {
    let trimmed = path.trim_matches('/');
    if trimmed.is_empty() {
        return Ok(TrackNamespace::from_yams_stream("live", "default"));
    }
    let segments: Vec<&str> = trimmed.split('/').filter(|s| !s.is_empty()).collect();
    match segments.as_slice() {
        [_, app, stream] => Ok(TrackNamespace::from_yams_stream(app, stream)),
        [app, stream] => Ok(TrackNamespace::from_yams_stream(app, stream)),
        [stream] => Ok(TrackNamespace::from_yams_stream("live", stream)),
        many => TrackNamespace::new(many.iter().map(|s| (*s).to_owned()).collect())
            .map_err(|e| MoqClientError::InvalidUrl(format!("invalid namespace in path: {e}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_moq_urls_across_schemes_and_ipv6() {
        let wt = MoqTargetUrl::parse("https://127.0.0.1:4443/moq/live/cam01?token=sec").unwrap();
        assert_eq!(wt.default_underlay, MoqUnderlayKind::WebTransport);
        assert_eq!(wt.host, "127.0.0.1");
        assert_eq!(wt.port, 4443);
        assert_eq!(wt.authority, "127.0.0.1:4443");
        assert_eq!(wt.path_and_query, "/moq/live/cam01?token=sec");
        assert_eq!(
            wt.namespace,
            TrackNamespace::from_yams_stream("live", "cam01")
        );

        let raw = MoqTargetUrl::parse("moqt://[::1]/live/room9").unwrap();
        assert_eq!(raw.default_underlay, MoqUnderlayKind::RawQuic);
        assert_eq!(raw.host, "::1");
        assert_eq!(raw.port, DEFAULT_MOQ_RAW_QUIC_PORT);
        assert_eq!(raw.authority, "[::1]:4443");
        assert_eq!(raw.path_and_query, "/live/room9");
        assert_eq!(
            raw.namespace,
            TrackNamespace::from_yams_stream("live", "room9")
        );
    }
}
