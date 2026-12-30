use std::collections::HashSet;

use bytes::Buf;
use wire_codec::{
    ByteCursor, ByteReader, ByteWriter, StructSchema, WireDecode, WireEncode, WireInspect,
    WireInspectWith, WireSchema,
};

use crate::{
    boxes::FreeSpaceBox,
    errors::Mp4FormatError,
    fourcc::FourCC,
    header::{decode_list_at, encode_box},
};

const MAX_REFERENCE_BYTES: usize = 64 * 1024 * 1024;
const ID_BYTES: usize = size_of::<u32>();

fn charge(remaining: &mut usize, bytes: usize) -> Result<(), Mp4FormatError> {
    *remaining = remaining
        .checked_sub(size_of::<TrackReferenceTypeBox>())
        .and_then(|left| left.checked_sub(bytes))
        .ok_or(Mp4FormatError::SizeOverflow("expanded track references"))?;
    Ok(())
}

// Strict decoding fails at the violating field. During discovery keep
// every physically present ID, including repeated ones, so later targets
// cannot become independently playable by damaging the first reference.
fn report(
    scan: Option<&mut Option<Mp4FormatError>>,
    error: Mp4FormatError,
) -> Result<(), Mp4FormatError> {
    let Some(slot) = scan else { return Err(error) };
    slot.get_or_insert(error);
    Ok(())
}

// A UUID box is identified by its full user type, outside the FourCC namespace
// used to detect duplicate reference relations.
enum ChildKind {
    Reference(FourCC),
    FreeSpace,
    Extension,
}

impl From<FourCC> for ChildKind {
    fn from(t: FourCC) -> Self {
        match t {
            FourCC::FREE | FourCC::SKIP => Self::FreeSpace,
            FourCC::UUID => Self::Extension,
            _ => Self::Reference(t),
        }
    }
}

/// Single reference child inside `TrackReferenceBox` (`tref`), e.g. `cdsc`, `sync`, `dpnd`, `subt`.
#[derive(Debug, Clone, PartialEq, Eq, WireSchema)]
#[wire(name = "tref_entry", spec = media_standards::ISO_14496_12_2026, syntax = "8.3.3.2")]
#[wire_transient(
    incomplete_id,
    domain = Opaque,
    doc = "Incomplete final identifier in a damaged reference during discovery."
)]
pub struct TrackReferenceTypeBox {
    /// Four-character box type from the enclosing child box header naming the reference relation (such as 'cdsc', 'sync', 'dpnd', or 'subt').
    #[wire(values = crate::box_type::TrackReferenceType, fourcc)]
    pub reference_type: FourCC,
    /// Ordered identifiers of the referenced tracks or track groups.
    #[wire(
        domain = Identifier,
        constraint = "8.3.3.3",
        note = "Identifiers in this array must be nonzero and unique."
    )]
    pub track_ids: Vec<u32>,
}

impl TrackReferenceTypeBox {
    fn check_type(reference_type: FourCC) -> Result<(), Mp4FormatError> {
        let reason = match ChildKind::from(reference_type) {
            ChildKind::Reference(_) => return Ok(()),
            ChildKind::FreeSpace => format!("{reference_type} is reserved for free space"),
            ChildKind::Extension => format!("{reference_type} identifies a user type extension"),
        };
        Err(Mp4FormatError::InvalidField {
            box_type: FourCC::TREF,
            field: "reference_type",
            reason,
        })
    }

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
        Self::read(c, reference_type, None)
    }
}

impl TrackReferenceTypeBox {
    fn read<C: ByteCursor>(
        c: &mut C,
        reference_type: FourCC,
        mut scan: Option<&mut Option<Mp4FormatError>>,
    ) -> Result<Self, Mp4FormatError> {
        Self::check_type(reference_type)?;
        let f = &Self::F;
        if !c.remaining().is_multiple_of(ID_BYTES) {
            report(
                scan.as_deref_mut(),
                Mp4FormatError::InvalidField {
                    box_type: reference_type,
                    field: "track_ids",
                    reason: "trailing non-4-byte-aligned track IDs".to_owned(),
                },
            )?;
        }
        let mut budget = MAX_REFERENCE_BYTES;
        charge(&mut budget, c.remaining())?;
        let mut track_ids = Vec::with_capacity(c.remaining() / ID_BYTES);
        let mut seen = HashSet::new();
        while c.remaining() >= ID_BYTES {
            let id = c.u32_be_indexed(f.track_ids, track_ids.len() as u32)?;
            if let Err(error) = Self::record_id(reference_type, &mut seen, id) {
                report(scan.as_deref_mut(), c.field_error(f.track_ids, error))?;
            }
            track_ids.push(id);
        }
        if c.has_remaining() {
            c.advance(f.incomplete_id, c.remaining())?;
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
        Self::check_type(self.reference_type)?;
        let mut budget = MAX_REFERENCE_BYTES;
        charge(&mut budget, size_of_val(self.track_ids.as_slice()))?;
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
    doc = "Physical child index within tref, including free space and UUID extensions."
)]
#[wire_scope(
    box_header,
    doc = "Header naming a reference relation, free space box, or UUID extension."
)]
#[wire_transient(
    box_type,
    fourcc,
    values = crate::box_type::TrackReferenceBoxType,
    syntax = "4.2.2",
    doc = "Child FourCC selecting a track reference relation, free space, or an extended UUID header."
)]
#[wire_scope(box_payload, doc = "Bounded payload bytes of the current child box.")]
#[wire_scope(
    free_space,
    syntax = "8.1.2.2",
    semantics = "8.1.2.3",
    doc = "Ignored free or skip box, excluded from reference indexing."
)]
#[wire_opaque(
    uuid_payload,
    syntax = "4.2.2",
    semantics = "4.2.3",
    doc = "Extension payload whose layout is defined by the enclosing user type."
)]
pub struct TrackReferenceBox {
    /// Indexed parsed track reference boxes linking this track to other track IDs.
    #[wire(domain = Structure)]
    pub references: Vec<TrackReferenceTypeBox>,
}

impl TrackReferenceBox {
    fn record_type(
        seen: &mut HashSet<FourCC>,
        reference_type: FourCC,
    ) -> Result<(), Mp4FormatError> {
        if !seen.insert(reference_type) {
            return Err(Mp4FormatError::InvalidField {
                box_type: FourCC::TREF,
                field: "references",
                reason: format!("repeated reference type {reference_type}"),
            });
        }
        Ok(())
    }
}

impl WireInspect for TrackReferenceBox {
    type Error = Mp4FormatError;
    const SCHEMA: &'static StructSchema = &Self::SCHEMA;

    fn decode_wire<C: ByteCursor>(c: &mut C) -> Result<Self, Self::Error> {
        Self::read(c, None)
    }
}

impl TrackReferenceBox {
    pub(super) fn read<C: ByteCursor>(
        c: &mut C,
        mut scan: Option<&mut Option<Mp4FormatError>>,
    ) -> Result<Self, Mp4FormatError> {
        let f = &Self::F;
        let mut references = Vec::new();
        let mut seen = HashSet::new();
        let mut duplicate = None;
        let recovering = scan.is_some();
        let mut budget = MAX_REFERENCE_BYTES;
        decode_list_at(
            c,
            (f.child_box, f.box_header, f.box_payload),
            0,
            None,
            f.box_type,
            |t| {
                if let ChildKind::Reference(t) = ChildKind::from(t)
                    && let Err(error) = Self::record_type(&mut seen, t)
                {
                    report(recovering.then_some(&mut duplicate), error)?;
                }
                Ok(())
            },
            |hdr, sub, _| {
                match ChildKind::from(hdr.box_type) {
                    ChildKind::FreeSpace => {
                        sub.scope(f.free_space, FreeSpaceBox::decode_wire)?;
                    }
                    ChildKind::Extension => sub.advance(f.uuid_payload, sub.remaining())?,
                    ChildKind::Reference(t) => {
                        charge(&mut budget, sub.remaining())?;
                        let idx = references.len() as u32;
                        let entry = sub.scope_indexed(f.references, idx, |sc| {
                            TrackReferenceTypeBox::read(sc, t, scan.as_deref_mut())
                        })?;
                        references.push(entry);
                    }
                }
                Ok(())
            },
        )?;
        if let Some(error) = duplicate {
            report(scan, error)?;
        }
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
        let mut seen = HashSet::new();
        let mut budget = MAX_REFERENCE_BYTES;
        for entry in &self.references {
            charge(&mut budget, size_of_val(entry.track_ids.as_slice()))?;
            TrackReferenceTypeBox::check_type(entry.reference_type)?;
            Self::record_type(&mut seen, entry.reference_type)?;
        }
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
    use wire_codec::{BitHit, BitPos, BitSpan, NodeStatus, SyntaxValue};

    use super::*;

    #[test]
    fn tref_keeps_free_space_on_the_wire_only_and_indexes_real_references() {
        let raw = Bytes::from_static(
            b"\0\0\0\x0cthmb\0\0\0\x02\0\0\0\x0cfree\0\0\0\0\
              \0\0\0\x08free\0\0\0\x01skip\0\0\0\0\0\0\0\x13abc\
              \0\0\0\x09skip\xff\0\0\0\x0csync\0\0\0\x03",
        );
        for input in [raw.slice(..24), raw] {
            let (report, suffix) = TrackReferenceBox::inspect_prefix(input.clone());
            let parsed = report.parsed.unwrap();
            assert!(suffix.is_empty());
            let exact = TrackReferenceBox::inspect_bytes(input.clone())
                .parsed
                .unwrap();
            assert_eq!(
                exact,
                TrackReferenceBox::decode_exact(input.clone()).unwrap()
            );
            assert_eq!(parsed, exact);
            for split in 1..input.len() {
                let (a, b) = input.split_at(split);
                let mut split_input = std::collections::VecDeque::from([b, a].concat());
                split_input.rotate_right(split);
                assert_eq!(split_input.as_slices(), (a, b));
                assert_eq!(
                    TrackReferenceBox::decode_exact(split_input).unwrap(),
                    parsed
                );
            }
            let tree = report.tree;
            assert!(tree.diagnostics.is_empty());
            assert_eq!(parsed.references[0].reference_type, FourCC::new(*b"thmb"));
            assert_eq!(parsed.references[0].track_ids, [2]);
            assert_eq!(tree.root().unwrap().span.byte_range(), 0..input.len());
            for group in tree.nodes.iter().filter(|n| n.value == SyntaxValue::Group) {
                let mut pos = group.span.start;
                for child in tree.nodes.iter().filter(|n| n.parent == Some(group.id)) {
                    assert_eq!(child.span.start, pos, "{}", tree.node_path(child.id));
                    pos = child.span.end;
                }
                assert_eq!(pos, group.span.end, "{}", tree.node_path(group.id));
            }
            for (idx, kind, range) in [
                (1, FourCC::FREE, 20..24),
                (2, FourCC::FREE, 32..32),
                (3, FourCC::SKIP, 48..51),
                (4, FourCC::SKIP, 59..60),
            ] {
                if range.end > input.len() {
                    break;
                }
                let tag = tree
                    .find_by_path(&format!("child_box[{idx}].box_header.box_type"))
                    .unwrap();
                assert_eq!(tag.value, SyntaxValue::UInt(kind.to_be_u32().into()));
                assert_eq!(&input[tag.span.byte_range()], kind.as_bytes());
                let data = tree
                    .find_by_path(&format!("child_box[{idx}].box_payload.free_space.data"))
                    .unwrap();
                assert_eq!(data.span.byte_range(), range);
                assert_eq!(
                    data.value,
                    SyntaxValue::BytesRange {
                        start: range.start as u32,
                        len: range.len() as u32,
                    }
                );
                for byte in range {
                    assert_eq!(
                        tree.node_at_bit(BitPos::from_byte(byte)),
                        BitHit::Node(data.id)
                    );
                }
            }
            if input.len() == 24 {
                assert_eq!(parsed.references.len(), 1);
                assert_eq!(parsed.encode_to_bytes().unwrap(), input.slice(..12));
            } else {
                assert_eq!(parsed.references.len(), 2);
                assert_eq!(parsed.references[1].reference_type, FourCC::SYNC);
                assert_eq!(parsed.references[1].track_ids, [3]);
                let size = tree
                    .find_by_path("child_box[3].box_header.largesize")
                    .unwrap();
                assert_eq!(size.value, SyntaxValue::UInt(19));
                assert_eq!(size.span.byte_range(), 40..48);
                let id = tree
                    .find_by_path("child_box[5].box_payload.references[1].track_ids[0]")
                    .unwrap();
                assert_eq!(id.span.byte_range(), 68..72);
                assert_eq!(tree.node_at_bit(id.span.start), BitHit::Node(id.id));
            }
        }
    }

    const UUID_A: &[u8] = b"\0\0\0\x1cuuid0123456789abcdef\0\0\0\x09";
    const UUID_B: &[u8] = b"\0\0\0\x01uuid\0\0\0\0\0\0\0\x23fedcba9876543210abc";

    #[test]
    fn tref_uuid_payload_need_not_be_an_array_of_track_ids() {
        for raw in [UUID_A, UUID_B] {
            let report = TrackReferenceBox::inspect_slice(raw);
            let parsed = report.parsed.unwrap();
            assert_eq!(parsed, TrackReferenceBox::decode_exact(raw).unwrap());
            assert!(parsed.references.is_empty());
            assert!(report.tree.diagnostics.is_empty());
        }
    }

    #[test]
    fn tref_uuid_extensions_do_not_share_the_reference_namespace() {
        let refs = b"\0\0\0\x0ccdsc\0\0\0\x01\0\0\0\x0czzzz\0\0\0\x02";
        let raw = [UUID_A, UUID_B, refs].concat();
        let report = TrackReferenceBox::inspect_slice(&raw);
        let parsed = report.parsed.unwrap();
        assert_eq!(
            parsed,
            TrackReferenceBox::decode_exact(raw.as_slice()).unwrap()
        );
        assert_eq!(parsed.references.len(), 2);
        assert_eq!(parsed.references[0].reference_type, FourCC::CDSC);
        assert_eq!(parsed.references[0].track_ids, [1]);
        assert_eq!(parsed.references[1].reference_type, FourCC::new(*b"zzzz"));
        assert_eq!(parsed.references[1].track_ids, [2]);
        assert_eq!(parsed.encode_to_bytes().unwrap().as_ref(), refs);
        assert!(report.tree.diagnostics.is_empty());
        for (i, head, user_type, payload) in
            [(0, 0..24, 8..24, 24..28), (1, 28..60, 44..60, 60..63)]
        {
            let node = |path: &str| {
                report
                    .tree
                    .find_by_path(&format!("child_box[{i}].{path}"))
                    .unwrap()
            };
            assert_eq!(node("box_header").span.byte_range(), head);
            assert_eq!(node("box_header.user_type").span.byte_range(), user_type);
            let body = node("box_payload.uuid_payload");
            assert_eq!(body.span.byte_range(), payload.clone());
            assert_eq!(
                body.value,
                SyntaxValue::BytesRange {
                    start: payload.start as u32,
                    len: payload.len() as u32
                }
            );
            assert!(body.is_opaque());
            for byte in payload {
                assert_eq!(
                    report.tree.node_at_bit(BitPos::from_byte(byte)),
                    BitHit::Node(body.id)
                );
            }
        }
        let id = report
            .tree
            .find_by_path("child_box[2].box_payload.references[0].track_ids[0]")
            .unwrap();
        assert_eq!(id.span.byte_range(), 71..75);
    }

    #[test]
    fn tref_uuid_truncation_keeps_the_header_and_uncommitted_payload() {
        let raw = Bytes::from_static(&UUID_B[..UUID_B.len() - 1]);
        let mut plain = ByteReader::new(raw.clone());
        let (report, suffix) = TrackReferenceBox::inspect_prefix(raw);
        for result in [report.parsed, TrackReferenceBox::decode(&mut plain)] {
            assert!(matches!(
                result,
                Err(Mp4FormatError::BoxTruncated {
                    box_type: FourCC::UUID,
                    expected: 3,
                    actual: 2
                })
            ));
        }
        assert_eq!(suffix.as_ref(), b"ab");
        assert_eq!(plain.read_remaining_bytes(), suffix);
        let user = report
            .tree
            .find_by_path("child_box[0].box_header.user_type")
            .unwrap();
        assert_eq!(user.span.byte_range(), 16..32);
        assert!(
            report
                .tree
                .find_by_path("child_box[0].box_payload")
                .is_none()
        );
    }

    #[test]
    fn tref_keeps_structural_types_out_of_typed_references() {
        for reference_type in [FourCC::FREE, FourCC::SKIP, FourCC::UUID] {
            let tref = TrackReferenceBox {
                references: vec![
                    TrackReferenceTypeBox {
                        reference_type: FourCC::CDSC,
                        track_ids: vec![1],
                    },
                    TrackReferenceTypeBox {
                        reference_type,
                        track_ids: vec![2],
                    },
                ],
            };
            let mut out = BytesMut::from(&b"prefix"[..]);
            let input = Bytes::from_static(b"\0\0\0\x02");
            let mut plain = ByteReader::new(input.clone());
            let (report, suffix) =
                TrackReferenceTypeBox::inspect_prefix_with(input.clone(), reference_type);
            for result in [
                tref.encode(&mut ByteWriter::new(&mut out)),
                tref.references[1].encode(&mut ByteWriter::new(&mut out)),
                TrackReferenceTypeBox::decode_wire_with(&mut plain, reference_type).map(|_| ()),
                report.parsed.map(|_| ()),
            ] {
                assert!(
                    matches!(
                        result,
                        Err(Mp4FormatError::InvalidField {
                            box_type: FourCC::TREF,
                            field: "reference_type",
                            ..
                        })
                    ),
                    "{result:?}"
                );
            }
            assert_eq!(out.as_ref(), b"prefix");
            assert_eq!(suffix, input);
            assert_eq!(plain.read_remaining_bytes(), input);
            assert!(report.tree.find_by_path("track_ids[0]").is_none());
        }
    }

    #[test]
    fn tref_repeated_type_marks_the_second_header_before_the_payload() {
        let compact = b"\0\0\0\x0ccdsc".as_slice();
        for (extension, second, index) in [
            (b"".as_slice(), compact, 1),
            (b"".as_slice(), b"\0\0\0\x01cdsc\0\0\0\0\0\0\0\x14", 1),
            (UUID_B, compact, 2),
        ] {
            let tail = b"\0\0\0\x02\0\0\0\x0csync\0\0\0\x03";
            let raw = Bytes::from([b"\0\0\0\x0ccdsc\0\0\0\x01", extension, second, tail].concat());
            let mut plain = ByteReader::new(raw.clone());
            let (report, suffix) = TrackReferenceBox::inspect_prefix(raw.clone());
            for result in [report.parsed, TrackReferenceBox::decode(&mut plain)] {
                assert!(matches!(
                    result,
                    Err(Mp4FormatError::InvalidField {
                        box_type: FourCC::TREF,
                        field: "references",
                        ..
                    })
                ));
            }
            let tree = report.tree;
            let first = tree
                .find_by_path("child_box[0].box_header.box_type")
                .unwrap();
            assert_eq!(first.status, NodeStatus::Ok);
            let node = tree
                .find_by_path(&format!("child_box[{index}].box_header.box_type"))
                .unwrap();
            assert_eq!(node.status, NodeStatus::Invalid);
            assert_eq!(
                node.value,
                SyntaxValue::UInt(FourCC::CDSC.to_be_u32().into())
            );
            let start = 16 + extension.len();
            assert_eq!(node.span, BitSpan::from_byte_range(start, start + 4));
            assert_eq!(&raw[node.span.byte_range()], b"cdsc");
            assert_eq!(node.value_info().unwrap().label, "cdsc");
            assert_eq!(tree.node_at_bit(node.span.start), BitHit::Node(node.id));
            assert_eq!(tree.diagnostics.len(), 1);
            assert_eq!(tree.diagnostics[0].node_id, node.id);
            assert_eq!(tree.diagnostics[0].span, node.span);
            assert_eq!(suffix.as_ref(), tail);
            assert_eq!(plain.read_remaining_bytes(), suffix);
        }
    }

    #[test]
    fn tref_padding_still_requires_a_complete_bounded_child() {
        let input =
            Bytes::from_static(b"\0\0\0\x0cthmb\0\0\0\x02\0\0\0\x01skip\0\0\0\0\0\0\0\x13ab");
        let mut plain = ByteReader::new(input.clone());
        let (report, suffix) = TrackReferenceBox::inspect_prefix(input);
        for result in [report.parsed, TrackReferenceBox::decode(&mut plain)] {
            assert!(matches!(
                result,
                Err(Mp4FormatError::BoxTruncated {
                    box_type: FourCC::SKIP,
                    expected: 3,
                    actual: 2,
                })
            ));
        }
        assert_eq!(suffix.as_ref(), b"ab");
        assert_eq!(plain.read_remaining_bytes(), suffix);
        let first = report.tree.find_by_path("child_box[0]").unwrap();
        assert_eq!(first.status, NodeStatus::Ok);
        assert_eq!(first.span.byte_range(), 0..12);
    }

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
        parsed.references[1].reference_type = FourCC::CDSC;
        assert!(matches!(
            parsed.encode(&mut ByteWriter::new(&mut out)),
            Err(Mp4FormatError::InvalidField {
                field: "references",
                ..
            })
        ));
        assert_eq!(out.as_ref(), b"prefix");
        parsed.references[1].reference_type = FourCC::SYNC;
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
