//! RFC 3261 SIP message framing, single-cursor `TextInspect`, and secret-safe header types.

use std::fmt;

use wire_codec::{InspectLabel, StructSchema, TextCursor, TextInspect, WireSchema};

use crate::{
    errors::{SipFormatError, SipFormatResult},
    id::SipUri,
};

pub const MAX_SIP_HEADER_BYTES: usize = 8 * 1024;
pub const MAX_SIP_HEADERS: usize = 64;
pub const MAX_SIP_CONTENT_LENGTH: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
pub enum SipMethod {
    Register,
    Invite,
    Ack,
    Bye,
    Cancel,
    Message,
    Info,
    Subscribe,
    Notify,
    Options,
}

impl SipMethod {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Register => "REGISTER",
            Self::Invite => "INVITE",
            Self::Ack => "ACK",
            Self::Bye => "BYE",
            Self::Cancel => "CANCEL",
            Self::Message => "MESSAGE",
            Self::Info => "INFO",
            Self::Subscribe => "SUBSCRIBE",
            Self::Notify => "NOTIFY",
            Self::Options => "OPTIONS",
        }
    }

    pub fn parse(raw: &str) -> SipFormatResult<Self> {
        match raw {
            "REGISTER" => Ok(Self::Register),
            "INVITE" => Ok(Self::Invite),
            "ACK" => Ok(Self::Ack),
            "BYE" => Ok(Self::Bye),
            "CANCEL" => Ok(Self::Cancel),
            "MESSAGE" => Ok(Self::Message),
            "INFO" => Ok(Self::Info),
            "SUBSCRIBE" => Ok(Self::Subscribe),
            "NOTIFY" => Ok(Self::Notify),
            "OPTIONS" => Ok(Self::Options),
            _ => Err(SipFormatError::UnsupportedMethod),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SipHeader {
    pub name: String,
    pub value: String,
}

pub(crate) fn contains_ctl(s: &str) -> bool {
    s.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0)
}

pub(crate) fn validate_header_crlf(header_bytes: &[u8]) -> SipFormatResult<()> {
    let mut i = 0;
    while i < header_bytes.len() {
        match header_bytes[i] {
            b'\r' => {
                if header_bytes.get(i + 1) != Some(&b'\n') {
                    return Err(SipFormatError::InvalidHeader { header: "CRLF" });
                }
                i += 2;
            }
            b'\n' => {
                return Err(SipFormatError::InvalidHeader { header: "CRLF" });
            }
            0 => {
                return Err(SipFormatError::InvalidHeader { header: "NUL" });
            }
            _ => i += 1,
        }
    }
    Ok(())
}

fn is_content_length(name: &str) -> bool {
    name.eq_ignore_ascii_case("content-length") || name.eq_ignore_ascii_case("l")
}

fn parse_content_length(value: &str, previous: Option<usize>) -> SipFormatResult<usize> {
    let invalid = SipFormatError::InvalidHeader {
        header: "Content-Length",
    };
    let value = value.trim();
    if !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid);
    }
    let len = value
        .parse::<usize>()
        .map_err(|_| SipFormatError::InvalidHeader {
            header: "Content-Length",
        })?;
    if len > MAX_SIP_CONTENT_LENGTH {
        return Err(SipFormatError::ContentLengthTooLarge {
            len,
            limit: MAX_SIP_CONTENT_LENGTH,
        });
    }
    if previous.is_some_and(|prev| prev != len) {
        return Err(invalid);
    }
    Ok(len)
}

impl SipHeader {
    pub fn new(name: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            value: value.into(),
        }
    }

    pub fn try_new(name: impl Into<String>, value: impl Into<String>) -> SipFormatResult<Self> {
        let name = name.into();
        let value = value.into();
        if name.trim().is_empty() || contains_ctl(&name) || contains_ctl(&value) {
            return Err(SipFormatError::InvalidHeader { header: "line" });
        }
        Ok(Self { name, value })
    }
}

/// Parsed SIP `Via` header (first/top hop).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "sip_via", spec = media_standards::RFC3261, syntax = "20.42")]
#[wire_transient(transport, doc = "Transport token such as UDP or TCP.")]
#[wire_transient(host, doc = "Sent-by host name or IP literal.")]
#[wire_transient(port, doc = "Optional sent-by port number.")]
#[wire_transient(param, doc = "Semicolon-delimited Via header parameter.")]
pub struct SipVia {
    #[wire(skip)]
    pub transport: String,
    #[wire(skip)]
    pub host: String,
    #[wire(skip)]
    pub port: Option<u16>,
    #[wire(skip)]
    pub branch: Option<String>,
    #[wire(skip)]
    pub received: Option<String>,
    #[wire(skip)]
    pub rport: Option<Option<u16>>,
}

impl SipVia {
    pub fn parse(raw: &str) -> SipFormatResult<Self> {
        <Self as TextInspect>::parse_text(raw)
    }
}

impl TextInspect for SipVia {
    type Error = SipFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(c: &mut C) -> SipFormatResult<Self> {
        let f = &Self::F;
        let full = c.remaining_str();
        let trimmed = full.trim();
        let (proto_part, rest) = trimmed
            .split_once(char::is_whitespace)
            .ok_or(SipFormatError::InvalidHeader { header: "Via" })?;
        let transport_slice = proto_part
            .rsplit('/')
            .next()
            .filter(|t| !t.is_empty())
            .ok_or(SipFormatError::InvalidHeader { header: "Via" })?;
        c.record_str(f.transport, transport_slice);
        let transport = transport_slice.to_ascii_uppercase();
        let rest_trimmed = rest.trim();
        let mut parts = rest_trimmed.split(';');
        let sent_by = parts
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or(SipFormatError::InvalidHeader { header: "Via" })?;
        let (host_slice, port_slice) = split_sent_by(sent_by)?;
        c.record_str(f.host, host_slice);
        let port = match port_slice {
            Some(ps) => Some(c.try_map_uint_str(f.port, ps, |raw| {
                let val = raw
                    .parse::<u16>()
                    .map_err(|_| SipFormatError::InvalidHeader { header: "Via" })?;
                Ok::<_, SipFormatError>((u64::from(val), val))
            })?),
            None => None,
        };
        let mut branch = None;
        let mut received = None;
        let mut rport = None;
        for (idx, param) in parts.enumerate() {
            let p = param.trim();
            if p.is_empty() {
                continue;
            }
            c.record_str_indexed(f.param, idx as u32, p);
            if let Some((k, v)) = p.split_once('=') {
                let key = k.trim().to_ascii_lowercase();
                let val = v.trim();
                match key.as_str() {
                    "branch" => branch = Some(val.to_owned()),
                    "received" => received = Some(val.to_owned()),
                    "rport" => {
                        let parsed = val
                            .parse::<u16>()
                            .map_err(|_| SipFormatError::InvalidHeader { header: "Via" })?;
                        rport = Some(Some(parsed));
                    }
                    _ => {}
                }
            } else if p.eq_ignore_ascii_case("rport") {
                rport = Some(None);
            }
        }
        c.take_bytes(full.len())?;
        Ok(Self {
            transport,
            host: host_slice.to_owned(),
            port,
            branch,
            received,
            rport,
        })
    }
}

fn split_sent_by(raw: &str) -> SipFormatResult<(&str, Option<&str>)> {
    if let Some(rest) = raw.strip_prefix('[') {
        let (addr, tail) = rest
            .split_once(']')
            .ok_or(SipFormatError::InvalidHeader { header: "Via" })?;
        let port = if tail.is_empty() {
            None
        } else if let Some(p) = tail.strip_prefix(':') {
            Some(p)
        } else {
            return Err(SipFormatError::InvalidHeader { header: "Via" });
        };
        return Ok((addr, port));
    }
    if let Some((h, p)) = raw.rsplit_once(':')
        && !h.contains(':')
    {
        return Ok((h, Some(p)));
    }
    Ok((raw, None))
}

/// Parsed `From`, `To`, or `Contact` address header with optional `tag`.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "sip_address", spec = media_standards::RFC3261, syntax = "20.20")]
#[wire_transient(display_name, doc = "Optional human-readable display name.")]
#[wire_transient(uri, doc = "SIP or SIPS address URI.")]
#[wire_transient(tag, doc = "Optional dialog tag header parameter.")]
pub struct SipAddress {
    #[wire(skip)]
    pub display_name: Option<String>,
    #[wire(skip)]
    pub uri: SipUri,
    #[wire(skip)]
    pub tag: Option<String>,
}

impl SipAddress {
    pub fn parse(raw: &str) -> SipFormatResult<Self> {
        <Self as TextInspect>::parse_text(raw)
    }
}

impl TextInspect for SipAddress {
    type Error = SipFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(c: &mut C) -> SipFormatResult<Self> {
        let f = &Self::F;
        let full = c.remaining_str();
        let trimmed = full.trim();
        let (display_slice, uri_str, params_str) = if let Some(lt) = trimmed.find('<') {
            let gt = trimmed[lt..]
                .find('>')
                .map(|i| lt + i)
                .ok_or(SipFormatError::InvalidHeader { header: "Address" })?;
            let dn = trimmed[..lt].trim().trim_matches('"');
            let display_slice = (!dn.is_empty()).then_some(dn);
            (display_slice, &trimmed[lt + 1..gt], &trimmed[gt + 1..])
        } else if let Some((u, p)) = trimmed.split_once(';') {
            (None, u.trim(), p)
        } else {
            (None, trimmed, "")
        };
        if let Some(dn) = display_slice {
            c.record_str(f.display_name, dn);
        }
        let mut parsed_uri = None;
        c.try_map_str(f.uri, uri_str, |tok| {
            parsed_uri = Some(SipUri::parse(tok)?);
            Ok::<_, SipFormatError>("sip_uri")
        })?;
        let uri = parsed_uri.expect("try_map_str succeeded");
        let mut tag = None;
        for param in params_str.split(';') {
            if let Some((k, v)) = param.trim().split_once('=')
                && k.trim().eq_ignore_ascii_case("tag")
            {
                let tag_slice = v.trim().trim_matches('"');
                c.record_str(f.tag, tag_slice);
                tag = Some(tag_slice.to_owned());
            }
        }
        c.take_bytes(full.len())?;
        Ok(Self {
            display_name: display_slice.map(ToOwned::to_owned),
            uri,
            tag,
        })
    }
}

/// Parsed `CSeq` header (`<num> <METHOD>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "sip_cseq", spec = media_standards::RFC3261, syntax = "20.16")]
pub struct SipCSeq {
    /// Unsigned 32-bit command sequence number.
    pub number: u32,
    /// SIP request method token associated with this sequence number.
    pub method: SipMethod,
}

impl SipCSeq {
    pub fn parse(raw: &str) -> SipFormatResult<Self> {
        <Self as TextInspect>::parse_text(raw)
    }
}

impl TextInspect for SipCSeq {
    type Error = SipFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(c: &mut C) -> SipFormatResult<Self> {
        let f = &Self::F;
        let full = c.remaining_str();
        let mut parts = full.split_whitespace();
        let num_str = parts
            .next()
            .ok_or(SipFormatError::InvalidHeader { header: "CSeq" })?;
        let method_str = parts
            .next()
            .ok_or(SipFormatError::InvalidHeader { header: "CSeq" })?;
        if parts.next().is_some() {
            return Err(SipFormatError::InvalidHeader { header: "CSeq" });
        }
        let number = c.try_map_uint_str(f.number, num_str, |raw| {
            let val = raw
                .parse::<u32>()
                .map_err(|_| SipFormatError::InvalidHeader { header: "CSeq" })?;
            Ok::<_, SipFormatError>((u64::from(val), val))
        })?;
        let method = c.try_map_str(f.method, method_str, SipMethod::parse)?;
        c.take_bytes(full.len())?;
        Ok(Self { number, method })
    }
}

impl fmt::Display for SipCSeq {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.number, self.method.as_str())
    }
}

/// Parsed `Authorization` / `WWW-Authenticate` parameters.
#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "sip_auth_header", spec = media_standards::RFC3261, syntax = "20.7")]
#[wire_transient(scheme, doc = "Authentication scheme name such as Digest.")]
#[wire_transient(param, doc = "Authentication challenge or credential parameter.")]
pub struct SipAuthHeader {
    #[wire(skip)]
    pub scheme: String,
    #[wire(skip)]
    pub username: Option<String>,
    #[wire(skip)]
    pub realm: Option<String>,
    #[wire(skip)]
    pub nonce: Option<String>,
    #[wire(skip)]
    pub uri: Option<String>,
    #[wire(skip)]
    pub response: Option<String>,
    #[wire(skip)]
    pub algorithm: Option<String>,
    #[wire(skip)]
    pub qop: Option<String>,
    #[wire(skip)]
    pub nc: Option<String>,
    #[wire(skip)]
    pub cnonce: Option<String>,
    #[wire(skip)]
    pub opaque: Option<String>,
    #[wire(skip)]
    pub stale: Option<bool>,
    /// GB 35114 `Capability` / `Bidirectional` signature parameters.
    #[wire(skip)]
    pub signature: Option<String>,
    #[wire(skip)]
    pub keyversion: Option<String>,
    #[wire(skip)]
    pub random1: Option<String>,
    #[wire(skip)]
    pub random2: Option<String>,
}

impl SipAuthHeader {
    pub fn parse(raw: &str) -> SipFormatResult<Self> {
        <Self as TextInspect>::parse_text(raw)
    }

    pub fn is_gb35114(&self) -> bool {
        self.scheme.eq_ignore_ascii_case("Capability")
            || self.scheme.eq_ignore_ascii_case("Bidirectional")
    }
}

impl TextInspect for SipAuthHeader {
    type Error = SipFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(c: &mut C) -> SipFormatResult<Self> {
        let f = &Self::F;
        let full = c.remaining_str();
        let trimmed = full.trim();
        let (scheme, rest) =
            trimmed
                .split_once(char::is_whitespace)
                .ok_or(SipFormatError::InvalidHeader {
                    header: "Authorization",
                })?;
        c.record_str(f.scheme, scheme);
        let mut out = Self {
            scheme: scheme.to_owned(),
            username: None,
            realm: None,
            nonce: None,
            uri: None,
            response: None,
            algorithm: None,
            qop: None,
            nc: None,
            cnonce: None,
            opaque: None,
            stale: None,
            signature: None,
            keyversion: None,
            random1: None,
            random2: None,
        };
        for (idx, (k_slice, v_slice)) in parse_auth_param_slices(rest).into_iter().enumerate() {
            c.record_str_indexed(f.param, idx as u32, k_slice);
            let k = k_slice.to_ascii_lowercase();
            let v = v_slice.to_owned();
            match k.as_str() {
                "username" => out.username = Some(v),
                "realm" => out.realm = Some(v),
                "nonce" => out.nonce = Some(v),
                "uri" => out.uri = Some(v),
                "response" => out.response = Some(v),
                "algorithm" => out.algorithm = Some(v),
                "qop" => out.qop = Some(v),
                "nc" => out.nc = Some(v),
                "cnonce" => out.cnonce = Some(v),
                "opaque" => out.opaque = Some(v),
                "stale" => out.stale = Some(v.eq_ignore_ascii_case("true")),
                "signature" => out.signature = Some(v),
                "keyversion" => out.keyversion = Some(v),
                "random1" => out.random1 = Some(v),
                "random2" => out.random2 = Some(v),
                _ => {}
            }
        }
        c.take_bytes(full.len())?;
        Ok(out)
    }
}

impl fmt::Debug for SipAuthHeader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SipAuthHeader")
            .field("scheme", &self.scheme)
            .field("username", &self.username)
            .field("realm", &self.realm)
            .field("algorithm", &self.algorithm)
            .field("qop", &self.qop)
            .field("nonce", &self.nonce.as_ref().map(|_| "[redacted]"))
            .field("response", &self.response.as_ref().map(|_| "[redacted]"))
            .field("cnonce", &self.cnonce.as_ref().map(|_| "[redacted]"))
            .field("opaque", &self.opaque.as_ref().map(|_| "[redacted]"))
            .field("signature", &self.signature.as_ref().map(|_| "[redacted]"))
            .finish()
    }
}

fn parse_auth_param_slices(input: &str) -> Vec<(&str, &str)> {
    let mut out = Vec::new();
    let mut rest = input.trim();
    while !rest.is_empty() {
        let Some((k, after_eq)) = rest.split_once('=') else {
            break;
        };
        let key = k.trim().trim_start_matches(',').trim();
        let after_eq = after_eq.trim_start();
        let (val, tail) = if let Some(inner) = after_eq.strip_prefix('"') {
            if let Some(end) = inner.find('"') {
                (&inner[..end], &inner[end + 1..])
            } else {
                (inner, "")
            }
        } else if let Some((v, t)) = after_eq.split_once(',') {
            (v.trim(), t)
        } else {
            (after_eq.trim(), "")
        };
        if !key.is_empty() {
            out.push((key, val));
        }
        rest = tail.trim_start_matches(',').trim_start();
    }
    out
}

/// Top-level parsed SIP request or response.
#[derive(Clone, PartialEq, Eq)]
pub enum SipStartLine {
    Request {
        method: SipMethod,
        uri: SipUri,
        version: String,
    },
    Response {
        version: String,
        status_code: u16,
        reason: String,
    },
}

impl fmt::Debug for SipStartLine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Request {
                method,
                uri,
                version,
            } => f
                .debug_struct("Request")
                .field("method", method)
                .field("uri", uri)
                .field("version", version)
                .finish(),
            Self::Response {
                version,
                status_code,
                reason,
            } => f
                .debug_struct("Response")
                .field("version", version)
                .field("status_code", status_code)
                .field("reason", reason)
                .finish(),
        }
    }
}

/// Parsed SIP request or response message.
#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "sip_message", spec = media_standards::RFC3261, syntax = "7")]
#[wire_transient(start_line, doc = "SIP request line or response status line.")]
#[wire_scope(header, doc = "Single SIP header line.")]
#[wire_transient(header_name, doc = "Case-insensitive SIP header field name.")]
#[wire_transient(header_value, doc = "SIP header field value.")]
#[wire_transient(body, doc = "Raw SIP message body payload.")]
pub struct SipMessage {
    #[wire(skip)]
    pub start_line: SipStartLine,
    #[wire(skip)]
    pub headers: Vec<SipHeader>,
    #[wire(skip)]
    pub body: String,
}

impl fmt::Debug for SipMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let safe_headers: Vec<(&str, &str)> = self
            .headers
            .iter()
            .map(|h| {
                let redacted = h.name.eq_ignore_ascii_case("authorization")
                    || h.name.eq_ignore_ascii_case("www-authenticate")
                    || h.name.eq_ignore_ascii_case("proxy-authorization");
                (
                    h.name.as_str(),
                    if redacted {
                        "[redacted]"
                    } else {
                        h.value.as_str()
                    },
                )
            })
            .collect();
        f.debug_struct("SipMessage")
            .field("start_line", &self.start_line)
            .field("headers", &safe_headers)
            .field("body_len", &self.body.len())
            .finish()
    }
}

impl SipMessage {
    pub fn request(method: SipMethod, uri: SipUri) -> Self {
        Self {
            start_line: SipStartLine::Request {
                method,
                uri,
                version: "SIP/2.0".to_owned(),
            },
            headers: Vec::new(),
            body: String::new(),
        }
    }

    pub fn response(status_code: u16, reason: impl Into<String>) -> Self {
        Self {
            start_line: SipStartLine::Response {
                version: "SIP/2.0".to_owned(),
                status_code,
                reason: reason.into(),
            },
            headers: Vec::new(),
            body: String::new(),
        }
    }

    pub fn with_header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push(SipHeader::new(name, value));
        self
    }

    pub fn try_with_header(
        mut self,
        name: impl Into<String>,
        value: impl Into<String>,
    ) -> SipFormatResult<Self> {
        self.headers.push(SipHeader::try_new(name, value)?);
        Ok(self)
    }

    pub fn with_body(mut self, content_type: &str, body: impl Into<String>) -> Self {
        let body = body.into();
        self.headers.retain(|h| {
            !h.name.eq_ignore_ascii_case("content-type") && !is_content_length(&h.name)
        });
        self.headers
            .push(SipHeader::new("Content-Type", content_type));
        self.headers
            .push(SipHeader::new("Content-Length", body.len().to_string()));
        self.body = body;
        self
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|h| h.name.eq_ignore_ascii_case(name))
            .map(|h| h.value.as_str())
    }

    pub fn headers_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.headers
            .iter()
            .filter(move |h| h.name.eq_ignore_ascii_case(name))
            .map(|h| h.value.as_str())
    }

    pub fn call_id(&self) -> Option<&str> {
        self.header("Call-ID").or_else(|| self.header("i"))
    }

    pub fn cseq(&self) -> SipFormatResult<SipCSeq> {
        let raw = self
            .header("CSeq")
            .ok_or(SipFormatError::MissingHeader { header: "CSeq" })?;
        SipCSeq::parse(raw)
    }

    pub fn via(&self) -> SipFormatResult<SipVia> {
        let raw = self
            .header("Via")
            .or_else(|| self.header("v"))
            .ok_or(SipFormatError::MissingHeader { header: "Via" })?;
        SipVia::parse(raw)
    }

    pub fn from_addr(&self) -> SipFormatResult<SipAddress> {
        let raw = self
            .header("From")
            .or_else(|| self.header("f"))
            .ok_or(SipFormatError::MissingHeader { header: "From" })?;
        SipAddress::parse(raw)
    }

    pub fn to_addr(&self) -> SipFormatResult<SipAddress> {
        let raw = self
            .header("To")
            .or_else(|| self.header("t"))
            .ok_or(SipFormatError::MissingHeader { header: "To" })?;
        SipAddress::parse(raw)
    }

    pub fn contact(&self) -> SipFormatResult<Option<SipAddress>> {
        self.header("Contact")
            .or_else(|| self.header("m"))
            .map(SipAddress::parse)
            .transpose()
    }

    pub fn expires(&self) -> Option<u32> {
        self.header("Expires")
            .and_then(|v| v.trim().parse::<u32>().ok())
    }

    pub fn content_type(&self) -> Option<&str> {
        self.header("Content-Type").or_else(|| self.header("c"))
    }

    pub fn authorization(&self) -> SipFormatResult<Option<SipAuthHeader>> {
        self.header("Authorization")
            .map(SipAuthHeader::parse)
            .transpose()
    }

    pub fn www_authenticate(&self) -> SipFormatResult<Option<SipAuthHeader>> {
        self.header("WWW-Authenticate")
            .map(SipAuthHeader::parse)
            .transpose()
    }

    /// Validate every field at the final serialization boundary, including headers added
    /// through a builder or modified after construction.
    pub fn try_to_wire_string(&self) -> SipFormatResult<String> {
        if self.body.len() > MAX_SIP_CONTENT_LENGTH {
            return Err(SipFormatError::ContentLengthTooLarge {
                len: self.body.len(),
                limit: MAX_SIP_CONTENT_LENGTH,
            });
        }
        let mut out = String::with_capacity(256 + self.body.len());
        match &self.start_line {
            SipStartLine::Request {
                method,
                uri,
                version,
            } => {
                if contains_ctl(version) {
                    return Err(SipFormatError::InvalidStartLine);
                }
                out.push_str(method.as_str());
                out.push(' ');
                out.push_str(&uri.try_to_wire_string()?);
                out.push(' ');
                out.push_str(version);
                out.push_str("\r\n");
            }
            SipStartLine::Response {
                version,
                status_code,
                reason,
            } => {
                if contains_ctl(version) || contains_ctl(reason) {
                    return Err(SipFormatError::InvalidStartLine);
                }
                out.push_str(version);
                out.push(' ');
                out.push_str(&status_code.to_string());
                out.push(' ');
                out.push_str(reason);
                out.push_str("\r\n");
            }
        }
        let mut has_cl = false;
        for h in &self.headers {
            if h.name.trim().is_empty()
                || h.name.contains(':')
                || contains_ctl(&h.name)
                || contains_ctl(&h.value)
            {
                return Err(SipFormatError::InvalidHeader { header: "line" });
            }
            if is_content_length(h.name.trim()) {
                parse_content_length(&h.value, Some(self.body.len()))?;
                if has_cl {
                    continue;
                }
                has_cl = true;
            }
            out.push_str(&h.name);
            out.push_str(": ");
            out.push_str(&h.value);
            out.push_str("\r\n");
        }
        if !has_cl {
            out.push_str("Content-Length: ");
            out.push_str(&self.body.len().to_string());
            out.push_str("\r\n");
        }
        out.push_str("\r\n");
        out.push_str(&self.body);
        Ok(out)
    }

    pub fn decode_text<'a, C: TextCursor<'a>>(c: &mut C, input: &'a str) -> SipFormatResult<Self> {
        let f = &Self::F;
        let sep_pos = input
            .find("\r\n\r\n")
            .ok_or(SipFormatError::InvalidStartLine)?;
        if sep_pos > MAX_SIP_HEADER_BYTES {
            return Err(SipFormatError::HeaderTooLarge {
                limit: MAX_SIP_HEADER_BYTES,
            });
        }
        validate_header_crlf(&input.as_bytes()[..sep_pos])?;
        let start_offset = c.current_offset();
        let start_raw = c.next_line().ok_or(SipFormatError::InvalidStartLine)?;
        c.record_str(f.start_line, start_raw);
        let start_line = parse_start_line(start_raw)?;

        let mut headers = Vec::new();
        let mut content_length: Option<usize> = None;
        let mut idx = 0u32;
        let mut saw_blank = false;
        while let Some(line) = c.next_line() {
            if line.is_empty() {
                saw_blank = true;
                break;
            }
            if c.current_offset().saturating_sub(start_offset) > MAX_SIP_HEADER_BYTES + 4 {
                return Err(SipFormatError::HeaderTooLarge {
                    limit: MAX_SIP_HEADER_BYTES,
                });
            }
            if idx as usize >= MAX_SIP_HEADERS {
                return Err(SipFormatError::TooManyHeaders {
                    limit: MAX_SIP_HEADERS,
                });
            }
            let (name, value) = c.scope_str_indexed(f.header, idx, line, |hc| {
                let (raw_name, raw_value) = line
                    .split_once(':')
                    .ok_or(SipFormatError::InvalidHeader { header: "line" })?;
                let name = raw_name.trim();
                let value = raw_value.trim();
                if name.is_empty() {
                    return Err(SipFormatError::InvalidHeader { header: "name" });
                }
                hc.record_str(f.header_name, name);
                if is_content_length(name) {
                    content_length = Some(hc.try_map_uint_str(f.header_value, value, |tok| {
                        let parsed = parse_content_length(tok, content_length)?;
                        Ok::<_, SipFormatError>((parsed as u64, parsed))
                    })?);
                } else if !value.is_empty() {
                    hc.record_str(f.header_value, value);
                }
                Ok::<_, SipFormatError>((name, value))
            })?;
            headers.push(SipHeader::new(name, value));
            idx = idx.saturating_add(1);
        }
        if !saw_blank {
            return Err(SipFormatError::InvalidStartLine);
        }

        let remaining_len = c.remaining_str().len();
        let expected_len = content_length.unwrap_or(remaining_len);
        if remaining_len < expected_len {
            return Err(SipFormatError::BodyTruncated {
                expected: expected_len,
                actual: remaining_len,
            });
        }
        if remaining_len > expected_len {
            return Err(SipFormatError::TrailingBytes {
                remaining: remaining_len - expected_len,
            });
        }
        let body = c.take_bytes(expected_len)?;
        if !body.is_empty() {
            c.record_str(f.body, body);
        }
        Ok(Self {
            start_line,
            headers,
            body: body.to_owned(),
        })
    }
}

fn parse_start_line(line: &str) -> SipFormatResult<SipStartLine> {
    if let Some(rest) = line.strip_prefix("SIP/2.0 ") {
        let (code_str, reason) = rest.split_once(' ').unwrap_or((rest, ""));
        let status_code = code_str
            .parse::<u16>()
            .map_err(|_| SipFormatError::InvalidStatusCode)?;
        if !(100..=699).contains(&status_code) {
            return Err(SipFormatError::InvalidStatusCode);
        }
        return Ok(SipStartLine::Response {
            version: "SIP/2.0".to_owned(),
            status_code,
            reason: reason.to_owned(),
        });
    }
    let mut parts = line.split(' ');
    let method_str = parts.next().ok_or(SipFormatError::InvalidStartLine)?;
    let uri_str = parts.next().ok_or(SipFormatError::InvalidStartLine)?;
    let version = parts.next().ok_or(SipFormatError::InvalidStartLine)?;
    if parts.next().is_some() || version != "SIP/2.0" {
        return Err(SipFormatError::InvalidStartLine);
    }
    let method = SipMethod::parse(method_str)?;
    let uri = SipUri::parse(uri_str)?;
    Ok(SipStartLine::Request {
        method,
        uri,
        version: version.to_owned(),
    })
}

impl TextInspect for SipMessage {
    type Error = SipFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(c: &mut C) -> SipFormatResult<Self> {
        let input = c.remaining_str();
        Self::decode_text(c, input)
    }
}

/// RFC 5626 §3.5.1 transport keep-alives, outside SIP messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SipKeepAlive {
    Ping,
    Pong,
}

impl SipKeepAlive {
    pub const fn as_bytes(self) -> &'static [u8] {
        match self {
            Self::Ping => b"\r\n\r\n",
            Self::Pong => b"\r\n",
        }
    }
}

/// Framing status for streaming SIP over TCP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SipFrameStatus {
    NeedMoreData,
    KeepAlive(SipKeepAlive),
    Frame { len: usize },
}

/// Inspect a TCP receive buffer for one complete SIP message (`\r\n\r\n` + `Content-Length`).
pub fn extract_sip_frame(buf: &[u8]) -> SipFormatResult<SipFrameStatus> {
    // RFC 3261 §7.5 allows leading CRLFs. Keep an ambiguous prefix until
    // another byte distinguishes a single CRLF from a split ping.
    let ping = SipKeepAlive::Ping.as_bytes();
    if buf.starts_with(ping) {
        return Ok(SipFrameStatus::KeepAlive(SipKeepAlive::Ping));
    }
    if ping.starts_with(buf) {
        return Ok(SipFrameStatus::NeedMoreData);
    }
    if buf.starts_with(SipKeepAlive::Pong.as_bytes()) {
        return Ok(SipFrameStatus::KeepAlive(SipKeepAlive::Pong));
    }
    let search_end = buf.len().min(MAX_SIP_HEADER_BYTES + 4);
    let Some(sep_pos) = buf[..search_end].windows(4).position(|w| w == b"\r\n\r\n") else {
        if buf.len() > MAX_SIP_HEADER_BYTES + 4 {
            return Err(SipFormatError::HeaderTooLarge {
                limit: MAX_SIP_HEADER_BYTES,
            });
        }
        return Ok(SipFrameStatus::NeedMoreData);
    };
    if sep_pos > MAX_SIP_HEADER_BYTES {
        return Err(SipFormatError::HeaderTooLarge {
            limit: MAX_SIP_HEADER_BYTES,
        });
    }
    let header_bytes = &buf[..sep_pos];
    validate_header_crlf(header_bytes)?;
    let header_str = std::str::from_utf8(header_bytes).map_err(|_| SipFormatError::InvalidUtf8)?;
    let mut content_length: Option<usize> = None;
    for (idx, line) in header_str.split("\r\n").skip(1).enumerate() {
        if idx >= MAX_SIP_HEADERS {
            return Err(SipFormatError::TooManyHeaders {
                limit: MAX_SIP_HEADERS,
            });
        }
        if let Some((name, val)) = line.split_once(':') {
            let n = name.trim();
            if is_content_length(n) {
                content_length = Some(parse_content_length(val, content_length)?);
            }
        }
    }
    let cl = content_length.ok_or(SipFormatError::MissingHeader {
        header: "Content-Length",
    })?;
    let total = sep_pos + 4 + cl;
    if buf.len() < total {
        Ok(SipFrameStatus::NeedMoreData)
    } else {
        Ok(SipFrameStatus::Frame { len: total })
    }
}
