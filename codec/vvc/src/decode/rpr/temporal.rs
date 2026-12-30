//! H.266 V4 §§8.5.2.9–12. Resolve the selected collocated picture and
//! preserve its reference POCs for long-term inter-layer marking.
use super::{
    DecodeError, Projection, Result, Sampler, SliceType, StrpAffine, VvcChromaFormat,
    VvcReferenceSource, VvcReferenceTarget, VvcSliceReferences, backend, mmvd, subblock,
};
use oxideav_h266::{
    amvp::{AmvpRefContext, MAX_MVP_CAND, RefList, derive_spatial_mvp_candidates},
    amvr::AmvrShift,
    coding_tree::TreeType,
    ctu::CtuWalker,
    inter::{
        MotionVector, MvField, ReferencePicture, TemporalMergeInputs, compress_temporal_mv,
        derive_mmvd_offset, derive_temporal_collocated_at, derive_temporal_merge_candidate,
    },
    leaf_cu::{CuPredMode, LeafCuInfo},
};

mod geometric;
pub(in crate::decode) use geometric::Geometric;

const MIXED_PRECISION: &str = "mixed inter-layer temporal MVP precision";

impl Sampler<'_> {
    pub(super) fn resampled_direct_prediction<R>(
        &self,
        walker: &CtuWalker<'_, '_>,
        info: &LeafCuInfo,
        refs: &VvcSliceReferences<R>,
    ) -> bool {
        info.tree == TreeType::SingleTree
            && self.single_region
            && self.chroma == VvcChromaFormat::Yuv420
            && walker.slice_header().sh_slice_type == SliceType::B
            // §§8.5.6.7 and 8.5.7. With a native ColPic, only
            // CIIP uses the walker's original regular merge list here.
            && ((self.mixed_prediction_lists && (self.col_slot.is_none() || info.inter.merge_data.ciip_flag))
                || geometric::resampled_ilrp(refs, self.col_slot))
    }

    pub(in crate::decode) fn inter_input<R: Copy>(
        &self,
        walker: &CtuWalker<'_, '_>,
        info: &LeafCuInfo,
        refs: &VvcSliceReferences<R>,
    ) -> Result<Option<Projection>> {
        if info.pred_mode != CuPredMode::Inter {
            return Ok(None);
        }
        let merge = &info.inter.merge_data;
        let subblock = merge.merge_subblock_flag || info.inter.non_merge.inter_affine_flag;
        if subblock && walker.slice_header().sh_slice_type == SliceType::P {
            if info.tree != TreeType::SingleTree || matches!(self.strp_affine, StrpAffine::Disabled)
            {
                return Err(DecodeError::Unsupported(super::UNSUPPORTED_PREDICTION));
            }
            // §§8.5.5.2–3 and 8.5.5.6. Without inter motion neither
            // SbCol nor the bottom-right corner can change the merge list.
            // Explicit affine AMVP queries the original walker directly.
            if merge.merge_subblock_flag
                && let StrpAffine::Collocated { field, has_inter } = &self.strp_affine
                && *has_inter
                    .get_or_init(|| field.field.iter().any(|m| m.available && m.mode_inter))
            {
                return Err(DecodeError::Unsupported(
                    "RPR P slice temporal subblock merge",
                ));
            }
            return subblock::resampled_affine(walker, refs, info, &self.projected_sbcol).map(Some);
        }
        let direct = (self.col_slot.is_some() || merge.gpm_flag || subblock)
            && self.resampled_direct_prediction(walker, info, refs);
        if direct && !merge.gpm_flag && !subblock {
            // §8.3.3. The walker already has the actual list markings
            // and ColPic. Keep CIIP's merge index and Planar prediction.
            return Ok(None);
        }
        let Some((list, index)) = self.col_slot else {
            if direct {
                return self.direct_projection(walker, info, refs, None).map(Some);
            }
            return Ok(self
                .mmvd_input(walker, info, refs)?
                .map(Projection::translation));
        };
        // The signalled ColPic may itself be the ILRP. A zero
        // temporal distance does not suppress a long-term pair.
        let Some(poc) = crate::decode::layered::active_ilrp_poc(refs) else {
            return Ok(None);
        };
        if info.tree != TreeType::SingleTree || merge.ciip_flag {
            return Err(DecodeError::Unsupported(
                "mixed inter-layer temporal MVP mode",
            ));
        }
        let binding = refs.lists[list]
            .get(index)
            .filter(|r| r.active)
            .ok_or(DecodeError::MissingReference)?;
        let VvcReferenceSource::Picture { poc: col_poc, .. } = binding.source else {
            return Err(DecodeError::MissingReference);
        };
        let col = self.pictures.get(binding.target, col_poc)?;
        let t = Temporal::new(walker, info, refs, poc, list, &col.picture);
        if direct {
            // The plan omits only a field with no possible LT candidate.
            let temporal = col.picture.motion_field.is_some().then_some(t);
            return self
                .direct_projection(walker, info, refs, temporal)
                .map(Some);
        }
        if col.picture.motion_field.is_none() {
            return Err(DecodeError::MissingReference);
        }
        let inter_layer_col = matches!(binding.target, VvcReferenceTarget::InterLayer { .. });
        if info.inter.non_merge.inter_affine_flag {
            if self.mixed_prediction_lists {
                return subblock::resampled_affine(walker, refs, info, &self.projected_sbcol)
                    .map(Some);
            }
            if !inter_layer_col {
                return Err(DecodeError::Unsupported(
                    "mixed inter-layer temporal MVP mode",
                ));
            }
            let affine = subblock::Affine::explicit(walker, refs, info)?;
            return Ok(Some(Projection::Leaf(
                *info,
                super::Expected::Affine(affine),
            )));
        }
        if merge.gpm_flag {
            // §§8.5.2.11–12 and 8.5.4.2. Use the selected ColPic's
            // field for both slot-zero requests. A same-layer STRP
            // can contribute to either partition of a mixed RPL.
            let local = self.mixed_prediction_lists
                && matches!(binding.target, VvcReferenceTarget::ShortTerm(_));
            if !(inter_layer_col || local) {
                return Err(DecodeError::Unsupported(
                    "mixed inter-layer temporal MVP mode",
                ));
            }
            return t
                .geometric(walker, info, self.mixed_prediction_lists)
                .map(Some);
        }
        if merge.merge_subblock_flag {
            let tools = &walker.sps().tool_flags;
            let local = matches!(binding.target, VvcReferenceTarget::ShortTerm(_))
                && (!tools.affine_enabled_flag || self.mixed_prediction_lists);
            if !tools.sbtmvp_enabled_flag
                || (merge.merge_subblock_idx != 0 && !tools.affine_enabled_flag)
                || !(local || inter_layer_col)
            {
                return Err(DecodeError::Unsupported(if inter_layer_col {
                    "non-SbCol candidate with inter-layer ColPic"
                } else {
                    subblock::MIXED_MERGE
                }));
            }
            return subblock::prepare(walker, refs, info, t.input, &self.projected_sbcol).map(Some);
        }
        let projected = if info.inter.general_merge_flag {
            t.merge(walker, info, self.mmvd_fullpel)
        } else {
            t.amvp(walker, info)
        }?;
        Ok(projected.map(Projection::translation))
    }

    // §§8.5.4.2, 8.5.5.3 and 8.5.7. Keep the coded candidate indices.
    // RPR applies to the selected references, never to ColPic's field.
    fn direct_projection<R: Copy>(
        &self,
        walker: &CtuWalker<'_, '_>,
        info: &LeafCuInfo,
        refs: &VvcSliceReferences<R>,
        temporal: Option<Temporal<'_, R>>,
    ) -> Result<Projection> {
        let merge = &info.inter.merge_data;
        let tools = &walker.sps().tool_flags;
        let Some(t) = temporal else {
            if merge.gpm_flag {
                return Geometric::resampled(walker, info, refs, None);
            }
            if tools.affine_enabled_flag {
                return subblock::resampled_affine(walker, refs, info, &self.projected_sbcol);
            }
            return Err(DecodeError::Unsupported("resampled subblock padding"));
        };
        if !t.input.current_ref_long_term {
            return Err(DecodeError::InconsistentPicture);
        }
        if merge.gpm_flag {
            let candidate = temporal_merge(t.motion(0, 0)?[0], t.motion(1, 0)?[0]);
            return Geometric::resampled(walker, info, refs, candidate);
        }
        if tools.affine_enabled_flag && info.inter.non_merge.inter_affine_flag {
            // §8.5.5.7. The walker has the actual LT lists and ColPic.
            // AMVP uses its own predictor list, independent of SbCol.
            return subblock::resampled_affine(walker, refs, info, &self.projected_sbcol);
        }
        if tools.sbtmvp_enabled_flag
            && merge.merge_subblock_flag
            && (merge.merge_subblock_idx == 0 || tools.affine_enabled_flag)
        {
            return subblock::prepare(walker, refs, info, t.input, &self.projected_sbcol);
        }
        Err(DecodeError::Unsupported(
            "resampled temporal affine candidate",
        ))
    }
}

struct Temporal<'a, R> {
    refs: &'a VvcSliceReferences<R>,
    input: TemporalMergeInputs<'a>,
}

impl<'a, R: Copy> Temporal<'a, R> {
    fn new(
        walker: &CtuWalker<'_, '_>,
        info: &LeafCuInfo,
        refs: &'a VvcSliceReferences<R>,
        poc: i32,
        list: usize,
        col_pic: &'a ReferencePicture,
    ) -> Self {
        let layout = walker.layout();
        Self {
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
                current_ref_long_term: walker.motion_field().is_long_term(poc),
                col_pic,
                // Both paths validate the per-cell POC export up front.
                // No inter cell can use this backend fallback argument.
                col_ref_poc: poc,
                x: 0,
                no_backward_pred: refs
                    .lists
                    .iter()
                    .flatten()
                    .filter(|r| r.active)
                    .all(|r| r.source.poc().is_some_and(|p| p <= poc)),
                collocated_from_l0: list == 0,
            },
        }
    }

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
            let Some(refined) =
                mmvd::refine_mmvd(self.refs, self.input.current_poc, field, offset, same_base)?
            else {
                return Ok(None);
            };
            field = refined;
        } else if same_base {
            return Ok(None);
        }
        mmvd::finish_merge(&mut field, info);
        let shift = mixed_merge_shift(info, field);
        self.dispatch(walker, info, field, shift)
    }

    // §§8.5.2.8–10. Explicit MVP uses the parsed reference and MVP
    // indices. Apply the coded difference at the signalled precision.
    fn amvp(
        &self,
        walker: &CtuWalker<'_, '_>,
        info: &LeafCuInfo,
    ) -> Result<Option<(LeafCuInfo, MvField)>> {
        let field = mmvd::amvp_field(info, |list, idx, shift, flag| {
            self.predictors(walker, list, idx, shift, flag)
        })?;
        let Some(field) = field else { return Ok(None) };
        let shift = mmvd::projection_shift(info, field);
        self.dispatch(walker, info, field, shift)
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
            current_ref_long_term: self.input.current_ref_long_term
                && matches!(binding.target, VvcReferenceTarget::InterLayer { .. }),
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
        );
        // Either list construction takes its needed prefix of the same history.
        let history = walker
            .history_mvp_candidates(ctx.list, idx, shift, MAX_MVP_CAND)
            .map_err(backend)?;
        Ok(mmvd::select_pair(
            spatial,
            self.motion(list, idx)?,
            &history,
            shift,
            flag,
        ))
    }

    fn dispatch(
        &self,
        walker: &CtuWalker<'_, '_>,
        info: &LeafCuInfo,
        field: MvField,
        shift: AmvrShift,
    ) -> Result<Option<(LeafCuInfo, MvField)>> {
        mmvd::dispatch(info, field, shift, |list, idx, mv| {
            let native =
                self.predictors(walker, usize::from(list == RefList::L1), idx, shift, 0)?[0];
            mmvd::checked_delta(mv, native, shift, MIXED_PRECISION)
        })
    }
}

// §§8.5.2.2, 8.5.2.12. A regular merge inherits the unrounded temporal
// vector without a coded difference. Only the walker's reconstruction
// view needs a difference. Keep the original half-pel filter and MMVD
// constraints, and leave explicit AMVP at its signalled precision.
fn mixed_merge_shift(info: &LeafCuInfo, field: MvField) -> AmvrShift {
    let shift = mmvd::projection_shift(info, field);
    if !info.inter.merge_data.mmvd_merge_flag
        && field.hpel_if_idx == 0
        && [field.mv_l0, field.mv_l1]
            .into_iter()
            .any(|mv| oxideav_h266::amvp::round_mv_amvr(mv, shift) != mv)
    {
        mmvd::INTERNAL_PRECISION
    } else {
        shift
    }
}

pub(super) fn temporal_merge(
    l0: Option<MotionVector>,
    l1: Option<MotionVector>,
) -> Option<MvField> {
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
    bottom_right(i)
        .and_then(|(x, y)| long_term_at(i, x, y))
        .or_else(|| long_term_at(i, i.xcb + i.cb_w / 2, i.ycb + i.cb_h / 2))
}

fn bottom_right(i: &TemporalMergeInputs<'_>) -> Option<(i32, i32)> {
    let (x, y) = (i.xcb + i.cb_w, i.ycb + i.cb_h);
    (y >> i.ctb_log2_size_y == i.ycb >> i.ctb_log2_size_y && x < i.pic_w && y < i.pic_h)
        .then_some((x & !7, y & !7))
}

fn long_term_at(i: &TemporalMergeInputs<'_>, x: i32, y: i32) -> Option<MotionVector> {
    let field = i.col_pic.motion_field.as_ref()?;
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
}

// §8.5.5.6 (770–780). Use slot zero of each current list and the
// selected cell's own reference in ColPic. Only the bottom-right
// position contributes, with neither a centre retry nor AMVR rounding.
// Return the specified corner and the walker's corner in that order.
pub(super) fn affine_corners(
    i: &TemporalMergeInputs<'_>,
    [l0, l1]: [(i32, bool); 2],
) -> [Option<MvField>; 2] {
    let Some((x, y)) = bottom_right(i) else {
        return [None; 2];
    };
    let one = |list, (current_ref_poc, current_ref_long_term)| {
        let input = TemporalMergeInputs {
            x: list,
            current_ref_poc,
            current_ref_long_term,
            ..i.clone()
        };
        let native = derive_temporal_collocated_at(&input, x, y).map(|m| m.mv_l0);
        // Only an unmarked direct ILRP needs a separate projection.
        let actual = if current_ref_poc == i.current_poc && !current_ref_long_term {
            long_term_at(&input, x, y)
        } else {
            native
        };
        [actual, native]
    };
    let (l0, l1) = (one(0, l0), one(1, l1));
    std::array::from_fn(|n| temporal_merge(l0[n], l1[n]))
}

#[test]
fn mixed_merge_preserves_fine_motion_without_selecting_a_different_filter() {
    let mut info = LeafCuInfo::default();
    info.inter.general_merge_flag = true;
    let quarter = AmvrShift::for_inter(false, 0);
    let mv = MotionVector { x: 72, y: -2 };
    for (l0, l1) in [(Some(mv), None), (None, Some(mv))] {
        let mut field = temporal_merge(l0, l1).unwrap();
        assert_eq!(mixed_merge_shift(&info, field), mmvd::INTERNAL_PRECISION);
        info.inter.merge_data.mmvd_merge_flag = true;
        assert_eq!(mixed_merge_shift(&info, field), quarter);
        info.inter.merge_data.mmvd_merge_flag = false;
        field.hpel_if_idx = 1;
        assert_eq!(
            mixed_merge_shift(&info, field),
            AmvrShift::for_inter(true, 0)
        );
    }
    let exact = temporal_merge(Some(MotionVector { x: 72, y: -4 }), None).unwrap();
    assert_eq!(mixed_merge_shift(&info, exact), quarter);
}

#[test]
fn long_term_selection_checks_the_selected_list_before_trying_the_centre() {
    use oxideav_h266::{inter::MotionField, reconstruct::PictureBuffer};
    use std::sync::Arc;

    let mut field = MotionField::new(32, 64);
    field.ref_pocs = vec![(i32::MIN, i32::MIN); field.field.len()];
    let mv = |x| MotionVector { x, y: 0 };
    // The bottom right cell has an STRP in L0, an ILRP in L1.
    let br = (4 * field.blocks_w + 4) as usize;
    field.field[br] = temporal_merge(Some(mv(12)), Some(mv(131071))).unwrap();
    field.ref_pocs[br] = (4, 6);
    let next_row = (8 * field.blocks_w + 4) as usize;
    field.field[next_row] = temporal_merge(Some(mv(20)), None).unwrap();
    field.ref_pocs[next_row] = (6, i32::MIN);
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
        current_ref_long_term: false,
        col_pic: &col,
        col_ref_poc: 8,
        x: 0,
        no_backward_pred: true,
        collocated_from_l0: false,
    };
    assert_eq!(long_term(&i), Some(mv(28)));
    // §8.5.5.6. In the ILRP case the bottom-right STRP is
    // unavailable to L0. The centre would produce 28, but only
    // regular TMVP may retry it. Native zero-distance scaling
    // instead keeps L0 and drops the L1 ILRP.
    let mut corner = TemporalMergeInputs {
        current_poc: col.poc,
        current_ref_poc: col.poc,
        col_ref_poc: col.poc,
        xcb: 4,
        ycb: 4,
        ..i.clone()
    };
    let slots = [(corner.current_ref_poc, corner.current_ref_long_term); 2];
    assert_eq!(
        affine_corners(&corner, slots),
        [
            temporal_merge(None, Some(mv(131071))),
            temporal_merge(Some(mv(0)), None)
        ]
    );
    // With backward prediction the flag selects the same source
    // list for both requested slots. No other corner is substituted.
    corner.no_backward_pred = false;
    let zero = temporal_merge(Some(mv(0)), Some(mv(0)));
    assert_eq!(affine_corners(&corner, slots), [None, zero]);
    corner.collocated_from_l0 = true;
    let long = temporal_merge(Some(mv(131071)), Some(mv(131071)));
    assert_eq!(affine_corners(&corner, slots), [long, None]);
    corner.ycb = 16; // The bottom-right sample lies in the next CTU row.
    assert_eq!(long_term_at(&corner, 16, 32), Some(mv(20)));
    assert_eq!(affine_corners(&corner, slots), [None; 2]);
    corner.ycb = 0;
    // Test the right boundary before snapping (20,16) to (16,16).
    corner.pic_w = 20;
    assert_eq!(affine_corners(&corner, slots), [None; 2]);
    i.x = 1;
    assert_eq!(long_term(&i), Some(mv(131071)));
    i.no_backward_pred = false;
    assert_eq!(long_term(&i), Some(mv(28)));
    i.collocated_from_l0 = true;
    assert_eq!(long_term(&i), Some(mv(131071)));
    i.xcb = 16;
    assert_eq!(long_term(&i), None);
}
