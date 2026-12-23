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
#[wire(name = "tref_entry", spec = media_standards::ISO_14496_12_2022, syntax = "8.3.3")]
pub struct TrackReferenceTypeBox {
    #[wire(fourcc)]
    pub reference_type: FourCC,
    pub track_ids: Vec<u32>,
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
        Ok(Self {
            reference_type,
            track_ids,
        })
    }
}

impl WireEncode for TrackReferenceTypeBox {
    type Error = Mp4FormatError;

    fn encode(&self, writer: &mut ByteWriter<'_>) -> Result<(), Self::Error> {
        for &id in &self.track_ids {
            writer.write_u32_be(id);
        }
        Ok(())
    }
}

/// `TrackReferenceBox` (`tref`).
#[derive(Debug, Default, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "tref", spec = media_standards::ISO_14496_12_2022, syntax = "8.3.3")]
#[wire_scope(child_box)]
#[wire_scope(box_header)]
#[wire_scope(box_payload)]
pub struct TrackReferenceBox {
    pub references: Vec<TrackReferenceTypeBox>,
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
        Ok(Self { references })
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
        for r in &self.references {
            writer.write_slice(&encode_box(r.reference_type, r)?);
        }
        Ok(())
    }
}
