use super::{
    Decoder, FrameRequest, Vp9Error,
    inspect::{Capture, Unit},
};
use crate::{errors::Vp9CodecError, header::Vp9FrameHeader};
use tokio_util::bytes::Bytes;
use wire_codec::{
    BitCoding, BitHit, BitPos, ByteReader, NodeStatus, SyntaxValue, WireDecodeWith, WireInspect,
    WireInspectWith,
};

// 16x16 libvpx-vp9 frames, constant red, extracted from IVF.
const KEY: &[u8] = &[
    0x82, 0x49, 0x83, 0x42, 0x00, 0x00, 0xf0, 0x00, 0xf6, 0x00, 0x38, 0x24, 0x1c, 0x18, 0x4a, 0x00,
    0x00, 0x30, 0x60, 0x00, 0x00, 0x10, 0xbf, 0xff, 0xf7, 0x1d, 0xaf, 0xff, 0xff, 0xff, 0x5f, 0xdf,
    0xff, 0xff, 0xff, 0xf2, 0x2a, 0xc0, 0x00,
];
const INTER: &[u8] = &[
    0x86, 0x00, 0x40, 0x92, 0x9c, 0x00, 0x50, 0x00, 0x00, 0x03, 0x20, 0x00, 0x00, 0x42, 0x40,
];

fn request<'a>(
    decoder: &'a mut Decoder,
    cancelled: &'a mut dyn FnMut() -> bool,
) -> FrameRequest<'a> {
    FrameRequest {
        decoder,
        capture: Capture::Map,
        cancelled,
    }
}

#[test]
fn complete_headers_and_tile_decisions_stay_in_their_partitions() {
    let mut normal = Decoder::new();
    let mut traced = Decoder::new();
    for input in [KEY, INTER, &[0x88][..]] {
        let mut segments = std::collections::VecDeque::with_capacity(input.len());
        segments.resize(input.len() - 1, 0);
        segments.extend(&input[..1]);
        segments.drain(..input.len() - 1);
        segments.extend(&input[1..]);
        let a = Unit::decode_with_exact(segments, request(&mut normal, &mut || false)).unwrap();
        let report = Unit::inspect_slice_with(input, request(&mut traced, &mut || false));
        let b = report.parsed.unwrap();
        assert_eq!(
            (a.header.width, a.header.height, a.used_slots),
            (b.header.width, b.header.height, b.used_slots)
        );
        assert_eq!(a.frame.planes[0].data, b.frame.planes[0].data);
        let t = report.tree;
        assert_eq!(t.nodes[0].span.byte_range(), 0..input.len());
        assert!(t.diagnostics.is_empty());
        let mut ends = vec![None; t.nodes.len()];
        for n in &t.nodes[1..] {
            let parent = n.parent.unwrap().index();
            let cursor = ends[parent].get_or_insert(t.nodes[parent].span.start);
            assert_eq!(*cursor, n.span.start, "{}", t.node_path(n.id));
            *cursor = n.span.end;
        }
        for (n, end) in t.nodes.iter().zip(ends) {
            if let Some(end) = end {
                assert_eq!(n.span.end, end, "{}", t.node_path(n.id));
            }
        }
        if input == KEY {
            let size = t
                .find_by_path("uncompressed_header.header_size_in_bytes")
                .unwrap();
            assert_eq!(
                (size.span.start, size.span.end),
                (BitPos::new(15, 4), BitPos::new(17, 4))
            );
            assert_eq!(size.value, SyntaxValue::UInt(3));
            assert_eq!(
                t.find_by_path("compressed_header")
                    .unwrap()
                    .span
                    .byte_range(),
                18..21
            );
            let tx = t.find_by_path("compressed_header.symbols.tx_mode").unwrap();
            assert_eq!(tx.coding, BitCoding::Arithmetic);
            assert_eq!(tx.value, SyntaxValue::UInt(3));
            assert_eq!(tx.span.start, BitPos::new(18, 0));
            assert_eq!(tx.span.end, BitPos::new(18, 2));
            assert_eq!(t.node_at_bit(BitPos::new(18, 1)), BitHit::Node(tx.id));
            let mode = t.find_by_path("block[0].mode_info.y_mode").unwrap();
            assert_eq!(mode.value, SyntaxValue::UInt(0));
            assert_eq!(mode.span.start, BitPos::new(21, 2));
            assert_eq!(t.node_at_bit(mode.span.start), BitHit::Node(mode.id));
            let coeff = t.find_by_path("y_transform.greater_than_four").unwrap();
            assert_eq!(coeff.value, SyntaxValue::Bool(true));
            assert_eq!(
                (coeff.span.start, coeff.span.end),
                (BitPos::new(21, 5), BitPos::new(22, 0))
            );
        } else if input == INTER {
            assert!(t.find_by_path("reference[2].ref_frame_idx").is_some());
        } else {
            assert!(t.find_by_path("compressed_header").is_none());
            assert_eq!(
                t.find_by_path("frame_to_show_map_idx").unwrap().value,
                SyntaxValue::UInt(0)
            );
        }
    }
}

#[test]
fn failed_prefixes_keep_the_same_committed_bytes() {
    for n in 0..=KEY.len() {
        let mut plain = Decoder::new();
        let mut traced = Decoder::new();
        let mut reader = ByteReader::new(&KEY[..n]);
        let normal = Unit::decode_with(&mut reader, request(&mut plain, &mut || false));
        let (report, rest) = Unit::inspect_prefix_with(
            Bytes::from_static(&KEY[..n]),
            request(&mut traced, &mut || false),
        );
        assert_eq!(reader.into_inner(), rest.as_ref(), "length {n}");
        assert_eq!(
            normal.as_ref().err().map(std::mem::discriminant),
            report.parsed.as_ref().err().map(std::mem::discriminant),
            "length {n}"
        );
        if n == 6 {
            assert_eq!(report.tree.nodes[0].status, NodeStatus::Truncated);
            assert_eq!(
                report
                    .tree
                    .find_by_path("frame_width_minus_1")
                    .unwrap()
                    .status,
                NodeStatus::Truncated
            );
        }
    }
}

#[test]
fn profile_one_rejects_420_at_the_actual_chroma_flag() {
    let raw = [0xa2, 0x49, 0x83, 0x42, 0x0c, 0, 0, 0, 0, 0];
    let report = Vp9FrameHeader::inspect_prefix(Bytes::copy_from_slice(&raw)).0;
    assert!(matches!(
        report.parsed,
        Err(Vp9CodecError::InvalidSubsampling(1))
    ));
    let full = Unit::inspect_slice_with(&raw, request(&mut Decoder::new(), &mut || false));
    assert!(matches!(
        full.parsed,
        Err(Vp9Error::Header(Vp9CodecError::InvalidSubsampling(1)))
    ));
    for tree in [report.tree, full.tree] {
        let n = tree.find_by_path("color_config.subsampling_y").unwrap();
        assert_eq!(n.status, NodeStatus::Invalid);
        assert_eq!(n.span.start, BitPos::new(4, 5));
        assert_eq!(tree.node_at_bit(n.span.start), BitHit::Node(n.id));
    }
}

#[test]
fn bad_marker_and_truncated_partitions_have_distinct_anchors() {
    let mut corrupt = KEY.to_vec();
    corrupt[21] |= 0x80;
    let report = Unit::inspect_slice_with(&corrupt, request(&mut Decoder::new(), &mut || false));
    assert!(matches!(report.parsed, Err(Vp9Error::Corrupt(_))));
    let n = report
        .tree
        .find_by_path("tile_data[0].symbols.marker_bit")
        .unwrap();
    assert_eq!(n.status, NodeStatus::Invalid);
    assert_eq!(n.value, SyntaxValue::Bool(true));
    assert_eq!(report.tree.diagnostics[0].node_id, n.id);

    let (report, rest) = Unit::inspect_prefix_with(
        Bytes::from_static(&KEY[..20]),
        request(&mut Decoder::new(), &mut || false),
    );
    let n = report.tree.find_by_path("compressed_header").unwrap();
    assert!(report.parsed.is_err());
    assert_eq!(n.status, NodeStatus::Truncated);
    assert_eq!(n.span.byte_range(), 18..20);
    assert_eq!(rest.as_ref(), &KEY[18..20]);
}

#[test]
fn bad_superframe_sizes_never_decode_a_valid_prefix() {
    let mut packet = KEY.to_vec();
    packet.extend_from_slice(&[0xc1, KEY.len() as u8, 200, 0xc1]);
    let mut decoder = Decoder::new();
    assert!(matches!(
        decoder.decode(&packet),
        Err(Vp9Error::Header(Vp9CodecError::SuperframeSize { .. }))
    ));
    assert!(decoder.decode(&[0x88]).is_err());
}

#[test]
fn two_tile_columns_have_a_big_endian_length_and_independent_coders() {
    // libvpx-vp9, 512x64, -tile-columns 1.
    const DATA: &[u8] = &[
        0x82, 0x49, 0x83, 0x42, 0x00, 0x1f, 0xf0, 0x03, 0xf6, 0x02, 0x38, 0x24, 0x1c, 0x18, 0x1a,
        0x10, 0x00, 0xa0, 0x47, 0xd8, 0xff, 0x67, 0xdf, 0x06, 0xd6, 0xb2, 0x68, 0x81, 0x4c, 0xa1,
        0xb7, 0xd2, 0x78, 0x72, 0x1d, 0x7d, 0x20, 0x00, 0x00, 0x00, 0x00, 0x37, 0x6b, 0x3b, 0x25,
        0x9b, 0x8e, 0x64, 0x76, 0x4b, 0xc7, 0x50, 0x3f, 0x83, 0xfb, 0x86, 0xe6, 0xf4, 0x9f, 0x9c,
        0x72, 0x6e, 0xf8, 0x6b, 0x8f, 0x40, 0xa8, 0x32, 0x9d, 0x9c, 0xd8, 0x91, 0x7b, 0xd2, 0x7a,
        0x87, 0x59, 0x7c, 0xb3, 0x50, 0x0f, 0x9c, 0x5c, 0x68, 0x27, 0x20, 0x3d, 0xf8, 0xe9, 0x90,
        0x53, 0x80, 0xe8, 0x95, 0xd8, 0x2c, 0x00, 0x6b, 0x3b, 0x25, 0x9b, 0x8e, 0x64, 0x76, 0x4b,
        0xc7, 0x50, 0x3f, 0x83, 0xfb, 0x86, 0xe6, 0xf4, 0x9f, 0x9c, 0x72, 0x6e, 0xf8, 0x6b, 0x8f,
        0x40, 0xa8, 0x32, 0x9d, 0x9c, 0xd8, 0x91, 0x7b, 0xd2, 0x7a, 0x87, 0x59, 0x7c, 0xb3, 0x50,
        0x0f, 0x9c, 0x5c, 0x68, 0x27, 0x20, 0x3d, 0xf8, 0xe9, 0x90, 0x53, 0x80, 0xe8, 0x95, 0xd8,
        0x2c, 0x00,
    ];
    let report = Unit::inspect_slice_with(DATA, request(&mut Decoder::new(), &mut || false));
    let unit = report.parsed.unwrap();
    assert_eq!(unit.header.width, 512);
    let t = report.tree;
    assert!(t.diagnostics.is_empty());
    let size = t.find_by_path("tile_size[0]").unwrap();
    assert_eq!(size.value, SyntaxValue::UInt(55));
    assert_eq!(size.span.byte_range(), 38..42);
    assert_eq!(
        t.find_by_path("tile_data[0].symbols")
            .unwrap()
            .span
            .byte_range(),
        42..97
    );
    assert_eq!(
        t.find_by_path("tile_data[1].symbols")
            .unwrap()
            .span
            .byte_range(),
        97..152
    );
    for end in 38..42 {
        let report =
            Unit::inspect_slice_with(&DATA[..end], request(&mut Decoder::new(), &mut || false));
        assert!(report.parsed.is_err());
        let n = report.tree.find_by_path("tile_size[0]").unwrap();
        assert_eq!(n.status, NodeStatus::Truncated);
        assert_eq!(n.span.byte_range(), 38..end);
        assert!(
            report
                .tree
                .find_by_path("compressed_header.symbols")
                .is_some()
        );
    }
}
