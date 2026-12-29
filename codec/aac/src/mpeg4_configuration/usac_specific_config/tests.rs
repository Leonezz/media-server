mod asc;

use super::*;
use wire_codec::{BitHit, BitPos, MsbBitReader, NodeStatus, SyntaxTree, SyntaxValue};

// Independent encoders on generated calibration signals. Removed the 19-bit
// MPEG-4 ASC prefix and zero-padded only the final octet of UsacConfig().
const EXHALE: &[u8] = &[
    0x19, 0x10, 0xe6, 0x02, 0xc2, 0x90, 0x01, 0x00, 0x04, 0xfb, 0x82, 0x34, 0xc5, 0xc0, 0x00,
];
const XAAC: &[u8] = &[
    0x1c, 0x11, 0x66, 0x02, 0x00, 0x40, 0xc0, 0x0a, 0xe4, 0x00, 0x00, 0x50, 0x00, 0x20, 0x00, 0xa0,
    0xe0, 0x46, 0x74, 0xb0,
];

fn pos(bit: usize) -> BitPos {
    BitPos::new((bit / 8) as u32, (bit % 8) as u8)
}

fn checked(bytes: &[u8]) -> (UsacConfig, SyntaxTree) {
    let report = UsacConfig::inspect_slice(bytes);
    let config = report.parsed.unwrap();
    assert_eq!(UsacConfig::decode_exact(bytes).unwrap(), config);
    assert_eq!(config.encode_to_bytes().unwrap().as_ref(), bytes);
    let tree = report.tree;
    coverage(&tree);
    (config, tree)
}

fn coverage(tree: &SyntaxTree) {
    assert!(!tree.is_partial());
    assert!(tree.diagnostics.is_empty());
    let mut ends = vec![None; tree.nodes.len()];
    for node in &tree.nodes {
        let Some(parent) = node.parent else { continue };
        let i = parent.0 as usize;
        let boundary = tree.nodes[i].span;
        assert_eq!(node.status, NodeStatus::Ok, "{}", tree.node_path(node.id));
        assert_eq!(
            node.span.start,
            ends[i].unwrap_or(boundary.start),
            "{}",
            tree.node_path(node.id)
        );
        assert!(node.span.end <= boundary.end);
        ends[i] = Some(node.span.end);
    }
    for (node, end) in tree.nodes.iter().zip(ends) {
        if let Some(end) = end {
            assert_eq!(node.span.end, end, "{}", tree.node_path(node.id));
        }
    }
}

fn field(tree: &SyntaxTree, path: &str, start: usize, end: usize, value: u64) {
    let n = tree
        .find_by_path(path)
        .unwrap_or_else(|| panic!("missing {path}"));
    assert_eq!((n.span.start, n.span.end), (pos(start), pos(end)), "{path}");
    assert_eq!(n.value, SyntaxValue::UInt(value), "{path}");
    assert_eq!(tree.node_at_bit(pos(end - 1)), BitHit::Node(n.id), "{path}");
}

#[test]
fn external_encoders_preserve_elements_and_disjoint_extension_types() {
    for bytes in [EXHALE, XAAC] {
        let (config, tree) = checked(bytes);
        assert_eq!(config.frequency().hz(), 48_000);
        assert_eq!(config.layout().index(), LayoutIndex::Stereo);
        assert_eq!((config.core_channels(), config.element_channels()), (2, 2));
        field(&tree, "usac_sampling_frequency_index", 0, 5, 3);
        let index = tree.find_by_path("usac_sampling_frequency_index").unwrap();
        assert_eq!(index.value_info().unwrap().label, "48000 Hz");
        field(&tree, "channel_configuration_index", 8, 13, 2);
        field(&tree, "element[0].usac_element_type", 17, 19, 3);
        field(&tree, "usac_ext_element_type", 19, 23, 3);
        assert!(matches!(
            config.elements()[0],
            Element::Extension(ExtensionElement {
                usac_ext_element_type: ExtensionType::AudioPreRoll,
                ..
            })
        ));
        let Element::Pair(pair) = &config.elements()[1] else {
            panic!("channel pair")
        };
        if bytes == EXHALE {
            assert!(pair.channel.usac_core_config.noise_filling);
            assert_eq!(pair.stereo_config_index, None);
            assert_eq!(config.frame_length(), FrameLength::Core1024);
            assert!(
                matches!(config.extensions(),[ConfigExtension::LoudnessInfo(data)] if data.as_slice().len()==9)
            );
        } else {
            assert_eq!(config.frame_length(), FrameLength::Sbr4To1);
            assert_eq!(pair.stereo_config_index, Some(StereoConfig::Regular));
            assert!(pair.channel.sbr_config.is_some());
            field(&tree, "stereo_config_index", 46, 48, 0);
            field(&tree, "stream_identifier", 71, 87, 0);
            assert!(
                matches!(config.extensions(),[ConfigExtension::StreamId(StreamId{stream_identifier:0}),ConfigExtension::LoudnessInfo(data)] if data.as_slice().len()==8)
            );
        }
    }
}

#[test]
fn standalone_does_not_consume_an_extra_octet_as_alignment() {
    let mut reader = MsbBitReader::new(EXHALE);
    let value = UsacConfig::decode_bits(&mut reader).unwrap();
    assert_eq!(reader.position_bits(), 116);
    assert_eq!(reader.remaining_bits(), 4);
    assert_eq!(value, UsacConfig::decode_exact(EXHALE).unwrap());
    let data = [EXHALE, &[0xaa]].concat();
    for error in [
        UsacConfig::decode_exact(data.as_slice()).unwrap_err(),
        UsacConfig::inspect_slice(&data).parsed.unwrap_err(),
    ] {
        assert!(matches!(
            error,
            AACCodecError::Wire(WireCodecError::TrailingBytes(1))
        ));
    }
}

const PAIR: &[u8] = &[
    0xf8, 0x05, 0xbc, 0xc3, 0x10, 0x3f, 0x94, 0xdc, 0xdc, 0x6d, 0x72, 0xb2, 0x00,
];
const MPS_MONO: &[u8] = &[0x1b, 0x10, 0x2a, 0x4a, 0x14, 0x74, 0x00];
const CUSTOM: &[u8] = &[0x79, 0x00, 0xc0, 0x11, 0x8a, 0x40];
const EXTERNAL: &[u8] = &[
    0x19, 0x08, 0xfe, 0xe2, 0x3f, 0xf0, 0x00, 0x0f, 0x70, 0xd1, 0x1a, 0x60, 0x1a, 0x50,
];

#[test]
fn mps_residual_and_single_core_have_distinct_channel_counts() {
    let (config, tree) = checked(PAIR);
    assert_eq!(config.frequency().hz(), 47_000);
    field(&tree, "usac_sampling_frequency", 5, 29, 47_000);
    field(&tree, "dflt_start_freq", 48, 52, 9);
    field(&tree, "stereo_config_index", 69, 71, 2);
    field(&tree, "bs_ott_bands_phase", 84, 89, 5);
    field(&tree, "bs_residual_bands", 89, 94, 12);
    let Element::Pair(pair) = config.elements()[0] else {
        panic!("expected pair")
    };
    assert_eq!(config.core_channels(), 2);
    assert_eq!(
        pair.stereo_config_index,
        Some(StereoConfig::ResidualMonoSbr)
    );
    let defaults = pair.channel.sbr_config.unwrap().sbr_dflt_header;
    assert_eq!(defaults.extra1.unwrap().bs_freq_scale, 1);
    assert!(defaults.extra2.unwrap().bs_smoothing_mode);
    let mps = pair.mps212_config.unwrap();
    assert_eq!(mps.bs_ott_bands_phase, Some(5));
    assert_eq!(mps.phase_bands(), 12);
    assert_eq!(mps.bs_env_quant_mode, Some(false));
    let mode = tree.find_by_path("bs_env_quant_mode").unwrap();
    assert!(
        mode.semantics()
            .refs()
            .any(|r| r.role == wire_codec::RefRole::Constraint
                && r.spec.id == "ISO/IEC 23003-7"
                && r.clause == Some("4.3.2.2.10"))
    );
    assert!(mps.residual.unwrap().bs_pseudo_lr);
    let (mono, tree) = checked(MPS_MONO);
    assert_eq!((mono.core_channels(), mono.element_channels()), (1, 2));
    let Element::Pair(pair) = mono.elements()[0] else {
        panic!("expected pair")
    };
    let mps = pair.mps212_config.unwrap();
    assert_eq!(mps.phase_bands(), 10);
    assert_eq!(mps.bs_temp_shape_config, TemporalShaping::Tsd);
    assert_eq!(mps.residual, None);
    assert_eq!(mps.bs_env_quant_mode, None);
    assert!(tree.find_by_path("bs_residual_bands").is_none());
}

#[test]
fn explicit_positions_can_cover_a_prefix_but_must_be_unique_and_match_lfe() {
    let (config, tree) = checked(CUSTOM);
    assert_eq!(config.frequency().hz(), 57_600);
    field(&tree, "num_out_channels", 13, 18, 3);
    field(&tree, "channel[2].bs_output_channel_pos", 28, 33, 3);
    let Layout::Explicit(layout) = config.layout() else {
        panic!("explicit")
    };
    assert_eq!(
        layout.speakers(),
        &[Speaker::FrontLeft, Speaker::FrontRight, Speaker::Lfe]
    );
    assert_eq!(config.layout().speaker(2), Some(Speaker::Lfe));
    let (partial, _) = checked(&[0x19, 0x00, 0x44, 0x20, 0x80]);
    assert_eq!(partial.element_channels(), 3);
    assert_eq!(partial.layout().channels(), 1);
    assert_eq!(partial.layout().speaker(1), None);
    let (dual, _) = checked(&[0x19, 0x40, 0x80, 0x00]);
    assert_eq!(dual.layout().index(), LayoutIndex::DualMono);
    assert_eq!(dual.layout().speaker(0), None);
    assert_eq!(dual.layout().channels(), 2);
    assert_eq!(dual.elements().len(), 2);
}

#[test]
fn escaped_private_and_reserved_configurations_keep_octets_and_hide_debug_payload() {
    let (config, tree) = checked(EXTERNAL);
    let Element::Extension(ext) = &config.elements()[0] else {
        panic!("extension")
    };
    assert!(
        matches!(ext.usac_ext_element_type,ExtensionType::Private(code) if u32::from(code)==128)
    );
    assert_eq!(ext.usac_ext_element_default_length.unwrap().get(), 256);
    assert!(ext.usac_ext_element_payload_frag);
    assert_eq!(ext.config.as_slice(), &[0xee]);
    assert!(!format!("{config:?}").contains("[238]"));
    field(&tree, "usac_ext_element_type", 19, 31, 128);
    field(&tree, "usac_ext_element_default_length", 36, 60, 255);
    field(&tree, "extension[0].usac_config_ext_type", 76, 80, 1);
    let kind = tree
        .find_by_path("usac_ext_element_type")
        .unwrap()
        .value_info()
        .unwrap();
    assert_eq!(kind.status, wire_codec::ValueStatus::Private);
    assert!(
        matches!(config.extensions(),[ConfigExtension::Reserved(code,value),ConfigExtension::Fill(fill)] if u32::from(*code)==1 && value.as_slice()==[0xa6] && fill.as_slice()==[0xa5])
    );
    assert!(
        config.retained_heap_bytes()
            >= 2 * size_of::<Element>() + 2 * size_of::<ConfigExtension>() + 3
    );
    for code in [0, 1, 2, 3, 4, 5, 6, 7, 8, 127, 128, 269, 270, 65_805] {
        assert_eq!(u32::from(ExtensionType::try_from(code).unwrap()), code);
        assert_eq!(
            u32::from(ConfigExtensionType::try_from(code).unwrap()),
            code
        );
    }
    assert!(ExtensionType::try_from(65_806).is_err());
    assert!(ConfigExtensionType::try_from(65_806).is_err());
}

fn invalid(source: &[u8], start: usize, width: usize, value: u32, path: &str) {
    let mut bytes = source.to_vec();
    for bit in 0..width {
        let index = start + bit;
        let mask = 1 << (7 - index % 8);
        if value & (1 << (width - bit - 1)) != 0 {
            bytes[index / 8] |= mask;
        } else {
            bytes[index / 8] &= !mask;
        }
    }
    let plain = UsacConfig::decode_exact(bytes.as_slice()).unwrap_err();
    let report = UsacConfig::inspect_slice(&bytes);
    assert_eq!(
        report.parsed.unwrap_err().to_string(),
        plain.to_string(),
        "{path}"
    );
    assert!(
        matches!(plain, AACCodecError::InvalidSyntax(_)),
        "{path}: {plain}"
    );
    let bad = report
        .tree
        .nodes
        .iter()
        .find(|node| {
            node.status == NodeStatus::Invalid
                && node.span.start == pos(start)
                && node.span.end == pos(start + width)
                && report.tree.node_path(node.id).ends_with(path)
        })
        .unwrap_or_else(|| panic!("missing diagnostic for {path} at {start}: {plain}"));
    if matches!(
        path,
        "usac_sampling_frequency_index"
            | "core_sbr_frame_length_index"
            | "channel_configuration_index"
            | "bs_freq_res"
            | "bs_decorr_config"
    ) {
        assert_eq!(
            bad.value_info().map(|info| info.status),
            Some(wire_codec::ValueStatus::Reserved),
            "{path}"
        );
    }
    assert_eq!(report.tree.node_at_bit(pos(start)), BitHit::Node(bad.id));
    let mut bits = MsbBitReader::new(&bytes);
    assert_eq!(
        UsacConfig::decode_bits(&mut bits).unwrap_err().to_string(),
        plain.to_string()
    );
    assert_eq!(bits.position_bits(), start + width, "{path}");
}

#[test]
fn reject_at_the_first_decisive_field_without_consuming_the_following_record() {
    for value in [13, 14, 28, 29, 30] {
        invalid(EXHALE, 0, 5, value, "usac_sampling_frequency_index");
    }
    invalid(PAIR, 5, 24, 0, "usac_sampling_frequency");
    for value in 5..=7 {
        invalid(EXHALE, 5, 3, value, "core_sbr_frame_length_index");
    }
    invalid(EXHALE, 8, 5, 14, "channel_configuration_index");
    invalid(EXHALE, 23, 4, 1, "usac_ext_element_config_length");
    invalid(EXHALE, 29, 2, 0, "usac_element_type");
    invalid(XAAC, 67, 4, 1, "usac_config_ext_length");
    invalid(XAAC, 67, 4, 3, "usac_config_ext_length");
    invalid(CUSTOM, 23, 5, 0, "bs_output_channel_pos");
    invalid(PAIR, 71, 3, 0, "bs_freq_res");
    invalid(PAIR, 79, 2, 3, "bs_decorr_config");
    invalid(PAIR, 84, 5, 29, "bs_ott_bands_phase");
    invalid(PAIR, 89, 5, 29, "bs_residual_bands");
    invalid(PAIR, 95, 1, 1, "bs_env_quant_mode");
}

#[test]
fn malformed_channel_order_and_truncation_report_the_same_prefix() {
    for (bytes, path) in [
        (&[0x79, 0x00, 0xc0, 0x11, 0x0a, 0x40][..], "LFE"),
        (&[0x79, 0x00, 0xc0, 0x11, 0x82, 0x40], "missing"),
    ] {
        let result = UsacConfig::inspect_slice(bytes);
        let plain = UsacConfig::decode_exact(bytes).unwrap_err();
        assert_eq!(result.parsed.unwrap_err().to_string(), plain.to_string());
        assert!(plain.to_string().contains(path), "{plain}");
    }
    for bytes in [EXHALE, XAAC, PAIR, MPS_MONO, EXTERNAL, CUSTOM] {
        for len in 0..bytes.len() {
            let prefix = &bytes[..len];
            let report = UsacConfig::inspect_slice(prefix);
            let plain = UsacConfig::decode_exact(prefix).unwrap_err();
            assert_eq!(report.parsed.unwrap_err().to_string(), plain.to_string());
            assert!(
                report
                    .tree
                    .nodes
                    .iter()
                    .any(|n| n.status == NodeStatus::Truncated),
                "{len}"
            );
            assert!(!report.tree.diagnostics.is_empty());
        }
    }
}

#[test]
fn full_layout_and_frame_length_tables_count_channels_and_ticks_independently() {
    let (full, tree) = checked(&[
        0x19, 0x6f, 0x80, 0x02, 0x22, 0x20, 0x50, 0x22, 0x02, 0x00, 0x20,
    ]);
    field(&tree, "num_elements", 13, 25, 15);
    assert_eq!(full.elements().len(), 16);
    assert_eq!(full.layout().channels(), 24);
    assert_eq!(full.element_channels(), 24);
    assert_eq!(full.layout().speaker(10), Some(Speaker::Lfe));
    assert_eq!(full.layout().speaker(11), Some(Speaker::Lfe2));
    assert_eq!(full.layout().speaker(23), Some(Speaker::BottomFrontRight));
    assert_eq!(full.layout().speaker(24), None);
    for (code, channels) in [1, 2, 3, 4, 5, 6, 8, 2, 3, 4, 7, 8, 24]
        .into_iter()
        .enumerate()
    {
        let layout = Layout::Predefined(LayoutIndex::try_from(code as u8 + 1).unwrap());
        assert_eq!(layout.channels(), channels);
        assert_eq!(layout.speaker(channels as usize), None);
    }
    for (code, (core, out, slots)) in [
        (768, 768, None),
        (1024, 1024, None),
        (768, 2048, Some(32)),
        (1024, 2048, Some(32)),
        (1024, 4096, Some(64)),
    ]
    .into_iter()
    .enumerate()
    {
        let length = FrameLength::try_from(code as u8).unwrap();
        assert_eq!(
            (
                length.core_samples(),
                length.output_samples(),
                length.mps_slots()
            ),
            (core, out, slots)
        );
    }
    for (code, frequency) in [
        96_000, 88_200, 64_000, 48_000, 44_100, 32_000, 24_000, 22_050, 16_000, 12_000, 11_025,
        8000, 7350, 0, 0, 57_600, 51_200, 40_000, 38_400, 34_150, 28_800, 25_600, 20_000, 19_200,
        17_075, 14_400, 12_800, 9600,
    ]
    .into_iter()
    .enumerate()
    {
        if frequency != 0 {
            let (config, _) = checked(&[((code as u8) << 3) | 1, 8, 0]);
            assert_eq!(config.frequency().hz(), frequency);
        }
    }
}

#[test]
fn folded_unaligned_octets_allow_paging_and_preserve_the_following_channel() {
    use wire_codec::{InspectOptions, TableSelection};
    let mut w = MsbBitWriter::new();
    // One private element of maximum length, one mono core and a stream ID.
    w.write_bits(17, 0b00011_001_00001_0001).unwrap();
    w.write_bits(2, 3).unwrap();
    w.write_bits(12, 0xf71).unwrap();
    w.write_bits(28, 0xfff_ffff).unwrap();
    w.write_bits(2, 0).unwrap();
    let start = w.bits_written();
    let mut external = vec![0x5a; 65_805];
    external[32_000] = 0x77;
    w.write_bytes(&external).unwrap();
    let core = w.bits_written();
    w.write_bits(4, 0).unwrap();
    w.write_bit(true);
    w.write_bits(2, 0).unwrap();
    w.write_bits(8, 0x72).unwrap();
    w.write_bits(16, 0xa123).unwrap();
    let bytes = w.into_bytes();
    let plain = UsacConfig::decode_exact(bytes.as_ref()).unwrap();
    assert_eq!(plain.encode_to_bytes().unwrap(), bytes);
    let report = UsacConfig::inspect_slice(&bytes);
    assert_eq!(report.parsed.unwrap(), plain);
    assert!(!report.tree.output_budget_exhausted);
    assert!(report.tree.has_omitted_ranges());
    assert!(report.tree.diagnostics.is_empty());
    field(
        &report.tree,
        "element[1].usac_element_type",
        core,
        core + 2,
        0,
    );
    field(
        &report.tree,
        "stream_identifier",
        core + 15,
        core + 31,
        0xa123,
    );

    let target = start + 32_000 * 8;
    let page = UsacConfig::inspect_bytes_with_options(
        bytes.clone(),
        InspectOptions::default()
            .with_table_selection(TableSelection::containing_byte(target / 8 + 1, 4)),
    );
    assert_eq!(page.parsed.unwrap(), plain);
    field(&page.tree, "octet[32000].data", target, target + 8, 0x77);
    let truncated = &bytes[..target / 8 + 1];
    let report = UsacConfig::inspect_slice(truncated);
    assert_eq!(
        report.parsed.unwrap_err().to_string(),
        UsacConfig::decode_exact(truncated).unwrap_err().to_string()
    );
    let bad = report.tree.find_by_path("octet[32000].data").unwrap();
    assert_eq!(
        (bad.status, bad.span.start),
        (NodeStatus::Truncated, pos(target))
    );
}

#[test]
fn counts_and_aggregate_extension_budget_are_checked_before_payload_reads() {
    use wire_codec::MsbBitWriter;
    // Signalled 257 elements, or more speaker positions than the five-bit space.
    for bytes in [&[0x19, 0x0f, 0xf8, 0x80][..], &[0x19, 0x07, 0xc0, 0x80]] {
        let report = UsacConfig::inspect_slice(bytes);
        assert!(
            matches!(report.parsed, Err(AACCodecError::InvalidSyntax(_))),
            "{:?}",
            report.parsed
        );
        assert!(
            report
                .tree
                .nodes
                .iter()
                .any(|node| node.status == NodeStatus::Invalid)
        );
    }
    let mut w = MsbBitWriter::new();
    // Mono and one private extension element, followed by 15 config extensions.
    w.write_bits(17, 0b00011_001_00001_0001).unwrap();
    w.write_bits(4, 0).unwrap();
    w.write_bits(2, 3).unwrap();
    w.write_bits(12, 0xf71).unwrap();
    w.write_bits(28, 0xfff_ffff).unwrap();
    w.write_bits(2, 0).unwrap();
    let payload = vec![0x5a; 65_805];
    w.write_bytes(&payload).unwrap();
    w.write_bit(true);
    w.write_bits(6, 0b11_1011).unwrap();
    for i in 0..15 {
        w.write_bits(12, 0xf71).unwrap();
        w.write_bits(28, 0xfff_ffff).unwrap();
        if i < 14 {
            w.write_bytes(&payload).unwrap();
        }
    }
    let bytes = w.into_bytes();
    let error = UsacConfig::decode_exact(bytes.as_ref()).unwrap_err();
    assert!(
        matches!(
            error,
            AACCodecError::InvalidSyntax("USAC configuration byte limit exceeded")
        ),
        "{error}"
    );
    let report = UsacConfig::inspect_slice(&bytes);
    assert!(report.tree.is_partial());
    assert!(!report.tree.output_budget_exhausted);
    let length = report
        .tree
        .find_by_path("extension[14].usac_config_ext_length")
        .unwrap();
    assert_eq!(length.status, NodeStatus::Invalid);
    assert!(
        report
            .tree
            .diagnostics
            .iter()
            .any(|d| d.span == length.span)
    );
    assert_eq!(report.parsed.unwrap_err().to_string(), error.to_string());
}
