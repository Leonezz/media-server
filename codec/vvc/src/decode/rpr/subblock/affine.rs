//! H.266 V4 §§8.5.5.2, 8.5.5.6 and 8.5.5.9. Preserve the original
//! merge syntax, PROF, transform and deblocking when both candidate
//! lists agree on the first constructed candidate.
use super::{
    AFFINE_SB_SIZE, AffineCpmvs, CtuWalker, DecodeError, LeafCuInfo, MotionField, MvField, Rect,
    Result, VvcSliceReferences, backend, mmvd,
};
use oxideav_h266::{affine::derive_subblock_mvs, affine_merge::affine_neighbour_positions};

const UNSUPPORTED: &str = "inter-layer affine merge outside the first spatial candidate";

// The walker's CPMV store is private. A previous affine CU or a
// projected SbCol could supply an inherited candidate before Const1.
// Remember only their footprint, lazily, one bit per 4×4 luma cell.
#[derive(Default)]
pub(in crate::decode::rpr) struct Footprint(Vec<u64>);

impl Footprint {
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
    fn spatial(&self, field: &MotionField, info: &LeafCuInfo, par: u32) -> Result<[MvField; 3]> {
        let (x, y) = (info.x0 as i32, info.y0 as i32);
        let n = affine_neighbour_positions(x, y, info.cb_width, info.cb_height);
        let at = |(nx, ny)| {
            let mv = field.get_at_luma(nx, ny);
            (mv.available && mv.mode_inter && (nx >> par != x >> par || ny >> par != y >> par))
                .then_some(mv)
        };
        for pos in [n.a0, n.a1, n.b0, n.b1, n.b2] {
            if at(pos).is_some() && self.contains(field, pos.0 as u32, pos.1 as u32) {
                return Err(DecodeError::Unsupported(
                    "inherited inter-layer affine candidate",
                ));
            }
        }
        let corner = |points: &[(i32, i32)]| {
            points
                .iter()
                .copied()
                .find_map(at)
                .ok_or(DecodeError::Unsupported(UNSUPPORTED))
        };
        Ok([
            corner(&[n.b2, n.b3, n.a2])?,
            corner(&[n.b1, n.b0])?,
            corner(&[n.a1, n.a0])?,
        ])
    }
}

pub(in crate::decode) struct Merge {
    lists: [Option<(i32, AffineCpmvs)>; 2],
    bcw: u8,
    history: Vec<MvField>,
}

pub(super) fn prepare<R>(
    walker: &CtuWalker<'_, '_>,
    refs: &VvcSliceReferences<R>,
    info: &LeafCuInfo,
    prior: &Footprint,
    sbcol: [bool; 2],
) -> Result<(LeafCuInfo, Merge)> {
    let tools = &walker.sps().tool_flags;
    if !tools.six_param_affine_enabled_flag {
        return Err(DecodeError::Unsupported(UNSUPPORTED));
    }
    if !super::super::native_ilrp_affine(walker.sps().sps_chroma_format_idc, refs) {
        return Err(DecodeError::Unsupported(
            "inter-layer affine merge requires native 4:2:0 ILRPs",
        ));
    }
    let corners = prior.spatial(
        walker.motion_field(),
        info,
        tools.log2_parallel_merge_level_minus2 + 2,
    )?;
    let lists = control_points(refs, corners)?;
    let bcw = if lists.iter().all(Option::is_some) {
        corners[0].bcw_idx
    } else {
        0
    };
    let view = dispatch(
        info,
        sbcol,
        walker.cu_tool_flags().max_num_subblock_merge_cand,
    )?;
    Ok((
        view,
        Merge {
            lists,
            bcw,
            history: walker.hmvp_table().entries.clone(),
        },
    ))
}

// §8.5.5.6 (781–785). Each selected list must use one active slot
// throughout. Two different indices may name the very same picture.
fn control_points<R>(
    refs: &VvcSliceReferences<R>,
    corners: [MvField; 3],
) -> Result<[Option<(i32, AffineCpmvs)>; 2]> {
    let list = |l| -> Result<Option<_>> {
        let [Some((idx, a)), Some((j, b)), Some((k, c))] = corners.map(|m| match l {
            0 if m.pred_flag_l0 => Some((m.ref_idx_l0, m.mv_l0)),
            1 if m.pred_flag_l1 => Some((m.ref_idx_l1, m.mv_l1)),
            _ => None,
        }) else {
            return Ok(None);
        };
        if j != idx || k != idx {
            return Ok(None);
        }
        mmvd::active(refs, l, idx).ok_or(DecodeError::MissingReference)?;
        Ok(Some((idx, AffineCpmvs::new_6param(a, b, c))))
    };
    let lists = [list(0)?, list(1)?];
    if lists.iter().all(Option::is_none) {
        return Err(DecodeError::Unsupported(UNSUPPORTED));
    }
    Ok(lists)
}

// (685). Once A and B are absent and Const1 is available, its index
// is exactly the presence of SbCol. The temporal corner can affect
// Const2–4 only. Const5–6 and zero padding also follow Const1.
// Remap only the view handed to the walker, never the coded index.
fn dispatch(info: &LeafCuInfo, [coded, native]: [bool; 2], max: u32) -> Result<LeafCuInfo> {
    let index = info.inter.merge_data.merge_subblock_idx;
    let selected = u32::from(native);
    if index != u32::from(coded) || index >= max || selected >= max {
        return Err(DecodeError::Unsupported(UNSUPPORTED));
    }
    let mut view = *info;
    view.inter.merge_data.merge_subblock_idx = selected;
    Ok(view)
}

impl Merge {
    pub(in crate::decode::rpr) fn verify(&self, walker: &CtuWalker<'_, '_>, r: Rect) -> Result<()> {
        if self.history != walker.hmvp_table().entries {
            return Err(DecodeError::InconsistentPicture);
        }
        let bi = self.lists.iter().all(Option::is_some);
        let grid = |list: usize| {
            self.lists[list]
                .map(|(_, cp)| derive_subblock_mvs(r.width, r.height, &cp, bi).map_err(backend))
                .transpose()
        };
        let g0 = grid(0)?;
        let g1 = grid(1)?;
        for y in 0..r.height / AFFINE_SB_SIZE {
            for x in 0..r.width / AFFINE_SB_SIZE {
                let expected = MvField {
                    mv_l0: g0.as_ref().map_or(Default::default(), |g| g.mv_at(x, y)),
                    mv_l1: g1.as_ref().map_or(Default::default(), |g| g.mv_at(x, y)),
                    ref_idx_l0: self.lists[0].map_or(-1, |r| r.0),
                    ref_idx_l1: self.lists[1].map_or(-1, |r| r.0),
                    pred_flag_l0: g0.is_some(),
                    pred_flag_l1: g1.is_some(),
                    available: true,
                    mode_inter: true,
                    bcw_idx: self.bcw,
                    ..MvField::UNAVAILABLE
                };
                let actual = walker.motion_field().get_at_luma(
                    (r.x + x * AFFINE_SB_SIZE) as i32,
                    (r.y + y * AFFINE_SB_SIZE) as i32,
                );
                if actual != expected {
                    return Err(DecodeError::InconsistentPicture);
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::super::{MotionVector, tests::mixed};
    use super::*;
    use oxideav_h266::affine_merge::{
        AffineCpRecord, ConstructedAffineFlags, MAX_SUBBLOCK_MERGE_CAND,
        SubblockMergeCandidateKind::{Const, SbCol, Zero},
        SubblockMergeListInputs, build_subblock_merge_cand_list,
        derive_constructed_affine_merge_candidates,
    };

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

    #[test]
    fn the_first_constructed_slot_is_independent_of_the_temporal_corner_and_padding() {
        let cp = |y| AffineCpRecord {
            available: true,
            pred_flag_l0: true,
            ref_idx_l0: 0,
            mv_l0: vector(y).mv_l0,
            ..AffineCpRecord::UNAVAILABLE
        };
        let max = MAX_SUBBLOCK_MERGE_CAND as u32;
        let order = |sb_col_available, fourth| {
            let constructed = derive_constructed_affine_merge_candidates(
                8,
                16,
                &[cp(-96), cp(-64), cp(-96), fourth],
                ConstructedAffineFlags {
                    sps_6param_affine_enabled_flag: true,
                    slice_type_b: true,
                },
            );
            build_subblock_merge_cand_list(SubblockMergeListInputs {
                max_num_cand: max,
                slice_type_b: true,
                sb_col_available,
                inherited_a: Default::default(),
                inherited_b: Default::default(),
                constructed: &constructed,
            })
        };
        let absent = AffineCpRecord::UNAVAILABLE;
        assert_eq!(
            order(true, absent).kinds,
            [SbCol, Const(1), Const(5), Const(6), Zero]
        );
        assert_eq!(
            order(false, absent).kinds,
            [Const(1), Const(5), Const(6), Zero, Zero]
        );
        assert_eq!(
            order(true, cp(16)).kinds,
            [SbCol, Const(1), Const(2), Const(3), Const(4)]
        );
        for coded in [false, true] {
            let mut info = LeafCuInfo::default();
            info.inter.merge_data.merge_subblock_idx = u32::from(coded);
            for native in [false, true] {
                let view = dispatch(&info, [coded, native], max).unwrap();
                let index = view.inter.merge_data.merge_subblock_idx;
                assert_eq!(info.inter.merge_data.merge_subblock_idx, u32::from(coded));
                for corner in [absent, cp(16)] {
                    let (kind, selected) = order(native, corner).pick(index).unwrap();
                    assert_eq!(kind, Const(1));
                    assert_eq!(selected.cpmvs_l0.cpmvs.map(|mv| mv.y), [-96, -64, -96]);
                }
                assert_eq!(
                    dispatch(&info, [coded, native], 1).is_ok(),
                    !coded && !native
                );
                assert!(dispatch(&info, [!coded, native], max).is_err());
            }
        }
    }

    #[test]
    fn inherited_positions_are_checked_after_parallel_merge_exclusion() {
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
        let mut prior = Footprint::default();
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
        assert!(control_points(&refs, corners).is_err());
        for m in &mut corners {
            m.pred_flag_l1 = true;
            m.ref_idx_l1 = 1;
            m.mv_l1 = m.mv_l0;
        }
        let [l0, l1] = control_points(&refs, corners).unwrap();
        assert!(l0.is_none());
        let (slot, points) = l1.unwrap();
        assert_eq!(slot, 1);
        assert_eq!(points.cpmvs.map(|mv| mv.y), [24, 48, 24]);
        refs.lists[1][1].active = false;
        assert!(matches!(
            control_points(&refs, corners),
            Err(DecodeError::MissingReference)
        ));
    }
}
