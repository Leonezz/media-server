//! H.266 V4 §§7.4.2.4 and 8.3.1. Assemble a projected OLS in decoding
//! order. Parameter slots are shared, but CLVS and POC history are per layer.
use super::{
    Arc, DepthBindings, OutputSignals, Picture, PictureTargets, SdiBinding, Sequence,
    VvcAccessUnitAssembler, VvcAssemblyPosition, VvcCodecError, VvcCodecResult, VvcConfig,
    VvcLayerId, VvcNalUnit, VvcNaluType, VvcOperatingPoint, VvcPictureHeader, VvcSliceHeader,
    VvcSliceType, aud_unit, check_aud_slice, same_vps_content,
};
use crate::access::{
    VvcAccessUnitSplitter, VvcDirectReference, VvcDpbParameters, VvcExtractionSource, VvcOlsPlan,
    VvcPhysicalAccessUnit,
    inspection::{TimingIndex, VvcTimingContext},
};
use std::ops::Range;

const LAYERS: usize = VvcLayerId::MAX_ASSIGNED as usize + 1;

#[derive(Clone, Debug)]
struct Entry {
    range: Range<usize>,
    picture: Picture,
    poc: i32,
    clvss: bool,
    output: bool,
}

/// One complete projected AU. The original order and tags are stored once,
/// and each PU has a half-open range within the ordered NAL array.
#[derive(Clone, Debug)]
pub struct VvcLayeredAccessUnit<T = ()> {
    sdi: SdiBinding,
    targets: PictureTargets,
    depth: DepthBindings,
    timing: TimingIndex,
    units: Vec<(VvcNalUnit, T)>,
    entries: Vec<Entry>,
    point: VvcOperatingPoint,
    dpb: VvcDpbParameters,
    starts_cvs: bool,
    // Projected EOS targets and their dependent layers (§7.4.3.11).
    pub(crate) ended_layers: u64,
    previous: Option<VvcAssemblyPosition>,
    position: VvcAssemblyPosition,
}

impl<T> VvcLayeredAccessUnit<T> {
    pub fn units(&self) -> &[(VvcNalUnit, T)] {
        &self.units
    }
    /// Timing for a projected NAL in this AU's units() array.
    pub fn timing(&self, index: usize) -> Option<&VvcTimingContext> {
        self.timing.get(index)
    }
    /// Inherited GFV/GEFV layout for this exact NAL in units().
    /// Independent of output order, and absent on self-contained payloads.
    pub fn face_video_context(&self, index: usize) -> Option<&crate::access::VvcFaceVideoContext> {
        self.targets.face_video_context(index, false)
    }

    /// H.274 §8.19.2 role in the selected CVS.
    pub fn layer_role(&self, layer: VvcLayerId) -> codec_h26x::VvcLayerRole {
        self.sdi.role(layer)
    }
    /// Local SDI only. Index in the projected AU and logical RBSP payload byte offset.
    pub fn sdi_update(&self) -> Option<(usize, u32)> {
        self.sdi.update()
    }
    /// Local whole-picture OMI in this projected AU's units() array and
    /// the logical RBSP payload byte offset in the carrier NAL.
    pub fn object_mask_update(&self, layer: VvcLayerId) -> Option<(usize, u32)> {
        self.targets.masks.update(layer, false)
    }
    /// Local OMI carrier in the AU and its logical RBSP payload offset.
    /// Includes partial scope when no whole-picture update is available.
    pub fn object_mask_source(&self, layer: VvcLayerId) -> Option<(usize, u32)> {
        self.targets.masks.source(layer, false)
    }
    /// Whole-picture AR update in this projected AU only. Returns the
    /// complete AU's NAL index and the logical RBSP payload byte offset.
    pub fn annotated_regions_update(&self, layer: VvcLayerId) -> Option<(usize, u32)> {
        self.targets.regions.update(layer, false)
    }
    /// Local AR carrier in the AU and its logical RBSP payload offset.
    /// Includes partial scope when no whole-picture update is available.
    pub fn annotated_regions_source(&self, layer: VvcLayerId) -> Option<(usize, u32)> {
        self.targets.regions.source(layer, false)
    }
    /// Local film grain source in the entire projected AU and its RBSP
    /// payload byte offset. Includes partial scope and cancellation.
    /// Use output evidence to determine whole-picture applicability.
    pub fn film_grain_update(&self, layer: VvcLayerId) -> Option<(usize, u32)> {
        self.targets.grain.source(layer, false)
    }
    /// Local ACI for this layer. The index addresses the entire AU, and
    /// the offset the logical RBSP payload, even for a partial target.
    pub fn alpha_channel_update(&self, layer: VvcLayerId) -> Option<(usize, u32)> {
        self.targets.alpha.source(layer, false)
    }
    /// Local §8.15 declarations in the entire AU, including partial
    /// coverage. Persistence and applicability depend on output order.
    pub fn omnidirectional(&self, layer: VvcLayerId) -> crate::access::VvcOmnidirectionalSources {
        self.targets.omni_sources(layer, false)
    }
    /// H.274 §8.35 local updates, including cancellations and subpicture scope.
    /// Sources are relative to this entire AU.
    pub fn text_description_updates(
        &self,
        layer: VvcLayerId,
    ) -> impl ExactSizeIterator<Item = crate::access::VvcTextDescriptionUpdate> + '_ {
        self.targets.text_description_updates(layer, false)
    }
    /// H.274 §8.36 suffix declarations in decoding order. Each source
    /// indexes the entire AU in which the message was carried.
    pub fn face_video_updates(
        &self,
        layer: VvcLayerId,
    ) -> impl Iterator<Item = crate::access::VvcFaceVideoUpdate> + '_ {
        self.targets.face_video_updates(layer, false)
    }
    /// H.274 §8.37 declarations in this entire AU, in decoding order.
    /// Sources identify syntax only. No signature has been verified.
    pub fn signed_content_updates(
        &self,
        layer: VvcLayerId,
    ) -> impl Iterator<Item = crate::access::VvcSignedContentUpdate> + '_ {
        self.targets.signed_content_updates(layer, false)
    }
    /// H.274 §8.30 local declarations and containers in this entire AU.
    /// These sources do not imply that a chain was selected or applied.
    pub fn processing_updates(
        &self,
        layer: VvcLayerId,
    ) -> impl Iterator<Item = crate::access::VvcProcessingUpdate> + '_ {
        self.targets.processing_updates(layer, false)
    }
    /// H.274 §8.28 announcements in decoding order, with source NAL
    /// indices relative to the entire AU. They do not imply execution.
    pub fn neural_updates(
        &self,
        layer: VvcLayerId,
    ) -> impl Iterator<Item = crate::access::VvcNeuralUpdate> + '_ {
        self.targets.neural_updates(layer, false)
    }
    /// Local CTI declarations by ID for this layer in the selected AU.
    pub fn colour_transforms(
        &self,
        layer: VvcLayerId,
    ) -> impl ExactSizeIterator<Item = crate::access::VvcColourTransformUpdate> + '_ {
        self.targets.colour_transforms(layer, false)
    }
    /// Static display metadata for a present layer in the selected OLS.
    /// Local sources address the entire AU, including other carrier layers.
    pub fn lighting(&self, layer: VvcLayerId) -> crate::access::VvcLighting {
        self.targets.lighting.get(layer, false)
    }
    /// H.274 §8.7.2 for this layer. Local coordinates address the entire AU.
    pub fn parameter_sets_inclusion(
        &self,
        layer: VvcLayerId,
    ) -> crate::access::VvcParameterSetsInclusionInfo {
        self.targets.parameter_sets_inclusion(layer, false)
    }
    /// Whole-picture shutter interval in decoding order (H.274 §8.27.2).
    /// May be inherited. Use the target picture’s temporal ID for ticks().
    pub fn shutter_interval(&self, layer: VvcLayerId) -> Option<codec_h26x::VvcShutterInterval> {
        self.targets.exposure.get(layer)
    }
    /// Whole-picture SII declared in this entire AU. Returns the
    /// NAL index and the logical RBSP payload byte offset, never a prior AU's.
    pub fn shutter_interval_update(&self, layer: VvcLayerId) -> Option<(usize, u32)> {
        self.targets.shutter.update(layer, false)
    }
    /// Local SII carrier in this entire AU and logical RBSP payload
    /// offset. Includes partial scope, which cannot replace a whole-picture source.
    pub fn shutter_interval_source(&self, layer: VvcLayerId) -> Option<(usize, u32)> {
        self.targets.shutter.source(layer, false)
    }
    /// Whole-picture ATC recommendation in decoding order (H.274 §8.12.2).
    /// May be inherited. Does not modify the signalled VUI transfer code.
    pub fn alternative_transfer(
        &self,
        layer: VvcLayerId,
    ) -> Option<codec_h26x::VvcAlternativeTransfer> {
        self.targets.preferred.get(layer)
    }
    /// Whole-picture ATC declared in this entire AU. Returns the
    /// NAL index and the logical RBSP payload byte offset, never a prior AU's.
    pub fn alternative_transfer_update(&self, layer: VvcLayerId) -> Option<(usize, u32)> {
        self.targets.transfer.update(layer, false)
    }
    /// Local ATC carrier in this entire AU and logical RBSP payload
    /// offset. Includes partial scope, which cannot replace a whole-picture source.
    pub fn alternative_transfer_source(&self, layer: VvcLayerId) -> Option<(usize, u32)> {
        self.targets.transfer.source(layer, false)
    }
    /// CCV eligibility from the active VUI and ATC, even on pictures
    /// without a new declaration. This does not imply full-picture scope.
    /// Returns None for a layer with no picture in this AU.
    pub fn content_colour_volume_status(
        &self,
        layer: VvcLayerId,
    ) -> Option<crate::access::VvcColourVolumeStatus> {
        self.pictures()
            .find(|pu| pu.layer_id() == layer)
            .map(|pu| pu.content_colour_volume_status())
    }
    /// Local CCV source in the entire AU and logical RBSP payload
    /// offset. Includes partial, ignored and cancelling declarations.
    pub fn content_colour_volume_update(&self, layer: VvcLayerId) -> Option<(usize, u32)> {
        self.targets.volume.source(layer, false)
    }
    /// Local frame packing, including partial scope and cancellation. The index
    /// is in the entire AU and the offset in the NAL's logical RBSP.
    pub fn frame_packing_update(&self, layer: VvcLayerId) -> Option<(usize, u32)> {
        self.targets.packing.source(layer, false)
    }
    /// Local SPTI, including partial scope and cancellation. The index
    /// is in the entire AU and the offset in the NAL's logical RBSP.
    pub fn source_picture_timing_update(&self, layer: VvcLayerId) -> Option<(usize, u32)> {
        self.targets.source_timing.source(layer, false)
    }
    /// Local sampling phase declaration, including partial coverage.
    /// Index in the complete AU's units() and logical RBSP payload byte offset.
    pub fn phase_indication_update(&self, layer: VvcLayerId) -> Option<(usize, u32)> {
        self.targets.phase.source(layer, false)
    }
    /// Local encoder optimization update, including cancellation and partial coverage.
    /// Index in the complete AU's units() and logical RBSP payload byte offset.
    pub fn encoder_optimization_update(&self, layer: VvcLayerId) -> Option<(usize, u32)> {
        self.targets.optimization.source(layer, false)
    }
    /// Local modality update, including cancellation and partial scope.
    /// Index in the complete AU's units() and logical RBSP payload byte offset.
    pub fn modality_update(&self, layer: VvcLayerId) -> Option<(usize, u32)> {
        self.targets.modality.source(layer, false)
    }
    /// Local image metadata group, including cancellation and partial scope.
    /// Index in the complete AU's units() and logical RBSP payload byte offset.
    pub fn image_format_update(&self, layer: VvcLayerId) -> Option<(usize, u32)> {
        self.targets.image_format.source(layer, false)
    }
    /// Local AI usage restrictions request, including cancellation and partial scope.
    /// Index in the complete AU's units() and logical RBSP payload byte offset.
    pub fn ai_usage_update(&self, layer: VvcLayerId) -> Option<(usize, u32)> {
        self.targets.ai_usage.source(layer, false)
    }
    /// Local packed regions update, including cancellation and partial scope.
    /// Index in the complete AU's units() and logical RBSP payload byte offset.
    pub fn packed_regions_update(&self, layer: VvcLayerId) -> Option<(usize, u32)> {
        self.targets.packed_regions.source(layer, false)
    }
    /// First PRI carried by this PU, independently of the scalable nesting targets.
    /// Index in the complete AU and logical RBSP payload byte offset.
    pub fn packed_regions_carrier(&self, layer: VvcLayerId) -> Option<(usize, u32)> {
        self.targets
            .packed_list(layer)
            .map(|list| list.location(false))
    }
    /// Local orientation update, including cancellation and partial scope.
    /// Index in the complete AU's units() and logical RBSP payload byte offset.
    pub fn display_orientation_update(&self, layer: VvcLayerId) -> Option<(usize, u32)> {
        self.targets.orientation.source(layer, false)
    }
    /// Local SARI update, including cancellation and partial scope.
    /// Index in the complete AU's units() and logical RBSP payload byte offset.
    pub fn sample_aspect_ratio_update(&self, layer: VvcLayerId) -> Option<(usize, u32)> {
        self.targets.aspect_ratio.source(layer, false)
    }
    pub(crate) fn packed_list(&self, layer: VvcLayerId) -> Option<super::PackedList> {
        self.targets.packed_list(layer)
    }

    pub(crate) fn mask_geometry(&self) -> super::MaskGeometry {
        super::MaskGeometry::new(&self.sdi, self.pictures().map(|pu| pu.config()))
    }
    pub(crate) fn output_signals<'a>(
        &'a self,
        pu: VvcPictureUnit<'a, T>,
        geometry: &'a super::MaskGeometry,
    ) -> OutputSignals<'a> {
        let mut input = self.targets.signals(
            &pu.entry.picture,
            &self.units,
            &self.sdi,
            self.operating_point().highest_tid(),
        );
        input.alpha_primaries = self.sdi.alpha_primaries(pu.layer_id());
        input.masks.geometry = Some(geometry);
        input
    }
    /// Whole-picture DRI effective for this layer in the selected stream.
    pub fn depth_representation(
        &self,
        layer: VvcLayerId,
    ) -> Option<&codec_h26x::VvcDepthRepresentationInfo> {
        self.depth.value(layer)
    }

    /// Local DRI source even for a layer absent in this AU. The pair
    /// addresses the post-discard NAL and its logical RBSP payload offset.
    pub fn depth_update(&self, layer: VvcLayerId) -> Option<(usize, u32)> {
        self.depth.update(layer)
    }

    pub fn into_units(self) -> Vec<(VvcNalUnit, T)> {
        self.units
    }
    pub fn pictures(&self) -> impl ExactSizeIterator<Item = VvcPictureUnit<'_, T>> {
        self.entries.iter().map(|entry| VvcPictureUnit {
            sdi: &self.sdi,
            targets: &self.targets,
            depth: &self.depth,
            units: &self.units[entry.range.clone()],
            entry,
        })
    }
    pub fn operating_point(&self) -> VvcOperatingPoint {
        self.point
    }
    pub fn dpb_parameters(&self) -> &VvcDpbParameters {
        &self.dpb
    }
    pub fn starts_cvs(&self) -> bool {
        self.starts_cvs
    }
    /// §7.4.3.6. Return each dependency on an earlier AU with the index
    /// of its consuming PU. A visible suffix from an earlier PU in *this*
    /// AU is already delivered. The current PU's own suffix comes too late.
    pub fn required_suffix_aps(&self) -> impl Iterator<Item = (usize, &VvcNalUnit)> {
        use crate::access::config::Slot;
        let mut local = Vec::new();
        let mut cursor = 0;
        self.pictures()
            .enumerate()
            .flat_map(|(i, pu)| {
                let start = pu.unit_range().start;
                pu.coded_picture()
                    .required_suffix_aps()
                    .map(move |set| (i, start, set))
            })
            .filter_map(move |(i, start, set)| {
                // The assembler has already selected the latest value of
                // each slot and checked the referencing PU's layer and TID.
                for (nal, _) in &self.units[cursor..start] {
                    if nal.header().nal_unit_type == VvcNaluType::SuffixApsNut
                        && let Ok(slot) = Slot::of(nal)
                        && !local.contains(&slot)
                    {
                        local.push(slot);
                    }
                }
                cursor = start;
                let slot = Slot::of(set).expect("bound APS");
                (!local.contains(&slot)).then_some((i, set))
            })
    }
    pub fn position(&self) -> VvcAssemblyPosition {
        self.position.clone()
    }
    pub(crate) fn starts_assembly(&self) -> bool {
        self.previous.is_none()
    }
    pub fn follows(&self, previous: &VvcAssemblyPosition) -> bool {
        self.previous
            .as_ref()
            .is_some_and(|p| Arc::ptr_eq(&p.0, &previous.0))
    }
}

/// A picture and its associated NALs within a shared access unit.
#[derive(Debug)]
pub struct VvcPictureUnit<'a, T = ()> {
    sdi: &'a SdiBinding,
    targets: &'a PictureTargets,
    depth: &'a DepthBindings,
    units: &'a [(VvcNalUnit, T)],
    entry: &'a Entry,
}
impl<T> Copy for VvcPictureUnit<'_, T> {}
impl<T> Clone for VvcPictureUnit<'_, T> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<'a, T> VvcPictureUnit<'a, T> {
    pub(crate) fn coded_picture(&self) -> super::CodedPicture<'a, T> {
        super::CodedPicture {
            units: self.units,
            picture: &self.entry.picture,
        }
    }
    pub fn units(&self) -> &'a [(VvcNalUnit, T)] {
        self.units
    }
    pub fn unit_range(&self) -> Range<usize> {
        self.entry.range.clone()
    }
    /// Whole-picture field information. The index is relative to the entire
    /// projected AU: scalable nesting can bind an earlier PU's SEI here.
    pub fn field_info(&self) -> Option<(usize, codec_h26x::VvcFieldInfo)> {
        self.entry.picture.field
    }
    /// SDI role of this PU's layer.
    pub fn layer_role(&self) -> codec_h26x::VvcLayerRole {
        self.sdi.role(self.layer_id())
    }
    /// Local SDI only. The NAL index addresses the entire projected AU.
    pub fn sdi_update(&self) -> Option<(usize, u32)> {
        self.sdi.update()
    }
    /// Whole-picture DRI, including an inherited value in this CLVS.
    pub fn depth_representation(&self) -> Option<&'a codec_h26x::VvcDepthRepresentationInfo> {
        self.depth.value(self.layer_id())
    }
    /// Local DRI update only. The index addresses the entire projected
    /// AU, not this PU's slice of it. The byte offset is in that NAL's RBSP.
    pub fn depth_update(&self) -> Option<(usize, u32)> {
        self.depth.update(self.layer_id())
    }
    /// Local whole-picture OMI only. The NAL index addresses the entire
    /// projected AU, even when another PU carries the nested declaration.
    /// The byte offset is relative to the carrier NAL's logical RBSP.
    pub fn object_mask_update(&self) -> Option<(usize, u32)> {
        self.targets.masks.update(self.layer_id(), false)
    }
    /// Local OMI carrier in the AU and its logical RBSP payload offset.
    /// Includes partial scope when no whole-picture update is available.
    pub fn object_mask_source(&self) -> Option<(usize, u32)> {
        self.targets.masks.source(self.layer_id(), false)
    }
    /// Local whole-picture AR only. The NAL index addresses the entire
    /// projected AU. The offset addresses its carrier NAL's logical RBSP.
    pub fn annotated_regions_update(&self) -> Option<(usize, u32)> {
        self.targets.regions.update(self.layer_id(), false)
    }
    /// Local AR carrier in the AU and its logical RBSP payload offset.
    /// Includes partial scope when no whole-picture update is available.
    pub fn annotated_regions_source(&self) -> Option<(usize, u32)> {
        self.targets.regions.source(self.layer_id(), false)
    }
    /// Local film grain source, including cancellation and partial scope.
    /// Index in the entire AU and logical RBSP payload byte offset.
    /// A source alone does not establish whole-picture applicability.
    pub fn film_grain_update(&self) -> Option<(usize, u32)> {
        self.targets.grain.source(self.layer_id(), false)
    }
    /// Index in the entire AU and RBSP payload offset of a local ACI,
    /// including cancellation and partial coverage.
    pub fn alpha_channel_update(&self) -> Option<(usize, u32)> {
        self.targets.alpha.source(self.layer_id(), false)
    }
    /// Local §8.15 declarations in the entire AU, including partial
    /// coverage. Persistence and applicability depend on output order.
    pub fn omnidirectional(&self) -> crate::access::VvcOmnidirectionalSources {
        self.targets.omni_sources(self.layer_id(), false)
    }
    /// H.274 §8.35 local updates, including cancellations and subpicture scope.
    /// Sources are relative to this entire AU.
    pub fn text_description_updates(
        &self,
    ) -> impl ExactSizeIterator<Item = crate::access::VvcTextDescriptionUpdate> + '_ {
        self.targets
            .text_description_updates(self.layer_id(), false)
    }
    /// H.274 §8.36 suffix declarations in decoding order. Each source
    /// indexes the entire AU in which the message was carried.
    pub fn face_video_updates(
        &self,
    ) -> impl Iterator<Item = crate::access::VvcFaceVideoUpdate> + '_ {
        self.targets.face_video_updates(self.layer_id(), false)
    }
    /// H.274 §8.37 declarations in this entire AU, in decoding order.
    /// Sources identify syntax only. No signature has been verified.
    pub fn signed_content_updates(
        &self,
    ) -> impl Iterator<Item = crate::access::VvcSignedContentUpdate> + '_ {
        self.targets.signed_content_updates(self.layer_id(), false)
    }
    /// H.274 §8.30 local declarations and containers in this entire AU.
    /// These sources do not imply that a chain was selected or applied.
    pub fn processing_updates(
        &self,
    ) -> impl Iterator<Item = crate::access::VvcProcessingUpdate> + '_ {
        self.targets.processing_updates(self.layer_id(), false)
    }
    /// H.274 §8.28 announcements in decoding order, with source NAL
    /// indices relative to the entire AU. They do not imply execution.
    pub fn neural_updates(&self) -> impl Iterator<Item = crate::access::VvcNeuralUpdate> + '_ {
        self.targets.neural_updates(self.layer_id(), false)
    }
    /// Local CTI sources by ID, relative to the complete AU containing this PU.
    pub fn colour_transforms(
        &self,
    ) -> impl ExactSizeIterator<Item = crate::access::VvcColourTransformUpdate> + '_ {
        self.targets.colour_transforms(self.layer_id(), false)
    }
    /// Static display metadata for this picture in the selected OLS.
    /// Local sources address the entire AU, including other carrier layers.
    pub fn lighting(&self) -> crate::access::VvcLighting {
        self.targets.lighting.get(self.layer_id(), false)
    }
    /// H.274 §8.7.2 for this layer. Local coordinates address the entire AU.
    pub fn parameter_sets_inclusion(&self) -> crate::access::VvcParameterSetsInclusionInfo {
        self.targets
            .parameter_sets_inclusion(self.layer_id(), false)
    }
    /// Whole-picture shutter interval in decoding order (H.274 §8.27.2).
    /// May be inherited. Use the target picture’s temporal ID for ticks().
    pub fn shutter_interval(&self) -> Option<codec_h26x::VvcShutterInterval> {
        self.targets.exposure.get(self.layer_id())
    }
    /// Whole-picture SII declared in this entire AU. Returns the
    /// NAL index and the logical RBSP payload byte offset, never a prior AU's.
    pub fn shutter_interval_update(&self) -> Option<(usize, u32)> {
        self.targets.shutter.update(self.layer_id(), false)
    }
    /// Local SII carrier in this entire AU and logical RBSP payload
    /// offset. Includes partial scope, which cannot replace a whole-picture source.
    pub fn shutter_interval_source(&self) -> Option<(usize, u32)> {
        self.targets.shutter.source(self.layer_id(), false)
    }
    /// Whole-picture ATC recommendation in decoding order (H.274 §8.12.2).
    /// May be inherited. Does not modify the signalled VUI transfer code.
    pub fn alternative_transfer(&self) -> Option<codec_h26x::VvcAlternativeTransfer> {
        self.targets.preferred.get(self.layer_id())
    }
    /// Whole-picture ATC declared in this entire AU. Returns the
    /// NAL index and the logical RBSP payload byte offset, never a prior AU's.
    pub fn alternative_transfer_update(&self) -> Option<(usize, u32)> {
        self.targets.transfer.update(self.layer_id(), false)
    }
    /// Local ATC carrier in this entire AU and logical RBSP payload
    /// offset. Includes partial scope, which cannot replace a whole-picture source.
    pub fn alternative_transfer_source(&self) -> Option<(usize, u32)> {
        self.targets.transfer.source(self.layer_id(), false)
    }
    /// CCV eligibility from the active VUI and ATC, even on pictures
    /// without a new declaration. This does not imply full-picture scope.
    pub fn content_colour_volume_status(&self) -> crate::access::VvcColourVolumeStatus {
        self.targets.colour_volume_status(self.config())
    }
    /// Local CCV source in the entire AU and logical RBSP payload
    /// offset. Includes partial, ignored and cancelling declarations.
    pub fn content_colour_volume_update(&self) -> Option<(usize, u32)> {
        self.targets.volume.source(self.layer_id(), false)
    }
    /// Local frame packing, including partial scope and cancellation. The index
    /// is in the entire AU and the offset in the NAL's logical RBSP.
    pub fn frame_packing_update(&self) -> Option<(usize, u32)> {
        self.targets.packing.source(self.layer_id(), false)
    }
    /// Local SPTI, including partial scope and cancellation. The index
    /// is in the entire AU and the offset in the NAL's logical RBSP.
    pub fn source_picture_timing_update(&self) -> Option<(usize, u32)> {
        self.targets.source_timing.source(self.layer_id(), false)
    }
    /// Local sampling phase declaration, including partial coverage.
    /// Index in the complete AU's units() and logical RBSP payload byte offset.
    pub fn phase_indication_update(&self) -> Option<(usize, u32)> {
        self.targets.phase.source(self.layer_id(), false)
    }
    /// Local encoder optimization update, including cancellation and partial coverage.
    /// Index in the complete AU's units() and logical RBSP payload byte offset.
    pub fn encoder_optimization_update(&self) -> Option<(usize, u32)> {
        self.targets.optimization.source(self.layer_id(), false)
    }
    /// Local modality update, including cancellation and partial scope.
    /// Index in the complete AU's units() and logical RBSP payload byte offset.
    pub fn modality_update(&self) -> Option<(usize, u32)> {
        self.targets.modality.source(self.layer_id(), false)
    }
    /// Local image metadata group, including cancellation and partial scope.
    /// Index in the complete AU's units() and logical RBSP payload byte offset.
    pub fn image_format_update(&self) -> Option<(usize, u32)> {
        self.targets.image_format.source(self.layer_id(), false)
    }
    /// Local AI usage restrictions request, including cancellation and partial scope.
    /// Index in the complete AU's units() and logical RBSP payload byte offset.
    pub fn ai_usage_update(&self) -> Option<(usize, u32)> {
        self.targets.ai_usage.source(self.layer_id(), false)
    }
    /// Local packed regions update, including cancellation and partial scope.
    /// Index in the complete AU's units() and logical RBSP payload byte offset.
    pub fn packed_regions_update(&self) -> Option<(usize, u32)> {
        self.targets.packed_regions.source(self.layer_id(), false)
    }
    /// First PRI carried by this PU, independently of the scalable nesting targets.
    /// Index in the complete AU and logical RBSP payload byte offset.
    pub fn packed_regions_carrier(&self) -> Option<(usize, u32)> {
        self.targets
            .packed_list(self.layer_id())
            .map(|list| list.location(false))
    }
    /// Local orientation update, including cancellation and partial scope.
    /// Index in the complete AU's units() and logical RBSP payload byte offset.
    pub fn display_orientation_update(&self) -> Option<(usize, u32)> {
        self.targets.orientation.source(self.layer_id(), false)
    }
    /// Local SARI update, including cancellation and partial scope.
    /// Index in the complete AU's units() and logical RBSP payload byte offset.
    pub fn sample_aspect_ratio_update(&self) -> Option<(usize, u32)> {
        self.targets.aspect_ratio.source(self.layer_id(), false)
    }
    pub fn config(&self) -> &'a VvcConfig {
        &self.entry.picture.config
    }
    pub fn layer_id(&self) -> VvcLayerId {
        self.entry.picture.header.nuh_layer_id
    }
    pub fn temporal_id(&self) -> u8 {
        self.entry.picture.header.temporal_id()
    }
    pub fn picture_header(&self) -> &'a VvcPictureHeader {
        self.entry.picture.picture_header()
    }
    pub fn slices(&self) -> &'a [VvcSliceHeader] {
        &self.entry.picture.slices
    }
    pub fn poc(&self) -> i32 {
        self.entry.poc
    }
    pub fn starts_clvs(&self) -> bool {
        self.entry.clvss
    }
    /// Structural NAL classification. An IDR picture in a dependent layer
    /// can use inter-layer prediction and need not be decodable by itself.
    pub fn random_access(&self) -> super::VvcRandomAccess {
        self.entry.picture.random_access()
    }
    pub fn is_output_layer(&self) -> bool {
        self.entry.output
    }
    pub fn is_independent_layer(&self) -> bool {
        self.config().is_independent_layer()
    }
    pub fn direct_reference(&self, index: u8) -> Option<VvcDirectReference> {
        self.config().direct_reference(index)
    }
}

/// Supply only the selected NALs returned by VvcOlsPlan::extract_au, in
/// order. All committed pictures in an AU share the selected VPS and POC.
pub struct VvcLayeredAccessUnitAssembler<T = ()> {
    plan: VvcOlsPlan,
    splitter: VvcAccessUnitSplitter<T>,
    reader: VvcAccessUnitAssembler<T>,
    layers: [Sequence; LAYERS],
    formats: [Option<(crate::VvcChromaFormat, u8)>; LAYERS],
    ended: bool,
}

impl VvcOlsPlan {
    pub fn assembler<T>(
        &self,
    ) -> VvcCodecResult<VvcLayeredAccessUnitAssembler<VvcExtractionSource<T>>> {
        VvcLayeredAccessUnitAssembler::try_new(self.clone())
    }
}

impl<T> VvcLayeredAccessUnitAssembler<T> {
    pub fn try_new(plan: VvcOlsPlan) -> VvcCodecResult<Self> {
        Self::try_with_parameter_sets(plan, [])
    }

    /// Seed the selected global parameter slots without fabricating source
    /// NALs. A new in-band VPS is allowed to replace a previous CVS's VPS.
    pub fn try_with_parameter_sets<'a>(
        plan: VvcOlsPlan,
        nals: impl IntoIterator<Item = &'a VvcNalUnit>,
    ) -> VvcCodecResult<Self> {
        let mut reader = VvcAccessUnitAssembler::default();
        for nal in nals {
            plan.check_nal(nal)?;
            reader.sets.insert(nal)?;
        }
        reader.sets.next_picture();
        reader.sets.insert(&plan.vps)?;
        reader.sets.next_picture();
        reader.layered = true;
        Ok(Self {
            splitter: VvcAccessUnitSplitter::with_sets(reader.sets.clone(), plan.operating_point()),
            reader,
            plan,
            layers: std::array::from_fn(|_| Sequence::Start),
            formats: [None; LAYERS],
            ended: false,
        })
    }

    fn reset(&mut self) {
        *self = Self::try_new(self.plan.clone()).expect("already validated VPS");
    }

    pub fn push(
        &mut self,
        nal: VvcNalUnit,
        tag: T,
    ) -> VvcCodecResult<Option<VvcLayeredAccessUnit<T>>> {
        self.push_tracked(nal, tag, |_| {})
    }

    /// Report which original NAL is undergoing contextual validation.
    /// The incoming NAL can delimit an earlier AU. Its own tag is therefore
    /// not necessarily the source of a slice-header or parameter-set error.
    pub fn push_tracked(
        &mut self,
        nal: VvcNalUnit,
        tag: T,
        mut at: impl FnMut(&T),
    ) -> VvcCodecResult<Option<VvcLayeredAccessUnit<T>>> {
        self.splitter
            .push_tracked(nal, tag, &mut at, Err, |_| {})
            .and_then(|au| au.map(|au| self.assemble(au, at)).transpose())
            .inspect_err(|_| self.reset())
    }

    /// Validate the preceding AU before consuming a projected delimiter.
    /// On a delayed error the caller still owns the next CVSS's AUD.
    pub fn finish_before_tracked(
        &mut self,
        next: &VvcNalUnit,
        mut at: impl FnMut(&T),
    ) -> VvcCodecResult<Option<VvcLayeredAccessUnit<T>>> {
        self.splitter
            .finish_before_tracked(next, &mut at, Err)
            .and_then(|au| au.map(|au| self.assemble(au, at)).transpose())
            .inspect_err(|_| self.reset())
    }

    /// Commit one complete projected group at an externally established AU
    /// boundary. Unlike [Self::finish], this keeps the CVS active. The next
    /// first VCL must also confirm the boundary (§7.4.2.4.3).
    pub fn finish_access_unit(&mut self) -> VvcCodecResult<Option<VvcLayeredAccessUnit<T>>> {
        self.splitter
            .finish_access_unit_tracked(|_| {}, Err)
            .and_then(|au| au.map(|au| self.assemble(au, |_| {})).transpose())
            .inspect_err(|_| self.reset())
    }

    /// Flush the final AU at the end of the projected stream.
    pub fn finish(&mut self) -> VvcCodecResult<Option<VvcLayeredAccessUnit<T>>> {
        self.finish_tracked(|_| {})
    }

    /// Flush with the same source tracking as [Self::push_tracked].
    pub fn finish_tracked(
        &mut self,
        mut at: impl FnMut(&T),
    ) -> VvcCodecResult<Option<VvcLayeredAccessUnit<T>>> {
        let result = self
            .splitter
            .finish_tracked(&mut at, Err, |_| {})
            .and_then(|au| au.map(|au| self.assemble(au, at)).transpose());
        self.reset();
        result
    }

    fn assemble(
        &mut self,
        mut au: VvcPhysicalAccessUnit<T>,
        mut at: impl FnMut(&T),
    ) -> VvcCodecResult<VvcLayeredAccessUnit<T>> {
        use VvcNaluType::*;
        if self.ended || !same_vps_content(au.video.vps.as_ref(), Some(&self.plan.vps)) {
            return Err(VvcCodecError::picture(
                "unexpected sequence or VPS in projected AU",
            ));
        }
        let starts_cvs = au.starts_cvs();
        if starts_cvs {
            self.formats.fill(None);
        }
        // The projected splitter checked the AU-level refresh flag. Full
        // slice types are only available after binding this PU's parameters.
        let aud = aud_unit(&au.units).map(|(a, _)| *a);
        let mut prior = None;
        let mut units = Vec::with_capacity(au.units.len());
        let mut entries = Vec::with_capacity(au.pictures.len());
        let mut timing = TimingIndex::default();
        let mut input = au.units.into_iter().enumerate();
        for (i, pu) in au.pictures.iter().enumerate() {
            if self.ended || !self.plan.keep_picture(pu) {
                return Err(VvcCodecError::picture("picture outside projected OLS"));
            }
            let index = usize::from(pu.layer.get());
            self.reader.sequence = std::mem::take(&mut self.layers[index]);
            let count = au
                .pictures
                .get(i + 1)
                .map_or(input.len(), |next| next.start - pu.start);
            for (raw, (nal, tag)) in input.by_ref().take(count) {
                at(&tag);
                if !nal.must_discard() {
                    self.plan.check_nal(&nal)?;
                    // The PU reader drops must_discard NALs. Re-index using
                    // the actual projected order, even for later PUs.
                    timing.push(
                        units.len() + self.reader.units.len(),
                        au.timing.get(raw).cloned(),
                    );
                }
                if self.reader.push_inner(nal, tag)?.is_some() {
                    return Err(VvcCodecError::picture("extra picture within projected PU"));
                }
            }
            let mut picture = self.reader.take_picture()?;
            if let Err((index, error)) = self.reader.sei.check_neural_output(&picture) {
                at(&self.reader.units[index].1);
                return Err(error);
            }
            picture.field = pu.field;
            if let Err((index, error)) = self.reader.bind_crei(&mut picture, au.crei_active) {
                at(&self.reader.units[index].1);
                return Err(error);
            }
            let prefix = &picture.config.sequence().prefix;
            let format = (
                prefix.sps_chroma_format_idc,
                prefix.sample_format.expect("bound SPS").sps_bitdepth_minus8,
            );
            let mut references = picture.config.reference_layers();
            while references != 0 {
                let reference = references.trailing_zeros() as usize;
                if self.formats[reference].is_some_and(|f| f != format) {
                    return Err(VvcCodecError::picture(
                        "sample format differs between dependent layers",
                    ));
                }
                references &= references - 1;
            }
            self.formats[index] = Some(format);
            for slice in &picture.slices {
                if i == 0 && slice.nal_unit_type.is_irap() && slice.slice_type() != VvcSliceType::I
                {
                    return Err(VvcCodecError::picture("inter slice in first IRAP picture"));
                }
                if let Some(aud) = &aud {
                    check_aud_slice(aud, slice)?;
                }
                if let Some(flag) = slice.sh_no_output_of_prior_pics_flag
                    && prior.replace(flag).is_some_and(|v| v != flag)
                {
                    return Err(VvcCodecError::picture(
                        "inconsistent prior picture output flags across layers",
                    ));
                }
            }
            let start = units.len();
            units.extend(self.reader.commit_picture(&picture));
            self.layers[index] = std::mem::take(&mut self.reader.sequence);
            for (nal, _) in &units[start..] {
                let header = nal.header();
                match header.nal_unit_type {
                    EosNut => {
                        self.layers[usize::from(header.nuh_layer_id.get())] = Sequence::AfterEos
                    }
                    EobNut => self.ended = true,
                    _ => (),
                }
            }
            entries.push(Entry {
                range: start..units.len(),
                picture,
                poc: pu.poc,
                clvss: pu.clvss,
                output: self.plan.is_output_layer(pu.layer),
            });
        }
        for entry in &mut entries {
            if let Err((index, error)) = self.reader.inclusion.coded(
                &mut au.targets,
                entry.range.start,
                super::CodedPicture {
                    picture: &entry.picture,
                    units: &units[entry.range.clone()],
                },
            ) {
                at(&units[index].1);
                return Err(error);
            }
            if let Err((index, error)) = au.targets.check_optimization(&entry.picture) {
                at(&units[index].1);
                return Err(error);
            }
            if let Err((index, error)) = au.drap.bind(&mut entry.picture) {
                at(&units[index].1);
                return Err(error);
            }
        }
        let position = VvcAssemblyPosition(Arc::new(()));
        Ok(VvcLayeredAccessUnit {
            sdi: au.sdi,
            targets: au.targets,
            depth: au.depth,
            timing,
            units,
            entries,
            starts_cvs,
            ended_layers: au.ended_layers,
            point: self.plan.operating_point(),
            dpb: self.plan.dpb_parameters().clone(),
            previous: self.reader.last.replace(position.clone()),
            position,
        })
    }
}
