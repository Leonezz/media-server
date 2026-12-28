//! Resolve a field on demand. Only schema text can leave the reader here.
//! A parser annotation, diagnostic, or even a successful text-table lookup
//! could disclose input that the structured inspector deliberately redacts.
use wire_codec::{
    FieldQuantity, LengthBound, NodeId, NodeSemantics, NodeStatus, PayloadProgress, SyntaxNode,
    SyntaxTree, SyntaxValue,
};

use super::InspectView;
use crate::{AnalysisSession, BoundState, ByteBacking, FrameId, LengthEvidence};

/// A scalar explicitly identified by its declaring grammar. No unit or
/// relationship can be inferred from a display name or a coincident value.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldMeasurement {
    PayloadBytes(u64),
    CompositionOffsetMs(i64),
}

/// Indexed times that agree with the signed offset on this occurrence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub struct CompositionClock {
    pub dts_ms: i64,
    pub offset_ms: i64,
    pub pts_ms: i64,
}

/// One bounded read, resolved only against the tree that recorded it.
/// The child's span can stop at a failed field before the end of its input.
/// Its status and consumption are independent of how many bytes were available.
#[derive(Debug, Clone, Copy)]
pub struct LengthRead<'a> {
    pub prefix: &'a SyntaxNode,
    pub payload: &'a SyntaxNode,
    /// Declared child extent, excluding any counted prefix bytes.
    pub declared_bytes: u32,
    pub available_bytes: u32,
    pub progress: PayloadProgress,
}

impl<'a> LengthRead<'a> {
    /// Resolve either endpoint. A cropped pair or an incomplete prefix has no read.
    pub fn at(tree: &'a SyntaxTree, endpoint: NodeId) -> Option<Self> {
        Self::resolve(tree, tree.length_bound(endpoint)?)
    }

    /// Visit every retained pair once, including nested reads and failed children.
    pub fn in_tree(tree: &'a SyntaxTree) -> impl Iterator<Item = Self> {
        tree.length_bounds
            .iter()
            .filter_map(|b| Self::resolve(tree, b))
    }

    fn resolve(tree: &'a SyntaxTree, bound: &LengthBound) -> Option<Self> {
        let prefix = tree.get(bound.prefix)?;
        let payload = tree.get(bound.payload)?;
        if prefix.id != bound.prefix || payload.id != bound.payload || prefix.id == payload.id {
            return None;
        }
        let (NodeStatus::Ok, SyntaxValue::UInt(n)) = (prefix.status, &prefix.value) else {
            return None;
        };
        let declared_bytes = bound.encoding.payload_bytes(u32::try_from(*n).ok()?).ok()?;
        let available_bytes = match bound.progress {
            PayloadProgress::ShortBy(0) => return None,
            PayloadProgress::ShortBy(missing) => declared_bytes.checked_sub(missing)?,
            PayloadProgress::Consumed(n) if n <= declared_bytes => declared_bytes,
            PayloadProgress::Consumed(_) => return None,
        };
        Some(Self {
            prefix,
            payload,
            declared_bytes,
            available_bytes,
            progress: bound.progress,
        })
    }
}

impl InspectView {
    /// The selected occurrence must be in the record that consumed this
    /// binding. Equal field names or scalar values are insufficient.
    pub fn prefix_context<'a>(
        &self,
        session: &'a AnalysisSession,
        id: FrameId,
        field: NodeId,
    ) -> Option<BoundState<'a, u8>> {
        let node = self.tree.get(field)?;
        if node.desc.semantics.quantity != Some(FieldQuantity::PayloadBytes) {
            return None;
        }
        let context = session.framing()?.widths.resolve(id)?;
        let payload = &session.frame(id)?.payload_range;
        let occurrence = self.media_occurrence(session, id, node)?;
        (node.desc.key == context.binding.field
            && payload.start <= occurrence.start
            && occurrence.end <= payload.end)
            .then_some(context)
    }

    fn media_occurrence(
        &self,
        session: &AnalysisSession,
        id: FrameId,
        node: &SyntaxNode,
    ) -> Option<std::ops::Range<usize>> {
        let range = node.span.byte_range();
        // A short field can still identify the binding the reader used.
        // Only the scalar measurement itself requires a complete read.
        if !self.can_explain_in(session) || range.is_empty() || range.end > self.raw_bytes.len() {
            return None;
        }
        match &self.backing {
            ByteBacking::StreamSlice { layer_range, .. } if range.end <= layer_range.len() => {
                Some(layer_range.start + range.start..layer_range.start + range.end)
            }
            ByteBacking::Transport { .. } => self.mounted_media_range(session, id, node),
            _ => None,
        }
    }

    /// A clock requires the occurrence the reader used in this snapshot or
    /// its certified stable prefix. Equal offsets in other tracks do not bind.
    pub fn composition_clock(
        &self,
        session: &AnalysisSession,
        id: FrameId,
        field: NodeId,
    ) -> Option<CompositionClock> {
        let node = self.tree.get(field)?;
        let FieldMeasurement::CompositionOffsetMs(offset_ms) =
            FieldExplanation::new(node).measurement?
        else {
            return None;
        };
        let frame = session.frame(id)?;
        let input = session.queries().container()?.composition_input(id)?;
        let media = self.media_occurrence(session, id, node)?;
        if input.record != id
            || input.track != frame.track_id
            || node.desc.key != input.field.descriptor().key
            || node.span.start.bit != 0
            || node.span.end.bit != 0
            || media.start < frame.byte_range.start
            || media.end > frame.byte_range.end
            || media.end != input.media_end
            || frame.cts_ms != offset_ms
        {
            return None;
        }
        let dts = session.decode_time_us(id)?;
        let pts = session.presentation_time_us(id)?;
        if dts % 1000 != 0 || dts.checked_add(offset_ms.checked_mul(1000)?)? != pts {
            return None;
        }
        Some(CompositionClock {
            dts_ms: dts / 1000,
            offset_ms,
            pts_ms: pts / 1000,
        })
    }

    /// Bind the reader's shortfall to the actual prefix occurrence. A length
    /// elsewhere in this tree (including a parameter set) cannot stand in.
    pub fn damaged_length(
        &self,
        session: &AnalysisSession,
        id: FrameId,
    ) -> Option<(NodeId, LengthEvidence)> {
        let (prefix, lengths) = session.length_shortfall(id)?;
        let declared = lengths.declared_bytes.value as u64;
        let binding = session.framing().and_then(|index| index.widths.binding(id));
        let node = self.tree.nodes.iter().find(|node| {
            node.desc.semantics.quantity == Some(FieldQuantity::PayloadBytes)
                && node.span.start.bit == 0
                && node.span.end.bit == 0
                && binding.is_none_or(|b| b.field == node.desc.key)
                && FieldExplanation::new(node).measurement
                    == Some(FieldMeasurement::PayloadBytes(declared))
                && self.media_occurrence(session, id, node).as_ref() == Some(&prefix)
        })?;
        // Some views only retain the indexed prefix. When the actual read is
        // present, a failing child inside a complete slice is not a short payload.
        if let Some(bound) = self.tree.length_bound(node.id) {
            let read = LengthRead::resolve(&self.tree, bound)?;
            if read.prefix.id != node.id
                || !matches!(read.progress, PayloadProgress::ShortBy(n) if n as usize == lengths.missing_bytes.value)
            {
                return None;
            }
        }
        Some((node.id, lengths))
    }
}

/// Static knowledge and a typed reading, independent of tree paths and arena
/// indices. Source positions remain on the occurrence in the selected tree.
#[derive(Debug, Clone, Copy)]
pub struct FieldExplanation {
    pub definition: NodeSemantics,
    pub measurement: Option<FieldMeasurement>,
}

impl FieldExplanation {
    pub fn new(node: &SyntaxNode) -> Self {
        let definition = if matches!(node.value, SyntaxValue::Text(_)) {
            node.desc.resolve(None)
        } else {
            node.semantics()
        };
        let measurement = match (
            node.status,
            definition.field.semantics.quantity,
            &node.value,
        ) {
            (NodeStatus::Ok, Some(FieldQuantity::PayloadBytes), SyntaxValue::UInt(n)) => {
                Some(FieldMeasurement::PayloadBytes(*n))
            }
            (NodeStatus::Ok, Some(FieldQuantity::CompositionOffsetMs), SyntaxValue::Int(n)) => {
                Some(FieldMeasurement::CompositionOffsetMs(*n))
            }
            _ => None,
        };
        Self {
            definition,
            measurement,
        }
    }

    /// Compact presentation shared by the terminal and the workbench.
    pub fn description(&self) -> String {
        let semantics = self.definition.field.semantics;
        let mut text = String::new();
        if let Some(value) = self.definition.value {
            text.push_str(value.label);
            if let Some(summary) = value.summary {
                text.push_str(" · ");
                text.push_str(summary);
            }
        }
        for part in [semantics.summary, semantics.note].into_iter().flatten() {
            if !text.is_empty() {
                text.push(' ');
            }
            text.push_str(part);
        }
        text
    }

    /// Most specific citation for a compact view. All roles and origins are
    /// separately available via `definition.sources()`.
    pub fn citation(&self) -> Option<String> {
        let reference = self.definition.refs().next()?;
        Some(format!(
            "{} ({})",
            reference.citation(),
            reference.spec.edition
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wire_codec::{BitCoding, BitSpan, FieldSpec, InspectLabel, NodeId, WireSchema};

    #[derive(WireSchema)]
    #[wire(local, doc = "Example length-prefixed block.")]
    #[wire_transient(count, local, quantity = PayloadBytes, doc = "Number of payload bytes.")]
    struct Block;

    static TEST_CODES: wire_codec::Spec = wire_codec::Spec {
        publisher: wire_codec::Publisher::Other("Test"),
        id: "Codes",
        edition: "1",
        title: "Test values",
        url: None,
        kind: wire_codec::DocumentKind::Specification,
    };

    #[derive(WireSchema)]
    #[wire(local, doc = "Fields without a payload size measurement.")]
    #[wire_transient(count, local, doc = "Number of entries.")]
    #[wire_transient(chunk_size, local, doc = "Size in samples.")]
    #[wire_transient(secret, spec = TEST_CODES, values = TextCode, doc = "Sensitive text code.")]
    struct Other;

    #[derive(InspectLabel)]
    #[inspect(table = "example.sensitive")]
    enum TextCode {
        #[inspect(value = "private-text")]
        PrivateLabel,
    }

    fn field(field: FieldSpec, value: SyntaxValue) -> SyntaxNode {
        SyntaxNode {
            id: NodeId(0),
            parent: None,
            depth: 0,
            desc: field.descriptor(),
            index: None,
            span: BitSpan::from_byte_range(0, 1),
            coding: BitCoding::BytesBe(1),
            value,
            meaning: Some("reader detail".into()),
            status: NodeStatus::Ok,
        }
    }

    #[test]
    fn a_child_failure_and_an_unavailable_slice_have_distinct_progress() {
        let mut tree = SyntaxTree::default();
        for (progress, status) in [
            (PayloadProgress::Consumed(1), NodeStatus::Invalid),
            (PayloadProgress::ShortBy(3), NodeStatus::Truncated),
        ] {
            let mut prefix = field(Block::F.count, SyntaxValue::UInt(4));
            let mut payload = field(Other::F.count, SyntaxValue::Incomplete);
            prefix.id = NodeId(tree.nodes.len() as u32);
            payload.id = NodeId(prefix.id.0 + 1);
            payload.status = status;
            payload.span = BitSpan::from_byte_range(1, 2);
            tree.length_bounds.push(LengthBound {
                encoding: wire_codec::LengthPrefix::U8,
                prefix: prefix.id,
                payload: payload.id,
                progress,
            });
            tree.nodes.extend([prefix, payload]);
        }
        let reads: Vec<_> = LengthRead::in_tree(&tree).collect();
        assert_eq!(reads.len(), 2);
        assert_eq!(reads[0].available_bytes, 4);
        assert_eq!(reads[1].available_bytes, 1);
        for read in reads {
            assert_eq!(
                LengthRead::at(&tree, read.payload.id).unwrap().prefix.id,
                read.prefix.id
            );
            assert_eq!(
                LengthRead::at(&tree, read.prefix.id).unwrap().payload.id,
                read.payload.id
            );
        }
        // A total extent of six and a payload of four describe the same child.
        tree.length_bounds[1].encoding = wire_codec::LengthPrefix::U16BeInclusive;
        tree.nodes[2].value = SyntaxValue::UInt(6);
        let read = LengthRead::at(&tree, NodeId(2)).unwrap();
        assert_eq!((read.declared_bytes, read.available_bytes), (4, 1));
        assert_eq!(read.prefix.value, SyntaxValue::UInt(6));
        tree.nodes[2].value = SyntaxValue::UInt(1);
        assert!(LengthRead::at(&tree, NodeId(2)).is_none());
        tree.nodes[0].status = NodeStatus::Truncated;
        tree.nodes.pop();
        assert!(LengthRead::at(&tree, NodeId(1)).is_none());
        assert!(LengthRead::at(&tree, NodeId(2)).is_none());
        assert_eq!(LengthRead::in_tree(&tree).count(), 0);
    }

    #[test]
    fn only_a_complete_declared_measurement_has_a_typed_reading() {
        let mut node = field(Block::F.count, SyntaxValue::UInt(0));
        assert_eq!(
            FieldExplanation::new(&node).measurement,
            Some(FieldMeasurement::PayloadBytes(0))
        );
        for status in [NodeStatus::Invalid, NodeStatus::Truncated] {
            node.status = status;
            let result = FieldExplanation::new(&node);
            assert_eq!(result.measurement, None);
            assert_eq!(result.description(), "Number of payload bytes.");
        }
        for (field_spec, description) in [
            (Other::F.count, "Number of entries."),
            (Other::F.chunk_size, "Size in samples."),
        ] {
            let result = FieldExplanation::new(&field(field_spec, SyntaxValue::UInt(0)));
            assert_eq!(result.measurement, None);
            assert_ne!(result.definition.field.key, node.desc.key);
            assert_eq!(result.description(), description);
            assert!(result.citation().is_none());
        }
    }

    #[test]
    fn redaction_also_suppresses_value_specific_metadata() {
        let node = field(Other::F.secret, SyntaxValue::Text("private-text".into()));
        assert_eq!(node.value_info(), TextCode::PrivateLabel.value_info());
        assert!(node.value_info().is_some());
        let result = FieldExplanation::new(&node);
        assert!(result.definition.value.is_none());
        assert_eq!(result.description(), "Sensitive text code.");
    }
}
