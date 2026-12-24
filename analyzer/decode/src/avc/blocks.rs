//! One immutable picture in coded raster order. Only the rectangles returned
//! to a viewport are cropped. Slice membership never follows screen position.

use std::sync::Arc;

use analyzer_playback::model::{
    BlockRect, ChromaSample, CoefficientSample, ComponentResidual, FieldReference, MotionVector,
    PictureGeometry, Prediction, PredictionCell, SampleRows,
};
use analyzer_playback::{
    BlockMap, BlockProbe, CodingRegion, MotionGrid, reconstruction::Component,
};
use codec_h264::decode::{Geometry, Macroblock, Mode, Motion, Rect, Rows, SliceInfo};

use crate::blocks::visible_square;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AvcBlock {
    pub rows: SampleRows,
    pub rect: BlockRect,
    pub cell: BlockRect,
    pub address: u32,
    pub slice_index: usize,
    pub slice_group: Option<u8>,
    pub colour_plane: Option<Component>,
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
    geometry: Geometry,
    fields: bool,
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

pub(super) fn sampling(rows: Rows) -> SampleRows {
    match rows {
        Rows::Frame => SampleRows::Frame,
        Rows::Top => SampleRows::TopField,
        Rows::Bottom => SampleRows::BottomField,
    }
}

pub(super) fn vector(rows: Rows, m: Motion) -> MotionVector {
    MotionVector {
        ref_idx: m.index,
        dx: m.vector[0],
        dy: m.vector[1],
        field: rows.field().then(|| FieldReference {
            slot: m.slot(rows),
            source: sampling(rows),
            target: sampling(m.target(rows)),
        }),
    }
}

fn sample(mb: &Macroblock, i: usize, chroma: Option<(u8, u8)>) -> Option<CoefficientSample> {
    if matches!(mb.mode, Mode::Skip | Mode::Pcm) {
        return None;
    }
    let grouped = |plane: usize, cell: usize| ComponentResidual::GroupedDc {
        ac_nonzero: mb.nonzero[plane][cell],
        dc_coded: mb.dc[plane] != 0,
    };
    let full = |plane: usize| match mb.mode {
        Mode::Intra16(_) => grouped(plane, i),
        _ if mb.transform_8x8 == Some(true) => {
            // A CAVLC 8×8 transform has four interleaved coefficient lists.
            // Only their combined activity is meaningful at a spatial point.
            let first = i & !5;
            let coded = [0, 1, 4, 5]
                .iter()
                .any(|d| mb.nonzero[plane][first + d] != 0);
            ComponentResidual::Coded8x8 { coded }
        }
        Mode::Inter | Mode::Direct if mb.pattern & 15 == 0 => ComponentResidual::Uncoded,
        _ => ComponentResidual::Nonzero4x4 {
            nonzero: mb.nonzero[plane][i],
        },
    };
    Some(CoefficientSample {
        intra_mode: (mb.mode == Mode::IntraNxN).then_some(mb.intra_modes[i]),
        luma: Some(full(0)),
        chroma: chroma.map(|(sx, sy)| {
            let cell = ((i / 4) >> sy) * (4 >> sx) + ((i % 4) >> sx);
            ChromaSample {
                intra_mode: mb.chroma_mode,
                qp: [mb.qp[1], mb.qp[2]],
                residual: [1, 2].map(|plane| {
                    if (sx, sy) == (0, 0) {
                        full(plane)
                    } else {
                        grouped(plane, cell)
                    }
                }),
            }
        }),
    })
}

/// Display overlays retain the first component as their default. A
/// component-specific query must go back to that component's own grid.
#[derive(Debug, PartialEq, Eq)]
struct Independent([BlockMap; 3]);

impl BlockProbe for Independent {
    fn picture_geometry(&self) -> PictureGeometry {
        self.0[0].picture_geometry()
    }

    fn region_at(&self, x: u32, y: u32) -> Option<CodingRegion> {
        self.0[0].region_at(x, y)
    }

    fn motion_grid(&self) -> Option<&dyn MotionGrid> {
        self.0[0].motion_grid()
    }

    fn independent_planes(&self) -> Option<&[BlockMap; 3]> {
        Some(&self.0)
    }

    fn same_map(&self, other: &dyn BlockProbe) -> bool {
        (other as &dyn std::any::Any).downcast_ref::<Self>() == Some(self)
    }
}

pub(super) fn indexed(
    session: &analyzer_core::AnalysisSession,
    frame: analyzer_core::FrameId,
    geometry: Geometry,
    observations: Vec<codec_h264::decode::Observation>,
    slices: Vec<SliceInfo>,
) -> Result<Option<BlockMap>, crate::errors::VideoIssue> {
    if observations.is_empty() {
        return Ok(None);
    }
    let slices: Arc<[SliceInfo]> = slices.into();
    let grid = |mbs| {
        let map = AvcBlockMap::new(geometry, mbs, Arc::clone(&slices));
        let bounds = map.picture_geometry();
        crate::blocks::indexed(map, bounds, session, frame)
    };
    let independent = observations.len() == 3;
    let mut observations = observations.into_iter();
    if independent {
        let mut next = |id| {
            observations
                .next()
                .filter(|o| o.colour_plane_id == Some(id))
                .and_then(|o| o.blocks)
                .map(grid)
                .ok_or("Missing independent AVC block map")
        };
        Ok(Some(BlockMap::new(Independent([
            next(0)?,
            next(1)?,
            next(2)?,
        ]))))
    } else {
        Ok(observations.next().and_then(|o| o.blocks).map(grid))
    }
}

impl AvcBlockMap {
    pub(super) fn new(g: Geometry, mbs: Vec<Macroblock>, slices: Arc<[SliceInfo]>) -> Self {
        Self {
            geometry: g,
            fields: mbs.iter().any(|mb| mb.field_coded),
            mbs: mbs.into(),
            slices,
        }
    }

    pub(crate) fn picture_geometry(&self) -> PictureGeometry {
        geometry(self.geometry)
    }

    fn lookup(&self, x: u32, y: u32) -> Option<(PredictionCell, &Macroblock, usize)> {
        let crop = self.picture_geometry().crop;
        if x >= crop.width || y >= crop.height {
            return None;
        }
        let (x, y) = (x + crop.x, y + crop.y);
        let mb = self.geometry.macroblock_at(&self.mbs, (x, y))?;
        let rows = sampling(mb.rows());
        let y = rows.grid_row(y);
        let i = ((y / 4 % 4) * 4 + x / 4 % 4) as usize;
        let mode = match mb.mode {
            Mode::IntraNxN | Mode::Intra16(_) => Prediction::Intra,
            Mode::Inter if mb.cells[i].direct => Prediction::Direct,
            Mode::Inter => Prediction::Inter,
            Mode::Skip => Prediction::Skip,
            Mode::Direct => Prediction::Direct,
            Mode::Pcm => Prediction::Pcm,
        };
        let prediction = PredictionCell {
            rows,
            cell: rows.display_rect(visible_square(rows.grid_window(crop), x, y, 4))?,
            slice_index: mb.slice_index as usize,
            mode,
            motion: mb.cells[i].motion.map(|m| m.map(|v| vector(mb.rows(), v))),
        };
        Some((prediction, mb, i))
    }

    pub(crate) fn prediction_at(&self, x: u32, y: u32) -> Option<PredictionCell> {
        Some(self.lookup(x, y)?.0)
    }

    pub fn at(&self, x: u32, y: u32) -> Option<AvcBlock> {
        let (prediction, mb, i) = self.lookup(x, y)?;
        let rows = prediction.rows;
        let crop = self.picture_geometry().crop;
        let slice = &self.slices[prediction.slice_index];
        // This is the effective transform size. Presence of the coded flag
        // itself is retained independently in the codec and Wire Inspect.
        let transform_8x8 = (mb.mode == Mode::IntraNxN
            || (!mb.mode.intra() && mb.pattern & 15 != 0))
            .then_some(mb.transform_8x8.unwrap_or(false));
        Some(AvcBlock {
            rows,
            rect: rows.display_rect(visible_square(
                rows.grid_window(crop),
                x + crop.x,
                rows.grid_row(y + crop.y),
                16,
            ))?,
            cell: prediction.cell,
            sample: sample(
                mb,
                i,
                if slice.colour_plane_id.is_some() {
                    None
                } else {
                    self.geometry.chroma.subsampling()
                },
            ),
            address: mb.address,
            slice_index: prediction.slice_index,
            slice_group: slice.slice_group,
            colour_plane: slice
                .colour_plane_id
                .map(|id| Component::ALL[usize::from(id)]),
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
    fn interleaved_fields(&self) -> bool {
        self.fields
    }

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
            slice_group: b.slice_group,
            colour_plane: b.colour_plane,
            rows: b.rows,
            entropy: Some(if b.cabac { "CABAC" } else { "CAVLC" }),
            transform_size: b.transform_8x8.map(|large| if large { 8 } else { 4 }),
            pattern: b.cbp.map(|raw| analyzer_playback::model::CodedGroups {
                raw,
                luma: raw & 15,
                chroma: self
                    .geometry
                    .chroma
                    .subsampling()
                    .filter(|&s| s != (0, 0))
                    .map(|_| raw >> 4),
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
            address: 0,
            field_coded: false,
            field_picture: None,
            slice_index: 0,
            mode,
            mb_type: None,
            sub_mb_type: None,
            qp: [24, 22, 25],
            pattern: 0x2f,
            transform_8x8: None,
            intra_modes: [2; 16],
            chroma_mode: None,
            nonzero: [
                std::array::from_fn(|i| i as u8),
                std::array::from_fn(|i| (i + 1) as u8),
                std::array::from_fn(|i| (8 - i % 8) as u8),
            ],
            dc: [0, 1, 0],
            cells: [Cell::default(); 16],
        }
    }

    fn subsampled(s: CoefficientSample) -> [u8; 2] {
        s.chroma.unwrap().residual.map(|component| match component {
            ComponentResidual::GroupedDc { ac_nonzero, .. } => ac_nonzero,
            _ => panic!("expected a separate chroma DC group"),
        })
    }

    fn map(mb: Macroblock, cabac: bool) -> AvcBlockMap {
        let picture = Geometry {
            mbaff: false,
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
            colour_plane_id: None,
            kind: SliceType::I,
            cabac,
            first_mb: 0,
            slice_group: None,
            macroblocks: 1,
            initial_qp: 24,
            nonzero_cabac_alignment: false,
            filter: Filter {
                disable_idc: 0,
                alpha_c0: 0,
                beta: 0,
            },
        };
        AvcBlockMap::new(picture, vec![mb], Arc::from([slice]))
    }

    #[test]
    fn cropped_luma_and_chroma_use_their_own_coded_grids() {
        let map = map(macroblock(Mode::IntraNxN), true);
        let first = map.at(0, 0).unwrap();
        assert_eq!((first.cell.width, first.cell.height), (2, 2));
        let sample = |x, y| map.at(x, y).unwrap().sample.unwrap();
        assert_eq!(sample(0, 0).chroma.unwrap().qp, [22, 25]);
        assert_eq!(subsampled(sample(0, 0)), [1, 8]);
        assert_eq!(
            sample(5, 5).luma,
            Some(ComponentResidual::Nonzero4x4 { nonzero: 5 })
        );
        assert_eq!(subsampled(sample(5, 5)), [1, 8]);
        assert_eq!(subsampled(sample(6, 5)), [2, 7]);
        assert_eq!(subsampled(sample(5, 6)), [3, 6]);
        assert_eq!(subsampled(sample(6, 6)), [4, 5]);
        assert_eq!(
            sample(11, 11).luma,
            Some(ComponentResidual::Nonzero4x4 { nonzero: 15 })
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
                mb.nonzero[0].fill(0);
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
        mb.nonzero[0].fill(0);
        mb.nonzero[0][5] = 1;
        let picture = map(mb, false);
        for x in 0..12 {
            for y in 0..12 {
                let s = picture.at(x, y).unwrap().sample.unwrap();
                assert_eq!(
                    s.luma,
                    Some(ComponentResidual::Coded8x8 {
                        coded: x < 6 && y < 6
                    })
                );
                assert_eq!(
                    s.chroma
                        .unwrap()
                        .residual
                        .map(|p| matches!(p, ComponentResidual::GroupedDc { dc_coded: true, .. })),
                    [true, false]
                );
            }
        }
    }

    #[test]
    fn chroma_ac_uses_the_component_row_of_the_selected_luma_cell() {
        let mb = macroblock(Mode::Inter);
        assert_eq!(subsampled(sample(&mb, 15, Some((1, 0))).unwrap()), [8, 1]);
        assert_eq!(subsampled(sample(&mb, 15, Some((1, 1))).unwrap()), [4, 5]);
    }

    #[test]
    fn direct_residual_and_qp_zero_coefficients_cannot_turn_into_skip_or_pcm() {
        let mut mb = macroblock(Mode::Direct);
        mb.pattern = 0;
        assert_eq!(
            sample(&mb, 1, Some((1, 1))).unwrap().luma,
            Some(ComponentResidual::Uncoded)
        );
        mb.pattern = 1;
        assert_eq!(
            sample(&mb, 1, Some((1, 1))).unwrap().luma,
            Some(ComponentResidual::Nonzero4x4 { nonzero: 1 })
        );
        mb.transform_8x8 = Some(true);
        assert_eq!(
            sample(&mb, 1, Some((1, 1))).unwrap().luma,
            Some(ComponentResidual::Coded8x8 { coded: true })
        );
        mb.mode = Mode::IntraNxN;
        mb.qp = [0; 3];
        mb.nonzero[0].fill(16);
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
