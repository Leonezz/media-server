//! RFC 7064 and RFC 7065 endpoints, with the optional compact CLI credential prefix.

use std::net::Ipv6Addr;

use wire_codec::{
    DelimitedFields, InspectLabel, PlainTextReader, StructSchema, TextCursor, TextInspect,
    WireSchema,
};

use super::{IceServerConfig, IceServerError, IceWireTransport};

const STUN_PORT: u16 = 3478;
const SECURE_STUN_PORT: u16 = 5349;

#[derive(Clone, Copy, InspectLabel)]
#[inspect(table = "ice.uri_scheme", ascii_case_insensitive, spec = media_standards::RFC7065, clause = "3.1",
    reference(spec = media_standards::RFC7064, clause = "3.1"))]
pub(super) enum Scheme {
    /// STUN service.
    #[inspect(value = "stun")]
    Stun,
    /// Secure STUN service.
    #[inspect(value = "stuns")]
    Stuns,
    /// TURN relay.
    #[inspect(value = "turn")]
    Turn,
    /// Secure TURN relay.
    #[inspect(value = "turns")]
    Turns,
}

// The URI specifies the lower transport. Security is selected by the scheme.
wire_codec::value_table! {
    TransportParameter, "ice.transport_parameter", media_standards::RFC7065, "3.1", ascii_case_insensitive,
    [
        (Text("tcp"), Assigned, "TCP", "Use TCP as the underlying transport."),
        (Text("udp"), Assigned, "UDP", "Use UDP as the underlying transport."),
    ]
}

impl Scheme {
    fn parse(value: &str) -> Result<Self, IceServerError> {
        if value.eq_ignore_ascii_case("stun") {
            Ok(Self::Stun)
        } else if value.eq_ignore_ascii_case("stuns") {
            Ok(Self::Stuns)
        } else if value.eq_ignore_ascii_case("turn") {
            Ok(Self::Turn)
        } else if value.eq_ignore_ascii_case("turns") {
            Ok(Self::Turns)
        } else {
            Err(IceServerError::Scheme)
        }
    }

    pub(super) fn turn(self) -> bool {
        matches!(self, Self::Turn | Self::Turns)
    }
    pub(super) fn secure(self) -> bool {
        matches!(self, Self::Stuns | Self::Turns)
    }

    fn transport(self, udp: Option<bool>) -> IceWireTransport {
        match (self.secure(), udp) {
            (false, Some(false)) => IceWireTransport::Tcp,
            (false, _) => IceWireTransport::Udp,
            (true, Some(true)) => IceWireTransport::Dtls,
            (true, _) => IceWireTransport::Tls,
        }
    }
}

pub(super) fn scheme(url: &str) -> Option<Scheme> {
    Scheme::parse(url.split_once(':')?.0).ok()
}

#[derive(WireSchema)]
#[wire(name = "ice_endpoint", spec = media_standards::RFC7065, syntax = "3.1")]
#[wire_transient(scheme_separator, domain = Fixed, doc = "Colon terminating the URI scheme.")]
#[wire_transient(user_separator, domain = Fixed, doc = "At sign terminating compact user information.")]
#[wire_transient(
    credential_separator,
    domain = Fixed,
    doc = "Colon separating the user name and credential."
)]
#[wire_transient(authority_prefix, domain = Fixed, doc = "Optional double slash preceding the host.")]
#[wire_transient(padding, domain = Reserved, doc = "Optional surrounding whitespace.")]
#[wire_transient(open_bracket, domain = Fixed, doc = "Opening bracket around an IPv6 literal.")]
#[wire_transient(close_bracket, domain = Fixed, doc = "Closing bracket around an IPv6 literal.")]
#[wire_transient(port_separator, domain = Fixed, doc = "Colon preceding an explicit service port.")]
#[wire_transient(query_start, domain = Fixed, doc = "Question mark introducing the query.")]
#[wire_transient(separator, domain = Fixed, doc = "Ampersand separating query parameters.")]
#[wire_scope(parameter, doc = "One query parameter.")]
#[wire_transient(transport_key, domain = Fixed, doc = "Literal name of the transport parameter.")]
#[wire_transient(equals, domain = Fixed, doc = "Equals sign between parameter name and value.")]
#[wire_opaque(
    extension,
    doc = "Unrecognized URI query parameter, retained in the original URL."
)]
pub(super) struct Endpoint<'a> {
    /// STUN or TURN service and its secure variant.
    #[wire(values = Scheme)]
    scheme: Scheme,
    /// Host name or IP address of the server.
    #[wire(domain = Identifier)]
    pub(super) host: &'a str,
    /// Service port number.
    #[wire(domain = Identifier)]
    pub(super) port: u16,
    /// Underlying transport requested by the URI, with security determined by the scheme.
    #[wire(values = TransportParameter)]
    pub(super) transport: IceWireTransport,
}

struct CompactUser<'a> {
    username: &'a str,
    credential: &'a str,
    server: &'a str,
}

pub(super) fn parse_uri(url: &str) -> Result<Endpoint<'_>, IceServerError> {
    Ok(decode_endpoint(&mut PlainTextReader::new(url), false)?.0)
}

impl TextInspect for IceServerConfig {
    type Error = IceServerError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(c: &mut C) -> Result<Self, Self::Error> {
        let len = c.remaining_str().len();
        let result = c.with_trimmed_str(Self::F.padding, |c, text| {
            if text.is_empty() {
                return Err(IceServerError::Empty);
            }
            let (endpoint, user) = c.scope_str(Self::F.url, text, |c| decode_endpoint(c, true))?;
            Ok::<_, IceServerError>(match user {
                Some(user) => {
                    let scheme = if endpoint.scheme.secure() {
                        "turns"
                    } else {
                        "turn"
                    };
                    Self::turn(
                        format!("{scheme}:{}", user.server),
                        user.username,
                        user.credential,
                    )
                }
                None => Self::stun(text),
            })
        })?;
        c.take_bytes(len)?;
        Ok(result)
    }
}

fn decode_endpoint<'a, C: TextCursor<'a>>(
    c: &mut C,
    compact: bool,
) -> Result<(Endpoint<'a>, Option<CompactUser<'a>>), IceServerError> {
    let f = &Endpoint::F;
    let input = c.remaining_str();
    let Some((token, mut body)) = input.split_once(':') else {
        return c.try_map_redacted_str(f.scheme, input, |_| Err(IceServerError::Scheme));
    };
    let scheme = c.try_map_str(f.scheme, token, Scheme::parse)?;
    c.record_str(f.scheme_separator, &input[token.len()..token.len() + 1]);
    let user = if compact
        && scheme.turn()
        && let Some((credentials, server)) = body.rsplit_once('@')
        && let Some((username, credential)) = credentials.split_once(':')
    {
        let username = c.try_map_redacted_str(
            IceServerConfig::F.username,
            username,
            Ok::<_, IceServerError>,
        )?;
        c.record_str(
            f.credential_separator,
            &credentials[username.len()..username.len() + 1],
        );
        let credential = c.try_map_redacted_str(
            IceServerConfig::F.credential,
            credential,
            Ok::<_, IceServerError>,
        )?;
        c.record_str(
            f.user_separator,
            &body[credentials.len()..credentials.len() + 1],
        );
        body = server;
        Some(CompactUser {
            username,
            credential,
            server,
        })
    } else {
        None
    };

    let (authority, query) = body
        .split_once('?')
        .map_or((body, None), |(a, q)| (a, Some(q)));
    let unprefixed = authority.trim_start_matches("//");
    if unprefixed.len() != authority.len() {
        c.record_str(
            f.authority_prefix,
            &authority[..authority.len() - unprefixed.len()],
        );
    }
    let trimmed = unprefixed.trim_start();
    if trimmed.len() != unprefixed.len() {
        c.record_str_indexed(
            f.padding,
            0,
            &unprefixed[..unprefixed.len() - trimmed.len()],
        );
    }
    let addr = trimmed.trim_end();
    let (host, port) = decode_address(c, addr, scheme)?;
    if addr.len() != trimmed.len() {
        c.record_str_indexed(f.padding, 1, &trimmed[addr.len()..]);
    }
    let mut transport = scheme.transport(None);
    if let Some(query) = query {
        c.record_str(f.query_start, &body[authority.len()..authority.len() + 1]);
        let mut fields = DelimitedFields::new(query, '&', f.separator);
        let mut index = 0;
        while let Some(pair) = fields.next(c) {
            c.scope_str_indexed(f.parameter, index, pair, |c| {
                if let Some((k, v)) = pair.split_once('=')
                    && k.eq_ignore_ascii_case("transport")
                {
                    c.record_str(f.transport_key, k);
                    c.record_str(f.equals, &pair[k.len()..k.len() + 1]);
                    transport = c.try_map_str(f.transport, v, |s| {
                        if s.eq_ignore_ascii_case("udp") {
                            Ok(scheme.transport(Some(true)))
                        } else if s.eq_ignore_ascii_case("tcp") {
                            Ok(scheme.transport(Some(false)))
                        } else {
                            Err(IceServerError::Transport)
                        }
                    })?;
                } else if !pair.is_empty() {
                    c.try_map_redacted_str(f.extension, pair, |_| Ok::<_, IceServerError>(()))?;
                }
                Ok::<_, IceServerError>(())
            })?;
            index += 1;
        }
    }
    c.take_bytes(input.len())?;
    Ok((
        Endpoint {
            scheme,
            host,
            port,
            transport,
        },
        user,
    ))
}

fn decode_address<'a, C: TextCursor<'a>>(
    c: &mut C,
    addr: &'a str,
    scheme: Scheme,
) -> Result<(&'a str, u16), IceServerError> {
    let f = &Endpoint::F;
    let (host, suffix) = if let Some(ipv6) = addr.strip_prefix('[') {
        c.record_str(f.open_bracket, &addr[..1]);
        let Some((host, suffix)) = ipv6.split_once(']') else {
            return c.try_map_redacted_str(f.host, ipv6, |_| Err(IceServerError::Brackets));
        };
        c.try_map_str(f.host, host, |s| {
            s.parse::<Ipv6Addr>().map_err(IceServerError::Ipv6)
        })?;
        c.record_str(f.close_bracket, &ipv6[host.len()..host.len() + 1]);
        (host, suffix)
    } else {
        let (host, suffix) = if addr.parse::<Ipv6Addr>().is_ok() {
            (addr, "")
        } else {
            addr.split_at(addr.find(':').unwrap_or(addr.len()))
        };
        if host.is_empty()
            || host.contains(['/', '@', '#', '[', ']'])
            || host.contains(char::is_whitespace)
        {
            return c.try_map_redacted_str(f.host, host, |_| Err(IceServerError::Host));
        }
        c.record_str(f.host, host);
        (host, suffix)
    };
    let port = if suffix.is_empty() {
        if scheme.secure() {
            SECURE_STUN_PORT
        } else {
            STUN_PORT
        }
    } else {
        let Some(token) = suffix.strip_prefix(':') else {
            return c
                .try_map_redacted_str(f.port_separator, suffix, |_| Err(IceServerError::Brackets));
        };
        c.record_str(f.port_separator, &suffix[..1]);
        c.try_map_checked_uint_str(
            f.port,
            token,
            |s| s.parse::<u16>().map_err(IceServerError::Port),
            |port| match port {
                0 => Err(IceServerError::ZeroPort),
                _ => Ok(port),
            },
        )?
    };
    Ok((host, port))
}
