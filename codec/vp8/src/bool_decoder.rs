//! VP8 boolean arithmetic decoder (RFC 6386 §7). The top byte selects
//! the interval. The second byte is lookahead, never charged to a symbol
//! until normalization shifts it into the active interval.

use wire_codec::{ArithmeticTrace, ByteCursor, FieldSpec, SyntaxValue};

pub struct Vp8BoolDecoder<B> {
    input: B,
    range: u32,
    value: u32,
    shifted: usize,
    short: bool,
    trace: ArithmeticTrace,
}

impl<B: AsRef<[u8]>> Vp8BoolDecoder<B> {
    pub fn new(input: B) -> Option<Self> {
        (!input.as_ref().is_empty())
            .then(|| Self::from_partition(input, ArithmeticTrace::default()))
    }

    pub(crate) fn from_partition(input: B, trace: ArithmeticTrace) -> Self {
        let bytes = input.as_ref();
        let value = u16::from_be_bytes([
            bytes.first().copied().unwrap_or(0),
            bytes.get(1).copied().unwrap_or(0),
        ]);
        Self {
            input,
            range: 255,
            value: value.into(),
            shifted: 0,
            short: false,
            trace,
        }
    }

    /// A partial probe may read the first two keyframe flags from one
    /// byte. For a complete partition every decision needs eight real
    /// bits in the active window, even when implicit zeros would agree.
    pub fn exhausted(&self) -> bool {
        self.short
    }

    /// Normalization shifts since initialization. Codecs sharing this coder
    /// can trace their own symbols and enforce their partition padding rules.
    pub fn shifted_bits(&self) -> usize {
        self.shifted
    }

    #[inline]
    pub fn read_bool(&mut self, prob: u8) -> bool {
        let bytes = self.input.as_ref();
        self.short |= self.shifted.div_ceil(8) >= bytes.len();
        let split = 1 + (((self.range - 1) * u32::from(prob)) >> 8);
        let one = self.value >= split << 8;
        if one {
            self.range -= split;
            self.value -= split << 8;
        } else {
            self.range = split;
        }
        while self.range < 128 {
            self.range <<= 1;
            self.value <<= 1;
            self.shifted += 1;
            if self.shifted.is_multiple_of(8) {
                // Only the lookahead byte may be padded. The check before
                // the next decision records the first missing active bit.
                if let Some(&next) = bytes.get(1 + self.shifted / 8) {
                    self.value |= u32::from(next);
                }
            }
        }
        one
    }

    pub fn read_literal(&mut self, n: u8) -> u32 {
        (0..n).fold(0, |value, _| (value << 1) | u32::from(self.read_bool(128)))
    }

    #[inline]
    pub(crate) fn bit(&mut self, field: FieldSpec) -> bool {
        self.flag(field, 128)
    }

    #[inline]
    pub(crate) fn flag(&mut self, field: FieldSpec, probability: u8) -> bool {
        let bit = self.read_bool(probability);
        self.trace
            .symbol(field, SyntaxValue::Bool(bit), self.shifted, self.short);
        bit
    }

    pub(crate) fn finish(self, c: &mut impl ByteCursor) {
        c.finish_partition(self.trace);
    }
}

#[cfg(feature = "decode")]
impl<B: AsRef<[u8]>> Vp8BoolDecoder<B> {
    pub(crate) fn literal(&mut self, field: FieldSpec, n: u8) -> u8 {
        let v = self.read_literal(n) as u8;
        self.number(field, v)
    }

    /// RFC 6386 §8. Each row is a decision, positive edges name another
    /// row and non-positive edges terminate at the negated syntax value.
    pub(crate) fn choice(
        &mut self,
        field: FieldSpec,
        probabilities: &[u8],
        tree: &[[i8; 2]],
    ) -> u8 {
        let mut row = 0;
        loop {
            let next = tree[row][usize::from(self.read_bool(probabilities[row]))];
            if next <= 0 {
                return self.number(field, (-next) as u8);
            }
            row = next as usize;
        }
    }

    fn number(&mut self, field: FieldSpec, v: u8) -> u8 {
        self.trace
            .symbol(field, SyntaxValue::UInt(v.into()), self.shifted, self.short);
        v
    }

    pub(crate) fn invalid(&mut self, field: FieldSpec, reason: &'static str) {
        self.trace.invalid(field, reason);
    }

    pub(crate) fn scope<T>(
        &mut self,
        group: wire_codec::ScopeSpec,
        index: Option<u32>,
        read: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let scope = self.trace.enter(group, index);
        let result = read(self);
        self.trace.exit(scope);
        result
    }
}
