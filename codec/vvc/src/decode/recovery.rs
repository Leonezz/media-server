//! Reference picture storage and reconstruction (H.266 V4 §§8.3.2–4).
//! All slices use the active lists and POCs resolved by the output-order
//! process. Optional CU recording never changes the reference picture set.
mod region;
mod rows;
mod tiles;
use std::sync::Arc;

use oxideav_h266::{
    alf::{AlfApsBinding, AlfPicture, RectangularAlf},
    alf_syntax::AlfSyntaxConfig,
    aps::{AdaptationParameterSet, AlfApsData, parse_aps},
    ctu::{CtuCu, CtuLayout, CtuPos, CtuWalker},
    inter::{ExplicitWpTables, ReferencePicture, set_ref_wraparound},
    leaf_cu::{LeafCuInfo, LeafCuResidual},
    lmcs::LmcsData,
    nal::NalUnitType,
    picture_header::{PictureHeader, parse_picture_header_stateful},
    pps::{PicParameterSet, parse_pps},
    reconstruct::PictureBuffer,
    sao::SaoPicture,
    scaling_list::ScalingListData,
    slice_header::{
        PhAlfState, PhState, SliceType, StatefulSliceHeader, parse_slice_header_stateful_with_scan,
    },
    sps::{SeqParameterSet, parse_sps},
    tile_scan::TileScan,
};
use wire_codec::ebsp::unescape_ebsp_to_rbsp;

use super::{
    DecodeError, DecodePlan, FilterPlan, Picture, Reconstruction, Rect, ReferenceShift, RowSyntax,
    backend,
    blocks::Capture,
    deblocking, headers,
    rpr::{ColumnScale, Mapping, Sampler},
};
use crate::{
    VvcChromaFormat, VvcCodecError, VvcConfig, VvcLayerId, VvcNaluType,
    access::CodedPicture,
    access::VvcSliceType,
    output::{VvcOutputBatch, VvcReferenceBinding, VvcReferenceSource, VvcReferenceTarget},
};

/// The codec owns the reference identities and marking. Keep samples only
/// while a real picture is in its RPL, plus one immutable unavailable plane
/// set shared between all generated POCs.
#[derive(Default)]
pub(super) struct Recovery {
    pictures: Vec<Stored>,
    unavailable: Option<Arc<PictureBuffer>>,
}

type Result<T> = std::result::Result<T, DecodeError>;

// §7.4.8, Eq. (139). The parsed active prefixes have at most 15
// entries each. Retain only their POCs, in the original slot order.
pub(super) type NativeStrps = [Box<[i32]>; 2];

pub(super) struct Stored {
    pub(super) layer_id: VvcLayerId,
    pub(super) picture: ReferencePicture,
    pub(super) origin: [i64; 2],
    // Original POC of each active slot, checked against the
    // exported field before this local picture is used as ColPic.
    pub(super) native_strps: Option<NativeStrps>,
}

// §§8.3.2 and 8.5.2.12. Record the producing slice's binding.
// An absent long-term mark alone cannot identify an STRP.
fn native_strps<T, R: Copy + Eq>(
    au: &CodedPicture<'_, T>,
    batch: &VvcOutputBatch<R>,
) -> Option<NativeStrps> {
    if au.config().is_independent_layer() || !super::layered::native_colpic_tools(au) {
        return None;
    }
    let [refs] = batch.references.as_slice() else {
        return None;
    };
    let slice = &au.slices()[0];
    let prefix = |list: usize| {
        let entries = &refs.lists[list];
        let count = slice.active_counts()[list];
        let selected = slice
            .reference_lists(au.picture_header())
            .get(list)?
            .selected(au.config().sequence(), list)?;
        // §§7.4.8 (139), 8.3.2. Inactive STRPs may be missing from
        // the DPB. In a P slice even a nonempty L1 is wholly inactive.
        let used = list == 0 || slice.slice_type() == VvcSliceType::B;
        if (count > 0) != used
            || entries.len() != selected.entries.len()
            || entries
                .iter()
                .any(|r| !matches!(r.target, VvcReferenceTarget::ShortTerm(_)))
        {
            return None;
        }
        super::active_bindings(entries, count).ok()
    };
    let active = [prefix(0)?, prefix(1)?];
    // §7.4.8. The producer's ColPic index is independent of each
    // block's ref_idx_lX. Check the selected slot with its source ID.
    let collocated = match slice.collocated_reference(au.picture_header()) {
        None => None,
        Some((list, index)) => Some(active[list].get(index)?.source),
    };
    if refs.collocated != collocated {
        return None;
    }
    let slots = active.into_iter().flatten();
    for (index, r) in slots.clone().enumerate() {
        let VvcReferenceSource::Picture { id, poc } = r.source else {
            return None;
        };
        if poc >= batch.poc
            || r.target != VvcReferenceTarget::ShortTerm(poc)
            || r.scale.is_none_or(|s| s.constraints_active)
        {
            return None;
        }
        // §8.3.2, Note 2. Repeated slots within or across the
        // lists must resolve to the same picture and geometry.
        if slots
            .clone()
            .take(index)
            .any(|other| other != r && (other.target == r.target || other.source.id() == Some(id)))
        {
            return None;
        }
    }
    let pocs = |entries: &[VvcReferenceBinding<R>]| {
        entries
            .iter()
            .map(|r| r.source.poc())
            .collect::<Option<_>>()
    };
    Some([pocs(active[0])?, pocs(active[1])?])
}

// Keep this AU's borrowed PUs out of the current layer's DPB.
// Both the walker and per-sample RPR resolve the same RPL entry here.
pub(super) struct PredictionSources<'a> {
    local: &'a [Stored],
    inter_layer: &'a [Stored],
}

impl<'a> PredictionSources<'a> {
    pub(super) fn get(&self, target: VvcReferenceTarget, poc: i32) -> Result<&'a Stored> {
        match target {
            VvcReferenceTarget::InterLayer { layer_id, .. } => self
                .inter_layer
                .iter()
                .find(|p| p.layer_id == layer_id && p.picture.poc == poc),
            _ => self.local.iter().find(|p| p.picture.poc == poc),
        }
        .ok_or(DecodeError::MissingReference)
    }
}

// §§8.5.2.9 and 8.8.3.5 compare the actual reference pictures. Pass
// their layer IDs in the same order as the active RPL, including repeats.
// The walker still uses the original POCs for §8.5.2.10 and temporal export.
fn inter_layer_ids<T>(entries: &[VvcReferenceBinding<T>]) -> Result<Vec<u8>> {
    entries
        .iter()
        .filter(|r| r.active)
        .map(|r| match r.target {
            VvcReferenceTarget::InterLayer { layer_id, .. } => Ok(layer_id.get()),
            _ => Err(DecodeError::InconsistentPicture),
        })
        .collect()
}

// The syntax reader owns CABAC and QP state. Prediction follows the slice's
// actual CTU order for spatial availability, HMVP and IBC row resets.
pub(super) struct Rows<'a, 's> {
    pub(super) first_ctu: u32,
    pub(super) column_scale: Option<ColumnScale<'s>>,
    pub(super) layout: CtuLayout,
    syntax: RowReader<'a, 's>,
}

enum RowReader<'a, 's> {
    Walker(&'s mut CtuWalker<'a, 'a>),
    Subsets {
        reader: Box<rows::Reader<'a, 's>>,
        check_cclm: bool,
    },
}

pub(super) type Leaves = (Vec<CtuCu>, Vec<LeafCuInfo>, Vec<LeafCuResidual>);

fn check_no_cclm(used: bool) -> Result<()> {
    if used {
        return Err(VvcCodecError::picture("CCLM in a constrained RASL P or B slice").into());
    }
    Ok(())
}

impl<'a> Rows<'a, '_> {
    pub(super) fn decode(&mut self, ctu: &CtuPos) -> Result<Leaves> {
        match &mut self.syntax {
            RowReader::Walker(reader) => decode_ctu(reader, ctu),
            RowReader::Subsets { reader, check_cclm } => {
                let leaves = reader.decode(ctu)?;
                if *check_cclm {
                    // Include local chroma leaves without a luma observation.
                    check_no_cclm(leaves.1.iter().any(LeafCuInfo::uses_cclm))?;
                }
                Ok(leaves)
            }
        }
    }

    pub(super) fn finish(&mut self, walker: &mut CtuWalker<'_, '_>) -> Result<(u64, &SaoPicture)> {
        match &mut self.syntax {
            RowReader::Walker(reader) => {
                reader.finish_slice().map_err(backend)?;
                Ok((reader.arith_bits_consumed(), reader.sao_picture()))
            }
            RowReader::Subsets { reader, .. } => reader.finish(walker),
        }
    }
}

pub(super) fn decode_ctu(reader: &mut CtuWalker<'_, '_>, ctu: &CtuPos) -> Result<Leaves> {
    reader.decode_sao_for_ctu(ctu).map_err(backend)?;
    reader.decode_ctu_full(ctu).map_err(backend)
}

impl Recovery {
    pub(super) fn retained(&self, poc: i32) -> Option<&Stored> {
        self.pictures.iter().find(|p| p.picture.poc == poc)
    }

    pub(super) fn active_sources<'a>(&'a self, inter_layer: &'a [Stored]) -> PredictionSources<'a> {
        PredictionSources {
            local: &self.pictures,
            inter_layer,
        }
    }

    fn list<R: Copy>(
        &mut self,
        entries: &[VvcReferenceBinding<R>],
        inter_layer: &[Stored],
        surface: &Surface,
        adjusted: &[ReferencePicture],
    ) -> Result<Vec<ReferencePicture>> {
        entries
            .iter()
            .filter(|r| r.active)
            .map(|r| {
                match r.source {
                    VvcReferenceSource::Picture { poc, .. } => {
                        let reference = if !adjusted.is_empty()
                            && r.scale.is_some_and(|s| s.constraints_active)
                        {
                            adjusted
                                .iter()
                                .find(|p| p.poc == poc)
                                .ok_or(DecodeError::MissingReference)?
                        } else {
                            &self.active_sources(inter_layer).get(r.target, poc)?.picture
                        };
                        Ok(reference.clone())
                    }
                    VvcReferenceSource::Generated { poc } => {
                        // §8.3.4.2. All samples (including both chroma planes)
                        // are mid-level. None is the walker's all-intra motion
                        // field, so there is no collocated inter candidate.
                        let frame = self.unavailable.get_or_insert_with(|| {
                            Arc::new(surface.allocate(1 << (surface.depth - 1)))
                        });
                        Ok(ReferencePicture {
                            poc,
                            frame: Arc::clone(frame),
                            motion_field: None,
                        })
                    }
                    VvcReferenceSource::Missing => Err(DecodeError::MissingReference),
                }
            })
            .collect()
    }

    pub(super) fn retain<R: Copy>(&mut self, batch: &VvcOutputBatch<R>) {
        // §8.3.3. All slices have the same retained set. Evict unused
        // samples before allocating the new picture. Inactive entries
        // keep their samples without becoming prediction candidates.
        let entries = || batch.references[0].lists.iter().flatten();
        self.pictures.retain(|picture| {
            entries().any(|r| !matches!(r.target, super::VvcReferenceTarget::InterLayer {..}) && matches!(r.source, VvcReferenceSource::Picture { poc, .. } if poc == picture.picture.poc))
        });
        if !entries().any(|r| matches!(r.source, VvcReferenceSource::Generated { .. })) {
            self.unavailable = None;
        }
    }

    pub(super) fn decode<T, R: Copy + Eq>(
        &mut self,
        au: &CodedPicture<'_, T>,
        batch: &VvcOutputBatch<R>,
        inter_layer: &[Stored],
        plan: &DecodePlan,
        budget: Option<usize>,
    ) -> Result<Picture> {
        self.retain(batch);
        let config = au.config();
        let surface = Surface::new(config);
        let mut sps = parse_sps(&unescape_ebsp_to_rbsp(config.sps().payload())).map_err(backend)?;
        let pps = parse_pps(&headers::rbsp(au, config.pps(), 0)?).map_err(backend)?;
        if (surface.width, surface.height)
            != (
                pps.pps_pic_width_in_luma_samples,
                pps.pps_pic_height_in_luma_samples,
            )
            || surface.chroma as u8 != sps.sps_chroma_format_idc
            || surface.depth != sps.bit_depth_y()
        {
            return Err(DecodeError::InconsistentPicture);
        }
        let scan = Arc::new(TileScan::derive(&sps, &pps).map_err(backend)?);
        if scan.num_tile_columns.checked_mul(scan.num_tile_rows)
            != Some(config.picture().tile_count())
        {
            return Err(DecodeError::InconsistentPicture);
        }
        let (ph, slices) = parse_headers(au, &sps, &pps, &scan)?;
        // Do not bypass the backend filter pass if its resolved headers
        // disagree with the effective PPS, PH or SH used for admission.
        let direct = plan.filters == FilterPlan::DirectColumns;
        let local_aps = plan.filters.local_aps(au);
        if local_aps
            && slices.iter().zip(au.slices()).any(|(sh, slice)| {
                sh.sh_slice_type != SliceType::I
                    || sh.sh_deblocking_filter_disabled_flag != direct
                    || [sh.sh_sao_luma_used_flag, sh.sh_sao_chroma_used_flag]
                        != super::slice_sao_components(au, slice)
                    || sh.sh_alf_enabled_flag != super::slice_alf(au, slice)
                    || (sh.sh_lmcs_used_flag
                        && Some(ph.ph_chroma_residual_scale_flag)
                            != au.picture_header().ph_chroma_residual_scale_flag)
            })
        {
            return Err(DecodeError::InconsistentPicture);
        }
        if ph.partition_override.is_some()
            != (au.picture_header().ph_partition_constraints_override_flag == Some(true))
        {
            return Err(DecodeError::InconsistentPicture);
        }
        picture_partitions(&mut sps, au.picture_header())?;
        let aps = config
            .aps()
            .iter()
            .filter(|set| au.references_aps(set))
            .map(|set| parse_aps(&unescape_ebsp_to_rbsp(set.payload())).map_err(backend))
            .collect::<Result<Vec<_>>>()?;
        let residual_aps = ResidualAps::bind(&aps, &ph, &slices)?;
        let inverse = if local_aps {
            Mapping::derive(residual_aps, &ph, sps.bit_depth_y())?
        } else {
            None
        };
        let layout = CtuLayout::from_sps_pps(&sps, &pps);
        let first = &slices[0];
        let sampling = &plan.sampling;
        let shifts = sampling.shifts();
        let require_tiles =
            sampling.per_cu() && (au.config().picture().tile_count() > 1 || slices.len() > 1);
        // Native prediction (including optical flow) also consumes
        // each tile's terminating bin. If independent tile traversal
        // fits the same limits, map requests cannot select that reader.
        let native_tiles = slices.len() == 1 && config.picture().tile_count() > 1;
        let local = if require_tiles || native_tiles {
            region::local_views(au, &layout, &scan, &slices, plan, require_tiles)?
        } else {
            None
        };
        if require_tiles && (!plan.filters.separate() || local.is_none()) {
            return Err(DecodeError::InconsistentPicture);
        }
        let separate = plan.filters.separate() || local.is_some();
        let steps = local.as_ref().map_or(slices.len(), Vec::len);
        let tiled = steps > slices.len();
        let slice_index = |step| if tiled { 0 } else { step };
        // The same CABAC reader owns all accepted subsets, including
        // thumbnails and requests whose map cannot fit the budget.
        let rows = sampling.syntax_for(au);
        // A deblocking window still needs the per-CU chroma QPs,
        // including when a column binds its LMCS alignment points.
        let sample_cus = !direct && sampling.per_cu();
        // §§8.5.2.11–12, 8.5.5.2. The plan checked each slice's slot.
        // Validate the shared ColPic field once, including the reference
        // POCs that each producing slice exported at its own positions.
        if sampling.checks_colpic(au)
            && let Some(VvcReferenceSource::Picture { poc, .. }) =
                batch.references.iter().find_map(|s| s.collocated)
        {
            let col = self
                .active_sources(&[])
                .get(VvcReferenceTarget::ShortTerm(poc), poc)?;
            let field = col
                .picture
                .motion_field
                .as_deref()
                .ok_or(DecodeError::MissingReference)?;
            super::layered::check_temporal_field(
                field,
                poc,
                config.reference_geometry().coded_size(),
            )?;
        }
        let subsets = rows == RowSyntax::Subsets;
        let count = if subsets && sps.sps_entropy_coding_sync_enabled_flag {
            // One subset per CTU row in each tile column (§7.3.11.1).
            (scan.num_tile_columns * layout.pic_height_in_ctbs_y) as usize
        } else {
            steps
        };
        // §7.3.2.15. Even a single entropy subset needs a stop bit,
        // zero alignment and whole rbsp_cabac_zero_words. Reuse the
        // final arithmetic position without restarting the walker.
        let single = slices.len() == 1
            && config.picture().tile_count() == 1
            && (!sps.sps_entropy_coding_sync_enabled_flag || layout.pic_height_in_ctbs_y == 1);
        // One source NAL per slice. A WPP entry never counts the
        // previous slice's payload, even when its last CTU is adjacent.
        let mut vcl = au
            .units()
            .iter()
            .filter(|(n, _)| n.header().nal_unit_type.is_vcl());
        let per_slice = subsets && slices.len() > 1;
        let mut open_subsets = |i: usize| {
            let (nal, _) = vcl.next().ok_or(DecodeError::InconsistentPicture)?;
            let count = if !per_slice {
                count
            } else if sps.sps_entropy_coding_sync_enabled_flag {
                local.as_ref().ok_or(DecodeError::InconsistentPicture)?[i]
                    .layout
                    .pic_height_in_ctbs_y as usize
            } else {
                // One complete tile per VCL, with no row restarts.
                1
            };
            tiles::Subsets::new(
                nal,
                &au.slices()[i],
                per_slice.then_some(i),
                &slices[i],
                count,
            )
        };
        let mut tiles = (tiled || subsets || single)
            .then(|| open_subsets(0))
            .transpose()?;
        // A column has its own walker. Bind only the two APS types
        // actually selected by that SH, even when their numeric IDs match.
        let slice_aps = |sh: &StatefulSliceHeader| {
            if local_aps {
                ResidualAps {
                    lmcs: residual_aps.lmcs.filter(|_| sh.sh_lmcs_used_flag),
                    scaling: residual_aps
                        .scaling
                        .filter(|_| sh.sh_explicit_scaling_list_used_flag),
                }
            } else {
                residual_aps
            }
        };
        let open = |step: usize, syntax: Option<std::ops::Range<usize>>| -> Result<_> {
            let sh = &slices[slice_index(step)];
            let (view, bytes) = match &syntax {
                Some(range) => (
                    local.as_ref().map_or(&layout, |views| &views[step].layout),
                    sh.trailing_bits
                        .get(range.clone())
                        .ok_or(DecodeError::InconsistentPicture)?,
                ),
                None => (&layout, &sh.trailing_bits[..]),
            };
            let mut walker = CtuWalker::begin_slice(view, &sps, &pps, sh, ph.ph_qp_delta, bytes)
                .map_err(backend)?;
            if syntax.is_none() {
                walker.set_tile_scan(Arc::clone(&scan));
            }
            // All slices retain the same pictures and agree on their marking
            // (§8.3.2). Snapshot the resolved POC even for LSB-only requests.
            // A later picture may mark the same DPB entry differently.
            for binding in batch.references[0].lists.iter().flatten() {
                if binding.target.long_term()
                    && let Some(poc) = binding.source.poc()
                {
                    walker.mark_long_term_reference(poc);
                }
            }
            // §8.3.3. The direct lists use this AU's POC. A mixed
            // temporal pair uses that same marking only for the ILRP,
            // since its native STRP is strictly earlier.
            if !inter_layer.is_empty()
                && let [refs] = batch.references.as_slice()
            {
                let direct = (sampling.unshifted() || inter_layer.len() > 1)
                    && refs
                        .lists
                        .iter()
                        .flatten()
                        .filter(|r| r.active)
                        .all(|r| matches!(r.target, VvcReferenceTarget::InterLayer { .. }));
                if direct || (refs.collocated.is_some() && super::layered::mixed_rpr_pair(au, refs))
                {
                    walker.mark_long_term_reference(batch.poc);
                }
            }
            configure_picture(&mut walker, &sps, &pps, &ph, slice_aps(sh))?;
            if !inter_layer.is_empty() {
                // §§8.5.1 and 8.5.6.1 require two STRPs. In mixed
                // lists preflight already required these tools to be off.
                walker.set_ph_dmvr_disabled(true);
                walker.set_ph_bdof_disabled(true);
            }
            if !shifts.is_empty() || sampling.resamples() {
                // §§8.5.1, 8.5.5.9, 8.5.6.1 and 8.5.6.3.1 disable these
                // tools for scaled pictures. With native references in the
                // same picture, preflight already required them to be off.
                walker.set_ph_dmvr_disabled(true);
                walker.set_ph_bdof_disabled(true);
                // PerSample also verifies native motion in a dependent
                // layer. Keep the signalled PROF state in that case.
                if inter_layer.is_empty()
                    || !shifts.is_empty()
                    || !super::rpr::native_ilrp_affine(
                        sps.sps_chroma_format_idc,
                        &batch.references[slice_index(step)],
                    )
                {
                    walker.set_ph_prof_disabled(true);
                }
                set_ref_wraparound(0);
            }
            Ok(walker)
        };
        let mut walker = open(0, None).map_err(|cause| match &tiles {
            Some(data) if subsets => data.failure(0, cause),
            _ => cause,
        })?;
        let mut capture = Capture::new(
            &walker,
            au,
            surface.crop,
            budget,
            local.as_ref().map(|_| plan.filters),
            rows,
            sample_cus,
        )?;
        if let FilterPlan::Columns(limits) = plan.filters {
            capture.start_columns(limits, au)?;
        }
        let mut adjusted = Vec::with_capacity(shifts.len());
        for shift in shifts {
            // Same-layer STRPs never share this AU's POC (§8.3.1).
            let source = self
                .pictures
                .iter()
                .chain(inter_layer)
                .map(|p| &p.picture)
                .find(|p| p.poc == shift.poc)
                .ok_or(DecodeError::MissingReference)?;
            adjusted.push(ReferencePicture {
                poc: source.poc,
                frame: Arc::new(surface.translated(&source.frame, *shift)?),
                motion_field: source.motion_field.clone(),
            });
        }
        // §7.4.3.6. Native CTUs use their owning slice's
        // ordered APS IDs for both CABAC and filtering. The activated
        // snapshot already excludes the current picture's suffix sets.
        // A projected tile has only a local CABAC neighbourhood. Write
        // its CTB choices at original picture positions and resolve each
        // ordered APS list against the same scan after picture-wide SAO.
        let mut tiled_alf =
            if subsets && steps > 1 && slices.iter().any(|sh| sh.sh_alf_enabled_flag) {
                Some((
                    RectangularAlf::try_new(&sps, &scan, &slices, &aps).map_err(backend)?,
                    AlfPicture::empty(layout.pic_width_in_ctbs_y, layout.pic_height_in_ctbs_y),
                ))
            } else {
                None
            };
        let luma;
        let filters = if tiled_alf.is_some() {
            None
        } else if !separate && deblocking::native_slice_filters(au) {
            walker.set_slice_alf_aps(&aps).map_err(backend)?;
            None
        } else {
            luma = first
                .sh_alf_aps_id_luma
                .iter()
                .map(|&id| alf_aps(&aps, id).map(Some))
                .collect::<Result<Vec<_>>>()?;
            Some(AlfApsBinding {
                luma_apses: &luma,
                chroma_aps: (first.sh_alf_cb_enabled_flag || first.sh_alf_cr_enabled_flag)
                    .then(|| alf_aps(&aps, first.sh_alf_aps_id_chroma))
                    .transpose()?,
                cc_cb_aps: first
                    .sh_alf_cc_cb_enabled_flag
                    .then(|| alf_aps(&aps, first.sh_alf_cc_cb_aps_id))
                    .transpose()?,
                cc_cr_aps: first
                    .sh_alf_cc_cr_enabled_flag
                    .then(|| alf_aps(&aps, first.sh_alf_cc_cr_aps_id))
                    .transpose()?,
            })
        };
        // The scratch grid stays empty for projected ALF. Only DBF
        // and SAO may run on it before the final picture pass.
        let filter = |walker: &mut CtuWalker<'_, '_>, work: &mut PictureBuffer| {
            match &filters {
                Some(f) => walker.apply_in_loop_filters_with_alf(work, f),
                None => walker.apply_in_loop_filters(work),
            }
            .map_err(backend)
        };
        let mut frame = surface.allocate(0);
        let retain = !au.picture_header().prefix.ph_non_ref_pic_flag;
        let mut temporal = None;
        let mut next_ctu = 0u32;
        for step in 0..steps {
            let i = slice_index(step);
            let sh = &slices[i];
            if i != 0 && per_slice {
                tiles = Some(open_subsets(i)?);
            }
            if step != 0 && separate {
                drop(walker);
                walker = open(step, None)?;
            } else if i != 0 {
                walker
                    .continue_slice(sh, ph.ph_qp_delta, &sh.trailing_bits)
                    .map_err(backend)?;
            }
            let placement = local.as_ref().map(|views| views[step].rect);
            let row_layout = local
                .as_ref()
                .map(|views| views[step].layout)
                .or_else(|| subsets.then_some(layout));
            let mut syntax = if row_layout.is_some() && !subsets {
                let range = tiles
                    .as_ref()
                    .map_or(0..sh.trailing_bits.len(), tiles::Subsets::range);
                Some(open(step, Some(range))?)
            } else {
                None
            };
            let [l0, l1] = &batch.references[i].lists;
            let col = au.slices()[i].collocated_reference(au.picture_header());
            let weights = prediction_weights(&pps, &ph, sh)?;
            let alf = match &tiled_alf {
                Some((binding, _)) => binding.syntax(i).map_err(backend)?,
                None => filters
                    .as_ref()
                    .and_then(|f| alf_syntax(sps.sps_chroma_format_idc, sh, f)),
            };
            let qp_subdiv = QpSubdivisions::for_slice(au.picture_header(), &pps, sh)?;
            for walker in std::iter::once(&mut walker).chain(syntax.iter_mut()) {
                qp_subdiv.configure(walker);
                if !subsets && let Some(cfg) = alf {
                    walker.set_alf_decode(cfg).map_err(backend)?;
                }
                walker.set_explicit_wp(weights.clone());
                walker.set_ref_pic_list_l0(self.list(l0, inter_layer, &surface, &adjusted)?);
                walker.set_ref_pic_list_l1(self.list(l1, inter_layer, &surface, &adjusted)?);
                walker.set_temporal_mvp(
                    batch.poc,
                    col.is_some(),
                    col.is_none_or(|(list, _)| list == 0),
                    col.map_or(0, |(_, index)| index as u32),
                );
                if inter_layer.len() > 1 {
                    walker
                        .set_inter_layer_reference_ids(&inter_layer_ids(l0)?, &inter_layer_ids(l1)?)
                        .map_err(backend)?;
                }
            }
            // D.10.2 applies to every CU of P/B slices, including intra CUs.
            let check_cclm = au.constrained_rasl() && sh.sh_slice_type != SliceType::I;
            let rows = if let Some(layout) = row_layout {
                let syntax = match syntax.as_mut() {
                    Some(reader) => RowReader::Walker(reader),
                    None => RowReader::Subsets {
                        reader: Box::new(rows::Reader::new(
                            &walker,
                            layout,
                            tiles.as_mut().ok_or(DecodeError::InconsistentPicture)?,
                            alf,
                            tiled_alf.as_mut().map(|(_, grid)| grid).zip(placement),
                            qp_subdiv,
                        )?),
                        check_cclm,
                    },
                };
                let first_ctu = next_ctu;
                if tiled {
                    next_ctu = next_ctu
                        .checked_add(layout.pic_size_in_ctbs_y())
                        .ok_or(DecodeError::Limit)?;
                }
                Some(Rows {
                    first_ctu,
                    column_scale: inverse
                        .as_ref()
                        .filter(|_| sh.sh_lmcs_used_flag)
                        .zip(placement)
                        .and_then(|(map, rect)| map.column(rect)),
                    syntax,
                    layout,
                })
            } else {
                None
            };
            let mut sampler = if sample_cus {
                Some(Sampler::new(
                    (au, &au.slices()[i], &batch.references[i]),
                    &walker,
                    self.active_sources(inter_layer),
                    self.unavailable.as_deref(),
                    weights.as_ref(),
                    &ph,
                    slice_aps(sh),
                )?)
            } else {
                None
            };
            let mut scratch = separate.then(|| surface.allocate(0));
            let consumed = capture.decode_slice(
                &mut walker,
                rows,
                scratch.as_mut().unwrap_or(&mut frame),
                (
                    &batch.references[i],
                    weights.as_ref(),
                    batch.poc,
                    inter_layer.len() > 1,
                ),
                sampler.as_mut(),
                (i, placement),
            )?;
            if check_cclm && !subsets {
                // A separate walker may have decoded the syntax.
                check_no_cclm(syntax.as_ref().unwrap_or(&walker).used_cclm())?;
            }
            if let Some(data) = &mut tiles {
                let last_row = row_layout.unwrap_or(layout).pic_height_in_ctbs_y - 1;
                data.finish_region(last_row, consumed)?;
            } else {
                tiles::finish_slice(i, sh, consumed)?;
            }
            if let Some(work) = &mut scratch {
                let rect = match placement {
                    Some(rect) => rect,
                    None => region::bounds(au, &layout, &scan, sh.pic_level_slice_idx)?,
                };
                // Even an identity pass would rebuild the full 4x4 motion
                // grid per tile. Copy the reconstructed region directly.
                // §8.8.1. The first pass maps only this slice's luma. A
                // deblocking window must see both sides in the output domain.
                if local_aps && sh.sh_lmcs_used_flag {
                    walker
                        .set_lmcs(
                            residual_aps.lmcs.ok_or(DecodeError::MissingReference)?,
                            ph.ph_chroma_residual_scale_flag,
                        )
                        .map_err(backend)?;
                    inverse
                        .as_ref()
                        .ok_or(DecodeError::MissingReference)?
                        .inverse_luma(&mut work.luma, rect);
                } else if !local_aps && !capture.deferred_deblocking() {
                    filter_boundaries(&mut walker, &sps, &ph, Some(rect));
                    filter(&mut walker, work)?;
                }
                region::samples(rect, surface.chroma, work, &mut frame)?;
                if matches!(plan.filters, FilterPlan::Columns(_) | FilterPlan::Strips) {
                    capture.filter_region(&walker, rect, work, &mut frame, plan.filters)?;
                }
                if retain {
                    region::motion(rect, walker.motion_field_for_temporal(), &mut temporal)?;
                }
            }
        }
        if !separate && !capture.deferred_deblocking() {
            filter(&mut walker, &mut frame)?;
        }
        // Only closed edges clip the assembled postfilters. DBF and
        // local SAO already used the same region rectangles above.
        let edges =
            if (capture.deferred_sao() || tiled_alf.is_some()) && deblocking::independent(au) {
                let views = local.as_deref().ok_or(DecodeError::InconsistentPicture)?;
                Some(region::filter_bounds(&layout, &scan, views)?)
            } else {
                None
            };
        let bounds = edges.as_ref().map(|(x, y)| (x.as_slice(), y.as_slice()));
        let blocks = capture.finish(&walker, &mut frame, bounds)?;
        if let Some((binding, picture)) = tiled_alf {
            binding
                .apply_clipped(&mut frame, &picture, bounds)
                .map_err(backend)?;
        }
        let decoded = Reconstruction {
            poc: batch.poc,
            chroma_format_idc: surface.chroma as u8,
            bit_depth: surface.depth,
            frame: Arc::new(frame),
            crop: (
                surface.crop.x as usize,
                surface.crop.y as usize,
                surface.crop.width as usize,
                surface.crop.height as usize,
            ),
            blocks,
        };
        let picture = Picture::checked(decoded, au, batch.poc)?;
        if retain {
            let field = temporal.unwrap_or_else(|| {
                // §§8.3.3 and 8.5.2.12. With TMVP off, defer the ILRP
                // marking until export. In the mixed pair the native STRP
                // has a distinct, earlier POC and remains short-term.
                if inter_layer.len() == 1
                    && !sampling.unshifted()
                    && let [refs] = batch.references.as_slice()
                    && refs.collocated.is_none()
                    && (super::layered::resampled_ilrp_field(au, &batch.references)
                        || super::layered::mixed_rpr_pair(au, refs))
                {
                    walker.mark_long_term_reference(batch.poc);
                }
                walker.motion_field_for_temporal()
            });
            self.pictures.push(Stored {
                layer_id: config.layer_id(),
                native_strps: native_strps(au, batch),
                origin: config.reference_geometry().scaling_origin(),
                picture: ReferencePicture {
                    poc: batch.poc,
                    frame: Arc::clone(&picture.decoded.frame),
                    motion_field: Some(Arc::new(field)),
                },
            });
        }
        Ok(picture)
    }
}

struct Surface {
    width: u32,
    height: u32,
    depth: u32,
    chroma: VvcChromaFormat,
    crop: Rect,
}

impl Surface {
    fn new(config: &VvcConfig) -> Self {
        let sps = &config.sequence().prefix;
        let (width, height) = config.reference_geometry().coded_size();
        let [left, _, top, _] = config.picture().conformance_offsets(sps);
        let (x, y) = sps.sps_chroma_format_idc.units();
        Self {
            width,
            height,
            chroma: sps.sps_chroma_format_idc,
            depth: 8 + u32::from(sps.sample_format.expect("bound SPS").sps_bitdepth_minus8),
            crop: Rect {
                x: x * left,
                y: y * top,
                width: config.width(),
                height: config.height(),
            },
        }
    }
    fn allocate(&self, seed: u16) -> PictureBuffer {
        PictureBuffer::with_chroma_format_bd(
            self.width as usize,
            self.height as usize,
            self.chroma as u32,
            seed,
            self.depth,
        )
    }

    // §8.5.6.3.1 (904)–(921). At unit scale each interpolation tap
    // reads (x-left, y-top) with the original fractional phase. Prefix
    // edge samples and retain the entire far edge, so that clipping to
    // the expanded plane commutes with the translation. Do not shift
    // motion vectors, previous DPB frames or collocated motion fields.
    fn translated(&self, source: &PictureBuffer, shift: ReferenceShift) -> Result<PictureBuffer> {
        let (sx, sy) = self.chroma.units();
        if source.luma.width != self.width as usize
            || source.luma.height != self.height as usize
            || source.bit_depth() != self.depth
            || !shift.left.is_multiple_of(sx)
            || !shift.top.is_multiple_of(sy)
        {
            return Err(DecodeError::InconsistentPicture);
        }
        let (width, height) = shift.dimensions(self.width, self.height)?;
        let mut picture = PictureBuffer::with_chroma_format_bd(
            width as usize,
            height as usize,
            self.chroma as u32,
            0,
            self.depth,
        );
        for (i, (src, dst)) in [
            (&source.luma, &mut picture.luma),
            (&source.cb, &mut picture.cb),
            (&source.cr, &mut picture.cr),
        ]
        .into_iter()
        .enumerate()
        {
            if i != 0 && self.chroma == VvcChromaFormat::Monochrome {
                break;
            }
            let (x, y) = if i == 0 { (1, 1) } else { (sx, sy) };
            let left = (shift.left / x) as usize;
            let top = (shift.top / y) as usize;
            if (src.width, src.height) != (dst.width - left, dst.height - top) {
                return Err(DecodeError::InconsistentPicture);
            }
            for (y, row) in dst.samples.chunks_exact_mut(dst.stride).enumerate() {
                let start = y.saturating_sub(top) * src.stride;
                let line = &src.samples[start..start + src.width];
                row[..left].fill(line[0]);
                row[left..dst.width].copy_from_slice(line);
            }
        }
        Ok(picture)
    }
}

// Translate only the committed NALs to the backend's CTU input types.
// Cross-check its CABAC boundary and active counts against the assembled
// slices. Reference selection and complete POC remain codec decisions.
fn parse_headers<T>(
    au: &CodedPicture<'_, T>,
    sps: &SeqParameterSet,
    pps: &PicParameterSet,
    scan: &TileScan,
) -> Result<(PictureHeader, Vec<StatefulSliceHeader>)> {
    let mut ph = None;
    let mut slices = Vec::with_capacity(au.slices().len());
    for (nal, _) in au.units() {
        let ty = nal.header().nal_unit_type;
        if ty == VvcNaluType::PhNut {
            ph = Some(
                parse_picture_header_stateful(&headers::rbsp(au, nal, 0)?, sps, pps)
                    .map_err(backend)?,
            );
        } else if ty.is_vcl() {
            let mut state = PhState {
                nal_unit_type: NalUnitType::from_u8(ty.code()),
                num_extra_sh_bits: sps.num_extra_sh_bits,
                ..Default::default()
            };
            if let Some(h) = &ph {
                state.ph_inter_slice_allowed_flag = h.ph_inter_slice_allowed_flag;
                state.ph_intra_slice_allowed_flag = h.ph_intra_slice_allowed_flag;
                state.ph_alf_enabled_flag = h.ph_alf_enabled_flag;
                state.ph_lmcs_enabled_flag = h.ph_lmcs_enabled_flag;
                state.ph_explicit_scaling_list_enabled_flag =
                    h.ph_explicit_scaling_list_enabled_flag;
                state.ph_temporal_mvp_enabled_flag = h.ph_temporal_mvp_enabled_flag;
                state.ph_sao_luma_enabled_flag = h.ph_sao_luma_enabled_flag;
                state.ph_sao_chroma_enabled_flag = h.ph_sao_chroma_enabled_flag;
                state.ph_collocated_from_l0_flag = h.ph_collocated_from_l0_flag;
                state.ph_collocated_ref_idx = h.ph_collocated_ref_idx;
                state.ph_alf = PhAlfState::from_ph(h);
                if let Some(lists) = &h.ref_pic_lists {
                    state.num_ref_entries = lists.each_ref().map(|l| l.rpls.entries.len() as u32);
                }
            }
            let mut sh = parse_slice_header_stateful_with_scan(
                &headers::rbsp(au, nal, slices.len())?,
                sps,
                pps,
                &state,
                scan,
            )
            .map_err(backend)?;
            let slice = &au.slices()[slices.len()];
            // The backend clips motion by CurrSubpicIdx, not by the signalled ID.
            // Check both before it samples a reference or filters a boundary.
            let subpic = if let Some(id) = slice.sh_subpic_id {
                let config = au.config();
                let layout = config
                    .sequence()
                    .subpictures
                    .as_ref()
                    .ok_or(DecodeError::InconsistentPicture)?;
                config
                    .picture()
                    .slice_range(layout, id)
                    .ok_or(DecodeError::InconsistentPicture)?
                    .0
            } else {
                0
            };
            let kind = match slice.slice_type() {
                VvcSliceType::I => SliceType::I,
                VvcSliceType::P => SliceType::P,
                VvcSliceType::B => SliceType::B,
            };
            if sh.sh_slice_type != kind
                || sh.sh_subpic_id != slice.sh_subpic_id.map(u32::from)
                || sh.curr_subpic_idx as usize != subpic
                || sh.pic_level_slice_idx != slice.picture_address()
                || sh.sh_qp_delta != slice.controls.sh_qp_delta.unwrap_or_default()
                || sh.sh_cu_chroma_qp_offset_enabled_flag
                    != slice
                        .controls
                        .sh_cu_chroma_qp_offset_enabled_flag
                        .unwrap_or_default()
                || sh.sh_entry_point_offsets.iter().copied().ne(slice
                    .controls
                    .sh_entry_point_offset_minus1
                    .iter()
                    .map(|&v| u64::from(v) + 1))
                || sh.num_ref_idx_active != slice.active_counts().map(u32::from)
                || sh.sh_explicit_scaling_list_used_flag
                    != slice
                        .sh_explicit_scaling_list_used_flag
                        .unwrap_or(au.picture_header().ph_scaling_list_aps_id.is_some())
                || sh.sh_lmcs_used_flag != super::slice_lmcs(au, slice)
                || sh.trailing_bit_offset != 0
                || sh.trailing_bits.len() * 8 != slice.unparsed_rbsp_bits as usize
            {
                return Err(DecodeError::InconsistentPicture);
            }
            if let Some(header) = sh.embedded_ph.take() {
                ph = Some(*header);
            }
            // A temporary re-enabled PPS can supply only one set of
            // defaults. Bind the actual effective offsets for each slice.
            let dbf = deblocking::effective(au, slice);
            sh.sh_deblocking_filter_disabled_flag = dbf.is_none();
            [
                sh.sh_luma_beta_offset_div2,
                sh.sh_luma_tc_offset_div2,
                sh.sh_cb_beta_offset_div2,
                sh.sh_cb_tc_offset_div2,
                sh.sh_cr_beta_offset_div2,
                sh.sh_cr_tc_offset_div2,
            ] = dbf.unwrap_or_default();
            slices.push(sh);
        }
    }
    let ph = ph.ok_or(DecodeError::InconsistentPicture)?;
    if ph.ph_pic_order_cnt_lsb != u32::from(au.picture_header().ph_pic_order_cnt_lsb)
        || ph.ph_qp_delta != au.picture_header().ph_qp_delta.unwrap_or_default()
        || ph
            .ph_explicit_scaling_list_enabled_flag
            .then_some(ph.ph_scaling_list_aps_id)
            != au.picture_header().ph_scaling_list_aps_id
        || ph.ph_lmcs_enabled_flag.then_some(ph.ph_lmcs_aps_id)
            != au.picture_header().ph_lmcs_aps_id
        || ph.ph_pic_parameter_set_id
            != u32::from(au.picture_header().prefix.ph_pic_parameter_set_id)
        || slices.len() != au.slices().len()
    {
        return Err(DecodeError::InconsistentPicture);
    }
    Ok((ph, slices))
}

fn alf_aps(aps: &[AdaptationParameterSet], id: u8) -> Result<&AlfApsData> {
    aps.iter()
        .filter(|a| a.aps_adaptation_parameter_set_id == id)
        .find_map(|a| a.alf_data.as_ref())
        .ok_or(DecodeError::MissingReference)
}

/// The walker and the RPR residual pass must use the same typed APS
/// bindings. LMCS and scaling lists can share a numeric identifier.
#[derive(Clone, Copy)]
pub(super) struct ResidualAps<'a> {
    pub(super) lmcs: Option<&'a LmcsData>,
    pub(super) scaling: Option<&'a ScalingListData>,
}

impl<'a> ResidualAps<'a> {
    fn bind(
        aps: &'a [AdaptationParameterSet],
        ph: &PictureHeader,
        slices: &[StatefulSliceHeader],
    ) -> Result<Self> {
        let slot = |id| {
            aps.iter()
                .filter(move |a| a.aps_adaptation_parameter_set_id == id)
        };
        let lmcs = slices
            .iter()
            .any(|s| s.sh_lmcs_used_flag)
            .then(|| {
                slot(ph.ph_lmcs_aps_id)
                    .find_map(|a| a.lmcs_data.as_ref())
                    .ok_or(DecodeError::MissingReference)
            })
            .transpose()?;
        let scaling = slices
            .iter()
            .any(|s| s.sh_explicit_scaling_list_used_flag)
            .then(|| {
                slot(ph.ph_scaling_list_aps_id)
                    .find_map(|a| a.scaling_data.as_ref())
                    .ok_or(DecodeError::MissingReference)
            })
            .transpose()?;
        Ok(Self { lmcs, scaling })
    }
}

fn filter_boundaries(
    walker: &mut CtuWalker<'_, '_>,
    sps: &SeqParameterSet,
    ph: &PictureHeader,
    region: Option<Rect>,
) {
    let positions = |axis: &[u32]| axis.iter().map(|n| (n + 1) * 8).collect::<Vec<_>>();
    let (mut cols, mut rows) = if let Some(b) = &sps.tool_flags.virtual_boundaries {
        (positions(&b.pos_x_minus1), positions(&b.pos_y_minus1))
    } else if let Some(b) = &ph.ph_virtual_boundaries {
        (positions(&b.pos_x_minus1), positions(&b.pos_y_minus1))
    } else {
        (Vec::new(), Vec::new())
    };
    // A standalone walker does not know about the other slices. The
    // same §8.8 DBF/SAO gates close all four sides of this rectangle.
    if let Some(r) = region {
        cols.extend([r.x, r.x + r.width]);
        rows.extend([r.y, r.y + r.height]);
    }
    walker.set_virtual_boundaries(cols, rows);
}

// §7.4.3.8, equations (82)–(84). Apply only signalled PH fields
// to this picture's private SPS view, after parsing all headers.
// The walker and the row reader then derive the same §6.4.1–3 splits.
// In particular a zero MTT depth omits the BT and TT deltas.
fn picture_partitions(
    sps: &mut SeqParameterSet,
    ph: &crate::access::VvcPictureHeader,
) -> Result<()> {
    if ph.ph_partition_constraints_override_flag != Some(true) {
        return Ok(());
    }
    let pc = &mut sps.partition_constraints;
    for (dst, value) in [
        (
            &mut pc.log2_diff_min_qt_min_cb_intra_slice_luma,
            ph.ph_log2_diff_min_qt_min_cb_intra_slice_luma,
        ),
        (
            &mut pc.max_mtt_hierarchy_depth_intra_slice_luma,
            ph.ph_max_mtt_hierarchy_depth_intra_slice_luma,
        ),
        (
            &mut pc.log2_diff_max_bt_min_qt_intra_slice_luma,
            ph.ph_log2_diff_max_bt_min_qt_intra_slice_luma,
        ),
        (
            &mut pc.log2_diff_max_tt_min_qt_intra_slice_luma,
            ph.ph_log2_diff_max_tt_min_qt_intra_slice_luma,
        ),
        (
            &mut pc.log2_diff_min_qt_min_cb_intra_slice_chroma,
            ph.ph_log2_diff_min_qt_min_cb_intra_slice_chroma,
        ),
        (
            &mut pc.max_mtt_hierarchy_depth_intra_slice_chroma,
            ph.ph_max_mtt_hierarchy_depth_intra_slice_chroma,
        ),
        (
            &mut pc.log2_diff_max_bt_min_qt_intra_slice_chroma,
            ph.ph_log2_diff_max_bt_min_qt_intra_slice_chroma,
        ),
        (
            &mut pc.log2_diff_max_tt_min_qt_intra_slice_chroma,
            ph.ph_log2_diff_max_tt_min_qt_intra_slice_chroma,
        ),
        (
            &mut pc.log2_diff_min_qt_min_cb_inter_slice,
            ph.ph_log2_diff_min_qt_min_cb_inter_slice,
        ),
        (
            &mut pc.max_mtt_hierarchy_depth_inter_slice,
            ph.ph_max_mtt_hierarchy_depth_inter_slice,
        ),
        (
            &mut pc.log2_diff_max_bt_min_qt_inter_slice,
            ph.ph_log2_diff_max_bt_min_qt_inter_slice,
        ),
        (
            &mut pc.log2_diff_max_tt_min_qt_inter_slice,
            ph.ph_log2_diff_max_tt_min_qt_inter_slice,
        ),
    ] {
        if let Some(value) = value {
            *dst = value;
        }
    }
    pc.validate(5 + u32::from(sps.sps_log2_ctu_size_minus5))
        .map_err(backend)
}

fn configure_picture(
    walker: &mut CtuWalker<'_, '_>,
    sps: &SeqParameterSet,
    pps: &PicParameterSet,
    ph: &PictureHeader,
    aps: ResidualAps<'_>,
) -> Result<()> {
    filter_boundaries(walker, sps, ph, None);
    let wrap = if pps.pps_ref_wraparound_enabled_flag {
        let min_cb = 1
            << (2 + sps
                .partition_constraints
                .log2_min_luma_coding_block_size_minus2);
        pps.pps_pic_width_in_luma_samples - min_cb * pps.pps_pic_width_minus_wraparound_offset
    } else {
        0
    };
    set_ref_wraparound(wrap as i32);
    walker.set_loop_filter_workers(1);
    walker.set_ph_mmvd_fullpel_only(ph.ph_mmvd_fullpel_only_flag);
    walker.set_ph_mvd_l1_zero(ph.ph_mvd_l1_zero_flag);
    walker.set_ph_joint_cbcr_sign(ph.ph_joint_cbcr_sign_flag);
    walker.set_ph_bdof_disabled(ph.ph_bdof_disabled_flag);
    walker.set_ph_dmvr_disabled(ph.ph_dmvr_disabled_flag);
    walker.set_ph_prof_disabled(ph.ph_prof_disabled_flag);
    if let Some(lmcs) = aps.lmcs {
        walker
            .set_lmcs(lmcs, ph.ph_chroma_residual_scale_flag)
            .map_err(backend)?;
    }
    if let Some(scaling) = aps.scaling {
        walker.set_scaling_list(scaling);
    }
    Ok(())
}

fn prediction_weights(
    pps: &PicParameterSet,
    ph: &PictureHeader,
    sh: &StatefulSliceHeader,
) -> Result<Option<ExplicitWpTables>> {
    let weighted = match sh.sh_slice_type {
        SliceType::I => false,
        SliceType::P => pps.pps_weighted_pred_flag,
        SliceType::B => pps.pps_weighted_bipred_flag,
    };
    if !weighted {
        return Ok(None);
    }
    let table = if pps.pps_wp_info_in_ph_flag {
        &ph.pred_weight_table
    } else {
        sh.sh_pred_weight_table
            .as_ref()
            .ok_or(DecodeError::InconsistentPicture)?
    };
    Ok(Some(ExplicitWpTables::from_pred_weight_table(table)))
}

// §7.4.3.8. The PH limits can differ by slice type and component.
// A chroma list may be present in the PPS yet disabled in this slice.
#[derive(Clone, Copy)]
struct QpSubdivisions {
    luma: Option<u32>,
    chroma: Option<u32>,
}

impl QpSubdivisions {
    fn for_slice(
        ph: &crate::access::VvcPictureHeader,
        pps: &PicParameterSet,
        sh: &StatefulSliceHeader,
    ) -> Result<Self> {
        let (luma, chroma) = if sh.sh_slice_type == SliceType::I {
            (
                ph.ph_cu_qp_delta_subdiv_intra_slice,
                ph.ph_cu_chroma_qp_offset_subdiv_intra_slice,
            )
        } else {
            (
                ph.ph_cu_qp_delta_subdiv_inter_slice,
                ph.ph_cu_chroma_qp_offset_subdiv_inter_slice,
            )
        };
        if luma.is_some() != pps.pps_cu_qp_delta_enabled_flag
            || chroma.is_some() != pps.pps_cu_chroma_qp_offset_list_enabled_flag
            || sh.sh_cu_chroma_qp_offset_enabled_flag && chroma.is_none()
        {
            return Err(DecodeError::InconsistentPicture);
        }
        Ok(Self {
            luma,
            chroma: chroma.filter(|_| sh.sh_cu_chroma_qp_offset_enabled_flag),
        })
    }

    fn configure(self, walker: &mut CtuWalker<'_, '_>) {
        if let Some(subdiv) = self.luma {
            walker.set_cu_qp_delta_subdiv(subdiv);
        }
        if let Some(subdiv) = self.chroma {
            walker.set_cu_chroma_qp_offset_subdiv(subdiv);
        }
    }
}

// Both CABAC readers use the APS counts bound for the actual filter pass.
fn alf_syntax(
    chroma_format_idc: u8,
    sh: &StatefulSliceHeader,
    filters: &AlfApsBinding<'_>,
) -> Option<AlfSyntaxConfig> {
    sh.sh_alf_enabled_flag.then(|| AlfSyntaxConfig {
        alf_enabled: true,
        cb_enabled: sh.sh_alf_cb_enabled_flag,
        cr_enabled: sh.sh_alf_cr_enabled_flag,
        cc_cb_enabled: sh.sh_alf_cc_cb_enabled_flag,
        cc_cr_enabled: sh.sh_alf_cc_cr_enabled_flag,
        sh_num_alf_aps_ids_luma: sh.sh_num_alf_aps_ids_luma,
        alf_chroma_num_alt_filters_minus1: filters
            .chroma_aps
            .map_or(0, |a| a.alf_chroma_num_alt_filters_minus1 as u8),
        alf_cc_cb_filters_signalled_minus1: filters
            .cc_cb_aps
            .map_or(0, |a| a.cc_cb_coeff.len().saturating_sub(1) as u8),
        alf_cc_cr_filters_signalled_minus1: filters
            .cc_cr_aps
            .map_or(0, |a| a.cc_cr_coeff.len().saturating_sub(1) as u8),
        chroma_format_idc: u32::from(chroma_format_idc),
        slice_type: sh.sh_slice_type,
        sh_cabac_init_flag: sh.sh_cabac_init_flag,
    })
}

#[test]
fn zero_mtt_depth_keeps_the_sps_binary_and_ternary_size_deltas() {
    use crate::{VvcAccessUnitAssembler, VvcAnnexB};
    use bytes::Bytes;
    use wire_codec::WireDecode;

    let stream = VvcAnnexB::decode_exact(Bytes::from_static(include_bytes!(
        "../../tests/vtm-wpp-partition-ph.vvc"
    )))
    .unwrap();
    let mut input = VvcAccessUnitAssembler::default();
    let frame = stream
        .units()
        .iter()
        .filter_map(|unit| input.push(unit.nal.clone(), ()).unwrap())
        .find(|au| au.picture_header().ph_partition_constraints_override_flag == Some(true))
        .unwrap();
    let mut sps = parse_sps(&unescape_ebsp_to_rbsp(frame.config().sps().payload())).unwrap();
    let mut ph = frame.picture_header().clone();
    ph.ph_max_mtt_hierarchy_depth_inter_slice = Some(0);
    ph.ph_log2_diff_max_bt_min_qt_inter_slice = None;
    ph.ph_log2_diff_max_tt_min_qt_inter_slice = None;
    picture_partitions(&mut sps, &ph).unwrap();
    let pc = sps.partition_constraints;
    assert_eq!(pc.max_mtt_hierarchy_depth_inter_slice, 0);
    assert_eq!(pc.log2_diff_max_bt_min_qt_inter_slice, 3);
    assert_eq!(pc.log2_diff_max_tt_min_qt_inter_slice, 3);
}

#[test]
fn translated_references_preserve_every_edge_and_chroma_phase() {
    use oxideav_h266::reconstruct::PicturePlane;

    fn sample(p: &PicturePlane, x: i32, y: i32) -> u16 {
        let col = x.clamp(0, p.width as i32 - 1) as usize;
        let row = y.clamp(0, p.height as i32 - 1) as usize;
        p.samples[row * p.stride + col]
    }

    for chroma in [
        VvcChromaFormat::Monochrome,
        VvcChromaFormat::Yuv420,
        VvcChromaFormat::Yuv422,
        VvcChromaFormat::Yuv444,
    ] {
        for depth in [8, 10, 12] {
            let surface = Surface {
                width: 16,
                height: 8,
                depth,
                chroma,
                crop: Rect {
                    x: 0,
                    y: 0,
                    width: 16,
                    height: 8,
                },
            };
            let (sx, sy) = chroma.units();
            let shift = ReferenceShift {
                poc: 1,
                left: 3 * sx,
                top: 2 * sy,
            };
            let mut source = surface.allocate(0);
            for (i, plane) in [&mut source.luma, &mut source.cb, &mut source.cr]
                .into_iter()
                .enumerate()
            {
                for (j, value) in plane.samples.iter_mut().enumerate() {
                    *value = (j + 37 * i) as u16;
                }
            }
            let result = surface.translated(&source, shift).unwrap();
            for (i, (src, dst)) in [
                (&source.luma, &result.luma),
                (&source.cb, &result.cb),
                (&source.cr, &result.cr),
            ]
            .into_iter()
            .enumerate()
            {
                assert_eq!(dst.bit_depth, depth);
                if i != 0 && chroma == VvcChromaFormat::Monochrome {
                    assert!(dst.samples.iter().all(|v| *v == 1 << (depth - 1)));
                    continue;
                }
                let (dx, dy) = if i == 0 {
                    (shift.left as i32, shift.top as i32)
                } else {
                    (3, 2)
                };
                assert_eq!(dst.width, src.width + dx as usize);
                assert_eq!(dst.height, src.height + dy as usize);
                for y in -4..dst.height as i32 + 4 {
                    for x in -4..dst.width as i32 + 4 {
                        assert_eq!(sample(dst, x, y), sample(src, x - dx, y - dy));
                    }
                }
            }
        }
    }
}
