//! RFC 5576: Source-Specific Media Attributes (`a=ssrc:<ssrc-id> <attribute>[:<value>]`).

use std::{fmt, str::FromStr};

use sdp_formats::{
    attributes::{SDPAttribute, SDPTrivialAttribute, extension::SdpAttributeExtension},
    errors::SDPError,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ssrc {
    pub id: u32,
    pub attribute: String,
    pub value: Option<String>,
}

impl Ssrc {
    pub fn cname(id: u32, cname: impl Into<String>) -> Self {
        Self {
            id,
            attribute: "cname".to_owned(),
            value: Some(cname.into()),
        }
    }

    pub fn msid(id: u32, stream_id: &str, track_id: &str) -> Self {
        Self {
            id,
            attribute: "msid".to_owned(),
            value: Some(format!("{} {}", stream_id, track_id)),
        }
    }
}

impl SdpAttributeExtension for Ssrc {
    fn attr_name() -> &'static str {
        "ssrc"
    }

    fn value(&self) -> Option<String> {
        match &self.value {
            Some(v) => Some(format!("{} {}:{}", self.id, self.attribute, v)),
            None => Some(format!("{} {}", self.id, self.attribute)),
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
                    SDPError::InvalidAttributeExtension("missing value for ssrc".to_owned())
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

impl FromStr for Ssrc {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (id_str, rest) = s
            .trim()
            .split_once(' ')
            .ok_or_else(|| format!("invalid ssrc attribute: {}", s))?;
        let id: u32 = id_str
            .parse()
            .map_err(|e| format!("invalid ssrc id: {}", e))?;
        let (attribute, value) = match rest.split_once(':') {
            Some((a, v)) => (a.to_owned(), Some(v.to_owned())),
            None => (rest.to_owned(), None),
        };
        Ok(Self {
            id,
            attribute,
            value,
        })
    }
}

impl fmt::Display for Ssrc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.clone().into_attr().fmt(f)
    }
}
