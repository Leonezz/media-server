use std::borrow::Cow;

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

fn read_nul_utf8<C: ByteCursor>(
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

fn read_be_uint<C: ByteCursor>(
    c: &mut C,
    field: wire_codec::FieldSpec,
    byte_len: usize,
) -> Mp4FormatResult<u32> {
    Ok(match byte_len {
        1 => u32::from(c.u8(field)?),
        2 => u32::from(c.u16_be(field)?),
        3 => c.u24_be(field)?,
        4 => c.u32_be(field)?,
        _ => {
            return Err(Mp4FormatError::InvalidField {
                box_type: FourCC::TFRA,
                field: "length_size",
                reason: format!("invalid integer byte length {byte_len}"),
            });
        }
    })
}

fn write_be_uint(
    writer: &mut ByteWriter<'_>,
    val: u32,
    byte_len: usize,
    field_name: &'static str,
) -> Mp4FormatResult<()> {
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

/// Entry inside `SegmentIndexBox` (`sidx`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "sidx_reference", spec = media_standards::ISO_14496_12_2022, syntax = "8.16.3")]
#[wire_scope(word0)]
#[wire_scope(word2)]
pub struct SegmentIndexReference {
    pub reference_type: bool,
    pub referenced_size: u32,
    pub subsegment_duration: u32,
    pub starts_with_sap: bool,
    pub sap_type: u8,
    pub sap_delta_time: u32,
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
                let sap_type = b.u8_bits(f.sap_type, 3)?;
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
#[wire(name = "sidx", spec = media_standards::ISO_14496_12_2022, syntax = "8.16.3")]
#[wire_transient(reserved)]
#[wire_transient(reference_count)]
pub struct SegmentIndexBox {
    pub full_header: FullBoxHeader,
    pub reference_id: u32,
    pub timescale: u32,
    pub earliest_presentation_time: u64,
    pub first_offset: u64,
    pub references: Vec<SegmentIndexReference>,
}

impl WireInspect for SegmentIndexBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, FullBoxHeader::decode_wire)?;
        let reference_id = c.u32_be(f.reference_id)?;
        let timescale = c.u32_be(f.timescale)?;
        let (earliest_presentation_time, first_offset) = match full_header.version {
            0 => (
                u64::from(c.u32_be(f.earliest_presentation_time)?),
                u64::from(c.u32_be(f.first_offset)?),
            ),
            1 => (
                c.u64_be(f.earliest_presentation_time)?,
                c.u64_be(f.first_offset)?,
            ),
            v => {
                return Err(Mp4FormatError::UnsupportedVersion {
                    box_type: FourCC::SIDX,
                    version: v,
                });
            }
        };
        c.advance(f.reserved, 2)?;
        let count = usize::from(c.u16_be(f.reference_count)?);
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
        let count = u16::try_from(self.references.len())
            .map_err(|_| Mp4FormatError::SizeOverflow("sidx reference count"))?;
        let use_v1 = self.full_header.version >= 1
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
            if r.sap_type > 7 {
                return Err(Mp4FormatError::InvalidField {
                    box_type: FourCC::SIDX,
                    field: "sap_type",
                    reason: "exceeds 3-bit field".to_owned(),
                });
            }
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
    }
}

/// Level-assigned byte range inside a `Subsegment`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "ssix_range", spec = media_standards::ISO_14496_12_2022, syntax = "8.16.4")]
pub struct SubsegmentRange {
    pub level: u8,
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
#[wire(name = "ssix_subsegment", spec = media_standards::ISO_14496_12_2022, syntax = "8.16.4")]
#[wire_transient(range_count)]
pub struct Subsegment {
    pub ranges: Vec<SubsegmentRange>,
}

impl WireInspect for Subsegment {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let range_count = c.u32_be(f.range_count)? as usize;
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
#[derive(Debug, Default, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "ssix", spec = media_standards::ISO_14496_12_2022, syntax = "8.16.4")]
#[wire_transient(subsegment_count)]
pub struct SubsegmentIndexBox {
    pub full_header: FullBoxHeader,
    pub subsegments: Vec<Subsegment>,
}

impl WireInspect for SubsegmentIndexBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, FullBoxHeader::decode_wire)?;
        if full_header.version != 0 {
            return Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::SSIX,
                version: full_header.version,
            });
        }
        let subsegment_count = c.u32_be(f.subsegment_count)? as usize;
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
        let count = u32::try_from(self.subsegments.len())
            .map_err(|_| Mp4FormatError::SizeOverflow("ssix subsegment count"))?;
        self.full_header.encode(writer)?;
        writer.write_u32_be(count);
        for sub in &self.subsegments {
            let range_count = u32::try_from(sub.ranges.len())
                .map_err(|_| Mp4FormatError::SizeOverflow("ssix range count"))?;
            writer.write_u32_be(range_count);
            for r in &sub.ranges {
                writer.write_u8(r.level);
                writer.write_u24_be(r.range_size)?;
            }
        }
        Ok(())
    }
}

/// `ProducerReferenceTimeBox` (`prft` FullBox payload).
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "prft", spec = media_standards::ISO_14496_12_2022, syntax = "8.16.5")]
pub struct ProducerReferenceTimeBox {
    pub full_header: FullBoxHeader,
    pub reference_track_id: u32,
    pub ntp_timestamp: u64,
    pub media_time: u64,
}

impl WireInspect for ProducerReferenceTimeBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, FullBoxHeader::decode_wire)?;
        let reference_track_id = c.u32_be(f.reference_track_id)?;
        let ntp_timestamp = c.u64_be(f.ntp_timestamp)?;
        let media_time = match full_header.version {
            0 => u64::from(c.u32_be(f.media_time)?),
            1 => c.u64_be(f.media_time)?,
            v => {
                return Err(Mp4FormatError::UnsupportedVersion {
                    box_type: FourCC::PRFT,
                    version: v,
                });
            }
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
        let version =
            u8::from(self.full_header.version >= 1 || self.media_time > u64::from(u32::MAX));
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
#[wire(name = "emsg", spec = media_standards::ISO_23009_1_2022, syntax = "5.10.3.3")]
pub struct EventMessageBox {
    pub full_header: FullBoxHeader,
    pub scheme_id_uri: String,
    pub value: String,
    pub timescale: u32,
    /// `presentation_time_delta` in v0, absolute `presentation_time` in v1.
    pub presentation_time: u64,
    pub event_duration: u32,
    pub id: u32,
    pub message_data: Bytes,
}

impl WireInspect for EventMessageBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, FullBoxHeader::decode_wire)?;
        match full_header.version {
            0 => {
                let scheme_id_uri =
                    read_nul_utf8(c, f.scheme_id_uri, FourCC::EMSG, "scheme_id_uri")?;
                let value = read_nul_utf8(c, f.value, FourCC::EMSG, "value")?;
                let timescale = c.u32_be(f.timescale)?;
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
                let timescale = c.u32_be(f.timescale)?;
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
            v => Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::EMSG,
                version: v,
            }),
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
#[wire(name = "tfra_entry", spec = media_standards::ISO_14496_12_2022, syntax = "8.8.10")]
pub struct TrackFragmentRandomAccessEntry {
    pub time: u64,
    pub moof_offset: u64,
    pub traf_number: u32,
    pub trun_number: u32,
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
#[wire(name = "tfra", spec = media_standards::ISO_14496_12_2022, syntax = "8.8.10")]
#[wire_scope(length_sizes)]
#[wire_transient(reserved)]
#[wire_transient(number_of_entry)]
pub struct TrackFragmentRandomAccessBox {
    pub full_header: FullBoxHeader,
    pub track_id: u32,
    pub length_size_of_traf_num: u8,
    pub length_size_of_trun_num: u8,
    pub length_size_of_sample_num: u8,
    pub entries: Vec<TrackFragmentRandomAccessEntry>,
}

impl WireInspect for TrackFragmentRandomAccessBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, FullBoxHeader::decode_wire)?;
        if full_header.version > 1 {
            return Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::TFRA,
                version: full_header.version,
            });
        }
        let track_id = c.u32_be(f.track_id)?;
        let (length_size_of_traf_num, length_size_of_trun_num, length_size_of_sample_num) =
            c.msb_fields::<4, _, _, Mp4FormatError, _>(f.length_sizes, |b| {
                let _ = b.u32_bits(f.reserved, 26)?;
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
        if self.full_header.version > 1 {
            return Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::TFRA,
                version: self.full_header.version,
            });
        }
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
    }
}

/// `MovieFragmentRandomAccessOffsetBox` (`mfro` FullBox payload).
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "mfro", spec = media_standards::ISO_14496_12_2022, syntax = "8.8.11")]
pub struct MovieFragmentRandomAccessOffsetBox {
    pub full_header: FullBoxHeader,
    pub size: u32,
}

impl WireInspect for MovieFragmentRandomAccessOffsetBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, FullBoxHeader::decode_wire)?;
        if full_header.version != 0 {
            return Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::MFRO,
                version: full_header.version,
            });
        }
        let size = c.u32_be(f.size)?;
        Ok(Self { full_header, size })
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
        if self.full_header.version != 0 {
            return Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::MFRO,
                version: self.full_header.version,
            });
        }
        self.full_header.encode(writer)?;
        writer.write_u32_be(self.size);
        Ok(())
    }
}

/// `MovieFragmentRandomAccessBox` (`mfra`).
#[derive(Debug, Default, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "mfra", spec = media_standards::ISO_14496_12_2022, syntax = "8.8.9")]
#[wire_scope(child_box)]
#[wire_scope(box_header)]
#[wire_scope(box_payload)]
#[wire_transient(unknown_box)]
pub struct MovieFragmentRandomAccessBox {
    pub tfras: Vec<TrackFragmentRandomAccessBox>,
    pub mfro: Option<MovieFragmentRandomAccessOffsetBox>,
}

impl WireInspect for MovieFragmentRandomAccessBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let mut tfras = Vec::new();
        let mut mfro = None;
        decode_child_boxes(c, f.child_box, f.box_header, f.box_payload, |hdr, sub| {
            let t = hdr.box_type;
            if t == FourCC::TFRA {
                let idx = tfras.len() as u32;
                let parsed =
                    sub.scope_indexed(f.tfras, idx, TrackFragmentRandomAccessBox::decode_wire)?;
                finish_exact_sub(sub)?;
                tfras.push(parsed);
            } else if t == FourCC::MFRO && mfro.is_none() {
                let parsed = sub.scope(f.mfro, MovieFragmentRandomAccessOffsetBox::decode_wire)?;
                finish_exact_sub(sub)?;
                mfro = Some(parsed);
            } else {
                sub.advance(f.unknown_box, sub.remaining())?;
            }
            Ok(())
        })?;
        Ok(Self { tfras, mfro })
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
        let mut encoded_tfras = Vec::with_capacity(self.tfras.len());
        let mut tfras_len = 0usize;
        for tfra in &self.tfras {
            let encoded = encode_box(FourCC::TFRA, tfra)?;
            tfras_len = tfras_len
                .checked_add(encoded.len())
                .ok_or(Mp4FormatError::SizeOverflow("mfra tfras size"))?;
            encoded_tfras.push(encoded);
        }
        for encoded in &encoded_tfras {
            writer.write_slice(encoded);
        }
        if let Some(mfro) = &self.mfro {
            // Enclosing `mfra` box size = 8-byte `mfra` header + all `tfra` boxes + 16-byte `mfro` box.
            let total_mfra_bytes = 8usize
                .checked_add(tfras_len)
                .and_then(|v| v.checked_add(16))
                .and_then(|v| u32::try_from(v).ok())
                .ok_or(Mp4FormatError::SizeOverflow("mfra total size"))?;
            let resolved_mfro = MovieFragmentRandomAccessOffsetBox {
                full_header: mfro.full_header,
                size: total_mfra_bytes,
            };
            writer.write_slice(&encode_box(FourCC::MFRO, &resolved_mfro)?);
        }
        Ok(())
    }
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
    pub const fn assignment_type(&self) -> u8 {
        match self {
            Self::SampleGroup { .. } => 0,
            Self::ParameterizedSampleGroup { .. } => 1,
            Self::TrackFraction => 2,
            Self::IndependentTrack => 3,
            Self::SubTrack { .. } => 4,
            Self::Other(t) => *t,
        }
    }
}

/// Entry inside `LevelAssignmentBox` (`leva`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "leva_level", spec = media_standards::ISO_14496_12_2022, syntax = "8.8.13")]
#[wire_scope(flags_byte)]
#[wire_transient(assignment_type)]
#[wire_transient(grouping_type)]
#[wire_transient(grouping_type_parameter)]
#[wire_transient(sub_track_id)]
pub struct LevelAssignment {
    pub track_id: u32,
    pub padding_flag: bool,
    #[wire(skip)]
    pub kind: LevelAssignmentKind,
}

impl WireInspect for LevelAssignment {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let track_id = c.u32_be(f.track_id)?;
        let (padding_flag, assignment_type) =
            c.msb_fields::<1, _, _, Mp4FormatError, _>(f.flags_byte, |b| {
                let padding_flag = b.bit(f.padding_flag)?;
                let assignment_type = b.try_map_bits(f.assignment_type, 7, |v| {
                    let v = v as u8;
                    if v > 4 {
                        return Err(Mp4FormatError::InvalidField {
                            box_type: FourCC::LEVA,
                            field: "assignment_type",
                            reason: format!(
                                "unsupported leva assignment_type {v} (expected 0..=4)"
                            ),
                        });
                    }
                    Ok(v)
                })?;
                Ok((padding_flag, assignment_type))
            })?;
        let kind = match assignment_type {
            0 => LevelAssignmentKind::SampleGroup {
                grouping_type: FourCC::from_be_u32(c.u32_be(f.grouping_type)?),
            },
            1 => LevelAssignmentKind::ParameterizedSampleGroup {
                grouping_type: FourCC::from_be_u32(c.u32_be(f.grouping_type)?),
                grouping_type_parameter: c.u32_be(f.grouping_type_parameter)?,
            },
            2 => LevelAssignmentKind::TrackFraction,
            3 => LevelAssignmentKind::IndependentTrack,
            4 => LevelAssignmentKind::SubTrack {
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
#[derive(Debug, Default, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "leva", spec = media_standards::ISO_14496_12_2022, syntax = "8.8.13")]
#[wire_transient(level_count)]
pub struct LevelAssignmentBox {
    pub full_header: FullBoxHeader,
    pub levels: Vec<LevelAssignment>,
}

impl WireInspect for LevelAssignmentBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, FullBoxHeader::decode_wire)?;
        if full_header.version != 0 {
            return Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::LEVA,
                version: full_header.version,
            });
        }
        let level_count = usize::from(c.u8(f.level_count)?);
        let mut levels = Vec::with_capacity(level_count);
        for idx in 0..level_count {
            levels.push(c.scope_indexed(f.levels, idx as u32, LevelAssignment::decode_wire)?);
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
        if self.full_header.version != 0 {
            return Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::LEVA,
                version: self.full_header.version,
            });
        }
        for level in &self.levels {
            let at = level.kind.assignment_type();
            if matches!(level.kind, LevelAssignmentKind::Other(_)) || at > 4 {
                return Err(Mp4FormatError::InvalidField {
                    box_type: FourCC::LEVA,
                    field: "assignment_type",
                    reason: format!("unsupported leva assignment_type {at} (expected 0..=4)"),
                });
            }
        }
        let count = u8::try_from(self.levels.len())
            .map_err(|_| Mp4FormatError::SizeOverflow("leva level count"))?;
        self.full_header.encode(writer)?;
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
#[wire(name = "trep", spec = media_standards::ISO_14496_12_2022, syntax = "8.8.15")]
#[wire_scope(child_box)]
#[wire_scope(box_header)]
#[wire_scope(box_payload)]
pub struct TrackExtensionPropertiesBox {
    pub full_header: FullBoxHeader,
    pub track_id: u32,
    pub children: Vec<RawBox>,
}

impl WireInspect for TrackExtensionPropertiesBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, FullBoxHeader::decode_wire)?;
        if full_header.version != 0 {
            return Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::TREP,
                version: full_header.version,
            });
        }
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
        self.full_header.encode(writer)?;
        writer.write_u32_be(self.track_id);
        for raw in &self.children {
            writer.write_slice(&raw.encode_to_bytes()?);
        }
        Ok(())
    }
}
