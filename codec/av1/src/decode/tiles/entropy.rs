//! AV1 §8.2 range decoder. Only intervals removed by normalization advance
//! the reported bit position. The 15-bit lookahead may contain up to fourteen
//! virtual zero bits, leaving one real trailing bit at the end of the tile.
use wire_codec::{ArithmeticTrace, FieldSpec, SyntaxValue, WireSchema};

use super::{
    TileError,
    cdf::{Cdfs, Model},
};

#[derive(WireSchema)]
#[wire(spec = media_standards::AV1, syntax = "8.2")]
#[wire_transient(
    trailing_one_bit,
    domain = Fixed,
    doc = "Mandatory one bit marking the end of the arithmetic-coded tile data."
)]
#[wire_transient(
    padding_zero_bits,
    domain = Reserved,
    doc = "Zero bits padding the rest of the tile buffer after the trailing stop bit."
)]
struct End;

struct RangeDecoder<'a> {
    data: &'a [u8],
    pos: usize,
    range: u32,
    value: u32,
}

impl<'a> RangeDecoder<'a> {
    fn new(data: &'a [u8]) -> Self {
        let head = u16::from_be_bytes([
            data.first().copied().unwrap_or(0),
            data.get(1).copied().unwrap_or(0),
        ]);
        Self {
            data,
            pos: 0,
            range: 32768,
            value: u32::from(!head >> 1),
        }
    }

    /// Read the next n bits of the inverted window, n <= 15.
    #[inline]
    fn refill(&self, n: u32) -> u32 {
        let offset = self.pos + 15;
        let i = offset / 8;
        let word = if let Some(bytes) = self.data.get(i..i + 4) {
            u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]])
        } else {
            let mut tail = [0; 4];
            if let Some(bytes) = self.data.get(i..) {
                tail[..bytes.len()].copy_from_slice(bytes);
            }
            u32::from_be_bytes(tail)
        };
        (!word << (offset % 8)) >> (32 - n)
    }

    #[inline]
    fn decode(&mut self, thresholds: &[u16]) -> u8 {
        let scale = self.range >> 8;
        let mut upper = self.range;
        let mut symbol = 0;
        let mut lower = 0;
        for (i, &threshold) in thresholds.iter().enumerate() {
            let residual = (32768 - u32::from(threshold)) >> 6;
            let boundary = ((scale * residual) >> 1) + 4 * (thresholds.len() - i) as u32;
            if self.value >= boundary {
                lower = boundary;
                break;
            }
            symbol += 1;
            upper = boundary;
        }
        let width = upper - lower;
        let shift = width.leading_zeros() - 16;
        self.range = width << shift;
        self.value -= lower;
        if shift != 0 {
            self.value = (self.value << shift) | self.refill(shift);
            self.pos += shift as usize;
        }
        symbol
    }

    #[inline]
    fn literal(&mut self, n: usize) -> u32 {
        let mut value = 0;
        for _ in 0..n {
            value = value * 2 + u32::from(self.decode(&[16384]));
        }
        value
    }
}

pub(super) struct Entropy<'a> {
    decoder: RangeDecoder<'a>,
    pub(super) tables: Cdfs,
    update: bool,
    pub(super) trace: &'a mut ArithmeticTrace,
}

impl<'a> Entropy<'a> {
    pub(super) fn new(
        bytes: &'a [u8],
        tables: Cdfs,
        update: bool,
        trace: &'a mut ArithmeticTrace,
    ) -> Self {
        Self {
            decoder: RangeDecoder::new(bytes),
            tables,
            update,
            trace,
        }
    }

    /// Normalized bits consumed by the arithmetic coder, excluding lookahead.
    #[inline]
    pub(super) fn position(&self) -> usize {
        self.decoder.pos
    }

    #[inline]
    fn record(&mut self, field: FieldSpec, value: SyntaxValue) -> Result<(), TileError> {
        let bit = self.decoder.data.len() * 8;
        let pos = self.position();
        let exhausted = pos >= bit;
        self.trace.symbol(field, value, pos, exhausted);
        if exhausted {
            Err(TileError::Truncated { bit })
        } else {
            Ok(())
        }
    }

    pub(super) fn invalid(&mut self, field: FieldSpec, message: &'static str) -> TileError {
        self.trace.invalid(field, message);
        TileError::Invalid(message)
    }

    #[inline]
    fn adaptive(&mut self, model: Model, context: usize) -> Result<u8, TileError> {
        let row = self.tables.row(model, context)?;
        let (count, thresholds) = row.split_last_mut().expect("nonempty CDF");
        let symbol = self.decoder.decode(thresholds);
        if self.update {
            let shift =
                4 + (*count > 15) as u32 + (*count > 31) as u32 + (thresholds.len() >= 3) as u32;
            let (before, after) = thresholds.split_at_mut(symbol as usize);
            for t in before {
                *t -= *t >> shift;
            }
            for t in after {
                *t += (32768 - *t) >> shift;
            }
            *count = (*count + 1).min(32);
        }
        Ok(symbol)
    }

    #[inline]
    pub(super) fn symbol(
        &mut self,
        field: FieldSpec,
        model: Model,
        context: usize,
    ) -> Result<u8, TileError> {
        let value = self.adaptive(model, context)?;
        self.record(field, SyntaxValue::UInt(value.into()))?;
        Ok(value)
    }

    #[inline]
    pub(super) fn flag(
        &mut self,
        field: FieldSpec,
        model: Model,
        context: usize,
    ) -> Result<bool, TileError> {
        let value = self.adaptive(model, context)? != 0;
        self.record(field, SyntaxValue::Bool(value))?;
        Ok(value)
    }

    /// The frame edge restricts partition choices to a temporary binary CDF.
    /// Neither the full partition CDF nor any other model is adapted.
    pub(super) fn edge_split(
        &mut self,
        field: FieldSpec,
        model: Model,
        context: usize,
        horizontal: bool,
    ) -> Result<bool, TileError> {
        let row = self.tables.row(model, context)?;
        let mut sum = 0;
        let mut last = 0;
        for (i, &threshold) in row.iter().enumerate() {
            let end = if i + 1 == row.len() { 32768 } else { threshold };
            if if horizontal {
                matches!(i, 2 | 3 | 4 | 6 | 7 | 9)
            } else {
                matches!(i, 1 | 3 | 4 | 5 | 6 | 8)
            } {
                sum += end - last;
            }
            last = end;
        }
        let value = self.decoder.decode(&[32768 - sum]) != 0;
        self.record(field, SyntaxValue::Bool(value))?;
        Ok(value)
    }

    pub(super) fn bit(&mut self, field: FieldSpec) -> Result<bool, TileError> {
        let value = self.decoder.decode(&[16384]) != 0;
        self.record(field, SyntaxValue::Bool(value))?;
        Ok(value)
    }

    pub(super) fn literal(&mut self, field: FieldSpec, n: usize) -> Result<u32, TileError> {
        debug_assert!(n <= 32);
        let value = self.decoder.literal(n);
        self.record(field, SyntaxValue::UInt(value.into()))?;
        Ok(value)
    }

    /// Non-symmetric code with n possible values.
    pub(super) fn ns(&mut self, field: FieldSpec, n: u32) -> Result<u32, TileError> {
        debug_assert!(n > 0);
        let width = n.ilog2();
        let cutoff = (2 << width) - n;
        let head = self.decoder.literal(width as usize);
        let value = if head < cutoff {
            head
        } else {
            2 * head - cutoff + self.decoder.literal(1)
        };
        self.record(field, SyntaxValue::UInt(value.into()))?;
        Ok(value)
    }

    pub(super) fn finish(&mut self) -> Result<(), TileError> {
        let f = &End::F;
        let data = self.decoder.data;
        let pos = self.position();
        let Some(byte) = data.get(pos / 8) else {
            self.trace
                .symbol(f.trailing_one_bit, SyntaxValue::Incomplete, pos, true);
            return Err(TileError::Truncated {
                bit: data.len() * 8,
            });
        };
        let one = (byte << (pos % 8)) & 128 != 0;
        self.trace
            .symbol(f.trailing_one_bit, SyntaxValue::Bool(one), pos + 1, false);
        if !one {
            return Err(self.invalid(f.trailing_one_bit, "expected AV1 tile trailing one bit"));
        }
        let start = pos + 1;
        if start == data.len() * 8 {
            return Ok(());
        }
        for (i, &byte) in data.iter().enumerate().skip(start / 8) {
            let mask = if i == start / 8 {
                u8::MAX >> (start % 8)
            } else {
                u8::MAX
            };
            let extra = byte & mask;
            if extra != 0 {
                let end = i * 8 + extra.leading_zeros() as usize + 1;
                self.trace
                    .symbol(f.padding_zero_bits, SyntaxValue::UInt(1), end, false);
                return Err(
                    self.invalid(f.padding_zero_bits, "expected zero padding after AV1 tile")
                );
            }
        }
        self.trace.symbol(
            f.padding_zero_bits,
            SyntaxValue::UInt(0),
            data.len() * 8,
            false,
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_bit_is_after_normalized_symbols_not_lookahead() {
        for (input, expected) in [
            (&[0x80][..], Ok(())),
            (&[0x80, 0, 0][..], Ok(())),
            (&[][..], Err(TileError::Truncated { bit: 0 })),
            (
                &[0x40][..],
                Err(TileError::Invalid("expected AV1 tile trailing one bit")),
            ),
            (
                &[0x80, 0x01][..],
                Err(TileError::Invalid("expected zero padding after AV1 tile")),
            ),
        ] {
            let mut trace = ArithmeticTrace::default();
            let result = Entropy::new(input, Cdfs::new(0), true, &mut trace).finish();
            assert_eq!(result, expected);
        }
    }

    #[test]
    fn adaptation_uses_symbol_count_and_can_be_disabled() {
        let mut trace = ArithmeticTrace::default();
        let mut r = Entropy::new(&[0; 16], Cdfs::new(0), true, &mut trace);
        let t = r.tables.row(Model::Skip, 0).unwrap()[0];
        let mut expected = t;
        for n in 0..36 {
            let shift = match n {
                0..=15 => 4,
                16..=31 => 5,
                _ => 6,
            };
            expected += (32768 - expected) >> shift;
            assert_eq!(r.adaptive(Model::Skip, 0).unwrap(), 0);
            assert_eq!(
                r.tables.row(Model::Skip, 0).unwrap(),
                &[expected, (n + 1).min(32)]
            );
        }
        let mut r = Entropy::new(&[0; 16], Cdfs::new(0), false, &mut trace);
        assert_eq!(r.adaptive(Model::Skip, 0).unwrap(), 0);
        assert_eq!(r.tables.row(Model::Skip, 0).unwrap(), &[t, 0]);
    }

    #[test]
    fn raw_bits_use_a_fresh_cdf_and_the_last_real_bit_is_reserved() {
        let mut trace = ArithmeticTrace::default();
        let mut r = Entropy::new(&[0x40], Cdfs::new(0), false, &mut trace);
        assert!(!r.bit(End::F.trailing_one_bit).unwrap());
        assert_eq!(r.decoder.pos, 2);
        assert_eq!(r.decoder.range, 65520);
        assert_eq!(
            r.literal(End::F.padding_zero_bits, 7),
            Err(TileError::Truncated { bit: 8 })
        );
    }
}
