//! RFC 5576: Source-Specific Media Attributes (`a=ssrc` and `a=ssrc-group`).

use std::{fmt, str::FromStr};

use super::{
    SDPAttribute, SDPTrivialAttribute,
    extension::{SdpAttributeExtension, attribute_value, required_token},
    fmtp::FormatParameters,
    parse_uint,
};
use crate::errors::SDPError;
use wire_codec::{PlainTextReader, TextCursor};

wire_codec::value_table! {
    SourceAttribute, "sdp.source_attribute", media_standards::RFC5576, "6",
    [
        (Text("cname"), Assigned, "CNAME", "Canonical name of the source in RTCP SDES."),
        (Text("fmtp"), Assigned, "Format parameters", "Source-specific parameters for a media format."),
        (Text("previous-ssrc"), Assigned, "Previous SSRC", "Earlier identifiers for this source."),
    ]
}

#[derive(Clone, PartialEq, Eq, wire_codec::WireSchema)]
#[wire(name = "sdp_ssrc", spec = media_standards::RFC5576, syntax = "4.1")]
#[wire_transient(padding, domain = Reserved, doc = "Surrounding whitespace in the attribute value.")]
#[wire_transient(space, domain = Fixed, doc = "Separator between the source ID and the attribute.")]
#[wire_transient(colon, domain = Fixed, doc = "Separator preceding a source attribute value.")]
pub struct Ssrc {
    /// 32-bit unsigned RTP SSRC identifier within the media section to which this source attribute binds.
    #[wire(domain = Identifier)]
    pub id: u32,
    /// Source-level attribute name before any colon (such as cname or msid).
    #[wire(values = SourceAttribute)]
    pub attribute: String,
    /// Source-level value interpreted according to the preceding attribute name.
    #[wire(domain = Contextual)]
    pub value: Option<String>,
}

impl fmt::Debug for Ssrc {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Ssrc")
            .field("id", &self.id)
            .field("attribute_bytes", &self.attribute.len())
            .field("value_bytes", &self.value.as_ref().map(String::len))
            .finish()
    }
}

impl Ssrc {
    pub fn cname(id: u32, cname: impl Into<String>) -> Self {
        Self {
            id,
            attribute: "cname".to_owned(),
            value: Some(cname.into()),
        }
    }

    /// Read just the source identifier for collision avoidance. Some RTSP
    /// peers advertise a bare ID, without an RFC 5576 source attribute.
    pub fn source_id(value: &str) -> Result<u32, SDPError> {
        Self::id_and_rest(&mut PlainTextReader::new(value), value.trim()).map(|(id, _)| id)
    }

    fn id_and_rest<'a>(
        cursor: &mut impl TextCursor<'a>,
        input: &'a str,
    ) -> Result<(u32, &'a str), SDPError> {
        let f = &Self::F;
        let end = input.find(char::is_whitespace).unwrap_or(input.len());
        let (token, rest) = input.split_at(end);
        let token = required_token(cursor, f.id, Some(token), "ssrc.id")?;
        let id = parse_uint(cursor, f.id, token, "ssrc.id")?;
        let attribute = rest.trim_start();
        if !rest.is_empty() {
            cursor.record_str(f.space, &rest[..rest.len() - attribute.len()]);
        }
        Ok((id, attribute))
    }

    fn attribute_parts<'a>(
        cursor: &mut impl TextCursor<'a>,
        rest: &'a str,
    ) -> Result<(&'a str, Option<&'a str>), SDPError> {
        let f = &Self::F;
        let (name, value) = match rest.split_once(':') {
            Some((name, value)) => (name, Some(value)),
            None => (rest, None),
        };
        let name = cursor.try_map_str(f.attribute, name, |token| {
            if token.is_empty() || token.contains(char::is_whitespace) {
                Err(SDPError::InvalidAttributeExtension("ssrc.attribute"))
            } else {
                Ok(token)
            }
        })?;
        let value = value.map(|value| {
            cursor.record_str(f.colon, &rest[name.len()..name.len() + 1]);
            cursor.record_str(f.value, value)
        });
        Ok((name, value))
    }

    /// Source-level fmtp uses the media-level grammar. A bare source ID
    /// carries no fmtp. Skip unrelated attributes without cloning their values.
    pub fn format_parameters(attr: &SDPAttribute) -> Result<Option<FormatParameters>, SDPError> {
        let raw = attribute_value(attr, Self::attr_name())?;
        let mut cursor = PlainTextReader::new(raw);
        let (_, rest) = Self::id_and_rest(&mut cursor, raw.trim())?;
        if rest.is_empty() {
            return Ok(None);
        }
        let (name, value) = Self::attribute_parts(&mut cursor, rest)?;
        if !name.eq_ignore_ascii_case("fmtp") {
            return Ok(None);
        }
        value
            .ok_or(SDPError::MissingAttributeValue("ssrc.fmtp"))?
            .trim_start()
            .parse()
            .map(Some)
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
        attribute_value(attr, Self::attr_name())?.parse()
    }
}

impl wire_codec::TextInspect for Ssrc {
    type Error = SDPError;
    const SCHEMA: &'static wire_codec::StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: wire_codec::TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        cursor.with_trimmed_str(f.padding, |cursor, input| {
            let (id, rest) = Self::id_and_rest(cursor, input)?;
            let rest = required_token(cursor, f.attribute, Some(rest), "ssrc.attribute")?;
            let (attribute, value) = Self::attribute_parts(cursor, rest)?;
            Ok(Self {
                id,
                attribute: attribute.to_owned(),
                value: value.map(str::to_owned),
            })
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
#[derive(Debug, Clone, PartialEq, Eq, wire_codec::InspectLabel)]
#[inspect(table = "sdp.ssrc_group", ascii_case_insensitive, spec = media_standards::RFC5576, clause = "4.2")]
pub enum SsrcGroupSemantics {
    /// RFC 5576 / RFC 4588 §8.6 Flow Identification (`FID`, primary + RTX SSRC pair).
    #[inspect(value = "FID", label = "FID")]
    Fid,
    /// Forward error correction grouping.
    #[inspect(value = "FEC", label = "FEC")]
    Fec,
    /// Source and repair flows in one RTP session.
    #[inspect(value = "FEC-FR", label = "FEC-FR", spec = media_standards::RFC5956, clause = "4.3")]
    FecFr,
    /// Simulcast compatibility token without an RFC 5576 assignment.
    #[inspect(none)]
    Sim,
    #[inspect(none)]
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
    #[wire(values = SsrcGroupSemantics)]
    pub semantics: SsrcGroupSemantics,
    /// One or more RTP source identifiers in the order specified by the group's semantics.
    #[wire(domain = Identifier, rename = "ssrc")]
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
        attribute_value(attr, Self::attr_name())?.parse()
    }
}

impl wire_codec::TextInspect for SsrcGroup {
    type Error = SDPError;
    const SCHEMA: &'static wire_codec::StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: wire_codec::TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let s = cursor.remaining_str();
        let mut parts = s.split_whitespace();
        let sem_raw = required_token(cursor, f.semantics, parts.next(), "ssrc-group.semantics")?;
        let semantics = cursor
            .record_str(f.semantics, sem_raw)
            .parse()
            .expect("infallible");
        let first = required_token(cursor, f.ssrcs, parts.next(), "ssrc-group.ssrc")?;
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
    use wire_codec::{BitHit, TextInspect};

    #[test]
    fn source_attributes_keep_the_exact_source_and_fmtp_ranges() {
        let input = "7 fmtp:117 sprop-sps=PRIVATE_SET;sprop-pps=OTHER";
        let inspected = Ssrc::inspect_text(input);
        let source = inspected.parsed.unwrap();
        assert_eq!(source, input.parse().unwrap());
        assert_eq!(source.id, 7);
        assert_eq!(source.value().as_deref(), Some(input));
        assert_eq!(source.to_string(), format!("ssrc:{input}"));
        assert!(!format!("{source:?}").contains("PRIVATE"));
        let mut end = 0;
        for (path, expected) in [
            ("id", "7"),
            ("space", " "),
            ("attribute", "fmtp"),
            ("colon", ":"),
            ("value", "117 sprop-sps=PRIVATE_SET;sprop-pps=OTHER"),
        ] {
            let node = inspected.tree.find_by_path(path).unwrap();
            let range = node.span.byte_range();
            assert_eq!(range.start, end);
            assert_eq!(&input[range.clone()], expected);
            assert_eq!(
                inspected.tree.node_at_bit(node.span.start),
                BitHit::Node(node.id)
            );
            end = range.end;
        }
        assert_eq!(end, input.len());
        let params = Ssrc::format_parameters(&source.into_attr())
            .unwrap()
            .unwrap();
        assert_eq!(params.fmt, 117);
        assert_eq!(params.params, "sprop-sps=PRIVATE_SET;sprop-pps=OTHER");
        assert!(
            Ssrc::format_parameters(&Ssrc::cname(7, "fmtp:117 x").into_attr())
                .unwrap()
                .is_none()
        );
        assert!(Ssrc::format_parameters(&"ssrc:7 fmtp:bad PRIVATE".parse().unwrap()).is_err());
        assert!(
            Ssrc::format_parameters(&"ssrc:7".parse().unwrap())
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn bare_ssrc_is_an_id_hint_only_and_invalid_ids_have_matching_diagnostics() {
        assert_eq!(Ssrc::source_id("7").unwrap(), 7);
        assert_eq!(Ssrc::source_id(" 7 cname:camera").unwrap(), 7);
        for input in [
            "7",
            "7 :value",
            "7 fmtp :117 value",
            "4294967296 cname:camera",
            "PRIVATE_ID cname:camera",
        ] {
            let report = Ssrc::inspect_text(input);
            let err = report.parsed.unwrap_err();
            assert_eq!(
                err.to_string(),
                input.parse::<Ssrc>().unwrap_err().to_string()
            );
            assert!(!report.tree.diagnostics.is_empty());
            assert!(!format!("{err:?}").contains("PRIVATE"));
        }
    }

    #[test]
    fn group_semantics_resolve_assigned_tokens_and_keep_extensions_unassigned() {
        use wire_codec::{SyntaxValue, ValueKey};

        for (raw, key) in [
            ("fId", Some("FID")),
            ("FeC", Some("FEC")),
            ("Sim", None),
            ("foo", None),
        ] {
            let input = format!("{raw} 7 8");
            let report = SsrcGroup::inspect_text(&input);
            assert_eq!(report.parsed.unwrap(), input.parse().unwrap());
            let field = report.tree.find_by_path("semantics").unwrap();
            assert_eq!(&input[field.span.byte_range()], raw);
            assert!(matches!(&field.value, SyntaxValue::Text(value) if value == raw));
            assert_eq!(
                field.value_info().map(|row| row.key),
                key.map(ValueKey::Text)
            );
        }
    }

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
