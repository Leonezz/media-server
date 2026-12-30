//! Bounded variable-width syntax used by frame restoration and global motion.
use wire_codec::{BitCursor, FieldSpec, WireSchema};

use crate::errors::{Av2CodecError, Av2CodecResult};

pub(super) fn index<B: BitCursor>(b: &mut B, field: FieldSpec, count: usize) -> Av2CodecResult<u8> {
    if count == 0 {
        return Err(Av2CodecError::invalid(field.descriptor().name, 0u8));
    }
    if count == 1 {
        return Ok(0);
    }
    b.try_map_bits(field, (count - 1).ilog2() + 1, |idx| {
        if idx >= count as u64 {
            return Err(Av2CodecError::invalid(field.descriptor().name, idx));
        }
        Ok(idx as u8)
    })
}

/// Unsigned symbol prior to predictor-dependent inverse recentering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_decode_subexp", spec = media_standards::AV2, syntax = "5.18.9.5", semantics = "6.17.9.5")]
#[wire_scope(bucket, doc = "One subexponential bucket decision.")]
#[wire_transient(subexp_more_bits, domain = Flag, doc = "Advance to the next bucket.")]
#[wire_transient(subexp_final_bits, domain = Numeric, doc = "Non-symmetric remainder in the last bucket.")]
#[wire_transient(subexp_bits, domain = Numeric, doc = "Fixed-width remainder in a preceding bucket.")]
pub struct Av2Subexp {
    /// Combined bucket offset and remainder.
    #[wire(domain = Structure)]
    pub symbol: u16,
}

impl Av2Subexp {
    pub(super) fn parse<B: BitCursor>(b: &mut B, symbols: u32, k: u32) -> Av2CodecResult<Self> {
        // All callers supply fixed spec domains, at most 2^15 - 1 symbols.
        let f = Self::F;
        b.scope(f.symbol, |b| {
            let mut offset = 0;
            let mut bucket = 0u32;
            let symbol = loop {
                let width = k + bucket.saturating_sub(1);
                let step = 1 << width;
                if symbols <= offset + 3 * step {
                    let n = symbols - offset;
                    break offset
                        + if n == 1 {
                            0
                        } else {
                            b.ns(f.subexp_final_bits, n)?
                        };
                }
                if !b.scope_indexed(f.bucket, bucket, |b| b.bit(f.subexp_more_bits))? {
                    break offset + b.u32_bits(f.subexp_bits, width)?;
                }
                offset += step;
                bucket += 1;
            };
            Ok(Self {
                symbol: symbol as u16,
            })
        })
    }

    /// §§5.18.9.3–6 use a predictor only after the complete symbol is read.
    pub(crate) fn recenter(self, symbols: i32, predictor: i32) -> i32 {
        let v = i32::from(self.symbol);
        let inverse = |r: i32| {
            if v > 2 * r {
                v
            } else if v & 1 != 0 {
                r - ((v + 1) >> 1)
            } else {
                r + (v >> 1)
            }
        };
        if 2 * predictor <= symbols {
            inverse(predictor)
        } else {
            symbols - 1 - inverse(symbols - 1 - predictor)
        }
    }
}
