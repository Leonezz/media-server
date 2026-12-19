//! Shared field boundaries for codec FMTP readers and packet-only RTX builds.
use wire_codec::{DelimitedFields, TextCursor, WireSchema};

#[derive(WireSchema)]
#[wire(name = "fmtp_syntax")]
#[wire_transient(name)]
#[wire_transient(equals)]
#[wire_transient(separator)]
#[wire_transient(padding)]
#[wire_transient(unknown)]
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
