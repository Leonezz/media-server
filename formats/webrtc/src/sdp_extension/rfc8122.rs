//! RFC 8122 (`a=fingerprint`) and RFC 4145 / RFC 5763 (`a=setup`).

use std::{fmt, str::FromStr};

use sdp_formats::{
    attributes::{SDPAttribute, SDPTrivialAttribute, extension::SdpAttributeExtension},
    errors::SDPError,
};

#[derive(Debug, Clone, PartialEq, Eq, wire_codec::WireSchema)]
#[wire(name = "sdp_fingerprint", spec = media_standards::RFC8122, syntax = "5")]
pub struct Fingerprint {
    /// Hash algorithm token identifying the digest function used over the certificate (normalized to lowercase, e.g., sha-256).
    pub hash_func: String,
    /// Colon-separated hexadecimal certificate digest for comparison with the peer certificate, normalized to uppercase.
    pub value: String,
}

impl Fingerprint {
    pub fn sha256(colon_hex: impl Into<String>) -> Self {
        Self {
            hash_func: "sha-256".to_owned(),
            value: colon_hex.into(),
        }
    }
}

impl SdpAttributeExtension for Fingerprint {
    fn attr_name() -> &'static str {
        "fingerprint"
    }

    fn value(&self) -> Option<String> {
        Some(format!("{} {}", self.hash_func, self.value))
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

impl wire_codec::TextInspect for Fingerprint {
    type Error = SDPError;
    const SCHEMA: &'static wire_codec::StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: wire_codec::TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let mut parts = cursor.remaining_str().trim().splitn(2, ' ');
        let hash =
            super::required_token(cursor, f.hash_func, parts.next(), "fingerprint.hash_func")?;
        let value = super::required_token(cursor, f.value, parts.next(), "fingerprint.value")?;
        let hash_func = cursor.record_str(f.hash_func, hash).to_lowercase();
        let value = cursor.record_str(f.value, value.trim()).to_uppercase();
        Ok(Self { hash_func, value })
    }
}

impl FromStr for Fingerprint {
    type Err = SDPError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        <Self as wire_codec::TextInspect>::parse_text(s)
    }
}

impl fmt::Display for Fingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.clone().into_attr().fmt(f)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetupRole {
    Active,
    Passive,
    Actpass,
    Holdconn,
}

impl SetupRole {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Passive => "passive",
            Self::Actpass => "actpass",
            Self::Holdconn => "holdconn",
        }
    }
}

impl FromStr for SetupRole {
    type Err = SDPError;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_lowercase().as_str() {
            "active" => Ok(Self::Active),
            "passive" => Ok(Self::Passive),
            "actpass" => Ok(Self::Actpass),
            "holdconn" => Ok(Self::Holdconn),
            _ => Err(SDPError::InvalidAttributeExtension("setup.role")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Setup(pub SetupRole);

impl SdpAttributeExtension for Setup {
    fn attr_name() -> &'static str {
        "setup"
    }

    fn value(&self) -> Option<String> {
        Some(self.0.as_str().to_owned())
    }

    fn into_attr(self) -> SDPAttribute {
        SDPAttribute::Trivial(SDPTrivialAttribute {
            name: Self::attr_name().to_owned(),
            value: self.into_value(),
        })
    }

    fn try_from_attr(attr: &SDPAttribute) -> Result<Self, SDPError> {
        super::attribute_value(attr, Self::attr_name())?
            .parse()
            .map(Self)
    }
}

impl fmt::Display for Setup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.into_attr().fmt(f)
    }
}
