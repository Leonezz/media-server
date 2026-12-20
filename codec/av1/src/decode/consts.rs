//! The specification's named values (section 3 and the semantics of section 6), and small helpers over the size
//! tables that the rest of the decoder uses everywhere.

use crate::decode::tables::{
    NUM_4X4_BLOCKS_HIGH, NUM_4X4_BLOCKS_WIDE, SUBSAMPLED_SIZE, TX_HEIGHT, TX_WIDTH,
};

pub const NUM_REF_FRAMES: usize = 8;
pub const REFS_PER_FRAME: usize = 7;
pub const PRIMARY_REF_NONE: u8 = 7;
pub const MAX_SEGMENTS: usize = 8;
pub const SEG_LVL_ALT_Q: usize = 0;
pub const SEG_LVL_ALT_LF_Y_V: usize = 1;
pub const SEG_LVL_REF_FRAME: usize = 5;
pub const SEG_LVL_SKIP: usize = 6;
pub const SEG_LVL_GLOBALMV: usize = 7;
pub const SEG_LVL_MAX: usize = 8;
pub const MAX_LOOP_FILTER: i32 = 63;
pub const WARPEDMODEL_PREC_BITS: i32 = 16;
pub const FRAME_LF_COUNT: usize = 4;
pub const MAX_TILE_COLS: usize = 64;
pub const MAX_TILE_ROWS: usize = 64;
pub const MAX_TILE_WIDTH: usize = 4096;
pub const MAX_TILE_AREA: usize = 4096 * 2304;
pub const SUPERRES_NUM: u32 = 8;
pub const SUPERRES_DENOM_MIN: u32 = 9;
pub const MAX_FRAME_DISTANCE: i32 = 31;
pub const REF_CAT_LEVEL: u32 = 640;
pub const MAX_REF_MV_STACK_SIZE: usize = 8;
pub const MV_BORDER: i32 = 128;
pub const INTRABC_DELAY_PIXELS: i32 = 256;
pub const LEAST_SQUARES_SAMPLES_MAX: usize = 8;

// Frame types
pub const KEY_FRAME: u8 = 0;
pub const INTER_FRAME: u8 = 1;
pub const INTRA_ONLY_FRAME: u8 = 2;
pub const SWITCH_FRAME: u8 = 3;

// Reference frames
pub const NONE: i8 = -1;
pub const INTRA_FRAME: i8 = 0;
pub const LAST_FRAME: i8 = 1;
pub const LAST2_FRAME: i8 = 2;
pub const LAST3_FRAME: i8 = 3;
pub const GOLDEN_FRAME: i8 = 4;
pub const BWDREF_FRAME: i8 = 5;
pub const ALTREF2_FRAME: i8 = 6;
pub const ALTREF_FRAME: i8 = 7;

// Block sizes
pub const BLOCK_4X4: u8 = 0;
pub const BLOCK_8X8: u8 = 3;
pub const BLOCK_32X32: u8 = 9;
pub const BLOCK_64X64: u8 = 12;
pub const BLOCK_128X128: u8 = 15;
pub const BLOCK_INVALID: u8 = 22;

// Partitions
pub const PARTITION_NONE: u8 = 0;
pub const PARTITION_HORZ: u8 = 1;
pub const PARTITION_VERT: u8 = 2;
pub const PARTITION_SPLIT: u8 = 3;
pub const PARTITION_HORZ_A: u8 = 4;
pub const PARTITION_HORZ_B: u8 = 5;
pub const PARTITION_VERT_A: u8 = 6;
pub const PARTITION_VERT_B: u8 = 7;
pub const PARTITION_HORZ_4: u8 = 8;
pub const PARTITION_VERT_4: u8 = 9;

// Intra modes, then inter modes, as YMode holds them
pub const DC_PRED: u8 = 0;
pub const V_PRED: u8 = 1;
pub const H_PRED: u8 = 2;
pub const D67_PRED: u8 = 8;
pub const SMOOTH_PRED: u8 = 9;
pub const SMOOTH_V_PRED: u8 = 10;
pub const SMOOTH_H_PRED: u8 = 11;
pub const UV_CFL_PRED: u8 = 13;
pub const NEARESTMV: u8 = 14;
pub const NEARMV: u8 = 15;
pub const GLOBALMV: u8 = 16;
pub const NEWMV: u8 = 17;
pub const NEAREST_NEARESTMV: u8 = 18;
pub const NEAR_NEARMV: u8 = 19;
pub const NEAREST_NEWMV: u8 = 20;
pub const NEW_NEARESTMV: u8 = 21;
pub const NEAR_NEWMV: u8 = 22;
pub const NEW_NEARMV: u8 = 23;
pub const GLOBAL_GLOBALMV: u8 = 24;
pub const NEW_NEWMV: u8 = 25;

// Transform sizes
pub const TX_4X4: u8 = 0;
pub const TX_16X16: u8 = 2;
pub const TX_32X32: u8 = 3;
pub const TX_64X64: u8 = 4;
pub const TX_16X32: u8 = 9;
pub const TX_32X16: u8 = 10;
pub const TX_32X64: u8 = 11;
pub const TX_64X32: u8 = 12;
pub const TX_16X64: u8 = 17;
pub const TX_64X16: u8 = 18;

// Transform modes
pub const ONLY_4X4: u8 = 0;
pub const TX_MODE_LARGEST: u8 = 1;
pub const TX_MODE_SELECT: u8 = 2;

// Transform types
pub const DCT_DCT: u8 = 0;
pub const ADST_DCT: u8 = 1;
pub const DCT_ADST: u8 = 2;
pub const ADST_ADST: u8 = 3;
pub const FLIPADST_DCT: u8 = 4;
pub const DCT_FLIPADST: u8 = 5;
pub const FLIPADST_FLIPADST: u8 = 6;
pub const ADST_FLIPADST: u8 = 7;
pub const FLIPADST_ADST: u8 = 8;
pub const IDTX: u8 = 9;
pub const V_DCT: u8 = 10;
pub const H_DCT: u8 = 11;
pub const V_ADST: u8 = 12;
pub const H_ADST: u8 = 13;
pub const V_FLIPADST: u8 = 14;
pub const H_FLIPADST: u8 = 15;

// Transform sets
pub const TX_SET_DCTONLY: u8 = 0;
pub const TX_SET_INTRA_1: u8 = 1;
pub const TX_SET_INTRA_2: u8 = 2;
pub const TX_SET_INTER_1: u8 = 1;
pub const TX_SET_INTER_2: u8 = 2;
pub const TX_SET_INTER_3: u8 = 3;

// Interpolation filters
pub const EIGHTTAP: u8 = 0;
pub const EIGHTTAP_SMOOTH: u8 = 1;
pub const EIGHTTAP_SHARP: u8 = 2;
pub const BILINEAR: u8 = 3;
pub const SWITCHABLE: u8 = 4;

// Global motion types
pub const IDENTITY: u8 = 0;
pub const TRANSLATION: u8 = 1;
pub const ROTZOOM: u8 = 2;
pub const AFFINE: u8 = 3;

// Motion modes
pub const SIMPLE: u8 = 0;
pub const OBMC: u8 = 1;
pub const LOCALWARP: u8 = 2;

// Compound types
pub const COMPOUND_WEDGE: u8 = 0;
pub const COMPOUND_DIFFWTD: u8 = 1;
pub const COMPOUND_AVERAGE: u8 = 2;
pub const COMPOUND_INTRA: u8 = 3;
pub const COMPOUND_DISTANCE: u8 = 4;

// Inter-intra modes
pub const II_DC_PRED: u8 = 0;
pub const II_V_PRED: u8 = 1;
pub const II_H_PRED: u8 = 2;
pub const II_SMOOTH_PRED: u8 = 3;

// Loop restoration types
pub const RESTORE_NONE: u8 = 0;
pub const RESTORE_WIENER: u8 = 1;
pub const RESTORE_SGRPROJ: u8 = 2;

/// A block size's width in 4x4 units.
#[inline]
pub fn bw4(size: u8) -> usize {
    usize::from(NUM_4X4_BLOCKS_WIDE[usize::from(size)])
}

/// A block size's height in 4x4 units.
#[inline]
pub fn bh4(size: u8) -> usize {
    usize::from(NUM_4X4_BLOCKS_HIGH[usize::from(size)])
}

/// A block size's width in samples.
#[inline]
pub fn block_width(size: u8) -> usize {
    bw4(size) * 4
}

/// A block size's height in samples.
#[inline]
pub fn block_height(size: u8) -> usize {
    bh4(size) * 4
}

/// A transform size's width in samples.
#[inline]
pub fn tx_width(tx: u8) -> usize {
    usize::from(TX_WIDTH[usize::from(tx)])
}

/// A transform size's height in samples.
#[inline]
pub fn tx_height(tx: u8) -> usize {
    usize::from(TX_HEIGHT[usize::from(tx)])
}

/// The block size a plane's part of a block has (`get_plane_residual_size`).
#[inline]
pub fn plane_residual_size(size: u8, sub_x: usize, sub_y: usize) -> u8 {
    SUBSAMPLED_SIZE[usize::from(size)][sub_x][sub_y]
}

/// The transform size of exactly this width and height (`find_tx_size`).
pub fn find_tx_size(w: usize, h: usize) -> u8 {
    (0..19u8)
        .find(|&t| tx_width(t) == w && tx_height(t) == h)
        .unwrap_or(TX_4X4)
}

#[inline]
pub fn round2(x: i32, n: u32) -> i32 {
    if n == 0 { x } else { (x + (1 << (n - 1))) >> n }
}

#[inline]
pub fn round2_64(x: i64, n: u32) -> i64 {
    if n == 0 { x } else { (x + (1 << (n - 1))) >> n }
}

#[inline]
pub fn round2_signed(x: i32, n: u32) -> i32 {
    if x >= 0 { round2(x, n) } else { -round2(-x, n) }
}

#[inline]
pub fn round2_signed_64(x: i64, n: u32) -> i64 {
    if x >= 0 {
        round2_64(x, n)
    } else {
        -round2_64(-x, n)
    }
}

/// The position of the highest set bit (`FloorLog2`), for x above 0.
#[inline]
pub fn floor_log2(x: u32) -> u32 {
    31 - x.max(1).leading_zeros()
}

/// The smallest n with x at most 1 << n (`CeilLog2`).
#[inline]
pub fn ceil_log2(x: u32) -> u32 {
    if x < 2 {
        0
    } else {
        32 - (x - 1).leading_zeros()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes_come_from_the_tables() {
        assert_eq!(
            (block_width(BLOCK_64X64), block_height(BLOCK_64X64)),
            (64, 64)
        );
        assert_eq!((bw4(16), bh4(16)), (1, 4)); // BLOCK_4X16
        assert_eq!((tx_width(TX_16X64), tx_height(TX_16X64)), (16, 64));
        assert_eq!(find_tx_size(32, 16), TX_32X16);
        assert_eq!(plane_residual_size(BLOCK_8X8, 1, 1), BLOCK_4X4);
        assert_eq!(plane_residual_size(BLOCK_64X64, 1, 1), BLOCK_32X32);
    }

    #[test]
    fn rounding_matches_the_specification() {
        assert_eq!(round2(5, 1), 3);
        assert_eq!(round2(-5, 1), -2);
        assert_eq!(round2_signed(-5, 1), -3);
        assert_eq!(round2(7, 0), 7);
        assert_eq!(floor_log2(1), 0);
        assert_eq!(floor_log2(1024), 10);
        assert_eq!(floor_log2(1025), 10);
        assert_eq!(ceil_log2(1), 0);
        assert_eq!(ceil_log2(5), 3);
        assert_eq!(ceil_log2(8), 3);
    }
}
