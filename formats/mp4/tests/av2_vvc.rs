//! Independent ISO box layouts and an SVT-AV2 v0.1 IVF frame body. The
//! encoder fixture consists of a delimiter, a sequence and one 64x64 CLK.

use bytes::Bytes;
#[cfg(feature = "av2")]
use bytes::BytesMut;
#[cfg(feature = "av2")]
use codec_av2::{
    assembly::Av2TemporalAssembler,
    obu::{Av2ObuStream, Av2ObuType},
    seq::{Av2BitDepth, Av2ChromaFormat, Av2Level, Av2Profile},
};
#[cfg(feature = "av2")]
use mp4_formats::boxes::{
    Av2CodecConfiguration, Av2PixelInformationBox, Av2Sample,
    Av2SampleEntryKind::{self, Au02, Av02},
    Av2SourceEntry, CmafAv2Sequence, ColourType, InBandAv2CodecConfigurationBox,
    OutOfBandAv2CodecConfigurationBox, PixelChannelId,
};
use mp4_formats::{
    box_type::BoxType,
    boxes::{SampleDescriptionBox, SampleEntry, VvcSampleEntryKind},
    errors::Mp4FormatError,
    fourcc::FourCC,
};
use wire_codec::{
    BitHit, BitPos, FieldRole, NodeStatus, SyntaxTree, SyntaxValue, WireDecode, WireEncode,
    WireInspect,
};
#[cfg(feature = "av2")]
use wire_codec::{ByteReader, ByteWriter, WireCodecError, WireDecodeWith, WireInspectWith};

#[test]
fn sample_entry_schema_matches_the_compiled_feature_set() {
    let schema = SampleEntry::SCHEMA;
    assert_eq!(schema.root.descriptor().key, "mp4-formats/sample_entry@1");
    let extra = usize::from(cfg!(feature = "av2"));
    assert_eq!(schema.items.len(), 29 + extra);
    let pixi: Vec<_> = schema
        .items
        .iter()
        .copied()
        .filter(|d| d.name == "pixi")
        .collect();
    assert_eq!(pixi.len(), extra);
    for descriptor in pixi {
        assert_eq!(descriptor.key, "mp4-formats/sample_entry@1.pixi");
        assert_eq!(descriptor.role, FieldRole::Scope);
        #[cfg(feature = "av2")]
        assert_eq!(descriptor, SampleEntry::F.pixi.descriptor());
    }
}

#[cfg(feature = "av2")]
const GRAY: &[u8] = include_bytes!("../../../codec/av2/tests/data/gray.obu");
#[cfg(feature = "av2")]
const PIXI: &[u8] = &[0, 0, 0, 1, 3, 8, 8, 8, 0x40, 0x62, 0x20, 0x82, 0x20];
#[cfg(feature = "av2")]
const NCLX: &[u8] = b"nclx\0\x02\0\x02\0\x02\0";
#[cfg(feature = "av2")]
const LCR: &[u8] = &[5, 0x40, 4, 0, 0, 0x40];
#[cfg(feature = "av2")]
const MSDO: &[u8] = &[8, 0x50, 4, 0x24, 0x40, 0, 2, 0x42, 0x70];

#[cfg(feature = "av2")]
fn av2c() -> Bytes {
    Bytes::from([&[0, 0][..], &GRAY[2..24]].concat())
}

fn description(code: &[u8; 4], children: &[(&[u8; 4], &[u8])]) -> Bytes {
    // FullBox, entry count, one 78-byte VisualSampleEntry, 64x64 at 72 dpi.
    let mut raw = vec![0; 94];
    raw[7] = 1;
    raw[12..16].copy_from_slice(code);
    raw[23] = 1;
    raw[40..52].copy_from_slice(&[0, 64, 0, 64, 0, 72, 0, 0, 0, 72, 0, 0]);
    raw[57] = 1;
    raw[90..94].copy_from_slice(&[0, 24, 255, 255]);
    for (kind, data) in children {
        raw.extend_from_slice(&((8 + data.len()) as u32).to_be_bytes());
        raw.extend_from_slice(*kind);
        raw.extend_from_slice(data);
    }
    let size = (raw.len() - 8) as u32;
    raw[8..12].copy_from_slice(&size.to_be_bytes());
    Bytes::from(raw)
}

fn coverage(tree: &SyntaxTree, len: usize) {
    assert!(!tree.output_budget_exhausted);
    assert!(tree.diagnostics.is_empty(), "{tree}");
    let root = tree.root().unwrap();
    assert_eq!(root.span.start, BitPos::from_byte(0));
    assert_eq!(root.span.end, BitPos::from_byte(len));
    for parent in &tree.nodes {
        assert_eq!(parent.status, NodeStatus::Ok, "{}", parent.name());
        let mut position = parent.span.start;
        for child in tree
            .nodes
            .iter()
            .filter(|n| n.parent == Some(parent.id) && n.span.effective_bits != 0)
        {
            assert_eq!(child.span.start, position, "{}", child.name());
            position = child.span.end;
        }
        if position != parent.span.start {
            assert_eq!(position, parent.span.end, "{}", parent.name());
        }
    }
}

fn field(tree: &SyntaxTree, path: &str, start: usize, bits: usize, value: SyntaxValue) {
    let f = tree
        .find_by_path(path)
        .unwrap_or_else(|| panic!("{path}: {tree}"));
    assert_eq!(f.span.start, BitPos::from_total_bits(0, start), "{path}");
    assert_eq!(
        f.span.end,
        BitPos::from_total_bits(0, start + bits),
        "{path}"
    );
    assert_eq!(f.value, value, "{path}");
    for bit in start..start + bits {
        assert_eq!(
            tree.node_at_bit(BitPos::from_total_bits(0, bit)),
            BitHit::Node(f.id)
        );
    }
}

fn rejected(input: Bytes) -> Mp4FormatError {
    let plain = SampleDescriptionBox::decode_exact(input.clone()).unwrap_err();
    let traced = SampleDescriptionBox::inspect_bytes(input);
    assert_eq!(traced.parsed.unwrap_err().to_string(), plain.to_string());
    assert!(!traced.tree.diagnostics.is_empty());
    plain
}

#[test]
fn registered_vvc_entries_bound_the_opaque_record_even_with_an_extended_size() {
    for (code, expected) in [
        (b"vvc1", VvcSampleEntryKind::Vvc1),
        (b"vvi1", VvcSampleEntryKind::Vvi1),
    ] {
        let record = b"\xfe\xab\xcd\xef\0\0\0\x08hvcC";
        let input = description(
            code,
            &[(b"vvcC", record), (b"pasp", &[0, 0, 0, 2, 0, 0, 0, 1])],
        );
        let report = SampleDescriptionBox::inspect_bytes(input.clone());
        let parsed = report.parsed.unwrap();
        assert_eq!(
            parsed,
            SampleDescriptionBox::decode_exact(input.clone()).unwrap()
        );
        assert_eq!(parsed.encode_to_bytes().unwrap(), input);
        let entry = &parsed.entries[0];
        let SampleEntry::Vvc {
            kind,
            vvcc,
            visual,
            pasp,
            ..
        } = entry
        else {
            panic!()
        };
        assert_eq!(*kind, expected);
        assert_eq!(entry.format(), FourCC::new(*code));
        assert_eq!(entry.data_reference_index(), 1);
        assert_eq!(entry.decoder_record(), Some(vvcc));
        assert_eq!(&vvcc[..], record);
        assert_eq!(vvcc.as_ptr(), input[102..].as_ptr());
        assert_eq!((visual.width, visual.height), (64, 64));
        assert_eq!(pasp.unwrap().h_spacing, 2);
        coverage(&report.tree, input.len());
        let vvcc_field = report
            .tree
            .find_by_path("entries[0].box_payload.child_box[0].box_payload.vvcc")
            .unwrap();
        for source in [
            &media_standards::MP4RA_CODECS_20261227,
            &media_standards::MP4RA_SAMPLE_ENTRY_BOXES_20261227,
        ] {
            assert!(vvcc_field.semantics().refs().any(|r| r.spec == source));
        }
        field(
            &report.tree,
            "entries[0].box_payload.child_box[0].box_payload.vvcc",
            102 * 8,
            record.len() * 8,
            SyntaxValue::BytesRange {
                start: 102,
                len: record.len() as u32,
            },
        );

        let mut large = input.to_vec();
        large[11] += 8;
        large[97] = 1;
        large.splice(102..102, (16 + record.len() as u64).to_be_bytes());
        let report = SampleDescriptionBox::inspect_slice(&large);
        assert_eq!(report.parsed.unwrap(), parsed);
        coverage(&report.tree, large.len());
        field(
            &report.tree,
            "entries[0].box_payload.child_box[0].box_payload.vvcc",
            110 * 8,
            record.len() * 8,
            SyntaxValue::BytesRange {
                start: 110,
                len: record.len() as u32,
            },
        );
        // The registration alone implies no minimum decoder-record size.
        let empty = description(code, &[(b"vvcC", &[])]);
        assert!(
            SampleDescriptionBox::decode_exact(empty).unwrap().entries[0]
                .decoder_record()
                .unwrap()
                .is_empty()
        );
    }
    let unsupported = description(b"vvs1", &[(b"vvcC", &[7])]);
    let opaque = SampleDescriptionBox::decode_exact(unsupported.clone()).unwrap();
    assert!(matches!(&opaque.entries[0], SampleEntry::Unknown { .. }));
    assert_eq!(opaque.encode_to_bytes().unwrap(), unsupported);
    for code in [
        FourCC::VVC1,
        FourCC::VVI1,
        FourCC::VVCC,
        FourCC::AV02,
        FourCC::AU02,
        FourCC::AV2C,
        FourCC::AU2C,
        FourCC::PIXI,
    ] {
        let ty = BoxType::from_fourcc(code);
        assert!(!matches!(ty, BoxType::Unknown(_)));
        assert_eq!(ty.fourcc(), code);
    }
}

#[cfg(not(feature = "av2"))]
#[test]
fn av2_entries_round_trip_as_opaque_descriptions_without_codec_support() {
    for (code, child) in [(b"av02", b"av2C"), (b"au02", b"au2C")] {
        let input = description(code, &[(child, &[0, 0]), (b"pixi", &[1, 2, 3])]);
        let report = SampleDescriptionBox::inspect_bytes(input.clone());
        let parsed = report.parsed.unwrap();
        assert_eq!(
            parsed,
            SampleDescriptionBox::decode_exact(input.clone()).unwrap()
        );
        let [entry @ SampleEntry::Unknown { payload, .. }] = parsed.entries.as_slice() else {
            panic!("AV2 must stay opaque without the av2 feature");
        };
        assert_eq!(entry.format(), FourCC::new(*code));
        assert_eq!(entry.data_reference_index(), 1);
        assert!(entry.decoder_record().is_none());
        assert_eq!(payload, &input[16..]);
        assert_eq!(parsed.encode_to_bytes().unwrap(), input);
        coverage(&report.tree, input.len());
        field(
            &report.tree,
            "entries[0].box_payload.unknown_payload",
            24 * 8,
            (input.len() - 24) * 8,
            SyntaxValue::BytesRange {
                start: 24,
                len: (input.len() - 24) as u32,
            },
        );
    }
}

#[cfg(feature = "av2")]
#[test]
fn av02_inspects_nested_annex_b_and_both_pixel_arrays_at_physical_offsets() {
    let record = av2c();
    let input = description(
        b"av02",
        &[(b"av2C", &record), (b"pixi", PIXI), (b"colr", NCLX)],
    );
    let report = SampleDescriptionBox::inspect_bytes(input.clone());
    let parsed = report.parsed.unwrap();
    assert_eq!(
        parsed,
        SampleDescriptionBox::decode_exact(input.clone()).unwrap()
    );
    assert_eq!(parsed.encode_to_bytes().unwrap(), input);
    coverage(&report.tree, input.len());
    let entry = &parsed.entries[0];
    let SampleEntry::Av2 {
        config,
        pixi: Some(pixi),
        ..
    } = entry
    else {
        panic!()
    };
    assert_eq!(entry.format(), FourCC::AV02);
    assert_eq!(entry.data_reference_index(), 1);
    assert_eq!(entry.decoder_record(), Some(&record));
    assert_eq!(config.kind(), Av02);
    assert_eq!(config.first_obu_offset(), Some(2));
    assert_eq!(config.as_bytes().as_ptr(), input[102..].as_ptr());
    assert!(config.in_band().is_none());
    assert_eq!(config.obus().len(), 1);
    assert_eq!(config.obus()[0].payload().as_ptr(), input[106..].as_ptr());
    let seq = config.obus()[0].sequence_header().unwrap();
    assert_eq!(seq.max_frame_width(), 64);
    assert_eq!(pixi.bits_per_channel(), 8);
    assert_eq!(pixi.channels()[1].channel_idc, PixelChannelId::SecondColour);
    assert_eq!(pixi.channels()[1].subsampling.unwrap().subsampling_type, 2);
    let depth = report
        .tree
        .find_by_path("entries[0].box_payload.child_box[1].box_payload.pixi.bits_per_channel[1]")
        .unwrap();
    assert_eq!(depth.role(), wire_codec::FieldRole::Stored);
    assert!(
        depth
            .semantics()
            .refs()
            .any(|r| r.spec == &media_standards::MPEG_W25891 && r.clause == Some("12.1.10.2"))
    );
    let root = "entries[0].box_payload.child_box[0].box_payload.av2C";
    for (suffix, start, bits, value) in [
        ("header.version", 0, 4, 0),
        ("header.unused", 4, 4, 0),
        ("config_obus_count_minus1", 8, 8, 0),
        ("config_obu[0].num_bytes_in_obu", 16, 8, 21),
        (
            "config_obu[0].open_bitstream_unit.obu_header.bits.obu_type",
            25,
            5,
            1,
        ),
        (
            "config_obu[0].open_bitstream_unit.sequence_header_obu.max_frame_width_minus_1",
            66,
            6,
            63,
        ),
    ] {
        field(
            &report.tree,
            &format!("{root}.{suffix}"),
            102 * 8 + start,
            bits,
            SyntaxValue::UInt(value),
        );
    }
    let pixi_root = "entries[0].box_payload.child_box[1].box_payload.pixi";
    field(
        &report.tree,
        &format!("{pixi_root}.px_flags.extended_channels"),
        134 * 8 + 31,
        1,
        SyntaxValue::Bool(true),
    );
    for (suffix, start, bits, value) in [
        ("num_channels", 32, 8, 3),
        ("bits_per_channel[2]", 56, 8, 8),
        ("channel[1].descriptor.channel_idc", 72, 3, 3),
        ("channel[1].descriptor.component_format", 76, 2, 0),
        ("channel[2].subsampling.subsampling_type", 96, 4, 2),
    ] {
        field(
            &report.tree,
            &format!("{pixi_root}.{suffix}"),
            134 * 8 + start,
            bits,
            SyntaxValue::UInt(value),
        );
    }
    let reordered = description(
        b"av02",
        &[(b"colr", NCLX), (b"pixi", PIXI), (b"av2C", &record)],
    );
    assert_eq!(
        SampleDescriptionBox::decode_exact(reordered).unwrap(),
        parsed
    );
    let mut other = *seq;
    other.seq_header_id += 1;
    assert_eq!(CmafAv2Sequence::from(seq), CmafAv2Sequence::from(&other));
    other.seq_initial_display_delay_minus_1 = Some(3);
    assert_ne!(CmafAv2Sequence::from(seq), CmafAv2Sequence::from(&other));
}

#[cfg(feature = "av2")]
#[test]
fn au02_packed_limits_preserve_ignored_input_bits_but_clear_them_on_write() {
    // Version 0, unused 1, Main 4:4:4 IP1, level 5.1, High.
    let bytes = Bytes::from_static(&[9, 15]);
    let report = Av2CodecConfiguration::inspect_bytes_with(bytes.clone(), Au02);
    let config = report.parsed.unwrap();
    coverage(&report.tree, 2);
    assert_eq!(config.as_bytes(), &bytes);
    assert_eq!(config.encode_to_vec().unwrap(), [1, 15]);
    assert_eq!(
        config.in_band(),
        Some(&InBandAv2CodecConfigurationBox {
            max_profile_idc: Av2Profile::Main444Ip1,
            max_level_idx: Av2Level::Level51,
            max_tier: true,
        })
    );
    assert!(config.obus().is_empty());
    assert_eq!(config.first_obu_offset(), None);
    let profile = report
        .tree
        .find_by_path("au2C.fields.max_profile_idc")
        .unwrap();
    assert_eq!(profile.role(), wire_codec::FieldRole::Stored);
    assert!(
        profile.semantics().refs().any(
            |r| r.spec == &media_standards::AV2_ISOBMFF_20261221 && r.clause == Some("3.2.2.3")
        )
    );
    for (name, start, bits, value) in [
        ("version", 0, 4, SyntaxValue::UInt(0)),
        ("unused", 4, 1, SyntaxValue::Bool(true)),
        ("max_profile_idc", 5, 5, SyntaxValue::UInt(4)),
        ("max_level_idx", 10, 5, SyntaxValue::UInt(7)),
        ("max_tier", 15, 1, SyntaxValue::Bool(true)),
    ] {
        field(
            &report.tree,
            &format!("au2C.fields.{name}"),
            start,
            bits,
            value,
        );
    }
    let input = description(b"au02", &[(b"au2C", &[1, 15])]);
    let parsed = SampleDescriptionBox::decode_exact(input.clone()).unwrap();
    assert_eq!(parsed.entries[0].format(), FourCC::AU02);
    assert!(matches!(
        parsed.entries[0],
        SampleEntry::Av2 { pixi: None, .. }
    ));
    assert_eq!(parsed.encode_to_bytes().unwrap(), input);
    let mut out = av2c().to_vec();
    out[0] = 15;
    let config = Av2CodecConfiguration::decode_with_exact(&out[..], Av02).unwrap();
    assert_eq!(config.encode_to_bytes().unwrap(), av2c());
    assert_eq!(&config.as_bytes()[..], &out);
}

#[test]
fn paired_direct_children_are_mandatory_and_cannot_borrow_a_sibling() {
    #[cfg(feature = "av2")]
    let record = av2c();
    for (entry, config, data, wrong) in [
        #[cfg(feature = "av2")]
        (b"av02", b"av2C", &record[..], b"au2C"),
        #[cfg(feature = "av2")]
        (b"au02", b"au2C", &[0, 0][..], b"av2C"),
        (b"vvc1", b"vvcC", &[0xfe][..], b"av2C"),
        (b"vvi1", b"vvcC", &[0xef][..], b"au2C"),
    ] {
        let expected = FourCC::new(*config);
        assert!(matches!(
            rejected(description(entry, &[(b"free", config)])),
            Mp4FormatError::MissingRequiredBox { child, .. } if child == expected
        ));
        assert!(matches!(
            rejected(description(entry, &[(wrong, data)])),
            Mp4FormatError::UnexpectedBoxType { expected: e, actual }
                if e == expected && actual == FourCC::new(*wrong)
        ));
        let duplicate = description(entry, &[(config, data), (config, data)]);
        assert!(matches!(
            rejected(duplicate.clone()),
            Mp4FormatError::InvalidField {
                field: "box_type",
                ..
            }
        ));
        let report = SampleDescriptionBox::inspect_bytes(duplicate);
        let bad = report
            .tree
            .find_by_path("entries[0].box_payload.child_box[1].box_header.box_type")
            .unwrap();
        assert_eq!(bad.status, NodeStatus::Invalid);
        assert_eq!(bad.span.byte_range(), 106 + data.len()..110 + data.len());
        let mut too_big = description(entry, &[(config, data)]).to_vec();
        too_big[97] += 1;
        assert!(
            matches!(rejected(too_big.into()), Mp4FormatError::BoxTruncated { box_type, .. } if box_type == expected)
        );
    }
}

#[cfg(feature = "av2")]
#[test]
fn av2_configuration_stays_within_its_box() {
    let record = av2c();
    // The OBU cannot continue into the following pixi header.
    let short = description(b"av02", &[(b"av2C", &record[..23]), (b"pixi", PIXI)]);
    assert!(matches!(
        rejected(short),
        Mp4FormatError::Av2Obu {
            box_type: FourCC::AV2C,
            index: 0,
            offset: 2,
            ..
        }
    ));
    for (kind, data) in [(Av02, &record[..]), (Au02, &[0, 0][..])] {
        let mut bad = data.to_vec();
        bad[0] |= 0x10;
        let report = Av2CodecConfiguration::inspect_slice_with(&bad, kind);
        assert!(matches!(
            report.parsed,
            Err(Mp4FormatError::UnsupportedVersion { version: 1, .. })
        ));
        let version = report
            .tree
            .nodes
            .iter()
            .find(|n| n.name() == "version")
            .unwrap();
        assert_eq!(version.status, NodeStatus::Invalid);
        assert_eq!(version.span.wire_bits(), 4);
        let mut trailing = data.to_vec();
        trailing.push(0);
        assert!(matches!(
            Av2CodecConfiguration::decode_with_exact(&trailing[..], kind),
            Err(Mp4FormatError::Wire(WireCodecError::TrailingBytes(1)))
        ));
        for end in 0..data.len() {
            let input = &data[..end];
            let mut reader = ByteReader::new(input);
            let plain = Av2CodecConfiguration::decode_with(&mut reader, kind).unwrap_err();
            let (report, suffix) =
                Av2CodecConfiguration::inspect_prefix_with(Bytes::copy_from_slice(input), kind);
            assert_eq!(
                report.parsed.unwrap_err().to_string(),
                plain.to_string(),
                "{end}"
            );
            assert_eq!(suffix.len(), reader.remaining());
            assert!(!report.tree.diagnostics.is_empty());
        }
    }
}

#[cfg(feature = "av2")]
#[test]
fn av2c_count_is_minus_one_and_metadata_eligibility_depends_on_layer_and_suffix() {
    let mut max = vec![0, 255];
    max.extend_from_slice(&LCR.repeat(256));
    let parsed = OutOfBandAv2CodecConfigurationBox::decode_exact(&max[..]).unwrap();
    assert_eq!(parsed.obus().len(), 256);
    assert_eq!(parsed.encode_to_vec().unwrap(), max);
    let mut too_many = parsed.obus().to_vec();
    too_many.push(too_many[0].clone());
    assert!(OutOfBandAv2CodecConfigurationBox::try_new(too_many).is_err());
    assert!(OutOfBandAv2CodecConfigurationBox::try_new(Vec::new()).is_err());
    // Both forms cancel metadata type 1 and have an explicit global header.
    let short = &[5, 0xa0, 0x1f, 0x08, 0x01, 0x80][..];
    let group = &[7, 0xa4, 0x1f, 0x00, 0x00, 0x01, 0x01, 0x80][..];
    let good = [&[0, 3][..], short, group, LCR, &GRAY[2..24]].concat();
    let config = Av2CodecConfiguration::decode_with_exact(&good[..], Av02).unwrap();
    assert_eq!(config.obus().len(), 4);
    assert_eq!(config.encode_to_vec().unwrap(), good);
    let report = Av2CodecConfiguration::inspect_slice_with(&good, Av02);
    assert_eq!(report.parsed.unwrap(), config);
    coverage(&report.tree, good.len());
    for (index, path, bit) in [
        (0, "flags.muh_cancel_flag", 5 * 8 + 4),
        (1, "metadata_unit[0].descriptor.muh_cancel_flag", 14 * 8 + 7),
    ] {
        let metadata = config.obus()[index].metadata().unwrap();
        assert!(!metadata.metadata_is_suffix);
        assert_eq!(metadata.units.len(), 1);
        assert_eq!(
            metadata.units[0].metadata_type,
            codec_av2::metadata::Av2MetadataType::HdrCll
        );
        assert_eq!(metadata.units[0].payload, None);
        field(
            &report.tree,
            &format!("av2C.config_obu[{index}].open_bitstream_unit.metadata.{path}"),
            bit,
            1,
            SyntaxValue::Bool(true),
        );
    }
    for body in [
        &[0][..],
        &[0x80],
        &[0xff; 8],
        &[0x81, 0x80, 0x80, 0x80, 0x10],
        &[1, 8],
        &[1, 0x64],
        &[2, 0x60, 0x80],
        &GRAY[24..],
    ] {
        let data = [&[0, 0][..], body].concat();
        let err = Av2CodecConfiguration::decode_with_exact(&data[..], Av02).unwrap_err();
        let report = Av2CodecConfiguration::inspect_slice_with(&data, Av02);
        assert_eq!(report.parsed.unwrap_err().to_string(), err.to_string());
        assert!(!report.tree.diagnostics.is_empty());
    }
    // These records must reach the MP4 eligibility rule. A codec syntax
    // error would hide a regression in the layer or prefix/suffix checks.
    for body in [
        &[4, 0x20, 0x08, 0x01, 0x80][..],
        &[5, 0xa0, 0x1f, 0x88, 0x01, 0x80],
        &[7, 0xa4, 0x1f, 0x80, 0x00, 0x01, 0x01, 0x80],
    ] {
        let data = [&[0, 0][..], body].concat();
        let err = Av2CodecConfiguration::decode_with_exact(&data[..], Av02).unwrap_err();
        assert!(matches!(
            err,
            Mp4FormatError::InvalidField {
                box_type: FourCC::AV2C,
                field: "config_obu",
                ..
            }
        ));
        let report = Av2CodecConfiguration::inspect_slice_with(&data, Av02);
        assert_eq!(report.parsed.unwrap_err().to_string(), err.to_string());
        assert!(!report.tree.diagnostics.is_empty());
    }
    for (a, b) in [(LCR, short), (&GRAY[2..24], LCR), (MSDO, MSDO)] {
        let bad_order = [&[0, 1][..], a, b].concat();
        assert!(matches!(
            Av2CodecConfiguration::decode_with_exact(&bad_order[..], Av02),
            Err(Mp4FormatError::InvalidField {
                field: "config_obu",
                ..
            })
        ));
    }
}

#[cfg(feature = "av2")]
fn config(kind: Av2SampleEntryKind) -> Av2CodecConfiguration {
    let payload = match kind {
        Av02 => av2c(),
        Au02 => Bytes::from_static(&[0, 0]),
    };
    Av2CodecConfiguration::decode_with_exact(payload, kind).unwrap()
}

#[cfg(feature = "av2")]
#[test]
fn av2_nested_budget_matches_construction_and_both_wire_paths_at_the_offending_obu() {
    use codec_av2::{
        errors::Av2CodecError,
        obu::{Av2Obu, Av2ObuHeader, GLOBAL_XLAYER_ID},
    };

    // One group of 16,383 cancellations, then two one-unit OBUs.
    let mut data = vec![0, 0xfe, 0x7f];
    data.extend_from_slice(&[1, 1].repeat(16_383));
    data.push(0x80);
    let group = Av2Obu::try_new(
        Av2ObuHeader::try_new(Av2ObuType::MetadataGroup, 0, Some((0, GLOBAL_XLAYER_ID))).unwrap(),
        data.into(),
    )
    .unwrap();
    let short = Av2Obu::decode_exact(&[5, 0xa0, 31, 8, 1, 0x80][..]).unwrap();
    let records = vec![group, short.clone(), short];
    let raw: Vec<u8> = records
        .iter()
        .flat_map(|o| o.encode_to_vec().unwrap())
        .collect();
    let offset = raw.len() - records[2].encoded_len();
    let check = |e: Mp4FormatError, parent, at| {
        assert!(matches!(e, Mp4FormatError::Av2Obu {
            box_type, index: 2, offset,
            source: Av2CodecError::MetadataLimit { .. },
        } if box_type == parent && offset == at));
    };
    // Exactly the aggregate limit is permitted.
    assert!(OutOfBandAv2CodecConfigurationBox::try_new(records[..2].to_vec()).is_ok());
    check(
        OutOfBandAv2CodecConfigurationBox::try_new(records.clone()).unwrap_err(),
        FourCC::AV2C,
        offset + 2,
    );
    let desc = Bytes::from([&[0, 2][..], &raw, &GRAY[2..24]].concat());
    let mut reader = ByteReader::new(desc.clone());
    check(
        OutOfBandAv2CodecConfigurationBox::decode(&mut reader).unwrap_err(),
        FourCC::AV2C,
        offset + 2,
    );
    let (report, suffix) = OutOfBandAv2CodecConfigurationBox::inspect_prefix(desc);
    check(report.parsed.unwrap_err(), FourCC::AV2C, offset + 2);
    assert_eq!(reader.remaining(), suffix.len());
    assert_eq!(suffix.as_ref(), &GRAY[2..24]);

    let in_band = config(Au02);
    check(
        Av2Sample::try_new(records, &in_band).unwrap_err(),
        FourCC::AU02,
        offset,
    );
    let sample = Bytes::from([raw.as_slice(), &GRAY[2..]].concat());
    let mut reader = ByteReader::new(sample.clone());
    check(
        Av2Sample::decode_with(&mut reader, &in_band).unwrap_err(),
        FourCC::AU02,
        offset,
    );
    let (report, suffix) = Av2Sample::inspect_prefix_with(sample, &in_band);
    check(report.parsed.unwrap_err(), FourCC::AU02, offset);
    assert_eq!(reader.remaining(), suffix.len());
    assert_eq!(suffix.as_ref(), &GRAY[2..]);
}

#[cfg(feature = "av2")]
#[test]
fn external_assembly_uses_physical_configuration_and_sample_domains() {
    for (kind, data, seq_start) in [(Av02, &GRAY[24..], 104), (Au02, &GRAY[2..], 900)] {
        let config = config(kind);
        let mut assembler = Av2TemporalAssembler::default();
        if let Some(offset) = config.first_obu_offset() {
            assembler
                .install_external_parameters(102 + offset, config.obus())
                .unwrap();
        }
        let sample = Av2Sample::decode_with_exact(data, &config).unwrap();
        let unit = assembler
            .assemble_external_unit(900, sample.into_obus())
            .unwrap();
        assert!(!unit.has_explicit_delimiter());
        assert!(unit.is_closed_random_access());
        assert_eq!(unit.encoded_len(), data.len());
        assert_eq!(unit.config().unwrap().sequence_offset(), seq_start);
        assert_eq!(unit.obus()[0].range().start, 900);
        assert_eq!(unit.obus().last().unwrap().range().end, 900 + data.len());
    }
}

#[cfg(feature = "av2")]
#[test]
fn sample_boundaries_are_implicit_and_sample_copies_use_obu_identity() {
    for (kind, input) in [(Av02, &GRAY[24..]), (Av02, &GRAY[2..]), (Au02, &GRAY[2..])] {
        let config = config(kind);
        let parsed = Av2Sample::decode_with_exact(input, &config).unwrap();
        let report = Av2Sample::inspect_slice_with(input, &config);
        assert_eq!(report.parsed.unwrap(), parsed);
        assert_eq!(
            parsed.obus().last().unwrap().header().obu_type,
            Av2ObuType::ClosedLoopKey
        );
        assert_eq!(parsed.encode_to_vec().unwrap(), input);
        coverage(&report.tree, input.len());
        let n = parsed.obus().len() - 1;
        field(
            &report.tree,
            &format!("obu[{n}].open_bitstream_unit.frame_header_prefix.is_first_tile_group"),
            (input.len() - 11) * 8,
            1,
            SyntaxValue::Bool(true),
        );
        assert_eq!(
            Av2Sample::try_new(parsed.obus().to_vec(), &config).unwrap(),
            parsed
        );
        for end in 0..input.len() {
            let cut = &input[..end];
            let mut reader = ByteReader::new(cut);
            let err = Av2Sample::decode_with(&mut reader, &config).unwrap_err();
            let (report, suffix) =
                Av2Sample::inspect_prefix_with(Bytes::copy_from_slice(cut), &config);
            assert_eq!(report.parsed.unwrap_err().to_string(), err.to_string());
            assert_eq!(reader.remaining(), suffix.len());
            assert!(!report.tree.diagnostics.is_empty());
        }
    }
    let out = config(Av02);
    let nonminimal = [&[0x95, 0][..], &GRAY[3..]].concat();
    let sample = Av2Sample::decode_with_exact(&nonminimal[..], &out).unwrap();
    assert_eq!(sample.encode_to_vec().unwrap(), nonminimal);
    let frame = &GRAY[24..];
    let local_suffix = [frame, &[4, 0x20, 0x88, 1, 0x80]].concat();
    assert!(Av2Sample::decode_with_exact(&local_suffix[..], &out).is_ok());
    let global_suffix = [&[5, 0xa0, 0x1f, 0x88, 1, 0x80][..], &GRAY[2..]].concat();
    let in_band = config(Au02);
    let err = Av2Sample::decode_with_exact(&global_suffix[..], &in_band).unwrap_err();
    assert!(matches!(
        err,
        Mp4FormatError::InvalidField {
            box_type: FourCC::AU02,
            field: "obu",
            ..
        }
    ));
    let report = Av2Sample::inspect_slice_with(&global_suffix, &in_band);
    assert_eq!(report.parsed.unwrap_err().to_string(), err.to_string());
    assert!(!report.tree.diagnostics.is_empty());
    for invalid in [
        GRAY.to_vec(),
        [LCR, frame].concat(),
        [&[1, 0x64][..], frame].concat(),
        [&[2, 0x60, 0x80][..], frame].concat(),
        [frame, &GRAY[2..24]].concat(),
        // The syntax is unchanged, but a padding byte is part of the OBU.
        [&[22][..], &GRAY[3..24], &[0], frame].concat(),
    ] {
        assert!(Av2Sample::decode_with_exact(&invalid[..], &out).is_err());
    }
    let truncated = [frame, &[2, 0x10]].concat();
    assert!(matches!(
        Av2Sample::decode_with_exact(&truncated[..], &out),
        Err(Mp4FormatError::Av2Obu {
            box_type: FourCC::AV02,
            index: 1,
            offset: 13,
            ..
        })
    ));
}

#[cfg(feature = "av2")]
#[test]
fn au2c_checks_profile_features_level_and_tier_independently() {
    let data = [MSDO, &GRAY[2..]].concat();
    // MSDO declares 4:4:4 IP1, level 4.0, High. 4:2:2 is incomparable.
    for (limits, ok) in [
        ([1, 9], true),
        ([0, 201], false),
        ([1, 7], false),
        ([1, 8], false),
        ([7, 255], true),
    ] {
        let config = Av2CodecConfiguration::decode_with_exact(&limits[..], Au02).unwrap();
        let result = Av2Sample::decode_with_exact(&data[..], &config);
        assert_eq!(result.is_ok(), ok, "{limits:?}: {result:?}");
    }
}

#[cfg(feature = "av2")]
#[test]
fn av2_monochrome_plane_is_full_resolution_even_without_a_colour_label() {
    // av2C with the 64×64 10-bit monochrome AVM sequence from codec-av2's
    // decoded-frame hash test. There are no chroma planes to subsample.
    let record = [
        0, 0, 0x12, 4, 0x80, 5, 0x10, 0x55, 0x7f, 0xfc, 0x18, 0x7d, 0xdc, 0xd4, 0x13, 0x57, 0xe3,
        0x77, 0xf1, 0x59, 0x51,
    ];
    let entry = |channel, depth, grid| {
        let pixels = [0, 0, 0, 1, 1, depth, channel, grid];
        description(b"av02", &[(b"av2C", &record), (b"pixi", &pixels)])
    };
    for channel in [0x22, 0xa2, 0xc2] {
        // unspecified, alpha, depth
        let full = entry(channel, 10, 5);
        let parsed = SampleDescriptionBox::decode_exact(full.clone()).unwrap();
        assert_eq!(parsed.encode_to_bytes().unwrap(), full);
        for grid in [0x10, 0x20, 0x30, 0x40] {
            assert!(matches!(
                rejected(entry(channel, 10, grid)),
                Mp4FormatError::InvalidField {
                    box_type: FourCC::PIXI,
                    field: "subsampling_type",
                    ..
                }
            ));
        }
        assert!(matches!(
            rejected(entry(channel, 8, 0)),
            Mp4FormatError::InvalidField {
                box_type: FourCC::PIXI,
                field: "bits_per_channel",
                ..
            }
        ));
    }
}

#[cfg(feature = "av2")]
#[test]
fn av2_first_colour_uses_the_full_resolution_grid_in_yuv420() {
    let config = config(Av02);
    let seq = config.obus()[0].sequence_header().unwrap();
    assert_eq!(seq.chroma_format_idc, Av2ChromaFormat::Yuv420);
    assert_eq!(seq.bit_depth_idc, Av2BitDepth::Eight);
    let entry = |pixi: &[u8]| {
        description(
            b"av02",
            &[
                (b"av2C", config.as_bytes()),
                (b"pixi", pixi),
                (b"colr", NCLX),
            ],
        )
    };
    // Explicit Y, Cb and Cr descriptors. The identity follows channel_idc
    // even when the two chroma descriptors precede Y.
    for y_last in [false, true] {
        let pixels = |y_grid| {
            let mut raw = [0, 0, 0, 1, 3, 8, 8, 8, 0x42, y_grid, 0x62, 0x20, 0x82, 0x20];
            if y_last {
                raw[8..].rotate_left(2);
            }
            raw
        };
        let full = pixels(0x00);
        Av2PixelInformationBox::decode_exact(&full[..])
            .unwrap()
            .validate_sequence(seq)
            .unwrap();
        let input = entry(&full);
        let mut stsd = SampleDescriptionBox::decode_exact(input.clone()).unwrap();
        assert_eq!(stsd.encode_to_bytes().unwrap(), input);
        for grid in [0x30, 0x20] {
            // 4:1:1 and 4:2:0
            let raw = pixels(grid);
            let bad = Av2PixelInformationBox::decode_exact(&raw[..]).unwrap();
            let err = bad.validate_sequence(seq).unwrap_err();
            assert!(matches!(
                err,
                Mp4FormatError::InvalidField {
                    box_type: FourCC::PIXI,
                    field: "subsampling_type",
                    ..
                }
            ));
            assert_eq!(rejected(entry(&raw)).to_string(), err.to_string());
            let SampleEntry::Av2 { pixi, .. } = &mut stsd.entries[0] else {
                panic!()
            };
            *pixi = Some(bad);
            let mut buf = BytesMut::from(&b"prefix"[..]);
            let write_err = stsd.encode(&mut ByteWriter::new(&mut buf)).unwrap_err();
            assert_eq!(write_err.to_string(), err.to_string());
            assert_eq!(&buf[..], b"prefix");
        }
    }
}

#[cfg(feature = "av2")]
#[test]
fn av2_chroma_positions_follow_the_coordinates_of_each_pixel_grid() {
    use codec_av2::content::Av2ChromaPosition;
    use mp4_formats::boxes::PixelSubsampling;

    let read = |a, b| {
        let raw = [0, 0, 0, 1, 3, 8, 8, 8, 0x40, 0x62, a, 0x82, b];
        let pixi = Av2PixelInformationBox::decode_exact(&raw[..]).unwrap();
        assert_eq!(pixi.encode_to_vec().unwrap(), raw);
        pixi.av2_chroma_position()
    };
    // MPEG w25891 Table XX2: six positions in 4:2:0, two horizontally
    // distinct positions in 4:2:2, one coincident grid in 4:4:4.
    for i in 0..=5 {
        let position = Av2ChromaPosition::try_from(i).unwrap();
        let mapped = PixelSubsampling::for_av2_chroma(Av2ChromaFormat::Yuv420, position).unwrap();
        assert_eq!(
            (mapped.subsampling_type, mapped.subsampling_location),
            (2, i)
        );
        assert_eq!(read(0x20 + i, 0x20 + i).unwrap(), Some(position));
        let horizontal = Av2ChromaPosition::try_from(i % 2).unwrap();
        assert_eq!(read(0x10 + i, 0x10 + i % 2).unwrap(), Some(horizontal));
        assert_eq!(read(0, i).unwrap(), None);
        assert_eq!(
            PixelSubsampling::for_av2_chroma(Av2ChromaFormat::Yuv422, position).is_ok(),
            i < 2
        );
        assert!(PixelSubsampling::for_av2_chroma(Av2ChromaFormat::Yuv444, position).is_err());
    }
    assert!(read(0x20, 0x21).is_err());
    assert!(read(0x27, 0x27).is_err());
    assert!(read(0x11, 0x14).is_err());
}

#[cfg(feature = "av2")]
#[test]
fn extended_pixi_flags_labels_matching_and_atomic_write() {
    let labelled = [0, 0, 0, 1, 1, 10, 0x23, 0x12, b'Y', 0];
    let report = Av2PixelInformationBox::inspect_slice(&labelled);
    let parsed = report.parsed.unwrap();
    assert_eq!(parsed.channels()[0].channel_label.as_deref(), Some("Y"));
    assert_eq!(
        parsed.channels()[0]
            .subsampling
            .unwrap()
            .subsampling_location,
        2
    );
    assert_eq!(parsed.encode_to_vec().unwrap(), labelled);
    let channels = parsed.channels().to_vec();
    assert_eq!(
        Av2PixelInformationBox::try_new(Av2BitDepth::Ten, channels.clone()).unwrap(),
        parsed
    );
    let mut bad = channels.clone();
    bad[0].subsampling.as_mut().unwrap().subsampling_location = 16;
    assert!(Av2PixelInformationBox::try_new(Av2BitDepth::Ten, bad).is_err());
    let mut bad = channels;
    bad[0].channel_label = Some("embedded\0NUL".into());
    assert!(Av2PixelInformationBox::try_new(Av2BitDepth::Ten, bad).is_err());
    let mut disabled = labelled;
    disabled[3] = 2;
    let bad = Av2PixelInformationBox::inspect_slice(&disabled);
    let flag = bad.tree.find_by_path("px_flags.extended_channels").unwrap();
    assert_eq!(flag.status, NodeStatus::Invalid);
    assert_eq!(flag.span.start, BitPos::new(3, 7));
    coverage(&report.tree, labelled.len());
    for end in 0..labelled.len() {
        assert!(Av2PixelInformationBox::decode_exact(&labelled[..end]).is_err());
    }
    for invalid in [
        &[0, 0, 0, 0, 1, 8][..],
        &[0, 0, 0, 1, 0],
        &[0, 0, 0, 1, 1, 0, 0x20],
        &[0, 0, 0, 1, 2, 8, 10, 0x40, 0x60],
        &[0, 0, 0, 1, 1, 8, 0x24],
        &[0, 0, 0, 1, 2, 8, 8, 0xa0, 0xa0],
        &[0, 0, 0, 1, 1, 8, 0x21, 255, 0],
    ] {
        let plain = Av2PixelInformationBox::decode_exact(invalid).unwrap_err();
        let traced = Av2PixelInformationBox::inspect_slice(invalid);
        assert_eq!(traced.parsed.unwrap_err().to_string(), plain.to_string());
        assert!(!traced.tree.diagnostics.is_empty());
    }
    let record = av2c();
    assert!(matches!(
        rejected(description(b"av02", &[(b"av2C", &record)])),
        Mp4FormatError::MissingRequiredBox {
            child: FourCC::PIXI,
            ..
        }
    ));
    let valid = description(
        b"av02",
        &[(b"av2C", &record), (b"pixi", PIXI), (b"colr", NCLX)],
    );
    for invalid in [
        description(b"av02", &[(b"av2C", &record), (b"pixi", PIXI)]),
        description(b"av02", &[(b"av2C", &record), (b"pixi", &labelled)]),
        description(
            b"au02",
            &[(b"au2C", &[0, 0]), (b"pixi", PIXI), (b"pixi", PIXI)],
        ),
        description(
            b"au02",
            &[(b"colr", NCLX), (b"au2C", &[0, 0]), (b"colr", NCLX)],
        ),
    ] {
        rejected(invalid);
    }
    let mut stsd = SampleDescriptionBox::decode_exact(valid).unwrap();
    let mut invalid = stsd.entries[0].clone();
    let SampleEntry::Av2 { pixi, .. } = &mut invalid else {
        panic!()
    };
    *pixi = None;
    stsd.entries.push(invalid);
    let mut buf = BytesMut::from(&b"prefix"[..]);
    assert!(stsd.encode(&mut ByteWriter::new(&mut buf)).is_err());
    assert_eq!(&buf[..], b"prefix");
}

#[cfg(feature = "av2")]
#[test]
fn preserved_av2_entries_use_bounded_wire_syntax_and_keep_extended_headers() {
    let source = description(b"au02", &[(b"colr", NCLX), (b"au2C", &[1, 15])]);
    let mut large = vec![0, 0, 0, 1, b'a', b'u', b'0', b'2'];
    large.extend_from_slice(&(source.len() as u64).to_be_bytes());
    large.extend_from_slice(&source[16..]);
    for (raw, header) in [(source.slice(8..), 8), (Bytes::from(large), 16)] {
        let report = Av2SourceEntry::inspect_bytes(raw.clone());
        let parsed = report.parsed.unwrap();
        assert_eq!(parsed, Av2SourceEntry::decode_exact(raw.clone()).unwrap());
        coverage(&report.tree, raw.len());
        field(
            &report.tree,
            "entry.visual.width",
            (header + 24) * 8,
            16,
            SyntaxValue::UInt(64),
        );
        field(
            &report.tree,
            "entry.child_box[1].box_payload.au2C.fields.unused",
            (raw.len() - 2) * 8 + 4,
            1,
            SyntaxValue::Bool(false),
        );
        let mut nonzero = raw.to_vec();
        nonzero[raw.len() - 2] = 9;
        let bad = Av2SourceEntry::inspect_bytes(nonzero.into());
        assert!(matches!(
            bad.parsed,
            Err(Mp4FormatError::InvalidField {
                field: "unused",
                ..
            })
        ));
        let unused = bad
            .tree
            .find_by_path("entry.child_box[1].box_payload.au2C.fields.unused")
            .unwrap();
        assert_eq!(unused.status, NodeStatus::Invalid);
        assert_eq!(unused.span.start, BitPos::new((raw.len() - 2) as u32, 4));
        assert_eq!(parsed.encode_to_bytes().unwrap(), raw);
        let original = SampleEntry::PreservedAv2(std::sync::Arc::new(parsed));
        assert_eq!(original.format(), FourCC::AU02);
        assert_eq!(original.data_reference_index(), 1);
        assert_eq!(&original.decoder_record().unwrap()[..], &[1, 15]);
        let table = SampleDescriptionBox {
            full_header: Default::default(),
            entries: vec![original],
        };
        assert_eq!(&table.encode_to_bytes().unwrap()[8..], raw);
        for len in 0..raw.len() {
            let truncated = raw.slice(..len);
            let plain = Av2SourceEntry::decode_exact(truncated.clone()).unwrap_err();
            let traced = Av2SourceEntry::inspect_bytes(truncated);
            assert_eq!(traced.parsed.unwrap_err().to_string(), plain.to_string());
            assert!(!traced.tree.diagnostics.is_empty());
        }
    }
    for child in [b"sinf", b"zzzz", b"au2C"] {
        let unhandled = description(b"au02", &[(b"au2C", &[1, 15]), (child, &[])]);
        let input = unhandled.slice(8..);
        let err = Av2SourceEntry::decode_exact(input.clone()).unwrap_err();
        let report = Av2SourceEntry::inspect_bytes(input);
        assert_eq!(report.parsed.unwrap_err().to_string(), err.to_string());
        assert!(!report.tree.diagnostics.is_empty());
    }
}

#[cfg(feature = "av2")]
#[test]
fn av2_preserves_icc_alongside_the_direct_nclx_description() {
    let icc = b"prof\x19\x80";
    let input = description(
        b"au02",
        &[
            (b"colr", icc),
            (b"pixi", PIXI),
            (b"au2C", &[0, 0]),
            (b"colr", NCLX),
        ],
    );
    let report = SampleDescriptionBox::inspect_bytes(input.clone());
    let parsed = report.parsed.unwrap();
    coverage(&report.tree, input.len());
    let SampleEntry::Av2 {
        visual_ext,
        additional_colr,
        ..
    } = &parsed.entries[0]
    else {
        panic!()
    };
    assert!(matches!(
        visual_ext.colr.as_ref().unwrap().colour_type,
        ColourType::Nclx { .. }
    ));
    assert_eq!(additional_colr.len(), 1);
    assert_eq!(additional_colr[0].encode_to_vec().unwrap(), icc);
    let canonical = description(
        b"au02",
        &[
            (b"au2C", &[0, 0]),
            (b"pixi", PIXI),
            (b"colr", NCLX),
            (b"colr", icc),
        ],
    );
    assert_eq!(parsed.encode_to_bytes().unwrap(), canonical);
    assert_eq!(
        SampleDescriptionBox::decode_exact(canonical).unwrap(),
        parsed
    );
}

#[cfg(feature = "av2")]
#[test]
fn av2_inspection_budget_does_not_change_acceptance_or_hide_a_late_error() {
    let config = config(Au02);
    // Repeated headers exhaust the tree budget before the last frame. The
    // grammar must still consume that frame and inspect the very next OBU.
    let mut sample = GRAY[2..24].repeat(2048);
    sample.extend_from_slice(&GRAY[24..]);
    let report = Av2Sample::inspect_slice_with(&sample, &config);
    assert!(report.tree.output_budget_exhausted);
    assert_eq!(
        report.parsed.unwrap(),
        Av2Sample::decode_with_exact(&sample[..], &config).unwrap()
    );
    drop(report.tree);
    sample.extend_from_slice(&[0x80]);
    let plain = Av2Sample::decode_with_exact(&sample[..], &config).unwrap_err();
    let report = Av2Sample::inspect_slice_with(&sample, &config);
    assert!(report.tree.output_budget_exhausted);
    assert_eq!(report.parsed.unwrap_err().to_string(), plain.to_string());
    let mut over = LCR.repeat(Av2ObuStream::MAX_OBUS as usize);
    over.extend_from_slice(&GRAY[24..]);
    let mut reader = ByteReader::new(&over[..]);
    assert!(Av2Sample::decode_with(&mut reader, &config).is_err());
    assert_eq!(reader.remaining(), GRAY[24..].len());
}
