//! AV2 metadata OBU envelopes and typed payloads (§§5.17 and 6.16).
//! All ranges are relative to the original OBU payload, excluding its header.
//! Unknown extensions, externally defined data and cancellation are distinct.

mod banding;
mod color;
mod data;
mod hash;
mod payload;
mod registry;
mod time;

pub use banding::{
    Av2BandUnitSizes, Av2BandUnits, Av2BandingComponent, Av2BandingDetails, Av2BandingHints,
};
pub use color::{Av2HdrCll, Av2HdrMdcv, Av2IccInterpretation, Av2IccProfile, Av2MasteringPrimary};
pub use data::{Av2ItutT35, Av2UserDataUnregistered};
pub use hash::{Av2DecodedFrameHash, Av2HashType, ReservedHashType};
pub use payload::Av2MetadataPayload;
pub use registry::{
    Av2MetadataApplication, Av2MetadataLayerSpecificity, Av2MetadataType,
    ExternalMetadataApplication, ReservedMetadataApplication, ReservedMetadataType,
};
pub use time::{
    Av2CountingType, Av2PictureStructure, Av2ResolvedTimecode, Av2ScanType, Av2TemporalPointInfo,
    Av2Timecode, ReservedCountingType,
};

use std::{fmt, ops::Range};
use wire_codec::{
    BitCursor, ByteCursor, FieldSpec, StructSchema, WireCodecError, WireInspectWith, WireSchema,
};

pub use crate::codes::{
    Av2MetadataLayer, Av2MetadataNecessity, Av2MetadataPersistence, ReservedMetadataLayer,
    ReservedMetadataPersistence,
};
use crate::{
    errors::{Av2CodecError, Av2CodecResult},
    obu::{Av2Obu, Av2ObuHeader, Av2ObuStream, Av2ObuType, GLOBAL_XLAYER_ID, MAX_LEB128_BYTES},
};

// §6.16.3 limits one group. A separate local cap below bounds aggregate
// descriptors when an input contains many maximum-size groups.
const MAX_METADATA_UNITS_PER_GROUP: u64 = 16_383;

#[derive(Debug, Clone, Default)]
pub(crate) struct MetadataBudget {
    units: usize,
    heap_bytes: usize,
}

fn metadata_storage(used: usize, additional: usize) -> Av2CodecResult<usize> {
    let max = Av2ObuStream::MAX_METADATA_HEAP_BYTES;
    if additional > max - used {
        return Err(Av2CodecError::MetadataStorageLimit { max });
    }
    Ok(used + additional)
}

impl MetadataBudget {
    pub(crate) fn charge(&mut self, obu: &Av2Obu) -> Av2CodecResult<()> {
        let Some(metadata) = obu.metadata() else {
            return Ok(());
        };
        let count = metadata.units.len();
        let max = Av2ObuStream::MAX_METADATA_UNITS;
        if count > max - self.units {
            return Err(Av2CodecError::MetadataLimit { max });
        }
        self.heap_bytes = metadata_storage(self.heap_bytes, metadata.retained_heap_bytes())?;
        self.units += count;
        Ok(())
    }
}

fn leb<C: ByteCursor>(c: &mut C, field: FieldSpec, name: &'static str) -> Av2CodecResult<u32> {
    c.try_map_uleb128_bounded(field, MAX_LEB128_BYTES, |v| {
        u32::try_from(v).map_err(|_| Av2CodecError::invalid(name, v))
    })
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
    #[wire(values = Av2MetadataApplication)]
    pub metadata_application_id: Av2MetadataApplication,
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
    /// Metadata type code, including unassigned 32-bit LEB128 values (Table 6.17).
    #[wire(values = Av2MetadataType)]
    pub metadata_type: Av2MetadataType,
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
    #[wire(rename = "metadata_payload", syntax = "5.17.1", semantics = "6.16.1", domain = Structure)]
    pub payload: Option<Range<u32>>,
    /// Reserved bits after the last known field, or the full extent of an
    /// unknown unit. Half-open bit range in the original OBU payload.
    #[wire(syntax = "5.17.1", semantics = "6.16.1", unit = "bits", domain = Reserved)]
    pub metadata_unit_remaining_bit: Option<Range<u64>>,
    #[wire(skip)]
    syntax: Option<Av2MetadataPayload>,
}

impl Av2MetadataUnit {
    /// Typed contents. Only a cancellation has no payload syntax.
    pub fn syntax(&self) -> Option<&Av2MetadataPayload> {
        self.syntax.as_ref()
    }

    pub const fn is_cancelled(&self) -> bool {
        self.syntax.is_none()
    }

    fn retained_heap_bytes(&self) -> usize {
        self.muh_mlayer_map.capacity()
            + self
                .syntax()
                .map_or(0, Av2MetadataPayload::retained_heap_bytes)
    }

    fn read_type(c: &mut impl ByteCursor, grouped: bool) -> Av2CodecResult<Av2MetadataType> {
        c.try_map_uleb128_bounded(Self::F.metadata_type, MAX_LEB128_BYTES, |raw| {
            let code =
                u32::try_from(raw).map_err(|_| Av2CodecError::invalid("metadata_type", raw))?;
            let kind = Av2MetadataType::from(code);
            // §6.16.11 restricts the type itself, including cancellation.
            if grouped && kind == Av2MetadataType::TemporalPointInfo {
                return Err(Av2CodecError::invalid("metadata_type", raw));
            }
            Ok(kind)
        })
    }

    fn new(metadata_type: Av2MetadataType) -> Self {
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
            metadata_unit_remaining_bit: None,
            syntax: None,
        }
    }

    fn read_payload<C: ByteCursor>(
        &mut self,
        c: &mut C,
        total: usize,
        len: usize,
    ) -> Av2CodecResult<()> {
        let start = total - c.remaining();
        let (syntax, remaining) = c.sub_bytes(Self::F.payload, len, |payload| {
            // The bounded child was established before computing the end.
            Av2MetadataPayload::parse(
                payload,
                self.metadata_type,
                start as u32..(start + len) as u32,
            )
        })?;
        self.payload = Some(start as u32..(total - c.remaining()) as u32);
        self.metadata_unit_remaining_bit = remaining;
        self.syntax = Some(syntax);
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
            let mut layers = if obu.xlayer_id() == GLOBAL_XLAYER_ID {
                let map = c.try_map_u32_be(f.muh_xlayer_map, |v| {
                    (v >> GLOBAL_XLAYER_ID == 0)
                        .then_some(v)
                        .ok_or_else(|| Av2CodecError::invalid("muh_xlayer_map", v))
                })?;
                self.muh_xlayer_map = Some(map);
                map
            } else {
                1 << obu.xlayer_id()
            };
            self.muh_mlayer_map
                .reserve_exact(layers.count_ones() as usize);
            while layers != 0 {
                // The syntax index is the selected extended layer, not its
                // position in the compact list of transmitted masks.
                let xlayer = layers.trailing_zeros();
                layers &= layers - 1;
                self.muh_mlayer_map
                    .push(c.scope_indexed(f.layer, xlayer, |c| {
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
        let mut unit = Self::new(Self::read_type(c, true)?);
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

impl WireInspectWith<Av2ObuHeader> for Av2Metadata {
    type Error = Av2CodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(c: &mut C, header: Av2ObuHeader) -> Av2CodecResult<Self> {
        header.validate()?;
        if !matches!(
            header.obu_type,
            Av2ObuType::MetadataShort | Av2ObuType::MetadataGroup
        ) {
            return Err(Av2CodecError::invalid("obu_type", header.obu_type.as_u8()));
        }
        let len = (c.remaining() as u64).saturating_add(header.encoded_len() as u64);
        if len > u64::from(u32::MAX) {
            return Err(Av2CodecError::InvalidObuSize(len));
        }
        Self::parse(c, header)
    }
}

impl Av2Metadata {
    pub(crate) fn cancellations_only(&self) -> bool {
        self.units.iter().all(Av2MetadataUnit::is_cancelled)
    }

    pub(crate) fn retained_heap_bytes(&self) -> usize {
        self.units.capacity() * size_of::<Av2MetadataUnit>()
            + self
                .units
                .iter()
                .map(Av2MetadataUnit::retained_heap_bytes)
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
        let mut unit = Av2MetadataUnit::new(Av2MetadataUnit::read_type(c, false)?);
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
            metadata_application_id: Av2MetadataApplication::Unspecified,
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
                    b.try_map_bits(f.metadata_application_id, 5, |v| {
                        Av2MetadataApplication::try_from(v as u8)
                    })?,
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
        let mut used = metadata_storage(0, units.capacity() * size_of::<Av2MetadataUnit>())?;
        for i in 0..count {
            let unit = c.scope_indexed(f.units, i, |c| {
                let unit = Av2MetadataUnit::grouped(c, obu, total)?;
                used = metadata_storage(used, unit.retained_heap_bytes())?;
                Ok::<_, Av2CodecError>(unit)
            })?;
            units.push(unit);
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
