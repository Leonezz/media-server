//! Syntax nodes, tree navigation and inspection reports.
mod builder;
mod graft;
mod schema;
mod span;
#[cfg(test)]
mod tests;

use std::{borrow::Cow, fmt};

use bytes::Bytes;

pub(crate) use builder::SyntaxTreeBuilder;
pub(super) use builder::{MAX_DEPTH, MAX_NODES};
pub use graft::{Graft, GraftError, PendingNode};
pub use schema::{
    ComputedSpec, DisplayHint, FieldDescriptor, FieldRole, FieldSpec, InspectLabel, ScopeSpec,
    ScopeTarget, StructSchema,
};
pub use span::{BitCoding, BitOrder, BitPos, BitSpan, subslice_byte_range};

/// Typed field value avoiding heap formatting for numeric primitives and copying for large payloads.
#[derive(Debug, Clone, PartialEq)]
pub enum SyntaxValue {
    Group,
    Incomplete,
    Bool(bool),
    UInt(u64),
    Int(i64),
    Float(f64),
    BytesRange {
        start: u32,
        len: u32,
    },
    Text(Cow<'static, str>),
    /// Contiguous range of table entries or coding symbols omitted from the current view.
    ///
    /// All underlying bytes are still decoded and validated identically to `WireDecode`; this node
    /// tracks the exact wire span and index bounds so callers can expand on demand.
    OmittedRange {
        start_index: u32,
        end_index: u32,
        total: u32,
    },
}

impl SyntaxValue {
    pub fn format_with_hint(&self, hint: DisplayHint, effective_bits: u32) -> String {
        match (self, hint) {
            (Self::UInt(v), DisplayHint::Hex) => {
                if effective_bits == 0 {
                    format!("{v:#x}")
                } else {
                    let nibbles = (effective_bits as usize).div_ceil(4).max(2);
                    format!("{v:#0width$x}", width = nibbles + 2)
                }
            }
            (Self::UInt(v), DisplayHint::Binary) => {
                if effective_bits == 0 {
                    format!("{v:#b}")
                } else {
                    let width = (effective_bits as usize).max(1);
                    format!("{v:#0width$b}", width = width + 2)
                }
            }
            (Self::UInt(v), DisplayHint::FourCc) => {
                let bytes = (*v as u32).to_be_bytes();
                if bytes.iter().all(|b| b.is_ascii_graphic() || *b == b' ') {
                    let s = std::str::from_utf8(&bytes).unwrap_or("????");
                    format!("'{s}' ({v:#010x})")
                } else {
                    format!("{v:#010x}")
                }
            }
            _ => self.to_string(),
        }
    }
}

impl fmt::Display for SyntaxValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Group => f.write_str("{...}"),
            Self::Incomplete => f.write_str("<truncated>"),
            Self::Bool(v) => write!(f, "{v}"),
            Self::UInt(v) => write!(f, "{v}"),
            Self::Int(v) => write!(f, "{v}"),
            Self::Float(v) => write!(f, "{v}"),
            Self::BytesRange { start, len } => write!(f, "<{len} bytes @ {start}>"),
            Self::Text(s) => write!(f, "\"{s}\""),
            Self::OmittedRange {
                start_index,
                end_index,
                total,
            } => {
                let count = end_index.saturating_sub(*start_index);
                write!(
                    f,
                    "<{count} entries [{start_index}..{end_index} of {total}]>"
                )
            }
        }
    }
}

/// Decode health status of an individual [`SyntaxNode`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NodeStatus {
    #[default]
    Ok,
    /// Hit unexpected EOF while reading this field or an enclosed child field.
    Truncated,
    /// Raw bits were read, but violated a normative constraint.
    Invalid,
}

/// Arena index of a [`SyntaxNode`] inside [`SyntaxTree::nodes`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NodeId(pub u32);

impl NodeId {
    #[inline]
    pub const fn index(self) -> usize {
        self.0 as usize
    }
}

/// Flat pre-order arena node backed by an 8-byte compile-time [`FieldDescriptor`] pointer.
#[derive(Debug, Clone, PartialEq)]
pub struct SyntaxNode {
    pub id: NodeId,
    pub parent: Option<NodeId>,
    pub depth: u16,
    pub desc: &'static FieldDescriptor,
    pub index: Option<u32>,
    pub span: BitSpan,
    pub coding: BitCoding,
    pub value: SyntaxValue,
    pub meaning: Option<Cow<'static, str>>,
    pub status: NodeStatus,
}

impl SyntaxNode {
    #[inline]
    pub const fn name(&self) -> &'static str {
        self.desc.name
    }

    #[inline]
    pub const fn role(&self) -> FieldRole {
        self.desc.role
    }

    /// Only a nonempty uninterpreted range makes coverage partial. An empty
    /// extension or a field that failed before reading any data owns no bits.
    #[inline]
    pub const fn is_opaque(&self) -> bool {
        matches!(self.role(), FieldRole::Opaque) && self.span.effective_bits > 0
    }

    #[inline]
    pub const fn display_hint(&self) -> DisplayHint {
        self.desc.display
    }

    #[inline]
    pub const fn unit(&self) -> Option<&'static str> {
        self.desc.unit
    }

    #[inline]
    pub const fn doc(&self) -> Option<&'static str> {
        self.desc.semantics.summary
    }

    /// Format `name`, `name[index]`, or `name[start..end]` for omitted table ranges.
    pub fn display_name(&self) -> Cow<'static, str> {
        if let SyntaxValue::OmittedRange {
            start_index,
            end_index,
            ..
        } = self.value
        {
            return Cow::Owned(format!("{}[{start_index}..{end_index}]", self.desc.name));
        }
        match self.index {
            Some(idx) => Cow::Owned(format!("{}[{idx}]", self.desc.name)),
            None => Cow::Borrowed(self.desc.name),
        }
    }

    pub fn formatted_value(&self) -> String {
        let bit_width_hint = match self.coding {
            BitCoding::Flag
            | BitCoding::Bits(_)
            | BitCoding::SignedBits(_)
            | BitCoding::BytesBe(_)
            | BitCoding::BytesLe(_) => self.span.effective_bits,
            _ => 0,
        };
        self.value
            .format_with_hint(self.desc.display, bit_width_hint)
    }
}

/// Structured error attached to a specific [`NodeId`] and [`BitSpan`] on partial/failed inspection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyntaxDiagnostic {
    pub node_id: NodeId,
    pub span: BitSpan,
    pub message: String,
    kind: DiagnosticKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiagnosticKind {
    Error,
    OutputBudget,
}

/// Result of reverse hit-testing a physical [`BitPos`] inside a [`SyntaxTree`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BitHit {
    /// Deepest syntax node covering the queried bit.
    Node(NodeId),
    /// The queried byte is an ITU-T `0x03` emulation-prevention escape byte.
    EmulationPreventionByte {
        byte: u32,
        enclosing_node: Option<NodeId>,
    },
    /// Outside any recorded span.
    None,
}

/// Decoded payload attached to a [`SyntaxNode`] when the child lives in a transformed
/// coordinate space (e.g., Base64 `sprop-sps` in SDP, hex string, decompression, or decryption)
/// rather than a 1:1 physical byte subslice of the parent wire buffer.
#[derive(Debug, Clone)]
pub struct SyntaxAttachment {
    pub parent_node: NodeId,
    pub label: &'static str,
    pub bytes: Bytes,
    pub tree: SyntaxTree,
}

/// Diagnostic message recorded once on the root when output hits a safety budget.
pub(crate) const BUDGET_EXHAUSTED_MESSAGE: &str = "inspection output budget exhausted";

impl SyntaxDiagnostic {
    /// An input or inspection error, even if its text matches a fixed notice.
    pub fn error(node_id: NodeId, span: BitSpan, message: String) -> Self {
        Self {
            node_id,
            span,
            message,
            kind: DiagnosticKind::Error,
        }
    }

    fn budget_notice(end: BitPos) -> Self {
        Self {
            node_id: NodeId(0),
            span: BitSpan::empty(end, BitOrder::Msb0),
            message: BUDGET_EXHAUSTED_MESSAGE.into(),
            kind: DiagnosticKind::OutputBudget,
        }
    }

    /// Redaction and localization must not change diagnostic classification.
    pub fn is_budget_notice(&self) -> bool {
        self.kind == DiagnosticKind::OutputBudget
    }
}

/// A failed child may lie beyond the output budget. Never substitute
/// a retained ancestor's location for a node that was not emitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChildFailure {
    Node(NodeId),
    /// A recovered error has a diagnostic span but no failed field.
    Diagnostic(BitPos),
    Omitted,
}

/// Facts about how much of the decoded input a [`SyntaxTree`] currently shows.
///
/// This carries no wording: presentation layers decide what to claim from it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Coverage {
    /// Table entries covered by unexpanded [`SyntaxValue::OmittedRange`] nodes.
    pub omitted_entries: u64,
    /// Number of unexpanded [`SyntaxValue::OmittedRange`] nodes.
    pub omitted_ranges: usize,
    /// Number of populated fields whose internal syntax was left uninterpreted.
    pub opaque_ranges: usize,
    /// Output hit a syntax tree safety budget.
    pub budget_exhausted: bool,
    /// Whether the outer record decoded successfully.
    pub root_ok: bool,
    /// A nested parse failed but the enclosing record was retained.
    /// Output-budget diagnostics alone never indicate damaged input.
    pub failed_child: Option<ChildFailure>,
}

impl Coverage {
    /// There are omitted, opaque or budget-limited parts of the input.
    #[inline]
    pub const fn has_unexpanded_data(&self) -> bool {
        self.budget_exhausted || self.omitted_ranges > 0 || self.opaque_ranges > 0
    }

    #[inline]
    pub const fn is_partial(&self) -> bool {
        self.has_unexpanded_data() || self.failed_child.is_some()
    }
}

/// Progress measured by the cursor that actually attempted a length-prefixed payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PayloadProgress {
    /// Missing bytes at this boundary. No child ran and only the prefix was committed.
    ShortBy(u32),
    /// Bytes consumed by the child, even on error. The parent committed the
    /// complete declared slice before entering the child.
    Consumed(u32),
}

/// One execution of [`ByteCursor::length_prefixed`](crate::ByteCursor::length_prefixed)
/// with a complete length field. Both identifiers belong to the same tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LengthBound {
    /// Unsigned declared payload size. The node's coding carries the prefix width.
    pub prefix: NodeId,
    /// Bounded scope, or the attempted span of the available bytes on short input.
    pub payload: NodeId,
    /// Inspect the payload node's status separately for the child's outcome.
    pub progress: PayloadProgress,
}

impl LengthBound {
    fn remap(self, ids: &[Option<NodeId>]) -> Option<Self> {
        Some(Self {
            prefix: ids.get(self.prefix.index()).copied().flatten()?,
            payload: ids.get(self.payload.index()).copied().flatten()?,
            ..self
        })
    }
}

/// Arena-allocated syntax tree produced by on-demand wire/bitstream/text inspection.
#[derive(Debug, Default, Clone)]
pub struct SyntaxTree {
    pub nodes: Vec<SyntaxNode>,
    /// Sorted physical byte offsets of skipped `0x00 0x00 0x03` emulation-prevention bytes.
    pub ebsp_escapes: Vec<u32>,
    pub diagnostics: Vec<SyntaxDiagnostic>,
    /// Sparse, at most one per prefix/payload pair. Incomplete prefixes have
    /// a truncated field and no bound. Selecting one endpoint alone drops the relation.
    pub length_bounds: Vec<LengthBound>,
    /// Transformed-buffer child syntax trees (e.g. Base64-decoded SPS NALUs inside SDP `a=fmtp`).
    pub attachments: Vec<SyntaxAttachment>,
    /// True when output hit a syntax-tree safety budget (`MAX_NODES`, `MAX_DEPTH`,
    /// `MAX_DIAGNOSTIC_BYTES`, or `MAX_DISPLAY_BYTES`). Decoding itself is unaffected.
    pub output_budget_exhausted: bool,
    /// A failed field, scope or mounted subtree was dropped by that budget.
    /// This fact does not consume another node or diagnostic.
    pub omitted_child_failure: bool,
}

impl SyntaxTree {
    /// Node limit shared by initial inspection, attachments and subsequent grafts.
    pub const MAX_NODES: usize = builder::MAX_NODES;

    #[inline]
    pub fn root(&self) -> Option<&SyntaxNode> {
        self.nodes.first()
    }

    #[inline]
    pub fn get(&self, id: NodeId) -> Option<&SyntaxNode> {
        self.nodes.get(id.index())
    }

    /// Find a length operation by either endpoint. For bulk queries iterate
    /// [Self::length_bounds] once. Neither names nor equal lengths identify a pair.
    pub fn length_bound(&self, id: NodeId) -> Option<&LengthBound> {
        self.length_bounds
            .iter()
            .find(|b| b.prefix == id || b.payload == id)
    }

    /// Return all currently unexpanded [`SyntaxValue::OmittedRange`] nodes.
    ///
    /// Once an omitted range is lazily expanded into sub-ranges or leaf entries it gains children
    /// and is no longer counted here, preventing double-counting.
    pub fn omitted_ranges(&self) -> Vec<&SyntaxNode> {
        let mut has_child = vec![false; self.nodes.len()];
        for node in &self.nodes {
            if let Some(pid) = node.parent
                && let Some(slot) = has_child.get_mut(pid.index())
            {
                *slot = true;
            }
        }
        self.nodes
            .iter()
            .filter(|node| {
                matches!(node.value, SyntaxValue::OmittedRange { .. })
                    && !has_child[node.id.index()]
            })
            .collect()
    }

    /// Resolve an omitted table row in this tree's coordinate space.
    /// The table may begin with an omitted prefix and its indices need
    /// not start at zero. Arithmetic omissions count symbols instead.
    pub fn omitted_table_row(&self, id: NodeId, index: u32) -> Option<super::InspectFocus> {
        let node = self.get(id)?;
        let SyntaxValue::OmittedRange {
            start_index,
            end_index,
            ..
        } = node.value
        else {
            return None;
        };
        if !matches!(node.role(), FieldRole::Scope | FieldRole::Stored)
            || !(start_index..end_index).contains(&index)
        {
            return None;
        }
        let first = self.nodes[..=id.index()].iter().find(|row| {
            row.parent == node.parent
                && row.desc == node.desc
                && (row.index.is_some() || matches!(row.value, SyntaxValue::OmittedRange { .. }))
        })?;
        Some(super::InspectFocus::TableRow {
            table_start: first.span.start,
            index,
        })
    }

    /// True when at least one table entry range remains unexpanded in this tree.
    #[inline]
    pub fn has_omitted_ranges(&self) -> bool {
        !self.omitted_ranges().is_empty()
    }

    /// Prefer the diagnosed field over an enclosing failed scope. A
    /// diagnostic may itself be omitted if its output budget is exhausted.
    fn failed_child(&self) -> Option<ChildFailure> {
        if self.root()?.status != NodeStatus::Ok {
            return None;
        }
        self.diagnostics
            .iter()
            .filter_map(|d| self.get(d.node_id))
            .chain(self.nodes.iter().skip(1))
            .find(|node| node.status != NodeStatus::Ok)
            .map(|node| ChildFailure::Node(node.id))
            .or_else(|| {
                self.diagnostics
                    .iter()
                    .find(|d| !d.is_budget_notice())
                    .map(|d| ChildFailure::Diagnostic(d.span.start))
            })
            .or_else(|| self.omitted_child_failure.then_some(ChildFailure::Omitted))
    }

    /// Summarize pagination, uninterpreted data, budget and decode status.
    pub fn coverage(&self) -> Coverage {
        let omitted = self.omitted_ranges();
        Coverage {
            omitted_entries: omitted.iter().map(|n| omitted_len(n)).sum(),
            omitted_ranges: omitted.len(),
            opaque_ranges: self.nodes.iter().filter(|n| n.is_opaque()).count(),
            budget_exhausted: self.output_budget_exhausted,
            root_ok: self.root().is_some_and(|r| r.status == NodeStatus::Ok),
            failed_child: self.failed_child(),
        }
    }

    /// Other diagnostics can coexist with a budget notice, including a
    /// failed partition mount on an otherwise successful root.
    pub fn has_non_budget_diagnostics(&self) -> bool {
        self.diagnostics.iter().any(|d| !d.is_budget_notice())
    }

    // One notice per coordinate space. A builder may mount a subtree
    // before its own root closes, so refresh the position on finish.
    fn note_budget_exhaustion(&mut self) {
        self.output_budget_exhausted = true;
        let end = self.root().map_or(BitPos::from_byte(0), |r| r.span.end);
        if let Some(notice) = self.diagnostics.iter_mut().find(|d| d.is_budget_notice()) {
            notice.span = BitSpan::empty(end, BitOrder::Msb0);
        } else {
            self.diagnostics.push(SyntaxDiagnostic::budget_notice(end));
        }
    }

    #[cfg(test)]
    pub(crate) fn has_budget_diagnostic(&self) -> bool {
        self.diagnostics
            .iter()
            .any(SyntaxDiagnostic::is_budget_notice)
    }

    /// Total number of repeated table entries covered by unexpanded omitted ranges.
    pub fn omitted_entry_count(&self) -> u64 {
        self.omitted_ranges().into_iter().map(omitted_len).sum()
    }

    /// True for folded ranges, uninterpreted syntax, a failed child or limited output.
    #[inline]
    pub fn is_partial(&self) -> bool {
        self.output_budget_exhausted
            || self.nodes.iter().any(SyntaxNode::is_opaque)
            || self.failed_child().is_some()
            || self.has_omitted_ranges()
    }

    /// Reverse hit-test: locate the deepest leaf node (or `0x03` escape byte) owning `pos`.
    pub fn node_at_bit(&self, pos: BitPos) -> BitHit {
        let mut deepest: Option<&SyntaxNode> = None;
        for node in &self.nodes {
            if node.span.contains_bit(pos) {
                match deepest {
                    None => deepest = Some(node),
                    Some(prev) if node.depth >= prev.depth => deepest = Some(node),
                    _ => {}
                }
            }
        }
        if self.ebsp_escapes.binary_search(&pos.byte).is_ok() {
            return BitHit::EmulationPreventionByte {
                byte: pos.byte,
                enclosing_node: deepest.map(|n| n.id),
            };
        }
        match deepest {
            Some(n) => BitHit::Node(n.id),
            None => BitHit::None,
        }
    }

    /// Convert a physical wire byte index into its logical RBSP byte index (`None` if `wire_byte` is a `0x03` escape).
    pub fn rbsp_byte_offset(&self, wire_byte: u32) -> Option<u32> {
        match self.ebsp_escapes.binary_search(&wire_byte) {
            Ok(_) => None,
            Err(skipped_before) => Some(wire_byte - (skipped_before as u32)),
        }
    }

    /// Canonical dot-separated path relative to the root node (e.g. `"profile_tier_level.general_level_idc"` or `"csrc[1]"`).
    pub fn node_path(&self, id: NodeId) -> String {
        let mut segments = Vec::new();
        let mut cur = self.get(id);
        while let Some(node) = cur {
            if node.parent.is_none() {
                break;
            }
            segments.push(node.display_name());
            cur = node.parent.and_then(|pid| self.get(pid));
        }
        segments.reverse();
        segments.join(".")
    }

    /// Logical dot-separated path omitting any intermediate [`SyntaxValue::OmittedRange`] wrapper
    /// ancestors created by lazy table expansion.
    pub fn logical_node_path(&self, id: NodeId) -> String {
        let mut segments = Vec::new();
        let mut is_target = true;
        let mut cur = self.get(id);
        while let Some(node) = cur {
            if node.parent.is_none() {
                break;
            }
            if is_target || !matches!(node.value, SyntaxValue::OmittedRange { .. }) {
                segments.push(node.display_name());
            }
            is_target = false;
            cur = node.parent.and_then(|pid| self.get(pid));
        }
        segments.reverse();
        segments.join(".")
    }

    /// Look up a node by canonical or logical dot-separated path (accepts paths with or without
    /// the root node name, and falls back to suffix match when subtrees are mounted inside a
    /// container or lazily expanded under omitted range wrappers).
    pub fn find_by_path(&self, query: &str) -> Option<&SyntaxNode> {
        let trimmed = query.trim();
        let stripped = self
            .root()
            .and_then(|r| {
                trimmed
                    .strip_prefix(r.name())
                    .and_then(|rest| rest.strip_prefix('.'))
            })
            .unwrap_or(trimmed);

        if stripped.is_empty() {
            return self.root();
        }
        if let Some(exact) = self
            .nodes
            .iter()
            .skip(1)
            .find(|n| self.node_path(n.id) == stripped)
        {
            return Some(exact);
        }
        let suffix = format!(".{stripped}");
        if let Some(found) = self
            .nodes
            .iter()
            .skip(1)
            .find(|n| self.node_path(n.id).ends_with(&suffix))
        {
            return Some(found);
        }
        if let Some(exact) = self
            .nodes
            .iter()
            .skip(1)
            .find(|n| self.logical_node_path(n.id) == stripped)
        {
            return Some(exact);
        }
        self.nodes
            .iter()
            .skip(1)
            .find(|n| self.logical_node_path(n.id).ends_with(&suffix))
    }

    /// Return all node IDs in visual pre-order DFS order (correctly nesting subtrees added via
    /// [`Self::mount_subtree`]).
    pub fn preorder_ids(&self) -> Vec<NodeId> {
        if self.nodes.is_empty() {
            return Vec::new();
        }
        let mut children: Vec<Vec<NodeId>> = vec![Vec::new(); self.nodes.len()];
        let mut roots = Vec::new();
        for node in &self.nodes {
            match node.parent {
                Some(pid) if pid.index() < children.len() => {
                    children[pid.index()].push(node.id);
                }
                _ => roots.push(node.id),
            }
        }
        let mut out = Vec::with_capacity(self.nodes.len());
        let mut stack: Vec<NodeId> = roots.into_iter().rev().collect();
        while let Some(id) = stack.pop() {
            out.push(id);
            if let Some(ch) = children.get(id.index()) {
                for &cid in ch.iter().rev() {
                    stack.push(cid);
                }
            }
        }
        out
    }

    /// Return ancestor chain from root down to `id` inclusive (`[root, ..., id]`).
    pub fn ancestors_and_self(&self, id: NodeId) -> Vec<NodeId> {
        let mut chain = Vec::new();
        let mut cur = Some(id);
        let limit = self.nodes.len();
        while let Some(nid) = cur {
            if chain.len() >= limit {
                break;
            }
            let Some(node) = self.get(nid) else {
                break;
            };
            chain.push(nid);
            cur = node.parent;
        }
        chain.reverse();
        chain
    }

    /// Mount an independently inspected child [`SyntaxTree`] under `parent`, shifting all spans and `0x03` offsets by `base_byte_offset`.
    pub fn mount_subtree(
        &mut self,
        parent: NodeId,
        base_byte_offset: u32,
        subtree: SyntaxTree,
    ) -> Option<NodeId> {
        self.mount_subtree_counting_escapes_before(parent, base_byte_offset, subtree, 0)
            .0
    }

    pub(crate) fn mount_subtree_counting_escapes_before(
        &mut self,
        parent: NodeId,
        base_byte_offset: u32,
        subtree: SyntaxTree,
        before_byte: u32,
    ) -> (Option<NodeId>, u32) {
        let Some(parent_node) = self.get(parent) else {
            return (None, 0);
        };
        let parent_depth = parent_node.depth;
        if subtree.nodes.is_empty() {
            return (None, 0);
        }
        let id_shift = self.nodes.len() as u32;
        for mut node in subtree.nodes {
            node.id = NodeId(node.id.0 + id_shift);
            node.parent = match node.parent {
                Some(p) => Some(NodeId(p.0 + id_shift)),
                None => Some(parent),
            };
            node.depth += parent_depth + 1;
            node.span = node.span.shifted_bytes(base_byte_offset);
            if let SyntaxValue::BytesRange { start, len } = node.value {
                node.value = SyntaxValue::BytesRange {
                    start: start + base_byte_offset,
                    len,
                };
            }
            self.nodes.push(node);
        }
        self.length_bounds
            .extend(subtree.length_bounds.into_iter().map(|b| LengthBound {
                prefix: NodeId(b.prefix.0 + id_shift),
                payload: NodeId(b.payload.0 + id_shift),
                ..b
            }));
        let mut newly_inserted_before = 0u32;
        for esc in subtree.ebsp_escapes {
            let shifted = esc + base_byte_offset;
            if record_escape_sorted(&mut self.ebsp_escapes, shifted) && shifted < before_byte {
                newly_inserted_before += 1;
            }
        }
        for mut diag in subtree
            .diagnostics
            .into_iter()
            .filter(|d| !d.is_budget_notice())
        {
            diag.node_id = NodeId(diag.node_id.0 + id_shift);
            diag.span = diag.span.shifted_bytes(base_byte_offset);
            self.diagnostics.push(diag);
        }
        for mut att in subtree.attachments {
            att.parent_node = NodeId(att.parent_node.0 + id_shift);
            self.attachments.push(att);
        }
        if subtree.output_budget_exhausted {
            self.note_budget_exhaustion();
        }
        self.omitted_child_failure |= subtree.omitted_child_failure;
        (Some(NodeId(id_shift)), newly_inserted_before)
    }

    /// Attach a decoded child [`SyntaxTree`] living in its own transformed [`Bytes`] coordinate space to `parent_node`.
    pub fn attach_decoded(
        &mut self,
        parent_node: NodeId,
        label: &'static str,
        bytes: Bytes,
        tree: SyntaxTree,
    ) {
        self.attachments.push(SyntaxAttachment {
            parent_node,
            label,
            bytes,
            tree,
        });
    }

    /// Iterate over all decoded attachments bound to `parent_node`.
    pub fn attachments_for(&self, parent_node: NodeId) -> impl Iterator<Item = &SyntaxAttachment> {
        self.attachments
            .iter()
            .filter(move |a| a.parent_node == parent_node)
    }
}

impl fmt::Display for SyntaxTree {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for id in self.preorder_ids() {
            let Some(node) = self.get(id) else {
                continue;
            };
            for _ in 0..node.depth {
                f.write_str("  ")?;
            }
            let wire_bits = node.span.wire_bits();
            let eff = node.span.effective_bits;
            let span_note = if wire_bits > u64::from(eff) {
                format!("{eff}b, wire {wire_bits}b")
            } else {
                format!("{eff}b")
            };
            write!(
                f,
                "{} [{}..{} ({})] {} = {}",
                node.display_name(),
                node.span.start,
                node.span.end,
                span_note,
                node.coding,
                node.formatted_value()
            )?;
            if let Some(unit) = node.desc.unit {
                write!(f, " {unit}")?;
            }
            if let Some(meaning) = &node.meaning {
                write!(f, " ({meaning})")?;
            }
            if node.desc.role == FieldRole::Transient {
                f.write_str(" [transient]")?;
            } else if node.is_opaque() {
                f.write_str(" [opaque]")?;
            }
            if node.status != NodeStatus::Ok {
                write!(f, " [{:?}]", node.status)?;
            }
            writeln!(f)?;
        }
        Ok(())
    }
}

/// Complete inspection report: `tree` is always populated even when `parsed` returns `Err`.
#[derive(Debug)]
pub struct InspectReport<T, E> {
    pub parsed: Result<T, E>,
    pub tree: SyntaxTree,
}

impl<T, E> InspectReport<T, E> {
    #[inline]
    pub const fn is_ok(&self) -> bool {
        self.parsed.is_ok()
    }
}

pub(crate) fn record_escape_sorted(escapes: &mut Vec<u32>, wire_byte: u32) -> bool {
    if escapes.last().copied() != Some(wire_byte)
        && let Err(idx) = escapes.binary_search(&wire_byte)
    {
        escapes.insert(idx, wire_byte);
        return true;
    }
    false
}

fn omitted_len(node: &SyntaxNode) -> u64 {
    match node.value {
        SyntaxValue::OmittedRange {
            start_index,
            end_index,
            ..
        } => u64::from(end_index.saturating_sub(start_index)),
        _ => 0,
    }
}
