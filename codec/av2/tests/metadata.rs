//! AV2 v1.0.0 §§5.17 and 6.16. The grouped hash, scan and presentation-time
//! OBUs were emitted by AVM for a locally generated 128x96 8-bit input.
//! Other examples are independent packings of the syntax tables.
use std::{collections::VecDeque, num::NonZeroU32};

use bytes::{Bytes, BytesMut};
use codec_av2::{
    content::{Av2ContentInterpretation, Av2ScanType as Scan, Av2TimingInfo},
    errors::Av2CodecError,
    metadata::{
        Av2CountingType, Av2HashType, Av2HdrCll, Av2IccInterpretation as Icc, Av2Metadata,
        Av2MetadataApplication as Application, Av2MetadataLayerSpecificity as Specificity,
        Av2MetadataPayload as Payload, Av2MetadataType as Type, Av2MetadataUnit,
        Av2PictureStructure as Picture,
    },
    obu::{Av2Obu, Av2ObuBudget, Av2ObuHeader, Av2ObuStream, Av2ObuType as Kind},
};
use wire_codec::{
    BitHit, BitPos, BitWrite, ByteWriter, MsbBitWriter, NodeStatus, SyntaxTree, SyntaxValue,
    WireDecode, WireEncode, WireInspect, WireInspectWith,
};

const SCAN: &[u8] = &[5, 0x20, 0xa2, 8, 2, 0x80];
const TPI: &[u8] = &[5, 0x20, 0x22, 9, 0, 0x80];
const GROUP_HASH: &[u8] = &[
    0x3a, 0x24, 0x40, 0, 5, 6, 0x31, 0x48, 0, 8, 0xe4, 0xa5, 0x02, 0xc1, 0xce, 0x9f, 0x73, 0x76,
    0xb2, 0xa5, 0xee, 0xbf, 0x22, 0x57, 0xec, 0xa7, 0xb5, 0x85, 0xf3, 0x54, 0x8d, 0x46, 0xc6, 0xb0,
    0x10, 0x6d, 0x12, 0x7e, 0x34, 0xc0, 0xe9, 0x98, 0xd8, 0x2d, 0xb0, 0xde, 0x97, 0x43, 0x1f, 0x25,
    0x09, 0x1e, 0x83, 0xb7, 0x8e, 0xa7, 0x26, 0x75, 0x80,
];

fn short(kind: u32, data: &[u8]) -> Vec<u8> {
    let mut body = BytesMut::from(&[0x20, 0][..]);
    let mut w = ByteWriter::new(&mut body);
    w.write_uleb128(kind.into());
    w.write_slice(data);
    w.write_u8(0x80);
    prefixed(&body)
}

fn prefixed(body: &[u8]) -> Vec<u8> {
    let mut out = BytesMut::new();
    let mut w = ByteWriter::new(&mut out);
    w.write_uleb128(body.len() as u64);
    w.write_slice(body);
    out.to_vec()
}

fn unit(obu: &Av2Obu) -> &Av2MetadataUnit {
    &obu.metadata().unwrap().units[0]
}
fn syntax(obu: &Av2Obu) -> &Payload {
    unit(obu).syntax().unwrap()
}

fn check(raw: &[u8]) -> (Av2Obu, SyntaxTree) {
    let input = Bytes::from([raw, SCAN].concat());
    let (obu, suffix) = Av2Obu::decode_prefix(input.clone()).unwrap();
    let (report, tail) = Av2Obu::inspect_prefix(input.clone());
    assert_eq!(suffix, tail);
    assert_eq!(tail.as_ref(), SCAN);
    assert_eq!(obu, report.parsed.unwrap());
    assert_eq!(obu.encode_to_vec().unwrap(), raw);
    assert_eq!(
        obu.payload().as_ptr(),
        input[raw.len() - obu.payload().len()..].as_ptr()
    );
    assert_eq!(
        Av2Obu::try_new(obu.header(), obu.payload().clone()).unwrap(),
        obu
    );
    let nested = Av2Metadata::inspect_bytes_with(obu.payload().clone(), obu.header());
    assert_eq!(nested.parsed.unwrap(), *obu.metadata().unwrap());
    assert!(nested.tree.diagnostics.is_empty());
    for cut in 1..raw.len().min(63) {
        let mut split = VecDeque::with_capacity(raw.len());
        split.resize(raw.len() - cut, 0u8);
        split.extend(&raw[..cut]);
        split.drain(..raw.len() - cut);
        split.extend(&raw[cut..]);
        assert_eq!(Av2Obu::decode_exact(split).unwrap(), obu);
    }
    let tree = report.tree;
    assert!(tree.diagnostics.is_empty() && !tree.output_budget_exhausted);
    assert_eq!(tree.root().unwrap().span.byte_range(), 0..raw.len());
    // Linear in the size of the tree even for a full 32x32 band grid.
    let mut consumed: Vec<_> = tree.nodes.iter().map(|n| n.span.start).collect();
    for n in &tree.nodes {
        assert_eq!(n.status, NodeStatus::Ok, "{}", n.name());
        if let Some(parent) = n.parent
            && n.span.effective_bits != 0
        {
            let next = &mut consumed[parent.index()];
            assert_eq!(*next, n.span.start, "{}", n.name());
            assert!(
                n.span.end.to_wire_bits() <= tree.nodes[parent.index()].span.end.to_wire_bits()
            );
            *next = n.span.end;
        }
    }
    for (end, n) in consumed.into_iter().zip(&tree.nodes) {
        if end != n.span.start {
            assert_eq!(end, n.span.end, "{}", n.name());
        }
    }
    (obu, tree)
}

fn field(tree: &SyntaxTree, path: &str, start: usize, end: usize) -> SyntaxValue {
    let path = format!("open_bitstream_unit.metadata.{path}");
    let n = tree
        .find_by_path(&path)
        .unwrap_or_else(|| panic!("missing {path}"));
    assert_eq!(n.span.start, BitPos::from_total_bits(0, start), "{path}");
    assert_eq!(n.span.end, BitPos::from_total_bits(0, end), "{path}");
    for i in start..end {
        assert_eq!(
            tree.node_at_bit(BitPos::from_total_bits(0, i)),
            BitHit::Node(n.id),
            "{path}"
        );
    }
    n.value.clone()
}

fn malformed(raw: &[u8], name: &str, bit: usize, status: NodeStatus) {
    let (report, tail) = Av2Obu::inspect_prefix(Bytes::from([raw, SCAN].concat()));
    assert_eq!(tail.as_ref(), SCAN);
    let error = Av2Obu::decode_exact(raw).unwrap_err();
    assert_eq!(error.to_string(), report.parsed.unwrap_err().to_string());
    let n = report
        .tree
        .nodes
        .iter()
        .find(|n| n.name() == name && n.status == status)
        .unwrap_or_else(|| panic!("missing {status:?} {name} in {raw:02x?}: {error}"));
    assert_eq!(
        n.span.start,
        BitPos::from_total_bits(0, bit),
        "{name} {error}"
    );
    assert!(
        report
            .tree
            .diagnostics
            .iter()
            .any(|d| d.node_id == n.id && d.span == n.span)
    );
}

#[test]
fn cll_retains_the_exact_extent_extensions_and_an_independent_trailing_byte() {
    let (obu, tree) = check(&[9, 0x20, 0, 1, 3, 0xe8, 1, 0x90, 0xab, 0x80]);
    assert_eq!(
        syntax(&obu),
        &Payload::HdrCll(Av2HdrCll {
            max_cll: 1000,
            max_fall: 400
        })
    );
    assert_eq!(unit(&obu).payload, Some(2..7));
    assert_eq!(unit(&obu).metadata_unit_remaining_bit, Some(48..56));
    assert_eq!(
        field(&tree, "metadata_payload.metadata_hdr_cll.max_cll", 32, 48),
        SyntaxValue::UInt(1000)
    );
    assert_eq!(
        field(&tree, "metadata_payload.metadata_hdr_cll.max_fall", 48, 64),
        SyntaxValue::UInt(400)
    );
    field(
        &tree,
        "metadata_payload.metadata_unit_remaining_bit",
        64,
        72,
    );
    assert_eq!(
        obu.retained_heap_bytes(),
        obu.payload().len() + size_of::<Av2MetadataUnit>()
    );
    malformed(&[4, 0x20, 0, 1, 0x80], "max_cll", 32, NodeStatus::Truncated);
    malformed(&short(1, &[0, 1, 0]), "max_fall", 48, NodeStatus::Truncated);
    // Header promises just two bytes. A following valid unit must not complete it.
    let group = prefixed(&[
        0x24, 0, 1, 1, 6, 2, 0, 0, 0, 1, 1, 6, 4, 0, 0, 0, 2, 0, 3, 0x80,
    ]);
    malformed(&group, "max_fall", 88, NodeStatus::Truncated);
}

#[test]
fn mastering_display_preserves_unknown_coordinates_and_luminance() {
    let mut data = BytesMut::new();
    let mut w = ByteWriter::new(&mut data);
    for v in [5, 42000, 37000, 4, 37001, 42001, 0, 5] {
        w.write_u16_be(v);
    }
    w.write_u32_be(100_000_000);
    w.write_u32_be(50_000);
    let (obu, tree) = check(&short(2, &data));
    let Payload::HdrMdcv(h) = syntax(&obu) else {
        panic!()
    };
    assert_eq!(
        h.primaries.map(|p| p.coordinates()),
        [(Some(5), Some(42_000)), (Some(37_000), None), (None, None)]
    );
    assert_eq!(h.white_point(), (None, Some(5)));
    assert_eq!(h.luminance(), (Some(50_000), Some(100_000_000)));
    assert_eq!(
        field(
            &tree,
            "metadata_payload.metadata_hdr_mdcv.primary[2].primary_chromaticity_x",
            96,
            112
        ),
        SyntaxValue::UInt(37_001)
    );
    data[16..20].copy_from_slice(&50_000u32.to_be_bytes());
    malformed(&short(2, &data), "luminance_min", 192, NodeStatus::Invalid);
    data[16..].fill(0);
    let (obu, _) = check(&short(2, &data));
    let Payload::HdrMdcv(h) = syntax(&obu) else {
        panic!()
    };
    assert_eq!(h.luminance(), (None, None));
}

#[test]
fn icc_selects_the_external_version_without_dropping_unknown_bytes() {
    use Icc::*;
    for (major, ver, expected) in [
        (4, 0x1f, Unspecified),
        (4, 0x20, Iso15076Part1),
        (4, 0x4e, Iso15076Part1),
        (4, 0x50, Unspecified),
        (5, 0x0f, Iso20677),
        (5, 0x10, Unspecified),
    ] {
        let (obu, tree) = check(&short(7, &[0, 0, 0, 11, 0, 0, 0, 0, major, ver, 0x51]));
        let Payload::IccProfile(profile) = syntax(&obu) else {
            panic!()
        };
        assert_eq!(profile.interpretation(), expected);
        assert_eq!(profile.icc_profile_data_payload_bytes, 2..13);
        assert_eq!(profile.header_prefix, 2..10);
        assert_eq!(profile.profile_tail, 12..13);
        assert_eq!(profile.revision, ver & 15);
        assert_eq!(
            field(
                &tree,
                "metadata_payload.metadata_icc_profile.icc_profile_data_payload_bytes.version.ICCminorVer",
                104,
                108
            ),
            SyntaxValue::UInt(u64::from(ver >> 4))
        );
    }
    malformed(&short(7, &[0; 9]), "version", 104, NodeStatus::Truncated);
}

#[test]
fn provider_and_private_data_have_distinct_typed_prefixes_and_byte_ranges() {
    let data = [
        0xb5, 0, 0x31, b'G', b'A', b'9', b'4', 3, 0xc1, 0xff, 0xfc, 0x11, 0x22, 0xff, 0xaa,
    ];
    let (obu, tree) = check(&short(3, &data));
    let Payload::ItutT35(t) = syntax(&obu) else {
        panic!()
    };
    assert_eq!(t.registered.itu_t_t35_country_code, 0xb5);
    assert!(t.registered.provider.is_some());
    assert_eq!(t.itu_t_t35_payload_bytes, 3..17);
    assert_eq!(t.unparsed, Some(16..17));
    assert!(t.registered.retained_heap_bytes() > 0);
    assert_eq!(
        obu.retained_heap_bytes(),
        obu.payload().len()
            + size_of::<Av2MetadataUnit>()
            + size_of_val(&*t.registered)
            + t.registered.retained_heap_bytes()
    );
    field(
        &tree,
        "metadata_payload.metadata_itut_t35.registered.itu_t_t35_country_code",
        32,
        40,
    );
    field(
        &tree,
        "metadata_payload.metadata_itut_t35.itu_t_t35_payload_bytes",
        144,
        152,
    );
    let (obu, _) = check(&short(3, &[255, 17, 0]));
    let Payload::ItutT35(t) = syntax(&obu) else {
        panic!()
    };
    assert_eq!(t.registered.itu_t_t35_country_code_extension_byte, Some(17));
    assert_eq!(t.itu_t_t35_payload_bytes, 4..5);
    for country in [&[0x41][..], &[255, 0x41][..]] {
        malformed(
            &short(3, country),
            "itu_t_t35_payload_bytes",
            32 + 8 * country.len(),
            NodeStatus::Truncated,
        );
    }
    for tail in [0, 5] {
        let (obu, tree) = check(&short(10, &[0xd5; 21][..16 + tail]));
        let Payload::UserDataUnregistered(u) = syntax(&obu) else {
            panic!()
        };
        assert_eq!(u.uuid_iso_iec_11578, [0xd5; 16]);
        assert_eq!(u.user_data_payload_byte, 18..(18 + tail as u32));
        field(
            &tree,
            "metadata_payload.metadata_user_data_unregistered.uuid_iso_iec_11578",
            32,
            160,
        );
    }
    malformed(
        &short(10, &[0; 15]),
        "uuid_iso_iec_11578",
        32,
        NodeStatus::Truncated,
    );
}

#[test]
fn avm_group_digests_and_short_monochrome_keep_raw_octet_order() {
    let (obu, tree) = check(GROUP_HASH);
    let Payload::DecodedFrameHash(hash) = syntax(&obu) else {
        panic!()
    };
    assert!(hash.per_plane() && !hash.has_grain && !hash.is_monochrome);
    assert_eq!(hash.hash_type, Av2HashType::Md5);
    assert_eq!(hash.frame_hash(), None);
    let planes = hash.plane_hashes().unwrap();
    assert_eq!(planes.len(), 3);
    for (i, plane) in planes.iter().enumerate() {
        let start = 10 + i * 16;
        assert_eq!(plane, &GROUP_HASH[start..start + 16]);
        field(
            &tree,
            &format!(
                "metadata_unit[0].metadata_payload.metadata_decoded_frame_hash.plane[{i}].plane_hash"
            ),
            start * 8,
            (start + 16) * 8,
        );
    }
    let whole = &[
        0x1a, 0x24, 0x40, 0, 5, 6, 0x11, 0x48, 0, 0, 0xc7, 0x8f, 0xd5, 0x80, 0x37, 4, 0x33, 0x4c,
        0xd4, 0x85, 0x63, 0x94, 0xda, 0x4e, 0x99, 0xaf, 0x80,
    ];
    let (obu, tree) = check(whole);
    let Payload::DecodedFrameHash(hash) = syntax(&obu) else {
        panic!()
    };
    assert!(!hash.per_plane() && hash.plane_hashes().is_none());
    assert_eq!(hash.frame_hash().unwrap(), &whole[10..26]);
    field(
        &tree,
        "metadata_unit[0].metadata_payload.metadata_decoded_frame_hash.frame_hash",
        80,
        208,
    );
    let mut data = [0xff; 17];
    data[0] = 0xfe;
    let (obu, _) = check(&short(5, &data));
    let Payload::DecodedFrameHash(hash) = syntax(&obu) else {
        panic!()
    };
    assert!(hash.has_grain && hash.is_monochrome && hash.per_plane());
    assert_eq!(hash.hash_type.as_u8(), 15);
    assert_eq!(hash.plane_hashes().unwrap(), &[[0xff; 16]]);
    data[0] = 1;
    malformed(&short(5, &data), "reserved", 39, NodeStatus::Invalid);
    data[0] = 8;
    malformed(&short(5, &data), "plane_hash", 168, NodeStatus::Truncated);
}

fn timing(scale: u32, units: u32, interval: Option<u32>) -> Av2TimingInfo {
    Av2TimingInfo {
        time_scale: NonZeroU32::new(scale).unwrap(),
        num_units_in_display_tick: NonZeroU32::new(units).unwrap(),
        num_ticks_per_picture_minus_1: interval,
    }
}

fn packed(fields: &[(u32, u64)]) -> Vec<u8> {
    let mut w = MsbBitWriter::new();
    for &(bits, v) in fields {
        w.write_bits(bits, v).unwrap();
    }
    w.into_vec()
}

#[test]
fn timecode_distinguishes_decoding_order_inference_from_output_order() {
    let data = packed(&[
        (8, 0x0c),
        (9, 29),
        (6, 56),
        (6, 34),
        (5, 12),
        (5, 4),
        (4, 9),
    ]);
    let (obu, tree) = check(&short(4, &data));
    let Payload::Timecode(t) = syntax(&obu) else {
        panic!()
    };
    assert_eq!(t.counting_type, Av2CountingType::NoDrop);
    assert!(t.full_timestamp_flag);
    assert_eq!(t.time_offset_value, Some(9));
    assert_eq!(unit(&obu).metadata_unit_remaining_bit, Some(59..64));
    assert_eq!(
        field(
            &tree,
            "metadata_payload.metadata_timecode.time_offset_value",
            71,
            75
        ),
        SyntaxValue::UInt(9)
    );
    assert_eq!(t.resolve(None, None).unwrap().clock_timestamp, None);
    let ntsc = Some(timing(30_000, 1001, Some(0)));
    let prev = t.resolve(None, ntsc).unwrap();
    assert_eq!(
        prev.clock_timestamp,
        Some((12 * 3600 + 34 * 60 + 56) * 30_000 + 29 * 1001 + 9)
    );
    assert!(t.resolve(None, Some(timing(29, 1, None))).is_err());
    assert!(
        t.resolve(None, Some(timing(u32::MAX, u32::MAX, Some(u32::MAX))))
            .is_err()
    );

    let (obu, _) = check(&short(4, &[0, 0, 0]));
    let Payload::Timecode(t) = syntax(&obu) else {
        panic!()
    };
    assert_eq!(
        (t.seconds_value, t.minutes_value, t.hours_value),
        (None, None, None)
    );
    assert!(t.resolve(None, ntsc).is_err());
    let earlier = t.resolve(Some(prev), ntsc).unwrap();
    assert_eq!(
        (
            earlier.hours_value,
            earlier.minutes_value,
            earlier.seconds_value
        ),
        (12, 34, 56)
    );
    assert!(earlier.validate_output(Some(prev)).is_err());
    prev.validate_output(Some(earlier)).unwrap();
    prev.validate_output(Some(prev)).unwrap();
    let data = packed(&[(8, 0x0a), (9, 0), (1, 1), (6, 1), (1, 0), (5, 0)]);
    let (obu, _) = check(&short(4, &data));
    let Payload::Timecode(t) = syntax(&obu) else {
        panic!()
    };
    let resumed = t.resolve(Some(prev), ntsc).unwrap();
    assert_eq!(
        (
            resumed.hours_value,
            resumed.minutes_value,
            resumed.seconds_value
        ),
        (12, 34, 1)
    );
    resumed.validate_output(Some(prev)).unwrap();
}

#[test]
fn timecode_checks_ranges_and_the_longest_partial_form() {
    let data = packed(&[
        (8, 0xf8),
        (9, 0),
        (1, 1),
        (6, 59),
        (1, 1),
        (6, 59),
        (1, 1),
        (5, 23),
        (5, 31),
        (31, 0x7fff_ffff),
    ]);
    let (obu, tree) = check(&short(4, &data));
    let Payload::Timecode(t) = syntax(&obu) else {
        panic!()
    };
    assert_eq!(t.counting_type.as_u8(), 31);
    assert_eq!(t.time_offset_value, Some(0x7fff_ffff));
    assert_eq!(
        t.resolve(None, Some(timing(u32::MAX, u32::MAX, Some(u32::MAX))))
            .unwrap()
            .clock_timestamp,
        Some(86_399 * u64::from(u32::MAX) + 0x7fff_ffff)
    );
    field(
        &tree,
        "metadata_payload.metadata_timecode.time_offset_value",
        74,
        105,
    );
    for (s, m, h, name, bit) in [
        (60, 0, 0, "seconds_value", 49),
        (59, 60, 0, "minutes_value", 55),
        (0, 0, 24, "hours_value", 61),
    ] {
        let data = packed(&[(8, 4), (9, 0), (6, s), (6, m), (5, h), (5, 0)]);
        malformed(&short(4, &data), name, bit, NodeStatus::Invalid);
    }
    malformed(
        &short(4, &[1, 0, 0]),
        "cnt_dropped_flag",
        39,
        NodeStatus::Invalid,
    );
    malformed(
        &short(4, &[0, 0, 3]),
        "time_offset_value",
        55,
        NodeStatus::Invalid,
    );
}

#[test]
fn avm_scan_and_temporal_point_use_their_own_contexts() {
    let (obu, tree) = check(SCAN);
    let Payload::ScanType(scan) = syntax(&obu) else {
        panic!()
    };
    assert_eq!(scan.mps_pic_struct_type, Picture::Frame);
    assert_eq!(scan.mps_source_scan_type_idc, Scan::Progressive);
    field(
        &tree,
        "metadata_payload.metadata_scan_type.mps_source_scan_type_idc",
        37,
        39,
    );
    for raw in 0..=12 {
        let (obu, _) = check(&short(8, &[raw << 3 | 7]));
        let Payload::ScanType(s) = syntax(&obu) else {
            panic!()
        };
        let pic = s.mps_pic_struct_type;
        assert!(s.mps_duplicate_flag);
        assert_eq!(pic.as_u8(), raw);
        assert_eq!(
            pic.elemental_units(),
            match raw {
                3 | 4 | 7 => 2,
                5 | 6 | 8 => 3,
                _ => 1,
            }
        );
        let mut content = Av2ContentInterpretation::default();
        assert!(s.validate(&content).is_err());
        content.ci_scan_type_idc = match raw {
            0 | 7 | 8 => Scan::Progressive,
            3..=6 => Scan::ComplementaryFields,
            _ => Scan::InterlacedField,
        };
        assert_eq!(s.validate(&content).is_err(), matches!(raw, 7 | 8));
        content.timing_info = Some(timing(30, 1, Some(0)));
        s.validate(&content).unwrap();
    }
    malformed(
        &short(8, &[13 << 3]),
        "mps_pic_struct_type",
        32,
        NodeStatus::Invalid,
    );
    let (obu, _) = check(TPI);
    let Payload::TemporalPointInfo(p) = syntax(&obu) else {
        panic!()
    };
    assert_eq!(p.frame_presentation_time, 0);
    let (obu, tree) = check(&short(9, &[255, 255, 255, 255, 143, 128, 128, 0]));
    let Payload::TemporalPointInfo(p) = syntax(&obu) else {
        panic!()
    };
    assert_eq!(p.frame_presentation_time, u32::MAX);
    field(
        &tree,
        "metadata_payload.metadata_temporal_point_info.frame_presentation_time",
        32,
        96,
    );
    malformed(
        &short(9, &[255, 255, 255, 255, 16]),
        "frame_presentation_time",
        32,
        NodeStatus::Invalid,
    );
    for group in [
        &[0x24, 0, 0, 9, 6, 1, 0, 0, 0, 0x80][..],
        &[0x24, 0, 0, 9, 1, 0x80],
    ] {
        malformed(&prefixed(group), "metadata_type", 32, NodeStatus::Invalid);
    }
}

#[test]
fn sparse_targets_header_extensions_cancellation_and_reserved_codes_are_separate() {
    // Global xlayer selection 1 and 30, followed by a cancelled ICC profile.
    let mut body = [
        0xa4, 0x1f, 0x1f, 1, 1, 20, 4, 0x60, 0, 0x40, 0, 0, 2, 1, 0x80, 0xfa, 0, 0, 0xff, 0xff, 7,
        5, 0x22, 0x33, 0x80,
    ];
    let (obu, tree) = check(&prefixed(&body));
    let m = obu.metadata().unwrap();
    assert!(matches!(
        m.metadata_application_id,
        Application::External(_)
    ));
    assert_eq!(m.metadata_application_id.as_u8(), 31);
    assert_eq!(m.units[0].muh_xlayer_map, Some(0x4000_0002));
    assert_eq!(m.units[0].muh_mlayer_map, [1, 128]);
    assert_eq!(m.units[0].muh_header_extension_byte, Some(13..14));
    assert_eq!(m.units[0].payload, Some(14..18));
    assert_eq!(m.units[1].muh_header_extension_byte, Some(20..22));
    assert_eq!(m.units[1].payload, None);
    assert!(m.units[1].is_cancelled());
    assert_eq!(
        obu.retained_heap_bytes(),
        obu.payload().len() + size_of_val(m.units.as_slice()) + 2
    );
    field(
        &tree,
        "metadata_unit[0].header.layer[1].muh_mlayer_map",
        112,
        120,
    );
    field(
        &tree,
        "metadata_unit[0].header.layer[30].muh_mlayer_map",
        120,
        128,
    );
    field(
        &tree,
        "metadata_unit[1].header.muh_header_extension_byte",
        184,
        200,
    );
    body[9] |= 0x80;
    malformed(&prefixed(&body), "muh_xlayer_map", 80, NodeStatus::Invalid);

    let (obu, tree) = check(&short(u32::MAX, &[0xe4, 0]));
    assert_eq!(unit(&obu).metadata_type.as_u32(), u32::MAX);
    assert_eq!(syntax(&obu), &Payload::Reserved);
    assert_eq!(unit(&obu).metadata_unit_remaining_bit, Some(48..64));
    field(
        &tree,
        "metadata_payload.metadata_unit_remaining_bit",
        64,
        80,
    );
    let (obu, _) = check(&short(0, &[]));
    assert_eq!(unit(&obu).payload, Some(2..2));
    assert!(!unit(&obu).is_cancelled());
    let (obu, _) = check(&[4, 0x20, 8, 1, 0x80]);
    assert!(unit(&obu).is_cancelled());
    assert_eq!(unit(&obu).metadata_type, Type::HdrCll);
    for raw in 0..32 {
        let app = Application::try_from(raw).unwrap();
        assert_eq!(app.as_u8(), raw);
        assert_eq!(
            matches!(app, Application::Reserved(_)),
            (6..=15).contains(&raw)
        );
        assert_eq!(matches!(app, Application::External(_)), raw >= 16);
    }
    assert!(Application::try_from(32).is_err());
    for raw in 0..=11 {
        let typ = Type::from(raw);
        assert_eq!(typ.as_u32(), raw);
        assert_eq!(
            typ.layer_specificity(),
            match raw {
                1 | 2 | 7 | 8 => Specificity::NotLayerSpecific,
                3 | 10 => Specificity::PayloadSpecific,
                4..=6 | 9 => Specificity::LayerSpecific,
                _ => Specificity::Reserved,
            }
        );
    }
    assert!(
        Av2Metadata::inspect_slice_with(&[0, 1, 0x80], Av2ObuHeader::new(Kind::TemporalDelimiter))
            .parsed
            .is_err()
    );
}

#[test]
fn bit_and_byte_extensions_do_not_change_banding_components_or_the_grid() {
    let (obu, tree) = check(&short(6, &[0x6b, 0xfc, 0x12]));
    let Payload::BandingHints(h) = syntax(&obu) else {
        panic!()
    };
    assert!(!h.coding_banding_present_flag && h.source_banding_present_flag && h.hints.is_none());
    assert_eq!(unit(&obu).metadata_unit_remaining_bit, Some(18..40));
    field(
        &tree,
        "metadata_payload.metadata_banding_hints.metadata_unit_remaining_bit",
        34,
        40,
    );
    field(
        &tree,
        "metadata_payload.metadata_unit_remaining_bit",
        40,
        56,
    );
    let data = packed(&[
        (4, 0b1011),
        (1, 1),
        (6, 63),
        (4, 15),
        (1, 0),
        (1, 1),
        (6, 0),
        (4, 0),
        (1, 1),
        (5, 1),
        (5, 2),
        (1, 0),
        (3, 0b100),
        (3, 0b011),
        (3, 5),
    ]);
    let (obu, tree) = check(&short(6, &data));
    let Payload::BandingHints(h) = syntax(&obu) else {
        panic!()
    };
    let hints = h.hints.as_ref().unwrap();
    assert_eq!(hints.components.len(), 3);
    assert_eq!(hints.components[0].unwrap().max_band_width(), 67);
    assert_eq!(hints.components[0].unwrap().max_band_step(), 16);
    assert_eq!(hints.components[1], None);
    assert_eq!(hints.components[2].unwrap().max_band_width(), 4);
    let grid = hints.band_units.as_ref().unwrap();
    assert!(grid.sizes.is_none());
    assert_eq!(grid.banding_in_band_unit_present_flag, [1, 6]);
    assert_eq!(grid.present(0, 0), Some(true));
    assert_eq!(grid.present(1, 0), Some(false));
    assert_eq!(grid.present(1, 3), None);
    assert_eq!(grid.present(2, 0), None);
    field(
        &tree,
        "metadata_payload.metadata_banding_hints.hints.band_units.row[1].column[2].banding_in_band_unit_present_flag",
        76,
        77,
    );
    assert_eq!(unit(&obu).metadata_unit_remaining_bit, Some(61..64));
    assert_eq!(
        obu.retained_heap_bytes(),
        obu.payload().len()
            + size_of::<Av2MetadataUnit>()
            + size_of_val(&**hints)
            + size_of_val(&*hints.components)
            + 2 * size_of::<u32>()
    );
}

#[test]
fn every_cell_and_extent_of_the_largest_banding_grid_is_bounded() {
    // All flags, width, step, row/column dimensions and sizes are maximal.
    // 1396 physical syntax bits followed by four arbitrary reserved bits.
    let (obu, tree) = check(&short(6, &[0xff; 175]));
    let Payload::BandingHints(h) = syntax(&obu) else {
        panic!()
    };
    let grid = h.hints.as_ref().unwrap().band_units.as_ref().unwrap();
    assert_eq!((grid.rows(), grid.columns()), (32, 32));
    assert_eq!(grid.present(31, 31), Some(true));
    let sizes = grid.sizes.as_ref().unwrap();
    assert_eq!(sizes.row_height(31), Some(65_536));
    assert_eq!(sizes.column_width(31), Some(65_536));
    assert_eq!(sizes.column_width(32), None);
    assert_eq!(unit(&obu).metadata_unit_remaining_bit, Some(1412..1416));
    field(
        &tree,
        "metadata_payload.metadata_banding_hints.hints.band_units.row[31].column[31].banding_in_band_unit_present_flag",
        1435,
        1436,
    );
    malformed(
        &short(6, &[255; 174]),
        "banding_in_band_unit_present_flag",
        1432,
        NodeStatus::Truncated,
    );
}

fn hdr_grids() -> Vec<u8> {
    // CTA/ITU-T T.35 application 4, one window, two 25x4 grids.
    // Each transmitted byte pair expands to a retained row descriptor.
    // Four cells per row also make storage bind before count on 32-bit hosts.
    let mut data = vec![0xb5, 0, 0x3c, 0, 1, 4, 1];
    let mut b = MsbBitWriter::new();
    b.write_bits(2, 1).unwrap();
    b.write_bits(27, 0).unwrap();
    for grid in 0..2 {
        b.write_bit(true);
        b.write_bits(5, 25).unwrap();
        b.write_bits(5, 4).unwrap();
        for _ in 0..25 {
            b.write_bits(16, 0).unwrap();
        }
        if grid == 0 {
            for _ in 0..4 {
                b.write_bits(17, 0).unwrap();
            }
            b.write_bits(4, 0).unwrap();
            b.write_bits(10, 0).unwrap();
        }
    }
    b.write_bits(2, 0).unwrap();
    data.extend(b.into_vec());
    data
}

#[test]
fn expanded_provider_storage_is_charged_per_group_and_across_records() {
    let data = hdr_grids();
    let (one, _) = check(&short(3, &data));
    let cost = one.retained_heap_bytes() - one.payload().len();
    let max = Av2ObuStream::MAX_METADATA_HEAP_BYTES;
    let allowed = max / cost;
    assert!(allowed + 1 < Av2ObuStream::MAX_METADATA_UNITS);
    let group = |count: usize| {
        let mut body = BytesMut::new();
        let mut w = ByteWriter::new(&mut body);
        w.write_u8(0);
        w.write_uleb128((count - 1) as u64);
        let len = u8::try_from(data.len()).unwrap();
        assert!(len < 128);
        for _ in 0..count {
            w.write_slice(&[3, 6, len, 0, 0]);
            w.write_slice(&data);
        }
        w.write_u8(0x80);
        Av2Obu::try_new(Av2ObuHeader::new(Kind::MetadataGroup), body.freeze())
    };
    let largest = group(allowed).unwrap();
    assert_eq!(
        largest.retained_heap_bytes(),
        largest.payload().len() + cost * allowed
    );
    let mut budget = Av2ObuBudget::default();
    budget.charge(&largest).unwrap();
    assert!(
        matches!(budget.charge(&one), Err(Av2CodecError::MetadataStorageLimit { max: m }) if m == max)
    );
    let stream = Av2ObuStream {
        obus: vec![largest, one],
    };
    assert!(stream.encode_to_vec().is_err());
    drop(stream);
    assert!(
        matches!(group(allowed + 1), Err(Av2CodecError::MetadataStorageLimit { max: m }) if m == max)
    );
}

#[test]
fn no_known_type_accepts_a_truncated_body_or_borrows_the_following_unit() {
    let cases: [(u32, &[u8]); 10] = [
        (1, &[0; 4]),
        (2, &[0; 24]),
        (3, &[0xff, 0x41, 0x51]),
        (4, &[0; 3]),
        (5, &[0; 17]),
        (6, &[0x40]),
        (7, &[0; 10]),
        (8, &[0]),
        (9, &[0x80, 0]),
        (10, &[0; 16]),
    ];
    for (id, body) in cases {
        let (obu, _) = check(&short(id, body));
        if id != 9 {
            let mut group = vec![0x24, 0, 1, id as u8, 6, body.len() as u8, 0, 0];
            group.extend_from_slice(body);
            group.extend_from_slice(&[1, 1, 0x80]);
            let (group, _) = check(&prefixed(&group));
            // For types with external data, the byte ranges shift by the envelope size.
            assert_eq!(unit(&group).metadata_type, unit(&obu).metadata_type);
            assert!(group.metadata().unwrap().units[1].is_cancelled());
        }
        for end in 0..body.len() {
            let raw = short(id, &body[..end]);
            let (report, tail) =
                Av2Obu::inspect_prefix(Bytes::from([raw.as_slice(), TPI].concat()));
            let error = Av2Obu::decode_exact(raw.as_slice()).unwrap_err();
            assert_eq!(report.parsed.unwrap_err().to_string(), error.to_string());
            assert_eq!(tail.as_ref(), TPI);
            assert!(
                report
                    .tree
                    .nodes
                    .iter()
                    .any(|n| n.status == NodeStatus::Truncated),
                "{id} {end} {error}"
            );
            assert!(!report.tree.diagnostics.is_empty());
        }
    }
}

#[test]
fn single_bit_changes_preserve_value_or_failure_and_the_next_record() {
    for raw in [
        GROUP_HASH,
        SCAN,
        TPI,
        &short(3, &hdr_grids()),
        &short(6, &[0xb3, 0x12, 0xfb, 0x55]),
    ] {
        // The length prefix stays intact so every failure is local to this OBU.
        for bit in 16..raw.len() * 8 {
            let mut changed = raw.to_vec();
            changed[bit / 8] ^= 0x80 >> (bit % 8);
            let (report, tail) =
                Av2Obu::inspect_prefix(Bytes::from([changed.as_slice(), SCAN].concat()));
            assert_eq!(tail.as_ref(), SCAN);
            match Av2Obu::decode_exact(changed.as_slice()) {
                Ok(value) => {
                    assert_eq!(report.parsed.unwrap(), value);
                    assert_eq!(value.encode_to_vec().unwrap(), changed);
                    assert!(report.tree.diagnostics.is_empty());
                }
                Err(error) => {
                    assert_eq!(report.parsed.unwrap_err().to_string(), error.to_string());
                    assert!(!report.tree.diagnostics.is_empty(), "{bit} {error}");
                }
            }
        }
    }
}
