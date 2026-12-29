//! Shared WebRTC ICE mode, ICE server configuration and WHIP/WHEP HTTP fields.

mod conditions;
mod endpoint;
mod links;

pub use conditions::{IceEntityTag, IceIfMatch};
pub use links::{IceLinkHeader, Link, LinkParameter};
use std::str::FromStr;
use wire_codec::{InspectLabel, StructSchema, TextCursor, TextInspect, WireCodecError, WireSchema};

use serde::{Deserialize, Serialize};
use yams_diagnostics::{Diagnostic, Reason, reason};

/// ICE operating mode selectable globally or per-session.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, WireSchema, InspectLabel,
)]
#[wire(name = "ice_mode", spec = media_standards::RFC8445, syntax = "2.5")]
#[wire_transient(value, values = IceMode, doc = "Discriminant selecting the ICE implementation.")]
#[wire_transient(padding, domain = Reserved, doc = "Surrounding whitespace.")]
#[serde(rename_all = "lowercase")]
#[inspect(table = "ice.mode", spec = media_standards::RFC8445, clause = "2.5")]
pub enum IceMode {
    /// Respond to connectivity checks without initiating them.
    #[default]
    #[inspect(value = "lite")]
    Lite,
    /// Initiate and respond to connectivity checks.
    #[inspect(value = "full")]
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
        Self::parse_text(s)
    }
}

impl TextInspect for IceMode {
    type Error = InvalidIceMode;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(c: &mut C) -> Result<Self, Self::Error> {
        let len = c.remaining_str().len();
        let mode = c.with_trimmed_str(Self::F.padding, |c, token| {
            c.try_map_str(Self::F.value, token, |value| {
                if value.eq_ignore_ascii_case("lite") || value.eq_ignore_ascii_case("ice-lite") {
                    Ok(Self::Lite)
                } else if value.eq_ignore_ascii_case("full")
                    || value.eq_ignore_ascii_case("ice-full")
                {
                    Ok(Self::Full)
                } else {
                    Err(InvalidIceMode)
                }
            })
        })?;
        c.take_bytes(len).map_err(|_| InvalidIceMode)?;
        Ok(mode)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum IceServerError {
    #[error(transparent)]
    Wire(#[from] WireCodecError),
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
            Self::Wire(error) => return error.diagnostic(),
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
pub enum IceWireTransport {
    Udp,
    Tcp,
    Tls,
    Dtls,
}

/// ICE server advertisement & Full-ICE gatherer entry (`stun:` or `turn:` URI).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize, WireSchema)]
#[wire(name = "ice_server", spec = media_standards::RFC9725, syntax = "4.6")]
#[wire_transient(padding, domain = Reserved, doc = "Surrounding whitespace.")]
pub struct IceServerConfig {
    /// URI of a STUN or TURN server.
    #[wire(domain = Structure)]
    pub url: String,
    #[serde(default)]
    /// User name for TURN authentication.
    #[wire(domain = Identifier)]
    pub username: Option<String>,
    #[serde(default)]
    /// Credential presented to the relay.
    #[wire(domain = Text)]
    pub credential: Option<String>,
    #[serde(default)]
    /// Credential type name supplied by an extension to the ICE server link.
    #[wire(domain = Text)]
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
        Self::parse_text(entry)
    }

    pub fn is_turn(&self) -> bool {
        endpoint::scheme(&self.url).is_some_and(|scheme| scheme.turn())
    }

    pub fn is_stun(&self) -> bool {
        endpoint::scheme(&self.url).is_some_and(|scheme| !scheme.turn())
    }

    pub fn is_tls(&self) -> bool {
        endpoint::scheme(&self.url).is_some_and(|scheme| scheme.secure())
    }

    /// Resolve the RFC 7064 / RFC 7065 wire transport from the URI and its optional query.
    pub fn wire_transport(&self) -> Result<IceWireTransport, IceServerError> {
        Ok(endpoint::parse_uri(&self.url)?.transport)
    }

    /// Borrow the validated host without resolving names or changing the advertised URI.
    pub fn host_port(&self) -> Result<(&str, u16), IceServerError> {
        let endpoint = endpoint::parse_uri(&self.url)?;
        Ok((endpoint.host, endpoint.port))
    }

    /// Format as an RFC 9725 §4.6 `Link` header value.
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
            let Ok(header) = IceLinkHeader::parse_text(raw_hdr) else {
                continue;
            };
            for parsed in header.links {
                if !parsed.has_rel("ice-server") {
                    continue;
                }
                let mut cfg = Self {
                    url: parsed.uri,
                    username: None,
                    credential: None,
                    credential_type: None,
                };
                for LinkParameter { name: k, value: v } in parsed.params {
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
        let Ok(header) = IceLinkHeader::parse_text(raw_hdr) else {
            continue;
        };
        for parsed in header.links {
            if parsed.has_rel(target_rel) {
                return Some(parsed.uri);
            }
        }
    }
    None
}

fn escape_quoted(s: &str) -> String {
    s.replace('\\', "\\\\").replace('"', "\\\"")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_inspection_preserves_utf8_offsets_defaults_and_redaction() {
        let input = "  TURNS:用户:PRIVATE@报.test:5349?transport=udp&x=HIDDEN  ";
        let report = IceServerConfig::inspect_text(input);
        let config = report.parsed.unwrap();
        assert_eq!(IceServerConfig::parse_entry(input).unwrap(), config);
        assert_eq!(config.host_port().unwrap(), ("报.test", 5349));
        assert_eq!(config.wire_transport().unwrap(), IceWireTransport::Dtls);
        assert_eq!(config.credential.as_deref(), Some("PRIVATE"));
        assert_eq!(config.username.as_deref(), Some("用户"));
        for (path, value) in [
            ("ice_server.url.credential", "PRIVATE"),
            ("ice_server.url.username", "用户"),
            ("ice_server.url.host", "报.test"),
            ("ice_server.url.port", "5349"),
            ("ice_server.url.parameter[0].transport", "udp"),
        ] {
            let node = report
                .tree
                .find_by_path(path)
                .unwrap_or_else(|| panic!("missing {path}"));
            assert_eq!(&input[node.span.byte_range()], value);
            assert_eq!(
                report.tree.node_at_bit(node.span.start),
                wire_codec::BitHit::Node(node.id)
            );
        }
        let debug = format!("{:?}", report.tree);
        assert!(!debug.contains("PRIVATE") && !debug.contains("用户") && !debug.contains("HIDDEN"));
        let default = IceServerConfig::inspect_text("stun:[::1]");
        assert!(default.tree.find_by_path("ice_server.url.port").is_none());
        assert_eq!(default.parsed.unwrap().host_port().unwrap(), ("::1", 3478));
        for end in (0..=input.len()).filter(|&i| input.is_char_boundary(i)) {
            let raw = &input[..end];
            assert_eq!(
                IceServerConfig::parse_entry(raw).ok(),
                IceServerConfig::inspect_text(raw).parsed.ok()
            );
        }
        let bad = "turns:host:65536";
        let report = IceServerConfig::inspect_text(bad);
        assert!(matches!(report.parsed, Err(IceServerError::Port(_))));
        let node = report.tree.find_by_path("ice_server.url.port").unwrap();
        assert_eq!(node.status, wire_codec::NodeStatus::Invalid);
        assert_eq!(&bad[node.span.byte_range()], "65536");
        assert_eq!(node.value, wire_codec::SyntaxValue::Text("65536".into()));
        let zero = "turn:用户:PRIVATE@host:00";
        let report = IceServerConfig::inspect_text(zero);
        assert!(matches!(
            IceServerConfig::parse_entry(zero),
            Err(IceServerError::ZeroPort)
        ));
        assert!(matches!(report.parsed, Err(IceServerError::ZeroPort)));
        let node = report.tree.find_by_path("ice_server.url.port").unwrap();
        assert_eq!(node.status, wire_codec::NodeStatus::Invalid);
        assert_eq!(node.value, wire_codec::SyntaxValue::UInt(0));
        assert_eq!(&zero[node.span.byte_range()], "00");
        assert_eq!(report.tree.diagnostics[0].node_id, node.id);
        assert!(!format!("{:?}", report.tree).contains("PRIVATE"));
    }

    #[test]
    fn links_keep_quoted_delimiters_and_repeated_source_positions() {
        let raw = r#"<https://a,b>; rel="other", <turn:host>; rel="ice-server"; username="a;b"; credential="PRIVATE,\";z", <turn:host>; rel="ice-server""#;
        let report = IceLinkHeader::inspect_text(raw);
        let header = report.parsed.unwrap();
        assert_eq!(IceLinkHeader::parse_text(raw).unwrap(), header);
        assert_eq!(header.links.len(), 3);
        assert_eq!(
            find_link_uri_by_rel([raw], "other").as_deref(),
            Some("https://a,b")
        );
        let configs = IceServerConfig::parse_from_link_headers([raw]);
        assert_eq!(configs.len(), 2);
        assert_eq!(configs[0].username.as_deref(), Some("a;b"));
        assert_eq!(configs[0].credential.as_deref(), Some("PRIVATE,\";z"));
        let credential = report
            .tree
            .find_by_path("ice_link_header.links[1].params[2].value")
            .unwrap();
        assert_eq!(&raw[credential.span.byte_range()], r#""PRIVATE,\";z""#);
        let target = report
            .tree
            .find_by_path("ice_link_header.links[2].target.uri")
            .unwrap();
        assert_eq!(
            target.span.byte_range().start,
            raw.rfind("turn:host").unwrap()
        );
        assert!(!format!("{:?}", report.tree).contains("PRIVATE"));
    }

    #[test]
    fn uri_tokens_match_ascii_case_without_changing_the_requested_transport() {
        use wire_codec::{SyntaxValue, ValueKey};

        let input = "TuRnS:example.test?transport=UdP";
        let report = IceServerConfig::inspect_text(input);
        let parsed = report.parsed.unwrap();
        assert_eq!(parsed, IceServerConfig::parse_entry(input).unwrap());
        assert_eq!(parsed.wire_transport().unwrap(), IceWireTransport::Dtls);
        for (path, raw, key) in [
            ("ice_server.url.scheme", "TuRnS", "turns"),
            ("ice_server.url.parameter[0].transport", "UdP", "udp"),
        ] {
            let node = report.tree.find_by_path(path).unwrap();
            assert_eq!(&input[node.span.byte_range()], raw);
            assert!(matches!(&node.value, SyntaxValue::Text(value) if value == raw));
            assert_eq!(node.value_info().unwrap().key, ValueKey::Text(key));
        }
        let input = r#"<turn:example.test>; ReL="ice-server"; CrEdEnTiAl="PRIVATE""#;
        let report = IceLinkHeader::inspect_text(input);
        assert!(report.parsed.unwrap().links[0].has_rel("ice-server"));
        let field = report
            .tree
            .find_by_path("ice_link_header.links[0].params[1].name")
            .unwrap();
        assert_eq!(&input[field.span.byte_range()], "CrEdEnTiAl");
        assert_eq!(
            field.value_info().unwrap().key,
            ValueKey::Text("credential")
        );
        assert!(!format!("{:?}", report.tree).contains("PRIVATE"));
    }

    #[test]
    fn inspection_distinguishes_uri_tokens_from_resolved_transport() {
        let report = IceServerConfig::inspect_text("turns:example.test?transport=udp");
        assert_eq!(
            report.parsed.unwrap().wire_transport().unwrap(),
            IceWireTransport::Dtls
        );
        let scheme = report.tree.find_by_path("ice_server.url.scheme").unwrap();
        assert_eq!(
            scheme.value_info().unwrap().key,
            wire_codec::ValueKey::Text("turns")
        );
        let transport = report
            .tree
            .find_by_path("ice_server.url.parameter[0].transport")
            .unwrap();
        assert_eq!(transport.value_info().unwrap().label, "UDP");
        assert!(
            transport
                .desc
                .semantics
                .values
                .unwrap()
                .lookup_text("dtls")
                .is_none()
        );

        let alias = IceMode::inspect_text("ice-lite");
        assert_eq!(alias.parsed.unwrap(), IceMode::Lite);
        assert!(
            alias
                .tree
                .find_by_path("value")
                .unwrap()
                .value_info()
                .is_none()
        );
        let mode = IceMode::inspect_text("lite");
        assert_eq!(
            mode.tree
                .find_by_path("value")
                .unwrap()
                .value_info()
                .unwrap()
                .label,
            "Lite"
        );
    }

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
