use oxideav_h266::{
    coding_tree::TreeType,
    ctu::{CtuCu, CtuIter, CtuWalker},
    inter::{
        ExplicitWpTables, MotionField, MotionVector, MvField, set_chroma_subsampling,
        set_ref_subpic_clip,
    },
    leaf_cu::{CuPredMode, IspSplitType, LeafCuInfo, LeafCuResidual},
    reconstruct::{PictureBuffer, chroma_subsampling},
    sao::{SaoConfig, SaoPicture, apply_sao_clipped},
    slice_header::SliceType,
};

use super::{
    BlockMap, BlockMapError, Builder, CELL, CodingUnit, InterMotion, Mode, Rect, Result,
    Translation, UniFormat,
    edges::{SubblockEdges, TileEdges},
};
use crate::{
    access::CodedPicture,
    decode::{
        CHROMA_EDGE, DecodeError, MAX_LUMA_SAMPLES, RowSyntax, backend, check_rows, chroma_bdpcm,
        deblocking, large_intra_tree, may_need_chroma_proof,
        recovery::{Rows, decode_ctu},
        requires_inter_mts_check,
        rpr::{ColumnScale, Projection, Sampler, TransformUnit, max_tb_size},
        slice_alf, slice_lmcs, slice_sao, walker_sequence,
    },
    output::{VvcReferenceSource, VvcSliceReferences},
};

// §§7.3.11.9 and 8.4.5.1 (245)–(250). For MaxTbSizeY 32 the
// native intra entry checks against 64. For 64 it recurses without
// marking prior transform blocks available until the entire CU returns.
// Feed the public entry one TB at a time in syntax order. The original
// CU stays intact for motion, edge validation and block evidence.
fn intra_tiles(
    walker: &mut CtuWalker<'_, '_>,
    cu: &CtuCu,
    info: &LeafCuInfo,
    residual: &LeafCuResidual,
    frame: &mut PictureBuffer,
    mut deblocking: Option<&mut ChromaDeblocking>,
    mut scale: Option<&mut ColumnScale<'_>>,
) -> std::result::Result<(), DecodeError> {
    let global_dual = walker.slice_header().sh_slice_type == SliceType::I
        && walker
            .sps()
            .partition_constraints
            .qtbtt_dual_tree_intra_flag;
    if (info.tree != TreeType::SingleTree && !global_dual)
        || info.isp_split != IspSplitType::NoSplit
        || info.cu_sbt_flag
        || info.lfnst_idx != 0
        || info.mts_idx != 0
        || info.transform_skip_luma
        || info.intra_bdpcm_luma
        || info.intra_bdpcm_chroma
    {
        return Err(DecodeError::Unsupported("intra transform tree"));
    }
    let rect = Rect {
        x: cu.cu.x,
        y: cu.cu.y,
        width: cu.cu.w,
        height: cu.cu.h,
    };
    let units = TransformUnit::layout(rect, max_tb_size(walker), info, residual)?;
    let mut levels = LeafCuResidual::default();
    for (unit, tu) in units.zip(&residual.inter_tus) {
        let mut local = *cu;
        local.cu.x = unit.rect.x;
        local.cu.y = unit.rect.y;
        local.cu.w = unit.rect.width;
        local.cu.h = unit.rect.height;
        let dispatch = LeafCuInfo {
            x0: local.cu.x,
            y0: local.cu.y,
            cb_width: local.cu.w,
            cb_height: local.cu.h,
            tu_y_coded_flag: tu.tu_y_coded,
            tu_cb_coded_flag: tu.tu_cb_coded,
            tu_cr_coded_flag: tu.tu_cr_coded,
            tu_joint_cbcr_residual_flag: tu.joint_cbcr,
            tu_c_res_mode: tu.tu_c_res_mode,
            transform_skip_luma: tu.transform_skip_luma,
            transform_skip_cb: tu.transform_skip_cb,
            transform_skip_cr: tu.transform_skip_cr,
            ..*info
        };
        levels.luma_levels.clone_from(&tu.luma_levels);
        levels.cb_levels.clone_from(&tu.cb_levels);
        levels.cr_levels.clone_from(&tu.cr_levels);
        // The filter sees a separate luma rectangle per dispatch, even
        // when another CU in this picture uses chroma BDPCM.
        if let Some(filter) = &mut deblocking {
            filter.record(dispatch.tree, dispatch.intra_bdpcm_chroma)?;
        }
        if let Some(scale) = &mut scale {
            scale.bind(walker, &dispatch)?;
        }
        walker
            .reconstruct_leaf_cu(&local, &dispatch, &levels, frame)
            .map_err(backend)?;
    }
    Ok(())
}

/// The backend's native tile, ALF and global dual-tree dispatchers are private.
/// Never skip syntax or decode a slice a second time to recover it.
fn check_traversal<T>(
    walker: &CtuWalker<'_, '_>,
    au: &CodedPicture<'_, T>,
    local: bool,
    rows: RowSyntax,
) -> Result<()> {
    let config = au.config();
    walker_sequence(config).map_err(BlockMapError::Unsupported)?;
    let layout = walker.layout();
    let sh = walker.slice_header();
    if !local && (au.slices().len() != 1 || config.picture().tile_count() != 1) {
        return Err(BlockMapError::Unsupported("tile or slice partitions"));
    }
    if sh.sh_alf_enabled_flag && !rows.reads_alf() {
        return Err(BlockMapError::Unsupported("ALF CTU syntax"));
    }
    if !local {
        check_rows(
            au,
            sh.sh_sao_luma_used_flag || sh.sh_sao_chroma_used_flag,
            rows,
        )
        .map_err(|err| match err {
            DecodeError::Limit => BlockMapError::BudgetExceeded,
            DecodeError::Unsupported(reason) => BlockMapError::Unsupported(reason),
            _ => BlockMapError::Inconsistent,
        })?;
    }
    if sh.sh_slice_type == SliceType::I
        && rows != RowSyntax::Subsets
        && walker
            .sps()
            .partition_constraints
            .qtbtt_dual_tree_intra_flag
    {
        return Err(BlockMapError::Unsupported("global dual-tree intra coding"));
    }

    let sps = &config.sequence().prefix;
    let pps = config.picture();
    let slice_qp = 26
        + pps.pps_init_qp_minus26
        + au.slices()[0]
            .controls
            .sh_qp_delta
            .or(au.picture_header().ph_qp_delta)
            .ok_or(BlockMapError::Inconsistent)?;
    if layout.ctb_size_y != 1 << (5 + sps.sps_log2_ctu_size_minus5)
        || walker.sps().sps_entropy_coding_sync_enabled_flag
            != sps
                .sample_format
                .is_some_and(|f| f.sps_entropy_coding_sync_enabled_flag)
        || walker.slice_qp_y().0 != slice_qp
    {
        return Err(BlockMapError::Inconsistent);
    }
    Ok(())
}

/// The pinned OxideAV decoder matches luma rectangles against separate chroma
/// records with a linear search. Bound the extra work from component
/// dispatch to four probes per sample of a maximum-size picture.
#[derive(Default)]
struct ChromaDeblocking {
    luma: u64,
    separate: u64,
}

impl ChromaDeblocking {
    const MAX_PROBES: u64 = 4 * MAX_LUMA_SAMPLES;

    fn record(&mut self, tree: TreeType, bdpcm: bool) -> std::result::Result<bool, DecodeError> {
        let split = bdpcm && tree == TreeType::SingleTree;
        self.luma += u64::from(tree != TreeType::DualTreeChroma);
        self.separate += u64::from(split);
        if self.luma.saturating_mul(self.separate) > Self::MAX_PROBES {
            return Err(DecodeError::Limit);
        }
        Ok(split)
    }

    fn reconstruct(
        &mut self,
        walker: &mut CtuWalker<'_, '_>,
        cu: &CtuCu,
        info: &LeafCuInfo,
        residual: &LeafCuResidual,
        frame: &mut PictureBuffer,
    ) -> std::result::Result<(), DecodeError> {
        if !self.record(info.tree, info.intra_bdpcm_chroma)? {
            return walker
                .reconstruct_leaf_cu(cu, info, residual, frame)
                .map_err(backend);
        }
        // §§8.8.3.1 and 8.8.3.5 exclude edges with chroma BDPCM on
        // both sides. The combined reconstruction path drops this flag
        // from its deblocking record. Dispatch the planes separately
        // with the original QP and residual. Each plane is reconstructed
        // once. The sole syntax record remains a single-tree CU.
        if info.pred_mode != CuPredMode::Intra {
            return Err(DecodeError::InconsistentPicture);
        }
        for tree in [TreeType::DualTreeLuma, TreeType::DualTreeChroma] {
            let component = LeafCuInfo { tree, ..*info };
            walker
                .reconstruct_leaf_cu(cu, &component, residual, frame)
                .map_err(backend)?;
        }
        Ok(())
    }
}

/// §6.4.4 limits every prior row to the current CTU column under WPP.
/// The public leaf entry skips the backend's CTU prologue. Restrict
/// sample availability through its visible plane widths, retaining the
/// full strides and storage. The backend then performs §8.4.5.2.8–9
/// substitution before filtering, and §8.4.5.2.14 counts only real
/// neighbours for CCLM. Inter prediction and loop filters see full width.
struct IntraColumn<'a> {
    frame: &'a mut PictureBuffer,
    widths: [usize; 3],
}

impl<'a> IntraColumn<'a> {
    fn clip(
        frame: &'a mut PictureBuffer,
        right: u32,
        sub_width: usize,
    ) -> std::result::Result<Self, DecodeError> {
        let right = right as usize;
        let widths = [frame.luma.width, frame.cb.width, frame.cr.width];
        // Use the allocation geometry of the native planes, including
        // the placeholder chroma planes of a monochrome buffer.
        if right == 0
            || !right.is_multiple_of(sub_width)
            || right >= widths[0]
            || widths[1..] != [widths[0] / sub_width; 2]
        {
            return Err(DecodeError::InconsistentPicture);
        }
        [frame.luma.width, frame.cb.width, frame.cr.width] =
            [right, right / sub_width, right / sub_width];
        Ok(Self { frame, widths })
    }
}

impl Drop for IntraColumn<'_> {
    fn drop(&mut self) {
        [
            self.frame.luma.width,
            self.frame.cb.width,
            self.frame.cr.width,
        ] = self.widths;
    }
}

/// One pass only. Any collection failure drops the complete observation
/// while the walker still finishes every CU, slice and loop filter.
pub(in crate::decode) struct Capture {
    map: Result<Builder>,
    dmvr: bool,
    bdof: bool,
    deblocking: Option<ChromaDeblocking>,
    inter_mts: bool,
    large_intra: bool,
    edges: Option<TileEdges>,
    subblocks: SubblockEdges,
    deferred_sao: Option<SaoPicture>,
}

impl Capture {
    pub(in crate::decode) fn new<T>(
        walker: &CtuWalker<'_, '_>,
        au: &CodedPicture<'_, T>,
        crop: Rect,
        budget: Option<usize>,
        filters: Option<deblocking::FilterPlan>,
        rows: RowSyntax,
        resampling: bool,
    ) -> std::result::Result<Self, DecodeError> {
        let local = filters.is_some();
        let traversal = check_traversal(walker, au, local, rows);
        let inter_mts = requires_inter_mts_check(au);
        if (inter_mts || resampling || rows == RowSyntax::Subsets) && traversal.is_err() {
            return Err(DecodeError::InconsistentPicture);
        }
        let deblocking = (traversal.is_ok()
            && chroma_bdpcm(au.config())
            && !walker.pps().pps_deblocking_filter_disabled_flag
            && !walker.slice_header().sh_deblocking_filter_disabled_flag)
            .then(ChromaDeblocking::default);
        let layout = walker.layout();
        let large_intra = traversal.is_ok()
            && (rows == RowSyntax::Subsets
                || (au.slices().len() == 1 && au.config().picture().tile_count() == 1))
            && large_intra_tree(au.config())
            && !(walker.slice_header().sh_slice_type == SliceType::I
                && walker
                    .sps()
                    .partition_constraints
                    .qtbtt_dual_tree_intra_flag);
        let map = match budget {
            None => Err(BlockMapError::Disabled),
            Some(0) => Err(BlockMapError::BudgetExceeded),
            Some(budget) => traversal.and_then(|()| {
                let (width, height) = au.config().reference_geometry().coded_size();
                let mut builder = Builder::new(width, height, layout.ctb_size_y, crop, budget)?;
                // Filters can cross slice boundaries. Require the effective
                // settings of every slice, including inherited PH/PPS values.
                let config = au.config();
                if config.is_independent_layer()
                    && config.sequence().subpictures.is_none()
                    && !config.picture().pps_ref_wraparound_enabled_flag
                    && au
                        .slices()
                        .iter()
                        .all(|sh| !slice_lmcs(au, sh) && !slice_sao(au, sh) && !slice_alf(au, sh))
                {
                    // Use the active SPS. The backend also gives its
                    // monochrome placeholder planes a 2x2 footprint.
                    builder.uni_format =
                        u8::try_from(walker.sps().bit_depth_y())
                            .ok()
                            .map(|depth| UniFormat {
                                depth,
                                chroma: config.sequence().prefix.sps_chroma_format_idc,
                                deblock_tb: au
                                    .slices()
                                    .iter()
                                    .any(|sh| deblocking::enabled(au, sh))
                                    .then(|| max_tb_size(walker) as u8),
                            });
                }
                Ok(builder)
            }),
        };
        let crossing = local && !deblocking::independent(au);
        let defer_sao = crossing || filters.is_some_and(|plan| plan.local_aps(au));
        Ok(Self {
            map,
            dmvr: walker.sps().tool_flags.dmvr_enabled_flag
                && au.picture_header().ph_dmvr_disabled_flag != Some(true),
            bdof: walker.sps().tool_flags.bdof_enabled_flag
                && au.picture_header().ph_bdof_disabled_flag != Some(true),
            deblocking,
            inter_mts,
            large_intra,
            deferred_sao: (defer_sao && au.slices().iter().any(|s| slice_sao(au, s))).then(|| {
                SaoPicture::empty(layout.pic_width_in_ctbs_y, layout.pic_height_in_ctbs_y)
            }),
            edges: (crossing && au.slices().iter().any(|s| deblocking::enabled(au, s)))
                .then(|| TileEdges::new(layout.pic_width_luma, layout.pic_height_luma)),
            subblocks: SubblockEdges::new(au, resampling && !local),
        })
    }

    pub(in crate::decode) fn walks_cus(&self, resampling: bool) -> bool {
        self.inter_mts
            || self.large_intra
            || self.deblocking.is_some()
            || self.map.is_ok()
            || resampling
    }

    // The native slice dispatcher has no public leaf callback. When
    // it was used, exclude safe cases on the actual reconstructed
    // planes before considering the DPH fallback.
    pub(in crate::decode) fn needs_chroma_proof<T>(
        &self,
        walker: &CtuWalker<'_, '_>,
        au: &CodedPicture<'_, T>,
        frame: &PictureBuffer,
    ) -> std::result::Result<bool, DecodeError> {
        if self.deblocking.is_some() || !may_need_chroma_proof(au) {
            return Ok(false);
        }
        // §8.8.3.6.10 eqs. 1411–1423. Strong taps sum to eight;
        // the weak delta is zero. Clipping around a constant sample
        // cannot change it for any QP or tC. Check both complete
        // planes before the first vertical edge, SAO and ALF.
        if [&frame.cb, &frame.cr]
            .iter()
            .all(|p| p.samples.windows(2).all(|w| w[0] == w[1]))
        {
            return Ok(false);
        }
        let fmt = au.config().sequence().prefix.sps_chroma_format_idc;
        let (width, height) = au.config().reference_geometry().coded_size();
        suspect_chroma_edge(walker.motion_field(), width, height, fmt.units())
    }

    pub(in crate::decode) fn decode_slice<'a, R: Copy>(
        &mut self,
        walker: &mut CtuWalker<'a, 'a>,
        mut rows: Option<Rows<'a, '_>>,
        frame: &mut PictureBuffer,
        (references, weights, poc): (&VvcSliceReferences<R>, Option<&ExplicitWpTables>, i32),
        mut sampler: Option<&mut Sampler<'_>>,
        placement: Option<(usize, Rect)>,
    ) -> std::result::Result<u64, DecodeError> {
        if placement.is_none() && rows.is_none() && !self.walks_cus(sampler.is_some()) {
            walker.decode_picture_into(frame).map_err(backend)?;
            walker.finish_slice().map_err(backend)?;
            return Ok(walker.arith_bits_consumed());
        }

        // Rows owns the CABAC stream, including any WPP subsets.
        // Restore the backend's per-thread sampling state even after a different
        // format or subpicture was decoded on this worker.
        set_ref_subpic_clip(None);
        let (sw, sh) = chroma_subsampling(u32::from(walker.sps().sps_chroma_format_idc));
        set_chroma_subsampling(sw as u32, sh as u32);
        let full = *walker.layout();
        let layout = rows.as_ref().map_or(full, |r| r.layout);
        let prediction_start = rows.as_ref().map(|_| walker.arith_bits_consumed());
        for ctu in CtuIter::raster(&layout) {
            let (mut cus, mut infos, residuals) = if let Some(rows) = &mut rows {
                if ctu.x_ctb == 0 && ctu.y_ctb != 0 {
                    rows.restart_prediction(walker)?;
                }
                rows.decode(&ctu)?
            } else {
                decode_ctu(walker, &ctu)?
            };
            if cus.len() != infos.len() || cus.len() != residuals.len() {
                return Err(DecodeError::InconsistentPicture);
            }
            let wpp_edge = ctu.y_ctb != 0
                && ctu.x_ctb + 1 < layout.pic_width_in_ctbs_y
                && walker.sps().sps_entropy_coding_sync_enabled_flag;
            for ((cu, info), residual) in cus.iter_mut().zip(&mut infos).zip(&residuals) {
                if let Some((_, rect)) = placement {
                    if cu.ctu_addr_rs != ctu.ctu_addr_rs
                        || (cu.cu.x, cu.cu.y) != (info.x0, info.y0)
                        || (cu.cu.w, cu.cu.h) != (info.cb_width, info.cb_height)
                        || cu.cu.x + cu.cu.w > rect.width
                        || cu.cu.y + cu.cu.h > rect.height
                    {
                        return Err(DecodeError::InconsistentPicture);
                    }
                    // All transform subpart offsets, motion differences
                    // and levels remain relative to their original CU.
                    cu.ctu_addr_rs = (rect.y / full.ctb_size_y + ctu.y_ctb)
                        * full.pic_width_in_ctbs_y
                        + rect.x / full.ctb_size_y
                        + ctu.x_ctb;
                    cu.cu.x += rect.x;
                    cu.cu.y += rect.y;
                    info.x0 = cu.cu.x;
                    info.y0 = cu.cu.y;
                }
                if let Some(edges) = &mut self.edges {
                    let (_, tile) = placement.ok_or(DecodeError::InconsistentPicture)?;
                    let sampler = sampler.as_deref().ok_or(DecodeError::InconsistentPicture)?;
                    edges.check_leaf(tile, info, residual, walker, sampler)?;
                }
                if self.inter_mts && has_inter_mts_idx(info, &residual.luma_levels)? {
                    return Err(DecodeError::Unsupported("explicit inter MTS syntax"));
                }
                let projected = if let Some(s) = sampler.as_deref() {
                    self.subblocks.record(walker, info, residual, s)?;
                    if walker.slice_header().sh_slice_type == SliceType::I {
                        None
                    } else if wpp_edge {
                        let poc = rows.as_ref().ok_or(DecodeError::InconsistentPicture)?.poc;
                        let corrected = s.wavefront_input(walker, info, references, poc)?;
                        // §§8.5.1 and 8.5.6.1. Projecting a merge candidate
                        // as explicit motion can change native refinement.
                        if let Some((_, mv)) = &corrected
                            && mv.pred_flag_l0
                            && mv.pred_flag_l1
                            && (self.bdof || self.dmvr)
                            && !references
                                .lists
                                .iter()
                                .flatten()
                                .any(|r| r.active && r.scale.is_some_and(|s| s.constraints_active))
                        {
                            return Err(DecodeError::Unsupported("WPP bidirectional refinement"));
                        }
                        corrected.map(Projection::translation)
                    } else {
                        s.inter_input(walker, info, references)?
                    }
                } else {
                    None
                };
                let mut scale = rows.as_mut().and_then(|r| r.column_scale.as_mut());
                if let Some(scale) = &mut scale {
                    scale.record(info, &frame.luma)?;
                }
                let mut reconstruct = |dispatch: &LeafCuInfo, frame: &mut PictureBuffer| {
                    if dispatch.pred_mode == CuPredMode::Intra
                        && !residual.inter_tus.is_empty()
                        && (max_tb_size(walker) == 32 || self.large_intra)
                    {
                        intra_tiles(
                            walker,
                            cu,
                            dispatch,
                            residual,
                            frame,
                            self.deblocking.as_mut(),
                            scale.as_deref_mut(),
                        )
                    } else if let Some(deblocking) = &mut self.deblocking {
                        deblocking.reconstruct(walker, cu, dispatch, residual, frame)
                    } else {
                        if let Some(scale) = &mut scale {
                            scale.bind(walker, dispatch)?;
                        }
                        walker
                            .reconstruct_leaf_cu(cu, dispatch, residual, frame)
                            .map_err(backend)
                    }
                };
                let expected = match projected {
                    Some(Projection::Split(split)) => {
                        // Recovery has bound the PH/PPS overrides to the SH.
                        if !walker.slice_header().sh_deblocking_filter_disabled_flag {
                            self.subblocks.select()?;
                        }
                        Some(split.reconstruct(walker, cu, info, references, frame)?)
                    }
                    Some(Projection::Leaf(view, expected)) => {
                        reconstruct(&view, frame)?;
                        Some(expected)
                    }
                    None => {
                        if wpp_edge && info.pred_mode == CuPredMode::Intra {
                            let right = placement.map_or(0, |(_, tile)| tile.x)
                                + (ctu.x_ctb + 1) * layout.ctb_size_y;
                            let view = IntraColumn::clip(frame, right, sw)?;
                            reconstruct(info, view.frame)?;
                        } else {
                            reconstruct(info, frame)?;
                        }
                        None
                    }
                };
                if let Some(sampler) = sampler.as_deref_mut() {
                    sampler.reconstruct(walker, info, residual, frame, references, expected)?;
                }
                if info.tree != TreeType::DualTreeChroma
                    && let Ok(builder) = &mut self.map
                {
                    let recorded = leaf(walker, cu, info, references).and_then(|mut unit| {
                        if let Some((index, _)) = placement {
                            unit.slice_index = index;
                        } else if unit.ctu_address != ctu.ctu_addr_rs {
                            return Err(BlockMapError::Inconsistent);
                        }
                        if builder.uni_format.is_some()
                            && !info.cu_sbt_flag
                            && (unit.skip || uncoded_amvp(info, residual))
                        {
                            unit.uni_planes = builder.eligible_planes(
                                &unit,
                                references,
                                weights,
                                info.tree == TreeType::SingleTree,
                                walker.motion_field(),
                                super::uni::Refinements {
                                    poc,
                                    dmvr: self.dmvr && !info.inter.merge_data.mmvd_merge_flag,
                                    bdof: self.bdof,
                                    sym_mvd: !unit.merge && info.inter.non_merge.sym_mvd_flag,
                                },
                            )?;
                        }
                        builder.record(unit, walker.motion_field(), references)
                    });
                    if let Err(error) = recorded {
                        self.map = Err(error);
                    }
                }
            }
            if prediction_start.is_some_and(|bits| walker.arith_bits_consumed() != bits) {
                return Err(DecodeError::InconsistentPicture);
            }
        }
        let consumed = self.finish_slice(walker, rows.as_mut(), references, placement)?;
        self.subblocks
            .filter(walker, frame, sampler.as_deref(), references)?;
        Ok(consumed)
    }

    fn finish_slice<'a, R: Copy>(
        &mut self,
        walker: &mut CtuWalker<'a, 'a>,
        rows: Option<&mut Rows<'a, '_>>,
        references: &VvcSliceReferences<R>,
        placement: Option<(usize, Rect)>,
    ) -> std::result::Result<u64, DecodeError> {
        let Some(rows) = rows else {
            walker.finish_slice().map_err(backend)?;
            return Ok(walker.arith_bits_consumed());
        };
        let full = *walker.layout();
        let layout = rows.layout;
        // §9.3.4.3.5. A tile and the final slice both use the same
        // terminating bin of one. Only the syntax walker consumes it.
        let (consumed, source) = rows.finish(walker)?;
        if let Some(edges) = &mut self.edges {
            let (_, tile) = placement.ok_or(DecodeError::InconsistentPicture)?;
            edges.finish_tile(tile, walker.motion_field(), references)?;
        }
        if let Some((_, rect)) = placement
            && (walker.slice_header().sh_sao_luma_used_flag
                || walker.slice_header().sh_sao_chroma_used_flag)
        {
            // §8.8.4.2. EO needs pre-SAO, deblocked samples. For a
            // crossing edge or a deferred inverse-map/filter chain,
            // accumulate CTU parameters at picture coordinates.
            let mut local = None;
            let full_sao = self.deferred_sao.as_mut().unwrap_or_else(|| {
                local.insert(SaoPicture::empty(
                    full.pic_width_in_ctbs_y,
                    full.pic_height_in_ctbs_y,
                ))
            });
            for y in 0..layout.pic_height_in_ctbs_y {
                for x in 0..layout.pic_width_in_ctbs_y {
                    full_sao.set(
                        rect.x / full.ctb_size_y + x,
                        rect.y / full.ctb_size_y + y,
                        source.get(x, y),
                    );
                }
            }
            if let Some(local) = local {
                walker.set_sao_picture(local).map_err(backend)?;
            } else if !walker.sao_picture().is_all_not_applied() {
                return Err(DecodeError::InconsistentPicture);
            }
        }
        if placement.is_none() && !source.is_all_not_applied() {
            walker.set_sao_picture(source.clone()).map_err(backend)?;
        }
        Ok(consumed)
    }

    pub(in crate::decode) fn start_columns<S>(
        &mut self,
        limits: deblocking::ColumnLimits,
        au: &CodedPicture<'_, S>,
    ) -> std::result::Result<(), DecodeError> {
        let isolated = deblocking::independent(au);
        if isolated {
            if self.edges.is_some() || !matches!(limits, deblocking::ColumnLimits::Intra { .. }) {
                return Err(DecodeError::InconsistentPicture);
            }
            let (width, height) = au.config().reference_geometry().coded_size();
            self.edges = Some(TileEdges::new(width, height));
        }
        self.edges
            .as_mut()
            .ok_or(DecodeError::InconsistentPicture)?
            .start_columns(limits, isolated);
        Ok(())
    }

    pub(in crate::decode) fn filter_region(
        &mut self,
        walker: &CtuWalker<'_, '_>,
        rect: Rect,
        scratch: &mut PictureBuffer,
        frame: &mut PictureBuffer,
        plan: deblocking::FilterPlan,
    ) -> std::result::Result<(), DecodeError> {
        match (&mut self.edges, plan) {
            (Some(edges), deblocking::FilterPlan::Columns(_)) => {
                edges.filter_column(walker, rect, scratch, frame)
            }
            (Some(edges), deblocking::FilterPlan::Strips) => {
                edges.filter_strip(walker, rect, frame)
            }
            (None, deblocking::FilterPlan::Strips) => Ok(()),
            _ => Err(DecodeError::InconsistentPicture),
        }
    }

    // A split grid has already used the original picture edges. Crossing
    // tiles defer filtering to the column window or the picture pass.
    // Neither case can also run the walker's native filter chain.
    pub(in crate::decode) fn deferred_deblocking(&self) -> bool {
        self.edges.as_ref().is_some_and(TileEdges::deferred) || self.subblocks.applied()
    }

    pub(in crate::decode) fn deferred_sao(&self) -> bool {
        self.deferred_sao.is_some()
    }

    // A missing block map is nonfatal. In contrast, even a caller that
    // disabled collection must complete all required in-loop filters.
    pub(in crate::decode) fn finish(
        self,
        walker: &CtuWalker<'_, '_>,
        frame: &mut PictureBuffer,
        bounds: Option<(&[u32], &[u32])>,
    ) -> std::result::Result<Result<BlockMap>, DecodeError> {
        if let Some(edges) = self.edges {
            edges.filter(walker, frame)?;
        }
        let sao = self
            .deferred_sao
            .as_ref()
            .or_else(|| self.subblocks.applied().then(|| walker.sao_picture()));
        if let Some(sao) = sao {
            let sh = walker.slice_header();
            apply_sao_clipped(
                frame,
                sao,
                &SaoConfig {
                    // A disabled strip contributes NotApplied CTUs. The
                    // last SH alone cannot suppress an earlier strip.
                    luma_used: self.deferred_sao.is_some() || sh.sh_sao_luma_used_flag,
                    chroma_used: self.deferred_sao.is_some() || sh.sh_sao_chroma_used_flag,
                    bit_depth: walker.sps().bit_depth_y(),
                    ctb_log2_size_y: walker.layout().ctb_log2_size_y,
                    chroma_format_idc: u32::from(walker.sps().sps_chroma_format_idc),
                },
                bounds,
            );
        }
        Ok(self.map.and_then(Builder::finish))
    }

    // The CTU walk has applied §8.7.1 (1120), including QG inheritance
    // and wrapping. Its effective delta is relative to SliceQpY, not the
    // signed value originally signalled in transform_unit().
    pub(in crate::decode) fn quantizers(
        walker: &CtuWalker<'_, '_>,
        info: &LeafCuInfo,
    ) -> Result<(i32, i32)> {
        let slice_qp = walker.slice_qp_y().0;
        let qp = slice_qp
            .checked_add(info.cu_qp_delta_val)
            .ok_or(BlockMapError::Inconsistent)?;
        let range = -6 * (walker.sps().sps_bitdepth_minus8 as i32)..=63;
        if !range.contains(&slice_qp) || !range.contains(&qp) {
            return Err(BlockMapError::Inconsistent);
        }
        Ok((slice_qp, qp))
    }

    // Read after reconstruction so merge and AMVP indices have been resolved.
    // Neither sample prediction nor block evidence can use a representative
    // vector when a 4×4 cell differs from the rest of the CU.
    pub(in crate::decode) fn uniform_motion(field: &MotionField, rect: Rect) -> Result<MvField> {
        let first = field.get_at_luma(rect.x as i32, rect.y as i32);
        if !first.available || !first.mode_inter || !(first.pred_flag_l0 || first.pred_flag_l1) {
            return Err(BlockMapError::Inconsistent);
        }
        for dy in (0..rect.height).step_by(CELL as usize) {
            for dx in (0..rect.width).step_by(CELL as usize) {
                if field.get_at_luma((rect.x + dx) as i32, (rect.y + dy) as i32) != first {
                    return Err(BlockMapError::Inconsistent);
                }
            }
        }
        Ok(first)
    }
}

// §§8.8.3.1, 8.8.3.5. In the backend, only Inter and IBC write motion
// cells. The missing BDPCM flag belongs to a single-tree Intra CU,
// hence at least one side has no motion record. The other side must
// not be Inter. An IBC luma block can share an independently coded
// Intra chroma block in a local dual tree (§7.3.11.4). Residual
// presence is irrelevant. Read the full 4×4 grid; the spatial access
// method still enforces the final CTU's tile and WPP boundaries.
fn suspect_chroma_edge(
    motion: &MotionField,
    width: u32,
    height: u32,
    (sx, sy): (u32, u32),
) -> std::result::Result<bool, DecodeError> {
    let w = motion.blocks_w as usize;
    let h = motion.blocks_h as usize;
    if w == 0
        || motion.blocks_w != width.div_ceil(CELL)
        || motion.blocks_h != height.div_ceil(CELL)
        || w.checked_mul(h) != Some(motion.field.len())
    {
        return Err(DecodeError::InconsistentPicture);
    }
    let x_step = (CHROMA_EDGE * sx / CELL) as usize;
    let y_step = (CHROMA_EDGE * sy / CELL) as usize;
    let suspect = |p: &MvField, q: &MvField| {
        // §7.4.12.4 sets ModeTypeCondition to zero for 4:4:4.
        // No local dual tree can hide Intra chroma under IBC there.
        (!p.available && !q.available)
            || (sx > 1 && p.available != q.available && !p.mode_inter && !q.mode_inter)
    };
    for (y, row) in motion.field.chunks_exact(w).enumerate() {
        if (x_step..w)
            .step_by(x_step)
            .any(|x| suspect(&row[x - 1], &row[x]))
        {
            return Ok(true);
        }
        if y != 0 && y.is_multiple_of(y_step) {
            let above = &motion.field[(y - 1) * w..y * w];
            if above.iter().zip(row).any(|(p, q)| suspect(p, q)) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

// The backend returns after the inter chroma residual, without
// consuming mts_idx. Check the first such CU before using it or any
// later syntax. Both a zero and a nonzero index consume CABAC bins.
fn has_inter_mts_idx(info: &LeafCuInfo, levels: &[i32]) -> std::result::Result<bool, DecodeError> {
    if info.pred_mode != CuPredMode::Inter
        || info.tree == TreeType::DualTreeChroma
        || !info.tu_y_coded_flag
        || info.lfnst_idx != 0
        || info.transform_skip_luma
        || info.cb_width.max(info.cb_height) > 32
        || info.isp_split != IspSplitType::NoSplit
        || info.cu_sbt_flag
    {
        return Ok(false);
    }
    let w = info.cb_width as usize;
    if w < 4 || info.cb_height < 4 || levels.len() != w * info.cb_height as usize {
        return Err(DecodeError::InconsistentPicture);
    }
    // §§7.3.11.5 and 7.3.11.11. Luma coefficient groups in these
    // unsplit TBs are 4x4. MtsZeroOutSigCoeffFlag excludes any group
    // outside the top-left 4x4 groups, MtsDcOnly excludes DC alone.
    let mut ac = false;
    for (i, &level) in levels.iter().enumerate().skip(1) {
        if level != 0 {
            if i % w >= 16 || i / w >= 16 {
                return Ok(false);
            }
            ac = true;
        }
    }
    Ok(ac)
}

// H.266 V4 §§7.3.11.5, 7.3.11.10 and 7.4.12.10. For non-merge
// inter, the walker reads cu_coded_flag. If set, an oversized CU
// records every TU, SBT sets its own flag, and a single ordinary TU
// must have a chroma CBF or an inferred luma CBF. Empty coefficient
// arrays alone cannot prove absence of the transform tree.
fn uncoded_amvp(info: &LeafCuInfo, residual: &LeafCuResidual) -> bool {
    info.pred_mode == CuPredMode::Inter
        && info.tree == TreeType::SingleTree
        && !info.inter.cu_skip_flag
        && !info.inter.general_merge_flag
        && !info.inter.non_merge.inter_affine_flag
        && info.isp_split == IspSplitType::NoSplit
        && !info.cu_sbt_flag
        && !info.tu_y_coded_flag
        && !info.tu_cb_coded_flag
        && !info.tu_cr_coded_flag
        && !info.tu_joint_cbcr_residual_flag
        && info.tu_c_res_mode == 0
        && !info.transform_skip_luma
        && !info.transform_skip_cb
        && !info.transform_skip_cr
        && info.lfnst_idx == 0
        && info.mts_idx == 0
        && residual.inter_tus.is_empty()
        && residual.luma_subparts.is_empty()
        && residual.luma_levels.is_empty()
        && residual.cb_levels.is_empty()
        && residual.cr_levels.is_empty()
        && residual.palette.is_none()
}

fn leaf<R: Copy>(
    walker: &CtuWalker<'_, '_>,
    ctu_cu: &CtuCu,
    info: &LeafCuInfo,
    references: &VvcSliceReferences<R>,
) -> Result<CodingUnit> {
    let cu = ctu_cu.cu;
    if (cu.x, cu.y, cu.w, cu.h) != (info.x0, info.y0, info.cb_width, info.cb_height) {
        return Err(BlockMapError::Inconsistent);
    }
    let rect = Rect {
        x: cu.x,
        y: cu.y,
        width: cu.w,
        height: cu.h,
    };
    let mode = match info.pred_mode {
        CuPredMode::Intra => Mode::Intra,
        CuPredMode::Inter => Mode::Inter,
        CuPredMode::Ibc => Mode::Ibc,
        CuPredMode::Plt => Mode::Palette,
    };
    let intra_mode = if mode == Mode::Intra && !info.intra_mip_flag {
        if info.intra_pred_mode_y > 66 {
            return Err(BlockMapError::Inconsistent);
        }
        Some(info.intra_pred_mode_y as u8)
    } else {
        None
    };
    let (slice_qp, qp) = Capture::quantizers(walker, info)?;
    let (motion, hpel_if_idx) = motion(walker.motion_field(), rect, info, references)?;
    Ok(CodingUnit {
        rect,
        ctu_address: ctu_cu.ctu_addr_rs,
        slice_index: 0,
        mode,
        skip: info.inter.cu_skip_flag,
        merge: info.inter.general_merge_flag,
        qp_y: qp as i8,
        slice_qp_y: slice_qp as i8,
        intra_mode,
        qt_depth: u8::try_from(cu.cqt_depth).map_err(|_| BlockMapError::Inconsistent)?,
        mtt_depth: u8::try_from(cu.mtt_depth).map_err(|_| BlockMapError::Inconsistent)?,
        motion,
        hpel_if_idx,
        uni_planes: super::uni::Eligible::None,
    })
}

fn motion<R: Copy>(
    field: &MotionField,
    rect: Rect,
    info: &LeafCuInfo,
    references: &VvcSliceReferences<R>,
) -> Result<(InterMotion, Option<u8>)> {
    if info.pred_mode != CuPredMode::Inter {
        return Ok((InterMotion::NotInter, None));
    }
    let inter = &info.inter;
    if inter.merge_data.gpm_flag {
        return Ok((InterMotion::Geometric, None));
    }
    if inter.merge_data.merge_subblock_flag || inter.non_merge.inter_affine_flag {
        return Ok((InterMotion::Subblock, None));
    }

    let first = Capture::uniform_motion(field, rect)?;
    Ok((
        InterMotion::Translational(translations(first, references)?),
        (!inter.merge_data.ciip_flag).then_some(first.hpel_if_idx),
    ))
}

pub(super) fn translations<R: Copy>(
    first: MvField,
    references: &VvcSliceReferences<R>,
) -> Result<[Option<Translation>; 2]> {
    let select = |list: usize, used: bool, idx: i32, mv: MotionVector| {
        if !used {
            return Ok(None);
        }
        let ref_idx = u8::try_from(idx).map_err(|_| BlockMapError::Inconsistent)?;
        let binding = references.lists[list]
            .get(usize::from(ref_idx))
            .filter(|r| r.active && r.source.poc().is_some())
            .ok_or(BlockMapError::Inconsistent)?;
        Ok(Some(Translation {
            ref_idx,
            reference: match binding.source {
                VvcReferenceSource::Picture { poc, .. } => {
                    VvcReferenceSource::Picture { id: (), poc }
                }
                VvcReferenceSource::Generated { poc } => VvcReferenceSource::Generated { poc },
                VvcReferenceSource::Missing => return Err(BlockMapError::Inconsistent),
            },
            dx_16: mv.x,
            dy_16: mv.y,
        }))
    };
    Ok([
        select(0, first.pred_flag_l0, first.ref_idx_l0, first.mv_l0)?,
        select(1, first.pred_flag_l1, first.ref_idx_l1, first.mv_l1)?,
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn intra_column_hides_only_the_next_column_and_restores_the_view_on_error() {
        let mut frame = PictureBuffer::yuv420_filled(160, 96, 0);
        frame.luma.set(127, 63, 7).unwrap();
        frame.cb.set(63, 31, 8).unwrap();
        frame.cr.set(63, 31, 9).unwrap();
        let rejected = |frame: &mut PictureBuffer| {
            let view = IntraColumn::clip(frame, 128, 2)?;
            for (plane, x, y, value) in [
                (&view.frame.luma, 127, 63, 7),
                (&view.frame.cb, 63, 31, 8),
                (&view.frame.cr, 63, 31, 9),
            ] {
                assert_eq!(plane.get(x, y), Some(value));
                assert_eq!(plane.get(x + 1, y), None);
            }
            Err::<(), _>(DecodeError::Limit)
        };
        assert!(matches!(rejected(&mut frame), Err(DecodeError::Limit)));
        for right in [0, 63, 160] {
            assert!(matches!(
                IntraColumn::clip(&mut frame, right, 2),
                Err(DecodeError::InconsistentPicture)
            ));
        }
        for plane in [&frame.luma, &frame.cb, &frame.cr] {
            assert_eq!(plane.width, plane.stride);
        }
    }

    #[test]
    fn chroma_deblocking_checks_both_sides_on_the_component_grid() {
        let inter = MvField {
            mode_inter: true,
            available: true,
            pred_flag_l0: true,
            ..MvField::UNAVAILABLE
        };
        let ibc = MvField {
            available: true,
            ..MvField::UNAVAILABLE
        };
        let mut field = MotionField::new(32, 32);
        // The spatial view of this CTU hides its neighbours. The full
        // picture still needs both sides of a WPP or tile boundary.
        field.set_region(16, 16, 32, 32, 32);
        for (p, q, suspect) in [
            (inter, inter, false),
            (ibc, ibc, false),
            (MvField::UNAVAILABLE, inter, false),
            (inter, MvField::UNAVAILABLE, false),
            (MvField::UNAVAILABLE, ibc, true),
            (ibc, MvField::UNAVAILABLE, true),
            (MvField::UNAVAILABLE, MvField::UNAVAILABLE, true),
        ] {
            for (x, y) in [(12, 16), (16, 12)] {
                field.field.fill(inter);
                field.write_block(x, y, 4, 4, p);
                field.write_block(16, 16, 4, 4, q);
                assert_eq!(
                    suspect_chroma_edge(&field, 32, 32, (1, 1)).unwrap(),
                    !p.available && !q.available
                );
                assert_eq!(
                    suspect_chroma_edge(&field, 32, 32, (2, 2)).unwrap(),
                    suspect
                );
            }
        }
        for (x, y, formats) in [(4, 8, [true, false, false]), (8, 4, [true, true, false])] {
            field.field.fill(inter);
            field.write_block(x, y, 4, 4, MvField::UNAVAILABLE);
            field.write_block(8, 8, 4, 4, MvField::UNAVAILABLE);
            for (subsampling, suspect) in [(1, 1), (2, 1), (2, 2)].into_iter().zip(formats) {
                assert_eq!(
                    suspect_chroma_edge(&field, 32, 32, subsampling).unwrap(),
                    suspect
                );
            }
        }
        field.field.pop();
        assert!(matches!(
            suspect_chroma_edge(&field, 32, 32, (2, 2)),
            Err(DecodeError::InconsistentPicture)
        ));
    }

    #[test]
    fn amvp_requires_absence_of_the_whole_transform_tree() {
        let info = LeafCuInfo {
            pred_mode: CuPredMode::Inter,
            cb_width: 16,
            cb_height: 16,
            ..Default::default()
        };
        let empty = LeafCuResidual::default();
        assert!(uncoded_amvp(&info, &empty));
        for coded in [
            LeafCuInfo {
                tu_y_coded_flag: true,
                ..info
            },
            LeafCuInfo {
                tu_cb_coded_flag: true,
                ..info
            },
            LeafCuInfo {
                tu_cr_coded_flag: true,
                ..info
            },
            LeafCuInfo {
                tu_joint_cbcr_residual_flag: true,
                ..info
            },
            LeafCuInfo {
                cu_sbt_flag: true,
                ..info
            },
            LeafCuInfo {
                tree: TreeType::DualTreeLuma,
                ..info
            },
        ] {
            assert!(!uncoded_amvp(&coded, &empty));
        }
        // Multi-TB syntax can leave all CU-level CBFs false, and
        // an array of zeroes is still a present transform payload.
        let mut residual = LeafCuResidual::default();
        residual.inter_tus.push(Default::default());
        assert!(!uncoded_amvp(&info, &residual));
        residual.inter_tus.clear();
        residual.luma_levels.resize(256, 0);
        assert!(!uncoded_amvp(&info, &residual));
    }

    #[test]
    fn inter_mts_presence_depends_on_significant_luma_groups() {
        let info = LeafCuInfo {
            pred_mode: CuPredMode::Inter,
            cb_width: 32,
            cb_height: 32,
            tu_y_coded_flag: true,
            ..Default::default()
        };
        let mut coeffs = [0; 32 * 32];
        coeffs[0] = 3;
        assert!(!has_inter_mts_idx(&info, &coeffs).unwrap());
        coeffs[15 * 32 + 15] = -4;
        assert!(has_inter_mts_idx(&info, &coeffs).unwrap());
        for i in [16, 16 * 32] {
            coeffs[i] = 1;
            assert!(!has_inter_mts_idx(&info, &coeffs).unwrap());
            coeffs[i] = 0;
        }
        assert!(has_inter_mts_idx(&info, &coeffs[1..]).is_err());
        for absent in [
            LeafCuInfo {
                cu_sbt_flag: true,
                ..info
            },
            LeafCuInfo {
                transform_skip_luma: true,
                ..info
            },
            LeafCuInfo {
                cb_width: 64,
                ..info
            },
            LeafCuInfo {
                pred_mode: CuPredMode::Intra,
                ..info
            },
            LeafCuInfo {
                tree: TreeType::DualTreeChroma,
                ..info
            },
        ] {
            assert!(!has_inter_mts_idx(&absent, &coeffs).unwrap());
        }
    }

    #[test]
    fn bound_the_extra_chroma_rectangle_search_before_filtering() {
        let mut work = ChromaDeblocking {
            luma: ChromaDeblocking::MAX_PROBES / 4096 - 1,
            separate: 4095,
        };
        assert!(work.record(TreeType::SingleTree, true).unwrap());
        assert!(!work.record(TreeType::DualTreeChroma, true).unwrap());
        assert!(matches!(
            work.record(TreeType::DualTreeLuma, false),
            Err(DecodeError::Limit)
        ));
    }
}
