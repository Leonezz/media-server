//! Native-precision observations for a single locked point in a 4:2:0 picture.
//! Each component owns its block. Prediction and transform boundaries can differ.

use crate::model::BlockRect;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Component {
    #[default]
    Y,
    Cb,
    Cr,
}

impl Component {
    pub const ALL: [Self; 3] = [Self::Y, Self::Cb, Self::Cr];

    /// Apply subsampling after the visible-to-coded crop translation.
    pub fn point(self, (x, y): (u32, u32)) -> (u32, u32) {
        match self {
            Self::Y => (x, y),
            Self::Cb | Self::Cr => (x / 2, y / 2),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reconstruction {
    pub bit_depth: u8,
    pub planes: [Result<ReconstructionBlock, &'static str>; 3],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReconstructionBlock {
    /// Coded component samples. When no transform size is present, retain
    /// the coding block for this component.
    pub rect: BlockRect,
    pub source: ResidualSource,
    pub dc: Option<DcGroup>,
    /// Raster order. PCM supplies only the pre-filter samples.
    pub predictor: Vec<u16>,
    /// Signed values entering the actual add, before sample clipping.
    pub residual: Vec<i32>,
    pub pre_filter: Vec<u16>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ResidualSource {
    Coded(Box<Transform>),
    /// The decoder visited a block with no nonzero residual inputs.
    Uncoded,
    Skip,
    NoTransformTree,
    Pcm,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransformKind {
    Avc4x4,
    Avc8x8,
    Dct,
    Dst,
    TransformSkip,
    TransquantBypass,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scan {
    Zigzag,
    /// AVC CAVLC 8×8 uses four interleaved 16-coefficient lists.
    Interleaved,
    Diagonal,
    Horizontal,
    Vertical,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Transform {
    pub kind: TransformKind,
    /// Effective component QP used in inverse quantization, including depth offset.
    pub qp: Option<i32>,
    pub scan: Scan,
    /// Logical scan position to raster index. Excludes separately coded AVC DC.
    pub scan_to_raster: Vec<u16>,
    /// Signed decoded levels in raster order, before HEVC range clamping.
    /// When DC is separate, position 0 is unused.
    pub levels: Vec<i32>,
    /// Actual inverse transform input, including routed DC. Absent for bypass.
    pub dequantized: Option<Vec<i32>>,
    /// Saved only when rotation or RDPCM runs after the inverse step.
    /// Otherwise the block residual is already the output of that step.
    pub before_modification: Option<Vec<i32>>,
}

/// Separately coded AVC Intra16×16 luma (4×4) or chroma (2×2) DC group.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DcGroup {
    pub scan_to_raster: Vec<u16>,
    pub levels: Vec<i32>,
    pub hadamard: Vec<i32>,
    pub dequantized: Vec<i32>,
    /// Raster entry routed to coefficient zero of this 4×4 block.
    pub selected: usize,
}
