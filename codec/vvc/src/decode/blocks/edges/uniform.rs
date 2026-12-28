//! §8.8.3.1. Each supported CU has one transform unit and uniform
//! post-merge motion on its 4×4 grid. Retain the actual deblocking
//! inputs while the individual tile walkers are alive. No filtered
//! samples are fed through a second pass.
use oxideav_h266::{
    coding_tree::TreeType,
    ctu::CtuWalker,
    deblock::{
        DeblockCu, DeblockMvCell, DeblockMvGrid, DeblockParams, LadfTable, apply_deblocking_clipped,
    },
    leaf_cu::{CuPredMode, IspSplitType, LeafCuInfo, LeafCuResidual},
    reconstruct::PictureBuffer,
};

use super::{CELL, DecodeError, FILTER, Motion, Result, VvcReferenceSource};
use crate::decode::{blocks::Capture, rpr::Sampler};

// Independent of the optional CU map. Keep at most 64K single-TB
// leaves. The motion grid allocated after the tile scratch is dropped
// is bounded by the tile work limit at half the maximum picture area.
const MAX_CUS: usize = 1 << 16;

#[derive(Default)]
pub(super) struct ProjectedTiles {
    cus: Vec<DeblockCu>,
    motion: Vec<DeblockMvCell>,
    failed: Option<DecodeError>,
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
        let max = if walker
            .sps()
            .partition_constraints
            .max_luma_transform_size_64_flag
        {
            64
        } else {
            32
        };
        if cu.tree != TreeType::SingleTree
            || !matches!(cu.pred_mode, CuPredMode::Inter | CuPredMode::Intra)
            || cu.cb_width.max(cu.cb_height) > max
            || cu.cu_sbt_flag
            || cu.isp_split != IspSplitType::NoSplit
            || !tus.luma_subparts.is_empty()
            || !tus.inter_tus.is_empty()
        {
            self.stop(DecodeError::Unsupported(FILTER));
            return Ok(());
        }
        let (_, qp_y) =
            Capture::quantizers(walker, cu).map_err(|_| DecodeError::InconsistentPicture)?;
        self.push(cu, qp_y, sampler.deblock_qps(walker, cu, qp_y)?);
        Ok(())
    }

    fn push(&mut self, cu: &LeafCuInfo, qp_y: i32, qp_c: [i32; 3]) {
        if self.cus.len() == MAX_CUS {
            self.stop(DecodeError::Limit);
            return;
        }
        self.cus.push(DeblockCu {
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
            ciip: false,
            ibc: false,
            num_sb: None,
            tu64: None,
            tb_split: None,
        });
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

    fn records(self, needs_filter: bool) -> Result<(Vec<DeblockCu>, Vec<DeblockMvCell>)> {
        if needs_filter && let Some(error) = self.failed {
            return Err(error);
        }
        if self.cus.len() != self.motion.len() {
            return Err(DecodeError::InconsistentPicture);
        }
        Ok((self.cus, self.motion))
    }

    pub(super) fn filter(
        self,
        walker: &CtuWalker<'_, '_>,
        frame: &mut PictureBuffer,
        needs_filter: bool,
    ) -> Result<()> {
        let (cus, motion) = self.records(needs_filter)?;
        if cus.is_empty() {
            return Ok(());
        }
        let layout = walker.layout();
        let w = layout.pic_width_luma.div_ceil(CELL) as usize;
        let h = layout.pic_height_luma.div_ceil(CELL) as usize;
        let mut cells = vec![DeblockMvCell::default(); w * h];
        for (cu, cell) in cus.iter().zip(motion) {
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
        let grid = DeblockMvGrid {
            cells,
            cells_w: w,
            cells_h: h,
        };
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
            &cus,
            None,
            Some(&grid),
            &params,
            u32::from(sps.sps_chroma_format_idc),
            &[],
            &[],
        );
        Ok(())
    }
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
    fn incomplete_tiles_cannot_be_filtered_twice_or_leave_a_required_edge_unfiltered() {
        let cu = LeafCuInfo {
            cb_width: 8,
            cb_height: 8,
            ..Default::default()
        };
        for needs_filter in [false, true] {
            let mut tiles = ProjectedTiles::default();
            tiles.push(&cu, 33, [21, 22, 23]);
            tiles.finish_tile(|_, _| unreachable!("intra")).unwrap();
            tiles.cus.resize(MAX_CUS - 1, tiles.cus[0]);
            tiles.push(&cu, 34, [22, 23, 24]);
            assert!(tiles.deferred());
            assert_eq!(tiles.cus.len(), MAX_CUS);
            tiles.push(&cu, 35, [23, 24, 25]);
            assert!(!tiles.deferred());
            let prefix = tiles.records(needs_filter);
            if needs_filter {
                assert!(matches!(prefix, Err(DecodeError::Limit)));
            } else {
                let (cus, cells) = prefix.unwrap();
                assert_eq!((cus.len(), cells.len()), (1, 1));
                assert_eq!((cus[0].qp_y, cus[0].qp_c), (33, [21, 22, 23]));
            }
        }
    }
}
