//! ITU-T H.262 §6.2.1 and ISO/IEC 14496-2 §6.2.1. A start-code prefix always has three octets.
//! In a longer zero run only the last two zeroes belong to the prefix.
//! No RBSP unescaping or Annex B trailing-zero removal is appropriate.
use wire_codec::{BitCursor, ByteCursor, FieldSpec, ScopeSpec};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::{VideoError, VideoResult, error::invalid};

const PREFIX: [u8; 3] = [0, 0, 1];
pub(crate) const HEADER_BYTES: usize = PREFIX.len() + 1;
// Bound the retained header list independently of the byte budget.
const MAX_UNITS: usize = 65_536;
const MAX_BYTES: usize = 64 * 1024 * 1024;

pub(crate) fn units<C: ByteCursor, T>(
    c: &mut C,
    leading: FieldSpec,
    unit: ScopeSpec,
    mut read: impl FnMut(&mut C, usize, Option<&T>) -> VideoResult<T>,
) -> VideoResult<Vec<T>> {
    let size = c.remaining();
    if size > MAX_BYTES {
        return Err(VideoError::Limit {
            resource: "sample bytes",
            limit: MAX_BYTES,
        });
    }
    let fill = c
        .peek_prefix_len(size, |byte| byte == 0)
        .saturating_sub(PREFIX.len() - 1);
    if fill != 0 {
        c.advance(leading, fill)?;
    }
    let mut out = Vec::new();
    loop {
        let index = out.len();
        if index == MAX_UNITS {
            return Err(VideoError::Limit {
                resource: "start codes",
                limit: MAX_UNITS,
            });
        }
        let offset = size - c.remaining();
        let v = c
            .scope_indexed(unit, index as u32, |c| read(c, offset, out.last()))
            .ctx(VideoError::Unit, |e| {
                frame!("mpeg_video.unit", index, offset).with_reason(e.diagnostic())
            })?;
        out.push(v);
        if !c.has_remaining() {
            return Ok(out);
        }
    }
}

pub(crate) fn prefix(c: &mut impl ByteCursor, field: FieldSpec) -> VideoResult<()> {
    c.try_map_array::<3, _, _, _>(field, |bytes| {
        if bytes == PREFIX {
            Ok(())
        } else {
            Err(invalid(
                "start_code_prefix",
                u32::from_be_bytes([0, bytes[0], bytes[1], bytes[2]]),
            ))
        }
    })
}

/// A partial final code belongs to the next unit, so its missing value
/// gets its own diagnostic. This lookahead works across Buf chunks.
pub(crate) fn payload_bytes(c: &impl ByteCursor) -> VideoResult<usize> {
    // Standalone prefix readers can have an arbitrarily large suffix.
    // Include just enough lookahead to recognise a delimiter immediately
    // after a maximum-sized unit, even across chunk boundaries.
    const LIMIT: usize = MAX_BYTES - HEADER_BYTES;
    let mut zeros = 0;
    let size = c.remaining().min(LIMIT + PREFIX.len());
    let accepted = c.peek_prefix_len(size, |byte| {
        if byte == 1 && zeros >= 2 {
            return false;
        }
        if byte == 0 {
            zeros += 1;
        } else {
            zeros = 0;
        }
        true
    });
    let bytes = if accepted == size {
        size
    } else {
        accepted - (PREFIX.len() - 1)
    };
    if bytes > LIMIT {
        return Err(VideoError::Limit {
            resource: "start-code unit bytes",
            limit: MAX_BYTES,
        });
    }
    Ok(bytes)
}

pub(crate) fn literal(
    b: &mut impl BitCursor,
    field: FieldSpec,
    bits: u32,
    expected: u64,
    name: &'static str,
) -> VideoResult<()> {
    b.try_map_bits(field, bits, |v| {
        if v == expected {
            Ok(())
        } else {
            Err(invalid(name, v))
        }
    })
}

/// H.262 next_start_code() permits only zero bits after a known header.
pub(crate) fn padding(b: &mut impl BitCursor, field: FieldSpec) -> VideoResult<()> {
    while b.has_bits(1) {
        let bits = b.available_bits_up_to(64) as u32;
        literal(b, field, bits, 0, "zero_bit")?;
    }
    Ok(())
}

/// A fixed-width quantity with a smaller exclusive upper bound.
pub(crate) fn bounded(
    b: &mut impl BitCursor,
    field: FieldSpec,
    width: u32,
    end: u8,
    name: &'static str,
) -> VideoResult<u8> {
    b.try_map_bits(field, width, |n| {
        if n < u64::from(end) {
            Ok(n as u8)
        } else {
            Err(invalid(name, n))
        }
    })
}
