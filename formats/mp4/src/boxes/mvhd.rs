use std::num::NonZeroU32;

use bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode, WireInspect,
    WireSchema,
};

use crate::{errors::Mp4FormatError, fourcc::FourCC, header::FullBoxHeader};

pub const IDENTITY_MATRIX: [i32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];

/// `MovieHeaderBox` (`mvhd` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "mvhd", spec = media_standards::ISO_14496_12_2022, syntax = "8.2.2")]
#[wire_transient(reserved_16)]
#[wire_transient(reserved_64)]
#[wire_transient(pre_defined)]
pub struct MovieHeaderBox {
    pub full_header: FullBoxHeader,
    pub creation_time: u64,
    pub modification_time: u64,
    #[wire(unit = "ticks/s")]
    pub timescale: NonZeroU32,
    #[wire(unit = "ticks")]
    pub duration: u64,
    #[wire(hex)]
    pub rate: i32,
    #[wire(hex)]
    pub volume: i16,
    #[wire(hex)]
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

impl WireInspect for MovieHeaderBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, FullBoxHeader::decode_wire)?;
        let (creation_time, modification_time, timescale, duration) = match full_header.version {
            0 => {
                let ct = u64::from(c.u32_be(f.creation_time)?);
                let mt = u64::from(c.u32_be(f.modification_time)?);
                let ts = c.try_map_u32_be(f.timescale, |raw| {
                    NonZeroU32::new(raw).ok_or_else(|| Mp4FormatError::InvalidField {
                        box_type: FourCC::MVHD,
                        field: "timescale",
                        reason: "mvhd timescale cannot be zero".to_owned(),
                    })
                })?;
                let dur = u64::from(c.u32_be(f.duration)?);
                (ct, mt, ts, dur)
            }
            1 => {
                let ct = c.u64_be(f.creation_time)?;
                let mt = c.u64_be(f.modification_time)?;
                let ts = c.try_map_u32_be(f.timescale, |raw| {
                    NonZeroU32::new(raw).ok_or_else(|| Mp4FormatError::InvalidField {
                        box_type: FourCC::MVHD,
                        field: "timescale",
                        reason: "mvhd timescale cannot be zero".to_owned(),
                    })
                })?;
                let dur = c.u64_be(f.duration)?;
                (ct, mt, ts, dur)
            }
            v => {
                return Err(Mp4FormatError::UnsupportedVersion {
                    box_type: FourCC::MVHD,
                    version: v,
                });
            }
        };
        let rate = c.i32_be(f.rate)?;
        let volume = c.i16_be(f.volume)?;
        c.advance(f.reserved_16, 2)?;
        c.advance(f.reserved_64, 8)?;
        let mut matrix = [0i32; 9];
        for (idx, entry) in matrix.iter_mut().enumerate() {
            *entry = c.i32_be_indexed(f.matrix, idx as u32)?;
        }
        c.advance(f.pre_defined, 24)?;
        let next_track_id = c.u32_be(f.next_track_id)?;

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

impl WireDecode for MovieHeaderBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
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
