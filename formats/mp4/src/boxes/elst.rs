use bytes::Buf;
use wire_codec::{ByteReader, ByteWriter, WireDecode, WireEncode};

use crate::{errors::Mp4FormatError, fourcc::FourCC, header::FullBoxHeader};

/// Single entry inside `EditListBox` (`elst`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EditListEntry {
    pub segment_duration: u64,
    /// Track media start time in track timescale, or `-1` for an empty edit (pause/delay).
    pub media_time: i64,
    pub media_rate_integer: i16,
    pub media_rate_fraction: i16,
}

impl EditListEntry {
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.media_time == -1
    }
}

/// ISO/IEC 14496-12 §8.6.6 `EditListBox` (`elst` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EditListBox {
    pub full_header: FullBoxHeader,
    pub entries: Vec<EditListEntry>,
}

impl WireDecode for EditListBox {
    type Error = Mp4FormatError;

    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        let full_header = FullBoxHeader::decode(reader)?;
        let entry_count = reader.read_u32_be()? as usize;
        let entry_bytes = match full_header.version {
            0 => 12usize,
            1 => 20usize,
            v => {
                return Err(Mp4FormatError::UnsupportedVersion {
                    box_type: FourCC::ELST,
                    version: v,
                });
            }
        };
        let expected = entry_count
            .checked_mul(entry_bytes)
            .ok_or(Mp4FormatError::SizeOverflow("elst entries"))?;
        if reader.remaining() < expected {
            return Err(Mp4FormatError::BoxTruncated {
                box_type: FourCC::ELST,
                expected: expected as u64,
                actual: reader.remaining() as u64,
            });
        }

        let mut entries = Vec::with_capacity(entry_count);
        for _ in 0..entry_count {
            let (segment_duration, media_time) = if full_header.version == 0 {
                (
                    u64::from(reader.read_u32_be()?),
                    i64::from(reader.read_i32_be()?),
                )
            } else {
                (reader.read_u64_be()?, reader.read_i64_be()?)
            };
            let media_rate_integer = reader.read_i16_be()?;
            let media_rate_fraction = reader.read_i16_be()?;
            entries.push(EditListEntry {
                segment_duration,
                media_time,
                media_rate_integer,
                media_rate_fraction,
            });
        }

        Ok(Self {
            full_header,
            entries,
        })
    }
}

impl WireEncode for EditListBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.full_header.encode(writer)?;
        let count = u32::try_from(self.entries.len())
            .map_err(|_| Mp4FormatError::SizeOverflow("elst entry count"))?;
        writer.write_u32_be(count);
        for entry in &self.entries {
            match self.full_header.version {
                0 => {
                    writer.write_u32_be(entry.segment_duration as u32);
                    writer.write_i32_be(entry.media_time as i32);
                }
                1 => {
                    writer.write_u64_be(entry.segment_duration);
                    writer.write_i64_be(entry.media_time);
                }
                v => {
                    return Err(Mp4FormatError::UnsupportedVersion {
                        box_type: FourCC::ELST,
                        version: v,
                    });
                }
            }
            writer.write_i16_be(entry.media_rate_integer);
            writer.write_i16_be(entry.media_rate_fraction);
        }
        Ok(())
    }
}
