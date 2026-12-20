//! Position tracking for arithmetic coders. The codec owns the probability
//! model, refill window, validation and normalization. A symbol owns the
//! bits shifted out during normalization, never the lookahead it shares
//! with later symbols. A valid symbol can therefore occupy zero bits.
use std::collections::HashMap;

use super::{
    BitCoding, BitOrder, BitPos, BitSpan, FieldSpec, NodeId, NodeStatus, ScopeSpec, SyntaxTree,
    SyntaxValue, tree::SyntaxTreeBuilder,
};

#[derive(crate::WireSchema)]
#[wire(name = "symbols")]
#[wire_transient(coder_tail)]
struct Symbols;

/// Detached from the byte cursor because partitions can be decoded in
/// interleaved order. Return it to the same cursor with finish_partition.
/// The ordinary path carries only a null pointer.
#[derive(Default)]
#[must_use]
pub struct ArithmeticTrace(Option<Box<Partition>>);

struct Partition {
    parent: NodeId,
    start_byte: u32,
    limit: usize,
    pos: usize,
    builder: SyntaxTreeBuilder,
    failure: Option<NodeStatus>,
}

/// Opaque handle for a group of symbols, closed by [ArithmeticTrace::exit].
#[must_use]
pub struct SymbolScope(Option<(NodeId, NodeId, usize)>);

impl ArithmeticTrace {
    pub(super) fn new(parent: NodeId, start: usize, len: usize) -> Self {
        Self(Some(Box::new(Partition {
            parent,
            start_byte: start as u32,
            limit: len.saturating_mul(8),
            pos: 0,
            builder: SyntaxTreeBuilder::with_root(Symbols::SCHEMA.root, BitOrder::Msb0),
            failure: None,
        })))
    }

    #[inline]
    fn active(&mut self) -> Option<&mut Partition> {
        self.0
            .as_deref_mut()
            .filter(|p| p.failure.is_none() && !p.builder.output_omitted())
    }

    /// Group symbols at their actual read position, e.g. one transform.
    pub fn enter(&mut self, scope: ScopeSpec, index: Option<u32>) -> SymbolScope {
        SymbolScope(self.active().map(|p| {
            let id = p
                .builder
                .enter_scope(scope.descriptor(), index, pos(p.pos), BitOrder::Msb0);
            (p.parent, id, p.pos)
        }))
    }

    pub fn exit(&mut self, scope: SymbolScope) {
        if let (Some(p), Some((parent, id, start))) = (&mut self.0, scope.0) {
            if p.parent != parent || p.pos < start {
                p.trace_error("symbol scope belongs to another partition");
                return;
            }
            p.builder
                .exit_scope(id, pos(p.pos), width(p.pos - start), p.failure);
        }
    }

    /// Record the typed decoded value at the cumulative normalized bit count
    /// relative to the partition. Report exhaustion on the first read that
    /// needs unavailable input, even when the implementation pads its window.
    #[inline]
    pub fn symbol(
        &mut self,
        field: FieldSpec,
        value: SyntaxValue,
        end_bits: usize,
        exhausted: bool,
    ) {
        if let Some(p) = self.active() {
            p.record(field, BitCoding::Arithmetic, value, end_bits, exhausted);
        }
    }

    /// A literal bit following an arithmetic payload. Its position is
    /// already known from the cumulative normalization count.
    pub fn raw_bit(&mut self, field: FieldSpec, value: bool) {
        if let Some(p) = self.active() {
            p.record(
                field,
                BitCoding::Flag,
                SyntaxValue::Bool(value),
                p.pos.saturating_add(1),
                false,
            );
        }
    }

    /// Fixed-width termination fields use the original, uncompressed bits.
    pub fn raw_bits(&mut self, field: FieldSpec, n: u8, value: u64) {
        if let Some(p) = self.active() {
            p.record(
                field,
                BitCoding::Bits(n),
                SyntaxValue::UInt(value),
                p.pos.saturating_add(usize::from(n)),
                false,
            );
        }
    }

    /// Mark a semantic constraint on the most recent matching field.
    pub fn invalid(&mut self, field: FieldSpec, message: &'static str) {
        if let Some(p) = self.active() {
            p.builder.invalidate_field(field, message.to_owned());
            p.failure = Some(NodeStatus::Invalid);
        }
    }

    pub(super) fn finish(self) -> Option<(NodeId, u32, SyntaxTree)> {
        let mut p = *self.0?;
        if p.failure.is_none() && p.pos < p.limit && !p.builder.output_omitted() {
            let span = p.span(p.limit);
            let bytes = span.byte_range();
            p.builder.push_node(
                Symbols::F.coder_tail.descriptor(),
                None,
                span,
                BitCoding::Blob,
                SyntaxValue::BytesRange {
                    start: bytes.start as u32,
                    len: bytes.len() as u32,
                },
                None,
                NodeStatus::Ok,
            );
        }
        let result = match p.failure {
            Some(NodeStatus::Truncated) => Err("truncated arithmetic partition"),
            Some(_) => Err("invalid arithmetic partition"),
            None => Ok(()),
        };
        let mut tree = p.builder.finish(pos(p.limit), width(p.limit), result).tree;
        // Repeated syntax elements (e.g. a run of coefficient decisions)
        // have unambiguous paths, including the first occurrence.
        index_repetitions(&mut tree);
        Some((p.parent, p.start_byte, tree))
    }
}

fn pos(bits: usize) -> BitPos {
    BitPos::from_total_bits(0, bits)
}

fn width(bits: usize) -> u32 {
    u32::try_from(bits).unwrap_or(u32::MAX)
}

impl Partition {
    fn trace_error(&mut self, message: &'static str) {
        self.builder
            .push_diagnostic(NodeId(0), self.span(self.pos), message.into());
        self.failure = Some(NodeStatus::Invalid);
    }

    fn span(&self, end: usize) -> BitSpan {
        BitSpan {
            start: pos(self.pos),
            end: pos(end),
            effective_bits: width(end - self.pos),
            bit_order: BitOrder::Msb0,
        }
    }

    fn record(
        &mut self,
        field: FieldSpec,
        coding: BitCoding,
        value: SyntaxValue,
        end: usize,
        exhausted: bool,
    ) {
        if end < self.pos {
            self.trace_error("non-monotonic arithmetic symbol position");
            return;
        }
        let truncated = exhausted || end > self.limit;
        let end = if truncated { self.limit } else { end };
        let span = self.span(end);
        self.pos = end;
        let (value, status) = if truncated {
            (SyntaxValue::Incomplete, NodeStatus::Truncated)
        } else {
            (value, NodeStatus::Ok)
        };
        let id =
            self.builder
                .push_node(field.descriptor(), None, span, coding, value, None, status);
        if truncated {
            self.failure = Some(status);
            self.builder
                .push_diagnostic(id, span, "truncated arithmetic symbol".into());
        }
    }
}

fn index_repetitions(tree: &mut SyntaxTree) {
    let mut seen = HashMap::new();
    for i in 1..tree.nodes.len() {
        let node = &tree.nodes[i];
        if node.index.is_some() {
            continue;
        }
        let (first, count) = seen
            .entry((node.parent, node.desc.name))
            .or_insert((i, 0u32));
        if *count != 0 {
            if *count == 1 {
                tree.nodes[*first].index = Some(0);
            }
            tree.nodes[i].index = Some(*count);
        }
        *count += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BitHit, ByteCursor, ByteReader, InspectByteReader, WireCodecError};
    use bytes::Bytes;

    #[derive(crate::WireSchema)]
    #[wire_transient(header)]
    #[wire_transient(data)]
    #[wire_scope(block)]
    #[wire_transient(token)]
    struct Packet;

    fn read(c: &mut impl ByteCursor, end: usize) -> Result<u8, WireCodecError> {
        let f = Packet::F;
        let header = c.u8(f.header)?;
        let (_, mut a) = c.take_partition(f.data, Some(0), 2)?;
        let (_, mut b) = c.take_partition(f.data, Some(1), 1)?;
        let block = a.enter(f.block, Some(3));
        a.symbol(f.token, SyntaxValue::Bool(false), 0, false);
        b.symbol(f.token, SyntaxValue::Int(-1), 2, false);
        a.symbol(f.token, SyntaxValue::UInt(17), end, end > 16);
        a.exit(block);
        c.finish_partition(b);
        c.finish_partition(a);
        if end > 16 {
            return Err(WireCodecError::eof_bits(end, 16));
        }
        Ok(header)
    }

    #[test]
    fn interleaved_partitions_have_physical_offsets_even_for_shared_bits() {
        let bytes = Bytes::from_static(&[0x15, 0x4e, 0x0e, 0, 0xff]);
        for end in [11, 17] {
            let mut plain = ByteReader::new(bytes.clone());
            let mut traced = InspectByteReader::new_root(Packet::SCHEMA.root, bytes.clone());
            let normal = read(&mut plain, end);
            let result = read(&mut traced, end);
            let (report, suffix) = traced.finish_prefix(result);
            assert_eq!(plain.into_inner(), suffix);
            assert_eq!(&suffix[..], &[0xff]);
            assert_eq!(report.parsed.as_ref().ok(), normal.as_ref().ok());
            let t = report.tree;
            let first = t.find_by_path("data[0].symbols.block[3].token[0]").unwrap();
            assert_eq!(first.coding, BitCoding::Arithmetic);
            assert_eq!(first.value, SyntaxValue::Bool(false));
            assert_eq!(first.span.effective_bits, 0);
            let next = t.find_by_path("block[3].token[1]").unwrap();
            assert_eq!(next.span.start, BitPos::new(1, 0));
            assert_eq!(t.node_at_bit(BitPos::new(2, 2)), BitHit::Node(next.id));
            let other = t.find_by_path("data[1].symbols.token").unwrap();
            assert_eq!(other.span.start, BitPos::new(3, 0));
            assert_eq!(other.value, SyntaxValue::Int(-1));
            if end == 11 {
                assert_eq!(report.parsed.unwrap(), 0x15);
                assert_eq!(next.span.end, BitPos::new(2, 3));
                let tail = t.find_by_path("data[0].symbols.coder_tail").unwrap();
                assert_eq!(tail.span.start, next.span.end);
                assert_eq!(tail.span.end, BitPos::new(3, 0));
                assert!(t.diagnostics.is_empty());
            } else {
                assert!(matches!(
                    report.parsed,
                    Err(WireCodecError::UnexpectedEof { .. })
                ));
                assert_eq!(next.status, NodeStatus::Truncated);
                assert_eq!(next.span.end, BitPos::new(3, 0));
                assert_eq!(t.diagnostics[0].span, next.span);
                assert_eq!(t.nodes[0].status, NodeStatus::Truncated);
            }
        }
    }

    #[test]
    fn inconsistent_symbol_coordinates_are_diagnostic_only() {
        let mut c =
            InspectByteReader::new_root(Packet::SCHEMA.root, Bytes::from_static(&[0xf0, 0x00]));
        let f = Packet::F;
        let (_, mut a) = c.take_partition(f.data, Some(0), 1).unwrap();
        let (_, mut b) = c.take_partition(f.data, Some(1), 1).unwrap();
        a.symbol(f.token, SyntaxValue::UInt(15), 4, false);
        let block = a.enter(f.block, None);
        a.symbol(f.token, SyntaxValue::UInt(1), 2, false);
        b.exit(block);
        c.finish_partition(a);
        c.finish_partition(b);
        let report = c.finish_exact(Ok::<_, WireCodecError>(42));
        assert_eq!(report.parsed.unwrap(), 42);
        assert_eq!(report.tree.diagnostics.len(), 2);
        assert_eq!(report.tree.diagnostics[0].span.start, BitPos::new(0, 4));
        assert_eq!(report.tree.diagnostics[1].span.start, BitPos::new(1, 0));
        assert_eq!(
            report
                .tree
                .find_by_path("data[0].symbols.token")
                .unwrap()
                .span
                .effective_bits,
            4
        );
    }

    #[test]
    fn partition_budget_preserves_prefix_and_never_rejects_a_packet() {
        let mut c = InspectByteReader::new_root(Packet::SCHEMA.root, Bytes::from_static(&[0xff]));
        let (_, mut part) = c.take_partition(Packet::F.data, None, 1).unwrap();
        for _ in 0..40_000 {
            part.symbol(Packet::F.token, SyntaxValue::UInt(0), 0, false);
        }
        c.finish_partition(part);
        let report = c.finish_exact(Ok::<_, WireCodecError>(42));
        assert_eq!(report.parsed.unwrap(), 42);
        assert!(report.tree.output_budget_exhausted);
        assert!(report.tree.find_by_path("data.symbols.token[0]").is_some());
        assert_eq!(report.tree.diagnostics.len(), 1);
    }
}
