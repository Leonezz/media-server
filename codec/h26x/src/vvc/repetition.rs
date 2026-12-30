//! H.266 V4 D.2.2. Index the complete sei_payload() syntax, including
//! extension bits. A PU can span several NAL units of either SEI kind.

use super::{
    MAX_SEI_DETAIL_HEAP_BYTES, PrefixSyntax, VvcAlternativeTransfer, VvcBufferingPeriod,
    VvcDecodingUnitPrefix, VvcDisplayOrientation, VvcExtendedDrap, VvcFrameFieldInfo,
    VvcPayloadSyntax, VvcSampleAspectRatio, VvcScalableNesting, VvcSei, VvcSeiIssue,
    VvcSeiMessages, VvcSeiPayload, buffer_bytes, dui, film_grain::VvcFilmGrainSignal, nesting,
};
use crate::{SeiData, SeiPayload};
use std::{ops::Range, sync::Arc};
use wire_codec::{WireCodecError, WireCodecResult};

// PicUnitRepConSeiList. In particular 130 is subject to a DU limit, not
// this PU limit. Neither placement nor a message's persistence changes it.
fn constrained(kind: u32) -> bool {
    matches!(kind, 0 | 1 | 19 | 45 | 47 | 56 | 129 | 132 | 133 | 137 | 142 | 144 | 145
        | 147..=150 | 153..=156 | 165 | 168 | 177 | 179 | 180 | 200..=227)
}

fn nested(data: &SeiData<VvcSeiPayload>) -> Option<&VvcSeiMessages> {
    match data {
        SeiData::Codec(VvcSeiPayload::ScalableNesting(sn)) => Some(&sn.nested),
        _ => None,
    }
}

// D.12.13 also uses sei_message(). Keep this iterator separate from
// layer-targeted effects: PON children only participate in the PU limit.
fn pon_children(data: &SeiData<VvcSeiPayload>) -> impl Iterator<Item = (SeiPayload, u32)> + '_ {
    let children = match data {
        SeiData::Codec(VvcSeiPayload::ProcessingOrderNesting(pon)) => pon.entries.as_ref(),
        _ => &[],
    };
    children
        .iter()
        .map(|e| &e.message)
        .filter(|m| constrained(m.header.kind))
        .map(|m| (m.header, m.rbsp_offset))
}

fn pon_records(data: &SeiData<VvcSeiPayload>) -> impl Iterator<Item = (SeiPayload, u32)> + '_ {
    pon_children(data).chain(nested(data).into_iter().flat_map(|inner| {
        inner
            .messages
            .iter()
            .flat_map(|m| pon_children(&m.data))
            .chain(inner.omitted_pon_payloads.iter().copied())
    }))
}

// D.6.1 calls sei_message() for the children. D.2.2 counts the outer 133
// and each constrained child. Recursive scalable nesting is forbidden.
fn records(
    header: SeiPayload,
    offset: u32,
    data: &SeiData<VvcSeiPayload>,
) -> impl Iterator<Item = (SeiPayload, u32)> + '_ {
    constrained(header.kind)
        .then_some((header, offset))
        .into_iter()
        .chain(nested(data).into_iter().flat_map(|inner| {
            inner
                .messages
                .iter()
                .filter(|m| constrained(m.header.kind))
                .map(|m| (m.header, m.rbsp_offset))
                .chain(inner.omitted_pu_payloads.iter().copied())
        }))
}

// D.2.2 compares the complete payloads for all BP messages with the
// same targets. One parsed BP suffices for D.3.2 after that check. Keep
// an index for retained details and a single fallback for omitted ones.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Period {
    Kept(usize),
    Omitted(Box<VvcBufferingPeriod>),
    Invalid(u32, VvcSeiIssue),
}

impl Period {
    pub(super) fn heap_bytes(&self) -> usize {
        match self {
            Self::Kept(_) | Self::Invalid(..) => 0,
            Self::Omitted(bp) => bp.heap_bytes(),
        }
    }
}

/// H.274 §§8.11 and 8.24. Both indications describe a dependent picture.
/// Neither establishes an independently decodable entry point.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VvcDependentRap {
    Drap,
    Extended(VvcExtendedDrap),
}

/// A complete H.274 §8.14, §8.17, §8.25, §8.31, §8.32 or §8.40 message. A missing or
/// malformed message cannot cancel an earlier display declaration.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VvcDisplayUpdate<S> {
    Signalled(S),
    Cancelled,
}

impl<S: Copy> VvcDisplayUpdate<S> {
    fn decoded(value: Option<S>) -> Self {
        value.map_or(Self::Cancelled, Self::Signalled)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ArraySignal {
    MasteringDisplay(crate::MasteringDisplay),
    Packing(super::VvcFramePacking),
    Volume(VvcDisplayUpdate<super::VvcContentColourVolume>),
    Optimization(VvcDisplayUpdate<super::VvcEncoderOptimizationInfo>),
    Shutter(super::VvcShutterInterval),
    SourceTiming(VvcDisplayUpdate<super::VvcSourcePictureTiming>),
}

impl ArraySignal {
    fn from_data(data: &SeiData<VvcSeiPayload>) -> Option<Self> {
        match data {
            SeiData::MasteringDisplay(value) => Some(Self::MasteringDisplay(*value)),
            SeiData::Codec(VvcSeiPayload::FramePacking(value)) => Some(Self::Packing(*value)),
            SeiData::Codec(VvcSeiPayload::ContentColourVolume(value)) => {
                Some(Self::Volume(VvcDisplayUpdate::decoded(*value)))
            }
            SeiData::Codec(VvcSeiPayload::ShutterInterval(value)) => Some(Self::Shutter(*value)),
            SeiData::Codec(VvcSeiPayload::EncoderOptimizationInfo(value)) => {
                Some(Self::Optimization(VvcDisplayUpdate::decoded(*value)))
            }
            SeiData::Codec(VvcSeiPayload::SourcePictureTimingInfo(value)) => {
                Some(Self::SourceTiming(VvcDisplayUpdate::decoded(*value)))
            }
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PictureSignal {
    Transform(u32, VvcDisplayUpdate<bool>),
    AmbientViewing(super::VvcAmbientViewing),
    ContentLight(crate::ContentLight),
    Inclusion(super::VvcParameterSetsInclusion),
    Hash(super::VvcHashSignal),
    Transfer(VvcAlternativeTransfer),
    Field(VvcFrameFieldInfo),
    Grain(VvcFilmGrainSignal),
    Text(crate::VvcTextDescriptionSignal),
    AiUsage(Option<crate::VvcAiUsageSummary>),
    ImageFormat(Option<crate::VvcImageFormatSummary>),
    Modality(VvcDisplayUpdate<super::VvcModalityInfo>),
    Orientation(VvcDisplayUpdate<VvcDisplayOrientation>),
    Phase(super::VvcPhaseIndication),
    AspectRatio(VvcDisplayUpdate<VvcSampleAspectRatio>),
    Rap(VvcDependentRap),
    Regions(Option<super::annotated_regions::VvcRegionSummary>),
}

impl PictureSignal {
    fn from_data(data: &SeiData<VvcSeiPayload>) -> Option<Self> {
        match data {
            SeiData::Codec(VvcSeiPayload::DecodedPictureHash(dph)) => {
                Some(Self::Hash(dph.signal()))
            }
            SeiData::Codec(VvcSeiPayload::ColourTransformInfo(info)) if !info.ignored() => {
                Some(Self::Transform(
                    info.colour_transform_id,
                    VvcDisplayUpdate::decoded(
                        info.transform
                            .as_ref()
                            .map(|v| v.colour_transform_persistence_flag),
                    ),
                ))
            }
            SeiData::Codec(VvcSeiPayload::AmbientViewing(value)) => {
                Some(Self::AmbientViewing(*value))
            }
            SeiData::ContentLight(value) => Some(Self::ContentLight(*value)),
            SeiData::Codec(VvcSeiPayload::ParameterSetsInclusion(info)) => {
                Some(Self::Inclusion(*info))
            }
            SeiData::Codec(VvcSeiPayload::AlternativeTransfer(info)) => Some(Self::Transfer(*info)),
            SeiData::Codec(VvcSeiPayload::FrameFieldInfo(info)) => Some(Self::Field(*info)),
            SeiData::Codec(VvcSeiPayload::AiUsageRestrictionsRequest(info)) => {
                Some(Self::AiUsage(info.as_ref().map(|i| {
                    crate::VvcAiUsageSummary {
                        omitted: true,
                        ..i.summary()
                    }
                })))
            }
            SeiData::Codec(VvcSeiPayload::ImageFormatMetadata(info)) => {
                Some(Self::ImageFormat(info.as_ref().map(|i| {
                    crate::VvcImageFormatSummary {
                        omitted: true,
                        ..i.summary()
                    }
                })))
            }
            SeiData::Codec(VvcSeiPayload::TextDescriptionInfo(info)) => {
                Some(Self::Text(info.signal().omit()))
            }
            SeiData::Codec(VvcSeiPayload::ModalityInfo(info)) => {
                Some(Self::Modality(VvcDisplayUpdate::decoded(*info)))
            }
            SeiData::Codec(VvcSeiPayload::DisplayOrientation(info)) => {
                Some(Self::Orientation(VvcDisplayUpdate::decoded(*info)))
            }
            SeiData::Codec(VvcSeiPayload::PhaseIndication(info)) => Some(Self::Phase(*info)),
            SeiData::Codec(VvcSeiPayload::SampleAspectRatio(info)) => {
                Some(Self::AspectRatio(VvcDisplayUpdate::decoded(*info)))
            }
            SeiData::Codec(VvcSeiPayload::FilmGrainCharacteristics(info)) => {
                Some(Self::Grain(info.as_ref().map_or(
                    VvcFilmGrainSignal::Cancelled,
                    super::VvcFilmGrainCharacteristics::signal,
                )))
            }
            SeiData::Codec(VvcSeiPayload::AnnotatedRegions(info)) => Some(Self::Regions(
                info.as_ref().map(super::VvcAnnotatedRegions::summary),
            )),
            SeiData::Codec(VvcSeiPayload::DependentRapIndication) => {
                Some(Self::Rap(VvcDependentRap::Drap))
            }
            SeiData::Codec(VvcSeiPayload::ExtendedDrap(info)) => {
                Some(Self::Rap(VvcDependentRap::Extended(*info)))
            }
            _ => None,
        }
    }
}

impl VvcSeiMessages {
    fn bp_issue(&self) -> Option<(u32, VvcSeiIssue)> {
        match self.first_bp {
            Some(Period::Invalid(at, issue)) => Some((at, issue)),
            _ => None,
        }
    }

    fn buffering_period(&self) -> Option<&VvcBufferingPeriod> {
        match self.first_bp.as_ref()? {
            Period::Kept(i) => match &self.messages.get(*i)?.data {
                SeiData::Codec(VvcSeiPayload::BufferingPeriod(bp)) => Some(bp),
                _ => None,
            },
            Period::Omitted(bp) => Some(bp),
            Period::Invalid(..) => None,
        }
    }

    /// Implementation budget for PU repetition checks, independent of
    /// the Wire tree and optional details. At most 384 KiB of extra ranges
    /// per NAL, including children of omitted scalable nesting messages.
    pub const MAX_PU_PAYLOADS: usize = 32 * 1024;

    /// Bound explicit OLS, subpicture, SDI and OMI targets in one NAL and expanded
    /// associations in one AU, independently of detail retention.
    pub const MAX_LAYER_TARGETS: usize = 64 * 1024;

    /// Number of PicUnitRepConSeiList payloads, including nested messages.
    pub fn pu_payload_count(&self) -> usize {
        self.pu_payload_count
    }

    /// Layers addressed by complete H.266 D.10 indications, including
    /// nested and subpicture targets beyond the retained detail prefix.
    /// The caller supplies the layer of this SEI NAL unit.
    pub fn constrained_rasl_layers(&self, nal_layer_id: u8) -> u64 {
        self.crei_additional
            .map_or(0, |more| layer_mask(nal_layer_id, more))
    }

    /// A complete H.274 §8.16 message at a logical offset returned by
    /// [`Self::layer_payloads`]. A reserved suffix payload or malformed
    /// prefix has no interpretation, even if its payload type matches.
    pub fn frame_field_at(&self, header: SeiPayload, offset: u32) -> Option<VvcFrameFieldInfo> {
        if !matches!(
            PrefixSyntax::from_code(header.kind),
            Some(PrefixSyntax::FrameFieldInfo)
        ) {
            return None;
        }
        match self.picture_signal_at(offset)? {
            PictureSignal::Field(info) => Some(info),
            _ => None,
        }
    }

    /// H.274 §8.26.2 CTI ID and cancellation or persistence flag at a
    /// logical payload offset from [`Self::layer_payloads`]. Includes
    /// detail-omitted messages. Reserved and malformed messages do not
    /// supply updates. The caller must still exclude monochrome targets.
    pub fn colour_transform_at(&self, offset: u32) -> Option<(u32, VvcDisplayUpdate<bool>)> {
        match self.picture_signal_at(offset)? {
            PictureSignal::Transform(id, update) => Some((id, update)),
            _ => None,
        }
    }

    /// H.274 §8.5 signal at a logical offset returned by [`Self::layer_payloads`].
    /// Only a complete prefix message can supply a model or cancel it.
    pub fn film_grain_at(&self, header: SeiPayload, offset: u32) -> Option<VvcFilmGrainSignal> {
        if !matches!(
            VvcSei::Prefix.syntax(header.kind),
            VvcPayloadSyntax::FilmGrainCharacteristics
        ) {
            return None;
        }
        match self.picture_signal_at(offset)? {
            PictureSignal::Grain(info) => Some(info),
            _ => None,
        }
    }

    /// H.274 §8.9 display colour volume, including nested and detail-omitted messages.
    pub fn mastering_display_at(
        &self,
        header: SeiPayload,
        offset: u32,
    ) -> Option<crate::MasteringDisplay> {
        if !matches!(
            VvcSei::Prefix.syntax(header.kind),
            VvcPayloadSyntax::MasteringDisplay
        ) {
            return None;
        }
        match self.array_signal_at(offset)? {
            ArraySignal::MasteringDisplay(value) => Some(value),
            _ => None,
        }
    }

    /// H.274 §8.10 light level bounds, including nested and detail-omitted messages.
    pub fn content_light_at(&self, header: SeiPayload, offset: u32) -> Option<crate::ContentLight> {
        if !matches!(
            VvcSei::Prefix.syntax(header.kind),
            VvcPayloadSyntax::ContentLight
        ) {
            return None;
        }
        match self.picture_signal_at(offset)? {
            PictureSignal::ContentLight(value) => Some(value),
            _ => None,
        }
    }

    /// H.274 §8.13 viewing environment, including nested and detail-omitted messages.
    pub fn ambient_viewing_at(
        &self,
        header: SeiPayload,
        offset: u32,
    ) -> Option<super::VvcAmbientViewing> {
        if !matches!(
            VvcSei::Prefix.syntax(header.kind),
            VvcPayloadSyntax::Prefix(PrefixSyntax::AmbientViewing)
        ) {
            return None;
        }
        match self.picture_signal_at(offset)? {
            PictureSignal::AmbientViewing(value) => Some(value),
            _ => None,
        }
    }

    /// Complete suffix DPH declarations in message order, before merging
    /// by method. Each has its logical RBSP payload offset, target layer
    /// mask and subpicture IDs (empty for a direct declaration). This
    /// includes omitted details and reserved methods. A malformed payload
    /// or wrapper does not establish a component count.
    pub fn picture_hash_signals(
        &self,
        nal_layer_id: u8,
    ) -> impl Iterator<Item = (u32, u64, &[u16], super::VvcHashSignal)> + '_ {
        // H.266 D.2.2 explicitly excludes 132 from the AU-wide equality
        // rule. Reuse the layer selections without joining layer_payloads.
        self.layer_records(nal_layer_id, |kind| kind == nesting::DECODED_PICTURE_HASH)
            .filter_map(|(_, offset, mask, ids)| {
                let PictureSignal::Hash(signal) = self.picture_signal_at(offset)? else {
                    return None;
                };
                Some((offset, mask, ids, signal))
            })
    }

    /// A complete H.274 §8.7 prefix declaration, including nested and
    /// detail-omitted messages. The offset comes from [`Self::layer_payloads`].
    pub fn parameter_sets_inclusion_at(
        &self,
        header: SeiPayload,
        offset: u32,
    ) -> Option<super::VvcParameterSetsInclusion> {
        if !matches!(
            PrefixSyntax::from_code(header.kind),
            Some(PrefixSyntax::ParameterSetsInclusion)
        ) {
            return None;
        }
        match self.picture_signal_at(offset)? {
            PictureSignal::Inclusion(update) => Some(update),
            _ => None,
        }
    }

    /// A complete H.274 §8.12 prefix declaration, including nested and
    /// detail-omitted messages. The offset comes from [`Self::layer_payloads`].
    pub fn alternative_transfer_at(
        &self,
        header: SeiPayload,
        offset: u32,
    ) -> Option<VvcAlternativeTransfer> {
        if !matches!(
            PrefixSyntax::from_code(header.kind),
            Some(PrefixSyntax::AlternativeTransfer)
        ) {
            return None;
        }
        match self.picture_signal_at(offset)? {
            PictureSignal::Transfer(update) => Some(update),
            _ => None,
        }
    }

    /// Complete H.274 §8.6 prefix message. The original codes remain
    /// available even for declarations ignored by the decoder.
    pub fn frame_packing_at(
        &self,
        header: SeiPayload,
        offset: u32,
    ) -> Option<super::VvcFramePacking> {
        if !matches!(
            PrefixSyntax::from_code(header.kind),
            Some(PrefixSyntax::FramePacking)
        ) {
            return None;
        }
        match self.array_signal_at(offset)? {
            ArraySignal::Packing(value) => Some(value),
            _ => None,
        }
    }

    /// Complete H.274 §8.14 syntax, independent of the active VUI and
    /// ATC. A cancelled declaration remains distinct from missing data.
    pub fn content_colour_volume_at(
        &self,
        header: SeiPayload,
        offset: u32,
    ) -> Option<VvcDisplayUpdate<super::VvcContentColourVolume>> {
        if !matches!(
            PrefixSyntax::from_code(header.kind),
            Some(PrefixSyntax::ContentColourVolume)
        ) {
            return None;
        }
        match self.array_signal_at(offset)? {
            ArraySignal::Volume(update) => Some(update),
            _ => None,
        }
    }

    /// A complete H.274 §8.27 prefix message at a logical RBSP offset.
    /// The active SPS of each addressed picture supplies the sublayer bound.
    pub fn shutter_interval_at(
        &self,
        header: SeiPayload,
        offset: u32,
    ) -> Option<super::VvcShutterInterval> {
        if !matches!(
            PrefixSyntax::from_code(header.kind),
            Some(PrefixSyntax::ShutterInterval)
        ) {
            return None;
        }
        match self.array_signal_at(offset)? {
            ArraySignal::Shutter(sii) => Some(sii),
            _ => None,
        }
    }

    /// Complete H.274 §8.32 prefix syntax including cancellation. The offset
    /// is relative to the entire NAL's RBSP even for nested declarations.
    pub fn source_picture_timing_at(
        &self,
        header: SeiPayload,
        offset: u32,
    ) -> Option<VvcDisplayUpdate<super::VvcSourcePictureTiming>> {
        if !matches!(
            VvcSei::Prefix.syntax(header.kind),
            VvcPayloadSyntax::SourcePictureTimingInfo
        ) {
            return None;
        }
        match self.array_signal_at(offset)? {
            ArraySignal::SourceTiming(update) => Some(update),
            _ => None,
        }
    }

    /// Complete H.274 §8.31 prefix or suffix, including cancellation
    /// and reserved codes. Nested offsets are relative to the full RBSP.
    pub fn encoder_optimization_at(
        &self,
        header: SeiPayload,
        offset: u32,
    ) -> Option<VvcDisplayUpdate<super::VvcEncoderOptimizationInfo>> {
        if !matches!(
            VvcSei::Prefix.syntax(header.kind),
            VvcPayloadSyntax::EncoderOptimizationInfo
        ) {
            return None;
        }
        match self.array_signal_at(offset)? {
            ArraySignal::Optimization(update) => Some(update),
            _ => None,
        }
    }

    fn array_signal_at(&self, offset: u32) -> Option<ArraySignal> {
        self.signal_at(
            offset,
            |list| {
                let i = list
                    .omitted_arrays
                    .binary_search_by_key(&offset, |entry| entry.0)
                    .ok()?;
                Some(list.omitted_arrays[i].1)
            },
            ArraySignal::from_data,
        )
    }

    /// H.274 §8.29.2 sampling phase, including nested and detail-omitted
    /// messages at logical payload offsets from [`Self::layer_payloads`].
    pub fn phase_indication_at(
        &self,
        header: SeiPayload,
        offset: u32,
    ) -> Option<super::VvcPhaseIndication> {
        if !matches!(
            PrefixSyntax::from_code(header.kind),
            Some(PrefixSyntax::PhaseIndication)
        ) {
            return None;
        }
        match self.picture_signal_at(offset)? {
            PictureSignal::Phase(info) => Some(info),
            _ => None,
        }
    }

    /// H.274 §8.38. Original request at an offset returned by
    /// [`Self::layer_payloads`], including scalable nesting and omitted detail.
    pub fn ai_usage_at(&self, header: SeiPayload, offset: u32) -> Option<crate::VvcAiUsageRef<'_>> {
        use crate::VvcAiUsageRef::{Cancelled, Detail, Omitted};
        if !matches!(
            PrefixSyntax::from_code(header.kind),
            Some(PrefixSyntax::AiUsageRestrictionsRequest)
        ) {
            return None;
        }
        self.signal_at(
            offset,
            |list| match list.omitted_signal(offset)? {
                PictureSignal::AiUsage(signal) => Some(signal.map_or(Cancelled, Omitted)),
                _ => None,
            },
            |data| match data {
                SeiData::Codec(VvcSeiPayload::AiUsageRestrictionsRequest(info)) => {
                    Some(info.as_ref().map_or(Cancelled, Detail))
                }
                _ => None,
            },
        )
    }

    /// H.274 §8.40. Image metadata at a logical payload offset returned by
    /// Self::layer_payloads, including omitted or scalable-nested messages.
    pub fn image_format_at(
        &self,
        header: SeiPayload,
        offset: u32,
    ) -> Option<crate::VvcImageFormatRef<'_>> {
        use crate::VvcImageFormatRef::{Cancelled, Detail, Omitted};
        if header.kind != super::VvcImageFormatMetadata::PAYLOAD_TYPE {
            return None;
        }
        self.signal_at(
            offset,
            |list| match list.omitted_signal(offset)? {
                PictureSignal::ImageFormat(signal) => Some(signal.map_or(Cancelled, Omitted)),
                _ => None,
            },
            |data| match data {
                SeiData::Codec(VvcSeiPayload::ImageFormatMetadata(info)) => {
                    Some(info.as_ref().map_or(Cancelled, Detail))
                }
                _ => None,
            },
        )
    }

    /// H.274 §8.35. A text description at an offset from
    /// [`Self::layer_payloads`], including nested and omitted declarations.
    pub fn text_description_at(
        &self,
        header: SeiPayload,
        offset: u32,
    ) -> Option<crate::VvcTextDescriptionRef<'_>> {
        use crate::VvcTextDescriptionRef::{Detail, Omitted};
        if header.kind != super::VvcTextDescriptionInfo::PAYLOAD_TYPE {
            return None;
        }
        self.signal_at(
            offset,
            |list| match list.omitted_signal(offset)? {
                PictureSignal::Text(signal) => Some(Omitted(signal)),
                _ => None,
            },
            |data| match data {
                SeiData::Codec(VvcSeiPayload::TextDescriptionInfo(info)) => Some(Detail(info)),
                _ => None,
            },
        )
    }

    /// H.274 §8.34 update at a logical offset returned by [`Self::layer_payloads`].
    pub fn modality_at(
        &self,
        header: SeiPayload,
        offset: u32,
    ) -> Option<VvcDisplayUpdate<super::VvcModalityInfo>> {
        if !matches!(
            PrefixSyntax::from_code(header.kind),
            Some(PrefixSyntax::ModalityInfo)
        ) {
            return None;
        }
        match self.picture_signal_at(offset)? {
            PictureSignal::Modality(update) => Some(update),
            _ => None,
        }
    }

    /// H.274 §8.25 update at a logical offset returned by [`Self::layer_payloads`].
    pub fn display_orientation_at(
        &self,
        header: SeiPayload,
        offset: u32,
    ) -> Option<VvcDisplayUpdate<VvcDisplayOrientation>> {
        if !matches!(
            PrefixSyntax::from_code(header.kind),
            Some(PrefixSyntax::DisplayOrientation)
        ) {
            return None;
        }
        match self.picture_signal_at(offset)? {
            PictureSignal::Orientation(update) => Some(update),
            _ => None,
        }
    }

    /// H.274 §8.17 update at a logical offset returned by [`Self::layer_payloads`].
    pub fn sample_aspect_ratio_at(
        &self,
        header: SeiPayload,
        offset: u32,
    ) -> Option<VvcDisplayUpdate<VvcSampleAspectRatio>> {
        if !matches!(
            PrefixSyntax::from_code(header.kind),
            Some(PrefixSyntax::SampleAspectRatio)
        ) {
            return None;
        }
        match self.picture_signal_at(offset)? {
            PictureSignal::AspectRatio(update) => Some(update),
            _ => None,
        }
    }

    /// A complete dependent RAP message at the logical offset supplied
    /// by [`Self::layer_payloads`]. A suffix with the same type code is
    /// reserved, and an incomplete message cannot signal a RAP.
    pub fn dependent_rap_at(&self, header: SeiPayload, offset: u32) -> Option<VvcDependentRap> {
        let syntax = VvcSei::Prefix.syntax(header.kind);
        if !matches!(
            syntax,
            VvcPayloadSyntax::DependentRap | VvcPayloadSyntax::Prefix(PrefixSyntax::ExtendedDrap)
        ) {
            return None;
        }
        match self.picture_signal_at(offset)? {
            PictureSignal::Rap(info) => Some(info),
            _ => None,
        }
    }

    fn omitted_signal(&self, offset: u32) -> Option<PictureSignal> {
        let i = self
            .omitted_picture_signals
            .binary_search_by_key(&offset, |entry| entry.0)
            .ok()?;
        Some(self.omitted_picture_signals[i].1)
    }

    fn picture_signal_at(&self, offset: u32) -> Option<PictureSignal> {
        self.signal_at(
            offset,
            |list| list.omitted_signal(offset),
            PictureSignal::from_data,
        )
    }

    /// Valid H.274 §8.18 update at an offset returned by [`Self::layer_payloads`].
    /// A reserved suffix or a malformed prefix supplies no update.
    pub fn annotated_regions_at(
        &self,
        header: SeiPayload,
        offset: u32,
    ) -> Option<super::annotated_regions::VvcAnnotatedRegionsRef<'_>> {
        use super::annotated_regions::VvcAnnotatedRegionsRef::{Cancelled, Detail, Summary};
        if !matches!(
            VvcSei::Prefix.syntax(header.kind),
            VvcPayloadSyntax::AnnotatedRegions
        ) {
            return None;
        }
        self.signal_at(
            offset,
            |list| match list.omitted_signal(offset)? {
                PictureSignal::Regions(v) => Some(v.map_or(Cancelled, |summary| Summary {
                    summary,
                    changes: list.omitted_regions.as_ref().and_then(|r| r.get(offset)),
                })),
                _ => None,
            },
            |data| match data {
                SeiData::Codec(VvcSeiPayload::AnnotatedRegions(v)) => {
                    Some(v.as_ref().map_or(Cancelled, Detail))
                }
                _ => None,
            },
        )
    }

    /// Valid DRI at a logical payload offset from [`Self::layer_payloads`].
    /// Beyond the detail budget only the first update for each target
    /// layer and scope class is needed to bind whole-picture values.
    pub fn depth_representation_at(
        &self,
        header: SeiPayload,
        offset: u32,
    ) -> Option<&super::VvcDepthRepresentationInfo> {
        if !matches!(
            VvcSei::Prefix.syntax(header.kind),
            VvcPayloadSyntax::Prefix(PrefixSyntax::DepthRepresentationInfo)
        ) {
            return None;
        }
        self.signal_at(
            offset,
            |list| list.omitted_depth.as_ref()?.get(offset),
            |data| match data {
                SeiData::Codec(VvcSeiPayload::DepthRepresentationInfo(dri)) => Some(dri),
                _ => None,
            },
        )
    }

    fn omitted_declaration(&self, offset: u32) -> Option<&super::VvcSeiDeclaration> {
        let n = self.omitted_declarations.partition_point(|m| m.1 < offset);
        let (_, off, declaration) = self.omitted_declarations.get(n)?;
        (*off == offset).then_some(declaration)
    }

    /// ACI at a logical RBSP payload offset, including explicit cancellation.
    /// Ignore a reserved use (§8.23.2) even when the message is retained.
    pub fn alpha_channel_at(
        &self,
        header: SeiPayload,
        offset: u32,
    ) -> Option<super::VvcAlphaSignal> {
        if !matches!(
            VvcSei::Prefix.syntax(header.kind),
            VvcPayloadSyntax::Prefix(PrefixSyntax::AlphaChannel)
        ) {
            return None;
        }
        self.signal_at(
            offset,
            |list| match list.omitted_declaration(offset)? {
                super::VvcSeiDeclaration::AlphaChannel { update, .. } => Some(*update),
                _ => None,
            },
            |data| match data {
                SeiData::Codec(VvcSeiPayload::AlphaChannel(info)) => {
                    super::VvcAlphaSignal::from_message(*info)
                }
                _ => None,
            },
        )
    }

    /// Valid OMI at an offset returned by [`Self::layer_payloads`]. A missing
    /// record and an explicit cancellation carry different semantics.
    pub fn object_mask_at(
        &self,
        header: SeiPayload,
        offset: u32,
    ) -> Option<super::object_mask::VvcObjectMaskRef<'_>> {
        use super::object_mask::VvcObjectMaskRef::{Cancelled, Detail, Summary};
        if !matches!(
            VvcSei::Prefix.syntax(header.kind),
            VvcPayloadSyntax::ObjectMaskInfo
        ) {
            return None;
        }
        self.signal_at(
            offset,
            |list| {
                let super::VvcSeiDeclaration::ObjectMaskInfo { update, .. } =
                    list.omitted_declaration(offset)?
                else {
                    return None;
                };
                Some(update.as_ref().map_or(Cancelled, Summary))
            },
            |data| match data {
                SeiData::Codec(VvcSeiPayload::ObjectMaskInfo(info)) => {
                    Some(info.as_ref().map_or(Cancelled, Detail))
                }
                _ => None,
            },
        )
    }

    pub(super) fn signal_at<'a, T>(
        &'a self,
        offset: u32,
        omitted: impl Fn(&'a Self) -> Option<T>,
        retained: impl Fn(&'a SeiData<VvcSeiPayload>) -> Option<T>,
    ) -> Option<T> {
        // Each wrapper starts before its children. Both levels record
        // offsets in the same RBSP. D.6.2 forbids recursive nesting.
        let mut list = self;
        for _ in 0..=1 {
            if let Some(info) = omitted(list) {
                return Some(info);
            }
            let end = list.messages.partition_point(|m| m.rbsp_offset <= offset);
            let m = list.messages[..end].last()?;
            if m.rbsp_offset == offset {
                return retained(&m.data);
            }
            list = nested(&m.data)?;
        }
        None
    }

    /// D.2.2 payload headers and logical byte offsets in this NAL's RBSP.
    /// The offset addresses the first byte after the payload size field.
    pub fn pu_payloads(&self) -> impl Iterator<Item = (SeiPayload, u32)> + '_ {
        self.messages
            .iter()
            .flat_map(|m| records(m.header, m.rbsp_offset, &m.data))
            .chain(self.omitted_pu_payloads.iter().copied())
            .chain(self.messages.iter().flat_map(|m| pon_records(&m.data)))
            .chain(self.omitted_pon_payloads.iter().copied())
    }

    fn keep_picture_signal(&mut self, offset: u32, data: &SeiData<VvcSeiPayload>) {
        if let SeiData::Codec(VvcSeiPayload::PackedRegionsInfo(info)) = data {
            self.keep_pri(offset, info);
        } else if let Some(info) = PictureSignal::from_data(data) {
            self.omitted_picture_signals.push((offset, info));
        } else if let Some(info) = ArraySignal::from_data(data) {
            self.omitted_arrays.push((offset, info));
        }
    }

    pub(super) fn record_pu_payloads(
        &mut self,
        header: SeiPayload,
        offset: u32,
        data: &mut SeiData<VvcSeiPayload>,
        omitted: bool,
    ) {
        // D.2.1 and H.274 §8.41.2: a suffix message with the same
        // payloadType is reserved. Require a successfully parsed message,
        // including its extension and, for nested SEI, its whole wrapper.
        match data {
            SeiData::Codec(VvcSeiPayload::ConstrainedRaslEncodingIndication) => {
                self.crei_additional.get_or_insert(0);
            }
            SeiData::Codec(VvcSeiPayload::ScalableNesting(sn))
                if sn.nested.crei_additional.is_some() =>
            {
                *self.crei_additional.get_or_insert(0) |= additional(sn);
            }
            _ => {}
        }
        // H.274 §8.2.2: all bytes are ff_byte. Filler has no PU limit.
        if matches!(data, SeiData::Codec(VvcSeiPayload::Filler)) {
            if let Some((first, _)) = self.fillers[0] {
                if first.size != header.size {
                    self.fillers[1].get_or_insert((header, offset));
                }
            } else {
                self.fillers[0] = Some((header, offset));
            }
        }
        if header.kind == nesting::BUFFERING_PERIOD && self.first_bp.is_none() {
            self.first_bp = match data {
                SeiData::Codec(VvcSeiPayload::BufferingPeriod(bp)) => Some(if omitted {
                    Period::Omitted(bp.clone())
                } else {
                    Period::Kept(self.messages.len())
                }),
                SeiData::Codec(VvcSeiPayload::Invalid(issue)) => {
                    Some(Period::Invalid(offset, *issue))
                }
                _ => None,
            };
        }
        // An invalid first SLI must not borrow the next message's fields.
        if header.kind == nesting::SUBPICTURE_LEVEL_INFO
            && !matches!(data, SeiData::Opaque)
            && self.first_sli.is_none()
        {
            let summary = match data {
                SeiData::Codec(VvcSeiPayload::SubpictureLevelInfo(v)) => Some(v.summary()),
                _ => None,
            };
            self.first_sli = Some((offset, summary));
        }
        let duis = self.duis.record(header, offset, data, omitted);
        // Both supported containers (133 and 214) are themselves in the list.
        if !constrained(header.kind) {
            return;
        }
        self.pu_payload_count +=
            1 + nested(data).map_or(0, Self::pu_payload_count) + pon_children(data).count();
        if self.pu_payload_count > Self::MAX_PU_PAYLOADS {
            return;
        }
        // Charge shared tables once, regardless of optional detail retention.
        self.targeted_ids += match data {
            // Include unknown children in the same hard work limit, even
            // when detailed payloads were dropped or this PON is nested.
            SeiData::Codec(VvcSeiPayload::ProcessingOrderNesting(pon)) => {
                pon.entries.len() + pon.pon_target_po_id.len()
            }
            SeiData::Codec(VvcSeiPayload::ProcessingOrder(spo)) => spo.entries.len(),
            // Bound the number of base descriptors that survive optional
            // omission. Element values stay in the original message only.
            SeiData::Codec(VvcSeiPayload::GenerativeFaceVideo(v))
                if v.gfv_base_pic_flag == Some(true) && !v.ignored() =>
            {
                v.matrices
                    .as_ref()
                    .and_then(|m| m.layout.as_ref())
                    .map_or(0, |m| m.types.len())
            }
            SeiData::Codec(VvcSeiPayload::GenerativeEnhancementFaceVideo(v))
                if v.gefv_base_pic_flag == Some(true) && !v.ignored() =>
            {
                v.matrices
                    .as_ref()
                    .and_then(|m| m.layout.as_ref())
                    .map_or(0, |m| m.sizes.len())
            }
            SeiData::Codec(VvcSeiPayload::NeuralFilterCharacteristics(c)) => {
                c.properties.as_ref().map_or(0, |p| {
                    p.format.input_pictures() + p.format.nnpfc_interpolated_pics.len()
                })
            }
            SeiData::Codec(VvcSeiPayload::NeuralFilterActivation(a)) => a
                .activation
                .as_ref()
                .map_or(0, |p| p.nnpfa_output_flag.len()),
            SeiData::Codec(VvcSeiPayload::ScalableNesting(sn)) => {
                sn.ols_indices().map_or(0, <[u16]>::len)
                    + sn.subpicture_ids().map_or(0, <[u16]>::len)
                    + sn.nested.targeted_ids
            }
            SeiData::Codec(VvcSeiPayload::ObjectMaskInfo(Some(info))) => info.pictures.len(),
            SeiData::Codec(VvcSeiPayload::ScalabilityDimensionInfo(sdi)) => sdi
                .layers
                .iter()
                .map(|l| 1 + l.sdi_associated_primary_layer_idx.len())
                .sum(),
            _ => 0,
        };
        if self.targeted_ids > Self::MAX_LAYER_TARGETS {
            return;
        }
        if let SeiData::Codec(VvcSeiPayload::ScalableNesting(sn)) = data
            && omitted
            && scoped(sn)
        {
            self.omitted_targets
                .get_or_insert_with(Default::default)
                .push(sn, duis);
        }
        self.index_processing(header, offset, data, omitted);
        self.index_neural(header, offset, data, omitted);
        self.index_signed_content(header, offset, data);
        self.index_face_video(header, offset, data, omitted);
        self.keep_regions(offset, data, omitted);
        self.keep_omni(offset, data, omitted);
        if omitted {
            self.keep_declarations(header, offset, data);
            self.omitted_pon_payloads.extend(pon_records(data));
            // Keep the parsed fields only when dropping their owning
            // message. Every entry is charged to MAX_PU_PAYLOADS above.
            if let Some(inner) = nested(data) {
                for m in &inner.messages {
                    self.keep_picture_signal(m.rbsp_offset, &m.data);
                }
                self.omitted_picture_signals
                    .extend_from_slice(&inner.omitted_picture_signals);
                self.omitted_arrays.extend_from_slice(&inner.omitted_arrays);
                if let Some(pri) = &inner.omitted_pri {
                    for (offset, info) in &pri.entries {
                        self.keep_pri(*offset, info);
                    }
                }
            } else {
                self.keep_picture_signal(offset, data);
            }
            for entry in records(header, offset, data) {
                self.omitted_pu_payloads.push(entry);
            }
        }
    }

    pub(super) fn check_pu_payload_budget(&self) -> WireCodecResult<()> {
        if self.pu_payload_count > Self::MAX_PU_PAYLOADS {
            return Err(WireCodecError::LengthOverflow {
                value: self.pu_payload_count,
                max: Self::MAX_PU_PAYLOADS,
            });
        }
        self.duis.check_budget()?;
        if let Some(pri) = &self.omitted_pri {
            pri.check_budget()?;
        }
        if let Some(targets) = &self.omitted_targets
            && targets.bp_bytes > MAX_SEI_DETAIL_HEAP_BYTES
        {
            return Err(WireCodecError::LengthOverflow {
                value: targets.bp_bytes,
                max: MAX_SEI_DETAIL_HEAP_BYTES,
            });
        }
        if self.targeted_ids > Self::MAX_LAYER_TARGETS {
            return Err(WireCodecError::LengthOverflow {
                value: self.targeted_ids,
                max: Self::MAX_LAYER_TARGETS,
            });
        }
        Ok(())
    }
}

// D.2.2 compares layer-targeted content within an AU, independently of
// the PU repetition limit. CTI (142) instead compares only equal IDs
// under H.274 §8.26.2. TDI (219) has separate CLVS rules per purpose
// and ID (§8.35.2). 211 has a separate rule keyed by nnpfa_target_id.
// OLS timing and DU messages need different association information.
fn layer_content(kind: u32) -> bool {
    nesting::vcl_associated(kind) && !matches!(kind, 132 | 201 | 210 | 211 | 213 | 214 | 220..=224)
}

// Additional target layers only. D.6.2 also includes the NAL layer itself.
pub(super) fn additional(sn: &VvcScalableNesting) -> u64 {
    if sn.all_layers() {
        u64::MAX
    } else {
        sn.additional_layer_ids()
            .unwrap_or_default()
            .iter()
            .fold(0, |mask, id| mask | (1u64 << id))
    }
}

// Record spans include the header, but the stored offset points after
// that header. Only a final empty child can start at the exclusive end.
// A sibling's own header places its payload strictly beyond that end.
fn contains_payload(children: &Range<u32>, header: SeiPayload, offset: u32) -> bool {
    offset >= children.start
        && offset
            .checked_add(header.size)
            .is_some_and(|end| end <= children.end)
}

// Retained wrappers already own the target lists. For omitted wrappers,
// index only nontrivial selections, once per wrapper rather than per child.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Selection {
    children: Range<u32>,
    additional: u64,
    id_bits: Option<u8>,
    ids: Range<u32>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct OlsSelection {
    bp: Option<Arc<VvcBufferingPeriod>>,
    bp_issue: Option<(u32, VvcSeiIssue)>,
    pt: Option<super::VvcPictureTimingPayload>,
    sli: Option<(u32, Option<super::VvcSubpictureLevelSummary>)>,
    duis: Range<u32>,
    children: Range<u32>,
    timing: nesting::Timing,
    ids: Range<u32>,
    subpictures: Range<u32>,
    id_bits: Option<u8>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Selections {
    // Independently bound BP fallbacks for discarded wrappers. A
    // direct timing group needs at most one BP per NAL.
    bp_bytes: usize,
    ranges: Vec<Selection>,
    ols: Vec<OlsSelection>,
    ids: Vec<u16>,
}

impl Selections {
    fn push(&mut self, sn: &VvcScalableNesting, duis: Range<u32>) {
        let children = sn.record_range();
        let children = children.start as u32..children.end as u32;
        if let Some(ids) = sn.ols_indices() {
            let ids = self.extend(ids);
            let subpictures = self.extend(sn.subpicture_ids().unwrap_or_default());
            let bp = sn.nested.buffering_period().and_then(|bp| {
                // Repeated wrappers can share the same interpretation.
                // Payload agreement still compares full RBSP bytes.
                if let Some(prior) = self.ols.last().and_then(|s| s.bp.as_ref())
                    && prior.as_ref() == bp
                {
                    return Some(Arc::clone(prior));
                }
                self.bp_bytes = self
                    .bp_bytes
                    .saturating_add(bp.heap_bytes() + 2 * size_of::<usize>());
                (self.bp_bytes <= MAX_SEI_DETAIL_HEAP_BYTES).then(|| Arc::new(bp.clone()))
            });
            self.ols.push(OlsSelection {
                bp,
                bp_issue: sn.nested.bp_issue(),
                pt: sn.nested.first_pt,
                sli: sn.nested.first_sli,
                duis,
                children,
                timing: sn.nested.timing_codes(),
                ids,
                subpictures,
                id_bits: sn.subpicture_id_bits(),
            });
        } else {
            let ids = self.extend(sn.subpicture_ids().unwrap_or_default());
            self.ranges.push(Selection {
                children,
                additional: additional(sn),
                id_bits: sn.subpicture_id_bits(),
                ids,
            });
        }
    }

    fn extend(&mut self, ids: &[u16]) -> Range<u32> {
        let start = self.ids.len();
        self.ids.extend_from_slice(ids);
        start as u32..self.ids.len() as u32
    }

    pub(super) fn heap_bytes(&self) -> usize {
        size_of::<Self>()
            + buffer_bytes(&self.ranges)
            + buffer_bytes(&self.ids)
            + buffer_bytes(&self.ols)
            + self.bp_bytes
    }
}

/// One direct timing scope or one explicit OLS wrapper in H.266 D.2.2.
pub struct VvcSeiTimingGroup<'a> {
    pub timing: nesting::Timing,
    /// First readable BP in this group, including omitted details.
    /// Compare all payloads for agreement before using these fields.
    pub buffering_period: Option<&'a VvcBufferingPeriod>,
    /// An invalid BP inside a complete message, with its original payload
    /// offset in RBSP bytes. Unavailable details are not syntax failures.
    pub buffering_period_issue: Option<(u32, VvcSeiIssue)>,
    /// First PT payload, including details past the retention budget.
    /// Check D.2.2 byte agreement before interpreting it for the group.
    pub picture_timing: Option<super::VvcPictureTimingPayload>,
    /// First SLI's logical RBSP offset and its summary, even past the detail
    /// budget. An invalid payload has an offset but no usable summary.
    pub subpicture_level: Option<(u32, Option<super::VvcSubpictureLevelSummary>)>,
    /// None for direct timing associated with the CVS by D.2.2.
    pub ols_indices: Option<&'a [u16]>,
    /// Empty indicates all subpictures of the targeted OLSs.
    pub subpicture_ids: &'a [u16],
    kept: &'a [crate::SeiMessage<VvcSeiPayload>],
    omitted: &'a [(SeiPayload, u32)],
    duis: &'a [dui::Record],
}

impl VvcSeiTimingGroup<'_> {
    /// D.5.1 prefixes including those omitted from optional detail. The
    /// byte offset is logical within the original NAL's RBSP. A bounded
    /// but malformed index remains an error for DU association.
    pub fn decoding_units(
        &self,
    ) -> impl Iterator<Item = WireCodecResult<(SeiPayload, u32, VvcDecodingUnitPrefix)>> + '_ {
        let kept = if self.timing.dui { self.kept } else { &[] };
        dui::records(kept, self.duis).map(dui::Record::payload)
    }

    /// Original headers and logical RBSP payload offsets for AU agreement.
    /// DUI is returned separately by decoding_units() because its
    /// payload agreement and repetition limits apply per decoding unit.
    pub fn payloads(&self) -> impl Iterator<Item = (SeiPayload, u32)> + '_ {
        self.kept
            .iter()
            .map(|m| (m.header, m.rbsp_offset))
            .chain(self.omitted.iter().copied())
            .filter(|(h, _)| constrained(h.kind) && nesting::Timing::for_kind(h.kind).any())
    }
}

// A local whole-picture wrapper adds no ID or inter-layer constraint.
fn scoped(sn: &VvcScalableNesting) -> bool {
    sn.ols_indices().is_some() || sn.subpicture_id_bits().is_some() || additional(sn) != 0
}

pub(super) fn layer_mask(nal_layer_id: u8, additional: u64) -> u64 {
    if additional == u64::MAX {
        additional
            .checked_shl(nal_layer_id.into())
            .unwrap_or_default()
    } else {
        1u64.checked_shl(nal_layer_id.into()).unwrap_or_default() | additional
    }
}

/// Target set of one scalable nesting SEI message (H.266 D.6.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VvcNestingTargets<'a> {
    /// Layer mask, including the implicit layer of the containing NAL unit.
    Layers(u64),
    /// OLS indices. The applicable VPS resolves these into layer sets.
    Ols(&'a [u16]),
}

impl VvcSeiMessages {
    /// Return the targets and optional (ID width in bits, subpicture IDs) of
    /// every parsed wrapper, including those beyond the detail budget.
    /// For agreement checks only. Order is unspecified.
    /// D.6.2 scopes with OLS, subpicture or additional layer targets.
    /// Local, whole-picture wrappers impose no cross-target constraints.
    pub fn nesting_scopes(
        &self,
        nal_layer_id: u8,
    ) -> impl Iterator<Item = (VvcNestingTargets<'_>, Option<(u8, &[u16])>)> + '_ {
        let layers =
            move |additional| VvcNestingTargets::Layers(layer_mask(nal_layer_id, additional));
        let retained = self.messages.iter().filter_map(move |message| {
            let SeiData::Codec(VvcSeiPayload::ScalableNesting(sn)) = &message.data else {
                return None;
            };
            if !scoped(sn) {
                return None;
            }
            let target = sn
                .ols_indices()
                .map(VvcNestingTargets::Ols)
                .unwrap_or_else(|| layers(additional(sn)));
            Some((target, sn.subpicture_id_bits().zip(sn.subpicture_ids())))
        });
        let omitted = self.omitted_targets.iter().flat_map(move |targets| {
            let ids = |range: &Range<u32>| &targets.ids[range.start as usize..range.end as usize];
            let by_layer = targets.ranges.iter().map(move |s| {
                (
                    layers(s.additional),
                    s.id_bits.map(|bits| (bits, ids(&s.ids))),
                )
            });
            let by_ols = targets.ols.iter().map(move |s| {
                (
                    VvcNestingTargets::Ols(ids(&s.ids)),
                    s.id_bits.map(|bits| (bits, ids(&s.subpictures))),
                )
            });
            by_layer.chain(by_ols)
        });
        retained.chain(omitted)
    }

    /// H.266 D.2.2. Each group is the non-nested timing in this NAL
    /// or one OLS-based wrapper. Validate composition before applying
    /// these groups in decoding order to the active VPS.
    pub fn timing_groups(&self) -> impl Iterator<Item = VvcSeiTimingGroup<'_>> {
        let direct = self
            .timing
            .filter(|(placement, _)| *placement == super::VvcSei::Prefix)
            .map(|(_, timing)| VvcSeiTimingGroup {
                buffering_period: self.buffering_period(),
                buffering_period_issue: self.bp_issue(),
                picture_timing: self.first_pt,
                subpicture_level: self.first_sli,
                timing,
                ols_indices: None,
                subpicture_ids: &[],
                kept: &self.messages,
                omitted: &self.omitted_pu_payloads,
                duis: &self.duis.omitted,
            });
        let retained = self.messages.iter().filter_map(|m| {
            let SeiData::Codec(VvcSeiPayload::ScalableNesting(sn)) = &m.data else {
                return None;
            };
            Some(VvcSeiTimingGroup {
                buffering_period: sn.nested.buffering_period(),
                buffering_period_issue: sn.nested.bp_issue(),
                picture_timing: sn.nested.first_pt,
                subpicture_level: sn.nested.first_sli,
                timing: sn.nested.timing_codes(),
                ols_indices: Some(sn.ols_indices()?),
                subpicture_ids: sn.subpicture_ids().unwrap_or_default(),
                kept: &sn.nested.messages,
                omitted: &sn.nested.omitted_pu_payloads,
                duis: &sn.nested.duis.omitted,
            })
        });
        // Children of omitted wrappers already have logical offsets in
        // the PU index. Advance once over these disjoint ranges.
        let records = &self.omitted_pu_payloads;
        let mut i = 0;
        let omitted = self
            .omitted_targets
            .iter()
            .flat_map(|targets| targets.ols.iter().map(|s| (s, &targets.ids)))
            .map(move |(s, all)| {
                while records
                    .get(i)
                    .is_some_and(|&(_, offset)| offset < s.children.start)
                {
                    i += 1;
                }
                let first = i;
                while records
                    .get(i)
                    .is_some_and(|&(h, offset)| contains_payload(&s.children, h, offset))
                {
                    i += 1;
                }
                let ids = &all[s.ids.start as usize..s.ids.end as usize];
                VvcSeiTimingGroup {
                    buffering_period: s.bp.as_deref(),
                    buffering_period_issue: s.bp_issue,
                    picture_timing: s.pt,
                    subpicture_level: s.sli,
                    timing: s.timing,
                    ols_indices: Some(ids),
                    subpicture_ids: &all[s.subpictures.start as usize..s.subpictures.end as usize],
                    kept: &[],
                    omitted: &records[first..i],
                    duis: &self.duis.omitted[s.duis.start as usize..s.duis.end as usize],
                }
            });
        direct.into_iter().chain(retained).chain(omitted)
    }

    /// Layer-associated payloads subject to D.2.2 or a separate CTI or
    /// TDI check by purpose and identifier (H.274 §§8.26.2 and 8.35.2). The
    /// tuple gives the header, logical RBSP byte offset, candidate layer
    /// mask (intersect with the active layers), and targeted subpicture IDs.
    /// An empty ID list covers the layer. D.6.2 makes every list cover a
    /// layer with only one subpicture. Valid filler is summarized by up to
    /// two distinct sizes since every payload byte is 0xff.
    pub fn layer_payloads(
        &self,
        nal_layer_id: u8,
    ) -> impl Iterator<Item = (SeiPayload, u32, u64, &[u16])> + '_ {
        let base = layer_mask(nal_layer_id, 0);
        let fillers = self
            .fillers
            .iter()
            .flatten()
            .map(move |&(header, offset)| (header, offset, base, &[][..]));
        self.layer_records(nal_layer_id, layer_content)
            .chain(fillers)
    }

    pub(super) fn layer_records(
        &self,
        nal_layer_id: u8,
        include: fn(u32) -> bool,
    ) -> impl Iterator<Item = (SeiPayload, u32, u64, &[u16])> + '_ {
        let layers = move |more| layer_mask(nal_layer_id, more);
        let base = layers(0);
        let retained = self.messages.iter().flat_map(move |m| {
            let (mask, ids) = match &m.data {
                SeiData::Codec(VvcSeiPayload::ScalableNesting(sn)) => (
                    layers(additional(sn)),
                    sn.subpicture_ids().unwrap_or_default(),
                ),
                _ => (base, &[][..]),
            };
            records(m.header, m.rbsp_offset, &m.data)
                .filter(move |(header, _)| include(header.kind))
                .map(move |(header, offset)| (header, offset, mask, ids))
        });
        let mut selections = self
            .omitted_targets
            .iter()
            .flat_map(|targets| targets.ranges.iter().map(|s| (s, &targets.ids)))
            .peekable();
        let omitted = self
            .omitted_pu_payloads
            .iter()
            .filter(move |(header, _)| include(header.kind))
            .map(move |&(header, offset)| {
                while selections
                    .peek()
                    .is_some_and(|(s, _)| s.children.end < offset)
                {
                    selections.next();
                }
                if let Some(&(s, all)) = selections
                    .peek()
                    .filter(|(s, _)| contains_payload(&s.children, header, offset))
                {
                    let ids = &all[s.ids.start as usize..s.ids.end as usize];
                    (header, offset, layers(s.additional), ids)
                } else {
                    (header, offset, base, &[][..])
                }
            });
        retained.chain(omitted)
    }
}
