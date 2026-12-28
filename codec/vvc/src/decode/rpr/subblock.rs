//! H.266 V4 §§8.5.5.2–4. Resolve SbCol using the actual zero slots.
//! Keep this grid for one CU only, including with block maps disabled.
use super::{
    Capture, DecodeError, Expected, Projection, Rect, Result, VvcReferenceSource,
    VvcReferenceTarget, VvcSliceReferences, backend, mmvd, predict::LumaFilter,
    temporal::temporal_merge,
};
use oxideav_h266::{
    affine::{AFFINE_SB_SIZE, AffineCpmvs},
    affine_amvp::{
        AffineMvpListInputs, AffineMvpRefContext, NeighbourAffineQuery, RefList,
        build_affine_mvp_cand_list, derive_constructed_affine_mvp_candidate,
        pick_constructed_corner,
    },
    amvp,
    amvr::AmvrShift,
    ctu::{CtuCu, CtuWalker},
    inter::{
        MotionField, MotionVector, MvField, TemporalMergeInputs, compress_temporal_mv,
        derive_temporal_merge_candidate,
    },
    leaf_cu::{LeafCuInfo, LeafCuResidual},
    reconstruct::PictureBuffer,
    sbtmvp::{
        ColBlockMotion, PictureBoundary, SBCOL_REF_IDX, SBTMVP_SUBBLOCK_SIZE, SbTmvpCenterLoc,
        SbTmvpFuseInputs, SbTmvpGrid, SbTmvpTempMvInputs, clip_col_subblock_location,
        derive_collocated_mv_subblock_pub, derive_temp_mv,
    },
    slice_header::SliceType,
};

mod affine;
pub(super) use affine::{Affine, ProjectedSbCol};

const SIDE: u32 = SBTMVP_SUBBLOCK_SIZE as u32;
const PROJECTION: &str = "mixed SbTMVP motion projection";
const NONUNIFORM: &str = "mixed SbTMVP nonuniform motion projection";
const PRECISION: &str = "mixed SbTMVP nonuniform motion precision";

#[derive(Clone, Copy)]
pub(super) enum Scope {
    Independent,
    Mixed,
}

impl Scope {
    fn motion(self) -> &'static str {
        match self {
            Self::Independent => "independent SbTMVP motion projection",
            Self::Mixed => PROJECTION,
        }
    }
}

pub(in crate::decode) struct Grid {
    scope: Scope,
    fields: Vec<MvField>,
    history: Vec<MvField>,
    pub(super) prediction: Option<LumaFilter>,
}

impl Grid {
    fn check_split(&self) -> Result<()> {
        if self.prediction != Some(LumaFilter::Normal) {
            return Err(DecodeError::Unsupported(match self.scope {
                Scope::Independent => "independent SbTMVP nonuniform motion projection",
                Scope::Mixed => NONUNIFORM,
            }));
        }
        for m in &self.fields {
            if mmvd::clip(m.mv_l0) != m.mv_l0 || mmvd::clip(m.mv_l1) != m.mv_l1 {
                return Err(DecodeError::Unsupported(match self.scope {
                    Scope::Independent => "independent SbTMVP nonuniform motion precision",
                    Scope::Mixed => PRECISION,
                }));
            }
        }
        Ok(())
    }

    fn blocks(
        &self,
        rect: Rect,
        [width, height]: [u32; 2],
    ) -> impl Iterator<Item = (Rect, MvField)> + '_ {
        let cols = rect.width / SIDE;
        (0..rect.height)
            .step_by(height as usize)
            .flat_map(move |dy| {
                (0..rect.width).step_by(width as usize).map(move |dx| {
                    let block = Rect {
                        x: rect.x + dx,
                        y: rect.y + dy,
                        width,
                        height,
                    };
                    let index = dy / SIDE * cols + dx / SIDE;
                    (block, self.fields[index as usize])
                })
            })
    }

    // (697–698), §8.5.6.1. SbCol uses 8×8 luma blocks. Zero padding
    // uses 4×4 in each plane, grouping adjacent luma cells for chroma.
    pub(super) fn predictions(
        &self,
        rect: Rect,
        units: [u32; 2],
    ) -> impl Iterator<Item = (Rect, MvField)> + '_ {
        let size = if self.prediction == Some(LumaFilter::Affine) {
            units.map(|s| s * AFFINE_SB_SIZE)
        } else {
            [SIDE; 2]
        };
        self.blocks(rect, size)
    }

    pub(super) fn verify(
        &self,
        field: &MotionField,
        history: &[MvField],
        rect: Rect,
    ) -> Result<()> {
        // §8.5.2.16 excludes subblock merge from history updates.
        if self.history != history
            || rect.width == 0
            || rect.height == 0
            || !rect.width.is_multiple_of(SIDE)
            || !rect.height.is_multiple_of(SIDE)
            || self.fields.len() != (rect.width / SIDE * (rect.height / SIDE)) as usize
        {
            return Err(DecodeError::InconsistentPicture);
        }
        for (sb, expected) in self.blocks(rect, [SIDE; 2]) {
            if Capture::uniform_motion(field, sb).ok() != Some(expected) {
                return Err(DecodeError::Unsupported(self.scope.motion()));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
struct Slot {
    poc: i32,
    long_term: bool,
    scaled: bool,
}

// (719) fixes both reference indices before the prediction direction
// is known. The affine zero candidate also uses index zero.
fn slots<R: Copy>(refs: &VvcSliceReferences<R>, poc: i32) -> Result<[Slot; 2]> {
    let slot = |list| {
        let entry = mmvd::active(refs, list, SBCOL_REF_IDX).ok_or(DecodeError::MissingReference)?;
        let VvcReferenceSource::Picture { poc: source, .. } = entry.source else {
            return Err(DecodeError::MissingReference);
        };
        let long_term = match entry.target {
            VvcReferenceTarget::ShortTerm(target) if target == source && source != poc => false,
            VvcReferenceTarget::InterLayer { poc: target, .. }
                if target == source && source == poc =>
            {
                true
            }
            _ => return Err(DecodeError::InconsistentPicture),
        };
        Ok(Slot {
            poc: source,
            long_term,
            scaled: entry
                .scale
                .ok_or(DecodeError::MissingReference)?
                .constraints_active,
        })
    };
    Ok([slot(0)?, slot(1)?])
}

// §8.5.5.2 excludes A1 in the same parallel merge region. Retain
// the walker's raw shift to check whether its actual grid changes.
fn shifts<R: Copy>(
    field: &MotionField,
    refs: &VvcSliceReferences<R>,
    col_poc: i32,
    [x0, y0]: [i32; 2],
    height: i32,
    par: u32,
) -> [MotionVector; 2] {
    let x = x0 - 1;
    let y = y0 + height - 1;
    let a1 = field.get_at_luma(x, y);
    let poc = |list, idx| mmvd::active(refs, list, idx)?.source.poc();
    let raw = derive_temp_mv(SbTmvpTempMvInputs {
        available_a1: a1.available,
        pred_flag_l0_a1: a1.pred_flag_l0,
        pred_flag_l1_a1: a1.pred_flag_l1,
        ref_idx_l0_a1: a1.ref_idx_l0,
        ref_idx_l1_a1: a1.ref_idx_l1,
        mv_l0_a1: a1.mv_l0,
        mv_l1_a1: a1.mv_l1,
        slice_type: SliceType::B,
        col_pic_poc: col_poc,
        poc_of_l0_ref: &|idx| poc(0, idx),
        poc_of_l1_ref: &|idx| poc(1, idx),
    });
    let excluded = x >> par == x0 >> par && y >> par == y0 >> par;
    [raw, if excluded { MotionVector::ZERO } else { raw }]
}

// §8.5.2.12, sbFlag=1. Test the requested list first. An LT
// mismatch cannot trigger the opposite-list fallback. The dependent
// ColPic has neither LTRPs nor same-layer self-references. Only its
// ILRPs have zero distance in the validated per-cell POC export.
fn long_term(
    col: ColBlockMotion,
    list: usize,
    col_poc: i32,
    no_backward: bool,
) -> Option<MotionVector> {
    let entries = [
        (col.pred_flag_l0, col.poc_l0, col.mv_l0),
        (col.pred_flag_l1, col.poc_l1, col.mv_l1),
    ];
    let (used, poc, mv) = if entries[list].0 {
        entries[list]
    } else if no_backward {
        entries[1 - list]
    } else {
        return None;
    };
    (used && poc == col_poc).then(|| mmvd::clip(compress_temporal_mv(mv)))
}

struct Collocated<'a> {
    field: &'a MotionField,
    centre: SbTmvpCenterLoc,
    fuse: SbTmvpFuseInputs<'a>,
    slots: [Slot; 2],
}

impl Collocated<'_> {
    fn at(
        &self,
        (x, y): (i32, i32),
        shift: MotionVector,
        mark_ilrp: bool,
    ) -> Result<Option<MvField>> {
        let f = &self.fuse;
        let (x, y) = clip_col_subblock_location(
            self.centre.x_ctb,
            self.centre.y_ctb,
            f.ctb_log2_size_y,
            f.boundary,
            x,
            y,
            shift,
        );
        let mask = !(SBTMVP_SUBBLOCK_SIZE - 1);
        let (x, y) = (x & mask, y & mask);
        let m = self.field.get_at_luma(x, y);
        if !m.available || !m.mode_inter {
            return Ok(None);
        }
        let (poc_l0, poc_l1) = self
            .field
            .ref_pocs_at_luma(x, y)
            .ok_or(DecodeError::MissingReference)?;
        let col = ColBlockMotion {
            mode_inter: true,
            pred_flag_l0: m.pred_flag_l0,
            pred_flag_l1: m.pred_flag_l1,
            mv_l0: m.mv_l0,
            mv_l1: m.mv_l1,
            ref_idx_l0: m.ref_idx_l0,
            ref_idx_l1: m.ref_idx_l1,
            poc_l0,
            poc_l1,
        };
        let derive = |list: usize| {
            let slot = self.slots[list];
            if mark_ilrp && slot.long_term {
                return long_term(col, list, f.col_pic_poc, f.no_backward_pred);
            }
            let (mv, available) = derive_collocated_mv_subblock_pub(col, list as i32, slot.poc, f);
            available.then_some(mv)
        };
        Ok(temporal_merge(derive(0), derive(1)))
    }
}

pub(super) fn prepare<'a, R: Copy>(
    walker: &CtuWalker<'_, '_>,
    refs: &VvcSliceReferences<R>,
    info: &LeafCuInfo,
    i: TemporalMergeInputs<'a>,
    scope: Scope,
    projected: &ProjectedSbCol,
) -> Result<Projection<'a>> {
    let slots = slots(refs, i.current_poc)?;
    let centre = SbTmvpCenterLoc::derive(i.xcb, i.ycb, i.cb_w, i.cb_h, i.ctb_log2_size_y);
    if [info.cb_width, info.cb_height]
        .iter()
        .any(|&n| !(SIDE..=walker.layout().ctb_size_y).contains(&n) || !n.is_multiple_of(SIDE))
    {
        return Err(DecodeError::InconsistentPicture);
    }
    let grid = SbTmvpGrid::derive(i.cb_w, i.cb_h);
    let col = Collocated {
        field: i
            .col_pic
            .motion_field
            .as_ref()
            .ok_or(DecodeError::MissingReference)?,
        centre,
        slots,
        fuse: SbTmvpFuseInputs {
            xcb: i.xcb,
            ycb: i.ycb,
            ctb_log2_size_y: i.ctb_log2_size_y,
            boundary: PictureBoundary::Picture {
                pic_width_luma: i.pic_w,
                pic_height_luma: i.pic_h,
            },
            slice_type: SliceType::B,
            no_backward_pred: i.no_backward_pred,
            col_pic_poc: i.col_pic.poc,
            curr_pic_poc: i.current_poc,
            curr_ref_poc_l0: slots[0].poc,
            curr_ref_poc_l1: slots[1].poc,
            poc_of_col_ref: &|_, _| None,
        },
    };
    let field = walker.motion_field();
    let [raw, shift] = shifts(
        field,
        refs,
        i.col_pic.poc,
        [i.xcb, i.ycb],
        i.cb_h,
        walker.sps().tool_flags.log2_parallel_merge_level_minus2 + 2,
    );
    let pos = (centre.x_ctr_cb, centre.y_ctr_cb);
    let central = col.at(pos, shift, true)?;
    // §8.5.5.2 (685). Only an available SbCol precedes every inherited
    // and constructed affine candidate. With affine enabled, index zero
    // alone does not identify SbCol or imply zero padding.
    let same = raw == shift && slots.iter().all(|slot| !slot.long_term);
    let native = if same {
        central
    } else {
        col.at(pos, raw, false)?
    };
    if walker.sps().tool_flags.affine_enabled_flag
        && (central.is_none() || info.inter.merge_data.merge_subblock_idx != 0)
    {
        let (view, prediction) = affine::prepare(
            walker,
            refs,
            info,
            projected,
            [central.is_some(), native.is_some()],
            &i,
        )?;
        return Ok(Projection::Leaf(view, Expected::Affine(prediction)));
    }
    let mut fields = Vec::with_capacity((grid.num_sb_x * grid.num_sb_y) as usize);
    let mut changed = central.is_some() != native.is_some();
    let mut scaled = false;
    // With affine disabled there is only SbCol or the zero padding
    // candidate. (725–726) substitute the centre only if both lists fail.
    let zero = temporal_merge(Some(MotionVector::ZERO), Some(MotionVector::ZERO))
        .ok_or(DecodeError::InconsistentPicture)?;
    let field_at = |pos, offset, mark_ilrp, centre: Option<MvField>| -> Result<MvField> {
        Ok(match centre {
            Some(c) => col.at(pos, offset, mark_ilrp)?.unwrap_or(c),
            None => zero,
        })
    };
    for y in 0..grid.num_sb_y {
        for x in 0..grid.num_sb_x {
            let pos = grid.subblock_centre(i.xcb, i.ycb, x, y);
            let m = field_at(pos, shift, true, central)?;
            if !same && !changed {
                changed = m != field_at(pos, raw, false, native)?;
            }
            scaled |= (m.pred_flag_l0 && slots[0].scaled) || (m.pred_flag_l1 && slots[1].scaled);
            fields.push(m);
        }
    }
    let prediction = (changed || scaled).then_some(if central.is_some() {
        LumaFilter::Normal
    } else {
        LumaFilter::Affine
    });
    let grid = Grid {
        scope,
        fields,
        history: walker.hmvp_table().entries.clone(),
        prediction,
    };
    let view = if changed {
        let mv = grid.fields[0];
        if grid.fields.iter().any(|m| *m != mv) {
            grid.check_split()?;
            return Ok(Projection::Split(Split { grid, input: i }));
        }
        project(walker, refs, info, &i, scope, mv, None)?
    } else {
        *info
    };
    Ok(Projection::Leaf(view, Expected::Subblocks(grid)))
}

pub(in crate::decode) struct Split<'a> {
    grid: Grid,
    input: TemporalMergeInputs<'a>,
}

impl Split<'_> {
    // Write the §8.5.5.3 grid before any neighbouring CU can observe it.
    // The view has no transform data. The original CU, including all of
    // its residuals, is reconstructed once in Sampler::reconstruct.
    pub(in crate::decode) fn reconstruct<R: Copy>(
        self,
        walker: &mut CtuWalker<'_, '_>,
        cu: &CtuCu,
        info: &LeafCuInfo,
        refs: &VvcSliceReferences<R>,
        frame: &mut PictureBuffer,
    ) -> Result<Expected> {
        let rect = Rect {
            x: info.x0,
            y: info.y0,
            width: info.cb_width,
            height: info.cb_height,
        };
        let mut view = *cu;
        view.cu.w = SIDE;
        view.cu.h = SIDE;
        let empty = LeafCuResidual::default();
        let mut part = LeafCuInfo {
            cb_width: SIDE,
            cb_height: SIDE,
            tu_y_coded_flag: false,
            tu_cb_coded_flag: false,
            tu_cr_coded_flag: false,
            tu_joint_cbcr_residual_flag: false,
            tu_c_res_mode: 0,
            cu_sbt_flag: false,
            ..*info
        };
        let mut input = TemporalMergeInputs {
            cb_w: SIDE as i32,
            cb_h: SIDE as i32,
            ..self.input
        };
        let par = walker.sps().tool_flags.log2_parallel_merge_level_minus2 + 2;
        for (block, mv) in self.grid.blocks(rect, [SIDE; 2]) {
            view.cu.x = block.x;
            view.cu.y = block.y;
            part.x0 = block.x;
            part.y0 = block.y;
            input.xcb = block.x as i32;
            input.ycb = block.y as i32;
            let dispatch = project(
                walker,
                refs,
                &part,
                &input,
                self.grid.scope,
                mv,
                Some((rect, par)),
            )?;
            walker
                .reconstruct_leaf_cu(&view, &dispatch, &empty, frame)
                .map_err(backend)?;
            if walker.hmvp_table().entries != self.grid.history {
                return Err(DecodeError::InconsistentPicture);
            }
            if Capture::uniform_motion(walker.motion_field(), block).ok() != Some(mv) {
                return Err(DecodeError::Unsupported(self.grid.scope.motion()));
            }
        }
        Ok(Expected::Subblocks(self.grid))
    }
}

// The walker exposes no mutation of its motion field. Use two identical
// control points solely for reconstruction, preserving the original
// skip and subblock flags. This writes every 4×4 cell without changing
// HMVP. The neighbour context ORs the affine and subblock flags.
// Keep projected cells out of later inherited-candidate derivations.
// For a single view §8.8.3.4 uses max(8, nCb / numSb) on both grids
// with identical edges and the same length cap. With split views,
// Capture uses the coded CU and TU edges for the entire filter pass.
fn project<R: Copy>(
    walker: &CtuWalker<'_, '_>,
    refs: &VvcSliceReferences<R>,
    info: &LeafCuInfo,
    input: &TemporalMergeInputs<'_>,
    scope: Scope,
    wanted: MvField,
    split: Option<(Rect, u32)>,
) -> Result<LeafCuInfo> {
    // Table 16. Both control points of every view carry the unrounded
    // SbCol vector. A split changes geometry only, never the MV precision.
    let shift = AmvrShift::for_affine(true, 0);
    let field = walker.motion_field();
    let inherited = affine::projection_predictors(walker, info, refs)?;
    let mut predictors = [[MotionVector::ZERO; 2]; 2];
    for (list, used) in [wanted.pred_flag_l0, wanted.pred_flag_l1]
        .into_iter()
        .enumerate()
    {
        if !used {
            continue;
        }
        // (819–830) try list X before the opposite list. A prior view's
        // constant CPMVs are valid only for compensating this projection.
        if let Some(cp) = inherited[list].or(inherited[1 - list]) {
            let [a, b, _] = cp.cpmvs;
            predictors[list] = [a, b].map(|mv| amvp::round_mv_amvr(mv, shift));
            continue;
        }
        let poc = |n, idx| mmvd::active(refs, n, idx)?.source.poc();
        let ctx = AffineMvpRefContext {
            list: if list == 0 { RefList::L0 } else { RefList::L1 },
            current_ref_poc: poc(list, SBCOL_REF_IDX).ok_or(DecodeError::MissingReference)?,
            poc_of_l0_ref: &|idx| poc(0, idx),
            poc_of_l1_ref: &|idx| poc(1, idx),
        };
        // §§8.5.5.7–8. Without a proven inherited predictor we still
        // require exact agreement at every cell before accepting the view.
        let at = |x, y| {
            let m = field.get_at_luma(x, y);
            let pair = |mv| {
                let mv = amvp::round_mv_amvr(mv, shift);
                AffineCpmvs::new_4param(mv, mv)
            };
            NeighbourAffineQuery {
                available: m.available && m.mode_inter,
                pred_flag_l0: m.pred_flag_l0,
                pred_flag_l1: m.pred_flag_l1,
                ref_idx_l0: m.ref_idx_l0,
                ref_idx_l1: m.ref_idx_l1,
                cpmvs_l0: pair(m.mv_l0),
                cpmvs_l1: pair(m.mv_l1),
                ..NeighbourAffineQuery::UNAVAILABLE
            }
        };
        let (x, y) = (input.xcb, input.ycb);
        let (right, bottom) = (x + input.cb_w, y + input.cb_h);
        // §8.5.5.7. Only prior views in this CU have known constant
        // control points. A0 is below the raster cursor. A1, B0, B1
        // and B2 use the same ordered list / POC match as the corners.
        if let Some((rect, par)) = split {
            let neighbours = [
                (x - 1, bottom - 1),
                (right, y - 1),
                (right - 1, y - 1),
                (x - 1, y - 1),
            ]
            .map(|(nx, ny)| {
                if nx < rect.x as i32
                    || ny < rect.y as i32
                    || nx >= (rect.x + rect.width) as i32
                    || (x >> par == nx >> par && y >> par == ny >> par)
                {
                    NeighbourAffineQuery::UNAVAILABLE
                } else {
                    at(nx, ny)
                }
            });
            let prior = pick_constructed_corner(&neighbours, &ctx);
            if prior.available {
                predictors[list] = [prior.mv; 2];
                continue;
            }
        }
        let tl = pick_constructed_corner(&[at(x - 1, y - 1), at(x, y - 1), at(x - 1, y)], &ctx);
        let tr = pick_constructed_corner(&[at(right - 1, y - 1), at(right, y - 1)], &ctx);
        let bl = pick_constructed_corner(&[at(x - 1, bottom - 1), at(x - 1, bottom)], &ctx);
        let candidates = build_affine_mvp_cand_list(AffineMvpListInputs {
            constructed_corners: [tl, tr, bl],
            constructed_full: derive_constructed_affine_mvp_candidate(tl, tr, bl, 2, shift),
            temporal_col: derive_temporal_merge_candidate(&TemporalMergeInputs {
                x: list as u32,
                current_ref_poc: ctx.current_ref_poc,
                ..input.clone()
            })
            .map(|m| amvp::round_mv_amvr(m.mv_l0, shift)),
            ..Default::default()
        });
        let [a, b, _] = candidates[0].cp_mvs;
        predictors[list] = [a, b];
    }
    let (mut view, _) = mmvd::dispatch(info, wanted, shift, |list, _, mv| {
        let [a, _] = predictors[usize::from(list == amvp::RefList::L1)];
        mmvd::checked_delta(mv, a, shift, scope.motion())
    })?
    .ok_or(DecodeError::InconsistentPicture)?;
    // (662–667) accumulate the first difference into the second.
    let second = |[a, b]: [MotionVector; 2]| mmvd::checked_delta(a, b, shift, scope.motion());
    let cp = &mut view.inter.non_merge;
    cp.inter_affine_flag = true;
    cp.mvd_cp1_l0 = second(predictors[0])?;
    cp.mvd_cp1_l1 = second(predictors[1])?;
    Ok(view)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{VvcLayerId, access::VvcReferenceScale, output::VvcReferenceBinding};

    pub(super) fn mixed() -> VvcSliceReferences<()> {
        let st = VvcReferenceBinding {
            target: VvcReferenceTarget::ShortTerm(0),
            source: VvcReferenceSource::Picture { id: (), poc: 0 },
            active: true,
            scale: Some(VvcReferenceScale {
                x: 1 << 14,
                y: 1 << 14,
                constraints_active: false,
                translation: Some([0; 2]),
            }),
        };
        let ilrp = VvcReferenceBinding {
            target: VvcReferenceTarget::InterLayer {
                layer_id: VvcLayerId::BASE,
                poc: 4,
            },
            source: VvcReferenceSource::Picture { id: (), poc: 4 },
            ..st
        };
        VvcSliceReferences {
            lists: [vec![st, ilrp], vec![st, ilrp]],
            collocated: Some(st.source),
        }
    }

    #[test]
    fn native_affine_needs_only_unscaled_ilrps_in_both_active_lists() {
        use super::super::native_ilrp_affine;
        use crate::VvcChromaFormat::{Monochrome, Yuv420, Yuv422, Yuv444};
        let eligible = |refs: &VvcSliceReferences<()>| native_ilrp_affine(Yuv420 as u8, refs);
        let mut refs = mixed();
        let ilrp = refs.lists[1][1];
        assert!(!eligible(&refs));
        refs.collocated = Some(ilrp.source);
        refs.lists = [vec![ilrp; 2], vec![ilrp; 2]];
        assert!(eligible(&refs));
        for other in [Monochrome, Yuv422, Yuv444] {
            assert!(!native_ilrp_affine(other as u8, &refs));
        }
        for list in 0..2 {
            // Even a unit ratio with displaced windows activates RPR.
            for ratio in [1 << 14, 1 << 13] {
                let mut scaled = refs.clone();
                let scale = scaled.lists[list][1].scale.as_mut().unwrap();
                scale.x = ratio;
                scale.constraints_active = true;
                scale.translation = (ratio == 1 << 14).then_some([4, 0]);
                assert!(!eligible(&scaled));
                scaled.lists[list][1].scale = None;
                assert!(!eligible(&scaled));
                scaled.lists[list][1].active = false;
                assert!(eligible(&scaled));
            }
        }
    }

    #[test]
    fn zero_slots_must_resolve_to_their_own_active_pictures() {
        for list in 0..2 {
            let mut refs = mixed();
            refs.lists[list].swap(0, 1);
            refs.lists[list][0]
                .scale
                .as_mut()
                .unwrap()
                .constraints_active = true;
            let pair = slots(&refs, 4).unwrap();
            assert!(pair[list].long_term && pair[list].scaled);
            assert!(!pair[1 - list].long_term && !pair[1 - list].scaled);
            assert!(matches!(
                slots(&refs, 0),
                Err(DecodeError::InconsistentPicture)
            ));
            let slot = refs.lists[list][0];
            refs.lists[list][0].active = false;
            assert!(matches!(
                slots(&refs, 4),
                Err(DecodeError::MissingReference)
            ));
            for source in [
                VvcReferenceSource::Missing,
                VvcReferenceSource::Generated { poc: 4 },
            ] {
                refs.lists[list][0] = VvcReferenceBinding { source, ..slot };
                assert!(matches!(
                    slots(&refs, 4),
                    Err(DecodeError::MissingReference)
                ));
            }
            refs.lists[list][0] = VvcReferenceBinding {
                scale: None,
                ..slot
            };
            assert!(matches!(
                slots(&refs, 4),
                Err(DecodeError::MissingReference)
            ));
        }
    }

    #[test]
    fn opposite_list_fallback_requires_an_absent_direction_and_no_backward_prediction() {
        let mv = MotionVector { x: 24, y: -12 };
        let mut col = ColBlockMotion {
            mode_inter: true,
            pred_flag_l0: true,
            poc_l0: 4,
            mv_l0: mv,
            ..Default::default()
        };
        assert_eq!(long_term(col, 0, 4, false), Some(mv));
        assert_eq!(long_term(col, 1, 4, false), None);
        assert_eq!(long_term(col, 1, 4, true), Some(mv));
        // An available STRP on the requested list ends the search.
        col.pred_flag_l1 = true;
        col.poc_l1 = 0;
        assert_eq!(long_term(col, 1, 4, true), None);
        col.poc_l1 = 4;
        assert_eq!(long_term(col, 1, 4, false), Some(MotionVector::ZERO));
    }

    #[test]
    fn a1_must_not_displace_the_collocated_block_inside_a_parallel_merge_region() {
        let refs = mixed();
        let mut field = MotionField::new(32, 32);
        let left = MvField {
            available: true,
            mode_inter: true,
            pred_flag_l1: true,
            ref_idx_l1: 0,
            mv_l1: MotionVector { x: 32, y: 0 },
            ..Default::default()
        };
        field.write_block(0, 0, 4, 8, left);
        let moved = MotionVector { x: 2, y: 0 };
        // A vertical ternary split can place an 8×8 CU at x=4.
        // A1=(3,7) then shares an 8×8 region but not a 4×4 one.
        assert_eq!(shifts(&field, &refs, 0, [4, 0], 8, 2), [moved; 2]);
        assert_eq!(
            shifts(&field, &refs, 0, [4, 0], 8, 3),
            [moved, MotionVector::ZERO]
        );
        field.write_block(4, 0, 4, 8, left);
        assert_eq!(shifts(&field, &refs, 0, [8, 0], 8, 3), [moved; 2]);
        assert_eq!(
            shifts(&field, &refs, 0, [8, 0], 8, 5),
            [moved, MotionVector::ZERO]
        );
        // Identical motion pointing to the ILRP cannot affect ColPic.
        field.write_block(
            0,
            0,
            8,
            8,
            MvField {
                ref_idx_l1: 1,
                ..left
            },
        );
        assert_eq!(
            shifts(&field, &refs, 0, [8, 0], 8, 5),
            [MotionVector::ZERO; 2]
        );
    }

    #[test]
    fn split_requires_sbcol_and_preserves_sixteenths_on_both_lists() {
        let left = MotionVector { x: 28, y: 128 };
        let l0 = MotionVector { x: -144, y: 0 };
        let l1 = MotionVector { x: -32, y: 0 };
        let mut grid = Grid {
            scope: Scope::Mixed,
            fields: vec![
                temporal_merge(None, Some(left)).unwrap(),
                temporal_merge(Some(l0), Some(l1)).unwrap(),
            ],
            history: Vec::new(),
            prediction: Some(LumaFilter::Normal),
        };
        grid.check_split().unwrap();
        grid.prediction = Some(LumaFilter::Affine);
        assert!(matches!(
            grid.check_split(),
            Err(DecodeError::Unsupported(NONUNIFORM))
        ));
        grid.prediction = Some(LumaFilter::Normal);
        grid.fields[1].mv_l0.y = -2;
        grid.fields[0].mv_l1.x += 1;
        grid.check_split().unwrap();
        grid.fields[1].mv_l0.y = -(1 << 17) - 1;
        assert!(matches!(
            grid.check_split(),
            Err(DecodeError::Unsupported(PRECISION))
        ));
        grid.fields[1].mv_l0 = l0;
        grid.fields[0].mv_l1.x = 1 << 17;
        assert!(matches!(
            grid.check_split(),
            Err(DecodeError::Unsupported(PRECISION))
        ));
        grid.scope = Scope::Independent;
        assert!(matches!(
            grid.check_split(),
            Err(DecodeError::Unsupported(
                "independent SbTMVP nonuniform motion precision"
            ))
        ));
    }

    #[test]
    fn a_list_change_is_valid_between_subblocks_but_not_inside_one() {
        // VTM 24.0 vtm-tmvp-grid, upper POC 3. Units are 1/16 luma samples.
        let rect = Rect {
            x: 64,
            y: 16,
            width: 32,
            height: 16,
        };
        let mut field = MotionField::new(96, 96);
        let top = MvField {
            available: true,
            mode_inter: true,
            pred_flag_l0: true,
            ref_idx_l0: 0,
            ref_idx_l1: -1,
            mv_l0: MotionVector { x: -32, y: 0 },
            ..Default::default()
        };
        let bottom = MvField {
            mv_l0: MotionVector { x: 62, y: 0 },
            mv_l1: MotionVector { x: -62, y: 0 },
            ref_idx_l1: 0,
            pred_flag_l1: true,
            ..top
        };
        field.write_block(64, 16, 32, 8, top);
        field.write_block(64, 24, 32, 8, bottom);
        let grid = Grid {
            scope: Scope::Mixed,
            fields: vec![top, top, top, top, bottom, bottom, bottom, bottom],
            history: vec![bottom, top],
            prediction: None,
        };
        let history = [bottom, top];
        grid.verify(&field, &history, rect).unwrap();
        assert!(matches!(
            grid.verify(&field, &[top, bottom], rect),
            Err(DecodeError::InconsistentPicture)
        ));
        field.write_block(92, 28, 4, 4, top);
        assert!(matches!(
            grid.verify(&field, &history, rect),
            Err(DecodeError::Unsupported(PROJECTION))
        ));
        field.write_block(
            88,
            24,
            8,
            8,
            MvField {
                ref_idx_l1: 1,
                ..bottom
            },
        );
        assert!(matches!(
            grid.verify(&field, &history, rect),
            Err(DecodeError::Unsupported(PROJECTION))
        ));
    }
}
