//! RFC 8843 / RFC 5888: SDP Grouping Framework (`a=group:BUNDLE ...`) and Media Identification (`a=mid:<id>`).

use std::{fmt, str::FromStr};

use sdp_formats::{
    attributes::{SDPAttribute, SDPTrivialAttribute, extension::SdpAttributeExtension},
    errors::SDPError,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Group {
    pub semantics: String,
    pub mids: Vec<String>,
}

impl Group {
    pub fn bundle(mids: Vec<String>) -> Self {
        Self {
            semantics: "BUNDLE".to_owned(),
            mids,
        }
    }

    pub fn is_bundle(&self) -> bool {
        self.semantics.eq_ignore_ascii_case("BUNDLE")
    }
}

impl SdpAttributeExtension for Group {
    fn attr_name() -> &'static str {
        "group"
    }

    fn value(&self) -> Option<String> {
        if self.mids.is_empty() {
            Some(self.semantics.clone())
        } else {
            Some(format!("{} {}", self.semantics, self.mids.join(" ")))
        }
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
                    SDPError::InvalidAttributeExtension("missing value for group".to_owned())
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
#[wire(name = "sdp_group")]
#[wire_transient(semantics)]
#[wire_transient(mid)]
struct GroupSchema;

impl wire_codec::TextInspect for Group {
    type Error = String;
    const SCHEMA: &'static wire_codec::StructSchema = &GroupSchema::SCHEMA;

    fn decode_text<'a, C: wire_codec::TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &GroupSchema::F;
        let mut parts = cursor.remaining_str().split_whitespace();
        let semantics_tok = parts
            .next()
            .ok_or_else(|| "empty group attribute".to_owned())?;
        let semantics = cursor.try_map_str(f.semantics, semantics_tok, |p| {
            Ok::<_, String>(p.to_owned())
        })?;
        let mut mids = Vec::new();
        for p in parts {
            mids.push(cursor.try_map_str(f.mid, p, |m| Ok::<_, String>(m.to_owned()))?);
        }
        Ok(Self { semantics, mids })
    }
}

impl FromStr for Group {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        <Self as wire_codec::TextInspect>::parse_text(s)
    }
}

impl fmt::Display for Group {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.clone().into_attr().fmt(f)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mid(pub String);

impl SdpAttributeExtension for Mid {
    fn attr_name() -> &'static str {
        "mid"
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
                    SDPError::InvalidAttributeExtension("missing value for mid".to_owned())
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

impl fmt::Display for Mid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.clone().into_attr().fmt(f)
    }
}
