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
