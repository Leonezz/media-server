//! Compact AVC macroblock data and motion at 4×4 sample resolution.
//! Lookup maps visible coordinates back to the original cropped picture.

use analyzer_playback::model::{
    BlockRect, CoefficientSample, LumaResidual, MotionVector, PictureGeometry, Prediction,
    PredictionCell,
};
use h264r_common::{params::Pps, tables::scan::chroma_qp};
use h264r_decoder::{
    mb::PictureState,
    slice::{SliceHeader, SliceType},
};

use crate::blocks::{motion_vector, visible_square};

/// One 16×16 macroblock and the motion sampled at the queried 4×4 location.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AvcBlock {
    pub rect: BlockRect,
    pub cell: BlockRect,
    pub address: u32,
    pub qp_y: i8,
    pub slice_qp_y: i8,
    pub mode: Prediction,
    pub motion: [Option<MotionVector>; 2],
    pub cabac: bool,
    pub cbp: Option<u8>,
    pub transform_8x8: Option<bool>,
    pub sample: Option<CoefficientSample>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Macroblock {
    qp_y: i8,
    mode: Prediction,
    cbp: Option<u8>,
    transform_8x8: Option<bool>,
    intra_nxn: bool,
    luma_dc: bool,
    chroma_mode: u8,
    chroma_dc: [bool; 2],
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
    chroma_qp_offsets: [i8; 2],
    allow_8x8: bool,
    // Keep the decoder's byte arrays on their native 4×4 grids. One chroma
    // entry covers a 2×2 group of luma cells in the supported I420 layout.
    intra_modes: Box<[u8]>,
    nz_luma: Box<[u8]>,
    nz_chroma: [Box<[u8]>; 2],
}

fn luma_indices(state: &PictureState, address: usize) -> impl Iterator<Item = usize> {
    let stride = state.mb_w * 4;
    let start = address / state.mb_w * 4 * stride + address % state.mb_w * 4;
    (0..16).map(move |i| start + i / 4 * stride + i % 4)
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
    luma_indices(state, address)
        .all(|j| state.nz_luma[j] == 16 && !state.deblock_info[j].has_nz_coeff)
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
        // CAVLC writes modes only for I_NxN. An all-DC grid cannot be
        // distinguished from the untouched I16 defaults.
        let intra_nxn = mode == Prediction::Intra
            && if cabac {
                state.mb_is_i_nxn[i]
            } else {
                luma_indices(state, i).any(|j| state.intra_4x4_mode[j] != 2)
            };
        Self {
            qp_y: state.mb_qp[i] as i8,
            mode,
            cbp,
            transform_8x8: cbp
                .filter(|v| v & 15 != 0 || state.mb_is_i_nxn[i])
                .map(|_| state.mb_transform_8x8[i]),
            intra_nxn,
            luma_dc: state.cbf_luma_dc[i],
            chroma_mode: state.intra_chroma_mode[i],
            chroma_dc: [state.cbf_cb_dc[i], state.cbf_cr_dc[i]],
        }
    }

    fn luma(&self, nz: u8, allow_8x8: bool) -> Option<LumaResidual> {
        if matches!(self.mode, Prediction::Skip | Prediction::Pcm) {
            return None;
        }
        if self.mode == Prediction::Intra && !self.intra_nxn {
            return self.cbp.map(|_| LumaResidual::GroupedDc {
                ac_nonzero: nz,
                dc_coded: self.luma_dc,
            });
        }
        if self.transform_8x8 == Some(true) {
            // CABAC duplicates a single presence flag across four cells.
            return Some(LumaResidual::Coded8x8 { coded: nz != 0 });
        }
        if self.cbp.is_some() && self.transform_8x8.is_none() {
            return Some(LumaResidual::Uncoded);
        }
        // With CAVLC and 8×8 enabled, the four counts may describe
        // interleaved scans rather than spatial 4×4 blocks.
        (self.cbp.is_some() || !allow_8x8).then_some(LumaResidual::Nonzero4x4 { nonzero: nz })
    }
}

impl AvcBlockMap {
    fn valid_crop(mb_w: usize, mb_h: usize, crop: BlockRect) -> bool {
        let fits = |blocks: usize, start: u32, extent: u32| {
            let coded = u32::try_from(blocks).ok().and_then(|n| n.checked_mul(16));
            extent > 0
                && start
                    .checked_add(extent)
                    .zip(coded)
                    .is_some_and(|(end, limit)| end <= limit)
        };
        fits(mb_w, crop.x, crop.width) && fits(mb_h, crop.y, crop.height)
    }

    pub(super) fn capture(
        state: &mut PictureState,
        crop: BlockRect,
        sh: &SliceHeader,
        pps: &Pps,
        pocs: [Vec<Option<i32>>; 2],
    ) -> Result<Self, &'static str> {
        if !Self::valid_crop(state.mb_w, state.mb_h, crop)
            || state.mb_w.checked_mul(state.mb_h) != Some(state.mb_qp.len())
        {
            return Err("Invalid AVC macroblock grid or crop");
        }
        let cabac = pps.entropy_coding_mode_flag;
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
            chroma_qp_offsets: [
                pps.chroma_qp_index_offset,
                pps.second_chroma_qp_index_offset,
            ],
            allow_8x8: pps.transform_8x8_mode_flag,
            // Reconstruction and pixel verification are complete. Only the
            // reference vectors are still needed by the DPB.
            intra_modes: std::mem::take(&mut state.intra_4x4_mode).into_boxed_slice(),
            nz_luma: std::mem::take(&mut state.nz_luma).into_boxed_slice(),
            nz_chroma: [&mut state.nz_cb, &mut state.nz_cr]
                .map(|plane| std::mem::take(plane).into_boxed_slice()),
        })
    }

    pub(crate) fn picture_geometry(&self) -> PictureGeometry {
        // Capture requires full coverage of the progressive macroblock grid.
        PictureGeometry {
            crop: self.crop,
            coded_width: self.stride as u32 * 16,
            coded_height: (self.mbs.len() / self.stride) as u32 * 16,
        }
    }

    // Return the macroblock and 4×4 indices too, for the full probe.
    fn lookup(&self, x: u32, y: u32) -> Option<(PredictionCell, usize, usize)> {
        if x >= self.crop.width || y >= self.crop.height {
            return None;
        }
        let (x, y) = (x + self.crop.x, y + self.crop.y);
        let address = (y / 16) as usize * self.stride + (x / 16) as usize;
        let i = (y / 4) as usize * self.stride * 4 + (x / 4) as usize;
        let prediction = PredictionCell {
            cell: visible_square(self.crop, x, y, 4),
            slice_index: 0,
            mode: self.mbs[address].mode,
            motion: self.motion.get(i).map_or([None; 2], |m| {
                std::array::from_fn(|list| {
                    let index = u8::try_from(m.indices[list]).ok()?;
                    Some(motion_vector(index, m.vectors[list]))
                })
            }),
        };
        Some((prediction, address, i))
    }

    pub(crate) fn prediction_at(&self, x: u32, y: u32) -> Option<PredictionCell> {
        Some(self.lookup(x, y)?.0)
    }

    pub fn at(&self, x: u32, y: u32) -> Option<AvcBlock> {
        let (prediction, address, i) = self.lookup(x, y)?;
        let (x, y) = (x + self.crop.x, y + self.crop.y);
        let mb = &self.mbs[address];
        let sample = (!matches!(mb.mode, Prediction::Pcm | Prediction::Skip)).then(|| {
            let c = (y / 8) as usize * self.stride * 2 + (x / 8) as usize;
            CoefficientSample {
                intra_mode: mb.intra_nxn.then_some(self.intra_modes[i]),
                luma: mb.luma(self.nz_luma[i], self.allow_8x8),
                chroma_intra_mode: (self.cabac && mb.mode == Prediction::Intra)
                    .then_some(mb.chroma_mode),
                chroma_qp: self
                    .chroma_qp_offsets
                    .map(|offset| chroma_qp(mb.qp_y as u8, offset)),
                chroma_ac: self.nz_chroma.each_ref().map(|plane| plane[c]),
                chroma_dc: self.cabac.then_some(mb.chroma_dc),
            }
        });
        Some(AvcBlock {
            rect: visible_square(self.crop, x, y, 16),
            cell: prediction.cell,
            sample,
            address: address as u32,
            qp_y: mb.qp_y,
            slice_qp_y: self.slice_qp_y,
            mode: mb.mode,
            cabac: self.cabac,
            cbp: mb.cbp,
            transform_8x8: mb.transform_8x8,
            motion: prediction.motion,
        })
    }
}

impl analyzer_playback::MotionGrid for AvcBlockMap {
    fn sampling(&self) -> analyzer_playback::GridSampling {
        analyzer_playback::GridSampling {
            unit_step: const { std::num::NonZeroU32::new(16).unwrap() },
            subdivides: false,
        }
    }

    fn prediction_at(&self, x: u32, y: u32) -> Option<PredictionCell> {
        self.prediction_at(x, y)
    }

    fn at(&self, x: u32, y: u32) -> Option<analyzer_playback::model::VideoBlock> {
        use analyzer_playback::model::{BlockEvidence, IntraDirection::*, IntraModes, VideoBlock};
        let b = self.at(x, y)?;
        let modes = IntraModes {
            luma: &[
                Vertical,
                Horizontal,
                Dc,
                DownLeft,
                DownRight,
                VerticalRight,
                HorizontalDown,
                VerticalLeft,
                HorizontalUp,
            ],
            alternate: Some((16, &[Vertical, Horizontal, Dc, Plane])),
            chroma: &[Dc, Horizontal, Vertical, Plane],
        };
        let evidence = BlockEvidence {
            grid_label: "MB",
            entropy: Some(if b.cabac { "CABAC" } else { "CAVLC" }),
            transform_size: b.transform_8x8.map(|large| if large { 8 } else { 4 }),
            pattern: b.cbp.map(|raw| analyzer_playback::model::CodedGroups {
                raw,
                luma: raw & 15,
                chroma: raw >> 4,
            }),
            intra_mode: b.sample.and_then(|sample| sample.intra_mode),
            modes,
            sample: b.sample,
            ..Default::default()
        };
        Some(VideoBlock {
            grid: b.rect,
            grid_size: 16,
            address: b.address,
            unit: b.rect,
            unit_size: 16,
            cell: b.cell,
            slice_index: 0,
            qp_y: b.qp_y,
            slice_qp_y: b.slice_qp_y,
            mode: b.mode,
            motion: b.motion,
            evidence,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn capture_requires_a_nonempty_crop_inside_the_macroblock_grid() {
        let crop = BlockRect {
            x: 2,
            y: 2,
            width: 30,
            height: 14,
        };
        assert!(AvcBlockMap::valid_crop(2, 1, crop));
        for (w, h) in [(0, 1), (2, 0), (1, 1), (usize::MAX, 1)] {
            assert!(!AvcBlockMap::valid_crop(w, h, crop));
        }
        for invalid in [
            BlockRect { width: 0, ..crop },
            BlockRect { height: 0, ..crop },
            BlockRect {
                x: u32::MAX,
                ..crop
            },
            BlockRect { y: 3, ..crop },
        ] {
            assert!(!AvcBlockMap::valid_crop(2, 1, invalid));
        }
    }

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
    fn cropped_luma_and_chroma_use_their_own_coded_grids() {
        let mut state = PictureState::new(1, 1, 24);
        state.mb_is_intra[0] = true;
        state.mb_is_i_nxn[0] = true;
        state.mb_cbp[0] = 0x2f;
        let map = AvcBlockMap {
            crop: BlockRect {
                x: 2,
                y: 2,
                width: 12,
                height: 12,
            },
            stride: 1,
            slice_qp_y: 24,
            cabac: true,
            mbs: Box::new([Macroblock::capture(&state, 0, true)]),
            motion: Box::new([]),
            chroma_qp_offsets: [-2, 1],
            allow_8x8: false,
            intra_modes: state.intra_4x4_mode.into_boxed_slice(),
            nz_luma: (0..16).collect(),
            nz_chroma: [Box::new([1, 2, 3, 4]), Box::new([8, 7, 6, 5])],
        };
        let first = map.at(0, 0).unwrap();
        assert_eq!((first.cell.width, first.cell.height), (2, 2));
        let sample = |x, y| map.at(x, y).unwrap().sample.unwrap();
        assert_eq!(sample(0, 0).chroma_qp, [22, 25]);
        assert_eq!(sample(0, 0).chroma_ac, [1, 8]);
        assert_eq!(
            sample(5, 5).luma,
            Some(LumaResidual::Nonzero4x4 { nonzero: 5 })
        );
        assert_eq!(sample(5, 5).chroma_ac, [1, 8]);
        assert_eq!(sample(6, 5).chroma_ac, [2, 7]);
        assert_eq!(sample(5, 6).chroma_ac, [3, 6]);
        assert_eq!(sample(6, 6).chroma_ac, [4, 5]);
        assert_eq!(
            sample(11, 11).luma,
            Some(LumaResidual::Nonzero4x4 { nonzero: 15 })
        );
        crate::blocks::assert_prediction_grid(&map, 12, 12);
    }

    #[test]
    fn cavlc_leaves_ambiguous_intra_modes_and_interleaved_counts_unavailable() {
        let mut state = PictureState::new(2, 2, 24);
        state.mb_is_intra[1] = true;
        state.intra_4x4_mode[3] = 0; // Different macroblock
        let ambiguous = Macroblock::capture(&state, 1, false);
        assert!(!ambiguous.intra_nxn);
        assert_eq!(ambiguous.luma(7, false), None);
        state.intra_4x4_mode[3 * 8 + 7] = 5;
        let nxn = Macroblock::capture(&state, 1, false);
        assert!(nxn.intra_nxn);
        assert_eq!(
            nxn.luma(7, false),
            Some(LumaResidual::Nonzero4x4 { nonzero: 7 })
        );
        assert_eq!(nxn.luma(7, true), None);
    }

    #[test]
    fn cabac_direct_can_carry_residual_while_pcm_and_skip_have_no_counts() {
        let mut state = PictureState::new(1, 1, 24);
        state.mb_is_direct[0] = true;
        let probe = |state: &PictureState| Macroblock::capture(state, 0, true).luma(1, true);
        assert_eq!(probe(&state), Some(LumaResidual::Uncoded));
        state.mb_cbp[0] = 1;
        assert_eq!(probe(&state), Some(LumaResidual::Nonzero4x4 { nonzero: 1 }));
        state.mb_transform_8x8[0] = true;
        assert_eq!(probe(&state), Some(LumaResidual::Coded8x8 { coded: true }));
        state.mb_skip[0] = true;
        assert_eq!(probe(&state), None);
        state.mb_is_pcm[0] = true;
        assert_eq!(probe(&state), None);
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
