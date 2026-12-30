mod records;

use super::*;
use bytes::{Buf, Bytes};
use wire_codec::{
    BitHit, BitPos, ByteReader, NodeStatus, SyntaxTree, SyntaxValue, WireDecode, WireDecodeWith,
    WireInspect, WireInspectWith,
};

fn split_at(data: &[u8], n: usize) -> std::collections::VecDeque<u8> {
    let mut out = std::collections::VecDeque::with_capacity(data.len());
    for &b in data[..n].iter().rev() {
        out.push_front(b);
    }
    out.extend(&data[n..]);
    out
}

fn coverage(tree: &SyntaxTree, bytes: usize) {
    assert!(tree.diagnostics.is_empty(), "{tree}");
    let root = tree.root().unwrap();
    assert_eq!(root.span.start, BitPos::from_byte(0));
    assert_eq!(root.span.end, BitPos::from_byte(bytes));
    for node in &tree.nodes {
        assert_eq!(node.status, NodeStatus::Ok);
        let mut end = node.span.start;
        let mut children = tree
            .nodes
            .iter()
            .filter(|n| n.parent == Some(node.id))
            .peekable();
        if children.peek().is_none() {
            if node.span.effective_bits > 0 {
                assert_eq!(
                    tree.node_at_bit(node.span.start),
                    BitHit::Node(node.id),
                    "{tree}"
                );
            }
            continue;
        }
        for child in children {
            assert_eq!(child.span.start, end, "{tree}");
            end = child.span.end;
        }
        assert_eq!(end, node.span.end, "{tree}");
    }
}

#[test]
fn header_keeps_id_marker_size_sentinel_and_prefix_boundary() {
    let raw = Bytes::from_static(&[
        0x18, 0x53, 0x80, 0x67, 0x01, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x42,
    ]);
    let expected = ElementHeader {
        id: 0x18538067,
        size: None,
    };
    let (r, left) = ElementHeader::inspect_prefix(raw.clone());
    assert_eq!(r.parsed.unwrap(), expected);
    assert_eq!(&left[..], &[0x42]);
    assert!(ElementHeader::decode_exact(raw.clone()).is_err());
    coverage(&r.tree, 12);
    // Element IDs include their marker. Reusing the shared VINT suffix as a
    // code would give the same element assignment to unrelated data sizes.
    let ids = ElementHeader::F.id.descriptor().semantics.values.unwrap();
    let element = r.tree.find_by_path("element_id").unwrap();
    assert_eq!(element.value, SyntaxValue::UInt(expected.id.into()));
    assert_eq!(element.value_info().unwrap().label, "Segment");
    assert_eq!(element.span.byte_range(), 0..4);
    assert_eq!(ids.lookup(u64::from(expected.id)).unwrap().label, "Segment");
    assert_eq!(ids.lookup(0x80).unwrap().label, "ChapterDisplay");
    assert_eq!(ids.lookup(0x4282).unwrap().label, "DocType");
    assert_eq!(
        ids.lookup(0xff).unwrap().status,
        wire_codec::ValueStatus::Reserved
    );
    assert_eq!(
        ids.lookup(0x8e).unwrap().status,
        wire_codec::ValueStatus::Deprecated
    );
    assert!(ids.lookup(0x4142).is_none());
    assert!(
        r.tree
            .find_by_path("element_id.data")
            .unwrap()
            .value_info()
            .is_none()
    );
    let marker = r.tree.find_by_path("element_id.marker").unwrap();
    assert_eq!(marker.span.start, BitPos::new(0, 3));
    assert_eq!(marker.span.end, BitPos::new(0, 4));
    let size = r.tree.find_by_path("data_size.data").unwrap();
    assert_eq!(size.span.start, BitPos::from_byte(5));
    assert_eq!(size.value, SyntaxValue::UInt((1 << 56) - 1));
    for split in 0..=raw.len() {
        let (h, remaining) = ElementHeader::decode_prefix(split_at(&raw, split)).unwrap();
        assert_eq!(h, expected);
        assert_eq!(remaining.remaining(), 1);
    }
    for end in 0..12 {
        let input = raw.slice(..end);
        let mut reader = ByteReader::new(input.clone());
        let plain = ElementHeader::decode(&mut reader).unwrap_err();
        let (report, left) = ElementHeader::inspect_prefix(input);
        let inspected = report.parsed.unwrap_err();
        assert_eq!(plain.to_string(), inspected.to_string());
        assert_eq!(reader.into_inner(), left);
        if end < 4 {
            assert!(
                report
                    .tree
                    .find_by_path("element_id")
                    .unwrap()
                    .value_info()
                    .is_none()
            );
        }
        assert!(
            report
                .tree
                .nodes
                .iter()
                .any(|n| n.status == NodeStatus::Truncated),
            "{end} {}",
            report.tree
        );
    }
}

#[test]
fn canonical_ids_and_sizes_follow_their_own_rules() {
    for (bytes, raw, label) in [
        (&[0x80, 0x80][..], 0x80, Some("ChapterDisplay")),
        (&[0x42, 0x82, 0x80], 0x4282, Some("DocType")),
        (&[0x41, 0x42, 0x80], 0x4142, None),
        (&[0xff], 0xff, Some("Reserved")),
    ] {
        let report = ElementHeader::inspect_slice(bytes);
        let code = report.tree.find_by_path("element_id").unwrap();
        assert_eq!(code.value, SyntaxValue::UInt(raw));
        assert_eq!(code.value_info().map(|v| v.label), label);
        assert_eq!(report.parsed.is_err(), raw == 0xff);
    }
    for (data, id, len) in [
        (&[0x80, 0x80][..], 0x80, 0),
        (&[0x40, 0x7f, 0x40, 0x01], 0x407f, 1),
        (&[0xa3, 0x20, 0x00, 0x7f], 0xa3, 127),
        (
            &[0xa3, 0x01, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xfe],
            0xa3,
            (1u64 << 56) - 2,
        ),
    ] {
        let raw = Bytes::copy_from_slice(data);
        let r = ElementHeader::inspect_bytes(raw.clone());
        assert_eq!(
            r.parsed.unwrap(),
            ElementHeader {
                id,
                size: Some(len)
            }
        );
        assert_eq!(ElementHeader::decode_exact(raw).unwrap().id, id);
        coverage(&r.tree, data.len());
    }
    for (raw, field) in [
        (&[0][..], "element_id.width"),
        (&[8], "element_id.width"),
        (&[0xff], "element_id.data"),
        (&[0x40, 0x7e], "element_id.data"),
        (&[0xa3, 0], "data_size.width"),
        (&[0xa3, 0xff], "data_size.data"),
    ] {
        let plain = ElementHeader::decode_exact(raw).unwrap_err();
        let r = ElementHeader::inspect_bytes(Bytes::copy_from_slice(raw));
        assert_eq!(r.parsed.unwrap_err().to_string(), plain.to_string());
        assert_eq!(
            r.tree.find_by_path(field).unwrap().status,
            NodeStatus::Invalid,
            "{}",
            r.tree
        );
    }
}

#[test]
fn block_flags_and_signed_time_keep_physical_positions() {
    let raw = Bytes::from_static(&[0x40, 0x82, 0xff, 0xf9, 0x89, 0x11, 0x22]);
    let r = Block::inspect_bytes_with(raw.clone(), BlockKind::Simple);
    let block = r.parsed.unwrap();
    assert_eq!(block.track_number, 130);
    assert_eq!(block.timestamp, -7);
    assert_eq!(
        (block.keyframe, block.invisible, block.discardable),
        (Some(true), true, Some(true))
    );
    assert_eq!(block.frames.as_slice(), std::slice::from_ref(&(5..7)));
    assert_eq!(block.lacing, Lacing::None);
    assert_eq!(
        r.tree
            .find_by_path("flags.lacing")
            .unwrap()
            .value_info()
            .unwrap()
            .label,
        "None"
    );
    for (path, bit) in [
        ("keyframe", 0),
        ("reserved", 1),
        ("invisible", 4),
        ("lacing", 5),
        ("discardable", 7),
    ] {
        let n = r.tree.find_by_path(&format!("flags.{path}")).unwrap();
        assert_eq!(n.span.start, BitPos::new(4, bit));
        assert_eq!(r.tree.node_at_bit(BitPos::new(4, bit)), BitHit::Node(n.id));
    }
    coverage(&r.tree, raw.len());
    let r = Block::inspect_bytes_with(raw.clone(), BlockKind::Grouped);
    assert!(matches!(r.parsed, Err(MatroskaError::ReservedFlags)));
    assert_eq!(
        r.tree.find_by_path("flags.reserved").unwrap().status,
        NodeStatus::Invalid
    );
}

#[test]
fn all_laces_expose_each_frame_instead_of_one_opaque_block() {
    // RFC 9559 §10.3 examples. First 800, second 500, last 1000.
    for (flags, header, lacing, lens) in [
        (
            2,
            &[2, 255, 255, 255, 35, 255, 245][..],
            Lacing::Xiph,
            [800, 500, 1000],
        ),
        (
            6,
            &[2, 0x43, 0x20, 0x5e, 0xd3],
            Lacing::Ebml,
            [800, 500, 1000],
        ),
        (4, &[2], Lacing::Fixed, [800, 800, 800]),
        (6, &[2, 0x81, 0xff], Lacing::Ebml, [1, 65, 1]),
    ] {
        let mut data = vec![0xff, 0, 1, flags];
        data.extend_from_slice(header);
        for (i, &len) in lens.iter().enumerate() {
            data.extend(std::iter::repeat_n(i as u8, len));
        }
        let raw = Bytes::from(data);
        let r = Block::inspect_bytes_with(raw.clone(), BlockKind::Grouped);
        let b = r.parsed.unwrap();
        assert_eq!(b.lacing, lacing);
        let node = r.tree.find_by_path("flags.lacing").unwrap();
        assert_eq!(
            node.value_info(),
            wire_codec::InspectLabel::value_info(&lacing)
        );
        assert_eq!(
            node.value_info().unwrap().key,
            wire_codec::ValueKey::Exact(u64::from(flags >> 1))
        );
        assert_eq!(b.track_number, 127);
        assert_eq!(b.keyframe, None);
        assert_eq!(b.frames.len(), 3);
        for (i, range) in b.frames.iter().enumerate() {
            assert_eq!(range.len(), lens[i]);
            assert!(raw[range.clone()].iter().all(|&v| v == i as u8));
            let node = r
                .tree
                .find_by_path(&format!("frame[{i}].coded_frame"))
                .unwrap();
            assert_eq!(node.span.byte_range(), *range);
        }
        coverage(&r.tree, raw.len());
        for split in 0..4 + header.len() {
            let parts = split_at(&raw, split);
            assert_eq!(
                Block::decode_with_exact(parts, BlockKind::Grouped).unwrap(),
                b
            );
        }
    }
}

#[test]
fn malformed_laces_have_no_partial_output_or_region_overrun() {
    for b in [
        &[0x80][..],
        &[0x81, 0, 0, 0x10],
        &[0x81, 0, 0, 2, 0],
        &[0x81, 0, 0, 2, 1, 255],
        &[0x81, 0, 0, 4, 1, 0],
        &[0x81, 0, 0, 6, 2, 0x81, 0x80, 0, 0],
        &[0x81, 0, 0, 6, 1, 0x8f, 1, 2],
        &[0x81, 0, 0, 6, 2, 0x81, 0, 0, 0],
    ] {
        let plain = Block::decode_with_exact(b, BlockKind::Simple).unwrap_err();
        let r = Block::inspect_bytes_with(Bytes::copy_from_slice(b), BlockKind::Simple);
        assert_eq!(plain.to_string(), r.parsed.unwrap_err().to_string());
        assert!(!r.tree.diagnostics.is_empty());
        assert!(
            r.tree
                .nodes
                .iter()
                .all(|n| n.span.byte_range().end <= b.len())
        );
    }
}
