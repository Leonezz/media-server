//! RFC 5576: Source-Specific Media Attributes (`a=ssrc` and `a=ssrc-group`).

use std::{fmt, str::FromStr};

use sdp_formats::{
    attributes::{SDPAttribute, SDPTrivialAttribute, extension::SdpAttributeExtension},
    errors::SDPError,
};

use super::rfc8830::Msid;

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

    pub fn msid_id_only(id: u32, stream_id: &str) -> Self {
        Self {
            id,
            attribute: "msid".to_owned(),
            value: Some(stream_id.to_owned()),
        }
    }

    /// Parse `a=ssrc:<id> msid:<stream_id>[ <track_id>]` into an RFC 8830 [`Msid`].
    pub fn parse_msid(&self) -> Option<Msid> {
        if !self.attribute.eq_ignore_ascii_case("msid") {
            return None;
        }
        self.value.as_deref()?.parse().ok()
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

#[derive(wire_codec::WireSchema)]
#[wire(name = "sdp_ssrc")]
#[wire_transient(id)]
#[wire_transient(attribute)]
#[wire_transient(value)]
struct SsrcSchema;

impl wire_codec::TextInspect for Ssrc {
    type Error = String;
    const SCHEMA: &'static wire_codec::StructSchema = &SsrcSchema::SCHEMA;

    fn decode_text<'a, C: wire_codec::TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &SsrcSchema::F;
        let s = cursor.remaining_str();
        let (id_str, rest) = s
            .trim()
            .split_once(' ')
            .ok_or_else(|| format!("invalid ssrc attribute: {}", s))?;
        let id: u32 = cursor.parse_uint_str(f.id, id_str, |e| format!("invalid ssrc id: {}", e))?;
        let (attribute, value) = match rest.split_once(':') {
            Some((a, v)) => (
                cursor.try_map_str(f.attribute, a, |x| Ok::<_, String>(x.to_owned()))?,
                Some(cursor.try_map_str(f.value, v, |x| Ok::<_, String>(x.to_owned()))?),
            ),
            None => (
                cursor.try_map_str(f.attribute, rest, |x| Ok::<_, String>(x.to_owned()))?,
                None,
            ),
        };
        Ok(Self {
            id,
            attribute,
            value,
        })
    }
}

impl FromStr for Ssrc {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        <Self as wire_codec::TextInspect>::parse_text(s)
    }
}

impl fmt::Display for Ssrc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.clone().into_attr().fmt(f)
    }
}

/// Strongly-typed RFC 5576 §4.2 `a=ssrc-group:<semantics>` token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SsrcGroupSemantics {
    /// RFC 5576 / RFC 4588 §8.6 Flow Identification (`FID`, primary + RTX SSRC pair).
    Fid,
    /// RFC 5956 Forward Error Correction (`FEC` / `FEC-FR`).
    Fec,
    FecFr,
    /// Simulcast SSRC grouping (`SIM`).
    Sim,
    Other(String),
}

impl SsrcGroupSemantics {
    pub fn as_str(&self) -> &str {
        match self {
            Self::Fid => "FID",
            Self::Fec => "FEC",
            Self::FecFr => "FEC-FR",
            Self::Sim => "SIM",
            Self::Other(s) => s.as_str(),
        }
    }
}

impl FromStr for SsrcGroupSemantics {
    type Err = std::convert::Infallible;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let trimmed = s.trim();
        let sem = if trimmed.eq_ignore_ascii_case("FID") {
            Self::Fid
        } else if trimmed.eq_ignore_ascii_case("FEC") {
            Self::Fec
        } else if trimmed.eq_ignore_ascii_case("FEC-FR") {
            Self::FecFr
        } else if trimmed.eq_ignore_ascii_case("SIM") {
            Self::Sim
        } else {
            Self::Other(trimmed.to_owned())
        };
        Ok(sem)
    }
}

impl fmt::Display for SsrcGroupSemantics {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// RFC 5576 §4.2 `a=ssrc-group:<semantics> <ssrc-id> ...` attribute.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SsrcGroup {
    pub semantics: SsrcGroupSemantics,
    pub ssrcs: Vec<u32>,
}

impl SsrcGroup {
    pub fn fid(primary_ssrc: u32, rtx_ssrc: u32) -> Self {
        Self {
            semantics: SsrcGroupSemantics::Fid,
            ssrcs: vec![primary_ssrc, rtx_ssrc],
        }
    }

    pub fn is_fid(&self) -> bool {
        self.semantics == SsrcGroupSemantics::Fid
    }

    /// Return `(primary_ssrc, rtx_ssrc)` if this is a 2-element `FID` group.
    pub fn fid_pair(&self) -> Option<(u32, u32)> {
        if self.is_fid() && self.ssrcs.len() >= 2 {
            Some((self.ssrcs[0], self.ssrcs[1]))
        } else {
            None
        }
    }
}

impl SdpAttributeExtension for SsrcGroup {
    fn attr_name() -> &'static str {
        "ssrc-group"
    }

    fn value(&self) -> Option<String> {
        let ids: Vec<String> = self.ssrcs.iter().map(u32::to_string).collect();
        Some(format!("{} {}", self.semantics, ids.join(" ")))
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
                    SDPError::InvalidAttributeExtension("missing value for ssrc-group".to_owned())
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

impl wire_codec::InspectLabel for SsrcGroupSemantics {}

#[derive(wire_codec::WireSchema)]
#[wire(name = "sdp_ssrc_group")]
#[wire_transient(semantics)]
#[wire_transient(ssrc)]
struct SsrcGroupSchema;

impl wire_codec::TextInspect for SsrcGroup {
    type Error = String;
    const SCHEMA: &'static wire_codec::StructSchema = &SsrcGroupSchema::SCHEMA;

    fn decode_text<'a, C: wire_codec::TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &SsrcGroupSchema::F;
        let s = cursor.remaining_str();
        let mut parts = s.split_whitespace();
        let sem_raw = parts
            .next()
            .ok_or_else(|| format!("missing semantics in ssrc-group: {}", s))?;
        let semantics: SsrcGroupSemantics = cursor.try_map_str(f.semantics, sem_raw, |x| {
            Ok::<_, String>(x.parse().expect("infallible"))
        })?;
        let mut ssrcs = Vec::new();
        for tok in parts {
            let id: u32 = cursor.parse_uint_str(f.ssrc, tok, |e| {
                format!("invalid ssrc '{}' in ssrc-group: {}", tok, e)
            })?;
            ssrcs.push(id);
        }
        if ssrcs.is_empty() {
            return Err(format!("ssrc-group missing ssrc ids: {}", s));
        }
        Ok(Self { semantics, ssrcs })
    }
}

impl FromStr for SsrcGroup {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        <Self as wire_codec::TextInspect>::parse_text(s)
    }
}

impl fmt::Display for SsrcGroup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.clone().into_attr().fmt(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_ssrc_group_fid_and_sim_roundtrip() {
        let fid = SsrcGroup::fid(111_222, 333_444);
        assert!(fid.is_fid());
        assert_eq!(fid.fid_pair(), Some((111_222, 333_444)));

        let attr = fid.clone().into_attr();
        let parsed = SsrcGroup::try_from_attr(&attr).unwrap();
        assert_eq!(parsed, fid);

        let sim: SsrcGroup = "SIM 1001 1002 1003".parse().unwrap();
        assert_eq!(sim.semantics, SsrcGroupSemantics::Sim);
        assert_eq!(sim.ssrcs, vec![1001, 1002, 1003]);
    }
}
