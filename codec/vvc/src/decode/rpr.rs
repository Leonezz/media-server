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
    access::CodedPicture,
    output::{VvcReferenceSource, VvcReferenceTarget, VvcSliceReferences},
};
use oxideav_h266::{
    ctu::CtuWalker,
    inter::{ExplicitWpTables, MotionVector, MvField},
    leaf_cu::{CuPredMode, LeafCuInfo, LeafCuResidual},
    lmcs::LmcsDerived,
    picture_header::PictureHeader,
    reconstruct::{PictureBuffer, PicturePlane},
    scaling_list::ScalingListData,
};
use predict::{LumaFilter, Prediction, Reference};
pub(super) use predict::{chroma_filter, luma_filter, separable, uni_precision, uni_sample};
use residual::Residual;
pub(super) use residual::{Unit as TransformUnit, max_tb_size};
mod filters;
mod mmvd;
mod predict;
mod residual;
mod subblock;
mod temporal;

type Result<T> = std::result::Result<T, DecodeError>;

// §8.5.5.9. Layered preflight bound the actual direct PU for each
// slot. The walker has one PROF switch for the whole slice. Preserve
// the PH for this 4:2:0 B path only when every active slot is native.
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
    Affine(subblock::Merge),
    Geometric(temporal::Geometric),
}

pub(in crate::decode) enum Projection<'a> {
    Leaf(LeafCuInfo, Expected),
    Split(subblock::Split<'a>),
}

impl Projection<'_> {
    pub(in crate::decode) fn translation((view, mv): (LeafCuInfo, MvField)) -> Self {
        Self::Leaf(view, Expected::Translation(mv))
    }
}

struct Mapping {
    map: LmcsDerived,
    min: u8,
    max: u8,
    chroma: bool,
}

pub(super) struct Sampler<'a> {
    pictures: PredictionSources<'a>,
    unavailable: Option<&'a PictureBuffer>,
    weights: Option<&'a ExplicitWpTables>,
    current: [i64; 2],
    chroma: VvcChromaFormat,
    collocated: [bool; 2],
    joint_sign: bool,
    mmvd_fullpel: bool,
    col_slot: Option<(usize, usize)>,
    subblock_poc: Option<i32>,
    chroma_qps: Vec<Vec<i32>>,
    lmcs: Option<Mapping>,
    scaling: Option<&'a ScalingListData>,
    size: u32,
    cols: u32,
    origins: Vec<Option<[u32; 2]>>,
    affine: subblock::Footprint,
}

impl<'a> Sampler<'a> {
    pub(super) fn new<S>(
        (au, subblock_poc): (&CodedPicture<'_, S>, Option<i32>),
        walker: &CtuWalker<'_, '_>,
        pictures: PredictionSources<'a>,
        unavailable: Option<&'a PictureBuffer>,
        weights: Option<&'a ExplicitWpTables>,
        ph: &PictureHeader,
        aps: ResidualAps<'a>,
    ) -> Result<Self> {
        let config = au.config();
        let seq = config.sequence();
        let sh = walker.slice_header();
        let layout = walker.layout();
        if sh.sh_alf_enabled_flag != super::slice_alf(au, &au.slices()[0])
            || sh.sh_explicit_scaling_list_used_flag != aps.scaling.is_some()
            || sh.sh_lmcs_used_flag != aps.lmcs.is_some()
        {
            return Err(DecodeError::InconsistentPicture);
        }
        let lmcs = if let Some(data) = aps.lmcs {
            Some(Mapping {
                map: data.derive(walker.sps().bit_depth_y()).map_err(backend)?,
                min: data.lmcs_min_bin_idx,
                max: data.lmcs_max_bin_idx(),
                chroma: ph.ph_chroma_residual_scale_flag,
            })
        } else {
            None
        };
        let sps = walker.sps();
        let chroma_qps = sps
            .tool_flags
            .chroma_qp_tables
            .iter()
            .map(|table| table.build(6 * sps.sps_bitdepth_minus8 as i32))
            .collect();
        let size = layout.ctb_size_y.min(64);
        let cols = layout.pic_width_luma.div_ceil(size);
        let rows = layout.pic_height_luma.div_ceil(size);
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
            joint_sign: ph.ph_joint_cbcr_sign_flag,
            mmvd_fullpel: ph.ph_mmvd_fullpel_only_flag,
            col_slot: au.slices()[0].collocated_reference(au.picture_header()),
            subblock_poc,
            chroma_qps,
            lmcs,
            scaling: aps.scaling,
            size,
            cols,
            origins: vec![None; (rows * cols) as usize],
            affine: subblock::Footprint::default(),
        })
    }

    // §8.8.2.2 precedes the whole-picture deblocking pass. The split
    // projection only runs with one slice and its bound LMCS mapping.
    pub(in crate::decode) fn inverse_luma(&self, luma: &mut PicturePlane) {
        if let Some(mapping) = &self.lmcs {
            for row in luma.samples.chunks_mut(luma.stride).take(luma.height) {
                for sample in &mut row[..luma.width] {
                    let y = u32::from(*sample);
                    let bin = mapping.map.idx_y_inv(y, mapping.min, mapping.max);
                    *sample = mapping.map.inverse_map_luma_sample(y, bin) as u16;
                }
            }
        }
    }

    // §8.7.5.3 (1215)–(1218). The aligned point can be inside a CU
    // with a different origin. Record it for intra and inter alike.
    fn record(&mut self, rect: Rect) {
        for y in rect.y.div_ceil(self.size)..(rect.y + rect.height).div_ceil(self.size) {
            for x in rect.x.div_ceil(self.size)..(rect.x + rect.width).div_ceil(self.size) {
                self.origins[(y * self.cols + x) as usize] = Some([rect.x, rect.y]);
            }
        }
    }
    fn chroma_scale(
        &self,
        rect: Rect,
        luma: &PicturePlane,
        n: usize,
    ) -> Result<Option<(&LmcsDerived, u32)>> {
        let Some(mapping) = self.lmcs.as_ref().filter(|l| l.chroma && n > 4) else {
            return Ok(None);
        };
        let idx = rect.y / self.size * self.cols + rect.x / self.size;
        let [x, y] = self.origins[idx as usize]
            .ok_or(DecodeError::InconsistentPicture)?
            .map(|v| v as usize);
        let mut sum = 0u32;
        for i in 0..self.size as usize {
            if x != 0 {
                sum += u32::from(luma.samples[(y + i).min(luma.height - 1) * luma.stride + x - 1]);
            }
            if y != 0 {
                sum += u32::from(luma.samples[(y - 1) * luma.stride + (x + i).min(luma.width - 1)]);
            }
        }
        let count = self.size * (u32::from(x > 0) + u32::from(y > 0));
        let avg = (sum + (count >> 1))
            .checked_div(count)
            .unwrap_or(1 << (luma.bit_depth - 1));
        let bin = mapping.map.idx_y_inv(avg, mapping.min, mapping.max);
        Ok(Some((&mapping.map, mapping.map.chroma_var_scale(bin))))
    }

    fn selected<R: Copy>(
        &self,
        refs: &VvcSliceReferences<R>,
        mv: MvField,
        filter: LumaFilter,
    ) -> Result<[Option<Reference<'a>>; 2]> {
        let (sw, sh) = self.chroma.units();
        let resolve = |list: usize, index: i32, motion: MotionVector| -> Result<Reference<'a>> {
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
        };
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
        info: &LeafCuInfo,
        levels: &LeafCuResidual,
        frame: &mut PictureBuffer,
        refs: &VvcSliceReferences<R>,
        expected: Option<Expected>,
    ) -> Result<()> {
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
        self.record(rect);
        if info.pred_mode != CuPredMode::Inter {
            return Ok(());
        }
        let inter = &info.inter;
        // With native independent references only the selected SbTMVP
        // grid needs verification. Other CUs use the original dispatch.
        if self.subblock_poc.is_some() && !inter.merge_data.merge_subblock_flag {
            return Ok(());
        }
        let expected = match expected {
            Some(Expected::Geometric(geometry)) => return geometry.verify(walker, info),
            Some(Expected::Affine(merge)) => {
                merge.verify(walker, rect)?;
                self.affine.record(walker.motion_field(), rect);
                return Ok(());
            }
            Some(Expected::Subblocks(grid)) => {
                grid.verify(walker.motion_field(), &walker.hmvp_table().entries, rect)?;
                let Some(filter) = grid.prediction else {
                    return Ok(());
                };
                if walker.sps().tool_flags.affine_enabled_flag {
                    self.affine.record(walker.motion_field(), rect);
                }
                return self.reconstruct_samples(
                    walker,
                    info,
                    levels,
                    frame,
                    rect,
                    |component, dst| {
                        let (sx, sy) = if component == 0 {
                            (1, 1)
                        } else {
                            self.chroma.units()
                        };
                        for (block, mv) in grid.predictions(rect, [sx, sy]) {
                            let lists = self.selected(refs, mv, filter)?;
                            predict::write(
                                &lists,
                                mv.bcw_idx,
                                block,
                                component,
                                self.weights,
                                dst,
                            )?;
                        }
                        Ok(())
                    },
                );
            }
            Some(Expected::Translation(mv)) => Some(mv),
            None => None,
        };
        if inter.merge_data.gpm_flag
            || inter.merge_data.merge_subblock_flag
            || inter.non_merge.inter_affine_flag
            || (inter.merge_data.ciip_flag
                && refs
                    .lists
                    .iter()
                    .flatten()
                    .any(|r| r.active && r.scale.is_none_or(|s| s.constraints_active)))
        {
            return Err(DecodeError::Unsupported(
                "RPR subblock, geometric or combined prediction",
            ));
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
        self.reconstruct_samples(walker, info, levels, frame, rect, |component, dst| {
            predict::write(&lists, mv.bcw_idx, rect, component, self.weights, dst)
        })
    }

    fn reconstruct_samples(
        &self,
        walker: &CtuWalker<'_, '_>,
        info: &LeafCuInfo,
        levels: &LeafCuResidual,
        frame: &mut PictureBuffer,
        rect: Rect,
        predict: impl Fn(u32, &mut PicturePlane) -> Result<()>,
    ) -> Result<()> {
        if info.mts_idx != 0 || info.lfnst_idx != 0 {
            return Err(DecodeError::Unsupported(
                "RPR transform partition or kernel",
            ));
        }
        let (sw, sh) = self.chroma.units();
        let residual = Residual {
            walker,
            info,
            levels,
            joint_sign: self.joint_sign,
            chroma_qps: &self.chroma_qps,
            scaling: self.scaling,
        };
        let planes = if self.chroma == VvcChromaFormat::Monochrome {
            1
        } else {
            3
        };
        let units = residual.units(rect)?;
        for c in 0..planes {
            let (dst, luma) = match c {
                0 => (&mut frame.luma, None),
                1 => (&mut frame.cb, Some(&frame.luma)),
                _ => (&mut frame.cr, Some(&frame.luma)),
            };
            predict(c, dst)?;
            let chroma = luma.is_some();
            let [sx, sy] = if chroma { [sw, sh] } else { [1; 2] };
            let max = (1i64 << dst.bit_depth) - 1;
            for unit in units.clone() {
                let rect = unit.rect;
                let (w, h) = ((rect.width / sx) as usize, (rect.height / sy) as usize);
                let res = residual.plane(&unit, c, w, h)?;
                if res.is_none() && (chroma || self.lmcs.is_none()) {
                    continue;
                }
                let chroma_scale = if let Some(luma) = luma {
                    self.chroma_scale(rect, luma, w * h)?
                } else {
                    None
                };
                for i in 0..h {
                    let dst_row =
                        ((rect.y / sy) as usize + i) * dst.stride + (rect.x / sx) as usize;
                    for j in 0..w {
                        let k = i * w + j;
                        let p = dst.samples[dst_row + j];
                        let r = res.as_ref().map_or(0, |v| i64::from(v[k]));
                        let sample = if let Some((map, scale)) = chroma_scale {
                            i64::from(map.scale_chroma_residual_sample(i64::from(p), r, scale))
                        } else if let Some(mapping) = self.lmcs.as_ref().filter(|_| !chroma) {
                            mapping.map.forward_map_luma_sample(p as u32) + r
                        } else {
                            i64::from(p) + r
                        };
                        dst.samples[dst_row + j] = sample.clamp(0, max) as u16;
                    }
                }
            }
        }
        Ok(())
    }
}
