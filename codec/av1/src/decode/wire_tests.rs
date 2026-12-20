use super::{Av1Error, DecodedObu, Decoder, ObuRequest, inspect::Capture};
use tokio_util::bytes::Bytes;
use wire_codec::{
    BitCoding, BitHit, BitPos, ByteReader, NodeStatus, SyntaxValue, WireDecodeWith, WireInspectWith,
};

// libaom, 16x16 constant red. Each temporal unit starts with a delimiter.
const KEY: &[u8] = &[
    0x12, 0x00, 0x0a, 0x0a, 0x00, 0x00, 0x00, 0x01, 0x9f, 0xf9, 0xb5, 0xf3, 0x00, 0x80, 0x32, 0x14,
    0x10, 0x00, 0x80, 0x00, 0x00, 0x14, 0xb9, 0xb9, 0xac, 0x6e, 0x4d, 0x14, 0x5e, 0x91, 0x36, 0xba,
    0xe9, 0xbc, 0x64, 0xa0,
];
const INTER: &[u8] = &[
    0x12, 0x00, 0x32, 0x0c, 0x30, 0x03, 0xc0, 0x80, 0x00, 0x00, 0x46, 0x80, 0x01, 0x00, 0x76, 0x90,
];

fn configured() -> Decoder {
    let mut d = Decoder::new();
    assert!(d.decode(&KEY[..14]).unwrap().is_empty());
    d
}

fn request<'a>(decoder: &'a mut Decoder, cancelled: &'a mut dyn FnMut() -> bool) -> ObuRequest<'a> {
    ObuRequest {
        decoder,
        capture: Capture::Map,
        render: true,
        cancelled,
    }
}

#[test]
fn indexed_and_in_band_configurations_share_one_checked_sequence() {
    use crate::{
        av1c::{Av1CodecConfigurationRecord, Av1SequenceConfig},
        obu::Av1Obu,
    };
    use wire_codec::{WireDecode, WireEncode};

    let obu = Av1Obu::decode_exact(&KEY[2..14]).unwrap();
    let in_band = Av1SequenceConfig::from_obu(&obu).unwrap();
    let mut record = Av1CodecConfigurationRecord::from_sequence_header(
        in_band.sequence(),
        Bytes::from_static(&KEY[2..14]),
    );
    let indexed = record.sequence_config().unwrap().unwrap();
    assert_eq!(in_band, indexed);
    let mut from_record = Decoder::from_av1c(&record.encode_to_bytes().unwrap()).unwrap();
    let mut from_index = Decoder::try_from(&indexed).unwrap();
    let ordinary = from_record.decode(&KEY[14..]).unwrap();
    let replay = from_index.decode(&KEY[14..]).unwrap();
    assert_eq!(ordinary.len(), 1);
    assert_eq!(ordinary, replay);
    // Reject an ambiguous replacement even if its first sequence was valid.
    record.config_obus = [&KEY[2..14], &KEY[2..14]].concat().into();
    assert!(matches!(
        record.sequence_config(),
        Err(crate::errors::Av1CodecError::InvalidConfigObu {
            index: 1,
            offset: 12,
            ..
        })
    ));
    // Preserve the header for inspection without treating a coded picture
    // in a configuration record as a sequence-only initialization.
    record.config_obus = Bytes::from_static(&KEY[2..]);
    let additional = record.sequence_config().unwrap().unwrap();
    assert_eq!(additional.sequence(), indexed.sequence());
    assert!(matches!(
        Decoder::try_from(&additional),
        Err(Av1Error::UnsupportedConfiguration)
    ));
}

#[test]
fn complete_headers_and_partition_symbols_preserve_the_source() {
    let mut normal = configured();
    let mut traced = configured();
    for input in [&KEY[14..], &INTER[2..]] {
        let mut segments = std::collections::VecDeque::with_capacity(input.len());
        segments.resize(input.len() - 2, 0);
        segments.extend(&input[..2]);
        segments.drain(..input.len() - 2);
        segments.extend(&input[2..]);
        let a = DecodedObu::decode_with_exact(segments, request(&mut normal, &mut || false))
            .unwrap()
            .unit
            .unwrap();
        let report = DecodedObu::inspect_slice_with(input, request(&mut traced, &mut || false));
        let b = report.parsed.unwrap().unit.unwrap();
        assert_eq!(a.header, b.header);
        assert_eq!(a.used_slots, b.used_slots);
        assert_eq!(a.reference.planes[0].data, b.reference.planes[0].data);
        assert_eq!((a.header.frame_width, a.header.frame_height), (16, 16));
        let t = report.tree;

        assert_eq!(t.nodes[0].span.byte_range(), 0..input.len());
        assert!(t.diagnostics.is_empty());
        let kind = t.find_by_path("payload.frame_header.frame_type").unwrap();
        assert_eq!(
            kind.value,
            SyntaxValue::UInt(u64::from(input == &INTER[2..]))
        );
        assert_eq!(
            (kind.span.start, kind.span.end),
            (BitPos::new(2, 1), BitPos::new(2, 3))
        );
        assert_eq!(t.node_at_bit(kind.span.start), BitHit::Node(kind.id));
        let tile = t.find_by_path("payload.tile_data[0]").unwrap();
        if input == &KEY[14..] {
            let q = t
                .find_by_path("payload.frame_header.quantization_params.base_q_idx")
                .unwrap();
            assert_eq!(q.value, SyntaxValue::UInt(0));
            assert_eq!(
                (q.span.start, q.span.end),
                (BitPos::new(4, 1), BitPos::new(5, 1))
            );
            assert_eq!(tile.span.byte_range(), 6..22);
            assert_eq!(&input[tile.span.byte_range()], &KEY[20..]);
            let part=t.find_by_path("payload.tile_data[0].symbols.superblock[0].partition_tree.partition_tree.partition_tree.partition").unwrap();
            assert_eq!(part.coding, BitCoding::Arithmetic);
            assert_eq!(part.value, SyntaxValue::UInt(0));
            assert_eq!(
                (part.span.start, part.span.end),
                (BitPos::new(6, 0), BitPos::new(6, 2))
            );
            assert_eq!(t.node_at_bit(part.span.start), BitHit::Node(part.id));
            let stop = t
                .find_by_path("payload.tile_data[0].symbols.trailing_one_bit")
                .unwrap();
            assert_eq!(stop.span.start, BitPos::new(21, 2));
            assert_eq!(stop.value, SyntaxValue::Bool(true));
            assert_eq!(stop.coding, BitCoding::Flag);
            let padding = t
                .find_by_path("payload.tile_data[0].symbols.trailing_zero_bits")
                .unwrap();
            assert_eq!(padding.coding, BitCoding::Bits(5));
            assert_eq!(padding.value, SyntaxValue::UInt(0));
            assert_eq!(padding.span.start, BitPos::new(21, 3));
            assert_eq!(padding.span.end, BitPos::new(22, 0));
            assert!(t.nodes.iter().any(|n| n.desc.name == "coeff_base_eob"));
        } else {
            assert_eq!(tile.span.byte_range(), 12..14);
            let reference = t
                .find_by_path("payload.frame_header.reference_frame[0].ref_frame_idx")
                .unwrap();
            assert_eq!(reference.span.start, BitPos::new(5, 3));
            assert_eq!(reference.value, SyntaxValue::UInt(0));
        }
        let mut ends = vec![None; t.nodes.len()];
        for n in &t.nodes[1..] {
            let parent = n.parent.unwrap().index();
            let cursor = ends[parent].get_or_insert(t.nodes[parent].span.start);
            assert_eq!(*cursor, n.span.start, "{}", t.node_path(n.id));
            *cursor = n.span.end;
        }
        for (n, end) in t.nodes.iter().zip(ends) {
            if let Some(end) = end {
                assert_eq!(n.span.end, end, "{}", t.node_path(n.id));
            }
        }
    }
}

#[test]
fn truncated_picture_obus_preserve_progress_and_prefixes() {
    let frame = &KEY[14..];
    for n in 0..frame.len() {
        let mut plain = configured();
        let mut traced = configured();
        let mut reader = ByteReader::new(&frame[..n]);
        let normal = DecodedObu::decode_with(&mut reader, request(&mut plain, &mut || false));
        let (report, rest) = DecodedObu::inspect_prefix_with(
            Bytes::from_static(&frame[..n]),
            request(&mut traced, &mut || false),
        );
        assert_eq!(reader.into_inner(), rest.as_ref(), "length {n}");
        assert!(normal.is_err());
        assert_eq!(
            normal.as_ref().err().map(std::mem::discriminant),
            report.parsed.as_ref().err().map(std::mem::discriminant),
            "length {n}"
        );
        assert_eq!(
            report.tree.nodes[0].status,
            NodeStatus::Truncated,
            "length {n}"
        );
        if n >= 2 {
            assert_eq!(
                report.tree.find_by_path("obu_size").unwrap().value,
                SyntaxValue::UInt(20)
            );
            let node = report.tree.find_by_path("payload").unwrap();
            assert_eq!(node.status, NodeStatus::Truncated);
            assert_eq!(node.span.byte_range(), 2..n);
        }
    }
}

#[test]
fn split_obus_commit_only_at_the_last_tile_group() {
    let mut decoder = configured();
    // Standalone header uses trailing_one_bit where the frame has alignment.
    let header = [0x1a, 0x04, 0x10, 0x00, 0x80, 0x01];
    let report = DecodedObu::inspect_slice_with(&header, request(&mut decoder, &mut || false));
    assert!(report.parsed.unwrap().unit.is_none());
    let stop = report
        .tree
        .find_by_path("payload.frame_header.trailing_one_bit")
        .unwrap();
    assert_eq!(stop.span.start, BitPos::new(5, 7));
    assert!(!decoder.have_key_frame);
    let group = [&[0x22, 0x10], &KEY[20..]].concat();
    let report = DecodedObu::inspect_slice_with(&group, request(&mut decoder, &mut || false));
    let picture = report.parsed.unwrap().unit.unwrap();
    assert!(decoder.have_key_frame);
    assert_eq!(
        report
            .tree
            .find_by_path("payload.tile_data[0]")
            .unwrap()
            .span
            .byte_range(),
        2..18
    );
    let combined = configured()
        .decode_obu(
            Bytes::from_static(&KEY[14..]),
            Capture::Off,
            true,
            &mut || false,
        )
        .unwrap()
        .unwrap();
    assert_eq!(picture.header, combined.header);
    assert_eq!(picture.display, combined.display);
}

#[test]
fn invalid_alignment_and_tile_padding_are_attributed_before_commit() {
    for (offset, path) in [
        (5, "payload.frame_header.alignment[0].zero_bit"),
        (21, "payload.tile_data[0].symbols.trailing_zero_bits"),
    ] {
        let mut data = KEY[14..].to_vec();
        data[offset] |= 1;
        let mut decoder = configured();
        let report = DecodedObu::inspect_slice_with(&data, request(&mut decoder, &mut || false));
        let ordinary = DecodedObu::decode_with_exact(
            data.as_slice(),
            request(&mut configured(), &mut || false),
        );
        assert!(matches!(ordinary, Err(Av1Error::Corrupt(_))));
        assert!(matches!(report.parsed, Err(Av1Error::Corrupt(_))));
        let n = report.tree.find_by_path(path).unwrap();
        assert_eq!(n.status, NodeStatus::Invalid);
        assert_eq!(n.span.byte_range(), offset..offset + 1);
        assert!(!report.tree.diagnostics.is_empty());
        assert!(!decoder.have_key_frame && decoder.frame.is_none());
    }
}

#[test]
fn combined_frame_tracks_each_tile_after_the_little_endian_length() {
    // libaom, 192x64 reduced still, --sb-size=64 --tile-columns=1.
    const DATA: &[u8] = &[
        0x12, 0x00, 0x0a, 0x06, 0x18, 0x1d, 0x6f, 0xff, 0x6c, 0x02, 0x32, 0x21, 0x18, 0x28, 0x00,
        0x00, 0x02, 0x40, 0x00, 0x00, 0x00, 0x0b, 0x03, 0xce, 0x10, 0xfc, 0xea, 0xa9, 0xef, 0x10,
        0x90, 0xcd, 0x6a, 0x38, 0x03, 0xce, 0x10, 0xfc, 0xea, 0xa9, 0xef, 0x10, 0x90, 0xcd, 0x6c,
    ];
    let mut d = Decoder::new();
    d.decode(&DATA[..10]).unwrap();
    let report = DecodedObu::inspect_slice_with(&DATA[10..], request(&mut d, &mut || false));
    let unit = report.parsed.unwrap().unit.unwrap();
    assert_eq!((unit.header.tile.cols, unit.header.tile.rows), (2, 1));
    let t = report.tree;
    assert!(t.diagnostics.is_empty());
    let size = t.find_by_path("payload.tile_size_minus_1[0]").unwrap();
    assert_eq!(size.value, SyntaxValue::UInt(11));
    assert_eq!(size.span.byte_range(), 11..12);
    assert_eq!(
        t.find_by_path("payload.tile_data[0].symbols")
            .unwrap()
            .span
            .byte_range(),
        12..24
    );
    assert_eq!(
        t.find_by_path("payload.tile_data[1].symbols")
            .unwrap()
            .span
            .byte_range(),
        24..35
    );
    let width = t
        .find_by_path("frame_header.tile_info.tile_size_bytes_minus_1")
        .unwrap();
    assert_eq!(
        (width.span.start, width.span.end),
        (BitPos::new(2, 7), BitPos::new(3, 1))
    );
    // Widen the first size to two bytes, preserving the tile bodies.
    let mut wide = DATA[10..].to_vec();
    wide[1] += 1;
    wide[3] |= 0x80;
    wide.insert(12, 0);
    let mut d = Decoder::new();
    d.decode(&DATA[..10]).unwrap();
    let wider = DecodedObu::inspect_slice_with(&wide, request(&mut d, &mut || false));
    let decoded = wider.parsed.unwrap().unit.unwrap();
    assert_eq!(decoded.display, unit.display);
    let size = wider
        .tree
        .find_by_path("payload.tile_size_minus_1[0]")
        .unwrap();
    assert_eq!(size.value, SyntaxValue::UInt(11));
    assert_eq!(size.span.byte_range(), 11..13);
    assert_eq!(
        wider
            .tree
            .find_by_path("payload.tile_data[1].symbols")
            .unwrap()
            .span
            .byte_range(),
        25..36
    );
}
