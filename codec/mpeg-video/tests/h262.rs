use bytes::Bytes;
use codec_mpeg_video::h262::{
    ExtensionData, Header, Headers, ProfileLevel, StartCode,
    codes::{
        AspectRatio, ChromaFormat, ColourPrimaries, EscapeProfileLevel, ExtensionId, FrameRate,
        Level, MatrixCoefficients, PictureStructure, PictureType, Profile, TransferCharacteristics,
    },
};
use std::collections::VecDeque;
use wire_codec::{
    BitHit, BitPos, BitWrite, MsbBitWriter, NodeStatus, SyntaxTree, SyntaxValue, WireDecode,
    WireInspect,
};
use yams_diagnostics::Diagnostic;

// Header bytes from FFmpeg: testsrc2=s=160x96:r=12:d=0.5, mpeg2video,
// -bf 2 -g 10 -q:v 5, first I, P and B samples up to the first slice.
const SEQUENCE: &[u8] = b"\0\0\x01\xb3\x0a\0\x60\x12\xff\xff\xe0\x18";
const EXT: &[u8] = b"\0\0\x01\xb5\x14\x8a\0\x01\0\x01";
const GROUP: &[u8] = b"\0\0\x01\xb8\0\x08\0\x40";
const I: &[u8] = b"\0\0\x01\0\0\x0f\xff\xf8";
const P: &[u8] = b"\0\0\x01\0\0\xd7\xff\xfb\x80";
const B: &[u8] = b"\0\0\x01\0\0\x5f\xff\xfb\xb8";
const IC: &[u8] = b"\0\0\x01\xb5\x8f\xff\xf3\x41\x80";
const PC: &[u8] = b"\0\0\x01\xb5\x82\x2f\xf3\x41\x80";
const BC: &[u8] = b"\0\0\x01\xb5\x81\x12\x23\x41\x80";

fn cover(tree: &SyntaxTree, n: usize) {
    assert!(tree.diagnostics.is_empty(), "{tree}");
    assert_eq!(tree.root().unwrap().span.wire_bits(), n as u64 * 8);
    for parent in &tree.nodes {
        let mut pos = parent.span.start;
        let mut any = false;
        for child in tree.nodes.iter().filter(|c| c.parent == Some(parent.id)) {
            assert_eq!(child.span.start, pos, "{child:?}");
            assert!(child.span.end <= parent.span.end);
            pos = child.span.end;
            any = true;
        }
        if any {
            assert_eq!(pos, parent.span.end);
        }
    }
}

fn field(tree: &SyntaxTree, path: &str, offset: usize, len: u64, value: u64) {
    let node = tree
        .find_by_path(path)
        .unwrap_or_else(|| panic!("{path}: {tree}"));
    assert_eq!(node.value, SyntaxValue::UInt(value));
    assert_eq!(node.span.start, BitPos::from_total_bits(0, offset));
    assert_eq!(node.span.wire_bits(), len);
    assert_eq!(tree.node_at_bit(node.span.start), BitHit::Node(node.id));
}

fn check(raw: &[u8]) -> (Headers, SyntaxTree) {
    let parsed = Headers::decode_exact(raw).unwrap();
    let report = Headers::inspect_slice(raw);
    assert_eq!(report.parsed.unwrap(), parsed);
    cover(&report.tree, raw.len());
    (parsed, report.tree)
}

fn rejected(raw: &[u8]) -> SyntaxTree {
    let mut reader = wire_codec::ByteReader::from_slice(raw);
    let err = Headers::decode(&mut reader)
        .unwrap_err()
        .diagnostic()
        .unwrap();
    let (report, tail) = Headers::inspect_prefix(Bytes::copy_from_slice(raw));
    let traced = report.parsed.unwrap_err().diagnostic().unwrap();
    // SourceLocation identifies the particular cursor implementation.
    // The wire position and all typed reason fields must agree.
    assert_eq!(reader.remaining(), tail.len(), "{raw:02x?}");
    assert_eq!(err.code(), traced.code());
    assert_eq!(err.fields(), traced.fields(), "{raw:02x?}");
    assert!(!report.tree.diagnostics.is_empty(), "{raw:02x?}");
    report.tree
}

fn bits(code: u8, fields: &[(u32, u64)]) -> Vec<u8> {
    let mut b = MsbBitWriter::new();
    for &(n, value) in fields {
        b.write_bits(n, value).unwrap();
    }
    let mut raw = vec![0, 0, 1, code];
    raw.extend(b.into_vec());
    raw
}

#[test]
fn physical_headers_expose_sequence_group_and_decode_order() {
    let raw = [
        SEQUENCE,
        EXT,
        GROUP,
        I,
        IC,
        &[0, 0, 1, 1, 0x2b, 0xf9, 0, 0],
        P,
        PC,
        B,
        BC,
    ]
    .concat();
    let (packet, tree) = check(&raw);
    let sequence = packet.sequences().next().unwrap();
    assert_eq!(sequence.dimensions(), (160, 96));
    assert_eq!(sequence.frame_rate(), Some((24, 2)));
    assert_eq!(
        sequence.header().aspect_ratio_information,
        AspectRatio::SquareSamples
    );
    assert!(sequence.extension().progressive_sequence);
    assert_eq!(sequence.extension().chroma_format, ChromaFormat::Yuv420);
    let ProfileLevel::Standard(profile) = sequence.extension().profile_and_level_indication else {
        panic!()
    };
    assert_eq!(profile.profile_identification, Profile::Main);
    assert_eq!(profile.level_identification, Level::Main);
    assert_eq!(packet.units().len(), 10);
    let Header::Group(g) = &packet.units()[2].header else {
        panic!()
    };
    assert!(g.closed_gop && !g.broken_link);
    let Header::Slice(slice) = &packet.units()[5].header else {
        panic!()
    };
    assert_eq!(slice.range, 51..55);
    assert_eq!(&raw[slice.range.clone()], &[0x2b, 0xf9, 0, 0]);
    let pictures: Vec<_> = packet
        .units()
        .iter()
        .filter_map(|unit| {
            let Header::Picture(p) = &unit.header else {
                return None;
            };
            Some((p.temporal_reference, p.picture_coding_type))
        })
        .collect();
    assert_eq!(
        pictures,
        [
            (0, PictureType::Intra),
            (3, PictureType::Predictive),
            (1, PictureType::Bidirectional)
        ]
    );
    for n in [4, 7, 9] {
        let Header::Extension(ext) = &packet.units()[n].header else {
            panic!()
        };
        let ExtensionData::Coding(p) = &ext.data else {
            panic!()
        };
        assert_eq!(p.picture_structure, PictureStructure::Frame);
        assert!(p.progressive_frame && p.frame_pred_frame_dct);
    }
    field(&tree, "unit[0].start_code", 24, 8, 0xb3);
    field(
        &tree,
        "unit[0].sequence_header.horizontal_size_value",
        32,
        12,
        160,
    );
    field(
        &tree,
        "unit[0].sequence_header.vertical_size_value",
        44,
        12,
        96,
    );
    field(
        &tree,
        "unit[1].extension.extension_start_code_identifier",
        128,
        4,
        1,
    );
    field(
        &tree,
        "unit[1].extension.sequence_extension.profile_and_level_indication.profile_identification",
        133,
        3,
        4,
    );
    field(
        &tree,
        "unit[3].picture_header.picture_coding_type",
        34 * 8 + 10,
        3,
        1,
    );
    field(
        &tree,
        "unit[4].extension.picture_coding_extension.direction[1].axis[0].f_code",
        42 * 8 + 12,
        4,
        15,
    );
    field(
        &tree,
        "unit[6].picture_header.temporal_reference",
        59 * 8,
        10,
        3,
    );
    for split in 1..raw.len() {
        let mut segmented = VecDeque::with_capacity(raw.len() + 1);
        let lead = segmented.capacity() - split;
        segmented.resize(lead, 0);
        segmented.extend(&raw[..split]);
        segmented.drain(..lead);
        segmented.extend(&raw[split..]);
        assert_eq!(segmented.as_slices().0.len(), split);
        assert_eq!(Headers::decode_exact(segmented).unwrap(), packet);
    }
}

#[test]
fn only_adjacent_sequence_pairs_are_evidence_and_reserved_values_round_trip() {
    for raw in [
        SEQUENCE.to_vec(),
        EXT.to_vec(),
        [SEQUENCE, GROUP, EXT].concat(),
    ] {
        assert_eq!(check(&raw).0.sequences().count(), 0);
    }
    for raw in 0..=255u8 {
        if raw >= 0xb9 {
            assert!(StartCode::try_from(raw).is_err());
        } else {
            assert_eq!(u8::from(StartCode::try_from(raw).unwrap()), raw);
        }
    }
    for raw in 0..16 {
        assert_eq!(u8::from(ExtensionId::try_from(raw).unwrap()), raw);
    }
    let mut data = [SEQUENCE, EXT].concat();
    data[7] = 0xff;
    let (headers, _) = check(&data);
    let s = headers.sequences().next().unwrap();
    assert_eq!(u8::from(s.header().aspect_ratio_information), 15);
    assert!(matches!(s.header().frame_rate_code, FrameRate::Reserved(_)));
    assert_eq!(s.frame_rate(), None);
    assert!(StartCode::try_from(0xb9).is_err());
    assert!(FrameRate::try_from(0).is_err() && AspectRatio::try_from(0).is_err());
    assert!(PictureType::try_from(4).is_err());
}

#[test]
fn truncated_or_bad_headers_do_not_consume_the_next_prefix() {
    for v in [SEQUENCE, EXT, GROUP, I, P, B, IC, PC, BC] {
        for end in 0..v.len() {
            rejected(&v[..end]);
        }
    }
    let next = [&SEQUENCE[..10], EXT].concat();
    let tree = rejected(&next);
    assert!(
        tree.diagnostics
            .iter()
            .all(|d| d.span.end <= BitPos::from_byte(10))
    );
    let mut bad = SEQUENCE.to_vec();
    bad[10] &= !0x20;
    let tree = rejected(&bad);
    let marker = tree
        .find_by_path("unit[0].sequence_header.marker_bit")
        .unwrap();
    assert_eq!(marker.status, NodeStatus::Invalid);
    assert_eq!(marker.span.start, BitPos::new(10, 2));
    assert_eq!(tree.diagnostics[0].span, marker.span);
    for bad in [
        &[0, 0, 1, 0xba][..],
        &[0, 0, 1, 1],
        &[0, 0, 1, 0xb7, 7],
        &[0, 0, 2, 0xb2],
    ] {
        rejected(bad);
    }
    let mut bad = P.to_vec();
    bad[7] |= 4;
    rejected(&bad);
    let mut bad = IC.to_vec();
    bad[8] |= 1;
    rejected(&bad);
    let mut bad = [SEQUENCE, EXT].concat();
    bad[8..11].copy_from_slice(&[0, 0, 0x20]);
    rejected(&bad);
    bad[19] |= 2; // Non-zero high bits make a zero low part valid.
    let headers = check(&bad).0;
    assert_eq!(
        headers.sequences().next().unwrap().bit_rate(),
        (1 << 18) * 400
    );
}

#[test]
fn alternate_assignments_extended_sizes_and_colour_have_separate_bit_fields() {
    let ext = bits(
        0xb5,
        &[
            (4, 1),
            (8, 0x85),
            (1, 0),
            (2, 2),
            (2, 1),
            (2, 2),
            (12, 5),
            (1, 1),
            (8, 1),
            (1, 0),
            (2, 0),
            (5, 0),
        ],
    );
    let display = bits(
        0xb5,
        &[
            (4, 2),
            (3, 5),
            (1, 1),
            (8, 1),
            (8, 1),
            (8, 1),
            (14, 1440),
            (1, 1),
            (14, 1080),
        ],
    );
    let data = [SEQUENCE, &ext, &display].concat();
    let (packet, tree) = check(&data);
    let seq = packet.sequences().next().unwrap();
    assert_eq!(seq.dimensions(), (4256, 8288));
    assert_eq!(seq.bit_rate(), ((5 << 18) + 0x3ffff) * 400);
    assert_eq!(seq.vbv_buffer_bits(), (1024 + 3) * 16384);
    assert_eq!(seq.extension().chroma_format, ChromaFormat::Yuv422);
    assert!(!seq.extension().progressive_sequence);
    let ProfileLevel::Escape(p) = seq.extension().profile_and_level_indication else {
        panic!()
    };
    assert_eq!(p.assignment, EscapeProfileLevel::Yuv422Main);
    let Header::Extension(e) = &packet.units()[2].header else {
        panic!()
    };
    let ExtensionData::Display(d) = &e.data else {
        panic!()
    };
    assert_eq!(
        (d.display_horizontal_size, d.display_vertical_size),
        (1440, 1080)
    );
    assert_eq!(u8::from(d.colour.unwrap().matrix_coefficients), 1);
    field(
        &tree,
        "unit[1].extension.sequence_extension.profile_and_level_indication.assignment",
        133,
        7,
        5,
    );
    field(
        &tree,
        "unit[2].extension.sequence_display_extension.colour.colour_primaries",
        27 * 8,
        8,
        1,
    );
}

#[test]
fn next_start_code_preserves_zero_stuffing_and_extension_bits() {
    let mut bytes = vec![0, 0, 0];
    bytes.extend_from_slice(SEQUENCE);
    bytes.extend([0, 0, 0, 0, 1, 0xb5, 0xd5, 0x26, 0, 0, 1, 0xb7]);
    let (packet, tree) = check(&bytes);
    assert_eq!(packet.units()[0].range, 3..17);
    assert_eq!(packet.units()[1].range, 17..23);
    let Header::Extension(e) = &packet.units()[1].header else {
        panic!()
    };
    let ExtensionData::Unparsed(raw) = &e.data else {
        panic!()
    };
    assert_eq!(raw.extension_bits, 21 * 8 + 4..23 * 8);
    assert_eq!(
        tree.find_by_path("unit[1].extension.extension_bits")
            .unwrap()
            .span
            .effective_bits,
        12
    );
    let mut trailing = bytes;
    trailing.extend([0, 0, 1]);
    rejected(&trailing);
}

#[test]
fn matrix_updates_use_transmission_order_and_validate_each_entry() {
    let mut fields = vec![(4, 3), (1, 1)];
    fields.extend((0..64).map(|i| (8, i + 8)));
    fields.extend([(1, 0), (1, 0), (1, 0)]);
    let data = bits(0xb5, &fields);
    let (packet, tree) = check(&data);
    let Header::Extension(e) = &packet.units()[0].header else {
        panic!()
    };
    let ExtensionData::Matrices(m) = &e.data else {
        panic!()
    };
    assert_eq!(
        m.intra_quantiser_matrix.as_ref().unwrap().coefficient[63],
        71
    );
    field(
        &tree,
        "unit[0].extension.quant_matrix_extension.intra_quantiser_matrix.entry[63].coefficient",
        32 + 5 + 63 * 8,
        8,
        71,
    );
    fields[2].1 = 7;
    rejected(&bits(0xb5, &fields));
    fields[2].1 = 8;
    fields[48].1 = 0;
    rejected(&bits(0xb5, &fields));
}

#[test]
fn limits_and_partial_prefixes_keep_the_same_progress() {
    for bytes in [SEQUENCE.to_vec(), [I, &[0, 0, 1, 0xb5, 0x80]].concat()] {
        let raw = Bytes::from(bytes);
        let mut plain = wire_codec::ByteReader::new(raw.clone());
        let result = Headers::decode(&mut plain);
        let (report, tail) = Headers::inspect_prefix(raw);
        assert_eq!(plain.remaining(), tail.len());
        assert_eq!(result.ok(), report.parsed.ok());
    }
    let large = [0, 0, 1, 0xb2].repeat(65_537);
    assert!(matches!(
        Headers::decode_exact(&large[..]),
        Err(codec_mpeg_video::VideoError::Limit { .. })
    ));
}

#[test]
fn paired_fields_and_composite_parameters_are_owned_by_their_picture() {
    let picture = bits(
        0,
        &[(10, 15), (3, 1), (16, 0xffff), (1, 1), (8, 77), (1, 0)],
    );
    let coding = |structure| {
        bits(
            0xb5,
            &[
                (4, 8),
                (16, 0xffff),
                (2, 2),
                (2, structure),
                (1, 0),
                (1, 0),
                (1, 0),
                (1, 1),
                (1, 0),
                (1, 1),
                (1, 0),
                (1, 0),
                (1, 0),
                (1, 1),
                (1, 1),
                (3, 5),
                (1, 1),
                (7, 49),
                (8, 221),
            ],
        )
    };
    let raw = [picture.as_slice(), &coding(1), &picture, &coding(2)].concat();
    let (headers, tree) = check(&raw);
    for (pair, kind) in headers
        .units()
        .as_chunks::<2>()
        .0
        .iter()
        .zip([PictureStructure::TopField, PictureStructure::BottomField])
    {
        let Header::Picture(picture) = &pair[0].header else {
            panic!()
        };
        assert_eq!(picture.temporal_reference, 15);
        assert_eq!(picture.extra_information_picture, [77]);
        assert!(!format!("{picture:?}").contains("[77]"));
        let Header::Extension(extension) = &pair[1].header else {
            panic!()
        };
        let ExtensionData::Coding(coding) = &extension.data else {
            panic!()
        };
        assert_eq!(coding.picture_structure, kind);
        assert!(coding.alternate_scan && coding.q_scale_type && !coding.progressive_frame);
        let composite = coding.composite_display.unwrap();
        assert_eq!(
            (
                composite.field_sequence,
                composite.burst_amplitude,
                composite.sub_carrier_phase
            ),
            (5, 49, 221)
        );
    }
    field(
        &tree,
        "unit[0].picture_header.extra[0].extra_information_picture",
        62,
        8,
        77,
    );
    let end = headers.units()[3].range.start * 8 + 32;
    field(
        &tree,
        "unit[3].extension.picture_coding_extension.composite_display.sub_carrier_phase",
        end + 46,
        8,
        221,
    );
}

#[test]
fn tree_budget_does_not_end_validation_or_drop_the_final_unit() {
    let mut raw = [0, 0, 1, 0xb2, 7].repeat(32_768);
    raw.extend_from_slice(SEQUENCE);
    raw.extend_from_slice(EXT);
    let r = Headers::inspect_slice(&raw);
    assert!(r.tree.output_budget_exhausted);
    let headers = r.parsed.unwrap();
    assert_eq!(headers, Headers::decode_exact(&raw[..]).unwrap());
    assert_eq!(headers.sequences().count(), 1);
    drop(headers);
    drop(r.tree);
    raw.extend_from_slice(&[0, 0, 1, 0xba]);
    let report = Headers::inspect_slice(&raw);
    assert!(report.tree.output_budget_exhausted);
    assert_eq!(
        report.parsed.unwrap_err().diagnostic().unwrap().code(),
        "mpeg_video.invalid"
    );
}

#[test]
fn empty_slice_diagnostic_stays_at_its_missing_payload() {
    for suffix in [&[][..], GROUP] {
        let raw = [&[0, 0, 1, 7][..], suffix].concat();
        let tree = rejected(&raw);
        let node = tree.find_by_path("unit[0].slice").unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(node.span.start, BitPos::from_byte(4));
        assert_eq!(node.span.wire_bits(), 0);
        assert_eq!(tree.diagnostics[0].span, node.span);
        assert!(tree.find_by_path("unit[1]").is_none());
    }
}

#[test]
fn display_description_uses_the_three_h262_colour_tables() {
    let mut display = bits(
        0xb5,
        &[
            (4, 2),
            (3, 5),
            (1, 1),
            (8, 1),
            (8, 1),
            (8, 1),
            (14, 1440),
            (1, 1),
            (14, 1080),
        ],
    );
    for (i, field_name) in [
        "colour_primaries",
        "transfer_characteristics",
        "matrix_coefficients",
    ]
    .iter()
    .enumerate()
    {
        let path = format!("unit[0].extension.sequence_display_extension.colour.{field_name}");
        let offset = 5 + i;
        display[offset] = 0;
        let tree = rejected(&display);
        let node = tree.find_by_path(&path).unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(node.span.byte_range(), offset..offset + 1);
        assert_eq!(tree.diagnostics[0].span, node.span);
        display[offset] = 1;
    }
    for code in [3, 8, 9, 12, 13, 255] {
        display[5..8].fill(code);
        let (packet, tree) = check(&display);
        let Header::Extension(ext) = &packet.units()[0].header else {
            panic!()
        };
        let ExtensionData::Display(d) = &ext.data else {
            panic!()
        };
        let c = d.colour.unwrap();
        assert_eq!(
            matches!(c.colour_primaries, ColourPrimaries::Reserved(_)),
            code == 3 || code >= 8
        );
        assert_eq!(
            matches!(
                c.transfer_characteristics,
                TransferCharacteristics::Reserved(_)
            ),
            code == 3 || code >= 13
        );
        assert_eq!(
            matches!(c.matrix_coefficients, MatrixCoefficients::Reserved(_)),
            code == 3 || code >= 9
        );
        assert_eq!(
            [
                u8::from(c.colour_primaries),
                u8::from(c.transfer_characteristics),
                u8::from(c.matrix_coefficients)
            ],
            [code; 3]
        );
        field(
            &tree,
            "unit[0].extension.sequence_display_extension.colour.matrix_coefficients",
            56,
            8,
            code.into(),
        );
    }
}

#[test]
fn only_uninterpreted_nonempty_ranges_make_coverage_partial() {
    let (_, headers) = check(&[SEQUENCE, EXT, GROUP, I, IC].concat());
    assert!(!headers.is_partial());
    let (_, empty) = check(&[0, 0, 1, 0xb2]);
    assert!(!empty.is_partial());
    let (_, tree) = check(&[
        0, 0, 1, 0xb2, 42, 0, 0, 1, 0xb0, 1, 2, 0, 0, 1, 0xb5, 0xd5, 0x26, 0, 0, 1, 1, 0x2b, 0xf9,
        0, 0,
    ]);
    assert!(tree.is_partial());
    assert_eq!(tree.coverage().opaque_ranges, 4);
    for (path, offset, len) in [
        ("unit[0].user_data.range", 32, 8),
        ("unit[1].reserved.range", 72, 16),
        ("unit[2].extension.extension_bits", 124, 12),
        ("unit[3].slice.range", 168, 32),
    ] {
        let n = tree.find_by_path(path).unwrap();
        assert!(n.is_opaque());
        assert_eq!(n.span.start, BitPos::from_total_bits(0, offset));
        assert_eq!(n.span.effective_bits, len);
        assert_eq!(tree.node_at_bit(n.span.start), BitHit::Node(n.id));
        assert_ne!(n.meaning.as_deref(), Some("padding/skipped"));
    }
}
