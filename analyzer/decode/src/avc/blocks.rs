//! One immutable picture in coded raster order. Only the rectangles returned
//! to a viewport are cropped. Slice membership never follows screen position.

use std::sync::Arc;

use analyzer_playback::model::{
    BlockRect, CoefficientSample, LumaResidual, MotionVector, PictureGeometry, Prediction,
    PredictionCell,
};
use codec_h264::decode::{Geometry, Macroblock, Mode, Motion, Rect, SliceInfo};

use crate::blocks::{motion_vector, visible_square};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AvcBlock {
    pub rect: BlockRect,
    pub cell: BlockRect,
    pub address: u32,
    pub slice_index: usize,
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
pub struct AvcBlockMap {
    geometry: PictureGeometry,
    chroma: Option<(u8, u8)>,
    mbs: Arc<[Macroblock]>,
    slices: Arc<[SliceInfo]>,
}

pub(super) fn rect(r: Rect) -> BlockRect {
    BlockRect {
        x: r.x,
        y: r.y,
        width: r.width,
        height: r.height,
    }
}

pub(super) fn geometry(g: Geometry) -> PictureGeometry {
    PictureGeometry {
        crop: rect(g.crop),
        coded_width: g.width,
        coded_height: g.height,
    }
}

pub(super) fn vector(m: Motion) -> MotionVector {
    motion_vector(m.index, m.vector)
}

fn sample(mb: &Macroblock, i: usize, chroma: Option<(u8, u8)>) -> Option<CoefficientSample> {
    let c = chroma.map_or(0, |(sx, sy)| ((i / 4) >> sy) * (4 >> sx) + ((i % 4) >> sx));
    let luma = match mb.mode {
        Mode::Skip | Mode::Pcm => return None,
        Mode::Intra16(_) => LumaResidual::GroupedDc {
            ac_nonzero: mb.luma[i],
            dc_coded: mb.dc[0] != 0,
        },
        _ if mb.transform_8x8 == Some(true) => {
            // CAVLC distributes this transform's coefficients over four
            // interleaved lists, none of which is a spatial 4×4 block.
            let first = i & !5;
            let coded = [0, 1, 4, 5].iter().any(|d| mb.luma[first + d] != 0);
            LumaResidual::Coded8x8 { coded }
        }
        Mode::Inter | Mode::Direct if mb.pattern & 15 == 0 => LumaResidual::Uncoded,
        _ => LumaResidual::Nonzero4x4 {
            nonzero: mb.luma[i],
        },
    };
    Some(CoefficientSample {
        intra_mode: (mb.mode == Mode::IntraNxN).then_some(mb.intra_modes[i]),
        luma: Some(luma),
        chroma_intra_mode: mb.chroma_mode,
        chroma_qp: [mb.qp[1], mb.qp[2]],
        chroma_ac: mb.chroma_ac.map(|ac| ac[c]),
        chroma_dc: chroma.is_some().then_some([mb.dc[1] != 0, mb.dc[2] != 0]),
    })
}

impl AvcBlockMap {
    pub(super) fn new(g: Geometry, mbs: Vec<Macroblock>, slices: Vec<SliceInfo>) -> Self {
        Self {
            geometry: geometry(g),
            chroma: g.chroma.subsampling(),
            mbs: mbs.into(),
            slices: slices.into(),
        }
    }

    pub(crate) fn picture_geometry(&self) -> PictureGeometry {
        self.geometry
    }

    fn lookup(&self, x: u32, y: u32) -> Option<(PredictionCell, usize, usize)> {
        let crop = self.geometry.crop;
        if x >= crop.width || y >= crop.height {
            return None;
        }
        let (x, y) = (x + crop.x, y + crop.y);
        let address = (y / 16 * (self.geometry.coded_width / 16) + x / 16) as usize;
        let i = ((y / 4 % 4) * 4 + x / 4 % 4) as usize;
        let mb = &self.mbs[address];
        let mode = match mb.mode {
            Mode::IntraNxN | Mode::Intra16(_) => Prediction::Intra,
            Mode::Inter if mb.cells[i].direct => Prediction::Direct,
            Mode::Inter => Prediction::Inter,
            Mode::Skip => Prediction::Skip,
            Mode::Direct => Prediction::Direct,
            Mode::Pcm => Prediction::Pcm,
        };
        let prediction = PredictionCell {
            cell: visible_square(crop, x, y, 4),
            slice_index: mb.slice_index as usize,
            mode,
            motion: mb.cells[i].motion.map(|m| m.map(vector)),
        };
        Some((prediction, address, i))
    }

    pub(crate) fn prediction_at(&self, x: u32, y: u32) -> Option<PredictionCell> {
        Some(self.lookup(x, y)?.0)
    }

    pub fn at(&self, x: u32, y: u32) -> Option<AvcBlock> {
        let (prediction, address, i) = self.lookup(x, y)?;
        let crop = self.geometry.crop;
        let mb = &self.mbs[address];
        let slice = &self.slices[prediction.slice_index];
        // This is the effective transform size. Presence of the coded flag
        // itself is retained independently in the codec and Wire Inspect.
        let transform_8x8 = (mb.mode == Mode::IntraNxN
            || (!mb.mode.intra() && mb.pattern & 15 != 0))
            .then_some(mb.transform_8x8.unwrap_or(false));
        Some(AvcBlock {
            rect: visible_square(crop, x + crop.x, y + crop.y, 16),
            cell: prediction.cell,
            sample: sample(mb, i, self.chroma),
            address: address as u32,
            slice_index: prediction.slice_index,
            qp_y: mb.qp[0],
            slice_qp_y: slice.initial_qp,
            mode: prediction.mode,
            cabac: slice.cabac,
            cbp: (mb.mode != Mode::Pcm).then_some(mb.pattern),
            transform_8x8,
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
            slice_index: b.slice_index,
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
    use codec_h264::{
        decode::{Cell, Filter},
        slice::SliceType,
        sps::chroma_format_idc::ChromaFormatIdc,
    };

    fn macroblock(mode: Mode) -> Macroblock {
        Macroblock {
            slice_index: 0,
            mode,
            mb_type: None,
            sub_mb_type: None,
            qp: [24, 22, 25],
            pattern: 0x2f,
            transform_8x8: None,
            intra_modes: [2; 16],
            chroma_mode: None,
            luma: std::array::from_fn(|i| i as u8),
            chroma_ac: [[1, 2, 3, 4, 5, 6, 7, 8], [8, 7, 6, 5, 4, 3, 2, 1]],
            dc: [0, 1, 0],
            cells: [Cell::default(); 16],
        }
    }

    fn map(mb: Macroblock, cabac: bool) -> AvcBlockMap {
        let picture = Geometry {
            width: 16,
            height: 16,
            bit_depth: 8,
            chroma: ChromaFormatIdc::Chroma420,
            crop: Rect {
                x: 2,
                y: 2,
                width: 12,
                height: 12,
            },
        };
        let slice = SliceInfo {
            kind: SliceType::I,
            cabac,
            first_mb: 0,
            macroblocks: 1,
            initial_qp: 24,
            nonzero_cabac_alignment: false,
            filter: Filter {
                disable_idc: 0,
                alpha_c0: 0,
                beta: 0,
            },
        };
        AvcBlockMap::new(picture, vec![mb], vec![slice])
    }

    #[test]
    fn cropped_luma_and_chroma_use_their_own_coded_grids() {
        let map = map(macroblock(Mode::IntraNxN), true);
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
        for (x, y) in [(12, 11), (11, 12), (u32::MAX, u32::MAX)] {
            assert_eq!(map.at(x, y), None);
            assert_eq!(map.prediction_at(x, y), None);
        }
        crate::blocks::assert_prediction_grid(&map, 12, 12);
    }

    #[test]
    fn all_dc_intra_is_not_ambiguous_and_an_empty_residual_does_not_erase_the_transform() {
        for cabac in [false, true] {
            for size in [false, true] {
                let mut mb = macroblock(Mode::IntraNxN);
                mb.pattern = 0;
                mb.transform_8x8 = Some(size);
                mb.luma.fill(0);
                let block = map(mb, cabac).at(0, 0).unwrap();
                assert_eq!(block.cbp, Some(0));
                assert_eq!(block.transform_8x8, Some(size));
                assert_eq!(block.sample.unwrap().intra_mode, Some(2));
            }
        }
    }

    #[test]
    fn an_interleaved_cavlc_coefficient_belongs_to_the_entire_eight_by_eight() {
        let mut mb = macroblock(Mode::IntraNxN);
        mb.transform_8x8 = Some(true);
        mb.luma.fill(0);
        mb.luma[5] = 1;
        let picture = map(mb, false);
        for x in 0..12 {
            for y in 0..12 {
                let s = picture.at(x, y).unwrap().sample.unwrap();
                assert_eq!(
                    s.luma,
                    Some(LumaResidual::Coded8x8 {
                        coded: x < 6 && y < 6
                    })
                );
                assert_eq!(s.chroma_dc, Some([true, false]));
            }
        }
    }

    #[test]
    fn chroma_ac_uses_the_component_row_of_the_selected_luma_cell() {
        let mb = macroblock(Mode::Inter);
        assert_eq!(sample(&mb, 15, Some((1, 0))).unwrap().chroma_ac, [8, 1]);
        assert_eq!(sample(&mb, 15, Some((1, 1))).unwrap().chroma_ac, [4, 5]);
    }

    #[test]
    fn direct_residual_and_qp_zero_coefficients_cannot_turn_into_skip_or_pcm() {
        let mut mb = macroblock(Mode::Direct);
        mb.pattern = 0;
        assert_eq!(
            sample(&mb, 1, Some((1, 1))).unwrap().luma,
            Some(LumaResidual::Uncoded)
        );
        mb.pattern = 1;
        assert_eq!(
            sample(&mb, 1, Some((1, 1))).unwrap().luma,
            Some(LumaResidual::Nonzero4x4 { nonzero: 1 })
        );
        mb.transform_8x8 = Some(true);
        assert_eq!(
            sample(&mb, 1, Some((1, 1))).unwrap().luma,
            Some(LumaResidual::Coded8x8 { coded: true })
        );
        mb.mode = Mode::IntraNxN;
        mb.qp = [0; 3];
        mb.luma.fill(16);
        assert_eq!(
            map(mb.clone(), false).at(0, 0).unwrap().mode,
            Prediction::Intra
        );
        for mode in [Mode::Pcm, Mode::Skip] {
            mb.mode = mode;
            assert_eq!(sample(&mb, 1, Some((1, 1))), None);
        }
    }
}
