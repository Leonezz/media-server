mod explanation;
mod mount;
use mount::ScopedLimits;
mod transport;
mod unit;
use crate::{
    AnalysisSession, AnalyzerResult, ByteBacking, InspectTarget, LineageNode, PayloadKind,
};
pub use explanation::{CompositionClock, FieldExplanation, FieldMeasurement};
use std::fmt::Write;
use tokio_util::bytes::Bytes;
pub use transport::TransportPayload;
pub use unit::{UnitRegion, UnitScope};
pub use wire_codec::InspectFocus;
use wire_codec::{
    ByteCursor, Coverage, InspectReport, NodeId, StructSchema, SyntaxTree, WireCodecError,
    WireInspect, WireSchema,
};
use yams_diagnostics::{Diagnostic, Reason, reason};

/// A displayable inspection failure. The cause of an unsupported coding
/// tool survives grafting even when its original field is outside the page.
/// The message is for people. Consumers must not infer a cause from its text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InspectMessage {
    Invalid(String),
    Unsupported { summary: String, cause: Reason },
}

impl std::ops::Deref for InspectMessage {
    type Target = str;

    fn deref(&self) -> &str {
        match self {
            Self::Invalid(summary) | Self::Unsupported { summary, .. } => summary,
        }
    }
}

impl std::fmt::Display for InspectMessage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self)
    }
}

/// Result of running on-demand [`WireInspect`] / [`TextInspect`] on a single [`LineageNode`].
#[derive(Debug, Clone)]
pub struct InspectView {
    pub target: InspectTarget,
    pub profile: SyntaxProfile,
    pub label: String,
    pub backing: ByteBacking,
    pub payload_kind: PayloadKind,
    /// Exact byte buffer matching `tree`'s [`wire_codec::BitSpan`] coordinates 1:1.
    pub raw_bytes: Bytes,
    pub tree: SyntaxTree,
    pub error_message: Option<InspectMessage>,
    // A record can relay the message of a mounted child. By default
    // the message belongs to the record itself.
    error_node: Option<NodeId>,
    limits: ScopedLimits,
    snapshot: crate::SnapshotRef,
    source_frame: Option<crate::FrameId>,
    expansion: Option<&'static dyn NodeExpansion>,
    transport: Option<TransportPayload>,
    unit_pages: Option<UnitPages>,
    blocked_ranges: std::collections::HashSet<NodeId>,
}

/// Preserve record failures separately from a contextual reader's verdict.
/// A cold failure can be replaced later, so it must keep its node identity
/// even when another unit is expanded first.
#[derive(Debug, Clone, Default)]
struct UnitPages {
    // A standalone whole-unit page has no independent record. Its
    // reader can explain a rejected root with a typed unsupported tool.
    record: Option<RecordFailures>,
    by_unit: std::collections::HashMap<crate::SubUnitId, UnitOutcome>,
}

#[derive(Debug, Clone, Default)]
struct RecordFailures {
    nodes: Vec<NodeId>,
    omitted: bool,
}

impl RecordFailures {
    fn observe(
        &mut self,
        tree: &SyntaxTree,
        limits: &ScopedLimits,
        first_node: usize,
        first_issue: usize,
    ) {
        if tree.omitted_child_failure {
            let before = self.nodes.len();
            self.nodes.extend(limits.failed_since(first_node));
            self.omitted |= before == self.nodes.len();
        }
        self.nodes.extend(
            tree.nodes
                .iter()
                .skip(first_node)
                .filter(|node| node.status != wire_codec::NodeStatus::Ok)
                .map(|node| node.id),
        );
        self.nodes.extend(
            tree.diagnostics
                .iter()
                .skip(first_issue)
                .filter(|issue| !issue.is_budget_notice())
                .map(|issue| issue.node_id),
        );
    }

    fn remap(&mut self, ids: &[Option<NodeId>], region: UnitRegion, owner: Option<NodeId>) {
        // A partial branch cannot cure independently observed damage.
        // A whole AU supersedes its original diagnostics and root status.
        self.nodes.retain_mut(|id| {
            if region.scope == UnitScope::Whole && (Some(*id) == owner || *id == region.branch) {
                return false;
            }
            if let Some(mapped) = ids.get(id.index()).copied().flatten() {
                *id = mapped;
                true
            } else {
                self.omitted |= region.scope == UnitScope::Branch;
                false
            }
        });
    }

    fn failed(&self) -> bool {
        self.omitted || !self.nodes.is_empty()
    }
}

// A recovered wire error still affects the record summary, but it is
// not a decoder verdict on the whole unit. Only the backend can give one.
#[derive(Debug, Clone)]
enum UnitOutcome {
    Complete,
    SyntaxFailure,
    Reported(InspectMessage),
}

/// Inspect a specific [`LineageNode`] from a [`crate::lineage::LineageStack`], preserving outer
/// enclosing boundaries so continuous Hex viewers can render nested ranges simultaneously.
pub fn inspect_lineage_node(
    session: &AnalysisSession,
    node: &LineageNode,
) -> AnalyzerResult<InspectView> {
    inspect_target_bytes(
        session,
        node.target,
        &node.label,
        node.backing.clone(),
        node.frame_id,
    )
}

/// Immutable, on-demand syntax projection. Inspectors get the exact selected
/// source coordinates and cannot change the indexed records.
pub trait Inspector {
    fn transport_payload(
        &self,
        _target: InspectTarget,
        _tree: &SyntaxTree,
    ) -> Option<TransportPayload> {
        None
    }
    fn payload_kind(&self, target: InspectTarget, _bytes: &[u8]) -> PayloadKind {
        self.profile(target).payload
    }
    fn packet_label(&self, packet: &crate::PacketRecord) -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Owned(packet.protocol.clone())
    }
    fn profile(&self, _target: InspectTarget) -> SyntaxProfile {
        SyntaxProfile::default()
    }
    /// A field with a state-dependent interpretation inside a coded unit.
    /// The reader owns the schema. Consumers need no codec-specific names.
    /// A scope descriptor can be identical in unrelated schemas. Pass
    /// the owning root and the bytes in this tree's physical coordinates.
    fn contextual_unit(
        &self,
        _root: &wire_codec::SyntaxNode,
        _node: &wire_codec::SyntaxNode,
        _enclosing: &[u8],
    ) -> Option<(crate::SubUnitKind, UnitScope)> {
        None
    }
    fn unit(&self, _kind: crate::SubUnitKind) -> UnitProfile {
        UnitProfile::default()
    }
    fn packet_role(&self, _session: &AnalysisSession, p: &crate::PacketRecord) -> RecordRole {
        self.profile(p.inspect_target).role
    }
    fn expansion(&self, _target: InspectTarget) -> Option<&'static dyn NodeExpansion> {
        None
    }
    fn inspect(
        &self,
        session: &AnalysisSession,
        target: InspectTarget,
        label: &str,
        backing: ByteBacking,
        frame: Option<crate::FrameId>,
    ) -> AnalyzerResult<InspectView>;
}

pub fn inspect_target_bytes(
    session: &AnalysisSession,
    target: InspectTarget,
    label: &str,
    backing: ByteBacking,
    frame: Option<crate::FrameId>,
) -> AnalyzerResult<InspectView> {
    if let Some(inspector) = session.queries().inspector() {
        let mut view = inspector.inspect(session, target, label, backing, frame)?;
        view.source_frame = frame;
        return Ok(view);
    }
    inspect_raw(session, label, backing)
}

pub fn inspect_raw(
    session: &AnalysisSession,
    label: &str,
    backing: ByteBacking,
) -> AnalyzerResult<InspectView> {
    let bytes = backing.bytes(session)?;
    let (_, tree, error) = from_report(&bytes, Raw::inspect_bytes(bytes.clone()));
    Ok(InspectView::new(
        session,
        InspectTarget::RawBytes,
        label,
        backing,
        bytes,
        tree,
        error.map(InspectMessage::Invalid),
    ))
}

impl ByteBacking {
    /// Translate an original byte into the inspected input. Reassembly is
    /// reversible only for fragments that exactly cover the local bytes.
    pub fn local_byte(&self, offset: usize) -> Option<usize> {
        match self {
            Self::StreamSlice { layer_range, .. } => layer_range
                .contains(&offset)
                .then(|| offset - layer_range.start),
            Self::Reassembled {
                bytes,
                source_ranges,
            } => {
                let mut base = 0usize;
                let mut result = None;
                for range in source_ranges {
                    if range.contains(&offset) {
                        if result.is_some() {
                            return None;
                        }
                        result = Some(base.checked_add(offset - range.start)?);
                    }
                    base = base.checked_add(range.len())?;
                }
                result.filter(|_| base == bytes.len())
            }
            Self::Decoded { .. } | Self::Redacted { .. } | Self::Transport { .. } => None,
        }
    }

    pub fn bytes(&self, session: &AnalysisSession) -> AnalyzerResult<Bytes> {
        self.source_bytes(&session.source)
    }

    /// Indexing has a byte source before the first session is published.
    pub fn source_bytes(&self, source: &crate::ByteSource) -> AnalyzerResult<Bytes> {
        match self {
            Self::StreamSlice { layer_range, .. } => source.slice_bytes(layer_range.clone()),
            Self::Reassembled { bytes, .. }
            | Self::Decoded { bytes }
            | Self::Redacted { bytes }
            | Self::Transport { bytes, .. } => Ok(bytes.clone()),
        }
    }
}

impl InspectView {
    /// A background inspection is for one exact snapshot. Even a new
    /// revision of the same stream may have changed the indexed selection.
    pub fn belongs_to(&self, session: &AnalysisSession) -> bool {
        self.snapshot == session.snapshot_ref()
    }

    /// A pinned tree may read current context while its source records and
    /// their history form a certified prefix. Keep background results and
    /// exported evidence bound to the exact snapshot via `belongs_to`.
    fn can_explain_in(&self, session: &AnalysisSession) -> bool {
        self.belongs_to(session)
            || (self.snapshot.source_id == session.source_id
                && session.extends_revision(self.snapshot.revision))
    }

    /// An attached tree already owns its grammar and coordinates. Do not
    /// invoke a reader again or inherit the semantics of the outer bytes.
    pub fn attachment(&self, node: NodeId, index: usize) -> Option<Self> {
        self.tree.get(node)?;
        let decoded = self.tree.attachments_for(node).nth(index)?;
        Some(Self {
            snapshot: self.snapshot,
            source_frame: None,
            target: InspectTarget::named("DecodedSyntax"),
            label: decoded.label.to_owned(),
            profile: SyntaxProfile {
                scope: SyntaxScope::Codec,
                badge: "DATA",
                ..SyntaxProfile::default()
            },
            raw_bytes: decoded.bytes.clone(),
            backing: ByteBacking::Decoded {
                bytes: decoded.bytes.clone(),
            },
            tree: decoded.tree.clone(),
            payload_kind: PayloadKind::Binary,
            error_message: None,
            error_node: None,
            limits: ScopedLimits::default(),
            expansion: None,
            transport: None,
            unit_pages: Default::default(),
            blocked_ranges: Default::default(),
        })
    }

    pub fn new(
        session: &AnalysisSession,
        target: InspectTarget,
        label: &str,
        backing: ByteBacking,
        raw_bytes: Bytes,
        tree: SyntaxTree,
        error_message: Option<InspectMessage>,
    ) -> Self {
        let profile = session.syntax_profile(target);
        let mut payload_kind = session
            .queries()
            .inspector()
            .map_or(profile.payload, |i| i.payload_kind(target, &raw_bytes));
        if matches!(backing, ByteBacking::Redacted { .. }) && target == InspectTarget::RawBytes {
            payload_kind = PayloadKind::TextUtf8;
        } else if payload_kind == PayloadKind::Binary && !tree.ebsp_escapes.is_empty() {
            payload_kind = PayloadKind::EbspNal;
        }

        let mut view = InspectView {
            snapshot: session.snapshot_ref(),
            source_frame: None,
            blocked_ranges: Default::default(),
            unit_pages: Default::default(),
            expansion: session
                .queries()
                .inspector()
                .and_then(|i| i.expansion(target)),
            transport: session
                .queries()
                .inspector()
                .and_then(|i| i.transport_payload(target, &tree)),
            target,
            profile,
            label: label.to_owned(),
            backing,
            payload_kind,
            raw_bytes,
            tree,
            error_message,
            error_node: None,
            limits: ScopedLimits::default(),
        };
        view.append_transport_packets(session, 0);
        view
    }
}
#[derive(WireSchema)]
#[wire(
    name = "source",
    local,
    doc = "Source bytes outside a recognized syntax structure."
)]
#[wire_transient(
    unparsed,
    local,
    doc = "Original byte range with no field interpretation."
)]
pub struct Raw;

impl WireInspect for Raw {
    type Error = WireCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        if c.has_remaining() {
            c.remaining_bytes(Self::F.unparsed);
        }
        Ok(Self)
    }
}
fn from_report<T, E: std::fmt::Display>(
    buf: &Bytes,
    report: InspectReport<T, E>,
) -> (Bytes, SyntaxTree, Option<String>) {
    let err = report.parsed.err().map(|e| e.to_string());
    (buf.clone(), report.tree, err)
}

/// Whether the inspected record decoded without error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeState {
    Ok,
    Unsupported,
    Failed,
}

impl DecodeState {
    // A page can explain its own unsupported tool, never a failure of
    // the enclosing record. The page map has no meaningful iteration order.
    fn resolve<'a>(
        record: Option<&InspectMessage>,
        inferred: Self,
        pages: impl Iterator<Item = &'a UnitOutcome>,
    ) -> Self {
        let mut state = match record {
            Some(InspectMessage::Invalid(_)) => Self::Failed,
            Some(InspectMessage::Unsupported { .. }) => Self::Unsupported,
            None => inferred,
        };
        if state == Self::Failed {
            return state;
        }
        for issue in pages {
            match issue {
                UnitOutcome::Complete => {}
                UnitOutcome::SyntaxFailure | UnitOutcome::Reported(InspectMessage::Invalid(_)) => {
                    return Self::Failed;
                }
                UnitOutcome::Reported(InspectMessage::Unsupported { .. }) => {
                    state = Self::Unsupported
                }
            }
        }
        state
    }
}

/// The one summary every view renders partial coverage from.
///
/// Wording that claims validation or rules out media corruption is only allowed when
/// [`DecodeState::Ok`]; an expanded unit may fail before or after a folded range.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CoverageSummary {
    pub coverage: Coverage,
    pub decode: DecodeState,
}

impl CoverageSummary {
    /// Account for failed child scopes even when the outer record succeeded.
    /// Returns `None` when the tree shows everything it decoded.
    pub fn new(tree: &SyntaxTree, error: Option<&str>) -> Option<Self> {
        let summary = Self::for_tree(tree, error);
        summary.coverage.is_partial().then_some(summary)
    }

    /// Classify a standalone tree, including complete trees and decoded attachments.
    pub fn for_tree(tree: &SyntaxTree, error: Option<&str>) -> Self {
        let coverage = tree.coverage();
        let failed = !coverage.root_ok || coverage.failed_child.is_some() || error.is_some();
        Self {
            coverage,
            decode: if failed {
                DecodeState::Failed
            } else {
                DecodeState::Ok
            },
        }
    }

    /// Single-line plain text used by the CLI and text reports.
    pub fn line(&self) -> String {
        let Coverage {
            omitted_entries,
            omitted_ranges,
            opaque_ranges,
            budget_exhausted,
            ..
        } = self.coverage;
        let omitted = (omitted_ranges > 0)
            .then(|| format!("{omitted_entries} entries omitted across {omitted_ranges} range(s)"));
        let budget = budget_exhausted.then_some("inspection output budget exhausted");
        let opaque = (opaque_ranges > 0).then(|| format!("{opaque_ranges} uninterpreted range(s)"));
        let verdict = match (self.decode, budget_exhausted) {
            (DecodeState::Failed, _) if self.coverage.failed_child.is_some() => {
                "nested syntax has a parse error"
            }
            (DecodeState::Ok, _) if opaque_ranges > 0 => {
                "raw data retained without validating its internal syntax"
            }
            (DecodeState::Unsupported, _) => "the decoder does not support this configuration",
            (DecodeState::Failed, _) if opaque_ranges > 0 => {
                "some data is uninterpreted and the record has a parse error"
            }
            (DecodeState::Ok, false) => "all entries decoded and validated; expand on demand",
            (DecodeState::Ok, true) => "decode succeeded, not media corruption",
            (DecodeState::Failed, true) => {
                "trailing syntax nodes omitted; the record failed to parse, see the diagnostics"
            }
            (DecodeState::Failed, false) => "the record has a parse error",
        };
        let facts = [omitted.as_deref(), opaque.as_deref(), budget, Some(verdict)]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join("; ");
        format!("Coverage: partial ({facts})")
    }
}

impl InspectView {
    /// Classify the record and its expanded units together, even if all
    /// bytes are already visible. Callers can cache this with the view.
    pub fn inspection_summary(&self) -> CoverageSummary {
        let mut summary = CoverageSummary::for_tree(&self.tree, None);
        let record = match &self.unit_pages {
            None => summary.decode,
            Some(pages) => {
                if pages.record.as_ref().is_some_and(|failures| {
                    failures.failed() || (!summary.coverage.root_ok && self.error_message.is_none())
                }) {
                    summary.decode = DecodeState::Failed;
                    return summary;
                }
                DecodeState::Ok
            }
        };
        summary.decode = DecodeState::resolve(
            self.error_message.as_ref(),
            record,
            self.unit_pages
                .iter()
                .flat_map(|pages| pages.by_unit.values()),
        );
        summary
    }

    pub fn coverage_summary(&self) -> Option<CoverageSummary> {
        let summary = self.inspection_summary();
        // A backend can report a unit before the first syntax node. Its
        // verdict is still part of the containing record's coverage.
        (summary.coverage.is_partial()
            || (self.has_unit_pages() && summary.decode != DecodeState::Ok))
            .then_some(summary)
    }
}

/// Format a [`SyntaxTree`] into indented human-readable lines with byte/bit coordinates.
pub fn format_syntax_tree_text(tree: &SyntaxTree) -> String {
    format_tree_text(tree, CoverageSummary::new(tree, None))
}

/// Format an [`InspectView`], including the coverage summary derived from its parse result.
pub fn format_view_text(view: &InspectView) -> String {
    format_tree_text(&view.tree, view.coverage_summary())
}

fn format_tree_text(tree: &SyntaxTree, coverage: Option<CoverageSummary>) -> String {
    let mut out = String::new();
    let mut has_child = vec![false; tree.nodes.len()];
    for node in &tree.nodes {
        if let Some(pid) = node.parent
            && let Some(slot) = has_child.get_mut(pid.index())
        {
            *slot = true;
        }
    }
    for nid in tree.preorder_ids() {
        let Some(node) = tree.get(nid) else {
            continue;
        };
        let indent = "  ".repeat(node.depth as usize);
        let span = node.span;
        // Validation is stated once in the coverage line, never per omitted row.
        let meaning = if matches!(node.value, wire_codec::SyntaxValue::OmittedRange { .. }) {
            if has_child[nid.index()] {
                " (expanded)".to_owned()
            } else {
                " (omitted; expand to inspect)".to_owned()
            }
        } else if node.is_opaque() {
            " (opaque)".to_owned()
        } else {
            node.meaning
                .as_ref()
                .map(|m| format!(" ({m})"))
                .unwrap_or_default()
        };
        let unit = node.unit().map(|u| format!(" {u}")).unwrap_or_default();
        let _ = writeln!(
            out,
            "{indent}{name}: {val}{unit}{meaning}  [@{b}:{bit}, {eb}b/{pb}b]",
            name = node.display_name(),
            val = node.formatted_value(),
            b = span.start.byte,
            bit = span.start.bit,
            eb = span.effective_bits,
            pb = span.wire_bits(),
        );
    }
    if !tree.ebsp_escapes.is_empty() {
        let _ = writeln!(out, "EBSP 0x03 escapes at bytes: {:?}", tree.ebsp_escapes);
    }
    for diag in &tree.diagnostics {
        let _ = writeln!(
            out,
            "Diagnostic [@{}:{}]: {}",
            diag.span.start.byte, diag.span.start.bit, diag.message
        );
    }
    if let Some(summary) = coverage {
        let _ = writeln!(out, "{}", summary.line());
    }
    for att in &tree.attachments {
        let _ = writeln!(
            out,
            "--- Attachment: {} ({}B) ---",
            att.label,
            att.bytes.len()
        );
        out.push_str(&format_syntax_tree_text(&att.tree));
    }
    out
}

/// A path request validates the selected fields. Restoring a saved selection
/// may instead stop at an intermediate range without reading its children.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Expansion<'a> {
    Node(NodeId),
    Byte(usize),
    Path(&'a str),
    Restore(&'a str),
}

#[derive(Debug, thiserror::Error)]
pub enum ExpansionError {
    #[error("inspection view belongs to another source")]
    SourceMismatch,
    #[error("path does not name a field in this view")]
    NoMatch,
    #[error("{source}")]
    Rejected {
        #[source]
        source: Box<dyn std::error::Error + Send + Sync>,
        reason: Option<Box<Reason>>,
        blocked: Option<NodeId>,
    },
}

impl ExpansionError {
    /// Keep the reader's typed cause. Only a permanent limit on a particular
    /// range disables automatic retries in the current view.
    pub fn rejected(
        cause: impl std::error::Error + Diagnostic + Send + Sync + 'static,
        blocked: Option<NodeId>,
    ) -> Self {
        Self::Rejected {
            reason: cause.diagnostic().map(Box::new),
            source: Box::new(cause),
            blocked,
        }
    }
}

impl Diagnostic for ExpansionError {
    fn diagnostic(&self) -> Option<Reason> {
        match self {
            Self::SourceMismatch => Some(reason!("analyzer.inspect.source_mismatch")),
            Self::NoMatch => Some(reason!("analyzer.inspect.no_match")),
            Self::Rejected { reason, .. } => reason.as_deref().cloned(),
        }
    }
}

/// Resolve and expand lazily mounted syntax without inspecting unrelated samples.
pub trait NodeExpansion: std::fmt::Debug + Send + Sync {
    fn sample(&self, _view: &InspectView, _node: NodeId) -> Option<crate::FrameId> {
        None
    }
    fn table_scope(&self, _view: &InspectView, _node: NodeId) -> Option<NodeId> {
        None
    }
    fn path_unambiguous(&self, _view: &InspectView, _path: &str) -> bool {
        true
    }
    /// Test for pending work before copying a shared view for an automatic reveal.
    fn can_expand(&self, view: &InspectView, request: Expansion<'_>) -> bool;
    fn expand(
        &self,
        view: &mut InspectView,
        session: &AnalysisSession,
        request: Expansion<'_>,
    ) -> Result<bool, ExpansionError>;
}

impl InspectView {
    pub fn sample_at(&self, node: NodeId) -> Option<crate::FrameId> {
        self.expansion?.sample(self, node)
    }
    pub fn table_scope(&self, node: NodeId) -> Option<NodeId> {
        self.expansion?.table_scope(self, node)
    }
    pub fn path_unambiguous(&self, path: &str) -> bool {
        self.expansion
            .is_none_or(|p| p.path_unambiguous(self, path))
    }
    pub fn byte_blocked(&self, offset: usize) -> bool {
        self.blocked_ranges.iter().any(|&id| {
            self.tree
                .get(id)
                .is_some_and(|n| n.span.byte_range().contains(&offset))
        })
    }
    pub fn range_blocked(&self, node: NodeId) -> bool {
        self.blocked_ranges.contains(&node)
    }
    pub fn expansion_limited(&self) -> bool {
        !self.blocked_ranges.is_empty()
    }
    pub fn expandable(&self, node: NodeId) -> bool {
        self.can_expand(Expansion::Node(node))
    }
    pub fn can_expand(&self, request: Expansion<'_>) -> bool {
        self.expansion.is_some_and(|p| p.can_expand(self, request))
    }

    // A table page or transport packet appends record syntax outside the
    // unit verdicts. Check only that suffix, even when a later step of the
    // request fails. A unit's existing diagnostic must not be counted twice.
    fn append_record_syntax<T>(&mut self, expand: impl FnOnce(&mut Self) -> T) -> T {
        if self.unit_pages.is_none() && self.limits.is_empty() {
            return expand(self);
        }
        let first_node = self.tree.nodes.len();
        let first_issue = self.tree.diagnostics.len();
        let previous = self.limits.begin_append(&mut self.tree);
        let result = expand(self);
        if let Some(record) = self.unit_pages.as_mut().and_then(|p| p.record.as_mut()) {
            record.observe(&self.tree, &self.limits, first_node, first_issue);
        }
        self.limits
            .finish_append(&mut self.tree, first_node, previous);
        result
    }

    /// Resolve an explicit request even if no work is pending. A path which
    /// already exists is valid, while an unknown path must still be rejected.
    pub fn expand(
        &mut self,
        session: &AnalysisSession,
        request: Expansion<'_>,
    ) -> Result<bool, ExpansionError> {
        if self.snapshot.source_id != session.source_id {
            return Err(ExpansionError::SourceMismatch);
        }
        let Some(provider) = self.expansion else {
            if let Expansion::Path(path) | Expansion::Restore(path) = request
                && self.tree.find_by_path(path).is_none()
            {
                return Err(ExpansionError::NoMatch);
            }
            return Ok(false);
        };
        let result = self.append_record_syntax(|view| provider.expand(view, session, request));
        if let Err(ExpansionError::Rejected {
            blocked: Some(node),
            ..
        }) = &result
        {
            self.blocked_ranges.insert(*node);
        }
        result
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq, Default)]
pub enum SyntaxScope {
    Transport,
    #[default]
    Container,
    Codec,
}
#[derive(Debug, Copy, Clone, PartialEq, Eq, Default)]
pub enum RecordRole {
    Configuration,
    Video,
    Audio,
    Signaling,
    #[default]
    Data,
}
#[derive(Debug, Copy, Clone, PartialEq, Eq, Default)]
pub enum UnitRole {
    Nal,
    Obu,
    Configuration,
    Audio,
    Video,
    Packet,
    Control,
    Metadata,
    #[default]
    Data,
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct UnitProfile {
    pub badge: &'static str,
    pub role: UnitRole,
}
impl Default for UnitProfile {
    fn default() -> Self {
        Self {
            badge: "RAW",
            role: UnitRole::Data,
        }
    }
}

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub struct SyntaxProfile {
    pub badge: &'static str,
    pub scope: SyntaxScope,
    pub role: RecordRole,
    pub payload: PayloadKind,
    pub embeds_units: bool,
    pub paired_units: bool,
    pub packet_envelope: bool,
    pub watches: &'static [&'static str],
    pub codec_roots: &'static [&'static str],
}
impl Default for SyntaxProfile {
    fn default() -> Self {
        Self {
            badge: "RAW",
            scope: SyntaxScope::Container,
            role: RecordRole::Data,
            payload: PayloadKind::Binary,
            embeds_units: false,
            paired_units: false,
            packet_envelope: false,
            watches: &[],
            codec_roots: &[],
        }
    }
}
impl AnalysisSession {
    pub fn syntax_profile(&self, target: InspectTarget) -> SyntaxProfile {
        self.queries()
            .inspector()
            .map_or_else(SyntaxProfile::default, |inspector| {
                inspector.profile(target)
            })
    }
    pub fn unit_profile(&self, kind: crate::SubUnitKind) -> UnitProfile {
        self.queries()
            .inspector()
            .map_or_else(UnitProfile::default, |inspector| inspector.unit(kind))
    }
    pub fn packet_label(&self, packet: &crate::PacketRecord) -> std::borrow::Cow<'static, str> {
        self.queries().inspector().map_or_else(
            || std::borrow::Cow::Owned(packet.protocol.clone()),
            |i| i.packet_label(packet),
        )
    }
    pub fn packet_role(&self, p: &crate::PacketRecord) -> RecordRole {
        self.queries()
            .inspector()
            .map_or(RecordRole::Data, |inspector| inspector.packet_role(self, p))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_unsupported_page_cannot_downgrade_a_damaged_record() {
        let unit = crate::SubUnitId(11);
        let mut tree = Raw::inspect_bytes(Bytes::from_static(&[0])).tree;
        tree.output_budget_exhausted = true;
        let issue = InspectMessage::Unsupported {
            summary: "tool".into(),
            cause: reason!("test.unsupported"),
        };
        let mut view = InspectView {
            target: InspectTarget::RawBytes,
            profile: SyntaxProfile::default(),
            label: String::new(),
            backing: ByteBacking::Decoded {
                bytes: Bytes::from_static(&[0]),
            },
            payload_kind: PayloadKind::Binary,
            raw_bytes: Bytes::from_static(&[0]),
            tree,
            error_message: None,
            error_node: None,
            limits: ScopedLimits::default(),
            snapshot: crate::SnapshotRef {
                source_id: crate::SourceId::allocate(),
                revision: 0,
            },
            source_frame: None,
            expansion: None,
            transport: None,
            unit_pages: Some(UnitPages {
                record: Some(RecordFailures::default()),
                by_unit: [(unit, UnitOutcome::Reported(issue))].into(),
            }),
            blocked_ranges: Default::default(),
        };
        let state = |v: &InspectView| v.coverage_summary().unwrap().decode;
        assert_eq!(state(&view), DecodeState::Unsupported);
        assert_eq!(view.first_invalid_unit(), None);
        let mut invalid = view.clone();
        for (id, text) in [(31, "later"), (22, "earlier")] {
            invalid.unit_pages.as_mut().unwrap().by_unit.insert(
                crate::SubUnitId(id),
                UnitOutcome::Reported(InspectMessage::Invalid(text.into())),
            );
        }
        assert_eq!(invalid.first_invalid_unit(), Some("earlier"));
        assert_eq!(state(&invalid), DecodeState::Failed);
        let mut clipped = view.clone();
        clipped.tree.omitted_child_failure = true;
        clipped.append_record_syntax(|_| ());
        assert!(clipped.tree.omitted_child_failure);
        assert_eq!(state(&clipped), DecodeState::Unsupported);
        clipped.append_record_syntax(|v| v.tree.omitted_child_failure = true);
        assert!(clipped.tree.omitted_child_failure);
        assert_eq!(state(&clipped), DecodeState::Failed);
        // Lazy table/sample expansion appends record syntax. It can fail
        // after an unsupported unit has been mounted, even at a good root.
        let mut failed = view.clone();
        failed.append_record_syntax(|v| {
            let root = v.tree.root().unwrap();
            v.tree.diagnostics.push(wire_codec::SyntaxDiagnostic::error(
                root.id,
                root.span,
                "table".into(),
            ));
        });
        assert_eq!(state(&failed), DecodeState::Failed);
        assert!(format_view_text(&failed).contains("parse error"));
        let mut unsupported = failed.clone();
        unsupported.error_message = Some(InspectMessage::Unsupported {
            summary: "tool".into(),
            cause: reason!("test.unsupported"),
        });
        assert_eq!(state(&unsupported), DecodeState::Failed);
        let mut damaged = view.clone();
        damaged.append_record_syntax(|v| {
            let mut child = Raw::inspect_bytes(Bytes::from_static(&[0])).tree;
            child.nodes[0].status = wire_codec::NodeStatus::Invalid;
            v.tree.mount_subtree(NodeId(0), 0, child).unwrap();
        });
        assert_eq!(state(&damaged), DecodeState::Failed);
        view.tree.nodes[0].status = wire_codec::NodeStatus::Invalid;
        assert_eq!(state(&view), DecodeState::Failed);
        view.tree.nodes[0].status = wire_codec::NodeStatus::Ok;
        view.unit_pages
            .as_mut()
            .unwrap()
            .record
            .as_mut()
            .unwrap()
            .omitted = true;
        assert_eq!(state(&view), DecodeState::Failed);
        let pages = view.unit_pages.as_mut().unwrap();
        pages.record.as_mut().unwrap().omitted = false;
        pages.by_unit.insert(unit, UnitOutcome::SyntaxFailure);
        assert!(view.unit_loaded(unit));
        assert!(view.unit_error(unit).is_none());
        assert_eq!(state(&view), DecodeState::Failed);
        view.unit_pages
            .as_mut()
            .unwrap()
            .by_unit
            .insert(unit, UnitOutcome::Complete);
        assert_eq!(state(&view), DecodeState::Ok);
    }

    #[test]
    fn output_limits_do_not_hide_diagnostics_on_a_recovered_root() {
        let mut tree = Raw::inspect_bytes(Bytes::from_static(&[0])).tree;
        tree.output_budget_exhausted = true;
        let state = |tree: &SyntaxTree| CoverageSummary::new(tree, None).unwrap().decode;
        assert_eq!(state(&tree), DecodeState::Ok);
        let root = tree.root().unwrap();
        tree.diagnostics.push(wire_codec::SyntaxDiagnostic::error(
            root.id,
            root.span,
            "inspection output budget exhausted".into(),
        ));
        assert_eq!(state(&tree), DecodeState::Failed);
        tree.diagnostics[0].message.clear();
        assert_eq!(state(&tree), DecodeState::Failed);
    }

    #[test]
    fn coverage_line_never_claims_validation_for_failed_records() {
        let partial = |omitted_ranges, budget_exhausted| Coverage {
            omitted_entries: if omitted_ranges > 0 { 100 } else { 0 },
            omitted_ranges,
            budget_exhausted,
            root_ok: true,
            failed_child: None,
            opaque_ranges: 0,
        };
        let mixed = CoverageSummary {
            coverage: Coverage {
                opaque_ranges: 1,
                ..partial(2, false)
            },
            decode: DecodeState::Ok,
        }
        .line();
        assert!(mixed.contains("1 uninterpreted") && mixed.contains("100 entries omitted"));
        assert!(!mixed.contains("all entries decoded"));
        for (ranges, budget) in [(1, false), (0, true), (2, true)] {
            let failed = CoverageSummary {
                coverage: partial(ranges, budget),
                decode: DecodeState::Failed,
            }
            .line();
            assert!(!failed.contains("not media corruption"), "{failed}");
            assert!(!failed.contains("decode succeeded"), "{failed}");
            assert!(
                !failed.contains("validated") && !failed.contains("precede"),
                "{failed}"
            );
            let ok = CoverageSummary {
                coverage: partial(ranges, budget),
                decode: DecodeState::Ok,
            }
            .line();
            assert!(ok.starts_with("Coverage: partial ("), "{ok}");
        }

        let unsupported = InspectMessage::Unsupported {
            summary: "tool".into(),
            cause: reason!("test.unsupported"),
        };
        let invalid = UnitOutcome::Reported(InspectMessage::Invalid("invalid".into()));
        let limited = UnitOutcome::Reported(unsupported.clone());
        assert_eq!(
            DecodeState::resolve(None, DecodeState::Ok, [&limited].into_iter()),
            DecodeState::Unsupported
        );
        // The wire reader also sets an unsupported unit's own root to
        // Invalid. Only a report for that same root may explain the status.
        assert_eq!(
            DecodeState::resolve(Some(&unsupported), DecodeState::Failed, std::iter::empty()),
            DecodeState::Unsupported
        );
        assert_eq!(
            DecodeState::resolve(None, DecodeState::Failed, [&limited].into_iter()),
            DecodeState::Failed
        );
        assert_eq!(
            DecodeState::resolve(
                Some(&unsupported),
                DecodeState::Failed,
                [&invalid].into_iter()
            ),
            DecodeState::Failed
        );
        for messages in [
            [&invalid, &limited],
            [&limited, &invalid],
            [&UnitOutcome::SyntaxFailure, &limited],
            [&limited, &UnitOutcome::SyntaxFailure],
        ] {
            assert_eq!(
                DecodeState::resolve(None, DecodeState::Ok, messages.into_iter()),
                DecodeState::Failed
            );
        }
        let line = CoverageSummary {
            coverage: partial(1, true),
            decode: DecodeState::Unsupported,
        }
        .line();
        assert!(line.contains("does not support"), "{line}");
        assert!(
            !line.contains("parse error") && !line.contains("validated"),
            "{line}"
        );

        let mut only_child = partial(0, false);
        only_child.failed_child = Some(wire_codec::ChildFailure::Node(NodeId(1)));
        let summary = CoverageSummary {
            coverage: only_child,
            decode: DecodeState::Unsupported,
        };
        assert_eq!(
            summary.line(),
            "Coverage: partial (the decoder does not support this configuration)"
        );

        // A root failure or a reported error both count as a failed decode.
        let tree = SyntaxTree {
            output_budget_exhausted: true,
            ..Default::default()
        };
        assert_eq!(
            CoverageSummary::new(&tree, Some("boom")).map(|s| s.decode),
            Some(DecodeState::Failed)
        );
    }
}
