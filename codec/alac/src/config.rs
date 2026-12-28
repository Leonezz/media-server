//! ALACSpecificConfig and its optional, immediately following layout.
use std::num::{NonZeroU8, NonZeroU32};

use bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, InspectLabel, StructSchema, WireDecode, WireEncode,
    WireInspect, WireSchema,
};

use crate::{AlacError, ChannelLayoutInfo};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, InspectLabel)]
#[inspect(table="alac.compatible_version", spec=media_standards::ALAC_COOKIE)]
#[repr(u8)]
pub enum CompatibleVersion {
    #[inspect(label = "Apple Lossless version 0")]
    V0 = 0,
}

impl TryFrom<u8> for CompatibleVersion {
    type Error = AlacError;
    fn try_from(raw: u8) -> Result<Self, AlacError> {
        if raw == Self::V0 as u8 {
            Ok(Self::V0)
        } else {
            Err(AlacError::Version(raw))
        }
    }
}
impl From<CompatibleVersion> for u8 {
    fn from(version: CompatibleVersion) -> Self {
        version as u8
    }
}

/// The cookie permits depths up to 32. A decoder may support a subset.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BitDepth(NonZeroU8);
impl BitDepth {
    pub const fn get(self) -> u8 {
        self.0.get()
    }
}
impl TryFrom<u8> for BitDepth {
    type Error = AlacError;
    fn try_from(bits: u8) -> Result<Self, AlacError> {
        NonZeroU8::new(bits)
            .filter(|v| u32::from(v.get()) <= i32::BITS)
            .map(Self)
            .ok_or(AlacError::BitDepth(bits))
    }
}
impl From<BitDepth> for u8 {
    fn from(bits: BitDepth) -> Self {
        bits.get()
    }
}
impl InspectLabel for BitDepth {}

/// The mandatory 24 bytes. Container headers and any layout are separate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, WireSchema)]
#[wire(reference(spec=media_standards::ALAC_COOKIE, role=syntax), note="ALACSpecificConfig", doc="Apple Lossless specific configuration, in big-endian byte order.")]
pub struct SpecificConfig {
    #[wire(
        unit = "samples",
        doc = "Samples per channel when a packet has no explicit length."
    )]
    pub frame_length: NonZeroU32,
    #[wire(values=CompatibleVersion, doc="Required decoder version.")]
    pub compatible_version: CompatibleVersion,
    #[wire(unit = "bits", doc = "Precision of each original signed PCM sample.")]
    pub bit_depth: BitDepth,
    #[wire(doc = "Adaptive Golomb history multiplier (pb).")]
    pub pb: u8,
    #[wire(doc = "Initial Golomb history (mb).")]
    pub mb: u8,
    #[wire(doc = "Upper bound for the adaptive Rice parameter (kb).")]
    pub kb: u8,
    #[wire(unit = "channels", doc = "Number of encoded audio channels.")]
    pub num_channels: NonZeroU8,
    #[wire(doc = "Declared maximum run parameter. Encoders may emit zero.")]
    pub max_run: u16,
    #[wire(unit = "bytes", doc = "Largest packet size, zero when unknown.")]
    pub max_frame_bytes: Option<NonZeroU32>,
    #[wire(unit = "bits/s", doc = "Average bit rate, zero when unknown.")]
    pub avg_bit_rate: Option<NonZeroU32>,
    #[wire(unit = "Hz", doc = "Sample rate of the encoded audio.")]
    pub sample_rate: NonZeroU32,
}

impl SpecificConfig {
    pub const LEN: usize = 24;
}

impl WireInspect for SpecificConfig {
    type Error = AlacError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;
    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, AlacError> {
        let f = Self::F;
        Ok(Self {
            frame_length: c.try_map_u32_be(f.frame_length, |v| {
                NonZeroU32::new(v).ok_or(AlacError::FrameLength)
            })?,
            compatible_version: c.try_map_u8(f.compatible_version, CompatibleVersion::try_from)?,
            bit_depth: c.try_map_u8(f.bit_depth, BitDepth::try_from)?,
            pb: c.u8(f.pb)?,
            mb: c.u8(f.mb)?,
            kb: c.u8(f.kb)?,
            num_channels: c.try_map_u8(f.num_channels, |v| {
                NonZeroU8::new(v).ok_or(AlacError::ChannelCount)
            })?,
            max_run: c.u16_be(f.max_run)?,
            max_frame_bytes: NonZeroU32::new(c.u32_be(f.max_frame_bytes)?),
            avg_bit_rate: NonZeroU32::new(c.u32_be(f.avg_bit_rate)?),
            sample_rate: c.try_map_u32_be(f.sample_rate, |v| {
                NonZeroU32::new(v).ok_or(AlacError::SampleRate)
            })?,
        })
    }
}

impl WireDecode for SpecificConfig {
    type Error = AlacError;
    fn decode<B: Buf + Clone>(c: &mut ByteReader<B>) -> Result<Self, AlacError> {
        Self::decode_wire(c)
    }
}

impl WireEncode for SpecificConfig {
    type Error = AlacError;
    fn encode(&self, w: &mut ByteWriter<'_>) -> Result<(), AlacError> {
        w.transaction(|w| {
            w.write_u32_be(self.frame_length.get());
            w.write_u8(self.compatible_version.into());
            w.write_u8(self.bit_depth.get());
            w.write_u8(self.pb);
            w.write_u8(self.mb);
            w.write_u8(self.kb);
            w.write_u8(self.num_channels.get());
            w.write_u16_be(self.max_run);
            w.write_u32_be(self.max_frame_bytes.map_or(0, NonZeroU32::get));
            w.write_u32_be(self.avg_bit_rate.map_or(0, NonZeroU32::get));
            w.write_u32_be(self.sample_rate.get());
            Ok(())
        })
    }
}

/// Pass one bounded cookie. A 24-byte prefix is valid on its own, so the
/// container must determine the end before decoding the optional layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, WireSchema)]
#[wire(name="alac_cookie", reference(spec=media_standards::ALAC_COOKIE, role=syntax), note="Apple Lossless Magic Cookie", doc="Specific configuration and optional explicit channel order.")]
pub struct MagicCookie {
    /// Mandatory ALACSpecificConfig record.
    specific: SpecificConfig,
    /// Explicit channel order, when supplied by the encoder.
    layout: Option<ChannelLayoutInfo>,
}

impl MagicCookie {
    pub fn try_new(
        specific: SpecificConfig,
        layout: Option<ChannelLayoutInfo>,
    ) -> Result<Self, AlacError> {
        if let Some(info) = layout
            && info.tag.channels() != specific.num_channels.get()
        {
            return Err(AlacError::LayoutMismatch {
                channels: specific.num_channels.get(),
                layout: info.tag.channels(),
            });
        }
        Ok(Self { specific, layout })
    }

    pub const fn specific(&self) -> &SpecificConfig {
        &self.specific
    }

    /// Missing layout for more than two channels means discrete channels.
    pub const fn layout(&self) -> Option<ChannelLayoutInfo> {
        self.layout
    }
}

impl WireInspect for MagicCookie {
    type Error = AlacError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;
    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, AlacError> {
        let f = Self::F;
        let specific = c.scope(f.specific, SpecificConfig::decode_wire)?;
        let layout = c
            .has_remaining()
            .then(|| c.scope(f.layout, ChannelLayoutInfo::decode_wire))
            .transpose()?;
        Self::try_new(specific, layout).map_err(|err| c.field_error(f.layout, err))
    }
}
impl WireDecode for MagicCookie {
    type Error = AlacError;
    fn decode<B: Buf + Clone>(c: &mut ByteReader<B>) -> Result<Self, AlacError> {
        Self::decode_wire(c)
    }
}
impl WireEncode for MagicCookie {
    type Error = AlacError;
    fn encode(&self, w: &mut ByteWriter<'_>) -> Result<(), AlacError> {
        w.transaction(|w| {
            self.specific.encode(w)?;
            if let Some(layout) = self.layout {
                layout.encode(w)?;
            }
            Ok(())
        })
    }
}
