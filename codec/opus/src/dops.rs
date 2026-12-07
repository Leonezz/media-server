//! Encapsulation of Opus in ISO Base Media File Format (`dOps` / `OpusSpecificBox` §4.3.2).
//!
//! Unlike RFC 7845 [`OpusHead`] (which uses little-endian integers and an `"OpusHead"` prefix),
//! `OpusSpecificBox` (`dOps`) omits the magic signature, uses `Version = 0`, and encodes
//! `PreSkip`, `InputSampleRate`, and `OutputGain` in **big-endian** network byte order.

use tokio_util::bytes::Buf;
use wire_codec::{ByteReader, ByteWriter, WireDecode, WireEncode};

use crate::{
    errors::{OpusCodecError, OpusCodecResult},
    head::{OPUS_HEAD_VERSION, OpusChannelMapping, OpusHead},
};

/// Canonical `OpusSpecificBox` version (`0`).
pub const DOPS_VERSION: u8 = 0;

/// ISO BMFF `OpusSpecificBox` (`dOps`) payload body (excluding the 8-byte MP4 `size + "dOps"` box header).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct OpusSpecificBox {
    pub version: u8,
    pub output_channel_count: u8,
    pub pre_skip: u16,
    pub input_sample_rate: u32,
    pub output_gain: i16,
    pub channel_mapping: OpusChannelMapping,
}

impl OpusSpecificBox {
    pub const MIN_LEN: usize = 11;

    pub fn validate(&self) -> OpusCodecResult<()> {
        if self.version != DOPS_VERSION {
            return Err(OpusCodecError::UnsupportedVersion(self.version));
        }
        self.channel_mapping.validate(self.output_channel_count)
    }

    #[inline]
    pub fn encoded_len(&self) -> usize {
        Self::MIN_LEN + self.channel_mapping.table_encoded_len()
    }
}

impl From<&OpusHead> for OpusSpecificBox {
    fn from(head: &OpusHead) -> Self {
        Self {
            version: DOPS_VERSION,
            output_channel_count: head.output_channel_count,
            pre_skip: head.pre_skip,
            input_sample_rate: head.input_sample_rate,
            output_gain: head.output_gain,
            channel_mapping: head.channel_mapping.clone(),
        }
    }
}

impl From<&OpusSpecificBox> for OpusHead {
    fn from(dops: &OpusSpecificBox) -> Self {
        Self {
            version: OPUS_HEAD_VERSION,
            output_channel_count: dops.output_channel_count,
            pre_skip: dops.pre_skip,
            input_sample_rate: dops.input_sample_rate,
            output_gain: dops.output_gain,
            channel_mapping: dops.channel_mapping.clone(),
        }
    }
}

impl WireDecode for OpusSpecificBox {
    type Error = OpusCodecError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let version = reader.read_u8()?;
        if version != DOPS_VERSION {
            return Err(OpusCodecError::UnsupportedVersion(version));
        }
        let output_channel_count = reader.read_u8()?;
        let pre_skip = reader.read_u16_be()?;
        let input_sample_rate = reader.read_u32_be()?;
        let output_gain = reader.read_i16_be()?;
        let mapping_family = reader.read_u8()?;
        let channel_mapping =
            OpusChannelMapping::decode_table(reader, mapping_family, output_channel_count)?;

        let dops = Self {
            version,
            output_channel_count,
            pre_skip,
            input_sample_rate,
            output_gain,
            channel_mapping,
        };
        dops.validate()?;
        Ok(dops)
    }
}

impl WireEncode for OpusSpecificBox {
    type Error = OpusCodecError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.validate()?;
        writer.write_u8(self.version);
        writer.write_u8(self.output_channel_count);
        writer.write_u16_be(self.pre_skip);
        writer.write_u32_be(self.input_sample_rate);
        writer.write_i16_be(self.output_gain);
        writer.write_u8(self.channel_mapping.family());
        self.channel_mapping.encode_table(writer);
        Ok(())
    }

    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}
