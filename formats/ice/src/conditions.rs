//! ICE session validators for RFC 9725 §4.3 and draft-ietf-wish-whep-05 §4.5.
use std::fmt;
use wire_codec::{FieldSpec, StructSchema, TextCursor, TextInspect, WireCodecError, WireSchema};

/// An entity-tag retains its exact quoted spelling for the next PATCH.
#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "ice_entity_tag", spec = media_standards::RFC9110, syntax = "8.8.3")]
#[wire_transient(padding, domain = Reserved, doc = "HTTP optional whitespace.")]
pub struct IceEntityTag {
    /// Presence of the case-sensitive weak validator prefix.
    #[wire(domain = Flag)]
    weak: bool,
    /// Quoted opaque tag, including both delimiters.
    #[wire(domain = Identifier)]
    quoted: String,
}

impl fmt::Debug for IceEntityTag {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("IceEntityTag")
            .field("weak", &self.weak)
            .finish_non_exhaustive()
    }
}

impl IceEntityTag {
    /// Only strong validators can be sent back as ICE generation conditions.
    pub fn into_strong(self) -> Option<String> {
        (!self.weak).then_some(self.quoted)
    }
}

/// HTTP OWS permits SP and HTAB only, including around list members.
fn with_ows<'a, C: TextCursor<'a>, T>(
    c: &mut C,
    field: FieldSpec,
    parse: impl FnOnce(&mut C, &'a str) -> Result<T, WireCodecError>,
) -> Result<T, WireCodecError> {
    let raw = c.remaining_str();
    let body = raw.trim_start_matches([' ', '\t']);
    if body.len() != raw.len() {
        c.record_str_indexed(field, 0, &raw[..raw.len() - body.len()]);
    }
    let token = body.trim_end_matches([' ', '\t']);
    let result = parse(c, token)?;
    if token.len() != body.len() {
        c.record_str_indexed(field, 1, &body[token.len()..]);
    }
    c.take_bytes(raw.len())?;
    Ok(result)
}

impl TextInspect for IceEntityTag {
    type Error = WireCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(c: &mut C) -> Result<Self, Self::Error> {
        with_ows(c, Self::F.padding, |c, value| {
            let weak = value.starts_with("W/");
            let quoted = if weak {
                c.record_str(Self::F.weak, &value[..2]);
                &value[2..]
            } else {
                value
            };
            let quoted = c.try_map_redacted_str(Self::F.quoted, quoted, |tag| {
                // RFC 9110 §8.8.3 etagc. A backslash is an ordinary octet.
                let valid = tag
                    .strip_prefix('"')
                    .and_then(|s| s.strip_suffix('"'))
                    .is_some_and(|s| {
                        s.bytes()
                            .all(|b| matches!(b, b'!' | b'#'..=b'~' | 0x80..=0xff))
                    });
                if !valid {
                    return Err(WireCodecError::InvalidData("invalid ICE entity-tag"));
                }
                Ok(tag.to_owned())
            })?;
            Ok(Self { weak, quoted })
        })
    }
}

/// A single If-Match field, either a wildcard or a list of opaque tags.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "ice_if_match", spec = media_standards::RFC9110, syntax = "13.1.1")]
#[wire_transient(wildcard, domain = Fixed, doc = "Asterisk instead of an entity-tag list.")]
#[wire_transient(comma, domain = Fixed, doc = "List separator outside a quoted tag.")]
#[wire_transient(padding, domain = Reserved, doc = "HTTP optional whitespace.")]
pub struct IceIfMatch {
    /// None selects the wildcard. A list retains strong and weak validators in order.
    #[wire(domain = Structure)]
    tags: Option<Vec<IceEntityTag>>,
}

impl IceIfMatch {
    pub fn is_wildcard(&self) -> bool {
        self.tags.is_none()
    }

    /// Compare the unquoted ICE generation identifier using strong comparison.
    pub fn matches_strong(&self, current: &str) -> bool {
        self.tags.as_ref().is_some_and(|tags| {
            tags.iter()
                .any(|tag| !tag.weak && &tag.quoted[1..tag.quoted.len() - 1] == current)
        })
    }
}

impl TextInspect for IceIfMatch {
    type Error = WireCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_text<'a, C: TextCursor<'a>>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        with_ows(c, f.padding, |c, text| {
            if text == "*" {
                c.record_str(f.wildcard, text);
                return Ok(Self { tags: None });
            }
            let mut tags = Vec::new();
            let mut quoted = false;
            let members = text.split_inclusive(|ch| {
                if ch == '"' {
                    quoted = !quoted;
                }
                ch == ',' && !quoted
            });
            for (i, raw) in members.enumerate() {
                let item = raw.strip_suffix(',').unwrap_or(raw);
                // RFC 9110 §5.6.1.2 requires ignoring empty list members.
                if !item.trim_matches([' ', '\t']).is_empty() {
                    tags.push(c.scope_str_indexed(
                        f.tags,
                        tags.len() as u32,
                        item,
                        IceEntityTag::decode_text,
                    )?);
                } else if !item.is_empty() {
                    c.record_str_indexed(f.padding, i as u32 + 2, item);
                }
                if item.len() < raw.len() {
                    c.record_str_indexed(f.comma, i as u32, &raw[item.len()..]);
                }
            }
            Ok(Self { tags: Some(tags) })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ice_patch_condition_strong_comparison_preserves_delimiters_and_offsets() {
        let raw = " \tW/\"same\", , \"SECRET,tag\\\", \"same\"\t";
        let report = IceIfMatch::inspect_text(raw);
        let list = report.parsed.unwrap();
        assert_eq!(IceIfMatch::parse_text(raw).unwrap(), list);
        assert!(list.matches_strong("same"));
        assert!(!list.matches_strong("Same"));
        assert!(list.matches_strong("SECRET,tag\\"));
        assert!(!list.is_wildcard());
        let tag = report
            .tree
            .find_by_path("ice_if_match.tags[1].quoted")
            .unwrap();
        assert_eq!(&raw[tag.span.byte_range()], "\"SECRET,tag\\\"");
        assert_eq!(
            report.tree.node_at_bit(tag.span.start),
            wire_codec::BitHit::Node(tag.id)
        );
        assert!(!format!("{list:?} {:?}", report.tree).contains("SECRET"));
        let weak = IceIfMatch::parse_text("W/\"same\"").unwrap();
        assert!(!weak.matches_strong("same"));
        assert!(IceIfMatch::parse_text(" \t* ").unwrap().is_wildcard());
        let literal = IceIfMatch::parse_text("\"*\"").unwrap();
        assert!(!literal.is_wildcard());
        assert!(literal.matches_strong("*"));
        for end in 0..=raw.len() {
            let prefix = &raw[..end];
            assert_eq!(
                IceIfMatch::parse_text(prefix).ok(),
                IceIfMatch::inspect_text(prefix).parsed.ok()
            );
        }
    }

    #[test]
    fn ice_patch_condition_rejects_bad_suffixes_and_ambiguous_response_tags() {
        for invalid in [
            "bare",
            "w/\"a\"",
            "\"a b\"",
            "\"a\tb\"",
            "\"a\"b",
            "\"a\"\n",
            "\"a\", *",
            "*, \"a\"",
            "\"a\", \"SECRET",
            "\"a\", W/ \"SECRET\"",
        ] {
            let report = IceIfMatch::inspect_text(invalid);
            assert!(report.parsed.is_err());
            assert!(IceIfMatch::parse_text(invalid).is_err());
            assert!(!format!("{:?}", report.tree).contains("SECRET"));
        }
        for invalid in ["*", "\"a\",\"b\"", "\"a\" ,", "\"a\"\"b\"", "\u{a0}\"a\""] {
            assert!(IceEntityTag::parse_text(invalid).is_err());
            assert!(IceEntityTag::inspect_text(invalid).parsed.is_err());
        }
        assert_eq!(
            IceEntityTag::parse_text("\t\"A,o\" ")
                .unwrap()
                .into_strong()
                .as_deref(),
            Some("\"A,o\"")
        );
        assert!(
            IceEntityTag::parse_text("W/\"A,o\"")
                .unwrap()
                .into_strong()
                .is_none()
        );
    }
}
