//! RFC 8794 §§4–6, updated by RFC 9559 §4.2. Only an element size
//! treats an all-ones data field as the unknown-size sentinel.
use wire_codec::{BitCursor, ByteCursor, ScopeTarget, WireSchema};

use crate::{MatroskaError, Result};

#[derive(WireSchema)]
#[wire(name = "ebml_vint")]
#[wire_transient(width)]
#[wire_transient(marker)]
#[wire_transient(data)]
struct Fields;

pub(super) fn read<C: ByteCursor>(
    c: &mut C,
    field: impl ScopeTarget,
    maximum: u8,
    validate: impl FnOnce(u64, u32) -> Result<u64>,
) -> Result<u64> {
    let f = Fields::F;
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
            return b.try_map_bits(f.width, 8, |first| {
                Err(MatroskaError::Width {
                    first: first as u8,
                    maximum,
                })
            });
        }
        if width > 1 {
            b.bits(f.width, width - 1)?;
        }
        b.bit(f.marker)?;
        let bits = width * 7;
        b.try_map_bits(f.data, bits, |raw| validate(raw, bits))
    })
}
