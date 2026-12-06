//! RFC 8445 / RFC 8839 / RFC 6544: ICE SDP Attributes (`a=ice-lite`, `a=ice-ufrag`,
//! `a=ice-pwd`, `a=ice-options`, `a=candidate`) and standard candidate priority calculation.

use std::{
    fmt,
    net::{IpAddr, SocketAddr},
    str::FromStr,
};

use sdp_formats::{
    attributes::{SDPAttribute, SDPTrivialAttribute, extension::SdpAttributeExtension},
    errors::SDPError,
};

/// RFC 8445 §5.1.2.2 Recommended type preferences.
pub const TYPE_PREF_UDP_HOST: u32 = 126;
pub const TYPE_PREF_PRFLX: u32 = 110;
pub const TYPE_PREF_SRFLX: u32 = 100;
/// RFC 6544 §4.1 TCP passive host candidate type preference (lower than UDP so UDP is preferred).
pub const TYPE_PREF_TCP_PASSIVE_HOST: u32 = 90;
pub const TYPE_PREF_RELAY: u32 = 0;

/// Compute RFC 8445 §5.1.2.1 candidate priority:
/// `priority = (2^24) * type_preference + (2^8) * local_preference + (256 - component_id)`
#[inline]
pub const fn compute_candidate_priority(
    type_preference: u32,
    local_preference: u32,
    component: u16,
) -> u32 {
    let comp_term = 256u32.saturating_sub(component as u32) & 0xFF;
    ((type_preference & 0xFF) << 24) | ((local_preference & 0xFFFF) << 8) | comp_term
}

/// Compute unique local preference (`0..=65535`) per candidate index and address family
/// (preferring IPv6 slightly above IPv4 per RFC 8421 dual-stack guidelines).
#[inline]
pub const fn compute_local_preference(ip: IpAddr, index: usize) -> u32 {
    let raw = (index as u32).saturating_mul(2);
    let offset = if raw > 65530 { 65530 } else { raw };
    match ip {
        IpAddr::V6(_) => 65535 - offset,
        IpAddr::V4(_) => 65534 - offset,
    }
}

/// Deterministic RFC 8445 §5.1.1.3 foundation string from `(candidate_type, ip, transport)`.
pub fn compute_foundation(cand_type: &str, ip: IpAddr, transport: &str) -> String {
    let mut hash: u32 = 0x811c_9dc5;
    for b in cand_type
        .as_bytes()
        .iter()
        .chain(transport.as_bytes())
        .chain(b":")
    {
        hash ^= *b as u32;
        hash = hash.wrapping_mul(0x0100_0193);
    }
    match ip {
        IpAddr::V4(v4) => {
            for b in v4.octets() {
                hash ^= b as u32;
                hash = hash.wrapping_mul(0x0100_0193);
            }
        }
        IpAddr::V6(v6) => {
            for b in v6.octets() {
                hash ^= b as u32;
                hash = hash.wrapping_mul(0x0100_0193);
            }
        }
    }
    format!("{:08x}", hash)
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IceLite;

impl SdpAttributeExtension for IceLite {
    fn attr_name() -> &'static str {
        "ice-lite"
    }

    fn value(&self) -> Option<String> {
        None
    }

    fn into_attr(self) -> SDPAttribute {
        SDPAttribute::Trivial(SDPTrivialAttribute {
            name: Self::attr_name().to_owned(),
            value: None,
        })
    }

    fn try_from_attr(attr: &SDPAttribute) -> Result<Self, SDPError> {
        match attr {
            SDPAttribute::Trivial(t) if t.name == Self::attr_name() => Ok(Self),
            _ => Err(SDPError::InvalidAttributeExtension(format!(
                "{} not match {} extension",
                attr,
                Self::attr_name()
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IceUfrag(pub String);

impl SdpAttributeExtension for IceUfrag {
    fn attr_name() -> &'static str {
        "ice-ufrag"
    }

    fn value(&self) -> Option<String> {
        Some(self.0.clone())
    }

    fn into_attr(self) -> SDPAttribute {
        SDPAttribute::Trivial(SDPTrivialAttribute {
            name: Self::attr_name().to_owned(),
            value: Some(self.0),
        })
    }

    fn try_from_attr(attr: &SDPAttribute) -> Result<Self, SDPError> {
        match attr {
            SDPAttribute::Trivial(t) if t.name == Self::attr_name() => {
                let raw = t.value.as_deref().ok_or_else(|| {
                    SDPError::InvalidAttributeExtension("missing value for ice-ufrag".to_owned())
                })?;
                Ok(Self(raw.trim().to_owned()))
            }
            _ => Err(SDPError::InvalidAttributeExtension(format!(
                "{} not match {} extension",
                attr,
                Self::attr_name()
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IcePwd(pub String);

impl SdpAttributeExtension for IcePwd {
    fn attr_name() -> &'static str {
        "ice-pwd"
    }

    fn value(&self) -> Option<String> {
        Some(self.0.clone())
    }

    fn into_attr(self) -> SDPAttribute {
        SDPAttribute::Trivial(SDPTrivialAttribute {
            name: Self::attr_name().to_owned(),
            value: Some(self.0),
        })
    }

    fn try_from_attr(attr: &SDPAttribute) -> Result<Self, SDPError> {
        match attr {
            SDPAttribute::Trivial(t) if t.name == Self::attr_name() => {
                let raw = t.value.as_deref().ok_or_else(|| {
                    SDPError::InvalidAttributeExtension("missing value for ice-pwd".to_owned())
                })?;
                Ok(Self(raw.trim().to_owned()))
            }
            _ => Err(SDPError::InvalidAttributeExtension(format!(
                "{} not match {} extension",
                attr,
                Self::attr_name()
            ))),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IceOptions(pub Vec<String>);

impl IceOptions {
    pub fn trickle() -> Self {
        Self(vec!["trickle".to_owned()])
    }

    pub fn has_trickle(&self) -> bool {
        self.0.iter().any(|o| o.eq_ignore_ascii_case("trickle"))
    }
}

impl SdpAttributeExtension for IceOptions {
    fn attr_name() -> &'static str {
        "ice-options"
    }

    fn value(&self) -> Option<String> {
        Some(self.0.join(" "))
    }

    fn into_attr(self) -> SDPAttribute {
        SDPAttribute::Trivial(SDPTrivialAttribute {
            name: Self::attr_name().to_owned(),
            value: self.into_value(),
        })
    }

    fn try_from_attr(attr: &SDPAttribute) -> Result<Self, SDPError> {
        match attr {
            SDPAttribute::Trivial(t) if t.name == Self::attr_name() => {
                let raw = t.value.as_deref().ok_or_else(|| {
                    SDPError::InvalidAttributeExtension("missing value for ice-options".to_owned())
                })?;
                Ok(Self(raw.split_whitespace().map(|s| s.to_owned()).collect()))
            }
            _ => Err(SDPError::InvalidAttributeExtension(format!(
                "{} not match {} extension",
                attr,
                Self::attr_name()
            ))),
        }
    }
}

/// RFC 8839 §5.1 ICE Candidate (`a=candidate:<foundation> <component> <transport> <priority> <addr> <port> typ <type> ...`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub foundation: String,
    pub component: u16,
    pub transport: String,
    pub priority: u32,
    pub connection_address: String,
    pub port: u16,
    pub candidate_type: String,
    pub extensions: Vec<(String, String)>,
}

impl Candidate {
    /// Construct a UDP host candidate with RFC 8445 §5.1.2.1 unique priority.
    pub fn udp_host_indexed(index: usize, ip: IpAddr, port: u16) -> Self {
        let local_pref = compute_local_preference(ip, index);
        Self {
            foundation: compute_foundation("host", ip, "udp"),
            component: 1,
            transport: "udp".to_owned(),
            priority: compute_candidate_priority(TYPE_PREF_UDP_HOST, local_pref, 1),
            connection_address: ip.to_string(),
            port,
            candidate_type: "host".to_owned(),
            extensions: Vec::new(),
        }
    }

    /// Construct a UDP host candidate with explicit foundation (backwards-compatible helper).
    pub fn udp_host(foundation: impl Into<String>, ip: IpAddr, port: u16) -> Self {
        let local_pref = compute_local_preference(ip, 0);
        Self {
            foundation: foundation.into(),
            component: 1,
            transport: "udp".to_owned(),
            priority: compute_candidate_priority(TYPE_PREF_UDP_HOST, local_pref, 1),
            connection_address: ip.to_string(),
            port,
            candidate_type: "host".to_owned(),
            extensions: Vec::new(),
        }
    }

    /// Construct an RFC 6544 §4.5 passive TCP host candidate (`tcptype passive`).
    pub fn tcp_passive_host(index: usize, ip: IpAddr, port: u16) -> Self {
        let local_pref = compute_local_preference(ip, index);
        Self {
            foundation: compute_foundation("host", ip, "tcp"),
            component: 1,
            transport: "tcp".to_owned(),
            priority: compute_candidate_priority(TYPE_PREF_TCP_PASSIVE_HOST, local_pref, 1),
            connection_address: ip.to_string(),
            port,
            candidate_type: "host".to_owned(),
            extensions: vec![("tcptype".to_owned(), "passive".to_owned())],
        }
    }

    /// Construct a UDP server-reflexive (`srflx`) candidate discovered via STUN.
    pub fn udp_srflx(index: usize, mapped: SocketAddr, base: SocketAddr) -> Self {
        let local_pref = compute_local_preference(mapped.ip(), index);
        Self {
            foundation: compute_foundation("srflx", mapped.ip(), "udp"),
            component: 1,
            transport: "udp".to_owned(),
            priority: compute_candidate_priority(TYPE_PREF_SRFLX, local_pref, 1),
            connection_address: mapped.ip().to_string(),
            port: mapped.port(),
            candidate_type: "srflx".to_owned(),
            extensions: vec![
                ("raddr".to_owned(), base.ip().to_string()),
                ("rport".to_owned(), base.port().to_string()),
            ],
        }
    }

    /// Construct a UDP peer-reflexive (`prflx`) candidate learned during connectivity checks.
    pub fn udp_prflx(priority: u32, addr: SocketAddr) -> Self {
        Self {
            foundation: compute_foundation("prflx", addr.ip(), "udp"),
            component: 1,
            transport: "udp".to_owned(),
            priority,
            connection_address: addr.ip().to_string(),
            port: addr.port(),
            candidate_type: "prflx".to_owned(),
            extensions: Vec::new(),
        }
    }

    /// Construct a UDP relayed (`relay`) candidate allocated via TURN.
    pub fn udp_relay(index: usize, relayed: SocketAddr, base: SocketAddr) -> Self {
        let local_pref = compute_local_preference(relayed.ip(), index);
        Self {
            foundation: compute_foundation("relay", relayed.ip(), "udp"),
            component: 1,
            transport: "udp".to_owned(),
            priority: compute_candidate_priority(TYPE_PREF_RELAY, local_pref, 1),
            connection_address: relayed.ip().to_string(),
            port: relayed.port(),
            candidate_type: "relay".to_owned(),
            extensions: vec![
                ("raddr".to_owned(), base.ip().to_string()),
                ("rport".to_owned(), base.port().to_string()),
            ],
        }
    }

    pub fn socket_addr(&self) -> Option<SocketAddr> {
        let ip: IpAddr = self.connection_address.parse().ok()?;
        Some(SocketAddr::new(ip, self.port))
    }

    pub fn is_udp(&self) -> bool {
        self.transport.eq_ignore_ascii_case("udp")
    }

    pub fn is_tcp(&self) -> bool {
        self.transport.eq_ignore_ascii_case("tcp")
    }

    pub fn tcp_type(&self) -> Option<&str> {
        self.extensions
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("tcptype"))
            .map(|(_, v)| v.as_str())
    }
}

impl SdpAttributeExtension for Candidate {
    fn attr_name() -> &'static str {
        "candidate"
    }

    fn value(&self) -> Option<String> {
        let mut s = format!(
            "{} {} {} {} {} {} typ {}",
            self.foundation,
            self.component,
            self.transport,
            self.priority,
            self.connection_address,
            self.port,
            self.candidate_type
        );
        for (k, v) in &self.extensions {
            s.push(' ');
            s.push_str(k);
            s.push(' ');
            s.push_str(v);
        }
        Some(s)
    }

    fn into_attr(self) -> SDPAttribute {
        SDPAttribute::Trivial(SDPTrivialAttribute {
            name: Self::attr_name().to_owned(),
            value: self.into_value(),
        })
    }

    fn try_from_attr(attr: &SDPAttribute) -> Result<Self, SDPError> {
        match attr {
            SDPAttribute::Trivial(t) if t.name == Self::attr_name() => {
                let raw = t.value.as_deref().ok_or_else(|| {
                    SDPError::InvalidAttributeExtension("missing value for candidate".to_owned())
                })?;
                raw.parse().map_err(SDPError::InvalidAttributeExtension)
            }
            _ => Err(SDPError::InvalidAttributeExtension(format!(
                "{} not match {} extension",
                attr,
                Self::attr_name()
            ))),
        }
    }
}

impl FromStr for Candidate {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let trimmed = s.trim().strip_prefix("candidate:").unwrap_or(s.trim());
        let tokens: Vec<&str> = trimmed.split_whitespace().collect();
        if tokens.len() < 8 || tokens[6] != "typ" {
            return Err(format!("invalid ice candidate: {}", s));
        }
        let foundation = tokens[0].to_owned();
        let component: u16 = tokens[1]
            .parse()
            .map_err(|e| format!("invalid candidate component: {}", e))?;
        let transport = tokens[2].to_owned();
        let priority: u32 = tokens[3]
            .parse()
            .map_err(|e| format!("invalid candidate priority: {}", e))?;
        let connection_address = tokens[4].to_owned();
        let port: u16 = tokens[5]
            .parse()
            .map_err(|e| format!("invalid candidate port: {}", e))?;
        let candidate_type = tokens[7].to_owned();

        let mut extensions = Vec::new();
        let mut idx = 8;
        while idx + 1 < tokens.len() {
            extensions.push((tokens[idx].to_owned(), tokens[idx + 1].to_owned()));
            idx += 2;
        }

        Ok(Self {
            foundation,
            component,
            transport,
            priority,
            connection_address,
            port,
            candidate_type,
            extensions,
        })
    }
}

impl fmt::Display for Candidate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.clone().into_attr().fmt(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    #[test]
    fn test_candidate_unique_priorities_and_tcp_passive() {
        let v6 = IpAddr::V6(Ipv6Addr::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 1));
        let v4_a = IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10));
        let v4_b = IpAddr::V4(Ipv4Addr::new(10, 0, 0, 5));

        let c_v6 = Candidate::udp_host_indexed(0, v6, 8000);
        let c_v4_a = Candidate::udp_host_indexed(1, v4_a, 8000);
        let c_v4_b = Candidate::udp_host_indexed(2, v4_b, 8000);
        let c_tcp = Candidate::tcp_passive_host(0, v4_a, 8000);

        assert!(c_v6.priority > c_v4_a.priority);
        assert!(c_v4_a.priority > c_v4_b.priority);
        assert!(c_v4_b.priority > c_tcp.priority);
        assert_ne!(c_v4_a.foundation, c_tcp.foundation);
        assert_eq!(c_tcp.tcp_type(), Some("passive"));

        let reparsed: Candidate = c_tcp.value().unwrap().parse().unwrap();
        assert_eq!(reparsed, c_tcp);
    }
}
