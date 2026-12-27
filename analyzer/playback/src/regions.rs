//! Optional coding-region evidence. The provider owns the partition tree,
//! reference storage, coordinate scales and order of reconstruction stages.
//! Lookups only inspect the retained target. None of them may decode or seek.
use analyzer_core::{
    AnalysisSession, SourceId,
    presentation::{DecodeActionId, PictureId},
};

use crate::{
    dependencies::{Point, ReadRole, SampleRead},
    model::BlockRect,
    reconstruction::{Component, ReconstructionBlock},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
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
    /// Per-contributor facts such as a blend weight, precision or palette index.
    pub note: Option<String>,
    /// Can differ from the selected component for cross-plane predictors.
    pub component: Component,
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

/// A horizontal resampling boundary. Stages starting at first_stage
/// use the output rectangle and index. Each coded column maps back to
/// its visible span, so matrix selection never guesses an inverse scale.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Resampling {
    pub first_stage: usize,
    pub rect: BlockRect,
    pub selected: usize,
    pub columns: Vec<std::ops::Range<u32>>,
    pub reads: Vec<SampleRead>,
}

pub use analyzer_core::model::SampleRows;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SampleEvidence {
    pub rows: SampleRows,
    pub resampling: Option<Resampling>,
    /// Additional measurements for this component and sample only.
    pub fields: Vec<(&'static str, String)>,
    /// Keep reconstruction and filter observations even if the prediction
    /// inputs themselves could not be verified.
    pub input_error: Option<EvidenceError>,
    pub selected: usize,
    pub block: ReconstructionBlock,
    pub inputs: Vec<PredictorInputs>,
    /// Native precision after each applicable filter, in processing order.
    pub stages: Vec<SampleStage>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EvidenceError {
    #[error("Point outside the picture")]
    OutsidePicture,
    /// The observation was produced without sample history.
    #[error("Sample evidence was not captured")]
    NotCaptured,
    #[error("Sample observation budget exceeded")]
    Budget,
    #[error("Missing sample reference")]
    MissingReference,
    #[error("Sample could not be verified")]
    Unverified,
}

/// One verified reconstruction, including a non-displayed one. Slots that
/// were available but never read are absent. Redisplay creates no new use.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PictureUse {
    pub picture: PictureId,
    pub references: Vec<PictureId>,
}
pub type PictureUses = Result<Vec<PictureUse>, crate::FrameError>;

impl SampleEvidence {
    /// Value at the output of this observation, including any change of
    /// grid at super-resolution and display-only processing when present.
    pub fn output_value(&self) -> Option<u16> {
        match self.stages.iter().enumerate().next_back() {
            Some((i, stage)) => stage.values.get(self.stage_grid(i).1).copied(),
            None => self.block.pre_filter.get(self.selected).copied(),
        }
    }

    pub fn stage_grid(&self, stage: usize) -> (BlockRect, usize) {
        match &self.resampling {
            Some(r) if stage >= r.first_stage => (r.rect, r.selected),
            _ => (self.block.rect, self.selected),
        }
    }
}

/// Alpha run coding is independent of prediction and colour transforms.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(tag = "mode", content = "value", rename_all = "snake_case")]
pub enum AlphaDelta {
    Signed(i16),
    Modulo(u16),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AlphaRunEvidence {
    pub sample: crate::AlphaSample,
    pub rows: SampleRows,
    /// Column and row within the coded picture or field.
    pub field_point: Point,
    pub slice: usize,
    pub entry: usize,
    /// Raster positions within the slice, including right padding.
    pub run: std::ops::Range<usize>,
    pub selected: usize,
    /// Absent at the initial value of −1.
    pub previous: Option<u16>,
    pub difference: AlphaDelta,
    /// Complete pair of codes, followed by the two syntax leaves to reveal.
    pub origin: crate::prediction::UnitOrigin,
    pub difference_origin: crate::prediction::UnitOrigin,
    pub run_origin: crate::prediction::UnitOrigin,
}

impl AlphaRunEvidence {
    pub fn base_value(&self) -> i32 {
        self.previous.map_or(-1, i32::from)
    }

    pub fn index_in_run(&self) -> usize {
        self.selected - self.run.start
    }
}

/// Explicit worker entry point for one native, full-resolution alpha sample.
pub type AlphaReplay = fn(
    &AnalysisSession,
    analyzer_core::FrameId,
    &crate::DecodedVideoFrame,
    Point,
    &mut dyn FnMut() -> bool,
) -> Result<AlphaRunEvidence, crate::PredictionError>;

/// A worker may replay a bounded prefix for a single locked point when a
/// block map could be retained but the complete sample history could not.
/// The provider verifies the result against the displayed picture.
pub type RegionReplay = fn(
    &analyzer_core::AnalysisSession,
    analyzer_core::FrameId,
    &crate::DecodedVideoFrame,
    Point,
    Component,
    &mut dyn FnMut() -> bool,
) -> Result<SampleEvidence, crate::PredictionError>;

/// A producer may be hidden or have multiple display events. Only a map
/// attached to a displayed picture has a trigger. Source sample positions
/// are in native component coordinates, without display-only grain.
#[derive(Clone, Copy)]
pub struct RegionSource {
    pub source_id: SourceId,
    pub revision: u64,
    pub picture: PictureId,
    pub trigger: Option<DecodeActionId>,
    pub bit_depth: u8,
    pub replay: ProducerReplay,
}

impl RegionSource {
    pub(crate) fn belongs_to(self, session: &AnalysisSession) -> bool {
        self.source_id == session.source_id
            && (self.revision == session.revision || session.extends_revision(self.revision))
    }

    /// A retained sample must belong to this display even when the caller
    /// does not request any dependency nodes. Redisplays reuse a producer
    /// but have their own trigger and timestamp.
    pub fn matches_display(
        self,
        session: &AnalysisSession,
        target: &analyzer_core::MediaFrame,
        frame: &crate::DecodedVideoFrame,
    ) -> bool {
        let index = session.presentation();
        self.belongs_to(session)
            && self.bit_depth == frame.source_bit_depth()
            && target.pts_ms == frame.pts_ms
            && self
                .trigger
                .and_then(|trigger| index.action(trigger))
                .filter(|a| a.record == target.id)
                .and_then(|a| a.display)
                .and_then(|d| index.display(d))
                .is_some_and(|d| d.target == Ok(self.picture))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProducerCapture {
    Samples,
    Point { component: Component, at: Point },
}

/// Run only on a worker, on a private decoder timeline. A reference map is
/// independent of any display or container event for the requested picture.
pub type ProducerReplay = fn(
    &AnalysisSession,
    PictureId,
    ProducerCapture,
    &mut dyn FnMut() -> bool,
) -> Result<crate::BlockMap, crate::PredictionError>;

pub trait RegionProbe: Send + Sync {
    fn dependency_source(&self) -> Option<RegionSource> {
        None
    }

    /// First output sample belonging to a pre-filter component coordinate.
    fn output_point(&self, _component: Component, at: Point) -> Option<Point> {
        Some(at)
    }

    /// Physical span of the coding decision owning the selected component.
    /// Never substitute an adjacent luma decision for an unmapped sample.
    fn origin(
        &self,
        _point: crate::prediction::TracePoint,
    ) -> Option<crate::prediction::UnitOrigin> {
        None
    }
    /// Return a worker entry point. Snapshot lookups never run the replay.
    fn sample_replay(&self) -> Option<RegionReplay> {
        None
    }
    /// Available only for an independently coded alpha run. Other alpha
    /// planes can still expose native values without this evidence.
    fn alpha_replay(&self) -> Option<AlphaReplay> {
        None
    }
    fn plane_layout(&self) -> crate::PlaneLayout {
        crate::PlaneLayout::Yuv420
    }
    /// Map a cropped luma position into the pre-filter picture.
    fn coded_luma(&self, point: Point) -> Point {
        point
    }
    /// With interleaved fields a contiguous region is only one displayed
    /// row high. Neighbouring rows can belong to different partitions.
    fn interleaved_fields(&self) -> bool {
        false
    }
    fn layout(&self, point: Point) -> Option<RegionLayout>;
    /// Allocation-free traversal for a sampled motion field.
    fn visit_motion(&self, point: Point, emit: &mut dyn FnMut(Displacement));
    fn details(&self, point: Point) -> Option<RegionDetails>;
    fn sample(&self, point: Point, component: Component) -> Result<SampleEvidence, EvidenceError>;
}
