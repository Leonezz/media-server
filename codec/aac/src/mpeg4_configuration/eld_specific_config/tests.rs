use super::*;
use crate::mpeg4_configuration::audio_specific_config::{AudioSpecificConfig, SpecificConfig};
use tokio_util::bytes::Bytes;
use wire_codec::{BitHit, BitPos, NodeStatus, SyntaxValue, ValueStatus, WireDecode, WireInspect};

// AudioToolbox aacf and aacg at 48 kHz. The latter encodes a 24-kHz mono
// downmix and expands it to 48-kHz stereo through LD-SBR and LD-MPS.
const SBR: &[u8] = &[0xf8, 0xe6, 0x41, 0x34, 0xe0, 0];
const SURROUND: &[u8] = &[
    0xf8, 0xec, 0x21, 0xbd, 0x80, 0x9e, 0x48, 0x6f, 0x2e, 0x10, 0, 0,
];
fn pos(bit: usize) -> BitPos {
    BitPos::new((bit / 8) as u32, (bit % 8) as u8)
}

fn eld(asc: &AudioSpecificConfig) -> &ELDSpecificConfig {
    let SpecificConfig::ELD(eld) = &asc.specific_config else {
        panic!("expected ELD")
    };
    eld
}

#[test]
fn sbr_and_surround_headers_have_exact_input_ranges_and_output_formats() {
    for (data, core_channels, samples) in [(SBR, 2, 512), (SURROUND, 1, 1024)] {
        let report = AudioSpecificConfig::inspect_slice(data);
        let parsed = report.parsed.unwrap();
        let tree = report.tree;
        let plain = AudioSpecificConfig::decode_exact(Bytes::from_static(data)).unwrap();
        assert_eq!(eld(&plain), eld(&parsed));
        assert_eq!(plain.to_bytes().unwrap().as_ref(), data);
        assert_eq!(parsed.core_channels(), Some(core_channels));
        assert_eq!(parsed.output_channels(), Some(2));
        assert_eq!(parsed.output_sample_rate(), Some(48_000));
        assert_eq!(parsed.output_samples_per_frame(), Some(samples));
        assert!(!tree.is_partial());
        assert_coverage(&tree);
        assert!(tree.diagnostics.is_empty());
        let field = |key: &str, start: usize, end: usize| {
            let n = tree
                .find_by_path(key)
                .unwrap_or_else(|| panic!("missing {key}"));
            assert_eq!((n.span.start, n.span.end), (pos(start), pos(end)), "{key}");
            assert_eq!(tree.node_at_bit(pos(end - 1)), BitHit::Node(n.id), "{key}");
        };
        field("frame_length_flag", 19, 20);
        field("ld_sbr_present_flag", 23, 24);
        field("ld_sbr_sampling_rate", 24, 25);
        field("bs_start_freq", 27, 31);
        if data == SBR {
            assert!(eld(&parsed).spatial().is_none());
            field("eld_ext_type", 42, 46);
            continue;
        }
        let spatial = eld(&parsed).spatial().unwrap();
        assert_eq!(spatial.tree(), SpatialTree::Tree212);
        assert_eq!(spatial.time_slots(), 16);
        assert_eq!(spatial.bs_freq_res, SpatialResolution::Bands23);
        assert_eq!(spatial.stereo().unwrap().bs_fixed_gain_dmx, 2);
        field("eld_extension[0].eld_ext_type", 47, 51);
        field("eld_ext_len", 51, 55);
        field("bs_sampling_frequency_index", 55, 59);
        field("bs_frame_length", 59, 64);
        field("bs_tree_config", 67, 71);
        field("bs_fixed_gain_dmx", 74, 77);
        field("byte_alignment", 81, 87);
        field("eld_extension[1].eld_ext_type", 87, 91);
        field("ep_config_val", 91, 93);
        let node = tree.find_by_path("bs_tree_config").unwrap();
        assert_eq!(node.value, SyntaxValue::UInt(7));
        assert_eq!(node.value_info().unwrap().label, "Tree212");
    }
}

#[test]
fn incomplete_and_invalid_spatial_records_do_not_borrow_the_next_extension() {
    for end in 0..SURROUND.len() {
        let data = Bytes::from_static(&SURROUND[..end]);
        let plain = AudioSpecificConfig::decode_exact(data.clone()).unwrap_err();
        let report = AudioSpecificConfig::inspect_bytes(data);
        assert_eq!(
            report.parsed.unwrap_err().to_string(),
            plain.to_string(),
            "{end}"
        );
        assert!(!report.tree.diagnostics.is_empty(), "{end}");
    }
    // Change the declared length from four to two octets. The stereo
    // parameters are still physically available outside this record.
    let mut short = SURROUND.to_vec();
    short[6] = 0x44;
    let malformed = AudioSpecificConfig::inspect_slice(&short);
    assert!(malformed.parsed.is_err());
    let node = malformed.tree.find_by_path("bs_tree_config").unwrap();
    assert_eq!(node.status, NodeStatus::Invalid);
    assert_eq!(node.span.end, pos(71));
    assert!(malformed.tree.find_by_path("bs_quant_mode").is_none());
    let mut reserved = SURROUND.to_vec();
    reserved[8] = 0x3e;
    let report = AudioSpecificConfig::inspect_slice(&reserved);
    let asc = report.parsed.unwrap();
    assert_eq!(asc.output_channels(), None);
    assert_eq!(asc.to_bytes().unwrap().as_ref(), reserved);
    assert_eq!(
        report
            .tree
            .find_by_path("bs_tree_config")
            .unwrap()
            .value_info()
            .unwrap()
            .status,
        ValueStatus::Reserved
    );
}

fn eld_mut(asc: &mut AudioSpecificConfig) -> &mut ELDSpecificConfig {
    let SpecificConfig::ELD(eld) = &mut asc.specific_config else {
        panic!("expected ELD")
    };
    eld
}

fn assert_coverage(tree: &wire_codec::SyntaxTree) {
    let scope = tree.find_by_path("specific_config").unwrap();
    let mut next = vec![None; tree.nodes.len()];
    for node in &tree.nodes {
        if node.id == scope.id
            || node.span.start < scope.span.start
            || node.span.end > scope.span.end
        {
            continue;
        }
        let Some(parent) = node.parent else { continue };
        let i = parent.0 as usize;
        let boundary = tree.nodes[i].span;
        if boundary.start < scope.span.start || boundary.end > scope.span.end {
            continue;
        }
        assert_eq!(node.status, NodeStatus::Ok);
        assert_eq!(
            node.span.start,
            next[i].unwrap_or(boundary.start),
            "{}",
            tree.node_path(node.id)
        );
        assert!(node.span.end <= boundary.end);
        next[i] = Some(node.span.end);
    }
    for (node, end) in tree.nodes.iter().zip(next) {
        if let Some(end) = end {
            assert_eq!(node.span.end, end, "{}", tree.node_path(node.id));
        }
    }
}

#[test]
fn sbr_header_count_follows_coded_elements_and_writes_atomically() {
    use tokio_util::bytes::BytesMut;
    use wire_codec::{BitWrite, ByteWriter, MsbBitWriter, WireEncode};
    for (layout, headers) in [
        (1, 1),
        (2, 1),
        (3, 2),
        (4, 3),
        (5, 3),
        (6, 3),
        (7, 4),
        (11, 4),
        (12, 4),
        (14, 4),
    ] {
        let mut w = MsbBitWriter::with_capacity(16);
        for (width, value) in [(5, 31), (6, 7), (4, 3), (4, layout), (5, 1), (2, 0)] {
            w.write_bits(width, value).unwrap();
        }
        for _ in 0..headers {
            w.write_bits(16, 0xd380).unwrap();
        }
        w.write_bits(6, 0).unwrap();
        let bytes = w.into_bytes();
        let report = AudioSpecificConfig::inspect_bytes(bytes.clone());
        let mut asc = report.parsed.unwrap();
        assert_coverage(&report.tree);
        let sbr = eld(&asc).ld_sbr.as_ref().unwrap();
        assert_eq!(sbr.ld_sbr_header.len(), headers);
        assert!(
            sbr.ld_sbr_header
                .iter()
                .all(|h| h.bs_start_freq == 10 && h.bs_stop_freq == 7)
        );
        assert_eq!(asc.to_bytes().unwrap(), bytes);
        eld_mut(&mut asc)
            .ld_sbr
            .as_mut()
            .unwrap()
            .ld_sbr_header
            .pop();
        let mut out = BytesMut::from(&b"prefix"[..]);
        assert!(asc.encode(&mut ByteWriter::new(&mut out)).is_err());
        assert_eq!(out.as_ref(), b"prefix");
    }
}

#[test]
fn unaligned_extensions_roundtrip_at_both_length_escapes() {
    use std::collections::VecDeque;
    use wire_codec::ByteReader;
    let mut asc = AudioSpecificConfig::parse(SBR).unwrap();
    for length in [0, 14, 15, 269, 270, 279] {
        eld_mut(&mut asc).eld_ext_data = vec![
            EldExtData::Reserved {
                code: 13,
                data: ExtensionBytes {
                    other_byte: vec![0xa5; length],
                },
            },
            EldExtData::Saoc(ExtensionBytes {
                other_byte: vec![0xf3, 0xc6],
            }),
        ];
        let bytes = asc.to_bytes().unwrap();
        let report = AudioSpecificConfig::inspect_bytes(bytes.clone());
        assert_coverage(&report.tree);
        let parsed = report.parsed.unwrap();
        assert_eq!(eld(&parsed), eld(&asc));
        assert_eq!(parsed.to_bytes().unwrap(), bytes);
        let ty = report
            .tree
            .find_by_path("eld_extension[0].eld_ext_type")
            .unwrap();
        assert_eq!(ty.span.start, pos(42));
        assert_eq!(ty.value_info().unwrap().status, ValueStatus::Reserved);
        assert_eq!(
            report.tree.find_by_path("eld_ext_len_add").is_some(),
            length >= 15
        );
        assert_eq!(
            report.tree.find_by_path("eld_ext_len_add_add").is_some(),
            length >= 270
        );
        let mut split = VecDeque::with_capacity(bytes.len());
        split.resize(bytes.len() - 3, 0);
        split.extend(&bytes[..3]);
        split.drain(..bytes.len() - 3);
        split.extend(&bytes[3..]);
        let parsed = AudioSpecificConfig::decode(&mut ByteReader::new(split)).unwrap();
        assert_eq!(eld(&parsed), eld(&asc));
    }
    eld_mut(&mut asc).eld_ext_data = vec![EldExtData::Reserved {
        code: 3,
        data: ExtensionBytes {
            other_byte: vec![0],
        },
    }];
    assert!(asc.to_bytes().is_err());
    eld_mut(&mut asc).eld_ext_data = vec![EldExtData::Reserved {
        code: 14,
        data: ExtensionBytes {
            other_byte: vec![0; MAX_LENGTH + 1],
        },
    }];
    assert!(asc.to_bytes().is_err());
    let mut data = vec![0xf8, 0xe6, 0x40];
    data.extend(std::iter::repeat_n(0xe0, MAX_EXTENSIONS + 1));
    data.push(0);
    let error = AudioSpecificConfig::decode_exact(data.as_slice()).unwrap_err();
    assert_eq!(
        AudioSpecificConfig::inspect_slice(&data)
            .parsed
            .unwrap_err()
            .to_string(),
        error.to_string()
    );
}

#[test]
fn downscale_rates_have_exact_durations_and_reject_inconsistent_lengths() {
    for (bytes, rate, samples) in [
        (&[0xf8, 0xe6, 0x40, 0x31, 0x60, 0][..], 24_000, 256),
        (&[0xf8, 0xe6, 0x50, 0x31, 0x80, 0], 16_000, 160),
        (
            &[0xf8, 0xe6, 0x50, 0x34, 0xf0, 0x05, 0xdc, 0, 0],
            24_000,
            240,
        ),
    ] {
        let report = AudioSpecificConfig::inspect_slice(bytes);
        let asc = report.parsed.unwrap();
        assert_eq!(asc.output_sample_rate(), Some(rate));
        assert_eq!(asc.output_samples_per_frame(), Some(samples));
        assert_eq!(asc.to_bytes().unwrap().as_ref(), bytes);
        assert_coverage(&report.tree);
    }
    for (byte, field) in [
        (0x61, "fill_nibble"),
        (0xf0, "downscaled_sampling_frequency_index"),
    ] {
        let data = [0xf8, 0xe6, 0x40, 0x31, byte, 0];
        let report = AudioSpecificConfig::inspect_slice(&data);
        assert!(report.parsed.is_err());
        assert_eq!(
            report.tree.find_by_path(field).unwrap().status,
            NodeStatus::Invalid
        );
    }
}

#[test]
fn mismatched_downmix_or_clock_never_substitutes_the_core_layout() {
    for (index, byte) in [(2, 0x41), (7, 0x8f)] {
        let mut data = SURROUND.to_vec();
        data[index] = byte;
        let asc = AudioSpecificConfig::parse(&data).unwrap();
        assert_eq!(asc.output_sample_rate(), Some(48_000));
        assert_eq!(asc.output_channels(), None);
        assert_eq!(asc.to_bytes().unwrap().as_ref(), data);
    }
}

#[test]
fn invalid_spatial_fields_keep_the_same_failure_position_and_prefix() {
    for (tail, key, start, end) in [
        ([0x0e, 0x10, 0], "bs_freq_res", 64, 67),
        ([0x2f, 0x90, 0], "bs_quant_mode", 71, 73),
        ([0x2e, 0x16, 0], "bs_temp_shape_config", 77, 79),
        ([0x2e, 0x11, 0x80], "bs_decorr_config", 79, 81),
    ] {
        let mut data = SURROUND.to_vec();
        data[8..11].copy_from_slice(&tail);
        let report = AudioSpecificConfig::inspect_slice(&data);
        let error = AudioSpecificConfig::decode_exact(data.as_slice()).unwrap_err();
        assert_eq!(report.parsed.unwrap_err().to_string(), error.to_string());
        let node = report.tree.find_by_path(key).unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!((node.span.start, node.span.end), (pos(start), pos(end)));
        assert!(report.tree.find_by_path("bs_frame_length").is_some());
        assert!(report.tree.find_by_path("ep_config_val").is_none());
    }
}
