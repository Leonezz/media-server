//! H.266 V4 §§8.3.3 and 8.5.2.7. An ILRP is long-term and has zero
//! POC distance. The walker lacks this marking. Derive the actual MMVD
//! motion before it updates the motion field, HMVP and deblocking.
use super::{DecodeError, Result, Sampler, VvcReferenceTarget, VvcSliceReferences};
use oxideav_h266::{
    amvp::{
        AmvpRefContext, RefList, derive_final_mv, derive_hmvp_mvp_candidates,
        derive_spatial_mvp_candidates, round_mv_amvr,
    },
    amvr::AmvrShift,
    coding_tree::TreeType,
    ctu::CtuWalker,
    inter::{
        MotionVector, MvField, NonMergeInterData, build_merge_cand_list_b, derive_mmvd_offset,
        derive_spatial_merge_candidates,
    },
    leaf_cu::{CuPredMode, InterPredDir, LeafCuInfo},
    slice_header::SliceType,
};

impl Sampler<'_> {
    pub(in crate::decode) fn mmvd_input<R: Copy>(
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
        let mut field = merge_base(walker, info, refs)?;
        if !field.pred_flag_l0 || !field.pred_flag_l1 {
            return Ok(None);
        }
        let active = |list: usize, idx: i32| {
            refs.lists[list]
                .get(usize::try_from(idx).ok()?)
                .filter(|r| r.active)
        };
        let target = |list, idx| {
            active(list, idx)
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
        field.mv_l0 = add_offset(field.mv_l0, delta, ilrp0);
        field.mv_l1 = add_offset(field.mv_l1, delta, !ilrp0);
        field.cu_skip_flag = info.inter.cu_skip_flag;
        // §8.5.2.1 discards L1 after deriving both offsets.
        if matches!((info.cb_width, info.cb_height), (4, 8) | (8, 4)) {
            field.pred_flag_l1 = false;
            field.mv_l1 = MotionVector::ZERO;
            field.ref_idx_l1 = -1;
            field.bcw_idx = 0;
        }
        // Match the walker's shared translational reconstruction step.
        // Only this dispatch changes. Keep the true syntax for every
        // other operation, including the residual and block map.
        let shift = AmvrShift::for_inter(field.hpel_if_idx == 1, 0);
        let mvd = |list: RefList, index: i32, mv| {
            let poc = |list, idx| active(list, idx)?.source.poc();
            let ctx = AmvpRefContext {
                list,
                current_ref_poc: poc(usize::from(list == RefList::L1), index)
                    .ok_or(DecodeError::MissingReference)?,
                poc_of_l0_ref: &|i| poc(0, i),
                poc_of_l1_ref: &|i| poc(1, i),
            };
            difference(walker, info, &ctx, shift, mv)
        };
        let mut dispatch = *info;
        dispatch.inter.general_merge_flag = false;
        dispatch.inter.non_merge = NonMergeInterData {
            pred_dir: if field.pred_flag_l1 {
                InterPredDir::PredBi
            } else {
                InterPredDir::PredL0
            },
            ref_idx_l0: field.ref_idx_l0,
            ref_idx_l1: field.ref_idx_l1,
            mvd_l0: mvd(RefList::L0, field.ref_idx_l0, field.mv_l0)?,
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
}

fn merge_base<R>(
    walker: &CtuWalker<'_, '_>,
    info: &LeafCuInfo,
    refs: &VvcSliceReferences<R>,
) -> Result<MvField> {
    // The layered plan excludes temporal MVP for mixed lists. Reuse the
    // walker's checked spatial-neighbour and history candidates before
    // reconstructing this leaf. Both lists retain their original order.
    let spatial = derive_spatial_merge_candidates(
        info.x0 as i32,
        info.y0 as i32,
        info.cb_width as i32,
        info.cb_height as i32,
        walker.motion_field(),
        walker.sps().tool_flags.log2_parallel_merge_level_minus2 + 2,
    );
    let [l0, l1] = refs
        .lists
        .each_ref()
        .map(|l| l.iter().filter(|r| r.active).count());
    let candidates = build_merge_cand_list_b(
        &spatial,
        walker.cu_tool_flags().max_num_merge_cand,
        None,
        Some(walker.hmvp_table()),
        l0.min(l1) as u32,
    );
    candidates
        .get(info.inter.merge_data.merge_idx as usize)
        .copied()
        .ok_or(DecodeError::InconsistentPicture)
}

// §8.5.2.2 (488)–(491) clips both components to signed 18-bit precision.
fn add_offset(base: MotionVector, delta: MotionVector, invert: bool) -> MotionVector {
    const LIMIT: i32 = 1 << 17;
    let add = |x: i32, d: i32| {
        x.saturating_add(if invert { -d } else { d })
            .clamp(-LIMIT, LIMIT - 1)
    };
    MotionVector {
        x: add(base.x, delta.x),
        y: add(base.y, delta.y),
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
    let delta = MotionVector {
        x: (mv.x - mvp.x) >> shift.value(),
        y: (mv.y - mvp.y) >> shift.value(),
    };
    if derive_final_mv(mvp, delta, shift) != mv {
        return Err(DecodeError::Unsupported("mixed inter-layer MMVD precision"));
    }
    Ok(delta)
}

#[cfg(test)]
mod tests {
    use super::*;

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
