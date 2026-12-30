use crate::{
    WireCodecError,
    inspect::{BitCursor, ByteCursor, InspectByteReader, inspect_rbsp},
};

use super::*;

const ROOT_DESC: FieldDescriptor = FieldDescriptor {
    name: "outer",
    rust_name: "outer",
    role: FieldRole::Scope,
    display: DisplayHint::Default,
    unit: None,
    key: "test/outer@1",
    semantics: &crate::Semantics::NONE,
    owner: None,
};
const PAYLOAD_DESC: FieldDescriptor = FieldDescriptor {
    name: "payload",
    rust_name: "payload",
    role: FieldRole::Transient,
    display: DisplayHint::Default,
    unit: Some("bytes"),
    key: "test/payload@1",
    semantics: &crate::Semantics::NONE,
    owner: None,
};
const TAIL_DESC: FieldDescriptor = FieldDescriptor {
    name: "tail",
    rust_name: "tail",
    role: FieldRole::Stored,
    display: DisplayHint::Default,
    unit: None,
    key: "test/tail@1",
    semantics: &crate::Semantics::NONE,
    owner: None,
};
const CHILD_ROOT_DESC: FieldDescriptor = FieldDescriptor {
    name: "inner",
    rust_name: "inner",
    role: FieldRole::Scope,
    display: DisplayHint::Default,
    unit: None,
    key: "test/inner@1",
    semantics: &crate::Semantics::NONE,
    owner: None,
};
const CHILD_FIELD_DESC: FieldDescriptor = FieldDescriptor {
    name: "profile",
    rust_name: "profile",
    role: FieldRole::Stored,
    display: DisplayHint::Default,
    unit: None,
    key: "test/profile@1",
    semantics: &crate::Semantics::NONE,
    owner: None,
};

#[test]
fn rbsp_prefix_preserves_partial_bytes_and_escapes_across_the_boundary() {
    use crate::inspect::{TracedBitSource, inspect_rbsp_prefix};

    let root = ScopeSpec::from_static(&ROOT_DESC);
    let field = FieldSpec::from_static(&CHILD_FIELD_DESC);
    let bytes = &[0, 0, 3, 0, 0, 3, 1];
    for bits in [27, 32] {
        let (report, mut next) = inspect_rbsp_prefix(root, bytes, |r| r.bits(field, bits));
        assert_eq!(report.parsed.unwrap(), 0);
        let child = report.tree.find_by_path("profile").unwrap();
        assert_eq!(child.span.effective_bits, bits);
        assert_eq!(next.wire_pos(0), child.span.end);
        assert_eq!(report.tree.ebsp_escapes, [2]);
        assert_eq!(next.bits(field, 40 - bits).unwrap(), 1);
        assert_eq!(next.wire_pos(0), BitPos::new(7, 0));
        assert_eq!(next.logical_bits_read(), 40);
        let mut skipped = vec![];
        next.flush_escapes(0, &mut skipped);
        assert_eq!(skipped, [5]);
    }

    let (report, next) = inspect_rbsp_prefix(root, bytes, |r| r.bits(field, 41));
    assert!(matches!(
        report.parsed,
        Err(WireCodecError::UnexpectedEof { .. })
    ));
    assert_eq!(next.wire_pos(0), BitPos::new(7, 0));
    assert_eq!(report.tree.ebsp_escapes, [2, 5]);
    assert_eq!(report.tree.diagnostics[0].span.effective_bits, 40);
}

#[test]
fn mounting_an_entire_rbsp_accounts_for_escapes_in_the_matching_blob_once() {
    let field = FieldSpec::from_static(&PAYLOAD_DESC);
    let root = ScopeSpec::from_static(&ROOT_DESC);
    let inner = ScopeSpec::from_static(&CHILD_ROOT_DESC);
    let bytes = Bytes::from_static(&[0xff, 0, 0, 3, 0, 0, 3, 1]);
    for entire in [true, false] {
        let mut reader = InspectByteReader::new_root(root, bytes.clone());
        if entire {
            reader.u8(FieldSpec::from_static(&TAIL_DESC)).unwrap();
        }
        reader.remaining_bytes(field);
        for _ in 0..2 {
            let report = inspect_rbsp(inner, &bytes[1..], |bits| bits.bits(field, 40));
            assert_eq!(report.parsed.unwrap(), 1);
            reader.mount_subtree_here(1, report.tree);
        }
        let tree = reader.finish_exact(Ok::<_, WireCodecError>(())).tree;
        assert_eq!(tree.ebsp_escapes, [3, 6]);
        assert_eq!(tree.root().unwrap().span.effective_bits, 48);
        let raw = tree.find_by_path("payload").unwrap();
        assert_eq!(raw.span.effective_bits, if entire { 40 } else { 64 });
        if entire {
            assert_eq!(raw.span, tree.find_by_path("inner").unwrap().span);
            assert_eq!(raw.value, SyntaxValue::BytesRange { start: 1, len: 7 });
        }
    }
}

#[test]
fn invalid_byte_mapping_preserves_wire_value_and_diagnostic_when_mounted() {
    let mut reader = InspectByteReader::new_root(
        ScopeSpec::from_static(&CHILD_ROOT_DESC),
        Bytes::from_static(&[0xfe, 0xff]),
    );
    let result = reader.try_map_i16_le(FieldSpec::from_static(&CHILD_FIELD_DESC), |v| {
        assert_eq!(v, -2);
        Err::<(), _>(WireCodecError::InvalidData("negative profile"))
    });
    let report = reader.finish(result);
    assert!(report.parsed.is_err());
    assert_eq!(report.tree.root().unwrap().status, NodeStatus::Invalid);

    let mut parent = InspectByteReader::new_root(
        ScopeSpec::from_static(&ROOT_DESC),
        Bytes::from_static(&[0, 0, 0xfe, 0xff]),
    );
    parent.remaining_bytes(FieldSpec::from_static(&PAYLOAD_DESC));
    parent.mount_subtree_here(2, report.tree);
    let tree = parent.finish(Ok::<_, WireCodecError>(())).tree;
    let profile = tree.find_by_path("inner.profile").unwrap();
    assert_eq!(profile.value, SyntaxValue::Int(-2));
    assert_eq!(profile.status, NodeStatus::Invalid);
    assert_eq!(profile.span, BitSpan::from_byte_range(2, 4));
    assert_eq!(tree.diagnostics.len(), 1);
    assert_eq!(tree.diagnostics[0].node_id, profile.id);
    assert_eq!(tree.diagnostics[0].span, profile.span);
    assert!(tree.diagnostics[0].message.contains("negative profile"));
}

#[test]
fn deferred_validation_only_marks_the_latest_matching_field_in_the_current_scope() {
    let field = FieldSpec::from_static(&PAYLOAD_DESC);
    let report = inspect_rbsp(ScopeSpec::from_static(&ROOT_DESC), &[1, 2, 3], |bits| {
        bits.u8_bits(field, 8)?;
        bits.u8_bits(field, 8)?;
        bits.scope(ScopeSpec::from_static(&CHILD_ROOT_DESC), |inner| {
            inner.u8_bits(field, 8)
        })?;
        Err::<(), _>(bits.field_error(field, WireCodecError::InvalidData("invalid payload")))
    });
    assert!(report.parsed.is_err());
    let fields = report
        .tree
        .nodes
        .iter()
        .filter(|node| node.name() == "payload")
        .collect::<Vec<_>>();
    assert_eq!(fields.len(), 3);
    assert_eq!(fields[0].status, NodeStatus::Ok);
    assert_eq!(fields[1].status, NodeStatus::Invalid);
    assert_eq!(fields[1].value, SyntaxValue::UInt(2));
    assert_eq!(fields[2].status, NodeStatus::Ok);
    assert_eq!(report.tree.diagnostics.len(), 1);
    assert_eq!(report.tree.diagnostics[0].node_id, fields[1].id);
    assert_eq!(report.tree.diagnostics[0].span.byte_range(), 1..2);
}

#[test]
fn truncated_byte_and_rbsp_mappings_skip_conversion_and_report_available_bits() {
    let root = ScopeSpec::from_static(&ROOT_DESC);
    let field = FieldSpec::from_static(&TAIL_DESC);
    let mut reader = InspectByteReader::new_root(root, Bytes::from_static(&[0, 0, 1]));
    let result = reader.try_map_array::<4, (), WireCodecError, _>(field, |_| {
        panic!("truncated array reached mapper")
    });
    let byte_report = reader.finish(result);
    let bit_report = inspect_rbsp(root, &[0, 0, 3, 1], |bits| {
        bits.try_map_bits::<(), WireCodecError, _>(field, 32, |_| {
            panic!("truncated bits reached mapper")
        })
    });
    assert_eq!(bit_report.tree.ebsp_escapes, [2]);
    for (report, end) in [(byte_report, 3), (bit_report, 4)] {
        assert!(matches!(
            report.parsed,
            Err(WireCodecError::UnexpectedEof { .. })
        ));
        assert_eq!(report.tree.root().unwrap().status, NodeStatus::Truncated);
        let tail = report.tree.find_by_path("tail").unwrap();
        assert_eq!(tail.status, NodeStatus::Truncated);
        assert_eq!(tail.value, SyntaxValue::Incomplete);
        assert_eq!(tail.span.byte_range(), 0..end);
        assert_eq!(tail.span.effective_bits, 24);
        assert_eq!(report.tree.diagnostics.len(), 1);
        assert_eq!(report.tree.diagnostics[0].span, tail.span);
    }
}

#[test]
fn mount_subtree_preserves_preorder_ancestors_and_shifted_offsets() {
    let mut parent = SyntaxTree {
        nodes: vec![
            SyntaxNode {
                id: NodeId(0),
                parent: None,
                depth: 0,
                desc: &ROOT_DESC,
                index: None,
                span: BitSpan::from_byte_range(0, 10),
                coding: BitCoding::Group,
                value: SyntaxValue::Group,
                meaning: None,
                status: NodeStatus::Ok,
            },
            SyntaxNode {
                id: NodeId(1),
                parent: Some(NodeId(0)),
                depth: 1,
                desc: &PAYLOAD_DESC,
                index: None,
                span: BitSpan::from_byte_range(2, 8),
                coding: BitCoding::Blob,
                value: SyntaxValue::BytesRange { start: 2, len: 6 },
                meaning: None,
                status: NodeStatus::Ok,
            },
            SyntaxNode {
                id: NodeId(2),
                parent: Some(NodeId(0)),
                depth: 1,
                desc: &TAIL_DESC,
                index: None,
                span: BitSpan::from_byte_range(8, 10),
                coding: BitCoding::Bits(16),
                value: SyntaxValue::UInt(42),
                meaning: None,
                status: NodeStatus::Ok,
            },
        ],
        ..Default::default()
    };

    let child = SyntaxTree {
        nodes: vec![
            SyntaxNode {
                id: NodeId(0),
                parent: None,
                depth: 0,
                desc: &CHILD_ROOT_DESC,
                index: None,
                span: BitSpan::from_byte_range(0, 6),
                coding: BitCoding::Group,
                value: SyntaxValue::Group,
                meaning: None,
                status: NodeStatus::Ok,
            },
            SyntaxNode {
                id: NodeId(1),
                parent: Some(NodeId(0)),
                depth: 1,
                desc: &CHILD_FIELD_DESC,
                index: None,
                span: BitSpan::from_byte_range(1, 2),
                coding: BitCoding::Bits(8),
                value: SyntaxValue::UInt(100),
                meaning: None,
                status: NodeStatus::Ok,
            },
        ],
        ebsp_escapes: vec![4],
        ..Default::default()
    };

    let child_root = parent.mount_subtree(NodeId(1), 2, child).unwrap();
    assert_eq!(child_root, NodeId(3));

    // Pre-order places mounted child (3, 4) right after payload (1) and before tail (2).
    assert_eq!(
        parent.preorder_ids(),
        vec![NodeId(0), NodeId(1), NodeId(3), NodeId(4), NodeId(2)]
    );
    assert_eq!(
        parent.ancestors_and_self(NodeId(4)),
        vec![NodeId(0), NodeId(1), NodeId(3), NodeId(4)]
    );
    assert_eq!(parent.ebsp_escapes, vec![6]);
    assert!(matches!(
        parent.node_at_bit(BitPos::from_byte(3)),
        BitHit::Node(NodeId(4))
    ));
    assert_eq!(parent.find_by_path("profile").unwrap().id, NodeId(4));
}

#[test]
fn opaque_ranges_preserve_physical_ownership_without_claiming_interpretation() {
    #[derive(crate::WireSchema)]
    #[wire(local, doc = "Envelope used to test opaque fields.")]
    #[wire_transient(identifier, local, doc = "Envelope identifier.")]
    #[wire_opaque(extension, local, doc = "Uninterpreted extension of the envelope.")]
    struct Envelope;
    for (raw, count) in [(b"A".as_slice(), 0), (b"ABC", 1)] {
        let mut c = InspectByteReader::new_root(Envelope::SCHEMA.root, Bytes::from_static(raw));
        assert_eq!(c.u8(Envelope::F.identifier).unwrap(), b'A');
        let extension = c.remaining_bytes(Envelope::F.extension);
        let report = c.finish(Ok::<_, WireCodecError>(extension));
        assert_eq!(&report.parsed.unwrap()[..], &raw[1..]);
        let tree = report.tree;
        let summary = tree.coverage();
        assert!(summary.root_ok && tree.diagnostics.is_empty());
        assert_eq!(summary.opaque_ranges, count);
        assert_eq!(summary.is_partial(), count == 1);
        assert_eq!(tree.is_partial(), summary.is_partial());
        assert!(!summary.budget_exhausted && !tree.has_omitted_ranges());
        if count == 1 {
            let n = tree.find_by_path("extension").unwrap();
            assert!(n.is_opaque());
            assert_eq!(n.span.start, BitPos::new(1, 0));
            assert_eq!(n.span.effective_bits, 16);
            assert!(matches!(tree.node_at_bit(BitPos::new(2,7)), BitHit::Node(id) if id == n.id));
        }
    }
}

#[test]
fn only_an_exact_partition_of_physical_children_resolves_an_opaque_range() {
    #[derive(crate::WireSchema)]
    #[wire(local, doc = "Envelope used to test mounted content.")]
    #[wire_opaque(payload, local, doc = "Encoded envelope contents.")]
    struct Envelope;
    let input = Bytes::from_static(b"abcd");
    let mut reader = InspectByteReader::new_root(Envelope::SCHEMA.root, input.clone());
    let bytes = reader.remaining_bytes(Envelope::F.payload);
    let mut tree = reader.finish(Ok::<_, WireCodecError>(bytes)).tree;
    let id = tree.find_by_path("payload").unwrap().id;
    let record = |start, end| PendingNode {
        desc: &CHILD_FIELD_DESC,
        index: None,
        span: BitSpan::from_byte_range(start, end),
        coding: BitCoding::Blob,
        value: SyntaxValue::BytesRange {
            start: start as u32,
            len: (end - start) as u32,
        },
        meaning: None,
        status: NodeStatus::Ok,
    };
    let mut decoded =
        InspectByteReader::new_root(ScopeSpec::from_static(&CHILD_ROOT_DESC), input.clone());
    let _ = decoded.remaining_bytes(FieldSpec::from_static(&CHILD_FIELD_DESC));
    tree.attach_decoded(
        id,
        "decoded",
        input,
        decoded.finish(Ok::<_, WireCodecError>(())).tree,
    );
    assert!(tree.coverage_map().is_opaque(id));
    for children in [
        vec![record(1, 4)],
        vec![record(0, 2), record(3, 4)],
        vec![record(0, 2), record(1, 3)],
        vec![record(0, 3), record(2, 4)],
        vec![record(0, 5)],
        vec![PendingNode {
            status: NodeStatus::Truncated,
            ..record(0, 4)
        }],
    ] {
        let mut partial = tree.clone();
        partial.try_graft(id, Graft::Nodes(&children)).unwrap();
        assert!(partial.coverage_map().is_opaque(id));
        assert!(partial.is_partial());
    }
    tree.try_graft(id, Graft::Nodes(&[record(2, 4)])).unwrap();
    assert!(tree.is_partial());
    let before = tree.coverage_map();
    tree.try_graft(id, Graft::Nodes(&[record(0, 2)])).unwrap();
    assert!(before.is_opaque(id));
    assert!(tree.get(id).unwrap().is_opaque());
    assert!(!tree.coverage_map().is_opaque(id));
    assert_eq!(tree.coverage().opaque_ranges, 0);
    assert!(!tree.is_partial());
    tree.clear_children(id).unwrap();
    assert!(tree.coverage_map().is_opaque(id));
    let nested = PendingNode {
        desc: Envelope::F.payload.descriptor(),
        ..record(0, 4)
    };
    tree.try_graft(id, Graft::Nodes(&[nested])).unwrap();
    assert_eq!(tree.coverage().opaque_ranges, 1);
    assert!(!tree.coverage_map().is_opaque(id));
    assert!(tree.coverage_map().is_opaque(tree.nodes.last().unwrap().id));
}

#[test]
fn mounted_nibbles_must_partition_physical_bits_across_reader_orders() {
    #[derive(crate::WireSchema)]
    #[wire(local, doc = "Envelope for mounting bit fields.")]
    #[wire_opaque(payload, local, doc = "Encoded byte.")]
    #[wire_scope(bits, local, doc = "Two nibbles in reader order.")]
    #[wire_transient(first, local, doc = "First nibble read.")]
    #[wire_transient(second, local, doc = "Second nibble read.")]
    struct Record;
    let f = Record::F;
    let reader = || InspectByteReader::new_root(Record::SCHEMA.root, Bytes::from_static(&[0xab]));
    let mut outer = reader();
    let raw = outer.remaining_bytes(f.payload);
    let tree = outer.finish_exact(Ok::<_, WireCodecError>(raw)).tree;
    let payload = tree.find_by_path("payload").unwrap().id;
    let mut msb = reader();
    let result = msb.msb_fields::<1, _, _, WireCodecError, _>(f.bits, |b| {
        Ok((b.u8_bits(f.first, 4)?, b.u8_bits(f.second, 4)?))
    });
    let msb = msb.finish_exact(result);
    assert_eq!(msb.parsed.unwrap(), (10, 11));
    let mut lsb = reader();
    let result = lsb.lsb_fields::<1, _, _, WireCodecError, _>(f.bits, |b| {
        Ok((b.u8_bits(f.first, 4)?, b.u8_bits(f.second, 4)?))
    });
    let lsb = lsb.finish_exact(result);
    assert_eq!(lsb.parsed.unwrap(), (11, 10));
    for (other, path, complete) in [
        (&lsb.tree, "bits.second", false),
        (&lsb.tree, "bits.first", true),
        (&msb.tree, "bits.second", true),
    ] {
        let mut mounted = tree.clone();
        for (source, field) in [(&msb.tree, "bits.first"), (other, path)] {
            mounted
                .try_graft(
                    payload,
                    Graft::Selected {
                        tree: source,
                        roots: &[source.find_by_path(field).unwrap().id],
                        byte_shift: 0,
                    },
                )
                .unwrap();
        }
        assert_eq!(
            mounted.coverage_map().is_opaque(payload),
            !complete,
            "{path}"
        );
        assert_eq!(mounted.is_partial(), !complete, "{path}");
        if complete {
            let ids: Vec<_> = mounted
                .nodes
                .iter()
                .filter(|node| node.parent == Some(payload))
                .map(|n| n.id)
                .collect();
            assert_eq!(ids.len(), 2);
            for bit in 0..8 {
                let expected = BitHit::Node(ids[usize::from(bit >= 4)]);
                assert_eq!(
                    mounted.node_at_bit_in(BitPos::new(0, bit), BitOrder::Msb0),
                    expected
                );
                assert_eq!(
                    mounted.node_at_bit_in(BitPos::new(0, 7 - bit), BitOrder::Lsb0),
                    expected
                );
            }
        }
    }
}

#[test]
fn last_blob_uses_the_committed_span_even_after_a_display_annotation() {
    #[derive(crate::WireSchema)]
    #[wire(local, doc = "Record with a nested byte.")]
    #[wire_opaque(raw, local, doc = "Raw nested payload.")]
    #[wire_transient(kind, local, doc = "One code point.")]
    struct Wrapper;
    let f = Wrapper::F;
    let input = Bytes::from_static(&[3, 5]);
    let mut plain = crate::ByteReader::new(input.clone());
    plain.remaining_bytes(f.raw);
    plain.inspect_last_bytes(f.raw, || panic!("plain reader must skip inspection"));

    let mut reader = InspectByteReader::new_root(Wrapper::SCHEMA.root, input);
    reader.u8(f.kind).unwrap();
    reader.inspect_last_bytes(f.kind, || panic!("not a blob"));
    let raw = reader.remaining_bytes(f.raw);
    reader.inspect_last_bytes(f.kind, || panic!("mismatched handle"));
    reader.annotate_field(f.raw, || {
        (SyntaxValue::BytesRange { start: 11, len: 1 }, None)
    });
    reader.inspect_last_bytes(f.raw, || {
        let mut nested = InspectByteReader::new_root(Wrapper::SCHEMA.root, raw);
        let parsed = nested.u8(f.kind);
        nested.finish_exact(parsed).tree
    });
    let tree = reader.finish_exact(Ok::<_, WireCodecError>(())).tree;
    let leaf = tree.nodes.last().unwrap();
    assert_eq!(leaf.value, SyntaxValue::UInt(5));
    assert_eq!(leaf.span.byte_range(), 1..2);
    assert!(!tree.is_partial());
}

#[test]
fn committed_bounded_slices_retain_unread_bytes_as_opaque_after_mounting() {
    #[derive(crate::WireSchema)]
    #[wire(local, doc = "Length-delimited envelope.")]
    #[wire_opaque(payload, local, doc = "Encoded record.")]
    #[wire_scope(record, local, doc = "Bounded record.")]
    #[wire_transient(size, local, doc = "Length of record.")]
    #[wire_transient(tag, local, doc = "First byte of record.")]
    struct Record;
    let f = Record::F;
    for prefixed in [false, true] {
        let input = Bytes::from_static(&[2, 0xab, 0xcd]).slice(usize::from(!prefixed)..);
        let mut outer = InspectByteReader::new_root(Record::SCHEMA.root, input.clone());
        let raw = outer.remaining_bytes(f.payload);
        let mut tree = outer.finish_exact(Ok::<_, WireCodecError>(raw)).tree;
        let payload = tree.find_by_path("payload").unwrap().id;
        let mut inner = InspectByteReader::new_root(Record::SCHEMA.root, input.clone());
        let parse = |c: &mut InspectByteReader| c.u8(f.tag);
        let result = if prefixed {
            inner.length_prefixed(f.size, crate::LengthPrefix::U8, f.record, parse)
        } else {
            inner.sub_bytes(f.record, 2, parse)
        };
        let report = inner.finish_exact(result);
        assert_eq!(report.parsed.unwrap(), 0xab);
        assert_eq!(report.tree.coverage().opaque_ranges, 1);
        tree.mount_subtree(payload, 0, report.tree).unwrap();
        let map = tree.coverage_map();
        assert!(!map.is_opaque(payload));
        assert_eq!(map.summary.opaque_ranges, 1);
        let tail = tree.nodes.iter().find(|n| map.is_opaque(n.id)).unwrap();
        assert_eq!(tail.span.byte_range(), input.len() - 1..input.len());
        let mut rest =
            InspectByteReader::new_root(Record::SCHEMA.root, input.slice(input.len() - 1..));
        let result = rest.u8(f.tag);
        let rest = rest.finish_exact(result);
        assert_eq!(rest.parsed.unwrap(), 0xcd);
        tree.try_graft(
            tail.id,
            Graft::Selected {
                tree: &rest.tree,
                roots: &[NodeId(0)],
                byte_shift: tail.span.start.byte,
            },
        )
        .unwrap();
        assert!(!tree.is_partial());
    }
}

#[test]
fn unread_bits_keep_their_order_and_respect_independent_mounts() {
    let root = ScopeSpec::from_static(&CHILD_ROOT_DESC);
    let field = FieldSpec::from_static(&CHILD_FIELD_DESC);
    let mut reader = InspectByteReader::new_root(root, Bytes::from_static(&[0xab, 0xcd]));
    let result =
        reader.lsb_fields::<2, _, _, WireCodecError, _>(root, |bits| bits.u8_bits(field, 4));
    let report = reader.finish_exact(result);
    assert_eq!(report.parsed.unwrap(), 11);
    let tail = report.tree.nodes.iter().find(|n| n.is_opaque()).unwrap();
    assert_eq!(tail.span.bit_order, BitOrder::Lsb0);
    assert_eq!(tail.span.start, BitPos::new(0, 4));
    assert_eq!(tail.span.end, BitPos::new(2, 0));
    assert_eq!(tail.span.effective_bits, 12);

    // A parser mounted at a known offset can cover bytes without advancing
    // the enclosing cursor. Leave the gaps on either side separately visible.
    let data = Bytes::from_static(b"abcd");
    for (range, gaps) in [(1..4, vec![]), (2..3, vec![1..2, 3..4])] {
        let mut mounted = InspectByteReader::new_root(root, data.slice(range.clone()));
        let value = mounted.remaining_bytes(field);
        let mounted = mounted.finish_exact(Ok::<_, WireCodecError>(value)).tree;
        let mut outer = InspectByteReader::new_root(root, data.clone());
        let result = outer.sub_bytes(root, data.len(), |child| {
            let tag = child.u8(field)?;
            child.mount_subtree_here(range.start as u32, mounted);
            Ok::<_, WireCodecError>(tag)
        });
        let report = outer.finish_exact(result);
        assert_eq!(report.parsed.unwrap(), b'a');
        assert_eq!(report.tree.coverage().opaque_ranges, gaps.len());
        let actual: Vec<_> = report
            .tree
            .nodes
            .iter()
            .filter(|n| n.is_opaque())
            .map(|n| n.span.byte_range())
            .collect();
        assert_eq!(actual, gaps);
    }
}

#[test]
fn bounded_rbsp_tracks_unread_escapes_without_consuming_the_next_record() {
    let root = ScopeSpec::from_static(&ROOT_DESC);
    let scope = ScopeSpec::from_static(&CHILD_ROOT_DESC);
    let field = FieldSpec::from_static(&CHILD_FIELD_DESC);
    let header = FieldSpec::from_static(&PAYLOAD_DESC);
    let input = Bytes::from_static(&[0xee, 0xa0, 0, 0, 3, 1, 0, 0, 3, 0xff]);
    // A zero run can begin before the cursor, even inside its buffered byte.
    // At 48 bits only a terminal prevention byte is left on the wire.
    for (read, end) in [
        (4, BitPos::new(1, 4)),
        (16, BitPos::new(3, 0)),
        (20, BitPos::new(3, 4)),
        (24, BitPos::new(4, 0)),
        (25, BitPos::new(5, 1)),
        (48, BitPos::new(8, 0)),
        (49, BitPos::new(9, 0)),
    ] {
        let mut plain = crate::ByteReader::from_bytes(input.clone());
        let mut traced = InspectByteReader::new_root(root, input.clone());
        assert_eq!(plain.u8(header).unwrap(), traced.u8(header).unwrap());
        let direct = plain.rbsp_bits(scope, 8, |b| b.bits(field, read));
        let result = traced.rbsp_bits(scope, 8, |b| b.bits(field, read));
        let (report, rest) = traced.finish_prefix(result);
        assert_eq!(rest, plain.into_inner());
        assert_eq!(&rest[..], &[0xff]);
        assert_eq!(report.tree.ebsp_escapes, [4, 8]);
        assert_eq!(report.tree.root().unwrap().span.effective_bits, 56);
        let rbsp = report.tree.find_by_path("inner").unwrap();
        assert_eq!(rbsp.span.effective_bits, 48);
        assert_eq!(rbsp.span.byte_range(), 1..9);
        let prefix = report.tree.find_by_path("inner.profile").unwrap();
        assert_eq!(prefix.span.end, end);
        assert_eq!(prefix.span.effective_bits, read.min(48));
        let tail = report.tree.find_by_path("inner.unread[0]");
        if read > 48 {
            assert!(matches!(direct, Err(WireCodecError::UnexpectedEof { .. })));
            assert!(matches!(
                report.parsed,
                Err(WireCodecError::UnexpectedEof { .. })
            ));
            assert_eq!(rbsp.status, NodeStatus::Truncated);
            assert_eq!(prefix.status, NodeStatus::Truncated);
            assert!(tail.is_none());
            continue;
        }
        assert_eq!(report.parsed.unwrap(), direct.unwrap());
        let tail = tail.unwrap();
        assert_eq!(tail.span.start, end);
        assert_eq!(tail.span.end, BitPos::new(9, 0));
        assert_eq!(tail.span.effective_bits, 48 - read);
        assert_eq!(report.tree.coverage().opaque_ranges, usize::from(read < 48));
        assert_eq!(
            report.tree.node_at_bit(BitPos::new(8, 1)),
            BitHit::EmulationPreventionByte {
                byte: 8,
                enclosing_node: Some(tail.id),
            }
        );
    }
}

#[test]
fn unread_rbsp_budget_limits_only_the_inspection() {
    let root = ScopeSpec::from_static(&ROOT_DESC);
    let field = FieldSpec::from_static(&CHILD_FIELD_DESC);
    let input = Bytes::from_static(&[0xa0, 0, 0, 3, 1, 0, 0, 3, 0xff]);
    let mut reader = InspectByteReader::new_root(root, input);
    let label_len = builder::MAX_DISPLAY_BYTES - size_of::<u32>();
    reader.label_scope(|| Cow::Owned("x".repeat(label_len)));
    let result = reader.rbsp_bits(root, 8, |bits| bits.u8_bits(field, 4));
    let (report, rest) = reader.finish_prefix(result);
    assert_eq!(report.parsed.unwrap(), 10);
    assert_eq!(&rest[..], &[0xff]);
    assert_eq!(report.tree.ebsp_escapes, [3]);
    assert!(report.tree.coverage().budget_exhausted);
    assert!(report.tree.has_budget_diagnostic());
}

#[test]
fn bounded_table_distinguishes_folded_entries_from_the_unread_suffix() {
    let scope = ScopeSpec::from_static(&CHILD_ROOT_DESC);
    let field = FieldSpec::from_static(&CHILD_FIELD_DESC);
    let count = crate::inspect::DEFAULT_TABLE_INLINE_LIMIT + 2;
    for extra in [0, 1] {
        let len = count + extra;
        let mut reader = InspectByteReader::new_root(scope, Bytes::from(vec![1; len]));
        let result = reader.sub_bytes(scope, len, |child| {
            child.table_entries(scope, count, |entry, idx| {
                entry.scope_indexed(scope, idx, |row| row.u8(field))
            })
        });
        let report = reader.finish_exact(result);
        assert_eq!(report.parsed.unwrap(), vec![1; count]);
        let coverage = report.tree.coverage();
        assert!(coverage.root_ok && !coverage.budget_exhausted);
        assert_eq!(coverage.omitted_entries, 2);
        assert_eq!(coverage.opaque_ranges, extra);
    }
}

#[test]
fn bit_order_conversion_matches_a_physical_bit_mask_for_every_three_byte_span() {
    for order in [BitOrder::Msb0, BitOrder::Lsb0] {
        for start in 0..24 {
            for end in start + 1..=24 {
                let span = BitSpan {
                    start: BitPos::from_total_bits(0, start),
                    end: BitPos::from_total_bits(0, end),
                    effective_bits: (end - start) as u32,
                    bit_order: order,
                };
                for target in [BitOrder::Msb0, BitOrder::Lsb0] {
                    let mut expected: Vec<_> = (start..end)
                        .map(|bit| if order == target { bit } else { bit ^ 7 })
                        .map(|bit| bit as u64)
                        .collect();
                    expected.sort_unstable();
                    assert_eq!(
                        span.ranges_in(target).flatten().collect::<Vec<_>>(),
                        expected
                    );
                }
            }
        }
    }
}

#[test]
fn an_empty_or_failed_opaque_read_owns_no_bits() {
    #[derive(crate::WireSchema)]
    #[wire(local, doc = "Record with an optional extension and required tail.")]
    #[wire_transient(extension, local, domain = Opaque, doc = "Optional extension bytes.")]
    #[wire_opaque(tail, local, doc = "Required tail bytes.")]
    struct Record;
    let mut reader = InspectByteReader::new_root(Record::SCHEMA.root, Bytes::new());
    assert!(reader.bytes(Record::F.extension, 0).unwrap().is_empty());
    let result = reader.bytes(Record::F.tail, 1);
    let report = reader.finish(result);
    assert!(matches!(
        report.parsed,
        Err(WireCodecError::UnexpectedEof { .. })
    ));
    for (path, status) in [
        ("extension", NodeStatus::Ok),
        ("tail", NodeStatus::Truncated),
    ] {
        let node = report.tree.find_by_path(path).unwrap();
        assert_eq!(node.status, status);
        assert_eq!(node.span.effective_bits, 0);
        assert!(!node.is_opaque());
    }
    let coverage = report.tree.coverage();
    assert!(!coverage.root_ok);
    assert_eq!(coverage.opaque_ranges, 0);
    assert!(!report.tree.is_partial());

    // A short read keeps the available byte as diagnostic context. It did
    // not transfer that byte to either kind of opaque field.
    for field in [Record::F.extension, Record::F.tail] {
        let raw = Bytes::from_static(&[0xaa]);
        let mut plain = crate::ByteReader::new(raw.clone());
        let mut traced = InspectByteReader::new_root(Record::SCHEMA.root, raw);
        assert!(ByteCursor::bytes(&mut plain, field, 2).is_err());
        let result = traced.bytes(field, 2);
        assert_eq!(ByteCursor::remaining(&plain), 1);
        assert_eq!(traced.remaining(), 1);
        let report = traced.finish(result);
        assert!(matches!(
            report.parsed,
            Err(WireCodecError::UnexpectedEof { .. })
        ));
        let node = &report.tree.nodes[1];
        assert_eq!(node.status, NodeStatus::Truncated);
        assert_eq!(node.value, SyntaxValue::Incomplete);
        assert_eq!(node.span, BitSpan::from_byte_range(0, 1));
        assert!(!node.is_opaque());
        assert_eq!(report.tree.coverage().opaque_ranges, 0);
        assert!(!report.tree.is_partial());
    }
}
