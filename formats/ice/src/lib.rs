//! Shared WebRTC ICE mode, ICE server configuration, and RFC 8288 / RFC 9725 `Link` header codecs.

use std::{net::Ipv6Addr, str::FromStr};

use serde::{Deserialize, Serialize};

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

impl FromStr for IceMode {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "lite" | "ice-lite" => Ok(Self::Lite),
            "full" | "ice-full" => Ok(Self::Full),
            other => Err(format!(
                "invalid ice_mode '{other}': expected 'lite' or 'full'"
            )),
        }
    }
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
    pub fn parse_entry(entry: &str) -> Option<Self> {
        let trimmed = entry.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some((scheme, rest)) = trimmed.split_once(':')
            && (scheme.eq_ignore_ascii_case("turn") || scheme.eq_ignore_ascii_case("turns"))
            && let Some((userinfo, hostpart)) = rest.rsplit_once('@')
            && let Some((user, pass)) = userinfo.split_once(':')
        {
            return Some(Self::turn(
                format!("{}:{hostpart}", scheme.to_ascii_lowercase()),
                user,
                pass,
            ));
        }
        Some(Self::stun(trimmed))
    }

    pub fn is_turn(&self) -> bool {
        let lower = self.url.to_ascii_lowercase();
        lower.starts_with("turn:") || lower.starts_with("turns:")
    }

    pub fn is_stun(&self) -> bool {
        let lower = self.url.to_ascii_lowercase();
        lower.starts_with("stun:") || lower.starts_with("stuns:")
    }

    /// Parse the host and port without resolving names or changing the advertised URI.
    pub fn host_port(&self) -> Option<(&str, u16)> {
        if !self.is_stun() && !self.is_turn() {
            return None;
        }
        let (scheme, body) = self.url.split_once(':')?;
        let default_port =
            if scheme.eq_ignore_ascii_case("stuns") || scheme.eq_ignore_ascii_case("turns") {
                5349
            } else {
                3478
            };
        let authority = body.trim_start_matches("//").split('?').next()?.trim();
        let (host, port) = if let Some(ipv6) = authority.strip_prefix('[') {
            let (host, suffix) = ipv6.split_once(']')?;
            host.parse::<Ipv6Addr>().ok()?;
            let port = if suffix.is_empty() {
                default_port
            } else {
                suffix.strip_prefix(':')?.parse().ok()?
            };
            (host, port)
        } else if authority.parse::<Ipv6Addr>().is_ok() {
            (authority, default_port)
        } else if let Some((host, port)) = authority.split_once(':') {
            (host, port.parse().ok()?)
        } else {
            (authority, default_port)
        };
        (!host.is_empty()
            && port != 0
            && !host.contains(['/', '@', '#', '[', ']'])
            && !host.contains(char::is_whitespace))
        .then_some((host, port))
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
            let config = IceServerConfig::parse_entry(url).unwrap();
            assert_eq!(config.host_port(), expected);
            assert_eq!(config.url, url);
        }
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
        assert_eq!(turn.host_port(), Some(("127.0.0.1", 3478)));
    }
}
