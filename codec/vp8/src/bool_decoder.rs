// Adapted from vp8-decoder 0.1.3. See decode/LICENSE-MIT and decode/NOTICE.
//! The boolean range decoder shared by VP8 (RFC 6386 §7) and VP9 (§9.2).
//! A literal or tree value is one syntax element. All its decisions advance
//! the very same range used by individually named flags.

use wire_codec::{ArithmeticTrace, ByteCursor, FieldSpec, ScopeSpec, SymbolScope, SyntaxValue};

/// The input may be a borrowed probe or an owned zero-copy partition.
pub struct Vp8BoolDecoder<B> {
    data: B,
    pos: usize,
    value: u64,
    count: i32,
    range: u32,
    normalized: usize,
    trace: ArithmeticTrace,
}

impl<B: AsRef<[u8]>> Vp8BoolDecoder<B> {
    pub fn new(data: B) -> Option<Self> {
        (!data.as_ref().is_empty()).then(|| Self::from_partition(data, ArithmeticTrace::default()))
    }

    pub fn from_partition(data: B, trace: ArithmeticTrace) -> Self {
        let mut d = Self {
            data,
            pos: 0,
            value: 0,
            count: -8,
            range: 255,
            normalized: 0,
            trace,
        };
        d.fill();
        d
    }

    fn fill(&mut self) {
        while self.count <= 48 {
            let Some(&byte) = self.data.as_ref().get(self.pos) else {
                // Zero padding in the comparison window is not a successful
                // read. Exhaustion is decided by normalization, not by refill.
                self.count = 0x4000_0000;
                break;
            };
            self.value |= u64::from(byte) << (48 - self.count);
            self.pos += 1;
            self.count += 8;
        }
    }

    /// The comparison window must retain eight real bits.
    #[inline]
    pub fn exhausted(&self) -> bool {
        self.normalized + 8 > self.data.as_ref().len() * 8
    }

    #[inline]
    fn decision(&mut self, prob: u8) -> bool {
        if self.count < 0 {
            self.fill();
        }
        let split = 1 + (((self.range - 1) * u32::from(prob)) >> 8);
        let threshold = u64::from(split) << 56;
        let bit = self.value >= threshold;
        if bit {
            self.range -= split;
            self.value -= threshold;
        } else {
            self.range = split;
        }
        let shift = self.range.leading_zeros() - 24;
        self.range <<= shift;
        self.value <<= shift;
        self.count -= shift as i32;
        self.normalized += shift as usize;
        bit
    }

    #[inline]
    fn record(&mut self, field: FieldSpec, value: SyntaxValue) {
        self.trace
            .symbol(field, value, self.normalized, self.exhausted());
    }

    #[inline]
    pub fn read(&mut self, field: FieldSpec, prob: u8) -> bool {
        let bit = self.decision(prob);
        self.record(field, SyntaxValue::Bool(bit));
        bit
    }

    #[inline]
    pub fn bit(&mut self, field: FieldSpec) -> bool {
        self.read(field, 128)
    }

    pub fn literal(&mut self, field: FieldSpec, bits: u32) -> u32 {
        let mut v = 0;
        for _ in 0..bits {
            v = (v << 1) | u32::from(self.decision(128));
        }
        self.record(field, SyntaxValue::UInt(u64::from(v)));
        v
    }

    pub fn tree(&mut self, field: FieldSpec, tree: &[i8], probs: &[u8]) -> u8 {
        let mut i = 0;
        loop {
            let prob = probs.get(i >> 1).copied().unwrap_or(128);
            let next = tree[i + usize::from(self.decision(prob))];
            if next <= 0 {
                let value = next.unsigned_abs();
                self.record(field, SyntaxValue::UInt(u64::from(value)));
                return value;
            }
            i = next as usize;
        }
    }

    pub fn enter(&mut self, scope: ScopeSpec, index: Option<u32>) -> SymbolScope {
        self.trace.enter(scope, index)
    }

    pub fn exit(&mut self, scope: SymbolScope) {
        self.trace.exit(scope);
    }

    pub fn invalid(&mut self, field: FieldSpec, reason: &'static str) {
        self.trace.invalid(field, reason);
    }

    pub fn finish(self, c: &mut impl ByteCursor) {
        c.finish_partition(self.trace);
    }
}
