//! Project the native 4×4 map onto visible luma coordinates. The map owns
//! no decoder state or reference planes.

use std::sync::Arc;

use analyzer_core::model::{BlockRect, MotionVector, PictureGeometry, Prediction, PredictionCell};
use analyzer_playback::model::{BoundaryStrengths, LoopFilters, SampleAdaptiveOffset};
use codec_hevc::decode::{BlockMap, Cell, Ctu, Mode, Motion, Rect, Sao};

use crate::{
    blocks::{motion_vector, visible_square},
    prediction::rect,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HevcBlock {
    pub ctu: BlockRect,
    pub cu: BlockRect,
    pub cell: BlockRect,
    pub ctu_size: u32,
    pub cu_size: u32,
    pub ctu_address: u32,
    pub tile_id: u32,
    /// Zero-based VCL segment ordinal, including dependent segments.
    pub slice_index: usize,
    pub qp_y: i8,
    pub slice_qp_y: i8,
    pub mode: Prediction,
    pub intra_mode: Option<u8>,
    /// No transform is defined for a PCM sample.
    pub luma_cbf: Option<bool>,
    pub filters: LoopFilters,
    pub motion: [Option<MotionVector>; 2],
}

pub(super) fn area(r: Rect) -> BlockRect {
    rect(r.x, r.y, r.width, r.height)
}

pub(super) fn geometry(width: usize, height: usize, crop: Rect) -> PictureGeometry {
    PictureGeometry {
        coded_width: width as u32,
        coded_height: height as u32,
        crop: area(crop),
    }
}

pub(super) fn vector(m: Motion) -> MotionVector {
    motion_vector(m.index, m.mv)
}

fn prediction(crop: BlockRect, x: u32, y: u32, ctu: &Ctu, cell: &Cell) -> PredictionCell {
    PredictionCell {
        rows: Default::default(),
        cell: visible_square(crop, x, y, 4),
        slice_index: ctu.segment,
        mode: match cell.mode {
            Mode::Intra(_) => Prediction::Intra,
            Mode::Inter => Prediction::Inter,
            Mode::Pcm => Prediction::Pcm,
            Mode::Palette => Prediction::Palette,
            Mode::Skip => Prediction::Skip,
        },
        motion: cell.motion.map(|m| m.map(vector)),
    }
}

fn filters(ctu: &Ctu, cell: &Cell) -> LoopFilters {
    LoopFilters {
        bypass: cell.bypass,
        deblock: ctu
            .deblock
            .map(|[beta_offset_div2, tc_offset_div2]| BoundaryStrengths {
                left_bs: cell.strength[0],
                top_bs: cell.strength[1],
                beta_offset_div2,
                tc_offset_div2,
            }),
        sao: ctu.sao.map(|s| match s {
            Sao::Off => SampleAdaptiveOffset::Off,
            Sao::Band { start, offsets } => SampleAdaptiveOffset::Band { start, offsets },
            Sao::Edge { class, offsets } => SampleAdaptiveOffset::Edge { class, offsets },
        }),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HevcBlockMap(Arc<BlockMap>);

impl HevcBlockMap {
    pub(super) fn new(map: BlockMap) -> Self {
        Self(Arc::new(map))
    }

    pub(crate) fn picture_geometry(&self) -> PictureGeometry {
        geometry(self.0.width, self.0.height, self.0.crop)
    }

    pub fn width(&self) -> u32 {
        self.0.crop.width as u32
    }
    pub fn height(&self) -> u32 {
        self.0.crop.height as u32
    }

    fn lookup(&self, x: u32, y: u32) -> Option<(u32, u32, &Ctu, &Cell)> {
        if x >= self.width() || y >= self.height() {
            return None;
        }
        let x = x + self.0.crop.x as u32;
        let y = y + self.0.crop.y as u32;
        let (ctu, cell) = self.0.at(x as usize, y as usize)?;
        Some((x, y, ctu, cell))
    }

    pub(crate) fn prediction_at(&self, x: u32, y: u32) -> Option<PredictionCell> {
        let (x, y, ctu, cell) = self.lookup(x, y)?;
        Some(prediction(area(self.0.crop), x, y, ctu, cell))
    }

    pub fn at(&self, x: u32, y: u32) -> Option<HevcBlock> {
        let (x, y, ctu, cell) = self.lookup(x, y)?;
        let crop = area(self.0.crop);
        let p = prediction(crop, x, y, ctu, cell);
        let ctu_size = 1 << self.0.ctb_log2;
        let cu_size = 1 << cell.cu_log2;
        Some(HevcBlock {
            ctu: visible_square(crop, x, y, ctu_size),
            cu: visible_square(crop, x, y, cu_size),
            cell: p.cell,
            ctu_size,
            cu_size,
            ctu_address: self.0.address(x as usize, y as usize) as u32,
            tile_id: u32::from(ctu.tile),
            slice_index: p.slice_index,
            qp_y: cell.qp,
            slice_qp_y: ctu.slice_qp,
            mode: p.mode,
            intra_mode: match cell.mode {
                Mode::Intra(mode) => Some(mode),
                _ => None,
            },
            luma_cbf: (!matches!(cell.mode, Mode::Pcm | Mode::Palette)).then_some(cell.cbf),
            filters: filters(ctu, cell),
            motion: p.motion,
        })
    }
}

impl analyzer_playback::MotionGrid for HevcBlockMap {
    fn sampling(&self) -> analyzer_playback::GridSampling {
        analyzer_playback::GridSampling {
            unit_step: const { std::num::NonZeroU32::new(8).unwrap() },
            subdivides: true,
        }
    }

    fn prediction_at(&self, x: u32, y: u32) -> Option<PredictionCell> {
        self.prediction_at(x, y)
    }

    fn at(&self, x: u32, y: u32) -> Option<analyzer_playback::model::VideoBlock> {
        use analyzer_playback::model::{
            BlockEvidence, IntraDirection, IntraDirection::*, IntraModes, VideoBlock,
        };
        let b = self.at(x, y)?;
        const DIRECTIONS: [IntraDirection; 35] = {
            let mut modes = [Angular; 35];
            modes[0] = Planar;
            modes[1] = Dc;
            modes[10] = Horizontal;
            modes[26] = Vertical;
            modes
        };
        let evidence = BlockEvidence {
            grid_label: "CTU",
            unit_label: Some("CU"),
            tile: Some(b.tile_id),
            intra_mode: b.intra_mode,
            modes: IntraModes {
                luma: &DIRECTIONS,
                ..Default::default()
            },
            luma_coded: b.luma_cbf,
            filters: Some(b.filters),
            ..Default::default()
        };
        Some(VideoBlock {
            grid: b.ctu,
            grid_size: b.ctu_size,
            address: b.ctu_address,
            unit: b.cu,
            unit_size: b.cu_size,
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
