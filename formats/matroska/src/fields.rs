//! Bounded fields inside an element with a known extent. The children
//! iterator is shared by headers, tracks, segment info and block groups.
use std::ops::Range;

use wire_codec::{ByteCursor, FieldSpec, InspectLabel, SyntaxValue, WireCodecError, WireSchema};

use crate::{ElementHeader, MatroskaError as Error, Result};

/// A global checksum or an unrecognized child. The range is relative to
/// the enclosing record body even for extensions in nested elements.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::RFC8794, syntax = "7.7")]
#[wire(name = "matroska_children")]
#[wire_scope(child, doc = "One nested EBML element, including its header and data.")]
#[wire_opaque(
    extension,
    doc = "Data of an extension element delimited by its EBML header."
)]
#[wire_transient(
    void,
    semantics = "11.3.2",
    doc = "Padding bytes occupying space that readers can ignore."
)]
pub struct ExtraElement {
    #[wire(
        syntax = "5",
        syntax = "6",
        doc = "Element ID and encoded byte length of the child."
    )]
    pub header: ElementHeader,
    #[wire(doc = "Child element data bounded by its declared size.")]
    pub value: Range<usize>,
    #[wire(
        semantics = "11.3.1",
        doc = "CRC-32 of parent data excluding the checksum element."
    )]
    pub crc32: Option<u32>,
}

const MAX_CHILDREN: u32 = 4096;
pub(super) const VOID_ID: u32 = 0xec;
pub(super) const CRC32_ID: u32 = 0xbf;

/// A borrowed traversal. Each level carries its own origin, while the
/// record owns a single list of unrecognized ranges and checksums.
pub(super) struct Children<'a> {
    max_size_width: u8,
    header: ElementHeader,
    start: usize,
    extras: &'a mut Vec<ExtraElement>,
}

impl<'a> Children<'a> {
    pub(super) fn new(
        max_size_width: u8,
        header: ElementHeader,
        extras: &'a mut Vec<ExtraElement>,
    ) -> Self {
        Self {
            max_size_width,
            header,
            start: 0,
            extras,
        }
    }

    pub(super) fn range(&self, len: usize) -> Range<usize> {
        // Every enclosing sub-cursor has already checked the complete extent.
        self.start..self.start + len
    }

    pub(super) fn read<C: ByteCursor>(
        &mut self,
        c: &mut C,
        mut field: impl FnMut(u32, Range<usize>, &mut C::Sub, &mut Children<'_>) -> Result<()>,
    ) -> Result<()> {
        let f = ExtraElement::F;
        let total = c.remaining();
        let mut index = 0;
        while c.has_remaining() {
            if index == MAX_CHILDREN {
                return Err(Error::Limit {
                    what: "child elements",
                    limit: MAX_CHILDREN as usize,
                });
            }
            c.scope_indexed(f.child, index, |c| -> Result<()> {
                let h = c.scope(f.header, |c| ElementHeader::read(c, self.max_size_width))?;
                let len = h.known_length()?;
                let start = total - c.remaining();
                c.sub_bytes(f.value, len, |v| {
                    let mut child = Children {
                        max_size_width: self.max_size_width,
                        header: h,
                        start: self.start + start,
                        extras: self.extras,
                    };
                    match h.id {
                        VOID_ID => v.advance(f.void, len)?,
                        CRC32_ID => {
                            let crc32 = v.u32_le(f.crc32)?;
                            child.retain(child.range(len), Some(crc32))?;
                        }
                        id => field(id, start..start + len, v, &mut child)?,
                    }
                    finish(v)
                })
            })?;
            index += 1;
        }
        Ok(())
    }

    fn retain(&mut self, value: Range<usize>, crc32: Option<u32>) -> Result<()> {
        // The child limit applies per master. Bound retained descriptors across
        // every level of this record as well, including deeply nested extensions.
        if self.extras.len() >= MAX_CHILDREN as usize {
            return Err(Error::Limit {
                what: "supplemental elements per record",
                limit: MAX_CHILDREN as usize,
            });
        }
        self.extras.push(ExtraElement {
            header: self.header,
            value,
            crc32,
        });
        Ok(())
    }

    pub(super) fn extension(&mut self, c: &mut impl ByteCursor) -> Result<()> {
        let value = self.range(c.remaining());
        extension(c)?;
        self.retain(value, None)
    }
}

pub(super) fn finish(c: &impl ByteCursor) -> Result<()> {
    if c.has_remaining() {
        return Err(WireCodecError::TrailingBytes(c.remaining()).into());
    }
    Ok(())
}

/// Keep an unsupported element local to its ID and declared range.
pub(super) fn extension(c: &mut impl ByteCursor) -> Result<()> {
    c.advance(ExtraElement::F.extension, c.remaining())?;
    Ok(())
}

pub(super) fn once<T>(slot: &mut Option<T>, id: u32, value: T) -> Result<()> {
    if slot.is_some() {
        return Err(Error::Duplicate { id });
    }
    *slot = Some(value);
    Ok(())
}

pub(super) fn required<T>(slot: Option<T>, id: u32) -> Result<T> {
    slot.ok_or(Error::Missing { id })
}

// RFC 8794 §7. An empty element with a schema default denotes that
// value. Its empty range must remain distinct from a literal zero.
pub(super) fn default_uint(
    c: &mut impl ByteCursor,
    field: FieldSpec,
    id: u32,
    default: u64,
    valid: impl FnOnce(u64) -> bool,
) -> Result<u64> {
    if !c.has_remaining() {
        c.advance(field, 0)?;
        return Ok(default);
    }
    uint(c, field, id, valid)
}

pub(super) fn default_float(
    c: &mut impl ByteCursor,
    field: FieldSpec,
    id: u32,
    default: f64,
) -> Result<f64> {
    if !c.has_remaining() {
        c.advance(field, 0)?;
        return Ok(default);
    }
    positive_float(c, field, id)
}

pub(super) fn unsigned(c: &mut impl ByteCursor, field: FieldSpec, id: u32) -> Result<u64> {
    uint(c, field, id, |_| true)
}

pub(super) fn uint(
    c: &mut impl ByteCursor,
    field: FieldSpec,
    id: u32,
    valid: impl FnOnce(u64) -> bool,
) -> Result<u64> {
    let value = read_uint(c, field, id, valid)?;
    c.annotate_field(field, || (SyntaxValue::UInt(value), None));
    Ok(value)
}

pub(super) fn labeled_uint<T: From<u64> + InspectLabel>(
    c: &mut impl ByteCursor,
    field: FieldSpec,
    id: u32,
) -> Result<T> {
    let raw = read_uint(c, field, id, |_| true)?;
    let value = T::from(raw);
    c.annotate_field(field, || (SyntaxValue::UInt(raw), value.inspect_label()));
    Ok(value)
}

fn read_uint(
    c: &mut impl ByteCursor,
    field: FieldSpec,
    id: u32,
    valid: impl FnOnce(u64) -> bool,
) -> Result<u64> {
    let len = c.remaining();
    if len > 8 {
        return Err(Error::Invalid { id });
    }
    c.try_map_bytes(field, len, |raw| {
        let mut b = [0; 8];
        b[8 - len..].copy_from_slice(&raw);
        let n = u64::from_be_bytes(b);
        if !valid(n) {
            return Err(Error::Invalid { id });
        }
        Ok(n)
    })
}

pub(super) fn signed(c: &mut impl ByteCursor, field: FieldSpec, id: u32) -> Result<i64> {
    let len = c.remaining();
    if len > 8 {
        return Err(Error::Invalid { id });
    }
    let value = c.try_map_bytes(field, len, |raw| {
        let mut b = [if raw.first().is_some_and(|v| v & 128 != 0) {
            255
        } else {
            0
        }; 8];
        b[8 - len..].copy_from_slice(&raw);
        Ok::<_, Error>(i64::from_be_bytes(b))
    })?;
    c.annotate_field(field, || (SyntaxValue::Int(value), None));
    Ok(value)
}

pub(super) fn positive_float(c: &mut impl ByteCursor, field: FieldSpec, id: u32) -> Result<f64> {
    let len = c.remaining();
    if !matches!(len, 4 | 8) {
        return Err(Error::Invalid { id });
    }
    let value = c.try_map_bytes(field, len, |bytes| {
        let n = match bytes.len() {
            4 => f64::from(f32::from_be_bytes(bytes.as_ref().try_into().unwrap())),
            8 => f64::from_be_bytes(bytes.as_ref().try_into().unwrap()),
            _ => return Err(Error::Invalid { id }),
        };
        if !n.is_finite() || n <= 0. {
            return Err(Error::Invalid { id });
        }
        Ok(n)
    })?;
    c.annotate_field(field, || (SyntaxValue::Float(value), None));
    Ok(value)
}

pub(super) fn string(
    c: &mut impl ByteCursor,
    field: FieldSpec,
    id: u32,
    ascii: bool,
) -> Result<String> {
    map_string(c, field, id, ascii, |s| Ok(s.to_owned()))
}

pub(super) fn map_string<C: ByteCursor, T: wire_codec::InspectLabel>(
    c: &mut C,
    field: FieldSpec,
    id: u32,
    ascii: bool,
    map: impl FnOnce(&str) -> Result<T>,
) -> Result<T> {
    let len = c.remaining();
    if len > 4096 {
        return Err(Error::Limit {
            what: "text bytes",
            limit: 4096,
        });
    }
    let mut text = None;
    let value = c.try_map_bytes(field, len, |bytes| {
        let raw = std::str::from_utf8(&bytes).map_err(WireCodecError::InvalidUtf8)?;
        let v = raw.trim_end_matches('\0');
        if v.contains('\0') || (ascii && !v.bytes().all(|b| (0x20..=0x7e).contains(&b))) {
            return Err(Error::Invalid { id });
        }
        let parsed = map(v)?;
        if C::TRACING {
            text = Some(v.to_owned());
        }
        Ok(parsed)
    })?;
    if let Some(text) = text {
        c.annotate_field(field, || (SyntaxValue::Text(text.into()), None));
    }
    Ok(value)
}
