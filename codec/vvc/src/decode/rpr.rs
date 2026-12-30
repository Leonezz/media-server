//! H.266 V4 §8.5.6.3. Resolve sampling from the actual post-merge
//! motion field. Install each reconstructed block before the next CU
//! can use its samples and before in-loop filtering or DPB insertion.
use super::{
    DecodeError, Rect, backend,
    blocks::Capture,
    recovery::{PredictionSources, ResidualAps},
};
use crate::{
    VvcChromaFormat,
    access::{CodedPicture, VvcSliceHeader},
    output::{VvcReferenceSource, VvcReferenceTarget, VvcSliceReferences},
};
use oxideav_h266::{
    coding_tree::TreeType,
    ctu::{CtuCu, CtuWalker},
    inter::{ExplicitWpTables, MotionField, MotionVector, MvField},
    leaf_cu::{CuPredMode, LeafCuInfo, LeafCuResidual},
    picture_header::PictureHeader,
    reconstruct::{PictureBuffer, PicturePlane},
    slice_header::SliceType,
};
use predict::{LumaFilter, Prediction, Reference};
pub(super) use predict::{chroma_filter, luma_filter, separable, uni_precision, uni_sample};
pub(super) use residual::{Unit as TransformUnit, max_tb_size};
mod filters;
mod lmcs;
pub(super) use lmcs::{ColumnScale, Mapping};
mod mmvd;
mod predict;
mod residual;
mod subblock;
mod temporal;

type Result<T> = std::result::Result<T, DecodeError>;

// §8.5.5.9. Layered preflight bound the actual direct PU for each
// slot. The walker has one PROF switch for the whole slice. It can
// apply the PH directly when every active slot is native.
pub(super) fn native_ilrp_affine<R>(chroma_idc: u8, refs: &VvcSliceReferences<R>) -> bool {
    chroma_idc == VvcChromaFormat::Yuv420 as u8
        && matches!(refs.collocated, Some(VvcReferenceSource::Picture { .. }))
        && refs.lists.iter().all(|list| {
            list.first().is_some_and(|r| r.active)
                && list.iter().filter(|r| r.active).all(|r| {
                    matches!(r.target, VvcReferenceTarget::InterLayer { .. })
                        && r.scale.is_some_and(|s| !s.constraints_active)
                })
        })
}

pub(in crate::decode) enum Expected {
    Translation(MvField),
    Subblocks(subblock::Grid),
    Affine(subblock::Affine),
    ResampledAffine(subblock::Affine),
    Geometric(temporal::Geometric),
    ResampledGeometric(temporal::Geometric),
}

pub(in crate::decode) enum Projection {
    Leaf(LeafCuInfo, Expected),
    Split(subblock::Split),
}

impl Projection {
    pub(in crate::decode) fn translation((view, mv): (LeafCuInfo, MvField)) -> Self {
        Self::Leaf(view, Expected::Translation(mv))
    }
}

const UNSUPPORTED_PREDICTION: &str = "RPR subblock, geometric or combined prediction";

// One Sampler owns one slice and borrows its actual native ColPic.
// Defer the bounded field scan until the first subblock merge.
enum StrpAffine<'a> {
    Disabled,
    Spatial,
    Collocated {
        field: &'a MotionField,
        has_inter: std::cell::OnceCell<bool>,
    },
}

pub(super) struct Sampler<'a> {
    pictures: PredictionSources<'a>,
    unavailable: Option<&'a PictureBuffer>,
    weights: Option<&'a ExplicitWpTables>,
    current: [i64; 2],
    chroma: VvcChromaFormat,
    collocated: [bool; 2],
    mmvd_fullpel: bool,
    prof_disabled: bool,
    col_slot: Option<(usize, usize)>,
    single_region: bool,
    strp_ciip: bool,
    strp_affine: StrpAffine<'a>,
    mixed_prediction_lists: bool,
    chroma_qps: Vec<Vec<i32>>,
    lmcs: Option<Mapping>,
    projected_sbcol: subblock::ProjectedSbCol,
}

impl<'a> Sampler<'a> {
    pub(super) fn new<S, R>(
        (au, slice, refs, mut mixed_prediction_lists): (
            &CodedPicture<'_, S>,
            &VvcSliceHeader,
            &VvcSliceReferences<R>,
            bool,
        ),
        walker: &CtuWalker<'_, '_>,
        pictures: PredictionSources<'a>,
        unavailable: Option<&'a PictureBuffer>,
        weights: Option<&'a ExplicitWpTables>,
        ph: &PictureHeader,
        aps: ResidualAps<'a>,
    ) -> Result<Self> {
        const MAX_STRP_BIT_DEPTH: u32 = 12;
        let config = au.config();
        let seq = config.sequence();
        let sh = walker.slice_header();
        if sh.sh_alf_enabled_flag != super::slice_alf(au, slice)
            || sh.sh_explicit_scaling_list_used_flag != aps.scaling.is_some()
            || sh.sh_lmcs_used_flag != aps.lmcs.is_some()
        {
            return Err(DecodeError::InconsistentPicture);
        }
        let lmcs = Mapping::derive(aps, ph, walker.sps().bit_depth_y())?;
        let sps = walker.sps();
        let chroma_qps = sps
            .tool_flags
            .chroma_qp_tables
            .iter()
            .map(|table| table.build(6 * sps.sps_bitdepth_minus8 as i32))
            .collect();
        let col_slot = slice.collocated_reference(au.picture_header());
        if mixed_prediction_lists && let Some((list, index)) = col_slot {
            // §§8.3.3 and 8.5.2.12. The plan bound the native slot and
            // checked ColPic's field. Require the current ILRP marking
            // and either ColPic's own ILRP marking or its verified STRPs.
            let current =
                super::layered::active_ilrp_poc(refs).ok_or(DecodeError::MissingReference)?;
            let target = refs.lists[list][index].target;
            let col_poc = match target {
                VvcReferenceTarget::ShortTerm(poc) => poc,
                VvcReferenceTarget::InterLayer { poc, .. } if poc == current => poc,
                _ => return Err(DecodeError::InconsistentPicture),
            };
            let col = pictures.get(target, col_poc)?;
            let field = col
                .picture
                .motion_field
                .as_deref()
                .ok_or(DecodeError::MissingReference)?;
            let current_lt = walker.motion_field().is_long_term(current);
            let col_lt = field.is_long_term(col_poc);
            mixed_prediction_lists = current_lt && (col_lt || col.native_strps.is_some());
            if matches!(target, VvcReferenceTarget::InterLayer { .. }) && !mixed_prediction_lists {
                return Err(DecodeError::InconsistentPicture);
            }
        }
        let strp = (seq.sps_ciip_enabled_flag || seq.sps_affine_enabled_flag)
            && sps.bit_depth_y() <= MAX_STRP_BIT_DEPTH
            && super::resampled_p_strps(au, refs);
        let strp_affine = if !strp
            || !seq.sps_affine_enabled_flag
            || sps.sps_entropy_coding_sync_enabled_flag
            || weights.is_some()
            || seq.subpictures.is_some()
        {
            StrpAffine::Disabled
        } else if let Some((list, slot)) = col_slot {
            let entry = refs.lists[list]
                .get(slot)
                .filter(|r| r.active && r.scale.is_some_and(|s| !s.constraints_active))
                .ok_or(DecodeError::MissingReference)?;
            let VvcReferenceSource::Picture { poc, .. } = entry.source else {
                return Err(DecodeError::MissingReference);
            };
            let col = pictures.get(entry.target, poc)?;
            StrpAffine::Collocated {
                field: col
                    .picture
                    .motion_field
                    .as_deref()
                    .ok_or(DecodeError::MissingReference)?,
                has_inter: std::cell::OnceCell::new(),
            }
        } else {
            StrpAffine::Spatial
        };
        Ok(Self {
            pictures,
            unavailable,
            weights,
            current: config.reference_geometry().scaling_origin(),
            chroma: seq.prefix.sps_chroma_format_idc,
            collocated: [
                seq.sps_chroma_horizontal_collocated_flag.unwrap_or(true),
                seq.sps_chroma_vertical_collocated_flag.unwrap_or(true),
            ],
            mmvd_fullpel: ph.ph_mmvd_fullpel_only_flag,
            prof_disabled: ph.ph_prof_disabled_flag,
            col_slot,
            mixed_prediction_lists,
            // §§8.5.6.6–7. The walker and the scaled predictor use the
            // same L0 weight table. Each weights the selected reference
            // before LMCS, Planar blending and residual addition.
            // §6.4.4. begin_reconstruction_ctu sets the WPP column bound
            // for both merge derivation and the replacement Planar predictor.
            strp_ciip: strp && seq.sps_ciip_enabled_flag,
            strp_affine,
            single_region: au.slices().len() == 1
                && config.picture().tile_count() == 1
                && seq.subpictures.is_none(),
            chroma_qps,
            lmcs,
            projected_sbcol: subblock::ProjectedSbCol::default(),
        })
    }

    // §8.8.2.2 precedes the whole-picture deblocking pass. The split
    // projection only runs with one slice and its bound LMCS mapping.
    pub(in crate::decode) fn inverse_luma(&self, luma: &mut PicturePlane) {
        if let Some(mapping) = &self.lmcs {
            mapping.inverse_luma(
                luma,
                Rect {
                    x: 0,
                    y: 0,
                    width: luma.width as u32,
                    height: luma.height as u32,
                },
            );
        }
    }

    fn reference<R: Copy>(
        &self,
        refs: &VvcSliceReferences<R>,
        list: usize,
        index: i32,
        motion: MotionVector,
        filter: LumaFilter,
    ) -> Result<Reference<'a>> {
        let (sw, sh) = self.chroma.units();
        let entry = refs.lists[list]
            .get(usize::try_from(index).map_err(|_| DecodeError::MissingReference)?)
            .filter(|r| r.active)
            .ok_or(DecodeError::MissingReference)?;
        let scale = entry.scale.ok_or(DecodeError::MissingReference)?;
        let (source, reference) = match entry.source {
            VvcReferenceSource::Picture { poc, .. } => {
                let picture = self.pictures.get(entry.target, poc)?;
                (picture.picture.frame.as_ref(), picture.origin)
            }
            VvcReferenceSource::Generated { .. } if !scale.constraints_active => (
                self.unavailable.ok_or(DecodeError::MissingReference)?,
                self.current,
            ),
            _ => return Err(DecodeError::MissingReference),
        };
        Ok(Reference {
            prof: None,
            index,
            source,
            prediction: Prediction {
                current: self.current,
                reference,
                scale,
                collocated: self.collocated,
                subsampling: [sw, sh],
                motion,
                filter,
            },
        })
    }

    fn selected<R: Copy>(
        &self,
        refs: &VvcSliceReferences<R>,
        mv: MvField,
        filter: LumaFilter,
    ) -> Result<[Option<Reference<'a>>; 2]> {
        let resolve = |list, index, motion| self.reference(refs, list, index, motion, filter);
        Ok([
            mv.pred_flag_l0
                .then(|| resolve(0, mv.ref_idx_l0, mv.mv_l0))
                .transpose()?,
            mv.pred_flag_l1
                .then(|| resolve(1, mv.ref_idx_l1, mv.mv_l1))
                .transpose()?,
        ])
    }

    pub(super) fn reconstruct<R: Copy>(
        &mut self,
        walker: &CtuWalker<'_, '_>,
        leaf: (&CtuCu, &LeafCuInfo, &LeafCuResidual),
        frame: &mut PictureBuffer,
        refs: &VvcSliceReferences<R>,
        expected: Option<Expected>,
    ) -> Result<()> {
        let (_, info, _) = leaf;
        let rect = Rect {
            x: info.x0,
            y: info.y0,
            width: info.cb_width,
            height: info.cb_height,
        };
        let layout = walker.layout();
        if !(1..=layout.ctb_size_y).contains(&rect.width)
            || !(1..=layout.ctb_size_y).contains(&rect.height)
            || rect.x.saturating_add(rect.width) > layout.pic_width_luma
            || rect.y.saturating_add(rect.height) > layout.pic_height_luma
        {
            return Err(DecodeError::InconsistentPicture);
        }
        if info.pred_mode != CuPredMode::Inter {
            return Ok(());
        }
        if walker.slice_header().sh_slice_type == SliceType::I {
            return Err(DecodeError::InconsistentPicture);
        }
        let inter = &info.inter;
        let expected = match expected {
            Some(Expected::Geometric(geometry)) => return geometry.verify(walker, info),
            Some(Expected::ResampledGeometric(geometry)) => {
                geometry.verify(walker, info)?;
                // §8.5.7.1. The two partitions can use the same list and
                // slot with different vectors. Neither uses hpelIfIdx.
                let [a, b] = geometry.parts.map(|(list, mv, slot)| {
                    self.reference(refs, usize::from(list), slot, mv, LumaFilter::Normal)
                });
                let parts = [a?, b?];
                return self.reconstruct_samples(walker, leaf, frame, rect, |component, dst| {
                    predict::write_geometric(
                        &parts,
                        inter.merge_data.gpm_partition_idx,
                        rect,
                        component,
                        dst,
                    )
                });
            }
            Some(Expected::Affine(affine)) => return affine.verify(walker, rect).map(drop),
            Some(Expected::ResampledAffine(affine)) => {
                let grid = affine.verify(walker, rect)?;
                let prof = affine.prof(refs, rect, self.prof_disabled)?;
                // §§8.5.5.9 and 8.5.6.4 refine only native luma predictions.
                // §8.5.6.1 uses a 4×4 prediction block on every plane.
                return self.reconstruct_samples(walker, leaf, frame, rect, |component, dst| {
                    let (sx, sy) = if component == 0 {
                        (1, 1)
                    } else {
                        self.chroma.units()
                    };
                    grid.for_each_block(rect, [sx, sy], |block, mv| {
                        let mut lists = self.selected(refs, mv, LumaFilter::Affine)?;
                        if component == 0 {
                            for (list, refinement) in lists.iter_mut().zip(&prof) {
                                if let Some(input) = list {
                                    input.prof = refinement.as_ref();
                                }
                            }
                        }
                        predict::write(&lists, mv.bcw_idx, block, component, self.weights, dst)
                    })
                });
            }
            Some(Expected::Subblocks(grid)) => {
                grid.verify(walker.motion_field(), &walker.hmvp_table().entries, rect)?;
                let Some(filter) = grid.prediction else {
                    return Ok(());
                };
                // A genuine affine zero candidate remains a valid inherited
                // neighbour. Only synthetic SbCol control points are excluded.
                if filter == LumaFilter::Normal && walker.sps().tool_flags.affine_enabled_flag {
                    self.projected_sbcol.record(walker.motion_field(), rect);
                }
                return self.reconstruct_samples(walker, leaf, frame, rect, |component, dst| {
                    let (sx, sy) = if component == 0 {
                        (1, 1)
                    } else {
                        self.chroma.units()
                    };
                    for (block, mv) in grid.predictions(rect, [sx, sy]) {
                        let lists = self.selected(refs, mv, filter)?;
                        predict::write(&lists, mv.bcw_idx, block, component, self.weights, dst)?;
                    }
                    Ok(())
                });
            }
            Some(Expected::Translation(mv)) => Some(mv),
            None => None,
        };
        if inter.merge_data.gpm_flag
            || inter.merge_data.merge_subblock_flag
            || inter.non_merge.inter_affine_flag
            || (inter.merge_data.ciip_flag
                && !(self.strp_ciip && info.tree == TreeType::SingleTree)
                && refs
                    .lists
                    .iter()
                    .flatten()
                    .any(|r| r.active && r.scale.is_none_or(|s| s.constraints_active))
                && (!self.resampled_direct_prediction(walker, info, refs)
                    // The walker's Planar predictor stores samples in i16.
                    || walker.sps().bit_depth_y() >= i16::BITS))
        {
            return Err(DecodeError::Unsupported(UNSUPPORTED_PREDICTION));
        }
        let mv = Capture::uniform_motion(walker.motion_field(), rect)
            .map_err(|_| DecodeError::InconsistentPicture)?;
        let filter = if mv.hpel_if_idx == 1 {
            LumaFilter::HalfPel
        } else {
            LumaFilter::Normal
        };
        let lists = self.selected(refs, mv, filter)?;
        if let Some(expected) = expected {
            // §8.5.2.1 updates history only when this CU completes a
            // parallel merge region in both directions. Check the result
            // before any later CU can use this motion.
            let par = walker.sps().tool_flags.log2_parallel_merge_level_minus2 + 2;
            let update = (rect.x + rect.width) >> par > rect.x >> par
                && (rect.y + rect.height) >> par > rect.y >> par;
            if mv != expected || (update && walker.hmvp_table().entries.last() != Some(&expected)) {
                return Err(DecodeError::InconsistentPicture);
            }
        } else if inter.merge_data.mmvd_merge_flag
            && let [Some(l0), l1] = &lists
        {
            // Without a verified projection, reject mixed offsets that
            // the walker's short-term assumption cannot reproduce.
            // selected() has verified both active indices above.
            let ilrp = |target| matches!(target, VvcReferenceTarget::InterLayer { .. });
            let first = ilrp(refs.lists[0][l0.index as usize].target);
            let mixed = if let Some(l1) = l1 {
                ilrp(refs.lists[1][l1.index as usize].target) != first
            } else {
                // §8.5.2.1 can discard L1 *after* MMVD. Only a surviving
                // ILRP can lose an offset here. A surviving STRP already
                // gets the raw offset when paired with an ILRP (561–562).
                first
                    && matches!((rect.width, rect.height), (4, 8) | (8, 4))
                    && refs.lists[1].iter().any(|r| r.active && !ilrp(r.target))
            };
            if mixed {
                return Err(DecodeError::Unsupported("mixed inter-layer MMVD"));
            }
        }
        if !lists
            .iter()
            .flatten()
            .any(|l| l.prediction.scale.constraints_active)
        {
            return Ok(());
        }
        // §§8.5.6.6.1–2. A nonzero inherited BCW index disables
        // explicit weights, but CIIP still uses the equal blend (980).
        // Leave the original motion and BCW index in the walker.
        let (bcw, weights) = if inter.merge_data.ciip_flag && mv.bcw_idx != 0 {
            (0, None)
        } else {
            (mv.bcw_idx, self.weights)
        };
        self.reconstruct_samples(walker, leaf, frame, rect, |component, dst| {
            predict::write(&lists, bcw, rect, component, weights, dst)
        })
    }

    fn reconstruct_samples(
        &self,
        walker: &CtuWalker<'_, '_>,
        (cu, info, levels): (&CtuCu, &LeafCuInfo, &LeafCuResidual),
        frame: &mut PictureBuffer,
        rect: Rect,
        predict: impl Fn(u32, &mut PicturePlane) -> Result<()>,
    ) -> Result<()> {
        if info.lfnst_idx != 0 {
            return Err(DecodeError::Unsupported(
                "RPR transform partition or kernel",
            ));
        }
        self.validate_residual(walker, rect, info, levels)?;

        // §8.5.6.3 only changes the prediction. Fill every component
        // before the walker's shared §§8.5.8 and 8.7 path applies LMCS,
        // the selected scaling matrix and the cross-component ACT.
        predict(0, &mut frame.luma)?;
        if self.chroma != VvcChromaFormat::Monochrome {
            predict(1, &mut frame.cb)?;
            predict(2, &mut frame.cr)?;
        }
        walker
            .reconstruct_inter_from_prediction(cu, info, levels, frame)
            .map_err(backend)
    }
}
