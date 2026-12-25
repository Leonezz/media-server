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

impl SipHeader {
    pub fn new(name: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            value: value.into(),
        }
    }
}

/// Parsed SIP `Via` header (first/top hop).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SipVia {
    pub transport: String,
    pub host: String,
    pub port: Option<u16>,
    pub branch: Option<String>,
    pub received: Option<String>,
    pub rport: Option<Option<u16>>,
}

impl SipVia {
    pub fn parse(raw: &str) -> SipFormatResult<Self> {
        let trimmed = raw.trim();
        let (proto_part, rest) = trimmed
            .split_once(char::is_whitespace)
            .ok_or(SipFormatError::InvalidHeader { header: "Via" })?;
        let transport = proto_part
            .rsplit('/')
            .next()
            .filter(|t| !t.is_empty())
            .ok_or(SipFormatError::InvalidHeader { header: "Via" })?
            .to_ascii_uppercase();
        let mut parts = rest.trim().split(';');
        let sent_by = parts
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or(SipFormatError::InvalidHeader { header: "Via" })?;
        let (host, port) = parse_sent_by(sent_by)?;
        let mut branch = None;
        let mut received = None;
        let mut rport = None;
        for param in parts {
            let p = param.trim();
            if p.is_empty() {
                continue;
            }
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
        Ok(Self {
            transport,
            host,
            port,
            branch,
            received,
            rport,
        })
    }
}

fn parse_sent_by(raw: &str) -> SipFormatResult<(String, Option<u16>)> {
    if let Some(rest) = raw.strip_prefix('[') {
        let (addr, tail) = rest
            .split_once(']')
            .ok_or(SipFormatError::InvalidHeader { header: "Via" })?;
        let port = if tail.is_empty() {
            None
        } else if let Some(p) = tail.strip_prefix(':') {
            Some(
                p.parse::<u16>()
                    .map_err(|_| SipFormatError::InvalidHeader { header: "Via" })?,
            )
        } else {
            return Err(SipFormatError::InvalidHeader { header: "Via" });
        };
        return Ok((addr.to_owned(), port));
    }
    if let Some((h, p)) = raw.rsplit_once(':')
        && !h.contains(':')
    {
        return Ok((
            h.to_owned(),
            Some(
                p.parse::<u16>()
                    .map_err(|_| SipFormatError::InvalidHeader { header: "Via" })?,
            ),
        ));
    }
    Ok((raw.to_owned(), None))
}

/// Parsed `From` / `To` / `Contact` address header with optional `tag`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SipAddress {
    pub display_name: Option<String>,
    pub uri: SipUri,
    pub tag: Option<String>,
}

impl SipAddress {
    pub fn parse(raw: &str) -> SipFormatResult<Self> {
        let trimmed = raw.trim();
        let (display_name, uri_str, params_str) = if let Some(lt) = trimmed.find('<') {
            let gt = trimmed[lt..]
                .find('>')
                .map(|i| lt + i)
                .ok_or(SipFormatError::InvalidHeader { header: "Address" })?;
            let dn = trimmed[..lt].trim().trim_matches('"');
            let display_name = (!dn.is_empty()).then(|| dn.to_owned());
            (display_name, &trimmed[lt + 1..gt], &trimmed[gt + 1..])
        } else if let Some((u, p)) = trimmed.split_once(';') {
            (None, u.trim(), p)
        } else {
            (None, trimmed, "")
        };
        let uri = SipUri::parse(uri_str)?;
        let mut tag = None;
        for param in params_str.split(';') {
            if let Some((k, v)) = param.trim().split_once('=')
                && k.trim().eq_ignore_ascii_case("tag")
            {
                tag = Some(v.trim().trim_matches('"').to_owned());
            }
        }
        Ok(Self {
            display_name,
            uri,
            tag,
        })
    }
}

/// Parsed `CSeq` header (`<num> <METHOD>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SipCSeq {
    pub number: u32,
    pub method: SipMethod,
}

impl SipCSeq {
    pub fn parse(raw: &str) -> SipFormatResult<Self> {
        let mut parts = raw.split_whitespace();
        let num_str = parts
            .next()
            .ok_or(SipFormatError::InvalidHeader { header: "CSeq" })?;
        let method_str = parts
            .next()
            .ok_or(SipFormatError::InvalidHeader { header: "CSeq" })?;
        if parts.next().is_some() {
            return Err(SipFormatError::InvalidHeader { header: "CSeq" });
        }
        let number = num_str
            .parse::<u32>()
            .map_err(|_| SipFormatError::InvalidHeader { header: "CSeq" })?;
        let method = SipMethod::parse(method_str)?;
        Ok(Self { number, method })
    }
}

impl fmt::Display for SipCSeq {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {}", self.number, self.method.as_str())
    }
}

/// Parsed `Authorization` / `WWW-Authenticate` parameters (Digest and GB 35114 Capability/Bidirectional).
/// Secret fields (`nonce`, `response`, `cnonce`, `opaque`, `signature`) are redacted in `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct SipAuthHeader {
    pub scheme: String,
    pub username: Option<String>,
    pub realm: Option<String>,
    pub nonce: Option<String>,
    pub uri: Option<String>,
    pub response: Option<String>,
    pub algorithm: Option<String>,
    pub qop: Option<String>,
    pub nc: Option<String>,
    pub cnonce: Option<String>,
    pub opaque: Option<String>,
    pub stale: Option<bool>,
    /// GB 35114 `Capability` / `Bidirectional` signature parameters.
    pub signature: Option<String>,
    pub keyversion: Option<String>,
    pub random1: Option<String>,
    pub random2: Option<String>,
}

impl SipAuthHeader {
    pub fn parse(raw: &str) -> SipFormatResult<Self> {
        let trimmed = raw.trim();
        let (scheme, rest) =
            trimmed
                .split_once(char::is_whitespace)
                .ok_or(SipFormatError::InvalidHeader {
                    header: "Authorization",
                })?;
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
        for (k, v) in parse_auth_params(rest) {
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
        Ok(out)
    }

    pub fn is_gb35114(&self) -> bool {
        self.scheme.eq_ignore_ascii_case("Capability")
            || self.scheme.eq_ignore_ascii_case("Bidirectional")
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

fn parse_auth_params(input: &str) -> Vec<(String, String)> {
    let mut out = Vec::new();
    let mut rest = input.trim();
    while !rest.is_empty() {
        let Some((k, after_eq)) = rest.split_once('=') else {
            break;
        };
        let key = k.trim().trim_start_matches(',').trim().to_ascii_lowercase();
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
            out.push((key, val.to_owned()));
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

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "sip_message")]
#[wire_transient(start_line)]
#[wire_transient(header)]
#[wire_transient(header_name)]
#[wire_transient(header_value)]
#[wire_transient(body)]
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

    pub fn with_body(mut self, content_type: &str, body: impl Into<String>) -> Self {
        let body = body.into();
        self.headers.retain(|h| {
            !h.name.eq_ignore_ascii_case("content-type")
                && !h.name.eq_ignore_ascii_case("content-length")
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

    pub fn to_wire_string(&self) -> String {
        let mut out = String::with_capacity(256 + self.body.len());
        match &self.start_line {
            SipStartLine::Request {
                method,
                uri,
                version,
            } => {
                out.push_str(method.as_str());
                out.push(' ');
                out.push_str(&uri.to_wire_string());
                out.push(' ');
                out.push_str(version);
                out.push_str("\r\n");
            }
            SipStartLine::Response {
                version,
                status_code,
                reason,
            } => {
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
            if h.name.eq_ignore_ascii_case("content-length") || h.name.eq_ignore_ascii_case("l") {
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
        out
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
        let head = &input[..sep_pos];
        let body_start = sep_pos + 4;
        let mut lines = head.split("\r\n");
        let start_raw = lines.next().ok_or(SipFormatError::InvalidStartLine)?;
        let start_line = parse_start_line(start_raw)?;
        c.record_str(f.start_line, start_raw);

        let mut headers = Vec::new();
        let mut content_length: Option<usize> = None;
        for (idx, line) in lines.enumerate() {
            if idx >= MAX_SIP_HEADERS {
                return Err(SipFormatError::TooManyHeaders {
                    limit: MAX_SIP_HEADERS,
                });
            }
            let (name, value) = line
                .split_once(':')
                .ok_or(SipFormatError::InvalidHeader { header: "line" })?;
            let name = name.trim();
            let value = value.trim();
            if name.is_empty() {
                return Err(SipFormatError::InvalidHeader { header: "name" });
            }
            if name.eq_ignore_ascii_case("content-length") || name.eq_ignore_ascii_case("l") {
                let cl = value
                    .parse::<usize>()
                    .map_err(|_| SipFormatError::InvalidHeader {
                        header: "Content-Length",
                    })?;
                if cl > MAX_SIP_CONTENT_LENGTH {
                    return Err(SipFormatError::ContentLengthTooLarge {
                        len: cl,
                        limit: MAX_SIP_CONTENT_LENGTH,
                    });
                }
                content_length = Some(cl);
            }
            c.scope_str_indexed(f.header, idx as u32, line, |hc| {
                hc.record_str(f.header_name, name);
                if !value.is_empty() {
                    hc.record_str(f.header_value, value);
                }
                Ok::<_, SipFormatError>(())
            })?;
            headers.push(SipHeader::new(name, value));
        }

        let body_slice = &input[body_start..];
        let expected_len = content_length.unwrap_or(body_slice.len());
        if body_slice.len() < expected_len {
            return Err(SipFormatError::BodyTruncated {
                expected: expected_len,
                actual: body_slice.len(),
            });
        }
        if body_slice.len() > expected_len {
            return Err(SipFormatError::TrailingBytes {
                remaining: body_slice.len() - expected_len,
            });
        }
        let body = &body_slice[..expected_len];
        if !body.is_empty() {
            c.record_str(f.body, body);
        }
        c.take_bytes(input.len())?;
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

/// Framing status for streaming SIP over TCP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SipFrameStatus {
    NeedMoreData,
    Frame { len: usize },
}

/// Inspect a TCP receive buffer for one complete SIP message (`\r\n\r\n` + `Content-Length`).
pub fn extract_sip_frame(buf: &[u8]) -> SipFormatResult<SipFrameStatus> {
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
    let header_str =
        std::str::from_utf8(&buf[..sep_pos]).map_err(|_| SipFormatError::InvalidUtf8)?;
    let mut content_length = 0usize;
    for (idx, line) in header_str.split("\r\n").skip(1).enumerate() {
        if idx >= MAX_SIP_HEADERS {
            return Err(SipFormatError::TooManyHeaders {
                limit: MAX_SIP_HEADERS,
            });
        }
        if let Some((name, val)) = line.split_once(':') {
            let n = name.trim();
            if n.eq_ignore_ascii_case("content-length") || n.eq_ignore_ascii_case("l") {
                let cl =
                    val.trim()
                        .parse::<usize>()
                        .map_err(|_| SipFormatError::InvalidHeader {
                            header: "Content-Length",
                        })?;
                if cl > MAX_SIP_CONTENT_LENGTH {
                    return Err(SipFormatError::ContentLengthTooLarge {
                        len: cl,
                        limit: MAX_SIP_CONTENT_LENGTH,
                    });
                }
                content_length = cl;
            }
        }
    }
    let total = sep_pos + 4 + content_length;
    if buf.len() < total {
        Ok(SipFrameStatus::NeedMoreData)
    } else {
        Ok(SipFrameStatus::Frame { len: total })
    }
}
