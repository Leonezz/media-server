//! The AudioToolbox aacg downmix and LD-SBR payload occupy exactly 79 bits.
//! Independent octets below start at that offset, before ER byte alignment.
mod entropy;
mod prediction;
use super::*;
use crate::decode::spatial::{AncillaryType, Framing, Segment};

const ASC: &[u8] = &[
    0xf8, 0xec, 0x21, 0xbd, 0x80, 0x9e, 0x48, 0x6f, 0x2e, 0x10, 0, 0,
];
const FIRST: &[u8] = &[
    0x68, 1, 0xf6, 2, 0x78, 0x60, 0, 0, 1, 0xc1, 0x26, 0x5c, 0xc0,
];

#[test]
fn spatial_framing_survives_an_unavailable_core_clock() {
    use crate::raw_data_block::low_delay::FirstElement;
    for prefix in [&[0xf8, 0xfa][..], &[0xf8, 0xfc], &[0xf8, 0xfe, 0, 0, 0]] {
        // The outer frequency follows the escaped 11-bit object type.
        let bytes = [prefix, &ASC[2..]].concat();
        let asc = AudioSpecificConfig::parse(&bytes).unwrap();
        assert_eq!(asc.to_bytes().unwrap().as_ref(), bytes);
        assert_eq!(asc.output_sample_rate(), None);
        assert_eq!(asc.output_channels(), None);
        assert_eq!(
            AacCoreConfig::try_from(&asc),
            Err(AacCoreConfigError::SampleRate)
        );
        assert!(matches!(
            RawInspector::try_new(&asc),
            Err(AacCoreConfigError::SampleRate)
        ));
        assert_eq!(
            FirstElement::from_config(&asc),
            Some(FirstElement::EldSingle)
        );
    }
    for (index, bad) in [(2, 0x41), (7, 0x8f)] {
        let mut data = ASC.to_vec();
        data[index] = bad;
        let asc = AudioSpecificConfig::parse(&data).unwrap();
        assert_eq!(
            AacCoreConfig::try_from(&asc),
            Err(AacCoreConfigError::LowDelaySurround)
        );
        assert_eq!(FirstElement::from_config(&asc), None);
    }
}

#[test]
fn malformed_spatial_extensions_cannot_hide_behind_an_unknown_output_clock() {
    use crate::{
        mpeg4_configuration::{
            audio_specific_config::{
                SpecificConfig,
                sampling_frequency_index::{KnownFrequencyIndex, SamplingFrequency},
            },
            eld_specific_config::EldExtData,
        },
        raw_data_block::low_delay::FirstElement,
    };

    for rate in [KnownFrequencyIndex::F24000, KnownFrequencyIndex::F48000] {
        let mut asc = AudioSpecificConfig::parse(ASC).unwrap();
        let SpecificConfig::ELD(eld) = &mut asc.specific_config else {
            unreachable!()
        };
        eld.ld_sbr = None;
        let EldExtData::Surround(config) = &mut eld.eld_ext_data[0] else {
            unreachable!()
        };
        config.bs_sampling_frequency = SamplingFrequency::Indexed(rate);
        config.additional.other_byte.resize(70_000, 0);
        assert!(asc.to_bytes().is_err());
        assert_eq!(asc.output_sample_rate(), None);
        assert_eq!(FirstElement::from_config(&asc), None);
        assert!(matches!(
            RawInspector::try_new(&asc),
            Err(AacCoreConfigError::LowDelaySurround)
        ));
        assert_eq!(
            AacCoreConfig::try_from(&asc),
            Err(AacCoreConfigError::LowDelaySurround)
        );
    }
    let mut asc = AudioSpecificConfig::parse(ASC).unwrap();
    let SpecificConfig::ELD(eld) = &mut asc.specific_config else {
        unreachable!()
    };
    eld.ld_sbr.as_mut().unwrap().ld_sbr_header[0].bs_stop_freq = 16;
    assert!(matches!(
        RawInspector::try_new(&asc),
        Err(AacCoreConfigError::LowDelaySbr)
    ));
    assert_eq!(FirstElement::from_config(&asc), None);
}

fn packet(tail: &[u8]) -> Bytes {
    let mut bytes = FIRST[..10].to_vec();
    bytes[9] &= 0xfe;
    for &octet in tail {
        *bytes.last_mut().unwrap() |= octet >> 7;
        bytes.push(octet << 1);
    }
    bytes.into()
}

fn spatial_coverage(tree: &SyntaxTree, len: usize) {
    check_physical_coverage(tree, len);
    assert!(tree.is_partial());
    assert_eq!(tree.nodes.iter().filter(|node| node.is_opaque()).count(), 1);
    assert!(tree.find_by_path("spatial_payload").unwrap().is_opaque());
}

fn pos(bit: u32) -> BitPos {
    BitPos::new(bit / 8, (bit % 8) as u8)
}

#[test]
fn replicated_spatial_slots_must_cover_the_output_at_the_signalled_clock() {
    // 16 slots, 512 core samples. FDK-AAC 2.0.3 accepts the 24 kHz
    // core at both rates. The last two ASCs fail its out-of-band check.
    let same = &[
        0xf8, 0xec, 0x21, 0x34, 0xa0, 0x8c, 0x48, 0xcf, 0x4e, 0x10, 0, 0,
    ];
    for (bytes, samples) in [(ASC, 1024), (same, 512)] {
        let asc = AudioSpecificConfig::parse(bytes).unwrap();
        let decoder = Decoder::try_new(&asc).unwrap();
        assert_eq!(decoder.samples_per_frame(), samples);
        assert_eq!(decoder.channels(), 2);
    }
    for bytes in [
        [
            0xf8, 0xe6, 0x21, 0x34, 0xa0, 0x8c, 0x48, 0x6f, 0x4e, 0x10, 0, 0,
        ], // 48 → 48 kHz
        [
            0xf8, 0xf2, 0x21, 0xbd, 0x80, 0x9e, 0x48, 0xcf, 0x2e, 0x10, 0, 0,
        ], // 12 → 24 kHz
    ] {
        let asc = AudioSpecificConfig::parse(&bytes).unwrap();
        assert!(RawInspector::try_new(&asc).is_ok());
        assert_eq!(
            AacCoreConfig::try_from(&asc),
            Err(AacCoreConfigError::LowDelaySurround)
        );
    }
}

#[test]
fn spatial_payload_keeps_its_unaligned_ancillary_header_and_er_padding_separate() {
    let asc = AudioSpecificConfig::parse(ASC).unwrap();
    let reader = RawInspector::try_new(&asc).unwrap();
    assert_eq!(packet(&[0x93, 0x2e, 0x60]), FIRST);
    let bytes = Bytes::from_static(FIRST);
    let report = reader.inspect(bytes.clone());
    let block = report.parsed.unwrap();
    assert_eq!(
        report.tree.find_by_path("ld_sbr_data[0]").unwrap().span.end,
        pos(79)
    );
    let [extension] = block.extensions.as_slice() else {
        panic!()
    };
    assert_eq!(extension.extension_type, ExtensionType::LowDelaySac);
    assert_eq!(extension.bits, 79..103);
    let data = extension.ld_spatial.as_ref().unwrap();
    assert_eq!(data.anc_type, AncillaryType::Frame);
    assert_eq!(data.anc_start_stop, Segment::Complete);
    let frame = data.spatial_frame.as_ref().unwrap();
    assert_eq!(frame.bs_framing_type, Framing::Fixed);
    assert_eq!(frame.bs_param_slot, [15]);
    assert!(frame.bs_independency_flag);
    use crate::decode::spatial::{DataMode, MissingSmoothing};
    assert_eq!(frame.ott_cld.bs_data_mode, [DataMode::Keep]);
    assert_eq!(frame.ott_icc.bs_data_mode, [DataMode::New]);
    assert_eq!(
        frame.tail,
        Err(MissingSmoothing {
            bit: 102,
            remaining: 1,
            completed: vec![],
        })
    );
    assert_eq!(data.spatial_payload, 102..103);
    assert!(report.tree.is_partial());
    assert_eq!(report.tree.diagnostics.len(), 1);
    assert_eq!(report.tree.diagnostics[0].span.start, pos(102));
    for (field, start, end) in [
        ("extension_type", 79, 83),
        ("anc_type", 83, 85),
        ("anc_start_stop", 85, 87),
        ("bs_framing_type", 87, 88),
        ("bs_num_param_sets", 88, 89),
        ("bs_independency_flag", 89, 90),
        ("ott_cld.set_mode[0].bs_data_mode", 90, 92),
        ("ott_icc.set_mode[0].bs_data_mode", 92, 94),
        ("spatial_payload", 102, 103),
        ("byte_alignment", 103, 104),
    ] {
        let node = report.tree.find_by_path(field).unwrap();
        assert_eq!(
            (node.span.start, node.span.end),
            (pos(start), pos(end)),
            "{field}"
        );
        assert_eq!(report.tree.node_at_bit(pos(end - 1)), BitHit::Node(node.id));
    }
    for i in 0..=FIRST.len() {
        let mut split = VecDeque::with_capacity(FIRST.len());
        split.resize(FIRST.len() - i, 0);
        split.extend(&FIRST[..i]);
        split.drain(..FIRST.len() - i);
        split.extend(&FIRST[i..]);
        let mut cursor = ByteReader::new(split);
        let plain = RawDataBlock::decode_wire_with(&mut cursor, &reader).unwrap();
        assert_eq!(cursor.remaining(), 0);
        assert_eq!(plain.extensions, block.extensions);
    }
    // Without an explicit ancillary length, removing whole octets can
    // yield a different complete ER block. Only assert agreement there.
    for cut in 0..FIRST.len() {
        let raw = bytes.slice(..cut);
        let inspected = reader.inspect(raw.clone());
        let plain = RawDataBlock::decode_wire_with(&mut ByteReader::from_bytes(raw), &reader);
        match (plain, inspected.parsed) {
            (Ok(a), Ok(b)) => assert_eq!(a.extensions, b.extensions),
            (Err(a), Err(b)) => {
                assert_eq!(a.to_string(), b.to_string());
                assert!(!inspected.tree.diagnostics.is_empty())
            }
            _ => panic!("paths disagree at {cut}"),
        }
    }
}

#[test]
fn parameter_slots_are_absolute_ordered_and_bounded_by_the_spatial_config() {
    let asc = AudioSpecificConfig::parse(ASC).unwrap();
    let mut reader = RawInspector::try_new(&asc).unwrap();
    for (header, positions) in [
        (&[0x93, 0x40, 0][..], [7, 15]),
        (&[0x93, 0xc7, 0xc0, 0][..], [1, 15]),
    ] {
        let bytes = packet(header);
        let report = reader.inspect(bytes.clone());
        check_tree(&report.tree, bytes.len());
        let data = report
            .parsed
            .unwrap()
            .extensions
            .pop()
            .unwrap()
            .ld_spatial
            .unwrap();
        let frame = data.spatial_frame.unwrap();
        assert_eq!(frame.bs_param_slot, positions);
        assert!(!frame.bs_independency_flag);
        if frame.bs_framing_type == Framing::Variable {
            let slot = report
                .tree
                .find_by_path("parameter_set[1].bs_param_slot")
                .unwrap();
            assert_eq!(slot.value, SyntaxValue::UInt(15));
            assert_eq!((slot.span.start, slot.span.end), (pos(93), pos(97)));
        }
    }
    for tail in [
        &[0x93][..],
        &[0x93, 0xc7],
        &[0x93, 0xc4, 0x40],
        &[0x93, 0xc4, 0],
    ] {
        let raw = packet(tail);
        let report = reader.inspect(raw.clone());
        let plain = reader.advance(raw).unwrap_err();
        assert_eq!(report.parsed.unwrap_err().to_string(), plain.to_string());
        assert!(!report.tree.diagnostics.is_empty());
        assert!(report.tree.find_by_path("anc_start_stop").is_some());
        if tail.len() == 3 {
            let bad = report
                .tree
                .find_by_path("parameter_set[1].bs_param_slot")
                .unwrap();
            assert_eq!(bad.status, NodeStatus::Invalid);
            assert_eq!(bad.span.start, pos(93));
        }
    }
}

#[test]
fn non_power_of_two_slot_count_checks_the_declared_extent_not_just_the_bit_width() {
    use crate::mpeg4_configuration::{
        audio_specific_config::SpecificConfig, eld_specific_config::EldExtData,
    };
    let mut asc = AudioSpecificConfig::parse(ASC).unwrap();
    fn frame_length(asc: &mut AudioSpecificConfig, value: u8) {
        let SpecificConfig::ELD(eld) = &mut asc.specific_config else {
            unreachable!()
        };
        let EldExtData::Surround(config) = &mut eld.eld_ext_data[0] else {
            unreachable!()
        };
        config.bs_frame_length = value;
    }
    frame_length(&mut asc, 31);
    let mut reader = RawInspector::try_new(&asc).unwrap();
    let empty = packet(&[0x93, 0x80]);
    let report = reader.inspect(empty.clone());
    assert!(report.tree.find_by_path("bs_independency_flag").is_some());
    assert_eq!(
        report.parsed.unwrap_err().to_string(),
        reader.advance(empty).unwrap_err().to_string()
    );
    assert!(!report.tree.diagnostics.is_empty());
    frame_length(&mut asc, 14);
    let reader = RawInspector::try_new(&asc).unwrap();
    let frame = reader
        .inspect(packet(&[0x93, 0x40, 0]))
        .parsed
        .unwrap()
        .extensions
        .remove(0)
        .ld_spatial
        .unwrap()
        .spatial_frame
        .unwrap();
    assert_eq!(frame.bs_param_slot, [6, 14]);
    let report = reader.inspect(packet(&[0x93, 0xc7, 0xdf]));
    assert!(matches!(
        report.parsed,
        Err(DecodeError::Invalid {
            field: "bs_param_slot",
            bit: 93,
            value: 15
        })
    ));
    let node = report
        .tree
        .find_by_path("parameter_set[1].bs_param_slot")
        .unwrap();
    assert_eq!(node.status, NodeStatus::Invalid);
    frame_length(&mut asc, 0);
    let reader = RawInspector::try_new(&asc).unwrap();
    let report = reader.inspect(packet(&[0x93, 0x80, 0]));
    assert_eq!(
        report.parsed.unwrap().extensions[0]
            .ld_spatial
            .as_ref()
            .unwrap()
            .spatial_frame
            .as_ref()
            .unwrap()
            .bs_param_slot,
        [0]
    );
    assert!(report.tree.find_by_path("bs_param_slot").is_none());
    let report = reader.inspect(packet(&[0x93, 0x40]));
    assert!(matches!(
        report.parsed,
        Err(DecodeError::Invalid {
            field: "bs_num_param_sets",
            bit: 88,
            ..
        })
    ));
    frame_length(&mut asc, 32);
    assert!(matches!(
        RawInspector::try_new(&asc),
        Err(AacCoreConfigError::LowDelaySurround)
    ));
}

#[test]
fn empty_spatial_segments_cannot_claim_complete_coverage() {
    let asc = AudioSpecificConfig::parse(ASC).unwrap();
    let mut reader = RawInspector::try_new(&asc).unwrap();
    for octet in [0x97, 0x90, 0x91, 0x92, 0x9b, 0x9f] {
        let bytes = packet(&[octet]);
        let report = reader.inspect(bytes.clone());
        let error = report.parsed.unwrap_err();
        assert!(matches!(
            error,
            DecodeError::Invalid {
                field: "spatial_payload",
                bit: 87,
                ..
            }
        ));
        assert_eq!(
            error.to_string(),
            reader.advance(bytes).unwrap_err().to_string()
        );
        assert!(!report.tree.diagnostics.is_empty());
        assert!(report.tree.find_by_path("anc_start_stop").is_some());
    }
}

#[test]
fn fragments_new_configuration_and_reserved_types_cannot_inherit_the_asc_frame_layout() {
    let asc = AudioSpecificConfig::parse(ASC).unwrap();
    let reader = RawInspector::try_new(&asc).unwrap();
    for prefix in [0x90, 0x91, 0x92, 0x97, 0x9b, 0x9f] {
        let raw = packet(&[prefix, 0xff, 0xff]);
        let report = reader.inspect(raw.clone());
        spatial_coverage(&report.tree, raw.len());
        let data = report
            .parsed
            .unwrap()
            .extensions
            .pop()
            .unwrap()
            .ld_spatial
            .unwrap();
        assert!(data.spatial_frame.is_none());
        assert_eq!(data.spatial_payload, 87..103);
        assert!(report.tree.find_by_path("bs_framing_type").is_none());
    }
}

#[test]
fn an_incomplete_second_smoothing_mode_keeps_the_first_and_does_not_consume_er_padding() {
    use crate::decode::spatial::SmoothMode;
    // AudioToolbox aacg 24 kHz, frame 22. Move the independently delimited
    // spatial octets after the short bit-79 core to change AAC alignment.
    let data = [
        0x93, 0xc3, 0xdf, 0x8d, 0xbf, 0x96, 0x67, 0xbd, 0x53, 0x9c, 0xcb, 0xb7, 0x8b, 0xef, 0x45,
        0xcc, 0x3e, 0x3b, 0xab, 0xb6, 0xff, 0x80, 0x10, 0xa2, 0x8a, 0x2b, 0x8e, 0x1a, 0xc0,
    ];
    let mut cfg = ASC.to_vec();
    cfg[8] = 0x4e;
    let asc = AudioSpecificConfig::parse(&cfg).unwrap();
    let reader = RawInspector::try_new(&asc).unwrap();
    let bytes = packet(&data);
    let report = reader.inspect(bytes.clone());
    let mut plain = ByteReader::from_bytes(bytes.clone());
    let block = report.parsed.unwrap();
    assert_eq!(
        block.extensions,
        RawDataBlock::decode_wire_with(&mut plain, &reader)
            .unwrap()
            .extensions
    );
    let spatial = block.extensions[0].ld_spatial.as_ref().unwrap();
    let frame = spatial.spatial_frame.as_ref().unwrap();
    assert_eq!(frame.bs_param_slot, [0, 15]);
    let missing = frame.tail.as_ref().unwrap_err();
    assert_eq!((missing.bit, missing.remaining), (310, 1));
    assert_eq!(missing.completed.len(), 1);
    assert_eq!(missing.completed[0].bs_smooth_mode, SmoothMode::Off);
    assert_eq!(spatial.spatial_payload, 310..311);
    check_node_ranges(&report.tree, bytes.len());
    assert_eq!(report.tree.diagnostics[0].span.start, pos(310));
    let first = report
        .tree
        .find_by_path("tail.smoothing[0].bs_smooth_mode")
        .unwrap();
    assert_eq!((first.span.start, first.span.end), (pos(308), pos(310)));
    assert_eq!(report.tree.node_at_bit(pos(309)), BitHit::Node(first.id));
    assert_eq!(
        report
            .tree
            .find_by_path("byte_alignment")
            .unwrap()
            .span
            .start,
        pos(311)
    );
    assert!(report.tree.find_by_path("tail.smoothing[1]").is_none());
    assert_eq!(report.tree.diagnostics.len(), 1);
    let mut decoder = Decoder::try_new(&asc).unwrap();
    assert!(matches!(
        decoder.decode_complete_pcm(bytes.clone()),
        Err(DecodeError::Spatial(SpatialError::IncompleteSmoothing {
            bit: 310
        }))
    ));
    assert!(matches!(
        decoder.decode(bytes.clone()),
        Err(DecodeError::Spatial(SpatialError::MissingReference {
            set: 0,
            ..
        }))
    ));
    // Supply the preceding set as absolute PCM indices. Coarse CLD
    // [7,-3,-1,7,2,1,-7,1] at stride two and ICC 4 across all bands.
    decoder
        .decode_complete_pcm(packet(&[0x93, 0x3a, 0xf9, 0x1b, 0xa6, 0x02, 0x33, 0xc0]))
        .unwrap();
    let frame = decoder.decode(bytes).unwrap();
    assert_eq!(
        frame.profile,
        OutputProfile::EldMps(SpatialReconstruction::Unsmoothed { set: 1 })
    );
    let mut invalid = data;
    *invalid.last_mut().unwrap() |= 1;
    let invalid = packet(&invalid);
    let error = reader.inspect(invalid.clone()).parsed.unwrap_err();
    assert!(matches!(
        error,
        DecodeError::Invalid {
            field: "bs_smooth_mode",
            bit: 310,
            ..
        }
    ));
    assert_eq!(
        error.to_string(),
        RawDataBlock::decode_wire_with(&mut ByteReader::from_bytes(invalid), &reader)
            .unwrap_err()
            .to_string()
    );
}
