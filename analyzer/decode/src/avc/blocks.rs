//! Compact AVC macroblock data and motion at 4×4 sample resolution.
//! Lookup maps visible coordinates back to the original cropped picture.

use analyzer_core::model::{BlockRect, MotionVector, Prediction};
use h264r_decoder::{
    mb::PictureState,
    slice::{SliceHeader, SliceType},
};

/// One 16×16 macroblock and the motion sampled at the queried 4×4 location.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AvcBlock {
    pub rect: BlockRect,
    pub address: u32,
    pub qp_y: i8,
    pub slice_qp_y: i8,
    pub mode: Prediction,
    pub motion: [Option<MotionVector>; 2],
    pub cabac: bool,
    pub cbp: Option<u8>,
    pub transform_8x8: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Macroblock {
    qp_y: i8,
    mode: Prediction,
    cbp: Option<u8>,
    transform_8x8: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Motion {
    indices: [i8; 2],
    vectors: [[i16; 2]; 2],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AvcBlockMap {
    crop: BlockRect,
    stride: usize,
    slice_qp_y: i8,
    cabac: bool,
    mbs: Box<[Macroblock]>,
    motion: Box<[Motion]>,
}

fn is_pcm(state: &PictureState, address: usize, cabac: bool) -> bool {
    if cabac {
        return state.mb_is_pcm[address];
    }
    // In the CAVLC decoder PCM sets TotalCoeff to 16 for context prediction
    // without decoding any transform coefficients. A regular QP 0 block with
    // all 16 coefficients set also sets has_nz_coeff.
    if !state.mb_is_intra[address] || state.mb_qp[address] != 0 {
        return false;
    }
    let stride = state.mb_w * 4;
    let start = address / state.mb_w * 4 * stride + address % state.mb_w * 4;
    (0..16).all(|i| {
        let j = start + i / 4 * stride + i % 4;
        state.nz_luma[j] == 16 && !state.deblock_info[j].has_nz_coeff
    })
}

impl Macroblock {
    fn capture(state: &PictureState, i: usize, cabac: bool) -> Self {
        let mode = if is_pcm(state, i, cabac) {
            Prediction::Pcm
        } else if state.mb_is_intra[i] {
            Prediction::Intra
        } else if state.mb_skip[i] {
            Prediction::Skip
        } else if state.mb_is_direct[i] {
            Prediction::Direct
        } else {
            Prediction::Inter
        };
        // The CAVLC decoder does not export the CBP or transform flag.
        let cbp = (cabac && mode != Prediction::Pcm).then_some(state.mb_cbp[i]);
        Self {
            qp_y: state.mb_qp[i] as i8,
            mode,
            cbp,
            transform_8x8: cbp
                .filter(|v| v & 15 != 0 || state.mb_is_i_nxn[i])
                .map(|_| state.mb_transform_8x8[i]),
        }
    }
}

impl AvcBlockMap {
    pub(super) fn capture(
        state: &PictureState,
        crop: BlockRect,
        sh: &SliceHeader,
        cabac: bool,
        pocs: [Vec<Option<i32>>; 2],
    ) -> Result<Self, &'static str> {
        let mbs = (0..state.mb_qp.len())
            .map(|i| Macroblock::capture(state, i, cabac))
            .collect::<Box<[_]>>();
        let mut motion = Vec::new();
        if sh.slice_type != SliceType::I {
            motion.reserve(state.mv_l0.len());
            for i in 0..state.mv_l0.len() {
                let indices = [state.ref_idx_l0[i], state.ref_idx_l1[i]];
                let targets = [state.ref_poc_l0[i], state.ref_poc_l1[i]];
                let addr = (i / (state.mb_w * 4) / 4) * state.mb_w + (i % (state.mb_w * 4)) / 4;
                if state.mb_is_intra[addr] != (indices == [-1; 2]) {
                    return Err("inconsistent AVC prediction mode");
                }
                for (list, &idx) in indices.iter().enumerate() {
                    if idx == -1 {
                        continue;
                    }
                    if targets[list].is_none()
                        || pocs[list].get(idx as usize) != Some(&targets[list])
                    {
                        return Err("AVC motion does not match the indexed reference");
                    }
                }
                motion.push(Motion {
                    indices,
                    vectors: [state.mv_l0[i], state.mv_l1[i]],
                });
            }
        }
        Ok(Self {
            crop,
            stride: state.mb_w,
            slice_qp_y: sh.slice_qp_y as i8,
            cabac,
            mbs,
            motion: motion.into_boxed_slice(),
        })
    }

    pub fn at(&self, x: u32, y: u32) -> Option<AvcBlock> {
        if x >= self.crop.width || y >= self.crop.height {
            return None;
        }
        let (x, y) = (x + self.crop.x, y + self.crop.y);
        let address = (y / 16) as usize * self.stride + (x / 16) as usize;
        let mb = &self.mbs[address];
        let left = x / 16 * 16;
        let top = y / 16 * 16;
        let x0 = left.saturating_sub(self.crop.x);
        let y0 = top.saturating_sub(self.crop.y);
        let rect = BlockRect {
            x: x0,
            y: y0,
            width: (left + 16 - self.crop.x).min(self.crop.width) - x0,
            height: (top + 16 - self.crop.y).min(self.crop.height) - y0,
        };
        let motion = self
            .motion
            .get((y / 4) as usize * self.stride * 4 + (x / 4) as usize);
        Some(AvcBlock {
            rect,
            address: address as u32,
            qp_y: mb.qp_y,
            slice_qp_y: self.slice_qp_y,
            mode: mb.mode,
            cabac: self.cabac,
            cbp: mb.cbp,
            transform_8x8: mb.transform_8x8,
            motion: std::array::from_fn(|list| {
                let m = motion?;
                let ref_idx = u8::try_from(m.indices[list]).ok()?;
                let [dx, dy] = m.vectors[list];
                Some(MotionVector { dx, dy, ref_idx })
            }),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cabac_intra_nxn_reports_transform_size_even_without_luma_coefficients() {
        let mut state = PictureState::new(1, 1, 24);
        state.mb_is_intra[0] = true;
        state.mb_is_i_nxn[0] = true;
        state.mb_cbp[0] = 0;
        for transform in [false, true] {
            state.mb_transform_8x8[0] = transform;
            let block = Macroblock::capture(&state, 0, true);
            assert_eq!(block.cbp, Some(0));
            assert_eq!(block.transform_8x8, Some(transform));
        }
        state.mb_is_i_nxn[0] = false;
        assert_eq!(Macroblock::capture(&state, 0, true).transform_8x8, None);
    }

    #[test]
    fn cavlc_pcm_is_distinct_from_qp_zero_with_coded_coefficients() {
        let mut state = PictureState::new(2, 2, 0);
        state.mb_is_intra[3] = true;
        for y in 4..8 {
            state.nz_luma[y * 8 + 4..y * 8 + 8].fill(16);
        }
        assert!(is_pcm(&state, 3, false));
        assert!(!is_pcm(&state, 3, true));
        state.deblock_info[63].has_nz_coeff = true;
        assert!(!is_pcm(&state, 3, false));
    }
}
