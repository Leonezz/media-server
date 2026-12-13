use std::num::NonZeroU32;

use bytes::Buf;
use wire_codec::{ByteReader, ByteWriter, WireDecode, WireEncode};

use crate::{
    errors::{Mp4FormatError, Mp4FormatResult},
    fourcc::FourCC,
    header::FullBoxHeader,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SttsEntry {
    pub sample_count: u32,
    pub sample_delta: u32,
}

/// ISO/IEC 14496-12 §8.6.1.2 `TimeToSampleBox` (`stts` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TimeToSampleBox {
    pub full_header: FullBoxHeader,
    pub entries: Vec<SttsEntry>,
}

impl WireDecode for TimeToSampleBox {
    type Error = Mp4FormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let full_header = FullBoxHeader::decode(reader)?;
        let count = reader.read_u32_be()? as usize;
        let expected = count
            .checked_mul(8)
            .ok_or(Mp4FormatError::SizeOverflow("stts entries"))?;
        if reader.remaining() < expected {
            return Err(Mp4FormatError::BoxTruncated {
                box_type: FourCC::STTS,
                expected: expected as u64,
                actual: reader.remaining() as u64,
            });
        }
        let mut entries = Vec::with_capacity(count);
        for _ in 0..count {
            entries.push(SttsEntry {
                sample_count: reader.read_u32_be()?,
                sample_delta: reader.read_u32_be()?,
            });
        }
        Ok(Self {
            full_header,
            entries,
        })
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CttsEntryV0 {
    pub sample_count: u32,
    pub sample_offset: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CttsEntryV1 {
    pub sample_count: u32,
    pub sample_offset: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CttsEntries {
    V0(Vec<CttsEntryV0>),
    V1(Vec<CttsEntryV1>),
}

/// ISO/IEC 14496-12 §8.6.1.3 `CompositionOffsetBox` (`ctts` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompositionOffsetBox {
    pub full_header: FullBoxHeader,
    pub entries: CttsEntries,
}

impl WireDecode for CompositionOffsetBox {
    type Error = Mp4FormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let full_header = FullBoxHeader::decode(reader)?;
        let count = reader.read_u32_be()? as usize;
        let expected = count
            .checked_mul(8)
            .ok_or(Mp4FormatError::SizeOverflow("ctts entries"))?;
        if reader.remaining() < expected {
            return Err(Mp4FormatError::BoxTruncated {
                box_type: FourCC::CTTS,
                expected: expected as u64,
                actual: reader.remaining() as u64,
            });
        }
        let entries = match full_header.version {
            0 => {
                let mut v = Vec::with_capacity(count);
                for _ in 0..count {
                    v.push(CttsEntryV0 {
                        sample_count: reader.read_u32_be()?,
                        sample_offset: reader.read_u32_be()?,
                    });
                }
                CttsEntries::V0(v)
            }
            1 => {
                let mut v = Vec::with_capacity(count);
                for _ in 0..count {
                    v.push(CttsEntryV1 {
                        sample_count: reader.read_u32_be()?,
                        sample_offset: reader.read_i32_be()?,
                    });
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StscEntry {
    pub first_chunk: NonZeroU32,
    pub samples_per_chunk: u32,
    pub sample_description_index: NonZeroU32,
}

/// ISO/IEC 14496-12 §8.7.4 `SampleToChunkBox` (`stsc` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SampleToChunkBox {
    pub full_header: FullBoxHeader,
    pub entries: Vec<StscEntry>,
}

impl WireDecode for SampleToChunkBox {
    type Error = Mp4FormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let full_header = FullBoxHeader::decode(reader)?;
        let count = reader.read_u32_be()? as usize;
        let expected = count
            .checked_mul(12)
            .ok_or(Mp4FormatError::SizeOverflow("stsc entries"))?;
        if reader.remaining() < expected {
            return Err(Mp4FormatError::BoxTruncated {
                box_type: FourCC::STSC,
                expected: expected as u64,
                actual: reader.remaining() as u64,
            });
        }
        let mut entries = Vec::with_capacity(count);
        for _ in 0..count {
            let first_chunk = NonZeroU32::new(reader.read_u32_be()?).ok_or_else(|| {
                Mp4FormatError::InvalidField {
                    box_type: FourCC::STSC,
                    field: "first_chunk",
                    reason: "stsc first_chunk is 1-based and cannot be 0".to_owned(),
                }
            })?;
            let samples_per_chunk = reader.read_u32_be()?;
            let sample_description_index =
                NonZeroU32::new(reader.read_u32_be()?).ok_or_else(|| {
                    Mp4FormatError::InvalidField {
                        box_type: FourCC::STSC,
                        field: "sample_description_index",
                        reason: "stsc sample_description_index is 1-based and cannot be 0"
                            .to_owned(),
                    }
                })?;
            entries.push(StscEntry {
                first_chunk,
                samples_per_chunk,
                sample_description_index,
            });
        }
        Ok(Self {
            full_header,
            entries,
        })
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SampleSizeBox {
    pub full_header: FullBoxHeader,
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

impl WireDecode for SampleSizeBox {
    type Error = Mp4FormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let full_header = FullBoxHeader::decode(reader)?;
        let raw_sample_size = reader.read_u32_be()?;
        let sample_count = reader.read_u32_be()?;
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
            if reader.remaining() < expected {
                return Err(Mp4FormatError::BoxTruncated {
                    box_type: FourCC::STSZ,
                    expected: expected as u64,
                    actual: reader.remaining() as u64,
                });
            }
            let mut sizes = Vec::with_capacity(count);
            for _ in 0..count {
                sizes.push(reader.read_u32_be()?);
            }
            SampleSizeMode::Variable(sizes)
        };
        Ok(Self { full_header, mode })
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactSampleSizeBox {
    pub full_header: FullBoxHeader,
    pub field_size: u8,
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

impl WireDecode for CompactSampleSizeBox {
    type Error = Mp4FormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let full_header = FullBoxHeader::decode(reader)?;
        reader.advance(3)?; // reserved[3]
        let field_size = reader.read_u8()?;
        let sample_count = reader.read_u32_be()? as usize;
        let mut sample_sizes = Vec::with_capacity(sample_count);
        match field_size {
            4 => {
                let byte_len = sample_count.div_ceil(2);
                if reader.remaining() < byte_len {
                    return Err(Mp4FormatError::BoxTruncated {
                        box_type: FourCC::STZ2,
                        expected: byte_len as u64,
                        actual: reader.remaining() as u64,
                    });
                }
                for pair_idx in 0..byte_len {
                    let b = reader.read_u8()?;
                    sample_sizes.push(u16::from(b >> 4));
                    if pair_idx * 2 + 1 < sample_count {
                        sample_sizes.push(u16::from(b & 0x0F));
                    }
                }
            }
            8 => {
                if reader.remaining() < sample_count {
                    return Err(Mp4FormatError::BoxTruncated {
                        box_type: FourCC::STZ2,
                        expected: sample_count as u64,
                        actual: reader.remaining() as u64,
                    });
                }
                for _ in 0..sample_count {
                    sample_sizes.push(u16::from(reader.read_u8()?));
                }
            }
            16 => {
                let byte_len = sample_count
                    .checked_mul(2)
                    .ok_or(Mp4FormatError::SizeOverflow("stz2 16-bit table"))?;
                if reader.remaining() < byte_len {
                    return Err(Mp4FormatError::BoxTruncated {
                        box_type: FourCC::STZ2,
                        expected: byte_len as u64,
                        actual: reader.remaining() as u64,
                    });
                }
                for _ in 0..sample_count {
                    sample_sizes.push(reader.read_u16_be()?);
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChunkOffsetBox {
    pub full_header: FullBoxHeader,
    pub offsets: Vec<u64>,
}

impl ChunkOffsetBox {
    #[inline]
    pub fn is_64bit(&self) -> bool {
        self.offsets.iter().any(|&o| o > u64::from(u32::MAX))
    }

    pub fn decode_stco<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Mp4FormatResult<Self> {
        let full_header = FullBoxHeader::decode(reader)?;
        let count = reader.read_u32_be()? as usize;
        let expected = count
            .checked_mul(4)
            .ok_or(Mp4FormatError::SizeOverflow("stco entries"))?;
        if reader.remaining() < expected {
            return Err(Mp4FormatError::BoxTruncated {
                box_type: FourCC::STCO,
                expected: expected as u64,
                actual: reader.remaining() as u64,
            });
        }
        let mut offsets = Vec::with_capacity(count);
        for _ in 0..count {
            offsets.push(u64::from(reader.read_u32_be()?));
        }
        Ok(Self {
            full_header,
            offsets,
        })
    }

    pub fn decode_co64<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Mp4FormatResult<Self> {
        let full_header = FullBoxHeader::decode(reader)?;
        let count = reader.read_u32_be()? as usize;
        let expected = count
            .checked_mul(8)
            .ok_or(Mp4FormatError::SizeOverflow("co64 entries"))?;
        if reader.remaining() < expected {
            return Err(Mp4FormatError::BoxTruncated {
                box_type: FourCC::CO64,
                expected: expected as u64,
                actual: reader.remaining() as u64,
            });
        }
        let mut offsets = Vec::with_capacity(count);
        for _ in 0..count {
            offsets.push(reader.read_u64_be()?);
        }
        Ok(Self {
            full_header,
            offsets,
        })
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SyncSampleBox {
    pub full_header: FullBoxHeader,
    pub sample_numbers: Vec<NonZeroU32>,
}

impl WireDecode for SyncSampleBox {
    type Error = Mp4FormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let full_header = FullBoxHeader::decode(reader)?;
        let count = reader.read_u32_be()? as usize;
        let expected = count
            .checked_mul(4)
            .ok_or(Mp4FormatError::SizeOverflow("stss entries"))?;
        if reader.remaining() < expected {
            return Err(Mp4FormatError::BoxTruncated {
                box_type: FourCC::STSS,
                expected: expected as u64,
                actual: reader.remaining() as u64,
            });
        }
        let mut sample_numbers = Vec::with_capacity(count);
        for _ in 0..count {
            let num = NonZeroU32::new(reader.read_u32_be()?).ok_or_else(|| {
                Mp4FormatError::InvalidField {
                    box_type: FourCC::STSS,
                    field: "sample_number",
                    reason: "stss sample_number is 1-based and cannot be 0".to_owned(),
                }
            })?;
            sample_numbers.push(num);
        }
        Ok(Self {
            full_header,
            sample_numbers,
        })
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
