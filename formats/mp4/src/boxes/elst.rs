use bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode, WireInspect,
    WireInspectWith, WireSchema,
};

use crate::{
    errors::{Mp4FormatError, Mp4FormatResult},
    fourcc::FourCC,
    header::FullBoxHeader,
};

/// Single entry inside `EditListBox` (`elst`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, WireSchema)]
#[wire(name = "elst_entry", spec = media_standards::ISO_14496_12_2026, syntax = "8.6.6.2", semantics = "8.6.6.3")]
pub struct EditListEntry {
    /// Edit duration in movie timescale ticks (32-bit in version 0, 64-bit in version 1).
    #[wire(domain = Numeric)]
    pub segment_duration: u64,
    /// Start on the composition timeline in media timescale ticks. A value of -1 marks an empty edit, forbidden in the final entry.
    #[wire(domain = Numeric)]
    pub media_time: i64,
    /// Integer part of the 16.16 playback rate for this edit segment (1 for normal speed, 0 for a dwell on media_time).
    #[wire(domain = Numeric)]
    pub media_rate_integer: i16,
    /// Fractional part of the 16.16 playback rate for this edit segment (0 for integer playback speeds).
    #[wire(domain = Numeric)]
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
#[wire(name = "elst", spec = media_standards::ISO_14496_12_2026, syntax = "8.6.6.2", semantics = "8.6.6.3", constraint = "8.6.6.1")]
#[wire_transient(
    entry_count,
    domain = Numeric,
    doc = "32-bit count of edit list entries (12 bytes each in version 0, 20 bytes each in version 1)."
)]
pub struct EditListBox {
    /// Version 0 uses 32-bit edit duration and media time, version 1 uses 64-bit fields. Flag bit 0 repeats the edit list.
    #[wire(domain = Structure)]
    pub full_header: FullBoxHeader,
    /// Indexed edit list entries (0..entry_count) mapping media time onto the movie presentation timeline.
    #[wire(domain = Structure)]
    pub entries: Vec<EditListEntry>,
}

fn validate_last_edit(entry: &EditListEntry) -> Mp4FormatResult<()> {
    if entry.is_empty() {
        return Err(Mp4FormatError::InvalidField {
            box_type: FourCC::ELST,
            field: "media_time",
            reason: "the last edit cannot be empty".into(),
        });
    }
    Ok(())
}

impl WireInspect for EditListBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let full_header = c.scope(f.full_header, |c| {
            FullBoxHeader::decode_v0_v1(c, FourCC::ELST)
        })?;
        let entry_count = c.u32_be(f.entry_count)? as usize;
        let entry_bytes = if full_header.version == 0 { 12 } else { 20 };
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
                let entry = EditListEntry::decode_wire_with(sc, full_header.version)?;
                if idx as usize + 1 == entry_count {
                    validate_last_edit(&entry)
                        .map_err(|e| sc.field_error(EditListEntry::F.media_time, e))?;
                }
                Ok::<_, Mp4FormatError>(entry)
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
        FullBoxHeader::require_v0_v1(FourCC::ELST, self.full_header.version)?;
        let count = u32::try_from(self.entries.len())
            .map_err(|_| Mp4FormatError::SizeOverflow("elst entry count"))?;
        if let Some(last) = self.entries.last() {
            validate_last_edit(last)?;
        }
        writer.transaction(|writer| {
            self.full_header.encode(writer)?;
            writer.write_u32_be(count);
            for entry in &self.entries {
                if self.full_header.version == 0 {
                    writer.write_u32_be(
                        u32::try_from(entry.segment_duration)
                            .map_err(|_| Mp4FormatError::SizeOverflow("elst v0 edit duration"))?,
                    );
                    writer.write_i32_be(
                        i32::try_from(entry.media_time)
                            .map_err(|_| Mp4FormatError::SizeOverflow("elst v0 media time"))?,
                    );
                } else {
                    writer.write_u64_be(entry.segment_duration);
                    writer.write_i64_be(entry.media_time);
                }
                writer.write_i16_be(entry.media_rate_integer);
                writer.write_i16_be(entry.media_rate_fraction);
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::{Bytes, BytesMut};
    use wire_codec::{BitHit, InspectOptions, NodeStatus, SyntaxValue};

    #[test]
    fn final_empty_edit_marks_the_signed_media_time_even_outside_the_window() {
        for (raw, range) in [
            (
                b"\0\0\0\0\0\0\0\x01\0\0\0\x0a\xff\xff\xff\xff\0\x01\0\0".as_slice(),
                12..16,
            ),
            (
                b"\x01\0\0\0\0\0\0\x01\0\0\0\0\0\0\0\x0a\xff\xff\xff\xff\xff\xff\xff\xff\0\x01\0\0"
                    .as_slice(),
                16..24,
            ),
        ] {
            for limit in [0, 1] {
                let report = EditListBox::inspect_bytes_with_options(
                    Bytes::copy_from_slice(raw),
                    InspectOptions::new().with_table_inline_limit(limit),
                );
                for result in [report.parsed, EditListBox::decode_exact(raw)] {
                    assert!(matches!(
                        result,
                        Err(Mp4FormatError::InvalidField {
                            box_type: FourCC::ELST,
                            field: "media_time",
                            ..
                        })
                    ));
                }
                let node = report.tree.find_by_path("entries[0].media_time").unwrap();
                assert_eq!(node.status, NodeStatus::Invalid);
                assert_eq!(node.span.byte_range(), range);
                assert_eq!(node.value, SyntaxValue::Int(-1));
                assert_eq!(
                    report.tree.node_at_bit(node.span.start),
                    BitHit::Node(node.id)
                );
                assert_eq!(report.tree.diagnostics[0].node_id, node.id);
                assert_eq!(report.tree.diagnostics[0].span, node.span);
            }
        }
    }

    #[test]
    fn a_leading_empty_edit_is_valid_but_a_final_empty_edit_is_not() {
        let mut raw = [
            0, 0, 0, 0, 0, 0, 0, 2, 0, 0, 0, 10, 255, 255, 255, 255, 0, 1, 0, 0, 0, 0, 0, 20, 0, 0,
            0, 0, 0, 1, 0, 0,
        ];
        let report = EditListBox::inspect_slice(&raw);
        let mut edits = report.parsed.unwrap();
        assert_eq!(edits, EditListBox::decode_exact(&raw[..]).unwrap());
        assert!(edits.entries[0].is_empty());
        assert_eq!(edits.encode_to_bytes().unwrap().as_ref(), raw);
        let node = report.tree.find_by_path("entries[0].media_time").unwrap();
        assert_eq!(node.span.byte_range(), 12..16);
        assert_eq!(node.value, SyntaxValue::Int(-1));
        edits.entries[1].media_time = -1;
        raw[24..28].fill(255);
        for result in [
            EditListBox::inspect_slice(&raw).parsed,
            EditListBox::decode_exact(&raw[..]),
        ] {
            assert!(matches!(
                result,
                Err(Mp4FormatError::InvalidField {
                    field: "media_time",
                    ..
                })
            ));
        }
        assert!(matches!(
            edits.encode_to_bytes(),
            Err(Mp4FormatError::InvalidField {
                field: "media_time",
                ..
            })
        ));
    }

    #[test]
    fn elst_v0_rejects_out_of_range_times_without_partial_output() {
        let mut edits = EditListBox {
            full_header: FullBoxHeader::new(0, 0),
            entries: vec![
                EditListEntry {
                    segment_duration: 10,
                    media_time: 0,
                    media_rate_integer: 1,
                    media_rate_fraction: 0
                };
                2
            ],
        };
        for (duration, start) in [(u64::from(u32::MAX) + 1, 0), (10, i64::from(i32::MAX) + 1)] {
            edits.entries[1].segment_duration = duration;
            edits.entries[1].media_time = start;
            let mut output = BytesMut::from(&b"prefix"[..]);
            assert!(matches!(
                edits.encode(&mut ByteWriter::new(&mut output)),
                Err(Mp4FormatError::SizeOverflow(_))
            ));
            assert_eq!(&output[..], b"prefix");
            edits.full_header.version = 1;
            let bytes = edits.encode_to_bytes().unwrap();
            assert_eq!(EditListBox::decode_exact(bytes).unwrap(), edits);
            edits.full_header.version = 0;
        }
    }
}
