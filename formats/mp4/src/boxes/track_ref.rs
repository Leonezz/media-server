use std::collections::HashSet;

use bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode, WireInspect,
    WireInspectWith, WireSchema,
};

use crate::{
    errors::Mp4FormatError,
    fourcc::FourCC,
    header::{decode_child_boxes, encode_box},
};

/// Single reference child inside `TrackReferenceBox` (`tref`), e.g. `cdsc`, `sync`, `dpnd`, `subt`.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "tref_entry", spec = media_standards::ISO_14496_12_2026, syntax = "8.3.3.2")]
pub struct TrackReferenceTypeBox {
    /// Four-character box type from the enclosing child box header naming the reference relation (such as 'cdsc', 'sync', 'dpnd', or 'subt').
    #[wire(fourcc)]
    pub reference_type: FourCC,
    /// Ordered identifiers of the referenced tracks or track groups.
    #[wire(
        constraint = "8.3.3.3",
        note = "Identifiers in this array must be nonzero and unique."
    )]
    pub track_ids: Vec<u32>,
}

impl TrackReferenceTypeBox {
    fn record_id(
        reference_type: FourCC,
        seen: &mut HashSet<u32>,
        id: u32,
    ) -> Result<(), Mp4FormatError> {
        if id == 0 || !seen.insert(id) {
            return Err(Mp4FormatError::InvalidField {
                box_type: reference_type,
                field: "track_ids",
                reason: format!("zero or repeated reference identifier {id}"),
            });
        }
        Ok(())
    }
}

impl WireInspectWith<FourCC> for TrackReferenceTypeBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        c: &mut C,
        reference_type: FourCC,
    ) -> Result<Self, Self::Error> {
        let f = &Self::F;
        if !c.remaining().is_multiple_of(4) {
            return Err(Mp4FormatError::InvalidField {
                box_type: reference_type,
                field: "track_ids",
                reason: "trailing non-4-byte-aligned track IDs".to_owned(),
            });
        }
        let mut track_ids = Vec::with_capacity(c.remaining() / 4);
        let mut seen = HashSet::new();
        let mut idx = 0u32;
        while c.has_remaining() {
            let id = c.u32_be_indexed(f.track_ids, idx)?;
            Self::record_id(reference_type, &mut seen, id)
                .map_err(|e| c.field_error(f.track_ids, e))?;
            track_ids.push(id);
            idx = idx.saturating_add(1);
        }
        Ok(Self {
            reference_type,
            track_ids,
        })
    }
}

impl WireEncode for TrackReferenceTypeBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        let mut seen = HashSet::new();
        for &id in &self.track_ids {
            Self::record_id(self.reference_type, &mut seen, id)?;
        }
        for &id in &self.track_ids {
            writer.write_u32_be(id);
        }
        Ok(())
    }
}

/// `TrackReferenceBox` (`tref`).
#[derive(Debug, Default, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "tref", spec = media_standards::ISO_14496_12_2026, syntax = "8.3.3.2")]
#[wire_scope(
    child_box,
    doc = "Indexed track reference child box entry within tref."
)]
#[wire_scope(
    box_header,
    doc = "Header of the current track reference child box, whose box_type names the reference relation."
)]
#[wire_scope(
    box_payload,
    doc = "Bounded payload bytes of the current track reference child box."
)]
pub struct TrackReferenceBox {
    /// Indexed parsed track reference boxes linking this track to other track IDs.
    pub references: Vec<TrackReferenceTypeBox>,
}

impl TrackReferenceBox {
    fn validate_types(&self) -> Result<(), Mp4FormatError> {
        let mut seen = HashSet::new();
        for entry in &self.references {
            if !seen.insert(entry.reference_type) {
                return Err(Mp4FormatError::InvalidField {
                    box_type: FourCC::TREF,
                    field: "references",
                    reason: format!("repeated reference type {}", entry.reference_type),
                });
            }
        }
        Ok(())
    }
}

impl WireInspect for TrackReferenceBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        let f = &Self::F;
        let mut references = Vec::new();
        decode_child_boxes(c, f.child_box, f.box_header, f.box_payload, |hdr, sub| {
            let idx = references.len() as u32;
            let entry = sub.scope_indexed(f.references, idx, |sc| {
                TrackReferenceTypeBox::decode_wire_with(sc, hdr.box_type)
            })?;
            references.push(entry);
            Ok(())
        })?;
        let result = Self { references };
        result.validate_types()?;
        Ok(result)
    }
}

impl WireDecode for TrackReferenceBox {
    type Error = Mp4FormatError;

    #[inline]
    fn decode<B: Buf + Clone>(reader: &mut ByteReader<B>) -> Result<Self, Self::Error> {
        Self::decode_wire(reader)
    }
}

impl WireEncode for TrackReferenceBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.validate_types()?;
        writer.transaction(|w| {
            for r in &self.references {
                w.write_slice(&encode_box(r.reference_type, r)?);
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use bytes::{Bytes, BytesMut};
    use wire_codec::{BitHit, NodeStatus, SyntaxValue};

    use super::*;

    #[test]
    fn tref_marks_the_repeated_id_in_its_bounded_child() {
        let raw = Bytes::from_static(b"\0\0\0\x10cdsc\0\0\0\x01\0\0\0\x01\0\0\0\x0csync\0\0\0\x02");
        for input in [raw.slice(..16), raw] {
            let mut plain = ByteReader::new(input.clone());
            let (report, suffix) = TrackReferenceBox::inspect_prefix(input.clone());
            for result in [report.parsed, TrackReferenceBox::decode(&mut plain)] {
                assert!(matches!(
                    result,
                    Err(Mp4FormatError::InvalidField {
                        box_type: FourCC::CDSC,
                        field: "track_ids",
                        ..
                    })
                ));
            }
            assert_eq!(suffix, input.slice(16..));
            assert_eq!(plain.read_remaining_bytes(), suffix);
            let tree = report.tree;
            let first = tree
                .find_by_path("child_box[0].box_payload.references[0].track_ids[0]")
                .unwrap();
            assert_eq!(first.status, NodeStatus::Ok);
            let node = tree
                .find_by_path("child_box[0].box_payload.references[0].track_ids[1]")
                .unwrap();
            assert_eq!(node.status, NodeStatus::Invalid);
            assert_eq!(node.value, SyntaxValue::UInt(1));
            assert_eq!(node.span.byte_range(), 12..16);
            assert_eq!(tree.node_at_bit(node.span.start), BitHit::Node(node.id));
            assert_eq!(tree.diagnostics[0].node_id, node.id);
            assert_eq!(tree.diagnostics[0].span, node.span);
        }
    }

    #[test]
    fn tref_checks_identifiers_per_type_and_never_serializes_a_partial_list() {
        for (raw, field) in [
            (b"\0\0\0\x0ccdsc\0\0\0\0".as_slice(), "track_ids"),
            (b"\0\0\0\x10cdsc\0\0\0\x01\0\0\0\x01", "track_ids"),
            (
                b"\0\0\0\x0ccdsc\0\0\0\x01\0\0\0\x0ccdsc\0\0\0\x02",
                "references",
            ),
        ] {
            let report = TrackReferenceBox::inspect_slice(raw);
            for error in [
                report.parsed.unwrap_err(),
                TrackReferenceBox::decode_exact(raw).unwrap_err(),
            ] {
                assert!(
                    matches!(error, Mp4FormatError::InvalidField { field: actual, .. } if actual == field)
                );
            }
        }
        let raw = b"\0\0\0\x0ccdsc\0\0\0\x01\0\0\0\x0csync\0\0\0\x01";
        let report = TrackReferenceBox::inspect_slice(raw);
        let mut parsed = TrackReferenceBox::decode_exact(raw.as_slice()).unwrap();
        assert_eq!(report.parsed.unwrap(), parsed);
        assert_eq!(parsed.encode_to_bytes().unwrap().as_ref(), raw);
        let id = report
            .tree
            .find_by_path("child_box[1].box_payload.references[1].track_ids[0]")
            .unwrap();
        assert_eq!(id.value, SyntaxValue::UInt(1));
        assert_eq!(id.span.byte_range(), 20..24);
        let mut out = BytesMut::from(&b"prefix"[..]);
        parsed.references[1].track_ids.push(1);
        assert!(matches!(
            parsed.encode(&mut ByteWriter::new(&mut out)),
            Err(Mp4FormatError::InvalidField {
                field: "track_ids",
                ..
            })
        ));
        assert_eq!(out.as_ref(), b"prefix");
    }
}
