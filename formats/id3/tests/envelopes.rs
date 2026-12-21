use std::{collections::VecDeque, fmt::Debug};

use bytes::Bytes;
use id3_formats::{Id3Error, Id3v1Tag, Id3v2Header, Id3v2Tag};
use wire_codec::{
    BitHit, BitPos, ByteReader, NodeStatus, SyntaxTree, SyntaxValue, WireCodecError, WireDecode,
    WireFrame, WireInspect,
};
use yams_diagnostics::Diagnostic;

// Hand-assembled title frames. The v2.4 footer mirrors the header, and
// neither ten-byte envelope counts towards the synchsafe size of 13.
const V22: &[u8] = b"ID3\x02\0\0\0\0\0\x09TT2\0\0\x03\0Hi";
const V24: &[u8] = b"ID3\x04\0\x10\0\0\0\x0dTIT2\0\0\0\x03\0\0\x03Hi3DI\x04\0\x10\0\0\0\x0d";

fn coverage(tree: &SyntaxTree, len: usize) {
    assert_eq!(tree.root().unwrap().span.byte_range(), 0..len);
    assert!(tree.diagnostics.is_empty());
    assert!(!tree.output_budget_exhausted);
    for parent in &tree.nodes {
        let mut end = parent.span.start;
        let mut has_children = false;
        for child in tree.nodes.iter().filter(|n| n.parent == Some(parent.id)) {
            has_children = true;
            assert_eq!(child.span.start, end, "{child:?}");
            assert!(child.span.end <= parent.span.end);
            end = child.span.end;
        }
        if has_children {
            assert_eq!(end, parent.span.end, "{parent:?}");
        }
    }
}

fn field(tree: &SyntaxTree, path: &str, pos: BitPos, bits: u64, expected: SyntaxValue) {
    let node = tree
        .find_by_path(path)
        .unwrap_or_else(|| panic!("missing {path}: {tree}"));
    assert_eq!(node.span.start, pos);
    assert_eq!(node.span.wire_bits(), bits);
    assert_eq!(node.value, expected);
    assert_eq!(tree.node_at_bit(pos), BitHit::Node(node.id));
}

fn check_boundaries<
    T: WireDecode<Error = Id3Error> + WireInspect<Error = Id3Error> + Debug + PartialEq,
>(
    raw: &[u8],
) {
    let full = T::decode_exact(raw).unwrap();
    let combined = Bytes::from([raw, b"\xff\xfb\x90"].concat());
    let (plain, suffix) = T::decode_prefix(combined.clone()).unwrap();
    let (traced, tail) = T::inspect_prefix(combined.clone());
    assert_eq!(suffix, &b"\xff\xfb\x90"[..]);
    assert_eq!(tail, suffix);
    assert_eq!(plain, full);
    assert_eq!(traced.parsed.unwrap(), full);
    coverage(&traced.tree, raw.len());
    for result in [
        T::decode_exact(combined.clone()),
        T::inspect_bytes(combined).parsed,
    ] {
        assert!(matches!(
            result,
            Err(Id3Error::Wire(WireCodecError::TrailingBytes(3)))
        ));
    }

    for n in 0..raw.len() {
        let mut split = VecDeque::with_capacity(raw.len());
        split.resize(raw.len() - n, 0);
        split.extend(&raw[..n]);
        split.drain(..raw.len() - n);
        split.extend(&raw[n..]);
        assert_eq!(T::decode_exact(split).unwrap(), full);
        let input = Bytes::copy_from_slice(&raw[..n]);
        let mut reader = ByteReader::from_bytes(input.clone());
        let plain = T::decode(&mut reader);
        let (report, tail) = T::inspect_prefix(input.clone());
        assert_eq!(reader.into_inner(), tail, "at {n}");
        for error in [
            plain,
            report.parsed,
            T::decode_exact(input.clone()),
            T::inspect_bytes(input).parsed,
        ] {
            assert!(
                matches!(
                    error,
                    Err(Id3Error::Wire(WireCodecError::UnexpectedEof { .. }))
                ),
                "at {n}: {error:?}"
            );
        }
        let diagnostic = &report.tree.diagnostics[0];
        let node = report.tree.get(diagnostic.node_id).unwrap();
        assert_eq!(
            node.status,
            NodeStatus::Truncated,
            "at {n}: {}",
            report.tree
        );
        assert_eq!(node.span, diagnostic.span);
        assert_eq!(
            node.span.end,
            BitPos::from_byte(n),
            "at {n}: {}",
            report.tree
        );
    }
}

#[test]
fn header_and_tag_boundaries_survive_splits_and_every_truncation() {
    check_boundaries::<Id3v2Header>(&V24[..10]);
    check_boundaries::<Id3v2Tag>(V22);
    check_boundaries::<Id3v2Tag>(V24);
    for n in 0..=V24.len() {
        assert_eq!(
            Id3v2Tag::peek_frame_len(&V24[..n]).unwrap(),
            (n >= 10).then_some(V24.len())
        );
    }
}

#[test]
fn revisions_preserve_their_own_flag_layout_and_raw_body() {
    let mut raw = V22.to_vec();
    raw[5] = 0xc0;
    raw[10..13].copy_from_slice(b"\xff\0\xe1");
    let report = Id3v2Tag::inspect_slice(&raw);
    let tag = report.parsed.unwrap();
    assert_eq!(tag.header.tag_len(), raw.len());
    assert_eq!(tag.body, &raw[10..]);
    assert!(tag.header.flags.compression && tag.header.flags.unsynchronisation);
    assert!(!tag.header.flags.extended_header && !tag.header.flags.experimental);
    assert!(
        report
            .tree
            .find_by_path("header.flags.extended_header")
            .is_none()
    );
    field(
        &report.tree,
        "header.flags.compression",
        BitPos::new(5, 1),
        1,
        SyntaxValue::Bool(true),
    );
    coverage(&report.tree, raw.len());

    // ID3v2.3 §3.1 illustrates 00 00 02 01 for 257 bytes.
    let mut raw = b"ID3\x03\x01\xe0\x00\x00\x02\x01".to_vec();
    raw.resize(267, 0x5a);
    let report = Id3v2Tag::inspect_slice(&raw);
    let tag = report.parsed.unwrap();
    assert_eq!(tag.header.body_size, 257);
    assert_eq!(tag.header.revision, 1);
    assert_eq!(tag.header.tag_len(), 267);
    assert_eq!(tag.body, &raw[10..]);
    assert!(tag.header.flags.extended_header && tag.header.flags.experimental);
    assert!(!tag.header.flags.compression && !tag.header.flags.footer);
    assert!(report.tree.find_by_path("header.flags.footer").is_none());
    field(
        &report.tree,
        "header.flags.experimental",
        BitPos::new(5, 2),
        1,
        SyntaxValue::Bool(true),
    );
    field(
        &report.tree,
        "header.synchsafe_size.octet[2].part",
        BitPos::new(8, 1),
        7,
        SyntaxValue::UInt(2),
    );
    let derived = report.tree.find_by_path("header.body_size").unwrap();
    assert_eq!(derived.span.wire_bits(), 0);
    assert_eq!(derived.value, SyntaxValue::UInt(257));
    coverage(&report.tree, raw.len());
    check_boundaries::<Id3v2Tag>(&raw);
}

#[test]
fn footer_is_a_distinct_mirror_outside_the_bounded_body() {
    let report = Id3v2Tag::inspect_slice(V24);
    let tag = report.parsed.unwrap();
    assert!(tag.header.flags.footer);
    assert_eq!(tag.header.tag_len(), 33);
    assert_eq!(tag.body, &V24[10..23]);
    field(
        &report.tree,
        "header.signature",
        BitPos::from_byte(0),
        24,
        SyntaxValue::Text("ID3".into()),
    );
    field(
        &report.tree,
        "header.flags.footer",
        BitPos::new(5, 3),
        1,
        SyntaxValue::Bool(true),
    );
    field(
        &report.tree,
        "body",
        BitPos::from_byte(10),
        104,
        SyntaxValue::BytesRange { start: 10, len: 13 },
    );
    field(
        &report.tree,
        "footer.signature",
        BitPos::from_byte(23),
        24,
        SyntaxValue::Text("3DI".into()),
    );
    field(
        &report.tree,
        "footer.synchsafe_size.octet[3].part",
        BitPos::new(32, 1),
        7,
        SyntaxValue::UInt(13),
    );
    coverage(&report.tree, V24.len());
}

fn invalid(input: Vec<u8>, path: &str, at: BitPos, reason: &str) {
    let raw = Bytes::from(input);
    let mut reader = ByteReader::from_bytes(raw.clone());
    let plain = Id3v2Tag::decode(&mut reader).unwrap_err();
    let (report, tail) = Id3v2Tag::inspect_prefix(raw.clone());
    assert_eq!(reader.into_inner(), tail);
    for err in [
        plain,
        report.parsed.unwrap_err(),
        Id3v2Tag::decode_exact(raw.clone()).unwrap_err(),
        Id3v2Tag::inspect_bytes(raw).parsed.unwrap_err(),
    ] {
        assert_eq!(err.diagnostic().unwrap().code(), reason);
    }
    let failed = report
        .tree
        .find_by_path(path)
        .unwrap_or_else(|| panic!("missing {path}: {}", report.tree));
    assert_eq!(
        failed.status,
        NodeStatus::Invalid,
        "{path}: {}",
        report.tree
    );
    assert_eq!(failed.span.start, at);
    assert!(
        report
            .tree
            .diagnostics
            .iter()
            .any(|d| d.node_id == failed.id && d.span == failed.span)
    );
}

#[test]
fn malformed_headers_and_footer_disagreements_are_localized_to_physical_fields() {
    for (pos, value, path, reason) in [
        (0, b'X', "header.signature", "id3.signature"),
        (3, 1, "header.major", "id3.major"),
        (3, 5, "header.major", "id3.major"),
        (4, 255, "header.revision", "id3.revision"),
        (23, b'I', "footer.signature", "id3.signature"),
        (26, 3, "footer.major", "id3.footer_mismatch"),
        (27, 1, "footer.revision", "id3.footer_mismatch"),
    ] {
        let mut raw = V24.to_vec();
        raw[pos] = value;
        invalid(raw, path, BitPos::from_byte(pos), reason);
    }
    for major in 2..=4 {
        let mut raw = V24.to_vec();
        raw[3] = major;
        raw[5] = 1;
        invalid(
            raw,
            "header.flags.reserved",
            BitPos::new(5, major),
            "id3.reserved_flags",
        );
    }
    for bit in 0..4 {
        let mut raw = V24.to_vec();
        raw[28] ^= 0x80 >> bit;
        let flag = [
            "unsynchronisation",
            "extended_header",
            "experimental",
            "footer",
        ][bit as usize];
        invalid(
            raw,
            &format!("footer.flags.{flag}"),
            BitPos::new(28, bit),
            "id3.footer_mismatch",
        );
    }
    for index in 0..4 {
        for (scope, start) in [("header", 6), ("footer", 29)] {
            let mut raw = V24.to_vec();
            raw[start + index] |= 0x80;
            invalid(
                raw,
                &format!("{scope}.synchsafe_size.octet[{index}].high_bit"),
                BitPos::from_byte(start + index),
                "id3.synchsafe",
            );
        }
        let mut raw = V24.to_vec();
        raw[29 + index] ^= 1;
        invalid(
            raw,
            &format!("footer.synchsafe_size.octet[{index}].part"),
            BitPos::new(29 + index as u32, 1),
            "id3.footer_mismatch",
        );
    }
}

#[test]
fn maximum_declaration_is_bounded_before_reading_the_body() {
    let raw = b"ID3\x04\0\x10\x7f\x7f\x7f\x7f";
    assert_eq!(
        Id3v2Tag::peek_frame_len(raw).unwrap(),
        Some(0x0fff_ffff + 20)
    );
    let report = Id3v2Tag::inspect_slice(raw);
    assert!(matches!(
        report.parsed,
        Err(Id3Error::Wire(WireCodecError::UnexpectedEof {
            needed: 0x0fff_ffff,
            remaining: 0,
            ..
        }))
    ));
    let body = report.tree.find_by_path("body").unwrap();
    assert_eq!(body.status, NodeStatus::Truncated);
    assert_eq!(body.span.start, BitPos::from_byte(10));
    assert!(
        !report
            .tree
            .nodes
            .iter()
            .any(|node| node.desc == Id3v2Tag::F.footer.descriptor())
    );
}

#[test]
fn id3v1_preserves_text_padding_and_only_splits_a_nonzero_v11_track() {
    let mut raw = [0; 128];
    raw[..3].copy_from_slice(b"TAG");
    raw[3..6].copy_from_slice(b"A\xe9Z");
    raw[33..36].copy_from_slice(b"Art");
    raw[63..66].copy_from_slice(b"Alb");
    raw[93..97].copy_from_slice(b"1998");
    raw[127] = 17;
    for (separator, number, expected) in [(0, 0, None), (b'X', 2, None), (0, 7, Some(7))] {
        raw[125] = separator;
        raw[126] = number;
        let report = Id3v1Tag::inspect_slice(&raw);
        let tag = report.parsed.unwrap();
        assert_eq!(tag.track, expected);
        assert_eq!(tag.title, &raw[3..33]);
        assert_eq!(tag.artist, &raw[33..63]);
        assert_eq!(tag.album, &raw[63..93]);
        assert_eq!(tag.year, &raw[93..97]);
        assert_eq!(
            tag.comment,
            &raw[97..if expected.is_some() { 125 } else { 127 }]
        );
        assert_eq!(tag.genre, 17);
        if let Some(track) = expected {
            field(
                &report.tree,
                "separator",
                BitPos::from_byte(125),
                8,
                SyntaxValue::UInt(0),
            );
            field(
                &report.tree,
                "track",
                BitPos::from_byte(126),
                8,
                SyntaxValue::UInt(track.into()),
            );
        } else {
            assert!(report.tree.find_by_path("track").is_none());
        }
        field(
            &report.tree,
            "genre",
            BitPos::from_byte(127),
            8,
            SyntaxValue::UInt(17),
        );
        coverage(&report.tree, Id3v1Tag::LEN);
        check_boundaries::<Id3v1Tag>(&raw);
    }
    raw[0] = b'X';
    let report = Id3v1Tag::inspect_slice(&raw);
    assert!(matches!(
        report.parsed,
        Err(Id3Error::Signature { expected: "TAG" })
    ));
    assert_eq!(
        report.tree.find_by_path("signature").unwrap().status,
        NodeStatus::Invalid
    );
}
