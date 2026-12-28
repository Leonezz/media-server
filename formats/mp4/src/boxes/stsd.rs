use std::{borrow::Cow, cell::OnceCell};

mod apple;
#[cfg(feature = "av2")]
mod av2;
mod prores;
mod wave;

pub use apple::{
    AlacSpecificBox, QuickTimeChannelDescription, QuickTimeChannelLayout, QuickTimeLayoutTag,
};
#[cfg(feature = "av2")]
pub use av2::{
    Av2CodecConfiguration, Av2PixelChannel, Av2PixelInformationBox, Av2Sample, Av2SampleEntryKind,
    CmafAv2Sequence, InBandAv2CodecConfigurationBox, OutOfBandAv2CodecConfigurationBox,
    PixelChannelId, PixelSubsampling,
};
pub use prores::{ProResSampleEntryKind, QuickTimeImageDescription};

use bytes::{Buf, Bytes, BytesMut};
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, InspectLabel, StructSchema, SyntaxValue, WireDecode,
    WireDecodeWith, WireEncode, WireInspect, WireInspectWith, WireSchema,
};

use crate::{
    boxes::{
        cenc::{
            OriginalFormatBox, ProtectionSchemeInfoBox, SchemeInformationBox, SchemeTypeBox,
            TrackEncryptionBox,
        },
        media_ext::{
            ChannelLayoutBox, CleanApertureBox, ColourInformationBox, ColourType,
            ContentLightLevelBox, FieldHandlingBox, MasteringDisplayColourVolumeBox,
            VisualSampleExtensions,
        },
    },
    descriptors::EsdsBox,
    errors::{Mp4FormatError, Mp4FormatResult},
    fourcc::FourCC,
    header::{
        FullBoxHeader, RawBox, decode_child_boxes, decode_child_boxes_at, decode_list_at,
        encode_box, encode_raw_box, finish_exact_sub,
    },
};

/// `pasp` (`PixelAspectRatioBox`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "pasp", spec = media_standards::ISO_14496_12_2026, syntax = "12.1.4.2", semantics = "12.1.4.3", constraint = "12.1.4.1")]
pub struct PixelAspectRatioBox {
    /// Horizontal spacing of adjacent pixels. Dividing by the vertical spacing gives the pixel aspect ratio.
    #[wire(constraint = "12.1.4.1")]
    pub h_spacing: u32,
    /// Vertical spacing of adjacent pixels, used as the denominator of the pixel aspect ratio.
    #[wire(constraint = "12.1.4.1")]
    pub v_spacing: u32,
}

impl PixelAspectRatioBox {
    fn check_spacing(field: &'static str, value: u32) -> Mp4FormatResult<u32> {
        if value == 0 {
            return Err(Mp4FormatError::InvalidField {
                box_type: FourCC::PASP,
                field,
                reason: "pixel spacing must be strictly positive".to_owned(),
            });
        }
        Ok(value)
    }
}

impl WireInspect for PixelAspectRatioBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        Ok(Self {
            h_spacing: c.try_map_u32_be(f.h_spacing, |n| Self::check_spacing("h_spacing", n))?,
            v_spacing: c.try_map_u32_be(f.v_spacing, |n| Self::check_spacing("v_spacing", n))?,
        })
    }
}

impl WireDecode for PixelAspectRatioBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for PixelAspectRatioBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        Self::check_spacing("h_spacing", self.h_spacing)?;
        Self::check_spacing("v_spacing", self.v_spacing)?;
        writer.write_u32_be(self.h_spacing);
        writer.write_u32_be(self.v_spacing);
        Ok(())
    }
}

/// `btrt` (`BitRateBox`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "btrt", spec = media_standards::ISO_14496_12_2026, syntax = "8.5.2.2", semantics = "8.5.2.3")]
pub struct BitRateBox {
    /// Size of the decoding buffer for the elementary stream.
    #[wire(unit = "bytes")]
    pub buffer_size_db: u32,
    /// Maximum bitrate over any one-second window.
    #[wire(unit = "bps")]
    pub max_bitrate: u32,
    /// Average bit rate over the presentation or the configured target average for a stream.
    #[wire(unit = "bps")]
    pub avg_bitrate: u32,
}

impl WireInspect for BitRateBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        Ok(Self {
            buffer_size_db: c.u32_be(f.buffer_size_db)?,
            max_bitrate: c.u32_be(f.max_bitrate)?,
            avg_bitrate: c.u32_be(f.avg_bitrate)?,
        })
    }
}

impl WireDecode for BitRateBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for BitRateBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_u32_be(self.buffer_size_db);
        writer.write_u32_be(self.max_bitrate);
        writer.write_u32_be(self.avg_bitrate);
        Ok(())
    }
}

/// Common 78-byte `VisualSampleEntry` header.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_14496_12_2026, syntax = "12.1.3.2", semantics = "12.1.3.3")]
#[wire(name = "visual_sample_entry_header")]
#[wire_transient(
    reserved_6,
    direct_only,
    syntax = "8.5.2.2",
    doc = "Six reserved bytes of the base `SampleEntry` header, normally zero."
)]
#[wire_transient(
    pre_defined_2,
    doc = "Two predefined bytes preceding `reserved_2`, normally zero."
)]
#[wire_transient(
    reserved_2,
    doc = "Two reserved bytes following `pre_defined_2`, normally zero."
)]
#[wire_transient(
    pre_defined_12,
    doc = "Twelve predefined bytes (three 32-bit values) preceding `width`, normally zero."
)]
#[wire_transient(
    reserved_4,
    doc = "Four reserved bytes following `vert_resolution`, normally zero."
)]
#[wire_transient(
    pre_defined_trailing,
    doc = "Two trailing predefined bytes at the end of the visual header, normally `0xFFFF` (`-1`)."
)]
pub struct VisualSampleEntryHeader {
    /// One-based index into the data reference box for this track.
    #[wire(direct_only, syntax = "8.5.2.2", semantics = "8.5.2.3", reference(spec = media_standards::ISO_14496_12_2026, role = informative, clause = "8.7.2"))]
    pub data_reference_index: u16,
    /// Maximum visual width of the stream described by this sample entry.
    #[wire(unit = "px")]
    pub width: u16,
    /// Maximum visual height of the stream described by this sample entry.
    #[wire(unit = "px")]
    pub height: u16,
    /// Horizontal display resolution as a 16.16 fixed-point value in pixels per inch (typically `0x00480000` for 72 dpi).
    #[wire(hex)]
    pub horiz_resolution: u32,
    /// Vertical display resolution as a 16.16 fixed-point value in pixels per inch (typically `0x00480000` for 72 dpi).
    #[wire(hex)]
    pub vert_resolution: u32,
    /// Compressed frame count per sample. One unless the media format specifies otherwise.
    #[wire(constraint = "12.1.3.1")]
    pub frame_count: u16,
    /// Length-prefixed UTF-8 compressor name and padding, occupying 32 bytes in total.
    pub compressor_name: [u8; 32],
    /// Pixel colour depth code (`0x0018` indicates colour images with no alpha channel).
    pub depth: u16,
}

impl VisualSampleEntryHeader {
    pub fn new(width: u16, height: u16) -> Self {
        Self {
            data_reference_index: 1,
            width,
            height,
            horiz_resolution: 0x0048_0000, // 72 dpi
            vert_resolution: 0x0048_0000,  // 72 dpi
            frame_count: 1,
            compressor_name: [0u8; 32],
            depth: 0x0018,
        }
    }

    fn read_visual(
        c: &mut impl ByteCursor,
        mut qt: Option<&mut QuickTimeImageDescription>,
    ) -> Mp4FormatResult<Self> {
        let f = &Self::F;
        c.advance(f.reserved_6, 6)?;
        let data_reference_index = c.u16_be(f.data_reference_index)?;
        if let Some(q) = &mut qt {
            q.read_prefix(c)?;
        } else {
            c.advance(f.pre_defined_2, 2)?;
            c.advance(f.reserved_2, 2)?;
            c.advance(f.pre_defined_12, 12)?;
        }
        let width = c.u16_be(f.width)?;
        let height = c.u16_be(f.height)?;
        let horiz_resolution = c.u32_be(f.horiz_resolution)?;
        let vert_resolution = c.u32_be(f.vert_resolution)?;
        if let Some(q) = &mut qt {
            q.data_size = c.u32_be(QuickTimeImageDescription::F.data_size)?;
        } else {
            c.advance(f.reserved_4, 4)?;
        }
        let frame_count = c.u16_be(f.frame_count)?;
        let compressor_name = c.array::<32>(f.compressor_name)?;
        let depth = c.u16_be(f.depth)?;
        if let Some(q) = qt {
            q.color_table_id = c.i16_be(QuickTimeImageDescription::F.color_table_id)?;
        } else {
            c.advance(f.pre_defined_trailing, 2)?;
        }

        Ok(Self {
            data_reference_index,
            width,
            height,
            horiz_resolution,
            vert_resolution,
            frame_count,
            compressor_name,
            depth,
        })
    }

    fn write_visual(&self, writer: &mut ByteWriter<'_>, qt: Option<&QuickTimeImageDescription>) {
        writer.write_slice(&[0u8; 6]);
        writer.write_u16_be(self.data_reference_index);
        if let Some(q) = qt {
            q.write_prefix(writer);
        } else {
            writer.write_slice(&[0; 16]);
        }
        writer.write_u16_be(self.width);
        writer.write_u16_be(self.height);
        writer.write_u32_be(self.horiz_resolution);
        writer.write_u32_be(self.vert_resolution);
        writer.write_u32_be(qt.map_or(0, |q| q.data_size));
        writer.write_u16_be(self.frame_count);
        writer.write_slice(&self.compressor_name);
        writer.write_u16_be(self.depth);
        writer.write_i16_be(qt.map_or(-1, |q| q.color_table_id));
    }
}

impl WireInspect for VisualSampleEntryHeader {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        Self::read_visual(c, None)
    }
}

impl WireDecode for VisualSampleEntryHeader {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for VisualSampleEntryHeader {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.write_visual(writer, None);
        Ok(())
    }
}

/// FLACSpecificBox. The container delegates the native metadata
/// sequence (without a stream marker) to the codec.
#[derive(Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "dfLa", spec = media_standards::FLAC_ISOBMFF, syntax = "3.3.2")]
pub struct FlacSpecificBox {
    /// Version zero with all flags cleared.
    full_header: FullBoxHeader,
    /// Contiguous FLAC metadata blocks, starting with the STREAMINFO block header.
    codec_config: Bytes,
}

impl std::fmt::Debug for FlacSpecificBox {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FlacSpecificBox")
            .field("metadata_bytes", &self.codec_config.len())
            .finish()
    }
}

impl FlacSpecificBox {
    /// Wrap a nonempty metadata sequence. Only the codec interprets its blocks.
    pub fn try_new(metadata: Bytes) -> Mp4FormatResult<Self> {
        if metadata.is_empty() {
            return Err(Mp4FormatError::InvalidField {
                box_type: FourCC::DFLA,
                field: "codec_config",
                reason: "missing FLAC metadata".into(),
            });
        }
        Ok(Self {
            full_header: FullBoxHeader::default(),
            codec_config: metadata,
        })
    }

    pub fn metadata(&self) -> &Bytes {
        &self.codec_config
    }
}

impl WireInspect for FlacSpecificBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Mp4FormatResult<Self> {
        c.scope(Self::F.full_header, |c| {
            FullBoxHeader::decode_v0_zero_flags(c, FourCC::DFLA)
        })?;
        let metadata = c.bytes(Self::F.codec_config, c.remaining())?;
        Self::try_new(metadata).map_err(|e| c.field_error(Self::F.codec_config, e))
    }
}

impl WireDecode for FlacSpecificBox {
    type Error = Mp4FormatError;

    fn decode<B: Buf + Clone>(c: &mut ByteReader<B>) -> Mp4FormatResult<Self> {
        Self::decode_wire(c)
    }
}

impl WireEncode for FlacSpecificBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Mp4FormatResult<()> {
        writer.transaction(|writer| {
            self.full_header.encode_v0(writer, FourCC::DFLA)?;
            writer.write_slice(&self.codec_config);
            Ok(())
        })
    }
}

/// Actual sampling frequency for an ISO audio sample entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "srat", spec = media_standards::ISO_14496_12_2026, syntax = "12.2.3.2")]
struct SamplingRateBox {
    /// Version 0 and flags of the sampling rate box.
    full_header: FullBoxHeader,
    /// Actual sampling frequency, separate from the 16.16 compatibility field.
    #[wire(unit = "Hz", semantics = "12.2.3.3")]
    sampling_rate: u32,
}

impl SamplingRateBox {
    fn check_rate(base_fixed: u32, rate: u32) -> Mp4FormatResult<u32> {
        let actual = u64::from(rate) << 16;
        let base = u64::from(base_fixed);
        if actual == 0 || base == 0 || !(actual.is_multiple_of(base) || base.is_multiple_of(actual))
        {
            return Err(Mp4FormatError::InvalidField {
                box_type: FourCC::SRAT,
                field: "sampling_rate",
                reason: format!(
                    "expected a positive integer ratio between {rate} Hz and 16.16 rate {base_fixed:#010x}"
                ),
            });
        }
        Ok(rate)
    }
}

impl WireInspectWith<u32> for SamplingRateBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(c: &mut C, base_fixed: u32) -> Mp4FormatResult<Self> {
        let full_header = c.scope(Self::F.full_header, |c| {
            FullBoxHeader::decode_v0(c, FourCC::SRAT)
        })?;
        let sampling_rate = c.try_map_u32_be(Self::F.sampling_rate, |rate| {
            Self::check_rate(base_fixed, rate)
        })?;
        Ok(Self {
            full_header,
            sampling_rate,
        })
    }
}

impl WireEncode for SamplingRateBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Mp4FormatResult<()> {
        self.full_header.encode_v0(writer, FourCC::SRAT)?;
        writer.write_u32_be(self.sampling_rate);
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct QuickTimeSound {
    revision: u16,
    vendor: u32,
    compression_id: u16,
    packet_size: u16,
    extension: QuickTimeExtension,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum QuickTimeExtension {
    V1([u8; 16]),
    V2 {
        base_channels: u16,
        rate_bits: u64,
        suffix: [u8; 20],
        extra: Bytes,
    },
}

/// `AudioSampleEntry` header with QuickTime v1/v2 extensions.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_14496_12_2026, syntax = "12.2.3.2", semantics = "12.2.3.3", constraint = "12.2.3.1")]
#[wire(name = "audio_sample_entry_header",
    reference(spec = media_standards::QT_SOUND_V1, role = informative),
    reference(spec = media_standards::QT_SOUND_V2, role = informative)
)]
#[wire_transient(
    reserved_6,
    direct_only,
    syntax = "8.5.2.2",
    doc = "Six reserved bytes of the base `SampleEntry` header, normally zero."
)]
#[wire_transient(
    revision,
    reference(spec = media_standards::QT_SOUND_V1, role = syntax),
    doc = "Two-byte QuickTime revision level field (reserved as zero in ISO BMFF)."
)]
#[wire_transient(
    vendor,
    reference(spec = media_standards::QT_SOUND_V1, role = syntax),
    doc = "Four-byte QuickTime vendor identifier (reserved as zero in ISO BMFF)."
)]
#[wire_transient(
    pre_defined,
    reference(spec = media_standards::QT_SOUND_V1, role = syntax),
    doc = "Two predefined bytes following `sample_size` (QuickTime compression ID, normally zero)."
)]
#[wire_transient(
    reserved_2,
    reference(spec = media_standards::QT_SOUND_V1, role = syntax),
    doc = "Two reserved bytes preceding `sample_rate_fixed` (QuickTime packet size, normally zero)."
)]
#[wire_transient(
    qt_v1_ext,
    direct_only,
    reference(spec = media_standards::QT_SOUND_V1, role = syntax),
    doc = "QuickTime version 1 adds four 32-bit counts for samples per packet, bytes per packet, bytes per frame and bytes per sample."
)]
#[wire_transient(
    qt_v2_struct_size,
    direct_only,
    reference(spec = media_standards::QT_SOUND_V2, role = syntax),
    doc = "Offset from the start of the QuickTime v2 sound description to its extension atoms, including the sample entry box header."
)]
#[wire_transient(
    qt_v2_extra,
    direct_only,
    reference(spec = media_standards::QT_SOUND_V2, role = syntax),
    doc = "Additional bytes of the v2 sound description structure before the extension atoms at sizeOfStructOnly."
)]
#[wire_transient(
    qt_v2_sample_rate,
    direct_only,
    reference(spec = media_standards::QT_SOUND_V2, role = syntax),
    doc = "IEEE 754 64-bit floating-point audio sample rate in Hz that overrides `sample_rate_fixed` when finite and positive, present only when `version` is 2."
)]
#[wire_transient(
    qt_v2_channels,
    direct_only,
    reference(spec = media_standards::QT_SOUND_V2, role = syntax),
    doc = "Number of audio channels in the QuickTime version 2 description."
)]
#[wire_transient(
    qt_v2_ext,
    direct_only,
    reference(spec = media_standards::QT_SOUND_V2, role = syntax),
    doc = "Remaining 20 bytes of the QuickTime Sound Sample Description v2 extension before child boxes, present only when `version` is 2."
)]
#[wire_computed(
    computed_sample_rate_hz,
    unit = "Hz",
    local,
    doc = "Integer Hz derived from the audio header before any SamplingRateBox override."
)]
pub struct AudioSampleEntryHeader {
    /// One-based index into the data reference box for this track.
    #[wire(direct_only, syntax = "8.5.2.2", semantics = "8.5.2.3", reference(spec = media_standards::ISO_14496_12_2026, role = informative, clause = "8.7.2"))]
    pub data_reference_index: u16,
    /// ISO AudioSampleEntry reserves this word as zero. AudioSampleEntryV1 sets it to one within stsd version one.
    #[wire(reference(spec = media_standards::QT_SOUND_V1, role = syntax),
           reference(spec = media_standards::QT_SOUND_V2, role = syntax))]
    pub version: u16,
    /// Output channel count. Zero means unknown or inapplicable, one means mono and two means stereo.
    pub channel_count: u16,
    /// Sample bit depth declared in the audio sample entry header (typically 16).
    #[wire(unit = "bits")]
    pub sample_size: u16,
    /// Effective integer sample rate in Hz, including any SamplingRateBox override.
    #[wire(skip)]
    pub sample_rate_hz: u32,
    /// Unsigned 16.16 sample rate. With srat it represents an integer multiple or division of the actual frequency.
    #[wire(hex, constraint = "12.2.3.1")]
    sample_rate_fixed: u32,
    #[wire(skip)]
    has_srat: bool,
    #[wire(skip)]
    quicktime: Option<Box<QuickTimeSound>>,
}

impl AudioSampleEntryHeader {
    pub fn new(channel_count: u16, sample_rate_hz: u32) -> Self {
        let high_rate = sample_rate_hz > u32::from(u16::MAX);
        Self {
            data_reference_index: 1,
            version: u16::from(high_rate),
            channel_count,
            sample_size: 16,
            sample_rate_hz,
            sample_rate_fixed: if high_rate {
                1 << 16
            } else {
                sample_rate_hz << 16
            },
            has_srat: high_rate,
            quicktime: None,
        }
    }

    /// Construct an ISO version-zero entry with the exact rate also carried by
    /// the codec configuration. The compatible 16.16 field uses the smallest
    /// power-of-two divisor that fits, including fractional Hz when needed.
    pub fn with_sampling_rate_box(
        channel_count: u16,
        sampling_rate_hz: u32,
    ) -> Mp4FormatResult<Self> {
        let sample_rate_fixed = Self::compatible_rate_fixed(sampling_rate_hz);
        SamplingRateBox::check_rate(sample_rate_fixed, sampling_rate_hz)?;
        Ok(Self {
            version: 0,
            sample_rate_fixed,
            has_srat: true,
            ..Self::new(channel_count, sampling_rate_hz)
        })
    }

    /// Greatest regular power-of-two division representable as unsigned 16.16.
    /// The codec or an srat box still supplies the exact native frequency.
    pub fn compatible_rate_fixed(sampling_rate_hz: u32) -> u32 {
        let mut fixed = u64::from(sampling_rate_hz) << 16;
        while fixed > u64::from(u32::MAX) {
            fixed >>= 1;
        }
        fixed as u32
    }

    /// Raw unsigned 16.16 header value, before an srat or QuickTime v2 override.
    pub fn sample_rate_fixed(&self) -> u32 {
        self.sample_rate_fixed
    }

    /// The effective rate is explicitly signalled in an ISO SamplingRateBox,
    /// independent of the compatibility value in the 16.16 field.
    pub const fn has_sampling_rate_box(&self) -> bool {
        self.has_srat
    }

    pub fn is_iso_v1(&self) -> bool {
        self.version == 1 && self.quicktime.is_none()
    }

    /// Skip the legacy placeholder count on version zero and QuickTime v1.
    pub fn explicit_channel_count(&self) -> Option<u16> {
        ((self.is_iso_v1() || self.version == 2) && self.channel_count > 0)
            .then_some(self.channel_count)
    }

    /// The explicit rate overrides the compatibility field. QuickTime v2
    /// stores a double, so keep fractional Hz for exact codec comparisons.
    pub fn explicit_sample_rate_hz(&self) -> Option<f64> {
        if self.has_srat {
            return Some(f64::from(self.sample_rate_hz));
        }
        match &self.quicktime.as_deref()?.extension {
            QuickTimeExtension::V2 { rate_bits, .. } => Some(self.v2_rate(*rate_bits)),
            QuickTimeExtension::V1(_) => None,
        }
    }

    fn v2_rate(&self, rate_bits: u64) -> f64 {
        let raw = f64::from_bits(rate_bits);
        if raw.round() as u32 == self.sample_rate_hz {
            raw
        } else {
            f64::from(self.sample_rate_hz)
        }
    }

    fn read_srat<C: ByteCursor>(&mut self, c: &mut C) -> Mp4FormatResult<()> {
        if self.quicktime.is_some() || self.has_srat {
            return Err(Mp4FormatError::InvalidField {
                box_type: FourCC::SRAT,
                field: "sampling_rate",
                reason: "srat may occur once in an ISO audio sample entry".to_owned(),
            });
        }
        let srat = c.scope(SampleEntry::F.srat, |c| {
            SamplingRateBox::decode_wire_with(c, self.sample_rate_fixed)
        })?;
        finish_exact_sub(c)?;
        self.has_srat = true;
        self.sample_rate_hz = srat.sampling_rate;
        Ok(())
    }

    fn encode_srat(&self, writer: &mut ByteWriter<'_>) -> Mp4FormatResult<()> {
        if self.has_srat {
            let srat = SamplingRateBox {
                full_header: FullBoxHeader::default(),
                sampling_rate: self.sample_rate_hz,
            };
            writer.write_slice(&encode_box(FourCC::SRAT, &srat)?);
        }
        Ok(())
    }

    // Codec-specific boxes precede these extensions for legacy decoders.
    fn encode_extensions(
        &self,
        writer: &mut ByteWriter<'_>,
        btrt: &Option<BitRateBox>,
        chnl: &Option<ChannelLayoutBox>,
    ) -> Mp4FormatResult<()> {
        if let Some(b) = btrt {
            writer.write_slice(&encode_box(FourCC::BTRT, b)?);
        }
        if self.is_iso_v1() {
            self.encode_srat(writer)?;
        }
        if let Some(ch) = chnl {
            ch.validate_channel_count(self.channel_count)?;
            writer.write_slice(&encode_box(FourCC::CHNL, ch)?);
        }
        if !self.is_iso_v1() {
            self.encode_srat(writer)?;
        }
        Ok(())
    }
}

impl WireInspect for AudioSampleEntryHeader {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Mp4FormatResult<Self> {
        Self::decode_wire_with(c, 0)
    }
}

impl WireInspectWith<u8> for AudioSampleEntryHeader {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(c: &mut C, stsd_version: u8) -> Mp4FormatResult<Self> {
        Self::decode_header(c, stsd_version, 8)
    }
}

impl AudioSampleEntryHeader {
    const QT_V2_PAYLOAD_SIZE: u32 = 64;

    fn decode_header<C: ByteCursor>(
        c: &mut C,
        stsd_version: u8,
        entry_header_size: u64,
    ) -> Mp4FormatResult<Self> {
        let f = &Self::F;
        c.advance(f.reserved_6, 6)?;
        let data_reference_index = c.u16_be(f.data_reference_index)?;
        let version = c.try_map_u16_be(f.version, |version| match (stsd_version, version) {
            (0, 0..=2) | (1, 0..=1) => Ok(version),
            _ => Err(Mp4FormatError::InvalidField {
                box_type: FourCC::STSD,
                field: "audio_sample_entry.version",
                reason: format!("audio entry version {version} within stsd version {stsd_version}"),
            }),
        })?;
        let revision = c.u16_be(f.revision)?;
        let vendor = c.u32_be(f.vendor)?;
        let mut channel_count = c.u16_be(f.channel_count)?;
        let sample_size = c.u16_be(f.sample_size)?;
        let compression_id = c.u16_be(f.pre_defined)?;
        let packet_size = c.u16_be(f.reserved_2)?;
        let sample_rate_fixed = c.u32_be(f.sample_rate_fixed)?;
        let mut sample_rate_hz = sample_rate_fixed >> 16;

        let extension = match (stsd_version, version) {
            (_, 0) | (1, 1) => None,
            (0, 1) => Some(QuickTimeExtension::V1(c.array(f.qt_v1_ext)?)),
            (0, 2) => {
                let fixed = u64::from(Self::QT_V2_PAYLOAD_SIZE) + entry_header_size;
                // 28 bytes precede this field in the 64-byte v2 payload.
                let available = c.remaining().saturating_sub(36);
                let extra_len = c.try_map_u32_be(f.qt_v2_struct_size, |size| {
                    u64::from(size)
                        .checked_sub(fixed)
                        .filter(|&extra| extra <= available as u64)
                        .ok_or_else(|| Mp4FormatError::InvalidField {
                            box_type: FourCC::MP4A,
                            field: "qt_v2_struct_size",
                            reason: format!(
                                "extension offset {size} outside {fixed}..={}",
                                fixed + available as u64
                            ),
                        })
                })?;
                let rate = c.f64_be(f.qt_v2_sample_rate)?;
                if !rate.is_finite() || !(1.0..=f64::from(u32::MAX)).contains(&rate) {
                    return Err(Mp4FormatError::InvalidField {
                        box_type: FourCC::MP4A,
                        field: "qt_v2_sample_rate",
                        reason: format!("sample rate {rate} Hz is out of range"),
                    });
                }
                let base_channels = channel_count;
                channel_count = c.try_map_u32_be(f.qt_v2_channels, |v| {
                    u16::try_from(v).ok().filter(|&n| n != 0).ok_or_else(|| {
                        Mp4FormatError::InvalidField {
                            box_type: FourCC::MP4A,
                            field: "qt_v2_channels",
                            reason: format!("channel count {v} is out of range"),
                        }
                    })
                })?;
                sample_rate_hz = rate.round() as u32;
                Some(QuickTimeExtension::V2 {
                    base_channels,
                    rate_bits: rate.to_bits(),
                    suffix: c.array(f.qt_v2_ext)?,
                    extra: if extra_len == 0 {
                        Bytes::new()
                    } else {
                        c.bytes(f.qt_v2_extra, extra_len as usize)?
                    },
                })
            }
            _ => unreachable!("audio description version checked at the field"),
        };
        c.computed(f.computed_sample_rate_hz, || {
            (SyntaxValue::UInt(u64::from(sample_rate_hz)), None)
        });
        let quicktime = extension.map(|extension| {
            Box::new(QuickTimeSound {
                revision,
                vendor,
                compression_id,
                packet_size,
                extension,
            })
        });
        Ok(Self {
            data_reference_index,
            version,
            channel_count,
            sample_size,
            sample_rate_hz,
            sample_rate_fixed,
            has_srat: false,
            quicktime,
        })
    }
}

impl WireDecode for AudioSampleEntryHeader {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireDecodeWith<u8> for AudioSampleEntryHeader {
    type Error = Mp4FormatError;

    fn decode_with<B: Buf + Clone>(
        reader: &mut ByteReader<B>,
        stsd_version: u8,
    ) -> Mp4FormatResult<Self> {
        Self::decode_wire_with(reader, stsd_version)
    }
}

impl WireEncode for AudioSampleEntryHeader {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Mp4FormatResult<()> {
        let qt = self.quicktime.as_deref();
        let extension = qt.map(|q| &q.extension);
        let (channels, rate) = match (self.version, extension, self.has_srat) {
            (0 | 1, None, false) | (1, Some(QuickTimeExtension::V1(_)), false)
                if self.sample_rate_hz <= u32::from(u16::MAX) =>
            {
                let fixed = if self.sample_rate_hz == self.sample_rate_fixed >> 16 {
                    self.sample_rate_fixed
                } else {
                    self.sample_rate_hz << 16
                };
                (self.channel_count, fixed)
            }
            (0 | 1, None, true) => {
                SamplingRateBox::check_rate(self.sample_rate_fixed, self.sample_rate_hz)?;
                (self.channel_count, self.sample_rate_fixed)
            }
            (2, Some(QuickTimeExtension::V2 { base_channels, .. }), false)
                if self.sample_rate_hz > 0 && self.channel_count > 0 =>
            {
                (*base_channels, self.sample_rate_fixed)
            }
            _ => {
                return Err(Mp4FormatError::InvalidField {
                    box_type: FourCC::STSD,
                    field: "audio_sample_entry.version",
                    reason: format!(
                        "inconsistent audio entry version {} and rate {} Hz",
                        self.version, self.sample_rate_hz
                    ),
                });
            }
        };
        writer.write_slice(&[0u8; 6]);
        writer.write_u16_be(self.data_reference_index);
        writer.write_u16_be(self.version);
        writer.write_u16_be(qt.map_or(0, |q| q.revision));
        writer.write_u32_be(qt.map_or(0, |q| q.vendor));
        writer.write_u16_be(channels);
        writer.write_u16_be(self.sample_size);
        writer.write_u16_be(qt.map_or(0, |q| q.compression_id));
        writer.write_u16_be(qt.map_or(0, |q| q.packet_size));
        writer.write_u32_be(rate);
        match extension {
            None => {}
            Some(QuickTimeExtension::V1(words)) => writer.write_slice(words),
            Some(QuickTimeExtension::V2 {
                rate_bits,
                suffix,
                extra,
                ..
            }) => {
                // encode_entry_box emits a compact header.
                writer.write_u32_be(8 + Self::QT_V2_PAYLOAD_SIZE + extra.len() as u32);
                writer.write_f64_be(self.v2_rate(*rate_bits));
                writer.write_u32_be(u32::from(self.channel_count));
                writer.write_slice(suffix);
                writer.write_slice(extra);
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
pub enum AvcSampleEntryKind {
    Avc1,
    Avc3,
}

impl AvcSampleEntryKind {
    pub const fn fourcc(self) -> FourCC {
        match self {
            Self::Avc1 => FourCC::AVC1,
            Self::Avc3 => FourCC::AVC3,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, InspectLabel)]
pub enum HevcSampleEntryKind {
    Hvc1,
    Hev1,
}

impl HevcSampleEntryKind {
    pub const fn fourcc(self) -> FourCC {
        match self {
            Self::Hvc1 => FourCC::HVC1,
            Self::Hev1 => FourCC::HEV1,
        }
    }
}

/// Registered VVC visual sample entries. Neither code declares a NAL length width.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, InspectLabel)]
#[inspect(table = "mp4.vvc_sample_entry", spec = media_standards::MP4RA_CODECS_20261227)]
pub enum VvcSampleEntryKind {
    /// Parameter sets occur only in sample entries.
    #[inspect(value = 0x7676_6331, label = "vvc1")]
    Vvc1,
    /// Parameter sets can occur in sample entries or samples.
    #[inspect(value = 0x7676_6931, label = "vvi1")]
    Vvi1,
}

impl VvcSampleEntryKind {
    pub const fn from_fourcc(format: FourCC) -> Option<Self> {
        match format {
            FourCC::VVC1 => Some(Self::Vvc1),
            FourCC::VVI1 => Some(Self::Vvi1),
            _ => None,
        }
    }

    pub const fn fourcc(self) -> FourCC {
        match self {
            Self::Vvc1 => FourCC::VVC1,
            Self::Vvi1 => FourCC::VVI1,
        }
    }
}

/// Strongly-typed `stsd` sample entry, selected by its enclosing box type.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "sample_entry", spec = media_standards::ISO_14496_12_2026, syntax = "8.5.2.2", semantics = "8.5.2.3")]
#[wire_scope(
    visual,
    direct_only,
    syntax = "12.1.3.2",
    doc = "Common 78-byte visual sample entry header for video and `encv` entries."
)]
#[wire_transient(terminator, direct_only, spec = media_standards::QTFF, doc = "Optional four-byte zero terminating the QuickTime image description extensions.")]
#[wire_scope(
    audio,
    direct_only,
    syntax = "12.2.3.2",
    doc = "Audio sample entry header (including any QuickTime v1/v2 extension) for audio and `enca` entries."
)]
#[wire_scope(
    child_box,
    direct_only,
    semantics = "8.5.2.1",
    doc = "Child box container inside the sample entry, indexed from zero in wire order."
)]
#[wire_scope(
    srat,
    direct_only,
    syntax = "12.2.3.2",
    semantics = "12.2.3.3",
    constraint = "12.2.3.1",
    doc = "SamplingRateBox carries the actual sampling frequency in an ISO audio sample entry."
)]
#[wire_scope(
    box_header,
    direct_only,
    syntax = "4.2.2",
    doc = "Header of an individual child box inside the sample entry."
)]
#[wire_scope(
    box_payload,
    direct_only,
    syntax = "4.2.2",
    doc = "Payload of an individual child box bounded by its declared size."
)]
#[wire_scope(dfla, direct_only, spec = media_standards::FLAC_ISOBMFF, syntax = "3.3.2", constraint = "3.3.1", doc = "FLACSpecificBox carrying the native metadata sequence.")]
#[wire_scope(alac, direct_only, spec = media_standards::ALAC_COOKIE, doc="Apple Lossless specific information in the inner alac FullBox.")]
#[wire_scope(chan, direct_only, spec = media_standards::QTFF, doc="Optional Core Audio channel layout in the sound description.")]
#[wire_transient(
    codec_config,
    direct_only,
    semantics = "8.5.2.1",
    doc = "Raw codec-specific configuration box payload (`avcC`, `hvcC`, `av1C`, `vpcC`, `dOps`, 3-byte `dac3`, or variable-length `dec3`)."
)]
#[wire_opaque(
    vvcc,
    direct_only,
    spec = media_standards::MP4RA_SAMPLE_ENTRY_BOXES_20261227,
    reference(spec = media_standards::MP4RA_CODECS_20261227, role = informative),
    doc = "VVC configuration box payload in its entirety. No decoder record layout is inferred."
)]
#[cfg_attr(feature = "av2", wire_scope(
    pixi,
    direct_only,
    spec = media_standards::AV2_ISOBMFF_20261221,
    semantics = "3.2.3.2",
    doc = "Pixel information for the first embedded layer of the first extended layer."
))]
#[wire_scope(
    pasp,
    direct_only,
    syntax = "12.1.4.2",
    doc = "Optional `PixelAspectRatioBox` (`pasp`) child inside a visual sample entry."
)]
#[wire_scope(
    btrt,
    doc = "Optional `BitRateBox` (`btrt`) child inside a visual or audio sample entry."
)]
#[wire_scope(
    esds,
    direct_only,
    spec = media_standards::ISO_14496_14_2020,
    syntax = "6.7.2",
    doc = "Required `EsdsBox` (`esds`) child carrying MPEG-4 descriptors inside an `mp4a` entry."
)]
#[wire_scope(wave, direct_only, spec = media_standards::QTFF, doc = "QuickTime sound description extension carrying the original audio format and decoder configuration.")]
#[wire_scope(
    colr,
    direct_only,
    syntax = "12.1.5.2",
    doc = "Optional `ColourInformationBox` (`colr`) child inside a visual sample entry."
)]
#[wire_scope(
    clap,
    direct_only,
    syntax = "12.1.4.2",
    doc = "Optional `CleanApertureBox` (`clap`) child inside a visual sample entry."
)]
#[wire_scope(
    clli,
    direct_only,
    syntax = "12.1.6.2",
    doc = "Optional `ContentLightLevelBox` (`clli`) child inside a visual sample entry."
)]
#[wire_scope(
    mdcv,
    direct_only,
    syntax = "12.1.7.2",
    doc = "Optional `MasteringDisplayColourVolumeBox` (`mdcv`) child inside a visual sample entry."
)]
#[wire_scope(
    fiel,
    direct_only,
    reference(spec = media_standards::QUICKTIME, role = syntax),
    doc = "Optional `FieldHandlingBox` (`fiel`) child inside a visual sample entry."
)]
#[wire_scope(
    chnl,
    direct_only,
    syntax = "12.2.4.2",
    doc = "Optional `ChannelLayoutBox` (`chnl`) child inside an audio sample entry."
)]
#[wire_scope(
    sinf,
    direct_only,
    syntax = "13.4.2.2",
    constraint = "13.4.2.1",
    doc = "Required `ProtectionSchemeInfoBox` (`sinf`) child inside an encrypted (`encv` or `enca`) sample entry."
)]
#[wire_transient(
    enc_child,
    direct_only,
    syntax = "13.4.1",
    doc = "Raw payload of an additional child box preserved verbatim inside an encrypted (`encv` or `enca`) sample entry."
)]
#[wire_transient(
    unknown_box,
    local,
    doc = "Skipped payload of an unrecognized or duplicate child box inside a sample entry."
)]
#[wire_transient(
    reserved_6,
    direct_only,
    syntax = "8.5.2.2",
    doc = "Six reserved bytes of the base `SampleEntry` header in an opaque unrecognized entry when at least 8 bytes are available."
)]
#[wire_transient(
    data_reference_index,
    doc = "One-based index into the track's data reference box for an opaque unrecognized entry when at least 8 bytes are available."
)]
#[wire_transient(
    unknown_payload,
    direct_only,
    semantics = "8.5.2.1",
    doc = "Remaining unparsed bytes of an unrecognized sample entry after its base header, or full payload if shorter than 8 bytes."
)]
#[wire_transient(
    vttc_config,
    local,
    doc = "UTF-8 WebVTT file header configuration payload inside the `vttC` child box of a `wvtt` sample entry."
)]
#[wire_transient(
    stpp_namespace,
    direct_only,
    syntax = "12.6.3.2",
    doc = "Null-terminated XML namespace URI inside an `stpp` subtitle sample entry."
)]
#[wire_transient(
    stpp_schema_location,
    direct_only,
    syntax = "12.6.3.2",
    doc = "Optional null-terminated XML schema location string inside an `stpp` subtitle sample entry."
)]
#[wire_transient(
    stpp_auxiliary_mime_types,
    direct_only,
    syntax = "12.6.3.2",
    doc = "Optional null-terminated list of auxiliary MIME types inside an `stpp` subtitle sample entry."
)]
pub enum SampleEntry {
    ProRes {
        kind: ProResSampleEntryKind,
        visual: VisualSampleEntryHeader,
        quicktime: QuickTimeImageDescription,
        pasp: Option<PixelAspectRatioBox>,
        btrt: Option<BitRateBox>,
        visual_ext: VisualSampleExtensions,
    },
    Avc {
        kind: AvcSampleEntryKind,
        visual: VisualSampleEntryHeader,
        avcc: Bytes,
        pasp: Option<PixelAspectRatioBox>,
        btrt: Option<BitRateBox>,
        visual_ext: VisualSampleExtensions,
    },
    Hevc {
        kind: HevcSampleEntryKind,
        visual: VisualSampleEntryHeader,
        hvcc: Bytes,
        pasp: Option<PixelAspectRatioBox>,
        btrt: Option<BitRateBox>,
        visual_ext: VisualSampleExtensions,
    },
    Vvc {
        kind: VvcSampleEntryKind,
        visual: VisualSampleEntryHeader,
        /// All bytes following the `vvcC` box header, including any FullBox fields.
        vvcc: Bytes,
        pasp: Option<PixelAspectRatioBox>,
        btrt: Option<BitRateBox>,
        visual_ext: VisualSampleExtensions,
    },
    Av1 {
        visual: VisualSampleEntryHeader,
        av1c: Bytes,
        pasp: Option<PixelAspectRatioBox>,
        btrt: Option<BitRateBox>,
        visual_ext: VisualSampleExtensions,
    },
    #[cfg(feature = "av2")]
    Av2 {
        visual: VisualSampleEntryHeader,
        /// Determines both the sample entry and its required direct child.
        config: Av2CodecConfiguration,
        pixi: Option<Av2PixelInformationBox>,
        /// Additional colour descriptions (e.g. ICC). The nclx description,
        /// when present, always occupies visual_ext.colr.
        additional_colr: Vec<ColourInformationBox>,
        pasp: Option<PixelAspectRatioBox>,
        btrt: Option<BitRateBox>,
        visual_ext: VisualSampleExtensions,
    },
    Vp8 {
        visual: VisualSampleEntryHeader,
        vpcc: Bytes,
        pasp: Option<PixelAspectRatioBox>,
        btrt: Option<BitRateBox>,
        visual_ext: VisualSampleExtensions,
    },
    Vp9 {
        visual: VisualSampleEntryHeader,
        vpcc: Bytes,
        pasp: Option<PixelAspectRatioBox>,
        btrt: Option<BitRateBox>,
        visual_ext: VisualSampleExtensions,
    },
    Mp4a {
        audio: AudioSampleEntryHeader,
        esds: EsdsBox,
        btrt: Option<BitRateBox>,
        chnl: Option<ChannelLayoutBox>,
    },
    Opus {
        audio: AudioSampleEntryHeader,
        dops: Bytes,
        btrt: Option<BitRateBox>,
        chnl: Option<ChannelLayoutBox>,
    },
    Flac {
        audio: AudioSampleEntryHeader,
        dfla: FlacSpecificBox,
        btrt: Option<BitRateBox>,
        chnl: Option<ChannelLayoutBox>,
    },
    Alac {
        audio: AudioSampleEntryHeader,
        alac: AlacSpecificBox,
        chan: Option<QuickTimeChannelLayout>,
        btrt: Option<BitRateBox>,
        chnl: Option<ChannelLayoutBox>,
    },
    Eac3 {
        audio: AudioSampleEntryHeader,
        /// Bounded, variable-length EC3SpecificBox payload (Annex F.6).
        dec3: Bytes,
        btrt: Option<BitRateBox>,
        chnl: Option<ChannelLayoutBox>,
    },
    Ac3 {
        audio: AudioSampleEntryHeader,
        /// Original 24-bit AC3SpecificBox payload (ETSI TS 102 366, F.4).
        /// Fields define the AC-3 sample rate, bit stream mode, channel layout and bitrate.
        dac3: Bytes,
        btrt: Option<BitRateBox>,
        chnl: Option<ChannelLayoutBox>,
    },
    Encrypted {
        format: FourCC,
        visual: Option<VisualSampleEntryHeader>,
        audio: Option<AudioSampleEntryHeader>,
        sinf: ProtectionSchemeInfoBox,
        children: Vec<RawBox>,
    },
    Wvtt {
        data_reference_index: u16,
        config: String,
        btrt: Option<BitRateBox>,
    },
    Stpp {
        data_reference_index: u16,
        namespace: String,
        schema_location: String,
        auxiliary_mime_types: String,
        btrt: Option<BitRateBox>,
    },
    Unknown {
        format: FourCC,
        data_reference_index: u16,
        payload: Bytes,
    },
}

impl WireInspectWith<(FourCC, u8)> for SampleEntry {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        c: &mut C,
        (format, stsd_version): (FourCC, u8),
    ) -> Result<Self, Self::Error> {
        Self::decode_payload(c, format, stsd_version, 8)
    }
}

impl SampleEntry {
    fn decode_payload<C: ByteCursor>(
        c: &mut C,
        format: FourCC,
        stsd_version: u8,
        entry_header_size: u64,
    ) -> Mp4FormatResult<Self> {
        let entry = Self::read_fields(c, format, stsd_version, entry_header_size)?;
        entry.validate_sampling_rate()?;
        Ok(entry)
    }

    fn read_fields<C: ByteCursor>(
        c: &mut C,
        format: FourCC,
        stsd_version: u8,
        entry_header_size: u64,
    ) -> Mp4FormatResult<Self> {
        let f = &Self::F;
        if let Some(kind) = ProResSampleEntryKind::from_fourcc(format) {
            let mut quicktime = QuickTimeImageDescription::default();
            let visual = c.scope(f.visual, |c| {
                VisualSampleEntryHeader::read_visual(c, Some(&mut quicktime))
            })?;
            let mut children = VisualChildren::default();
            children.read(c, format, VisualEntry::QuickTime(&mut quicktime))?;
            return Ok(Self::ProRes {
                kind,
                visual,
                quicktime,
                pasp: children.pasp,
                btrt: children.btrt,
                visual_ext: children.visual_ext,
            });
        }
        if format == FourCC::AVC1 || format == FourCC::AVC3 {
            let visual = c.scope(f.visual, VisualSampleEntryHeader::decode_wire)?;
            let (avcc, pasp, btrt, visual_ext) = extract_visual_children(c, format, FourCC::AVCC)?;
            return Ok(Self::Avc {
                kind: if format == FourCC::AVC1 {
                    AvcSampleEntryKind::Avc1
                } else {
                    AvcSampleEntryKind::Avc3
                },
                visual,
                avcc,
                pasp,
                btrt,
                visual_ext,
            });
        }
        if format == FourCC::HVC1 || format == FourCC::HEV1 {
            let visual = c.scope(f.visual, VisualSampleEntryHeader::decode_wire)?;
            let (hvcc, pasp, btrt, visual_ext) = extract_visual_children(c, format, FourCC::HVCC)?;
            return Ok(Self::Hevc {
                kind: if format == FourCC::HVC1 {
                    HevcSampleEntryKind::Hvc1
                } else {
                    HevcSampleEntryKind::Hev1
                },
                visual,
                hvcc,
                pasp,
                btrt,
                visual_ext,
            });
        }
        if let Some(kind) = VvcSampleEntryKind::from_fourcc(format) {
            let visual = c.scope(f.visual, VisualSampleEntryHeader::decode_wire)?;
            let (vvcc, pasp, btrt, visual_ext) = extract_visual_children(c, format, FourCC::VVCC)?;
            return Ok(Self::Vvc {
                kind,
                visual,
                vvcc,
                pasp,
                btrt,
                visual_ext,
            });
        }
        #[cfg(feature = "av2")]
        if let Some(kind) = Av2SampleEntryKind::from_fourcc(format) {
            let visual = c.scope(f.visual, VisualSampleEntryHeader::decode_wire)?;
            let mut children = VisualChildren::default();
            children.read(c, format, VisualEntry::Av2(kind))?;
            let config = children.av2.ok_or(Mp4FormatError::MissingRequiredBox {
                parent: format,
                child: kind.config_fourcc(),
            })?;
            config.check_pixi(children.pixi.as_ref(), &children.visual_ext)?;
            return Ok(Self::Av2 {
                visual,
                config,
                pixi: children.pixi,
                additional_colr: children.additional_colr,
                pasp: children.pasp,
                btrt: children.btrt,
                visual_ext: children.visual_ext,
            });
        }
        if format == FourCC::AV01 {
            let visual = c.scope(f.visual, VisualSampleEntryHeader::decode_wire)?;
            let (av1c, pasp, btrt, visual_ext) = extract_visual_children(c, format, FourCC::AV1C)?;
            return Ok(Self::Av1 {
                visual,
                av1c,
                pasp,
                btrt,
                visual_ext,
            });
        }
        if format == FourCC::VP08 || format == FourCC::VP09 {
            let visual = c.scope(f.visual, VisualSampleEntryHeader::decode_wire)?;
            let (vpcc, pasp, btrt, visual_ext) = extract_visual_children(c, format, FourCC::VPCC)?;
            return Ok(if format == FourCC::VP08 {
                Self::Vp8 {
                    visual,
                    vpcc,
                    pasp,
                    btrt,
                    visual_ext,
                }
            } else {
                Self::Vp9 {
                    visual,
                    vpcc,
                    pasp,
                    btrt,
                    visual_ext,
                }
            });
        }
        if format == FourCC::MP4A {
            let mut audio = c.scope(f.audio, |c| {
                AudioSampleEntryHeader::decode_header(c, stsd_version, entry_header_size)
            })?;
            let mut esds = None;
            let mut btrt = None;
            let mut chnl = None;
            decode_child_boxes(c, f.child_box, f.box_header, f.box_payload, |hdr, sub| {
                if hdr.box_type == FourCC::ESDS || hdr.box_type == FourCC::WAVE {
                    if esds.is_some() {
                        return Err(Mp4FormatError::InvalidField {
                            box_type: format,
                            field: "esds",
                            reason: "duplicate audio configuration".into(),
                        });
                    }
                    let parsed = if hdr.box_type == FourCC::ESDS {
                        sub.scope(f.esds, EsdsBox::decode_wire)?
                    } else {
                        sub.scope(f.wave, wave::read_mp4a)?
                    };
                    finish_exact_sub(sub)?;
                    esds = Some(parsed);
                } else if hdr.box_type == FourCC::BTRT && btrt.is_none() {
                    let parsed = sub.scope(f.btrt, BitRateBox::decode_wire)?;
                    finish_exact_sub(sub)?;
                    btrt = Some(parsed);
                } else if hdr.box_type == FourCC::SRAT {
                    audio.read_srat(sub)?;
                } else if hdr.box_type == FourCC::CHNL && chnl.is_none() {
                    let parsed = sub.scope(f.chnl, |c| {
                        ChannelLayoutBox::decode_wire_with(c, audio.channel_count)
                    })?;
                    finish_exact_sub(sub)?;
                    chnl = Some(parsed);
                } else {
                    sub.advance(f.unknown_box, sub.remaining())?;
                }
                Ok(())
            })?;
            let esds = esds.ok_or(Mp4FormatError::MissingRequiredBox {
                parent: FourCC::MP4A,
                child: FourCC::ESDS,
            })?;
            return Ok(Self::Mp4a {
                audio,
                esds,
                btrt,
                chnl,
            });
        }
        if let Some(record_type) = audio_record_type(format) {
            enum Record {
                Flac(FlacSpecificBox),
                Alac(AlacSpecificBox),
                Opus(Bytes),
                Ac3(Bytes),
                Eac3(Bytes),
            }
            let mut audio = c.scope(f.audio, |c| {
                AudioSampleEntryHeader::decode_header(c, stsd_version, entry_header_size)
            })?;
            let mut record = None;
            let mut btrt = None;
            let mut chnl = None;
            // Direct children and wave share the same single layout slot.
            let chan = OnceCell::new();
            let mut seen_config = false;
            decode_list_at(
                c,
                (f.child_box, f.box_header, f.box_payload),
                0,
                None,
                |t| {
                    if format == FourCC::ALAC && t == FourCC::CHAN && chan.get().is_some() {
                        return Err(apple::duplicate_layout());
                    }
                    let carries_record =
                        t == record_type || (format == FourCC::ALAC && t == FourCC::WAVE);
                    if carries_record && std::mem::replace(&mut seen_config, true) {
                        return Err(Mp4FormatError::InvalidField {
                            box_type: format,
                            field: "codec_config",
                            reason: format!("duplicate {record_type} box"),
                        });
                    }
                    Ok(())
                },
                |hdr, sub, _| {
                    if format == FourCC::ALAC && hdr.box_type == FourCC::WAVE {
                        record = Some(Record::Alac(
                            sub.scope(f.wave, |c| wave::read_alac(c, &chan))?,
                        ));
                        finish_exact_sub(sub)?;
                    } else if format == FourCC::ALAC && hdr.box_type == FourCC::CHAN {
                        chan.set(sub.scope(f.chan, QuickTimeChannelLayout::decode_wire)?)
                            .map_err(|_| apple::duplicate_layout())?;
                        finish_exact_sub(sub)?;
                    } else if hdr.box_type == record_type {
                        record = Some(match record_type {
                            FourCC::ALAC => {
                                Record::Alac(sub.scope(f.alac, AlacSpecificBox::decode_wire)?)
                            }
                            FourCC::DFLA => {
                                Record::Flac(sub.scope(f.dfla, FlacSpecificBox::decode_wire)?)
                            }
                            FourCC::DAC3 => Record::Ac3(sub.bytes(f.codec_config, 3)?),
                            FourCC::DEC3 => {
                                Record::Eac3(sub.bytes(f.codec_config, sub.remaining())?)
                            }
                            FourCC::DOPS => {
                                Record::Opus(sub.bytes(f.codec_config, sub.remaining())?)
                            }
                            _ => {
                                return Err(Mp4FormatError::InvalidField {
                                    box_type: format,
                                    field: "codec_config",
                                    reason: format!(
                                        "unsupported audio configuration {record_type}"
                                    ),
                                });
                            }
                        });
                        finish_exact_sub(sub)?;
                    } else if hdr.box_type == FourCC::BTRT && btrt.is_none() {
                        let parsed = sub.scope(f.btrt, BitRateBox::decode_wire)?;
                        finish_exact_sub(sub)?;
                        btrt = Some(parsed);
                    } else if hdr.box_type == FourCC::SRAT {
                        audio.read_srat(sub)?;
                    } else if hdr.box_type == FourCC::CHNL && chnl.is_none() {
                        let parsed = sub.scope(f.chnl, |c| {
                            ChannelLayoutBox::decode_wire_with(c, audio.channel_count)
                        })?;
                        finish_exact_sub(sub)?;
                        chnl = Some(parsed);
                    } else {
                        sub.advance(f.unknown_box, sub.remaining())?;
                    }
                    Ok(())
                },
            )?;
            let record = record.ok_or(Mp4FormatError::MissingRequiredBox {
                parent: format,
                child: record_type,
            })?;
            return Ok(match record {
                Record::Alac(alac) => Self::Alac {
                    audio,
                    alac,
                    chan: chan.into_inner(),
                    btrt,
                    chnl,
                },
                Record::Flac(dfla) => Self::Flac {
                    audio,
                    dfla,
                    btrt,
                    chnl,
                },
                Record::Ac3(dac3) => Self::Ac3 {
                    audio,
                    dac3,
                    btrt,
                    chnl,
                },
                Record::Eac3(dec3) => Self::Eac3 {
                    audio,
                    dec3,
                    btrt,
                    chnl,
                },
                Record::Opus(dops) => Self::Opus {
                    audio,
                    dops,
                    btrt,
                    chnl,
                },
            });
        }
        if format == FourCC::ENCV || format == FourCC::ENCA {
            let (visual, mut audio) = if format == FourCC::ENCV {
                (
                    Some(c.scope(f.visual, VisualSampleEntryHeader::decode_wire)?),
                    None,
                )
            } else {
                (
                    None,
                    Some(c.scope(f.audio, |c| {
                        AudioSampleEntryHeader::decode_header(c, stsd_version, entry_header_size)
                    })?),
                )
            };
            let mut sinf = None;
            let mut children = Vec::new();
            decode_child_boxes(c, f.child_box, f.box_header, f.box_payload, |hdr, sub| {
                if hdr.box_type == FourCC::SINF && sinf.is_none() {
                    let parsed = sub.scope(f.sinf, ProtectionSchemeInfoBox::decode_wire)?;
                    finish_exact_sub(sub)?;
                    sinf = Some(parsed);
                } else if hdr.box_type == FourCC::SRAT
                    && let Some(audio) = &mut audio
                {
                    audio.read_srat(sub)?;
                } else {
                    let payload = sub.remaining_bytes(f.enc_child);
                    children.push(RawBox {
                        header: hdr,
                        payload,
                    });
                }
                Ok(())
            })?;
            let sinf = sinf.ok_or(Mp4FormatError::MissingRequiredBox {
                parent: format,
                child: FourCC::SINF,
            })?;
            return Ok(Self::Encrypted {
                format,
                visual,
                audio,
                sinf,
                children,
            });
        }
        if format == FourCC::WVTT {
            c.advance(f.reserved_6, 6)?;
            let data_reference_index = c.u16_be(f.data_reference_index)?;
            let mut config = None;
            let mut btrt = None;
            decode_child_boxes(c, f.child_box, f.box_header, f.box_payload, |hdr, sub| {
                if hdr.box_type == FourCC::VTT_C && config.is_none() {
                    let raw = sub.remaining_bytes(f.vttc_config);
                    let text = std::str::from_utf8(&raw)
                        .map_err(|source| Mp4FormatError::InvalidUtf8 {
                            box_type: FourCC::VTT_C,
                            field: "config",
                            source,
                        })?
                        .to_owned();
                    config = Some(text);
                } else if hdr.box_type == FourCC::BTRT && btrt.is_none() {
                    let parsed = sub.scope(f.btrt, BitRateBox::decode_wire)?;
                    finish_exact_sub(sub)?;
                    btrt = Some(parsed);
                } else {
                    sub.advance(f.unknown_box, sub.remaining())?;
                }
                Ok(())
            })?;
            let config = config.ok_or(Mp4FormatError::MissingRequiredBox {
                parent: FourCC::WVTT,
                child: FourCC::VTT_C,
            })?;
            return Ok(Self::Wvtt {
                data_reference_index,
                config,
                btrt,
            });
        }
        if format == FourCC::STPP {
            c.advance(f.reserved_6, 6)?;
            let data_reference_index = c.u16_be(f.data_reference_index)?;
            let namespace = read_cstr(c, f.stpp_namespace, FourCC::STPP, "namespace")?;
            let schema_location = if c.has_remaining() {
                read_cstr(c, f.stpp_schema_location, FourCC::STPP, "schema_location")?
            } else {
                String::new()
            };
            let auxiliary_mime_types = if c.has_remaining() {
                let rem = c.remaining();
                let mut peek = [0u8; 8];
                let n = c.peek_up_to(&mut peek);
                // ISO/IEC 14496-12 §12.6.3: `btrt` is a fixed 20-byte box (`00 00 00 14 "btrt"`),
                // whereas `auxiliary_mime_types` is a NUL-terminated UTF-8 string.
                let starts_with_btrt = n >= 8
                    && rem >= 20
                    && u32::from_be_bytes([peek[0], peek[1], peek[2], peek[3]]) == 20
                    && &peek[4..8] == FourCC::BTRT.as_bytes();
                if starts_with_btrt {
                    String::new()
                } else {
                    read_cstr(
                        c,
                        f.stpp_auxiliary_mime_types,
                        FourCC::STPP,
                        "auxiliary_mime_types",
                    )?
                }
            } else {
                String::new()
            };
            let mut btrt = None;
            decode_child_boxes(c, f.child_box, f.box_header, f.box_payload, |hdr, sub| {
                if hdr.box_type == FourCC::BTRT && btrt.is_none() {
                    let parsed = sub.scope(f.btrt, BitRateBox::decode_wire)?;
                    finish_exact_sub(sub)?;
                    btrt = Some(parsed);
                } else {
                    sub.advance(f.unknown_box, sub.remaining())?;
                }
                Ok(())
            })?;
            return Ok(Self::Stpp {
                data_reference_index,
                namespace,
                schema_location,
                auxiliary_mime_types,
                btrt,
            });
        }

        Self::opaque(c, format)
    }
}

impl SampleEntry {
    fn opaque<C: ByteCursor>(c: &mut C, format: FourCC) -> Mp4FormatResult<Self> {
        let f = &Self::F;
        if c.remaining() >= 8 {
            let reserved = c.bytes(f.reserved_6, 6)?;
            let data_reference_index = c.u16_be(f.data_reference_index)?;
            let rest = c.remaining_bytes(f.unknown_payload);
            let mut full = BytesMut::with_capacity(8 + rest.len());
            full.extend_from_slice(&reserved);
            full.extend_from_slice(&data_reference_index.to_be_bytes());
            full.extend_from_slice(&rest);
            Ok(Self::Unknown {
                format,
                data_reference_index,
                payload: full.freeze(),
            })
        } else {
            let payload = c.remaining_bytes(f.unknown_payload);
            Ok(Self::Unknown {
                format,
                data_reference_index: 0,
                payload,
            })
        }
    }
}

impl SampleEntry {
    /// One-based index into the owning track's data reference table.
    pub fn data_reference_index(&self) -> u16 {
        match self {
            Self::ProRes { visual, .. }
            | Self::Avc { visual, .. }
            | Self::Hevc { visual, .. }
            | Self::Vvc { visual, .. }
            | Self::Av1 { visual, .. }
            | Self::Vp8 { visual, .. }
            | Self::Vp9 { visual, .. }
            | Self::Encrypted {
                visual: Some(visual),
                ..
            } => visual.data_reference_index,
            #[cfg(feature = "av2")]
            Self::Av2 { visual, .. } => visual.data_reference_index,
            Self::Mp4a { audio, .. }
            | Self::Opus { audio, .. }
            | Self::Flac { audio, .. }
            | Self::Alac { audio, .. }
            | Self::Ac3 { audio, .. }
            | Self::Eac3 { audio, .. }
            | Self::Encrypted {
                audio: Some(audio), ..
            } => audio.data_reference_index,
            Self::Wvtt {
                data_reference_index,
                ..
            }
            | Self::Stpp {
                data_reference_index,
                ..
            }
            | Self::Unknown {
                data_reference_index,
                ..
            } => *data_reference_index,
            Self::Encrypted { .. } => 0,
        }
    }

    /// The original decoder record payload, excluding box and descriptor headers.
    pub fn decoder_record(&self) -> Option<&Bytes> {
        match self {
            Self::Avc { avcc, .. } => Some(avcc),
            Self::Hevc { hvcc, .. } => Some(hvcc),
            Self::Vvc { vvcc, .. } => Some(vvcc),
            Self::Av1 { av1c, .. } => Some(av1c),
            #[cfg(feature = "av2")]
            Self::Av2 { config, .. } => Some(config.as_bytes()),
            Self::Vp8 { vpcc, .. } | Self::Vp9 { vpcc, .. } => Some(vpcc),
            Self::Mp4a { esds, .. } => esds
                .es_descriptor
                .decoder_config
                .as_ref()?
                .decoder_specific_info
                .as_ref(),
            Self::Opus { dops, .. } => Some(dops),
            Self::Flac { dfla, .. } => Some(dfla.metadata()),
            Self::Alac { alac, .. } => Some(alac.cookie()),
            Self::Ac3 { dac3, .. } => Some(dac3),
            Self::Eac3 { dec3, .. } => Some(dec3),
            _ => None,
        }
    }

    pub fn format(&self) -> FourCC {
        match self {
            Self::Avc { kind, .. } => kind.fourcc(),
            Self::ProRes { kind, .. } => kind.fourcc(),
            Self::Eac3 { .. } => FourCC::EC_3,
            Self::Hevc { kind, .. } => kind.fourcc(),
            Self::Vvc { kind, .. } => kind.fourcc(),
            Self::Av1 { .. } => FourCC::AV01,
            #[cfg(feature = "av2")]
            Self::Av2 { config, .. } => config.kind().fourcc(),
            Self::Vp8 { .. } => FourCC::VP08,
            Self::Vp9 { .. } => FourCC::VP09,
            Self::Mp4a { .. } => FourCC::MP4A,
            Self::Opus { .. } => FourCC::OPUS,
            Self::Flac { .. } => FourCC::FLAC,
            Self::Alac { .. } => FourCC::ALAC,
            Self::Ac3 { .. } => FourCC::AC_3,
            Self::Encrypted { format, .. } | Self::Unknown { format, .. } => *format,
            Self::Wvtt { .. } => FourCC::WVTT,
            Self::Stpp { .. } => FourCC::STPP,
        }
    }

    fn audio_header(&self) -> Option<&AudioSampleEntryHeader> {
        match self {
            Self::Mp4a { audio, .. }
            | Self::Ac3 { audio, .. }
            | Self::Eac3 { audio, .. }
            | Self::Flac { audio, .. }
            | Self::Alac { audio, .. }
            | Self::Opus { audio, .. } => Some(audio),
            Self::Encrypted { audio, .. } => audio.as_ref(),
            _ => None,
        }
    }

    // Only the complete entry can check for a required child. A standalone
    // audio header ends before the codec-specific and rate boxes.
    fn validate_sampling_rate(&self) -> Mp4FormatResult<()> {
        if self
            .audio_header()
            .is_some_and(|audio| audio.is_iso_v1() && !audio.has_srat)
        {
            return Err(Mp4FormatError::MissingRequiredBox {
                parent: self.format(),
                child: FourCC::SRAT,
            });
        }
        Ok(())
    }

    fn encode_entry_box(&self) -> Mp4FormatResult<Bytes> {
        self.validate_sampling_rate()?;
        let mut body = BytesMut::with_capacity(128);
        match self {
            Self::ProRes {
                visual,
                quicktime,
                pasp,
                btrt,
                visual_ext,
                ..
            } => {
                let mut w = ByteWriter::new(&mut body);
                visual.write_visual(&mut w, Some(quicktime));
                write_extensions(&mut w, pasp, btrt, visual_ext)?;
                quicktime.write_extensions(&mut w)?;
            }
            Self::Avc {
                visual,
                avcc,
                pasp,
                btrt,
                visual_ext,
                ..
            } => encode_visual_entry(
                &mut body,
                visual,
                FourCC::AVCC,
                avcc,
                pasp,
                btrt,
                visual_ext,
            )?,
            Self::Hevc {
                visual,
                hvcc,
                pasp,
                btrt,
                visual_ext,
                ..
            } => encode_visual_entry(
                &mut body,
                visual,
                FourCC::HVCC,
                hvcc,
                pasp,
                btrt,
                visual_ext,
            )?,
            Self::Vvc {
                visual,
                vvcc,
                pasp,
                btrt,
                visual_ext,
                ..
            } => encode_visual_entry(
                &mut body,
                visual,
                FourCC::VVCC,
                vvcc,
                pasp,
                btrt,
                visual_ext,
            )?,
            #[cfg(feature = "av2")]
            Self::Av2 {
                visual,
                config,
                pixi,
                additional_colr,
                pasp,
                btrt,
                visual_ext,
            } => {
                config.check_pixi(pixi.as_ref(), visual_ext)?;
                if (!additional_colr.is_empty() && visual_ext.colr.is_none())
                    || additional_colr
                        .iter()
                        .any(|c| matches!(c.colour_type, ColourType::Nclx { .. }))
                {
                    return Err(Mp4FormatError::InvalidField {
                        box_type: config.kind().fourcc(),
                        field: "additional_colr",
                        reason: "only non-nclx descriptions may follow the primary colr".into(),
                    });
                }
                let mut w = ByteWriter::new(&mut body);
                visual.encode(&mut w)?;
                w.write_slice(&encode_box(config.kind().config_fourcc(), config)?);
                if let Some(pixi) = pixi {
                    w.write_slice(&encode_box(FourCC::PIXI, pixi)?);
                }
                write_extensions(&mut w, pasp, btrt, visual_ext)?;
                for colr in additional_colr {
                    w.write_slice(&encode_box(FourCC::COLR, colr)?);
                }
            }
            Self::Av1 {
                visual,
                av1c,
                pasp,
                btrt,
                visual_ext,
            } => encode_visual_entry(
                &mut body,
                visual,
                FourCC::AV1C,
                av1c,
                pasp,
                btrt,
                visual_ext,
            )?,
            Self::Vp8 {
                visual,
                vpcc,
                pasp,
                btrt,
                visual_ext,
            }
            | Self::Vp9 {
                visual,
                vpcc,
                pasp,
                btrt,
                visual_ext,
            } => encode_visual_entry(
                &mut body,
                visual,
                FourCC::VPCC,
                vpcc,
                pasp,
                btrt,
                visual_ext,
            )?,
            Self::Mp4a {
                audio,
                esds,
                btrt,
                chnl,
            } => {
                let mut w = ByteWriter::new(&mut body);
                audio.encode(&mut w)?;
                let esds_box = encode_box(FourCC::ESDS, esds)?;
                w.write_slice(&esds_box);
                audio.encode_extensions(&mut w, btrt, chnl)?;
            }
            Self::Flac {
                audio,
                dfla,
                btrt,
                chnl,
            } => {
                let mut w = ByteWriter::new(&mut body);
                audio.encode(&mut w)?;
                w.write_slice(&encode_box(FourCC::DFLA, dfla)?);
                audio.encode_extensions(&mut w, btrt, chnl)?;
            }
            Self::Alac {
                audio,
                alac,
                chan,
                btrt,
                chnl,
            } => {
                let mut w = ByteWriter::new(&mut body);
                audio.encode(&mut w)?;
                w.write_slice(&encode_box(FourCC::ALAC, alac)?);
                if let Some(layout) = chan {
                    w.write_slice(&encode_box(FourCC::CHAN, layout)?);
                }
                audio.encode_extensions(&mut w, btrt, chnl)?;
            }
            Self::Opus {
                audio,
                dops: record,
                btrt,
                chnl,
            }
            | Self::Eac3 {
                audio,
                dec3: record,
                btrt,
                chnl,
            }
            | Self::Ac3 {
                audio,
                dac3: record,
                btrt,
                chnl,
            } => {
                let record_type = audio_record_type(self.format()).ok_or_else(|| {
                    Mp4FormatError::InvalidField {
                        box_type: self.format(),
                        field: "codec_config",
                        reason: "unsupported audio configuration".into(),
                    }
                })?;
                if record_type == FourCC::DAC3 && record.len() != 3 {
                    return Err(Mp4FormatError::InvalidField {
                        box_type: FourCC::DAC3,
                        field: "codec_config",
                        reason: format!("expected 3 bytes, got {}", record.len()),
                    });
                }
                let mut w = ByteWriter::new(&mut body);
                audio.encode(&mut w)?;
                w.write_slice(&encode_raw_box(record_type, record)?);
                audio.encode_extensions(&mut w, btrt, chnl)?;
            }
            Self::Encrypted {
                format,
                visual,
                audio,
                sinf,
                children,
            } => {
                if *format == FourCC::ENCV {
                    if visual.is_none() || audio.is_some() {
                        return Err(Mp4FormatError::InvalidField {
                            box_type: FourCC::ENCV,
                            field: "visual",
                            reason: "encv requires visual header and no audio header".to_owned(),
                        });
                    }
                } else if *format == FourCC::ENCA {
                    if children
                        .iter()
                        .any(|child| child.header.box_type == FourCC::SRAT)
                    {
                        return Err(Mp4FormatError::InvalidField {
                            box_type: FourCC::ENCA,
                            field: "srat",
                            reason: "the audio header owns the sampling rate box".to_owned(),
                        });
                    }
                    if audio.is_none() || visual.is_some() {
                        return Err(Mp4FormatError::InvalidField {
                            box_type: FourCC::ENCA,
                            field: "audio",
                            reason: "enca requires audio header and no visual header".to_owned(),
                        });
                    }
                } else {
                    return Err(Mp4FormatError::InvalidField {
                        box_type: *format,
                        field: "format",
                        reason: "encrypted sample entry format must be 'encv' or 'enca'".to_owned(),
                    });
                }
                let mut w = ByteWriter::new(&mut body);
                if let Some(v) = visual {
                    v.encode(&mut w)?;
                } else if let Some(a) = audio {
                    a.encode(&mut w)?;
                }
                w.write_slice(&encode_box(FourCC::SINF, sinf)?);
                for raw in children {
                    w.write_slice(&raw.encode_to_bytes()?);
                }
                if let Some(a) = audio {
                    a.encode_srat(&mut w)?;
                }
            }
            Self::Wvtt {
                data_reference_index,
                config,
                btrt,
            } => {
                let mut w = ByteWriter::new(&mut body);
                w.write_slice(&[0u8; 6]);
                w.write_u16_be(*data_reference_index);
                w.write_slice(&encode_raw_box(FourCC::VTT_C, config.as_bytes())?);
                if let Some(b) = btrt {
                    w.write_slice(&encode_box(FourCC::BTRT, b)?);
                }
            }
            Self::Stpp {
                data_reference_index,
                namespace,
                schema_location,
                auxiliary_mime_types,
                btrt,
            } => {
                let mut w = ByteWriter::new(&mut body);
                w.write_slice(&[0u8; 6]);
                w.write_u16_be(*data_reference_index);
                w.write_slice(namespace.as_bytes());
                w.write_u8(0);
                w.write_slice(schema_location.as_bytes());
                w.write_u8(0);
                if !auxiliary_mime_types.is_empty() || btrt.is_some() {
                    w.write_slice(auxiliary_mime_types.as_bytes());
                    w.write_u8(0);
                }
                if let Some(b) = btrt {
                    w.write_slice(&encode_box(FourCC::BTRT, b)?);
                }
            }
            Self::Unknown { payload, .. } => {
                body.extend_from_slice(payload);
            }
        }
        encode_raw_box(self.format(), &body)
    }

    /// Wrap a clear visual or audio `SampleEntry` inside `encv` / `enca` with `sinf` (`frma` + `schm` + `schi/tenc`).
    pub fn into_encrypted(
        &self,
        scheme_type: FourCC,
        scheme_version: u32,
        tenc: TrackEncryptionBox,
    ) -> Mp4FormatResult<Self> {
        let orig_format = self.format();
        let (enc_format, visual, audio, children) = match self {
            Self::Avc {
                visual,
                avcc,
                pasp,
                btrt,
                visual_ext,
                ..
            } => {
                let mut kids = vec![RawBox::new(FourCC::AVCC, avcc.clone())];
                push_visual_kids(&mut kids, pasp, btrt, visual_ext)?;
                (FourCC::ENCV, Some(visual.clone()), None, kids)
            }
            Self::Hevc {
                visual,
                hvcc,
                pasp,
                btrt,
                visual_ext,
                ..
            } => {
                let mut kids = vec![RawBox::new(FourCC::HVCC, hvcc.clone())];
                push_visual_kids(&mut kids, pasp, btrt, visual_ext)?;
                (FourCC::ENCV, Some(visual.clone()), None, kids)
            }
            Self::Av1 {
                visual,
                av1c,
                pasp,
                btrt,
                visual_ext,
            } => {
                let mut kids = vec![RawBox::new(FourCC::AV1C, av1c.clone())];
                push_visual_kids(&mut kids, pasp, btrt, visual_ext)?;
                (FourCC::ENCV, Some(visual.clone()), None, kids)
            }
            Self::Vp8 {
                visual,
                vpcc,
                pasp,
                btrt,
                visual_ext,
            }
            | Self::Vp9 {
                visual,
                vpcc,
                pasp,
                btrt,
                visual_ext,
            } => {
                let mut kids = vec![RawBox::new(FourCC::VPCC, vpcc.clone())];
                push_visual_kids(&mut kids, pasp, btrt, visual_ext)?;
                (FourCC::ENCV, Some(visual.clone()), None, kids)
            }
            Self::Mp4a {
                audio,
                esds,
                btrt,
                chnl,
            } => {
                let mut esds_buf = BytesMut::new();
                esds.encode(&mut ByteWriter::new(&mut esds_buf))?;
                let mut kids = vec![RawBox::new(FourCC::ESDS, esds_buf.freeze())];
                push_audio_kids(&mut kids, btrt, chnl)?;
                (FourCC::ENCA, None, Some(audio.clone()), kids)
            }
            Self::Opus {
                audio,
                dops,
                btrt,
                chnl,
            } => {
                let mut kids = vec![RawBox::new(FourCC::DOPS, dops.clone())];
                push_audio_kids(&mut kids, btrt, chnl)?;
                (FourCC::ENCA, None, Some(audio.clone()), kids)
            }
            Self::Ac3 {
                audio,
                dac3,
                btrt,
                chnl,
            } => {
                let mut kids = vec![RawBox::new(FourCC::DAC3, dac3.clone())];
                push_audio_kids(&mut kids, btrt, chnl)?;
                (FourCC::ENCA, None, Some(audio.clone()), kids)
            }
            other => {
                return Err(Mp4FormatError::InvalidField {
                    box_type: other.format(),
                    field: "sample_entry",
                    reason: format!("cannot encrypt sample entry '{}'", other.format()),
                });
            }
        };
        let sinf = ProtectionSchemeInfoBox {
            frma: OriginalFormatBox {
                data_format: orig_format,
            },
            schm: Some(SchemeTypeBox {
                full_header: FullBoxHeader::new(0, 0),
                scheme_type,
                scheme_version,
                scheme_uri: None,
            }),
            schi: Some(SchemeInformationBox {
                tenc: Some(tenc),
                children: Vec::new(),
            }),
            children: Vec::new(),
        };
        Ok(Self::Encrypted {
            format: enc_format,
            visual,
            audio,
            sinf,
            children,
        })
    }

    /// Reconstruct the underlying clear `SampleEntry` from an `encv`/`enca` box using `sinf.frma`.
    pub fn decrypted_inner(&self) -> Mp4FormatResult<Option<Self>> {
        let Self::Encrypted {
            visual,
            audio,
            sinf,
            children,
            ..
        } = self
        else {
            return Ok(None);
        };
        let orig = sinf.frma.data_format;
        let mut body = BytesMut::new();
        {
            let mut w = ByteWriter::new(&mut body);
            if let Some(v) = visual {
                v.encode(&mut w)?;
            } else if let Some(a) = audio {
                a.encode(&mut w)?;
            }
            for child in children {
                w.write_slice(&child.encode_to_bytes()?);
            }
            if let Some(a) = audio {
                a.encode_srat(&mut w)?;
            }
        }
        let mut reader = ByteReader::from_bytes(body.freeze());
        let stsd_version = u8::from(
            audio
                .as_ref()
                .is_some_and(AudioSampleEntryHeader::is_iso_v1),
        );
        let inner = Self::decode_wire_with(&mut reader, (orig, stsd_version))?;
        Ok(Some(inner))
    }
}

fn read_cstr<C: ByteCursor>(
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
    let mut stack = [0u8; 256];
    let n = c.peek_up_to(&mut stack);
    let nul_pos = if let Some(p) = stack[..n].iter().position(|&b| b == 0) {
        Some(p)
    } else if rem > n {
        let mut heap = vec![0u8; rem];
        let p = c.peek_up_to(&mut heap);
        heap[..p].iter().position(|&b| b == 0)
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
    let raw = c.bytes(field, nul_pos + 1)?;
    let s = std::str::from_utf8(&raw[..nul_pos])
        .map_err(|source| Mp4FormatError::InvalidUtf8 {
            box_type,
            field: field_name,
            source,
        })?
        .to_owned();
    c.annotate_field(field, || (SyntaxValue::Text(Cow::Owned(s.clone())), None));
    Ok(s)
}

fn push_visual_kids(
    kids: &mut Vec<RawBox>,
    pasp: &Option<PixelAspectRatioBox>,
    btrt: &Option<BitRateBox>,
    ext: &VisualSampleExtensions,
) -> Mp4FormatResult<()> {
    if let Some(p) = pasp {
        let mut b = BytesMut::new();
        p.encode(&mut ByteWriter::new(&mut b))?;
        kids.push(RawBox::new(FourCC::PASP, b.freeze()));
    }
    if let Some(br) = btrt {
        let mut b = BytesMut::new();
        br.encode(&mut ByteWriter::new(&mut b))?;
        kids.push(RawBox::new(FourCC::BTRT, b.freeze()));
    }
    let mut eb = BytesMut::new();
    ext.encode_all(&mut ByteWriter::new(&mut eb))?;
    let mut er = ByteReader::from_bytes(eb.freeze());
    while er.has_remaining() {
        let hdr = crate::header::BoxHeader::decode(&mut er)?;
        let len = match hdr.payload_size {
            Some(sz) => usize::try_from(sz)
                .map_err(|_| Mp4FormatError::SizeOverflow("visual ext box payload"))?,
            None => er.remaining(),
        };
        let payload = er.read_bytes(len)?;
        kids.push(RawBox {
            header: hdr,
            payload,
        });
    }
    Ok(())
}

fn push_audio_kids(
    kids: &mut Vec<RawBox>,
    btrt: &Option<BitRateBox>,
    chnl: &Option<ChannelLayoutBox>,
) -> Mp4FormatResult<()> {
    if let Some(br) = btrt {
        let mut b = BytesMut::new();
        br.encode(&mut ByteWriter::new(&mut b))?;
        kids.push(RawBox::new(FourCC::BTRT, b.freeze()));
    }
    if let Some(ch) = chnl {
        let mut b = BytesMut::new();
        ch.encode(&mut ByteWriter::new(&mut b))?;
        kids.push(RawBox::new(FourCC::CHNL, b.freeze()));
    }
    Ok(())
}

fn audio_record_type(format: FourCC) -> Option<FourCC> {
    match format {
        FourCC::AC_3 => Some(FourCC::DAC3),
        FourCC::EC_3 => Some(FourCC::DEC3),
        FourCC::OPUS => Some(FourCC::DOPS),
        FourCC::FLAC => Some(FourCC::DFLA),
        FourCC::ALAC => Some(FourCC::ALAC),
        _ => None,
    }
}

fn encode_visual_entry(
    body: &mut BytesMut,
    visual: &VisualSampleEntryHeader,
    cfg_fourcc: FourCC,
    cfg_bytes: &[u8],
    pasp: &Option<PixelAspectRatioBox>,
    btrt: &Option<BitRateBox>,
    visual_ext: &VisualSampleExtensions,
) -> Mp4FormatResult<()> {
    let mut w = ByteWriter::new(body);
    visual.encode(&mut w)?;
    w.write_slice(&encode_raw_box(cfg_fourcc, cfg_bytes)?);
    write_extensions(&mut w, pasp, btrt, visual_ext)
}

fn write_extensions(
    w: &mut ByteWriter<'_>,
    pasp: &Option<PixelAspectRatioBox>,
    btrt: &Option<BitRateBox>,
    visual_ext: &VisualSampleExtensions,
) -> Mp4FormatResult<()> {
    if let Some(p) = pasp {
        w.write_slice(&encode_box(FourCC::PASP, p)?);
    }
    if let Some(b) = btrt {
        w.write_slice(&encode_box(FourCC::BTRT, b)?);
    }
    visual_ext.encode_all(w)?;
    Ok(())
}

fn extract_visual_children<C: ByteCursor>(
    c: &mut C,
    parent: FourCC,
    cfg_fourcc: FourCC,
) -> Mp4FormatResult<(
    Bytes,
    Option<PixelAspectRatioBox>,
    Option<BitRateBox>,
    VisualSampleExtensions,
)> {
    let mut children = VisualChildren::default();
    children.read(c, parent, VisualEntry::Record(cfg_fourcc))?;
    let cfg = children.record.ok_or(Mp4FormatError::MissingRequiredBox {
        parent,
        child: cfg_fourcc,
    })?;
    Ok((cfg, children.pasp, children.btrt, children.visual_ext))
}

enum VisualEntry<'a> {
    Record(FourCC),
    #[cfg(feature = "av2")]
    Av2(Av2SampleEntryKind),
    QuickTime(&'a mut QuickTimeImageDescription),
}

#[derive(Default)]
struct VisualChildren {
    record: Option<Bytes>,
    #[cfg(feature = "av2")]
    av2: Option<Av2CodecConfiguration>,
    #[cfg(feature = "av2")]
    pixi: Option<Av2PixelInformationBox>,
    additional_colr: Vec<ColourInformationBox>,
    pasp: Option<PixelAspectRatioBox>,
    btrt: Option<BitRateBox>,
    visual_ext: VisualSampleExtensions,
}

impl VisualChildren {
    fn read_colr(&mut self, sub: &mut impl ByteCursor, parent: FourCC) -> Mp4FormatResult<()> {
        let primary = &mut self.visual_ext.colr;
        let parsed = sub.scope(SampleEntry::F.colr, |c| {
            let parsed = ColourInformationBox::decode_wire(c)?;
            if matches!(parsed.colour_type, ColourType::Nclx { .. })
                && primary
                    .as_ref()
                    .is_some_and(|c| matches!(c.colour_type, ColourType::Nclx { .. }))
            {
                return Err(c.field_error(
                    ColourInformationBox::F.colour_type,
                    Mp4FormatError::InvalidField {
                        box_type: parent,
                        field: "colour_type",
                        reason: "duplicate nclx description".into(),
                    },
                ));
            }
            Ok(parsed)
        })?;
        finish_exact_sub(sub)?;
        // AV2 permits ICC profiles alongside one nclx. Keep nclx in the
        // primary slot independently of the physical order of the children.
        if matches!(parsed.colour_type, ColourType::Nclx { .. }) {
            if let Some(previous) = primary.replace(parsed) {
                self.additional_colr.insert(0, previous);
            }
        } else if primary.is_some() {
            self.additional_colr.push(parsed);
        } else {
            *primary = Some(parsed);
        }
        Ok(())
    }

    fn read(
        &mut self,
        c: &mut impl ByteCursor,
        parent: FourCC,
        mut entry: VisualEntry<'_>,
    ) -> Mp4FormatResult<()> {
        let f = &SampleEntry::F;
        let terminator =
            matches!(entry, VisualEntry::QuickTime(_)).then_some((parent, f.terminator));
        // Check the original type field while the header is still in scope,
        // including for a large-size box whose size follows the FourCC.
        let (required, is_av2) = match entry {
            #[cfg(feature = "av2")]
            VisualEntry::Av2(kind) => (Some(kind.config_fourcc()), true),
            VisualEntry::Record(FourCC::VVCC) => (Some(FourCC::VVCC), false),
            _ => (None, false),
        };
        let mut seen_config = false;
        let mut seen_pixi = false;
        let terminated = decode_list_at(
            c,
            (f.child_box, f.box_header, f.box_payload),
            0,
            terminator,
            |t| {
                let Some(expected) = required else {
                    return Ok(());
                };
                if matches!(t, FourCC::AV2C | FourCC::AU2C | FourCC::VVCC) && t != expected {
                    return Err(Mp4FormatError::UnexpectedBoxType {
                        expected,
                        actual: t,
                    });
                }
                let duplicate = if t == expected {
                    std::mem::replace(&mut seen_config, true)
                } else if is_av2 && t == FourCC::PIXI {
                    std::mem::replace(&mut seen_pixi, true)
                } else {
                    false
                };
                if duplicate {
                    return Err(Mp4FormatError::InvalidField {
                        box_type: parent,
                        field: "box_type",
                        reason: format!("duplicate {t} box"),
                    });
                }
                Ok(())
            },
            |hdr, sub, _| {
                let t = hdr.box_type;
                #[cfg(feature = "av2")]
                if let VisualEntry::Av2(kind) = &entry {
                    if t == kind.config_fourcc() {
                        self.av2 = Some(Av2CodecConfiguration::decode_wire_with(sub, *kind)?);
                        return Ok(());
                    }
                    if t == FourCC::PIXI {
                        self.pixi = Some(sub.scope(f.pixi, Av2PixelInformationBox::decode_wire)?);
                        return finish_exact_sub(sub);
                    }
                }
                if let VisualEntry::Record(kind) = &entry
                    && t == *kind
                    && self.record.is_none()
                {
                    let field = if t == FourCC::VVCC {
                        f.vvcc
                    } else {
                        f.codec_config
                    };
                    self.record = Some(sub.remaining_bytes(field));
                } else if t == FourCC::PASP && self.pasp.is_none() {
                    let parsed = sub.scope(f.pasp, PixelAspectRatioBox::decode_wire)?;
                    finish_exact_sub(sub)?;
                    self.pasp = Some(parsed);
                } else if t == FourCC::BTRT && self.btrt.is_none() {
                    let parsed = sub.scope(f.btrt, BitRateBox::decode_wire)?;
                    finish_exact_sub(sub)?;
                    self.btrt = Some(parsed);
                } else if t == FourCC::COLR && (self.visual_ext.colr.is_none() || is_av2) {
                    self.read_colr(sub, parent)?;
                } else if t == FourCC::CLAP && self.visual_ext.clap.is_none() {
                    let parsed = sub.scope(f.clap, CleanApertureBox::decode_wire)?;
                    finish_exact_sub(sub)?;
                    self.visual_ext.clap = Some(parsed);
                } else if t == FourCC::CLLI && self.visual_ext.clli.is_none() {
                    let parsed = sub.scope(f.clli, ContentLightLevelBox::decode_wire)?;
                    finish_exact_sub(sub)?;
                    self.visual_ext.clli = Some(parsed);
                } else if t == FourCC::MDCV && self.visual_ext.mdcv.is_none() {
                    let parsed = sub.scope(f.mdcv, MasteringDisplayColourVolumeBox::decode_wire)?;
                    finish_exact_sub(sub)?;
                    self.visual_ext.mdcv = Some(parsed);
                } else if t == FourCC::FIEL && self.visual_ext.fiel.is_none() {
                    let parsed = sub.scope(f.fiel, FieldHandlingBox::decode_wire)?;
                    finish_exact_sub(sub)?;
                    self.visual_ext.fiel = Some(parsed);
                } else if let VisualEntry::QuickTime(qt) = &mut entry {
                    qt.read_extension(parent, t, sub)?;
                } else {
                    sub.advance(f.unknown_box, sub.remaining())?;
                }
                Ok(())
            },
        )?;
        if let VisualEntry::QuickTime(qt) = entry {
            qt.terminated = terminated;
        }
        Ok(())
    }
}

/// `SampleDescriptionBox` (`stsd` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "stsd", spec = media_standards::ISO_14496_12_2026, syntax = "8.5.2.2", semantics = "8.5.2.3")]
#[wire_transient(
    entry_count,
    doc = "Declared number of sample descriptions following the count.",
    unit = "entries"
)]
#[wire_scope(
    box_header,
    direct_only,
    syntax = "4.2.2",
    doc = "Box header of each child sample entry inside `stsd`, whose `box_type` selects the entry format."
)]
#[wire_scope(
    box_payload,
    direct_only,
    syntax = "4.2.2",
    doc = "Bounded payload of each child sample entry box inside `stsd`."
)]
#[wire_transient(
    extra_entry,
    local,
    doc = "Skipped bytes of a child box beyond `entry_count`, or the remainder of a malformed entry kept as an opaque placeholder during movie scanning."
)]
pub struct SampleDescriptionBox {
    /// Version zero or one uses the same description table. ISO AudioSampleEntryV1 requires version one.
    #[wire(constraint = "12.2.3.2")]
    pub full_header: FullBoxHeader,
    /// Descriptions indexed from one by sample-to-chunk or fragment metadata.
    pub entries: Vec<SampleEntry>,
}

impl WireInspect for SampleDescriptionBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        Self::read_children(c, 0, None)
    }
}

impl SampleDescriptionBox {
    pub(super) fn read_children<C: ByteCursor>(
        c: &mut C,
        base: usize,
        mut scan: Option<&mut super::moov::MovieScan>,
    ) -> Mp4FormatResult<Self> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, |c| {
            FullBoxHeader::decode_v0_v1(c, FourCC::STSD)
        })?;
        let entry_count = c.u32_be(f.entry_count)? as usize;
        let min_bytes = entry_count
            .checked_mul(if scan.is_some() { 8 } else { 16 })
            .ok_or(Mp4FormatError::SizeOverflow("stsd entries"))?;
        if c.remaining() < min_bytes {
            return Err(Mp4FormatError::BoxTruncated {
                box_type: FourCC::STSD,
                expected: min_bytes as u64,
                actual: c.remaining() as u64,
            });
        }
        if entry_count > (64 * 1024 * 1024) / size_of::<SampleEntry>() {
            return Err(Mp4FormatError::SizeOverflow("expanded sample descriptions"));
        }
        let mut entries = Vec::with_capacity(entry_count);
        decode_child_boxes_at(
            c,
            f.entries,
            f.box_header,
            f.box_payload,
            base + 8,
            |hdr, sub, payload| {
                if entries.len() < entry_count {
                    let parsed = SampleEntry::decode_payload(
                        sub,
                        hdr.box_type,
                        full_header.version,
                        hdr.header_size,
                    )
                    .and_then(|entry| {
                        finish_exact_sub(sub)?;
                        Ok(entry)
                    });
                    let Some(scan) = &mut scan else {
                        entries.push(parsed?);
                        return Ok(());
                    };
                    let mut extent = super::moov::DescriptionExtent {
                        range: payload.start - hdr.header_size as usize..payload.end,
                        format: hdr.box_type,
                        error: None,
                    };
                    match parsed {
                        Ok(entry) => entries.push(entry),
                        Err(error) => {
                            // Preserve the physical slot. Otherwise every later
                            // stsc/tfhd index would address the wrong description.
                            extent.error = Some(error);
                            sub.advance(f.extra_entry, sub.remaining())?;
                            let mut raw = ByteReader::from_bytes(scan.input.slice(payload));
                            entries.push(SampleEntry::opaque(&mut raw, hdr.box_type)?);
                        }
                    }
                    scan.track().entries.push(extent);
                } else {
                    sub.advance(f.extra_entry, sub.remaining())?;
                }
                Ok(())
            },
        )?;
        if entries.len() < entry_count {
            return Err(Mp4FormatError::BoxTruncated {
                box_type: FourCC::STSD,
                expected: entry_count as u64,
                actual: entries.len() as u64,
            });
        }
        Ok(Self {
            full_header,
            entries,
        })
    }
}

impl WireDecode for SampleDescriptionBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for SampleDescriptionBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.transaction(|writer| {
            FullBoxHeader::require_v0_v1(FourCC::STSD, self.full_header.version)?;
            // An opaque entry (e.g. restricted audio 'resa', §13.5.2) can
            // still contain an ISO V1 header. Downgrade only a fully known table.
            let mut audio = self.entries.iter().filter_map(SampleEntry::audio_header);
            let needs_v1 = audio.clone().any(AudioSampleEntryHeader::is_iso_v1)
                || (self.full_header.version == 1
                    && self
                        .entries
                        .iter()
                        .any(|entry| matches!(entry, SampleEntry::Unknown { .. })));
            if needs_v1 && audio.any(|entry| entry.quicktime.is_some()) {
                return Err(Mp4FormatError::InvalidField {
                    box_type: FourCC::STSD,
                    field: "version",
                    reason: "QuickTime sound descriptions require stsd version 0".to_owned(),
                });
            }
            FullBoxHeader::new(u8::from(needs_v1), 0).encode(writer)?;
            let count = u32::try_from(self.entries.len())
                .map_err(|_| Mp4FormatError::SizeOverflow("stsd entry count"))?;
            writer.write_u32_be(count);
            for entry in &self.entries {
                writer.write_slice(&entry.encode_entry_box()?);
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use wire_codec::{BitHit, BitPos, NodeStatus};

    fn audio_entry(format: &[u8; 4], version: u8, children: &[u8]) -> Vec<u8> {
        let mut entry = ((36 + children.len()) as u32).to_be_bytes().to_vec();
        entry.extend_from_slice(format);
        entry.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 1, 0, version, 0, 0, 0, 0, 0, 0]);
        entry.extend_from_slice(&[0, 2, 0, 16, 0, 0, 0, 0, 0xbb, 0x80, 0, 0]);
        entry.extend_from_slice(children);
        entry
    }

    #[test]
    fn opaque_audio_preserves_its_enclosing_version_in_mixed_tables() {
        // Restricted audio retains the original ISO V1 fields and appends rinf (§13.5.2).
        let resa = audio_entry(
            b"resa",
            1,
            b"\0\0\0\x10srat\0\0\0\0\0\x01\x77\0\
              \0\0\0\x10chnl\0\0\0\0\x01\0\0\x01\
              \0\0\0\x28rinf\0\0\0\x0cfrmalpcm\0\0\0\x14schm\0\0\0\0essg\0\0\0\x01",
        );
        let ac3 = audio_entry(b"ac-3", 0, b"\0\0\0\x0bdac3\x10\x3d\xa0");
        for entries in [vec![&resa], vec![&ac3, &resa], vec![&resa, &ac3]] {
            let mut raw = vec![1, 0, 0, 0, 0, 0, 0, entries.len() as u8];
            for entry in entries {
                raw.extend_from_slice(entry);
            }
            let stsd = SampleDescriptionBox::decode_exact(&raw[..]).unwrap();
            let report = SampleDescriptionBox::inspect_slice(&raw);
            assert_eq!(report.parsed.unwrap(), stsd);
            assert_eq!(stsd.encode_to_bytes().unwrap().as_ref(), raw);
            let opaque = report
                .tree
                .nodes
                .iter()
                .find(|n| n.name() == "unknown_payload")
                .unwrap();
            assert_eq!(&raw[opaque.span.byte_range()], &resa[16..]);
        }

        let mut raw = [b"\x01\0\0\0\0\0\0\x01".as_slice(), &ac3].concat();
        let typed = SampleDescriptionBox::decode_exact(&raw[..]).unwrap();
        raw[0] = 0;
        assert_eq!(typed.encode_to_bytes().unwrap().as_ref(), raw);

        let qt = audio_entry(
            b"ac-3",
            1,
            b"\0\0\x04\0\0\0\0\x02\0\0\0\x04\0\0\0\x02\0\0\0\x0bdac3\x10\x3d\xa0",
        );
        let raw = [b"\0\0\0\0\0\0\0\x01".as_slice(), &qt].concat();
        let mut qt_table = SampleDescriptionBox::decode_exact(&raw[..]).unwrap();
        assert_eq!(qt_table.encode_to_bytes().unwrap().as_ref(), raw);
        let mut opaque = ByteReader::from_bytes(Bytes::copy_from_slice(&resa[8..]));
        qt_table
            .entries
            .push(SampleEntry::opaque(&mut opaque, FourCC(*b"resa")).unwrap());
        qt_table.full_header.version = 1;
        assert!(matches!(
            qt_table.encode_to_bytes(),
            Err(Mp4FormatError::InvalidField {
                box_type: FourCC::STSD,
                field: "version",
                ..
            })
        ));
    }

    #[test]
    fn iso_v1_requires_srat_for_every_audio_entry_on_read_and_write() {
        let esds = encode_box(
            FourCC::ESDS,
            &EsdsBox::from_aac_audio_specific_config(1, Bytes::from_static(&[0x11, 0x90]), 96_000),
        )
        .unwrap();
        for (format, child) in [
            (FourCC::MP4A, esds.as_ref()),
            (
                FourCC::OPUS,
                b"\0\0\0\x13dOps\0\x02\x01\x38\0\0\xbb\x80\0\0\0",
            ),
            (FourCC::AC_3, b"\0\0\0\x0bdac3\x10\x3d\xa0"),
            (FourCC::EC_3, b"\0\0\0\x0ddec3\x02\0\x20\x02\0"),
            (
                FourCC::FLAC,
                b"\0\0\0\x32dfLa\0\0\0\0\x80\0\0\x22\
              \0\x41\0\x41\0\0\x0f\0\0\x0f\x0b\xb8\x02\xf0\0\0\0\x41\
              \xbf\xd4\xf3\xf5\x18\xd7\x71\xed\x1e\x16\x3a\x74\x36\x0c\x87\x82",
            ),
            (FourCC::ENCA, b"\0\0\0\x14sinf\0\0\0\x0cfrmamp4a"),
        ] {
            let entry = audio_entry(format.as_bytes(), 1, child);
            let mut raw = [b"\x01\0\0\0\0\0\0\x01".as_slice(), &entry].concat();
            let report = SampleDescriptionBox::inspect_slice(&raw);
            for error in [
                SampleDescriptionBox::decode_exact(&raw[..]).unwrap_err(),
                report.parsed.unwrap_err(),
                SampleEntry::inspect_slice_with(&entry[8..], (format, 1))
                    .parsed
                    .unwrap_err(),
            ] {
                assert!(matches!(error, Mp4FormatError::MissingRequiredBox {
                    parent, child: FourCC::SRAT
                } if parent == format));
            }
            let payload = report.tree.find_by_path("entries[0].box_payload").unwrap();
            assert_eq!(payload.status, NodeStatus::Invalid);
            assert_eq!(payload.span.byte_range(), 16..raw.len());
            assert_eq!(
                report
                    .tree
                    .find_by_path("entries[0].box_payload.audio.version")
                    .unwrap()
                    .value,
                SyntaxValue::UInt(1)
            );

            let children = [child, b"\0\0\0\x10srat\0\0\0\0\0\0\xbb\x80"].concat();
            let valid = audio_entry(format.as_bytes(), 1, &children);
            let valid = [&raw[..8], &valid].concat();
            let parsed = SampleDescriptionBox::decode_exact(&valid[..]).unwrap();
            assert_eq!(
                SampleDescriptionBox::inspect_slice(&valid).parsed.unwrap(),
                parsed
            );
            assert_eq!(parsed.encode_to_bytes().unwrap().as_ref(), valid);

            // The same codec children are sufficient for an ISO v0 entry in either table.
            raw[25] = 0;
            let mut table = SampleDescriptionBox::decode_exact(&raw[..]).unwrap();
            assert_eq!(
                SampleDescriptionBox::inspect_slice(&raw).parsed.unwrap(),
                table
            );
            raw[0] = 0;
            assert_eq!(table.encode_to_bytes().unwrap().as_ref(), raw);
            let audio = match &mut table.entries[0] {
                SampleEntry::Mp4a { audio, .. }
                | SampleEntry::Opus { audio, .. }
                | SampleEntry::Ac3 { audio, .. }
                | SampleEntry::Eac3 { audio, .. }
                | SampleEntry::Flac { audio, .. }
                | SampleEntry::Encrypted {
                    audio: Some(audio), ..
                } => audio,
                _ => unreachable!(),
            };
            audio.version = 1;
            let mut buf = BytesMut::from(&b"prefix"[..]);
            assert!(matches!(
                table.encode(&mut ByteWriter::new(&mut buf)),
                Err(Mp4FormatError::MissingRequiredBox { parent, child: FourCC::SRAT }) if parent == format
            ));
            assert_eq!(&buf[..], b"prefix");
        }
    }

    #[test]
    fn v0_sampling_rate_box_keeps_the_exact_fixed_point_ratio() {
        let audio = AudioSampleEntryHeader::with_sampling_rate_box(2, 96_001).unwrap();
        assert_eq!(audio.sample_rate_fixed(), 0xbb80_8000); // 48,000.5 Hz
        let mut stsd = SampleDescriptionBox {
            full_header: FullBoxHeader::default(),
            entries: vec![SampleEntry::Mp4a {
                audio,
                esds: EsdsBox::from_aac_audio_specific_config(
                    0,
                    Bytes::from_static(&[0x17, 0x80, 0xbb, 0x80, 0x90]),
                    0,
                ),
                btrt: None,
                chnl: None,
            }],
        };
        let bytes = stsd.encode_to_bytes().unwrap();
        assert_eq!(bytes[0], 0);
        assert_eq!(&bytes[24..26], &[0, 0]);
        assert_eq!(&bytes[40..44], &[0xbb, 0x80, 0x80, 0]);
        assert_eq!(&bytes[48..52], b"esds");
        assert_eq!(
            &bytes[bytes.len() - 16..],
            b"\0\0\0\x10srat\0\0\0\0\0\x01\x77\x01"
        );
        assert_eq!(
            SampleDescriptionBox::decode_exact(bytes.clone()).unwrap(),
            stsd
        );
        let report = SampleDescriptionBox::inspect_bytes(bytes.clone());
        assert_eq!(report.parsed.unwrap(), stsd);
        let path = "entries[0].box_payload.child_box[1].box_payload.srat.sampling_rate";
        let rate = report.tree.find_by_path(path).unwrap();
        assert_eq!(rate.value, SyntaxValue::UInt(96_001));
        assert_eq!(rate.span.byte_range(), bytes.len() - 4..bytes.len());
        assert_eq!(
            report
                .tree
                .node_at_bit(BitPos::new((bytes.len() - 1) as u32, 7)),
            BitHit::Node(rate.id)
        );
        let fixed = report
            .tree
            .find_by_path("entries[0].box_payload.audio.sample_rate_fixed")
            .unwrap();
        assert_eq!(fixed.span.byte_range(), 40..44);
        assert_eq!(fixed.value, SyntaxValue::UInt(0xbb80_8000));
        for node in [fixed, rate] {
            let refs = node.semantics();
            for clause in ["12.2.3.2", "12.2.3.3"] {
                assert!(
                    refs.refs()
                        .any(|r| r.spec == &media_standards::ISO_14496_12_2026
                            && r.clause == Some(clause))
                );
            }
        }
        for invalid in [0u32, 96_000] {
            let mut broken = bytes.to_vec();
            broken[bytes.len() - 4..].copy_from_slice(&invalid.to_be_bytes());
            let report = SampleDescriptionBox::inspect_slice(&broken);
            for err in [
                report.parsed.unwrap_err(),
                SampleDescriptionBox::decode_exact(&broken[..]).unwrap_err(),
            ] {
                assert!(matches!(
                    err,
                    Mp4FormatError::InvalidField {
                        box_type: FourCC::SRAT,
                        field: "sampling_rate",
                        ..
                    }
                ));
            }
            let node = report.tree.find_by_path(path).unwrap();
            assert_eq!(node.status, NodeStatus::Invalid);
            assert_eq!(node.span.byte_range(), bytes.len() - 4..bytes.len());
            let SampleEntry::Mp4a { audio, .. } = &mut stsd.entries[0] else {
                unreachable!()
            };
            audio.sample_rate_hz = invalid;
            let mut buf = BytesMut::from(&b"prefix"[..]);
            assert!(matches!(
                stsd.encode(&mut ByteWriter::new(&mut buf)),
                Err(Mp4FormatError::InvalidField {
                    box_type: FourCC::SRAT,
                    field: "sampling_rate",
                    ..
                })
            ));
            assert_eq!(&buf[..], b"prefix");
        }
    }

    #[test]
    fn sample_description_version_is_checked_at_the_declared_field() {
        let raw = [2, 0, 0, 0, 0, 0, 0, 0];
        let report = SampleDescriptionBox::inspect_slice(&raw);
        for err in [
            report.parsed.unwrap_err(),
            SampleDescriptionBox::decode_exact(&raw[..]).unwrap_err(),
        ] {
            assert!(matches!(
                err,
                Mp4FormatError::UnsupportedVersion {
                    box_type: FourCC::STSD,
                    version: 2
                }
            ));
        }
        let field = report.tree.find_by_path("full_header.version").unwrap();
        assert_eq!(field.span.byte_range(), 0..1);
        assert_eq!(field.status, NodeStatus::Invalid);
        let mut header = [0; 28];
        header[7] = 1;
        header[9] = 2;
        let report = AudioSampleEntryHeader::inspect_slice_with(&header, 1);
        for error in [
            report.parsed.unwrap_err(),
            AudioSampleEntryHeader::decode_with_exact(&header[..], 1).unwrap_err(),
        ] {
            assert!(matches!(
                error,
                Mp4FormatError::InvalidField {
                    field: "audio_sample_entry.version",
                    ..
                }
            ));
        }
        let field = report.tree.find_by_path("version").unwrap();
        assert_eq!(field.span.byte_range(), 8..10);
        assert_eq!(field.status, NodeStatus::Invalid);
    }

    #[test]
    fn version_one_uses_the_same_table_and_does_not_force_version_one_on_write() {
        // No entries, as permitted for a track with no data. The reader
        // accepts unknown flags on a recognized FullBox version.
        let raw = [1, 0x80, 0, 0, 0, 0, 0, 0];
        let stsd = SampleDescriptionBox::decode_exact(&raw[..]).unwrap();
        assert_eq!(stsd.full_header, FullBoxHeader::new(1, 0x80_0000));
        let report = SampleDescriptionBox::inspect_slice(&raw);
        assert_eq!(report.parsed.unwrap(), stsd);
        assert_eq!(
            report
                .tree
                .find_by_path("full_header.version")
                .unwrap()
                .value,
            SyntaxValue::UInt(1)
        );
        assert_eq!(stsd.encode_to_bytes().unwrap().as_ref(), &[0; 8]);
    }

    #[test]
    fn pixel_spacing_must_be_positive_in_both_directions() {
        for (h_spacing, v_spacing, field, range) in
            [(0u32, 1u32, "h_spacing", 0..4), (1, 0, "v_spacing", 4..8)]
        {
            let raw = [h_spacing.to_be_bytes(), v_spacing.to_be_bytes()].concat();
            let report = PixelAspectRatioBox::inspect_slice(&raw);
            let pasp = PixelAspectRatioBox {
                h_spacing,
                v_spacing,
            };
            for err in [
                report.parsed.unwrap_err(),
                PixelAspectRatioBox::decode_exact(&raw[..]).unwrap_err(),
                pasp.encode_to_bytes().unwrap_err(),
            ] {
                assert!(
                    matches!(err, Mp4FormatError::InvalidField { box_type: FourCC::PASP, field: actual, .. } if actual == field)
                );
            }
            let node = report.tree.find_by_path(field).unwrap();
            assert_eq!(node.status, NodeStatus::Invalid);
            assert_eq!(node.span.byte_range(), range);
        }
    }

    #[test]
    fn fractional_header_rate_survives_without_an_override() {
        let raw = b"\0\0\0\0\0\0\0\x01\0\0\0\0\0\0\0\0\0\x02\0\x10\0\0\0\0\xac\x44\x40\0";
        let audio = AudioSampleEntryHeader::decode_exact(&raw[..]).unwrap();
        assert_eq!(audio.sample_rate_fixed(), 0xac44_4000);
        assert_eq!(audio.encode_to_bytes().unwrap().as_ref(), raw);
        assert_eq!(
            AudioSampleEntryHeader::inspect_slice(raw).parsed.unwrap(),
            audio
        );
        let max = AudioSampleEntryHeader::with_sampling_rate_box(2, u32::MAX).unwrap();
        assert_eq!(max.sample_rate_fixed(), u32::MAX);
        assert!(matches!(
            AudioSampleEntryHeader::with_sampling_rate_box(2, 0),
            Err(Mp4FormatError::InvalidField {
                box_type: FourCC::SRAT,
                ..
            })
        ));
    }

    #[test]
    fn encrypted_audio_decrypted_inner_preserves_iso_v1_srat_sample_rate() {
        for version in [0u8, 1u8] {
            let esds =
                EsdsBox::from_aac_audio_specific_config(1, Bytes::from_static(&[0x11, 0x90]), 0);
            let mut audio = AudioSampleEntryHeader::with_sampling_rate_box(2, 96_000).unwrap();
            audio.version = u16::from(version);
            let clear = SampleEntry::Mp4a {
                audio,
                esds,
                btrt: None,
                chnl: None,
            };
            let tenc = crate::boxes::cenc::TrackEncryptionBox {
                full_header: FullBoxHeader::new(0, 0),
                default_crypt_byte_block: 0,
                default_skip_byte_block: 0,
                default_is_protected: 1,
                default_per_sample_iv_size: 8,
                default_kid: [0x11; 16],
                default_constant_iv: None,
            };
            let encrypted = clear
                .into_encrypted(FourCC::CENC, 0x0001_0000, tenc)
                .unwrap();
            let encoded = encrypted.encode_entry_box().unwrap();
            let (hdr, rest) = crate::header::BoxHeader::decode_prefix(encoded).unwrap();
            assert_eq!(hdr.box_type, FourCC::ENCA);
            let decoded = SampleEntry::decode_wire_with(
                &mut ByteReader::from_bytes(rest),
                (hdr.box_type, version),
            )
            .unwrap();
            let decrypted = decoded.decrypted_inner().unwrap().unwrap();
            let SampleEntry::Mp4a { audio, .. } = decrypted else {
                panic!("expected decrypted mp4a sample entry");
            };
            assert_eq!(audio.is_iso_v1(), version == 1);
            assert!(audio.has_srat);
            assert_eq!(audio.sample_rate_hz, 96_000);
        }
    }
}
