//! AV2 §§5.9, 6.9. AVM emitted AVM_DEFAULT with --enable-lcr=1
//! --enable-atlas=1 for the 128x96 8-bit input. The other records were
//! independently written by AVM av2_write_atlas_segment_info, including
//! the grid geometries from Annex G.2.3 and G.3.
use std::collections::VecDeque;

use bytes::{Bytes, BytesMut};
use codec_av2::{
    assembly::{Av2AssemblyError, Av2TemporalAssembler, Av2TemporalUnit},
    atlas::{
        Av2AtlasBackground, Av2AtlasGrid, Av2AtlasLayout as Layout, Av2AtlasMode as Mode,
        Av2BasicAtlasSegment, Av2MultistreamAtlasSegment,
    },
    errors::{Av2CodecError, Av2CodecResult},
    obu::{Av2Obu, Av2ObuBudget, Av2ObuHeader, Av2ObuStream, Av2ObuType, GLOBAL_XLAYER_ID},
};
use wire_codec::{
    BitHit, BitPos, BitWrite, ByteReader, ByteWriter, MsbBitWriter, NodeStatus, SyntaxTree,
    SyntaxValue::{self, Bool, UInt},
    WireCodecError, WireDecode, WireEncode, WireInspect,
};

const AVM_DEFAULT: &[u8] = &[0x04, 0x44, 0x1d, 0xbe, 0x40];
const UNIFORM: &[u8] = &[0x08, 0x44, 0xb6, 0xe0, 0x05, 0x00, 0x00, 0x50, 0x12];
const GROUPS: &[u8] = &[
    0x14, 0xc4, 0x03, 0xb4, 0x80, 0x05, 0x00, 0x00, 0x50, 0x00, 0x08, 0x70, 0x01, 0x0e, 0x1f, 0x4b,
    0xa5, 0xc2, 0x3f, 0x80, 0xd0,
];
const BASIC: &[u8] = &[
    0x19, 0x44, 0xaa, 0x02, 0x04, 0x0c, 0x2c, 0x58, 0x31, 0x02, 0x48, 0xc1, 0x89, 0xc1, 0x88, 0x12,
    0x48, 0x06, 0x11, 0xa0, 0xc4, 0x09, 0x30, 0x8f, 0xe0, 0x34,
];
const BASIC_UNBOUND: &[u8] = &[
    0x14, 0x44, 0xa8, 0x02, 0x04, 0x0c, 0x2f, 0x06, 0x20, 0x49, 0x06, 0x27, 0x06, 0x20, 0x49, 0x03,
    0x08, 0xd0, 0x62, 0x04, 0x92,
];
const SINGLE: &[u8] = &[0x06, 0x44, 0xac, 0x04, 0x00, 0x18, 0x08];
const MULTISTREAM: &[u8] = &[
    0x17, 0xc4, 0x1f, 0xa4, 0x01, 0x02, 0x06, 0x16, 0x16, 0x0c, 0x40, 0x92, 0x30, 0x62, 0x70, 0x62,
    0x04, 0x92, 0x01, 0x84, 0x68, 0x31, 0x02, 0x49,
];
const ALPHA_DISABLED: &[u8] = &[
    0x18, 0xc4, 0x1f, 0xa5, 0x01, 0x02, 0x06, 0x16, 0x0b, 0x06, 0x20, 0x49, 0x18, 0x31, 0x38, 0x31,
    0x02, 0x49, 0x00, 0xc2, 0x34, 0x18, 0x81, 0x24, 0x80,
];
const ALPHA: &[u8] = &[
    0x1e, 0xc4, 0x1f, 0xa5, 0x01, 0x02, 0x06, 0x17, 0x88, 0x10, 0xf5, 0x8b, 0x06, 0x20, 0x49, 0x8c,
    0x18, 0x9c, 0x18, 0x81, 0x24, 0x40, 0x30, 0x8d, 0x06, 0x20, 0x49, 0x84, 0x7f, 0x01, 0xa0,
];

// First complete TU from AVM 1.0.0 avmenc --obu --limit=2 --passes=1
// --cpu-used=9 --threads=1 --enable-lcr=1 --enable-atlas=1, 128x96 I420.
// AVM's local LCR references global LCR 1 without carrying it. Supply that
// definition separately so the original stream remains byte-for-byte testable.
const AVM_FIRST_TU: &[u8] = &[
    0x01, 0x08, 0x05, 0x40, 0x24, 0x00, 0x00, 0x40, 0x04, 0x44, 0x1d, 0xbe, 0x40, 0x18, 0x04, 0x80,
    0x0a, 0x20, 0x19, 0xbf, 0xdf, 0x07, 0x98, 0x00, 0x00, 0x03, 0xbb, 0xb9, 0xa0, 0x26, 0xaf, 0xce,
    0xef, 0xd4, 0x9b, 0x99, 0x5a, 0x10, 0x89, 0x02, 0x10, 0xf0, 0x0b, 0x98, 0x00, 0xa2, 0x0a, 0x00,
    0xf6, 0xab, 0xf1, 0x26, 0x51, 0x13, 0x55, 0x91, 0xef, 0xd5, 0x74, 0xb5, 0x1b, 0x5a, 0xb6, 0x7b,
    0x09, 0x45, 0xd0, 0x85, 0x5a, 0x92, 0x43, 0x56, 0x9e, 0x87, 0xd0, 0xf3, 0xfe, 0xcb, 0x88, 0x36,
    0x97, 0x86, 0xf9, 0x7d, 0x92, 0xe1, 0xf0, 0xc2, 0x5d, 0xdd, 0xaa, 0x7b, 0xca, 0x20, 0x6d, 0x0f,
    0xfd, 0xb1, 0x93, 0xff, 0x69, 0x5e, 0x77, 0x0c, 0x4c, 0x64, 0xcb, 0x26, 0xf5, 0x98, 0xa3, 0x2c,
    0xa4, 0x41, 0x24, 0x81, 0x98, 0xf0, 0xce, 0x8d, 0x3e, 0x20, 0x5f, 0xcd, 0x26, 0x95, 0xd9, 0x33,
    0x4c, 0xe5, 0xff, 0xd8, 0x4d, 0x05, 0x20, 0x5e, 0xa2, 0x4e, 0x79, 0xad, 0x23, 0x5c, 0xde, 0x0d,
    0x6b, 0xbe, 0x94, 0x8a, 0xbf, 0x49, 0x57, 0x9b, 0x91, 0x8f, 0xd0, 0xce, 0x60, 0x9e, 0x4e, 0x10,
    0xf0, 0x29, 0xb7, 0x8f, 0xad, 0x79, 0x7e, 0x76, 0x1c, 0xc7, 0xb3, 0xa2, 0x89, 0x6a, 0x1b, 0x82,
    0xb1, 0xfe, 0x2c, 0x52, 0xe5, 0x9f, 0x1a, 0x08, 0x37, 0xb7, 0x53, 0x25, 0x71, 0x81, 0xb6, 0xfd,
    0x1d, 0x2c, 0x47, 0x8e, 0x4f, 0x9c, 0x41, 0xe9, 0xc8, 0x36, 0x5c, 0xfe, 0xac, 0x1b, 0x19, 0xad,
    0x23, 0x84, 0xeb, 0xd5, 0xf2, 0x7c, 0x29, 0x8b, 0x26, 0x24, 0xfa, 0xac, 0x7d, 0x58, 0xf5, 0x4d,
    0x57, 0x11, 0x9e, 0x3a, 0x68, 0xc2, 0xc8, 0x0b, 0x43, 0x23, 0xfa, 0xf6, 0x72, 0xa4, 0xc6, 0x5c,
    0x95, 0x02, 0x4c, 0xa6, 0x34, 0xd1, 0xf4, 0xd8, 0x1d, 0x55, 0x4e, 0x0a, 0x49, 0x3c, 0x90, 0xcd,
    0x24, 0xa4, 0x02, 0xa3, 0xb9, 0xb8, 0x02, 0xf9, 0xa4, 0xef, 0xfe, 0xd5, 0x08, 0xd4, 0x4e, 0x3a,
    0x44, 0x4b, 0xbb, 0x0b, 0xfa, 0xb0, 0x0d, 0x8e, 0x09, 0xdd, 0x84, 0xc8, 0x95, 0xf4, 0xd4, 0xa5,
    0x2f, 0x96, 0x02, 0xf6, 0xa4, 0xc8, 0x94, 0x2b, 0xbd, 0x2e, 0x29, 0xd8, 0x60, 0xbe, 0x01, 0x86,
    0x4a,
];
const GLOBAL_LCR: &[u8] = &[10, 0xc0, 31, 0x20, 0, 0, 0, 0x40, 0, 0, 0x40];

const RECORDS: &[&[u8]] = &[
    AVM_DEFAULT,
    UNIFORM,
    GROUPS,
    BASIC,
    BASIC_UNBOUND,
    SINGLE,
    MULTISTREAM,
    ALPHA_DISABLED,
    ALPHA,
];

fn path(name: &str) -> String {
    format!("open_bitstream_unit.atlas_segment_info_obu.{name}")
}

fn check_partition(tree: &SyntaxTree, bytes: usize) {
    assert!(tree.diagnostics.is_empty() && !tree.output_budget_exhausted);
    assert_eq!(tree.coverage().opaque_ranges, 0);
    let root = tree.root().unwrap();
    assert_eq!(root.span.start, BitPos::from_byte(0));
    assert_eq!(root.span.end, BitPos::from_byte(bytes));
    let mut next = vec![None; tree.nodes.len()];
    for node in &tree.nodes {
        assert_eq!(node.status, NodeStatus::Ok, "{}", node.name());
        if let Some(parent) = node.parent {
            let span = tree.nodes[parent.index()].span;
            assert!(node.span.start >= span.start && node.span.end <= span.end);
            let pos = next[parent.index()].get_or_insert(span.start);
            assert_eq!(node.span.start, *pos, "{}", node.name());
            *pos = node.span.end;
        }
    }
    for (node, end) in tree.nodes.iter().zip(next) {
        if let Some(end) = end {
            assert_eq!(end, node.span.end, "{}", node.name());
        }
    }
}

fn field(tree: &SyntaxTree, name: &str, first: usize, end: usize, value: SyntaxValue) {
    let node = tree
        .find_by_path(&path(name))
        .unwrap_or_else(|| panic!("missing {name}"));
    assert_eq!(node.value, value, "{name}");
    assert_eq!(node.span.start, BitPos::from_total_bits(0, first), "{name}");
    assert_eq!(node.span.end, BitPos::from_total_bits(0, end), "{name}");
    for i in first..end {
        assert_eq!(
            tree.node_at_bit(BitPos::from_total_bits(0, i)),
            BitHit::Node(node.id),
            "{name}"
        );
    }
}

#[test]
fn avm_layouts_round_trip_without_consuming_the_next_obu() {
    for &raw in RECORDS {
        let bytes = Bytes::from([raw, SINGLE].concat());
        let (ordinary, rest) = Av2Obu::decode_prefix(bytes.clone()).unwrap();
        let (traced, tail) = Av2Obu::inspect_prefix(bytes.clone());
        assert_eq!(rest, tail);
        assert_eq!(rest.as_ref(), SINGLE);
        assert_eq!(traced.parsed.unwrap(), ordinary);
        assert_eq!(ordinary.header().obu_type, Av2ObuType::AtlasSegment);
        assert_eq!(
            ordinary.payload().as_ptr(),
            bytes[1 + ordinary.header().encoded_len()..].as_ptr()
        );
        assert_eq!(ordinary.encode_to_vec().unwrap(), raw);
        assert_eq!(
            Av2Obu::try_new(ordinary.header(), ordinary.payload().clone()).unwrap(),
            ordinary
        );
        assert!(Av2Obu::decode_exact(bytes.clone()).is_err());
        assert!(Av2Obu::inspect_bytes(bytes).parsed.is_err());
        check_partition(&traced.tree, raw.len());
        let atlas = ordinary.atlas_segment().unwrap();
        assert_eq!(
            ordinary.retained_heap_bytes(),
            ordinary.payload().len() + atlas.retained_heap_bytes()
        );
        assert_eq!(
            atlas.atlas_segment_id,
            if raw == AVM_DEFAULT { 0 } else { 5 }
        );
        for cut in 0..=raw.len() {
            let mut chunks = VecDeque::with_capacity(raw.len());
            chunks.resize(raw.len() - cut, 0);
            chunks.extend(&raw[..cut]);
            chunks.drain(..raw.len() - cut);
            chunks.extend(&raw[cut..]);
            assert_eq!(Av2Obu::decode_exact(chunks).unwrap(), ordinary);
        }
    }
}

#[test]
fn every_single_bit_change_to_an_avm_payload_preserves_the_wire_boundary() {
    for &raw in RECORDS {
        let obu = Av2Obu::decode_exact(raw).unwrap();
        let start = obu.length_field_len() + obu.header().encoded_len();
        for bit in start * 8..raw.len() * 8 {
            let mut changed = raw.to_vec();
            changed[bit / 8] ^= 0x80 >> (bit % 8);
            let input = Bytes::from([changed.as_slice(), SINGLE].concat());
            let mut reader = ByteReader::new(input.clone());
            let plain = Av2Obu::decode(&mut reader);
            let (traced, tail) = Av2Obu::inspect_prefix(input);
            assert_eq!(tail, reader.into_inner());
            assert_eq!(tail.as_ref(), SINGLE);
            match (plain, traced.parsed) {
                (Ok(a), Ok(b)) => {
                    assert_eq!(a, b);
                    assert_eq!(a.encode_to_vec().unwrap(), changed);
                    check_partition(&traced.tree, raw.len());
                }
                (Err(a), Err(b)) => {
                    assert_eq!(a.to_string(), b.to_string());
                    assert!(!traced.tree.diagnostics.is_empty());
                }
                _ => panic!(
                    "inconsistent decoding of {:?} with bit {bit} flipped",
                    obu.atlas_segment().unwrap().mode()
                ),
            }
        }
    }
}

#[test]
fn enhanced_grid_groups_and_labels_have_exact_wire_coordinates() {
    let report = Av2Obu::inspect_slice(GROUPS);
    let record = report.parsed.unwrap();
    assert_eq!(record.header().xlayer_id(), 3);
    let atlas = record.atlas_segment().unwrap();
    assert_eq!(atlas.mode(), Mode::Enhanced);
    assert_eq!(atlas.dimensions(), (1920, 1080));
    assert_eq!(atlas.segment_count(), 3);
    assert_eq!(atlas.segment_ids.as_deref(), Some(&[8, 254, 3][..]));
    assert_eq!(atlas.segment_index(254), Some(1));
    assert_eq!(atlas.segment_id(2), Some(3));
    assert_eq!(atlas.segment_id(3), None);
    assert_eq!(atlas.segment_index(1), None);
    let Layout::Enhanced(e) = &atlas.layout else {
        panic!()
    };
    assert_eq!(e.grid.shape(), (2, 2));
    let Av2AtlasGrid::Explicit(grid) = &e.grid else {
        panic!()
    };
    assert_eq!(grid.ats_column_width_minus_1, [1279, 639]);
    assert_eq!(grid.ats_row_height_minus_1, [539, 539]);
    assert_eq!(e.segment_regions(0).unwrap().bottom_right(), (0, 1));
    assert_eq!(e.segment_regions(1).unwrap().bottom_right(), (1, 0));
    assert_eq!(e.segment_regions(2).unwrap().bottom_right(), (1, 1));
    assert_eq!(e.segment_regions(3), None);
    assert_eq!(
        atlas.retained_heap_bytes(),
        4 * size_of::<u32>() + 3 * size_of::<codec_av2::atlas::Av2AtlasRegionGroup>() + 3
    );
    let tree = report.tree;
    let region = "ats_enhanced_atlas_info.ats_region_info";
    let mapping = "ats_enhanced_atlas_info.ats_region_to_segment_mapping";
    field(&tree, "atlas_segment_id", 24, 27, UInt(5));
    field(&tree, "ats_atlas_segment_mode_idc", 27, 28, UInt(0));
    field(
        &tree,
        &format!("{region}.ats_num_region_columns_minus_1"),
        28,
        31,
        UInt(1),
    );
    field(
        &tree,
        &format!("{region}.ats_uniform_spacing_flag"),
        34,
        35,
        Bool(false),
    );
    field(
        &tree,
        &format!("{region}.column[1].ats_column_width_minus_1"),
        56,
        75,
        UInt(639),
    );
    field(
        &tree,
        &format!("{region}.row[1].ats_row_height_minus_1"),
        94,
        113,
        UInt(539),
    );
    field(
        &tree,
        &format!("{region}.num_regions_in_atlas"),
        113,
        113,
        UInt(4),
    );
    field(
        &tree,
        &format!("{mapping}.segment[0].ats_bottom_right_region_row_off"),
        120,
        123,
        UInt(1),
    );
    field(
        &tree,
        &format!("{mapping}.segment[2].ats_top_left_region_column"),
        129,
        132,
        UInt(1),
    );
    field(&tree, "atlas_width", 137, 137, UInt(1920));
    field(&tree, "num_segments", 137, 137, UInt(3));
    let name = "ats_label_segment_info.label[1].ats_atlas_segment_id";
    field(&tree, name, 146, 154, UInt(254));
    assert_eq!(
        &GROUPS[tree.find_by_path(&path(name)).unwrap().span.byte_range()],
        &[0x3f, 0x80]
    );
    field(&tree, "obu_extension_flag", 162, 163, Bool(false));
    field(&tree, "trailing_one_bit", 163, 164, Bool(true));
}

#[test]
fn uniform_and_single_use_minus_one_sizes_and_implicit_ids() {
    let obu = Av2Obu::decode_exact(UNIFORM).unwrap();
    let atlas = obu.atlas_segment().unwrap();
    assert_eq!(atlas.dimensions(), (3840, 1920));
    assert_eq!(atlas.segment_count(), 9);
    assert_eq!(atlas.retained_heap_bytes(), 0);
    let Layout::Enhanced(e) = &atlas.layout else {
        panic!()
    };
    assert!(e.groups.is_none());
    assert_eq!(e.grid.shape(), (3, 3));
    for index in 0..9 {
        assert_eq!(atlas.segment_id(index), Some(index as u8));
        assert_eq!(atlas.segment_index(index as u8), Some(index));
        assert_eq!(
            e.segment_regions(index).unwrap().bottom_right(),
            (index % 3, index / 3)
        );
    }
    assert_eq!(atlas.segment_index(9), None);
    assert_eq!(e.segment_regions(9), None);
    let record = Av2Obu::decode_exact(SINGLE).unwrap();
    let single = record.atlas_segment().unwrap();
    assert_eq!(single.mode(), Mode::Single);
    assert_eq!(single.dimensions(), (128, 96));
    assert_eq!(single.segment_count(), 1);
    assert_eq!(single.segment_id(0), Some(0));
    assert_eq!(single.segment_id(1), None);
    let Layout::Single(size) = &single.layout else {
        panic!()
    };
    assert_eq!(size.ats_nominal_width_minus_1, 127);
    assert_eq!(size.ats_nominal_height_minus_1, 95);
}

#[test]
fn basic_stream_ids_are_optional_and_rectangles_keep_their_uncropped_sizes() {
    for (raw, explicit) in [(BASIC, true), (BASIC_UNBOUND, false)] {
        let obu = Av2Obu::decode_exact(raw).unwrap();
        let atlas = obu.atlas_segment().unwrap();
        assert_eq!(atlas.mode(), Mode::Basic);
        assert_eq!(atlas.dimensions(), (128, 96));
        let Layout::Basic(layout) = &atlas.layout else {
            panic!()
        };
        assert_eq!(layout.segments.len(), 3);
        assert_eq!(
            atlas.retained_heap_bytes(),
            3 * size_of::<Av2BasicAtlasSegment>() + usize::from(explicit) * 3
        );
        for (i, segment) in layout.segments.iter().enumerate() {
            assert_eq!(segment.ats_input_stream_id, explicit.then_some(i as u8 + 2));
            assert_eq!(segment.ats_segment_top_left_pos_x, i as u32 * 48);
            assert_eq!(segment.ats_segment_top_left_pos_y, i as u32 * 6);
            assert_eq!(
                (segment.ats_segment_width, segment.ats_segment_height),
                (48, 72)
            );
        }
    }
}

#[test]
fn multistream_background_and_alpha_distinguish_absence_from_explicit_false() {
    for (raw, present) in [
        (MULTISTREAM, None),
        (ALPHA_DISABLED, Some(false)),
        (ALPHA, Some(true)),
    ] {
        let report = Av2Obu::inspect_slice(raw);
        let obu = report.parsed.unwrap();
        assert_eq!(obu.header().xlayer_id(), GLOBAL_XLAYER_ID);
        let atlas = obu.atlas_segment().unwrap();
        assert_eq!(
            atlas.mode(),
            if present.is_some() {
                Mode::MultistreamAlpha
            } else {
                Mode::Multistream
            }
        );
        let Layout::Multistream(ms) = &atlas.layout else {
            panic!()
        };
        assert_eq!(ms.ats_msi_alpha_segments_present_flag, present);
        assert_eq!(atlas.dimensions(), (128, 96));
        assert_eq!(atlas.segment_count(), 3);
        assert_eq!(ms.segments[2].ats_msi_input_stream_id, 4);
        assert_eq!(ms.segments[2].ats_msi_segment_top_left_pos_x, 96);
        assert_eq!(ms.segments[2].ats_msi_segment_width, 48);
        assert_eq!(ms.segments[2].ats_msi_alpha_segment_flag, None);
        assert!(!ms.segments[2].is_alpha());
        assert_eq!(
            atlas.retained_heap_bytes(),
            3 * size_of::<Av2MultistreamAtlasSegment>() + if raw == ALPHA { 3 } else { 0 }
        );
        let tree = report.tree;
        if raw != ALPHA {
            assert_eq!(ms.background, None);
            assert_eq!(
                ms.effective_background(),
                Av2AtlasBackground {
                    ats_msi_background_red_value: 16,
                    ats_msi_background_green_value: 16,
                    ats_msi_background_blue_value: 16,
                }
            );
            assert!(
                ms.segments
                    .iter()
                    .all(|s| s.ats_msi_alpha_segment_flag.is_none())
            );
            assert!(
                !tree
                    .nodes
                    .iter()
                    .any(|n| n.name() == "ats_msi_alpha_segment_flag")
            );
            continue;
        }
        let bg = ms.background.unwrap();
        assert_eq!(bg, ms.effective_background());
        assert_eq!(
            (
                bg.ats_msi_background_red_value,
                bg.ats_msi_background_green_value,
                bg.ats_msi_background_blue_value
            ),
            (16, 33, 235)
        );
        assert!(ms.segments[0].is_alpha());
        assert_eq!(ms.segments[1].ats_msi_alpha_segment_flag, Some(false));
        let scope = "ats_multistream_with_alpha_info";
        let mode = tree
            .find_by_path(&path("ats_atlas_segment_mode_idc"))
            .unwrap();
        assert_eq!(mode.value_info().unwrap().label, "MULTISTREAM_ALPHA_ATLAS");
        field(&tree, "ats_atlas_segment_mode_idc", 27, 32, UInt(4));
        field(
            &tree,
            &format!("{scope}.ats_msi_alpha_segments_present_flag"),
            63,
            64,
            Bool(true),
        );
        field(
            &tree,
            &format!("{scope}.background.ats_msi_background_green_value"),
            73,
            81,
            UInt(33),
        );
        field(
            &tree,
            &format!("{scope}.segment[0].ats_msi_alpha_segment_flag"),
            120,
            121,
            Bool(true),
        );
        field(
            &tree,
            &format!("{scope}.segment[1].ats_msi_alpha_segment_flag"),
            166,
            167,
            Bool(false),
        );
        assert!(
            tree.find_by_path(&path(&format!(
                "{scope}.segment[2].ats_msi_alpha_segment_flag"
            )))
            .is_none()
        );
        field(
            &tree,
            "ats_label_segment_info.ats_signaled_atlas_segment_ids_flag",
            216,
            217,
            Bool(true),
        );
        field(
            &tree,
            "ats_label_segment_info.label[2].ats_atlas_segment_id",
            233,
            241,
            UInt(3),
        );
    }
}

// Alter wire bits at independent offsets. Later fields need not be shifted
// because the decoder must reject the indicated field before consulting them.
fn replace(raw: &[u8], start: usize, width: usize, value: u64) -> Vec<u8> {
    let mut result = raw.to_vec();
    for i in 0..width {
        let pos = start + i;
        let bit = 1 << (7 - pos % 8);
        if value & (1 << (width - i - 1)) != 0 {
            result[pos / 8] |= bit;
        } else {
            result[pos / 8] &= !bit;
        }
    }
    result
}

fn reject(raw: &[u8], name: &str, first: usize, end: usize) {
    let input = Bytes::from([raw, AVM_DEFAULT].concat());
    let mut reader = ByteReader::new(input.clone());
    let error = Av2Obu::decode(&mut reader).unwrap_err();
    let (report, tail) = Av2Obu::inspect_prefix(input);
    assert_eq!(reader.into_inner(), tail);
    assert_eq!(tail.as_ref(), AVM_DEFAULT);
    assert_eq!(error.to_string(), report.parsed.unwrap_err().to_string());
    assert!(
        matches!(error, Av2CodecError::InvalidField { .. }),
        "{error:?}"
    );
    let field = report
        .tree
        .nodes
        .iter()
        .find(|n| n.name() == name && n.status == NodeStatus::Invalid)
        .unwrap_or_else(|| panic!("expected {name}, got {error:?}"));
    assert_eq!(
        field.span.start,
        BitPos::from_total_bits(0, first),
        "{name}"
    );
    assert_eq!(field.span.end, BitPos::from_total_bits(0, end), "{name}");
    assert!(
        report
            .tree
            .diagnostics
            .iter()
            .any(|d| d.node_id == field.id && d.span == field.span)
    );
}

#[test]
fn forbidden_modes_counts_and_invalid_group_endpoints_mark_the_original_uvlc() {
    for (raw, start, width, value, name) in [
        (UNIFORM, 19, 5, 6, "ats_atlas_segment_mode_idc"), // uvlc(5)
        (UNIFORM, 20, 13, 65, "ats_num_region_columns_minus_1"),
        (UNIFORM, 23, 13, 65, "ats_num_region_rows_minus_1"),
        (GROUPS, 114, 17, 257, "ats_num_atlas_segments_minus_1"),
        (BASIC, 51, 17, 257, "ats_num_atlas_segments_minus_1"),
        (ALPHA, 60, 17, 257, "ats_msi_num_atlas_segments_minus_1"),
        (GROUPS, 123, 3, 3, "ats_top_left_region_column"),
        (GROUPS, 132, 3, 3, "ats_top_left_region_row"),
        (GROUPS, 127, 3, 2, "ats_bottom_right_region_column_off"),
        (GROUPS, 136, 3, 2, "ats_bottom_right_region_row_off"),
        (SINGLE, 22, 33, 1, "ats_nominal_width_minus_1"), // 32 leading zeros
        (ALPHA, 192, 33, 1, "ats_msi_segment_width"),
        (BASIC, 85, 5, 2, "ats_input_stream_id"),
        (BASIC, 54, 5, 31, "ats_input_stream_id"),
        (ALPHA, 121, 5, 2, "ats_msi_input_stream_id"),
        (ALPHA, 89, 5, 31, "ats_msi_input_stream_id"),
        (SINGLE, 51, 1, 1, "obu_extension_flag"),
        (SINGLE, 52, 1, 0, "trailing_one_bit"),
        (SINGLE, 55, 1, 1, "trailing_zero_bit"),
    ] {
        reject(
            &replace(raw, start, width, value),
            name,
            start,
            start + width,
        );
    }
    for raw in [MULTISTREAM, ALPHA] {
        let mut local = raw.to_vec();
        local[2] = 3;
        reject(&local, "ats_atlas_segment_mode_idc", 27, 32);
        let header = Av2ObuHeader::new(Av2ObuType::AtlasSegment);
        assert!(Av2Obu::try_new(header, Bytes::copy_from_slice(&raw[3..])).is_err());
    }
}

#[test]
fn repeated_segment_labels_follow_the_last_assignment_in_section_5_9_1() {
    let raw = replace(GROUPS, 154, 8, 8);
    let record = Av2Obu::decode_exact(raw.as_slice()).unwrap();
    assert_eq!(record.encode_to_vec().unwrap(), raw);
    let atlas = record.atlas_segment().unwrap();
    assert_eq!(atlas.segment_id(0), Some(8));
    assert_eq!(atlas.segment_id(2), Some(8));
    assert_eq!(atlas.segment_index(8), Some(2));
    assert_eq!(atlas.segment_index(3), None);
}

fn local_record(mut bits: MsbBitWriter) -> Bytes {
    bits.write_bit(false); // obu_extension_flag
    bits.write_bit(true); // trailing_one_bit
    let mut bytes = BytesMut::new();
    let mut out = ByteWriter::new(&mut bytes);
    let payload = bits.into_vec();
    out.write_uleb128(payload.len() as u64 + 1);
    out.write_u8(0x44);
    out.write_slice(&payload);
    bytes.freeze()
}

fn max_grid(rows: u32) -> MsbBitWriter {
    let mut b = MsbBitWriter::new();
    b.write_bits(3, 7).unwrap();
    b.write_uvlc(0).unwrap(); // enhanced
    b.write_uvlc(63).unwrap();
    b.write_uvlc(rows - 1).unwrap();
    b.write_bit(true);
    b.write_uvlc(u32::MAX - 1).unwrap();
    b.write_uvlc(u32::MAX - 1).unwrap();
    b
}

#[test]
fn full_grid_capacity_and_wide_canvas_arithmetic_are_independent_of_segment_limits() {
    let mut b = max_grid(4);
    b.write_bit(true); // one region per segment
    b.write_bit(true); // explicit segment labels
    for label in (0..=255).rev() {
        b.write_bits(8, label).unwrap();
    }
    let bytes = local_record(b);
    let record = Av2Obu::decode_exact(bytes.clone()).unwrap();
    assert_eq!(record.encode_to_bytes().unwrap(), bytes);
    let report = Av2Obu::inspect_bytes(bytes.clone());
    assert_eq!(report.parsed.unwrap(), record);
    check_partition(&report.tree, bytes.len());
    let atlas = record.atlas_segment().unwrap();
    assert_eq!(atlas.segment_count(), 256);
    assert_eq!(atlas.segment_id(255), Some(0));
    assert_eq!(atlas.segment_index(255), Some(0));
    assert_eq!(atlas.segment_id(256), None);
    assert_eq!(atlas.retained_heap_bytes(), 256);
    let width = u64::from(u32::MAX);
    assert_eq!(atlas.dimensions(), (64 * width, 4 * width));

    let mut b = max_grid(64);
    let flag = 16 + b.bits_written();
    b.write_bit(true);
    b.write_bit(false);
    reject(
        &local_record(b),
        "ats_single_region_per_atlas_segment_flag",
        flag,
        flag + 1,
    );

    let mut b = max_grid(64);
    b.write_bit(false); // one explicit group spans the entire grid
    for v in [0, 0, 0, 63, 63] {
        b.write_uvlc(v).unwrap();
    }
    b.write_bit(false);
    let large = local_record(b);
    let record = Av2Obu::decode_exact(large.clone()).unwrap();
    assert_eq!(record, Av2Obu::inspect_bytes(large).parsed.unwrap());
    let atlas = record.atlas_segment().unwrap();
    assert_eq!(atlas.dimensions(), (64 * width, 64 * width));
    assert_eq!(atlas.segment_count(), 1);
    let Layout::Enhanced(e) = &atlas.layout else {
        panic!()
    };
    assert_eq!(e.grid.region_count(), 4096);
    assert_eq!(e.segment_regions(0).unwrap().bottom_right(), (63, 63));
}

#[test]
fn basic_allows_256_implicit_labels_and_accounts_for_every_rectangle() {
    let mut b = MsbBitWriter::new();
    b.write_bits(3, 0).unwrap();
    b.write_uvlc(1).unwrap(); // basic
    b.write_bit(false); // no stream IDs
    for v in [256, 1, 255] {
        // canvas width, height and segment count minus one
        b.write_uvlc(v).unwrap();
    }
    for x in 0..256 {
        for v in [x, 0, 1, 1] {
            b.write_uvlc(v).unwrap();
        }
    }
    b.write_bit(false); // implicit labels
    let bytes = local_record(b);
    let record = Av2Obu::decode_exact(bytes.clone()).unwrap();
    let report = Av2Obu::inspect_bytes(bytes.clone());
    assert_eq!(report.parsed.unwrap(), record);
    check_partition(&report.tree, bytes.len());
    assert_eq!(record.encode_to_bytes().unwrap(), bytes);
    let atlas = record.atlas_segment().unwrap();
    assert_eq!(atlas.dimensions(), (256, 1));
    assert_eq!(atlas.segment_count(), 256);
    assert_eq!(atlas.segment_id(255), Some(255));
    assert_eq!(atlas.segment_index(255), Some(255));
    assert_eq!(atlas.segment_id(256), None);
    assert_eq!(
        atlas.retained_heap_bytes(),
        256 * size_of::<Av2BasicAtlasSegment>()
    );
    let Layout::Basic(basic) = &atlas.layout else {
        panic!()
    };
    assert_eq!(basic.segments[255].ats_segment_top_left_pos_x, 255);
    assert!(!format!("{record:?}").contains("ats_segment_top_left_pos_x"));

    // The syntax expands far beyond the short wire form. A container
    // must be able to apply the same ceiling before cloning the records.
    let max = Av2ObuStream::MAX_LAYER_HEAP_BYTES;
    let limit = max / atlas.retained_heap_bytes();
    assert!(limit < Av2TemporalAssembler::MAX_UNIT_OBUS);
    assert!((limit + 1) * bytes.len() < Av2TemporalAssembler::MAX_UNIT_BYTES);
    let mut budget = Av2ObuBudget::default();
    for _ in 0..limit {
        budget.charge(&record).unwrap();
    }
    for _ in 0..2 {
        assert!(matches!(
            budget.charge(&record),
            Err(Av2CodecError::LayerStorageLimit { max: bytes }) if bytes == max
        ));
    }
    Av2TemporalAssembler::validate_unit_size(std::iter::repeat_n(&record, limit)).unwrap();
    assert!(matches!(
        Av2TemporalAssembler::validate_unit_size(std::iter::repeat_n(&record, limit + 1)),
        Err(Av2CodecError::Assembly {
            offset,
            problem: Av2AssemblyError::UnitLimit
        }) if offset == limit * bytes.len()
    ));
}

#[test]
fn every_shorter_envelope_and_payload_stops_before_the_next_record() {
    for &raw in RECORDS {
        for cut in 0..raw.len() {
            let truncated = &raw[..cut];
            let report = Av2Obu::inspect_slice(truncated);
            let err = Av2Obu::decode_exact(truncated).unwrap_err();
            assert_eq!(err.to_string(), report.parsed.unwrap_err().to_string());
            assert!(matches!(
                err,
                Av2CodecError::Wire(WireCodecError::UnexpectedEof { .. })
            ));
            assert!(
                report
                    .tree
                    .nodes
                    .iter()
                    .any(|node| node.status == NodeStatus::Truncated)
            );
            if cut < 2 {
                continue;
            }
            let mut short = truncated.to_vec();
            short[0] = (cut - 1) as u8;
            let input = Bytes::from([short.as_slice(), SINGLE].concat());
            let mut reader = ByteReader::new(input.clone());
            let plain = Av2Obu::decode(&mut reader).unwrap_err();
            let (trace, tail) = Av2Obu::inspect_prefix(input);
            assert_eq!(reader.into_inner(), tail);
            assert_eq!(tail.as_ref(), SINGLE);
            assert_eq!(plain.to_string(), trace.parsed.unwrap_err().to_string());
            assert!(
                trace
                    .tree
                    .nodes
                    .iter()
                    .any(|node| node.status == NodeStatus::Truncated)
            );
            assert!(
                trace
                    .tree
                    .diagnostics
                    .iter()
                    .all(|d| d.span.end <= BitPos::from_byte(cut))
            );
        }
    }
    // Cut the final eight-bit label after seven physical bits, preserving
    // both earlier labels and their positions in the declared OBU.
    let mut short = ALPHA[..30].to_vec();
    short[0] = 29;
    let tree = Av2Obu::inspect_slice(&short).tree;
    field(
        &tree,
        "ats_label_segment_info.label[1].ats_atlas_segment_id",
        225,
        233,
        UInt(254),
    );
    let label = tree
        .find_by_path(&path(
            "ats_label_segment_info.label[2].ats_atlas_segment_id",
        ))
        .unwrap();
    assert_eq!(label.status, NodeStatus::Truncated);
    assert_eq!(label.span.start, BitPos::from_total_bits(0, 233));
    assert_eq!(label.span.end, BitPos::from_byte(30));
    assert!(
        tree.diagnostics
            .iter()
            .any(|d| d.node_id == label.id && d.span == label.span)
    );
}

const STREAM_START: usize = 1000;
const EXTERNAL_START: usize = 4096;

fn assemble_avm(stream: Av2ObuStream, external: &[Av2Obu]) -> Av2CodecResult<Av2TemporalUnit> {
    let mut assembler = Av2TemporalAssembler::default();
    assembler.install_external_parameters(EXTERNAL_START, external)?;
    let mut offset = STREAM_START;
    for obu in stream.obus {
        let len = obu.encoded_len();
        assert!(assembler.push(offset, obu)?.is_none());
        offset += len;
    }
    Ok(assembler.finish()?.unwrap())
}

#[test]
fn avm_key_frame_preserves_atlas_and_parameter_origins_with_in_band_or_external_lcr() {
    let original = Av2ObuStream::decode_exact(AVM_FIRST_TU).unwrap();
    assert!(matches!(
        assemble_avm(original, &[]),
        Err(Av2CodecError::Assembly {
            offset,
            problem: Av2AssemblyError::UnresolvedLayerConfig(1)
        }) if offset == STREAM_START + 2
    ));

    let global = Av2Obu::decode_exact(GLOBAL_LCR).unwrap();
    let in_band = [&AVM_FIRST_TU[..2], GLOBAL_LCR, &AVM_FIRST_TU[2..]].concat();
    for (bytes, external, index, start) in [
        (AVM_FIRST_TU, std::slice::from_ref(&global), 2, 8),
        (in_band.as_slice(), &[][..], 3, 19),
    ] {
        let report = Av2ObuStream::inspect_slice(bytes);
        let stream = Av2ObuStream::decode_exact(bytes).unwrap();
        assert_eq!(report.parsed.unwrap(), stream);
        assert_eq!(stream.encode_to_vec().unwrap(), bytes);
        let name = format!("obu[{index}].{}", path("atlas_segment_id"));
        let id = report.tree.find_by_path(&name).unwrap();
        assert_eq!(id.value, UInt(0));
        assert_eq!(id.span.start, BitPos::from_byte(start + 2));
        assert_eq!(id.span.end, BitPos::from_total_bits(0, (start + 2) * 8 + 3));
        assert_eq!(report.tree.node_at_bit(id.span.start), BitHit::Node(id.id));

        let unit = assemble_avm(stream, external).unwrap();
        assert_eq!(unit.display_size(), Some((128, 96)));
        assert_eq!(unit.frames().len(), 1);
        assert_eq!(unit.encoded_len(), bytes.len());
        let record = &unit.obus()[index];
        let at = STREAM_START + start;
        assert_eq!(record.range(), at..at + AVM_DEFAULT.len());
        assert_eq!(record.obu.encode_to_vec().unwrap(), AVM_DEFAULT);
        let atlas = record.obu.atlas_segment().unwrap();
        assert_eq!(atlas.mode(), Mode::Enhanced);
        assert_eq!(atlas.dimensions(), (1, 1));
        assert_eq!(atlas.segment_id(0), Some(0));
        let frame = &unit.frames()[0];
        assert_eq!(frame.obu_range(), index + 2..index + 3);
        assert_eq!(frame.config().sequence_offset(), at + AVM_DEFAULT.len());
        assert_eq!(unit.obus()[index + 2].offset, at + 30);
        let selected = frame.layer_selection().unwrap();
        assert_eq!(selected.local().unwrap().offset(), at - 6);
        let source = selected.global().unwrap();
        assert_eq!(source.is_external(), !external.is_empty());
        assert_eq!(
            source.offset(),
            if external.is_empty() {
                STREAM_START + 2
            } else {
                EXTERNAL_START
            }
        );
        assert_eq!(source.obu().encode_to_vec().unwrap(), GLOBAL_LCR);
        // No local atlas was selected merely because an Atlas OBU occurred.
        assert!(selected.local_atlas().is_none());
    }
}

#[test]
fn avm_frame_keeps_the_external_atlas_selected_before_an_in_band_retransmission() {
    let mut bytes = AVM_FIRST_TU.to_vec();
    bytes[4] |= 1; // lcr_local_atlas_id_present_flag, followed by atlas ID 0.
    let global = Av2Obu::decode_exact(GLOBAL_LCR).unwrap();
    let atlas = Av2Obu::decode_exact(AVM_DEFAULT).unwrap();
    let stream = Av2ObuStream::decode_exact(bytes.as_slice()).unwrap();
    assert!(matches!(
        assemble_avm(stream.clone(), std::slice::from_ref(&global)),
        Err(Av2CodecError::Assembly {
            offset,
            problem: Av2AssemblyError::UnresolvedAtlas(0)
        }) if offset == STREAM_START + 2
    ));
    let unit = assemble_avm(stream, &[global, atlas]).unwrap();
    let selected = unit.frames()[0].layer_selection().unwrap();
    let source = selected.local_atlas().unwrap();
    assert!(source.is_external());
    assert_eq!(source.offset(), EXTERNAL_START + GLOBAL_LCR.len());
    assert_eq!(source.obu(), &unit.obus()[2].obu);
    assert_eq!(unit.obus()[2].offset, STREAM_START + 8);
    assert_eq!(selected.local().unwrap().offset(), STREAM_START + 2);
    assert_eq!(unit.display_size(), Some((128, 96)));
}

#[test]
fn local_lcr_requires_the_atlas_in_the_right_layer_before_the_reference() {
    // §7.3.8.4. Local LCR 1 in extended layer zero refers to atlas 5.
    let lcr = Av2Obu::decode_exact(&[5u8, 0x40, 0x05, 0xa0, 0, 0x40][..]).unwrap();
    let atlas = Av2Obu::decode_exact(SINGLE).unwrap();
    let mut assembler = Av2TemporalAssembler::default();
    assembler
        .install_external_parameters(100, &[atlas.clone(), lcr.clone()])
        .unwrap();
    assert!(assembler.parameter_offsets().any(|offset| offset == 100));
    assert!(
        assembler
            .parameter_offsets()
            .any(|offset| offset == 100 + SINGLE.len())
    );

    // A later declaration, a different ID, another extended layer or a
    // global declaration cannot supply this local reference.
    for (first, second, offset) in [
        (lcr.clone(), atlas, 100),
        (
            Av2Obu::decode_exact(AVM_DEFAULT).unwrap(),
            lcr.clone(),
            100 + AVM_DEFAULT.len(),
        ),
        (
            Av2Obu::decode_exact(GROUPS).unwrap(),
            lcr.clone(),
            100 + GROUPS.len(),
        ),
        (
            Av2Obu::decode_exact(MULTISTREAM).unwrap(),
            lcr,
            100 + MULTISTREAM.len(),
        ),
    ] {
        assert!(matches!(
            assembler.install_external_parameters(100, &[first, second]),
            Err(Av2CodecError::Assembly {
                offset: failed_at,
                problem: Av2AssemblyError::UnresolvedAtlas(5),
            }) if failed_at == offset
        ));
        assert_eq!(assembler.parameter_offsets().count(), 0);
    }
}

#[test]
fn trace_budget_neither_truncates_the_stream_nor_hides_a_late_invalid_mode() {
    let data = Bytes::from(UNIFORM.repeat(5000));
    let ordinary = Av2ObuStream::decode_exact(data.clone()).unwrap();
    let report = Av2ObuStream::inspect_bytes(data.clone());
    assert!(report.tree.output_budget_exhausted);
    assert!(report.tree.nodes.len() <= SyntaxTree::MAX_NODES);
    assert_eq!(report.parsed.unwrap(), ordinary);
    assert_eq!(ordinary.obus.len(), 5000);
    drop(report.tree);
    let bad = Bytes::from([data.as_ref(), &[2, 0x44, 6]].concat());
    let plain = Av2ObuStream::decode_exact(bad.clone()).unwrap_err();
    let trace = Av2ObuStream::inspect_bytes(bad);
    assert!(trace.tree.output_budget_exhausted);
    for error in [plain, trace.parsed.unwrap_err()] {
        assert!(matches!(
            yams_diagnostics::typed_causes::<Av2CodecError>(&error).last(),
            Some(Av2CodecError::InvalidField {
                field: "ats_atlas_segment_mode_idc",
                value: 5,
            })
        ));
    }
}
