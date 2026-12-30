use std::num::NonZeroU32;

use bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode, WireInspect,
    WireInspectWith, WireSchema,
};

use crate::{
    errors::{Mp4FormatError, Mp4FormatResult},
    fourcc::FourCC,
    header::FullBoxHeader,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "stts_entry", spec = media_standards::ISO_14496_12_2026, syntax = "8.6.1.2.2", semantics = "8.6.1.2.3")]
pub struct SttsEntry {
    /// Number of consecutive samples sharing this decode duration delta.
    #[wire(domain = Numeric)]
    pub sample_count: u32,
    /// Ticks between consecutive decode timestamps, including a successor in the next fragment.
    /// For the final sample the value can depend on the known duration and composition order.
    #[wire(domain = Numeric, unit = "ticks")]
    pub sample_delta: u32,
}

impl WireInspect for SttsEntry {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        Ok(Self {
            sample_count: c.u32_be(f.sample_count)?,
            sample_delta: c.u32_be(f.sample_delta)?,
        })
    }
}

/// `TimeToSampleBox` (`stts` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "stts", spec = media_standards::ISO_14496_12_2026, syntax = "8.6.1.2.2", semantics = "8.6.1.2.3")]
#[wire_transient(
    entry_count,
    domain = Numeric,
    doc = "Number of decode-time-to-sample run entries following this count."
)]
pub struct TimeToSampleBox {
    /// Version and flags for the run-length table of sample decoding durations.
    #[wire(domain = Structure)]
    pub full_header: FullBoxHeader,
    /// Run-length decode-time entries indexed from zero in sample decoding order.
    #[wire(domain = Structure)]
    pub entries: Vec<SttsEntry>,
}

impl WireInspect for TimeToSampleBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, |c| FullBoxHeader::decode_v0(c, FourCC::STTS))?;
        let count = c.u32_be(f.entry_count)? as usize;
        let expected = count
            .checked_mul(8)
            .ok_or(Mp4FormatError::SizeOverflow("stts entries"))?;
        if c.remaining() < expected {
            return Err(Mp4FormatError::BoxTruncated {
                box_type: FourCC::STTS,
                expected: expected as u64,
                actual: c.remaining() as u64,
            });
        }
        let entries = c.table_entries(f.entries, count, |ec, idx| {
            ec.scope_indexed(f.entries, idx, SttsEntry::decode_wire)
        })?;
        Ok(Self {
            full_header,
            entries,
        })
    }
}

impl WireDecode for TimeToSampleBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for TimeToSampleBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        let count = u32::try_from(self.entries.len())
            .map_err(|_| Mp4FormatError::SizeOverflow("stts entry count"))?;
        self.full_header.encode_v0(writer, FourCC::STTS)?;
        writer.write_u32_be(count);
        for entry in &self.entries {
            writer.write_u32_be(entry.sample_count);
            writer.write_u32_be(entry.sample_delta);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "ctts_entry_v0", spec = media_standards::ISO_14496_12_2026, syntax = "8.6.1.3.2", semantics = "8.6.1.3.3")]
pub struct CttsEntryV0 {
    /// Number of consecutive samples sharing this unsigned composition offset.
    #[wire(domain = Numeric)]
    pub sample_count: u32,
    /// Non-negative offset added to decoding time to obtain composition time (CTS - DTS) in media timescale ticks.
    #[wire(domain = Numeric, unit = "ticks")]
    pub sample_offset: u32,
}

impl WireInspect for CttsEntryV0 {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        Ok(Self {
            sample_count: c.u32_be(f.sample_count)?,
            sample_offset: c.u32_be(f.sample_offset)?,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "ctts_entry_v1", spec = media_standards::ISO_14496_12_2026, syntax = "8.6.1.3.2", semantics = "8.6.1.3.3")]
pub struct CttsEntryV1 {
    /// Number of consecutive samples sharing this signed composition offset.
    #[wire(domain = Numeric)]
    pub sample_count: u32,
    /// Signed offset added to decoding time to obtain composition time (CTS - DTS) in media timescale ticks.
    #[wire(domain = Numeric, unit = "ticks")]
    pub sample_offset: i32,
}

impl WireInspect for CttsEntryV1 {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        Ok(Self {
            sample_count: c.u32_be(f.sample_count)?,
            sample_offset: c.i32_be(f.sample_offset)?,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CttsEntries {
    V0(Vec<CttsEntryV0>),
    V1(Vec<CttsEntryV1>),
}

/// `CompositionOffsetBox` (`ctts` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "ctts", spec = media_standards::ISO_14496_12_2026, syntax = "8.6.1.3.2", semantics = "8.6.1.3.3", reference(spec = media_standards::ISO_14496_12_2026, role = informative, clause = "3.1.7"))]
#[wire_transient(
    entry_count,
    domain = Numeric,
    doc = "Number of composition-offset run entries following this count."
)]
pub struct CompositionOffsetBox {
    /// FullBox version and flags header. Version 0 selects unsigned offsets and version 1 selects signed offsets.
    #[wire(domain = Structure)]
    pub full_header: FullBoxHeader,
    /// Run-length composition-offset entries indexed from zero, encoded as unsigned (`v0`) or signed (`v1`) according to `full_header.version`.
    #[wire(domain = Structure)]
    pub entries: CttsEntries,
}

impl WireInspect for CompositionOffsetBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, |c| {
            FullBoxHeader::decode_v0_v1(c, FourCC::CTTS)
        })?;
        let count = c.u32_be(f.entry_count)? as usize;
        let expected = count
            .checked_mul(8)
            .ok_or(Mp4FormatError::SizeOverflow("ctts entries"))?;
        if c.remaining() < expected {
            return Err(Mp4FormatError::BoxTruncated {
                box_type: FourCC::CTTS,
                expected: expected as u64,
                actual: c.remaining() as u64,
            });
        }
        let entries = if full_header.version == 0 {
            CttsEntries::V0(c.table_entries(f.entries, count, |ec, idx| {
                ec.scope_indexed(f.entries, idx, CttsEntryV0::decode_wire)
            })?)
        } else {
            CttsEntries::V1(c.table_entries(f.entries, count, |ec, idx| {
                ec.scope_indexed(f.entries, idx, CttsEntryV1::decode_wire)
            })?)
        };
        Ok(Self {
            full_header,
            entries,
        })
    }
}

impl WireDecode for CompositionOffsetBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for CompositionOffsetBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        FullBoxHeader::require_v0_v1(FourCC::CTTS, self.full_header.version)?;
        if matches!(self.entries, CttsEntries::V1(_)) != (self.full_header.version == 1) {
            return Err(Mp4FormatError::InvalidField {
                box_type: FourCC::CTTS,
                field: "version",
                reason: "signed offsets require v1 and unsigned offsets require v0".into(),
            });
        }
        match &self.entries {
            CttsEntries::V0(entries) => {
                let count = u32::try_from(entries.len())
                    .map_err(|_| Mp4FormatError::SizeOverflow("ctts entry count"))?;
                self.full_header.encode(writer)?;
                writer.write_u32_be(count);
                for entry in entries {
                    writer.write_u32_be(entry.sample_count);
                    writer.write_u32_be(entry.sample_offset);
                }
            }
            CttsEntries::V1(entries) => {
                let count = u32::try_from(entries.len())
                    .map_err(|_| Mp4FormatError::SizeOverflow("ctts entry count"))?;
                self.full_header.encode(writer)?;
                writer.write_u32_be(count);
                for entry in entries {
                    writer.write_u32_be(entry.sample_count);
                    writer.write_i32_be(entry.sample_offset);
                }
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "stsc_entry", spec = media_standards::ISO_14496_12_2026, syntax = "8.7.4.2", semantics = "8.7.4.3")]
pub struct StscEntry {
    /// One-based index of the first chunk using this samples-per-chunk and sample-description run.
    #[wire(domain = Numeric)]
    pub first_chunk: NonZeroU32,
    /// Number of consecutive samples stored in each chunk covered by this run.
    #[wire(domain = Numeric)]
    pub samples_per_chunk: u32,
    /// One-based index into the track's `stsd` sample description table for samples in these chunks.
    #[wire(domain = Numeric)]
    pub sample_description_index: NonZeroU32,
}

impl WireInspect for StscEntry {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let first_chunk = c.try_map_u32_be(f.first_chunk, |raw| {
            NonZeroU32::new(raw).ok_or_else(|| Mp4FormatError::InvalidField {
                box_type: FourCC::STSC,
                field: "first_chunk",
                reason: "stsc first_chunk is 1-based and cannot be 0".to_owned(),
            })
        })?;
        let samples_per_chunk = c.u32_be(f.samples_per_chunk)?;
        let sample_description_index = c.try_map_u32_be(f.sample_description_index, |raw| {
            NonZeroU32::new(raw).ok_or_else(|| Mp4FormatError::InvalidField {
                box_type: FourCC::STSC,
                field: "sample_description_index",
                reason: "stsc sample_description_index is 1-based and cannot be 0".to_owned(),
            })
        })?;
        Ok(Self {
            first_chunk,
            samples_per_chunk,
            sample_description_index,
        })
    }
}

/// `SampleToChunkBox` (`stsc` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "stsc", spec = media_standards::ISO_14496_12_2026, syntax = "8.7.4.2", semantics = "8.7.4.3", reference(spec = media_standards::ISO_14496_12_2026, role = informative, clause = "3.1.5"))]
#[wire_transient(
    entry_count,
    domain = Numeric,
    doc = "Number of sample-to-chunk run entries following this count."
)]
pub struct SampleToChunkBox {
    /// Version and flags for the table mapping chunk ranges to sample counts and description indices.
    #[wire(domain = Structure)]
    pub full_header: FullBoxHeader,
    /// Chunk-run entries indexed from zero mapping consecutive chunks to sample counts and `stsd` descriptions.
    #[wire(domain = Structure)]
    pub entries: Vec<StscEntry>,
}

impl WireInspect for SampleToChunkBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, |c| FullBoxHeader::decode_v0(c, FourCC::STSC))?;
        let count = c.u32_be(f.entry_count)? as usize;
        let expected = count
            .checked_mul(12)
            .ok_or(Mp4FormatError::SizeOverflow("stsc entries"))?;
        if c.remaining() < expected {
            return Err(Mp4FormatError::BoxTruncated {
                box_type: FourCC::STSC,
                expected: expected as u64,
                actual: c.remaining() as u64,
            });
        }
        let entries = c.table_entries(f.entries, count, |ec, idx| {
            ec.scope_indexed(f.entries, idx, StscEntry::decode_wire)
        })?;
        Ok(Self {
            full_header,
            entries,
        })
    }
}

impl WireDecode for SampleToChunkBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for SampleToChunkBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        let count = u32::try_from(self.entries.len())
            .map_err(|_| Mp4FormatError::SizeOverflow("stsc entry count"))?;
        self.full_header.encode_v0(writer, FourCC::STSC)?;
        writer.write_u32_be(count);
        for entry in &self.entries {
            writer.write_u32_be(entry.first_chunk.get());
            writer.write_u32_be(entry.samples_per_chunk);
            writer.write_u32_be(entry.sample_description_index.get());
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SampleSizeMode {
    Uniform {
        sample_size: NonZeroU32,
        sample_count: u32,
    },
    Variable(Vec<u32>),
}

/// `SampleSizeBox` (`stsz` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "stsz", spec = media_standards::ISO_14496_12_2026, syntax = "8.7.3.2.1", semantics = "8.7.3.2.2")]
#[wire_transient(
    sample_size,
    domain = Numeric,
    unit = "bytes",
    doc = "Uniform byte size for every sample when non-zero, or 0 when individual sizes follow in `entry_size`."
)]
#[wire_transient(
    sample_count,
    domain = Numeric,
    doc = "Number of samples in the track, also the number of per-sample entries when the common sample size is zero."
)]
#[wire_transient(
    entry_size,
    domain = Numeric,
    unit = "bytes",
    doc = "Per-sample byte size table indexed from zero in sample order, present only when `sample_size` is 0."
)]
pub struct SampleSizeBox {
    /// Version and flags preceding the common sample size and any per-sample byte lengths.
    #[wire(domain = Structure)]
    pub full_header: FullBoxHeader,
    #[wire(skip)]
    pub mode: SampleSizeMode,
}

impl SampleSizeBox {
    #[inline]
    pub fn sample_count(&self) -> u32 {
        match &self.mode {
            SampleSizeMode::Uniform { sample_count, .. } => *sample_count,
            SampleSizeMode::Variable(sizes) => sizes.len() as u32,
        }
    }

    #[inline]
    pub fn size_at(&self, index: usize) -> Option<u32> {
        match &self.mode {
            SampleSizeMode::Uniform {
                sample_size,
                sample_count,
            } if index < (*sample_count as usize) => Some(sample_size.get()),
            SampleSizeMode::Uniform { .. } => None,
            SampleSizeMode::Variable(sizes) => sizes.get(index).copied(),
        }
    }
}

impl SampleSizeBox {
    pub(crate) fn read_prefix<C: ByteCursor>(
        c: &mut C,
    ) -> Mp4FormatResult<(FullBoxHeader, u32, u32)> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, |c| FullBoxHeader::decode_v0(c, FourCC::STSZ))?;
        let raw_sample_size = c.u32_be(f.sample_size)?;
        let sample_count = c.u32_be(f.sample_count)?;
        Ok((full_header, raw_sample_size, sample_count))
    }
}

impl WireInspect for SampleSizeBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let (full_header, raw_sample_size, sample_count) = Self::read_prefix(c)?;
        let mode = if let Some(sample_size) = NonZeroU32::new(raw_sample_size) {
            SampleSizeMode::Uniform {
                sample_size,
                sample_count,
            }
        } else {
            let count = sample_count as usize;
            let expected = count
                .checked_mul(4)
                .ok_or(Mp4FormatError::SizeOverflow("stsz entry_size table"))?;
            if c.remaining() < expected {
                return Err(Mp4FormatError::BoxTruncated {
                    box_type: FourCC::STSZ,
                    expected: expected as u64,
                    actual: c.remaining() as u64,
                });
            }
            let sizes = c.table_entries(f.entry_size, count, |ec, idx| {
                Ok::<_, Mp4FormatError>(ec.u32_be_indexed(f.entry_size, idx)?)
            })?;
            SampleSizeMode::Variable(sizes)
        };
        Ok(Self { full_header, mode })
    }
}

impl WireDecode for SampleSizeBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for SampleSizeBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        let count = match &self.mode {
            SampleSizeMode::Uniform { sample_count, .. } => *sample_count,
            SampleSizeMode::Variable(sizes) => u32::try_from(sizes.len())
                .map_err(|_| Mp4FormatError::SizeOverflow("stsz sample count"))?,
        };
        self.full_header.encode_v0(writer, FourCC::STSZ)?;
        match &self.mode {
            SampleSizeMode::Uniform { sample_size, .. } => {
                writer.write_u32_be(sample_size.get());
                writer.write_u32_be(count);
            }
            SampleSizeMode::Variable(sizes) => {
                writer.write_u32_be(0);
                writer.write_u32_be(count);
                for &sz in sizes {
                    writer.write_u32_be(sz);
                }
            }
        }
        Ok(())
    }
}

wire_codec::value_table! {
    CompactSampleWidth, "mp4.stz2.field_size", media_standards::ISO_14496_12_2026, "8.7.3.3.2",
    [
        (Exact(CompactSampleWidth::NIBBLE as u64), Assigned, "Nibble", "Two sizes per byte, high nibble first. An odd count leaves four padding bits."),
        (Exact(CompactSampleWidth::BYTE as u64), Assigned, "Byte", "One unsigned byte per sample size."),
        (Exact(CompactSampleWidth::WORD as u64), Assigned, "Word", "One big-endian 16-bit integer per sample size."),
    ]
}

impl CompactSampleWidth {
    const NIBBLE: u8 = 4;
    const BYTE: u8 = 8;
    const WORD: u8 = 16;
}

/// `CompactSampleSizeBox` (`stz2` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "stz2", spec = media_standards::ISO_14496_12_2026, syntax = "8.7.3.3.1", semantics = "8.7.3.3.2")]
#[wire_transient(
    padding,
    domain = Reserved,
    doc = "Trailing 4-bit zero padding in the final byte when `field_size` is 4 and `sample_count` is odd."
)]
#[wire_transient(reserved, domain = Reserved, doc = "Three reserved bytes preceding `field_size`.")]
#[wire_transient(sample_count, domain = Numeric, doc = "Number of sample size entries in the table.")]
pub struct CompactSampleSizeBox {
    /// Version and flags before the compact sample size table. The field_size code selects the packing width.
    #[wire(domain = Structure)]
    pub full_header: FullBoxHeader,
    /// Number of bits per packed sample size, restricted to 4, 8 or 16.
    #[wire(values = CompactSampleWidth)]
    pub field_size: u8,
    /// Per-sample byte sizes indexed from zero in sample order, stored as 4-bit nibbles (high nibble first), 8-bit, or 16-bit big-endian integers according to `field_size`.
    #[wire(domain = Numeric, unit = "bytes")]
    pub sample_sizes: Vec<u16>,
}

impl CompactSampleSizeBox {
    fn check_field_size(field_size: u8) -> Mp4FormatResult<u8> {
        if matches!(
            field_size,
            CompactSampleWidth::NIBBLE | CompactSampleWidth::BYTE | CompactSampleWidth::WORD
        ) {
            Ok(field_size)
        } else {
            Err(Mp4FormatError::InvalidField {
                box_type: FourCC::STZ2,
                field: "field_size",
                reason: format!("unsupported stz2 field_size {field_size} (expected 4, 8, or 16)"),
            })
        }
    }

    pub fn into_sample_size_box(self) -> SampleSizeBox {
        SampleSizeBox {
            full_header: FullBoxHeader::new(0, 0),
            mode: SampleSizeMode::Variable(self.sample_sizes.into_iter().map(u32::from).collect()),
        }
    }
}

impl CompactSampleSizeBox {
    pub(crate) fn read_prefix<C: ByteCursor>(
        c: &mut C,
    ) -> Mp4FormatResult<(FullBoxHeader, u8, u32)> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, |c| FullBoxHeader::decode_v0(c, FourCC::STZ2))?;
        c.advance(f.reserved, 3)?;
        let field_size = c.try_map_u8(f.field_size, Self::check_field_size)?;
        let sample_count = c.u32_be(f.sample_count)?;
        Ok((full_header, field_size, sample_count))
    }
}

impl WireInspect for CompactSampleSizeBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let (full_header, field_size, sample_count) = Self::read_prefix(c)?;
        let sample_count = sample_count as usize;
        let byte_len = match field_size {
            CompactSampleWidth::NIBBLE => sample_count.div_ceil(2),
            CompactSampleWidth::BYTE => sample_count,
            CompactSampleWidth::WORD => sample_count
                .checked_mul(2)
                .ok_or(Mp4FormatError::SizeOverflow("stz2 16-bit table"))?,
            other => {
                return Err(Mp4FormatError::InvalidField {
                    box_type: FourCC::STZ2,
                    field: "field_size",
                    reason: format!("unsupported stz2 field_size {other} (expected 4, 8, or 16)"),
                });
            }
        };
        if c.remaining() < byte_len {
            return Err(Mp4FormatError::BoxTruncated {
                box_type: FourCC::STZ2,
                expected: byte_len as u64,
                actual: c.remaining() as u64,
            });
        }
        let sample_sizes = if field_size == CompactSampleWidth::NIBBLE {
            c.packed_u4_table(f.sample_sizes, f.padding, sample_count as u32, |pad| {
                if pad != 0 {
                    return Err(Mp4FormatError::InvalidField {
                        box_type: FourCC::STZ2,
                        field: "padding",
                        reason: format!("expected zero, got {pad}"),
                    });
                }
                Ok(())
            })?
        } else {
            c.table_entries(f.sample_sizes, sample_count, |ec, idx| {
                Ok::<_, Mp4FormatError>(if field_size == CompactSampleWidth::BYTE {
                    u16::from(ec.u8_indexed(f.sample_sizes, idx)?)
                } else {
                    ec.u16_be_indexed(f.sample_sizes, idx)?
                })
            })?
        };
        Ok(Self {
            full_header,
            field_size,
            sample_sizes,
        })
    }
}

impl WireDecode for CompactSampleSizeBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for CompactSampleSizeBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        let width = Self::check_field_size(self.field_size)?;
        let count = u32::try_from(self.sample_sizes.len())
            .map_err(|_| Mp4FormatError::SizeOverflow("stz2 sample count"))?;
        if width < CompactSampleWidth::WORD
            && self.sample_sizes.iter().any(|&size| size >= 1u16 << width)
        {
            return Err(Mp4FormatError::InvalidField {
                box_type: FourCC::STZ2,
                field: "entry_size",
                reason: format!("sample size exceeds the {width}-bit field"),
            });
        }
        self.full_header.encode_v0(writer, FourCC::STZ2)?;
        writer.write_slice(&[0u8; 3]);
        writer.write_u8(width);
        writer.write_u32_be(count);
        match width {
            CompactSampleWidth::NIBBLE => {
                for pair in self.sample_sizes.chunks(2) {
                    let hi = pair[0] as u8;
                    let lo = pair.get(1).map_or(0, |&v| v as u8);
                    writer.write_u8((hi << 4) | lo);
                }
            }
            CompactSampleWidth::BYTE => {
                for &sz in &self.sample_sizes {
                    writer.write_u8(sz as u8);
                }
            }
            CompactSampleWidth::WORD => {
                for &sz in &self.sample_sizes {
                    writer.write_u16_be(sz);
                }
            }
            other => {
                return Err(Mp4FormatError::InvalidField {
                    box_type: FourCC::STZ2,
                    field: "field_size",
                    reason: format!("unsupported stz2 field_size {other}"),
                });
            }
        }
        Ok(())
    }
}

/// `ChunkOffsetBox` (`stco` 32-bit or `co64` 64-bit).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "chunk_offset_box", spec = media_standards::ISO_14496_12_2026, syntax = "8.7.5.2", semantics = "8.7.5.3")]
#[wire_transient(
    entry_count,
    domain = Numeric,
    doc = "Number of chunk offset entries following this count."
)]
pub struct ChunkOffsetBox {
    /// Version and flags preceding the chunk offsets. The box type selects 32-bit stco or 64-bit co64 entries.
    #[wire(domain = Structure)]
    pub full_header: FullBoxHeader,
    /// Byte offsets from the start of the file to each chunk, indexed from zero in chunk order, encoded as 32-bit in `stco` or 64-bit in `co64`.
    #[wire(domain = Numeric, hex)]
    pub offsets: Vec<u64>,
}

impl WireInspectWith<bool> for ChunkOffsetBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(c: &mut C, is_64bit: bool) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let box_type = if is_64bit { FourCC::CO64 } else { FourCC::STCO };
        let full_header = c.scope(f.full_header, |c| FullBoxHeader::decode_v0(c, box_type))?;
        let count = c.u32_be(f.entry_count)? as usize;
        let elem_bytes = if is_64bit { 8usize } else { 4usize };
        let expected = count
            .checked_mul(elem_bytes)
            .ok_or(Mp4FormatError::SizeOverflow("chunk offset entries"))?;
        if c.remaining() < expected {
            return Err(Mp4FormatError::BoxTruncated {
                box_type,
                expected: expected as u64,
                actual: c.remaining() as u64,
            });
        }
        let offsets = c.table_entries(f.offsets, count, |ec, idx| {
            Ok::<_, Mp4FormatError>(if is_64bit {
                ec.u64_be_indexed(f.offsets, idx)?
            } else {
                u64::from(ec.u32_be_indexed(f.offsets, idx)?)
            })
        })?;
        Ok(Self {
            full_header,
            offsets,
        })
    }
}

impl ChunkOffsetBox {
    #[inline]
    pub fn is_64bit(&self) -> bool {
        self.offsets.iter().any(|&o| o > u64::from(u32::MAX))
    }

    pub fn decode_stco<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Mp4FormatResult<Self> {
        Self::decode_wire_with(reader, false)
    }

    pub fn decode_co64<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Mp4FormatResult<Self> {
        Self::decode_wire_with(reader, true)
    }

    pub fn encode_stco(&self, writer: &mut ByteWriter<'_>) -> Mp4FormatResult<()> {
        writer.transaction(|writer| {
            self.full_header.encode_v0(writer, FourCC::STCO)?;
            let count = u32::try_from(self.offsets.len())
                .map_err(|_| Mp4FormatError::SizeOverflow("stco entry count"))?;
            writer.write_u32_be(count);
            for &offset in &self.offsets {
                let o32 = u32::try_from(offset)
                    .map_err(|_| Mp4FormatError::SizeOverflow("stco 32-bit chunk offset"))?;
                writer.write_u32_be(o32);
            }
            Ok(())
        })
    }

    pub fn encode_co64(&self, writer: &mut ByteWriter<'_>) -> Mp4FormatResult<()> {
        let count = u32::try_from(self.offsets.len())
            .map_err(|_| Mp4FormatError::SizeOverflow("co64 entry count"))?;
        self.full_header.encode_v0(writer, FourCC::CO64)?;
        writer.write_u32_be(count);
        for &offset in &self.offsets {
            writer.write_u64_be(offset);
        }
        Ok(())
    }
}

/// `SyncSampleBox` (`stss` FullBox payload, 1-based sample numbers).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "stss", spec = media_standards::ISO_14496_12_2026, syntax = "8.6.2.2", semantics = "8.6.2.3", constraint = "8.6.2.1")]
#[wire_transient(
    entry_count,
    domain = Numeric,
    doc = "A count of zero means no sync samples. When stss is absent every sample is a sync sample."
)]
#[wire_scope(
    entry,
    doc = "Sync sample table entry indexed from zero in ascending sample order."
)]
pub struct SyncSampleBox {
    /// Version and flags preceding the list of one-based sync sample numbers.
    #[wire(domain = Structure)]
    pub full_header: FullBoxHeader,
    /// Strictly increasing one-based sample numbers identifying sync samples.
    #[wire(domain = Numeric)]
    pub sample_numbers: Vec<NonZeroU32>,
}

fn check_sync_order(previous: NonZeroU32, sample: NonZeroU32) -> Mp4FormatResult<()> {
    if previous >= sample {
        return Err(Mp4FormatError::InvalidField {
            box_type: FourCC::STSS,
            field: "sample_number",
            reason: "sync sample numbers must be strictly increasing".into(),
        });
    }
    Ok(())
}

impl WireInspect for SyncSampleBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, |c| FullBoxHeader::decode_v0(c, FourCC::STSS))?;
        let count = c.u32_be(f.entry_count)? as usize;
        let expected = count
            .checked_mul(4)
            .ok_or(Mp4FormatError::SizeOverflow("stss entries"))?;
        if c.remaining() < expected {
            return Err(Mp4FormatError::BoxTruncated {
                box_type: FourCC::STSS,
                expected: expected as u64,
                actual: c.remaining() as u64,
            });
        }
        let sample_numbers =
            c.table_entries_with_previous(f.entry, count, |ec, idx, previous| {
                ec.scope_indexed(f.entry, idx, |sc| {
                    sc.try_map_u32_be(f.sample_numbers, |raw| {
                        let sample =
                            NonZeroU32::new(raw).ok_or_else(|| Mp4FormatError::InvalidField {
                                box_type: FourCC::STSS,
                                field: "sample_number",
                                reason: "stss sample_number is 1-based and cannot be 0".to_owned(),
                            })?;
                        if let Some(&prev) = previous {
                            check_sync_order(prev, sample)?;
                        }
                        Ok::<_, Mp4FormatError>(sample)
                    })
                })
            })?;
        Ok(Self {
            full_header,
            sample_numbers,
        })
    }
}

impl WireDecode for SyncSampleBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for SyncSampleBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        for pair in self.sample_numbers.windows(2) {
            check_sync_order(pair[0], pair[1])?;
        }
        let count = u32::try_from(self.sample_numbers.len())
            .map_err(|_| Mp4FormatError::SizeOverflow("stss entry count"))?;
        self.full_header.encode_v0(writer, FourCC::STSS)?;
        writer.write_u32_be(count);
        for &num in &self.sample_numbers {
            writer.write_u32_be(num.get());
        }
        Ok(())
    }
}

#[cfg(test)]
mod stz2_tests {
    use bytes::{Bytes, BytesMut};
    use wire_codec::{BitHit, BitPos, InspectOptions, NodeStatus, SyntaxValue};

    use super::*;

    fn assert_invalid(err: Mp4FormatError, expected: &str) {
        assert!(matches!(
            err,
            Mp4FormatError::InvalidField {
                box_type: FourCC::STZ2,
                field,
                ..
            } if field == expected
        ));
    }

    #[test]
    fn stz2_pads_only_an_unpaired_high_nibble() {
        for (payload, sample_sizes) in [
            (
                [0, 0, 0, 0, 0, 0, 0, 4, 0, 0, 0, 3, 0x23, 0x40],
                vec![2, 3, 4],
            ),
            (
                [0, 0, 0, 0, 0, 0, 0, 4, 0, 0, 0, 4, 0x23, 0x4d],
                vec![2, 3, 4, 13],
            ),
            ([0, 0, 0, 0, 0, 0, 0, 8, 0, 0, 0, 2, 2, 255], vec![2, 255]),
            (
                [0, 0, 0, 0, 0, 0, 0, 16, 0, 0, 0, 1, 255, 255],
                vec![u16::MAX],
            ),
        ] {
            let value = CompactSampleSizeBox {
                full_header: FullBoxHeader::default(),
                field_size: payload[7],
                sample_sizes,
            };
            assert_eq!(&value.encode_to_bytes().unwrap()[..], &payload);
            assert_eq!(
                CompactSampleSizeBox::decode_exact(&payload[..]).unwrap(),
                value
            );
            let report = CompactSampleSizeBox::inspect_bytes(Bytes::copy_from_slice(&payload));
            assert_eq!(report.parsed.unwrap(), value);
            let width = report.tree.find_by_path("field_size").unwrap();
            let expected = match payload[7] {
                4 => "Nibble",
                8 => "Byte",
                16 => "Word",
                other => panic!("unexpected test width {other}"),
            };
            assert_eq!(width.value_info().unwrap().label, expected);
            let padding = report.tree.find_by_path("padding");
            if value.field_size == 4 && value.sample_sizes.len() == 3 {
                let pad = padding.unwrap();
                assert_eq!(pad.value, SyntaxValue::UInt(0));
                assert_eq!(pad.status, NodeStatus::Ok);
                assert_eq!(pad.span.start, BitPos::new(13, 4));
                assert_eq!(pad.span.end, BitPos::new(14, 0));
            } else {
                assert!(padding.is_none());
            }
        }
    }

    #[test]
    fn stz2_nonzero_padding_is_invalid_even_outside_the_sample_window() {
        let bytes = Bytes::from_static(&[0, 0, 0, 0, 0, 0, 0, 4, 0, 0, 0, 3, 0x23, 0x4d, 0xaa]);
        let mut reader = ByteReader::from_slice(&bytes);
        assert_invalid(
            CompactSampleSizeBox::decode(&mut reader).unwrap_err(),
            "padding",
        );
        assert_eq!(&reader.read_remaining_bytes()[..], &[0xaa]);
        for limit in [1, 3] {
            let options = InspectOptions::new().with_table_inline_limit(limit);
            let (report, suffix) =
                CompactSampleSizeBox::inspect_prefix_with_options(bytes.clone(), options);
            assert_invalid(report.parsed.unwrap_err(), "padding");
            assert_eq!(&suffix[..], &[0xaa]);
            let tree = &report.tree;
            let pad = tree.find_by_path("padding").unwrap();
            assert_eq!(pad.value, SyntaxValue::UInt(13));
            assert_eq!(pad.status, NodeStatus::Invalid);
            assert_eq!(pad.span.start, BitPos::new(13, 4));
            assert_eq!(pad.span.end, BitPos::new(14, 0));
            assert_eq!(pad.span.effective_bits, 4);
            assert_eq!(tree.node_at_bit(pad.span.start), BitHit::Node(pad.id));
            assert!(
                tree.diagnostics
                    .iter()
                    .any(|d| d.node_id == pad.id && d.span == pad.span)
            );
            if limit == 3 {
                let last = tree.find_by_path("sample_sizes[2]").unwrap();
                assert_eq!(last.value, SyntaxValue::UInt(4));
                assert_eq!(last.status, NodeStatus::Ok);
                assert_eq!(last.span.end, pad.span.start);
                assert_eq!(tree.node_at_bit(BitPos::new(13, 3)), BitHit::Node(last.id));
            } else {
                assert_eq!(tree.omitted_entry_count(), 2);
            }
        }
    }

    #[test]
    fn stz2_checks_width_before_count_and_rejects_lossy_writes() {
        let payload = Bytes::from_static(&[0, 0, 0, 0, 0, 0, 0, 3]);
        assert_invalid(
            CompactSampleSizeBox::decode_exact(payload.clone()).unwrap_err(),
            "field_size",
        );
        let report = CompactSampleSizeBox::inspect_bytes(payload);
        assert_invalid(report.parsed.unwrap_err(), "field_size");
        let width = report.tree.find_by_path("field_size").unwrap();
        assert_eq!(width.value, SyntaxValue::UInt(3));
        assert_eq!(width.status, NodeStatus::Invalid);
        assert!(width.value_info().is_none());
        assert_eq!(width.span.byte_range(), 7..8);
        for (field_size, sample_sizes, field) in [
            (3, vec![], "field_size"),
            (4, vec![1, 16], "entry_size"),
            (8, vec![1, 256], "entry_size"),
        ] {
            let value = CompactSampleSizeBox {
                full_header: FullBoxHeader::default(),
                field_size,
                sample_sizes,
            };
            let mut buf = BytesMut::from(&b"prefix"[..]);
            assert_invalid(
                value.encode(&mut ByteWriter::new(&mut buf)).unwrap_err(),
                field,
            );
            assert_eq!(&buf[..], b"prefix");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use wire_codec::{
        BitHit, InspectOptions, NodeStatus, SyntaxValue, TableSelection, TableWindow,
    };

    #[test]
    fn ctts_version_controls_signedness_and_stts_only_accepts_v0() {
        let mut raw = [0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 1, 255, 255, 255, 255];
        for (version, value) in [
            (0, SyntaxValue::UInt(u64::from(u32::MAX))),
            (1, SyntaxValue::Int(-1)),
        ] {
            raw[0] = version;
            let report = CompositionOffsetBox::inspect_slice(&raw);
            let mut ctts = report.parsed.unwrap();
            assert_eq!(ctts, CompositionOffsetBox::decode_exact(&raw[..]).unwrap());
            assert_eq!(ctts.encode_to_bytes().unwrap().as_ref(), raw);
            let node = report
                .tree
                .find_by_path("entries[0].sample_offset")
                .unwrap();
            assert_eq!(node.value, value);
            assert_eq!(node.span.byte_range(), 12..16);
            ctts.full_header.version ^= 1;
            assert!(matches!(
                ctts.encode_to_bytes(),
                Err(Mp4FormatError::InvalidField {
                    field: "version",
                    ..
                })
            ));
        }
        let report = TimeToSampleBox::inspect_slice(&raw);
        assert!(matches!(
            report.parsed,
            Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::STTS,
                version: 1
            })
        ));
        let node = report.tree.find_by_path("full_header.version").unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(node.span.byte_range(), 0..1);
    }

    #[test]
    fn stbl_rolls_back_all_preceding_boxes_on_bad_sync_order() {
        use crate::boxes::SampleTableBox;
        use bytes::BytesMut;

        let raw = b"\0\0\0\x10stsd\0\0\0\0\0\0\0\0\
                    \0\0\0\x10stts\0\0\0\0\0\0\0\0\
                    \0\0\0\x10stsc\0\0\0\0\0\0\0\0\
                    \0\0\0\x14stsz\0\0\0\0\0\0\0\x04\0\0\0\x02\
                    \0\0\0\x10stco\0\0\0\0\0\0\0\0\
                    \0\0\0\x18stss\0\0\0\0\0\0\0\x02\0\0\0\x01\0\0\0\x02";
        let mut table = SampleTableBox::decode_exact(raw.as_slice()).unwrap();
        assert_eq!(table.encode_to_bytes().unwrap().as_ref(), raw);
        table.stss.as_mut().unwrap().sample_numbers.reverse();
        let mut output = BytesMut::from(&b"prefix"[..]);
        assert!(matches!(
            table.encode(&mut ByteWriter::new(&mut output)),
            Err(Mp4FormatError::InvalidField {
                box_type: FourCC::STSS,
                field: "sample_number",
                ..
            })
        ));
        assert_eq!(output.as_ref(), b"prefix");
    }

    #[test]
    fn sync_samples_are_in_increasing_order() {
        let raw = Bytes::from_static(&[0, 0, 0, 0, 0, 0, 0, 3, 0, 0, 0, 2, 0, 0, 0, 1, 0, 0, 0, 4]);
        let mut plain = ByteReader::new(raw.clone());
        assert!(matches!(
            SyncSampleBox::decode(&mut plain),
            Err(Mp4FormatError::InvalidField {
                box_type: FourCC::STSS,
                field: "sample_number",
                ..
            })
        ));
        let tail = plain.read_remaining_bytes();
        assert_eq!(tail, raw.slice(16..));
        for options in [
            InspectOptions::new(),
            InspectOptions::new().with_table_inline_limit(1),
            InspectOptions::new()
                .with_table_selection(TableSelection::window_at(8, TableWindow::new(2, 3))),
            InspectOptions::new().with_table_selection(TableSelection::containing_byte(10, 1)),
        ] {
            let (report, suffix) = SyncSampleBox::inspect_prefix_with_options(raw.clone(), options);
            assert!(matches!(
                report.parsed,
                Err(Mp4FormatError::InvalidField {
                    box_type: FourCC::STSS,
                    field: "sample_number",
                    ..
                })
            ));
            assert_eq!(suffix, tail);
            let node = report.tree.find_by_path("entry[1].sample_numbers").unwrap();
            assert_eq!(node.status, NodeStatus::Invalid);
            assert_eq!(node.span.byte_range(), 12..16);
            assert_eq!(node.value, SyntaxValue::UInt(1));
            assert_eq!(
                report.tree.node_at_bit(node.span.start),
                BitHit::Node(node.id)
            );
            assert_eq!(report.tree.diagnostics[0].node_id, node.id);
            assert_eq!(report.tree.diagnostics[0].span, node.span);
        }
        let sync = SyncSampleBox {
            full_header: FullBoxHeader::new(0, 0),
            sample_numbers: vec![NonZeroU32::MIN; 2],
        };
        assert!(matches!(
            sync.encode_to_bytes(),
            Err(Mp4FormatError::InvalidField {
                field: "sample_number",
                ..
            })
        ));
    }
}
