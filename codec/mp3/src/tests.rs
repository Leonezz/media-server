use std::collections::VecDeque;

use bytes::{Buf, Bytes};
use wire_codec::{
    BitHit, BitPos, ByteReader, FieldRole, NodeStatus, SyntaxTree, SyntaxValue, WireCodecError,
    WireDecode, WireEncode, WireFrame, WireInspect,
};
use yams_diagnostics::Diagnostic;

use crate::{
    BlockType, ChannelMode, Mp3Config, Mp3Error, Mp3Frame, Mp3Header, MpegVersion, Window,
};

// MPEG-2, 8 kb/s at 24 kHz, mono. Includes a CRC word, a switched short
// window and a 255-byte back-pointer. The ADU spans earlier frames.
const LSF: [u8; 24] = [
    0xff, 0xf2, 0x14, 0xc4, 0x12, 0x34, 0xff, 0x80, 0xf8, 0x13, 0x32, 0x47, 0xa2, 0x1c, 0xde, 0xa1,
    0x12, 0x23, 0x34, 0x45, 0x56, 0x67, 0x78, 0x89,
];

fn stereo() -> Bytes {
    let mut frame = vec![0; 480];
    frame[..4].copy_from_slice(&[0xff, 0xfb, 0xa4, 0x74]);
    frame[4..7].copy_from_slice(&[0xff, 0x8a, 0x50]);
    frame.into()
}

pub(crate) fn check_coverage(tree: &SyntaxTree, len: usize) {
    assert!(tree.diagnostics.is_empty());
    assert_eq!(tree.root().unwrap().span.byte_range(), 0..len);
    for parent in &tree.nodes {
        assert_eq!(parent.status, NodeStatus::Ok);
        let mut pos = parent.span.start;
        let mut visited = false;
        for child in tree.nodes.iter().filter(|n| n.parent == Some(parent.id)) {
            if child.role() == FieldRole::Computed {
                assert_eq!(child.span.effective_bits, 0);
                continue;
            }
            assert_eq!(child.span.start, pos, "{}", child.name());
            assert!(child.span.end <= parent.span.end);
            pos = child.span.end;
            visited = true;
        }
        if visited {
            assert_eq!(pos, parent.span.end, "{}", parent.name());
        }
    }
}

#[test]
fn mpeg1_side_information_and_frame_boundaries() {
    let raw = stereo();
    let report = Mp3Frame::inspect_bytes(raw.clone());
    let frame = report.parsed.unwrap();
    assert_eq!(frame, Mp3Frame::decode_exact(raw.clone()).unwrap());
    assert_eq!(frame.header.bitrate_bps(), 160_000);
    assert!(frame.header.mid_side_stereo() && frame.header.intensity_stereo());
    assert_eq!(
        frame.config(),
        Mp3Config::try_new(MpegVersion::Mpeg1, 48_000, 2).unwrap()
    );
    assert_eq!(frame.config().samples_per_frame(), 1152);
    assert_eq!(frame.side_info.main_data_begin, 511);
    assert_eq!(
        frame.side_info.scalefactor_reuse[1],
        Some([false, true, false, true])
    );
    assert_eq!(frame.main_data_and_ancillary.as_ptr(), raw[36..].as_ptr());
    assert_eq!(frame.crc, None);
    check_coverage(&report.tree, raw.len());
    let main = report.tree.find_by_path("main_data").unwrap();
    assert_eq!(main.parent, Some(report.tree.root().unwrap().id));
    assert_eq!(main.desc, Mp3Frame::F.main_data.descriptor());
    assert_eq!(main.span.byte_range(), 36..480);
    let physical = report
        .tree
        .find_by_path("main_data.main_data_and_ancillary")
        .unwrap();
    assert_eq!(physical.parent, Some(main.id));
    assert_eq!(physical.span, main.span);
    assert_eq!(
        &raw[physical.span.byte_range()],
        frame.main_data_and_ancillary.as_ref()
    );
    assert_eq!(
        report.tree.node_at_bit(BitPos::new(36, 0)),
        BitHit::Node(physical.id)
    );
    for (name, start, end, value) in [
        ("header.syncword", 0, 11, 0x7ff),
        ("header.version", 11, 13, 3),
        ("header.layer", 13, 15, 1),
        ("header.bitrate_index", 16, 20, 10),
        ("header.sampling_frequency_index", 20, 22, 1),
        ("side_info.main_data_begin", 32, 41, 511),
        ("side_info.granule[0].channel[0].part2_3_length", 52, 64, 0),
        (
            "side_info.granule[1].channel[1].part2_3_length",
            229,
            241,
            0,
        ),
    ] {
        let node = report.tree.find_by_path(name).unwrap();
        assert_eq!(node.value, SyntaxValue::UInt(value), "{name}");
        assert_eq!(node.span.start.to_wire_bits(), start);
        assert_eq!(node.span.end.to_wire_bits(), end);
        assert_eq!(
            report.tree.node_at_bit(node.span.start),
            BitHit::Node(node.id)
        );
    }
    let bitrate = report.tree.find_by_path("header.bitrate").unwrap();
    assert_eq!(bitrate.value, SyntaxValue::UInt(160_000));
    let scfsi = report
        .tree
        .find_by_path("side_info.scfsi[1].band_group[3].reuse")
        .unwrap();
    assert_eq!(scfsi.value, SyntaxValue::Bool(true));
    assert_eq!(scfsi.span.start.to_wire_bits(), 51);
    assert!(
        report
            .tree
            .find_by_path("side_info.granule[1].channel[0].region1_count")
            .is_some()
    );
}

#[test]
fn low_sampling_frequency_has_one_granule_and_no_scfsi_or_preflag() {
    let report = Mp3Frame::inspect_slice(&LSF);
    let frame = report.parsed.unwrap();
    assert_eq!(frame, Mp3Frame::decode_exact(&LSF[..]).unwrap());
    assert_eq!(frame.header.version, MpegVersion::Mpeg2);
    assert_eq!(frame.header.channel_mode, ChannelMode::Mono);
    assert_eq!(frame.config().sample_rate(), 24_000);
    assert_eq!(frame.config().samples_per_frame(), 576);
    assert_eq!(frame.side_info.main_data_begin, 255);
    assert_eq!(frame.crc, Some(0x1234));
    let channel = frame.side_info.granules[0][0].unwrap();
    assert_eq!(channel.part2_3_length, 31);
    assert_eq!(channel.global_gain, 204);
    assert_eq!(channel.scalefac_compress, 291);
    assert_eq!(channel.preflag, None);
    assert_eq!(
        channel.window,
        Window::Switched {
            block_type: BlockType::Short,
            mixed_block_flag: true,
            table_select: [2, 3],
            subblock_gain: [4, 6, 7],
        }
    );
    check_coverage(&report.tree, LSF.len());
    let payload = report
        .tree
        .find_by_path("main_data.main_data_and_ancillary")
        .unwrap();
    assert_eq!(payload.span.byte_range(), 15..24);
    assert_eq!(
        &LSF[payload.span.byte_range()],
        frame.main_data_and_ancillary.as_ref()
    );
    let crc = report.tree.find_by_path("crc").unwrap();
    assert_eq!(&LSF[crc.span.byte_range()], &[0x12, 0x34]);
    for name in ["scfsi", "preflag", "region0_count", "side_info.granule[1]"] {
        assert!(report.tree.find_by_path(name).is_none(), "{name}");
    }
    let gain = report
        .tree
        .find_by_path("side_info.granule[0].channel[0].subblock_gain[2].gain")
        .unwrap();
    assert_eq!(gain.value, SyntaxValue::UInt(7));
    assert_eq!(gain.span.start, BitPos::new(14, 3));
    assert_eq!(
        report.tree.node_at_bit(BitPos::new(14, 5)),
        BitHit::Node(gain.id)
    );
}

#[test]
fn all_rates_bitrates_and_padding_preserve_decoder_identity_and_header_bytes() {
    for (version, rates, samples) in [
        (MpegVersion::Mpeg1, [44_100, 48_000, 32_000], 1152),
        (MpegVersion::Mpeg2, [22_050, 24_000, 16_000], 576),
        (MpegVersion::Mpeg25, [11_025, 12_000, 8_000], 576),
    ] {
        for (index, rate) in rates.into_iter().enumerate() {
            for bitrate in 1..=14 {
                for padding in [0, 1] {
                    for mode in [0, 0x74, 0x80, 0xc0] {
                        let raw = [
                            0xff,
                            0xe2 | (version as u8) << 3 | padding,
                            bitrate << 4 | (index as u8) << 2 | padding << 1,
                            mode,
                        ];
                        let header = Mp3Header::decode_exact(&raw[..]).unwrap();
                        let encoded = header.encode_to_bytes().unwrap();
                        assert_eq!(&encoded[..], &raw);
                        let report = Mp3Header::inspect_bytes(encoded);
                        assert_eq!(report.parsed.unwrap(), header);
                        assert_eq!(header.config().samples_per_frame(), samples);
                        let channels = if mode == 0xc0 { 1 } else { 2 };
                        assert_eq!(
                            header.config(),
                            Mp3Config::try_new(version, rate, channels).unwrap()
                        );
                        let mut frame = vec![0; header.frame_len()];
                        frame[..4].copy_from_slice(&raw);
                        let parsed = Mp3Frame::decode_exact(frame.as_slice()).unwrap();
                        assert_eq!(parsed.config(), header.config());
                        assert_eq!(parsed.crc.is_some(), padding == 0);
                    }
                }
            }
        }
    }
    assert!(matches!(
        Mp3Config::try_new(MpegVersion::Mpeg1, 8000, 2),
        Err(Mp3Error::InvalidSampleRate { .. })
    ));
    assert!(matches!(
        Mp3Config::try_new(MpegVersion::Mpeg25, 8000, 6),
        Err(Mp3Error::InvalidChannels(6))
    ));
}

#[test]
fn a_partial_stream_waits_for_header_bits_but_rejects_invalid_fields() {
    for raw in [stereo(), Bytes::from_static(&LSF)] {
        for len in 0..Mp3Header::LEN {
            assert_eq!(Mp3Frame::peek_frame_len(&raw[..len]).unwrap(), None);
        }
        for len in [Mp3Header::LEN, raw.len()] {
            assert_eq!(
                Mp3Frame::peek_frame_len(&raw[..len]).unwrap(),
                Some(raw.len())
            );
        }
    }
    assert!(matches!(
        Mp3Frame::peek_frame_len(&[0xff, 0xf5]),
        Err(Mp3Error::UnsupportedLayer(2))
    ));
    assert!(matches!(
        Mp3Frame::peek_frame_len(&[0xff, 0xfb, 0]),
        Err(Mp3Error::UnsupportedFreeFormat)
    ));
}

#[test]
fn split_input_trailing_bytes_and_prefix_remainder() {
    let a = stereo();
    let b = Bytes::from_static(&LSF);
    let raw = Bytes::from([&a[..], &b[..]].concat());
    let (report, rest) = Mp3Frame::inspect_prefix(raw.clone());
    let (frame, suffix) = Mp3Frame::decode_prefix(raw.clone()).unwrap();
    assert_eq!(report.parsed.unwrap(), frame);
    assert_eq!(suffix, b);
    assert_eq!(rest, b);
    assert_eq!(report.tree.root().unwrap().span.byte_range(), 0..a.len());
    for result in [
        Mp3Frame::decode_exact(raw.clone()),
        Mp3Frame::inspect_bytes(raw.clone()).parsed,
    ] {
        assert!(matches!(
            result,
            Err(Mp3Error::Wire(WireCodecError::TrailingBytes(24)))
        ));
    }
    for split in 0..=a.len() {
        let mut buf = VecDeque::with_capacity(raw.len());
        for &byte in raw[..split].iter().rev() {
            buf.push_front(byte);
        }
        buf.extend(&raw[split..]);
        let (value, mut suffix) = Mp3Frame::decode_prefix(buf).unwrap();
        assert_eq!(value, frame);
        assert_eq!(suffix.copy_to_bytes(suffix.remaining()), b);
    }
}

#[test]
fn truncation_matches_production_at_every_boundary() {
    for raw in [Bytes::from_static(&LSF), stereo()] {
        for len in 0..raw.len() {
            let input = raw.slice(..len);
            let mut reader = ByteReader::new(input.clone());
            let plain = Mp3Frame::decode(&mut reader);
            let (report, rest) = Mp3Frame::inspect_prefix(input);
            assert_eq!(rest, reader.into_inner(), "{len}");
            for result in [plain, report.parsed] {
                assert!(
                    matches!(
                        result,
                        Err(Mp3Error::Wire(WireCodecError::UnexpectedEof { .. }))
                    ),
                    "{len}"
                );
            }
            let [diagnostic] = report.tree.diagnostics.as_slice() else {
                panic!("bad diagnostics at {len}")
            };
            let node = report.tree.get(diagnostic.node_id).unwrap();
            assert_eq!(node.status, NodeStatus::Truncated);
            assert_eq!(diagnostic.span.end, BitPos::from_byte(len));
            assert_eq!(node.span, diagnostic.span);
            if len >= 4 {
                assert_eq!(
                    report.tree.find_by_path("header.layer").unwrap().value,
                    SyntaxValue::UInt(1)
                );
            }
        }
    }
}

#[test]
fn malformed_fields_have_precise_reasons_and_spans() {
    for (offset, value, path, code) in [
        (0, 0x7f, "header.syncword", "mp3.sync"),
        (1, 0xea, "header.version", "mp3.reserved_version"),
        (1, 0xf0, "header.layer", "mp3.reserved_layer"),
        (1, 0xf4, "header.layer", "mp3.unsupported_layer"),
        (1, 0xf6, "header.layer", "mp3.unsupported_layer"),
        (2, 0x04, "header.bitrate_index", "mp3.free_format"),
        (2, 0xf4, "header.bitrate_index", "mp3.bitrate_index"),
        (
            2,
            0x1c,
            "header.sampling_frequency_index",
            "mp3.sampling_frequency_index",
        ),
        (3, 0xc6, "header.emphasis", "mp3.emphasis"),
        (
            7,
            0xff,
            "side_info.granule[0].channel[0].part2_3_length",
            "mp3.main_data_overflow",
        ),
        (
            8,
            0xff,
            "side_info.granule[0].channel[0].big_values",
            "mp3.big_values",
        ),
        (
            12,
            0x22,
            "side_info.granule[0].channel[0].block_type",
            "mp3.block_type",
        ),
    ] {
        let mut raw = LSF;
        raw[offset] = value;
        let mut reader = ByteReader::new(&raw[..]);
        let plain = Mp3Frame::decode(&mut reader).unwrap_err();
        let (report, suffix) = Mp3Frame::inspect_prefix(Bytes::copy_from_slice(&raw));
        let traced = report.parsed.unwrap_err();
        assert_eq!(plain.diagnostic().unwrap().code(), code, "{path}");
        assert_eq!(plain.diagnostic(), traced.diagnostic());
        assert_eq!(reader.remaining(), suffix.len());
        let node = report.tree.find_by_path(path).unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(report.tree.diagnostics[0].node_id, node.id);
        assert_eq!(report.tree.diagnostics[0].span, node.span);
    }
}

#[test]
fn protected_header_and_side_information_are_checked_without_hiding_damaged_frames() {
    // Protected prefixes from LAME -t -p at 128 kb/s (44.1 kHz stereo)
    // and 32 kb/s (22.05 kHz mono). The main-data area is not protected.
    let stereo = [
        0xff, 0xfa, 0x90, 0x64, 0x81, 0x6a, 0, 0, 2, 14, 7, 208, 213, 60, 32, 8, 0, 0, 13, 32, 160,
        0, 1, 12, 148, 211, 57, 89, 198, 128, 0, 0, 0, 52, 131, 0, 0, 0,
    ];
    let mono = [
        0xff, 0xf2, 0x40, 0xc4, 0x07, 0xef, 0, 18, 64, 70, 124, 95, 88, 24, 0,
    ];
    for (prefix, len) in [(&stereo[..], 417), (&mono[..], 104)] {
        let mut raw = prefix.to_vec();
        raw.resize(len, 0);
        for flip in [
            None,
            Some(3),
            Some(4),
            Some(6),
            Some(prefix.len() - 1),
            Some(prefix.len()),
        ] {
            let mut input = raw.clone();
            if let Some(i) = flip {
                input[i] ^= 0x08;
            }
            let good = flip.is_none_or(|i| i >= prefix.len());
            let parsed = Mp3Frame::decode_exact(input.as_slice()).unwrap();
            let mut split = VecDeque::with_capacity(len);
            split.push_front(input[0]);
            split.extend(&input[1..]);
            assert_eq!(Mp3Frame::decode_exact(split).unwrap(), parsed);
            let report = Mp3Frame::inspect_slice(&input);
            assert_eq!(report.parsed.unwrap(), parsed);
            check_coverage(&report.tree, len);
            let crc = report.tree.find_by_path("crc_valid").unwrap();
            assert_eq!(crc.value, SyntaxValue::Bool(good));
            assert_eq!(crc.span.effective_bits, 0);
            if good {
                parsed.validate_crc().unwrap();
            } else {
                assert!(
                    matches!(parsed.validate_crc(), Err(Mp3Error::Crc {expected,actual}) if expected != actual)
                );
                #[cfg(feature = "decode")]
                {
                    use crate::decode::{DecodeError, Decoder};
                    let mut d = Decoder::new();
                    assert!(matches!(
                        d.prime(&parsed),
                        Err(DecodeError::Integrity(Mp3Error::Crc { .. }))
                    ));
                    assert!(matches!(
                        d.decode(&parsed),
                        Err(DecodeError::Integrity(Mp3Error::Crc { .. }))
                    ));
                }
            }
        }
    }
}

#[test]
fn layer_and_huffman_selectors_resolve_independently_of_decoder_support() {
    use wire_codec::ValueStatus;

    for (second, label, status) in [
        (0xf9, "Reserved", ValueStatus::Reserved),
        (0xfb, "Layer III", ValueStatus::Assigned),
        (0xfd, "Layer II", ValueStatus::Assigned),
        (0xff, "Layer I", ValueStatus::Assigned),
    ] {
        let report = Mp3Header::inspect_slice(&[0xff, second, 0x94, 0]);
        assert_eq!(report.parsed.is_ok(), second == 0xfb);
        let layer = report.tree.find_by_path("header.layer").unwrap();
        let info = layer.value_info().unwrap();
        assert_eq!((info.label, info.status), (label, status));
    }

    for (index, label, status) in [
        (0, "Table 0", ValueStatus::Assigned),
        (2, "Table 2", ValueStatus::Assigned),
        (4, "Reserved", ValueStatus::Reserved),
        (14, "Reserved", ValueStatus::Reserved),
        (31, "Table 31", ValueStatus::Assigned),
    ] {
        // This LSF frame's first table_select occupies bits 99 through 103.
        let mut bytes = LSF;
        bytes[12] = (bytes[12] & 0xe0) | index;
        let report = Mp3Frame::inspect_slice(&bytes);
        assert!(report.parsed.is_ok());
        let field = report
            .tree
            .find_by_path("side_info.granule[0].channel[0].table_select[0].index")
            .unwrap();
        assert_eq!(field.span.start.to_wire_bits(), 99);
        assert_eq!(field.value, SyntaxValue::UInt(index.into()));
        let info = field.value_info().unwrap();
        assert_eq!((info.label, info.status), (label, status));
        let table = field.desc.semantics.values.unwrap();
        assert_eq!(table.refs[0].clause, Some("Table B.7"));
        assert!(table.lookup(32).is_none());
    }

    for (flags, scale, quad) in [(0, "Half step", "Table A"), (3, "Full step", "Table B")] {
        let mut bytes = LSF;
        bytes[14] = (bytes[14] & !3) | flags;
        let report = Mp3Frame::inspect_slice(&bytes);
        assert!(report.parsed.is_ok());
        for (path, label) in [("scalefac_scale", scale), ("count1table_select", quad)] {
            assert_eq!(
                report
                    .tree
                    .find_by_path(path)
                    .unwrap()
                    .value_info()
                    .unwrap()
                    .label,
                label
            );
        }
    }
}

#[test]
fn identical_rate_indices_depend_on_the_mpeg_version() {
    use wire_codec::ValueDomain;

    for (second, bitrate, rate) in [
        (0xfb, 128_000, 48_000),
        (0xf3, 80_000, 24_000),
        (0xe3, 80_000, 12_000),
    ] {
        let report = Mp3Header::inspect_slice(&[0xff, second, 0x94, 0]);
        assert!(report.parsed.is_ok());
        for (path, index) in [("bitrate_index", 9), ("sampling_frequency_index", 1)] {
            let field = report.tree.find_by_path(path).unwrap();
            assert_eq!(field.value, SyntaxValue::UInt(index));
            assert_eq!(field.desc.semantics.domain, Some(ValueDomain::Contextual));
            assert!(field.value_info().is_none());
        }
        for (path, quantity) in [("bitrate", bitrate), ("sample_rate", rate)] {
            let field = report.tree.find_by_path(path).unwrap();
            assert_eq!(field.value, SyntaxValue::UInt(quantity));
            assert_eq!(field.desc.semantics.domain, Some(ValueDomain::Numeric));
        }
    }
}

#[test]
fn semantics_distinguish_mpeg1_mpeg2_lsf_and_mpeg25_with_computed_values() {
    use wire_codec::{InspectLabel, InspectValues, RefOrigin, ValueStatus};

    use crate::{Emphasis, GranuleChannel, SideInfo};

    for schema in [
        &Mp3Header::SCHEMA,
        &Mp3Frame::SCHEMA,
        &SideInfo::SCHEMA,
        &GranuleChannel::SCHEMA,
    ] {
        let root_summary = schema.root.descriptor().semantics.summary.unwrap();
        assert!(!root_summary.is_empty() && !root_summary.contains('§'));
        for item in schema.items {
            let summary = item.semantics.summary.unwrap_or_else(|| {
                panic!("missing summary for {}", item.key);
            });
            assert!(
                !summary.is_empty() && !summary.contains('§'),
                "{}",
                item.key
            );
            assert_eq!(
                item.resolve(None).refs().next().is_none(),
                item.semantics.citation_policy == wire_codec::CitationPolicy::Local,
                "{}",
                item.key
            );
        }
    }

    // MPEG-1 vs MPEG-2 LSF vs non-standard MPEG-2.5 value-table provenance.
    let v1 = MpegVersion::Mpeg1.value_info().unwrap();
    assert_eq!(v1.status, ValueStatus::Assigned);
    assert_eq!(v1.refs.len(), 1);
    assert_eq!(v1.refs[0].spec, &media_standards::ISO_11172_3_1993);
    assert_eq!(v1.refs[0].clause, Some("2.4.2.3"));

    let v2 = MpegVersion::Mpeg2.value_info().unwrap();
    assert_eq!(v2.status, ValueStatus::Assigned);
    assert_eq!(v2.refs.len(), 1);
    assert_eq!(v2.refs[0].spec, &media_standards::ISO_13818_3_1998);
    assert_eq!(v2.refs[0].clause, Some("2.4.2.3"));

    let v25 = MpegVersion::Mpeg25.value_info().unwrap();
    assert_eq!(v25.status, ValueStatus::Private);
    assert!(v25.refs.is_empty());
    assert!(MpegVersion::TABLE.refs.is_empty());

    // Independent MPEG-2.5 (8 kHz, 8 kbit/s, mono, 72-byte frame) header check.
    let mut mpeg25_frame = [0u8; 72];
    mpeg25_frame[..4].copy_from_slice(&[0xff, 0xe3, 0x18, 0xc4]);
    let report25 = Mp3Frame::inspect_slice(&mpeg25_frame);
    assert_eq!(
        report25.parsed.unwrap(),
        Mp3Frame::decode_exact(&mpeg25_frame[..]).unwrap()
    );
    check_coverage(&report25.tree, 72);
    let ver25 = report25.tree.find_by_path("header.version").unwrap();
    assert_eq!(ver25.value_info(), Some(v25));
    assert!(
        !ver25
            .semantics()
            .sources()
            .any(|(origin, _)| matches!(origin, RefOrigin::Value | RefOrigin::Table))
    );
    for (path, expected, unit) in [
        ("header.bitrate", 8_000, "bit/s"),
        ("header.sample_rate", 8_000, "Hz"),
        ("header.samples_per_frame", 576, "samples"),
        ("header.frame_length", 72, "bytes"),
    ] {
        let node = report25.tree.find_by_path(path).unwrap();
        assert_eq!(node.role(), FieldRole::Computed);
        assert_eq!(node.span.effective_bits, 0);
        assert_eq!(node.value, SyntaxValue::UInt(expected));
        assert_eq!(node.desc.unit, Some(unit));
    }

    // MPEG-2 LSF with CRC and switched block_type value-table resolution.
    let lsf_report = Mp3Frame::inspect_slice(&LSF);
    assert_eq!(
        lsf_report.parsed.unwrap(),
        Mp3Frame::decode_exact(&LSF[..]).unwrap()
    );
    assert_eq!(
        lsf_report
            .tree
            .find_by_path("header.version")
            .unwrap()
            .value_info(),
        Some(v2)
    );
    assert_eq!(
        lsf_report
            .tree
            .find_by_path("header.channel_mode")
            .unwrap()
            .value_info(),
        ChannelMode::Mono.value_info()
    );
    assert_eq!(
        lsf_report
            .tree
            .find_by_path("header.emphasis")
            .unwrap()
            .value_info(),
        Emphasis::None.value_info()
    );
    assert_eq!(
        lsf_report
            .tree
            .find_by_path("side_info.granule[0].channel[0].block_type")
            .unwrap()
            .value_info(),
        BlockType::Short.value_info()
    );
    let crc_valid = lsf_report.tree.find_by_path("crc_valid").unwrap();
    assert_eq!(crc_valid.role(), FieldRole::Computed);
    assert_eq!(crc_valid.span.effective_bits, 0);
    assert!(
        crc_valid
            .semantics()
            .refs()
            .any(|r| r.spec == &media_standards::ISO_13818_3_1998 && r.clause == Some("2.4.2.4"))
    );
    assert!(
        lsf_report
            .tree
            .find_by_path("side_info.granule[0].channel[0].scalefac_compress")
            .unwrap()
            .semantics()
            .refs()
            .any(|r| r.spec == &media_standards::ISO_13818_3_1998 && r.clause == Some("2.4.3.2"))
    );
}
