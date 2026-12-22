//! AV1 tile syntax and entropy state (AV1 §§5.11, 7.9–10, 8, 9).
//!
//! A tile owns one arithmetic stream and starts from the frame's probability
//! snapshot. Only the selected tile's final probabilities can outlive the
//! frame. Pixel reconstruction consumes the same blocks as inspection.
use std::{num::NonZeroU32, ops::Range};

use wire_codec::BitPos;

use crate::headers;

mod cdf;
mod coeff;
mod context;
mod entropy;
mod filters;
mod inter;
mod modes;
mod motion;
mod palette;
mod partition;
mod references;
mod residual;
mod scan;
mod stack;
mod state;

#[cfg(test)]
mod tests;

pub(crate) use context::{FrameContext, History};
pub use scan::{scan, tx_class};

type Result<T> = std::result::Result<T, TileError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TileError {
    #[error("truncated AV1 tile at bit {bit}")]
    Truncated { bit: usize },
    #[error("invalid AV1 tile: {0}")]
    Invalid(&'static str),
    #[error("AV1 tile exceeds the decode budget")]
    Limit,
    #[error("AV1 tile decoding cancelled")]
    Cancelled,
}

/// AV1 §5.11.27. Warp eligibility and reference prediction must agree on
/// scaling even when rounding erases a one-sample difference in extent.
pub(super) fn scale_factor(coded: usize, reference: usize) -> i64 {
    (((reference as i64) << 14) + (coded / 2) as i64) / coded as i64
}

/// Row and column displacement in eighths of a luma sample.
pub type Mv = [i16; 2];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tile {
    /// For a decoded OBU, the tile bytes are relative to its own complete
    /// Frame or Tile Group OBU, including the OBU envelope.
    pub bounds: headers::Tile,
    pub group: usize,
    pub blocks: Vec<Leaf>,
    pub transforms: Vec<Transform>,
    /// Signed quantized coefficients, addressed by Transform::levels.
    pub levels: Vec<i32>,
    pub restoration: Vec<Restoration>,
    pub cdef: Vec<Cdef>,
}

/// A coding block, in frame luma coordinates. Dimensions are nominal, before
/// clipping to the frame. The containing tile supplies the prediction boundary.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Leaf {
    pub x: u16,
    pub y: u16,
    pub width: u8,
    pub height: u8,
    pub tile: u16,
    pub group: u16,
    /// Partition decisions from the superblock down. Unused entries are 255.
    /// A 4x4 terminal has no further decision after an 8x8 split.
    pub path: [u8; 6],
    pub partition: u8,
    pub segment: u8,
    pub skip_mode: bool,
    pub skip: bool,
    pub qindex: u8,
    pub lossless: bool,
    pub delta_lf: [i8; 4],
    pub inter: bool,
    pub intrabc: bool,
    pub chroma: bool,
    /// Luma and chroma, each [left, above].
    pub available: [[bool; 2]; 2],
    pub modes: [u8; 2],
    /// Luma and chroma angle deltas in units of 3 degrees.
    pub angles: [i8; 2],
    pub filter_intra: Option<u8>,
    pub palette: [u8; 2],
    pub palette_data: Option<Box<Palette>>,
    /// Signed [U,V] alpha in eighths.
    pub cfl: [i8; 2],
    /// Logical reference numbers LAST..ALTREF = 1..7, intra = 0, none = -1.
    pub ref_frame: [i8; 2],
    pub mv: [Mv; 2],
    /// Number of fractional bits for coded motion-vector differences.
    pub mv_precision: u8,
    /// Vertical and horizontal interpolation filters.
    pub interp_filter: [u8; 2],
    /// 0 simple, 1 overlapped block motion compensation, 2 local warp.
    pub motion_mode: u8,
    pub warp_samples: Option<Box<[WarpSample]>>,
    pub compound: Option<u8>,
    pub interintra: Option<u8>,
    pub wedge_index: Option<u8>,
    pub wedge_sign: bool,
    pub mask_type: u8,
    pub transforms: Range<usize>,
    // Physical block scope relative to the tile, without a second trace tree.
    pub(super) syntax: Option<(BitPos, NonZeroU32)>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WarpSample {
    /// [x,y] in eighths of a luma sample.
    pub source: [i32; 2],
    pub reference: [i32; 2],
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Palette {
    pub colors: [[u16; 8]; 3],
    /// Raster order, nominal plane block width as stride. U and V share a map.
    pub indices: [Vec<u8>; 2],
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Transform {
    pub plane: u8,
    /// Origin in this plane's sample grid.
    pub x: u16,
    pub y: u16,
    pub size: u8,
    pub width: u8,
    pub height: u8,
    /// Transform type, absent for a zero residual.
    pub kind: Option<u8>,
    pub eob: u16,
    /// Raster order, stride min(width, 32), height min(height, 32).
    /// An empty range represents an all-zero transform.
    pub levels: Range<usize>,
    pub edges: Edges,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Edges {
    pub left: bool,
    pub above: bool,
    pub top_right: bool,
    pub bottom_left: bool,
    pub enabled: bool,
    pub filter_type: u8,
    /// Exclusive luma extent [x,y] used to extend CfL input at the frame edge.
    pub max_luma: [u32; 2],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cdef {
    /// Top-left luma sample of this 64x64 filter block.
    pub x: u16,
    pub y: u16,
    pub index: u8,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Restoration {
    pub plane: u8,
    /// Restoration unit coordinates, in units of the plane's restoration grid.
    pub row: u16,
    pub col: u16,
    /// RESTORE_NONE, RESTORE_WIENER or RESTORE_SGRPROJ.
    pub kind: u8,
    /// Horizontal then vertical, three outer taps in outside-to-inside order.
    pub wiener: [[i16; 3]; 2],
    pub sgr_set: u8,
    pub sgr_xqd: [i16; 2],
}

pub const IDTX: u8 = 9;
pub const COMPOUND_WEDGE: u8 = 0;
pub const COMPOUND_DIFFWTD: u8 = 1;
pub const COMPOUND_AVERAGE: u8 = 2;
pub const COMPOUND_DISTANCE: u8 = 4;

// AV1 §9.3, transform sizes in enum order.
const WIDTH: [u8; 19] = [
    4, 8, 16, 32, 64, 4, 8, 8, 16, 16, 32, 32, 64, 4, 16, 8, 32, 16, 64,
];
const HEIGHT: [u8; 19] = [
    4, 8, 16, 32, 64, 8, 4, 16, 8, 32, 16, 64, 32, 16, 4, 32, 8, 64, 16,
];

pub fn tx_width(size: u8) -> usize {
    WIDTH[size as usize] as usize
}

pub fn tx_height(size: u8) -> usize {
    HEIGHT[size as usize] as usize
}

impl Leaf {
    fn block_span(bits: Range<usize>) -> Option<(BitPos, NonZeroU32)> {
        let width = NonZeroU32::new(u32::try_from(bits.len()).ok()?)?;
        let byte = u32::try_from(bits.start / 8).ok()?;
        Some((BitPos::new(byte, (bits.start % 8) as u8), width))
    }

    fn col(&self) -> usize {
        self.x as usize / 4
    }
    fn row(&self) -> usize {
        self.y as usize / 4
    }
    fn w4(&self) -> usize {
        self.width as usize / 4
    }
    fn h4(&self) -> usize {
        self.height as usize / 4
    }

    /// BLOCK_SIZE in §9.3. Square and 2:1 sizes are interleaved, 4:1
    /// rectangles follow the 128x128 size.
    fn size(&self) -> usize {
        let w = self.w4().ilog2() as usize;
        let h = self.h4().ilog2() as usize;
        match w.abs_diff(h) {
            0 => 3 * w,
            1 => 3 * w.min(h) + 1 + usize::from(w > h),
            _ => 16 + 2 * w.min(h) + usize::from(w > h),
        }
    }

    fn size_group(&self) -> usize {
        self.w4().min(self.h4()).ilog2().min(3) as usize
    }
}
