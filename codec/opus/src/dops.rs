//! Encapsulation of Opus in ISO Base Media File Format (`dOps` / `OpusSpecificBox` §4.3.2).
//!
//! Unlike RFC 7845 [`OpusHead`] (which uses little-endian integers and an `"OpusHead"` prefix),
//! `OpusSpecificBox` (`dOps`) omits the magic signature, uses `Version = 0`, and encodes
//! `PreSkip`, `InputSampleRate`, and `OutputGain` in **big-endian** network byte order.

use std::num::{NonZeroU8, NonZeroU32};

use bytes::Buf;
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
#[wire(
    name = "opus_specific_box",
    doc = "ISO BMFF OpusSpecificBox (dOps) decoder configuration payload.",
    note = "Big-endian counterpart to Ogg OpusHead without the 8-byte magic signature.",
    spec = media_standards::OPUS_ISOBMFF,
    syntax = "4.3.2",
    semantics = "4.3.2"
)]
#[wire_transient(
    mapping_family,
    values = crate::head::MappingFamily,
    doc = "Channel mapping family selecting channel layout and whether ChannelMappingTable follows.",
    note = "0 = RTP mono/stereo (no table); 1 = Vorbis surround; 2/3 = Ambisonics; 255 = discrete.",
    reference(spec = media_standards::RFC7845, clause = "5.1.1", role = semantics),
    reference(spec = media_standards::RFC8486, clause = "3", role = semantics)
)]
pub struct OpusSpecificBox {
    /// OpusSpecificBox format version byte.
    #[wire(
        domain = Fixed,
        note = "Must be 0 per Opus-in-ISOBMFF; readers must reject unsupported versions.",
        constraint = "4.3.2"
    )]
    pub version: DopsVersion,
    /// Number of output channels (1..=255).
    #[wire(
        domain = Numeric,
        unit = "channels",
        note = "Must be non-zero; matches Ogg OpusHead output channel count.",
        constraint = "4.3.2",
        reference(spec = media_standards::RFC7845, clause = "5.1", role = semantics)
    )]
    pub output_channel_count: NonZeroU8,
    /// Number of decoded 48 kHz samples per channel to discard from the start of playback.
    #[wire(
        domain = Numeric,
        unit = "samples",
        note = "Big-endian 16-bit unsigned integer.",
        reference(spec = media_standards::RFC7845, clause = "5.1", role = semantics)
    )]
    pub pre_skip: u16,
    /// Informational original input sample rate in Hz (`None` = `0` / unspecified).
    #[wire(
        domain = Numeric,
        unit = "Hz",
        doc = "Informational sample rate of the original input audio before encoding.",
        note = "Big-endian 32-bit unsigned integer; 0 means unspecified and does not affect the 48 kHz decoder clock.",
        reference(spec = media_standards::RFC7845, clause = "5.1", role = semantics)
    )]
    pub input_sample_rate: Option<NonZeroU32>,
    /// Signed Q7.8 fixed-point playback gain in 1/256 dB steps.
    #[wire(
        domain = Numeric,
        unit = "1/256 dB",
        note = "Big-endian 16-bit signed integer; linear amplitude scale is 10^(raw / (20 * 256)).",
        reference(spec = media_standards::RFC7845, clause = "5.1", role = semantics)
    )]
    pub output_gain: Q7_8Db,
    /// Optional multistream channel mapping table present when mapping_family is non-zero.
    #[wire(
        domain = Structure,
        reference(spec = media_standards::RFC7845, clause = "5.1.1", role = semantics),
        reference(spec = media_standards::RFC8486, clause = "3", role = semantics)
    )]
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
