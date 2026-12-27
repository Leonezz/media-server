use super::*;
use crate::dovi::display::{
    Compression, Display, Metadata,
    extensions::{Block, cmv40::Primaries},
};

// Independently packed and checked by dolby_vision 3.5.0, including
// reference re-encoding and a second read in both envelopes.
const FULL: &[u8] = &[
    0x19, 0x08, 0x09, 0x08, 0x40, 0xe4, 0xd9, 0x41, 0xcc, 0xda, 0x80, 0x00, 0xff, 0x85, 0x00, 0x01,
    0x7f, 0xff, 0x00, 0x00, 0x03, 0x00, 0x02, 0xff, 0xff, 0x00, 0x2a, 0x00, 0x6c, 0x80, 0x00, 0x00,
    0x03, 0x00, 0xff, 0xff, 0xff, 0xff, 0x00, 0x00, 0x03, 0x00, 0x01, 0x25, 0x66, 0x00, 0x00, 0x35,
    0xea, 0x25, 0x66, 0xf9, 0xfc, 0xeb, 0x1c, 0x25, 0x66, 0x44, 0xca, 0x00, 0x00, 0xff, 0xff, 0x00,
    0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x00, 0x03, 0x00, 0x00, 0x64, 0xc0, 0x0f, 0x80, 0xe1, 0x51,
    0xc0, 0x30, 0x08, 0x03, 0xdd, 0xc2, 0x58, 0x00, 0xc0, 0x28, 0x21, 0x7d, 0xd7, 0xe0, 0x53, 0xb8,
    0x00, 0x80, 0x3f, 0xff, 0x82, 0x02, 0x03, 0xd9, 0x8a, 0x88, 0x05, 0x00, 0x08, 0x00, 0x81, 0x68,
    0x0b, 0x50, 0x12, 0x0c, 0x07, 0xd0, 0x00, 0x02, 0x08, 0xae, 0x01, 0xbc, 0x7f, 0xf0, 0x10, 0x20,
    0x30, 0x40, 0x50, 0x60, 0x8f, 0x40, 0x07, 0x20, 0x80,
];
const FULL_T35: &[u8] = &[
    0xb5, 0x00, 0x3b, 0x00, 0x00, 0x08, 0x00, 0x37, 0xcd, 0x08, 0x30, 0x40, 0x80, 0x90, 0x84, 0x0e,
    0x4d, 0x94, 0x1c, 0xcd, 0xa8, 0x00, 0x0f, 0xf8, 0x50, 0x00, 0x17, 0xff, 0xf0, 0x00, 0x00, 0x00,
    0x2f, 0xff, 0xf0, 0x02, 0xa0, 0x06, 0xc8, 0x00, 0x00, 0x00, 0x0f, 0xff, 0xff, 0xff, 0xf0, 0x00,
    0x00, 0x00, 0x12, 0x56, 0x60, 0x00, 0x03, 0x5e, 0xa2, 0x56, 0x6f, 0x9f, 0xce, 0xb1, 0xc2, 0x56,
    0x64, 0x4c, 0xa0, 0x00, 0x0f, 0xff, 0xf0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x06, 0x4c,
    0x00, 0xf8, 0x0e, 0x15, 0x1c, 0x03, 0x00, 0x80, 0x3d, 0xdc, 0x25, 0x80, 0x0c, 0x02, 0x82, 0x17,
    0xdd, 0x7e, 0x05, 0x3b, 0x80, 0x08, 0x03, 0xff, 0xf8, 0x20, 0x20, 0x3d, 0x98, 0xa8, 0x80, 0x50,
    0x00, 0x80, 0x08, 0x16, 0x80, 0xb5, 0x01, 0x20, 0xc0, 0x7d, 0x00, 0x00, 0x20, 0x8a, 0xe0, 0x1b,
    0xc7, 0xff, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x08, 0xf4, 0x00, 0x72, 0x08, 0x00, 0x20, 0x07,
];
const DYNAMIC: &[u8] = &[
    0x19, 0x08, 0x09, 0x08, 0x40, 0xe4, 0xd9, 0x45, 0xcc, 0xda, 0x60, 0x30, 0x08, 0x03, 0xdd, 0xc2,
    0x58, 0x00, 0xc0, 0x28, 0x21, 0x7d, 0xd7, 0xe0, 0x53, 0xb8, 0x00, 0x80, 0x3f, 0xff, 0x83, 0x80,
    0x30, 0x1c, 0x00, 0x40, 0x13, 0xed, 0x80, 0xd0, 0x8f, 0xf8, 0x14, 0x81, 0x57, 0xc3, 0x85, 0x28,
    0x66, 0x87, 0xb8, 0x29, 0x00, 0xa0, 0x47, 0xfc, 0x0a, 0x40, 0xab, 0xe1, 0xc2, 0x94, 0x33, 0x43,
    0xdc, 0x14, 0xbe, 0xdb, 0xeb, 0xf3, 0xfc, 0x04, 0xb4, 0x19, 0x42, 0xc0, 0x44, 0xc1, 0xc0, 0x1f,
    0xea, 0xaa, 0xab, 0xfe, 0x00, 0x02, 0x7e, 0x05, 0x39, 0x5e, 0x80,
];
const DYNAMIC_T35: &[u8] = &[
    0xb5, 0x00, 0x3b, 0x00, 0x00, 0x08, 0x00, 0x37, 0xcd, 0x08, 0x2b, 0x40, 0x80, 0x90, 0x84, 0x0e,
    0x4d, 0x94, 0x5c, 0xcd, 0xa6, 0x03, 0x00, 0x80, 0x3d, 0xdc, 0x25, 0x80, 0x0c, 0x02, 0x82, 0x17,
    0xdd, 0x7e, 0x05, 0x3b, 0x80, 0x08, 0x03, 0xff, 0xf8, 0x38, 0x03, 0x01, 0xc0, 0x04, 0x01, 0x3e,
    0xd8, 0x0d, 0x08, 0xff, 0x81, 0x48, 0x15, 0x7c, 0x38, 0x52, 0x86, 0x68, 0x7b, 0x82, 0x90, 0x0a,
    0x04, 0x7f, 0xc0, 0xa4, 0x0a, 0xbe, 0x1c, 0x29, 0x43, 0x34, 0x3d, 0xc1, 0x4b, 0xed, 0xbe, 0xbf,
    0x3f, 0xc0, 0x4b, 0x41, 0x94, 0x2c, 0x04, 0x4c, 0x1c, 0x01, 0xfe, 0xaa, 0xaa, 0xbf, 0xe0, 0x00,
    0x27, 0xe0, 0x53, 0x95, 0xe8, 0x00, 0x20, 0x07,
];
const CUSTOM: &[u8] = &[
    0x19, 0x08, 0x09, 0x08, 0x40, 0xe4, 0xd9, 0x45, 0xcc, 0xda, 0x40, 0x30, 0x08, 0x03, 0xdd, 0xc2,
    0x58, 0x00, 0x80, 0x30, 0x1c, 0x00, 0x40, 0x13, 0xed, 0x80, 0x68, 0x23, 0xfe, 0x05, 0x20, 0x55,
    0xf0, 0xe1, 0x4a, 0x19, 0xa1, 0xee, 0x0a, 0x5f, 0x6d, 0xf5, 0xf9, 0xfe, 0x02, 0x5a, 0x0e, 0x1e,
    0x81, 0xd5, 0xda, 0xc1, 0xc8, 0x24, 0x13, 0xfe, 0xae, 0x54, 0x52, 0x6e, 0x43, 0xea, 0xb1, 0xa8,
    0x27, 0xae, 0x10, 0xe6, 0x50, 0x12, 0x54, 0x6e, 0x16, 0x0a, 0xff, 0x82, 0x10, 0x3e, 0xff, 0x57,
    0x2a, 0x29, 0x37, 0x21, 0xf5, 0x58, 0xd4, 0x13, 0xd7, 0x08, 0x73, 0x28, 0x09, 0x2a, 0x37, 0x28,
    0x58, 0x08, 0x98, 0x38, 0x03, 0xfd, 0x55, 0x55, 0x7f, 0xc0, 0x00, 0x40, 0x22, 0x36, 0x60, 0x83,
    0x80,
];
const PRESET: &[u8] = &[
    0x19, 0x08, 0x09, 0x08, 0x40, 0xe4, 0xd9, 0x45, 0xcc, 0xda, 0x80, 0x30, 0x16, 0x11, 0xff, 0x02,
    0x90, 0x2a, 0xf8, 0x70, 0xa5, 0x0c, 0xd0, 0xf6, 0x38, 0x23, 0xfe, 0x05, 0x20, 0x55, 0xf0, 0xe1,
    0x4a, 0x19, 0xa1, 0xee, 0x0a, 0x5f, 0x6d, 0x04, 0x80, 0x98, 0x2b, 0xfc, 0xfa, 0x00, 0x04, 0x09,
    0xff, 0x00, 0x01, 0x00, 0xfd, 0x53, 0x33, 0xd5, 0x80,
];

fn parsed(processing: dovi::Processing) -> Box<Metadata> {
    let Some(Display::Parsed(metadata)) = processing.display else {
        panic!("expected display metadata")
    };
    metadata
}

#[test]
fn signal_values_survive_escapes_and_the_emdf_bit_offset() {
    let (processing, trees) = dovi_pair(FULL, FULL_T35);
    assert_eq!(
        processing.sequence.unwrap().dm_compression,
        Compression::Full
    );
    let dm = parsed(processing);
    let s = dm.signal.as_ref().unwrap();
    assert_eq!(
        s.ycc_to_rgb_coef.map(|v| v.value),
        [-32768, -123, 1, 32767, 0, 2, -1, 42, 108]
    );
    assert_eq!(
        s.ycc_to_rgb_offset.map(|v| v.value),
        [0x8000_0000, u32::MAX, 1]
    );
    assert_eq!(s.rgb_to_lms_coef[5].value, -5348);
    assert_eq!(
        (s.signal_bit_depth, s.source_min_pq, s.source_max_pq),
        (12, 7, 3079)
    );
    assert!(dm.cmv40_metadata.is_none());
    let [
        Block::Level1(light),
        Block::Level2(trim),
        Block::Level4(anchor),
        Block::Level5(_),
        Block::Level6(_),
        Block::Level255(_),
    ] = dm.cmv29_metadata.block.as_slice()
    else {
        panic!()
    };
    assert_eq!((light.min_pq, light.max_pq, light.avg_pq), (7, 3000, 1200));
    assert_eq!((trim.target_max_pq, trim.ms_weight), (2081, -1));
    assert_eq!((anchor.anchor_pq, anchor.anchor_power), (123, 789));
    for (tree, start) in trees
        .iter()
        .zip([BitPos::from_byte(10), BitPos::new(20, 4)])
    {
        let node = tree
            .find_by_path("signal.ycc_to_rgb_coef[0].value")
            .unwrap();
        assert_eq!(node.value, SyntaxValue::Int(-32768));
        assert_eq!(node.span.effective_bits, 16);
        assert_eq!(node.span.start, start);
        assert_eq!(tree.node_at_bit(start), BitHit::Node(node.id));
        assert_eq!(
            tree.find_by_path("cmv29_metadata.block[1].ms_weight")
                .unwrap()
                .value,
            SyntaxValue::Int(-1)
        );
        assert!(tree.find_by_path("cmv40_metadata").is_none());
    }
    let escaped = trees[0].find_by_path("signal.signal_eotf_param2").unwrap();
    assert!(escaped.span.has_emulation_prevention());
    assert_eq!(escaped.span.effective_bits, 32);
}

#[test]
fn compressed_updates_keep_block_lengths_and_do_not_invent_signal_values() {
    let (processing, trees) = dovi_pair(DYNAMIC, DYNAMIC_T35);
    assert_eq!(
        processing.sequence.unwrap().dm_compression,
        Compression::DynamicOnly
    );
    let dm = parsed(processing);
    assert_eq!(
        (
            dm.affected_dm_metadata_id.get(),
            dm.current_dm_metadata_id.get(),
            dm.scene_refresh_flag
        ),
        (2, 2, 1)
    );
    assert!(dm.signal.is_none());
    assert_eq!(dm.cmv29_metadata.block.len(), 2);
    let group = dm.cmv40_metadata.as_ref().unwrap();
    let [
        Block::Level3(_),
        Block::Level8(short),
        Block::Level8(long),
        Block::Level11(content),
        Block::Level253(stuff),
        Block::Level254(version),
    ] = group.block.as_slice()
    else {
        panic!()
    };
    let contrast = short.target_mid_contrast.as_ref().unwrap();
    assert_eq!(contrast.value, 2089);
    assert!(contrast.clip_trim.is_none());
    let clip = long
        .target_mid_contrast
        .as_ref()
        .unwrap()
        .clip_trim
        .as_ref()
        .unwrap();
    assert_eq!(clip.value, 2011);
    let vectors = clip.vectors.as_ref().unwrap();
    assert_eq!(
        vectors.saturation_vector_field.map(|v| v.value),
        [125, 126, 127, 128, 150, 131]
    );
    assert!(vectors.hue_vector_field.is_none());
    assert_eq!(
        (
            content.content_type,
            content.whitepoint,
            content.reference_mode_flag
        ),
        (1, 3, true)
    );
    assert_eq!(stuff.filler.len(), 2);
    assert_eq!((version.dm_mode, version.dm_version_index), (0, 2));
    for (tree, start) in trees.iter().zip([BitPos::new(54, 5), BitPos::new(65, 1)]) {
        assert!(tree.find_by_path("signal").is_none());
        assert_trim_fields(tree, 2);
        let node = tree
            .find_by_path("cmv40_metadata.block[2].target_display_index")
            .unwrap();
        assert_eq!(node.value, SyntaxValue::UInt(255));
        assert_eq!(node.span.start, start);
        assert_eq!(tree.node_at_bit(start), BitHit::Node(node.id));
        let length = tree
            .find_by_path("cmv40_metadata.block[2].ext_block_length")
            .unwrap();
        assert_eq!(length.value, SyntaxValue::UInt(19));
    }
}
fn assert_trim_fields(tree: &SyntaxTree, index: usize) {
    let path = format!("cmv40_metadata.block[{index}]");
    let block = tree.find_by_path(&path).unwrap();
    let node = |name: &str| {
        tree.find_by_path(&format!("{path}.{name}"))
            .unwrap_or_else(|| panic!("{path}.{name}"))
    };
    let contrast = node("target_mid_contrast");
    let clip = node("clip_trim");
    for (scalar, value) in [(contrast, 2089), (clip, 2011)] {
        assert_eq!(scalar.parent, Some(block.id));
        assert_eq!(scalar.span.effective_bits, 12);
        assert_eq!(scalar.value, SyntaxValue::UInt(value));
        assert_eq!(tree.node_at_bit(scalar.span.start), BitHit::Node(scalar.id));
    }
    assert_eq!(contrast.span.end, clip.span.start);
    let saturation = node("saturation_vector_field[0]");
    assert_eq!(saturation.parent, Some(block.id));
    assert_eq!(clip.span.end, saturation.span.start);
}

fn nal(bytes: &[u8]) -> (dovi::Processing, SyntaxTree) {
    let report = dovi::inspect_nalu(bytes);
    let rpu = dovi::decode_nalu(bytes).unwrap();
    assert_eq!(report.parsed.unwrap(), rpu);
    assert!(report.tree.coverage().root_ok && report.tree.diagnostics.is_empty());
    continuous(&report.tree);
    (processing(rpu), report.tree)
}

#[test]
fn alternative_trim_lengths_and_display_primaries_have_one_representation() {
    let (processing, tree) = nal(CUSTOM);
    assert_trim_fields(&tree, 1);
    let dm = parsed(processing);
    let group = dm.cmv40_metadata.unwrap();
    let [
        _,
        Block::Level8(hue),
        Block::Level9(source),
        Block::Level10(target),
        ..,
    ] = group.block.as_slice()
    else {
        panic!()
    };
    let clip = hue
        .target_mid_contrast
        .as_ref()
        .unwrap()
        .clip_trim
        .as_ref()
        .unwrap();
    let values = clip.vectors.as_ref().unwrap().hue_vector_field.unwrap();
    assert_eq!(values.map(|v| v.value), [135, 160, 117, 118, 176, 114]);
    let Primaries::Custom(rgb) = &source.source else {
        panic!()
    };
    assert_eq!((rgb.red_x, rgb.white_y), (22314, 10807));
    assert_eq!(source.source, target.target);
    let dm = parsed(nal(PRESET).0);
    let group = dm.cmv40_metadata.unwrap();
    let [
        Block::Level8(base),
        Block::Level8(clipped),
        Block::Level9(source),
        Block::Level10(target),
        _,
    ] = group.block.as_slice()
    else {
        panic!()
    };
    assert!(base.target_mid_contrast.is_none());
    let clip = clipped
        .target_mid_contrast
        .as_ref()
        .unwrap()
        .clip_trim
        .as_ref()
        .unwrap();
    assert!(clip.vectors.is_none());
    let (Primaries::Preset(a), Primaries::Preset(b)) = (&source.source, &target.target) else {
        panic!()
    };
    assert_eq!((a.get(), b.get()), (1, 2));
}

#[test]
fn unknown_blocks_do_not_hide_later_known_levels_or_the_checksum() {
    let bytes = &[
        0x19, 0x08, 0x09, 0x08, 0x40, 0xe4, 0xd9, 0x45, 0xcc, 0xda, 0x60, 0x22, 0xd8, 0x00, 0x00,
        0x09, 0x01, 0x01, 0xec, 0xc5, 0x58, 0x4b, 0x95, 0x4f, 0xf8, 0x00, 0x08, 0xd9, 0x29, 0xfa,
        0x01, 0x80,
    ];
    let (value, tree) = nal(bytes);
    let dm = parsed(value);
    let [Block::Unknown { level: a, bytes: 3 }, Block::Level4(anchor)] =
        dm.cmv29_metadata.block.as_slice()
    else {
        panic!()
    };
    let group = dm.cmv40_metadata.unwrap();
    let [
        Block::Unknown { level: b, bytes: 1 },
        Block::Level254(version),
    ] = group.block.as_slice()
    else {
        panic!()
    };
    assert_eq!(
        (a.get(), b.get(), anchor.anchor_pq, version.dm_version_index),
        (91, 92, 123, 2)
    );
    assert_eq!(tree.coverage().opaque_ranges, 2);
    for (group, start, len) in [
        ("cmv29_metadata", BitPos::new(12, 5), 24),
        ("cmv40_metadata", BitPos::new(22, 3), 8),
    ] {
        let node = tree
            .find_by_path(&format!("{group}.block[0].unknown_ext_block_data"))
            .unwrap();
        assert_eq!(node.span.start, start);
        assert_eq!(node.span.effective_bits, len);
        assert_eq!(tree.node_at_bit(start), BitHit::Node(node.id));
    }
    let mut broken = bytes.to_vec();
    broken[13] ^= 1;
    assert_invalid(&broken, "rpu_data_crc32");
}

#[test]
fn update_and_current_ids_are_independent_and_unresolved_payloads_are_delimited() {
    let dm = parsed(
        nal(&[
            0x19, 0x08, 0x09, 0x08, 0x40, 0xe4, 0xd9, 0x45, 0xcc, 0x10, 0x10, 0x90, 0x30, 0x08,
            0x03, 0xdd, 0xc2, 0x58, 0x00, 0x6f, 0x84, 0x4b, 0x9d, 0x80,
        ])
        .0,
    );
    assert_eq!(
        (
            dm.affected_dm_metadata_id.get(),
            dm.current_dm_metadata_id.get()
        ),
        (15, 7)
    );
    let (missing, tree) = nal(&[
        0x19, 0x08, 0x09, 0x08, 0x33, 0x36, 0x90, 0x30, 0x08, 0x03, 0xdd, 0xc2, 0x58, 0x00, 0x94,
        0x7a, 0xfb, 0x26, 0x80,
    ]);
    let Some(Display::MissingSequence { remaining_bits }) = missing.display else {
        panic!()
    };
    assert_eq!(
        remaining_bits,
        tree.find_by_path("missing_display_sequence")
            .unwrap()
            .span
            .effective_bits
    );
    assert!(tree.find_by_path("current_dm_metadata_id").is_none());
    let (unknown, tree) = nal(&[
        0x19, 0x08, 0x09, 0x08, 0x40, 0xe4, 0xd9, 0x51, 0xcc, 0xda, 0x40, 0x30, 0x08, 0x03, 0xdd,
        0xc2, 0x58, 0x00, 0xc8, 0x1e, 0x79, 0x36, 0x80,
    ]);
    let compression = unknown.sequence.unwrap().dm_compression;
    let Compression::Unknown(code) = compression else {
        panic!()
    };
    assert_eq!(code.get(), 4);
    assert_eq!(u8::from(compression), 4);
    let Some(Display::UnknownCompression { remaining_bits }) = unknown.display else {
        panic!()
    };
    assert_eq!(
        remaining_bits,
        tree.find_by_path("unsupported_display_compression")
            .unwrap()
            .span
            .effective_bits
    );
    assert!(tree.find_by_path("rpu_data_crc32").is_some());
}

fn assert_invalid(nal: &[u8], path: &str) {
    let report = dovi::inspect_nalu(nal);
    assert_eq!(
        std::mem::discriminant(&report.parsed.unwrap_err()),
        std::mem::discriminant(&dovi::decode_nalu(nal).unwrap_err()),
        "{path}"
    );
    let node = report
        .tree
        .find_by_path(path)
        .unwrap_or_else(|| panic!("{path} {}", report.tree));
    assert_eq!(node.status, NodeStatus::Invalid, "{path}");
    assert_eq!(report.tree.diagnostics.len(), 1, "{path}");
    assert_eq!(report.tree.diagnostics[0].span, node.span, "{path}");
    if path != "rpu_data_crc32" {
        assert!(report.tree.find_by_path("rpu_data_crc32").is_none());
    }
}

#[test]
fn invalid_updates_fail_at_the_first_offending_field() {
    assert_invalid(
        &[
            0x19, 0x08, 0x09, 0x08, 0x40, 0xe4, 0xd9, 0x45, 0xcc, 0xc2, 0x29, 0x00, 0x30, 0x08,
            0x03, 0xdd, 0xc2, 0x58, 0x00, 0x05, 0xee, 0x66, 0x37, 0x80,
        ],
        "current_dm_metadata_id",
    );
    assert_invalid(
        &[
            0x19, 0x08, 0x09, 0x08, 0x40, 0xe4, 0xd9, 0x45, 0xcc, 0x11, 0x69, 0x00, 0x30, 0x08,
            0x03, 0xdd, 0xc2, 0x58, 0x00, 0x0e, 0x55, 0xf3, 0x42, 0x80,
        ],
        "affected_dm_metadata_id",
    );
    assert_invalid(
        &[
            0x19, 0x08, 0x09, 0x08, 0x40, 0xe4, 0xd9, 0x45, 0x4c, 0xe0, 0x9e, 0xbf, 0x17, 0x80,
        ],
        "vdr_dm_metadata_present_flag",
    );
    assert_invalid(
        &[
            0x19, 0x08, 0x09, 0x08, 0x40, 0xe4, 0xd9, 0x45, 0xcc, 0xda, 0x40, 0x30, 0x1c, 0x00,
            0x40, 0x13, 0xed, 0x80, 0x42, 0x7e, 0xf9, 0xcd, 0x80,
        ],
        "block[0].ext_block_level",
    );
    assert_invalid(
        &[
            0x19, 0x08, 0x09, 0x08, 0x40, 0xe4, 0xd9, 0x45, 0xcc, 0xda, 0x60, 0x20, 0x20, 0x3d,
            0x98, 0xa9, 0x01, 0x01, 0xec, 0xc5, 0x40, 0x74, 0xda, 0xb6, 0x89, 0x80,
        ],
        "block[1].ext_block_level",
    );
    assert_invalid(
        &[
            0x19, 0x08, 0x09, 0x08, 0x40, 0xe4, 0xd9, 0x45, 0xcc, 0xda, 0x60, 0x28, 0x08, 0x03,
            0xdd, 0xc2, 0x58, 0x01, 0x01, 0x01, 0xec, 0xc5, 0x40, 0x2d, 0x75, 0x01, 0x88, 0x80,
        ],
        "block[0].ext_block_length",
    );
    assert_invalid(
        &[
            0x19, 0x08, 0x09, 0x08, 0x40, 0xe4, 0xd9, 0x45, 0xcc, 0xda, 0x1e, 0x20, 0x20, 0x3d,
            0x98, 0xa8, 0xcb, 0x6b, 0xe9, 0x00, 0x80,
        ],
        "num_ext_blocks",
    );
    assert_invalid(
        &[
            0x19, 0x08, 0x09, 0x08, 0x40, 0xe4, 0xd9, 0x45, 0xcc, 0xda, 0x40, 0x00, 0x00, 0x03,
            0x00, 0x80, 0x00, 0x01, 0x2d, 0xd5, 0x00, 0x51, 0x8c, 0xa1, 0x9e, 0x80,
        ],
        "ext_block_length",
    );
    assert_invalid(
        &[
            0x19, 0x08, 0x09, 0x08, 0x40, 0xe4, 0xd9, 0x45, 0xcc, 0xda, 0x40, 0x18, 0x05, 0x04,
            0x2f, 0xba, 0xfc, 0x0a, 0x77, 0x00, 0x10, 0x07, 0xff, 0xe0, 0x25, 0x79, 0x33, 0xd6,
            0x80,
        ],
        "ms_weight",
    );
    for (offset, mask, path) in [
        (61, 1, "signal_eotf"),
        (74, 0x40, "signal_bit_depth"),
        (80, 0x20, "dm_alignment_zero_bit"),
        (87, 0x40, "ext_dm_alignment_zero_bit"),
    ] {
        let mut bad = FULL.to_vec();
        bad[offset] ^= mask;
        assert_invalid(&bad, path);
    }
}

#[test]
fn the_last_block_cannot_take_bytes_from_the_checksum() {
    // A five-byte unknown block, with only 11 bits before a valid CRC.
    let short = &[
        0x19, 0x08, 0x09, 0x08, 0x40, 0xe4, 0xd9, 0x45, 0xcc, 0xda, 0x40, 0x32, 0xdd, 0x50, 0x3a,
        0xa5, 0x7a, 0xfc, 0x80,
    ];
    let report = dovi::inspect_nalu(short);
    assert!(report.parsed.is_err() && dovi::decode_nalu(short).is_err());
    assert!(report.tree.find_by_path("rpu_data_crc32").is_none());
    let node = report.tree.find_by_path("unknown_ext_block_data").unwrap();
    assert_eq!(node.status, NodeStatus::Truncated);
    assert_eq!(node.span.start, BitPos::new(12, 5));
    assert_eq!(node.span.end, BitPos::from_byte(14));
    assert_eq!(node.span, report.tree.diagnostics[0].span);
}

#[test]
fn truncating_either_envelope_never_changes_the_traced_result() {
    for bytes in [FULL, DYNAMIC, CUSTOM, PRESET] {
        for end in 0..bytes.len() {
            let short = &bytes[..end];
            let plain = dovi::decode_nalu(short).unwrap_err();
            let report = dovi::inspect_nalu(short);
            assert_eq!(
                std::mem::discriminant(&plain),
                std::mem::discriminant(&report.parsed.unwrap_err()),
                "{end}"
            );
            assert!(!report.tree.diagnostics.is_empty(), "{end}");
        }
    }
    for bytes in [FULL_T35, DYNAMIC_T35] {
        // A prefix can still denote a legal T.35 record before provider
        // dispatch. Once inside this EMDF payload the full size is known.
        for end in 12..bytes.len() {
            let short = &bytes[..end];
            assert!(registered(&mut MsbBitReader::new(short)).is_err(), "{end}");
            assert!(!inspect(short).diagnostics.is_empty(), "{end}");
        }
    }
}
