use bytes::Bytes;
use mp4_formats::{
    box_type::BoxType,
    boxes::{ColourType, SampleDescriptionBox, SampleEntry},
    errors::Mp4FormatError,
    fourcc::FourCC,
};
use wire_codec::{BitHit, BitPos, SyntaxTree, SyntaxValue, WireDecode, WireEncode, WireInspect};

fn coverage(tree: &SyntaxTree, bytes: usize) {
    assert!(tree.diagnostics.is_empty(), "{tree}");
    assert_eq!(tree.root().unwrap().span.wire_bits(), bytes as u64 * 8);
    for node in &tree.nodes {
        let mut children = tree
            .nodes
            .iter()
            .filter(|n| n.parent == Some(node.id))
            .peekable();
        if children.peek().is_none() {
            continue;
        }
        let mut cursor = node.span.start;
        for child in children {
            assert_eq!(child.span.start, cursor, "{child:?}");
            cursor = child.span.end;
        }
        assert_eq!(cursor, node.span.end);
    }
}

fn field(tree: &SyntaxTree, path: &str, start: usize, len: usize, value: SyntaxValue) {
    let n = tree
        .find_by_path(path)
        .unwrap_or_else(|| panic!("{path}: {tree}"));
    assert_eq!(n.span.byte_range(), start..start + len);
    assert_eq!(n.value, value);
    assert_eq!(
        tree.node_at_bit(BitPos::new((start + len - 1) as u32, 7)),
        BitHit::Node(n.id)
    );
}

// Independent sample descriptions. Preserve the QuickTime vendor, quality,
// 32-bit image depth, colour labels and optional terminator.
fn visual(code: &[u8; 4]) -> Vec<u8> {
    let mut input = vec![0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 120];
    input.extend(code);
    input.extend([0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, b'a', b'p', b'p', b'l']);
    input.extend([
        0, 0, 0, 0, 0, 0, 3, 255, 7, 128, 4, 56, 0, 72, 0, 0, 0, 72, 0, 0, 0, 0, 0, 0, 0, 1,
    ]);
    input.extend([0; 32]);
    input.extend([0, 32, 255, 255]);
    input.extend([
        0, 0, 0, 18, b'c', b'o', b'l', b'r', b'n', b'c', b'l', b'c', 0, 9, 0, 16, 0, 9,
    ]);
    input.extend([0, 0, 0, 12, b'a', b'l', b'm', b'o', 0, 0, 1, 2]);
    input.extend([0; 4]);
    assert_eq!(input.len(), 128);
    input
}

#[test]
fn prores_entries_preserve_image_descriptions_without_a_decoder_box() {
    for code in [b"apco", b"apcs", b"apcn", b"apch", b"ap4h", b"ap4x"] {
        let input = Bytes::from(visual(code));
        let r = SampleDescriptionBox::inspect_bytes(input.clone());
        let v = r.parsed.unwrap();
        assert_eq!(
            v,
            SampleDescriptionBox::decode_exact(input.clone()).unwrap()
        );
        coverage(&r.tree, input.len());
        let SampleEntry::ProRes {
            kind,
            visual,
            quicktime,
            visual_ext,
            ..
        } = &v.entries[0]
        else {
            panic!()
        };
        let cc = FourCC::new(*code);
        assert_eq!(kind.fourcc(), cc);
        assert!(!matches!(BoxType::from_fourcc(cc), BoxType::Unknown(_)));
        assert_eq!(v.entries[0].format(), cc);
        assert_eq!(v.entries[0].data_reference_index(), 1);
        assert!(v.entries[0].decoder_record().is_none());
        assert_eq!((visual.width, visual.height), (1920, 1080));
        assert_eq!(quicktime.vendor, *b"appl");
        assert_eq!(quicktime.alpha_mode, Some(258));
        assert!(quicktime.terminated);
        assert!(matches!(
            visual_ext.colr.as_ref().unwrap().colour_type,
            ColourType::Nclc {
                colour_primaries: 9,
                transfer_characteristics: 16,
                matrix_coefficients: 9
            }
        ));
        field(
            &r.tree,
            "entries[0].box_payload.visual.width",
            40,
            2,
            SyntaxValue::UInt(1920),
        );
        field(
            &r.tree,
            "entries[0].box_payload.child_box[0].box_payload.colr.transfer_characteristics",
            108,
            2,
            SyntaxValue::UInt(16),
        );
        field(
            &r.tree,
            "entries[0].box_payload.child_box[1].box_payload.alpha_mode",
            120,
            4,
            SyntaxValue::UInt(258),
        );
        field(
            &r.tree,
            "entries[0].box_payload.terminator",
            124,
            4,
            SyntaxValue::UInt(0),
        );
        assert_eq!(v.encode_to_bytes().unwrap(), input);
    }
    let raw = SampleDescriptionBox::decode_exact(Bytes::from(visual(b"aprn"))).unwrap();
    assert!(matches!(raw.entries[0], SampleEntry::Unknown { .. }));
}

// FFmpeg 9.1, 65 samples of stereo 16-bit silence. The dfLa FullBox
// header belongs to MP4. Only bytes 56..94 belong to the decoder.
const FLAC: &[u8] = &[
    0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 86, b'f', b'L', b'a', b'C', 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 2, 0, 16, 0, 0, 0, 0, 0xbb, 0x80, 0, 0, 0, 0, 0, 50, b'd', b'f', b'L', b'a',
    0x00, 0x00, 0x00, 0x00, 0x80, 0x00, 0x00, 0x22, 0x00, 0x41, 0x00, 0x41, 0x00, 0x00, 0x0f, 0x00,
    0x00, 0x0f, 0x0b, 0xb8, 0x02, 0xf0, 0x00, 0x00, 0x00, 0x41, 0xbf, 0xd4, 0xf3, 0xf5, 0x18, 0xd7,
    0x71, 0xed, 0x1e, 0x16, 0x3a, 0x74, 0x36, 0x0c, 0x87, 0x82,
];

// Apple afconvert, 48 kHz, 3 channels. The outer compatibility fields
// describe stereo 44.1 kHz. The decoder record ends before the chan atom.
const ALAC: &[u8] = &[
    0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 96, b'a', b'l', b'a', b'c', 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 2, 0, 16, 0, 0, 0, 0, 0xac, 0x44, 0, 0, 0, 0, 0, 36, b'a', b'l', b'a', b'c',
    0, 0, 0, 0, 0, 0, 0x10, 0, 0, 16, 40, 10, 14, 3, 0, 255, 0, 0, 0x14, 0x44, 0, 5, 1, 0xdc, 0, 0,
    0xbb, 0x80, 0, 0, 0, 24, b'c', b'h', b'a', b'n', 0, 0, 0, 0, 0, 114, 0, 3, 0, 0, 0, 0, 0, 0, 0,
    0,
];

fn alac_entry(children: &[u8]) -> Vec<u8> {
    let mut v = ALAC[..44].to_vec();
    v.extend(children);
    v[8..12].copy_from_slice(&((36 + children.len()) as u32).to_be_bytes());
    v
}

fn alac_wave(children: &[u8]) -> Vec<u8> {
    let mut v = (28u32 + children.len() as u32).to_be_bytes().to_vec();
    v.extend(b"wave\0\0\0\x0cfrmaalac");
    v.extend(children);
    v.extend(b"\0\0\0\x08\0\0\0\0");
    v
}

#[test]
fn apple_lossless_keeps_the_exact_cookie_and_a_separate_core_audio_layout() {
    use mp4_formats::boxes::{AlacSpecificBox, QuickTimeLayoutTag};
    assert_eq!(BoxType::from_fourcc(FourCC::ALAC), BoxType::Alac);
    assert!(BoxType::Alac.meta().is_container);
    assert_eq!(BoxType::from_fourcc(FourCC::CHAN), BoxType::Chan);
    assert!(BoxType::Chan.meta().is_full_box);
    let bytes = Bytes::from_static(ALAC);
    let r = SampleDescriptionBox::inspect_bytes(bytes.clone());
    let parsed = r.parsed.unwrap();
    assert_eq!(
        SampleDescriptionBox::decode_exact(bytes.clone()).unwrap(),
        parsed
    );
    let entry = &parsed.entries[0];
    let SampleEntry::Alac {
        audio,
        alac,
        chan: Some(chan),
        ..
    } = entry
    else {
        panic!()
    };
    assert_eq!((audio.channel_count, audio.sample_rate_hz), (2, 44100));
    assert_eq!(entry.format(), FourCC::ALAC);
    assert_eq!(entry.data_reference_index(), 1);
    assert_eq!(chan.tag, QuickTimeLayoutTag::MPEG_3_0_B);
    assert_eq!(chan.channel_count(), 3);
    assert_eq!(chan.bitmap, 0);
    assert!(chan.descriptions().is_empty());
    assert_eq!(
        alac,
        &AlacSpecificBox::decode_exact(bytes.slice(52..80)).unwrap()
    );
    assert_eq!(alac.cookie(), &bytes.slice(56..80));
    assert_eq!(
        wire_codec::subslice_byte_range(&bytes, entry.decoder_record().unwrap()),
        Some(56..80)
    );
    assert_eq!(parsed.encode_to_bytes().unwrap(), bytes);
    coverage(&r.tree, ALAC.len());
    field(
        &r.tree,
        "entries[0].box_payload.child_box[0].box_payload.alac.codec_config",
        56,
        24,
        SyntaxValue::BytesRange { start: 56, len: 24 },
    );
    field(
        &r.tree,
        "entries[0].box_payload.child_box[1].box_payload.chan.tag",
        92,
        4,
        SyntaxValue::UInt(0x0072_0003),
    );
    for cut in 1..ALAC.len() {
        let (a, b) = ALAC.split_at(cut);
        let mut split = std::collections::VecDeque::from([b, a].concat());
        split.rotate_right(cut);
        assert_eq!(split.as_slices(), (a, b));
        assert_eq!(SampleDescriptionBox::decode_exact(split).unwrap(), parsed);
        let err = SampleDescriptionBox::decode_exact(a).unwrap_err();
        let report = SampleDescriptionBox::inspect_slice(a);
        assert_eq!(report.parsed.unwrap_err().to_string(), err.to_string());
    }
    // A cookie extension inside the inner alac box remains in its byte domain.
    let mut extended = ALAC.to_vec();
    extended[47] = 60;
    extended[93] = 113;
    let extended = Bytes::from(extended);
    let parsed = SampleDescriptionBox::decode_exact(extended.clone()).unwrap();
    assert!(matches!(
        parsed.entries[0],
        SampleEntry::Alac { chan: None, .. }
    ));
    assert_eq!(
        wire_codec::subslice_byte_range(&extended, parsed.entries[0].decoder_record().unwrap()),
        Some(56..104)
    );
    assert_eq!(parsed.encode_to_bytes().unwrap(), extended);
}

#[test]
fn quicktime_alac_wave_is_bounded_and_writes_the_same_direct_configuration() {
    let inner = &ALAC[44..80];
    let layout = &ALAC[80..];
    for children in [
        alac_wave(&ALAC[44..]),
        [alac_wave(inner), layout.to_vec()].concat(),
        [layout.to_vec(), alac_wave(inner)].concat(),
    ] {
        let bytes = Bytes::from(alac_entry(&children));
        let report = SampleDescriptionBox::inspect_bytes(bytes.clone());
        let parsed = report.parsed.unwrap();
        assert_eq!(
            SampleDescriptionBox::decode_exact(bytes.clone()).unwrap(),
            parsed
        );
        assert_eq!(parsed.encode_to_bytes().unwrap().as_ref(), ALAC);
        coverage(&report.tree, bytes.len());
        let start = if children[4..8] == *b"chan" { 100 } else { 76 };
        let range =
            wire_codec::subslice_byte_range(&bytes, parsed.entries[0].decoder_record().unwrap());
        assert_eq!(range, Some(start..start + 24));
        let node = report
            .tree
            .nodes
            .iter()
            .find(|n| n.name() == "codec_config")
            .unwrap();
        assert_eq!(node.span.byte_range(), range.unwrap());
    }
}

fn check_sound_child(raw: &[u8], child: &str, start: usize, expected: (FourCC, &str)) {
    let report = SampleDescriptionBox::inspect_slice(raw);
    let path = format!("entries[0].box_payload.{child}.box_header.box_type");
    let node = report
        .tree
        .find_by_path(&path)
        .unwrap_or_else(|| panic!("{path}: {}", report.tree));
    assert_eq!(node.status, wire_codec::NodeStatus::Invalid, "{path}");
    assert_eq!(node.span.byte_range(), start..start + 4, "{path}");
    for err in [
        SampleDescriptionBox::decode_exact(raw).unwrap_err(),
        report.parsed.unwrap_err(),
    ] {
        assert!(
            matches!(err, Mp4FormatError::InvalidField { box_type, field, .. }
            if (box_type, field) == expected),
            "{path}: {err:?}"
        );
    }
}

#[test]
fn quicktime_sound_child_type_rejects_conflicts_before_payload_framing() {
    let inner = &ALAC[44..80];
    let layout = &ALAC[80..];
    let wave = (FourCC::WAVE, "sound_description");
    let chan = (FourCC::ALAC, "chan");
    let inside =
        |outer: u8, index: u8| format!("child_box[{outer}].box_payload.wave.child_box[{index}]");
    for next in [layout, &layout[..8]] {
        let outer = [&alac_wave(&ALAC[44..])[..], next].concat();
        check_sound_child(&alac_entry(&outer), "child_box[1]", 136, chan);
        let nested = [layout, &alac_wave(&[inner, next].concat())].concat();
        check_sound_child(&alac_entry(&nested), &inside(1, 2), 128, chan);
        let repeated = alac_wave(&[layout, next].concat());
        check_sound_child(&alac_entry(&repeated), &inside(0, 2), 92, chan);
        let mut after = alac_wave(inner);
        after.extend(next);
        after[3] += next.len() as u8;
        check_sound_child(&alac_entry(&after), &inside(0, 3), 112, wave);
    }
    for next in [inner, &inner[..8], b"\0\0\0\x1cwave"] {
        let children = alac_wave(&[inner, next].concat());
        check_sound_child(&alac_entry(&children), &inside(0, 2), 104, wave);
    }
    let repeated = alac_wave(b"\0\0\0\x0cfrma");
    check_sound_child(&alac_entry(&repeated), &inside(0, 1), 68, wave);
}

#[test]
fn alac_duplicate_missing_and_malformed_children_never_consume_a_sibling() {
    use mp4_formats::boxes::AlacSpecificBox;
    assert!(AlacSpecificBox::try_new(Bytes::new()).is_err());
    let inner = &ALAC[44..80];
    let layout = &ALAC[80..];
    let mut wrong = alac_wave(inner);
    wrong[16..20].copy_from_slice(b"mp4a");
    let mut after = alac_wave(inner);
    after.extend(layout);
    after[3] += 24;
    let mut empty = inner[..12].to_vec();
    empty[3] = 12;
    for children in [
        vec![],
        empty,
        layout.to_vec(),
        alac_wave(&[]),
        wrong,
        after,
        [inner, inner].concat(),
        [inner, &alac_wave(inner)].concat(),
        [&alac_wave(inner), inner].concat(),
        alac_wave(&[inner, inner].concat()),
        alac_wave(&alac_wave(inner)),
        [inner, layout, layout].concat(),
        [&alac_wave(&ALAC[44..]), layout].concat(),
        [layout, &alac_wave(&ALAC[44..])].concat(),
        [inner, &layout[..23]].concat(),
    ] {
        let bytes = alac_entry(&children);
        let r = SampleDescriptionBox::inspect_slice(&bytes);
        assert_eq!(
            SampleDescriptionBox::decode_exact(&bytes[..])
                .unwrap_err()
                .to_string(),
            r.parsed.unwrap_err().to_string()
        );
        assert!(!r.tree.diagnostics.is_empty());
    }
    for (offset, index, kind, name, range) in [
        (52, 0, "alac", "version", 52..53),
        (55, 0, "alac", "flags", 53..56),
        (88, 1, "chan", "version", 88..89),
        (91, 1, "chan", "flags", 89..92),
        (100, 1, "chan", "description_count", 100..104),
        (103, 1, "chan", "description_count", 100..104),
    ] {
        let mut bytes = ALAC.to_vec();
        bytes[offset] = 1;
        let r = SampleDescriptionBox::inspect_slice(&bytes);
        assert_eq!(
            SampleDescriptionBox::decode_exact(&bytes[..])
                .unwrap_err()
                .to_string(),
            r.parsed.unwrap_err().to_string()
        );
        let parent = if name == "description_count" {
            ""
        } else {
            "full_header."
        };
        let path =
            format!("entries[0].box_payload.child_box[{index}].box_payload.{kind}.{parent}{name}");
        let n = r.tree.find_by_path(&path).unwrap();
        assert_eq!(n.status, wire_codec::NodeStatus::Invalid);
        assert_eq!(n.span.byte_range(), range);
    }
}

#[test]
fn core_audio_layout_preserves_raw_tags_bitmaps_and_float_bits() {
    use mp4_formats::boxes::{QuickTimeChannelLayout, QuickTimeLayoutTag};
    for (tag, bitmap, count) in [
        (0x0071_0003u32, 0u32, 3),
        (0xe021_0005, 0, 5),
        (1 << 16, 0b1011, 3),
        (0, 0, 1),
    ] {
        let mut bytes = vec![0; 4];
        bytes.extend(tag.to_be_bytes());
        bytes.extend(bitmap.to_be_bytes());
        bytes.extend(u32::from(tag == 0).to_be_bytes());
        if tag == 0 {
            for value in [100u32, 1, 0x8000_0000, 0, 0x3f80_0000] {
                bytes.extend(value.to_be_bytes());
            }
        }
        let report = QuickTimeChannelLayout::inspect_slice(&bytes);
        let parsed = report.parsed.unwrap();
        assert_eq!(
            QuickTimeChannelLayout::decode_exact(&bytes[..]).unwrap(),
            parsed
        );
        assert_eq!(parsed.tag, QuickTimeLayoutTag(tag));
        assert_eq!(parsed.channel_count(), count);
        assert_eq!(parsed.bitmap, bitmap);
        assert_eq!(parsed.encode_to_bytes().unwrap(), bytes);
        coverage(&report.tree, bytes.len());
        if tag == 0 {
            assert_eq!(parsed.descriptions()[0].x_bits, 0x8000_0000);
            field(
                &report.tree,
                "descriptions[0].z_bits",
                32,
                4,
                SyntaxValue::UInt(0x3f80_0000),
            );
        }
    }
}

#[test]
fn flac_record_retains_the_native_metadata_range_without_the_full_box_header() {
    use mp4_formats::boxes::FlacSpecificBox;
    assert_eq!(BoxType::from_fourcc(FourCC::FLAC), BoxType::Flac);
    assert!(BoxType::Flac.meta().is_container);
    assert_eq!(BoxType::from_fourcc(FourCC::DFLA), BoxType::DfLa);
    assert!(BoxType::DfLa.meta().is_full_box);
    let input = Bytes::from_static(FLAC);
    let r = SampleDescriptionBox::inspect_bytes(input.clone());
    let parsed = r.parsed.unwrap();
    assert_eq!(
        SampleDescriptionBox::decode_exact(input.clone()).unwrap(),
        parsed
    );
    let SampleEntry::Flac { audio, dfla, .. } = &parsed.entries[0] else {
        panic!()
    };
    assert_eq!(audio.channel_count, 2);
    assert_eq!(
        *dfla,
        FlacSpecificBox::decode_exact(input.slice(52..)).unwrap()
    );
    assert_eq!(dfla.metadata(), &input.slice(56..));
    let metadata = parsed.entries[0].decoder_record().unwrap();
    assert_eq!(
        wire_codec::subslice_byte_range(&input, metadata),
        Some(56..94)
    );
    assert_eq!(parsed.encode_to_bytes().unwrap(), input);
    coverage(&r.tree, input.len());
    let path = "entries[0].box_payload.child_box[0].box_payload.dfla";
    field(
        &r.tree,
        &format!("{path}.full_header.version"),
        52,
        1,
        SyntaxValue::UInt(0),
    );
    field(
        &r.tree,
        &format!("{path}.full_header.flags"),
        53,
        3,
        SyntaxValue::UInt(0),
    );
    field(
        &r.tree,
        &format!("{path}.codec_config"),
        56,
        38,
        SyntaxValue::BytesRange { start: 56, len: 38 },
    );
    for cut in 1..FLAC.len() {
        let (a, b) = FLAC.split_at(cut);
        let mut split = std::collections::VecDeque::from([b, a].concat());
        split.rotate_right(cut);
        assert_eq!(split.as_slices(), (a, b));
        assert_eq!(SampleDescriptionBox::decode_exact(split).unwrap(), parsed);
    }
}

#[test]
fn flac_box_requires_one_nonempty_v0_record_with_zero_flags() {
    use mp4_formats::boxes::FlacSpecificBox;
    assert!(FlacSpecificBox::try_new(Bytes::new()).is_err());
    for (offset, name, range) in [(52, "version", 52..53), (55, "flags", 53..56)] {
        let mut raw = FLAC.to_vec();
        raw[offset] = 1;
        let r = SampleDescriptionBox::inspect_slice(&raw);
        let plain = SampleDescriptionBox::decode_exact(&raw[..]).unwrap_err();
        assert_eq!(plain.to_string(), r.parsed.unwrap_err().to_string());
        let node = r
            .tree
            .find_by_path(&format!(
                "entries[0].box_payload.child_box[0].box_payload.dfla.full_header.{name}"
            ))
            .unwrap();
        assert_eq!(node.status, wire_codec::NodeStatus::Invalid);
        assert_eq!(node.span.byte_range(), range);
        assert!(r.tree.nodes.iter().all(|n| n.name() != "codec_config"));
    }
    let mut empty = FLAC[..56].to_vec();
    empty[11] = 48;
    empty[47] = 12;
    let mut duplicate = FLAC.to_vec();
    duplicate.extend(&FLAC[44..]);
    duplicate[11] += 50;
    let mut wrong = FLAC.to_vec();
    wrong[48..52].copy_from_slice(b"dfla");
    let check = |raw: &[u8], path: &str, range: std::ops::Range<usize>| {
        let report = SampleDescriptionBox::inspect_slice(raw);
        let node = report
            .tree
            .find_by_path(path)
            .unwrap_or_else(|| panic!("{path}"));
        assert_eq!(node.status, wire_codec::NodeStatus::Invalid, "{path}");
        assert_eq!(node.span.byte_range(), range, "{path}");
        [
            SampleDescriptionBox::decode_exact(raw).unwrap_err(),
            report.parsed.unwrap_err(),
        ]
    };
    for err in check(
        &empty,
        "entries[0].box_payload.child_box[0].box_payload.dfla.codec_config",
        56..56,
    ) {
        assert!(
            matches!(
                err,
                Mp4FormatError::InvalidField {
                    box_type: FourCC::DFLA,
                    field: "codec_config",
                    ..
                }
            ),
            "{err:?}"
        );
    }
    for err in check(&wrong, "entries[0].box_payload", 16..94) {
        assert!(
            matches!(
                err,
                Mp4FormatError::MissingRequiredBox {
                    parent: FourCC::FLAC,
                    child: FourCC::DFLA
                }
            ),
            "{err:?}"
        );
    }
    // The second header establishes the duplicate, even if its payload is missing.
    for len in [duplicate.len(), 102] {
        duplicate.truncate(len);
        duplicate[11] = (len - 8) as u8;
        for err in check(
            &duplicate,
            "entries[0].box_payload.child_box[1].box_header.box_type",
            98..102,
        ) {
            assert!(
                matches!(
                    err,
                    Mp4FormatError::InvalidField {
                        box_type: FourCC::FLAC,
                        field: "codec_config",
                        ..
                    }
                ),
                "{err:?}"
            );
        }
    }
}

const EAC3: &[u8] = &[
    0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 49, b'e', b'c', b'-', b'3', 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 2, 0, 16, 0, 0, 0, 0, 0xbb, 0x80, 0, 0, 0, 0, 0, 13, b'd', b'e', b'c', b'3',
    0x02, 0, 0x20, 0x02, 0,
];

#[test]
fn ec3_record_is_variable_length_and_separate_from_dac3() {
    for extension in [&[][..], &[1, 8, 0, 0][..]] {
        let mut raw = EAC3.to_vec();
        raw.extend(extension);
        raw[11] += extension.len() as u8;
        raw[47] += extension.len() as u8;
        let input = Bytes::from(raw);
        let r = SampleDescriptionBox::inspect_bytes(input.clone());
        let v = r.parsed.unwrap();
        assert_eq!(
            v,
            SampleDescriptionBox::decode_exact(input.clone()).unwrap()
        );
        coverage(&r.tree, input.len());
        assert!(matches!(v.entries[0], SampleEntry::Eac3 { .. }));
        assert_eq!(v.entries[0].format(), FourCC::EC_3);
        assert_eq!(v.entries[0].decoder_record().unwrap(), &input.slice(52..));
        assert_eq!(v.encode_to_bytes().unwrap(), input);
        field(
            &r.tree,
            "entries[0].box_payload.child_box[0].box_payload.codec_config",
            52,
            input.len() - 52,
            SyntaxValue::BytesRange {
                start: 52,
                len: (input.len() - 52) as u32,
            },
        );
    }
}

#[test]
fn truncated_children_missing_and_duplicate_decoder_records_are_rejected() {
    for data in [FLAC.to_vec(), EAC3.to_vec(), visual(b"apch")] {
        for end in 0..data.len() {
            let plain = SampleDescriptionBox::decode_exact(&data[..end]).unwrap_err();
            let report = SampleDescriptionBox::inspect_slice(&data[..end]);
            let traced = report.parsed.unwrap_err();
            assert_eq!(
                std::mem::discriminant(&plain),
                std::mem::discriminant(&traced),
                "{end}"
            );
            assert!(!report.tree.diagnostics.is_empty(), "{end}");
        }
    }
    let mut duplicate = EAC3.to_vec();
    duplicate.extend(&EAC3[44..]);
    duplicate[11] += 13;
    assert!(matches!(
        SampleDescriptionBox::decode_exact(&duplicate[..]),
        Err(Mp4FormatError::InvalidField {
            box_type: FourCC::EC_3,
            field: "codec_config",
            ..
        })
    ));
    let mut wrong = EAC3.to_vec();
    wrong[48..52].copy_from_slice(b"dac3");
    assert!(matches!(
        SampleDescriptionBox::decode_exact(&wrong[..]),
        Err(Mp4FormatError::MissingRequiredBox {
            parent: FourCC::EC_3,
            child: FourCC::DEC3
        })
    ));
    let mut bad = visual(b"ap4h");
    bad[127] = 1;
    let report = SampleDescriptionBox::inspect_slice(&bad);
    assert!(matches!(
        report.parsed,
        Err(Mp4FormatError::InvalidField {
            field: "terminator",
            ..
        })
    ));
    let n = report
        .tree
        .find_by_path("entries[0].box_payload.terminator")
        .unwrap();
    assert_eq!(n.status, wire_codec::NodeStatus::Invalid);
    assert_eq!(n.span.byte_range(), 124..128);
}

#[test]
fn a_global_header_ending_in_zero_does_not_imply_a_terminator() {
    let mut input = visual(b"ap4x");
    input.truncate(94);
    input.extend([0, 0, 0, 16, b'g', b'l', b'b', b'l', 0, 0, 0, 10, 0, 0, 0, 0]);
    input[11] = 102;
    let bytes = Bytes::from(input);
    let v = SampleDescriptionBox::decode_exact(bytes.clone()).unwrap();
    let SampleEntry::ProRes { quicktime, .. } = &v.entries[0] else {
        panic!()
    };
    assert!(!quicktime.terminated);
    assert_eq!(
        quicktime.global_header.as_ref().unwrap(),
        &bytes.slice(102..)
    );
    let report = SampleDescriptionBox::inspect_bytes(bytes.clone());
    assert_eq!(report.parsed.unwrap(), v);
    coverage(&report.tree, bytes.len());
    assert_eq!(v.encode_to_bytes().unwrap(), bytes);
}

// Some QuickTime movies have movie-level metadata without the ISO
// version/flags word and a zero size at the end of the track user data.
#[test]
fn quicktime_metadata_starts_with_a_handler_and_keeps_the_first_size_word() {
    use mp4_formats::boxes::MetaBox;
    let bytes = Bytes::from_static(
        b"\0\0\0\x20hdlr\0\0\0\0\0\0\0\0mdta\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\x10keys\0\0\0\0\0\0\0\0",
    );
    for prefix in [&[][..], &[0; 4][..]] {
        let input = Bytes::from([prefix, &bytes].concat());
        let r = MetaBox::inspect_bytes(input.clone());
        let parsed = r.parsed.unwrap();
        assert_eq!(parsed, MetaBox::decode_exact(input.clone()).unwrap());
        assert!(parsed.hdlr.is_some());
        assert_eq!(parsed.children.len(), 1);
        assert_eq!(parsed.full_header.is_none(), prefix.is_empty());
        field(
            &r.tree,
            "child_box[0].box_header.size",
            prefix.len(),
            4,
            SyntaxValue::UInt(32),
        );
        coverage(&r.tree, input.len());
        let encoded = parsed.encode_to_bytes().unwrap();
        assert_eq!(&encoded[prefix.len() + 4..prefix.len() + 8], b"hdlr");
        assert_eq!(MetaBox::decode_exact(encoded).unwrap(), parsed);
    }
    for raw in [&b"\x01\0\0\0\0\0\0\x08free"[..], &bytes[..31]] {
        assert!(MetaBox::decode_exact(Bytes::copy_from_slice(raw)).is_err());
        assert!(
            MetaBox::inspect_bytes(Bytes::copy_from_slice(raw))
                .parsed
                .is_err()
        );
    }
}

#[test]
fn terminated_track_user_data_keeps_a_separate_zero_size() {
    use mp4_formats::boxes::UserDataBox;
    for input in [&b"\0\0\0\0"[..], &b"\0\0\0\x0Capmd\0\0\0\0\0\0\0\0"[..]] {
        let r = UserDataBox::inspect_bytes(Bytes::copy_from_slice(input));
        let parsed = r.parsed.unwrap();
        assert_eq!(
            parsed,
            UserDataBox::decode_exact(Bytes::copy_from_slice(input)).unwrap()
        );
        field(
            &r.tree,
            "terminator",
            input.len() - 4,
            4,
            SyntaxValue::UInt(0),
        );
        coverage(&r.tree, input.len());
        assert_eq!(parsed.encode_to_bytes().unwrap(), input);
    }
    assert!(UserDataBox::decode_exact(Bytes::from_static(b"\0\0\0\x08")).is_err());
}

#[test]
fn quicktime_mp4a_configuration_inside_wave_stays_in_its_own_child() {
    // QuickTime v1 audio description with a one-level wave wrapper.
    let mut input = vec![0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0];
    input.extend(b"mp4a");
    input.extend([
        0, 0, 0, 0, 0, 0, 0, 1, 0, 1, 0, 0, 0, 0, 0, 0, 0, 2, 0, 16, 255, 254, 0, 0, 187, 128, 0, 0,
    ]);
    input.extend([0, 0, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);
    input.extend(b"\0\0\0\x4fwave\0\0\0\x0Cfrmamp4a\0\0\0\x0Cmp4a\0\0\0\0");
    input.extend(b"\0\0\0\x27esds\0\0\0\0");
    input.extend([
        3, 25, 0, 2, 0, 4, 17, 64, 21, 0, 0, 0, 0, 1, 244, 0, 0, 1, 77, 64, 5, 2, 0x11, 0x90, 6, 1,
        2,
    ]);
    input.extend([0, 0, 0, 8, 0, 0, 0, 0]);
    input[11] = (input.len() - 8) as u8;
    let r = SampleDescriptionBox::inspect_bytes(Bytes::copy_from_slice(&input));
    let parsed = r.parsed.unwrap();
    assert_eq!(
        parsed,
        SampleDescriptionBox::decode_exact(Bytes::copy_from_slice(&input)).unwrap()
    );
    assert!(matches!(parsed.entries[0], SampleEntry::Mp4a { .. }));
    let desc = r
        .tree
        .find_by_path(
            "entries[0].box_payload.child_box[0].box_payload.wave.child_box[2].box_payload.esds",
        )
        .unwrap_or_else(|| panic!("{}", r.tree));
    assert_eq!(desc.span.byte_range(), 100..131);
    coverage(&r.tree, input.len());
    let mut duplicate = input.clone();
    duplicate[131..].copy_from_slice(b"\0\0\0\x27esds");
    check_sound_child(
        &duplicate,
        "child_box[0].box_payload.wave.child_box[3]",
        135,
        (FourCC::WAVE, "sound_description"),
    );
    input[79] = b'v';
    assert!(SampleDescriptionBox::decode_exact(Bytes::from(input)).is_err());
}

#[test]
fn quicktime_alias_entries_are_local_only_for_an_explicit_empty_self_reference() {
    use mp4_formats::boxes::DataReferenceBox;
    for (word, payload, local) in [
        (1u32, &[][..], true),
        (0, b"external", false),
        (1, b"alias", false),
        (3, b"", false),
        (0x01000001, b"", false),
    ] {
        let input = Bytes::from(
            [
                &b"\0\0\0\0\0\0\0\x01"[..],
                &(12 + payload.len() as u32).to_be_bytes(),
                b"alis",
                &word.to_be_bytes(),
                payload,
            ]
            .concat(),
        );
        let r = DataReferenceBox::inspect_bytes(input.clone());
        let data = r.parsed.unwrap();
        assert_eq!(data, DataReferenceBox::decode_exact(input.clone()).unwrap());
        assert_eq!(data.entries[0].is_self_contained(), local);
        assert_eq!(data.encode_to_bytes().unwrap(), input);
        coverage(&r.tree, input.len());
        field(
            &r.tree,
            "entries[0].box_payload.alias.full_header.flags",
            17,
            3,
            SyntaxValue::UInt((word & 0xffffff).into()),
        );
        if !payload.is_empty() {
            let node = r
                .tree
                .find_by_path("entries[0].box_payload.alias.record")
                .unwrap();
            assert_eq!(&input[node.span.byte_range()], payload);
        }
    }
    let short = Bytes::from_static(b"\0\0\0\0\0\0\0\x01\0\0\0\x0balis\0\0\0");
    assert!(DataReferenceBox::decode_exact(short.clone()).is_err());
    assert!(DataReferenceBox::inspect_bytes(short).parsed.is_err());
}
