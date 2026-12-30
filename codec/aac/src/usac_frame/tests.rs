mod elements;
mod fd;
mod lpc;
mod lpd;
mod mps;
mod pair;
mod sbr;
mod spectral;

use super::*;
use wire_codec::{BitHit, BitPos, NodeStatus, SyntaxTree, WireDecode};

const MONO: &[u8] = &[0x19, 0x08, 0x00];
const PAIR: &[u8] = &[0x19, 0x10, 0x20];
// An independent long TCX with an immediate arithmetic stop and two Q0 indices.
const TCX: &[u8] = &[0xc6, 0x50, 0x00, 0x30, 0x0f, 0xd8];
const MIXED: &[u8] = &[0xa0, 0x00, 0x00, 0x65, 0x00, 0x03, 0x00, 0xfd, 0x80];
const ROLL: &[u8] = &[0x19, 0x10, 0xe6, 0x02, 0x00];

fn leading_core(frame: &UsacFrame) -> &CoreElement {
    frame
        .elements
        .iter()
        .find_map(|element| match element {
            FrameElement::Channel { core, .. } => Some(&core.element),
            FrameElement::Extension(_) => None,
        })
        .expect("missing core element")
}

fn extension_at(frame: &UsacFrame, index: usize) -> &Extension {
    let FrameElement::Extension(ext) = &frame.elements[index] else {
        panic!("missing extension")
    };
    ext
}

fn checked(config: &[u8], bytes: &[u8]) -> (UsacFrame, SyntaxTree) {
    let config = UsacConfig::decode_exact(config).unwrap();
    let frame = UsacFrame::decode_with_exact(bytes, FrameContext::new(&config)).unwrap();
    let report = UsacFrame::inspect_slice_with(bytes, FrameContext::new(&config));
    assert_eq!(report.parsed.unwrap(), frame);
    let tree = report.tree;
    assert!(tree.diagnostics.is_empty());
    let mut ends = vec![None; tree.nodes.len()];
    for node in &tree.nodes {
        let Some(parent) = node.parent else { continue };
        let i = parent.0 as usize;
        let boundary = tree.nodes[i].span;
        assert_eq!(node.status, NodeStatus::Ok);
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
    (frame, tree)
}

fn after(config: &[u8], previous: &UsacFrame, data: &[u8]) -> (UsacFrame, SyntaxTree) {
    let config = UsacConfig::decode_exact(config).unwrap();
    let ctx = FrameContext::new(&config).with_previous(previous);
    let frame = UsacFrame::decode_with_exact(data, ctx).unwrap();
    let report = UsacFrame::inspect_slice_with(data, ctx);
    assert_eq!(report.parsed.unwrap(), frame);
    assert!(report.tree.diagnostics.is_empty());
    if let Some(saved) = previous.syntax_history(&config) {
        let compact = FrameContext::new(&config).with_history(&saved);
        assert_eq!(UsacFrame::decode_with_exact(data, compact).unwrap(), frame);
        let observed = UsacFrame::inspect_slice_with(data, compact);
        assert_eq!(observed.parsed.unwrap(), frame);
        assert_eq!(observed.tree.nodes, report.tree.nodes);
        assert!(observed.tree.diagnostics.is_empty());
    }
    (frame, report.tree)
}

fn span(tree: &SyntaxTree, path: &str, start: usize, end: usize) {
    let node = tree
        .find_by_path(path)
        .unwrap_or_else(|| panic!("missing {path}"));
    assert_eq!(
        (node.span.start.to_wire_bits(), node.span.end.to_wire_bits()),
        (start as u64, end as u64)
    );
    for bit in start..end {
        assert_eq!(
            tree.node_at_bit(BitPos::from_total_bits(0, bit)),
            BitHit::Node(node.id)
        );
    }
}

#[test]
fn contextual_scope_owns_the_au_even_when_mode_validation_stops_at_bit_twelve() {
    let (fd, _) = checked(MONO, &[0x94, 0x80, 0x10, 0x49, 0xe3, 0x6c]);
    let config = UsacConfig::decode_exact(MONO).unwrap();
    let previous = FrameContext::new(&config).with_previous(&fd);
    let dependent = &[0x46, 0x50, 0, 2, 1, 0xfb, 0][..];
    for (packet, cold_tail) in [(TCX, "byte_alignment"), (dependent, "coded_data")] {
        let (_, cold) = checked(MONO, packet);
        let (_, failed) = rejected_with(previous, packet);
        for tree in [&cold, &failed] {
            let mut anchors = tree.nodes.iter().filter(|n| UsacFrame::is_contextual(n));
            let anchor = anchors.next().unwrap();
            assert_eq!(
                anchor.span,
                wire_codec::BitSpan::from_byte_range(0, packet.len())
            );
            assert!(anchors.next().is_none());
        }
        assert!(cold.find_by_path(cold_tail).is_some());
        assert!(failed.find_by_path(cold_tail).is_none());
        assert_eq!(failed.find_by_path("bits").unwrap().span.wire_bits(), 12);
        span(&failed, "core_mode_last", 11, 12);
        let last = failed.find_by_path("core_mode_last").unwrap();
        assert_eq!(last.status, NodeStatus::Invalid);
        assert_eq!(failed.diagnostics[0].node_id, last.id);
    }
}

#[test]
fn mode_bits_follow_the_core_count_not_the_output_layout() {
    let (mono, _) = checked(MONO, TCX);
    assert!(matches!(
        leading_core(&mono),
        CoreElement::Single(ChannelPrefix::LinearPrediction(_))
    ));
    let (pair, tree) = checked(PAIR, MIXED);
    assert!(pair.usac_independency_flag);
    assert!(matches!(
        leading_core(&pair),
        CoreElement::Pair {
            first: ChannelPrefix::FrequencyDomain(_),
            second: Some(SecondChannel::Separate(ChannelPrefix::LinearPrediction(_)))
        }
    ));
    span(&tree, "core.channel[1].core_mode", 2, 3);
    span(&tree, "core.tns_data_present", 3, 4);
    span(&tree, "core.fd_channel_stream.fac_data_present", 21, 22);
    span(
        &tree,
        "second_channel.lpd_channel_stream.acelp_core_mode",
        22,
        25,
    );
    span(&tree, "byte_alignment", 66, 72);
    let mps = &[0x1b, 0x10, 0x2a, 0x4a, 0x14, 0x74, 0x00];
    let (single, tree) = checked(mps, &[0x46, 0x50, 0x01, 0x18, 0x07, 0xec, 0x00, 0x00]);
    assert!(matches!(
        leading_core(&single),
        CoreElement::Pair {
            first: ChannelPrefix::LinearPrediction(_),
            second: None
        }
    ));
    assert!(!single.usac_independency_flag);
    assert_eq!(single.end, FrameEnd::NeedsPreviousSbrHeader);
    span(&tree, "sbr_info_present", 47, 48);
    span(&tree, "sbr_grid[0].bs_frame_class", 48, 50);
    span(&tree, "sbr_data", 55, 64);
    let (roll, tree) = checked(
        ROLL,
        &[0x90, 0x00, 0x00, 0x32, 0x80, 0x01, 0x80, 0x7e, 0xc0],
    );
    assert!(extension_at(&roll, 0).data.is_none());
    span(&tree, "element[0].extension.usac_ext_element_present", 1, 2);
}

fn pre_roll(frame: &UsacFrame) -> &AudioPreRoll {
    let Payload::AudioPreRoll(roll) = &extension_at(frame, 0).data.as_ref().unwrap().payload else {
        panic!("missing pre-roll")
    };
    roll
}

#[test]
fn pre_roll_preserves_unaligned_child_boundaries_and_parent_modes() {
    // No replacement config. Crossfade and the advisory reserved bit are
    // both set. One 12-byte child starts at bit 35. Current modes are FD/LPD.
    let (frame, tree) = checked(
        ROLL,
        &[
            0xc1, 0xe1, 0xa0, 0x01, 0x96, 0x32, 0x80, 0x01, 0x80, 0x7e, 0xc3, 0x28, 0x00, 0x18,
            0x07, 0xec, 0x08, 0x00, 0x00, 0x19, 0x40, 0x00, 0xc0, 0x3f, 0x60,
        ],
    );
    let roll = pre_roll(&frame);
    assert!(roll.config.is_none() && roll.apply_crossfade && roll.reserved);
    assert_eq!(roll.apply_crossfade_bit, 15);
    assert_eq!(roll.bits, 11..131);
    let [child] = roll.access_units.as_slice() else {
        panic!()
    };
    assert_eq!(child.bits, 35..131);
    assert_eq!(child.tail(), 127..131);
    assert_eq!(frame.tail(), 196..200);
    let path = "bits.element[0].extension.data.audio_pre_roll";
    for (field, start, end) in [
        ("config_len", 11, 15),
        ("apply_crossfade", 15, 16),
        ("reserved", 16, 17),
        ("num_pre_roll_frames", 17, 19),
        ("frame[0].au_len", 19, 35),
        ("frame[0].access_unit.usac_independency_flag", 35, 36),
        (
            "frame[0].access_unit.element[1].core.channel[0].core_mode",
            37,
            38,
        ),
        (
            "frame[0].access_unit.element[1].core.lpd_channel_stream.acelp_core_mode",
            39,
            42,
        ),
        (
            "frame[0].access_unit.element[1].core.lpd_channel_stream.lpd_mode",
            42,
            47,
        ),
        ("frame[0].access_unit.byte_alignment", 127, 131),
    ] {
        span(&tree, &format!("{path}.{field}"), start, end);
    }
    span(&tree, "bits.element[1].core.channel[0].core_mode", 131, 132);
    span(&tree, "bits.byte_alignment", 196, 200);
    let (frame, tree) = checked(
        ROLL,
        &[
            0xc3, 0x40, 0x60, 0x00, 0x0d, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0d, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x0d, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
            0x00, 0x00, 0x00, 0x00, 0x00,
        ],
    );
    assert_eq!(pre_roll(&frame).access_units.len(), 3);
    span(&tree, &format!("{path}.num_pre_roll_frames"), 17, 23);
    span(&tree, &format!("{path}.byte_alignment"), 215, 219);
}

#[test]
fn replacement_applies_to_children_and_current_core_but_does_not_mutate_the_description() {
    // A five-octet replacement at bit 15 changes the first CPE to SCE.
    let bytes = &[
        0xc1, 0xca, 0x32, 0x11, 0xcc, 0x00, 0x00, 0x20, 0x00, 0xd4, 0x65, 0x00, 0x03, 0x00, 0xfd,
        0x80, 0x00, 0x00,
    ];
    let (frame, tree) = checked(ROLL, bytes);
    let roll = pre_roll(&frame);
    let cfg = roll.config.as_ref().unwrap();
    assert_eq!(cfg.bits, 15..55);
    assert_eq!(cfg.value.core_channels(), 1);
    assert!(matches!(
        leading_core(&roll.access_units[0]),
        CoreElement::Single(ChannelPrefix::LinearPrediction(_))
    ));
    assert!(matches!(
        leading_core(&frame),
        CoreElement::Single(ChannelPrefix::FrequencyDomain(_))
    ));
    span(&tree, "config.usac_sampling_frequency_index", 15, 20);
    span(&tree, "config.byte_alignment", 49, 55);
    span(&tree, "bits.element[1].core.channel[0].core_mode", 123, 124);
    let original = UsacConfig::decode_exact(ROLL).unwrap();
    UsacFrame::decode_with_exact(bytes.as_slice(), FrameContext::new(&original)).unwrap();
    assert_eq!(original.core_channels(), 2);
}

fn rejected(config: &[u8], bytes: &[u8]) -> (AACCodecError, SyntaxTree) {
    let config = UsacConfig::decode_exact(config).unwrap();
    rejected_with(FrameContext::new(&config), bytes)
}

fn rejected_after(config: &[u8], previous: &UsacFrame, bytes: &[u8]) -> SyntaxTree {
    let config = UsacConfig::decode_exact(config).unwrap();
    let saved = previous.syntax_history(&config).unwrap();
    let ctx = FrameContext::new(&config);
    let (error, full) = rejected_with(ctx.with_previous(previous), bytes);
    let (other, compact) = rejected_with(ctx.with_history(&saved), bytes);
    assert_eq!(format!("{error:?}"), format!("{other:?}"));
    assert_eq!(full.nodes, compact.nodes);
    assert_eq!(full.diagnostics, compact.diagnostics);
    full
}

fn rejected_with(ctx: FrameContext<'_>, bytes: &[u8]) -> (AACCodecError, SyntaxTree) {
    let plain = UsacFrame::decode_with_exact(bytes, ctx).unwrap_err();
    let report = UsacFrame::inspect_slice_with(bytes, ctx);
    let traced = report.parsed.unwrap_err();
    assert_eq!(format!("{plain:?}"), format!("{traced:?}"));
    assert!(!report.tree.diagnostics.is_empty());
    (plain, report.tree)
}

#[test]
fn embedded_config_permits_only_the_bounded_asc_realign_padding() {
    // exhale 3.0 ASC. Its 120-bit UsacConfig occupies 16 source octets
    // because it begins three bits into an ASC octet.
    let mut sample = [0; 30];
    sample[..17].copy_from_slice(&[
        0xc2, 0x5e, 0x23, 0x23, 0x2c, 0xc0, 0x15, 0x85, 0x20, 0x02, 0x00, 0x0a, 0x45, 0x84, 0x40,
        0x0b, 0x80,
    ]);
    let (frame, tree) = checked(ROLL, &sample);
    let cfg = pre_roll(&frame).config.as_ref().unwrap();
    assert_eq!(cfg.value.core_channels(), 3);
    assert_eq!(cfg.bits, 19..147);
    span(&tree, "config.asc_padding", 139, 147);
    sample[18] |= 0x20;
    let (_, tree) = rejected(ROLL, &sample);
    assert_eq!(
        tree.find_by_path("config.asc_padding").unwrap().status,
        NodeStatus::Invalid
    );
}

#[test]
fn nested_errors_cannot_use_bits_from_the_current_core() {
    for (bytes, path, end) in [
        (
            &[0xc0, 0x80, 0x20, 0x00, 0x50, 0x11, 0xff][..],
            "frame[0].access_unit",
            43,
        ),
        (
            &[0xc0, 0x60, 0x20, 0x00, 0x11, 0xff],
            "frame[0].access_unit.usac_independency_flag",
            35,
        ),
        (&[0xc0, 0x64, 0x32, 0x20, 0x11, 0xff], "config", 31),
    ] {
        let (err, tree) = rejected(ROLL, bytes);
        assert!(matches!(
            err,
            AACCodecError::Wire(WireCodecError::UnexpectedEof { .. })
        ));
        for name in ["bits", "element[0].extension", "audio_pre_roll", path] {
            let n = tree.find_by_path(name).unwrap_or_else(|| panic!("{name}"));
            assert_eq!(
                (n.status, n.span.end.to_wire_bits()),
                (NodeStatus::Truncated, end),
                "{name}"
            );
        }
    }
    let (err, _) = rejected(ROLL, &[0xc0, 0x40, 0x00, 0x11, 0xff]);
    assert!(matches!(
        err,
        AACCodecError::Wire(WireCodecError::TrailingBits(8))
    ));
}

#[test]
fn too_many_frames_and_recursion_fail_at_the_first_decisive_field() {
    for (bytes, path) in [
        (&[0xc0, 0x40, 0x62, 0x11, 0xff][..], "num_pre_roll_frames"),
        (
            &[0xc0, 0x80, 0x20, 0x00, 0x38, 0x51, 0xff],
            "access_unit.element[0].extension.usac_ext_element_present",
        ),
    ] {
        let (err, tree) = rejected(ROLL, bytes);
        assert!(matches!(err, AACCodecError::InvalidSyntax(_)));
        let node = tree.find_by_path(path).unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(tree.diagnostics[0].node_id, node.id);
    }
}

#[test]
fn default_length_empty_and_fragmented_payloads_leave_the_core_aligned() {
    let fragmented = &[0x19, 0x08, 0xe8, 0x10, 0x18, 0x00];
    let (frame, tree) = checked(fragmented, &[0xf5, 0x1a, 0x78, 0, 0, 1]);
    let ext = extension_at(&frame, 0).data.as_ref().unwrap();
    assert_eq!(ext.length_coding, LengthCoding::Configured);
    assert_eq!(
        ext.fragment,
        Some(Fragment {
            usac_ext_element_start: true,
            usac_ext_element_stop: false
        })
    );
    assert_eq!(ext.payload, Payload::Segment(5..21));
    span(&tree, "fragment.usac_ext_element_stop", 4, 5);
    span(&tree, "usac_ext_element_segment_data", 5, 21);
    span(&tree, "bits.element[1].core.channel[0].core_mode", 21, 22);

    // Explicitly present with configured length zero. No fragment flags.
    let (frame, tree) = checked(&[0x19, 0x08, 0xe8, 0x08, 0x00], &[0xe0, 0x00, 0x01]);
    let ext = extension_at(&frame, 0).data.as_ref().unwrap();
    assert_eq!(ext.payload, Payload::Segment(3..3));
    assert!(ext.fragment.is_none());
    span(&tree, "bits.element[1].core.channel[0].core_mode", 3, 4);

    // A fragment of an AudioPreRoll cannot be read as a complete config.
    let (frame, tree) = checked(
        &[0x19, 0x08, 0xe6, 0x08, 0x00],
        &[0xc0, 0x37, 0xf8, 0, 0, 1],
    );
    assert_eq!(
        extension_at(&frame, 0).data.as_ref().unwrap().payload,
        Payload::Segment(13..21)
    );
    assert!(tree.find_by_path("audio_pre_roll").is_none());
    span(&tree, "bits.element[1].core.channel[0].core_mode", 21, 22);
}

#[test]
fn extension_length_escape_preserves_the_overlapping_encodings() {
    let config = &[0x19, 0x08, 0xe8, 0x00, 0x00];
    for (header, len, start, coding) in [
        (&[0xdf, 0xa0][..], 253, 11, LengthCoding::Explicit),
        (&[0xdf, 0xc0], 254, 11, LengthCoding::Explicit),
        (&[0xdf, 0xe0, 0, 0], 253, 27, LengthCoding::Extended),
        (&[0xdf, 0xe0, 0, 0x20], 254, 27, LengthCoding::Extended),
        (&[0xdf, 0xe0, 0, 0x40], 255, 27, LengthCoding::Extended),
        (
            &[0xdf, 0xff, 0xff, 0xe0],
            65535 + 253,
            27,
            LengthCoding::Extended,
        ),
    ] {
        let mut bytes = header.to_vec();
        bytes.resize(header.len() + len + 2, 0);
        let (frame, tree) = checked(config, &bytes);
        let data = extension_at(&frame, 0).data.as_ref().unwrap();
        assert_eq!(data.length_coding, coding);
        assert_eq!(data.payload, Payload::Segment(start..start + len * 8));
        assert_eq!(frame.tail().start, start + len * 8 + 20);
        span(&tree, "usac_ext_element_payload_length", 3, 11);
        if start == 27 {
            span(&tree, "value_add", 11, 27);
        }
        let truncated = &bytes[..header.len() + len - 1];
        let (err, tree) = rejected(config, truncated);
        assert!(matches!(
            err,
            AACCodecError::Wire(WireCodecError::UnexpectedEof { .. })
        ));
        let node = tree.find_by_path("usac_ext_element_segment_data").unwrap();
        assert_eq!(node.status, NodeStatus::Truncated);
        assert_eq!(node.span.end, BitPos::from_byte(truncated.len()));
    }
}

#[test]
fn all_leading_extensions_follow_their_own_configuration_slot() {
    // An absent fill, then one explicit DRC octet before the SCE.
    let (frame, tree) = checked(
        &[0x19, 0x09, 0x60, 0x06, 0x80, 0x00],
        &[0xa0, 0x15, 0x60, 0, 0],
    );
    assert_eq!(frame.elements.len(), 3);
    assert!(extension_at(&frame, 0).data.is_none());
    assert_eq!(
        extension_at(&frame, 1).data.as_ref().unwrap().payload,
        Payload::Segment(12..20)
    );
    span(
        &tree,
        "bits.element[1].extension.data.usac_ext_element_segment_data",
        12,
        20,
    );
    span(&tree, "bits.element[2].core.channel[0].core_mode", 20, 21);
}

#[test]
fn replacement_must_account_for_the_consumed_pre_roll_slot() {
    // A bare SCE and [SCE, CPE] are legal configurations in isolation.
    // The latter used to skip the SCE and report the CPE as the first core.
    for (bytes, end) in [
        (&[0xc0, 0x86, 0x32, 0x10, 0x00, 0x1f][..], 39),
        (&[0xc0, 0xa8, 0x32, 0x31, 0x04, 0x00, 0x17], 47),
    ] {
        let (err, tree) = rejected(ROLL, bytes);
        assert!(matches!(err, AACCodecError::InvalidSyntax(_)));
        let config = tree.find_by_path("audio_pre_roll.config").unwrap();
        assert_eq!(config.status, NodeStatus::Invalid);
        assert_eq!(tree.diagnostics[0].node_id, config.id);
        assert_eq!(
            (
                config.span.start.to_wire_bits(),
                config.span.end.to_wire_bits()
            ),
            (15, end)
        );
        assert!(tree.find_by_path("bits.element[1].core").is_none());
    }
}

#[test]
fn pre_roll_payload_cannot_switch_after_a_previous_extension_slot() {
    // Both a fill and another pre-roll slot displace the replacement.
    for config in [
        &[0x19, 0x11, 0x60, 0x06, 0x60, 0x20][..],
        &[0x19, 0x11, 0x66, 0x06, 0x60, 0x20],
    ] {
        let (err, tree) = rejected(
            config,
            &[0xa0, 0x65, 0x19, 0x08, 0xe6, 0x00, 0x00, 0x01, 0x78],
        );
        assert!(matches!(err, AACCodecError::InvalidSyntax(_)));
        let field = tree
            .find_by_path("element[1].extension.usac_ext_element_present")
            .unwrap();
        assert_eq!(field.status, NodeStatus::Invalid);
        assert_eq!(tree.diagnostics[0].node_id, field.id);
        assert_eq!(field.span.start.to_wire_bits(), 2);
        assert!(tree.find_by_path("audio_pre_roll").is_none());
    }
}

#[test]
fn implicit_lfe_and_exhausted_core_prefixes_have_distinct_bit_boundaries() {
    // Explicit layout with one LFE speaker and no core_mode flag.
    let (frame, tree) = checked(&[0x19, 0x00, 0x46, 0x10], &[0x80, 0x00, 0x01]);
    assert!(matches!(leading_core(&frame), CoreElement::Lfe(_)));
    assert!(tree.find_by_path("core_mode").is_none());
    span(&tree, "core.fd_channel_stream.global_gain", 1, 9);
    span(&tree, "byte_alignment", 19, 24);
    // Six absent fill slots leave exactly one bit for the SCE mode.
    for (config, bytes, path, end) in [
        (MONO, &[][..], "usac_independency_flag", 0),
        (
            &[
                0x19, 0x0b, 0x60, 0x06, 0x00, 0x60, 0x06, 0x00, 0x60, 0x06, 0x00, 0x00,
            ],
            &[0x80],
            "core.tns_data_present",
            8,
        ),
    ] {
        let (err, tree) = rejected(config, bytes);
        assert!(matches!(
            err,
            AACCodecError::Wire(WireCodecError::UnexpectedEof { .. })
        ));
        let missing = tree.find_by_path(path).unwrap();
        assert_eq!(missing.status, NodeStatus::Truncated);
        assert_eq!(missing.span.start.to_wire_bits(), end);
        assert_eq!(missing.span.end.to_wire_bits(), end);
    }
}

#[test]
fn asc_realignment_does_not_relax_standalone_or_longer_padding() {
    // exhale 5.1 ASC. 126 configuration bits and ten padding bits.
    let mut sample = [0; 41];
    sample[..17].copy_from_slice(&[
        0xc2, 0x7e, 0x44, 0x26, 0x4c, 0xc0, 0x15, 0x5a, 0x14, 0x80, 0x08, 0x00, 0x29, 0x16, 0x11,
        0x00, 0x2e,
    ]);
    let (frame, tree) = checked(ROLL, &sample);
    assert_eq!(frame.elements.len(), 5);
    assert_eq!(frame.end, FrameEnd::Aligned);
    assert_eq!(
        pre_roll(&frame)
            .config
            .as_ref()
            .unwrap()
            .value
            .core_channels(),
        6
    );
    span(&tree, "config.asc_padding", 145, 155);
    let standalone = &[
        0x21, 0x32, 0x66, 0x00, 0xaa, 0xd0, 0xa4, 0x00, 0x40, 0x01, 0x48, 0xb0, 0x88, 0x01, 0x70,
        0x00, 0x00,
    ];
    assert!(matches!(
        UsacConfig::decode_exact(standalone.as_slice()),
        Err(AACCodecError::Wire(WireCodecError::TrailingBytes(1)))
    ));
    // An explicit stereo layout occupies 61 bits. Eleven zero bits
    // would leave a full extra octet beyond its normal alignment.
    let (err, _) = rejected(
        ROLL,
        &[
            0xc1, 0x52, 0x32, 0x01, 0x00, 0x25, 0x98, 0x18, 0x00, 0x80, 0x00, 0x02, 0xf0,
        ],
    );
    assert!(matches!(
        err,
        AACCodecError::Wire(WireCodecError::TrailingBits(8))
    ));
}
