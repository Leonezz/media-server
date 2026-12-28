//! H.266 V4 §§6.4.4, 8.3.3 and 8.5.2.2–7 and 8.5.2.9–10. The public prediction walker
//! lacks both the WPP upper-right boundary and long-term ILRP marking.
//! Derive the actual motion before updating the motion field, HMVP and DBF.
use super::{DecodeError, Result, Sampler, VvcReferenceTarget, VvcSliceReferences};
use crate::{decode::diff_pic_order_cnt, output::VvcReferenceBinding};
use oxideav_h266::{
    amvp::{
        AmvpRefContext, MAX_MVP_CAND, RefList, SpatialMvpCandidate, build_mvp_cand_list,
        derive_final_mv, derive_hmvp_mvp_candidates, derive_spatial_mvp_candidates, round_mv_amvr,
        select_mvp,
    },
    amvr::AmvrShift,
    coding_tree::TreeType,
    ctu::CtuWalker,
    inter::{
        MotionField, MotionVector, MvField, NonMergeInterData, SpatialMergeCandidate,
        apply_mmvd_to_base_with_poc, build_merge_cand_list, build_merge_cand_list_b,
        derive_mmvd_offset, derive_spatial_merge_candidates,
    },
    leaf_cu::{CuPredMode, InterPredDir, LeafCuInfo},
    slice_header::SliceType,
};

impl Sampler<'_> {
    pub(super) fn mmvd_input<R: Copy>(
        &self,
        walker: &CtuWalker<'_, '_>,
        info: &LeafCuInfo,
        refs: &VvcSliceReferences<R>,
    ) -> Result<Option<(LeafCuInfo, MvField)>> {
        let merge = &info.inter.merge_data;
        if info.pred_mode != CuPredMode::Inter
            || !info.inter.general_merge_flag
            || !merge.mmvd_merge_flag
            || info.tree != TreeType::SingleTree
            || merge.ciip_flag
            || merge.gpm_flag
            || merge.merge_subblock_flag
            || refs.collocated.is_some()
            || walker.slice_header().sh_slice_type != SliceType::B
            || !refs
                .lists
                .iter()
                .flatten()
                .any(|r| r.active && matches!(r.target, VvcReferenceTarget::InterLayer { .. }))
        {
            return Ok(None);
        }
        let mut field = merge_base(walker, info, refs, None)?;
        if !field.pred_flag_l0 || !field.pred_flag_l1 {
            return Ok(None);
        }
        let target = |list, idx| {
            active(refs, list, idx)
                .map(|r| r.target)
                .ok_or(DecodeError::MissingReference)
        };
        let ilrp0 = match (target(0, field.ref_idx_l0)?, target(1, field.ref_idx_l1)?) {
            (VvcReferenceTarget::InterLayer { .. }, VvcReferenceTarget::ShortTerm(_)) => true,
            (VvcReferenceTarget::ShortTerm(_), VvcReferenceTarget::InterLayer { .. }) => false,
            _ => return Ok(None),
        };
        // §8.5.2.7 (561, 562, 569–572, 579, 580). The STRP gets
        // the raw offset and the zero-distance long-term ILRP its inverse.
        let delta = derive_mmvd_offset(
            merge.mmvd_distance_idx,
            merge.mmvd_direction_idx,
            self.mmvd_fullpel,
        );
        mixed_offsets(&mut field, delta, ilrp0);
        finish_merge(&mut field, info);
        project(
            walker,
            info,
            refs,
            field,
            "mixed inter-layer MMVD precision",
        )
    }

    // §6.4.4. Only B0 can lie beyond this WPP column for a translational
    // CU. Its position (xCb + cbWidth, yCb - 1) reaches an already
    // decoded neighbour exactly at the CTU's top-right corner.
    pub(in crate::decode) fn wavefront_input<R: Copy>(
        &self,
        walker: &CtuWalker<'_, '_>,
        info: &LeafCuInfo,
        refs: &VvcSliceReferences<R>,
        current_poc: i32,
    ) -> Result<Option<(LeafCuInfo, MvField)>> {
        if walker.slice_header().sh_slice_type == SliceType::I {
            return Err(DecodeError::Unsupported("WPP row prediction"));
        }
        match info.pred_mode {
            CuPredMode::Intra => return Ok(None),
            CuPredMode::Inter => {}
            // §8.6.2.2 uses A1, B1 and row-local block-vector history.
            // IBC never consults the excluded above-right candidate B0.
            CuPredMode::Ibc => return Ok(None),
            CuPredMode::Plt => {
                return Err(DecodeError::Unsupported("WPP prediction mode"));
            }
        }
        let size = walker.layout().ctb_size_y;
        if !info.y0.is_multiple_of(size) || !(info.x0 + info.cb_width).is_multiple_of(size) {
            return Ok(None);
        }
        let temporal = || self.wavefront_temporal(walker, info, refs, current_poc);
        if !info.inter.general_merge_flag {
            let corrections = above_right_changes(
                walker.motion_field(),
                info,
                refs,
                walker.slice_header().sh_slice_type,
            )?;
            if corrections == [None; 2] {
                return Ok(None);
            }
            return match temporal()? {
                Some(t) => t.amvp(walker, info, corrections, "WPP AMVP precision"),
                None => wavefront_amvp(walker, info, refs, corrections),
            };
        }
        let merge = &info.inter.merge_data;
        if info.tree != TreeType::SingleTree
            || merge.ciip_flag
            || merge.gpm_flag
            || merge.merge_subblock_flag
        {
            return Err(DecodeError::Unsupported("WPP above-right merge mode"));
        }
        let mut candidates = spatial(walker, info);
        if !remove_above_right(
            &mut candidates,
            merge.merge_idx,
            walker.motion_field(),
            (info.x0, info.y0),
        ) {
            return Ok(None);
        }
        let temporal = temporal()?;
        let col = match &temporal {
            Some(t) => t.wavefront_merge(walker.slice_header().sh_slice_type == SliceType::B)?,
            None => None,
        };
        let mut field = choose_merge(walker, info, refs, &candidates, col)?;
        if walker.slice_header().sh_slice_type == SliceType::P {
            if !field.pred_flag_l0 || field.pred_flag_l1 {
                return Err(DecodeError::InconsistentPicture);
            }
            // The backend's P-slice zero padding leaves this slot at 0.
            field.ref_idx_l1 = -1;
        }
        if merge.mmvd_merge_flag {
            let delta = derive_mmvd_offset(
                merge.mmvd_distance_idx,
                merge.mmvd_direction_idx,
                self.mmvd_fullpel,
            );
            field = refine_mmvd(refs, current_poc, field, delta, false)?
                .ok_or(DecodeError::InconsistentPicture)?;
        }
        finish_merge(&mut field, info);
        match temporal {
            Some(t) => t.dispatch(walker, info, field, "WPP merge precision"),
            None => project(walker, info, refs, field, "WPP merge precision"),
        }
    }
}

fn wavefront_amvp<R: Copy>(
    walker: &CtuWalker<'_, '_>,
    info: &LeafCuInfo,
    refs: &VvcSliceReferences<R>,
    corrections: [Option<SpatialMvpCandidate>; 2],
) -> Result<Option<(LeafCuInfo, MvField)>> {
    let poc = |list, index| active(refs, list, index)?.source.poc();
    let field = amvp_field(info, |list, index, shift, flag| {
        let ctx = AmvpRefContext {
            list: if list == 0 { RefList::L0 } else { RefList::L1 },
            current_ref_poc: poc(list, index).ok_or(DecodeError::MissingReference)?,
            poc_of_l0_ref: &|i| poc(0, i),
            poc_of_l1_ref: &|i| poc(1, i),
        };
        let spatial = derive_spatial_mvp_candidates(
            info.x0 as i32,
            info.y0 as i32,
            info.cb_width as i32,
            info.cb_height as i32,
            walker.motion_field(),
            &ctx,
        );
        let history = derive_hmvp_mvp_candidates(walker.hmvp_table(), &ctx, shift, MAX_MVP_CAND);
        Ok(select_pair(
            spatial,
            corrections[list],
            [None; 2],
            &history,
            shift,
            flag,
        ))
    })?;
    let Some(field) = field else { return Ok(None) };
    project(walker, info, refs, field, "WPP AMVP precision")
}

// §§8.5.2.9–10. For each list, return a replacement B candidate
// only when excluding B0 changes the group. A missing B1 and B2
// yields an unavailable candidate, distinct from an unchanged one.
fn above_right_changes<R: Copy>(
    motion: &MotionField,
    info: &LeafCuInfo,
    refs: &VvcSliceReferences<R>,
    slice: SliceType,
) -> Result<[Option<SpatialMvpCandidate>; 2]> {
    let mode = &info.inter.non_merge;
    let bi = slice == SliceType::B;
    if info.tree != TreeType::SingleTree
        || (!bi && mode.pred_dir != InterPredDir::PredL0)
        || mode.inter_affine_flag
    {
        return Err(DecodeError::Unsupported("WPP above-right AMVP"));
    }
    let poc = |list, idx| {
        active(refs, list, idx)
            .and_then(|r| r.source.poc())
            .ok_or(DecodeError::MissingReference)
    };
    let x = info.x0 as i32;
    let right = x + info.cb_width as i32;
    let y = info.y0 as i32 - 1;
    let check = |list: usize, index| -> Result<Option<SpatialMvpCandidate>> {
        let target = poc(list, index)?;
        let at = |x| -> Result<Option<MotionVector>> {
            let n = motion.get_at_luma(x, y);
            if !n.available || !n.mode_inter {
                return Ok(None);
            }
            if !(n.pred_flag_l0 || n.pred_flag_l1) || (!bi && n.pred_flag_l1) {
                return Err(DecodeError::InconsistentPicture);
            }
            let entries = [
                (n.pred_flag_l0, n.ref_idx_l0, n.mv_l0),
                (n.pred_flag_l1, n.ref_idx_l1, n.mv_l1),
            ];
            for candidate in [list, 1 - list] {
                let (used, idx, mv) = entries[candidate];
                if used && poc(candidate, idx)? == target {
                    return Ok(Some(mv));
                }
            }
            Ok(None)
        };
        let Some(b0) = at(right)? else {
            return Ok(None);
        };
        let surviving = match at(right - 1)? {
            Some(b1) => Some(b1),
            None => at(x - 1)?,
        };
        Ok((surviving != Some(b0)).then_some(SpatialMvpCandidate {
            available: surviving.is_some(),
            mv: surviving.unwrap_or(MotionVector::ZERO),
        }))
    };
    let mut changes = [None; 2];
    if mode.pred_dir != InterPredDir::PredL1 {
        changes[0] = check(0, mode.ref_idx_l0)?;
    }
    if mode.pred_dir != InterPredDir::PredL0 {
        changes[1] = check(1, mode.ref_idx_l1)?;
    }
    Ok(changes)
}

// §§8.5.2.9–10. Redo both lists from the same unmodified motion and
// HMVP state. The A/B test after AMVR rounding determines whether a
// temporal candidate may enter and how many history slots remain.
pub(super) fn select_pair(
    [a, b]: [SpatialMvpCandidate; 2],
    above: Option<SpatialMvpCandidate>,
    temporal: [Option<MotionVector>; 2],
    history: &[MotionVector],
    shift: AmvrShift,
    flag: u32,
) -> [MotionVector; 2] {
    let select = |upper, col: Option<MotionVector>| {
        let spatial = [a, upper].map(|mut e| {
            e.mv = round_mv_amvr(e.mv, shift);
            e
        });
        let col = col.map(|v| round_mv_amvr(v, shift));
        select_mvp(&build_mvp_cand_list(spatial, col, history), flag)
    };
    [
        select(b, temporal[0]),
        select(above.unwrap_or(b), temporal[1]),
    ]
}

// §§8.5.2.1, 8.5.2.8. Fold the actual selected predictor and the
// original MVD at the signalled resolution, once per used list.
pub(super) fn amvp_field(
    info: &LeafCuInfo,
    mut predictors: impl FnMut(usize, i32, AmvrShift, u32) -> Result<[MotionVector; 2]>,
) -> Result<Option<MvField>> {
    let nm = &info.inter.non_merge;
    let mut field = MvField {
        available: true,
        mode_inter: true,
        pred_flag_l0: !matches!(nm.pred_dir, InterPredDir::PredL1),
        pred_flag_l1: !matches!(nm.pred_dir, InterPredDir::PredL0),
        ref_idx_l0: nm.ref_idx_l0,
        ref_idx_l1: nm.ref_idx_l1,
        cu_skip_flag: info.inter.cu_skip_flag,
        mv_l0: MotionVector::ZERO,
        mv_l1: MotionVector::ZERO,
        bcw_idx: nm.bcw_idx,
        hpel_if_idx: u8::from(nm.amvr_shift.value() == 3),
    };
    let mut changed = false;
    let mut derive = |l, idx, flag, mvd| {
        let [native, actual] = predictors(l, idx, nm.amvr_shift, flag)?;
        changed |= native != actual;
        Ok::<_, DecodeError>(derive_final_mv(actual, mvd, nm.amvr_shift))
    };
    if field.pred_flag_l0 {
        field.mv_l0 = derive(0, nm.ref_idx_l0, nm.mvp_l0_flag, nm.mvd_l0)?;
    } else {
        field.ref_idx_l0 = -1;
    }
    if field.pred_flag_l1 {
        field.mv_l1 = derive(1, nm.ref_idx_l1, nm.mvp_l1_flag, nm.mvd_l1)?;
    } else {
        field.ref_idx_l1 = -1;
    }
    Ok(changed.then_some(field))
}

// Equation (481) orders the spatial candidates B1, A1, B0, A0, B2.
// Removing B0 leaves the initial prefix and its selected index intact.
fn remove_above_right(
    candidates: &mut [SpatialMergeCandidate; 5],
    index: u32,
    motion: &MotionField,
    (x, y): (u32, u32),
) -> bool {
    let [b1, a1, b0, a0, b2] = candidates;
    if !b0.available || index < u32::from(b1.available) + u32::from(a1.available) {
        return false;
    }
    if b1.available && a1.available && a0.available {
        // §8.5.2.3 suppresses B2 when all four earlier candidates
        // survived. Recheck the original neighbour after excluding B0.
        // At the CTU top edge B2 is in the previous row, necessarily
        // outside this parallel merge region (Log2ParMrgLevel <=
        // CtbLog2SizeY). A1 and B1 both retain their raw motion.
        let field = motion.get_at_luma(x as i32 - 1, y as i32 - 1);
        let used = |m: MvField| {
            [
                m.pred_flag_l0.then_some((m.ref_idx_l0, m.mv_l0)),
                m.pred_flag_l1.then_some((m.ref_idx_l1, m.mv_l1)),
            ]
        };
        if field.available
            && field.mode_inter
            && used(field) != used(a1.field)
            && used(field) != used(b1.field)
        {
            *b2 = SpatialMergeCandidate {
                available: true,
                field,
            };
        }
    }
    *b0 = SpatialMergeCandidate {
        available: false,
        field: MvField::UNAVAILABLE,
    };
    true
}

pub(super) fn active<R>(
    refs: &VvcSliceReferences<R>,
    list: usize,
    idx: i32,
) -> Option<&VvcReferenceBinding<R>> {
    refs.lists[list]
        .get(usize::try_from(idx).ok()?)
        .filter(|r| r.active)
}

pub(super) fn projection_shift(info: &LeafCuInfo, field: MvField) -> AmvrShift {
    if info.inter.general_merge_flag {
        AmvrShift::for_inter(field.hpel_if_idx == 1, 0)
    } else {
        info.inter.non_merge.amvr_shift
    }
}

fn project<R: Copy>(
    walker: &CtuWalker<'_, '_>,
    info: &LeafCuInfo,
    refs: &VvcSliceReferences<R>,
    field: MvField,
    precision: &'static str,
) -> Result<Option<(LeafCuInfo, MvField)>> {
    // Match the walker's shared translational reconstruction step.
    // Only this dispatch changes. Keep the true syntax for every
    // other operation, including the residual and block map.
    let shift = projection_shift(info, field);
    let mvd = |list: RefList, index: i32, mv| {
        let poc = |list, idx| active(refs, list, idx)?.source.poc();
        let ctx = AmvpRefContext {
            list,
            current_ref_poc: poc(usize::from(list == RefList::L1), index)
                .ok_or(DecodeError::MissingReference)?,
            poc_of_l0_ref: &|i| poc(0, i),
            poc_of_l1_ref: &|i| poc(1, i),
        };
        difference(walker, info, &ctx, shift, mv, precision)
    };
    dispatch(info, field, shift, mvd)
}

pub(super) fn dispatch(
    info: &LeafCuInfo,
    field: MvField,
    shift: AmvrShift,
    mvd: impl Fn(RefList, i32, MotionVector) -> Result<MotionVector>,
) -> Result<Option<(LeafCuInfo, MvField)>> {
    let mut dispatch = *info;
    dispatch.inter.general_merge_flag = false;
    dispatch.inter.non_merge = NonMergeInterData {
        pred_dir: match (field.pred_flag_l0, field.pred_flag_l1) {
            (true, true) => InterPredDir::PredBi,
            (true, false) => InterPredDir::PredL0,
            (false, true) => InterPredDir::PredL1,
            (false, false) => return Err(DecodeError::InconsistentPicture),
        },
        ref_idx_l0: field.ref_idx_l0,
        ref_idx_l1: field.ref_idx_l1,
        mvd_l0: if field.pred_flag_l0 {
            mvd(RefList::L0, field.ref_idx_l0, field.mv_l0)?
        } else {
            MotionVector::ZERO
        },
        mvd_l1: if field.pred_flag_l1 {
            mvd(RefList::L1, field.ref_idx_l1, field.mv_l1)?
        } else {
            MotionVector::ZERO
        },
        amvr_shift: shift,
        bcw_idx: field.bcw_idx,
        ..Default::default()
    };
    Ok(Some((dispatch, field)))
}

pub(super) fn spatial(walker: &CtuWalker<'_, '_>, info: &LeafCuInfo) -> [SpatialMergeCandidate; 5] {
    derive_spatial_merge_candidates(
        info.x0 as i32,
        info.y0 as i32,
        info.cb_width as i32,
        info.cb_height as i32,
        walker.motion_field(),
        walker.sps().tool_flags.log2_parallel_merge_level_minus2 + 2,
    )
}

pub(super) fn merge_base<R>(
    walker: &CtuWalker<'_, '_>,
    info: &LeafCuInfo,
    refs: &VvcSliceReferences<R>,
    temporal: Option<MvField>,
) -> Result<MvField> {
    // Reuse the walker's spatial-neighbour and history candidates before
    // reconstructing this leaf. Both lists retain their original order.
    choose_merge(walker, info, refs, &spatial(walker, info), temporal)
}

fn choose_merge<R>(
    walker: &CtuWalker<'_, '_>,
    info: &LeafCuInfo,
    refs: &VvcSliceReferences<R>,
    spatial: &[SpatialMergeCandidate; 5],
    temporal: Option<MvField>,
) -> Result<MvField> {
    merge_candidates(walker, refs, spatial, temporal)
        .get(info.inter.merge_data.merge_idx as usize)
        .copied()
        .ok_or(DecodeError::InconsistentPicture)
}

pub(super) fn merge_candidates<R>(
    walker: &CtuWalker<'_, '_>,
    refs: &VvcSliceReferences<R>,
    spatial: &[SpatialMergeCandidate; 5],
    temporal: Option<MvField>,
) -> Vec<MvField> {
    let [l0, l1] = refs
        .lists
        .each_ref()
        .map(|l| l.iter().filter(|r| r.active).count());
    let bi = walker.slice_header().sh_slice_type == SliceType::B;
    let build = if bi {
        build_merge_cand_list_b
    } else {
        build_merge_cand_list
    };
    let count = if bi { l0.min(l1) } else { l0 };
    build(
        spatial,
        walker.cu_tool_flags().max_num_merge_cand,
        temporal,
        Some(walker.hmvp_table()),
        count as u32,
    )
}

// §§8.3.1 (208), 8.5.2.7. Use the selected slots and the full POC.
// An unchanged base needs correction only for mixed ILRP marking.
pub(super) fn refine_mmvd<R: Copy>(
    refs: &VvcSliceReferences<R>,
    current_poc: i32,
    mut field: MvField,
    off: MotionVector,
    same_base: bool,
) -> Result<Option<MvField>> {
    let bi = field.pred_flag_l0 && field.pred_flag_l1;
    let distance = |list, index, used| {
        if !used {
            return Ok((0, false));
        }
        let r = active(refs, list, index).ok_or(DecodeError::MissingReference)?;
        let poc = r.source.poc().ok_or(DecodeError::MissingReference)?;
        // Equations (555)–(556) apply only to a bi-predicted base.
        let delta = if bi {
            diff_pic_order_cnt(current_poc, poc)?
        } else {
            0
        };
        Ok::<_, DecodeError>((
            delta,
            matches!(r.target, VvcReferenceTarget::InterLayer { .. }),
        ))
    };
    let (d0, lt0) = distance(0, field.ref_idx_l0, field.pred_flag_l0)?;
    let (d1, lt1) = distance(1, field.ref_idx_l1, field.pred_flag_l1)?;
    if bi && lt0 != lt1 {
        mixed_offsets(&mut field, off, lt0);
    } else if same_base {
        return Ok(None);
    } else {
        field = apply_mmvd_to_base_with_poc(&field, off, d0, d1, lt0, lt1);
        field.mv_l0 = clip(field.mv_l0);
        field.mv_l1 = clip(field.mv_l1);
    }
    Ok(Some(field))
}

fn mixed_offsets(field: &mut MvField, delta: MotionVector, ilrp0: bool) {
    field.mv_l0 = add_offset(field.mv_l0, delta, ilrp0);
    field.mv_l1 = add_offset(field.mv_l1, delta, !ilrp0);
}

pub(super) fn finish_merge(field: &mut MvField, info: &LeafCuInfo) {
    field.cu_skip_flag = info.inter.cu_skip_flag;
    // §8.5.2.1 discards L1 after deriving both offsets.
    if field.pred_flag_l0
        && field.pred_flag_l1
        && matches!((info.cb_width, info.cb_height), (4, 8) | (8, 4))
    {
        field.pred_flag_l1 = false;
        field.mv_l1 = MotionVector::ZERO;
        field.ref_idx_l1 = -1;
        field.bcw_idx = 0;
    }
}

// §8.5.2.2 (488)–(491) clips both components to signed 18-bit precision.
fn add_offset(base: MotionVector, delta: MotionVector, invert: bool) -> MotionVector {
    let add = |x: i32, d: i32| x.saturating_add(if invert { -d } else { d });
    clip(MotionVector {
        x: add(base.x, delta.x),
        y: add(base.y, delta.y),
    })
}

pub(super) fn clip(mv: MotionVector) -> MotionVector {
    const LIMIT: i32 = 1 << 17;
    MotionVector {
        x: mv.x.clamp(-LIMIT, LIMIT - 1),
        y: mv.y.clamp(-LIMIT, LIMIT - 1),
    }
}

// §§8.5.2.8–10. Use the first predictor only. With no temporal MVP this
// is the first available spatial vector, then HMVP, then zero. Verify
// that the exact MV can be represented with the original filter choice.
fn difference(
    walker: &CtuWalker<'_, '_>,
    info: &LeafCuInfo,
    ctx: &AmvpRefContext<'_>,
    shift: AmvrShift,
    mv: MotionVector,
    precision: &'static str,
) -> Result<MotionVector> {
    let spatial = derive_spatial_mvp_candidates(
        info.x0 as i32,
        info.y0 as i32,
        info.cb_width as i32,
        info.cb_height as i32,
        walker.motion_field(),
        ctx,
    );
    let mvp = spatial
        .into_iter()
        .find(|e| e.available)
        .map(|e| round_mv_amvr(e.mv, shift))
        .or_else(|| {
            derive_hmvp_mvp_candidates(walker.hmvp_table(), ctx, shift, 1)
                .first()
                .copied()
        })
        .unwrap_or(MotionVector::ZERO);
    checked_delta(mv, mvp, shift, precision)
}

// Internal reconstruction views can carry the original 1/16-luma MV.
// This is a scale for an already-derived vector, never a signalled AMVR mode.
pub(super) const INTERNAL_PRECISION: AmvrShift = AmvrShift(0);

pub(super) fn checked_delta(
    mv: MotionVector,
    mvp: MotionVector,
    shift: AmvrShift,
    precision: &'static str,
) -> Result<MotionVector> {
    let delta = if shift == INTERNAL_PRECISION {
        // §§7.4.12.8, 8.5.2.1 and 8.5.5.5. Even two valid endpoints
        // can differ by 2^18 − 1. Use the signed 18-bit representative
        // of their difference, preserving both translational and CP sums.
        if clip(mv) != mv || clip(mvp) != mvp {
            return Err(DecodeError::Unsupported(precision));
        }
        derive_final_mv(
            mv,
            MotionVector {
                x: -mvp.x,
                y: -mvp.y,
            },
            shift,
        )
    } else {
        MotionVector {
            x: (mv.x - mvp.x) >> shift.value(),
            y: (mv.y - mvp.y) >> shift.value(),
        }
    };
    if derive_final_mv(mvp, delta, shift) != mv {
        return Err(DecodeError::Unsupported(precision));
    }
    Ok(delta)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn reference(poc: i32) -> VvcReferenceBinding<i32> {
        VvcReferenceBinding {
            target: VvcReferenceTarget::ShortTerm(poc),
            source: crate::output::VvcReferenceSource::Picture { id: poc, poc },
            active: true,
            scale: None,
        }
    }

    #[test]
    fn exact_projection_wraps_differences_but_rejects_invalid_endpoints() {
        let a = MotionVector {
            x: -(1 << 17),
            y: (1 << 17) - 1,
        };
        let b = MotionVector { x: a.y, y: a.x };
        let delta = |v, p| checked_delta(v, p, INTERNAL_PRECISION, "projection");
        assert_eq!(delta(a, b).unwrap(), MotionVector { x: 1, y: -1 });
        assert_eq!(delta(b, a).unwrap(), MotionVector { x: -1, y: 1 });
        assert_eq!(delta(a, MotionVector::ZERO).unwrap(), a);
        assert_eq!(delta(MotionVector::ZERO, a).unwrap().x, a.x);
        for invalid in [
            MotionVector { x: a.x - 1, ..a },
            MotionVector { y: a.y + 1, ..a },
        ] {
            assert!(delta(invalid, a).is_err());
            assert!(delta(a, invalid).is_err());
        }
        let fine = MotionVector { x: 72, y: -2 };
        for shift in [
            AmvrShift::for_inter(false, 0),
            AmvrShift::for_inter(true, 0),
        ] {
            assert!(checked_delta(fine, MotionVector::ZERO, shift, "projection").is_err());
        }
    }

    #[test]
    fn wavefront_amvp_matches_pictures_and_preserves_history_slots() {
        use oxideav_h266::inter::HmvpTable;
        let refs = VvcSliceReferences {
            lists: [vec![reference(4), reference(5), reference(4)], vec![]],
            collocated: None,
        };
        let mut info = LeafCuInfo {
            x0: 48,
            y0: 64,
            cb_width: 16,
            cb_height: 8,
            tree: TreeType::SingleTree,
            pred_mode: CuPredMode::Inter,
            ..Default::default()
        };
        info.inter.non_merge.pred_dir = InterPredDir::PredL0;
        info.inter.non_merge.ref_idx_l0 = 0;
        info.inter.non_merge.mvp_l0_flag = 1;
        let mv = |x| MotionVector { x, y: 0 };
        let source = |i, v| MvField {
            available: true,
            mode_inter: true,
            pred_flag_l0: true,
            ref_idx_l0: i,
            mv_l0: mv(v),
            ..MvField::UNAVAILABLE
        };
        let mut history = HmvpTable::new();
        // Only the first four HMVP entries participate. The fifth
        // would match the target, but cannot fill a vacant slot.
        for (i, v) in [(1, 4), (2, 12), (1, 16), (1, 20), (0, 28)] {
            history.update_with(source(i, v));
        }
        let poc = |idx| active(&refs, 0, idx)?.source.poc();
        let ctx = AmvpRefContext {
            list: RefList::L0,
            current_ref_poc: 4,
            poc_of_l0_ref: &poc,
            poc_of_l1_ref: &|_| None,
        };
        let list = |field: &MotionField| {
            let [a, b] = derive_spatial_mvp_candidates(48, 64, 16, 8, field, &ctx);
            assert!(!a.available);
            let rest = derive_hmvp_mvp_candidates(
                &history,
                &ctx,
                AmvrShift::for_inter(false, 0),
                2 - usize::from(b.available),
            );
            build_mvp_cand_list([a, b], None, &rest)
        };
        let mut field = MotionField::new(96, 96);
        for (b0, b1, b2, unchanged, expected) in [
            (2, 0, 1, true, [mv(24), mv(12)]), // B0 and B1 alias the same POC
            (2, 1, 0, true, [mv(24), mv(12)]), // B1 excluded, B2 matches
            (2, 1, 1, false, [mv(12), mv(0)]), // Same motion, other POC
            (1, 1, 1, true, [mv(12), mv(0)]),  // B0 never enters the list
        ] {
            field.clear_region();
            for (x, index) in [(64, b0), (60, b1), (44, b2)] {
                field.write_block(x, 60, 4, 4, source(index, 24));
            }
            let raw = list(&field);
            let changes = above_right_changes(&field, &info, &refs, SliceType::P).unwrap();
            assert_eq!(changes == [None; 2], unchanged);
            let spatial = derive_spatial_mvp_candidates(48, 64, 16, 8, &field, &ctx);
            let shift = AmvrShift::for_inter(false, 0);
            let hmvp = derive_hmvp_mvp_candidates(&history, &ctx, shift, MAX_MVP_CAND);
            for flag in [0, 1] {
                assert_eq!(
                    select_pair(spatial, changes[0], [None; 2], &hmvp, shift, flag),
                    [raw[flag as usize], expected[flag as usize]]
                );
            }
            field.set_region(0, 0, 96, 96, 64);
            assert_eq!(list(&field), expected);
            assert_eq!(raw == expected, unchanged);
        }
    }

    #[test]
    fn amvr_can_free_the_second_slot_for_temporal_or_history() {
        let mv = |x| MotionVector { x, y: 0 };
        let candidate = |x| SpatialMvpCandidate {
            available: true,
            mv: mv(x),
        };
        let shift = AmvrShift::for_inter(true, 2);
        // A and B1 differ before rounding. Once rounded, the duplicate
        // is removed, admitting Col if available and HMVP otherwise.
        let spatial = [candidate(64), candidate(-96)];
        let replacement = Some(candidate(96));
        for (temporal, expected) in [(Some(mv(160)), mv(128)), (None, mv(192))] {
            let select =
                |flag| select_pair(spatial, replacement, [temporal; 2], &[mv(192)], shift, flag);
            assert_eq!(select(0), [mv(64), mv(64)]);
            assert_eq!(select(1), [mv(-64), expected]);
        }
    }

    #[test]
    fn b_amvp_prefers_the_requested_list_before_matching_the_opposite_list() {
        let refs = VvcSliceReferences {
            lists: [vec![reference(4)], vec![reference(4), reference(5)]],
            collocated: None,
        };
        let mut info = LeafCuInfo {
            x0: 0,
            y0: 64,
            cb_width: 64,
            cb_height: 16,
            tree: TreeType::SingleTree,
            pred_mode: CuPredMode::Inter,
            ..Default::default()
        };
        info.inter.non_merge.ref_idx_l0 = 0;
        info.inter.non_merge.ref_idx_l1 = 0;
        let mut field = MotionField::new(96, 96);
        let neighbour = MvField {
            available: true,
            mode_inter: true,
            pred_flag_l0: true,
            ref_idx_l0: 0,
            mv_l0: MotionVector { x: 8, y: 0 },
            pred_flag_l1: true,
            ref_idx_l1: 0,
            mv_l1: MotionVector { x: -8, y: 0 },
            ..MvField::UNAVAILABLE
        };
        field.write_block(64, 60, 4, 4, neighbour);
        field.write_block(
            60,
            60,
            4,
            4,
            MvField {
                ref_idx_l1: 1,
                ..neighbour
            },
        );
        // L1 at B1 names a different POC. Its fallback is L0, which
        // matches B0 for PredL0, but changes the predictor for PredL1.
        for dir in [
            InterPredDir::PredL0,
            InterPredDir::PredL1,
            InterPredDir::PredBi,
        ] {
            info.inter.non_merge.pred_dir = dir;
            assert_eq!(
                above_right_changes(&field, &info, &refs, SliceType::B).unwrap() == [None; 2],
                dir == InterPredDir::PredL0
            );
        }
        field.write_block(
            64,
            60,
            4,
            4,
            MvField {
                pred_flag_l1: false,
                ref_idx_l1: -1,
                mv_l1: MotionVector::ZERO,
                ..neighbour
            },
        );
        assert_eq!(
            above_right_changes(&field, &info, &refs, SliceType::B).unwrap(),
            [None; 2]
        );
    }

    #[test]
    fn mmvd_checks_only_distances_used_by_a_bidirectional_base() {
        let mut refs = VvcSliceReferences {
            lists: [vec![reference(1)], vec![reference(0)]],
            collocated: None,
        };
        let base = MvField {
            pred_flag_l0: true,
            ref_idx_l0: 0,
            pred_flag_l1: true,
            ref_idx_l1: 0,
            ..MvField::UNAVAILABLE
        };
        let delta = MotionVector { x: 0, y: 64 };
        let refined = refine_mmvd(&refs, 2, base, delta, false).unwrap().unwrap();
        assert_eq!((refined.mv_l0.y, refined.mv_l1.y), (32, 64));
        refs.lists[1][0] = reference(3);
        let refined = refine_mmvd(&refs, 2, base, delta, false).unwrap().unwrap();
        assert_eq!((refined.mv_l0.y, refined.mv_l1.y), (64, -64));
        refs.lists[1][0] = reference(i32::MIN);
        assert!(matches!(
            refine_mmvd(&refs, 2, base, delta, false),
            Err(DecodeError::InconsistentPicture)
        ));
        let uni = MvField {
            pred_flag_l0: false,
            ref_idx_l0: -1,
            ..base
        };
        let refined = refine_mmvd(&refs, 2, uni, delta, false).unwrap().unwrap();
        assert_eq!((refined.mv_l0.y, refined.mv_l1.y), (0, 64));
        refs.lists[1][0].active = false;
        assert!(matches!(
            refine_mmvd(&refs, 2, uni, delta, false),
            Err(DecodeError::MissingReference)
        ));
    }

    #[test]
    fn wavefront_preserves_the_prefix_and_checks_whether_b2_would_reappear() {
        let mut motion = MotionField::new(96, 96);
        let points = [(60, 60), (44, 76), (64, 60), (44, 80), (44, 60)]; // B1, A1, B0, A0, B2
        for (i, (x, y)) in points.into_iter().enumerate() {
            motion.write_block(
                x,
                y,
                4,
                4,
                MvField {
                    available: true,
                    mode_inter: true,
                    pred_flag_l0: true,
                    ref_idx_l0: 0,
                    mv_l0: MotionVector {
                        x: 4 * (i as i32 + 1),
                        y: 0,
                    },
                    ..MvField::UNAVAILABLE
                },
            );
        }
        let derive =
            |field: &MotionField| derive_spatial_merge_candidates(48, 64, 16, 16, field, 2);
        let original = motion.get_at_luma(44, 60);
        let b1 = motion.get_at_luma(60, 60);
        let a1 = motion.get_at_luma(44, 76);
        let l1 = MvField {
            pred_flag_l1: true,
            ref_idx_l1: 0,
            mv_l1: MotionVector { x: -8, y: 16 },
            ..b1
        };
        // Compare the complete candidate records against an independent
        // derivation with the actual WPP column cap applied to the grid.
        for (upper_left, returns) in [
            (original, true),
            (MvField::UNAVAILABLE, false),
            (
                MvField {
                    mode_inter: false,
                    ..original
                },
                false,
            ),
            (
                MvField {
                    mv_l1: l1.mv_l1,
                    ..b1
                },
                false,
            ),
            (
                MvField {
                    hpel_if_idx: 1,
                    ..a1
                },
                false,
            ),
            (
                MvField {
                    ref_idx_l0: 1,
                    ..a1
                },
                true,
            ),
            (l1, true),
        ] {
            motion.clear_region();
            motion.write_block(44, 60, 4, 4, upper_left);
            let mut all = derive(&motion);
            assert_eq!(all.map(|c| c.available), [true, true, true, true, false]);
            for idx in 0..2 {
                assert!(!remove_above_right(&mut all, idx, &motion, (48, 64)));
            }
            assert!(remove_above_right(&mut all, 3, &motion, (48, 64)));
            motion.set_region(0, 0, 96, 96, 64);
            assert_eq!(all[4].available, returns);
            for (actual, expected) in all.into_iter().zip(derive(&motion)) {
                assert_eq!(
                    (actual.available, actual.field),
                    (expected.available, expected.field)
                );
            }
        }

        motion.clear_region();
        motion.write_block(44, 80, 4, 4, MvField::UNAVAILABLE);
        let mut three = derive(&motion);
        assert!(remove_above_right(&mut three, 2, &motion, (48, 64)));
        motion.set_region(0, 0, 96, 96, 64);
        for (actual, expected) in three.into_iter().zip(derive(&motion)) {
            assert_eq!(
                (actual.available, actual.field),
                (expected.available, expected.field)
            );
        }
    }

    #[test]
    fn mixed_offsets_clip_both_polarities_at_the_motion_limits() {
        let base = MotionVector {
            x: 131_070,
            y: -131_071,
        };
        let delta = MotionVector { x: 4, y: -4 };
        assert_eq!(
            add_offset(base, delta, false),
            MotionVector {
                x: 131_071,
                y: -131_072
            }
        );
        assert_eq!(
            add_offset(base, delta, true),
            MotionVector {
                x: 131_066,
                y: -131_067
            }
        );
    }
}
