//! Independent conditional frame-tool and tile_layout vectors for the 128 x 96 sequence.

use super::*;
use codec_av2::{frame::Av2SegmentSource, seq::Av2TileLayout};

fn key_prefix(override_size: Option<(u8, u8)>) -> MsbBitWriter {
    let mut bits = MsbBitWriter::new();
    bits.write_bits(3, 0b111).unwrap(); // first group, no MFH, sequence 0
    bits.write_bits(3, 1).unwrap(); // assign long-term ID 0
    bits.write_bit(true); // immediate
    bits.write_bit(override_size.is_some());
    bits.write_bits(7, 0).unwrap(); // order_hint
    if let Some((w, h)) = override_size {
        bits.write_bits(7, u64::from(w - 1)).unwrap();
        bits.write_bits(7, u64::from(h - 1)).unwrap();
    }
    bits.write_bits(3, 0).unwrap(); // screen tools, intra BC and disable CDF
    bits
}

fn finish_key(mut bits: MsbBitWriter) -> Av2Obu {
    bits.byte_align_zero();
    bits.write_bits(8, 0xb0).unwrap();
    obu(Kind::ClosedLoopKey, bits)
}

fn context(sequence: &Av2Obu) -> Av2FrameContext<'_> {
    Av2FrameContext {
        header: Av2ObuHeader::new(Kind::ClosedLoopKey),
        sequence,
        multi_frame: None,
        references: None,
        first_picture_in_tu: true,
    }
}

#[test]
fn filter_codes_resolve_raw_indices_and_the_forbidden_ccso_position() {
    use codec_av2::frame::{Av2CcsoParameters, Av2CdefStrength, Av2RestorationPlane};
    use wire_codec::ValueStatus;

    let ccso = Av2CcsoParameters::F.ccso_ext_filter.descriptor();
    let classes = Av2RestorationPlane::F.num_filter_classes_idx.descriptor();
    for (field, code, label) in [
        (Av2CdefStrength::F.cdef_y_sec_strength.descriptor(), 3, "4"),
        (Av2CdefStrength::F.cdef_uv_sec_strength.descriptor(), 3, "4"),
        (classes, 6, "12"),
        (classes, 7, "16"),
        (ccso, 6, "(0, 2)"),
    ] {
        let info = field.resolve(Some(&SyntaxValue::UInt(code))).value.unwrap();
        assert_eq!(info.status, ValueStatus::Assigned);
        assert_eq!(info.label, label);
    }
    let info = ccso.resolve(Some(&SyntaxValue::UInt(7))).value.unwrap();
    assert_eq!(info.status, ValueStatus::Forbidden);
}

#[test]
fn lossless_key_omits_delta_q_filter_and_tx_selection_bits() {
    let mut bits = key_prefix(None);
    bits.write_bits(8, 0).unwrap();
    bits.write_bits(2, 0).unwrap(); // segmentation and QM disabled
    bits.write_bits(2, 1).unwrap(); // reduced transform set
    let key = finish_key(bits);
    let sequence = seq();
    let report = Av2FrameInfo::inspect_bytes_with(key.payload().clone(), context(&sequence));
    let info = report.parsed.unwrap();
    let tools = info.tools.as_ref().unwrap();
    assert!(tools.segments.coded_lossless());
    assert!(!tools.segments.allow_tcq);
    assert!(tools.tx_mode_select.is_none() && tools.deblocking.is_none());
    assert!(
        tools.gdf.is_none()
            && tools.cdef.is_none()
            && tools.restoration.is_none()
            && tools.ccso.is_none()
    );
    assert_eq!(info.header_bits(), Some(29));
    assert_eq!(info.tile_groups[0].tiles[0].data, 4..5);
    assert!(
        !report
            .tree
            .nodes
            .iter()
            .any(|node| node.name() == "delta_q_present")
    );
    let reduced = report
        .tree
        .find_by_path("frame_header_info.tools.reduced_tx_set")
        .unwrap();
    assert_eq!(reduced.value, SyntaxValue::UInt(1));
    assert_eq!(reduced.span.start, BitPos::from_total_bits(0, 28));
    assert_eq!(reduced.span.end, BitPos::from_total_bits(0, 30));
}

fn segmented_key(index: u64) -> Av2Obu {
    let mut bits = key_prefix(None);
    bits.write_bits(8, 124).unwrap();
    bits.write_bit(true); // segmentation
    bits.write_bit(true); // ALT_Q
    bits.write_bits(10, 1024 - 124).unwrap(); // su(10), makes segment 0 lossless
    bits.write_bits(2, 0).unwrap();
    bits.write_bits(7 * 3, 0).unwrap(); // other segment features are off
    bits.write_bit(true); // using_qmatrix
    bits.write_bits(2, 2).unwrap(); // three sets
    for y in [9, 11, 14] {
        bits.write_bits(4, y).unwrap();
        bits.write_bit(true); // UV equals Y
    }
    bits.write_bit(false); // delta_q_present
    for value in [index, 0, 1, 2, 1, 0, 2] {
        // no qm_index for segment 0
        bits.write_bits(2, value).unwrap();
    }
    bits.write_bits(12, 0).unwrap(); // disable filters, largest transform, full set
    finish_key(bits)
}

#[test]
fn only_lossy_segments_signal_a_matrix_selector_and_reject_unused_codes() {
    let sequence = seq();
    let ctx = context(&sequence);
    let key = segmented_key(2);
    let report = Av2FrameInfo::inspect_bytes_with(key.payload().clone(), ctx);
    let info = report.parsed.unwrap();
    let unit = assemble(
        &mut Av2TemporalAssembler::default(),
        vec![td(), sequence.clone(), key],
    )
    .unwrap();
    assert_eq!(unit.frames()[0].info(), &info);
    let segments = &info.tools.as_ref().unwrap().segments;
    let segmentation = segments.segmentation.as_ref().unwrap();
    let Av2SegmentSource::Frame(rows) = &segmentation.source else {
        panic!("expected signalled features");
    };
    assert_eq!(rows.len(), 8);
    assert_eq!(rows[0].feature_value, -124);
    assert!(segmentation.segmentation_update_map && !segmentation.segmentation_temporal_update);
    assert_eq!(
        segments
            .matrices
            .iter()
            .map(|matrix| matrix.qm_y)
            .collect::<Vec<_>>(),
        [9, 11, 14]
    );
    assert_eq!(
        segments.qm_index,
        [
            None,
            Some(2),
            Some(0),
            Some(1),
            Some(2),
            Some(1),
            Some(0),
            Some(2)
        ]
    );
    assert!(!segments.coded_lossless());
    assert_eq!(info.header_bits(), Some(105));
    assert_eq!(info.tile_groups[0].tiles[0].data, 14..15);
    let path = "frame_header_info.tools.segments.segment[1].qm_index";
    let first = report.tree.find_by_path(path).unwrap();
    assert_eq!(first.span.start, BitPos::from_byte(10));
    assert_eq!(first.span.end, BitPos::from_total_bits(0, 82));
    assert_eq!(
        report.tree.node_at_bit(first.span.start),
        BitHit::Node(first.id)
    );
    let bad = segmented_key(3);
    let mut plain = ByteReader::new(bad.payload().clone());
    let error = Av2FrameInfo::decode_wire_with(&mut plain, ctx).unwrap_err();
    let (report, remaining) = Av2FrameInfo::inspect_prefix_with(bad.payload().clone(), ctx);
    assert_eq!(error.to_string(), report.parsed.unwrap_err().to_string());
    assert_eq!(plain.remaining(), remaining.len());
    assert_eq!(
        report.tree.find_by_path(path).unwrap().status,
        NodeStatus::Invalid
    );
}

#[test]
fn frame_grid_can_be_reused_replaced_or_made_ineligible_by_resize() {
    let mut a = Av2TemporalAssembler::default();
    let sequence = new_layout(0xe1); // inherited 1 x 1 grid, changes allowed
    let mut reuse = key_prefix(None);
    reuse.write_bit(true);
    intra_tools(&mut reuse);
    let first = assemble(&mut a, vec![td(), sequence.clone(), finish_key(reuse)]).unwrap();
    let tiles = first.frames()[0].info().tile_info.as_ref().unwrap();
    assert!(tiles.layout.is_none());
    assert_eq!(tiles.grid().tile_count(), 1);
    let mut change = key_prefix(None);
    change.write_bit(false); // signal fresh layout
    change.write_bit(false); // explicit sizes
    change.write_bit(false); // first column is one SB, second width inferred
    change.write_bit(true); // single row of two SB
    change.write_bit(true); // context_update_tile_id
    change.write_bits(2, 0).unwrap();
    intra_tools(&mut change);
    change.write_bit(false); // all tiles
    change.byte_align_zero();
    change.write_bits(8, 0).unwrap(); // one byte before last tile
    change.write_bits(8, 0x40).unwrap();
    let second = assemble(&mut a, vec![td(), sequence, finish_key(change)]).unwrap();
    let info = second.frames()[0].info();
    let tiles = info.tile_info.as_ref().unwrap();
    let Some(Av2TileLayout::Explicit(layout)) = tiles.layout.as_ref() else {
        panic!("expected explicit grid")
    };
    assert_eq!(layout.width_in_sbs_minus_1, [0, 0]);
    assert_eq!(layout.height_in_sbs_minus_1, [1]);
    assert_eq!(tiles.context_update_tile_id, Some(1));
    assert_eq!(info.tile_groups[0].tiles.len(), 2);
    assert!(second.retained_heap_bytes() > first.retained_heap_bytes());

    let mut smaller = key_prefix(Some((64, 48)));
    smaller.write_bit(true); // new uniform layout; reuse flag absent
    intra_tools(&mut smaller);
    let sequence = new_layout(0xf1); // 2 x 1 grid cannot fit
    let key = finish_key(smaller);
    let report = Av2FrameInfo::inspect_bytes_with(key.payload().clone(), context(&sequence));
    let info = report.parsed.unwrap();
    assert!(info.has_all_tiles());
    let tiles = info.tile_info.unwrap();
    assert!(matches!(tiles.layout, Some(Av2TileLayout::Uniform(_))));
    assert_eq!(tiles.grid().tile_count(), 1);
    assert!(
        !report
            .tree
            .nodes
            .iter()
            .any(|n| n.name() == "reuse_tile_info")
    );
}

#[test]
fn misselected_parameters_point_to_the_frame_reference() {
    let key = clk();
    let wrong = with_sequence_id(1);
    let report = Av2FrameInfo::inspect_bytes_with(key.payload().clone(), context(&wrong));
    assert!(report.parsed.is_err());
    let field = report
        .tree
        .find_by_path("frame_header_info.prefix.seq_header_id_in_frame_header")
        .unwrap();
    assert_eq!(field.status, NodeStatus::Invalid);
    assert_eq!(field.span.start, BitPos::from_total_bits(0, 2));

    let oversize = mfh(129, 64);
    let sequence = seq();
    let key = picture(Kind::ClosedLoopKey, 1, Av2Output::Immediate, Some((64, 48)));
    let ctx = Av2FrameContext {
        multi_frame: Some(&oversize),
        ..context(&sequence)
    };
    let report = Av2FrameInfo::inspect_bytes_with(key.payload().clone(), ctx);
    assert!(report.parsed.is_err());
    let field = report
        .tree
        .find_by_path("frame_header_info.prefix.cur_mfh_id")
        .unwrap();
    assert_eq!(field.status, NodeStatus::Invalid);
    assert_eq!(field.span.start, BitPos::from_total_bits(0, 1));
    assert_eq!(field.span.end, BitPos::from_total_bits(0, 4));
}
