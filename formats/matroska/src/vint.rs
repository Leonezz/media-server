//! RFC 8794 §§4–6, updated by RFC 9559 §4.2. Only an element size
//! treats an all-ones data field as the unknown-size sentinel.
use wire_codec::{BitCursor, ByteCursor, FieldSpec, ScopeTarget, WireSchema};

use crate::{MatroskaError, Result};

#[derive(Clone, Copy, WireSchema)]
#[wire(spec = media_standards::RFC8794, syntax = "4", name = "ebml_vint")]
#[wire_transient(
    marker,
    domain = Fixed,
    semantics = "4.2",
    doc = "A single one bit terminates the width prefix before the payload."
)]
pub(super) struct Vint {
    #[wire(
        domain = Numeric,
        semantics = "4.1",
        doc = "Leading zero bits. Their count is the encoded length in octets minus one."
    )]
    width: u32,
    #[wire(
        domain = Contextual,
        semantics = "4.3",
        doc = "The enclosing field selects an element ID suffix, data size, track number, lace length or biased lace delta."
    )]
    pub data: u64,
}
impl Vint {
    pub(super) fn data_bits(self) -> u32 {
        self.width * 7
    }
    pub(super) fn octets(self) -> usize {
        self.width as usize
    }
}

pub(super) fn read<C: ByteCursor>(
    c: &mut C,
    field: impl ScopeTarget,
    maximum: u8,
    validate: impl FnOnce(Vint) -> Result<u64>,
) -> Result<u64> {
    read_with(c, field, maximum, |_, integer| validate(integer))
}

/// Element IDs include the VINT marker. Sizes, track numbers and lacing
/// values use only the data bits and never inherit an element assignment.
pub(super) fn read_id<C: ByteCursor>(c: &mut C, field: FieldSpec) -> Result<u32> {
    read_with(c, field, 4, |bits, integer| {
        let marker = 1u64 << integer.data_bits();
        let id = marker | integer.data;
        bits.record_scope_uint(field, id);
        // One-byte ID 0x80 is legal. All-ones data is reserved at every
        // width, so 0x407f is the shortest encoding of 127.
        if integer.data == marker - 1 || (integer.width > 1 && integer.data < (marker >> 7) - 1) {
            return Err(MatroskaError::ElementId { id: id as u32 });
        }
        Ok(id as u32)
    })
}

fn read_with<C: ByteCursor, T>(
    c: &mut C,
    field: impl ScopeTarget,
    maximum: u8,
    decode: impl FnOnce(&mut C::MsbSlice, Vint) -> Result<T>,
) -> Result<T> {
    let f = Vint::F;
    let mut first = [0];
    let len = c.peek_up_to(&mut first);
    // When input is empty, use a real field read so truncation keeps its
    // position. An impossible prefix can be rejected on the first byte.
    let width = if len == 0 {
        1
    } else {
        first[0].leading_zeros() + 1
    };
    let invalid = width > u32::from(maximum);
    c.msb_bits(field, if invalid { 1 } else { width as usize }, |b| {
        if invalid {
            let first = b.u8_bits(f.width, 8)?;
            return Err(b.field_error(f.width, MatroskaError::Width { first, maximum }));
        }
        if width > 1 {
            b.bits(f.width, width - 1)?;
        }
        b.bit(f.marker)?;
        let data = b.bits(f.data, width * 7)?;
        decode(b, Vint { width, data }).map_err(|e| b.field_error(f.data, e))
    })
}
