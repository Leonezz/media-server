//! What the decoder keeps about each 8x8 block of a frame (its mode info), and the names of block sizes, modes and
//! references that the rest of the decoder uses.

use crate::tables;

pub const BLOCK_8X8: u8 = 3;
pub const BLOCK_16X16: u8 = 6;
pub const BLOCK_64X64: u8 = 12;
/// What [`tables::SUBSIZE`] and [`tables::SS_SIZE`] give for a size that can't be.
pub const BLOCK_INVALID: u8 = 14;

pub const DC_PRED: u8 = 0;
pub const V_PRED: u8 = 1;
pub const H_PRED: u8 = 2;
pub const D45_PRED: u8 = 3;
pub const D135_PRED: u8 = 4;
pub const D117_PRED: u8 = 5;
pub const D153_PRED: u8 = 6;
pub const D207_PRED: u8 = 7;
pub const D63_PRED: u8 = 8;
pub const TM_PRED: u8 = 9;
pub const NEARESTMV: u8 = 10;
pub const NEARMV: u8 = 11;
pub const ZEROMV: u8 = 12;
pub const NEWMV: u8 = 13;

/// References: no second one, intra, then the three a frame can use.
pub const NONE: i8 = -1;
pub const INTRA_FRAME: i8 = 0;
pub const LAST_FRAME: i8 = 1;
pub const GOLDEN_FRAME: i8 = 2;
pub const ALTREF_FRAME: i8 = 3;

/// A motion vector, in eighths of a luma sample.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mv {
    pub row: i32,
    pub col: i32,
}

impl Mv {
    pub const ZERO: Mv = Mv { row: 0, col: 0 };
}

/// One block's mode info, kept for each 8x8 block it covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MiInfo {
    pub size: u8,
    pub skip: bool,
    pub tx_size: u8,
    pub y_mode: u8,
    /// The intra mode of each 4x4 quarter of an 8x8 block (all `y_mode` for larger blocks).
    pub sub_modes: [u8; 4],
    pub uv_mode: u8,
    pub ref_frame: [i8; 2],
    /// Motion vectors by reference and 4x4 quarter: the last quarter's is the block's.
    pub mv: [[Mv; 4]; 2],
    pub interp_filter: u8,
    pub segment_id: u8,
}

impl Default for MiInfo {
    fn default() -> MiInfo {
        MiInfo {
            size: BLOCK_64X64,
            skip: false,
            tx_size: 0,
            y_mode: DC_PRED,
            sub_modes: [DC_PRED; 4],
            uv_mode: DC_PRED,
            ref_frame: [INTRA_FRAME, NONE],
            mv: [[Mv::ZERO; 4]; 2],
            interp_filter: 0,
            segment_id: 0,
        }
    }
}

impl MiInfo {
    pub fn is_inter(&self) -> bool {
        self.ref_frame[0] > INTRA_FRAME
    }

    /// The chroma transform size (`get_uv_tx_size`).
    pub fn uv_tx_size(&self, ss_x: u8, ss_y: u8) -> u8 {
        if self.size < BLOCK_8X8 {
            return 0;
        }
        let uv = plane_size(self.size, ss_x, ss_y);
        self.tx_size.min(
            tables::MAX_TX_SIZE
                .get(usize::from(uv))
                .copied()
                .unwrap_or(0),
        )
    }
}

/// A block's size in a plane subsampled by `ss_x` and `ss_y` ([`BLOCK_INVALID`] when it can't be).
pub fn plane_size(size: u8, ss_x: u8, ss_y: u8) -> u8 {
    tables::SS_SIZE
        .get(usize::from(size))
        .map_or(BLOCK_INVALID, |s| {
            s[usize::from(ss_x & 1)][usize::from(ss_y & 1)]
        })
}

/// What the motion vector prediction of later frames uses of a block: its references and motion vectors.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PrevMv {
    pub ref_frame: [i8; 2],
    pub mv: [Mv; 2],
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chroma_sizes_follow_subsampling() {
        // A 16x16 block is 8x8 in 4:2:0 chroma, 8x16 in 4:2:2, and can't be 32x16 in 4:4:0
        assert_eq!(plane_size(BLOCK_16X16, 1, 1), BLOCK_8X8);
        assert_eq!(plane_size(BLOCK_16X16, 0, 0), BLOCK_16X16);
        assert_eq!(plane_size(4, 1, 0), BLOCK_INVALID);
        let mi = MiInfo {
            size: BLOCK_16X16,
            tx_size: 2,
            ..MiInfo::default()
        };
        assert_eq!(mi.uv_tx_size(1, 1), 1);
        assert_eq!(mi.uv_tx_size(0, 0), 2);
        let small = MiInfo {
            size: 0,
            tx_size: 0,
            ..MiInfo::default()
        };
        assert_eq!(small.uv_tx_size(1, 1), 0);
        assert!(!MiInfo::default().is_inter());
    }
}
