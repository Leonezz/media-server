//! Shared WebRTC ICE mode, ICE server configuration, and RFC 8288 / RFC 9725 `Link` header codecs.

use std::{net::Ipv6Addr, str::FromStr};

use serde::{Deserialize, Serialize};
use yams_diagnostics::{Diagnostic, Reason, reason};

/// ICE operating mode selectable globally or per-session.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum IceMode {
    #[default]
    Lite,
    Full,
}

impl IceMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Lite => "lite",
            Self::Full => "full",
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("expected ICE mode lite or full")]
pub struct InvalidIceMode;

impl FromStr for IceMode {
    type Err = InvalidIceMode;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "lite" | "ice-lite" => Ok(Self::Lite),
            "full" | "ice-full" => Ok(Self::Full),
            _ => Err(InvalidIceMode),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum IceServerError {
    #[error("empty ICE server entry")]
    Empty,
    #[error("expected a STUN or TURN scheme")]
    Scheme,
    #[error("invalid ICE host")]
    Host,
    #[error("malformed bracketed ICE address")]
    Brackets,
    #[error("invalid IPv6 address")]
    Ipv6(#[from] std::net::AddrParseError),
    #[error("invalid ICE port")]
    Port(#[from] std::num::ParseIntError),
    #[error("ICE port cannot be zero")]
    ZeroPort,
    #[error("unsupported ICE transport parameter")]
    Transport,
}

impl Diagnostic for IceServerError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Empty => reason!("ice.empty_server"),
            Self::Scheme => reason!("ice.scheme"),
            Self::Host => reason!("ice.host"),
            Self::Brackets => reason!("ice.brackets"),
            Self::Ipv6(_) => reason!("ice.ipv6"),
            Self::Port(_) => reason!("ice.port"),
            Self::ZeroPort => reason!("ice.zero_port"),
            Self::Transport => reason!("ice.transport"),
        })
    }
}

/// Wire transport implied by RFC 7064 (`stun:`/`stuns:`) and RFC 7065 (`turn:`/`turns:`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum IceWireTransport {
    Udp,
    Tcp,
    Tls,
    Dtls,
}

/// ICE server advertisement & Full-ICE gatherer entry (`stun:` or `turn:` URI).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IceServerConfig {
    pub url: String,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub credential: Option<String>,
    #[serde(default)]
    pub credential_type: Option<String>,
}

impl std::fmt::Debug for IceServerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("IceServerConfig").finish_non_exhaustive()
    }
}

impl IceServerConfig {
    pub fn stun(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            username: None,
            credential: None,
            credential_type: None,
        }
    }

    pub fn turn(
        url: impl Into<String>,
        username: impl Into<String>,
        credential: impl Into<String>,
    ) -> Self {
        Self {
            url: url.into(),
            username: Some(username.into()),
            credential: Some(credential.into()),
            credential_type: Some("password".to_owned()),
        }
    }

    /// Parse compact config token:
    /// - `stun:host:port`
    /// - `turn:user:pass@host:port` (normalized to `url = "turn:host:port"` + `username`/`credential`)
    /// - `turn:host:port`
    pub fn parse_entry(entry: &str) -> Result<Self, IceServerError> {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            return Err(IceServerError::Empty);
        }
        let config = if let Some((scheme, rest)) = trimmed.split_once(':')
            && (scheme.eq_ignore_ascii_case("turn") || scheme.eq_ignore_ascii_case("turns"))
            && let Some((userinfo, hostpart)) = rest.rsplit_once('@')
            && let Some((user, pass)) = userinfo.split_once(':')
        {
            Self::turn(
                format!("{}:{hostpart}", scheme.to_ascii_lowercase()),
                user,
                pass,
            )
        } else {
            Self::stun(trimmed)
        };
        config.host_port()?;
        config.wire_transport()?;
        Ok(config)
    }

    pub fn is_turn(&self) -> bool {
        let lower = self.url.to_ascii_lowercase();
        lower.starts_with("turn:") || lower.starts_with("turns:")
    }

    pub fn is_stun(&self) -> bool {
        let lower = self.url.to_ascii_lowercase();
        lower.starts_with("stun:") || lower.starts_with("stuns:")
    }

    pub fn is_tls(&self) -> bool {
        let lower = self.url.to_ascii_lowercase();
        lower.starts_with("stuns:") || lower.starts_with("turns:")
    }

    /// Resolve the RFC 7064 / RFC 7065 wire transport from the URI scheme and optional `?transport=`.
    pub fn wire_transport(&self) -> Result<IceWireTransport, IceServerError> {
        let (scheme, body) = self.url.split_once(':').ok_or(IceServerError::Scheme)?;
        let secure = if scheme.eq_ignore_ascii_case("stuns") || scheme.eq_ignore_ascii_case("turns")
        {
            true
        } else if scheme.eq_ignore_ascii_case("stun") || scheme.eq_ignore_ascii_case("turn") {
            false
        } else {
            return Err(IceServerError::Scheme);
        };
        let mut requested_udp = None;
        if let Some((_, query)) = body.split_once('?') {
            for pair in query.split('&') {
                if pair.is_empty() {
                    continue;
                }
                if let Some((k, v)) = pair.split_once('=')
                    && k.eq_ignore_ascii_case("transport")
                {
                    if v.eq_ignore_ascii_case("udp") {
                        requested_udp = Some(true);
                    } else if v.eq_ignore_ascii_case("tcp") {
                        requested_udp = Some(false);
                    } else {
                        return Err(IceServerError::Transport);
                    }
                }
            }
        }
        Ok(match (secure, requested_udp) {
            (false, Some(false)) => IceWireTransport::Tcp,
            (false, _) => IceWireTransport::Udp,
            (true, Some(true)) => IceWireTransport::Dtls,
            (true, _) => IceWireTransport::Tls,
        })
    }

    /// Parse the host and port without resolving names or changing the advertised URI.
    pub fn host_port(&self) -> Result<(&str, u16), IceServerError> {
        let (scheme, body) = self.url.split_once(':').ok_or(IceServerError::Scheme)?;
        let default_port =
            if scheme.eq_ignore_ascii_case("stuns") || scheme.eq_ignore_ascii_case("turns") {
                5349
            } else if scheme.eq_ignore_ascii_case("stun") || scheme.eq_ignore_ascii_case("turn") {
                3478
            } else {
                return Err(IceServerError::Scheme);
            };
        let authority = body
            .split_once('?')
            .map_or(body, |(host, _)| host)
            .trim_start_matches("//")
            .trim();
        let (host, port) = if let Some(ipv6) = authority.strip_prefix('[') {
            let (host, suffix) = ipv6.split_once(']').ok_or(IceServerError::Brackets)?;
            host.parse::<Ipv6Addr>()?;
            let port = if suffix.is_empty() {
                default_port
            } else {
                suffix
                    .strip_prefix(':')
                    .ok_or(IceServerError::Brackets)?
                    .parse()?
            };
            (host, port)
        } else if authority.parse::<Ipv6Addr>().is_ok() {
            (authority, default_port)
        } else if let Some((host, port)) = authority.split_once(':') {
            (host, port.parse()?)
        } else {
            (authority, default_port)
        };
        if host.is_empty()
            || host.contains(['/', '@', '#', '[', ']'])
            || host.contains(char::is_whitespace)
        {
            return Err(IceServerError::Host);
        }
        if port == 0 {
            return Err(IceServerError::ZeroPort);
        }
        Ok((host, port))
    }

    /// Format as an RFC 9725 §4.3 `Link` header value.
    pub fn to_link_header_value(&self) -> String {
        let mut out = format!("<{}>; rel=\"ice-server\"", self.url);
        if let Some(ref username) = self.username {
            out.push_str(&format!("; username=\"{}\"", escape_quoted(username)));
        }
        if let Some(ref credential) = self.credential {
            out.push_str(&format!("; credential=\"{}\"", escape_quoted(credential)));
            let cred_type = self.credential_type.as_deref().unwrap_or("password");
            out.push_str(&format!(
                "; credential-type=\"{}\"",
                escape_quoted(cred_type)
            ));
        } else if let Some(ref cred_type) = self.credential_type {
            out.push_str(&format!(
                "; credential-type=\"{}\"",
                escape_quoted(cred_type)
            ));
        }
        out
    }

    /// Parse all `rel="ice-server"` entries across one or more RFC 8288 / RFC 9725 `Link` header values.
    pub fn parse_from_link_headers<'a>(
        header_values: impl IntoIterator<Item = &'a str>,
    ) -> Vec<Self> {
        let mut servers = Vec::new();
        for raw_hdr in header_values {
            for link in split_rfc8288_links(raw_hdr) {
                let Some(parsed) = parse_single_link(link) else {
                    continue;
                };
                if !parsed.has_rel("ice-server") {
                    continue;
                }
                let mut cfg = Self {
                    url: parsed.uri,
                    username: None,
                    credential: None,
                    credential_type: None,
                };
                for (k, v) in parsed.params {
                    if k.eq_ignore_ascii_case("username") {
                        cfg.username = Some(v);
                    } else if k.eq_ignore_ascii_case("credential") {
                        cfg.credential = Some(v);
                    } else if k.eq_ignore_ascii_case("credential-type") {
                        cfg.credential_type = Some(v);
                    }
                }
                if !servers.contains(&cfg) {
                    servers.push(cfg);
                }
            }
        }
        servers
    }
}

/// Extract the first URI reference matching `target_rel` (case-insensitive) from RFC 8288 `Link` headers
/// (e.g. `rel="urn:ietf:params:whep:ext:core:layer"`).
pub fn find_link_uri_by_rel<'a>(
    header_values: impl IntoIterator<Item = &'a str>,
    target_rel: &str,
) -> Option<String> {
    for raw_hdr in header_values {
        for link in split_rfc8288_links(raw_hdr) {
            if let Some(parsed) = parse_single_link(link)
                && parsed.has_rel(target_rel)
            {
                return Some(parsed.uri);
            }
        }
    }
    None
}

struct ParsedLink {
    uri: String,
    params: Vec<(String, String)>,
}

impl ParsedLink {
    fn has_rel(&self, expected: &str) -> bool {
        self.params.iter().any(|(k, v)| {
            k.eq_ignore_ascii_case("rel")
                && v.split_whitespace()
                    .any(|tok| tok.eq_ignore_ascii_case(expected))
        })
    }
}

fn split_rfc8288_links(input: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = input.as_bytes();
    let mut start = 0usize;
    let mut in_angle = false;
    let mut in_quote = false;
    let mut idx = 0usize;

    while idx < bytes.len() {
        let b = bytes[idx];
        if in_quote {
            if b == b'\\' && idx + 1 < bytes.len() {
                idx += 2;
                continue;
            }
            if b == b'"' {
                in_quote = false;
            }
        } else if in_angle {
            if b == b'>' {
                in_angle = false;
            }
        } else {
            match b {
                b'<' => in_angle = true,
                b'"' => in_quote = true,
                b',' => {
                    let seg = input[start..idx].trim();
                    if !seg.is_empty() {
                        out.push(seg);
                    }
                    start = idx + 1;
                }
                _ => {}
            }
        }
        idx += 1;
    }
    let tail = input[start..].trim();
    if !tail.is_empty() {
        out.push(tail);
    }
    out
}

fn parse_single_link(segment: &str) -> Option<ParsedLink> {
    let trimmed = segment.trim();
    let open = trimmed.find('<')?;
    let after_open = &trimmed[open + 1..];
    let close = after_open.find('>')?;
    let uri = after_open[..close].trim().to_owned();
    if uri.is_empty() {
        return None;
    }

    let rest = &after_open[close + 1..];
    let mut params = Vec::new();
    for raw_param in split_semicolon_params(rest) {
        let raw_param = raw_param.trim();
        if raw_param.is_empty() {
            continue;
        }
        let (k, v) = match raw_param.split_once('=') {
            Some((k, v)) => (k.trim().to_owned(), unquote(v.trim())),
            None => (raw_param.to_owned(), String::new()),
        };
        if !k.is_empty() {
            params.push((k, v));
        }
    }

    Some(ParsedLink { uri, params })
}

fn split_semicolon_params(input: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = input.as_bytes();
    let mut start = 0usize;
    let mut in_quote = false;
    let mut idx = 0usize;

    while idx < bytes.len() {
        let b = bytes[idx];
        if in_quote {
            if b == b'\\' && idx + 1 < bytes.len() {
                idx += 2;
                continue;
            }
            if b == b'"' {
                in_quote = false;
            }
        } else if b == b'"' {
            in_quote = true;
        } else if b == b';' {
            out.push(&input[start..idx]);
            start = idx + 1;
        }
        idx += 1;
    }
    if start <= input.len() {
        out.push(&input[start..]);
    }
    out
}

fn unquote(val: &str) -> String {
    if val.len() >= 2 && val.starts_with('"') && val.ends_with('"') {
        let inner = &val[1..val.len() - 1];
        let mut out = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            out.push(if ch == '\\' {
                chars.next().unwrap_or(ch)
            } else {
                ch
            });
        }
        out
    } else {
        val.to_owned()
    }
}

fn escape_quoted(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_cli_aliases_and_parses_endpoints_without_io() {
        for (mode, aliases) in [
            (IceMode::Lite, ["lite", "ICE-Lite"]),
            (IceMode::Full, ["full", "ICE-Full"]),
        ] {
            for alias in aliases {
                assert_eq!(alias.parse::<IceMode>().unwrap(), mode);
            }
        }
        for (url, expected) in [
            ("stun:example.test", Some(("example.test", 3478))),
            (
                "turn://127.0.0.1:5349?transport=udp",
                Some(("127.0.0.1", 5349)),
            ),
            ("stun:[::1]:4000", Some(("::1", 4000))),
            ("turn:[2001:db8::1]", Some(("2001:db8::1", 3478))),
            ("turns:relay.test", Some(("relay.test", 5349))),
            ("turn:broken:port", None),
            ("stun:[::1", None),
            ("stun::0", None),
            ("https://unrelated.test", None),
        ] {
            let config = IceServerConfig::stun(url);
            assert_eq!(config.host_port().ok(), expected);
            assert_eq!(
                IceServerConfig::parse_entry(url).is_ok(),
                expected.is_some()
            );
            assert_eq!(config.url, url);
        }
    }

    #[test]
    fn bad_entries_preserve_parse_errors_without_echoing_authorities_or_modes() {
        for (raw, code) in [
            ("", "ice.empty_server"),
            ("PRIVATE:host", "ice.scheme"),
            ("turn:PRIVATE:token@host:65536", "ice.port"),
            ("stun:host:0", "ice.zero_port"),
            ("stun:[PRIVATE]:5", "ice.ipv6"),
            ("turn:[::1]PRIVATE", "ice.brackets"),
            ("turn:PRIVATE@host", "ice.host"),
        ] {
            let err = IceServerConfig::parse_entry(raw).unwrap_err();
            assert_eq!(err.diagnostic().unwrap().code(), code);
            assert!(!format!("{err:?} {err}").contains("PRIVATE"));
            if code == "ice.port" {
                assert!(yams_diagnostics::find_source::<std::num::ParseIntError>(&err).is_some());
            }
            if code == "ice.ipv6" {
                assert!(yams_diagnostics::find_source::<std::net::AddrParseError>(&err).is_some());
            }
        }
        let error = "PRIVATE".parse::<IceMode>().unwrap_err();
        assert!(!format!("{error:?} {error}").contains("PRIVATE"));
    }

    #[test]
    fn parse_and_format_rfc9725_link_headers_and_whep_layer_ext() {
        let stun = IceServerConfig::stun("stun:stun.example.net:3478");
        let turn =
            IceServerConfig::turn("turn:127.0.0.1:3478?transport=udp", "alice", "p@ss,1;2\"3");
        let combined = format!(
            "{}, {}, </webrtc/v1/resource/sess-1/layer>; rel=\"urn:ietf:params:whep:ext:core:layer\"",
            stun.to_link_header_value(),
            turn.to_link_header_value()
        );

        let parsed_ice = IceServerConfig::parse_from_link_headers([combined.as_str()]);
        assert_eq!(parsed_ice, vec![stun, turn]);

        let layer_uri =
            find_link_uri_by_rel([combined.as_str()], "urn:ietf:params:whep:ext:core:layer");
        assert_eq!(
            layer_uri.as_deref(),
            Some("/webrtc/v1/resource/sess-1/layer")
        );
    }
    #[test]
    fn test_ice_server_link_header_and_compact_turn_parse() {
        let stun = IceServerConfig::stun("stun:stun.example.net:3478");
        assert_eq!(
            stun.to_link_header_value(),
            "<stun:stun.example.net:3478>; rel=\"ice-server\""
        );

        let tls = IceServerConfig::parse_entry("turns:用户:密🔑码@example.net:5349").unwrap();
        assert_eq!(tls.url, "turns:example.net:5349");
        assert_eq!(
            IceServerConfig::parse_from_link_headers([tls.to_link_header_value().as_str()]),
            vec![tls]
        );
        let turn = IceServerConfig::parse_entry("turn:alice:pass123@127.0.0.1:3478").unwrap();
        assert!(turn.is_turn());
        assert_eq!(turn.url, "turn:127.0.0.1:3478");
        assert_eq!(turn.username.as_deref(), Some("alice"));
        assert_eq!(turn.credential.as_deref(), Some("pass123"));
        assert_eq!(turn.host_port().unwrap(), ("127.0.0.1", 3478));
    }
}
