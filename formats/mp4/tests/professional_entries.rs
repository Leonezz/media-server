use bytes::Bytes;
use mp4_formats::{
    box_type::BoxType,
    boxes::{ColourInformationBox, ColourType, SampleDescriptionBox, SampleEntry},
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

#[test]
fn only_nclx_uses_h273_and_wide_codes_are_never_truncated() {
    let nclx = b"nclx\0\x09\0\x10\0\x0f\x80";
    let nclc = b"nclc\0\x09\0\x10\0\x0f";
    let iso = ColourInformationBox::inspect_slice(nclx);
    let qt = ColourInformationBox::inspect_slice(nclc);
    for (report, raw) in [(&iso, nclx.as_slice()), (&qt, nclc.as_slice())] {
        coverage(&report.tree, raw.len());
        let plain = ColourInformationBox::decode_exact(raw).unwrap();
        assert_eq!(report.parsed.as_ref().unwrap(), &plain);
        assert_eq!(plain.encode_to_bytes().unwrap().as_ref(), raw);
    }
    for (i, (name, code, label)) in [
        ("colour_primaries", 9, "BT.2020"),
        ("transfer_characteristics", 16, "PQ (SMPTE 2084)"),
        ("matrix_coefficients", 15, "IPT-C2"),
    ]
    .into_iter()
    .enumerate()
    {
        let start = 4 + 2 * i;
        field(&iso.tree, name, start, 2, SyntaxValue::UInt(code));
        field(&qt.tree, name, start, 2, SyntaxValue::UInt(code));
        let n = iso.tree.find_by_path(name).unwrap();
        let q = qt.tree.find_by_path(name).unwrap();
        assert_ne!(n.desc.key, q.desc.key);
        assert_eq!(n.value_info().unwrap().label, label);
        assert!(
            n.semantics()
                .refs()
                .any(|r| r.spec == &media_standards::H273_V4)
        );
        let qt_info = q.value_info().unwrap();
        if i == 0 {
            assert_eq!(qt_info.label, "BT.2020");
        } else {
            assert_eq!(qt_info.status, wire_codec::ValueStatus::Reserved);
        }
        let table = q.desc.semantics.values.unwrap();
        assert_ne!(table.name, n.desc.semantics.values.unwrap().name);
        assert_eq!(
            table.lookup(2).unwrap().status,
            wire_codec::ValueStatus::Unspecified
        );
        assert!(table.lookup(65536).is_none());
        assert_eq!(
            q.semantics().refs().next().unwrap().spec,
            &media_standards::QTFF
        );
        assert!(
            q.semantics()
                .refs()
                .all(|r| r.spec == &media_standards::QTFF)
        );
        let mut wide = *nclx;
        wide[start] = 1;
        let report = ColourInformationBox::inspect_slice(&wide);
        let node = report.tree.find_by_path(name).unwrap();
        assert_eq!(node.value, SyntaxValue::UInt(256 + code));
        assert!(node.value_info().is_none());
        let mut wide = *nclc;
        wide[start] = 1;
        let report = ColourInformationBox::inspect_slice(&wide);
        let node = report.tree.find_by_path(name).unwrap();
        assert_eq!(node.value, SyntaxValue::UInt(256 + code));
        assert_eq!(
            node.value_info().unwrap().status,
            wire_codec::ValueStatus::Reserved
        );
        assert_eq!(
            report.parsed.unwrap().encode_to_bytes().unwrap().as_ref(),
            wide
        );
        for cut in [&nclx[..start + 1], &nclc[..start + 1]] {
            let incomplete = ColourInformationBox::inspect_slice(cut);
            assert!(incomplete.parsed.is_err());
            assert!(ColourInformationBox::decode_exact(cut).is_err());
            let partial = incomplete.tree.find_by_path(name).unwrap();
            assert_eq!(partial.status, wire_codec::NodeStatus::Truncated);
            assert!(partial.value_info().is_none());
        }
    }
}

#[test]
fn quicktime_indices_cover_their_own_full_width_tables() {
    use wire_codec::ValueStatus;
    let report = ColourInformationBox::inspect_slice(b"nclc\0\x0c\0\x11\0\x09");
    for (name, label, assigned) in [
        ("colour_primaries", "Display P3", &[1, 5, 6, 9, 11, 12][..]),
        ("transfer_characteristics", "SMPTE ST 428-1", &[1, 7, 17]),
        ("matrix_coefficients", "BT.2020 NCL", &[1, 6, 7, 9]),
    ] {
        let field = report.tree.find_by_path(name).unwrap();
        assert_eq!(field.value_info().unwrap().label, label);
        let table = field.desc.semantics.values.unwrap();
        assert_eq!(table.refs[0].spec, &media_standards::QTFF);
        for code in 0..=u16::MAX {
            let expected = if code == 2 {
                ValueStatus::Unspecified
            } else if assigned.contains(&code) {
                ValueStatus::Assigned
            } else {
                ValueStatus::Reserved
            };
            assert_eq!(
                table.lookup(u64::from(code)).unwrap().status,
                expected,
                "{name} {code}"
            );
        }
    }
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
    for data in [EAC3.to_vec(), visual(b"apch")] {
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
