//! Position tracking for arithmetic coders. The codec owns the probability
//! model, refill window, validation and normalization. A symbol owns the
//! bits shifted out during normalization, never the lookahead it shares
//! with later symbols. A valid symbol can therefore occupy zero bits.
use std::{collections::HashMap, sync::Arc};

use super::{
    BitCoding, BitOrder, BitPos, BitSpan, FieldSpec, InspectFocus, NodeId, NodeStatus, ScopeSpec,
    SyntaxTree, SyntaxValue, tree::SyntaxTreeBuilder,
};

#[derive(crate::WireSchema)]
#[wire(
    name = "symbols",
    local,
    doc = "Arithmetic symbols grouped by their coded partition."
)]
#[wire_transient(
    earlier_symbols,
    local,
    doc = "Symbols folded before the expanded part of this partition."
)]
#[wire_transient(
    later_symbols,
    local,
    doc = "Symbols folded after the expanded part of this partition."
)]
#[wire_transient(
    coder_tail,
    local,
    doc = "Bits left in the partition after the last arithmetic symbol."
)]
struct Symbols;

impl SyntaxTree {
    /// Locate the indexed top-level arithmetic group containing this field.
    /// Callers still compare the full path, including its enclosing partition.
    pub fn arithmetic_group(&self, mut id: NodeId) -> Option<InspectFocus> {
        for _ in 0..self.nodes.len() {
            let node = self.get(id)?;
            id = node.parent?;
            if self.get(id)?.desc == Symbols::SCHEMA.root.descriptor() {
                return matches!(node.value, SyntaxValue::Group).then_some(InspectFocus::Group {
                    scope: ScopeSpec::from_static(node.desc),
                    index: node.index?,
                });
            }
        }
        None
    }
}

/// Detached from the byte cursor because partitions can be decoded in
/// interleaved order. Return it to the same cursor with finish_partition.
/// The ordinary path carries only a null pointer.
#[derive(Default)]
#[must_use]
pub struct ArithmeticTrace(Option<Box<Partition>>);

// First visible node and occurrence count for each unindexed sibling name.
// A first id of zero denotes an earlier child represented by a folded range.
type Occurrences = HashMap<(Option<NodeId>, &'static str), (usize, u32)>;
type Counts = Vec<(&'static str, u32)>;

struct Partition {
    // Child readers share the root's options. The allocation identifies this
    // inspection even when two inputs have the same field ids and lengths.
    owner: Arc<super::InspectOptions>,
    focus: Focus,
    earlier: Occurrences,
    later: Option<FoldedSuffix>,
    // Counts take effect at their omitted range, after the visible siblings.
    gaps: HashMap<NodeId, Counts>,
    parent: NodeId,
    start_byte: u32,
    limit: usize,
    prefix_bits: usize,
    pos: usize,
    escapes: Vec<u32>,
    builder: SyntaxTreeBuilder,
    failure: Option<NodeStatus>,
}

enum Focus {
    Byte(usize),
    Adjacent,
    OtherPartition,
    Seeking(ScopeSpec, u32),
    SelectedGroup,
}

// Bound both the prefix while seeking and the combined neighboring pages.
const MAX_UNFOCUSED_NODES: usize = super::tree::MAX_NODES / 4;

/// Retain only the open path, its direct sibling counts and the last
/// decision. A later error can then be shown at its original path.
#[derive(Default)]
struct FoldedSuffix {
    start: usize,
    count: u32,
    last: Option<(FieldSpec, SyntaxValue, BitCoding, usize)>,
    scopes: Vec<FoldedScope>,
    names: Counts,
}

struct FoldedScope {
    scope: ScopeSpec,
    index: Option<u32>,
    start: usize,
    before: u32,
    names_start: usize,
}

impl FoldedSuffix {
    fn occurrences(&mut self, name: &'static str) -> &mut u32 {
        let start = self.scopes.last().map_or(0, |s| s.names_start);
        let index = self.names[start..]
            .iter()
            .position(|&(n, _)| n == name)
            .map_or_else(
                || {
                    self.names.push((name, 0));
                    self.names.len() - 1
                },
                |i| start + i,
            );
        &mut self.names[index].1
    }

    fn enter(&mut self, scope: ScopeSpec, index: Option<u32>, start: usize) {
        self.last = None;
        self.scopes.push(FoldedScope {
            scope,
            index,
            start,
            before: self.count,
            names_start: self.names.len(),
        });
    }

    fn exit(&mut self) {
        self.last = None;
        let group = self.scopes.pop().expect("open folded scope");
        self.names.truncate(group.names_start);
        if group.index.is_none() {
            let n = self.occurrences(group.scope.descriptor().name);
            *n = n.saturating_add(1);
        }
    }
}

/// Opaque handle for a group of symbols, closed by [ArithmeticTrace::exit].
#[must_use]
pub struct SymbolScope(Option<(NodeId, usize, usize)>);

impl ArithmeticTrace {
    pub(super) fn new(
        owner: &Arc<super::InspectOptions>,
        parent: NodeId,
        start: usize,
        len: usize,
        input_len: usize,
    ) -> Self {
        let focus = match owner.arithmetic_focus {
            Some(InspectFocus::Group { scope, index }) => Focus::Seeking(scope, index),
            Some(InspectFocus::Byte(byte)) if (start..start + len).contains(&byte) => {
                Focus::Byte((byte - start).saturating_mul(8))
            }
            Some(InspectFocus::Byte(byte)) if byte < input_len => {
                if owner.arithmetic_page_size.is_some() {
                    Focus::Adjacent
                } else {
                    Focus::OtherPartition
                }
            }
            _ => Focus::Byte(0),
        };
        Self(Some(Box::new(Partition {
            owner: Arc::clone(owner),
            focus,
            earlier: Occurrences::new(),
            later: None,
            gaps: HashMap::new(),
            parent,
            start_byte: start as u32,
            limit: len.saturating_mul(8),
            prefix_bits: 0,
            pos: 0,
            escapes: Vec::new(),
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

    /// Resume at the end of a separately inspected, possibly unaligned
    /// prefix of this same byte field. Keep all subsequent positions relative
    /// to the original field. The symbol subtree and even its folded pages
    /// must not obscure the prefix when navigating from a bit to a field.
    pub fn start_after_prefix(&mut self, end_bits: usize) {
        if let Some(p) = self.active() {
            if p.pos != 0 || p.builder.node_count() != 1 || end_bits > p.limit {
                p.trace_error("invalid arithmetic partition prefix");
                return;
            }
            p.prefix_bits = end_bits;
            p.pos = end_bits;
        }
    }

    /// Register an emulation-prevention byte skipped by an RBSP reader.
    /// Both this byte offset and the bit ends passed to [`Self::symbol`] are
    /// physical coordinates relative to the partition. Report escapes in
    /// wire order, during decoding or after the last (even failed) symbol.
    pub fn rbsp_escape(&mut self, offset: u32) {
        let Some(p) = self.0.as_deref_mut() else {
            return;
        };
        let last = p.escapes.last().copied();
        if offset as usize >= p.limit / 8 || last.is_some_and(|prev| prev > offset) {
            if p.failure.is_none() {
                p.trace_error("invalid arithmetic RBSP escape position");
            }
        } else if last != Some(offset) {
            p.escapes.push(offset);
        }
    }

    /// Group symbols at their actual read position, e.g. one transform.
    pub fn enter(&mut self, scope: ScopeSpec, index: Option<u32>) -> SymbolScope {
        SymbolScope(self.active().and_then(|p| {
            if !p.prepare_node() {
                let later = p.later.as_mut()?;
                let depth = later.scopes.len() + 1;
                if depth >= super::tree::MAX_DEPTH {
                    p.builder.omit_output();
                    return None;
                }
                later.enter(scope, index, p.pos);
                return Some((p.parent, depth, p.pos));
            }
            // Folding can renumber nodes. An open scope keeps its stack depth.
            let depth = p.builder.scope_path().0.len();
            if depth == 1
                && let Focus::Seeking(wanted, ordinal) = &mut p.focus
                && *wanted == scope
            {
                // Unindexed siblings acquire their occurrence numbers in
                // index_repetitions. Count them even across folded prefixes.
                if index.unwrap_or(0) == *ordinal {
                    p.focus = Focus::SelectedGroup;
                } else if index.is_none() {
                    *ordinal -= 1;
                }
            }
            p.builder
                .enter_scope(scope.descriptor(), index, pos(p.pos), BitOrder::Msb0);
            Some((p.parent, depth, p.pos))
        }))
    }

    pub fn exit(&mut self, scope: SymbolScope) {
        if let (Some(p), Some((parent, depth, start))) = (&mut self.0, scope.0) {
            if p.parent != parent || p.pos < start {
                p.trace_error("symbol scope belongs to another partition");
                return;
            }
            if let Some(later) = &mut p.later {
                if depth == later.scopes.len() {
                    later.exit();
                } else {
                    p.trace_error("mismatched folded symbol scope");
                }
            } else if let Some(&id) = p.builder.scope_path().0.get(depth) {
                p.builder
                    .exit_scope(id, pos(p.pos), width(p.pos - start), p.failure);
            }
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
        self.field(field, value, BitCoding::Arithmetic, end_bits, exhausted);
    }

    /// Record a directly coded field in a paged partition. In particular,
    /// headers, PCM samples and alignment bits retain their original coding
    /// even when interleaved with arithmetic symbols. As for symbol(), end_bits
    /// is cumulative and includes any physical emulation-prevention bytes.
    #[inline]
    pub fn field(
        &mut self,
        field: FieldSpec,
        value: SyntaxValue,
        coding: BitCoding,
        end_bits: usize,
        exhausted: bool,
    ) {
        if let Some(p) = self.active() {
            p.record(field, value, coding, end_bits, exhausted);
        }
    }

    /// Expose a derived value at the current normalized position without
    /// advancing the partition or attributing a codeword to an inference.
    #[inline]
    pub fn computed(&mut self, spec: crate::ComputedSpec, value: SyntaxValue) {
        if let Some(p) = self.active() {
            p.record(
                FieldSpec::from_static(spec.descriptor()),
                value,
                BitCoding::Computed,
                p.pos,
                false,
            );
        }
    }

    /// Mark a semantic constraint on the most recent matching field.
    pub fn invalid(&mut self, field: FieldSpec, message: &'static str) {
        if let Some(p) = self.active() {
            let mut target = field;
            if let Some(later) = &mut p.later {
                if let Some((last, value, coding, start)) = later.last.take()
                    && std::ptr::eq(last.descriptor(), field.descriptor())
                {
                    later.count -= 1;
                    *later.occurrences(field.descriptor().name) -= 1;
                    let end = std::mem::replace(&mut p.pos, start);
                    p.flush_later();
                    p.push_symbol(field, value, coding, end, false);
                } else {
                    // A validation of an older folded value can only be
                    // attributed to its enclosing range.
                    p.flush_later();
                    target = Symbols::F.later_symbols;
                }
            }
            p.builder.invalidate_field(target, message.to_owned());
            p.failure = Some(NodeStatus::Invalid);
        }
    }

    pub(super) fn belongs_to(&self, owner: &Arc<super::InspectOptions>) -> bool {
        self.0.as_ref().is_none_or(|p| Arc::ptr_eq(&p.owner, owner))
    }

    pub(super) fn finish(self, mounted: usize) -> Option<(NodeId, u32, SyntaxTree)> {
        let mut p = *self.0?;
        p.flush_later();
        // Interactive pages include small neighboring partitions. Their
        // combined previews must leave room for the requested group, even
        // when the codec finishes partitions in a different order.
        let fold = match p.focus {
            Focus::Adjacent => mounted + p.builder.node_count() > MAX_UNFOCUSED_NODES,
            Focus::OtherPartition | Focus::Seeking(..) => true,
            _ => false,
        };
        if fold && p.failure.is_none() && !p.builder.output_omitted() {
            // A different tile must not consume the selected tile's budget.
            p.fold_prefix();
        }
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
        tree.nodes[0].span.start = pos(p.prefix_bits);
        tree.nodes[0].span.effective_bits = width(p.limit - p.prefix_bits);
        // Repeated syntax elements (e.g. a run of coefficient decisions)
        // have unambiguous paths, including the first occurrence.
        index_repetitions(&mut tree, p.earlier, p.gaps);
        if !p.escapes.is_empty() {
            // A decoder may report escapes after the page has been folded.
            // Translate the final visible spans, including omissions and errors.
            for node in &mut tree.nodes {
                let start = node.span.start;
                account_escapes(&mut node.span, &p.escapes, node.parent.is_some());
                if start != node.span.start
                    && let SyntaxValue::BytesRange { start, len } = &mut node.value
                {
                    *start = node.span.start.byte;
                    *len = node.span.byte_range().len() as u32;
                }
            }
            for diagnostic in &mut tree.diagnostics {
                account_escapes(&mut diagnostic.span, &p.escapes, true);
            }
            tree.ebsp_escapes = p.escapes;
        }
        Some((p.parent, p.start_byte, tree))
    }
}

/// A parent may already include the same escapes from a mounted header.
pub(super) fn account_escapes(span: &mut BitSpan, escapes: &[u32], skip_leading: bool) {
    let first = escapes.partition_point(|&byte| byte < span.start.byte);
    let end = escapes.partition_point(|&byte| byte < span.end.byte);
    let skipped = end.saturating_sub(first) as u64 * 8;
    let logical = span.wire_bits().saturating_sub(skipped);
    span.effective_bits = u64::from(span.effective_bits).min(logical) as u32;
    if skip_leading && first < end && escapes[first] == span.start.byte {
        span.start = BitPos::new(span.start.byte + 1, 0);
    }
}

fn pos(bits: usize) -> BitPos {
    BitPos::from_total_bits(0, bits)
}

fn width(bits: usize) -> u32 {
    u32::try_from(bits).unwrap_or(u32::MAX)
}

impl Partition {
    // Keep at least three quarters of the node budget available for the
    // selected byte, its enclosing scopes, and subsequent symbols. No history
    // is buffered outside the bounded tree. The default path never folds.
    fn prepare_node(&mut self) -> bool {
        if self.later.is_some() {
            return false;
        }
        let used = self.builder.last_id().index();
        // A single group may exceed the page target before the top-level
        // scope closes. Fold it while its enclosing path is still intact.
        if matches!(self.focus, Focus::Adjacent) && used >= MAX_UNFOCUSED_NODES {
            self.focus = Focus::OtherPartition;
        }
        let (before, after) = match self.focus {
            Focus::Byte(bit) => (self.pos < bit, self.pos >= bit.saturating_add(8)),
            Focus::Seeking(..) | Focus::OtherPartition => (true, false),
            Focus::Adjacent | Focus::SelectedGroup => (false, true),
        };
        if let Some(page) = self.owner.arithmetic_page_size
            && self.builder.scope_path().0.len() == 1
        {
            if used >= page && after {
                self.later = Some(FoldedSuffix {
                    start: self.pos,
                    ..Default::default()
                });
                return false;
            }
            if (used >= page.div_ceil(2) && before)
                || (used >= page && matches!(self.focus, Focus::Byte(bit) if self.pos == bit))
            {
                self.fold_prefix();
                return true;
            }
        }
        if before && used >= MAX_UNFOCUSED_NODES {
            self.fold_prefix();
        }
        true
    }

    fn flush_later(&mut self) {
        let Some(later) = self.later.take() else {
            return;
        };
        // Normally all groups have closed and this is just one range.
        // An error inside a group materializes each enclosing scope, with
        // only its preceding decisions folded inside it.
        let (mut start, mut before, mut names_start) = (later.start, 0, 0);
        for group in later.scopes {
            self.push_gap(
                start,
                group.start,
                group.before - before,
                &later.names[names_start..group.names_start],
            );
            self.builder.enter_scope(
                group.scope.descriptor(),
                group.index,
                pos(group.start),
                BitOrder::Msb0,
            );
            (start, before, names_start) = (group.start, group.before, group.names_start);
        }
        self.push_gap(
            start,
            self.pos,
            later.count - before,
            &later.names[names_start..],
        );
    }

    fn push_gap(&mut self, start: usize, end: usize, count: u32, names: &[(&'static str, u32)]) {
        if count == 0 && !names.iter().any(|&(_, n)| n != 0) {
            return;
        }
        let span = BitSpan {
            start: pos(start),
            end: pos(end),
            effective_bits: width(end - start),
            bit_order: BitOrder::Msb0,
        };
        let id = self.builder.push_node(
            Symbols::F.later_symbols.descriptor(),
            None,
            span,
            BitCoding::Group,
            SyntaxValue::OmittedRange {
                start_index: 0,
                end_index: count,
                total: count,
            },
            None,
            NodeStatus::Ok,
        );
        if !names.is_empty() {
            self.gaps.insert(id, names.to_vec());
        }
    }

    fn fold_prefix(&mut self) {
        let (scopes, nodes) = self.builder.scope_path();
        let mut compact = SyntaxTreeBuilder::with_root(Symbols::SCHEMA.root, BitOrder::Msb0);
        let mut earlier = Occurrences::new();
        // Every open scope owns a contiguous prefix ending exactly at the
        // next open scope (or the current bit). Retain the original starts.
        for (depth, &id) in scopes.iter().enumerate() {
            let scope = &nodes[id.index()];
            let parent = if depth == 0 {
                NodeId(0)
            } else {
                compact.enter_scope(scope.desc, scope.index, scope.span.start, BitOrder::Msb0)
            };
            let stop = scopes.get(depth + 1).map_or(nodes.len(), |i| i.index());
            let children = &nodes[id.index() + 1..stop];
            if children.is_empty() {
                continue;
            }
            let mut count = 0u32;
            for (&(old, name), &(_, n)) in &self.earlier {
                if old == Some(id) {
                    earlier.insert((Some(parent), name), (0, n));
                }
            }
            for n in children {
                let skipped = match n.value {
                    SyntaxValue::OmittedRange {
                        start_index,
                        end_index,
                        ..
                    } => {
                        count = count.saturating_add(end_index - start_index);
                        continue;
                    }
                    SyntaxValue::Group => 0,
                    _ => 1,
                };
                count = count.saturating_add(skipped);
                if n.parent == Some(id) && n.index.is_none() {
                    let item = earlier.entry((Some(parent), n.desc.name)).or_default();
                    item.1 = item.1.saturating_add(1);
                }
            }
            let start = if depth == 0 {
                pos(self.prefix_bits)
            } else {
                scope.span.start
            };
            let end = nodes.get(stop).map_or(pos(self.pos), |n| n.span.start);
            let span = BitSpan {
                start,
                end,
                bit_order: BitOrder::Msb0,
                effective_bits: width((end.to_wire_bits() - start.to_wire_bits()) as usize),
            };
            compact.push_node(
                Symbols::F.earlier_symbols.descriptor(),
                None,
                span,
                BitCoding::Group,
                SyntaxValue::OmittedRange {
                    start_index: 0,
                    end_index: count,
                    total: count,
                },
                None,
                NodeStatus::Ok,
            );
        }
        self.earlier = earlier;
        self.builder = compact;
    }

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
        value: SyntaxValue,
        coding: BitCoding,
        end: usize,
        exhausted: bool,
    ) {
        if end < self.pos {
            self.trace_error("non-monotonic arithmetic symbol position");
            return;
        }
        let truncated = exhausted || end > self.limit;
        if !self.prepare_node() {
            if !truncated && let Some(later) = &mut self.later {
                later.count = later.count.saturating_add(1);
                let n = later.occurrences(field.descriptor().name);
                *n = n.saturating_add(1);
                later.last = Some((field, value, coding, self.pos));
                self.pos = end;
                return;
            }
            // A short read is evidence even when it follows a folded page.
            self.flush_later();
        }
        self.push_symbol(field, value, coding, end, truncated);
    }

    fn push_symbol(
        &mut self,
        field: FieldSpec,
        value: SyntaxValue,
        coding: BitCoding,
        end: usize,
        truncated: bool,
    ) {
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

fn index_repetitions(
    tree: &mut SyntaxTree,
    mut seen: Occurrences,
    mut gaps: HashMap<NodeId, Counts>,
) {
    for i in 1..tree.nodes.len() {
        let node = &tree.nodes[i];
        if matches!(node.value, SyntaxValue::OmittedRange { .. }) {
            let parent = node.parent;
            if let Some(names) = gaps.remove(&node.id) {
                for (name, n) in names {
                    let (first, count) = seen.entry((parent, name)).or_default();
                    if n != 0 && *count == 1 && *first != 0 {
                        tree.nodes[*first].index = Some(0);
                    }
                    *count = count.saturating_add(n);
                }
            }
            continue;
        }
        if node.index.is_some() {
            continue;
        }
        let (first, count) = seen
            .entry((node.parent, node.desc.name))
            .or_insert((i, 0u32));
        if *count != 0 {
            if *count == 1 && *first != 0 {
                tree.nodes[*first].index = Some(0);
            }
            tree.nodes[i].index = Some(*count);
        }
        *count = count.saturating_add(1);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{BitHit, ByteCursor, ByteReader, InspectByteReader, WireCodecError};
    use bytes::Bytes;

    #[derive(crate::WireSchema)]
    #[wire(local, doc = "Arithmetic partition test packet.")]
    #[wire_transient(header, local, doc = "Packet header byte.")]
    #[wire_transient(data, local, doc = "Arithmetic-coded partition.")]
    #[wire_scope(block, local, doc = "Block of coded symbols.")]
    #[wire_transient(token, local, doc = "One decoded arithmetic symbol.")]
    #[wire_computed(result, local, doc = "Result derived from the coded symbols.")]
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
    fn rbsp_offsets_survive_detached_completion_and_short_symbols() {
        fn read<C: ByteCursor>(
            c: &mut C,
            repeat_header: bool,
            status: NodeStatus,
        ) -> Result<u8, WireCodecError> {
            let f = Packet::F;
            c.u8(f.header)?;
            let mut trace = c.scope_indexed(f.block, 0, |c| {
                let (bytes, trace) = c.take_partition(f.data, None, 8)?;
                if repeat_header && C::TRACING {
                    let report = crate::inspect_rbsp(Packet::SCHEMA.root, &bytes, |r| {
                        crate::BitCursor::bits(r, f.header, 24)
                    });
                    c.mount_subtree_here(1, report.tree);
                }
                Ok::<_, WireCodecError>(trace)
            })?;
            trace.symbol(f.token, SyntaxValue::UInt(0), 16, false);
            trace.symbol(
                f.token,
                SyntaxValue::UInt(2),
                64,
                status == NodeStatus::Truncated,
            );
            if status == NodeStatus::Invalid {
                trace.invalid(f.token, "bad code");
            }
            // A caller may flush pending escapes only at the end of a read.
            trace.rbsp_escape(2);
            trace.rbsp_escape(2);
            trace.rbsp_escape(6);
            let trailer = c.scope_indexed(f.block, 1, |c| {
                c.finish_partition(trace);
                c.u8(f.header)
            })?;
            match status {
                NodeStatus::Ok => Ok(trailer),
                NodeStatus::Truncated => Err(WireCodecError::eof_bits(49, 48)),
                _ => Err(WireCodecError::InvalidData("bad code")),
            }
        }

        let bytes = Bytes::from_static(&[0xaa, 0, 0, 3, 1, 0, 0, 3, 2, 0xbb, 0xcc]);
        for status in [NodeStatus::Ok, NodeStatus::Invalid, NodeStatus::Truncated] {
            for repeat_header in [false, true] {
                let mut normal = ByteReader::new(bytes.clone());
                let mut traced = InspectByteReader::new_root(Packet::SCHEMA.root, bytes.clone());
                let expected = read(&mut normal, repeat_header, status);
                let result = read(&mut traced, repeat_header, status);
                let (report, suffix) = traced.finish_prefix(result);
                assert_eq!(report.parsed.as_ref().ok(), expected.as_ref().ok());
                assert_eq!(normal.into_inner(), suffix);
                assert_eq!(&suffix[..], &[0xcc]);
                let t = report.tree;
                assert_eq!(t.ebsp_escapes, [3, 7]);
                assert_eq!(t.root().unwrap().span.effective_bits, 64);
                assert_eq!(t.root().unwrap().status, status);
                for path in ["block[0]", "block[0].data", "block[0].data.symbols"] {
                    let n = t.find_by_path(path).unwrap();
                    assert_eq!(n.span.effective_bits, 48, "{path}");
                    assert_eq!(n.status, status, "{path}");
                }
                let sibling = t.find_by_path("block[1]").unwrap();
                assert_eq!(sibling.span.effective_bits, 8);
                assert_eq!(sibling.status, NodeStatus::Ok);
                let token = t.find_by_path("symbols.token[1]").unwrap();
                assert_eq!(token.span.byte_range(), 4..9);
                assert_eq!(token.span.effective_bits, 32);
                assert_eq!(token.status, status);
                assert_eq!(t.node_at_bit(BitPos::new(4, 4)), BitHit::Node(token.id));
                assert_eq!(t.rbsp_byte_offset(8), Some(6));
                assert!(matches!(t.node_at_bit(BitPos::new(7, 1)),
                    BitHit::EmulationPreventionByte { byte:7, enclosing_node:Some(id) } if id==token.id));
                if status == NodeStatus::Ok {
                    assert_eq!(report.parsed.unwrap(), 0xbb);
                    assert!(t.diagnostics.is_empty());
                } else {
                    assert_eq!(t.diagnostics[0].span, token.span);
                }
            }
        }
    }

    #[test]
    fn rbsp_page_counts_escapes_in_folded_ranges_and_coder_tail() {
        let f = Packet::F;
        let mut c = InspectByteReader::new_root_with_options(
            Packet::SCHEMA.root,
            Bytes::from_static(&[0, 0, 3, 1, 0, 0, 3, 2]),
            crate::InspectOptions::new().with_arithmetic_page(4usize, 2),
        );
        let (_, mut trace) = c.take_partition(f.data, None, 8).unwrap();
        for end in [8, 16, 32, 40, 48] {
            trace.symbol(f.token, SyntaxValue::UInt(end as u64), end, false);
        }
        trace.rbsp_escape(2);
        trace.rbsp_escape(6);
        c.finish_partition(trace);
        let report = c.finish_exact(Ok::<_, WireCodecError>(1));
        assert_eq!(report.parsed.unwrap(), 1);
        let t = report.tree;
        assert!(t.diagnostics.is_empty());
        let earlier = t
            .omitted_ranges()
            .into_iter()
            .find(|n| n.name() == "earlier_symbols")
            .unwrap();
        assert_eq!(earlier.span.effective_bits, 24);
        let tail = t.find_by_path("symbols.coder_tail").unwrap();
        assert_eq!(tail.span.byte_range(), 7..8);
        assert_eq!(tail.span.effective_bits, 8);
        assert_eq!(tail.value, SyntaxValue::BytesRange { start: 7, len: 1 });
        assert_eq!(t.root().unwrap().span.effective_bits, 48);
    }

    #[test]
    fn invalid_rbsp_offsets_do_not_change_parse_results() {
        for offset in [0, 4] {
            let mut c =
                InspectByteReader::new_root(Packet::SCHEMA.root, Bytes::from_static(&[0, 0, 3, 1]));
            let (_, mut trace) = c.take_partition(Packet::F.data, None, 4).unwrap();
            trace.rbsp_escape(2);
            trace.rbsp_escape(offset);
            c.finish_partition(trace);
            let report = c.finish_exact(Ok::<_, WireCodecError>(42));
            assert_eq!(report.parsed.unwrap(), 42);
            assert_eq!(report.tree.ebsp_escapes, [2]);
            assert_eq!(report.tree.root().unwrap().status, NodeStatus::Invalid);
            assert_eq!(report.tree.diagnostics.len(), 1);
        }
    }

    #[test]
    fn equal_offsets_in_another_reader_cannot_steal_a_partition() {
        let mut a = InspectByteReader::new_root(Packet::SCHEMA.root, Bytes::from_static(&[0x80]));
        let mut b = InspectByteReader::new_root(Packet::SCHEMA.root, Bytes::from_static(&[0]));
        let (_, mut first) = a.take_partition(Packet::F.data, None, 1).unwrap();
        let (_, second) = b.take_partition(Packet::F.data, None, 1).unwrap();
        first.symbol(Packet::F.token, SyntaxValue::Bool(true), 1, false);
        b.finish_partition(first);
        b.finish_partition(second);
        let report = b.finish_exact(Ok::<_, WireCodecError>(1));
        assert_eq!(report.parsed.unwrap(), 1);
        assert_eq!(report.tree.diagnostics.len(), 1);
        assert!(report.tree.find_by_path("data.symbols.token").is_none());
        assert!(
            report
                .tree
                .find_by_path("data.symbols.coder_tail")
                .is_some()
        );
    }

    #[test]
    fn bounded_partition_preserves_raw_bytes_and_never_borrows_the_suffix() {
        use bytes::Buf;
        fn read_scoped(
            c: &mut impl ByteCursor,
            len: usize,
        ) -> Result<(Bytes, Bytes), WireCodecError> {
            let f = Packet::F;
            c.u8(f.header)?;
            c.sub_bytes_with_raw(f.block, len, |child| {
                let (data, mut trace) = child.take_partition(f.data, None, 2)?;
                trace.symbol(f.token, SyntaxValue::UInt(7), 3, false);
                child.finish_partition(trace);
                assert_eq!(child.remaining(), 0);
                Ok(data)
            })
        }
        let data = Bytes::from_static(&[0x42, 0xe0, 0x0b, 0x99]);
        for split in 0..=data.len() {
            for len in [1, 2, 4] {
                let mut plain = ByteReader::new(crate::tests::split_buffer(&data, split));
                let mut cursor = InspectByteReader::new_root(Packet::SCHEMA.root, data.clone());
                let expected = read_scoped(&mut plain, len);
                let actual = read_scoped(&mut cursor, len);
                let (report, rest) = cursor.finish_prefix(actual);
                let mut suffix = plain.into_inner();
                assert_eq!(rest, suffix.copy_to_bytes(suffix.remaining()));
                assert_eq!(rest, data.slice(if len == 4 { 1 } else { len + 1 }..));
                if len == 2 {
                    let raw = data.slice(1..3);
                    assert_eq!(expected.unwrap(), (raw.clone(), raw.clone()));
                    assert_eq!(report.parsed.unwrap(), (raw.clone(), raw));
                    let node = report
                        .tree
                        .find_by_path("block.data.symbols.token")
                        .unwrap();
                    assert_eq!(node.span.start, BitPos::new(1, 0));
                    assert_eq!(node.span.end, BitPos::new(1, 3));
                    assert_eq!(
                        report.tree.node_at_bit(node.span.start),
                        BitHit::Node(node.id)
                    );
                } else {
                    assert!(matches!(
                        expected,
                        Err(WireCodecError::UnexpectedEof { .. })
                    ));
                    assert!(matches!(
                        report.parsed,
                        Err(WireCodecError::UnexpectedEof { .. })
                    ));
                    let path = if len == 1 { "block.data" } else { "block" };
                    let node = report.tree.find_by_path(path).unwrap();
                    assert_eq!(node.status, NodeStatus::Truncated);
                    assert_eq!(node.span.byte_range(), 1..if len == 1 { 2 } else { 4 });
                    assert_eq!(report.tree.diagnostics[0].span, node.span);
                }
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
    fn paged_partitions_preserve_groups_both_sides_of_the_focus_and_truncation() {
        let f = Packet::F;
        let trace = |focus, truncated| {
            let mut c = InspectByteReader::new_root_with_options(
                Packet::SCHEMA.root,
                Bytes::from_static(&[0; 16]),
                crate::InspectOptions::new().with_arithmetic_page(focus, 6),
            );
            let (_, mut a) = c.take_partition(f.data, None, 16).unwrap();
            for i in 0..16 {
                let block = a.enter(f.block, Some(i));
                for j in 0..2 {
                    let end = i * 8 + (j + 1) * 4;
                    a.symbol(
                        f.token,
                        SyntaxValue::UInt(end.into()),
                        end as usize,
                        truncated && end == 128,
                    );
                }
                a.exit(block);
            }
            c.finish_partition(a);
            c.finish_exact(Ok::<_, WireCodecError>(())).tree
        };
        for focus in [0, 7, 15] {
            let t = trace(focus, false);
            assert!(!t.output_budget_exhausted);
            assert!(t.diagnostics.is_empty());
            let token = t
                .find_by_path(&format!("data.symbols.block[{focus}].token[1]"))
                .unwrap();
            assert_eq!(token.span.start, BitPos::new(focus as u32, 4));
            assert_eq!(t.node_at_bit(token.span.start), BitHit::Node(token.id));
            let mut next = BitPos::from_byte(0);
            let root = t.find_by_path("data.symbols").unwrap().id;
            for n in t.nodes.iter().filter(|n| n.parent == Some(root)) {
                assert_eq!(n.span.start, next);
                next = n.span.end;
            }
            assert_eq!(next, BitPos::from_byte(16));
            assert_eq!(
                t.omitted_ranges()
                    .iter()
                    .any(|n| n.name() == "earlier_symbols"),
                focus > 0
            );
            assert_eq!(
                t.omitted_ranges()
                    .iter()
                    .any(|n| n.name() == "later_symbols"),
                focus < 15
            );
        }
        let t = trace(0, true);
        let failed = t.get(t.diagnostics[0].node_id).unwrap();
        assert_eq!(failed.status, NodeStatus::Truncated);
        assert_eq!(t.node_path(failed.id), "data.symbols.block[15].token[1]");
        assert_eq!(failed.span.start, BitPos::new(15, 4));
        assert_eq!(t.omitted_entry_count(), 27);
        assert_eq!(
            t.omitted_ranges()
                .into_iter()
                .find(|n| n.parent == failed.parent)
                .unwrap()
                .span
                .end,
            failed.span.start
        );
    }

    #[test]
    fn a_page_can_follow_the_same_group_across_different_symbol_offsets() {
        let f = Packet::F;
        let trace = |step: usize, focus: InspectFocus, explicit: bool| {
            let mut c = InspectByteReader::new_root_with_options(
                Packet::SCHEMA.root,
                Bytes::from(vec![0; 64]),
                crate::InspectOptions::new().with_arithmetic_page(focus, 6),
            );
            let (_, mut p) = c.take_partition(f.data, None, 64).unwrap();
            for i in 0..32 {
                let block = p.enter(f.block, explicit.then_some(i));
                p.symbol(
                    f.token,
                    SyntaxValue::UInt(i.into()),
                    (i as usize + 1) * step,
                    false,
                );
                p.exit(block);
            }
            c.finish_partition(p);
            c.finish_exact(Ok::<_, WireCodecError>(())).tree
        };
        let path = "data.symbols.block[25].token";
        for explicit in [true, false] {
            let first = trace(8, InspectFocus::Byte(25), explicit);
            let focus = first
                .arithmetic_group(first.find_by_path(path).unwrap().id)
                .unwrap();
            for step in [0, 3, 16] {
                let tree = trace(step, focus, explicit);
                let field = tree.find_by_path(path).unwrap();
                assert_eq!(field.span.start, pos(25 * step));
                assert_eq!(field.value, SyntaxValue::UInt(25));
                assert!(tree.nodes.len() < 16);
                assert!(!tree.output_budget_exhausted);
                assert!(tree.diagnostics.is_empty());
            }
        }
    }

    #[test]
    fn a_zero_bit_run_does_not_hide_the_first_real_bit_of_a_page() {
        let f = Packet::F;
        let mut c = InspectByteReader::new_root_with_options(
            Packet::SCHEMA.root,
            Bytes::from_static(&[0]),
            crate::InspectOptions::new().with_arithmetic_page(0, 128),
        );
        let (_, mut p) = c.take_partition(f.data, None, 1).unwrap();
        for _ in 0..SyntaxTree::MAX_NODES {
            p.symbol(f.token, SyntaxValue::Bool(false), 0, false);
        }
        p.symbol(f.token, SyntaxValue::Bool(true), 8, false);
        c.finish_partition(p);
        let report = c.finish_exact(Ok::<_, WireCodecError>(()));
        assert!(report.parsed.is_ok());
        let tree = report.tree;
        let field = tree
            .find_by_path(&format!("data.symbols.token[{}]", SyntaxTree::MAX_NODES))
            .unwrap();
        assert_eq!(
            tree.node_at_bit(BitPos::from_byte(0)),
            BitHit::Node(field.id)
        );
        assert!(tree.nodes.len() < 140);
        assert!(!tree.output_budget_exhausted);
        assert!(tree.diagnostics.is_empty());
    }

    #[test]
    fn a_late_byte_keeps_its_nested_scope_and_global_symbol_index() {
        let bytes = Bytes::from(vec![0x55; 20_001]);
        let f = Packet::F;
        let trace = |options| {
            let mut c = InspectByteReader::new_root_with_options(
                Packet::SCHEMA.root,
                bytes.clone(),
                options,
            );
            let head = c.u8(f.header).unwrap();
            for index in 0..2 {
                let (_, mut a) = c.take_partition(f.data, Some(index), 10_000).unwrap();
                let outer = a.enter(f.block, None);
                a.symbol(f.token, SyntaxValue::UInt(0), 0, false);
                a.exit(outer);
                let outer = a.enter(f.block, None);
                let inner = a.enter(f.block, Some(7));
                for i in 0..80_000 {
                    a.symbol(f.token, SyntaxValue::UInt(i as u64), i + 1, false);
                }
                a.exit(inner);
                a.exit(outer);
                c.finish_partition(a);
            }
            c.finish_exact(Ok::<_, WireCodecError>(head))
        };
        let plain = trace(crate::InspectOptions::default());
        assert!(plain.tree.output_budget_exhausted);
        let byte = 19_001;
        let selected = trace(crate::InspectOptions::default().with_arithmetic_focus(byte));
        assert_eq!(selected.parsed.unwrap(), plain.parsed.unwrap());
        let tree = selected.tree;
        assert!(tree.has_omitted_ranges());
        assert!(!tree.output_budget_exhausted);
        assert!(tree.diagnostics.is_empty());
        assert!(tree.nodes.len() < 32 * 1024);
        let path = "data[1].symbols.block[1].block[7].token[72000]";
        let token = tree.find_by_path(path).unwrap();
        assert_eq!(token.value, SyntaxValue::UInt(72_000));
        assert_eq!(token.span.start, BitPos::from_byte(byte));
        assert_eq!(tree.node_at_bit(token.span.start), BitHit::Node(token.id));
        assert_eq!(tree.node_path(token.id), path);
        let retained = tree
            .nodes
            .iter()
            .filter(|n| n.coding == BitCoding::Arithmetic)
            .count();
        assert_eq!(tree.omitted_entry_count() + retained as u64, 160_002);
        let mut ends = vec![None; tree.nodes.len()];
        for node in &tree.nodes[1..] {
            let i = node.parent.unwrap().index();
            let cursor = ends[i].get_or_insert(tree.nodes[i].span.start);
            assert_eq!(*cursor, node.span.start, "{}", tree.node_path(node.id));
            *cursor = node.span.end;
        }
        for (node, end) in tree.nodes.iter().zip(ends) {
            if let Some(end) = end {
                assert_eq!(end, node.span.end, "{}", tree.node_path(node.id));
            }
        }
    }

    #[test]
    fn folded_pages_start_at_the_bit_after_the_header() {
        let bytes = Bytes::from_static(&[0, 0, 3, 1, 2, 3, 4, 5]);
        let mut cursor = InspectByteReader::new_root_with_options(
            Packet::SCHEMA.root,
            bytes,
            crate::InspectOptions::new().with_arithmetic_page(7, 1),
        );
        let (body, mut part) = cursor.take_partition(Packet::F.data, None, 8).unwrap();
        let (header, _) = crate::inspect_rbsp_prefix(Packet::SCHEMA.root, &body, |c| {
            crate::BitCursor::u16_bits(c, Packet::F.header, 11)
        });
        assert_eq!(header.parsed.unwrap(), 0);
        cursor.mount_subtree_here(0, header.tree);
        part.start_after_prefix(11);
        part.rbsp_escape(2);
        for end in [16, 32, 40, 48, 56, 64] {
            part.symbol(Packet::F.token, SyntaxValue::UInt(end as u64), end, false);
        }
        cursor.finish_partition(part);
        let report = cursor.finish_exact(Ok::<_, WireCodecError>(42));
        assert_eq!(report.parsed.unwrap(), 42);
        let tree = report.tree;
        assert!(tree.diagnostics.is_empty());
        assert_eq!(tree.root().unwrap().span.effective_bits, 56);
        let header = tree.find_by_path("header").unwrap();
        assert_eq!(tree.node_at_bit(BitPos::new(1, 2)), BitHit::Node(header.id));
        let symbols = tree.find_by_path("data.symbols").unwrap();
        assert_eq!(symbols.span.start, BitPos::new(1, 3));
        assert_eq!(symbols.span.effective_bits, 45);
        let earlier = tree
            .omitted_ranges()
            .into_iter()
            .find(|node| node.name() == "earlier_symbols")
            .unwrap();
        assert_eq!(earlier.span.start, symbols.span.start);
        let last = tree.find_by_path("symbols.token[5]").unwrap();
        assert_eq!(tree.node_at_bit(BitPos::new(7, 0)), BitHit::Node(last.id));
    }

    #[test]
    fn mixed_partition_fields_keep_their_coding_across_an_escape_and_a_folded_error() {
        let mut cursor = InspectByteReader::new_root_with_options(
            Packet::SCHEMA.root,
            Bytes::from_static(&[0, 0, 3, 1, 0xff, 0xff]),
            crate::InspectOptions::new().with_arithmetic_page(0, 3),
        );
        let (_, mut part) = cursor.take_partition(Packet::F.data, None, 6).unwrap();
        part.symbol(Packet::F.token, SyntaxValue::UInt(0), 16, false);
        part.computed(Packet::F.result, SyntaxValue::Int(-3));
        part.rbsp_escape(2);
        for (i, byte) in [1, 255, 255].into_iter().enumerate() {
            part.field(
                Packet::F.token,
                SyntaxValue::UInt(byte),
                BitCoding::Bits(8),
                (4 + i) * 8,
                false,
            );
        }
        part.invalid(Packet::F.token, "invalid alignment");
        cursor.finish_partition(part);
        let report =
            cursor.finish_exact(Err::<(), _>(WireCodecError::InvalidData("bad alignment")));
        assert!(report.parsed.is_err());
        let tree = report.tree;
        assert_eq!(tree.ebsp_escapes, [2]);
        let first = tree.find_by_path("data.symbols.token[0]").unwrap();
        assert_eq!(first.coding, BitCoding::Arithmetic);
        let result = tree.find_by_path("data.symbols.result").unwrap();
        assert_eq!(result.coding, BitCoding::Computed);
        assert_eq!(result.value, SyntaxValue::Int(-3));
        assert_eq!(result.span.effective_bits, 0);
        let raw = tree.find_by_path("data.symbols.token[1]").unwrap();
        assert_eq!(raw.coding, BitCoding::Bits(8));
        assert_eq!(raw.span, BitSpan::from_byte_range(3, 4));
        assert_eq!(tree.node_at_bit(BitPos::new(3, 2)), BitHit::Node(raw.id));
        let invalid = tree.get(tree.diagnostics[0].node_id).unwrap();
        assert_eq!(tree.node_path(invalid.id), "data.symbols.token[3]");
        assert_eq!(invalid.coding, BitCoding::Bits(8));
        assert_eq!(invalid.span, BitSpan::from_byte_range(5, 6));
        assert_eq!(invalid.status, NodeStatus::Invalid);
    }

    #[test]
    fn an_invalid_symbol_after_a_page_retains_its_value_and_actual_position() {
        let mut cursor = InspectByteReader::new_root_with_options(
            Packet::SCHEMA.root,
            Bytes::from_static(&[0; 4]),
            crate::InspectOptions::new().with_arithmetic_page(0, 1),
        );
        let (_, mut part) = cursor.take_partition(Packet::F.data, None, 4).unwrap();
        for i in 1..=3 {
            part.symbol(Packet::F.token, SyntaxValue::UInt(i), i as usize * 8, false);
        }
        part.invalid(Packet::F.token, "invalid token");
        cursor.finish_partition(part);
        let report = cursor.finish_exact(Err::<(), _>(WireCodecError::InvalidData("bad packet")));
        assert!(report.parsed.is_err());
        let diagnostic = &report.tree.diagnostics[0];
        let bad = report.tree.get(diagnostic.node_id).unwrap();
        assert_eq!(report.tree.node_path(bad.id), "data.symbols.token[2]");
        assert!(report.tree.find_by_path("data.symbols.token[0]").is_some());
        assert_eq!(bad.value, SyntaxValue::UInt(3));
        assert_eq!(bad.status, NodeStatus::Invalid);
        assert_eq!(bad.span, BitSpan::from_byte_range(2, 3));
        assert_eq!(diagnostic.span, bad.span);
        assert_eq!(
            report.tree.node_at_bit(bad.span.start),
            BitHit::Node(bad.id)
        );
        assert_eq!(report.tree.omitted_entry_count(), 1);
    }

    #[test]
    fn a_folded_failure_keeps_nested_occurrences_including_zero_bit_decisions() {
        let mut cursor = InspectByteReader::new_root_with_options(
            Packet::SCHEMA.root,
            Bytes::from_static(&[0; 4]),
            crate::InspectOptions::new().with_arithmetic_page(0, 1),
        );
        let f = Packet::F;
        let (_, mut part) = cursor.take_partition(f.data, None, 4).unwrap();
        for i in 0..3 {
            let outer = part.enter(f.block, None);
            let inner = part.enter(f.block, Some(12));
            part.symbol(f.token, SyntaxValue::Bool(false), 8 * i, false);
            part.symbol(f.token, SyntaxValue::UInt(3), 8 * (i + 1), false);
            if i == 2 {
                part.invalid(f.token, "invalid token");
            }
            part.exit(inner);
            part.exit(outer);
        }
        cursor.finish_partition(part);
        let report = cursor.finish_exact(Err::<(), _>(WireCodecError::InvalidData("bad packet")));
        assert!(report.parsed.is_err());
        let tree = report.tree;
        let failed = tree.get(tree.diagnostics[0].node_id).unwrap();
        assert_eq!(
            tree.node_path(failed.id),
            "data.symbols.block[2].block[12].token[1]"
        );
        assert_eq!(failed.status, NodeStatus::Invalid);
        assert_eq!(failed.value, SyntaxValue::UInt(3));
        assert_eq!(failed.span, BitSpan::from_byte_range(2, 3));
        assert_eq!(tree.omitted_entry_count(), 3);
        assert!(
            tree.find_by_path("data.symbols.block[0].block[12].token[0]")
                .is_some()
        );
        for id in tree.ancestors_and_self(failed.id) {
            assert_eq!(tree.get(id).unwrap().status, NodeStatus::Invalid);
        }
    }

    #[test]
    fn a_focus_past_an_error_keeps_the_actual_failing_symbol() {
        let mut cursor = InspectByteReader::new_root_with_options(
            Packet::SCHEMA.root,
            Bytes::from(vec![0; 4097]),
            crate::InspectOptions::new().with_arithmetic_focus(4096),
        );
        let (_, mut part) = cursor.take_partition(Packet::F.data, None, 4096).unwrap();
        let block = part.enter(Packet::F.block, None);
        for end in 1..=25_001 {
            part.symbol(Packet::F.token, SyntaxValue::UInt(0), end, false);
        }
        part.invalid(Packet::F.token, "invalid token");
        part.exit(block);
        cursor.finish_partition(part);
        let (report, rest) =
            cursor.finish_prefix(Err::<(), _>(WireCodecError::InvalidData("bad packet")));
        assert!(report.parsed.is_err());
        assert_eq!(&rest[..], &[0]);
        let tree = report.tree;
        let bad = tree
            .find_by_path("data.symbols.block.token[25000]")
            .unwrap();
        assert_eq!(bad.status, NodeStatus::Invalid);
        assert_eq!(bad.span.start, BitPos::new(3125, 0));
        assert_eq!(tree.node_at_bit(bad.span.start), BitHit::Node(bad.id));
        assert_eq!(tree.diagnostics.len(), 1);
        assert_eq!(tree.diagnostics[0].node_id, bad.id);
        assert_eq!(tree.diagnostics[0].span, bad.span);
    }

    #[test]
    fn adjacent_first_pages_share_a_budget_even_when_groups_exceed_the_page() {
        let f = Packet::F;
        // A top-level coding group can be much larger than the page target.
        // Try both one oversized group and many individually small partitions.
        for (parts, len) in [
            (1, SyntaxTree::MAX_NODES / 8 + 1),
            (8, SyntaxTree::MAX_NODES / 48),
        ] {
            let byte = parts * len;
            let mut c = InspectByteReader::new_root_with_options(
                Packet::SCHEMA.root,
                Bytes::from(vec![0; byte + 1]),
                crate::InspectOptions::new().with_arithmetic_page(byte, 64),
            );
            for i in 0..parts {
                let (_, mut a) = c.take_partition(f.data, Some(i as u32), len).unwrap();
                let block = a.enter(f.block, Some(i as u32));
                for end in 1..=len * 8 {
                    a.symbol(f.token, SyntaxValue::Bool(false), end, false);
                }
                a.exit(block);
                c.finish_partition(a);
            }
            let (_, mut a) = c.take_partition(f.data, Some(parts as u32), 1).unwrap();
            a.symbol(f.token, SyntaxValue::UInt(42), 8, false);
            c.finish_partition(a);
            let report = c.finish_exact(Ok::<_, WireCodecError>(()));
            report.parsed.unwrap();
            let t = report.tree;
            assert!(!t.output_budget_exhausted);
            assert!(t.diagnostics.is_empty());
            assert!(t.has_omitted_ranges());
            let selected = t
                .find_by_path(&format!("data[{parts}].symbols.token"))
                .unwrap();
            assert_eq!(selected.value, SyntaxValue::UInt(42));
            assert_eq!(selected.span.byte_range(), byte..byte + 1);
            assert_eq!(
                t.node_at_bit(BitPos::from_byte(byte)),
                BitHit::Node(selected.id)
            );
            let visible = t.nodes.iter().filter(|n| n.name() == "token").count();
            assert_eq!(
                visible as u64 + t.omitted_entry_count(),
                (byte * 8 + 1) as u64
            );
        }
    }

    #[test]
    fn focused_partition_survives_either_finish_order() {
        let len = SyntaxTree::MAX_NODES / 8 + 1;
        for reverse in [true, false] {
            let mut c = InspectByteReader::new_root_with_options(
                Packet::SCHEMA.root,
                Bytes::from(vec![0; len + 1]),
                crate::InspectOptions::new().with_arithmetic_focus(0),
            );
            let f = Packet::F;
            let (_, mut a) = c.take_partition(f.data, Some(0), 1).unwrap();
            let (_, mut b) = c.take_partition(f.data, Some(1), len).unwrap();
            a.symbol(f.token, SyntaxValue::UInt(9), 8, false);
            for end in 1..=len * 8 {
                b.symbol(f.token, SyntaxValue::Bool(false), end, false);
            }
            for trace in if reverse { [b, a] } else { [a, b] } {
                c.finish_partition(trace);
            }
            let report = c.finish_exact(Ok::<_, WireCodecError>(42));
            assert_eq!(report.parsed.unwrap(), 42);
            let tree = report.tree;
            let token = tree.find_by_path("data[0].symbols.token").unwrap();
            assert_eq!(token.value, SyntaxValue::UInt(9));
            assert_eq!(
                tree.node_at_bit(BitPos::from_byte(0)),
                BitHit::Node(token.id)
            );
            assert_eq!(tree.omitted_entry_count(), (len * 8) as u64);
            assert!(!tree.output_budget_exhausted);
            assert!(tree.diagnostics.is_empty());
        }
    }

    #[test]
    fn deferred_failure_reaches_closed_ancestor_scopes_only() {
        let f = Packet::F;
        for status in [NodeStatus::Truncated, NodeStatus::Invalid] {
            let mut c =
                InspectByteReader::new_root(Packet::SCHEMA.root, Bytes::from_static(&[0; 2]));
            let (mut a, b) = c
                .scope(f.block, |c| {
                    let (_, a) = c.take_partition(f.data, Some(0), 1)?;
                    let (_, b) = c.take_partition(f.data, Some(1), 1)?;
                    Ok::<_, WireCodecError>((a, b))
                })
                .unwrap();
            a.symbol(
                f.token,
                SyntaxValue::UInt(9),
                8,
                status == NodeStatus::Truncated,
            );
            if status == NodeStatus::Invalid {
                a.invalid(f.token, "invalid token");
            }
            c.finish_partition(a);
            c.finish_partition(b);
            let report = c.finish_exact(Err::<(), _>(WireCodecError::InvalidData("bad packet")));
            assert!(report.parsed.is_err());
            let tree = report.tree;
            let failed = tree.find_by_path("block.data[0].symbols.token").unwrap();
            for id in tree.ancestors_and_self(failed.id) {
                assert_eq!(
                    tree.get(id).unwrap().status,
                    status,
                    "{}",
                    tree.node_path(id)
                );
            }
            assert_eq!(tree.diagnostics[0].node_id, failed.id);
            assert_eq!(
                tree.find_by_path("block.data[1]").unwrap().status,
                NodeStatus::Ok
            );
        }
    }

    #[test]
    fn partition_budget_preserves_prefix_and_never_rejects_a_packet() {
        for (count, exhausted) in [(65_536, false), (SyntaxTree::MAX_NODES, true)] {
            let mut c =
                InspectByteReader::new_root(Packet::SCHEMA.root, Bytes::from_static(&[0xff]));
            let (_, mut part) = c.take_partition(Packet::F.data, None, 1).unwrap();
            for _ in 0..count {
                part.symbol(Packet::F.token, SyntaxValue::UInt(0), 0, false);
            }
            c.finish_partition(part);
            let report = c.finish_exact(Ok::<_, WireCodecError>(42));
            assert_eq!(report.parsed.unwrap(), 42);
            assert_eq!(report.tree.output_budget_exhausted, exhausted);
            assert!(report.tree.find_by_path("data.symbols.token[0]").is_some());
            assert_eq!(report.tree.diagnostics.len(), usize::from(exhausted));
            if !exhausted {
                assert!(
                    report
                        .tree
                        .find_by_path("data.symbols.token[65535]")
                        .is_some()
                );
            }
        }
    }
}
