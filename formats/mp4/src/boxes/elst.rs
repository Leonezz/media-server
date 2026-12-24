use bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode, WireInspect,
    WireInspectWith, WireSchema,
};

use crate::{errors::Mp4FormatError, fourcc::FourCC, header::FullBoxHeader};

/// Single entry inside `EditListBox` (`elst`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "elst_entry", spec = media_standards::ISO_14496_12_2022, syntax = "8.6.6")]
pub struct EditListEntry {
    /// Duration of this edit segment in the movie timescale (32-bit in version 0, 64-bit in version 1).
    pub segment_duration: u64,
    /// Track media start time in track timescale, or `-1` for an empty edit (pause/delay).
    pub media_time: i64,
    /// Integer part of the 16.16 playback rate for this edit segment (1 for normal speed, 0 for a dwell on media_time).
    pub media_rate_integer: i16,
    /// Fractional part of the 16.16 playback rate for this edit segment (0 for integer playback speeds).
    pub media_rate_fraction: i16,
}

impl EditListEntry {
    #[inline]
    pub const fn is_empty(&self) -> bool {
        self.media_time == -1
    }
}

impl WireInspectWith<u8> for EditListEntry {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(c: &mut C, version: u8) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let (segment_duration, media_time) = match version {
            0 => (
                u64::from(c.u32_be(f.segment_duration)?),
                i64::from(c.i32_be(f.media_time)?),
            ),
            1 => (c.u64_be(f.segment_duration)?, c.i64_be(f.media_time)?),
            v => {
                return Err(Mp4FormatError::UnsupportedVersion {
                    box_type: FourCC::ELST,
                    version: v,
                });
            }
        };
        let media_rate_integer = c.i16_be(f.media_rate_integer)?;
        let media_rate_fraction = c.i16_be(f.media_rate_fraction)?;
        Ok(Self {
            segment_duration,
            media_time,
            media_rate_integer,
            media_rate_fraction,
        })
    }
}

/// `EditListBox` (`elst` FullBox payload).
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "elst", spec = media_standards::ISO_14496_12_2022, syntax = "8.6.6")]
#[wire_transient(
    entry_count,
    doc = "32-bit count of edit list entries (12 bytes each in version 0, 20 bytes each in version 1)."
)]
pub struct EditListBox {
    /// FullBox header. Version 0 uses 32-bit and version 1 uses 64-bit segment_duration and media_time.
    pub full_header: FullBoxHeader,
    /// Indexed edit list entries (0..entry_count) mapping media time onto the movie presentation timeline.
    pub entries: Vec<EditListEntry>,
}

impl WireInspect for EditListBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, FullBoxHeader::decode_wire)?;
        let entry_count = c.u32_be(f.entry_count)? as usize;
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
        if c.remaining() < expected {
            return Err(Mp4FormatError::BoxTruncated {
                box_type: FourCC::ELST,
                expected: expected as u64,
                actual: c.remaining() as u64,
            });
        }

        let entries = c.table_entries(f.entries, entry_count, |ec, idx| {
            ec.scope_indexed(f.entries, idx, |sc| {
                EditListEntry::decode_wire_with(sc, full_header.version)
            })
        })?;

        Ok(Self {
            full_header,
            entries,
        })
    }
}

impl WireDecode for EditListBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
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
