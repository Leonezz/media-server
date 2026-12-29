//! Physical SEI evidence for a VVC picture. An OLS extraction can replace a
//! whole SEI NAL and promote its nested messages, changing all RBSP offsets.

use super::{
    AuxiliaryPlane, SubUnitId, VvcAccessUnit, VvcOrigin, VvcOrigins, VvcParameter, VvcPictureId,
};
use codec_h26x::{
    VvcAuxiliaryId, VvcDepthRepresentationInfo, VvcDisplayOrientation, VvcLayerRole,
    VvcSampleAspectRatio, vui::AspectRatioIdc,
};
use codec_vvc::output::{
    VvcAlphaSampleEnd, VvcAlphaSamples, VvcAlphaState, VvcDisplayState, VvcFilmGrainState,
    VvcMaskIdentity, VvcMaskOutput, VvcMaskPicture, VvcMaskState, VvcRegionSource,
    VvcRegionsOutput, VvcRegionsState, VvcTrackedObject,
};
use codec_vvc::{VvcLayerId, access::VvcPhysicalAccessUnit};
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
    pub mask: Option<VvcSeiSource>,
    pub regions: Option<VvcSeiSource>,
    pub film_grain: Option<VvcSeiSource>,
    pub alpha_channel: Option<VvcSeiSource>,
    pub orientation: Option<VvcSeiSource>,
    pub aspect_ratio: Option<VvcSeiSource>,
}

/// An output-order decision and the original input message it depends on.
/// The model parameters remain in the source SEI, even after OLS selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VvcPresentation<S> {
    pub source: Option<VvcSeiSource>,
    pub state: S,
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
pub struct VvcPictureMetadata {
    pub scalability: Option<(VvcSeiSource, VvcLayerRole)>,
    pub depth: Option<Arc<VvcDepth>>,
    pub local: VvcAnnotationSources,
    pub film_grain: Option<VvcPresentation<VvcFilmGrainState>>,
    pub alpha_channel: Option<VvcPresentation<VvcAlphaState>>,
    pub alpha_samples: Option<Box<VvcAlphaLifetime>>,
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
    ) -> Option<Arc<VvcPictureMetadata>> {
        let scalability = self
            .sdi
            .filter(|_| role != VvcLayerRole::Unknown)
            .map(|s| (s, role));
        let depth = self.depths.get(&layer).cloned();
        (scalability.is_some() || depth.is_some() || local != VvcAnnotationSources::default()).then(
            || {
                Arc::new(VvcPictureMetadata {
                    scalability,
                    depth,
                    local,
                    ..Default::default()
                })
            },
        )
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
                        mask: au.object_mask_source(layer).map(origin),
                        regions: au.annotated_regions_source(layer).map(origin),
                        film_grain: au.film_grain_update(layer).map(origin),
                        alpha_channel: au.alpha_channel_update(layer).map(origin),
                        orientation: au.display_orientation_update(layer).map(origin),
                        aspect_ratio: au.sample_aspect_ratio_update(layer).map(origin),
                    },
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
            mask: au.object_mask_source().and_then(&origin),
            regions: au.annotated_regions_source().and_then(&origin),
            film_grain: au.film_grain_update().and_then(&origin),
            alpha_channel: au.alpha_channel_update().and_then(&origin),
            orientation: au.display_orientation_update().and_then(&origin),
            aspect_ratio: au.sample_aspect_ratio_update().and_then(origin),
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
            Some(map) => map.original_byte(offset)?,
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

impl Sources {
    pub(super) fn bind<T>(
        &mut self,
        au: &VvcAccessUnit<T>,
        first_vcl: usize,
        unit: &impl Fn(usize) -> SubUnitId,
    ) -> (Option<Arc<VvcPictureMetadata>>, VvcAnnotationSources) {
        match self {
            Self::Projected(pending) => {
                let selected =
                    VvcAnnotationSources::in_au(au, |(i, offset)| pending.origin(unit(i), offset));
                let physical = pending.pictures.remove(&unit(first_vcl));
                pending.retire(unit(au.units().len() - 1));
                (physical, selected)
            }
            Self::Direct(history) => {
                let origin = |(i, rbsp_byte)| VvcSeiSource {
                    unit: unit(i),
                    rbsp_byte,
                };
                if let Some(sdi) = au.sdi_update() {
                    history.sdi = Some(origin(sdi));
                }
                let layer = au.layer_id();
                history.update(
                    layer,
                    au.depth_representation(),
                    au.depth_update().map(origin),
                );
                let local = VvcAnnotationSources::in_au(au, |p| Some(origin(p)));
                (history.picture(layer, au.layer_role(), local), local)
            }
        }
    }
}
