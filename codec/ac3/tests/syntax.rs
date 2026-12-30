#[path = "syntax/eac3.rs"]
mod eac3;

use std::collections::VecDeque;

use bytes::Bytes;
use codec_ac3::{Ac3Config, Ac3Error, Ac3Frame};
use wire_codec::{
    BitHit, BitPos, BitWrite, ByteReader, MsbBitWriter, NodeStatus, SyntaxTree, SyntaxValue,
    WireCodecError, WireDecode, WireEncode, WireFrame, WireInspect,
};
use yams_diagnostics::Diagnostic;

// First 128 bytes of ffmpeg -f lavfi -i anullsrc=cl=mono:r=48000 -c:a ac3 -b:a 32k -f ac3 -
const MONO: &[u8; 128] = &[
    0x0b, 0x77, 0x96, 0xb9, 0x00, 0x40, 0x2f, 0x84, 0x29, 0x03, 0xfe, 0x75, 0x7c, 0xf9, 0xf3, 0xe7,
    0xcf, 0x9f, 0x3e, 0x7c, 0xf9, 0xf3, 0xe7, 0xcf, 0x9f, 0x3e, 0x7c, 0xf9, 0xf3, 0xe7, 0xcf, 0x8c,
    0xbf, 0xba, 0x90, 0x00, 0x00, 0x36, 0xb5, 0xad, 0x6b, 0x5a, 0xd6, 0xb5, 0xad, 0x6b, 0x5a, 0x94,
    0x00, 0x00, 0x00, 0xda, 0xd6, 0xb5, 0xad, 0x6b, 0x5a, 0xd6, 0xb5, 0xad, 0x6a, 0x50, 0x00, 0x00,
    0x03, 0x6b, 0x5a, 0xd6, 0xb5, 0xad, 0x6b, 0x5a, 0xd6, 0xb5, 0xa9, 0x40, 0x00, 0x00, 0x0d, 0xad,
    0x6b, 0x5a, 0xd6, 0xb5, 0xad, 0x6b, 0x5a, 0xd6, 0xa5, 0x00, 0x00, 0x00, 0x36, 0xb5, 0xad, 0x6b,
    0x5a, 0xd6, 0xb5, 0xad, 0x6b, 0x5a, 0x94, 0x00, 0x00, 0x00, 0xda, 0xd6, 0xb5, 0xad, 0x6b, 0x5a,
    0xd6, 0xb5, 0xad, 0x6a, 0x40, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0xb2, 0xb0,
];

fn coverage(tree: &SyntaxTree, bytes: usize) {
    assert!(tree.diagnostics.is_empty(), "{tree}");
    assert_eq!(tree.root().unwrap().span.wire_bits(), bytes as u64 * 8);
    for parent in &tree.nodes {
        let mut current = parent.span.start;
        let mut has_children = false;
        for child in tree.nodes.iter().filter(|n| n.parent == Some(parent.id)) {
            has_children = true;
            assert_eq!(child.span.start, current, "{child:?}");
            assert!(child.span.end <= parent.span.end, "{child:?}");
            current = child.span.end;
        }
        if has_children {
            assert_eq!(current, parent.span.end, "{parent:?}");
        }
    }
}

fn field(tree: &SyntaxTree, path: &str, start: usize, bits: u64, value: SyntaxValue) {
    let node = tree
        .find_by_path(path)
        .unwrap_or_else(|| panic!("{path}: {tree}"));
    assert_eq!(node.span.start, BitPos::from_total_bits(0, start), "{path}");
    assert_eq!(node.span.wire_bits(), bits, "{path}");
    assert_eq!(node.value, value, "{path}");
    assert_eq!(tree.node_at_bit(node.span.start), BitHit::Node(node.id));
}

fn truncated<T>(bytes: &[u8])
where
    T: WireDecode<Error = Ac3Error> + WireInspect<Error = Ac3Error> + std::fmt::Debug,
{
    for n in 0..bytes.len() {
        let input = Bytes::copy_from_slice(&bytes[..n]);
        let mut reader = ByteReader::from_bytes(input.clone());
        let plain = T::decode(&mut reader).unwrap_err();
        let (inspect, tail) = T::inspect_prefix(input.clone());
        let inspected = inspect.parsed.unwrap_err();
        assert_eq!(reader.into_inner(), tail, "at {n}");
        for err in [
            plain,
            inspected,
            T::decode_exact(input.clone()).unwrap_err(),
            T::inspect_bytes(input).parsed.unwrap_err(),
        ] {
            assert!(
                matches!(err, Ac3Error::Wire(WireCodecError::UnexpectedEof { .. })),
                "{err:?} at {n}"
            );
        }
        let diagnostic = &inspect.tree.diagnostics[0];
        let node = inspect.tree.get(diagnostic.node_id).unwrap();
        assert_eq!(
            node.status,
            NodeStatus::Truncated,
            "at {n}: {}",
            inspect.tree
        );
        assert_eq!(node.span, diagnostic.span);
        assert_eq!(
            node.span.end,
            BitPos::from_byte(n),
            "at {n}: {}",
            inspect.tree
        );
    }
}

#[test]
fn dac3_exact_bits_derived_layout_and_rejections() {
    // 48 kHz, bsid 8, bsmod 0, 3/2 + LFE, 320 kb/s.
    let raw = Bytes::from_static(&[0x10, 0x3d, 0xa0]);
    let report = Ac3Config::inspect_bytes(raw.clone());
    let cfg = report.parsed.unwrap();
    assert_eq!(cfg, Ac3Config::try_new(0, 8, 0, 7, true, 13).unwrap());
    assert_eq!(cfg.encode_to_bytes().unwrap(), raw);
    assert_eq!(Ac3Config::decode_exact(raw.clone()).unwrap(), cfg);
    assert_eq!(
        (cfg.sample_rate(), cfg.channels(), cfg.bit_rate()),
        (48_000, 6, 320_000)
    );
    coverage(&report.tree, 3);
    for (name, start, bits, value) in [
        ("fscod", 0, 2, 0),
        ("bsid", 2, 5, 8),
        ("bsmod", 7, 3, 0),
        ("acmod", 10, 3, 7),
        ("bit_rate_code", 14, 5, 13),
        ("reserved", 19, 5, 0),
    ] {
        field(&report.tree, name, start, bits, SyntaxValue::UInt(value));
    }
    field(&report.tree, "lfeon", 13, 1, SyntaxValue::Bool(true));
    truncated::<Ac3Config>(&[0x10, 0x3d, 0xa0]);
    let tail = Bytes::from_static(&[0x10, 0x3d, 0xa0, 0xff]);
    assert_eq!(
        Ac3Config::decode_prefix(tail.clone()).unwrap(),
        (cfg, tail.slice(3..))
    );
    assert_eq!(Ac3Config::inspect_prefix(tail.clone()).1, tail.slice(3..));
    assert!(matches!(
        Ac3Config::decode_exact(tail),
        Err(Ac3Error::Wire(WireCodecError::TrailingBytes(1)))
    ));
    for (raw, path) in [
        ([0xd0, 0x3d, 0xa0], "fscod"),
        ([0x20, 0x3d, 0xa0], "bsid"),
        ([0x10, 0x3e, 0x60], "bit_rate_code"),
        ([0x10, 0x3d, 0xa1], "reserved"),
    ] {
        let report = Ac3Config::inspect_slice(&raw);
        let plain = Ac3Config::decode_exact(&raw[..]).unwrap_err();
        assert_eq!(plain.diagnostic(), report.parsed.unwrap_err().diagnostic());
        let node = report.tree.find_by_path(path).unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(node.span, report.tree.diagnostics[0].span);
    }
}

#[test]
fn dac3_codes_are_resolved_only_from_complete_raw_bits() {
    use wire_codec::{ValueDomain, ValueStatus};

    let report = Ac3Config::inspect_slice(&[0x10, 0x3d, 0xa0]);
    assert!(report.parsed.is_ok());
    for (path, expected) in [
        ("fscod", "48 kHz"),
        ("bsid", "AC-3"),
        ("bsmod", "Complete main"),
        ("acmod", "3/2"),
        ("bit_rate_code", "320 kbit/s"),
    ] {
        let node = report.tree.find_by_path(path).unwrap();
        assert_eq!(node.value_info().unwrap().label, expected, "{path}");
    }
    assert_eq!(
        report
            .tree
            .find_by_path("reserved")
            .unwrap()
            .desc
            .semantics
            .domain,
        Some(ValueDomain::Reserved)
    );

    // Table 4.2 has no entry for bsmod 7 in dual mono.
    for (second, acmod, label) in [
        (0xc1, 0, None),
        (0xc9, 1, Some("Voice-over")),
        (0xd1, 2, Some("Karaoke")),
        (0xf9, 7, Some("Karaoke")),
    ] {
        let raw = [0x11, second, 0xc0];
        let service = Ac3Config::inspect_slice(&raw);
        let parsed = service.parsed.unwrap();
        assert_eq!(parsed, Ac3Config::decode_exact(&raw[..]).unwrap());
        assert_eq!(parsed.acmod(), acmod);
        assert_eq!(parsed.encode_to_bytes().unwrap().as_ref(), raw);
        field(&service.tree, "bsmod", 7, 3, SyntaxValue::UInt(7));
        let mode = service.tree.find_by_path("bsmod").unwrap();
        assert_eq!(mode.desc.key, "codec-ac3/ac3_specific_box@1.bsmod");
        assert_eq!(mode.value_info().map(|info| info.label), label);
    }

    let invalid = Ac3Config::inspect_slice(&[0xd0, 0x3d, 0xa0]);
    assert!(invalid.parsed.is_err());
    let fs = invalid.tree.find_by_path("fscod").unwrap();
    assert_eq!(fs.status, NodeStatus::Invalid);
    assert_eq!(fs.value_info().unwrap().status, ValueStatus::Reserved);

    let short = Ac3Config::inspect_slice(&[0x10, 0x3d]);
    assert!(short.parsed.is_err());
    let rate = short.tree.find_by_path("bit_rate_code").unwrap();
    assert_eq!(rate.status, NodeStatus::Truncated);
    assert!(rate.value_info().is_none());
    assert!(rate.desc.semantics.values.unwrap().lookup(19).is_none());
}

#[test]
fn configuration_identity_excludes_bitrate_and_service_but_preserves_layout() {
    for (acmod, count) in [2, 1, 2, 3, 3, 4, 4, 5].into_iter().enumerate() {
        let cfg = Ac3Config::try_new(1, 8, 0, acmod as u8, false, 12).unwrap();
        assert_eq!(cfg.channels(), count);
        let other = Ac3Config::try_new(1, 8, 7, acmod as u8, false, 17).unwrap();
        assert!(cfg.same_decoder_config(&other));
        assert_ne!(cfg, other);
        let lfe = Ac3Config::try_new(1, 8, 0, acmod as u8, true, 12).unwrap();
        assert_eq!(lfe.channels(), count + 1);
        assert!(!cfg.same_decoder_config(&lfe));
    }
    let dual = Ac3Config::try_new(0, 8, 0, 0, false, 12).unwrap();
    let stereo = Ac3Config::try_new(0, 8, 0, 2, false, 12).unwrap();
    assert!(!dual.same_decoder_config(&stereo));
    for (field, error) in [
        (
            "acmod",
            Ac3Config::try_new(0, 8, 0, 8, false, 0).unwrap_err(),
        ),
        (
            "bsmod",
            Ac3Config::try_new(0, 8, 8, 0, false, 0).unwrap_err(),
        ),
    ] {
        assert!(
            matches!(error, Ac3Error::InvalidField { field: f, value: 8, max: 7 } if f == field)
        );
    }
}

#[test]
fn ffmpeg_mono_frame_crc_boundaries_and_split_input() {
    let raw = Bytes::from_static(MONO);
    let report = Ac3Frame::inspect_bytes(raw.clone());
    let frame = report.parsed.unwrap();
    frame.validate_crc().unwrap();
    assert_eq!(
        frame.config(),
        Ac3Config::try_new(0, 8, 0, 1, false, 0).unwrap()
    );
    assert_eq!(
        (frame.frame_size(), frame.config().samples_per_frame()),
        (128, 1536)
    );
    assert_eq!(frame.bsi().primary.dialnorm, 31);
    assert!(frame.bsi().secondary.is_none());
    coverage(&report.tree, 128);
    let body = report.tree.find_by_path("body").unwrap();
    assert_eq!(body.parent, Some(report.tree.root().unwrap().id));
    assert_eq!(body.desc, Ac3Frame::F.body.descriptor());
    assert_eq!(body.span.byte_range(), 6..126);
    for (name, start, bits, value) in [
        ("syncword", 0, 16, 0x0b77),
        ("crc1", 16, 16, 0x96b9),
        ("fscod", 32, 2, 0),
        ("frmsizecod", 34, 6, 0),
        ("bsid", 40, 5, 8),
        ("bsmod", 45, 3, 0),
        ("acmod", 48, 3, 1),
        ("program[0].dialnorm", 52, 5, 31),
        ("crc2", 1008, 16, 0xb2b0),
    ] {
        field(&report.tree, name, start, bits, SyntaxValue::UInt(value));
    }
    assert_eq!(
        &raw[report.tree.find_by_path("crc1").unwrap().span.byte_range()],
        [0x96, 0xb9]
    );
    assert!(report.tree.find_by_path("dsurmod").is_none());
    assert_eq!(Ac3Frame::decode_exact(raw.clone()).unwrap(), frame);
    for n in 0..=raw.len() {
        let mut split = VecDeque::with_capacity(raw.len());
        split.resize(raw.len() - n, 0);
        split.extend(&raw[..n]);
        split.drain(..raw.len() - n);
        split.extend(&raw[n..]);
        assert_eq!(Ac3Frame::decode_exact(split).unwrap(), frame);
        assert_eq!(
            Ac3Frame::peek_frame_len(&raw[..n]).unwrap(),
            (n >= 6).then_some(128)
        );
    }
    truncated::<Ac3Frame>(MONO);
    let pair = Bytes::from([&raw[..], &raw].concat());
    assert_eq!(
        Ac3Frame::decode_prefix(pair.clone()).unwrap(),
        (frame, raw.clone())
    );
    let (inspected, tail) = Ac3Frame::inspect_prefix(pair.clone());
    assert_eq!(inspected.parsed.unwrap(), frame);
    assert_eq!(tail, raw);
    for error in [
        Ac3Frame::decode_exact(pair.clone()).unwrap_err(),
        Ac3Frame::inspect_bytes(pair).parsed.unwrap_err(),
    ] {
        assert!(matches!(
            error,
            Ac3Error::Wire(WireCodecError::TrailingBytes(128))
        ));
    }
    for (i, part) in [(2, 1), (79, 1), (80, 2), (127, 2)] {
        let mut corrupt = *MONO;
        corrupt[i] ^= 4;
        let report = Ac3Frame::inspect_slice(&corrupt);
        let error = report.parsed.unwrap().validate_crc().unwrap_err();
        assert!(matches!(error, Ac3Error::Crc { part: p, .. } if p == part));
        assert_eq!(error.diagnostic().unwrap().code(), "ac3.crc");
        assert_eq!(
            report.tree.find_by_path("crc2_valid").unwrap().value,
            SyntaxValue::Bool(false)
        );
    }
}

#[test]
fn invalid_fields_report_their_own_bits_including_eac3() {
    // FFmpeg E-AC-3 5.1(side), 48 kHz, 192 kb/s. E-AC-3's fifth byte
    // would be an invalid AC-3 frame size. Diagnose the codec first.
    let enhanced = [0x0b, 0x77, 0x01, 0x7f, 0x3f, 0x87];
    for error in [
        Ac3Frame::peek_frame_len(&enhanced).unwrap_err(),
        Ac3Frame::decode_exact(&enhanced[..]).unwrap_err(),
        Ac3Frame::inspect_slice(&enhanced).parsed.unwrap_err(),
    ] {
        assert!(matches!(error, Ac3Error::UnsupportedBsid(16)));
    }
    for (index, value, path) in [
        (0, 0, "syncword"),
        (4, 0xc0, "fscod"),
        (4, 38, "frmsizecod"),
        (5, 0x80, "bsid"),
    ] {
        let mut data = *MONO;
        data[index] = value;
        let plain = Ac3Frame::decode_exact(&data[..]).unwrap_err();
        let report = Ac3Frame::inspect_slice(&data);
        let err = report.parsed.unwrap_err();
        assert_eq!(err.diagnostic(), plain.diagnostic());
        let node = report.tree.find_by_path(path).unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(node.span, report.tree.diagnostics[0].span);
        if path == "bsid" {
            assert!(matches!(err, Ac3Error::UnsupportedBsid(16)));
        }
    }
    let mut data = *MONO;
    data[124..126].copy_from_slice(&[0xff, 0xfe]);
    let report = Ac3Frame::inspect_slice(&data);
    assert!(matches!(
        report.parsed,
        Err(Ac3Error::InvalidAuxLength { bits: 16383, .. })
    ));
    assert_eq!(
        report.tree.find_by_path("auxdatal").unwrap().status,
        NodeStatus::Invalid
    );
}

#[test]
fn dual_mono_optional_fields_and_alternate_bitstream_cover_all_bits() {
    for bsid in [6, 8] {
        let mut b = MsbBitWriter::new();
        b.write_bits(4, 0).unwrap(); // dual mono, no LFE
        for dial in [9, 23] {
            b.write_bits(5, dial).unwrap();
            b.write_bit(true);
            b.write_bits(8, 0x9a).unwrap();
            b.write_bit(true);
            b.write_bits(8, 1).unwrap();
            b.write_bit(true);
            b.write_bits(5, 12).unwrap();
            b.write_bits(2, 1).unwrap();
        }
        b.write_bits(2, 0).unwrap();
        for _ in 0..2 {
            b.write_bit(true);
            b.write_bits(14, 7).unwrap();
        }
        b.write_bit(true);
        b.write_bits(6, 63).unwrap();
        b.write_bytes(&[0xf1; 64]).unwrap();
        let mut data = *MONO;
        data[5] = bsid << 3;
        let bits = b.into_bytes();
        data[6..6 + bits.len()].copy_from_slice(&bits);
        let report = Ac3Frame::inspect_slice(&data);
        let frame = report.parsed.unwrap();
        assert_eq!(frame.bsi().secondary.unwrap().dialnorm, 23);
        assert_eq!(frame.bsi().primary.compr, Some(0x9a));
        assert_eq!(
            report
                .tree
                .find_by_path("program[1].mixlevel")
                .unwrap()
                .value,
            SyntaxValue::UInt(12)
        );
        assert_eq!(
            report.tree.find_by_path("addbsi[63].octet").unwrap().value,
            SyntaxValue::UInt(0xf1)
        );
        assert_eq!(report.tree.find_by_path("timecod2").is_some(), bsid == 8);
        assert_eq!(report.tree.find_by_path("encinfo").is_some(), bsid == 6);
        coverage(&report.tree, data.len());
    }
}

#[test]
fn annex_d_resolves_only_the_metadata_defined_for_the_channel_mode() {
    // Independently packed BSI, both 14-bit groups present, no addbsi.
    // Fields are always consumed, including those reserved for this acmod.
    for (mode, start, bsi) in [
        (0, 71, [0x0f, 0x8f, 0x82, 0x96, 0xa6, 0xa0, 0]),
        (1, 63, [0x2f, 0x82, 0x96, 0xa6, 0xa0, 0, 0]),
        (2, 65, [0x43, 0xe0, 0xa5, 0xa9, 0xa8, 0, 0]),
        (3, 65, [0x63, 0xe0, 0xa5, 0xa9, 0xa8, 0, 0]),
        (4, 65, [0x83, 0xe0, 0xa5, 0xa9, 0xa8, 0, 0]),
        (5, 67, [0xa0, 0xf8, 0x29, 0x6a, 0x6a, 0, 0]),
        (6, 65, [0xc3, 0xe0, 0xa5, 0xa9, 0xa8, 0, 0]),
        (7, 67, [0xe0, 0xf8, 0x29, 0x6a, 0x6a, 0, 0]),
    ] {
        let mut raw = [0; 128];
        raw[..6].copy_from_slice(&[0x0b, 0x77, 0, 0, 0, 0x37]); // bsid 6, bsmod 7
        raw[6..13].copy_from_slice(&bsi);
        let report = Ac3Frame::inspect_slice(&raw);
        let frame = report.parsed.unwrap();
        assert_eq!(frame, Ac3Frame::decode_exact(&raw[..]).unwrap());
        assert_eq!(frame.bsi().acmod, mode);
        coverage(&report.tree, raw.len());
        let centre = matches!(mode, 3 | 5 | 7);
        for (path, offset, width, code, expected) in [
            ("dmixmod", 0, 2, 1, (mode >= 3).then_some("Lt/Rt")),
            ("ltrtcmixlev", 2, 3, 1, centre.then_some("+1.5 dB")),
            ("ltrtsurmixlev", 5, 3, 3, (mode >= 4).then_some("-1.5 dB")),
            ("lorocmixlev", 8, 3, 2, centre.then_some("0 dB")),
            ("lorosurmixlev", 11, 3, 4, (mode >= 4).then_some("-3 dB")),
            (
                "dsurexmod",
                15,
                2,
                2,
                (mode >= 6).then_some("Surround EX or Pro Logic IIx"),
            ),
            (
                "dheadphonmod",
                17,
                2,
                2,
                (mode == 2).then_some("Dolby Headphone"),
            ),
            ("adconvtyp", 19, 1, 1, Some("HDCD")),
        ] {
            let value = if width == 1 {
                SyntaxValue::Bool(true)
            } else {
                SyntaxValue::UInt(code)
            };
            field(&report.tree, path, start + offset, width, value);
            let node = report.tree.find_by_path(path).unwrap();
            assert_eq!(node.desc.key, format!("codec-ac3/bit_stream_info@1.{path}"));
            assert_eq!(
                node.value_info().map(|info| info.label),
                expected,
                "{mode}: {path}"
            );
        }
        let service = report.tree.find_by_path("header.codes.bsmod").unwrap();
        let label = match mode {
            0 => None,
            1 => Some("Voice-over"),
            _ => Some("Karaoke"),
        };
        assert_eq!(service.value_info().map(|info| info.label), label);
        // The first three BSI bits suffice, even when the rest of the BSI
        // or the audio payload is truncated.
        for n in [7, 10, 125] {
            let input = Bytes::copy_from_slice(&raw[..n]);
            let mut reader = ByteReader::from_bytes(input.clone());
            let plain = Ac3Frame::decode(&mut reader).unwrap_err();
            let (short, tail) = Ac3Frame::inspect_prefix(input);
            assert_eq!(
                plain.diagnostic().unwrap().fields(),
                short.parsed.unwrap_err().diagnostic().unwrap().fields()
            );
            assert_eq!(reader.into_inner(), tail);
            field(&short.tree, "acmod", 48, 3, SyntaxValue::UInt(mode.into()));
            let service = short.tree.find_by_path("header.codes.bsmod").unwrap();
            assert_eq!(service.value_info().map(|info| info.label), label, "at {n}");
            assert_eq!(service.meaning.as_deref(), label);
        }
        if mode == 5 {
            // The Lo/Ro surround gain spans bits 78..81, past this cut.
            let cut = &raw[..10];
            let short = Ac3Frame::inspect_slice(cut);
            assert!(short.parsed.is_err() && Ac3Frame::decode_exact(cut).is_err());
            let gain = short.tree.find_by_path("lorosurmixlev").unwrap();
            assert_eq!(gain.status, NodeStatus::Truncated);
            assert_eq!(gain.span.start.to_wire_bits(), 78);
            assert_eq!(short.tree.diagnostics[0].node_id, gain.id);
            assert!(gain.value_info().is_none());
        }
    }
    for (code, label) in [(7, None), (0, Some("Complete main"))] {
        let prefix = [0x0b, 0x77, 0, 0, 0, 0x30 | code];
        let short = Ac3Frame::inspect_slice(&prefix);
        assert!(short.parsed.is_err() && Ac3Frame::decode_exact(&prefix[..]).is_err());
        let service = short.tree.find_by_path("header.codes.bsmod").unwrap();
        assert_eq!(service.value, SyntaxValue::UInt(code.into()));
        assert_eq!(service.value_info().map(|info| info.label), label);
        let acmod = short.tree.find_by_path("acmod").unwrap();
        assert_eq!(acmod.status, NodeStatus::Truncated);
        assert_eq!(short.tree.diagnostics[0].node_id, acmod.id);
    }
}

#[test]
fn all_frame_size_codes_include_both_44100_word_counts() {
    let short_words = [
        69, 87, 104, 121, 139, 174, 208, 243, 278, 348, 417, 487, 557, 696, 835, 975, 1114, 1253,
        1393,
    ];
    let kbps = [
        32, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320, 384, 448, 512, 576, 640,
    ];
    for code in 0..38 {
        let idx = code / 2;
        let label = format!("{} kbit/s", kbps[idx]);
        let rate = Ac3Config::F
            .bit_rate_code
            .descriptor()
            .semantics
            .values
            .unwrap();
        assert_eq!(rate.lookup(idx as u64).unwrap().label, label);
        for (fs, bytes) in [
            (0, kbps[idx] * 4),
            (1, 2 * (short_words[idx] + code % 2)),
            (2, kbps[idx] * 6),
        ] {
            let mut data = vec![0; bytes];
            data[..6].copy_from_slice(&[0x0b, 0x77, 0, 0, fs << 6 | code as u8, 0x40]);
            assert_eq!(Ac3Frame::peek_frame_len(&data).unwrap(), Some(bytes));
            let report = Ac3Frame::inspect_slice(&data);
            assert_eq!(report.parsed.unwrap().frame_size(), bytes);
            let size = report.tree.find_by_path("frmsizecod").unwrap();
            let info = size.value_info().unwrap();
            assert_eq!(info.key, wire_codec::ValueKey::Exact(code as u64));
            assert_eq!(info.label, label);
            assert!(size.desc.semantics.values.unwrap().lookup(38).is_none());
            assert_eq!(
                Ac3Frame::decode_exact(&data[..]).unwrap().frame_size(),
                bytes
            );
        }
    }
}

// First frame from ffmpeg -f lavfi -i 'anullsrc=cl=5.1(side):r=48000' -c:a ac3 -b:a 96k -f ac3 -
#[test]
fn surround_and_stereo_have_distinct_conditional_bsi_fields() {
    let data = include_bytes!("surround.ac3");
    let report = Ac3Frame::inspect_slice(data);
    let frame = report.parsed.unwrap();
    frame.validate_crc().unwrap();
    assert_eq!(
        frame.config(),
        Ac3Config::try_new(0, 8, 0, 7, true, 6).unwrap()
    );
    assert_eq!(frame.config().channels(), 6);
    coverage(&report.tree, data.len());
    field(&report.tree, "cmixlev", 51, 2, SyntaxValue::UInt(1));
    field(&report.tree, "surmixlev", 53, 2, SyntaxValue::UInt(1));
    for (path, level) in [("cmixlev", "-4.5 dB"), ("surmixlev", "-6 dB")] {
        let gain = report.tree.find_by_path(path).unwrap();
        assert_eq!(gain.value_info().unwrap().label, level);
        let codes = gain.desc.semantics.values.unwrap();
        assert_eq!(
            codes.lookup(3).unwrap().status,
            wire_codec::ValueStatus::Reserved
        );
    }
    field(&report.tree, "lfeon", 55, 1, SyntaxValue::Bool(true));
    assert!(report.tree.find_by_path("dsurmod").is_none());

    let mut stereo = *MONO;
    stereo[6] = 0x53;
    let report = Ac3Frame::inspect_slice(&stereo);
    let frame = report.parsed.unwrap();
    assert_eq!(frame.bsi().dsurmod, Some(2));
    field(&report.tree, "dsurmod", 51, 2, SyntaxValue::UInt(2));
    assert!(report.tree.find_by_path("cmixlev").is_none());
    assert!(report.tree.find_by_path("surmixlev").is_none());
    coverage(&report.tree, stereo.len());
}

#[test]
fn semantics_cover_dac3_syncframe_bsi_annex_d_and_computed_crcs() {
    use codec_ac3::{BitStreamInfo, ProgramInfo};
    use wire_codec::{FieldRole, RefRole};

    for schema in [
        &Ac3Config::SCHEMA,
        &Ac3Frame::SCHEMA,
        &BitStreamInfo::SCHEMA,
        &ProgramInfo::SCHEMA,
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
            let refs: Vec<_> = item.resolve(None).refs().collect();
            assert_eq!(
                refs.is_empty(),
                item.semantics.citation_policy == wire_codec::CitationPolicy::Local,
                "{}",
                item.key
            );
            assert!(
                refs.iter()
                    .all(|r| r.spec == &media_standards::ETSI_TS_102_366_V141),
                "{}",
                item.key
            );
        }
    }

    let dac3 = Ac3Config::inspect_slice(&[0x10, 0x3d, 0xa0]);
    assert_eq!(
        dac3.parsed.unwrap(),
        Ac3Config::decode_exact(&[0x10u8, 0x3d, 0xa0][..]).unwrap()
    );
    for (path, expected_clause, expected_role) in [
        ("fscod", "Table 4.1", RefRole::ValueTable),
        ("acmod", "Table 4.3", RefRole::ValueTable),
        ("bit_rate_code", "Table 4.13", RefRole::ValueTable),
        ("reserved", "Annex F.4.2", RefRole::Constraint),
    ] {
        let node = dac3.tree.find_by_path(path).unwrap();
        assert!(
            node.semantics()
                .refs()
                .any(|r| r.clause == Some(expected_clause) && r.role == expected_role),
            "{path}"
        );
    }

    let report = Ac3Frame::inspect_slice(MONO);
    let frame = report.parsed.unwrap();
    assert_eq!(frame, Ac3Frame::decode_exact(&MONO[..]).unwrap());
    frame.validate_crc().unwrap();
    for path in ["crc1_valid", "crc2_valid"] {
        let node = report.tree.find_by_path(path).unwrap();
        assert_eq!(node.role(), FieldRole::Computed);
        assert_eq!(node.span.effective_bits, 0);
        assert_eq!(node.value, SyntaxValue::Bool(true));
        assert!(
            node.semantics()
                .refs()
                .any(|r| r.clause == Some("6.10.1") && r.role == RefRole::Semantics),
            "{path}"
        );
    }
    assert!(
        report
            .tree
            .find_by_path("frmsizecod")
            .unwrap()
            .semantics()
            .refs()
            .any(|r| r.clause == Some("Table 4.13"))
    );

    // Independent Annex D (bsid == 6) check: xbsi fields cite Annex D.1 while bsid 8 timecodes cite 4.3.2/4.4.2.
    let mut b = MsbBitWriter::new();
    b.write_bits(4, 0b0010).unwrap(); // 1/0 mono, no LFE
    b.write_bits(5, 31).unwrap(); // dialnorm
    b.write_bits(3, 0).unwrap(); // compre, langcode, audprodie
    b.write_bits(2, 0).unwrap(); // copyrightb, origbs
    b.write_bit(true); // xbsi1e / timecod1e
    b.write_bits(14, 0).unwrap();
    b.write_bit(true); // xbsi2e / timecod2e
    b.write_bits(14, 0).unwrap();
    b.write_bit(false); // addbsie
    let bsi_bytes = b.into_bytes();

    let mut annex_d = *MONO;
    annex_d[5] = 6 << 3;
    annex_d[6..6 + bsi_bytes.len()].copy_from_slice(&bsi_bytes);
    let annex_report = Ac3Frame::inspect_slice(&annex_d);
    assert_eq!(
        annex_report.parsed.unwrap(),
        Ac3Frame::decode_exact(&annex_d[..]).unwrap()
    );
    for path in ["xbsi1e", "dmixmod", "xbsi2e", "encinfo"] {
        let node = annex_report.tree.find_by_path(path).unwrap();
        assert!(
            node.semantics()
                .refs()
                .any(|r| r.clause == Some("Annex D.1")),
            "{path}"
        );
    }

    let mut standard = *MONO;
    standard[5] = 8 << 3;
    standard[6..6 + bsi_bytes.len()].copy_from_slice(&bsi_bytes);
    let std_report = Ac3Frame::inspect_slice(&standard);
    assert_eq!(
        std_report.parsed.unwrap(),
        Ac3Frame::decode_exact(&standard[..]).unwrap()
    );
    let tc1 = std_report.tree.find_by_path("timecod1").unwrap();
    assert!(tc1.semantics().refs().any(|r| r.clause == Some("4.4.2")));
    assert!(
        tc1.semantics()
            .refs()
            .all(|r| r.clause != Some("Annex D.1"))
    );
}
