//! Optional block probes are observations returned by a decoder.
pub use analyzer_core::model::{
    BlockRect, FieldReference, MotionVector, PictureGeometry, Prediction, PredictionCell,
    SampleRows,
};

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
