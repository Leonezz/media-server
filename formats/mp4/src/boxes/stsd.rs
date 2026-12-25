mod prores;
mod wave;

pub use prores::{ProResSampleEntryKind, QuickTimeImageDescription};

use bytes::{Buf, Bytes, BytesMut};
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, InspectLabel, StructSchema, SyntaxValue, WireDecode,
    WireEncode, WireInspect, WireInspectWith, WireSchema,
};

use crate::{
    boxes::{
        cenc::ProtectionSchemeInfoBox,
        media_ext::{
            ChannelLayoutBox, CleanApertureBox, ColourInformationBox, ContentLightLevelBox,
            FieldHandlingBox, MasteringDisplayColourVolumeBox, VisualSampleExtensions,
        },
    },
    descriptors::EsdsBox,
    errors::{Mp4FormatError, Mp4FormatResult},
    fourcc::FourCC,
    header::{
        FullBoxHeader, RawBox, decode_atom_list, decode_child_boxes, decode_child_boxes_at,
        encode_box, encode_raw_box, finish_exact_sub,
    },
};

/// `pasp` (`PixelAspectRatioBox`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "pasp", spec = media_standards::ISO_14496_12_2022, syntax = "12.1.4")]
pub struct PixelAspectRatioBox {
    /// Horizontal spacing of adjacent pixels. Dividing by the vertical spacing gives the pixel aspect ratio.
    pub h_spacing: u32,
    /// Vertical spacing of adjacent pixels, used as the denominator of the pixel aspect ratio.
    pub v_spacing: u32,
}

impl WireInspect for PixelAspectRatioBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        Ok(Self {
            h_spacing: c.u32_be(f.h_spacing)?,
            v_spacing: c.u32_be(f.v_spacing)?,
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
        writer.write_u32_be(self.h_spacing);
        writer.write_u32_be(self.v_spacing);
        Ok(())
    }
}

/// `btrt` (`BitRateBox`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "btrt", spec = media_standards::ISO_14496_12_2022, syntax = "8.5.2")]
pub struct BitRateBox {
    /// Size of the decoding buffer for the elementary stream.
    #[wire(unit = "bytes")]
    pub buffer_size_db: u32,
    /// Maximum bitrate over any one-second window.
    #[wire(unit = "bps")]
    pub max_bitrate: u32,
    /// Average bitrate of the elementary stream, or 0 if unspecified.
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
#[wire(spec = media_standards::ISO_14496_12_2022, syntax = "12.1.3")]
#[wire(name = "visual_sample_entry_header")]
#[wire_transient(
    reserved_6,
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
    #[wire(semantics = "8.7.2")]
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
    /// Number of compressed video frames stored in each sample (typically 1).
    pub frame_count: u16,
    /// Fixed 32-byte Pascal string (leading length byte plus name text padded with zeros) identifying the compressor for display.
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

/// Actual sampling frequency for an ISO version 1 audio sample entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "srat", spec = media_standards::ISO_14496_12_2022, syntax = "12.2.3.2")]
struct SamplingRateBox {
    /// Version 0 and flags of the sampling rate box.
    full_header: FullBoxHeader,
    /// Sampling frequency overriding the 16.16 rate in the entry header.
    #[wire(unit = "Hz", semantics = "12.2.3.3")]
    sampling_rate: u32,
}

impl WireInspect for SamplingRateBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Mp4FormatResult<Self> {
        let full_header = c.scope(Self::F.full_header, |c| {
            FullBoxHeader::decode_v0(c, FourCC::SRAT)
        })?;
        let sampling_rate = c.try_map_u32_be(Self::F.sampling_rate, |rate| {
            if rate == 0 {
                return Err(Mp4FormatError::InvalidField {
                    box_type: FourCC::SRAT,
                    field: "sampling_rate",
                    reason: "expected a positive sampling rate".to_owned(),
                });
            }
            Ok(rate)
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
        base_rate: u32,
        rate_bits: u64,
        suffix: [u8; 20],
        extra: Bytes,
    },
}

/// `AudioSampleEntry` header with QuickTime v1/v2 extensions.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(spec = media_standards::ISO_14496_12_2022, syntax = "12.2.3")]
#[wire(name = "audio_sample_entry_header",
    reference(spec = media_standards::QT_SOUND_V1, role = informative),
    reference(spec = media_standards::QT_SOUND_V2, role = informative)
)]
#[wire_transient(
    reserved_6,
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
    sample_rate_fixed,
    hex,
    doc = "Sample rate represented as 16.16 fixed point."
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
    doc = "Rate in the audio header before any SamplingRateBox override."
)]
pub struct AudioSampleEntryHeader {
    /// One-based index into the data reference box for this track.
    #[wire(semantics = "8.7.2")]
    pub data_reference_index: u16,
    /// Audio entry version. ISO version 1 requires a version 1 sample description box.
    #[wire(reference(spec = media_standards::QT_SOUND_V1, role = syntax),
           reference(spec = media_standards::QT_SOUND_V2, role = syntax))]
    pub version: u16,
    /// Number of audio channels in the entry header (may be overridden by `qt_v2_channels` in version 2).
    pub channel_count: u16,
    /// Sample bit depth declared in the audio sample entry header (typically 16).
    #[wire(unit = "bits")]
    pub sample_size: u16,
    /// Effective integer sample rate in Hz, including any SamplingRateBox override.
    #[wire(skip)]
    pub sample_rate_hz: u32,
    #[wire(skip)]
    srat_base: Option<u32>,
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
            srat_base: high_rate.then_some(1 << 16),
            quicktime: None,
        }
    }

    pub fn is_iso_v1(&self) -> bool {
        self.version == 1 && self.quicktime.is_none()
    }

    fn read_srat<C: ByteCursor>(&mut self, c: &mut C) -> Mp4FormatResult<()> {
        if !self.is_iso_v1() || self.srat_base.is_some() {
            return Err(Mp4FormatError::InvalidField {
                box_type: FourCC::SRAT,
                field: "sampling_rate",
                reason: "srat may occur once in an ISO version 1 audio sample entry".to_owned(),
            });
        }
        let srat = c.scope(SampleEntry::F.srat, SamplingRateBox::decode_wire)?;
        finish_exact_sub(c)?;
        self.srat_base = Some(self.sample_rate_hz << 16);
        self.sample_rate_hz = srat.sampling_rate;
        Ok(())
    }

    fn encode_with_rate(&self, writer: &mut ByteWriter<'_>) -> Mp4FormatResult<()> {
        self.encode(writer)?;
        if self.srat_base.is_some() {
            let srat = SamplingRateBox {
                full_header: FullBoxHeader::default(),
                sampling_rate: self.sample_rate_hz,
            };
            writer.write_slice(&encode_box(FourCC::SRAT, &srat)?);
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
        let version = c.u16_be(f.version)?;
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
                    base_rate: sample_rate_fixed,
                    rate_bits: rate.to_bits(),
                    suffix: c.array(f.qt_v2_ext)?,
                    extra: if extra_len == 0 {
                        Bytes::new()
                    } else {
                        c.bytes(f.qt_v2_extra, extra_len as usize)?
                    },
                })
            }
            _ => {
                return Err(Mp4FormatError::InvalidField {
                    box_type: FourCC::MP4A,
                    field: "audio_sample_entry.version",
                    reason: format!(
                        "audio entry version {version} within stsd version {stsd_version}"
                    ),
                });
            }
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
            srat_base: None,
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

impl WireEncode for AudioSampleEntryHeader {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Mp4FormatResult<()> {
        let qt = self.quicktime.as_deref();
        let extension = qt.map(|q| &q.extension);
        let (channels, rate) = match (self.version, extension, self.srat_base) {
            (0 | 1, None, None) | (1, Some(QuickTimeExtension::V1(_)), None)
                if self.sample_rate_hz <= u32::from(u16::MAX) =>
            {
                (self.channel_count, self.sample_rate_hz << 16)
            }
            (1, None, Some(base)) if self.sample_rate_hz > 0 => (self.channel_count, base),
            (
                2,
                Some(QuickTimeExtension::V2 {
                    base_channels,
                    base_rate,
                    ..
                }),
                None,
            ) if self.sample_rate_hz > 0 && self.channel_count > 0 => (*base_channels, *base_rate),
            _ => {
                return Err(Mp4FormatError::InvalidField {
                    box_type: FourCC::MP4A,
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
                let raw = f64::from_bits(*rate_bits);
                writer.write_f64_be(if raw.round() as u32 == self.sample_rate_hz {
                    raw
                } else {
                    f64::from(self.sample_rate_hz)
                });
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

/// Strongly-typed `stsd` Sample Entry (ISO/IEC 14496-12 / -14 / -15, AV1, VPx, ProRes, Opus, AC-3 and E-AC-3).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "sample_entry", spec = media_standards::ISO_14496_12_2022, syntax = "8.5.2")]
#[wire_scope(
    visual,
    doc = "Common 78-byte visual sample entry header for video and `encv` entries."
)]
#[wire_transient(terminator, direct_only, spec = media_standards::QTFF, doc = "Optional four-byte zero terminating the QuickTime image description extensions.")]
#[wire_scope(
    audio,
    doc = "Audio sample entry header (including any QuickTime v1/v2 extension) for audio and `enca` entries."
)]
#[wire_scope(
    child_box,
    doc = "Child box container inside the sample entry, indexed from zero in wire order."
)]
#[wire_scope(
    srat,
    syntax = "12.2.3",
    doc = "SamplingRateBox specifying the actual rate in an ISO version 1 audio sample entry."
)]
#[wire_scope(
    box_header,
    doc = "Header of an individual child box inside the sample entry."
)]
#[wire_scope(
    box_payload,
    doc = "Payload of an individual child box bounded by its declared size."
)]
#[wire_transient(
    codec_config,
    doc = "Raw codec-specific configuration box payload (`avcC`, `hvcC`, `av1C`, `vpcC`, `dOps`, 3-byte `dac3`, or variable-length `dec3`)."
)]
#[wire_scope(
    pasp,
    doc = "Optional `PixelAspectRatioBox` (`pasp`) child inside a visual sample entry."
)]
#[wire_scope(
    btrt,
    doc = "Optional `BitRateBox` (`btrt`) child inside a visual or audio sample entry."
)]
#[wire_scope(
    esds,
    doc = "Required `EsdsBox` (`esds`) child carrying MPEG-4 descriptors inside an `mp4a` entry."
)]
#[wire_scope(wave, direct_only, spec = media_standards::QTFF, doc = "QuickTime sound description extension carrying the original audio format and decoder configuration.")]
#[wire_scope(
    colr,
    doc = "Optional `ColourInformationBox` (`colr`) child inside a visual sample entry."
)]
#[wire_scope(
    clap,
    doc = "Optional `CleanApertureBox` (`clap`) child inside a visual sample entry."
)]
#[wire_scope(
    clli,
    doc = "Optional `ContentLightLevelBox` (`clli`) child inside a visual sample entry."
)]
#[wire_scope(
    mdcv,
    doc = "Optional `MasteringDisplayColourVolumeBox` (`mdcv`) child inside a visual sample entry."
)]
#[wire_scope(
    fiel,
    doc = "Optional `FieldHandlingBox` (`fiel`) child inside a visual sample entry."
)]
#[wire_scope(
    chnl,
    doc = "Optional `ChannelLayoutBox` (`chnl`) child inside an audio sample entry."
)]
#[wire_scope(
    sinf,
    doc = "Required `ProtectionSchemeInfoBox` (`sinf`) child inside an encrypted (`encv` or `enca`) sample entry."
)]
#[wire_transient(
    enc_child,
    doc = "Raw payload of an additional child box preserved verbatim inside an encrypted (`encv` or `enca`) sample entry."
)]
#[wire_transient(
    unknown_box,
    doc = "Skipped payload of an unrecognized or duplicate child box inside a sample entry."
)]
#[wire_transient(
    reserved_6,
    doc = "Six reserved bytes of the base `SampleEntry` header in an opaque unrecognized entry when at least 8 bytes are available."
)]
#[wire_transient(
    data_reference_index,
    doc = "One-based index into the track's data reference box for an opaque unrecognized entry when at least 8 bytes are available."
)]
#[wire_transient(
    unknown_payload,
    doc = "Remaining unparsed bytes of an unrecognized sample entry after its base header, or full payload if shorter than 8 bytes."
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
    Av1 {
        visual: VisualSampleEntryHeader,
        av1c: Bytes,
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
                    let parsed = sub.scope(f.chnl, ChannelLayoutBox::decode_wire)?;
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
            let mut audio = c.scope(f.audio, |c| {
                AudioSampleEntryHeader::decode_header(c, stsd_version, entry_header_size)
            })?;
            let mut record = None;
            let mut btrt = None;
            let mut chnl = None;
            decode_child_boxes(c, f.child_box, f.box_header, f.box_payload, |hdr, sub| {
                if hdr.box_type == record_type {
                    if record.is_some() {
                        return Err(Mp4FormatError::InvalidField {
                            box_type: format,
                            field: "codec_config",
                            reason: format!("duplicate {record_type} box"),
                        });
                    }
                    let len = if record_type == FourCC::DAC3 {
                        3
                    } else {
                        sub.remaining()
                    };
                    record = Some(sub.bytes(f.codec_config, len)?);
                    finish_exact_sub(sub)?;
                } else if hdr.box_type == FourCC::BTRT && btrt.is_none() {
                    let parsed = sub.scope(f.btrt, BitRateBox::decode_wire)?;
                    finish_exact_sub(sub)?;
                    btrt = Some(parsed);
                } else if hdr.box_type == FourCC::SRAT {
                    audio.read_srat(sub)?;
                } else if hdr.box_type == FourCC::CHNL && chnl.is_none() {
                    let parsed = sub.scope(f.chnl, ChannelLayoutBox::decode_wire)?;
                    finish_exact_sub(sub)?;
                    chnl = Some(parsed);
                } else {
                    sub.advance(f.unknown_box, sub.remaining())?;
                }
                Ok(())
            })?;
            let record = record.ok_or(Mp4FormatError::MissingRequiredBox {
                parent: format,
                child: record_type,
            })?;
            return Ok(if format == FourCC::EC_3 {
                Self::Eac3 {
                    audio,
                    dec3: record,
                    btrt,
                    chnl,
                }
            } else if format == FourCC::AC_3 {
                Self::Ac3 {
                    audio,
                    dac3: record,
                    btrt,
                    chnl,
                }
            } else {
                Self::Opus {
                    audio,
                    dops: record,
                    btrt,
                    chnl,
                }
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
            | Self::Av1 { visual, .. }
            | Self::Vp8 { visual, .. }
            | Self::Vp9 { visual, .. }
            | Self::Encrypted {
                visual: Some(visual),
                ..
            } => visual.data_reference_index,
            Self::Mp4a { audio, .. }
            | Self::Opus { audio, .. }
            | Self::Ac3 { audio, .. }
            | Self::Eac3 { audio, .. }
            | Self::Encrypted {
                audio: Some(audio), ..
            } => audio.data_reference_index,
            Self::Unknown {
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
            Self::Av1 { av1c, .. } => Some(av1c),
            Self::Vp8 { vpcc, .. } | Self::Vp9 { vpcc, .. } => Some(vpcc),
            Self::Mp4a { esds, .. } => esds
                .es_descriptor
                .decoder_config
                .as_ref()?
                .decoder_specific_info
                .as_ref(),
            Self::Opus { dops, .. } => Some(dops),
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
            Self::Av1 { .. } => FourCC::AV01,
            Self::Vp8 { .. } => FourCC::VP08,
            Self::Vp9 { .. } => FourCC::VP09,
            Self::Mp4a { .. } => FourCC::MP4A,
            Self::Opus { .. } => FourCC::OPUS,
            Self::Ac3 { .. } => FourCC::AC_3,
            Self::Encrypted { format, .. } | Self::Unknown { format, .. } => *format,
        }
    }

    fn audio_header(&self) -> Option<&AudioSampleEntryHeader> {
        match self {
            Self::Mp4a { audio, .. } | Self::Ac3 { audio, .. } | Self::Opus { audio, .. } => {
                Some(audio)
            }
            Self::Encrypted { audio, .. } => audio.as_ref(),
            _ => None,
        }
    }

    fn encode_entry_box(&self) -> Mp4FormatResult<Bytes> {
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
                audio.encode_with_rate(&mut w)?;
                let esds_box = encode_box(FourCC::ESDS, esds)?;
                w.write_slice(&esds_box);
                if let Some(b) = btrt {
                    w.write_slice(&encode_box(FourCC::BTRT, b)?);
                }
                if let Some(ch) = chnl {
                    w.write_slice(&encode_box(FourCC::CHNL, ch)?);
                }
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
                audio.encode_with_rate(&mut w)?;
                w.write_slice(&encode_raw_box(record_type, record)?);
                if let Some(b) = btrt {
                    w.write_slice(&encode_box(FourCC::BTRT, b)?);
                }
                if let Some(ch) = chnl {
                    w.write_slice(&encode_box(FourCC::CHNL, ch)?);
                }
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
                    a.encode_with_rate(&mut w)?;
                }
                w.write_slice(&encode_box(FourCC::SINF, sinf)?);
                for raw in children {
                    w.write_slice(&raw.encode_to_bytes()?);
                }
            }
            Self::Unknown { payload, .. } => {
                body.extend_from_slice(payload);
            }
        }
        encode_raw_box(self.format(), &body)
    }
}

fn audio_record_type(format: FourCC) -> Option<FourCC> {
    match format {
        FourCC::AC_3 => Some(FourCC::DAC3),
        FourCC::EC_3 => Some(FourCC::DEC3),
        FourCC::OPUS => Some(FourCC::DOPS),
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
    QuickTime(&'a mut QuickTimeImageDescription),
}

#[derive(Default)]
struct VisualChildren {
    record: Option<Bytes>,
    pasp: Option<PixelAspectRatioBox>,
    btrt: Option<BitRateBox>,
    visual_ext: VisualSampleExtensions,
}

impl VisualChildren {
    fn read(
        &mut self,
        c: &mut impl ByteCursor,
        parent: FourCC,
        mut entry: VisualEntry<'_>,
    ) -> Mp4FormatResult<()> {
        let f = &SampleEntry::F;
        let terminator =
            matches!(entry, VisualEntry::QuickTime(_)).then_some((parent, f.terminator));
        let terminated = decode_atom_list(
            c,
            f.child_box,
            f.box_header,
            f.box_payload,
            terminator,
            |hdr, sub| {
                let t = hdr.box_type;
                if let VisualEntry::Record(kind) = &entry
                    && t == *kind
                    && self.record.is_none()
                {
                    self.record = Some(sub.remaining_bytes(f.codec_config));
                } else if t == FourCC::PASP && self.pasp.is_none() {
                    let parsed = sub.scope(f.pasp, PixelAspectRatioBox::decode_wire)?;
                    finish_exact_sub(sub)?;
                    self.pasp = Some(parsed);
                } else if t == FourCC::BTRT && self.btrt.is_none() {
                    let parsed = sub.scope(f.btrt, BitRateBox::decode_wire)?;
                    finish_exact_sub(sub)?;
                    self.btrt = Some(parsed);
                } else if t == FourCC::COLR && self.visual_ext.colr.is_none() {
                    let parsed = sub.scope(f.colr, ColourInformationBox::decode_wire)?;
                    finish_exact_sub(sub)?;
                    self.visual_ext.colr = Some(parsed);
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
#[wire(name = "stsd", spec = media_standards::ISO_14496_12_2022, syntax = "8.5.2")]
#[wire_transient(
    entry_count,
    doc = "Declared number of sample descriptions following the count.",
    unit = "entries"
)]
#[wire_scope(
    box_header,
    doc = "Box header of each child sample entry inside `stsd`, whose `box_type` selects the entry format."
)]
#[wire_scope(
    box_payload,
    doc = "Bounded payload of each child sample entry box inside `stsd`."
)]
#[wire_transient(
    extra_entry,
    doc = "Skipped bytes of a child box beyond `entry_count`, or the remainder of a malformed entry kept as an opaque placeholder during movie scanning."
)]
pub struct SampleDescriptionBox {
    /// Version and flags introducing the track's indexed list of sample entry formats.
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
        let full_header = c.scope(f.full_header, FullBoxHeader::decode_wire)?;
        if full_header.version > 1 {
            return Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::STSD,
                version: full_header.version,
            });
        }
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
            let mut header = self.full_header;
            if header.version > 1 {
                return Err(Mp4FormatError::UnsupportedVersion {
                    box_type: FourCC::STSD,
                    version: header.version,
                });
            }
            let mut audio = self.entries.iter().filter_map(SampleEntry::audio_header);
            if audio.clone().any(AudioSampleEntryHeader::is_iso_v1) {
                header.version = 1;
            }
            if header.version == 1 && audio.any(|entry| entry.quicktime.is_some()) {
                return Err(Mp4FormatError::InvalidField {
                    box_type: FourCC::STSD,
                    field: "version",
                    reason: "QuickTime sound descriptions require stsd version 0".to_owned(),
                });
            }
            header.encode(writer)?;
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
