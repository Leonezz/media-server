//! H.266 V4 §§8.5.5.2, 8.5.5.6–7 and 8.5.5.9. Preserve the coded
//! syntax, PROF, transform and deblocking. Verify every affine cell.
use super::{
    AFFINE_SB_SIZE, AffineCpmvs, AmvrShift, CtuWalker, DecodeError, LeafCuInfo, MotionField,
    MotionModel, MotionVector, MvField, Rect, RefList, Result, TemporalMergeInputs,
    VvcSliceReferences, backend, mmvd,
};
use oxideav_h266::{
    affine::{
        DiffMvArray, SubblockMvGrid, cb_prof_flag_lx, derive_prof_diff_mv_array,
        derive_subblock_mvs,
    },
    affine_amvp::{AffineMvpCandidate, cumulate_affine_mvd_cp, derive_final_affine_cpmvs},
    affine_merge::{
        AffineCpRecord, AffineMergeCandidate, ConstructedAffineFlags, InheritedAffineCandidate,
        MAX_SUBBLOCK_MERGE_CAND,
        SubblockMergeCandidateKind::{self, Const, InheritedA, InheritedB, Zero},
        SubblockMergeList, SubblockMergeListInputs, affine_neighbour_positions,
        build_subblock_merge_cand_list, derive_constructed_affine_merge_candidates,
    },
    amvr::apply_amvr_shift,
    leaf_cu::InterPredDir,
};

// Projecting SbCol to affine reconstruction writes synthetic control
// points. Keep just their footprint (one bit per 4×4 cell) so they
// can never enter either inherited cascade as a real affine CU.
#[derive(Default)]
pub(in crate::decode::rpr) struct ProjectedSbCol(Vec<u64>);

impl ProjectedSbCol {
    fn bit(field: &MotionField, x: u32, y: u32) -> (usize, u64) {
        let i = y / AFFINE_SB_SIZE * field.blocks_w + x / AFFINE_SB_SIZE;
        ((i / u64::BITS) as usize, 1 << (i % u64::BITS))
    }

    pub(in crate::decode::rpr) fn record(&mut self, field: &MotionField, r: Rect) {
        if self.0.is_empty() {
            self.0
                .resize(field.field.len().div_ceil(u64::BITS as usize), 0);
        }
        for y in (r.y..r.y + r.height).step_by(AFFINE_SB_SIZE as usize) {
            for x in (r.x..r.x + r.width).step_by(AFFINE_SB_SIZE as usize) {
                let (word, mask) = Self::bit(field, x, y);
                self.0[word] |= mask;
            }
        }
    }

    fn contains(&self, field: &MotionField, x: u32, y: u32) -> bool {
        let (word, mask) = Self::bit(field, x, y);
        self.0.get(word).is_some_and(|v| v & mask != 0)
    }

    // §§6.4.4 and 8.5.5.2, steps 3–6. Check both inherited cascades
    // before reading the three ordered spatial corners (756–769).
    fn spatial(
        &self,
        field: &MotionField,
        info: &LeafCuInfo,
        par: u32,
    ) -> Result<[AffineCpRecord; 3]> {
        let (x, y) = (info.x0 as i32, info.y0 as i32);
        let n = affine_neighbour_positions(x, y, info.cb_width, info.cb_height);
        let at = |(nx, ny)| {
            let mv = field.subblock_neighbour((x, y), (nx, ny), par);
            mv.available.then_some(mv)
        };
        for pos in [n.a0, n.a1, n.b0, n.b1, n.b2] {
            if at(pos).is_some() && self.contains(field, pos.0 as u32, pos.1 as u32) {
                return Err(DecodeError::Unsupported(
                    "projected SbTMVP in affine inheritance",
                ));
            }
        }
        let pick = |points: &[(i32, i32)]| corner(points.iter().copied().find_map(at));
        Ok([
            pick(&[n.b2, n.b3, n.a2]),
            pick(&[n.b1, n.b0]),
            pick(&[n.a1, n.a0]),
        ])
    }
}

// H.266 V4 §§8.5.5.2, 8.5.5.6. Both lists use these same spatial
// records. Keep an absent corner absent. It can rule out one ConstK
// without preventing a different model or zero padding.
fn corner(field: Option<MvField>) -> AffineCpRecord {
    let Some(m) = field else {
        return AffineCpRecord::UNAVAILABLE;
    };
    AffineCpRecord {
        available: true,
        pred_flag_l0: m.pred_flag_l0,
        pred_flag_l1: m.pred_flag_l1,
        ref_idx_l0: m.ref_idx_l0,
        ref_idx_l1: m.ref_idx_l1,
        mv_l0: m.mv_l0,
        mv_l1: m.mv_l1,
        bcw_idx: m.bcw_idx,
    }
}

// Both lists share the genuine neighbour control points. Their
// leading SbCol and fourth (temporal) corner may differ.
#[derive(Clone, Copy)]
struct Spatial {
    slice_type_b: bool,
    inherited: [InheritedAffineCandidate; 2],
    corners: [AffineCpRecord; 3],
}

pub(in crate::decode) struct Affine {
    lists: [Option<(i32, AffineCpmvs)>; 2],
    bcw: u8,
    history: Vec<MvField>,
}

fn inherited(
    walker: &CtuWalker<'_, '_>,
    info: &LeafCuInfo,
) -> Result<[InheritedAffineCandidate; 2]> {
    walker
        .inherited_affine_merge_candidates(
            info.x0 as i32,
            info.y0 as i32,
            info.cb_width,
            info.cb_height,
        )
        .map_err(backend)
}

impl Spatial {
    fn read(walker: &CtuWalker<'_, '_>, info: &LeafCuInfo, prior: &ProjectedSbCol) -> Result<Self> {
        Ok(Self {
            slice_type_b: walker.slice_header().sh_slice_type == super::SliceType::B,
            corners: prior.spatial(
                walker.motion_field(),
                info,
                walker.sps().tool_flags.log2_parallel_merge_level_minus2 + 2,
            )?,
            inherited: inherited(walker, info)?,
        })
    }
}

// §8.5.5.2 (685). Count the available SbCol, inherited and constructed
// candidates in order, including temporal models before spatial pairs.
// Identical CPMVs do not identify the candidate kind.
pub(super) fn resampled<R>(
    walker: &CtuWalker<'_, '_>,
    info: &LeafCuInfo,
    refs: &VvcSliceReferences<R>,
    prior: &ProjectedSbCol,
    sb_col_available: bool,
    fourth: Option<MvField>,
) -> Result<Affine> {
    if info.inter.non_merge.inter_affine_flag {
        return Affine::direct_amvp(walker, refs, info);
    }
    let list = candidates(
        info,
        Spatial::read(walker, info, prior)?,
        sb_col_available,
        fourth,
        walker.sps().tool_flags.six_param_affine_enabled_flag,
        walker.cu_tool_flags().max_num_subblock_merge_cand,
    );
    let (_, selected) = affine_candidate(
        &list,
        info.inter.merge_data.merge_subblock_idx,
        fourth.is_some(),
    )?;
    Affine::merge(walker, refs, selected)
}

// §§8.5.5.2, 8.5.5.5 and 8.5.5.6. RPR changes the sampling
// grid, not the inherited control points. Preserve the neighbour's
// full list identity, model and BCW just as for a native reference.
fn affine_candidate(
    list: &SubblockMergeList,
    index: u32,
    native_fourth: bool,
) -> Result<(SubblockMergeCandidateKind, AffineMergeCandidate)> {
    let (kind, selected) = list.pick(index).ok_or(DecodeError::InconsistentPicture)?;
    // (786–806). Const2–4 use the bottom-right temporal corner.
    // A projected list can have a different corner at the same index.
    if matches!(kind, InheritedA | InheritedB | Const(1 | 5 | 6) | Zero)
        || (native_fourth && matches!(kind, Const(2..=4)))
    {
        return Ok((kind, selected));
    }
    Err(DecodeError::Unsupported(
        "inter-layer temporal affine candidate",
    ))
}

pub(super) fn prepare<R>(
    walker: &CtuWalker<'_, '_>,
    refs: &VvcSliceReferences<R>,
    info: &LeafCuInfo,
    prior: &ProjectedSbCol,
    sbcol: [bool; 2],
    input: &TemporalMergeInputs<'_>,
) -> Result<(LeafCuInfo, Affine)> {
    let tools = &walker.sps().tool_flags;
    if !super::super::native_ilrp_affine(walker.sps().sps_chroma_format_idc, refs) {
        return Err(DecodeError::Unsupported(
            "inter-layer affine merge requires native 4:2:0 ILRPs",
        ));
    }
    let spatial = Spatial::read(walker, info, prior)?;
    let temporal = if tools.six_param_affine_enabled_flag {
        let zero = [(input.current_ref_poc, input.current_ref_long_term); 2];
        super::super::temporal::affine_corners(input, zero)
    } else {
        [None; 2]
    };
    let (view, selected) = dispatch(
        info,
        spatial,
        sbcol,
        temporal,
        tools.six_param_affine_enabled_flag,
        walker.cu_tool_flags().max_num_subblock_merge_cand,
    )?;
    Ok((view, Affine::merge(walker, refs, selected)?))
}

fn control_points<R>(
    refs: &VvcSliceReferences<R>,
    selected: AffineMergeCandidate,
) -> Result<[Option<(i32, AffineCpmvs)>; 2]> {
    let lists = [
        selected
            .pred_flag_l0
            .then_some((selected.ref_idx_l0, selected.cpmvs_l0)),
        selected
            .pred_flag_l1
            .then_some((selected.ref_idx_l1, selected.cpmvs_l1)),
    ];
    for (list, slot) in lists.iter().enumerate() {
        if let Some((index, _)) = slot {
            mmvd::active(refs, list, *index).ok_or(DecodeError::MissingReference)?;
        }
    }
    Ok(lists)
}

fn candidates(
    info: &LeafCuInfo,
    spatial: Spatial,
    sb_col_available: bool,
    fourth: Option<MvField>,
    six: bool,
    max: u32,
) -> SubblockMergeList {
    let [tl, tr, bl] = spatial.corners;
    let [inherited_a, inherited_b] = spatial.inherited;
    let constructed = derive_constructed_affine_merge_candidates(
        info.cb_width,
        info.cb_height,
        &[tl, tr, bl, corner(fourth)],
        ConstructedAffineFlags {
            sps_6param_affine_enabled_flag: six,
            slice_type_b: spatial.slice_type_b,
        },
    );
    build_subblock_merge_cand_list(SubblockMergeListInputs {
        max_num_cand: max,
        slice_type_b: spatial.slice_type_b,
        sb_col_available,
        inherited_a,
        inherited_b,
        constructed: &constructed,
    })
}

// (685–696). Count even the candidates we cannot reconstruct. SbCol
// and the fourth corner can independently move the selected slot or
// push it beyond the list limit. No pruning of equal motion vectors.
fn dispatch(
    info: &LeafCuInfo,
    spatial: Spatial,
    [coded_sb, native_sb]: [bool; 2],
    [coded_br, native_br]: [Option<MvField>; 2],
    six: bool,
    max: u32,
) -> Result<(LeafCuInfo, AffineMergeCandidate)> {
    if !info.cb_width.is_power_of_two()
        || !info.cb_height.is_power_of_two()
        || !(1..=MAX_SUBBLOCK_MERGE_CAND as u32).contains(&max)
    {
        return Err(DecodeError::InconsistentPicture);
    }
    let coded = candidates(info, spatial, coded_sb, coded_br, six, max);
    let index = info.inter.merge_data.merge_subblock_idx;
    // Never exchange candidate kinds merely because their grids coincide.
    let (kind, selected) = affine_candidate(&coded, index, false)?;
    let native = candidates(info, spatial, native_sb, native_br, six, max);
    let mut view = *info;
    if native.kinds[index as usize] != kind {
        let position = native.kinds[..native.len()]
            .iter()
            .position(|&k| k == kind)
            .ok_or(DecodeError::Unsupported(
                "inter-layer affine candidate outside native list",
            ))?;
        view.inter.merge_data.merge_subblock_idx = position as u32;
    }
    Ok((view, selected))
}

// §8.5.5.7 (836–840). An entire-picture CU has no inherited or
// constructed spatial predictors. At most one temporal predictor
// can be present. Slot one is therefore zero even when ColPic's
// long-term marking changes slot zero.
fn explicit_l0(info: &LeafCuInfo, picture: [u32; 2]) -> Result<AffineCpmvs> {
    let nm = &info.inter.non_merge;
    if info.inter.general_merge_flag
        || !nm.inter_affine_flag
        || info.x0 != 0
        || info.y0 != 0
        || [info.cb_width, info.cb_height] != picture
        || !nm.cu_affine_type_flag
        || nm.pred_dir != InterPredDir::PredL0
        || nm.ref_idx_l0 != 0
        || nm.mvp_l0_flag != 1
    {
        return Err(DecodeError::Unsupported(
            "inter-layer affine AMVP predictor",
        ));
    }
    fold_mvd(
        AffineMvpCandidate::from_single_mv(MotionVector::ZERO, 3),
        nm.amvr_shift,
        [nm.mvd_l0, nm.mvd_cp1_l0, nm.mvd_cp2_l0],
    )
}

// (165–176), (190), (660–667). Check lMvd before shifting and
// adding CP0's difference to each subsequent control point.
fn fold_mvd(
    predictor: AffineMvpCandidate,
    shift: AmvrShift,
    mvd: [MotionVector; 3],
) -> Result<AffineCpmvs> {
    if mvd.iter().any(|&mv| mmvd::clip(mv) != mv) {
        return Err(DecodeError::InconsistentPicture);
    }
    let scaled = mvd.map(|mv| apply_amvr_shift(mv, shift));
    let delta = cumulate_affine_mvd_cp(&scaled, predictor.num_cp_mv);
    Ok(derive_final_affine_cpmvs(&predictor, &delta))
}

impl Affine {
    // §§8.5.5.7–8. For STRPs and direct ILRPs the walker has the original
    // neighbours and any eligible temporal predictor. Query it before
    // reconstruction, preserving each list's slot, MVP flag and MVD.
    fn direct_amvp<R>(
        walker: &CtuWalker<'_, '_>,
        refs: &VvcSliceReferences<R>,
        info: &LeafCuInfo,
    ) -> Result<Self> {
        let nm = &info.inter.non_merge;
        let model = if nm.cu_affine_type_flag {
            MotionModel::Affine6Param
        } else {
            MotionModel::Affine4Param
        };
        let list = |list: RefList, idx, flag, mvd| {
            let slot = usize::from(list == RefList::L1);
            mmvd::active(refs, slot, idx).ok_or(DecodeError::MissingReference)?;
            let predicted = walker
                .affine_amvp_predictor(
                    info.x0 as i32,
                    info.y0 as i32,
                    info.cb_width,
                    info.cb_height,
                    model,
                    nm.amvr_shift,
                    list,
                    idx as u32,
                    flag,
                )
                .map_err(backend)?;
            fold_mvd(predicted, nm.amvr_shift, mvd).map(|cp| (idx, cp))
        };
        let mut lists = [None; 2];
        if nm.pred_dir != InterPredDir::PredL1 {
            lists[0] = Some(list(
                RefList::L0,
                nm.ref_idx_l0,
                nm.mvp_l0_flag,
                [nm.mvd_l0, nm.mvd_cp1_l0, nm.mvd_cp2_l0],
            )?);
        }
        if nm.pred_dir != InterPredDir::PredL0 {
            lists[1] = Some(list(
                RefList::L1,
                nm.ref_idx_l1,
                nm.mvp_l1_flag,
                [nm.mvd_l1, nm.mvd_cp1_l1, nm.mvd_cp2_l1],
            )?);
        }
        Ok(Self {
            lists,
            bcw: nm.bcw_idx,
            history: walker.hmvp_table().entries.clone(),
        })
    }

    fn merge<R>(
        walker: &CtuWalker<'_, '_>,
        refs: &VvcSliceReferences<R>,
        selected: AffineMergeCandidate,
    ) -> Result<Self> {
        Ok(Self {
            lists: control_points(refs, selected)?,
            bcw: selected.bcw_idx,
            history: walker.hmvp_table().entries.clone(),
        })
    }

    pub(in crate::decode::rpr) fn explicit<R>(
        walker: &CtuWalker<'_, '_>,
        refs: &VvcSliceReferences<R>,
        info: &LeafCuInfo,
    ) -> Result<Self> {
        if !super::super::native_ilrp_affine(walker.sps().sps_chroma_format_idc, refs) {
            return Err(DecodeError::Unsupported(
                "inter-layer affine AMVP requires native 4:2:0 ILRPs",
            ));
        }
        let layout = walker.layout();
        let cp = explicit_l0(info, [layout.pic_width_luma, layout.pic_height_luma])?;
        Ok(Self {
            lists: [Some((info.inter.non_merge.ref_idx_l0, cp)), None],
            bcw: 0,
            history: walker.hmvp_table().entries.clone(),
        })
    }

    pub(in crate::decode::rpr) fn verify(
        &self,
        walker: &CtuWalker<'_, '_>,
        r: Rect,
    ) -> Result<AffineGrid> {
        if self.history != walker.hmvp_table().entries {
            return Err(DecodeError::InconsistentPicture);
        }
        let verified = self.grid(r)?;
        verified.for_each_block(r, [1; 2], |sb, expected| {
            let actual = walker.motion_field().get_at_luma(sb.x as i32, sb.y as i32);
            if actual != expected {
                return Err(DecodeError::InconsistentPicture);
            }
            Ok(())
        })?;
        Ok(verified)
    }

    // §8.5.5.9 (880–887). The same 4×4 array applies to every luma
    // subblock of one list. Its fallback depends on the actual CU and
    // prediction direction, while RPR depends on the selected slot.
    pub(in crate::decode::rpr) fn prof<R>(
        &self,
        refs: &VvcSliceReferences<R>,
        r: Rect,
        disabled: bool,
    ) -> Result<[Option<DiffMvArray>; 2]> {
        if disabled {
            return Ok([None, None]);
        }
        let bi = self.lists.iter().all(Option::is_some);
        let derive = |list: usize| {
            let Some((index, cp)) = self.lists[list] else {
                return Ok(None);
            };
            let scaled = mmvd::active(refs, list, index)
                .and_then(|entry| entry.scale)
                .ok_or(DecodeError::MissingReference)?
                .constraints_active;
            cb_prof_flag_lx(r.width, r.height, &cp, bi, disabled, scaled)
                .then(|| derive_prof_diff_mv_array(r.width, r.height, &cp).map_err(backend))
                .transpose()
        };
        Ok([derive(0)?, derive(1)?])
    }

    fn grid(&self, r: Rect) -> Result<AffineGrid> {
        let bi = self.lists.iter().all(Option::is_some);
        let grid = |list: usize| {
            self.lists[list]
                .map(|(_, cp)| derive_subblock_mvs(r.width, r.height, &cp, bi).map_err(backend))
                .transpose()
        };
        Ok(AffineGrid {
            grids: [grid(0)?, grid(1)?],
            motion: MvField {
                ref_idx_l0: self.lists[0].map_or(-1, |r| r.0),
                ref_idx_l1: self.lists[1].map_or(-1, |r| r.0),
                pred_flag_l0: self.lists[0].is_some(),
                pred_flag_l1: self.lists[1].is_some(),
                available: true,
                mode_inter: true,
                bcw_idx: self.bcw,
                ..MvField::UNAVAILABLE
            },
        })
    }
}

// Preserve the per-list fallback and signed 18-bit clipping from
// (858–875). The same grids checked against the decoded 4×4 field
// supply the two diagonal vectors for each chroma group (876–879).
pub(in crate::decode::rpr) struct AffineGrid {
    grids: [Option<SubblockMvGrid>; 2],
    motion: MvField,
}

impl AffineGrid {
    pub(in crate::decode::rpr) fn for_each_block(
        &self,
        r: Rect,
        [sx, sy]: [u32; 2],
        mut apply: impl FnMut(Rect, MvField) -> Result<()>,
    ) -> Result<()> {
        let width = sx * AFFINE_SB_SIZE;
        let height = sy * AFFINE_SB_SIZE;
        for y in (0..r.height).step_by(height as usize) {
            for x in (0..r.width).step_by(width as usize) {
                let mv = |grid: &Option<SubblockMvGrid>| match grid {
                    Some(g) => g
                        .chroma_mv_at(x / AFFINE_SB_SIZE, y / AFFINE_SB_SIZE, sx, sy)
                        .ok_or(DecodeError::InconsistentPicture),
                    None => Ok(MotionVector::ZERO),
                };
                let block = Rect {
                    x: r.x + x,
                    y: r.y + y,
                    width,
                    height,
                };
                let motion = MvField {
                    mv_l0: mv(&self.grids[0])?,
                    mv_l1: mv(&self.grids[1])?,
                    ..self.motion
                };
                apply(block, motion)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::mixed;
    use super::*;
    use oxideav_h266::affine::MotionModel::{Affine4Param, Affine6Param};

    fn vector(y: i32) -> MvField {
        MvField {
            available: true,
            mode_inter: true,
            pred_flag_l0: true,
            ref_idx_l0: 0,
            mv_l0: MotionVector { x: 0, y },
            ..MvField::UNAVAILABLE
        }
    }

    fn spatial(corners: [AffineCpRecord; 3]) -> Spatial {
        Spatial {
            slice_type_b: true,
            inherited: Default::default(),
            corners,
        }
    }

    fn cu(index: u32) -> LeafCuInfo {
        let mut info = LeafCuInfo {
            cb_width: 8,
            cb_height: 16,
            ..Default::default()
        };
        info.inter.merge_data.merge_subblock_idx = index;
        info
    }

    #[test]
    fn scaled_merge_checks_the_kind_even_when_all_control_points_are_zero() {
        let mut both = vector(0);
        both.pred_flag_l1 = true;
        both.ref_idx_l1 = 0;
        let mut points = spatial([corner(Some(both)), corner(Some(both)), corner(None)]);
        let (_, zero) = candidates(&cu(1), points, false, None, false, 5)
            .pick(1)
            .unwrap();
        points.inherited[0] = InheritedAffineCandidate {
            available: true,
            cand: zero,
        };
        let list = candidates(&cu(0), points, false, None, false, 5);
        assert_eq!(list.kinds, [InheritedA, Const(5), Zero, Zero, Zero]);
        for i in 0..2 {
            let (_, cand) = list.pick(i).unwrap();
            assert_eq!(cand.cpmvs_l0.cpmvs, zero.cpmvs_l0.cpmvs);
            assert_eq!(cand.cpmvs_l1.cpmvs, zero.cpmvs_l1.cpmvs);
        }
        for (i, kind) in [InheritedA, Const(5), Zero].into_iter().enumerate() {
            assert_eq!(affine_candidate(&list, i as u32, false).unwrap().0, kind);
        }
        assert!(matches!(
            affine_candidate(&list, 5, false),
            Err(DecodeError::InconsistentPicture)
        ));
    }

    #[test]
    fn a_native_temporal_corner_supplies_const2_through_const4_even_without_sbcol() {
        let point = corner(Some(vector(32)));
        let missing = corner(None);
        for (corners, kind, vertical, next) in [
            ([point, point, missing], Const(2), [32, 32, 16], Const(5)),
            ([point, missing, point], Const(3), [32, 16, 32], Const(6)),
            ([missing, point, point], Const(4), [48, 32, 32], Zero),
        ] {
            for sbcol in [false, true] {
                let index = u32::from(sbcol);
                let list = candidates(
                    &cu(index),
                    spatial(corners),
                    sbcol,
                    Some(vector(16)),
                    true,
                    5,
                );
                assert_eq!(list.pick(index).unwrap().0, kind);
                assert!(matches!(
                    affine_candidate(&list, index, false),
                    Err(DecodeError::Unsupported(
                        "inter-layer temporal affine candidate"
                    ))
                ));
                let (_, selected) = affine_candidate(&list, index, true).unwrap();
                assert_eq!(selected.motion_model, Affine6Param);
                assert_eq!(selected.cpmvs_l0.cpmvs.map(|v| v.y), vertical);
                assert_eq!(list.pick(index + 1).unwrap().0, next);
            }
        }
    }

    #[test]
    fn prof_checks_each_selected_slot_and_its_fallback() {
        let rect = Rect {
            x: 0,
            y: 0,
            width: 8,
            height: 8,
        };
        let mut refs = mixed();
        let native = refs.lists[0][1];
        let mut scaled = native;
        let scale = scaled.scale.as_mut().unwrap();
        scale.x = 1 << 13;
        scale.constraints_active = true;
        scale.translation = None;
        refs.lists = [vec![scaled, native], vec![native, scaled]];
        let cp = |x| AffineCpmvs::new_4param(MotionVector::ZERO, MotionVector { x, y: 0 });
        let mut affine = Affine {
            lists: [Some((1, cp(95))), Some((0, cp(96)))],
            bcw: 0,
            history: Vec::new(),
        };
        let flags =
            |a: &Affine, disabled| a.prof(&refs, rect, disabled).unwrap().map(|d| d.is_some());
        assert_eq!(flags(&affine, true), [false; 2]);
        // (862–867). Only L1 triggers the bi-prediction fallback.
        assert_eq!(flags(&affine, false), [true, false]);
        affine.lists = [Some((0, cp(95))), Some((0, cp(95)))];
        assert_eq!(flags(&affine, false), [false, true]);
        affine.lists = [Some((1, cp(0))), Some((1, cp(95)))];
        assert_eq!(flags(&affine, false), [false; 2]);
        refs.lists[1][1].active = false;
        assert!(matches!(
            affine.prof(&refs, rect, false),
            Err(DecodeError::MissingReference)
        ));
    }

    #[test]
    fn scaled_affine_preserves_per_list_fallback_and_clips_before_averaging() {
        // (862–867). Bi-prediction has one area limit of 225, uni
        // has two axis limits of 165. Test equality and one step beyond.
        let r = Rect {
            x: 8,
            y: 16,
            width: 8,
            height: 8,
        };
        let mv = |x, y| MotionVector { x, y };
        let cp = |x, y| AffineCpmvs::new_4param(MotionVector::ZERO, mv(x, y));
        let chroma = |l0: Option<AffineCpmvs>, l1, fallback| {
            let affine = Affine {
                lists: [l0.map(|cp| (0, cp)), Some((1, l1))],
                bcw: if l0.is_some() { 3 } else { 0 },
                history: Vec::new(),
            };
            let grid = affine.grid(r).unwrap();
            assert_eq!(
                grid.grids
                    .each_ref()
                    .map(|g| g.as_ref().map(|g| g.fallback)),
                fallback
            );
            let mut cell = None;
            grid.for_each_block(r, [2; 2], |b, m| {
                assert_eq!((b.x, b.y, b.width, b.height), (8, 16, 8, 8));
                assert!(cell.replace(m).is_none());
                Ok(())
            })
            .unwrap();
            cell.unwrap()
        };
        let both = chroma(Some(cp(95, 0)), cp(96, 0), [Some(false), Some(true)]);
        assert_eq!(
            (both.mv_l0, both.mv_l1, both.bcw_idx),
            (mv(47, 47), mv(48, 48), 3)
        );
        let uni = chroma(None, cp(95, 64), [None, Some(false)]);
        assert!(!uni.pred_flag_l0 && uni.pred_flag_l1);
        assert_eq!(
            (uni.ref_idx_l0, uni.ref_idx_l1, uni.mv_l1),
            (-1, 1, mv(15, 79))
        );
        assert_eq!(
            chroma(None, cp(96, 64), [None, Some(true)]).mv_l1,
            mv(16, 80)
        );

        // (874–879). Last X clips to 131071 or −131072 before the
        // midpoint with ±131034. Odd signed sums round towards zero.
        for (sign, x) in [(1, 131_052), (-1, -131_053)] {
            let points =
                AffineCpmvs::new_4param(mv(sign * 131_000, 0), mv(sign * 131_071, -64 * sign));
            assert_eq!(
                chroma(None, points, [None, Some(false)]).mv_l1,
                mv(x, 3 * sign)
            );
        }
    }

    #[test]
    fn both_inherited_sides_precede_constructed_slots_even_when_the_vectors_match() {
        use oxideav_h266::affine_merge::SubblockMergeCandidateKind::SbCol;

        let mut points = spatial([-96, -64, -96].map(|y| corner(Some(vector(y)))));
        let first = candidates(&cu(0), points, false, None, true, 5)
            .pick(0)
            .unwrap()
            .1;
        points.inherited = [InheritedAffineCandidate {
            available: true,
            cand: first,
        }; 2];
        // Identical A, B and Const1 still occupy three distinct slots.
        assert_eq!(
            candidates(&cu(0), points, true, None, true, 5).kinds,
            [SbCol, InheritedA, InheritedB, Const(1), Const(5)]
        );
        let b = &mut points.inherited[1].cand;
        b.pred_flag_l1 = true;
        b.ref_idx_l1 = 1;
        b.cpmvs_l1 = first.cpmvs_l0;
        b.bcw_idx = 3;
        for (coded, native) in [(true, false), (false, true)] {
            let index = 1 + u32::from(coded);
            let info = cu(index);
            let select = |max| {
                dispatch(
                    &info,
                    points,
                    [coded, native],
                    [None, Some(vector(4))],
                    true,
                    max,
                )
            };
            let (view, selected) = select(3).unwrap();
            assert_eq!(info.inter.merge_data.merge_subblock_idx, index);
            assert_eq!(
                view.inter.merge_data.merge_subblock_idx,
                1 + u32::from(native)
            );
            assert_eq!((selected.ref_idx_l1, selected.bcw_idx), (1, 3));
            assert_eq!(selected.cpmvs_l1.cpmvs, first.cpmvs_l0.cpmvs);
            let mut refs = mixed();
            assert_eq!(control_points(&refs, selected).unwrap()[1].unwrap().0, 1);
            refs.lists[1][1].active = false;
            assert!(matches!(
                control_points(&refs, selected),
                Err(DecodeError::MissingReference)
            ));
            // Neither a truncated B nor a missing native position may
            // silently select the matching motion from A.
            assert!(select(2).is_err());
        }
    }

    #[test]
    fn the_first_constructed_slot_is_independent_of_the_temporal_corner_and_padding() {
        use oxideav_h266::affine_merge::SubblockMergeCandidateKind::SbCol;

        let points = spatial([-96, -64, -96].map(|y| corner(Some(vector(y)))));
        let order = |sb, fourth, six| candidates(&cu(0), points, sb, fourth, six, 5).kinds;
        assert_eq!(
            order(true, None, true),
            [SbCol, Const(1), Const(5), Const(6), Zero]
        );
        assert_eq!(
            order(false, None, true),
            [Const(1), Const(5), Const(6), Zero, Zero]
        );
        assert_eq!(
            order(true, Some(vector(16)), true),
            [SbCol, Const(1), Const(2), Const(3), Const(4)]
        );
        assert_eq!(
            order(true, Some(vector(16)), false),
            [SbCol, Const(5), Const(6), Zero, Zero]
        );
        for coded in [false, true] {
            let info = cu(u32::from(coded));
            for native in [false, true] {
                for fourth in [None, Some(vector(16))] {
                    let select =
                        |max| dispatch(&info, points, [coded, native], [fourth, None], true, max);
                    let (view, candidate) = select(5).unwrap();
                    assert_eq!(info.inter.merge_data.merge_subblock_idx, u32::from(coded));
                    assert_eq!(view.inter.merge_data.merge_subblock_idx, u32::from(native));
                    assert_eq!(candidate.motion_model, Affine6Param);
                    assert_eq!(candidate.cpmvs_l0.cpmvs.map(|mv| mv.y), [-96, -64, -96]);
                    assert_eq!(select(1).is_ok(), !coded && !native);
                }
            }
        }
    }

    #[test]
    fn spatial_pairs_keep_their_order_across_different_sbcol_and_fourth_corners() {
        let [tl, tr, bl] = [16, 48, 80].map(|y| corner(Some(vector(y))));
        let input = spatial([tl, tr, bl]);
        let br = Some(vector(-12));
        // With six-parameter models disabled, Const5 and Const6 are
        // the first two spatial slots even with a temporal corner.
        for (index, expected) in [
            (1, MotionVector { x: 0, y: 48 }),
            (2, MotionVector { x: 32, y: 16 }),
        ] {
            let info = cu(index);
            let (view, c) = dispatch(&info, input, [true, false], [br, None], false, 5).unwrap();
            assert_eq!(view.inter.merge_data.merge_subblock_idx, index - 1);
            assert_eq!(info.inter.merge_data.merge_subblock_idx, index);
            assert_eq!(c.motion_model, Affine4Param);
            assert_eq!(c.cpmvs_l0.cpmvs[1], expected);
        }
        // Without BL there is no Const1. Only the coded list has
        // Const2 before Const5. Never substitute Const5 for Const2.
        let input = spatial([tl, tr, AffineCpRecord::UNAVAILABLE]);
        let choose = |idx| dispatch(&cu(idx), input, [false; 2], [br, None], true, 5);
        assert!(matches!(
            choose(0),
            Err(DecodeError::Unsupported(
                "inter-layer temporal affine candidate"
            ))
        ));
        let (view, selected) = choose(1).unwrap();
        assert_eq!(view.inter.merge_data.merge_subblock_idx, 0);
        assert_eq!(selected.cpmvs_l0.cpmvs[1], tr.mv_l0);
        // Conversely, a new leading slot may evict the selected
        // candidate from the truncated native list.
        assert!(matches!(
            dispatch(&cu(0), input, [false; 2], [None, br], true, 1),
            Err(DecodeError::Unsupported(
                "inter-layer affine candidate outside native list"
            ))
        ));
    }

    #[test]
    fn padding_requires_a_real_zero_slot_in_both_lists() {
        let points = spatial([AffineCpRecord::UNAVAILABLE; 3]);
        let zero = |idx, max| dispatch(&cu(idx), points, [false, true], [None; 2], true, max);
        let (view, selected) = zero(0, 2).unwrap();
        assert_eq!(view.inter.merge_data.merge_subblock_idx, 1);
        assert_eq!(selected.motion_model, Affine4Param);
        assert!(selected.pred_flag_l0 && selected.pred_flag_l1);
        assert_eq!(
            (selected.ref_idx_l0, selected.ref_idx_l1, selected.bcw_idx),
            (0, 0, 0)
        );
        for list in [selected.cpmvs_l0, selected.cpmvs_l1] {
            assert_eq!(list.cpmvs, [MotionVector::ZERO; 3]);
        }
        assert!(zero(0, 0).is_err());
        assert!(zero(0, 1).is_err());
        assert!(zero(2, 2).is_err());
        // A constructed candidate with zero CPMVs still consumes
        // a separate position. The second slot is padding.
        let same = spatial([
            corner(Some(vector(0))),
            corner(Some(vector(0))),
            points.corners[0],
        ]);
        let select = |idx| dispatch(&cu(idx), same, [false; 2], [None; 2], true, 2);
        assert!(!select(0).unwrap().1.pred_flag_l1);
        assert!(select(1).unwrap().1.pred_flag_l1);
    }

    #[test]
    fn explicit_second_predictor_needs_an_entire_picture_and_valid_differences() {
        let size = [64, 64];
        let mut info = LeafCuInfo {
            cb_width: size[0],
            cb_height: size[1],
            ..Default::default()
        };
        let n = &mut info.inter.non_merge;
        n.inter_affine_flag = true;
        n.cu_affine_type_flag = true;
        n.pred_dir = InterPredDir::PredL0;
        n.ref_idx_l0 = 0;
        n.mvp_l0_flag = 1;
        n.amvr_shift = AmvrShift::for_affine(false, 0);
        n.mvd_l0 = vector(-26).mv_l0;
        n.mvd_cp1_l0 = vector(49).mv_l0;
        n.mvd_cp2_l0 = vector(-1).mv_l0;
        assert_eq!(
            explicit_l0(&info, size).unwrap().cpmvs.map(|m| m.y),
            [-104, 92, -108]
        );
        assert!(explicit_l0(&info, [128, 64]).is_err());
        for index in 0..6 {
            let mut unknown = info;
            let n = &mut unknown.inter.non_merge;
            match index {
                0 => n.mvp_l0_flag = 0,
                1 => n.cu_affine_type_flag = false,
                2 => n.pred_dir = InterPredDir::PredBi,
                3 => n.ref_idx_l0 = 1,
                4 => n.inter_affine_flag = false,
                _ => unknown.x0 = 4,
            }
            assert!(explicit_l0(&unknown, size).is_err());
        }
        for delta in [-(1 << 17) - 1, 1 << 17] {
            info.inter.non_merge.mvd_cp1_l0.y = delta;
            assert!(matches!(
                explicit_l0(&info, size),
                Err(DecodeError::InconsistentPicture)
            ));
        }
        // The coded endpoints are legal. Only the accumulated control
        // points wrap into the signed 18-bit range.
        let n = &mut info.inter.non_merge;
        n.amvr_shift = AmvrShift::for_affine(true, 0);
        n.mvd_l0 = MotionVector {
            x: -131072,
            y: 131071,
        };
        n.mvd_cp1_l0 = MotionVector { x: -1, y: 1 };
        let cp = explicit_l0(&info, size).unwrap();
        assert_eq!(
            cp.cpmvs[1],
            MotionVector {
                x: 131071,
                y: -131072
            }
        );
    }

    #[test]
    fn spatial_corners_use_the_first_available_inter_neighbour_on_each_side() {
        let info = LeafCuInfo {
            x0: 16,
            y0: 16,
            ..cu(0)
        };
        let mut field = MotionField::new(32, 48);
        let corners = |field: &MotionField| {
            ProjectedSbCol::default()
                .spatial(field, &info, 2)
                .unwrap()
                .map(|c| c.available.then_some(c.mv_l0.y))
        };
        assert_eq!(corners(&field), [None; 3]);
        // B2, B3, A2 / B1, B0 / A1, A0, in cascade order.
        for (x, y, v) in [
            (12, 12, 1),
            (16, 12, 2),
            (12, 16, 3),
            (20, 12, 4),
            (24, 12, 5),
            (12, 28, 6),
            (12, 32, 7),
        ] {
            field.write_block(x, y, 4, 4, vector(v));
        }
        assert_eq!(corners(&field), [Some(1), Some(4), Some(6)]);
        let intra = MvField {
            available: true,
            ..MvField::UNAVAILABLE
        };
        for (x, y) in [(12, 12), (20, 12), (12, 28)] {
            field.write_block(x, y, 4, 4, intra);
        }
        assert_eq!(corners(&field), [Some(2), Some(5), Some(7)]);
        field.write_block(16, 12, 4, 4, MvField::UNAVAILABLE);
        assert_eq!(corners(&field), [Some(3), Some(5), Some(7)]);
    }

    #[test]
    fn projected_sbcol_is_excluded_from_inheritance_after_parallel_merge_checks() {
        let info = LeafCuInfo {
            x0: 24,
            y0: 32,
            cb_width: 8,
            cb_height: 16,
            ..Default::default()
        };
        let mut field = MotionField::new(64, 64);
        field.write_block(16, 24, 8, 8, vector(24));
        field.write_block(24, 24, 8, 8, vector(48));
        field.write_block(16, 40, 8, 8, vector(72));
        field.write_block(16, 48, 8, 8, vector(96));
        let mut prior = ProjectedSbCol::default();
        assert_eq!(
            prior.spatial(&field, &info, 2).unwrap().map(|m| m.mv_l0.y),
            [24, 48, 72]
        );
        prior.record(
            &field,
            Rect {
                x: 16,
                y: 40,
                width: 8,
                height: 8,
            },
        );
        assert!(prior.spatial(&field, &info, 2).is_err()); // A1
        // Same MER hides A1. A0 is outside the region and supplies BL.
        assert_eq!(
            prior.spatial(&field, &info, 4).unwrap().map(|m| m.mv_l0.y),
            [24, 48, 96]
        );
        prior.record(
            &field,
            Rect {
                x: 24,
                y: 24,
                width: 8,
                height: 8,
            },
        );
        assert!(prior.spatial(&field, &info, 4).is_err()); // B1
    }

    #[test]
    fn repeated_pictures_still_need_three_equal_indices_in_each_selected_list() {
        let mut refs = mixed();
        let ilrp = refs.lists[0][1];
        refs.lists = [vec![ilrp; 2], vec![ilrp; 2]];
        let mut corners = [24, 48, 24].map(vector);
        corners[2].ref_idx_l0 = 1;
        let first = |corners: [MvField; 3]| {
            dispatch(
                &cu(0),
                spatial(corners.map(|m| corner(Some(m)))),
                [false; 2],
                [None; 2],
                true,
                5,
            )
            .unwrap()
            .1
        };
        // The differing BL slot excludes Const1 and leaves Const5.
        assert_eq!(first(corners).motion_model, Affine4Param);
        for m in &mut corners {
            m.pred_flag_l1 = true;
            m.ref_idx_l1 = 1;
            m.mv_l1 = m.mv_l0;
        }
        let selected = first(corners);
        assert_eq!(selected.motion_model, Affine6Param);
        let [l0, l1] = control_points(&refs, selected).unwrap();
        assert!(l0.is_none());
        let (slot, points) = l1.unwrap();
        assert_eq!(slot, 1);
        assert_eq!(points.cpmvs.map(|mv| mv.y), [24, 48, 24]);
        refs.lists[1][1].active = false;
        assert!(matches!(
            control_points(&refs, selected),
            Err(DecodeError::MissingReference)
        ));
    }
}
