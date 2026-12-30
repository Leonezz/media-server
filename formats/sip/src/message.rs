//! RFC 3261 SIP message framing, single-cursor `TextInspect`, and secret-safe header types.

use std::fmt;

use wire_codec::{
    FieldSpec, InspectLabel, StructSchema, TextCursor, TextInspect, ValueKey, WireSchema,
};

use crate::{
    errors::{SipFormatError, SipFormatResult},
    id::{SipUri, split_host_port},
};

const SIP_VERSION: &str = "SIP/2.0";

pub const MAX_SIP_HEADER_BYTES: usize = 8 * 1024;
pub const MAX_SIP_HEADERS: usize = 64;
pub const MAX_SIP_CONTENT_LENGTH: usize = 64 * 1024;

macro_rules! sip_methods {
    ($($(#[$attr:meta])* $variant:ident = $token:literal,)+) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
        #[inspect(table = "sip.method")]
        pub enum SipMethod {
            $(
                $(#[$attr])*
                #[inspect(value = $token)]
                $variant,
            )+
        }

        impl SipMethod {
            pub fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $token,)+
                }
            }

            pub fn parse(raw: &str) -> SipFormatResult<Self> {
                match raw {
                    $($token => Ok(Self::$variant),)+
                    _ => Err(SipFormatError::UnsupportedMethod),
                }
            }
        }
    };
}

sip_methods! {
    /// Create, refresh, remove or query address bindings.
    #[inspect(spec = media_standards::RFC3261, clause = "10")]
    Register = "REGISTER",
    /// Establish or modify a session.
    #[inspect(spec = media_standards::RFC3261, clause = "13")]
    Invite = "INVITE",
    /// Acknowledge a final response to INVITE.
    #[inspect(spec = media_standards::RFC3261, clause = "13")]
    Ack = "ACK",
    /// Terminate an established dialog's session.
    #[inspect(spec = media_standards::RFC3261, clause = "15")]
    Bye = "BYE",
    /// Request cancellation of a pending request.
    #[inspect(spec = media_standards::RFC3261, clause = "9")]
    Cancel = "CANCEL",
    /// Deliver a message, including a GB/T 28181 device query or response.
    #[inspect(spec = media_standards::GB_T_28181_2022, clause = "9.5.1")]
    Message = "MESSAGE",
    /// Carry application information within a dialog.
    #[inspect(spec = media_standards::RFC3261, clause = "27.4")]
    Info = "INFO",
    /// Request or update an event subscription.
    #[inspect(spec = media_standards::GB_T_28181_2022, clause = "9.11.1")]
    Subscribe = "SUBSCRIBE",
    /// Report the state of a subscribed event.
    #[inspect(spec = media_standards::GB_T_28181_2022, clause = "9.11.2")]
    Notify = "NOTIFY",
    /// Query capabilities without establishing a session.
    #[inspect(spec = media_standards::RFC3261, clause = "11")]
    Options = "OPTIONS",
}

// Only grammars with ASCII-insensitive tokens use this projection. Keep
// unknown extensions verbatim and never change the parser's input or span.
pub(super) fn ascii_code<'a, C: TextCursor<'a>>(field: FieldSpec, token: &'a str) -> &'a str {
    if C::TRACING
        && let Some(table) = field.descriptor().semantics.values
        && table.lookup_text(token).is_none()
    {
        for entry in table.entries() {
            if let ValueKey::Text(key) = entry.key
                && key.eq_ignore_ascii_case(token)
            {
                return key;
            }
        }
    }
    token
}

fn record_name<'a, C: TextCursor<'a>>(
    c: &mut C,
    field: FieldSpec,
    raw: &'a str,
) -> SipFormatResult<()> {
    c.try_map_token(field, raw, ascii_code::<C>(field, raw), |_| Ok(()))
}

// RFC 3261 section 20 names and the compact spellings from 25.1.
// A later extension stays visible as an unrecognized token.
wire_codec::value_table! {
    HeaderName, "sip.header_name", media_standards::RFC3261, "25.1",
    [
        (Text("Accept"), Assigned, "Accept", "Media types acceptable in the response."),
        (Text("Accept-Encoding"), Assigned, "Accept-Encoding", "Content codings acceptable in the response."),
        (Text("Accept-Language"), Assigned, "Accept-Language", "Languages preferred for the response."),
        (Text("Alert-Info"), Assigned, "Alert-Info", "Alternative alerting signal for an incoming or outgoing call."),
        (Text("Allow"), Assigned, "Allow", "Methods supported by the sender."),
        (Text("Authentication-Info"), Assigned, "Authentication-Info", "Authentication information about a successful request."),
        (Text("Authorization"), Assigned, "Authorization", "Credentials for the user agent server."),
        (Text("CSeq"), Assigned, "CSeq", "Request sequence number and method."),
        (Text("Call-ID"), Assigned, "Call-ID", "Identifier shared by messages in a dialog or registration."),
        (Text("Call-Info"), Assigned, "Call-Info", "URIs conveying additional information about a party."),
        (Text("Contact"), Assigned, "Contact", "URI at which this party can be reached."),
        (Text("Content-Disposition"), Assigned, "Content-Disposition", "How to handle the message body."),
        (Text("Content-Encoding"), Assigned, "Content-Encoding", "Coding applied to the message body."),
        (Text("Content-Language"), Assigned, "Content-Language", "Language of the message body."),
        (Text("Content-Length"), Assigned, "Content-Length", "Message body length in octets."),
        (Text("Content-Type"), Assigned, "Content-Type", "Media type of the message body."),
        (Text("Date"), Assigned, "Date", "Message creation time."),
        (Text("Error-Info"), Assigned, "Error-Info", "URIs giving further information about an error."),
        (Text("Expires"), Assigned, "Expires", "Validity interval for the request or response."),
        (Text("From"), Assigned, "From", "Logical originator of the request."),
        (Text("In-Reply-To"), Assigned, "In-Reply-To", "Call identifiers of requests related to this call."),
        (Text("MIME-Version"), Assigned, "MIME-Version", "MIME protocol version used for the message."),
        (Text("Max-Forwards"), Assigned, "Max-Forwards", "Remaining forwarding hops."),
        (Text("Min-Expires"), Assigned, "Min-Expires", "Minimum acceptable expiration interval."),
        (Text("Organization"), Assigned, "Organization", "Organization of the originating user."),
        (Text("Priority"), Assigned, "Priority", "Urgency assigned to the request."),
        (Text("Proxy-Authenticate"), Assigned, "Proxy-Authenticate", "Authentication challenge issued by a proxy."),
        (Text("Proxy-Authorization"), Assigned, "Proxy-Authorization", "Credentials submitted to a proxy."),
        (Text("Proxy-Require"), Assigned, "Proxy-Require", "Extensions required of proxy servers."),
        (Text("Record-Route"), Assigned, "Record-Route", "Proxy addresses to retain on the dialog route."),
        (Text("Reply-To"), Assigned, "Reply-To", "Address suggested for a subsequent reply."),
        (Text("Require"), Assigned, "Require", "Extensions required of the receiving user agent."),
        (Text("Retry-After"), Assigned, "Retry-After", "Suggested delay before retrying."),
        (Text("Route"), Assigned, "Route", "Next hops to visit when routing the request."),
        (Text("Server"), Assigned, "Server", "Software processing the request as a server."),
        (Text("Subject"), Assigned, "Subject", "Short description of the session."),
        (Text("Supported"), Assigned, "Supported", "Extensions supported by the sender."),
        (Text("Timestamp"), Assigned, "Timestamp", "Originator timestamp and optional response delay."),
        (Text("To"), Assigned, "To", "Intended recipient of the request."),
        (Text("Unsupported"), Assigned, "Unsupported", "Required extensions the server does not support."),
        (Text("User-Agent"), Assigned, "User-Agent", "Software originating the request."),
        (Text("Via"), Assigned, "Via", "Transport and return route through a hop."),
        (Text("WWW-Authenticate"), Assigned, "WWW-Authenticate", "Authentication challenge issued by the server."),
        (Text("Warning"), Assigned, "Warning", "Additional information about a response."),
        (Text("c"), Assigned, "Content-Type", "Compact form of Content-Type."),
        (Text("e"), Assigned, "Content-Encoding", "Compact form of Content-Encoding."),
        (Text("f"), Assigned, "From", "Compact form of From."),
        (Text("i"), Assigned, "Call-ID", "Compact form of Call-ID."),
        (Text("k"), Assigned, "Supported", "Compact form of Supported."),
        (Text("l"), Assigned, "Content-Length", "Compact form of Content-Length."),
        (Text("m"), Assigned, "Contact", "Compact form of Contact."),
        (Text("s"), Assigned, "Subject", "Compact form of Subject."),
        (Text("t"), Assigned, "To", "Compact form of To."),
        (Text("v"), Assigned, "Via", "Compact form of Via."),
    ]
}

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name="sip_header",spec=media_standards::RFC3261,syntax="7.3")]
pub struct SipHeader {
    /// Case-insensitive SIP header field name.
    #[wire(rename = "header_name", values = HeaderName)]
    pub name: String,
    /// Grammar selected by header_name. Content-Length is a byte count and other headers are parsed on demand.
    #[wire(rename = "header_value", domain = Contextual)]
    pub value: String,
}

impl fmt::Debug for SipHeader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SipHeader")
            .field("name", &self.name)
            .field("value_len", &self.value.len())
            .finish()
    }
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
    validate_content_length(content_length_digits(value)?, previous)
}

fn content_length_digits(value: &str) -> SipFormatResult<u64> {
    let value = value.trim();
    if !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err(SipFormatError::InvalidHeader {
            header: "Content-Length",
        });
    }
    value
        .parse::<u64>()
        .map_err(|_| SipFormatError::InvalidHeader {
            header: "Content-Length",
        })
}

fn validate_content_length(raw: u64, previous: Option<usize>) -> SipFormatResult<usize> {
    let len = usize::try_from(raw).map_err(|_| SipFormatError::InvalidHeader {
        header: "Content-Length",
    })?;
    if len > MAX_SIP_CONTENT_LENGTH {
        return Err(SipFormatError::ContentLengthTooLarge {
            len,
            limit: MAX_SIP_CONTENT_LENGTH,
        });
    }
    if previous.is_some_and(|prev| prev != len) {
        return Err(SipFormatError::InvalidHeader {
            header: "Content-Length",
        });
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

// These open token sets mix RFC 3261 assignments with extensions. Cite
// RFC 3261 only on its own rows. Keep the spelling used by the parser and
// the lookup table in one place, including for the GB 35114 parameters.
macro_rules! sip_tokens {
    ($ty:ident, $name:literal, [$(($symbol:ident, $key:literal, $summary:literal $(, $clause:literal)?)),+ $(,)?]) => {
        struct $ty;

        impl $ty {
            $(const $symbol: &'static str = $key;)+
        }

        impl wire_codec::InspectValues for $ty {
            const TABLE: &'static wire_codec::ValueTable = {
                use wire_codec::{RefRole, ValueInfo, ValueStatus, ValueTable};
                static TABLE: ValueTable = ValueTable::new($name, &[], &[
                    $(ValueInfo {
                        key: ValueKey::Text($ty::$symbol),
                        label: $ty::$symbol,
                        summary: Some($summary),
                        status: ValueStatus::Assigned,
                        refs: &[$(media_standards::RFC3261.reference(RefRole::ValueTable, Some($clause)))?],
                    },)+
                ]);
                &TABLE
            };
        }
    };
}

sip_tokens! {
    ViaParameter, "sip.via_parameter",
    [
        (BRANCH, "branch", "Transaction branch identifier.", "20.42"),
        (MADDR, "maddr", "Multicast destination address.", "20.42"),
        (RECEIVED, "received", "Address from which the request was received.", "20.42"),
        (RPORT, "rport", "RFC 3581 symmetric response routing request or observed source port."),
        (TTL, "ttl", "Multicast time to live.", "20.42"),
    ]
}

wire_codec::value_table! {
    ViaTransport, "sip.via_transport", media_standards::RFC3261, "25.1",
    [
        (Text("SCTP"), Assigned, "SCTP", "Stream Control Transmission Protocol."),
        (Text("TCP"), Assigned, "TCP", "Transmission Control Protocol."),
        (Text("TLS"), Assigned, "TLS", "Transport Layer Security over TCP."),
        (Text("UDP"), Assigned, "UDP", "User Datagram Protocol."),
    ]
}

/// Parsed SIP `Via` header (first/top hop).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "sip_via", spec = media_standards::RFC3261, syntax = "20.42")]
#[wire_scope(param, doc = "One semicolon-delimited Via parameter.")]
#[wire_opaque(extension, doc = "Unrecognized Via extension parameter.")]
#[wire_transient(name, values = ViaParameter, doc = "Literal parameter name before an equals sign.")]
pub struct SipVia {
    /// Transport protocol of the sending hop.
    #[wire(values = ViaTransport)]
    pub transport: String,
    /// Sent-by host name or IP literal.
    #[wire(domain = Identifier)]
    pub host: String,
    /// Optional sent-by port number.
    #[wire(domain = Identifier)]
    pub port: Option<u16>,
    /// Transaction branch identifier.
    #[wire(domain = Identifier)]
    pub branch: Option<String>,
    /// Source address observed by the receiving hop.
    #[wire(domain = Identifier)]
    pub received: Option<String>,
    /// Bare rport requests symmetric routing. In a response its value identifies the observed source port.
    #[wire(domain = Contextual)]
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
        record_name(c, f.transport, transport_slice)?;
        let transport = transport_slice.to_ascii_uppercase();
        let rest_trimmed = rest.trim();
        let mut parts = rest_trimmed.split(';');
        let sent_by = parts
            .next()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or(SipFormatError::InvalidHeader { header: "Via" })?;
        let (host_slice, port_slice) =
            split_host_port(sent_by).ok_or(SipFormatError::InvalidHeader { header: "Via" })?;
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
            c.scope_str_indexed(f.param, idx as u32, p, |pc| -> SipFormatResult<()> {
                if let Some((k, v)) = p.split_once('=') {
                    let key = k.trim();
                    let val = v.trim();
                    if key.eq_ignore_ascii_case(ViaParameter::BRANCH) {
                        record_name(pc, f.name, key)?;
                        branch = Some(pc.record_str(f.branch, val).to_owned());
                    } else if key.eq_ignore_ascii_case(ViaParameter::RECEIVED) {
                        record_name(pc, f.name, key)?;
                        received = Some(pc.record_str(f.received, val).to_owned());
                    } else if key.eq_ignore_ascii_case(ViaParameter::RPORT) {
                        record_name(pc, f.name, key)?;
                        let port = pc.try_map_uint_str(f.rport, val, |raw| {
                            let n = raw
                                .parse::<u16>()
                                .map_err(|_| SipFormatError::InvalidHeader { header: "Via" })?;
                            Ok::<_, SipFormatError>((u64::from(n), n))
                        })?;
                        rport = Some(Some(port));
                    } else {
                        pc.try_map_redacted_str(f.extension, p, |_| Ok::<_, SipFormatError>(()))?;
                    }
                } else if p.eq_ignore_ascii_case(ViaParameter::RPORT) {
                    pc.record_str(f.rport, p);
                    rport = Some(None);
                } else {
                    pc.try_map_redacted_str(f.extension, p, |_| Ok::<_, SipFormatError>(()))?;
                }
                Ok(())
            })?;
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

/// Parsed `From`, `To`, or `Contact` address header with optional `tag`.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "sip_address", spec = media_standards::RFC3261, syntax = "20.20")]
#[wire_scope(param, doc = "One address parameter outside quoted strings.")]
#[wire_opaque(extension, doc = "Additional address header parameter.")]
pub struct SipAddress {
    /// Optional display name of the addressed party.
    #[wire(domain = Text)]
    pub display_name: Option<String>,
    /// SIP or SIPS URI of the addressed party.
    #[wire(domain = Text)]
    pub uri: SipUri,
    /// Dialog tag associated with the address.
    #[wire(domain = Identifier)]
    pub tag: Option<String>,
}

impl SipAddress {
    pub fn parse(raw: &str) -> SipFormatResult<Self> {
        <Self as TextInspect>::parse_text(raw)
    }

    fn read_parameter<'a>(
        c: &mut impl TextCursor<'a>,
        param: &'a str,
    ) -> SipFormatResult<Option<&'a str>> {
        let f = Self::F;
        let (name, value) = param
            .split_once('=')
            .map_or((param, None), |(name, value)| {
                (name.trim_end(), Some(value.trim_start()))
            });
        let is_tag = name.eq_ignore_ascii_case("tag");
        let token = if param.contains('"') {
            let Some(inner) = value
                .filter(|_| !name.contains('"'))
                .and_then(|raw| quoted_content(raw, |_| {}))
            else {
                let field = if is_tag { f.tag } else { f.extension };
                return c.try_map_redacted_str(field, param, |_| {
                    Err(SipFormatError::InvalidHeader { header: "Address" })
                });
            };
            Some(inner)
        } else {
            value
        };
        if is_tag && let Some(tag) = token {
            return Ok(Some(c.record_str(f.tag, tag)));
        }
        c.try_map_redacted_str(f.extension, param, |_| Ok(None))
    }
}

impl TextInspect for SipAddress {
    type Error = SipFormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(c: &mut C) -> SipFormatResult<Self> {
        let f = &Self::F;
        let full = c.remaining_str();
        let trimmed = full.trim();
        let (display_slice, uri_str, params_str) =
            if let Some((display, address)) = split_unquoted(trimmed, b'<') {
                let (uri, params) = address
                    .split_once('>')
                    .ok_or(SipFormatError::InvalidHeader { header: "Address" })?;
                let dn = display.trim().trim_matches('"');
                let display_slice = (!dn.is_empty()).then_some(dn);
                (display_slice, uri, params)
            } else if let Some((u, p)) = trimmed.split_once(';') {
                (None, u.trim(), p)
            } else {
                (None, trimmed, "")
            };
        if let Some(dn) = display_slice {
            c.record_str(f.display_name, dn);
        }
        let uri = c.try_map_redacted_str(f.uri, uri_str, SipUri::parse)?;
        let mut tag = None;
        for (index, param) in parameters(params_str, b';')
            .filter(|p| !p.is_empty())
            .enumerate()
        {
            if let Some(value) = c.scope_str_indexed(f.param, index as u32, param, |pc| {
                Self::read_parameter(pc, param)
            })? {
                tag = Some(value.to_owned());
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
    #[wire(domain = Numeric)]
    pub number: u32,
    /// SIP request method token associated with this sequence number.
    #[wire(values = SipMethod)]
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

sip_tokens! {
    AuthScheme, "sip.auth_scheme",
    [
        (BIDIRECTIONAL, "Bidirectional", "GB 35114 bidirectional authentication."),
        (CAPABILITY, "Capability", "GB 35114 authentication capability exchange."),
        (DIGEST, "Digest", "Digest challenge and response authentication.", "22"),
    ]
}

sip_tokens! {
    AuthParameter, "sip.auth_parameter",
    [
        (ALGORITHM, "algorithm", "Digest calculation algorithm.", "25.1"),
        (CNONCE, "cnonce", "Nonce supplied by the client.", "25.1"),
        (DOMAIN, "domain", "URIs in the authentication protection space.", "25.1"),
        (KEYVERSION, "keyversion", "GB 35114 signing key version."),
        (NC, "nc", "Hexadecimal request count for the nonce.", "25.1"),
        (NONCE, "nonce", "Nonce issued by the server.", "25.1"),
        (OPAQUE, "opaque", "Server data returned unchanged by the client.", "25.1"),
        (QOP, "qop", "Quality of protection offered or selected.", "25.1"),
        (RANDOM1, "random1", "First GB 35114 random challenge."),
        (RANDOM2, "random2", "Second GB 35114 random challenge."),
        (REALM, "realm", "Authentication protection space.", "25.1"),
        (RESPONSE, "response", "Digest response to the server challenge.", "25.1"),
        (SIGNATURE, "signature", "GB 35114 signature."),
        (STALE, "stale", "Indicates whether a previous nonce expired.", "25.1"),
        (URI, "uri", "URI used in the response calculation.", "25.1"),
        (USERNAME, "username", "User identifier in the challenge realm.", "25.1"),
    ]
}

sip_tokens! {
    DigestAlgorithm, "sip.digest_algorithm",
    [
        (MD5, "MD5", "Original MD5 digest algorithm.", "25.1"),
        (MD5_SESS, "MD5-sess", "Session variant of MD5.", "25.1"),
        (SHA256, "SHA-256", "SHA-256 digest defined by RFC 8760 section 2.7."),
        (SHA256_SESS, "SHA-256-sess", "Session variant of SHA-256 in RFC 8760 section 2.7."),
        (SHA512_256, "SHA-512-256", "SHA-512/256 digest defined by RFC 8760 section 2.7."),
        (SHA512_256_SESS, "SHA-512-256-sess", "Session variant of SHA-512/256 in RFC 8760 section 2.7."),
    ]
}

wire_codec::value_table! {
    DigestProtection, "sip.digest_protection", media_standards::RFC3261, "25.1",
    [
        (Text("auth"), Assigned, "auth", "Authenticate the request."),
        (Text("auth-int"), Assigned, "auth-int", "Authenticate the request and protect the body integrity."),
    ]
}

/// Parsed `Authorization` / `WWW-Authenticate` parameters.
#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "sip_auth_header", spec = media_standards::RFC3261, syntax = "20.7")]
#[wire_scope(
    param,
    doc = "One attribute of an authentication challenge or credential."
)]
#[wire_transient(
    name, values = AuthParameter,
    doc = "Literal attribute name identifying a challenge or response field."
)]
#[wire_opaque(extension, doc = "Value of an unrecognized authentication attribute.")]
pub struct SipAuthHeader {
    /// Authentication scheme name such as Digest.
    #[wire(values = AuthScheme)]
    pub scheme: String,
    /// User identity for the challenge realm.
    #[wire(domain = Identifier)]
    pub username: Option<String>,
    /// Authentication protection space.
    #[wire(domain = Identifier)]
    pub realm: Option<String>,
    /// Server nonce associated with the challenge.
    #[wire(domain = Identifier)]
    pub nonce: Option<String>,
    /// Request URI covered by the authorization response.
    #[wire(domain = Text)]
    pub uri: Option<String>,
    /// Digest response for the challenge.
    #[wire(domain = Bytes)]
    pub response: Option<String>,
    /// Digest algorithm identifier.
    #[wire(values = DigestAlgorithm)]
    pub algorithm: Option<String>,
    /// Quality of protection token or a challenge list of these tokens.
    #[wire(values = DigestProtection)]
    pub qop: Option<String>,
    /// Number of requests using this nonce.
    #[wire(domain = Numeric)]
    pub nc: Option<String>,
    /// Client nonce.
    #[wire(domain = Identifier)]
    pub cnonce: Option<String>,
    /// Opaque challenge data echoed by the client.
    #[wire(domain = Opaque)]
    pub opaque: Option<String>,
    /// True for an expired challenge nonce, false when expiry did not cause the challenge.
    #[wire(domain = Flag)]
    pub stale: Option<bool>,
    /// GB 35114 `Capability` / `Bidirectional` signature parameters.
    #[wire(domain = Bytes)]
    pub signature: Option<String>,
    /// Version of the GB 35114 signing key.
    #[wire(domain = Identifier)]
    pub keyversion: Option<String>,
    /// First random challenge in bidirectional authentication.
    #[wire(domain = Bytes)]
    pub random1: Option<String>,
    /// Second random challenge in bidirectional authentication.
    #[wire(domain = Bytes)]
    pub random2: Option<String>,
}

impl SipAuthHeader {
    pub fn parse(raw: &str) -> SipFormatResult<Self> {
        <Self as TextInspect>::parse_text(raw)
    }

    pub fn is_gb35114(&self) -> bool {
        self.scheme.eq_ignore_ascii_case(AuthScheme::CAPABILITY)
            || self.scheme.eq_ignore_ascii_case(AuthScheme::BIDIRECTIONAL)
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
        record_name(c, f.scheme, scheme)?;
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
        for (index, param) in parameters(rest, b',').enumerate() {
            c.scope_str_indexed(f.param, index as u32, param, |pc| {
                out.read_parameter(pc, param)
            })?;
        }
        c.take_bytes(full.len())?;
        Ok(out)
    }
}

impl fmt::Debug for SipAuthHeader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SipAuthHeader")
            .field("scheme", &self.scheme)
            .field("has_username", &self.username.is_some())
            .field("has_response", &self.response.is_some())
            .field("has_signature", &self.signature.is_some())
            .finish()
    }
}

// RFC 3261 §25.1: a quoted-pair keeps the next quote or backslash inside
// the quoted string. Return original slices so both cursors use wire offsets.
fn split_unquoted(input: &str, delimiter: u8) -> Option<(&str, &str)> {
    let mut quoted = false;
    let mut escaped = false;
    for (offset, b) in input.bytes().enumerate() {
        match b {
            _ if escaped => escaped = false,
            b'\\' if quoted => escaped = true,
            b'"' => quoted = !quoted,
            _ if b == delimiter && !quoted => {
                return Some((&input[..offset], &input[offset + 1..]));
            }
            _ => {}
        }
    }
    None
}

fn parameters(mut input: &str, delimiter: u8) -> impl Iterator<Item = &str> {
    std::iter::from_fn(move || {
        input = input.trim_start();
        if input.is_empty() {
            return None;
        }
        let (param, rest) = split_unquoted(input, delimiter).unwrap_or((input, ""));
        input = rest;
        Some(param.trim_end())
    })
}

fn invalid_auth_attribute() -> SipFormatError {
    SipFormatError::InvalidHeader {
        header: "Authorization",
    }
}

// Validate quoted-pairs without allocating for opaque address parameters.
// A caller that needs the decoded value can consume the unescaped characters.
fn quoted_content(raw: &str, mut emit: impl FnMut(char)) -> Option<&str> {
    let inner = raw.strip_prefix('"')?.strip_suffix('"')?;
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => emit(chars.next()?),
            '"' => return None,
            ch => emit(ch),
        }
    }
    Some(inner)
}

fn auth_attribute_value(raw: &str) -> SipFormatResult<String> {
    if !raw.starts_with('"') {
        if raw.is_empty() || raw.contains('"') {
            return Err(invalid_auth_attribute());
        }
        return Ok(raw.to_owned());
    }
    let mut value = String::with_capacity(raw.len());
    quoted_content(raw, |ch| value.push(ch)).ok_or_else(invalid_auth_attribute)?;
    Ok(value)
}

impl SipAuthHeader {
    fn read_parameter<'a, C: TextCursor<'a>>(
        &mut self,
        c: &mut C,
        input: &'a str,
    ) -> SipFormatResult<()> {
        let f = Self::F;
        let (key, raw) = input.split_once('=').ok_or_else(invalid_auth_attribute)?;
        let key = key.trim_end();
        let raw = raw.trim_start();
        if key.is_empty() || key.contains(['"', ' ', '\t']) {
            return Err(invalid_auth_attribute());
        }
        record_name(c, f.name, key)?;
        let lower = key.to_ascii_lowercase();
        let (field, slot) = match lower.as_str() {
            AuthParameter::USERNAME => (f.username, &mut self.username),
            AuthParameter::REALM => (f.realm, &mut self.realm),
            AuthParameter::NONCE => (f.nonce, &mut self.nonce),
            AuthParameter::URI => (f.uri, &mut self.uri),
            AuthParameter::RESPONSE => (f.response, &mut self.response),
            AuthParameter::ALGORITHM => (f.algorithm, &mut self.algorithm),
            AuthParameter::QOP => (f.qop, &mut self.qop),
            AuthParameter::NC => (f.nc, &mut self.nc),
            AuthParameter::CNONCE => (f.cnonce, &mut self.cnonce),
            AuthParameter::OPAQUE => (f.opaque, &mut self.opaque),
            AuthParameter::SIGNATURE => (f.signature, &mut self.signature),
            AuthParameter::KEYVERSION => (f.keyversion, &mut self.keyversion),
            AuthParameter::RANDOM1 => (f.random1, &mut self.random1),
            AuthParameter::RANDOM2 => (f.random2, &mut self.random2),
            AuthParameter::STALE => {
                self.stale = Some(c.try_map_redacted_str(f.stale, raw, |text| {
                    let value = auth_attribute_value(text)?;
                    if value.eq_ignore_ascii_case("true") {
                        Ok(true)
                    } else if value.eq_ignore_ascii_case("false") {
                        Ok(false)
                    } else {
                        Err(invalid_auth_attribute())
                    }
                })?);
                return Ok(());
            }
            _ => {
                c.try_map_redacted_str(f.extension, raw, auth_attribute_value)?;
                return Ok(());
            }
        };
        *slot = Some(c.try_map_redacted_str(field, raw, auth_attribute_value)?);
        Ok(())
    }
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
                .field("reason_len", &reason.len())
                .finish(),
        }
    }
}

/// Parsed SIP request or response message.
#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "sip_message", spec = media_standards::RFC3261, syntax = "7")]
pub struct SipMessage {
    /// Request line or response status line.
    #[wire(domain = Structure)]
    pub start_line: SipStartLine,
    /// Header fields including repetitions in message order.
    #[wire(rename = "header", domain = Structure)]
    pub headers: Vec<SipHeader>,
    /// Payload delimited by Content-Length or the end of the datagram.
    #[wire(domain = Opaque)]
    pub body: String,
}

impl fmt::Debug for SipMessage {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SipMessage")
            .field("start_line", &self.start_line)
            .field("headers", &self.headers)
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
                version: SIP_VERSION.to_owned(),
            },
            headers: Vec::new(),
            body: String::new(),
        }
    }

    pub fn response(status_code: u16, reason: impl Into<String>) -> Self {
        Self {
            start_line: SipStartLine::Response {
                version: SIP_VERSION.to_owned(),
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
        let start_line = c.scope_str(f.start_line, start_raw, |sc| {
            parse_start_line(sc, start_raw)
        })?;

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
            let (name, value) = c.scope_str_indexed(f.headers, idx, line, |hc| {
                let f = SipHeader::F;
                let (raw_name, raw_value) = line
                    .split_once(':')
                    .ok_or(SipFormatError::InvalidHeader { header: "line" })?;
                let name = raw_name.trim();
                let value = raw_value.trim();
                if name.is_empty() {
                    return Err(SipFormatError::InvalidHeader { header: "name" });
                }
                record_name(hc, f.name, name)?;
                if is_content_length(name) {
                    content_length = Some(hc.try_map_checked_uint_str(
                        f.value,
                        value,
                        content_length_digits,
                        |n| validate_content_length(n, content_length),
                    )?);
                } else {
                    // Headers are interpreted lazily. Even extensions may carry credentials.
                    hc.try_map_redacted_str(f.value, value, |_| Ok::<_, SipFormatError>(()))?;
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
            c.try_map_redacted_str(f.body, body, |_| Ok::<_, SipFormatError>(()))?;
        }
        Ok(Self {
            start_line,
            headers,
            body: body.to_owned(),
        })
    }
}

#[derive(WireSchema)]
#[wire(name="sip_request_line",spec=media_standards::RFC3261,syntax="7.1")]
struct RequestLine {
    /// Operation to perform on the addressed resource.
    #[wire(values = SipMethod)]
    method: SipMethod,
    /// Request target URI.
    #[wire(domain = Text)]
    uri: SipUri,
    /// Fixed request version SIP/2.0.
    #[wire(domain = Fixed)]
    version: String,
}

// The response class does not assign a meaning to an unknown extension code.
// Bind only the codes specified by RFC 3261 and keep the reason phrase private.
wire_codec::value_table! {
    SipStatusCode, "sip.status_code", media_standards::RFC3261, "21",
    [
        (Exact(100), Assigned, "Trying", "The next hop is processing the request."),
        (Exact(180), Assigned, "Ringing", "The recipient is being alerted."),
        (Exact(181), Assigned, "CallIsBeingForwarded", "The request is being forwarded to another destination."),
        (Exact(182), Assigned, "Queued", "The call is waiting for the recipient to become available."),
        (Exact(183), Assigned, "SessionProgress", "Other preliminary information about session establishment."),
        (Exact(200), Assigned, "OK", "The request succeeded."),
        (Exact(300), Assigned, "MultipleChoices", "Several alternatives are available for the requested resource."),
        (Exact(301), Assigned, "MovedPermanently", "Use the new address for this and future requests."),
        (Exact(302), Assigned, "MovedTemporarily", "Use an alternative address temporarily."),
        (Exact(305), Assigned, "UseProxy", "Reach the resource through the specified proxy."),
        (Exact(380), Assigned, "AlternativeService", "Other services may be available for this call."),
        (Exact(400), Assigned, "BadRequest", "The request could not be understood."),
        (Exact(401), Assigned, "Unauthorized", "The user agent server requires authentication."),
        (Exact(402), Reserved, "PaymentRequired", "Reserved for future use by section 21.4.3."),
        (Exact(403), Assigned, "Forbidden", "The server understood the request and refuses it."),
        (Exact(404), Assigned, "NotFound", "The requested user or domain could not be located."),
        (Exact(405), Assigned, "MethodNotAllowed", "This method is not allowed at the request URI."),
        (Exact(406), Assigned, "NotAcceptable", "No response representation satisfies the request preferences."),
        (Exact(407), Assigned, "ProxyAuthenticationRequired", "The client must authenticate to the proxy."),
        (Exact(408), Assigned, "RequestTimeout", "The server could not produce a response in time."),
        (Exact(410), Assigned, "Gone", "The resource is permanently unavailable at this address."),
        (Exact(413), Assigned, "RequestEntityTooLarge", "The request body exceeds the server limit."),
        (Exact(414), Assigned, "RequestUriTooLong", "The request URI exceeds the server limit."),
        (Exact(415), Assigned, "UnsupportedMediaType", "The server cannot process this body format."),
        (Exact(416), Assigned, "UnsupportedUriScheme", "The server does not support this request URI scheme."),
        (Exact(420), Assigned, "BadExtension", "The server does not support a required extension."),
        (Exact(421), Assigned, "ExtensionRequired", "The server requires an extension missing from the request."),
        (Exact(423), Assigned, "IntervalTooBrief", "The requested expiration interval is too short."),
        (Exact(480), Assigned, "TemporarilyUnavailable", "The recipient is temporarily unavailable."),
        (Exact(481), Assigned, "CallOrTransactionDoesNotExist", "No matching dialog or transaction exists."),
        (Exact(482), Assigned, "LoopDetected", "The server detected a routing loop."),
        (Exact(483), Assigned, "TooManyHops", "The forwarding hop limit has been reached."),
        (Exact(484), Assigned, "AddressIncomplete", "The request URI needs more address information."),
        (Exact(485), Assigned, "Ambiguous", "The address can refer to more than one recipient."),
        (Exact(486), Assigned, "BusyHere", "The recipient is busy at this endpoint."),
        (Exact(487), Assigned, "RequestTerminated", "The pending request was terminated."),
        (Exact(488), Assigned, "NotAcceptableHere", "This endpoint cannot accept the proposed session."),
        (Exact(491), Assigned, "RequestPending", "Another request is outstanding in this dialog."),
        (Exact(493), Assigned, "Undecipherable", "The recipient could not read the encrypted message body."),
        (Exact(500), Assigned, "ServerInternalError", "An unexpected server condition prevented processing."),
        (Exact(501), Assigned, "NotImplemented", "The server lacks functionality required by the request."),
        (Exact(502), Assigned, "BadGateway", "A downstream server returned an invalid response."),
        (Exact(503), Assigned, "ServiceUnavailable", "The server is temporarily unable to handle the request."),
        (Exact(504), Assigned, "ServerTimeout", "A required external server failed to respond in time."),
        (Exact(505), Assigned, "VersionNotSupported", "The server does not support the requested SIP version."),
        (Exact(513), Assigned, "MessageTooLarge", "The entire message exceeds the processing limit."),
        (Exact(600), Assigned, "BusyEverywhere", "The recipient is busy at all available endpoints."),
        (Exact(603), Assigned, "Decline", "The recipient declines the call at all endpoints."),
        (Exact(604), Assigned, "DoesNotExistAnywhere", "The addressed user does not exist at any endpoint."),
        (Exact(606), Assigned, "NotAcceptable", "No endpoint can accept the proposed session."),
    ]
}

#[derive(WireSchema)]
#[wire(name="sip_status_line",spec=media_standards::RFC3261,syntax="7.2")]
struct StatusLine {
    /// Fixed response version SIP/2.0.
    #[wire(domain = Fixed)]
    version: String,
    /// Three-digit response status.
    #[wire(values = SipStatusCode)]
    status_code: u16,
    /// Human-readable text associated with the response.
    #[wire(domain = Text)]
    reason: String,
}

fn parse_start_line<'a, C: TextCursor<'a>>(
    c: &mut C,
    line: &'a str,
) -> SipFormatResult<SipStartLine> {
    let (first, rest) = line
        .split_once(' ')
        .ok_or(SipFormatError::InvalidStartLine)?;
    if first.starts_with("SIP/") {
        let f = StatusLine::F;
        let version = c.try_map_str(f.version, first, parse_version)?;
        let (code_str, reason) = rest.split_once(' ').unwrap_or((rest, &rest[rest.len()..]));
        let status_code = c.try_map_checked_uint_str(
            f.status_code,
            code_str,
            |raw| {
                if raw.len() != 3 || raw.starts_with('+') {
                    return Err(SipFormatError::InvalidStatusCode);
                }
                raw.parse::<u16>()
                    .map_err(|_| SipFormatError::InvalidStatusCode)
            },
            |code| match code {
                100..=699 => Ok(code),
                _ => Err(SipFormatError::InvalidStatusCode),
            },
        )?;
        let reason =
            c.try_map_redacted_str(f.reason, reason, |v| Ok::<_, SipFormatError>(v.to_owned()))?;
        return Ok(StatusLine {
            version,
            status_code,
            reason,
        }
        .into());
    }
    let f = RequestLine::F;
    let method = c.try_map_str(f.method, first, SipMethod::parse)?;
    let (uri_str, version) = rest
        .split_once(' ')
        .ok_or(SipFormatError::InvalidStartLine)?;
    let uri = c.try_map_redacted_str(f.uri, uri_str, SipUri::parse)?;
    let version = c.try_map_str(f.version, version, parse_version)?;
    Ok(RequestLine {
        method,
        uri,
        version,
    }
    .into())
}

impl From<StatusLine> for SipStartLine {
    fn from(line: StatusLine) -> Self {
        Self::Response {
            version: line.version,
            status_code: line.status_code,
            reason: line.reason,
        }
    }
}

impl From<RequestLine> for SipStartLine {
    fn from(line: RequestLine) -> Self {
        Self::Request {
            method: line.method,
            uri: line.uri,
            version: line.version,
        }
    }
}

fn parse_version(raw: &str) -> SipFormatResult<String> {
    if raw != SIP_VERSION {
        return Err(SipFormatError::InvalidStartLine);
    }
    Ok(raw.to_owned())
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

#[cfg(test)]
mod field_tests {
    use super::*;
    use wire_codec::{BitHit, NodeStatus, ValueDomain, ValueStatus};

    #[test]
    fn method_and_status_codes_are_independent_of_labels_and_reason_phrases() {
        for token in [
            "REGISTER",
            "INVITE",
            "ACK",
            "BYE",
            "CANCEL",
            "MESSAGE",
            "INFO",
            "SUBSCRIBE",
            "NOTIFY",
            "OPTIONS",
        ] {
            let method = SipMethod::parse(token).unwrap();
            assert_eq!(method.as_str(), token);
            let line = format!("{token} sip:cam@host SIP/2.0\r\n\r\n");
            let request = SipMessage::inspect_text(&line);
            assert_eq!(
                request.parsed.unwrap(),
                SipMessage::parse_text(&line).unwrap()
            );
            let request_method = request.tree.find_by_path("start_line.method").unwrap();
            let cseq = SipCSeq::inspect_text(&format!("1 {token}"));
            assert_eq!(cseq.parsed.unwrap().method, method);
            let seq_method = cseq.tree.find_by_path("method").unwrap();
            let row = method.value_info().unwrap();
            assert_eq!(row.key, ValueKey::Text(method.as_str()));
            assert_eq!(request_method.value_info(), Some(row));
            assert_eq!(seq_method.value_info(), Some(row));
        }
        let wrong_case = SipCSeq::inspect_text("1 invite");
        assert!(wrong_case.parsed.is_err());
        assert!(
            wrong_case
                .tree
                .find_by_path("method")
                .unwrap()
                .value_info()
                .is_none()
        );
        for (code, expected) in [
            (100, Some(("Trying", ValueStatus::Assigned))),
            (200, Some(("OK", ValueStatus::Assigned))),
            (402, Some(("PaymentRequired", ValueStatus::Reserved))),
            (486, Some(("BusyHere", ValueStatus::Assigned))),
            (606, Some(("NotAcceptable", ValueStatus::Assigned))),
            (699, None),
        ] {
            let wire = format!("SIP/2.0 {code} PRIVATE\r\n\r\n");
            let report = SipMessage::inspect_text(&wire);
            assert_eq!(
                report.parsed.unwrap(),
                SipMessage::parse_text(&wire).unwrap()
            );
            let status = report.tree.find_by_path("start_line.status_code").unwrap();
            assert_eq!(
                status.value_info().map(|row| (row.label, row.status)),
                expected
            );
            assert!(!format!("{:?}", report.tree).contains("PRIVATE"));
        }
    }

    #[test]
    fn case_insensitive_names_preserve_spans_and_redacted_parameters() {
        let msg = "SIP/2.0 200 OK\r\nvIa: test\r\nX-vendor: PRIVATE\r\nL: 0\r\n\r\n";
        let report = SipMessage::inspect_text(msg);
        assert_eq!(report.parsed.unwrap(), SipMessage::parse_text(msg).unwrap());
        for (i, raw, label) in [
            (0, "vIa", Some("Via")),
            (1, "X-vendor", None),
            (2, "L", Some("Content-Length")),
        ] {
            let node = report
                .tree
                .find_by_path(&format!("header[{i}].header_name"))
                .unwrap();
            assert_eq!(&msg[node.span.byte_range()], raw);
            assert_eq!(node.value_info().map(|r| r.label), label);
        }
        let len = report.tree.find_by_path("header[2].header_value").unwrap();
        assert_eq!(len.desc.semantics.domain, Some(ValueDomain::Contextual));
        assert_eq!(len.value, wire_codec::SyntaxValue::UInt(0));
        let via = SipVia::inspect_text("SIP/2.0/tCp host;BrAnCh=test;RPORT=5070");
        assert_eq!(via.parsed.unwrap().rport, Some(Some(5070)));
        for (path, key) in [
            ("transport", "TCP"),
            ("param[0].name", "branch"),
            ("param[1].name", "rport"),
        ] {
            assert_eq!(
                via.tree
                    .find_by_path(path)
                    .unwrap()
                    .value_info()
                    .unwrap()
                    .key,
                ValueKey::Text(key)
            );
        }
        let raw = "dIgEsT ALGORITHM=SHA-256, qop=auth, nonce=PRIVATE";
        let auth = SipAuthHeader::inspect_text(raw);
        assert_eq!(auth.parsed.unwrap(), SipAuthHeader::parse(raw).unwrap());
        let field = |path| auth.tree.find_by_path(path).unwrap();
        assert_eq!(
            field("scheme").value_info().unwrap().key,
            ValueKey::Text("Digest")
        );
        assert_eq!(
            field("param[0].name").value_info().unwrap().key,
            ValueKey::Text("algorithm")
        );
        for (path, known) in [("param[0].algorithm", "SHA-256"), ("param[1].qop", "auth")] {
            let node = field(path);
            assert!(
                node.desc
                    .semantics
                    .values
                    .unwrap()
                    .lookup_text(known)
                    .is_some()
            );
            assert!(
                node.value_info().is_none(),
                "redaction must survive table binding"
            );
        }
        assert!(!format!("{:?}", auth.tree).contains("PRIVATE"));
    }

    #[test]
    fn request_fields_are_lazy_and_keep_ranges_without_copying_private_text() {
        let wire = concat!(
            "INVITE sip:cam:PRIVATE_PW@[::1]:5060?token=PRIVATE_Q SIP/2.0\r\n",
            "Via: bad\r\n",
            "Authorization: Digest username=\"PRIVATE_USER\", nonce=\"PRIVATE_NONCE\"\r\n",
            "P-Extension: PRIVATE_EXTENSION\r\n",
            "Proxy-Authenticate: Digest realm=\"PRIVATE_REALM\"\r\n",
            "Content-Length: 7\r\n\r\nPRIVATE"
        );
        let report = SipMessage::inspect_text(wire);
        let msg = SipMessage::parse_text(wire).unwrap();
        assert_eq!(report.parsed.unwrap(), msg);
        assert!(msg.via().is_err());
        assert_eq!(
            msg.authorization().unwrap().unwrap().username.as_deref(),
            Some("PRIVATE_USER")
        );
        assert!(!format!("{msg:?}{:?}{:?}", msg.headers, report.tree).contains("PRIVATE"));
        for (path, expected) in [
            ("start_line.method", "INVITE"),
            (
                "start_line.uri",
                "sip:cam:PRIVATE_PW@[::1]:5060?token=PRIVATE_Q",
            ),
            ("start_line.version", "SIP/2.0"),
            ("header[1].header_name", "Authorization"),
            ("header[2].header_value", "PRIVATE_EXTENSION"),
            ("body", "PRIVATE"),
        ] {
            let n = report
                .tree
                .find_by_path(path)
                .unwrap_or_else(|| panic!("{path}"));
            assert_eq!(&wire[n.span.byte_range()], expected);
            assert_eq!(report.tree.node_at_bit(n.span.start), BitHit::Node(n.id));
        }
        for prefix in 0..wire.len() {
            let input = &wire[..prefix];
            assert!(SipMessage::parse_text(input).is_err(), "{prefix}");
            assert!(SipMessage::inspect_text(input).parsed.is_err(), "{prefix}");
        }
    }

    #[test]
    fn checked_numbers_distinguish_incomplete_statuses_from_domain_errors() {
        use wire_codec::SyntaxValue;
        for (input, path, value) in [
            (
                "SIP/2.0 777 PRIVATE\r\n\r\n",
                "start_line.status_code",
                SyntaxValue::UInt(777),
            ),
            (
                "SIP/2.0 77 PRIVATE\r\n\r\n",
                "start_line.status_code",
                SyntaxValue::Text("77".into()),
            ),
            (
                "SIP/2.0 200 PRIVATE\r\nContent-Length: 65537\r\n\r\n",
                "header[0].header_value",
                SyntaxValue::UInt(65537),
            ),
            (
                "SIP/2.0 200 PRIVATE\r\nContent-Length: 2\r\nl: 3\r\n\r\n123",
                "header[1].header_value",
                SyntaxValue::UInt(3),
            ),
        ] {
            let report = SipMessage::inspect_text(input);
            let error = SipMessage::parse_text(input).unwrap_err();
            assert_eq!(report.parsed.unwrap_err().to_string(), error.to_string());
            let node = report.tree.find_by_path(path).unwrap();
            assert_eq!(node.status, NodeStatus::Invalid);
            assert_eq!(node.value, value);
            assert_eq!(report.tree.diagnostics[0].node_id, node.id);
            assert!(!format!("{:?}", report.tree).contains("PRIVATE"));
        }
    }

    #[test]
    fn response_and_errors_point_to_the_original_tokens() {
        let wire = "SIP/2.0 200 已完成\r\n\r\n";
        let r = SipMessage::inspect_text(wire);
        assert_eq!(r.parsed.unwrap(), SipMessage::parse_text(wire).unwrap());
        for (path, expected) in [
            ("start_line.status_code", "200"),
            ("start_line.reason", "已完成"),
        ] {
            let node = r.tree.find_by_path(path).unwrap();
            assert_eq!(&wire[node.span.byte_range()], expected);
        }
        for (wire, path, expected) in [
            ("SIP/2.0 777 bad\r\n\r\n", "start_line.status_code", "777"),
            (
                "INVITE foo:PRIVATE SIP/2.0\r\n\r\n",
                "start_line.uri",
                "foo:PRIVATE",
            ),
            (
                "MESSAGE sip:cam@host SIP/3.0\r\n\r\n",
                "start_line.version",
                "SIP/3.0",
            ),
            (
                "SIP/2.0 200 OK\r\nContent-Length: 2\r\nl: 3\r\n\r\n123",
                "header[1].header_value",
                "3",
            ),
        ] {
            assert!(SipMessage::parse_text(wire).is_err());
            let r = SipMessage::inspect_text(wire);
            assert!(r.parsed.is_err());
            let n = r
                .tree
                .find_by_path(path)
                .unwrap_or_else(|| panic!("{path}"));
            assert_eq!(n.status, NodeStatus::Invalid);
            assert_eq!(&wire[n.span.byte_range()], expected);
            assert!(!format!("{:?}", r.tree).contains("PRIVATE"));
        }
        let no_length = "SIP/2.0 200 OK\r\n\r\nabc";
        assert_eq!(SipMessage::parse_text(no_length).unwrap().body, "abc");
        assert!(matches!(
            extract_sip_frame(no_length.as_bytes()),
            Err(SipFormatError::MissingHeader {
                header: "Content-Length"
            })
        ));
    }

    #[test]
    fn via_rport_and_address_tags_keep_their_original_ranges() {
        let raw = "SIP/2.0/TCP [fe80::1]:5060;branch=z9;received=::1;rport=8080";
        let r = SipVia::inspect_text(raw);
        let via = r.parsed.unwrap();
        assert_eq!(via, SipVia::parse(raw).unwrap());
        assert_eq!(via.rport, Some(Some(8080)));
        for (path, expected) in [
            ("host", "fe80::1"),
            ("param[0].branch", "z9"),
            ("param[1].received", "::1"),
            ("param[2].rport", "8080"),
        ] {
            let node = r.tree.find_by_path(path).unwrap();
            assert_eq!(&raw[node.span.byte_range()], expected);
        }
        let flag = SipVia::inspect_text("SIP/2.0/UDP host;rport");
        assert_eq!(flag.parsed.unwrap().rport, Some(None));
        assert!(flag.tree.find_by_path("param[0].rport").is_some());
        let bad = "SIP/2.0/UDP host;rport=70000";
        let r = SipVia::inspect_text(bad);
        assert!(r.parsed.is_err() && SipVia::parse(bad).is_err());
        assert_eq!(
            r.tree.find_by_path("param[0].rport").unwrap().status,
            NodeStatus::Invalid
        );
        let address = "\"入口\" <sip:cam:PRIVATE@host>;tag=abc";
        let r = SipAddress::inspect_text(address);
        assert_eq!(r.parsed.unwrap(), SipAddress::parse(address).unwrap());
        assert_eq!(
            &address[r.tree.find_by_path("tag").unwrap().span.byte_range()],
            "abc"
        );
        assert!(!format!("{:?}", r.tree).contains("PRIVATE"));
    }

    #[test]
    fn address_parameters_preserve_quoted_semicolons_and_later_tags() {
        for (base, note) in [
            ("<sip:cam@host>", r#"x-note="left;right""#),
            ("sip:cam@host", r#"x-note="left;tag=PRIVATE;right""#),
            (
                "<sip:cam@host;transport=tcp>",
                r#"x-note="入口\";PRIVATE;right\\""#,
            ),
            ("sip:cam@host", r#"x-note="<PRIVATE>;tag=ignored""#),
            (r#""入口 <cam>" <sip:cam@host>"#, r#"x-note=";""#),
            ("sip:cam@host", r#"x-note="""#),
        ] {
            let raw = format!("{base}; {note} ; TaG = real ;flag");
            let report = SipAddress::inspect_text(&raw);
            let address = report.parsed.unwrap();
            assert_eq!(address, SipAddress::parse(&raw).unwrap());
            assert_eq!(address.tag.as_deref(), Some("real"));
            assert_eq!(address.uri.host, "host");
            for (path, span) in [
                ("param[0].extension", note),
                ("param[1].tag", "real"),
                ("param[2].extension", "flag"),
            ] {
                let node = report
                    .tree
                    .find_by_path(path)
                    .unwrap_or_else(|| panic!("{path}"));
                assert_eq!(&raw[node.span.byte_range()], span);
                assert_eq!(
                    report.tree.node_at_bit(node.span.start),
                    BitHit::Node(node.id)
                );
            }
            assert!(report.tree.find_by_path("param[3]").is_none());
            assert!(!format!("{:?}", report.tree).contains("PRIVATE"));
        }

        let input = r#"<sip:cam@host>;x-note="left;tag=PRIVATE;right""#;
        let message = SipMessage::response(200, "OK")
            .with_header("From", input)
            .with_header("To", input)
            .with_header("Contact", input);
        for address in [
            message.from_addr().unwrap(),
            message.to_addr().unwrap(),
            message.contact().unwrap().unwrap(),
        ] {
            assert!(address.tag.is_none());
        }
    }

    #[test]
    fn malformed_address_quotes_fail_at_the_redacted_parameter() {
        for param in [
            r#"x-note="PRIVATE;tag=fake"#,
            r#"x-note="PRIVATE\""#,
            r#"x-note="PRIVATE\"#,
            r#"x-note="PRIVATE"tail"#,
            r#"x-note=PRIV"ATE""#,
        ] {
            let raw = format!("<sip:cam@host>;tag=real;{param}");
            let report = SipAddress::inspect_text(&raw);
            for result in [report.parsed, SipAddress::parse(&raw)] {
                assert!(matches!(
                    result,
                    Err(SipFormatError::InvalidHeader { header: "Address" })
                ));
            }
            let node = report.tree.find_by_path("param[1].extension").unwrap();
            assert_eq!(node.status, NodeStatus::Invalid);
            assert_eq!(&raw[node.span.byte_range()], param);
            assert_eq!(report.tree.diagnostics[0].node_id, node.id);
            assert!(report.tree.find_by_path("param[0].tag").is_some());
            assert!(!format!("{:?}", report.tree).contains("PRIVATE"));
        }
    }

    #[test]
    fn quoted_auth_parameters_keep_ranges_and_do_not_leak_their_values() {
        let raw = r#"Digest username="A,\"B", nonce="PRIVATE", qop="auth,auth-int", stale=false, vendor="PRIVATE_X""#;
        let r = SipAuthHeader::inspect_text(raw);
        let auth = r.parsed.unwrap();
        assert_eq!(auth, SipAuthHeader::parse(raw).unwrap());
        assert_eq!(auth.username.as_deref(), Some("A,\"B"));
        assert_eq!(auth.qop.as_deref(), Some("auth,auth-int"));
        assert_eq!(auth.stale, Some(false));
        assert!(!format!("{auth:?}{:?}", r.tree).contains("PRIVATE"));
        for (path, expected) in [
            ("param[1].name", "nonce"),
            ("param[1].nonce", "\"PRIVATE\""),
            ("param[2].qop", "\"auth,auth-int\""),
            ("param[4].extension", "\"PRIVATE_X\""),
        ] {
            let node = r
                .tree
                .find_by_path(path)
                .unwrap_or_else(|| panic!("{path}"));
            assert_eq!(&raw[node.span.byte_range()], expected);
            assert_eq!(r.tree.node_at_bit(node.span.start), BitHit::Node(node.id));
        }
        for (raw, path) in [
            ("Digest nonce=\"PRIVATE", "param[0].nonce"),
            ("Digest stale=PRIVATE", "param[0].stale"),
        ] {
            let r = SipAuthHeader::inspect_text(raw);
            assert!(r.parsed.is_err() && SipAuthHeader::parse(raw).is_err());
            assert_eq!(
                r.tree.find_by_path(path).unwrap().status,
                NodeStatus::Invalid
            );
            assert!(!format!("{:?}", r.tree).contains("PRIVATE"));
        }
    }
}
