use std::num::NonZeroU32;

use bytes::Buf;
use wire_codec::{ByteReader, ByteWriter, WireDecode, WireEncode};

use crate::{errors::Mp4FormatError, fourcc::FourCC, header::FullBoxHeader};

/// ISO/IEC 14496-12 §8.4.2 `MediaHeaderBox` (`mdhd` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaHeaderBox {
    pub full_header: FullBoxHeader,
    pub creation_time: u64,
    pub modification_time: u64,
    pub timescale: NonZeroU32,
    pub duration: u64,
    /// Unpacked ISO-639-2/T 3-letter language code (`"und"` by default).
    pub language: [u8; 3],
}

impl Default for MediaHeaderBox {
    fn default() -> Self {
        Self {
            full_header: FullBoxHeader::new(0, 0),
            creation_time: 0,
            modification_time: 0,
            timescale: NonZeroU32::new(90_000).expect("non-zero"),
            duration: 0,
            language: *b"und",
        }
    }
}

fn unpack_language(raw: u16) -> [u8; 3] {
    [
        (((raw >> 10) & 0x1F) as u8).saturating_add(0x60),
        (((raw >> 5) & 0x1F) as u8).saturating_add(0x60),
        ((raw & 0x1F) as u8).saturating_add(0x60),
    ]
}

fn pack_language(lang: [u8; 3]) -> u16 {
    let c0 = u16::from(lang[0].saturating_sub(0x60) & 0x1F);
    let c1 = u16::from(lang[1].saturating_sub(0x60) & 0x1F);
    let c2 = u16::from(lang[2].saturating_sub(0x60) & 0x1F);
    (c0 << 10) | (c1 << 5) | c2
}

impl WireDecode for MediaHeaderBox {
    type Error = Mp4FormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let full_header = FullBoxHeader::decode(reader)?;
        let (creation_time, modification_time, raw_timescale, duration) = match full_header.version
        {
            0 => (
                u64::from(reader.read_u32_be()?),
                u64::from(reader.read_u32_be()?),
                reader.read_u32_be()?,
                u64::from(reader.read_u32_be()?),
            ),
            1 => (
                reader.read_u64_be()?,
                reader.read_u64_be()?,
                reader.read_u32_be()?,
                reader.read_u64_be()?,
            ),
            v => {
                return Err(Mp4FormatError::UnsupportedVersion {
                    box_type: FourCC::MDHD,
                    version: v,
                });
            }
        };
        let timescale =
            NonZeroU32::new(raw_timescale).ok_or_else(|| Mp4FormatError::InvalidField {
                box_type: FourCC::MDHD,
                field: "timescale",
                reason: "mdhd timescale cannot be zero".to_owned(),
            })?;
        let language = unpack_language(reader.read_u16_be()?);
        reader.advance(2)?; // pre_defined

        Ok(Self {
            full_header,
            creation_time,
            modification_time,
            timescale,
            duration,
            language,
        })
    }
}

impl WireEncode for MediaHeaderBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.full_header.encode(writer)?;
        match self.full_header.version {
            0 => {
                writer.write_u32_be(self.creation_time as u32);
                writer.write_u32_be(self.modification_time as u32);
                writer.write_u32_be(self.timescale.get());
                writer.write_u32_be(self.duration as u32);
            }
            1 => {
                writer.write_u64_be(self.creation_time);
                writer.write_u64_be(self.modification_time);
                writer.write_u32_be(self.timescale.get());
                writer.write_u64_be(self.duration);
            }
            v => {
                return Err(Mp4FormatError::UnsupportedVersion {
                    box_type: FourCC::MDHD,
                    version: v,
                });
            }
        }
        writer.write_u16_be(pack_language(self.language));
        writer.write_u16_be(0);
        Ok(())
    }
}
