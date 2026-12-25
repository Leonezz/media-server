//! Native-precision observations for a single locked point in a picture.
//! Each component owns its block. Prediction and transform boundaries can differ.

use crate::model::BlockRect;

#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize,
)]
pub enum Component {
    #[default]
    Y,
    Cb,
    Cr,
}

impl Component {
    pub const ALL: [Self; 3] = [Self::Y, Self::Cb, Self::Cr];

    pub const fn label(self) -> &'static str {
        match self {
            Self::Y => "Y",
            Self::Cb => "Cb",
            Self::Cr => "Cr",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Reconstruction {
    pub layout: crate::PlaneLayout,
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
    /// Chroma residual includes (scale * luma residual) >> 3. The local
    /// transform is absent when the chroma coded block flag was zero.
    CrossComponent {
        scale: i8,
        transform: Option<Box<Transform>>,
    },
    /// The three residual arrays are combined after component prediction.
    /// A local transform can be absent even with a nonzero final residual.
    AdaptiveColour {
        scale: Option<i8>,
        transform: Option<Box<Transform>>,
        before: Vec<i32>,
        bypass: bool,
    },
    /// The decoder visited a block with no nonzero residual inputs.
    Uncoded,
    Skip,
    NoTransformTree,
    Pcm,
    /// Row-major palette decisions on this component's sample grid.
    Palette(Vec<PaletteSample>),
}

impl ResidualSource {
    pub fn has_predictor(&self) -> bool {
        !matches!(self, Self::Pcm | Self::Palette(_))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PaletteSample {
    Entry {
        index: u8,
        predictor: Option<u8>,
    },
    /// The signalled escape value, before scaling with QP′. Bypass has no QP′.
    Escape {
        value: u16,
        qp: Option<u8>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransformKind {
    /// A transform named by the provider, including separable combinations.
    Named(&'static str),
    Integer(&'static str),
    Dct,
    Dst,
    TransformSkip,
    TransquantBypass,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scan {
    Named(&'static str),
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
    /// Saved when rotation, RDPCM or cross-component prediction follows the inverse step.
    /// Otherwise the block residual is already the output of that step.
    pub before_modification: Option<Vec<i32>>,
}

/// Separately coded DC group. Each matrix records the output of its named step.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DcGroup {
    /// AVC has 2×2, 2×4 and 4×4 groups. VP8 has one 4×4 group.
    pub columns: usize,
    pub scan_to_raster: Vec<u16>,
    pub levels: Vec<i32>,
    pub hadamard: Vec<i32>,
    pub dequantized: Vec<i32>,
    /// Raster entry routed to coefficient zero of this 4×4 block.
    pub selected: usize,
}

/// A window straddling the locked sample, independent of transform and CTU
/// boundaries. The same visible samples are observed at every filter stage.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilterRegion {
    /// Coded component coordinates, restricted to the conformance window.
    pub rect: BlockRect,
    pub pre_filter: Vec<u16>,
    pub deblocked: Vec<u16>,
    /// Absent on AVC. An HEVC picture with SAO disabled still has an output.
    pub after_sao: Option<Vec<u16>>,
}

impl FilterRegion {
    pub fn index_at(&self, (x, y): (u32, u32)) -> Option<usize> {
        let (x, y) = (x.checked_sub(self.rect.x)?, y.checked_sub(self.rect.y)?);
        (x < self.rect.width && y < self.rect.height).then(|| (y * self.rect.width + x) as usize)
    }

    pub fn output(&self) -> &[u16] {
        self.after_sao.as_deref().unwrap_or(&self.deblocked)
    }
}

/// Direct source of the selected CTU's SAO parameters in raster order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SaoMerge {
    Left(u32),
    Above(u32),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FilterSettings {
    SliceOffsets {
        disable_idc: u8,
        /// Effective offsets (twice the signed values in the slice header).
        alpha_c0: i8,
        beta: i8,
    },
    Adaptive {
        /// Picture-wide enablement. The locked cell's bypass flag, boundary
        /// strengths and resolved offsets belong to the existing block map.
        picture_deblock: bool,
        picture_sao: bool,
        merge: Option<SaoMerge>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilterTrace {
    pub settings: FilterSettings,
    pub planes: [FilterRegion; 3],
}
