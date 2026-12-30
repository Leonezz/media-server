//! SDP grouping and media identification (RFC 5888) and BUNDLE (RFC 9143, obsoleting RFC 8843).

use std::{fmt, str::FromStr};

use sdp_formats::{
    attributes::{SDPAttribute, SDPTrivialAttribute, extension::SdpAttributeExtension},
    errors::SDPError,
};

/// RFC 9143 §6 media-level property indicating that the section can only
/// be used within a BUNDLE group.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BundleOnly;

impl SdpAttributeExtension for BundleOnly {
    fn attr_name() -> &'static str {
        "bundle-only"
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
            SDPAttribute::Trivial(t) if t.name == Self::attr_name() => match t.value {
                None => Ok(Self),
                Some(_) => Err(SDPError::InvalidAttributeExtension(Self::attr_name())),
            },
            _ => Err(SDPError::UnexpectedAttribute(Self::attr_name())),
        }
    }
}

impl fmt::Display for BundleOnly {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.into_attr().fmt(f)
    }
}

wire_codec::value_table! {
    GroupSemantics, "sdp.group.semantics", media_standards::IANA_SDP_PARAMETERS, None, ascii_case_insensitive,
    [
        (Text("ANAT"), Assigned, "ANAT", "Alternative network address types."),
        (Text("BUNDLE"), Assigned, "BUNDLE", "Multiple media descriptions share transport."),
        (Text("CLUE"), Assigned, "CLUE", "Media descriptions under CLUE control."),
        (Text("CS"), Assigned, "CS", "Components of a composite session."),
        (Text("DDP"), Assigned, "DDP", "Dependency between encoded media streams."),
        (Text("DUP"), Assigned, "DUP", "Duplicate streams."),
        (Text("FEC"), Deprecated, "FEC", "Original forward error correction grouping."),
        (Text("FEC-FR"), Assigned, "FEC-FR", "Forward error correction with repair flows."),
        (Text("FID"), Assigned, "FID", "Identifies related media flows."),
        (Text("LS"), Assigned, "LS", "Media streams to synchronize."),
        (Text("SPLICE"), Assigned, "SPLICE", "Media streams related by splicing."),
        (Text("SRF"), Assigned, "SRF", "Flows sharing a resource reservation."),
        (Text("V3C"), Assigned, "V3C", "Related volumetric video components."),
    ]
}

#[derive(Debug, Clone, PartialEq, Eq, wire_codec::WireSchema)]
#[wire(name = "sdp_group", spec = media_standards::RFC5888, syntax = "5")]
pub struct Group {
    /// Grouping semantics token defining how the listed media descriptions are associated (such as BUNDLE or LS).
    #[wire(values = GroupSemantics, reference(spec = media_standards::RFC8843, role = informative, clause = "5"))]
    pub semantics: String,
    /// Media identification tags matching media-level "a=mid" attributes included in this session-level group.
    #[wire(domain = Identifier, rename = "mid")]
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
        super::attribute_value(attr, Self::attr_name())?.parse()
    }
}

impl wire_codec::TextInspect for Group {
    type Error = SDPError;
    const SCHEMA: &'static wire_codec::StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: wire_codec::TextCursor<'a>>(cursor: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let mut parts = cursor.remaining_str().split_whitespace();
        let semantics_tok =
            super::required_token(cursor, f.semantics, parts.next(), "group.semantics")?;
        let semantics = cursor.record_str(f.semantics, semantics_tok).to_owned();
        let mids = parts
            .map(|mid| cursor.record_str(f.mids, mid).to_owned())
            .collect();
        Ok(Self { semantics, mids })
    }
}

impl FromStr for Group {
    type Err = SDPError;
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
        Ok(Self(
            super::identifier_value(attr, Self::attr_name())?.to_owned(),
        ))
    }
}

impl fmt::Display for Mid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.clone().into_attr().fmt(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundle_only_is_a_valueless_media_attribute() {
        let attr: SDPAttribute = "bundle-only".parse().unwrap();
        assert_eq!(BundleOnly::try_from_attr(&attr).unwrap(), BundleOnly);
        assert_eq!(BundleOnly.into_attr().to_string(), "bundle-only");
        assert_eq!(BundleOnly.value(), None);
        assert!(matches!(
            BundleOnly::try_from_attr(&"bundle-only:yes".parse().unwrap()),
            Err(SDPError::InvalidAttributeExtension("bundle-only"))
        ));
        assert!(matches!(
            BundleOnly::try_from_attr(&Group::bundle(vec!["0".into()]).into_attr()),
            Err(SDPError::UnexpectedAttribute("bundle-only"))
        ));
    }
}
