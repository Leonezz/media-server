//! Encapsulation of Opus in ISO Base Media File Format (`dOps` / `OpusSpecificBox` §4.3.2).
//!
//! Unlike RFC 7845 [`OpusHead`] (which uses little-endian integers and an `"OpusHead"` prefix),
//! `OpusSpecificBox` (`dOps`) omits the magic signature, uses `Version = 0`, and encodes
//! `PreSkip`, `InputSampleRate`, and `OutputGain` in **big-endian** network byte order.

use std::num::{NonZeroU8, NonZeroU32};

use tokio_util::bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, InspectLabel, StructSchema, WireDecode, WireEncode,
    WireInspect, WireSchema,
};

use crate::{
    errors::{OpusCodecError, OpusCodecResult},
    head::{OpusChannelMapping, OpusHead, OpusHeadVersion, Q7_8Db},
};

/// Normative `OpusSpecificBox` (`dOps`) version (`0` per Opus-in-ISOBMFF §4.3.2).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DopsVersion(u8);

impl DopsVersion {
    /// Canonical `OpusSpecificBox` version (`0`).
    pub const V0: Self = Self(0);

    pub const fn try_from_byte(raw: u8) -> OpusCodecResult<Self> {
        if raw != 0 {
            Err(OpusCodecError::UnsupportedVersion(raw))
        } else {
            Ok(Self::V0)
        }
    }

    #[inline]
    pub const fn raw(self) -> u8 {
        self.0
    }
}

impl TryFrom<u8> for DopsVersion {
    type Error = OpusCodecError;

    #[inline]
    fn try_from(value: u8) -> Result<Self, Self::Error> {
        Self::try_from_byte(value)
    }
}

impl From<DopsVersion> for u8 {
    #[inline]
    fn from(version: DopsVersion) -> Self {
        version.raw()
    }
}

impl InspectLabel for DopsVersion {}

/// ISO BMFF `OpusSpecificBox` (`dOps`) payload body (excluding the 8-byte MP4 `size + "dOps"` box header).
#[derive(Debug, Clone, PartialEq, Eq, Hash, WireSchema)]
#[wire(name = "opus_specific_box")]
#[wire_transient(mapping_family)]
pub struct OpusSpecificBox {
    pub version: DopsVersion,
    pub output_channel_count: NonZeroU8,
    #[wire(unit = "samples")]
    pub pre_skip: u16,
    /// Informational original input sample rate in Hz (`None` = `0` / unspecified).
    #[wire(unit = "Hz")]
    pub input_sample_rate: Option<NonZeroU32>,
    pub output_gain: Q7_8Db,
    pub channel_mapping: OpusChannelMapping,
}

impl OpusSpecificBox {
    pub const MIN_LEN: usize = 11;

    pub fn validate(&self) -> OpusCodecResult<()> {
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
            version: DopsVersion::V0,
            output_channel_count: head.output_channel_count,
            pre_skip: head.pre_skip,
            input_sample_rate: head.input_sample_rate,
            output_gain: head.output_gain,
            channel_mapping: head.channel_mapping.clone(),
        }
    }
}

impl From<OpusHead> for OpusSpecificBox {
    fn from(head: OpusHead) -> Self {
        Self {
            version: DopsVersion::V0,
            output_channel_count: head.output_channel_count,
            pre_skip: head.pre_skip,
            input_sample_rate: head.input_sample_rate,
            output_gain: head.output_gain,
            channel_mapping: head.channel_mapping,
        }
    }
}

impl From<&OpusSpecificBox> for OpusHead {
    fn from(dops: &OpusSpecificBox) -> Self {
        Self {
            version: OpusHeadVersion::V1,
            output_channel_count: dops.output_channel_count,
            pre_skip: dops.pre_skip,
            input_sample_rate: dops.input_sample_rate,
            output_gain: dops.output_gain,
            channel_mapping: dops.channel_mapping.clone(),
        }
    }
}

impl From<OpusSpecificBox> for OpusHead {
    fn from(dops: OpusSpecificBox) -> Self {
        Self {
            version: OpusHeadVersion::V1,
            output_channel_count: dops.output_channel_count,
            pre_skip: dops.pre_skip,
            input_sample_rate: dops.input_sample_rate,
            output_gain: dops.output_gain,
            channel_mapping: dops.channel_mapping,
        }
    }
}

impl WireInspect for OpusSpecificBox {
    type Error = OpusCodecError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let version = c.try_map_u8(f.version, DopsVersion::try_from_byte)?;
        let output_channel_count = c.try_map_u8(f.output_channel_count, |ch| {
            NonZeroU8::new(ch).ok_or(OpusCodecError::InvalidChannelCount(0))
        })?;
        let pre_skip = c.u16_be(f.pre_skip)?;
        let input_sample_rate = NonZeroU32::new(c.u32_be(f.input_sample_rate)?);
        let output_gain = c.try_map_i16_be(f.output_gain, |raw| {
            Ok::<_, OpusCodecError>(Q7_8Db::from_raw(raw))
        })?;
        let mapping_family = c.u8(f.mapping_family)?;
        let channel_mapping = c.scope(f.channel_mapping, |mc| {
            OpusChannelMapping::decode_table_wire(mc, mapping_family, output_channel_count)
        })?;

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

impl WireDecode for OpusSpecificBox {
    type Error = OpusCodecError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for OpusSpecificBox {
    type Error = OpusCodecError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.validate()?;
        writer.write_u8(self.version.raw());
        writer.write_u8(self.output_channel_count.get());
        writer.write_u16_be(self.pre_skip);
        writer.write_u32_be(self.input_sample_rate.map_or(0, NonZeroU32::get));
        writer.write_i16_be(self.output_gain.raw());
        writer.write_u8(self.channel_mapping.family());
        self.channel_mapping.encode_table(writer);
        Ok(())
    }

    fn encoded_size_hint(&self) -> usize {
        self.encoded_len()
    }
}
