use bytes::Buf;
use wire_codec::{ByteReader, ByteWriter, WireDecode, WireEncode};

use crate::{
    boxes::mvhd::IDENTITY_MATRIX, errors::Mp4FormatError, fourcc::FourCC, header::FullBoxHeader,
};

/// Flags defined for `tkhd` (ISO/IEC 14496-12 §8.3.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrackHeaderFlags(pub u32);

impl TrackHeaderFlags {
    pub const ENABLED: u32 = 0x0000_0001;
    pub const IN_MOVIE: u32 = 0x0000_0002;
    pub const IN_PREVIEW: u32 = 0x0000_0004;
}

/// ISO/IEC 14496-12 §8.3.2 `TrackHeaderBox` (`tkhd` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackHeaderBox {
    pub full_header: FullBoxHeader,
    pub creation_time: u64,
    pub modification_time: u64,
    pub track_id: u32,
    pub duration: u64,
    pub layer: i16,
    pub alternate_group: i16,
    pub volume: i16,
    pub matrix: [i32; 9],
    /// Fixed-point 16.16 display width.
    pub width_fixed: u32,
    /// Fixed-point 16.16 display height.
    pub height_fixed: u32,
}

impl TrackHeaderBox {
    pub fn default_video(track_id: u32, width: u16, height: u16, duration: u64) -> Self {
        Self {
            full_header: FullBoxHeader::new(
                0,
                TrackHeaderFlags::ENABLED | TrackHeaderFlags::IN_MOVIE,
            ),
            creation_time: 0,
            modification_time: 0,
            track_id,
            duration,
            layer: 0,
            alternate_group: 0,
            volume: 0,
            matrix: IDENTITY_MATRIX,
            width_fixed: u32::from(width) << 16,
            height_fixed: u32::from(height) << 16,
        }
    }

    pub fn default_audio(track_id: u32, duration: u64) -> Self {
        Self {
            full_header: FullBoxHeader::new(
                0,
                TrackHeaderFlags::ENABLED | TrackHeaderFlags::IN_MOVIE,
            ),
            creation_time: 0,
            modification_time: 0,
            track_id,
            duration,
            layer: 0,
            alternate_group: 0,
            volume: 0x0100,
            matrix: IDENTITY_MATRIX,
            width_fixed: 0,
            height_fixed: 0,
        }
    }

    #[inline]
    pub const fn is_enabled(&self) -> bool {
        (self.full_header.flags & TrackHeaderFlags::ENABLED) != 0
    }

    #[inline]
    pub const fn width_px(&self) -> u16 {
        (self.width_fixed >> 16) as u16
    }

    #[inline]
    pub const fn height_px(&self) -> u16 {
        (self.height_fixed >> 16) as u16
    }
}

impl WireDecode for TrackHeaderBox {
    type Error = Mp4FormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let full_header = FullBoxHeader::decode(reader)?;
        let (creation_time, modification_time, track_id, duration) = match full_header.version {
            0 => {
                let c = u64::from(reader.read_u32_be()?);
                let m = u64::from(reader.read_u32_be()?);
                let tid = reader.read_u32_be()?;
                reader.advance(4)?; // reserved
                let dur = u64::from(reader.read_u32_be()?);
                (c, m, tid, dur)
            }
            1 => {
                let c = reader.read_u64_be()?;
                let m = reader.read_u64_be()?;
                let tid = reader.read_u32_be()?;
                reader.advance(4)?; // reserved
                let dur = reader.read_u64_be()?;
                (c, m, tid, dur)
            }
            v => {
                return Err(Mp4FormatError::UnsupportedVersion {
                    box_type: FourCC::TKHD,
                    version: v,
                });
            }
        };
        reader.advance(8)?; // reserved[2]
        let layer = reader.read_i16_be()?;
        let alternate_group = reader.read_i16_be()?;
        let volume = reader.read_i16_be()?;
        reader.advance(2)?; // reserved
        let mut matrix = [0i32; 9];
        for entry in &mut matrix {
            *entry = reader.read_i32_be()?;
        }
        let width_fixed = reader.read_u32_be()?;
        let height_fixed = reader.read_u32_be()?;

        Ok(Self {
            full_header,
            creation_time,
            modification_time,
            track_id,
            duration,
            layer,
            alternate_group,
            volume,
            matrix,
            width_fixed,
            height_fixed,
        })
    }
}

impl WireEncode for TrackHeaderBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.full_header.encode(writer)?;
        match self.full_header.version {
            0 => {
                writer.write_u32_be(self.creation_time as u32);
                writer.write_u32_be(self.modification_time as u32);
                writer.write_u32_be(self.track_id);
                writer.write_u32_be(0);
                writer.write_u32_be(self.duration as u32);
            }
            1 => {
                writer.write_u64_be(self.creation_time);
                writer.write_u64_be(self.modification_time);
                writer.write_u32_be(self.track_id);
                writer.write_u32_be(0);
                writer.write_u64_be(self.duration);
            }
            v => {
                return Err(Mp4FormatError::UnsupportedVersion {
                    box_type: FourCC::TKHD,
                    version: v,
                });
            }
        }
        writer.write_u64_be(0);
        writer.write_i16_be(self.layer);
        writer.write_i16_be(self.alternate_group);
        writer.write_i16_be(self.volume);
        writer.write_u16_be(0);
        for entry in &self.matrix {
            writer.write_i32_be(*entry);
        }
        writer.write_u32_be(self.width_fixed);
        writer.write_u32_be(self.height_fixed);
        Ok(())
    }
}
