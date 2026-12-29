//! Physical SEI evidence for a VVC picture. An OLS extraction can replace a
//! whole SEI NAL and promote its nested messages, changing all RBSP offsets.

use super::{AuxiliaryPlane, SubUnitId, VvcAccessUnit, VvcPictureId};
use codec_h26x::{VvcAuxiliaryId, VvcDepthRepresentationInfo, VvcLayerRole};
use codec_vvc::output::{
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

/// Messages targeting this picture, in the unprojected access unit. Carry
/// these through the DPB so a later release never indexes the triggering AU.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct VvcAnnotationSources {
    pub mask: Option<VvcSeiSource>,
    pub regions: Option<VvcSeiSource>,
}

/// Source evidence survives selection even when a message is removed.
/// Output-order snapshots are attached only on actual picture release.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VvcPictureMetadata {
    pub scalability: Option<(VvcSeiSource, VvcLayerRole)>,
    pub depth: Option<Arc<VvcDepth>>,
    pub local: VvcAnnotationSources,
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

impl VvcPictureMetadata {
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
                        mask: au.object_mask_update(layer).map(origin),
                        regions: au.annotated_regions_update(layer).map(origin),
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

#[derive(Debug, Clone)]
pub(super) enum Sources {
    Direct(History),
    Projected(Snapshots),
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
    ) -> Option<Arc<VvcPictureMetadata>> {
        match self {
            Self::Projected(pending) => pending.remove(&unit(first_vcl)),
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
                history.picture(
                    layer,
                    au.layer_role(),
                    VvcAnnotationSources {
                        mask: au.object_mask_update().map(origin),
                        regions: au.annotated_regions_update().map(origin),
                    },
                )
            }
        }
    }
}
