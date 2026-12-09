//! RFC 8122 (`a=fingerprint`) and RFC 4145 / RFC 5763 (`a=setup`).

use std::{fmt, str::FromStr};

use sdp_formats::{
    attributes::{SDPAttribute, SDPTrivialAttribute, extension::SdpAttributeExtension},
    errors::SDPError,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fingerprint {
    pub hash_func: String,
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
        match attr {
            SDPAttribute::Trivial(t) if t.name == Self::attr_name() => {
                let raw = t.value.as_deref().ok_or_else(|| {
                    SDPError::InvalidAttributeExtension("missing value for fingerprint".to_owned())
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

#[derive(wire_codec::WireSchema)]
#[wire(name = "sdp_fingerprint")]
#[wire_transient(hash_func)]
#[wire_transient(value)]
struct FingerprintSchema;

impl wire_codec::TextInspect for Fingerprint {
    type Error = String;
    const SCHEMA: &'static wire_codec::StructSchema = &FingerprintSchema::SCHEMA;

    fn decode_text<'a, C: wire_codec::TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &FingerprintSchema::F;
        let s = cursor.remaining_str();
        let (hash_func, value) = s
            .trim()
            .split_once(' ')
            .ok_or_else(|| format!("invalid fingerprint attribute: {}", s))?;
        let hash_func = cursor.try_map_str(f.hash_func, hash_func, |h| {
            Ok::<_, String>(h.to_lowercase())
        })?;
        let value =
            cursor.try_map_str(f.value, value.trim(), |v| Ok::<_, String>(v.to_uppercase()))?;
        Ok(Self { hash_func, value })
    }
}

impl FromStr for Fingerprint {
    type Err = String;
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
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_lowercase().as_str() {
            "active" => Ok(Self::Active),
            "passive" => Ok(Self::Passive),
            "actpass" => Ok(Self::Actpass),
            "holdconn" => Ok(Self::Holdconn),
            other => Err(format!("unknown dtls setup role: {}", other)),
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
        match attr {
            SDPAttribute::Trivial(t) if t.name == Self::attr_name() => {
                let raw = t.value.as_deref().ok_or_else(|| {
                    SDPError::InvalidAttributeExtension("missing value for setup".to_owned())
                })?;
                raw.parse::<SetupRole>()
                    .map(Self)
                    .map_err(SDPError::InvalidAttributeExtension)
            }
            _ => Err(SDPError::InvalidAttributeExtension(format!(
                "{} not match {} extension",
                attr,
                Self::attr_name()
            ))),
        }
    }
}

impl fmt::Display for Setup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.into_attr().fmt(f)
    }
}
