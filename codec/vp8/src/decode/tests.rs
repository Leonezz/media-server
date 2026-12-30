use super::*;

use wire_codec::{BitCoding, BitHit, BitPos, NodeStatus, SyntaxValue, WireInspect};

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
fn segmentation_and_intra_subblocks_use_the_coded_modes() {
    // cwebp -s 32 16 -q 35 -m 6, VP8 chunk only. Y is 16 in the left
    // macroblock and a horizontal ramp (16 + 15*x) in the right. U/V 128.
    let data = &[
        0x50, 0x03, 0x00, 0x9d, 0x01, 0x2a, 0x20, 0x00, 0x10, 0x00, 0x3f, 0x01, 0x72, 0xb0, 0x50,
        0x2b, 0x27, 0x24, 0xa2, 0xb0, 0x08, 0x01, 0x60, 0x20, 0x09, 0x69, 0x00, 0x01, 0x1e, 0xeb,
        0x36, 0xca, 0xb3, 0x7a, 0xc0, 0x00, 0xfe, 0xfd, 0x99, 0x8c, 0xe4, 0x9d, 0xa4, 0xde, 0x37,
        0x27, 0x7c, 0x68, 0x00, 0x00, 0x00, 0x00,
    ];
    let plain = Decoded::decode_with_exact(
        data.as_slice(),
        request(&mut Decoder::new(), 0, &mut || false),
    )
    .unwrap();
    let report = Decoded::inspect_slice_with(data, request(&mut Decoder::new(), 0, &mut || false));
    let frame = report.parsed.unwrap();
    assert_eq!(frame.header, plain.header);
    let a = plain.picture.unwrap();
    let b = frame.picture.unwrap();
    for component in [Component::Y, Component::U, Component::V] {
        assert_eq!(a.plane(component).samples(), b.plane(component).samples());
    }
    let mode = report
        .tree
        .find_by_path("segmentation.segment_feature_mode")
        .unwrap();
    assert_eq!(
        mode.desc.key,
        "codec-vp8/vp8_frame_syntax@1.segment_feature_mode"
    );
    assert_eq!(mode.value, SyntaxValue::Bool(true));
    assert_eq!(mode.value_info().unwrap().label, "Absolute");
    for (i, label) in [(0, "B_DC_PRED"), (1, "B_TM_PRED")] {
        let node = report
            .tree
            .find_by_path(&format!("macroblock[0].b_mode[{i}]"))
            .unwrap();
        assert_eq!(node.desc.key, "codec-vp8/vp8_frame_syntax@1.b_mode");
        assert_eq!(node.value, SyntaxValue::UInt(i));
        assert_eq!(node.value_info().unwrap().label, label);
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
        for (component, value) in [(Component::Y, 81), (Component::U, 90), (Component::V, 240)] {
            assert_eq!(a.plane(component).samples(), b.plane(component).samples());
            assert!(a.visible(component).flatten().all(|&v| v == value));
        }
        assert_eq!((a.width, a.height), (16, 16));
        let capture = frame.references;
        assert_eq!(capture.next, plain.references.next);
        assert_eq!(capture.prior, [id.checked_sub(1); 3]);
        let t = report.tree;
        // A contextual expansion replaces just the compressed data in an
        // existing record. Independent fields must keep their exact paths.
        let basic = crate::frame::Vp8Frame::inspect_slice(input).tree;
        for name in [
            "frame_tag.first_partition_size",
            "compressed_partitions",
            "compressed_partitions.control_partition",
            "compressed_partitions.token_partitions",
        ] {
            let shallow = basic.find_by_path(name).unwrap();
            let deep = t.find_by_path(name).unwrap();
            assert_eq!(basic.node_path(shallow.id), t.node_path(deep.id));
            assert_eq!(shallow.span, deep.span);
        }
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
fn alternate_copy_precedes_golden_copy_and_both_precede_refresh() {
    // One macroblock per frame. First replace Last with grey. Then copy
    // Last to Altref and Altref to Golden in the very same frame. The
    // last interframe predicts from Golden, so stale pixels would be red.
    let grey = [
        0xf1, 1, 0, 0, 0, 0, 0, 0x10, 0, 0x48, 0x98, 0x18, 0x18, 2, 0xc8, 0, 0, 0, 0, 0,
    ];
    let mut copy = grey;
    copy[6] = 9;
    copy[13..15].copy_from_slice(&[4, 0x28]);
    let mut predict = grey;
    predict[13..15].copy_from_slice(&[4, 0xd8]);
    let mut normal = Decoder::new();
    let mut traced = Decoder::new();
    for (id, input, expected) in [
        (0, KEY, [0, 0, 0]),
        (1, &grey, [1, 0, 0]),
        (2, &copy, [2, 1, 1]),
        (3, &predict, [3, 1, 1]),
    ] {
        let plain =
            Decoded::decode_with_exact(input, request(&mut normal, id, &mut || false)).unwrap();
        let report = Decoded::inspect_slice_with(input, request(&mut traced, id, &mut || false));
        let frame = report.parsed.unwrap();
        assert!(report.tree.diagnostics.is_empty());
        assert_eq!(plain.references.next, expected);
        assert_eq!(frame.references.next, expected);
        if id == 2 {
            for (name, mode, source, other) in [
                ("copy_buffer_to_alternate", 1, "Last", "Golden"),
                ("copy_buffer_to_golden", 2, "Altref", "Altref"),
            ] {
                let node = report.tree.find_by_path(name).unwrap();
                assert_eq!(node.value, SyntaxValue::UInt(mode));
                assert_eq!(node.value_info().unwrap().label, source);
                let table = node.desc.semantics.values.unwrap();
                assert_eq!(table.lookup(2).unwrap().label, other);
                assert_eq!(
                    table.lookup(3).unwrap().status,
                    wire_codec::ValueStatus::Reserved
                );
                assert!(table.lookup(4).is_none());
            }
        }
        if id == 3 {
            assert_eq!(frame.references.used, [false, true, false]);
        }
        // libvpx's decoded I420 planes. FFmpeg's native VP8 decoder
        // instead reads the pre-copy Altref for the last prediction.
        let values = if id == 0 { [81, 90, 240] } else { [128; 3] };
        for picture in [plain.picture.unwrap(), frame.picture.unwrap()] {
            for (component, value) in Component::ALL.into_iter().zip(values) {
                assert!(picture.visible(component).flatten().all(|&v| v == value));
            }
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
    // A page targeting a later partition keeps small adjacent control
    // and token pages in place, even when the token partitions interleave.
    let paged = Decoded::inspect_bytes_with_options(
        Bytes::from_static(DATA),
        request(&mut Decoder::new(), 0, &mut || false),
        wire_codec::InspectOptions::new().with_arithmetic_page(68, 2048),
    );
    paged.parsed.unwrap();
    assert_eq!(paged.tree.nodes, t.nodes);
    assert!(paged.tree.diagnostics.is_empty());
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

#[test]
fn failures_and_late_cancellation_never_publish_candidate_references() {
    let mut decoder = Decoder::new();
    let missing = Decoded::inspect_slice_with(INTER, request(&mut decoder, 1, &mut || false));
    assert!(matches!(missing.parsed, Err(DecodeError::NeedKeyframe)));
    assert_eq!(
        missing.tree.find_by_path("show_frame").unwrap().value,
        SyntaxValue::Bool(true)
    );
    assert!(decoder.history.is_none());

    let key = Decoded::decode_with_exact(KEY, request(&mut decoder, 11, &mut || false)).unwrap();
    let saved = key.picture.unwrap();
    let mut attempts = 0;
    let cancelled = Decoded::inspect_slice_with(
        KEY,
        request(&mut decoder, 12, &mut || {
            attempts += 1;
            attempts == 4
        }),
    );
    assert!(matches!(cancelled.parsed, Err(DecodeError::Cancelled)));
    assert!(
        cancelled
            .tree
            .find_by_path("macroblock[0].transform[24].more_coefficients[0]")
            .is_some()
    );
    let damaged = Decoded::decode_with_exact(&KEY[..34], request(&mut decoder, 13, &mut || false));
    assert!(matches!(damaged, Err(DecodeError::Truncated)));
    let previous = decoder.history.as_ref().unwrap();
    assert_eq!(previous.origins, [11; 3]);
    assert!(previous.sources.iter().all(|p| Arc::ptr_eq(p, &saved)));

    let mut hidden = INTER.to_vec();
    hidden[0] &= !0x10;
    let update =
        Decoded::decode_with_exact(hidden.as_slice(), request(&mut decoder, 14, &mut || false))
            .unwrap();
    assert!(update.picture.is_none());
    assert_eq!(update.references.prior, [Some(11); 3]);
    assert_eq!(update.references.next, [14, 11, 11]);
    let display =
        Decoded::decode_with_exact(INTER, request(&mut decoder, 15, &mut || false)).unwrap();
    assert_eq!(display.references.prior, update.references.next.map(Some));
    assert!(
        display
            .picture
            .unwrap()
            .visible(Component::Y)
            .flatten()
            .all(|&v| v == 81)
    );
}

#[test]
fn reserved_color_and_oversize_keyframes_are_rejected_before_picture_allocation() {
    let mut decoder = Decoder::new();
    let mut data = KEY.to_vec();
    data[10] = 0x80;
    let report = Decoded::inspect_slice_with(&data, request(&mut decoder, 0, &mut || false));
    assert!(matches!(report.parsed, Err(DecodeError::ColorSpace)));
    let color = report
        .tree
        .find_by_path("control_partition.symbols.color_space")
        .unwrap();
    assert_eq!(color.status, NodeStatus::Invalid);
    assert_eq!(color.value, SyntaxValue::Bool(true));
    assert_eq!(color.span.start, BitPos::new(10, 0));
    assert_eq!(report.tree.diagnostics[0].span, color.span);
    assert!(decoder.history.is_none());
    data[10] = KEY[10];
    data[6..10].copy_from_slice(&[0xff, 0x3f, 0xff, 0x3f]);
    let mut reader = ByteReader::new(&data[..]);
    let result = Decoded::decode_with(&mut reader, request(&mut decoder, 0, &mut || false));
    assert!(matches!(
        result,
        Err(DecodeError::Dimensions {
            width: 16383,
            height: 16383
        })
    ));
    assert_eq!(reader.into_inner(), &KEY[33..]);
    assert!(decoder.history.is_none());
}

#[test]
fn capture_budget_keeps_the_block_map_and_never_fabricates_samples() {
    let large = Geometry::new(3840, 2160).unwrap();
    let budget = Recording::start(CaptureMode::Samples, large).unwrap();
    let Recording::Map { blocks, levels } = budget else {
        panic!("missing block map")
    };
    assert_eq!(levels.unwrap_err(), ProbeError::Budget);
    assert!(blocks.capacity() >= large.count());
    for capture in [CaptureMode::None, CaptureMode::Blocks, CaptureMode::Samples] {
        let mut decoder = Decoder::<()>::new();
        let decoded = Decoded::decode_with_exact(
            KEY,
            FrameRequest {
                decoder: &mut decoder,
                origin: (),
                capture,
                cancelled: &mut || false,
            },
        )
        .unwrap();
        let display = decoded.picture.unwrap();
        assert_eq!(display.plane(Component::Y).samples(), &[81; 256]);
        if capture == CaptureMode::None {
            assert!(decoded.inspection.is_none());
            continue;
        }
        let inspect = decoded.inspection.unwrap();
        assert_eq!(inspect.block_at(15, 15).unwrap().0, 0);
        assert!(inspect.block_at(16, 0).is_none());
        assert!(matches!(
            inspect.sample(16, 0, Component::Y),
            Err(ProbeError::Outside)
        ));
        if capture == CaptureMode::Blocks {
            assert!(matches!(
                inspect.sample(0, 0, Component::Y),
                Err(ProbeError::NoSamples)
            ));
        } else {
            for (plane, value) in [(Component::Y, 81), (Component::U, 90), (Component::V, 240)] {
                let sample = inspect.sample(15, 15, plane).unwrap();
                assert_eq!(sample.selected, 15);
                assert_eq!(sample.before, [value; 16]);
                assert_eq!(sample.filtered, Some([value; 16]));
            }
        }
    }
}

#[test]
fn fractional_prediction_reports_the_actual_taps_and_signed_chroma_rounding() {
    // §18.3. A single impulse of 128 exposes the exact filter weight
    // at a quarter-sample displacement without a rounding ambiguity.
    let mut picture = Picture::new(Geometry::new(16, 16).unwrap());
    let luma = &mut picture.planes[0];
    luma.data[4 * luma.stride + 4] = 128;
    let tile = Tile {
        component: Component::Y,
        x: 4,
        y: 4,
    };
    let inter = Prediction::Inter {
        reference: Reference::Last,
        motion: Motion::New(Vector { x: 1, y: 0 }),
    };
    for (version, expected, count) in [
        (Vp8Version::BicubicNormalLoop, 108, 6),
        (Vp8Version::BilinearSimpleLoop, 96, 2),
        (Vp8Version::BilinearNoLoop, 96, 2),
    ] {
        let mut reads = Vec::new();
        let result = predictor::predict(luma, tile, inter, version, Some(0), |r| reads.push(r));
        assert_eq!(result.pixels[0], expected);
        assert_eq!(result.integer.unwrap()[0], 128);
        assert_eq!(reads.len(), count);
        let center = reads
            .iter()
            .find(|tap| tap.position == Some((4, 4)))
            .unwrap();
        assert!(matches!(center.kind, Tap::Filter([weight,128]) if weight == i16::from(expected)));
    }

    // §18.1. Half steps in a group of four round away from zero.
    // The full-pel version then clears the three low bits of each component.
    let mut vectors = [Vector::default(); 16];
    for (index, x) in [(2, -4), (3, -4), (6, -5), (7, -5)] {
        vectors[index] = Vector { x, y: -x };
    }
    let split = Motion::Split(Split::Sixteen, vectors);
    assert_eq!(split.chroma(0, false), Vector::default());
    assert_eq!(split.chroma(1, false), Vector { x: -5, y: 5 });
    assert_eq!(split.chroma(1, true), Vector { x: -8, y: 0 });
}

#[test]
fn empty_partitions_are_valid_only_when_no_symbol_reads_them() {
    // 8×8 orange, libvpx -slices 8. Only partition 0 has a row (§9.5).
    // The last length is implicit. Match libvpx when its unused padding
    // is absent, but never pad a decision from the next partition.
    const FRAME: &[u8] = &[
        0xf0, 0x02, 0x00, 0x9d, 0x01, 0x2a, 0x08, 0x00, 0x08, 0x00, 0x00, 0x47, 0x08, 0x85, 0x85,
        0x88, 0x85, 0x84, 0x88, 0xc2, 0x02, 0x02, 0x75, 0xaa, 0x03, 0xf8, 0x03, 0xfa, 0x02, 0x0d,
        0x4d, 0x18, 0x00, 0x18, 0x00, 0x00, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00,
        0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0x01, 0x00, 0x00, 0xfe, 0xfb, 0xe8, 0xff, 0xff, 0xe9,
        0xf7, 0xd9, 0x83, 0x38, 0xe7, 0xff, 0x4f, 0xc1, 0xff, 0xeb, 0x60, 0x36, 0x40, 0x14, 0xdf,
        0xf5, 0xa0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    ];
    for end in [FRAME.len(), FRAME.len() - 1] {
        let mut decoder = Decoder::new();
        let report =
            Decoded::inspect_slice_with(&FRAME[..end], request(&mut decoder, 1, &mut || false));
        let result = report.parsed.unwrap();
        let last = report.tree.find_by_path("token_partition[7]").unwrap();
        assert_eq!(last.span.byte_range(), 84..end);
        assert!(report.tree.diagnostics.is_empty());
        let picture = result.picture.unwrap();
        for (plane, value) in [(Component::Y, 165), (Component::U, 42), (Component::V, 179)] {
            assert!(picture.visible(plane).flatten().all(|&v| v == value));
        }
    }
    let mut empty_first = FRAME.to_vec();
    empty_first[33..36].fill(0);
    let mut decoder = Decoder::new();
    let mut plain = Decoder::new();
    let mut reader = ByteReader::new(empty_first.as_slice());
    let result = Decoded::decode_with(&mut reader, request(&mut plain, 2, &mut || false));
    assert!(matches!(result, Err(DecodeError::Truncated)));
    assert!(plain.history.is_none());
    let (report, remaining) = Decoded::inspect_prefix_with(
        Bytes::from(empty_first.clone()),
        request(&mut decoder, 2, &mut || false),
    );
    assert_eq!(reader.into_inner(), remaining.as_ref());
    assert!(matches!(report.parsed, Err(DecodeError::Truncated)));
    let missing = report
        .tree
        .find_by_path("token_partition[0].symbols.macroblock[0].transform[24].more_coefficients")
        .unwrap();
    for id in report.tree.ancestors_and_self(missing.id) {
        assert_eq!(
            report.tree.get(id).unwrap().status,
            NodeStatus::Truncated,
            "{}",
            report.tree.node_path(id)
        );
    }
    assert_eq!(
        report
            .tree
            .find_by_path("token_partition[1]")
            .unwrap()
            .status,
        NodeStatus::Ok
    );
    assert_eq!(missing.span.byte_range(), 54..54);
    assert_eq!(report.tree.diagnostics[0].span, missing.span);
    assert_eq!(
        report
            .tree
            .find_by_path("token_partition[1]")
            .unwrap()
            .span
            .byte_range(),
        54..55
    );
    assert!(decoder.history.is_none());
}

#[test]
fn only_newmv_applies_the_secondary_picture_edge_clamp() {
    // One 16×16 macroblock. Both frames code (+1023, -1023) in row,
    // column order with no residual. In the horizontal split the lower
    // half uses the unmodified vector from its top neighbor.
    const NEW: &[u8] = &[
        177, 2, 0, 0, 0, 160, 0, 16, 0, 48, 176, 95, 232, 3, 47, 255, 255, 214, 127, 255, 255, 68,
        0, 0, 0, 0,
    ];
    const SPLIT: &[u8] = &[
        209, 2, 0, 0, 0, 160, 0, 16, 0, 48, 176, 95, 232, 5, 48, 255, 255, 255, 89, 255, 255, 253,
        138, 0, 0, 0, 0,
    ];
    for (data, displacement) in [(NEW, 64), (SPLIT, 1023)] {
        let mut decoder = Decoder::new();
        Decoded::decode_with_exact(KEY, request(&mut decoder, 0, &mut || false)).unwrap();
        let report = Decoded::inspect_slice_with(data, request(&mut decoder, 1, &mut || false));
        let frame = report.parsed.unwrap();
        assert!(report.tree.diagnostics.is_empty());
        let map = frame.inspection.unwrap();
        for y in [0, 8, 15] {
            assert_eq!(
                map.motion(0, y, Component::Y),
                Some(Vector {
                    x: -displacement,
                    y: displacement
                })
            );
        }
        let picture = frame.picture.unwrap();
        for (c, value) in [(Component::Y, 81), (Component::U, 90), (Component::V, 240)] {
            assert!(picture.visible(c).flatten().all(|&v| v == value));
        }
    }
}

#[test]
fn padded_picture_budget_is_independent_of_capture_and_visible_area() {
    let limit = 138_240;
    for (w, h, expected) in [
        (8176, 4320, limit - 270),
        (8192, 4320, limit),
        (8191, 4319, limit),
        (16383, 2160, limit),
    ] {
        let size = Geometry::new(w, h).unwrap();
        assert_eq!(size.count(), expected);
        assert!(
            matches!(Recording::start(CaptureMode::Point(w as u32-1,h as u32-1),size),Some(Recording::Point{index:Some(i),target:None,..}) if i+1==expected)
        );
    }
    // The visible area fits. Padding each dimension first adds one column.
    assert!(8201 * 4305 < limit * 256);
    for (w, h) in [(8201, 4305), (8193, 4320), (8192, 4321), (16383, 2161)] {
        assert!(
            matches!(Geometry::new(w,h),Err(DecodeError::Dimensions{width,height}) if width==w && height==h)
        );
    }
}

#[test]
fn selected_replay_keeps_one_macroblock_and_releases_all_source_planes() {
    let mut full = Decoder::new();
    let mut point = Decoder::new();
    for (id, input) in [(0, KEY), (1, INTER)] {
        let mut never = || false;
        let mut ordinary = request(&mut full, id, &mut never);
        ordinary.capture = CaptureMode::Samples;
        let expected = Decoded::decode_with_exact(input, ordinary).unwrap();
        let mut selected = request(&mut point, id, &mut never);
        selected.capture = CaptureMode::Point(13, 14);
        let report = Decoded::inspect_slice_with(input, selected);
        assert!(report.tree.diagnostics.is_empty());
        let decoded = report.parsed.unwrap();
        assert_eq!(expected.references, decoded.references);
        let map = decoded.inspection.unwrap();
        let all = expected.inspection.unwrap();
        assert!(map.blocks().is_empty());
        assert_eq!(map.block_at(13, 14), all.block_at(13, 14));
        assert_eq!(map.sample(12, 14, Component::Y), Err(ProbeError::NoSamples));
        assert_eq!(map.sample(16, 14, Component::Y), Err(ProbeError::Outside));
        for plane in Component::ALL {
            let expected_sample = all.sample(13, 14, plane).unwrap();
            assert_eq!(map.sample(13, 14, plane).unwrap(), expected_sample);
            assert_eq!(
                expected.picture.as_ref().unwrap().plane(plane).samples(),
                decoded.picture.as_ref().unwrap().plane(plane).samples()
            );
        }
        let frame = decoded.picture.unwrap();
        drop(point.history.take());
        assert_eq!(Arc::strong_count(&frame), 1);
        // Prime the next interframe with a fresh, unobserved copy of the key.
        if id == 0 {
            Decoded::decode_with_exact(KEY, request(&mut point, 0, &mut || false)).unwrap();
        }
    }
}

#[test]
fn edge_adjustment_never_changes_a_later_predictor_or_a_nearby_fractional_tap() {
    // 32×16, two skipped-coefficient inter macroblocks. These test vectors
    // pair independently encoded ramps with explicit motion decisions.
    // The top row is from both libvpx and FFmpeg. Each remaining row
    // has the same left edge and keeps its original right macroblock.
    let check = |key: &[u8], inter: &[u8], expected: [u8; 32]| {
        let mut decoder = Decoder::new();
        let source = Decoded::decode_with_exact(key, request(&mut decoder, 0, &mut || false))
            .unwrap()
            .picture
            .unwrap();
        let mut never = || false;
        let mut selected = request(&mut decoder, 1, &mut never);
        selected.capture = CaptureMode::Point(15, 0);
        let frame = Decoded::inspect_slice_with(inter, selected).parsed.unwrap();
        let picture = frame.picture.unwrap();
        assert_eq!(picture.visible(Component::Y).next().unwrap(), expected);
        for (row, reference) in picture
            .visible(Component::Y)
            .zip(source.visible(Component::Y))
        {
            assert_eq!(&row[..16], &expected[..16]);
            assert_eq!(&row[16..], &reference[16..]);
        }
        for component in [Component::U, Component::V] {
            assert!(picture.visible(component).eq(source.visible(component)));
        }
        let evidence = frame.inspection.unwrap();
        let sample = evidence.sample(15, 0, Component::Y).unwrap();
        assert_eq!(sample.prediction[sample.selected], expected[15]);
        evidence
    };
    // The first vector is -1023. At the second macroblock the predictor
    // is limited to -128 and a +128 delta therefore yields zero.
    let map = check(
        &[
            240, 3, 0, 157, 1, 42, 32, 0, 16, 0, 0, 71, 8, 133, 133, 136, 133, 132, 136, 2, 2, 1,
            216, 4, 169, 3, 248, 3, 94, 7, 79, 247, 122, 223, 59, 123, 108, 74, 142, 8, 64, 254,
            255, 254, 178, 138, 82, 144, 145, 153, 31, 221, 144, 95, 255, 247, 32, 31, 246, 64, 63,
            236, 128, 127, 9, 255, 252, 91, 20, 134, 222, 217, 180, 249, 161, 219, 54, 69, 0, 0,
        ],
        &[
            145, 2, 0, 0, 0, 160, 0, 16, 0, 48, 176, 95, 232, 0, 229, 255, 255, 252, 37, 186, 208,
            0, 0, 0, 0,
        ],
        [
            30, 30, 30, 30, 30, 30, 30, 30, 30, 30, 30, 30, 30, 30, 30, 30, 126, 131, 139, 144,
            150, 155, 163, 168, 174, 179, 187, 192, 198, 203, 211, 216,
        ],
    );
    assert_eq!(
        map.motion(15, 0, Component::Y),
        Some(Vector { x: -64, y: 0 })
    );
    assert!(matches!(
        map.block_at(15, 0).unwrap().1.prediction,
        Prediction::Inter {
            motion: Motion::New(Vector { x: -1023, y: 0 }),
            ..
        }
    ));
    // Just one quarter-pixel outside the one-MB boundary the positive
    // tail of a six-tap phase still reads the second source pixel.
    let map = check(
        &[
            208, 2, 0, 157, 1, 42, 32, 0, 16, 0, 0, 71, 8, 133, 133, 136, 133, 132, 136, 2, 2, 2,
            117, 170, 2, 9, 145, 132, 131, 127, 47, 64, 254, 255, 42, 95, 253, 192, 243, 255, 234,
            79, 255, 247, 17, 11, 79, 253, 200, 7, 253, 144, 15, 251, 32, 31, 194, 127, 197, 177,
            72, 106, 64,
        ],
        &[
            17, 2, 0, 0, 0, 160, 0, 16, 0, 48, 176, 95, 232, 0, 206, 221, 144, 0, 0, 0, 0,
        ],
        [
            33, 33, 33, 33, 33, 33, 33, 33, 33, 33, 33, 33, 33, 33, 33, 36, 215, 215, 215, 215,
            215, 215, 215, 215, 215, 215, 215, 215, 215, 215, 215, 215,
        ],
    );
    assert_eq!(
        map.motion(15, 0, Component::Y),
        Some(Vector { x: -65, y: 0 })
    );
}

#[test]
fn decoded_vp8_syntax_report_exposes_fine_grained_rfc6386_clauses_and_locations() {
    let mut decoder = Decoder::new();
    let report = Decoded::inspect_slice_with(KEY, request(&mut decoder, 0, &mut || false));
    assert!(report.parsed.is_ok());
    let t = report.tree;

    let filter = t.find_by_path("loop_filter.loop_filter_level").unwrap();
    assert_eq!(filter.value, SyntaxValue::UInt(1));
    assert_eq!(t.node_at_bit(filter.span.start), BitHit::Node(filter.id));
    let filter_refs: Vec<_> = filter.semantics().refs().map(|r| r.citation()).collect();
    assert!(filter_refs.iter().any(|c| c == "RFC 6386 §19.2"));
    assert!(filter_refs.iter().any(|c| c == "RFC 6386 §9.4"));
    assert!(filter.doc().is_some());

    let y_mode = t.find_by_path("macroblock[0].y_mode").unwrap();
    assert_eq!(t.node_at_bit(y_mode.span.start), BitHit::Node(y_mode.id));
    let modes = y_mode.desc.semantics.values.unwrap();
    assert_eq!(modes.lookup(4).unwrap().label, "B_PRED");
    assert!(modes.lookup(5).is_none());
    assert_eq!(y_mode.value_info().unwrap().label, "DC_PRED");
    let chroma = t.find_by_path("macroblock[0].uv_mode").unwrap();
    assert!(chroma.desc.semantics.values.unwrap().lookup(4).is_none());
    let direction = Syntax::F.b_mode.descriptor().semantics.values.unwrap();
    assert_eq!(direction.lookup(1).unwrap().label, "B_TM_PRED");
    assert_eq!(direction.lookup(9).unwrap().label, "B_HU_PRED");
    assert_eq!(modes.lookup(1).unwrap().label, "V_PRED");
    let y_mode_refs: Vec<_> = y_mode.semantics().refs().map(|r| r.citation()).collect();
    assert!(y_mode_refs.iter().any(|c| c == "RFC 6386 §11.2"));
    assert!(y_mode_refs.iter().any(|c| c == "RFC 6386 §19.3"));

    let token = t
        .find_by_path("macroblock[0].transform[24].more_coefficients[0]")
        .unwrap();
    assert_eq!(token.value, SyntaxValue::Bool(true));
    assert_eq!(t.node_at_bit(BitPos::new(33, 1)), BitHit::Node(token.id));
    let token_refs: Vec<_> = token.semantics().refs().map(|r| r.citation()).collect();
    assert!(token_refs.iter().any(|c| c == "RFC 6386 §13.2"));
    assert!(token_refs.iter().any(|c| c == "RFC 6386 §19.3"));
}
