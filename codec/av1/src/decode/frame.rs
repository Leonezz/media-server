//! A frame's samples, and everything the decoder keeps per 4x4 block while decoding a frame (the
//! specification's `YModes`, `RefFrames`, `Mvs`, `SegmentIds` and the rest).

/// One plane of samples, 16 bits each whatever the bit depth.
#[derive(Clone, Debug, Default)]
pub struct Plane {
    pub data: Vec<u16>,
    pub stride: usize,
    /// The allocated size, a whole number of superblocks.
    pub width: usize,
    pub height: usize,
}

impl Plane {
    pub fn new(width: usize, height: usize) -> Plane {
        Plane {
            data: vec![0; width * height],
            stride: width,
            width,
            height,
        }
    }

    #[inline]
    pub fn at(&self, x: usize, y: usize) -> u16 {
        self.data[y * self.stride + x]
    }

    #[inline]
    pub fn set(&mut self, x: usize, y: usize, v: u16) {
        self.data[y * self.stride + x] = v;
    }
}

/// A frame's planes: Y, then U and V (absent for monochrome).
#[derive(Clone, Debug, Default)]
pub struct FrameBuf {
    pub planes: Vec<Plane>,
    pub sub_x: usize,
    pub sub_y: usize,
    pub bit_depth: u8,
}

impl FrameBuf {
    /// A frame for `width` by `height` luma samples, padded to whole superblocks of `sb` samples.
    pub fn new(
        width: usize,
        height: usize,
        sb: usize,
        num_planes: usize,
        sub_x: usize,
        sub_y: usize,
        bit_depth: u8,
    ) -> FrameBuf {
        let w = width.div_ceil(sb) * sb;
        let h = height.div_ceil(sb) * sb;
        let mut planes = vec![Plane::new(w, h)];
        for _ in 1..num_planes {
            planes.push(Plane::new(w >> sub_x, h >> sub_y));
        }
        FrameBuf {
            planes,
            sub_x,
            sub_y,
            bit_depth,
        }
    }
}

/// A motion vector, row then column, in eighths of a luma sample.
pub type Mv = [i32; 2];

/// What the decoder keeps for each 4x4 luma block of the frame.
#[derive(Clone, Copy, Debug, Default)]
pub struct MiInfo {
    pub ref_frame: [i8; 2],
    pub mv: [Mv; 2],
    pub y_mode: u8,
    pub uv_mode: u8,
    pub mi_size: u8,
    pub segment_id: u8,
    pub palette_size: [u8; 2],
    pub interp_filter: [u8; 2],
    pub comp_group_idx: u8,
    pub compound_idx: u8,
    pub delta_lf: [i8; 4],
    pub is_inter: bool,
    pub skip: bool,
    pub skip_mode: bool,
    /// Whether this block has been decoded in the current frame (`RefFrames` "has been written").
    pub written: bool,
}

/// The per-frame state built up while decoding tiles and read by the loop filters.
pub struct FrameState {
    pub used_slots: u8,
    pub inspection: Option<crate::decode::inspect::Inspection>,
    pub cur: FrameBuf,
    pub mi_rows: usize,
    pub mi_cols: usize,
    /// The allocated size in 4x4 blocks, whole superblocks.
    pub mi_stride: usize,
    pub mi_alloc_rows: usize,
    pub mi: Vec<MiInfo>,
    pub palette_colors: Vec<[[u16; 8]; 2]>,
    pub inter_tx_sizes: Vec<u8>,
    pub tx_types: Vec<u8>,
    pub segment_ids: Vec<u8>,
    pub prev_segment_ids: Vec<u8>,
    /// Per plane, per 4x4 block of that plane.
    pub lf_tx_sizes: [Vec<u8>; 3],
    /// Per 64x64 block: which CDEF strengths it uses, or -1.
    pub cdef_idx: Vec<i8>,
    pub cdef_stride: usize,
    /// Loop restoration per plane, per unit.
    pub lr: [Vec<LrUnit>; 3],
    pub lr_cols: [usize; 3],
    pub lr_rows: [usize; 3],
    /// The projected motion field, per reference frame, per 8x8 block (`MotionFieldMvs`).
    pub motion_field: Vec<Vec<Mv>>,
}

/// One loop restoration unit's filter.
#[derive(Clone, Copy, Debug, Default)]
pub struct LrUnit {
    pub kind: u8,
    pub wiener: [[i32; 3]; 2],
    pub sgr_set: usize,
    pub sgr_xqd: [i32; 2],
}

pub const INVALID_MV: i32 = -1 << 15;

impl FrameState {
    pub fn new(cur: FrameBuf, mi_rows: usize, mi_cols: usize, sb4: usize) -> FrameState {
        let mi_stride = mi_cols.div_ceil(sb4) * sb4;
        let mi_alloc_rows = mi_rows.div_ceil(sb4) * sb4;
        let n = mi_stride * mi_alloc_rows;
        let cdef_stride = mi_stride / 16 + 1;
        FrameState {
            used_slots: 0,
            inspection: None,
            cur,
            mi_rows,
            mi_cols,
            mi_stride,
            mi_alloc_rows,
            mi: vec![MiInfo::default(); n],
            palette_colors: vec![[[0; 8]; 2]; n],
            inter_tx_sizes: vec![0; n],
            tx_types: vec![0; n],
            segment_ids: vec![0; n],
            prev_segment_ids: vec![0; n],
            lf_tx_sizes: [vec![0; n], vec![0; n], vec![0; n]],
            cdef_idx: vec![-1; cdef_stride * (mi_alloc_rows / 16 + 1)],
            cdef_stride,
            lr: [Vec::new(), Vec::new(), Vec::new()],
            lr_cols: [0; 3],
            lr_rows: [0; 3],
            motion_field: Vec::new(),
        }
    }

    #[inline]
    pub fn mi(&self, row: usize, col: usize) -> &MiInfo {
        &self.mi[row * self.mi_stride + col]
    }

    pub fn cdef_idx_at(&self, row: usize, col: usize) -> i8 {
        self.cdef_idx[(row >> 4) * self.cdef_stride + (col >> 4)]
    }

    pub fn set_cdef_idx(&mut self, row: usize, col: usize, v: i8) {
        let i = (row >> 4) * self.cdef_stride + (col >> 4);
        if let Some(c) = self.cdef_idx.get_mut(i) {
            *c = v;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_are_padded_to_whole_superblocks() {
        let f = FrameBuf::new(75, 51, 64, 3, 1, 1, 8);
        assert_eq!((f.planes[0].width, f.planes[0].height), (128, 64));
        assert_eq!((f.planes[1].width, f.planes[1].height), (64, 32));
        assert_eq!(f.planes.len(), 3);
        let mono = FrameBuf::new(16, 16, 64, 1, 1, 1, 10);
        assert_eq!(mono.planes.len(), 1);
    }

    #[test]
    fn block_info_is_kept_for_whole_superblocks() {
        let cur = FrameBuf::new(75, 51, 64, 3, 1, 1, 8);
        let mut s = FrameState::new(cur, 14, 20, 16);
        assert_eq!((s.mi_stride, s.mi_alloc_rows), (32, 16));
        let i = 13 * s.mi_stride + 31;
        s.mi[i].skip = true;
        assert!(s.mi(13, 31).skip);
        s.set_cdef_idx(17, 33, 2);
        assert_eq!(s.cdef_idx_at(16, 32), 2);
        assert_eq!(s.cdef_idx_at(0, 0), -1);
    }
}
