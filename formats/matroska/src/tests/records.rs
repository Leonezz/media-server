use super::{coverage, split_at};
use crate::*;
use bytes::Bytes;
use wire_codec::{BitHit, NodeStatus, SyntaxValue, WireDecodeWith, WireInspectWith};

const DOC: &[u8] = b"\x1a\x45\xdf\xa3\x87\x42\x82\x84webm";
const SEGMENT: &[u8] = b"\x18\x53\x80\x67\xff";
const CLUSTER: &[u8] = b"\x1f\x43\xb6\x75\xff";
const TIME: &[u8] = b"\xe7\x81\x42";

fn element(id: &[u8], body: &[u8]) -> Vec<u8> {
    assert!(body.len() < 127);
    [id, &[0x80 | body.len() as u8], body].concat()
}

fn check(raw: &[u8]) -> Record {
    let limit = SizeLimit::default();
    let report = Record::inspect_bytes_with(Bytes::copy_from_slice(raw), limit);
    let expected = report.parsed.unwrap();
    coverage(&report.tree, raw.len());
    for cut in 0..=raw.len() {
        assert_eq!(
            Record::decode_with_exact(split_at(raw, cut), limit).unwrap(),
            expected
        );
        if cut == raw.len() {
            break;
        }
        let (plain, inspected) = (
            Record::decode_with_prefix(&raw[..cut], limit),
            Record::inspect_prefix_with(Bytes::copy_from_slice(&raw[..cut]), limit),
        );
        let err = plain.unwrap_err();
        assert_eq!(
            std::mem::discriminant(&err),
            std::mem::discriminant(&inspected.0.parsed.unwrap_err())
        );
        assert!(
            inspected
                .0
                .tree
                .nodes
                .iter()
                .any(|n| n.status == NodeStatus::Truncated),
            "{cut} {:?}",
            inspected.0.tree
        );
    }
    let extra = Bytes::from([raw, &[0xec, 0x80]].concat());
    let (v, rest) = Record::decode_with_prefix(extra.clone(), limit).unwrap();
    let (r, tail) = Record::inspect_prefix_with(extra.clone(), limit);
    assert_eq!(v, expected);
    assert_eq!(r.parsed.unwrap(), expected);
    assert_eq!(&rest[..], &[0xec, 0x80]);
    assert_eq!(tail, rest);
    assert!(Record::decode_with_exact(extra.clone(), limit).is_err());
    assert!(Record::inspect_bytes_with(extra, limit).parsed.is_err());
    expected
}

#[test]
fn track_fields_have_nested_locations_and_private_bytes_stay_in_the_parent() {
    let body = b"\xd7\x81\x05\x73\xc5\x81\x07\x83\x81\x01\x86\x85V_VP9\x63\xa2\x82\xaa\xbb";
    let video = element(
        &[0xe0],
        b"\xb0\x82\x02\xd0\xba\x82\x01\xe0\x55\xb0\x88\x55\xba\x81\x10\x55\xbb\x81\x09",
    );
    let raw = Bytes::from(element(&[0xae], &[body.as_slice(), &video].concat()));
    let Value::Track(t) = check(&raw).value else {
        panic!()
    };
    assert_eq!(
        (t.number, t.uid, t.track_type, t.codec_id.as_str()),
        (5, 7, 1, "V_VP9")
    );
    assert_eq!(&body[t.codec_private.unwrap()], &[0xaa, 0xbb]);
    let picture = t.video.unwrap();
    assert_eq!((picture.width, picture.height), (720, 480));
    assert_eq!(
        picture.colour,
        Some(Colour {
            matrix: 2,
            transfer: 16,
            primaries: 9,
            range: 0,
            bits_per_channel: None
        })
    );
    let report = Record::inspect_bytes_with(raw.clone(), SizeLimit::default());
    for (path, range, n) in [
        ("body.child[0].value.track_number", 4..5, 5),
        (
            "body.child[5].value.video.child[0].value.pixel_width",
            28..30,
            720,
        ),
        (
            "body.child[5].value.video.child[2].value.colour.child[0].value.transfer_characteristics",
            40..41,
            16,
        ),
    ] {
        let node = report.tree.find_by_path(path).unwrap();
        assert_eq!(node.span.byte_range(), range.clone());
        assert_eq!(
            raw[range].iter().fold(0u64, |n, &b| n * 256 + u64::from(b)),
            n
        );
        assert_eq!(node.value, SyntaxValue::UInt(n));
        assert_eq!(
            report.tree.node_at_bit(node.span.start),
            BitHit::Node(node.id)
        );
    }
}

#[test]
fn registered_track_values_retain_unknown_codes_and_reclaimed_spellings() {
    use wire_codec::ValueStatus;

    let header = Record::inspect_bytes_with(Bytes::from_static(DOC), SizeLimit::default());
    let doc_type = header.tree.find_by_path("doc_type").unwrap();
    assert_eq!(doc_type.value_info().unwrap().label, "WebM");
    assert_eq!(doc_type.value_info().unwrap().status, ValueStatus::Reserved);
    assert!(header.parsed.is_ok());

    let fields = b"\xd7\x81\x01\x73\xc5\x81\x02\x83\x81\x01\x86\x85V_VP9";
    let video = element(
        &[0xe0],
        b"\xb0\x81\x10\xba\x81\x09\x53\xc0\x81\x01\x55\xb0\x84\x55\xb9\x81\x03",
    );
    let raw = element(&[0xae], &[fields.as_slice(), &video].concat());
    let report = Record::inspect_bytes_with(Bytes::from(raw), SizeLimit::default());
    assert!(report.parsed.is_ok());
    for (field, label) in [
        ("track_type", "Video"),
        ("codec_id", "VP9"),
        ("alpha_mode", "Present"),
        ("range", "Derived"),
    ] {
        let node = report.tree.find_by_path(field).unwrap();
        assert_eq!(node.value_info().unwrap().label, label);
    }
    let ranges = Colour::F.range.descriptor().semantics.values.unwrap();
    assert_eq!(ranges.lookup(0).unwrap().status, ValueStatus::Unspecified);
    assert!(ranges.lookup(4).is_none());
    let codecs = Track::F.codec_id.descriptor().semantics.values.unwrap();
    assert_eq!(
        codecs.lookup_text("S_ASS").unwrap().status,
        ValueStatus::Deprecated
    );
    assert_eq!(
        codecs.lookup_text("S_TEXT/ASS").unwrap().status,
        ValueStatus::Assigned
    );
    assert_eq!(
        codecs.lookup_text(VVC_CODEC_ID).unwrap().label,
        "VVC / H.266"
    );
    assert!(codecs.lookup_text("v_vp9").is_none());

    let other = element(
        &[0xae],
        b"\xd7\x81\x01\x73\xc5\x81\x02\x83\x81\x77\x86\x85X_FOO",
    );
    let report = Record::inspect_bytes_with(Bytes::from(other), SizeLimit::default());
    let Value::Track(t) = report.parsed.unwrap().value else {
        panic!()
    };
    assert_eq!((t.track_type, t.codec_id.as_str()), (0x77, "X_FOO"));
    for field in ["track_type", "codec_id"] {
        assert!(
            report
                .tree
                .find_by_path(field)
                .unwrap()
                .value_info()
                .is_none()
        );
    }
}

#[test]
fn colour_uses_only_the_codes_listed_in_the_matroska_tables() {
    let body = b"\xd7\x81\x05\x73\xc5\x81\x07\x83\x81\x01\x86\x85V_VP9";
    let mut video = b"\xb0\x82\x02\xd0\xba\x82\x01\xe0".to_vec();
    let colour = b"\x55\xb1\x81\x0e\x55\xba\x81\x10\x55\xbb\x81\x16";
    video.extend(element(&[0x55, 0xb0], colour));
    let raw = Bytes::from(element(
        &[0xae],
        &[body.as_slice(), &element(&[0xe0], &video)].concat(),
    ));
    let report = Record::inspect_bytes_with(raw.clone(), SizeLimit::default());
    assert_eq!(report.parsed.unwrap(), check(&raw));
    for (name, count, code, next, table) in [
        ("matrix_coefficients", 15, 14, 15, "Table 12"),
        ("transfer_characteristics", 19, 16, 19, "Table 16"),
        ("primaries", 14, 22, 13, "Table 17"),
    ] {
        let node = report.tree.nodes.iter().find(|n| n.name() == name).unwrap();
        let values = node.desc.semantics.values.unwrap();
        assert_eq!(values.entries().len(), count);
        assert_eq!(values.refs[0].spec, &media_standards::RFC9559);
        assert_eq!(values.refs[0].clause, Some(table));
        assert_eq!(node.value, SyntaxValue::UInt(code));
        assert_eq!(
            node.value_info().unwrap().status,
            wire_codec::ValueStatus::Assigned
        );
        assert!(values.lookup(next).is_none());
        assert!(values.lookup(256 + code).is_none());
        assert_eq!(
            report.tree.node_at_bit(node.span.start),
            BitHit::Node(node.id)
        );
    }
}

#[test]
fn header_versions_and_nondefault_scale_do_not_change_track_ticks() {
    let doc = element(
        &[0x1a, 0x45, 0xdf, 0xa3],
        b"\x42\x82\x88matroska\x42\x87\x81\x09\x42\x85\x81\x04\x42\xf3\x81\x01",
    );
    let Value::Header(h) = check(&doc).value else {
        panic!()
    };
    assert_eq!(
        (h.kind, h.version, h.read_version),
        (DocType::Matroska, 9, 4)
    );
    let input = Bytes::from([&doc[..], SEGMENT, b"\xec\x40\x00"].concat());
    assert!(matches!(
        error(input).source,
        MatroskaError::Width { maximum: 1, .. }
    ));
    let info = element(
        &[0x15, 0x49, 0xa9, 0x66],
        b"\x2a\xd7\xb1\x82\x03\xe8\x44\x89\x84\x40\x60\0\0",
    );
    assert_eq!(
        check(&info).value,
        Value::Info(Info {
            timestamp_scale: 1000,
            duration: Some(3.5),
            title: None,
            muxing_app: None,
            writing_app: None,
            date_utc: None,
            segment_uuid: None,
        })
    );
    let track=element(&[0xae],b"\xd7\x81\x01\x73\xc5\x81\x02\x83\x81\x02\x86\x86A_OPUS\x23\x31\x4f\x84\x3f\0\0\0\x56\xaa\x82\x11\x80\x9c\x80\xe1\x88\xb5\x84\x47\x3b\x80\0\x9f\x80");
    let Value::Track(t) = check(&track).value else {
        panic!()
    };
    assert_eq!(t.timestamp_scale, 0.5);
    assert_eq!(t.codec_delay_ns, 4480);
    assert!(t.lacing);
    assert_eq!(
        t.audio.unwrap(),
        Audio {
            sampling_frequency: 48000.,
            output_sampling_frequency: 48000.,
            channels: 1,
            bit_depth: None
        }
    );
}

#[test]
fn nested_block_preserves_signed_fields_and_relative_offsets() {
    let body =
        b"\x9b\x81\x02\xa1\x89\x81\xff\xfe\x04\x01ABCD\xfb\x81\xff\x75\xa2\x82\xfe\x80\xa4\x81!";
    let record = check(&element(&[0xa0], body));
    let Value::Frames(f) = record.value else {
        panic!()
    };
    assert!(!f.is_keyframe());
    assert_eq!(f.references, vec![-1]);
    assert_eq!(f.block.timestamp, -2);
    assert_eq!(f.discard_padding_ns, -384);
    assert_eq!(f.duration_ticks, Some(2));
    assert_eq!(&body[f.codec_state.unwrap()], b"!");
    assert_eq!(f.block_offset, 5);
    assert_eq!(f.block.frames, [5..7, 7..9]);
    assert_eq!(&body[f.block_offset..][f.block.frames[1].clone()], b"CD");
    let Value::Frames(f) = check(b"\xa0\x87\xa1\x85\x81\0\0\0X").value else {
        panic!()
    };
    assert!(f.is_keyframe());
}

#[test]
fn wrapped_tracks_and_block_additions_have_separate_data_ranges() {
    let head = b"\xd7\x81\x01\x73\xc5\x81\x02\x83\x81\x01\x86\x85V_VP9";
    let compressed = element(&[0x62, 0x40], b"\x50\x34\x88\x42\x54\x81\x03\x42\x55\x81!");
    let encrypted=element(&[0x62,0x40],b"\x50\x31\x81\x01\x50\x33\x81\x01\x50\x35\x8f\x47\xe1\x81\x05\x47\xe2\x81X\x47\xe7\x84\x47\xe8\x81\x01");
    let wrappers = [&compressed[..], &encrypted].concat();
    let track = [head.as_slice(), &element(&[0x6d, 0x80], &wrappers)].concat();
    let Value::Track(t) = check(&element(&[0xae], &track)).value else {
        panic!()
    };
    let encodings = t.content_encodings.unwrap();
    assert_eq!(&track[encodings.range], &wrappers);
    assert_eq!(encodings.items.len(), 2);
    let comp = encodings.items[0].compression.as_ref().unwrap();
    assert_eq!(comp.algorithm, CompressionAlgorithm::HeaderStripping);
    assert_eq!(&track[comp.settings.clone().unwrap()], b"!");
    let second = &encodings.items[1];
    assert_eq!(second.order, 1);
    assert_eq!(second.kind, EncodingType::Encryption);
    assert_eq!(second.scope.bits(), EncodingScope::FRAMES);
    let enc = second.encryption.as_ref().unwrap();
    assert_eq!(enc.algorithm, EncryptionAlgorithm::Aes);
    assert_eq!(enc.cipher_mode, Some(CipherMode::Ctr));
    assert_eq!(&track[enc.key_id.clone().unwrap()], b"X");
    let additions = element(
        &[0x75, 0xa1],
        b"\xa6\x86\xee\x81\x02\xa5\x81!\xa6\x83\xa5\x81?",
    );
    let group = [&b"\xa1\x85\x81\0\0\0Z"[..], &additions].concat();
    let Value::Frames(f) = check(&element(&[0xa0], &group)).value else {
        panic!()
    };
    assert_eq!(f.additions.len(), 2);
    for (item, id, value) in [(&f.additions[0], 2, b"!"), (&f.additions[1], 1, b"?")] {
        assert_eq!(item.id, id);
        assert_eq!(&group[item.data.clone()], value);
    }
}

#[test]
fn unsupported_document_type_is_invalid_at_its_exact_wire_field() {
    let raw = b"\x1a\x45\xdf\xa3\x87\x42\x82\x84abcd";
    let limit = SizeLimit::default();
    for cut in 0..=raw.len() {
        assert!(matches!(
            Record::decode_with_exact(split_at(raw, cut), limit),
            Err(MatroskaError::DocType)
        ));
    }
    let report = Record::inspect_bytes_with(Bytes::from_static(raw), limit);
    assert!(matches!(report.parsed, Err(MatroskaError::DocType)));
    let node = report
        .tree
        .find_by_path("body.child[0].value.doc_type")
        .unwrap();
    assert_eq!(node.status, NodeStatus::Invalid);
    assert_eq!(node.span.byte_range(), 8..12);
    assert_eq!(
        report.tree.node_at_bit(node.span.start),
        BitHit::Node(node.id)
    );
}

#[test]
fn oversized_fields_fail_before_unbounded_child_storage() {
    let mut raw = vec![0x15, 0x49, 0xa9, 0x66, 0x60, 0x02];
    for _ in 0..4097 {
        raw.extend_from_slice(&[0xec, 0x80]);
    }
    assert!(matches!(
        Record::decode_with_exact(raw.as_slice(), SizeLimit::default()),
        Err(MatroskaError::Limit { limit: 4096, .. })
    ));
    let mut raw = vec![0xae, 0x50, 0x04, 0x86, 0x50, 0x01];
    raw.resize(6 + 4097, b'x');
    assert!(matches!(
        Record::decode_with_exact(raw.as_slice(), SizeLimit::default()),
        Err(MatroskaError::Limit { limit: 4096, .. })
    ));
}

fn error(bytes: Bytes) -> ReadError {
    let mut reader = Reader::new(bytes);
    let err = reader
        .by_ref()
        .find_map(std::result::Result::err)
        .expect("must be rejected");
    assert!(reader.next().is_none());
    err
}

#[test]
fn live_segment_ends_unknown_cluster_only_at_a_real_sibling() {
    let entry = element(
        &[0xae],
        b"\xd7\x81\x01\x73\xc5\x81\x01\x83\x81\x11\x86\x84S_QQ",
    );
    let tracks = element(&[0x16, 0x54, 0xae, 0x6b], &entry);
    let block = element(&[0xa3], &[&b"\x81\0\0\x80"[..], CLUSTER].concat());
    let raw = Bytes::from(
        [
            DOC,
            SEGMENT,
            &tracks,
            CLUSTER,
            TIME,
            &block,
            b"\xec\x80",
            CLUSTER,
            TIME,
            b"\x1c\x53\xbb\x6b\x80",
        ]
        .concat(),
    );
    let mut offset = 0;
    let mut ids = Vec::new();
    for item in Reader::new(raw.clone()) {
        let item = item.unwrap();
        ids.push(item.record.header.id);
        assert_eq!(item.range.start, offset);
        offset = item.range.end;
        assert_eq!(check(&raw[item.range]), item.record);
    }
    assert_eq!(offset, raw.len());
    assert_eq!(
        ids,
        [
            0x1a45dfa3, 0x18538067, 0x1654ae6b, 0xae, 0x1f43b675, 0xe7, 0xa3, 0xec, 0x1f43b675,
            0xe7, 0x1c53bb6b
        ]
    );
}

#[test]
fn invalid_nesting_and_bounds_never_borrow_from_a_sibling() {
    for tail in [
        &b"\x1f\x43\xb6\x75\x82\xe7\x81\x42"[..],
        b"\x1f\x43\xb6\x75\x87\xe7\x81\x42",
        b"\x1f\x43\xb6\x75\x80",
        b"\x16\x54\xae\x6b\x80",
        b"\x1f\x43\xb6\x75\xff\xe7\x80\xe7\x80",
        b"\x1f\x43\xb6\x75\x88\xe7\x80\x1c\x53\xbb\x6b\x81x",
        b"\xa3\x85\x81\0\0\x80x",
        b"\x1a\x45\xdf\xa3\x87\x42\x82\x84webm",
    ] {
        let err = error(Bytes::from([DOC, SEGMENT, tail].concat()));
        assert!(err.offset >= DOC.len() + SEGMENT.len());
    }
    assert!(matches!(
        error(Bytes::copy_from_slice(DOC)).source,
        MatroskaError::Missing { id: 0x18538067 }
    ));
    for bad in [
        &b"\x42\x82\x84test"[..],
        b"\x42\x82\x84webm\x42\x82\x84webm",
        b"\x42\x82\x84webm\x42\xf2\x81\x05",
        b"\x42\x82\x84webm\x42\x85\x81\x05",
    ] {
        let doc = element(&[0x1a, 0x45, 0xdf, 0xa3], bad);
        assert_eq!(error(doc.into()).offset, 0);
    }
}

#[test]
fn document_and_segment_keep_values_previously_consumed_as_annotations() {
    let header = element(
        &[0x1a, 0x45, 0xdf, 0xa3],
        b"\x42\x86\x81\x02\x42\xf7\x81\x01\x42\xf2\x81\x04\x42\xf3\x81\x06\x42\x82\x84webm",
    );
    let Value::Header(doc) = check(&header).value else {
        panic!()
    };
    assert_eq!(
        (
            doc.ebml_version,
            doc.ebml_read_version,
            doc.ebml_max_id_length,
            doc.size_limit.0
        ),
        (2, 1, 4, 6)
    );
    let body = [
        element(&[0x7b, 0xa9], "片名".as_bytes()),
        element(&[0x4d, 0x80], b"mux"),
        element(&[0x57, 0x41], b"app"),
        element(&[0x44, 0x61], &(-123_i64).to_be_bytes()),
        element(&[0x73, 0xa4], &[7; 16]),
    ]
    .concat();
    let info_id = [0x15, 0x49, 0xa9, 0x66];
    let raw = element(&info_id, &body);
    let Value::Info(info) = check(&raw).value else {
        panic!()
    };
    assert_eq!(info.title.as_deref(), Some("片名"));
    assert_eq!(info.muxing_app.as_deref(), Some("mux"));
    assert_eq!(info.writing_app.as_deref(), Some("app"));
    assert_eq!(info.date_utc, Some(-123));
    assert_eq!(info.segment_uuid, Some([7; 16]));
    let r = Record::inspect_bytes_with(Bytes::from(raw.clone()), SizeLimit::default());
    let field = r.tree.find_by_path("body.child[3].value.date_utc").unwrap();
    assert_eq!(&raw[field.span.byte_range()], &(-123_i64).to_be_bytes());
    assert_eq!(r.tree.node_at_bit(field.span.start), BitHit::Node(field.id));
    let dup = element(
        &info_id,
        &[body, element(&[0x7b, 0xa9], b"second")].concat(),
    );
    assert!(matches!(
        Record::decode_with_exact(dup.as_slice(), SizeLimit::default()),
        Err(MatroskaError::Duplicate { id: 0x7ba9 })
    ));
    assert!(matches!(
        Record::inspect_bytes_with(Bytes::from(dup), SizeLimit::default()).parsed,
        Err(MatroskaError::Duplicate { id: 0x7ba9 })
    ));
}

#[test]
fn track_language_defaults_do_not_create_source_fields() {
    let head = b"\xd7\x81\x01\x73\xc5\x81\x02\x83\x81\x01\x86\x85V_VP9";
    for (fields, legacy, bcp47, effective) in [
        (&b""[..], None, None, "eng"),
        (b"\x22\xb5\x9c\x80", Some(""), None, "eng"),
        (b"\x22\xb5\x9c\x83und", Some("und"), None, "und"),
        (b"\x22\xb5\x9d\x85pt-BR", None, Some("pt-BR"), "pt-BR"),
    ] {
        let raw = element(&[0xae], &[head.as_slice(), fields].concat());
        let Value::Track(track) = check(&raw).value else {
            panic!()
        };
        assert_eq!(track.language.as_deref(), legacy);
        assert_eq!(track.language_bcp47.as_deref(), bcp47);
        assert_eq!(track.effective_language(), effective);
        let report = Record::inspect_bytes_with(Bytes::from(raw), SizeLimit::default());
        for (field, expected) in [("language", legacy), ("language_bcp47", bcp47)] {
            let node = report.tree.find_by_path(field);
            assert_eq!(node.is_some(), expected.is_some());
            if let Some(text) = expected {
                let node = node.unwrap();
                assert_eq!(node.value, SyntaxValue::Text(text.into()));
                assert_eq!(node.span.effective_bits as usize, text.len() * 8);
            }
        }
    }
}

#[test]
fn track_languages_and_nested_extensions_retain_distinct_source_ranges() {
    let head = b"\xd7\x81\x01\x73\xc5\x81\x02\x83\x81\x01\x86\x85V_VP9";
    let video = element(
        &[0xe0],
        b"\xbf\x84\x01\x02\x03\x04\xb0\x81\x10\xba\x81\x09\x41\x42\x83abc",
    );
    let body = [
        head.as_slice(),
        b"\x22\xb5\x9d\x85zh-CN\x22\xb5\x9c\x83chi",
        &video,
        b"\x41\x43\x83abc",
    ]
    .concat();
    let raw = element(&[0xae], &body);
    let record = check(&raw);
    let Value::Track(track) = record.value else {
        panic!()
    };
    assert_eq!(track.language.as_deref(), Some("chi"));
    assert_eq!(track.language_bcp47.as_deref(), Some("zh-CN"));
    assert_eq!(track.effective_language(), "zh-CN");
    assert_eq!(record.extras.len(), 3);
    assert_eq!(record.extras[0].crc32, Some(0x04030201));
    for (item, id) in record.extras[1..].iter().zip([0x4142, 0x4143]) {
        assert_eq!(item.header.id, id);
        assert_eq!(&body[item.value.clone()], b"abc");
    }
    assert!(record.extras[1].value.end < record.extras[2].value.start);
    let r = Record::inspect_bytes_with(Bytes::from(raw), SizeLimit::default());
    let n = r
        .tree
        .find_by_path("body.child[6].value.video.child[3].value.extension")
        .unwrap();
    assert_eq!(
        n.span.byte_range().start,
        record.header_len + record.extras[1].value.start
    );
}

#[test]
fn transformations_check_nested_duplicates_and_late_discriminators() {
    let head = b"\xd7\x81\x01\x73\xc5\x81\x02\x83\x81\x01\x86\x85V_VP9";
    let track = |entries: &[u8]| {
        element(
            &[0xae],
            &[head.as_slice(), &element(&[0x6d, 0x80], entries)].concat(),
        )
    };
    let encoding = |body: &[u8]| element(&[0x62, 0x40], body);
    let late =
        encoding(b"\x50\x35\x8b\x47\xe7\x84\x47\xe8\x81\x02\x47\xe1\x81\x05\x50\x33\x81\x01");
    let report = Record::inspect_bytes_with(Bytes::from(track(&late)), SizeLimit::default());
    assert!(report.parsed.is_ok());
    for (field, label) in [
        ("content_encoding_type", "Encryption"),
        ("content_enc_algo", "Aes"),
        ("aes_settings_cipher_mode", "Cbc"),
    ] {
        let node = report.tree.find_by_path(field).unwrap();
        assert_eq!(node.value_info().unwrap().label, label);
        assert!(
            node.desc
                .semantics
                .values
                .unwrap()
                .lookup(u64::MAX)
                .is_none()
        );
    }
    assert_eq!(EncodingType::from(2), EncodingType::Other(2));
    assert_eq!(CipherMode::from(3), CipherMode::Other(3));
    assert!(wire_codec::InspectLabel::value_info(&CompressionAlgorithm::Other(4)).is_none());
    let Value::Track(t) = check(&track(&late)).value else {
        panic!()
    };
    let entry = t.content_encodings.unwrap().items.remove(0);
    assert_eq!(entry.encryption.unwrap().cipher_mode, Some(CipherMode::Cbc));
    let compressed = encoding(b"\x50\x34\x80");
    for entries in [
        [compressed.clone(), compressed].concat(),
        encoding(b"\x50\x34\x88\x42\x54\x81\x03\x42\x54\x81\x00"),
        encoding(b"\x50\x33\x81\x01"),
        encoding(b"\x50\x35\x87\x47\xe7\x84\x47\xe8\x81\x01\x50\x33\x81\x01"),
        encoding(b"\x50\x35\x8b\x47\xe7\x84\x47\xe8\x81\x00\x47\xe1\x81\x05\x50\x33\x81\x01"),
    ] {
        let raw = track(&entries);
        let err = Record::decode_with_exact(raw.as_slice(), SizeLimit::default()).unwrap_err();
        let inspected = Record::inspect_bytes_with(Bytes::from(raw), SizeLimit::default())
            .parsed
            .unwrap_err();
        assert_eq!(
            std::mem::discriminant(&err),
            std::mem::discriminant(&inspected)
        );
    }
}

#[test]
fn extensions_are_bounded_across_sibling_masters() {
    fn master(id: u8, data: &[u8]) -> Vec<u8> {
        let size = u16::try_from(data.len()).unwrap();
        assert!(size < 0x3fff);
        [&[id][..], &(0x4000 | size).to_be_bytes(), data].concat()
    }
    let ext = b"\x41\x42\x80".repeat(2049);
    let video = master(
        0xe0,
        &[b"\xb0\x81\x01\xba\x81\x01".as_slice(), &ext].concat(),
    );
    let audio = master(0xe1, &ext);
    let track = master(0xae, &[video, audio].concat());
    let plain = Record::decode_with_exact(track.as_slice(), SizeLimit::default()).unwrap_err();
    let report = Record::inspect_bytes_with(Bytes::from(track), SizeLimit::default());
    for error in [plain, report.parsed.unwrap_err()] {
        assert!(matches!(
            error,
            MatroskaError::Limit {
                what: "supplemental elements per record",
                limit: 4096
            }
        ));
    }
}
