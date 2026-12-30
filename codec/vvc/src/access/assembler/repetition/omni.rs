//! H.274 V4 §8.15. Keep declaration scope separate from output
//! applicability. H.266 D.12.5 uses the target's active SPS.
use super::{PictureTargets, Source, bit, masks, targets::Targets};
use crate::{
    VvcChromaFormat, VvcCodecError, VvcCodecResult, VvcLayerId, VvcNalUnit, VvcSyntax,
    access::{VvcConfig, splitter::PhysicalPu},
};
use codec_h26x::{SeiPayload, VvcOmnidirectionalKind as Kind, VvcRegionWisePacking, VvcSeiPayload};

/// Sources of H.274 §8.15 updates. The default coordinates are the
/// NAL index in the whole AU and logical RBSP payload byte. A source can
/// indicate cancellation or partial coverage. Persistence is resolved
/// separately in output order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VvcOmnidirectionalSources<T = (usize, u32)> {
    pub equirectangular_projection: Option<T>,
    pub generalized_cubemap_projection: Option<T>,
    pub sphere_rotation: Option<T>,
    pub regionwise_packing: Option<T>,
    pub omni_viewport: Option<T>,
}

impl<T> Default for VvcOmnidirectionalSources<T> {
    fn default() -> Self {
        Self {
            equirectangular_projection: None,
            generalized_cubemap_projection: None,
            sphere_rotation: None,
            regionwise_packing: None,
            omni_viewport: None,
        }
    }
}

impl<T> VvcOmnidirectionalSources<T> {
    pub fn get(&self, kind: Kind) -> Option<&T> {
        match kind {
            Kind::EquirectangularProjection => self.equirectangular_projection.as_ref(),
            Kind::GeneralizedCubemapProjection => self.generalized_cubemap_projection.as_ref(),
            Kind::SphereRotation => self.sphere_rotation.as_ref(),
            Kind::RegionWisePacking => self.regionwise_packing.as_ref(),
            Kind::OmniViewport => self.omni_viewport.as_ref(),
        }
    }

    /// Map a selected payload back to its original carrier. Some inputs,
    /// such as parameter-only configurations, have no corresponding NAL.
    pub fn filter_map<U>(
        self,
        mut origin: impl FnMut(T) -> Option<U>,
    ) -> VvcOmnidirectionalSources<U> {
        VvcOmnidirectionalSources {
            equirectangular_projection: self.equirectangular_projection.and_then(&mut origin),
            generalized_cubemap_projection: self
                .generalized_cubemap_projection
                .and_then(&mut origin),
            sphere_rotation: self.sphere_rotation.and_then(&mut origin),
            regionwise_packing: self.regionwise_packing.and_then(&mut origin),
            omni_viewport: self.omni_viewport.and_then(origin),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Projection {
    Equirectangular,
    Cubemap,
}
impl Projection {
    pub(super) fn of(kind: Kind) -> Option<Self> {
        match kind {
            Kind::EquirectangularProjection => Some(Self::Equirectangular),
            Kind::GeneralizedCubemapProjection => Some(Self::Cubemap),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct OmniTargets {
    pub(super) erp: Targets,
    pub(super) cubemap: Targets,
    pub(super) rotation: Targets,
    pub(super) regions: Targets,
    pub(super) viewport: Targets,
}

impl OmniTargets {
    fn new(layers: u64) -> Self {
        Self {
            erp: Targets::new(layers),
            cubemap: Targets::new(layers),
            rotation: Targets::new(layers),
            regions: Targets::new(layers),
            viewport: Targets::new(layers),
        }
    }
    pub(super) fn heap_bytes(&self) -> usize {
        size_of::<Self>()
            + self.erp.retained_heap_bytes()
            + self.cubemap.retained_heap_bytes()
            + self.rotation.retained_heap_bytes()
            + self.regions.retained_heap_bytes()
            + self.viewport.retained_heap_bytes()
    }
}

impl PictureTargets {
    pub(super) fn add_omni(
        &mut self,
        kind: Kind,
        layers: u64,
        whole: u64,
        source: Source,
        header: SeiPayload,
    ) {
        let signals = self
            .omni
            .get_or_insert_with(|| Box::new(OmniTargets::new(self.packing.layers)));
        let target = match kind {
            Kind::EquirectangularProjection => &mut signals.erp,
            Kind::GeneralizedCubemapProjection => &mut signals.cubemap,
            Kind::SphereRotation => &mut signals.rotation,
            Kind::RegionWisePacking => &mut signals.regions,
            Kind::OmniViewport => &mut signals.viewport,
        };
        target.insert(layers, whole, source, header);
    }

    pub(in crate::access) fn omni_sources(
        &self,
        layer: VvcLayerId,
        physical: bool,
    ) -> VvcOmnidirectionalSources {
        let Some(s) = &self.omni else {
            return VvcOmnidirectionalSources::default();
        };
        VvcOmnidirectionalSources {
            equirectangular_projection: s.erp.source(layer, physical),
            generalized_cubemap_projection: s.cubemap.source(layer, physical),
            sphere_rotation: s.rotation.source(layer, physical),
            regionwise_packing: s.regions.source(layer, physical),
            omni_viewport: s.viewport.source(layer, physical),
        }
    }

    pub(in crate::access) fn check_omni_single<T>(
        &self,
        config: &VvcConfig,
        units: &[(VvcNalUnit, T)],
    ) -> Result<(), (usize, VvcCodecError)> {
        self.check_omni(units, |layer| {
            Ok((config.layer_id() == layer).then(|| Grid::from(config)))
        })
    }

    pub(in crate::access) fn check_omni_physical<T>(
        &self,
        pictures: &mut [PhysicalPu],
        units: &[(VvcNalUnit, T)],
    ) -> Result<(), (usize, VvcCodecError)> {
        self.check_omni(units, |layer| masks::projection_grid(pictures, layer.get()))
    }

    fn check_omni<T>(
        &self,
        units: &[(VvcNalUnit, T)],
        mut grid: impl FnMut(VvcLayerId) -> VvcCodecResult<Option<Grid>>,
    ) -> Result<(), (usize, VvcCodecError)> {
        let Some(s) = &self.omni else { return Ok(()) };
        // A singleton SPS also gives a nested subpicture whole coverage.
        // D.2.2 ensures a duplicate doesn't need another table traversal.
        for targets in [&s.erp, &s.cubemap, &s.regions] {
            let mut pending = targets.whole;
            while pending != 0 {
                let layer =
                    VvcLayerId::try_from(pending.trailing_zeros() as u8).expect("VCL layer");
                pending &= !bit(layer);
                let (source, header) = targets.record(layer).expect("whole picture source");
                let VvcSyntax::Sei(messages) = units[source.raw].0.syntax() else {
                    unreachable!("SEI carrier")
                };
                let Some((_, Some(payload))) = messages.omnidirectional_at(header, source.offset)
                else {
                    continue;
                };
                // A cancellation has no dimensions. An isolated extraction
                // request without the target's SPS cannot infer a grid.
                match payload {
                    VvcSeiPayload::EquirectangularProjection(Some(info))
                        if info.guard_band.is_some() => {}
                    VvcSeiPayload::GeneralizedCubemapProjection(Some(info))
                        if info.guard_band.is_some() => {}
                    VvcSeiPayload::RegionWisePacking(Some(_)) => {}
                    _ => continue,
                }
                if let Some(g) = grid(layer).map_err(|e| (source.raw, e))? {
                    g.check(payload)
                        .map_err(|why| (source.raw, VvcCodecError::picture(why)))?;
                }
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Grid {
    pub(super) size: (u32, u32),
    pub(super) chroma: VvcChromaFormat,
}

impl From<&VvcConfig> for Grid {
    fn from(config: &VvcConfig) -> Self {
        Self {
            size: (config.width(), config.height()),
            chroma: config.sequence().prefix.sps_chroma_format_idc,
        }
    }
}

impl Grid {
    pub(crate) fn check(self, payload: &VvcSeiPayload) -> Result<(), &'static str> {
        let (step, _) = self.chroma.units();
        match payload {
            VvcSeiPayload::EquirectangularProjection(Some(info)) => {
                if let Some(g) = info.guard_band
                    && (!u32::from(g.erp_left_guard_band_width).is_multiple_of(step)
                        || !u32::from(g.erp_right_guard_band_width).is_multiple_of(step))
                {
                    return Err("ERP guard width conflicts with target chroma format");
                }
            }
            VvcSeiPayload::GeneralizedCubemapProjection(Some(info)) => {
                if let Some(g) = info.guard_band
                    && !(u32::from(g.gcmp_guard_band_samples_minus1) + 1).is_multiple_of(step)
                {
                    return Err("cubemap guard width conflicts with target chroma format");
                }
            }
            VvcSeiPayload::RegionWisePacking(Some(info)) => self.check_regions(info)?,
            _ => {}
        }
        Ok(())
    }

    // §8.15.5.2. The copied constituent has the same dimensions
    // and guards. Its translated packed origin must also be aligned
    // on the cropped target's sample grid.
    pub(crate) fn check_layout(
        self,
        p: &VvcRegionWisePacking,
        layout: Option<codec_h26x::VvcPackingType>,
    ) -> Result<(), &'static str> {
        use codec_h26x::VvcPackingType::{SideBySide, TopBottom};
        if !p.supports_layout(layout) {
            return Err("RWP regions or guard bands conflict with active frame packing");
        }
        self.check_regions(p)?;
        if p.rwp_constituent_picture_matching_flag {
            let (sx, sy) = self.chroma.units();
            let (width, height) = self.size;
            let w = u32::from(p.rwp_packed_picture_width);
            let h = u32::from(p.rwp_packed_picture_height);
            if match layout {
                Some(SideBySide) => !(w / 2).is_multiple_of(sx * (w / width)),
                Some(TopBottom) => !(h / 2).is_multiple_of(sy * (h / height)),
                _ => false,
            } {
                return Err("RWP second constituent is not aligned with the cropped picture");
            }
        }
        Ok(())
    }

    fn check_regions(self, p: &VvcRegionWisePacking) -> Result<(), &'static str> {
        let (width, height) = self.size;
        let w = u32::from(p.rwp_packed_picture_width);
        let h = u32::from(p.rwp_packed_picture_height);
        if width == 0 || height == 0 || !w.is_multiple_of(width) || !h.is_multiple_of(height) {
            return Err("RWP picture is not an integer multiple of the cropped picture");
        }
        let (sx, sy) = self.chroma.units();
        let scale_x = w / width;
        let scale_y = h / height;
        let dx = sx * scale_x;
        let dy = sy * scale_y;
        for r in &p.regions {
            if !u32::from(r.rwp_packed_region_left).is_multiple_of(dx)
                || !u32::from(r.rwp_packed_region_width).is_multiple_of(dx)
                || !u32::from(r.rwp_packed_region_top).is_multiple_of(dy)
                || !u32::from(r.rwp_packed_region_height).is_multiple_of(scale_y)
            {
                return Err("RWP packed region is not aligned with the cropped picture");
            }
            // The final 4:2:0 rule in §8.15.5.2 explicitly names
            // ProjRegionHeight. Only a common grid and an unscaled,
            // non-transposed vertical axis prove the correspondence.
            // §8.15.1.4 does not imply a whole-picture scale factor.
            use codec_h26x::VvcRegionTransform::*;
            if sy > 1
                && p.rwp_proj_picture_height == h
                && r.rwp_proj_region_height == u32::from(r.rwp_packed_region_height)
                && matches!(
                    r.rwp_transform_type,
                    Identity | MirrorHorizontal | Rotate180 | Rotate180MirrorHorizontal
                )
                && !r.rwp_proj_region_height.is_multiple_of(dy)
            {
                return Err("RWP projected region height conflicts with target chroma format");
            }
            if let Some(g) = r.guard_band
                && (sx > 1
                    && [g.rwp_left_guard_band_width, g.rwp_right_guard_band_width]
                        .iter()
                        .any(|&n| !u32::from(n).is_multiple_of(dx))
                    || sy > 1
                        && [g.rwp_top_guard_band_height, g.rwp_bottom_guard_band_height]
                            .iter()
                            .any(|&n| !u32::from(n).is_multiple_of(dy)))
            {
                return Err("RWP guard band conflicts with target chroma format");
            }
        }
        Ok(())
    }
}
