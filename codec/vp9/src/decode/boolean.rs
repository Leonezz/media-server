//! VP9 §9.2 uses the VP8 boolean interval and an independent eight-bit
//! initialization window for each tile and for the compressed header.
use codec_vp8::bool_decoder::Vp8BoolDecoder;
use wire_codec::{ArithmeticTrace, ByteCursor, FieldSpec, ScopeSpec, SyntaxValue};

use super::{DecodeError, probabilities::Bin, syntax::Syntax};

pub(super) struct Bool<'a> {
    coder: Vp8BoolDecoder<&'a [u8]>,
    trace: ArithmeticTrace,
    max_shifts: usize,
}

pub(super) fn partition<T>(
    c: &mut impl ByteCursor,
    field: FieldSpec,
    index: Option<u32>,
    len: usize,
    read: impl FnOnce(&mut Bool<'_>) -> Result<T, DecodeError>,
) -> Result<T, DecodeError> {
    let (data, mut trace) = c.take_partition(field, index, len)?;
    let Some(coder) = Vp8BoolDecoder::new(data.as_ref()) else {
        trace.symbol(Syntax::F.marker, SyntaxValue::Incomplete, 0, true);
        c.finish_partition(trace);
        return Err(DecodeError::Truncated);
    };
    let mut b = Bool {
        coder,
        trace,
        max_shifts: (data.len() - 1).saturating_mul(8),
    };
    let result = if b.bit(Syntax::F.marker) {
        b.trace
            .invalid(Syntax::F.marker, "nonzero VP9 arithmetic marker");
        Err(DecodeError::Marker)
    } else {
        read(&mut b).and_then(|value| {
            b.check()?;
            let bits = b.coder.shifted_bits() + 8;
            let mut tail = data[bits / 8..].iter().copied();
            if tail.next().is_some_and(|byte| byte << (bits % 8) != 0) || tail.any(|byte| byte != 0)
            {
                return Err(DecodeError::Padding);
            }
            Ok(value)
        })
    };
    c.finish_partition(b.trace);
    result
}

impl Bool<'_> {
    #[inline]
    fn exhausted(&self) -> bool {
        self.coder.shifted_bits() > self.max_shifts || self.coder.exhausted()
    }

    pub fn check(&self) -> Result<(), DecodeError> {
        if self.exhausted() {
            Err(DecodeError::Truncated)
        } else {
            Ok(())
        }
    }

    pub fn scope<T>(
        &mut self,
        group: ScopeSpec,
        index: Option<u32>,
        read: impl FnOnce(&mut Self) -> T,
    ) -> T {
        let id = self.trace.enter(group, index);
        let value = read(self);
        self.trace.exit(id);
        value
    }

    #[inline]
    pub fn raw(&mut self, p: u8) -> bool {
        self.coder.read_bool(p)
    }

    #[inline]
    pub fn decision(&mut self, p: &mut Bin) -> bool {
        let bit = self.raw(p.value);
        p.count(bit);
        bit
    }

    #[inline]
    pub fn flag(&mut self, field: FieldSpec, p: u8) -> bool {
        let value = self.raw(p);
        self.trace.symbol(
            field,
            SyntaxValue::Bool(value),
            self.coder.shifted_bits(),
            self.exhausted(),
        );
        value
    }

    pub fn bit(&mut self, field: FieldSpec) -> bool {
        self.flag(field, 128)
    }

    pub fn binary(&mut self, field: FieldSpec, p: &mut Bin) -> bool {
        let bit = self.flag(field, p.value);
        p.count(bit);
        bit
    }

    pub fn literal(&mut self, field: FieldSpec, bits: u8) -> u8 {
        let value = self.coder.read_literal(bits) as u8;
        self.number(field, value)
    }

    pub fn number(&mut self, field: FieldSpec, value: u8) -> u8 {
        self.trace.symbol(
            field,
            SyntaxValue::UInt(u64::from(value)),
            self.coder.shifted_bits(),
            self.exhausted(),
        );
        value
    }

    /// An internal edge indexes the next pair, a leaf negates its value.
    pub fn tree(
        &mut self,
        field: FieldSpec,
        edges: &[[i8; 2]],
        mut decide: impl FnMut(&mut Self, usize) -> bool,
    ) -> u8 {
        let mut node = 0;
        loop {
            let next = edges[node][usize::from(decide(self, node))];
            if next <= 0 {
                return self.number(field, (-next) as u8);
            }
            node = next as usize;
        }
    }

    pub fn choice(&mut self, field: FieldSpec, edges: &[[i8; 2]], probs: &mut [Bin]) -> u8 {
        self.tree(field, edges, |b, node| b.decision(&mut probs[node]))
    }

    /// Right-branching trees, e.g. transform size, subpel fraction.
    pub fn ordinal(&mut self, field: FieldSpec, probs: &mut [Bin]) -> u8 {
        let mut value = 0;
        for p in probs {
            if !self.decision(p) {
                break;
            }
            value += 1;
        }
        self.number(field, value)
    }
}
