use std::{collections::VecDeque, num::NonZeroU32};

use bytes::{Bytes, BytesMut};
use mpegts_formats::{
    HierarchyType, MpegTsFormatError, Pid, PmtSection, PmtStream, TsDescriptor, VvcClock,
    VvcClockRatio, VvcHdrWcg, VvcStreamType, VvcTemporalRange, VvcTimingAndHrdDescriptor,
    VvcTimingInfo, VvcVideoDescriptor, VvcVideoProperties, descriptor_tag,
    extension_descriptor_tag, stream_type,
};
use wire_codec::{
    BitHit, ByteReader, ByteWriter, FieldRole, InspectValues, NodeStatus, SyntaxTree, SyntaxValue,
    ValueDomain, ValueStatus, WireDecode, WireEncode, WireFrame, WireInspect, crc::crc32_mpeg2,
};

use super::assert_contiguous_coverage;

#[path = "vvc_program.rs"]
mod program;

// Independent H.222.0 V9 Tables 2-133 / 2-139 examples. Lengths include the
// extension tag for HRD but never the common tag or length byte.
const VIDEO: &[u8] = &[0x39, 6, 0x02, 0, 0xb0, 0x33, 0x1f, 0x31];
const SUBSET: &[u8] = &[
    0x39, 16, 0x03, 2, 0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef, 0x50, 0x50, 0xff, 0xb2,
    0xfa, 0xfe,
];
const HRD_ONLY: &[u8] = &[0x3f, 2, 0x15, 0xfe];
const HRD_90KHZ: &[u8] = &[0x3f, 7, 0x15, 0x7f, 0xff, 0, 0, 0x0b, 0xb8];
const HRD_EXPLICIT: &[u8] = &[
    0x3f, 15, 0x15, 0xff, 0x7f, 0, 0, 0, 1, 0, 0, 0x01, 0x2c, 0, 0, 0x03, 0xe9,
];
const BASE_HIERARCHY: &[u8] = &[0x04, 4, 0xff, 0xc5, 0xff, 0xc0];
const SUBSET_HIERARCHY: &[u8] = &[0x04, 4, 0xb3, 0xc9, 0x45, 0xc2];

fn segmented(data: &[u8], split: usize) -> VecDeque<u8> {
    let mut buf = VecDeque::with_capacity(data.len());
    let pad = buf.capacity() - split;
    buf.resize(pad, 0);
    buf.extend(&data[..split]);
    buf.drain(..pad);
    buf.extend(&data[split..]);
    if split > 0 {
        assert_eq!(buf.as_slices().0.len(), split);
    }
    buf
}

fn round_trip(raw: &[u8]) -> (TsDescriptor, SyntaxTree) {
    let d = TsDescriptor::decode_exact(raw).unwrap();
    let report = TsDescriptor::inspect_slice(raw);
    assert_eq!(report.parsed.unwrap(), d);
    assert_eq!(d.encoded_len().unwrap(), raw.len());
    assert_eq!(&d.encode_to_bytes().unwrap()[..], raw);
    assert_contiguous_coverage(&report.tree);
    (d, report.tree)
}

fn check_field(tree: &SyntaxTree, path: &str, start: u32, width: u32, value: SyntaxValue) {
    let node = tree
        .find_by_path(path)
        .unwrap_or_else(|| panic!("missing {path}"));
    assert_eq!(tree.node_path(node.id), path);
    assert_eq!(node.span.start.to_wire_bits(), u64::from(start));
    assert_eq!(node.span.end.to_wire_bits(), u64::from(start + width));
    assert_eq!(node.span.effective_bits, width);
    assert_eq!(node.value, value);
    assert_eq!(tree.node_at_bit(node.span.start), BitHit::Node(node.id));
}

#[test]
fn descriptor_registries_resolve_only_the_selected_tag_space() {
    for (bytes, path, label, status) in [
        (
            &[0x05, 4, b'O', b'p', b'u', b's'][..],
            "descriptor_tag",
            "Registration",
            ValueStatus::Assigned,
        ),
        (VIDEO, "descriptor_tag", "VVC video", ValueStatus::Assigned),
        (
            &[0x3b, 0],
            "descriptor_tag",
            "Reserved",
            ValueStatus::Reserved,
        ),
        (
            &[0x40, 0],
            "descriptor_tag",
            "User private",
            ValueStatus::Private,
        ),
        (
            HRD_ONLY,
            "extension.extension_descriptor_tag",
            "VVC timing and HRD",
            ValueStatus::Assigned,
        ),
        (
            &[0x3f, 1, 1],
            "extension.extension_descriptor_tag",
            "Forbidden",
            ValueStatus::Forbidden,
        ),
        (
            &[0x3f, 1, 0x1a],
            "extension.extension_descriptor_tag",
            "Reserved",
            ValueStatus::Reserved,
        ),
    ] {
        let (_, tree) = round_trip(bytes);
        let node = tree.find_by_path(path).unwrap();
        let info = node.value_info().unwrap();
        assert_eq!((info.label, info.status), (label, status));
        let table = node.desc.semantics.values.unwrap();
        assert!((0..=0xff).all(|raw| table.lookup(raw).is_some()));
        assert!(table.lookup(0x100).is_none());
    }
    let (_, dvb) = round_trip(&[0x7f, 2, 0x15, 0]);
    assert!(dvb.find_by_path("extension_descriptor_tag").is_none());
    let short = TsDescriptor::inspect_slice(&[]);
    assert!(short.parsed.is_err());
    assert!(
        short
            .tree
            .nodes
            .iter()
            .all(|node| node.value_info().is_none())
    );
}

#[test]
fn private_descriptor_uses_are_scoped_to_their_profile_and_tag_space() {
    let dvb = &media_standards::ETSI_EN_300_468_V1161;
    let atsc = &media_standards::ATSC_A53_3_2023;
    for (tag, label, spec, clause) in [
        (0x6a, "DVB AC-3", dvb, "Table 12"),
        (0x7a, "DVB Enhanced AC-3", dvb, "Table 12"),
        (0x7f, "DVB extension", dvb, "Table 12"),
        (0x81, "ATSC AC-3", atsc, "5.8.1.1"),
        (0xcc, "ATSC E-AC-3", atsc, "5.8.1.3"),
    ] {
        let (_, tree) = round_trip(&[tag, 1, 0x15]);
        let node = tree.find_by_path("descriptor_tag").unwrap();
        let entry = node.value_info().unwrap();
        assert_eq!((entry.label, entry.status), (label, ValueStatus::Private));
        assert_eq!(entry.refs[0].spec, spec);
        assert_eq!(entry.refs[0].clause, Some(clause));
        assert!(tree.find_by_path("extension_descriptor_tag").is_none());
        let table = node.desc.semantics.values.unwrap();
        for other in [0x69, 0x6b, 0x80, 0x82, 0x86, 0xff] {
            let row = table.lookup(other).unwrap();
            assert_eq!(row.status, ValueStatus::Private);
            assert!(row.refs.is_empty());
        }
    }
}

#[test]
fn vvc_profile_level_and_hdr_dependent_tags_have_distinct_sources() {
    let (_, tree) = round_trip(VIDEO);
    for (path, table, label) in [
        (
            "vvc_video.profile_idc",
            media_standards::VvcProfileIdc::TABLE,
            "Main 10",
        ),
        (
            "vvc_video.level_idc",
            media_standards::VvcLevelIdc::TABLE,
            "Level 3.1",
        ),
    ] {
        let node = tree.find_by_path(path).unwrap();
        assert_eq!(node.desc.semantics.values, Some(table));
        assert_eq!(node.value_info().unwrap().label, label);
    }
    let tag = tree
        .find_by_path("vvc_video.video_properties.video_properties_tag")
        .unwrap();
    assert_eq!(tag.desc.semantics.domain, Some(ValueDomain::Contextual));
    assert!(tag.value_info().is_none());
    for (hdr, label, max) in [
        (VvcHdrWcg::Sdr, "BT709_YCC", 5),
        (VvcHdrWcg::WcgOnly, "BT2020_YCC_NCL", 4),
        (VvcHdrWcg::HdrWcg, "BT2100_PQ_YCC", 5),
        (VvcHdrWcg::NoIndication, "Reserved or private", 15),
    ] {
        let table = hdr.video_properties_table();
        assert_eq!(table.lookup(1).unwrap().label, label);
        assert!(table.lookup(16).is_none());
        for raw in 0..=15 {
            let status = match raw {
                0 => ValueStatus::Unspecified,
                _ if hdr == VvcHdrWcg::NoIndication => ValueStatus::Private,
                _ if raw <= max => ValueStatus::Assigned,
                _ => ValueStatus::Reserved,
            };
            assert_eq!(table.lookup(u64::from(raw)).unwrap().status, status);
            assert_eq!(VvcVideoProperties::try_new(hdr, raw).is_ok(), raw <= max);
        }
    }
}

#[test]
fn video_descriptor_retains_every_flag_and_indexed_subprofile() {
    let (base, tree) = round_trip(VIDEO);
    assert_eq!(
        base,
        TsDescriptor::VvcVideo(VvcVideoDescriptor {
            profile_idc: 1,
            tier_flag: false,
            sub_profile_idc: vec![],
            progressive_source_flag: true,
            interlaced_source_flag: false,
            non_packed_constraint_flag: true,
            frame_only_constraint_flag: true,
            level_idc: 51,
            vvc_still_present_flag: false,
            vvc_24hr_picture_present_flag: false,
            video_properties: VvcVideoProperties::try_new(VvcHdrWcg::Sdr, 1).unwrap(),
            temporal_range: None,
        })
    );
    assert!(tree.find_by_path("temporal_id_min").is_none());
    let (d, tree) = round_trip(SUBSET);
    let TsDescriptor::VvcVideo(video) = d else {
        panic!()
    };
    assert!(video.tier_flag && video.interlaced_source_flag && video.frame_only_constraint_flag);
    assert!(!video.progressive_source_flag && !video.non_packed_constraint_flag);
    assert!(video.vvc_still_present_flag && video.vvc_24hr_picture_present_flag);
    assert_eq!(video.sub_profile_idc, [0x01234567, 0x89abcdef]);
    assert_eq!(
        video.temporal_range,
        Some(VvcTemporalRange::try_new(2, 6).unwrap())
    );
    assert_eq!(video.video_properties.hdr_wcg_idc(), VvcHdrWcg::HdrWcg);
    assert_eq!(video.video_properties.video_properties_tag(), 2);
    check_field(&tree, "vvc_video.profile_idc", 16, 7, SyntaxValue::UInt(1));
    check_field(
        &tree,
        "vvc_video.sub_profile[1].sub_profile_idc",
        64,
        32,
        SyntaxValue::UInt(0x89abcdef),
    );
    check_field(
        &tree,
        "vvc_video.temporal_layer_subset_flag",
        112,
        1,
        SyntaxValue::Bool(true),
    );
    check_field(
        &tree,
        "vvc_video.video_properties.hdr_wcg_idc",
        120,
        2,
        SyntaxValue::UInt(2),
    );
    check_field(
        &tree,
        "vvc_video.temporal_range.temporal_id_max",
        141,
        3,
        SyntaxValue::UInt(6),
    );
    let field = tree.find_by_path("profile_idc").unwrap();
    assert!(
        field
            .semantics()
            .refs()
            .any(|r| r.spec == &media_standards::H222_0_V9 && r.clause == Some("2.6.129"))
    );
    let id = tree.find_by_path("sub_profile[1].sub_profile_idc").unwrap();
    assert_eq!(&SUBSET[id.span.byte_range()], &[0x89, 0xab, 0xcd, 0xef]);
}

#[test]
fn timing_branches_distinguish_implicit_and_explicit_ninety_khz() {
    let (flags, tree) = round_trip(HRD_ONLY);
    assert_eq!(
        flags,
        TsDescriptor::VvcTimingAndHrd(VvcTimingAndHrdDescriptor {
            hrd_management_valid_flag: true,
            picture_and_timing_info: None,
        })
    );
    assert!(tree.find_by_path("90kHz_flag").is_none());
    let (clock, tree) = round_trip(HRD_90KHZ);
    assert_eq!(
        clock,
        TsDescriptor::VvcTimingAndHrd(VvcTimingAndHrdDescriptor {
            hrd_management_valid_flag: false,
            picture_and_timing_info: Some(VvcTimingInfo {
                clock: VvcClock::Khz90,
                num_units_in_tick: NonZeroU32::new(3000).unwrap()
            }),
        })
    );
    assert!(tree.find_by_path("N").is_none());
    let (explicit, tree) = round_trip(HRD_EXPLICIT);
    assert_eq!(
        explicit,
        TsDescriptor::VvcTimingAndHrd(VvcTimingAndHrdDescriptor {
            hrd_management_valid_flag: true,
            picture_and_timing_info: Some(VvcTimingInfo {
                clock: VvcClock::Explicit(VvcClockRatio {
                    n: NonZeroU32::MIN,
                    k: NonZeroU32::new(300).unwrap()
                }),
                num_units_in_tick: NonZeroU32::new(1001).unwrap()
            }),
        })
    );
    check_field(
        &tree,
        "extension.extension_descriptor_tag",
        16,
        8,
        SyntaxValue::UInt(0x15),
    );
    let prefix = "extension.vvc_timing_and_hrd.picture_and_timing_info";
    check_field(
        &tree,
        &format!("{prefix}.clock.90kHz_flag"),
        32,
        1,
        SyntaxValue::Bool(false),
    );
    check_field(
        &tree,
        &format!("{prefix}.clock.N"),
        40,
        32,
        SyntaxValue::UInt(1),
    );
    check_field(
        &tree,
        &format!("{prefix}.clock.K"),
        72,
        32,
        SyntaxValue::UInt(300),
    );
    check_field(
        &tree,
        &format!("{prefix}.num_units_in_tick"),
        104,
        32,
        SyntaxValue::UInt(1001),
    );
    assert_eq!(tree.find_by_path("N").unwrap().role(), FieldRole::Stored);
}

fn assert_invalid(tree: &SyntaxTree, path: &str) {
    let node = tree
        .find_by_path(path)
        .unwrap_or_else(|| panic!("missing {path}"));
    assert_eq!(node.status, NodeStatus::Invalid, "{path}");
    let diagnostic = &tree.diagnostics[0];
    assert_eq!(diagnostic.node_id, node.id, "{path}");
    assert_eq!(diagnostic.span, node.span, "{path}");
    assert_eq!(tree.root().unwrap().status, NodeStatus::Invalid);
}

fn malformed(raw: &[u8], path: &str) {
    let mut r = ByteReader::new(raw);
    let error = TsDescriptor::decode(&mut r).unwrap_err();
    let (report, suffix) = TsDescriptor::inspect_prefix(Bytes::copy_from_slice(raw));
    let traced = report.parsed.unwrap_err();
    assert!(!error.is_truncated(), "{path}");
    assert_eq!(error.to_string(), traced.to_string());
    assert_eq!(r.remaining(), suffix.len());
    assert_invalid(&report.tree, path);
}

#[test]
fn bounded_descriptor_rejects_reserved_bits_counts_and_condition_mismatches_at_the_field() {
    for (raw, index, value, field) in [
        (VIDEO, 1, 5, "descriptor_length"),
        (VIDEO, 1, 7, "descriptor_length"),
        (VIDEO, 3, 255, "num_sub_profiles"),
        (VIDEO, 4, 0xb1, "reserved_zero_4bits"),
        (VIDEO, 6, 0x9f, "temporal_layer_subset_flag"),
        (VIDEO, 6, 0x1e, "vvc_video.reserved"),
        (VIDEO, 7, 0x11, "video_properties.reserved"),
        (VIDEO, 7, 0x36, "video_properties_tag"),
        (VIDEO, 7, 0x75, "video_properties_tag"),
        (VIDEO, 7, 0xb6, "video_properties_tag"),
        (SUBSET, 14, 0x7f, "temporal_layer_subset_flag"),
        (SUBSET, 16, 0xf2, "reserved_min"),
        (SUBSET, 17, 0xf6, "reserved_max"),
        (SUBSET, 16, 0xff, "temporal_id_min"),
        (SUBSET, 17, 0xff, "temporal_id_max"),
        (SUBSET, 17, 0xf9, "temporal_id_max"),
        (HRD_ONLY, 3, 0xfc, "vvc_timing_and_hrd.reserved"),
        (HRD_ONLY, 3, 0xff, "picture_and_timing_info_present_flag"),
        (HRD_90KHZ, 4, 0xfe, "clock.reserved"),
        (HRD_90KHZ, 4, 0x7f, "90kHz_flag"),
        (HRD_EXPLICIT, 4, 0xff, "90kHz_flag"),
        (HRD_EXPLICIT, 8, 0, "N"),
        (BASE_HIERARCHY, 3, 5, "hierarchy.reserved_1"),
        (BASE_HIERARCHY, 4, 0xbf, "hierarchy.reserved_2"),
        (BASE_HIERARCHY, 5, 0, "hierarchy.reserved_3"),
    ] {
        let mut bad = raw.to_vec();
        bad[index] = value;
        malformed(&bad, field);
    }
    for (index, field) in [(9, "K"), (13, "num_units_in_tick")] {
        let mut bad = HRD_EXPLICIT.to_vec();
        bad[index..index + 4].fill(0);
        malformed(&bad, field);
    }
    malformed(&[0x3f, 0], "descriptor_length");
    malformed(&[0x3f, 1, 0x15], "extension_descriptor_tag");
    let mut private = VIDEO.to_vec();
    private[7] = 0xff;
    round_trip(&private);
}

#[test]
fn segmented_input_truncation_and_suffixes_agree_for_plain_and_traced_descriptors() {
    for raw in [
        VIDEO,
        SUBSET,
        HRD_ONLY,
        HRD_90KHZ,
        HRD_EXPLICIT,
        BASE_HIERARCHY,
        SUBSET_HIERARCHY,
    ] {
        let (decoded, _) = round_trip(raw);
        for cut in 0..raw.len() {
            let mut reader = ByteReader::new(&raw[..cut]);
            let error = TsDescriptor::decode(&mut reader).unwrap_err();
            let (report, rem) = TsDescriptor::inspect_prefix(Bytes::copy_from_slice(&raw[..cut]));
            assert!(error.is_truncated());
            assert_eq!(error.to_string(), report.parsed.unwrap_err().to_string());
            assert_eq!(reader.into_inner(), &rem[..]);
            assert_eq!(report.tree.root().unwrap().status, NodeStatus::Truncated);
            let diagnostic = &report.tree.diagnostics[0];
            assert_eq!(diagnostic.span.end.to_wire_bits() as usize, 8 * cut);
            assert_eq!(
                TsDescriptor::decode_exact(segmented(raw, cut)).unwrap(),
                decoded
            );
            assert_eq!(
                TsDescriptor::peek_frame_len(&raw[..cut]).unwrap(),
                (cut >= 2).then_some(raw.len())
            );
        }
        let input = Bytes::from([raw, VIDEO].concat());
        let (plain, trailing) = TsDescriptor::decode_prefix(input.clone()).unwrap();
        let (traced, rem) = TsDescriptor::inspect_prefix(input.clone());
        assert_eq!(plain, decoded);
        assert_eq!(plain, traced.parsed.unwrap());
        assert_eq!(trailing, rem);
        assert_eq!(&rem[..], VIDEO);
        assert_eq!(
            TsDescriptor::peek_frame_len(&input).unwrap(),
            Some(raw.len())
        );
        assert!(TsDescriptor::decode_exact(input.clone()).is_err());
        assert!(TsDescriptor::inspect_bytes(input).parsed.is_err());
    }
}

// Hand-built PMT: program 1, PCR and first ES at 0x100. Only the CRC is computed.
fn pmt_bytes(streams: &[(u8, &[u8])]) -> Bytes {
    let mut raw = vec![0x02, 0xb0, 0, 0, 1, 0xc1, 0, 0, 0xe1, 0, 0xf0, 0];
    for (index, &(kind, desc)) in streams.iter().enumerate() {
        raw.extend_from_slice(&[kind, 0xe1, index as u8, 0xf0, desc.len() as u8]);
        raw.extend_from_slice(desc);
    }
    raw[2] = u8::try_from(raw.len() + 1).unwrap();
    raw.extend_from_slice(&crc32_mpeg2(&raw).to_be_bytes());
    Bytes::from(raw)
}

#[test]
fn hierarchy_zero_indications_are_distinct_from_the_reserved_one_bits() {
    let (_, base) = round_trip(BASE_HIERARCHY);
    let (_, subset) = round_trip(SUBSET_HIERARCHY);
    for name in [
        "no_view_scalability_flag",
        "no_temporal_scalability_flag",
        "no_spatial_scalability_flag",
        "no_quality_scalability_flag",
        "tref_present_flag",
    ] {
        let node = base.find_by_path(name).unwrap();
        assert_eq!(node.value, SyntaxValue::Bool(true));
        assert_eq!(node.value_info().unwrap().status, ValueStatus::Reserved);
    }
    for (name, label) in [
        ("no_temporal_scalability_flag", "Higher frame rate"),
        ("tref_present_flag", "TREF permitted"),
    ] {
        let node = subset.find_by_path(name).unwrap();
        assert_eq!(node.value, SyntaxValue::Bool(false));
        assert_eq!(node.value_info().unwrap().label, label);
    }
}

#[test]
fn pmt_assignments_distinguish_private_sections_from_profile_codes() {
    let raw = pmt_bytes(&[
        (0x05, &[]),
        (0x86, &[]),
        (0x90, &[]),
        (0x81, &[]),
        (0x87, &[]),
    ]);
    let report = PmtSection::inspect_bytes(raw);
    assert_eq!(report.parsed.unwrap().streams.len(), 5);
    for (index, label, status, clause) in [
        (0, "Private sections", ValueStatus::Assigned, None),
        (
            1,
            "SCTE 35 splice information",
            ValueStatus::Private,
            Some("9.9.1"),
        ),
        (2, "User private", ValueStatus::Private, None),
        (3, "ATSC AC-3", ValueStatus::Private, Some("5.7.1")),
        (4, "ATSC E-AC-3", ValueStatus::Private, Some("5.7.3")),
    ] {
        let path = format!("body.stream[{index}].stream_type");
        let node = report.tree.find_by_path(&path).unwrap();
        let entry = node.value_info().unwrap();
        assert_eq!((entry.label, entry.status), (label, status));
        assert_eq!(entry.refs.first().and_then(|r| r.clause), clause);
        let table = node.desc.semantics.values.unwrap();
        assert!((0..=0xff).all(|code| table.lookup(code).is_some()));
        assert!(table.lookup(0x100).is_none());
    }
}

#[test]
fn pmt_classification_tracks_declared_dependency_without_promoting_a_subset() {
    let mut base = SUBSET.to_vec();
    base[16] = 0xf8;
    base[17] = 0xf9;
    let base_loop = [BASE_HIERARCHY, &base, HRD_ONLY].concat();
    let subset_loop = [SUBSET_HIERARCHY, SUBSET, HRD_EXPLICIT].concat();
    let raw = pmt_bytes(&[
        (0x33, &base_loop),
        (0x34, &subset_loop),
        (0x24, &[]),
        (0x1b, &[]),
    ]);
    let pmt = PmtSection::decode_exact(raw.clone()).unwrap();
    let report = PmtSection::inspect_bytes(raw.clone());
    assert_eq!(report.parsed.unwrap(), pmt);
    assert_eq!(pmt.encode_to_bytes().unwrap(), raw);
    assert_contiguous_coverage(&report.tree);
    assert_eq!(
        pmt.streams[0].vvc_stream_type(),
        Some(VvcStreamType::VideoOrTemporalSubBitstream)
    );
    assert_eq!(
        pmt.streams[1].vvc_stream_type(),
        Some(VvcStreamType::TemporalSubset)
    );
    assert!(
        pmt.streams[2..]
            .iter()
            .all(|s| s.vvc_stream_type().is_none())
    );
    let base = pmt.streams[0].hierarchies().next().unwrap();
    assert_eq!(base.hierarchy_type, HierarchyType::BaseLayer);
    assert_eq!(base.hierarchy_embedded_layer_index, 63);
    assert_eq!(base.dependency_layer_index(), None);
    let subset = pmt.streams[1].hierarchies().next().unwrap();
    assert_eq!(subset.hierarchy_type, HierarchyType::TemporalScalability);
    assert_eq!(
        subset.dependency_layer_index(),
        Some(base.hierarchy_layer_index)
    );
    assert_eq!(subset.hierarchy_layer_index, 9);
    assert_eq!(subset.hierarchy_channel, 2);
    let stream = report
        .tree
        .find_by_path("body.stream[1].stream_type")
        .unwrap();
    assert_eq!(
        stream.value_info().unwrap().label,
        "VVC temporal video subset"
    );
    assert_eq!(stream.value_info(), VvcStreamType::TABLE.lookup(0x34));
    assert!(VvcStreamType::TABLE.lookup(0x24).is_none());
    assert_eq!(
        report
            .tree
            .find_by_path("body.stream[2].stream_type")
            .unwrap()
            .value_info()
            .unwrap()
            .label,
        "HEVC"
    );
    let path = "body.stream[1].descriptors.descriptor[1].vvc_video.temporal_range.temporal_id_min";
    let byte = 12 + 5 + base_loop.len() + 5 + SUBSET_HIERARCHY.len() + 16;
    check_field(
        &report.tree,
        path,
        byte as u32 * 8 + 5,
        3,
        SyntaxValue::UInt(2),
    );
    let unresolved = PmtSection::decode_exact(pmt_bytes(&[(0x34, &subset_loop)])).unwrap();
    assert_eq!(
        unresolved.streams[0].vvc_stream_type(),
        Some(VvcStreamType::TemporalSubset)
    );
    assert_eq!(
        unresolved.streams[0].descriptors,
        pmt.streams[1].descriptors
    );
    let no_desc = PmtSection::decode_exact(pmt_bytes(&[(0x33, &[]), (0x34, &[])])).unwrap();
    assert_eq!(no_desc.streams[0].stream_type, stream_type::VVC);
    assert_eq!(
        no_desc.streams[1].stream_type,
        stream_type::VVC_TEMPORAL_SUBSET
    );
    assert_eq!(no_desc.streams[1].hierarchies().count(), 0);
    for cut in 0..raw.len() {
        let mut reader = ByteReader::new(raw.slice(..cut));
        let plain = PmtSection::decode(&mut reader).unwrap_err();
        let (report, rem) = PmtSection::inspect_prefix(raw.slice(..cut));
        assert!(plain.is_truncated(), "cut {cut}");
        assert_eq!(plain.to_string(), report.parsed.unwrap_err().to_string());
        assert_eq!(reader.into_inner(), rem);
        assert_eq!(report.tree.root().unwrap().status, NodeStatus::Truncated);
        assert_eq!(PmtSection::decode_exact(segmented(&raw, cut)).unwrap(), pmt);
    }
}

#[test]
fn hierarchy_indices_are_unique_across_program_elements_and_report_the_second_field() {
    let raw = pmt_bytes(&[
        (stream_type::VVC, BASE_HIERARCHY),
        (stream_type::AAC_ADTS, BASE_HIERARCHY),
    ]);
    let mut reader = ByteReader::new(raw.clone());
    let plain = PmtSection::decode(&mut reader).unwrap_err();
    assert!(matches!(
        plain,
        MpegTsFormatError::InvalidDescriptorField {
            field: "hierarchy_layer_index",
            value: 5,
            ..
        }
    ));
    let (report, rem) = PmtSection::inspect_prefix(raw);
    assert_eq!(plain.to_string(), report.parsed.unwrap_err().to_string());
    assert_eq!(reader.into_inner(), rem);
    let path = "body.stream[1].descriptors.descriptor[0].hierarchy.hierarchy_layer_index";
    assert_invalid(&report.tree, path);
    let field = report.tree.find_by_path(path).unwrap();
    // PMT bytes 0..12, first ES 12..23, second ES header 23..28,
    // descriptor header 28..30, flags 30, two reserved bits in byte 31.
    assert_eq!(field.span.start.to_wire_bits(), 31 * 8 + 2);
    assert_eq!(field.span.end.to_wire_bits(), 32 * 8);

    let mut valid = BASE_HIERARCHY.to_vec();
    valid[3] = 0xff;
    let bytes = pmt_bytes(&[
        (stream_type::VVC, BASE_HIERARCHY),
        (stream_type::AAC_ADTS, &valid),
    ]);
    let mut section = PmtSection::decode_exact(bytes.clone()).unwrap();
    assert_eq!(section.encode_to_bytes().unwrap(), bytes);
    section.streams[1].descriptors[0] = TsDescriptor::decode_exact(BASE_HIERARCHY).unwrap();
    let err = PmtSection::new(1, 0, section.pcr_pid, vec![], section.streams.clone()).unwrap_err();
    assert_eq!(plain.to_string(), err.to_string());
    let mut out = BytesMut::from(&b"prefix"[..]);
    let err = section.encode(&mut ByteWriter::new(&mut out)).unwrap_err();
    assert_eq!(plain.to_string(), err.to_string());
    assert_eq!(&out[..], b"prefix");
}

#[test]
fn pmt_rejects_conflicting_stream_metadata_on_read_and_write() {
    let mut wrong_min = SUBSET.to_vec();
    wrong_min[16] = 0xf8;
    for (stream_type, desc, path) in [
        (0x34, VIDEO, "temporal_layer_subset_flag"),
        (0x34, &wrong_min, "temporal_id_min"),
        (0x33, SUBSET, "temporal_id_min"),
        (0x33, SUBSET_HIERARCHY, "hierarchy_type"),
        (0x34, BASE_HIERARCHY, "hierarchy_type"),
        (0x24, VIDEO, "descriptor_tag"),
    ] {
        let raw = pmt_bytes(&[(stream_type, desc)]);
        let plain = PmtSection::decode_exact(raw.clone()).unwrap_err();
        let report = PmtSection::inspect_bytes(raw);
        assert_invalid(&report.tree, path);
        assert_eq!(plain.to_string(), report.parsed.unwrap_err().to_string());
        let mut pmt = PmtSection::new(1, 0, Pid::PAT, vec![], vec![]).unwrap();
        pmt.streams.push(PmtStream {
            stream_type,
            elementary_pid: Pid::new(0x100).unwrap(),
            descriptors: vec![TsDescriptor::decode_exact(desc).unwrap()],
        });
        let mut bytes = BytesMut::from(&b"prefix"[..]);
        let err = pmt.encode(&mut ByteWriter::new(&mut bytes)).unwrap_err();
        assert_eq!(plain.to_string(), err.to_string());
        assert_eq!(bytes, &b"prefix"[..]);
    }
    let bounded = pmt_bytes(&[(0x33, &[0x39, 6, 0x02]), (0x34, SUBSET)]);
    let report = PmtSection::inspect_bytes(bounded.clone());
    assert_invalid(&report.tree, "descriptor_length");
    assert!(matches!(
        PmtSection::decode_exact(bounded),
        Err(MpegTsFormatError::DescriptorLengthOutOfBounds {
            declared: 6,
            remaining: 1
        })
    ));
    assert!(report.tree.find_by_path("body.stream[1]").is_none());
}

#[test]
fn unknown_mpeg_extensions_and_audio_descriptors_survive_without_reclassification() {
    for raw in [
        &[0x3f, 3, 0x16, 0x15, 0x39][..],
        &[0x3f, 1, 0xe1],
        &[0x7f, 2, 0x15, 0x00],
        &[0x80, 3, 1, 2, 3],
        &[0x3a, 1, 0],
        &[0x80, 0],
    ] {
        let (other, _) = round_trip(raw);
        let input = Bytes::copy_from_slice(raw);
        let decoded = TsDescriptor::decode_exact(input.clone()).unwrap();
        assert_eq!(other, decoded);
        let TsDescriptor::Other {
            descriptor_tag,
            data,
        } = decoded
        else {
            panic!()
        };
        assert_eq!(descriptor_tag, raw[0]);
        assert_eq!(data, &raw[2..]);
        if !data.is_empty() {
            assert_eq!(data.as_ptr(), input[2..].as_ptr());
        }
    }
    let ac3 = [0x05, 4, b'A', b'C', b'-', b'3'];
    let opus = [0x05, 4, b'O', b'p', b'u', b's', 0x7f, 2, 0x80, 6];
    let raw = pmt_bytes(&[(6, &ac3), (6, &opus), (0x33, VIDEO)]);
    let pmt = PmtSection::decode_exact(raw.clone()).unwrap();
    assert!(pmt.streams[0].is_ac3());
    assert_eq!(pmt.streams[1].opus_channel_config_code(), Some(6));
    assert_eq!(pmt.encode_to_bytes().unwrap(), raw);
}

#[test]
fn constructors_and_writers_enforce_ranges_without_modifying_the_output_prefix() {
    assert!(VvcTemporalRange::try_new(1, 0).is_err());
    assert!(VvcTemporalRange::try_new(0, 7).is_err());
    assert!(VvcVideoProperties::try_new(VvcHdrWcg::NoIndication, 16).is_err());
    let TsDescriptor::VvcVideo(mut d) = TsDescriptor::decode_exact(VIDEO).unwrap() else {
        panic!()
    };
    d.sub_profile_idc = vec![0xabcd; 62];
    let largest = TsDescriptor::VvcVideo(d.clone()).encode_to_bytes().unwrap();
    assert_eq!(largest[1], 254);
    round_trip(&largest);
    d.temporal_range = Some(VvcTemporalRange::try_new(0, 2).unwrap());
    let mut invalid = vec![TsDescriptor::VvcVideo(d.clone())];
    d.sub_profile_idc.clear();
    d.profile_idc = 128;
    invalid.push(TsDescriptor::VvcVideo(d));
    invalid.push(TsDescriptor::Other {
        descriptor_tag: descriptor_tag::VVC_VIDEO,
        data: Bytes::from_static(&VIDEO[2..]),
    });
    invalid.push(TsDescriptor::Other {
        descriptor_tag: descriptor_tag::EXTENSION,
        data: Bytes::from_static(&[extension_descriptor_tag::VVC_TIMING_AND_HRD, 0xfe]),
    });
    invalid.push(TsDescriptor::Other {
        descriptor_tag: 0xf0,
        data: Bytes::from(vec![0; 256]),
    });
    for d in invalid {
        let mut bytes = BytesMut::from(&b"prefix"[..]);
        assert!(d.encode(&mut ByteWriter::new(&mut bytes)).is_err());
        assert_eq!(bytes, &b"prefix"[..]);
    }
}
