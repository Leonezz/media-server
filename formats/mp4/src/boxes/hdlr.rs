use bytes::Buf;
use wire_codec::{ByteReader, ByteWriter, WireDecode, WireEncode};

use crate::{errors::Mp4FormatError, fourcc::FourCC, header::FullBoxHeader};

/// ISO/IEC 14496-12 §8.4.3 track handler classification (`hdlr.handler_type`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HandlerType {
    Video,
    Audio,
    Hint,
    Meta,
    Other(FourCC),
}

impl From<FourCC> for HandlerType {
    #[inline]
    fn from(code: FourCC) -> Self {
        if code == FourCC::VIDE {
            Self::Video
        } else if code == FourCC::SOUN {
            Self::Audio
        } else if code == FourCC::HINT {
            Self::Hint
        } else if code == FourCC::META {
            Self::Meta
        } else {
            Self::Other(code)
        }
    }
}

impl From<HandlerType> for FourCC {
    #[inline]
    fn from(value: HandlerType) -> Self {
        match value {
            HandlerType::Video => FourCC::VIDE,
            HandlerType::Audio => FourCC::SOUN,
            HandlerType::Hint => FourCC::HINT,
            HandlerType::Meta => FourCC::META,
            HandlerType::Other(code) => code,
        }
    }
}

/// ISO/IEC 14496-12 §8.4.3 `HandlerBox` (`hdlr` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HandlerBox {
    pub full_header: FullBoxHeader,
    pub handler_type: HandlerType,
    pub name: String,
}

impl HandlerBox {
    pub fn video(name: impl Into<String>) -> Self {
        Self {
            full_header: FullBoxHeader::new(0, 0),
            handler_type: HandlerType::Video,
            name: name.into(),
        }
    }

    pub fn audio(name: impl Into<String>) -> Self {
        Self {
            full_header: FullBoxHeader::new(0, 0),
            handler_type: HandlerType::Audio,
            name: name.into(),
        }
    }
}

impl WireDecode for HandlerBox {
    type Error = Mp4FormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let full_header = FullBoxHeader::decode(reader)?;
        reader.advance(4)?; // pre_defined / component_type
        let handler_type = HandlerType::from(FourCC::new(reader.read_array::<4>()?));
        reader.advance(12)?; // reserved[3]

        let raw_name = reader.read_remaining_bytes();
        // ISOBMFF uses NUL-terminated UTF-8; legacy QuickTime uses length-prefixed Pascal string.
        let name_bytes = if raw_name.last() == Some(&0) {
            let end = raw_name
                .iter()
                .position(|&b| b == 0)
                .unwrap_or(raw_name.len());
            &raw_name[..end]
        } else if !raw_name.is_empty() && usize::from(raw_name[0]) + 1 == raw_name.len() {
            &raw_name[1..]
        } else {
            &raw_name[..]
        };
        let name = String::from_utf8_lossy(name_bytes).into_owned();

        Ok(Self {
            full_header,
            handler_type,
            name,
        })
    }
}

impl WireEncode for HandlerBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.full_header.encode(writer)?;
        writer.write_u32_be(0);
        let code: FourCC = self.handler_type.into();
        writer.write_slice(code.as_bytes());
        writer.write_slice(&[0u8; 12]);
        writer.write_slice(self.name.as_bytes());
        writer.write_u8(0);
        Ok(())
    }
}
