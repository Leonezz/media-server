//! H.274 §8.39.2 and H.266 D.12.20. A PRI belongs to its physical
//! picture unit, addresses D.2.2 targets, and may read regions from other
//! layers. These are three separate sets, including during OLS extraction.
use super::{AuSei, Source, bit};
use crate::{
    VvcChromaFormat, VvcCodecError, VvcCodecResult, VvcLayerId, VvcNalUnit, VvcSpsPrefix,
    access::{VvcConfig, splitter::PhysicalPu},
};
use codec_h26x::{SeiPayload, VvcDisplayUpdate, VvcPackedRegionsInfo, VvcPriRegion};
use std::sync::Arc;

#[derive(Clone, Copy)]
pub(crate) struct Input<'a> {
    pub nal: usize,
    pub offset: u32,
    pub carrier: VvcLayerId,
    pub whole: bool,
    pub update: VvcDisplayUpdate<&'a Arc<VvcPackedRegionsInfo>>,
}

/// One independent declaration per carrier PU, including sparse AUs.
/// Identical nested and direct updates can share a display target even
/// though only a cancellation in a particular PU ends its list constraint.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct List {
    source: Source,
    pub carrier: VvcLayerId,
    pub layers: u64,
    pub persistent: bool,
}

impl List {
    pub(crate) fn location(self, physical: bool) -> (usize, u32) {
        self.source.location(physical)
    }

    fn new(source: Source, carrier: VvcLayerId, info: Option<&VvcPackedRegionsInfo>) -> Self {
        Self {
            source,
            carrier,
            layers: info.map_or(0, |v| v.associated_layers(carrier.get())),
            persistent: info.is_some_and(|v| v.pri_persistence_flag),
        }
    }
}

const LAYERS: usize = VvcLayerId::MAX_ASSIGNED as usize + 1;
type Sample = (VvcChromaFormat, u8);
type Checked<T> = Result<T, (usize, VvcCodecError)>;

fn indices(mut mask: u64) -> impl Iterator<Item = usize> {
    std::iter::from_fn(move || {
        if mask == 0 {
            return None;
        }
        let layer = mask.trailing_zeros() as usize;
        mask &= mask - 1;
        Some(layer)
    })
}

// Retain first actual SPS evidence and any change, even before the first
// PRI. D.12.20 applies to the CVS, not just the declaration AU. Components
// join transitively. Missing layers are not evidence of a mismatch.
#[derive(Clone)]
pub(super) struct Formats {
    first: [Option<Sample>; LAYERS],
    changed: u64,
    groups: Option<Arc<[u64; LAYERS]>>,
}

impl Default for Formats {
    fn default() -> Self {
        Self {
            first: [None; LAYERS],
            changed: 0,
            groups: None,
        }
    }
}

impl Formats {
    fn observe(&mut self, layer: usize, value: Sample) -> VvcCodecResult<()> {
        let first = &mut self.first[layer];
        if *first == Some(value) {
            return Ok(());
        }
        if first.is_some() {
            self.changed |= 1 << layer;
        } else {
            *first = Some(value);
        }
        if let Some(groups) = &self.groups {
            self.check(groups[layer])?;
        }
        Ok(())
    }

    fn check(&self, layers: u64) -> VvcCodecResult<()> {
        let mut samples = indices(layers).filter_map(|i| self.first[i]);
        if layers & self.changed != 0
            || samples
                .next()
                .is_some_and(|first| samples.any(|next| first != next))
        {
            return Err(VvcCodecError::picture(
                "PRI layers differ in chroma format or bit depth",
            ));
        }
        Ok(())
    }

    fn associate(&mut self, layers: u64) -> VvcCodecResult<()> {
        let mut group = layers;
        if let Some(old) = &self.groups {
            for i in indices(layers) {
                group |= old[i];
            }
            if old[layers.trailing_zeros() as usize] == group {
                return Ok(());
            }
        }
        self.check(group)?;
        let groups = Arc::make_mut(self.groups.get_or_insert_with(|| Arc::new([0; LAYERS])));
        for i in indices(group) {
            groups[i] = group;
        }
        Ok(())
    }
}

pub(super) struct Message<'a> {
    pub source: Source,
    pub header: SeiPayload,
    pub identity: usize,
    pub layers: u64,
    pub whole: u64,
    pub update: VvcDisplayUpdate<&'a Arc<VvcPackedRegionsInfo>>,
}

#[derive(Default)]
pub(super) struct Pending<'a> {
    entries: Vec<(Option<VvcLayerId>, Message<'a>)>,
    assigned: usize,
}

impl<'a> Pending<'a> {
    pub(super) fn observe(&mut self, message: Message<'a>) {
        self.entries.push((None, message));
    }
    // A prefix between two slices and a prefix before the next picture
    // are distinguished by the following VCL, even in a header-only AU.
    pub(super) fn vcl(&mut self, layer: VvcLayerId) {
        for (owner, _) in &mut self.entries[self.assigned..] {
            *owner = Some(layer);
        }
        self.assigned = self.entries.len();
    }
}

impl AuSei<'_> {
    pub(in crate::access) fn check_packed<T>(
        &mut self,
        units: &[(VvcNalUnit, T)],
    ) -> Checked<Bounds> {
        let formats = &mut self.nesting.packed_formats;
        if let Some(pictures) = &self.timing.pictures {
            for i in indices(self.targets.packing.layers) {
                if let Some(sample) = pictures.sample_format(i as u8) {
                    formats.observe(i, sample).map_err(|e| {
                        let raw = units
                            .iter()
                            .position(|(n, _)| {
                                !n.must_discard()
                                    && n.header().nal_unit_type.is_vcl()
                                    && n.header().nuh_layer_id.get() as usize == i
                            })
                            .expect("present PU has VCL");
                        (raw, e)
                    })?;
                }
            }
        }
        let mut bounds = Bounds::default();
        let mut prior = None;
        let mut associated = 0;
        let mut checked = 0;
        for &(owner, ref item) in &self.packed.entries {
            let raw = item.source.raw;
            let error = |why| (raw, VvcCodecError::picture(why));
            let owner = owner.ok_or_else(|| error("PRI prefix without a following VCL"))?;
            // D.2.2 compares intersecting targets. §8.39.2 is stricter:
            // even disjoint subpictures in one PU must agree byte for byte.
            let repeated = prior.is_some_and(|(layer, _)| layer == owner);
            if repeated && prior != Some((owner, item.identity)) {
                return Err(error("different PRI messages in the same PU"));
            }
            prior = Some((owner, item.identity));
            self.targets.packed_regions.insert(
                item.layers,
                item.whole,
                item.source,
                (item.header, owner),
            );
            let info = match item.update {
                VvcDisplayUpdate::Signalled(info) => Some(info),
                VvcDisplayUpdate::Cancelled => None,
            };
            if !repeated {
                // The PU carrying a nested PRI still participates in §8.39.2
                // when the only target layer is absent from this AU.
                let list = List::new(item.source, owner, info.map(Arc::as_ref));
                self.targets.packed_lists.push(list);
                let layers = list.layers;
                if layers == 0 {
                    continue;
                }
                if layers.trailing_zeros() != u32::from(owner.get()) {
                    return Err(error("PRI is not in its lowest associated layer"));
                }
                if layers & associated != 0 {
                    return Err(error("intersecting PRI layer lists in different PUs"));
                }
                if !self.timing.map.outputs_together(layers) {
                    return Err(error("no OLS outputs all PRI layers"));
                }
                associated |= layers;
                formats.associate(layers).map_err(|e| (raw, e))?;
            }
            let Some(info) = info else {
                continue;
            };
            // A box expressed in the coordinates of a subpicture cannot
            // be checked against an unrelated complete picture.
            if item.whole != 0 && checked & bit(owner) == 0 {
                checked |= bit(owner);
                bounds.0.push((raw, owner, info.clone()));
            }
        }
        Ok(bounds)
    }
}

#[derive(Default)]
pub(in crate::access) struct Bounds(Vec<(usize, VvcLayerId, Arc<VvcPackedRegionsInfo>)>);

impl Bounds {
    pub(in crate::access) fn check_single(&self, config: &VvcConfig) -> Checked<()> {
        self.check(|id| Ok((id == config.layer_id().get()).then(|| Grid::from(config))))
    }
    pub(in crate::access) fn check_physical(&self, pictures: &mut [PhysicalPu]) -> Checked<()> {
        self.check(|id| {
            pictures
                .binary_search_by_key(&id, |p| p.layer.get())
                .ok()
                .map(|i| pictures[i].mask.packed_grid())
                .transpose()
        })
    }
    fn check(&self, mut grid: impl FnMut(u8) -> VvcCodecResult<Option<Grid>>) -> Checked<()> {
        for (raw, owner, info) in &self.0 {
            // A sparse AU need not carry a picture of every listed layer.
            // Resolve the active window at most once per contributing layer.
            for id in indices(info.associated_layers(owner.get())) {
                if let Some(g) = grid(id as u8).map_err(|e| (*raw, e))? {
                    g.check(info, owner.get(), id as u8)
                        .map_err(|why| (*raw, VvcCodecError::picture(why)))?;
                }
            }
        }
        Ok(())
    }
}

pub(super) fn maximum(sps: &VvcSpsPrefix) -> (u32, u32) {
    let (x, y) = sps.sps_chroma_format_idc.units();
    let mut width = sps.sps_pic_width_max_in_luma_samples;
    let mut height = sps.sps_pic_height_max_in_luma_samples;
    if let Some(w) = sps.conformance_window {
        width -= x * (w.sps_conf_win_left_offset + w.sps_conf_win_right_offset);
        height -= y * (w.sps_conf_win_top_offset + w.sps_conf_win_bottom_offset);
    }
    (width, height)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Grid {
    pub size: (u32, u32),
    pub maximum: (u32, u32),
    pub chroma: VvcChromaFormat,
}

impl From<&VvcConfig> for Grid {
    fn from(config: &VvcConfig) -> Self {
        let sps = &config.sequence().prefix;
        Self {
            size: (config.width(), config.height()),
            maximum: maximum(sps),
            chroma: sps.sps_chroma_format_idc,
        }
    }
}

impl Grid {
    pub(crate) fn check(
        self,
        info: &VvcPackedRegionsInfo,
        owner: u8,
        id: u8,
    ) -> Result<(), &'static str> {
        let (x, y) = self.chroma.units();
        if let Some(t) = info.target
            && (!(u32::from(t.pri_target_pic_width_minus1) + 1).is_multiple_of(x)
                || !(u32::from(t.pri_target_pic_height_minus1) + 1).is_multiple_of(y))
        {
            return Err("PRI target size is not chroma aligned");
        }
        for region in &info.regions {
            if region.pri_region_layer_id.unwrap_or(owner) == id {
                self.region(info, region)?;
            }
        }
        Ok(())
    }

    fn region(
        self,
        info: &VvcPackedRegionsInfo,
        region: &VvcPriRegion,
    ) -> Result<(), &'static str> {
        let (sx, sy) = self.chroma.units();
        let ratio = info
            .resampling_ratio(region.pri_resampling_ratio_idx.unwrap_or(0))
            .ok_or("invalid PRI resampling ratio index")?;
        let unit = 1u128 << info.pri_log2_unit_size;
        for (axis, (num, den)) in ratio.into_iter().enumerate() {
            let (size, max, sub) = if axis == 0 {
                (self.size.0, self.maximum.0, sx)
            } else {
                (self.size.1, self.maximum.1, sy)
            };
            let (size, max, sub) = (u128::from(size), u128::from(max), u128::from(sub));
            // (154)–(155). In maximum-dimension mode the origin and
            // extent round independently. The whole-layer branch uses
            // the current cropped size without another scale.
            let (current, maximum) = if info.pri_use_max_dimensions_flag {
                (size, max)
            } else {
                (1, 1)
            };
            let scale = |n: u128| (n * unit * current + maximum / 2) / maximum;
            let (start, width) = match region.source {
                None => (0, size),
                Some(src) if axis == 0 => (
                    scale(src.pri_region_top_left_in_units_x.into()),
                    scale(u128::from(src.pri_region_width_in_units_minus1) + 1),
                ),
                Some(src) => (
                    scale(src.pri_region_top_left_in_units_y.into()),
                    scale(u128::from(src.pri_region_height_in_units_minus1) + 1),
                ),
            };
            if !start.is_multiple_of(sub) || !width.is_multiple_of(sub) || start + width > size {
                return Err("PRI source outside cropped picture or not chroma aligned");
            }
            if let (Some(target), Some(position)) = (info.target, region.target) {
                let (origin, dimension) = if axis == 0 {
                    (
                        position.pri_target_region_top_left_in_units_x,
                        target.pri_target_pic_width_minus1,
                    )
                } else {
                    (
                        position.pri_target_region_top_left_in_units_y,
                        target.pri_target_pic_height_minus1,
                    )
                };
                let origin = u128::from(origin) * unit;
                // (156)–(157). Round only after scaling and dividing by
                // the chroma step. A rounded extent can be zero.
                let numerator = width * u128::from(num) * maximum;
                let denominator = u128::from(den) * current * sub;
                let extent = ((numerator + denominator / 2) / denominator) * sub;
                if !origin.is_multiple_of(sub) || origin + extent > u128::from(dimension) + 1 {
                    return Err("PRI resampled region outside target or not chroma aligned");
                }
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packed_regions_cvs_tracks_format_before_and_after_the_first_group() {
        let ten = (VvcChromaFormat::Yuv420, 10);
        let mut history = Formats::default();
        history.observe(0, ten).unwrap();
        history.observe(8, (VvcChromaFormat::Yuv444, 10)).unwrap();
        history.observe(9, (VvcChromaFormat::Yuv420, 8)).unwrap();
        // Both observations precede PRI. An unrelated layer is unconstrained.
        assert!(history.associate(1 | (1 << 8)).is_err());
        assert!(history.associate(1 | (1 << 9)).is_err());
        history.associate(1 | 4).unwrap();
        let mut next = history.clone();
        next.associate(4 | 16).unwrap();
        assert!(next.observe(4, (VvcChromaFormat::Yuv422, 10)).is_err());
        // Only the trial branch joined layers 0 and 4 transitively via 2.
        history.observe(4, (VvcChromaFormat::Yuv422, 10)).unwrap();
        history.observe(2, ten).unwrap();
        assert!(history.observe(2, (VvcChromaFormat::Yuv420, 12)).is_err());
        let mut fresh = Formats::default();
        fresh.observe(2, (VvcChromaFormat::Yuv420, 12)).unwrap();
        fresh.associate(1 | 4).unwrap();
    }
}
