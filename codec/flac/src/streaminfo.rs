//! RFC 9639 §8.2. STREAMINFO excludes both the marker and the block header.
use std::{
    num::{NonZeroU16, NonZeroU32, NonZeroU64},
    ops::RangeInclusive,
};

use crate::FlacError;
use bytes::Buf;
use wire_codec::{
    BitCursor, ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode,
    WireInspect, WireSchema,
};

pub(crate) const MIN_BLOCK_SIZE: u16 = 16;
const MIN_DEPTH: u8 = 4;

/// Validated audio properties used by a lossless decoder. A non-audio
/// STREAMINFO (zero sample rate) remains inspectable but cannot produce this.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AudioFormat {
    sample_rate: NonZeroU32,
    channels: u8,
    bits_per_sample: u8,
}
impl AudioFormat {
    pub const fn sample_rate(self) -> NonZeroU32 {
        self.sample_rate
    }
    pub const fn channels(self) -> u8 {
        self.channels
    }
    pub const fn bits_per_sample(self) -> u8 {
        self.bits_per_sample
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, WireSchema)]
#[wire(spec=media_standards::RFC9639,syntax="8.2",doc="Stream-wide bounds and default PCM properties.")]
pub struct StreamInfo {
    #[wire(
        unit = "samples",
        doc = "Minimum block size excluding a possible short last block."
    )]
    min_block_size: NonZeroU16,
    #[wire(
        unit = "samples",
        doc = "Maximum block size, including the final block."
    )]
    max_block_size: NonZeroU16,
    #[wire(unit = "bytes", doc = "Minimum encoded frame length, zero if unknown.")]
    min_frame_size: Option<NonZeroU32>,
    #[wire(unit = "bytes", doc = "Maximum encoded frame length, zero if unknown.")]
    max_frame_size: Option<NonZeroU32>,
    /// Bit-packed stream properties and sample count.
    properties: Properties,
    #[wire(doc = "MD5 of interleaved unencoded samples. An all-zero digest denotes unknown.")]
    md5: Option<[u8; 16]>,
}

impl StreamInfo {
    pub const LEN: usize = 34;
    pub fn block_sizes(&self) -> RangeInclusive<u16> {
        self.min_block_size.get()..=self.max_block_size.get()
    }
    pub const fn min_frame_size(&self) -> Option<NonZeroU32> {
        self.min_frame_size
    }
    pub const fn max_frame_size(&self) -> Option<NonZeroU32> {
        self.max_frame_size
    }
    pub const fn sample_rate(&self) -> Option<NonZeroU32> {
        self.properties.sample_rate
    }
    pub const fn channels(&self) -> u8 {
        self.properties.channels
    }
    pub const fn bits_per_sample(&self) -> u8 {
        self.properties.bits_per_sample
    }
    pub const fn total_samples(&self) -> Option<NonZeroU64> {
        self.properties.total_samples
    }
    pub const fn md5(&self) -> Option<[u8; 16]> {
        self.md5
    }
    pub fn audio_format(&self) -> Result<AudioFormat, FlacError> {
        Ok(AudioFormat {
            sample_rate: self.properties.sample_rate.ok_or(FlacError::NonAudio)?,
            channels: self.properties.channels,
            bits_per_sample: self.properties.bits_per_sample,
        })
    }

    fn properties(c: &mut impl BitCursor) -> Result<Properties, FlacError> {
        let f = Properties::F;
        let sample_rate = NonZeroU32::new(c.u32_bits(f.sample_rate, 20)?);
        let channels = c.u8_bits(f.channels, 3)? + 1;
        let bits_per_sample = c.try_map_bits(f.bits_per_sample, 5, |v| {
            let depth = v as u8 + 1;
            if depth < MIN_DEPTH {
                Err(FlacError::Precision(depth))
            } else {
                Ok(depth)
            }
        })?;
        let total_samples = NonZeroU64::new(c.bits(f.total_samples, 36)?);
        Ok(Properties {
            sample_rate,
            channels,
            bits_per_sample,
            total_samples,
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, WireSchema)]
#[wire(spec=media_standards::RFC9639,syntax="8.2",doc="Packed properties in the STREAMINFO metadata block.")]
struct Properties {
    #[wire(unit = "Hz", doc = "Default rate. Zero denotes a non-audio stream.")]
    sample_rate: Option<NonZeroU32>,
    #[wire(rename = "channels_minus_one", doc = "Number of channels minus one.")]
    channels: u8,
    #[wire(
        rename = "bits_per_sample_minus_one",
        doc = "Linear PCM precision minus one."
    )]
    bits_per_sample: u8,
    #[wire(
        unit = "samples",
        doc = "Interchannel samples across the stream, zero if unknown."
    )]
    total_samples: Option<NonZeroU64>,
}

impl WireInspect for StreamInfo {
    type Error = FlacError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, FlacError> {
        let f = Self::F;
        let min_block_size = c.try_map_u16_be(f.min_block_size, |v| {
            NonZeroU16::new(v)
                .filter(|v| v.get() >= MIN_BLOCK_SIZE)
                .ok_or(FlacError::BlockMinimum(v))
        })?;
        let max_block_size = c.try_map_u16_be(f.max_block_size, |v| {
            NonZeroU16::new(v)
                .filter(|&v| v >= min_block_size)
                .ok_or(FlacError::BlockRange {
                    min: min_block_size.get(),
                    max: v,
                })
        })?;
        let min_frame_size = NonZeroU32::new(c.u24_be(f.min_frame_size)?);
        let max_frame_size = NonZeroU32::new(c.u24_be(f.max_frame_size)?);
        if let (Some(min), Some(max)) = (min_frame_size, max_frame_size)
            && min > max
        {
            return Err(c.field_error(
                f.max_frame_size,
                FlacError::FrameRange {
                    min: min.get(),
                    max: max.get(),
                },
            ));
        }
        let properties =
            c.msb_prefix::<8, _, _, FlacError, _>(f.properties, |bits| Self::properties(bits))?;
        let checksum = c.array::<16>(f.md5)?;
        let md5 = (checksum != [0; 16]).then_some(checksum);
        Ok(Self {
            min_block_size,
            max_block_size,
            min_frame_size,
            max_frame_size,
            properties,
            md5,
        })
    }
}

impl WireDecode for StreamInfo {
    type Error = FlacError;
    fn decode<B: Buf + Clone>(c: &mut ByteReader<B>) -> Result<Self, FlacError> {
        Self::decode_wire(c)
    }
}
impl WireEncode for StreamInfo {
    type Error = FlacError;
    fn encode(&self, w: &mut ByteWriter<'_>) -> Result<(), FlacError> {
        w.transaction(|w| {
            w.write_u16_be(self.min_block_size.get());
            w.write_u16_be(self.max_block_size.get());
            w.write_u24_be(self.min_frame_size.map_or(0, NonZeroU32::get))?;
            w.write_u24_be(self.max_frame_size.map_or(0, NonZeroU32::get))?;
            w.write_u64_be(
                (u64::from(self.properties.sample_rate.map_or(0, NonZeroU32::get)) << 44)
                    | (u64::from(self.properties.channels - 1) << 41)
                    | (u64::from(self.properties.bits_per_sample - 1) << 36)
                    | self.properties.total_samples.map_or(0, NonZeroU64::get),
            );
            w.write_slice(&self.md5.unwrap_or([0; 16]));
            Ok(())
        })
    }
}
