//! RFC 5576: Source-Specific Media Attributes (`a=ssrc` and `a=ssrc-group`).

use std::{fmt, str::FromStr};

use sdp_formats::{
    attributes::{SDPAttribute, SDPTrivialAttribute, extension::SdpAttributeExtension, parse_uint},
    errors::SDPError,
};

use super::rfc8830::Msid;

#[derive(Debug, Clone, PartialEq, Eq, wire_codec::WireSchema)]
#[wire(name = "sdp_ssrc", spec = media_standards::RFC5576, syntax = "4.1")]
pub struct Ssrc {
    /// 32-bit unsigned RTP SSRC identifier within the media section to which this source attribute binds.
    pub id: u32,
    /// Source-level attribute name before any colon (such as cname or msid).
    pub attribute: String,
    /// Optional source-level attribute value following the colon, absent for property-only source attributes.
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
        super::attribute_value(attr, Self::attr_name())?.parse()
    }
}

impl wire_codec::TextInspect for Ssrc {
    type Error = SDPError;
    const SCHEMA: &'static wire_codec::StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: wire_codec::TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let mut parts = cursor.remaining_str().trim().splitn(2, ' ');
        let id_str = super::required_token(cursor, f.id, parts.next(), "ssrc.id")?;
        let rest = super::required_token(cursor, f.attribute, parts.next(), "ssrc.attribute")?;
        let id = parse_uint(cursor, f.id, id_str, "ssrc.id")?;
        let (attribute, value) = match rest.split_once(':') {
            Some((a, v)) => (
                cursor.record_str(f.attribute, a).to_owned(),
                Some(cursor.record_str(f.value, v).to_owned()),
            ),
            None => (cursor.record_str(f.attribute, rest).to_owned(), None),
        };
        Ok(Self {
            id,
            attribute,
            value,
        })
    }
}

impl FromStr for Ssrc {
    type Err = SDPError;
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

/// `a=ssrc-group:<semantics> <ssrc-id> ...` attribute.
#[derive(Debug, Clone, PartialEq, Eq, wire_codec::WireSchema)]
#[wire(name = "sdp_ssrc_group", spec = media_standards::RFC5576, syntax = "4.2")]
pub struct SsrcGroup {
    /// Grouping semantics token defining the relationship among the listed SSRCs (such as FID, FEC, FEC-FR, or SIM).
    pub semantics: SsrcGroupSemantics,
    /// One or more RTP source identifiers in the order specified by the group's semantics.
    #[wire(rename = "ssrc")]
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
        super::attribute_value(attr, Self::attr_name())?.parse()
    }
}

impl wire_codec::InspectLabel for SsrcGroupSemantics {}

impl wire_codec::TextInspect for SsrcGroup {
    type Error = SDPError;
    const SCHEMA: &'static wire_codec::StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: wire_codec::TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let s = cursor.remaining_str();
        let mut parts = s.split_whitespace();
        let sem_raw =
            super::required_token(cursor, f.semantics, parts.next(), "ssrc-group.semantics")?;
        let semantics = cursor
            .record_str(f.semantics, sem_raw)
            .parse()
            .expect("infallible");
        let first = super::required_token(cursor, f.ssrcs, parts.next(), "ssrc-group.ssrc")?;
        let ssrcs = std::iter::once(first)
            .chain(parts)
            .map(|tok| parse_uint(cursor, f.ssrcs, tok, "ssrc-group.ssrc"))
            .collect::<Result<_, _>>()?;
        Ok(Self { semantics, ssrcs })
    }
}

impl FromStr for SsrcGroup {
    type Err = SDPError;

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
