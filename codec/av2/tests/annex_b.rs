use bytes::{Bytes, BytesMut};
use codec_av2::{
    errors::Av2CodecError,
    obu::{Av2Obu, Av2ObuHeader, Av2ObuStream, Av2ObuType, GLOBAL_XLAYER_ID},
    seq::{Av2ChromaFormat, Av2Level, Av2Profile},
};
use std::collections::VecDeque;
use wire_codec::{
    BitHit, BitPos, ByteWriter, NodeStatus, SyntaxTree, SyntaxValue, WireCodecError, WireDecode,
    WireEncode, WireFrame, WireInspect,
};

// SVT-AV2 v0.1, 64x64 gray 8-bit 4:2:0 input. The IVF frame body is Annex B.
const GRAY: &[u8] = include_bytes!("data/gray.obu");

fn assert_partition(tree: &SyntaxTree, len: usize) {
    assert!(!tree.output_budget_exhausted);
    assert!(tree.diagnostics.is_empty(), "{:?}", tree.diagnostics);
    let root = tree.root().unwrap();
    assert_eq!(root.span.start, BitPos::from_byte(0));
    assert_eq!(root.span.end, BitPos::from_byte(len));
    for parent in &tree.nodes {
        assert_eq!(parent.status, NodeStatus::Ok, "{}", parent.name());
        let mut pos = parent.span.start;
        let mut any = false;
        for child in tree
            .nodes
            .iter()
            .filter(|n| n.parent == Some(parent.id) && n.span.effective_bits != 0)
        {
            assert_eq!(child.span.start, pos, "{}.{}", parent.name(), child.name());
            assert!(child.span.end.to_wire_bits() <= parent.span.end.to_wire_bits());
            pos = child.span.end;
            any = true;
        }
        if any {
            assert_eq!(pos, parent.span.end, "{}", parent.name());
        }
    }
}

fn assert_field(tree: &SyntaxTree, path: &str, start: usize, end: usize, value: SyntaxValue) {
    let field = tree
        .find_by_path(path)
        .unwrap_or_else(|| panic!("missing {path}"));
    assert_eq!(
        field.span.start,
        BitPos::from_total_bits(0, start),
        "{path}"
    );
    assert_eq!(field.span.end, BitPos::from_total_bits(0, end), "{path}");
    assert_eq!(field.value, value, "{path}");
    for bit in start..end {
        assert_eq!(
            tree.node_at_bit(BitPos::from_total_bits(0, bit)),
            BitHit::Node(field.id),
            "{path}"
        );
    }
}

#[test]
fn svt_annex_b_boundaries_sequence_and_frame_references() {
    let input = Bytes::from_static(GRAY);
    let stream = Av2ObuStream::decode_exact(input.clone()).unwrap();
    let report = Av2ObuStream::inspect_bytes(input.clone());
    assert_eq!(report.parsed.unwrap(), stream);
    assert_partition(&report.tree, input.len());
    assert_eq!(stream.obus.len(), 3);
    assert_eq!(stream.encode_to_bytes().unwrap(), input);
    let delim = &stream.obus[0];
    assert_eq!(delim.header().obu_type, Av2ObuType::TemporalDelimiter);
    assert_eq!(delim.header().xlayer_id(), GLOBAL_XLAYER_ID);
    assert_eq!(delim.encoded_len(), 2);
    assert!(delim.payload().is_empty());
    let seq = &stream.obus[1];
    assert_eq!(seq.header().obu_type, Av2ObuType::SequenceHeader);
    assert_eq!(seq.payload().as_ptr(), input[4..].as_ptr());
    assert_eq!(seq.encoded_len(), 22);
    let config = seq.sequence_header().unwrap();
    assert_eq!(config.seq_header_id, 0);
    assert_eq!(config.seq_profile_idc, Av2Profile::Main420Ip0);
    assert_eq!(config.seq_level_idx, Av2Level::Level20);
    assert_eq!(config.chroma_format_idc, Av2ChromaFormat::Yuv420);
    assert_eq!(
        (
            config.max_frame_width(),
            config.max_frame_height(),
            config.bit_depth()
        ),
        (64, 64, 8)
    );
    let frame = &stream.obus[2];
    assert_eq!(frame.header().obu_type, Av2ObuType::ClosedLoopKey);
    assert!(frame.starts_frame());
    assert_eq!(frame.frame_header().unwrap().cur_mfh_id, Some(0));
    assert_eq!(
        frame.frame_header().unwrap().seq_header_id_in_frame_header,
        Some(0)
    );
    assert_eq!(frame.payload().as_ptr(), input[26..].as_ptr());
    assert_field(
        &report.tree,
        "obu[1].num_bytes_in_obu",
        16,
        24,
        SyntaxValue::UInt(21),
    );
    assert_field(
        &report.tree,
        "obu[1].open_bitstream_unit.obu_header.bits.obu_type",
        25,
        30,
        SyntaxValue::UInt(1),
    );
    assert_field(
        &report.tree,
        "obu[1].open_bitstream_unit.sequence_header_obu.seq_profile_idc",
        33,
        38,
        SyntaxValue::UInt(0),
    );
    assert_field(
        &report.tree,
        "obu[1].open_bitstream_unit.sequence_header_obu.max_frame_width_minus_1",
        66,
        72,
        SyntaxValue::UInt(63),
    );
    assert_field(
        &report.tree,
        "obu[2].open_bitstream_unit.frame_header_prefix.is_first_tile_group",
        208,
        209,
        SyntaxValue::Bool(true),
    );
    let width = report
        .tree
        .find_by_path("obu[1].open_bitstream_unit.sequence_header_obu.max_frame_width_minus_1")
        .unwrap();
    assert_eq!(&input[width.span.byte_range()], &[0x7f]);
}

#[test]
fn every_split_cut_suffix_and_round_trip() {
    let input = Bytes::from_static(GRAY);
    let whole = Av2ObuStream::decode_exact(input.clone()).unwrap();
    for cut in 0..=input.len() {
        let mut fragmented = VecDeque::with_capacity(input.len());
        fragmented.resize(input.len() - cut, 0);
        fragmented.extend(&input[..cut]);
        fragmented.drain(..input.len() - cut);
        fragmented.extend(&input[cut..]);
        assert_eq!(Av2ObuStream::decode_exact(fragmented).unwrap(), whole);
    }
    let mut start = 0;
    for original in &whole.obus {
        let end = start + original.encoded_len();
        let rest = input.slice(start..);
        assert_eq!(
            Av2Obu::peek_frame_len(&rest).unwrap(),
            Some(original.encoded_len())
        );
        let (parsed, suffix) = Av2Obu::decode_prefix(rest.clone()).unwrap();
        let (report, traced_suffix) = Av2Obu::inspect_prefix(rest.clone());
        assert_eq!(parsed, *original);
        assert_eq!(report.parsed.unwrap(), parsed);
        assert_eq!(suffix, input.slice(end..));
        assert_eq!(suffix, traced_suffix);
        assert_partition(&report.tree, original.encoded_len());
        if end != input.len() {
            assert!(matches!(
                Av2Obu::decode_exact(rest.clone()),
                Err(Av2CodecError::Wire(WireCodecError::TrailingBytes(_)))
            ));
            assert!(Av2Obu::inspect_bytes(rest).parsed.is_err());
        }
        for cut in start..end {
            let broken = input.slice(start..cut);
            let plain = Av2Obu::decode_prefix(broken.clone()).unwrap_err();
            let (traced, _) = Av2Obu::inspect_prefix(broken);
            assert_eq!(plain.to_string(), traced.parsed.unwrap_err().to_string());
            assert!(
                traced
                    .tree
                    .nodes
                    .iter()
                    .any(|n| n.status == NodeStatus::Truncated)
            );
            assert!(!traced.tree.diagnostics.is_empty());
        }
        start = end;
    }
}

#[test]
fn full_code_table_and_all_header_octets_round_trip() {
    let mut known = 0;
    for code in 0..=31 {
        let kind = Av2ObuType::try_from(code).unwrap();
        assert_eq!(kind.as_u8(), code);
        assert_eq!(u8::from(kind), code);
        assert!(kind.name().starts_with("OBU_"));
        let info = wire_codec::InspectLabel::value_info(&kind).unwrap();
        assert_eq!(
            info.status == wire_codec::ValueStatus::Reserved,
            matches!(code, 0 | 26..=31)
        );
        if !matches!(kind, Av2ObuType::Reserved(_)) {
            known += 1;
        }
        assert_eq!(kind.is_tile_group(), matches!(code, 4..=7 | 10 | 21));
        assert_eq!(kind.is_frame(), matches!(code, 4..=7 | 10..=14 | 19 | 21));
    }
    assert_eq!(known, 25);
    assert!(Av2ObuType::try_from(32).is_err());
    for octet in 0..=u8::MAX {
        let kind = Av2ObuType::try_from((octet >> 2) & 31).unwrap();
        let global = matches!(kind, Av2ObuType::TemporalDelimiter | Av2ObuType::Msdo);
        let buf = [octet, if global { 31 } else { 0 }];
        let buf = &buf[..if octet & 0x80 != 0 { 2 } else { 1 }];
        let inspected = Av2ObuHeader::inspect_slice(buf);
        match Av2ObuHeader::decode_exact(buf) {
            Ok(header) => {
                assert_eq!(header, inspected.parsed.unwrap());
                assert_eq!(header.obu_type, kind);
                assert_eq!(header.encode_to_bytes().unwrap().as_ref(), buf);
                assert_partition(&inspected.tree, buf.len());
            }
            Err(e) => {
                assert_eq!(e.to_string(), inspected.parsed.unwrap_err().to_string());
                assert_ne!(octet & 3, 0);
                assert_eq!(
                    inspected
                        .tree
                        .find_by_path("bits.obu_tlayer_id")
                        .unwrap()
                        .status,
                    NodeStatus::Invalid
                );
            }
        }
    }
}

#[test]
fn extension_constraints_and_record_bounds_are_local() {
    let bytes = Bytes::from_static(&[3, 0x9f, 0xe4, 0x60, 1, 8]);
    let (unit, rest) = Av2Obu::decode_prefix(bytes.clone()).unwrap();
    assert_eq!(rest.as_ref(), &[1, 8]);
    let h = unit.header();
    assert!(h.has_extension());
    assert_eq!((h.tlayer_id(), h.mlayer_id(), h.xlayer_id()), (3, 7, 4));
    assert!(!unit.starts_frame());
    assert_eq!(
        unit.frame_header().unwrap().frame_header_present_flag,
        Some(true)
    );
    assert_eq!(unit.encode_to_bytes().unwrap(), bytes.slice(..4));
    let (report, _) = Av2Obu::inspect_prefix(bytes);
    assert_partition(&report.tree, 4);
    assert_field(
        &report.tree,
        "open_bitstream_unit.obu_header.obu_header_extension.obu_mlayer_id",
        16,
        19,
        SyntaxValue::UInt(7),
    );
    for (input, path) in [
        (&[0x84, 0x20][..], "obu_header_extension.obu_mlayer_id"),
        (&[0x84, 31], "obu_header_extension.obu_xlayer_id"),
        (&[0x88, 0], "obu_header_extension.obu_xlayer_id"),
        (&[0xd0, 0], "obu_header_extension.obu_xlayer_id"),
        (&[0xe5, 31], "obu_header_extension.obu_xlayer_id"),
        (&[0x11], "bits.obu_tlayer_id"),
    ] {
        let report = Av2ObuHeader::inspect_slice(input);
        assert!(report.parsed.is_err());
        let field = report.tree.find_by_path(path).unwrap();
        assert_eq!(field.status, NodeStatus::Invalid);
        assert!(
            report
                .tree
                .diagnostics
                .iter()
                .any(|d| d.node_id == field.id && d.span == field.span)
        );
    }
    let (report, rest) = Av2Obu::inspect_prefix(Bytes::from_static(&[1, 0x88, 1, 8]));
    assert_eq!(rest.as_ref(), &[1, 8]);
    assert!(report.parsed.is_err());
    assert_eq!(
        report
            .tree
            .find_by_path("open_bitstream_unit.obu_header.obu_header_extension")
            .unwrap()
            .status,
        NodeStatus::Truncated
    );
}

#[test]
fn nonminimal_lengths_overflow_and_precise_failures() {
    let raw = [0x81, 0x80, 0x80, 0x80, 0x80, 0x80, 0x80, 0, 8];
    for cut in 0..8 {
        assert_eq!(Av2Obu::peek_frame_len(&raw[..cut]).unwrap(), None);
    }
    assert_eq!(Av2Obu::peek_frame_len(&raw[..8]).unwrap(), Some(9));
    let record = Av2Obu::decode_exact(&raw[..]).unwrap();
    assert_eq!(record.length_field_len(), 8);
    assert_eq!(record.encode_to_bytes().unwrap().as_ref(), &raw);
    assert_eq!(
        Av2Obu::try_new(record.header(), Bytes::new())
            .unwrap()
            .encode_to_vec()
            .unwrap(),
        [1, 8]
    );
    for bad in [&[0u8][..], &[0x80; 8], &[0x80, 0x80, 0x80, 0x80, 0x10]] {
        assert!(Av2Obu::peek_frame_len(bad).is_err());
        let report = Av2Obu::inspect_slice(bad);
        assert_eq!(
            Av2Obu::decode_exact(bad).unwrap_err().to_string(),
            report.parsed.unwrap_err().to_string()
        );
        let node = report.tree.find_by_path("num_bytes_in_obu").unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(node.span.byte_range(), 0..bad.len());
        assert!(report.tree.diagnostics.iter().any(|d| d.node_id == node.id));
    }
    let report = Av2ObuStream::inspect_slice(&[1, 8, 0x80]);
    assert!(report.parsed.is_err());
    assert_eq!(
        report.tree.find_by_path("obu[0]").unwrap().status,
        NodeStatus::Ok
    );
    let node = report.tree.find_by_path("obu[1].num_bytes_in_obu").unwrap();
    assert_eq!(node.status, NodeStatus::Truncated);
    assert_eq!(node.span.byte_range(), 2..3);
}

#[test]
fn recovery_only_skips_records_with_a_known_extent() {
    for width in 1..=8 {
        let mut bytes = vec![0x80; width - 1];
        bytes.extend_from_slice(&[0, 1, 8]);
        let input = Bytes::from(bytes);
        assert_eq!(Av2Obu::recovery_len(&input), Some(width));
        assert!(matches!(
            Av2Obu::peek_frame_len(&input),
            Err(Av2CodecError::InvalidObuSize(0))
        ));
        let (report, tail) = Av2Obu::inspect_prefix(input.clone());
        assert_eq!(tail.as_ref(), &[1, 8]);
        for error in [
            Av2Obu::decode_prefix(input).unwrap_err(),
            report.parsed.unwrap_err(),
        ] {
            assert!(matches!(error, Av2CodecError::InvalidObuSize(0)));
        }
        let field = report.tree.find_by_path("num_bytes_in_obu").unwrap();
        assert_eq!(field.status, NodeStatus::Invalid);
        assert_eq!(field.span.byte_range(), 0..width);
    }
    // Complete records with a malformed body or a nonminimal size still have a boundary.
    assert_eq!(Av2Obu::recovery_len(&[1, 4, 1, 8]), Some(2));
    assert_eq!(Av2Obu::recovery_len(&[0x81, 0, 8, 1, 4]), Some(3));
    for raw in [
        &[][..],
        &[0x80],
        &[0x80; 8],
        &[0x80, 0x80, 0x80, 0x80, 0x10, 1, 8],
        &[4, 1, 8],
    ] {
        assert_eq!(Av2Obu::recovery_len(raw), None);
    }
}

#[test]
fn delimiters_padding_reserved_records_and_atomic_write_validation() {
    for raw in [
        &[1, 8][..],
        &[3, 8, 0x80, 0],
        &[1, 0x64],
        &[4, 0x64, 1, 0x80, 0],
        &[1, 0x68],
        &[4, 0x68, 0, 1, 0],
        &[3, 0x68, 0x12, 0x34],
    ] {
        let report = Av2Obu::inspect_slice(raw);
        assert_eq!(report.parsed.unwrap().encode_to_vec().unwrap(), raw);
        assert_partition(&report.tree, raw.len());
    }
    for raw in [
        &[2, 8, 0][..],
        &[2, 8, 0x81],
        &[2, 0x64, 0],
        &[1, 4],
        &[1, 0x10],
        &[2, 0x1c, 0],
        &[2, 0x1c, 0x40],
    ] {
        assert!(Av2Obu::inspect_slice(raw).parsed.is_err());
        assert!(Av2Obu::decode_exact(raw).is_err());
    }
    let mut h = Av2ObuHeader::try_new(Av2ObuType::RegularTileGroup, 3, None).unwrap();
    h.obu_type = Av2ObuType::TemporalDelimiter;
    let mut bytes = BytesMut::from(&[0xaa][..]);
    assert!(h.encode(&mut ByteWriter::new(&mut bytes)).is_err());
    assert_eq!(bytes.as_ref(), &[0xaa]);
    assert!(Av2Obu::try_new(h, Bytes::new()).is_err());
}

#[test]
fn missing_stop_bits_mark_the_remaining_payload_within_the_record() {
    const BYTES: &str = "open_bitstream_unit.payload_remainder";
    const BITS: &str = "open_bitstream_unit.frame_header_prefix.payload_remainder";
    for (raw, path, start) in [
        (&[2, 0x68, 0][..], BYTES, 16),
        (&[3, 0, 0, 0], BYTES, 16),
        (&[2, 0x1c, 0xa0], BITS, 20),
        (&[2, 0x1c, 0], BITS, 18),
        (&[3, 0x1c, 0xa0, 0], BYTES, 24),
    ] {
        let (report, tail) = Av2Obu::inspect_prefix(Bytes::from([raw, &[1, 8]].concat()));
        assert_eq!(tail.as_ref(), &[1, 8]);
        let header = Av2ObuHeader::decode_exact(&raw[1..2]).unwrap();
        for error in [
            report.parsed.unwrap_err(),
            Av2Obu::decode_exact(raw).unwrap_err(),
            Av2Obu::try_new(header, Bytes::copy_from_slice(&raw[2..])).unwrap_err(),
        ] {
            assert!(matches!(
                error,
                Av2CodecError::InvalidField {
                    field: "trailing_one_bit",
                    value: 0
                }
            ));
        }
        let field = report.tree.find_by_path(path).unwrap();
        assert_eq!(field.status, NodeStatus::Invalid);
        assert_eq!(field.span.start, BitPos::from_total_bits(0, start));
        assert_eq!(field.span.end, BitPos::from_byte(raw.len()));
        assert!(
            report
                .tree
                .diagnostics
                .iter()
                .any(|d| d.node_id == field.id && d.span == field.span)
        );
    }
    // MFH ID 7 consumes the last bit. The next OBU must not supply the missing stop bit.
    let (report, tail) = Av2Obu::inspect_prefix(Bytes::from_static(&[2, 0x1c, 0x88, 1, 8]));
    assert_eq!(tail.as_ref(), &[1, 8]);
    assert_eq!(
        report.parsed.unwrap_err().to_string(),
        Av2Obu::decode_exact(&[2, 0x1c, 0x88][..])
            .unwrap_err()
            .to_string()
    );
    assert_eq!(
        report.tree.find_by_path(BITS).unwrap().status,
        NodeStatus::Truncated
    );
    for raw in [
        &[2, 0x1c, 0xa8][..],
        &[3, 0x1c, 0xa8, 0],
        &[3, 0x1c, 0xa0, 1],
        &[3, 0x1c, 0x88, 0x80],
    ] {
        let report = Av2Obu::inspect_slice(raw);
        let obu = Av2Obu::decode_exact(raw).unwrap();
        assert_eq!(report.parsed.unwrap(), obu);
        assert_eq!(obu.encode_to_vec().unwrap(), raw);
        assert_partition(&report.tree, raw.len());
    }
}

// Hand-packed §5.4 syntax. ID 15, Configurable profile, maximum-parameters
// level, single picture, monochrome, crop 1/2/3/4, 16 segments and uniform tiles.
// The first segment sets all three flags and has signed ALT_Q -2.
const SINGLE: &[u8] = &[
    0x18, 0x04, 0x08, 0x7f, 0xf5, 0xff, 0xff, 0xff, 0xff, 0xff, 0xa6, 0x42, 0xcf, 0xff, 0xb0, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0xb8, 0xdd, 0x95, 0x28,
];

// High tier, 4:2:2, two embedded layers (maximum ID 2) and two temporal layers, decoder
// model, independent dependency maps and explicitly sized tile columns.
const LAYERED: &[u8] = &[
    0x1c, 0x04, 0x43, 0x12, 0x49, 0x29, 0x33, 0x7f, 0xfe, 0x9c, 0x00, 0x00, 0x0f, 0xa7, 0x5d, 0x7e,
    0x4b, 0xc5, 0xd0, 0x11, 0xdd, 0x94, 0x00, 0x00, 0x40, 0x0a, 0x60, 0xb9, 0x20,
];

#[test]
fn a_single_picture_key_flushes_previous_pictures_without_an_order_hint() {
    use codec_av2::assembly::{Av2Output, Av2OutputOrder, Av2TemporalAssembler};

    let ivf = include_bytes!("../../../analyzer/inputs/tests/svt-av2.ivf");
    let mut assembler = Av2TemporalAssembler::default();
    let mut order = Av2OutputOrder::default();
    // Retain the key and delayed picture, without the usual third TU.
    for (id, start, end) in [(0, 44, 286), (1, 298, 530)] {
        let mut offset = start;
        for obu in Av2ObuStream::decode_exact(&ivf[start..end]).unwrap().obus {
            let size = obu.encoded_len();
            assert!(assembler.push(offset, obu).unwrap().is_none());
            offset += size;
        }
        let unit = assembler.finish().unwrap().unwrap();
        let releases = order.observe_unit(&unit, |_| id).unwrap().pop().unwrap();
        assert!(releases.before.is_empty() && releases.after.is_empty());
    }
    // Single-picture CLK with cur_mfh_id = 0, seq_header_id = 15 and
    // a coded tile before the symbol exit marker.
    let clk = Av2Obu::try_new(
        Av2ObuHeader::new(Av2ObuType::ClosedLoopKey),
        Bytes::from_static(&[0xc2, 0, 0, 0, 0, 0, 0xb0]),
    )
    .unwrap();
    let mut offset = 530;
    for obu in [
        Av2Obu::decode_exact(&ivf[530..532]).unwrap(),
        Av2Obu::decode_exact(SINGLE).unwrap(),
        // Single-picture syntax infers apply_grain. Supply the selected
        // monochrome slot 0 with no scaling points (§5.18.10.1).
        Av2Obu::decode_exact(&[5, 0x5c, 1, 0x40, 0, 0x20][..]).unwrap(),
        clk,
    ] {
        let size = obu.encoded_len();
        assert!(assembler.push(offset, obu).unwrap().is_none());
        offset += size;
    }
    let key = assembler.finish().unwrap().unwrap();
    assert_eq!(key.frames()[0].info().fgm_id, Some(0));
    assert_eq!(
        key.frames()[0].film_grain_offset(),
        Some(532 + SINGLE.len())
    );
    assert_eq!(key.frames()[0].info().order_hint, None);
    assert_eq!(key.frames()[0].output(), Av2Output::Immediate);
    let result = order.observe_unit(&key, |_| 2).unwrap().pop().unwrap();
    assert_eq!(result.before, [1]);
    assert!(result.after.is_empty());
}

#[test]
fn single_picture_maximum_dimensions_and_signed_segment_feature() {
    use codec_av2::seq::Av2TileLayout;
    let report = Av2Obu::inspect_slice(SINGLE);
    let obu = report.parsed.unwrap();
    assert_partition(&report.tree, SINGLE.len());
    assert_eq!(obu.encode_to_vec().unwrap(), SINGLE);
    let s = obu.sequence_syntax().unwrap();
    assert_eq!(s.prefix.seq_header_id, 15);
    assert_eq!(s.prefix.seq_profile_idc, Av2Profile::Configurable);
    assert_eq!(s.prefix.seq_level_idx, Av2Level::MaximumParameters);
    assert!(s.prefix.single_picture_header_flag && s.prefix.still_picture);
    assert!(!s.prefix.seq_tier);
    assert_eq!(s.prefix.chroma_format_idc, Av2ChromaFormat::Monochrome);
    assert_eq!(s.prefix.bit_depth(), 10);
    assert_eq!(
        (s.prefix.max_frame_width(), s.prefix.max_frame_height()),
        (65536, 65536)
    );
    let crop = s.prefix.cropping_window.unwrap();
    assert_eq!(
        (
            crop.seq_cropping_win_left_offset,
            crop.seq_cropping_win_right_offset,
            crop.seq_cropping_win_top_offset,
            crop.seq_cropping_win_bottom_offset
        ),
        (1, 2, 3, 4)
    );
    assert_eq!(s.sequence_partition_config.superblock_size(), 256);
    assert_eq!(s.sequence_segment_config.segments.len(), 16);
    assert_eq!(s.sequence_segment_config.segments[0].feature_value, -2);
    assert_eq!(
        s.sequence_segment_config.segments[0].feature_enabled,
        [true; 3]
    );
    assert!(matches!(
        s.sequence_tile_config.as_ref().unwrap().layout,
        Av2TileLayout::Uniform(_)
    ));
    assert!(s.film_grain_params_present);
    assert_eq!(report.tree.coverage().opaque_ranges, 0);
    assert!(
        report
            .tree
            .find_by_path("open_bitstream_unit.sequence_header_obu.seq_tier")
            .is_none()
    );
    assert_field(
        &report.tree,
        "open_bitstream_unit.sequence_header_obu.sequence_segment_config.seg_info[0].feature[0].feature_value",
        104,
        114,
        SyntaxValue::Int(-2),
    );
    assert_field(
        &report.tree,
        "open_bitstream_unit.sequence_header_obu.obu_extension_flag",
        195,
        196,
        SyntaxValue::Bool(false),
    );
}

#[test]
fn multilayer_clock_dependencies_and_explicit_tile_sizes() {
    use codec_av2::seq::Av2TileLayout;
    let report = Av2Obu::inspect_slice(LAYERED);
    let obu = report.parsed.unwrap();
    assert_partition(&report.tree, LAYERED.len());
    assert_eq!(obu.encode_to_vec().unwrap(), LAYERED);
    let s = obu.sequence_syntax().unwrap();
    assert_eq!(s.prefix.seq_profile_idc, Av2Profile::Main422Ip1);
    assert_eq!(s.prefix.max_mlayer_id, 2);
    assert_eq!(s.prefix.seq_max_mlayer_cnt_minus_1, 1);
    assert_eq!(s.prefix.chroma_format_idc, Av2ChromaFormat::Yuv422);
    assert_eq!(s.prefix.seq_level_idx, Av2Level::Level40);
    assert!(s.prefix.seq_tier);
    let node = |name| {
        report
            .tree
            .find_by_path(&format!("open_bitstream_unit.sequence_header_obu.{name}"))
            .unwrap()
    };
    assert_eq!(node("seq_tier").value_info().unwrap().label, "High");
    let cfl = node("sequence_intra_config.cfl_ds_filter_index")
        .desc
        .semantics
        .values
        .unwrap();
    assert_eq!(
        cfl.lookup(3).unwrap().status,
        wire_codec::ValueStatus::Assigned
    );
    assert!(cfl.lookup(4).is_none());
    let dependency = node("current_layer[2].reference_layer[0].mlayer_dependency_map");
    assert_eq!(dependency.value, SyntaxValue::Bool(true));
    assert_eq!(
        dependency.desc.semantics.domain,
        Some(wire_codec::ValueDomain::Flag)
    );
    assert_eq!(s.prefix.seq_initial_display_delay_minus_1, Some(3));
    let model = s.prefix.decoder_model.unwrap();
    assert_eq!(model.num_units_in_decoding_tick.get(), 1001);
    let buffer = model.seq_decoder_model_info.unwrap();
    assert_eq!(
        (
            buffer.decoder_buffer_delay,
            buffer.encoder_buffer_delay,
            buffer.low_delay_mode_flag
        ),
        (0, 1, true)
    );
    assert_eq!(s.mlayer_dependency_map.as_deref(), Some(&[1, 2, 5][..]));
    assert_eq!(
        s.tlayer_dependency_map,
        [vec![1, 3], vec![1, 2], vec![1, 1]]
    );
    let Av2TileLayout::Explicit(tiles) = &s.sequence_tile_config.as_ref().unwrap().layout else {
        panic!("expected explicit tile dimensions")
    };
    assert_eq!(tiles.width_in_sbs_minus_1, [0, 0]);
    assert_eq!(tiles.height_in_sbs_minus_1, [1]);
    assert_field(
        &report.tree,
        "open_bitstream_unit.sequence_header_obu.decoder_model.num_units_in_decoding_tick",
        78,
        110,
        SyntaxValue::UInt(1001),
    );
}

#[test]
fn profile_limits_apply_to_the_layer_count_even_with_sparse_ids() {
    // GRAY with maximum embedded layer ID 3, a two-bit count and default dependencies.
    let mut raw = [
        0x15, 0x04, 0x80, 0x0a, 0x01, 0x85, 0x5f, 0xff, 0x54, 0x20, 0xf1, 0x77, 0x34, 0x98, 0xc5,
        0x95, 0x8b, 0xf7, 0xa6, 0xe6, 0x8a, 0xd2,
    ];
    let path = "open_bitstream_unit.sequence_header_obu.seq_max_mlayer_cnt_minus_1";
    for (profile, max_count) in [
        (Av2Profile::Main420Ip0, 1),
        (Av2Profile::Main420Ip1, 2),
        (Av2Profile::Main420Ip2, 3),
        (Av2Profile::Main422Ip1, 2),
        (Av2Profile::Main444Ip1, 2),
        (Av2Profile::Configurable, 4),
        (Av2Profile::try_from(5).unwrap(), 4),
    ] {
        raw[2] = 0x80 | (profile.as_u8() << 2);
        for count in 1..=4 {
            raw[5] = 0x85 | ((count - 1) << 5);
            let report = Av2Obu::inspect_slice(&raw);
            let plain = Av2Obu::decode_exact(&raw[..]);
            if count <= max_count {
                let obu = plain.unwrap();
                assert_eq!(report.parsed.unwrap(), obu);
                let prefix = obu.sequence_header().unwrap();
                assert_eq!(prefix.seq_profile_idc, profile);
                assert_eq!(prefix.max_mlayer_id, 3);
                assert_eq!(prefix.seq_max_mlayer_cnt_minus_1 + 1, count);
                assert_eq!(obu.encode_to_vec().unwrap(), raw);
                assert_partition(&report.tree, raw.len());
            } else {
                for error in [plain.unwrap_err(), report.parsed.unwrap_err()] {
                    assert!(matches!(error, Av2CodecError::InvalidField {
                        field: "seq_max_mlayer_cnt_minus_1", value
                    } if value == u64::from(count - 1)));
                }
                let field = report.tree.find_by_path(path).unwrap();
                assert_eq!(field.status, NodeStatus::Invalid);
                assert_eq!(field.span.start, BitPos::from_total_bits(0, 41));
                assert_eq!(field.span.end, BitPos::from_total_bits(0, 43));
            }
        }
    }
}

#[test]
fn bounded_sequence_failures_mark_the_rejected_field_and_preserve_the_next_unit() {
    for fixture in [SINGLE, LAYERED, &GRAY[2..24]] {
        for cut in 2..fixture.len() {
            let mut data = fixture[..cut].to_vec();
            data[0] = (cut - 1) as u8;
            data.extend_from_slice(&[1, 8]);
            let data = Bytes::from(data);
            let (report, suffix) = Av2Obu::inspect_prefix(data.clone());
            assert_eq!(suffix.as_ref(), &[1, 8]);
            assert_eq!(
                report.parsed.unwrap_err().to_string(),
                Av2Obu::decode_prefix(data).unwrap_err().to_string()
            );
            assert!(
                report
                    .tree
                    .nodes
                    .iter()
                    .any(|node| node.status == NodeStatus::Truncated)
            );
        }
    }
    for (byte, mask, field) in [
        (24, 0x10, "obu_extension_flag"),
        (24, 0x08, "trailing_one_bit"),
        (24, 0x01, "trailing_zero_bit"),
    ] {
        let mut malformed = SINGLE.to_vec();
        malformed[byte] ^= mask;
        let report = Av2Obu::inspect_slice(&malformed);
        assert!(Av2Obu::decode_exact(&malformed[..]).is_err());
        assert!(report.parsed.is_err());
        let offending = report
            .tree
            .nodes
            .iter()
            .find(|n| n.name() == field && n.status == NodeStatus::Invalid)
            .unwrap();
        assert!(
            report
                .tree
                .diagnostics
                .iter()
                .any(|d| d.node_id == offending.id && d.span == offending.span)
        );
    }
    // Three layers exceed IP1. Four exceed the available IDs even on Configurable.
    for (profile, count_byte) in [
        (Av2Profile::Main422Ip1, 0x2a),
        (Av2Profile::Configurable, 0x2b),
    ] {
        let mut invalid_count = LAYERED.to_vec();
        invalid_count[2] = 0x40 | profile.as_u8();
        invalid_count[5] = count_byte;
        let report = Av2Obu::inspect_slice(&invalid_count);
        assert_eq!(
            report.parsed.unwrap_err().to_string(),
            Av2Obu::decode_exact(&invalid_count[..])
                .unwrap_err()
                .to_string()
        );
        let field = report
            .tree
            .find_by_path("open_bitstream_unit.sequence_header_obu.seq_max_mlayer_cnt_minus_1")
            .unwrap();
        assert_eq!(field.status, NodeStatus::Invalid);
        assert_eq!(field.span.start, BitPos::from_total_bits(0, 46));
        assert_eq!(field.span.end, BitPos::from_total_bits(0, 48));
    }
}

#[test]
fn multistream_profile_bounds_and_reusable_frame_overrides() {
    // Aggregate 4 / 4 High, two extended layers and larger stream index 1.
    let msdo = [0x08, 0x50, 0x04, 0x24, 0x40, 0x00, 0x02, 0x42, 0x70];
    let report = Av2Obu::inspect_slice(&msdo);
    let parsed = report.parsed.unwrap();
    assert_eq!(parsed.encode_to_vec().unwrap(), msdo);
    assert_partition(&report.tree, msdo.len());
    assert_eq!(parsed.header().xlayer_id(), GLOBAL_XLAYER_ID);
    let operation = parsed.msdo().unwrap();
    assert_eq!(operation.multistream_large_picture_idc, Some(1));
    let tiers = report
        .tree
        .nodes
        .iter()
        .filter(|n| matches!(n.name(), "multistream_tier" | "sub_stream_max_tier"))
        .map(|n| n.value_info().unwrap().label)
        .collect::<Vec<_>>();
    assert_eq!(tiers, ["High", "Main", "High"]);
    assert_eq!(operation.sub_streams.len(), 2);
    assert_eq!(operation.sub_streams[1].sub_xlayer_id, 1);
    assert_eq!(
        operation.sub_streams[1].sub_stream_max_profile,
        Av2Profile::Main444Ip1
    );
    assert_field(
        &report.tree,
        "open_bitstream_unit.multistream_decoder_operation_obu.sub_stream[1].sub_xlayer_id",
        50,
        55,
        SyntaxValue::UInt(1),
    );
    for (at, mask, name) in [
        (2, 0x60, "num_streams_minus_2"),
        (4, 0x80, "multistream_large_picture_idc"),
        (2, 4, "sub_stream_max_profile"),
    ] {
        let mut invalid = msdo;
        invalid[at] ^= mask;
        let report = Av2Obu::inspect_slice(&invalid);
        assert!(report.parsed.is_err());
        assert!(
            report
                .tree
                .nodes
                .iter()
                .any(|n| n.name() == name && n.status == NodeStatus::Invalid)
        );
    }

    // Sequence 1, MFH 1, 32x16, alternating deblocking flags and a zeroed segment table.
    let mfh = [0x08, 0x0c, 0x5a, 0x1f, 0xff, 0x54, 0x00, 0x00, 0x01];
    let report = Av2Obu::inspect_slice(&mfh);
    let parsed = report.parsed.unwrap();
    assert_eq!(parsed.encode_to_vec().unwrap(), mfh);
    assert_partition(&report.tree, mfh.len());
    assert!(!parsed.starts_frame());
    let overrides = parsed.multi_frame_header().unwrap();
    assert_eq!(overrides.mfh_seq_header_id, 1);
    assert_eq!(overrides.mfh_id_minus_1, 0);
    assert_eq!(overrides.frame_size.unwrap().mfh_frame_width_minus_1, 31);
    assert_eq!(overrides.frame_size.unwrap().mfh_frame_height_minus_1, 15);
    assert_eq!(
        overrides.mfh_apply_deblocking_filter,
        Some([true, false, true, false])
    );
    assert!(overrides.mfh_allow_seg_info_change);
    assert_eq!(overrides.segments.len(), 8);
    let mut bad = mfh;
    bad[8] |= 2;
    let report = Av2Obu::inspect_slice(&bad);
    assert!(report.parsed.is_err());
    assert_eq!(
        report
            .tree
            .find_by_path("open_bitstream_unit.multi_frame_header_obu.obu_extension_flag")
            .unwrap()
            .status,
        NodeStatus::Invalid
    );
}

#[test]
fn frame_references_implicit_and_copied_headers_do_not_invent_new_frames() {
    // A regular group starts a frame referring to MFH ID 1 (UVLC 010).
    let first = Av2Obu::decode_exact(&[2, 0x1c, 0xa8][..]).unwrap();
    assert!(first.starts_frame());
    assert_eq!(first.frame_header().unwrap().cur_mfh_id, Some(1));
    assert_eq!(
        first.frame_header().unwrap().seq_header_id_in_frame_header,
        None
    );
    let continuation = Av2Obu::decode_exact(&[2, 0x1c, 0x20][..]).unwrap();
    assert!(!continuation.starts_frame());
    assert_eq!(
        continuation
            .frame_header()
            .unwrap()
            .frame_header_present_flag,
        Some(false)
    );
    let copy = Av2Obu::decode_exact(&[2, 0x1c, 0x60][..]).unwrap();
    assert!(!copy.starts_frame());
    assert_eq!(
        copy.frame_header().unwrap().frame_header_present_flag,
        Some(true)
    );
    // A bridge frame never signals a multi-frame header reference.
    let bridge = Av2Obu::decode_exact(&[2, 0x4c, 0x50][..]).unwrap();
    assert!(bridge.starts_frame());
    assert_eq!(bridge.frame_header().unwrap().cur_mfh_id, Some(0));
    assert_eq!(
        bridge.frame_header().unwrap().seq_header_id_in_frame_header,
        Some(1)
    );
    for kind in [0x2c, 0x30, 0x34, 0x38] {
        let frame = Av2Obu::decode_exact(&[2, kind, 0xe0][..]).unwrap();
        assert!(frame.starts_frame());
        assert_eq!(frame.frame_header().unwrap().is_first_tile_group, None);
    }
    // Reject an AV1 low-overhead delimiter followed by a short sequence header.
    assert!(Av2ObuStream::decode_exact(&[0x12, 0, 0x0a, 1, 0x80][..]).is_err());
}

#[test]
fn reserved_profiles_and_levels_are_lossless_but_the_uvlc_domains_are_closed() {
    use codec_av2::seq::Av2BitDepth;
    use wire_codec::{InspectLabel, InspectValues, ValueStatus};

    let depth = Av2BitDepth::TABLE;
    assert_eq!(depth.lookup(0).unwrap().label, "10 bit");
    assert_eq!(depth.lookup(1).unwrap().label, "8 bit");
    assert_eq!(depth.lookup(1), Av2BitDepth::Eight.value_info());
    assert_eq!(
        depth.lookup(0xffff_fffe).unwrap().status,
        ValueStatus::Reserved
    );
    assert!(depth.lookup(0xffff_ffff).is_none());

    for n in 0..=31 {
        let p = Av2Profile::try_from(n).unwrap();
        let level = Av2Level::try_from(n).unwrap();
        assert_eq!(u8::from(p), n);
        assert_eq!(u8::from(level), n);
        assert_eq!(matches!(p, Av2Profile::Reserved(_)), (5..=30).contains(&n));
        assert_eq!(
            matches!(level, Av2Level::Reserved(_)),
            (22..=30).contains(&n)
        );
    }
    assert!(Av2Profile::try_from(32).is_err());
    assert!(Av2Level::try_from(32).is_err());
    assert!(Av2ChromaFormat::try_from(4).is_err());
    assert!(Av2BitDepth::try_from(2).is_err());

    for (input, field) in [
        (&[3u8, 4, 0x08, 0x80][..], "seq_header_id"),
        (&[4, 4, 0x80, 0x02, 0x80], "chroma_format_idc"),
        (&[3, 4, 0x80, 0x0b], "bit_depth_idc"),
    ] {
        let report = Av2Obu::inspect_slice(input);
        let error = report.parsed.unwrap_err();
        assert_eq!(
            error.to_string(),
            Av2Obu::decode_exact(input).unwrap_err().to_string()
        );
        let node = report
            .tree
            .nodes
            .iter()
            .find(|n| n.name() == field)
            .unwrap();
        assert_eq!(node.status, NodeStatus::Invalid, "{field}");
        if field == "bit_depth_idc" {
            assert_eq!(node.value, SyntaxValue::UInt(2));
            assert_eq!(
                node.value_info().unwrap().status,
                wire_codec::ValueStatus::Reserved
            );
        } else {
            assert!(node.value_info().is_none());
        }
        assert!(
            report
                .tree
                .diagnostics
                .iter()
                .any(|diag| diag.node_id == node.id)
        );
    }
}

#[test]
fn stream_limit_and_bad_record_keep_committed_prefixes() {
    let unit = Av2Obu::try_new(
        Av2ObuHeader::new(Av2ObuType::TemporalDelimiter),
        Bytes::new(),
    )
    .unwrap();
    let over_limit = Av2ObuStream {
        obus: vec![unit; Av2ObuStream::MAX_OBUS as usize + 1],
    };
    let mut out = BytesMut::from(&[1, 2, 3][..]);
    assert!(over_limit.encode(&mut ByteWriter::new(&mut out)).is_err());
    assert_eq!(out.as_ref(), &[1, 2, 3]);
    let raw = [1u8, 8].repeat(over_limit.obus.len());
    assert!(Av2ObuStream::decode_exact(raw.as_slice()).is_err());
    let report = Av2ObuStream::inspect_slice(&[1, 8, 2, 0x88, 0, 1, 8]);
    let prior = report.tree.find_by_path("obu[0]").unwrap();
    assert_eq!(prior.status, NodeStatus::Ok);
    assert_eq!(prior.span.byte_range(), 0..2);
    let fail = report
        .tree
        .find_by_path("obu[1].open_bitstream_unit.obu_header.obu_header_extension.obu_xlayer_id")
        .unwrap();
    assert_eq!(fail.status, NodeStatus::Invalid);
    assert_eq!(fail.span.byte_range(), 4..5);
    let hidden = Av2Obu::try_new(
        Av2ObuHeader::new(Av2ObuType::try_from(26).unwrap()),
        Bytes::from_static(b"PRIVATE-MEDIA"),
    )
    .unwrap();
    assert!(!format!("{hidden:?}").contains("PRIVATE-MEDIA"));
}

#[test]
fn metadata_unit_headers_and_payloads_are_bounded_by_the_declared_record() {
    use codec_av2::metadata::{
        Av2HdrCll, Av2MetadataApplication, Av2MetadataLayer, Av2MetadataNecessity,
        Av2MetadataPayload, Av2MetadataPersistence, Av2MetadataType,
    };

    let group = &[
        25, 0xa4, 0x1f, // grouped, explicit global layer
        0x65, 1, // mixed, application 5, two units
        0x81, 0, 0x14, // non-minimal type 1, ten header bytes
        4, 0x68, 0x0c, // four payload bytes, explicit layers, no persistence, priority 3
        0, 0, 0, 5, 1, 2, 0xaa, // layers 0 and 2, embedded maps, extension
        0, 1, 0, 2, // type 1 payload
        7, 1, // cancel type 7
        0x80, 0, // trailing bits
    ][..];
    let report = Av2Obu::inspect_slice(group);
    let parsed = report.parsed.unwrap();
    assert_eq!(Av2Obu::decode_exact(group).unwrap(), parsed);
    assert_eq!(parsed.encode_to_vec().unwrap(), group);
    assert_partition(&report.tree, group.len());
    let meta = parsed.metadata().unwrap();
    assert_eq!(meta.metadata_necessity_idc, Av2MetadataNecessity::Mixed);
    assert_eq!(
        meta.metadata_application_id,
        Av2MetadataApplication::Wearable
    );
    let first_type = report
        .tree
        .find_by_path("open_bitstream_unit.metadata.metadata_unit[0].metadata_type")
        .unwrap();
    assert_eq!(
        first_type.value_info().unwrap().label,
        "METADATA_TYPE_HDR_CLL"
    );
    assert_eq!(meta.units.len(), 2);
    let first = &meta.units[0];
    assert_eq!(first.metadata_type, Av2MetadataType::HdrCll);
    assert_eq!(
        first.syntax(),
        Some(&Av2MetadataPayload::HdrCll(Av2HdrCll {
            max_cll: 1,
            max_fall: 2,
        }))
    );
    assert_eq!(first.muh_header_size, Some(10));
    assert_eq!(first.muh_layer_idc, Some(Av2MetadataLayer::Values));
    assert_eq!(
        first.muh_persistence_idc,
        Some(Av2MetadataPersistence::None)
    );
    assert_eq!(first.muh_priority, Some(3));
    assert_eq!(first.muh_xlayer_map, Some(5));
    assert_eq!(first.muh_mlayer_map, [1, 2]);
    assert_eq!(first.muh_header_extension_byte, Some(14..15));
    assert_eq!(first.payload, Some(15..19));
    assert_eq!(meta.units[1].payload, None);
    assert!(meta.units[1].is_cancelled());
    assert!(meta.units[1].syntax().is_none());
    assert!(parsed.retained_heap_bytes() > parsed.payload().len());
    assert_field(
        &report.tree,
        "open_bitstream_unit.metadata.metadata_unit[0].metadata_type",
        40,
        56,
        SyntaxValue::UInt(1),
    );
    assert_field(
        &report.tree,
        "open_bitstream_unit.metadata.metadata_unit[1].descriptor.muh_cancel_flag",
        191,
        192,
        SyntaxValue::Bool(true),
    );
    let short = &[7, 0x20, 0x80, 0x83, 0x00, 0x41, 1, 0x80][..];
    let report = Av2Obu::inspect_slice(short);
    let parsed = report.parsed.unwrap();
    assert_eq!(parsed.metadata_is_suffix(), Some(true));
    let layer = report
        .tree
        .find_by_path("open_bitstream_unit.metadata.flags.muh_layer_idc")
        .unwrap();
    assert_eq!(
        layer.value_info().unwrap().status,
        wire_codec::ValueStatus::Unspecified
    );
    assert_eq!(parsed.metadata().unwrap().units[0].payload, Some(3..5));
    assert_eq!(parsed.encode_to_vec().unwrap(), short);
    assert_partition(&report.tree, short.len());
}

#[test]
fn selector_tables_distinguish_absence_from_sentinels_and_boolean_codes() {
    use codec_av2::{frame::Av2FrameParameters, seq::Av2SequenceTransformQuantEntropyConfig};

    let primary = Av2FrameParameters::F.primary_ref_frame.descriptor();
    assert!(primary.resolve(None).value.is_none());
    let label = |raw| {
        primary
            .resolve(Some(&SyntaxValue::UInt(raw)))
            .value
            .map(|v| v.label)
    };
    assert_eq!(label(6), Some("Reference index"));
    assert_eq!(label(7), Some("PRIMARY_REF_NONE"));
    assert_eq!(label(8), None);

    let avg = Av2SequenceTransformQuantEntropyConfig::F
        .avg_cdf_type
        .descriptor();
    for (bit, label) in [(false, "Reference frames"), (true, "Tiles")] {
        let info = avg.resolve(Some(&SyntaxValue::Bool(bit))).value.unwrap();
        assert_eq!(info.label, label);
    }
}

#[test]
fn metadata_codes_distinguish_external_assignments_reservations_and_short_reads() {
    use wire_codec::ValueStatus::*;

    for (app, expected) in [
        (0, Unspecified),
        (1, Assigned),
        (5, Assigned),
        (6, Reserved),
        (15, Reserved),
        (16, Dynamic),
        (31, Dynamic),
    ] {
        let raw = [6, 0x24, app, 0, 10, 1, 0x80];
        let report = Av2Obu::inspect_slice(&raw);
        let obu = report.parsed.unwrap();
        assert_eq!(obu, Av2Obu::decode_exact(&raw[..]).unwrap());
        assert_eq!(obu.encode_to_vec().unwrap(), raw);
        let node = report
            .tree
            .find_by_path("open_bitstream_unit.metadata.flags.metadata_application_id")
            .unwrap();
        assert_eq!(
            report
                .tree
                .find_by_path("open_bitstream_unit.metadata.flags.metadata_necessity_idc")
                .unwrap()
                .value_info()
                .unwrap()
                .status,
            Unspecified
        );
        assert_eq!(node.value, SyntaxValue::UInt(app.into()));
        assert_eq!(node.value_info().unwrap().status, expected);
        assert!(node.desc.semantics.values.unwrap().lookup(32).is_none());
    }

    let path = "open_bitstream_unit.metadata.metadata_type";
    for (raw, code, status, name) in [
        (&[4, 0x20, 8, 0, 0x80][..], 0, Reserved, "Reserved"),
        (
            &[4, 0x20, 8, 9, 0x80],
            9,
            Assigned,
            "METADATA_TYPE_TEMPORAL_POINT_INFO",
        ),
        (
            &[4, 0x20, 8, 10, 0x80],
            10,
            Assigned,
            "METADATA_TYPE_USER_DATA_UNREGISTERED",
        ),
        (&[4, 0x20, 8, 11, 0x80], 11, Reserved, "Reserved"),
        (
            &[8, 0x20, 8, 0xff, 0xff, 0xff, 0xff, 15, 0x80],
            u32::MAX,
            Reserved,
            "Reserved",
        ),
    ] {
        let report = Av2Obu::inspect_slice(raw);
        assert_eq!(
            report.parsed.unwrap().metadata().unwrap().units[0]
                .metadata_type
                .as_u32(),
            code
        );
        let node = report.tree.find_by_path(path).unwrap();
        let info = node.value_info().unwrap();
        assert_eq!((info.status, info.label), (status, name));
        assert!(
            node.desc
                .semantics
                .values
                .unwrap()
                .lookup(1 << 32)
                .is_none()
        );
    }
    let report = Av2Obu::inspect_slice(&[3, 0x20, 8, 0x81]);
    assert!(report.parsed.is_err());
    let partial = report.tree.find_by_path(path).unwrap();
    assert_eq!(partial.status, NodeStatus::Truncated);
    assert!(partial.value_info().is_none());
}

#[test]
fn metadata_flags_alone_or_an_invalid_extent_cannot_borrow_the_next_obu() {
    for raw in [
        &[2, 0x20, 0x40][..],
        &[2, 0x20, 0xc0],
        &[4, 0x20, 0, 1, 0x80],       // no HDR content light levels
        &[5, 0x20, 0, 3, 0x41, 0x80], // country but no provider
        &[2, 0x24, 0x40],
        &[2, 0x24, 0xc0],
        &[2, 0x20, 0x08],                      // no metadata_type
        &[3, 0x20, 0x08, 1],                   // no trailing bits
        &[4, 0x20, 0x38, 1, 0x80],             // explicit layer map unavailable in short form
        &[4, 0x20, 0x08, 1, 0x81],             // bad padding
        &[5, 0x24, 0, 0xff, 0x7f, 0x80],       // count greater than the limit
        &[6, 0x24, 0, 1, 1, 1, 0x80],          // count does not fit
        &[6, 0x24, 0, 0, 1, 3, 0x80],          // header consumes the stop byte
        &[8, 0x24, 0, 0, 1, 4, 0, 0, 0x80],    // two bytes too short for full header
        &[9, 0x24, 0, 0, 1, 6, 4, 0, 0, 0x80], // payload overrun
        &[9, 0x24, 0, 0, 1, 6, 0, 0, 1, 0x80], // reserved bits
        &[6, 0x24, 0, 0, 1, 1, 0x40],          // malformed stop
        &[7, 0x24, 0, 0, 1, 1, 0x80, 1],       // bad whole-byte padding
    ] {
        assert_eq!(raw[0] as usize + 1, raw.len());
        let bytes = Bytes::from([raw, &[1, 0x08]].concat());
        let mut plain = wire_codec::ByteReader::new(bytes.clone());
        let error = Av2Obu::decode(&mut plain).unwrap_err();
        let (report, rest) = Av2Obu::inspect_prefix(bytes);
        assert_eq!(
            error.to_string(),
            report.parsed.unwrap_err().to_string(),
            "{raw:x?}"
        );
        assert_eq!(plain.remaining(), rest.len());
        assert!(rest.ends_with(&[1, 0x08]));
        assert!(!report.tree.diagnostics.is_empty());
        assert!(
            report
                .tree
                .nodes
                .iter()
                .all(|n| n.span.end <= BitPos::from_byte(raw.len()))
        );
    }
}
