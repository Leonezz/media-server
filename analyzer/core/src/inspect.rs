mod transport;
use crate::{
    AnalysisSession, AnalyzerResult, ByteBacking, InspectTarget, LineageNode, PayloadKind,
};
use std::fmt::Write;
use tokio_util::bytes::Bytes;
pub use transport::TransportPayload;
use wire_codec::{
    ByteCursor, InspectReport, StructSchema, SyntaxTree, WireCodecError, WireInspect, WireSchema,
};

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
    pub error_message: Option<String>,
    source: crate::SourceId,
    expansion: Option<&'static dyn NodeExpansion>,
    transport: Option<TransportPayload>,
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
    fn unit(&self, _kind: crate::SubUnitKind) -> UnitProfile {
        UnitProfile::default()
    }
    fn packet_role(&self, _session: &AnalysisSession, p: &crate::PacketRecord) -> RecordRole {
        self.profile(p.inspect_target).role
    }
    fn expansion(&self) -> Option<&'static dyn NodeExpansion> {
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
        return inspector.inspect(session, target, label, backing, frame);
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
        error,
    ))
}

impl ByteBacking {
    pub fn bytes(&self, session: &AnalysisSession) -> AnalyzerResult<Bytes> {
        match self {
            Self::StreamSlice { layer_range, .. } => {
                session.source.slice_bytes(layer_range.clone())
            }
            Self::Reassembled { bytes, .. }
            | Self::Redacted { bytes }
            | Self::Transport { bytes, .. } => Ok(bytes.clone()),
        }
    }
}

impl InspectView {
    pub fn new(
        session: &AnalysisSession,
        target: InspectTarget,
        label: &str,
        backing: ByteBacking,
        raw_bytes: Bytes,
        tree: SyntaxTree,
        error_message: Option<String>,
    ) -> Self {
        let profile = session.syntax_profile(target);
        let mut payload_kind = session
            .queries()
            .inspector()
            .map_or(profile.payload, |i| i.payload_kind(target, &raw_bytes));
        if matches!(backing, ByteBacking::Redacted { .. }) {
            payload_kind = PayloadKind::TextUtf8;
        } else if payload_kind == PayloadKind::Binary && !tree.ebsp_escapes.is_empty() {
            payload_kind = PayloadKind::EbspNal;
        }

        let mut view = InspectView {
            source: session.source_id,
            expansion: session.queries().inspector().and_then(Inspector::expansion),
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
        };
        view.append_transport_packets(session, 0);
        view
    }
}
#[derive(WireSchema)]
#[wire(name = "source")]
#[wire_transient(unparsed)]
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

/// Format a [`SyntaxTree`] into indented human-readable lines with byte/bit coordinates.
pub fn format_syntax_tree_text(tree: &SyntaxTree) -> String {
    let mut out = String::new();
    for nid in tree.preorder_ids() {
        let Some(node) = tree.get(nid) else {
            continue;
        };
        let indent = "  ".repeat(node.depth as usize);
        let span = node.span;
        let meaning = node
            .meaning
            .as_ref()
            .map(|m| format!(" ({m})"))
            .unwrap_or_default();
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
    if !tree.diagnostics.is_empty() {
        for diag in &tree.diagnostics {
            let _ = writeln!(
                out,
                "Diagnostic [@{}:{}]: {}",
                diag.span.start.byte, diag.span.start.bit, diag.message
            );
        }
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

/// Resolve and expand lazily mounted syntax without inspecting unrelated samples.
pub trait NodeExpansion: std::fmt::Debug + Send + Sync {
    fn sample(&self, view: &InspectView, node: wire_codec::NodeId) -> Option<crate::FrameId>;
    fn expandable(&self, view: &InspectView, node: wire_codec::NodeId) -> bool;
    fn expand(
        &self,
        view: &mut InspectView,
        session: &AnalysisSession,
        node: wire_codec::NodeId,
    ) -> bool;
}
impl InspectView {
    pub fn sample_at(&self, node: wire_codec::NodeId) -> Option<crate::FrameId> {
        self.expansion?.sample(self, node)
    }
    pub fn expandable(&self, node: wire_codec::NodeId) -> bool {
        self.expansion.is_some_and(|p| p.expandable(self, node))
    }
    pub fn expand(&mut self, session: &AnalysisSession, node: wire_codec::NodeId) -> bool {
        self.source == session.source_id
            && self
                .expansion
                .is_some_and(|p| p.expand(self, session, node))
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
