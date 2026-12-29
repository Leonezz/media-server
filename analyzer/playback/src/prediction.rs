//! Owned observations for one requested prediction unit. Coordinates inside
//! the decision use the coded luma grid, including cropped-away neighbors.

use crate::{
    dependencies::SampleInputs,
    model::{BlockRect, MotionVector, VideoBlock},
    reconstruction::{FilterTrace, Reconstruction},
};
use analyzer_core::{FrameId, SourceId, SubUnitId};

/// A visible luma-grid position and the native component being inspected.
/// Most codecs have one prediction decision for the point. An independent
/// colour plane can select a different slice, motion field and filter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TracePoint {
    pub visible: (u32, u32),
    pub component: crate::reconstruction::Component,
}

impl From<(u32, u32)> for TracePoint {
    fn from(visible: (u32, u32)) -> Self {
        Self {
            visible,
            component: crate::reconstruction::Component::Y,
        }
    }
}

/// Half-open physical bit range relative to the complete coded unit.
/// A range may cover a group of decisions sharing an entropy code.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct UnitOrigin {
    pub source_id: SourceId,
    pub revision: u64,
    pub unit: SubUnitId,
    pub bits: std::ops::Range<u64>,
}

impl UnitOrigin {
    pub fn resolve<'a>(
        &self,
        session: &'a analyzer_core::AnalysisSession,
    ) -> Option<&'a analyzer_core::SubUnit> {
        if session.source_id != self.source_id
            || (session.revision != self.revision && !session.extends_revision(self.revision))
            || self.bits.is_empty()
        {
            return None;
        }
        let unit = session.sub_unit(self.unit)?;
        let len = u64::try_from(session.unit_byte_len(unit)?)
            .ok()?
            .checked_mul(8)?;
        (self.bits.end <= len).then_some(unit)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PredictionTrace {
    pub source_id: SourceId,
    pub revision: u64,
    pub frame: FrameId,
    pub slice: SubUnitId,
    pub origin: Option<UnitOrigin>,
    pub visible: (u32, u32),
    /// Coded luma location on the selected block’s sample grid.
    pub coded: (u32, u32),
    pub block: VideoBlock,
    pub unit: PredictionUnit,
    pub reconstruction: Box<Reconstruction>,
    /// An incomplete comparison must not hide valid prediction decisions.
    pub filters: Result<Box<FilterTrace>, &'static str>,
    /// Native inputs at the lock. These do not include collocated motion candidates.
    pub inputs: Box<SampleInputs>,
}

impl PredictionTrace {
    /// Physical position in a coded component plane. Subsampling takes
    /// place on the coding grid before the two fields are interleaved.
    pub fn component_sample(
        &self,
        component: crate::reconstruction::Component,
    ) -> Option<(u32, u32)> {
        if self
            .block
            .evidence
            .colour_plane
            .is_some_and(|c| c != component)
        {
            return None;
        }
        let (x, y) = self.reconstruction.layout.point(component, self.coded)?;
        Some((x, self.block.evidence.rows.display_row(y)?))
    }

    /// Clip the coded partition to its visible parent before drawing it.
    pub fn visible_partition(&self) -> BlockRect {
        let rows = self.block.evidence.rows;
        let Some(area) = rows.display_rect(self.unit.rect) else {
            return BlockRect {
                x: 0,
                y: 0,
                width: 0,
                height: 0,
            };
        };
        let parent = self.block.unit;
        let axis = |start: u32, length: u32, crop: u32, min: u32, size: u32| {
            let a = start.saturating_sub(crop).max(min);
            let b = (start + length).saturating_sub(crop).min(min + size);
            (a, b.saturating_sub(a))
        };
        let (x, width) = axis(
            area.x,
            area.width,
            self.coded.0 - self.visible.0,
            parent.x,
            parent.width,
        );
        let (y, height) = axis(
            area.y,
            area.height,
            (self.coded.1 - rows.grid_row(self.visible.1)) * rows.step(),
            parent.y,
            parent.height,
        );
        BlockRect {
            x,
            y,
            width,
            height,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PredictionUnit {
    pub rect: BlockRect,
    pub partition: &'static str,
    pub index: usize,
    /// AVC sub-macroblock partition, if present.
    pub sub_index: Option<usize>,
    pub decision: Decision,
    pub motion: [Option<MotionVector>; 2],
    pub weighting: Weighting,
    /// Successful temporal predictor inputs. They may belong to a candidate
    /// that was never selected for sample prediction.
    pub collocated: Vec<Collocated>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    Pcm,
    Palette {
        entries: u8,
        reused: u8,
        escape: bool,
        transpose: bool,
    },
    Intra {
        mode: u8,
        most_probable: Vec<u8>,
        selected: Option<usize>,
    },
    NeighborPrediction {
        kind: MotionMethod,
        lists: [Option<NeighborPredictor>; 2],
    },
    Merge {
        selected: usize,
        candidates: Vec<MergeCandidate>,
        /// Small luma units can suppress L1 after candidate selection.
        suppressed_l1: bool,
        /// Applied independently to the selected candidate in each list.
        integer_mv: [bool; 2],
    },
    Amvp {
        lists: [Option<Amvp>; 2],
        suppressed_l1: bool,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MotionMethod {
    Inter,
    Skip { forced_zero: bool },
    SpatialDirect { zero_fallback: bool, col_zero: bool },
    TemporalDirect,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NeighborPredictor {
    /// A, B and C (or D when C was unavailable), before the partition write.
    pub neighbors: [Option<Neighbor>; 3],
    pub rule: PredictorRule,
    pub predictor: [i16; 2],
    /// Absent for direct and skipped units.
    pub difference: Option<[i16; 2]>,
}

/// Indices refer to the input array, not to reference-list slots.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PredictorRule {
    Directional(usize),
    UniqueMatch(usize),
    Left,
    Median,
    NoNeighbors,
    SkipZero,
    /// No usable reference in either list among A, B and C (or D).
    DirectZero,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Neighbor {
    pub position: (u32, u32),
    pub motion: Option<MotionVector>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MergeCandidate {
    pub origin: CandidateOrigin,
    pub motion: [Option<MotionVector>; 2],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CandidateOrigin {
    Spatial(&'static str),
    Temporal,
    Combined { l0: usize, l1: usize },
    Zero,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Amvp {
    pub candidates: [(CandidateOrigin, [i16; 2]); 2],
    pub selected: usize,
    /// Raw MVD is in whole samples when integer_mv is set. Candidate
    /// and final vectors remain in quarter-sample units.
    pub difference: [i32; 2],
    pub integer_mv: bool,
    pub inferred_zero: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Collocated {
    /// List and slot of the picture containing the collocated location.
    pub list: usize,
    pub index: usize,
    pub position: (u32, u32),
    /// Motion stored at that location, if inter predicted.
    pub motion: Option<(usize, MotionVector)>,
    pub reference_poc: Option<i32>,
    pub scaling: Option<TemporalScale>,
    /// HEVC temporal result per destination list after distance scaling.
    pub predictor: Option<(usize, [i16; 2])>,
}

/// Distance terms after clamping and the actual fixed-point scale used.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TemporalScale {
    pub td: i32,
    pub tb: i32,
    pub factor: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Weighting {
    #[default]
    Default,
    /// Effective Y, Cb and Cr values per active list, including inferred defaults.
    Explicit([Option<[Weight; 3]>; 2]),
    /// Only the selected independent component used these list weights.
    ExplicitPlane {
        component: crate::reconstruction::Component,
        lists: [Option<Weight>; 2],
    },
    /// AVC implicit bi-prediction uses log2_weight_denom 5, with one
    /// additional shift bit for the sum of the two predictors.
    Implicit([i32; 2]),
}

impl Weighting {
    pub fn explicit_weight(
        self,
        list: usize,
        component: crate::reconstruction::Component,
    ) -> Option<Weight> {
        match self {
            Self::Explicit(lists) => Some(lists.get(list)?.as_ref()?[component as usize]),
            Self::ExplicitPlane {
                component: owner,
                lists,
            } if owner == component => *lists.get(list)?,
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Weight {
    pub weight: i32,
    pub offset: i32,
    pub log2_denom: u8,
}
