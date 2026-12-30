//! Build one syntax tree while tracking the currently open scopes.
use std::{borrow::Cow, fmt};

use bytes::Bytes;

use super::{
    BitCoding, BitOrder, BitPos, BitSpan, FieldDescriptor, FieldSpec, InspectLabel, InspectReport,
    LengthBound, NodeId, NodeStatus, ScopeSpec, SyntaxDiagnostic, SyntaxNode, SyntaxTree,
    SyntaxValue,
};

// Diagnostic output is best effort. Hitting its budget must not change the
// decoder result, its input position, or the stack of already open scopes.
pub(crate) const MAX_NODES: usize = 128 * 1024;
pub(crate) const MAX_DEPTH: usize = 64;
pub(crate) const MAX_DIAGNOSTIC_BYTES: usize = 64 * 1024;
pub(crate) const MAX_DISPLAY_BYTES: usize = 1024 * 1024;
const OMITTED: NodeId = NodeId(u32::MAX);

#[derive(Debug, Default)]
pub(super) struct Usage {
    pub(super) nodes: usize,
    pub(super) diagnostics: usize,
    pub(super) display: usize,
}

impl Usage {
    /// True when `self` plus `extra` stays within every output budget.
    pub(super) fn fits(&self, extra: &Usage) -> bool {
        extra.nodes <= MAX_NODES.saturating_sub(self.nodes)
            && extra.diagnostics <= MAX_DIAGNOSTIC_BYTES.saturating_sub(self.diagnostics)
            && extra.display <= MAX_DISPLAY_BYTES.saturating_sub(self.display)
    }

    pub(super) fn include_tree(&mut self, tree: &SyntaxTree) {
        self.nodes += tree.nodes.len();
        for node in &tree.nodes {
            self.display += display_bytes(&node.value, node.meaning.as_deref());
        }
        for diag in &tree.diagnostics {
            self.diagnostics += size_of::<SyntaxDiagnostic>() + diag.message.len();
        }
        for attachment in &tree.attachments {
            self.display += size_of::<super::SyntaxAttachment>() + attachment.bytes.len();
            self.include_tree(&attachment.tree);
        }
    }
}

pub(super) fn display_bytes(value: &SyntaxValue, meaning: Option<&str>) -> usize {
    let text = if let SyntaxValue::Text(s) = value {
        s.len()
    } else {
        0
    };
    text.saturating_add(meaning.map_or(0, str::len))
}

#[derive(crate::WireSchema)]
#[wire(local, doc = "Coverage of a bounded cursor.")]
#[wire_opaque(
    unread,
    local,
    doc = "Committed bits left uninterpreted by the bounded reader."
)]
struct BoundedCursor;

#[derive(Debug, Default)]
pub(crate) struct SyntaxTreeBuilder {
    tree: SyntaxTree,
    scope_stack: Vec<NodeId>,
    escaped_partitions: Vec<NodeId>,
    usage: Usage,
    omitted: bool,
}

impl SyntaxTreeBuilder {
    pub(crate) fn with_root(root_scope: ScopeSpec, bit_order: BitOrder) -> Self {
        let mut this = Self {
            tree: SyntaxTree {
                nodes: Vec::with_capacity(32),
                ..Default::default()
            },
            scope_stack: Vec::with_capacity(8),
            ..Default::default()
        };
        this.enter_scope(root_scope.descriptor(), None, BitPos::new(0, 0), bit_order);
        this
    }

    pub(crate) fn ebsp_escapes(&self) -> &[u32] {
        &self.tree.ebsp_escapes
    }

    pub(crate) fn ebsp_escapes_mut(&mut self) -> &mut Vec<u32> {
        &mut self.tree.ebsp_escapes
    }

    /// Charge optional escape positions to the display budget as they are
    /// discovered. Stop scanning immediately if the tree cannot retain more.
    pub(in crate::inspect) fn record_unread_escapes(&mut self, offsets: impl Iterator<Item = u32>) {
        for byte in offsets {
            let escapes = &self.tree.ebsp_escapes;
            let index = if escapes.last().is_none_or(|&last| last < byte) {
                escapes.len()
            } else if let Err(index) = escapes.binary_search(&byte) {
                index
            } else {
                // A separately mounted parser already recorded this escape.
                continue;
            };
            if !self.reserve(Usage {
                display: size_of::<u32>(),
                ..Default::default()
            }) {
                break;
            }
            self.tree.ebsp_escapes.insert(index, byte);
        }
    }

    #[inline]
    fn current_parent(&self) -> Option<NodeId> {
        self.scope_stack.last().copied()
    }

    fn reserve(&mut self, usage: Usage) -> bool {
        if self.omitted
            || usage.nodes > MAX_NODES - self.usage.nodes
            || usage.diagnostics > MAX_DIAGNOSTIC_BYTES - self.usage.diagnostics
            || usage.display > MAX_DISPLAY_BYTES - self.usage.display
        {
            self.omitted = true;
            return false;
        }
        self.usage.nodes += usage.nodes;
        self.usage.diagnostics += usage.diagnostics;
        self.usage.display += usage.display;
        true
    }

    pub(in crate::inspect) fn label_scope(&mut self, label: impl FnOnce() -> Cow<'static, str>) {
        if self.omitted {
            return;
        }
        let Some(id) = self.current_parent() else {
            return;
        };
        let text = label();
        if self.reserve(Usage {
            display: text.len(),
            ..Default::default()
        }) {
            self.tree.nodes[id.index()].meaning = Some(text);
        }
    }

    pub(in crate::inspect) fn record_scope_uint(&mut self, field: FieldSpec, value: u64) {
        if self.omitted {
            return;
        }
        let Some(id) = self.current_parent() else {
            return;
        };
        // A folded, empty or nested scope must never write into an ancestor
        // or into a previous occurrence of the same field.
        if self.tree.nodes.len() <= id.index() + 1 {
            return;
        }
        let scope = &mut self.tree.nodes[id.index()];
        if std::ptr::eq(scope.desc, field.descriptor()) && matches!(scope.value, SyntaxValue::Group)
        {
            scope.value = SyntaxValue::UInt(value);
        }
    }

    pub(in crate::inspect) fn select_fields_since(
        &mut self,
        first: NodeId,
        fields: &[(FieldSpec, FieldSpec)],
    ) {
        if fields.is_empty() {
            return;
        }
        // Keep complete members even if a later sibling hit the output
        // budget. A missing scope must never redirect us to an earlier item.
        for node in &mut self.tree.nodes[first.index()..] {
            if node.status == NodeStatus::Ok
                && let Some((_, selected)) = fields
                    .iter()
                    .find(|(source, _)| std::ptr::eq(node.desc, source.descriptor()))
                && selected.descriptor().name == node.desc.name
            {
                node.desc = selected.descriptor();
                if !node.desc.semantics.contextual_values.is_empty()
                    && let Some(info) = node.value_info()
                {
                    if info.label.len() <= MAX_DISPLAY_BYTES - self.usage.display {
                        self.usage.display += info.label.len();
                        node.meaning = Some(Cow::Borrowed(info.label));
                    } else {
                        self.omitted = true;
                    }
                }
            }
        }
    }

    pub(in crate::inspect) fn bind_delegated_text(
        &mut self,
        id: NodeId,
        field: FieldSpec,
        key: Option<&'static str>,
    ) {
        let Some(scope) = self.tree.nodes.get(id.index()) else {
            return;
        };
        if scope.parent != self.current_parent()
            || scope.status != NodeStatus::Ok
            || scope.span.start == scope.span.end
            || !matches!(scope.value, SyntaxValue::Group)
            || self
                .tree
                .nodes
                .get(id.index() + 1)
                .is_none_or(|first| first.parent != Some(id))
        {
            return;
        }
        if !self.reserve(Usage {
            display: key.map_or(0, str::len),
            ..Default::default()
        }) {
            return;
        }
        let scope = &mut self.tree.nodes[id.index()];
        scope.desc = field.descriptor();
        if let Some(key) = key {
            scope.value = SyntaxValue::Text(Cow::Borrowed(key));
        }
    }

    fn last_field(&self, field: FieldSpec) -> Option<&SyntaxNode> {
        self.tree.nodes.last().filter(|node| {
            !self.omitted
                && node.parent == self.current_parent()
                && node.status == NodeStatus::Ok
                && node.coding != BitCoding::Group
                && std::ptr::eq(node.desc, field.descriptor())
        })
    }

    pub(in crate::inspect) fn inspect_last_bytes(
        &mut self,
        field: FieldSpec,
        build: impl FnOnce() -> SyntaxTree,
    ) -> u32 {
        let Some(node) = self.last_field(field) else {
            return 0;
        };
        // An annotation can replace the display value. Only the committed
        // read establishes the physical coordinates of a child grammar.
        if node.coding != BitCoding::Blob || node.span.start.bit != 0 || node.span.end.bit != 0 {
            return 0;
        }
        let parent = node.id;
        let span = node.span;
        let subtree = build();
        if subtree
            .root()
            .is_none_or(|root| root.span.end.to_wire_bits() > span.wire_bits())
        {
            self.omitted = true;
            return 0;
        }
        let inserted = self.mount_at_node(parent, span.start.byte, span.end.byte, subtree);
        if inserted != 0 {
            crate::inspect::arithmetic::account_escapes(
                &mut self.tree.nodes[parent.index()].span,
                &self.tree.ebsp_escapes,
                false,
            );
        }
        inserted
    }

    pub(in crate::inspect) fn annotate_field(
        &mut self,
        field: FieldSpec,
        f: impl FnOnce() -> (SyntaxValue, Option<Cow<'static, str>>),
    ) {
        let Some(node) = self.last_field(field) else {
            return;
        };
        let index = node.id.index();
        let (value, meaning) = f();
        if self.reserve(Usage {
            display: display_bytes(&value, meaning.as_deref()),
            ..Default::default()
        }) {
            let node = &mut self.tree.nodes[index];
            (node.value, node.meaning) = (value, meaning);
        }
    }

    pub(in crate::inspect) fn invalidate_field(&mut self, field: FieldSpec, message: String) {
        let Some(parent) = self.current_parent() else {
            return;
        };
        let Some(node) = self.tree.nodes[parent.index() + 1..]
            .iter_mut()
            .rev()
            .find(|node| {
                node.parent == Some(parent) && std::ptr::eq(node.desc, field.descriptor())
            })
        else {
            return;
        };
        if node.status == NodeStatus::Ok {
            node.status = NodeStatus::Invalid;
            let (id, span) = (node.id, node.span);
            self.push_diagnostic(id, span, message);
        }
    }

    /// A cross-field constraint may only become known after a child scope
    /// closed. Match the actual token, not the last occurrence of its name.
    pub(in crate::inspect) fn invalidate_text_at(
        &mut self,
        field: FieldSpec,
        start: BitPos,
        error: &impl fmt::Display,
    ) {
        self.invalidate_field_at(field, start, error, |coding| coding == BitCoding::Text);
    }

    pub(in crate::inspect) fn invalidate_field_at(
        &mut self,
        field: FieldSpec,
        start: BitPos,
        error: &impl fmt::Display,
        accepts: impl Fn(BitCoding) -> bool,
    ) {
        let Some(parent) = self.current_parent() else {
            return;
        };
        let Some(node) = self.tree.nodes[parent.index() + 1..]
            .iter_mut()
            .rev()
            .find(|node| {
                node.span.start == start
                    && accepts(node.coding)
                    && std::ptr::eq(node.desc, field.descriptor())
            })
        else {
            // An omitted node must never redirect a diagnostic to another field.
            return;
        };
        if node.status == NodeStatus::Ok {
            node.status = NodeStatus::Invalid;
            let (id, span) = (node.id, node.span);
            // Closed scopes will not see the later error unwind.
            let mut ancestor = node.parent;
            while let Some(id) = ancestor
                && id != parent
            {
                let scope = &mut self.tree.nodes[id.index()];
                if scope.status == NodeStatus::Ok {
                    scope.status = NodeStatus::Invalid;
                }
                ancestor = scope.parent;
            }
            self.push_diagnostic(id, span, error.to_string());
        }
    }

    #[inline]
    fn current_depth(&self) -> u16 {
        self.scope_stack.len() as u16
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn push_node(
        &mut self,
        desc: &'static FieldDescriptor,
        index: Option<u32>,
        span: BitSpan,
        coding: BitCoding,
        value: SyntaxValue,
        meaning: Option<Cow<'static, str>>,
        status: NodeStatus,
    ) -> NodeId {
        let meaning = if desc.semantics.contextual_values.is_empty() {
            meaning
        } else {
            desc.resolve((status == NodeStatus::Ok).then_some(&value))
                .value
                .map(|entry| Cow::Borrowed(entry.label))
        };
        // MAX_DEPTH bounds every node, not only scopes.
        if usize::from(self.current_depth()) >= MAX_DEPTH {
            self.omitted = true;
            return OMITTED;
        }
        if !self.reserve(Usage {
            nodes: 1,
            display: display_bytes(&value, meaning.as_deref()),
            ..Default::default()
        }) {
            return OMITTED;
        }
        let id = NodeId(self.tree.nodes.len() as u32);
        let parent = self.current_parent();
        let depth = self.current_depth();
        self.tree.nodes.push(SyntaxNode {
            id,
            parent,
            depth,
            desc,
            index,
            span,
            coding,
            value,
            meaning,
            status,
        });
        id
    }

    /// A mapping error preserves the raw wire value and anchors the diagnostic to its span.
    pub(crate) fn push_mapped<T: InspectLabel, E: fmt::Display>(
        &mut self,
        field: FieldSpec,
        span: BitSpan,
        coding: BitCoding,
        raw: SyntaxValue,
        result: Result<T, E>,
    ) -> Result<T, E> {
        self.record_mapped(field, None, span, coding, raw, &result);
        result
    }

    /// Record the wire representation independently of the domain conversion.
    pub(in crate::inspect) fn record_mapped<T: InspectLabel, E: fmt::Display>(
        &mut self,
        field: FieldSpec,
        index: Option<u32>,
        span: BitSpan,
        coding: BitCoding,
        raw: SyntaxValue,
        result: &Result<T, E>,
    ) {
        let (meaning, status) = match result {
            // A generic enum label may contradict the active variant or imply
            // an assignment before a trailing discriminator has been read.
            Ok(_) if !field.descriptor().semantics.contextual_values.is_empty() => {
                (None, NodeStatus::Ok)
            }
            Ok(value) => (value.inspect_label(), NodeStatus::Ok),
            Err(_) => (None, NodeStatus::Invalid),
        };
        let id = self.push_node(
            field.descriptor(),
            index,
            span,
            coding,
            raw,
            meaning,
            status,
        );
        if let Err(err) = result {
            self.push_diagnostic(id, span, err.to_string());
        }
    }

    pub(crate) fn push_diagnostic(&mut self, node_id: NodeId, span: BitSpan, message: String) {
        if node_id == OMITTED
            || !self.reserve(Usage {
                diagnostics: size_of::<SyntaxDiagnostic>() + message.len(),
                ..Default::default()
            })
        {
            return;
        }
        self.tree.diagnostics.push(SyntaxDiagnostic {
            node_id,
            span,
            message,
        });
    }

    #[inline]
    pub(in crate::inspect) fn output_omitted(&self) -> bool {
        self.omitted
    }

    pub(in crate::inspect) fn node_count(&self) -> usize {
        self.usage.nodes
    }

    /// Capture a local arena position before an operation. Usage also counts
    /// attachments, whose nodes live in separate arenas.
    pub(in crate::inspect) fn next_node_id(&self) -> NodeId {
        NodeId(self.tree.nodes.len() as u32)
    }

    pub(in crate::inspect) fn record_length_bound(&mut self, bound: LengthBound) {
        // An omitted field or scope may not claim an unrelated existing node.
        if bound.prefix.index() < bound.payload.index()
            && bound.payload.index() < self.tree.nodes.len()
        {
            self.tree.length_bounds.push(bound);
        }
    }

    pub(in crate::inspect) fn omit_output(&mut self) {
        self.omitted = true;
    }

    pub(crate) fn diagnostics_len(&self) -> usize {
        self.tree.diagnostics.len()
    }

    pub(crate) fn max_child_end_byte(&self) -> usize {
        self.tree
            .nodes
            .iter()
            .skip(1)
            .map(|n| n.span.end.byte as usize)
            .max()
            .unwrap_or(0)
    }

    pub(crate) fn enter_scope(
        &mut self,
        desc: &'static FieldDescriptor,
        index: Option<u32>,
        start: BitPos,
        bit_order: BitOrder,
    ) -> NodeId {
        if self.omitted || self.scope_stack.len() >= MAX_DEPTH {
            self.omitted = true;
            return OMITTED;
        }
        let id = self.push_node(
            desc,
            index,
            BitSpan::empty(start, bit_order),
            BitCoding::Group,
            SyntaxValue::Group,
            None,
            NodeStatus::Ok,
        );
        if id != OMITTED {
            self.scope_stack.push(id);
        }
        id
    }

    /// Successful bounded reads commit the complete slice even when the child
    /// stops early. A separately mounted parser may already own part of the
    /// suffix without moving that cursor. Only expose what remains unclaimed.
    pub(in crate::inspect) fn record_unread_tail(
        &mut self,
        scope: NodeId,
        start: BitPos,
        end: BitPos,
    ) {
        if start >= end || self.omitted || scope == OMITTED {
            return;
        }
        let order = self.tree.nodes[scope.index()].span.bit_order;
        let mut next = start.to_wire_bits();
        let limit = end.to_wire_bits();
        let mut covered: Vec<_> = self.tree.nodes[scope.index() + 1..]
            .iter()
            .filter(|node| {
                node.parent == Some(scope) && node.owns_span() && node.span.end.byte >= start.byte
            })
            .flat_map(|node| node.span.ranges_in(order))
            .filter(|part| part.end > next && part.start < limit)
            .collect();
        covered.sort_unstable_by_key(|part| part.start);
        let mut gap_index = 0;
        for part in covered.into_iter().chain(std::iter::once(limit..limit)) {
            if next < part.start {
                let pos = |bit: u64| BitPos::new((bit / 8) as u32, (bit % 8) as u8);
                let mut span = BitSpan {
                    start: pos(next),
                    end: pos(part.start),
                    effective_bits: u32::try_from(part.start - next).unwrap_or(u32::MAX),
                    bit_order: order,
                };
                crate::inspect::arithmetic::account_escapes(
                    &mut span,
                    &self.tree.ebsp_escapes,
                    false,
                );
                self.push_node(
                    BoundedCursor::F.unread.descriptor(),
                    Some(gap_index),
                    span,
                    BitCoding::Blob,
                    SyntaxValue::BytesRange {
                        start: span.start.byte,
                        len: span.byte_range().len() as u32,
                    },
                    None,
                    NodeStatus::Ok,
                );
                gap_index += 1;
            }
            next = next.max(part.end);
            if next >= limit || self.omitted {
                break;
            }
        }
    }

    pub(crate) fn exit_scope(
        &mut self,
        scope_id: NodeId,
        end: BitPos,
        effective_bits: u32,
        failed_status: Option<NodeStatus>,
    ) {
        if scope_id == OMITTED {
            return;
        }
        // Failed reads may describe more bytes than they committed.
        let committed_end = end;
        let end = if failed_status.is_some() {
            self.tree.nodes[scope_id.index() + 1..]
                .iter()
                .fold(end, |end, child| end.max(child.span.end))
        } else {
            end
        };
        let escapes = &self.tree.ebsp_escapes;
        let logical_offset = |pos: BitPos| {
            let skipped = escapes.partition_point(|&byte| byte < pos.byte);
            pos.to_wire_bits().saturating_sub(8 * skipped as u64)
        };
        while let Some(top) = self.scope_stack.pop() {
            if let Some(node) = self.tree.nodes.get_mut(top.index()) {
                node.span.end = end;
                // A failed child may extend past the committed cursor. Count
                // only real EBSP escapes, including in implicitly closed scopes.
                node.span.effective_bits = if top == scope_id && end == committed_end {
                    effective_bits
                } else {
                    let bits = logical_offset(end).saturating_sub(logical_offset(node.span.start));
                    u32::try_from(bits).unwrap_or(u32::MAX)
                };
                if let Some(st) = failed_status
                    && node.status == NodeStatus::Ok
                {
                    node.status = st;
                }
            }
            if top == scope_id {
                break;
            }
        }
    }

    pub(crate) fn latest_child_failure_since(&self, scope_id: NodeId) -> NodeStatus {
        if scope_id == OMITTED {
            return NodeStatus::Truncated;
        }
        for n in &self.tree.nodes[(scope_id.index() + 1)..] {
            if n.status == NodeStatus::Truncated {
                return NodeStatus::Truncated;
            }
            if n.status == NodeStatus::Invalid {
                return NodeStatus::Invalid;
            }
        }
        NodeStatus::Invalid
    }

    pub(in crate::inspect) fn last_id(&self) -> NodeId {
        self.tree
            .nodes
            .last()
            .expect("a traced cursor always has a root")
            .id
    }

    pub(in crate::inspect) fn scope_path(&self) -> (&[NodeId], &[SyntaxNode]) {
        (&self.scope_stack, &self.tree.nodes)
    }

    pub(in crate::inspect) fn mount_partition(
        &mut self,
        parent: NodeId,
        start: u32,
        mut tree: SyntaxTree,
    ) {
        if !self.tree.get(parent).is_some_and(|node| {
            // A separately inspected prefix may end in the middle of the
            // first symbol byte. The partition still belongs to this exact
            // field and ends at its declared physical end.
            let span = tree.nodes[0].span;
            node.span.start.byte == start
                && span.start.to_wire_bits() <= span.end.to_wire_bits()
                && node.span.wire_bits() == span.end.to_wire_bits()
        }) {
            self.push_diagnostic(
                NodeId(0),
                BitSpan::empty(BitPos::new(start, 0), BitOrder::Msb0),
                "arithmetic partition does not match its byte field".into(),
            );
            return;
        }
        // The partition may finish after its enclosing scopes have closed.
        // Propagate its failure along that parent chain, not the current stack.
        let status = tree.nodes[0].status;
        if status != NodeStatus::Ok {
            let mut ancestor = Some(parent);
            while let Some(id) = ancestor {
                let node = &mut self.tree.nodes[id.index()];
                if node.status == NodeStatus::Ok {
                    node.status = status;
                }
                ancestor = node.parent;
            }
        }
        // Other partitions may have been decoded concurrently with this one.
        // Preserve the prefix that fits instead of rejecting a large tile whole.
        let free = MAX_NODES - self.usage.nodes;
        let clipped = tree.nodes.len() > free;
        if clipped {
            tree.nodes.truncate(free);
            tree.length_bounds
                .retain(|b| b.prefix.index() < free && b.payload.index() < free);
            tree.diagnostics.retain(|d| d.node_id.index() < free);
        }
        if !tree.ebsp_escapes.is_empty() {
            self.escaped_partitions.push(parent);
        }
        self.mount_at_node(parent, start, start, tree);
        self.omitted |= clipped;
    }

    pub(crate) fn mount_at_current_scope(
        &mut self,
        base_byte_offset: u32,
        before_byte: u32,
        subtree: SyntaxTree,
    ) -> u32 {
        let Some(parent) = self.current_parent() else {
            return 0;
        };
        let first = self.tree.nodes.len();
        let inserted = self.mount_at_node(parent, base_byte_offset, before_byte, subtree);
        // A byte cursor can record the raw field before interpreting its
        // entire EBSP. The field is already closed when we learn its escapes.
        if inserted != 0 {
            let mounted = self.tree.nodes[first].span;
            let raw = &mut self.tree.nodes[first - 1];
            if raw.parent == Some(parent)
                && raw.coding == BitCoding::Blob
                && matches!(raw.value, SyntaxValue::BytesRange { .. })
                && raw.span.start == mounted.start
                && raw.span.end == mounted.end
            {
                crate::inspect::arithmetic::account_escapes(
                    &mut raw.span,
                    &self.tree.ebsp_escapes,
                    false,
                );
            }
        }
        inserted
    }

    pub(in crate::inspect) fn mount_at_node(
        &mut self,
        parent: NodeId,
        base_byte_offset: u32,
        before_byte: u32,
        subtree: SyntaxTree,
    ) -> u32 {
        if parent == OMITTED || subtree.nodes.is_empty() {
            return 0;
        }
        let Some(parent_depth) = self.tree.get(parent).map(|n| usize::from(n.depth)) else {
            return 0;
        };
        let sub_max_depth = subtree
            .nodes
            .iter()
            .map(|n| usize::from(n.depth))
            .max()
            .unwrap_or(0);
        if parent_depth.saturating_add(1).saturating_add(sub_max_depth) >= MAX_DEPTH {
            self.omitted = true;
            return 0;
        }
        let mut usage = Usage::default();
        usage.include_tree(&subtree);
        if self.reserve(usage) {
            self.tree
                .mount_subtree_counting_escapes_before(
                    parent,
                    base_byte_offset,
                    subtree,
                    before_byte,
                )
                .1
        } else {
            0
        }
    }

    pub(crate) fn attach_to_last_node(
        &mut self,
        label: &'static str,
        bytes: Bytes,
        tree: SyntaxTree,
    ) {
        let mut usage = Usage {
            display: size_of::<super::SyntaxAttachment>() + bytes.len(),
            ..Default::default()
        };
        usage.include_tree(&tree);
        if !self.reserve(usage) {
            return;
        }
        let parent_node = self.tree.nodes.last().map(|n| n.id).unwrap_or(NodeId(0));
        self.tree.attach_decoded(parent_node, label, bytes, tree);
    }

    pub(crate) fn finish<T, E: fmt::Display>(
        mut self,
        end: BitPos,
        effective_bits: u32,
        parsed: Result<T, E>,
    ) -> InspectReport<T, E> {
        let err_status = if let Err(ref err) = parsed {
            let status = if self.tree.nodes.len() > 1 {
                self.latest_child_failure_since(NodeId(0))
            } else {
                NodeStatus::Invalid
            };
            if self.tree.diagnostics.is_empty() {
                let anchor = self.current_parent().unwrap_or(NodeId(0));
                let span = BitSpan::empty(end, BitOrder::Msb0);
                self.push_diagnostic(anchor, span, err.to_string());
            }
            Some(status)
        } else {
            None
        };

        self.exit_scope(NodeId(0), end, effective_bits, err_status);

        // Detached partitions can close out of order, while an unrelated
        // sibling is open. Adjust their actual enclosing byte fields once
        // all scopes have their final ends, without charging that sibling.
        for partition in self.escaped_partitions {
            let mut ancestor = Some(partition);
            while let Some(id) = ancestor {
                let node = &mut self.tree.nodes[id.index()];
                crate::inspect::arithmetic::account_escapes(
                    &mut node.span,
                    &self.tree.ebsp_escapes,
                    false,
                );
                ancestor = node.parent;
            }
        }

        // A mounted subtree may already have reported its own exhaustion.
        self.tree.output_budget_exhausted |= self.omitted;
        if self.omitted && !self.tree.has_budget_diagnostic() {
            self.tree.diagnostics.push(SyntaxDiagnostic {
                node_id: NodeId(0),
                span: BitSpan::empty(end, BitOrder::Msb0),
                message: super::BUDGET_EXHAUSTED_MESSAGE.into(),
            });
        }
        InspectReport {
            parsed,
            tree: self.tree,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::WireCodecError;

    const ROOT: FieldDescriptor = FieldDescriptor {
        name: "test",
        rust_name: "test",
        role: super::super::FieldRole::Scope,
        display: super::super::DisplayHint::Default,
        unit: None,
        key: "test/test@1",
        semantics: &crate::Semantics::NONE,
        owner: None,
    };

    #[test]
    fn unwinding_failed_scopes_preserves_the_real_escape_and_partial_last_byte() {
        let mut builder =
            SyntaxTreeBuilder::with_root(ScopeSpec::from_static(&ROOT), BitOrder::Msb0);
        let parent = builder.enter_scope(&ROOT, None, BitPos::from_byte(1), BitOrder::Msb0);
        let child = builder.enter_scope(&ROOT, None, BitPos::from_byte(2), BitOrder::Msb0);
        builder.ebsp_escapes_mut().push(4);
        let end = BitPos::new(6, 3);
        builder.push_node(
            &ROOT,
            None,
            BitSpan {
                start: BitPos::from_byte(2),
                end,
                effective_bits: 27,
                bit_order: BitOrder::Msb0,
            },
            BitCoding::Group,
            SyntaxValue::Group,
            None,
            NodeStatus::Truncated,
        );
        builder.exit_scope(parent, BitPos::from_byte(2), 8, Some(NodeStatus::Truncated));
        for (id, bits) in [(parent, 35), (child, 27)] {
            let span = builder.tree.nodes[id.index()].span;
            assert_eq!(span.end, end);
            assert_eq!(span.effective_bits, bits);
            assert!(span.has_emulation_prevention());
        }
    }

    #[test]
    fn output_limits_preserve_parse_result_and_scope_stack() {
        let root = ScopeSpec::from_static(&ROOT);
        for nodes in [true, false] {
            let mut builder = SyntaxTreeBuilder::with_root(root, BitOrder::Msb0);
            assert!(!builder.output_omitted());
            let pos = BitPos::from_byte(12);
            if nodes {
                for _ in 0..MAX_NODES + 2 {
                    builder.push_node(
                        &ROOT,
                        None,
                        BitSpan::empty(pos, BitOrder::Msb0),
                        BitCoding::Group,
                        SyntaxValue::Group,
                        None,
                        NodeStatus::Ok,
                    );
                }
            } else {
                builder.push_diagnostic(
                    NodeId(0),
                    BitSpan::empty(pos, BitOrder::Msb0),
                    "x".repeat(MAX_DIAGNOSTIC_BYTES + 1),
                );
            }
            assert!(builder.output_omitted());
            let omitted = builder.enter_scope(&ROOT, None, pos, BitOrder::Msb0);
            assert_eq!(omitted, OMITTED);
            builder.exit_scope(omitted, pos, 0, None);
            let report = builder.finish(pos, 96, Ok::<_, WireCodecError>(42));
            assert_eq!(report.parsed.unwrap(), 42);
            assert_eq!(report.tree.root().unwrap().span.end, pos);
            assert!(report.tree.nodes.len() <= MAX_NODES);
            assert_eq!(report.tree.diagnostics.len(), 1);
            assert!(report.tree.diagnostics[0].message.contains("budget"));
            assert!(report.tree.output_budget_exhausted);
            assert!(report.tree.is_partial());
            assert_eq!(report.tree.root().unwrap().status, NodeStatus::Ok);
        }
    }

    #[test]
    fn all_four_output_budgets_preserve_parse_result_and_root_ok_status() {
        let root = ScopeSpec::from_static(&ROOT);
        let pos = BitPos::from_byte(16);

        // 1. MAX_DEPTH
        {
            let mut builder = SyntaxTreeBuilder::with_root(root, BitOrder::Msb0);
            let mut scopes = Vec::new();
            for _ in 0..MAX_DEPTH + 5 {
                scopes.push(builder.enter_scope(&ROOT, None, pos, BitOrder::Msb0));
            }
            assert!(builder.output_omitted());
            assert!(scopes.iter().rev().any(|&id| id == OMITTED));
            for id in scopes.into_iter().rev() {
                builder.exit_scope(id, pos, 0, None);
            }
            let report = builder.finish(pos, 128, Ok::<_, WireCodecError>(1));
            assert_eq!(report.parsed.unwrap(), 1);
            assert!(report.tree.output_budget_exhausted);
            assert!(report.tree.is_partial());
            assert_eq!(report.tree.root().unwrap().status, NodeStatus::Ok);
            assert!(
                report
                    .tree
                    .nodes
                    .iter()
                    .all(|n| usize::from(n.depth) < MAX_DEPTH)
            );
        }

        // 2. MAX_DISPLAY_BYTES
        {
            let mut builder = SyntaxTreeBuilder::with_root(root, BitOrder::Msb0);
            builder.label_scope(|| Cow::Owned("a".repeat(MAX_DISPLAY_BYTES + 1)));
            assert!(builder.output_omitted());
            let report = builder.finish(pos, 128, Ok::<_, WireCodecError>(2));
            assert_eq!(report.parsed.unwrap(), 2);
            assert!(report.tree.output_budget_exhausted);
            assert!(report.tree.is_partial());
            assert_eq!(report.tree.root().unwrap().status, NodeStatus::Ok);
        }

        // 3. MAX_NODES
        {
            let mut builder = SyntaxTreeBuilder::with_root(root, BitOrder::Msb0);
            for _ in 0..MAX_NODES + 2 {
                builder.push_node(
                    &ROOT,
                    None,
                    BitSpan::empty(pos, BitOrder::Msb0),
                    BitCoding::Group,
                    SyntaxValue::Group,
                    None,
                    NodeStatus::Ok,
                );
            }
            let report = builder.finish(pos, 128, Ok::<_, WireCodecError>(3));
            assert_eq!(report.parsed.unwrap(), 3);
            assert!(report.tree.output_budget_exhausted);
            assert!(report.tree.is_partial());
            assert_eq!(report.tree.root().unwrap().status, NodeStatus::Ok);
            assert!(report.tree.nodes.len() <= MAX_NODES);
        }

        // 4. MAX_DIAGNOSTIC_BYTES
        {
            let mut builder = SyntaxTreeBuilder::with_root(root, BitOrder::Msb0);
            builder.push_diagnostic(
                NodeId(0),
                BitSpan::empty(pos, BitOrder::Msb0),
                "x".repeat(MAX_DIAGNOSTIC_BYTES + 1),
            );
            let report = builder.finish(pos, 128, Ok::<_, WireCodecError>(4));
            assert_eq!(report.parsed.unwrap(), 4);
            assert!(report.tree.output_budget_exhausted);
            assert!(report.tree.is_partial());
            assert_eq!(report.tree.root().unwrap().status, NodeStatus::Ok);
        }
    }

    #[test]
    fn finish_keeps_budget_exhaustion_reported_by_a_mounted_subtree() {
        let root = ScopeSpec::from_static(&ROOT);
        let pos = BitPos::from_byte(4);
        let mut child = SyntaxTreeBuilder::with_root(root, BitOrder::Msb0);
        child.label_scope(|| Cow::Owned("a".repeat(MAX_DISPLAY_BYTES + 1)));
        let sub = child.finish(pos, 32, Ok::<_, WireCodecError>(())).tree;
        assert!(sub.output_budget_exhausted);

        let mut parent = SyntaxTreeBuilder::with_root(root, BitOrder::Msb0);
        parent.mount_at_node(NodeId(0), 0, 4, sub);
        assert!(
            !parent.output_omitted(),
            "the parent itself stayed within budget"
        );
        let report = parent.finish(pos, 32, Ok::<_, WireCodecError>(()));
        assert!(report.tree.output_budget_exhausted);
        assert!(report.tree.is_partial());
        let budget_diags = report
            .tree
            .diagnostics
            .iter()
            .filter(|d| d.message == super::super::BUDGET_EXHAUSTED_MESSAGE)
            .count();
        assert_eq!(budget_diags, 1);
    }

    fn leaf(builder: &mut SyntaxTreeBuilder, pos: BitPos) -> NodeId {
        builder.push_node(
            &ROOT,
            None,
            BitSpan::empty(pos, BitOrder::Msb0),
            BitCoding::Flag,
            SyntaxValue::Bool(true),
            None,
            NodeStatus::Ok,
        )
    }

    #[test]
    fn max_depth_bounds_leaves_in_the_deepest_scope_and_in_mounted_subtrees() {
        let root = ScopeSpec::from_static(&ROOT);
        let pos = BitPos::from_byte(1);

        // A leaf inside the deepest allowed scope would sit at depth MAX_DEPTH.
        let mut builder = SyntaxTreeBuilder::with_root(root, BitOrder::Msb0);
        for _ in 0..MAX_DEPTH - 1 {
            builder.enter_scope(&ROOT, None, pos, BitOrder::Msb0);
        }
        assert!(!builder.output_omitted());
        assert_eq!(leaf(&mut builder, pos), OMITTED);
        assert!(builder.output_omitted());
        let report = builder.finish(pos, 8, Ok::<_, WireCodecError>(()));
        assert!(report.tree.output_budget_exhausted);
        assert!(
            report
                .tree
                .nodes
                .iter()
                .all(|n| usize::from(n.depth) < MAX_DEPTH)
        );

        // A mounted subtree whose leaf would land at depth MAX_DEPTH is rejected as a whole.
        let mut sub = SyntaxTreeBuilder::with_root(root, BitOrder::Msb0);
        leaf(&mut sub, pos);
        let sub = sub.finish(pos, 8, Ok::<_, WireCodecError>(())).tree;
        let mut builder = SyntaxTreeBuilder::with_root(root, BitOrder::Msb0);
        for _ in 0..MAX_DEPTH - 2 {
            builder.enter_scope(&ROOT, None, pos, BitOrder::Msb0);
        }
        builder.mount_at_current_scope(0, 0, sub);
        assert!(builder.output_omitted());
        let report = builder.finish(pos, 8, Ok::<_, WireCodecError>(()));
        assert!(
            report
                .tree
                .nodes
                .iter()
                .all(|n| usize::from(n.depth) < MAX_DEPTH)
        );
    }
}
