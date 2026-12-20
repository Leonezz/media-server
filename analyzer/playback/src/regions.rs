//! Optional coding-region evidence. The provider owns the partition tree,
//! reference storage, coordinate scales and order of reconstruction stages.
//! Lookups only inspect the retained target. None of them may decode or seek.
use analyzer_core::presentation::PictureId;

use crate::{
    dependencies::{Point, ReadRole, SampleRead},
    model::BlockRect,
    reconstruction::{Component, ReconstructionBlock},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Displacement {
    /// Signed numerator in native component samples.
    pub delta: [i32; 2],
    pub denominator: std::num::NonZeroU8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RegionLayout {
    /// Luma rectangles relative to the visible origin, clipped for painting.
    pub prediction: BlockRect,
    pub transform: BlockRect,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Slot {
    pub name: String,
    pub before: Option<PictureId>,
    pub after: Option<PictureId>,
    /// A zero vector is still a measured use of this slot.
    pub motion: Option<Displacement>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RegionDetails {
    pub picture: PictureId,
    pub mode: &'static str,
    /// Backend-native syntax names and effective values for this point.
    pub fields: Vec<(&'static str, String)>,
    pub slots: Vec<Slot>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PredictorInputs {
    /// Native precision at the selected point before blending.
    pub prediction: Option<u16>,
    pub picture: Option<PictureId>,
    pub motion: Option<Displacement>,
    pub reads: Vec<SampleRead>,
    /// Substituted constants have no coordinate in a reconstructed picture.
    pub defaults: Vec<(ReadRole, u16)>,
    /// Uninterpolated source samples aligned to the integer position of
    /// the reconstruction block, including any repeated edge samples.
    pub source_patch: Option<Vec<u16>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SampleStage {
    pub name: &'static str,
    /// Component samples at this stage in the reconstruction block's raster order.
    pub values: Vec<u16>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SampleEvidence {
    pub selected: usize,
    pub block: ReconstructionBlock,
    pub inputs: Vec<PredictorInputs>,
    /// Native precision after each applicable filter, in processing order.
    pub stages: Vec<SampleStage>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EvidenceError {
    OutsidePicture,
    Budget,
    MissingReference,
    Unverified,
}

/// One verified reconstruction, including a non-displayed one. Slots that
/// were available but never read are absent. Redisplay creates no new use.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PictureUse {
    pub picture: PictureId,
    pub references: Vec<PictureId>,
}
pub type PictureUses = Result<Vec<PictureUse>, crate::VideoError>;

pub trait RegionProbe: Send + Sync {
    fn layout(&self, point: Point) -> Option<RegionLayout>;
    /// Allocation-free traversal for a sampled motion field.
    fn visit_motion(&self, point: Point, emit: &mut dyn FnMut(Displacement));
    fn details(&self, point: Point) -> Option<RegionDetails>;
    fn sample(&self, point: Point, component: Component) -> Result<SampleEvidence, EvidenceError>;
}
