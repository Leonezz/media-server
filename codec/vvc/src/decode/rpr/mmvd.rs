//! H.266 V4 §§8.3.3, 8.5.2.2–7 and 8.5.2.9–10. The prediction walker
//! treats inter-layer pictures as short-term references.
//! Derive the actual motion before updating the motion field, HMVP and DBF.
use super::{DecodeError, Result, Sampler, VvcReferenceTarget, VvcSliceReferences, backend};
use crate::{decode::diff_pic_order_cnt, output::VvcReferenceBinding};
use oxideav_h266::{
    amvp::{
        AmvpRefContext, RefList, SpatialMvpCandidate, build_mvp_cand_list, derive_final_mv,
        derive_spatial_mvp_candidates, round_mv_amvr, select_mvp,
    },
    amvr::AmvrShift,
    coding_tree::TreeType,
    ctu::CtuWalker,
    inter::{
        MotionVector, MvField, NonMergeInterData, SpatialMergeCandidate,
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
}

// §§8.5.2.9–10. Redo both lists from the same unmodified motion and
// HMVP state. The A/B test after AMVR rounding determines whether a
// temporal candidate may enter and how many history slots remain.
pub(super) fn select_pair(
    spatial: [SpatialMvpCandidate; 2],
    temporal: [Option<MotionVector>; 2],
    history: &[MotionVector],
    shift: AmvrShift,
    flag: u32,
) -> [MotionVector; 2] {
    let spatial = spatial.map(|mut e| {
        e.mv = round_mv_amvr(e.mv, shift);
        e
    });
    temporal.map(|col| {
        let col = col.map(|v| round_mv_amvr(v, shift));
        select_mvp(&build_mvp_cand_list(spatial, col, history), flag)
    })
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
        difference(walker, info, &ctx, index, shift, mv, precision)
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
    merge_candidates(walker, refs, &spatial(walker, info), temporal)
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
    index: i32,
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
    let mvp = match spatial.into_iter().find(|e| e.available) {
        Some(entry) => round_mv_amvr(entry.mv, shift),
        None => walker
            .history_mvp_candidates(ctx.list, index, shift, 1)
            .map_err(backend)?
            .first()
            .copied()
            .unwrap_or(MotionVector::ZERO),
    };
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
    fn amvr_can_free_the_second_slot_for_temporal_or_history() {
        let mv = |x| MotionVector { x, y: 0 };
        let candidate = |x| SpatialMvpCandidate {
            available: true,
            mv: mv(x),
        };
        let shift = AmvrShift::for_inter(true, 2);
        // A and B1 differ before rounding. Once rounded, the duplicate
        // is removed, admitting Col if available and HMVP otherwise.
        let spatial = [candidate(64), candidate(96)];
        let select = |flag| select_pair(spatial, [Some(mv(160)), None], &[mv(192)], shift, flag);
        assert_eq!(select(0), [mv(64); 2]);
        assert_eq!(select(1), [mv(128), mv(192)]);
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
