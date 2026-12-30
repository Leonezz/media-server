//! Bind reader-owned decisions to their physical inputs on demand. A normal
//! index lookup never reads a tree. A focused inspection reuses its current
//! view and can request the other records named by the decision.
use std::ops::Range;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use wire_codec::{NodeStatus, SyntaxValue};

use super::FramingEvidence;
use crate::{
    AnalysisSession, ByteBacking, DiagnosticEvidence, DiagnosticId, EntityAnchor, FieldExplanation,
    FrameId, InspectView, PacketId, StateChange, StateDecision, inspect::inspect_target_bytes,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceRole {
    Declaration,
    PreviousDeclaration,
    RejectedDeclaration,
    RecordLength,
    PayloadLength,
    PreviousClock,
    CurrentClock,
}

/// A source coordinate, never an arena index. Only typed numbers from
/// registered definitions may cross the disclosure boundary.
#[derive(Debug, Serialize)]
pub struct FieldOccurrence {
    pub path: String,
    pub media_bits: [u64; 2],
    pub value: Option<i128>,
    pub citation: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "status", content = "occurrence", rename_all = "snake_case")]
pub enum FieldResolution {
    Unavailable,
    Ambiguous,
    Observed(FieldOccurrence),
    Truncated(FieldOccurrence),
    Invalid(FieldOccurrence),
}

#[derive(Debug, Serialize)]
pub struct FieldEvidence {
    pub role: EvidenceRole,
    pub record: FrameId,
    pub field: &'static str,
    #[serde(skip)]
    exact: Option<Range<usize>>,
    #[serde(flatten)]
    pub resolution: FieldResolution,
}

#[derive(Debug, Serialize)]
pub struct IssueInputs<'a> {
    pub id: DiagnosticId,
    pub record: Option<FrameId>,
    pub packet: Option<PacketId>,
    pub code: &'a str,
    pub inputs: Option<DiagnosticEvidence>,
}

/// Identity of the retained media record that was actually inspected. This
/// makes no claim about other records, external files, or a transport session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordFingerprint {
    pub record: FrameId,
    pub media: Range<usize>,
    pub sha256: String,
}

impl RecordFingerprint {
    /// Verify the same media interval before using a stored occurrence.
    /// No input pathname, request header, or raw payload is exported.
    pub fn matches(&self, session: &AnalysisSession) -> bool {
        session.frame(self.record).is_some_and(|frame| {
            self.media == frame.byte_range
                && session
                    .source
                    .slice_bytes(self.media.clone())
                    .is_ok_and(|bytes| self.sha256 == format!("{:x}", Sha256::digest(&bytes)))
        })
    }
}

#[derive(Debug, Default, Serialize)]
pub struct InspectionEvidence<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issue: Option<IssueInputs<'a>>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub clock_adjustments: Vec<&'a crate::ClockAdjustment>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub record: Option<FrameId>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub framing: Option<FramingEvidence<'a>>,
    pub fields: Vec<FieldEvidence>,
    pub input_records: Vec<RecordFingerprint>,
}

impl InspectionEvidence<'_> {
    /// Missing or ambiguous bindings are gaps in the evidence. A reader
    /// locating an invalid or truncated field is itself a concrete result.
    pub fn unresolved_fields(&self) -> usize {
        self.fields
            .iter()
            .filter(|field| {
                matches!(
                    field.resolution,
                    FieldResolution::Unavailable | FieldResolution::Ambiguous
                )
            })
            .count()
    }
}

/// The source snapshot is borrowed for the lifetime of the projection.
/// Only the direct inputs of one decision are inspected, never its users.
pub struct EvidenceFields<'a> {
    session: &'a AnalysisSession,
    result: InspectionEvidence<'a>,
    pending: Vec<FrameId>,
}

impl<'a> EvidenceFields<'a> {
    pub fn new(session: &'a AnalysisSession, anchor: EntityAnchor) -> Self {
        let mut projection = Self {
            session,
            result: InspectionEvidence::default(),
            pending: Vec::new(),
        };
        let record = match anchor {
            EntityAnchor::Frame(id) => Some(id),
            EntityAnchor::SubUnit(id) => session.sub_unit(id).map(|u| u.frame_id),
            EntityAnchor::Packet(id) => session
                .packet(id)
                .filter(|p| p.extra_frame_ids.is_empty())
                .and_then(|p| p.frame_id),
            EntityAnchor::Issue(id) => {
                projection.bind_issue(id);
                None
            }
            _ => None,
        };
        if let Some(id) = record {
            projection.bind_framing(id);
        }
        projection
    }

    /// Only request inputs the check actually used. A timing finding cannot
    /// acquire length evidence because its current record is also damaged.
    fn bind_issue(&mut self, id: DiagnosticId) {
        let Some(issue) = self
            .session
            .diagnostics
            .get(id.0 as usize)
            .filter(|d| d.id == id)
        else {
            return;
        };
        self.result.issue = Some(IssueInputs {
            id,
            record: issue.frame_id,
            packet: issue.packet_id,
            code: &issue.code,
            inputs: issue.evidence,
        });
        let (Some(inputs), Some(current)) = (issue.evidence, issue.frame_id) else {
            return;
        };
        match inputs {
            DiagnosticEvidence::Container { .. } => {}
            DiagnosticEvidence::RecordIntegrity => self.bind_framing(current),
            DiagnosticEvidence::DecodeOrder { previous, .. } => {
                let Some(syntax) = self.session.format.profile.record_syntax else {
                    return;
                };
                for (record, role) in [
                    (previous, EvidenceRole::PreviousClock),
                    (current, EvidenceRole::CurrentClock),
                ] {
                    for field in syntax.decode_clock {
                        self.request(record, role, field.descriptor().key, None);
                    }
                    if let Some(clock) = self
                        .session
                        .queries()
                        .container()
                        .and_then(|reader| reader.clock_adjustment(record))
                    {
                        if let Some(modifier) = clock.modifier_ns {
                            self.request(record, role, modifier.field.descriptor().key, None);
                        }
                        self.result.clock_adjustments.push(clock);
                    }
                }
            }
        }
    }

    fn bind_framing(&mut self, id: FrameId) {
        let Some(framing) = self.session.framing_evidence(id) else {
            return;
        };
        match &framing {
            FramingEvidence::Declaration { change, .. } => {
                // Only this transition depends on its previous value. A sample
                // depends on the active declaration, not its entire history.
                if let Some(previous) = self
                    .session
                    .framing()
                    .and_then(|index| index.widths.declaration(change.before?.origin))
                {
                    self.request(
                        previous.record,
                        EvidenceRole::PreviousDeclaration,
                        previous.field,
                        None,
                    );
                }
                self.request_declaration(change);
            }
            FramingEvidence::Sample {
                declaration,
                last_rejection,
                binding,
                failures,
                payload_media,
                ..
            } => {
                // The record boundary identifies the consumer even on a
                // successful read, and bounds any measured shortfall.
                if let Some(field) = self
                    .session
                    .format
                    .profile
                    .record_syntax
                    .and_then(|s| s.body_length)
                {
                    self.request(id, EvidenceRole::RecordLength, field.descriptor().key, None);
                }
                if let Some(rejected) = last_rejection {
                    self.request_declaration(rejected);
                }
                if let Some(prefix) = failures.and_then(|f| f.affected_prefix())
                    && !prefix.is_empty()
                    && prefix.end <= payload_media.len()
                {
                    let media =
                        payload_media.start + prefix.start..payload_media.start + prefix.end;
                    self.request(
                        id,
                        EvidenceRole::PayloadLength,
                        binding.value.field,
                        Some(media),
                    );
                }
                if let Some(active) = declaration {
                    self.request_declaration(active);
                }
            }
        }
        self.result.record = Some(id);
        self.result.framing = Some(framing);
    }

    fn request_declaration(&mut self, change: &StateChange<u8>) {
        let role = if change.decision == StateDecision::Rejected {
            EvidenceRole::RejectedDeclaration
        } else {
            EvidenceRole::Declaration
        };
        self.request(change.record, role, change.field, None);
    }

    fn request(
        &mut self,
        record: FrameId,
        role: EvidenceRole,
        field: &'static str,
        exact: Option<Range<usize>>,
    ) {
        if !self.pending.contains(&record) {
            self.pending.push(record);
        }
        self.result.fields.push(FieldEvidence {
            record,
            role,
            field,
            exact,
            resolution: FieldResolution::Unavailable,
        });
    }

    /// Accept only the declared record root, never a transformed attachment,
    /// a repeated layer, or the same numeric ID from an older revision.
    pub fn observe(&mut self, id: FrameId, view: &InspectView) {
        let Some(syntax) = self.session.format.profile.record_syntax else {
            return;
        };
        let ByteBacking::StreamSlice { layer_range, .. } = &view.backing else {
            return;
        };
        if !self.pending.contains(&id)
            || view.target != syntax.target
            || !view.belongs_to(self.session)
            || self
                .session
                .frame(id)
                .is_none_or(|f| f.byte_range != *layer_range)
            || view.raw_bytes.len() != layer_range.len()
        {
            return;
        }
        self.pending.retain(|&record| record != id);
        self.result.input_records.push(RecordFingerprint {
            record: id,
            media: layer_range.clone(),
            sha256: format!("{:x}", Sha256::digest(&view.raw_bytes)),
        });
        for field in self.result.fields.iter_mut().filter(|f| f.record == id) {
            field.resolve(view, layer_range);
        }
    }

    pub fn finish(mut self) -> InspectionEvidence<'a> {
        if let Some(syntax) = self.session.format.profile.record_syntax {
            for id in self.pending.clone() {
                let Some(frame) = self.session.frame(id) else {
                    continue;
                };
                if self.session.queries().sample_fragments(id).is_some() {
                    continue;
                }
                let backing = ByteBacking::StreamSlice {
                    outer_range: frame.byte_range.clone(),
                    layer_range: frame.byte_range.clone(),
                };
                // A failed optional inspection leaves explicit unavailable
                // entries. Never discard the original diagnostic or index.
                if let Ok(view) =
                    inspect_target_bytes(self.session, syntax.target, "Record", backing, Some(id))
                {
                    self.observe(id, &view);
                }
            }
        }
        self.result
            .input_records
            .sort_unstable_by_key(|input| input.record);
        self.result
    }
}

impl FieldEvidence {
    fn resolve(&mut self, view: &InspectView, layer: &Range<usize>) {
        let Some(base) = u64::try_from(layer.start)
            .ok()
            .and_then(|n| n.checked_mul(8))
        else {
            return;
        };
        let mut matches = view.tree.nodes.iter().filter(|node| {
            if node.desc.key != self.field || node.span.byte_range().is_empty() {
                return false;
            }
            let span = node.span.byte_range();
            span.end <= layer.len()
                && self.exact.as_ref().is_none_or(|expected| {
                    node.span.start.bit == 0
                        && node.span.end.bit == 0
                        && layer.start + span.start == expected.start
                        && layer.start + span.end == expected.end
                })
        });
        let Some(node) = matches.next() else { return };
        if matches.next().is_some() {
            self.resolution = FieldResolution::Ambiguous;
            return;
        }
        let Some(start) = base.checked_add(node.span.start.to_wire_bits()) else {
            return;
        };
        let Some(end) = base.checked_add(node.span.end.to_wire_bits()) else {
            return;
        };
        let value = match node.value {
            SyntaxValue::UInt(v) => Some(i128::from(v)),
            SyntaxValue::Int(v) => Some(i128::from(v)),
            SyntaxValue::Incomplete => None,
            _ => return,
        };
        let occurrence = FieldOccurrence {
            path: view.tree.logical_node_path(node.id),
            media_bits: [start, end],
            value,
            citation: FieldExplanation::new(node).citation(),
        };
        self.resolution = match node.status {
            NodeStatus::Ok if value.is_some() => FieldResolution::Observed(occurrence),
            NodeStatus::Ok => FieldResolution::Unavailable,
            NodeStatus::Invalid => FieldResolution::Invalid(occurrence),
            NodeStatus::Truncated => FieldResolution::Truncated(occurrence),
        };
    }
}
