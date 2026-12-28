//! Project URL authorities onto network endpoints without changing wire authorities.

/// Host for DNS, socket addresses and TLS. Keep URL authority brackets only on the wire.
pub fn url_dial_host(url: &url::Url) -> Option<&str> {
    let host = url.host_str().filter(|h| !h.is_empty())?;
    match url.host()? {
        url::Host::Ipv6(_) => host.strip_prefix('[')?.strip_suffix(']'),
        _ => Some(host),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn url_host_separates_socket_name_from_wire_authority() {
        for (raw, dial, authority) in [
            ("ws://[::1]:8080/live", "::1", "[::1]:8080"),
            ("wss://[::1]:443/live", "::1", "[::1]"),
            (
                "https://user:pw@[2001:db8::7]:8443/?q=secret",
                "2001:db8::7",
                "[2001:db8::7]:8443",
            ),
            ("http://127.0.0.1:80/", "127.0.0.1", "127.0.0.1"),
            (
                "rtsp://media.example:554/live",
                "media.example",
                "media.example:554",
            ),
        ] {
            let url = url::Url::parse(raw).unwrap();
            assert_eq!(url_dial_host(&url), Some(dial));
            assert_eq!(
                &url[url::Position::BeforeHost..url::Position::AfterPort],
                authority
            );
        }
        assert!(url_dial_host(&url::Url::parse("rtsp:/live/cam").unwrap()).is_none());
    }

    #[test]
    fn urls_keep_authorities_separate_from_socket_and_tls_hosts() {
        for (raw, expected) in [
            ("rtmp://[2001:db8::1]:1935/live/x", Some("2001:db8::1")),
            ("https://example.org:8443/a", Some("example.org")),
            ("ws://127.0.0.1:8080/", Some("127.0.0.1")),
            ("file:///tmp/x", None),
        ] {
            let url = url::Url::parse(raw).unwrap();
            assert_eq!(url_dial_host(&url), expected, "{raw}");
            assert_eq!(url.as_str(), raw);
        }
    }
}
