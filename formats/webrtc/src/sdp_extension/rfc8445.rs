//! RFC 8445 / RFC 8839 / RFC 6544: ICE SDP Attributes (`a=ice-lite`, `a=ice-ufrag`,
//! `a=ice-pwd`, `a=ice-options`, `a=ice-pacing`, `a=candidate`) and standard candidate priority calculation.

use std::{
    fmt,
    net::{IpAddr, SocketAddr},
    str::FromStr,
};

use sdp_formats::{
    attributes::{SDPAttribute, SDPTrivialAttribute, extension::SdpAttributeExtension, parse_uint},
    errors::SDPError,
};
use wire_codec::{DelimitedFields, StructSchema, TextCursor, TextInspect, WireSchema};

/// RFC 8445 §5.1.2.2 Recommended type preferences.
pub const TYPE_PREF_UDP_HOST: u32 = 126;
pub const TYPE_PREF_PRFLX: u32 = 110;
pub const TYPE_PREF_SRFLX: u32 = 100;
/// RFC 6544 §4.1 TCP active/passive host candidate type preferences (lower than UDP so UDP is preferred).
pub const TYPE_PREF_TCP_ACTIVE_HOST: u32 = 95;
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
pub fn compute_foundation(
    cand_type: &CandidateType,
    ip: IpAddr,
    transport: &CandidateTransport,
) -> String {
    let mut hash: u32 = 0x811c_9dc5;
    for b in cand_type
        .as_str()
        .as_bytes()
        .iter()
        .chain(transport.as_str().as_bytes())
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
            SDPAttribute::Trivial(t) if t.name == Self::attr_name() => {
                if t.value.is_some() {
                    return Err(SDPError::InvalidAttributeExtension(Self::attr_name()));
                }
                Ok(Self)
            }
            _ => Err(SDPError::UnexpectedAttribute(Self::attr_name())),
        }
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct IceUfrag(pub String);

impl fmt::Debug for IceUfrag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IceUfrag").finish_non_exhaustive()
    }
}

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
        Ok(Self(
            super::identifier_value(attr, Self::attr_name())?.to_owned(),
        ))
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct IcePwd(pub String);

impl fmt::Debug for IcePwd {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IcePwd").finish_non_exhaustive()
    }
}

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
        Ok(Self(
            super::identifier_value(attr, Self::attr_name())?.to_owned(),
        ))
    }
}

/// ICE credentials present at one level of an SDP or trickle fragment.
/// Either attribute may inherit its value from the session.
#[derive(Clone, Default, PartialEq, Eq, WireSchema)]
#[wire(name = "ice_credential_attributes", spec = media_standards::RFC8839, syntax = "5.4")]
pub struct IceCredentialAttributes {
    /// Username fragment identifying the ICE generation.
    #[wire(domain = Identifier)]
    pub ice_ufrag: Option<String>,
    /// Password for the same ICE generation.
    #[wire(domain = Text)]
    pub ice_pwd: Option<String>,
}

impl fmt::Debug for IceCredentialAttributes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IceCredentialAttributes")
            .finish_non_exhaustive()
    }
}

/// Session defaults and overrides for a single selected media section.
/// Preserve both sets for RFC 8840 §4.4 serialization.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScopedIceCredentials {
    pub session: IceCredentialAttributes,
    pub media: IceCredentialAttributes,
}

impl ScopedIceCredentials {
    /// A pair advertised only on the selected media section.
    pub fn for_media(ufrag: String, pwd: String) -> Self {
        Self {
            session: IceCredentialAttributes::default(),
            media: IceCredentialAttributes {
                ice_ufrag: Some(ufrag),
                ice_pwd: Some(pwd),
            },
        }
    }

    /// RFC 8839 §5.4 gives each media-level attribute precedence independently.
    pub fn into_effective(self) -> IceCredentialAttributes {
        IceCredentialAttributes {
            ice_ufrag: self.media.ice_ufrag.or(self.session.ice_ufrag),
            ice_pwd: self.media.ice_pwd.or(self.session.ice_pwd),
        }
    }
}

/// Explicit connectivity-check interval in milliseconds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "sdp_ice_pacing", spec = media_standards::RFC8839, syntax = "5.5")]
#[wire_transient(padding, local, doc = "Whitespace surrounding the attribute value.")]
pub struct IcePacing {
    /// Desired connectivity-check pacing interval, encoded as one to ten digits.
    #[wire(domain = Numeric, unit = "ms")]
    millis: u64,
}

impl IcePacing {
    const MAX_DIGITS: usize = 10;

    pub const fn millis(self) -> u64 {
        self.millis
    }
}

impl TryFrom<u64> for IcePacing {
    type Error = SDPError;

    fn try_from(millis: u64) -> Result<Self, Self::Error> {
        if millis >= 10u64.pow(Self::MAX_DIGITS as u32) {
            return Err(SDPError::InvalidAttributeExtension(Self::attr_name()));
        }
        Ok(Self { millis })
    }
}

impl SdpAttributeExtension for IcePacing {
    fn attr_name() -> &'static str {
        "ice-pacing"
    }

    fn value(&self) -> Option<String> {
        Some(self.millis.to_string())
    }

    fn into_attr(self) -> SDPAttribute {
        SDPAttribute::Trivial(SDPTrivialAttribute {
            name: Self::attr_name().to_owned(),
            value: self.value(),
        })
    }

    fn try_from_attr(attr: &SDPAttribute) -> Result<Self, SDPError> {
        super::attribute_value(attr, Self::attr_name())?.parse()
    }
}

impl TextInspect for IcePacing {
    type Error = SDPError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        cursor.with_trimmed_str(Self::F.padding, |c, raw| {
            // Rust accepts a leading '+' and arbitrarily many leading zeros.
            // Both the decimal spelling and the numeric value are constrained.
            let millis = if raw.len() > Self::MAX_DIGITS || raw.starts_with('+') {
                c.try_map_str(Self::F.millis, raw, |_| {
                    Err(SDPError::InvalidAttributeExtension(Self::attr_name()))
                })?
            } else {
                parse_uint(c, Self::F.millis, raw, Self::attr_name())?
            };
            Ok(Self { millis })
        })
    }
}

impl FromStr for IcePacing {
    type Err = SDPError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_text(s)
    }
}

/// Strongly-typed SDP `a=ice-options` token (IANA `ice-options` registry + RFC 8839 §5.6).
#[derive(Debug, Clone, PartialEq, Eq, Hash, wire_codec::InspectLabel)]
#[inspect(table = "ice.option", spec = media_standards::RFC8839, clause = "5.6", reference(spec = media_standards::IANA_ICE))]
pub enum IceOption {
    /// RFC 6679 ECN connectivity testing for RTP over UDP.
    #[inspect(value = "rtp+ecn")]
    RtpEcn,
    /// RFC 8838 Trickle ICE (`trickle`).
    #[inspect(value = "trickle")]
    Trickle,
    /// RFC 8445 ICE2 (`ice2`).
    #[inspect(value = "ice2")]
    Ice2,
    /// ICE Renomination (`renomination`).
    #[inspect(value = "renomination", status = private)]
    Renomination,
    /// Forward-compatible unknown option token per RFC 8839 §5.6.
    #[inspect(none)]
    Unknown(String),
}

impl IceOption {
    pub fn as_str(&self) -> &str {
        match self {
            Self::RtpEcn => "rtp+ecn",
            Self::Trickle => "trickle",
            Self::Ice2 => "ice2",
            Self::Renomination => "renomination",
            Self::Unknown(s) => s.as_str(),
        }
    }
}

impl FromStr for IceOption {
    type Err = SDPError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let trimmed = s.trim();
        // RFC 8839 §§5.1, 5.6 use ice-char. Continue accepting hyphenated
        // extension names used by existing peers.
        if trimmed.is_empty() {
            return Err(SDPError::MissingAttributeValue(IceOptions::attr_name()));
        }
        if !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'/' | b'-'))
        {
            return Err(SDPError::InvalidAttributeExtension(IceOptions::attr_name()));
        }
        if trimmed.eq_ignore_ascii_case("rtp+ecn") {
            Ok(Self::RtpEcn)
        } else if trimmed.eq_ignore_ascii_case("trickle") {
            Ok(Self::Trickle)
        } else if trimmed.eq_ignore_ascii_case("ice2") {
            Ok(Self::Ice2)
        } else if trimmed.eq_ignore_ascii_case("renomination") {
            Ok(Self::Renomination)
        } else {
            Ok(Self::Unknown(trimmed.to_owned()))
        }
    }
}

impl fmt::Display for IceOption {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Ordered list of ICE options advertised for a transport.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "sdp_ice_options", spec = media_standards::RFC8839, syntax = "5.6")]
#[wire_transient(separator, domain = Fixed, doc = "Space separating ICE option tags.")]
#[wire_transient(padding, local, doc = "Whitespace surrounding the attribute value.")]
pub struct IceOptions(
    #[wire(
        name = "option",
        values = IceOption,
        doc = "Ordered ICE extension tag advertised by the sender."
    )]
    pub Vec<IceOption>,
);

impl IceOptions {
    pub fn trickle() -> Self {
        Self(vec![IceOption::Trickle])
    }

    pub fn has_trickle(&self) -> bool {
        self.0.contains(&IceOption::Trickle)
    }

    pub fn contains(&self, opt: &IceOption) -> bool {
        self.0.contains(opt)
    }
}

impl SdpAttributeExtension for IceOptions {
    fn attr_name() -> &'static str {
        "ice-options"
    }

    fn value(&self) -> Option<String> {
        Some(
            self.0
                .iter()
                .map(IceOption::as_str)
                .collect::<Vec<_>>()
                .join(" "),
        )
    }

    fn into_attr(self) -> SDPAttribute {
        SDPAttribute::Trivial(SDPTrivialAttribute {
            name: Self::attr_name().to_owned(),
            value: self.into_value(),
        })
    }

    fn try_from_attr(attr: &SDPAttribute) -> Result<Self, SDPError> {
        super::attribute_value(attr, Self::attr_name())?.parse()
    }
}

impl TextInspect for IceOptions {
    type Error = SDPError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        cursor.with_trimmed_str(Self::F.padding, |c, raw| {
            let mut fields = DelimitedFields::new(raw, ' ', Self::F.separator);
            let mut options = Vec::new();
            while let Some(token) = fields.next(c) {
                options.push(c.try_map_str_indexed(
                    Self::F.option,
                    options.len() as u32,
                    token,
                    IceOption::from_str,
                )?);
            }
            Ok(Self(options))
        })
    }
}

impl FromStr for IceOptions {
    type Err = SDPError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse_text(s)
    }
}

/// RFC 8839 §5.1 ICE Candidate component ID (`1` = RTP, `2` = RTCP).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, wire_codec::InspectLabel)]
#[inspect(table = "ice.component", spec = media_standards::RFC8839, clause = "5.1")]
pub enum CandidateComponent {
    /// First component, carrying RTP when the media uses RTP.
    #[inspect(value = 1)]
    Rtp,
    /// Second component, carrying RTCP when transported separately.
    #[inspect(value = 2)]
    Rtcp,
    #[inspect(none)]
    Other(u16),
}

impl CandidateComponent {
    pub const fn from_u16(id: u16) -> Self {
        match id {
            1 => Self::Rtp,
            2 => Self::Rtcp,
            other => Self::Other(other),
        }
    }

    pub const fn as_u16(self) -> u16 {
        match self {
            Self::Rtp => 1,
            Self::Rtcp => 2,
            Self::Other(v) => v,
        }
    }

    fn parse_id(s: &str) -> Result<u16, SDPError> {
        s.parse()
            .map_err(|e| SDPError::integer("candidate.component", e))
    }

    fn checked_id(id: u16) -> Result<Self, SDPError> {
        if id == 0 || id > 256 {
            return Err(SDPError::InvalidAttributeExtension("candidate.component"));
        }
        Ok(Self::from_u16(id))
    }
}

impl FromStr for CandidateComponent {
    type Err = SDPError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::checked_id(Self::parse_id(s)?)
    }
}

impl fmt::Display for CandidateComponent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.as_u16())
    }
}

/// RFC 8839 §5.1 / RFC 6544 §4.5 ICE Candidate transport protocol.
#[derive(Debug, Clone, PartialEq, Eq, Hash, wire_codec::InspectLabel)]
#[inspect(table = "ice.transport", ascii_case_insensitive, spec = media_standards::IANA_ICE)]
pub enum CandidateTransport {
    /// ICE over UDP.
    #[inspect(value = "UDP", label = "UDP", spec = media_standards::RFC8839, clause = "5.1")]
    Udp,
    /// ICE over TCP.
    #[inspect(value = "TCP", label = "TCP", spec = media_standards::RFC6544, clause = "4.5")]
    Tcp,
    #[inspect(none)]
    Other(String),
}

impl CandidateTransport {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Udp => "udp",
            Self::Tcp => "tcp",
            Self::Other(s) => s.as_str(),
        }
    }
}

impl FromStr for CandidateTransport {
    type Err = SDPError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return Err(SDPError::MissingAttributeValue("candidate.transport"));
        }
        if trimmed.eq_ignore_ascii_case("udp") {
            Ok(Self::Udp)
        } else if trimmed.eq_ignore_ascii_case("tcp") {
            Ok(Self::Tcp)
        } else {
            Ok(Self::Other(trimmed.to_owned()))
        }
    }
}

impl fmt::Display for CandidateTransport {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// RFC 8839 §5.1 ICE Candidate connection address (`IpAddr` or `.local` mDNS / FQDN hostname).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum CandidateAddress {
    Ip(IpAddr),
    Fqdn(String),
}

impl CandidateAddress {
    pub const fn as_ip(&self) -> Option<IpAddr> {
        match self {
            Self::Ip(ip) => Some(*ip),
            Self::Fqdn(_) => None,
        }
    }
}

impl From<IpAddr> for CandidateAddress {
    fn from(ip: IpAddr) -> Self {
        Self::Ip(ip)
    }
}

impl FromStr for CandidateAddress {
    type Err = SDPError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return Err(SDPError::MissingAttributeValue("candidate.address"));
        }
        if let Ok(ip) = trimmed.parse::<IpAddr>() {
            Ok(Self::Ip(ip))
        } else {
            Ok(Self::Fqdn(trimmed.to_owned()))
        }
    }
}

impl fmt::Display for CandidateAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ip(ip) => ip.fmt(f),
            Self::Fqdn(host) => f.write_str(host),
        }
    }
}

/// RFC 8839 §5.1 ICE Candidate type (`host`, `srflx`, `prflx`, `relay`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, wire_codec::InspectLabel)]
#[inspect(table = "ice.candidate_type", ascii_case_insensitive, spec = media_standards::RFC8839, clause = "5.1")]
pub enum CandidateType {
    /// Local interface address.
    #[inspect(value = "host")]
    Host,
    /// Server-reflexive address learned through a server.
    #[inspect(value = "srflx")]
    Srflx,
    /// Peer-reflexive address learned by a connectivity check.
    #[inspect(value = "prflx")]
    Prflx,
    /// Address provided by a relay.
    #[inspect(value = "relay")]
    Relay,
    #[inspect(none)]
    Unknown(String),
}

impl CandidateType {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Host => "host",
            Self::Srflx => "srflx",
            Self::Prflx => "prflx",
            Self::Relay => "relay",
            Self::Unknown(s) => s.as_str(),
        }
    }
}

impl FromStr for CandidateType {
    type Err = SDPError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return Err(SDPError::MissingAttributeValue("candidate.type"));
        }
        if trimmed.eq_ignore_ascii_case("host") {
            Ok(Self::Host)
        } else if trimmed.eq_ignore_ascii_case("srflx") {
            Ok(Self::Srflx)
        } else if trimmed.eq_ignore_ascii_case("prflx") {
            Ok(Self::Prflx)
        } else if trimmed.eq_ignore_ascii_case("relay") {
            Ok(Self::Relay)
        } else {
            Ok(Self::Unknown(trimmed.to_owned()))
        }
    }
}

impl fmt::Display for CandidateType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// RFC 6544 §4.5 TCP candidate role (`tcptype active | passive | so`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, wire_codec::InspectLabel)]
#[inspect(table = "ice.tcp_type", ascii_case_insensitive, spec = media_standards::RFC6544, clause = "4.5")]
pub enum CandidateTcpType {
    /// Initiates a TCP connection.
    #[inspect(value = "active")]
    Active,
    /// Accepts an incoming TCP connection.
    #[inspect(value = "passive")]
    Passive,
    /// Uses TCP simultaneous open.
    #[inspect(value = "so")]
    So,
}

impl CandidateTcpType {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Passive => "passive",
            Self::So => "so",
        }
    }
}

impl FromStr for CandidateTcpType {
    type Err = SDPError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let trimmed = s.trim();
        if trimmed.eq_ignore_ascii_case("active") {
            Ok(Self::Active)
        } else if trimmed.eq_ignore_ascii_case("passive") {
            Ok(Self::Passive)
        } else if trimmed.eq_ignore_ascii_case("so") {
            Ok(Self::So)
        } else {
            Err(SDPError::InvalidAttributeExtension("candidate.tcptype"))
        }
    }
}

impl fmt::Display for CandidateTcpType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Strongly-typed RFC 8839 §5.1 trailing `ext-att-name SP ext-att-value` candidate extensions.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum CandidateExtension {
    Generation(u32),
    Ufrag(String),
    NetworkId(u16),
    NetworkCost(u16),
    Unknown { key: String, value: String },
}

impl CandidateExtension {
    fn parse_pair(key: &str, value: &str) -> Self {
        if key.eq_ignore_ascii_case("generation")
            && let Ok(g) = value.parse::<u32>()
        {
            Self::Generation(g)
        } else if key.eq_ignore_ascii_case("ufrag") {
            Self::Ufrag(value.to_owned())
        } else if key.eq_ignore_ascii_case("network-id")
            && let Ok(id) = value.parse::<u16>()
        {
            Self::NetworkId(id)
        } else if key.eq_ignore_ascii_case("network-cost")
            && let Ok(cost) = value.parse::<u16>()
        {
            Self::NetworkCost(cost)
        } else {
            Self::Unknown {
                key: key.to_owned(),
                value: value.to_owned(),
            }
        }
    }

    fn write_into(&self, out: &mut String) {
        use fmt::Write;
        match self {
            Self::Generation(g) => {
                let _ = write!(out, " generation {}", g);
            }
            Self::Ufrag(u) => {
                let _ = write!(out, " ufrag {}", u);
            }
            Self::NetworkId(id) => {
                let _ = write!(out, " network-id {}", id);
            }
            Self::NetworkCost(cost) => {
                let _ = write!(out, " network-cost {}", cost);
            }
            Self::Unknown { key, value } => {
                let _ = write!(out, " {} {}", key, value);
            }
        }
    }
}

/// ICE Candidate (`a=candidate:<foundation> <component> <transport> <priority> <addr> <port> typ <type> ...`).
#[derive(Clone, PartialEq, Eq, wire_codec::WireSchema)]
#[wire(name = "sdp_ice_candidate", spec = media_standards::RFC8839, syntax = "5.1")]
pub struct Candidate {
    /// Opaque token grouping candidates that share type, base address, server, and transport for ICE freezing.
    #[wire(domain = Identifier)]
    pub foundation: String,
    /// ICE component number from 1 to 256, conventionally 1 for RTP and 2 for separate RTCP.
    #[wire(values = CandidateComponent)]
    pub component: CandidateComponent,
    /// Transport protocol token used by this candidate (such as udp or tcp).
    #[wire(values = CandidateTransport)]
    pub transport: CandidateTransport,
    /// 32-bit candidate priority combining type preference, local preference and component ID, used to compute pair priority.
    #[wire(domain = Numeric)]
    pub priority: u32,
    /// Candidate IP address or FQDN (including mDNS hostnames) for ICE checks and media transport.
    #[wire(domain = Identifier)]
    pub connection_address: CandidateAddress,
    /// Candidate transport port number (e.g., port 9 for active-only TCP candidates).
    #[wire(domain = Identifier)]
    pub port: u16,
    /// Candidate type token following "typ" (host, srflx, prflx, relay, or an extension type).
    #[wire(values = CandidateType)]
    pub candidate_type: CandidateType,
    /// Optional related address following "raddr", conveying the base or reflexive address for non-host candidates.
    #[wire(domain = Identifier)]
    pub rel_addr: Option<CandidateAddress>,
    /// Optional related transport port following "rport", paired with rel_addr for non-host candidates.
    #[wire(domain = Identifier)]
    pub rel_port: Option<u16>,
    /// Optional TCP role following "tcptype" (active, passive, or simultaneous-open "so") for TCP candidates.
    #[wire(values = CandidateTcpType)]
    pub tcp_type: Option<CandidateTcpType>,
    #[wire(skip)]
    pub extensions: Vec<CandidateExtension>,
}

impl fmt::Debug for Candidate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Candidate")
            .field("component", &self.component)
            .field("priority", &self.priority)
            .field("extension_count", &self.extensions.len())
            .finish_non_exhaustive()
    }
}

impl Candidate {
    /// Construct a UDP host candidate with RFC 8445 §5.1.2.1 unique priority.
    pub fn udp_host_indexed(index: usize, ip: IpAddr, port: u16) -> Self {
        let local_pref = compute_local_preference(ip, index);
        Self {
            foundation: compute_foundation(&CandidateType::Host, ip, &CandidateTransport::Udp),
            component: CandidateComponent::Rtp,
            transport: CandidateTransport::Udp,
            priority: compute_candidate_priority(TYPE_PREF_UDP_HOST, local_pref, 1),
            connection_address: CandidateAddress::Ip(ip),
            port,
            candidate_type: CandidateType::Host,
            rel_addr: None,
            rel_port: None,
            tcp_type: None,
            extensions: Vec::new(),
        }
    }

    /// Construct a UDP host candidate with explicit foundation (backwards-compatible helper).
    pub fn udp_host(foundation: impl Into<String>, ip: IpAddr, port: u16) -> Self {
        let local_pref = compute_local_preference(ip, 0);
        Self {
            foundation: foundation.into(),
            component: CandidateComponent::Rtp,
            transport: CandidateTransport::Udp,
            priority: compute_candidate_priority(TYPE_PREF_UDP_HOST, local_pref, 1),
            connection_address: CandidateAddress::Ip(ip),
            port,
            candidate_type: CandidateType::Host,
            rel_addr: None,
            rel_port: None,
            tcp_type: None,
            extensions: Vec::new(),
        }
    }

    /// Construct an RFC 6544 §4.5 passive TCP host candidate (`tcptype passive`).
    pub fn tcp_passive_host(index: usize, ip: IpAddr, port: u16) -> Self {
        let local_pref = compute_local_preference(ip, index);
        Self {
            foundation: compute_foundation(&CandidateType::Host, ip, &CandidateTransport::Tcp),
            component: CandidateComponent::Rtp,
            transport: CandidateTransport::Tcp,
            priority: compute_candidate_priority(TYPE_PREF_TCP_PASSIVE_HOST, local_pref, 1),
            connection_address: CandidateAddress::Ip(ip),
            port,
            candidate_type: CandidateType::Host,
            rel_addr: None,
            rel_port: None,
            tcp_type: Some(CandidateTcpType::Passive),
            extensions: Vec::new(),
        }
    }

    /// Construct an RFC 6544 §4.5 active TCP host candidate (`tcptype active`, discard port `9` or local port).
    pub fn tcp_active_host(index: usize, ip: IpAddr, port: u16) -> Self {
        let local_pref = compute_local_preference(ip, index);
        Self {
            foundation: compute_foundation(&CandidateType::Host, ip, &CandidateTransport::Tcp),
            component: CandidateComponent::Rtp,
            transport: CandidateTransport::Tcp,
            priority: compute_candidate_priority(TYPE_PREF_TCP_ACTIVE_HOST, local_pref, 1),
            connection_address: CandidateAddress::Ip(ip),
            port,
            candidate_type: CandidateType::Host,
            rel_addr: None,
            rel_port: None,
            tcp_type: Some(CandidateTcpType::Active),
            extensions: Vec::new(),
        }
    }

    /// Construct a UDP server-reflexive (`srflx`) candidate discovered via STUN.
    pub fn udp_srflx(index: usize, mapped: SocketAddr, base: SocketAddr) -> Self {
        let local_pref = compute_local_preference(mapped.ip(), index);
        Self {
            foundation: compute_foundation(
                &CandidateType::Srflx,
                mapped.ip(),
                &CandidateTransport::Udp,
            ),
            component: CandidateComponent::Rtp,
            transport: CandidateTransport::Udp,
            priority: compute_candidate_priority(TYPE_PREF_SRFLX, local_pref, 1),
            connection_address: CandidateAddress::Ip(mapped.ip()),
            port: mapped.port(),
            candidate_type: CandidateType::Srflx,
            rel_addr: Some(CandidateAddress::Ip(base.ip())),
            rel_port: Some(base.port()),
            tcp_type: None,
            extensions: Vec::new(),
        }
    }

    /// Construct a UDP peer-reflexive (`prflx`) candidate learned during connectivity checks.
    pub fn udp_prflx(priority: u32, addr: SocketAddr) -> Self {
        Self {
            foundation: compute_foundation(
                &CandidateType::Prflx,
                addr.ip(),
                &CandidateTransport::Udp,
            ),
            component: CandidateComponent::Rtp,
            transport: CandidateTransport::Udp,
            priority,
            connection_address: CandidateAddress::Ip(addr.ip()),
            port: addr.port(),
            candidate_type: CandidateType::Prflx,
            rel_addr: None,
            rel_port: None,
            tcp_type: None,
            extensions: Vec::new(),
        }
    }

    /// Construct a UDP relayed (`relay`) candidate allocated via TURN.
    pub fn udp_relay(index: usize, relayed: SocketAddr, base: SocketAddr) -> Self {
        let local_pref = compute_local_preference(relayed.ip(), index);
        Self {
            foundation: compute_foundation(
                &CandidateType::Relay,
                relayed.ip(),
                &CandidateTransport::Udp,
            ),
            component: CandidateComponent::Rtp,
            transport: CandidateTransport::Udp,
            priority: compute_candidate_priority(TYPE_PREF_RELAY, local_pref, 1),
            connection_address: CandidateAddress::Ip(relayed.ip()),
            port: relayed.port(),
            candidate_type: CandidateType::Relay,
            rel_addr: Some(CandidateAddress::Ip(base.ip())),
            rel_port: Some(base.port()),
            tcp_type: None,
            extensions: Vec::new(),
        }
    }

    pub const fn socket_addr(&self) -> Option<SocketAddr> {
        match self.connection_address.as_ip() {
            Some(ip) => Some(SocketAddr::new(ip, self.port)),
            None => None,
        }
    }

    pub fn is_udp(&self) -> bool {
        self.transport == CandidateTransport::Udp
    }

    pub fn is_tcp(&self) -> bool {
        self.transport == CandidateTransport::Tcp
    }

    pub const fn tcp_type(&self) -> Option<CandidateTcpType> {
        self.tcp_type
    }
}

impl SdpAttributeExtension for Candidate {
    fn attr_name() -> &'static str {
        "candidate"
    }

    fn value(&self) -> Option<String> {
        use fmt::Write;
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
        if let Some(ref raddr) = self.rel_addr {
            let _ = write!(s, " raddr {}", raddr);
        }
        if let Some(rport) = self.rel_port {
            let _ = write!(s, " rport {}", rport);
        }
        if let Some(tcptype) = self.tcp_type {
            let _ = write!(s, " tcptype {}", tcptype);
        }
        for ext in &self.extensions {
            ext.write_into(&mut s);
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
                let raw = t
                    .value
                    .as_deref()
                    .ok_or(SDPError::MissingAttributeValue(Self::attr_name()))?;
                raw.parse()
            }
            _ => Err(SDPError::UnexpectedAttribute(Self::attr_name())),
        }
    }
}

impl wire_codec::InspectLabel for CandidateAddress {}

impl wire_codec::TextInspect for Candidate {
    type Error = SDPError;
    const SCHEMA: &'static wire_codec::StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: wire_codec::TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let s = cursor.remaining_str();
        let trimmed = s.trim().strip_prefix("candidate:").unwrap_or(s.trim());
        let tokens: Vec<&str> = trimmed.split_whitespace().collect();
        if tokens.len() < 8 || !tokens[6].eq_ignore_ascii_case("typ") {
            return Err(SDPError::InvalidAttributeExtension("candidate"));
        }
        let foundation =
            cursor.try_map_str(f.foundation, tokens[0], |v| Ok::<_, SDPError>(v.to_owned()))?;
        let component = cursor.try_map_checked_uint_str(
            f.component,
            tokens[1],
            CandidateComponent::parse_id,
            CandidateComponent::checked_id,
        )?;
        let transport: CandidateTransport =
            cursor.try_map_str(f.transport, tokens[2], |v| v.parse())?;
        let priority: u32 = parse_uint(cursor, f.priority, tokens[3], "candidate.priority")?;
        let connection_address: CandidateAddress =
            cursor.try_map_str(f.connection_address, tokens[4], |v| v.parse())?;
        let port: u16 = parse_uint(cursor, f.port, tokens[5], "candidate.port")?;
        let candidate_type: CandidateType =
            cursor.try_map_str(f.candidate_type, tokens[7], |v| v.parse())?;

        let mut rel_addr = None;
        let mut rel_port = None;
        let mut tcp_type = None;
        let mut extensions = Vec::new();
        let mut idx = 8;
        while idx + 1 < tokens.len() {
            let key = tokens[idx];
            let val = tokens[idx + 1];
            if key.eq_ignore_ascii_case("raddr") {
                rel_addr = Some(cursor.try_map_str(f.rel_addr, val, |v| v.parse())?);
            } else if key.eq_ignore_ascii_case("rport") {
                rel_port = Some(parse_uint(cursor, f.rel_port, val, "candidate.rport")?);
            } else if key.eq_ignore_ascii_case("tcptype") {
                tcp_type = Some(cursor.try_map_str(f.tcp_type, val, |v| v.parse())?);
            } else {
                extensions.push(CandidateExtension::parse_pair(key, val));
            }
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
            rel_addr,
            rel_port,
            tcp_type,
            extensions,
        })
    }
}

impl FromStr for Candidate {
    type Err = SDPError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        <Self as wire_codec::TextInspect>::parse_text(s)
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
    fn candidate_component_records_only_complete_ids() {
        use wire_codec::{NodeStatus, SyntaxValue, TextInspect};

        for (token, expected) in [
            ("0", SyntaxValue::UInt(0)),
            ("257", SyntaxValue::UInt(257)),
            ("65536", SyntaxValue::Text("65536".into())),
        ] {
            let raw = format!("1 {token} UDP 1 192.0.2.1 5000 typ host");
            let report = Candidate::inspect_text(&raw);
            let error = token.parse::<CandidateComponent>().unwrap_err().to_string();
            assert_eq!(raw.parse::<Candidate>().unwrap_err().to_string(), error);
            assert_eq!(report.parsed.unwrap_err().to_string(), error);
            let node = report.tree.find_by_path("component").unwrap();
            assert_eq!(node.span.byte_range(), 2..2 + token.len());
            assert_eq!(node.status, NodeStatus::Invalid);
            assert_eq!(node.value, expected);
            assert_eq!(report.tree.diagnostics[0].node_id, node.id);
        }
        let report = Candidate::inspect_text("1 256 UDP 1 192.0.2.1 5000 typ host");
        assert_eq!(
            report.parsed.unwrap().component,
            CandidateComponent::Other(256)
        );
        assert_eq!(
            report.tree.find_by_path("component").unwrap().value,
            SyntaxValue::UInt(256)
        );
    }

    #[test]
    fn rejected_candidates_locate_the_field_without_echoing_its_value() {
        use wire_codec::{NodeStatus, TextInspect};

        let prefix = "1 1 UDP 1 192.0.2.1 ";
        let raw = format!("{prefix}PRIVATE_PORT typ host");
        let report = Candidate::inspect_text(&raw);
        for error in [
            raw.parse::<Candidate>().unwrap_err(),
            report.parsed.unwrap_err(),
        ] {
            assert!(matches!(
                error,
                SDPError::InvalidInteger {
                    field: "candidate.port",
                    range: Some(ref range),
                    ref source,
                    ..
                } if *range == (prefix.len()..prefix.len() + "PRIVATE_PORT".len())
                    && *source.kind() == std::num::IntErrorKind::InvalidDigit
            ));
            assert!(!format!("{error:?} {error}").contains("PRIVATE_"));
        }
        let port = report.tree.find_by_path("port").unwrap();
        assert_eq!(port.status, NodeStatus::Invalid);
        assert_eq!(
            port.span.byte_range(),
            prefix.len()..prefix.len() + "PRIVATE_PORT".len()
        );
        assert_eq!(
            report.tree.find_by_path("priority").unwrap().status,
            NodeStatus::Ok
        );

        let valid: Candidate = "1 1 UDP 1 PRIVATE_NAME 9 typ host ufrag PRIVATE_UFRAG"
            .parse()
            .unwrap();
        let pwd = IcePwd("PRIVATE_PASSWORD".into());
        let ufrag = IceUfrag("PRIVATE_USERNAME".into());
        assert!(!format!("{valid:?} {pwd:?} {ufrag:?}").contains("PRIVATE_"));
    }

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
        assert_eq!(c_tcp.tcp_type(), Some(CandidateTcpType::Passive));

        let reparsed: Candidate = c_tcp.value().unwrap().parse().unwrap();
        assert_eq!(reparsed, c_tcp);

        // Browser mDNS candidate + generation/network-id extensions roundtrip
        let mdns: Candidate =
            "candidate:42 1 udp 2122260223 e4b7c123.local 51234 typ host generation 0 network-id 1"
                .parse()
                .unwrap();
        assert_eq!(
            mdns.connection_address,
            CandidateAddress::Fqdn("e4b7c123.local".to_owned())
        );
        assert_eq!(mdns.socket_addr(), None);
        assert_eq!(
            mdns.extensions,
            vec![
                CandidateExtension::Generation(0),
                CandidateExtension::NetworkId(1),
            ]
        );
    }

    #[test]
    fn ice_pacing_covers_the_entire_decimal_domain() {
        for millis in [0, 50, u64::from(u32::MAX) + 1, 9_999_999_999] {
            let pacing = IcePacing::try_from(millis).unwrap();
            let encoded = pacing.value().unwrap();
            assert_eq!(encoded.parse::<IcePacing>().unwrap(), pacing);
            assert_eq!(IcePacing::inspect_text(&encoded).parsed.unwrap(), pacing);
            assert_eq!(
                IcePacing::try_from_attr(&pacing.into_attr()).unwrap(),
                pacing
            );
        }
        assert!(IcePacing::try_from(10_000_000_000).is_err());
        assert!(IcePacing::try_from(u64::MAX).is_err());
        for raw in ["00000000000", "10000000000", "-1", "+1", "5.0", ""] {
            assert!(raw.parse::<IcePacing>().is_err());
            assert!(IcePacing::inspect_text(raw).parsed.is_err());
        }
    }

    #[test]
    fn ice_option_tags_keep_unregistered_extensions_and_reject_invalid_octets() {
        // RFC 8839 §10.2 recommends twenty characters but imposes no maximum.
        let extension = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let raw = format!("ice2 rtp+ecn {extension}");
        let options = IceOptions::parse_text(&raw).unwrap();
        assert_eq!(IceOptions::inspect_text(&raw).parsed.unwrap(), options);
        assert_eq!(options.value().unwrap(), raw);
        assert_eq!(
            options.0,
            [
                IceOption::Ice2,
                IceOption::RtpEcn,
                IceOption::Unknown(extension.to_owned()),
            ]
        );
        for token in ["ice=2", "ice,2", "ice:2", "ice\t2", "é"] {
            let input = format!("trickle {token}");
            let ordinary = IceOptions::parse_text(&input).unwrap_err();
            let report = IceOptions::inspect_text(&input);
            assert_eq!(ordinary.to_string(), report.parsed.unwrap_err().to_string());
            let field = report.tree.find_by_path("option[1]").unwrap();
            assert_eq!(field.status, wire_codec::NodeStatus::Invalid);
            assert_eq!(field.span.byte_range(), "trickle ".len()..input.len());
        }
    }

    #[test]
    fn test_ice_options_strong_typed_and_forward_compatible() {
        let attr = SDPAttribute::Trivial(SDPTrivialAttribute {
            name: "ice-options".to_owned(),
            value: Some("trickle renomination custom-ext".to_owned()),
        });
        let opts = IceOptions::try_from_attr(&attr).unwrap();
        assert!(opts.has_trickle());
        assert_eq!(
            opts.0,
            vec![
                IceOption::Trickle,
                IceOption::Renomination,
                IceOption::Unknown("custom-ext".to_owned()),
            ]
        );
        assert_eq!(
            opts.value().as_deref(),
            Some("trickle renomination custom-ext")
        );
    }
}
