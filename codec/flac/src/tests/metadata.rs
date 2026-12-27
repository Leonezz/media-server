use super::{
    EXAMPLE,
    ancillary::{cue, picture},
    check_record, invalid,
};
use crate::{BlockType, FlacError, Metadata, MetadataBlock, Speaker};
use bytes::Bytes;
use wire_codec::{
    BitHit, BitPos, ByteReader, InspectOptions, NodeStatus, PayloadProgress, SyntaxValue,
    TableSelection, WireCodecError, WireDecode, WireInspect,
};
use yams_diagnostics::{DiagnosticReport, find_source};

fn sequence(extra: &[(u8, &[u8])]) -> Vec<u8> {
    let mut v = EXAMPLE[4..42].to_vec();
    let mut last = 0;
    for &(kind, bytes) in extra {
        v[last] &= 0x7f;
        last = v.len();
        v.push(kind | 0x80);
        v.extend(&(bytes.len() as u32).to_be_bytes()[1..]);
        v.extend(bytes);
    }
    v
}
fn table(samples: &[u64]) -> Vec<u8> {
    let mut v = Vec::new();
    for (i, sample) in samples.iter().enumerate() {
        v.extend(sample.to_be_bytes());
        v.extend((i as u64 * 1024).to_be_bytes());
        v.extend(4096u16.to_be_bytes());
    }
    v
}
fn tags(mask: &str) -> Vec<u8> {
    let mut v = b"\x01\0\0\0v\x01\0\0\0".to_vec();
    let text = format!("WAVEFORMATEXTENSIBLE_CHANNEL_MASK={mask}");
    v.extend((text.len() as u32).to_le_bytes());
    v.extend(text.as_bytes());
    v
}
#[test]
fn the_first_block_stops_at_the_native_frame_and_retains_length_evidence() {
    let (value, tree) = check_record::<Metadata>(&EXAMPLE[4..42]);
    assert!(value.additional_blocks().is_empty());
    assert_eq!(value.stream_info(), &super::valid_info());
    assert_eq!(
        value.channel_layout().unwrap(),
        [Speaker::FrontLeft, Speaker::FrontRight]
    );
    let raw = Bytes::from_static(&EXAMPLE[4..]);
    let (parsed, suffix) = Metadata::decode_prefix(raw.clone()).unwrap();
    let (report, tail) = Metadata::inspect_prefix(raw);
    assert_eq!(suffix, tail);
    assert_eq!(tail.as_ref(), &EXAMPLE[42..]);
    assert_eq!(parsed, report.parsed.unwrap());
    let last = tree.find_by_path("blocks[0].header.is_last").unwrap();
    assert_eq!(last.span.start, BitPos::new(0, 0));
    assert_eq!(last.span.end, BitPos::new(0, 1));
    assert_eq!(tree.node_at_bit(last.span.start), BitHit::Node(last.id));
    let field = tree.find_by_path("blocks[0].length").unwrap();
    assert_eq!(field.span.byte_range(), 1..4);
    assert_eq!(field.value, SyntaxValue::UInt(34));
    let bound = tree.length_bound(field.id).unwrap();
    assert_eq!(bound.progress, PayloadProgress::Consumed(34));
    assert_eq!(
        bound.payload,
        tree.find_by_path("blocks[0].stream_info").unwrap().id
    );
    let channels = tree
        .find_by_path("blocks[0].stream_info.properties.channels_minus_one")
        .unwrap();
    assert_eq!(channels.span.start, BitPos::new(16, 4));
    assert_eq!(
        tree.node_at_bit(channels.span.start),
        BitHit::Node(channels.id)
    );
    for code in 0..=u8::MAX {
        if code <= 126 {
            assert_eq!(u8::from(BlockType::try_from(code).unwrap()), code);
        } else {
            assert!(matches!(BlockType::try_from(code),Err(FlacError::MetadataType(v)) if v==code));
        }
    }
}

#[test]
fn every_defined_block_and_reserved_extensions_keep_their_wire_order() {
    let raw = sequence(&[
        (1, &[]),
        (2, b"TESTprivate"),
        (3, &table(&[0, 4096, u64::MAX, u64::MAX])),
        (4, &tags("0x000c")),
        (5, &cue(false)),
        (6, &picture(3, b"image/png", b"title", b"secret")),
        (7, b"unknown"),
        (126, &[]),
        (1, &[0, 0, 0]),
    ]);
    let (value, t) = check_record::<Metadata>(&raw);
    assert_eq!(t.coverage().opaque_ranges, 2);
    assert!(t.is_partial());
    for (path, data) in [
        ("blocks[2].payload.application.data", b"private".as_slice()),
        ("blocks[7].payload.data", b"unknown"),
        ("blocks[8].payload.data", b""),
    ] {
        let node = t.find_by_path(path).unwrap();
        assert_eq!(node.role(), wire_codec::FieldRole::Opaque);
        assert_eq!(node.is_opaque(), !data.is_empty());
        assert_eq!(&raw[node.span.byte_range()], data);
        if !data.is_empty() {
            assert_eq!(t.node_at_bit(node.span.start), BitHit::Node(node.id));
        }
    }
    let blocks = value.additional_blocks();
    assert_eq!(
        blocks
            .iter()
            .map(|b| u8::from(b.kind()))
            .collect::<Vec<_>>(),
        [1, 2, 3, 4, 5, 6, 7, 126, 1]
    );
    assert!(matches!(blocks[0], MetadataBlock::Padding(0)));
    let MetadataBlock::Application(app) = &blocks[1] else {
        panic!()
    };
    assert_eq!(app.id(), *b"TEST");
    assert_eq!(app.data().as_ref(), b"private");
    let MetadataBlock::SeekTable(points) = &blocks[2] else {
        panic!()
    };
    assert_eq!(points[1].sample_number(), Some(4096));
    assert_eq!(points[2].sample_number(), None);
    assert_eq!(points[3].raw_offset(), 3072);
    assert_eq!(points[3].raw_frame_samples(), 4096);
    let point = t
        .find_by_path("blocks[3].payload.seek_point[1].sample_number")
        .unwrap();
    assert_eq!(point.value, SyntaxValue::UInt(4096));
    assert_eq!(&raw[point.span.byte_range()], &4096u64.to_be_bytes());
    assert_eq!(t.node_at_bit(point.span.start), BitHit::Node(point.id));
    assert_eq!(value.vorbis_comment().unwrap().vendor(), "v");
    assert_eq!(
        value.channel_layout().unwrap(),
        [Speaker::FrontCenter, Speaker::Lfe]
    );
    assert!(
        t.find_by_path("blocks[4].payload.vorbis_comment.entries[0].data.comment.value")
            .is_some()
    );
    assert!(
        t.find_by_path("blocks[5].payload.cue_sheet.tracks[0].indices[0].offset")
            .is_some()
    );
    assert!(
        t.find_by_path("blocks[6].payload.picture.picture_type")
            .is_some()
    );
    let MetadataBlock::Reserved(ext) = &blocks[6] else {
        panic!()
    };
    assert_eq!(u64::from(ext.kind()), 7);
    assert_eq!(ext.data().as_ref(), b"unknown");
    let debug = format!("{value:?} {blocks:?} {app:?} {ext:?}");
    for s in ["private", "secret", "unknown"] {
        assert!(!debug.contains(s));
    }
    let unusual = sequence(&[(4, &tags("0x80000000"))]);
    let (v, _) = check_record::<Metadata>(&unusual);
    assert!(matches!(v.channel_layout(), Err(FlacError::MaskUnknown(_))));
}

#[test]
fn prefix_constraints_fail_before_missing_bodies_and_locate_duplicate_icons() {
    let mut raw = sequence(&[]);
    raw[0] = 0x81;
    invalid::<Metadata>(
        &raw[..1],
        "blocks[0].header.block_type",
        "flac.metadata_first",
    );
    raw[0] = 0xff;
    invalid::<Metadata>(
        &raw[..1],
        "blocks[0].header.block_type",
        "flac.metadata_type",
    );
    raw[0] = 0x80;
    raw[3] = 33;
    invalid::<Metadata>(&raw[..4], "blocks[0].length", "flac.metadata_length");
    for (kind, len) in [(2, 3), (3, 17)] {
        let mut invalid_len = sequence(&[(kind, &[])]);
        invalid_len[41] = len;
        invalid::<Metadata>(&invalid_len, "blocks[1].length", "flac.metadata_length");
    }
    let empty = [0u8; 8];
    for (kind, first) in [(0, &[][..]), (3, &[][..]), (4, &empty[..])] {
        let raw = if kind == 0 {
            sequence(&[(0, &[])])
        } else {
            sequence(&[(kind, first), (kind, &[])])
        };
        let index = if kind == 0 { 1 } else { 2 };
        invalid::<Metadata>(
            &raw[..raw.len() - 3],
            &format!("blocks[{index}].header.block_type"),
            "flac.metadata_duplicate",
        );
    }
    invalid::<Metadata>(
        &sequence(&[(1, &[0, 0, 1])]),
        "blocks[1].payload.padding",
        "flac.metadata_padding",
    );
    for ty in [1, 2] {
        let pic = picture(ty, b"image/png", b"", b"private");
        let raw = sequence(&[(6, &pic), (6, &ty.to_be_bytes())]);
        invalid::<Metadata>(
            &raw,
            "blocks[2].payload.picture.picture_type",
            "flac.duplicate_icon",
        );
    }
    let pics = [1, 2, 3, 3].map(|ty| picture(ty, b"image/png", b"", b"p"));
    check_record::<Metadata>(&sequence(&pics.each_ref().map(|p| (6, p.as_slice()))));
}

#[test]
fn seek_points_stay_sorted_even_across_silent_table_windows() {
    for samples in [[7, 7], [7, 3], [u64::MAX, 0]] {
        let raw = sequence(&[(3, &table(&samples))]);
        invalid::<Metadata>(
            &raw,
            "blocks[1].payload.seek_point[1].sample_number",
            "flac.seek_order",
        );
    }
    let mut values: Vec<_> = (0..32).map(|i| i * 100).collect();
    let opts = || {
        InspectOptions::default()
            .with_table_inline_limit(2)
            .with_table_selection(TableSelection::containing_byte(42 + 16 * 18, 2))
    };
    let raw = sequence(&[(3, &table(&values))]);
    let page = Metadata::inspect_bytes_with_options(raw.clone().into(), opts());
    assert_eq!(
        page.parsed.unwrap(),
        Metadata::decode_exact(&raw[..]).unwrap()
    );
    assert!(!page.tree.omitted_ranges().is_empty());
    let field = page
        .tree
        .find_by_path("blocks[1].payload.seek_point[16].sample_number")
        .unwrap();
    assert_eq!(field.span.byte_range(), 330..338);
    for i in [5, 16, 25] {
        values[i] = values[i - 1];
        let bad = sequence(&[(3, &table(&values))]);
        let report = Metadata::inspect_bytes_with_options(bad.clone().into(), opts());
        for error in [
            report.parsed.unwrap_err(),
            Metadata::decode_exact(&bad[..]).unwrap_err(),
        ] {
            assert_eq!(DiagnosticReport::capture(&error).code(), "flac.seek_order");
        }
        let node = report
            .tree
            .find_by_path(&format!("blocks[1].payload.seek_point[{i}].sample_number"))
            .unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        values[i] = i as u64 * 100;
    }
}

#[test]
fn bounded_children_never_borrow_from_the_next_block() {
    let mut short = tags("0x3");
    short.pop();
    let raw = sequence(&[(4, &short), (2, b"NEXTblock")]);
    let mut plain = ByteReader::new(&raw[..]);
    let err = Metadata::decode(&mut plain).unwrap_err();
    let (report, tail) = Metadata::inspect_prefix(raw.clone().into());
    assert_eq!(plain.into_inner(), tail.as_ref());
    assert_eq!(&tail[4..], b"NEXTblock");
    for error in [report.parsed.unwrap_err(), err] {
        let diag = DiagnosticReport::capture(&error);
        assert!(matches!(
            find_source::<WireCodecError>(&error),
            Some(WireCodecError::UnexpectedEof { .. })
        ));
        assert!(diag.to_string().contains("index=1 offset=38"), "{diag}");
        assert!(!format!("{error:?} {diag}").contains("NEXTblock"));
    }
    let d = report.tree.diagnostics.first().unwrap();
    assert_eq!(d.span.end, BitPos::from_byte(42 + short.len()));
    let mut long = tags("0x3");
    long.push(0xff);
    let raw = sequence(&[(4, &long), (1, &[])]);
    let mut plain = ByteReader::new(&raw[..]);
    let err = Metadata::decode(&mut plain).unwrap_err();
    let (report, tail) = Metadata::inspect_prefix(raw.clone().into());
    assert_eq!(tail.as_ref(), plain.into_inner());
    assert_eq!(tail.as_ref(), &raw[42 + long.len()..]);
    for err in [err, report.parsed.unwrap_err()] {
        assert!(matches!(
            find_source::<WireCodecError>(&err),
            Some(WireCodecError::TrailingBytes(1))
        ));
    }
    let node = report.tree.find_by_path("blocks[1].payload").unwrap();
    assert_eq!(node.status, NodeStatus::Invalid);
    let length = report.tree.find_by_path("blocks[1].length").unwrap();
    assert_eq!(
        report.tree.length_bound(length.id).unwrap().progress,
        PayloadProgress::Consumed(u32::try_from(long.len() - 1).unwrap())
    );
}
