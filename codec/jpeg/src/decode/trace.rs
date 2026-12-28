//! Physical source evidence for a requested block. Ordinary decoding
//! keeps no per-symbol history and stores no compressed byte buffers.
use codec_dct::SIDE;
use std::{fmt, ops::Range};

use crate::{Precision, QuantizationTable, tables::BLOCK_LEN};

use super::{
    AdditionalBits, Codeword, Correction,
    idct::{self, Block},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Token {
    Dc {
        code: Codeword,
        magnitude: AdditionalBits,
    },
    Ac {
        start: u8,
        code: Codeword,
        extra: AdditionalBits,
    },
    Correction(Correction),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockScan {
    /// Zero-based SOS, interval and MCU numbers within the image, scan and scan respectively.
    pub scan: usize,
    pub interval: usize,
    pub mcu: usize,
    /// Image-relative physical bits, including stuffing but not final alignment.
    /// Empty if a previous block already signalled the whole band as zero.
    pub source: Range<usize>,
    /// Previous quantized DC in this component before the point transform.
    pub dc_predictor: Option<i32>,
    /// Earlier EOB-run symbol when it covers this block.
    pub inherited_eob: Option<Range<usize>>,
    pub tokens: Vec<Token>,
}

#[derive(Clone, PartialEq, Eq)]
pub struct BlockTrace {
    pub component: u8,
    pub block_x: usize,
    pub block_y: usize,
    /// The physical extent of the DQT segment defining this quantizer.
    pub table_segment: Range<usize>,
    pub precision: Precision,
    /// Quantizers and coefficients use the same transmitted zig-zag order.
    pub quantization: QuantizationTable,
    pub coefficients: Block,
    pub scans: Vec<BlockScan>,
}

impl BlockTrace {
    /// Edge length in native component samples.
    pub const SIDE: usize = codec_dct::SIDE;

    /// Logical scan index to the input position of the two-dimensional IDCT.
    pub const SCAN_TO_RASTER: [usize; BLOCK_LEN] = codec_dct::ZIG_ZAG;

    /// Quantized levels and the exact dequantized transform input in raster order.
    pub fn transform_input(&self) -> ([i32; BLOCK_LEN], [i32; BLOCK_LEN]) {
        let mut levels = [0; BLOCK_LEN];
        let mut scaled = [0; BLOCK_LEN];
        for (i, &pos) in Self::SCAN_TO_RASTER.iter().enumerate() {
            levels[pos] = i32::from(self.coefficients[i]);
            scaled[pos] = idct::dequantize(self.coefficients[i], self.quantization.values[i]);
        }
        (levels, scaled)
    }

    /// IDCT output before adding the midpoint and clamping at the target depth.
    pub fn residual(&self) -> [[i64; SIDE]; SIDE] {
        idct::inverse(&self.coefficients, &self.quantization, self.precision)
    }

    /// Reconstruct the entire coded block. The final row or column of
    /// blocks can extend beyond the visible component rectangle.
    pub fn samples(&self) -> [[u16; SIDE]; SIDE] {
        idct::reconstruct(&self.coefficients, &self.quantization, self.precision)
    }
}

impl fmt::Debug for BlockTrace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BlockTrace")
            .field("component", &self.component)
            .field("block_x", &self.block_x)
            .field("block_y", &self.block_y)
            .field("precision", &self.precision)
            .field("scan_count", &self.scans.len())
            .finish_non_exhaustive()
    }
}

pub(super) struct Target {
    pub component: usize,
    pub block: usize,
    pub scans: Vec<BlockScan>,
}
