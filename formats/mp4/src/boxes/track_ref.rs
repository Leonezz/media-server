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
    fn validate_ids(&self) -> Result<(), Mp4FormatError> {
        let mut seen = HashSet::new();
        for &id in &self.track_ids {
            if id == 0 || !seen.insert(id) {
                return Err(Mp4FormatError::InvalidField {
                    box_type: self.reference_type,
                    field: "track_ids",
                    reason: format!("zero or repeated reference identifier {id}"),
                });
            }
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
        let mut idx = 0u32;
        while c.has_remaining() {
            track_ids.push(c.u32_be_indexed(f.track_ids, idx)?);
            idx = idx.saturating_add(1);
        }
        let reference = Self {
            reference_type,
            track_ids,
        };
        reference.validate_ids()?;
        Ok(reference)
    }
}

impl WireEncode for TrackReferenceTypeBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        self.validate_ids()?;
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
    use bytes::BytesMut;
    use wire_codec::SyntaxValue;

    use super::*;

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
