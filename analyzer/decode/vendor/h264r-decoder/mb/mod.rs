// Adapted from h264r-decoder 0.1.0 (ml-rust), src/mb/mod.rs, Apache-2.0.
// Modified for yams selected-sample replay. See LICENSE and NOTICE.
//! Macroblock decoding, reconstruction, and in-loop deblocking for I, P, and B slices.

mod cavlc;
mod cavlc_inter;
mod inter_mc;
mod intra_ref;
pub use cavlc::decode_cavlc_slice;
pub(crate) use inter_mc::{decode_skip_mb, mc_p_partition};
pub(crate) use intra_ref::{
    gather_intra_4x4_ref, gather_intra_8x8_ref, gather_intra_16x16_ref, recon_chroma_from_coeffs,
    write_intra_chroma_pred,
};

use h264r_decoder::mb::PictureState as Decoded;
use analyzer_playback::prediction::PredictorRule;

pub struct PictureState<'a, 'b> {
    pub inner: &'a mut Decoded,
    pub probe: &'a mut super::Probe<'b>,
}

impl std::ops::Deref for PictureState<'_, '_> {
    type Target = Decoded;
    fn deref(&self) -> &Decoded { self.inner }
}

impl std::ops::DerefMut for PictureState<'_, '_> {
    fn deref_mut(&mut self) -> &mut Decoded { self.inner }
}

impl PictureState<'_, '_> {
    #[inline]
    pub(crate) fn b4_idx(&self, bx: usize, by: usize) -> usize {
        by * (self.mb_w * 4) + bx
    }

    #[inline]
    pub(crate) fn bc_idx(&self, bx: usize, by: usize) -> usize {
        by * (self.mb_w * 2) + bx
    }

    fn neighbor_nc(arr: &[u8], stride: usize, bx: usize, by: usize) -> i8 {
        let left = (bx > 0).then(|| arr[by * stride + bx - 1]);
        let top = (by > 0).then(|| arr[(by - 1) * stride + bx]);
        match (left, top) {
            (Some(a), Some(b)) => ((u16::from(a) + u16::from(b) + 1) >> 1) as i8,
            (Some(a), None) => a as i8,
            (None, Some(b)) => b as i8,
            (None, None) => 0,
        }
    }

    fn luma_nc(&self, bx: usize, by: usize) -> i8 {
        Self::neighbor_nc(&self.nz_luma, self.mb_w * 4, bx, by)
    }

    fn chroma_nc(&self, is_cr: bool, bx: usize, by: usize) -> i8 {
        let arr = if is_cr { &self.nz_cr } else { &self.nz_cb };
        Self::neighbor_nc(arr, self.mb_w * 2, bx, by)
    }

    /// Median motion vector predictor for a 16x16 macroblock (Clause 8.4.1.3.1).
    pub(crate) fn mvp_16x16(&self, mb_x: usize, mb_y: usize, ref_idx: i8) -> ([i16; 2], PredictorRule) {
        self.mvp_16x16_list(&self.mv_l0, &self.ref_idx_l0, mb_x, mb_y, ref_idx)
    }

    /// Median motion vector predictor for a 16x16 macroblock on either L0 or L1 (Clause 8.4.1.3.1).
    pub(crate) fn mvp_16x16_list(
        &self,
        mv_list: &[[i16; 2]],
        ref_idx_list: &[i8],
        mb_x: usize,
        mb_y: usize,
        ref_idx: i8,
    ) -> ([i16; 2], PredictorRule) {
        let bx = mb_x * 4;
        let by = mb_y * 4;
        let a = if bx > 0 {
            let idx = self.b4_idx(bx - 1, by);
            Some((mv_list[idx], ref_idx_list[idx]))
        } else {
            None
        };
        let b = if by > 0 {
            let idx = self.b4_idx(bx, by - 1);
            Some((mv_list[idx], ref_idx_list[idx]))
        } else {
            None
        };
        let c = if by > 0 && bx + 4 < self.mb_w * 4 {
            let idx = self.b4_idx(bx + 4, by - 1);
            Some((mv_list[idx], ref_idx_list[idx]))
        } else if by > 0 && bx > 0 {
            let idx = self.b4_idx(bx - 1, by - 1);
            Some((mv_list[idx], ref_idx_list[idx]))
        } else {
            None
        };

        let mut matched_mv = ([0i16; 2], PredictorRule::NoNeighbors);
        let mut match_count = 0usize;
        for (i, n) in [a, b, c].into_iter().enumerate() {
            if let Some((mv, r)) = n && r == ref_idx {
                matched_mv = (mv, PredictorRule::UniqueMatch(i));
                match_count += 1;
            }
        }
        if match_count == 1 {
            return matched_mv;
        }
        if b.is_none() && c.is_none() {
            return a.map_or(([0, 0], PredictorRule::NoNeighbors), |x| (x.0, PredictorRule::Left));
        }
        let va = a.map_or([0, 0], |x| x.0);
        let vb = b.map_or([0, 0], |x| x.0);
        let vc = c.map_or([0, 0], |x| x.0);
        ([median3(va[0], vb[0], vc[0]), median3(va[1], vb[1], vc[1])], PredictorRule::Median)
    }
}

#[inline]
fn median3(a: i16, b: i16, c: i16) -> i16 {
    a.max(b).min(c.max(a.min(b)))
}
