use super::*;

use wire_codec::{BitCoding, BitHit, BitPos, NodeStatus, SyntaxValue};

// Two 16x16, 10 fps constant red frames encoded by libvpx. IVF removed.
const KEY: &[u8] = &[
    0xf0, 0x02, 0x00, 0x9d, 0x01, 0x2a, 0x10, 0x00, 0x10, 0x00, 0x00, 0x47, 0x08, 0x85, 0x85, 0x88,
    0x85, 0x84, 0x88, 0x02, 0x02, 0x02, 0x75, 0xaa, 0x03, 0xf8, 0x03, 0xfa, 0x02, 0x0d, 0x4d, 0x18,
    0x00, 0xfe, 0xfd, 0x6e, 0xf3, 0xff, 0xe3, 0x99, 0x37, 0x30, 0xc4, 0xff, 0x8e, 0x6d, 0xff, 0xf1,
    0x61, 0x3c, 0x0e, 0x28, 0xc8, 0xff, 0xf1, 0x51, 0x00,
];
const INTER: &[u8] = &[
    0xb1, 0x01, 0x00, 0x05, 0x10, 0xac, 0x00, 0x18, 0x00, 0x18, 0x58, 0x2f, 0xf4, 0x00, 0x08, 0x00,
    0x00,
];

fn request<'a, 'b>(
    decoder: &'a mut Decoder<u32>,
    id: u32,
    cancel: &'b mut dyn FnMut() -> bool,
) -> FrameRequest<'a, 'b, u32> {
    FrameRequest {
        decoder,
        origin: id,
        capture: CaptureMode::Blocks,
        cancelled: cancel,
    }
}

#[test]
fn traced_key_and_inter_are_the_same_decode_including_references() {
    let mut normal = Decoder::new();
    let mut traced = Decoder::new();
    for (id, input) in [(0, KEY), (1, INTER)] {
        let mut segments = std::collections::VecDeque::with_capacity(input.len());
        segments.resize(input.len() - 2, 0);
        segments.extend(&input[..2]);
        segments.drain(..input.len() - 2);
        segments.extend(&input[2..]);
        let plain =
            Decoded::decode_with_exact(segments, request(&mut normal, id, &mut || false)).unwrap();
        let report = Decoded::inspect_slice_with(input, request(&mut traced, id, &mut || false));
        let frame = report.parsed.unwrap();
        assert_eq!(plain.header, frame.header);
        assert_eq!(frame.header, Vp8FrameHeader::inspect(input).unwrap());
        let a = plain.picture.unwrap();
        let b = frame.picture.unwrap();
        assert_eq!((a.y, a.u, a.v), (b.y, b.u, b.v));
        assert_eq!((a.width, a.height), (16, 16));
        let capture = frame.capture.unwrap();
        assert_eq!(capture.next, plain.capture.unwrap().next);
        assert_eq!(capture.prior, [id.checked_sub(1); 3]);
        let t = report.tree;
        assert!(t.diagnostics.is_empty());
        assert_eq!(t.nodes[0].span.byte_range(), 0..input.len());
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
        if id == 0 {
            let filter = t.find_by_path("loop_filter.loop_filter_level").unwrap();
            assert_eq!(
                (filter.span.start, filter.span.end),
                (BitPos::new(10, 3), BitPos::new(11, 1))
            );
            assert_eq!(filter.value, SyntaxValue::UInt(1));
            let token = t
                .find_by_path("macroblock[0].transform[24].more_coefficients[0]")
                .unwrap();
            assert_eq!(token.span.start, BitPos::new(33, 0));
            assert_eq!(token.span.end, BitPos::new(33, 2));
            assert_eq!(t.node_at_bit(BitPos::new(33, 1)), BitHit::Node(token.id));
            assert_eq!(token.value, SyntaxValue::Bool(true));
            let size = t.find_by_path("frame_tag.first_partition_size").unwrap();
            assert_eq!(size.value, SyntaxValue::UInt(23));
            let ctl = t.find_by_path("control_partition").unwrap();
            assert_eq!(ctl.span.byte_range(), 10..33);
            let tokens = t.find_by_path("token_partition[0]").unwrap();
            assert_eq!(tokens.span.byte_range(), 33..input.len());
            assert_eq!(
                t.find_by_path("control_partition.symbols.color_space")
                    .unwrap()
                    .value,
                SyntaxValue::Bool(false)
            );
            let mode = t.find_by_path("macroblock[0].y_mode").unwrap();
            assert_eq!(mode.coding, BitCoding::Arithmetic);
            assert_eq!(t.node_at_bit(mode.span.start), BitHit::Node(mode.id));
        }
    }
}

#[test]
fn every_prefix_preserves_cursor_and_error_class() {
    for n in 0..=KEY.len() {
        let mut normal = Decoder::new();
        let mut traced = Decoder::new();
        let mut reader = ByteReader::new(&KEY[..n]);
        let a = Decoded::decode_with(&mut reader, request(&mut normal, 0, &mut || false));
        let (b, suffix) = Decoded::inspect_prefix_with(
            Bytes::from_static(&KEY[..n]),
            request(&mut traced, 0, &mut || false),
        );
        assert_eq!(reader.into_inner(), suffix.as_ref(), "length {n}");
        assert_eq!(
            a.as_ref().err().map(std::mem::discriminant),
            b.parsed.as_ref().err().map(std::mem::discriminant),
            "length {n}"
        );
        if n == 24 {
            let field = b.tree.find_by_path("control_partition").unwrap();
            assert_eq!(field.span.byte_range(), 10..24);
            assert_eq!(field.status, NodeStatus::Truncated);
            assert_eq!(b.tree.diagnostics[0].span, field.span);
        }
        if n == 34 {
            assert!(matches!(b.parsed, Err(DecodeError::Truncated)));
            assert_eq!(b.tree.nodes[0].status, NodeStatus::Truncated);
            assert_eq!(b.tree.diagnostics[0].span.end, BitPos::new(34, 0));
        }
    }
}

#[test]
fn four_token_partitions_keep_their_own_row_offsets() {
    // libvpx, 16x64, -slices 4. Three little-endian sizes, then four payloads.
    const DATA: &[u8] = &[
        0x10, 0x03, 0x00, 0x9d, 0x01, 0x2a, 0x10, 0x00, 0x40, 0x00, 0x00, 0x47, 0x08, 0x85, 0x85,
        0x88, 0x99, 0x84, 0x88, 0x82, 0x02, 0x02, 0x75, 0xaa, 0x03, 0xf8, 0x03, 0xfa, 0x02, 0x08,
        0x59, 0x2e, 0x90, 0x70, 0x18, 0x00, 0x00, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0xfe, 0xfd,
        0x6e, 0xf3, 0xff, 0xe4, 0x6f, 0xe3, 0xe7, 0x46, 0xff, 0xc8, 0xe3, 0xff, 0xfc, 0x4a, 0x9e,
        0xe3, 0x89, 0xe3, 0xff, 0xfc, 0x46, 0x80, 0x00, 0x00, 0x00,
    ];
    let mut decoder = Decoder::new();
    let report = Decoded::inspect_slice_with(DATA, request(&mut decoder, 0, &mut || false));
    let parsed = report.parsed.unwrap();
    assert_eq!(parsed.picture.unwrap().height, 64);
    let t = report.tree;
    assert!(t.diagnostics.is_empty());
    for (i, range) in [43..67, 67..68, 68..69, 69..70].into_iter().enumerate() {
        if i < 3 {
            let len = t.find_by_path(&format!("partition_size[{i}]")).unwrap();
            assert_eq!(len.span.byte_range(), 34 + 3 * i..37 + 3 * i);
            assert_eq!(len.value, SyntaxValue::UInt(range.len() as u64));
        }
        let data = t
            .find_by_path(&format!("token_partition[{i}].symbols"))
            .unwrap();
        assert_eq!(data.span.byte_range(), range);
    }
    let mut decoder = Decoder::new();
    let truncated =
        Decoded::inspect_slice_with(&DATA[..42], request(&mut decoder, 0, &mut || false));
    assert!(truncated.parsed.is_err());
    let last = truncated.tree.find_by_path("partition_size[2]").unwrap();
    assert_eq!(last.status, NodeStatus::Truncated);
    assert_eq!(last.span.byte_range(), 40..42);
    assert!(
        truncated
            .tree
            .find_by_path("control_partition.symbols")
            .is_some()
    );
}
