//! T.81 B.1.1.5 and F.1.2.3. Consume stuffing at the physical
//! byte boundary, including a final FF made by padding with one bits.
use std::ops::Range;

use crate::marker::STUFFING;
use wire_codec::{BitCursor, FieldSpec, WireSchema};

use super::{DecodeResult, error::invalid};

#[derive(Clone, WireSchema)]
#[wire(spec = media_standards::T81_1992, syntax = "Annex B.1.1.5", semantics = "Annex F.1.2.3")]
#[wire_transient(stuffing, doc = "Zero octet following an encoded FF byte.")]
#[wire_transient(pad, doc = "One bit aligning the end of an entropy-coded segment.")]
#[wire_scope(alignment, doc = "Final padding bit at this position.")]
pub(super) struct Bits {
    #[wire(skip)]
    position: usize,
    #[wire(skip)]
    all_ones: bool,
}

impl Bits {
    pub fn at(byte: usize) -> Self {
        Self {
            position: byte * 8,
            all_ones: true,
        }
    }

    pub fn position(&self) -> usize {
        self.position
    }

    #[inline]
    pub fn bit(&mut self, reader: &mut impl BitCursor, field: FieldSpec) -> DecodeResult<bool> {
        let bit = reader.bit(field)?;
        self.position += 1;
        self.all_ones &= bit;
        if reader.is_byte_aligned() {
            if self.all_ones {
                reader.try_map_bits(Self::F.stuffing, 8, |v| {
                    if v == u64::from(STUFFING) {
                        Ok(())
                    } else {
                        Err(invalid("stuffing", v as u8))
                    }
                })?;
                self.position += 8;
            }
            self.all_ones = true;
        }
        Ok(bit)
    }

    pub fn finish(&mut self, reader: &mut impl BitCursor) -> DecodeResult<()> {
        let mut i = 0;
        while !reader.is_byte_aligned() {
            reader.scope_indexed(Self::F.alignment, i, |b| {
                if self.bit(b, Self::F.pad)? {
                    Ok(())
                } else {
                    Err(b.field_error(Self::F.pad, invalid("alignment_bit", 0)))
                }
            })?;
            i += 1;
        }
        if reader.has_bits(1) {
            return Err(invalid("trailing_entropy_at_bit", self.position as i64));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::T81_1992, syntax = "Annex F.1.2", semantics = "Annex F.2.2")]
#[wire_scope(
    position,
    doc = "One bit of a magnitude, sign, or run-length extension."
)]
pub struct AdditionalBits {
    /// Unsigned bits before the JPEG sign extension or EOB-run bias.
    pub raw: u16,
    /// Logical bit count excluding physical stuffing.
    #[wire(skip)]
    pub width: u8,
    /// Physical bit range in the compressed image.
    #[wire(skip)]
    pub source: Range<usize>,
}

impl AdditionalBits {
    pub(super) fn read(b: &mut impl BitCursor, bits: &mut Bits, width: u8) -> DecodeResult<Self> {
        let start = bits.position();
        let mut raw = 0;
        for i in 0..width {
            raw = (raw << 1)
                | u16::from(
                    b.scope_indexed(Self::F.position, i.into(), |b| bits.bit(b, Self::F.raw))?,
                );
        }
        Ok(Self {
            raw,
            width,
            source: start..bits.position(),
        })
    }

    pub(super) fn signed(&self) -> i32 {
        let raw = i32::from(self.raw);
        if self.width != 0 && raw < (1 << (self.width - 1)) {
            raw - ((1 << self.width) - 1)
        } else {
            raw
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::T81_1992, syntax = "Annex G.1.2", semantics = "Annex G.2")]
pub struct Correction {
    /// Refinement bit of a previously transmitted coefficient.
    pub bit: bool,
    /// Coefficient position in zig-zag order.
    #[wire(skip)]
    pub index: u8,
    /// Physical bit position in the compressed image.
    #[wire(skip)]
    pub offset: usize,
}

impl Correction {
    pub(super) fn read(
        b: &mut impl BitCursor,
        bits: &mut Bits,
        index: usize,
    ) -> DecodeResult<Self> {
        let offset = bits.position();
        let bit = bits.bit(b, Self::F.bit)?;
        Ok(Self {
            bit,
            index: index as u8,
            offset,
        })
    }
}
