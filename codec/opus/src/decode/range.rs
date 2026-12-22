//! RFC 6716 §4.1. The arithmetic code reads from the front with up to
//! 31 bits of lookahead. Raw low bits are read from the opposite end.
//! The two *reads* may overlap. Only the entropy cost counts against the
//! budget, and lookahead past the end of this frame always sees zeroes.

mod trace;

use wire_codec::{ArithmeticTrace, FieldSpec, ScopeSpec, SyntaxValue};

use super::DecodeError;
use trace::Log;

#[derive(Debug)]
pub(super) struct RangeDecoder<'a> {
    input: &'a [u8],
    next: usize,
    raw: u32,
    width: u32,
    distance: u32,
    symbols: u32,
    log: Option<Box<Log>>,
}

type Result<T> = std::result::Result<T, DecodeError>;

impl<'a> RangeDecoder<'a> {
    pub(super) fn new(input: &'a [u8]) -> Self {
        let mut state = Self {
            input,
            next: 1,
            raw: 0,
            width: 128,
            distance: 127 - u32::from(input.first().copied().unwrap_or(0) >> 1),
            symbols: 0,
            log: None,
        };
        state.normalize();
        state
    }

    pub(super) fn trace(&mut self) {
        self.log = Some(Box::new(Log::new()));
    }

    pub(super) fn field(&mut self, field: FieldSpec) {
        if let Some(log) = &mut self.log {
            log.field = field;
        }
    }

    pub(super) fn group(&mut self, scope: ScopeSpec, index: u32) {
        if let Some(log) = &mut self.log {
            log.group = (scope, index);
        }
    }

    pub(super) fn finish(&mut self, trace: &mut ArithmeticTrace, base: usize, complete: bool) {
        if let Some(log) = self.log.take() {
            log.write(trace, base, self.storage() * 8, self.raw as usize, complete);
        }
    }

    fn normalize(&mut self) {
        while self.width <= 1 << 23 {
            let high = self.input.get(self.next - 1).copied().unwrap_or(0) << 7;
            let low = self.input.get(self.next).copied().unwrap_or(0) >> 1;
            self.distance = ((self.distance << 8) | u32::from(!(high | low))) & 0x7fff_ffff;
            self.width <<= 8;
            self.next += 1;
        }
    }

    pub(super) fn range(&self) -> u32 {
        self.width
    }

    pub(super) fn storage(&self) -> usize {
        self.input.len()
    }

    pub(super) fn raw_bits(&self) -> u32 {
        self.raw
    }

    pub(super) fn symbols(&self) -> u32 {
        self.symbols
    }

    /// Split off the independent transition frame before CELT allocation.
    /// The SILK arithmetic lookahead already buffered is intentionally kept.
    pub(super) fn remove_suffix(&mut self, len: usize) -> Result<&'a [u8]> {
        let at = self.input.len().checked_sub(len);
        let invalid = match at {
            None => Some("invalid redundancy size"),
            Some(n) if self.raw != 0 || self.tell() > n as u32 * 8 => {
                Some("redundancy overlaps the main frame")
            }
            Some(_) => None,
        };
        if let Some(message) = invalid {
            if let Some(log) = &mut self.log {
                log.reject_front(message);
            }
            return Err(DecodeError::Invalid(message));
        }
        let at = self.input.len() - len;
        let (prefix, suffix) = self.input.split_at(at);
        self.input = prefix;
        Ok(suffix)
    }

    pub(super) fn decode(&self, ft: u32) -> Result<u32> {
        if !(1..=65535).contains(&ft) {
            return Err(DecodeError::Invalid("invalid entropy alphabet"));
        }
        Ok(ft.saturating_sub(1 + self.distance / (self.width / ft)))
    }

    pub(super) fn update(&mut self, fl: u32, fh: u32, ft: u32) -> Result<()> {
        self.interval(fl, fh, ft, SyntaxValue::UInt(fl.into()))
    }

    pub(super) fn update_value(&mut self, fl: u32, fh: u32, ft: u32, value: i32) -> Result<()> {
        self.interval(fl, fh, ft, SyntaxValue::Int(value.into()))
    }

    fn interval(&mut self, fl: u32, fh: u32, ft: u32, value: SyntaxValue) -> Result<()> {
        if fl >= fh || fh > ft || ft > 65535 {
            return Err(DecodeError::Invalid("invalid entropy interval"));
        }
        let quantum = self.width / ft;
        let offset = (ft - fh) * quantum;
        let width = if fl == 0 {
            self.width - offset
        } else {
            (fh - fl) * quantum
        };
        if !(offset..offset + width).contains(&self.distance) {
            return Err(DecodeError::Invalid("entropy interval excludes symbol"));
        }
        self.distance -= offset;
        self.width = width;
        self.symbols += 1;
        self.normalize();
        if let Some(log) = &mut self.log {
            // The first four byte fetches initialize the lookahead.
            log.decision(value, (self.next - 4) * 8);
        }
        Ok(())
    }

    /// The initial uniform VAD and LBRR flags are also literal prefix bits
    /// (RFC 6716 §4.2.3). They can be located without any read-ahead.
    pub(super) fn header_bit(&mut self) -> Result<bool> {
        let flag = self.bit_logp(1)?;
        if let Some(log) = &mut self.log {
            log.prefix(self.symbols);
        }
        Ok(flag)
    }

    pub(super) fn bit_logp(&mut self, logp: u32) -> Result<bool> {
        if !(1..=15).contains(&logp) {
            return Err(DecodeError::Invalid("invalid bit probability"));
        }
        let ft = 1 << logp;
        let set = self.distance < self.width >> logp;
        if set {
            self.interval(ft - 1, ft, ft, SyntaxValue::Bool(true))?;
        } else {
            self.interval(0, ft - 1, ft, SyntaxValue::Bool(false))?;
        }
        Ok(set)
    }

    pub(super) fn icdf(&mut self, icdf: &[u8], ftb: u32) -> Result<usize> {
        if ftb > 8 || icdf.last() != Some(&0) {
            return Err(DecodeError::Invalid("invalid inverse CDF"));
        }
        let total = 1 << ftb;
        let value = self.decode(total)?;
        let mut lo = 0;
        for (i, &remaining) in icdf.iter().enumerate() {
            let Some(hi) = total.checked_sub(u32::from(remaining)) else {
                return Err(DecodeError::Invalid("invalid inverse CDF entry"));
            };
            if value < hi {
                self.interval(lo, hi, total, SyntaxValue::UInt(i as u64))?;
                return Ok(i);
            }
            lo = hi;
        }
        Err(DecodeError::Invalid("missing inverse CDF entry"))
    }

    /// PDFs in the tables are frequency counts. Retain their original
    /// denominator, even for a model that could be reduced to smaller terms.
    pub(super) fn cdf(&mut self, pdf: &[u16]) -> Result<usize> {
        let total: u32 = pdf.iter().copied().map(u32::from).sum();
        let value = self.decode(total)?;
        let mut lo = 0;
        for (i, &mass) in pdf.iter().enumerate() {
            let hi = lo + u32::from(mass);
            if value < hi {
                self.interval(lo, hi, total, SyntaxValue::UInt(i as u64))?;
                return Ok(i);
            }
            lo = hi;
        }
        Err(DecodeError::Invalid("missing PDF entry"))
    }

    pub(super) fn bits(&mut self, n: u32) -> Result<u32> {
        if n > 32 {
            return Err(DecodeError::Invalid("raw field exceeds 32 bits"));
        }
        let available = self.input.len() as u32 * 8;
        let used = self.raw + n;
        if used > available {
            return Err(DecodeError::BitBudget { used, available });
        }
        let mut value = 0;
        let start = self.raw;
        while self.raw < used {
            let byte = self.input[self.input.len() - 1 - self.raw as usize / 8];
            let offset = self.raw % 8;
            let width = (8 - offset).min(used - self.raw);
            let part = u32::from(byte >> offset) & ((1 << width) - 1);
            value |= part << (self.raw - start);
            self.raw += width;
        }
        if n != 0
            && let Some(log) = &mut self.log
        {
            log.raw(value, start);
        }
        Ok(value)
    }

    pub(super) fn uint(&mut self, ft: u32) -> Result<u32> {
        let last = ft
            .checked_sub(1)
            .ok_or(DecodeError::Invalid("empty uniform alphabet"))?;
        let raw = (32 - last.leading_zeros()).saturating_sub(8);
        let total = (last >> raw) + 1;
        let high = self.decode(total)?;
        self.update(high, high + 1, total)?;
        let value = (high << raw) | self.bits(raw)?;
        if value >= ft {
            let message = "uniform value outside alphabet";
            if let Some(log) = &mut self.log {
                log.reject_raw(message);
            }
            return Err(DecodeError::Invalid(message));
        }
        Ok(value)
    }

    fn total(&self) -> u32 {
        self.next as u32 * 8 + 1 + self.raw
    }

    pub(super) fn tell(&self) -> u32 {
        self.total() - (32 - self.width.leading_zeros())
    }

    pub(super) fn tell_frac(&self) -> u32 {
        let mut precision = 32 - self.width.leading_zeros();
        let mut mantissa = self.width >> (precision - 16);
        for _ in 0..3 {
            let squared = (mantissa * mantissa) >> 15;
            let high = squared >> 16;
            precision = precision * 2 + high;
            mantissa = squared >> high;
        }
        self.total() * 8 - precision
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_decisions_and_backward_raw_bits_share_lookahead_only() {
        let mut code = RangeDecoder::new(&[0b1010_0110, 0b1100_0101, 0b1001_1010]);
        assert_eq!(
            (code.tell(), code.tell_frac(), code.range()),
            (1, 8, 1 << 31)
        );
        assert!(code.bit_logp(1).unwrap());
        assert_eq!(code.icdf(&[2, 1, 0], 2).unwrap(), 0);
        assert_eq!(code.cdf(&[0, 1, 1, 1, 1]).unwrap(), 3);
        assert_eq!(code.uint(16).unwrap(), 6);
        assert_eq!(code.symbols(), 4);
        assert_eq!(code.bits(3).unwrap(), 2);
        assert_eq!(code.bits(9).unwrap(), 0b0101_10011);
        assert_eq!(
            (code.raw_bits(), code.tell(), code.tell_frac()),
            (12, 21, 168)
        );
        assert!(matches!(code.bits(13), Err(DecodeError::BitBudget { .. })));
        assert_eq!(code.bits(4).unwrap(), 12);
    }

    #[test]
    fn fractional_accounting_and_interval_guards() {
        let mut code = RangeDecoder::new(&[0, 0, 0, 0, 0, 0]);
        assert_eq!(code.uint(3).unwrap(), 0);
        assert_eq!(code.tell_frac(), 21);
        assert!(code.update(1, 2, 2).is_err());
        assert!(code.update(0, 0, 0).is_err());
        assert!(code.decode(0).is_err());
        assert!(code.uint(0).is_err());
        assert!(code.remove_suffix(6).is_err());
        assert_eq!(code.remove_suffix(2).unwrap(), &[0, 0]);
        assert_eq!(code.storage(), 4);
        for _ in 0..500 {
            assert_eq!(code.tell_frac().div_ceil(8), code.tell());
            assert_eq!(code.uint(251).unwrap(), 0);
        }
    }
}
