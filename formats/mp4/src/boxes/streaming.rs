use std::{borrow::Cow, collections::HashSet};

use bytes::{Buf, Bytes};
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, StructSchema, SyntaxValue, WireDecode,
    WireEncode, WireInspect, WireInspectWith, WireSchema,
};

use crate::{
    errors::{Mp4FormatError, Mp4FormatResult},
    fourcc::FourCC,
    header::{FullBoxHeader, RawBox, decode_child_boxes, encode_box, finish_exact_sub},
};

pub(super) fn read_nul_utf8<C: ByteCursor>(
    c: &mut C,
    field: wire_codec::FieldSpec,
    box_type: FourCC,
    field_name: &'static str,
) -> Mp4FormatResult<String> {
    let rem = c.remaining();
    if rem == 0 {
        return Err(Mp4FormatError::InvalidField {
            box_type,
            field: field_name,
            reason: "unterminated NUL string".to_owned(),
        });
    }
    let mut stack_buf = [0u8; 256];
    let n = c.peek_up_to(&mut stack_buf);
    let nul_pos = if let Some(pos) = stack_buf[..n].iter().position(|&b| b == 0) {
        Some(pos)
    } else if rem > n {
        let mut heap_buf = vec![0u8; rem];
        let peeked = c.peek_up_to(&mut heap_buf);
        heap_buf[..peeked].iter().position(|&b| b == 0)
    } else {
        None
    };
    let Some(nul_pos) = nul_pos else {
        return Err(Mp4FormatError::InvalidField {
            box_type,
            field: field_name,
            reason: "unterminated NUL string".to_owned(),
        });
    };
    let s = c.try_map_bytes(field, nul_pos + 1, |raw| {
        std::str::from_utf8(&raw[..nul_pos])
            .map(str::to_owned)
            .map_err(|source| Mp4FormatError::InvalidUtf8 {
                box_type,
                field: field_name,
                source,
            })
    })?;
    c.annotate_field(field, || (SyntaxValue::Text(Cow::Owned(s.clone())), None));
    Ok(s)
}

fn check_tfra_index(field: &'static str, value: u32) -> Mp4FormatResult<u32> {
    if value == 0 {
        return Err(Mp4FormatError::InvalidField {
            box_type: FourCC::TFRA,
            field,
            reason: "indexes are one-based".to_owned(),
        });
    }
    Ok(value)
}

fn read_be_uint<C: ByteCursor>(
    c: &mut C,
    field: wire_codec::FieldSpec,
    byte_len: usize,
) -> Mp4FormatResult<u32> {
    let check = |v| check_tfra_index(field.descriptor().name, v);
    match byte_len {
        1 => c.try_map_u8(field, |v| check(u32::from(v))),
        2 => c.try_map_u16_be(field, |v| check(u32::from(v))),
        3 => check(c.u24_be(field)?).map_err(|e| c.field_error(field, e)),
        4 => c.try_map_u32_be(field, check),
        _ => Err(Mp4FormatError::InvalidField {
            box_type: FourCC::TFRA,
            field: "length_size",
            reason: format!("invalid integer byte length {byte_len}"),
        }),
    }
}

fn write_be_uint(
    writer: &mut ByteWriter<'_>,
    val: u32,
    byte_len: usize,
    field_name: &'static str,
) -> Mp4FormatResult<()> {
    check_tfra_index(field_name, val)?;
    let max_val = (1u64 << (byte_len * 8)) - 1;
    if u64::from(val) > max_val {
        return Err(Mp4FormatError::InvalidField {
            box_type: FourCC::TFRA,
            field: field_name,
            reason: format!("value {val} exceeds {byte_len}-byte integer max {max_val}"),
        });
    }
    let bytes = val.to_be_bytes();
    writer.write_slice(&bytes[4 - byte_len..4]);
    Ok(())
}

wire_codec::value_table! {
    IndexReferenceType, "mp4.sidx.reference_type", media_standards::ISO_14496_12_2026, "8.14.3.3",
    [
        (Exact(0), Assigned, "Media", "The referenced range contains a media subsegment."),
        (Exact(1), Assigned, "Index", "The referenced range contains another segment index."),
    ]
}

wire_codec::value_table! {
    StreamAccessPointType, "mp4.sidx.sap_type", media_standards::ISO_14496_12_2026, "Annex I.3",
    [
        (Exact(0), Unspecified, "Unspecified", "No specific stream access point type is signalled."),
        (Exact(1), Assigned, "Type1", "All access units decode correctly and the first in decoding order is also first in presentation order."),
        (Exact(2), Assigned, "Type2", "All access units decode correctly, including units presented before the first in decoding order."),
        (Exact(3), Assigned, "Type3", "Earlier presentation units can be undecodable. Continuous correct output starts no later than the presentation time of the first decoded unit."),
        (Exact(4), Assigned, "Type4", "Gradual recovery. Continuous correct output starts after the presentation time of the first unit in decoding order."),
        (Exact(5), Assigned, "Type5", "The earliest presentation unit decodes correctly, followed by a gap before continuous correct output."),
        (Exact(StreamAccessPointType::LAST_DEFINED as u64), Assigned, "Type6", "Correct output starts after the earliest presentation time and has a gap before continuous recovery."),
        (Exact(7), Reserved, "Reserved", "Reserved access point type."),
    ]
}

/// Entry inside `SegmentIndexBox` (`sidx`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "sidx_reference", spec = media_standards::ISO_14496_12_2026, syntax = "8.14.3.2", semantics = "8.14.3.3")]
#[wire_scope(
    word0,
    doc = "First 32-bit big-endian word packing 1-bit reference_type and 31-bit referenced_size."
)]
#[wire_scope(
    word2,
    doc = "Third 32-bit big-endian word packing 1-bit starts_with_sap, 3-bit sap_type, and 28-bit sap_delta_time."
)]
pub struct SegmentIndexReference {
    /// Selects a media subsegment (0) or another segment index box (1) as the target of this reference.
    #[wire(values = IndexReferenceType)]
    pub reference_type: bool,
    /// Byte distance to the next referenced item, or to the end of the material for the last entry.
    #[wire(domain = Numeric)]
    pub referenced_size: u32,
    /// 32-bit presentation duration covered by this reference in enclosing sidx timescale ticks.
    #[wire(domain = Numeric)]
    pub subsegment_duration: u32,
    /// One means the subsegment starts with a Stream Access Point (SAP). Zero means it does not.
    #[wire(domain = Flag)]
    pub starts_with_sap: bool,
    /// 3-bit Stream Access Point (SAP) type (1..=6 for defined SAP types, 0 when unknown or not signaled).
    #[wire(values = StreamAccessPointType)]
    pub sap_type: u8,
    /// 28-bit time delta from the earliest presentation time of this subsegment to the first SAP in enclosing sidx timescale ticks.
    #[wire(domain = Numeric)]
    pub sap_delta_time: u32,
}

impl StreamAccessPointType {
    const LAST_DEFINED: u8 = 6;
}

impl SegmentIndexReference {
    fn check_sap_type(value: u8) -> Mp4FormatResult<u8> {
        if value > StreamAccessPointType::LAST_DEFINED {
            return Err(Mp4FormatError::InvalidField {
                box_type: FourCC::SIDX,
                field: "sap_type",
                reason: format!("reserved or out-of-range SAP type {value}"),
            });
        }
        Ok(value)
    }
}

impl WireInspect for SegmentIndexReference {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let (reference_type, referenced_size) =
            c.msb_fields::<4, _, _, Mp4FormatError, _>(f.word0, |b| {
                let reference_type = b.bit(f.reference_type)?;
                let referenced_size = b.u32_bits(f.referenced_size, 31)?;
                Ok((reference_type, referenced_size))
            })?;
        let subsegment_duration = c.u32_be(f.subsegment_duration)?;
        let (starts_with_sap, sap_type, sap_delta_time) = c
            .msb_fields::<4, _, _, Mp4FormatError, _>(f.word2, |b| {
                let starts_with_sap = b.bit(f.starts_with_sap)?;
                let sap_type = b.try_map_bits(f.sap_type, 3, |v| Self::check_sap_type(v as u8))?;
                let sap_delta_time = b.u32_bits(f.sap_delta_time, 28)?;
                Ok((starts_with_sap, sap_type, sap_delta_time))
            })?;
        Ok(Self {
            reference_type,
            referenced_size,
            subsegment_duration,
            starts_with_sap,
            sap_type,
            sap_delta_time,
        })
    }
}

/// `SegmentIndexBox` (`sidx` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "sidx", spec = media_standards::ISO_14496_12_2026, syntax = "8.14.3.2", semantics = "8.14.3.3", constraint = "8.14.3.1")]
#[wire_transient(
    reserved,
    domain = Reserved,
    constraint = "4.2.4",
    doc = "16 bits before reference_count. Readers accept any value and writers emit zero."
)]
#[wire_transient(
    reference_count,
    domain = Numeric,
    doc = "Number of 12-byte references indexing one or more subsegments."
)]
pub struct SegmentIndexBox {
    /// FullBox version and flags. Version 0 uses 32-bit earliest_presentation_time and first_offset, while version 1 uses 64-bit.
    #[wire(domain = Structure)]
    pub full_header: FullBoxHeader,
    /// Identifier of the reference stream, shared by parent and child segment indexes.
    #[wire(domain = Identifier)]
    pub reference_id: u32,
    /// Timebase in ticks per second used by earliest_presentation_time, subsegment_duration, and sap_delta_time.
    #[wire(domain = Numeric)]
    pub timescale: u32,
    /// Earliest presentation time of the reference stream in the first indexed subsegment in sidx timescale ticks (32-bit in v0, 64-bit in v1).
    #[wire(domain = Numeric)]
    pub earliest_presentation_time: u64,
    /// Byte offset of the first indexed media from the end of this sidx in an integrated file,
    /// or from the start of the top-level segment in a separate media file.
    #[wire(domain = Numeric)]
    pub first_offset: u64,
    /// Contiguous subsegment or nested sidx index entries, indexed in segment order (0..reference_count).
    #[wire(domain = Structure)]
    pub references: Vec<SegmentIndexReference>,
}

impl SegmentIndexBox {
    fn check_reference_count(count: u16) -> Mp4FormatResult<u16> {
        if count == 0 {
            return Err(Mp4FormatError::InvalidField {
                box_type: FourCC::SIDX,
                field: "reference_count",
                reason: "a segment index must reference at least one subsegment".to_owned(),
            });
        }
        Ok(count)
    }
}

impl WireInspect for SegmentIndexBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, |c| {
            FullBoxHeader::decode_v0_v1(c, FourCC::SIDX)
        })?;
        let reference_id = c.u32_be(f.reference_id)?;
        let timescale = c.u32_be(f.timescale)?;
        let (earliest_presentation_time, first_offset) = if full_header.version == 0 {
            (
                u64::from(c.u32_be(f.earliest_presentation_time)?),
                u64::from(c.u32_be(f.first_offset)?),
            )
        } else {
            (
                c.u64_be(f.earliest_presentation_time)?,
                c.u64_be(f.first_offset)?,
            )
        };
        c.u16_be(f.reserved)?;
        let count = usize::from(c.try_map_u16_be(f.reference_count, Self::check_reference_count)?);
        let expected = count
            .checked_mul(12)
            .ok_or(Mp4FormatError::SizeOverflow("sidx references"))?;
        if c.remaining() < expected {
            return Err(Mp4FormatError::BoxTruncated {
                box_type: FourCC::SIDX,
                expected: expected as u64,
                actual: c.remaining() as u64,
            });
        }
        let references = c.table_entries(f.references, count, |ec, idx| {
            ec.scope_indexed(f.references, idx, SegmentIndexReference::decode_wire)
        })?;
        Ok(Self {
            full_header,
            reference_id,
            timescale,
            earliest_presentation_time,
            first_offset,
            references,
        })
    }
}

impl WireDecode for SegmentIndexBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for SegmentIndexBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.transaction(|writer| {
            let count = u16::try_from(self.references.len())
                .map_err(|_| Mp4FormatError::SizeOverflow("sidx reference count"))?;
            FullBoxHeader::require_v0_v1(FourCC::SIDX, self.full_header.version)?;
            Self::check_reference_count(count)?;
            let use_v1 = self.full_header.version == 1
                || self.earliest_presentation_time > u64::from(u32::MAX)
                || self.first_offset > u64::from(u32::MAX);
            let version = u8::from(use_v1);
            FullBoxHeader::new(version, self.full_header.flags).encode(writer)?;
            writer.write_u32_be(self.reference_id);
            writer.write_u32_be(self.timescale);
            if version == 0 {
                writer.write_u32_be(self.earliest_presentation_time as u32);
                writer.write_u32_be(self.first_offset as u32);
            } else {
                writer.write_u64_be(self.earliest_presentation_time);
                writer.write_u64_be(self.first_offset);
            }
            writer.write_u16_be(0);
            writer.write_u16_be(count);
            for r in &self.references {
                if r.referenced_size > 0x7FFF_FFFF {
                    return Err(Mp4FormatError::InvalidField {
                        box_type: FourCC::SIDX,
                        field: "referenced_size",
                        reason: "exceeds 31-bit field".to_owned(),
                    });
                }
                SegmentIndexReference::check_sap_type(r.sap_type)?;
                if r.sap_delta_time > 0x0FFF_FFFF {
                    return Err(Mp4FormatError::InvalidField {
                        box_type: FourCC::SIDX,
                        field: "sap_delta_time",
                        reason: "exceeds 28-bit field".to_owned(),
                    });
                }
                let w0 = (u32::from(r.reference_type) << 31) | (r.referenced_size & 0x7FFF_FFFF);
                let w2 = (u32::from(r.starts_with_sap) << 31)
                    | (u32::from(r.sap_type & 0x07) << 28)
                    | (r.sap_delta_time & 0x0FFF_FFFF);
                writer.write_u32_be(w0);
                writer.write_u32_be(r.subsegment_duration);
                writer.write_u32_be(w2);
            }
            Ok(())
        })
    }
}

/// Level-assigned byte range inside a `Subsegment`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "ssix_range", spec = media_standards::ISO_14496_12_2026, syntax = "8.14.4.2", semantics = "8.14.4.3")]
pub struct SubsegmentRange {
    /// 8-bit level identifier assigned to this byte range (referencing the levels declared in leva).
    #[wire(domain = Identifier)]
    pub level: u8,
    /// 24-bit byte length. Zero in the last entry denotes the remaining bytes of the segment.
    #[wire(domain = Numeric)]
    pub range_size: u32,
}

impl WireInspect for SubsegmentRange {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        Ok(Self {
            level: c.u8(f.level)?,
            range_size: c.u24_be(f.range_size)?,
        })
    }
}

/// Single subsegment inside `SubsegmentIndexBox` (`ssix`).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "ssix_subsegment", spec = media_standards::ISO_14496_12_2026, syntax = "8.14.4.2", semantics = "8.14.4.3")]
#[wire_transient(
    range_count,
    domain = Numeric,
    doc = "Number of four-byte level ranges for this subsegment, at least two."
)]
pub struct Subsegment {
    /// Contiguous level-assigned byte ranges partitioning this subsegment, indexed in byte order (0..range_count).
    #[wire(domain = Structure)]
    pub ranges: Vec<SubsegmentRange>,
}

fn check_ssix_count(field: &'static str, count: u32, minimum: u32) -> Mp4FormatResult<u32> {
    if count < minimum {
        return Err(Mp4FormatError::InvalidField {
            box_type: FourCC::SSIX,
            field,
            reason: format!("expected at least {minimum}, got {count}"),
        });
    }
    Ok(count)
}

impl WireInspect for Subsegment {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let range_count =
            c.try_map_u32_be(f.range_count, |n| check_ssix_count("range_count", n, 2))? as usize;
        let expected = range_count
            .checked_mul(4)
            .ok_or(Mp4FormatError::SizeOverflow("ssix ranges"))?;
        if c.remaining() < expected {
            return Err(Mp4FormatError::BoxTruncated {
                box_type: FourCC::SSIX,
                expected: expected as u64,
                actual: c.remaining() as u64,
            });
        }
        let mut ranges = Vec::with_capacity(range_count);
        for idx in 0..range_count {
            ranges.push(c.scope_indexed(f.ranges, idx as u32, SubsegmentRange::decode_wire)?);
        }
        Ok(Self { ranges })
    }
}

/// `SubsegmentIndexBox` (`ssix` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "ssix", spec = media_standards::ISO_14496_12_2026, syntax = "8.14.4.2", semantics = "8.14.4.3")]
#[wire_transient(
    subsegment_count,
    domain = Numeric,
    doc = "Positive subsegment count, equal to reference_count in the immediately preceding sidx."
)]
pub struct SubsegmentIndexBox {
    /// FullBox version (must be 0) and flags for this subsegment index box.
    #[wire(domain = Structure)]
    pub full_header: FullBoxHeader,
    /// Per-subsegment level range tables corresponding sequentially to the preceding sidx entries (0..subsegment_count).
    #[wire(domain = Structure)]
    pub subsegments: Vec<Subsegment>,
}

impl WireInspect for SubsegmentIndexBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, |c| FullBoxHeader::decode_v0(c, FourCC::SSIX))?;
        let subsegment_count = c.try_map_u32_be(f.subsegment_count, |n| {
            check_ssix_count("subsegment_count", n, 1)
        })? as usize;
        let min_bytes = subsegment_count
            .checked_mul(4)
            .ok_or(Mp4FormatError::SizeOverflow("ssix subsegments"))?;
        if c.remaining() < min_bytes {
            return Err(Mp4FormatError::BoxTruncated {
                box_type: FourCC::SSIX,
                expected: min_bytes as u64,
                actual: c.remaining() as u64,
            });
        }
        let mut subsegments = Vec::with_capacity(subsegment_count);
        for idx in 0..subsegment_count {
            subsegments.push(c.scope_indexed(
                f.subsegments,
                idx as u32,
                Subsegment::decode_wire,
            )?);
        }
        Ok(Self {
            full_header,
            subsegments,
        })
    }
}

impl WireDecode for SubsegmentIndexBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for SubsegmentIndexBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.transaction(|writer| {
            let count = u32::try_from(self.subsegments.len())
                .map_err(|_| Mp4FormatError::SizeOverflow("ssix subsegment count"))?;
            check_ssix_count("subsegment_count", count, 1)?;
            self.full_header.encode_v0(writer, FourCC::SSIX)?;
            writer.write_u32_be(count);
            for sub in &self.subsegments {
                let range_count = u32::try_from(sub.ranges.len())
                    .map_err(|_| Mp4FormatError::SizeOverflow("ssix range count"))?;
                writer.write_u32_be(check_ssix_count("range_count", range_count, 2)?);
                for r in &sub.ranges {
                    writer.write_u8(r.level);
                    writer.write_u24_be(r.range_size)?;
                }
            }
            Ok(())
        })
    }
}

/// `ProducerReferenceTimeBox` (`prft` FullBox payload).
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "prft", spec = media_standards::ISO_14496_12_2026, syntax = "8.14.5.2", semantics = "8.14.5.3")]
pub struct ProducerReferenceTimeBox {
    /// Version 0 carries a 32-bit media time and version 1 a 64-bit value. Flags select encoder input (0),
    /// encoder output (1), fragment finalization (2), file write (4), a consistent arbitrary association (8)
    /// or a live wall-clock association (24).
    #[wire(domain = Structure)]
    pub full_header: FullBoxHeader,
    /// Track identifier of the reference track whose media timeline media_time is expressed on.
    #[wire(domain = Identifier)]
    pub reference_track_id: u32,
    /// 64-bit NTP-format wall-clock timestamp (32-bit seconds since 1900-01-01 and 32-bit fraction) corresponding to media_time.
    #[wire(domain = Numeric)]
    pub ntp_timestamp: u64,
    /// Media time on the reference track's mdhd timescale aligned with ntp_timestamp (32-bit in v0, 64-bit in v1).
    #[wire(domain = Numeric)]
    pub media_time: u64,
}

impl WireInspect for ProducerReferenceTimeBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, |c| {
            FullBoxHeader::decode_v0_v1(c, FourCC::PRFT)
        })?;
        let reference_track_id = c.u32_be(f.reference_track_id)?;
        let ntp_timestamp = c.u64_be(f.ntp_timestamp)?;
        let media_time = if full_header.version == 0 {
            u64::from(c.u32_be(f.media_time)?)
        } else {
            c.u64_be(f.media_time)?
        };
        Ok(Self {
            full_header,
            reference_track_id,
            ntp_timestamp,
            media_time,
        })
    }
}

impl WireDecode for ProducerReferenceTimeBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for ProducerReferenceTimeBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        FullBoxHeader::require_v0_v1(FourCC::PRFT, self.full_header.version)?;
        let version =
            u8::from(self.full_header.version == 1 || self.media_time > u64::from(u32::MAX));
        FullBoxHeader::new(version, self.full_header.flags).encode(writer)?;
        writer.write_u32_be(self.reference_track_id);
        writer.write_u64_be(self.ntp_timestamp);
        if version == 0 {
            writer.write_u32_be(self.media_time as u32);
        } else {
            writer.write_u64_be(self.media_time);
        }
        Ok(())
    }
}

/// `EventMessageBox` (`emsg` FullBox v0/v1 payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "emsg", spec = media_standards::ISO_23009_1_2026, syntax = "5.10.3.3.3", semantics = "5.10.3.3.4")]
pub struct EventMessageBox {
    /// Version 0 starts with the strings, version 1 starts with timing. Flag 0x1 updates an event and 0x2 repeats it, within the same scheme, value and id.
    #[wire(domain = Structure)]
    pub full_header: FullBoxHeader,
    /// NUL-terminated UTF-8 URI identifying the event message scheme (encoded before timing fields in v0 and after id in v1).
    #[wire(domain = Text)]
    pub scheme_id_uri: String,
    /// NUL-terminated UTF-8 scheme-specific event value or subtype immediately following scheme_id_uri.
    #[wire(domain = Text)]
    pub value: String,
    /// Timebase in ticks per second used by presentation_time and event_duration.
    #[wire(domain = Numeric)]
    pub timescale: u32,
    /// `presentation_time_delta` in v0, absolute `presentation_time` in v1.
    #[wire(domain = Numeric)]
    pub presentation_time: u64,
    /// 32-bit event duration in emsg timescale ticks, or 0xFFFF_FFFF if the duration is unknown.
    #[wire(domain = Numeric)]
    pub event_duration: u32,
    /// 32-bit identifier uniquely distinguishing this event message within its scheme_id_uri and value.
    #[wire(domain = Identifier)]
    pub id: u32,
    /// Remaining box bytes carrying the scheme-specific event message payload.
    #[wire(domain = Opaque)]
    pub message_data: Bytes,
}

impl WireInspect for EventMessageBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, |c| {
            FullBoxHeader::decode_v0_v1(c, FourCC::EMSG)
        })?;
        match full_header.version {
            0 => {
                let scheme_id_uri =
                    read_nul_utf8(c, f.scheme_id_uri, FourCC::EMSG, "scheme_id_uri")?;
                let value = read_nul_utf8(c, f.value, FourCC::EMSG, "value")?;
                let timescale = c.try_map_u32_be(f.timescale, |ts| {
                    if ts == 0 {
                        Err(Mp4FormatError::InvalidField {
                            box_type: FourCC::EMSG,
                            field: "timescale",
                            reason: "emsg timescale must be non-zero".to_owned(),
                        })
                    } else {
                        Ok(ts)
                    }
                })?;
                let presentation_time = u64::from(c.u32_be(f.presentation_time)?);
                let event_duration = c.u32_be(f.event_duration)?;
                let id = c.u32_be(f.id)?;
                let message_data = c.remaining_bytes(f.message_data);
                Ok(Self {
                    full_header,
                    scheme_id_uri,
                    value,
                    timescale,
                    presentation_time,
                    event_duration,
                    id,
                    message_data,
                })
            }
            1 => {
                let timescale = c.try_map_u32_be(f.timescale, |ts| {
                    if ts == 0 {
                        Err(Mp4FormatError::InvalidField {
                            box_type: FourCC::EMSG,
                            field: "timescale",
                            reason: "emsg timescale must be non-zero".to_owned(),
                        })
                    } else {
                        Ok(ts)
                    }
                })?;
                let presentation_time = c.u64_be(f.presentation_time)?;
                let event_duration = c.u32_be(f.event_duration)?;
                let id = c.u32_be(f.id)?;
                let scheme_id_uri =
                    read_nul_utf8(c, f.scheme_id_uri, FourCC::EMSG, "scheme_id_uri")?;
                let value = read_nul_utf8(c, f.value, FourCC::EMSG, "value")?;
                let message_data = c.remaining_bytes(f.message_data);
                Ok(Self {
                    full_header,
                    scheme_id_uri,
                    value,
                    timescale,
                    presentation_time,
                    event_duration,
                    id,
                    message_data,
                })
            }
            _ => unreachable!("version checked by decode_v0_v1"),
        }
    }
}

impl WireDecode for EventMessageBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for EventMessageBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        if self.scheme_id_uri.contains('\0') {
            return Err(Mp4FormatError::InvalidField {
                box_type: FourCC::EMSG,
                field: "scheme_id_uri",
                reason: "scheme_id_uri must not contain embedded NUL".to_owned(),
            });
        }
        if self.timescale == 0 {
            return Err(Mp4FormatError::InvalidField {
                box_type: FourCC::EMSG,
                field: "timescale",
                reason: "emsg timescale must be non-zero".to_owned(),
            });
        }
        if self.value.contains('\0') {
            return Err(Mp4FormatError::InvalidField {
                box_type: FourCC::EMSG,
                field: "value",
                reason: "value must not contain embedded NUL".to_owned(),
            });
        }
        let version = self.full_header.version;
        match version {
            0 => {
                let delta = u32::try_from(self.presentation_time).map_err(|_| {
                    Mp4FormatError::InvalidField {
                        box_type: FourCC::EMSG,
                        field: "presentation_time",
                        reason: format!(
                            "emsg v0 presentation_time_delta {} exceeds u32::MAX",
                            self.presentation_time
                        ),
                    }
                })?;
                FullBoxHeader::new(0, self.full_header.flags).encode(writer)?;
                writer.write_slice(self.scheme_id_uri.as_bytes());
                writer.write_u8(0);
                writer.write_slice(self.value.as_bytes());
                writer.write_u8(0);
                writer.write_u32_be(self.timescale);
                writer.write_u32_be(delta);
                writer.write_u32_be(self.event_duration);
                writer.write_u32_be(self.id);
            }
            1 => {
                FullBoxHeader::new(1, self.full_header.flags).encode(writer)?;
                writer.write_u32_be(self.timescale);
                writer.write_u64_be(self.presentation_time);
                writer.write_u32_be(self.event_duration);
                writer.write_u32_be(self.id);
                writer.write_slice(self.scheme_id_uri.as_bytes());
                writer.write_u8(0);
                writer.write_slice(self.value.as_bytes());
                writer.write_u8(0);
            }
            v => {
                return Err(Mp4FormatError::UnsupportedVersion {
                    box_type: FourCC::EMSG,
                    version: v,
                });
            }
        }
        writer.write_slice(&self.message_data);
        Ok(())
    }
}

/// Entry inside `TrackFragmentRandomAccessBox` (`tfra`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "tfra_entry", spec = media_standards::ISO_14496_12_2026, syntax = "8.8.10.2", semantics = "8.8.10.3")]
pub struct TrackFragmentRandomAccessEntry {
    /// Presentation time of the random access sample in track mdhd timescale ticks (32-bit in tfra v0, 64-bit in v1).
    #[wire(domain = Numeric)]
    pub time: u64,
    /// Byte offset from the start of the file to the moof box containing the sample (32-bit in tfra v0, 64-bit in v1).
    #[wire(domain = Numeric)]
    pub moof_offset: u64,
    /// 1-based index of the target traf within the referenced moof, encoded in length_size_of_traf_num + 1 bytes.
    #[wire(domain = Numeric)]
    pub traf_number: u32,
    /// 1-based index of the target trun within the referenced traf, encoded in length_size_of_trun_num + 1 bytes.
    #[wire(domain = Numeric)]
    pub trun_number: u32,
    /// The sample_delta field, encoded as one plus the sample number relative to the first sample of this trun.
    #[wire(domain = Numeric)]
    pub sample_number: u32,
}

#[derive(Clone, Copy)]
struct TfraDecodeCtx {
    version: u8,
    traf_bytes: usize,
    trun_bytes: usize,
    sample_bytes: usize,
}

impl WireInspectWith<TfraDecodeCtx> for TrackFragmentRandomAccessEntry {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(c: &mut C, ctx: TfraDecodeCtx) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let (time, moof_offset) = match ctx.version {
            0 => (
                u64::from(c.u32_be(f.time)?),
                u64::from(c.u32_be(f.moof_offset)?),
            ),
            1 => (c.u64_be(f.time)?, c.u64_be(f.moof_offset)?),
            v => {
                return Err(Mp4FormatError::UnsupportedVersion {
                    box_type: FourCC::TFRA,
                    version: v,
                });
            }
        };
        let traf_number = read_be_uint(c, f.traf_number, ctx.traf_bytes)?;
        let trun_number = read_be_uint(c, f.trun_number, ctx.trun_bytes)?;
        let sample_number = read_be_uint(c, f.sample_number, ctx.sample_bytes)?;
        Ok(Self {
            time,
            moof_offset,
            traf_number,
            trun_number,
            sample_number,
        })
    }
}

/// `TrackFragmentRandomAccessBox` (`tfra` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "tfra", spec = media_standards::ISO_14496_12_2026, syntax = "8.8.10.2", semantics = "8.8.10.3", constraint = "8.8.10.1")]
#[wire_scope(
    length_sizes,
    doc = "32-bit big-endian bitfield packing 26 reserved bits and the three 2-bit entry index width codes."
)]
#[wire_transient(
    reserved,
    domain = Reserved,
    constraint = "4.2.4",
    doc = "Upper 26 bits of length_sizes. Readers accept any value and writers emit zero."
)]
#[wire_transient(
    number_of_entry,
    domain = Numeric,
    doc = "Number of mappings. Zero signals that every sample of this track is a sync sample."
)]
pub struct TrackFragmentRandomAccessBox {
    /// FullBox version and flags. Version 0 uses 32-bit time and moof_offset per entry, while version 1 uses 64-bit.
    #[wire(domain = Structure)]
    pub full_header: FullBoxHeader,
    /// Track identifier matching tkhd.track_id for the random access points listed in entries.
    #[wire(domain = Identifier)]
    pub track_id: u32,
    /// 2-bit width code (0..=3) setting each entry's traf_number wire length to value + 1 bytes.
    #[wire(domain = Numeric)]
    pub length_size_of_traf_num: u8,
    /// 2-bit width code (0..=3) setting each entry's trun_number wire length to value + 1 bytes.
    #[wire(domain = Numeric)]
    pub length_size_of_trun_num: u8,
    /// 2-bit width code (0..=3) setting each entry's sample_number wire length to value + 1 bytes.
    #[wire(domain = Numeric)]
    pub length_size_of_sample_num: u8,
    /// Random access index entries mapping presentation times to moof offsets and 1-based traf/trun/sample indices (0..number_of_entry).
    #[wire(domain = Structure)]
    pub entries: Vec<TrackFragmentRandomAccessEntry>,
}

impl WireInspect for TrackFragmentRandomAccessBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        Self::decode_with_track_check(c, |_| Ok(()))
    }
}

impl TrackFragmentRandomAccessBox {
    fn decode_with_track_check<C: ByteCursor>(
        c: &mut C,
        check_track: impl FnOnce(u32) -> Mp4FormatResult<()>,
    ) -> Mp4FormatResult<Self> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, |c| {
            FullBoxHeader::decode_v0_v1(c, FourCC::TFRA)
        })?;
        let track_id = c.try_map_u32_be(f.track_id, |id| check_track(id).map(|()| id))?;
        let (length_size_of_traf_num, length_size_of_trun_num, length_size_of_sample_num) =
            c.msb_fields::<4, _, _, Mp4FormatError, _>(f.length_sizes, |b| {
                b.u32_bits(f.reserved, 26)?;
                let traf = b.u8_bits(f.length_size_of_traf_num, 2)?;
                let trun = b.u8_bits(f.length_size_of_trun_num, 2)?;
                let sample = b.u8_bits(f.length_size_of_sample_num, 2)?;
                Ok((traf, trun, sample))
            })?;
        let count = c.u32_be(f.number_of_entry)? as usize;

        let ctx = TfraDecodeCtx {
            version: full_header.version,
            traf_bytes: usize::from(length_size_of_traf_num) + 1,
            trun_bytes: usize::from(length_size_of_trun_num) + 1,
            sample_bytes: usize::from(length_size_of_sample_num) + 1,
        };
        let entry_bytes = (if full_header.version == 0 { 8 } else { 16 })
            + ctx.traf_bytes
            + ctx.trun_bytes
            + ctx.sample_bytes;
        let expected = count
            .checked_mul(entry_bytes)
            .ok_or(Mp4FormatError::SizeOverflow("tfra entries"))?;
        if c.remaining() < expected {
            return Err(Mp4FormatError::BoxTruncated {
                box_type: FourCC::TFRA,
                expected: expected as u64,
                actual: c.remaining() as u64,
            });
        }
        let entries = c.table_entries(f.entries, count, |ec, idx| {
            ec.scope_indexed(f.entries, idx, |sc| {
                TrackFragmentRandomAccessEntry::decode_wire_with(sc, ctx)
            })
        })?;
        Ok(Self {
            full_header,
            track_id,
            length_size_of_traf_num,
            length_size_of_trun_num,
            length_size_of_sample_num,
            entries,
        })
    }
}

impl WireDecode for TrackFragmentRandomAccessBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for TrackFragmentRandomAccessBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.transaction(|writer| {
            FullBoxHeader::require_v0_v1(FourCC::TFRA, self.full_header.version)?;
            if self.length_size_of_traf_num > 3
                || self.length_size_of_trun_num > 3
                || self.length_size_of_sample_num > 3
            {
                return Err(Mp4FormatError::InvalidField {
                    box_type: FourCC::TFRA,
                    field: "length_size",
                    reason: "length_size_of_* must be in 0..=3".to_owned(),
                });
            }
            let count = u32::try_from(self.entries.len())
                .map_err(|_| Mp4FormatError::SizeOverflow("tfra entry count"))?;
            let use_v1 = self.full_header.version >= 1
                || self
                    .entries
                    .iter()
                    .any(|e| e.time > u64::from(u32::MAX) || e.moof_offset > u64::from(u32::MAX));
            let version = u8::from(use_v1);
            FullBoxHeader::new(version, self.full_header.flags).encode(writer)?;
            writer.write_u32_be(self.track_id);
            let packed = (u32::from(self.length_size_of_traf_num & 0x03) << 4)
                | (u32::from(self.length_size_of_trun_num & 0x03) << 2)
                | u32::from(self.length_size_of_sample_num & 0x03);
            writer.write_u32_be(packed);
            writer.write_u32_be(count);
            let traf_len = usize::from(self.length_size_of_traf_num) + 1;
            let trun_len = usize::from(self.length_size_of_trun_num) + 1;
            let sample_len = usize::from(self.length_size_of_sample_num) + 1;
            for e in &self.entries {
                if version == 0 {
                    writer.write_u32_be(e.time as u32);
                    writer.write_u32_be(e.moof_offset as u32);
                } else {
                    writer.write_u64_be(e.time);
                    writer.write_u64_be(e.moof_offset);
                }
                write_be_uint(writer, e.traf_number, traf_len, "traf_number")?;
                write_be_uint(writer, e.trun_number, trun_len, "trun_number")?;
                write_be_uint(writer, e.sample_number, sample_len, "sample_number")?;
            }
            Ok(())
        })
    }
}

/// `MovieFragmentRandomAccessOffsetBox` (`mfro` FullBox payload).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "mfro", spec = media_standards::ISO_14496_12_2026, syntax = "8.8.11.2", semantics = "8.8.11.3", constraint = "8.8.11.1")]
pub struct MovieFragmentRandomAccessOffsetBox {
    /// FullBox version and flags for this movie fragment random access offset box.
    #[wire(domain = Structure)]
    pub full_header: FullBoxHeader,
    /// The parent_size field counts all bytes of the enclosing mfra, including its header and this mfro.
    #[wire(domain = Numeric)]
    pub size: u32,
}

impl MovieFragmentRandomAccessOffsetBox {
    fn decode_offset<C: ByteCursor>(
        c: &mut C,
        check_size: impl FnOnce(u32) -> Mp4FormatResult<()>,
    ) -> Mp4FormatResult<Self> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, |c| FullBoxHeader::decode_v0(c, FourCC::MFRO))?;
        let size = c.try_map_u32_be(f.size, |size| check_size(size).map(|()| size))?;
        Ok(Self { full_header, size })
    }
}

impl WireInspect for MovieFragmentRandomAccessOffsetBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        Self::decode_offset(c, |_| Ok(()))
    }
}

impl WireDecode for MovieFragmentRandomAccessOffsetBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for MovieFragmentRandomAccessOffsetBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.full_header.encode_v0(writer, FourCC::MFRO)?;
        writer.write_u32_be(self.size);
        Ok(())
    }
}

/// `MovieFragmentRandomAccessBox` (`mfra`).
#[derive(Debug, Default, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "mfra", spec = media_standards::ISO_14496_12_2026, syntax = "8.8.9.2", constraint = "8.8.9.1")]
#[wire_scope(
    child_box,
    doc = "Indexed child box entry parsed sequentially inside mfra."
)]
#[wire_scope(
    box_header,
    doc = "Standard box header delimiting a child box inside mfra."
)]
#[wire_scope(
    box_payload,
    doc = "Bounded payload byte range of a child box inside mfra."
)]
#[wire_transient(
    unknown_box,
    domain = Opaque,
    doc = "Payload of an extension box preceding the final mfro."
)]
pub struct MovieFragmentRandomAccessBox {
    /// At most one tfra per track. An absent table does not imply that every sample is a sync sample.
    #[wire(domain = Structure)]
    pub tfras: Vec<TrackFragmentRandomAccessBox>,
    /// Required final child recording the total byte size of the enclosing mfra for backward lookup.
    #[wire(domain = Structure)]
    pub mfro: MovieFragmentRandomAccessOffsetBox,
}

impl MovieFragmentRandomAccessBox {
    fn record_track(seen: &mut HashSet<u32>, track_id: u32) -> Mp4FormatResult<()> {
        if !seen.insert(track_id) {
            return Err(Mp4FormatError::InvalidField {
                box_type: FourCC::MFRA,
                field: "tfras",
                reason: format!("multiple tfra boxes for track {track_id}"),
            });
        }
        Ok(())
    }

    pub(crate) fn decode_payload<C: ByteCursor>(
        c: &mut C,
        header_size: Option<u64>,
    ) -> Mp4FormatResult<Self> {
        let payload_size = c.remaining() as u64;
        let f = &Self::F;
        let mut tfras = Vec::new();
        let mut seen = HashSet::new();
        let mut mfro = None;
        decode_child_boxes(c, f.child_box, f.box_header, f.box_payload, |hdr, sub| {
            if mfro.is_some() {
                return Err(Mp4FormatError::InvalidField {
                    box_type: FourCC::MFRA,
                    field: "mfro",
                    reason: "mfro must be the final child".to_owned(),
                });
            }
            let t = hdr.box_type;
            if t == FourCC::TFRA {
                let idx = tfras.len() as u32;
                let parsed = sub.scope_indexed(f.tfras, idx, |sc| {
                    TrackFragmentRandomAccessBox::decode_with_track_check(sc, |id| {
                        Self::record_track(&mut seen, id)
                    })
                })?;
                finish_exact_sub(sub)?;
                tfras.push(parsed);
            } else if t == FourCC::MFRO {
                let parsed = sub.scope(f.mfro, |c| {
                    MovieFragmentRandomAccessOffsetBox::decode_offset(c, |size| {
                        // A bare payload can have either a compact or a large-size header.
                        let actual = u64::from(size).checked_sub(payload_size);
                        let valid = match header_size {
                            Some(expected) => actual == Some(expected),
                            None => matches!(actual, Some(8 | 16)),
                        };
                        if !valid {
                            return Err(Mp4FormatError::InvalidField {
                                box_type: FourCC::MFRO,
                                field: "size",
                                reason: format!(
                                    "mfra size {size} is inconsistent with {payload_size} payload bytes and header {header_size:?}"
                                ),
                            });
                        }
                        Ok(())
                    })
                })?;
                finish_exact_sub(sub)?;
                mfro = Some(parsed);
            } else {
                sub.advance(f.unknown_box, sub.remaining())?;
            }
            Ok(())
        })?;
        let mfro = mfro.ok_or(Mp4FormatError::MissingRequiredBox {
            parent: FourCC::MFRA,
            child: FourCC::MFRO,
        })?;
        Ok(Self { tfras, mfro })
    }
}

impl WireInspect for MovieFragmentRandomAccessBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        Self::decode_payload(c, None)
    }
}

impl WireDecode for MovieFragmentRandomAccessBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for MovieFragmentRandomAccessBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.transaction(|writer| {
            let start = writer.len();
            let mut seen = HashSet::new();
            for tfra in &self.tfras {
                Self::record_track(&mut seen, tfra.track_id)?;
                writer.write_slice(&encode_box(FourCC::TFRA, tfra)?);
            }
            // mfro.size includes the compact mfra header and the final 16-byte mfro.
            let size = (writer.len() - start)
                .checked_add(8 + 16)
                .and_then(|v| u32::try_from(v).ok())
                .ok_or(Mp4FormatError::SizeOverflow("mfra total size"))?;
            let offset = MovieFragmentRandomAccessOffsetBox { size, ..self.mfro };
            writer.write_slice(&encode_box(FourCC::MFRO, &offset)?);
            Ok(())
        })
    }
}

wire_codec::value_table! {
    AssignmentType, "mp4.leva.assignment_type", media_standards::ISO_14496_12_2026, "8.8.13.3",
    [
        (Exact(LevelAssignmentKind::GROUP as u64), Assigned, "SampleGroup", "Use sample group description indices to assign samples to levels."),
        (Exact(LevelAssignmentKind::PARAMETERIZED_GROUP as u64), Assigned, "ParameterizedSampleGroup", "Use a sample group qualified by grouping_type_parameter."),
        (Exact(LevelAssignmentKind::TRACK_FRACTION as u64), Assigned, "TrackFraction", "Assign a track within a shared fragment."),
        (Exact(LevelAssignmentKind::INDEPENDENT_TRACK as u64), Assigned, "IndependentTrack", "Assign a track carried in separate interleaved fragments."),
        (Exact(LevelAssignmentKind::SUB_TRACK as u64), Assigned, "SubTrack", "Assign the samples of an identified sub-track."),
        (Range(5, 127), Reserved, "Reserved", "Reserved level assignment mechanism."),
    ]
}

/// Assignment kind for a single level in `LevelAssignmentBox` (`leva`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LevelAssignmentKind {
    SampleGroup {
        grouping_type: FourCC,
    },
    ParameterizedSampleGroup {
        grouping_type: FourCC,
        grouping_type_parameter: u32,
    },
    TrackFraction,
    IndependentTrack,
    SubTrack {
        sub_track_id: u32,
    },
    Other(u8),
}

impl LevelAssignmentKind {
    const GROUP: u8 = 0;
    const PARAMETERIZED_GROUP: u8 = 1;
    const TRACK_FRACTION: u8 = 2;
    const INDEPENDENT_TRACK: u8 = 3;
    const SUB_TRACK: u8 = 4;

    pub const fn assignment_type(&self) -> u8 {
        match self {
            Self::SampleGroup { .. } => Self::GROUP,
            Self::ParameterizedSampleGroup { .. } => Self::PARAMETERIZED_GROUP,
            Self::TrackFraction => Self::TRACK_FRACTION,
            Self::IndependentTrack => Self::INDEPENDENT_TRACK,
            Self::SubTrack { .. } => Self::SUB_TRACK,
            Self::Other(t) => *t,
        }
    }
}

/// Entry inside `LevelAssignmentBox` (`leva`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "leva_level", spec = media_standards::ISO_14496_12_2026, syntax = "8.8.13.2", semantics = "8.8.13.3")]
#[wire_scope(
    flags_byte,
    doc = "1-byte bitfield packing 1-bit padding_flag (bit 7) and 7-bit assignment_type (bits 6..0)."
)]
#[wire_transient(
    assignment_type,
    values = AssignmentType,
    doc = "Assigns a level by sample group (0), parameterized group (1), track in a shared fragment (2), track in separate interleaved fragments (3) or sub-track (4)."
)]
#[wire_transient(
    grouping_type,
    values = super::sample_group::GroupingType,
    doc = "4-byte sample grouping FourCC for this level, present when assignment_type is 0 or 1."
)]
#[wire_transient(
    grouping_type_parameter,
    domain = Contextual,
    doc = "Subtype defined by grouping_type for a parameterized sample group (assignment_type 1)."
)]
#[wire_transient(
    sub_track_id,
    domain = Identifier,
    doc = "32-bit sub-track identifier assigned to this level, present only when assignment_type is 4."
)]
pub struct LevelAssignment {
    /// Track identifier matching tkhd.track_id for the track associated with this level.
    #[wire(domain = Identifier)]
    pub track_id: u32,
    /// One permits completing the final mdat with zero bytes after retaining a prefix of levels. Zero gives no such guarantee.
    #[wire(domain = Flag)]
    pub padding_flag: bool,
    #[wire(skip)]
    pub kind: LevelAssignmentKind,
}

impl WireInspect for LevelAssignment {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        Self::decode_after(c, None)
    }
}

impl LevelAssignment {
    fn check_transition(previous: Option<u8>, current: u8) -> Mp4FormatResult<()> {
        // Only types 2 and 3 may precede a change of assignment mechanism.
        if let Some(previous) = previous
            && !matches!(
                previous,
                LevelAssignmentKind::TRACK_FRACTION | LevelAssignmentKind::INDEPENDENT_TRACK
            )
            && previous != current
        {
            return Err(Mp4FormatError::InvalidField {
                box_type: FourCC::LEVA,
                field: "assignment_type",
                reason: format!("expected type {previous} after the track prefix, got {current}"),
            });
        }
        Ok(())
    }

    fn decode_after<C: ByteCursor>(c: &mut C, previous: Option<u8>) -> Mp4FormatResult<Self> {
        let f = &Self::F;
        let track_id = c.u32_be(f.track_id)?;
        let (padding_flag, assignment_type) =
            c.msb_fields::<1, _, _, Mp4FormatError, _>(f.flags_byte, |b| {
                let padding_flag = b.bit(f.padding_flag)?;
                let assignment_type = b.try_map_bits(f.assignment_type, 7, |v| {
                    let v = v as u8;
                    if v > LevelAssignmentKind::SUB_TRACK {
                        return Err(Mp4FormatError::InvalidField {
                            box_type: FourCC::LEVA,
                            field: "assignment_type",
                            reason: format!(
                                "unsupported leva assignment_type {v} (expected 0..=4)"
                            ),
                        });
                    }
                    Self::check_transition(previous, v)?;
                    Ok(v)
                })?;
                Ok((padding_flag, assignment_type))
            })?;
        let kind = match assignment_type {
            LevelAssignmentKind::GROUP => LevelAssignmentKind::SampleGroup {
                grouping_type: FourCC::from_be_u32(c.u32_be(f.grouping_type)?),
            },
            LevelAssignmentKind::PARAMETERIZED_GROUP => {
                LevelAssignmentKind::ParameterizedSampleGroup {
                    grouping_type: FourCC::from_be_u32(c.u32_be(f.grouping_type)?),
                    grouping_type_parameter: c.u32_be(f.grouping_type_parameter)?,
                }
            }
            LevelAssignmentKind::TRACK_FRACTION => LevelAssignmentKind::TrackFraction,
            LevelAssignmentKind::INDEPENDENT_TRACK => LevelAssignmentKind::IndependentTrack,
            LevelAssignmentKind::SUB_TRACK => LevelAssignmentKind::SubTrack {
                sub_track_id: c.u32_be(f.sub_track_id)?,
            },
            other => {
                return Err(Mp4FormatError::InvalidField {
                    box_type: FourCC::LEVA,
                    field: "assignment_type",
                    reason: format!("unsupported leva assignment_type {other}"),
                });
            }
        };
        Ok(Self {
            track_id,
            padding_flag,
            kind,
        })
    }
}

/// `LevelAssignmentBox` (`leva` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "leva", spec = media_standards::ISO_14496_12_2026, syntax = "8.8.13.2", semantics = "8.8.13.3")]
#[wire_transient(level_count, domain = Numeric, doc = "Number of level assignments, at least two.")]
pub struct LevelAssignmentBox {
    /// FullBox version (must be 0) and flags for this level assignment box.
    #[wire(domain = Structure)]
    pub full_header: FullBoxHeader,
    /// An optional prefix of types 2 and 3 may be followed by levels of a single assignment type.
    #[wire(domain = Structure)]
    pub levels: Vec<LevelAssignment>,
}

impl LevelAssignmentBox {
    fn check_level_count(count: u8) -> Mp4FormatResult<u8> {
        if count < 2 {
            return Err(Mp4FormatError::InvalidField {
                box_type: FourCC::LEVA,
                field: "level_count",
                reason: format!("expected at least two levels, got {count}"),
            });
        }
        Ok(count)
    }
}

impl WireInspect for LevelAssignmentBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, |c| FullBoxHeader::decode_v0(c, FourCC::LEVA))?;
        let level_count = usize::from(c.try_map_u8(f.level_count, Self::check_level_count)?);
        let mut levels = Vec::with_capacity(level_count);
        let mut previous = None;
        for idx in 0..level_count {
            let level = c.scope_indexed(f.levels, idx as u32, |sc| {
                LevelAssignment::decode_after(sc, previous)
            })?;
            previous = Some(level.kind.assignment_type());
            levels.push(level);
        }
        Ok(Self {
            full_header,
            levels,
        })
    }
}

impl WireDecode for LevelAssignmentBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for LevelAssignmentBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        let mut previous = None;
        for level in &self.levels {
            let at = level.kind.assignment_type();
            if matches!(level.kind, LevelAssignmentKind::Other(_))
                || at > LevelAssignmentKind::SUB_TRACK
            {
                return Err(Mp4FormatError::InvalidField {
                    box_type: FourCC::LEVA,
                    field: "assignment_type",
                    reason: format!("unsupported leva assignment_type {at} (expected 0..=4)"),
                });
            }
            LevelAssignment::check_transition(previous, at)?;
            previous = Some(at);
        }
        let count = u8::try_from(self.levels.len())
            .map_err(|_| Mp4FormatError::SizeOverflow("leva level count"))?;
        Self::check_level_count(count)?;
        self.full_header.encode_v0(writer, FourCC::LEVA)?;
        writer.write_u8(count);
        for level in &self.levels {
            writer.write_u32_be(level.track_id);
            let byte = (u8::from(level.padding_flag) << 7) | (level.kind.assignment_type() & 0x7F);
            writer.write_u8(byte);
            match level.kind {
                LevelAssignmentKind::SampleGroup { grouping_type } => {
                    writer.write_slice(grouping_type.as_bytes());
                }
                LevelAssignmentKind::ParameterizedSampleGroup {
                    grouping_type,
                    grouping_type_parameter,
                } => {
                    writer.write_slice(grouping_type.as_bytes());
                    writer.write_u32_be(grouping_type_parameter);
                }
                LevelAssignmentKind::SubTrack { sub_track_id } => {
                    writer.write_u32_be(sub_track_id);
                }
                LevelAssignmentKind::TrackFraction | LevelAssignmentKind::IndependentTrack => {}
                LevelAssignmentKind::Other(other) => {
                    return Err(Mp4FormatError::InvalidField {
                        box_type: FourCC::LEVA,
                        field: "assignment_type",
                        reason: format!("unsupported leva assignment_type {other}"),
                    });
                }
            }
        }
        Ok(())
    }
}

/// `TrackExtensionPropertiesBox` (`trep` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "trep", spec = media_standards::ISO_14496_12_2026, syntax = "8.8.15.2", semantics = "8.8.15.3")]
#[wire_scope(
    child_box,
    doc = "Indexed child box entry parsed sequentially inside trep."
)]
#[wire_scope(
    box_header,
    doc = "Standard box header delimiting a child box inside trep."
)]
#[wire_scope(
    box_payload,
    doc = "Bounded payload byte range of a child box inside trep."
)]
pub struct TrackExtensionPropertiesBox {
    /// FullBox version (must be 0) and flags for this track extension properties box.
    #[wire(domain = Structure)]
    pub full_header: FullBoxHeader,
    /// Track identifier matching tkhd.track_id to which the child extension boxes apply.
    #[wire(domain = Identifier)]
    pub track_id: u32,
    /// Child extension boxes inside trep preserved as raw headers and payloads in encounter order.
    #[wire(domain = Opaque)]
    pub children: Vec<RawBox>,
}

impl WireInspect for TrackExtensionPropertiesBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, |c| FullBoxHeader::decode_v0(c, FourCC::TREP))?;
        let track_id = c.u32_be(f.track_id)?;
        let mut children = Vec::new();
        decode_child_boxes(c, f.child_box, f.box_header, f.box_payload, |hdr, sub| {
            let payload = sub.remaining_bytes(f.children);
            children.push(RawBox {
                header: hdr,
                payload,
            });
            Ok(())
        })?;
        Ok(Self {
            full_header,
            track_id,
            children,
        })
    }
}

impl WireDecode for TrackExtensionPropertiesBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for TrackExtensionPropertiesBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.transaction(|writer| {
            self.full_header.encode_v0(writer, FourCC::TREP)?;
            writer.write_u32_be(self.track_id);
            for raw in &self.children {
                writer.write_slice(&raw.encode_to_bytes()?);
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::BytesMut;
    use wire_codec::{BitHit, BitPos, BitSpan, NodeStatus, SyntaxTree};

    fn check_index<T>(raw: &[u8], box_type: FourCC) -> (T, SyntaxTree)
    where
        T: WireDecode<Error = Mp4FormatError>
            + WireInspect<Error = Mp4FormatError>
            + PartialEq
            + std::fmt::Debug,
    {
        let input = Bytes::from([raw, b"tail"].concat());
        let (parsed, suffix) = T::decode_prefix(input.clone()).unwrap();
        let (report, rest) = T::inspect_prefix(input);
        assert_eq!(suffix.as_ref(), b"tail");
        assert_eq!(rest, suffix);
        assert_eq!(report.parsed.unwrap(), parsed);
        assert_eq!(T::decode_exact(raw).unwrap(), parsed);
        assert_eq!(T::inspect_slice(raw).parsed.unwrap(), parsed);
        assert!(report.tree.diagnostics.is_empty());
        assert_eq!(report.tree.root().unwrap().span.byte_range(), 0..raw.len());

        // Reserved values may vary only within a layout the reader understands.
        let mut unknown = raw.to_vec();
        unknown[0] = 2;
        let mut plain = ByteReader::from_slice(&unknown);
        let (unsupported, suffix) = T::inspect_prefix(Bytes::copy_from_slice(&unknown));
        for result in [T::decode(&mut plain), unsupported.parsed] {
            assert!(matches!(result, Err(Mp4FormatError::UnsupportedVersion {
                box_type: actual, version: 2
            }) if actual == box_type));
        }
        assert_eq!(plain.read_remaining_bytes(), suffix);
        assert_eq!(suffix.as_ref(), &unknown[1..]);
        let version = unsupported
            .tree
            .find_by_path("full_header.version")
            .unwrap();
        assert_eq!(version.status, NodeStatus::Invalid);
        assert_eq!(version.span.byte_range(), 0..1);
        (parsed, report.tree)
    }

    #[test]
    fn sidx_reads_reserved_values_and_writes_zero_in_both_versions() {
        for (version, offset) in [(0, 20), (1, 28)] {
            let mut raw = vec![version, 0, 0, 0, 0, 0, 0, 1, 0, 0, 3, 232];
            raw.resize(offset, 0);
            raw.extend_from_slice(b"\xa5\x81\0\x01\0\0\0\x10\0\0\x03\xe8\x90\0\0\0");
            let (index, tree) = check_index::<SegmentIndexBox>(&raw, FourCC::SIDX);
            assert_eq!(index.references[0].referenced_size, 16);
            let node = tree.find_by_path("reserved").unwrap();
            assert_eq!(node.status, NodeStatus::Ok);
            assert_eq!(node.value, SyntaxValue::UInt(0xa581));
            assert_eq!(node.span, BitSpan::from_byte_range(offset, offset + 2));
            assert_eq!(tree.node_at_bit(node.span.start), BitHit::Node(node.id));
            assert_eq!(
                tree.find_by_path("reference_count").unwrap().span.start,
                node.span.end
            );
            raw[offset..offset + 2].fill(0);
            let encoded = index.encode_to_bytes().unwrap();
            assert_eq!(encoded.as_ref(), raw);
            assert_eq!(SegmentIndexBox::decode_exact(encoded).unwrap(), index);
        }
    }

    #[test]
    fn tfra_reads_reserved_bits_without_changing_index_widths_in_both_versions() {
        for (version, offset) in [(0, 24), (1, 32)] {
            // 26 set bits followed by width codes 0, 1 and 2.
            let mut raw = vec![
                version, 0, 0, 0, 0, 0, 0, 7, 0xff, 0xff, 0xff, 0xc6, 0, 0, 0, 1,
            ];
            raw.resize(offset, 0);
            raw.extend_from_slice(b"\x01\x01\x23\x01\x02\x03");
            let (index, tree) = check_index::<TrackFragmentRandomAccessBox>(&raw, FourCC::TFRA);
            assert_eq!(index.entries[0].traf_number, 1);
            assert_eq!(index.entries[0].trun_number, 0x123);
            assert_eq!(index.entries[0].sample_number, 0x10203);
            let node = tree.find_by_path("length_sizes.reserved").unwrap();
            assert_eq!(node.status, NodeStatus::Ok);
            assert_eq!(node.value, SyntaxValue::UInt((1 << 26) - 1));
            assert_eq!(node.span.start, BitPos::new(8, 0));
            assert_eq!(node.span.end, BitPos::new(11, 2));
            assert_eq!(node.span.effective_bits, 26);
            assert_eq!(tree.node_at_bit(BitPos::new(11, 1)), BitHit::Node(node.id));
            let width = tree
                .find_by_path("length_sizes.length_size_of_traf_num")
                .unwrap();
            assert_eq!(tree.node_at_bit(node.span.end), BitHit::Node(width.id));
            raw[8..12].copy_from_slice(&6u32.to_be_bytes());
            let encoded = index.encode_to_bytes().unwrap();
            assert_eq!(encoded.as_ref(), raw);
            assert_eq!(
                TrackFragmentRandomAccessBox::decode_exact(encoded).unwrap(),
                index
            );
        }
    }

    #[test]
    fn sidx_rejects_invalid_counts_and_rolls_back_bad_references() {
        let mut raw = [
            0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 3, 232, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 16,
            0, 0, 3, 232, 0x90, 0, 0, 0,
        ];
        let mut index = SegmentIndexBox::decode_exact(&raw[..]).unwrap();
        for (offset, value, path, field) in [
            (23, 0, "reference_count", "reference_count"),
            (32, 0xf0, "references[0].word2.sap_type", "sap_type"),
        ] {
            let old = raw[offset];
            raw[offset] = value;
            let report = SegmentIndexBox::inspect_slice(&raw);
            for result in [report.parsed, SegmentIndexBox::decode_exact(&raw[..])] {
                assert!(
                    matches!(result,Err(Mp4FormatError::InvalidField {box_type:FourCC::SIDX,field:f,..}) if f==field)
                );
            }
            let node = report.tree.find_by_path(path).unwrap();
            assert_eq!(node.status, NodeStatus::Invalid);
            assert!(node.span.byte_range().contains(&offset));
            if field == "sap_type" {
                assert_eq!(
                    node.value_info().unwrap().status,
                    wire_codec::ValueStatus::Reserved
                );
            }
            raw[offset] = old;
        }
        index.references[0].sap_type = 7;
        let mut output = BytesMut::from(&b"prefix"[..]);
        assert!(matches!(
            index.encode(&mut ByteWriter::new(&mut output)),
            Err(Mp4FormatError::InvalidField {
                field: "sap_type",
                ..
            })
        ));
        assert_eq!(&output[..], b"prefix");
    }

    #[test]
    fn ssix_uses_at_least_two_ranges_and_can_end_at_the_segment_boundary() {
        let mut raw = [0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 2, 1, 0, 0, 16, 2, 0, 0, 0];
        let report = SubsegmentIndexBox::inspect_slice(&raw);
        let mut index = report.parsed.unwrap();
        assert_eq!(index, SubsegmentIndexBox::decode_exact(&raw[..]).unwrap());
        let last = report
            .tree
            .find_by_path("subsegments[0].ranges[1].range_size")
            .unwrap();
        assert_eq!(last.span.byte_range(), 17..20);
        assert_eq!(last.value, SyntaxValue::UInt(0));
        raw[11] = 1;
        let report = SubsegmentIndexBox::inspect_slice(&raw[..16]);
        assert!(matches!(
            report.parsed,
            Err(Mp4FormatError::InvalidField {
                field: "range_count",
                ..
            })
        ));
        assert_eq!(
            report
                .tree
                .find_by_path("subsegments[0].range_count")
                .unwrap()
                .status,
            NodeStatus::Invalid
        );
        index.subsegments[0].ranges.truncate(1);
        assert!(matches!(
            index.encode_to_bytes(),
            Err(Mp4FormatError::InvalidField {
                field: "range_count",
                ..
            })
        ));
        raw[7] = 0;
        assert!(matches!(
            SubsegmentIndexBox::decode_exact(&raw[..8]),
            Err(Mp4FormatError::InvalidField {
                field: "subsegment_count",
                ..
            })
        ));
    }

    #[test]
    fn tfra_invalid_three_byte_sample_number_retains_its_integer_span() {
        let raw = Bytes::from_static(&[
            0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 32, 1, 1, 0, 0, 0,
        ]);
        for limit in [0, 1] {
            let report = TrackFragmentRandomAccessBox::inspect_bytes_with_options(
                raw.clone(),
                wire_codec::InspectOptions::new().with_table_inline_limit(limit),
            );
            for result in [
                report.parsed,
                TrackFragmentRandomAccessBox::decode_exact(raw.clone()),
            ] {
                assert!(matches!(
                    result,
                    Err(Mp4FormatError::InvalidField {
                        box_type: FourCC::TFRA,
                        field: "sample_number",
                        ..
                    })
                ));
            }
            let node = report
                .tree
                .find_by_path("entries[0].sample_number")
                .unwrap();
            assert_eq!(node.status, NodeStatus::Invalid);
            assert_eq!(node.value, SyntaxValue::UInt(0));
            assert_eq!(node.span.byte_range(), 26..29);
            assert_eq!(
                report.tree.node_at_bit(node.span.start),
                wire_codec::BitHit::Node(node.id)
            );
            assert_eq!(report.tree.diagnostics[0].node_id, node.id);
            assert_eq!(report.tree.diagnostics[0].span, node.span);
        }
    }

    #[test]
    fn tfra_indexes_are_one_based_and_each_track_has_at_most_one_table() {
        let mut raw = [
            0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 32, 1, 1, 1,
        ];
        let mut tfra = TrackFragmentRandomAccessBox::decode_exact(&raw[..]).unwrap();
        raw[26] = 0;
        let report = TrackFragmentRandomAccessBox::inspect_slice(&raw);
        assert!(matches!(
            report.parsed,
            Err(Mp4FormatError::InvalidField {
                field: "sample_number",
                ..
            })
        ));
        let node = report
            .tree
            .find_by_path("entries[0].sample_number")
            .unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(node.span.byte_range(), 26..27);
        tfra.entries[0].sample_number = 0;
        assert!(matches!(
            tfra.encode_to_bytes(),
            Err(Mp4FormatError::InvalidField {
                field: "sample_number",
                ..
            })
        ));
        tfra.entries.clear();
        let entry = encode_box(FourCC::TFRA, &tfra).unwrap();
        let mfro = b"\0\0\0\x10mfro\0\0\0\0\0\0\0\x48";
        let bytes = Bytes::from([entry.as_ref(), entry.as_ref(), mfro].concat());
        let mut plain = ByteReader::new(bytes.clone());
        let (report, suffix) = MovieFragmentRandomAccessBox::inspect_prefix(bytes.clone());
        for result in [
            report.parsed,
            MovieFragmentRandomAccessBox::decode(&mut plain),
            MovieFragmentRandomAccessBox::decode_exact(bytes.clone()),
        ] {
            assert!(matches!(
                result,
                Err(Mp4FormatError::InvalidField {
                    box_type: FourCC::MFRA,
                    field: "tfras",
                    ..
                })
            ));
        }
        assert_eq!(suffix.as_ref(), mfro);
        assert_eq!(plain.read_remaining_bytes(), suffix);
        let tree = report.tree;
        let first = tree
            .find_by_path("child_box[0].box_payload.tfras[0].track_id")
            .unwrap();
        assert_eq!(first.status, NodeStatus::Ok);
        assert_eq!(first.span.byte_range(), 12..16);
        let node = tree
            .find_by_path("child_box[1].box_payload.tfras[1].track_id")
            .unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(node.value, SyntaxValue::UInt(1));
        assert_eq!(node.span, BitSpan::from_byte_range(36, 40));
        assert_eq!(&bytes[node.span.byte_range()], &1u32.to_be_bytes());
        assert_eq!(tree.node_at_bit(node.span.start), BitHit::Node(node.id));
        assert_eq!(tree.diagnostics.len(), 1);
        assert_eq!(tree.diagnostics[0].node_id, node.id);
        assert_eq!(tree.diagnostics[0].span, node.span);
        let index = MovieFragmentRandomAccessBox {
            tfras: vec![tfra.clone(), tfra],
            mfro: MovieFragmentRandomAccessOffsetBox::default(),
        };
        assert!(matches!(
            index.encode_to_bytes(),
            Err(Mp4FormatError::InvalidField { field: "tfras", .. })
        ));
    }

    #[test]
    fn leva_accepts_a_track_prefix_then_consistent_groups_and_validates_before_writing() {
        let raw = b"\0\0\0\0\x04\0\0\0\x01\x02\0\0\0\x02\x03\
                    \0\0\0\x03\0roll\0\0\0\x04\0roll";
        let mut parsed = LevelAssignmentBox::decode_exact(raw.as_slice()).unwrap();
        let report = LevelAssignmentBox::inspect_slice(raw);
        assert_eq!(report.parsed.unwrap(), parsed);
        assert!(report.tree.diagnostics.is_empty());
        assert_eq!(parsed.encode_to_bytes().unwrap().as_ref(), raw);

        parsed.levels[3].kind = LevelAssignmentKind::SubTrack { sub_track_id: 4 };
        let mut output = BytesMut::from(&b"prefix"[..]);
        assert!(matches!(
            parsed.encode(&mut ByteWriter::new(&mut output)),
            Err(Mp4FormatError::InvalidField {
                box_type: FourCC::LEVA,
                field: "assignment_type",
                ..
            })
        ));
        assert_eq!(output.as_ref(), b"prefix");
    }

    #[test]
    fn leva_track_prefix_cannot_follow_a_group_assignment() {
        let mut raw = [
            0, 0, 0, 0, 2, 0, 0, 0, 1, 0, b'r', b'o', b'l', b'l', 0, 0, 0, 2, 2,
        ];
        let input = Bytes::from([&raw[..], b"tail"].concat());
        let mut plain = ByteReader::new(input.clone());
        let (report, suffix) = LevelAssignmentBox::inspect_prefix(input);
        for result in [
            report.parsed,
            LevelAssignmentBox::decode(&mut plain),
            LevelAssignmentBox::decode_exact(&raw[..]),
            LevelAssignmentBox::inspect_slice(&raw).parsed,
        ] {
            assert!(matches!(
                result,
                Err(Mp4FormatError::InvalidField {
                    field: "assignment_type",
                    ..
                })
            ));
        }
        assert_eq!(suffix.as_ref(), b"tail");
        assert_eq!(plain.read_remaining_bytes(), suffix);
        let tree = report.tree;
        let first = tree.find_by_path("levels[0].grouping_type").unwrap();
        assert_eq!(first.status, NodeStatus::Ok);
        assert_eq!(first.span.byte_range(), 10..14);
        let padding = tree
            .find_by_path("levels[1].flags_byte.padding_flag")
            .unwrap();
        assert_eq!(
            tree.node_at_bit(BitPos::new(18, 0)),
            BitHit::Node(padding.id)
        );
        let node = tree
            .find_by_path("levels[1].flags_byte.assignment_type")
            .unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(node.value, SyntaxValue::UInt(2));
        assert_eq!(node.value_info().unwrap().label, "TrackFraction");
        assert_eq!(node.span.start, BitPos::new(18, 1));
        assert_eq!(node.span.end, BitPos::new(19, 0));
        assert_eq!(node.span.effective_bits, 7);
        assert_eq!(tree.node_at_bit(node.span.start), BitHit::Node(node.id));
        assert_eq!(tree.diagnostics.len(), 1);
        assert_eq!(tree.diagnostics[0].node_id, node.id);
        assert_eq!(tree.diagnostics[0].span, node.span);
        raw[4] = 1;
        assert!(matches!(
            LevelAssignmentBox::decode_exact(&raw[..14]),
            Err(Mp4FormatError::InvalidField {
                field: "level_count",
                ..
            })
        ));
    }
}
