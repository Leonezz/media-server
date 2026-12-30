//! H.274 §8.39, mapped by H.266 D.12.20. Source sample positions and
//! target extents require the referenced, cropped picture of each layer.
use super::{
    MAX_SEI_DETAIL_HEAP_BYTES, VvcDisplayUpdate, VvcSeiMessages, VvcSeiPayload,
    nesting::MAX_LAYER_ID,
};
use crate::{SeiData, SeiPayload};
use std::sync::Arc;
use wire_codec::{BitCursor, FieldSpec, WireCodecError, WireCodecResult, WireSchema};

const MAX_REGIONS: usize = 256;
const MAX_REGION_IDS: usize = 1024;
const LAYER_CODES: u64 = 64;

#[derive(Clone, Debug, PartialEq, Eq, WireSchema)]
#[wire(name="packed_regions_info",spec=media_standards::H274_V4,syntax="8.39.1",semantics="8.39.2",
 reference(spec=media_standards::H266_V4,clause="Annex D.12.20",role=semantics))]
#[wire_transient(
    pri_cancel_flag,
    domain = Flag,
    doc = "Cancel an earlier persistent PRI in this CLVS."
)]
#[wire_transient(pri_num_regions_minus1, domain = Numeric, doc = "Number of regions minus one.")]
#[wire_transient(
    pri_multilayer_flag,
    domain = Flag,
    doc = "Layer identifiers and whole-layer flags are explicit."
)]
#[wire_transient(pri_region_id_present_flag, domain = Flag, doc = "Region identifiers are explicit.")]
#[wire_transient(
    pri_target_pic_params_present_flag,
    domain = Flag,
    doc = "Target picture size and region positions are explicit."
)]
#[wire_transient(
    pri_num_resampling_ratios_minus1,
    domain = Numeric,
    doc = "Number of explicit ratios. Index zero is unity."
)]
pub struct VvcPackedRegionsInfo {
    /// Applies in output order until superseded in this CLVS or the CVS ends.
    #[wire(domain = Flag)]
    pub pri_persistence_flag: bool,
    /// Scale source coordinates from maximum to current cropped dimensions.
    #[wire(domain = Flag)]
    pub pri_use_max_dimensions_flag: bool,
    /// Base-2 logarithm of the region unit size in luma samples.
    #[wire(domain = Numeric)]
    pub pri_log2_unit_size: u8,
    /// Number of bits per position and dimension minus one.
    #[wire(domain = Numeric)]
    pub pri_region_size_len_minus1: u8,
    /// Signalled dimensions for the optional reconstructed target.
    #[wire(domain = Structure)]
    pub target: Option<VvcPriTarget>,
    /// Explicit ratios only. The first entry has syntax index 1.
    #[wire(domain = Structure)]
    pub ratios: Box<[VvcPriRatio]>,
    /// Coded order, independent of region identifier.
    #[wire(domain = Structure)]
    pub regions: Box<[VvcPriRegion]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name="pri_target",spec=media_standards::H274_V4,syntax="8.39.1",semantics="8.39.2")]
pub struct VvcPriTarget {
    /// Target width in luma samples minus one.
    #[wire(domain = Numeric)]
    pub pri_target_pic_width_minus1: u16,
    /// Target height in luma samples minus one.
    #[wire(domain = Numeric)]
    pub pri_target_pic_height_minus1: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name="pri_ratio",spec=media_standards::H274_V4,syntax="8.39.1",semantics="8.39.2")]
#[wire_transient(
    pri_fixed_aspect_ratio_flag,
    domain = Flag,
    doc = "Infer the vertical ratio from the horizontal ratio."
)]
pub struct VvcPriRatio {
    /// Horizontal numerator minus one.
    #[wire(domain = Numeric)]
    pub pri_resampling_width_num_minus1: u16,
    /// Horizontal denominator minus one.
    #[wire(domain = Numeric)]
    pub pri_resampling_width_denom_minus1: u16,
    /// Vertical numerator minus one, inferred from the width when absent.
    #[wire(domain = Numeric)]
    pub pri_resampling_height_num_minus1: Option<u16>,
    /// Vertical denominator minus one, inferred from the width when absent.
    #[wire(domain = Numeric)]
    pub pri_resampling_height_denom_minus1: Option<u16>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name="pri_region",spec=media_standards::H274_V4,syntax="8.39.1",semantics="8.39.2")]
#[wire_transient(
    pri_region_is_a_layer_flag,
    domain = Flag,
    doc = "The entire cropped layer is the source region."
)]
pub struct VvcPriRegion {
    /// Absent means the zero-based region index.
    #[wire(domain = Identifier)]
    pub pri_region_id: Option<u16>,
    /// Absent means the layer of the containing PU's VCL NAL units.
    #[wire(domain = Identifier)]
    pub pri_region_layer_id: Option<u8>,
    /// Absent means the whole cropped layer.
    #[wire(domain = Structure)]
    pub source: Option<VvcPriRectangle>,
    /// Absent means index zero (unity).
    #[wire(domain = Identifier)]
    pub pri_resampling_ratio_idx: Option<u8>,
    /// Position in the optional reconstructed target.
    #[wire(domain = Structure)]
    pub target: Option<VvcPriOrigin>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name="pri_rectangle",spec=media_standards::H274_V4,syntax="8.39.1",semantics="8.39.2")]
pub struct VvcPriRectangle {
    /// Source column in region units.
    #[wire(domain = Numeric)]
    pub pri_region_top_left_in_units_x: u16,
    /// Source row in region units.
    #[wire(domain = Numeric)]
    pub pri_region_top_left_in_units_y: u16,
    /// Source width in region units minus one.
    #[wire(domain = Numeric)]
    pub pri_region_width_in_units_minus1: u16,
    /// Source height in region units minus one.
    #[wire(domain = Numeric)]
    pub pri_region_height_in_units_minus1: u16,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, WireSchema)]
#[wire(name="pri_origin",spec=media_standards::H274_V4,syntax="8.39.1",semantics="8.39.2")]
pub struct VvcPriOrigin {
    /// Target column in region units.
    #[wire(domain = Numeric)]
    pub pri_target_region_top_left_in_units_x: u16,
    /// Target row in region units.
    #[wire(domain = Numeric)]
    pub pri_target_region_top_left_in_units_y: u16,
}

impl VvcPriRatio {
    fn decode(b: &mut impl BitCursor, target: bool) -> WireCodecResult<Self> {
        let f = Self::F;
        let (x, y) = ratio(
            b,
            f.pri_resampling_width_num_minus1,
            f.pri_resampling_width_denom_minus1,
            target,
        )?;
        let height = (!b.bit(f.pri_fixed_aspect_ratio_flag)?)
            .then(|| {
                ratio(
                    b,
                    f.pri_resampling_height_num_minus1,
                    f.pri_resampling_height_denom_minus1,
                    target,
                )
            })
            .transpose()?;
        Ok(Self {
            pri_resampling_width_num_minus1: x,
            pri_resampling_width_denom_minus1: y,
            pri_resampling_height_num_minus1: height.map(|v| v.0),
            pri_resampling_height_denom_minus1: height.map(|v| v.1),
        })
    }
}

fn ratio(
    b: &mut impl BitCursor,
    num: FieldSpec,
    den: FieldSpec,
    target: bool,
) -> WireCodecResult<(u16, u16)> {
    let word = |v| {
        u16::try_from(v).map_err(|_| WireCodecError::InvalidData("PRI ratio field exceeds 65535"))
    };
    let numerator = b.try_map_ue(num, word)?;
    let denominator = b.try_map_ue(den, |v| {
        let denominator = word(v)?;
        let (a, b) = (u32::from(numerator) + 1, u32::from(denominator) + 1);
        if target && (a > 16 * b || b > 16 * a) {
            return Err(WireCodecError::InvalidData(
                "PRI target ratio outside 1/16 to 16",
            ));
        }
        Ok(denominator)
    })?;
    Ok((numerator, denominator))
}

struct RegionReader {
    ids: bool,
    layers: bool,
    bits: u32,
    unit: u32,
    ratios: u32,
    target: Option<VvcPriTarget>,
    seen: [u64; MAX_REGION_IDS / 64],
}

impl RegionReader {
    fn decode(&mut self, b: &mut impl BitCursor) -> WireCodecResult<VvcPriRegion> {
        let f = VvcPriRegion::F;
        let pri_region_id = self
            .ids
            .then(|| {
                b.try_map_ue(f.pri_region_id, |v| {
                    if v >= MAX_REGION_IDS as u64 {
                        return Err(WireCodecError::InvalidData("PRI region ID exceeds 1023"));
                    }
                    let word = &mut self.seen[v as usize / 64];
                    let bit = 1u64 << (v % 64);
                    if *word & bit != 0 {
                        return Err(WireCodecError::InvalidData("duplicate PRI region ID"));
                    }
                    *word |= bit;
                    Ok(v as u16)
                })
            })
            .transpose()?;
        let pri_region_layer_id = self
            .layers
            .then(|| {
                b.try_map_ue(f.pri_region_layer_id, |v| {
                    (v < LAYER_CODES)
                        .then_some(v as u8)
                        .ok_or(WireCodecError::InvalidData("PRI layer ID exceeds 63"))
                })
            })
            .transpose()?;
        let source = if self.layers && b.bit(f.pri_region_is_a_layer_flag)? {
            None
        } else {
            let s = VvcPriRectangle::F;
            Some(b.scope(f.source, |b| {
                Ok::<_, WireCodecError>(VvcPriRectangle {
                    pri_region_top_left_in_units_x: b
                        .u16_bits(s.pri_region_top_left_in_units_x, self.bits)?,
                    pri_region_top_left_in_units_y: b
                        .u16_bits(s.pri_region_top_left_in_units_y, self.bits)?,
                    pri_region_width_in_units_minus1: b
                        .u16_bits(s.pri_region_width_in_units_minus1, self.bits)?,
                    pri_region_height_in_units_minus1: b
                        .u16_bits(s.pri_region_height_in_units_minus1, self.bits)?,
                })
            })?)
        };
        let pri_resampling_ratio_idx = (self.ratios != 0)
            .then(|| {
                b.try_map_bits(f.pri_resampling_ratio_idx, self.ratios.ilog2() + 1, |v| {
                    (v <= u64::from(self.ratios))
                        .then_some(v as u8)
                        .ok_or(WireCodecError::InvalidData("invalid PRI ratio index"))
                })
            })
            .transpose()?;
        let target = self
            .target
            .map(|pic| {
                b.scope(f.target, |b| {
                    let t = VvcPriOrigin::F;
                    // Even before picture binding a non-negative target extent cannot
                    // fit if the origin is beyond the edge. A rounded extent may be 0.
                    let unit = self.unit;
                    let fits = |limit: u16| {
                        move |v: u64| {
                            (v * u64::from(unit) <= u64::from(limit) + 1)
                                .then_some(v as u16)
                                .ok_or(WireCodecError::InvalidData("PRI origin outside target"))
                        }
                    };
                    Ok::<_, WireCodecError>(VvcPriOrigin {
                        pri_target_region_top_left_in_units_x: b.try_map_bits(
                            t.pri_target_region_top_left_in_units_x,
                            self.bits,
                            fits(pic.pri_target_pic_width_minus1),
                        )?,
                        pri_target_region_top_left_in_units_y: b.try_map_bits(
                            t.pri_target_region_top_left_in_units_y,
                            self.bits,
                            fits(pic.pri_target_pic_height_minus1),
                        )?,
                    })
                })
            })
            .transpose()?;
        Ok(VvcPriRegion {
            pri_region_id,
            pri_region_layer_id,
            source,
            pri_resampling_ratio_idx,
            target,
        })
    }
}

impl VvcPackedRegionsInfo {
    pub const PAYLOAD_TYPE: u32 = 226;

    /// D.12.20 requires the decoder to discard the entire message if any
    /// listed layer is reserved, even when other region layers are usable.
    pub fn ignored(&self) -> bool {
        self.regions
            .iter()
            .any(|r| r.pri_region_layer_id.is_some_and(|id| id > MAX_LAYER_ID))
    }

    /// Bit mask of ListOfPriAssociatedLayers. The caller supplies the VCL
    /// layer of the containing PU, which may differ from the NAL header.
    pub fn associated_layers(&self, pu_layer_id: u8) -> u64 {
        self.regions.iter().fold(0, |mask, r| {
            mask | 1u64
                .checked_shl(u32::from(r.pri_region_layer_id.unwrap_or(pu_layer_id)))
                .unwrap_or(0)
        })
    }

    /// Horizontal and vertical (numerator, denominator) in equations 156–157.
    pub fn resampling_ratio(&self, index: u8) -> Option<[(u32, u32); 2]> {
        if index == 0 {
            return Some([(1, 1); 2]);
        }
        let r = self.ratios.get(usize::from(index - 1))?;
        let x = r.pri_resampling_width_num_minus1;
        let y = r.pri_resampling_width_denom_minus1;
        Some([
            (u32::from(x) + 1, u32::from(y) + 1),
            (
                u32::from(r.pri_resampling_height_num_minus1.unwrap_or(x)) + 1,
                u32::from(r.pri_resampling_height_denom_minus1.unwrap_or(y)) + 1,
            ),
        ])
    }

    pub(super) fn detail_bytes(&self) -> usize {
        2 * size_of::<usize>()
            + size_of::<Self>()
            + size_of_val(&*self.ratios)
            + size_of_val(&*self.regions)
    }

    pub(super) fn decode(b: &mut impl BitCursor) -> WireCodecResult<Option<Arc<Self>>> {
        let f = Self::F;
        if b.bit(f.pri_cancel_flag)? {
            return Ok(None);
        }
        let pri_persistence_flag = b.bit(f.pri_persistence_flag)?;
        let count = b.try_map_ue(f.pri_num_regions_minus1, |v| {
            (v < MAX_REGIONS as u64)
                .then(|| v as u32 + 1)
                .ok_or(WireCodecError::InvalidData("PRI has more than 256 regions"))
        })?;
        let layers = b.bit(f.pri_multilayer_flag)?;
        let pri_use_max_dimensions_flag = b.bit(f.pri_use_max_dimensions_flag)?;
        let pri_log2_unit_size = b.u8_bits(f.pri_log2_unit_size, 4)?;
        let pri_region_size_len_minus1 = b.u8_bits(f.pri_region_size_len_minus1, 4)?;
        let ids = b.bit(f.pri_region_id_present_flag)?;
        let target = b
            .bit(f.pri_target_pic_params_present_flag)?
            .then(|| {
                b.scope(f.target, |b| {
                    let t = VvcPriTarget::F;
                    Ok::<_, WireCodecError>(VvcPriTarget {
                        pri_target_pic_width_minus1: b
                            .u16_bits(t.pri_target_pic_width_minus1, 16)?,
                        pri_target_pic_height_minus1: b
                            .u16_bits(t.pri_target_pic_height_minus1, 16)?,
                    })
                })
            })
            .transpose()?;
        let n = b.try_map_ue(f.pri_num_resampling_ratios_minus1, |v| {
            (v < u64::from(count))
                .then_some(v as u32)
                .ok_or(WireCodecError::InvalidData("more PRI ratios than regions"))
        })?;
        let mut ratios = Vec::with_capacity(n as usize);
        for i in 1..=n {
            ratios
                .push(b.scope_indexed(f.ratios, i, |b| VvcPriRatio::decode(b, target.is_some()))?);
        }
        let mut reader = RegionReader {
            ids,
            layers,
            bits: u32::from(pri_region_size_len_minus1) + 1,
            unit: 1 << pri_log2_unit_size,
            ratios: n,
            target,
            seen: [0; MAX_REGION_IDS / 64],
        };
        let mut regions = Vec::with_capacity(count as usize);
        for i in 0..count {
            regions.push(b.scope_indexed(f.regions, i, |b| reader.decode(b))?);
        }
        Ok(Some(Arc::new(Self {
            pri_persistence_flag,
            pri_use_max_dimensions_flag,
            pri_log2_unit_size,
            pri_region_size_len_minus1,
            target,
            ratios: ratios.into_boxed_slice(),
            regions: regions.into_boxed_slice(),
        })))
    }
}

// §8.39.2 requires all messages in a PU to be identical. Share consecutive
// tables even across wrapper boundaries. Also budget non-identical tables
// before AU validation has had a chance to detect a conflicting declaration.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Omitted {
    pub(super) entries: Vec<(u32, Option<Arc<VvcPackedRegionsInfo>>)>,
    bytes: usize,
}

impl Omitted {
    pub(super) fn heap_bytes(&self) -> usize {
        size_of::<Self>() + super::buffer_bytes(&self.entries) + self.bytes
    }

    pub(super) fn check_budget(&self) -> WireCodecResult<()> {
        if self.bytes > MAX_SEI_DETAIL_HEAP_BYTES {
            return Err(WireCodecError::LengthOverflow {
                value: self.bytes,
                max: MAX_SEI_DETAIL_HEAP_BYTES,
            });
        }
        Ok(())
    }
}

impl VvcSeiMessages {
    pub(super) fn keep_pri(&mut self, offset: u32, info: &Option<Arc<VvcPackedRegionsInfo>>) {
        if info.as_ref().is_some_and(|p| p.ignored()) {
            return;
        }
        let omitted = self.omitted_pri.get_or_insert_with(Default::default);
        if omitted.bytes > MAX_SEI_DETAIL_HEAP_BYTES {
            return;
        }
        let entry = if let Some((_, last)) = omitted.entries.last()
            && last == info
        {
            last.clone()
        } else {
            omitted.bytes += info.as_ref().map_or(0, |p| p.detail_bytes());
            if omitted.bytes > MAX_SEI_DETAIL_HEAP_BYTES {
                return;
            }
            info.clone()
        };
        omitted.entries.push((offset, entry));
    }

    /// An applicable PRI payload by logical RBSP offset, including nested
    /// and omitted messages. Ignored or invalid messages are not updates.
    pub fn packed_regions_at(
        &self,
        header: SeiPayload,
        offset: u32,
    ) -> Option<VvcDisplayUpdate<&Arc<VvcPackedRegionsInfo>>> {
        if header.kind != VvcPackedRegionsInfo::PAYLOAD_TYPE {
            return None;
        }
        let update = |v| {
            Some(match v {
                Some(info) => VvcDisplayUpdate::Signalled(info),
                None => VvcDisplayUpdate::Cancelled,
            })
        };
        self.signal_at(
            offset,
            |list| {
                let entries = &list.omitted_pri.as_ref()?.entries;
                let i = entries.binary_search_by_key(&offset, |v| v.0).ok()?;
                update(entries[i].1.as_ref())
            },
            |data| match data {
                SeiData::Codec(VvcSeiPayload::PackedRegionsInfo(info))
                    if !info.as_ref().is_some_and(|v| v.ignored()) =>
                {
                    update(info.as_ref())
                }
                _ => None,
            },
        )
    }
}
