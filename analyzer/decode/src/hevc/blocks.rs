//! Retain only the selected picture's block metadata. No reconstructed planes,
//! reference picture handles or decoder scratch buffers escape into this map.

use std::num::TryFromIntError;

use analyzer_playback::model::{
    BlockRect, BoundaryStrengths, LoopFilters, MotionVector, PictureGeometry, Prediction,
    PredictionCell, SampleAdaptiveOffset,
};
use rusty_h265::{
    decoder::{CurrentPicture, RefLists},
    intra::MODE_DC,
    pic::{Cell as DecodedCell, Motion, PRED_INTER, PRED_INTRA, PRED_SKIP, SaoParams},
    ps::Sps,
};
use yams_diagnostics::{ContextError, ContextFrame, Diagnostic, Reason, frame, reason};

use crate::{
    blocks::{motion_vector, visible_square},
    errors::VideoIssue,
};

#[derive(Debug, thiserror::Error)]
pub(crate) enum HevcBlockError {
    #[error("Invalid HEVC conformance window")]
    Window,
    #[error("Missing HEVC slice header")]
    MissingHeader,
    #[error("Invalid HEVC slice QP {qp}")]
    SliceQp {
        qp: i32,
        #[source]
        source: TryFromIntError,
    },
    #[error("Undecoded HEVC coding unit")]
    Undecoded { mode: u8 },
    #[error("Missing HEVC slice reference lists")]
    MissingLists,
    #[error("Negative HEVC reference index L{list}[{index}]")]
    NegativeIndex {
        list: usize,
        index: i8,
        #[source]
        source: TryFromIntError,
    },
    #[error("HEVC reference L{list}[{index}] outside slice list")]
    MissingIndex {
        list: usize,
        index: i8,
        entries: usize,
    },
    #[error("HEVC reference L{list}[{index}] expects POC {expected}, motion uses {actual}")]
    ReferencePoc {
        list: usize,
        index: i8,
        expected: i32,
        actual: i32,
    },
}

impl Diagnostic for HevcBlockError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match *self {
            Self::Window => reason!("hevc.conformance_window"),
            Self::MissingHeader => reason!("hevc.missing_slice_header"),
            Self::SliceQp { qp, .. } => reason!("hevc.slice_qp", qp),
            Self::Undecoded { mode } => reason!("hevc.undecoded_cu", mode),
            Self::MissingLists => reason!("hevc.missing_ref_lists"),
            Self::NegativeIndex { list, index, .. } => {
                reason!("hevc.negative_ref_index", list, index)
            }
            Self::MissingIndex {
                list,
                index,
                entries,
            } => reason!("hevc.ref_index", list, index, entries),
            Self::ReferencePoc {
                list,
                index,
                expected,
                actual,
            } => reason!(
                "hevc.reference_poc",
                list,
                index,
                expected_poc = expected,
                actual_poc = actual
            ),
        })
    }
}

impl HevcBlockError {
    #[track_caller]
    fn at(self, context: ContextFrame) -> VideoIssue {
        let context = context.with_reason(self.diagnostic());
        ContextError::with_frame(self, context).into_variant(VideoIssue::HevcBlocks)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct HevcBlock {
    pub ctu: BlockRect,
    pub cu: BlockRect,
    /// Visible part of the decoder's 4×4 luma sample grid, independent of PU and TU sizes.
    pub cell: BlockRect,
    /// Nominal sizes before clipping, in luma samples.
    pub ctu_size: u32,
    pub cu_size: u32,
    /// Raster-scan CTU address in the uncropped picture.
    pub ctu_address: u32,
    pub tile_id: u32,
    /// Zero-based slice segment index in decoding order.
    pub slice_index: usize,
    pub qp_y: i8,
    pub slice_qp_y: i8,
    pub mode: Prediction,
    /// Derived luma prediction mode (0 planar, 1 DC, 2..=34 angular).
    /// Unavailable for inter prediction and cells indistinguishable from PCM.
    pub intra_mode: Option<u8>,
    /// Whether the containing luma transform block carries coded coefficients.
    /// False for skip, unknown for possible PCM. Does not describe chroma.
    pub luma_cbf: Option<bool>,
    /// The coded 4×4 cell's boundaries and its CTU's effective filter settings.
    pub filters: LoopFilters,
    /// L0 and L1 use at the queried position. Motion can vary within one CU.
    pub motion: [Option<MotionVector>; 2],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Ctu {
    tile_id: u32,
    slice_index: u16,
    slice_qp_y: i8,
    deblock_offsets_div2: Option<[i8; 2]>,
    sao: [SampleAdaptiveOffset; 3],
}

// The decoder has already resolved SAO merges, signs and offset scaling.
fn sao(params: SaoParams) -> SampleAdaptiveOffset {
    match params.type_idx {
        1 => SampleAdaptiveOffset::Band {
            start: params.aux,
            offsets: params.offset,
        },
        2 => SampleAdaptiveOffset::Edge {
            class: params.aux,
            offsets: params.offset,
        },
        _ => SampleAdaptiveOffset::Off,
    }
}

// Two bits per boundary strength (0..=2) and one bypass bit per 4×4 cell.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct CellFilters(u8);

impl CellFilters {
    const BYPASS: u8 = 1 << 4;

    fn new(left: u8, top: u8, bypass: bool) -> Self {
        debug_assert!(left <= 2 && top <= 2);
        Self(left | (top << 2) | if bypass { Self::BYPASS } else { 0 })
    }

    fn resolve(self, ctu: &Ctu) -> LoopFilters {
        LoopFilters {
            bypass: self.0 & Self::BYPASS != 0,
            deblock: ctu
                .deblock_offsets_div2
                .map(|[beta_offset_div2, tc_offset_div2]| BoundaryStrengths {
                    left_bs: self.0 & 3,
                    top_bs: (self.0 >> 2) & 3,
                    beta_offset_div2,
                    tc_offset_div2,
                }),
            sao: ctu.sao,
        }
    }
}

// The mode (0..=34) and coded-block flag fit in the padding of a Cell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Luma(u8);

impl Luma {
    const CODED: u8 = 1 << 7;
    const POSSIBLE_PCM: Self = Self(u8::MAX);

    fn from_cell(cell: &DecodedCell, sps: &Sps) -> Self {
        // PCM samples bypass the transform tree. The decoder leaves them
        // marked as intra with its default DC mode and no coefficients.
        // Filter bypass alone is also possible in a transquant-bypass CU.
        if sps.pcm_enabled
            && cell.pred_mode == PRED_INTRA
            && cell.intra_mode == MODE_DC
            && cell.nz == 0
            && (!sps.pcm_loop_filter_disabled || cell.filter_bypass != 0)
            && (sps.log2_min_pcm_cb_size..=sps.log2_max_pcm_cb_size)
                .contains(&(sps.log2_ctb_size - cell.ct_depth))
        {
            return Self::POSSIBLE_PCM;
        }
        Self(cell.intra_mode | if cell.nz != 0 { Self::CODED } else { 0 })
    }

    fn intra_mode(self, prediction: Prediction) -> Option<u8> {
        (prediction == Prediction::Intra && self != Self::POSSIBLE_PCM)
            .then_some(self.0 & !Self::CODED)
    }

    fn cbf(self) -> Option<bool> {
        (self != Self::POSSIBLE_PCM).then_some(self.0 & Self::CODED != 0)
    }
}

// One record per 4×4 luma area. Preserve the decoder's full motion resolution
// even for partitions narrower than the coding unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Cell {
    cu_size: u8,
    qp_y: i8,
    mode: Prediction,
    luma: Luma,
    filters: CellFilters,
    // The decoder uses -1 for an unused list. Keep this compact form until
    // the query so a pair of Option discriminants isn't stored for every cell.
    ref_idx: [i8; 2],
    mv: [[i16; 2]; 2],
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HevcBlockMap {
    geometry: PictureGeometry,
    ctu_size: u32,
    ctu_stride: u32,
    cell_stride: u32,
    ctus: Box<[Ctu]>,
    cells: Box<[Cell]>,
}

impl HevcBlockMap {
    pub(super) fn from_picture(cur: &CurrentPicture) -> Result<Self, VideoIssue> {
        let st = &cur.state;
        let (x, y, width, height) = cur.pic.crop;
        if width == 0
            || height == 0
            || x.checked_add(width).is_none_or(|right| right > st.width)
            || y.checked_add(height)
                .is_none_or(|bottom| bottom > st.height)
        {
            return Err(HevcBlockError::Window.at(frame!(
                "hevc.blocks",
                poc = cur.poc,
                x,
                y,
                width,
                height,
                coded_width = st.width,
                coded_height = st.height
            )));
        }
        let mut ctus = Vec::with_capacity(st.ctb_slice.len());
        for (address, &slice_index) in st.ctb_slice.iter().enumerate() {
            let context = || {
                frame!(
                    "hevc.ctu",
                    poc = cur.poc,
                    ctu_address = address,
                    slice_index
                )
            };
            let header = cur.headers.get(usize::from(slice_index)).ok_or_else(|| {
                HevcBlockError::MissingHeader.at(context().field("headers", cur.headers.len()))
            })?;
            let filter = st.ctb_filter[address];
            ctus.push(Ctu {
                tile_id: st.tile_id[address],
                slice_index,
                slice_qp_y: i8::try_from(header.slice_qp).map_err(|source| {
                    HevcBlockError::SliceQp {
                        qp: header.slice_qp,
                        source,
                    }
                    .at(context())
                })?,
                deblock_offsets_div2: (!filter.deblock_disabled)
                    .then_some([filter.beta_offset_div2, filter.tc_offset_div2]),
                sao: st.sao[address].map(sao),
            });
        }
        let mut cells = Vec::with_capacity(st.cell.len());
        for (i, cell) in st.cell.iter().enumerate() {
            let motion = &st.motion[i];
            let (mode, ref_idx) = if cell.pred_mode == PRED_INTRA {
                (Prediction::Intra, [-1; 2])
            } else {
                let address = st.ctb_of((i % st.w4) * 4, (i / st.w4) * 4);
                let slice = usize::from(ctus[address].slice_index);
                let context = || {
                    frame!(
                        "hevc.cell",
                        poc = cur.poc,
                        ctu_address = address,
                        slice_index = slice,
                        cell_index = i
                    )
                };
                let mode = match cell.pred_mode {
                    PRED_INTER => Prediction::Inter,
                    PRED_SKIP => Prediction::Skip,
                    mode => return Err(HevcBlockError::Undecoded { mode }.at(context())),
                };
                let lists = cur.ref_lists.get(slice).ok_or_else(|| {
                    HevcBlockError::MissingLists.at(context().field("lists", cur.ref_lists.len()))
                })?;
                let indices =
                    reference_indices(motion, lists).map_err(|error| error.at(context()))?;
                (mode, indices)
            };
            cells.push(Cell {
                cu_size: (cur.sps.ctb_size >> cell.ct_depth) as u8,
                qp_y: cell.qp_y,
                mode,
                luma: Luma::from_cell(cell, &cur.sps),
                filters: CellFilters::new(st.bs_v[i], st.bs_h[i], cell.filter_bypass != 0),
                ref_idx,
                mv: motion.mv,
            });
        }
        Ok(Self {
            geometry: PictureGeometry {
                crop: BlockRect {
                    x: x as u32,
                    y: y as u32,
                    width: width as u32,
                    height: height as u32,
                },
                // Edge CTUs can extend beyond the coded picture.
                coded_width: cur.sps.width,
                coded_height: cur.sps.height,
            },
            ctu_size: cur.sps.ctb_size,
            ctu_stride: st.ctb_w as u32,
            cell_stride: st.w4 as u32,
            ctus: ctus.into_boxed_slice(),
            cells: cells.into_boxed_slice(),
        })
    }

    pub(crate) fn picture_geometry(&self) -> PictureGeometry {
        self.geometry
    }

    pub fn width(&self) -> u32 {
        self.geometry.crop.width
    }

    pub fn height(&self) -> u32 {
        self.geometry.crop.height
    }

    fn lookup(&self, x: u32, y: u32) -> Option<(PredictionCell, u32, &Cell)> {
        if x >= self.width() || y >= self.height() {
            return None;
        }
        let crop = self.geometry.crop;
        let x = x + crop.x;
        let y = y + crop.y;
        let address = (y / self.ctu_size) * self.ctu_stride + x / self.ctu_size;
        let ctu = &self.ctus[address as usize];
        let cell = &self.cells[((y / 4) * self.cell_stride + x / 4) as usize];
        let prediction = PredictionCell {
            cell: visible_square(crop, x, y, 4),
            slice_index: usize::from(ctu.slice_index),
            mode: cell.mode,
            motion: std::array::from_fn(|list| {
                let index = u8::try_from(cell.ref_idx[list]).ok()?;
                Some(motion_vector(index, cell.mv[list]))
            }),
        };
        Some((prediction, address, cell))
    }

    pub(crate) fn prediction_at(&self, x: u32, y: u32) -> Option<PredictionCell> {
        Some(self.lookup(x, y)?.0)
    }

    /// Look up a displayed pixel on the original coded grid. Both grids start
    /// at the coded origin, even when cropping cuts through a coding unit.
    pub fn at(&self, x: u32, y: u32) -> Option<HevcBlock> {
        let (prediction, address, cell) = self.lookup(x, y)?;
        let ctu = &self.ctus[address as usize];
        let crop = self.geometry.crop;
        let visible = |size| visible_square(crop, x + crop.x, y + crop.y, size);
        let cu_size = u32::from(cell.cu_size);
        Some(HevcBlock {
            ctu: visible(self.ctu_size),
            cu: visible(cu_size),
            cell: prediction.cell,
            ctu_size: self.ctu_size,
            cu_size,
            ctu_address: address,
            tile_id: ctu.tile_id,
            slice_index: prediction.slice_index,
            qp_y: cell.qp_y,
            slice_qp_y: ctu.slice_qp_y,
            mode: cell.mode,
            intra_mode: cell.luma.intra_mode(cell.mode),
            luma_cbf: cell.luma.cbf(),
            filters: cell.filters.resolve(ctu),
            motion: prediction.motion,
        })
    }
}

fn reference_indices(motion: &Motion, lists: &RefLists) -> Result<[i8; 2], HevcBlockError> {
    let mut out = [-1; 2];
    for (i, list) in [&lists.l0, &lists.l1].into_iter().enumerate() {
        if motion.pred_flags & (1 << i) == 0 {
            continue;
        }
        let index = motion.ref_idx[i];
        let slot = usize::try_from(index).map_err(|source| HevcBlockError::NegativeIndex {
            list: i,
            index,
            source,
        })?;
        let Some(reference) = list.get(slot) else {
            return Err(HevcBlockError::MissingIndex {
                list: i,
                index,
                entries: list.len(),
            });
        };
        if reference.poc != motion.ref_poc[i] {
            return Err(HevcBlockError::ReferencePoc {
                list: i,
                index,
                expected: reference.poc,
                actual: motion.ref_poc[i],
            });
        }
        out[i] = index;
    }
    Ok(out)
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

#[cfg(test)]
mod tests {
    use super::*;
    use rusty_h265::{Picture, decoder::RefPic};

    fn cropped_map() -> HevcBlockMap {
        let intra = Cell {
            cu_size: 8,
            mode: Prediction::Intra,
            luma: Luma(MODE_DC),
            filters: CellFilters::default(),
            qp_y: -3,
            ref_idx: [-1; 2],
            mv: [[0; 2]; 2],
        };
        let mut cells = vec![intra; 16 * 8];
        cells[1].luma = Luma(26 | Luma::CODED);
        cells[8..10].fill(Cell {
            mode: Prediction::Inter,
            ref_idx: [0, -1],
            mv: [[-7, 3]; 2],
            ..intra
        });
        cells[9].ref_idx = [-1, 0];
        let first = Ctu {
            tile_id: 0,
            slice_index: 0,
            slice_qp_y: 5,
            deblock_offsets_div2: None,
            sao: [SampleAdaptiveOffset::Off; 3],
        };
        HevcBlockMap {
            geometry: PictureGeometry {
                crop: BlockRect {
                    x: 2,
                    y: 2,
                    width: 60,
                    height: 28,
                },
                coded_width: 64,
                coded_height: 32,
            },
            ctu_size: 32,
            ctu_stride: 2,
            cell_stride: 16,
            ctus: Box::new([
                first,
                Ctu {
                    tile_id: 1,
                    slice_index: 1,
                    ..first
                },
            ]),
            cells: cells.into_boxed_slice(),
        }
    }

    #[test]
    fn crop_clips_both_grids_and_preserves_motion_inside_a_cu() {
        let map = cropped_map();
        let mv = MotionVector {
            dx: -7,
            dy: 3,
            ref_idx: 0,
        };
        let top = map.at(0, 0).unwrap();
        assert_eq!((top.cu.width, top.cu.height), (6, 6));
        assert_eq!((top.cell.width, top.cell.height), (2, 2));
        assert_eq!((top.intra_mode, top.luma_cbf), (Some(1), Some(false)));
        let adjacent = map.at(2, 1).unwrap();
        assert_eq!(adjacent.cu, top.cu);
        assert_eq!((adjacent.cell.x, adjacent.cell.width), (2, 4));
        assert_eq!(
            (adjacent.intra_mode, adjacent.luma_cbf),
            (Some(26), Some(true))
        );
        assert_eq!((top.qp_y, top.slice_qp_y), (-3, 5));
        assert_eq!(map.at(29, 0).unwrap().ctu_address, 0);
        let next = map.at(30, 0).unwrap();
        assert_eq!(
            (next.ctu_address, next.slice_index, next.tile_id),
            (1, 1, 1)
        );
        assert_eq!(
            next.ctu,
            BlockRect {
                x: 30,
                y: 0,
                width: 30,
                height: 28
            }
        );
        assert_eq!(next.cu, map.at(34, 0).unwrap().cu);
        assert_eq!(map.at(33, 0).unwrap().motion, [Some(mv), None]);
        assert_eq!(map.at(34, 0).unwrap().motion, [None, Some(mv)]);
        let last = map.at(59, 27).unwrap();
        assert_eq!((last.cu.width, last.cu.height), (6, 6));
        assert_eq!((last.cell.width, last.cell.height), (2, 2));
        assert!(map.at(60, 0).is_none());
        assert!(map.at(0, 28).is_none());
        crate::blocks::assert_prediction_grid(&map, 60, 28);
    }

    #[test]
    fn crop_keeps_coded_boundary_strengths_and_ctu_filters_on_bypassed_cells() {
        let mut map = cropped_map();
        // Coded (32, 8) is visible at (30, 6), in the second CTU.
        map.cells[2 * 16 + 8].filters = CellFilters::new(1, 2, true);
        map.ctus[1].deblock_offsets_div2 = Some([2, -3]);
        map.ctus[1].sao = [
            SaoParams {
                type_idx: 1,
                aux: 30,
                offset: [-2, 1, 0, 3],
            },
            SaoParams {
                type_idx: 2,
                aux: 3,
                offset: [8, 4, -4, -8],
            },
            SaoParams {
                type_idx: 2,
                aux: 3,
                offset: [0, 2, -1, -3],
            },
        ]
        .map(sao);

        assert_eq!(map.at(29, 6).unwrap().filters, LoopFilters::default());
        let filters = map.at(30, 6).unwrap().filters;
        assert!(filters.bypass);
        assert_eq!(
            filters.deblock,
            Some(BoundaryStrengths {
                left_bs: 1,
                top_bs: 2,
                beta_offset_div2: 2,
                tc_offset_div2: -3,
            })
        );
        assert_eq!(
            filters.sao,
            [
                SampleAdaptiveOffset::Band {
                    start: 30,
                    offsets: [-2, 1, 0, 3]
                },
                SampleAdaptiveOffset::Edge {
                    class: 3,
                    offsets: [8, 4, -4, -8]
                },
                SampleAdaptiveOffset::Edge {
                    class: 3,
                    offsets: [0, 2, -1, -3]
                },
            ]
        );
        assert_eq!(map.at(33, 9).unwrap().filters, filters);
        let adjacent = map.at(34, 6).unwrap().filters;
        assert!(!adjacent.bypass);
        assert_eq!(adjacent.sao, filters.sao);
        assert_eq!(adjacent.deblock.unwrap().left_bs, 0);
        assert_eq!(adjacent.deblock.unwrap().top_bs, 0);
    }

    #[test]
    fn possible_pcm_does_not_claim_a_dc_prediction_or_coded_block_flag() {
        let mut sps = Sps {
            log2_ctb_size: 5,
            pcm_enabled: true,
            log2_min_pcm_cb_size: 4,
            log2_max_pcm_cb_size: 5,
            ..Default::default()
        };
        let mut cell = DecodedCell {
            pred_mode: PRED_INTRA,
            intra_mode: MODE_DC,
            ..Default::default()
        };
        let luma = Luma::from_cell(&cell, &sps);
        assert_eq!(luma.intra_mode(Prediction::Intra), None);
        assert_eq!(luma.cbf(), None);

        // A DC block with coefficients cannot be PCM.
        cell.nz = 1;
        let luma = Luma::from_cell(&cell, &sps);
        assert_eq!(luma.intra_mode(Prediction::Intra), Some(MODE_DC));
        assert_eq!(luma.cbf(), Some(true));
        cell.nz = 0;
        sps.pcm_loop_filter_disabled = true;
        assert_eq!(Luma::from_cell(&cell, &sps).cbf(), Some(false));
        cell.filter_bypass = 1;
        assert_eq!(Luma::from_cell(&cell, &sps).cbf(), None);
        cell.ct_depth = 2;
        assert_eq!(Luma::from_cell(&cell, &sps).cbf(), Some(false));
    }

    #[test]
    fn motion_requires_a_matching_slot_in_each_used_list() {
        let reference = |poc| RefPic {
            poc,
            pic: Picture::new(8, 8, 1, 8, 8).into(),
            is_long_term: false,
        };
        let lists = RefLists {
            l0: vec![reference(0), reference(2)],
            l1: vec![reference(4)],
        };
        let mut m = Motion {
            pred_flags: 3,
            ref_poc: [2, 4],
            ref_idx: [1, 0],
            mv: [[-11, 5], [0, 0]],
            ..Default::default()
        };
        assert_eq!(reference_indices(&m, &lists).unwrap(), [1, 0]);
        m.ref_poc[0] = 0;
        assert!(matches!(
            reference_indices(&m, &lists),
            Err(HevcBlockError::ReferencePoc {
                list: 0,
                index: 1,
                expected: 2,
                actual: 0
            })
        ));
        m.ref_idx[0] = -1;
        assert!(matches!(
            reference_indices(&m, &lists),
            Err(HevcBlockError::NegativeIndex {
                list: 0,
                index: -1,
                ..
            })
        ));
        m.pred_flags = 2;
        assert_eq!(reference_indices(&m, &lists).unwrap(), [-1, 0]);
        m.ref_idx[1] = 1;
        assert!(matches!(
            reference_indices(&m, &lists),
            Err(HevcBlockError::MissingIndex {
                list: 1,
                index: 1,
                entries: 1
            })
        ));
    }
}
