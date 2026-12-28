//! H.266 V4 §§8.5.2.9–12. An inter-layer reference has long-term
//! marking. Preserve real POCs while deriving the temporal candidate.
use super::{DecodeError, Result, Sampler, VvcReferenceTarget, VvcSliceReferences, mmvd};
use oxideav_h266::{
    amvp::{
        AmvpRefContext, MAX_MVP_CAND, RefList, build_mvp_cand_list, derive_final_mv,
        derive_hmvp_mvp_candidates, derive_spatial_mvp_candidates, round_mv_amvr, select_mvp,
    },
    amvr::AmvrShift,
    coding_tree::TreeType,
    ctu::CtuWalker,
    inter::{
        MotionVector, MvField, TemporalMergeInputs, apply_mmvd_to_base_with_poc,
        compress_temporal_mv, derive_mmvd_offset, derive_temporal_merge_candidate,
    },
    leaf_cu::{CuPredMode, InterPredDir, LeafCuInfo},
};

impl Sampler<'_> {
    pub(in crate::decode) fn inter_input<R: Copy>(
        &self,
        walker: &CtuWalker<'_, '_>,
        info: &LeafCuInfo,
        refs: &VvcSliceReferences<R>,
    ) -> Result<Option<(LeafCuInfo, MvField)>> {
        let Some((list, index)) = self.col_slot else {
            return self.mmvd_input(walker, info, refs);
        };
        if info.pred_mode != CuPredMode::Inter {
            return Ok(None);
        }
        let active = refs.lists.iter().flatten().filter(|r| r.active);
        let Some(poc) = active.clone().find_map(|r| match r.target {
            VvcReferenceTarget::InterLayer { poc, .. } => Some(poc),
            _ => None,
        }) else {
            return Ok(None);
        };
        if !active
            .clone()
            .any(|r| matches!(r.target, VvcReferenceTarget::ShortTerm(_)))
        {
            return Ok(None);
        }
        let merge = &info.inter.merge_data;
        if merge.merge_subblock_flag {
            let tools = &walker.sps().tool_flags;
            return Err(DecodeError::Unsupported(
                if tools.sbtmvp_enabled_flag && !tools.affine_enabled_flag {
                    "mixed inter-layer SbTMVP"
                } else {
                    "mixed inter-layer subblock merge"
                },
            ));
        }
        if info.tree != TreeType::SingleTree
            || merge.ciip_flag
            || merge.gpm_flag
            || info.inter.non_merge.inter_affine_flag
        {
            return Err(DecodeError::Unsupported(
                "mixed inter-layer temporal MVP mode",
            ));
        }
        let binding = refs.lists[list]
            .get(index)
            .filter(|r| r.active)
            .ok_or(DecodeError::MissingReference)?;
        let col = self.pictures.get(
            binding.target,
            binding.source.poc().ok_or(DecodeError::MissingReference)?,
        )?;
        let layout = walker.layout();
        let t = Temporal {
            refs,
            input: TemporalMergeInputs {
                xcb: info.x0 as i32,
                ycb: info.y0 as i32,
                cb_w: info.cb_width as i32,
                cb_h: info.cb_height as i32,
                pic_w: layout.pic_width_luma as i32,
                pic_h: layout.pic_height_luma as i32,
                ctb_log2_size_y: layout.ctb_log2_size_y,
                current_poc: poc,
                current_ref_poc: poc,
                col_pic: &col.picture,
                // The layered plan has checked every per-cell reference.
                // Mirror the walker's fallback argument. No cell can use it.
                col_ref_poc: poc,
                x: 0,
                no_backward_pred: active
                    .clone()
                    .all(|r| r.source.poc().is_some_and(|p| p <= poc)),
                collocated_from_l0: list == 0,
            },
        };
        if info.inter.general_merge_flag {
            t.merge(walker, info, self.mmvd_fullpel)
        } else {
            t.amvp(walker, info)
        }
    }
}

struct Temporal<'a, R> {
    refs: &'a VvcSliceReferences<R>,
    input: TemporalMergeInputs<'a>,
}

impl<R: Copy> Temporal<'_, R> {
    // §8.5.2.2. Merge fixes both reference indices at zero. A changed
    // temporal candidate can also move the HMVP, average or padding
    // candidate selected by the original merge index.
    fn merge(
        &self,
        walker: &CtuWalker<'_, '_>,
        info: &LeafCuInfo,
        fullpel: bool,
    ) -> Result<Option<(LeafCuInfo, MvField)>> {
        let merge = &info.inter.merge_data;
        let [native0, actual0] = self.motion(0, 0)?;
        let [native1, actual1] = self.motion(1, 0)?;
        let same = native0 == actual0 && native1 == actual1;
        if same && !merge.mmvd_merge_flag {
            return Ok(None);
        }
        let base = |l0, l1| mmvd::merge_base(walker, info, self.refs, temporal_merge(l0, l1));
        let mut field = base(actual0, actual1)?;
        let same_base = same || field == base(native0, native1)?;
        if merge.mmvd_merge_flag {
            let offset =
                derive_mmvd_offset(merge.mmvd_distance_idx, merge.mmvd_direction_idx, fullpel);
            let Some(refined) = self.refine(field, offset, same_base)? else {
                return Ok(None);
            };
            field = refined;
        } else if same_base {
            return Ok(None);
        }
        mmvd::finish_merge(&mut field, info);
        self.dispatch(walker, info, field)
    }

    // §§8.5.2.8–10. Explicit MVP uses the parsed reference and MVP
    // indices. Apply the coded difference at the signalled precision.
    fn amvp(
        &self,
        walker: &CtuWalker<'_, '_>,
        info: &LeafCuInfo,
    ) -> Result<Option<(LeafCuInfo, MvField)>> {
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
            let [native, actual] = self.predictors(walker, l, idx, nm.amvr_shift, flag)?;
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
        if !changed {
            return Ok(None);
        }
        self.dispatch(walker, info, field)
    }
    fn poc(&self, list: usize, index: i32) -> Option<i32> {
        mmvd::active(self.refs, list, index)?.source.poc()
    }

    // Return the walker's result and the result with correct LT marking.
    fn motion(&self, list: usize, index: i32) -> Result<[Option<MotionVector>; 2]> {
        let binding = mmvd::active(self.refs, list, index).ok_or(DecodeError::MissingReference)?;
        let i = TemporalMergeInputs {
            x: list as u32,
            current_ref_poc: binding.source.poc().ok_or(DecodeError::MissingReference)?,
            ..self.input.clone()
        };
        if i.cb_w * i.cb_h <= 32 {
            return Ok([None; 2]);
        }
        let native = derive_temporal_merge_candidate(&i).map(|m| m.mv_l0);
        let actual = match binding.target {
            VvcReferenceTarget::InterLayer { .. } => long_term(&i),
            VvcReferenceTarget::ShortTerm(_) => native,
            _ => return Err(DecodeError::InconsistentPicture),
        };
        Ok([native, actual])
    }

    fn predictors(
        &self,
        walker: &CtuWalker<'_, '_>,
        list: usize,
        idx: i32,
        shift: AmvrShift,
        flag: u32,
    ) -> Result<[MotionVector; 2]> {
        let i = &self.input;
        let ctx = AmvpRefContext {
            list: if list == 0 { RefList::L0 } else { RefList::L1 },
            current_ref_poc: self.poc(list, idx).ok_or(DecodeError::MissingReference)?,
            poc_of_l0_ref: &|i| self.poc(0, i),
            poc_of_l1_ref: &|i| self.poc(1, i),
        };
        let spatial = derive_spatial_mvp_candidates(
            i.xcb,
            i.ycb,
            i.cb_w,
            i.cb_h,
            walker.motion_field(),
            &ctx,
        )
        .map(|mut e| {
            e.mv = round_mv_amvr(e.mv, shift);
            e
        });
        // Either list construction takes its needed prefix of the same history.
        let history = derive_hmvp_mvp_candidates(walker.hmvp_table(), &ctx, shift, MAX_MVP_CAND);
        Ok(self.motion(list, idx)?.map(|mv| {
            let col = mv.map(|v| round_mv_amvr(v, shift));
            select_mvp(&build_mvp_cand_list(spatial, col, &history), flag)
        }))
    }

    fn refine(
        &self,
        mut field: MvField,
        off: MotionVector,
        same_base: bool,
    ) -> Result<Option<MvField>> {
        let distance = |list, index, used| {
            if !used {
                return Ok((0, false));
            }
            let r = mmvd::active(self.refs, list, index).ok_or(DecodeError::MissingReference)?;
            let poc = r.source.poc().ok_or(DecodeError::MissingReference)?;
            let delta = self
                .input
                .current_poc
                .checked_sub(poc)
                .ok_or(DecodeError::InconsistentPicture)?;
            Ok::<_, DecodeError>((
                delta,
                matches!(r.target, VvcReferenceTarget::InterLayer { .. }),
            ))
        };
        let (d0, lt0) = distance(0, field.ref_idx_l0, field.pred_flag_l0)?;
        let (d1, lt1) = distance(1, field.ref_idx_l1, field.pred_flag_l1)?;
        if field.pred_flag_l0 && field.pred_flag_l1 && lt0 != lt1 {
            mmvd::mixed_offsets(&mut field, off, lt0);
        } else if same_base {
            return Ok(None);
        } else {
            field = apply_mmvd_to_base_with_poc(&field, off, d0, d1, lt0, lt1);
            field.mv_l0 = mmvd::clip(field.mv_l0);
            field.mv_l1 = mmvd::clip(field.mv_l1);
        }
        Ok(Some(field))
    }

    fn dispatch(
        &self,
        walker: &CtuWalker<'_, '_>,
        info: &LeafCuInfo,
        field: MvField,
    ) -> Result<Option<(LeafCuInfo, MvField)>> {
        let shift = AmvrShift::for_inter(field.hpel_if_idx == 1, 0);
        mmvd::dispatch(info, field, shift, |list, idx, mv| {
            let native =
                self.predictors(walker, usize::from(list == RefList::L1), idx, shift, 0)?[0];
            mmvd::checked_delta(
                mv,
                native,
                shift,
                "mixed inter-layer temporal MVP precision",
            )
        })
    }
}

fn temporal_merge(l0: Option<MotionVector>, l1: Option<MotionVector>) -> Option<MvField> {
    (l0.is_some() || l1.is_some()).then_some(MvField {
        available: true,
        mode_inter: true,
        cu_skip_flag: false,
        bcw_idx: 0,
        hpel_if_idx: 0,
        mv_l0: l0.unwrap_or(MotionVector::ZERO),
        mv_l1: l1.unwrap_or(MotionVector::ZERO),
        pred_flag_l0: l0.is_some(),
        pred_flag_l1: l1.is_some(),
        ref_idx_l0: if l0.is_some() { 0 } else { -1 },
        ref_idx_l1: if l1.is_some() { 0 } else { -1 },
    })
}

// §§8.5.2.11–12. The native walker handles STRPs, including its
// centre retry when the collocated block points to a zero-distance ILRP.
// For a requested ILRP accept only a collocated long-term reference.
// The validated dependent ColPic has no LTRP or same-layer self-POC,
// so its own POC in a resolved cell identifies exactly such an ILRP.
fn long_term(i: &TemporalMergeInputs<'_>) -> Option<MotionVector> {
    let field = i.col_pic.motion_field.as_ref()?;
    let at = |x: i32, y: i32| {
        let (x, y) = (x & !7, y & !7);
        let raw = field.get_at_luma(x, y);
        if !raw.available || !raw.mode_inter {
            return None;
        }
        let l1 = match (raw.pred_flag_l0, raw.pred_flag_l1) {
            (false, false) => return None,
            (true, false) => false,
            (false, true) => true,
            (true, true) => {
                if i.no_backward_pred {
                    i.x == 1
                } else {
                    i.collocated_from_l0
                }
            }
        };
        let (p0, p1) = field.ref_pocs_at_luma(x, y)?;
        let (mv, poc) = if l1 { (raw.mv_l1, p1) } else { (raw.mv_l0, p0) };
        if poc != i.col_pic.poc {
            return None;
        }
        Some(mmvd::clip(compress_temporal_mv(mv)))
    };
    let (x, y) = (i.xcb + i.cb_w, i.ycb + i.cb_h);
    if y >> i.ctb_log2_size_y == i.ycb >> i.ctb_log2_size_y
        && x < i.pic_w
        && y < i.pic_h
        && let Some(v) = at(x, y)
    {
        return Some(v);
    }
    at(i.xcb + i.cb_w / 2, i.ycb + i.cb_h / 2)
}

#[test]
fn long_term_selection_checks_the_selected_list_before_trying_the_centre() {
    use oxideav_h266::{
        inter::{MotionField, ReferencePicture},
        reconstruct::PictureBuffer,
    };
    use std::sync::Arc;

    let mut field = MotionField::new(32, 64);
    field.ref_pocs = vec![(i32::MIN, i32::MIN); field.field.len()];
    let mv = |x| MotionVector { x, y: 0 };
    // The bottom right cell has an STRP in L0, an ILRP in L1.
    let br = (4 * field.blocks_w + 4) as usize;
    field.field[br] = temporal_merge(Some(mv(12)), Some(mv(131071))).unwrap();
    field.ref_pocs[br] = (4, 6);
    let centre = (2 * field.blocks_w + 2) as usize;
    field.field[centre] = temporal_merge(Some(mv(28)), None).unwrap();
    field.ref_pocs[centre] = (6, i32::MIN);
    let col = ReferencePicture {
        poc: 6,
        frame: Arc::new(PictureBuffer::yuv420_filled(32, 64, 0)),
        motion_field: Some(Arc::new(field)),
    };
    let mut i = TemporalMergeInputs {
        xcb: 0,
        ycb: 0,
        cb_w: 16,
        cb_h: 16,
        pic_w: 32,
        pic_h: 64,
        ctb_log2_size_y: 5,
        current_poc: 8,
        current_ref_poc: 8,
        col_pic: &col,
        col_ref_poc: 8,
        x: 0,
        no_backward_pred: true,
        collocated_from_l0: false,
    };
    assert_eq!(long_term(&i), Some(mv(28)));
    i.x = 1;
    assert_eq!(long_term(&i), Some(mv(131071)));
    i.no_backward_pred = false;
    assert_eq!(long_term(&i), Some(mv(28)));
    i.collocated_from_l0 = true;
    assert_eq!(long_term(&i), Some(mv(131071)));
    i.xcb = 16;
    assert_eq!(long_term(&i), None);
}
