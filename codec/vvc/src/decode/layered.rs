//! Reconstruction in picture-unit order within a selected OLS. Reference
//! marking and the source of each ILRP come from the same committed AU as
//! the slice data. No independent-layer bitstream is synthesized.
use super::{
    DecodeError, DecodePath, DecodePlan, FilterPlan, SampleCount, VvcReferenceSource,
    VvcReferenceTarget, check_limits, deblocking, walker_sequence,
};
use crate::{
    VvcAssemblyPosition, VvcNaluType,
    access::{VvcLayeredAccessUnit, VvcPictureUnit},
    output::VvcPictureOutputBatch,
};

/// Preflight an OLS without linking the pixel backend or retaining samples.
/// Use the complete result of `VvcLayeredOutputOrder::observe_au`. A failure
/// invalidates all layers until the next CVSS.
#[derive(Debug, Clone, Default)]
pub struct LayeredDecodeSupport {
    last: Option<VvcAssemblyPosition>,
    largest: SampleCount,
}

impl LayeredDecodeSupport {
    pub fn advance<S, T: Copy + Eq>(
        &mut self,
        au: &VvcLayeredAccessUnit<S>,
        batches: &[VvcPictureOutputBatch<T>],
    ) -> Result<(), DecodeError> {
        self.plan(au, batches, &mut None).map(drop)
    }

    fn plan<S, T: Copy + Eq>(
        &mut self,
        au: &VvcLayeredAccessUnit<S>,
        batches: &[VvcPictureOutputBatch<T>],
        picture_index: &mut Option<usize>,
    ) -> Result<Vec<(DecodePlan, Option<usize>)>, DecodeError> {
        let previous = std::mem::take(self);
        if !au.starts_cvs() && previous.last.is_none_or(|p| !au.follows(&p)) {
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
        let count = u64::from(au.dpb_parameters().dpb_max_dec_pic_buffering_minus1)
            + 1
            + batches.len() as u64;
        let mut plans = Vec::with_capacity(batches.len());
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
            walker_sequence(config).map_err(DecodeError::Unsupported)?;
            if config.aps().iter().any(|n| {
                n.header().nal_unit_type == VvcNaluType::SuffixApsNut && picture.references_aps(n)
            }) {
                return Err(DecodeError::Unsupported("layered suffix APS replay"));
            }
            let mut decode = DecodePath::select(Some(DecodePath::Walker), &picture, batch, true)?;
            let inter_layer = plan_inter_layer(au, &batches[..i], transition, pu, &mut decode)?;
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
        *picture_index = None;
        Ok(plans)
    }
}

// An ILRP is from this AU, at this POC. The walker's same-layer STRPs
// have distinct POCs. Keep a single independent lower-layer source even
// when the active lists also reference pictures of the current layer.
fn plan_inter_layer<S, T: Copy + Eq>(
    au: &VvcLayeredAccessUnit<S>,
    earlier: &[VvcPictureOutputBatch<T>],
    transition: &VvcPictureOutputBatch<T>,
    pu: VvcPictureUnit<'_, S>,
    decode: &mut DecodePlan,
) -> Result<Option<usize>, DecodeError> {
    let mut selected = None;
    let mut local = false;
    let batch = &transition.batch;
    for binding in batch
        .references
        .iter()
        .flat_map(|r| r.lists.iter().flatten())
        .filter(|r| r.active)
    {
        let VvcReferenceTarget::InterLayer { layer_id, poc } = binding.target else {
            if !pu.is_independent_layer() {
                if matches!(binding.source, VvcReferenceSource::Generated { .. }) {
                    return Err(DecodeError::Unsupported(
                        "generated dependent-layer references",
                    ));
                }
                if !matches!(
                    (binding.target, binding.source),
                    (VvcReferenceTarget::ShortTerm(target), VvcReferenceSource::Picture { poc, .. })
                        if target == poc && poc != batch.poc
                ) {
                    return Err(DecodeError::MissingReference);
                }
                local = true;
            }
            continue;
        };
        let VvcReferenceSource::Picture {
            id,
            poc: source_poc,
        } = binding.source
        else {
            return Err(DecodeError::MissingReference);
        };
        let source = earlier
            .iter()
            .position(|s| s.id == id && s.layer_id == layer_id && s.batch.poc == poc)
            .ok_or(DecodeError::MissingReference)?;
        if pu.is_independent_layer()
            || poc != source_poc
            || poc != batch.poc
            || earlier[source].batch.skipped_rasl
        {
            return Err(DecodeError::MissingReference);
        }
        let lower = au.pictures().nth(source).expect("earlier PU");
        if !lower.is_independent_layer()
            || selected
                .replace(source)
                .is_some_and(|other| other != source)
        {
            return Err(DecodeError::Unsupported(
                "multiple or dependent inter-layer references",
            ));
        }
        let scale = pu
            .config()
            .reference_geometry()
            .reference_scale(lower.config().reference_geometry(), true)?;
        if binding.scale != Some(scale) {
            return Err(DecodeError::InconsistentPicture);
        }
    }
    // §§8.3.3 and 8.5.2.12. A collocated field stores POCs, but the
    // walker's temporal MVP cannot distinguish the ILRP's long-term mark.
    if local && pu.picture_header().ph_temporal_mvp_enabled_flag == Some(true) {
        return Err(DecodeError::Unsupported("dependent layer temporal MVP"));
    }
    if local && selected.is_some() {
        if !super::mixed_references_supported(&pu.coded_picture()) {
            return Err(DecodeError::Unsupported(
                "mixed inter-layer prediction tools",
            ));
        }
        if !decode.sampling.resamples()
            && pu.config().sequence().sps_mmvd_enabled_flag
            && pu
                .slices()
                .iter()
                .any(|s| s.slice_type() == crate::access::VvcSliceType::B)
        {
            // §8.5.2.7 needs the actual pair chosen by each MMVD CU,
            // including prerequisites decoded without a block map. With
            // native geometry the sampler verifies the corrected motion
            // and leaves the walker's samples intact.
            if !decode.sampling.shifts().is_empty() || pu.config().sequence().subpictures.is_some()
            {
                return Err(DecodeError::Unsupported("mixed inter-layer MMVD"));
            }
            // Column row syntax is restricted to independent P slices.
            let rows = super::RowSyntax::Walker;
            decode.filters = super::check_resampling(&pu.coded_picture(), rows)?;
            decode.sampling = super::Sampling::PerSample(rows);
        }
    }
    Ok(selected)
}

#[cfg(feature = "decode")]
use super::{
    Picture,
    recovery::{Recovery, Stored},
};
#[cfg(feature = "decode")]
use crate::{VvcLayerId, output::VvcLayeredOutputOrder};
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
#[cfg(feature = "decode")]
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
    support: LayeredDecodeSupport,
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
        if !au.starts_cvs() && self.support.last.as_ref().is_none_or(|p| !au.follows(p)) {
            return Err(DecodeError::MissingReference);
        }
        let start = self.serial;
        self.serial = self
            .serial
            .checked_add(au.pictures().len() as u64)
            .ok_or(DecodeError::Limit)?;
        let ids = (start..self.serial).collect::<Vec<_>>();
        let batches = self.order.observe_au(au, &ids)?;
        let plans = self.support.plan(au, &batches, picture_index)?;
        if au.starts_cvs() {
            self.layers.clear();
        }
        let mut output: Vec<Option<Picture>> = Vec::with_capacity(batches.len());
        for ((pu, transition), (decode, source)) in au.pictures().zip(&batches).zip(plans) {
            *picture_index = Some(output.len());
            let layer = pu.layer_id();
            if transition.batch.reset {
                self.layers.insert(layer, Recovery::default());
            }
            let recovery = self
                .layers
                .get_mut(&layer)
                .ok_or(DecodeError::MissingReference)?;
            if transition.batch.skipped_rasl {
                recovery.retain(&transition.batch);
                output.push(None);
                continue;
            }
            let inter_layer = source
                .map(|i| {
                    let pic = output[i].as_ref().ok_or(DecodeError::MissingReference)?;
                    // §8.3.3 marks the ILRP long-term while predicting this PU.
                    // §8.5.2.12 rejects all collocated vectors from an independent
                    // layer whose references are all short-term.
                    let lower = au.pictures().nth(i).expect("earlier PU");
                    Ok::<_, DecodeError>(Stored {
                        origin: lower.config().reference_geometry().scaling_origin(),
                        picture: ReferencePicture {
                            poc: pic.poc(),
                            frame: Arc::clone(&pic.decoded.frame),
                            motion_field: None,
                        },
                    })
                })
                .transpose()?;
            let picture = recovery.decode(
                &pu.coded_picture(),
                &transition.batch,
                inter_layer.as_ref(),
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
