//! Extended CONNECT request and response semantics, draft-ietf-webtrans-http3-17 §§3.2–3.3.
//! Browser wire versions are selected from SETTINGS before interpreting the upgrade token.

use std::{fmt, net::Ipv6Addr};

use bytes::Bytes;
use wire_codec::WireEncode;

use crate::errors::MoqFormatResult;

use super::{
    H3Frame, MAX_FIELD_SECTION_SIZE, WebTransportVersion, framing,
    protocol::Protocols,
    qpack::{HeaderField, check_field_section_size},
};

const UPGRADE_TOKEN: &str = "webtransport-h3";
const LEGACY_UPGRADE_TOKEN: &str = "webtransport";
// draft-ietf-webtrans-http3-02 §6 and -04 §6, still sent by browser implementations.
const DRAFT02_OFFER: &str = "sec-webtransport-http3-draft02";
const DRAFT02_ENABLED: &str = "1";
const DRAFT_SELECTION: &str = "sec-webtransport-http3-draft";
const DRAFT02_SELECTED: &str = "draft02";
const AVAILABLE_PROTOCOLS: &str = "wt-available-protocols";
const SELECTED_PROTOCOL: &str = "wt-protocol";

impl WebTransportVersion {
    const fn upgrade_token(self) -> &'static str {
        match self {
            Self::Draft02 | Self::Draft07 => LEGACY_UPGRADE_TOKEN,
            Self::Draft17 => UPGRADE_TOKEN,
        }
    }

    fn validate_draft_offer(self, offer: Option<&str>) -> MoqFormatResult<()> {
        match (self, offer) {
            // Chromium can send this marker alongside a draft-07 SETTINGS offer.
            // It does not change the negotiated version or the response marker.
            (Self::Draft02 | Self::Draft07, Some(DRAFT02_ENABLED)) => Ok(()),
            (Self::Draft02, None) | (_, Some(_)) => {
                Err(framing("invalid WebTransport draft offer"))
            }
            (_, None) => Ok(()),
        }
    }
}

/// An HTTP(S) host and optional decimal port, without user information.
/// IPv6 literals require brackets and cannot be followed by an unparsed suffix.
pub fn valid_authority(value: &str) -> bool {
    let port = if let Some(literal) = value.strip_prefix('[') {
        let Some((ip, suffix)) = literal.split_once(']') else {
            return false;
        };
        if ip.parse::<Ipv6Addr>().is_err() {
            return false;
        }
        if suffix.is_empty() {
            return true;
        }
        let Some(port) = suffix.strip_prefix(':') else {
            return false;
        };
        Some(port)
    } else {
        let (host, port) = value
            .split_once(':')
            .map_or((value, None), |(h, p)| (h, Some(p)));
        if host.is_empty()
            || !host
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        {
            return false;
        }
        port
    };
    port.is_none_or(|p| p.bytes().all(|b| b.is_ascii_digit()) && p.parse::<u16>().is_ok())
}

/// Absolute HTTP request path, optionally followed by the query component.
/// Reject raw fragments, controls, backslashes and incomplete escapes.
pub fn valid_path(path: &str) -> bool {
    if !path.starts_with('/') {
        return false;
    }
    let mut bytes = path.bytes();
    while let Some(b) = bytes.next() {
        if b == b'%' {
            if !(bytes.next().is_some_and(|n| n.is_ascii_hexdigit())
                && bytes.next().is_some_and(|n| n.is_ascii_hexdigit()))
            {
                return false;
            }
        } else if !b.is_ascii_alphanumeric() && !b"-._~!$&'()*+,;=:@/?".contains(&b) {
            return false;
        }
    }
    true
}

/// Native clients may omit Origin. A present browser Origin must be a single
/// serialized HTTP(S) origin, with no user info, path, query or fragment.
pub fn valid_origin(value: &str) -> bool {
    value
        .strip_prefix("https://")
        .or_else(|| value.strip_prefix("http://"))
        .is_some_and(valid_authority)
}

fn validate_fields(headers: &[HeaderField]) -> MoqFormatResult<()> {
    check_field_section_size(headers, MAX_FIELD_SECTION_SIZE)?;
    let mut regular = false;
    for field in headers {
        let name = field.name.as_str();
        let token = if let Some(pseudo) = name.strip_prefix(':') {
            if regular {
                return Err(framing("pseudo-header follows regular HTTP/3 field"));
            }
            pseudo
        } else {
            regular = true;
            name
        };
        if token.is_empty()
            || !token.bytes().all(|b| {
                b.is_ascii_lowercase() || b.is_ascii_digit() || b"!#$%&'*+-.^_|\x60~".contains(&b)
            })
        {
            return Err(framing("invalid HTTP/3 field name"));
        }
        let value = field.value.as_str();
        if value.starts_with([' ', '\t'])
            || value.ends_with([' ', '\t'])
            || value.bytes().any(|b| b.is_ascii_control() && b != b'\t')
        {
            return Err(framing("invalid HTTP/3 field value"));
        }
        if matches!(
            name,
            "connection" | "proxy-connection" | "keep-alive" | "transfer-encoding" | "upgrade"
        ) || (name == "te" && !value.eq_ignore_ascii_case("trailers"))
        {
            return Err(framing("connection-specific HTTP/3 field"));
        }
    }
    Ok(())
}

fn singleton<'a>(slot: &mut Option<&'a str>, field: &'a HeaderField) -> MoqFormatResult<()> {
    if slot.replace(&field.value).is_some() {
        return Err(framing("duplicate WebTransport CONNECT field"));
    }
    Ok(())
}

#[derive(Clone, PartialEq, Eq)]
pub struct WebTransportConnectRequest {
    pub authority: String,
    pub path: String,
    pub available_protocols: Vec<String>,
}

impl fmt::Debug for WebTransportConnectRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebTransportConnectRequest")
            .field("protocol_count", &self.available_protocols.len())
            .finish_non_exhaustive()
    }
}

impl WebTransportConnectRequest {
    /// The server supplies the mutually supported wire version from HTTP/3 SETTINGS.
    /// All versions use the same structured application protocol negotiation.
    pub fn from_headers(
        headers: &[HeaderField],
        version: WebTransportVersion,
    ) -> MoqFormatResult<Self> {
        validate_fields(headers)?;
        let mut method = None;
        let mut protocol = None;
        let mut scheme = None;
        let mut authority = None;
        let mut path = None;
        let mut host = None;
        let mut origin = None;
        let mut draft_offer = None;
        let mut available_protocols = Vec::new();

        for field in headers {
            match field.name.as_str() {
                ":method" => singleton(&mut method, field)?,
                ":protocol" => singleton(&mut protocol, field)?,
                ":scheme" => singleton(&mut scheme, field)?,
                ":authority" => singleton(&mut authority, field)?,
                ":path" => singleton(&mut path, field)?,
                "host" => singleton(&mut host, field)?,
                "origin" => singleton(&mut origin, field)?,
                DRAFT02_OFFER => singleton(&mut draft_offer, field)?,
                // RFC 9651 Lists can be spread across multiple field lines.
                AVAILABLE_PROTOCOLS => available_protocols.extend(Protocols::parse(&field.value)?),
                name if name.starts_with(':')
                    || matches!(name, SELECTED_PROTOCOL | DRAFT_SELECTION) =>
                {
                    return Err(framing("unexpected WebTransport request field"));
                }
                _ => {}
            }
        }

        if method != Some("CONNECT")
            || protocol != Some(version.upgrade_token())
            || scheme != Some("https")
        {
            return Err(framing("invalid WebTransport Extended CONNECT"));
        }
        version.validate_draft_offer(draft_offer)?;
        let authority = authority
            .filter(|a| valid_authority(a))
            .ok_or_else(|| framing("missing or invalid Extended CONNECT authority"))?;
        let path = path
            .filter(|p| valid_path(p))
            .ok_or_else(|| framing("missing or invalid Extended CONNECT path"))?;
        if host.is_some_and(|h| !h.eq_ignore_ascii_case(authority)) {
            return Err(framing("Host differs from Extended CONNECT authority"));
        }
        // Only the native draft-17 path supports non-browser clients without Origin.
        if origin.map_or(version != WebTransportVersion::Draft17, |o| {
            !valid_origin(o)
        }) {
            return Err(framing("invalid WebTransport Origin"));
        }
        Ok(Self {
            authority: authority.to_owned(),
            path: path.to_owned(),
            available_protocols,
        })
    }

    pub fn encode_request(&self) -> MoqFormatResult<Bytes> {
        self.encode_request_with_limit(MAX_FIELD_SECTION_SIZE)
    }

    pub fn encode_request_with_limit(&self, peer_max: u64) -> MoqFormatResult<Bytes> {
        if !valid_authority(&self.authority) || !valid_path(&self.path) {
            return Err(framing("invalid Extended CONNECT target"));
        }
        let mut headers = vec![
            HeaderField::new(":method", "CONNECT"),
            HeaderField::new(":protocol", UPGRADE_TOKEN),
            HeaderField::new(":scheme", "https"),
            HeaderField::new(":authority", &self.authority),
            HeaderField::new(":path", &self.path),
        ];
        if !self.available_protocols.is_empty() {
            let formatted = self
                .available_protocols
                .iter()
                .map(|p| Protocols::serialize(p))
                .collect::<MoqFormatResult<Vec<_>>>()?
                .join(", ");
            headers.push(HeaderField::new(AVAILABLE_PROTOCOLS, formatted));
        }
        encode_headers(headers, peer_max)
    }
}

fn encode_headers(headers: Vec<HeaderField>, peer_max: u64) -> MoqFormatResult<Bytes> {
    check_field_section_size(&headers, peer_max.min(MAX_FIELD_SECTION_SIZE))?;
    H3Frame::Headers(headers).encode_to_bytes()
}

#[derive(Clone, PartialEq, Eq)]
pub struct WebTransportConnectResponse {
    pub status: u16,
    pub selected_protocol: Option<String>,
}

impl fmt::Debug for WebTransportConnectResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WebTransportConnectResponse")
            .field("status", &self.status)
            .field("protocol_selected", &self.selected_protocol.is_some())
            .finish()
    }
}

impl WebTransportConnectResponse {
    pub fn encode(
        status: u16,
        selected_protocol: Option<&str>,
        peer_max: u64,
        version: WebTransportVersion,
    ) -> MoqFormatResult<Bytes> {
        if !(200..=599).contains(&status) || (status >= 300 && selected_protocol.is_some()) {
            return Err(framing(
                "invalid WebTransport response status or protocol selection",
            ));
        }
        let mut headers = vec![HeaderField::new(":status", status.to_string())];
        if let Some(protocol) = selected_protocol {
            headers.push(HeaderField::new(
                SELECTED_PROTOCOL,
                Protocols::serialize(protocol)?,
            ));
        }
        if status < 300 && version == WebTransportVersion::Draft02 {
            headers.push(HeaderField::new(DRAFT_SELECTION, DRAFT02_SELECTED));
        }
        encode_headers(headers, peer_max)
    }

    pub fn from_headers(headers: &[HeaderField]) -> MoqFormatResult<Self> {
        validate_fields(headers)?;
        let mut status = None;
        let mut selected = None;
        for field in headers {
            match field.name.as_str() {
                ":status" => singleton(&mut status, field)?,
                SELECTED_PROTOCOL => singleton(&mut selected, field)?,
                name if name.starts_with(':')
                    || matches!(name, AVAILABLE_PROTOCOLS | DRAFT02_OFFER | DRAFT_SELECTION) =>
                {
                    return Err(framing("unexpected WebTransport response field"));
                }
                _ => {}
            }
        }
        let status = status
            .filter(|s| s.len() == 3 && s.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|s| s.parse::<u16>().ok())
            .filter(|code| (100..=599).contains(code) && *code != 101)
            .ok_or_else(|| framing("missing or invalid WebTransport response status"))?;
        let selected_protocol = if let Some(value) = selected {
            let mut protocols = Protocols::parse(value)?;
            if protocols.len() != 1 || !(200..300).contains(&status) {
                return Err(framing("expected one WT-Protocol in a successful response"));
            }
            protocols.pop()
        } else {
            None
        };
        Ok(Self {
            status,
            selected_protocol,
        })
    }
}
