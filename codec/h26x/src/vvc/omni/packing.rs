use super::super::prefix::{VvcGuardBandType, VvcPackingType};
use std::{collections::BTreeMap, sync::Arc};
use wire_codec::{BitCursor, FieldSpec, WireCodecError, WireCodecResult, WireSchema};

// Table 13. All rotations are counterclockwise and precede mirroring.
geometry_codes!(
    VvcRegionTransform,
    "h274.rwp_transform_type",
    "8.15.5.2",
    0 => Identity,
    1 => MirrorHorizontal,
    2 => Rotate180,
    3 => Rotate180MirrorHorizontal,
    4 => Rotate90MirrorHorizontal,
    5 => Rotate90,
    6 => Rotate270MirrorHorizontal,
    7 => Rotate270,
);

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name="regionwise_packing",spec=media_standards::H274_V4,syntax="8.15.5.1",semantics="8.15.5.2",
 reference(spec=media_standards::H266_V4,clause="Annex D.12.5",role=semantics))]
#[wire_transient(rwp_cancel_flag, domain = Flag, doc = "Cancels the previous region-wise packing.")]
#[wire_transient(rwp_num_packed_regions, domain = Numeric, doc = "Number of coded region descriptors.")]
pub struct VvcRegionWisePacking {
    /// Persists in output order beyond this picture.
    #[wire(domain = Flag)]
    pub rwp_persistence_flag: bool,
    /// Each descriptor applies separately to both constituent pictures.
    #[wire(domain = Flag)]
    pub rwp_constituent_picture_matching_flag: bool,
    /// Ignored on input.
    #[wire(domain = Reserved)]
    pub rwp_reserved_zero_5bits: u8,
    /// Width in relative projected picture sample units.
    #[wire(domain = Numeric)]
    pub rwp_proj_picture_width: u32,
    /// Height in relative projected picture sample units.
    #[wire(domain = Numeric)]
    pub rwp_proj_picture_height: u32,
    /// Width in relative region-wise packed picture sample units.
    #[wire(domain = Numeric)]
    pub rwp_packed_picture_width: u16,
    /// Height in relative region-wise packed picture sample units.
    #[wire(domain = Numeric)]
    pub rwp_packed_picture_height: u16,
    /// Descriptors in coded order, before stereo replication.
    #[wire(domain = Structure)]
    pub regions: Box<[VvcPackedRegion]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "packed_region", spec = media_standards::H274_V4,syntax = "8.15.5.1",semantics = "8.15.5.2")]
#[wire_transient(rwp_guard_band_flag, domain = Flag, doc = "This region has guard bands.")]
pub struct VvcPackedRegion {
    /// Ignored on input.
    #[wire(domain = Reserved)]
    pub rwp_reserved_zero_4bits: u8,
    /// Packed-to-projected transform in Table 13.
    #[wire(values = VvcRegionTransform)]
    pub rwp_transform_type: VvcRegionTransform,
    /// Projected region width, before seam wrapping.
    #[wire(domain = Numeric)]
    pub rwp_proj_region_width: u32,
    /// Projected region height.
    #[wire(domain = Numeric)]
    pub rwp_proj_region_height: u32,
    /// First row of the projected region.
    #[wire(domain = Numeric)]
    pub rwp_proj_region_top: u32,
    /// First column of the projected region.
    #[wire(domain = Numeric)]
    pub rwp_proj_region_left: u32,
    /// Packed region width without guard bands.
    #[wire(domain = Numeric)]
    pub rwp_packed_region_width: u16,
    /// Packed region height without guard bands.
    #[wire(domain = Numeric)]
    pub rwp_packed_region_height: u16,
    /// First row of the packed region.
    #[wire(domain = Numeric)]
    pub rwp_packed_region_top: u16,
    /// First column of the packed region.
    #[wire(domain = Numeric)]
    pub rwp_packed_region_left: u16,
    /// Additional guard bands in relative packed picture units.
    #[wire(domain = Structure)]
    pub guard_band: Option<VvcRegionGuardBand>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name = "region_guard_band", spec = media_standards::H274_V4,syntax = "8.15.5.1",semantics = "8.15.5.2")]
#[wire_scope(edge, doc = "Left, right, top or bottom guard band.")]
pub struct VvcRegionGuardBand {
    /// Width to the left of the region.
    #[wire(domain = Numeric)]
    pub rwp_left_guard_band_width: u8,
    /// Width to the right of the region.
    #[wire(domain = Numeric)]
    pub rwp_right_guard_band_width: u8,
    /// Height above the region.
    #[wire(domain = Numeric)]
    pub rwp_top_guard_band_height: u8,
    /// Height below the region.
    #[wire(domain = Numeric)]
    pub rwp_bottom_guard_band_height: u8,
    /// Guard samples are not used for inter prediction.
    #[wire(domain = Flag)]
    pub rwp_guard_band_not_used_for_pred_flag: bool,
    /// Content at left, right, top and bottom edges, in that order.
    #[wire(values = VvcGuardBandType)]
    pub rwp_guard_band_type: [VvcGuardBandType; 4],
    /// Ignored on input.
    #[wire(domain = Reserved)]
    pub rwp_guard_band_reserved_zero_3bits: u8,
}

impl VvcRegionWisePacking {
    pub(in crate::vvc) fn decode(b: &mut impl BitCursor) -> WireCodecResult<Option<Arc<Self>>> {
        let f = Self::F;
        if b.bit(f.rwp_cancel_flag)? {
            return Ok(None);
        }
        let rwp_persistence_flag = b.bit(f.rwp_persistence_flag)?;
        let rwp_constituent_picture_matching_flag =
            b.bit(f.rwp_constituent_picture_matching_flag)?;
        let rwp_reserved_zero_5bits = b.u8_bits(f.rwp_reserved_zero_5bits, 5)?;
        let count = b.try_map_bits(f.rwp_num_packed_regions, 8, |v| {
            if v == 0 {
                Err(WireCodecError::InvalidData("empty packed region list"))
            } else {
                Ok(v as u32)
            }
        })?;
        let mut picture = Self {
            rwp_persistence_flag,
            rwp_constituent_picture_matching_flag,
            rwp_reserved_zero_5bits,
            rwp_proj_picture_width: super::positive(b, f.rwp_proj_picture_width, u32::MAX)?,
            rwp_proj_picture_height: super::positive(b, f.rwp_proj_picture_height, u32::MAX)?,
            rwp_packed_picture_width: positive16(b, f.rwp_packed_picture_width, u16::MAX)?,
            rwp_packed_picture_height: positive16(b, f.rwp_packed_picture_height, u16::MAX)?,
            regions: Box::default(),
        };
        // The count is u(8). Grow only for complete descriptors.
        let mut regions = Vec::new();
        for i in 0..count {
            regions.push(b.scope_indexed(f.regions, i, |b| VvcPackedRegion::decode(b, &picture))?);
        }
        picture.regions = regions.into_boxed_slice();
        if rwp_constituent_picture_matching_flag {
            // Neither arrangement may be assumed at NAL read time. Reject
            // only if no possible arrangement satisfies the derived bounds.
            if !picture.supports_layout(Some(VvcPackingType::SideBySide))
                && !picture.supports_layout(Some(VvcPackingType::TopBottom))
            {
                return Err(b.field_error(
                    f.regions,
                    WireCodecError::InvalidData("no valid RWP constituent layout"),
                ));
            }
        } else if overlaps(&picture.regions, None) {
            return Err(b.field_error(
                f.regions,
                WireCodecError::InvalidData("overlapping packed regions or guard bands"),
            ));
        }
        Ok(Some(Arc::new(picture)))
    }

    /// §8.15.5.2 bounds for the applicable frame packing (without
    /// quincunx sampling). None denotes no applicable arrangement.
    /// The layer's SPS and cropped grid are checked separately.
    pub fn supports_layout(&self, arrangement: Option<VvcPackingType>) -> bool {
        let duplicate = self.rwp_constituent_picture_matching_flag;
        // §5.2 integer division. The second part also ends at twice
        // the truncated half, not the nominal edge of an odd picture.
        let within = |origin: u32, extent: u32, half: u32| {
            let limit = if duplicate || origin < half {
                half
            } else {
                half * 2
            };
            origin.checked_add(extent).is_some_and(|end| end <= limit)
        };
        let shift = match arrangement {
            Some(VvcPackingType::SideBySide) => {
                let packed = self.rwp_packed_picture_width / 2;
                let proj = self.rwp_proj_picture_width;
                // Horizontal wrap is legal. Only the translated left
                // coordinate has a further limit in the projected grid.
                if self.regions.iter().any(|r| {
                    !within(
                        r.rwp_packed_region_left.into(),
                        r.rwp_packed_region_width.into(),
                        packed.into(),
                    ) || duplicate && r.rwp_proj_region_left >= proj - proj / 2
                }) {
                    return false;
                }
                (packed, 0)
            }
            Some(VvcPackingType::TopBottom) => {
                let packed = self.rwp_packed_picture_height / 2;
                let proj = self.rwp_proj_picture_height / 2;
                if self.regions.iter().any(|r| {
                    !within(
                        r.rwp_packed_region_top.into(),
                        r.rwp_packed_region_height.into(),
                        packed.into(),
                    ) || !within(r.rwp_proj_region_top, r.rwp_proj_region_height, proj)
                }) {
                    return false;
                }
                (0, packed)
            }
            _ => return !duplicate,
        };
        !duplicate || !overlaps(&self.regions, Some(shift))
    }

    pub(in crate::vvc) fn detail_bytes(&self) -> usize {
        super::arc_bytes(self, &self.regions)
    }
}

fn positive16(b: &mut impl BitCursor, field: FieldSpec, max: u16) -> WireCodecResult<u16> {
    b.try_map_bits(field, 16, |v| {
        (1..=max)
            .contains(&(v as u16))
            .then_some(v as u16)
            .ok_or(WireCodecError::InvalidData("packed dimension out of range"))
    })
}

fn origin(b: &mut impl BitCursor, field: FieldSpec, bits: u32, max: u32) -> WireCodecResult<u32> {
    b.try_map_bits(field, bits, |v| {
        (v <= u64::from(max))
            .then_some(v as u32)
            .ok_or(WireCodecError::InvalidData(
                "region coordinate out of range",
            ))
    })
}

impl VvcPackedRegion {
    fn decode(b: &mut impl BitCursor, p: &VvcRegionWisePacking) -> WireCodecResult<Self> {
        let f = Self::F;
        let rwp_reserved_zero_4bits = b.u8_bits(f.rwp_reserved_zero_4bits, 4)?;
        let rwp_transform_type = b.try_map_bits(f.rwp_transform_type, 3, |v| {
            VvcRegionTransform::try_from(v as u8)
        })?;
        let guarded = b.bit(f.rwp_guard_band_flag)?;
        let rwp_proj_region_width =
            super::positive(b, f.rwp_proj_region_width, p.rwp_proj_picture_width)?;
        // §8.15.5.2 explicitly bounds ProjRegionHeight by both heights.
        let rwp_proj_region_height = super::positive(
            b,
            f.rwp_proj_region_height,
            p.rwp_proj_picture_height
                .min(u32::from(p.rwp_packed_picture_height)),
        )?;
        let rwp_proj_region_top = origin(
            b,
            f.rwp_proj_region_top,
            32,
            p.rwp_proj_picture_height - rwp_proj_region_height,
        )?;
        // §8.15.1.5 allows horizontal wrap at the projected seam.
        let rwp_proj_region_left =
            origin(b, f.rwp_proj_region_left, 32, p.rwp_proj_picture_width - 1)?;
        let rwp_packed_region_width =
            positive16(b, f.rwp_packed_region_width, p.rwp_packed_picture_width)?;
        let rwp_packed_region_height =
            positive16(b, f.rwp_packed_region_height, p.rwp_packed_picture_height)?;
        let rwp_packed_region_top = origin(
            b,
            f.rwp_packed_region_top,
            16,
            u32::from(p.rwp_packed_picture_height - rwp_packed_region_height),
        )? as u16;
        let rwp_packed_region_left = origin(
            b,
            f.rwp_packed_region_left,
            16,
            u32::from(p.rwp_packed_picture_width - rwp_packed_region_width),
        )? as u16;
        let guard_band = if guarded {
            Some(b.scope(f.guard_band, VvcRegionGuardBand::decode)?)
        } else {
            None
        };
        Ok(Self {
            rwp_reserved_zero_4bits,
            rwp_transform_type,
            rwp_proj_region_width,
            rwp_proj_region_height,
            rwp_proj_region_top,
            rwp_proj_region_left,
            rwp_packed_region_width,
            rwp_packed_region_height,
            rwp_packed_region_top,
            rwp_packed_region_left,
            guard_band,
        })
    }
}

impl VvcRegionGuardBand {
    fn decode(b: &mut impl BitCursor) -> WireCodecResult<Self> {
        let f = Self::F;
        let left = b.u8_bits(f.rwp_left_guard_band_width, 8)?;
        let right = b.u8_bits(f.rwp_right_guard_band_width, 8)?;
        let top = b.u8_bits(f.rwp_top_guard_band_height, 8)?;
        let bottom = b.try_map_bits(f.rwp_bottom_guard_band_height, 8, |v| {
            if left == 0 && right == 0 && top == 0 && v == 0 {
                Err(WireCodecError::InvalidData("empty packed guard bands"))
            } else {
                Ok(v as u8)
            }
        })?;
        let unused = b.bit(f.rwp_guard_band_not_used_for_pred_flag)?;
        let mut kinds = [VvcGuardBandType::Unspecified; 4];
        for (j, kind) in kinds.iter_mut().enumerate() {
            *kind = b.scope_indexed(f.edge, j as u32, |b| {
                b.try_map_bits(f.rwp_guard_band_type, 3, |v| {
                    let value = VvcGuardBandType::try_from(v as u8)?;
                    if !unused && value == VvcGuardBandType::Unspecified {
                        return Err(WireCodecError::InvalidData(
                            "unspecified predictive guard band",
                        ));
                    }
                    Ok(value)
                })
            })?;
        }
        Ok(Self {
            rwp_left_guard_band_width: left,
            rwp_right_guard_band_width: right,
            rwp_top_guard_band_height: top,
            rwp_bottom_guard_band_height: bottom,
            rwp_guard_band_not_used_for_pred_flag: unused,
            rwp_guard_band_type: kinds,
            rwp_guard_band_reserved_zero_3bits: b
                .u8_bits(f.rwp_guard_band_reserved_zero_3bits, 3)?,
        })
    }
}

// §8.15.5.2 disallows overlap of packed regions and their guard bands.
// Sweep at most 2 × 255 × 2 edges, closing before opening on a shared boundary.
// The active intervals are disjoint until the first conflict, so checking
// the last interval starting before the new bottom is sufficient.
fn overlaps(regions: &[VvcPackedRegion], replica: Option<(u16, u16)>) -> bool {
    if replica.is_none() && regions.len() < 2 {
        return false;
    }
    let mut edges = Vec::with_capacity(2 * regions.len() * (1 + usize::from(replica.is_some())));
    for region in regions {
        let mut left = i32::from(region.rwp_packed_region_left);
        let mut right = left + i32::from(region.rwp_packed_region_width);
        let mut top = i32::from(region.rwp_packed_region_top);
        let mut bottom = top + i32::from(region.rwp_packed_region_height);
        if let Some(g) = region.guard_band {
            left -= i32::from(g.rwp_left_guard_band_width);
            right += i32::from(g.rwp_right_guard_band_width);
            top -= i32::from(g.rwp_top_guard_band_height);
            bottom += i32::from(g.rwp_bottom_guard_band_height);
        }
        edges.push((left, true, top, bottom));
        edges.push((right, false, top, bottom));
        if let Some((x, y)) = replica {
            let (x, y) = (i32::from(x), i32::from(y));
            edges.push((left + x, true, top + y, bottom + y));
            edges.push((right + x, false, top + y, bottom + y));
        }
    }
    edges.sort_unstable();
    let mut active = BTreeMap::new();
    for (_, start, top, bottom) in edges {
        if !start {
            active.remove(&top);
        } else if active
            .range(..bottom)
            .next_back()
            .is_some_and(|(_, end)| *end > top)
        {
            return true;
        } else {
            active.insert(top, bottom);
        }
    }
    false
}
