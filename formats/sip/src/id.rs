//! Validated GB/T 28181 20-digit device/channel/server identifier and redacted SIP URI.

use std::{
    fmt,
    net::{Ipv6Addr, SocketAddr},
    str::FromStr,
};

use wire_codec::InspectLabel;

use crate::errors::{SipFormatError, SipFormatResult};

/// Validated 20-digit GB/T 28181 unified coding ID.
///
/// Layout: `center(8) + industry(2) + type(3) + serial(7)`.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GbDeviceId(String);

impl GbDeviceId {
    pub const LEN: usize = 20;

    pub fn try_new(raw: impl AsRef<str>) -> SipFormatResult<Self> {
        let s = raw.as_ref();
        if s.len() != Self::LEN || !s.bytes().all(|b| b.is_ascii_digit()) {
            return Err(SipFormatError::InvalidDeviceId);
        }
        Ok(Self(s.to_owned()))
    }

    #[inline]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    #[inline]
    pub fn center_code(&self) -> &str {
        &self.0[0..8]
    }

    #[inline]
    pub fn industry_code(&self) -> &str {
        &self.0[8..10]
    }

    #[inline]
    pub fn type_code(&self) -> &str {
        &self.0[10..13]
    }

    #[inline]
    pub fn serial(&self) -> &str {
        &self.0[13..20]
    }

    #[inline]
    pub fn is_camera(&self) -> bool {
        matches!(self.type_code(), "131" | "132")
    }

    #[inline]
    pub fn is_nvr(&self) -> bool {
        self.type_code() == "118"
    }

    #[inline]
    pub fn is_sip_server(&self) -> bool {
        self.type_code() == "200"
    }
}

impl FromStr for GbDeviceId {
    type Err = SipFormatError;

    fn from_str(s: &str) -> SipFormatResult<Self> {
        Self::try_new(s)
    }
}

impl fmt::Display for GbDeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl fmt::Debug for GbDeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "GbDeviceId({})", self.0)
    }
}

impl InspectLabel for GbDeviceId {
    fn inspect_label(&self) -> Option<std::borrow::Cow<'static, str>> {
        Some(std::borrow::Cow::Owned(self.0.clone()))
    }
}

/// Parsed SIP URI (`sip:` / `sips:`) whose `Debug` redacts userinfo passwords and query strings.
#[derive(Clone, PartialEq, Eq)]
pub struct SipUri {
    pub scheme: String,
    pub user: Option<String>,
    pub has_password: bool,
    pub host: String,
    pub port: Option<u16>,
    pub params: String,
}

impl SipUri {
    /// Build a GB/T 28181 Request-URI without reparsing or losing a port
    /// when the destination address contains colons.
    pub fn for_endpoint(id: &GbDeviceId, endpoint: SocketAddr) -> Self {
        Self {
            scheme: "sip".to_owned(),
            user: Some(id.to_string()),
            has_password: false,
            host: endpoint.ip().to_string(),
            port: Some(endpoint.port()),
            params: String::new(),
        }
    }

    pub fn parse(raw: &str) -> SipFormatResult<Self> {
        if crate::message::contains_ctl(raw) {
            return Err(SipFormatError::InvalidUri);
        }
        let trimmed = raw.trim().trim_start_matches('<').trim_end_matches('>');
        let (scheme, rest) = trimmed.split_once(':').ok_or(SipFormatError::InvalidUri)?;
        let scheme_lower = scheme.to_ascii_lowercase();
        if scheme_lower != "sip" && scheme_lower != "sips" {
            return Err(SipFormatError::InvalidUri);
        }
        // Strip headers/query before host parsing without storing raw credentials.
        let before_query = rest.split('?').next().unwrap_or(rest);
        let (authority_and_user, params) = match before_query.split_once(';') {
            Some((a, p)) => (a, p.to_owned()),
            None => (before_query, String::new()),
        };
        let (user, has_password, hostport) = match authority_and_user.rsplit_once('@') {
            Some((userinfo, hp)) => {
                let (u, pw) = match userinfo.split_once(':') {
                    Some((u, _)) => (u, true),
                    None => (userinfo, false),
                };
                let decoded = percent_encoding::percent_decode_str(u)
                    .decode_utf8()
                    .map_err(|_| SipFormatError::InvalidUri)?
                    .into_owned();
                if decoded.is_empty() || crate::message::contains_ctl(&decoded) {
                    return Err(SipFormatError::InvalidUri);
                }
                (Some(decoded), pw, hp)
            }
            None => (None, false, authority_and_user),
        };
        // The URI uses a literal ':'. Via sent-by instead permits linear
        // whitespace around the COLON separator (RFC 3261 §25.1).
        if hostport.contains(char::is_whitespace) {
            return Err(SipFormatError::InvalidUri);
        }
        let (host, port) = split_host_port(hostport).ok_or(SipFormatError::InvalidUri)?;
        let port = port
            .map(str::parse)
            .transpose()
            .map_err(|_| SipFormatError::InvalidUri)?;
        Ok(Self {
            scheme: scheme_lower,
            user,
            has_password,
            host: host.to_owned(),
            port,
            params,
        })
    }

    pub fn try_to_wire_string(&self) -> SipFormatResult<String> {
        if crate::message::contains_ctl(&self.scheme)
            || self
                .user
                .as_deref()
                .is_some_and(crate::message::contains_ctl)
            || crate::message::contains_ctl(&self.host)
            || crate::message::contains_ctl(&self.params)
        {
            return Err(SipFormatError::InvalidUri);
        }
        let mut out = String::new();
        out.push_str(&self.scheme);
        out.push(':');
        if let Some(ref u) = self.user {
            out.push_str(u);
            out.push('@');
        }
        self.push_host_port(&mut out);
        if !self.params.is_empty() {
            out.push(';');
            out.push_str(&self.params);
        }
        Ok(out)
    }

    fn push_host_port(&self, out: &mut String) {
        if self.host.contains(':') && !self.host.starts_with('[') {
            out.push('[');
            out.push_str(&self.host);
            out.push(']');
        } else {
            out.push_str(&self.host);
        }
        if let Some(p) = self.port {
            out.push(':');
            out.push_str(&p.to_string());
        }
    }

    /// Safe representation omitting userinfo passwords and query strings.
    pub fn redacted_string(&self) -> String {
        let user = if self.user.is_some() {
            if self.has_password {
                "[redacted]:[redacted]@"
            } else {
                "[redacted]@"
            }
        } else {
            ""
        };
        let mut out = format!("{}:{user}", self.scheme);
        self.push_host_port(&mut out);
        out
    }
}

impl fmt::Debug for SipUri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SipUri({})", self.redacted_string())
    }
}

impl fmt::Display for SipUri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.try_to_wire_string() {
            Ok(uri) => f.write_str(&uri),
            Err(_) => f.write_str("<invalid SIP URI>"),
        }
    }
}

/// RFC 3261 §25.1 hostport and Via sent-by share IPv6reference. Keep
/// borrowed spans for Via inspection. The received parameter is not sent-by.
pub(crate) fn split_host_port(raw: &str) -> Option<(&str, Option<&str>)> {
    let (host, tail) = if let Some(rest) = raw.strip_prefix('[') {
        let (addr, tail) = rest.split_once(']')?;
        addr.parse::<Ipv6Addr>().ok()?;
        (addr, tail.trim_start())
    } else {
        let (host, tail) = raw.split_at(raw.find(':').unwrap_or(raw.len()));
        let host = host.trim_end();
        if host.is_empty() || host.contains(['[', ']']) || host.contains(char::is_whitespace) {
            return None;
        }
        (host, tail)
    };
    let port = if tail.is_empty() {
        None
    } else {
        Some(tail.strip_prefix(':')?.trim_start())
    };
    Some((host, port))
}
