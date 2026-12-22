//! VP9 §9.2 uses the VP8 boolean interval and an independent eight-bit
//! initialization window for each tile and for the compressed header.
use codec_vp8::bool_decoder::Vp8BoolDecoder;
use wire_codec::{ArithmeticTrace, ByteCursor, FieldSpec, ScopeSpec, SyntaxValue};

use crate::superframe::{VP9_SUPERFRAME_MARKER_BITS, VP9_SUPERFRAME_MARKER_MASK};

use super::{DecodeError, probabilities::Bin, syntax::Syntax};

pub(super) struct Bool<'a> {
    coder: Vp8BoolDecoder<&'a [u8]>,
    trace: ArithmeticTrace,
    max_shifts: usize,
}

pub(super) fn partition<T, C: ByteCursor>(
    c: &mut C,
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
            // §9.2.3. The last eight bits in the decoder window belong
            // to the arithmetic code. Only subsequent bits are padding.
            let bits = b.position() + 8;
            let padding = &data[bits / 8..];
            let invalid = padding.split_first().is_some_and(|(&first, rest)| {
                first << (bits % 8) != 0 || rest.iter().any(|&v| v != 0)
            });
            let last_tile = index.is_some() && !c.has_remaining();
            let index_marker = last_tile
                && (data[len - 1] & VP9_SUPERFRAME_MARKER_MASK) == VP9_SUPERFRAME_MARKER_BITS;
            if C::TRACING {
                let offset = bits / 8;
                let next = padding.first().copied().unwrap_or_default();
                let window = u16::from_be_bytes([data[offset - 1], next]) >> (8 - bits % 8);
                b.trace.symbol(
                    Syntax::F.coder_tail,
                    SyntaxValue::UInt(u64::from(window as u8)),
                    bits,
                    false,
                );
                if !padding.is_empty() {
                    let value = if invalid {
                        SyntaxValue::BytesRange {
                            start: offset as u32,
                            len: padding.len() as u32,
                        }
                    } else {
                        SyntaxValue::UInt(0)
                    };
                    b.trace.symbol(Syntax::F.padding, value, len * 8, false);
                }
            }
            if invalid || index_marker {
                let tail = if padding.is_empty() {
                    Syntax::F.coder_tail
                } else {
                    Syntax::F.padding
                };
                b.trace.invalid(tail, "invalid VP9 arithmetic padding");
                return Err(DecodeError::Padding);
            }
            Ok(value)
        })
    };
    c.finish_partition(b.trace);
    result
}

impl Bool<'_> {
    /// Physical bits normalized within this partition, as charged to
    /// ArithmeticTrace. The eight-bit arithmetic window is lookahead.
    #[inline]
    pub fn position(&self) -> usize {
        self.coder.shifted_bits()
    }

    #[inline]
    fn exhausted(&self) -> bool {
        self.position() > self.max_shifts || self.coder.exhausted()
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
            self.position(),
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
            self.position(),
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
