//! Optional block probes are observations returned by a decoder.
pub use analyzer_core::model::{
    BlockRect, MotionVector, PictureGeometry, Prediction, PredictionCell,
};

/// Luma information with the granularity retained by the AVC entropy decoder.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AvcLuma {
    /// An inter macroblock without coded luma or a transform size.
    Uncoded,
    FourByFour {
        nonzero: u8,
    },
    EightByEight {
        coded: bool,
    },
    /// AC belongs to the selected 4×4, DC to the entire macroblock.
    Intra16x16 {
        ac_nonzero: u8,
        dc_coded: bool,
    },
}

/// AVC probe data for a non-PCM, non-skipped macroblock. Chroma pairs are
/// ordered Cb, Cr. Each chroma 4×4 covers 8×8 visible or cropped luma samples.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AvcSample {
    /// Derived Intra_4x4 or Intra_8x8 direction. I16 direction is not retained.
    pub intra_mode: Option<u8>,
    pub luma: Option<AvcLuma>,
    pub chroma_intra_mode: Option<u8>,
    pub chroma_qp: [u8; 2],
    pub chroma_ac: [u8; 2],
    /// Coded DC groups for the entire macroblock, unavailable for CAVLC.
    pub chroma_dc: Option<[bool; 2]>,
}

/// Boundary strengths on the coded 4×4 grid. A zero also covers absent edges.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HevcDeblock {
    pub left_bs: u8,
    pub top_bs: u8,
    pub beta_offset_div2: i8,
    pub tc_offset_div2: i8,
}

/// Resolved sample adaptive offset parameters after CTU merges and scaling.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HevcSao {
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
pub struct HevcFilters {
    /// Local bypass is independent of the surrounding CTU's parameters.
    pub bypass: bool,
    pub deblock: Option<HevcDeblock>,
    /// CTU parameters in Y, Cb, Cr order.
    pub sao: [HevcSao; 3],
}

/// One decoded probe sample shared by the decoder and headless projections.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BlockDetails {
    Avc {
        transform_8x8: Option<bool>,
        cbp: Option<u8>,
        cabac: bool,
        sample: Option<AvcSample>,
    },
    Hevc {
        tile_id: u32,
        intra_mode: Option<u8>,
        luma_cbf: Option<bool>,
        filters: HevcFilters,
    },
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
    pub details: BlockDetails,
}
