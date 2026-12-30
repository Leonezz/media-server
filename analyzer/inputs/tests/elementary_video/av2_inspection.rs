//! AV2 contextual inspection stays in physical OBU coordinates.

use super::*;
use codec_av2::frame::{Av2FrameSources, Av2ReferenceState, Av2Tile};
use std::ops::Range;
use wire_codec::{BitHit, BitPos, BitSpan, Coverage, NodeStatus, SyntaxTree};

// Each tile includes its exit padding and excludes its length (AV2 §§5.20.1, 6.19.1).
// In these views only the entropy payloads should remain opaque.
pub(super) fn assert_opaque_tiles(tree: &SyntaxTree, expected: &[(usize, Range<usize>)]) {
    let coverage = tree.coverage_map();
    assert_eq!(
        coverage.summary,
        Coverage {
            root_ok: true,
            opaque_ranges: expected.len(),
            ..Coverage::default()
        }
    );
    for (index, range) in expected {
        let tile = tree.find_by_path(&format!("tiles[{index}].data")).unwrap();
        assert_eq!(tile.desc.key, Av2Tile::F.data.descriptor().key);
        assert_eq!(tile.status, NodeStatus::Ok);
        assert!(coverage.is_opaque(tile.id));
        assert_eq!(tile.span, BitSpan::from_byte_range(range.start, range.end));
        assert_eq!(
            tile.value,
            SyntaxValue::BytesRange {
                start: range.start as u32,
                len: range.len() as u32,
            }
        );
        assert_eq!(tree.node_at_bit(tile.span.start), BitHit::Node(tile.id));
    }
}

#[test]
fn av2_ivf_record_uses_each_obus_own_context_and_offsets_only_once() {
    let session = Inputs::from_bytes("frames.ivf", Bytes::from_static(IVF), None).unwrap();
    for (packet, index, at, q, tile) in [
        (0, 2, 330, 66, 45..254),
        (1, 1, 164, 120, 26..244),
        (1, 3, 2013, 120, 258..265),
    ] {
        let record = view(&session, EntityAnchor::Packet(PacketId(packet)));
        assert_eq!(record.error_message, None);
        assert!(record.tree.diagnostics.is_empty());
        let path = format!("obu[{index}].open_bitstream_unit");
        let qindex = record
            .tree
            .find_by_path(&format!("{path}.frame_header_info.quantization.base_q_idx"))
            .unwrap();
        assert_eq!(qindex.value, SyntaxValue::UInt(q));
        assert_eq!(qindex.span.start, BitPos::from_total_bits(0, at));
        assert_eq!(qindex.span.end, BitPos::from_total_bits(0, at + 8));
        assert_eq!(
            record.tree.node_at_bit(qindex.span.start),
            BitHit::Node(qindex.id)
        );
        let data = record
            .tree
            .find_by_path(&format!("{path}.tiles[0].data"))
            .unwrap();
        assert_eq!(data.span.byte_range(), tile);
        assert_eq!(
            record.tree.node_at_bit(data.span.start),
            BitHit::Node(data.id)
        );
    }
}

#[test]
fn av2_overlay_uses_its_hidden_key_even_with_the_same_hint_and_ivf_record() {
    const OVERLAY: &[u8] = include_bytes!("../../../../codec/av2/tests/data/avm-overlay.ivf");
    let session = Inputs::from_bytes("overlay.ivf", Bytes::from_static(OVERLAY), None).unwrap();
    let index = assemblies(&session).unwrap();
    assert_eq!(index.frames().len(), 13);
    let key = SubUnitId(2);
    let overlay = SubUnitId(3);
    assert_eq!(index.frames()[0].group, index.frames()[1].group);
    assert_eq!(index.frames()[0].coded, 2..3);
    assert_eq!(index.frames()[1].coded, 3..4);
    assert_eq!(
        index.av2_snapshot(key).unwrap().restore(),
        Av2ReferenceState::default()
    );
    assert_ne!(
        index.av2_snapshot(overlay).unwrap().restore(),
        Av2ReferenceState::default()
    );
    assert_eq!(
        index.av2_sources(overlay),
        Some(&Av2FrameSources::References(vec![Some(key)]))
    );
    // The overlay has a zero refresh mask. The first inter picture in the
    // next record still uses the hidden key, even though the overlay was
    // the last displayed picture with the same order hint.
    let next = SubUnitId(5);
    assert_eq!(index.av2_sources(next), index.av2_sources(overlay));
    assert_eq!(
        index.av2_snapshot(next).unwrap().restore(),
        index.av2_snapshot(overlay).unwrap().restore()
    );
    assert!(matches!(
        index.frames()[2].syntax,
        FrameSyntax::Av2 { previous: Some(id), .. } if id == key
    ));
    let record = view(&session, EntityAnchor::Packet(PacketId(0)));
    assert!(record.error_message.is_none() && record.tree.diagnostics.is_empty());
    for (unit, offset, immediate) in [(overlay, 333, true), (key, 71, false)] {
        let local = view(&session, EntityAnchor::SubUnit(unit));
        assert!(local.error_message.is_none() && local.tree.diagnostics.is_empty());
        for (field, expected) in [
            ("resolved_order_hint", SyntaxValue::Int(0)),
            ("immediate_output_frame", SyntaxValue::Bool(immediate)),
        ] {
            let path = format!(
                "obu[{}].open_bitstream_unit.frame_header_info.{field}",
                unit.0
            );
            let full = record.tree.find_by_path(&path).unwrap();
            let part = local.tree.find_by_path(field).unwrap();
            assert_eq!(full.value, expected);
            assert_eq!(part.value, expected);
            assert_eq!(full.span.effective_bits, part.span.effective_bits);
            assert_eq!(
                full.span.start.to_wire_bits(),
                part.span.start.to_wire_bits() + (offset - 32) * 8
            );
        }
    }
}

#[test]
fn av2_avm_split_groups_map_to_the_original_tiles_in_both_views() {
    const SPLIT: &[u8] = include_bytes!("../../../../codec/av2/tests/data/avm-tile-groups.ivf");
    const SINGLE: &[u8] = include_bytes!("../../../../codec/av2/tests/data/avm-tiles.ivf");
    let session = Inputs::from_bytes("tiles.ivf", Bytes::from_static(SPLIT), None).unwrap();
    let index = assemblies(&session).unwrap();
    assert_eq!(index.frames().len(), 3);
    // AVM encoded the same pictures twice. The two versions have distinct
    // framing, but the bytes for each entropy-coded tile are identical.
    for (packet, start, first, split, single) in [
        (0, 32, 2, [80..1249, 1253..2422], [81..1250, 1250..2419]),
        (
            1,
            2422,
            5,
            [2452..2714, 2718..2962],
            [2451..2713, 2713..2957],
        ),
        (
            2,
            2962,
            8,
            [2986..3094, 3097..3174],
            [2983..3091, 3091..3168],
        ),
    ] {
        assert_eq!(index.frames()[packet as usize].coded, first..first + 2);
        let record = view(&session, EntityAnchor::Packet(PacketId(packet)));
        assert!(record.error_message.is_none() && record.tree.diagnostics.is_empty());
        assert!(record.tree.find_by_path("tile_size_minus_1").is_none());
        for (n, (range, reference)) in split.into_iter().zip(single).enumerate() {
            let unit = &session.sub_units[first + n];
            let local = view(&session, EntityAnchor::SubUnit(unit.id));
            assert!(local.error_message.is_none() && local.tree.diagnostics.is_empty());
            let path = format!("tiles[{n}].data");
            for (v, origin) in [(&record, start), (&local, unit.byte_range.start)] {
                let tile = v.tree.find_by_path(&path).unwrap();
                assert_eq!(
                    tile.span.byte_range(),
                    range.start - origin..range.end - origin
                );
                assert_eq!(v.tree.node_at_bit(tile.span.start), BitHit::Node(tile.id));
                assert_eq!(
                    &v.raw_bytes[tile.span.byte_range()],
                    &SINGLE[reference.clone()]
                );
            }
            if n == 1 {
                let field = local.tree.find_by_path("tg_start").unwrap();
                let header = range.start - unit.byte_range.start - 1;
                assert_eq!(field.span.start, BitPos::from_total_bits(0, header * 8 + 3));
                assert_eq!(field.span.effective_bits, 1);
                assert_eq!(field.value, SyntaxValue::UInt(1));
                assert!(local.tree.find_by_path("base_q_idx").is_none());
                assert!(index.av2_snapshot(unit.id).is_none());
            }
        }
    }
}

#[test]
fn av2_ivf_context_follows_the_tile_sequence_across_records_and_padding() {
    let mut first = raw_av2()[..24].to_vec();
    first[23] = 0xb9; // 2 x 2 tiles
    first.extend(obu(
        Av2ObuType::ClosedLoopKey,
        &[0xe6, 0x00, 0x01, 0xf0, 0x00, 0x04, 0x00, 0xb0],
    ));
    let mut rest = obu(Av2ObuType::ClosedLoopKey, &[0x2c, 0x00, 0xb0, 0xb0]); // tiles 1–2
    rest.extend(obu(Av2ObuType::Padding, &[]));
    rest.extend(obu(
        Av2ObuType::ClosedLoopKey,
        &[0x73, 0, 0, 0xf8, 0, 3, 0xe0, 0xb0],
    )); // copy, tile 3
    let bytes = ivf_records(&[(0, &first), (1, &rest)]);
    let session = Inputs::from_bytes("groups.ivf", bytes, None).unwrap();
    let index = assemblies(&session).unwrap();
    assert_eq!(index.frames().len(), 1);
    assert_eq!(index.frames()[0].coded, 2..6);
    let record = view(&session, EntityAnchor::Packet(PacketId(1)));
    assert_eq!(record.error_message, None);
    assert!(
        record.tree.diagnostics.is_empty(),
        "{:?}",
        record.tree.diagnostics
    );
    assert_opaque_tiles(&record.tree, &[(1, 16..17), (2, 17..18), (3, 29..30)]);
    let copy = record.tree.find_by_path("frame_header_copy").unwrap();
    assert_eq!(copy.span.start, BitPos::from_total_bits(22, 2));
    let unit = view(&session, EntityAnchor::SubUnit(SubUnitId(5)));
    assert_eq!(unit.error_message, None);
    assert!(unit.tree.diagnostics.is_empty());
    let local = unit.tree.find_by_path("frame_header_copy").unwrap();
    assert_eq!(local.span.start, BitPos::from_total_bits(2, 2));
    assert_eq!(local.span.effective_bits, copy.span.effective_bits);
    assert_opaque_tiles(&unit.tree, &[(3, 9..10)]);
}

#[test]
fn av2_indexed_frames_keep_wire_positions_and_decode_order_sources() {
    let raw = raw_av2();
    for session in [
        Inputs::from_bytes("frames.obu", raw.clone(), Some(Path::new("frames.obu"))).unwrap(),
        Inputs::from_bytes("frames.ivf", Bytes::from_static(IVF), None).unwrap(),
    ] {
        let index = assemblies(&session).unwrap();
        let mut initial = None;
        // Read the last frame first, then go backwards. Neither the physical
        // record's timestamp nor the last inspected unit selects the context.
        for (id, previous, q, at, tile, producers) in [
            (
                6,
                Some(4),
                120,
                45,
                12..19,
                vec![Some(SubUnitId(2)), Some(SubUnitId(4))],
            ),
            (4, Some(2), 120, 52, 12..230, vec![Some(SubUnitId(2))]),
            (2, None, 66, 42, 9..218, vec![]),
        ] {
            let id = SubUnitId(id);
            let unit = session.sub_unit(id).unwrap();
            let frame = index.for_unit(id).next().unwrap();
            let FrameSyntax::Av2 {
                previous: actual, ..
            } = frame.syntax
            else {
                panic!("expected AV2");
            };
            assert_eq!(actual, previous.map(SubUnitId));
            assert_eq!(
                index.av2_sources(id),
                Some(&Av2FrameSources::References(producers))
            );
            let snapshot = index.av2_snapshot(id).unwrap();
            if previous.is_none() {
                assert_eq!(snapshot.restore(), Av2ReferenceState::default());
                initial = Some(snapshot.heap_bytes());
            } else {
                assert_ne!(snapshot.restore(), Av2ReferenceState::default());
            }
            let v = view(&session, EntityAnchor::SubUnit(id));
            assert_eq!(v.error_message, None);
            assert!(v.tree.diagnostics.is_empty(), "{:?}", v.tree.diagnostics);
            assert_eq!(
                v.raw_bytes,
                session.source.slice_bytes(unit.byte_range.clone()).unwrap()
            );
            let field = v
                .tree
                .find_by_path("frame_header_info.quantization.base_q_idx")
                .unwrap();
            assert_eq!(field.value, SyntaxValue::UInt(q));
            assert_eq!(field.span.start, BitPos::from_total_bits(0, at));
            assert_eq!(field.span.end, BitPos::from_total_bits(0, at + 8));
            assert_eq!(v.tree.node_at_bit(field.span.start), BitHit::Node(field.id));
            assert_opaque_tiles(&v.tree, &[(0, tile)]);
            assert!(v.tree.find_by_path("frame_header_prefix").is_none());
        }
        assert!(index.av2_snapshot(SubUnitId(4)).unwrap().heap_bytes() < initial.unwrap());
    }
}

#[test]
fn av2_unresolved_or_discontinuous_frames_keep_readable_fields_and_a_reason() {
    let raw = raw_av2();
    let damaged = [&raw[..242], &raw[..2], &raw[242..], &raw[..242]].concat();
    let broken = Inputs::from_bytes("gap.av2", damaged.into(), Some(Path::new("gap.av2"))).unwrap();
    let unresolved = view(&broken, EntityAnchor::SubUnit(SubUnitId(5)));
    assert_eq!(unresolved.error_message, None);
    assert!(unresolved.tree.find_by_path("obu_type").is_some());
    assert!(unresolved.tree.find_by_path("base_q_idx").is_none());
    let diagnostic = unresolved.tree.diagnostics.first().unwrap();
    assert!(diagnostic.message.contains("no committed assembly"));
    let field = unresolved.tree.get(diagnostic.node_id).unwrap();
    assert!(field.is_opaque());
    assert_eq!(diagnostic.span, field.span);
    let index = assemblies(&broken).unwrap();
    assert!(index.av2_sources(SubUnitId(5)).is_none());
    assert!(index.av2_snapshot(SubUnitId(5)).is_none());
    let restored = index.av2_snapshot(SubUnitId(10)).unwrap();
    assert_eq!(restored.restore(), Av2ReferenceState::default());

    // The TU has a valid parameter source but no preceding key. Its implicit
    // reference list cannot be derived from a later restart.
    let midstream = [&raw[..24], &raw[244..474], &raw[..242]].concat();
    let ivf = Inputs::from_bytes("join.ivf", ivf_records(&[(11, &midstream)]), None).unwrap();
    let record = view(&ivf, EntityAnchor::Packet(PacketId(0)));
    assert_eq!(record.error_message, None);
    let missing = record.tree.diagnostics.first().unwrap();
    assert!(missing.message.contains("reference history"));
    let affected = record.tree.get(missing.node_id).unwrap();
    assert!(affected.is_opaque());
    assert_eq!(affected.span, missing.span);
    assert!((36..266).contains(&affected.span.byte_range().start));
    assert_eq!(
        record.tree.find_by_path("base_q_idx").unwrap().value,
        SyntaxValue::UInt(66)
    );
    let session =
        Inputs::from_bytes("join.av2", midstream.into(), Some(Path::new("join.av2"))).unwrap();
    let v = view(&session, EntityAnchor::SubUnit(SubUnitId(2)));
    assert_eq!(v.error_message, None);
    assert_eq!(
        v.tree.find_by_path("order_hint").unwrap().value,
        SyntaxValue::UInt(2)
    );
    assert!(v.tree.find_by_path("base_q_idx").is_none());
    assert!(
        v.tree
            .diagnostics
            .iter()
            .any(|d| d.message.contains("reference history"))
    );
    assert!(
        assemblies(&session)
            .unwrap()
            .av2_sources(SubUnitId(2))
            .is_none()
    );
}

#[test]
fn av2_unverified_bytes_cannot_borrow_record_or_frame_state() {
    use analyzer_inputs::{ByteBacking, inspect::inspect_target_bytes};
    let s = Inputs::from_bytes("record.ivf", Bytes::from_static(IVF), None).unwrap();
    for (target, range) in [(targets::AV2_OBU, 300..530), (targets::IVF_FRAME, 286..551)] {
        let bytes = s.source.slice_bytes(range.clone()).unwrap();
        let checked = |frame, bytes| {
            inspect_target_bytes(
                &s,
                target,
                "selection",
                ByteBacking::Reassembled {
                    bytes,
                    source_ranges: vec![range.clone()],
                },
                Some(frame),
            )
            .unwrap()
        };
        let verified = checked(FrameId(1), bytes.clone());
        assert!(verified.tree.find_by_path("base_q_idx").is_some());
        let mut altered = bytes.to_vec();
        // Same length and OBU syntax, but an unverified coded tile.
        altered[515 - range.start] ^= 1;
        for invalid in [
            checked(FrameId(0), bytes),
            checked(FrameId(1), altered.into()),
        ] {
            assert!(invalid.error_message.is_none());
            assert!(invalid.tree.find_by_path("obu_type").is_some());
            assert!(invalid.tree.find_by_path("base_q_idx").is_none());
            assert!(
                invalid
                    .tree
                    .diagnostics
                    .iter()
                    .any(|d| d.message.contains("no committed assembly"))
            );
        }
    }
}

#[test]
fn av2_sef_shows_the_original_producer_and_retains_its_encoded_selector() {
    let raw = raw_av2();
    let hidden = obu(
        Av2ObuType::RegularTileGroup,
        &[0xe0, 0x12, 0x83, 0xe0, 0, 0, 0xb0],
    );
    let sef = obu(Av2ObuType::RegularSef, &[0xd6]);
    let input = [&raw[..242], &raw[..2], &hidden, &sef].concat();
    let s = Inputs::from_bytes("show.av2", input.into(), Some(Path::new("show.av2"))).unwrap();
    let index = assemblies(&s).unwrap();
    assert_eq!(
        index.av2_sources(SubUnitId(5)),
        Some(&Av2FrameSources::ShowExisting(SubUnitId(4)))
    );
    let show = view(&s, EntityAnchor::SubUnit(SubUnitId(5)));
    assert_eq!(show.error_message, None);
    assert!(show.tree.diagnostics.is_empty());
    let slot = show.tree.find_by_path("frame_to_show_map_idx").unwrap();
    assert_eq!(slot.span.start, BitPos::from_total_bits(0, 18));
    assert_eq!(slot.span.end, BitPos::from_total_bits(0, 21));
    assert_eq!(slot.value, SyntaxValue::UInt(2));
    let hint = show.tree.find_by_path("resolved_order_hint").unwrap();
    assert_eq!(hint.span.effective_bits, 0);
    assert_eq!(hint.value, SyntaxValue::Int(4));
    assert_eq!(show.tree.coverage().opaque_ranges, 0);
}

#[test]
fn av2_sef_uses_the_streams_own_reference_map_after_msdo_renumbering() {
    let bytes = include_bytes!("../../../../codec/av2/tests/data/avm-x-sef.obu");
    let s = Inputs::from_bytes(
        "swap.obu",
        Bytes::from_static(bytes),
        Some(Path::new("swap.obu")),
    )
    .unwrap();
    let index = assemblies(&s).unwrap();
    // The producer used X=1, the SEF now uses X=0. The former X=0
    // producer (#7) has the same dimensions and occupied the same slot.
    let id = SubUnitId(14);
    assert_eq!(
        index.av2_sources(id),
        Some(&Av2FrameSources::ShowExisting(SubUnitId(8)))
    );
    let show = view(&s, EntityAnchor::SubUnit(id));
    assert_eq!(show.error_message, None);
    assert!(show.tree.diagnostics.is_empty());
    let slot = show.tree.find_by_path("frame_to_show_map_idx").unwrap();
    assert_eq!(slot.span.start, BitPos::from_total_bits(0, 18));
    assert_eq!(slot.span.end, BitPos::from_total_bits(0, 21));
    assert_eq!(slot.value, SyntaxValue::UInt(1));
    assert_eq!(
        show.tree.node_at_bit(slot.span.start),
        BitHit::Node(slot.id)
    );
    assert_eq!(show.tree.coverage().opaque_ranges, 0);
}

#[test]
fn av2_discarded_leading_headers_keep_their_original_mfh_and_slot_bits() {
    // AVM forward key, entering without the previous MFH 1, now selected
    // by the first leading SEF and the leading TIP.
    let mut bytes =
        include_bytes!("../../../../codec/av2/tests/data/avm-leading-tip-sef.obu")[76..].to_vec();
    bytes[257 - 76] = 0x4f;
    bytes[262 - 76..267 - 76].copy_from_slice(&[0x50, 0x36, 0xe8, 0x49, 0x40]);
    let session =
        Inputs::from_bytes("open.av2", bytes.into(), Some(Path::new("open.av2"))).unwrap();
    let index = assemblies(&session).unwrap();
    assert_eq!(session.presentation().displays().len(), 4);
    let mut seen = 0;
    for frame in index.frames() {
        let FrameSyntax::Av2 {
            step, multi_frame, ..
        } = frame.syntax
        else {
            unreachable!()
        };
        if step != codec_av2::assembly::Av2DecodeStep::DiscardLeading {
            continue;
        }
        let id = session.sub_units[frame.coded.start].id;
        assert!(index.av2_sources(id).is_none());
        assert!(index.av2_snapshot(id).is_some());
        assert!(multi_frame.is_none());
        let v = view(&session, EntityAnchor::SubUnit(id));
        assert_eq!(v.error_message, None);
        let field = v.tree.find_by_path("cur_mfh_id").unwrap();
        if field.value != SyntaxValue::UInt(1) {
            continue;
        }
        assert_eq!(field.span.start, BitPos::from_total_bits(0, 16));
        assert_eq!(field.span.effective_bits, 3);
        assert_eq!(v.tree.node_at_bit(field.span.start), BitHit::Node(field.id));
        assert!(v.tree.find_by_path("base_q_idx").is_none());
        if seen == 0 {
            let slot = v.tree.find_by_path("frame_to_show_map_idx").unwrap();
            assert_eq!(slot.value, SyntaxValue::UInt(3));
            assert_eq!(slot.span.start, BitPos::from_total_bits(0, 19));
            assert_eq!(slot.span.effective_bits, 3);
            assert_eq!(v.tree.node_at_bit(slot.span.start), BitHit::Node(slot.id));
        } else {
            assert!(v.tree.find_by_path("order_hint").is_some());
        }
        assert!(
            v.tree
                .diagnostics
                .iter()
                .any(|d| d.message.contains("reference history"))
        );
        seen += 1;
    }
    assert_eq!(seen, 2);
}
