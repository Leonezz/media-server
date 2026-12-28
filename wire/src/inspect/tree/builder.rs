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

    /// A mounted subtree shares the destination's one root notice.
    pub(super) fn include_mounted(&mut self, tree: &SyntaxTree) {
        self.include(tree, false);
    }

    /// An attachment retains its own byte domain and its own notice.
    pub(super) fn include_attachment(&mut self, tree: &SyntaxTree, bytes: usize) {
        self.display += size_of::<super::SyntaxAttachment>() + bytes;
        self.include(tree, true);
    }

    fn include(&mut self, tree: &SyntaxTree, retain_notice: bool) {
        self.nodes += tree.nodes.len();
        for node in &tree.nodes {
            self.display += display_bytes(&node.value, node.meaning.as_deref());
        }
        for diag in &tree.diagnostics {
            if retain_notice || !diag.is_budget_notice() {
                self.diagnostics += size_of::<SyntaxDiagnostic>() + diag.message.len();
            }
        }
        for attachment in &tree.attachments {
            self.include_attachment(&attachment.tree, attachment.bytes.len());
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

    pub(in crate::inspect) fn annotate_field(
        &mut self,
        field: FieldSpec,
        f: impl FnOnce() -> (SyntaxValue, Option<Cow<'static, str>>),
    ) {
        if self.omitted {
            return;
        }
        let Some(node) = self.tree.nodes.last().filter(|node| {
            node.parent == self.current_parent()
                && node.status == NodeStatus::Ok
                && node.coding != BitCoding::Group
                && std::ptr::eq(node.desc, field.descriptor())
        }) else {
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

    pub(in crate::inspect) fn invalidate_field(
        &mut self,
        field: FieldSpec,
        message: &impl fmt::Display,
    ) {
        // The latest occurrence may no longer be visible. Do not blame
        // an earlier retained field sharing the same descriptor.
        if self.omitted {
            self.tree.omitted_child_failure = true;
            return;
        }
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
            self.push_diagnostic(id, span, message.to_string());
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
            self.tree.omitted_child_failure |= self.omitted;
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
            if self.omitted {
                // Keep the visible field's status without formatting a
                // diagnostic that can no longer be recorded.
                self.tree.omitted_child_failure = true;
            } else {
                self.push_diagnostic(id, span, error.to_string());
            }
        }
    }

    #[inline]
    fn current_depth(&self) -> u16 {
        self.scope_stack.len() as u16
    }
    pub(in crate::inspect) fn push_omitted_range(
        &mut self,
        desc: &'static FieldDescriptor,
        start_index: usize,
        end_index: usize,
        total: u32,
        span: BitSpan,
    ) {
        if self.output_omitted() {
            return;
        }
        let start_index = u32::try_from(start_index).unwrap_or(u32::MAX);
        let end_index = u32::try_from(end_index).unwrap_or(u32::MAX);
        let count = end_index.saturating_sub(start_index);
        self.push_node(
            desc,
            None,
            span,
            BitCoding::Group,
            SyntaxValue::OmittedRange {
                start_index,
                end_index,
                total,
            },
            Some(Cow::Owned(format!(
                "{count} entries omitted ({start_index}..{end_index} of {total})"
            ))),
            NodeStatus::Ok,
        );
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
        // MAX_DEPTH bounds every node, not only scopes.
        if usize::from(self.current_depth()) >= MAX_DEPTH
            || !self.reserve(Usage {
                nodes: 1,
                display: display_bytes(&value, meaning.as_deref()),
                ..Default::default()
            })
        {
            self.omitted = true;
            self.tree.omitted_child_failure |= status != NodeStatus::Ok;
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
        let (meaning, status) = match &result {
            Ok(value) => (value.inspect_label(), NodeStatus::Ok),
            Err(_) => (None, NodeStatus::Invalid),
        };
        let id = self.push_node(field.descriptor(), None, span, coding, raw, meaning, status);
        if let Err(err) = &result {
            self.push_diagnostic(id, span, err.to_string());
        }
        result
    }

    pub(crate) fn push_diagnostic(&mut self, node_id: NodeId, span: BitSpan, message: String) {
        if node_id == OMITTED
            || !self.reserve(Usage {
                diagnostics: size_of::<SyntaxDiagnostic>() + message.len(),
                ..Default::default()
            })
        {
            self.tree.omitted_child_failure = true;
            return;
        }
        self.tree
            .diagnostics
            .push(SyntaxDiagnostic::error(node_id, span, message));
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

    /// A nested output notice cannot explain a failing enclosing scope.
    pub(crate) fn has_error_since(&self, start: usize) -> bool {
        self.tree
            .diagnostics
            .iter()
            .skip(start)
            .any(|d| !d.is_budget_notice())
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

    pub(crate) fn exit_scope(
        &mut self,
        scope_id: NodeId,
        end: BitPos,
        effective_bits: u32,
        failed_status: Option<NodeStatus>,
    ) {
        if scope_id == OMITTED {
            self.tree.omitted_child_failure |= failed_status.is_some();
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
            self.tree.omitted_child_failure |= tree.omitted_child_failure
                || tree.nodes[free..]
                    .iter()
                    .any(|n| n.status != NodeStatus::Ok);
            tree.nodes.truncate(free);
            tree.length_bounds
                .retain(|b| b.prefix.index() < free && b.payload.index() < free);
            tree.attachments.retain(|a| a.parent_node.index() < free);
            tree.diagnostics.retain(|d| {
                let keep = d.node_id.index() < free;
                self.tree.omitted_child_failure |= !keep && !d.is_budget_notice();
                keep
            });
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

    /// Preserve one fact about suppressed input without spending more
    /// output budget. A budget-only diagnostic does not indicate failure.
    fn omit_subtree(&mut self, tree: &SyntaxTree) {
        self.omitted = true;
        self.tree.omitted_child_failure |= tree.omitted_child_failure
            || tree.has_non_budget_diagnostics()
            || tree.nodes.iter().any(|node| node.status != NodeStatus::Ok);
    }

    pub(in crate::inspect) fn mount_at_node(
        &mut self,
        parent: NodeId,
        base_byte_offset: u32,
        before_byte: u32,
        subtree: SyntaxTree,
    ) -> u32 {
        if parent == OMITTED || self.omitted {
            self.omit_subtree(&subtree);
            return 0;
        }
        if subtree.nodes.is_empty() {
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
            self.omit_subtree(&subtree);
            return 0;
        }
        let mut usage = Usage::default();
        usage.include_mounted(&subtree);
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
            self.omit_subtree(&subtree);
            0
        }
    }

    pub(crate) fn attach_to_last_node(
        &mut self,
        label: &'static str,
        bytes: Bytes,
        tree: SyntaxTree,
    ) {
        let mut usage = Usage::default();
        usage.include_attachment(&tree, bytes.len());
        if !self.reserve(usage) {
            self.omit_subtree(&tree);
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
            if !self.tree.has_non_budget_diagnostics() {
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
        if self.omitted || self.tree.output_budget_exhausted {
            self.tree.note_budget_exhaustion();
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
            assert!(report.tree.diagnostics[0].is_budget_notice());
            assert_eq!(report.tree.omitted_child_failure, !nodes);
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
    fn diagnostic_identity_survives_redaction_and_omitted_mounts() {
        let root = ScopeSpec::from_static(&ROOT);
        let pos = BitPos::from_byte(4);
        let mut child = SyntaxTreeBuilder::with_root(root, BitOrder::Msb0);
        child.push_diagnostic(
            NodeId(0),
            BitSpan::empty(pos, BitOrder::Msb0),
            super::super::BUDGET_EXHAUSTED_MESSAGE.into(),
        );
        let mut tree = child.finish(pos, 32, Ok::<_, WireCodecError>(())).tree;
        assert!(tree.has_non_budget_diagnostics());
        tree.diagnostics[0].message.clear();
        let mut parent = SyntaxTreeBuilder::with_root(root, BitOrder::Msb0);
        parent.omit_output();
        parent.mount_at_node(NodeId(0), 0, 4, tree);
        let mut outer = parent.finish(pos, 32, Ok::<_, WireCodecError>(())).tree;
        assert_eq!(
            outer.coverage().failed_child,
            Some(crate::ChildFailure::Omitted)
        );
        outer.diagnostics[0].message.clear();
        assert!(!outer.has_non_budget_diagnostics());
    }

    #[test]
    fn finish_keeps_budget_exhaustion_reported_by_a_mounted_subtree() {
        let root = ScopeSpec::from_static(&ROOT);
        let pos = BitPos::from_byte(4);
        let mut child = SyntaxTreeBuilder::with_root(root, BitOrder::Msb0);
        child.label_scope(|| Cow::Owned("a".repeat(MAX_DISPLAY_BYTES + 1)));
        let sub = child.finish(pos, 32, Ok::<_, WireCodecError>(())).tree;
        assert!(sub.output_budget_exhausted);

        let mut failed = SyntaxTreeBuilder::with_root(root, BitOrder::Msb0);
        let before = failed.diagnostics_len();
        failed.mount_at_node(NodeId(0), 0, 4, sub.clone());
        assert!(!failed.has_error_since(before));
        let error = WireCodecError::InvalidData("outer record failed");
        let diagnostics = failed.finish(pos, 32, Err::<(), _>(error)).tree.diagnostics;
        assert!(diagnostics.iter().any(|d| d.is_budget_notice()));
        assert!(
            diagnostics
                .iter()
                .any(|d| d.message.contains("outer record failed") && d.span.start == pos)
        );

        let mut parent = SyntaxTreeBuilder::with_root(root, BitOrder::Msb0);
        parent.usage.diagnostics = MAX_DIAGNOSTIC_BYTES;
        // Attachments keep their own notices in a different byte domain.
        // Unlike a mount, this copy must fit the enclosing diagnostic limit.
        let mut attached = SyntaxTreeBuilder::with_root(root, BitOrder::Msb0);
        attached.usage.diagnostics = MAX_DIAGNOSTIC_BYTES;
        attached.attach_to_last_node("extra", Bytes::new(), sub.clone());
        assert!(attached.output_omitted());
        assert!(attached.tree.attachments.is_empty());
        assert!(!attached.tree.omitted_child_failure);

        parent.mount_at_node(NodeId(0), 0, 4, sub.clone());
        parent.mount_at_node(NodeId(0), 0, 4, sub);
        assert!(
            !parent.output_omitted(),
            "the parent itself stayed within budget"
        );
        let report = parent.finish(pos, 32, Ok::<_, WireCodecError>(()));
        assert!(report.tree.output_budget_exhausted);
        assert!(!report.tree.has_non_budget_diagnostics());
        assert!(report.tree.is_partial());
        assert_eq!(report.tree.coverage().failed_child, None);
        let budget_diags = report
            .tree
            .diagnostics
            .iter()
            .filter(|d| d.is_budget_notice())
            .count();
        assert_eq!(budget_diags, 1);
        assert_eq!(report.tree.diagnostics[0].node_id, NodeId(0));
        assert_eq!(report.tree.diagnostics[0].span.start, pos);
    }

    #[test]
    fn clipping_a_partition_cannot_leave_a_dangling_attachment() {
        let root = ScopeSpec::from_static(&ROOT);
        let mut partition = SyntaxTreeBuilder::with_root(root, BitOrder::Msb0);
        let start = BitPos::from_byte(0);
        let end = BitPos::from_byte(4);
        let last = partition.enter_scope(&ROOT, None, start, BitOrder::Msb0);
        partition.exit_scope(last, end, 32, None);
        partition.attach_to_last_node("extra", Bytes::new(), SyntaxTree::default());
        let sub = partition.finish(end, 32, Ok::<_, WireCodecError>(())).tree;
        assert_eq!(sub.attachments[0].parent_node, last);
        let mut parent = SyntaxTreeBuilder::with_root(root, BitOrder::Msb0);
        parent.tree.nodes[0].span = BitSpan::from_byte_range(0, 4);
        parent.usage.nodes = MAX_NODES - 1;
        parent.mount_partition(NodeId(0), 0, sub);
        let mounted = parent.finish(end, 32, Ok::<_, WireCodecError>(())).tree;
        assert_eq!(mounted.nodes.len(), 2);
        assert!(mounted.attachments.is_empty());
        assert!(mounted.output_budget_exhausted);
        assert_eq!(mounted.coverage().failed_child, None);
    }

    #[test]
    fn omitted_failure_outlives_the_node_budget_and_does_not_invent_a_location() {
        let root = ScopeSpec::from_static(&ROOT);
        let pos = BitPos::from_byte(4);
        for status in [None, Some(NodeStatus::Invalid), Some(NodeStatus::Truncated)] {
            let mut builder = SyntaxTreeBuilder::with_root(root, BitOrder::Msb0);
            builder.omit_output();
            let id = builder.enter_scope(&ROOT, None, pos, BitOrder::Msb0);
            assert_eq!(id, OMITTED);
            builder.exit_scope(id, pos, 0, status);
            let tree = builder.finish(pos, 32, Ok::<_, WireCodecError>(())).tree;
            let coverage = tree.coverage();
            assert!(coverage.budget_exhausted && coverage.root_ok);
            assert_eq!(tree.nodes.len(), 1);
            assert_eq!(tree.diagnostics.len(), 1);
            assert_eq!(
                coverage.failed_child,
                status.map(|_| crate::ChildFailure::Omitted)
            );

            let mut outer = SyntaxTreeBuilder::with_root(root, BitOrder::Msb0);
            outer.mount_at_node(NodeId(0), 0, 4, tree);
            let mounted = outer.finish(pos, 32, Ok::<_, WireCodecError>(())).tree;
            assert_eq!(mounted.coverage().failed_child, coverage.failed_child);
        }
    }

    #[test]
    fn rejected_subtree_reports_its_failure_separately_from_budget_exhaustion() {
        let root = ScopeSpec::from_static(&ROOT);
        let pos = BitPos::from_byte(1);
        for failed in [false, true] {
            let child = SyntaxTreeBuilder::with_root(root, BitOrder::Msb0);
            let result = if failed {
                Err(WireCodecError::InvalidData("child"))
            } else {
                Ok(())
            };
            let subtree = child.finish(pos, 8, result).tree;
            let mut outer = SyntaxTreeBuilder::with_root(root, BitOrder::Msb0);
            outer.omit_output();
            outer.mount_at_node(NodeId(0), 0, 1, subtree);
            let tree = outer.finish(pos, 8, Ok::<_, WireCodecError>(())).tree;
            let coverage = tree.coverage();
            assert!(coverage.budget_exhausted && coverage.root_ok);
            assert_eq!(tree.nodes.len(), 1);
            assert_eq!(
                coverage.failed_child,
                failed.then_some(crate::ChildFailure::Omitted)
            );
        }
    }

    #[test]
    fn invalidating_an_omitted_repeat_does_not_mark_an_earlier_value() {
        let mut builder =
            SyntaxTreeBuilder::with_root(ScopeSpec::from_static(&ROOT), BitOrder::Msb0);
        let pos = BitPos::from_byte(1);
        let kept = leaf(&mut builder, pos);
        builder.omit_output();
        assert_eq!(leaf(&mut builder, pos), OMITTED);
        builder.invalidate_field(FieldSpec::from_static(&ROOT), &"last");
        let tree = builder.finish(pos, 8, Ok::<_, WireCodecError>(())).tree;
        assert_eq!(tree.get(kept).unwrap().status, NodeStatus::Ok);
        assert_eq!(
            tree.coverage().failed_child,
            Some(crate::ChildFailure::Omitted)
        );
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
