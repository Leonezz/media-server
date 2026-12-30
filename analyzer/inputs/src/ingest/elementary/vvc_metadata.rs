//! Physical SEI evidence for a VVC picture. An OLS extraction can replace a
//! whole SEI NAL and promote its nested messages, changing all RBSP offsets.

pub(super) mod history;
mod updates;
pub use history::{
    VvcFaceInstance, VvcFaceRelease, VvcMessageReference, VvcNeuralEntry, VvcNeuralRelease,
    VvcTextRelease,
};
pub(super) use updates::Updates;
pub use updates::{
    VvcFaceDeclaration, VvcHashDeclaration, VvcInclusionDeclaration, VvcNeuralDeclaration,
    VvcProcessingDeclaration, VvcSignedDeclaration, VvcTextUpdate,
};

use super::{
    AuxiliaryPlane, FrameAssembly, FrameSyntax, SnapshotVec, SubUnitId, VvcAccessUnit, VvcOrigin,
    VvcOrigins, VvcParameter, VvcPictureId,
};
use codec_h26x::{
    VvcAuxiliaryId, VvcDepthRepresentationInfo, VvcDisplayOrientation, VvcLayerRole,
    VvcSampleAspectRatio, vui::AspectRatioIdc,
};
use codec_vvc::output::{
    VvcAlphaSampleEnd, VvcAlphaSamples, VvcAlphaState, VvcDisplayOutput, VvcDisplayState,
    VvcFilmGrainState, VvcMaskIdentity, VvcMaskOutput, VvcMaskPicture, VvcMaskState,
    VvcOmnidirectionalOutput, VvcRegionSource, VvcRegionsOutput, VvcRegionsState, VvcTrackedObject,
};
use codec_vvc::{
    VvcLayerId,
    access::{VvcLighting, VvcLightingSignal, VvcPhysicalAccessUnit},
};
use std::{
    collections::{BTreeMap, HashMap},
    sync::Arc,
};

/// The original NAL and payload position, excluding the NAL header and
/// emulation-prevention bytes. The latter are mapped by the NAL's wire tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VvcSeiSource {
    pub unit: SubUnitId,
    pub rbsp_byte: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VvcDepth {
    pub source: VvcSeiSource,
    pub value: VvcDepthRepresentationInfo,
}

/// Local SEI declarations in original input coordinates. Picture metadata
/// records the physical AU. The DPB carries the declarations that survived
/// extraction so delayed output and errors point at the selected carrier.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VvcAnnotationSources {
    pub picture_timing: Option<VvcSeiSource>,
    pub mask: Option<VvcSeiSource>,
    pub regions: Option<VvcSeiSource>,
    pub film_grain: Option<VvcSeiSource>,
    pub alpha_channel: Option<VvcSeiSource>,
    pub frame_packing: Option<VvcSeiSource>,
    pub omnidirectional: codec_vvc::access::VvcOmnidirectionalSources<VvcSeiSource>,
    pub orientation: Option<VvcSeiSource>,
    pub aspect_ratio: Option<VvcSeiSource>,
    pub content_colour_volume: Option<VvcSeiSource>,
    pub source_picture_timing: Option<VvcSeiSource>,
    pub phase_indication: Option<VvcSeiSource>,
    pub modality: Option<VvcSeiSource>,
    pub image_format: Option<VvcSeiSource>,
    pub ai_usage: Option<VvcSeiSource>,
    /// Update targeting this layer after interpreting scalable nesting.
    pub packed_regions: Option<VvcSeiSource>,
    /// First PRI carried by this PU, possibly targeting a different layer.
    pub packed_regions_carrier: Option<VvcSeiSource>,
    pub encoder_optimization: Option<VvcSeiSource>,
}

/// An output-order decision and the original input message it depends on.
/// The model parameters remain in the source SEI, even after OLS selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VvcPresentation<S> {
    pub source: Option<VvcSeiSource>,
    pub state: S,
}

/// H.274 §8.15 in output order. Retain each declaration's original
/// carrier even when another projection was updated on this picture.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VvcOmnidirectionalPresentation {
    pub equirectangular_projection:
        Option<VvcPresentation<VvcDisplayState<codec_h26x::VvcEquirectangularProjection>>>,
    pub generalized_cubemap_projection:
        Option<VvcPresentation<VvcDisplayState<Arc<codec_h26x::VvcGeneralizedCubemapProjection>>>>,
    pub sphere_rotation: Option<VvcPresentation<VvcDisplayState<codec_h26x::VvcSphereRotation>>>,
    pub regionwise_packing:
        Option<VvcPresentation<VvcDisplayState<Arc<codec_h26x::VvcRegionWisePacking>>>>,
    pub omni_viewport: Option<VvcPresentation<VvcDisplayState<Arc<codec_h26x::VvcOmniViewport>>>>,
}

impl VvcOmnidirectionalPresentation {
    pub(super) fn bind(event: VvcOmnidirectionalOutput<VvcPictureId>) -> Self {
        use codec_h26x::VvcOmnidirectionalKind as Kind;
        fn bind<S>(
            event: VvcDisplayOutput<VvcPictureId, S>,
            kind: Kind,
        ) -> VvcPresentation<VvcDisplayState<S>> {
            VvcPresentation {
                source: event.source.id.local.omnidirectional.get(kind).copied(),
                state: event.state,
            }
        }
        Self {
            equirectangular_projection: event
                .equirectangular_projection
                .map(|value| bind(value, Kind::EquirectangularProjection)),
            generalized_cubemap_projection: event
                .generalized_cubemap_projection
                .map(|value| bind(value, Kind::GeneralizedCubemapProjection)),
            sphere_rotation: event
                .sphere_rotation
                .map(|value| bind(value, Kind::SphereRotation)),
            regionwise_packing: event
                .regionwise_packing
                .map(|value| bind(value, Kind::RegionWisePacking)),
            omni_viewport: event
                .omni_viewport
                .map(|value| bind(value, Kind::OmniViewport)),
        }
    }
}

/// One identity from H.274 §8.26. The source identifies the original
/// transform syntax. Numeric ID order does not specify composition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VvcColourTransform {
    pub colour_transform_id: u32,
    pub source: Option<VvcSeiSource>,
    pub state: codec_vvc::access::VvcColourTransformState,
}

type TransformSet = Arc<[VvcColourTransform]>;

/// The local group belongs to the physical AU. Only selected carriers
/// can be used by the output process, including after a CLVS change.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct TransformGroups {
    local: TransformSet,
    selected: TransformSet,
    pub(super) released: TransformSet,
}

impl TransformGroups {
    fn capture(
        updates: impl Iterator<Item = codec_vvc::access::VvcColourTransformUpdate>,
        origin: impl Fn((usize, u32)) -> Option<VvcSeiSource>,
    ) -> TransformSet {
        updates
            .map(|update| VvcColourTransform {
                colour_transform_id: update.colour_transform_id,
                source: origin((update.nal, update.rbsp_offset)),
                state: update.state,
            })
            .collect()
    }

    fn physical(
        updates: impl ExactSizeIterator<Item = codec_vvc::access::VvcColourTransformUpdate>,
        origin: impl Fn((usize, u32)) -> VvcSeiSource,
    ) -> Option<Box<Self>> {
        (updates.len() != 0).then(|| {
            let local = Self::capture(updates, |at| Some(origin(at)));
            Box::new(Self {
                selected: local.clone(),
                local,
                ..Self::default()
            })
        })
    }

    fn select(
        metadata: &mut Option<Arc<VvcPictureMetadata>>,
        updates: impl ExactSizeIterator<Item = codec_vvc::access::VvcColourTransformUpdate>,
        origin: impl Fn((usize, u32)) -> Option<VvcSeiSource>,
    ) {
        if updates.len() == 0 {
            return;
        }
        let groups = Arc::make_mut(metadata.get_or_insert_with(Default::default))
            .transforms
            .get_or_insert_with(Default::default);
        let selected = Self::capture(updates, origin);
        if selected != groups.local {
            groups.selected = selected;
        }
    }

    /// The DPB emits one entire selected group, then the same persistent
    /// subset for each inheriting picture. Map that subset only once.
    pub(super) fn release(
        &mut self,
        event: &codec_vvc::output::VvcColourTransformsOutput<VvcPictureId>,
    ) -> TransformSet {
        if event.updates().len() != self.selected.len() {
            self.selected = event
                .updates()
                .map(|update| {
                    let i = self
                        .selected
                        .binary_search_by_key(&update.colour_transform_id, |t| {
                            t.colour_transform_id
                        })
                        .expect("output transform was declared on its source picture");
                    self.selected[i]
                })
                .collect();
        }
        self.selected.clone()
    }
}

/// Output-order H.274 §8.31 state. The source-picture indication belongs
/// to this target, even if an earlier declaration is still persistent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VvcOptimization {
    pub presentation: VvcPresentation<VvcDisplayState<codec_h26x::VvcEncoderOptimizationInfo>>,
    pub pic_quant: i32,
    pub source_picture_indicated: bool,
}

/// Temporal packing is resolved at output. The source's signalled phase
/// stays unchanged when a later picture inherits the arrangement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VvcPacking {
    pub presentation: VvcPresentation<VvcDisplayState<codec_h26x::VvcFramePacking>>,
    pub constituent: Option<codec_h26x::VvcConstituentFrame>,
    /// First coded unit of the preceding constituent in the same layer.
    pub paired_with_previous: Option<SubUnitId>,
}

/// SDI identifies the samples. Channel interpretation has its own lifetime.
/// A missing end means no terminating event has been observed in this index.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VvcAlphaLifetime {
    pub samples: VvcAlphaSamples<VvcPictureId>,
    pub end: Option<VvcAlphaSampleEnd<VvcPictureId>>,
}

/// Source evidence survives selection even when a message is removed.
/// Output-order snapshots are attached only on actual picture release.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VvcSequenceMetadata {
    /// Current carriers may cover only part of the picture. A recommendation
    /// for the whole layer always points back to a full-scope declaration.
    pub transfer_update: Option<VvcSeiSource>,
    pub transfer: Option<VvcPresentation<codec_h26x::VvcAlternativeTransfer>>,
    pub shutter_update: Option<VvcSeiSource>,
    pub shutter: Option<VvcPresentation<codec_h26x::VvcShutterInterval>>,
    pub mastering_display_update: Option<VvcSeiSource>,
    pub mastering_display: Option<VvcPresentation<codec_h26x::MasteringDisplay>>,
    pub content_light_update: Option<VvcSeiSource>,
    pub content_light: Option<VvcPresentation<codec_h26x::ContentLight>>,
    pub ambient_viewing_update: Option<VvcSeiSource>,
    pub ambient_viewing: Option<VvcPresentation<codec_h26x::VvcAmbientViewing>>,
}

impl VvcSequenceMetadata {
    fn physical(
        transfer_update: Option<VvcSeiSource>,
        shutter_update: Option<VvcSeiSource>,
        lighting: VvcLighting,
        origin: impl Fn((usize, u32)) -> VvcSeiSource,
    ) -> Self {
        Self {
            transfer_update,
            shutter_update,
            mastering_display_update: lighting.mastering_display.source().map(&origin),
            content_light_update: lighting.content_light.source().map(&origin),
            ambient_viewing_update: lighting.ambient_viewing.source().map(&origin),
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VvcPictureMetadata {
    pub sequence: Option<Box<VvcSequenceMetadata>>,
    pub phase_indication: Option<VvcPresentation<VvcDisplayState<codec_h26x::VvcPhaseIndication>>>,
    pub modality: Option<VvcPresentation<VvcDisplayState<codec_h26x::VvcModalityInfo>>>,
    pub image_format: Option<VvcPresentation<VvcDisplayState<codec_h26x::VvcImageFormatSummary>>>,
    pub ai_usage: Option<VvcPresentation<VvcDisplayState<codec_h26x::VvcAiUsageSummary>>>,
    pub packed_regions:
        Option<VvcPresentation<VvcDisplayState<codec_vvc::output::VvcPackedRegionsSummary>>>,
    pub(super) pending_ignore_vui_colour: bool,
    pub encoder_optimization: Option<Box<VvcOptimization>>,
    pub(super) transforms: Option<Box<TransformGroups>>,
    updates: Option<Arc<Updates>>,
    selected_updates: Option<Arc<Updates>>,
    text: Option<Box<VvcTextRelease>>,
    neural: Option<Box<VvcNeuralRelease>>,
    face: Option<Box<VvcFaceRelease>>,
    pub source_picture_timing:
        Option<Box<VvcPresentation<VvcDisplayState<codec_h26x::VvcSourcePictureTiming>>>>,
    /// Eligibility of the local message, refined when the picture is released.
    pub volume_status: Option<codec_vvc::access::VvcColourVolumeStatus>,
    pub content_colour_volume:
        Option<Box<VvcPresentation<VvcDisplayState<codec_h26x::VvcContentColourVolume>>>>,
    pub scalability: Option<(VvcSeiSource, VvcLayerRole)>,
    pub depth: Option<Arc<VvcDepth>>,
    pub local: VvcAnnotationSources,
    pub film_grain: Option<VvcPresentation<VvcFilmGrainState>>,
    pub alpha_channel: Option<VvcPresentation<VvcAlphaState>>,
    pub alpha_samples: Option<Box<VvcAlphaLifetime>>,
    pub frame_packing: Option<Box<VvcPacking>>,
    pub omnidirectional: Option<Box<VvcOmnidirectionalPresentation>>,
    pub orientation: Option<VvcPresentation<VvcDisplayState<VvcDisplayOrientation>>>,
    pub aspect_ratio: Option<VvcPresentation<VvcDisplayState<VvcSampleAspectRatio>>>,
    pub vui_aspect_ratio: Option<VvcVuiAspectRatio>,
    pub object_masks: Option<Box<VvcMaskOutput<VvcPictureId>>>,
    pub annotated_regions: Option<Box<VvcRegionsOutput<VvcPictureId>>>,
}

/// A borrowed row in an actual output picture. A plane can have no known
/// identities, and a region object can have a label without a current box.
#[derive(Debug, Clone, Copy)]
pub enum VvcAnnotation<'a> {
    MaskPlane(&'a VvcMaskPicture<VvcPictureId>),
    Mask(VvcLayerId, &'a VvcMaskIdentity<VvcPictureId>),
    Label(u8, &'a VvcRegionSource<VvcPictureId>),
    Object(u8, &'a VvcTrackedObject<VvcPictureId>),
}

/// The active SPS of this picture, independent of the SEI carrier and
/// the access unit that ultimately releases it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VvcVuiAspectRatio {
    pub source: Option<VvcOrigin>,
    pub idc: AspectRatioIdc,
    pub extended: Option<(u16, u16)>,
    pub constant: bool,
}

impl VvcOrigins {
    pub(super) fn attach_vui(
        &self,
        cfg: &codec_vvc::VvcConfig,
        picture: &mut Option<Arc<VvcPictureMetadata>>,
    ) {
        let Some(vui) = cfg.sequence().vui.as_ref() else {
            return;
        };
        let (Some(idc), Some(constant)) =
            (vui.vui_aspect_ratio_idc, vui.vui_aspect_ratio_constant_flag)
        else {
            return;
        };
        let source = VvcParameter::key(cfg.sps()).and_then(|key| self.positions.get(&key).copied());
        Arc::make_mut(picture.get_or_insert_with(Default::default)).vui_aspect_ratio =
            Some(VvcVuiAspectRatio {
                source,
                idc,
                extended: vui.vui_sar_width.zip(vui.vui_sar_height),
                constant,
            });
    }
}

impl VvcPictureMetadata {
    /// H.274 §8.34.2. A picture can be inspected before the DPB has
    /// released it. No provisional declaration is exposed as an output.
    pub fn permits_vui_colour(&self) -> bool {
        self.modality
            .as_ref()
            .map_or(!self.pending_ignore_vui_colour, |event| {
                event.state.permits_vui_colour()
            })
    }

    /// All local IDs in the physical access unit, including filtered carriers.
    pub fn colour_transform_updates(&self) -> &[VvcColourTransform] {
        self.transforms.as_ref().map_or(&[], |g| &g.local)
    }

    /// CTI attached at picture release in the selected output order.
    pub fn colour_transforms(&self) -> &[VvcColourTransform] {
        self.transforms.as_ref().map_or(&[], |g| &g.released)
    }

    /// H.274 §8.17.2. An unspecified or partially scoped SARI still
    /// supersedes the VUI. Cancellation restores the active SPS baseline.
    pub fn sample_size(&self) -> Option<(u16, u16)> {
        match self.aspect_ratio.as_ref().map(|event| event.state) {
            Some(VvcDisplayState::Signalled(info)) => info.sample_size(),
            Some(VvcDisplayState::Unknown) => None,
            None | Some(VvcDisplayState::Cancelled) => {
                let baseline = self.vui_aspect_ratio?;
                baseline.idc.sample_size(baseline.extended)
            }
        }
    }

    /// Borrow the effective identities and assignments. This stays lazy
    /// even if a large, persistent mask table spans thousands of pictures.
    pub fn annotations(&self) -> impl Iterator<Item = VvcAnnotation<'_>> {
        let planes = match self.object_masks.as_deref().map(|event| &event.state) {
            Some(VvcMaskState::Applied(planes)) => &**planes,
            _ => &[],
        };
        let masks = planes.iter().flat_map(|plane| {
            std::iter::once(VvcAnnotation::MaskPlane(plane)).chain(
                plane
                    .objects
                    .as_deref()
                    .unwrap_or_default()
                    .iter()
                    .map(move |object| VvcAnnotation::Mask(plane.layer_id, object)),
            )
        });
        let regions = match self.annotated_regions.as_deref().map(|event| &event.state) {
            Some(VvcRegionsState::Applied(table)) => Some(table),
            _ => None,
        };
        masks.chain(regions.into_iter().flat_map(|table| {
            table
                .labels
                .iter()
                .map(|(&id, source)| VvcAnnotation::Label(id, source))
                .chain(
                    table
                        .objects()
                        .map(|(id, object)| VvcAnnotation::Object(id, object)),
                )
        }))
    }

    /// H.274 Table 15 code point, when the layer has an unambiguous role.
    pub fn auxiliary_id(&self) -> Option<u8> {
        match self.scalability?.1 {
            VvcLayerRole::Known(id) => Some(id.code()),
            VvcLayerRole::Unknown | VvcLayerRole::Conflicting => None,
        }
    }

    pub fn auxiliary_plane(&self) -> Option<AuxiliaryPlane> {
        use VvcAuxiliaryId as Id;
        Some(match self.scalability?.1 {
            VvcLayerRole::Unknown | VvcLayerRole::Known(Id::Primary) => return None,
            VvcLayerRole::Conflicting => AuxiliaryPlane::Conflicting,
            VvcLayerRole::Known(Id::Alpha) => AuxiliaryPlane::Alpha,
            VvcLayerRole::Known(Id::Depth) => AuxiliaryPlane::Depth,
            VvcLayerRole::Known(Id::ObjectMask) => AuxiliaryPlane::ObjectMask,
            VvcLayerRole::Known(Id::Reserved(n)) => AuxiliaryPlane::Reserved(n),
            VvcLayerRole::Known(Id::Unspecified(n)) => AuxiliaryPlane::Unspecified(n),
        })
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct History {
    sdi: Option<VvcSeiSource>,
    depths: HashMap<VvcLayerId, Arc<VvcDepth>>,
}

#[derive(Debug, Clone, Default)]
struct SequenceOrigins {
    transfer: Option<VvcSeiSource>,
    shutter: Option<VvcSeiSource>,
    mastering: Option<VvcSeiSource>,
    content: Option<VvcSeiSource>,
    ambient: Option<VvcSeiSource>,
    // Only index positions on this selected track and layer, never the
    // intervening pictures of a different track. Drained at most once per CLVS.
    awaiting_content: imbl::Vector<std::ops::Range<usize>>,
}

/// Messages retained by the selected reader. Resolve promoted nested
/// messages before the projection discards the per-NAL offset map.
pub(super) struct SelectedSequence {
    starts_clvs: bool,
    transfer: Option<VvcPresentation<codec_h26x::VvcAlternativeTransfer>>,
    shutter: Option<VvcPresentation<codec_h26x::VvcShutterInterval>>,
    volume_status: Option<codec_vvc::access::VvcColourVolumeStatus>,
    mastering: Option<VvcPresentation<codec_h26x::MasteringDisplay>>,
    content: Option<VvcPresentation<codec_h26x::ContentLight>>,
    ambient: Option<VvcPresentation<codec_h26x::VvcAmbientViewing>>,
}

impl SelectedSequence {
    pub(super) fn new(
        transfer: Option<VvcPresentation<codec_h26x::VvcAlternativeTransfer>>,
        shutter: Option<VvcPresentation<codec_h26x::VvcShutterInterval>>,
        volume_status: Option<codec_vvc::access::VvcColourVolumeStatus>,
        lighting: VvcLighting,
        origin: impl Fn((usize, u32)) -> Option<VvcSeiSource>,
    ) -> Self {
        fn bind<T: Copy>(
            signal: VvcLightingSignal<T>,
            origin: &impl Fn((usize, u32)) -> Option<VvcSeiSource>,
        ) -> Option<VvcPresentation<T>> {
            signal.value().map(|state| VvcPresentation {
                state,
                source: signal.update().and_then(origin),
            })
        }
        Self {
            starts_clvs: lighting.starts_clvs,
            transfer,
            shutter,
            volume_status,
            mastering: bind(lighting.mastering_display, &origin),
            content: bind(lighting.content_light, &origin),
            ambient: bind(lighting.ambient_viewing, &origin),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub(super) struct SequenceHistory(HashMap<VvcLayerId, SequenceOrigins>);

impl SequenceHistory {
    pub(super) fn attach(
        &mut self,
        layer: VvcLayerId,
        frames: &mut SnapshotVec<FrameAssembly>,
        index: usize,
        selected: SelectedSequence,
    ) {
        fn picture(frame: &mut FrameAssembly) -> &mut VvcPictureMetadata {
            let FrameSyntax::Vvc { metadata, .. } = &mut frame.syntax else {
                unreachable!("VVC sequence contains a different codec")
            };
            Arc::make_mut(metadata.get_or_insert_with(Default::default))
        }
        if selected.starts_clvs {
            self.0.remove(&layer);
        }
        let old = self.0.entry(layer).or_default();
        if let Some(status) = selected.volume_status {
            picture(&mut frames[index]).volume_status = Some(status);
        }
        let transfer = carry_source(selected.transfer, &mut old.transfer);
        let shutter = carry_source(selected.shutter, &mut old.shutter);
        let mastering = carry_source(selected.mastering, &mut old.mastering);
        let ambient = carry_source(selected.ambient, &mut old.ambient);
        let content = carry_source(selected.content, &mut old.content);
        // H.274 §8.10.2 describes maxima for all pictures of the CLVS.
        // Other recommendations only persist forward from the carrier.
        if let Some(light) = content {
            for earlier in std::mem::take(&mut old.awaiting_content)
                .into_iter()
                .flatten()
            {
                picture(&mut frames[earlier])
                    .sequence
                    .get_or_insert_with(Default::default)
                    .content_light = Some(light);
            }
        } else if let Some(last) = old.awaiting_content.back_mut()
            && last.end == index
        {
            last.end += 1;
        } else {
            old.awaiting_content.push_back(index..index + 1);
        }
        if transfer.is_none()
            && shutter.is_none()
            && mastering.is_none()
            && ambient.is_none()
            && content.is_none()
        {
            return;
        }
        let sequence = picture(&mut frames[index])
            .sequence
            .get_or_insert_with(Default::default);
        sequence.transfer = transfer;
        sequence.shutter = shutter;
        sequence.mastering_display = mastering;
        sequence.content_light = content;
        sequence.ambient_viewing = ambient;
    }
}

fn carry_source<T>(
    mut active: Option<VvcPresentation<T>>,
    prior: &mut Option<VvcSeiSource>,
) -> Option<VvcPresentation<T>> {
    if let Some(value) = &mut active {
        value.source = value.source.or(*prior);
    }
    *prior = active.as_ref().and_then(|v| v.source);
    active
}

impl History {
    fn update(
        &mut self,
        layer: VvcLayerId,
        value: Option<&VvcDepthRepresentationInfo>,
        source: Option<VvcSeiSource>,
    ) {
        match (value, source) {
            (Some(value), Some(source)) => {
                self.depths.insert(
                    layer,
                    Arc::new(VvcDepth {
                        source,
                        value: value.clone(),
                    }),
                );
            }
            (Some(value), None)
                if self
                    .depths
                    .get(&layer)
                    .is_some_and(|old| old.value == *value) => {}
            _ => {
                self.depths.remove(&layer);
            }
        }
    }
    fn picture(
        &self,
        layer: VvcLayerId,
        role: VvcLayerRole,
        local: VvcAnnotationSources,
        sequence: VvcSequenceMetadata,
        transforms: Option<Box<TransformGroups>>,
        updates: Option<Arc<Updates>>,
    ) -> Option<Arc<VvcPictureMetadata>> {
        let scalability = self
            .sdi
            .filter(|_| role != VvcLayerRole::Unknown)
            .map(|s| (s, role));
        let depth = self.depths.get(&layer).cloned();
        let sequence = (sequence != VvcSequenceMetadata::default()).then(|| Box::new(sequence));
        (scalability.is_some()
            || depth.is_some()
            || sequence.is_some()
            || transforms.is_some()
            || updates.is_some()
            || local != VvcAnnotationSources::default())
        .then(|| {
            Arc::new(VvcPictureMetadata {
                scalability,
                depth,
                sequence,
                transforms,
                selected_updates: updates.clone(),
                updates,
                local,
                ..Default::default()
            })
        })
    }

    /// Apply changes even for absent layers and for NALs removed by C.6.
    /// Only the first VCL of a retained picture will consume a snapshot.
    pub(super) fn physical(&mut self, au: &VvcPhysicalAccessUnit<SubUnitId>) -> Snapshots {
        if au.starts_cvs() {
            *self = Self::default();
        }
        let origin = |(i, rbsp_byte): (usize, u32)| VvcSeiSource {
            unit: au.units()[i].1,
            rbsp_byte,
        };
        if let Some(sdi) = au.sdi_update() {
            self.sdi = Some(origin(sdi));
        }
        self.depths
            .retain(|&layer, _| au.depth_representation(layer).is_some());
        for (layer, i, offset) in au.depth_updates() {
            self.update(
                layer,
                au.depth_representation(layer),
                Some(origin((i, offset))),
            );
        }
        let mut records = Snapshots::new();
        let mut seen = 0u64;
        for (nal, unit) in au.units() {
            if nal.must_discard() || !nal.header().nal_unit_type.is_vcl() {
                continue;
            }
            let layer = nal.header().nuh_layer_id;
            let bit = 1u64 << layer.get();
            if seen & bit == 0
                && let Some(metadata) = self.picture(
                    layer,
                    au.layer_role(layer),
                    VvcAnnotationSources {
                        picture_timing: None,
                        mask: au.object_mask_source(layer).map(origin),
                        regions: au.annotated_regions_source(layer).map(origin),
                        film_grain: au.film_grain_update(layer).map(origin),
                        alpha_channel: au.alpha_channel_update(layer).map(origin),
                        frame_packing: au.frame_packing_update(layer).map(origin),
                        omnidirectional: au
                            .omnidirectional(layer)
                            .filter_map(|at| Some(origin(at))),
                        orientation: au.display_orientation_update(layer).map(origin),
                        aspect_ratio: au.sample_aspect_ratio_update(layer).map(origin),
                        content_colour_volume: au.content_colour_volume_update(layer).map(origin),
                        source_picture_timing: au.source_picture_timing_update(layer).map(origin),
                        phase_indication: au.phase_indication_update(layer).map(origin),
                        modality: au.modality_update(layer).map(origin),
                        image_format: au.image_format_update(layer).map(origin),
                        ai_usage: au.ai_usage_update(layer).map(origin),
                        packed_regions: au.packed_regions_update(layer).map(origin),
                        packed_regions_carrier: au.packed_regions_carrier(layer).map(origin),
                        encoder_optimization: au.encoder_optimization_update(layer).map(origin),
                    },
                    VvcSequenceMetadata::physical(
                        au.alternative_transfer_source(layer).map(origin),
                        au.shutter_interval_source(layer).map(origin),
                        au.lighting(layer),
                        origin,
                    ),
                    TransformGroups::physical(au.colour_transforms(layer), origin),
                    Updates::capture(
                        au.text_description_updates(layer),
                        au.processing_updates(layer),
                        au.neural_updates(layer),
                        au.signed_content_updates(layer),
                        au.face_video_updates(layer),
                        (
                            au.parameter_sets_inclusion(layer),
                            au.picture_hash_components(layer),
                        ),
                        |at| Some(origin(at)),
                    ),
                )
            {
                records.insert(*unit, metadata);
            }
            seen |= bit;
        }
        records
    }
}

pub(super) type Snapshots = BTreeMap<SubUnitId, Arc<VvcPictureMetadata>>;

impl VvcAnnotationSources {
    fn in_au<T>(
        au: &VvcAccessUnit<T>,
        origin: impl Fn((usize, u32)) -> Option<VvcSeiSource>,
    ) -> Self {
        Self {
            picture_timing: au.picture_timing_source().and_then(&origin),
            mask: au.object_mask_source().and_then(&origin),
            regions: au.annotated_regions_source().and_then(&origin),
            film_grain: au.film_grain_update().and_then(&origin),
            alpha_channel: au.alpha_channel_update().and_then(&origin),
            frame_packing: au.frame_packing_update().and_then(&origin),
            omnidirectional: au.omnidirectional().filter_map(&origin),
            orientation: au.display_orientation_update().and_then(&origin),
            aspect_ratio: au.sample_aspect_ratio_update().and_then(&origin),
            content_colour_volume: au.content_colour_volume_update().and_then(&origin),
            source_picture_timing: au.source_picture_timing_update().and_then(&origin),
            phase_indication: au.phase_indication_update().and_then(&origin),
            modality: au.modality_update().and_then(&origin),
            image_format: au.image_format_update().and_then(&origin),
            ai_usage: au.ai_usage_update().and_then(&origin),
            packed_regions: au.packed_regions_update().and_then(&origin),
            packed_regions_carrier: au.packed_regions_carrier().and_then(&origin),
            encoder_optimization: au.encoder_optimization_update().and_then(origin),
        }
    }
}

/// Original snapshots and C.6 byte maps live only until the selected
/// assembler commits the corresponding AU. Its first surviving message
/// can be a different repetition from the one in the physical snapshot.
#[derive(Debug, Clone, Default)]
pub(super) struct Projected {
    pub(super) pictures: Snapshots,
    pub(super) promotions: BTreeMap<SubUnitId, codec_h26x::VvcSeiOrigins>,
}

impl Projected {
    pub(super) fn origin(&self, unit: SubUnitId, offset: u32) -> Option<VvcSeiSource> {
        let rbsp_byte = match self.promotions.get(&unit) {
            Some(map) => map.original_payload_start(offset)?,
            None => offset,
        };
        Some(VvcSeiSource { unit, rbsp_byte })
    }

    pub(super) fn retire(&mut self, last: SubUnitId) {
        self.pictures.retain(|&id, _| id > last);
        self.promotions.retain(|&id, _| id > last);
    }
}

#[derive(Debug, Clone)]
pub(super) enum Sources {
    Direct(History),
    Projected(Projected),
}

impl Default for Sources {
    fn default() -> Self {
        Self::Direct(History::default())
    }
}

pub(super) fn select_updates(
    metadata: &mut Option<Arc<VvcPictureMetadata>>,
    transforms: impl ExactSizeIterator<Item = codec_vvc::access::VvcColourTransformUpdate>,
    declarations: Option<Arc<Updates>>,
    origin: impl Fn((usize, u32)) -> Option<VvcSeiSource>,
) {
    TransformGroups::select(metadata, transforms, &origin);
    Updates::select(metadata, declarations);
}

impl Sources {
    pub(super) fn origin(&self, unit: SubUnitId, rbsp_byte: u32) -> Option<VvcSeiSource> {
        match self {
            Self::Direct(_) => Some(VvcSeiSource { unit, rbsp_byte }),
            Self::Projected(pending) => pending.origin(unit, rbsp_byte),
        }
    }

    pub(super) fn bind<T>(
        &mut self,
        au: &VvcAccessUnit<T>,
        first_vcl: usize,
        unit: &impl Fn(usize) -> SubUnitId,
    ) -> (
        Option<Arc<VvcPictureMetadata>>,
        VvcAnnotationSources,
        SelectedSequence,
    ) {
        let origin = |(i, rbsp_byte)| self.origin(unit(i), rbsp_byte);
        let layer = au.layer_id();
        let local = VvcAnnotationSources::in_au(au, origin);
        let transfer = au.alternative_transfer().map(|state| VvcPresentation {
            state,
            source: au.alternative_transfer_update().and_then(origin),
        });
        let shutter = au.shutter_interval().map(|state| VvcPresentation {
            state,
            source: au.shutter_interval_update().and_then(origin),
        });
        let volume = au
            .content_colour_volume_update()
            .map(|_| au.content_colour_volume_status());
        let selected = SelectedSequence::new(transfer, shutter, volume, au.lighting(), origin);
        let picture = match self {
            Self::Projected(pending) => {
                let mut physical = pending.pictures.remove(&unit(first_vcl));
                let source = |(i, offset)| pending.origin(unit(i), offset);
                select_updates(
                    &mut physical,
                    au.colour_transforms(),
                    Updates::capture(
                        au.text_description_updates(),
                        au.processing_updates(),
                        au.neural_updates(),
                        au.signed_content_updates(),
                        au.face_video_updates(),
                        (au.parameter_sets_inclusion(), au.picture_hash_components()),
                        source,
                    ),
                    source,
                );
                pending.retire(unit(au.units().len() - 1));
                physical
            }
            Self::Direct(physical) => {
                let origin = |(i, rbsp_byte)| VvcSeiSource {
                    unit: unit(i),
                    rbsp_byte,
                };
                if let Some(sdi) = au.sdi_update() {
                    physical.sdi = Some(origin(sdi));
                }
                physical.update(
                    layer,
                    au.depth_representation(),
                    au.depth_update().map(origin),
                );
                let sequence = VvcSequenceMetadata::physical(
                    au.alternative_transfer_source().map(origin),
                    au.shutter_interval_source().map(origin),
                    au.lighting(),
                    origin,
                );
                physical.picture(
                    layer,
                    au.layer_role(),
                    local,
                    sequence,
                    TransformGroups::physical(au.colour_transforms(), origin),
                    Updates::capture(
                        au.text_description_updates(),
                        au.processing_updates(),
                        au.neural_updates(),
                        au.signed_content_updates(),
                        au.face_video_updates(),
                        (au.parameter_sets_inclusion(), au.picture_hash_components()),
                        |at| Some(origin(at)),
                    ),
                )
            }
        };
        (picture, local, selected)
    }
}
