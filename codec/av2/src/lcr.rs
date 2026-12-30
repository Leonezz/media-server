//! AV2 §§5.8 and 6.8 layer configuration records.
//! A global record indexes its descriptions by the set bits of the extended
//! layer map. A local record belongs to the extended layer in its OBU header.

mod codes;
mod context;
mod selection;
mod validation;
mod xlayer;

use std::ops::Range;

pub use codes::*;
pub use context::Av2LayerContext;
pub(crate) use context::MultistreamConfig;
pub use selection::{Av2LayerRoleConflict, Av2LayerSelection, Av2LayerSource};
use wire_codec::{BitCursor, ByteCursor, FieldSpec, StructSchema, WireInspectWith, WireSchema};
use xlayer::Atlas;
pub use xlayer::*;

use crate::{
    errors::{Av2CodecError, Av2CodecResult},
    obu::{Av2Obu, Av2ObuHeader, Av2ObuType, GLOBAL_XLAYER_ID, MAX_LEB128_BYTES},
    seq::{Av2Level, Av2Profile, MAX_NUM_MLAYERS},
};

// §§5.8.2, 5.8.5–9. Each UVLC occupies at most 63 bits. There are at most
// eight in a representation and two per embedded layer. The remaining fixed
// fields, rg(2) and alignment fit in 16 bytes plus 10 per embedded layer.
// Unknown payload extensions are outside this probe and may be much larger.
const MAX_XLAYER_BYTES: usize = 16 + 8 * 8 + MAX_NUM_MLAYERS as usize * (10 + 2 * 8);
const GLOBAL_HEADER_BYTES: usize = 7;
const PROFILE_BYTES: usize = 2;

fn map_index(map: u32, id: u8) -> Option<usize> {
    let bit = 1u32.checked_shl(id.into())?;
    (map & bit != 0).then(|| (map & (bit - 1)).count_ones() as usize)
}

fn record_id<B: BitCursor>(b: &mut B, field: FieldSpec) -> Av2CodecResult<u8> {
    b.try_map_bits(field, 3, |v| {
        if v == 0 {
            return Err(Av2CodecError::invalid(field.descriptor().name, v));
        }
        Ok(v as u8)
    })
}

/// A layer configuration and the scope selected by its OBU header.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(variant_scopes, name = "layer_config_record_obu", spec = media_standards::AV2, syntax = "5.8", semantics = "6.8")]
#[wire_scope(
    trailing_bits,
    syntax = "5.2.1",
    doc = "OBU extension flag, stop bit and padding."
)]
pub enum Av2LayerConfigurationRecord {
    /// Cross-stream configuration and optional per-stream payloads.
    #[wire(rename = "lcr_global_info")]
    Global(Av2GlobalLcr),
    /// Configuration of one extended layer.
    #[wire(rename = "lcr_local_info")]
    Local(Av2LocalLcr),
}

impl WireInspectWith<Av2ObuHeader> for Av2LayerConfigurationRecord {
    type Error = Av2CodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(c: &mut C, header: Av2ObuHeader) -> Av2CodecResult<Self> {
        header.validate()?;
        if header.obu_type != Av2ObuType::LayerConfigurationRecord {
            return Err(Av2CodecError::invalid("obu_type", header.obu_type.as_u8()));
        }
        let len = (c.remaining() as u64).saturating_add(header.encoded_len() as u64);
        if len > u64::from(u32::MAX) {
            return Err(Av2CodecError::InvalidObuSize(len));
        }
        Self::parse(c, header)
    }
}

impl Av2LayerConfigurationRecord {
    pub(crate) fn parse<C: ByteCursor>(c: &mut C, header: Av2ObuHeader) -> Av2CodecResult<Self> {
        let f = Self::F;
        let record = if header.xlayer_id() == GLOBAL_XLAYER_ID {
            Self::Global(c.scope(f.global, Av2GlobalLcr::parse)?)
        } else {
            Self::Local(c.msb_prefix::<MAX_XLAYER_BYTES, _, _, _, _>(f.local, |b| {
                Av2LocalLcr::parse(b, header.xlayer_id())
            })?)
        };
        c.msb_bits(f.trailing_bits, c.remaining(), |b| {
            Av2Obu::finish_payload(b, header.obu_type)
        })?;
        Ok(record)
    }

    /// Identifier used for selection in this record's own scope.
    pub const fn id(&self) -> u8 {
        match self {
            Self::Global(g) => g.lcr_global_config_record_id,
            Self::Local(l) => l.lcr_local_id,
        }
    }

    /// Global record identified directly or via a local record.
    pub const fn global_id(&self) -> Option<u8> {
        match self {
            Self::Global(g) => Some(g.lcr_global_config_record_id),
            Self::Local(l) if l.lcr_global_id != 0 => Some(l.lcr_global_id),
            Self::Local(_) => None,
        }
    }

    /// Explicit atlas reference in this scope, including a signalled zero.
    pub const fn atlas_id(&self) -> Option<u8> {
        match self {
            Self::Global(g) => g.lcr_global_atlas_id,
            Self::Local(l) => l.lcr_local_atlas_id,
        }
    }

    /// Profile limits for an extended layer, if signalled here.
    pub fn profile(&self, xlayer_id: u8) -> Option<&Av2LcrProfileTierLevel> {
        match self {
            Self::Global(g) => g.profile(xlayer_id),
            Self::Local(l) if l.xlayer_id == xlayer_id => {
                l.lcr_seq_profile_tier_level_info.as_ref()
            }
            Self::Local(_) => None,
        }
    }

    /// Resolve an extended layer by its actual ID, including sparse global maps.
    pub fn xlayer(&self, xlayer_id: u8) -> Option<&Av2LcrXLayerInfo> {
        match self {
            Self::Global(g) => Some(&g.payload(xlayer_id)?.lcr_xlayer_info),
            Self::Local(l) if l.xlayer_id == xlayer_id => Some(&l.lcr_xlayer_info),
            Self::Local(_) => None,
        }
    }

    pub(crate) fn retained_heap_bytes(&self) -> usize {
        match self {
            Self::Local(l) => l.lcr_xlayer_info.retained_heap_bytes(),
            Self::Global(g) => {
                g.lcr_seq_profile_tier_level_info.capacity() * size_of::<Av2LcrProfileTierLevel>()
                    + g.lcr_global_payload.capacity() * size_of::<Av2LcrGlobalPayload>()
                    + g.lcr_global_payload
                        .iter()
                        .map(|p| p.lcr_xlayer_info.retained_heap_bytes())
                        .sum::<usize>()
            }
        }
    }
}

/// Global constraints and the optional descriptions of selected extended layers.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "lcr_global_info", spec = media_standards::AV2, syntax = "5.8.1", semantics = "6.8.2")]
#[wire_scope(
    header,
    doc = "Global selection map, presence flags, purpose and atlas reference."
)]
#[wire_transient(lcr_aggregate_info_present_flag, domain = Flag, doc = "Presence of aggregate limits.")]
#[wire_transient(
    lcr_seq_profile_tier_level_info_present_flag,
    domain = Flag,
    doc = "Presence of one limit record per selected layer."
)]
#[wire_transient(
    lcr_global_payload_present_flag,
    domain = Flag,
    doc = "Presence of one bounded payload per selected layer."
)]
#[wire_transient(
    lcr_global_atlas_id_present_flag,
    domain = Flag,
    doc = "Presence of a global atlas identifier."
)]
#[wire_scope(profile, doc = "Two-byte profile, tier and level record.")]
pub struct Av2GlobalLcr {
    /// Nonzero identifier in the global namespace.
    #[wire(domain = Identifier)]
    pub lcr_global_config_record_id: u8,
    /// Bit i selects extended layer i.
    #[wire(domain = Bitmask)]
    pub lcr_xlayer_map: u32,
    /// Signals prediction maps reserved for a future version of the grammar.
    #[wire(domain = Flag)]
    pub lcr_dependent_xlayers_flag: bool,
    /// Intended application of the whole layered bitstream.
    #[wire(values = Av2LcrPurpose)]
    pub lcr_global_purpose_id: Av2LcrPurpose,
    /// Requires additional constraints on display order hints.
    #[wire(domain = Flag)]
    pub lcr_doh_constraint_flag: bool,
    /// Requires matching tile row and column boundaries across extended layers.
    #[wire(domain = Flag)]
    pub lcr_enforce_tile_alignment_flag: bool,
    /// Global atlas identifier, when explicitly present.
    #[wire(domain = Identifier)]
    pub lcr_global_atlas_id: Option<u8>,
    /// Future-use bits in the absence of a global atlas identifier.
    #[wire(domain = Reserved)]
    pub lcr_global_reserved_zero_3bits: Option<u8>,
    /// Future-use bits at the end of the global header.
    #[wire(domain = Reserved)]
    pub lcr_global_reserved_zero_5bits: u8,
    /// Aggregate limits, if signalled.
    #[wire(domain = Structure)]
    pub lcr_aggregate_info: Option<Av2LcrAggregateInfo>,
    /// Empty or one entry for each set bit in ascending order.
    #[wire(domain = Structure)]
    pub lcr_seq_profile_tier_level_info: Vec<Av2LcrProfileTierLevel>,
    /// Empty or one payload for each set bit in ascending order.
    #[wire(domain = Structure)]
    pub lcr_global_payload: Vec<Av2LcrGlobalPayload>,
}

impl Av2GlobalLcr {
    /// Selected extended layer IDs in bitstream order.
    pub fn xlayer_ids(&self) -> impl Iterator<Item = u8> + '_ {
        (0..GLOBAL_XLAYER_ID).filter(|&id| self.lcr_xlayer_map & (1 << id) != 0)
    }

    /// Profile constraints indexed by the extended layer ID.
    pub fn profile(&self, id: u8) -> Option<&Av2LcrProfileTierLevel> {
        self.lcr_seq_profile_tier_level_info
            .get(map_index(self.lcr_xlayer_map, id)?)
    }

    /// Global payload indexed by the extended layer ID.
    pub fn payload(&self, id: u8) -> Option<&Av2LcrGlobalPayload> {
        self.lcr_global_payload
            .get(map_index(self.lcr_xlayer_map, id)?)
    }

    fn parse<C: ByteCursor>(c: &mut C) -> Av2CodecResult<Self> {
        let f = Self::F;
        let total = c.remaining();
        let (mut record, aggregate, profiles, payloads) = c
            .msb_fields::<GLOBAL_HEADER_BYTES, _, _, Av2CodecError, _>(f.header, |b| {
                let lcr_global_config_record_id = record_id(b, f.lcr_global_config_record_id)?;
                let lcr_xlayer_map =
                    b.try_map_bits(f.lcr_xlayer_map, GLOBAL_XLAYER_ID.into(), |v| {
                        if v == 0 {
                            return Err(Av2CodecError::invalid("lcr_xlayer_map", v));
                        }
                        Ok(v as u32)
                    })?;
                let aggregate = b.bit(f.lcr_aggregate_info_present_flag)?;
                let profiles = b.bit(f.lcr_seq_profile_tier_level_info_present_flag)?;
                let payloads = b.bit(f.lcr_global_payload_present_flag)?;
                let lcr_dependent_xlayers_flag = b.bit(f.lcr_dependent_xlayers_flag)?;
                let atlas = b.bit(f.lcr_global_atlas_id_present_flag)?;
                let header = Self {
                    lcr_global_config_record_id,
                    lcr_xlayer_map,
                    lcr_dependent_xlayers_flag,
                    lcr_global_purpose_id: b.try_map_bits(f.lcr_global_purpose_id, 7, |v| {
                        Av2LcrPurpose::try_from(v as u8)
                    })?,
                    lcr_doh_constraint_flag: b.bit(f.lcr_doh_constraint_flag)?,
                    lcr_enforce_tile_alignment_flag: b.bit(f.lcr_enforce_tile_alignment_flag)?,
                    lcr_global_atlas_id: atlas
                        .then(|| b.u8_bits(f.lcr_global_atlas_id, 3))
                        .transpose()?,
                    lcr_global_reserved_zero_3bits: (!atlas)
                        .then(|| b.u8_bits(f.lcr_global_reserved_zero_3bits, 3))
                        .transpose()?,
                    lcr_global_reserved_zero_5bits: b
                        .u8_bits(f.lcr_global_reserved_zero_5bits, 5)?,
                    lcr_aggregate_info: None,
                    lcr_seq_profile_tier_level_info: Vec::new(),
                    lcr_global_payload: Vec::new(),
                };
                Ok((header, aggregate, profiles, payloads))
            })?;
        if aggregate {
            record.lcr_aggregate_info = Some(c.msb_fields::<PROFILE_BYTES, _, _, _, _>(
                f.lcr_aggregate_info,
                Av2LcrAggregateInfo::parse,
            )?);
        }
        let count = record.lcr_xlayer_map.count_ones() as usize;
        if profiles {
            let mut entries = Vec::with_capacity(count);
            for id in record.xlayer_ids() {
                entries.push(c.scope_indexed(
                    f.lcr_seq_profile_tier_level_info,
                    id.into(),
                    |c| {
                        c.msb_fields::<PROFILE_BYTES, _, _, _, _>(
                            f.profile,
                            Av2LcrProfileTierLevel::parse,
                        )
                    },
                )?);
            }
            record.lcr_seq_profile_tier_level_info = entries;
        }
        if payloads {
            let mut entries = Vec::with_capacity(count);
            for id in record.xlayer_ids() {
                entries.push(c.scope_indexed(f.lcr_global_payload, id.into(), |c| {
                    Av2LcrGlobalPayload::parse(c, &record, id, total)
                })?);
            }
            record.lcr_global_payload = entries;
        }
        Ok(record)
    }
}

/// Local LCR associated with the extended layer specified by the OBU header.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "lcr_local_info", spec = media_standards::AV2, syntax = "5.8.2", semantics = "6.8.3")]
#[wire_transient(
    lcr_profile_tier_level_info_present_flag,
    domain = Flag,
    doc = "Presence of profile limits."
)]
#[wire_transient(
    lcr_local_atlas_id_present_flag,
    domain = Flag,
    doc = "Presence of a local atlas identifier."
)]
pub struct Av2LocalLcr {
    /// Extended layer selected by the enclosing OBU header.
    #[wire(skip)]
    pub xlayer_id: u8,
    /// Associated global LCR, zero when no global association is made.
    #[wire(domain = Identifier)]
    pub lcr_global_id: u8,
    /// Nonzero identifier in this extended layer.
    #[wire(domain = Identifier)]
    pub lcr_local_id: u8,
    /// Explicit profile, tier and level limits.
    #[wire(domain = Structure)]
    pub lcr_seq_profile_tier_level_info: Option<Av2LcrProfileTierLevel>,
    /// Atlas referenced within this extended layer.
    #[wire(domain = Identifier)]
    pub lcr_local_atlas_id: Option<u8>,
    /// Future-use bits in the absence of a local atlas identifier.
    #[wire(domain = Reserved)]
    pub lcr_local_reserved_zero_3bits: Option<u8>,
    /// Future-use bits following the atlas selection.
    #[wire(domain = Reserved)]
    pub lcr_local_reserved_zero_5bits: u8,
    /// Description of this extended layer.
    #[wire(domain = Structure)]
    pub lcr_xlayer_info: Av2LcrXLayerInfo,
}

impl Av2LocalLcr {
    fn parse<B: BitCursor>(b: &mut B, xlayer_id: u8) -> Av2CodecResult<Self> {
        let f = Self::F;
        let lcr_global_id = b.u8_bits(f.lcr_global_id, 3)?;
        let lcr_local_id = record_id(b, f.lcr_local_id)?;
        let profile = b.bit(f.lcr_profile_tier_level_info_present_flag)?;
        let atlas = b.bit(f.lcr_local_atlas_id_present_flag)?;
        Ok(Self {
            xlayer_id,
            lcr_global_id,
            lcr_local_id,
            lcr_seq_profile_tier_level_info: profile
                .then(|| {
                    b.scope(
                        f.lcr_seq_profile_tier_level_info,
                        Av2LcrProfileTierLevel::parse,
                    )
                })
                .transpose()?,
            lcr_local_atlas_id: atlas
                .then(|| b.u8_bits(f.lcr_local_atlas_id, 3))
                .transpose()?,
            lcr_local_reserved_zero_3bits: (!atlas)
                .then(|| b.u8_bits(f.lcr_local_reserved_zero_3bits, 3))
                .transpose()?,
            lcr_local_reserved_zero_5bits: b.u8_bits(f.lcr_local_reserved_zero_5bits, 5)?,
            lcr_xlayer_info: b.scope(f.lcr_xlayer_info, |b| {
                Av2LcrXLayerInfo::parse(b, if atlas { Atlas::Local } else { Atlas::Absent })
            })?,
        })
    }
}

/// Limits for the combined set of extended layers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "lcr_aggregate_info", spec = media_standards::AV2, syntax = "5.8.3", semantics = "6.8.4")]
pub struct Av2LcrAggregateInfo {
    /// Multi-sequence configuration.
    #[wire(values = Av2LcrConfiguration)]
    pub lcr_config_idc: Av2LcrConfiguration,
    /// Aggregate level.
    #[wire(values = Av2Level)]
    pub lcr_aggregate_level_idx: Av2Level,
    /// Maximum tier, true for High.
    #[wire(values = crate::codes::Av2Tier)]
    pub lcr_max_tier_flag: bool,
    /// Maximum interoperability point.
    #[wire(values = Av2LcrInterop)]
    pub lcr_max_interop: Av2LcrInterop,
}

impl Av2LcrAggregateInfo {
    fn parse<B: BitCursor>(b: &mut B) -> Av2CodecResult<Self> {
        let f = Self::F;
        Ok(Self {
            lcr_config_idc: b.try_map_bits(f.lcr_config_idc, 6, |v| {
                Av2LcrConfiguration::try_from(v as u8)
            })?,
            lcr_aggregate_level_idx: b.try_map_bits(f.lcr_aggregate_level_idx, 5, |v| {
                Av2Level::try_from(v as u8)
            })?,
            lcr_max_tier_flag: b.bit(f.lcr_max_tier_flag)?,
            lcr_max_interop: b
                .try_map_bits(f.lcr_max_interop, 4, |v| Av2LcrInterop::try_from(v as u8))?,
        })
    }
}

/// Per-extended-layer profile, tier, level and embedded-layer limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "lcr_seq_profile_tier_level_info", spec = media_standards::AV2, syntax = "5.8.4", semantics = "6.8.5")]
pub struct Av2LcrProfileTierLevel {
    /// Maximum sequence profile identifier.
    #[wire(values = Av2Profile)]
    pub lcr_seq_profile_idc: Av2Profile,
    /// Maximum sequence level.
    #[wire(values = Av2Level)]
    pub lcr_max_level_idx: Av2Level,
    /// Whether the high tier is allowed.
    #[wire(values = crate::codes::Av2Tier)]
    pub lcr_tier_flag: bool,
    /// Maximum count of distinct embedded layers.
    #[wire(domain = Numeric)]
    pub lcr_max_mlayer_count: u8,
    /// Reserved for future use.
    #[wire(domain = Reserved)]
    pub lsptli_reserved_2bits: u8,
}

impl Av2LcrProfileTierLevel {
    fn parse<B: BitCursor>(b: &mut B) -> Av2CodecResult<Self> {
        let f = Self::F;
        Ok(Self {
            lcr_seq_profile_idc: b
                .try_map_bits(f.lcr_seq_profile_idc, 5, |v| Av2Profile::try_from(v as u8))?,
            lcr_max_level_idx: b
                .try_map_bits(f.lcr_max_level_idx, 5, |v| Av2Level::try_from(v as u8))?,
            lcr_tier_flag: b.bit(f.lcr_tier_flag)?,
            lcr_max_mlayer_count: b.try_map_bits(f.lcr_max_mlayer_count, 3, |v| {
                if v == 0 {
                    return Err(Av2CodecError::invalid("lcr_max_mlayer_count", v));
                }
                Ok(v as u8)
            })?,
            lsptli_reserved_2bits: b.u8_bits(f.lsptli_reserved_2bits, 2)?,
        })
    }
}

/// A bounded global payload for one extended layer.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "lcr_global_payload", spec = media_standards::AV2, syntax = "5.8.5", semantics = "6.8.6")]
#[wire_scope(data, doc = "Bytes bounded by the length of this global payload.")]
#[wire_scope(
    description,
    doc = "Dependency map and aligned extended layer information."
)]
pub struct Av2LcrGlobalPayload {
    /// Declared length of this extended layer payload, excluding its length prefix.
    #[wire(syntax = "5.8.1", semantics = "6.8.2", domain = Numeric)]
    pub lcr_data_size: u32,
    /// Dependencies on lower extended layer IDs, inferred zero if omitted.
    #[wire(domain = Bitmask)]
    pub lcr_num_dependent_xlayer_map: u32,
    /// Extended layer description within the payload boundary.
    #[wire(domain = Structure)]
    pub lcr_xlayer_info: Av2LcrXLayerInfo,
    /// Reserved bytes after the aligned description, relative to the OBU payload.
    #[wire(domain = Reserved)]
    pub lcr_remaining_payload_bit: Range<u32>,
}

impl Av2LcrGlobalPayload {
    fn parse<C: ByteCursor>(
        c: &mut C,
        global: &Av2GlobalLcr,
        id: u8,
        total: usize,
    ) -> Av2CodecResult<Self> {
        let f = Self::F;
        let size = c.try_map_uleb128_bounded(f.lcr_data_size, MAX_LEB128_BYTES, |v| {
            if v == 0 || v > u64::from(u32::MAX) {
                return Err(Av2CodecError::invalid("lcr_data_size", v));
            }
            Ok(v as u32)
        })?;
        let data_start = (total - c.remaining()) as u32;
        c.sub_bytes(f.data, size as usize, |c| {
            // The enclosing OBU and this child are bounded before adding either length.
            let end = data_start + size;
            let (map, info) =
                c.msb_prefix::<MAX_XLAYER_BYTES, _, _, Av2CodecError, _>(f.description, |b| {
                    let map = if global.lcr_dependent_xlayers_flag && id > 0 {
                        b.u32_bits(f.lcr_num_dependent_xlayer_map, id.into())?
                    } else {
                        0
                    };
                    let atlas = if global.lcr_global_atlas_id.is_some() {
                        Atlas::Global
                    } else {
                        Atlas::Absent
                    };
                    let info = b.scope(f.lcr_xlayer_info, |b| Av2LcrXLayerInfo::parse(b, atlas))?;
                    Ok((map, info))
                })?;
            let start = end - c.remaining() as u32;
            if c.has_remaining() {
                c.remaining_bytes(f.lcr_remaining_payload_bit);
            }
            Ok(Self {
                lcr_data_size: size,
                lcr_num_dependent_xlayer_map: map,
                lcr_xlayer_info: info,
                lcr_remaining_payload_bit: start..end,
            })
        })
    }
}
