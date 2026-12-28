use bytes::Bytes;
use mp4_formats::{
    box_type::BoxType,
    boxes::{ColourType, QuickTimeVideoKind, SampleDescriptionBox, SampleEntry},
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
fn quicktime_video_entries_preserve_image_descriptions_without_a_decoder_box() {
    for code in [
        b"jpeg", b"apco", b"apcs", b"apcn", b"apch", b"ap4h", b"ap4x",
    ] {
        let input = Bytes::from(visual(code));
        let r = SampleDescriptionBox::inspect_bytes(input.clone());
        let v = r.parsed.unwrap();
        assert_eq!(
            v,
            SampleDescriptionBox::decode_exact(input.clone()).unwrap()
        );
        coverage(&r.tree, input.len());
        let SampleEntry::QuickTimeVideo {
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
        assert_eq!(matches!(kind, QuickTimeVideoKind::Jpeg), code == b"jpeg");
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
    for code in [b"aprn", b"mjpa", b"mjpb", b"mjp2"] {
        let raw = SampleDescriptionBox::decode_exact(Bytes::from(visual(code))).unwrap();
        assert!(matches!(raw.entries[0], SampleEntry::Unknown { .. }));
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
    for data in [EAC3.to_vec(), visual(b"apch"), visual(b"jpeg")] {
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
    let SampleEntry::QuickTimeVideo { quicktime, .. } = &v.entries[0] else {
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

// The outer description and descriptor lengths are independent of the
// production writer. The ES, DecoderConfig and SL sizes use four bytes,
// as in an FFmpeg mp4v entry. 94 is the first child after the visual header.
fn mp4v(children: &[u8]) -> Vec<u8> {
    let mut v = visual(b"mp4v");
    v.truncate(94);
    v[24..40].fill(0);
    v[91] = 24;
    v.extend(children);
    let size = u32::try_from(v.len() - 8).unwrap();
    v[8..12].copy_from_slice(&size.to_be_bytes());
    v
}

fn visual_esds(oti: u8, specific: &[u8]) -> Vec<u8> {
    let extra = u8::try_from(specific.len()).unwrap();
    let mut es = vec![0, 0, 0, 44 + extra, b'e', b's', b'd', b's', 0, 0, 0, 0];
    es.extend([
        3,
        128,
        128,
        128,
        27 + extra,
        0,
        1,
        0,
        4,
        128,
        128,
        128,
        13 + extra,
    ]);
    es.extend([oti, 0x11, 0, 0, 0, 0, 3, 0x96, 0x60, 0, 3, 0x96, 0x60]);
    es.extend(specific);
    es.extend([6, 128, 128, 128, 1, 2]);
    es
}

#[test]
fn mp4v_binds_the_actual_es_descriptor_without_assuming_an_in_band_header() {
    use mp4_formats::descriptors::{ObjectTypeIndication as Oti, StreamType};
    let path = "entries[0].box_payload.child_box[0].box_payload.esds.es_descriptor.sub_descriptor[0].decoder_config";
    assert_eq!(BoxType::from_fourcc(FourCC::MP4V), BoxType::Mp4v);
    for (code, oti) in [
        (0x20, Oti::Mpeg4Visual),
        (0x60, Oti::Mpeg2VisualSimple),
        (0x61, Oti::Mpeg2VisualMain),
        (0x62, Oti::Mpeg2VisualSnrScalable),
        (0x63, Oti::Mpeg2VisualSpatiallyScalable),
        (0x64, Oti::Mpeg2VisualHigh),
        (0x65, Oti::Mpeg2Visual422),
        (0x6a, Oti::Mpeg1Visual),
        (0xe7, Oti::Other(0xe7)),
    ] {
        let dsi = [5, 128, 128, 128, 5, 0, 0, 1, 0xb0, 0xf1];
        let data = if code == 0x20 { &dsi[..] } else { &[] };
        let v = Bytes::from(mp4v(&visual_esds(code, data)));
        let r = SampleDescriptionBox::inspect_bytes(v.clone());
        let parsed = r.parsed.unwrap();
        assert_eq!(
            parsed,
            SampleDescriptionBox::decode_exact(v.clone()).unwrap()
        );
        let entry = &parsed.entries[0];
        assert_eq!(entry.format(), FourCC::MP4V);
        assert_eq!(entry.data_reference_index(), 1);
        let dc = entry.es_decoder_config().unwrap();
        assert_eq!(dc.object_type_indication, oti);
        assert_eq!(u8::from(oti), code);
        assert_eq!(oti.is_mpeg2_visual(), (0x60..=0x65).contains(&code));
        assert_eq!(dc.stream_type, StreamType::VisualStream);
        assert_eq!(entry.decoder_record().map(Bytes::as_ref), data.get(5..));
        coverage(&r.tree, v.len());
        field(
            &r.tree,
            &format!("{path}.object_type_indication"),
            119,
            1,
            SyntaxValue::UInt(code.into()),
        );
        let stream = r
            .tree
            .find_by_path(&format!("{path}.stream_flags.stream_type"))
            .unwrap();
        assert_eq!(stream.span.start, BitPos::new(120, 0));
        assert_eq!(stream.span.end, BitPos::new(120, 6));
        assert_eq!(
            r.tree.node_at_bit(BitPos::new(120, 5)),
            BitHit::Node(stream.id)
        );
        if !data.is_empty() {
            let d = r
                .tree
                .find_by_path(&format!("{path}.sub_descriptor[0].decoder_specific_info"))
                .unwrap();
            assert_eq!(d.span.byte_range(), 137..142);
            assert_eq!(&v[d.span.byte_range()], &dsi[5..]);
            assert_eq!(r.tree.node_at_bit(BitPos::new(141, 7)), BitHit::Node(d.id));
        }
        let encoded = parsed.encode_to_bytes().unwrap();
        assert_eq!(SampleDescriptionBox::decode_exact(encoded).unwrap(), parsed);
    }
}

#[test]
fn mp4v_does_not_borrow_or_replace_missing_truncated_or_duplicate_records() {
    use std::collections::VecDeque;
    let es = visual_esds(0x20, &[5, 2, 0x12, 0x34]);
    let raw = Bytes::from(mp4v(&es));
    let parsed = SampleDescriptionBox::decode_exact(raw.clone()).unwrap();
    for end in 0..raw.len() {
        let cut = raw.slice(..end);
        let a = SampleDescriptionBox::decode_exact(cut.clone()).unwrap_err();
        let r = SampleDescriptionBox::inspect_bytes(cut);
        assert_eq!(
            std::mem::discriminant(&a),
            std::mem::discriminant(&r.parsed.unwrap_err())
        );
        assert!(!r.tree.diagnostics.is_empty(), "{end}");
        if end != 0 {
            let mut buf = VecDeque::with_capacity(raw.len() + 1);
            let lead = buf.capacity() - end;
            buf.resize(lead, 0);
            buf.extend(&raw[..end]);
            buf.drain(..lead);
            buf.extend(&raw[end..]);
            assert_eq!(buf.as_slices().0.len(), end);
            assert_eq!(SampleDescriptionBox::decode_exact(buf).unwrap(), parsed);
        }
    }
    let mut trailing = raw.to_vec();
    trailing.push(0);
    assert!(SampleDescriptionBox::decode_exact(&trailing[..]).is_err());
    assert!(
        SampleDescriptionBox::inspect_slice(&trailing)
            .parsed
            .is_err()
    );
    let mut inner = es.clone();
    inner[3] += 1;
    inner.push(0);
    let mut wrong = es.clone();
    wrong[24] += 12; // The decoder descriptor cannot extend into another box.
    let mut two = es.clone();
    two[3] += 18;
    two[16] += 18;
    two.splice(42..42, es[20..38].iter().copied());
    two[42 + 4] = 13;
    for (children, bad_tag) in [
        (vec![], None),
        ([es.as_slice(), &es].concat(), None),
        (inner, None),
        (wrong, None),
        (two, Some(94 + 42)),
        (visual_esds(0x20, &[5, 2, 0, 0, 5, 1, 0]), Some(94 + 42)),
    ] {
        let v = Bytes::from(mp4v(&children));
        let err = SampleDescriptionBox::decode_exact(v.clone()).unwrap_err();
        let r = SampleDescriptionBox::inspect_bytes(v);
        assert_eq!(
            std::mem::discriminant(&err),
            std::mem::discriminant(&r.parsed.unwrap_err())
        );
        assert!(!r.tree.diagnostics.is_empty());
        if let Some(at) = bad_tag {
            assert!(matches!(err, Mp4FormatError::InvalidDescriptor { .. }));
            let d = &r.tree.diagnostics[0];
            assert_eq!(d.span.byte_range(), at..at + 1);
            assert_eq!(r.tree.get(d.node_id).unwrap().name(), "sub_tag");
        }
    }
}
