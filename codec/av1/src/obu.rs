//! AV1 Bitstream Specification v1.0.0 §5.3.1 — §5.3.3 Open Bitstream Unit (`OBU`) framing
//! and §4.10.5 `leb128()` low-overhead bitstream splitting/serialization.

use bytes::{Buf, Bytes, BytesMut};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, InspectLabel, StructSchema, WireDecode,
    WireEncode, WireInspect, WireSchema,
};

use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::{
    errors::{Av1CodecError, Av1CodecResult},
    seq::{Av1SequenceHeader, Av1SequenceState, Av1TemporalUnitInfo},
};

/// AV1 §5.3.4 applies at the actual OBU boundary. The consuming
/// grammar provides its own field handles for Inspect.
pub(crate) fn trailing_bits<C: BitCursor>(
    b: &mut C,
    one: wire_codec::FieldSpec,
    zero: wire_codec::FieldSpec,
) -> Av1CodecResult<()> {
    b.try_map_bit(one, |v| {
        v.then_some(v).ok_or(Av1CodecError::InvalidTrailingBits {
            field: "trailing_one_bit",
        })
    })?;
    while b.has_bits(1) {
        let n = if b.has_bits(64) {
            64
        } else if b.has_bits(8) {
            8
        } else {
            1
        };
        b.try_map_bits(zero, n, |v| {
            (v == 0)
                .then_some(v)
                .ok_or(Av1CodecError::InvalidTrailingBits {
                    field: "trailing_zero_bit",
                })
        })?;
    }
    Ok(())
}

/// Read an AV1 §4.10.5 `leb128()` unsigned integer, enforcing the normative `<= u32::MAX` conformance limit.
#[inline]
pub fn read_av1_leb128<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Av1CodecResult<u32> {
    let raw = reader.read_uleb128_bounded(8)?;
    u32::try_from(raw).map_err(|_| Av1CodecError::InvalidObuSizeOverflow(raw))
}

/// Exact byte length of `val` encoded as an unsigned LEB128 integer (`1..=5` bytes for `u32`).
#[inline]
pub const fn uleb128_encoded_len(mut val: u64) -> usize {
    let mut len = 1usize;
    while val >= 0x80 {
        val >>= 7;
        len += 1;
    }
    len
}

/// Closed 4-bit AV1 §6.2.2 `obu_type` (`0..=15`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
#[inspect(rename_all = "SCREAMING_SNAKE_CASE", table = "av1.obu_type", spec = media_standards::AV1, clause = "6.2.2")]
pub enum Av1ObuType {
    /// Sequence-level decoding parameters.
    #[inspect(value = 1, label = "OBU_SEQUENCE_HEADER")]
    SequenceHeader,
    /// Delimiter between temporal units.
    #[inspect(value = 2, label = "OBU_TEMPORAL_DELIMITER")]
    TemporalDelimiter,
    /// Frame header without tile data.
    #[inspect(value = 3, label = "OBU_FRAME_HEADER")]
    FrameHeader,
    /// A group of coded tiles.
    #[inspect(value = 4, label = "OBU_TILE_GROUP")]
    TileGroup,
    /// Supplemental metadata.
    #[inspect(value = 5, label = "OBU_METADATA")]
    Metadata,
    /// Frame header and tile group in a single OBU.
    #[inspect(value = 6, label = "OBU_FRAME")]
    Frame,
    /// Redundant copy of a frame header.
    #[inspect(value = 7, label = "OBU_REDUNDANT_FRAME_HEADER")]
    RedundantFrameHeader,
    /// Tile list for large scale tile decoding.
    #[inspect(value = 8, label = "OBU_TILE_LIST")]
    TileList,
    /// Padding bytes.
    #[inspect(value = 15, label = "OBU_PADDING")]
    Padding,
    /// `0` or `9..=14`: Reserved OBU types.
    #[inspect(value = 0, range = 9..=14, status = reserved)]
    Reserved(u8),
}

impl Av1ObuType {
    pub fn try_from_u8(val: u8) -> Av1CodecResult<Self> {
        if val > 15 {
            return Err(Av1CodecError::InvalidObuType(val));
        }
        Ok(Self::from_4bits(val))
    }

    #[inline]
    pub const fn from_4bits(val: u8) -> Self {
        match val & 0x0F {
            1 => Self::SequenceHeader,
            2 => Self::TemporalDelimiter,
            3 => Self::FrameHeader,
            4 => Self::TileGroup,
            5 => Self::Metadata,
            6 => Self::Frame,
            7 => Self::RedundantFrameHeader,
            8 => Self::TileList,
            15 => Self::Padding,
            other => Self::Reserved(other),
        }
    }

    #[inline]
    pub const fn as_u8(self) -> u8 {
        match self {
            Self::SequenceHeader => 1,
            Self::TemporalDelimiter => 2,
            Self::FrameHeader => 3,
            Self::TileGroup => 4,
            Self::Metadata => 5,
            Self::Frame => 6,
            Self::RedundantFrameHeader => 7,
            Self::TileList => 8,
            Self::Padding => 15,
            Self::Reserved(v) => v & 0x0F,
        }
    }
}

impl TryFrom<u8> for Av1ObuType {
    type Error = Av1CodecError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_from_u8(value)
    }
}

impl From<Av1ObuType> for u8 {
    #[inline]
    fn from(obu_type: Av1ObuType) -> Self {
        obu_type.as_u8()
    }
}

/// Validated 3-bit AV1 §5.3.3 `temporal_id` (`0..=7`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Av1TemporalId(u8);

impl Av1TemporalId {
    pub const ZERO: Self = Self(0);

    pub fn try_new(val: u8) -> Av1CodecResult<Self> {
        if val > 7 {
            return Err(Av1CodecError::InvalidTemporalId(val));
        }
        Ok(Self(val))
    }

    #[inline]
    pub const fn from_3bits(val: u8) -> Self {
        Self(val & 0x07)
    }

    #[inline]
    pub const fn get(self) -> u8 {
        self.0
    }
}

impl TryFrom<u8> for Av1TemporalId {
    type Error = Av1CodecError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_new(value)
    }
}

impl From<Av1TemporalId> for u8 {
    #[inline]
    fn from(tid: Av1TemporalId) -> Self {
        tid.0
    }
}

impl InspectLabel for Av1TemporalId {}

/// Validated 2-bit AV1 §5.3.3 `spatial_id` (`0..=3`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Av1SpatialId(u8);

impl Av1SpatialId {
    pub const ZERO: Self = Self(0);

    pub fn try_new(val: u8) -> Av1CodecResult<Self> {
        if val > 3 {
            return Err(Av1CodecError::InvalidSpatialId(val));
        }
        Ok(Self(val))
    }

    #[inline]
    pub const fn from_2bits(val: u8) -> Self {
        Self(val & 0x03)
    }

    #[inline]
    pub const fn get(self) -> u8 {
        self.0
    }
}

impl TryFrom<u8> for Av1SpatialId {
    type Error = Av1CodecError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_new(value)
    }
}

impl From<Av1SpatialId> for u8 {
    #[inline]
    fn from(sid: Av1SpatialId) -> Self {
        sid.0
    }
}

impl InspectLabel for Av1SpatialId {}

/// Optional 1-byte AV1 `obu_extension_header()` (`temporal_id` `0..=7`, `spatial_id` `0..=3`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash, WireSchema)]
#[wire(spec = media_standards::AV1, syntax = "5.3.3", semantics = "6.2.3")]
#[wire(name = "obu_extension_header")]
#[wire_scope(
    bits,
    doc = "Single byte of the OBU extension header packing temporal_id, spatial_id, and reserved bits."
)]
#[wire_transient(
    extension_header_reserved_3bits,
    domain = Reserved,
    doc = "Reserved 3-bit padding at the end of the OBU extension header, set to zero by encoders and ignored by decoders."
)]
pub struct Av1ObuExtensionHeader {
    /// Three-bit temporal layer identifier (0 to 7) for scalable operating-point filtering.
    #[wire(domain = Identifier)]
    pub temporal_id: Av1TemporalId,
    /// Two-bit spatial layer identifier (0 to 3) for scalable operating-point filtering.
    #[wire(domain = Identifier)]
    pub spatial_id: Av1SpatialId,
}

impl Av1ObuExtensionHeader {
    pub const fn new(temporal_id: Av1TemporalId, spatial_id: Av1SpatialId) -> Self {
        Self {
            temporal_id,
            spatial_id,
        }
    }

    pub fn try_from_ids(temporal_id: u8, spatial_id: u8) -> Av1CodecResult<Self> {
        Ok(Self {
            temporal_id: Av1TemporalId::try_new(temporal_id)?,
            spatial_id: Av1SpatialId::try_new(spatial_id)?,
        })
    }

    #[inline]
    pub const fn from_byte(b: u8) -> Self {
        Self {
            temporal_id: Av1TemporalId::from_3bits(b >> 5),
            spatial_id: Av1SpatialId::from_2bits(b >> 3),
        }
    }

    #[inline]
    pub const fn to_byte(self) -> u8 {
        (self.temporal_id.get() << 5) | (self.spatial_id.get() << 3)
    }
}

impl From<(Av1TemporalId, Av1SpatialId)> for Av1ObuExtensionHeader {
    #[inline]
    fn from((temporal_id, spatial_id): (Av1TemporalId, Av1SpatialId)) -> Self {
        Self::new(temporal_id, spatial_id)
    }
}

impl From<Av1ObuExtensionHeader> for (Av1TemporalId, Av1SpatialId) {
    #[inline]
    fn from(ext: Av1ObuExtensionHeader) -> Self {
        (ext.temporal_id, ext.spatial_id)
    }
}

impl From<Av1ObuExtensionHeader> for u8 {
    #[inline]
    fn from(ext: Av1ObuExtensionHeader) -> Self {
        ext.to_byte()
    }
}

impl WireInspect for Av1ObuExtensionHeader {
    type Error = Av1CodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        c.msb_fields::<1, _, _, Av1CodecError, _>(f.bits, |b| {
            let temporal_id = Av1TemporalId::from_3bits(b.u8_bits(f.temporal_id, 3)?);
            let spatial_id = Av1SpatialId::from_2bits(b.u8_bits(f.spatial_id, 2)?);
            let _reserved = b.u8_bits(f.extension_header_reserved_3bits, 3)?;
            Ok(Self {
                temporal_id,
                spatial_id,
            })
        })
    }
}

/// 1- or 2-byte AV1 `obu_header()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, WireSchema)]
#[wire(name = "obu_header", spec = media_standards::AV1, syntax = "5.3.2", semantics = "6.2.2")]
#[wire_scope(
    bits,
    doc = "First byte of the OBU header packing the forbidden bit, OBU type, extension flag, size-field flag, and reserved bit."
)]
#[wire_transient(
    obu_forbidden_bit,
    domain = Fixed,
    doc = "Fixed zero bit at the start of the OBU.",
    note = "Must be zero.",
    constraint = "6.2.2"
)]
#[wire_transient(
    obu_extension_flag,
    domain = Flag,
    doc = "Flag indicating that a 1-byte obu_extension_header follows the first OBU header byte."
)]
#[wire_transient(
    obu_reserved_1bit,
    domain = Reserved,
    doc = "Reserved 1-bit padding at the end of the first OBU header byte, set to zero by encoders and ignored by decoders."
)]
pub struct Av1ObuHeader {
    /// Selects the syntax of the OBU payload.
    #[wire(values = Av1ObuType)]
    pub obu_type: Av1ObuType,
    /// Optional 1-byte OBU extension header carrying temporal and spatial layer identifiers when obu_extension_flag is set.
    #[wire(domain = Structure, rename = "obu_extension_header")]
    pub extension: Option<Av1ObuExtensionHeader>,
    /// Signals a LEB128 payload length before the OBU data. Without it the enclosing unit bounds the payload.
    #[wire(domain = Flag, rename = "obu_has_size_field")]
    pub has_size_field: bool,
}

impl Av1ObuHeader {
    pub const fn new(obu_type: Av1ObuType) -> Self {
        Self {
            obu_type,
            extension: None,
            has_size_field: true,
        }
    }

    #[inline]
    pub const fn encoded_len(self) -> usize {
        if self.extension.is_some() { 2 } else { 1 }
    }

    #[inline]
    pub const fn with_has_size_field(mut self, has_size_field: bool) -> Self {
        self.has_size_field = has_size_field;
        self
    }

    pub fn encode_into(self, writer: &mut ByteWriter<'_>) {
        let b0 = ((self.obu_type.as_u8() & 0x0F) << 3)
            | ((self.extension.is_some() as u8) << 2)
            | ((self.has_size_field as u8) << 1);
        writer.write_u8(b0);
        if let Some(ext) = self.extension {
            writer.write_u8(ext.to_byte());
        }
    }
}

impl WireInspect for Av1ObuHeader {
    type Error = Av1CodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let (obu_type, has_ext, has_size_field) =
            c.msb_fields::<1, _, _, Av1CodecError, _>(f.bits, |b| {
                let _forbidden = b.try_map_bit(f.obu_forbidden_bit, |bit| {
                    if bit {
                        return Err(Av1CodecError::NonZeroObuForbiddenBit);
                    }
                    Ok(bit)
                })?;
                let obu_type = b.try_map_bits(f.obu_type, 4, |v| {
                    Ok::<_, Av1CodecError>(Av1ObuType::from_4bits(v as u8))
                })?;
                let has_ext = b.bit(f.obu_extension_flag)?;
                let has_size_field = b.bit(f.has_size_field)?;
                let _reserved = b.bit(f.obu_reserved_1bit)?;
                Ok((obu_type, has_ext, has_size_field))
            })?;
        let extension = if has_ext {
            Some(c.scope(f.extension, Av1ObuExtensionHeader::decode_wire)?)
        } else {
            None
        };
        Ok(Self {
            obu_type,
            extension,
            has_size_field,
        })
    }
}

impl WireDecode for Av1ObuHeader {
    type Error = Av1CodecError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for Av1ObuHeader {
    type Error = Av1CodecError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.encode_into(writer);
        Ok(())
    }

    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}

/// Zero-copy AV1 Open Bitstream Unit (`Av1ObuHeader` + OBU payload [`Bytes`]).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "av1_obu", spec = media_standards::AV1, syntax = "5.3.1", semantics = "6.2.1")]
#[wire_transient(
    frame_payload,
    domain = Structure,
    rename = "payload",
    id = "frame_payload",
    doc = "Payload bytes of an OBU_FRAME combining a frame header and its tile group."
)]
#[wire_transient(
    header_payload,
    domain = Structure,
    rename = "payload",
    id = "header_payload",
    doc = "Payload bytes of an OBU_FRAME_HEADER containing a standalone frame header."
)]
#[wire_transient(
    tile_payload,
    domain = Structure,
    rename = "payload",
    id = "tile_payload",
    doc = "Payload bytes of an OBU_TILE_GROUP containing coded tile data."
)]
#[wire_transient(
    redundant_payload,
    domain = Structure,
    rename = "payload",
    id = "redundant_payload",
    doc = "Payload bytes of an OBU_REDUNDANT_FRAME_HEADER repeating the current frame header for error resilience."
)]
#[wire_transient(
    obu_size,
    quantity = PayloadBytes,
    unit = "bytes",
    doc = "Length of the OBU payload encoded as leb128().",
    syntax = "4.10.5"
)]
pub struct Av1Obu {
    /// One- or two-byte OBU header identifying the payload type, optional layer IDs, and size-field presence.
    #[wire(domain = Structure, rename = "obu_header")]
    pub header: Av1ObuHeader,
    /// Payload selected by obu_type, including sequence or metadata syntax, padding and reserved data.
    #[wire(domain = Contextual)]
    pub payload: Bytes,
}

impl Av1Obu {
    pub fn new(obu_type: Av1ObuType, payload: Bytes) -> Self {
        Self {
            header: Av1ObuHeader::new(obu_type),
            payload,
        }
    }

    pub fn with_header(header: Av1ObuHeader, payload: Bytes) -> Self {
        Self { header, payload }
    }

    /// Exact encoded length in canonical low-overhead bitstream format (`obu_has_size_field = 1`).
    #[inline]
    pub fn encoded_len_with_size(&self) -> usize {
        self.header.encoded_len()
            + uleb128_encoded_len(self.payload.len() as u64)
            + self.payload.len()
    }

    /// Exact encoded length as an RTP OBU element without `obu_size` (`obu_has_size_field = 0`).
    #[inline]
    pub fn encoded_len_without_size(&self) -> usize {
        self.header.encoded_len() + self.payload.len()
    }

    /// Write canonical low-overhead bitstream OBU (`obu_has_size_field = 1` + `leb128(payload.len())` + `payload`).
    pub fn encode_with_size(&self, writer: &mut ByteWriter<'_>) {
        self.header.with_has_size_field(true).encode_into(writer);
        writer.write_uleb128(self.payload.len() as u64);
        writer.write_slice(&self.payload);
    }

    /// Write OBU element without internal size field (`obu_has_size_field = 0` + `payload`, used inside RTP AV1).
    pub fn encode_without_size(&self, writer: &mut ByteWriter<'_>) {
        self.header.with_has_size_field(false).encode_into(writer);
        writer.write_slice(&self.payload);
    }

    pub fn to_bytes_without_size(&self) -> Bytes {
        let mut buf = BytesMut::with_capacity(self.encoded_len_without_size());
        {
            let mut w = ByteWriter::new(&mut buf);
            self.encode_without_size(&mut w);
        }
        buf.freeze()
    }
}

impl WireInspect for Av1Obu {
    type Error = Av1CodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let obu = Self::decode_framing(c)?;
        // The raw OBU contract preserves opaque bytes. Attach any diagnostics
        // for the payload, leaving the decision to reject it to the stream.
        if C::TRACING && obu.header.obu_type == Av1ObuType::SequenceHeader {
            let _ = obu.decode_sequence(c);
        }
        Ok(obu)
    }
}

impl Av1Obu {
    fn payload_field(kind: Av1ObuType) -> wire_codec::FieldSpec {
        match kind {
            Av1ObuType::Frame => Self::F.frame_payload,
            Av1ObuType::FrameHeader => Self::F.header_payload,
            Av1ObuType::TileGroup => Self::F.tile_payload,
            Av1ObuType::RedundantFrameHeader => Self::F.redundant_payload,
            _ => Self::F.payload,
        }
    }

    fn envelope<C: ByteCursor>(c: &mut C) -> Av1CodecResult<(Av1ObuHeader, usize)> {
        let f = &Self::F;
        let header = c.scope(f.header, Av1ObuHeader::decode_wire)?;
        let size = if header.has_size_field {
            c.try_map_uleb128_bounded(f.obu_size, 8, |raw| {
                u32::try_from(raw).map_err(|_| Av1CodecError::InvalidObuSizeOverflow(raw))
            })? as usize
        } else {
            c.remaining()
        };
        if size > c.remaining() {
            let remaining = c.remaining();
            // Attribute the failed read to this OBU before any payload parser
            // runs. A subsequent OBU cannot complete the bounded child.
            c.bytes(Self::payload_field(header.obu_type), size)
                .map_err(|source| Av1CodecError::TruncatedObu {
                    declared_len: size,
                    remaining,
                    source,
                })?;
        }
        Ok((header, size))
    }

    fn decode_framing<C: ByteCursor>(c: &mut C) -> Av1CodecResult<Self> {
        let (header, size) = Self::envelope(c)?;
        let payload = c.bytes(Self::payload_field(header.obu_type), size)?;
        if C::TRACING && header.obu_type == Av1ObuType::Metadata {
            // The optional interpretation owns its own diagnostics. A broken
            // metadata OBU must not hide the following frame or change framing.
            let start = c.current_byte_offset() - size;
            c.mount_subtree_with(start as u32, || {
                crate::metadata::inspect(payload.clone()).tree
            });
        }
        Ok(Self { header, payload })
    }

    /// Decode one OBU and inspect its contents within its declared byte limit.
    /// `read` consumes the entire payload and may borrow additional frame state.
    pub fn decode_with_payload<C: ByteCursor, T, E>(
        c: &mut C,
        read: impl FnOnce(Av1ObuHeader, &mut C::Sub) -> Result<T, E>,
    ) -> Result<(Self, T), E>
    where
        E: From<wire_codec::WireCodecError> + From<Av1CodecError> + std::fmt::Display,
    {
        let (header, size) = Self::envelope(c)?;
        let field = Self::payload_field(header.obu_type);
        let (payload, value) = c.sub_bytes_with_raw(field, size, |payload| {
            let value = read(header, payload)?;
            if payload.has_remaining() {
                return Err(E::from(wire_codec::WireCodecError::TrailingBytes(
                    payload.remaining(),
                )));
            }
            Ok(value)
        })?;
        Ok((Self { header, payload }, value))
    }

    fn decode_sequence<C: ByteCursor>(&self, c: &mut C) -> Av1CodecResult<Av1SequenceHeader> {
        if C::TRACING {
            let start = c.current_byte_offset() - self.payload.len();
            let report = Av1SequenceHeader::inspect_bytes(self.payload.clone());
            c.mount_subtree_here(start as u32, report.tree);
            report.parsed
        } else {
            Av1SequenceHeader::from_obu(self)
        }
    }
}

impl WireDecode for Av1Obu {
    type Error = Av1CodecError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for Av1Obu {
    type Error = Av1CodecError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.encode_with_size(writer);
        Ok(())
    }

    fn encoded_size_hint(&self) -> usize {
        self.encoded_len_with_size()
    }
}

/// Bounded inspection of a low-overhead AV1 sample, including av1C configOBUs.
/// Use [`split_av1_obus`] to collect the decoded units without building a trace.
#[derive(Debug, WireSchema)]
#[wire(name = "av1_obu_stream", spec = media_standards::AV1, syntax = "5.2")]
#[wire_scope(
    obu,
    doc = "Indexed Open Bitstream Unit within the low-overhead AV1 OBU stream."
)]
#[wire_transient(
    unparsed,
    domain = Opaque,
    doc = "Trailing stream bytes left unparsed after an OBU error or after reaching the maximum OBU count."
)]
pub struct Av1ObuStream {
    #[wire(skip)]
    pub info: Av1TemporalUnitInfo,
}

impl WireInspect for Av1ObuStream {
    type Error = Av1CodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Av1CodecResult<Self> {
        Self::scan(c, &mut Av1SequenceState::default(), |_, _| {})
    }
}

impl Av1ObuStream {
    pub const MAX_OBUS: u32 = 16_384;

    pub fn check_count(count: usize) -> Av1CodecResult<()> {
        if count > Self::MAX_OBUS as usize {
            return Err(Av1CodecError::ObuLimit {
                max: Self::MAX_OBUS,
            });
        }
        Ok(())
    }

    /// Visit the original extents, including non-minimal size encodings.
    /// A framed unit is observable even when its sequence header fails.
    pub fn visit(
        bytes: Bytes,
        visit: impl FnMut(std::ops::Range<usize>, Av1Obu),
    ) -> Av1CodecResult<Self> {
        Self::visit_with_state(bytes, &mut Av1SequenceState::default(), visit)
    }

    /// Only commit a candidate sequence once the whole bounded input validates.
    pub fn visit_with_state(
        bytes: Bytes,
        state: &mut Av1SequenceState,
        visit: impl FnMut(std::ops::Range<usize>, Av1Obu),
    ) -> Av1CodecResult<Self> {
        let mut candidate = *state;
        match Self::scan(&mut ByteReader::from_bytes(bytes), &mut candidate, visit) {
            Ok(stream) => {
                *state = candidate;
                Ok(stream)
            }
            Err(error) => {
                state.invalidate();
                Err(error)
            }
        }
    }

    fn scan<C: ByteCursor>(
        c: &mut C,
        state: &mut Av1SequenceState,
        mut visit: impl FnMut(std::ops::Range<usize>, Av1Obu),
    ) -> Av1CodecResult<Self> {
        // Keep scanning after a valid sequence header: a bad tail is not absence.
        let total = c.remaining();
        let mut info = Av1TemporalUnitInfo::default();
        for index in 0..Self::MAX_OBUS {
            if !c.has_remaining() {
                return Ok(Self { info });
            }
            let offset = total - c.remaining();
            let result = c.scope_indexed(Self::F.obu, index, |oc| {
                let obu = Av1Obu::decode_framing(oc)?;
                let result = info.observe(state, &obu, || obu.decode_sequence(oc));
                visit(offset..total - oc.remaining(), obu);
                result
            });
            if result.is_err() && c.has_remaining() {
                c.remaining_bytes(Self::F.unparsed);
            }
            result.ctx(Av1CodecError::StreamObu, |e| {
                frame!("av1.decode_obu", index, offset).with_reason(e.diagnostic())
            })?;
        }
        if c.has_remaining() {
            c.remaining_bytes(Self::F.unparsed);
            return Err(Av1CodecError::ObuLimit {
                max: Self::MAX_OBUS,
            });
        }
        Ok(Self { info })
    }
}

impl WireDecode for Av1ObuStream {
    type Error = Av1CodecError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Av1CodecResult<Self> {
        Self::decode_wire(reader)
    }
}

/// Collect a bounded low-overhead stream, validating the same sequence headers as inspection.
pub fn split_av1_obus(bytes: Bytes) -> Av1CodecResult<Vec<Av1Obu>> {
    let mut out = Vec::new();
    Av1ObuStream::visit(bytes, |_, obu| out.push(obu))?;
    Ok(out)
}

/// Serialize a slice of [`Av1Obu`]s into canonical low-overhead OBU bitstream format (`obu_has_size_field = 1`).
pub fn encode_av1_obus(obus: &[Av1Obu]) -> Bytes {
    let total = obus.iter().map(Av1Obu::encoded_len_with_size).sum();
    let mut buf = BytesMut::with_capacity(total);
    {
        let mut w = ByteWriter::new(&mut buf);
        for obu in obus {
            obu.encode_with_size(&mut w);
        }
    }
    buf.freeze()
}
