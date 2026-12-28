//! Project codec-owned picture state into stable session IDs in decoding
//! order. Appended snapshots share completed pictures and fork each track's DPB.

mod dpb;
mod timing;

pub use timing::{
    DisplayStructure, FieldAssociation, FieldParity, PictureSignal, PictureTiming, SourceScan,
    TimingIndication,
};

pub use dpb::{
    DpbAction, DpbChange, DpbEntry, DpbMarking, DpbSlot, DpbTransition, Mmco, RefMarking,
};

use std::{fmt, sync::Arc};

use yams_diagnostics::{ContextError, Diagnostic, Reason, frame, reason};

use crate::{AnalysisSession, FrameId, MediaFrame, SnapshotVec, SubUnitId};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReferenceTarget {
    ShortTerm(i64),
    LongTerm(i64),
    LongTermLsb(u16),
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PictureReferences {
    /// Signal from this picture's active sequence, without display defaults.
    pub color: Option<crate::VideoColor>,
    pub poc: i64,
    pub details: PictureDetails,
    /// Relative to this picture’s temporal sub-layer, where present.
    pub is_reference: bool,
    pub dpb: DpbTransition,
    pub slices: Vec<SliceReferences>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PictureDetails {
    FrameNumber {
        /// PPS of the first primary slice, resolved at its own byte offset.
        pps_id: u8,
        frame_num: u16,
        /// Current picture's POC before MMCO 5 resets the stored POC to zero.
        prediction_poc: i64,
    },
    ReferenceSet {
        pps_id: u8,
        decode_start: Option<FrameId>,
        temporal_id: u8,
        output: bool,
        timing: PictureTiming,
        skipped_rasl: bool,
        rps: Vec<ReferenceSetEntry>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReferenceSetEntry {
    pub target: ReferenceTarget,
    pub frame_id: Option<FrameId>,
    pub used: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SliceKind {
    I,
    P,
    B,
    SP,
    SI,
}

/// Active fields in one independently coded slice. Keep the bitstream
/// index and the selected parity even when both slots name the same frame.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FieldReferences {
    pub rows: crate::model::SampleRows,
    pub poc: i64,
    pub targets: [Vec<Option<crate::model::SampleRows>>; 2],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SliceReferences {
    /// AVC colour_plane_id for an independently coded 4:4:4 slice.
    pub colour_plane_id: Option<u8>,
    pub field: Option<Box<FieldReferences>>,
    pub sub_unit_id: SubUnitId,
    pub slice_type: SliceKind,
    pub dependent: bool,
    /// Candidate frame IDs by active reference index. A missing entry does
    /// not shift later slots. Actual block usage requires slice-data decoding.
    pub lists: [Vec<Option<FrameId>>; 2],
}

impl fmt::Display for PictureReferences {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let status = if self.is_reference {
            "reference"
        } else {
            "non-reference"
        };
        write!(f, "POC {} · ", self.poc)?;
        match &self.details {
            PictureDetails::FrameNumber { frame_num, .. } => {
                write!(f, "frame_num {frame_num} · {status}")
            }
            PictureDetails::ReferenceSet {
                temporal_id,
                output,
                timing,
                skipped_rasl,
                ..
            } => {
                write!(f, "TID {temporal_id} · sub-layer {status}")?;
                timing.fmt(f)?;
                if !output {
                    f.write_str(" · output suppressed")?;
                }
                if *skipped_rasl {
                    f.write_str(" · RASL skipped at random access")?;
                }
                Ok(())
            }
        }
    }
}

impl PictureReferences {
    pub fn timing(&self) -> Option<&PictureTiming> {
        match &self.details {
            PictureDetails::ReferenceSet { timing, .. } => Some(timing),
            PictureDetails::FrameNumber { .. } => None,
        }
    }

    pub fn field_pair(&self) -> bool {
        self.slices.first().is_some_and(|s| s.field.is_some())
    }

    pub fn slots(&self) -> impl Iterator<Item = &Option<FrameId>> {
        self.slices.iter().flat_map(|s| s.lists.iter().flatten())
    }

    /// Count unavailable active L0/L1 slots across every slice segment,
    /// including repetitions. A retained RPS entry alone is not a slot.
    pub fn missing_slot_count(&self) -> usize {
        self.slots().filter(|slot| slot.is_none()).count()
    }

    /// Output suppression belongs to the coded picture, independent of
    /// container visibility or the association of complementary fields.
    pub fn output_suppressed(&self) -> bool {
        self.skipped_rasl()
            || matches!(
                self.details,
                PictureDetails::ReferenceSet { output: false, .. }
            )
    }

    /// Leading pictures skipped when decoding from a random access point can
    /// refer outside the capture. Their lists remain available for inspection.
    pub fn skipped_rasl(&self) -> bool {
        matches!(
            self.details,
            PictureDetails::ReferenceSet {
                skipped_rasl: true,
                ..
            }
        )
    }

    /// The RPS includes pictures retained for later use even when no active
    /// list selects them. Keep absolute POCs distinct from LSB-only targets.
    pub fn rps_summary(&self) -> Option<String> {
        use ReferenceTarget::*;
        let PictureDetails::ReferenceSet { rps, .. } = &self.details else {
            return None;
        };
        if rps.is_empty() {
            return Some("RPS: empty".to_owned());
        }
        let entries = rps
            .iter()
            .map(|reference| {
                let target = match reference.target {
                    ShortTerm(poc) => format!("ST POC {poc}"),
                    LongTerm(poc) => format!("LT POC {poc}"),
                    LongTermLsb(lsb) => format!("LT LSB {lsb}"),
                };
                let id = reference
                    .frame_id
                    .map_or_else(|| "?".to_owned(), |id| format!("#{}", id.0));
                let usage = if reference.used {
                    "current"
                } else {
                    "retained"
                };
                format!("{target} → {id} ({usage})")
            })
            .collect::<Vec<_>>();
        Some(format!("RPS: {}", entries.join(", ")))
    }
}

fn field_name(rows: crate::model::SampleRows) -> &'static str {
    use crate::model::SampleRows;
    match rows {
        SampleRows::Frame => "frame",
        SampleRows::TopField => "top",
        SampleRows::BottomField => "bottom",
    }
}

impl fmt::Display for SliceReferences {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:?}", self.slice_type)?;
        if let Some(id) = self.colour_plane_id {
            write!(f, " · colour_plane_id {id}")?;
        }
        if let Some(field) = &self.field {
            write!(f, " · {} · POC {}", field_name(field.rows), field.poc)?;
        }
        if self.dependent {
            f.write_str(" (dependent segment)")?;
        }
        for (i, slots) in self.lists.iter().enumerate() {
            if slots.is_empty() {
                continue;
            }
            write!(f, " · L{i} [")?;
            for (index, slot) in slots.iter().enumerate() {
                if index > 0 {
                    f.write_str(", ")?;
                }
                match slot {
                    Some(id) => {
                        write!(f, "#{}", id.0)?;
                        if let Some(rows) = self
                            .field
                            .as_ref()
                            .and_then(|field| field.targets[i].get(index))
                            .copied()
                            .flatten()
                        {
                            write!(f, " {}", field_name(rows))?;
                        }
                    }
                    None => f.write_str("?")?,
                }
            }
            f.write_str("]")?;
        }
        Ok(())
    }
}

/// Snapshots share the original cause. Display and Debug never format input
/// bytes, foreign codec messages, or the source's unreviewed text.
#[derive(Debug, Clone, thiserror::Error)]
pub enum ReferenceError {
    #[error("Damaged access unit at frame #{}", .frame.0)]
    Damaged { frame: FrameId },
    #[error("{summary}")]
    Failed {
        summary: &'static str,
        #[source]
        source: Arc<ContextError>,
    },
}

impl ReferenceError {
    #[track_caller]
    pub fn at(
        frame: &MediaFrame,
        operation: &'static str,
        unit: Option<SubUnitId>,
        summary: &'static str,
        source: impl std::error::Error + Diagnostic + Send + Sync + 'static,
    ) -> Self {
        let mut context = frame!(
            operation,
            frame_id = frame.id.0,
            track_id = frame.track_id.0
        )
        .with_reason(source.diagnostic_or("analyzer.references"));
        if let Some(id) = unit {
            context = context.field("unit_id", id.0);
        }
        Self::Failed {
            summary,
            source: Arc::new(ContextError::with_frame(source, context)),
        }
    }
}

impl Diagnostic for ReferenceError {
    fn diagnostic(&self) -> Option<Reason> {
        match self {
            Self::Damaged { frame } => Some(reason!("analyzer.damaged", frame_id = frame.0)),
            Self::Failed { source, .. } => source.diagnostic(),
        }
    }
}

// A rebuilt live snapshot can reproduce a failure without sharing its Arc.
impl PartialEq for ReferenceError {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Damaged { frame: a }, Self::Damaged { frame: b }) => a == b,
            (Self::Failed { source: a, .. }, Self::Failed { source: b, .. }) => {
                a.context() == b.context()
            }
            _ => false,
        }
    }
}

impl Eq for ReferenceError {}

/// Optional reference-list projection. Tracks without a decoded-picture
/// buffer do not need to implement it.
pub trait ReferenceLists {
    /// First prerequisite for a cold replay. No value means there is no
    /// verified starting point, even if a container marks the sample as sync.
    fn replay_start(&self, session: &AnalysisSession, id: FrameId) -> Option<FrameId>;

    fn picture(&self, id: FrameId) -> Option<&PictureReferences>;
    fn dependents(&self, id: FrameId) -> Option<&SnapshotVec<FrameId>>;
    fn failure(&self, id: FrameId) -> Option<&ReferenceError>;
}

impl AnalysisSession {
    pub fn picture_references(&self, id: FrameId) -> Option<&PictureReferences> {
        self.reference_lists(id)?.picture(id)
    }
    pub fn reference_dependents(&self, id: FrameId) -> &SnapshotVec<FrameId> {
        self.reference_lists(id)
            .and_then(|r| r.dependents(id))
            .unwrap_or(&super::NO_FRAMES)
    }
    pub fn reference_error(&self, id: FrameId) -> Option<&ReferenceError> {
        self.reference_lists(id)?.failure(id)
    }
}
