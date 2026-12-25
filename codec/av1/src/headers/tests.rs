use std::collections::VecDeque;

use tokio_util::bytes::Bytes;
use wire_codec::{
    BitHit, BitPos, BitWrite, MsbBitReader, MsbBitWriter, NodeStatus, SyntaxTree, WireInspect,
};
use yams_diagnostics::Diagnostic;

use super::*;
use crate::{obu::Av1Obu, seq::Av1FrameIdLengths};

// Independent low-overhead AV1 vectors. The first ten bytes of this key
// payload are the uncompressed header. Its base_q_idx starts at bit 20.
pub(crate) const KEY: &[u8] = &[0x14, 0, 0x20, 0xf0, 0, 0, 0x40, 0x02, 0x20, 0x40];
const INTER: &[u8] = &[
    0x33, 1, 0xe0, 0x40, 0, 0, 6, 0xa0, 0, 0, 1, 0x40, 0, 0, 0x40, 0,
];

pub(crate) fn sequence() -> Av1SequenceHeader {
    Av1SequenceHeader::parse_payload(&[0, 0, 0, 3, 0x2c, 0x1c, 0x4d, 0xaf, 0x98, 4]).unwrap()
}

pub(crate) fn context(sequence: &Av1SequenceHeader) -> HeaderContext<'_> {
    HeaderContext {
        sequence,
        obu_type: Av1ObuType::Frame,
        extension: None,
        previous_frame_id: None,
        references: [None; 8],
    }
}

pub(crate) fn coded(bytes: &[u8], ctx: HeaderContext<'_>) -> Box<FrameHeader> {
    let FrameSyntax::Coded(header) = FrameSyntax::decode_with_exact(bytes, ctx).unwrap() else {
        panic!("expected coded frame")
    };
    header
}

fn continuous(tree: &SyntaxTree) {
    assert!(tree.diagnostics.is_empty(), "{:?}", tree.diagnostics);
    for parent in &tree.nodes {
        let mut pos = parent.span.start;
        let mut any = false;
        for child in tree.nodes.iter().filter(|n| n.parent == Some(parent.id)) {
            assert_eq!(child.span.start, pos, "{}", child.name());
            assert!(child.span.end <= parent.span.end);
            pos = child.span.end;
            any = true;
        }
        if any {
            assert_eq!(pos, parent.span.end, "{}", parent.name());
        } else if parent.span.effective_bits > 0 {
            assert_eq!(tree.node_at_bit(parent.span.start), BitHit::Node(parent.id));
        }
    }
}

#[test]
fn complete_headers_match_at_each_split_and_cut_and_preserve_tile_payload() {
    let sequence = sequence();
    let key = coded(KEY, context(&sequence));
    assert_eq!(
        (key.width, key.height, key.mi_cols, key.mi_rows),
        (66, 50, 18, 14)
    );
    assert_eq!(key.refresh_frame_flags, 0xff);
    assert_eq!(key.invalidated_slots, 0xff);
    assert_eq!(key.quant.base_q_idx, 15);
    assert_eq!(key.tile_info.mi_col_starts, [0, 18]);
    assert_eq!(key.tile_info.mi_row_starts, [0, 14]);
    for (header, refs) in [(KEY, [None; 8]), (INTER, [Some(key.as_ref()); 8])] {
        let ctx = HeaderContext {
            references: refs,
            ..context(&sequence)
        };
        let raw = [header, &[0x99, 0x7e]].concat();
        for cut in 0..=raw.len() {
            let (report, rest) =
                FrameSyntax::inspect_prefix_with(Bytes::copy_from_slice(&raw[..cut]), ctx);
            assert_eq!(report.parsed.is_ok(), cut >= header.len(), "cut {cut}");
            if cut >= header.len() {
                assert_eq!(rest.as_ref(), &raw[header.len()..cut]);
                continuous(&report.tree);
                if header == KEY {
                    let q = report
                        .tree
                        .find_by_path("uncompressed_header.quantization_params.base_q_idx")
                        .unwrap();
                    assert_eq!(q.value, SyntaxValue::UInt(15));
                    assert_eq!(q.span.start, BitPos::new(2, 4));
                    assert_eq!(q.span.end, BitPos::new(3, 4));
                    let width = report
                        .tree
                        .find_by_path("uncompressed_header.frame_size.frame_width")
                        .unwrap();
                    assert_eq!(width.value, SyntaxValue::UInt(66));
                    assert_eq!(width.span.effective_bits, 0);
                    assert_eq!(width.desc.unit, Some("px"));
                    assert_eq!(
                        width.semantics().refs().next(),
                        Some(
                            &media_standards::AV1
                                .reference(wire_codec::RefRole::Syntax, Some("5.9.8"))
                        )
                    );
                }
            } else {
                assert_eq!(rest.as_ref(), &raw[..cut]);
                assert!(!report.tree.diagnostics.is_empty());
                assert!(
                    report
                        .tree
                        .nodes
                        .iter()
                        .any(|n| n.status == NodeStatus::Truncated)
                );
            }
            for split in 0..=cut {
                let mut deque = VecDeque::with_capacity(cut);
                for &byte in raw[..split].iter().rev() {
                    deque.push_front(byte);
                }
                deque.extend(&raw[split..cut]);
                let mut reader = ByteReader::new(deque);
                let plain = FrameSyntax::decode_with(&mut reader, ctx);
                assert_eq!(reader.remaining(), rest.len());
                match (plain, &report.parsed) {
                    (Ok(a), Ok(b)) => assert_eq!(&a, b),
                    (Err(a), Err(b)) => assert_eq!(
                        a.diagnostic().unwrap().code(),
                        b.diagnostic().unwrap().code()
                    ),
                    result => panic!("plain/tracing disagreement {result:?}"),
                }
            }
        }
    }
}

#[test]
fn display_requires_the_right_live_slot_and_frame_alignment_is_checked() {
    let mut seq = sequence();
    let mut key = coded(KEY, context(&seq));
    let show = |seq: &Av1SequenceHeader, reference: Option<&FrameHeader>, raw| {
        let mut ctx = context(seq);
        ctx.obu_type = Av1ObuType::FrameHeader;
        ctx.references[3] = reference;
        FrameSyntax::inspect_slice_with(&[raw], ctx)
    };
    let missing = show(&seq, None, 0xb8);
    assert!(matches!(
        missing.parsed,
        Err(Av1CodecError::MissingReference { slot: 3 })
    ));
    let slot = missing
        .tree
        .find_by_path("uncompressed_header.frame_to_show_map_idx")
        .unwrap();
    assert_eq!(slot.status, NodeStatus::Invalid);
    assert_eq!(missing.tree.diagnostics[0].node_id, slot.id);
    assert!(matches!(
        show(&seq, Some(&key), 0xb8).parsed,
        Err(Av1CodecError::InvalidFrameHeader {
            field: "frame_to_show_map_idx",
            ..
        })
    ));
    key.showable_frame = true;
    key.current_frame_id = Some(5);
    seq.tools.frame_id_lengths = Some(Av1FrameIdLengths {
        delta: 2,
        additional: 1,
    });
    let shown = show(&seq, Some(&key), 0xbb);
    assert_eq!(
        shown.parsed.unwrap(),
        FrameSyntax::ShowExisting {
            slot: 3,
            display_frame_id: Some(5)
        }
    );
    continuous(&shown.tree);
    assert!(matches!(
        show(&seq, Some(&key), 0xb9).parsed,
        Err(Av1CodecError::InvalidFrameHeader {
            field: "display_frame_id",
            ..
        })
    ));
    let mut invalid = KEY.to_vec();
    *invalid.last_mut().unwrap() |= 1;
    let report = FrameSyntax::inspect_slice_with(&invalid, context(&sequence()));
    assert!(matches!(
        report.parsed,
        Err(Av1CodecError::InvalidTrailingBits { field: "zero_bit" })
    ));
    assert_eq!(report.tree.diagnostics[0].span.start, BitPos::new(9, 7));
}

#[test]
fn nonminimal_sequence_widths_and_reference_sizing_survive_a_superres_change() {
    let mut seq = sequence();
    seq.tools.dimension_bits = Some([12, 11]);
    let obu = seq.to_obu().unwrap();
    assert_eq!(Av1SequenceHeader::from_obu(&obu).unwrap(), seq);
    let mut writer = MsbBitWriter::new();
    writer.write_bits(12, 64).unwrap();
    writer.write_bits(11, 46).unwrap();
    writer.write_bit(false);
    let raw = writer.into_vec();
    let size = Size::read(
        &mut MsbBitReader::new(&raw),
        &context(&seq),
        None,
        true,
        false,
    )
    .unwrap();
    assert_eq!((size.width, size.height), (65, 47));
    seq.tools.dimension_bits = Some([6, 11]);
    assert!(matches!(
        seq.to_obu(),
        Err(Av1CodecError::InvalidSequenceHeader {
            context: "frame_size_bits",
            ..
        })
    ));
    let seq =
        Av1SequenceHeader::parse_payload(&[0, 0, 0, 3, 0x37, 0xfb, 0xee, 0xd7, 0xdc, 2]).unwrap();
    let key = coded(
        &[
            0x14, 1, 0x64, 0x3c, 0, 0x80, 0, 0x11, 8, 0x24, 4, 0x1f, 0xc4,
        ],
        context(&seq),
    );
    assert_eq!(
        (key.upscaled_width, key.width, key.superres_denom),
        (128, 85, 12)
    );
    let ctx = HeaderContext {
        references: [Some(&key); 8],
        ..context(&seq)
    };
    let refs = ReferenceMap {
        slots: [0; 7],
        hints: [0; 7],
    };
    let mut bits = MsbBitReader::new(&[0x80]); // found_ref=1, use_superres=0
    let size = Size::read(&mut bits, &ctx, Some(&refs), true, false).unwrap();
    assert_eq!((size.width, size.render_width, size.height), (128, 128, 96));
    assert_eq!(bits.position_bits(), 2);
}

fn tiled() -> Box<FrameHeader> {
    let seq =
        Av1SequenceHeader::parse_payload(&[0, 0, 0, 3, 0xad, 0xff, 0xe6, 0xd7, 0xcc, 2]).unwrap();
    let mut ctx = context(&seq);
    ctx.obu_type = Av1ObuType::FrameHeader;
    let raw = [0x14, 0, 0x33, 0x0f, 0, 0, 4, 0x21, 0x96, 9, 0x20, 0x50];
    let report = FrameSyntax::inspect_slice_with(&raw, ctx);
    continuous(&report.tree);
    let header = coded(&raw, ctx);
    assert_eq!(header.tile_info.mi_col_starts, [0, 32, 48]);
    assert_eq!(header.tile_info.count(), 2);
    header
}

#[derive(Debug)]
struct Group(Vec<(Tile, Bytes)>);

impl WireInspectWith<(&FrameHeader, usize, bool)> for Group {
    type Error = Av1CodecError;
    const SCHEMA: &'static StructSchema = &Av1Obu::SCHEMA;

    fn decode_wire_with<C: ByteCursor>(
        c: &mut C,
        (header, start, in_frame): (&FrameHeader, usize, bool),
    ) -> Av1CodecResult<Self> {
        let (_, group) = Av1Obu::decode_with_payload(c, |h, child| {
            assert_eq!(h.obu_type, Av1ObuType::TileGroup);
            let mut tiles = Vec::new();
            let next = read_tile_group(child, header, start, in_frame, |tile, bytes, _| {
                tiles.push((tile, bytes));
                Ok::<_, Av1CodecError>(())
            })?;
            assert_eq!(next, start + tiles.len());
            Ok::<_, Av1CodecError>(Group(tiles))
        })?;
        Ok(group)
    }
}

#[test]
fn tile_group_sizes_are_little_endian_and_spans_are_relative_to_bounded_payload() {
    let mut header = tiled();
    for width in 1..=4 {
        header.tile_info.tile_size_bytes = width;
        let mut raw = vec![0x22, width + 4, 0x00, 1];
        raw.resize(3 + usize::from(width), 0);
        let offset = raw.len();
        raw.extend([0xaa, 0xbb, 0xcc]);
        let (report, rest) = Group::inspect_prefix_with(
            Bytes::from([raw.as_slice(), &[0x12, 0]].concat()),
            (&header, 0, false),
        );
        assert_eq!(rest.as_ref(), &[0x12, 0]);
        let group = report.parsed.unwrap();
        assert_eq!(group.0.len(), 2);
        assert_eq!(group.0[0].1.as_ref(), &[0xaa, 0xbb]);
        assert_eq!(group.0[1].1.as_ref(), &[0xcc]);
        assert_eq!(group.0[1].0.mi_col_start, 32);
        assert_eq!(group.0[1].0.range, offset..offset + 1);
        let node = report
            .tree
            .find_by_path("payload.tile[0].tile_data")
            .unwrap();
        assert_eq!(node.span.byte_range(), offset..offset + 2);
        assert_eq!(
            report.tree.find_by_path("payload").unwrap().desc.rust_name,
            "tile_payload"
        );
        continuous(&report.tree);
        let shallow = Av1Obu::inspect_bytes(Bytes::from(raw));
        assert_eq!(
            shallow.tree.find_by_path("payload").unwrap().desc.rust_name,
            "tile_payload"
        );
        assert_eq!(shallow.parsed.unwrap().payload.len(), offset + 1);
    }
}

#[test]
fn tile_groups_reject_gaps_duplicate_indices_bad_padding_and_unavailable_payloads() {
    let mut header = tiled();
    header.tile_info.tile_size_bytes = 1;
    for (raw, start) in [(0x80, 0), (0xe0, 1)] {
        let report = Group::inspect_slice_with(&[0x22, 2, raw, 0xac], (&header, start, false));
        assert_eq!(report.parsed.unwrap().0[0].0.index, start);
        continuous(&report.tree);
    }
    for (raw, start, in_frame, field) in [
        (0xe0, 0, false, "tg_start"),
        (0x80, 1, false, "tg_start"),
        (0xc0, 1, false, "tg_end"),
        (0x80, 0, true, "tile_start_and_end_present_flag"),
        (0, 1, false, "tile_start_and_end_present_flag"),
    ] {
        let report = Group::inspect_slice_with(&[0x22, 2, raw, 0xac], (&header, start, in_frame));
        assert!(
            matches!(report.parsed,Err(Av1CodecError::InvalidTileGroup{field:found,..}) if found==field)
        );
        let node = report
            .tree
            .find_by_path(&format!("payload.tile_group_header.{field}"))
            .unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(report.tree.diagnostics[0].node_id, node.id);
    }
    let bytes = Bytes::from_static(&[0x22, 3, 0, 3, 0xaa, 0x12, 0]);
    let (report, suffix) = Group::inspect_prefix_with(bytes, (&header, 0, false));
    assert_eq!(suffix.as_ref(), &[0x12, 0]);
    assert!(matches!(report.parsed, Err(Av1CodecError::Wire(_))));
    let data = report
        .tree
        .find_by_path("payload.tile[0].tile_data")
        .unwrap();
    assert_eq!(data.status, NodeStatus::Truncated);
    assert_eq!(data.span.byte_range(), 4..5);
    let pad = Group::inspect_slice_with(&[0x22, 2, 0x81, 0xac], (&header, 0, false));
    assert!(matches!(
        pad.parsed,
        Err(Av1CodecError::InvalidTrailingBits { .. })
    ));
    assert_eq!(pad.tree.diagnostics[0].span.start, BitPos::new(2, 7));
}

#[test]
fn short_signalling_selects_future_then_past_and_preserves_the_logical_pair() {
    let seq = sequence();
    let mut key = coded(KEY, context(&seq));
    let mut slots = std::array::from_fn::<_, 8, _>(|_| key.clone());
    for (slot, hint) in slots.iter_mut().zip([9, 8, 7, 6, 11, 13, 12, 5]) {
        slot.order_hint = hint;
    }
    let ctx = HeaderContext {
        references: slots.each_ref().map(|h| Some(h.as_ref())),
        ..context(&seq)
    };
    let mut b = MsbBitReader::new(&[0x8c]); // short, LAST=0, GOLD=6 (future)
    assert!(matches!(
        ReferenceMap::read(&mut b, &ctx, None, 10),
        Err(Av1CodecError::InvalidFrameHeader {
            field: "gold_frame_idx",
            ..
        })
    ));
    let mut b = MsbBitReader::new(&[0x86]); // short, LAST=0, GOLD=3
    let refs = ReferenceMap::read(&mut b, &ctx, None, 10).unwrap();
    assert_eq!(refs.slots, [0, 1, 2, 3, 4, 6, 5]);
    assert_eq!(refs.skip_pair(10, seq.tools.order_hint_bits), Some([1, 5]));
    assert_eq!(relative_dist(0, 127, 7), 1);
    assert_eq!(relative_dist(127, 0, 7), -1);
    key.order_hint = 1;
    let ctx = HeaderContext {
        references: [Some(&key); 8],
        ..context(&seq)
    };
    let refs = ReferenceMap::read(&mut MsbBitReader::new(&[0x86]), &ctx, None, 10).unwrap();
    assert_eq!(refs.slots, [0, 7, 6, 3, 5, 4, 2]);
    assert_eq!(refs.skip_pair(10, seq.tools.order_hint_bits), None);
}

#[test]
fn frame_id_wrap_invalidations_and_hint_mismatches_do_not_mutate_committed_slots() {
    let mut seq = sequence();
    let mut key = coded(KEY, context(&seq));
    key.current_frame_id = Some(7);
    seq.tools.frame_id_lengths = Some(Av1FrameIdLengths {
        delta: 2,
        additional: 1,
    });
    let committed = HeaderContext {
        references: [Some(&key); 8],
        ..context(&seq)
    };
    let mut pending = committed;
    assert_eq!(pending.invalidate(false, Some(1), None), 0);
    let mut hints = [0; 8];
    hints[3] = 1;
    assert_eq!(pending.invalidate(false, Some(1), Some(hints)), 1 << 3);
    assert!(pending.references[3].is_none());
    assert_eq!(committed.reference(3).unwrap().current_frame_id, Some(7));
    assert_eq!(pending.invalidate(false, Some(4), None), 0xf7);
    let result = ReferenceMap::read(&mut MsbBitReader::new(&[0; 5]), &committed, Some(1), 1);
    assert!(matches!(
        result,
        Err(Av1CodecError::InvalidFrameHeader {
            field: "delta_frame_id_minus_1",
            ..
        })
    ));
}

#[test]
fn primary_parameters_are_inherited_per_feature_and_lossless_is_per_segment() {
    let seq = sequence();
    let mut primary = coded(KEY, context(&seq));
    let mut w = MsbBitWriter::new();
    w.write_bit(true);
    for seg in 0..8 {
        for feature in 0..8 {
            let enabled = matches!((seg, feature), (1, 0) | (2, 1) | (3, 5) | (4, 7));
            w.write_bit(enabled);
            if enabled {
                match feature {
                    0 => w.write_su(9, -256).unwrap(),
                    1 => w.write_su(7, -64).unwrap(),
                    5 => w.write_bits(3, 5).unwrap(),
                    _ => {}
                }
            }
        }
    }
    primary.segmentation = Segmentation::read(&mut MsbBitReader::new(&w.into_vec()), None).unwrap();
    let inherited = Segmentation::read(&mut MsbBitReader::new(&[0x80]), Some(&primary)).unwrap();
    assert!(!inherited.update_data && !inherited.update_map && inherited.seg_id_pre_skip);
    assert_eq!(inherited.last_active_seg_id, 4);
    assert_eq!(inherited.feature_data[1][0], -255);
    assert_eq!(inherited.feature_data[2][1], -63);
    assert_eq!(inherited.feature_data[3][5], 5);
    assert_eq!(
        primary.quant.lossless(&inherited),
        [false, true, false, false, false, false, false, false]
    );
    primary.loop_filter.ref_deltas[2] = 7;
    let lf = LoopFilter::read(&mut MsbBitReader::new(&[0, 0, 0]), false, Some(&primary)).unwrap();
    assert_eq!(lf.ref_deltas[2], 7);
    assert!(!lf.delta_enabled);
}

#[test]
fn explicit_tile_grid_global_model_and_grain_use_the_signalled_context() {
    let mut w = MsbBitWriter::new();
    w.write_bit(false);
    w.write_ns(3, 1).unwrap();
    w.write_ns(2, 0).unwrap();
    w.write_bits(2, 2).unwrap();
    w.write_bits(2, 1).unwrap();
    let grid = TileInfo::read(&mut MsbBitReader::new(&w.into_vec()), 48, 30, false).unwrap();
    assert_eq!(grid.mi_col_starts, [0, 32, 48]);
    assert_eq!(grid.mi_row_starts, [0, 16, 30]);
    assert_eq!((grid.context_update_tile_id, grid.tile_size_bytes), (2, 2));
    let seq = sequence();
    let mut primary = coded(KEY, context(&seq));
    primary.global_motion[0].params[0] = 1 << 13;
    let models = GlobalMotion::read(
        &mut MsbBitReader::new(&[0xa2, 0x00, 0x00]),
        Some(&primary),
        true,
    )
    .unwrap();
    // A positive primary center mirrors the subexponential code. Value 1
    // increments the previous translation by one eighth of a pixel.
    assert_eq!((models[0].kind, models[0].params[0]), (1, 2 << 13));
    assert_eq!(models[1], GlobalMotion::default());
    let mut w = MsbBitWriter::new();
    w.write_bit(true);
    w.write_bits(16, 12).unwrap();
    w.write_bits(4, 1).unwrap();
    w.write_bits(16, 0x73c2).unwrap();
    w.write_bit(true);
    w.write_bits(4, 0).unwrap();
    w.write_bits(16, 0x8180).unwrap();
    w.write_bits(6, 0).unwrap();
    let refs = ReferenceMap {
        slots: [0; 7],
        hints: [0; 7],
    };
    let grain = FilmGrain::read(
        &mut MsbBitReader::new(&w.into_vec()),
        &context(&seq),
        Av1FrameType::Key,
        &refs,
    )
    .unwrap()
    .unwrap();
    assert_eq!(grain.points[0], [(0x73, 0xc2)]);
    assert_eq!(grain.ar_coeffs, [vec![], vec![1], vec![0]]);
    primary.grain = Some(grain.clone());
    let ctx = HeaderContext {
        references: [Some(&primary); 8],
        ..context(&seq)
    };
    let inherited = FilmGrain::read(
        &mut MsbBitReader::new(&[0x80, 0x08, 0]),
        &ctx,
        Av1FrameType::Inter,
        &refs,
    )
    .unwrap()
    .unwrap();
    assert_eq!(inherited, FilmGrain { seed: 16, ..grain });
}
