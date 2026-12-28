//! H.266 V4 §§8.5.4.2 and 8.5.7. An LT/LT Col candidate may shift a
//! partition's merge index. Keep native prediction only when each exact
//! list, slot and vector can be selected together in the walker's list.
use super::{
    CtuWalker, DecodeError, LeafCuInfo, MotionVector, MvField, Projection, Result, Temporal, mmvd,
    temporal_merge,
};
use crate::decode::rpr::Expected;
use oxideav_h266::gpm::{
    derive_gpm_mn, derive_gpm_partition, derive_gpm_partition_motion, gpm_storage_s_type,
};

type Partition = (u8, MotionVector, i32);

pub(in crate::decode) struct Geometric {
    parts: [Partition; 2],
    history: Vec<MvField>,
}

impl<'a, R: Copy> Temporal<'a, R> {
    pub(super) fn geometric(
        &self,
        walker: &CtuWalker<'_, '_>,
        info: &LeafCuInfo,
    ) -> Result<Projection<'a>> {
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
        let actual = corrected
            .as_deref()
            .unwrap_or(&native)
            .get(..count)
            .ok_or(DecodeError::InconsistentPicture)?;
        let mut view = *info;
        let merge = &mut view.inter.merge_data;
        let (m, n) = derive_gpm_mn(merge.gpm_idx0, merge.gpm_idx1);
        let select = |index: u32| {
            let candidate = actual
                .get(index as usize)
                .ok_or(DecodeError::InconsistentPicture)?;
            let part @ (list, _, slot) = derive_gpm_partition_motion(index, candidate);
            let binding = mmvd::active(self.refs, list as usize, slot)
                .ok_or(DecodeError::MissingReference)?;
            if binding
                .scale
                .ok_or(DecodeError::MissingReference)?
                .constraints_active
            {
                return Err(DecodeError::Unsupported("scaled geometric partition"));
            }
            Ok(part)
        };
        let parts = [select(m)?, select(n)?];
        let (a, b) = indices(candidates, parts).ok_or(DecodeError::Unsupported(
            "geometric partition with unavailable inter-layer merge candidate",
        ))?;
        // Invert (646–647) for the reconstruction view only. Preserve
        // both coded indices and the original partition angle in the CU.
        merge.gpm_idx0 = a;
        merge.gpm_idx1 = b - u32::from(b > a);
        Ok(Projection::Leaf(
            view,
            Expected::Geometric(Geometric {
                parts,
                history: walker.hmvp_table().entries.clone(),
            }),
        ))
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

impl Geometric {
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
