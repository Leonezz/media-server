//! §8.8.3.1. The tile-local passes have already run. For uncoded
//! inter CUs with uniform predictors throughout each tile, every
//! interior bS and every chroma bS is zero (§8.8.3.5). The backend's
//! full luma pass then visits exactly the outstanding edges, in the
//! required vertical-before-horizontal order, including intersections.
use oxideav_h266::{
    ctu::CtuWalker,
    deblock::{
        DEBLOCK_QP_C_LEGACY, DeblockCu, DeblockMvCell, DeblockMvGrid, DeblockParams, LadfTable,
        apply_deblocking_clipped,
    },
    leaf_cu::LeafCuInfo,
    reconstruct::PictureBuffer,
};

use super::{CELL, DecodeError, FILTER, Motion, Rect, Result, VvcReferenceSource};
use crate::{VvcChromaFormat, decode::blocks::capture::quantizers};

// Independent of the optional CU map. Keep at most 64K single-TB
// leaves. Only a picture requiring filtering allocates the motion grid,
// bounded by the tile work limit at half the maximum picture area.
const MAX_CUS: usize = 1 << 16;

#[derive(Default)]
pub(super) struct UniformTiles {
    cus: Vec<DeblockCu>,
    tiles: Vec<(Rect, DeblockMvCell)>,
}

impl UniformTiles {
    pub(super) fn record(&mut self, walker: &CtuWalker<'_, '_>, cu: &LeafCuInfo) -> Result<()> {
        let max = if walker
            .sps()
            .partition_constraints
            .max_luma_transform_size_64_flag
        {
            64
        } else {
            32
        };
        if cu.cb_width.max(cu.cb_height) > max {
            return Err(DecodeError::Unsupported(FILTER));
        }
        if self.cus.len() == MAX_CUS {
            return Err(DecodeError::Limit);
        }
        let (_, qp_y) = quantizers(walker, cu).map_err(|_| DecodeError::InconsistentPicture)?;
        self.cus.push(DeblockCu {
            x: cu.x0,
            y: cu.y0,
            w: cu.cb_width,
            h: cu.cb_height,
            qp_y,
            qp_c: DEBLOCK_QP_C_LEGACY, // no chroma edges are filtered
            intra: false,
            tu_y_coded: false,
            tu_cb_coded: false,
            tu_cr_coded: false,
            tu_c_res_mode: 0,
            bdpcm_luma: false,
            bdpcm_chroma: false,
            plt: false,
            ciip: false,
            ibc: false,
            num_sb: None,
            tu64: None,
            tb_split: None,
        });
        Ok(())
    }

    pub(super) fn finish_tile(
        &mut self,
        tile: Rect,
        at: impl Fn(u32, u32) -> Result<Motion>,
    ) -> Result<()> {
        let first = at(tile.x, tile.y)?;
        for y in (tile.y..tile.y + tile.height).step_by(CELL as usize) {
            for x in (tile.x..tile.x + tile.width).step_by(CELL as usize) {
                if at(x, y)? != first {
                    return Err(DecodeError::Unsupported(FILTER));
                }
            }
        }
        let mut cell = DeblockMvCell::default();
        for (list, entry) in first.into_iter().enumerate() {
            let Some(entry) = entry else { continue };
            let VvcReferenceSource::Picture { poc, .. } = entry.reference else {
                return Err(DecodeError::Unsupported(FILTER));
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
        self.tiles.push((tile, cell));
        Ok(())
    }

    pub(super) fn filter(
        self,
        walker: &CtuWalker<'_, '_>,
        frame: &mut PictureBuffer,
    ) -> Result<()> {
        let layout = walker.layout();
        let w = layout.pic_width_luma.div_ceil(CELL) as usize;
        let h = layout.pic_height_luma.div_ceil(CELL) as usize;
        let mut cells = vec![DeblockMvCell::default(); w * h];
        for (tile, cell) in self.tiles {
            let start = (tile.x / CELL) as usize;
            let end = (tile.x + tile.width).div_ceil(CELL) as usize;
            for y in tile.y / CELL..(tile.y + tile.height).div_ceil(CELL) {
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
            bit_depth: sps.bit_depth_y(),
            ctb_log2_size_y: layout.ctb_log2_size_y,
            luma_beta_offset_div2: sh.sh_luma_beta_offset_div2,
            luma_tc_offset_div2: sh.sh_luma_tc_offset_div2,
            ladf: sps.tool_flags.ladf.as_ref().map(LadfTable::from_sps),
            ..Default::default()
        };
        apply_deblocking_clipped(
            frame,
            &self.cus,
            None,
            Some(&grid),
            &params,
            VvcChromaFormat::Monochrome as u32,
            &[],
            &[],
        );
        Ok(())
    }
}
