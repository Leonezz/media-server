use oxideav_h266::{
    coding_tree::TreeType,
    ctu::{CtuCu, CtuIter, CtuWalker},
    inter::{MotionField, MotionVector, set_chroma_subsampling, set_ref_subpic_clip},
    leaf_cu::{CuPredMode, LeafCuInfo},
    reconstruct::{PictureBuffer, chroma_subsampling},
    slice_header::SliceType,
};

use super::{
    BlockMap, BlockMapError, Builder, CELL, CodingUnit, InterMotion, Mode, Rect, Result,
    Translation,
};
use crate::{
    VvcAccessUnit, VvcConfig,
    decode::{DecodeError, backend},
    output::VvcSliceReferences,
};

/// The backend exposes the single-tree CTU walk. Its row, tile, subpicture,
/// ALF and global dual-tree dispatchers are private. Never skip any of their
/// syntax or try to recover it by decoding the slice a second time.
pub(in crate::decode) fn supports_sequence(config: &VvcConfig) -> Result<()> {
    let seq = config.sequence();
    let sps = &seq.prefix;
    let ctu = 1 << (5 + sps.sps_log2_ctu_size_minus5);
    let unsupported = if seq.sps_long_term_ref_pics_flag {
        Some("long-term reference marking")
    } else if seq.sps_inter_layer_prediction_enabled_flag == Some(true) {
        Some("inter-layer prediction")
    } else if seq.subpictures.is_some() {
        Some("subpicture boundaries")
    } else if sps
        .sample_format
        .is_some_and(|fmt| fmt.sps_entropy_coding_sync_enabled_flag)
    {
        Some("wavefront parallel processing")
    } else if sps.sps_pic_height_max_in_luma_samples > ctu {
        Some("multiple CTU rows")
    } else {
        None
    };
    match unsupported {
        Some(reason) => Err(BlockMapError::Unsupported(reason)),
        None => Ok(()),
    }
}

fn prepare<T>(
    walker: &CtuWalker<'_, '_>,
    au: &VvcAccessUnit<T>,
    crop: Rect,
    budget: Option<usize>,
) -> Result<Builder> {
    let budget = budget.ok_or(BlockMapError::Disabled)?;
    if budget == 0 {
        return Err(BlockMapError::BudgetExceeded);
    }
    let config = au.config();
    supports_sequence(config)?;
    let layout = walker.layout();
    let sh = walker.slice_header();
    if au.slices().len() != 1 || !walker.pps().pps_no_pic_partition_flag {
        return Err(BlockMapError::Unsupported("tile or slice partitions"));
    }
    if sh.sh_alf_enabled_flag {
        return Err(BlockMapError::Unsupported("ALF CTU syntax"));
    }
    if sh.sh_slice_type == SliceType::I
        && walker
            .sps()
            .partition_constraints
            .qtbtt_dual_tree_intra_flag
    {
        return Err(BlockMapError::Unsupported("global dual-tree intra coding"));
    }

    let sps = &config.sequence().prefix;
    let pps = config.picture();
    let slice_qp = 26
        + pps.pps_init_qp_minus26
        + au.slices()[0]
            .controls
            .sh_qp_delta
            .or(au.picture_header().ph_qp_delta)
            .ok_or(BlockMapError::Inconsistent)?;
    if layout.pic_height_in_ctbs_y != 1
        || layout.ctb_size_y != 1 << (5 + sps.sps_log2_ctu_size_minus5)
        || walker.slice_qp_y().0 != slice_qp
    {
        return Err(BlockMapError::Inconsistent);
    }
    Builder::new(
        layout.pic_width_luma,
        layout.pic_height_luma,
        layout.ctb_size_y,
        crop,
        budget,
    )
}

/// One pass only. Any collection failure drops the complete observation
/// while the walker still finishes every CU, slice and loop filter.
pub(in crate::decode) struct Capture(Result<Builder>);

impl Capture {
    pub(in crate::decode) fn new<T>(
        walker: &CtuWalker<'_, '_>,
        au: &VvcAccessUnit<T>,
        crop: Rect,
        budget: Option<usize>,
    ) -> Self {
        Self(prepare(walker, au, crop, budget))
    }

    pub(in crate::decode) fn decode_slice(
        &mut self,
        walker: &mut CtuWalker<'_, '_>,
        frame: &mut PictureBuffer,
        references: &VvcSliceReferences<()>,
    ) -> std::result::Result<(), DecodeError> {
        if self.0.is_err() {
            return walker.decode_picture_into(frame).map_err(backend);
        }

        // One slice, one tile, one row. The initial neighbour stores, empty
        // HMVP tables and fresh IBC buffer already have the row-start state.
        // No subset/tile termination or WPP context transfer occurs (§7.3.11.1).
        // Restore the backend's per-thread sampling state even after a different
        // format or subpicture was decoded on this worker.
        set_ref_subpic_clip(None);
        let (sw, sh) = chroma_subsampling(u32::from(walker.sps().sps_chroma_format_idc));
        set_chroma_subsampling(sw as u32, sh as u32);
        let layout = *walker.layout();
        for ctu in CtuIter::raster(&layout) {
            walker.decode_sao_for_ctu(&ctu).map_err(backend)?;
            let (cus, infos, residuals) = walker.decode_ctu_full(&ctu).map_err(backend)?;
            if cus.len() != infos.len() || cus.len() != residuals.len() {
                return Err(DecodeError::InconsistentPicture);
            }
            for ((cu, info), residual) in cus.iter().zip(&infos).zip(&residuals) {
                walker
                    .reconstruct_leaf_cu(cu, info, residual, frame)
                    .map_err(backend)?;
                if info.tree != TreeType::DualTreeChroma
                    && let Ok(builder) = &mut self.0
                {
                    let recorded = leaf(walker, cu, info, references).and_then(|unit| {
                        if unit.ctu_address != ctu.ctu_addr_rs {
                            return Err(BlockMapError::Inconsistent);
                        }
                        builder.push(unit)
                    });
                    if let Err(error) = recorded {
                        self.0 = Err(error);
                    }
                }
            }
        }
        Ok(())
    }

    pub(in crate::decode) fn finish(self) -> Result<BlockMap> {
        self.0.and_then(Builder::finish)
    }
}

fn leaf(
    walker: &CtuWalker<'_, '_>,
    ctu_cu: &CtuCu,
    info: &LeafCuInfo,
    references: &VvcSliceReferences<()>,
) -> Result<CodingUnit> {
    let cu = ctu_cu.cu;
    if (cu.x, cu.y, cu.w, cu.h) != (info.x0, info.y0, info.cb_width, info.cb_height) {
        return Err(BlockMapError::Inconsistent);
    }
    let rect = Rect {
        x: cu.x,
        y: cu.y,
        width: cu.w,
        height: cu.h,
    };
    let mode = match info.pred_mode {
        CuPredMode::Intra => Mode::Intra,
        CuPredMode::Inter => Mode::Inter,
        CuPredMode::Ibc => Mode::Ibc,
        CuPredMode::Plt => Mode::Palette,
    };
    let intra_mode = if mode == Mode::Intra && !info.intra_mip_flag {
        if info.intra_pred_mode_y > 66 {
            return Err(BlockMapError::Inconsistent);
        }
        Some(info.intra_pred_mode_y as u8)
    } else {
        None
    };
    // The CTU walk has applied §8.7.1 (1120), including QG inheritance
    // and wrapping. Its effective delta is relative to SliceQpY, not the
    // signed value originally signalled in transform_unit().
    let slice_qp = walker.slice_qp_y().0;
    let qp = slice_qp
        .checked_add(info.cu_qp_delta_val)
        .ok_or(BlockMapError::Inconsistent)?;
    let range = -6 * (walker.sps().sps_bitdepth_minus8 as i32)..=63;
    if !range.contains(&slice_qp) || !range.contains(&qp) {
        return Err(BlockMapError::Inconsistent);
    }
    Ok(CodingUnit {
        rect,
        ctu_address: ctu_cu.ctu_addr_rs,
        slice_index: 0,
        mode,
        skip: info.inter.cu_skip_flag,
        merge: info.inter.general_merge_flag,
        qp_y: qp as i8,
        slice_qp_y: slice_qp as i8,
        intra_mode,
        qt_depth: u8::try_from(cu.cqt_depth).map_err(|_| BlockMapError::Inconsistent)?,
        mtt_depth: u8::try_from(cu.mtt_depth).map_err(|_| BlockMapError::Inconsistent)?,
        motion: motion(walker.motion_field(), rect, info, references)?,
    })
}

fn motion(
    field: &MotionField,
    rect: Rect,
    info: &LeafCuInfo,
    references: &VvcSliceReferences<()>,
) -> Result<InterMotion> {
    if info.pred_mode != CuPredMode::Inter {
        return Ok(InterMotion::NotInter);
    }
    let inter = &info.inter;
    if inter.merge_data.gpm_flag {
        return Ok(InterMotion::Geometric);
    }
    if inter.merge_data.merge_subblock_flag || inter.non_merge.inter_affine_flag {
        return Ok(InterMotion::Subblock);
    }

    // Read after reconstruction so merge and AMVP indices have been
    // resolved. Do not assign a representative vector to a non-uniform CU.
    let first = field.get_at_luma(rect.x as i32, rect.y as i32);
    if !first.available || !first.mode_inter || !(first.pred_flag_l0 || first.pred_flag_l1) {
        return Err(BlockMapError::Inconsistent);
    }
    for dy in (0..rect.height).step_by(CELL as usize) {
        for dx in (0..rect.width).step_by(CELL as usize) {
            if field.get_at_luma((rect.x + dx) as i32, (rect.y + dy) as i32) != first {
                return Err(BlockMapError::Inconsistent);
            }
        }
    }
    let select = |list: usize, used: bool, idx: i32, mv: MotionVector| {
        if !used {
            return Ok(None);
        }
        let ref_idx = u8::try_from(idx).map_err(|_| BlockMapError::Inconsistent)?;
        let binding = references.lists[list]
            .get(usize::from(ref_idx))
            .filter(|r| r.active && r.source.poc().is_some())
            .ok_or(BlockMapError::Inconsistent)?;
        Ok(Some(Translation {
            ref_idx,
            reference: binding.source,
            dx_16: mv.x,
            dy_16: mv.y,
        }))
    };
    Ok(InterMotion::Translational([
        select(0, first.pred_flag_l0, first.ref_idx_l0, first.mv_l0)?,
        select(1, first.pred_flag_l1, first.ref_idx_l1, first.mv_l1)?,
    ]))
}
