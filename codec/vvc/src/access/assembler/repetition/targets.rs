//! Local bindings for picture metadata, including display-order updates.
//! A record is always relative to the target picture's entire AU.
use super::{MaskInput, OptimizationInput, SdiBinding, Source, bit};
use crate::{VvcLayerId, VvcNalUnit, VvcSyntax, access::VvcConfig};
use codec_h26x::{
    SeiPayload, VvcAiUsageSummary, VvcAlphaSignal, VvcAlternativeTransfer, VvcAnnotatedRegionsRef,
    VvcDisplayOrientation, VvcDisplayUpdate, VvcEncoderOptimizationInfo, VvcFilmGrainSignal,
    VvcImageFormatSummary, VvcModalityInfo, VvcSampleAspectRatio, VvcSeiMessages, VvcSeiPayload,
    VvcShutterInterval, VvcSourcePictureTiming,
};

/// A missing update differs from a present one of uncertain scope.
type Local<S> = Option<(usize, u32, Option<S>)>;

#[derive(Clone, Copy, Default)]
pub(crate) struct OmniInput<'a> {
    // Even if no message is local, the target grid can change.
    pub grid: Option<super::OmniGrid>,
    pub erp: Local<&'a VvcSeiPayload>,
    pub cubemap: Local<&'a VvcSeiPayload>,
    pub rotation: Local<&'a VvcSeiPayload>,
    pub regions: Local<&'a VvcSeiPayload>,
    pub viewport: Local<&'a VvcSeiPayload>,
}

#[derive(Clone, Copy, Default)]
pub(crate) struct OutputSignals<'a> {
    pub hrd: Option<&'a crate::access::OutputTime>,
    pub transforms: Option<&'a super::TransformGroup>,
    pub text: Option<&'a super::TextGroup>,
    pub neural: Option<super::neural::NeuralInput<'a>>,
    pub face: super::face::Input<'a>,
    pub omni: OmniInput<'a>,
    pub packed_regions: Option<super::PackedInput<'a>>,
    pub packed_list: Option<super::PackedList>,
    pub packed_grid: Option<super::PackedGrid>,
    pub packing: Local<codec_h26x::VvcFramePacking>,
    pub source_timing: Local<VvcDisplayUpdate<VvcSourcePictureTiming>>,
    pub source_timing_excluded: bool,
    pub volume_status: crate::access::VvcColourVolumeStatus,
    pub volume: Local<VvcDisplayUpdate<codec_h26x::VvcContentColourVolume>>,
    pub alpha_primaries: u64,
    pub alpha_conflicts: u8,
    pub alpha: Local<VvcAlphaSignal>,
    pub grain: Local<VvcFilmGrainSignal>,
    pub modality: Local<VvcDisplayUpdate<VvcModalityInfo>>,
    pub image_format: Local<VvcDisplayUpdate<VvcImageFormatSummary>>,
    pub ai_usage: Local<VvcDisplayUpdate<VvcAiUsageSummary>>,
    pub partial_modality_persistent: bool,
    pub partial_image_format_persistent: bool,
    pub partial_ai_usage_persistent: bool,
    pub orientation: Local<VvcDisplayUpdate<VvcDisplayOrientation>>,
    pub phase: Local<codec_h26x::VvcPhaseIndication>,
    pub optimization: Option<OptimizationInput>,
    pub aspect_ratio: Local<VvcDisplayUpdate<VvcSampleAspectRatio>>,
    pub masks: MaskInput<'a>,
    pub regions: Local<VvcAnnotatedRegionsRef<'a>>,
    pub cropped_grid: (u32, u32),
}

impl OutputSignals<'_> {
    /// D.12.12 and D.12.14 use cropped luma dimensions. The annotated
    /// regions grid above may be subsampled.
    pub(crate) fn cropped_luma(&self) -> Option<(u32, u32)> {
        self.omni.grid.map(|g| g.size)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::access) struct PictureTargets {
    pub(super) text: super::text::Groups,
    pub(super) transforms: super::transforms::Groups,
    pub(super) processing: super::processing::Updates,
    pub(super) signed: super::signed::Updates,
    pub(super) face: super::face::Updates,
    pub(super) neural: super::neural::Updates,
    pub(super) omni: Option<Box<super::omni::OmniTargets>>,
    pub(super) inclusion: Targets<codec_h26x::VvcParameterSetsInclusion>,
    pub(super) self_contained: u64,
    pub(in crate::access) lighting: super::lighting::Lighting,
    pub(in crate::access) packing: Targets<codec_h26x::VvcFramePacking>,
    pub(in crate::access) source_timing: Targets<VvcDisplayUpdate<VvcSourcePictureTiming>>,
    pub(in crate::access) output_periods: Option<u16>,
    pub(in crate::access) hrd: crate::access::timing::removal::Signal,
    ffi_present: u64,
    ffi_unique: u64,
    pub(in crate::access) volume: Targets<VvcDisplayUpdate<codec_h26x::VvcContentColourVolume>>,
    pub(in crate::access) transfer: Targets,
    pub(in crate::access) preferred: super::transfer::Active<VvcAlternativeTransfer>,
    pub(in crate::access) shutter: Targets,
    pub(in crate::access) exposure: super::transfer::Active<VvcShutterInterval>,
    pub(in crate::access) alpha: Targets<VvcAlphaSignal>,
    pub(in crate::access) grain: Targets<VvcFilmGrainSignal>,
    pub(in crate::access) modality: Targets<VvcDisplayUpdate<VvcModalityInfo>>,
    pub(in crate::access) image_format: Targets<VvcDisplayUpdate<VvcImageFormatSummary>>,
    pub(in crate::access) packed_regions: Targets<(SeiPayload, VvcLayerId)>,
    pub(in crate::access::assembler) packed_lists: Vec<super::PackedList>,
    pub(in crate::access) ai_usage: Targets<VvcDisplayUpdate<VvcAiUsageSummary>>,
    partial_modality_persistent: u64,
    partial_image_format_persistent: u64,
    partial_ai_usage_persistent: u64,
    pub(in crate::access) orientation: Targets<VvcDisplayUpdate<VvcDisplayOrientation>>,
    pub(in crate::access) phase: Targets<codec_h26x::VvcPhaseIndication>,
    pub(in crate::access) optimization: Targets<VvcDisplayUpdate<VvcEncoderOptimizationInfo>>,
    pub(super) source_pictures: u64,
    pub(super) partial_persistent: u64,
    pub(in crate::access) aspect_ratio: Targets<VvcDisplayUpdate<VvcSampleAspectRatio>>,
    pub(in crate::access) masks: Targets,
    pub(in crate::access) regions: Targets,
}

impl Default for PictureTargets {
    fn default() -> Self {
        Self::new(0)
    }
}

impl PictureTargets {
    pub(in crate::access) fn packed_list(&self, layer: VvcLayerId) -> Option<super::PackedList> {
        self.packed_lists
            .iter()
            .find(|list| list.carrier == layer)
            .copied()
    }

    pub(super) fn new(present: u64) -> Self {
        Self {
            text: super::text::Groups::default(),
            transforms: super::transforms::Groups::default(),
            processing: super::processing::Updates::default(),
            signed: super::signed::Updates::default(),
            face: super::face::Updates::default(),
            neural: super::neural::Updates::default(),
            omni: None,
            inclusion: Targets::new(present),
            self_contained: 0,
            lighting: super::lighting::Lighting::new(present),
            packing: Targets::new(present),
            source_timing: Targets::new(present),
            output_periods: None,
            hrd: Default::default(),
            ffi_present: 0,
            ffi_unique: 0,
            volume: Targets::new(present),
            transfer: Targets::new(present),
            preferred: super::transfer::Active::default(),
            shutter: Targets::new(present),
            exposure: super::transfer::Active::default(),
            alpha: Targets::new(present),
            grain: Targets::new(present),
            modality: Targets::new(present),
            image_format: Targets::new(present),
            ai_usage: Targets::new(present),
            packed_regions: Targets::new(present),
            packed_lists: Vec::new(),
            partial_modality_persistent: 0,
            partial_image_format_persistent: 0,
            partial_ai_usage_persistent: 0,
            orientation: Targets::new(present),
            phase: Targets::new(present),
            optimization: Targets::new(present),
            source_pictures: 0,
            partial_persistent: 0,
            aspect_ratio: Targets::new(present),
            masks: Targets::new(present),
            regions: Targets::new(present),
        }
    }

    // H.274 §8.32.2. A complete non-duplicate FFI proves applicability
    // even if an equivalent subpicture declaration came first. No FFI
    // imposes no extra restriction. Selection is per target, not carrier.
    pub(super) fn frame_field(&mut self, layers: u64, whole: u64, duplicate: bool) {
        self.ffi_present |= layers;
        if !duplicate {
            self.ffi_unique |= whole;
        }
    }

    pub(in crate::access) fn retained_heap_bytes(&self) -> usize {
        self.hrd.retained_heap_bytes()
            + self.lighting.heap_bytes()
            + self.inclusion.retained_heap_bytes()
            + self.text.heap_bytes()
            + self.transforms.heap_bytes()
            + self.processing.heap_bytes()
            + self.signed.heap_bytes()
            + self.face.heap_bytes()
            + self.neural.heap_bytes()
            + self.omni.as_ref().map_or(0, |signals| signals.heap_bytes())
            + self.packing.retained_heap_bytes()
            + self.source_timing.retained_heap_bytes()
            + self.volume.retained_heap_bytes()
            + self.transfer.retained_heap_bytes()
            + self.preferred.heap_bytes()
            + self.shutter.retained_heap_bytes()
            + self.exposure.heap_bytes()
            + self.alpha.retained_heap_bytes()
            + self.grain.retained_heap_bytes()
            + self.modality.retained_heap_bytes()
            + self.image_format.retained_heap_bytes()
            + self.ai_usage.retained_heap_bytes()
            + self.packed_regions.retained_heap_bytes()
            + self.packed_lists.capacity() * size_of::<super::PackedList>()
            + self.orientation.retained_heap_bytes()
            + self.phase.retained_heap_bytes()
            + self.optimization.retained_heap_bytes()
            + self.aspect_ratio.retained_heap_bytes()
            + self.masks.retained_heap_bytes()
            + self.regions.retained_heap_bytes()
    }

    pub(in crate::access) fn colour_volume_status(
        &self,
        config: &VvcConfig,
    ) -> crate::access::VvcColourVolumeStatus {
        self.preferred.colour_volume_status(
            config.layer_id(),
            crate::access::VvcColourVolumeStatus::from_vui(config.sequence().vui.as_ref()),
        )
    }

    pub(super) fn add_modality(
        &mut self,
        layers: u64,
        whole: u64,
        source: Source,
        update: VvcDisplayUpdate<VvcModalityInfo>,
    ) {
        if matches!(update, VvcDisplayUpdate::Signalled(info) if info.ignored()) {
            return;
        }
        self.modality.insert_scoped(
            layers,
            whole,
            source,
            update,
            &mut self.partial_modality_persistent,
            |info| info.mi_modality_info_persistence_flag,
        );
    }

    pub(super) fn add_ai_usage(
        &mut self,
        layers: u64,
        whole: u64,
        source: Source,
        update: VvcDisplayUpdate<VvcAiUsageSummary>,
    ) {
        self.ai_usage.insert_scoped(
            layers,
            whole,
            source,
            update,
            &mut self.partial_ai_usage_persistent,
            |info| info.persistent,
        );
    }

    pub(super) fn add_image_format(
        &mut self,
        layers: u64,
        whole: u64,
        source: Source,
        update: VvcDisplayUpdate<VvcImageFormatSummary>,
    ) {
        // §8.40.2 ignores individual reserved items. The containing
        // message still replaces the previous image metadata group.
        self.image_format.insert_scoped(
            layers,
            whole,
            source,
            update,
            &mut self.partial_image_format_persistent,
            |info| info.persistent,
        );
    }

    pub(super) fn add_optimization(
        &mut self,
        layers: u64,
        whole: u64,
        carrier: VvcLayerId,
        source: Source,
        update: VvcDisplayUpdate<VvcEncoderOptimizationInfo>,
    ) {
        let mut prefer = 0;
        if let VvcDisplayUpdate::Signalled(info) = update {
            if info.effective_type().is_none() {
                return;
            }
            if info.eoi_persistence_flag {
                prefer = self.optimization.first_persistent_partial(
                    layers,
                    whole,
                    &mut self.partial_persistent,
                );
            }
            // §8.31.2. Only the carrier's own PU is identified as a
            // source picture. A matching declaration nested in an earlier
            // layer can cover this PU without providing that evidence.
            let own = whole & self.optimization.layers & bit(carrier);
            if info.eoi_src_pic_flag == Some(true) && own & !self.source_pictures != 0 {
                prefer |= own;
                self.source_pictures |= own;
            }
        }
        self.optimization
            .insert_preferred(layers, whole, source, update, prefer);
    }

    fn packed_input<'a, T>(
        &self,
        layer: VvcLayerId,
        units: &'a [(VvcNalUnit, T)],
    ) -> Option<super::PackedInput<'a>> {
        let (source, (header, carrier)) = self.packed_regions.record(layer)?;
        let VvcSyntax::Sei(messages) = units[source.kept].0.syntax() else {
            return None;
        };
        Some(super::PackedInput {
            nal: source.kept,
            offset: source.offset,
            carrier,
            whole: self.packed_regions.whole & bit(layer) != 0,
            update: messages.packed_regions_at(header, source.offset)?,
        })
    }

    pub(in crate::access::assembler) fn signals<'a, T>(
        &'a self,
        picture: &super::super::Picture,
        units: &'a [(VvcNalUnit, T)],
        sdi: &'a SdiBinding,
        highest_tid: u8,
    ) -> OutputSignals<'a> {
        let config = &picture.config;
        let layer = config.layer_id();
        let mut omni = OmniInput {
            grid: Some(super::OmniGrid::from(config)),
            ..Default::default()
        };
        if let Some(t) = &self.omni {
            let at = |s: &Targets| s.signal(layer, units, |m, h, o| m.omnidirectional_at(h, o)?.1);
            omni.erp = at(&t.erp);
            omni.cubemap = at(&t.cubemap);
            omni.rotation = at(&t.rotation);
            omni.regions = at(&t.regions);
            omni.viewport = at(&t.viewport);
        }
        OutputSignals {
            hrd: None,
            transforms: self.transforms.get(layer),
            packed_regions: self.packed_input(layer, units),
            packed_list: self.packed_list(layer),
            packed_grid: Some(super::PackedGrid::from(config)),
            text: self.text.get(layer),
            neural: self.neural_input(layer),
            face: self.face_input(
                layer,
                highest_tid < config.sequence().prefix.sps_max_sublayers_minus1,
            ),
            omni,
            packing: self.packing.local(layer),
            source_timing: self.source_timing.local(layer),
            source_timing_excluded: self.ffi_present & !self.ffi_unique & bit(layer) != 0,
            volume_status: self.colour_volume_status(config),
            volume: self.volume.local(layer),
            // Only a layered OLS can establish the primary CLVS boundaries.
            alpha_primaries: 0,
            alpha_conflicts: sdi.alpha_conflicts(layer),
            alpha: self.alpha.local(layer),
            grain: self.grain.local(layer),
            modality: self.modality.local(layer),
            image_format: self.image_format.local(layer),
            ai_usage: self.ai_usage.local(layer),
            partial_modality_persistent: self.partial_modality_persistent & bit(layer) != 0,
            partial_image_format_persistent: self.partial_image_format_persistent & bit(layer) != 0,
            partial_ai_usage_persistent: self.partial_ai_usage_persistent & bit(layer) != 0,
            orientation: self.orientation.local(layer),
            phase: self.phase.local(layer),
            optimization: Some(self.optimization_input(picture)),
            aspect_ratio: self.aspect_ratio.local(layer),
            masks: MaskInput {
                layers: self.masks.layers,
                geometry: None,
                sdi: sdi.value.as_ref(),
                known_absent: sdi.known_absent,
                signal: self
                    .masks
                    .signal(layer, units, VvcSeiMessages::object_mask_at),
            },
            regions: self
                .regions
                .signal(layer, units, VvcSeiMessages::annotated_regions_at),
            cropped_grid: super::regions::cropped_grid(config),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(in crate::access) struct Targets<S = SeiPayload> {
    pub(super) layers: u64,
    seen: u64,
    pub(super) whole: u64,
    records: Vec<(u64, Source, S)>,
}

impl<S: Copy> Targets<VvcDisplayUpdate<S>> {
    fn insert_scoped(
        &mut self,
        layers: u64,
        whole: u64,
        source: Source,
        update: VvcDisplayUpdate<S>,
        partial_persistent: &mut u64,
        persistent: impl FnOnce(S) -> bool,
    ) {
        let prefer = match update {
            VvcDisplayUpdate::Signalled(info) if persistent(info) => {
                self.first_persistent_partial(layers, whole, partial_persistent)
            }
            _ => 0,
        };
        self.insert_preferred(layers, whole, source, update, prefer);
    }
}

impl<S: Copy> Targets<S> {
    pub(super) fn new(layers: u64) -> Self {
        Self {
            layers,
            seen: 0,
            whole: 0,
            records: Vec::new(),
        }
    }

    pub(super) fn insert(&mut self, layers: u64, whole: u64, source: Source, value: S) {
        self.insert_preferred(layers, whole, source, value, 0);
    }

    // Distinct subpictures can carry different updates. Prefer the first
    // persistent one as the source of uncertainty on subsequent pictures.
    fn first_persistent_partial(&self, layers: u64, whole: u64, seen: &mut u64) -> u64 {
        let first = layers & self.layers & !whole & !self.whole & !*seen;
        *seen |= first;
        first
    }

    fn insert_preferred(&mut self, layers: u64, whole: u64, source: Source, value: S, prefer: u64) {
        let layers = layers & self.layers;
        let whole = whole & self.layers;
        let fresh = (whole & !self.whole) | (layers & (!self.seen | prefer));
        self.whole |= whole;
        self.seen |= layers;
        // D.2.2 also checks agreement. A first whole-picture declaration
        // supersedes partial coverage. At most two records per VCL layer,
        // plus one for persistent partials and one for an EOI source PU.
        if fresh != 0 {
            self.records.push((fresh, source, value));
        }
    }

    pub(super) fn record(&self, layer: VvcLayerId) -> Option<(Source, S)> {
        let bit = bit(layer);
        self.records
            .iter()
            .rev()
            .find(|r| r.0 & bit != 0)
            .map(|r| (r.1, r.2))
    }

    pub(in crate::access) fn source(
        &self,
        layer: VvcLayerId,
        physical: bool,
    ) -> Option<(usize, u32)> {
        let (source, _) = self.record(layer)?;
        Some(source.location(physical))
    }

    pub(super) fn local(&self, layer: VvcLayerId) -> Local<S> {
        let (source, value) = self.record(layer)?;
        Some((
            source.kept,
            source.offset,
            (self.whole & bit(layer) != 0).then_some(value),
        ))
    }

    pub(super) fn retained_heap_bytes(&self) -> usize {
        self.records.capacity() * size_of::<(u64, Source, S)>()
    }
}

impl Targets {
    pub(in crate::access) fn update(
        &self,
        layer: VvcLayerId,
        physical: bool,
    ) -> Option<(usize, u32)> {
        if self.whole & bit(layer) == 0 {
            return None;
        }
        self.source(layer, physical)
    }

    fn signal<'a, T, V>(
        &self,
        layer: VvcLayerId,
        units: &'a [(VvcNalUnit, T)],
        at: impl FnOnce(&'a VvcSeiMessages, SeiPayload, u32) -> Option<V>,
    ) -> Local<V> {
        let (index, offset, header) = self.local(layer)?;
        let value = match (header, units[index].0.syntax()) {
            (Some(header), VvcSyntax::Sei(messages)) => at(messages, header, offset),
            _ => None,
        };
        Some((index, offset, value))
    }
}
