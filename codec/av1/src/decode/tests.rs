use std::{collections::VecDeque, sync::Arc};

use bytes::Bytes;
use wire_codec::{
    BitHit, BitPos, ByteReader, NodeStatus, SyntaxValue, WireCodecError, WireDecodeWith,
    WireInspectWith,
};

use super::{
    Capture, DecodeError, DecodedObu, Decoder, ObuRequest, ParsedObu, SyntaxReader, SyntaxRequest,
    Unit, tiles::TileError,
};
use crate::{errors::Av1CodecError, seq::Av1SequenceHeader};

mod profiles;

// Three red 16x16 frames, aomenc --cpu-used=8 --cq-level=28 --lag-in-frames=0.
// The sequence payload excludes its envelope. Each frame includes its own
// OBU type and size. dav1d produces Y=81, Cb=90, Cr=240 for every sample.
const SEQ: &[u8] = &[0, 0, 0, 1, 0x9f, 0xf9, 0xb5, 0xf3, 0, 0x80];
const KEY: &[u8] = &[
    0x32, 0x16, 0x10, 0, 0x8c, 0, 0, 2, 0, 0, 0, 0, 0x57, 0xb6, 0xd8, 0xb6, 0x1c, 0xe3, 0xc0, 0x1a,
    0xef, 0xed, 0xf5, 0x80,
];
const INTER: &[u8] = &[
    0x32, 0x12, 0x30, 3, 0xc0, 0x80, 0, 0, 0x46, 0xb8, 0, 0, 2, 0x40, 0, 0, 0x80, 0, 0x76, 0x90,
];
const NEXT: &[u8] = &[
    0x32, 0x12, 0x30, 4, 1, 4, 0, 0, 0x46, 0xb8, 0, 0, 2, 0x40, 0, 0, 0x80, 0, 0x75, 0x40,
];

fn decoder(seq: &[u8]) -> Decoder {
    Decoder::new(Av1SequenceHeader::parse_payload(seq).unwrap()).unwrap()
}

fn request<'a, 'b>(
    decoder: &'a mut Decoder,
    cancelled: &'b mut dyn FnMut() -> bool,
) -> ObuRequest<'a, 'b> {
    ObuRequest {
        decoder,
        capture: Capture::Samples,
        render: true,
        cancelled,
    }
}

fn read(decoder: &mut Decoder, bytes: &[u8]) -> Result<Option<Unit>, DecodeError> {
    Ok(DecodedObu::decode_with_exact(bytes, request(decoder, &mut || false))?.picture)
}

fn red(unit: &Unit) {
    let display = unit.display.as_ref().unwrap();
    assert_eq!(
        (display.width, display.height, display.bit_depth),
        (16, 16, 8)
    );
    assert!(Arc::ptr_eq(display, &unit.reference));
    for (plane, value) in display.planes.iter().zip([81, 90, 240]) {
        assert!(plane.rows().flatten().all(|&v| v == value));
    }
}

// The red frame vectors with three-bit frame IDs and two-bit deltas.
// Every inter frame references key 7 in slot 0 and refreshes no slots.
const ID_SEQ: &[u8] = &[0, 0, 0, 1, 0x9f, 0xfc, 3, 0x6b, 0xe6, 1, 0];
const KEY_7: &[u8] = &[
    0x32, 0x17, 0x13, 0x80, 0x11, 0x80, 0, 0, 0x40, 0, 0, 0, 0, 0x57, 0xb6, 0xd8, 0xb6, 0x1c, 0xe3,
    0xc0, 0x1a, 0xef, 0xed, 0xf5, 0x80,
];
const INTER_0: &[u8] = &[
    0x32, 0x14, 0x30, 0, 0x78, 0, 0, 0, 0, 0, 0x23, 0x5c, 0, 0, 1, 0x20, 0, 0, 0x40, 0, 0x76, 0x90,
];
const INTER_1: &[u8] = &[
    0x32, 0x14, 0x30, 0x40, 0x78, 0, 0x21, 8, 0x42, 0x10, 0xa3, 0x5c, 0, 0, 1, 0x20, 0, 0, 0x40, 0,
    0x76, 0x90,
];
const INTER_3: &[u8] = &[
    0x32, 0x14, 0x30, 0xc0, 0x78, 0, 0x63, 0x18, 0xc6, 0x31, 0xa3, 0x5c, 0, 0, 1, 0x20, 0, 0, 0x40,
    0, 0x76, 0x90,
];
const HIDDEN_6: &[u8] = &[
    0x32, 0x18, 8, 0xc0, 0, 0x24, 0x60, 0, 0, 0x10, 0, 0, 0, 0, 0x57, 0xb6, 0xd8, 0xb6, 0x1c, 0xe3,
    0xc0, 0x1a, 0xef, 0xed, 0xf5, 0x80,
];
const HIDDEN_7: &[u8] = &[
    0x32, 0x18, 8, 0xe0, 0, 0x44, 0x60, 0, 0, 0x10, 0, 0, 0, 0, 0x57, 0xb6, 0xd8, 0xb6, 0x1c, 0xe3,
    0xc0, 0x1a, 0xef, 0xed, 0xf5, 0x80,
];

fn assert_invalid_id(error: DecodeError) {
    assert!(
        matches!(
            error,
            DecodeError::Header(Av1CodecError::InvalidFrameHeader {
                field: "current_frame_id",
                ..
            })
        ),
        "{error:?}"
    );
}

#[test]
fn frame_ids_advance_on_commit_even_without_a_slot_refresh() {
    let mut full = decoder(ID_SEQ);
    let mut syntax = SyntaxReader::new(full.sequence().clone());
    // Repeated shown keys reset the sequence. A delta of four leaves the
    // reference valid, but is exactly half the frame-ID range and illegal.
    for (obu, valid) in [
        (KEY_7, true),
        (KEY_7, true),
        (INTER_3, false),
        (INTER_0, true),
        (INTER_0, false),
        (INTER_1, true),
    ] {
        if obu == INTER_0 && valid {
            let extra = [obu, &[0]].concat();
            assert!(matches!(
                read(&mut full, &extra),
                Err(DecodeError::Wire(WireCodecError::TrailingBytes(1)))
            ));
        }
        let report = ParsedObu::inspect_slice_with(
            obu,
            SyntaxRequest {
                reader: &mut syntax,
                cancelled: &mut || false,
            },
        );
        let node = report
            .tree
            .find_by_path("payload.uncompressed_header.current_frame_id")
            .unwrap();
        assert_eq!(node.span.wire_bits(), 3);
        assert_eq!(
            report.tree.node_at_bit(node.span.start),
            BitHit::Node(node.id)
        );
        if valid {
            let picture = read(&mut full, obu).unwrap().unwrap();
            red(&picture);
            assert_eq!(
                report.parsed.unwrap().picture.unwrap().header,
                picture.header
            );
        } else {
            assert_invalid_id(read(&mut full, obu).err().unwrap());
            assert_invalid_id(report.parsed.err().unwrap());
            assert_eq!(node.status, NodeStatus::Invalid);
            assert_eq!(node.span.start.to_wire_bits(), 23);
        }
    }
}

#[test]
fn only_a_key_redisplay_loads_the_saved_frame_id() {
    let mut full = decoder(ID_SEQ);
    // A hidden key is exempt only when it is the first frame (§7.6).
    read(&mut full, HIDDEN_6).unwrap();
    assert_invalid_id(read(&mut full, HIDDEN_6).err().unwrap());
    read(&mut full, HIDDEN_7).unwrap();
    let shown = read(&mut full, &[0x1a, 1, 0x8d]).unwrap().unwrap();
    assert_eq!((shown.redisplay, shown.refresh), (Some(0), 0xff));
    read(&mut full, HIDDEN_7).unwrap();

    read(&mut full, KEY_7).unwrap();
    let mut refresh = INTER_0.to_vec();
    refresh[5] = 0x10; // refresh_frame_flags = 2.
    read(&mut full, &refresh).unwrap();
    read(&mut full, INTER_1).unwrap();
    let shown = read(&mut full, &[0x1a, 1, 0x91]).unwrap().unwrap();
    assert_eq!((shown.redisplay, shown.refresh), (Some(1), 0));
    assert_invalid_id(read(&mut full, INTER_1).err().unwrap());
}

#[test]
fn inherited_segment_map_survives_merged_then_split_blocks() {
    // 8x8, hand-authored tile symbols. The first key assigns ALT_Q +48 on
    // the right. The next two pictures disable map updates, first merging
    // four leaves and refreshing slot 1, then splitting from that slot.
    // The final luma transforms have identical IDTX coefficients. dav1d
    // reconstructs 156 on the left and 184 on the right at their origins.
    // The second key has no segmentation map, so all IDs must be zero.
    let seq: &[u8] = &[0, 0, 0, 1, 0x9b, 0xb9, 0xb5, 0xf3, 0, 0x80];
    let segmented: &[u8] = &[
        0x32, 0x19, 0x10, 1, 0x8c, 4, 2, 0x30, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0xed, 0xac,
        0x4e, 0xaa, 0xde, 0x30,
    ];
    let merge: &[u8] = &[
        0x32, 0x13, 0x30, 2, 0, 0x80, 0, 0, 0x46, 0xb8, 4, 0, 0, 0x90, 0, 0, 0x20, 0, 0, 0x2d, 0xc0,
    ];
    let split: &[u8] = &[
        0x32, 0x18, 0x30, 4, 1, 4, 0, 0, 0x46, 0xb8, 4, 0, 0, 0x90, 0, 0, 0x20, 0, 0xee, 0x78,
        0x10, 0x89, 0x91, 0xe2, 0x0e, 0x20,
    ];
    let plain: &[u8] = &[0x32, 0x0b, 0x10, 1, 0x8c, 0, 0, 2, 0, 0, 0, 5, 0x48];
    for (key, has_map, sample) in [(segmented, true, 184), (plain, false, 156)] {
        let mut full = decoder(seq);
        let mut symbols = SyntaxReader::new(full.sequence().clone());
        let mut untraced = SyntaxReader::new(full.sequence().clone());
        let parse = |reader: &mut SyntaxReader, bytes: &[u8]| {
            ParsedObu::decode_with_exact(
                bytes,
                SyntaxRequest {
                    reader,
                    cancelled: &mut || false,
                },
            )
        };
        for (index, bytes) in [key, merge, split].into_iter().enumerate() {
            if index == 2 {
                // A failed replacement key must not erase the refreshed map.
                let extra = [plain, &[0]].concat();
                assert!(matches!(
                    parse(&mut untraced, &extra),
                    Err(DecodeError::Wire(WireCodecError::TrailingBytes(1)))
                ));
                assert!(matches!(
                    read(&mut full, &extra),
                    Err(DecodeError::Wire(WireCodecError::TrailingBytes(1)))
                ));
            }
            let parsed = parse(&mut untraced, bytes).unwrap().picture.unwrap();
            let traced = ParsedObu::inspect_slice_with(
                bytes,
                SyntaxRequest {
                    reader: &mut symbols,
                    cancelled: &mut || false,
                },
            );
            let syntax = traced.parsed.unwrap().picture.unwrap();
            let picture = read(&mut full, bytes).unwrap().unwrap();
            assert_eq!(parsed.header, syntax.header);
            assert_eq!(parsed.tiles, syntax.tiles);
            assert_eq!(syntax.header, picture.header);
            assert_eq!(syntax.tiles, picture.inspection.unwrap().tiles);
            let map = traced.tree.find_by_path(
                "payload.uncompressed_header.segmentation_params.segmentation_update_map",
            );
            if index == 0 {
                assert!(map.is_none());
            } else {
                let map = map.unwrap();
                assert_eq!(map.value, SyntaxValue::Bool(false));
                assert_eq!(
                    traced.tree.node_at_bit(map.span.start),
                    BitHit::Node(map.id)
                );
                assert_eq!(syntax.header.ref_frame_idx[0], (index - 1) as u8);
            }
            let expected: &[(u8, u8)] = match index {
                0 if !has_map => &[(0, 24)],
                0 => &[(0, 24), (1, 72), (0, 24), (1, 72)],
                1 => &[(0, 112)],
                _ if !has_map => &[(0, 112); 4],
                _ => &[(0, 112), (1, 160), (0, 112), (1, 160)],
            };
            let actual = syntax.tiles[0]
                .blocks
                .iter()
                .map(|b| (b.segment, b.qindex))
                .collect::<Vec<_>>();
            assert_eq!(actual, expected);
            for (i, b) in syntax.tiles[0].blocks.iter().enumerate() {
                let side = if expected.len() == 1 { 8 } else { 4 };
                assert_eq!((b.width, b.height), (side, side));
                assert_eq!((b.x, b.y), (i as u16 % 2 * 4, i as u16 / 2 * 4));
            }
            for (plane, p) in picture.display.unwrap().planes.iter().enumerate() {
                for (y, row) in p.rows().enumerate() {
                    for (x, &v) in row.iter().enumerate() {
                        let expected = if index == 2 && plane == 0 && y % 4 == 0 && x % 4 == 0 {
                            if x == 0 { 156 } else { sample }
                        } else {
                            128
                        };
                        assert_eq!(v, expected, "frame {index}, plane {plane} ({x}, {y})");
                    }
                }
            }
        }
    }
}

#[test]
fn prediction_uses_the_retained_sources_and_rejects_inconsistent_observations() {
    use super::{PredictionError, Tap};
    let mut decoder = decoder(SEQ);
    let mut key = read(&mut decoder, KEY)
        .unwrap()
        .unwrap()
        .inspection
        .unwrap();
    let key_reads = key.prediction(0, 0, 0).unwrap();
    assert_eq!(key_reads.len(), 1);
    assert_eq!(key_reads[0].reads.len(), 1);
    let fallback = key_reads[0].reads[0];
    assert_eq!(
        (fallback.tap, fallback.at, fallback.value),
        (Tap::Center, None, 128)
    );
    assert!(matches!(
        key.prediction(1, 8, 0),
        Err(PredictionError::OutsidePicture)
    ));
    assert!(matches!(
        key.prediction(3, 0, 0),
        Err(PredictionError::OutsidePicture)
    ));
    let samples = key.samples.as_mut().unwrap();
    samples
        .reconstruction
        .cell_mut(0, samples.before.planes[0].stride, 0, 0)
        .unwrap()
        .prediction ^= 1;
    assert!(matches!(
        key.prediction(0, 0, 0),
        Err(PredictionError::Mismatch)
    ));
    let mut inter = read(&mut decoder, INTER)
        .unwrap()
        .unwrap()
        .inspection
        .unwrap();
    for (plane, value) in [81, 90, 240].into_iter().enumerate() {
        let inputs = inter.prediction(plane, 3, 4).unwrap();
        let source = inputs[0].source.as_ref().unwrap();
        assert!(source.slot.is_some());
        assert_eq!(inputs[0].prediction, Some(value));
        let tap = inputs[0].reads[0];
        assert_eq!(
            (tap.at, tap.value, tap.tap),
            (Some((3, 4)), value, Tap::Fir([128, 128]))
        );
    }
    inter.samples.as_mut().unwrap().references.fill(None);
    assert!(matches!(
        inter.prediction(0, 3, 4),
        Err(PredictionError::MissingReference)
    ));
    inter.samples = Err(super::SampleError::NotRequested);
    assert!(matches!(
        inter.prediction(0, 3, 4),
        Err(PredictionError::Unavailable)
    ));
}

#[test]
fn split_buffers_and_inspection_commit_the_same_reference_chain() {
    let mut plain = decoder(SEQ);
    let mut trace = decoder(SEQ);
    let mut syntax = SyntaxReader::new(plain.sequence().clone());
    for (i, obu) in [KEY, INTER, NEXT].into_iter().enumerate() {
        let mut buf = VecDeque::with_capacity(obu.len());
        for &b in obu[..=i].iter().rev() {
            buf.push_front(b);
        }
        buf.extend(&obu[i + 1..]);
        assert!(!buf.as_slices().1.is_empty());
        let mut r = ByteReader::new(buf);
        let unit = DecodedObu::decode_with(&mut r, request(&mut plain, &mut || false))
            .unwrap()
            .picture
            .unwrap();
        assert!(r.is_empty());
        red(&unit);
        let report = DecodedObu::inspect_slice_with(obu, request(&mut trace, &mut || false));
        let checked = report.parsed.unwrap().picture.unwrap();
        let symbols = ParsedObu::inspect_slice_with(
            obu,
            SyntaxRequest {
                reader: &mut syntax,
                cancelled: &mut || false,
            },
        );
        let picture = symbols.parsed.unwrap().picture.unwrap();
        assert_eq!(symbols.tree.nodes, report.tree.nodes);
        assert_eq!(picture.header, unit.header);
        assert_eq!(picture.tiles, unit.inspection.as_ref().unwrap().tiles);
        assert_eq!(
            (picture.refresh, picture.invalidated, picture.redisplay),
            (unit.refresh, unit.invalidated, unit.redisplay)
        );
        red(&checked);
        assert_eq!(unit.header, checked.header);
        assert_eq!((unit.refresh, unit.used), (checked.refresh, checked.used));
        assert_eq!(
            unit.inspection.unwrap().tiles,
            checked.inspection.unwrap().tiles
        );
        assert_eq!(report.tree.nodes[0].span.byte_range(), 0..obu.len());
        assert!(!report.tree.is_partial());
        let show = report
            .tree
            .find_by_path("payload.uncompressed_header.show_existing_frame")
            .unwrap();
        assert_eq!(show.value, SyntaxValue::Bool(false));
        assert_eq!(
            (show.span.start, show.span.wire_bits()),
            (BitPos::from_byte(2), 1)
        );
        assert_eq!(
            report.tree.node_at_bit(show.span.start),
            BitHit::Node(show.id)
        );
        // FFmpeg trace_headers places the last header bit at 87/143.
        let q = report
            .tree
            .find_by_path("payload.uncompressed_header.quantization_params.base_q_idx")
            .unwrap();
        assert_eq!(
            (q.span.start.to_wire_bits(), q.value.clone()),
            if i == 0 {
                (33, SyntaxValue::UInt(24))
            } else {
                (73, SyntaxValue::UInt(112))
            }
        );
        let encoded = report
            .tree
            .find_by_path("payload.tile[0].tile_data")
            .unwrap();
        assert_eq!(
            encoded.span.byte_range(),
            if i == 0 { 11..24 } else { 18..20 }
        );
        let end = report
            .tree
            .find_by_path("payload.tile[0].tile_data.symbols.trailing_one_bit")
            .unwrap();
        assert_eq!(end.span.byte_range(), obu.len() - 1..obu.len());
        assert_eq!(
            report.tree.node_at_bit(end.span.start),
            BitHit::Node(end.id)
        );
        for n in &report.tree.nodes {
            let mut pos = n.span.start;
            let mut children = report
                .tree
                .nodes
                .iter()
                .filter(|c| c.parent == Some(n.id))
                .peekable();
            if children.peek().is_none() {
                continue;
            }
            for child in children {
                assert_eq!(child.span.start, pos, "{}", child.name());
                assert!(child.span.end <= n.span.end);
                pos = child.span.end;
            }
            assert_eq!(pos, n.span.end, "{}", n.name());
        }
    }
}

#[test]
fn superblock_deltas_and_rectangular_eob_retain_their_arithmetic_prefixes() {
    use wire_codec::{BitCoding, ValueKey};

    // aomenc 3.15.3, one 16x16 I420 frame (Y halves 65/145, U=80+6x+2y, V=128),
    // --cpu-used=5 --end-usage=q --cq-level=18 --deltaq-mode=6 --delta-lf-mode=1.
    let seq = &[0x18, 0x0c, 0xff, 0xdb, 0, 0x80];
    let obu = &[
        0x32, 0x1c, 0x45, 0x20, 0x12, 0x80, 0, 0x48, 0, 0, 0x40, 0xa2, 0x4f, 0x35, 0x33, 0x66,
        0xad, 0xde, 0xe5, 0xb1, 0x6c, 0x1d, 0x4b, 0x9f, 0x27, 0xdc, 0xc6, 0x9a, 0xde, 0x0e,
    ];
    let plain = read(&mut decoder(seq), obu).unwrap().unwrap();
    let report = DecodedObu::inspect_slice_with(obu, request(&mut decoder(seq), &mut || false));
    let traced = report.parsed.unwrap().picture.unwrap();
    assert!(!report.tree.is_partial());
    assert_eq!(plain.header, traced.header);
    let inspection = plain.inspection.unwrap();
    assert_eq!(inspection.tiles, traced.inspection.unwrap().tiles);
    let tile = &inspection.tiles[0];
    assert_eq!(tile.bounds.range, 11..obu.len());
    // Escape suffixes give -31 at resolution 0 and -3 at resolution 1.
    // Both blocks share these adjustments. U's first EOB has extra bits 001.
    assert_eq!(plain.header.quant.base_q_idx, 72);
    assert_eq!(
        (plain.header.delta_q_res, plain.header.delta_lf_res),
        (0, 1)
    );
    assert_eq!(tile.blocks.len(), 2);
    for block in &tile.blocks {
        assert_eq!((block.qindex, block.delta_lf), (41, [-6; 4]));
    }
    let tx = &tile.transforms[2];
    assert_eq!((tx.plane, tx.width, tx.height, tx.eob), (1, 8, 4, 10));
    for frame in [plain.display.unwrap(), traced.display.unwrap()] {
        // First U row from independent libdav1d reconstruction.
        assert_eq!(
            frame.planes[1].rows().next().unwrap(),
            &[81, 85, 92, 98, 104, 110, 117, 121]
        );
    }

    for (field, bits, code, table, label) in [
        ("delta_q_abs", 91..100, 3, "av1.delta_magnitude", "Escape"),
        ("delta_lf_abs", 108..117, 3, "av1.delta_magnitude", "Escape"),
        (
            "transform[2].eob_pt_32",
            167..170,
            4,
            "av1.eob_pt_32",
            "EOB 9-16",
        ),
    ] {
        let path = format!("payload.tile[0].tile_data.symbols.block[0].{field}");
        let node = report.tree.find_by_path(&path).unwrap();
        assert_eq!(node.coding, BitCoding::Arithmetic);
        assert_eq!(node.value, SyntaxValue::UInt(code));
        assert_eq!(node.desc.semantics.values.unwrap().name, table);
        let row = node.value_info().unwrap();
        assert_eq!((row.key, row.label), (ValueKey::Exact(code), label));
        assert_eq!(
            node.span.start.to_wire_bits()..node.span.end.to_wire_bits(),
            bits
        );
        assert_eq!(
            report.tree.node_at_bit(node.span.start),
            BitHit::Node(node.id)
        );

        // Shorten the tile inside this symbol while keeping its OBU envelope valid.
        let end = bits.end as usize / 8;
        let mut short = obu[..end].to_vec();
        short[1] = (end - 2) as u8;
        let short = Bytes::from(short);
        let mut reader = ByteReader::new(short.clone());
        let plain = DecodedObu::decode_with(&mut reader, request(&mut decoder(seq), &mut || false));
        let (partial, rest) =
            DecodedObu::inspect_prefix_with(short, request(&mut decoder(seq), &mut || false));
        assert_eq!(reader.remaining(), rest.len());
        for result in [plain, partial.parsed] {
            assert!(
                matches!(result, Err(DecodeError::Tile(TileError::Truncated { bit }))
                if bit == (end - tile.bounds.range.start) * 8)
            );
        }
        let incomplete = partial.tree.find_by_path(&path).unwrap();
        assert_eq!(incomplete.span.start, node.span.start);
        assert_eq!(incomplete.span.end, BitPos::from_byte(end));
        assert_eq!(incomplete.status, NodeStatus::Truncated);
        assert_eq!(incomplete.value, SyntaxValue::Incomplete);
        assert!(incomplete.value_info().is_none());
    }
}

#[test]
fn every_truncated_obu_retains_the_bounded_prefix_and_does_not_publish() {
    let mut plain = decoder(SEQ);
    let mut trace = decoder(SEQ);
    for len in 0..KEY.len() {
        let mut reader = ByteReader::new(&KEY[..len]);
        let error = DecodedObu::decode_with(&mut reader, request(&mut plain, &mut || false))
            .err()
            .unwrap();
        let (report, rest) = DecodedObu::inspect_prefix_with(
            Bytes::from_static(&KEY[..len]),
            request(&mut trace, &mut || false),
        );
        let traced = report.parsed.err().unwrap();
        assert_eq!(reader.remaining(), rest.len());
        assert_eq!(error.to_string(), traced.to_string());
        if len >= 2 {
            assert!(
                matches!(error, DecodeError::Header(Av1CodecError::TruncatedObu{declared_len:22,remaining,..}) if remaining==len-2)
            );
            let body = report.tree.find_by_path("payload").unwrap();
            assert_eq!(body.status, NodeStatus::Truncated);
            assert_eq!(body.span.byte_range(), 2..len);
            assert_eq!(
                report.tree.find_by_path("obu_size").unwrap().value,
                SyntaxValue::UInt(22)
            );
            assert!(report.tree.diagnostics.iter().any(|d| d.node_id == body.id));
        } else {
            assert!(matches!(
                error,
                DecodeError::Header(Av1CodecError::Wire(WireCodecError::UnexpectedEof { .. }))
            ));
        }
    }
    for d in [&mut plain, &mut trace] {
        assert!(matches!(read(d, INTER), Err(DecodeError::Header(_))));
        red(&read(d, KEY).unwrap().unwrap());
        red(&read(d, INTER).unwrap().unwrap());
    }
}

#[test]
fn syntax_only_cancellation_and_group_failure_cannot_publish_partial_history() {
    let mut reader = SyntaxReader::new(decoder(SEQ).sequence().clone());
    let mut count = 0;
    let mut stop = || {
        count += 1;
        false
    };
    let request = SyntaxRequest {
        reader: &mut reader,
        cancelled: &mut stop,
    };
    assert!(
        ParsedObu::decode_with_exact(KEY, request)
            .unwrap()
            .picture
            .is_some()
    );
    assert!(count > 2);

    // A cancellation at the last checkpoint must leave the decoder with
    // no references for the following inter picture.
    let mut reader = SyntaxReader::new(decoder(SEQ).sequence().clone());
    let mut attempts = 0;
    let mut stop = || {
        attempts += 1;
        attempts == count
    };
    let report = ParsedObu::inspect_slice_with(
        KEY,
        SyntaxRequest {
            reader: &mut reader,
            cancelled: &mut stop,
        },
    );
    assert!(matches!(
        report.parsed,
        Err(DecodeError::Tile(TileError::Cancelled))
    ));
    assert!(
        report
            .tree
            .find_by_path("payload.tile[0].tile_data.symbols.trailing_one_bit")
            .is_some()
    );
    let read = |r: &mut SyntaxReader, data: &[u8]| {
        ParsedObu::decode_with_exact(
            data,
            SyntaxRequest {
                reader: r,
                cancelled: &mut || false,
            },
        )
        .map(|obu| obu.picture)
    };
    assert!(matches!(
        read(&mut reader, INTER),
        Err(DecodeError::Header(Av1CodecError::MissingReference { .. }))
    ));
    assert!(read(&mut reader, KEY).unwrap().is_some());
    assert!(read(&mut reader, INTER).unwrap().is_some());

    let mut reader = SyntaxReader::new(decoder(WIDE).sequence().clone());
    assert!(read(&mut reader, HEADER).unwrap().is_none());
    assert!(read(&mut reader, LEFT).unwrap().is_none());
    assert!(matches!(
        read(&mut reader, LEFT),
        Err(DecodeError::Header(_))
    ));
    assert!(matches!(
        read(&mut reader, RIGHT),
        Err(DecodeError::Assembly(_))
    ));
    assert!(read(&mut reader, HEADER).unwrap().is_none());
    assert!(read(&mut reader, LEFT).unwrap().is_none());
    let completed = read(&mut reader, RIGHT).unwrap().unwrap();
    assert_eq!((completed.refresh, completed.tiles.len()), (0xff, 2));
}

#[test]
fn trailing_data_and_late_cancellation_cannot_refresh_slots() {
    let mut count = 0;
    let control = DecodedObu::decode_with_exact(
        KEY,
        request(&mut decoder(SEQ), &mut || {
            count += 1;
            false
        }),
    )
    .unwrap();
    assert!(count > 2);
    red(&control.picture.unwrap());
    for traced in [false, true] {
        let mut d = decoder(SEQ);
        let original = read(&mut d, KEY).unwrap().unwrap().reference;
        let mut attempts = 0;
        let mut stop = || {
            attempts += 1;
            attempts == count
        };
        let req = request(&mut d, &mut stop);
        let result = if traced {
            DecodedObu::inspect_slice_with(KEY, req).parsed
        } else {
            DecodedObu::decode_with_exact(KEY, req)
        };
        assert!(matches!(
            result,
            Err(DecodeError::Tile(TileError::Cancelled))
        ));
        let extra = [KEY, &[0xaa]].concat();
        let mut running = || false;
        let req = request(&mut d, &mut running);
        let result = if traced {
            DecodedObu::inspect_slice_with(&extra, req).parsed
        } else {
            DecodedObu::decode_with_exact(&extra[..], req)
        };
        assert!(matches!(
            result,
            Err(DecodeError::Wire(WireCodecError::TrailingBytes(1)))
        ));
        let next = read(&mut d, INTER).unwrap().unwrap();
        let samples = next.inspection.as_ref().unwrap().samples.as_ref().unwrap();
        assert!(
            samples
                .references
                .iter()
                .all(|slot| Arc::ptr_eq(slot.as_ref().unwrap(), &original))
        );
        red(&next);
    }
}

// Neutral 128x64 key frame, two aomenc tile groups. A frame header
// copy can appear between groups, without consuming a tile index.
const WIDE: &[u8] = &[0, 0, 0, 3, 0x2f, 0xff, 0xcd, 0xaf, 0x98, 4];
const HEADER: &[u8] = &[0x1a, 10, 0x10, 0, 0xdb, 0x80, 0, 0, 0x24, 0, 0, 8];
const LEFT: &[u8] = &[0x22, 2, 0x80, 0x2e];
const RIGHT: &[u8] = &[0x22, 2, 0xe0, 0x2e];

#[test]
fn block_spans_include_the_actual_obu_envelope_and_tile_size_prefix() {
    // The same neutral 128×64 key frame in one combined OBU. Its two
    // single-byte tiles follow the group header and tile_size_minus_1.
    let payload = [0x10, 0, 0xc3, 0x80, 0, 0, 0x24, 0, 0, 0, 0, 0, 0x2e, 0x2e];
    for envelope in [
        &[0x30][..], // externally delimited
        &[0x32, 14],
        &[0x36, 0, 0x8e, 0], // extension and two-byte ULEB128
    ] {
        let obu = [envelope, &payload].concat();
        let unit = read(&mut decoder(WIDE), &obu).unwrap().unwrap();
        let map = unit.inspection.unwrap();
        assert_eq!(map.block_count(), 2);
        assert_eq!(map.block_bits(2), None);
        let mut syntax = SyntaxReader::new(decoder(WIDE).sequence().clone());
        let report = ParsedObu::inspect_slice_with(
            &obu,
            SyntaxRequest {
                reader: &mut syntax,
                cancelled: &mut || false,
            },
        );
        assert_eq!(report.parsed.unwrap().picture.unwrap().tiles, map.tiles);
        for t in 0..2 {
            let offset = envelope.len() + 12 + t;
            assert_eq!(map.tiles[t].bounds.range, offset..offset + 1);
            let (index, block, _) = map.at(0, t * 64, 0).unwrap();
            assert_eq!((index, usize::from(block.tile), block.group), (t, t, 0));
            let path = format!("payload.tile[{t}].tile_data.symbols.block[{}]", t * 16);
            let scope = report.tree.find_by_path(&path).unwrap();
            let bits = map.block_bits(index).unwrap();
            assert_eq!(
                scope.span.start.to_wire_bits()..scope.span.end.to_wire_bits(),
                bits
            );
            assert_eq!(scope.span.byte_range(), offset..offset + 1);
            assert_eq!(scope.span.start, BitPos::new(offset as u32, 1));
            assert_eq!(scope.span.end, BitPos::new(offset as u32, 6));
            let skip = report.tree.find_by_path(&format!("{path}.skip")).unwrap();
            assert_eq!(skip.value, SyntaxValue::Bool(false));
            assert_eq!(skip.span.start, skip.span.end);
            let BitHit::Node(id) = report.tree.node_at_bit(scope.span.start) else {
                panic!("the first block bit should select the luma mode")
            };
            let symbol = &report.tree.nodes[id.index()];
            assert_eq!(symbol.parent, Some(scope.id));
            assert_eq!(symbol.name(), "intra_frame_y_mode");
        }
    }
}

#[test]
fn an_identical_header_copy_preserves_the_pending_tiles() {
    let mut d = decoder(WIDE);
    assert!(read(&mut d, HEADER).unwrap().is_none());
    assert!(read(&mut d, LEFT).unwrap().is_none());
    let mut copy = HEADER.to_vec();
    copy[0] = 0x3a;
    let report = DecodedObu::inspect_slice_with(&copy, request(&mut d, &mut || false));
    assert!(report.parsed.unwrap().picture.is_none());
    let header = report
        .tree
        .find_by_path("payload.uncompressed_header")
        .unwrap();
    assert_eq!(header.span.byte_range(), 2..12);
    assert_eq!(
        report.tree.find_by_path("payload").unwrap().desc.rust_name,
        "redundant_payload"
    );
    let last = DecodedObu::inspect_slice_with(RIGHT, request(&mut d, &mut || false));
    let completed = last.parsed.unwrap().picture.unwrap();
    let map = completed.inspection.unwrap();
    assert_eq!(map.block_count(), 2);
    let block = last
        .tree
        .find_by_path("payload.tile[1].tile_data.symbols.block[16]")
        .unwrap();
    for (x, group) in [(0, 0), (64, 1)] {
        let (index, b, _) = map.at(0, x, 0).unwrap();
        assert_eq!((b.tile, b.group), (group, group));
        // Equal tile streams at the same local offset in two distinct OBUs.
        assert_eq!(
            map.block_bits(index).unwrap(),
            block.span.start.to_wire_bits()..block.span.end.to_wire_bits()
        );
    }
    let bit = last
        .tree
        .find_by_path("payload.tile[1].tile_data.symbols.trailing_one_bit")
        .unwrap();
    assert_eq!(bit.span.start, BitPos::new(3, 6));
    assert_eq!(last.tree.node_at_bit(bit.span.start), BitHit::Node(bit.id));
    assert!(
        completed
            .reference
            .planes
            .iter()
            .all(|p| p.rows().flatten().all(|&v| v == 128))
    );
}

#[test]
fn bad_continuations_drop_the_pending_frame_and_a_new_header_can_restart() {
    let mut wrong = HEADER.to_vec();
    wrong[0] = 0x3a;
    wrong[4] ^= 1;
    let layer = &[0x26, 0x20, 2, 0xe0, 0x2e];
    for data in [wrong.as_slice(), layer, LEFT, HEADER, &RIGHT[..3]] {
        let mut d = decoder(WIDE);
        assert!(read(&mut d, HEADER).unwrap().is_none());
        assert!(read(&mut d, LEFT).unwrap().is_none());
        let report = DecodedObu::inspect_slice_with(data, request(&mut d, &mut || false));
        assert!(matches!(
            report.parsed,
            Err(DecodeError::Header(_) | DecodeError::Assembly(_))
        ));
        assert!(matches!(read(&mut d, RIGHT), Err(DecodeError::Assembly(_))));
        assert!(read(&mut d, HEADER).unwrap().is_none());
        assert!(read(&mut d, LEFT).unwrap().is_none());
        assert!(read(&mut d, RIGHT).unwrap().is_some());
    }
}

#[test]
fn invalid_point_does_not_consume_the_sample_budget_or_damage_references() {
    for (plane, x, y) in [(3, 0, 0), (0, 16, 0), (1, 8, 0), (2, 0, 8)] {
        let mut d = decoder(SEQ);
        let mut stop = || false;
        let mut req = request(&mut d, &mut stop);
        req.capture = Capture::Point { plane, x, y };
        let key = DecodedObu::decode_with_exact(KEY, req)
            .unwrap()
            .picture
            .unwrap();
        red(&key);
        let inspection = key.inspection.unwrap();
        assert!(!inspection.samples_limited());
        assert_eq!(
            inspection.samples.as_ref().unwrap_err(),
            &super::SampleError::OutsidePicture { plane, x, y }
        );
        assert!(inspection.at(0, 0, 0).is_some());
        red(&read(&mut d, INTER).unwrap().unwrap());
    }
}

#[test]
fn point_capture_keeps_one_transform_and_never_changes_reference_commit() {
    let mut d = decoder(SEQ);
    let mut stop = || false;
    let mut req = request(&mut d, &mut stop);
    req.capture = Capture::Point {
        plane: 1,
        x: 7,
        y: 7,
    };
    let key = DecodedObu::decode_with_exact(KEY, req)
        .unwrap()
        .picture
        .unwrap();
    red(&key);
    let inspection = key.inspection.unwrap();
    let samples = inspection.samples.as_ref().unwrap();
    assert!(samples.cell(1, 7, 7).is_some());
    assert!(samples.cell(0, 7, 7).is_none());
    assert!(samples.cell(2, 7, 7).is_none());
    assert!(samples.cell(1, usize::MAX, usize::MAX).is_none());
    assert!(inspection.prediction(1, 7, 7).is_ok());
    assert!(matches!(
        inspection.prediction(0, 7, 7),
        Err(super::PredictionError::Unavailable)
    ));
    let inter = read(&mut d, INTER).unwrap().unwrap();
    red(&inter);
}
