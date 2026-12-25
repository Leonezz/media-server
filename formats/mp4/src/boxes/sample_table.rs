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
#[wire(name = "stts_entry", spec = media_standards::ISO_14496_12_2022, syntax = "8.6.1.2")]
pub struct SttsEntry {
    /// Number of consecutive samples sharing this decode duration delta.
    pub sample_count: u32,
    /// Decode time delta between successive samples in the run, measured in media timescale ticks.
    #[wire(unit = "ticks")]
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
#[wire(name = "stts", spec = media_standards::ISO_14496_12_2022, syntax = "8.6.1.2")]
#[wire_transient(
    entry_count,
    doc = "Number of decode-time-to-sample run entries following this count."
)]
pub struct TimeToSampleBox {
    /// Version and flags for the run-length table of sample decoding durations.
    pub full_header: FullBoxHeader,
    /// Run-length decode-time entries indexed from zero in sample decoding order.
    pub entries: Vec<SttsEntry>,
}

impl WireInspect for TimeToSampleBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, FullBoxHeader::decode_wire)?;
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
        self.full_header.encode(writer)?;
        let count = u32::try_from(self.entries.len())
            .map_err(|_| Mp4FormatError::SizeOverflow("stts entry count"))?;
        writer.write_u32_be(count);
        for entry in &self.entries {
            writer.write_u32_be(entry.sample_count);
            writer.write_u32_be(entry.sample_delta);
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "ctts_entry_v0", spec = media_standards::ISO_14496_12_2022, syntax = "8.6.1.3")]
pub struct CttsEntryV0 {
    /// Number of consecutive samples sharing this unsigned composition offset.
    pub sample_count: u32,
    /// Non-negative offset added to decoding time to obtain composition time (CTS - DTS) in media timescale ticks.
    #[wire(unit = "ticks")]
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
#[wire(name = "ctts_entry_v1", spec = media_standards::ISO_14496_12_2022, syntax = "8.6.1.3")]
pub struct CttsEntryV1 {
    /// Number of consecutive samples sharing this signed composition offset.
    pub sample_count: u32,
    /// Signed offset added to decoding time to obtain composition time (CTS - DTS) in media timescale ticks.
    #[wire(unit = "ticks")]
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
#[wire(name = "ctts", spec = media_standards::ISO_14496_12_2022, syntax = "8.6.1.3")]
#[wire_transient(
    entry_count,
    doc = "Number of composition-offset run entries following this count."
)]
pub struct CompositionOffsetBox {
    /// FullBox version and flags header. Version 0 selects unsigned offsets and version 1 selects signed offsets.
    pub full_header: FullBoxHeader,
    /// Run-length composition-offset entries indexed from zero, encoded as unsigned (`v0`) or signed (`v1`) according to `full_header.version`.
    pub entries: CttsEntries,
}

impl WireInspect for CompositionOffsetBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, FullBoxHeader::decode_wire)?;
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
        let entries = match full_header.version {
            0 => CttsEntries::V0(c.table_entries(f.entries, count, |ec, idx| {
                ec.scope_indexed(f.entries, idx, CttsEntryV0::decode_wire)
            })?),
            1 => CttsEntries::V1(c.table_entries(f.entries, count, |ec, idx| {
                ec.scope_indexed(f.entries, idx, CttsEntryV1::decode_wire)
            })?),
            v => {
                return Err(Mp4FormatError::UnsupportedVersion {
                    box_type: FourCC::CTTS,
                    version: v,
                });
            }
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
        match &self.entries {
            CttsEntries::V0(entries) => {
                FullBoxHeader::new(0, self.full_header.flags).encode(writer)?;
                let count = u32::try_from(entries.len())
                    .map_err(|_| Mp4FormatError::SizeOverflow("ctts entry count"))?;
                writer.write_u32_be(count);
                for entry in entries {
                    writer.write_u32_be(entry.sample_count);
                    writer.write_u32_be(entry.sample_offset);
                }
            }
            CttsEntries::V1(entries) => {
                FullBoxHeader::new(1, self.full_header.flags).encode(writer)?;
                let count = u32::try_from(entries.len())
                    .map_err(|_| Mp4FormatError::SizeOverflow("ctts entry count"))?;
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
#[wire(name = "stsc_entry", spec = media_standards::ISO_14496_12_2022, syntax = "8.7.4")]
pub struct StscEntry {
    /// One-based index of the first chunk using this samples-per-chunk and sample-description run.
    pub first_chunk: NonZeroU32,
    /// Number of consecutive samples stored in each chunk covered by this run.
    pub samples_per_chunk: u32,
    /// One-based index into the track's `stsd` sample description table for samples in these chunks.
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
#[wire(name = "stsc", spec = media_standards::ISO_14496_12_2022, syntax = "8.7.4")]
#[wire_transient(
    entry_count,
    doc = "Number of sample-to-chunk run entries following this count."
)]
pub struct SampleToChunkBox {
    /// Version and flags for the table mapping chunk ranges to sample counts and description indices.
    pub full_header: FullBoxHeader,
    /// Chunk-run entries indexed from zero mapping consecutive chunks to sample counts and `stsd` descriptions.
    pub entries: Vec<StscEntry>,
}

impl WireInspect for SampleToChunkBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, FullBoxHeader::decode_wire)?;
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
        self.full_header.encode(writer)?;
        let count = u32::try_from(self.entries.len())
            .map_err(|_| Mp4FormatError::SizeOverflow("stsc entry count"))?;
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
#[wire(name = "stsz", spec = media_standards::ISO_14496_12_2022, syntax = "8.7.3.2")]
#[wire_transient(
    sample_size,
    unit = "bytes",
    doc = "Uniform byte size for every sample when non-zero, or 0 when individual sizes follow in `entry_size`."
)]
#[wire_transient(
    sample_count,
    doc = "Number of samples in the track, also the number of per-sample entries when the common sample size is zero."
)]
#[wire_transient(
    entry_size,
    unit = "bytes",
    doc = "Per-sample byte size table indexed from zero in sample order, present only when `sample_size` is 0."
)]
pub struct SampleSizeBox {
    /// Version and flags preceding the common sample size and any per-sample byte lengths.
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
        let full_header = c.scope(f.full_header, FullBoxHeader::decode_wire)?;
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
        self.full_header.encode(writer)?;
        match &self.mode {
            SampleSizeMode::Uniform {
                sample_size,
                sample_count,
            } => {
                writer.write_u32_be(sample_size.get());
                writer.write_u32_be(*sample_count);
            }
            SampleSizeMode::Variable(sizes) => {
                writer.write_u32_be(0);
                let count = u32::try_from(sizes.len())
                    .map_err(|_| Mp4FormatError::SizeOverflow("stsz sample count"))?;
                writer.write_u32_be(count);
                for &sz in sizes {
                    writer.write_u32_be(sz);
                }
            }
        }
        Ok(())
    }
}

/// `CompactSampleSizeBox` (`stz2` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "stz2", spec = media_standards::ISO_14496_12_2022, syntax = "8.7.3.3")]
#[wire_transient(
    padding,
    doc = "Trailing 4-bit zero padding in the final byte when `field_size` is 4 and `sample_count` is odd."
)]
#[wire_transient(reserved, doc = "Three reserved bytes preceding `field_size`.")]
#[wire_transient(sample_count, doc = "Number of sample size entries in the table.")]
pub struct CompactSampleSizeBox {
    /// Version and flags before the compact sample size table. The field_size code selects the packing width.
    pub full_header: FullBoxHeader,
    /// Number of bits per packed sample size, restricted to 4, 8 or 16.
    pub field_size: u8,
    /// Per-sample byte sizes indexed from zero in sample order, stored as 4-bit nibbles (high nibble first), 8-bit, or 16-bit big-endian integers according to `field_size`.
    #[wire(unit = "bytes")]
    pub sample_sizes: Vec<u16>,
}

impl CompactSampleSizeBox {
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
        let full_header = c.scope(f.full_header, FullBoxHeader::decode_wire)?;
        c.advance(f.reserved, 3)?;
        let field_size = c.u8(f.field_size)?;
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
            4 => sample_count.div_ceil(2),
            8 => sample_count,
            16 => sample_count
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
        let sample_sizes = if field_size == 4 {
            c.packed_u4_table(f.sample_sizes, f.padding, sample_count as u32)?
        } else {
            c.table_entries(f.sample_sizes, sample_count, |ec, idx| {
                Ok::<_, Mp4FormatError>(if field_size == 8 {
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
        self.full_header.encode(writer)?;
        writer.write_slice(&[0u8; 3]);
        writer.write_u8(self.field_size);
        let count = u32::try_from(self.sample_sizes.len())
            .map_err(|_| Mp4FormatError::SizeOverflow("stz2 sample count"))?;
        writer.write_u32_be(count);
        match self.field_size {
            4 => {
                for pair in self.sample_sizes.chunks(2) {
                    let hi = (pair[0] as u8) & 0x0F;
                    let lo = pair.get(1).map_or(0, |&v| (v as u8) & 0x0F);
                    writer.write_u8((hi << 4) | lo);
                }
            }
            8 => {
                for &sz in &self.sample_sizes {
                    writer.write_u8(sz as u8);
                }
            }
            16 => {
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
#[wire(name = "chunk_offset_box", spec = media_standards::ISO_14496_12_2022, syntax = "8.7.5")]
#[wire_transient(
    entry_count,
    doc = "Number of chunk offset entries following this count."
)]
pub struct ChunkOffsetBox {
    /// Version and flags preceding the chunk offsets. The box type selects 32-bit stco or 64-bit co64 entries.
    pub full_header: FullBoxHeader,
    /// Byte offsets from the start of the file to each chunk, indexed from zero in chunk order, encoded as 32-bit in `stco` or 64-bit in `co64`.
    #[wire(hex)]
    pub offsets: Vec<u64>,
}

impl WireInspectWith<bool> for ChunkOffsetBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(c: &mut C, is_64bit: bool) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, FullBoxHeader::decode_wire)?;
        let count = c.u32_be(f.entry_count)? as usize;
        let elem_bytes = if is_64bit { 8usize } else { 4usize };
        let expected = count
            .checked_mul(elem_bytes)
            .ok_or(Mp4FormatError::SizeOverflow("chunk offset entries"))?;
        if c.remaining() < expected {
            return Err(Mp4FormatError::BoxTruncated {
                box_type: if is_64bit { FourCC::CO64 } else { FourCC::STCO },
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
        self.full_header.encode(writer)?;
        let count = u32::try_from(self.offsets.len())
            .map_err(|_| Mp4FormatError::SizeOverflow("stco entry count"))?;
        writer.write_u32_be(count);
        for &offset in &self.offsets {
            let o32 = u32::try_from(offset)
                .map_err(|_| Mp4FormatError::SizeOverflow("stco 32-bit chunk offset"))?;
            writer.write_u32_be(o32);
        }
        Ok(())
    }

    pub fn encode_co64(&self, writer: &mut ByteWriter<'_>) -> Mp4FormatResult<()> {
        self.full_header.encode(writer)?;
        let count = u32::try_from(self.offsets.len())
            .map_err(|_| Mp4FormatError::SizeOverflow("co64 entry count"))?;
        writer.write_u32_be(count);
        for &offset in &self.offsets {
            writer.write_u64_be(offset);
        }
        Ok(())
    }
}

/// `SyncSampleBox` (`stss` FullBox payload, 1-based sample numbers).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "stss", spec = media_standards::ISO_14496_12_2022, syntax = "8.6.2")]
#[wire_transient(
    entry_count,
    doc = "Number of sync sample entries following this count."
)]
#[wire_scope(
    entry,
    doc = "Sync sample table entry indexed from zero in ascending sample order."
)]
pub struct SyncSampleBox {
    /// Version and flags preceding the list of one-based sync sample numbers.
    pub full_header: FullBoxHeader,
    /// One-based sample numbers identifying sync samples that can serve as random access points.
    pub sample_numbers: Vec<NonZeroU32>,
}

impl WireInspect for SyncSampleBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, FullBoxHeader::decode_wire)?;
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
        let sample_numbers = c.table_entries(f.entry, count, |ec, idx| {
            ec.scope_indexed(f.entry, idx, |sc| {
                sc.try_map_u32_be(f.sample_numbers, |raw| {
                    NonZeroU32::new(raw).ok_or_else(|| Mp4FormatError::InvalidField {
                        box_type: FourCC::STSS,
                        field: "sample_number",
                        reason: "stss sample_number is 1-based and cannot be 0".to_owned(),
                    })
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
        self.full_header.encode(writer)?;
        let count = u32::try_from(self.sample_numbers.len())
            .map_err(|_| Mp4FormatError::SizeOverflow("stss entry count"))?;
        writer.write_u32_be(count);
        for &num in &self.sample_numbers {
            writer.write_u32_be(num.get());
        }
        Ok(())
    }
}
