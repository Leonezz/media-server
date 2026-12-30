//! Common bit boundaries and auxiliary payload of both sync-frame
//! grammars. The bit adjacent to CRC2 has a different name in Annex E.
use wire_codec::{BitCursor, FieldSpec, ScopeSpec, WireSchema};

use crate::Ac3Error;

#[derive(WireSchema)]
#[wire(id = "auxiliary_data", spec = media_standards::ETSI_TS_102_366_V141, syntax = "4.3.4", semantics = "4.4.4", syntax = "Annex E.1.2.5")]
#[wire_scope(
    user_data,
    doc = "User-supplied auxiliary data occupying the indicated number of bits before the length field."
)]
#[wire_scope(
    word,
    doc = "A consecutive group of auxiliary bits in transmission order."
)]
#[wire_transient(
    auxbits,
    domain = Contextual,
    hex,
    semantics = "4.4.4.1",
    doc = "Meaning depends on the enclosing scope: user data in user_data, fill or unexpanded coded blocks in the preceding span."
)]
#[wire_transient(
    auxdatal,
    domain = Numeric,
    semantics = "4.4.4.2",
    doc = "Number of user auxiliary data bits immediately preceding this length."
)]
#[wire_transient(
    auxdatae,
    domain = Flag,
    semantics = "4.4.4.3",
    doc = "Indicates that the preceding fourteen bits give the auxiliary data length."
)]
struct Syntax;

/// Both plain and inspecting bit cursors expose has_bits. The largest
/// envelope is an Enhanced AC-3 frame of 2048 16-bit words.
pub(crate) fn remaining(b: &impl BitCursor) -> usize {
    let (mut low, mut high) = (0, 2048 * 16 + 1);
    while low + 1 < high {
        let mid = (low + high) / 2;
        if b.has_bits(mid) {
            low = mid;
        } else {
            high = mid;
        }
    }
    low
}

pub(crate) fn read_aux(
    b: &mut impl BitCursor,
    complete: bool,
    tail: u16,
    prefix: ScopeSpec,
    last: FieldSpec,
) -> Result<Option<u16>, Ac3Error> {
    let f = Syntax::F;
    let left = remaining(b);
    // Look ahead at the two flags immediately before CRC2 to locate the
    // variable-width fill. Consume the actual fields only on the shared cursor.
    let present = complete && tail & 2 != 0;
    let overhead = if present { 16 } else { 2 };
    let available = if complete {
        left.saturating_sub(overhead)
    } else {
        left
    };
    let data = if present {
        usize::from(tail >> 2).min(available)
    } else {
        0
    };
    if available > data {
        b.scope(prefix, |b| read_aux_bits(b, available - data))?;
    }
    if data > 0 {
        b.scope(f.user_data, |b| read_aux_bits(b, data))?;
    }
    let length = if present {
        Some(b.try_map_bits(f.auxdatal, 14, |v| {
            let bits = v as u16;
            if usize::from(bits) > available {
                return Err(Ac3Error::InvalidAuxLength { bits, available });
            }
            Ok(bits)
        })?)
    } else {
        None
    };
    b.bit(f.auxdatae)?;
    b.bit(last)?;
    Ok(length)
}

fn read_aux_bits(b: &mut impl BitCursor, count: usize) -> Result<(), Ac3Error> {
    for (idx, chunk) in (0..count).step_by(64).enumerate() {
        b.scope_indexed(Syntax::F.word, idx as u32, |b| {
            b.bits(Syntax::F.auxbits, (count - chunk).min(64) as u32)
        })?;
    }
    Ok(())
}
