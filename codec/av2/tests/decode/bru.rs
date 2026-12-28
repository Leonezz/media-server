use super::*;
use codec_av2::{
    assembly::Av2AssemblyError,
    decode::check_unit,
    errors::Av2CodecError,
    frame::{
        Av2ContinuationContext, Av2FrameContext, Av2FrameInfo, Av2ReferenceState, Av2TileGroup,
    },
    frame::{Av2FrameSources, Av2ReferenceSources},
};
use wire_codec::{BitHit, BitPos, SyntaxValue, WireEncode, WireInspectWith};

// AVM v1.0.0, --enable-bru=1 --explicit-ref-frame-map=1 --enable-tip=0
// --cpu-used=4 --lag-in-frames=0 --end-usage=q --qp=138 --sb-size=64.
// 128x96 I420, six pictures. Each plane is constant 50 + 28 * plane
// + 23 * (hint % 2), with an additional 24 in the last picture.
const INACTIVE: &[u8] = include_bytes!("../data/avm-bru-inactive.obu");

fn units(bytes: &[u8]) -> Vec<Av2TemporalUnit> {
    let units = assemble(bytes, &[(0, bytes.len())]);
    for unit in &units {
        check_unit(unit).unwrap();
    }
    let original: Vec<_> = units
        .iter()
        .flat_map(|u| u.obus())
        .flat_map(|o| o.obu.encode_to_vec().unwrap())
        .collect();
    assert_eq!(original, bytes);
    units
}

// Reuse INACTIVE's coded key tile and signal whole-frame updates with
// a one-entry reference list. ORDER_TM also keeps its first ordinary
// inter tile, updates slot 1 across M0/T0 -> M1/T1 and leaves slot 0
// behind. ORDER_16 starts near 2^16 and updates only slot 0. Both were
// checked against unmodified AVM v1.0.0 in display order.
const ORDER_TM: &[u8] = include_bytes!("../data/avm-bru-order-tm.obu");
const ORDER_16: &[u8] = include_bytes!("../data/avm-bru-order-16.obu");

#[test]
fn bru_keeps_source_order_across_wraps_layers_and_sequence_restarts() {
    let layered = units(ORDER_TM);
    let wide = units(ORDER_16);
    let narrow_orders = [0, 1, 62, 124, 128, 186, 242, 302, 366, 428];
    let wide_orders = [65436, 65524, 65612, 65700, 65788, 65876, 65964];
    for mode in [OutputMode::Reconstruction, OutputMode::Display] {
        let mut decoder = Decoder::new(mode);
        assert!(matches!(
            decoder.decode_frame(&layered[3], 0),
            Err(DecodeError::MissingReference)
        ));
        for bits in [7, 16, 7] {
            let (stream, orders, expected) = if bits == 7 {
                (
                    &layered,
                    narrow_orders.as_slice(),
                    "4e32946eed8c38c9cf924136224ddbe1a892e479adc025ece14889f3d42ae9d3",
                )
            } else {
                (
                    &wide,
                    wide_orders.as_slice(),
                    "e4b0205c9d5ef5fc7824f7039a72461518e2f4507f6b51ba1e3fda9cc37c8ddb",
                )
            };
            assert_eq!(stream.len(), orders.len());
            let mut pictures = Vec::new();
            for (i, (unit, &order)) in stream.iter().zip(orders).enumerate() {
                let frame = &unit.frames()[0];
                let low = (order & ((1 << bits) - 1)) as u16;
                let layer = u8::from(bits == 7 && i >= 3);
                assert_eq!(
                    (frame.header().mlayer_id(), frame.header().tlayer_id()),
                    (layer, layer)
                );
                assert_eq!(frame.info().display_order_hint(), Some(order));
                assert_eq!(frame.info().order_hint, Some(low));
                if i >= 2 {
                    assert!(frame.info().prediction.unwrap().bru_inactive);
                    assert_eq!(
                        frame.info().reference_slots().unwrap(),
                        [u8::from(bits == 7)]
                    );
                }
                let pic = decoder.decode_frame(unit, 0).unwrap().unwrap();
                assert_eq!(pic.order_hint(), Some(low));
                pictures.push(pic);
            }
            assert_eq!(pixel_hash(&pictures), expected);
        }
    }
}

#[test]
fn bru_rejects_a_future_slot_at_the_original_use_flag() {
    let stream = units(ORDER_TM);
    let mut refs = Av2ReferenceState::default();
    for unit in &stream[..3] {
        refs.observe(&unit.frames()[0], true);
    }
    let frame = &stream[3].frames()[0];
    let obu = &stream[3].obus()[frame.obu_range().start].obu;
    let ctx = Av2FrameContext {
        header: obu.header(),
        sequence: frame.config().sequence(),
        multi_frame: None,
        references: Some(&refs),
        first_picture_in_tu: true,
    };
    // Change the seven-bit hint from 124 to 61 following hint 62.
    let mut bad = obu.payload().to_vec();
    assert_eq!(&bad[..2], &[0xfb, 0xe1]);
    bad[..2].copy_from_slice(&[0xf9, 0xe9]);
    let bad = bytes::Bytes::from(bad);
    let mut plain = wire_codec::ByteReader::new(bad.clone());
    let result = Av2FrameInfo::decode_wire_with(&mut plain, ctx);
    let trace = Av2FrameInfo::inspect_bytes_with(bad, ctx);
    for parsed in [result, trace.parsed] {
        assert!(matches!(
            parsed,
            Err(Av2CodecError::InvalidField {
                field: "use_bru",
                value: 1
            })
        ));
    }
    let flag = trace
        .tree
        .find_by_path("frame_header_info.prediction.use_bru")
        .unwrap();
    assert_eq!(flag.status, wire_codec::NodeStatus::Invalid);
    assert_eq!(flag.span.start, BitPos::from_total_bits(0, 26));
    assert_eq!(flag.span.end, BitPos::from_total_bits(0, 27));
}

#[test]
fn inactive_updates_copy_the_selected_picture_and_keep_the_primary_context() {
    let stream = units(INACTIVE);
    assert_eq!(stream.len(), 6);
    let mut refs = Av2ReferenceState::default();
    for (i, unit) in stream.iter().enumerate() {
        let frame = &unit.frames()[0];
        let info = frame.info();
        assert_eq!(info.display_order_hint(), Some(i as i32));
        if i == 3 || i == 4 {
            let pred = info.prediction.unwrap();
            assert!(pred.bru_inactive && !pred.use_ref_frame_mvs);
            assert_eq!(pred.bru_ref, Some(2));
            let slot = (i - 2) as u8;
            assert_eq!(info.reference_slots().unwrap()[2], slot);
            assert_eq!(info.refresh_mask(), Some(1 << slot));
            assert_eq!(info.primary_reference(), Some(1));
            assert_eq!(info.base_q_idx(), Some(138));
            assert!(info.tile_groups.is_empty());
            let raw = &unit.obus()[frame.obu_range().start].obu;
            let ctx = Av2FrameContext {
                header: raw.header(),
                sequence: frame.config().sequence(),
                multi_frame: None,
                references: Some(&refs),
                first_picture_in_tu: true,
            };
            let report = Av2FrameInfo::inspect_bytes_with(raw.payload().clone(), ctx);
            assert_eq!(&report.parsed.unwrap(), info);
            let field = report
                .tree
                .find_by_path("frame_header_info.prediction.bru_ref")
                .unwrap();
            assert_eq!(field.value, SyntaxValue::UInt(2));
            assert_eq!(field.span.start, BitPos::from_total_bits(0, 33));
            assert_eq!(field.span.end, BitPos::from_total_bits(0, 35));
            assert_eq!(
                report.tree.node_at_bit(field.span.start),
                BitHit::Node(field.id)
            );
            // Position 3 is outside the three-entry list. Position 0 is
            // valid but its slot does not appear in the refresh mask.
            for mask in [0x20, 0x40] {
                let mut bad = raw.payload().to_vec();
                bad[4] ^= mask;
                let trace = Av2FrameInfo::inspect_bytes_with(bad.into(), ctx);
                assert!(trace.parsed.is_err());
                assert_eq!(
                    trace
                        .tree
                        .find_by_path("frame_header_info.prediction.bru_ref")
                        .unwrap()
                        .status,
                    wire_codec::NodeStatus::Invalid
                );
            }
        } else {
            assert!(info.prediction.is_none_or(|p| p.bru_ref.is_none()));
        }
        refs.observe(frame, true);
    }

    // avmdec --rawvideo --threads=1 --output-bit-depth=8 --skip-film-grain
    for mode in [OutputMode::Reconstruction, OutputMode::Display] {
        let pictures = decode_mode(&stream, mode);
        assert_eq!(pictures.len(), 6);
        for (i, picture) in pictures.iter().enumerate() {
            assert_eq!(picture.order_hint(), Some(i as u16));
        }
        assert_eq!(pixel_hash(&pictures[1..3]), pixel_hash(&pictures[3..5]));
        assert_eq!(
            pixel_hash(&pictures),
            "0612dd4476eddc5cbd9b2673f661261d0d140cf88ab87e0a122b53447d6a2896"
        );
    }
}

// AVM v1.0.0, same settings without --explicit-ref-frame-map, --tile-columns=1.
// Both are I420 with base values 50/78/106 scaled to the output depth. At hints
// 3..=5 add 45 + (hint - 3) * 3 in a 28x20 luma rectangle (and corresponding
// chroma), at hint 5 also add 24 everywhere. TILES has its rectangle at (0,0).
// GROUPS has --tile-rows=1 --num-tile-groups=2 and the rectangle at (192,192).
const TILES: &[u8] = include_bytes!("../data/avm-bru-tiles-10.obu");
const GROUPS: &[u8] = include_bytes!("../data/avm-bru-groups.obu");

// AVM v1.0.0 with --enable-tip=1. Same input as INACTIVE for 4:2:2,
// and as GROUPS (values scaled by four) for 10-bit 4:4:4. No raw hashes.
const INACTIVE_422: &[u8] = include_bytes!("../data/avm-bru-tip-422.obu");
const GROUPS_444: &[u8] = include_bytes!("../data/avm-bru-tip-444-10.obu");
const COPY_422: &[u8] = &[4, 0x4c, 0x9c, 0xff, 0xbf];

fn high_chroma_updates() -> [(Vec<u8>, &'static str); 2] {
    // Replace slot 1 with a same-size bridge just before BRU updates it.
    [
        (
            [&INACTIVE_422[..90], COPY_422, &INACTIVE_422[90..]].concat(),
            "730eef267739bd3d2235953830c91d94881f209672b1e221a82b6c06aa8780b0",
        ),
        (
            [
                &GROUPS_444[..150],
                &[5, 0x4c, 0x9c, 0xff, 0xff, 0xc0],
                &GROUPS_444[150..],
            ]
            .concat(),
            "9543ec80153cc8611bfd24376d96416f6346c57e5cca5ddc74137f023eb76f95",
        ),
    ]
}

#[test]
fn high_chroma_updates_read_a_bridge_and_keep_the_tip_pair() {
    for (bytes, digest) in high_chroma_updates() {
        let stream = units(&bytes);
        let [bridge, update] = stream[3].frames() else {
            panic!()
        };
        assert_eq!(bridge.info().bridge_frame_ref_idx, Some(1));
        assert_eq!(bridge.info().refresh_mask(), Some(2));
        let info = update.info();
        let pred = info.prediction.unwrap();
        assert_eq!(
            info.reference_slots().unwrap()[usize::from(pred.bru_ref.unwrap())],
            1
        );
        assert_eq!(info.refresh_mask(), Some(2));
        if pred.bru_inactive {
            assert!(info.tile_groups.is_empty());
        } else {
            let tip = stream[2].frames()[0].info();
            assert_eq!(tip.prediction.unwrap().tip_reference_pair, Some([1, 0]));
            assert!(tip.tile_groups.is_empty());
            assert_eq!(info.tile_groups[0].bru_tile_active, [false, false]);
            assert_eq!(info.tile_groups[1].bru_tile_active, [false, true]);
        }
        let last = stream[5].frames()[0].info().prediction.unwrap();
        assert!(last.tip_frame_mode);
        assert_eq!(last.tip_reference_pair, Some([0, 2]));
        let (shown, raw) = super::mlayer::rendered(&stream, OutputMode::Reconstruction);
        assert_eq!(shown, [0, 1, 2, 4, 5, 6]);
        assert_eq!(format!("{:x}", Sha256::digest(raw)), digest);
    }
}

#[test]
fn a_late_bridge_cannot_publish_a_tile_with_the_wrong_symbol_exit() {
    // Move the bridge past both updates, before the ordinary inter picture
    // using TIP. The header still parses. AVM rejects its entropy payload.
    let bytes = [&INACTIVE_422[..108], COPY_422, &INACTIVE_422[108..]].concat();
    let bad = units(&bytes);
    let last = &bad[5];
    let frame = &last.frames()[1];
    assert_eq!(last.obus()[frame.obu_range().start].range(), 113..135);
    assert_eq!(frame.info().tile_groups[0].tiles[0].data, 10..20);
    let mut decoder = Decoder::default();
    for unit in &bad[..5] {
        decoder.decode_frame(unit, 0).unwrap().unwrap();
    }
    decoder.decode_frame(last, 0).unwrap().unwrap();
    assert!(matches!(
        decoder.decode_frame_with_blocks(last, 1, 1 << 20),
        Err(DecodeError::Backend(rav2d::Rav2dError::InvalidData))
    ));
    let clean = units(INACTIVE_422);
    assert!(matches!(
        decoder.decode_frame(&clean[5], 0),
        Err(DecodeError::MissingReference)
    ));
    for unit in &clean {
        decoder.decode_frame(unit, 0).unwrap().unwrap();
    }
}

#[test]
fn regular_tiles_check_padding_inside_each_original_group() {
    let key = &GROUPS_444[..108];
    let good = units(key);
    let expected = super::grain::visible_bytes(&decode(&good)[0]);
    // Each group has a four-byte little-endian length for its first tile.
    // The second ends at the group boundary. Preserve all original headers.
    for (group, size, end) in [
        (28, Some(37), 56),
        (28, None, 71),
        (71, Some(74), 93),
        (71, None, 108),
    ] {
        let mut padded = key.to_vec();
        padded[group] += 2;
        if let Some(size) = size {
            padded[size] += 2;
        }
        padded.splice(end..end, [0, 0]);
        assert_eq!(
            super::grain::visible_bytes(&decode(&units(&padded))[0]),
            expected
        );
        padded[end + 1] = 1;
        let mut short = key.to_vec();
        short[group] -= 1;
        if let Some(size) = size {
            short[size] -= 1;
        }
        short.remove(end - 1);
        let mut marker = key.to_vec();
        assert_eq!(marker[end - 1], 0x50);
        marker[end - 1] |= 1;
        for corrupt in [marker, short, padded] {
            let bad = units(&corrupt);
            assert!(matches!(
                Decoder::default().decode_frame(&bad[0], 0),
                Err(DecodeError::Backend(rav2d::Rav2dError::InvalidData))
            ));
        }
    }
}

#[test]
fn active_updates_preserve_the_untouched_area_and_following_reference() {
    for (data, size, depth, flags, expected) in [
        (
            TILES,
            (320, 128),
            10,
            &[true, false][..],
            "75d6726a9f1db8ca9542b22cc396ba960334dad6f68ca7913452c5e1d9d713f4",
        ),
        (
            GROUPS,
            (256, 256),
            8,
            &[false, false, false, true][..],
            "610b768d94068e62585ffecfb8755536874fbc4b3d95013e85666f5051b0771e",
        ),
    ] {
        let stream = units(data);
        assert_eq!(stream.len(), 6);
        for (i, unit) in stream.iter().enumerate() {
            let info = unit.frames()[0].info();
            let active: Vec<_> = info
                .tile_groups
                .iter()
                .flat_map(|g| g.bru_tile_active.iter().copied())
                .collect();
            if i == 3 || i == 4 {
                let pred = info.prediction.unwrap();
                assert_eq!(pred.bru_ref, Some(2));
                assert!(!pred.bru_inactive && pred.use_ref_frame_mvs);
                assert_eq!(active, flags);
                assert_eq!(info.refresh_mask(), Some(1 << (i - 2)));
            } else {
                assert!(active.is_empty());
            }
        }
        for mode in [OutputMode::Reconstruction, OutputMode::Display] {
            let pictures = decode_mode(&stream, mode);
            assert_eq!(pictures.len(), 6);
            for (i, picture) in pictures.iter().enumerate() {
                assert_eq!((picture.size(), picture.bit_depth()), (size, depth));
                assert_eq!(picture.order_hint(), Some(i as u16));
            }
            assert_eq!(pixel_hash(&pictures), expected);
        }
    }
}

#[test]
fn tile_activation_bits_stay_in_their_source_groups() {
    let stream = units(GROUPS);
    let mut refs = Av2ReferenceState::default();
    for unit in &stream[..3] {
        refs.observe(&unit.frames()[0], true);
    }
    let unit = &stream[3];
    let frame = &unit.frames()[0];
    let source = &unit.obus()[frame.obu_range()];
    assert_eq!(source.len(), 2);
    let first = &source[0].obu;
    let ctx = Av2FrameContext {
        header: first.header(),
        sequence: frame.config().sequence(),
        multi_frame: None,
        references: Some(&refs),
        first_picture_in_tu: true,
    };
    let report = Av2FrameInfo::inspect_bytes_with(first.payload().clone(), ctx);
    let info = report.parsed.unwrap();
    assert_eq!(info.header_bits(), Some(59));
    assert_eq!(info.tile_groups, frame.info().tile_groups[..1]);
    let cont = Av2ContinuationContext {
        first,
        info: &info,
        group_index: 1,
        offset: source[1].offset,
    };
    let second = source[1].obu.payload();
    let continuation = Av2TileGroup::inspect_bytes_with(second.clone(), cont);
    let group = continuation.parsed.unwrap();
    assert_eq!(group, frame.info().tile_groups[1]);
    assert_eq!(&second[group.tiles[0].data.clone()], &[0x80]);
    for (tree, name, start, value) in [
        (
            &report.tree,
            "frame_header_info.tile_groups[0].tile[0].bru_tile_active",
            65,
            false,
        ),
        (
            &report.tree,
            "frame_header_info.tile_groups[0].tile[1].bru_tile_active",
            66,
            false,
        ),
        (
            &continuation.tree,
            "tile_group_obu.tile[2].bru_tile_active",
            7,
            false,
        ),
        (
            &continuation.tree,
            "tile_group_obu.tile[3].bru_tile_active",
            8,
            true,
        ),
    ] {
        let node = tree.find_by_path(name).unwrap();
        assert_eq!(node.value, SyntaxValue::Bool(value));
        assert_eq!(node.span.start, BitPos::from_total_bits(0, start));
        assert_eq!(node.span.end, BitPos::from_total_bits(0, start + 1));
        assert_eq!(tree.node_at_bit(node.span.start), BitHit::Node(node.id));
    }
    // A marker alone cannot encode an active tile. No tile can omit its marker.
    for (offset, mask) in [(0, 1), (group.tiles[0].data.start, 0x80)] {
        let mut invalid = second.to_vec();
        invalid[offset] ^= mask;
        let bad = Av2TileGroup::inspect_bytes_with(invalid.into(), cont);
        assert!(bad.parsed.is_err());
    }
}

#[test]
fn extra_entropy_before_an_inactive_tile_marker_invalidates_the_decode_chain() {
    let mut invalid = TILES.to_vec();
    // The second tile at hint 3 has no symbols. 0x40 is framed, but consumes
    // one extra bit before the exit marker where no filter flag was signalled.
    assert_eq!(invalid[142], 0x80);
    invalid[142] = 0x40;
    let bad = units(&invalid);
    let good = units(TILES);
    let mut decoder = Decoder::new(OutputMode::Reconstruction);
    for unit in &bad[..3] {
        assert!(decoder.decode_frame(unit, 0).unwrap().is_some());
    }
    assert!(matches!(
        decoder.decode_frame(&bad[3], 0),
        Err(DecodeError::Backend(rav2d::Rav2dError::InvalidData))
    ));
    assert!(matches!(
        decoder.decode_frame(&good[4], 0),
        Err(DecodeError::MissingReference)
    ));
    let pictures: Vec<_> = good
        .iter()
        .map(|unit| decoder.decode_frame(unit, 0).unwrap().unwrap())
        .collect();
    assert_eq!(
        pixel_hash(&pictures),
        "75d6726a9f1db8ca9542b22cc396ba960334dad6f68ca7913452c5e1d9d713f4"
    );
}

#[test]
#[ignore = "requires AVM v1.0.0 avmdec on PATH"]
fn bru_pictures_match_avm_sample_for_sample() {
    for (bytes, _) in high_chroma_updates() {
        let stream = units(&bytes);
        let mode = OutputMode::Reconstruction;
        let (_, ours) = super::mlayer::rendered(&stream, mode);
        let avm = super::grain::avm_output(&stream, mode);
        assert_eq!(ours.len(), avm.len());
        assert_eq!(ours.iter().zip(&avm).position(|(a, b)| a != b), None);
    }
    let temporal = layered_groups(false, true);
    let embedded = layered_groups(true, false);
    let both = layered_groups(true, true);
    for bytes in [
        INACTIVE, TILES, GROUPS, ORDER_TM, ORDER_16, &temporal, &embedded, &both,
    ] {
        let stream = units(bytes);
        let mode = OutputMode::Reconstruction;
        let ours: Vec<_> = decode_mode(&stream, mode)
            .iter()
            .flat_map(super::grain::visible_bytes)
            .collect();
        let avm = super::grain::avm_output(&stream, mode);
        assert_eq!(ours.len(), avm.len());
        assert_eq!(ours.iter().zip(&avm).position(|(a, b)| a != b), None);
    }
}

// Reuse GROUPS' original payloads. These independently packed sequence
// prefixes select default dependencies, up to T1, M1, or both. M sequences
// use IP1 and the key header explicitly refreshes slot 0. From hint 3,
// mark BOTH tile groups with the requested layer IDs.
fn layered_groups(embedded: bool, temporal: bool) -> Vec<u8> {
    let prefix: &[u8] = match (embedded, temporal) {
        (false, true) => &[
            0x01, 0x08, 0x18, 0x04, 0x80, 0x0a, 0x04, 0x1d, 0xff, 0xff, 0xc0, 0xf3, 0x00, 0x00,
            0x00, 0x73, 0x77, 0x35, 0x04, 0xd3, 0xe7, 0xdf, 0xa9, 0xb7, 0x34, 0x57, 0xd1,
        ],
        (true, false) => &[
            0x01, 0x08, 0x19, 0x04, 0x84, 0x0a, 0x00, 0xce, 0xff, 0xff, 0xe0, 0x79, 0x80, 0x00,
            0x00, 0x39, 0xbb, 0x9a, 0x82, 0x69, 0xf3, 0xef, 0xd4, 0xdb, 0x9a, 0x2b, 0xe8, 0x80,
            0x26, 0x10, 0xf0, 0x00, 0x3a, 0x78, 0x00, 0x08, 0x80,
        ],
        (true, true) => &[
            0x01, 0x08, 0x19, 0x04, 0x84, 0x0a, 0x04, 0xce, 0xff, 0xff, 0xe0, 0x3c, 0xc0, 0x00,
            0x00, 0x1c, 0xdd, 0xcd, 0x41, 0x34, 0xf9, 0xf7, 0xea, 0x6d, 0xcd, 0x15, 0xf4, 0x40,
            0x26, 0x10, 0xf0, 0x00, 0x3a, 0x78, 0x00, 0x08, 0x80,
        ],
        _ => return GROUPS.to_vec(),
    };
    let mut bytes = prefix.to_vec();
    let mut prev = if embedded { 35 } else { 27 };
    for start in [164, 181, 214, 231, 245, 281] {
        bytes.extend(&GROUPS[prev..start]);
        assert_eq!(GROUPS[start + 1], 0x1c);
        if embedded {
            bytes.extend([GROUPS[start] + 1, 0x9c | u8::from(temporal), 0x20]);
        } else {
            bytes.extend([GROUPS[start], 0x1d]);
        }
        prev = start + 2;
    }
    bytes.extend(&GROUPS[prev..]);
    bytes
}

#[test]
fn layered_updates_use_the_ranked_producers_before_overwriting_a_slot() {
    for (embedded, temporal) in [(false, true), (true, false), (true, true)] {
        let stream = units(&layered_groups(embedded, temporal));
        let mut refs = Av2ReferenceSources::default();
        for (hint, unit) in stream.iter().enumerate() {
            let frame = &unit.frames()[0];
            let layer = (
                u8::from(embedded && hint >= 3),
                u8::from(temporal && hint >= 3),
            );
            for record in &unit.obus()[frame.obu_range()] {
                let h = record.obu.header();
                assert_eq!((h.mlayer_id(), h.tlayer_id()), layer);
            }
            let Some(Av2FrameSources::References(sources)) = refs.observe(frame, true, hint) else {
                panic!("unresolved layer at hint {hint}")
            };
            if hint == 3 || hint == 4 {
                let info = frame.info();
                let target = usize::from(info.prediction.unwrap().bru_ref.unwrap());
                assert_eq!(sources[target], Some(hint - 2));
                if hint == 4 {
                    // Only M1 prefers the new M1 picture to the base-layer key.
                    let ranked = if embedded { [1, 0, 2] } else { [0, 1, 2] };
                    assert_eq!(info.reference_slots(), Some(&ranked[..]));
                    assert_eq!(
                        sources,
                        if embedded {
                            [Some(3), Some(0), Some(2)]
                        } else {
                            [Some(0), Some(3), Some(2)]
                        }
                    );
                }
            }
        }
        let expected = if embedded {
            "ebdb547ba72f7893993999b58ce463aa22d1e87aa4d122e4da71027bcf5b421e"
        } else {
            "610b768d94068e62585ffecfb8755536874fbc4b3d95013e85666f5051b0771e"
        };
        for mode in [OutputMode::Reconstruction, OutputMode::Display] {
            assert_eq!(pixel_hash(&decode_mode(&stream, mode)), expected);
        }
    }
}

#[test]
fn a_bru_continuation_cannot_supply_another_temporal_layer() {
    let mut bytes = layered_groups(true, true);
    assert_eq!(&bytes[184..187], &[0x1f, 0x9d, 0x20]);
    bytes[185] ^= 1;
    let mut parser = Av2TemporalAssembler::default();
    let mut offset = 0;
    // End the TU after its second group, before the next delimiter.
    for obu in Av2ObuStream::decode_exact(&bytes[..216]).unwrap().obus {
        let n = obu.encoded_len();
        parser.push(offset, obu).unwrap();
        offset += n;
    }
    assert!(matches!(
        parser.finish(),
        Err(Av2CodecError::Assembly {
            offset: 184,
            problem: Av2AssemblyError::OrphanContinuation
        })
    ));
}
