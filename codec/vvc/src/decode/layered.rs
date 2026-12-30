//! Reconstruction in picture-unit order within a selected OLS. Reference
//! marking and the source of each ILRP come from the same committed AU as
//! the slice data. No independent-layer bitstream is synthesized.
use super::{
    DecodeError, DecodePlan, FilterPlan, SampleCount, VvcReferenceSource, VvcReferenceTarget,
    check_limits, deblocking, diff_pic_order_cnt,
};
use crate::{
    VvcApsType, VvcAssemblyPosition, VvcCodecResult, VvcNaluType, VvcSuffixHistory, VvcSyntax,
    access::{VvcLayeredAccessUnit, VvcPictureUnit},
    output::{VvcLayeredOutputOrder, VvcOrderSignal, VvcPendingOutput, VvcPictureOutputBatch},
};

/// Preflight one OLS without linking the pixel backend or retaining samples.
/// Ordering and preflight advance together on the same complete AU.
#[derive(Debug, Clone)]
pub struct LayeredDecodeSupport<T> {
    order: VvcLayeredOutputOrder<T>,
    history: DecodeHistory,
}

/// The output-order transition is committed even when reconstruction is
/// unsupported. The batches include hidden PUs in decoding order.
#[derive(Debug)]
pub struct LayeredDecodeStatus<T> {
    pub batches: Vec<VvcPictureOutputBatch<T>>,
    pub support: Result<(), LayeredDecodeError>,
}

impl<T> Default for LayeredDecodeSupport<T> {
    fn default() -> Self {
        Self {
            order: VvcLayeredOutputOrder::default(),
            history: DecodeHistory::default(),
        }
    }
}

impl<T> LayeredDecodeSupport<T> {
    /// Retire this selection, preserving pending displays for the next CVSS.
    pub fn into_pending_output(self) -> VvcPendingOutput<T> {
        self.order.into_pending_output()
    }

    /// Start a new selection with pending displays but no reference history.
    pub fn from_pending_output(pending: VvcPendingOutput<T>) -> Self {
        Self {
            order: VvcLayeredOutputOrder::from_pending_output(pending),
            history: DecodeHistory::default(),
        }
    }

    /// Change selection at a CVSS without losing pending displays. Keep only
    /// suffixes whose original physical NAL survived the change of selection.
    pub fn reselect(&mut self, kept: impl Fn(VvcApsType, u8) -> bool) {
        let pending = std::mem::take(&mut self.order).into_pending_output();
        self.order = VvcLayeredOutputOrder::from_pending_output(pending);
        self.history.reselect(kept);
    }

    /// Invalidate reconstruction after a delivery gap in a prerequisite.
    /// Output order and reference indexing can still continue uninterrupted.
    pub fn invalidate_preflight(&mut self) {
        self.history = DecodeHistory::default();
    }
}

impl<T: Copy + Eq> LayeredDecodeSupport<T> {
    /// Supply one stream-unique ID per PU. As with
    /// [VvcLayeredOutputOrder::observe_au_tracked], an ordering failure
    /// reports the original SEI when known and invalidates the entire OLS.
    /// A preflight failure invalidates only reconstruction until the next CVSS.
    pub fn advance<S>(
        &mut self,
        au: &VvcLayeredAccessUnit<S>,
        ids: &[T],
        at: impl FnOnce(T, VvcOrderSignal),
    ) -> VvcCodecResult<LayeredDecodeStatus<T>> {
        let batches = self
            .order
            .observe_au_tracked(au, ids, at)
            .inspect_err(|_| self.invalidate_preflight())?;
        let mut picture_index = None;
        let support = self
            .history
            .plan(au, &batches, &mut picture_index)
            .map(drop)
            .map_err(|source| LayeredDecodeError {
                picture_index,
                source,
            });
        Ok(LayeredDecodeStatus { batches, support })
    }
}

#[derive(Debug, Clone, Default)]
struct DecodeHistory {
    last: Option<VvcAssemblyPosition>,
    largest: SampleCount,
    suffix: VvcSuffixHistory,
}

impl DecodeHistory {
    fn reselect(&mut self, kept: impl Fn(VvcApsType, u8) -> bool) {
        self.last = None;
        self.largest = SampleCount::default();
        self.suffix.retain(|set| {
            matches!(set.syntax(), VvcSyntax::Aps(a)
                if kept(a.aps_params_type, a.aps_adaptation_parameter_set_id))
        });
    }

    fn plan<S, T: Copy + Eq>(
        &mut self,
        au: &VvcLayeredAccessUnit<S>,
        batches: &[VvcPictureOutputBatch<T>],
        picture_index: &mut Option<usize>,
    ) -> Result<Vec<(DecodePlan, Vec<InterLayer>)>, DecodeError> {
        let mut previous = std::mem::take(self);
        // A reselected reader must deliver its very first AU. Jumping
        // straight to a later CVSS could skip a replacement of the slot.
        let continuous = match &previous.last {
            Some(position) => au.follows(position),
            None => au.starts_assembly(),
        };
        if !continuous {
            previous = Self::default();
        }
        if !au.starts_cvs() && previous.last.is_none() {
            return Err(DecodeError::MissingReference);
        }
        if batches.len() != au.pictures().len() {
            return Err(DecodeError::InconsistentPicture);
        }
        // All layers compete for one VPS DPB. Absent layers may still have
        // live references. Include the returned PUs even if no longer in the
        // DPB and charge translations and filter scratch for the current PU.
        let mut largest = if au.starts_cvs() {
            SampleCount::default()
        } else {
            previous.largest
        };
        for (i, pu) in au.pictures().enumerate() {
            *picture_index = Some(i);
            check_limits(pu.config())?;
            let surface = SampleCount::maximum(pu.config())?;
            largest.luma = largest.luma.max(surface.luma);
            largest.total = largest.total.max(surface.total);
        }
        let capacity = usize::from(au.dpb_parameters().dpb_max_dec_pic_buffering_minus1) + 1;
        let count = (capacity + batches.len()) as u64;
        let eob = au
            .units()
            .last()
            .is_some_and(|(n, _)| n.header().nal_unit_type == VvcNaluType::EobNut);
        let mut plans = Vec::with_capacity(batches.len());
        let mut required = au.required_suffix_aps().peekable();
        for (i, (pu, transition)) in au.pictures().zip(batches).enumerate() {
            *picture_index = Some(i);
            let picture = pu.coded_picture();
            let config = pu.config();
            let batch = &transition.batch;
            if transition.layer_id != pu.layer_id()
                || batch.poc != pu.poc()
                || batch.reset != pu.starts_clvs()
                || batch.references.len() != pu.slices().len()
            {
                return Err(DecodeError::InconsistentPicture);
            }
            while let Some((_, set)) = required.next_if(|(index, _)| *index == i) {
                if !previous.suffix.contains(set) {
                    return Err(DecodeError::MissingReference);
                }
            }
            let mut decode = DecodePlan::select(&picture, batch)?;
            let inter_layer =
                plan_inter_layer(au, &batches[..i], &plans, transition, pu, &mut decode)?;
            let filters = if deblocking::independent(&picture) {
                FilterPlan::Separate
            } else {
                decode.filters
            };
            largest.check(count, config, decode.sampling.shifts(), filters)?;
            plans.push((decode, inter_layer));
        }
        self.last = Some(au.position());
        self.largest = largest;
        if !eob {
            previous.suffix.commit(au.units());
            self.suffix = previous.suffix;
        }
        *picture_index = None;
        Ok(plans)
    }
}

// §8.3.2. Cross-check the selected RPL slot because an indirect ancestor
// can have the same POC and geometry in this AU. Return the earlier PU
// index for an ILRP and None for an ordinary same-layer reference.
fn reference_source<S, T: Copy + Eq>(
    au: &VvcLayeredAccessUnit<S>,
    earlier: &[VvcPictureOutputBatch<T>],
    pu: VvcPictureUnit<'_, S>,
    ilrp_idx: Option<u8>,
    binding: &super::VvcReferenceBinding<T>,
) -> Result<Option<usize>, DecodeError> {
    let VvcReferenceTarget::InterLayer { layer_id, poc } = binding.target else {
        if ilrp_idx.is_some() {
            return Err(DecodeError::MissingReference);
        }
        if !pu.is_independent_layer() {
            if matches!(binding.source, VvcReferenceSource::Generated { .. }) {
                return Err(DecodeError::Unsupported(
                    "generated dependent-layer references",
                ));
            }
            if !matches!(
                (binding.target, binding.source),
                (VvcReferenceTarget::ShortTerm(target), VvcReferenceSource::Picture { poc, .. })
                    if target == poc && poc != pu.poc()
            ) {
                return Err(DecodeError::MissingReference);
            }
        }
        return Ok(None);
    };
    let VvcReferenceSource::Picture {
        id,
        poc: source_poc,
    } = binding.source
    else {
        return Err(DecodeError::MissingReference);
    };
    let direct = ilrp_idx
        .and_then(|index| pu.direct_reference(index))
        .ok_or(DecodeError::MissingReference)?;
    if direct.layer_id != layer_id || poc != source_poc || poc != pu.poc() {
        return Err(DecodeError::MissingReference);
    }
    let source = earlier
        .iter()
        .position(|s| {
            s.id == id && s.layer_id == layer_id && s.batch.poc == poc && !s.batch.skipped_rasl
        })
        .ok_or(DecodeError::MissingReference)?;
    let lower = au.pictures().nth(source).expect("earlier PU");
    let scale = pu
        .config()
        .reference_geometry()
        .reference_scale(lower.config().reference_geometry(), true)?;
    if binding.scale != Some(scale) {
        return Err(DecodeError::InconsistentPicture);
    }
    Ok(Some(source))
}

struct InterLayer {
    index: usize,
    temporal: ColMotion,
}

#[derive(PartialEq, Eq)]
enum ColMotion {
    Unused,
    Native,
    ShortTerm(NativeStrps),
    Projected,
}

// Every active ILRP names one direct layer at the current AU's POC.
// The plan checks the source PU separately, including repeated entries.
#[cfg(feature = "decode")]
pub(super) fn active_ilrp_poc<T>(refs: &crate::output::VvcSliceReferences<T>) -> Option<i32> {
    refs.lists.iter().flatten().find_map(|r| match r.target {
        VvcReferenceTarget::InterLayer { poc, .. } if r.active => Some(poc),
        _ => None,
    })
}

// §§8.5.2.12 and 8.5.6.3.1. The resampler maps sample positions
// into the base picture. ColPic exports its own 4×4 grid. With no
// temporal candidate or local reference the sampler cannot project
// motion. It checks every scaled inter CU before rewriting samples.
pub(super) fn resampled_ilrp_field<S, T>(
    picture: &crate::access::CodedPicture<'_, S>,
    refs: &[crate::output::VvcSliceReferences<T>],
) -> bool {
    let [slice] = refs else { return false };
    let active = || slice.lists.iter().flatten().filter(|r| r.active);
    picture.picture_header().ph_temporal_mvp_enabled_flag != Some(true)
        && picture.config().picture().tile_count() == 1
        && picture.config().sequence().subpictures.is_none()
        && active().next().is_some()
        && active().all(|r| {
            matches!(r.target, VvcReferenceTarget::InterLayer { .. })
                && matches!(r.source, VvcReferenceSource::Picture { .. })
                && r.scale.is_some_and(|s| s.constraints_active)
        })
}

pub(super) fn direct_tools<S>(pu: &crate::access::CodedPicture<'_, S>) -> bool {
    direct_layout(pu) && !pu.config().sequence().sps_smvd_enabled_flag
}

fn direct_layout<S>(pu: &crate::access::CodedPicture<'_, S>) -> bool {
    colpic_layout(pu) && pu.slices()[0].slice_type() == crate::access::VvcSliceType::B
}

// The collocated picture may have been predicted using L0 alone.
// Keep the direct and mixed RPR paths restricted to B slices.
fn colpic_layout<S>(pu: &crate::access::CodedPicture<'_, S>) -> bool {
    use crate::access::VvcSliceType;

    let config = pu.config();
    let seq = config.sequence();
    pu.slices().len() == 1
        && config.picture().tile_count() == 1
        && seq.subpictures.is_none()
        && seq.prefix.sps_chroma_format_idc == crate::VvcChromaFormat::Yuv420
        && matches!(
            pu.slices()[0].slice_type(),
            VvcSliceType::P | VvcSliceType::B
        )
        && !config.picture().pps_ref_wraparound_enabled_flag
        && !seq.sps_ibc_enabled_flag
}

// §§7.4.8 (139), 8.3.2–3. An inactive STRP can preserve a DPB
// entry for a later picture or be missing. It cannot supply motion.
// Check the selected RPL against its committed output-order bindings.
pub(super) fn active_with_strp_tails<'a, S, T>(
    picture: &crate::access::CodedPicture<'_, S>,
    refs: &'a crate::output::VvcSliceReferences<T>,
) -> Option<[&'a [super::VvcReferenceBinding<T>]; 2]> {
    let [slice] = picture.slices() else {
        return None;
    };
    let lists = slice.reference_lists(picture.picture_header());
    let prefix = |list: usize| {
        let bindings = &refs.lists[list];
        let count = slice.active_counts()[list];
        // Even a nonempty L1 is wholly inactive on a P slice.
        let used = list == 0 || slice.slice_type() == crate::access::VvcSliceType::B;
        let selected = lists
            .get(list)?
            .selected(picture.config().sequence(), list)?;
        if (count > 0) != used || bindings.len() != selected.entries.len() {
            return None;
        }
        let active = super::active_bindings(bindings, count).ok()?;
        for (entry, binding) in selected.entries.iter().zip(bindings).skip(active.len()) {
            if entry.ilrp_idx.is_some()
                || entry.st_ref_pic_flag == Some(false)
                || !matches!(binding.target, VvcReferenceTarget::ShortTerm(_))
            {
                return None;
            }
        }
        Some(active)
    };
    Some([prefix(0)?, prefix(1)?])
}

// §§8.3.5 and 7.3.11.5. A B slice can code sym_mvd_flag only
// when active STRPs in opposite lists bracket its POC, in either
// order. An ILRP at the current POC cannot supply either side.
fn sym_mvd_absent<S, T>(
    picture: &crate::access::CodedPicture<'_, S>,
    active: [&[super::VvcReferenceBinding<T>]; 2],
    poc: i32,
) -> bool {
    use std::cmp::Ordering::{Greater, Less};

    let has_strp = |list: usize, side| {
        active[list]
            .iter()
            .any(|r| matches!(r.target, VvcReferenceTarget::ShortTerm(p) if p.cmp(&poc) == side))
    };
    !picture.config().sequence().sps_smvd_enabled_flag
        || ![Less, Greater]
            .into_iter()
            .any(|side| has_strp(0, side) && has_strp(1, side.reverse()))
}

// §§8.3.2, 8.5.2.11 and 8.5.5.3. Temporal merge and SbCol use
// slot zero of each list, one native STRP and one ILRP. Later
// slots can repeat either source or select another picture. At most
// one of the two direct layers can require resampling here.
// The plan checks ColPic's exact source and field before
// choosing native motion or the single-source projection path.
// AMVP and weighting use each CU's actual slot (§8.5.6.6.3).
pub(super) fn mixed_prediction_lists<S, T>(
    picture: &crate::access::CodedPicture<'_, S>,
    refs: &crate::output::VvcSliceReferences<T>,
    sampling: &super::Sampling,
) -> bool {
    let Some(active @ [[a, ..], [b, ..]]) = active_with_strp_tails(picture, refs) else {
        return false;
    };
    let (direct, poc) = match (a.target, b.target) {
        (VvcReferenceTarget::ShortTerm(_), VvcReferenceTarget::InterLayer { poc, .. }) => (b, poc),
        (VvcReferenceTarget::InterLayer { poc, .. }, VvcReferenceTarget::ShortTerm(_)) => (a, poc),
        _ => return false,
    };
    let slot = picture.slices()[0].collocated_reference(picture.picture_header());
    let Some(leading_scale) = direct.scale else {
        return false;
    };
    // §§8.3.6 and 8.5.6.3.1. The walker can distinguish
    // a translated ILRP and a native ILRP at the same POC.
    // Check the active sources independently of ColPic, which
    // may be an STRP or absent. The plan verifies both bindings.
    let translated_base = matches!(
        sampling,
        super::Sampling::PerSample(super::RowSyntax::Walker)
    ) && active.into_iter().flatten().any(|r| {
        matches!(r.target, VvcReferenceTarget::InterLayer { .. })
            && r.scale.is_some_and(|s| !s.constraints_active)
    });
    if leading_scale.constraints_active && leading_scale.translation.is_some() && !translated_base {
        return false;
    }
    // §§8.3.6 and 8.5.2.12. Every active STRP contributes to
    // NoBackwardPredFlag. All ILRPs share the AU's POC and LT
    // marking. Layered preflight checks their distinct source IDs.
    active.into_iter().flatten().all(|r| {
        let VvcReferenceSource::Picture { poc: actual, .. } = r.source else {
            return false;
        };
        if r.target == direct.target {
            actual == poc && r.scale == direct.scale
        } else if let VvcReferenceTarget::InterLayer { poc: lower, .. } = r.target {
            // §§8.3.2 and 8.5.6.3.1. At most one direct source may
            // require resampling. It need not occupy slot zero.
            actual == poc
                && lower == poc
                && r.scale.is_some_and(|s| {
                    !s.constraints_active
                        || (!leading_scale.constraints_active
                            && (s.translation.is_none() || translated_base))
                })
        } else {
            matches!(r.target, VvcReferenceTarget::ShortTerm(_))
                && super::same_layer_poc(picture.config(), poc, r).is_ok()
                && r.scale.is_some_and(|s| !s.constraints_active)
        }
    }) && direct_layout(picture)
        && sym_mvd_absent(picture, active, poc)
        && (slot.is_none() || picture.config().sequence().sps_affine_enabled_flag)
        && super::check_collocated_reference(slot, refs).is_ok()
}

// §8.3.2, Note 2. Within and across lists, repeated active targets
// must resolve to the same coded picture and geometry. An ID cannot
// stand for two different pictures in the same prediction.
pub(super) fn consistent_sources<T: Copy + Eq>(
    refs: &crate::output::VvcSliceReferences<T>,
) -> bool {
    let slots = refs.lists.iter().flatten().filter(|r| r.active);
    for (index, r) in slots.clone().enumerate() {
        let Some(id) = r.source.id() else {
            return false;
        };
        if slots
            .clone()
            .take(index)
            .any(|other| other != r && (other.target == r.target || other.source.id() == Some(id)))
        {
            return false;
        }
    }
    true
}

// §7.4.8, Eq. (139). The parsed active prefixes have at most 15
// entries each. Retain only their POCs, in the original slot order.
pub(super) type NativeStrps = [Box<[i32]>; 2];

// §§8.3.2 and 8.5.2.12. Record the producing slice's binding.
// An absent long-term mark alone cannot identify an STRP.
// The native decoder resolves §8.3.5 symmetric indices in the field.
// Preserve the actual slots here, including repeated STRPs. Mixed
// prediction still checks SMVD before decoding its own slice.
pub(super) fn native_strps<T, R: Copy + Eq>(
    au: &crate::access::CodedPicture<'_, T>,
    batch: &super::VvcOutputBatch<R>,
) -> Option<NativeStrps> {
    if !colpic_layout(au) {
        return None;
    }
    let [refs] = batch.references.as_slice() else {
        return None;
    };
    let slice = &au.slices()[0];
    let active = active_with_strp_tails(au, refs)?;
    // §7.4.8. The producer's ColPic index is independent of each
    // block's ref_idx_lX. Check the selected slot with its source ID.
    let collocated = match slice.collocated_reference(au.picture_header()) {
        None => None,
        Some((list, index)) => Some(active[list].get(index)?.source),
    };
    if refs.collocated != collocated || !consistent_sources(refs) {
        return None;
    }
    for r in active.into_iter().flatten() {
        // §8.5.2.12 (598)–(605). A decoded STRP can follow
        // ColPic in output order. Keep its signed temporal distance.
        super::same_layer_poc(au.config(), batch.poc, r).ok()?;
        if !matches!(r.target, VvcReferenceTarget::ShortTerm(_))
            || r.scale.is_none_or(|s| s.constraints_active)
        {
            return None;
        }
    }
    let pocs = |entries: &[super::VvcReferenceBinding<R>]| {
        entries
            .iter()
            .map(|r| r.source.poc())
            .collect::<Option<_>>()
    };
    Some([pocs(active[0])?, pocs(active[1])?])
}

// §§8.3.2–3. The output-order DPB resolved each same-layer ID and
// full POC before preflight. Both layers must use the same STRP POC.
fn check_mixed_strps<T: Copy + Eq>(
    earlier: &[VvcPictureOutputBatch<T>],
    consumer: &VvcPictureOutputBatch<T>,
    base: &super::VvcReferenceBinding<T>,
) -> Result<(), DecodeError> {
    let mut local = consumer.batch.references[0]
        .lists
        .iter()
        .flatten()
        .filter(|r| r.active && matches!(r.target, VvcReferenceTarget::ShortTerm(_)));
    let upper = local.next().ok_or(DecodeError::MissingReference)?;
    if upper.target != base.target || local.any(|r| r.target != base.target) {
        return Err(DecodeError::Unsupported("inter-layer collocated picture"));
    }
    // Use the marking immediately before this PU. At EOB the consumer's
    // transition has already drained the DPB, including the producer.
    let retained = &earlier.last().expect("earlier ColPic").retained_references;
    for binding in [base, upper] {
        let id = binding.source.id().ok_or(DecodeError::MissingReference)?;
        if !retained.contains(&(id, false)) {
            return Err(DecodeError::MissingReference);
        }
    }
    Ok(())
}

// §§8.3.2–3. Both lists may repeat an earlier PU or select different
// ones at the same POC. Coalesce the borrowed surfaces by PU only.
// The original lists retain their order, multiplicity and active slots.
fn plan_inter_layer<S, T: Copy + Eq>(
    au: &VvcLayeredAccessUnit<S>,
    earlier: &[VvcPictureOutputBatch<T>],
    plans: &[(DecodePlan, Vec<InterLayer>)],
    transition: &VvcPictureOutputBatch<T>,
    pu: VvcPictureUnit<'_, S>,
    decode: &mut DecodePlan,
) -> Result<Vec<InterLayer>, DecodeError> {
    let mut selected = Vec::<InterLayer>::new();
    let mut local = false;
    let batch = &transition.batch;
    for (slice, refs) in pu.slices().iter().zip(&batch.references) {
        super::visit_active_references(
            pu.config(),
            pu.picture_header(),
            slice,
            refs,
            |ilrp_idx, binding| {
                let Some(source) = reference_source(au, earlier, pu, ilrp_idx, binding)? else {
                    local |= !pu.is_independent_layer();
                    return Ok(());
                };
                if !selected.iter().any(|entry| entry.index == source) {
                    selected.push(InterLayer {
                        index: source,
                        temporal: ColMotion::Unused,
                    });
                }
                Ok(())
            },
        )?;
    }
    let temporal = pu.picture_header().ph_temporal_mvp_enabled_flag == Some(true);
    let multiple = selected.len() > 1;
    let pair = selected.len() == 2;
    // §§7.4.8 and 8.3.3. Both lists can select different pictures at
    // the same POC. The walker and the sampler keep each original slot.
    let config = pu.config();
    let seq = config.sequence();
    let direct = !local && direct_tools(&pu.coded_picture());
    // §§8.3.6 and 8.5.6.6. Native prediction selects ColPic by
    // its signalled slot below. The weight tables remain indexed by
    // each CU's final slots, including after temporal derivation.
    let native = direct
        && decode.sampling.unshifted()
        && (!config.picture().pps_weighted_bipred_flag || pair);
    // §8.5.6.3.1. Per-sample prediction resolves each source by layer
    // and POC. Never share adjusted planes keyed only by POC, or admit
    // a shifted unit-ratio slot alongside a scaled one. With TMVP,
    // §7.4.8 still requires the selected ColPic to be native below.
    let sampled = matches!(
        decode.sampling,
        super::Sampling::PerSample(super::RowSyntax::Walker)
    );
    let resampled = direct
        && pair
        && sampled
        && batch.references[0]
            .lists
            .iter()
            .flatten()
            .filter(|r| r.active)
            .all(|r| {
                r.scale
                    .is_some_and(|s| !s.constraints_active || s.translation.is_none())
            });
    let mixed =
        local && pair && (sampled || decode.sampling.unshifted()) && decode.mixed_prediction_lists;
    if multiple && !native && !resampled && !mixed {
        return Err(DecodeError::Unsupported(
            "multiple inter-layer prediction tools",
        ));
    }
    if !pu.is_independent_layer() {
        // §§7.4.8 and 8.3.6. A different slot can name ColPic in each
        // slice. Use the signalled slot and its exact bound source.
        for (slice, refs) in pu.slices().iter().zip(&batch.references) {
            let Some((list, index)) = slice.collocated_reference(pu.picture_header()) else {
                if refs.collocated.is_some() {
                    return Err(DecodeError::MissingReference);
                }
                continue;
            };
            let col = refs.lists[list]
                .get(index)
                .filter(|r| r.active && Some(r.source) == refs.collocated)
                .ok_or(DecodeError::MissingReference)?;
            if col.scale.is_none_or(|s| s.constraints_active) {
                return Err(DecodeError::InconsistentPicture);
            }
            if !selected.is_empty() {
                if let VvcReferenceTarget::InterLayer { layer_id, .. } = col.target {
                    // reference_source checked this slot's id, layer and POC.
                    // Other direct layers in the same AU share the POC.
                    let source = selected
                        .iter_mut()
                        .find(|s| earlier[s.index].layer_id == layer_id)
                        .ok_or(DecodeError::MissingReference)?;
                    let picture = au.pictures().nth(source.index).expect("earlier PU");
                    if !pu
                        .config()
                        .reference_geometry()
                        .collocated_compatible(picture.config().reference_geometry())
                    {
                        return Err(DecodeError::InconsistentPicture);
                    }
                    // §§8.3.3 and 8.5.2.12. Every ILRP requests long-term
                    // motion. Keep TMVP signalled, but omit ColPic's field
                    // when all its active references are short-term (or
                    // absent). Both LTRPs and ILRPs can supply a candidate.
                    let lower = &earlier[source.index].batch.references;
                    let active = || {
                        lower
                            .iter()
                            .flat_map(|r| r.lists.iter().flatten())
                            .filter(|r| r.active)
                    };
                    if !local
                        && active().all(|r| matches!(r.target, VvcReferenceTarget::ShortTerm(_)))
                    {
                        continue;
                    }
                    // §§8.3.3 and 8.5.2.12. An independent ColPic can
                    // supply the current STRP even though ColPic itself is
                    // an ILRP. Use the slot selected by §8.3.6, which can
                    // name the only direct layer or either of two. Check
                    // the producer's own STRP before borrowing its grid.
                    if decode.mixed_prediction_lists
                        && decode.sampling.unshifted()
                        && picture.is_independent_layer()
                        && plans[source.index].0.sampling.unshifted()
                        && direct_tools(&picture.coded_picture())
                        && picture.picture_header().ph_temporal_mvp_enabled_flag != Some(true)
                        && let Some(base) = active().next()
                        && active().all(|r| r == base)
                        && let Some(pocs) =
                            native_strps(&picture.coded_picture(), &earlier[source.index].batch)
                    {
                        check_mixed_strps(earlier, transition, base)?;
                        source.temporal = ColMotion::ShortTerm(pocs);
                        continue;
                    }
                    // §§8.5.2.11–12 and 8.5.5.3–4. Require an original,
                    // unscaled field with only real long-term references.
                    // The walker checks each selected list's marking during
                    // temporal and subblock candidate derivation.
                    // §8.5.5.9 derives PROF from each current reference.
                    // The mixed-tool check below applies the picture's
                    // constraints after the ColPic field has been bound.
                    let sole = local
                        && !multiple
                        && decode.mixed_prediction_lists
                        && decode.sampling.unshifted();
                    if (native || resampled || mixed || sole)
                        && lower.len() == 1
                        && picture.config().picture().tile_count() == 1
                    {
                        // §§8.3.3 and 8.5.2.12. All active slots of a
                        // mixed prediction's dependent ColPic must name
                        // one checked base ILRP. With two direct layers
                        // the consumer must bind that base too. With only
                        // ColPic, use its own binding and native LT marks.
                        // §§8.3.5 and 7.3.11.5. Neither list can select
                        // a symmetric STRP, so sym_mvd_flag is absent
                        // even when the producer enables SMVD.
                        let single = plans[source.index].1.len() == 1;
                        let base_ilrp = (mixed || sole)
                            && single
                            && direct_layout(&picture.coded_picture())
                            && picture.picture_header().ph_temporal_mvp_enabled_flag != Some(true)
                            && active().next().is_some_and(|base| {
                                matches!(base.target, VvcReferenceTarget::InterLayer { .. })
                                    && (sole || refs.lists.iter().any(|list| list.contains(base)))
                                    && active().all(|r| r == base)
                            });
                        let unshifted = (!(mixed || sole) || base_ilrp)
                            && plans[source.index].0.sampling.unshifted()
                            && active().all(|r| {
                                (r.target.long_term()
                                    || matches!(r.target, VvcReferenceTarget::InterLayer { .. }))
                                    && r.source.id().is_some()
                                    && r.scale.is_some_and(|s| !s.constraints_active)
                            });
                        // §8.5.6.3.1 scales positions inside the producer's
                        // base picture. The exported grid stays in ColPic
                        // coordinates (§8.5.2.12). At unit ratios the
                        // walker can instead prefix edge samples on a
                        // single base surface at the current POC. The
                        // shift changes neither the grid nor its LT marks.
                        let allow_scaled = if sole {
                            base_ilrp
                                && match &plans[source.index].0.sampling {
                                    super::Sampling::PerSample(super::RowSyntax::Walker) => true,
                                    super::Sampling::Uniform(shifts) => {
                                        matches!(shifts.as_slice(), [s] if s.poc == batch.poc)
                                    }
                                    _ => false,
                                }
                        } else {
                            !multiple || resampled || base_ilrp
                        };
                        if unshifted
                            || (allow_scaled
                                && single
                                && resampled_ilrp_field(&picture.coded_picture(), lower))
                        {
                            source.temporal = ColMotion::Native;
                            continue;
                        }
                    }
                    // Only the single-source sampler can project the
                    // checked ILRPs and STRPs of a dependent layer.
                    if multiple || picture.is_independent_layer() {
                        return Err(DecodeError::Unsupported("inter-layer collocated picture"));
                    }
                    if lower.len() != 1 {
                        return Err(DecodeError::Unsupported("multi-slice inter-layer ColPic"));
                    }
                    // Remaining dependent fields need the projection
                    // path's own slot correction.
                    decode.mixed_prediction_lists = false;
                    source.temporal = ColMotion::Projected;
                }
                if seq.subpictures.is_some()
                    || pu.config().picture().tile_count() != 1
                    || slice.slice_type() != crate::access::VvcSliceType::B
                {
                    return Err(DecodeError::Unsupported(
                        "mixed inter-layer temporal MVP tools",
                    ));
                }
            }
            for entry in refs.lists.iter().flatten().filter(|e| e.active) {
                diff_pic_order_cnt(
                    batch.poc,
                    entry.source.poc().ok_or(DecodeError::MissingReference)?,
                )?;
            }
        }
    }
    if (!selected.is_empty() && local)
        || matches!(selected.as_slice(), [source] if source.temporal == ColMotion::Projected)
    {
        if local
            && batch
                .references
                .iter()
                .any(|refs| !consistent_sources(refs))
        {
            return Err(DecodeError::MissingReference);
        }
        // A mixed RPL can contain opposite-side STRPs. Keep the
        // DMVR/BDOF checks even when two ILRPs are also active.
        // Never disable wraparound on a native PU.
        if pu.config().picture().pps_ref_wraparound_enabled_flag
            || (local
                && !super::mixed_references_supported(
                    &pu.coded_picture(),
                    batch,
                    &decode.sampling,
                    decode.mixed_prediction_lists,
                ))
        {
            return Err(DecodeError::Unsupported(
                "mixed inter-layer prediction tools",
            ));
        }
        if !decode.sampling.resamples()
            && (temporal || pu.config().sequence().sps_mmvd_enabled_flag)
            && pu
                .slices()
                .iter()
                .any(|s| s.slice_type() == crate::access::VvcSliceType::B)
        {
            // §§8.5.2.7 and 8.5.2.11 need the actual reference slots,
            // including prerequisites decoded without a block map. With
            // native geometry the sampler verifies the corrected motion
            // and keeps the walker's prediction when it already incorporates
            // the selected tools. Affine refinement is checked per list.
            if !decode.sampling.shifts().is_empty() || pu.config().sequence().subpictures.is_some()
            {
                return Err(DecodeError::Unsupported(if temporal {
                    "mixed inter-layer temporal MVP tools"
                } else {
                    "mixed inter-layer MMVD"
                }));
            }
            // The subset reader requires an independent layer.
            let rows = super::RowSyntax::Walker;
            decode.filters = super::check_resampling(&pu.coded_picture(), rows)?;
            decode.sampling = super::Sampling::PerSample(rows);
        }
    }
    Ok(selected)
}

#[cfg(feature = "decode")]
enum ColPicBindings<'a> {
    NativeStrps(&'a NativeStrps),
    InterLayer(&'a crate::output::VvcSliceReferences<u64>, &'a ColMotion),
}

// §§8.3.3 and 8.5.2.12. A reference at ColPic's own POC must be
// an ILRP. An independent ColPic can also reference an LTRP at a
// different POC. Check the actual slot and the native field's marking
// before allowing the walker to read the stored motion.
#[cfg(feature = "decode")]
pub(super) fn check_temporal_field(
    field: &oxideav_h266::inter::MotionField,
    col_poc: i32,
    size: (u32, u32),
) -> Result<(), DecodeError> {
    validate_temporal_field(field, col_poc, size, None)
}

#[cfg(feature = "decode")]
fn validate_temporal_field(
    field: &oxideav_h266::inter::MotionField,
    col_poc: i32,
    (width, height): (u32, u32),
    refs: Option<ColPicBindings<'_>>,
) -> Result<(), DecodeError> {
    // The exported motion grid has one entry per 4×4 luma block.
    let (cols, rows) = (width.div_ceil(4), height.div_ceil(4));
    if (field.blocks_w, field.blocks_h) != (cols, rows)
        || field.field.len() as u64 != u64::from(cols) * u64::from(rows)
        || field.ref_pocs.len() != field.field.len()
    {
        return Err(DecodeError::InconsistentPicture);
    }
    if let Some(ColPicBindings::NativeStrps(pocs)) = refs
        && (pocs.iter().any(|list| list.contains(&col_poc)) || !field.long_term_pocs().is_empty())
    {
        return Err(DecodeError::InconsistentPicture);
    }
    for (cell, &(l0, l1)) in field.field.iter().zip(&field.ref_pocs) {
        if !cell.available || !cell.mode_inter {
            continue;
        }
        for (list, used, index, poc) in [
            (0, cell.pred_flag_l0, cell.ref_idx_l0, l0),
            (1, cell.pred_flag_l1, cell.ref_idx_l1, l1),
        ] {
            if used {
                // This valid §8.3.1 value also represents an unresolved
                // list entry in the exported motion field.
                if poc == i32::MIN {
                    return Err(DecodeError::Unsupported(
                        "ambiguous collocated reference POC",
                    ));
                }
                diff_pic_order_cnt(col_poc, poc)?;
                // The second list selection is the collocated block's own
                // reference. Its slot was bound to an exact PU by the plan.
                if let Some(ColPicBindings::NativeStrps(pocs)) = refs
                    && pocs[list].get(index as usize) != Some(&poc)
                {
                    return Err(DecodeError::MissingReference);
                }
                if let Some(ColPicBindings::InterLayer(refs, motion)) = refs {
                    let binding = refs.lists[list]
                        .get(index as usize)
                        .filter(|r| r.active && r.source.poc() == Some(poc))
                        .ok_or(DecodeError::MissingReference)?;
                    if matches!(binding.target, VvcReferenceTarget::InterLayer { .. })
                        != (poc == col_poc)
                        || (*motion == ColMotion::Native && !field.is_long_term(poc))
                    {
                        return Err(DecodeError::InconsistentPicture);
                    }
                }
            }
        }
    }
    Ok(())
}

#[cfg(all(test, feature = "decode"))]
#[test]
fn an_inter_layer_field_must_resolve_the_blocks_own_list_and_slot() {
    use crate::output::{VvcReferenceBinding, VvcSliceReferences};
    use oxideav_h266::inter::MotionField;

    let mut field = MotionField::new(4, 4);
    let cell = &mut field.field[0];
    cell.available = true;
    cell.mode_inter = true;
    cell.pred_flag_l0 = true;
    cell.pred_flag_l1 = true;
    cell.ref_idx_l0 = 0;
    cell.ref_idx_l1 = 1;
    field.ref_pocs = vec![(1, 2)];
    let binding = |target, id, poc| VvcReferenceBinding {
        target,
        source: VvcReferenceSource::Picture { id, poc },
        active: true,
        scale: None,
    };
    let local = binding(VvcReferenceTarget::ShortTerm(1), 4, 1);
    let lower = binding(
        VvcReferenceTarget::InterLayer {
            layer_id: VvcLayerId::BASE,
            poc: 2,
        },
        6,
        2,
    );
    let mut refs = VvcSliceReferences {
        lists: [vec![local], vec![local, lower]],
        collocated: None,
    };
    let check = |refs: &VvcSliceReferences<u64>| {
        validate_temporal_field(
            &field,
            2,
            (4, 4),
            Some(ColPicBindings::InterLayer(refs, &ColMotion::Projected)),
        )
    };
    check(&refs).unwrap();
    // The slots and POCs resolve, but this export has no LT marking.
    let mut long_term = refs.clone();
    for list in &mut long_term.lists {
        list[0].target = VvcReferenceTarget::LongTerm(1);
    }
    assert!(matches!(
        validate_temporal_field(
            &field,
            2,
            (4, 4),
            Some(ColPicBindings::InterLayer(&long_term, &ColMotion::Native))
        ),
        Err(DecodeError::InconsistentPicture)
    ));
    refs.lists[1].swap(0, 1);
    assert!(matches!(check(&refs), Err(DecodeError::MissingReference)));
    refs.lists[1][1] = lower;
    refs.lists[1][1].active = false;
    assert!(matches!(check(&refs), Err(DecodeError::MissingReference)));
    refs.lists[1][1] = binding(VvcReferenceTarget::ShortTerm(2), 6, 2);
    assert!(matches!(
        check(&refs),
        Err(DecodeError::InconsistentPicture)
    ));
    refs.lists[1].truncate(1);
    assert!(matches!(check(&refs), Err(DecodeError::MissingReference)));
}

#[cfg(all(test, feature = "decode"))]
#[test]
fn each_native_colpic_slot_must_match_its_own_short_term_poc() {
    use oxideav_h266::inter::MotionField;

    let mut field = MotionField::new(4, 4);
    let cell = &mut field.field[0];
    cell.available = true;
    cell.mode_inter = true;
    cell.pred_flag_l0 = true;
    cell.pred_flag_l1 = true;
    cell.ref_idx_l0 = 0;
    cell.ref_idx_l1 = 0;
    let check = |f: &MotionField, pocs: &NativeStrps| {
        validate_temporal_field(f, 2, (4, 4), Some(ColPicBindings::NativeStrps(pocs)))
    };
    let single: NativeStrps = [Box::new([0]), Box::new([1])];
    let both: NativeStrps = [Box::new([0, 1]), Box::new([1, 0])];
    field.ref_pocs = vec![(0, 1)];
    check(&field, &single).unwrap();
    check(&field, &both).unwrap();
    for list in [0, 1] {
        let mut same = both.clone();
        same[list][1] = 2;
        assert!(matches!(
            check(&field, &same),
            Err(DecodeError::InconsistentPicture)
        ));
        let cell = &mut field.field[0];
        cell.ref_idx_l0 = i32::from(list == 0);
        cell.ref_idx_l1 = i32::from(list == 1);
        assert!(matches!(
            check(&field, &single),
            Err(DecodeError::MissingReference)
        ));
        assert!(matches!(
            check(&field, &both),
            Err(DecodeError::MissingReference)
        ));
    }
    field.field[0].ref_idx_l0 = 1;
    field.ref_pocs[0] = (1, 0);
    check(&field, &both).unwrap();
    // L0[1] can lie on the other side of ColPic in output order.
    // The exported POC must still match the slot and fit DiffPicOrderCnt.
    let mut later = both.clone();
    later[0][1] = 3;
    field.ref_pocs[0].0 = 3;
    check(&field, &later).unwrap();
    assert!(matches!(
        check(&field, &both),
        Err(DecodeError::MissingReference)
    ));
    later[0][1] = i32::MAX;
    field.ref_pocs[0].0 = i32::MAX;
    assert!(matches!(
        check(&field, &later),
        Err(DecodeError::InconsistentPicture)
    ));
    field.ref_pocs[0].0 = 1;
    for invalid in [-1, 2] {
        field.field[0].ref_idx_l1 = invalid;
        assert!(matches!(
            check(&field, &both),
            Err(DecodeError::MissingReference)
        ));
    }
    field.field[0].pred_flag_l1 = false;
    field.ref_pocs[0].1 = i32::MIN;
    check(&field, &both).unwrap();
    let p_slice: NativeStrps = [Box::new([0, 1]), Box::default()];
    check(&field, &p_slice).unwrap();
    field.field[0].pred_flag_l1 = true;
    field.field[0].ref_idx_l1 = 0;
    field.ref_pocs[0].1 = 1;
    assert!(matches!(
        check(&field, &p_slice),
        Err(DecodeError::MissingReference)
    ));
}

#[cfg(all(test, feature = "decode"))]
#[test]
fn temporal_motion_requires_resolved_per_cell_distances() {
    use oxideav_h266::inter::MotionField;

    let mut field = MotionField::new(8, 4);
    let cell = &mut field.field[1];
    cell.available = true;
    cell.mode_inter = true;
    cell.pred_flag_l1 = true;
    cell.ref_idx_l1 = 0;
    let check = |m: &MotionField| check_temporal_field(m, 2, (8, 4));
    assert!(matches!(
        check(&field),
        Err(DecodeError::InconsistentPicture)
    ));
    field.ref_pocs = vec![(i32::MIN, i32::MIN); 2];
    assert!(matches!(
        check(&field),
        Err(DecodeError::Unsupported(
            "ambiguous collocated reference POC"
        ))
    ));
    // A real ILRP in ColPic (distance zero) is unavailable for STRP
    // prediction. Inactive lists need no resolved POC.
    for poc in [2, 2 - i32::from(i16::MAX), 2 - i32::from(i16::MIN)] {
        field.ref_pocs[1].1 = poc;
        check(&field).unwrap();
    }
    field.ref_pocs[1].1 += 1;
    assert!(matches!(
        check(&field),
        Err(DecodeError::InconsistentPicture)
    ));
    field.field[1].pred_flag_l0 = true;
    field.ref_pocs[1] = (i32::MAX, 1);
    assert!(matches!(
        check(&field),
        Err(DecodeError::InconsistentPicture)
    ));
}

#[cfg(feature = "decode")]
use super::{
    Picture,
    recovery::{Recovery, Stored},
};
#[cfg(feature = "decode")]
use crate::VvcLayerId;
#[cfg(feature = "decode")]
use oxideav_h266::inter::ReferencePicture;
#[cfg(feature = "decode")]
use std::{
    collections::HashMap,
    panic::{AssertUnwindSafe, catch_unwind},
    sync::Arc,
};

/// A failed AU never returns a partial set of pictures. When known, the
/// index identifies the failing PU in `VvcLayeredAccessUnit::pictures`.
#[derive(Debug, thiserror::Error)]
#[error("{source}")]
pub struct LayeredDecodeError {
    /// Zero-based decoding order, including hidden layers. None for AU errors.
    pub picture_index: Option<usize>,
    #[source]
    pub source: DecodeError,
}

/// One continuous OLS. Each layer owns a walker DPB. References between
/// layers borrow a completed picture from the current AU only.
#[cfg(feature = "decode")]
#[derive(Default)]
pub struct LayeredDecoder {
    order: VvcLayeredOutputOrder<u64>,
    history: DecodeHistory,
    layers: HashMap<VvcLayerId, Recovery>,
    serial: u64,
    block_budget: Option<usize>,
}

#[cfg(feature = "decode")]
impl LayeredDecoder {
    /// All output layers in one AU share the CU evidence budget.
    pub fn with_block_maps(max_bytes: usize) -> Self {
        Self {
            block_budget: Some(max_bytes),
            ..Self::default()
        }
    }

    pub fn reset(&mut self) {
        *self = Self {
            block_budget: self.block_budget,
            ..Self::default()
        };
    }

    /// Change OLS or temporal target at a confirmed CVSS, using only the
    /// original sources retained by both projections. Call [Self::reset]
    /// instead after any gap or failed delivery.
    pub fn reselect(&mut self, kept: impl Fn(VvcApsType, u8) -> bool) {
        self.order.reset();
        self.layers.clear();
        self.serial = 0;
        self.history.reselect(kept);
    }

    /// Return PUs in coding order, including hidden reference layers. Only
    /// skipped RASLs return `None`. An error in any PU drops the entire AU
    /// and all prior reference state, even on the last layer.
    pub fn decode<S>(
        &mut self,
        au: &VvcLayeredAccessUnit<S>,
    ) -> Result<Vec<Option<Picture>>, LayeredDecodeError> {
        self.decode_one(au, self.block_budget)
    }

    /// Replay a prerequisite AU without retaining coding-unit evidence.
    pub fn decode_without_block_maps<S>(
        &mut self,
        au: &VvcLayeredAccessUnit<S>,
    ) -> Result<Vec<Option<Picture>>, LayeredDecodeError> {
        self.decode_one(au, None)
    }

    fn decode_one<S>(
        &mut self,
        au: &VvcLayeredAccessUnit<S>,
        budget: Option<usize>,
    ) -> Result<Vec<Option<Picture>>, LayeredDecodeError> {
        let mut picture_index = None;
        catch_unwind(AssertUnwindSafe(|| {
            self.reconstruct(au, budget, &mut picture_index)
        }))
        .unwrap_or(Err(DecodeError::BackendFailure))
        .map_err(|source| {
            self.reset();
            LayeredDecodeError {
                picture_index,
                source,
            }
        })
    }

    fn reconstruct<S>(
        &mut self,
        au: &VvcLayeredAccessUnit<S>,
        mut budget: Option<usize>,
        picture_index: &mut Option<usize>,
    ) -> Result<Vec<Option<Picture>>, DecodeError> {
        if !au.starts_cvs() && self.history.last.as_ref().is_none_or(|p| !au.follows(p)) {
            return Err(DecodeError::MissingReference);
        }
        let start = self.serial;
        self.serial = self
            .serial
            .checked_add(au.pictures().len() as u64)
            .ok_or(DecodeError::Limit)?;
        let ids = (start..self.serial).collect::<Vec<_>>();
        let batches = self.order.observe_au(au, &ids)?;
        let plans = self.history.plan(au, &batches, picture_index)?;
        if au.starts_cvs() {
            self.layers.clear();
        }
        let mut output: Vec<Option<Picture>> = Vec::with_capacity(batches.len());
        for ((pu, transition), (decode, sources)) in au.pictures().zip(&batches).zip(plans) {
            *picture_index = Some(output.len());
            let layer = pu.layer_id();
            if transition.batch.reset {
                self.layers.insert(layer, Recovery::default());
            }
            let inter_layer = sources
                .into_iter()
                .filter(|_| !transition.batch.skipped_rasl)
                .map(|source| {
                    let i = source.index;
                    let pic = output[i].as_ref().ok_or(DecodeError::MissingReference)?;
                    let lower = au.pictures().nth(i).expect("earlier PU");
                    let motion_field = if source.temporal != ColMotion::Unused {
                        // This must be the field retained with this AU's actual
                        // frame. The base and every ancestor share its POC.
                        let field = self
                            .layers
                            .get(&lower.layer_id())
                            .and_then(|r| r.retained(pic.poc()))
                            .filter(|r| Arc::ptr_eq(&r.picture.frame, &pic.decoded.frame))
                            .and_then(|r| r.picture.motion_field.as_ref())
                            .ok_or(DecodeError::MissingReference)?;
                        let bindings = match &source.temporal {
                            ColMotion::ShortTerm(pocs) => ColPicBindings::NativeStrps(pocs),
                            _ => ColPicBindings::InterLayer(
                                &batches[i].batch.references[0],
                                &source.temporal,
                            ),
                        };
                        validate_temporal_field(
                            field,
                            pic.poc(),
                            pu.config().reference_geometry().coded_size(),
                            Some(bindings),
                        )?;
                        Some(Arc::clone(field))
                    } else {
                        None
                    };
                    Ok::<_, DecodeError>(Stored {
                        layer_id: lower.layer_id(),
                        native_strps: match source.temporal {
                            ColMotion::ShortTerm(pocs) => Some(pocs),
                            _ => None,
                        },
                        origin: lower.config().reference_geometry().scaling_origin(),
                        picture: ReferencePicture {
                            poc: pic.poc(),
                            frame: Arc::clone(&pic.decoded.frame),
                            motion_field,
                        },
                    })
                })
                .collect::<Result<Vec<_>, _>>()?;
            let recovery = self
                .layers
                .get_mut(&layer)
                .ok_or(DecodeError::MissingReference)?;
            if transition.batch.skipped_rasl {
                recovery.retain(&transition.batch);
                output.push(None);
                continue;
            }
            if !pu.is_independent_layer()
                && let Some(VvcReferenceSource::Picture { poc, .. }) = transition
                    .batch
                    .references
                    .iter()
                    .find_map(|s| s.collocated)
                && poc != pu.poc()
            {
                let col = recovery
                    .retained(poc)
                    .ok_or(DecodeError::MissingReference)?;
                let field = col
                    .picture
                    .motion_field
                    .as_deref()
                    .ok_or(DecodeError::MissingReference)?;
                validate_temporal_field(
                    field,
                    poc,
                    pu.config().reference_geometry().coded_size(),
                    col.native_strps.as_ref().map(ColPicBindings::NativeStrps),
                )?;
            }
            let picture = recovery.decode(
                &pu.coded_picture(),
                &transition.batch,
                &inter_layer,
                &decode,
                budget.filter(|_| pu.is_output_layer()),
            )?;
            if let Some(bytes) = &mut budget
                && let Ok(map) = picture.block_map()
            {
                *bytes = bytes
                    .checked_sub(map.retained_bytes())
                    .ok_or(DecodeError::Limit)?;
            }
            output.push(Some(picture));
        }
        *picture_index = None;
        if au
            .units()
            .last()
            .is_some_and(|(n, _)| n.header().nal_unit_type == VvcNaluType::EobNut)
        {
            self.layers.clear();
        }
        Ok(output)
    }
}
