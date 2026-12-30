//! §8.8.3.1. Retain component-specific block boundaries and actual
//! post-merge motion while each tile's walker is alive. Inter CUs have
//! uniform motion on the 4×4 grid. Filter the assembled picture or
//! its complete adjacent columns in the same directional order.
mod columns;
mod strips;
use oxideav_h266::{
    coding_tree::TreeType,
    ctu::CtuWalker,
    deblock::{
        DeblockCu, DeblockMvCell, DeblockMvGrid, DeblockParams, LadfTable, apply_deblocking_clipped,
    },
    leaf_cu::{CuPredMode, LeafCuInfo, LeafCuResidual},
    reconstruct::PictureBuffer,
    slice_header::SliceType,
};

use super::{
    CELL, DecodeError, FILTER, Motion, Result, VvcReferenceSource,
    transforms::{IntraGrid, Layout},
};
use crate::decode::{
    blocks::Capture,
    rpr::{Sampler, max_tb_size},
};

pub(super) use crate::decode::deblocking::MAX_CUS;

// Independent of the optional CU map. The picture-wide pass drops
// the tile scratch before building the motion grid. Column windows
// reuse that scratch and reserve their grids in the window limit.
#[derive(Default)]
pub(super) struct ProjectedTiles {
    cus: Vec<DeblockCu>,
    trees: Vec<TreeType>,
    motion: Vec<DeblockMvCell>,
    failed: Option<DecodeError>,
    columns: Option<columns::Window>,
}

struct Records {
    luma: Vec<DeblockCu>,
    chroma: Option<Vec<DeblockCu>>,
    motion: Vec<DeblockMvCell>,
}

impl ProjectedTiles {
    pub(super) fn deferred(&self) -> bool {
        self.failed.is_none()
    }

    // Drop only the current tile. Complete tiles before it have already
    // copied their unfiltered samples to the destination picture. Keep
    // their records so those interiors can still be filtered if every
    // tile boundary is proven inert.
    fn stop(&mut self, error: DecodeError) {
        self.cus.truncate(self.motion.len());
        self.trees.truncate(self.motion.len());
        self.failed = Some(error);
    }

    pub(super) fn record(
        &mut self,
        walker: &CtuWalker<'_, '_>,
        cu: &LeafCuInfo,
        tus: &LeafCuResidual,
        sampler: &Sampler<'_>,
    ) -> Result<()> {
        if !self.deferred() {
            return Ok(());
        }
        if let Some(leaf) = coded_leaf(walker, cu, tus, sampler)? {
            if self.columns.is_some() {
                self.push_column(cu.tree, leaf, &tus.inter_tus)?;
            } else {
                self.push(cu.tree, leaf);
            }
        } else {
            self.stop(DecodeError::Unsupported(FILTER));
        }
        Ok(())
    }

    fn push(&mut self, tree: TreeType, leaf: DeblockCu) {
        if self.cus.len() == MAX_CUS {
            self.stop(DecodeError::Limit);
            return;
        }
        self.trees.push(tree);
        self.cus.push(leaf);
    }

    pub(super) fn finish_tile(&mut self, at: impl Fn(u32, u32) -> Result<Motion>) -> Result<()> {
        // Sampler::reconstruct has checked every 4×4 cell in each inter
        // CU, including those that selected only unscaled references.
        let start = self.motion.len();
        for cu in &self.cus[start..] {
            let cell = if cu.intra {
                DeblockMvCell::default()
            } else if let Some(cell) = motion_cell(at(cu.x, cu.y)?) {
                cell
            } else {
                self.motion.truncate(start);
                self.stop(DecodeError::Unsupported(FILTER));
                return Ok(());
            };
            self.motion.push(cell);
        }
        Ok(())
    }

    fn records(mut self, needs_filter: bool) -> Result<Records> {
        if self.columns.is_some() {
            return Err(DecodeError::InconsistentPicture);
        }
        if needs_filter && let Some(error) = self.failed {
            return Err(error);
        }
        if self.cus.len() != self.motion.len() || self.cus.len() != self.trees.len() {
            return Err(DecodeError::InconsistentPicture);
        }
        // §7.3.11.4. Each tree contributes its own partitions. In a
        // local dual tree both grids also include every single-tree CU.
        let mut chroma = None;
        if self.trees.iter().any(|&t| t != TreeType::SingleTree) {
            let mut components = Vec::with_capacity(self.cus.len());
            let mut luma = 0;
            for (i, tree) in self.trees.into_iter().enumerate() {
                if tree != TreeType::DualTreeLuma {
                    components.push(self.cus[i]);
                }
                if tree != TreeType::DualTreeChroma {
                    self.cus[luma] = self.cus[i];
                    self.motion[luma] = self.motion[i];
                    luma += 1;
                }
            }
            self.cus.truncate(luma);
            self.motion.truncate(luma);
            chroma = Some(components);
        }
        Ok(Records {
            luma: self.cus,
            chroma,
            motion: self.motion,
        })
    }

    pub(super) fn filter(
        self,
        walker: &CtuWalker<'_, '_>,
        frame: &mut PictureBuffer,
        needs_filter: bool,
    ) -> Result<()> {
        let Records {
            luma: cus,
            chroma,
            motion,
        } = self.records(needs_filter)?;
        if cus.is_empty() {
            return Ok(());
        }
        let layout = walker.layout();
        let w = layout.pic_width_luma.div_ceil(CELL) as usize;
        let h = layout.pic_height_luma.div_ceil(CELL) as usize;
        let grid = motion_grid(w, h, cus.iter().zip(motion))?;
        apply(walker, frame, &cus, chroma.as_deref(), &grid);
        Ok(())
    }
}

fn motion_grid<'a>(
    w: usize,
    h: usize,
    records: impl Iterator<Item = (&'a DeblockCu, DeblockMvCell)>,
) -> Result<DeblockMvGrid> {
    let mut cells = vec![DeblockMvCell::default(); w * h];
    for (cu, cell) in records {
        let start = (cu.x / CELL) as usize;
        let end = (cu.x + cu.w).div_ceil(CELL) as usize;
        for y in cu.y / CELL..(cu.y + cu.h).div_ceil(CELL) {
            let row = y as usize * w;
            cells
                .get_mut(row + start..row + end)
                .ok_or(DecodeError::InconsistentPicture)?
                .fill(cell);
        }
    }
    Ok(DeblockMvGrid {
        cells,
        cells_w: w,
        cells_h: h,
    })
}

pub(super) fn coded_leaf(
    walker: &CtuWalker<'_, '_>,
    cu: &LeafCuInfo,
    tus: &LeafCuResidual,
    sampler: &Sampler<'_>,
) -> Result<Option<DeblockCu>> {
    let max = max_tb_size(walker);
    let sps = walker.sps();
    let intra_slice = walker.slice_header().sh_slice_type == SliceType::I;
    let tiled = walker
        .pps()
        .partition
        .as_ref()
        .is_some_and(|p| p.num_tiles_in_pic > 1)
        && (max == 32 || sps.sps_chroma_format_idc == crate::VvcChromaFormat::Yuv420 as u8);
    let intra = if !tiled {
        IntraGrid::Disabled
    } else if intra_slice && sps.partition_constraints.qtbtt_dual_tree_intra_flag {
        IntraGrid::Dual
    } else {
        IntraGrid::Joint
    };
    let Some(layout) = Layout::derive(cu, tus, max, intra)? else {
        return Ok(None);
    };
    let (_, qp_y) =
        Capture::quantizers(walker, cu).map_err(|_| DecodeError::InconsistentPicture)?;
    Ok(Some(record(
        cu,
        qp_y,
        sampler.deblock_qps(walker, cu, tus, qp_y)?,
        layout,
    )))
}

pub(super) fn record(cu: &LeafCuInfo, qp_y: i32, qp_c: [i32; 3], layout: Layout) -> DeblockCu {
    let (tu64, tb_split) = match layout {
        Layout::Single => (None, None),
        Layout::Split(split) => (None, Some(split)),
        Layout::Tiled(map) => (Some(map), None),
    };
    DeblockCu {
        x: cu.x0,
        y: cu.y0,
        w: cu.cb_width,
        h: cu.cb_height,
        qp_y,
        qp_c,
        intra: cu.pred_mode == CuPredMode::Intra,
        tu_y_coded: cu.tu_y_coded_flag,
        tu_cb_coded: cu.tu_cb_coded_flag,
        tu_cr_coded: cu.tu_cr_coded_flag,
        tu_c_res_mode: cu.tu_c_res_mode,
        bdpcm_luma: cu.intra_bdpcm_luma,
        bdpcm_chroma: cu.intra_bdpcm_chroma,
        plt: false,
        ciip: cu.inter.merge_data.ciip_flag,
        ibc: false,
        num_sb: None,
        tu64,
        tb_split,
    }
}

pub(super) fn apply(
    walker: &CtuWalker<'_, '_>,
    frame: &mut PictureBuffer,
    cus: &[DeblockCu],
    chroma: Option<&[DeblockCu]>,
    grid: &DeblockMvGrid,
) {
    apply_excluding(walker, frame, cus, chroma, Some(grid), &[], &[]);
}

fn apply_excluding(
    walker: &CtuWalker<'_, '_>,
    frame: &mut PictureBuffer,
    cus: &[DeblockCu],
    chroma: Option<&[DeblockCu]>,
    grid: Option<&DeblockMvGrid>,
    columns: &[u32],
    rows: &[u32],
) {
    let layout = walker.layout();
    let sps = walker.sps();
    let sh = walker.slice_header();
    let params = DeblockParams {
        disabled: false,
        bit_depth: sps.bit_depth_y(),
        ctb_log2_size_y: layout.ctb_log2_size_y,
        luma_beta_offset_div2: sh.sh_luma_beta_offset_div2,
        luma_tc_offset_div2: sh.sh_luma_tc_offset_div2,
        cb_beta_offset_div2: sh.sh_cb_beta_offset_div2,
        cb_tc_offset_div2: sh.sh_cb_tc_offset_div2,
        cr_beta_offset_div2: sh.sh_cr_beta_offset_div2,
        cr_tc_offset_div2: sh.sh_cr_tc_offset_div2,
        chroma_qp_offset_cb: walker.pps().pps_cb_qp_offset,
        chroma_qp_offset_cr: walker.pps().pps_cr_qp_offset,
        ladf: sps.tool_flags.ladf.as_ref().map(LadfTable::from_sps),
    };
    apply_deblocking_clipped(
        frame,
        cus,
        chroma,
        grid,
        &params,
        u32::from(sps.sps_chroma_format_idc),
        columns,
        rows,
    );
}

pub(super) fn motion_cell(motion: Motion) -> Option<DeblockMvCell> {
    let mut cell = DeblockMvCell::default();
    for (list, entry) in motion.into_iter().enumerate() {
        let Some(entry) = entry else { continue };
        let VvcReferenceSource::Picture { poc, .. } = entry.reference else {
            return None;
        };
        let mv = (entry.dx_16, entry.dy_16);
        if list == 0 {
            cell.pred_l0 = true;
            cell.poc_l0 = poc;
            cell.mv_l0 = mv;
        } else {
            cell.pred_l1 = true;
            cell.poc_l1 = poc;
            cell.mv_l1 = mv;
        }
    }
    Some(cell)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_tree_replaces_only_its_own_component_records() {
        let mut tiles = ProjectedTiles::default();
        for (x, width, tree) in [
            (0, 8, TreeType::SingleTree),
            (8, 4, TreeType::DualTreeLuma),
            (12, 4, TreeType::DualTreeLuma),
            (8, 8, TreeType::DualTreeChroma),
            (16, 8, TreeType::SingleTree),
        ] {
            let cu = LeafCuInfo {
                x0: x,
                cb_width: width,
                cb_height: 8,
                tree,
                ..Default::default()
            };
            tiles.push(cu.tree, record(&cu, 33, [21, 22, 23], Layout::Single));
        }
        tiles.finish_tile(|_, _| unreachable!("intra")).unwrap();
        let records = tiles.records(true).unwrap();
        let regions = |units: &[DeblockCu]| units.iter().map(|cu| (cu.x, cu.w)).collect::<Vec<_>>();
        assert_eq!(regions(&records.luma), [(0, 8), (8, 4), (12, 4), (16, 8)]);
        assert_eq!(records.motion.len(), records.luma.len());
        assert_eq!(
            regions(records.chroma.as_ref().unwrap()),
            [(0, 8), (8, 8), (16, 8)]
        );
    }

    #[test]
    fn a_transform_group_never_partially_fills_the_window() {
        use super::super::TileEdges;
        use crate::decode::deblocking::ColumnLimits;
        use oxideav_h266::{deblock::Tu64CbfMap, leaf_cu::InterTu};

        let mut edges = TileEdges::new(128, 64);
        edges.start_columns(
            ColumnLimits::Projected {
                raw: 3,
                projected: 6,
                motion: false,
            },
            false,
        );
        let tiles = &mut edges.projected;
        let cu = LeafCuInfo {
            cb_width: 64,
            cb_height: 32,
            ..Default::default()
        };
        let layout = Layout::Tiled(Tu64CbfMap {
            tile_log2: 5,
            ..Default::default()
        });
        let leaf = record(&cu, 30, [31, 32, 33], layout);
        let first = InterTu {
            w: 32,
            h: 32,
            ..Default::default()
        };
        let units = [first.clone(), InterTu { x: 32, ..first }];
        tiles.push_column(cu.tree, leaf, &units).unwrap();
        assert_eq!(tiles.cus.len(), 2);
        assert!(matches!(
            tiles.push_column(cu.tree, DeblockCu { y: 32, ..leaf }, &units),
            Err(DecodeError::Limit)
        ));
        assert_eq!((tiles.cus.len(), tiles.trees.len()), (2, 2));
    }

    #[test]
    fn incomplete_tiles_cannot_be_filtered_twice_or_leave_a_required_edge_unfiltered() {
        let cu = LeafCuInfo {
            cb_width: 8,
            cb_height: 8,
            ..Default::default()
        };
        for needs_filter in [false, true] {
            let mut tiles = ProjectedTiles::default();
            tiles.push(cu.tree, record(&cu, 33, [21, 22, 23], Layout::Single));
            tiles.finish_tile(|_, _| unreachable!("intra")).unwrap();
            tiles.cus.resize(MAX_CUS - 1, tiles.cus[0]);
            tiles.push(cu.tree, record(&cu, 34, [22, 23, 24], Layout::Single));
            assert!(tiles.deferred());
            assert_eq!(tiles.cus.len(), MAX_CUS);
            tiles.push(cu.tree, record(&cu, 35, [23, 24, 25], Layout::Single));
            assert!(!tiles.deferred());
            let prefix = tiles.records(needs_filter);
            if needs_filter {
                assert!(matches!(prefix, Err(DecodeError::Limit)));
            } else {
                let Records {
                    luma: cus,
                    motion: cells,
                    chroma,
                } = prefix.unwrap();
                assert!(chroma.is_none());
                assert_eq!((cus.len(), cells.len()), (1, 1));
                assert_eq!((cus[0].qp_y, cus[0].qp_c), (33, [21, 22, 23]));
            }
        }
    }
}
