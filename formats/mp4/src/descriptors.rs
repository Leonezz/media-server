//! ISO/IEC 14496-14 & 14496-1 MPEG-4 Systems descriptors (`esds`, `ES_Descriptor`,
//! `DecoderConfigDescriptor`, `DecoderSpecificInfo`) used to extract AAC `AudioSpecificConfig`.

use bytes::{Buf, Bytes, BytesMut};
use wire_codec::{ByteReader, ByteWriter, WireDecode, WireEncode};

use crate::{
    errors::{Mp4FormatError, Mp4FormatResult},
    fourcc::FourCC,
    header::FullBoxHeader,
};

/// MPEG-4 Systems descriptor tags (ISO/IEC 14496-1 §7.2.2.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DescriptorTag {
    EsDescr,
    DecoderConfigDescr,
    DecSpecificInfo,
    SlConfigDescr,
    Unknown(u8),
}

impl From<u8> for DescriptorTag {
    #[inline]
    fn from(tag: u8) -> Self {
        match tag {
            0x03 => Self::EsDescr,
            0x04 => Self::DecoderConfigDescr,
            0x05 => Self::DecSpecificInfo,
            0x06 => Self::SlConfigDescr,
            other => Self::Unknown(other),
        }
    }
}

impl From<DescriptorTag> for u8 {
    #[inline]
    fn from(tag: DescriptorTag) -> Self {
        match tag {
            DescriptorTag::EsDescr => 0x03,
            DescriptorTag::DecoderConfigDescr => 0x04,
            DescriptorTag::DecSpecificInfo => 0x05,
            DescriptorTag::SlConfigDescr => 0x06,
            DescriptorTag::Unknown(v) => v,
        }
    }
}

/// MPEG-4 `objectTypeIndication` values (ISO/IEC 14496-1 §7.2.6.6.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ObjectTypeIndication {
    Mpeg4Visual,
    Mpeg4Audio,
    Mpeg2AudioAacMain,
    Mpeg2AudioAacLc,
    Mpeg2AudioAacSsr,
    Mp3,
    Mp3Mpeg1,
    Other(u8),
}

impl ObjectTypeIndication {
    #[inline]
    pub const fn is_aac(self) -> bool {
        matches!(
            self,
            Self::Mpeg4Audio
                | Self::Mpeg2AudioAacMain
                | Self::Mpeg2AudioAacLc
                | Self::Mpeg2AudioAacSsr
        )
    }
}

impl From<u8> for ObjectTypeIndication {
    #[inline]
    fn from(val: u8) -> Self {
        match val {
            0x20 => Self::Mpeg4Visual,
            0x40 => Self::Mpeg4Audio,
            0x66 => Self::Mpeg2AudioAacMain,
            0x67 => Self::Mpeg2AudioAacLc,
            0x68 => Self::Mpeg2AudioAacSsr,
            0x69 => Self::Mp3,
            0x6B => Self::Mp3Mpeg1,
            other => Self::Other(other),
        }
    }
}

impl From<ObjectTypeIndication> for u8 {
    #[inline]
    fn from(val: ObjectTypeIndication) -> Self {
        match val {
            ObjectTypeIndication::Mpeg4Visual => 0x20,
            ObjectTypeIndication::Mpeg4Audio => 0x40,
            ObjectTypeIndication::Mpeg2AudioAacMain => 0x66,
            ObjectTypeIndication::Mpeg2AudioAacLc => 0x67,
            ObjectTypeIndication::Mpeg2AudioAacSsr => 0x68,
            ObjectTypeIndication::Mp3 => 0x69,
            ObjectTypeIndication::Mp3Mpeg1 => 0x6B,
            ObjectTypeIndication::Other(v) => v,
        }
    }
}

/// MPEG-4 `streamType` values (ISO/IEC 14496-1 §7.2.6.6.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StreamType {
    VisualStream,
    AudioStream,
    Other(u8),
}

impl From<u8> for StreamType {
    #[inline]
    fn from(val: u8) -> Self {
        match val {
            0x04 => Self::VisualStream,
            0x05 => Self::AudioStream,
            other => Self::Other(other),
        }
    }
}

impl From<StreamType> for u8 {
    #[inline]
    fn from(val: StreamType) -> Self {
        match val {
            StreamType::VisualStream => 0x04,
            StreamType::AudioStream => 0x05,
            StreamType::Other(v) => v,
        }
    }
}

/// Read an expandable 1..=4-byte big-endian 7-bit-per-byte size field (ISO/IEC 14496-1 §8.3.3).
pub fn read_expandable_size<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Mp4FormatResult<u32> {
    let mut size = 0u32;
    for i in 0..4 {
        let byte = reader.read_u8()?;
        size = (size << 7) | u32::from(byte & 0x7F);
        if (byte & 0x80) == 0 {
            return Ok(size);
        }
        if i == 3 {
            return Err(Mp4FormatError::InvalidDescriptor {
                tag: 0,
                reason: "descriptor size exceeded 4 bytes".to_owned(),
            });
        }
    }
    unreachable!()
}

/// Write an expandable size field using minimal 1..=4 bytes (or 4 bytes if needed).
pub fn write_expandable_size(writer: &mut ByteWriter<'_>, size: u32) -> Mp4FormatResult<()> {
    if size >= (1 << 28) {
        return Err(Mp4FormatError::SizeOverflow("mpeg4 descriptor size"));
    }
    if size < (1 << 7) {
        writer.write_u8(size as u8);
    } else if size < (1 << 14) {
        writer.write_u8(((size >> 7) as u8 & 0x7F) | 0x80);
        writer.write_u8((size as u8) & 0x7F);
    } else if size < (1 << 21) {
        writer.write_u8(((size >> 14) as u8 & 0x7F) | 0x80);
        writer.write_u8(((size >> 7) as u8 & 0x7F) | 0x80);
        writer.write_u8((size as u8) & 0x7F);
    } else {
        writer.write_u8(((size >> 21) as u8 & 0x7F) | 0x80);
        writer.write_u8(((size >> 14) as u8 & 0x7F) | 0x80);
        writer.write_u8(((size >> 7) as u8 & 0x7F) | 0x80);
        writer.write_u8((size as u8) & 0x7F);
    }
    Ok(())
}

fn write_tagged_descriptor(
    writer: &mut ByteWriter<'_>,
    tag: DescriptorTag,
    body: &[u8],
) -> Mp4FormatResult<()> {
    writer.write_u8(tag.into());
    let size = u32::try_from(body.len()).map_err(|_| Mp4FormatError::SizeOverflow("descriptor"))?;
    write_expandable_size(writer, size)?;
    writer.write_slice(body);
    Ok(())
}

/// ISO/IEC 14496-1 §7.2.6.6 `DecoderConfigDescriptor` (tag `0x04`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecoderConfigDescriptor {
    pub object_type_indication: ObjectTypeIndication,
    pub stream_type: StreamType,
    pub up_stream: bool,
    pub buffer_size_db: u32,
    pub max_bitrate: u32,
    pub avg_bitrate: u32,
    /// Raw `DecoderSpecificInfo` (`0x05`) payload bytes (for AAC: `AudioSpecificConfig`).
    pub decoder_specific_info: Option<Bytes>,
}

impl DecoderConfigDescriptor {
    fn decode_body(body: Bytes) -> Mp4FormatResult<Self> {
        let mut reader = ByteReader::from_bytes(body);
        if reader.remaining() < 13 {
            return Err(Mp4FormatError::InvalidDescriptor {
                tag: u8::from(DescriptorTag::DecoderConfigDescr),
                reason: "DecoderConfigDescriptor shorter than 13 bytes".to_owned(),
            });
        }
        let oti = ObjectTypeIndication::from(reader.read_u8()?);
        let stream_flags = reader.read_u8()?;
        let stream_type = StreamType::from((stream_flags >> 2) & 0x3F);
        let up_stream = ((stream_flags >> 1) & 0x01) != 0;
        let buffer_size_db = reader.read_u24_be()?;
        let max_bitrate = reader.read_u32_be()?;
        let avg_bitrate = reader.read_u32_be()?;

        let mut decoder_specific_info = None;
        while reader.has_remaining() {
            let sub_tag = DescriptorTag::from(reader.read_u8()?);
            let sub_len = read_expandable_size(&mut reader)? as usize;
            if reader.remaining() < sub_len {
                return Err(Mp4FormatError::InvalidDescriptor {
                    tag: sub_tag.into(),
                    reason: format!("truncated sub-descriptor (need {sub_len})"),
                });
            }
            let sub_bytes = reader.read_bytes(sub_len)?;
            if sub_tag == DescriptorTag::DecSpecificInfo && decoder_specific_info.is_none() {
                decoder_specific_info = Some(sub_bytes);
            }
        }

        Ok(Self {
            object_type_indication: oti,
            stream_type,
            up_stream,
            buffer_size_db,
            max_bitrate,
            avg_bitrate,
            decoder_specific_info,
        })
    }

    fn encode_body(&self) -> Mp4FormatResult<Bytes> {
        let mut buf = BytesMut::with_capacity(32);
        {
            let mut w = ByteWriter::new(&mut buf);
            w.write_u8(self.object_type_indication.into());
            let stream_flags =
                ((u8::from(self.stream_type) & 0x3F) << 2) | (u8::from(self.up_stream) << 1) | 0x01; // reserved bit = 1 per spec
            w.write_u8(stream_flags);
            w.write_u24_be(self.buffer_size_db & 0x00FF_FFFF)?;
            w.write_u32_be(self.max_bitrate);
            w.write_u32_be(self.avg_bitrate);
            if let Some(dsi) = &self.decoder_specific_info {
                write_tagged_descriptor(&mut w, DescriptorTag::DecSpecificInfo, dsi)?;
            }
        }
        Ok(buf.freeze())
    }
}

/// ISO/IEC 14496-1 §7.2.6.5 `ES_Descriptor` (tag `0x03`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EsDescriptor {
    pub es_id: u16,
    pub stream_dependence_flag: bool,
    pub url_flag: bool,
    pub ocr_stream_flag: bool,
    pub stream_priority: u8,
    pub depends_on_es_id: Option<u16>,
    pub url: Option<String>,
    pub ocr_es_id: Option<u16>,
    pub decoder_config: Option<DecoderConfigDescriptor>,
    pub sl_config_predefined: Option<u8>,
}

impl EsDescriptor {
    fn decode_body(body: Bytes) -> Mp4FormatResult<Self> {
        let mut reader = ByteReader::from_bytes(body);
        if reader.remaining() < 3 {
            return Err(Mp4FormatError::InvalidDescriptor {
                tag: u8::from(DescriptorTag::EsDescr),
                reason: "ES_Descriptor shorter than 3 bytes".to_owned(),
            });
        }
        let es_id = reader.read_u16_be()?;
        let flags = reader.read_u8()?;
        let stream_dependence_flag = (flags & 0x80) != 0;
        let url_flag = (flags & 0x40) != 0;
        let ocr_stream_flag = (flags & 0x20) != 0;
        let stream_priority = flags & 0x1F;

        let depends_on_es_id = if stream_dependence_flag {
            Some(reader.read_u16_be()?)
        } else {
            None
        };
        let url = if url_flag {
            let url_len = usize::from(reader.read_u8()?);
            Some(reader.read_utf8(url_len)?)
        } else {
            None
        };
        let ocr_es_id = if ocr_stream_flag {
            Some(reader.read_u16_be()?)
        } else {
            None
        };

        let mut decoder_config = None;
        let mut sl_config_predefined = None;
        while reader.has_remaining() {
            let sub_tag = DescriptorTag::from(reader.read_u8()?);
            let sub_len = read_expandable_size(&mut reader)? as usize;
            if reader.remaining() < sub_len {
                return Err(Mp4FormatError::InvalidDescriptor {
                    tag: sub_tag.into(),
                    reason: format!("truncated ES sub-descriptor (need {sub_len})"),
                });
            }
            let sub_bytes = reader.read_bytes(sub_len)?;
            match sub_tag {
                DescriptorTag::DecoderConfigDescr if decoder_config.is_none() => {
                    decoder_config = Some(DecoderConfigDescriptor::decode_body(sub_bytes)?);
                }
                DescriptorTag::SlConfigDescr if !sub_bytes.is_empty() => {
                    sl_config_predefined = Some(sub_bytes[0]);
                }
                _ => {}
            }
        }

        Ok(Self {
            es_id,
            stream_dependence_flag,
            url_flag,
            ocr_stream_flag,
            stream_priority,
            depends_on_es_id,
            url,
            ocr_es_id,
            decoder_config,
            sl_config_predefined,
        })
    }

    fn encode_body(&self) -> Mp4FormatResult<Bytes> {
        let mut buf = BytesMut::with_capacity(48);
        {
            let mut w = ByteWriter::new(&mut buf);
            w.write_u16_be(self.es_id);
            let has_dep = self.stream_dependence_flag || self.depends_on_es_id.is_some();
            let has_url = self.url_flag || self.url.is_some();
            let has_ocr = self.ocr_stream_flag || self.ocr_es_id.is_some();
            let flags = (u8::from(has_dep) << 7)
                | (u8::from(has_url) << 6)
                | (u8::from(has_ocr) << 5)
                | (self.stream_priority & 0x1F);
            w.write_u8(flags);
            if has_dep {
                w.write_u16_be(self.depends_on_es_id.unwrap_or(0));
            }
            if has_url {
                let s = self.url.as_deref().unwrap_or("");
                let ulen = u8::try_from(s.len())
                    .map_err(|_| Mp4FormatError::SizeOverflow("ES_Descriptor URL"))?;
                w.write_u8(ulen);
                w.write_slice(s.as_bytes());
            }
            if has_ocr {
                w.write_u16_be(self.ocr_es_id.unwrap_or(0));
            }
            if let Some(dc) = &self.decoder_config {
                let dc_body = dc.encode_body()?;
                write_tagged_descriptor(&mut w, DescriptorTag::DecoderConfigDescr, &dc_body)?;
            }
            if let Some(predef) = self.sl_config_predefined {
                write_tagged_descriptor(&mut w, DescriptorTag::SlConfigDescr, &[predef])?;
            }
        }
        Ok(buf.freeze())
    }
}

/// ISO/IEC 14496-14 §5.6 `ESDBox` (`esds` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EsdsBox {
    pub full_header: FullBoxHeader,
    pub es_descriptor: EsDescriptor,
}

impl EsdsBox {
    /// Construct a standard version-0 `esds` box wrapping `AudioSpecificConfig` bytes for AAC.
    pub fn from_aac_audio_specific_config(es_id: u16, asc: Bytes, avg_bitrate: u32) -> Self {
        Self {
            full_header: FullBoxHeader::new(0, 0),
            es_descriptor: EsDescriptor {
                es_id,
                stream_dependence_flag: false,
                url_flag: false,
                ocr_stream_flag: false,
                stream_priority: 0,
                depends_on_es_id: None,
                url: None,
                ocr_es_id: None,
                decoder_config: Some(DecoderConfigDescriptor {
                    object_type_indication: ObjectTypeIndication::Mpeg4Audio,
                    stream_type: StreamType::AudioStream,
                    up_stream: false,
                    buffer_size_db: 0,
                    max_bitrate: avg_bitrate,
                    avg_bitrate,
                    decoder_specific_info: Some(asc),
                }),
                sl_config_predefined: Some(2),
            },
        }
    }
}

impl WireDecode for EsdsBox {
    type Error = Mp4FormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let full_header = FullBoxHeader::decode(reader)?;
        if full_header.version != 0 {
            return Err(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::ESDS,
                version: full_header.version,
            });
        }
        let raw_tag = reader.read_u8()?;
        let tag = DescriptorTag::from(raw_tag);
        if tag != DescriptorTag::EsDescr {
            return Err(Mp4FormatError::InvalidDescriptor {
                tag: raw_tag,
                reason: "expected ES_Descriptor tag 0x03 at top of esds".to_owned(),
            });
        }
        let len = read_expandable_size(reader)? as usize;
        let body = reader.read_bytes(len)?;
        let es_descriptor = EsDescriptor::decode_body(body)?;
        Ok(Self {
            full_header,
            es_descriptor,
        })
    }
}

impl WireEncode for EsdsBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.full_header.encode(writer)?;
        let body = self.es_descriptor.encode_body()?;
        write_tagged_descriptor(writer, DescriptorTag::EsDescr, &body)
    }
}
