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
