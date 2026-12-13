use bytes::{Buf, Bytes, BytesMut};
use wire_codec::{ByteReader, ByteWriter, WireDecode, WireEncode};

use crate::{
    descriptors::EsdsBox,
    errors::{Mp4FormatError, Mp4FormatResult},
    fourcc::FourCC,
    header::{FullBoxHeader, encode_box, encode_raw_box, parse_child_boxes},
};

/// `pasp` (`PixelAspectRatioBox`, ISO/IEC 14496-12 §12.1.4).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PixelAspectRatioBox {
    pub h_spacing: u32,
    pub v_spacing: u32,
}

impl WireDecode for PixelAspectRatioBox {
    type Error = Mp4FormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Ok(Self {
            h_spacing: reader.read_u32_be()?,
            v_spacing: reader.read_u32_be()?,
        })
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
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BitRateBox {
    pub buffer_size_db: u32,
    pub max_bitrate: u32,
    pub avg_bitrate: u32,
}

impl WireDecode for BitRateBox {
    type Error = Mp4FormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Ok(Self {
            buffer_size_db: reader.read_u32_be()?,
            max_bitrate: reader.read_u32_be()?,
            avg_bitrate: reader.read_u32_be()?,
        })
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisualSampleEntryHeader {
    pub data_reference_index: u16,
    pub width: u16,
    pub height: u16,
    pub horiz_resolution: u32,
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
}

impl WireDecode for VisualSampleEntryHeader {
    type Error = Mp4FormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        reader.advance(6)?; // reserved[6]
        let data_reference_index = reader.read_u16_be()?;
        reader.advance(2)?; // pre_defined
        reader.advance(2)?; // reserved
        reader.advance(12)?; // pre_defined[3]
        let width = reader.read_u16_be()?;
        let height = reader.read_u16_be()?;
        let horiz_resolution = reader.read_u32_be()?;
        let vert_resolution = reader.read_u32_be()?;
        reader.advance(4)?; // reserved
        let frame_count = reader.read_u16_be()?;
        let compressor_name = reader.read_array::<32>()?;
        let depth = reader.read_u16_be()?;
        reader.advance(2)?; // pre_defined (-1)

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
}

impl WireEncode for VisualSampleEntryHeader {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        writer.write_slice(&[0u8; 6]);
        writer.write_u16_be(self.data_reference_index);
        writer.write_u16_be(0);
        writer.write_u16_be(0);
        writer.write_slice(&[0u8; 12]);
        writer.write_u16_be(self.width);
        writer.write_u16_be(self.height);
        writer.write_u32_be(self.horiz_resolution);
        writer.write_u32_be(self.vert_resolution);
        writer.write_u32_be(0);
        writer.write_u16_be(self.frame_count);
        writer.write_slice(&self.compressor_name);
        writer.write_u16_be(self.depth);
        writer.write_i16_be(-1);
        Ok(())
    }
}

/// `AudioSampleEntry` header (ISO/IEC 14496-12 §12.2.3, plus QuickTime v1/v2 extension skip).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioSampleEntryHeader {
    pub data_reference_index: u16,
    pub version: u16,
    pub channel_count: u16,
    pub sample_size: u16,
    /// Sample rate in Hz (for v0/v1: integer part of 16.16 fixed-point; for v2: truncated `f64`).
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

impl WireDecode for AudioSampleEntryHeader {
    type Error = Mp4FormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        reader.advance(6)?; // reserved[6]
        let data_reference_index = reader.read_u16_be()?;
        let version = reader.read_u16_be()?;
        reader.advance(2)?; // revision
        reader.advance(4)?; // vendor
        let mut channel_count = reader.read_u16_be()?;
        let sample_size = reader.read_u16_be()?;
        reader.advance(2)?; // pre_defined / compression_id
        reader.advance(2)?; // reserved / packet_size
        let sample_rate_fixed = reader.read_u32_be()?;
        let mut sample_rate_hz = sample_rate_fixed >> 16;

        match version {
            0 => {}
            1 => {
                // QuickTime Sound Sample Description v1 adds 16 bytes before child boxes.
                reader.advance(16)?;
            }
            2 => {
                // QuickTime Sound Sample Description v2 adds 36 bytes after offset 28 (total 64B payload).
                let _struct_size = reader.read_u32_be()?;
                let f64_rate = reader.read_f64_be()?;
                let v2_channels = reader.read_u32_be()?;
                reader.advance(20)?; // always7F000000 + constBitsPerChannel + flags + bytesPerPkt + framesPerPkt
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

        Ok(Self {
            data_reference_index,
            version,
            channel_count,
            sample_size,
            sample_rate_hz,
        })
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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

/// Strongly-typed `stsd` Sample Entry (ISO/IEC 14496-12 / -14 / -15, AV1, VPx, Opus).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SampleEntry {
    Avc {
        kind: AvcSampleEntryKind,
        visual: VisualSampleEntryHeader,
        avcc: Bytes,
        pasp: Option<PixelAspectRatioBox>,
        btrt: Option<BitRateBox>,
    },
    Hevc {
        kind: HevcSampleEntryKind,
        visual: VisualSampleEntryHeader,
        hvcc: Bytes,
        pasp: Option<PixelAspectRatioBox>,
        btrt: Option<BitRateBox>,
    },
    Av1 {
        visual: VisualSampleEntryHeader,
        av1c: Bytes,
        pasp: Option<PixelAspectRatioBox>,
        btrt: Option<BitRateBox>,
    },
    Vp8 {
        visual: VisualSampleEntryHeader,
        vpcc: Bytes,
        pasp: Option<PixelAspectRatioBox>,
        btrt: Option<BitRateBox>,
    },
    Vp9 {
        visual: VisualSampleEntryHeader,
        vpcc: Bytes,
        pasp: Option<PixelAspectRatioBox>,
        btrt: Option<BitRateBox>,
    },
    Mp4a {
        audio: AudioSampleEntryHeader,
        esds: EsdsBox,
        btrt: Option<BitRateBox>,
    },
    Opus {
        audio: AudioSampleEntryHeader,
        dops: Bytes,
        btrt: Option<BitRateBox>,
    },
    Unknown {
        format: FourCC,
        data_reference_index: u16,
        payload: Bytes,
    },
}

impl SampleEntry {
    pub fn format(&self) -> FourCC {
        match self {
            Self::Avc { kind, .. } => kind.fourcc(),
            Self::Hevc { kind, .. } => kind.fourcc(),
            Self::Av1 { .. } => FourCC::AV01,
            Self::Vp8 { .. } => FourCC::VP08,
            Self::Vp9 { .. } => FourCC::VP09,
            Self::Mp4a { .. } => FourCC::MP4A,
            Self::Opus { .. } => FourCC::OPUS,
            Self::Unknown { format, .. } => *format,
        }
    }

    fn decode_entry(format: FourCC, payload: Bytes) -> Mp4FormatResult<Self> {
        let mut reader = ByteReader::from_bytes(payload.clone());
        if format == FourCC::AVC1 || format == FourCC::AVC3 {
            let visual = VisualSampleEntryHeader::decode(&mut reader)?;
            let children = parse_child_boxes(reader.read_remaining_bytes())?;
            let (avcc, pasp, btrt) = extract_visual_children(format, FourCC::AVCC, children)?;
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
            });
        }
        if format == FourCC::HVC1 || format == FourCC::HEV1 {
            let visual = VisualSampleEntryHeader::decode(&mut reader)?;
            let children = parse_child_boxes(reader.read_remaining_bytes())?;
            let (hvcc, pasp, btrt) = extract_visual_children(format, FourCC::HVCC, children)?;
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
            });
        }
        if format == FourCC::AV01 {
            let visual = VisualSampleEntryHeader::decode(&mut reader)?;
            let children = parse_child_boxes(reader.read_remaining_bytes())?;
            let (av1c, pasp, btrt) = extract_visual_children(format, FourCC::AV1C, children)?;
            return Ok(Self::Av1 {
                visual,
                av1c,
                pasp,
                btrt,
            });
        }
        if format == FourCC::VP08 || format == FourCC::VP09 {
            let visual = VisualSampleEntryHeader::decode(&mut reader)?;
            let children = parse_child_boxes(reader.read_remaining_bytes())?;
            let (vpcc, pasp, btrt) = extract_visual_children(format, FourCC::VPCC, children)?;
            return Ok(if format == FourCC::VP08 {
                Self::Vp8 {
                    visual,
                    vpcc,
                    pasp,
                    btrt,
                }
            } else {
                Self::Vp9 {
                    visual,
                    vpcc,
                    pasp,
                    btrt,
                }
            });
        }
        if format == FourCC::MP4A {
            let audio = AudioSampleEntryHeader::decode(&mut reader)?;
            let children = parse_child_boxes(reader.read_remaining_bytes())?;
            let mut esds = None;
            let mut btrt = None;
            for child in children {
                if child.header.box_type == FourCC::ESDS && esds.is_none() {
                    esds = Some(EsdsBox::decode_exact(child.payload)?);
                } else if child.header.box_type == FourCC::BTRT && btrt.is_none() {
                    btrt = Some(BitRateBox::decode_exact(child.payload)?);
                }
            }
            let esds = esds.ok_or(Mp4FormatError::MissingRequiredBox {
                parent: FourCC::MP4A,
                child: FourCC::ESDS,
            })?;
            return Ok(Self::Mp4a { audio, esds, btrt });
        }
        if format == FourCC::OPUS {
            let audio = AudioSampleEntryHeader::decode(&mut reader)?;
            let children = parse_child_boxes(reader.read_remaining_bytes())?;
            let mut dops = None;
            let mut btrt = None;
            for child in children {
                if child.header.box_type == FourCC::DOPS && dops.is_none() {
                    dops = Some(child.payload);
                } else if child.header.box_type == FourCC::BTRT && btrt.is_none() {
                    btrt = Some(BitRateBox::decode_exact(child.payload)?);
                }
            }
            let dops = dops.ok_or(Mp4FormatError::MissingRequiredBox {
                parent: FourCC::OPUS,
                child: FourCC::DOPS,
            })?;
            return Ok(Self::Opus { audio, dops, btrt });
        }

        let data_reference_index = if payload.len() >= 8 {
            reader.advance(6)?;
            reader.read_u16_be()?
        } else {
            0
        };
        Ok(Self::Unknown {
            format,
            data_reference_index,
            payload,
        })
    }

    fn encode_entry_box(&self) -> Mp4FormatResult<Bytes> {
        let mut body = BytesMut::with_capacity(128);
        match self {
            Self::Avc {
                visual,
                avcc,
                pasp,
                btrt,
                ..
            } => encode_visual_entry(&mut body, visual, FourCC::AVCC, avcc, pasp, btrt)?,
            Self::Hevc {
                visual,
                hvcc,
                pasp,
                btrt,
                ..
            } => encode_visual_entry(&mut body, visual, FourCC::HVCC, hvcc, pasp, btrt)?,
            Self::Av1 {
                visual,
                av1c,
                pasp,
                btrt,
            } => encode_visual_entry(&mut body, visual, FourCC::AV1C, av1c, pasp, btrt)?,
            Self::Vp8 {
                visual,
                vpcc,
                pasp,
                btrt,
            }
            | Self::Vp9 {
                visual,
                vpcc,
                pasp,
                btrt,
            } => encode_visual_entry(&mut body, visual, FourCC::VPCC, vpcc, pasp, btrt)?,
            Self::Mp4a { audio, esds, btrt } => {
                let mut w = ByteWriter::new(&mut body);
                audio.encode(&mut w)?;
                let esds_box = encode_box(FourCC::ESDS, esds)?;
                w.write_slice(&esds_box);
                if let Some(b) = btrt {
                    w.write_slice(&encode_box(FourCC::BTRT, b)?);
                }
            }
            Self::Opus { audio, dops, btrt } => {
                let mut w = ByteWriter::new(&mut body);
                audio.encode(&mut w)?;
                w.write_slice(&encode_raw_box(FourCC::DOPS, dops)?);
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
}

fn encode_visual_entry(
    body: &mut BytesMut,
    visual: &VisualSampleEntryHeader,
    cfg_fourcc: FourCC,
    cfg_bytes: &[u8],
    pasp: &Option<PixelAspectRatioBox>,
    btrt: &Option<BitRateBox>,
) -> Mp4FormatResult<()> {
    let mut w = ByteWriter::new(body);
    visual.encode(&mut w)?;
    w.write_slice(&encode_raw_box(cfg_fourcc, cfg_bytes)?);
    if let Some(p) = pasp {
        w.write_slice(&encode_box(FourCC::PASP, p)?);
    }
    if let Some(b) = btrt {
        w.write_slice(&encode_box(FourCC::BTRT, b)?);
    }
    Ok(())
}

fn extract_visual_children(
    parent: FourCC,
    cfg_fourcc: FourCC,
    children: Vec<crate::header::RawBox>,
) -> Mp4FormatResult<(Bytes, Option<PixelAspectRatioBox>, Option<BitRateBox>)> {
    let mut cfg = None;
    let mut pasp = None;
    let mut btrt = None;
    for child in children {
        if child.header.box_type == cfg_fourcc && cfg.is_none() {
            cfg = Some(child.payload);
        } else if child.header.box_type == FourCC::PASP && pasp.is_none() {
            pasp = Some(PixelAspectRatioBox::decode_exact(child.payload)?);
        } else if child.header.box_type == FourCC::BTRT && btrt.is_none() {
            btrt = Some(BitRateBox::decode_exact(child.payload)?);
        }
    }
    let cfg = cfg.ok_or(Mp4FormatError::MissingRequiredBox {
        parent,
        child: cfg_fourcc,
    })?;
    Ok((cfg, pasp, btrt))
}

/// ISO/IEC 14496-12 §8.5.2 `SampleDescriptionBox` (`stsd` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SampleDescriptionBox {
    pub full_header: FullBoxHeader,
    pub entries: Vec<SampleEntry>,
}

impl WireDecode for SampleDescriptionBox {
    type Error = Mp4FormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let full_header = FullBoxHeader::decode(reader)?;
        let entry_count = reader.read_u32_be()? as usize;
        let child_boxes = parse_child_boxes(reader.read_remaining_bytes())?;
        if child_boxes.len() < entry_count {
            return Err(Mp4FormatError::BoxTruncated {
                box_type: FourCC::STSD,
                expected: entry_count as u64,
                actual: child_boxes.len() as u64,
            });
        }
        let mut entries = Vec::with_capacity(entry_count);
        for raw in child_boxes.into_iter().take(entry_count) {
            entries.push(SampleEntry::decode_entry(raw.header.box_type, raw.payload)?);
        }
        Ok(Self {
            full_header,
            entries,
        })
    }
}

impl WireEncode for SampleDescriptionBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.full_header.encode(writer)?;
        let count = u32::try_from(self.entries.len())
            .map_err(|_| Mp4FormatError::SizeOverflow("stsd entry count"))?;
        writer.write_u32_be(count);
        for entry in &self.entries {
            writer.write_slice(&entry.encode_entry_box()?);
        }
        Ok(())
    }
}
