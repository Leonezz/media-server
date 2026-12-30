//! §8.8.3. A split prediction registers extra transform edges in the
//! walker. Only that case needs a replacement pass. Keep the original
//! coded leaves from the start of the slice, independent of CU maps.
use oxideav_h266::{
    coding_tree::TreeType,
    ctu::CtuWalker,
    deblock::{DeblockCu, DeblockMvCell, DeblockMvGrid},
    inter::MotionField,
    leaf_cu::{CuPredMode, LeafCuInfo, LeafCuResidual},
    reconstruct::PictureBuffer,
    sbtmvp::SBTMVP_SUBBLOCK_SIZE,
};

use super::{CELL, DecodeError, Result, Sampler, VvcSliceReferences, inter_motion, uniform};
use crate::{
    access::{CodedPicture, VvcSliceType},
    decode::{MAX_LUMA_SAMPLES, deblocking, slice_alf, supports_local_filters},
};

const FILTER: &str = "SbTMVP nonuniform deblocking";

pub(in crate::decode::blocks) enum SubblockEdges {
    Native(DecodeError),
    Tracking(Vec<DeblockCu>),
    Required(Vec<DeblockCu>),
    Applied,
}

impl SubblockEdges {
    pub(in crate::decode::blocks) fn new<T>(au: &CodedPicture<'_, T>, sample_cus: bool) -> Self {
        let config = au.config();
        let seq = config.sequence();
        let [sh] = au.slices() else {
            return Self::Native(DecodeError::Unsupported(FILTER));
        };
        // With affine enabled, only the inter-layer ColPic path checks
        // the selected SbCol or spatial affine grid before filtering.
        let inter_layer_col = || {
            let ph = au.picture_header();
            let (list, index) = sh.collocated_reference(ph)?;
            let selection = sh.reference_lists(ph).get(list)?;
            selection.selected(seq, list)?.entries.get(index)?.ilrp_idx
        };
        if !sample_cus
            || seq.sps_sbtmvp_enabled_flag != Some(true)
            || (seq.sps_affine_enabled_flag && inter_layer_col().is_none())
            || au.picture_header().ph_temporal_mvp_enabled_flag != Some(true)
            || sh.slice_type() != VvcSliceType::B
            || !deblocking::enabled(au, sh)
            || config.picture().tile_count() != 1
            || !supports_local_filters(au)
            || slice_alf(au, sh)
        {
            return Self::Native(DecodeError::Unsupported(FILTER));
        }
        let (width, height) = config.reference_geometry().coded_size();
        if u64::from(width) * u64::from(height) > MAX_LUMA_SAMPLES / 2 {
            return Self::Native(DecodeError::Limit);
        }
        Self::Tracking(Vec::new())
    }

    // An unavailable projection must leave the native filter unchanged
    // unless and until a nonuniform correction really uses split views.
    pub(in crate::decode::blocks) fn record(
        &mut self,
        walker: &CtuWalker<'_, '_>,
        cu: &LeafCuInfo,
        tus: &LeafCuResidual,
        sampler: &Sampler<'_>,
    ) -> Result<()> {
        let leaves = match self {
            Self::Native(_) => return Ok(()),
            Self::Applied => return Err(DecodeError::InconsistentPicture),
            Self::Tracking(leaves) | Self::Required(leaves) => leaves,
        };
        let record = if leaves.len() == uniform::MAX_CUS {
            Err(DecodeError::Limit)
        } else {
            coded_leaf(walker, cu, tus, sampler)
        };
        match record {
            Ok(leaf) => leaves.push(leaf),
            Err(error) if matches!(self, Self::Required(_)) => return Err(error),
            Err(error) => *self = Self::Native(error),
        }
        Ok(())
    }

    pub(in crate::decode::blocks) fn select(&mut self) -> Result<()> {
        match self {
            Self::Applied => return Err(DecodeError::InconsistentPicture),
            Self::Required(_) => {}
            Self::Tracking(leaves) => *self = Self::Required(std::mem::take(leaves)),
            Self::Native(error) => {
                return Err(std::mem::replace(error, DecodeError::InconsistentPicture));
            }
        }
        Ok(())
    }

    pub(in crate::decode::blocks) fn applied(&self) -> bool {
        matches!(self, Self::Applied)
    }

    pub(in crate::decode::blocks) fn filter<R: Copy>(
        &mut self,
        walker: &CtuWalker<'_, '_>,
        frame: &mut PictureBuffer,
        sampler: Option<&Sampler<'_>>,
        refs: &VvcSliceReferences<R>,
    ) -> Result<()> {
        if let Self::Required(leaves) = self {
            let sampler = sampler.ok_or(DecodeError::InconsistentPicture)?;
            let grid = motion_grid(
                walker.motion_field(),
                leaves,
                refs,
                walker.reference_layer_ids(),
            )?;
            sampler.inverse_luma(&mut frame.luma);
            uniform::apply(walker, frame, leaves, None, &grid);
            *self = Self::Applied;
        }
        Ok(())
    }
}

fn coded_leaf(
    walker: &CtuWalker<'_, '_>,
    cu: &LeafCuInfo,
    tus: &LeafCuResidual,
    sampler: &Sampler<'_>,
) -> Result<DeblockCu> {
    let merge = &cu.inter.merge_data;
    if cu.tree != TreeType::SingleTree
        || merge.ciip_flag
        || merge.gpm_flag
        || cu.inter.non_merge.inter_affine_flag
    {
        return Err(DecodeError::Unsupported(FILTER));
    }
    let mut leaf =
        uniform::coded_leaf(walker, cu, tus, sampler)?.ok_or(DecodeError::Unsupported(FILTER))?;
    if merge.merge_subblock_flag {
        // §8.8.3.4 uses the 8-sample edge grid for SbCol and affine,
        // including zero padding. At size 8 the two numSb > 1 tests
        // differ, but a TB that short already limits the filter to
        // three taps before the five-tap cap (1229, 1240).
        let side = SBTMVP_SUBBLOCK_SIZE as u32;
        if cu.pred_mode != CuPredMode::Inter
            || !leaf.w.is_multiple_of(side)
            || !leaf.h.is_multiple_of(side)
        {
            return Err(DecodeError::InconsistentPicture);
        }
        leaf.num_sb = Some((leaf.w / side, leaf.h / side));
    }
    Ok(leaf)
}

// §8.8.3.5 uses every unrefined 4×4 vector. Use the raw field, not
// the spatial-neighbour view clipped to the last CTU. The original
// list and slot identify the layer for references with equal POCs.
fn motion_grid<R: Copy>(
    field: &MotionField,
    leaves: &[DeblockCu],
    refs: &VvcSliceReferences<R>,
    layers: Option<[&[u8]; 2]>,
) -> Result<DeblockMvGrid> {
    let w = field.blocks_w as usize;
    let h = field.blocks_h as usize;
    if w == 0 || h == 0 || w.checked_mul(h) != Some(field.field.len()) {
        return Err(DecodeError::InconsistentPicture);
    }
    let mut cells = vec![DeblockMvCell::default(); field.field.len()];
    for cu in leaves.iter().filter(|leaf| !leaf.intra) {
        for y in cu.y / CELL..(cu.y + cu.h).div_ceil(CELL) {
            for x in cu.x / CELL..(cu.x + cu.w).div_ceil(CELL) {
                if x >= field.blocks_w || y >= field.blocks_h {
                    return Err(DecodeError::InconsistentPicture);
                }
                let i = y as usize * w + x as usize;
                let motion = inter_motion(field.field[i], refs)?;
                let mut cell =
                    uniform::motion_cell(motion).ok_or(DecodeError::Unsupported(FILTER))?;
                if let Some([l0, l1]) = layers {
                    if let Some(mv) = motion[0] {
                        cell.layer_id_l0 = *l0
                            .get(usize::from(mv.ref_idx))
                            .ok_or(DecodeError::InconsistentPicture)?;
                    }
                    if let Some(mv) = motion[1] {
                        cell.layer_id_l1 = *l1
                            .get(usize::from(mv.ref_idx))
                            .ok_or(DecodeError::InconsistentPicture)?;
                    }
                }
                cells[i] = cell;
            }
        }
    }
    Ok(DeblockMvGrid {
        cells,
        cells_w: w,
        cells_h: h,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        VvcLayerId,
        decode::blocks::edges::transforms::Layout,
        output::{VvcReferenceBinding, VvcReferenceSource, VvcReferenceTarget},
    };
    use oxideav_h266::inter::{MotionVector, MvField};

    #[test]
    fn filter_reads_every_cell_and_resolves_the_actual_list_slots() {
        let st = VvcReferenceBinding {
            target: VvcReferenceTarget::ShortTerm(0),
            source: VvcReferenceSource::Picture { id: 1, poc: 0 },
            active: true,
            scale: None,
        };
        let ilrp = VvcReferenceBinding {
            target: VvcReferenceTarget::InterLayer {
                layer_id: VvcLayerId::BASE,
                poc: 2,
            },
            source: VvcReferenceSource::Picture { id: 4, poc: 2 },
            ..st
        };
        let mut refs = VvcSliceReferences {
            lists: [vec![st], vec![ilrp]],
            collocated: None,
        };
        let mut field = MotionField::new(16, 8);
        let left = MvField {
            available: true,
            mode_inter: true,
            pred_flag_l1: true,
            mv_l1: MotionVector { x: -24, y: 0 },
            ref_idx_l0: -1,
            ref_idx_l1: 0,
            ..Default::default()
        };
        let right = MvField {
            pred_flag_l0: true,
            ref_idx_l0: 0,
            mv_l0: MotionVector { x: -144, y: 0 },
            mv_l1: MotionVector { x: -16, y: 0 },
            ..left
        };
        field.write_block(0, 0, 8, 8, left);
        field.write_block(8, 0, 8, 8, right);
        field.set_region(8, 0, 16, 8, 16);
        let cu = LeafCuInfo {
            pred_mode: CuPredMode::Inter,
            cb_width: 16,
            cb_height: 8,
            ..Default::default()
        };
        let leaves = [uniform::record(&cu, 54, [51; 3], Layout::Single)];
        let grid = motion_grid(&field, &leaves, &refs, None).unwrap();
        for y in [0, 4] {
            let p = grid.at_luma(7, y);
            let q = grid.at_luma(8, y);
            assert!(!p.pred_l0 && p.pred_l1 && q.pred_l0 && q.pred_l1);
            assert_eq!((p.poc_l1, q.poc_l0, q.poc_l1), (2, 0, 2));
            assert_eq!((p.mv_l1, q.mv_l0, q.mv_l1), ((-24, 0), (-144, 0), (-16, 0)));
        }
        // A later active slot names a different direct layer at the
        // same POC. A per-cell deblocking pass needs both identities.
        refs.lists[0].push(VvcReferenceBinding {
            target: VvcReferenceTarget::InterLayer {
                layer_id: VvcLayerId::try_from(2).unwrap(),
                poc: 2,
            },
            source: VvcReferenceSource::Picture { id: 5, poc: 2 },
            ..st
        });
        field.write_block(
            12,
            4,
            4,
            4,
            MvField {
                ref_idx_l0: 1,
                ..right
            },
        );
        let grid = motion_grid(&field, &leaves, &refs, Some([&[3, 2], &[0]])).unwrap();
        let p = grid.at_luma(8, 4);
        let q = grid.at_luma(12, 4);
        assert_eq!((p.poc_l0, p.layer_id_l0), (0, 3));
        assert_eq!(
            (q.poc_l0, q.poc_l1, q.layer_id_l0, q.layer_id_l1),
            (2, 2, 2, 0)
        );
        assert!(matches!(
            motion_grid(&field, &leaves, &refs, Some([&[3], &[0]])),
            Err(DecodeError::InconsistentPicture)
        ));
        refs.lists[0][0].active = false;
        assert!(motion_grid(&field, &leaves, &refs, None).is_err());
        refs.lists[0][0] = VvcReferenceBinding {
            source: VvcReferenceSource::Generated { poc: 0 },
            ..st
        };
        assert!(matches!(
            motion_grid(&field, &leaves, &refs, None),
            Err(DecodeError::Unsupported(FILTER))
        ));
        refs.lists[0][0] = st;
        field.write_block(12, 4, 4, 4, MvField::UNAVAILABLE);
        assert!(matches!(
            motion_grid(&field, &leaves, &refs, None),
            Err(DecodeError::InconsistentPicture)
        ));
    }
}
