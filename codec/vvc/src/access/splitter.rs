//! H.266 V4 §§7.4.2.4.3–4 and 8.3.1. Delimit physical picture units before
//! OLS projection. A dependent layer can inherit the complete AU POC.
use super::{
    VvcOperatingPoint, VvcSequenceHeader, VvcTimingHrd, VvcVideoParameters, VvcVpsProfile,
    assembler::{
        ActivePictures, BpLimits, BpPictures, CvsBuffering, CvsDeclarations, CvsNesting,
        DepthBindings, DrapTargets, InclusionHistory, InclusionReferences, MaskPicture,
        PictureTargets, PuSei, SdiBinding, SliLayer, TimingOls, aud_unit, check_after_ph,
        check_au_size, check_aud, check_non_vcl_header, check_pu_order, pic_size_in_ctbs,
    },
    config::{BitstreamHrd, ParameterSets, ProfileUpdates, Slot, same_vps_content},
    constraints::{
        BoundConstraints, Constraints,
        dci::{DciProfiles, Evidence},
    },
    inspection::{TimingIndex, VvcTimingContext},
    layers::{LayerBinding, LayerRules, bit, immediate_refresh},
    operating_point::{OperatingInfo, opi_unit},
    picture::OrderSyntax,
    vui::SourceScan,
};
use crate::{
    VvcCodecError, VvcCodecResult, VvcLayerId, VvcNalUnit, VvcNaluHeader, VvcNaluType, VvcSyntax,
    output::derive_poc, params::SPS_VPS_ID_BITS,
};
use std::sync::Arc;
use wire_codec::{BitRead, ByteReader, RbspBitCursor, WireInspect, inspect::OwnedRbspBitReader};

// §§7.4.3.5 and 7.4.8 constrain the referenced SPS identifier and
// the PH placement for a CLVS. An unreferenced PPS or SPS changes neither.
#[derive(Clone, Copy)]
struct ClvsSyntax {
    sps: u8,
    embedded: bool,
}

#[derive(Default, Clone, Copy)]
struct LayerOrder {
    syntax: Option<ClvsSyntax>,
    previous_tid0: Option<i32>,
}

#[derive(Clone, Copy)]
struct Picture {
    evidence: Evidence,
    dependencies: u64,
    constraints: Constraints,
    references: InclusionReferences,
    ctbs: u64,
    layer: VvcLayerId,
    lsb: u16,
    poc: i32,
    non_reference: bool,
    mixed: bool,
    clvss: bool,
    required_htid_plus1: u8,
}

#[derive(Clone)]
pub(super) struct SpsTiming {
    bit_depth: u8,
    pub sli: SliLayer,
    pub hrd: Option<Arc<VvcTimingHrd>>,
    pub field_seq: bool,
    pub scan: Option<SourceScan>,
    pub constant_sar: bool,
    pub non_packed: bool,
    volume: super::VvcColourVolumeStatus,
    pub zero_dpb: bool,
}

struct SpsSyntax {
    constraints: BoundConstraints,
    order: OrderSyntax,
    limits: BpLimits,
    timing: SpsTiming,
}

pub(super) struct PhysicalPu {
    evidence: Evidence,
    dependencies: u64,
    constraints: Constraints,
    pub references: InclusionReferences,
    pub timing: SpsTiming,
    pub mask: MaskPicture,
    /// Source in the layered AU after removing must_discard NALs.
    pub field: Option<(usize, codec_h26x::VvcFieldInfo)>,
    pub max_tid: u8,
    pub not_discardable: bool,
    pub ctbs: u64,
    pub vcl_count: u16,
    pub start: usize,
    profile_updates: ProfileUpdates,
    clvs_syntax: ClvsSyntax,
    pub layer: VvcLayerId,
    pub temporal_id: u8,
    pub kind: VvcNaluType,
    pub immediate: bool,
    pub clvss: bool,
    pub poc: i32,
    pub mixed: bool,
}

/// A proven physical AU, before layer selection. Its VPS snapshot is the
/// one actually referenced by its first picture, even if the following
/// picture has already replaced a slot in the splitter.
pub struct VvcPhysicalAccessUnit<T> {
    pub(super) sdi: SdiBinding,
    pub(super) targets: PictureTargets,
    pub(super) depth: DepthBindings,
    pub(super) drap: DrapTargets,
    pub(super) crei_active: bool,
    pub(super) timing: TimingIndex,
    pub(super) units: Vec<(VvcNalUnit, T)>,
    pub(super) video: PhysicalVideo,
    pub(super) pictures: Vec<PhysicalPu>,
    pub(super) cvs_layers: u64,
    pub(super) ended_layers: u64,
    starts_cvs: bool,
    pending_opi: Option<usize>,
    mask_sources: Vec<(u8, usize)>,
}

impl<T> VvcPhysicalAccessUnit<T> {
    pub fn units(&self) -> &[(VvcNalUnit, T)] {
        &self.units
    }

    pub fn into_units(self) -> Vec<(VvcNalUnit, T)> {
        self.units
    }

    /// Timing evidence for an original NAL before OLS extraction or rewriting.
    pub fn timing(&self, index: usize) -> Option<&VvcTimingContext> {
        self.timing.get(index)
    }
    /// Inherited GFV/GEFV layout for this exact NAL in units().
    /// Independent of output order, and absent on self-contained payloads.
    pub fn face_video_context(&self, index: usize) -> Option<&crate::access::VvcFaceVideoContext> {
        self.targets.face_video_context(index, true)
    }

    /// Layer role from this source CVS, even if the SDI is dropped by extraction.
    pub fn layer_role(&self, layer: VvcLayerId) -> codec_h26x::VvcLayerRole {
        self.sdi.role(layer)
    }

    /// Local SDI only, as an original NAL index and logical RBSP payload byte offset.
    pub fn sdi_update(&self) -> Option<(usize, u32)> {
        self.sdi.physical_update()
    }

    /// Local whole-picture OMI before any discard or rewrite. The NAL
    /// index addresses the entire source AU, followed by its RBSP payload byte offset.
    pub fn object_mask_update(&self, layer: VvcLayerId) -> Option<(usize, u32)> {
        self.targets.masks.update(layer, true)
    }
    /// Local OMI carrier in the AU and its logical RBSP payload offset.
    /// Includes partial scope when no whole-picture update is available.
    pub fn object_mask_source(&self, layer: VvcLayerId) -> Option<(usize, u32)> {
        self.targets.masks.source(layer, true)
    }

    /// Whole-picture AR update before extraction or rewriting. Returns
    /// an index in units() and a logical RBSP payload byte offset.
    pub fn annotated_regions_update(&self, layer: VvcLayerId) -> Option<(usize, u32)> {
        self.targets.regions.update(layer, true)
    }
    /// Local AR carrier in the AU and its logical RBSP payload offset.
    /// Includes partial scope when no whole-picture update is available.
    pub fn annotated_regions_source(&self, layer: VvcLayerId) -> Option<(usize, u32)> {
        self.targets.regions.source(layer, true)
    }

    /// Local film grain source before discard or rewrite. The NAL index
    /// and logical RBSP payload offset include partial scope and cancels.
    /// A source alone does not establish whole-picture applicability.
    pub fn film_grain_update(&self, layer: VvcLayerId) -> Option<(usize, u32)> {
        self.targets.grain.source(layer, true)
    }
    /// ACI carrier and its RBSP payload offset before filtering or
    /// rewriting the AU. Includes cancellation and partial coverage.
    pub fn alpha_channel_update(&self, layer: VvcLayerId) -> Option<(usize, u32)> {
        self.targets.alpha.source(layer, true)
    }
    /// Local §8.15 declarations in the entire physical AU, including partial
    /// coverage. Persistence and applicability depend on output order.
    pub fn omnidirectional(&self, layer: VvcLayerId) -> crate::access::VvcOmnidirectionalSources {
        self.targets.omni_sources(layer, true)
    }
    /// H.274 §8.35 local updates, including cancellations and subpicture scope.
    /// Sources are relative to this entire AU.
    pub fn text_description_updates(
        &self,
        layer: VvcLayerId,
    ) -> impl ExactSizeIterator<Item = crate::access::VvcTextDescriptionUpdate> + '_ {
        self.targets.text_description_updates(layer, true)
    }
    /// H.274 §8.36 suffix declarations in decoding order. Each source
    /// indexes the entire AU in which the message was carried.
    pub fn face_video_updates(
        &self,
        layer: VvcLayerId,
    ) -> impl Iterator<Item = crate::access::VvcFaceVideoUpdate> + '_ {
        self.targets.face_video_updates(layer, true)
    }
    /// H.274 §8.37 declarations in this entire AU, in decoding order.
    /// Sources identify syntax only. No signature has been verified.
    pub fn signed_content_updates(
        &self,
        layer: VvcLayerId,
    ) -> impl Iterator<Item = crate::access::VvcSignedContentUpdate> + '_ {
        self.targets.signed_content_updates(layer, true)
    }
    /// H.274 §8.30 local declarations and containers in this entire AU.
    /// These sources do not imply that a chain was selected or applied.
    pub fn processing_updates(
        &self,
        layer: VvcLayerId,
    ) -> impl Iterator<Item = crate::access::VvcProcessingUpdate> + '_ {
        self.targets.processing_updates(layer, true)
    }
    /// H.274 §8.28 announcements in decoding order, with source NAL
    /// indices relative to the entire AU. They do not imply execution.
    pub fn neural_updates(
        &self,
        layer: VvcLayerId,
    ) -> impl Iterator<Item = crate::access::VvcNeuralUpdate> + '_ {
        self.targets.neural_updates(layer, true)
    }
    /// Local CTI declarations by ID for this target in the physical AU,
    /// including partial coverage. Resolve the original payload before OLS
    /// extraction or any rewriting of its scalable nesting carrier.
    pub fn colour_transforms(
        &self,
        layer: VvcLayerId,
    ) -> impl ExactSizeIterator<Item = crate::access::VvcColourTransformUpdate> + '_ {
        self.targets.colour_transforms(layer, true)
    }
    /// Static display metadata for a present layer before OLS extraction.
    /// Local sources address the entire AU, including other carrier layers.
    pub fn lighting(&self, layer: VvcLayerId) -> crate::access::VvcLighting {
        self.targets.lighting.get(layer, true)
    }
    /// H.274 §8.7.2 for this layer. Local coordinates address the entire AU.
    pub fn parameter_sets_inclusion(
        &self,
        layer: VvcLayerId,
    ) -> crate::access::VvcParameterSetsInclusionInfo {
        self.targets.parameter_sets_inclusion(layer, true)
    }
    /// Whole-picture shutter interval in decoding order (H.274 §8.27.2).
    /// May be inherited. Use the target picture’s temporal ID for ticks().
    pub fn shutter_interval(&self, layer: VvcLayerId) -> Option<codec_h26x::VvcShutterInterval> {
        self.targets.exposure.get(layer)
    }
    /// Whole-picture SII declared in this physical AU before extraction. Returns the
    /// NAL index and the logical RBSP payload byte offset, never a prior AU's.
    pub fn shutter_interval_update(&self, layer: VvcLayerId) -> Option<(usize, u32)> {
        self.targets.shutter.update(layer, true)
    }
    /// Local SII carrier in this physical AU before extraction and logical RBSP payload
    /// offset. Includes partial scope, which cannot replace a whole-picture source.
    pub fn shutter_interval_source(&self, layer: VvcLayerId) -> Option<(usize, u32)> {
        self.targets.shutter.source(layer, true)
    }
    /// Whole-picture ATC recommendation in decoding order (H.274 §8.12.2).
    /// May be inherited. Does not modify the signalled VUI transfer code.
    pub fn alternative_transfer(
        &self,
        layer: VvcLayerId,
    ) -> Option<codec_h26x::VvcAlternativeTransfer> {
        self.targets.preferred.get(layer)
    }
    /// Whole-picture ATC declared in this physical AU before extraction. Returns the
    /// NAL index and the logical RBSP payload byte offset, never a prior AU's.
    pub fn alternative_transfer_update(&self, layer: VvcLayerId) -> Option<(usize, u32)> {
        self.targets.transfer.update(layer, true)
    }
    /// Local ATC carrier in this physical AU before extraction and logical RBSP payload
    /// offset. Includes partial scope, which cannot replace a whole-picture source.
    pub fn alternative_transfer_source(&self, layer: VvcLayerId) -> Option<(usize, u32)> {
        self.targets.transfer.source(layer, true)
    }
    /// CCV eligibility from the active VUI and ATC, even on pictures
    /// without a new declaration. This does not imply full-picture scope.
    /// Returns None for a layer with no picture in this AU.
    pub fn content_colour_volume_status(
        &self,
        layer: VvcLayerId,
    ) -> Option<crate::access::VvcColourVolumeStatus> {
        let pu = self.pictures.iter().find(|pu| pu.layer == layer)?;
        Some(
            self.targets
                .preferred
                .colour_volume_status(layer, pu.timing.volume),
        )
    }
    /// Local CCV source in the physical AU before extraction and logical RBSP payload
    /// offset. Includes partial, ignored and cancelling declarations.
    pub fn content_colour_volume_update(&self, layer: VvcLayerId) -> Option<(usize, u32)> {
        self.targets.volume.source(layer, true)
    }
    /// Local frame packing, including partial scope and cancellation. The index
    /// is in the physical AU before projection and the offset in the NAL's logical RBSP.
    pub fn frame_packing_update(&self, layer: VvcLayerId) -> Option<(usize, u32)> {
        self.targets.packing.source(layer, true)
    }
    /// Local SPTI, including partial scope and cancellation. The index
    /// is in the physical AU before projection and the offset in the NAL's logical RBSP.
    pub fn source_picture_timing_update(&self, layer: VvcLayerId) -> Option<(usize, u32)> {
        self.targets.source_timing.source(layer, true)
    }
    /// Local sampling phase declaration, including partial coverage.
    /// Index in this physical AU before extraction or rewriting and logical RBSP payload byte offset.
    pub fn phase_indication_update(&self, layer: VvcLayerId) -> Option<(usize, u32)> {
        self.targets.phase.source(layer, true)
    }
    /// Local encoder optimization update, including cancellation and partial coverage.
    /// Index in this physical AU before extraction or rewriting and logical RBSP payload byte offset.
    pub fn encoder_optimization_update(&self, layer: VvcLayerId) -> Option<(usize, u32)> {
        self.targets.optimization.source(layer, true)
    }
    /// Local modality update, including cancellation and partial scope.
    /// Index in this physical AU before extraction or rewriting and logical RBSP payload byte offset.
    pub fn modality_update(&self, layer: VvcLayerId) -> Option<(usize, u32)> {
        self.targets.modality.source(layer, true)
    }
    /// Local image metadata group, including cancellation and partial scope.
    /// Index in this physical AU before extraction or rewriting and logical RBSP payload byte offset.
    pub fn image_format_update(&self, layer: VvcLayerId) -> Option<(usize, u32)> {
        self.targets.image_format.source(layer, true)
    }
    /// Local AI usage restrictions request, including cancellation and partial scope.
    /// Index in this physical AU before extraction or rewriting and logical RBSP payload byte offset.
    pub fn ai_usage_update(&self, layer: VvcLayerId) -> Option<(usize, u32)> {
        self.targets.ai_usage.source(layer, true)
    }
    /// Local packed regions update, including cancellation and partial scope.
    /// Index in this physical AU before extraction or rewriting and logical RBSP payload byte offset.
    pub fn packed_regions_update(&self, layer: VvcLayerId) -> Option<(usize, u32)> {
        self.targets.packed_regions.source(layer, true)
    }
    /// First PRI carried by this PU, independently of the scalable nesting targets.
    /// Index in the physical AU before extraction and logical RBSP payload byte offset.
    pub fn packed_regions_carrier(&self, layer: VvcLayerId) -> Option<(usize, u32)> {
        self.targets
            .packed_list(layer)
            .map(|list| list.location(true))
    }
    /// Local orientation update, including cancellation and partial scope.
    /// Index in this physical AU before extraction or rewriting and logical RBSP payload byte offset.
    pub fn display_orientation_update(&self, layer: VvcLayerId) -> Option<(usize, u32)> {
        self.targets.orientation.source(layer, true)
    }
    /// Local SARI update, including cancellation and partial scope.
    /// Index in this physical AU before extraction or rewriting and logical RBSP payload byte offset.
    pub fn sample_aspect_ratio_update(&self, layer: VvcLayerId) -> Option<(usize, u32)> {
        self.targets.aspect_ratio.source(layer, true)
    }

    /// Effective whole-picture DRI for this source layer in decoding order.
    /// A sparse AU may update a layer even if it has no PU in this AU.
    pub fn depth_representation(
        &self,
        layer: VvcLayerId,
    ) -> Option<&codec_h26x::VvcDepthRepresentationInfo> {
        self.depth.value(layer)
    }

    /// Local update only, before any NAL discard, OLS extraction or SEI
    /// rewrite. The pair identifies the NAL in units() and the logical
    /// RBSP byte offset of the DRI payload in that NAL.
    pub fn depth_update(&self, layer: VvcLayerId) -> Option<(usize, u32)> {
        self.depth.physical_update(layer)
    }

    /// Updated layers and their physical NAL indices and payload RBSP byte
    /// offsets. Includes targets with no coded picture in this access unit.
    pub fn depth_updates(&self) -> impl Iterator<Item = (VvcLayerId, usize, u32)> + '_ {
        self.depth.physical_updates()
    }

    /// Primary layer and original OMI NAL for each new mask precision
    /// maximum. Keep the latest tag per layer until the next CVS: a later
    /// auxiliary picture can still satisfy the declaration (H.266 D.12.16).
    pub fn mask_precision_sources(&self) -> impl Iterator<Item = (u8, &T)> {
        self.mask_sources
            .iter()
            .map(|&(primary, i)| (primary, &self.units[i].1))
    }

    pub fn starts_cvs(&self) -> bool {
        self.starts_cvs
    }

    /// Save the first such VCL while an inherited OPI conflicts with this
    /// CVS. A late OPI may still resolve it. Clear the saved source when
    /// this returns None, or on any input discontinuity.
    pub fn pending_opi_source(&self) -> Option<&T> {
        self.pending_opi.map(|i| &self.units[i].1)
    }
}

struct LayerGraph {
    vps: VvcNalUnit,
    bindings: Vec<LayerBinding>,
    profiles: Vec<VvcVpsProfile>,
    timing_ols: TimingOls,
}

pub(super) struct PhysicalVideo {
    limits: BpLimits,
    timing_ols: TimingOls,
    inferred_limit: super::constraints::PictureLimit,
    pub(super) same_timing: bool,
    pub(super) vps: Option<VvcNalUnit>,
    pub(super) layer: VvcLayerId,
    pub(super) max_tid: u8,
}

impl PhysicalVideo {
    fn check_ols(&self, index: u16, layers: u64, excluded: &mut u64) -> VvcCodecResult<()> {
        if self.vps.is_none() {
            if index != 0 {
                return Err(VvcCodecError::picture("unknown inferred OLS"));
            }
            return Ok(());
        }
        let included = self
            .timing_ols
            .layers(index)
            .ok_or_else(|| VvcCodecError::picture("unknown OPI output layer set"))?;
        *excluded = layers & !included;
        if *excluded != 0 {
            return Err(VvcCodecError::picture("CVS layer outside signalled OPI"));
        }
        Ok(())
    }
}

struct PhysicalPictures {
    video: PhysicalVideo,
    layers: u64,
    eos_layers: u64,
    eos_dependents: u64,
    pictures: Vec<PhysicalPu>,
    required_htid_plus1: u8,
}

// §7.4.3.3, dependencyFlag in Eq. (28). Compare the SPSs actually
// used by pictures, including transitive references and layers that an
// OLS selection may later discard. A sparse AU retains the latest known
// reference format. An EOS does not take effect in a later PU of this AU.
struct LayerFormats([Option<(crate::VvcChromaFormat, u8)>; VvcLayerId::MAX_ASSIGNED as usize + 1]);

impl Default for LayerFormats {
    fn default() -> Self {
        Self([None; VvcLayerId::MAX_ASSIGNED as usize + 1])
    }
}

impl LayerFormats {
    fn observe(&mut self, pu: &PhysicalPu) -> VvcCodecResult<()> {
        let format = pu.mask.sample_format();
        let mut references = pu.dependencies;
        while references != 0 {
            let reference = references.trailing_zeros() as usize;
            if self.0[reference].is_some_and(|f| f != format) {
                return Err(VvcCodecError::picture(
                    "sample format differs between dependent layers",
                ));
            }
            references &= references - 1;
        }
        self.0[usize::from(pu.layer.get())] = Some(format);
        Ok(())
    }
}

#[derive(Default)]
struct SourceSequence {
    formats: LayerFormats,
    selected: Option<VvcOperatingPoint>,
    profiles: DciProfiles,
    info: OperatingInfo,
    sps_in_cvs: u16,
    buffering: CvsBuffering,
    declarations: CvsDeclarations,
    inclusion: InclusionHistory,
    layers: u64,
    nesting: CvsNesting,
    require_clvss: u64,
    vps: Option<VvcNalUnit>,
}

impl SourceSequence {
    fn finish_cvs(&self) -> VvcCodecResult<()> {
        self.info.finish_cvs()?;
        self.declarations.finish_cvs()
    }

    fn complete<T>(
        &mut self,
        pictures: PhysicalPictures,
        units: Group<T>,
        at: &mut impl FnMut(&T),
        on_previous: impl FnOnce(VvcCodecError) -> VvcCodecResult<()>,
    ) -> VvcCodecResult<VvcPhysicalAccessUnit<T>> {
        let PhysicalPictures {
            video,
            layers,
            eos_layers,
            eos_dependents,
            mut pictures,
            required_htid_plus1,
        } = pictures;
        // A later delimiter can trigger validation of this AU. Attribute
        // deferred failures to the committed syntax, never that delimiter.
        let index = |layer| {
            units
                .iter()
                .position(|(n, _)| {
                    !n.must_discard()
                        && n.header().nal_unit_type.is_vcl()
                        && n.header().nuh_layer_id == layer
                })
                .expect("physical PU has a VCL")
        };
        let vcl = |layer| &units[index(layer)].1;
        at(vcl(pictures[0].layer));
        let opi = opi_unit(&units);
        // §§3.36, 3.56 and 3.71. Starting every individual layer is
        // insufficient: the AU must be entirely IRAP or entirely GDR.
        let gdr = pictures[0].kind == VvcNaluType::GdrNut;
        let same_refresh_class = pictures.iter().all(|pu| {
            !pu.mixed
                && if gdr {
                    pu.kind == VvcNaluType::GdrNut
                } else {
                    pu.kind.is_irap()
                }
        });
        let starts_cvs = same_refresh_class && pictures.iter().all(|pu| pu.clvss);
        if !starts_cvs && self.layers == 0 {
            return Err(VvcCodecError::picture("missing initial CVSS AU"));
        }
        // The private splitter of the layered assembler defers its DCI
        // decision to the PU reader, where complete slice evidence exists.
        // Public source splitting still checks every PU before extraction.
        let mut profiles = self.selected.is_none().then_some(&mut self.profiles);
        // An individual layer's CLVSS does not reset other layers' SPSs.
        // Check the physical PU order before an OLS can discard any of them.
        if starts_cvs {
            self.sps_in_cvs = 0;
            self.formats = LayerFormats::default();
        } else if layers & !self.layers != 0
            || !same_vps_content(self.vps.as_ref(), video.vps.as_ref())
        {
            if let Some(pu) = pictures.iter().find(|pu| self.layers & bit(pu.layer) == 0) {
                at(vcl(pu.layer));
            }
            return Err(VvcCodecError::picture("new layer or VPS within a CVS"));
        }
        if let Some(profiles) = &mut profiles {
            profiles.begin_au(
                starts_cvs.then_some(layers),
                &video.timing_ols,
                video.inferred_limit,
            );
        }
        let refresh = same_refresh_class && (starts_cvs || layers == self.layers);
        let aud = aud_unit(&units);
        check_aud(aud.map(|(a, _)| a), video.vps.as_ref(), refresh).inspect_err(|_| {
            if let Some((_, tag)) = aud {
                at(tag);
            }
        })?;
        let selected = video.vps.as_ref().filter(|_| self.selected.is_some());
        let mut timing = TimingIndex::default();
        let mut contents = self
            .nesting
            .begin(
                starts_cvs,
                if starts_cvs { layers } else { self.layers },
                pictures
                    .iter()
                    .map(|pu| (pu.layer, pu.timing.sli.count, pu.clvss, pu.immediate)),
                video.same_timing,
                &video.timing_ols,
            )
            .with_buffering(&mut self.buffering, starts_cvs, video.limits)
            .with_pictures(
                BpPictures::physical(&pictures),
                self.selected,
                selected.is_some(),
            )
            // A DUI applies to an operation point, not the layer carrying
            // the SEI NAL. Use a safe upper bound if picture sizes differ.
            .with_max_ctbs(pictures.iter().map(|p| p.ctbs).max().expect("physical PU"));
        let mut fields = Vec::new();
        let mut bound = 0u64;
        let mut discarded = 0;
        for (i, pu) in pictures.iter().enumerate() {
            let end = pictures.get(i + 1).map_or(units.len(), |next| next.start);
            let group = &units[pu.start..end];
            pu.profile_updates
                .check_sps(&mut self.sps_in_cvs, group, &mut *at)?;
            if let Some(profiles) = &mut profiles {
                profiles.bind_ptl(pu.profile_updates, video.vps.as_ref(), pu.references.sps);
            }
            let mut first_vcl = true;
            let mut sei = PuSei::default();
            for (index, (n, tag)) in group.iter().enumerate() {
                if n.must_discard() {
                    discarded += 1;
                    continue;
                }
                let kind = n.header().nal_unit_type;
                if kind.is_vcl() {
                    // The lookahead may already have started a new CLVS or
                    // encountered EOS. Use this PU's snapshot, before pruning.
                    if pu.clvs_syntax.sps != pu.references.sps {
                        at(tag);
                        return Err(VvcCodecError::picture(
                            "SPS identifier changed within a CLVS",
                        ));
                    }
                    if pu.clvs_syntax.embedded != n.picture_header().is_some() {
                        at(tag);
                        return Err(VvcCodecError::picture("PH placement changed within a CLVS"));
                    }
                    pu.constraints
                        .check_slice(kind, n.picture_header().is_some(), first_vcl)
                        .inspect_err(|_| at(tag))?;
                    if first_vcl {
                        self.formats.observe(pu).inspect_err(|_| at(tag))?;
                    }
                    if let Some(profiles) = &mut profiles {
                        profiles
                            .check_slice(
                                &video.timing_ols,
                                n,
                                first_vcl.then_some(1),
                                pu.immediate,
                                pu.evidence,
                            )
                            .inspect_err(|_| at(tag))?;
                    }
                    first_vcl = false;
                    contents.observe_vcl(n.header(), !pu.mixed && !pu.immediate);
                    if !pu.mixed && kind != pu.kind {
                        at(tag);
                        return Err(VvcCodecError::picture(
                            "different VCL types in an unmixed picture",
                        ));
                    }
                    // §7.4.2.2. Every picture of an IRAP or GDR AU has
                    // the same NAL type, even across independent layers.
                    if refresh && kind != pictures[0].kind {
                        at(tag);
                        return Err(VvcCodecError::picture(
                            "different NAL types in a refresh AU",
                        ));
                    }
                } else {
                    check_non_vcl_header(n, pu.layer, pu.temporal_id).inspect_err(|_| at(tag))?;
                    if let Some(profiles) = &mut profiles {
                        profiles
                            .observe(
                                &video.timing_ols,
                                n,
                                (pu.layer, pu.max_tid, pu.constraints.no_aps),
                            )
                            .inspect_err(|_| at(tag))?;
                    }
                    sei.observe(group, index).inspect_err(|_| at(tag))?;
                    timing.push(
                        pu.start + index,
                        contents
                            .observe_fields(
                                n,
                                (pu.start + index, pu.start + index - discarded),
                                |whole, info| {
                                    // One retained source per layer, even for nested
                                    // messages addressing PUs other than their owner.
                                    let fresh = whole & layers & !bound;
                                    if fresh != 0 {
                                        bound |= fresh;
                                        fields.push((fresh, pu.start + index - discarded, info));
                                    }
                                },
                            )
                            .inspect_err(|_| at(tag))?,
                    );
                }
            }
        }
        if let Err((index, error)) = contents.check_signed_content(
            &units,
            starts_cvs,
            refresh,
            video.vps.as_ref(),
            Some(video.max_tid),
            self.selected.is_some(),
        ) {
            at(&units[index].1);
            return Err(error);
        }
        let mut checked_sei = contents.finish(&units).map_err(|(tag, error)| {
            at(tag);
            error
        })?;
        if let Err((i, error)) = checked_sei
            .targets
            .check_omni_physical(&mut pictures, &units)
            .and_then(|()| checked_sei.packed.check_physical(&mut pictures))
            .and_then(|()| {
                checked_sei
                    .targets
                    .check_optimization_physical(&mut pictures)
            })
        {
            at(&units[i].1);
            return Err(error);
        }
        if let Err((i, error)) =
            self.inclusion
                .physical(&mut checked_sei.targets, &pictures, &units)
        {
            at(&units[i].1);
            return Err(error);
        }
        if let Err((i, error)) = checked_sei.regions.check_physical(&mut pictures) {
            at(&units[i].1);
            return Err(error);
        }
        if bound != 0 {
            for pu in &mut pictures {
                pu.field = fields.iter().find_map(|&(layers, nal, info)| {
                    (bit(pu.layer) & layers != 0).then_some((nal, info))
                });
            }
        }
        let previous_error = starts_cvs.then(|| self.finish_cvs().err()).flatten();
        if let Err((i, error)) = self.declarations.check(
            &units,
            starts_cvs,
            layers,
            selected,
            ActivePictures::Physical(&mut pictures),
        ) {
            at(&units[i].1);
            return Err(error);
        }
        for pu in &mut pictures {
            pu.mask.release_pps();
        }
        let previous = self.info.declared_ols();
        if starts_cvs {
            if let Some(error) = previous_error {
                on_previous(error)?;
            }
            self.info.start_cvs();
        }
        let checked = self.info.observe(&units, required_htid_plus1);
        checked.inspect_err(|_| {
            if let Some((_, tag)) = opi {
                at(tag);
            } else if let Some(pu) = pictures
                .iter()
                .find(|pu| !pu.immediate && pu.temporal_id + 1 == required_htid_plus1)
            {
                at(vcl(pu.layer));
            }
        })?;
        if starts_cvs {
            self.layers = layers;
            self.vps = video.vps.clone();
        }
        // §§7.4.2.2, 7.4.3.11. An EOS may belong to a different layer
        // than the containing PU. Its dependent layers must start a new
        // CLVS the first time they appear in a *subsequent* AU, even if
        // they skipped several AUs. Do not apply it to this AU's later PUs.
        if eos_layers & !self.layers != 0 {
            if let Some((_, tag)) = units.iter().find(|(n, _)| {
                !n.must_discard()
                    && n.header().nal_unit_type == VvcNaluType::EosNut
                    && bit(n.header().nuh_layer_id) & self.layers == 0
            }) {
                at(tag);
            }
            return Err(VvcCodecError::picture("EOS layer absent from CVS"));
        }
        if self.require_clvss & layers != 0
            && let Some(pu) = pictures
                .iter()
                .find(|pu| !pu.clvss && self.require_clvss & bit(pu.layer) != 0)
        {
            at(vcl(pu.layer));
            return Err(VvcCodecError::picture(
                "dependent layer did not restart after EOS",
            ));
        }
        self.nesting = checked_sei.nesting;
        let depth = self.nesting.depth.clone();
        let ended_layers = eos_layers | eos_dependents;
        self.nesting.end_clvs(ended_layers);
        self.require_clvss = (self.require_clvss & !layers) | (eos_dependents & self.layers);
        let mut excluded = 0;
        if let Some(index) = self.info.declared_ols()
            && (starts_cvs || previous != Some(index))
        {
            self.info
                .check_ols(video.check_ols(index, self.layers, &mut excluded))
                .inspect_err(|_| {
                    if let Some((_, tag)) = opi {
                        at(tag);
                    }
                })?;
        }
        let pending_opi = self.info.finish_cvs().is_err().then(|| {
            let pu = pictures.iter().find(|pu| {
                if excluded != 0 {
                    excluded & bit(pu.layer) != 0
                } else {
                    !pu.immediate && pu.temporal_id + 1 == required_htid_plus1
                }
            });
            index(pu.unwrap_or(&pictures[0]).layer)
        });
        Ok(VvcPhysicalAccessUnit {
            sdi: self.declarations.sdi.clone(),
            targets: checked_sei.targets,
            depth,
            drap: checked_sei.drap,
            crei_active: self.declarations.crei_active(),
            timing,
            units,
            video,
            pictures,
            cvs_layers: self.layers,
            ended_layers: ended_layers & self.layers,
            starts_cvs,
            pending_opi,
            mask_sources: self.declarations.take_mask_sources(),
        })
    }
}

impl Picture {
    fn starts_au_after(self, previous: Self) -> bool {
        self.layer.get() <= previous.layer.get()
            || self.lsb != previous.lsb
            || self.poc != previous.poc
    }
}

/// Bounded physical AU splitter for VVC layers. An increasing
/// layer ID can still start an AU when either POC component differs.
/// Pass each complete group to VvcIndependentSubBitstream::extract_au.
pub struct VvcAccessUnitSplitter<T> {
    ended: bool,
    sets: ParameterSets,
    sequence: SourceSequence,
    pictures: Option<PhysicalPictures>,
    syntax: [Option<SpsSyntax>; 1 << SPS_VPS_ID_BITS],
    graph: Option<LayerGraph>,
    // §7.4.6.1 makes this signal common across all VPSs and SPSs. Keep
    // positive evidence from the parameter sets we have actually bound.
    hrd: BitstreamHrd,
    order: [LayerOrder; VvcLayerId::MAX_ASSIGNED as usize + 1],
    previous: Option<Picture>,
    // An AUD or OPI proves that the preceding AU ended before the
    // following PH is available. Its first VCL still has to satisfy §7.4.2.4.3.
    delimited_after: Option<Picture>,
    pending: Vec<(VvcNalUnit, T)>,
    bytes: usize,
    standalone: Option<usize>,
    // Prefix SEI and UNSPEC 28/29 can occur between two slices. They start
    // the next PU only if the next VCL proves the start of another picture.
    candidate: Option<(usize, usize)>,
}

impl<T> Default for VvcAccessUnitSplitter<T> {
    fn default() -> Self {
        Self {
            ended: false,
            sets: ParameterSets::default(),
            sequence: SourceSequence::default(),
            pictures: None,
            syntax: [const { None }; 1 << SPS_VPS_ID_BITS],
            graph: None,
            hrd: BitstreamHrd::default(),
            order: [LayerOrder::default(); VvcLayerId::MAX_ASSIGNED as usize + 1],
            previous: None,
            delimited_after: None,
            pending: Vec::new(),
            bytes: 0,
            standalone: None,
            candidate: None,
        }
    }
}

type Group<T> = Vec<(VvcNalUnit, T)>;

impl<T> VvcAccessUnitSplitter<T> {
    pub(super) fn with_sets(sets: ParameterSets, selected: VvcOperatingPoint) -> Self {
        Self {
            sets,
            sequence: SourceSequence {
                selected: Some(selected),
                ..SourceSequence::default()
            },
            ..Self::default()
        }
    }

    /// A physical EOB terminates all OLSs, including after a selection change.
    pub fn has_ended(&self) -> bool {
        self.ended
    }

    /// An AUD or OPI proves the preceding AU boundary without having to
    /// consume the delimiter. A caller can keep that delimiter if deferred
    /// validation of the previous AU fails. A VCL needs the full POC check
    /// in [Self::push_tracked] and cannot be split on its header alone.
    pub fn finish_before_tracked(
        &mut self,
        next: &VvcNalUnit,
        mut at: impl FnMut(&T),
        on_previous: impl FnOnce(VvcCodecError) -> VvcCodecResult<()>,
    ) -> VvcCodecResult<Option<VvcPhysicalAccessUnit<T>>> {
        if next.must_discard()
            || !matches!(
                next.header().nal_unit_type,
                VvcNaluType::AudNut | VvcNaluType::OpiNut
            )
            || self.previous.is_none()
        {
            return Ok(None);
        }
        if let Some((index, _)) = self.candidate {
            at(&self.pending[index].1);
            *self = Self::default();
            return Err(VvcCodecError::picture("AU prefix precedes AUD or OPI"));
        }
        self.finish_access_unit_tracked(at, on_previous)
    }

    /// The caller has an authoritative AU boundary. Keep parameter slots,
    /// deferred OPI constraints and POC history for the following AU.
    pub(super) fn finish_access_unit_tracked(
        &mut self,
        mut at: impl FnMut(&T),
        on_previous: impl FnOnce(VvcCodecError) -> VvcCodecResult<()>,
    ) -> VvcCodecResult<Option<VvcPhysicalAccessUnit<T>>> {
        if self.pending.is_empty() {
            return Ok(None);
        }
        if self.previous.is_none() || self.candidate.is_some() || self.standalone.is_some() {
            let index = self
                .standalone
                .or_else(|| self.candidate.map(|c| c.0))
                .unwrap_or(self.pending.len() - 1);
            at(&self.pending[index].1);
            *self = Self::default();
            return Err(VvcCodecError::picture("incomplete final physical AU"));
        }
        let previous = std::mem::take(&mut self.pending);
        self.bytes = 0;
        self.delimited_after = self.previous.take();
        self.complete(previous, &mut at, on_previous)
            .map(Some)
            .inspect_err(|_| *self = Self::default())
    }

    /// Commit an AU on the first proven boundary, including EOB itself.
    /// Errors reset picture history but cannot reopen a terminated bitstream.
    pub fn push(
        &mut self,
        nal: VvcNalUnit,
        tag: T,
    ) -> VvcCodecResult<Option<VvcPhysicalAccessUnit<T>>> {
        self.push_tracked(nal, tag, |_| {}, Err, |_| {})
    }

    /// Report the source of contextual errors, including a buffered OPI
    /// whose constraints cannot be checked before the complete AU is known.
    /// A new CVS can confirm a conflict in the preceding CVS. `on_previous`
    /// can report it against [VvcPhysicalAccessUnit::pending_opi_source] or
    /// [VvcPhysicalAccessUnit::mask_precision_sources] and return Ok to
    /// continue. A final conflict calls `terminal` and still fails.
    pub fn push_tracked(
        &mut self,
        nal: VvcNalUnit,
        tag: T,
        mut at: impl FnMut(&T),
        mut on_previous: impl FnMut(VvcCodecError) -> VvcCodecResult<()>,
        terminal: impl FnOnce(Option<&T>),
    ) -> VvcCodecResult<Option<VvcPhysicalAccessUnit<T>>> {
        at(&tag);
        if self.ended {
            return Err(VvcCodecError::picture("NAL after end of bitstream"));
        }
        let eob = !nal.must_discard() && nal.header().nal_unit_type == VvcNaluType::EobNut;
        let ready = self
            .push_inner(nal, tag, &mut at, &mut on_previous)
            .inspect_err(|_| *self = Self::default())?;
        if !eob {
            return Ok(ready);
        }
        // §7.4.3.12. Return the valid prefix now, before a trailing NAL
        // could invalidate it. EOB itself can never begin the next AU.
        debug_assert!(ready.is_none());
        let result = self.finish_tracked(at, on_previous, terminal);
        self.ended = true;
        result
    }

    pub fn finish(&mut self) -> VvcCodecResult<Option<VvcPhysicalAccessUnit<T>>> {
        self.finish_tracked(|_| {}, Err, |_| {})
    }

    /// Finish the input with the same source tracking as [Self::push_tracked].
    pub fn finish_tracked(
        &mut self,
        mut at: impl FnMut(&T),
        on_previous: impl FnOnce(VvcCodecError) -> VvcCodecResult<()>,
        terminal: impl FnOnce(Option<&T>),
    ) -> VvcCodecResult<Option<VvcPhysicalAccessUnit<T>>> {
        let au = self.finish_access_unit_tracked(&mut at, on_previous)?;
        let result = self.sequence.finish_cvs().inspect_err(|error| {
            // An earlier AU may have been returned before this conflict was known.
            let source = au.as_ref().and_then(|au| match error {
                VvcCodecError::MaskSampleWidth { primary, .. } => au
                    .mask_precision_sources()
                    .find_map(|(id, tag)| (id == *primary).then_some(tag)),
                _ => au.pending_opi_source(),
            });
            if let Some(source) = source {
                at(source);
            }
            terminal(source);
        });
        *self = Self {
            ended: self.ended,
            ..Self::default()
        };
        result.map(|()| au)
    }

    fn complete(
        &mut self,
        units: Group<T>,
        at: &mut impl FnMut(&T),
        on_previous: impl FnOnce(VvcCodecError) -> VvcCodecResult<()>,
    ) -> VvcCodecResult<VvcPhysicalAccessUnit<T>> {
        self.sequence.complete(
            self.pictures.take().expect("physical picture"),
            units,
            at,
            on_previous,
        )
    }

    fn push_inner(
        &mut self,
        nal: VvcNalUnit,
        tag: T,
        at: &mut impl FnMut(&T),
        on_previous: &mut impl FnMut(VvcCodecError) -> VvcCodecResult<()>,
    ) -> VvcCodecResult<Option<VvcPhysicalAccessUnit<T>>> {
        use VvcNaluType::*;
        let header = nal.header();
        let kind = header.nal_unit_type;
        let mut ready = self.finish_before_tracked(&nal, &mut *at, &mut *on_previous)?;
        if ready.is_some() {
            at(&tag);
        }
        if !nal.must_discard() {
            // Delimiters have already closed the previous AU. Suffixes
            // cannot start a PU, so their predecessor is also known now.
            if matches!(kind, AudNut | OpiNut) || kind.requires_preceding_vcl() {
                let last = self
                    .pending
                    .iter()
                    .rfind(|(n, _)| !n.must_discard())
                    .map(|(n, _)| n.header().nal_unit_type);
                check_pu_order(last, kind)?;
            }
            if kind.is_au_prefix(true) && self.previous.is_some() {
                self.candidate
                    .get_or_insert((self.pending.len(), self.bytes));
            }
            if self.standalone.is_some() {
                check_after_ph(kind)?;
            }
            if matches!(kind, VpsNut | SpsNut | PpsNut) {
                self.sets.insert_signalled(&nal, &mut self.hrd)?;
                if let VvcSyntax::Sps(s) = nal.syntax() {
                    self.syntax[usize::from(s.sps_seq_parameter_set_id)] = None;
                }
            }
            if kind == PhNut && self.standalone.replace(self.pending.len()).is_some() {
                return Err(VvcCodecError::picture(
                    "duplicate standalone picture header",
                ));
            }
            if kind == EosNut {
                let pictures = self
                    .pictures
                    .as_mut()
                    .filter(|_| self.candidate.is_none())
                    .ok_or_else(|| VvcCodecError::picture("EOS before picture"))?;
                let layer = bit(header.nuh_layer_id);
                if pictures.eos_layers & layer == 0 {
                    pictures.eos_layers |= layer;
                    if pictures.video.vps.is_some()
                        && let Some(graph) = &self.graph
                    {
                        for binding in &graph.bindings {
                            if binding.rules.dependencies & layer != 0 {
                                pictures.eos_dependents |= bit(binding.rules.id);
                            }
                        }
                    }
                }
                self.order[usize::from(header.nuh_layer_id.get())] = LayerOrder::default();
            }
            if kind.is_vcl() {
                let standalone = self.standalone.take();
                if standalone.is_some() && nal.picture_header().is_some() {
                    return Err(VvcCodecError::picture("duplicate picture header"));
                }
                if standalone.is_some() || nal.picture_header().is_some() {
                    let (picture, video, timing, mask) = self.picture(&nal, standalone)?;
                    if let Some(prev) = self.delimited_after.take()
                        && !picture.starts_au_after(prev)
                    {
                        return Err(VvcCodecError::picture("delimiter inside a physical AU"));
                    }
                    if self
                        .previous
                        .is_some_and(|prev| picture.starts_au_after(prev))
                    {
                        let (index, bytes) =
                            self.candidate.unwrap_or((self.pending.len(), self.bytes));
                        let next = self.pending.split_off(index);
                        let previous = std::mem::replace(&mut self.pending, next);
                        ready = Some(self.complete(previous, at, on_previous)?);
                        at(&tag);
                        self.bytes -= bytes;
                    }
                    let layer = bit(picture.layer);
                    let pu = PhysicalPu {
                        evidence: picture.evidence,
                        dependencies: picture.dependencies,
                        constraints: picture.constraints,
                        references: picture.references,
                        timing,
                        mask,
                        field: None,
                        max_tid: video.max_tid,
                        not_discardable: false,
                        ctbs: picture.ctbs,
                        vcl_count: 0,
                        profile_updates: self.sets.profile_updates,
                        clvs_syntax: self.order[usize::from(picture.layer.get())]
                            .syntax
                            .expect("active physical layer"),
                        start: if self.pictures.is_some() {
                            self.candidate
                                .map_or(self.pending.len(), |(index, _)| index)
                        } else {
                            0
                        },
                        layer: picture.layer,
                        temporal_id: header.temporal_id(),
                        kind,
                        immediate: picture.required_htid_plus1 == 0,
                        clvss: picture.clvss,
                        poc: picture.poc,
                        mixed: picture.mixed,
                    };
                    if let Some((_, source)) = self.pending[pu.start..].iter().find(|(n, _)| {
                        !n.must_discard() && n.header().nal_unit_type.requires_preceding_vcl()
                    }) {
                        at(source);
                        return Err(VvcCodecError::picture("suffix before first slice"));
                    }
                    if let Some(state) = &mut self.pictures {
                        if video.vps.is_none()
                            || !same_vps_content(state.video.vps.as_ref(), video.vps.as_ref())
                        {
                            return Err(VvcCodecError::picture("inconsistent VPS in physical AU"));
                        }
                        if pu.temporal_id != state.pictures[0].temporal_id {
                            return Err(VvcCodecError::picture(
                                "different VCL temporal IDs in input AU",
                            ));
                        }
                        state.video.same_timing |= video.same_timing;
                        state.video.limits.include(video.limits);
                        state.layers |= layer;
                        state.pictures.push(pu);
                        state.required_htid_plus1 =
                            state.required_htid_plus1.max(picture.required_htid_plus1);
                    } else {
                        self.pictures = Some(PhysicalPictures {
                            video,
                            layers: layer,
                            eos_layers: 0,
                            eos_dependents: 0,
                            pictures: vec![pu],
                            required_htid_plus1: picture.required_htid_plus1,
                        });
                    }
                    self.previous = Some(picture);
                    self.sets.next_picture();
                } else if self.previous.is_some() {
                    // §7.4.2.4.4. A continuation rules out a new PU. Walk
                    // back to the previous slice, keeping the earliest error
                    // even when it precedes the tentative prefix.
                    let mut misplaced = None;
                    for (n, source) in self.pending.iter().rev() {
                        if n.must_discard() {
                            continue;
                        }
                        let reason = match n.header().nal_unit_type {
                            k if k.is_vcl() => break,
                            SuffixApsNut => "suffix APS before last slice",
                            EosNut => "EOS before last slice",
                            k if k.is_au_prefix(false) => "picture prefix between slices",
                            _ => continue,
                        };
                        misplaced = Some((source, reason));
                    }
                    if let Some((source, reason)) = misplaced {
                        at(source);
                        return Err(VvcCodecError::picture(reason));
                    }
                }
                let picture = self
                    .previous
                    .filter(|p| {
                        p.layer == header.nuh_layer_id
                            && self
                                .pictures
                                .as_ref()
                                .is_some_and(|s| s.pictures[0].temporal_id == header.temporal_id())
                    })
                    .ok_or_else(|| VvcCodecError::picture("missing PH in physical picture unit"))?;
                // Only proven, non-discarded VCL NALs reach this branch.
                // One AU is bounded by MAX_ANNEX_B_UNITS.
                let pu = self
                    .pictures
                    .as_mut()
                    .expect("active picture")
                    .pictures
                    .last_mut()
                    .expect("current PU");
                pu.vcl_count += 1;
                if header.temporal_id() == 0
                    && !picture.non_reference
                    && !matches!(kind, RadlNut | RaslNut)
                {
                    // §§3.115, 3.118 and D.3.2. Even in a mixed picture,
                    // one non-leading VCL proves this is not RADL or RASL.
                    pu.not_discardable = true;
                    self.order[usize::from(picture.layer.get())].previous_tid0 = Some(picture.poc);
                }
                self.candidate = None;
            }
        }
        self.bytes += nal.encoded_len();
        // Until the next VCL identifies its AU, the candidate prefix and
        // the physical AU it follows are independently bounded.
        let (start, bytes) = self.candidate.unwrap_or_default();
        check_au_size(self.pending.len() - start + 1, self.bytes - bytes)?;
        self.pending.push((nal, tag));
        Ok(ready)
    }

    fn picture(
        &mut self,
        vcl: &VvcNalUnit,
        standalone: Option<usize>,
    ) -> VvcCodecResult<(Picture, PhysicalVideo, SpsTiming, MaskPicture)> {
        let nal = standalone.map_or(vcl, |i| &self.pending[i].0);
        let ph = nal.picture_header().expect("PH or embedded PH");
        let header = vcl.header();
        let layer = header.nuh_layer_id;
        let (pps_nal, sps) = self.sets.picture_sets(ph.ph_pic_parameter_set_id)?;
        if nal.header().nuh_layer_id != layer || nal.header().temporal_id() != header.temporal_id()
        {
            return Err(VvcCodecError::picture(
                "PH and picture layer or temporal ID differ",
            ));
        }
        let pps_layer = pps_nal.header().nuh_layer_id;
        let VvcSyntax::Pps(pps) = pps_nal.syntax() else {
            unreachable!()
        };
        let VvcSyntax::Sps(prefix) = sps.syntax() else {
            unreachable!()
        };
        let id = prefix.sps_video_parameter_set_id;
        let vps = (id != 0)
            .then(|| self.sets.get(Slot::Vps(id)).cloned())
            .transpose()?;
        let implicit;
        let (rules, timing_ols, limits) = if let Some(vps) = &vps {
            if !same_vps_content(self.graph.as_ref().map(|g| &g.vps), Some(vps)) {
                let params = VvcVideoParameters::decode_wire(&mut ByteReader::from_bytes(
                    vps.payload().clone(),
                ))?;
                self.hrd.include(params.hrd_signal())?;
                let bindings = (0..=params.additional_layers.len())
                    .map(|i| params.layer_binding(params.layer_id(i).expect("known layer")))
                    .collect::<VvcCodecResult<Vec<_>>>()?;
                self.graph = Some(LayerGraph {
                    vps: vps.clone(),
                    bindings,
                    timing_ols: TimingOls::explicit(&params),
                    profiles: params.profiles,
                });
            }
            let graph = self.graph.as_ref().expect("loaded VPS");
            let binding = graph
                .bindings
                .iter()
                .find(|b| b.rules.id == layer)
                .ok_or_else(|| VvcCodecError::picture("VCL layer absent from active VPS"))?;
            (
                &binding.rules,
                graph.timing_ols.clone(),
                Some((binding, &graph.profiles)),
            )
        } else {
            implicit = LayerRules::single(layer);
            (&implicit, TimingOls::INFERRED, None)
        };
        rules.validate(sps.header().nuh_layer_id, pps_layer, false)?;
        let slot = &mut self.syntax[usize::from(pps.pps_seq_parameter_set_id)];
        let bound = match slot {
            Some(s) => s,
            None => {
                let sequence = VvcSequenceHeader::decode_wire(&mut ByteReader::from_bytes(
                    sps.payload().clone(),
                ))?;
                self.hrd.include(sequence.hrd_signal())?;
                slot.insert(SpsSyntax {
                    constraints: BoundConstraints::new(&sequence, None),
                    order: OrderSyntax::new(&sequence),
                    limits: BpLimits::sequence(&sequence),
                    timing: SpsTiming {
                        bit_depth: sequence
                            .prefix
                            .sample_format
                            .expect("bound SPS")
                            .sps_bitdepth_minus8
                            + 8,
                        sli: SliLayer::sequence(&sequence),
                        field_seq: sequence.sps_field_seq_flag,
                        scan: sequence.vui.as_ref().map(|v| v.source_scan()),
                        constant_sar: sequence.constant_sar(),
                        non_packed: sequence.non_packed(),
                        volume: super::VvcColourVolumeStatus::from_vui(sequence.vui.as_ref()),
                        zero_dpb: sequence
                            .dpb_parameters
                            .last()
                            .is_some_and(|d| d.dpb_max_dec_pic_buffering_minus1 == 0),
                        hrd: sequence.timing_hrd.map(Arc::new),
                    },
                })
            }
        };
        if let Some((binding, profiles)) = limits {
            binding.check_sps(profiles, prefix, bound.timing.bit_depth - 8)?;
        }
        let syntax = bound.order;
        // Resume at the logical end of the already parsed prefix. This
        // cannot be inferred from raw offsets in the presence of EPBs.
        let mut bits = OwnedRbspBitReader::new(nal.payload().as_ref());
        bits.skip_bits(bits.remaining_rbsp_bits()? - nal.unparsed_rbsp_bits())?;
        let order = syntax.read(&mut bits, ph.ph_gdr_pic_flag == Some(true))?;
        let state = &mut self.order[usize::from(layer.get())];
        let VvcNaluHeader {
            nal_unit_type: kind,
            ..
        } = header;
        let clvss =
            state.syntax.is_none() || (!pps.pps_mixed_nalu_types_in_pic_flag && kind.is_idr());
        if clvss {
            // §7.4.3.8 permits ph_gdr_or_irap_pic_flag = 0 on IRAP.
            if pps.pps_mixed_nalu_types_in_pic_flag
                || !(kind.is_irap() || kind == VvcNaluType::GdrNut)
            {
                return Err(VvcCodecError::picture(
                    "layer does not start with IRAP or GDR",
                ));
            }
            state.previous_tid0 = None;
            state.syntax = Some(ClvsSyntax {
                sps: pps.pps_seq_parameter_set_id,
                embedded: standalone.is_none(),
            });
        }
        let lsb = order.ph_pic_order_cnt_lsb;
        let poc = if let Some(prev) = self.previous
            && prev.layer.get() < layer.get()
            && prev.lsb == lsb
            && self
                .pictures
                .as_ref()
                .is_some_and(|p| p.layers & rules.dependencies != 0)
        {
            prev.poc
        } else {
            derive_poc(
                lsb,
                order.ph_poc_msb_cycle_val,
                syntax.modulus(),
                clvss,
                state.previous_tid0,
            )?
        };
        let immediate = immediate_refresh(
            kind,
            pps.pps_mixed_nalu_types_in_pic_flag,
            order.ph_recovery_poc_cnt,
        );
        if bound.timing.field_seq {
            rules.check_field_sps(prefix)?;
            rules.check_field_picture(header.temporal_id(), immediate)?;
        }
        Ok((
            Picture {
                evidence: bound.constraints.evidence(header.temporal_id()).picture(
                    rules.all_independent,
                    pps.pps_mixed_nalu_types_in_pic_flag,
                    Some(immediate),
                ),
                dependencies: rules.dependencies,
                constraints: bound.constraints.for_picture(
                    rules,
                    header.temporal_id(),
                    immediate,
                    pps.pps_mixed_nalu_types_in_pic_flag,
                ),
                references: InclusionReferences::new(prefix, pps),
                ctbs: pic_size_in_ctbs(prefix, pps),
                layer,
                lsb,
                poc,
                non_reference: ph.ph_non_ref_pic_flag,
                mixed: pps.pps_mixed_nalu_types_in_pic_flag,
                clvss,
                required_htid_plus1: if immediate {
                    0
                } else {
                    header.nuh_temporal_id_plus1.get()
                },
            },
            PhysicalVideo {
                inferred_limit: super::constraints::PictureLimit::for_profile(
                    prefix.profile_tier_level.as_deref(),
                ),
                limits: bound.limits,
                timing_ols,
                vps,
                layer,
                max_tid: prefix.sps_max_sublayers_minus1,
                same_timing: self.hrd.common_picture_timing(),
            },
            bound.timing.clone(),
            MaskPicture::new(pps_nal, pps, prefix, bound.timing.bit_depth),
        ))
    }
}
