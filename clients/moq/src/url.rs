use moq_formats::primitives::TrackNamespace;
use moq_proto::underlay_engine::MoqUnderlayKind;
use percent_encoding::percent_decode_str;
use stream_types::validate_segment;
use url::{Host, Url};
use yams_diagnostics::{ResultExt, frame, reason};

use crate::errors::{MoqClientError, MoqClientResult};

/// Default UDP port for native Raw QUIC MOQT endpoints (`moqt://`, `moq://`, `quic://`).
pub const DEFAULT_MOQ_RAW_QUIC_PORT: u16 = 4443;

/// Default UDP port for WebTransport over HTTP/3 endpoints (`https://`, `wt://`).
pub const DEFAULT_MOQ_WEBTRANSPORT_PORT: u16 = 443;

/// Parsed target endpoint, SNI server name, HTTP/3 `:authority` & `:path`, default underlay,
/// and canonical YAMS [`TrackNamespace`] extracted from a MoQ URL.
#[derive(Clone, PartialEq, Eq)]
pub struct MoqTargetUrl {
    /// Clean host or IP literal without IPv6 brackets (suitable for DNS lookup and TLS 1.3 SNI).
    pub(crate) host: String,
    pub(crate) port: u16,
    /// HTTP/3 `:authority` / MOQT `SETUP` `Authority` (`host:port` or `[ipv6]:port`).
    pub(crate) authority: String,
    /// HTTP/3 or raw QUIC route, without the media target or credentials.
    pub(crate) transport_path: String,
    /// Canonical [`TrackNamespace`] derived from the URL path (`["yams", app, stream]`).
    pub(crate) namespace: TrackNamespace,
    /// Default underlay implied by the URL scheme (`https`/`wt` -> `WebTransport`, `moqt`/`moq`/`quic` -> `RawQuic`).
    pub(crate) default_underlay: MoqUnderlayKind,
}

impl std::fmt::Debug for MoqTargetUrl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MoqTargetUrl")
            .field("port", &self.port)
            .field("underlay", &self.default_underlay)
            .field("namespace_segments", &self.namespace.0.len())
            .finish_non_exhaustive()
    }
}

impl MoqTargetUrl {
    pub fn parse(raw_url: &str) -> MoqClientResult<Self> {
        let invalid = || {
            MoqClientError::InvalidUrl("expected /route/app/stream without credentials or query")
        };
        let parsed = Url::parse(raw_url).ctx(MoqClientError::ParseTarget, |_| {
            frame!("moq.url.parse").with_reason(reason!("moq.invalid_url"))
        })?;
        if parsed.query().is_some()
            || parsed.fragment().is_some()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || raw_url.contains(char::is_control)
            || raw_url.contains('\\')
        {
            return Err(invalid());
        }

        let (default_underlay, default_port) = match parsed.scheme() {
            "https" | "wt" => (MoqUnderlayKind::WebTransport, DEFAULT_MOQ_WEBTRANSPORT_PORT),
            "moqt" | "moq" | "quic" => (MoqUnderlayKind::RawQuic, DEFAULT_MOQ_RAW_QUIC_PORT),
            _ => {
                return Err(MoqClientError::InvalidUrl(
                    "expected https, wt, moqt, moq, or quic",
                ));
            }
        };

        let port = parsed.port().unwrap_or(default_port);
        if port == 0 {
            return Err(MoqClientError::InvalidUrl("expected a non-zero MoQ port"));
        }
        let (host, authority) = match parsed.host() {
            Some(Host::Domain(d)) if !d.is_empty() => (d.to_owned(), format!("{d}:{port}")),
            Some(Host::Ipv4(ip4)) => (ip4.to_string(), format!("{ip4}:{port}")),
            Some(Host::Ipv6(ip6)) => (ip6.to_string(), format!("[{ip6}]:{port}")),
            _ => return Err(invalid()),
        };

        // Parse before URL path normalization can remove dot segments. Only
        // the route goes into SETUP or CONNECT, the other two segments form
        // the native namespace sent on each media request.
        let (_, address) = raw_url.split_once("://").ok_or_else(invalid)?;
        let (_, path) = address.split_once('/').ok_or_else(invalid)?;
        let mut segments = path.split('/');
        let mut next = |part: &'static str| {
            let raw = segments.next().ok_or_else(invalid)?;
            if raw.as_bytes().iter().enumerate().any(|(i, &b)| {
                b == b'%'
                    && !raw
                        .as_bytes()
                        .get(i + 1..i + 3)
                        .is_some_and(|hex| hex.iter().all(u8::is_ascii_hexdigit))
            }) {
                return Err(invalid());
            }
            let name =
                percent_decode_str(raw)
                    .decode_utf8()
                    .ctx(MoqClientError::ParseTarget, |e| {
                        frame!("moq.url.decode", part, offset = e.valid_up_to())
                            .with_reason(reason!("moq.url_utf8"))
                    })?;
            validate_segment(&name).ctx(MoqClientError::ParseTarget, |_| {
                frame!("moq.url.validate", part).with_reason(reason!("moq.url_segment"))
            })?;
            Ok(name)
        };
        let route = next("route")?;
        let app = next("app")?;
        let stream = next("stream")?;
        if segments.next().is_some() {
            return Err(invalid());
        }
        let transport_path = format!("/{route}");
        let namespace = TrackNamespace::from_yams_stream(&app, &stream);

        Ok(Self {
            host,
            port,
            authority,
            transport_path,
            namespace,
            default_underlay,
        })
    }

    pub fn namespace(&self) -> &TrackNamespace {
        &self.namespace
    }

    pub fn default_underlay(&self) -> MoqUnderlayKind {
        self.default_underlay
    }

    pub fn socket_lookup_target(&self) -> (&str, u16) {
        (self.host.as_str(), self.port)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_moq_urls_across_schemes_and_ipv6() {
        let wt = MoqTargetUrl::parse("https://127.0.0.1:4443/moq/live/cam01").unwrap();
        assert_eq!(wt.default_underlay, MoqUnderlayKind::WebTransport);
        let debug = format!("{wt:?} {wt:#?}");
        assert!(!debug.contains("cam01") && !debug.contains("live"));
        assert!(debug.contains("WebTransport") && debug.contains("4443"));
        assert_eq!(wt.host, "127.0.0.1");
        assert_eq!(wt.port, 4443);
        assert_eq!(wt.authority, "127.0.0.1:4443");
        assert_eq!(wt.transport_path, "/moq");
        assert_eq!(
            wt.namespace,
            TrackNamespace::from_yams_stream("live", "cam01")
        );

        let raw = MoqTargetUrl::parse("moqt://[::1]/moq/live/room9").unwrap();
        assert_eq!(raw.default_underlay, MoqUnderlayKind::RawQuic);
        assert_eq!(raw.host, "::1");
        assert_eq!(raw.port, DEFAULT_MOQ_RAW_QUIC_PORT);
        assert_eq!(raw.authority, "[::1]:4443");
        assert_eq!(raw.transport_path, "/moq");
        assert_eq!(
            raw.namespace,
            TrackNamespace::from_yams_stream("live", "room9")
        );
    }

    #[test]
    fn url_errors_retain_coordinates_and_sources_without_the_target() {
        use yams_diagnostics::{DiagnosticReport, find_source};
        let syntax = MoqTargetUrl::parse("PRIVATE").unwrap_err();
        assert!(find_source::<url::ParseError>(&syntax).is_some());
        let encoding =
            MoqTargetUrl::parse("moqt://example.test/route/live/PRIVATE%ff").unwrap_err();
        assert_eq!(
            find_source::<std::str::Utf8Error>(&encoding)
                .unwrap()
                .valid_up_to(),
            7
        );
        let report = DiagnosticReport::capture(&encoding);
        assert_eq!(report.code(), "moq.url_utf8");
        assert!(report.to_string().contains("part=stream"));
        for error in [
            syntax,
            encoding,
            MoqTargetUrl::parse("private://example.test/a/b/c").unwrap_err(),
        ] {
            let text = format!("{error:?} {error} {}", DiagnosticReport::capture(&error));
            assert!(!text.to_ascii_lowercase().contains("private"), "{text}");
        }
    }

    #[test]
    fn media_target_is_explicit_and_never_sent_as_the_route() {
        let target =
            MoqTargetUrl::parse("https://example.test/live-route/live/%E5%BC%80%E6%92%AD").unwrap();
        assert_eq!(target.transport_path, "/live-route");
        assert_eq!(
            target.namespace,
            TrackNamespace::from_yams_stream("live", "开播")
        );
        for bad in [
            "https://example.test",
            "https://example.test/moq/one",
            "https://example.test/moq/live/a/b",
            "https://example.test/moq/live/%2F",
            "https://example.test/moq/live/%",
            "moqt://example.test:0/moq/live/name",
            "https://example.test:0/moq/live/name",
            "https://example.test/moq/../live/a",
            "https://example.test/moq/live/a?token=PRIVATE",
            "https://PRIVATE@example.test/moq/live/a",
            "https://example.test/moq/live/a#PRIVATE",
        ] {
            let err = MoqTargetUrl::parse(bad).unwrap_err();
            assert!(!format!("{err:?}").contains("PRIVATE"));
        }
    }
}
