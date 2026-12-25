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

/// `pasp` (`PixelAspectRatioBox`, ISO/IEC 14496-12 §12.1.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "pasp")]
pub struct PixelAspectRatioBox {
    pub h_spacing: u32,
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

/// `btrt` (`BitRateBox`, ISO/IEC 14496-12 §8.5.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "btrt")]
pub struct BitRateBox {
    #[wire(unit = "bytes")]
    pub buffer_size_db: u32,
    #[wire(unit = "bps")]
    pub max_bitrate: u32,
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

/// Common 78-byte `VisualSampleEntry` header (ISO/IEC 14496-12 §12.1.3).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "visual_sample_entry_header")]
#[wire_transient(reserved_6)]
#[wire_transient(pre_defined_2)]
#[wire_transient(reserved_2)]
#[wire_transient(pre_defined_12)]
#[wire_transient(reserved_4)]
#[wire_transient(pre_defined_trailing)]
pub struct VisualSampleEntryHeader {
    pub data_reference_index: u16,
    #[wire(unit = "px")]
    pub width: u16,
    #[wire(unit = "px")]
    pub height: u16,
    #[wire(hex)]
    pub horiz_resolution: u32,
    #[wire(hex)]
    pub vert_resolution: u32,
    pub frame_count: u16,
    pub compressor_name: [u8; 32],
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

/// `AudioSampleEntry` header (ISO/IEC 14496-12 §12.2.3, plus QuickTime v1/v2 extension skip).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "audio_sample_entry_header")]
#[wire_transient(reserved_6)]
#[wire_transient(revision)]
#[wire_transient(vendor)]
#[wire_transient(pre_defined)]
#[wire_transient(reserved_2)]
#[wire_transient(sample_rate_fixed, hex)]
#[wire_transient(qt_v1_ext)]
#[wire_transient(qt_v2_struct_size)]
#[wire_transient(qt_v2_sample_rate)]
#[wire_transient(qt_v2_channels)]
#[wire_transient(qt_v2_ext)]
#[wire_computed(computed_sample_rate_hz, unit = "Hz")]
pub struct AudioSampleEntryHeader {
    pub data_reference_index: u16,
    pub version: u16,
    pub channel_count: u16,
    #[wire(unit = "bits")]
    pub sample_size: u16,
    /// Sample rate in Hz (for v0/v1: integer part of 16.16 fixed-point; for v2: truncated `f64`).
    #[wire(skip)]
    pub sample_rate_hz: u32,
}

impl AudioSampleEntryHeader {
    pub fn new(channel_count: u16, sample_rate_hz: u32) -> Self {
        Self {
            data_reference_index: 1,
            version: 0,
            channel_count,
            sample_size: 16,
            sample_rate_hz,
        }
    }
}

impl WireInspect for AudioSampleEntryHeader {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        c.advance(f.reserved_6, 6)?;
        let data_reference_index = c.u16_be(f.data_reference_index)?;
        let version = c.u16_be(f.version)?;
        c.advance(f.revision, 2)?;
        c.advance(f.vendor, 4)?;
        let mut channel_count = c.u16_be(f.channel_count)?;
        let sample_size = c.u16_be(f.sample_size)?;
        c.advance(f.pre_defined, 2)?;
        c.advance(f.reserved_2, 2)?;
        let sample_rate_fixed = c.u32_be(f.sample_rate_fixed)?;
        let mut sample_rate_hz = sample_rate_fixed >> 16;

        match version {
            0 => {}
            1 => {
                // QuickTime Sound Sample Description v1 adds 16 bytes before child boxes.
                c.advance(f.qt_v1_ext, 16)?;
            }
            2 => {
                // QuickTime Sound Sample Description v2 adds 36 bytes after offset 28 (total 64B payload).
                let _struct_size = c.u32_be(f.qt_v2_struct_size)?;
                let f64_rate = c.f64_be(f.qt_v2_sample_rate)?;
                let v2_channels = c.u32_be(f.qt_v2_channels)?;
                c.advance(f.qt_v2_ext, 20)?;
                if f64_rate.is_finite() && f64_rate > 0.0 {
                    sample_rate_hz = f64_rate.round() as u32;
                }
                if v2_channels > 0 && v2_channels <= u32::from(u16::MAX) {
                    channel_count = v2_channels as u16;
                }
            }
            other => {
                return Err(Mp4FormatError::InvalidField {
                    box_type: FourCC::MP4A,
                    field: "audio_sample_entry.version",
                    reason: format!("unsupported audio sample entry version {other}"),
                });
            }
        }

        c.computed(f.computed_sample_rate_hz, || {
            (SyntaxValue::UInt(u64::from(sample_rate_hz)), None)
        });

        Ok(Self {
            data_reference_index,
            version,
            channel_count,
            sample_size,
            sample_rate_hz,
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

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_slice(&[0u8; 6]);
        writer.write_u16_be(self.data_reference_index);
        writer.write_u16_be(0); // ISO BMFF v0 canonical encoding
        writer.write_u16_be(0);
        writer.write_u32_be(0);
        writer.write_u16_be(self.channel_count);
        writer.write_u16_be(self.sample_size);
        writer.write_u16_be(0);
        writer.write_u16_be(0);
        writer.write_u32_be(self.sample_rate_hz.saturating_mul(1 << 16));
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
#[wire(name = "sample_entry")]
#[wire_scope(visual)]
#[wire_transient(terminator)]
#[wire_scope(audio)]
#[wire_scope(child_box)]
#[wire_scope(box_header)]
#[wire_scope(box_payload)]
#[wire_transient(codec_config)]
#[wire_scope(pasp)]
#[wire_scope(btrt)]
#[wire_scope(esds)]
#[wire_scope(wave)]
#[wire_scope(colr)]
#[wire_scope(clap)]
#[wire_scope(clli)]
#[wire_scope(mdcv)]
#[wire_scope(fiel)]
#[wire_scope(chnl)]
#[wire_scope(sinf)]
#[wire_transient(enc_child)]
#[wire_transient(unknown_box)]
#[wire_transient(reserved_6)]
#[wire_transient(data_reference_index)]
#[wire_transient(unknown_payload)]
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
        /// The codec library interprets the fields within this range.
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

impl WireInspectWith<FourCC> for SampleEntry {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(c: &mut C, format: FourCC) -> Result<Self, Self::Error> {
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
            let audio = c.scope(f.audio, AudioSampleEntryHeader::decode_wire)?;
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
            let audio = c.scope(f.audio, AudioSampleEntryHeader::decode_wire)?;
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
            let (visual, audio) = if format == FourCC::ENCV {
                (
                    Some(c.scope(f.visual, VisualSampleEntryHeader::decode_wire)?),
                    None,
                )
            } else {
                (
                    None,
                    Some(c.scope(f.audio, AudioSampleEntryHeader::decode_wire)?),
                )
            };
            let mut sinf = None;
            let mut children = Vec::new();
            decode_child_boxes(c, f.child_box, f.box_header, f.box_payload, |hdr, sub| {
                if hdr.box_type == FourCC::SINF && sinf.is_none() {
                    let parsed = sub.scope(f.sinf, ProtectionSchemeInfoBox::decode_wire)?;
                    finish_exact_sub(sub)?;
                    sinf = Some(parsed);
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
                audio.encode(&mut w)?;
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
                audio.encode(&mut w)?;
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

/// ISO/IEC 14496-12 §8.5.2 `SampleDescriptionBox` (`stsd` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "stsd")]
#[wire_transient(entry_count)]
#[wire_scope(box_header)]
#[wire_scope(box_payload)]
#[wire_transient(extra_entry)]
pub struct SampleDescriptionBox {
    pub full_header: FullBoxHeader,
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
                    let parsed =
                        SampleEntry::decode_wire_with(sub, hdr.box_type).and_then(|entry| {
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
            self.full_header.encode(writer)?;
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
