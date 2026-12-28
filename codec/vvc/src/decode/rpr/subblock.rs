//! H.266 V4 §§8.5.5.2–4. The walker can use a mixed RPL for SbTMVP
//! when both zero slots are native short-term pictures. Its per-cell
//! zero-distance exclusion then discards long-term ILRPs in ColPic.
use super::{
    Capture, DecodeError, Rect, Result, VvcReferenceSource, VvcReferenceTarget, VvcSliceReferences,
};
use oxideav_h266::{
    inter::{MotionField, MotionVector},
    sbtmvp::{SBCOL_REF_IDX, SBTMVP_SUBBLOCK_SIZE, SbTmvpTempMvInputs, derive_temp_mv},
    slice_header::SliceType,
};

// Equation (719) fixes both reference indices before the subblock's
// direction is known. A zero-motion padding candidate also uses slot 0.
// Neither an ILRP nor a translated STRP here can use native prediction.
pub(super) fn check_slots<R: Copy>(refs: &VvcSliceReferences<R>) -> Result<()> {
    for (list, entries) in refs.lists.iter().enumerate() {
        let slot = entries
            .first()
            .filter(|r| r.active)
            .ok_or(DecodeError::MissingReference)?;
        if !matches!(
            (slot.target, slot.source),
            (VvcReferenceTarget::ShortTerm(target), VvcReferenceSource::Picture { poc, .. })
                if target == poc
        ) || slot.scale.is_none_or(|s| s.constraints_active)
        {
            return Err(DecodeError::Unsupported(if list == 0 {
                "mixed SbTMVP requires an unscaled STRP in L0[0]"
            } else {
                "mixed SbTMVP requires an unscaled STRP in L1[0]"
            }));
        }
    }
    Ok(())
}

// §8.5.5.2 excludes A1 in the current parallel merge region. The
// walker reads the motion cell directly. In this case it must yield
// the same integer-sample displacement as an unavailable A1 (727–728).
pub(super) fn check_a1<R: Copy>(
    field: &MotionField,
    refs: &VvcSliceReferences<R>,
    col_pic_poc: i32,
    [x, y]: [u32; 2],
    height: u32,
    par: u32,
) -> Result<()> {
    let bottom = y + height - 1;
    if x == 0 || x >> par != (x - 1) >> par || y >> par != bottom >> par {
        return Ok(());
    }
    let a1 = field.get_at_luma((x - 1) as i32, bottom as i32);
    let poc = |list: usize, idx: i32| {
        refs.lists[list]
            .get(usize::try_from(idx).ok()?)?
            .source
            .poc()
    };
    let shift = derive_temp_mv(SbTmvpTempMvInputs {
        available_a1: a1.available,
        pred_flag_l0_a1: a1.pred_flag_l0,
        pred_flag_l1_a1: a1.pred_flag_l1,
        ref_idx_l0_a1: a1.ref_idx_l0,
        ref_idx_l1_a1: a1.ref_idx_l1,
        mv_l0_a1: a1.mv_l0,
        mv_l1_a1: a1.mv_l1,
        slice_type: SliceType::B,
        col_pic_poc,
        poc_of_l0_ref: &|idx| poc(0, idx),
        poc_of_l1_ref: &|idx| poc(1, idx),
    });
    if shift != MotionVector::ZERO {
        return Err(DecodeError::Unsupported(
            "mixed SbTMVP A1 in parallel merge region",
        ));
    }
    Ok(())
}

pub(super) fn verify_grid(field: &MotionField, rect: Rect) -> Result<()> {
    // Equations (715)–(718). Check every 4×4 cell within each 8×8
    // subblock. Different subblocks can use different vectors or lists.
    const SIDE: u32 = SBTMVP_SUBBLOCK_SIZE as u32;
    if rect.width == 0
        || rect.height == 0
        || !rect.width.is_multiple_of(SIDE)
        || !rect.height.is_multiple_of(SIDE)
    {
        return Err(DecodeError::InconsistentPicture);
    }
    for dy in (0..rect.height).step_by(SIDE as usize) {
        for dx in (0..rect.width).step_by(SIDE as usize) {
            let sb = Rect {
                x: rect.x + dx,
                y: rect.y + dy,
                width: SIDE,
                height: SIDE,
            };
            let mv =
                Capture::uniform_motion(field, sb).map_err(|_| DecodeError::InconsistentPicture)?;
            if (mv.pred_flag_l0 && mv.ref_idx_l0 != SBCOL_REF_IDX)
                || (mv.pred_flag_l1 && mv.ref_idx_l1 != SBCOL_REF_IDX)
                || mv.bcw_idx != 0
                || mv.hpel_if_idx != 0
            {
                return Err(DecodeError::InconsistentPicture);
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{VvcLayerId, access::VvcReferenceScale, output::VvcReferenceBinding};
    use oxideav_h266::inter::MvField;

    fn mixed() -> VvcSliceReferences<()> {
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
    fn only_the_zero_slots_must_be_native_short_term_references() {
        let refs = mixed();
        check_slots(&refs).unwrap();
        for (list, reason) in [
            "mixed SbTMVP requires an unscaled STRP in L0[0]",
            "mixed SbTMVP requires an unscaled STRP in L1[0]",
        ]
        .into_iter()
        .enumerate()
        {
            let mut bad = refs.clone();
            bad.lists[list].swap(0, 1);
            assert!(matches!(check_slots(&bad), Err(DecodeError::Unsupported(r)) if r == reason));
            let slot = &mut bad.lists[list][0];
            *slot = refs.lists[list][0];
            let scale = slot.scale.as_mut().unwrap();
            scale.constraints_active = true;
            scale.translation = Some([2, 0]);
            assert!(matches!(check_slots(&bad), Err(DecodeError::Unsupported(r)) if r == reason));
            bad.lists[list][0].active = false;
            assert!(matches!(
                check_slots(&bad),
                Err(DecodeError::MissingReference)
            ));
        }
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
        field.write_block(0, 0, 8, 8, left);
        check_a1(&field, &refs, 0, [8, 0], 8, 3).unwrap();
        assert!(matches!(
            check_a1(&field, &refs, 0, [8, 0], 8, 4),
            Err(DecodeError::Unsupported(
                "mixed SbTMVP A1 in parallel merge region"
            ))
        ));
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
        check_a1(&field, &refs, 0, [8, 0], 8, 4).unwrap();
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
        verify_grid(&field, rect).unwrap();
        field.write_block(92, 28, 4, 4, top);
        assert!(matches!(
            verify_grid(&field, rect),
            Err(DecodeError::InconsistentPicture)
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
            verify_grid(&field, rect),
            Err(DecodeError::InconsistentPicture)
        ));
    }
}
