//! H.266 V4 §§8.5.4.2 and 8.5.7. An LT/LT Col candidate may shift a
//! partition's merge index. Keep native prediction only when each exact
//! list, slot and vector can be selected together in the walker's list.
//! For RPR, resample each original partition before blending.
use super::{
    CtuWalker, DecodeError, LeafCuInfo, MotionVector, MvField, Projection, Result, Temporal,
    VvcReferenceSource, VvcReferenceTarget, VvcSliceReferences, mmvd, temporal_merge,
};
use crate::decode::rpr::Expected;
use oxideav_h266::gpm::{
    derive_gpm_mn, derive_gpm_partition, derive_gpm_partition_motion, gpm_storage_s_type,
};

type Partition = (u8, MotionVector, i32);

pub(in crate::decode) struct Geometric {
    pub(in crate::decode::rpr) parts: [Partition; 2],
    history: Vec<MvField>,
}

impl<R: Copy> Temporal<'_, R> {
    pub(super) fn geometric(
        &self,
        walker: &CtuWalker<'_, '_>,
        info: &LeafCuInfo,
        mixed_prediction_lists: bool,
    ) -> Result<Projection> {
        let [n0, a0] = self.motion(0, 0)?;
        let [n1, a1] = self.motion(1, 0)?;
        let spatial = mmvd::spatial(walker, info);
        let build =
            |l0, l1| mmvd::merge_candidates(walker, self.refs, &spatial, temporal_merge(l0, l1));
        let native = build(n0, n1);
        let corrected = (n0 != a0 || n1 != a1).then(|| build(a0, a1));
        let count = walker.cu_tool_flags().max_num_gpm_merge_cand as usize;
        let candidates = native
            .get(..count)
            .ok_or(DecodeError::InconsistentPicture)?;
        let actual = corrected.as_deref().unwrap_or(&native);
        let geometry = Geometric::select(walker, info, actual)?;
        let mut scaled = false;
        for (list, _, slot) in geometry.parts {
            let binding = mmvd::active(self.refs, list as usize, slot)
                .ok_or(DecodeError::MissingReference)?;
            scaled |= binding
                .scale
                .ok_or(DecodeError::MissingReference)?
                .constraints_active;
        }
        if scaled && !mixed_prediction_lists {
            return Err(DecodeError::Unsupported("scaled geometric partition"));
        }
        let (a, b) = indices(candidates, geometry.parts).ok_or(DecodeError::Unsupported(
            "geometric partition with unavailable inter-layer merge candidate",
        ))?;
        let mut view = *info;
        let merge = &mut view.inter.merge_data;
        // Invert (646–647) for the reconstruction view only. Preserve
        // both coded indices and the original partition angle in the CU.
        merge.gpm_idx0 = a;
        merge.gpm_idx1 = b - u32::from(b > a);
        // §8.5.7.1. When either partition is scaled, predict both
        // from their original slots before the single geometric blend.
        let expected = if scaled {
            Expected::ResampledGeometric(geometry)
        } else {
            Expected::Geometric(geometry)
        };
        Ok(Projection::Leaf(view, expected))
    }
}

fn indices(candidates: &[MvField], parts: [Partition; 2]) -> Option<(u32, u32)> {
    let matching = |part| {
        candidates.iter().enumerate().filter_map(move |(i, field)| {
            (derive_gpm_partition_motion(i as u32, field) == part).then_some(i as u32)
        })
    };
    matching(parts[0]).find_map(|a| matching(parts[1]).find(|&b| b != a).map(|b| (a, b)))
}

// The layered plan checked each slot's exact PU and geometry. At least
// one reference is scaled. A second direct layer may be native.
pub(super) fn resampled_ilrp<R>(
    refs: &VvcSliceReferences<R>,
    col_slot: Option<(usize, usize)>,
) -> bool {
    let Some(first) = refs.lists[0].first() else {
        return false;
    };
    let VvcReferenceTarget::InterLayer { poc, .. } = first.target else {
        return false;
    };
    let active = || refs.lists.iter().flatten().filter(|r| r.active);
    let native_col = match col_slot {
        None => refs.collocated.is_none(),
        Some((list, index)) => {
            matches!(refs.collocated, Some(VvcReferenceSource::Picture { .. }))
                && refs
                    .lists
                    .get(list)
                    .and_then(|r| r.get(index))
                    .is_some_and(|r| r.active && r.scale.is_some_and(|s| !s.constraints_active))
        }
    };
    native_col
        && refs
            .lists
            .iter()
            .all(|list| list.first().is_some_and(|r| r.active))
        && active().any(|r| r.scale.is_some_and(|s| s.constraints_active))
        && active().all(|r| {
            matches!(r.target, VvcReferenceTarget::InterLayer { poc: p, .. } if p == poc)
                && matches!(r.source, VvcReferenceSource::Picture { poc: p, .. } if p == poc)
                && r.scale.is_some()
        })
}

impl Geometric {
    // §8.5.1 step 4 sends GPM directly to §8.5.7, without the slice's
    // §8.5.6.6 weights. Save the original partitions before motion
    // storage combines or discards them in the blend region (§8.5.7.3).
    pub(super) fn resampled<R>(
        walker: &CtuWalker<'_, '_>,
        info: &LeafCuInfo,
        refs: &VvcSliceReferences<R>,
        temporal: Option<MvField>,
    ) -> Result<Projection> {
        let spatial = mmvd::spatial(walker, info);
        let candidates = mmvd::merge_candidates(walker, refs, &spatial, temporal);
        let geometry = Self::select(walker, info, &candidates)?;
        Ok(Projection::Leaf(
            *info,
            Expected::ResampledGeometric(geometry),
        ))
    }

    fn select(
        walker: &CtuWalker<'_, '_>,
        info: &LeafCuInfo,
        candidates: &[MvField],
    ) -> Result<Self> {
        let count = walker.cu_tool_flags().max_num_gpm_merge_cand as usize;
        let actual = candidates
            .get(..count)
            .ok_or(DecodeError::InconsistentPicture)?;
        let merge = &info.inter.merge_data;
        let (m, n) = derive_gpm_mn(merge.gpm_idx0, merge.gpm_idx1);
        let select = |index: u32| -> Result<Partition> {
            let candidate = actual
                .get(index as usize)
                .ok_or(DecodeError::InconsistentPicture)?;
            Ok(derive_gpm_partition_motion(index, candidate))
        };
        Ok(Self {
            parts: [select(m)?, select(n)?],
            history: walker.hmvp_table().entries.clone(),
        })
    }

    // §8.5.7.3. Each 4×4 cell stores A, B, or both. In the blend region
    // two partitions using the same list store B. GPM never updates HMVP.
    pub(in crate::decode::rpr) fn verify(
        &self,
        walker: &CtuWalker<'_, '_>,
        info: &LeafCuInfo,
    ) -> Result<()> {
        if walker.hmvp_table().entries != self.history {
            return Err(DecodeError::InconsistentPicture);
        }
        let (angle, distance) = derive_gpm_partition(info.inter.merge_data.gpm_partition_idx);
        for y in 0..info.cb_height / 4 {
            for x in 0..info.cb_width / 4 {
                let kind = gpm_storage_s_type(
                    info.cb_width,
                    info.cb_height,
                    angle.into(),
                    distance.into(),
                    x,
                    y,
                );
                let expected = stored(self.parts, kind, info.inter.cu_skip_flag);
                let actual = walker
                    .motion_field()
                    .get_at_luma((info.x0 + 4 * x) as i32, (info.y0 + 4 * y) as i32);
                if actual != expected {
                    return Err(DecodeError::InconsistentPicture);
                }
            }
        }
        Ok(())
    }
}

fn stored([a, b]: [Partition; 2], kind: u8, cu_skip_flag: bool) -> MvField {
    let mut expected = MvField {
        available: true,
        mode_inter: true,
        cu_skip_flag,
        ref_idx_l0: -1,
        ref_idx_l1: -1,
        ..Default::default()
    };
    let mut put = |(list, mv, slot): Partition| {
        if list == 0 {
            expected.pred_flag_l0 = true;
            expected.ref_idx_l0 = slot;
            expected.mv_l0 = mv;
        } else {
            expected.pred_flag_l1 = true;
            expected.ref_idx_l1 = slot;
            expected.mv_l1 = mv;
        }
    };
    if kind != 1 {
        put(a);
    }
    if kind != 0 {
        put(b);
    }
    expected
}

#[test]
fn resampled_gpm_needs_direct_pictures_at_the_same_poc_and_a_native_colpic_if_selected() {
    use crate::{VvcLayerId, access::VvcReferenceScale, output::VvcReferenceBinding};
    let direct = VvcReferenceBinding {
        target: VvcReferenceTarget::InterLayer {
            layer_id: VvcLayerId::BASE,
            poc: 1,
        },
        source: VvcReferenceSource::Picture { id: (), poc: 1 },
        active: true,
        scale: Some(VvcReferenceScale {
            x: 62 << 8,
            y: 1 << 14,
            constraints_active: true,
            translation: None,
        }),
    };
    let mut refs = VvcSliceReferences {
        lists: [vec![direct], vec![direct]],
        collocated: None,
    };
    assert!(resampled_ilrp(&refs, None));
    refs.collocated = Some(direct.source);
    assert!(!resampled_ilrp(&refs, None));
    refs.collocated = None;
    let layer_id = VvcLayerId::try_from(2).unwrap();
    refs.lists[1][0].target = VvcReferenceTarget::InterLayer { layer_id, poc: 1 };
    assert!(resampled_ilrp(&refs, None));
    let native = Some(VvcReferenceScale {
        x: 1 << 14,
        y: 1 << 14,
        constraints_active: false,
        translation: Some([0, 0]),
    });
    refs.lists[1][0].scale = native;
    assert!(resampled_ilrp(&refs, None));
    refs.collocated = Some(direct.source);
    assert!(resampled_ilrp(&refs, Some((1, 0))));
    assert!(!resampled_ilrp(&refs, Some((0, 0))));
    assert!(!resampled_ilrp(&refs, Some((1, 1))));
    refs.collocated = None;
    assert!(!resampled_ilrp(&refs, Some((1, 0))));
    refs.lists[0][0].scale = native;
    assert!(!resampled_ilrp(&refs, None));
    refs.lists[0][0] = direct;
    refs.lists[1][0].source = VvcReferenceSource::Missing;
    assert!(!resampled_ilrp(&refs, None));
    refs.lists[1][0].source = direct.source;
    for target in [
        VvcReferenceTarget::ShortTerm(0),
        VvcReferenceTarget::InterLayer { layer_id, poc: 2 },
    ] {
        refs.lists[1].push(VvcReferenceBinding { target, ..direct });
        assert!(!resampled_ilrp(&refs, None));
        refs.lists[1][1].active = false;
        assert!(resampled_ilrp(&refs, None));
        refs.lists[1].pop();
    }
    refs.lists[1][0].scale = None;
    assert!(!resampled_ilrp(&refs, None));
    refs.lists[1].clear();
    assert!(!resampled_ilrp(&refs, None));
}

#[test]
fn remapping_requires_distinct_candidates_with_the_same_list_slot_and_vector() {
    let a = MotionVector { x: 16, y: 0 };
    let b = MotionVector { x: -16, y: 0 };
    let native = [
        temporal_merge(Some(a), Some(a)).unwrap(),
        temporal_merge(Some(b), None).unwrap(),
    ];
    // Odd index 1 falls back to L0. A matching vector in the wrong
    // list or another slot must not identify a different physical PU.
    let part = (0, a, 0);
    assert_eq!(indices(&native, [part, (0, b, 0)]), Some((0, 1)));
    assert_eq!(indices(&native, [(0, b, 0), part]), Some((1, 0)));
    for wrong in [(1, b, 0), (0, b, 1), (0, MotionVector::ZERO, 0), part] {
        assert_eq!(indices(&native, [part, wrong]), None);
    }
}

#[test]
fn vtm_chain_gpm_stores_the_partition_field_in_every_row() {
    // D_BLOCK_STATISTICS_ALL for layer 3 of vtm-ilrp-chain-col.vvc.
    let plus = MotionVector { x: 16, y: 0 };
    let minus = MotionVector { x: -16, y: 0 };
    let l0 = temporal_merge(Some(minus), None).unwrap();
    let l1 = temporal_merge(None, Some(plus)).unwrap();
    let bi = temporal_merge(Some(minus), Some(plus)).unwrap();
    let (angle, distance) = derive_gpm_partition(36);
    for (parts, row) in [
        ([(0, plus, 0), (0, minus, 0)], &[l0, l0][..]),
        ([(0, minus, 0), (1, plus, 0)], &[l1, l1, bi, l0][..]),
    ] {
        for y in 0..8 {
            for (x, expected) in row.iter().enumerate() {
                let kind = gpm_storage_s_type(
                    row.len() as u32 * 4,
                    32,
                    angle.into(),
                    distance.into(),
                    x as u32,
                    y,
                );
                assert_eq!(stored(parts, kind, false), *expected);
            }
        }
    }
}
