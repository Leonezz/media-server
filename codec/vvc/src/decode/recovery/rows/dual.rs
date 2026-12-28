//! H.266 V4 §§7.3.11.2, 8.4.4. Global dual trees share one arithmetic
//! stream and context bank but maintain separate split neighbourhoods.

use oxideav_h266::{
    leaf_cu::{InterTu, IspSplitType, derive_tu_c_res_mode},
    reconstruct::chroma_subsampling,
    residual::{
        decode_tb_coefficients_opts, decode_ts_tb_coefficients_range, read_cu_chroma_qp_offset,
        read_transform_skip_flag, read_tu_cb_coded_flag, read_tu_cr_coded_flag,
        read_tu_joint_cbcr_residual_flag,
    },
    transform::{TbTile, transform_tree_tiles},
};

use super::{
    Branch, Cu, CuPredMode, CuToolFlags, DecodeError, INTRA_PLANAR, LeafCuInfo, LeafCuReader,
    LeafCuResidual, Leaves, Modes, Neighbours, Reader, Result, Split, SplitConstraints, backend,
};

pub(super) struct Chroma {
    pub(super) splits: SplitConstraints,
    pub(super) neighbours: Neighbours,
}

// CclmEnabled for a chroma leaf. At most the first two chroma splits
// in each 64x64 region matter. Each horizontal half has its own decision.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Cclm {
    Disabled,
    Enabled,
    Root64,
    HorizontalHalf,
}

impl Cclm {
    fn for_luma(root: Cu, first: Cu, isp: IspSplitType) -> Self {
        if root.w < 64 {
            Self::Enabled
        } else if first.cqt_depth > root.cqt_depth
            || (first.w == 64 && first.h == 64 && isp == IspSplitType::NoSplit)
        {
            Self::Root64
        } else {
            Self::Disabled
        }
    }

    pub(super) fn split(self, split: Split) -> Self {
        match (self, split) {
            (Self::Root64, Split::Qt) | (Self::HorizontalHalf, Split::Bt(true)) => Self::Enabled,
            (Self::Root64, Split::Bt(false)) => Self::HorizontalHalf,
            (Self::Root64 | Self::HorizontalHalf, _) => Self::Disabled,
            _ => self,
        }
    }
}

impl Reader<'_, '_> {
    // §§7.3.11.5, 8.4.4, 8.7.1. The entire chroma CU shares one
    // prediction mode and the luma QP at its centre, including when
    // the transform tree has several leaves.
    pub(super) fn read_chroma(
        &mut self,
        mut tools: CuToolFlags,
        info: &mut LeafCuInfo,
        residual: &mut LeafCuResidual,
        modes: Modes,
        cclm: bool,
    ) -> Result<()> {
        let (w, h) = (info.cb_width, info.cb_height);
        if info.x0 + w > self.splits.pic_w || info.y0 + h > self.splits.pic_h {
            return Err(DecodeError::InconsistentPicture);
        }
        let centre = self.neighbours.index(info.x0 + w / 2, info.y0 + h / 2);
        let cell = self.neighbours.cells[centre];
        // §8.4.3 uses DC when the collocated luma CU uses IBC.
        let luma = match cell.mode.pred_mode {
            Some(CuPredMode::Ibc) => oxideav_h266::leaf_cu::INTRA_DC,
            Some(CuPredMode::Intra) if cell.mode.mip => INTRA_PLANAR,
            Some(CuPredMode::Intra) => cell.mode.intra_pred_mode_y,
            _ => return Err(DecodeError::InconsistentPicture),
        };

        // The public dual-tree entry reads the mode followed by one
        // TU. At MaxTbSizeY 32 use it for the first actual TU. The
        // original CU size excludes lfnst_idx and a 64x64 region
        // contains at most four TUs. Palette and BDPCM would change
        // the syntax preceding the transform tree.
        let tiles = if w.max(h) > tools.max_tb_size_y {
            if self.chroma.is_none()
                || tools.palette
                || tools.bdpcm
                || tools.max_tb_size_y != 32
                || w.max(h) > 64
            {
                return Err(DecodeError::Unsupported("chroma transform tree"));
            }
            tools.lfnst_enabled = false;
            transform_tree_tiles(w, h, tools.max_tb_size_y)
        } else {
            Vec::new()
        };
        if let Some(first) = tiles.first() {
            info.cb_width = first.w;
            info.cb_height = first.h;
        }
        LeafCuReader::new(&mut self.arith, &mut self.ctx.leaf, tools)
            .with_tree_type(info.tree)
            .with_mode_type(modes as u8)
            .decode_dual_chroma(info, residual, luma, tools.cclm_enabled && cclm)
            .map_err(backend)?;
        info.cu_qp_delta_val = i32::from(cell.qp_delta);
        info.cb_width = w;
        info.cb_height = h;
        if let Some((first, rest)) = tiles.split_first() {
            residual.inter_tus.reserve_exact(tiles.len());
            residual.inter_tus.push(InterTu {
                x: first.x,
                y: first.y,
                w: first.w,
                h: first.h,
                tu_cb_coded: info.tu_cb_coded_flag,
                tu_cr_coded: info.tu_cr_coded_flag,
                joint_cbcr: std::mem::take(&mut info.tu_joint_cbcr_residual_flag),
                tu_c_res_mode: std::mem::take(&mut info.tu_c_res_mode),
                transform_skip_cb: std::mem::take(&mut info.transform_skip_cb),
                transform_skip_cr: std::mem::take(&mut info.transform_skip_cr),
                cb_levels: std::mem::take(&mut residual.cb_levels),
                cr_levels: std::mem::take(&mut residual.cr_levels),
                ..InterTu::default()
            });
            for &tile in rest {
                let tu = self.chroma_tu(&tools, info, tile)?;
                info.tu_cb_coded_flag |= tu.tu_cb_coded;
                info.tu_cr_coded_flag |= tu.tu_cr_coded;
                residual.inter_tus.push(tu);
            }
        }
        Ok(())
    }

    // §7.3.11.10. Continue the same residual contexts, including the
    // once-per-group chroma offset gate. Joint CbCr with both CBFs
    // uses the Cb residual only.
    fn chroma_tu(
        &mut self,
        tools: &CuToolFlags,
        info: &mut LeafCuInfo,
        tile: TbTile,
    ) -> Result<InterTu> {
        let arith = &mut self.arith;
        let ctx = &mut self.ctx.leaf.residual;
        let cb = read_tu_cb_coded_flag(arith, ctx, false).map_err(backend)?;
        let cr = read_tu_cr_coded_flag(arith, ctx, false, cb).map_err(backend)?;
        let mut tu = InterTu {
            x: tile.x,
            y: tile.y,
            w: tile.w,
            h: tile.h,
            tu_cb_coded: cb,
            tu_cr_coded: cr,
            ..InterTu::default()
        };
        if !cb && !cr {
            return Ok(tu);
        }
        if tools.cu_chroma_qp_offset_enabled
            && !tools.cu_chroma_qp_offset_already_coded
            && !info.cu_chroma_qp_offset_read
        {
            (info.cu_chroma_qp_offset_flag, info.cu_chroma_qp_offset_idx) =
                read_cu_chroma_qp_offset(arith, ctx, tools.chroma_qp_offset_list_len_minus1)
                    .map_err(backend)?;
            info.cu_chroma_qp_offset_read = true;
        }
        tu.joint_cbcr = tools.joint_cbcr_enabled
            && read_tu_joint_cbcr_residual_flag(arith, ctx, cb, cr).map_err(backend)?;
        tu.tu_c_res_mode = derive_tu_c_res_mode(tu.joint_cbcr, cb, cr);
        if cb {
            (tu.transform_skip_cb, tu.cb_levels) = self.chroma_levels(tools, tile, 1)?;
        }
        if cr && !(cb && tu.joint_cbcr) {
            (tu.transform_skip_cr, tu.cr_levels) = self.chroma_levels(tools, tile, 2)?;
        }
        Ok(tu)
    }

    fn chroma_levels(
        &mut self,
        tools: &CuToolFlags,
        tile: TbTile,
        component: u32,
    ) -> Result<(bool, Vec<i32>)> {
        let arith = &mut self.arith;
        let ctx = &mut self.ctx.leaf.residual;
        // §7.3.11.10. Transform splits are in luma units. The
        // transform-skip gate and residual dimensions use this plane.
        let (sw, sh) = chroma_subsampling(tools.chroma_format_idc);
        let (w, h) = (tile.w as usize / sw, tile.h as usize / sh);
        let skip = tools.transform_skip_enabled
            && w.max(h) <= tools.max_ts_size as usize
            && read_transform_skip_flag(arith, ctx, component).map_err(backend)?;
        let levels = if skip && !tools.ts_residual_coding_disabled {
            decode_ts_tb_coefficients_range(
                arith,
                ctx,
                w,
                h,
                component,
                tools.ts_residual_coding_rice_idx,
                false,
                tools.rc_opts.log2_transform_range,
            )
            .map_err(backend)?
        } else {
            decode_tb_coefficients_opts(arith, ctx, w, h, component, tools.rc_opts)
                .map_err(backend)?
                .0
        };
        Ok((skip, levels))
    }

    pub(super) fn read_dual(&mut self, root: Cu, out: &mut Leaves) -> Result<()> {
        // At CTU size 128 the top-level QT is implicit. Process both
        // trees in one quadrant before advancing to the next quadrant.
        let size = root.w.min(64);
        for y in (root.y..(root.y + root.h).min(self.splits.pic_h)).step_by(size as usize) {
            for x in (root.x..(root.x + root.w).min(self.splits.pic_w)).step_by(size as usize) {
                let node = Cu {
                    x,
                    y,
                    w: size,
                    h: size,
                    cqt_depth: u32::from(root.w > 64),
                    mtt_depth: 0,
                };
                let index = out.0.len();
                self.visit(node, 0, None, Branch::Luma, out)?;
                // The first luma leaf always contains (xCb64, yCb64).
                let first = out.0.get(index).ok_or(DecodeError::InconsistentPicture)?;
                let info = out.1.get(index).ok_or(DecodeError::InconsistentPicture)?;
                let cclm = Cclm::for_luma(node, first.cu, info.isp_split);
                self.visit(node, 0, None, Branch::Chroma(cclm), out)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cclm_combines_luma_isp_and_chroma_split_history_within_one_region() {
        let root = Cu {
            x: 64,
            y: 64,
            w: 64,
            h: 64,
            cqt_depth: 1,
            mtt_depth: 0,
        };
        let qt = Cu {
            w: 32,
            h: 32,
            cqt_depth: 2,
            ..root
        };
        let bt = Cu {
            w: 32,
            mtt_depth: 1,
            ..root
        };
        let isp = IspSplitType::HorSplit;
        let none = IspSplitType::NoSplit;
        // Even if the chroma root takes a QT split, an unsplit luma
        // block with ISP or an initial luma MTT suppresses the CCLM flag.
        for disabled in [
            Cclm::for_luma(root, root, isp),
            Cclm::for_luma(root, bt, none),
        ] {
            assert!(disabled == Cclm::Disabled);
            assert!(disabled.split(Split::Qt) == Cclm::Disabled);
        }
        for allowed in [
            Cclm::for_luma(root, root, none),
            Cclm::for_luma(root, qt, isp),
        ] {
            assert!(allowed == Cclm::Root64);
            assert!(allowed.split(Split::Qt).split(Split::Tt(true)) == Cclm::Enabled);
            assert!(allowed.split(Split::Tt(false)) == Cclm::Disabled);
            assert!(allowed.split(Split::Bt(true)) == Cclm::Disabled);
            let half = allowed.split(Split::Bt(false));
            assert!(half == Cclm::HorizontalHalf);
            assert!(half.split(Split::Bt(true)) == Cclm::Enabled);
            assert!(half.split(Split::Bt(false)) == Cclm::Disabled);
            assert!(half.split(Split::Tt(true)) == Cclm::Disabled);
        }
        // At CTU size 32 the above split constraints do not apply.
        let small = Cu { cqt_depth: 0, ..qt };
        assert!(Cclm::for_luma(small, small, isp).split(Split::Bt(true)) == Cclm::Enabled);
    }
}
