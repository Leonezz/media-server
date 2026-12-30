//! H.266 V4 D.2.1 selects the syntax by both payload type and NAL type.
//! A malformed optional interpretation is recoverable only at a known
//! payload boundary. The shared SEI reader still validates the entire EBSP.

/// Message-specific syntax selected by the applicable buffering period.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum VvcTimingLayout {
    Picture(VvcPictureTimingLayout),
    DecodingUnit(VvcDecodingUnitLayout),
}

const MAX_SUBLAYERS: usize = 7; // §7.4.3.3 vps_max_sublayers_minus1
const MAX_SUBPICTURES: usize = 1000; // MaxSlicesPerAu in Table A.2

pub(super) mod acquisition;
use acquisition::VvcMultiviewAcquisitionInfo;
pub(super) mod signed_content;
use signed_content::{
    VvcSignedContentInitialization, VvcSignedContentSelection, VvcSignedContentVerification,
};
pub(super) mod face;
use face::{VvcGenerativeEnhancementFaceVideo, VvcGenerativeFaceVideo};
pub(super) mod neural;
use neural::{VvcNeuralFilterActivation, VvcNeuralFilterCharacteristics};
pub(super) mod processing_nesting;
use processing_nesting::VvcProcessingOrderNesting;
pub(super) mod processing;
use processing::VvcSeiProcessingOrder;
pub(super) mod packed_regions;
use packed_regions::VvcPackedRegionsInfo;
pub(super) mod ai_usage;
use ai_usage::VvcAiUsageRestrictionsRequest;
pub(super) mod annotated_regions;
use annotated_regions::VvcAnnotatedRegions;
pub(super) mod colour_transform;
use colour_transform::VvcColourTransformInfo;
pub(super) mod depth;
use depth::{VvcDepthRepresentationInfo, VvcDepthRepresentationType};
pub(super) mod encoder_optimization;
use encoder_optimization::VvcEncoderOptimizationInfo;
pub(super) mod modality;
use modality::VvcModalityInfo;
mod subpicture;
pub use subpicture::{
    VvcLevelIdc, VvcSubpictureLevel, VvcSubpictureLevelInfo, VvcSubpictureLevelSummary,
};
mod buffering;
pub use buffering::{VvcBufferingPeriod, VvcDuHrd, VvcInitialCpb};
mod dui;
pub use dui::{
    VvcDecodingUnitDelays, VvcDecodingUnitInfo, VvcDecodingUnitLayout, VvcDecodingUnitPrefix,
};
mod extract;
pub use extract::{VvcSeiOrigins, VvcSeiProjection};
pub(super) mod film_grain;
use film_grain::VvcFilmGrainCharacteristics;
mod hash;
pub(super) mod image_format;
use image_format::VvcImageFormatMetadata;
mod manifest;
pub use manifest::{
    VvcManifestDescription, VvcManifestEntry, VvcSeiDeclaration, VvcSeiManifest, VvcSeiPrefix,
    VvcSeiPrefixIndication,
};
mod multiview;
pub use multiview::{
    VvcAuxiliaryId, VvcLayerRole, VvcMultiviewViewPosition, VvcScalabilityDimensionInfo,
    VvcSdiLayer,
};
pub(super) mod omni;
use omni::{VvcGeneralizedCubemapProjection, VvcOmniViewport, VvcRegionWisePacking};
use std::sync::Arc;
pub(super) mod object_mask;
use object_mask::VvcObjectMaskInfo;
mod nesting;
mod picture_timing;
pub use picture_timing::{
    VvcPictureTiming, VvcPictureTimingLayout, VvcPictureTimingPayload, VvcPtAlternative,
    VvcPtAlternativeCpb, VvcPtDecodingUnit, VvcPtDuCpb, VvcPtSublayer,
};
mod repetition;
mod source_timing;
pub use source_timing::{
    VvcSourceCharacteristic, VvcSourceIntervals, VvcSourcePictureTiming, VvcSourceSublayer,
};
mod text;
pub(super) mod text_description;
pub use nesting::{Timing as VvcSeiTiming, VvcScalableNesting};
pub use repetition::{VvcDependentRap, VvcDisplayUpdate, VvcNestingTargets, VvcSeiTimingGroup};
use text_description::VvcTextDescriptionInfo;
pub(super) mod prefix;
pub use hash::{
    HashMethod as VvcHashMethod, VvcComponents, VvcDecodedPictureHash, VvcHashSignal,
    VvcPictureHash, VvcPictureHashes,
};
use prefix::*;

use codec_video_metadata::{ProviderData, RegisteredData, hdr10plus::Application4};
use wire_codec::{
    BitCursor, BitRead, ByteCursor, FieldSpec, WireCodecError, WireCodecResult, WireSchema,
    inspect_rbsp,
};

use super::{
    MAX_SEI_MESSAGES, Sei, SeiData, SeiError, SeiMessage, SeiMode, SeiPayload, SeiReader,
    SeiRemainder, check_ebsp_len, content_light, payload, read_sei, user_data,
};

/// Detail retention is independent of the grammar and the Wire tree budget.
/// In addition to at most MAX_SEI_MESSAGES descriptors, bound all allocations
/// owned by their details, including nesting, captions and HDR10+ lists.
const MAX_SEI_DETAIL_HEAP_BYTES: usize = 512 * 1024;

/// One VVC SEI NAL. Only a contiguous prefix of the message details is kept,
/// so indexes in this list also address the original Wire message scopes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VvcSeiMessages {
    pub messages: Vec<SeiMessage<VvcSeiPayload>>,
    /// Complete messages after the retained prefix, still scanned for hashes and errors.
    pub omitted_messages: u32,
    hashes: VvcPictureHashes,
    // Direct NAL-level facts remain available past the detail budget.
    timing: Option<(VvcSei, nesting::Timing)>,
    contents: nesting::Contents,
    common_timing_conflict: Option<(u32, u32)>,
    direct_hash: bool,
    direct_vcl: bool,
    // D.10 has an empty body. Some(0) targets the containing layer alone.
    crei_additional: Option<u64>,
    required_olss: u16,
    omitted_nesting: Option<VvcSei>,
    // D.2.2 applies even after optional detail retention has stopped.
    pu_payload_count: usize,
    omitted_pu_payloads: Vec<(SeiPayload, u32)>,
    // Separate from ordinary per-layer effects: PON children participate in
    // the PU repetition check but cannot cancel non-PON messages.
    omitted_pon_payloads: Vec<(SeiPayload, u32)>,
    processing: Option<Box<processing_nesting::Index>>,
    neural: Option<Box<neural::Index>>,
    signed_content: Option<Box<signed_content::Index>>,
    face_video: Option<Box<face::Index>>,
    omitted_pri: Option<Box<packed_regions::Omitted>>,
    omitted_picture_signals: Vec<(u32, repetition::PictureSignal)>,
    // Keep fixed arrays out of the much smaller scalar update table.
    omitted_arrays: Vec<(u32, repetition::ArraySignal)>,
    omitted_depth: Option<Box<depth::Omitted>>,
    omitted_regions: Option<Box<annotated_regions::Omitted>>,
    omitted_omni: Option<Box<omni::Omitted>>,
    omitted_declarations: Vec<(SeiPayload, u32, VvcSeiDeclaration)>,
    duis: dui::Index,
    first_bp: Option<repetition::Period>,
    first_pt: Option<VvcPictureTimingPayload>,
    first_sli: Option<(u32, Option<VvcSubpictureLevelSummary>)>,
    targeted_ids: usize,
    omitted_targets: Option<Box<repetition::Selections>>,
    fillers: [Option<(SeiPayload, u32)>; 2],
}

// PT and DUI may be nested. GFV and GEFV are direct suffix messages.
// Keep both lookups on the same reader so layer/TID remain authoritative.
#[derive(Clone, Copy)]
struct Lookup<'a> {
    temporal_id: u8,
    resolve: &'a dyn Fn(u32) -> Option<VvcTimingLayout>,
    face: &'a dyn Fn(u32) -> Option<face::Candidate>,
}

struct ReadState<'a> {
    timing: Option<Lookup<'a>>,
    budget: usize,
    prefixes: manifest::Composition,
}

impl<'a> ReadState<'a> {
    fn new(timing: Option<Lookup<'a>>) -> Self {
        Self {
            timing,
            budget: MAX_SEI_DETAIL_HEAP_BYTES,
            prefixes: Default::default(),
        }
    }
}

impl VvcSeiMessages {
    /// Direct declarations only, including those beyond the detail budget.
    /// A subpicture hash stays in its scalable nesting message.
    pub fn picture_hashes(&self) -> VvcPictureHashes {
        self.hashes
    }

    /// H.266 C.6 step 3 exempts the entire NAL by the numeric payloadType
    /// (0, 1, 130 or 203), including omitted payloads. To interpret timing,
    /// use [`Self::timing_groups`], which excludes reserved suffix messages.
    pub fn has_ols_timing(&self) -> bool {
        self.timing.is_some()
    }

    fn timing_codes(&self) -> nesting::Timing {
        self.timing.map(|(_, codes)| codes).unwrap_or_default()
    }

    /// H.266 D.2.2 VclAssociatedSeiList. Only direct messages require
    /// the NAL layer to match the associated VCL, even past the detail limit.
    pub fn has_vcl_associated(&self) -> bool {
        self.direct_vcl
    }

    /// Check D.6.2 against the active VPS for every parsed OLS selection,
    /// including omitted nesting details. Layer-only messages impose no bound.
    pub fn validate_ols_count(&self, total_num_olss: usize) -> WireCodecResult<()> {
        nesting::check_ols_count(self.required_olss, total_num_olss)
    }

    /// H.266 D.2.2. Validate every message before selecting or rewriting
    /// the NAL. Pass true when the general timing HRD parameters specify
    /// common picture timing. The parser retains independent details even
    /// when a complete message violates a composition constraint.
    pub fn validate_composition(&self, same_pic_timing_in_all_ols: bool) -> Result<(), SeiError> {
        let conflict = match self.contents {
            nesting::Contents::Conflict { index, kind } => Some((index, kind)),
            _ => None,
        };
        if same_pic_timing_in_all_ols
            && let Some((index, kind)) = self.common_timing_conflict
            && conflict.is_none_or(|(prior, _)| index < prior)
        {
            let reason = if kind == nesting::SCALABLE_NESTING {
                "nested PT with common picture timing"
            } else {
                "common picture timing requires PT-only SEI NAL"
            };
            return Err(SeiError::Message {
                index,
                kind,
                source: WireCodecError::InvalidData(reason),
            });
        }
        if let Some((index, kind)) = conflict {
            return Err(SeiError::Message {
                index,
                kind,
                source: nesting::Contents::error(),
            });
        }
        Ok(())
    }

    /// Owned allocations only. The enclosing NAL owns the original EBSP.
    pub fn retained_heap_bytes(&self) -> usize {
        buffer_bytes(&self.messages)
            + buffer_bytes(&self.omitted_pu_payloads)
            + buffer_bytes(&self.omitted_pon_payloads)
            + self
                .processing
                .as_deref()
                .map_or(0, processing_nesting::Index::heap_bytes)
            + self.neural.as_deref().map_or(0, neural::Index::heap_bytes)
            + self
                .signed_content
                .as_deref()
                .map_or(0, signed_content::Index::heap_bytes)
            + self
                .face_video
                .as_deref()
                .map_or(0, face::Index::heap_bytes)
            + buffer_bytes(&self.omitted_picture_signals)
            + buffer_bytes(&self.omitted_arrays)
            + self.omitted_depth.as_ref().map_or(0, |d| d.heap_bytes())
            + self.omitted_pri.as_ref().map_or(0, |r| r.heap_bytes())
            + self.omitted_regions.as_ref().map_or(0, |r| r.heap_bytes())
            + self.omitted_omni.as_ref().map_or(0, |t| t.heap_bytes())
            + self.declaration_bytes()
            + self.duis.heap_bytes()
            + self
                .first_bp
                .as_ref()
                .map_or(0, repetition::Period::heap_bytes)
            + self
                .omitted_targets
                .as_ref()
                .map_or(0, |targets| targets.heap_bytes())
            + self
                .messages
                .iter()
                .map(|m| detail_bytes(&m.data))
                .sum::<usize>()
    }

    fn read_message(
        &mut self,
        c: &mut SeiReader<'_>,
        placement: VvcSei,
        nal_layer_id: Option<u8>,
        header: SeiPayload,
        state: &mut ReadState<'_>,
    ) -> WireCodecResult<()> {
        use nesting::{Contents, Timing};
        let timing = Timing::for_kind(header.kind);
        // D.2.2's composition and C.6's extraction tests use payloadType.
        // BP/PT/DUI/SLI ordering only applies to the actual messages.
        // In a suffix these codes are reserved_message() (D.2.1, H.274 §8.41.2).
        let ordered = placement == VvcSei::Suffix || self.timing_codes().can_precede(timing);
        if timing.any() {
            self.timing
                .get_or_insert((placement, Timing::default()))
                .1
                .merge(timing);
        }
        self.direct_hash |= header.kind == nesting::DECODED_PICTURE_HASH;
        self.direct_vcl |= nesting::vcl_associated(header.kind);
        let syntax = placement.syntax(header.kind);
        let start = c.logical_bits_read();
        if matches!(syntax, VvcPayloadSyntax::PictureTiming) && self.first_pt.is_none() {
            self.first_pt = Some(VvcPictureTimingPayload {
                rbsp_offset: start / 8,
                ebsp_offset: c.current_pos().byte,
                size: header.size,
            });
        }
        let retain = self.omitted_messages == 0 && self.messages.len() < MAX_SEI_MESSAGES;
        let (
            SeiMessage {
                mut data,
                interpreted_bits,
                ..
            },
            result,
        ) = syntax.read_value(
            c,
            header,
            nal_layer_id,
            state.timing,
            if retain { state.budget } else { 0 },
        );
        let index = self.messages.len() as u32 + self.omitted_messages;
        let codes = self.timing_codes();
        if codes.pt && codes.has_other_than_pt() {
            self.common_timing_conflict
                .get_or_insert((index, header.kind));
        }
        let contents = match &data {
            SeiData::Codec(VvcSeiPayload::ScalableNesting(sn)) => {
                self.required_olss = self.required_olss.max(sn.required_olss());
                if sn.nested.timing_codes().pt {
                    self.common_timing_conflict
                        .get_or_insert((index, header.kind));
                }
                if sn.nested.has_ols_timing() {
                    Contents::NestedTiming
                } else {
                    Contents::NestedOther
                }
            }
            _ if matches!(syntax, VvcPayloadSyntax::Prefix(PrefixSyntax::Manifest)) => {
                Contents::Manifest
            }
            _ if matches!(syntax, VvcPayloadSyntax::PrefixIndication) => Contents::Indications,
            _ if timing.any() => Contents::DirectTiming,
            _ if matches!(syntax, VvcPayloadSyntax::Filler) => Contents::Filler,
            _ => Contents::Ordinary,
        };
        let ordered = ordered && state.prefixes.accepts(&data);
        let composition = self.contents.observe(contents, index, header.kind, ordered);
        let conflict = match &data {
            SeiData::Codec(VvcSeiPayload::DecodedPictureHash(dph)) => {
                self.hashes.record(dph.hash())
            }
            SeiData::Codec(VvcSeiPayload::Invalid(_))
                if matches!(syntax, VvcPayloadSyntax::DecodedPictureHash) =>
            {
                self.hashes.record(VvcPictureHash::Invalid)
            }
            _ => false,
        };
        let remaining = retain
            .then(|| state.budget.checked_sub(detail_bytes(&data)))
            .flatten();
        self.record_pu_payloads(header, start / 8, &mut data, remaining.is_none());
        if let Some(left) = remaining {
            state.budget = left;
            self.messages.push(SeiMessage {
                header,
                rbsp_offset: start / 8,
                interpreted_bits,
                data,
            });
        } else {
            self.omitted_messages += 1;
            if header.kind == nesting::SCALABLE_NESTING {
                self.omitted_nesting = Some(placement);
            }
        }
        if conflict {
            return Err(c.field_error(
                VvcDecodedPictureHash::F.hash,
                WireCodecError::InvalidData(
                    "conflicting VVC decoded picture hashes for the same method",
                ),
            ));
        }
        result.and(composition)
    }
}

/// Shared user data, mastering display and content light use the corresponding
/// SeiData variants. Unknown and context-dependent syntax stays opaque.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VvcSeiPayload {
    /// None cancels the model in output order. Reserved codes do not cancel it.
    FilmGrainCharacteristics(Option<VvcFilmGrainCharacteristics>),
    BufferingPeriod(Box<VvcBufferingPeriod>),
    PictureTiming(Box<VvcPictureTiming>),
    SubpictureLevelInfo(VvcSubpictureLevelInfo),
    Manifest(VvcSeiManifest),
    NeuralFilterCharacteristics(Arc<VvcNeuralFilterCharacteristics>),
    NeuralFilterActivation(Arc<VvcNeuralFilterActivation>),
    ProcessingOrder(Arc<VvcSeiProcessingOrder>),
    ProcessingOrderNesting(Arc<VvcProcessingOrderNesting>),
    PrefixIndication(VvcSeiPrefixIndication),
    /// A run of 0xff octets of the length specified in the message header.
    Filler,
    FramePacking(VvcFramePacking),
    ParameterSetsInclusion(VvcParameterSetsInclusion),
    DependentRapIndication,
    ConstrainedRaslEncodingIndication,
    AlternativeTransfer(VvcAlternativeTransfer),
    AmbientViewing(VvcAmbientViewing),
    ColourTransformInfo(VvcColourTransformInfo),
    /// None cancels the prior volume.
    ContentColourVolume(Option<VvcContentColourVolume>),
    /// None cancels the prior display orientation.
    DisplayOrientation(Option<VvcDisplayOrientation>),
    /// None cancels the prior projection.
    EquirectangularProjection(Option<VvcEquirectangularProjection>),
    /// None cancels the prior cubemap.
    GeneralizedCubemapProjection(Option<Arc<VvcGeneralizedCubemapProjection>>),
    /// None cancels the prior rotation.
    SphereRotation(Option<VvcSphereRotation>),
    /// None cancels packed region mapping.
    RegionWisePacking(Option<Arc<VvcRegionWisePacking>>),
    OmniViewport(Arc<VvcOmniViewport>),
    /// None cancels the previous alpha channel information.
    AlphaChannel(Option<VvcAlphaChannel>),
    FrameFieldInfo(VvcFrameFieldInfo),
    DepthRepresentationInfo(VvcDepthRepresentationInfo),
    MultiviewAcquisitionInfo(VvcMultiviewAcquisitionInfo),
    MultiviewViewPosition(VvcMultiviewViewPosition),
    /// None cancels the prior label assignments, tracked objects and bounding boxes.
    AnnotatedRegions(Option<VvcAnnotatedRegions>),
    /// None cancels the previous object mask information in output order.
    ObjectMaskInfo(Option<VvcObjectMaskInfo>),
    /// None cancels the prior sample aspect ratio.
    SampleAspectRatio(Option<VvcSampleAspectRatio>),
    ShutterInterval(VvcShutterInterval),
    /// None cancels the previous encoder optimization information.
    EncoderOptimizationInfo(Option<VvcEncoderOptimizationInfo>),
    /// None cancels previously persistent source picture timing.
    SourcePictureTimingInfo(Option<VvcSourcePictureTiming>),
    /// None cancels the previously persistent modality information.
    ModalityInfo(Option<VvcModalityInfo>),
    SignedContentInitialization(Arc<VvcSignedContentInitialization>),
    SignedContentSelection(VvcSignedContentSelection),
    SignedContentVerification(VvcSignedContentVerification),
    GenerativeFaceVideo(Arc<VvcGenerativeFaceVideo>),
    GenerativeEnhancementFaceVideo(Arc<VvcGenerativeEnhancementFaceVideo>),
    TextDescriptionInfo(VvcTextDescriptionInfo),
    /// None cancels the previous AI usage restrictions request.
    AiUsageRestrictionsRequest(Option<VvcAiUsageRestrictionsRequest>),
    /// None cancels the previous packed regions information.
    PackedRegionsInfo(Option<Arc<VvcPackedRegionsInfo>>),
    /// None cancels previous image format metadata in output order.
    ImageFormatMetadata(Option<VvcImageFormatMetadata>),
    ExtendedDrap(VvcExtendedDrap),
    ScalabilityDimensionInfo(VvcScalabilityDimensionInfo),
    PhaseIndication(VvcPhaseIndication),
    DecodingUnitInfo(VvcDecodingUnitInfo),
    DecodedPictureHash(VvcDecodedPictureHash),
    ScalableNesting(Box<VvcScalableNesting>),
    Invalid(VvcSeiIssue),
}

impl VvcSeiPayload {
    /// H.274 §8.22.2 requires ignoring every bit after a reserved type,
    /// including any fields whose presence was signalled before that type.
    fn ignores_remainder(&self) -> bool {
        matches!(self, Self::DepthRepresentationInfo(d) if matches!(d.depth_representation_type,VvcDepthRepresentationType::Reserved(_)))
    }
}

/// Failure within a complete payload. The inspection tree supplies the exact
/// physical field and attempted range, without storing diagnostic strings per NAL.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VvcSeiIssue {
    Truncated,
    Invalid(&'static str),
}

// Both Arc reference counts precede the aligned value. Count the
// allocation once, even if a second index shares the same value.
fn arc_size<T>() -> usize {
    let counts = 2 * size_of::<usize>();
    counts.next_multiple_of(align_of::<T>()) + size_of::<T>().next_multiple_of(align_of::<usize>())
}

fn buffer_bytes<T>(values: &Vec<T>) -> usize {
    values.capacity() * size_of::<T>()
}

fn detail_bytes(data: &SeiData<VvcSeiPayload>) -> usize {
    match data {
        SeiData::Codec(VvcSeiPayload::GeneralizedCubemapProjection(Some(info))) => {
            info.detail_bytes()
        }
        SeiData::Codec(VvcSeiPayload::RegionWisePacking(Some(info))) => info.detail_bytes(),
        SeiData::Codec(VvcSeiPayload::OmniViewport(info)) => info.detail_bytes(),
        SeiData::Codec(VvcSeiPayload::ColourTransformInfo(info)) => info.detail_bytes(),
        SeiData::Codec(VvcSeiPayload::FilmGrainCharacteristics(Some(info))) => info.detail_bytes(),
        SeiData::Codec(VvcSeiPayload::BufferingPeriod(bp)) => bp.heap_bytes(),
        SeiData::Codec(VvcSeiPayload::PictureTiming(pt)) => pt.heap_bytes(),
        SeiData::Codec(VvcSeiPayload::DecodingUnitInfo(dui)) if dui.delays.is_some() => {
            size_of::<VvcDecodingUnitDelays>()
        }
        SeiData::Codec(VvcSeiPayload::SubpictureLevelInfo(sli)) => sli.detail_bytes(),
        SeiData::Codec(VvcSeiPayload::DepthRepresentationInfo(dri)) => {
            size_of_val(&*dri.depth_nonlinear_representation_model)
        }
        SeiData::Codec(VvcSeiPayload::ScalabilityDimensionInfo(sdi)) => sdi.retained_heap_bytes(),
        SeiData::Codec(VvcSeiPayload::MultiviewAcquisitionInfo(mai)) => mai.detail_bytes(),
        SeiData::Codec(VvcSeiPayload::MultiviewViewPosition(mvp)) => mvp.view_position.len(),
        SeiData::Codec(VvcSeiPayload::AnnotatedRegions(Some(info))) => info.detail_bytes(),
        SeiData::Codec(VvcSeiPayload::ObjectMaskInfo(Some(info))) => info.detail_bytes(),
        SeiData::Codec(VvcSeiPayload::GenerativeFaceVideo(info)) => info.detail_bytes(),
        SeiData::Codec(VvcSeiPayload::GenerativeEnhancementFaceVideo(info)) => info.detail_bytes(),
        SeiData::Codec(VvcSeiPayload::SignedContentInitialization(info)) => info.detail_bytes(),
        SeiData::Codec(VvcSeiPayload::TextDescriptionInfo(info)) => info.detail_bytes(),
        SeiData::Codec(VvcSeiPayload::AiUsageRestrictionsRequest(Some(request))) => {
            size_of_val(request.restrictions.as_ref())
        }
        SeiData::Codec(VvcSeiPayload::PackedRegionsInfo(Some(info))) => info.detail_bytes(),
        SeiData::Codec(VvcSeiPayload::ImageFormatMetadata(Some(info))) => info.detail_bytes(),
        SeiData::Codec(VvcSeiPayload::Manifest(m)) => m.detail_bytes(),
        SeiData::Codec(VvcSeiPayload::PrefixIndication(p)) => p.detail_bytes(),
        SeiData::Codec(VvcSeiPayload::NeuralFilterCharacteristics(p)) => p.detail_bytes(),
        SeiData::Codec(VvcSeiPayload::NeuralFilterActivation(p)) => p.detail_bytes(),
        SeiData::Codec(VvcSeiPayload::ProcessingOrder(p)) => p.detail_bytes(),
        SeiData::Codec(VvcSeiPayload::ProcessingOrderNesting(n)) => n.detail_bytes(),
        SeiData::Codec(VvcSeiPayload::ScalableNesting(sn)) => {
            size_of::<VvcScalableNesting>() + sn.retained_heap_bytes()
        }
        SeiData::Registered(value) => size_of::<RegisteredData>() + provider_bytes(value),
        SeiData::Unregistered(value) => value.encoder_info.as_ref().map_or(0, buffer_bytes),
        _ => 0,
    }
}

fn provider_bytes(value: &RegisteredData) -> usize {
    match value.provider.as_ref().map(|p| &p.data) {
        Some(ProviderData::Atsc(atsc)) => atsc
            .cc_data
            .as_ref()
            .map_or(0, |cc| buffer_bytes(&cc.cc_construct)),
        Some(ProviderData::Cta(cta)) => {
            let Some(Application4::Known(hdr)) = &cta.hdr10_plus else {
                return 0;
            };
            let mut bytes = buffer_bytes(&hdr.windows);
            for window in &hdr.windows {
                bytes += buffer_bytes(&window.statistics.distribution);
                if let Some(mapping) = &window.mapping.tone_mapping {
                    bytes += buffer_bytes(&mapping.bezier_curve_anchors);
                }
            }
            for grid in [
                &hdr.targeted_system_display_actual_peak_luminance,
                &hdr.mastering_display_actual_peak_luminance,
            ]
            .into_iter()
            .flatten()
            {
                bytes += buffer_bytes(&grid.row);
                for row in &grid.row {
                    bytes += buffer_bytes(&row.column);
                }
            }
            bytes
        }
        Some(ProviderData::Dolby(_) | ProviderData::Unknown) | None => 0,
    }
}

/// H.266 V4 D.2.1 assigns different payload syntaxes to the two SEI NAL types.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VvcSei {
    Prefix,
    Suffix,
}

impl VvcSei {
    /// Read one SEI EBSP after the NAL header. Envelope errors are fatal.
    /// A complete but malformed payload contributes a local diagnostic.
    pub fn read<C: ByteCursor>(
        self,
        c: &mut C,
        field: FieldSpec,
    ) -> Result<VvcSeiMessages, SeiError> {
        self.read_with_layer(c, field, None, None)
    }

    /// Read an SEI NAL with its header's nuh_layer_id, validating explicit
    /// scalable nesting layer identifiers at their original bit positions.
    pub fn read_in_layer<C: ByteCursor>(
        self,
        c: &mut C,
        field: FieldSpec,
        nal_layer_id: u8,
    ) -> Result<VvcSeiMessages, SeiError> {
        nesting::check_layer(nal_layer_id)?;
        self.read_with_layer(c, field, Some(nal_layer_id), None)
    }

    /// Resolve PT/DUI or GFV/GEFV from the first logical payload byte
    /// in this NAL's RBSP. Unresolved fields keep their original ranges.
    pub fn read_in_layer_with_layouts<C: ByteCursor>(
        self,
        c: &mut C,
        field: FieldSpec,
        nal_layer_id: u8,
        temporal_id: u8,
        resolve: impl Fn(u32) -> Option<VvcTimingLayout>,
        face: impl Fn(u32) -> Option<(face::VvcFaceVideoSignal, face::VvcFaceVideoPredictor)>,
    ) -> Result<VvcSeiMessages, SeiError> {
        nesting::check_layer(nal_layer_id)?;
        self.read_with_layer(
            c,
            field,
            Some(nal_layer_id),
            Some(Lookup {
                temporal_id,
                resolve: &resolve,
                face: &face,
            }),
        )
    }

    fn read_with_layer<C: ByteCursor>(
        self,
        c: &mut C,
        field: FieldSpec,
        nal_layer_id: Option<u8>,
        timing: Option<Lookup<'_>>,
    ) -> Result<VvcSeiMessages, SeiError> {
        check_ebsp_len(c.remaining()).map_err(SeiError::Limit)?;
        let start = c.current_byte_offset() as u32;
        let ebsp = c.remaining_bytes(field);
        let parse = |b: &mut SeiReader<'_>| self.read_rbsp(b, &ebsp, nal_layer_id, timing);
        if C::TRACING {
            let report = inspect_rbsp(Sei::<()>::SCHEMA.root, &ebsp, parse);
            c.mount_subtree_here(start, report.tree);
            report.parsed
        } else {
            wire_codec::decode_rbsp(&ebsp, parse)
        }
    }

    fn read_rbsp(
        self,
        b: &mut SeiReader<'_>,
        ebsp: &[u8],
        nal_layer_id: Option<u8>,
        timing: Option<Lookup<'_>>,
    ) -> Result<VvcSeiMessages, SeiError> {
        let mut messages = VvcSeiMessages::default();
        let mut state = ReadState::new(timing);
        read_sei(b, ebsp, &[], SeiMode::Vvc(self), |c, header| {
            messages.read_message(c, self, nal_layer_id, header, &mut state)
        })?;
        messages.check_pu_payload_budget()?;
        Ok(messages)
    }

    pub(super) fn label(self, kind: u32) -> &'static str {
        self.syntax(kind).label()
    }

    fn syntax(self, kind: u32) -> VvcPayloadSyntax {
        use VvcSei::{Prefix, Suffix};
        // H.266 V4 D.2.1. A recognized type in the wrong NAL is reserved_message().
        if self == Prefix
            && let Some(prefix) = PrefixSyntax::from_code(kind)
        {
            return VvcPayloadSyntax::Prefix(prefix);
        }
        VvcPayloadSyntax::Other(match (self, kind) {
            (Prefix, nesting::BUFFERING_PERIOD) => return VvcPayloadSyntax::BufferingPeriod,
            (Prefix, nesting::PICTURE_TIMING) => return VvcPayloadSyntax::PictureTiming,
            (_, 3) => return VvcPayloadSyntax::Filler,
            (_, 4) => return VvcPayloadSyntax::Registered,
            (_, 5) => return VvcPayloadSyntax::Unregistered,
            (Prefix, 19) => return VvcPayloadSyntax::FilmGrainCharacteristics,
            (Prefix, 56) => "green_metadata",
            (Prefix, nesting::DECODING_UNIT_INFO) => return VvcPayloadSyntax::DecodingUnitInfo,
            (Suffix, 132) => return VvcPayloadSyntax::DecodedPictureHash,
            (_, nesting::SCALABLE_NESTING) => return VvcPayloadSyntax::ScalableNesting(self),
            (Prefix, 137) => return VvcPayloadSyntax::MasteringDisplay,
            (Prefix, 144) => return VvcPayloadSyntax::ContentLight,
            (Prefix, 145) => return VvcPayloadSyntax::DependentRap,
            (Prefix, manifest::PREFIX_INDICATION) => return VvcPayloadSyntax::PrefixIndication,
            (Prefix, 202) => return VvcPayloadSyntax::AnnotatedRegions,
            (Prefix, 207) => return VvcPayloadSyntax::ConstrainedRasl,
            (Prefix, 209) => "vdi_sei_envelope",
            (_, VvcNeuralFilterCharacteristics::PAYLOAD_TYPE) => {
                return VvcPayloadSyntax::NeuralFilterCharacteristics;
            }
            (_, VvcNeuralFilterActivation::PAYLOAD_TYPE) => {
                return VvcPayloadSyntax::NeuralFilterActivation { pon: false };
            }
            (_, VvcProcessingOrderNesting::PAYLOAD_TYPE) => {
                return VvcPayloadSyntax::ProcessingOrderNesting(self);
            }
            (_, 215) => return VvcPayloadSyntax::EncoderOptimizationInfo,
            (Prefix, 216) => return VvcPayloadSyntax::SourcePictureTimingInfo,
            (_, 217) => return VvcPayloadSyntax::ObjectMaskInfo,
            (Prefix, VvcTextDescriptionInfo::PAYLOAD_TYPE) => {
                return VvcPayloadSyntax::TextDescriptionInfo;
            }
            (Prefix, VvcSignedContentInitialization::PAYLOAD_TYPE) => {
                return VvcPayloadSyntax::SignedContentInitialization;
            }
            (_, VvcSignedContentSelection::PAYLOAD_TYPE) => {
                return VvcPayloadSyntax::SignedContentSelection;
            }
            (Suffix, VvcSignedContentVerification::PAYLOAD_TYPE) => {
                return VvcPayloadSyntax::SignedContentVerification;
            }
            (Suffix, VvcGenerativeFaceVideo::PAYLOAD_TYPE) => {
                return VvcPayloadSyntax::GenerativeFaceVideo;
            }
            (Suffix, VvcGenerativeEnhancementFaceVideo::PAYLOAD_TYPE) => {
                return VvcPayloadSyntax::GenerativeEnhancementFaceVideo;
            }
            (Prefix, VvcImageFormatMetadata::PAYLOAD_TYPE) => {
                return VvcPayloadSyntax::ImageFormatMetadata;
            }
            _ => return VvcPayloadSyntax::Reserved,
        })
    }
}

#[derive(Clone, Copy)]
enum VvcPayloadSyntax {
    Prefix(PrefixSyntax),
    TextDescriptionInfo,
    SignedContentInitialization,
    SignedContentSelection,
    SignedContentVerification,
    GenerativeFaceVideo,
    GenerativeEnhancementFaceVideo,
    ImageFormatMetadata,
    EncoderOptimizationInfo,
    SourcePictureTimingInfo,
    FilmGrainCharacteristics,
    AnnotatedRegions,
    ObjectMaskInfo,
    PrefixIndication,
    Filler,
    DependentRap,
    ConstrainedRasl,
    Registered,
    Unregistered,
    MasteringDisplay,
    ContentLight,
    BufferingPeriod,
    PictureTiming,
    DecodingUnitInfo,
    DecodedPictureHash,
    ScalableNesting(VvcSei),
    NeuralFilterCharacteristics,
    NeuralFilterActivation { pon: bool },
    ProcessingOrderNesting(VvcSei),
    Reserved,
    Other(&'static str),
}

impl VvcPayloadSyntax {
    // Shared payload and extension handling. Only the caller for a direct or
    // scalable-nested message publishes its declarations and timing.
    fn read_value(
        self,
        c: &mut SeiReader<'_>,
        header: SeiPayload,
        nal_layer_id: Option<u8>,
        timing: Option<Lookup<'_>>,
        detail_budget: usize,
    ) -> (SeiMessage<VvcSeiPayload>, WireCodecResult<()>) {
        let start = c.logical_bits_read();
        let mut interpreted_bits = 0;
        let mut data = SeiData::Opaque;
        let result = payload(c, header, false, |b, h| {
            let parsed = self.decode(b, h, nal_layer_id, timing, detail_budget);
            interpreted_bits = b.logical_bits_read() - start;
            let (value, remainder) = parsed?;
            data = value;
            Ok(remainder)
        });
        // Publish a declaration only after checking the whole bounded payload,
        // including its extension alignment. A framing failure discards this NAL.
        if let Err(error) = &result {
            data = SeiData::Codec(VvcSeiPayload::Invalid(match error {
                WireCodecError::UnexpectedEof { .. } => VvcSeiIssue::Truncated,
                WireCodecError::InvalidData(reason) => VvcSeiIssue::Invalid(reason),
                _ => VvcSeiIssue::Invalid("invalid VVC SEI syntax"),
            }));
        }
        (
            SeiMessage {
                header,
                rbsp_offset: start / 8,
                interpreted_bits,
                data,
            },
            result,
        )
    }

    fn label(self) -> &'static str {
        match self {
            Self::Prefix(syntax) => syntax.label(),
            Self::TextDescriptionInfo => VvcTextDescriptionInfo::SCHEMA.name(),
            Self::GenerativeFaceVideo => VvcGenerativeFaceVideo::SCHEMA.name(),
            Self::GenerativeEnhancementFaceVideo => {
                VvcGenerativeEnhancementFaceVideo::SCHEMA.name()
            }
            Self::SignedContentInitialization => VvcSignedContentInitialization::SCHEMA.name(),
            Self::SignedContentSelection => VvcSignedContentSelection::SCHEMA.name(),
            Self::SignedContentVerification => VvcSignedContentVerification::SCHEMA.name(),
            Self::ImageFormatMetadata => VvcImageFormatMetadata::SCHEMA.name(),
            Self::EncoderOptimizationInfo => VvcEncoderOptimizationInfo::SCHEMA.name(),
            Self::SourcePictureTimingInfo => VvcSourcePictureTiming::SCHEMA.name(),
            Self::FilmGrainCharacteristics => VvcFilmGrainCharacteristics::SCHEMA.name(),
            Self::AnnotatedRegions => VvcAnnotatedRegions::SCHEMA.name(),
            Self::ObjectMaskInfo => VvcObjectMaskInfo::SCHEMA.name(),
            Self::PrefixIndication => VvcSeiPrefixIndication::SCHEMA.name(),
            Self::Filler => Filler::SCHEMA.name(),
            Self::DependentRap => "dependent_rap_indication",
            Self::ConstrainedRasl => "constrained_rasl_encoding_indication",
            Self::Registered => "user_data_registered_itu_t_t35",
            Self::Unregistered => "user_data_unregistered",
            Self::MasteringDisplay => "mastering_display_colour_volume",
            Self::ContentLight => "content_light_level_info",
            Self::BufferingPeriod => VvcBufferingPeriod::SCHEMA.name(),
            Self::PictureTiming => VvcPictureTiming::SCHEMA.name(),
            Self::DecodingUnitInfo => VvcDecodingUnitInfo::SCHEMA.name(),
            Self::DecodedPictureHash => VvcDecodedPictureHash::SCHEMA.name(),
            Self::ScalableNesting(_) => VvcScalableNesting::SCHEMA.name(),
            Self::NeuralFilterCharacteristics => VvcNeuralFilterCharacteristics::SCHEMA.name(),
            Self::NeuralFilterActivation { .. } => VvcNeuralFilterActivation::SCHEMA.name(),
            Self::ProcessingOrderNesting(_) => VvcProcessingOrderNesting::SCHEMA.name(),
            Self::Reserved => "reserved_message",
            Self::Other(name) => name,
        }
    }

    fn decode(
        self,
        c: &mut SeiReader<'_>,
        header: SeiPayload,
        nal_layer_id: Option<u8>,
        timing: Option<Lookup<'_>>,
        detail_budget: usize,
    ) -> WireCodecResult<(SeiData<VvcSeiPayload>, SeiRemainder)> {
        use SeiRemainder::{Extension, Opaque};
        Ok(match self {
            Self::Prefix(syntax) => {
                let value = syntax.decode(c)?;
                let tail = if value.ignores_remainder() {
                    Opaque
                } else {
                    Extension
                };
                (SeiData::Codec(value), tail)
            }
            Self::GenerativeFaceVideo => {
                let candidate = timing.and_then(|lookup| (lookup.face)(c.logical_bits_read() / 8));
                let value = c.scope(VvcGenerativeFaceVideo::SCHEMA.root, |b| {
                    VvcGenerativeFaceVideo::decode(b, Some(header.size), detail_budget, candidate)
                })?;
                let tail = if value.needs_prediction().is_some() {
                    Opaque
                } else {
                    Extension
                };
                (
                    SeiData::Codec(VvcSeiPayload::GenerativeFaceVideo(value)),
                    tail,
                )
            }
            Self::GenerativeEnhancementFaceVideo => {
                let candidate = timing.and_then(|lookup| (lookup.face)(c.logical_bits_read() / 8));
                let value = c.scope(VvcGenerativeEnhancementFaceVideo::SCHEMA.root, |b| {
                    VvcGenerativeEnhancementFaceVideo::decode(
                        b,
                        Some(header.size),
                        detail_budget,
                        candidate,
                    )
                })?;
                let tail = if value.needs_prediction().is_some() {
                    Opaque
                } else {
                    Extension
                };
                (
                    SeiData::Codec(VvcSeiPayload::GenerativeEnhancementFaceVideo(value)),
                    tail,
                )
            }
            Self::SignedContentInitialization => (
                SeiData::Codec(VvcSeiPayload::SignedContentInitialization(Arc::new(
                    c.scope(VvcSignedContentInitialization::SCHEMA.root, |b| {
                        VvcSignedContentInitialization::decode(b, detail_budget)
                    })?,
                ))),
                Extension,
            ),
            Self::SignedContentSelection => (
                SeiData::Codec(VvcSeiPayload::SignedContentSelection(c.scope(
                    VvcSignedContentSelection::SCHEMA.root,
                    VvcSignedContentSelection::decode,
                )?)),
                Extension,
            ),
            Self::SignedContentVerification => (
                SeiData::Codec(VvcSeiPayload::SignedContentVerification(c.scope(
                    VvcSignedContentVerification::SCHEMA.root,
                    VvcSignedContentVerification::decode,
                )?)),
                Extension,
            ),
            Self::ImageFormatMetadata => (
                SeiData::Codec(VvcSeiPayload::ImageFormatMetadata(
                    c.scope(VvcImageFormatMetadata::SCHEMA.root, |b| {
                        VvcImageFormatMetadata::decode(b, detail_budget)
                    })?,
                )),
                Extension,
            ),
            Self::TextDescriptionInfo => (
                SeiData::Codec(VvcSeiPayload::TextDescriptionInfo(
                    c.scope(VvcTextDescriptionInfo::SCHEMA.root, |b| {
                        VvcTextDescriptionInfo::decode(b, detail_budget)
                    })?,
                )),
                Extension,
            ),
            Self::EncoderOptimizationInfo => (
                SeiData::Codec(VvcSeiPayload::EncoderOptimizationInfo(c.scope(
                    VvcEncoderOptimizationInfo::SCHEMA.root,
                    VvcEncoderOptimizationInfo::decode,
                )?)),
                Extension,
            ),
            Self::SourcePictureTimingInfo => (
                SeiData::Codec(VvcSeiPayload::SourcePictureTimingInfo(
                    c.scope(VvcSourcePictureTiming::SCHEMA.root, |b| {
                        VvcSourcePictureTiming::decode(b, timing.map(|ctx| ctx.temporal_id))
                    })?,
                )),
                Extension,
            ),
            Self::FilmGrainCharacteristics => {
                let info = c.scope(VvcFilmGrainCharacteristics::SCHEMA.root, |b| {
                    VvcFilmGrainCharacteristics::decode(
                        b,
                        wire_codec::RbspBitCursor::more_rbsp_data,
                    )
                })?;
                // D.2.1 requires the marker after an extension even if the
                // last new syntax element ended exactly at the byte limit.
                if info.as_ref().is_some_and(|v| v.extension.is_some()) && !c.has_bits(1) {
                    c.bit(Sei::<()>::F.payload_bit_equal_to_one)?;
                }
                (
                    SeiData::Codec(VvcSeiPayload::FilmGrainCharacteristics(info)),
                    Extension,
                )
            }
            Self::AnnotatedRegions => (
                SeiData::Codec(VvcSeiPayload::AnnotatedRegions(c.scope(
                    VvcAnnotatedRegions::SCHEMA.root,
                    VvcAnnotatedRegions::decode,
                )?)),
                Extension,
            ),
            Self::ObjectMaskInfo => (
                SeiData::Codec(VvcSeiPayload::ObjectMaskInfo(
                    c.scope(VvcObjectMaskInfo::SCHEMA.root, VvcObjectMaskInfo::decode)?,
                )),
                Extension,
            ),
            Self::PrefixIndication => (
                SeiData::Codec(VvcSeiPayload::PrefixIndication(c.scope(
                    VvcSeiPrefixIndication::SCHEMA.root,
                    VvcSeiPrefixIndication::decode,
                )?)),
                Extension,
            ),
            Self::Filler => {
                if header.size != 0 {
                    c.byte_field(
                        Filler::F.ff_byte,
                        |source| {
                            for _ in 0..header.size {
                                if source.read_u8(8)? != u8::MAX {
                                    return Err(WireCodecError::InvalidData(
                                        "invalid SEI filler byte",
                                    ));
                                }
                            }
                            Ok(())
                        },
                        super::byte_range,
                    )?;
                }
                (SeiData::Codec(VvcSeiPayload::Filler), Opaque)
            }
            // H.274 §8.11.1 has an empty payload. The association with a TRAIL
            // picture and its active references is a separate H.266 D.12.4 check.
            Self::DependentRap => (
                SeiData::Codec(VvcSeiPayload::DependentRapIndication),
                Extension,
            ),
            // H.266 D.10.1 also conveys information by presence alone.
            Self::ConstrainedRasl => (
                SeiData::Codec(VvcSeiPayload::ConstrainedRaslEncodingIndication),
                Extension,
            ),
            Self::Registered => (
                SeiData::Registered(Box::new(codec_video_metadata::registered(c)?)),
                Opaque,
            ),
            Self::Unregistered => (
                SeiData::Unregistered(user_data::unregistered(c, header.size)?),
                Opaque,
            ),
            Self::MasteringDisplay => (
                SeiData::MasteringDisplay(prefix::mastering_display(c)?),
                Extension,
            ),
            Self::ContentLight => (SeiData::ContentLight(content_light(c)?), Extension),
            Self::BufferingPeriod => {
                let bp = c.scope(VvcBufferingPeriod::SCHEMA.root, VvcBufferingPeriod::decode)?;
                (
                    SeiData::Codec(VvcSeiPayload::BufferingPeriod(Box::new(bp))),
                    Extension,
                )
            }
            Self::PictureTiming => {
                if let Some(timing) = timing
                    && let Some(VvcTimingLayout::Picture(layout)) =
                        (timing.resolve)(c.logical_bits_read() / 8)
                {
                    let value = VvcPictureTiming::read(c, layout, timing.temporal_id)?;
                    (
                        SeiData::Codec(VvcSeiPayload::PictureTiming(Box::new(value))),
                        Extension,
                    )
                } else {
                    (SeiData::Opaque, Opaque)
                }
            }
            Self::DecodingUnitInfo => {
                let layout = timing.and_then(|t| match (t.resolve)(c.logical_bits_read() / 8) {
                    Some(VvcTimingLayout::DecodingUnit(layout)) => Some((layout, t.temporal_id)),
                    _ => None,
                });
                let info = c.scope(VvcDecodingUnitInfo::SCHEMA.root, |c| {
                    VvcDecodingUnitInfo::read(c, layout)
                })?;
                (
                    SeiData::Codec(VvcSeiPayload::DecodingUnitInfo(info)),
                    if layout.is_some() { Extension } else { Opaque },
                )
            }
            Self::DecodedPictureHash => {
                let value =
                    c.scope(VvcDecodedPictureHash::F.hash, VvcDecodedPictureHash::decode)?;
                let tail = if matches!(value.hash(), VvcPictureHash::Reserved { .. }) {
                    Opaque
                } else {
                    Extension
                };
                (
                    SeiData::Codec(VvcSeiPayload::DecodedPictureHash(value)),
                    tail,
                )
            }
            Self::NeuralFilterCharacteristics => {
                let value = c.scope(VvcNeuralFilterCharacteristics::SCHEMA.root, |b| {
                    VvcNeuralFilterCharacteristics::decode(b, Some(header.size), detail_budget)
                })?;
                (
                    SeiData::Codec(VvcSeiPayload::NeuralFilterCharacteristics(value)),
                    Extension,
                )
            }
            Self::NeuralFilterActivation { pon } => {
                let value = c.scope(VvcNeuralFilterActivation::SCHEMA.root, |b| {
                    VvcNeuralFilterActivation::decode(
                        b,
                        pon,
                        detail_budget,
                        wire_codec::RbspBitCursor::more_rbsp_data,
                    )
                })?;
                // A present extension always needs the following marker, even
                // if its final syntax element already ended on a byte boundary.
                if value
                    .activation
                    .as_ref()
                    .is_some_and(|a| a.extension.is_some())
                    && !c.has_bits(1)
                {
                    c.bit(Sei::<()>::F.payload_bit_equal_to_one)?;
                }
                (
                    SeiData::Codec(VvcSeiPayload::NeuralFilterActivation(value)),
                    Extension,
                )
            }
            Self::ProcessingOrderNesting(placement) => {
                let nesting = c.scope(VvcProcessingOrderNesting::SCHEMA.root, |c| {
                    VvcProcessingOrderNesting::decode(
                        c,
                        placement,
                        nal_layer_id,
                        timing,
                        detail_budget,
                    )
                })?;
                (
                    SeiData::Codec(VvcSeiPayload::ProcessingOrderNesting(nesting)),
                    Extension,
                )
            }
            Self::ScalableNesting(placement) => {
                let nesting = c.scope(VvcScalableNesting::SCHEMA.root, |c| {
                    VvcScalableNesting::decode(c, placement, nal_layer_id, timing)
                })?;
                (
                    SeiData::Codec(VvcSeiPayload::ScalableNesting(Box::new(nesting))),
                    Extension,
                )
            }
            Self::Reserved | Self::Other(_) => (SeiData::Opaque, Opaque),
        })
    }
}

#[derive(WireSchema)]
#[wire(name = "filler_payload", spec = media_standards::H274_V4, syntax = "8.2.1", semantics = "8.2.2")]
#[wire_transient(ff_byte, domain = Fixed, hex, doc = "Filler octets, each equal to 0xFF.")]
struct Filler;

// H.266 D.2.1 prefix-only H.274 syntax. Use the schema name for the type
// label and the exact same schema for the payload's indexed fields.
macro_rules! prefix_syntax {
    ($($kind:ident = $code:pat_param => $ty:ident;)+) => {
        #[derive(Clone, Copy)]
        enum PrefixSyntax { $($kind,)+ }

        impl PrefixSyntax {
            fn from_code(kind: u32) -> Option<Self> {
                match kind { $($code => Some(Self::$kind),)+ _ => None }
            }

            fn label(self) -> &'static str {
                match self { $(Self::$kind => $ty::SCHEMA.name(),)+ }
            }

            fn decode(self, b: &mut impl BitCursor) -> WireCodecResult<VvcSeiPayload> {
                match self {
                    $(Self::$kind => b.scope($ty::SCHEMA.root, $ty::decode).map(VvcSeiPayload::$kind),)+
                }
            }
        }
    };
}

prefix_syntax! {
    Manifest = 200 => VvcSeiManifest;
    ProcessingOrder = VvcSeiProcessingOrder::PAYLOAD_TYPE => VvcSeiProcessingOrder;
    SubpictureLevelInfo = nesting::SUBPICTURE_LEVEL_INFO => VvcSubpictureLevelInfo;
    FramePacking = 45 => VvcFramePacking;
    DisplayOrientation = 47 => VvcDisplayOrientation;
    ParameterSetsInclusion = 129 => VvcParameterSetsInclusion;
    ColourTransformInfo = VvcColourTransformInfo::PAYLOAD_TYPE => VvcColourTransformInfo;
    AlternativeTransfer = 147 => VvcAlternativeTransfer;
    AmbientViewing = 148 => VvcAmbientViewing;
    ContentColourVolume = 149 => VvcContentColourVolume;
    EquirectangularProjection = 150 => VvcEquirectangularProjection;
    GeneralizedCubemapProjection = 153 => VvcGeneralizedCubemapProjection;
    SphereRotation = 154 => VvcSphereRotation;
    RegionWisePacking = 155 => VvcRegionWisePacking;
    OmniViewport = 156 => VvcOmniViewport;
    AlphaChannel = 165 => VvcAlphaChannel;
    FrameFieldInfo = 168 => VvcFrameFieldInfo;
    DepthRepresentationInfo = 177 => VvcDepthRepresentationInfo;
    MultiviewAcquisitionInfo = 179 => VvcMultiviewAcquisitionInfo;
    MultiviewViewPosition = 180 => VvcMultiviewViewPosition;
    SampleAspectRatio = 204 => VvcSampleAspectRatio;
    ShutterInterval = 205 => VvcShutterInterval;
    ExtendedDrap = 206 => VvcExtendedDrap;
    ScalabilityDimensionInfo = 208 => VvcScalabilityDimensionInfo;
    PhaseIndication = 212 => VvcPhaseIndication;
    ModalityInfo = 218 => VvcModalityInfo;
    AiUsageRestrictionsRequest = 225 => VvcAiUsageRestrictionsRequest;
    PackedRegionsInfo = VvcPackedRegionsInfo::PAYLOAD_TYPE => VvcPackedRegionsInfo;
}

#[cfg(test)]
mod tests;
