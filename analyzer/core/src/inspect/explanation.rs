//! Resolve a field on demand. Only schema text can leave the reader here.
//! A parser annotation, diagnostic, or even a successful text-table lookup
//! could disclose input that the structured inspector deliberately redacts.
use wire_codec::{FieldQuantity, NodeId, NodeSemantics, NodeStatus, SyntaxNode, SyntaxValue};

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
        let occurrence = self.media_occurrence(session, id, node.id)?;
        (node.desc.key == context.binding.field
            && payload.start <= occurrence.start
            && occurrence.end <= payload.end)
            .then_some(context)
    }

    /// Candidate record for a syntax branch. The caller still verifies
    /// the exact source unit or projection against this record. A lazily
    /// expanded packet can contain more than one sample or configuration.
    pub fn field_frame(&self, session: &AnalysisSession, field: NodeId) -> Option<FrameId> {
        let node = self.tree.get(field)?;
        if !self.can_explain_in(session) {
            return None;
        }
        if let Some((_, id)) = self.enclosing_sample(field) {
            return Some(id);
        }
        let contains = |id| {
            let record = session.frame(id)?;
            let bytes = self.media_occurrence(session, id, field)?;
            (record.byte_range.start <= bytes.start && bytes.end <= record.byte_range.end)
                .then_some(id)
        };
        match &self.backing {
            ByteBacking::Transport { .. } => {
                let (_, packet) = self.enclosing_transport_packet(field)?;
                session.packet(packet)?.all_frame_ids().find_map(contains)
            }
            ByteBacking::StreamSlice { layer_range, .. } => {
                if let Some(id) = self.source_frame.and_then(contains) {
                    return Some(id);
                }
                // A configuration nested in a container can have no
                // frame selection, or belong to a different track.
                let offset = layer_range
                    .start
                    .checked_add(node.span.byte_range().start)?;
                let crate::EntityAnchor::Frame(id) = session.anchor_at_offset(offset)? else {
                    return None;
                };
                contains(id)
            }
            ByteBacking::Reassembled { .. } => self.source_frame,
            ByteBacking::Decoded { .. } | ByteBacking::Redacted { .. } => None,
        }
    }

    /// Locate a field in the original media. A transport view must contain
    /// a verified, expanded packet for this record. Transformed or reassembled
    /// bytes have no single contiguous occurrence.
    pub fn media_occurrence(
        &self,
        session: &AnalysisSession,
        id: FrameId,
        field: NodeId,
    ) -> Option<std::ops::Range<usize>> {
        let node = self.tree.get(field)?;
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
        let media = self.media_occurrence(session, id, node.id)?;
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
                && self.media_occurrence(session, id, node.id).as_ref() == Some(&prefix)
        })?;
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
