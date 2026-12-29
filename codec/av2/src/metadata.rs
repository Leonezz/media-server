//! AV2 metadata OBU envelopes (§§5.17.1–3, 6.16.1–3).
//! All ranges are relative to the original OBU payload, excluding its header.

use std::{fmt, ops::Range};
use wire_codec::{BitCursor, ByteCursor, FieldSpec, WireCodecError, WireSchema};

pub use crate::codes::{
    Av2MetadataLayer, Av2MetadataNecessity, Av2MetadataPersistence, ReservedMetadataLayer,
    ReservedMetadataPersistence,
};
use crate::{
    errors::{Av2CodecError, Av2CodecResult},
    obu::{Av2Obu, Av2ObuHeader, Av2ObuType, GLOBAL_XLAYER_ID, MAX_LEB128_BYTES},
};

// §6.16.3 limits one group. A separate local cap below bounds aggregate
// descriptors when an input contains many maximum-size groups.
const MAX_METADATA_UNITS_PER_GROUP: u64 = 16_383;

#[derive(Debug, Default)]
pub(crate) struct MetadataBudget(usize);

impl MetadataBudget {
    pub(crate) fn charge(&mut self, obu: &Av2Obu) -> Av2CodecResult<()> {
        let count = obu.metadata().map_or(0, |m| m.units.len());
        let max = super::obu::Av2ObuStream::MAX_METADATA_UNITS;
        if count > max - self.0 {
            return Err(Av2CodecError::MetadataLimit { max });
        }
        self.0 += count;
        Ok(())
    }
}

fn leb<C: ByteCursor>(c: &mut C, field: FieldSpec, name: &'static str) -> Av2CodecResult<u32> {
    c.try_map_uleb128_bounded(field, MAX_LEB128_BYTES, |v| {
        u32::try_from(v).map_err(|_| Av2CodecError::invalid(name, v))
    })
}

wire_codec::value_table! {
    MetadataApplication, "av2.metadata_application_id", media_standards::AV2, "Table 6.16",
    [
        (Exact(0), Unspecified, "UNSPECIFIED", "No target application is identified."),
        (Exact(1), Assigned, "MOBILE_OR_TV", "Intended for mobile devices or television."),
        (Exact(2), Assigned, "MOBILE", "Intended for a mobile device."),
        (Exact(3), Assigned, "TV", "Intended for television."),
        (Exact(4), Assigned, "HMD", "Intended for a head-mounted display."),
        (Exact(5), Assigned, "WEARABLE", "Intended for a wearable device."),
        (Range(6, 15), Reserved, "Reserved", "Reserved for AOMedia."),
        (Range(16, 31), Dynamic, "Externally defined", "External signalling identifies the application."),
    ]
}

wire_codec::value_table! {
    MetadataType, "av2.metadata_type", media_standards::AV2, "Table 6.17",
    [
        (Exact(0), Reserved, "Reserved", "Reserved for AOMedia."),
        (Exact(1), Assigned, "METADATA_TYPE_HDR_CLL", "HDR content light levels across layers."),
        (Exact(2), Assigned, "METADATA_TYPE_HDR_MDCV", "HDR mastering display colour volume across layers."),
        (Exact(3), Assigned, "METADATA_TYPE_ITUT_T35", "ITU-T T.35 data with payload-defined layer scope."),
        (Exact(4), Assigned, "METADATA_TYPE_TIMECODE", "Timecode for a layer."),
        (Exact(5), Assigned, "METADATA_TYPE_DECODED_FRAME_HASH", "Hash of a decoded frame in a layer."),
        (Exact(6), Assigned, "METADATA_TYPE_BANDING_HINTS", "Layer-specific banding hints."),
        (Exact(7), Assigned, "METADATA_TYPE_ICC_PROFILE", "ICC colour profile across layers."),
        (Exact(8), Assigned, "METADATA_TYPE_SCAN_TYPE", "Scan type across layers."),
        (Exact(9), Assigned, "METADATA_TYPE_TEMPORAL_POINT_INFO", "Layer timing in a short metadata OBU only."),
        (Exact(10), Assigned, "METADATA_TYPE_USER_DATA_UNREGISTERED", "Unregistered user data with payload-defined layer scope."),
        (Range(11, u32::MAX as u64), Reserved, "Reserved", "Reserved for AOMedia."),
    ]
}

#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_metadata", spec = media_standards::AV2, syntax = "5.17.3", semantics = "6.16.3")]
#[wire_scope(flags, doc = "Short or grouped metadata ordering and scope.")]
#[wire_scope(
    trailing_bits,
    syntax = "5.2.3",
    doc = "OBU stop bit and zero padding."
)]
#[wire_transient(
    metadata_unit_cnt_minus_1,
    domain = Numeric,
    doc = "Unit count minus one for grouped metadata."
)]
pub struct Av2Metadata {
    /// True after the coded picture, false before it.
    #[wire(domain = Flag)]
    pub metadata_is_suffix: bool,
    /// Essentiality of the metadata units. Undefined for the short form.
    #[wire(values = Av2MetadataNecessity)]
    pub metadata_necessity_idc: Av2MetadataNecessity,
    /// Application identifier (Table 6.16). Zero for the short form.
    #[wire(values = MetadataApplication)]
    pub metadata_application_id: u8,
    /// One entry in the short form or a bounded list in the group form.
    #[wire(rename = "metadata_unit", domain = Structure)]
    pub units: Vec<Av2MetadataUnit>,
}

impl fmt::Debug for Av2Metadata {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Av2Metadata")
            .field("metadata_is_suffix", &self.metadata_is_suffix)
            .field("unit_count", &self.units.len())
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "av2_metadata_unit", spec = media_standards::AV2, syntax = "5.17.3", semantics = "6.16.3")]
#[wire_scope(descriptor, doc = "Unit header size and cancellation flag.")]
#[wire_scope(header, doc = "Exactly muh_header_size bytes, including extensions.")]
#[wire_scope(target, doc = "Layer, persistence, priority and alignment.")]
#[wire_scope(layer, doc = "One embedded layer map.")]
#[wire_transient(muh_cancel_flag, domain = Flag, doc = "Cancellation omits the metadata payload.")]
#[wire_transient(
    muh_payload_size,
    domain = Numeric,
    doc = "Size of the bounded metadata payload in bytes."
)]
#[wire_transient(
    muh_reserved_zero_2bits,
    domain = Reserved,
    doc = "Reserved two bits, required to be zero."
)]
pub struct Av2MetadataUnit {
    /// Metadata type encoded as a 32-bit LEB128 value, including reserved codes.
    #[wire(values = MetadataType)]
    pub metadata_type: u32,
    /// Original size of the grouped unit header, excluding the descriptor.
    #[wire(domain = Numeric)]
    pub muh_header_size: Option<u8>,
    /// Layer selection. Explicit maps are available only in grouped metadata.
    #[wire(values = Av2MetadataLayer)]
    pub muh_layer_idc: Option<Av2MetadataLayer>,
    /// Persistence, absent for cancelled grouped units.
    #[wire(values = Av2MetadataPersistence)]
    pub muh_persistence_idc: Option<Av2MetadataPersistence>,
    /// Grouped metadata priority. Lower numbers indicate higher priority.
    #[wire(domain = Numeric)]
    pub muh_priority: Option<u8>,
    /// Bit x selects extended layer x for this unit. Bit 31 must be clear.
    #[wire(domain = Bitmask)]
    pub muh_xlayer_map: Option<u32>,
    /// Bit m selects embedded layer m, with one map per selected extended layer in ascending order.
    #[wire(domain = Bitmask)]
    pub muh_mlayer_map: Vec<u8>,
    /// Additional grouped header bytes ignored by AV2 v1.0.0 decoders.
    #[wire(domain = Opaque)]
    pub muh_header_extension_byte: Option<Range<u32>>,
    /// Bounded type-specific metadata. Absent for cancellation.
    #[wire(rename = "metadata_payload", syntax = "5.17.1", semantics = "6.16.1", domain = Opaque)]
    pub payload: Option<Range<u32>>,
}

impl Av2MetadataUnit {
    fn new(metadata_type: u32) -> Self {
        Self {
            metadata_type,
            muh_header_size: None,
            muh_layer_idc: None,
            muh_persistence_idc: None,
            muh_priority: None,
            muh_xlayer_map: None,
            muh_mlayer_map: Vec::new(),
            muh_header_extension_byte: None,
            payload: None,
        }
    }

    fn read_payload<C: ByteCursor>(
        &mut self,
        c: &mut C,
        total: usize,
        len: usize,
    ) -> Av2CodecResult<()> {
        let start = total - c.remaining();
        c.bytes(Self::F.payload, len)?;
        self.payload = Some(start as u32..(total - c.remaining()) as u32);
        Ok(())
    }

    fn read_header<C: ByteCursor>(&mut self, c: &mut C, obu: Av2ObuHeader) -> Av2CodecResult<u32> {
        let f = Self::F;
        let size = leb(c, f.muh_payload_size, "muh_payload_size")?;
        let (layer, persistence, priority) =
            c.msb_fields::<2, _, _, Av2CodecError, _>(f.target, |b| {
                let layer =
                    b.try_map_bits(f.muh_layer_idc, 3, |v| Av2MetadataLayer::try_from(v as u8))?;
                let persistence = b.try_map_bits(f.muh_persistence_idc, 3, |v| {
                    Av2MetadataPersistence::try_from(v as u8)
                })?;
                let priority = b.u8_bits(f.muh_priority, 8)?;
                b.try_map_bits(f.muh_reserved_zero_2bits, 2, |v| {
                    (v == 0)
                        .then_some(())
                        .ok_or_else(|| Av2CodecError::invalid("muh_reserved_zero_2bits", v))
                })?;
                Ok((layer, persistence, priority))
            })?;
        self.muh_layer_idc = Some(layer);
        self.muh_persistence_idc = Some(persistence);
        self.muh_priority = Some(priority);
        if layer == Av2MetadataLayer::Values {
            let count = if obu.xlayer_id() == GLOBAL_XLAYER_ID {
                let map = c.try_map_u32_be(f.muh_xlayer_map, |v| {
                    (v >> GLOBAL_XLAYER_ID == 0)
                        .then_some(v)
                        .ok_or_else(|| Av2CodecError::invalid("muh_xlayer_map", v))
                })?;
                self.muh_xlayer_map = Some(map);
                map.count_ones()
            } else {
                1
            };
            for i in 0..count {
                self.muh_mlayer_map.push(c.scope_indexed(f.layer, i, |c| {
                    c.try_map_u8(f.muh_mlayer_map, |v| {
                        (v & ((1 << obu.mlayer_id()) - 1) == 0)
                            .then_some(v)
                            .ok_or_else(|| Av2CodecError::invalid("muh_mlayer_map", v))
                    })
                })?);
            }
        }
        Ok(size)
    }

    fn grouped<C: ByteCursor>(c: &mut C, obu: Av2ObuHeader, total: usize) -> Av2CodecResult<Self> {
        let f = Self::F;
        let mut unit = Self::new(leb(c, f.metadata_type, "metadata_type")?);
        let (len, cancel) = c.msb_fields::<1, _, _, Av2CodecError, _>(f.descriptor, |b| {
            Ok((b.u8_bits(f.muh_header_size, 7)?, b.bit(f.muh_cancel_flag)?))
        })?;
        unit.muh_header_size = Some(len);
        let start = total - c.remaining();
        let size = c.sub_bytes(f.header, usize::from(len), |h| -> Av2CodecResult<_> {
            let size = if cancel {
                None
            } else {
                Some(unit.read_header(h, obu)?)
            };
            if h.has_remaining() {
                let end = start + usize::from(len);
                unit.muh_header_extension_byte = Some((end - h.remaining()) as u32..end as u32);
                h.remaining_bytes(f.muh_header_extension_byte);
            }
            Ok(size)
        })?;
        if let Some(size) = size {
            unit.read_payload(c, total, size as usize)?;
        }
        Ok(unit)
    }
}

impl Av2Metadata {
    pub(crate) fn cancellations_only(&self) -> bool {
        self.units.iter().all(|unit| unit.payload.is_none())
    }

    pub(crate) fn retained_heap_bytes(&self) -> usize {
        self.units.capacity() * size_of::<Av2MetadataUnit>()
            + self
                .units
                .iter()
                .map(|u| u.muh_mlayer_map.capacity())
                .sum::<usize>()
    }

    fn short<C: ByteCursor>(c: &mut C, total: usize) -> Av2CodecResult<Self> {
        let f = Av2MetadataUnit::F;
        let (suffix, layer, cancel, persistence) =
            c.msb_fields::<1, _, _, Av2CodecError, _>(Self::F.flags, |b| {
                let suffix = b.bit(Self::F.metadata_is_suffix)?;
                let layer = b.try_map_bits(f.muh_layer_idc, 3, |v| {
                    if v >= u64::from(Av2MetadataLayer::Values.as_u8()) {
                        return Err(Av2CodecError::invalid("muh_layer_idc", v));
                    }
                    Av2MetadataLayer::try_from(v as u8)
                })?;
                let cancel = b.bit(f.muh_cancel_flag)?;
                let persistence = b.try_map_bits(f.muh_persistence_idc, 3, |v| {
                    Av2MetadataPersistence::try_from(v as u8)
                })?;
                Ok((suffix, layer, cancel, persistence))
            })?;
        let mut unit = Av2MetadataUnit::new(leb(c, f.metadata_type, "metadata_type")?);
        unit.muh_layer_idc = Some(layer);
        unit.muh_persistence_idc = Some(persistence);
        if !cancel {
            // §5.17.2 subtracts the actual LEB128 width, not its canonical width.
            let size = c.remaining().saturating_sub(1);
            unit.read_payload(c, total, size)?;
        }
        Ok(Self {
            metadata_is_suffix: suffix,
            metadata_necessity_idc: Av2MetadataNecessity::Undefined,
            metadata_application_id: 0,
            units: vec![unit],
        })
    }

    fn group<C: ByteCursor>(c: &mut C, obu: Av2ObuHeader, total: usize) -> Av2CodecResult<Self> {
        let f = Self::F;
        let (metadata_is_suffix, metadata_necessity_idc, metadata_application_id) =
            c.msb_fields::<1, _, _, Av2CodecError, _>(f.flags, |b| {
                Ok((
                    b.bit(f.metadata_is_suffix)?,
                    b.try_map_bits(f.metadata_necessity_idc, 2, |v| {
                        Av2MetadataNecessity::try_from(v as u8)
                    })?,
                    b.u8_bits(f.metadata_application_id, 5)?,
                ))
            })?;
        let count =
            c.try_map_uleb128_bounded(f.metadata_unit_cnt_minus_1, MAX_LEB128_BYTES, |v| {
                if v >= MAX_METADATA_UNITS_PER_GROUP {
                    return Err(Av2CodecError::invalid("metadata_unit_cnt_minus_1", v));
                }
                Ok(v as u32 + 1)
            })?;
        // Every unit has at least one type byte and one descriptor. Keep an
        // additional byte for trailing_bits before reserving the unit list.
        let minimum = count as usize * 2 + 1;
        if c.remaining() < minimum {
            return Err(c.field_error(
                f.metadata_unit_cnt_minus_1,
                Av2CodecError::from(WireCodecError::eof_bytes(minimum, c.remaining())),
            ));
        }
        let mut units = Vec::with_capacity(count as usize);
        for i in 0..count {
            units.push(c.scope_indexed(f.units, i, |c| Av2MetadataUnit::grouped(c, obu, total))?);
        }
        Ok(Self {
            metadata_is_suffix,
            metadata_necessity_idc,
            metadata_application_id,
            units,
        })
    }

    pub(crate) fn parse<C: ByteCursor>(c: &mut C, obu: Av2ObuHeader) -> Av2CodecResult<Self> {
        let total = c.remaining();
        let metadata = if obu.obu_type == Av2ObuType::MetadataShort {
            Self::short(c, total)?
        } else {
            Self::group(c, obu, total)?
        };
        c.msb_bits(Self::F.trailing_bits, c.remaining(), Av2Obu::trailing_bits)?;
        Ok(metadata)
    }
}
