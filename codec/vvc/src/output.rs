//! Picture order and reference binding for committed VVC access units
//! (H.266 V4 §§8.1, 8.3.1–8.3.4 and C.5.2). The output-order DPB
//! assigns no clock or decoder timestamps.
mod alpha;
mod display;
mod dpb;
mod drap;
mod face;
mod fields;
mod film_grain;
mod layered;
mod masks;
mod neural;
mod omni;
mod packed;
mod phase;
mod references;
mod refresh;
mod regions;
mod sequence;
mod text;

use crate::{
    VvcAccessUnit, VvcAssemblyPosition, VvcCodecError, VvcCodecResult, access::VvcDirectReference,
};
pub use alpha::{
    VvcAlphaOutput, VvcAlphaSampleEnd, VvcAlphaSampleEvent, VvcAlphaSamples, VvcAlphaState,
};
pub use display::{
    VvcDisplayOutput, VvcDisplayState, VvcEncoderOptimizationOutput, VvcFramePackingOutput,
};
use dpb::Dpb;
pub use face::{VvcFaceVideoOutput, VvcFaceVideoRole};
pub use fields::VvcColourTransformsOutput;
pub use film_grain::{VvcFilmGrainOutput, VvcFilmGrainState};
pub use layered::{VvcLayeredOutputOrder, VvcPictureOutputBatch};
pub use masks::{VvcMaskIdentity, VvcMaskOutput, VvcMaskPicture, VvcMaskState};
pub use neural::{VvcNeuralFilterEntry, VvcNeuralFilterState, VvcNeuralFiltersOutput};
pub use omni::VvcOmnidirectionalOutput;
pub use packed::VvcPackedRegionsSummary;
pub use references::{
    VvcReferenceBinding, VvcReferenceSource, VvcReferenceTarget, VvcSliceReferences,
};
pub use regions::{
    VvcRegionSource, VvcRegions, VvcRegionsOutput, VvcRegionsState, VvcTrackedObject,
};
pub(crate) use sequence::derive_poc;
use sequence::{Boundary, Input, Order, Picture, Sequence};
pub use text::{VvcTextDescriptionEntry, VvcTextDescriptionState, VvcTextDescriptionsOutput};

/// Source of a picture declaration, in the stream observed by the DPB.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VvcSeiSource<T> {
    /// Original target picture, even for an inherited or delayed declaration.
    pub id: T,
    /// Index in that picture's entire AU, not the PU. A different layer
    /// can carry the scalable nesting message.
    pub nal: usize,
    /// Logical payload byte offset within that NAL's RBSP.
    pub rbsp_offset: u32,
}

/// The signal responsible for a picture-order failure. Each index is relative
/// to the complete `units()` of the picture's original access unit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VvcOrderSignal {
    /// The PT at the later removal or display endpoint, even on a delayed release.
    PictureTiming(usize),
    /// The current picture is missing a mandatory PT. No SEI index exists.
    MissingPictureTiming,
    /// The first NAL crossing the current removal interval or CPB byte limit.
    HrdBytes(usize),
    /// The first field can belong to an earlier access unit.
    FieldPair(usize),
    /// A DRAP or EDRAP in the current access unit, possibly in another PU.
    DependentRap(usize),
    /// An OMI whose output-order constraint failed at an actual bump.
    ObjectMask(usize),
    /// An inherited box outside the cropped area of a released picture.
    AnnotatedRegions(usize),
    /// A persistent ACI incompatible with a released picture's association.
    AlphaChannel(usize),
    /// A projection or region whose active layout conflicts at release.
    Omnidirectional(usize, codec_h26x::VvcOmnidirectionalKind),
    /// An inherited EOI conflicts with the target's cropped grid or PicQuant.
    EncoderOptimization(usize),
    /// A conflicting PRI layer list. The ID belongs to the carrier PU.
    PackedRegionsList(usize),
    /// An inherited PRI outside its source picture. The ID belongs to the target.
    PackedRegions(usize),
    /// The earlier or current activation whose target does not cover
    /// this output. The logical RBSP payload offset distinguishes IDs.
    NeuralFilter { nal: usize, rbsp_offset: u32 },
    /// A GFV declaration whose output-order requirement failed.
    FaceVideo { nal: usize, rbsp_offset: u32 },
}

/// A bump can diagnose an earlier AU. Carry its exact identity only as
/// far as the current transaction, never in the public codec error.
#[derive(Debug)]
enum OutputError<T> {
    Codec(VvcCodecError),
    Signal {
        id: T,
        signal: VvcOrderSignal,
        reason: &'static str,
    },
}

type OutputResult<T, R> = Result<R, OutputError<T>>;

impl<T> From<VvcCodecError> for OutputError<T> {
    fn from(value: VvcCodecError) -> Self {
        Self::Codec(value)
    }
}

impl<T> OutputError<T> {
    fn report(self, at: impl FnOnce(T, VvcOrderSignal)) -> VvcCodecError {
        match self {
            Self::Codec(error) => error,
            Self::Signal { id, signal, reason } => {
                at(id, signal);
                VvcCodecError::picture(reason)
            }
        }
    }
}

/// Effect of the current picture's reconstruction on its own presentation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VvcPictureOutput {
    /// Bumped by this PU, possibly between two groups of earlier pictures.
    Immediate,
    /// Still waiting for a later trigger. A future CVSS can discard it.
    Implicit,
    /// PictureOutputFlag is zero, including random-access suppression.
    Hidden,
}

/// Pictures still awaiting a §C.5.2.2 decision when the next CVS requires
/// a different OLS or temporal sublayer selection. Move this into a fresh
/// order tracker only for an uninterrupted switch. It cannot provide
/// references, and neither creating nor dropping it releases any output.
#[derive(Debug)]
pub struct VvcPendingOutput<T>(Dpb<T>);

/// The VUI colour description to use for a decoded picture while it waits
/// for output. A later decoded picture may precede it in presentation order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VvcVuiColourChange<T> {
    pub id: T,
    pub ignore: bool,
}

/// A committed output-order transition. The two vectors name only earlier
/// pictures, in presentation order. No identity is fabricated for an
/// unavailable reference generated by §8.3.4.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VvcOutputBatch<T> {
    /// Signed PicOrderCntVal, including any wrap or explicit MSB cycle.
    pub poc: i32,
    pub output: VvcPictureOutput,
    pub before: Vec<T>,
    pub after: Vec<T>,
    /// Earlier pending pictures suppressed by sh_no_output_of_prior_pics_flag.
    pub discarded: Vec<T>,
    /// ACI declarations in release order, including inherited state.
    /// Hidden and discarded pictures neither update nor report ACI.
    /// These describe interpretation, not the availability of samples.
    pub alpha_channel: Vec<VvcAlphaOutput<T>>,
    /// H.274 §8.23.2. Sample transitions in actual DPB release order.
    /// May include CLVS endings before or after a group of releases.
    /// No pairings of pictures sharing an output time are implied.
    pub alpha_samples: Vec<VvcAlphaSampleEvent<T>>,
    /// Implicit single-stage film grain declarations in release order.
    /// Includes inherited models, partial scope and explicit cancellations.
    /// Hidden and discarded pictures do not participate.
    pub film_grain: Vec<VvcFilmGrainOutput<T>>,
    /// CTI groups in actual release order, with the originating picture.
    /// These declarations do not modify the nominal VUI or decoded samples.
    pub colour_transforms: Vec<VvcColourTransformsOutput<T>>,
    /// H.274 §8.35.2. Effective text IDs and local updates in release order.
    /// Hidden and discarded pictures do not advance this history.
    pub text_descriptions: Vec<VvcTextDescriptionsOutput<T>>,
    /// H.274 §8.28.2.2. Signalled filters and cancellations in release order.
    /// These records do not assert that any model was retrieved or executed.
    pub neural_filters: Vec<VvcNeuralFiltersOutput<T>>,
    /// One declaration per distinct GFV instance on actual release.
    /// Does not generate pictures, run models or change the output count.
    pub face_video: Vec<VvcFaceVideoOutput<T>>,
    /// H.274 §8.6.2. Frame packing in release order, including
    /// cancellation, inheritance and uncertain subpicture coverage.
    /// Does not change output timing or combine the constituent views.
    pub frame_packing: Vec<VvcFramePackingOutput<T>>,
    /// H.274 §8.15. Includes inherited declarations, partial coverage
    /// and cancellations. Empty when no released picture carries any.
    pub omnidirectional: Vec<VvcOmnidirectionalOutput<T>>,
    /// H.274 §8.39.2. Effective declarations in release order. Follow the
    /// source in the declaring picture's AU for the individual regions.
    pub packed_regions: Vec<VvcDisplayOutput<T, VvcPackedRegionsSummary>>,
    /// H.274 §8.34.2. Per-layer modality in output order. A signalled
    /// infrared or ultraviolet picture suppresses four VUI colour fields.
    pub modality: Vec<VvcDisplayOutput<T, codec_h26x::VvcModalityInfo>>,
    /// H.274 §8.40.2. Image metadata groups in output order. Follow the
    /// source to inspect individual items, including reserved type codes.
    /// No external resources are accessed or profiles applied.
    pub image_format_metadata: Vec<VvcDisplayOutput<T, codec_h26x::VvcImageFormatSummary>>,
    /// H.274 §8.38.2. Direct and scalable-nested requests in output order.
    /// These declarations do not establish permissions. Post-processing
    /// chains and processing-order-nested requests are outside this view.
    pub ai_usage_restrictions: Vec<VvcDisplayOutput<T, codec_h26x::VvcAiUsageSummary>>,
    /// Preview corrections only. Apply in arrival order, initially allowing
    /// the VUI. These changes neither issue a display nor commit metadata.
    pub vui_colour_changes: Vec<VvcVuiColourChange<T>>,
    /// H.274 §8.25.2. Orientation of the cropped picture, in release
    /// order. Rotation precedes horizontal mirroring. Includes inherited
    /// declarations, partial coverage and cancellations.
    pub display_orientation: Vec<VvcDisplayOutput<T, codec_h26x::VvcDisplayOrientation>>,
    /// H.274 §8.29.2. Luma phase declarations for released pictures of
    /// the same layer, CLVS and cropped luma dimensions as the source.
    pub phase_indication: Vec<VvcDisplayOutput<T, codec_h26x::VvcPhaseIndication>>,
    /// H.274 §8.31.2. Optimization metadata in release order with each
    /// target's PicQuant and only the carrying PU's source indication.
    pub encoder_optimization: Vec<VvcEncoderOptimizationOutput<T>>,
    /// H.274 §8.17.2. SARI in release order, with the same scope rules
    /// as orientation. In the absence of an override or after cancellation
    /// the applicable VUI remains the baseline.
    pub sample_aspect_ratio: Vec<VvcDisplayOutput<T, codec_h26x::VvcSampleAspectRatio>>,
    /// H.274 §8.14.2. CCV declarations in output order, including
    /// persistence, cancellation and partial coverage. An ignored or
    /// undecidable colour context is available on the AU, not applied here.
    pub content_colour_volume: Vec<VvcDisplayOutput<T, codec_h26x::VvcContentColourVolume>>,
    /// H.274 §8.32.2. Source timing declarations in actual output order,
    /// including cancellations. Unknown retains the source for partial
    /// coverage or a duplicate picture. No absolute time or counterpart
    /// across fields or frame-packed constituent views is inferred.
    pub source_picture_timing: Vec<VvcDisplayOutput<T, codec_h26x::VvcSourcePictureTiming>>,
    /// OMI evidence for pictures actually released, in presentation order
    /// across before, the current picture and after. Includes continuing
    /// persistence even without a new OMI. Discarded pictures never appear.
    pub object_masks: Vec<VvcMaskOutput<T>>,
    /// Effective AR declarations in release order, including inherited
    /// annotations and explicit cancellations. Hidden and discarded PUs
    /// do not advance the table and never appear here.
    pub annotated_regions: Vec<VvcRegionsOutput<T>>,
    /// One pair of reference lists per slice, in coded order.
    pub references: Vec<VvcSliceReferences<T>>,
    /// True at the start of a coded layer video sequence.
    pub reset: bool,
    /// RASL associated with a CRA at which decoding started.
    pub skipped_rasl: bool,
}

impl<T> VvcOutputBatch<T> {
    fn new(picture: &Picture, slices: usize) -> Self {
        Self {
            poc: picture.poc,
            output: if picture.output {
                VvcPictureOutput::Implicit
            } else {
                VvcPictureOutput::Hidden
            },
            before: Vec::new(),
            after: Vec::new(),
            discarded: Vec::new(),
            alpha_channel: Vec::new(),
            alpha_samples: Vec::new(),
            film_grain: Vec::new(),
            colour_transforms: Vec::new(),
            text_descriptions: Vec::new(),
            neural_filters: Vec::new(),
            face_video: Vec::new(),
            frame_packing: Vec::new(),
            omnidirectional: Vec::new(),
            packed_regions: Vec::new(),
            modality: Vec::new(),
            image_format_metadata: Vec::new(),
            ai_usage_restrictions: Vec::new(),
            vui_colour_changes: Vec::new(),
            display_orientation: Vec::new(),
            phase_indication: Vec::new(),
            encoder_optimization: Vec::new(),
            sample_aspect_ratio: Vec::new(),
            content_colour_volume: Vec::new(),
            source_picture_timing: Vec::new(),
            object_masks: Vec::new(),
            annotated_regions: Vec::new(),
            references: Vec::with_capacity(slices),
            reset: picture.clvss,
            skipped_rasl: picture.role.recovery == refresh::Recovery::SkippedRasl,
        }
    }
}

/// Track one assembler's committed AUs in decoding order. State is bounded by
/// the active DPB, POC-LSB domain and a budget for disjoint POC ranges in
/// this CVS. No media payloads or parameter sets are retained. Supply stable,
/// stream-local picture identities.
#[derive(Debug, Clone)]
pub struct VvcOutputOrder<T> {
    position: Option<VvcAssemblyPosition>,
    sequence: Option<Sequence>,
    clock: Option<Box<crate::access::VvcHrdClock>>,
    dpb: Dpb<T>,
}

impl<T> Default for VvcOutputOrder<T> {
    fn default() -> Self {
        Self {
            position: None,
            sequence: None,
            clock: None,
            dpb: Dpb::default(),
        }
    }
}

impl<T> VvcOutputOrder<T> {
    /// Retire the old selection after its final complete AU.
    pub fn into_pending_output(self) -> VvcPendingOutput<T> {
        self.dpb.into_pending_output()
    }

    /// The next committed CVSS decides whether to bump or discard the
    /// pending pictures. No POC or reference history crosses the switch.
    pub fn from_pending_output(pending: VvcPendingOutput<T>) -> Self {
        Self {
            dpb: pending.0,
            ..Self::default()
        }
    }

    /// Discard pending displays and all reference and POC history on a gap.
    pub fn reset(&mut self) {
        *self = Self::default();
    }
}

impl<T: Copy> VvcOutputOrder<T> {
    /// Real, usable reference pictures after the last successful transition,
    /// in decoding order, paired with their long-term marking.
    pub fn retained_references(&self) -> impl Iterator<Item = (T, bool)> + '_ {
        self.dpb.retained_references()
    }

    /// Observe a complete AU, once. An assembler discontinuity starts a fresh
    /// input, even when the parameter bytes are identical. An error invalidates
    /// the entire deduction, including any tentative releases during this call.
    ///
    /// An EOS constrains the next AU but does not decide whether the next CVSS
    /// will discard prior pictures. Only an EOB proves the end of the bitstream.
    /// Dropping this tracker at a physical EOF never emits pending pictures.
    pub fn observe<S>(
        &mut self,
        au: &VvcAccessUnit<S>,
        id: T,
    ) -> VvcCodecResult<VvcOutputBatch<T>> {
        self.observe_tracked(au, id, |_, _| {})
    }

    /// Observe the last AU of a source explicitly declared to contain a
    /// complete bitstream, including the final DPB bumping process (H.266
    /// Annex C.5). Does not add a physical EOB NAL or change the AU.
    ///
    /// Consumes the tracker. A transport EOF, an excerpt or a cancelled
    /// read is insufficient evidence for this operation. In those cases use
    /// [Self::observe] and retain or drop the pending output as appropriate.
    pub fn observe_final<S>(
        mut self,
        au: &VvcAccessUnit<S>,
        id: T,
    ) -> VvcCodecResult<VvcOutputBatch<T>> {
        let mut batch = self.observe(au, id)?;
        if Boundary::of(au.units()) != Boundary::EndOfBitstream {
            self.dpb
                .end_bitstream(au.config().layer_id(), &mut batch)
                .map_err(|error| error.report(|_, _| {}))?;
        }
        Ok(batch)
    }

    /// As [Self::observe], reporting a proven violation at its original
    /// picture ID and signal. A missing PT identifies only the picture.
    /// Failures with no attributable source do not invoke the callback.
    pub fn observe_tracked<S>(
        &mut self,
        au: &VvcAccessUnit<S>,
        id: T,
        at: impl FnOnce(T, VvcOrderSignal),
    ) -> VvcCodecResult<VvcOutputBatch<T>> {
        if self.position.as_ref().is_some_and(|p| !au.follows(p)) {
            self.reset();
        }
        let result = (|| {
            if let Some(reason) = au.missing_picture_timing() {
                return Err(OutputError::Signal {
                    id,
                    signal: VvcOrderSignal::MissingPictureTiming,
                    reason,
                });
            }
            let time = if let Some((nal, _)) = au.picture_timing_source() {
                self.clock
                    .get_or_insert_with(Default::default)
                    .output_time(au, nal)
                    .map_err(|error| match error {
                        (VvcCodecError::InvalidPicture { reason }, Some(index)) => {
                            OutputError::Signal {
                                id,
                                signal: VvcOrderSignal::HrdBytes(index),
                                reason,
                            }
                        }
                        (VvcCodecError::InvalidPicture { reason }, None) => OutputError::Signal {
                            id,
                            signal: VvcOrderSignal::PictureTiming(nal),
                            reason,
                        },
                        (error, _) => OutputError::Codec(error),
                    })?
            } else {
                self.clock = None;
                None
            };
            let mut input = Input::single(au);
            input.signals.hrd = time.as_ref();
            self.dpb.confirm_timing(time.as_ref())?;
            advance(&mut self.sequence, &mut self.dpb, &input, id, |_| None)
        })();
        match result {
            Ok(batch) => {
                self.position = Some(au.position());
                Ok(batch)
            }
            Err(error) => {
                self.reset();
                Err(error.report(at))
            }
        }
    }
}

// One §C.5.2 transition per picture, for both single and multi-layer OLSs.
// The caller commits all PU results together or resets the entire tracker.
fn advance<T: Copy>(
    state: &mut Option<Sequence>,
    dpb: &mut Dpb<T>,
    input: &Input<'_>,
    id: T,
    direct: impl Fn(u8) -> Option<VvcDirectReference>,
) -> OutputResult<T, VvcOutputBatch<T>> {
    let picture = Sequence::next(state, input)?;
    let sequence = state.as_mut().expect("established by Sequence::next");
    let mut batch = VvcOutputBatch::new(&picture, input.slices.len());
    let first_in_cvs = match input.order {
        Order::Single { .. } => picture.clvss,
        Order::Layered { first_in_cvs, .. } => first_in_cvs,
    };
    if first_in_cvs {
        let no_prior = input.slices[0]
            .sh_no_output_of_prior_pics_flag
            .ok_or_else(|| VvcCodecError::picture("missing CVSS output flag"))?;
        dpb.start_sequence(no_prior, &mut batch)?;
    } else if picture.clvss {
        dpb.start_layer(picture.layer)?;
    }
    let mut marking = None;
    let mut collocated = None;
    for (index, group) in crate::access::subpicture_groups(input.slices).enumerate() {
        for slice in group {
            let lists = references::resolve(
                input,
                slice,
                &picture,
                index,
                &sequence.recent,
                dpb,
                &direct,
            )?;
            // §7.4.8 requires the same picture across slices. Different
            // layers of the current AU have the same POC.
            if let Some((list, entry)) = slice.collocated_reference(input.ph) {
                let binding = lists.lists[list][entry]; // Checked by resolve.
                let layer = match binding.target {
                    VvcReferenceTarget::InterLayer { layer_id, .. } => layer_id,
                    _ => picture.layer,
                };
                let poc = binding
                    .source
                    .poc()
                    .ok_or_else(|| VvcCodecError::picture("missing collocated reference"))?;
                if collocated
                    .replace((layer, poc))
                    .is_some_and(|old| old != (layer, poc))
                {
                    return Err(VvcCodecError::picture(
                        "different collocated pictures across slices",
                    )
                    .into());
                }
            }
            let set = lists.marking()?;
            if marking.as_ref().is_some_and(|previous| previous != &set) {
                return Err(
                    VvcCodecError::picture("different reference sets across slices").into(),
                );
            }
            marking = Some(set);
            batch.references.push(lists);
        }
    }
    let marking = marking.ok_or_else(|| VvcCodecError::picture("no coded slices"))?;
    let following = drap::check(sequence, input, &picture, &batch.references, id)?;
    sequence.commit(&picture, &marking)?;
    dpb.mark(&picture, &marking);
    dpb.store(&picture, id, &mut batch, following, input.signals)?;
    if input.boundary == Boundary::EndOfBitstream {
        dpb.end_bitstream(picture.layer, &mut batch)?;
    }
    Ok(batch)
}

#[cfg(test)]
mod tests;
