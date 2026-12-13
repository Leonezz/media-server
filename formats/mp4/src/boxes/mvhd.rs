use std::num::NonZeroU32;

use bytes::Buf;
use wire_codec::{ByteReader, ByteWriter, WireDecode, WireEncode};

use crate::{errors::Mp4FormatError, fourcc::FourCC, header::FullBoxHeader};

pub const IDENTITY_MATRIX: [i32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];

/// ISO/IEC 14496-12 §8.2.2 `MovieHeaderBox` (`mvhd` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MovieHeaderBox {
    pub full_header: FullBoxHeader,
    pub creation_time: u64,
    pub modification_time: u64,
    pub timescale: NonZeroU32,
    pub duration: u64,
    pub rate: i32,
    pub volume: i16,
    pub matrix: [i32; 9],
    pub next_track_id: u32,
}

impl Default for MovieHeaderBox {
    fn default() -> Self {
        Self {
            full_header: FullBoxHeader::new(0, 0),
            creation_time: 0,
            modification_time: 0,
            timescale: NonZeroU32::new(1000).expect("non-zero"),
            duration: 0,
            rate: 0x0001_0000,
            volume: 0x0100,
            matrix: IDENTITY_MATRIX,
            next_track_id: 1,
        }
    }
}

impl WireDecode for MovieHeaderBox {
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
                    box_type: FourCC::MVHD,
                    version: v,
                });
            }
        };
        let timescale =
            NonZeroU32::new(raw_timescale).ok_or_else(|| Mp4FormatError::InvalidField {
                box_type: FourCC::MVHD,
                field: "timescale",
                reason: "mvhd timescale cannot be zero".to_owned(),
            })?;
        let rate = reader.read_i32_be()?;
        let volume = reader.read_i16_be()?;
        reader.advance(2)?; // reserved
        reader.advance(8)?; // reserved[2]
        let mut matrix = [0i32; 9];
        for entry in &mut matrix {
            *entry = reader.read_i32_be()?;
        }
        reader.advance(24)?; // pre_defined[6]
        let next_track_id = reader.read_u32_be()?;

        Ok(Self {
            full_header,
            creation_time,
            modification_time,
            timescale,
            duration,
            rate,
            volume,
            matrix,
            next_track_id,
        })
    }
}

impl WireEncode for MovieHeaderBox {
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
                    box_type: FourCC::MVHD,
                    version: v,
                });
            }
        }
        writer.write_i32_be(self.rate);
        writer.write_i16_be(self.volume);
        writer.write_u16_be(0);
        writer.write_u64_be(0);
        for entry in &self.matrix {
            writer.write_i32_be(*entry);
        }
        writer.write_slice(&[0u8; 24]);
        writer.write_u32_be(self.next_track_id);
        Ok(())
    }
}
