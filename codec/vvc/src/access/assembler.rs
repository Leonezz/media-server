//! Picture validation shared by the independent and grouped OLS assemblers.
//! H.266 V4 §§7.4.2.2, 7.4.2.4.3–7.4.2.4.5, 7.4.3.8 and 7.4.8.
use super::{
    VvcConfig, VvcOperatingPoint, VvcPictureHeader, VvcSliceContext, VvcSliceHeader, VvcSliceType,
    config::{BitstreamHrd, ParameterSets, allocation, nal_bytes, same_vps_content},
    constraints::dci::DciProfiles,
    inspection::{TimingIndex, VvcTimingContext},
    operating_point::{ExternalSelection, OperatingState},
};
use crate::{
    VvcApsType, VvcAudPicType, VvcCodecError, VvcCodecResult, VvcLayerId, VvcNalUnit,
    VvcNaluHeader, VvcNaluType, VvcSyntax, annexb::MAX_ANNEX_B_UNITS,
};
use std::sync::Arc;
use wire_codec::{BitWrite, ByteReader, MsbBitWriter, WireCodecError, WireInspectWith};
mod input;
mod layered;
mod repetition;
pub use input::{VvcHrdInput, VvcTypeIIBytes};
pub use layered::{VvcLayeredAccessUnit, VvcLayeredAccessUnitAssembler, VvcPictureUnit};
pub(super) use repetition::{
    ActivePictures, AuSei, BpLimits, BpPictures, CvsBuffering, CvsDeclarations, CvsNesting,
    DepthBindings, DrapTargets, InclusionHistory, InclusionReferences, MaskPicture, PictureTargets,
    PuSei, SdiBinding, SliLayer, TimingOls,
};
pub(crate) use repetition::{
    MaskGeometry, MaskInput, OmniGrid, OmniInput, OptimizationInput, OutputSignals, PackedGrid,
    PackedList, TextGroup, TextRecord, TransformGroup,
};
pub use repetition::{
    VvcColourTransformState, VvcColourTransformUpdate, VvcFaceVideoAssociation,
    VvcFaceVideoBaseSource, VvcFaceVideoContext, VvcFaceVideoUpdate, VvcNeuralUpdate,
    VvcNeuralUpdateKind, VvcProcessingUpdate, VvcProcessingUpdateKind, VvcSignedContentAssociation,
    VvcSignedContentUpdate, VvcTextDescriptionUpdate,
};
pub use repetition::{
    VvcLighting, VvcLightingSignal, VvcOmnidirectionalSources, VvcParameterSetsInclusionInfo,
};

/// Coded refresh class. CRA and GDR require leading-picture/recovery policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VvcRandomAccess {
    None,
    Idr,
    Cra,
    Gdr,
}

/// Exact suffix APS values received on one continuous delivery path.
/// A configuration snapshot may contain other slots inherited before a seek.
/// Keep only delivered, still-active values, detached from the encoded AU.
#[derive(Clone, Debug, Default)]
pub struct VvcSuffixHistory {
    sets: Option<std::sync::Arc<[VvcNalUnit]>>,
}

impl VvcSuffixHistory {
    /// Start tracing the emitted stream with the suffix APS already
    /// delivered before the first NAL HRD schedule.
    pub fn seed_assembler(&self) -> VvcCodecResult<VvcAccessUnitAssembler> {
        VvcAccessUnitAssembler::try_with_parameter_sets(self.sets.as_deref().unwrap_or_default())
    }

    pub fn retained_heap_bytes(&self) -> usize {
        self.sets.as_deref().map_or(0, |sets| {
            2 * size_of::<usize>() + size_of_val(sets) + sets.iter().map(nal_bytes).sum::<usize>()
        })
    }

    /// Advance only if every referenced suffix was delivered previously.
    /// A replacement on this picture is available to the next one.
    pub fn advance<T>(&mut self, unit: &VvcAccessUnit<T>) -> bool {
        if unit.required_suffix_aps().any(|set| !self.contains(set)) {
            return false;
        }
        self.retain(|set| unit.config().aps().contains(set));
        self.commit(unit.units());
        true
    }

    pub(crate) fn contains(&self, set: &VvcNalUnit) -> bool {
        self.sets.as_deref().is_some_and(|sets| sets.contains(set))
    }

    pub(crate) fn retain(&mut self, keep: impl Fn(&VvcNalUnit) -> bool) {
        let Some(previous) = &self.sets else { return };
        let Some(first) = previous.iter().position(|set| !keep(set)) else {
            return;
        };
        let mut next = previous[..first].to_vec();
        next.extend(
            previous[first + 1..]
                .iter()
                .filter(|set| keep(set))
                .cloned(),
        );
        self.sets = (!next.is_empty()).then(|| next.into());
    }

    // §7.4.3.6. All layers write the same slots. In a multi-layer AU an
    // individual PU's snapshot omits sets it cannot see, so only an actual
    // prefix or suffix replacement can retire a delivered slot.
    pub(crate) fn commit<T>(&mut self, units: &[(VvcNalUnit, T)]) {
        use super::config::Slot;
        let previous = self.sets.as_deref().unwrap_or_default();
        let mut updates = None;
        for (nal, _) in units {
            let kind = nal.header().nal_unit_type;
            if !matches!(kind, VvcNaluType::PrefixApsNut | VvcNaluType::SuffixApsNut) {
                continue;
            }
            let Ok(slot) = Slot::of(nal) else { continue };
            if kind == VvcNaluType::PrefixApsNut
                && updates.is_none()
                && !previous.iter().any(|n| Slot::of(n).ok() == Some(slot))
            {
                continue;
            }
            let next = updates.get_or_insert_with(|| previous.to_vec());
            next.retain(|old| Slot::of(old).ok() != Some(slot));
            if kind == VvcNaluType::SuffixApsNut {
                next.push(nal.detached());
            }
        }
        if let Some(next) = updates {
            self.sets = (!next.is_empty()).then(|| next.into());
        }
    }
}

// The assembler validates the mapping from IDs to contiguous, increasing
// picture addresses. Multiple slices in one region advance its history once.
pub(crate) fn subpicture_groups(
    slices: &[VvcSliceHeader],
) -> impl Iterator<Item = &[VvcSliceHeader]> {
    slices.chunk_by(|a, b| a.sh_subpic_id == b.sh_subpic_id)
}

/// A D.12.4 or D.12.8 indication bound to actual slice ranges. NAL
/// indices refer to the entire AU, also for a nested cross-PU signal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct RapBinding {
    pub region: Option<usize>,
    pub slices: std::ops::Range<usize>,
    pub drap: Option<usize>,
    pub extended: Option<(usize, codec_h26x::VvcExtendedDrap)>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Picture {
    config: VvcConfig,
    header: VvcNaluHeader,
    constrained_rasl: bool,
    field: Option<(usize, codec_h26x::VvcFieldInfo)>,
    raps: Vec<RapBinding>,
    standalone: Option<Box<VvcPictureHeader>>,
    slices: Vec<VvcSliceHeader>,
    next_address: u32,
}

impl Picture {
    fn random_access(&self) -> VvcRandomAccess {
        if self.mixed() {
            return VvcRandomAccess::None;
        }
        match self.header.nal_unit_type {
            VvcNaluType::IdrNLp | VvcNaluType::IdrWRadl => VvcRandomAccess::Idr,
            VvcNaluType::CraNut => VvcRandomAccess::Cra,
            VvcNaluType::GdrNut => VvcRandomAccess::Gdr,
            _ => VvcRandomAccess::None,
        }
    }

    fn picture_header(&self) -> &VvcPictureHeader {
        self.standalone
            .as_deref()
            .or_else(|| self.slices[0].picture_header.as_deref())
            .expect("assembled picture has exactly one PH")
    }

    // D.4.2 prevNonDiscardableAu, shared by BP applicability and the
    // single-layer HRD counter. A mixed picture can have leading slices.
    fn not_discardable(&self) -> bool {
        self.header.temporal_id() == 0
            && !self.picture_header().prefix.ph_non_ref_pic_flag
            && self
                .slices
                .iter()
                .any(|s| !matches!(s.nal_unit_type, VvcNaluType::RaslNut | VvcNaluType::RadlNut))
    }
    fn mixed(&self) -> bool {
        self.config
            .picture()
            .prefix
            .pps_mixed_nalu_types_in_pic_flag
    }

    fn complete(&self) -> bool {
        self.next_address == self.config.picture().address_count()
    }

    /// Feed the active PPS and each already parsed slice to the same
    /// per-OLS decision, in NAL order, for either form of full assembly.
    fn check_profile(
        &self,
        profiles: &mut DciProfiles,
        nal: &VvcNalUnit,
        next_slice: &mut usize,
        immediate: bool,
    ) -> VvcCodecResult<Option<&VvcSliceHeader>> {
        let ols = self.config.operating_points().timing_ols();
        if !nal.header().nal_unit_type.is_vcl() {
            profiles.observe(ols, nal, self.config.inferred_aps_scope())?;
            return Ok(None);
        }
        // Only accepted VCL units are kept, one for each appended slice.
        let slice = self
            .slices
            .get(*next_slice)
            .ok_or_else(|| VvcCodecError::picture("VCL without bound slice"))?;
        let ph = self.picture_header();
        let evidence = self
            .config
            .dci_evidence(immediate, nal.header().temporal_id())
            .slice(ph, slice);
        // Count the bound PPS once. A mixed PU can lose part of its
        // VCL under C.6, so claim only the guaranteed tile there.
        let first_tiles = (*next_slice == 0).then(|| {
            if self.mixed() {
                1
            } else {
                self.config.picture().tile_count()
            }
        });
        profiles.check_slice(ols, nal, first_tiles, immediate, evidence)?;
        *next_slice += 1;
        Ok(Some(slice))
    }

    fn append(&mut self, slice: VvcSliceHeader) -> VvcCodecResult<()> {
        if slice.picture_address() != self.next_address {
            return Err(VvcCodecError::picture(
                "non-contiguous or duplicate slice address",
            ));
        }
        if let Some(flag) = slice.sh_no_output_of_prior_pics_flag
            && let Some(previous) = self
                .slices
                .iter()
                .find_map(|s| s.sh_no_output_of_prior_pics_flag)
            && previous != flag
        {
            return Err(VvcCodecError::picture(
                "inconsistent prior picture output flags",
            ));
        }
        if self.mixed() {
            // §7.4.2.2. Distinct NAL types are only possible across subpicture
            // boundaries. An IRAP subpicture can be mixed with TRAIL only.
            if let Some(previous) = self.slices.last()
                && previous.sh_subpic_id == slice.sh_subpic_id
                && previous.nal_unit_type != slice.nal_unit_type
            {
                return Err(VvcCodecError::picture(
                    "mixed NAL types within one subpicture",
                ));
            }
            let kind = slice.nal_unit_type;
            if kind == VvcNaluType::GdrNut
                || self.slices.iter().any(|other| {
                    let prior = other.nal_unit_type;
                    (kind.is_irap() || prior.is_irap())
                        && kind != prior
                        && kind != VvcNaluType::TrailNut
                        && prior != VvcNaluType::TrailNut
                })
            {
                return Err(VvcCodecError::picture(
                    "invalid combination of subpicture NAL types",
                ));
            }
        }
        self.next_address += 1 + slice.sh_num_tiles_in_slice_minus1.unwrap_or(0);
        self.slices.push(slice);
        Ok(())
    }
}

pub(super) fn aud_unit<T>(units: &[(VvcNalUnit, T)]) -> Option<(&crate::VvcAud, &T)> {
    let (n, tag) = units.iter().find(|(n, _)| !n.must_discard())?;
    match n.syntax() {
        VvcSyntax::Aud(a) => Some((a, tag)),
        _ => None,
    }
}

// §§7.4.2.4.3 and 7.4.3.10 apply to each complete AU, including the input
// before §C.6 can remove pictures and turn the AU into an IRAP or GDR AU.
pub(super) fn check_aud(
    aud: Option<&crate::VvcAud>,
    vps: Option<&VvcNalUnit>,
    refresh: bool,
) -> VvcCodecResult<()> {
    if let Some(aud) = aud {
        if aud.aud_irap_or_gdr_flag != refresh {
            return Err(VvcCodecError::picture("AUD refresh flag disagrees with AU"));
        }
    } else if refresh
        && matches!(vps.map(VvcNalUnit::syntax), Some(VvcSyntax::Vps(v)) if v.vps_max_layers_minus1 > 0)
    {
        return Err(VvcCodecError::picture(
            "multi-layer VPS refresh AU requires an AUD",
        ));
    }
    Ok(())
}

// §7.4.3.5, Eq. (66). The physical splitter already has both prefixes.
pub(super) fn pic_size_in_ctbs(sps: &crate::VvcSpsPrefix, pps: &crate::VvcPpsPrefix) -> u64 {
    let ctu = 1 << (sps.sps_log2_ctu_size_minus5 + 5);
    u64::from(pps.pps_pic_width_in_luma_samples.div_ceil(ctu))
        * u64::from(pps.pps_pic_height_in_luma_samples.div_ceil(ctu))
}

// §7.4.2.2. Match the containing PU even if a subsequent OLS selection
// would remove this NAL. A parameter set can belong to another layer.
pub(super) fn check_non_vcl_header(
    nal: &VvcNalUnit,
    layer: VvcLayerId,
    target: u8,
) -> VvcCodecResult<()> {
    use VvcNaluType::*;
    let h = nal.header();
    let tid = h.temporal_id();
    let valid = match h.nal_unit_type {
        OpiNut | DciNut | VpsNut | SpsNut => target == 0,
        PhNut | AudNut | FdNut | PrefixSeiNut | SuffixSeiNut => tid == target,
        PpsNut | PrefixApsNut | SuffixApsNut => tid >= target,
        _ => true,
    };
    if !valid {
        return Err(VvcCodecError::picture(
            "non-VCL temporal ID disagrees with AU",
        ));
    }
    if h.nuh_layer_id != layer && matches!(h.nal_unit_type, PhNut | FdNut) {
        return Err(VvcCodecError::picture(
            "PH or FD layer disagrees with picture",
        ));
    }
    // §§3.10 and D.2.2. A prefix belongs to the next VCL and a suffix to
    // the preceding one. Both have the layer of this PU's coded picture.
    if h.nuh_layer_id != layer && vcl_associated_sei(nal) {
        return Err(VvcCodecError::picture(
            "SEI layer disagrees with associated VCL",
        ));
    }
    Ok(())
}

fn vcl_associated_sei(nal: &VvcNalUnit) -> bool {
    matches!(nal.syntax(), VvcSyntax::Sei(messages) if messages.has_vcl_associated())
}

fn check_aud_slice(a: &crate::VvcAud, slice: &VvcSliceHeader) -> VvcCodecResult<()> {
    if matches!(
        (a.aud_pic_type, slice.slice_type()),
        (VvcAudPicType::I, VvcSliceType::P | VvcSliceType::B)
            | (VvcAudPicType::POrI, VvcSliceType::B)
    ) {
        return Err(VvcCodecError::picture("slice type not permitted by AUD"));
    }
    Ok(())
}

/// The actual coded picture in either an independent AU or a PU of a
/// layered AU. The output order and reference history belong to its owner.
pub(crate) struct CodedPicture<'a, T> {
    units: &'a [(VvcNalUnit, T)],
    picture: &'a Picture,
}

impl<'a, T> CodedPicture<'a, T> {
    pub(crate) fn units(&self) -> &'a [(VvcNalUnit, T)] {
        self.units
    }
    pub(crate) fn config(&self) -> &'a VvcConfig {
        &self.picture.config
    }
    pub(crate) fn picture_header(&self) -> &'a VvcPictureHeader {
        self.picture.picture_header()
    }
    pub(crate) fn constrained_rasl(&self) -> bool {
        self.picture.constrained_rasl
    }
    pub(crate) fn field(&self) -> Option<(usize, codec_h26x::VvcFieldInfo)> {
        self.picture.field
    }
    pub(crate) fn dependent_raps(&self) -> &'a [RapBinding] {
        &self.picture.raps
    }
    pub(crate) fn slices(&self) -> &'a [VvcSliceHeader] {
        &self.picture.slices
    }
    fn required_suffix_aps(self) -> impl Iterator<Item = &'a VvcNalUnit> {
        self.config().aps().iter().filter(move |set| {
            set.header().nal_unit_type == VvcNaluType::SuffixApsNut && self.references_aps(set)
        })
    }
    /// Test an APS from the activated configuration, after the assembler
    /// has restricted its layer and TemporalId (§7.4.3.6).
    pub(crate) fn references_aps(&self, nal: &VvcNalUnit) -> bool {
        self.aps_reference_slice(nal).is_some()
    }

    fn aps_reference_slice(&self, nal: &VvcNalUnit) -> Option<usize> {
        let VvcSyntax::Aps(aps) = nal.syntax() else {
            return None;
        };
        let id = aps.aps_adaptation_parameter_set_id;
        let in_ph = match aps.aps_params_type {
            VvcApsType::Lmcs => self.picture_header().ph_lmcs_aps_id == Some(id),
            VvcApsType::Scaling => self.picture_header().ph_scaling_list_aps_id == Some(id),
            VvcApsType::Alf => {
                let ph = self.picture_header();
                ph.ph_alf_aps_id_luma.contains(&id)
                    || ph.ph_alf_aps_id_chroma == Some(id)
                    || ph.ph_alf_cc_cb_aps_id == Some(id)
                    || ph.ph_alf_cc_cr_aps_id == Some(id)
            }
            VvcApsType::Reserved(_) => return None,
        };
        if in_ph {
            return Some(0);
        }
        if aps.aps_params_type != VvcApsType::Alf {
            return None;
        }
        self.slices().iter().position(|slice| {
            slice.sh_alf_aps_id_luma.contains(&id)
                || slice.sh_alf_aps_id_chroma == Some(id)
                || slice.sh_alf_cc_cb_aps_id == Some(id)
                || slice.sh_alf_cc_cr_aps_id == Some(id)
        })
    }
}

/// Identity of a committed picture in a parameter-set history. Keeps no
/// media, configuration or chain of earlier pictures alive.
#[derive(Clone, Debug)]
pub struct VvcAssemblyPosition(Arc<()>);

impl VvcAssemblyPosition {
    pub(crate) fn same_as(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// A whole single-layer picture, ordered non-VCL NALs and caller-owned
/// source tags. Only the assembler can construct an access unit.
#[derive(Clone, Debug)]
pub struct VvcAccessUnit<T = ()> {
    type_ii_bytes: Option<input::Measurement>,
    sdi: SdiBinding,
    targets: PictureTargets,
    depth: DepthBindings,
    timing: TimingIndex,
    units: Vec<(VvcNalUnit, T)>,
    picture: Picture,
    operating_point: VvcOperatingPoint,
    previous: Option<VvcAssemblyPosition>,
    position: VvcAssemblyPosition,
}

// Assembly provenance is local to a reader. Identical bitstreams and tags
// compare equally even when assembled by independent readers.
impl<T: PartialEq> PartialEq for VvcAccessUnit<T> {
    fn eq(&self, other: &Self) -> bool {
        self.units == other.units
            && self.sdi == other.sdi
            && self.targets == other.targets
            && self.depth == other.depth
            && self.timing == other.timing
            && self.picture == other.picture
            && self.operating_point == other.operating_point
    }
}
impl<T: Eq> Eq for VvcAccessUnit<T> {}

impl VvcAccessUnit<()> {
    /// Validate one externally delimited picture. An embedded second picture
    /// or a dangling prefix is an error, even when the first AU was complete.
    pub fn try_new(config: Option<VvcConfig>, units: Vec<VvcNalUnit>) -> VvcCodecResult<Self> {
        config
            .map(VvcAccessUnitAssembler::with_config)
            .unwrap_or_default()
            .assemble(units)
    }
}

impl VvcAccessUnitAssembler<()> {
    /// Consume one bounded AU using this assembler's configuration and selection.
    pub fn assemble(mut self, units: Vec<VvcNalUnit>) -> VvcCodecResult<VvcAccessUnit> {
        for unit in units {
            if self.push(unit, ())?.is_some() {
                return Err(VvcCodecError::picture(
                    "multiple pictures in a bounded access unit",
                ));
            }
        }
        self.finish()?
            .ok_or_else(|| VvcCodecError::picture("empty access unit"))
    }
}

impl<T> VvcAccessUnit<T> {
    pub fn units(&self) -> &[(VvcNalUnit, T)] {
        self.coded_picture().units()
    }
    /// Index in this AU's units() and field information for a whole picture.
    /// A pending field can be checked only when its picture is output.
    pub fn field_info(&self) -> Option<(usize, codec_h26x::VvcFieldInfo)> {
        self.coded_picture().field()
    }
    /// H.274 §8.19.2 role for this picture in the assembled CVS.
    pub fn layer_role(&self) -> codec_h26x::VvcLayerRole {
        self.sdi.role(self.picture.header.nuh_layer_id)
    }
    /// Local SDI only, as a units() index and logical RBSP payload byte offset.
    pub fn sdi_update(&self) -> Option<(usize, u32)> {
        self.sdi.update()
    }
    /// Whole-picture OMI signalled here, including cancellation. Returns
    /// the NAL index in units() and the logical RBSP payload byte offset.
    pub fn object_mask_update(&self) -> Option<(usize, u32)> {
        self.targets
            .masks
            .update(self.picture.header.nuh_layer_id, false)
    }
    /// Local OMI carrier in the AU and its logical RBSP payload offset.
    /// Includes partial scope when no whole-picture update is available.
    pub fn object_mask_source(&self) -> Option<(usize, u32)> {
        self.targets
            .masks
            .source(self.picture.header.nuh_layer_id, false)
    }
    /// Whole-picture AR update (including cancellation) in this AU only.
    /// Returns the units() index and logical RBSP payload byte offset.
    pub fn annotated_regions_update(&self) -> Option<(usize, u32)> {
        self.targets
            .regions
            .update(self.picture.header.nuh_layer_id, false)
    }
    /// Local AR carrier in the AU and its logical RBSP payload offset.
    /// Includes partial scope when no whole-picture update is available.
    pub fn annotated_regions_source(&self) -> Option<(usize, u32)> {
        self.targets
            .regions
            .source(self.picture.header.nuh_layer_id, false)
    }
    /// Local film grain source, including cancellation and partial scope.
    /// The pair addresses units() and the logical RBSP payload byte.
    /// A source alone does not establish whole-picture applicability.
    pub fn film_grain_update(&self) -> Option<(usize, u32)> {
        self.targets
            .grain
            .source(self.picture.header.nuh_layer_id, false)
    }
    /// Local ACI in units() and its logical RBSP payload byte offset.
    /// Includes cancellation and partial coverage, not earlier updates.
    pub fn alpha_channel_update(&self) -> Option<(usize, u32)> {
        self.targets
            .alpha
            .source(self.picture.header.nuh_layer_id, false)
    }
    /// Local §8.15 declarations in the entire AU, including partial
    /// coverage. Persistence and applicability depend on output order.
    pub fn omnidirectional(&self) -> crate::access::VvcOmnidirectionalSources {
        self.targets
            .omni_sources(self.picture.header.nuh_layer_id, false)
    }
    /// H.274 §8.35 local updates, including cancellations and subpicture scope.
    /// Sources are relative to this entire AU.
    pub fn text_description_updates(
        &self,
    ) -> impl ExactSizeIterator<Item = VvcTextDescriptionUpdate> + '_ {
        self.targets
            .text_description_updates(self.picture.header.nuh_layer_id, false)
    }
    /// H.274 §8.36 suffix declarations in decoding order. Each source
    /// indexes the entire AU in which the message was carried.
    pub fn face_video_updates(
        &self,
    ) -> impl Iterator<Item = crate::access::VvcFaceVideoUpdate> + '_ {
        self.targets
            .face_video_updates(self.picture.header.nuh_layer_id, false)
    }
    /// H.274 §8.37 declarations in this entire AU, in decoding order.
    /// Sources identify syntax only. No signature has been verified.
    pub fn signed_content_updates(
        &self,
    ) -> impl Iterator<Item = crate::access::VvcSignedContentUpdate> + '_ {
        self.targets
            .signed_content_updates(self.picture.header.nuh_layer_id, false)
    }
    /// H.274 §8.30 local declarations and containers in this entire AU.
    /// These sources do not imply that a chain was selected or applied.
    pub fn processing_updates(
        &self,
    ) -> impl Iterator<Item = crate::access::VvcProcessingUpdate> + '_ {
        self.targets
            .processing_updates(self.picture.header.nuh_layer_id, false)
    }
    /// H.274 §8.28 announcements in decoding order, with source NAL
    /// indices relative to the entire AU. They do not imply execution.
    pub fn neural_updates(&self) -> impl Iterator<Item = crate::access::VvcNeuralUpdate> + '_ {
        self.targets
            .neural_updates(self.picture.header.nuh_layer_id, false)
    }
    /// Local CTI declarations by ID in this entire AU. A partial source
    /// is returned for tracing even when its whole-picture effect is unknown.
    pub fn colour_transforms(
        &self,
    ) -> impl ExactSizeIterator<Item = VvcColourTransformUpdate> + '_ {
        self.targets
            .colour_transforms(self.picture.header.nuh_layer_id, false)
    }
    /// Static display metadata for this picture.
    /// Local sources address the entire AU, including other carrier layers.
    pub fn lighting(&self) -> crate::access::VvcLighting {
        self.targets
            .lighting
            .get(self.picture.header.nuh_layer_id, false)
    }
    /// H.274 §8.7.2 for this layer. Local coordinates address the entire AU.
    pub fn parameter_sets_inclusion(&self) -> crate::access::VvcParameterSetsInclusionInfo {
        self.targets
            .parameter_sets_inclusion(self.layer_id(), false)
    }
    /// Whole-picture shutter interval in decoding order (H.274 §8.27.2).
    /// May be inherited. Use the target picture’s temporal ID for ticks().
    pub fn shutter_interval(&self) -> Option<codec_h26x::VvcShutterInterval> {
        self.targets.exposure.get(self.picture.header.nuh_layer_id)
    }
    /// Whole-picture SII declared in this entire AU. Returns the
    /// NAL index and the logical RBSP payload byte offset, never a prior AU's.
    pub fn shutter_interval_update(&self) -> Option<(usize, u32)> {
        self.targets
            .shutter
            .update(self.picture.header.nuh_layer_id, false)
    }
    /// Local SII carrier in this entire AU and logical RBSP payload
    /// offset. Includes partial scope, which cannot replace a whole-picture source.
    pub fn shutter_interval_source(&self) -> Option<(usize, u32)> {
        self.targets
            .shutter
            .source(self.picture.header.nuh_layer_id, false)
    }
    /// Whole-picture ATC recommendation in decoding order (H.274 §8.12.2).
    /// May be inherited. Does not modify the signalled VUI transfer code.
    pub fn alternative_transfer(&self) -> Option<codec_h26x::VvcAlternativeTransfer> {
        self.targets.preferred.get(self.picture.header.nuh_layer_id)
    }
    /// Whole-picture ATC declared in this entire AU. Returns the
    /// NAL index and the logical RBSP payload byte offset, never a prior AU's.
    pub fn alternative_transfer_update(&self) -> Option<(usize, u32)> {
        self.targets
            .transfer
            .update(self.picture.header.nuh_layer_id, false)
    }
    /// Local ATC carrier in this entire AU and logical RBSP payload
    /// offset. Includes partial scope, which cannot replace a whole-picture source.
    pub fn alternative_transfer_source(&self) -> Option<(usize, u32)> {
        self.targets
            .transfer
            .source(self.picture.header.nuh_layer_id, false)
    }
    /// CCV eligibility from the active VUI and ATC, even on pictures
    /// without a new declaration. This does not imply full-picture scope.
    pub fn content_colour_volume_status(&self) -> crate::access::VvcColourVolumeStatus {
        self.targets.colour_volume_status(self.config())
    }
    /// Local CCV source in the entire AU and logical RBSP payload
    /// offset. Includes partial, ignored and cancelling declarations.
    pub fn content_colour_volume_update(&self) -> Option<(usize, u32)> {
        self.targets
            .volume
            .source(self.picture.header.nuh_layer_id, false)
    }
    /// Local frame packing, including partial scope and cancellation. The index
    /// is in the entire AU and the offset in the NAL's logical RBSP.
    pub fn frame_packing_update(&self) -> Option<(usize, u32)> {
        self.targets
            .packing
            .source(self.picture.header.nuh_layer_id, false)
    }
    /// Local SPTI, including partial scope and cancellation. The index
    /// is in the entire AU and the offset in the NAL's logical RBSP.
    pub fn source_picture_timing_update(&self) -> Option<(usize, u32)> {
        self.targets
            .source_timing
            .source(self.picture.header.nuh_layer_id, false)
    }
    /// Local sampling phase declaration, including partial coverage.
    /// Index in the complete AU's units() and logical RBSP payload byte offset.
    pub fn phase_indication_update(&self) -> Option<(usize, u32)> {
        self.targets
            .phase
            .source(self.picture.header.nuh_layer_id, false)
    }
    /// Local encoder optimization update, including cancellation and partial coverage.
    /// Index in the complete AU's units() and logical RBSP payload byte offset.
    pub fn encoder_optimization_update(&self) -> Option<(usize, u32)> {
        self.targets
            .optimization
            .source(self.picture.header.nuh_layer_id, false)
    }
    /// Local modality update, including cancellation and partial scope.
    /// Index in the complete AU's units() and logical RBSP payload byte offset.
    pub fn modality_update(&self) -> Option<(usize, u32)> {
        self.targets
            .modality
            .source(self.picture.header.nuh_layer_id, false)
    }
    /// Local image metadata group, including cancellation and partial scope.
    /// Index in the complete AU's units() and logical RBSP payload byte offset.
    pub fn image_format_update(&self) -> Option<(usize, u32)> {
        self.targets
            .image_format
            .source(self.picture.header.nuh_layer_id, false)
    }
    /// Local AI usage restrictions request, including cancellation and partial scope.
    /// Index in the complete AU's units() and logical RBSP payload byte offset.
    pub fn ai_usage_update(&self) -> Option<(usize, u32)> {
        self.targets
            .ai_usage
            .source(self.picture.header.nuh_layer_id, false)
    }
    /// Local packed regions update, including cancellation and partial scope.
    /// Index in the complete AU's units() and logical RBSP payload byte offset.
    pub fn packed_regions_update(&self) -> Option<(usize, u32)> {
        self.targets
            .packed_regions
            .source(self.picture.header.nuh_layer_id, false)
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
        self.targets
            .orientation
            .source(self.picture.header.nuh_layer_id, false)
    }
    /// Local SARI update, including cancellation and partial scope.
    /// Index in the complete AU's units() and logical RBSP payload byte offset.
    pub fn sample_aspect_ratio_update(&self) -> Option<(usize, u32)> {
        self.targets
            .aspect_ratio
            .source(self.picture.header.nuh_layer_id, false)
    }
    pub(crate) fn output_signals(&self) -> OutputSignals<'_> {
        self.targets.signals(
            &self.picture,
            &self.units,
            &self.sdi,
            self.operating_point().highest_tid(),
        )
    }
    /// Effective whole-picture H.274 §8.22.2 declaration, possibly
    /// inherited from a previous AU in the same CLVS.
    pub fn depth_representation(&self) -> Option<&codec_h26x::VvcDepthRepresentationInfo> {
        self.depth.value(self.picture.header.nuh_layer_id)
    }
    /// Local DRI update only. Returns the index in units() and logical
    /// RBSP payload byte offset. Inherited values have no local source.
    pub fn depth_update(&self) -> Option<(usize, u32)> {
        self.depth.update(self.picture.header.nuh_layer_id)
    }
    pub fn into_units(self) -> Vec<(VvcNalUnit, T)> {
        self.units
    }
    pub fn into_nals(self) -> Vec<VvcNalUnit> {
        self.units.into_iter().map(|(nal, _)| nal).collect()
    }
    /// Use the index in this AU's units(), not a source tag or a PU index.
    pub fn timing(&self, index: usize) -> Option<&VvcTimingContext> {
        self.timing.get(index)
    }
    /// Inherited GFV/GEFV layout for this exact NAL in units().
    /// Independent of output order, and absent on self-contained payloads.
    pub fn face_video_context(&self, index: usize) -> Option<&crate::access::VvcFaceVideoContext> {
        self.targets.face_video_context(index, false)
    }

    pub fn without_sources(self) -> VvcAccessUnit<()> {
        VvcAccessUnit {
            type_ii_bytes: self.type_ii_bytes,
            sdi: self.sdi,
            targets: self.targets,
            depth: self.depth,
            timing: self.timing,
            units: self.units.into_iter().map(|(n, _)| (n, ())).collect(),
            picture: self.picture,
            operating_point: self.operating_point,
            previous: self.previous,
            position: self.position,
        }
    }
    pub fn position(&self) -> VvcAssemblyPosition {
        self.position.clone()
    }
    /// True only for adjacent commits of the same assembler, including
    /// transactional clones. Seeding a fresh assembler from an identical
    /// configuration cannot restore physical parameter-set origins.
    pub fn follows(&self, previous: &VvcAssemblyPosition) -> bool {
        self.previous.as_ref().is_some_and(|p| p.same_as(previous))
    }
    pub fn config(&self) -> &VvcConfig {
        &self.picture.config
    }
    pub(crate) fn coded_picture(&self) -> CodedPicture<'_, T> {
        CodedPicture {
            units: &self.units,
            picture: &self.picture,
        }
    }
    /// Does the current picture reference this APS slot (§7.4.3.6)?
    pub fn references_aps(&self, nal: &VvcNalUnit) -> bool {
        nal.header().nuh_layer_id == self.layer_id() && self.coded_picture().references_aps(nal)
    }
    /// Suffix APS dependencies which a receiver must already have obtained
    /// from earlier pictures. The current picture's own suffixes come later.
    pub fn required_suffix_aps(&self) -> impl Iterator<Item = &VvcNalUnit> {
        self.coded_picture()
            .required_suffix_aps()
            .filter(|nal| nal.header().nuh_layer_id == self.layer_id())
    }
    /// The same active VPS/SPS/PPS with any suffix APS updates applied for
    /// subsequent pictures (§7.4.3.6). This picture still uses [Self::config].
    pub fn config_after_picture(&self) -> VvcCodecResult<VvcConfig> {
        let mut sets = None;
        for (nal, _) in &self.units {
            if nal.header().nal_unit_type == VvcNaluType::SuffixApsNut {
                sets.get_or_insert_with(|| ParameterSets::from_config(self.config().clone()))
                    .insert(nal)?;
            }
        }
        match sets {
            Some(mut sets) => sets.activate(self.picture_header().prefix.ph_pic_parameter_set_id),
            None => Ok(self.config().clone()),
        }
    }
    pub fn picture_header(&self) -> &VvcPictureHeader {
        self.picture.picture_header()
    }
    /// Nominal output interval in seconds (numerator, denominator) when the
    /// selected single-layer operation point has a fixed frame rate. Includes
    /// the applicable display repetition count. This does not assign DTS or PTS.
    pub fn fixed_frame_interval(&self) -> Option<(u64, u32)> {
        let sps = self.config().sequence();
        if sps.sps_field_seq_flag {
            return None;
        }
        sps.output_interval(
            self.operating_point.highest_tid(),
            self.targets.output_periods?,
        )
    }

    /// Effective §8.1.1 selection, including OPI inherited across CVSs.
    pub fn operating_point(&self) -> VvcOperatingPoint {
        self.operating_point
    }
    pub fn slices(&self) -> &[VvcSliceHeader] {
        &self.picture.slices
    }
    pub fn layer_id(&self) -> VvcLayerId {
        self.picture.header.nuh_layer_id
    }
    pub(super) fn hrd_signal(&self) -> (&super::timing::removal::Signal, bool) {
        (&self.targets.hrd, self.picture.not_discardable())
    }
    pub fn temporal_id(&self) -> u8 {
        self.picture.header.temporal_id()
    }
    pub fn random_access(&self) -> VvcRandomAccess {
        self.picture.random_access()
    }
    /// A complete, configuration-bound IDR with only I slices. Under
    /// §§3.72 and 7.4.3.8 the PH may leave IRAP status unspecified and
    /// allow inter slices even when all actual slices are intra.
    pub fn is_random_access(&self) -> bool {
        self.random_access() == VvcRandomAccess::Idr
            && self
                .slices()
                .iter()
                .all(|s| s.slice_type() == VvcSliceType::I)
    }

    /// Whether a new receiver can start here with the active prefix sets.
    /// A structural IDR may still rely on a suffix APS carried by an earlier AU.
    pub fn can_start_stream(&self) -> bool {
        self.is_random_access() && self.required_suffix_aps().next().is_none()
    }

    /// Structural start for a decoder observing its first AU (§8.1.1).
    /// CRA requires suppression of associated RASL pictures and GDR may
    /// require unavailable references. The caller must also validate the
    /// suffix APS history and apply the actual CLVSS and recovery rules.
    pub fn is_decoding_refresh(&self) -> bool {
        match self.random_access() {
            VvcRandomAccess::Idr => self.is_random_access(),
            VvcRandomAccess::Cra => true,
            VvcRandomAccess::Gdr => self.picture_header().ph_recovery_poc_cnt.is_some(),
            VvcRandomAccess::None => false,
        }
    }

    /// Synthesize a delimiter for a transport that requires one. H.266
    /// Table 7 specifies the narrowest superset of the AU's slice types.
    pub fn make_aud(&self) -> VvcCodecResult<VvcNalUnit> {
        let pic_type = if self
            .slices()
            .iter()
            .any(|s| s.slice_type() == VvcSliceType::B)
        {
            VvcAudPicType::BOrPOrI
        } else if self
            .slices()
            .iter()
            .any(|s| s.slice_type() == VvcSliceType::P)
        {
            VvcAudPicType::POrI
        } else {
            VvcAudPicType::I
        };
        let header = VvcNaluHeader {
            nal_unit_type: VvcNaluType::AudNut,
            ..self.picture.header
        };
        aud_nal(
            header,
            self.random_access() != VvcRandomAccess::None,
            pic_type,
        )
    }

    /// Includes the backing arrays, payloads and configuration. Generic
    /// source tags count inline within the array, excluding external owners.
    pub fn retained_heap_bytes(&self) -> usize {
        // Two reference counts per live identity. Charge shared allocations
        // in full, as for the immutable configuration snapshot.
        (1 + usize::from(self.previous.is_some())) * 2 * size_of::<usize>()
            + allocation(&self.units)
            + match &self.type_ii_bytes {
                Some(input::Measurement::AnnexB(lengths)) => allocation(lengths),
                _ => 0,
            }
            + self.sdi.retained_heap_bytes()
            + self.targets.retained_heap_bytes()
            + self.depth.retained_heap_bytes()
            + self.timing.retained_heap_bytes()
            + self
                .units
                .iter()
                .map(|(nal, _)| nal_bytes(nal))
                .sum::<usize>()
            + self.config().retained_heap_bytes()
            + size_of::<VvcPictureHeader>()
            + self.picture_header().retained_heap_bytes()
            + allocation(&self.picture.slices)
            + allocation(&self.picture.raps)
            + self
                .slices()
                .iter()
                .map(|s| {
                    allocation(&s.sh_extra_bit)
                        + allocation(&s.sh_alf_aps_id_luma)
                        + s.controls.retained_heap_bytes()
                })
                .sum::<usize>()
    }
}

pub(super) fn aud_nal(
    header: VvcNaluHeader,
    refresh: bool,
    picture_type: VvcAudPicType,
) -> VvcCodecResult<VvcNalUnit> {
    let mut writer = MsbBitWriter::new();
    writer.write_bit(refresh);
    writer.write_bits(3, u64::from(picture_type.code()))?;
    writer.write_rbsp_trailing_bits();
    VvcNalUnit::try_new(header, writer.into_ebsp_bytes())
}

// §§7.4.2.4.3–4. The preceding NAL belongs to the same PU. Discarded
// units do not count towards adjacency or the start of an AU.
pub(super) fn check_pu_order(last: Option<VvcNaluType>, kind: VvcNaluType) -> VvcCodecResult<()> {
    use VvcNaluType::*;
    let reason = match kind {
        AudNut if last.is_some() => "AUD must be first",
        OpiNut if last.is_some() && last != Some(AudNut) => "OPI must be first after optional AUD",
        EosNut | EobNut => return Ok(()),
        _ if last == Some(EosNut) => "NAL after end of sequence in the same PU",
        _ => return Ok(()),
    };
    Err(VvcCodecError::picture(reason))
}

// §7.4.2.4.4. A standalone PH references the preceding parameter slots.
pub(super) fn check_after_ph(kind: VvcNaluType) -> VvcCodecResult<()> {
    use VvcNaluType::*;
    if matches!(kind, DciNut | VpsNut | SpsNut | PpsNut) {
        return Err(VvcCodecError::picture("parameter set or DCI after PH"));
    }
    Ok(())
}

pub(super) fn check_au_size(count: usize, bytes: usize) -> VvcCodecResult<()> {
    for (value, max) in [
        (count, MAX_ANNEX_B_UNITS),
        (bytes, VvcAccessUnitAssembler::<()>::MAX_UNIT_BYTES),
    ] {
        if value > max {
            return Err(WireCodecError::LengthOverflow { value, max }.into());
        }
    }
    Ok(())
}

#[derive(Clone, Default)]
enum Sequence {
    #[default]
    Start,
    Active {
        config: VvcConfig,
        embedded: bool,
    },
    AfterEos,
    AfterEob,
}

/// Bounded H.266 V4 access-unit assembler. Each input must be one complete
/// NAL. Source tags are opaque and follow the original NAL order unchanged.
/// On any error all pending state and cached parameter sets are discarded.
/// For transactional input, clone at an AU boundary to keep all parameter
/// slots and sequence state without copying a pending picture or its tags.
#[derive(Clone)]
pub struct VvcAccessUnitAssembler<T = ()> {
    sets: ParameterSets,
    dci: DciProfiles,
    sps_in_cvs: u16,
    buffering: CvsBuffering,
    declarations: CvsDeclarations,
    inclusion: InclusionHistory,
    nesting: CvsNesting,
    hrd: BitstreamHrd,
    last: Option<VvcAssemblyPosition>,
    sequence: Sequence,
    operating: OperatingState,
    units: Vec<(VvcNalUnit, T)>,
    bytes: usize,
    coverage: input::Coverage,
    sei: PuSei,
    standalone: Option<usize>,
    picture: Option<Picture>,
    // Only the multi-layer assembler can pass a selected PU for parsing.
    layered: bool,
}

impl<T> Default for VvcAccessUnitAssembler<T> {
    fn default() -> Self {
        Self {
            sets: ParameterSets::default(),
            dci: DciProfiles::default(),
            sps_in_cvs: 0,
            buffering: CvsBuffering::default(),
            declarations: CvsDeclarations::default(),
            inclusion: InclusionHistory::default(),
            nesting: CvsNesting::default(),
            hrd: BitstreamHrd::default(),
            last: None,
            sequence: Sequence::Start,
            operating: OperatingState::default(),
            units: Vec::new(),
            bytes: 0,
            coverage: input::Coverage::default(),
            sei: PuSei::default(),
            standalone: None,
            picture: None,
            layered: false,
        }
    }
}

impl<T> VvcAccessUnitAssembler<T> {
    /// Maximum sum of encoded NAL sizes in one access unit, excluding framing.
    pub const MAX_UNIT_BYTES: usize = 64 * 1024 * 1024;

    /// Restore parameter slots at an external AU boundary. Activation waits
    /// for the first picture's PPS reference. Snapshot NALs are never added
    /// to that picture's ordered NALs or assigned source tags.
    pub fn try_with_parameter_sets<'a>(
        nals: impl IntoIterator<Item = &'a VvcNalUnit>,
    ) -> VvcCodecResult<Self> {
        let mut assembler = Self::default();
        for nal in nals {
            assembler.sets.insert(nal)?;
        }
        assembler.sets.next_picture();
        Ok(assembler)
    }

    /// Supply newly declared, previously absent slots between complete AUs.
    /// Existing sets keep their original delivery order. A suffix APS must
    /// arrive with its original picture. A failed update invalidates the
    /// assembly branch just like a failed NAL push.
    pub fn supply_missing_parameters<'a>(
        &mut self,
        nals: impl IntoIterator<Item = &'a VvcNalUnit>,
    ) -> VvcCodecResult<()> {
        use super::config::Slot;
        let result = if !self.units.is_empty() || matches!(self.sequence, Sequence::AfterEob) {
            Err(VvcCodecError::picture("expected an access unit boundary"))
        } else {
            nals.into_iter().try_for_each(|nal| {
                if nal.must_discard() || nal.header().nal_unit_type == VvcNaluType::SuffixApsNut {
                    return Err(VvcCodecError::picture("invalid external parameter set"));
                }
                if self.sets.contains(Slot::of(nal)?) {
                    return Err(VvcCodecError::picture("parameter slot already occupied"));
                }
                self.sets.insert(nal)
            })
        };
        if result.is_ok() {
            self.sets.next_picture();
        } else {
            self.reset();
        }
        result
    }

    /// Seed from an out-of-band configuration or a previously committed AU.
    pub fn with_config(config: VvcConfig) -> Self {
        Self {
            hrd: BitstreamHrd::from_config(&config),
            sets: ParameterSets::from_config(config),
            ..Self::default()
        }
    }

    /// Apply an external §8.1.1 selection at the next CVS boundary. This
    /// validates a selected stream. It does not discard unselected pictures.
    pub fn with_operating_point(mut self, point: VvcOperatingPoint) -> Self {
        self.operating.external = ExternalSelection::Exact(point);
        self
    }

    /// Bind independently declared stream limits (§8.1.1). Missing fields
    /// retain the normal OPI / VPS derivation. An OPI may further narrow
    /// the temporal range, but cannot contradict either declaration.
    pub fn with_operating_limits(
        mut self,
        ols_index: Option<u16>,
        highest_tid: Option<u8>,
    ) -> VvcCodecResult<Self> {
        self.operating.external = ExternalSelection::declared(ols_index, highest_tid)?;
        Ok(self)
    }

    /// Discard the incomplete picture, all cached sets and prior sequence state.
    /// Keep the caller's external operating point, if any.
    pub fn reset(&mut self) {
        let external = self.operating.external;
        *self = Self::default();
        self.operating.external = external;
    }

    /// Push a complete NAL. A new picture boundary releases the preceding AU.
    /// Discarded NALs and their tags stay outside the logical picture.
    /// The original stream format is unknown. Use [Self::push_input] for
    /// complete inputs with an explicit Type II byte count.
    pub fn push(&mut self, nal: VvcNalUnit, source: T) -> VvcCodecResult<Option<VvcAccessUnit<T>>> {
        self.push_tracked(nal, source, |_| {})
    }

    /// As [Self::push], reporting the earlier buffered NAL responsible
    /// for a failed commit when the incoming NAL proves the AU boundary.
    pub fn push_tracked(
        &mut self,
        nal: VvcNalUnit,
        source: T,
        at: impl FnOnce(&T),
    ) -> VvcCodecResult<Option<VvcAccessUnit<T>>> {
        self.push_record(nal, input::Record::Unknown, source, at)
    }

    /// Release a preceding AU as soon as the next NAL proves its boundary,
    /// without consuming the new NAL. A streaming consumer can commit this
    /// valid prefix even if the following `push` fails on the new picture.
    /// Callers handling atomic samples can use `push` alone.
    pub fn finish_before(&mut self, next: &VvcNalUnit) -> VvcCodecResult<Option<VvcAccessUnit<T>>> {
        self.finish_before_tracked(next, |_| {}, Err, |_| {})
    }

    /// As [Self::finish_before], with the source callbacks described in
    /// [Self::finish_tracked]. The delimiter is never the deferred source.
    pub fn finish_before_tracked(
        &mut self,
        next: &VvcNalUnit,
        at: impl FnOnce(&T),
        previous: impl FnOnce(VvcCodecError) -> VvcCodecResult<()>,
        terminal: impl FnOnce(Option<&T>),
    ) -> VvcCodecResult<Option<VvcAccessUnit<T>>> {
        let kind = next.header().nal_unit_type;
        let boundary = !next.must_discard()
            && self.picture.as_ref().is_some_and(|pic| {
                kind.is_au_prefix(pic.complete())
                    || (kind.is_vcl() && next.picture_header().is_some())
            });
        if boundary {
            self.flush(input::Boundary::NextNal, at, previous, terminal)
                .inspect_err(|_| self.reset())
        } else {
            Ok(None)
        }
    }

    /// Finish the bitstream, including inherited OPI restrictions that
    /// could still have been replaced by a late OPI in the last CVS.
    pub fn finish(&mut self) -> VvcCodecResult<Option<VvcAccessUnit<T>>> {
        self.finish_tracked(|_| {}, Err, |_| {})
    }

    /// `at` identifies the exact buffered SPS if the CVS boundary confirms
    /// a redefinition. Its source is independent of any pending OPI error.
    /// `previous` can report an earlier CVS conflict and accept a new
    /// CVS as in [Self::finish_access_unit_tracked]. Only a final OPI
    /// conflict in the current CVS calls `terminal`, then returns the
    /// error. It receives the buffered AU's first VCL source, if any.
    /// Prefer the first source already retained for a pending conflict.
    pub fn finish_tracked(
        &mut self,
        at: impl FnOnce(&T),
        previous: impl FnOnce(VvcCodecError) -> VvcCodecResult<()>,
        terminal: impl FnOnce(Option<&T>),
    ) -> VvcCodecResult<Option<VvcAccessUnit<T>>> {
        self.flush(input::Boundary::End, at, previous, terminal)
            .inspect_err(|_| self.reset())
    }

    /// Flush a trusted external AU boundary. A PES, RTP marker or container
    /// sample does not in itself terminate the current coded video sequence.
    pub fn finish_access_unit(&mut self) -> VvcCodecResult<Option<VvcAccessUnit<T>>> {
        self.finish_access_unit_tracked(|_| {}, Err)
    }

    /// A new CVS can confirm an earlier unresolved OPI conflict. A
    /// transport that can report that error against its original source
    /// may return Ok(()) to continue validating the new AU independently.
    /// The inherited OPI itself remains applicable until superseded.
    pub fn finish_access_unit_tracked(
        &mut self,
        at: impl FnOnce(&T),
        previous: impl FnOnce(VvcCodecError) -> VvcCodecResult<()>,
    ) -> VvcCodecResult<Option<VvcAccessUnit<T>>> {
        self.flush(input::Boundary::External, at, previous, |_| {})
            .inspect_err(|_| self.reset())
    }

    /// A transport can retain the source of a provisional conflict until
    /// a late OPI resolves it or the end of the CVS confirms the error.
    pub fn has_pending_opi_conflict(&self) -> bool {
        self.operating.finish_cvs().is_err()
    }

    fn flush(
        &mut self,
        boundary: input::Boundary,
        at: impl FnOnce(&T),
        previous: impl FnOnce(VvcCodecError) -> VvcCodecResult<()>,
        terminal: impl FnOnce(Option<&T>),
    ) -> VvcCodecResult<Option<VvcAccessUnit<T>>> {
        let end_of_input = boundary == input::Boundary::End;
        if self.units.is_empty() {
            // A trusted boundary may close a run of discarded inputs.
            let _ = self.coverage.finish(0, boundary);
            if end_of_input {
                self.operating
                    .finish_cvs()
                    .inspect_err(|_| terminal(None))?;
            }
            return Ok(None);
        }
        let mut picture = self.take_picture()?;
        if let Err((index, error)) = self.sei.check_neural_output(&picture) {
            at(&self.units[index].1);
            return Err(error);
        }
        let kind = picture.header.nal_unit_type;
        let start = matches!(self.sequence, Sequence::Start | Sequence::AfterEos)
            || (!picture.mixed() && kind.is_idr());
        let refresh = !picture.mixed() && (kind.is_irap() || kind == VvcNaluType::GdrNut);
        let operating_point = self.operating.select(
            &picture.config,
            &self.units,
            start,
            refresh,
            picture.picture_header().ph_recovery_poc_cnt,
            previous,
        )?;
        let mut timing = TimingIndex::default();
        let mut targets = PictureTargets::default();
        if !self.layered {
            let layer = super::layers::bit(picture.header.nuh_layer_id);
            let ols = picture.config.operating_points().timing_ols();
            self.dci.begin_au(
                start.then_some(layer),
                ols,
                picture.config.inferred_picture_limit(),
            );
            self.dci.bind_ptl(
                self.sets.profile_updates,
                picture.config.vps(),
                picture.config.sequence().prefix.sps_seq_parameter_set_id,
            );
            let immediate = super::layers::immediate_refresh(
                kind,
                picture.mixed(),
                picture.picture_header().ph_recovery_poc_cnt,
            );
            let mut next_slice = 0;
            let count = picture
                .config
                .sequence()
                .subpictures
                .as_ref()
                .map_or(1, |layout| layout.regions.len() as u16);
            // §7.4.6.1 makes signalled timing common to the bitstream.

            // A selected OLS may have dropped the SEI carrier layer.
            let projected = matches!(self.operating.external, ExternalSelection::Exact(_))
                && picture.config.vps().is_some();
            let mut contents = self
                .nesting
                .begin(
                    start,
                    layer,
                    [(
                        picture.header.nuh_layer_id,
                        count,
                        // An isolated P/B with external parameter sets
                        // supplies no evidence of a CLVS boundary.
                        start && refresh,
                        immediate,
                    )],
                    self.hrd.common_picture_timing(),
                    picture.config.operating_points().timing_ols(),
                )
                .with_buffering(
                    &mut self.buffering,
                    start,
                    BpLimits::sequence(picture.config.sequence()),
                )
                .with_pictures(
                    BpPictures::single(&picture),
                    Some(operating_point),
                    projected,
                )
                .with_max_ctbs(pic_size_in_ctbs(
                    &picture.config.sequence().prefix,
                    &picture.config.picture().prefix,
                ));
            let delayed_gdr = picture
                .picture_header()
                .ph_recovery_poc_cnt
                .is_some_and(|n| n > 0);
            let external_htid = matches!(
                self.operating.external,
                ExternalSelection::Exact(_)
                    | ExternalSelection::Declared {
                        highest_tid: Some(_),
                        ..
                    }
            );
            let mut field = None;
            for (index, (nal, tag)) in self.units.iter().enumerate() {
                if nal.must_discard() {
                    continue;
                }
                let vcl =
                    match picture.check_profile(&mut self.dci, nal, &mut next_slice, immediate) {
                        Ok(slice) => slice.is_some(),
                        Err(error) => {
                            at(tag);
                            return Err(error);
                        }
                    };
                if vcl {
                    if next_slice == 1
                        && let Err(error) = picture
                            .config
                            .check_selected_level(operating_point.highest_tid(), external_htid)
                    {
                        at(tag);
                        return Err(error);
                    }
                    contents.observe_vcl(nal.header(), delayed_gdr);
                } else {
                    match contents.observe_fields(nal, (index, index), |_, info| {
                        field.get_or_insert((index, info));
                    }) {
                        Ok(context) => timing.push(index, context),
                        Err(error) => {
                            at(tag);
                            return Err(error);
                        }
                    }
                }
            }
            if let Err((index, error)) = contents.check_signed_content(
                &self.units,
                start,
                refresh,
                picture.config.vps(),
                Some(picture.config.sequence().prefix.sps_max_sublayers_minus1),
                matches!(self.operating.external, ExternalSelection::Exact(_)),
            ) {
                at(&self.units[index].1);
                return Err(error);
            }
            self.nesting = match contents.finish(&self.units) {
                Ok(mut checked) => {
                    if let Err((i, error)) = checked
                        .targets
                        .check_omni_single(&picture.config, &self.units)
                        .and_then(|()| checked.targets.check_optimization(&picture))
                        .and_then(|()| checked.packed.check_single(&picture.config))
                    {
                        at(&self.units[i].1);
                        return Err(error);
                    }
                    if let Err((i, error)) = checked.regions.check_single(&picture.config) {
                        at(&self.units[i].1);
                        return Err(error);
                    }
                    // §C.1 step 5. Only a whole-OLS BP can start a test.
                    // A later BP is also eligible for an independent byte
                    // check. It does not restart any running HRD clock.
                    let htid = operating_point.highest_tid();
                    let mut crossing = None;
                    let initial = match checked.targets.hrd.bind_level(
                        &picture.config,
                        htid,
                        external_htid,
                        &self.units,
                        &mut crossing,
                    ) {
                        Ok(initial) => initial,
                        Err(error) => {
                            if let Some(i) = crossing {
                                at(&self.units[i].1);
                            }
                            return Err(error);
                        }
                    };
                    if picture.header.temporal_id() == htid
                        && let Some((rate, delay)) = initial
                    {
                        if matches!(self.sequence, Sequence::Start)
                            && refresh
                            && let Some((slice, reason)) = rate.initial_partition_issue(
                                delay,
                                picture.config.picture().tile_count(),
                                picture.slices.len(),
                            )
                        {
                            let (_, tag) = self
                                .units
                                .iter()
                                .filter(|(n, _)| {
                                    !n.must_discard() && n.header().nal_unit_type.is_vcl()
                                })
                                .nth(slice)
                                .expect("bound VCL in picture");
                            at(tag);
                            return Err(VvcCodecError::picture(reason));
                        }
                        if let Some(i) = rate.initial_bytes(delay).excess(&self.units) {
                            at(&self.units[i].1);
                            return Err(VvcCodecError::picture(
                                "VVC AU exceeds the initial HRD byte limit",
                            ));
                        }
                    }
                    targets = checked.targets;
                    if let Err((i, error)) = checked.drap.bind(&mut picture) {
                        at(&self.units[i].1);
                        return Err(error);
                    }
                    checked.nesting
                }
                Err((tag, error)) => {
                    at(tag);
                    return Err(error);
                }
            };
            if let Err((i, error)) = self.inclusion.coded(
                &mut targets,
                0,
                CodedPicture {
                    picture: &picture,
                    units: &self.units,
                },
            ) {
                at(&self.units[i].1);
                return Err(error);
            }
            picture.field = field;
            if let Err((i, error)) = self.declarations.check(
                &self.units,
                start,
                layer,
                picture.config.vps().filter(|_| projected),
                ActivePictures::Single(&picture.config),
            ) {
                at(&self.units[i].1);
                return Err(error);
            }
            if let Err((i, error)) = self.bind_crei(&mut picture, self.declarations.crei_active()) {
                at(&self.units[i].1);
                return Err(error);
            }
        }
        if start {
            self.sps_in_cvs = 0;
        }
        self.sets
            .profile_updates
            .check_sps(&mut self.sps_in_cvs, &self.units, at)?;
        if end_of_input
            || self.units.last().is_some_and(|(n, _)| {
                matches!(
                    n.header().nal_unit_type,
                    VvcNaluType::EosNut | VvcNaluType::EobNut
                )
            })
        {
            self.operating.finish_cvs().inspect_err(|_| {
                let vcl = self
                    .units
                    .iter()
                    .find(|(n, _)| n.header().nal_unit_type.is_vcl());
                terminal(vcl.map(|(_, source)| source));
            })?;
        }
        let type_ii_bytes = self.coverage.finish(self.bytes, boundary);
        let units = self.commit_picture(&picture);
        let position = VvcAssemblyPosition(Arc::new(()));
        let depth = self.nesting.depth.clone();
        if matches!(self.sequence, Sequence::AfterEos | Sequence::AfterEob) {
            self.nesting.depth = DepthBindings::default();
        }
        Ok(Some(VvcAccessUnit {
            type_ii_bytes,
            sdi: self.declarations.sdi.clone(),
            targets,
            depth,
            timing,
            units,
            picture,
            operating_point,
            previous: self.last.replace(position.clone()),
            position,
        }))
    }

    fn take_picture(&mut self) -> VvcCodecResult<Picture> {
        let picture = self
            .picture
            .take()
            .ok_or_else(|| VvcCodecError::picture("access unit has no coded picture"))?;
        if !picture.complete() {
            return Err(VvcCodecError::picture(
                "missing slice or tile at end of picture",
            ));
        }
        if picture.mixed()
            && picture
                .slices
                .iter()
                .all(|s| s.nal_unit_type == picture.header.nal_unit_type)
        {
            return Err(VvcCodecError::picture(
                "mixed picture contains only one VCL NAL type",
            ));
        }
        Ok(picture)
    }

    // D.10.2. Only the PU reader has both the full PH and the actual PPS.
    // A header-only physical splitter cannot infer the tool flags.
    fn bind_crei(&self, picture: &mut Picture, active: bool) -> Result<(), (usize, VvcCodecError)> {
        picture.constrained_rasl = active && VvcSliceHeader::rasl_picture(&picture.slices);
        if !picture.constrained_rasl {
            return Ok(());
        }
        let cfg = &picture.config;
        let ph = picture.picture_header();
        let (reason, set) = if !ph.dmvr_disabled(cfg.sequence()) {
            (
                "DMVR enabled for a constrained RASL picture",
                ph.ph_dmvr_disabled_flag.is_none().then(|| cfg.sps()),
            )
        } else if cfg.picture().pps_ref_wraparound_enabled_flag {
            (
                "wraparound enabled for a constrained RASL picture",
                Some(cfg.pps()),
            )
        } else {
            return Ok(());
        };
        // An inherited parameter is selected by the separate or embedded PH.
        let index = set
            .and_then(|p| self.units.iter().rposition(|(n, _)| n == p))
            .or(self.standalone)
            .or_else(|| {
                self.units
                    .iter()
                    .position(|(n, _)| n.header().nal_unit_type.is_vcl())
            })
            .expect("a complete picture has a PH");
        Err((index, VvcCodecError::picture(reason)))
    }

    fn commit_picture(&mut self, picture: &Picture) -> Vec<(VvcNalUnit, T)> {
        let units = std::mem::take(&mut self.units);
        self.sequence = match units.last().map(|(n, _)| n.header().nal_unit_type) {
            Some(VvcNaluType::EobNut) => Sequence::AfterEob,
            // EOS may target another layer in a multi-layer PU. Its
            // assembler applies it to the indicated layer separately.
            Some(VvcNaluType::EosNut) if !self.layered => Sequence::AfterEos,
            _ => Sequence::Active {
                config: picture.config.clone(),
                embedded: self.standalone.is_none(),
            },
        };
        self.bytes = 0;
        self.sei = PuSei::default();
        self.standalone = None;
        self.sets.next_picture();
        units
    }

    fn push_inner(
        &mut self,
        nal: VvcNalUnit,
        source: T,
        at: impl FnOnce(&T),
    ) -> VvcCodecResult<Option<VvcAccessUnit<T>>> {
        use VvcNaluType::*;
        let header = nal.header();
        let kind = header.nal_unit_type;
        // Remove future syntax before checking ordering. A discarded AUD,
        // parameter set, or VCL cannot delimit or mutate the active picture.
        if nal.must_discard() {
            return Ok(None);
        }
        let ready = self.finish_before_tracked(&nal, at, Err, |_| {})?;
        let last = self.units.last().map(|(n, _)| n.header().nal_unit_type);
        if matches!(self.sequence, Sequence::AfterEob) || last == Some(EobNut) {
            return Err(VvcCodecError::picture("NAL after end of bitstream"));
        }
        check_pu_order(last, kind)?;
        self.bytes += nal.encoded_len();
        check_au_size(self.units.len() + 1, self.bytes)?;
        if self.standalone.is_some() {
            check_after_ph(kind)?;
        }
        match kind {
            PhNut => {
                if self.standalone.replace(self.units.len()).is_some() {
                    return Err(VvcCodecError::picture("duplicate PH"));
                }
            }
            PrefixSeiNut => {
                if let Some(pic) = &self.picture {
                    self.validate_non_vcl(&nal, pic.header)?;
                }
            }
            _ if kind.requires_preceding_vcl() => {
                let pic = self
                    .picture
                    .as_ref()
                    .ok_or_else(|| VvcCodecError::picture("suffix before first slice"))?;
                self.validate_non_vcl(&nal, pic.header)?;
                if kind == SuffixApsNut && !pic.complete() {
                    return Err(VvcCodecError::picture("suffix APS before last slice"));
                }
            }
            _ if kind.is_vcl() => self.append_slice(&nal)?,
            _ => (),
        }
        if kind.is_parameter_set() {
            self.sets.insert_signalled(&nal, &mut self.hrd)?;
        }
        self.units.push((nal, source));
        if !self.layered && matches!(kind, PrefixSeiNut | SuffixSeiNut) {
            self.sei.observe(&self.units, self.units.len() - 1)?;
        }
        Ok(ready)
    }

    fn validate_non_vcl(&self, nal: &VvcNalUnit, slice: VvcNaluHeader) -> VvcCodecResult<()> {
        if self.layered {
            // The projected splitter already checked every PU in this AU.
            return Ok(());
        }
        check_non_vcl_header(nal, slice.nuh_layer_id, slice.temporal_id())?;
        let h = nal.header();
        if h.nuh_layer_id != slice.nuh_layer_id
            && !h.nal_unit_type.is_unspecified()
            && !nal.unconstrained_layer()
        {
            return Err(VvcCodecError::unsupported(
                "multiple layers in an access unit",
            ));
        }
        Ok(())
    }

    fn append_slice(&mut self, nal: &VvcNalUnit) -> VvcCodecResult<()> {
        let h = nal.header();
        let kind = h.nal_unit_type;
        let standalone = self.standalone.map(|i| &self.units[i].0);
        let (config, ph) = if let Some(pic) = &self.picture {
            if pic.header.nuh_layer_id != h.nuh_layer_id
                || pic.header.temporal_id() != h.temporal_id()
                || (!pic.mixed() && pic.header.nal_unit_type != kind)
                || pic.complete()
                || standalone.is_none()
            {
                return Err(VvcCodecError::picture("unexpected continuation slice"));
            }
            pic.config.validate_picture_nal(h)?;
            (pic.config.clone(), None)
        } else {
            if standalone.is_some() && nal.picture_header().is_some() {
                return Err(VvcCodecError::picture(
                    "separate and embedded PH in same picture",
                ));
            }
            let prefix = standalone
                .unwrap_or(nal)
                .picture_header()
                .ok_or_else(|| VvcCodecError::picture("first slice has no PH"))?;
            let config = self.sets.activate_for(
                prefix.ph_pic_parameter_set_id,
                self.layered.then_some(h.nuh_layer_id),
            )?;
            self.hrd.include(config.hrd_signal())?;
            let mixed = config.picture().prefix.pps_mixed_nalu_types_in_pic_flag;
            config.validate_picture_nal(h)?;
            if !self.layered {
                check_aud(
                    aud_unit(&self.units).map(|(a, _)| a),
                    config.vps(),
                    !mixed && (kind.is_irap() || kind == VvcNaluType::GdrNut),
                )?;
            }
            for (n, _) in &self.units {
                self.validate_non_vcl(n, h)?;
            }
            // §8.1.1: without an external override, CRA and GDR start
            // a CLVS only at the start of the layer or following EOS.
            match &self.sequence {
                Sequence::AfterEos if mixed || (!kind.is_irap() && kind != VvcNaluType::GdrNut) => {
                    return Err(VvcCodecError::picture("non-refresh picture after EOS"));
                }
                Sequence::Active {
                    config: previous,
                    embedded,
                } if (mixed || !kind.is_idr())
                    && (*embedded != standalone.is_none()
                        || previous.sps() != config.sps()
                        || !same_vps_content(previous.vps(), config.vps())) =>
                {
                    return Err(VvcCodecError::picture(
                        "PH placement or sequence parameters changed mid-sequence",
                    ));
                }
                _ => (),
            }
            let ph = standalone
                .map(|n| {
                    VvcPictureHeader::decode_wire_with(
                        &mut ByteReader::from_bytes(n.payload().clone()),
                        &config,
                    )
                })
                .transpose()?;
            (config, ph)
        };
        let slice = VvcSliceHeader::decode_wire_with(
            &mut ByteReader::from_bytes(nal.payload().clone()),
            VvcSliceContext {
                config: &config,
                kind,
                temporal_id: h.temporal_id(),
                picture_header: ph
                    .as_ref()
                    .or_else(|| self.picture.as_ref()?.standalone.as_deref()),
            },
        )?;
        if let Some((a, _)) = aud_unit(&self.units) {
            check_aud_slice(a, &slice)?;
        }
        let picture = self.picture.get_or_insert_with(|| Picture {
            config,
            header: h,
            constrained_rasl: false,
            field: None,
            raps: Vec::new(),
            standalone: ph.map(Box::new),
            slices: Vec::new(),
            next_address: 0,
        });
        picture.append(slice)
    }
}
