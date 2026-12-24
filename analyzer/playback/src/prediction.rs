//! Owned observations for one requested prediction unit. Coordinates inside
//! the decision use the coded luma grid, including cropped-away neighbors.

use crate::{
    dependencies::SampleInputs,
    model::{BlockRect, MotionVector, VideoBlock},
    reconstruction::{FilterTrace, Reconstruction},
};
use analyzer_core::{FrameId, SourceId, SubUnitId};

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
        let len = u64::try_from(unit.byte_range.len()).ok()?.checked_mul(8)?;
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
    /// Clip the coded partition to its visible parent before drawing it.
    pub fn visible_partition(&self) -> BlockRect {
        let area = self.unit.rect;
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
            self.coded.1 - self.visible.1,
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
        /// Bi-prediction is restricted for 4×8 and 8×4 luma units.
        suppressed_l1: bool,
        /// Only the selected candidate is converted to integer precision.
        integer_mv: bool,
    },
    Amvp([Option<Amvp>; 2]),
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
    /// AVC implicit bi-prediction uses log2_weight_denom 5, with one
    /// additional shift bit for the sum of the two predictors.
    Implicit([i32; 2]),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
pub struct Weight {
    pub weight: i32,
    pub offset: i32,
    pub log2_denom: u8,
}
