//! Arithmetic symbols advance in decoding order. The CELT side bits
//! advance backwards, starting at the last bit of the main frame (which
//! can precede a redundant CELT frame). Record both in one physical order
//! once the size of the main frame is known.
use wire_codec::{ArithmeticTrace, FieldSpec, ScopeSpec, SyntaxValue, WireSchema};

#[derive(WireSchema)]
#[wire(
    doc = "Opus range-coded bitstream layout partitioning forward arithmetic symbols and backward raw side bits.",
    spec = media_standards::RFC6716,
    syntax = "4.1",
    semantics = "4.1"
)]
#[wire_scope(
    range_coded,
    doc = "Forward-coded arithmetic range decoder symbol stream starting at byte 0 of the frame.",
    syntax = "4.1.2",
    semantics = "4.1.2"
)]
#[wire_scope(
    raw_bits,
    doc = "Backward-packed raw side bits read LSB-first from the end of the main frame.",
    syntax = "4.1.4",
    semantics = "4.1.4"
)]
#[wire_transient(
    symbol,
    local,
    doc = "Fallback field handle for an untagged arithmetic symbol in the range decoder trace."
)]
#[wire_transient(
    termination_and_padding,
    doc = "Remaining unused bits between the final normalized range-coded symbol and the raw-bit tail.",
    note = "May contain range-coder termination bits or trailing zero padding.",
    semantics = "4.1.2"
)]
#[wire_transient(
    unparsed,
    local,
    doc = "Unconsumed bits remaining in the range-coded region when decoding aborts on an error.",
    note = "Local inspector placeholder preserving physical byte coverage after a decode failure."
)]
struct Entropy;

#[derive(Debug)]
struct Symbol {
    field: FieldSpec,
    group: (ScopeSpec, u32),
    value: SyntaxValue,
    boundary: usize,
}

#[derive(Debug)]
pub(super) struct Log {
    pub(super) field: FieldSpec,
    pub(super) group: (ScopeSpec, u32),
    front: Vec<Symbol>,
    tail: Vec<Symbol>,
    invalid_raw: Option<&'static str>,
    invalid_front: Option<&'static str>,
}

impl Log {
    pub(super) fn new() -> Self {
        Self {
            field: Entropy::F.symbol,
            group: (Entropy::F.range_coded, 0),
            front: Vec::new(),
            tail: Vec::new(),
            invalid_raw: None,
            invalid_front: None,
        }
    }

    pub(super) fn decision(&mut self, value: SyntaxValue, end: usize) {
        self.front.push(Symbol {
            field: self.field,
            group: self.group,
            value,
            boundary: end,
        });
    }

    pub(super) fn prefix(&mut self, bits: u32) {
        if let Some(symbol) = self.front.last_mut() {
            symbol.boundary = bits as usize;
        }
    }

    pub(super) fn raw(&mut self, value: u32, offset: u32) {
        self.tail.push(Symbol {
            field: self.field,
            group: self.group,
            value: SyntaxValue::UInt(value.into()),
            boundary: offset as usize,
        });
    }

    pub(super) fn reject_raw(&mut self, message: &'static str) {
        self.invalid_raw = Some(message);
    }

    pub(super) fn reject_front(&mut self, message: &'static str) {
        self.invalid_front = Some(message);
    }

    pub(super) fn write(
        self,
        trace: &mut ArithmeticTrace,
        base: usize,
        bits: usize,
        raw: usize,
        complete: bool,
    ) {
        let coded_end = bits - raw;
        let mut used = 0;
        let mut remaining = self.front.len();
        for group in self.front.chunk_by(|a, b| a.group == b.group) {
            let (scope, index) = group[0].group;
            let section = trace.enter(scope, Some(index));
            for entry in group {
                // Final normalization can shift implicit zeroes. It may
                // never claim physical bits that belong to the raw tail.
                used = used.max(entry.boundary.min(coded_end));
                trace.symbol(entry.field, entry.value.clone(), base + used, false);
                remaining -= 1;
                if remaining == 0
                    && let Some(message) = self.invalid_front
                {
                    trace.invalid(entry.field, message);
                }
            }
            trace.exit(section);
        }
        if used < coded_end {
            let field = if complete {
                Entropy::F.termination_and_padding
            } else {
                Entropy::F.unparsed
            };
            trace.symbol(
                field,
                SyntaxValue::BytesRange {
                    start: ((base + used) / 8) as u32,
                    len: ((base + coded_end).div_ceil(8) - (base + used) / 8) as u32,
                },
                base + coded_end,
                false,
            );
        }
        if !self.tail.is_empty() {
            let tail = trace.enter(Entropy::F.raw_bits, None);
            let mut invalid = self.invalid_raw;
            for group in self.tail.chunk_by(|a, b| a.group == b.group).rev() {
                let (scope, index) = group[0].group;
                let section = trace.enter(scope, Some(index));
                for entry in group.iter().rev() {
                    trace.symbol(
                        entry.field,
                        entry.value.clone(),
                        base + bits - entry.boundary,
                        false,
                    );
                    // On failure the last raw read is first in physical order.
                    if let Some(message) = invalid.take() {
                        trace.invalid(entry.field, message);
                    }
                }
                trace.exit(section);
            }
            trace.exit(tail);
        }
    }
}
