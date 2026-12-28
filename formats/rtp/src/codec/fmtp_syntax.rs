//! Shared field boundaries for codec FMTP readers and packet-only RTX builds.
#[cfg(feature = "aac-fmtp")]
use std::{num::ParseIntError, str::FromStr};

use wire_codec::{DelimitedFields, TextCursor, WireSchema};
#[cfg(feature = "aac-fmtp")]
use wire_codec::{FieldSpec, TextFieldError};

/// Local syntax-tokenization fields shared by semicolon-delimited codec FMTP readers.
///
/// Intentionally local: SDP `a=fmtp` leaves parameter syntax to each RTP payload
/// format specification, so this shared helper must not claim a single codec standard.
#[derive(WireSchema)]
#[wire(
    name = "fmtp_syntax",
    local,
    doc = "Local tokenizer fields shared by semicolon-delimited RTP FMTP parameter parsers."
)]
#[wire_transient(
    name,
    local,
    doc = "Trimmed parameter name token preceding '=' or ';'."
)]
#[wire_transient(
    equals,
    local,
    doc = "Literal '=' delimiter separating a parameter name and value."
)]
#[wire_transient(
    separator,
    local,
    doc = "Literal ';' delimiter separating FMTP parameter entries."
)]
#[wire_transient(
    padding,
    local,
    doc = "Leading or trailing whitespace surrounding FMTP tokens."
)]
#[wire_transient(
    unknown,
    local,
    doc = "Opaque value of an unrecognized extension parameter."
)]
struct Syntax;

pub(super) struct Pair<'a> {
    #[cfg(feature = "codecs")]
    pub raw: &'a str,
    pub key: &'a str,
    pub value: &'a str,
    pub has_equals: bool,
    pub index: u32,
}

impl<'a> Pair<'a> {
    pub fn unknown(&self, c: &mut impl TextCursor<'a>) {
        if !self.value.is_empty() {
            c.record_str_indexed(Syntax::F.unknown, self.index, self.value);
        }
    }
}

fn padding<'a>(c: &mut impl TextCursor<'a>, text: &'a str, index: &mut u32) {
    if !text.is_empty() {
        c.record_str_indexed(Syntax::F.padding, *index, text);
        *index = index.saturating_add(1);
    }
}

/// Give codecs borrowed slices in the original coordinate space. Each codec
/// decides whether an empty entry, a bare key or an extension is acceptable.
pub(super) fn pairs<'a, C: TextCursor<'a>, E>(
    c: &mut C,
    mut parse: impl FnMut(&mut C, Pair<'a>) -> Result<(), E>,
) -> Result<(), E> {
    let f = &Syntax::F;
    let mut fields = DelimitedFields::new(c.remaining_str(), ';', f.separator);
    let mut index = 0u32;
    let mut spaces = 0u32;
    while let Some(raw) = fields.next(c) {
        let (left, right) = raw.split_at(raw.find('=').unwrap_or(raw.len()));
        let name = left.trim_start();
        padding(c, &left[..left.len() - name.len()], &mut spaces);
        let key = name.trim_end();
        if !key.is_empty() {
            c.record_str_indexed(f.name, index, key);
        }
        padding(c, &name[key.len()..], &mut spaces);
        let has_equals = !right.is_empty();
        let (equals, rest) = right.split_at(usize::from(has_equals));
        if has_equals {
            c.record_str_indexed(f.equals, index, equals);
        }
        let body = rest.trim_start();
        padding(c, &rest[..rest.len() - body.len()], &mut spaces);
        let value = body.trim_end();
        parse(
            c,
            Pair {
                #[cfg(feature = "codecs")]
                raw,
                key,
                value,
                has_equals,
                index,
            },
        )?;
        padding(c, &body[value.len()..], &mut spaces);
        index = index.saturating_add(1);
    }
    Ok(())
}

/// Decode an exact-length hexadecimal field and retain the offending pair's
/// position. Only ASCII digits can be split into two-byte tokens.
#[cfg(feature = "aac-fmtp")]
#[track_caller]
pub(super) fn hex(
    field: FieldSpec,
    root: &str,
    value: &str,
    out: &mut [u8],
) -> Result<(), TextFieldError> {
    if !value.is_ascii() || value.is_empty() || value.len() != out.len() * 2 {
        return Err(TextFieldError::invalid(field, root, value));
    }
    for (i, byte) in out.iter_mut().enumerate() {
        let pair = &value[2 * i..2 * i + 2];
        if pair.starts_with('+') {
            return Err(TextFieldError::invalid(field, root, pair));
        }
        *byte = u8::from_str_radix(pair, 16)
            .map_err(|e| TextFieldError::invalid(field, root, pair).with_integer(e))?;
    }
    Ok(())
}

#[cfg(feature = "aac-fmtp")]
#[track_caller]
pub(super) fn decimal<N: FromStr<Err = ParseIntError>>(
    field: FieldSpec,
    root: &str,
    value: &str,
) -> Result<N, TextFieldError> {
    let invalid = || TextFieldError::invalid(field, root, value);
    let raw = value.parse().map_err(|e| invalid().with_integer(e))?;
    if value.starts_with('+') {
        return Err(invalid());
    }
    Ok(raw)
}

#[cfg(test)]
mod tests {
    use wire_codec::TextInspect;

    use crate::codec::rtx::RtxFmtp;

    #[test]
    fn shared_fmtp_syntax_tokens_have_docs_without_claiming_a_universal_spec() {
        let report = RtxFmtp::inspect_text("apt=96; rtx-time=3000; vendor=abc");
        assert!(report.parsed.is_ok());

        for path in [
            "name[0]",
            "equals[0]",
            "separator[0]",
            "padding[0]",
            "unknown[2]",
        ] {
            let node = report.tree.find_by_path(path).unwrap();
            assert!(node.doc().is_some(), "{path} should have a doc summary");
            assert_eq!(
                node.semantics().field.semantics.citation_policy,
                wire_codec::CitationPolicy::Local,
                "{path} should be marked local"
            );
            assert!(
                node.semantics().refs().next().is_none(),
                "{path} must not claim a codec-wide spec citation"
            );
        }

        let apt = report.tree.find_by_path("apt").unwrap();
        assert_eq!(
            apt.semantics().refs().next().unwrap().citation(),
            "RFC 4588 §8.6"
        );
    }
}
