//! Optional block probes are observations returned by a decoder.
pub use analyzer_core::model::{
    BlockRect, FieldReference, MotionVector, PictureGeometry, Prediction, PredictionCell,
    SampleRows,
};

/// CU prediction type. Skip and merge are separate choices, not modes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodingMode {
    Intra,
    Inter,
    Ibc,
    Palette,
}

impl CodingMode {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Intra => "Intra",
            Self::Inter => "Inter",
            Self::Ibc => "IBC",
            Self::Palette => "Palette",
        }
    }
}

/// Spatial MvLX before decoder-side motion vector refinement. These signed
/// displacements are in sixteenths of a luma sample, including at the crop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpatialTranslation {
    pub slot: u8,
    pub source: analyzer_core::ReferenceSource,
    pub poc: i32,
    pub dx_16: i32,
    pub dy_16: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpatialMotion {
    NotInter,
    Translational([Option<SpatialTranslation>; 2]),
    /// Affine or SbTMVP. Query the 4×4 field even when the values coincide.
    Subblock,
    Geometric,
}

/// One coded 4×4 luma cell of a subblock CU, clipped for display. MvLX is
/// the spatial field, before sample refinement. A missing list is unused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SpatialSubblock {
    pub rect: BlockRect,
    pub coded_rect: BlockRect,
    pub unit_id: analyzer_core::SubUnitId,
    pub vectors: [Option<SpatialTranslation>; 2],
}

impl SpatialSubblock {
    /// H.266 §8.5.5 spatial grid, in coded luma samples.
    pub const SIDE: u32 = 4;

    pub fn coded_rect_at(x: u32, y: u32) -> BlockRect {
        BlockRect {
            x: x / Self::SIDE * Self::SIDE,
            y: y / Self::SIDE * Self::SIDE,
            width: Self::SIDE,
            height: Self::SIDE,
        }
    }
}

/// One decoded luma leaf. The visible CU and CTU are clipped to the crop.
/// The coded rectangle retains the original origin and partition shape.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CodingUnit {
    pub rect: BlockRect,
    pub coded_rect: BlockRect,
    pub ctu: BlockRect,
    pub ctu_address: u32,
    pub slice_index: usize,
    pub unit_id: analyzer_core::SubUnitId,
    pub mode: CodingMode,
    pub skip: bool,
    pub merge: bool,
    /// Effective VVC adaptive colour transform at this CU.
    pub cu_act_enabled_flag: bool,
    /// Explicit transform selection. Zero does not preclude implicit MTS.
    pub mts_idx: u8,
    pub qp_y: i8,
    pub slice_qp_y: i8,
    pub intra_mode: Option<u8>,
    pub qt_depth: u8,
    pub mtt_depth: u8,
    pub motion: SpatialMotion,
}

/// AV2 luma prediction, including predictors with no single translation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Av2Prediction {
    Intra,
    Palette,
    IntraBlockCopy,
    Inter,
    InterIntra,
    Warp,
    Refined,
    Masked,
    Tip,
    BruCopy,
}

impl Av2Prediction {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Intra => "Intra",
            Self::Palette => "Palette",
            Self::IntraBlockCopy => "IBC",
            Self::Inter => "Inter",
            Self::InterIntra => "Inter-intra",
            Self::Warp => "Warp",
            Self::Refined => "Refined",
            Self::Masked => "Masked",
            Self::Tip => "TIP",
            Self::BruCopy => "BRU copy",
        }
    }
}

/// Signed displacement in eighths of a luma sample.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Av2Translation {
    pub dx_8: i32,
    pub dy_8: i32,
}

impl Av2Translation {
    pub const DENOMINATOR: u8 = 8;

    /// Units of the original AV2 MV per sample on each component axis.
    pub fn component_denominators(
        layout: crate::PlaneLayout,
        component: crate::reconstruction::Component,
    ) -> Option<[u8; 2]> {
        if layout == crate::PlaneLayout::Yuv440 {
            return None;
        }
        let (sx, sy) = layout.sampling(component)?;
        Some([Self::DENOMINATOR << sx, Self::DENOMINATOR << sy])
    }
}

/// A local list entry and the actual producer occupying the pre-refresh slot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Av2BlockReference {
    pub ref_idx: u8,
    pub slot: u8,
    pub source: analyzer_core::SubUnitId,
    /// When true the MV precedes reference resampling. It is not a screen displacement.
    pub scaled: bool,
    pub translation: Option<Av2Translation>,
}

/// AV2 luma leaf. The block and superblock are clipped to the visible window.
/// The original partition and the containing tile's OBU remain identifiable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Av2Block {
    pub rect: BlockRect,
    pub coded_rect: BlockRect,
    pub superblock: BlockRect,
    pub tile: u32,
    pub unit_id: analyzer_core::SubUnitId,
    pub segment_id: u8,
    pub q_index: u16,
    pub skip_mode: bool,
    pub skip_txfm: bool,
    pub prediction: Av2Prediction,
    pub intra_mode: Option<u8>,
    pub inter_mode: Option<u8>,
    pub references: [Option<Av2BlockReference>; 2],
}

/// One component at the granularity retained by the entropy decoder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ComponentResidual {
    /// An inter macroblock without a coded group or a transform size.
    Uncoded,
    Nonzero4x4 {
        nonzero: u8,
    },
    Coded8x8 {
        coded: bool,
    },
    /// AC belongs to the selected 4×4, DC to the entire macroblock.
    GroupedDc {
        ac_nonzero: u8,
        dc_coded: bool,
    },
}

/// Coefficient observations at a selected sample. Each component uses its own grid.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CoefficientSample {
    /// Direction of the selected prediction when retained.
    pub intra_mode: Option<u8>,
    pub luma: Option<ComponentResidual>,
    pub chroma: Option<ChromaSample>,
}

/// Cb and Cr in coded order. A shared prediction mode is already
/// recorded on the parent sample and has no separate chroma syntax.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChromaSample {
    pub intra_mode: Option<u8>,
    pub qp: [i8; 2],
    pub residual: [ComponentResidual; 2],
}

/// Boundary strengths on the coded 4×4 grid. A zero also covers absent edges.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BoundaryStrengths {
    pub left_bs: u8,
    pub top_bs: u8,
    pub beta_offset_div2: i8,
    pub tc_offset_div2: i8,
}

/// Resolved sample adaptive offset parameters after neighbor merges and scaling.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SampleAdaptiveOffset {
    #[default]
    Off,
    Band {
        start: u8,
        offsets: [i16; 4],
    },
    Edge {
        class: u8,
        offsets: [i16; 4],
    },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LoopFilters {
    /// Local bypass is independent of the surrounding unit's parameters.
    pub bypass: bool,
    pub deblock: Option<BoundaryStrengths>,
    /// Resolved offsets in Y, Cb, Cr order.
    pub sao: [SampleAdaptiveOffset; 3],
}

/// A mode number is meaningful only in the codebook selected by its provider.
/// Direction names are localized by the presentation layer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IntraDirection {
    Dc,
    Plane,
    Planar,
    Horizontal,
    Vertical,
    DownLeft,
    DownRight,
    VerticalRight,
    HorizontalDown,
    VerticalLeft,
    HorizontalUp,
    Angular,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct IntraModes {
    pub luma: &'static [IntraDirection],
    /// Alternate codebook for a particular prediction width.
    pub alternate: Option<(u32, &'static [IntraDirection])>,
    pub chroma: &'static [IntraDirection],
}

impl IntraModes {
    pub fn direction(self, width: u32, mode: u8) -> Option<IntraDirection> {
        let table = match self.alternate {
            Some((size, modes)) if size == width => modes,
            _ => self.luma,
        };
        table.get(usize::from(mode)).copied()
    }
}

/// The owning decoder supplies the original coded pattern and its interpretation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CodedGroups {
    pub raw: u8,
    pub luma: u8,
    /// Absent for a single plane or one shared pattern across all planes.
    pub chroma: Option<u8>,
}

/// Sparse observations at one queried location. A motion provider need not
/// support coefficient counts, filter replay, tiles or directional prediction.
/// None is distinct from a known zero, disabled filter or uncoded residual.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BlockEvidence {
    pub rows: SampleRows,
    pub grid_label: &'static str,
    pub unit_label: Option<&'static str>,
    pub entropy: Option<&'static str>,
    pub tile: Option<u32>,
    pub slice_group: Option<u8>,
    /// Present only when the component owns its own block and motion grid.
    pub colour_plane: Option<crate::reconstruction::Component>,
    pub transform_size: Option<u8>,
    pub pattern: Option<CodedGroups>,
    pub modes: IntraModes,
    pub intra_mode: Option<u8>,
    pub sample: Option<CoefficientSample>,
    pub luma_coded: Option<bool>,
    pub filters: Option<LoopFilters>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VideoBlock {
    /// Raster grid (MB or CTU) and actual coding unit, clipped to the preview.
    pub grid: BlockRect,
    pub grid_size: u32,
    pub address: u32,
    pub unit: BlockRect,
    pub unit_size: u32,
    /// Visible portion of the coded 4×4 sampling grid, independent of partitions.
    pub cell: BlockRect,
    pub slice_index: usize,
    pub qp_y: i8,
    pub slice_qp_y: i8,
    pub mode: Prediction,
    pub motion: [Option<MotionVector>; 2],
    pub evidence: BlockEvidence,
}
