use super::*;
use wire_codec::{BitHit, BitPos, NodeStatus, SyntaxTree};

// An independently muxed Opus identification page. Includes FFmpeg's
// original serial number and stored checksum.
const ID: &[u8] = b"OggS\0\x02\0\0\0\0\0\0\0\0\x2f\xc8\xd0\xac\0\0\0\0\xe8\x17\x0b\x15\x01\x13OpusHead\x01\x02\x38\x01\x80\xbb\0\0\0\0\0";

fn coverage(tree: &SyntaxTree, size: usize) {
    assert!(tree.diagnostics.is_empty(), "{tree}");
    assert_eq!(tree.root().unwrap().span.byte_range(), 0..size);
    for n in &tree.nodes {
        assert_eq!(n.status, NodeStatus::Ok);
        let mut children = tree
            .nodes
            .iter()
            .filter(|k| k.parent == Some(n.id))
            .peekable();
        if children.peek().is_none() {
            if n.span.effective_bits != 0 {
                assert_eq!(tree.node_at_bit(n.span.start), BitHit::Node(n.id), "{tree}");
            }
            continue;
        }
        let mut end = n.span.start;
        for child in children {
            assert_eq!(child.span.start, end, "{tree}");
            end = child.span.end;
        }
        assert_eq!(end, n.span.end, "{tree}");
    }
}

#[test]
fn the_page_boundary_and_every_header_field_match_the_source() {
    let data = [ID, b"next"].concat();
    let (report, rest) = Page::inspect_prefix(Bytes::from(data.clone()));
    let p = report.parsed.unwrap();
    assert_eq!(rest.as_ref(), b"next");
    assert_eq!(p, Page::decode_exact(ID).unwrap());
    assert!(Page::decode_exact(data.as_slice()).is_err());
    assert!(p.beginning && !p.continued && !p.end);
    assert_eq!(p.serial_number, 0xacd0_c82f);
    assert_eq!(p.checksum, 0x150b_17e8);
    p.verify_checksum().unwrap();
    coverage(&report.tree, ID.len());
    assert_eq!(report.tree.coverage().opaque_ranges, 1);
    let lookup = |path| report.tree.find_by_path(path).unwrap();
    use wire_codec::ValueDomain;
    for (path, domain) in [
        ("capture_pattern", ValueDomain::Fixed),
        ("header_type.reserved", ValueDomain::Reserved),
        ("header_type.beginning", ValueDomain::Flag),
        ("granule_position", ValueDomain::Contextual),
        ("serial_number", ValueDomain::Identifier),
        ("sequence_number", ValueDomain::Numeric),
        ("checksum", ValueDomain::Bytes),
        ("lacing_value[0]", ValueDomain::Numeric),
        ("packet_fragment[0]", ValueDomain::Opaque),
        ("checksum_valid", ValueDomain::Flag),
    ] {
        assert_eq!(lookup(path).desc.semantics.domain, Some(domain), "{path}");
    }
    let bos = lookup("header_type.beginning");
    assert_eq!(bos.value, SyntaxValue::Bool(true));
    assert_eq!(bos.span.start, BitPos::new(5, 6));
    assert_eq!(bos.span.end, BitPos::new(5, 7));
    assert_eq!(lookup("checksum").span.byte_range(), 22..26);
    assert_eq!(lookup("lacing_value[0]").value, SyntaxValue::UInt(19));
    assert_eq!(lookup("lacing_value[0]").span.byte_range(), 27..28);
    let range = lookup("packet_fragment[0]").span.byte_range();
    assert_eq!(range, 28..47);
    assert_eq!(range, p.fragments[0].range);
    assert_eq!(p.fragments[0].bytes.as_ref(), &ID[range]);
    let valid = lookup("checksum_valid");
    assert_eq!(valid.value, SyntaxValue::Bool(true));
    assert_eq!(valid.span.effective_bits, 0);
    for split in 0..=data.len() {
        let mut q = std::collections::VecDeque::with_capacity(data.len());
        for &byte in data[..split].iter().rev() {
            q.push_front(byte);
        }
        q.extend(&data[split..]);
        let (page, suffix) = Page::decode_prefix(q).unwrap();
        assert_eq!(page, p);
        assert_eq!(suffix.remaining(), 4);
    }
}

#[test]
fn short_fields_preserve_committed_prefix_and_do_not_borrow_a_following_page() {
    for end in 0..ID.len() {
        let input = Bytes::from_static(&ID[..end]);
        let mut reader = ByteReader::new(input.clone());
        let plain = Page::decode(&mut reader).unwrap_err();
        let (report, rest) = Page::inspect_prefix(input);
        assert_eq!(plain.to_string(), report.parsed.unwrap_err().to_string());
        assert_eq!(reader.into_inner(), rest);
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
    for (i, bad, field) in [
        (0, b'X', "capture_pattern"),
        (4, 1, "version"),
        (5, 0x82, "header_type.reserved"),
    ] {
        let mut input = ID.to_vec();
        input[i] = bad;
        let mut reader = ByteReader::new(Bytes::from(input.clone()));
        let plain = Page::decode(&mut reader).unwrap_err();
        let (report, rest) = Page::inspect_prefix(input.into());
        assert_eq!(reader.into_inner(), rest);
        assert_eq!(plain.to_string(), report.parsed.unwrap_err().to_string());
        let node = report.tree.find_by_path(field).unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(node.span.start.byte as usize, i);
    }
}

#[test]
fn checksum_covers_the_header_lacing_table_and_payload() {
    for n in [5, 6, 14, 18, 22, 28, 46] {
        let mut input = ID.to_vec();
        input[n] ^= 1;
        let report = Page::inspect_slice(&input);
        let page = report.parsed.unwrap();
        assert_eq!(page, Page::decode_exact(input.as_slice()).unwrap());
        assert!(matches!(
            page.verify_checksum(),
            Err(PageError::Checksum { .. })
        ));
        assert_eq!(
            report.tree.find_by_path("checksum_valid").unwrap().value,
            SyntaxValue::Bool(false)
        );
    }
    // Swap two lacing values without changing the body size.
    let a = physical(&[1, 2]);
    let mut b = a.clone();
    b.swap(27, 28);
    assert_ne!(
        Page::decode_exact(&a[..]).unwrap().calculated_checksum,
        Page::decode_exact(&b[..]).unwrap().calculated_checksum
    );
}

fn physical(laces: &[u8]) -> Vec<u8> {
    let mut raw = ID[..26].to_vec();
    raw[5] = 1;
    raw.push(laces.len() as u8);
    raw.extend_from_slice(laces);
    let count = laces.iter().map(|&v| usize::from(v)).sum::<usize>();
    raw.extend((0..count).map(|x| x as u8));
    raw
}

#[test]
fn nil_packet_exact_multiples_and_two_open_ends_keep_distinct_offsets() {
    let data = physical(&[0, 255, 0, 0, 5, 255, 255]);
    let report = Page::inspect_slice(&data);
    let p = report.parsed.unwrap();
    coverage(&report.tree, data.len());
    assert_eq!(p.fragments.len(), 5);
    // The two nil packets have no uninterpreted bytes.
    assert_eq!(report.tree.coverage().opaque_ranges, 3);
    let offsets = [34..34, 34..289, 289..289, 289..294, 294..804];
    for (i, (f, range)) in p.fragments.iter().zip(offsets).enumerate() {
        assert_eq!(f.range, range);
        assert_eq!(f.continued, i == 0);
        assert_eq!(f.continues, i == 4);
        assert_eq!(&data[range.clone()], f.bytes.as_ref());
        assert_eq!(
            report
                .tree
                .find_by_path(&format!("packet_fragment[{i}]"))
                .unwrap()
                .span
                .byte_range(),
            range
        );
    }
    for n in 0..p.lacing.len() {
        assert_eq!(
            report
                .tree
                .find_by_path(&format!("lacing_value[{n}]"))
                .unwrap()
                .span
                .byte_range(),
            27 + n..28 + n
        );
    }
}

#[test]
fn segment_count_bounds_empty_and_maximum_pages() {
    for lacing in [&[][..], &[255; 255], &[0; 255]] {
        let data = physical(lacing);
        let report = Page::inspect_slice(&data);
        let p = report.parsed.unwrap();
        assert_eq!(p.lacing, lacing);
        assert_eq!(
            p.fragments.len(),
            if lacing.first() == Some(&255) {
                1
            } else {
                lacing.len()
            }
        );
        coverage(&report.tree, data.len());
        assert_eq!(p, Page::decode_exact(data.as_slice()).unwrap());
    }
}
