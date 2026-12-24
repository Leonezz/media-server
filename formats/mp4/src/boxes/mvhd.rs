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
#[wire_transient(reserved_16, doc = "2-byte reserved zero padding following volume.")]
#[wire_transient(
    reserved_64,
    doc = "8-byte reserved zero padding preceding the transformation matrix."
)]
#[wire_transient(
    pre_defined,
    doc = "24-byte pre-defined zero block between matrix and next_track_id."
)]
pub struct MovieHeaderBox {
    /// FullBox header. Version 0 uses 32-bit and version 1 uses 64-bit timestamps and duration.
    pub full_header: FullBoxHeader,
    /// Movie creation time in seconds since midnight 1904-01-01 UTC (32-bit in version 0, 64-bit in version 1).
    pub creation_time: u64,
    /// Movie last modification time in seconds since midnight 1904-01-01 UTC (32-bit in version 0, 64-bit in version 1).
    pub modification_time: u64,
    /// Nonzero movie clock frequency in ticks per second used by mvhd, tkhd, and elst durations.
    #[wire(unit = "ticks/s")]
    pub timescale: NonZeroU32,
    /// Presentation duration of the longest track in movie timescale ticks (32-bit in version 0, 64-bit in version 1).
    #[wire(unit = "ticks")]
    pub duration: u64,
    /// Preferred playback rate as a signed 16.16 fixed-point value (0x00010000 for 1.0 normal speed).
    #[wire(hex)]
    pub rate: i32,
    /// Preferred playback volume as a signed 8.8 fixed-point value (0x0100 for 1.0 full volume).
    #[wire(hex)]
    pub volume: i16,
    /// Nine 32-bit entries (indexed 0..9) forming the 3x3 video transformation matrix (16.16, last column 2.30 fixed-point).
    #[wire(hex)]
    pub matrix: [i32; 9],
    /// Nonzero integer greater than every track_id currently in the movie, reserved for the next added track.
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
