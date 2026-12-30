use std::collections::VecDeque;

use bytes::Bytes;
use wire_codec::{
    BitCoding, BitHit, BitPos, NodeStatus, SyntaxTree, SyntaxValue, WireDecode, WireInspect,
};

use super::*;

mod profiles;

// libvpx-vp9 lossless, two constant red 16×16 pictures and a grey
// 512×128 keyframe with two tile columns and two rows. IVF stripped.
const KEY: &[u8] = &[
    0x82, 0x49, 0x83, 0x42, 0x00, 0x00, 0xf0, 0x00, 0xf6, 0x00, 0x38, 0x24, 0x1c, 0x18, 0x00, 0x00,
    0x00, 0x20, 0x00, 0x00, 0x10, 0xbf, 0xff, 0xff, 0xc8, 0xd7, 0x80, 0x31, 0xff, 0xff, 0xff, 0xec,
    0xfc, 0x87, 0x0f, 0xff, 0xff, 0xff, 0x6c, 0x8c, 0x00, 0x00,
];
const INTER: &[u8] = &[
    0x86, 0x00, 0x40, 0x92, 0x9c, 0x00, 0x40, 0x00, 0x00, 0x02, 0x00, 0x00, 0x42, 0x40,
];
const TILES: &[u8] = &[
    0x82, 0x49, 0x83, 0x42, 0x00, 0x1f, 0xf0, 0x07, 0xf6, 0x00, 0x38, 0x24, 0x1c, 0x18, 0x00, 0x18,
    0x00, 0x08, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0b, 0x78, 0xb9, 0xdf, 0xa0, 0x01, 0x58, 0x9c, 0xcf,
    0xbf, 0xa4, 0x00, 0x00, 0x00, 0x00, 0x0b, 0x78, 0xb9, 0xdf, 0xa0, 0x01, 0x58, 0x9c, 0xcf, 0xbf,
    0xa4, 0x00, 0x00, 0x00, 0x00, 0x03, 0x12, 0x07, 0x40, 0x12, 0x07, 0x40,
];

fn request<'a, 'b>(
    decoder: &'a mut Decoder<u32>,
    origin: u32,
    cancelled: &'b mut dyn FnMut() -> bool,
) -> FrameRequest<'a, 'b, u32> {
    FrameRequest {
        decoder,
        origin,
        capture: Capture::Samples,
        cancelled,
    }
}

fn check_coverage(tree: &SyntaxTree, len: usize) {
    assert!(tree.diagnostics.is_empty());
    assert_eq!(tree.nodes[0].span.byte_range(), 0..len);
    let mut ends = vec![None; tree.nodes.len()];
    for node in &tree.nodes[1..] {
        let parent = node.parent.unwrap().index();
        let cursor = ends[parent].get_or_insert(tree.nodes[parent].span.start);
        assert_eq!(*cursor, node.span.start, "{}", tree.node_path(node.id));
        *cursor = node.span.end;
    }
    for (node, end) in tree.nodes.iter().zip(ends) {
        if let Some(end) = end {
            assert_eq!(node.span.end, end, "{}", tree.node_path(node.id));
        }
    }
}

// Replace the uncompressed header of KEY with the §6.2 profile-0
// intra-only form. Keep its original compressed header and lossless tile.
fn hidden(refresh: u8, reset: u8, context: u8) -> Vec<u8> {
    let mut bytes = vec![
        0x84,
        0x89 | (reset << 5),
        0x30,
        0x68,
        0x40 | (refresh >> 3),
        refresh << 5,
        1,
        0xe0,
        1,
        0xec | context,
        0,
        0x70,
        0x48,
        0x38,
        0x30,
        0,
        0,
        0,
        0x40,
    ];
    bytes.extend_from_slice(&KEY[18..]);
    bytes
}

#[test]
fn a_cold_intra_requires_an_initialized_context_before_any_tile_is_read() {
    for (reset, context) in [(0, 0), (1, 0), (2, 1), (2, 2), (2, 3)] {
        let mut decoder = Decoder::new();
        let first = hidden(255, reset, context);
        let report = Decoded::inspect_slice_with(&first, request(&mut decoder, 0, &mut || false));
        assert!(
            matches!(
                report.parsed,
                Err(DecodeError::Header(Vp9CodecError::MissingContext(0)))
            ),
            "reset={reset} index={context}"
        );
        let index = report
            .tree
            .find_by_path("uncompressed_header.frame_context_idx")
            .unwrap();
        assert_eq!(index.status, NodeStatus::Invalid);
        assert_eq!(
            (index.span.start, index.span.end),
            (BitPos::new(9, 6), BitPos::new(10, 0))
        );
        assert_eq!(
            report.tree.node_at_bit(index.span.start),
            BitHit::Node(index.id)
        );
        assert_eq!(decoder.origin(0), None);
        assert_eq!(
            Vp9Frame::decode_exact(&first[..]).unwrap().restart,
            crate::header::Vp9Restart::Dependent
        );
    }
}

#[test]
fn resilient_intra_initializes_all_contexts_without_signaling_reset() {
    use crate::header::Vp9Restart;
    // The error-resilient form omits reset_frame_context, refresh_frame_context
    // and frame_parallel_decoding_mode. The context index is still present.
    let mut raw = vec![
        0x85, 0xa4, 0xc1, 0xa1, 0x7f, 0x80, 7, 0x80, 7, 0x80, 7, 4, 0x83, 0x83, 0, 0, 0, 4,
    ];
    raw.extend_from_slice(&KEY[18..]);
    let mut decoder = Decoder::new();
    let report = Decoded::inspect_slice_with(&raw, request(&mut decoder, 1, &mut || false));
    assert_eq!(report.parsed.unwrap().after, [Some(1); 8]);
    assert_eq!(
        Vp9Frame::decode_exact(&raw[..]).unwrap().restart,
        Vp9Restart::Independent
    );
    for name in [
        "reset_frame_context",
        "refresh_frame_context",
        "frame_parallel_decoding_mode",
    ] {
        assert!(
            report
                .tree
                .find_by_path(&format!("uncompressed_header.{name}"))
                .is_none()
        );
    }
    let mut inter = INTER.to_vec();
    inter[4] |= 3;
    let frame =
        Decoded::decode_with_exact(&inter[..], request(&mut decoder, 2, &mut || false)).unwrap();
    assert_eq!(frame.frame.planes[0].data[0], 81);
}

#[test]
fn cold_replay_checks_context_and_slot_initialization_separately() {
    use crate::header::Vp9Restart;
    // reset=2 saves only context zero. Until another context is initialized
    // the otherwise compatible inter frame cannot select it (§8.2).
    let first = hidden(255, 2, 0);
    let shallow = Vp9Frame::inspect_slice(&first);
    assert_eq!(shallow.parsed.unwrap().restart, Vp9Restart::SequenceStart);
    let mut d = Decoder::new();
    let deep = Decoded::inspect_slice_with(&first, request(&mut d, 0, &mut || false));
    assert!(deep.parsed.is_ok());
    check_coverage(&shallow.tree, first.len());
    check_coverage(&deep.tree, first.len());
    for field in [
        "reset_frame_context",
        "refresh_frame_context",
        "frame_parallel_decoding_mode",
        "frame_context_idx",
    ] {
        let path = format!("uncompressed_header.{field}");
        let a = shallow.tree.find_by_path(&path).unwrap();
        let b = deep.tree.find_by_path(&path).unwrap();
        assert_eq!((a.span, &a.value), (b.span, &b.value));
        assert_eq!(shallow.tree.node_at_bit(a.span.start), BitHit::Node(a.id));
    }
    let mut inter = INTER.to_vec();
    inter[4] |= 1; // frame_context_idx = 1
    for interrupted in [false, true] {
        if interrupted {
            // A failed candidate must not publish either the new context or slot 0.
            let candidate = hidden(255, 3, 0);
            assert!(
                Decoded::decode_with_exact(&candidate[..24], request(&mut d, 1, &mut || false))
                    .is_err()
            );
        }
        assert!(matches!(
            Decoded::decode_with_exact(&inter[..], request(&mut d, 2, &mut || false)),
            Err(DecodeError::Header(Vp9CodecError::MissingContext(1)))
        ));
        assert_eq!(d.origin(0), Some(&0));
    }
    let save = hidden(2, 2, 1);
    Decoded::decode_with_exact(&save[..], request(&mut d, 3, &mut || false)).unwrap();
    Decoded::decode_with_exact(&inter[..], request(&mut d, 4, &mut || false)).unwrap();

    let partial = hidden(2, 3, 0);
    assert_eq!(
        Vp9Frame::decode_exact(&partial[..]).unwrap().restart,
        Vp9Restart::SequenceStart
    );
    let mut syntax = SyntaxReader::default();
    let mut read = |data: &[u8]| {
        ParsedFrame::decode_with_exact(
            data,
            SyntaxRequest {
                reader: &mut syntax,
                cancelled: &mut || false,
            },
        )
    };
    read(&partial).unwrap();
    read(&[0x89]).unwrap();
    assert!(matches!(
        read(&[0x88]),
        Err(DecodeError::MissingReference(0))
    ));
    assert!(matches!(read(INTER), Err(DecodeError::MissingReference(0))));
}

#[test]
fn mixed_range_references_keep_the_active_and_redisplayed_picture_ranges() {
    use crate::header::Vp9ColorRange::{FullSwing, StudioSwing};
    let mut key = KEY.to_vec();
    key[4] = 0x30; // BT.601 full range.
    let intra = hidden(2, 3, 0);
    let mut full = Decoder::new();
    let mut reader = SyntaxReader::default();
    // The inter header names slots [0,1,2] but only predicts from slot 0.
    // libvpx: the profile-0 intra-only picture restores studio range.
    for (index, (data, range)) in [
        (&key[..], FullSwing),
        (&intra, StudioSwing),
        (INTER, StudioSwing),
        (&[0x89], StudioSwing),
        (&[0x8a], FullSwing),
    ]
    .into_iter()
    .enumerate()
    {
        let decoded =
            Decoded::decode_with_exact(data, request(&mut full, index as u32, &mut || false))
                .unwrap();
        let traced = ParsedFrame::inspect_slice_with(
            data,
            SyntaxRequest {
                reader: &mut reader,
                cancelled: &mut || false,
            },
        );
        let parsed = traced.parsed.unwrap();
        assert_eq!(parsed.header, decoded.header);
        assert_eq!(parsed.used_slots, decoded.used_slots);
        assert_eq!(decoded.frame.color.color_range, range);
        for (plane, expected) in decoded.frame.planes.iter().zip([81, 90, 240]) {
            assert!(plane.visible().flatten().all(|&value| value == expected));
        }
        if index == 2 {
            assert_eq!(parsed.used_slots, 1);
            assert_eq!(decoded.before[..3], [Some(0), Some(1), Some(0)]);
        }
    }

    key[4] = 0x50; // Different color spaces remain incompatible.
    let mut d = Decoder::new();
    for (index, bytes) in [&key, &intra].into_iter().enumerate() {
        Decoded::decode_with_exact(
            bytes.as_slice(),
            request(&mut d, index as u32, &mut || false),
        )
        .unwrap();
    }
    assert!(matches!(
        Decoded::decode_with_exact(INTER, request(&mut d, 2, &mut || false)),
        Err(DecodeError::ReferenceFormat)
    ));
    assert_eq!(d.origin(0), Some(&0));
}

#[test]
fn segmented_decode_and_trace_share_pixels_references_and_fields() {
    let mut normal = Decoder::new();
    let mut traced = Decoder::new();
    let mut syntax = SyntaxReader::default();
    for (id, input) in [(0, KEY), (1, INTER)] {
        let mut segments = VecDeque::with_capacity(input.len());
        segments.push_front(input[0]);
        segments.extend(&input[1..]);
        assert!(!segments.as_slices().1.is_empty());
        let mut cancelled = || false;
        let mut req = request(&mut normal, id, &mut cancelled);
        req.capture = Capture::Off;
        let plain = Decoded::decode_with_exact(segments, req).unwrap();
        let report = Decoded::inspect_slice_with(input, request(&mut traced, id, &mut || false));
        let frame = report.parsed.unwrap();
        let symbols = ParsedFrame::inspect_slice_with(
            input,
            SyntaxRequest {
                reader: &mut syntax,
                cancelled: &mut || false,
            },
        );
        let parsed = symbols.parsed.unwrap();
        assert_eq!(parsed.header, frame.header);
        assert_eq!(parsed.used_slots, frame.used_slots);
        assert_eq!(symbols.tree.nodes, report.tree.nodes);
        assert_eq!(plain.header, frame.header);
        assert_eq!(frame.header, Vp9FrameHeader::inspect(input).unwrap());
        assert!(plain.inspection.is_none());
        assert!(frame.inspection.unwrap().samples.is_ok());
        assert_eq!(frame.used_slots, id as u8);
        assert_eq!(frame.before, [id.checked_sub(1); 8]);
        assert_eq!(frame.after, plain.after);
        assert_eq!(frame.after[0], Some(id));
        assert_eq!(frame.after[1..], [Some(0); 7]);
        for (plane, value) in [81, 90, 240].into_iter().enumerate() {
            let decoded = &frame.frame.planes[plane];
            assert!(decoded.visible().flatten().all(|&v| v == value));
            assert_eq!(decoded.data, plain.frame.planes[plane].data);
        }
        let t = report.tree;
        check_coverage(&t, input.len());
        let basic = Vp9Frame::inspect_slice(input);
        assert_eq!(basic.parsed.unwrap().header, frame.header);
        check_coverage(&basic.tree, input.len());
        // Stateful inspection decodes the header and tiles hidden by the frame probe.
        assert_eq!(basic.tree.coverage().opaque_ranges, 1);
        assert_eq!(t.coverage().opaque_ranges, 0);
        for path in ["header_bits.frame_marker", "coded_frame"] {
            let shallow = basic.tree.find_by_path(path).unwrap();
            let deep = t.find_by_path(path).unwrap();
            assert_eq!(shallow.span, deep.span);
            assert_eq!(basic.tree.node_path(shallow.id), t.node_path(deep.id));
        }
        if id == 0 {
            let size = t
                .find_by_path("uncompressed_header.header_size_in_bytes")
                .unwrap();
            assert_eq!(
                (size.span.start, size.span.end),
                (BitPos::new(15, 4), BitPos::new(17, 4))
            );
            assert_eq!(size.value, SyntaxValue::UInt(2));
            assert_eq!(
                t.find_by_path("compressed_header")
                    .unwrap()
                    .span
                    .byte_range(),
                18..20
            );
            assert_eq!(t.find_by_path("tile[0]").unwrap().span.byte_range(), 20..42);
            let token = t
                .find_by_path("block[0].transform[0].coefficient[0].token")
                .unwrap();
            assert_eq!(token.coding, BitCoding::Arithmetic);
            assert_eq!(token.value, SyntaxValue::UInt(10));
            assert_eq!(
                (token.span.start, token.span.end),
                (BitPos::new(20, 5), BitPos::new(23, 7))
            );
            assert_eq!(t.node_at_bit(BitPos::new(21, 2)), BitHit::Node(token.id));
            assert_eq!(
                t.find_by_path("block[0].transform[0].coefficient[0].sign_bit")
                    .unwrap()
                    .value,
                SyntaxValue::Bool(true)
            );
        } else {
            let mode = t.find_by_path("block[0].inter_mode").unwrap();
            assert_eq!(mode.value, SyntaxValue::UInt(0));
            assert_eq!(
                (mode.span.start, mode.span.end),
                (BitPos::new(12, 4), BitPos::new(12, 5))
            );
            assert_eq!(
                t.find_by_path("reference[0].ref_frame_idx").unwrap().value,
                SyntaxValue::UInt(0)
            );
        }
    }
}

#[test]
fn segmented_altref_preserves_per_block_reference_decisions() {
    // First three coded frames (key, hidden ALTREF, displayed inter) from FFmpeg 9.1,
    // libvpx-vp9 1.17.0, two passes, 40 frames of 32x32 yuv420p at 24 fps.
    // Left Y = 96 for t < 4, then 150. Right Y = 130 + 40 * min(t, 2). U = V = 128.
    // -threads 1 -deadline good -cpu-used 0 -b:v 32k -g 40 -auto-alt-ref 1
    // -lag-in-frames 25 -aq-mode 1. IVF and superframe index removed.
    let key: &[u8] = &[
        0x82, 0x49, 0x83, 0x42, 0x00, 0x01, 0xf0, 0x01, 0xf6, 0x00, 0x38, 0x24, 0x1c, 0x18, 0x10,
        0x34, 0x07, 0x01, 0x80, 0x80, 0xe0, 0x30, 0x0a, 0x0f, 0x10, 0x78, 0x82, 0xc0, 0x41, 0x80,
        0x00, 0x00, 0x00, 0x60, 0x60, 0x00, 0x00, 0x50, 0x6c, 0x7f, 0xff, 0xf8, 0x50, 0x69, 0xff,
        0x99, 0x03, 0x3e, 0x00,
    ];
    let altref: &[u8] = &[
        0x84, 0x00, 0x80, 0x49, 0x7a, 0x00, 0x82, 0x06, 0x60, 0x18, 0x0c, 0x06, 0x01, 0x41, 0xe2,
        0x0f, 0x10, 0x58, 0x08, 0x30, 0x00, 0x00, 0x00, 0x0c, 0x60, 0x00, 0x00, 0x68, 0x83, 0x7f,
        0xff, 0xf3, 0xdc, 0xc1, 0x43, 0xff, 0xfb, 0x7c, 0x19, 0x02, 0xdc, 0xe0, 0x00,
    ];
    let inter: &[u8] = &[
        0x86, 0x00, 0x40, 0x96, 0x9c, 0x00, 0x42, 0xc2, 0x00, 0x00, 0xc0, 0x23, 0xa8, 0x00, 0x75,
        0x36, 0xf3, 0xe0,
    ];

    let mut normal = Decoder::new();
    let mut traced = Decoder::new();
    let mut inspect = |id, input: &[u8]| {
        let plain = Decoded::decode_with_exact(
            input,
            FrameRequest {
                capture: Capture::Off,
                ..request(&mut normal, id, &mut || false)
            },
        )
        .unwrap();
        let report = Decoded::inspect_slice_with(input, request(&mut traced, id, &mut || false));
        let frame = report.parsed.unwrap();
        assert_eq!(plain.header, frame.header);
        assert_eq!(plain.after, frame.after);
        assert_eq!(plain.used_slots, frame.used_slots);
        for (a, b) in plain.frame.planes.iter().zip(&frame.frame.planes) {
            assert_eq!(a.data, b.data);
        }
        check_coverage(&report.tree, input.len());
        (frame, report.tree)
    };

    let mode = "segmentation_params.segmentation_abs_or_delta_update";
    for (id, input, pos) in [
        (0, key, BitPos::new(22, 5)),
        (1, altref, BitPos::new(13, 0)),
    ] {
        let (frame, tree) = inspect(id, input);
        assert_eq!(frame.header.shown(), id == 0);
        let flag = tree.find_by_path(mode).unwrap();
        assert_eq!(flag.coding, BitCoding::Flag);
        assert_eq!((flag.span.start, flag.span.wire_bits()), (pos, 1));
        assert_eq!(tree.node_at_bit(pos), BitHit::Node(flag.id));
        assert_eq!(flag.value, SyntaxValue::Bool(false));
        assert_eq!(flag.value_info().unwrap().label, "Delta");
        assert!(tree.find_by_path("reference_select").is_none());
    }

    let (frame, tree) = inspect(2, inter);
    let map = frame.inspection.unwrap();
    assert!(map.segmented && tree.find_by_path(mode).is_none());
    assert_eq!(frame.used_slots, 0b101);
    assert_eq!(map.block(0, 0).unwrap().1.mode.ref_frame, [1, 0]);
    assert_eq!(map.block(16, 0).unwrap().1.mode.ref_frame, [1, 3]);
    // The left block copies LAST. The right averages LAST and ALTREF.
    assert!(
        frame.frame.planes[0]
            .visible()
            .all(|row| row[..16] == [96; 16] && row[16..] == [170; 16])
    );

    for (path, value, label, pos, bits) in [
        (
            "reference_select",
            true,
            "REFERENCE_MODE_SELECT",
            BitPos::new(11, 6),
            1,
        ),
        (
            "block[0].comp_mode",
            false,
            "SINGLE_REFERENCE",
            BitPos::new(14, 6),
            0,
        ),
        (
            "block[2].comp_mode",
            true,
            "COMPOUND_REFERENCE",
            BitPos::new(15, 1),
            4,
        ),
    ] {
        let symbol = tree.find_by_path(path).unwrap();
        assert_eq!(symbol.coding, BitCoding::Arithmetic);
        assert_eq!(symbol.value, SyntaxValue::Bool(value));
        assert_eq!(symbol.value_info().unwrap().label, label);
        assert_eq!((symbol.span.start, symbol.span.wire_bits()), (pos, bits));
        // An interval needing no normalization leaves this bit to the next symbol.
        let owner = if bits == 0 {
            tree.find_by_path("block[0].single_ref_p1").unwrap()
        } else {
            symbol
        };
        assert_eq!(tree.node_at_bit(pos), BitHit::Node(owner.id));
    }
}

#[test]
fn four_tiles_use_big_endian_sizes_and_reset_the_boolean_interval() {
    let mut decoder = Decoder::new();
    let report = Decoded::inspect_slice_with(TILES, request(&mut decoder, 1, &mut || false));
    let decoded = report.parsed.unwrap();
    for (plane, expected) in decoded.frame.planes.iter().zip([126, 128, 128]) {
        assert!(plane.visible().flatten().all(|&v| v == expected));
    }
    let t = report.tree;
    check_coverage(&t, TILES.len());
    // Plain block observation and full tracing must agree across every
    // tile size prefix and every independently initialized interval.
    let mut other = Decoder::new();
    let plain = Decoded::decode_with_exact(
        TILES,
        FrameRequest {
            capture: Capture::Map,
            ..request(&mut other, 1, &mut || false)
        },
    )
    .unwrap();
    let inspection = plain.inspection.unwrap();
    assert!(matches!(inspection.samples, Err(SampleError::NotRequested)));
    assert!(!inspection.samples_limited());
    let blocks = inspection.blocks;
    let traced = decoded.inspection.unwrap().blocks;
    assert_eq!(blocks.len(), traced.len());
    let scopes = t
        .nodes
        .iter()
        .filter(|node| node.desc == Syntax::F.block.descriptor())
        .count();
    assert_eq!(blocks.len(), scopes);
    for (block, observed) in blocks.iter().zip(&traced) {
        let index = block.y / 8 * 64 + block.x / 8;
        let node = t.find_by_path(&format!("block[{index}]")).unwrap();
        let bits = node.span.start.to_wire_bits()..node.span.end.to_wire_bits();
        assert_eq!(block.syntax_bits(), observed.syntax_bits());
        assert_eq!(block.syntax_bits(), (!bits.is_empty()).then_some(bits));
    }
    for (i, range) in [24..35, 39..50, 54..57, 57..60].into_iter().enumerate() {
        let tile = t.find_by_path(&format!("tile[{i}]")).unwrap();
        assert_eq!(tile.span.byte_range(), range);
        let path = format!("tile[{i}].symbols.superblock[{}]", 4 * i);
        assert_eq!(t.find_by_path(&path).unwrap().span.start, tile.span.start);
        let size = t.find_by_path(&format!("tile_size[{i}]"));
        if i == 3 {
            assert!(size.is_none());
        } else {
            let size = size.unwrap();
            assert_eq!(size.span.byte_range(), range.start - 4..range.start);
            assert_eq!(size.value, SyntaxValue::UInt(range.len() as u64));
        }
    }
}

#[test]
fn every_prefix_has_the_same_error_and_committed_cursor() {
    for n in 0..=KEY.len() {
        let mut normal = Decoder::new();
        let mut traced = Decoder::new();
        let mut reader = ByteReader::new(&KEY[..n]);
        let a = Decoded::decode_with(&mut reader, request(&mut normal, 0, &mut || false));
        let (b, suffix) = Decoded::inspect_prefix_with(
            Bytes::from_static(&KEY[..n]),
            request(&mut traced, 0, &mut || false),
        );
        let (symbols, left) = ParsedFrame::inspect_prefix_with(
            Bytes::from_static(&KEY[..n]),
            SyntaxRequest {
                reader: &mut SyntaxReader::default(),
                cancelled: &mut || false,
            },
        );
        assert_eq!(suffix, left, "length {n}");
        assert_eq!(symbols.tree.nodes, b.tree.nodes, "length {n}");
        for node in b
            .tree
            .nodes
            .iter()
            .filter(|node| node.status == NodeStatus::Truncated)
        {
            assert!(node.value_info().is_none(), "{} at length {n}", node.name());
        }
        assert_eq!(
            symbols.parsed.as_ref().err().map(std::mem::discriminant),
            b.parsed.as_ref().err().map(std::mem::discriminant),
            "length {n}"
        );
        assert_eq!(reader.into_inner(), suffix.as_ref(), "length {n}");
        assert_eq!(
            a.as_ref().err().map(std::mem::discriminant),
            b.parsed.as_ref().err().map(std::mem::discriminant),
            "length {n}"
        );
        assert_eq!(a.is_ok(), n == KEY.len(), "length {n}");
        assert_eq!(normal.origins, traced.origins);
        if n < KEY.len() {
            assert_eq!(normal.origins, [None; 8]);
        }
        if n == 19 {
            let field = b.tree.find_by_path("compressed_header").unwrap();
            assert_eq!(field.span.byte_range(), 18..19);
            assert_eq!(field.status, NodeStatus::Truncated);
            assert_eq!(b.tree.diagnostics[0].span, field.span);
        }
        if (20..KEY.len()).contains(&n) {
            assert!(matches!(b.parsed, Err(DecodeError::Truncated)));
            assert_eq!(b.tree.nodes[0].status, NodeStatus::Truncated, "length {n}");
            assert_eq!(b.tree.diagnostics[0].span.end, BitPos::new(n as u32, 0));
        }
    }
}

#[test]
fn arithmetic_tail_is_separate_from_the_zero_padding() {
    let mut d = Decoder::new();
    let mut payload = KEY.to_vec();
    payload.extend_from_slice(&[0, 0]);
    let valid = Decoded::inspect_slice_with(&payload, request(&mut d, 0, &mut || false));
    valid.parsed.unwrap();
    let tree = valid.tree;
    check_coverage(&tree, payload.len());
    let tail = tree.find_by_path("tile[0].symbols.coder_tail").unwrap();
    let pad = tree.find_by_path("tile[0].symbols.padding").unwrap();
    assert_eq!(tail.span.wire_bits(), 8);
    assert_eq!(
        tail.desc.semantics.citation_policy,
        wire_codec::CitationPolicy::Local
    );
    assert!(tail.semantics().refs().next().is_none());
    assert!(pad.semantics().refs().any(|r| r.clause == Some("9.2.3")));
    assert_eq!(tail.span.end, pad.span.start);
    assert_eq!(pad.span.start, BitPos::new(41, 5));
    assert_eq!(pad.span.end, BitPos::from_byte(payload.len()));
    assert_eq!(pad.value, SyntaxValue::UInt(0));

    *payload.last_mut().unwrap() = 1;
    let bad = Decoded::inspect_slice_with(&payload, request(&mut d, 1, &mut || false));
    assert!(matches!(bad.parsed, Err(DecodeError::Padding)));
    let bad_pad = bad.tree.find_by_path("tile[0].symbols.padding").unwrap();
    assert_eq!(bad_pad.status, NodeStatus::Invalid);
    assert_eq!(bad_pad.span, pad.span);
    assert_eq!(bad_pad.value, SyntaxValue::BytesRange { start: 41, len: 3 });
    assert_eq!(
        bad.tree.node_at_bit(BitPos::new(43, 7)),
        BitHit::Node(bad_pad.id)
    );
    assert_eq!(bad.tree.diagnostics[0].span, pad.span);
    assert_eq!(d.origins, [Some(0); 8]);
}

#[test]
fn an_arithmetic_code_ending_in_an_index_marker_needs_padding() {
    let decode = |data: &[u8]| {
        let mut c = ByteReader::new(data);
        boolean::partition(&mut c, Syntax::F.tile, Some(0), data.len(), |b| {
            Ok(b.literal(Syntax::F.tx_mode, 8))
        })
    };
    assert!(matches!(decode(&[0, 0xc0]), Err(DecodeError::Padding)));
    assert_eq!(decode(&[0, 0xc0, 0]).unwrap(), 1);
}

#[test]
fn cancelling_the_second_filter_row_keeps_the_previous_picture_and_slots() {
    // Count the checks outside filtering with the same four-tile frame.
    // Enabling the six-bit loop_filter_level adds one check per 64-pixel row.
    let count = |data: &[u8], level: u8| {
        let mut checks = 0;
        let complete = Decoded::decode_with_exact(
            data,
            request(&mut Decoder::new(), 1, &mut || {
                checks += 1;
                false
            }),
        )
        .unwrap();
        assert_eq!(complete.inspection.unwrap().filter_level, level);
        checks
    };
    let mut filtered = TILES.to_vec();
    filtered[9] |= 2;
    let total = count(&filtered, 1);
    assert_eq!(total, count(TILES, 0) + 2);

    let mut d = Decoder::new();
    let key = Decoded::decode_with_exact(KEY, request(&mut d, 1, &mut || false)).unwrap();
    let mut checks = 0;
    let read = Decoded::decode_with_exact(
        filtered.as_slice(),
        request(&mut d, 2, &mut || {
            checks += 1;
            // Stop before row two, one check before the final commit guard.
            checks == total - 1
        }),
    );
    assert!(matches!(read, Err(DecodeError::Cancelled)));
    assert_eq!(checks, total - 1);
    assert_eq!(d.origins, [Some(1); 8]);
    assert_eq!(
        (d.reader.previous.width, d.reader.previous.height),
        (16, 16)
    );
    assert!(
        d.frames
            .iter()
            .all(|frame| frame.as_ref().is_some_and(|f| Arc::ptr_eq(&key.frame, f)))
    );
    let next = Decoded::decode_with_exact(INTER, request(&mut d, 3, &mut || false)).unwrap();
    assert_eq!(next.after[0], Some(3));
}

#[test]
fn symbol_replay_skips_the_filter_and_rolls_back_cancelled_tile_history() {
    let mut syntax = SyntaxReader::default();
    let mut filtered = TILES.to_vec();
    filtered[9] |= 2;
    let mut full = 0;
    let mut decoder = Decoder::new();
    let report = Decoded::inspect_slice_with(
        &filtered,
        request(&mut decoder, 1, &mut || {
            full += 1;
            false
        }),
    );
    assert_eq!(report.parsed.unwrap().inspection.unwrap().filter_level, 1);
    let mut checks = 0;
    let symbols = ParsedFrame::inspect_slice_with(
        &filtered,
        SyntaxRequest {
            reader: &mut syntax,
            cancelled: &mut || {
                checks += 1;
                false
            },
        },
    );
    assert!(symbols.parsed.unwrap().header.is_keyframe());
    assert_eq!(report.tree.nodes, symbols.tree.nodes);
    assert_eq!(checks + 2, full, "two filter rows are pixel-only");
    let mut count = 0;
    let cancelled = ParsedFrame::decode_with_exact(
        KEY,
        SyntaxRequest {
            reader: &mut syntax,
            cancelled: &mut || {
                count += 1;
                count == 3
            },
        },
    );
    assert!(matches!(cancelled, Err(DecodeError::Cancelled)));
    assert_eq!((syntax.previous.width, syntax.previous.height), (512, 128));
    let show = ParsedFrame::decode_with_exact(
        &[0x8f][..],
        SyntaxRequest {
            reader: &mut syntax,
            cancelled: &mut || false,
        },
    )
    .unwrap();
    assert_eq!(show.used_slots, 0);
    assert!(matches!(
        show.header.kind,
        Vp9FrameHeaderKind::ShowExistingFrame {
            frame_to_show_map_idx: 7
        }
    ));
    assert_eq!(syntax.frames[7].unwrap().width, 512);
}

#[test]
fn failed_or_cancelled_frames_never_replace_the_redisplay_source() {
    let mut d = Decoder::new();
    let show = &[0x8f][..];
    assert!(matches!(
        Decoded::decode_with_exact(show, request(&mut d, 0, &mut || false)),
        Err(DecodeError::MissingReference(7))
    ));
    let key = Decoded::decode_with_exact(KEY, request(&mut d, 1, &mut || false)).unwrap();
    for (offset, mask, field) in [
        (17, 1, "zero_bit"),
        (18, 128, "compressed_header.symbols.marker"),
        (20, 128, "tile[0].symbols.marker"),
    ] {
        let mut bad = KEY.to_vec();
        bad[offset] |= mask;
        let report = Decoded::inspect_slice_with(&bad, request(&mut d, 2, &mut || false));
        assert!(matches!(
            report.parsed,
            Err(DecodeError::Marker | DecodeError::Header(Vp9CodecError::NonZeroReservedBit { .. }))
        ));
        let t = report.tree;
        let node = &t.nodes[t.diagnostics[0].node_id.index()];
        assert!(
            t.node_path(node.id).contains(field),
            "{}",
            t.node_path(node.id)
        );
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(t.diagnostics[0].span, node.span);
        assert_eq!(node.span.byte_range(), offset..offset + 1);
    }
    let mut checks = 0;
    let cancelled = Decoded::decode_with_exact(
        KEY,
        request(&mut d, 3, &mut || {
            checks += 1;
            checks == 3
        }),
    );
    assert!(matches!(cancelled, Err(DecodeError::Cancelled)));
    let repeated = Decoded::decode_with_exact(show, request(&mut d, 4, &mut || false)).unwrap();
    assert!(Arc::ptr_eq(&key.frame, &repeated.frame));
    assert_eq!(repeated.before, [Some(1); 8]);
    assert_eq!(repeated.after, repeated.before);
    assert!(repeated.inspection.is_none());
    assert_eq!(d.origin(7), Some(&1));
    let next = Decoded::decode_with_exact(INTER, request(&mut d, 5, &mut || false)).unwrap();
    assert_eq!(next.after[0], Some(5));
    assert_eq!(next.after[1..], [Some(1); 7]);
}

#[test]
fn invalid_point_does_not_consume_the_sample_budget_or_damage_references() {
    for (plane, x, y) in [(3, 0, 0), (0, 512, 0), (1, 256, 0), (2, 0, 64)] {
        let mut decoder = Decoder::new();
        let frame = Decoded::decode_with_exact(
            TILES,
            FrameRequest {
                capture: Capture::Point { plane, x, y },
                ..request(&mut decoder, 0, &mut || false)
            },
        )
        .unwrap();
        let inspection = frame.inspection.unwrap();
        assert!(!inspection.samples_limited());
        assert!(
            matches!(inspection.samples, Err(e) if e == SampleError::OutsidePicture { plane, x, y })
        );
        assert!(inspection.block(0, 0).is_some());
        assert!(frame.frame.planes[0].visible().flatten().all(|&v| v == 126));
        assert_eq!(decoder.origin(0), Some(&0));
    }
}

#[test]
fn point_capture_keeps_only_the_requested_transform_and_preserves_all_tiles() {
    let mut decoder = Decoder::new();
    let frame = Decoded::decode_with_exact(
        TILES,
        FrameRequest {
            capture: Capture::Point {
                plane: 1,
                x: 255,
                y: 63,
            },
            ..request(&mut decoder, 0, &mut || false)
        },
    )
    .unwrap();
    let inspection = frame.inspection.unwrap();
    assert!(!inspection.samples_limited());
    let samples = inspection.samples.unwrap();
    assert_eq!(samples.cell(1, 255, 63).unwrap().prediction, 128);
    assert!(samples.cell(1, 0, 0).is_none());
    assert!(samples.cell(0, 255, 63).is_none());
    assert!(samples.cell(2, 255, 63).is_none());
    assert!(samples.cell(1, usize::MAX, usize::MAX).is_none());
    assert!(frame.frame.planes[0].visible().flatten().all(|&v| v == 126));
    assert_eq!(decoder.origin(0), Some(&0));
}

#[test]
fn raw_vp9_codes_stay_distinct_from_derived_modes() {
    let f = Syntax::F;
    let frame = f
        .raw_interpolation_filter
        .descriptor()
        .semantics
        .values
        .unwrap();
    let block = f.interp_filter.descriptor().semantics.values.unwrap();
    assert_eq!(frame.lookup(0).unwrap().label, "EIGHTTAP_SMOOTH");
    assert_eq!(block.lookup(0).unwrap().label, "EIGHTTAP");
    assert_eq!(
        frame.lookup(1).unwrap().label,
        block.lookup(0).unwrap().label
    );
    assert_eq!(
        frame.lookup(0).unwrap().label,
        block.lookup(1).unwrap().label
    );
    assert!(frame.lookup(4).is_none());
    let transform = f.tx_mode.descriptor().semantics.values.unwrap();
    assert_eq!(transform.lookup(3).unwrap().label, "Extended");
    assert!(transform.lookup(4).is_none());
    let compound = f.comp_mode.descriptor().semantics.values.unwrap();
    assert_eq!(compound.lookup(1).unwrap().label, "COMPOUND_REFERENCE");
    assert!(compound.lookup(2).is_none());
    assert_eq!(
        f.comp_ref.descriptor().semantics.domain,
        Some(wire_codec::ValueDomain::Contextual)
    );
}

#[test]
fn decoded_vp9_syntax_report_exposes_fine_grained_clauses_and_locations() {
    let mut decoder = Decoder::new();
    let key_report = Decoded::inspect_slice_with(KEY, request(&mut decoder, 0, &mut || false));
    assert!(key_report.parsed.is_ok());
    let kt = key_report.tree;

    let hdr_sz = kt
        .find_by_path("uncompressed_header.header_size_in_bytes")
        .unwrap();
    assert_eq!(hdr_sz.value, SyntaxValue::UInt(2));
    assert_eq!(hdr_sz.unit(), Some("bytes"));
    assert_eq!(kt.node_at_bit(hdr_sz.span.start), BitHit::Node(hdr_sz.id));
    let hdr_refs: Vec<_> = hdr_sz.semantics().refs().map(|r| r.citation()).collect();
    assert!(hdr_refs.iter().any(|c| c == "VP9 §6.2"));
    assert!(hdr_refs.iter().any(|c| c == "VP9 §7.2"));

    let token = kt
        .find_by_path("block[0].transform[0].coefficient[0].token")
        .unwrap();
    assert_eq!(token.value, SyntaxValue::UInt(10));
    assert_eq!(kt.node_at_bit(BitPos::new(21, 2)), BitHit::Node(token.id));
    assert_eq!(token.value_info().unwrap().label, "DCT_VAL_CAT6");
    let tokens = token.desc.semantics.values.unwrap();
    assert_eq!(tokens.lookup(0).unwrap().label, "ZERO_TOKEN");
    assert!(tokens.lookup(11).is_none());
    let token_refs: Vec<_> = token.semantics().refs().map(|r| r.citation()).collect();
    assert!(token_refs.iter().any(|c| c == "VP9 §6.4.24"));
    assert!(token_refs.iter().any(|c| c == "VP9 §7.4"));

    let inter_report = Decoded::inspect_slice_with(INTER, request(&mut decoder, 1, &mut || false));
    assert!(inter_report.parsed.is_ok());
    let it = inter_report.tree;
    let inter_mode = it.find_by_path("block[0].inter_mode").unwrap();
    assert_eq!(inter_mode.value, SyntaxValue::UInt(0));
    assert_eq!(
        it.node_at_bit(inter_mode.span.start),
        BitHit::Node(inter_mode.id)
    );
    assert_eq!(inter_mode.value_info().unwrap().label, "NEARESTMV");
    assert!(
        inter_mode
            .desc
            .semantics
            .values
            .unwrap()
            .lookup(10)
            .is_none()
    );
    let mode_refs: Vec<_> = inter_mode
        .semantics()
        .refs()
        .map(|r| r.citation())
        .collect();
    assert!(mode_refs.iter().any(|c| c == "VP9 §6.4.16"));
    assert!(mode_refs.iter().any(|c| c == "VP9 §7.4"));

    let mut tile_decoder = Decoder::new();
    let tiles_report =
        Decoded::inspect_slice_with(TILES, request(&mut tile_decoder, 0, &mut || false));
    assert!(tiles_report.parsed.is_ok());
    let tt = tiles_report.tree;
    let tile_sz = tt.find_by_path("tile_size[0]").unwrap();
    assert_eq!(tile_sz.unit(), Some("bytes"));
    assert_eq!(tt.node_at_bit(tile_sz.span.start), BitHit::Node(tile_sz.id));
    assert!(
        tile_sz
            .semantics()
            .refs()
            .any(|r| r.citation() == "VP9 §6.4")
    );
}
