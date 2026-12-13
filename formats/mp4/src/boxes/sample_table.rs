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
#[wire(name = "stts_entry")]
pub struct SttsEntry {
    pub sample_count: u32,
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

/// ISO/IEC 14496-12 §8.6.1.2 `TimeToSampleBox` (`stts` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "stts")]
#[wire_transient(entry_count)]
pub struct TimeToSampleBox {
    pub full_header: FullBoxHeader,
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
        let mut entries = Vec::with_capacity(count);
        for idx in 0..count {
            entries.push(c.scope_indexed(f.entries, idx as u32, SttsEntry::decode_wire)?);
        }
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
#[wire(name = "ctts_entry_v0")]
pub struct CttsEntryV0 {
    pub sample_count: u32,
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
#[wire(name = "ctts_entry_v1")]
pub struct CttsEntryV1 {
    pub sample_count: u32,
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

/// ISO/IEC 14496-12 §8.6.1.3 `CompositionOffsetBox` (`ctts` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "ctts")]
#[wire_transient(entry_count)]
pub struct CompositionOffsetBox {
    pub full_header: FullBoxHeader,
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
            0 => {
                let mut v = Vec::with_capacity(count);
                for idx in 0..count {
                    v.push(c.scope_indexed(f.entries, idx as u32, CttsEntryV0::decode_wire)?);
                }
                CttsEntries::V0(v)
            }
            1 => {
                let mut v = Vec::with_capacity(count);
                for idx in 0..count {
                    v.push(c.scope_indexed(f.entries, idx as u32, CttsEntryV1::decode_wire)?);
                }
                CttsEntries::V1(v)
            }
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
#[wire(name = "stsc_entry")]
pub struct StscEntry {
    pub first_chunk: NonZeroU32,
    pub samples_per_chunk: u32,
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

/// ISO/IEC 14496-12 §8.7.4 `SampleToChunkBox` (`stsc` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "stsc")]
#[wire_transient(entry_count)]
pub struct SampleToChunkBox {
    pub full_header: FullBoxHeader,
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
        let mut entries = Vec::with_capacity(count);
        for idx in 0..count {
            entries.push(c.scope_indexed(f.entries, idx as u32, StscEntry::decode_wire)?);
        }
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

/// ISO/IEC 14496-12 §8.7.3.2 `SampleSizeBox` (`stsz` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "stsz")]
#[wire_transient(sample_size, unit = "bytes")]
#[wire_transient(sample_count)]
#[wire_transient(entry_size, unit = "bytes")]
pub struct SampleSizeBox {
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

impl WireInspect for SampleSizeBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, FullBoxHeader::decode_wire)?;
        let raw_sample_size = c.u32_be(f.sample_size)?;
        let sample_count = c.u32_be(f.sample_count)?;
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
            let mut sizes = Vec::with_capacity(count);
            for idx in 0..count {
                sizes.push(c.u32_be_indexed(f.entry_size, idx as u32)?);
            }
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

/// ISO/IEC 14496-12 §8.7.3.3 `CompactSampleSizeBox` (`stz2` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "stz2")]
#[wire_transient(reserved)]
#[wire_transient(sample_count)]
pub struct CompactSampleSizeBox {
    pub full_header: FullBoxHeader,
    pub field_size: u8,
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

impl WireInspect for CompactSampleSizeBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, FullBoxHeader::decode_wire)?;
        c.advance(f.reserved, 3)?;
        let field_size = c.u8(f.field_size)?;
        let sample_count = c.u32_be(f.sample_count)? as usize;
        let mut sample_sizes = Vec::with_capacity(sample_count);
        match field_size {
            4 => {
                let byte_len = sample_count.div_ceil(2);
                if c.remaining() < byte_len {
                    return Err(Mp4FormatError::BoxTruncated {
                        box_type: FourCC::STZ2,
                        expected: byte_len as u64,
                        actual: c.remaining() as u64,
                    });
                }
                for pair_idx in 0..byte_len {
                    let b = c.u8_indexed(f.sample_sizes, pair_idx as u32)?;
                    sample_sizes.push(u16::from(b >> 4));
                    if pair_idx * 2 + 1 < sample_count {
                        sample_sizes.push(u16::from(b & 0x0F));
                    }
                }
            }
            8 => {
                if c.remaining() < sample_count {
                    return Err(Mp4FormatError::BoxTruncated {
                        box_type: FourCC::STZ2,
                        expected: sample_count as u64,
                        actual: c.remaining() as u64,
                    });
                }
                for idx in 0..sample_count {
                    sample_sizes.push(u16::from(c.u8_indexed(f.sample_sizes, idx as u32)?));
                }
            }
            16 => {
                let byte_len = sample_count
                    .checked_mul(2)
                    .ok_or(Mp4FormatError::SizeOverflow("stz2 16-bit table"))?;
                if c.remaining() < byte_len {
                    return Err(Mp4FormatError::BoxTruncated {
                        box_type: FourCC::STZ2,
                        expected: byte_len as u64,
                        actual: c.remaining() as u64,
                    });
                }
                for idx in 0..sample_count {
                    sample_sizes.push(c.u16_be_indexed(f.sample_sizes, idx as u32)?);
                }
            }
            other => {
                return Err(Mp4FormatError::InvalidField {
                    box_type: FourCC::STZ2,
                    field: "field_size",
                    reason: format!("unsupported stz2 field_size {other} (expected 4, 8, or 16)"),
                });
            }
        }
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

/// ISO/IEC 14496-12 §8.7.5 `ChunkOffsetBox` (`stco` 32-bit or `co64` 64-bit).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "chunk_offset_box")]
#[wire_transient(entry_count)]
pub struct ChunkOffsetBox {
    pub full_header: FullBoxHeader,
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
        let mut offsets = Vec::with_capacity(count);
        for idx in 0..count {
            let offset = if is_64bit {
                c.u64_be_indexed(f.offsets, idx as u32)?
            } else {
                u64::from(c.u32_be_indexed(f.offsets, idx as u32)?)
            };
            offsets.push(offset);
        }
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

/// ISO/IEC 14496-12 §8.6.2 `SyncSampleBox` (`stss` FullBox payload, 1-based sample numbers).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "stss")]
#[wire_transient(entry_count)]
#[wire_scope(entry)]
pub struct SyncSampleBox {
    pub full_header: FullBoxHeader,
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
        let mut sample_numbers = Vec::with_capacity(count);
        for idx in 0..count {
            let num = c.scope_indexed(f.entry, idx as u32, |ec| {
                ec.try_map_u32_be(f.sample_numbers, |raw| {
                    NonZeroU32::new(raw).ok_or_else(|| Mp4FormatError::InvalidField {
                        box_type: FourCC::STSS,
                        field: "sample_number",
                        reason: "stss sample_number is 1-based and cannot be 0".to_owned(),
                    })
                })
            })?;
            sample_numbers.push(num);
        }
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
