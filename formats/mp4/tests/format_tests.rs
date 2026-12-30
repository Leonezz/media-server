use std::{io::Cursor, num::NonZeroU32};

use bytes::Bytes;
use mp4_formats::{
    box_type::{BoxSpec, BoxType},
    boxes::{
        AudioSampleEntryHeader, AvcSampleEntryKind, BitRateBox, ChannelLayoutBox, ChannelPosition,
        ChunkOffsetBox, CleanApertureBox, ColourInformationBox, ColourType, CompactSampleSizeBox,
        CompositionOffsetBox, ContentLightLevelBox, CttsEntries, CttsEntryV0, CttsEntryV1,
        DataEntryUrlBox, DataEntryUrnBox, DataInformationBox, DataReferenceBox, DataReferenceEntry,
        EditBox, EditListBox, EditListEntry, EventMessageBox, FieldHandlingBox, FileTypeBox,
        FreeSpaceBox, HandlerBox, HandlerType, HevcSampleEntryKind, HintMediaHeaderBox,
        LevelAssignment, LevelAssignmentBox, LevelAssignmentKind, MasteringDisplayColourVolumeBox,
        MediaBox, MediaDataBox, MediaHeaderBox, MediaHeaderVariant, MediaInformationBox, MetaBox,
        MovieBox, MovieExtendsBox, MovieExtendsHeaderBox, MovieFragmentBox, MovieFragmentHeaderBox,
        MovieFragmentRandomAccessBox, MovieFragmentRandomAccessOffsetBox, MovieHeaderBox,
        NullMediaHeaderBox, OriginalFormatBox, PixelAspectRatioBox, ProducerReferenceTimeBox,
        ProgressiveDownloadInfoBox, ProgressiveDownloadInfoEntry, ProtectionSchemeInfoBox,
        ProtectionSystemSpecificHeaderBox, SampleAuxiliaryInformationOffsetsBox,
        SampleAuxiliaryInformationSizesBox, SampleDependencyFlags, SampleDependencyTypeBox,
        SampleDescriptionBox, SampleEncryptionBox, SampleEncryptionEntry,
        SampleEncryptionSubsample, SampleEntry, SampleFlags, SampleGroupDescriptionBox,
        SampleGroupDescriptionEntry, SampleSizeBox, SampleSizeMode, SampleTableBox,
        SampleToChunkBox, SampleToGroupBox, SampleToGroupEntry, SchemeInformationBox,
        SchemeTypeBox, SegmentIndexBox, SegmentIndexReference, SoundMediaHeaderBox, StscEntry,
        SttsEntry, Subsegment, SubsegmentIndexBox, SubsegmentRange, SubtitleMediaHeaderBox,
        SyncSampleBox, TfhdFlags, TimeToSampleBox, TrackBox, TrackEncryptionBox, TrackExtendsBox,
        TrackExtensionPropertiesBox, TrackFragmentBox, TrackFragmentDecodeTimeBox,
        TrackFragmentHeaderBox, TrackFragmentRandomAccessBox, TrackFragmentRandomAccessEntry,
        TrackHeaderBox, TrackReferenceBox, TrackReferenceTypeBox, TrackRunBox, TrunFlags,
        TrunSample, UserDataBox, VideoMediaHeaderBox, VisualSampleEntryHeader,
        VisualSampleExtensions,
    },
    descriptors::{
        DecoderConfigDescriptor, DescriptorTag, EsDescriptor, EsdsBox, ObjectTypeIndication,
        StreamType, read_expandable_size, write_expandable_size,
    },
    errors::Mp4FormatError,
    fourcc::FourCC,
    header::{BoxHeader, FullBoxHeader, RawBox, encode_box, encode_raw_box, parse_child_boxes},
    mp4_box::Mp4Box,
};
use wire_codec::{
    ByteReader, ByteWriter, DisplayHint, NodeStatus, SyntaxValue, ValueDomain, WireDecode,
    WireEncode, WireInspect,
};

#[test]
fn fourcc_tables_distinguish_brands_sample_formats_and_box_types() {
    let report = FileTypeBox::inspect_slice(b"qt  \0\0\0\x01av02au02zz?!emsgcwvtsaie");
    assert!(report.is_ok());
    for (path, label) in [
        ("major_brand", Some("qt  ")),
        ("compatible_brands[0]", Some("av02")),
        ("compatible_brands[1]", None),
        ("compatible_brands[2]", None),
        ("compatible_brands[3]", Some("emsg")),
        ("compatible_brands[4]", Some("cwvt")),
        ("compatible_brands[5]", Some("saie")),
    ] {
        let node = report.tree.find_by_path(path).unwrap();
        assert_eq!(node.value_info().map(|v| v.label), label, "{path}");
    }
    let version = report.tree.find_by_path("minor_version").unwrap();
    assert_eq!(version.desc.semantics.domain, Some(ValueDomain::Contextual));

    // Both av02 and au02 sample entries use the av02 file brand.
    for (code, label, format) in [
        (b"au02", Some("au02"), Some("au02")),
        (b"moov", Some("moov"), None),
        (b"emsg", Some("emsg"), None),
        (b"zz?!", None, None),
    ] {
        let header = BoxHeader::inspect_slice(&[b"\0\0\0\x08".as_slice(), code].concat());
        assert!(header.is_ok());
        let node = header.tree.find_by_path("box_type").unwrap();
        assert_eq!(
            node.value,
            SyntaxValue::UInt(u32::from_be_bytes(*code).into())
        );
        assert_eq!(node.value_info().map(|v| v.label), label);
        let original = OriginalFormatBox::inspect_slice(code);
        assert!(original.is_ok());
        let node = original.tree.find_by_path("data_format").unwrap();
        assert_eq!(node.value_info().map(|v| v.label), format);
    }
    let short = BoxHeader::inspect_slice(b"\0\0\0\x08moo");
    let node = short.tree.find_by_path("box_type").unwrap();
    assert_eq!(node.status, NodeStatus::Truncated);
    assert!(node.value_info().is_none());
}

#[test]
fn tref_headers_use_only_reference_relations_and_structural_codes() {
    use wire_codec::BitHit;

    let field = TrackReferenceTypeBox::F.reference_type.descriptor();
    let path = "child_box[0].box_header.box_type";
    for (code, label) in [
        (b"moov", None),
        (b"avc1", None),
        (b"zz?!", None),
        (b"cdsc", Some("cdsc")),
        (b"thmb", Some("thmb")),
    ] {
        let raw = [b"\0\0\0\x0c".as_slice(), code, b"\0\0\0\x01"].concat();
        let report = TrackReferenceBox::inspect_slice(&raw);
        let decoded = TrackReferenceBox::decode_exact(raw.as_slice()).unwrap();
        assert_eq!(report.parsed.unwrap(), decoded);
        assert_eq!(decoded.references[0].reference_type, FourCC::new(*code));
        assert_eq!(decoded.references[0].track_ids, [1]);
        assert_eq!(decoded.encode_to_bytes().unwrap().as_ref(), raw);
        let node = report.tree.find_by_path(path).unwrap();
        assert_eq!(node.desc.key, "mp4-formats/tref@1.box_type");
        assert_eq!(node.span.byte_range(), 4..8);
        assert_eq!(
            report.tree.node_at_bit(node.span.start),
            BitHit::Node(node.id)
        );
        assert_eq!(
            node.value,
            SyntaxValue::UInt(u32::from_be_bytes(*code).into())
        );
        assert_eq!(node.value_info().map(|row| row.label), label);
        assert_eq!(node.value_info(), field.resolve(Some(&node.value)).value);
    }
    // Only the physical header can give these codes a meaning.
    for code in [b"free", b"skip", b"uuid"] {
        let raw = [b"\0\0\0\x18".as_slice(), code, &[0xaa; 16]].concat();
        let report = TrackReferenceBox::inspect_slice(&raw);
        let node = report.tree.find_by_path(path).unwrap();
        assert_eq!(node.value_info().unwrap().label.as_bytes(), code);
        assert!(field.resolve(Some(&node.value)).value.is_none());
    }
    let raw = b"\0\0\0\x0ccds";
    let report = TrackReferenceBox::inspect_slice(raw);
    assert_eq!(
        report.parsed.unwrap_err().to_string(),
        TrackReferenceBox::decode_exact(raw.as_slice())
            .unwrap_err()
            .to_string()
    );
    let node = report.tree.find_by_path(path).unwrap();
    assert_eq!(node.status, NodeStatus::Truncated);
    assert_eq!(node.span.byte_range(), 4..7);
    assert!(node.value_info().is_none());
}

#[test]
fn entry_headers_distinguish_sample_formats_from_data_references() {
    for (code, expected) in [
        (b"moov", [None, None]),
        (b"cdsc", [None, None]),
        (b"resa", [Some("resa"), None]),
        (b"url ", [None, Some("url ")]),
        (b"alis", [None, Some("alis")]),
    ] {
        let raw = [
            b"\0\0\0\0\0\0\0\x01\0\0\0\x10".as_slice(),
            code,
            b"\0\0\0\0abc\0",
        ]
        .concat();
        let samples = SampleDescriptionBox::inspect_slice(&raw);
        let data = DataReferenceBox::inspect_slice(&raw);
        let stsd = SampleDescriptionBox::decode_exact(raw.as_slice()).unwrap();
        let dref = DataReferenceBox::decode_exact(raw.as_slice()).unwrap();
        assert_eq!(samples.parsed.unwrap(), stsd);
        assert_eq!(data.parsed.unwrap(), dref);
        assert_eq!(stsd.entries[0].format(), FourCC::new(*code));
        for (tree, key, label) in [
            (&samples.tree, "mp4-formats/stsd@1.box_type", expected[0]),
            (&data.tree, "mp4-formats/dref@1.box_type", expected[1]),
        ] {
            let node = tree.find_by_path("entries[0].box_header.box_type").unwrap();
            assert_eq!(node.desc.key, key);
            assert_eq!(node.span.byte_range(), 12..16);
            assert_eq!(node.value_info().map(|row| row.label), label);
        }
    }
}

#[test]
fn identified_media_data_references_have_contextual_fourccs_and_preserve_their_payloads() {
    use wire_codec::{BitHit, RefRole, ValueStatus};

    // One self-contained URL, then references by imda identifier and by
    // the enclosing movie fragment's sequence number, respectively.
    let raw = b"\0\0\0\0\0\0\0\x03\0\0\0\x0curl \0\0\0\x01\
                \0\0\0\x10imdt\0\0\0\0\x01\x23\x45\x67\0\0\0\x0csnim\0\0\0\0";
    let report = DataReferenceBox::inspect_slice(raw);
    let data = DataReferenceBox::decode_exact(&raw[..]).unwrap();
    assert_eq!(report.parsed.unwrap(), data);
    assert_eq!(data.encode_to_bytes().unwrap().as_ref(), raw);
    for (index, code, start) in [(1, b"imdt", 24), (2, b"snim", 40)] {
        let path = format!("entries[{index}].box_header.box_type");
        let node = report.tree.find_by_path(&path).unwrap();
        assert_eq!(node.desc.key, "mp4-formats/dref@1.box_type");
        assert_eq!(node.span.byte_range(), start..start + 4);
        assert_eq!(
            report.tree.node_at_bit(node.span.start),
            BitHit::Node(node.id)
        );
        let value = node.value_info().unwrap();
        assert_eq!(value.label.as_bytes(), code);
        assert_eq!(value.status, ValueStatus::Assigned);
        assert!(
            node.semantics()
                .refs()
                .any(|r| r.role == RefRole::ValueTable
                    && r.spec == &media_standards::ISO_14496_12_2026
                    && r.clause == Some("8.7.2.2"))
        );
        assert!(!data.entries[index].is_self_contained());
        let header = BoxHeader::inspect_slice(&raw[start - 4..start + 4]);
        assert_eq!(header.parsed.unwrap().box_type, FourCC::new(*code));
        assert_eq!(
            header.tree.find_by_path("box_type").unwrap().value_info(),
            Some(value)
        );
        let format = SampleDescriptionBox::F.box_type.descriptor();
        assert!(format.resolve(Some(&node.value)).value.is_none());

        for end in start..start + 4 {
            let mut short = raw[..end].to_vec();
            short[7] = (index + 1) as u8;
            let partial = DataReferenceBox::inspect_slice(&short);
            for error in [
                partial.parsed.unwrap_err(),
                DataReferenceBox::decode_exact(short.as_slice()).unwrap_err(),
            ] {
                assert!(matches!(
                    error,
                    Mp4FormatError::Wire(wire_codec::WireCodecError::UnexpectedEof { .. })
                ));
            }
            let field = partial.tree.find_by_path(&path).unwrap();
            assert_eq!(field.span.byte_range(), start..end);
            assert_eq!(field.status, NodeStatus::Truncated);
            assert!(field.value_info().is_none());
        }
    }
}

#[test]
fn track_dimensions_distinguish_fixed_point_storage_from_derived_pixels() {
    let mut bytes = [0u8; 84];
    bytes[15] = 1;
    bytes[76..80].copy_from_slice(&[0x02, 0x80, 0x80, 0x00]);
    let report = TrackHeaderBox::inspect_slice(&bytes);
    assert_eq!(
        report.parsed.unwrap(),
        TrackHeaderBox::decode_exact(&bytes[..]).unwrap()
    );
    let fixed = report.tree.find_by_path("width_fixed").unwrap();
    let computed = report.tree.find_by_path("width_px").unwrap();
    assert_eq!(fixed.span.byte_range(), 76..80);
    assert_eq!(fixed.value, SyntaxValue::UInt(0x0280_8000));
    assert_eq!(computed.value, SyntaxValue::UInt(640));
    assert_eq!(computed.role(), wire_codec::FieldRole::Computed);
    assert_eq!(computed.span.start, computed.span.end);
    assert_ne!(fixed.desc.key, computed.desc.key);
    assert_eq!(
        computed.semantics().refs().next().unwrap().citation(),
        "ISO/IEC 14496-12 §8.3.2.2"
    );
}

#[test]
fn invalid_utf8_is_attached_to_the_consumed_mp4_field_without_copying_it_into_errors() {
    use wire_codec::{BitHit, BitPos};
    use yams_diagnostics::{Diagnostic, Value, find_source};

    fn check<T: WireInspect<Error = Mp4FormatError>>(
        data: &'static [u8],
        field: &'static str,
        end: usize,
    ) {
        let mut plain = ByteReader::from_slice(data);
        let Err(error) = T::decode_wire(&mut plain) else {
            panic!("invalid UTF-8 accepted")
        };
        let (report, tail) = T::inspect_prefix(Bytes::from_static(data));
        let Err(traced) = report.parsed else {
            panic!("invalid UTF-8 accepted by inspect")
        };
        assert_eq!(plain.remaining(), tail.len());
        assert_eq!(tail.as_ref(), &data[end..]);
        for error in [error, traced] {
            assert_eq!(
                find_source::<std::str::Utf8Error>(&error)
                    .unwrap()
                    .valid_up_to(),
                7
            );
            let reason = error.diagnostic().unwrap();
            assert_eq!(reason.code(), "mp4.invalid_utf8");
            assert!(
                reason
                    .fields()
                    .iter()
                    .any(|f| f.key == "field" && f.value == Value::Label(field))
            );
            assert!(!format!("{error} {error:?} {reason:?}").contains("PRIVATE"));
        }
        let node = report.tree.find_by_path(field).unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(node.span.byte_range(), 4..end);
        assert_eq!(
            report.tree.node_at_bit(BitPos::from_byte(11)),
            BitHit::Node(node.id)
        );
        assert!(
            report
                .tree
                .diagnostics
                .iter()
                .any(|d| d.node_id == node.id && d.span == node.span)
        );
        assert!(!format!("{:?}", report.tree.diagnostics).contains("PRIVATE"));
    }

    check::<EventMessageBox>(b"\0\0\0\0PRIVATE\xff\0tail", "scheme_id_uri", 13);
    check::<EsDescriptor>(b"\0\x01\x40\x08PRIVATE\xfftail", "url", 12);
}

#[test]
fn box_header_compact_largesize_eof_uuid_and_invalid() {
    // 1. Compact box header
    let hdr = BoxHeader {
        box_type: FourCC::FTYP,
        user_type: None,
        header_size: 8,
        payload_size: Some(20),
    };
    let wire = hdr.encode_to_bytes().unwrap();
    assert_eq!(&wire[..4], &28u32.to_be_bytes());
    let decoded = BoxHeader::decode_exact(wire).unwrap();
    assert_eq!(decoded, hdr);

    // 2. Extended 64-bit largesize
    let large = BoxHeader {
        box_type: FourCC::MDAT,
        user_type: None,
        header_size: 16,
        payload_size: Some((u64::from(u32::MAX)) + 100),
    };
    let wire = large.encode_to_bytes().unwrap();
    assert_eq!(&wire[..4], &1u32.to_be_bytes());
    assert_eq!(wire.len(), 16);
    let decoded = BoxHeader::decode_exact(wire).unwrap();
    assert_eq!(decoded.payload_size, large.payload_size);
    assert_eq!(decoded.header_size, 16);

    // 3. Open-ended size == 0 + clean EOF from Read
    let mut eof_buf = Vec::new();
    eof_buf.extend_from_slice(&0u32.to_be_bytes());
    eof_buf.extend_from_slice(b"mdat");
    let mut cur = Cursor::new(eof_buf);
    let first = BoxHeader::read_from_reader(&mut cur).unwrap().unwrap();
    assert_eq!(first.payload_size, None);
    assert!(BoxHeader::read_from_reader(&mut cur).unwrap().is_none());

    // 4. UUID user_type
    let uuid = [0xAAu8; 16];
    let uuid_hdr = BoxHeader {
        box_type: FourCC::UUID,
        user_type: Some(uuid),
        header_size: 24,
        payload_size: Some(12),
    };
    let decoded = BoxHeader::decode_exact(uuid_hdr.encode_to_bytes().unwrap()).unwrap();
    assert_eq!(decoded, uuid_hdr);

    // 5. Invalid compact size in 2..=7
    let bad = [0, 0, 0, 4, b'f', b'r', b'e', b'e'];
    let err = BoxHeader::decode_exact(&bad[..]).unwrap_err();
    assert!(matches!(err, Mp4FormatError::InvalidBoxSize { .. }));
}

#[test]
fn trun_rejects_inconsistent_columns_and_never_appends_a_partial_record() {
    let run = |offsets: &[Option<i64>]| TrackRunBox {
        full_header: FullBoxHeader::new(0, 0),
        sample_count: offsets.len() as u32,
        data_offset: Some(100),
        first_sample_flags: None,
        samples: offsets
            .iter()
            .map(|&composition_time_offset| TrunSample {
                composition_time_offset,
                ..Default::default()
            })
            .collect(),
    };
    let mut missing = run(&[]);
    missing.full_header.flags = TrunFlags::SAMPLE_DURATION_PRESENT;
    missing.sample_count = 1;
    let mut missing_size = run(&[None, None]);
    missing_size.samples[0].size = Some(10);
    let mut unexpected_flags = run(&[None, None]);
    unexpected_flags.samples[1].flags = Some(SampleFlags::non_sync());
    let mut too_many = run(&[]);
    too_many.sample_count = 1_000_001;
    for bad in [
        run(&[Some(100), Some(-100)]),
        run(&[None, Some(100)]),
        run(&[Some(100), None]),
        missing,
        missing_size,
        unexpected_flags,
        too_many,
    ] {
        let mut buffer = bytes::BytesMut::from(&b"prefix"[..]);
        let result = bad.encode(&mut ByteWriter::new(&mut buffer));
        assert_eq!(buffer.as_ref(), b"prefix", "partial write {bad:?}");
        assert!(result.is_err(), "{bad:?}");
    }
    let good = run(&[Some(0), Some(100)]);
    let encoded = good.encode_to_bytes().unwrap();
    let decoded = TrackRunBox::decode_exact(encoded.clone()).unwrap();
    assert_eq!(decoded.samples, good.samples);
    assert_eq!(
        TrackRunBox::inspect_slice(&encoded).parsed.unwrap(),
        decoded
    );
}

#[test]
fn unsupported_tfhd_version_identifies_the_correct_box_in_both_paths() {
    let mut tfhd =
        TrackFragmentHeaderBox::decode_exact(Bytes::from_static(&[0, 0, 0, 0, 0, 0, 0, 1]))
            .unwrap();
    for version in [1, 2, 255] {
        tfhd.full_header.version = version;
        let bytes = [version, 0, 0, 0, 0, 0, 0, 1];
        let report = TrackFragmentHeaderBox::inspect_slice(&bytes);
        for error in [
            TrackFragmentHeaderBox::decode_exact(Bytes::copy_from_slice(&bytes)).unwrap_err(),
            report.parsed.unwrap_err(),
            tfhd.encode_to_bytes().unwrap_err(),
        ] {
            assert!(matches!(
                error, Mp4FormatError::UnsupportedVersion {
                    box_type: FourCC::TFHD, version: actual
                } if actual == version
            ));
        }
        let node = report.tree.find_by_path("full_header.version").unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
    }
}

#[test]
fn version_zero_header_is_checked_before_writing() {
    let mut dref = DataReferenceBox::self_contained();
    dref.full_header.version = 1;
    let mut buffer = bytes::BytesMut::from(&b"prefix"[..]);
    let result = dref.encode(&mut ByteWriter::new(&mut buffer));
    assert!(matches!(
        result,
        Err(Mp4FormatError::UnsupportedVersion {
            box_type: FourCC::DREF,
            version: 1
        })
    ));
    assert_eq!(&buffer[..], b"prefix");
}

#[test]
fn mfra_ends_with_one_offset_matching_the_complete_outer_box() {
    let compact = b"\x00\x00\x00\x18mfra\x00\x00\x00\x10mfro\x00\x00\x00\x00\x00\x00\x00\x18";
    let extended = b"\x00\x00\x00\x01mfra\x00\x00\x00\x00\x00\x00\x00\x20\x00\x00\x00\x10mfro\x00\x00\x00\x00\x00\x00\x00\x20";
    for (bytes, header_size) in [(compact.as_slice(), 8), (extended.as_slice(), 16)] {
        let parsed = Mp4Box::decode_exact(Bytes::copy_from_slice(bytes)).unwrap();
        let report = Mp4Box::inspect_slice(bytes);
        assert_eq!(report.parsed.unwrap(), parsed);
        let size = report
            .tree
            .find_by_path("box_payload.mfra.child_box[0].box_payload.mfro.size")
            .unwrap();
        assert_eq!(size.status, NodeStatus::Ok);
        let Mp4Box::Mfra(index) = parsed else {
            panic!("expected mfra")
        };
        let payload = &bytes[header_size..];
        assert_eq!(
            MovieFragmentRandomAccessBox::decode_exact(payload).unwrap(),
            index
        );
        assert_eq!(
            MovieFragmentRandomAccessBox::inspect_slice(payload)
                .parsed
                .unwrap(),
            index
        );
        assert_eq!(encode_box(FourCC::MFRA, &index).unwrap().as_ref(), compact);
    }

    let mut wrong = *compact;
    wrong[23] = 16;
    assert!(MovieFragmentRandomAccessBox::decode_exact(&wrong[8..]).is_err());
    let mut wrong_header = *compact;
    wrong_header[23] = 32;
    assert!(Mp4Box::decode_exact(&wrong_header[..]).is_err());
    let duplicate = [
        b"\0\0\0\x28mfra".as_slice(),
        &compact[8..23],
        &[40],
        &compact[8..23],
        &[40],
    ]
    .concat();
    let invalid = Mp4Box::inspect_slice(&wrong);
    assert_eq!(
        invalid
            .tree
            .find_by_path("box_payload.mfra.child_box[0].box_payload.mfro.size")
            .unwrap()
            .status,
        NodeStatus::Invalid
    );
    let trailing = [
        b"\0\0\0\x20mfra".as_slice(),
        &extended[16..],
        b"\0\0\0\x08free",
    ]
    .concat();
    for bytes in [b"\0\0\0\x08mfra".as_slice(), &wrong, &duplicate, &trailing] {
        assert!(Mp4Box::decode_exact(Bytes::copy_from_slice(bytes)).is_err());
        assert!(Mp4Box::inspect_slice(bytes).parsed.is_err());
    }
}

#[test]
fn edit_container_can_omit_the_edit_list() {
    let parsed = EditBox::decode_exact(Bytes::new()).unwrap();
    assert_eq!(EditBox::inspect_slice(&[]).parsed.unwrap(), parsed);
    assert!(parsed.elst.is_none());
    assert_eq!(parsed.encode_to_bytes().unwrap().len(), 0);
    let elst = b"\0\0\0\x10elst\0\0\0\0\0\0\0\0";
    let duplicate = [elst.as_slice(), elst.as_slice()].concat();
    assert!(EditBox::decode_exact(Bytes::copy_from_slice(&duplicate)).is_err());
    assert!(EditBox::inspect_slice(&duplicate).parsed.is_err());
}

#[test]
fn expandable_size_and_esds_roundtrip_with_flags() {
    for &sz in &[0u32, 1, 127, 128, 16_383, 16_384, 2_097_152] {
        let mut buf = bytes::BytesMut::new();
        write_expandable_size(&mut ByteWriter::new(&mut buf), sz).unwrap();
        let parsed = read_expandable_size(&mut ByteReader::from_bytes(buf.freeze())).unwrap();
        assert_eq!(parsed, sz);
    }

    // Large DSI forcing 2-byte expandable length + optional ES_Descriptor fields
    let asc = Bytes::from(vec![0x11u8; 160]);
    let esds = EsdsBox {
        full_header: FullBoxHeader::new(0, 0),
        es_descriptor: EsDescriptor {
            es_id: 2,
            stream_dependence_flag: true,
            url_flag: true,
            ocr_stream_flag: true,
            stream_priority: 7,
            depends_on_es_id: Some(1),
            url: Some("https://yams.test/aac".to_owned()),
            ocr_es_id: Some(1),
            decoder_config: Some(DecoderConfigDescriptor {
                object_type_indication: ObjectTypeIndication::Mpeg4Audio,
                stream_type: StreamType::AudioStream,
                up_stream: false,
                buffer_size_db: 1536,
                max_bitrate: 192_000,
                avg_bitrate: 128_000,
                decoder_specific_info: Some(asc.clone()),
            }),
            sl_config_predefined: Some(2),
        },
    };
    let wire = esds.encode_to_bytes().unwrap();
    let decoded = EsdsBox::decode_exact(wire).unwrap();
    assert_eq!(decoded, esds);
    assert_eq!(
        decoded
            .es_descriptor
            .decoder_config
            .as_ref()
            .and_then(|d| d.decoder_specific_info.as_ref()),
        Some(&asc)
    );
    assert_eq!(u8::from(DescriptorTag::EsDescr), 0x03);
}

#[test]
fn sample_preflight_reads_bounded_tables_and_never_descends_into_payloads() {
    // The preflight must not expand even a maximal uniform table or
    // confuse a byte pattern in mdat with a sample count.
    let stsz = encode_raw_box(FourCC::STSZ, &[0, 0, 0, 0, 0, 0, 0, 1, 255, 255, 255, 255]).unwrap();
    let stz2 = encode_raw_box(
        FourCC::STZ2,
        &[0, 0, 0, 0, 0, 0, 0, 4, 0, 0, 0, 3, 0x23, 0x40],
    )
    .unwrap();
    let track = |table: Bytes| {
        [FourCC::STBL, FourCC::MINF, FourCC::MDIA, FourCC::TRAK]
            .into_iter()
            .fold(table, |payload, kind| {
                encode_raw_box(kind, &payload).unwrap()
            })
    };
    let tracks = [track(stsz), track(stz2)].concat();
    let moov = encode_raw_box(FourCC::MOOV, &tracks).unwrap();
    assert_eq!(
        Mp4Box::declared_samples(&moov),
        (u32::MAX as usize).saturating_add(3)
    );
    assert_eq!(
        Mp4Box::declared_samples(&encode_raw_box(FourCC::MDAT, &tracks).unwrap()),
        0
    );
    let run = encode_raw_box(FourCC::TRUN, &[0, 0, 0, 0, 0, 0, 0, 4]).unwrap();
    let traf = encode_raw_box(FourCC::TRAF, &run).unwrap();
    let broken = [
        traf.as_ref(),
        &[0xff, 0xff, 0xff, 0xff, b't', b'r', b'a', b'f'],
        &traf,
    ]
    .concat();
    assert_eq!(Mp4Box::declared_samples_in(FourCC::MOOF, &broken), 4);
    assert_eq!(
        Mp4Box::declared_samples_in(FourCC::MOOF, &[traf.clone(), traf].concat()),
        8
    );
}

#[test]
fn sample_table_boxes_ctts_stsz_stz2_stco_co64_stss_elst() {
    // ctts v0 & v1 negative offset
    let ctts_v0 = CompositionOffsetBox {
        full_header: FullBoxHeader::new(0, 0),
        entries: CttsEntries::V0(vec![CttsEntryV0 {
            sample_count: 5,
            sample_offset: 3000,
        }]),
    };
    assert_eq!(
        CompositionOffsetBox::decode_exact(ctts_v0.encode_to_bytes().unwrap()).unwrap(),
        ctts_v0
    );

    let ctts_v1 = CompositionOffsetBox {
        full_header: FullBoxHeader::new(1, 0),
        entries: CttsEntries::V1(vec![
            CttsEntryV1 {
                sample_count: 1,
                sample_offset: -1500,
            },
            CttsEntryV1 {
                sample_count: 2,
                sample_offset: 3000,
            },
        ]),
    };
    assert_eq!(
        CompositionOffsetBox::decode_exact(ctts_v1.encode_to_bytes().unwrap()).unwrap(),
        ctts_v1
    );

    // stsz uniform & variable
    let stsz_u = SampleSizeBox {
        full_header: FullBoxHeader::new(0, 0),
        mode: SampleSizeMode::Uniform {
            sample_size: NonZeroU32::new(512).unwrap(),
            sample_count: 10,
        },
    };
    assert_eq!(stsz_u.size_at(9), Some(512));
    assert_eq!(stsz_u.size_at(10), None);
    assert_eq!(
        SampleSizeBox::decode_exact(stsz_u.encode_to_bytes().unwrap()).unwrap(),
        stsz_u
    );

    let stsz_v = SampleSizeBox {
        full_header: FullBoxHeader::new(0, 0),
        mode: SampleSizeMode::Variable(vec![100, 200, 300]),
    };
    assert_eq!(
        SampleSizeBox::decode_exact(stsz_v.encode_to_bytes().unwrap()).unwrap(),
        stsz_v
    );

    // stz2 4-bit, 8-bit, 16-bit
    for (field_size, sizes) in [
        (4u8, vec![3u16, 15, 7]),
        (8u8, vec![10, 200, 255]),
        (16u8, vec![500, 65000, 1024]),
    ] {
        let stz2 = CompactSampleSizeBox {
            full_header: FullBoxHeader::new(0, 0),
            field_size,
            sample_sizes: sizes,
        };
        let dec = CompactSampleSizeBox::decode_exact(stz2.encode_to_bytes().unwrap()).unwrap();
        assert_eq!(dec, stz2);
    }

    // stco & co64
    let stco = ChunkOffsetBox {
        full_header: FullBoxHeader::new(0, 0),
        offsets: vec![100, 500, 900],
    };
    let mut buf = bytes::BytesMut::new();
    stco.encode_stco(&mut ByteWriter::new(&mut buf)).unwrap();
    assert_eq!(
        ChunkOffsetBox::decode_stco(&mut ByteReader::from_bytes(buf.freeze())).unwrap(),
        stco
    );

    let co64 = ChunkOffsetBox {
        full_header: FullBoxHeader::new(0, 0),
        offsets: vec![100, u64::from(u32::MAX) + 4096],
    };
    assert!(co64.is_64bit());
    let mut buf64 = bytes::BytesMut::new();
    co64.encode_co64(&mut ByteWriter::new(&mut buf64)).unwrap();
    assert_eq!(
        ChunkOffsetBox::decode_co64(&mut ByteReader::from_bytes(buf64.freeze())).unwrap(),
        co64
    );

    // stss & elst v0 / v1
    let stss = SyncSampleBox {
        full_header: FullBoxHeader::new(0, 0),
        sample_numbers: vec![NonZeroU32::new(1).unwrap(), NonZeroU32::new(31).unwrap()],
    };
    assert_eq!(
        SyncSampleBox::decode_exact(stss.encode_to_bytes().unwrap()).unwrap(),
        stss
    );

    let elst_v1 = EditListBox {
        full_header: FullBoxHeader::new(1, 0),
        entries: vec![
            EditListEntry {
                segment_duration: 100,
                media_time: -1,
                media_rate_integer: 1,
                media_rate_fraction: 0,
            },
            EditListEntry {
                segment_duration: 5000,
                media_time: 1024,
                media_rate_integer: 1,
                media_rate_fraction: 0,
            },
        ],
    };
    assert!(elst_v1.entries[0].is_empty());
    assert_eq!(
        EditListBox::decode_exact(elst_v1.encode_to_bytes().unwrap()).unwrap(),
        elst_v1
    );
}

#[test]
fn stsd_all_seven_sample_entries_and_full_moov_roundtrip() {
    let visual = VisualSampleEntryHeader::new(1280, 720);
    let pasp = Some(PixelAspectRatioBox {
        h_spacing: 1,
        v_spacing: 1,
    });
    let btrt = Some(BitRateBox {
        buffer_size_db: 4096,
        max_bitrate: 2_000_000,
        avg_bitrate: 1_200_000,
    });
    let entries = vec![
        SampleEntry::Avc {
            kind: AvcSampleEntryKind::Avc1,
            visual: visual.clone(),
            avcc: Bytes::from_static(&[1, 0x42, 0xC0, 0x1F, 0xFF, 0xE1, 0, 1, 0x67, 1, 0, 1, 0x68]),
            pasp,
            btrt,
            visual_ext: VisualSampleExtensions::default(),
        },
        SampleEntry::Avc {
            kind: AvcSampleEntryKind::Avc3,
            visual: visual.clone(),
            avcc: Bytes::from_static(&[1, 0x42, 0xC0, 0x1F, 0xFF, 0xE0, 0x00]),
            pasp: None,
            btrt: None,
            visual_ext: VisualSampleExtensions::default(),
        },
        SampleEntry::Hevc {
            kind: HevcSampleEntryKind::Hvc1,
            visual: visual.clone(),
            hvcc: Bytes::from_static(&[1, 2, 3, 4]),
            pasp: None,
            btrt,
            visual_ext: VisualSampleExtensions::default(),
        },
        SampleEntry::Av1 {
            visual: visual.clone(),
            av1c: Bytes::from_static(&[0x81, 0x04, 0x0C, 0x00]),
            pasp: None,
            btrt: None,
            visual_ext: VisualSampleExtensions::default(),
        },
        SampleEntry::Vp8 {
            visual: visual.clone(),
            vpcc: Bytes::from_static(&[1, 0, 0, 0, 0, 0, 0x08, 0, 0, 0, 0, 0]),
            pasp: None,
            btrt: None,
            visual_ext: VisualSampleExtensions::default(),
        },
        SampleEntry::Vp9 {
            visual,
            vpcc: Bytes::from_static(&[1, 0, 0, 0, 0, 10, 0x08, 1, 1, 1, 0, 0]),
            pasp: None,
            btrt: None,
            visual_ext: VisualSampleExtensions::default(),
        },
        SampleEntry::Mp4a {
            audio: AudioSampleEntryHeader::new(2, 48_000),
            esds: EsdsBox::from_aac_audio_specific_config(
                1,
                Bytes::from_static(&[0x11, 0x90]),
                128_000,
            ),
            btrt,
            chnl: None,
        },
        SampleEntry::Opus {
            audio: AudioSampleEntryHeader::new(2, 48_000),
            dops: Bytes::from_static(&[0, 2, 0x01, 0x38, 0, 0, 0xBB, 0x80, 0, 0, 0]),
            btrt: None,
            chnl: None,
        },
    ];

    let stsd = SampleDescriptionBox {
        full_header: FullBoxHeader::new(0, 0),
        entries,
    };
    let wire = stsd.encode_to_bytes().unwrap();
    let decoded_stsd = SampleDescriptionBox::decode_exact(wire).unwrap();
    assert_eq!(decoded_stsd, stsd);

    // QuickTime AudioSampleEntry v1 & v2 header parsing inside mp4a
    let mut qt_v2 = Vec::new();
    qt_v2.extend_from_slice(&[0u8; 6]);
    qt_v2.extend_from_slice(&1u16.to_be_bytes());
    qt_v2.extend_from_slice(&2u16.to_be_bytes()); // version 2
    qt_v2.extend_from_slice(&0u16.to_be_bytes());
    qt_v2.extend_from_slice(&0u32.to_be_bytes());
    qt_v2.extend_from_slice(&3u16.to_be_bytes());
    qt_v2.extend_from_slice(&16u16.to_be_bytes());
    qt_v2.extend_from_slice(&0u16.to_be_bytes());
    qt_v2.extend_from_slice(&0u16.to_be_bytes());
    qt_v2.extend_from_slice(&(65536u32 << 16).to_be_bytes());
    qt_v2.extend_from_slice(&72u32.to_be_bytes()); // sizeOfStructOnly
    qt_v2.extend_from_slice(&44_100.0f64.to_be_bytes());
    qt_v2.extend_from_slice(&2u32.to_be_bytes());
    qt_v2.extend_from_slice(&[0u8; 20]);
    let mut r = ByteReader::from_slice(&qt_v2);
    let parsed_v2 = AudioSampleEntryHeader::decode(&mut r).unwrap();
    assert_eq!(parsed_v2.sample_rate_hz, 44_100);
    assert_eq!(parsed_v2.channel_count, 2);
    assert!(!r.has_remaining());
    assert_eq!(parsed_v2.encode_to_bytes().unwrap().as_ref(), qt_v2);
    let report = AudioSampleEntryHeader::inspect_slice(&qt_v2);
    assert_eq!(report.parsed.unwrap(), parsed_v2);
    let rate = report.tree.find_by_path("qt_v2_sample_rate").unwrap();
    assert_eq!(rate.span.byte_range(), 32..40);
    assert!(
        rate.semantics()
            .refs()
            .map(|r| r.spec)
            .eq([&media_standards::QT_SOUND_V2])
    );
    for size in [71u32, 80] {
        let mut invalid = qt_v2.clone();
        invalid[28..32].copy_from_slice(&size.to_be_bytes());
        assert!(AudioSampleEntryHeader::decode_exact(&invalid[..]).is_err());
        let report = AudioSampleEntryHeader::inspect_slice(&invalid);
        assert!(report.parsed.is_err());
        let field = report.tree.find_by_path("qt_v2_struct_size").unwrap();
        assert_eq!(field.span.byte_range(), 28..32);
        assert_eq!(field.status, NodeStatus::Invalid);
    }
    // A large-size sample entry includes its 16-byte header in the offset.
    // The four extra structure bytes precede (and are not part of) esds.
    let mut extended = b"\0\0\0\0\0\0\0\x01\0\0\0\x01mp4a\0\0\0\0\0\0\0\0".to_vec();
    extended.extend_from_slice(&qt_v2);
    extended[52..56].copy_from_slice(&84u32.to_be_bytes());
    extended.extend_from_slice(b"more");
    let esds =
        EsdsBox::from_aac_audio_specific_config(0, Bytes::from_static(&[0x12, 0x10]), 128_000);
    extended.extend_from_slice(&encode_box(FourCC::ESDS, &esds).unwrap());
    let total = extended.len() as u64 - 8;
    extended[16..24].copy_from_slice(&total.to_be_bytes());
    let stsd = SampleDescriptionBox::decode_exact(&extended[..]).unwrap();
    let report = SampleDescriptionBox::inspect_slice(&extended);
    assert_eq!(report.parsed.unwrap(), stsd);
    let extra = report
        .tree
        .find_by_path("entries[0].box_payload.audio.qt_v2_extra")
        .unwrap();
    assert_eq!(extra.span.byte_range(), 88..92);
    let compact = stsd.encode_to_bytes().unwrap();
    assert_eq!(&compact[44..48], &76u32.to_be_bytes());
    assert_eq!(&compact[80..84], b"more");
    assert_eq!(SampleDescriptionBox::decode_exact(compact).unwrap(), stsd);

    let mut invalid = qt_v2.clone();
    invalid[40..44].copy_from_slice(&65_536u32.to_be_bytes());
    let report = AudioSampleEntryHeader::inspect_slice(&invalid);
    assert!(AudioSampleEntryHeader::decode_exact(&invalid[..]).is_err());
    assert!(report.parsed.is_err());
    assert_eq!(
        report.tree.find_by_path("qt_v2_channels").unwrap().status,
        NodeStatus::Invalid
    );

    // Full ftyp + moov roundtrip
    let ftyp = FileTypeBox {
        major_brand: FourCC::ISOM,
        minor_version: 512,
        compatible_brands: vec![FourCC::ISOM, FourCC::ISO2, FourCC::AVC1, FourCC::MP41],
    };
    let ftyp_box = encode_box(FourCC::FTYP, &ftyp).unwrap();

    let moov = MovieBox {
        mvhd: MovieHeaderBox {
            duration: 1000,
            next_track_id: 2,
            ..Default::default()
        },
        tracks: vec![TrackBox {
            tkhd: TrackHeaderBox::default_video(1, 1280, 720, 1000),
            tref: None,
            trgr: None,
            edts: Some(EditBox {
                elst: Some(EditListBox {
                    full_header: FullBoxHeader::new(0, 0),
                    entries: vec![EditListEntry {
                        segment_duration: 1000,
                        media_time: 0,
                        media_rate_integer: 1,
                        media_rate_fraction: 0,
                    }],
                }),
            }),
            mdia: MediaBox {
                mdhd: MediaHeaderBox {
                    timescale: NonZeroU32::new(30_000).unwrap(),
                    duration: 30_000,
                    ..Default::default()
                },
                hdlr: HandlerBox::video("VideoHandler"),
                minf: MediaInformationBox {
                    media_header: None,
                    dinf: None,
                    stbl: SampleTableBox {
                        stsd: SampleDescriptionBox {
                            full_header: FullBoxHeader::new(0, 0),
                            entries: vec![decoded_stsd.entries[0].clone()],
                        },
                        stts: TimeToSampleBox {
                            full_header: FullBoxHeader::new(0, 0),
                            entries: vec![SttsEntry {
                                sample_count: 1,
                                sample_delta: 1000,
                            }],
                        },
                        ctts: None,
                        stsc: SampleToChunkBox {
                            full_header: FullBoxHeader::new(0, 0),
                            entries: vec![StscEntry {
                                first_chunk: NonZeroU32::new(1).unwrap(),
                                samples_per_chunk: 1,
                                sample_description_index: NonZeroU32::new(1).unwrap(),
                            }],
                        },
                        stsz: SampleSizeBox {
                            full_header: FullBoxHeader::new(0, 0),
                            mode: SampleSizeMode::Variable(vec![128]),
                        },
                        stco: ChunkOffsetBox {
                            full_header: FullBoxHeader::new(0, 0),
                            offsets: vec![256],
                        },
                        stss: Some(SyncSampleBox {
                            full_header: FullBoxHeader::new(0, 0),
                            sample_numbers: vec![NonZeroU32::new(1).unwrap()],
                        }),
                        sdtp: None,
                        sbgp: Vec::new(),
                        sgpd: Vec::new(),
                        saiz: Vec::new(),
                        saio: Vec::new(),
                        senc: None,
                    },
                },
            },
            udta: None,
            meta: None,
        }],
        mvex: None,
        udta: None,
        meta: None,
        pssh: Vec::new(),
    };

    let moov_box = encode_box(FourCC::MOOV, &moov).unwrap();
    let mut container = Vec::new();
    container.extend_from_slice(&ftyp_box);
    container.extend_from_slice(&encode_raw_box(FourCC::FREE, &[0; 4]).unwrap());
    container.extend_from_slice(&moov_box);

    let children = parse_child_boxes(Bytes::from(container)).unwrap();
    assert_eq!(children.len(), 3);
    let parsed_ftyp = FileTypeBox::decode_exact(children[0].payload.clone()).unwrap();
    assert!(parsed_ftyp.has_compatible_brand(FourCC::MP41));
    let parsed_moov = MovieBox::decode_exact(children[2].payload.clone()).unwrap();
    assert_eq!(parsed_moov.tracks.len(), 1);
    assert_eq!(
        parsed_moov.tracks[0].mdia.hdlr.handler_type,
        HandlerType::Video
    );
    assert_eq!(parsed_moov.tracks[0].tkhd.width_px(), 1280);
    assert!(!parsed_moov.has_mvex());
    check_damaged_av2_vvc_slots(parsed_moov.clone());
    check_movie_inventory(parsed_moov, decoded_stsd.entries[1].clone());
}

fn check_damaged_av2_vvc_slots(mut movie: MovieBox) {
    use mp4_formats::boxes::moov::MovieInventory;

    // Encode opaque bodies deliberately so that the strict writer never
    // needs a way to construct a malformed typed description.
    let damaged = |format, child, data: &[u8]| {
        let mut body = VisualSampleEntryHeader::new(64, 64)
            .encode_to_vec()
            .unwrap();
        body.extend_from_slice(&encode_raw_box(child, data).unwrap());
        SampleEntry::Unknown {
            format,
            data_reference_index: 1,
            payload: body.into(),
        }
    };
    let entries = &mut movie.tracks[0].mdia.minf.stbl.stsd.entries;
    let original = entries[0].clone();
    entries.extend([
        damaged(FourCC::AV02, FourCC::AV2C, &[0, 0, 2, 4]),
        damaged(FourCC::VVC1, FourCC::HVCC, &[0x01]),
        damaged(FourCC::AU02, FourCC::AU2C, &[0x10, 0]),
        original.clone(),
    ]);
    let bytes = movie.encode_to_bytes().unwrap();
    // A minimal build skips the opaque AV2 entries, but still diagnoses
    // the following VVC entry with the wrong child box.
    let error = MovieBox::decode_exact(bytes.clone()).unwrap_err();
    #[cfg(feature = "av2")]
    assert!(matches!(error, Mp4FormatError::Av2Obu { .. }));
    #[cfg(not(feature = "av2"))]
    assert!(matches!(
        error,
        Mp4FormatError::MissingRequiredBox {
            child: FourCC::VVCC,
            ..
        }
    ));
    let plain = MovieInventory::read(bytes.clone()).unwrap();
    let traced = MovieInventory::inspect(bytes.clone()).parsed.unwrap();
    assert_eq!(plain.movie, traced.movie);
    for inventory in [plain, traced] {
        let extents = &inventory.tracks[0].entries;
        let descriptions = &inventory.movie.tracks[0].mdia.minf.stbl.stsd.entries;
        assert_eq!(extents.len(), 5);
        assert_eq!(descriptions.len(), extents.len());
        #[cfg(feature = "av2")]
        assert!(matches!(
            extents[1].error,
            Some(Mp4FormatError::Av2Obu { offset: 2, .. })
        ));
        assert!(matches!(
            extents[2].error,
            Some(Mp4FormatError::MissingRequiredBox {
                child: FourCC::VVCC,
                ..
            })
        ));
        #[cfg(feature = "av2")]
        assert!(matches!(
            extents[3].error,
            Some(Mp4FormatError::UnsupportedVersion {
                box_type: FourCC::AU2C,
                version: 1
            })
        ));
        #[cfg(not(feature = "av2"))]
        assert!(extents[1].error.is_none() && extents[3].error.is_none());
        for index in 1..=3 {
            let SampleEntry::Unknown {
                payload, format, ..
            } = &descriptions[index]
            else {
                panic!()
            };
            let extent = &extents[index];
            assert_eq!(*format, extent.format);
            assert_eq!(payload, &bytes[extent.range.start + 8..extent.range.end]);
            assert_eq!(extent.range.end, extents[index + 1].range.start);
        }
        assert_eq!(descriptions[4], original);
        assert!(extents[4].error.is_none());
    }
}

fn check_movie_inventory(mut movie: MovieBox, other: SampleEntry) {
    use mp4_formats::boxes::moov::MovieInventory;
    // Three siblings. The first loses its decoder record, the second
    // has a bad stts child length. The third must remain independent.
    movie.tracks[0].mdia.minf.stbl.stsd.entries.push(other);
    for id in [2, 3] {
        let mut track = movie.tracks[0].clone();
        track.tkhd.track_id = id;
        movie.tracks.push(track);
    }
    let bytes = movie.encode_to_bytes().unwrap();
    let intact = MovieInventory::read(bytes.clone()).unwrap();
    assert_eq!(intact.movie, movie);
    assert_eq!(intact.tracks.len(), 3);
    for (index, item) in intact.tracks.iter().enumerate() {
        assert_eq!(item.movie_index, Some(index));
        assert_eq!(&bytes[item.range.start + 4..item.range.start + 8], b"trak");
        let stsd = item.stsd_range.as_ref().unwrap();
        assert!(item.range.start < stsd.start && stsd.end <= item.range.end);
        assert_eq!(&bytes[stsd.start + 4..stsd.start + 8], b"stsd");
        assert_eq!(
            u32::from_be_bytes(bytes[stsd.start..stsd.start + 4].try_into().unwrap()) as usize,
            stsd.len()
        );
        assert_eq!(item.entries.len(), 2);
        assert_eq!(item.entries[0].range.start, stsd.start + 16);
        assert_eq!(item.entries[1].range.end, stsd.end);
        assert_eq!(
            &bytes[item.entries[0].range.start + 4..item.entries[0].range.start + 8],
            b"avc1"
        );
    }
    let mut bytes = bytes.to_vec();
    let field = |range: std::ops::Range<usize>, fourcc: &[u8]| {
        range.start
            + bytes[range.clone()]
                .windows(4)
                .position(|v| v == fourcc)
                .unwrap()
    };
    let config = field(intact.tracks[0].entries[0].range.clone(), b"avcC");
    let table = field(intact.tracks[1].range.clone(), b"stts");
    // Bound the last track's description table to the first entry. The
    // remaining bytes start with an illegal child size and must not become
    // a recoverable slot, a rejected track, or a header in the syntax tree.
    let last_track = &intact.tracks[2];
    let count = last_track.stsd_range.as_ref().unwrap().start + 12;
    let extension = last_track.entries[1].range.clone();
    bytes[count..count + 4].copy_from_slice(&1u32.to_be_bytes());
    bytes[extension.start..extension.start + 4].fill(0);
    movie.tracks[2].mdia.minf.stbl.stsd.entries.truncate(1);
    assert_eq!(MovieBox::decode_exact(bytes.as_slice()).unwrap(), movie);
    bytes[config..config + 4].copy_from_slice(b"xxxx");
    bytes[table - 4..table].copy_from_slice(&u32::MAX.to_be_bytes());
    let bytes = Bytes::from(bytes);
    assert!(matches!(
        MovieBox::decode_exact(bytes.clone()),
        Err(Mp4FormatError::MissingRequiredBox {
            child: FourCC::AVCC,
            ..
        })
    ));
    let inventory = MovieInventory::read(bytes.clone()).unwrap();
    let report = MovieInventory::inspect(bytes.clone());
    let traced = report.parsed.unwrap();
    assert_eq!(traced.movie, inventory.movie);
    for (traced, normal) in traced.tracks.iter().zip(&inventory.tracks) {
        assert_eq!(traced.range, normal.range);
        assert_eq!(traced.stsd_range, normal.stsd_range);
    }
    assert!(traced.tracks[0].entries[0].error.is_some());
    assert!(traced.tracks[1].error.is_some());
    for recovered in [&inventory, &traced] {
        assert_eq!(recovered.tracks[2].entries.len(), 1);
        assert!(recovered.tracks[2].error.is_none());
    }
    let wire_codec::BitHit::Node(tail) = report
        .tree
        .node_at_bit(wire_codec::BitPos::from_byte(extension.start))
    else {
        panic!("missing opaque stsd extension")
    };
    assert!(report.tree.coverage_map().is_opaque(tail));
    assert_eq!(report.tree.nodes[tail.index()].span.byte_range(), extension);
    let last = report
        .tree
        .nodes
        .iter()
        .rfind(|n| n.name() == "track_id")
        .unwrap();
    assert_eq!(last.value, SyntaxValue::UInt(3));
    assert!(
        traced.tracks[2]
            .range
            .contains(&last.span.byte_range().start)
    );
    assert_eq!(
        report.tree.node_at_bit(last.span.start),
        wire_codec::BitHit::Node(last.id)
    );
    assert_eq!(inventory.tracks.len(), 3);
    let first = &inventory.tracks[0];
    assert!(matches!(
        first.entries[0].error,
        Some(Mp4FormatError::MissingRequiredBox {
            child: FourCC::AVCC,
            ..
        })
    ));
    assert_eq!(first.stsd_range, intact.tracks[0].stsd_range);
    assert_eq!(first.entries[0].range, intact.tracks[0].entries[0].range);
    assert!(first.entries[1].error.is_none());
    let entries = &inventory.movie.tracks[0].mdia.minf.stbl.stsd.entries;
    let SampleEntry::Unknown { payload, .. } = &entries[0] else {
        panic!("damaged slot")
    };
    assert_eq!(
        payload,
        &bytes[first.entries[0].range.start + 8..first.entries[0].range.end]
    );
    assert_eq!(entries[1], movie.tracks[0].mdia.minf.stbl.stsd.entries[1]);
    let second = &inventory.tracks[1];
    assert_eq!(second.header.as_ref().unwrap().track_id, 2);
    assert_eq!(
        second.handler.as_ref().unwrap().handler_type,
        HandlerType::Video
    );
    assert_eq!(
        second.media_header.as_ref().unwrap().timescale.get(),
        30_000
    );
    assert!(matches!(
        second.error,
        Some(Mp4FormatError::BoxTruncated {
            box_type: FourCC::STTS,
            ..
        })
    ));
    assert!(second.movie_index.is_none());
    assert_eq!(inventory.tracks[2].movie_index, Some(1));
    assert_eq!(inventory.movie.tracks[1], movie.tracks[2]);
}

#[test]
fn bmff_header_and_segment_index_cite_the_eighth_edition() {
    use wire_codec::RefRole;
    let header = b"\0\0\0\x08free";
    let report = BoxHeader::inspect_slice(header);
    assert_eq!(
        report.parsed.unwrap(),
        BoxHeader::decode_exact(&header[..]).unwrap()
    );
    assert!(
        report
            .tree
            .root()
            .unwrap()
            .semantics()
            .refs()
            .any(|r| r.spec == &media_standards::ISO_14496_12_2026
                && r.role == RefRole::Informative
                && r.clause == Some("3.1.3"))
    );

    // v0 sidx with reference_ID 1, 1000 ticks/s and a 100-byte media reference.
    let raw = [
        0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 3, 232, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 100, 0,
        0, 3, 232, 0x90, 0, 0, 0,
    ];
    let report = SegmentIndexBox::inspect_slice(&raw);
    let index = report.parsed.unwrap();
    assert_eq!(index, SegmentIndexBox::decode_exact(&raw[..]).unwrap());
    assert_eq!(index.timescale, 1_000);
    assert_eq!(index.encode_to_bytes().unwrap().as_ref(), raw);
    let field = report.tree.find_by_path("timescale").unwrap();
    assert_eq!(field.span.byte_range(), 8..12);
    assert_eq!(field.value, SyntaxValue::UInt(1_000));
    assert_eq!(
        report.tree.node_at_bit(field.span.start),
        wire_codec::BitHit::Node(field.id)
    );
    assert!(
        field
            .semantics()
            .refs()
            .any(|r| r.spec == &media_standards::ISO_14496_12_2026
                && r.role == RefRole::Syntax
                && r.clause == Some("8.14.3.2"))
    );
}

#[test]
fn user_boxes_cannot_use_the_iso_fourcc_mapping() {
    let wire = b"\0\0\0\x18uuidfree\0\x11\0\x10\x80\0\0\xaa\0\x38\x9b\x71";
    let report = BoxHeader::inspect_slice(wire);
    let uuid = report.tree.find_by_path("user_type").unwrap();
    assert_eq!(uuid.span.byte_range(), 8..24);
    assert_eq!(uuid.status, wire_codec::NodeStatus::Invalid);
    let mut buf = bytes::BytesMut::from(&b"pre"[..]);
    let header = BoxHeader {
        box_type: FourCC::UUID,
        user_type: Some(wire[8..].try_into().unwrap()),
        payload_size: Some(0),
        header_size: 24,
    };
    for error in [
        report.parsed.unwrap_err(),
        BoxHeader::decode_exact(&wire[..]).unwrap_err(),
        BoxHeader::read_from_reader(&mut Cursor::new(wire)).unwrap_err(),
        header
            .encode(&mut wire_codec::ByteWriter::new(&mut buf))
            .unwrap_err(),
    ] {
        assert!(matches!(
            error,
            Mp4FormatError::InvalidField {
                box_type: FourCC::UUID,
                field: "user_type",
                ..
            }
        ));
    }
    assert_eq!(buf.as_ref(), b"pre");
    let mut valid = *wire;
    valid[23] ^= 1;
    let checked = BoxHeader::decode_exact(&valid[..]).unwrap();
    assert_eq!(checked.encode_to_bytes().unwrap().as_ref(), valid);
}

#[test]
fn zero_size_extends_to_eof_only_at_the_top_level() {
    let bytes = b"\0\0\0\0freeabc";
    let report = Mp4Box::inspect_slice(bytes);
    assert_eq!(
        report.parsed.unwrap(),
        Mp4Box::decode_exact(&bytes[..]).unwrap()
    );
    assert_eq!(
        report.tree.root().unwrap().span.byte_range(),
        0..bytes.len()
    );
    let nested = MovieBox::inspect_slice(bytes);
    for err in [
        nested.parsed.unwrap_err(),
        MovieBox::decode_exact(&bytes[..]).unwrap_err(),
        parse_child_boxes(Bytes::from_static(bytes)).unwrap_err(),
    ] {
        assert!(matches!(err, Mp4FormatError::OpenEndedChild));
    }
    let size = nested
        .tree
        .nodes
        .iter()
        .find(|n| n.name() == "size")
        .unwrap();
    assert_eq!(size.span.byte_range(), 0..4);
    assert_eq!(size.status, wire_codec::NodeStatus::Invalid);
    assert_eq!(size.value, SyntaxValue::UInt(0));
}

#[test]
fn inspect_box_header_and_ftyp_syntax_trees() {
    // 1. Compact, largesize, and uuid BoxHeader inspection
    let uuid = [0xAAu8; 16];
    let uuid_hdr = BoxHeader {
        box_type: FourCC::UUID,
        user_type: Some(uuid),
        header_size: 32,
        payload_size: Some(64),
    };
    let rep = BoxHeader::inspect_bytes(uuid_hdr.encode_to_bytes().unwrap());
    assert!(rep.is_ok());
    assert!(rep.tree.diagnostics.is_empty());
    let computed_node = rep
        .tree
        .nodes
        .iter()
        .find(|n| n.name() == "computed_payload_size")
        .unwrap();
    assert_eq!(computed_node.value, SyntaxValue::UInt(64));
    assert_eq!(computed_node.span.effective_bits, 0);
    assert_eq!(computed_node.desc.unit, Some("bytes"));
    assert_eq!(
        computed_node.semantics().sources().next(),
        Some((
            wire_codec::RefOrigin::Schema,
            &media_standards::ISO_14496_12_2026
                .reference(wire_codec::RefRole::Syntax, Some("4.2.2"))
        ))
    );

    // 2. FileTypeBox inspection & FourCC DisplayHint
    let ftyp = FileTypeBox {
        major_brand: FourCC::ISOM,
        minor_version: 512,
        compatible_brands: vec![FourCC::ISOM, FourCC::ISO2, FourCC::MP41],
    };
    let ftyp_rep = FileTypeBox::inspect_bytes(ftyp.encode_to_bytes().unwrap());
    assert!(ftyp_rep.is_ok());
    let major_node = ftyp_rep
        .tree
        .nodes
        .iter()
        .find(|n| n.name() == "major_brand")
        .unwrap();
    assert_eq!(major_node.display_hint(), DisplayHint::FourCc);
    assert_eq!(
        major_node
            .value
            .format_with_hint(major_node.display_hint(), major_node.span.effective_bits),
        "'isom' (0x69736f6d)"
    );
    let compat_count = ftyp_rep
        .tree
        .nodes
        .iter()
        .filter(|n| n.name() == "compatible_brands")
        .count();
    assert_eq!(compat_count, 3);
}

#[test]
fn iso_audio_v1_and_quicktime_v1_use_the_enclosing_stsd_version() {
    // An ISO v1 entry starts its child boxes immediately after the base fields.
    // QuickTime v1 has four additional words occupying exactly the size of srat.
    let mut iso = b"\x01\0\0\0\0\0\0\x01\0\0\0\x3fmp4a".to_vec();
    iso.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 1, 0, 1, 0, 0, 0, 0, 0, 0]);
    iso.extend_from_slice(&[0, 2, 0, 16, 0, 0, 0, 0, 0, 1, 0, 0]);
    iso.extend_from_slice(b"\0\0\0\x10srat\0\0\0\0\0\x01\x77\0");
    let esds =
        EsdsBox::from_aac_audio_specific_config(1, Bytes::from_static(&[0x10, 0x10]), 160_000);
    iso.extend_from_slice(&encode_box(FourCC::ESDS, &esds).unwrap());
    let entry_size = (iso.len() as u32 - 8).to_be_bytes();
    iso[8..12].copy_from_slice(&entry_size);

    let parsed = SampleDescriptionBox::decode_exact(&iso[..]).unwrap();
    let report = SampleDescriptionBox::inspect_slice(&iso);
    assert_eq!(report.parsed.unwrap(), parsed);
    let SampleEntry::Mp4a { audio, .. } = &parsed.entries[0] else {
        panic!("expected mp4a")
    };
    assert_eq!(audio.sample_rate_hz, 96_000);
    let path = "entries[0].box_payload.child_box[0].box_payload.srat.sampling_rate";
    let node = report.tree.find_by_path(path).unwrap();
    assert_eq!(node.value, SyntaxValue::UInt(96_000));
    assert_eq!(node.span.byte_range(), 56..60);
    // Legacy srat-before-esds is accepted. Re-emit the codec child first (§12.2.3.1).
    let mut ordered = iso.clone();
    ordered[44..].rotate_left(16);
    assert_eq!(parsed.encode_to_bytes().unwrap().as_ref(), ordered);

    let mut qt = iso.clone();
    qt[0] = 0;
    qt[40..42].copy_from_slice(&48_000u16.to_be_bytes());
    qt[44..60].copy_from_slice(&[0, 0, 4, 0, 0, 0, 0, 2, 0, 0, 0, 4, 0, 0, 0, 2]);
    let report = SampleDescriptionBox::inspect_slice(&qt);
    let parsed = report.parsed.unwrap();
    assert_eq!(SampleDescriptionBox::decode_exact(&qt[..]).unwrap(), parsed);
    let SampleEntry::Mp4a { audio, .. } = &parsed.entries[0] else {
        panic!("expected mp4a")
    };
    assert_eq!(audio.sample_rate_hz, 48_000);
    let ext = report
        .tree
        .find_by_path("entries[0].box_payload.audio.qt_v1_ext")
        .unwrap();
    assert_eq!(ext.span.byte_range(), 44..60);
    assert!(
        ext.semantics()
            .refs()
            .map(|r| r.spec)
            .eq([&media_standards::QT_SOUND_V1])
    );
    assert!(report.tree.find_by_path(path).is_none());
    assert_eq!(parsed.encode_to_bytes().unwrap().as_ref(), qt);

    // v0 may document the rate with srat when the codec has its own clock.
    let mut v0 = ordered.clone();
    v0[0] = 0;
    v0[25] = 0;
    v0[40..42].copy_from_slice(&48_000u16.to_be_bytes());
    let decoded = SampleDescriptionBox::decode_exact(&v0[..]).unwrap();
    assert_eq!(
        SampleDescriptionBox::inspect_slice(&v0).parsed.unwrap(),
        decoded
    );
    assert_eq!(decoded.encode_to_bytes().unwrap().as_ref(), v0);
    let SampleEntry::Mp4a { audio, .. } = &decoded.entries[0] else {
        panic!("expected mp4a")
    };
    assert_eq!(audio.version, 0);
    assert_eq!(audio.sample_rate_fixed(), 48_000 << 16);
    assert_eq!(audio.sample_rate_hz, 96_000);
    let mut duplicate = iso.clone();
    duplicate.splice(60..60, iso[44..60].iter().copied());
    let n = (duplicate.len() as u32 - 8).to_be_bytes();
    duplicate[8..12].copy_from_slice(&n);
    assert!(SampleDescriptionBox::decode_exact(&duplicate[..]).is_err());
}

#[test]
fn high_rate_audio_never_saturates_a_16_16_field() {
    let stsd = SampleDescriptionBox {
        full_header: FullBoxHeader::default(),
        entries: vec![SampleEntry::Mp4a {
            audio: AudioSampleEntryHeader::new(2, 96_000),
            esds: EsdsBox::from_aac_audio_specific_config(
                1,
                Bytes::from_static(&[0x10, 0x10]),
                160_000,
            ),
            btrt: None,
            chnl: None,
        }],
    };
    let bytes = stsd.encode_to_bytes().unwrap();
    assert_eq!(bytes[0], 1);
    assert_eq!(&bytes[24..26], &[0, 1]);
    assert_eq!(&bytes[40..44], &[0, 1, 0, 0]);
    assert_eq!(&bytes[48..52], b"esds");
    assert_eq!(
        &bytes[bytes.len() - 16..],
        b"\0\0\0\x10srat\0\0\0\0\0\x01\x77\0"
    );
    let parsed = SampleDescriptionBox::inspect_bytes(bytes).parsed.unwrap();
    let SampleEntry::Mp4a { audio, .. } = &parsed.entries[0] else {
        panic!("expected mp4a")
    };
    assert_eq!(audio.sample_rate_hz, 96_000);
}

#[test]
fn ac3_sample_entry_preserves_exact_decoder_range_and_rejects_bad_records() {
    use wire_codec::{BitHit, BitPos};
    // An independent stsd with one AC3SampleEntry and one 11-byte dac3 box.
    let bytes = Bytes::from_static(&[
        0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 47, b'a', b'c', b'-', b'3', 0, 0, 0, 0, 0, 0, 0, 1, 0, 0,
        0, 0, 0, 0, 0, 0, 0, 2, 0, 16, 0, 0, 0, 0, 0xbb, 0x80, 0, 0, 0, 0, 0, 11, b'd', b'a', b'c',
        b'3', 0x10, 0x3d, 0xa0,
    ]);
    let stsd = SampleDescriptionBox::decode_exact(bytes.clone()).unwrap();
    assert_eq!(stsd.entries[0].format(), FourCC::AC_3);
    assert_eq!(
        stsd.entries[0].decoder_record().unwrap(),
        &bytes.slice(52..55)
    );
    assert_eq!(stsd.encode_to_bytes().unwrap(), bytes);
    let report = SampleDescriptionBox::inspect_bytes(bytes.clone());
    assert_eq!(report.parsed.unwrap(), stsd);
    let count = report.tree.find_by_path("entry_count").unwrap();
    assert_eq!(count.role(), wire_codec::FieldRole::Transient);
    assert_eq!(count.value, SyntaxValue::UInt(1));
    assert_eq!(count.span.byte_range(), 4..8);
    assert_eq!(
        count.semantics().refs().next().unwrap().citation(),
        "ISO/IEC 14496-12 §8.5.2.2"
    );
    let path = "entries[0].box_payload.child_box[0].box_payload.codec_config";
    let node = report.tree.find_by_path(path).unwrap();
    assert_eq!(node.value, SyntaxValue::BytesRange { start: 52, len: 3 });
    assert_eq!(node.span.byte_range(), 52..55);
    assert_eq!(
        report.tree.node_at_bit(BitPos::new(54, 7)),
        BitHit::Node(node.id)
    );
    for parent in &report.tree.nodes {
        let mut next = parent.span.start;
        let mut has_children = false;
        for child in report
            .tree
            .nodes
            .iter()
            .filter(|n| n.parent == Some(parent.id) && n.span.wire_bits() != 0)
        {
            has_children = true;
            assert_eq!(child.span.start, next);
            assert!(child.span.end <= parent.span.end);
            next = child.span.end;
        }
        if has_children {
            assert_eq!(parent.span.end, next);
        }
    }
    for end in 0..bytes.len() {
        let input = bytes.slice(..end);
        let mut plain = ByteReader::from_bytes(input.clone());
        let error = SampleDescriptionBox::decode(&mut plain).unwrap_err();
        let (inspected, tail) = SampleDescriptionBox::inspect_prefix(input);
        assert_eq!(plain.remaining(), tail.len());
        assert_eq!(
            std::mem::discriminant(&error),
            std::mem::discriminant(&inspected.parsed.unwrap_err())
        );
    }
    let mut short = bytes.slice(..54).to_vec();
    short[11] -= 1;
    short[47] -= 1;
    let report = SampleDescriptionBox::inspect_bytes(Bytes::from(short));
    assert!(matches!(report.parsed, Err(Mp4FormatError::Wire(_))));
    let short_node = report.tree.find_by_path(path).unwrap();
    assert_eq!(short_node.status, NodeStatus::Truncated);
    assert_eq!(short_node.span.byte_range(), 52..54);
    assert!(
        report
            .tree
            .diagnostics
            .iter()
            .any(|d| d.node_id == short_node.id && d.span == short_node.span)
    );
    let mut missing = bytes.slice(..44).to_vec();
    missing[11] = 36;
    assert!(matches!(
        SampleDescriptionBox::decode_exact(Bytes::from(missing)),
        Err(Mp4FormatError::MissingRequiredBox {
            parent: FourCC::AC_3,
            child: FourCC::DAC3
        })
    ));
    let mut duplicate = bytes.to_vec();
    duplicate.extend_from_slice(&bytes[44..]);
    duplicate[11] += 11;
    assert!(matches!(
        SampleDescriptionBox::decode_exact(Bytes::from(duplicate)),
        Err(Mp4FormatError::InvalidField {
            box_type: FourCC::AC_3,
            ..
        })
    ));
    let mut invalid = stsd;
    let SampleEntry::Ac3 { dac3, .. } = &mut invalid.entries[0] else {
        unreachable!()
    };
    *dac3 = Bytes::from_static(&[0, 0, 0, 0]);
    let mut buf = bytes::BytesMut::from(&b"unchanged"[..]);
    assert!(matches!(
        invalid.encode(&mut ByteWriter::new(&mut buf)),
        Err(Mp4FormatError::InvalidField {
            box_type: FourCC::DAC3,
            ..
        })
    ));
    assert_eq!(&buf[..], b"unchanged");
}

#[test]
fn mpeg_audio_esds_has_no_implicit_layer_or_specific_info() {
    use wire_codec::{BitHit, BitPos};
    for (oti, object_type, label) in [
        (0x6b, ObjectTypeIndication::Mpeg1Audio, "Mpeg1Audio"),
        (0x69, ObjectTypeIndication::Mpeg2Audio, "Mpeg2Audio"),
    ] {
        let data = Bytes::from(vec![
            0, 0, 0, 0, 3, 21, 0, 0, 0, 4, 13, oti, 0x15, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 6, 1, 2,
        ]);
        let esds = EsdsBox::from_mpeg_audio(object_type, 0).unwrap();
        assert_eq!(esds.encode_to_bytes().unwrap(), data);
        assert_eq!(EsdsBox::decode_exact(data.clone()).unwrap(), esds);
        let report = EsdsBox::inspect_bytes(data);
        assert_eq!(report.parsed.unwrap(), esds);
        let field = report
            .tree
            .find_by_path("es_descriptor.sub_descriptor[0].decoder_config.object_type_indication")
            .unwrap();
        assert_eq!(field.span.byte_range(), 11..12);
        assert_eq!(field.meaning.as_deref(), Some(label));
        assert_eq!(
            report.tree.node_at_bit(BitPos::from_byte(11)),
            BitHit::Node(field.id)
        );
        assert!(
            esds.es_descriptor
                .decoder_config
                .unwrap()
                .decoder_specific_info
                .is_none()
        );
    }
}

#[test]
fn inspect_esds_descriptors_and_labels() {
    let asc = Bytes::from_static(&[0x11, 0x90]);
    let esds = EsdsBox::from_aac_audio_specific_config(2, asc.clone(), 128_000);
    let wire = esds.encode_to_bytes().unwrap();

    let rep = EsdsBox::inspect_bytes(wire);
    assert!(rep.is_ok());
    assert!(rep.tree.diagnostics.is_empty());
    let length = rep.tree.find_by_path("descriptor_size").unwrap();
    assert_eq!(length.span.effective_bits, 0);
    assert_eq!(
        length
            .semantics()
            .sources()
            .map(|(origin, r)| (origin, r.spec))
            .collect::<Vec<_>>(),
        [
            (
                wire_codec::RefOrigin::Field,
                &media_standards::ISO_14496_1_2010
            ),
            (
                wire_codec::RefOrigin::Schema,
                &media_standards::ISO_14496_14_2020
            ),
        ]
    );

    let oti_node = rep
        .tree
        .nodes
        .iter()
        .find(|n| n.name() == "object_type_indication")
        .unwrap();
    assert_eq!(oti_node.meaning.as_deref(), Some("Mpeg4Audio"));
    assert_eq!(oti_node.value_info().unwrap().label, "Mpeg4Audio");

    let st_node = rep
        .tree
        .nodes
        .iter()
        .find(|n| n.name() == "stream_type")
        .unwrap();
    assert_eq!(st_node.meaning.as_deref(), Some("AudioStream"));
    assert_eq!(st_node.value_info().unwrap().label, "AudioStream");

    let dsi_node = rep
        .tree
        .nodes
        .iter()
        .find(|n| n.name() == "decoder_specific_info")
        .unwrap();
    assert_eq!(
        dsi_node.value,
        SyntaxValue::BytesRange {
            start: dsi_node.span.start.byte,
            len: 2
        }
    );
}

#[test]
fn inspect_full_multi_track_moov_syntax_tree() {
    let avc_entry = SampleEntry::Avc {
        kind: AvcSampleEntryKind::Avc1,
        visual: VisualSampleEntryHeader::new(1280, 720),
        avcc: Bytes::from_static(&[1, 100, 0, 31, 0xff]),
        pasp: Some(PixelAspectRatioBox {
            h_spacing: 1,
            v_spacing: 1,
        }),
        btrt: Some(BitRateBox {
            buffer_size_db: 1024,
            max_bitrate: 2_000_000,
            avg_bitrate: 1_500_000,
        }),
        visual_ext: VisualSampleExtensions::default(),
    };
    let aac_entry = SampleEntry::Mp4a {
        audio: AudioSampleEntryHeader::new(2, 48_000),
        esds: EsdsBox::from_aac_audio_specific_config(
            2,
            Bytes::from_static(&[0x11, 0x90]),
            128_000,
        ),
        btrt: None,
        chnl: None,
    };

    let moov = MovieBox {
        mvhd: MovieHeaderBox {
            duration: 2000,
            next_track_id: 3,
            ..Default::default()
        },
        tracks: vec![
            TrackBox {
                tkhd: TrackHeaderBox::default_video(1, 1280, 720, 2000),
                tref: None,
                trgr: None,
                edts: Some(EditBox {
                    elst: Some(EditListBox {
                        full_header: FullBoxHeader::new(0, 0),
                        entries: vec![EditListEntry {
                            segment_duration: 2000,
                            media_time: 100,
                            media_rate_integer: 1,
                            media_rate_fraction: 0,
                        }],
                    }),
                }),
                mdia: MediaBox {
                    mdhd: MediaHeaderBox {
                        timescale: NonZeroU32::new(30_000).unwrap(),
                        duration: 60_000,
                        ..Default::default()
                    },
                    hdlr: HandlerBox::video("VideoHandler"),
                    minf: MediaInformationBox {
                        media_header: None,
                        dinf: None,
                        stbl: SampleTableBox {
                            stsd: SampleDescriptionBox {
                                full_header: FullBoxHeader::new(0, 0),
                                entries: vec![avc_entry],
                            },
                            stts: TimeToSampleBox {
                                full_header: FullBoxHeader::new(0, 0),
                                entries: vec![SttsEntry {
                                    sample_count: 2,
                                    sample_delta: 1000,
                                }],
                            },
                            ctts: Some(CompositionOffsetBox {
                                full_header: FullBoxHeader::new(1, 0),
                                entries: CttsEntries::V1(vec![CttsEntryV1 {
                                    sample_count: 1,
                                    sample_offset: -1500,
                                }]),
                            }),
                            stsc: SampleToChunkBox {
                                full_header: FullBoxHeader::new(0, 0),
                                entries: vec![StscEntry {
                                    first_chunk: NonZeroU32::new(1).unwrap(),
                                    samples_per_chunk: 2,
                                    sample_description_index: NonZeroU32::new(1).unwrap(),
                                }],
                            },
                            stsz: SampleSizeBox {
                                full_header: FullBoxHeader::new(0, 0),
                                mode: SampleSizeMode::Variable(vec![200, 100]),
                            },
                            stco: ChunkOffsetBox {
                                full_header: FullBoxHeader::new(0, 0),
                                offsets: vec![512],
                            },
                            stss: Some(SyncSampleBox {
                                full_header: FullBoxHeader::new(0, 0),
                                sample_numbers: vec![NonZeroU32::new(1).unwrap()],
                            }),
                            sdtp: None,
                            sbgp: Vec::new(),
                            sgpd: Vec::new(),
                            saiz: Vec::new(),
                            saio: Vec::new(),
                            senc: None,
                        },
                    },
                },
                udta: None,
                meta: None,
            },
            TrackBox {
                tkhd: TrackHeaderBox::default_audio(2, 2000),
                tref: None,
                trgr: None,
                edts: None,
                mdia: MediaBox {
                    mdhd: MediaHeaderBox {
                        timescale: NonZeroU32::new(48_000).unwrap(),
                        duration: 96_000,
                        ..Default::default()
                    },
                    hdlr: HandlerBox::audio("SoundHandler"),
                    minf: MediaInformationBox {
                        media_header: None,
                        dinf: None,
                        stbl: SampleTableBox {
                            stsd: SampleDescriptionBox {
                                full_header: FullBoxHeader::new(0, 0),
                                entries: vec![aac_entry],
                            },
                            stts: TimeToSampleBox {
                                full_header: FullBoxHeader::new(0, 0),
                                entries: vec![SttsEntry {
                                    sample_count: 1,
                                    sample_delta: 1024,
                                }],
                            },
                            ctts: None,
                            stsc: SampleToChunkBox {
                                full_header: FullBoxHeader::new(0, 0),
                                entries: vec![StscEntry {
                                    first_chunk: NonZeroU32::new(1).unwrap(),
                                    samples_per_chunk: 1,
                                    sample_description_index: NonZeroU32::new(1).unwrap(),
                                }],
                            },
                            stsz: SampleSizeBox {
                                full_header: FullBoxHeader::new(0, 0),
                                mode: SampleSizeMode::Uniform {
                                    sample_size: NonZeroU32::new(64).unwrap(),
                                    sample_count: 1,
                                },
                            },
                            stco: ChunkOffsetBox {
                                full_header: FullBoxHeader::new(0, 0),
                                offsets: vec![0x1_0000_0000],
                            },
                            stss: None,
                            sdtp: None,
                            sbgp: Vec::new(),
                            sgpd: Vec::new(),
                            saiz: Vec::new(),
                            saio: Vec::new(),
                            senc: None,
                        },
                    },
                },
                udta: None,
                meta: None,
            },
        ],
        mvex: None,
        udta: None,
        meta: None,
        pssh: Vec::new(),
    };

    let moov_bytes = moov.encode_to_bytes().unwrap();
    let rep = MovieBox::inspect_bytes(moov_bytes.clone());
    assert!(rep.is_ok());
    assert!(rep.tree.diagnostics.is_empty());

    // All recorded byte spans lie within the moov payload
    for node in &rep.tree.nodes {
        let r = node.span.byte_range();
        assert!(
            r.end <= moov_bytes.len(),
            "node {} span {:?} exceeds {}",
            node.name(),
            r,
            moov_bytes.len()
        );
    }

    // Track box scope labels, language annotation, handler InspectLabel, ctts signed negative offset
    assert!(
        rep.tree
            .nodes
            .iter()
            .any(|n| n.name() == "child_box" && n.meaning.as_deref() == Some("trak"))
    );
    assert!(
        rep.tree
            .nodes
            .iter()
            .any(|n| n.name() == "language" && n.value == SyntaxValue::Text("und".into()))
    );
    let hdlr_labels: Vec<_> = rep
        .tree
        .nodes
        .iter()
        .filter(|n| n.name() == "handler_type")
        .filter_map(|n| n.meaning.as_deref())
        .collect();
    assert_eq!(hdlr_labels, vec!["Video", "Audio"]);

    assert!(
        rep.tree
            .nodes
            .iter()
            .any(|n| n.name() == "sample_offset" && n.value == SyntaxValue::Int(-1500))
    );
    assert!(rep.tree.nodes.iter().any(|n| n.name() == "esds"));
}

#[test]
fn inspect_partial_tree_recovery_and_invalid_diagnostics() {
    // 1. mvhd with timescale == 0 triggers InvalidField and marks node Invalid
    let mut bad_mvhd = MovieHeaderBox::default()
        .encode_to_bytes()
        .unwrap()
        .to_vec();
    bad_mvhd[12..16].copy_from_slice(&0u32.to_be_bytes());
    let bad_rep = MovieHeaderBox::inspect_bytes(Bytes::from(bad_mvhd));
    assert!(matches!(
        bad_rep.parsed,
        Err(Mp4FormatError::InvalidField {
            box_type: FourCC::MVHD,
            field: "timescale",
            ..
        })
    ));
    let ts_node = bad_rep
        .tree
        .nodes
        .iter()
        .find(|n| n.name() == "timescale")
        .unwrap();
    assert_eq!(ts_node.status, NodeStatus::Invalid);
    assert!(!bad_rep.tree.diagnostics.is_empty());

    // 2. Truncated stts records partial tree & BoxTruncated error
    let valid_stts = TimeToSampleBox {
        full_header: FullBoxHeader::new(0, 0),
        entries: vec![SttsEntry {
            sample_count: 10,
            sample_delta: 3000,
        }],
    }
    .encode_to_bytes()
    .unwrap();
    let truncated_stts = valid_stts.slice(..valid_stts.len() - 3);
    let trunc_rep = TimeToSampleBox::inspect_bytes(truncated_stts);
    assert!(matches!(
        trunc_rep.parsed,
        Err(Mp4FormatError::BoxTruncated {
            box_type: FourCC::STTS,
            ..
        })
    ));
    assert!(
        trunc_rep
            .tree
            .nodes
            .iter()
            .any(|n| n.name() == "entry_count" && n.value == SyntaxValue::UInt(1))
    );
}

#[test]
fn fragment_sample_flags_mvex_and_moof_roundtrip_and_inspect() {
    // 1. SampleFlags bitfield roundtrip & WireInspect
    let key = SampleFlags::keyframe();
    assert!(key.is_sync());
    assert_eq!(SampleFlags::from_raw(key.to_raw()), key);

    let non_sync = SampleFlags {
        is_leading: 1,
        sample_depends_on: 1,
        sample_is_depended_on: 2,
        sample_has_redundancy: 1,
        sample_padding_value: 3,
        sample_is_non_sync_sample: true,
        sample_degradation_priority: 0x1234,
    };
    let raw_non_sync = non_sync.to_raw();
    assert_eq!(SampleFlags::from_raw(raw_non_sync), non_sync);
    assert!(!non_sync.is_sync());
    let flags_rep = SampleFlags::inspect_bytes(non_sync.encode_to_bytes().unwrap());
    assert!(flags_rep.is_ok());
    assert_eq!(flags_rep.parsed.unwrap(), non_sync);
    assert!(
        flags_rep
            .tree
            .nodes
            .iter()
            .any(|n| n.name() == "sample_is_non_sync_sample" && n.value == SyntaxValue::Bool(true))
    );

    // 2. mvex (mehd + trex) inside moov
    let mvex = MovieExtendsBox {
        mehd: Some(MovieExtendsHeaderBox {
            full_header: FullBoxHeader::new(1, 0),
            fragment_duration: 180_000,
        }),
        trexs: vec![TrackExtendsBox {
            full_header: FullBoxHeader::new(0, 0),
            track_id: 1,
            default_sample_description_index: 1,
            default_sample_duration: 3000,
            default_sample_size: 512,
            default_sample_flags: SampleFlags::non_sync(),
        }],
        leva: None,
        treps: Vec::new(),
    };
    let mvex_wire = mvex.encode_to_bytes().unwrap();
    assert_eq!(MovieExtendsBox::decode_exact(mvex_wire).unwrap(), mvex);
    assert_eq!(
        mvex.trex_for_track(1).unwrap().default_sample_duration,
        3000
    );

    // 3. moof -> mfhd + traf(tfhd + tfdt + trun v0 & v1)
    let tfhd = TrackFragmentHeaderBox {
        full_header: FullBoxHeader::new(
            0,
            TfhdFlags::DEFAULT_BASE_IS_MOOF
                | TfhdFlags::SAMPLE_DESCRIPTION_INDEX_PRESENT
                | TfhdFlags::DEFAULT_SAMPLE_DURATION_PRESENT
                | TfhdFlags::DEFAULT_SAMPLE_SIZE_PRESENT
                | TfhdFlags::DEFAULT_SAMPLE_FLAGS_PRESENT,
        ),
        track_id: 1,
        base_data_offset: None,
        sample_description_index: Some(1),
        default_sample_duration: Some(3000),
        default_sample_size: Some(128),
        default_sample_flags: Some(SampleFlags::non_sync()),
    };
    assert!(tfhd.default_base_is_moof());
    assert!(!tfhd.duration_is_empty());

    let tfdt = TrackFragmentDecodeTimeBox {
        full_header: FullBoxHeader::new(1, 0),
        base_media_decode_time: 0x0001_0000_0000u64,
    };

    let trun_v1 = TrackRunBox {
        full_header: FullBoxHeader::new(
            1,
            TrunFlags::DATA_OFFSET_PRESENT
                | TrunFlags::SAMPLE_DURATION_PRESENT
                | TrunFlags::SAMPLE_SIZE_PRESENT
                | TrunFlags::SAMPLE_FLAGS_PRESENT
                | TrunFlags::SAMPLE_COMPOSITION_TIME_OFFSETS_PRESENT,
        ),
        sample_count: 2,
        data_offset: Some(256),
        first_sample_flags: None,
        samples: vec![
            TrunSample {
                duration: Some(3000),
                size: Some(400),
                flags: Some(SampleFlags::keyframe()),
                composition_time_offset: Some(1500),
            },
            TrunSample {
                duration: Some(3000),
                size: Some(200),
                flags: Some(SampleFlags::non_sync()),
                composition_time_offset: Some(-1500),
            },
        ],
    };

    // Also verify zero-per-sample-field trun uses only count * 0 bytes
    let trun_empty_samples = TrackRunBox {
        full_header: FullBoxHeader::new(0, TrunFlags::DATA_OFFSET_PRESENT),
        sample_count: 3,
        data_offset: Some(512),
        first_sample_flags: None,
        samples: Vec::new(),
    };
    let decoded_empty =
        TrackRunBox::decode_exact(trun_empty_samples.encode_to_bytes().unwrap()).unwrap();
    assert_eq!(decoded_empty.samples.len(), 3);
    assert_eq!(decoded_empty.sample_count, 3);

    let moof = MovieFragmentBox {
        mfhd: MovieFragmentHeaderBox {
            full_header: FullBoxHeader::new(0, 0),
            sequence_number: 7,
        },
        pssh: Vec::new(),
        trafs: vec![TrackFragmentBox {
            tfhd,
            tfdt: Some(tfdt),
            truns: vec![trun_v1],
            sdtp: None,
            sbgp: Vec::new(),
            sgpd: Vec::new(),
            saiz: Vec::new(),
            saio: Vec::new(),
            senc: None,
        }],
    };
    let moof_bytes = moof.encode_to_bytes().unwrap();
    let moof_rep = MovieFragmentBox::inspect_bytes(moof_bytes.clone());
    assert!(moof_rep.is_ok());
    assert!(moof_rep.tree.diagnostics.is_empty());
    assert_eq!(moof_rep.parsed.unwrap(), moof);
    assert!(
        moof_rep
            .tree
            .nodes
            .iter()
            .any(|n| n.name() == "sequence_number" && n.value == SyntaxValue::UInt(7))
    );
    assert!(
        moof_rep
            .tree
            .nodes
            .iter()
            .any(|n| n.name() == "base_media_decode_time"
                && n.value == SyntaxValue::UInt(0x0001_0000_0000))
    );
    assert!(
        moof_rep
            .tree
            .nodes
            .iter()
            .any(|n| n.name() == "composition_time_offset" && n.value == SyntaxValue::Int(-1500))
    );
}

#[test]
fn box_type_catalog_and_iso_core_boxes_roundtrip() {
    assert_eq!(BoxType::from_fourcc(FourCC::VMHD), BoxType::Vmhd);
    assert_eq!(BoxType::Vmhd.fourcc(), FourCC::VMHD);
    assert_eq!(BoxType::Emsg.meta().spec, BoxSpec::Iso23009_1);
    assert!(BoxType::Moov.meta().is_container);
    assert!(BoxType::Vmhd.meta().is_full_box);

    let uuid = [0xAB; 16];
    let uuid_hdr = BoxHeader {
        box_type: FourCC::UUID,
        user_type: Some(uuid),
        header_size: 24,
        payload_size: Some(4),
    };
    assert_eq!(BoxType::from_header(&uuid_hdr), BoxType::Uuid(uuid));
    assert_eq!(
        BoxType::from_fourcc(FourCC::new(*b"zzzz")),
        BoxType::Unknown(FourCC::new(*b"zzzz"))
    );

    // Media headers
    for variant in [
        MediaHeaderVariant::Video(VideoMediaHeaderBox::default()),
        MediaHeaderVariant::Sound(SoundMediaHeaderBox {
            full_header: FullBoxHeader::new(0, 0),
            balance: -128,
        }),
        MediaHeaderVariant::Null(NullMediaHeaderBox::default()),
        MediaHeaderVariant::Subtitle(SubtitleMediaHeaderBox::default()),
        MediaHeaderVariant::Hint(HintMediaHeaderBox {
            full_header: FullBoxHeader::new(0, 0),
            max_pdu_size: 1400,
            avg_pdu_size: 900,
            max_bitrate: 1_000_000,
            avg_bitrate: 500_000,
        }),
    ] {
        let encoded = variant.encode_box_bytes().unwrap();
        assert_eq!(&encoded[4..8], variant.box_type().as_bytes());
        let children = parse_child_boxes(encoded).unwrap();
        assert_eq!(children.len(), 1);
        match variant {
            MediaHeaderVariant::Video(v) => {
                assert_eq!(
                    VideoMediaHeaderBox::inspect_bytes(children[0].payload.clone())
                        .parsed
                        .unwrap(),
                    v
                );
            }
            MediaHeaderVariant::Sound(s) => {
                assert_eq!(
                    SoundMediaHeaderBox::inspect_bytes(children[0].payload.clone())
                        .parsed
                        .unwrap(),
                    s
                );
            }
            MediaHeaderVariant::Null(n) => {
                assert_eq!(
                    NullMediaHeaderBox::inspect_bytes(children[0].payload.clone())
                        .parsed
                        .unwrap(),
                    n
                );
            }
            MediaHeaderVariant::Subtitle(s) => {
                assert_eq!(
                    SubtitleMediaHeaderBox::inspect_bytes(children[0].payload.clone())
                        .parsed
                        .unwrap(),
                    s
                );
            }
            MediaHeaderVariant::Hint(h) => {
                assert_eq!(
                    HintMediaHeaderBox::inspect_bytes(children[0].payload.clone())
                        .parsed
                        .unwrap(),
                    h
                );
            }
        }
    }

    // dinf / dref / url / urn
    let dinf = DataInformationBox {
        dref: DataReferenceBox {
            full_header: FullBoxHeader::new(0, 0),
            entries: vec![
                DataReferenceEntry::Url(DataEntryUrlBox::self_contained()),
                DataReferenceEntry::Url(DataEntryUrlBox {
                    full_header: FullBoxHeader::new(0, 0),
                    location: "https://example.com/media.mp4".to_owned(),
                }),
                DataReferenceEntry::Urn(DataEntryUrnBox {
                    full_header: FullBoxHeader::new(0, 0),
                    name: "urn:example".to_owned(),
                    location: "https://example.com/urn".to_owned(),
                }),
            ],
        },
    };
    let dinf_bytes = dinf.encode_to_bytes().unwrap();
    let dinf_rep = DataInformationBox::inspect_bytes(dinf_bytes);
    assert!(dinf_rep.is_ok());
    assert_eq!(dinf_rep.parsed.unwrap(), dinf);

    // tref
    let tref = TrackReferenceBox {
        references: vec![
            TrackReferenceTypeBox {
                reference_type: FourCC::CDSC,
                track_ids: vec![1, 2],
            },
            TrackReferenceTypeBox {
                reference_type: FourCC::SYNC,
                track_ids: vec![3],
            },
        ],
    };
    let tref_rep = TrackReferenceBox::inspect_bytes(tref.encode_to_bytes().unwrap());
    assert!(tref_rep.is_ok());
    assert_eq!(tref_rep.parsed.unwrap(), tref);

    // sdtp / sbgp / sgpd
    let sdtp = SampleDependencyTypeBox {
        full_header: FullBoxHeader::new(0, 0),
        samples: vec![SampleDependencyFlags(0x28), SampleDependencyFlags(0x10)],
    };
    assert_eq!(sdtp.samples[0].sample_depends_on(), 2);
    assert_eq!(
        SampleDependencyTypeBox::inspect_bytes(sdtp.encode_to_bytes().unwrap())
            .parsed
            .unwrap(),
        sdtp
    );

    let sbgp = SampleToGroupBox {
        full_header: FullBoxHeader::new(1, 0),
        grouping_type: FourCC::ROLL,
        grouping_type_parameter: Some(42),
        entries: vec![SampleToGroupEntry {
            sample_count: 10,
            group_description_index: 1,
        }],
    };
    assert_eq!(
        SampleToGroupBox::inspect_bytes(sbgp.encode_to_bytes().unwrap())
            .parsed
            .unwrap(),
        sbgp
    );

    let sgpd = SampleGroupDescriptionBox {
        full_header: FullBoxHeader::new(1, 0),
        grouping_type: FourCC::ROLL,
        default_length: Some(2),
        default_sample_description_index: None,
        entries: vec![SampleGroupDescriptionEntry {
            payload: Bytes::copy_from_slice(&(-1i16).to_be_bytes()),
        }],
    };
    assert_eq!(sgpd.entries[0].as_roll_recovery(), Some(-1));
    assert_eq!(
        SampleGroupDescriptionBox::inspect_bytes(sgpd.encode_to_bytes().unwrap())
            .parsed
            .unwrap(),
        sgpd
    );

    // free / mdat / pdin / udta / meta
    let free = FreeSpaceBox::skip(Bytes::from_static(&[0xAA; 4]));
    assert_eq!(
        FreeSpaceBox::decode_exact(free.encode_to_bytes().unwrap())
            .unwrap()
            .data,
        free.data
    );
    let mdat = MediaDataBox {
        data: Bytes::from_static(&[1, 2, 3, 4]),
    };
    assert_eq!(
        MediaDataBox::inspect_bytes(mdat.encode_to_bytes().unwrap())
            .parsed
            .unwrap(),
        mdat
    );
    let pdin = ProgressiveDownloadInfoBox {
        full_header: FullBoxHeader::new(0, 0),
        entries: vec![ProgressiveDownloadInfoEntry {
            rate: 1_500_000,
            initial_delay: 2_000,
        }],
    };
    assert_eq!(
        ProgressiveDownloadInfoBox::inspect_bytes(pdin.encode_to_bytes().unwrap())
            .parsed
            .unwrap(),
        pdin
    );
    let custom_raw = RawBox {
        header: BoxHeader {
            box_type: FourCC::CPRT,
            user_type: None,
            header_size: 8,
            payload_size: Some(4),
        },
        payload: Bytes::from_static(b"eng\0"),
    };
    let udta = UserDataBox {
        terminated: false,
        children: vec![custom_raw.clone()],
    };
    assert_eq!(
        UserDataBox::inspect_bytes(udta.encode_to_bytes().unwrap())
            .parsed
            .unwrap(),
        udta
    );
    let meta = MetaBox {
        full_header: Some(FullBoxHeader::new(0, 0)),
        hdlr: Some(HandlerBox {
            full_header: FullBoxHeader::new(0, 0),
            handler_type: HandlerType::Meta,
            name: "Metadata".to_owned(),
        }),
        children: vec![custom_raw],
    };
    let meta_rep = MetaBox::inspect_bytes(meta.encode_to_bytes().unwrap());
    assert!(meta_rep.is_ok());
    assert_eq!(meta_rep.parsed.unwrap(), meta);
}

#[test]
fn streaming_media_ext_cenc_and_mp4_box_ast_roundtrip() {
    // 1. Streaming boxes: sidx (v0 & v1), ssix, prft (v0 & v1), emsg (v0 & v1), mfra, leva, trep
    for version in [0u8, 1u8] {
        let sidx = SegmentIndexBox {
            full_header: FullBoxHeader::new(version, 0),
            reference_id: 1,
            timescale: 90_000,
            earliest_presentation_time: if version == 0 { 1000 } else { 0x1_0000_0001 },
            first_offset: if version == 0 { 64 } else { 0x1_0000_0002 },
            references: vec![SegmentIndexReference {
                reference_type: false,
                referenced_size: 4096,
                subsegment_duration: 90_000,
                starts_with_sap: true,
                sap_type: 1,
                sap_delta_time: 0,
            }],
        };
        assert_eq!(
            SegmentIndexBox::inspect_bytes(sidx.encode_to_bytes().unwrap())
                .parsed
                .unwrap(),
            sidx
        );

        let prft = ProducerReferenceTimeBox {
            full_header: FullBoxHeader::new(version, 0),
            reference_track_id: 1,
            ntp_timestamp: 0x0102_0304_0506_0708,
            media_time: if version == 0 { 90_000 } else { 0x2_0000_0000 },
        };
        assert_eq!(
            ProducerReferenceTimeBox::inspect_bytes(prft.encode_to_bytes().unwrap())
                .parsed
                .unwrap(),
            prft
        );

        let emsg = EventMessageBox {
            full_header: FullBoxHeader::new(version, 0),
            scheme_id_uri: "urn:scte:scte35:2013:bin".to_owned(),
            value: "1".to_owned(),
            timescale: 90_000,
            presentation_time: if version == 0 { 4500 } else { 0x1_0000_0000 },
            event_duration: 180_000,
            id: 99,
            message_data: Bytes::from_static(b"\xFC\x30\x00"),
        };
        assert_eq!(
            EventMessageBox::inspect_bytes(emsg.encode_to_bytes().unwrap())
                .parsed
                .unwrap(),
            emsg
        );
    }

    let ssix = SubsegmentIndexBox {
        full_header: FullBoxHeader::new(0, 0),
        subsegments: vec![Subsegment {
            ranges: vec![
                SubsegmentRange {
                    level: 1,
                    range_size: 1024,
                },
                SubsegmentRange {
                    level: 2,
                    range_size: 0,
                },
            ],
        }],
    };
    assert_eq!(
        SubsegmentIndexBox::inspect_bytes(ssix.encode_to_bytes().unwrap())
            .parsed
            .unwrap(),
        ssix
    );

    let mfra = MovieFragmentRandomAccessBox {
        tfras: vec![TrackFragmentRandomAccessBox {
            full_header: FullBoxHeader::new(1, 0),
            track_id: 1,
            length_size_of_traf_num: 1,
            length_size_of_trun_num: 0,
            length_size_of_sample_num: 2,
            entries: vec![TrackFragmentRandomAccessEntry {
                time: 0x1_0000_0000,
                moof_offset: 0x2_0000_0000,
                traf_number: 2,
                trun_number: 1,
                sample_number: 513,
            }],
        }],
        mfro: MovieFragmentRandomAccessOffsetBox {
            full_header: FullBoxHeader::new(0, 0),
            size: 0,
        },
    };
    let mfra_box_wire = encode_box(FourCC::MFRA, &mfra).unwrap();
    let parsed_mfra = MovieFragmentRandomAccessBox::inspect_bytes(mfra.encode_to_bytes().unwrap())
        .parsed
        .unwrap();
    assert_eq!(parsed_mfra.tfras, mfra.tfras);
    assert_eq!(
        parsed_mfra.mfro.size,
        u32::try_from(mfra_box_wire.len()).unwrap()
    );

    let mut invalid = mfra;
    invalid.mfro.full_header.version = 1;
    let mut prefix = bytes::BytesMut::from(&b"prefix"[..]);
    assert!(invalid.encode(&mut ByteWriter::new(&mut prefix)).is_err());
    assert_eq!(&prefix[..], b"prefix");

    let leva = LevelAssignmentBox {
        full_header: FullBoxHeader::new(0, 0),
        levels: vec![
            LevelAssignment {
                track_id: 2,
                padding_flag: false,
                kind: LevelAssignmentKind::TrackFraction,
            },
            LevelAssignment {
                track_id: 1,
                padding_flag: true,
                kind: LevelAssignmentKind::SampleGroup {
                    grouping_type: FourCC::ROLL,
                },
            },
        ],
    };
    assert_eq!(
        LevelAssignmentBox::inspect_bytes(leva.encode_to_bytes().unwrap())
            .parsed
            .unwrap(),
        leva
    );

    let trep = TrackExtensionPropertiesBox {
        full_header: FullBoxHeader::new(0, 0),
        track_id: 1,
        children: Vec::new(),
    };
    assert_eq!(
        TrackExtensionPropertiesBox::inspect_bytes(trep.encode_to_bytes().unwrap())
            .parsed
            .unwrap(),
        trep
    );

    // 2. Visual / HDR / Audio layout extensions inside SampleEntry
    let avc_with_ext = SampleEntry::Avc {
        kind: AvcSampleEntryKind::Avc1,
        visual: VisualSampleEntryHeader::new(1920, 1080),
        avcc: Bytes::from_static(&[1, 0x64, 0, 0x28, 0xFF, 0xE0, 0x00]),
        pasp: None,
        btrt: None,
        visual_ext: VisualSampleExtensions {
            colr: Some(ColourInformationBox {
                colour_type: ColourType::Nclx {
                    colour_primaries: 9,
                    transfer_characteristics: 16,
                    matrix_coefficients: 9,
                    full_range_flag: false,
                },
            }),
            clap: Some(CleanApertureBox {
                clean_aperture_width_n: 1920,
                clean_aperture_width_d: 1,
                clean_aperture_height_n: 1080,
                clean_aperture_height_d: 1,
                horiz_off_n: -16,
                horiz_off_d: 1,
                vert_off_n: -8,
                vert_off_d: 1,
            }),
            clli: Some(ContentLightLevelBox {
                max_content_light_level: 1000,
                max_pic_average_light_level: 400,
            }),
            mdcv: Some(MasteringDisplayColourVolumeBox {
                display_primaries: [(13250, 34500), (7500, 3000), (34000, 16000)],
                white_point: (15635, 16450),
                max_display_mastering_luminance: 10_000_000,
                min_display_mastering_luminance: 50,
            }),
            fiel: Some(FieldHandlingBox {
                field_count: 1,
                field_ordering: 0,
            }),
        },
    };
    let opus_with_chnl = SampleEntry::Opus {
        audio: AudioSampleEntryHeader::new(2, 48_000),
        dops: Bytes::from_static(&[0, 2, 0x01, 0x38, 0, 0, 0xBB, 0x80, 0, 0, 0]),
        btrt: None,
        chnl: Some(ChannelLayoutBox {
            full_header: FullBoxHeader::new(0, 0),
            stream_structure: 1,
            defined_layout: Some(0),
            positions: vec![
                ChannelPosition {
                    speaker_position: 0,
                    azimuth: None,
                    elevation: None,
                },
                ChannelPosition {
                    speaker_position: 126,
                    azimuth: Some(-30),
                    elevation: Some(5),
                },
            ],
            omitted_channels_map: None,
            object_count: None,
        }),
    };
    let ricc = ColourInformationBox {
        colour_type: ColourType::RestrictedIcc(Bytes::from_static(b"icc_data")),
    };
    assert_eq!(
        ColourInformationBox::inspect_bytes(ricc.encode_to_bytes().unwrap())
            .parsed
            .unwrap(),
        ricc
    );

    // 3. CENC boxes: pssh, sinf(frma, schm, schi(tenc)), saiz, saio, senc, encv/enca
    let pssh = ProtectionSystemSpecificHeaderBox {
        full_header: FullBoxHeader::new(1, 0),
        system_id: [0xED; 16],
        key_ids: vec![[0x11; 16], [0x22; 16]],
        data: Bytes::from_static(b"license-data"),
    };
    assert_eq!(
        ProtectionSystemSpecificHeaderBox::inspect_bytes(pssh.encode_to_bytes().unwrap())
            .parsed
            .unwrap(),
        pssh
    );

    let sinf = ProtectionSchemeInfoBox {
        frma: OriginalFormatBox {
            data_format: FourCC::AVC1,
        },
        schm: Some(SchemeTypeBox {
            full_header: FullBoxHeader::new(0, 1),
            scheme_type: FourCC::new(*b"cenc"),
            scheme_version: 0x0001_0000,
            scheme_uri: Some("https://drm.example".to_owned()),
        }),
        schi: Some(SchemeInformationBox {
            tenc: Some(TrackEncryptionBox {
                full_header: FullBoxHeader::new(1, 0),
                default_crypt_byte_block: 1,
                default_skip_byte_block: 9,
                default_is_protected: 1,
                default_per_sample_iv_size: 8,
                default_kid: [0x33; 16],
                default_constant_iv: None,
            }),
            children: Vec::new(),
        }),
        children: Vec::new(),
    };
    assert_eq!(
        ProtectionSchemeInfoBox::inspect_bytes(sinf.encode_to_bytes().unwrap())
            .parsed
            .unwrap(),
        sinf
    );

    let saiz = SampleAuxiliaryInformationSizesBox {
        full_header: FullBoxHeader::new(0, 1),
        aux_info_type: Some(FourCC::new(*b"cenc")),
        aux_info_type_parameter: Some(0),
        default_sample_info_size: 0,
        sample_count: 2,
        sample_info_sizes: vec![16, 22],
    };
    assert_eq!(
        SampleAuxiliaryInformationSizesBox::inspect_bytes(saiz.encode_to_bytes().unwrap())
            .parsed
            .unwrap(),
        saiz
    );

    let saio = SampleAuxiliaryInformationOffsetsBox {
        full_header: FullBoxHeader::new(1, 0),
        aux_info_type: None,
        aux_info_type_parameter: None,
        offsets: vec![0x1_0000_0100],
    };
    assert_eq!(
        SampleAuxiliaryInformationOffsetsBox::inspect_bytes(saio.encode_to_bytes().unwrap())
            .parsed
            .unwrap(),
        saio
    );

    let senc_entries = vec![SampleEncryptionEntry {
        iv: Bytes::from_static(&[1, 2, 3, 4, 5, 6, 7, 8]),
        subsamples: vec![SampleEncryptionSubsample {
            bytes_of_clear_data: 12,
            bytes_of_protected_data: 1024,
        }],
    }];
    let senc = SampleEncryptionBox::from_entries(true, &senc_entries).unwrap();
    let decoded_senc = SampleEncryptionBox::inspect_bytes(senc.encode_to_bytes().unwrap())
        .parsed
        .unwrap();
    assert_eq!(decoded_senc, senc);
    assert_eq!(decoded_senc.parse_entries(8).unwrap(), senc_entries);

    let encv = SampleEntry::Encrypted {
        format: FourCC::ENCV,
        visual: Some(VisualSampleEntryHeader::new(1280, 720)),
        audio: None,
        sinf: sinf.clone(),
        children: Vec::new(),
    };
    let enca = SampleEntry::Encrypted {
        format: FourCC::ENCA,
        visual: None,
        audio: Some(AudioSampleEntryHeader::new(2, 48_000)),
        sinf,
        children: Vec::new(),
    };
    let mut duplicate = enca.clone();
    if let SampleEntry::Encrypted {
        audio, children, ..
    } = &mut duplicate
    {
        *audio = Some(AudioSampleEntryHeader::new(2, 96_000));
        *children =
            parse_child_boxes(Bytes::from_static(b"\0\0\0\x10srat\0\0\0\0\0\x01\x77\0")).unwrap();
    }
    let invalid = SampleDescriptionBox {
        full_header: FullBoxHeader::default(),
        entries: vec![duplicate],
    };
    let mut prefix = bytes::BytesMut::from(&b"prefix"[..]);
    assert!(invalid.encode(&mut ByteWriter::new(&mut prefix)).is_err());
    assert_eq!(&prefix[..], b"prefix");
    let stsd = SampleDescriptionBox {
        full_header: FullBoxHeader::new(0, 0),
        entries: vec![avc_with_ext, opus_with_chnl, encv, enca],
    };
    let stsd_rep = SampleDescriptionBox::inspect_bytes(stsd.encode_to_bytes().unwrap());
    assert!(stsd_rep.is_ok());
    assert_eq!(stsd_rep.parsed.unwrap(), stsd);

    // 4. Mp4Box AST round-trip including Unknown UUID
    let ast_boxes = vec![
        Mp4Box::Ftyp(FileTypeBox {
            major_brand: FourCC::CMFC,
            minor_version: 0,
            compatible_brands: vec![FourCC::ISO6, FourCC::CMFC],
        }),
        Mp4Box::Emsg(EventMessageBox {
            full_header: FullBoxHeader::new(1, 0),
            scheme_id_uri: "urn:example".to_owned(),
            value: "v".to_owned(),
            timescale: 1000,
            presentation_time: 5000,
            event_duration: 1000,
            id: 7,
            message_data: Bytes::from_static(b"hi"),
        }),
        Mp4Box::Pssh(pssh),
        Mp4Box::Unknown(RawBox {
            header: BoxHeader {
                box_type: FourCC::UUID,
                user_type: Some([0x99; 16]),
                header_size: 24,
                payload_size: Some(3),
            },
            payload: Bytes::from_static(b"abc"),
        }),
    ];
    for node in &ast_boxes {
        let encoded = node.encode_to_box_bytes().unwrap();
        let rep = Mp4Box::inspect_bytes(encoded);
        assert!(rep.is_ok(), "inspect failed for {:?}", node.box_type());
        assert_eq!(rep.parsed.unwrap(), *node);
    }
}

#[test]
fn top_level_box_paths_and_payload_decoders_agree() {
    let cases = [
        (FourCC::FTYP, &b"iso6\0\0\0\0"[..], "ftyp"),
        (FourCC::FREE, &b"free"[..], "free"),
        (FourCC::SKIP, &b"skip"[..], "skip"),
        (FourCC::new(*b"xtra"), &b"raw"[..], "unknown_payload"),
    ];
    for (kind, payload, path) in cases {
        let bytes = encode_raw_box(kind, payload).unwrap();
        let raw = parse_child_boxes(bytes.clone()).unwrap().pop().unwrap();
        let plain = Mp4Box::decode_exact(bytes.clone()).unwrap();
        let report = Mp4Box::inspect_bytes(bytes.clone());
        assert_eq!(plain, report.parsed.unwrap());
        assert_eq!(plain, Mp4Box::decode_from_raw(&raw).unwrap());
        assert_eq!(plain.encode_to_box_bytes().unwrap(), bytes);
        let node = report
            .tree
            .find_by_path(&format!("box_payload.{path}"))
            .unwrap();
        assert_eq!(node.span.byte_range(), 8..bytes.len());
    }
    let bytes = encode_raw_box(FourCC::FTYP, b"iso6\0\0\0\0x").unwrap();
    let raw = parse_child_boxes(bytes.clone()).unwrap().pop().unwrap();
    let reason = Mp4Box::decode_exact(bytes.clone()).unwrap_err().to_string();
    assert_eq!(
        Mp4Box::decode_from_raw(&raw).unwrap_err().to_string(),
        reason
    );
    assert_eq!(
        Mp4Box::inspect_bytes(bytes).parsed.unwrap_err().to_string(),
        reason
    );
}

#[test]
fn bitfield_boxes_and_urn_emit_distinct_wire_inspect_nodes() {
    let sidx = SegmentIndexBox {
        full_header: FullBoxHeader::new(0, 0),
        reference_id: 1,
        timescale: 1000,
        earliest_presentation_time: 100,
        first_offset: 0,
        references: vec![SegmentIndexReference {
            reference_type: true,
            referenced_size: 4096,
            subsegment_duration: 1000,
            starts_with_sap: true,
            sap_type: 1,
            sap_delta_time: 50,
        }],
    };
    let sidx_rep = SegmentIndexBox::inspect_bytes(sidx.encode_to_bytes().unwrap());
    assert!(sidx_rep.is_ok());
    assert_eq!(sidx_rep.parsed.unwrap(), sidx);
    assert!(
        sidx_rep
            .tree
            .nodes
            .iter()
            .any(|n| n.name() == "reference_type" && n.span.effective_bits == 1)
    );
    assert!(
        sidx_rep
            .tree
            .nodes
            .iter()
            .any(|n| n.name() == "sap_type" && n.span.effective_bits == 3)
    );

    let leva = LevelAssignmentBox {
        full_header: FullBoxHeader::new(0, 0),
        levels: vec![
            LevelAssignment {
                track_id: 1,
                padding_flag: true,
                kind: LevelAssignmentKind::IndependentTrack,
            },
            LevelAssignment {
                track_id: 2,
                padding_flag: false,
                kind: LevelAssignmentKind::IndependentTrack,
            },
        ],
    };
    let leva_rep = LevelAssignmentBox::inspect_bytes(leva.encode_to_bytes().unwrap());
    assert!(leva_rep.is_ok());
    assert_eq!(leva_rep.parsed.unwrap(), leva);
    assert!(
        leva_rep
            .tree
            .nodes
            .iter()
            .any(|n| n.name() == "padding_flag" && n.span.effective_bits == 1)
    );

    let tenc = TrackEncryptionBox {
        full_header: FullBoxHeader::new(1, 0),
        default_crypt_byte_block: 1,
        default_skip_byte_block: 9,
        default_is_protected: 1,
        default_per_sample_iv_size: 8,
        default_kid: [0x11; 16],
        default_constant_iv: None,
    };
    let tenc_rep = TrackEncryptionBox::inspect_bytes(tenc.encode_to_bytes().unwrap());
    assert!(tenc_rep.is_ok());
    assert_eq!(tenc_rep.parsed.unwrap(), tenc);
    assert!(
        tenc_rep
            .tree
            .nodes
            .iter()
            .any(|n| n.name() == "default_crypt_byte_block" && n.span.effective_bits == 4)
    );
    assert!(
        tenc_rep
            .tree
            .nodes
            .iter()
            .any(|n| n.name() == "default_skip_byte_block" && n.span.effective_bits == 4)
    );

    let urn = DataEntryUrnBox {
        full_header: FullBoxHeader::new(0, 0),
        name: "urn:example:name".to_owned(),
        location: "https://example.com/loc".to_owned(),
    };
    let urn_rep = DataEntryUrnBox::inspect_bytes(urn.encode_to_bytes().unwrap());
    assert!(urn_rep.is_ok());
    assert_eq!(urn_rep.parsed.unwrap(), urn);
    let name_node = urn_rep
        .tree
        .nodes
        .iter()
        .find(|n| n.name() == "name")
        .unwrap();
    let loc_node = urn_rep
        .tree
        .nodes
        .iter()
        .find(|n| n.name() == "location")
        .unwrap();
    assert_eq!(name_node.span.end, loc_node.span.start);
    assert!(name_node.span.effective_bits > 0 && loc_node.span.effective_bits > 0);
}

#[test]
fn mp4_review_regressions_dos_bounds_and_strict_encode_decode() {
    // 1. BoxHeader UUID <-> user_type consistency
    let bad_uuid = BoxHeader {
        box_type: FourCC::UUID,
        user_type: None,
        header_size: 8,
        payload_size: Some(0),
    };
    assert!(matches!(
        bad_uuid.encode_to_bytes(),
        Err(Mp4FormatError::InvalidField {
            field: "user_type",
            ..
        })
    ));
    let bad_non_uuid = BoxHeader {
        box_type: FourCC::FREE,
        user_type: Some([0x11; 16]),
        header_size: 24,
        payload_size: Some(0),
    };
    assert!(matches!(
        bad_non_uuid.encode_to_bytes(),
        Err(Mp4FormatError::InvalidField {
            field: "user_type",
            ..
        })
    ));

    // 2. sgpd v0 u32::MAX zero-byte DoS & encode length checks
    let mut sgpd_dos = Vec::new();
    sgpd_dos.extend_from_slice(&[0, 0, 0, 0]); // v0
    sgpd_dos.extend_from_slice(b"test");
    sgpd_dos.extend_from_slice(&u32::MAX.to_be_bytes());
    assert!(matches!(
        SampleGroupDescriptionBox::decode_exact(Bytes::from(sgpd_dos)),
        Err(Mp4FormatError::BoxTruncated {
            box_type: FourCC::SGPD,
            ..
        })
    ));
    let bad_sgpd_v1 = SampleGroupDescriptionBox {
        full_header: FullBoxHeader::new(1, 0),
        grouping_type: FourCC::ROLL,
        default_length: Some(4),
        default_sample_description_index: None,
        entries: vec![SampleGroupDescriptionEntry {
            payload: Bytes::from_static(&[0, 1]),
        }],
    };
    assert!(bad_sgpd_v1.encode_to_bytes().is_err());
    let bad_sgpd_v0_empty = SampleGroupDescriptionBox {
        full_header: FullBoxHeader::new(0, 0),
        grouping_type: FourCC::new(*b"test"),
        default_length: None,
        default_sample_description_index: None,
        entries: vec![SampleGroupDescriptionEntry {
            payload: Bytes::new(),
        }],
    };
    assert!(bad_sgpd_v0_empty.encode_to_bytes().is_err());

    // 3. senc DoS (iv_size=0, !subsamples, sample_count=u32::MAX), TrailingBytes, from_entries checks
    let senc_dos = SampleEncryptionBox {
        full_header: FullBoxHeader::new(0, 0),
        sample_count: u32::MAX,
        payload: Bytes::new(),
    };
    assert!(senc_dos.parse_entries(0).is_err());
    let senc_trailing = SampleEncryptionBox {
        full_header: FullBoxHeader::new(0, 0),
        sample_count: 1,
        payload: Bytes::from_static(&[1, 2, 3, 4, 5, 6, 7, 8, 0xFF]),
    };
    assert!(matches!(
        senc_trailing.parse_entries(8),
        Err(Mp4FormatError::Wire(
            wire_codec::WireCodecError::TrailingBytes(1)
        ))
    ));
    assert!(
        SampleEncryptionBox::from_entries(
            false,
            &[SampleEncryptionEntry {
                iv: Bytes::new(),
                subsamples: Vec::new(),
            }]
        )
        .is_err()
    );
    assert!(
        SampleEncryptionBox::from_entries(
            true,
            &[SampleEncryptionEntry {
                iv: Bytes::from_static(&[1, 2, 3]),
                subsamples: Vec::new(),
            }]
        )
        .is_err()
    );
    assert!(
        SampleEncryptionBox::from_entries(
            true,
            &[
                SampleEncryptionEntry {
                    iv: Bytes::from_static(&[0; 8]),
                    subsamples: Vec::new(),
                },
                SampleEncryptionEntry {
                    iv: Bytes::from_static(&[0; 16]),
                    subsamples: Vec::new(),
                },
            ]
        )
        .is_err()
    );

    // 4. pssh indexed key_ids & version > 1 rejection
    let pssh_v1 = ProtectionSystemSpecificHeaderBox {
        full_header: FullBoxHeader::new(1, 0),
        system_id: [0xAB; 16],
        key_ids: vec![[0x01; 16], [0x02; 16]],
        data: Bytes::new(),
    };
    let pssh_rep =
        ProtectionSystemSpecificHeaderBox::inspect_bytes(pssh_v1.encode_to_bytes().unwrap());
    let kid_indices: Vec<_> = pssh_rep
        .tree
        .nodes
        .iter()
        .filter(|n| n.name() == "key_ids")
        .map(|n| n.index)
        .collect();
    assert_eq!(kid_indices, vec![Some(0), Some(1)]);
    let mut bad_pssh = pssh_v1;
    bad_pssh.full_header.version = 2;
    assert!(matches!(
        bad_pssh.encode_to_bytes(),
        Err(Mp4FormatError::UnsupportedVersion {
            box_type: FourCC::PSSH,
            version: 2
        })
    ));

    // 5. tenc v0 constant IV stays v0 & crypt/skip > 15 rejected
    let tenc_v0_const_iv = TrackEncryptionBox {
        full_header: FullBoxHeader::new(0, 0),
        default_crypt_byte_block: 0,
        default_skip_byte_block: 0,
        default_is_protected: 1,
        default_per_sample_iv_size: 0,
        default_kid: [0x44; 16],
        default_constant_iv: Some(Bytes::from_static(&[0x99; 16])),
    };
    let tenc_wire = tenc_v0_const_iv.encode_to_bytes().unwrap();
    assert_eq!(tenc_wire[0], 0); // stays version 0!
    assert_eq!(
        TrackEncryptionBox::decode_exact(tenc_wire).unwrap(),
        tenc_v0_const_iv
    );
    let mut bad_tenc = tenc_v0_const_iv;
    bad_tenc.default_crypt_byte_block = 16;
    assert!(bad_tenc.encode_to_bytes().is_err());

    // 6. saiz & saio validation
    let bad_saiz_len = SampleAuxiliaryInformationSizesBox {
        full_header: FullBoxHeader::new(0, 0),
        aux_info_type: None,
        aux_info_type_parameter: None,
        default_sample_info_size: 0,
        sample_count: 3,
        sample_info_sizes: vec![8, 8],
    };
    assert!(bad_saiz_len.encode_to_bytes().is_err());
    let bad_saiz_aux = SampleAuxiliaryInformationSizesBox {
        full_header: FullBoxHeader::new(0, 1),
        aux_info_type: None,
        aux_info_type_parameter: None,
        default_sample_info_size: 8,
        sample_count: 1,
        sample_info_sizes: Vec::new(),
    };
    assert!(bad_saiz_aux.encode_to_bytes().is_err());
    let bad_saio_aux = SampleAuxiliaryInformationOffsetsBox {
        full_header: FullBoxHeader::new(0, 0),
        aux_info_type: None,
        aux_info_type_parameter: Some(0),
        offsets: vec![64],
    };
    assert!(bad_saio_aux.encode_to_bytes().is_err());

    // 7. Embedded NUL rejection & emsg v0 single-span string + overflow check
    assert!(
        SchemeTypeBox {
            full_header: FullBoxHeader::new(0, 1),
            scheme_type: FourCC::new(*b"cenc"),
            scheme_version: 1,
            scheme_uri: Some("a\0b".to_owned()),
        }
        .encode_to_bytes()
        .is_err()
    );
    assert!(
        DataEntryUrlBox {
            full_header: FullBoxHeader::new(0, 0),
            location: "http://x\0y".to_owned(),
        }
        .encode_to_bytes()
        .is_err()
    );
    assert!(
        DataEntryUrnBox {
            full_header: FullBoxHeader::new(0, 0),
            name: "urn\0bad".to_owned(),
            location: "http://ok".to_owned(),
        }
        .encode_to_bytes()
        .is_err()
    );
    let emsg_v0 = EventMessageBox {
        full_header: FullBoxHeader::new(0, 0),
        scheme_id_uri: "urn:test".to_owned(),
        value: "val".to_owned(),
        timescale: 1000,
        presentation_time: 500,
        event_duration: 100,
        id: 1,
        message_data: Bytes::from_static(b"ok"),
    };
    let emsg_rep = EventMessageBox::inspect_bytes(emsg_v0.encode_to_bytes().unwrap());
    assert!(emsg_rep.is_ok());
    let uri_nodes: Vec<_> = emsg_rep
        .tree
        .nodes
        .iter()
        .filter(|n| n.name() == "scheme_id_uri")
        .collect();
    assert_eq!(uri_nodes.len(), 1);
    assert_eq!(uri_nodes[0].span.effective_bits, 9 * 8);
    for clause in ["5.10.3.3.3", "5.10.3.3.4"] {
        assert!(
            uri_nodes[0]
                .semantics()
                .refs()
                .any(|r| r.spec == &media_standards::ISO_23009_1_2026 && r.clause == Some(clause))
        );
    }

    let mut emsg_v0_overflow = emsg_v0.clone();
    emsg_v0_overflow.presentation_time = u64::from(u32::MAX) + 1;
    assert!(emsg_v0_overflow.encode_to_bytes().is_err());
    let mut emsg_bad_nul = emsg_v0;
    emsg_bad_nul.scheme_id_uri = "urn:\0bad".to_owned();
    assert!(emsg_bad_nul.encode_to_bytes().is_err());

    // 8. tfra bitfields, multi-byte integer nodes, and overflow rejection
    let tfra = TrackFragmentRandomAccessBox {
        full_header: FullBoxHeader::new(0, 0),
        track_id: 1,
        length_size_of_traf_num: 0,   // 1 byte
        length_size_of_trun_num: 1,   // 2 bytes
        length_size_of_sample_num: 2, // 3 bytes
        entries: vec![TrackFragmentRandomAccessEntry {
            time: 1000,
            moof_offset: 2000,
            traf_number: 1,
            trun_number: 300,
            sample_number: 70_000,
        }],
    };
    let tfra_rep = TrackFragmentRandomAccessBox::inspect_bytes(tfra.encode_to_bytes().unwrap());
    assert!(tfra_rep.is_ok());
    assert!(
        tfra_rep
            .tree
            .nodes
            .iter()
            .any(|n| n.name() == "length_size_of_traf_num" && n.span.effective_bits == 2)
    );
    assert!(
        tfra_rep
            .tree
            .nodes
            .iter()
            .any(|n| n.name() == "sample_number"
                && n.span.effective_bits == 24
                && n.value == SyntaxValue::UInt(70_000))
    );
    let mut tfra_overflow = tfra;
    tfra_overflow.entries[0].traf_number = 256; // exceeds 1-byte max 255
    assert!(tfra_overflow.encode_to_bytes().is_err());

    // 9. leva unknown assignment_type > 4 rejected on decode & encode
    let bad_leva = LevelAssignmentBox {
        full_header: FullBoxHeader::new(0, 0),
        levels: vec![
            LevelAssignment {
                track_id: 1,
                padding_flag: false,
                kind: LevelAssignmentKind::IndependentTrack,
            },
            LevelAssignment {
                track_id: 2,
                padding_flag: false,
                kind: LevelAssignmentKind::Other(5),
            },
        ],
    };
    assert!(bad_leva.encode_to_bytes().is_err());
    let bad_leva_wire = Bytes::from_static(&[0, 0, 0, 0, 2, 0, 0, 0, 1, 2, 0, 0, 0, 2, 5]);
    assert!(LevelAssignmentBox::decode_exact(bad_leva_wire.clone()).is_err());
    assert!(
        LevelAssignmentBox::inspect_bytes(bad_leva_wire)
            .parsed
            .is_err()
    );

    // 10. stsd u32::MAX DoS pre-check & ENCV/ENCA mismatch rejection
    let mut stsd_dos = Vec::new();
    stsd_dos.extend_from_slice(&[0, 0, 0, 0]);
    stsd_dos.extend_from_slice(&u32::MAX.to_be_bytes());
    assert!(SampleDescriptionBox::decode_exact(Bytes::from(stsd_dos)).is_err());

    let dummy_sinf = ProtectionSchemeInfoBox {
        frma: OriginalFormatBox {
            data_format: FourCC::AVC1,
        },
        schm: None,
        schi: None,
        children: Vec::new(),
    };
    let bad_encv = SampleDescriptionBox {
        full_header: FullBoxHeader::new(0, 0),
        entries: vec![SampleEntry::Encrypted {
            format: FourCC::ENCV,
            visual: None,
            audio: Some(AudioSampleEntryHeader::new(2, 48_000)),
            sinf: dummy_sinf,
            children: Vec::new(),
        }],
    };
    assert!(bad_encv.encode_to_bytes().is_err());

    // 11. colr nclx 1-bit full_range_flag & trun version/CTS range validation
    let colr = ColourInformationBox {
        colour_type: ColourType::Nclx {
            colour_primaries: 1,
            transfer_characteristics: 1,
            matrix_coefficients: 1,
            full_range_flag: true,
        },
    };
    let colr_rep = ColourInformationBox::inspect_bytes(colr.encode_to_bytes().unwrap());
    assert!(colr_rep.is_ok());
    assert!(
        colr_rep
            .tree
            .nodes
            .iter()
            .any(|n| n.name() == "full_range_flag" && n.span.effective_bits == 1)
    );

    let bad_trun_v0_neg = TrackRunBox {
        full_header: FullBoxHeader::new(0, TrunFlags::SAMPLE_COMPOSITION_TIME_OFFSETS_PRESENT),
        sample_count: 1,
        data_offset: None,
        first_sample_flags: None,
        samples: vec![TrunSample {
            duration: None,
            size: None,
            flags: None,
            composition_time_offset: Some(-100),
        }],
    };
    assert!(bad_trun_v0_neg.encode_to_bytes().is_err());

    let mut bad_trun_v2 = TrackRunBox {
        full_header: FullBoxHeader::new(2, 0),
        sample_count: 0,
        data_offset: None,
        first_sample_flags: None,
        samples: Vec::new(),
    };
    assert!(bad_trun_v2.encode_to_bytes().is_err());
    bad_trun_v2.full_header.version = 0;
    let mut trun_wire = bad_trun_v2.encode_to_bytes().unwrap().to_vec();
    trun_wire[0] = 2; // version 2 on wire
    assert!(matches!(
        TrackRunBox::decode_exact(Bytes::from(trun_wire)),
        Err(Mp4FormatError::UnsupportedVersion {
            box_type: FourCC::TRUN,
            version: 2
        })
    ));
}

#[test]
fn mp4_box_inspect_anchors_sub_bytes_trailing_and_child_version_diagnostics() {
    use wire_codec::{BitOrder, BitPos, BitSpan};

    // 1. `ftyp` box with 1 trailing byte inside `box_payload` (header size = 21: 8-byte header + 8-byte major/minor + 5 bytes)
    //    anchors `InvalidField` directly to `ftyp` at byte 16 (not NodeId(0) at byte 21).
    let mut ftyp_with_trailing = Vec::new();
    ftyp_with_trailing.extend_from_slice(&21u32.to_be_bytes());
    ftyp_with_trailing.extend_from_slice(b"ftyp");
    ftyp_with_trailing.extend_from_slice(b"isom");
    ftyp_with_trailing.extend_from_slice(&512u32.to_be_bytes());
    ftyp_with_trailing.extend_from_slice(b"iso2");
    ftyp_with_trailing.push(0xFF);

    let ftyp_rep = Mp4Box::inspect_bytes(Bytes::from(ftyp_with_trailing));
    assert!(matches!(
        ftyp_rep.parsed,
        Err(Mp4FormatError::InvalidField {
            box_type: FourCC::FTYP,
            ..
        })
    ));
    assert_eq!(ftyp_rep.tree.diagnostics.len(), 1);
    let ftyp_node = ftyp_rep.tree.find_by_path("box_payload.ftyp").unwrap();
    assert_eq!(ftyp_node.status, NodeStatus::Invalid);
    assert_eq!(ftyp_rep.tree.diagnostics[0].node_id, ftyp_node.id);
    assert_eq!(
        ftyp_rep.tree.diagnostics[0].span,
        BitSpan::empty(BitPos::from_byte(16), BitOrder::Msb0)
    );

    // 2. Fixed-width `prft` box with 1 trailing byte inside `box_payload` triggers `finish_exact_sub`
    //    `TrailingBytes(1)` anchored to `box_payload` at exact end of `prft` (byte 32, not byte 33).
    let prft = ProducerReferenceTimeBox {
        full_header: FullBoxHeader::new(0, 0),
        reference_track_id: 1,
        ntp_timestamp: 100,
        media_time: 200,
    };
    let mut prft_payload = prft.encode_to_bytes().unwrap().to_vec();
    assert_eq!(prft_payload.len(), 20);
    prft_payload.push(0xEE);
    let prft_box = encode_raw_box(FourCC::PRFT, &prft_payload).unwrap();
    let prft_rep = Mp4Box::inspect_bytes(prft_box);
    assert!(matches!(
        prft_rep.parsed,
        Err(Mp4FormatError::Wire(
            wire_codec::WireCodecError::TrailingBytes(1)
        ))
    ));
    assert_eq!(prft_rep.tree.diagnostics.len(), 1);
    let payload_node = prft_rep.tree.find_by_path("box_payload").unwrap();
    assert_eq!(payload_node.status, NodeStatus::Invalid);
    assert_eq!(prft_rep.tree.diagnostics[0].node_id, payload_node.id);
    assert_eq!(
        prft_rep.tree.diagnostics[0].span,
        BitSpan::empty(BitPos::from_byte(28), BitOrder::Msb0)
    );

    // 3. `moof` containing a child `tfhd` with unsupported version = 2 identifies the version byte within the nested header.
    let bad_tfhd = encode_raw_box(FourCC::TFHD, &[2, 0, 0, 0, 0, 0, 0, 1]).unwrap();
    let bad_traf = encode_raw_box(FourCC::TRAF, &bad_tfhd).unwrap();
    let bad_moof = encode_raw_box(FourCC::MOOF, &bad_traf).unwrap();

    let moof_rep = Mp4Box::inspect_bytes(bad_moof);
    assert!(matches!(
        moof_rep.parsed,
        Err(Mp4FormatError::UnsupportedVersion {
            box_type: FourCC::TFHD,
            version: 2
        })
    ));
    assert_eq!(moof_rep.tree.diagnostics.len(), 1);
    let diag_node = moof_rep
        .tree
        .get(moof_rep.tree.diagnostics[0].node_id)
        .unwrap();
    assert_eq!(diag_node.name(), "version");
    assert_eq!(diag_node.status, NodeStatus::Invalid);
    // Three compact headers precede the one-byte version.
    assert_eq!(diag_node.span.byte_range(), 24..25);
    assert_eq!(moof_rep.tree.diagnostics[0].span, diag_node.span);
}

fn build_oversized_three_track_moov(ctts_count: usize, use_co64: bool) -> (bytes::Bytes, usize) {
    let avc_entry = SampleEntry::Avc {
        kind: AvcSampleEntryKind::Avc1,
        visual: VisualSampleEntryHeader::new(1280, 720),
        avcc: Bytes::from_static(&[1, 100, 0, 31, 0xff]),
        pasp: None,
        btrt: None,
        visual_ext: VisualSampleExtensions::default(),
    };
    let make_audio_track = |track_id: u32| {
        let aac_entry = SampleEntry::Mp4a {
            audio: AudioSampleEntryHeader::new(2, 48_000),
            esds: EsdsBox::from_aac_audio_specific_config(
                track_id as u16,
                Bytes::from_static(&[0x11, 0x90]),
                128_000,
            ),
            btrt: None,
            chnl: None,
        };
        TrackBox {
            tkhd: TrackHeaderBox::default_audio(track_id, 2000),
            tref: None,
            trgr: None,
            edts: None,
            mdia: MediaBox {
                mdhd: MediaHeaderBox {
                    timescale: NonZeroU32::new(48_000).unwrap(),
                    duration: 96_000,
                    ..Default::default()
                },
                hdlr: HandlerBox::audio("SoundHandler"),
                minf: MediaInformationBox {
                    media_header: None,
                    dinf: None,
                    stbl: SampleTableBox {
                        stsd: SampleDescriptionBox {
                            full_header: FullBoxHeader::new(0, 0),
                            entries: vec![aac_entry],
                        },
                        stts: TimeToSampleBox {
                            full_header: FullBoxHeader::new(0, 0),
                            entries: vec![SttsEntry {
                                sample_count: 1,
                                sample_delta: 1024,
                            }],
                        },
                        ctts: None,
                        stsc: SampleToChunkBox {
                            full_header: FullBoxHeader::new(0, 0),
                            entries: vec![StscEntry {
                                first_chunk: NonZeroU32::new(1).unwrap(),
                                samples_per_chunk: 1,
                                sample_description_index: NonZeroU32::new(1).unwrap(),
                            }],
                        },
                        stsz: SampleSizeBox {
                            full_header: FullBoxHeader::new(0, 0),
                            mode: SampleSizeMode::Uniform {
                                sample_size: NonZeroU32::new(64).unwrap(),
                                sample_count: 1,
                            },
                        },
                        stco: ChunkOffsetBox {
                            full_header: FullBoxHeader::new(0, 0),
                            offsets: vec![128],
                        },
                        stss: None,
                        sdtp: None,
                        sbgp: Vec::new(),
                        sgpd: Vec::new(),
                        saiz: Vec::new(),
                        saio: Vec::new(),
                        senc: None,
                    },
                },
            },
            udta: None,
            meta: None,
        }
    };

    let ctts_entries: Vec<CttsEntryV1> = (0..ctts_count)
        .map(|i| CttsEntryV1 {
            sample_count: 1,
            sample_offset: if i == ctts_count - 1 {
                -777
            } else {
                (i as i32) - 100
            },
        })
        .collect();
    let stsc_entries: Vec<StscEntry> = (0..200u32)
        .map(|i| StscEntry {
            first_chunk: NonZeroU32::new(i + 1).unwrap(),
            samples_per_chunk: 1,
            sample_description_index: NonZeroU32::new(1).unwrap(),
        })
        .collect();
    let stsz_sizes: Vec<u32> = (0..256u32).map(|i| 100 + i).collect();
    let stco_offsets: Vec<u64> = (0..200u64)
        .map(|i| {
            if use_co64 {
                0x1_0000_0000 + i * 16
            } else {
                1024 + i * 16
            }
        })
        .collect();
    let stss_nums: Vec<NonZeroU32> = (0..200u32)
        .map(|i| NonZeroU32::new(i * 30 + 1).unwrap())
        .collect();

    let moov = MovieBox {
        mvhd: MovieHeaderBox {
            duration: 2000,
            next_track_id: 4,
            ..Default::default()
        },
        tracks: vec![
            TrackBox {
                tkhd: TrackHeaderBox::default_video(1, 1280, 720, 2000),
                tref: None,
                trgr: None,
                edts: None,
                mdia: MediaBox {
                    mdhd: MediaHeaderBox {
                        timescale: NonZeroU32::new(30_000).unwrap(),
                        duration: 60_000,
                        ..Default::default()
                    },
                    hdlr: HandlerBox::video("VideoHandler"),
                    minf: MediaInformationBox {
                        media_header: None,
                        dinf: None,
                        stbl: SampleTableBox {
                            stsd: SampleDescriptionBox {
                                full_header: FullBoxHeader::new(0, 0),
                                entries: vec![avc_entry],
                            },
                            stts: TimeToSampleBox {
                                full_header: FullBoxHeader::new(0, 0),
                                entries: vec![SttsEntry {
                                    sample_count: ctts_count as u32,
                                    sample_delta: 1000,
                                }],
                            },
                            ctts: Some(CompositionOffsetBox {
                                full_header: FullBoxHeader::new(1, 0),
                                entries: CttsEntries::V1(ctts_entries),
                            }),
                            stsc: SampleToChunkBox {
                                full_header: FullBoxHeader::new(0, 0),
                                entries: stsc_entries,
                            },
                            stsz: SampleSizeBox {
                                full_header: FullBoxHeader::new(0, 0),
                                mode: SampleSizeMode::Variable(stsz_sizes),
                            },
                            stco: ChunkOffsetBox {
                                full_header: FullBoxHeader::new(0, 0),
                                offsets: stco_offsets,
                            },
                            stss: Some(SyncSampleBox {
                                full_header: FullBoxHeader::new(0, 0),
                                sample_numbers: stss_nums,
                            }),
                            sdtp: None,
                            sbgp: Vec::new(),
                            sgpd: Vec::new(),
                            saiz: Vec::new(),
                            saio: Vec::new(),
                            senc: None,
                        },
                    },
                },
                udta: None,
                meta: None,
            },
            make_audio_track(2),
            make_audio_track(3),
        ],
        mvex: None,
        udta: None,
        meta: None,
        pssh: Vec::new(),
    };

    let bytes = encode_box(FourCC::MOOV, &moov).unwrap();
    let probe = Mp4Box::inspect_bytes(bytes.clone());
    let ctts_omitted = probe
        .tree
        .find_by_path("ctts.entries[64..16243]")
        .expect("ctts omitted range")
        .span
        .byte_range();
    let last_offset_byte = ctts_omitted.end - 2;
    (bytes, last_offset_byte)
}

#[test]
fn issue_160_large_ctts_keeps_all_three_tracks_inspectable_and_supports_lazy_expansion() {
    use mp4_formats::inspect::DEFAULT_PAGE_SIZE;
    use wire_codec::{BitHit, BitPos, TableWindow};

    for use_co64 in [false, true] {
        let (moov_bytes, last_offset_byte) = build_oversized_three_track_moov(16_243, use_co64);
        let report = Mp4Box::inspect_bytes(moov_bytes.clone());
        assert!(report.is_ok());
        assert!(!report.tree.output_budget_exhausted);
        assert!(report.tree.has_omitted_ranges());
        assert!(report.tree.is_partial());
        assert!(
            report.tree.nodes.len() < 4_000,
            "unexpected node count {}",
            report.tree.nodes.len()
        );

        // All three tracks and both audio descriptions remain reachable on default inspection.
        let track_count = report
            .tree
            .nodes
            .iter()
            .filter(|n| n.name() == "tracks")
            .count();
        assert_eq!(track_count, 3);
        let esds_count = report
            .tree
            .nodes
            .iter()
            .filter(|n| n.name() == "esds")
            .count();
        assert_eq!(esds_count, 2);

        // First (0) and boundary (63) entries materialized inline; 64 sits in the omitted range.
        assert!(report.tree.find_by_path("ctts.entries[0]").is_some());
        assert!(report.tree.find_by_path("ctts.entries[63]").is_some());
        assert!(report.tree.find_by_path("ctts.entries[64]").is_none());

        // Inspect boundary (63/64) and final entry via inspect_box_table_window / inspect_box_for_byte.
        let ctts_start = report
            .tree
            .find_by_path("ctts.entries[0]")
            .unwrap()
            .span
            .byte_range()
            .start;
        let boundary = mp4_formats::inspect::inspect_box_table_window(
            moov_bytes.clone(),
            ctts_start,
            TableWindow::new(63, 65),
        );
        assert!(boundary.is_ok());
        assert_eq!(
            boundary
                .tree
                .find_by_path("ctts.entries[63].sample_offset")
                .unwrap()
                .value,
            SyntaxValue::Int(-37)
        );
        assert_eq!(
            boundary
                .tree
                .find_by_path("ctts.entries[64].sample_offset")
                .unwrap()
                .value,
            SyntaxValue::Int(-36)
        );

        let by_byte = mp4_formats::inspect::inspect_box_for_byte(
            moov_bytes.clone(),
            last_offset_byte,
            DEFAULT_PAGE_SIZE,
        );
        assert!(by_byte.is_ok());
        let BitHit::Node(hit_id) = by_byte
            .tree
            .node_at_bit(BitPos::from_byte(last_offset_byte))
        else {
            panic!("expected hit on last ctts sample_offset");
        };
        let hit_node = by_byte.tree.get(hit_id).unwrap();
        assert_eq!(hit_node.value, SyntaxValue::Int(-777));
        assert!(
            by_byte
                .tree
                .node_path(hit_id)
                .ends_with("ctts.entries[16242].sample_offset")
        );

        // Lazy path expansion drills through nested OmittedRange groups and preserves exact span/value.
        let mut lazy_tree = report.tree.clone();
        let resolved = mp4_formats::inspect::expand_omitted_ranges_for_path(
            &mut lazy_tree,
            &moov_bytes,
            "ctts.entries[16242]",
            DEFAULT_PAGE_SIZE,
        )
        .unwrap();
        assert!(resolved.is_materialized());
        let last_off = lazy_tree
            .find_by_path("ctts.entries[16242].sample_offset")
            .expect("lazily expanded final ctts entry");
        assert_eq!(last_off.value, SyntaxValue::Int(-777));
        assert!(last_off.span.byte_range().contains(&last_offset_byte));
        assert_eq!(
            lazy_tree.node_at_bit(BitPos::from_byte(last_offset_byte)),
            BitHit::Node(last_off.id)
        );

        // Lazy byte expansion on co64 / stco verifies both 4-byte and 8-byte chunk offset tables.
        let stco_omitted = report
            .tree
            .find_by_path("stco.offsets[64..200]")
            .expect("stco/co64 omitted range")
            .span
            .byte_range();
        let stco_last_byte = stco_omitted.end - 1;
        let mut stco_tree = report.tree;
        assert!(
            mp4_formats::inspect::expand_omitted_ranges_for_byte(
                &mut stco_tree,
                &moov_bytes,
                stco_last_byte,
                DEFAULT_PAGE_SIZE,
            )
            .unwrap()
        );
        let expected_offset = if use_co64 {
            0x1_0000_0000 + 199 * 16
        } else {
            1024 + 199 * 16
        };
        assert_eq!(
            stco_tree.find_by_path("stco.offsets[199]").unwrap().value,
            SyntaxValue::UInt(expected_offset)
        );
    }
}

#[test]
fn mp4_malformed_and_truncated_table_tails_match_wire_decode() {
    // 1. stsc first_chunk == 0 at index 5000
    let stsc = SampleToChunkBox {
        full_header: FullBoxHeader::new(0, 0),
        entries: (0..5050u32)
            .map(|i| StscEntry {
                first_chunk: NonZeroU32::new(i + 1).unwrap(),
                samples_per_chunk: 1,
                sample_description_index: NonZeroU32::new(1).unwrap(),
            })
            .collect(),
    };
    let mut bad_stsc = stsc.encode_to_bytes().unwrap().to_vec();
    let bad_off = 8 + 5000 * 12;
    bad_stsc[bad_off..bad_off + 4].copy_from_slice(&0u32.to_be_bytes());
    let plain_err = SampleToChunkBox::decode_exact(Bytes::from(bad_stsc.clone())).unwrap_err();
    let rep = SampleToChunkBox::inspect_bytes(Bytes::from(bad_stsc));
    let traced_err = rep.parsed.unwrap_err();
    assert_eq!(plain_err.to_string(), traced_err.to_string());
    let bad_node = rep.tree.find_by_path("entries[5000].first_chunk").unwrap();
    assert_eq!(bad_node.status, NodeStatus::Invalid);
    assert_eq!(bad_node.span.byte_range(), bad_off..bad_off + 4);
    assert!(rep.tree.find_by_path("entries[64..5000]").is_some());

    // 2. stss sample_number == 0 at index 5000
    let stss = SyncSampleBox {
        full_header: FullBoxHeader::new(0, 0),
        sample_numbers: (0..5050u32)
            .map(|i| NonZeroU32::new(i + 1).unwrap())
            .collect(),
    };
    let mut bad_stss = stss.encode_to_bytes().unwrap().to_vec();
    let bad_off = 8 + 5000 * 4;
    bad_stss[bad_off..bad_off + 4].copy_from_slice(&0u32.to_be_bytes());
    let plain_err = SyncSampleBox::decode_exact(Bytes::from(bad_stss.clone())).unwrap_err();
    let rep = SyncSampleBox::inspect_bytes(Bytes::from(bad_stss));
    let traced_err = rep.parsed.unwrap_err();
    assert_eq!(plain_err.to_string(), traced_err.to_string());
    let bad_node = rep.tree.find_by_path("entry[5000].sample_numbers").unwrap();
    assert_eq!(bad_node.status, NodeStatus::Invalid);
    assert_eq!(bad_node.span.byte_range(), bad_off..bad_off + 4);
    assert!(rep.tree.find_by_path("entry[64..5000]").is_some());

    // 3. Truncated ctts tail
    let ctts = CompositionOffsetBox {
        full_header: FullBoxHeader::new(0, 0),
        entries: CttsEntries::V0(
            (0..200u32)
                .map(|i| CttsEntryV0 {
                    sample_count: 1,
                    sample_offset: i,
                })
                .collect(),
        ),
    };
    let encoded = ctts.encode_to_bytes().unwrap();
    let truncated = encoded.slice(..encoded.len() - 3);
    let plain_err = CompositionOffsetBox::decode_exact(truncated.clone()).unwrap_err();
    let rep = CompositionOffsetBox::inspect_bytes(truncated);
    assert_eq!(plain_err.to_string(), rep.parsed.unwrap_err().to_string());
}

#[test]
fn packed_stz2_uses_sample_indices_and_exact_nibble_spans() {
    use mp4_formats::inspect::{
        DEFAULT_PAGE_SIZE, expand_omitted_ranges_for_byte, expand_omitted_ranges_for_path,
    };
    use std::num::NonZeroUsize;
    use wire_codec::{BitHit, BitPos, InspectOptions, TableSelection, TableWindow};

    for count in [0usize, 1, 63, 64, 65, 149, 150, 151] {
        let stz2 = CompactSampleSizeBox {
            full_header: FullBoxHeader::new(0, 0),
            field_size: 4,
            sample_sizes: (0..count).map(|i| (i % 16) as u16).collect(),
        };
        let bytes = stz2.encode_to_bytes().unwrap();
        let report = CompactSampleSizeBox::inspect_bytes(bytes.clone());
        assert_eq!(report.parsed.unwrap(), stz2);
        assert_eq!(
            CompactSampleSizeBox::decode_exact(bytes.clone()).unwrap(),
            stz2
        );
        let mut tree = report.tree;
        assert_eq!(tree.omitted_entry_count(), count.saturating_sub(64) as u64);
        let pos = |idx: usize| BitPos::new(12 + (idx / 2) as u32, (idx % 2 * 4) as u8);
        let padding = tree.find_by_path("padding");
        assert_eq!(padding.is_some(), count % 2 == 1);
        if let Some(padding) = padding {
            assert_eq!(padding.span.start, pos(count));
            assert_eq!(padding.span.end, pos(count + 1));
        }
        if count <= 64 {
            continue;
        }
        let omitted = tree.omitted_ranges()[0];
        assert_eq!(omitted.span.start, pos(64));
        assert_eq!(omitted.span.end, pos(count));
        let last = count - 1;
        let path = format!("sample_sizes[{last}]");
        expand_omitted_ranges_for_path(&mut tree, &bytes, &path, DEFAULT_PAGE_SIZE).unwrap();
        let sample = tree.find_by_path(&path).unwrap();
        assert_eq!(sample.value, SyntaxValue::UInt((last % 16) as u64));
        assert_eq!(sample.span.start, pos(last));
        assert_eq!(sample.span.end, pos(count));
        assert_eq!(tree.node_at_bit(pos(last)), BitHit::Node(sample.id));

        // Both ends of a custom window can share a byte with omitted samples.
        let opt = InspectOptions::new()
            .with_table_selection(TableSelection::window_at(12, TableWindow::new(61, 63)));
        let mut tree = CompactSampleSizeBox::inspect_bytes_with_options(bytes.clone(), opt).tree;
        assert_eq!(tree.omitted_entry_count(), (count - 2) as u64);
        let page = NonZeroUsize::new(3).unwrap();
        expand_omitted_ranges_for_byte(&mut tree, &bytes, pos(63).byte as usize, page).unwrap();
        let low = tree.find_by_path("sample_sizes[63]").unwrap();
        assert_eq!(low.span.start, pos(63));
        assert_eq!(low.value, SyntaxValue::UInt(15));
        assert_eq!(tree.node_at_bit(pos(63)), BitHit::Node(low.id));
    }
}

#[test]
fn remaining_migrated_mp4_tables_bound_oversized_and_keep_small_inline() {
    use wire_codec::DEFAULT_TABLE_INLINE_LIMIT;

    // Small boxes remain fully expanded (`is_partial() == false`).
    let small_elst = EditListBox {
        full_header: FullBoxHeader::new(0, 0),
        entries: vec![EditListEntry {
            segment_duration: 1000,
            media_time: 0,
            media_rate_integer: 1,
            media_rate_fraction: 0,
        }],
    };
    let rep = EditListBox::inspect_bytes(small_elst.encode_to_bytes().unwrap());
    assert!(rep.is_ok() && !rep.tree.is_partial());

    // Oversized tables across stz2 (4/8/16-bit), sdtp, sbgp, trun, elst, sidx, tfra.
    let n = 150usize;
    for field_size in [4u8, 8, 16] {
        let stz2 = CompactSampleSizeBox {
            full_header: FullBoxHeader::new(0, 0),
            field_size,
            sample_sizes: (0..n).map(|i| (i % 15) as u16).collect(),
        };
        let bytes = stz2.encode_to_bytes().unwrap();
        let plain = CompactSampleSizeBox::decode_exact(bytes.clone()).unwrap();
        let rep = CompactSampleSizeBox::inspect_bytes(bytes);
        assert_eq!(rep.parsed.unwrap(), plain);
        assert!(rep.tree.has_omitted_ranges());
    }

    let sdtp = SampleDependencyTypeBox {
        full_header: FullBoxHeader::new(0, 0),
        samples: (0..n).map(|i| SampleDependencyFlags(i as u8)).collect(),
    };
    let bytes = sdtp.encode_to_bytes().unwrap();
    let rep = SampleDependencyTypeBox::inspect_bytes(bytes.clone());
    assert_eq!(
        rep.parsed.unwrap(),
        SampleDependencyTypeBox::decode_exact(bytes).unwrap()
    );
    assert_eq!(
        rep.tree.omitted_entry_count(),
        (n - DEFAULT_TABLE_INLINE_LIMIT) as u64
    );

    let sbgp = SampleToGroupBox {
        full_header: FullBoxHeader::new(0, 0),
        grouping_type: FourCC::ROLL,
        grouping_type_parameter: None,
        entries: (0..n)
            .map(|i| SampleToGroupEntry {
                sample_count: 1,
                group_description_index: i as u32,
            })
            .collect(),
    };
    let bytes = sbgp.encode_to_bytes().unwrap();
    let rep = SampleToGroupBox::inspect_bytes(bytes.clone());
    assert_eq!(
        rep.parsed.unwrap(),
        SampleToGroupBox::decode_exact(bytes).unwrap()
    );
    assert!(rep.tree.has_omitted_ranges());

    let trun = TrackRunBox {
        full_header: FullBoxHeader::new(
            1,
            TrunFlags::SAMPLE_DURATION_PRESENT
                | TrunFlags::SAMPLE_SIZE_PRESENT
                | TrunFlags::SAMPLE_FLAGS_PRESENT
                | TrunFlags::SAMPLE_COMPOSITION_TIME_OFFSETS_PRESENT,
        ),
        sample_count: n as u32,
        data_offset: Some(64),
        first_sample_flags: None,
        samples: (0..n)
            .map(|i| TrunSample {
                duration: Some(1000),
                size: Some(256 + i as u32),
                flags: Some(if i == 0 {
                    SampleFlags::keyframe()
                } else {
                    SampleFlags::non_sync()
                }),
                composition_time_offset: Some(-(i as i64)),
            })
            .collect(),
    };
    let bytes = trun.encode_to_bytes().unwrap();
    let rep = TrackRunBox::inspect_bytes(bytes.clone());
    assert_eq!(
        rep.parsed.unwrap(),
        TrackRunBox::decode_exact(bytes.clone()).unwrap()
    );
    assert!(rep.tree.has_omitted_ranges());
    let mut trun_tree = rep.tree;
    mp4_formats::inspect::expand_omitted_ranges_for_path(
        &mut trun_tree,
        &bytes,
        "samples[149]",
        mp4_formats::inspect::DEFAULT_PAGE_SIZE,
    )
    .unwrap();
    assert_eq!(
        trun_tree
            .find_by_path("samples[149].composition_time_offset")
            .unwrap()
            .value,
        SyntaxValue::Int(-149)
    );

    let elst = EditListBox {
        full_header: FullBoxHeader::new(0, 0),
        entries: (0..n)
            .map(|i| EditListEntry {
                segment_duration: 1000 + i as u64,
                media_time: i as i64,
                media_rate_integer: 1,
                media_rate_fraction: 0,
            })
            .collect(),
    };
    let bytes = elst.encode_to_bytes().unwrap();
    let rep = EditListBox::inspect_bytes(bytes.clone());
    assert_eq!(
        rep.parsed.unwrap(),
        EditListBox::decode_exact(bytes).unwrap()
    );
    assert!(rep.tree.has_omitted_ranges());

    let sidx = SegmentIndexBox {
        full_header: FullBoxHeader::new(0, 0),
        reference_id: 1,
        timescale: 1000,
        earliest_presentation_time: 0,
        first_offset: 0,
        references: (0..n)
            .map(|i| SegmentIndexReference {
                reference_type: false,
                referenced_size: 100 + i as u32,
                subsegment_duration: 1000,
                starts_with_sap: true,
                sap_type: 1,
                sap_delta_time: 0,
            })
            .collect(),
    };
    let bytes = sidx.encode_to_bytes().unwrap();
    let rep = SegmentIndexBox::inspect_bytes(bytes.clone());
    assert_eq!(
        rep.parsed.unwrap(),
        SegmentIndexBox::decode_exact(bytes).unwrap()
    );
    assert!(rep.tree.has_omitted_ranges());

    let tfra = TrackFragmentRandomAccessBox {
        full_header: FullBoxHeader::new(0, 0),
        track_id: 1,
        length_size_of_traf_num: 0,
        length_size_of_trun_num: 0,
        length_size_of_sample_num: 0,
        entries: (0..n)
            .map(|i| TrackFragmentRandomAccessEntry {
                time: (i as u64) * 1000,
                moof_offset: (i as u64) * 512,
                traf_number: 1,
                trun_number: 1,
                sample_number: 1,
            })
            .collect(),
    };
    let bytes = tfra.encode_to_bytes().unwrap();
    let rep = TrackFragmentRandomAccessBox::inspect_bytes(bytes.clone());
    assert_eq!(
        rep.parsed.unwrap(),
        TrackFragmentRandomAccessBox::decode_exact(bytes).unwrap()
    );
    assert!(rep.tree.has_omitted_ranges());
}

/// Encode `entries` as an `stsc` box with `first_chunk == 0` at `bad`, wrapped in an `stbl`-like
/// container so the table sits inside a `child_box > box_payload` like real files.
fn bad_tail_stsc(count: u32, bad: usize) -> (Bytes, usize) {
    let stsc = SampleToChunkBox {
        full_header: FullBoxHeader::new(0, 0),
        entries: (0..count)
            .map(|i| StscEntry {
                first_chunk: NonZeroU32::new(i + 1).unwrap(),
                samples_per_chunk: 1,
                sample_description_index: NonZeroU32::new(1).unwrap(),
            })
            .collect(),
    };
    let mut payload = stsc.encode_to_bytes().unwrap().to_vec();
    let bad_off = 8 + bad * 12;
    payload[bad_off..bad_off + 4].copy_from_slice(&0u32.to_be_bytes());
    (Bytes::from(payload), bad_off)
}

#[test]
fn review_lazy_expansion_materializes_valid_prefix_of_malformed_table() {
    use mp4_formats::inspect::{
        DEFAULT_PAGE_SIZE, ExpandOutcome, can_expand_omitted_range, expand_omitted_range,
        expand_omitted_ranges_for_byte, expand_omitted_ranges_for_path, resolve_table_query,
    };

    let (bytes, bad_off) = bad_tail_stsc(5050, 5000);
    let rep = SampleToChunkBox::inspect_bytes(bytes.clone());
    assert!(rep.parsed.is_err());
    let mut tree = rep.tree;

    // Every omitted range offered as expandable must actually expand, down to its leaves.
    let mut steps = 0;
    while let Some(id) = tree
        .omitted_ranges()
        .into_iter()
        .map(|n| n.id)
        .find(|&id| can_expand_omitted_range(&tree, &bytes, id))
    {
        let outcome = expand_omitted_range(&mut tree, &bytes, id, DEFAULT_PAGE_SIZE)
            .expect("offered range must expand");
        if let ExpandOutcome::Materialized { entries } = outcome {
            assert!(entries > 0);
        }
        steps += 1;
        if steps > 200 {
            break;
        }
    }
    assert!(
        tree.omitted_ranges().is_empty(),
        "every valid range expanded"
    );
    let entry = tree.find_by_path("entries[4000].first_chunk").unwrap();
    assert_eq!(entry.value, SyntaxValue::UInt(4001));
    let bad = tree.find_by_path("entries[5000].first_chunk").unwrap();
    assert_eq!(bad.status, NodeStatus::Invalid);
    assert_eq!(bad.span.byte_range(), bad_off..bad_off + 4);

    // Path and byte drill-down reach the same prefix entry on a fresh tree.
    let mut by_path = SampleToChunkBox::inspect_bytes(bytes.clone()).tree;
    let q =
        expand_omitted_ranges_for_path(&mut by_path, &bytes, "entries[4000]", DEFAULT_PAGE_SIZE)
            .unwrap();
    assert!(q.is_materialized());
    let mut by_byte = SampleToChunkBox::inspect_bytes(bytes.clone()).tree;
    let byte = 8 + 4000 * 12;
    assert!(expand_omitted_ranges_for_byte(&mut by_byte, &bytes, byte, DEFAULT_PAGE_SIZE).unwrap());
    assert_eq!(
        by_byte
            .find_by_path("entries[4000].first_chunk")
            .unwrap()
            .span
            .byte_range(),
        byte..byte + 4
    );

    // Entries after the failure were never decoded and cannot be claimed.
    assert_eq!(
        resolve_table_query(&by_path, "entries[5020]"),
        Err(mp4_formats::inspect::TableQueryError::Unavailable { index: 5020 })
    );
}

#[test]
fn review_page_size_one_splits_instead_of_emitting_every_entry() {
    use mp4_formats::inspect::{ExpandOutcome, expand_omitted_range};
    use std::num::NonZeroUsize;

    let stsz = SampleSizeBox {
        full_header: FullBoxHeader::new(0, 0),
        mode: SampleSizeMode::Variable((0..5000u32).collect()),
    };
    let bytes = stsz.encode_to_bytes().unwrap();
    let mut tree = SampleSizeBox::inspect_bytes(bytes.clone()).tree;
    let root_range = tree.omitted_ranges()[0].id;
    let one = NonZeroUsize::new(1).unwrap();
    let before = tree.nodes.len();
    let outcome = expand_omitted_range(&mut tree, &bytes, root_range, one).unwrap();
    assert_eq!(outcome, ExpandOutcome::Split { groups: 2 });
    assert_eq!(tree.nodes.len(), before + 2);

    // Leaves of size one still materialize. Drill depth-first into the newest group.
    let deepest = |tree: &wire_codec::SyntaxTree| {
        tree.omitted_ranges()
            .into_iter()
            .max_by_key(|n| (n.depth, n.id.0))
            .unwrap()
            .id
    };
    let mut id = deepest(&tree);
    for _ in 0..64 {
        match expand_omitted_range(&mut tree, &bytes, id, one).unwrap() {
            ExpandOutcome::Materialized { entries } => {
                assert_eq!(entries, 1);
                return;
            }
            ExpandOutcome::Split { groups } => {
                assert!(groups <= 2);
                id = deepest(&tree);
            }
        }
    }
    panic!("page size one never reached a leaf");
}

#[test]
fn review_lazy_expansion_stops_at_the_shared_output_budget() {
    use mp4_formats::inspect::{ExpandError, expand_omitted_range};
    use std::num::NonZeroUsize;
    use wire_codec::GraftError;

    // Large pages reach the node budget in few re-inspections.
    let page = NonZeroUsize::new(2048).unwrap();

    let stsz = SampleSizeBox {
        full_header: FullBoxHeader::new(0, 0),
        mode: SampleSizeMode::Variable((0..wire_codec::SyntaxTree::MAX_NODES as u32).collect()),
    };
    let bytes = stsz.encode_to_bytes().unwrap();
    let mut tree = SampleSizeBox::inspect_bytes(bytes.clone()).tree;
    let mut rejected = None;
    for _ in 0..10_000 {
        let Some(id) = tree.omitted_ranges().first().map(|n| n.id) else {
            break;
        };
        let before = tree.nodes.len();
        match expand_omitted_range(&mut tree, &bytes, id, page) {
            Ok(_) => {}
            Err(err) => {
                assert_eq!(tree.nodes.len(), before, "rejected graft must not write");
                rejected = Some(err);
                break;
            }
        }
    }
    assert!(matches!(
        rejected,
        Some(ExpandError::Graft {
            source: GraftError::Budget,
            ..
        })
    ));
    assert!(tree.nodes.len() <= wire_codec::SyntaxTree::MAX_NODES);
    assert!(
        tree.is_partial(),
        "remaining ranges stay visible as partial"
    );
}

#[test]
fn review_query_resolver_rejects_unmaterialized_ambiguous_and_missing_targets() {
    use mp4_formats::inspect::{
        DEFAULT_PAGE_SIZE, PathExpandError, TableQueryError, expand_omitted_ranges_for_path,
        resolve_table_query,
    };

    let (moov, _) = build_oversized_three_track_moov(16_243, false);
    let mut tree = Mp4Box::inspect_bytes(moov.clone()).tree;

    // A single-table query must reject an untrusted endpoint before allocating.
    assert_eq!(
        resolve_table_query(&tree, "ctts.entries[0..4294967295]"),
        Err(TableQueryError::OutOfRange {
            start: 0,
            end: u32::MAX,
            total: 16_243
        })
    );
    let mut sparse = tree.clone();
    let id = sparse.find_by_path("ctts.entries[64..16243]").unwrap().id;
    sparse.nodes[id.index()].value = SyntaxValue::OmittedRange {
        start_index: 64,
        end_index: u32::MAX,
        total: u32::MAX,
    };
    let huge = "ctts.entries[0..4294967295]";
    assert_eq!(resolve_table_query(&sparse, huge).unwrap().pending, [id]);
    assert!(matches!(
        expand_omitted_ranges_for_path(&mut sparse, &moov, huge, DEFAULT_PAGE_SIZE),
        Err(PathExpandError::RangeTooLarge { .. })
    ));

    // A range matching an omitted wrapper's own name is not materialized (review #6).
    let q = resolve_table_query(&tree, "ctts.entries[64..90]").unwrap();
    assert!(!q.is_materialized());
    assert!(tree.find_by_path("ctts.entries[64..16243]").is_some());
    assert!(
        !resolve_table_query(&tree, "ctts.entries[64..16243]")
            .unwrap()
            .is_materialized()
    );

    // All three tracks carry `stsc`; a short query that fits several of them is ambiguous.
    match resolve_table_query(&tree, "stsc.entries[0]") {
        Err(TableQueryError::Ambiguous { candidates }) => {
            assert_eq!(candidates.len(), 3);
            assert!(candidates.iter().all(|c| c.contains("tracks[")));
        }
        other => panic!("expected ambiguity, got {other:?}"),
    }
    // Only the video track's `stco` is long enough for index 199.
    assert!(resolve_table_query(&tree, "stco.offsets[199]").is_ok());
    // Qualifying with the track removes the ambiguity.
    assert!(
        resolve_table_query(&tree, "tracks[1].stsc.entries[0]")
            .unwrap()
            .is_materialized()
    );

    // A trailing field that does not exist is rejected after expansion (review #10.4).
    assert!(matches!(
        expand_omitted_ranges_for_path(
            &mut tree,
            &moov,
            "ctts.entries[16242].nonexistent",
            DEFAULT_PAGE_SIZE
        ),
        Err(PathExpandError::Query(TableQueryError::MissingField {
            index: 16242,
            ..
        }))
    ));
    assert!(
        expand_omitted_ranges_for_path(
            &mut tree,
            &moov,
            "ctts.entries[16242].sample_offset",
            DEFAULT_PAGE_SIZE
        )
        .unwrap()
        .is_materialized()
    );

    // Ranges larger than the per-query budget are rejected instead of partially expanded.
    assert!(matches!(
        expand_omitted_ranges_for_path(
            &mut tree,
            &moov,
            "ctts.entries[0..5000]",
            DEFAULT_PAGE_SIZE
        ),
        Err(PathExpandError::RangeTooLarge {
            requested: 5000,
            ..
        })
    ));
    assert!(matches!(
        resolve_table_query(&tree, "ctts.entries[16243]"),
        Err(TableQueryError::OutOfRange { total: 16243, .. })
    ));
}

#[test]
fn review_saiz_and_saio_tables_are_bounded_and_expandable() {
    use mp4_formats::inspect::{DEFAULT_PAGE_SIZE, expand_omitted_ranges_for_path};

    let n = 500u32;
    let saiz = SampleAuxiliaryInformationSizesBox {
        full_header: FullBoxHeader::new(0, 0),
        aux_info_type: None,
        aux_info_type_parameter: None,
        default_sample_info_size: 0,
        sample_count: n,
        sample_info_sizes: (0..n).map(|i| i % 200).collect(),
    };
    let bytes = saiz.encode_to_bytes().unwrap();
    let rep = SampleAuxiliaryInformationSizesBox::inspect_bytes(bytes.clone());
    assert_eq!(
        rep.parsed.unwrap(),
        SampleAuxiliaryInformationSizesBox::decode_exact(bytes.clone()).unwrap()
    );
    let mut tree = rep.tree;
    assert!(tree.has_omitted_ranges());
    expand_omitted_ranges_for_path(
        &mut tree,
        &bytes,
        "sample_info_sizes[499]",
        DEFAULT_PAGE_SIZE,
    )
    .unwrap();
    assert_eq!(
        tree.find_by_path("sample_info_sizes[499]").unwrap().value,
        SyntaxValue::UInt(u64::from(499u32 % 200))
    );

    for version in [0u8, 1] {
        let saio = SampleAuxiliaryInformationOffsetsBox {
            full_header: FullBoxHeader::new(version, 0),
            aux_info_type: None,
            aux_info_type_parameter: None,
            offsets: (0..u64::from(n)).map(|i| 1000 + i * 8).collect(),
        };
        let bytes = saio.encode_to_bytes().unwrap();
        let rep = SampleAuxiliaryInformationOffsetsBox::inspect_bytes(bytes.clone());
        assert_eq!(
            rep.parsed.unwrap(),
            SampleAuxiliaryInformationOffsetsBox::decode_exact(bytes.clone()).unwrap()
        );
        let mut tree = rep.tree;
        assert!(tree.has_omitted_ranges());
        expand_omitted_ranges_for_path(&mut tree, &bytes, "offsets[499]", DEFAULT_PAGE_SIZE)
            .unwrap();
        assert_eq!(
            tree.find_by_path("offsets[499]").unwrap().value,
            SyntaxValue::UInt(1000 + 499 * 8)
        );
    }
}

#[test]
fn review_top_level_sidx_expands_using_mp4_box_header_size() {
    use mp4_formats::inspect::{DEFAULT_PAGE_SIZE, expand_omitted_ranges_for_path};

    let sidx = SegmentIndexBox {
        full_header: FullBoxHeader::new(0, 0),
        reference_id: 1,
        timescale: 1000,
        earliest_presentation_time: 0,
        first_offset: 0,
        references: (0..150u32)
            .map(|i| SegmentIndexReference {
                reference_type: false,
                referenced_size: 100 + i,
                subsegment_duration: 1000,
                starts_with_sap: true,
                sap_type: 1,
                sap_delta_time: 0,
            })
            .collect(),
    };
    let valid_bytes = encode_box(FourCC::SIDX, &sidx).unwrap();
    let rep = Mp4Box::inspect_bytes(valid_bytes.clone());
    assert!(rep.is_ok());
    let mut tree = rep.tree;
    assert!(
        expand_omitted_ranges_for_path(
            &mut tree,
            &valid_bytes,
            "references[149]",
            DEFAULT_PAGE_SIZE
        )
        .unwrap()
        .is_materialized()
    );
    assert_eq!(
        tree.find_by_path("references[149].word0.referenced_size")
            .unwrap()
            .value,
        SyntaxValue::UInt(249)
    );

    // Trailing byte inside top-level `mp4_box` fails `Mp4Box::inspect_bytes`, yet the valid
    // prefix expands using the declared size from `mp4_box > box_header`.
    let mut bad = valid_bytes.to_vec();
    let new_len = (bad.len() + 1) as u32;
    bad[0..4].copy_from_slice(&new_len.to_be_bytes());
    bad.push(0xAA);
    let bad_bytes = Bytes::from(bad);
    let rep = Mp4Box::inspect_bytes(bad_bytes.clone());
    assert!(rep.parsed.is_err());
    let mut tree = rep.tree;
    assert!(
        expand_omitted_ranges_for_path(&mut tree, &bad_bytes, "references[149]", DEFAULT_PAGE_SIZE)
            .unwrap()
            .is_materialized()
    );
    assert_eq!(
        tree.find_by_path("references[149].word0.referenced_size")
            .unwrap()
            .value,
        SyntaxValue::UInt(249)
    );
}

#[test]
fn review_multi_track_out_of_range_query_reports_out_of_range_not_ambiguous() {
    use mp4_formats::inspect::{TableQueryError, resolve_table_query};

    let (moov, _) = build_oversized_three_track_moov(16_243, false);
    let tree = Mp4Box::inspect_bytes(moov).tree;
    // Video track has 200 stsc entries, audio tracks have 1 each.
    assert_eq!(
        resolve_table_query(&tree, "stsc.entries[500]"),
        Err(TableQueryError::OutOfRange {
            start: 500,
            end: 501,
            total: 200,
        })
    );
}

#[test]
fn fiel_box_localizes_fields_and_cites_quicktime_extension() {
    use wire_codec::{BitHit, BitPos, RefRole};

    for (raw, expected) in [
        (
            [1u8, 0u8],
            FieldHandlingBox {
                field_count: 1,
                field_ordering: 0,
            },
        ),
        (
            [2u8, 9u8],
            FieldHandlingBox {
                field_count: 2,
                field_ordering: 9,
            },
        ),
    ] {
        let report = FieldHandlingBox::inspect_slice(&raw);
        let parsed = report.parsed.unwrap();
        assert_eq!(parsed, expected);
        assert_eq!(parsed, FieldHandlingBox::decode_exact(&raw[..]).unwrap());
        assert_eq!(&parsed.encode_to_bytes().unwrap()[..], &raw);

        let root = report.tree.root().unwrap();
        assert_eq!(root.span.byte_range(), 0..2);
        assert_eq!(
            root.semantics()
                .refs()
                .map(|r| (r.spec, r.clause, r.role))
                .collect::<Vec<_>>(),
            vec![(&media_standards::QUICKTIME, None, RefRole::Syntax)]
        );

        for (path, byte, val) in [
            ("field_count", 0usize, u64::from(raw[0])),
            ("field_ordering", 1usize, u64::from(raw[1])),
        ] {
            let node = report.tree.find_by_path(path).unwrap();
            assert_eq!(node.span.byte_range(), byte..byte + 1);
            assert_eq!(node.value, SyntaxValue::UInt(val));
            assert_eq!(
                report.tree.node_at_bit(BitPos::from_byte(byte)),
                BitHit::Node(node.id)
            );
            assert_eq!(
                node.semantics()
                    .refs()
                    .map(|r| (r.spec, r.clause, r.role))
                    .collect::<Vec<_>>(),
                vec![
                    (&media_standards::QUICKTIME, None, RefRole::ValueTable),
                    (&media_standards::QUICKTIME, None, RefRole::Syntax),
                ]
            );
        }
    }
    for (fields, detail, label) in [
        (1, 0, Some("Progressive")),
        (2, 1, Some("SequentialTopFirst")),
        (2, 6, Some("SequentialBottomFirst")),
        (2, 9, Some("InterleavedTopFirst")),
        (2, 14, Some("InterleavedBottomFirst")),
        (2, 2, None),
    ] {
        let report = FieldHandlingBox::inspect_slice(&[fields, detail]);
        assert_eq!(report.parsed.unwrap().field_ordering, detail);
        let node = report.tree.find_by_path("field_ordering").unwrap();
        assert_eq!(node.value_info().map(|v| v.label), label);
    }
}

#[test]
fn subtitle_sample_entries_webvtt_sample_cenc_wrap_and_senc_inspect() {
    use mp4_formats::boxes::{
        cenc::{
            SampleEncryptionBox, SampleEncryptionEntry, SampleEncryptionSubsample,
            TrackEncryptionBox,
        },
        stsd::{AvcSampleEntryKind, SampleDescriptionBox, SampleEntry},
        subtitle::{WebVttCueBox, WebVttSample},
    };
    use wire_codec::WireInspectWith;

    // 1. wvtt and stpp sample entries roundtrip + inspect
    let stsd = SampleDescriptionBox {
        full_header: FullBoxHeader::new(0, 0),
        entries: vec![
            SampleEntry::Wvtt {
                data_reference_index: 1,
                config: "WEBVTT".to_owned(),
                btrt: None,
            },
            SampleEntry::Stpp {
                data_reference_index: 1,
                namespace: "http://www.w3.org/ns/ttml".to_owned(),
                schema_location: String::new(),
                auxiliary_mime_types: "application/ttml+xml".to_owned(),
                btrt: None,
            },
        ],
    };
    let stsd_bytes = stsd.encode_to_bytes().unwrap();
    let stsd_rep = SampleDescriptionBox::inspect_bytes(stsd_bytes);
    assert!(stsd_rep.is_ok(), "tree:\n{}", stsd_rep.tree);
    assert_eq!(stsd_rep.parsed.unwrap(), stsd);

    // 2. WebVttSample vttc (iden/sttg/ctim/payl) and vtte empty cue
    let vtt_sample = WebVttSample {
        cues: vec![WebVttCueBox {
            id: Some("cue-1".to_owned()),
            settings: Some("align:middle".to_owned()),
            payload: "Hello subtitle".to_owned(),
            cue_time: Some("00:00:01.000".to_owned()),
        }],
        empty: false,
    };
    let vtt_bytes = vtt_sample.encode_to_bytes().unwrap();
    let vtt_rep = WebVttSample::inspect_bytes(vtt_bytes);
    assert!(vtt_rep.is_ok(), "tree:\n{}", vtt_rep.tree);
    assert_eq!(vtt_rep.parsed.unwrap(), vtt_sample);
    let payl_node = vtt_rep
        .tree
        .find_by_path("child_box[0].box_payload.cues[0].child_box[3].box_payload.payload")
        .unwrap_or_else(|| panic!("missing payload node in:\n{}", vtt_rep.tree));
    assert_eq!(
        payl_node.value,
        SyntaxValue::Text(std::borrow::Cow::Borrowed("Hello subtitle"))
    );

    let empty_bytes = WebVttSample::empty_cue().encode_to_bytes().unwrap();
    let empty_rep = WebVttSample::inspect_bytes(empty_bytes);
    assert!(empty_rep.is_ok());
    assert!(empty_rep.parsed.unwrap().empty);

    // 3. SampleEntry::into_encrypted & decrypted_inner for Avc + Opus under cenc & cbcs
    let avc = SampleEntry::Avc {
        kind: AvcSampleEntryKind::Avc1,
        visual: VisualSampleEntryHeader::new(1280, 720),
        avcc: Bytes::from_static(&[1, 100, 0, 31, 0xFF, 0xE0, 0]),
        pasp: None,
        btrt: None,
        visual_ext: VisualSampleExtensions::default(),
    };
    let opus = SampleEntry::Opus {
        audio: AudioSampleEntryHeader::new(2, 48_000),
        dops: Bytes::from_static(&[0; 11]),
        btrt: None,
        chnl: None,
    };
    for (entry, scheme, crypt, skip, iv_size, const_iv) in [
        (&avc, FourCC::CENC, 0u8, 0u8, 8u8, None),
        (
            &avc,
            FourCC::CBCS,
            1u8,
            9u8,
            0u8,
            Some(Bytes::from_static(&[0x11; 16])),
        ),
        (&opus, FourCC::CENC, 0u8, 0u8, 8u8, None),
        (
            &opus,
            FourCC::CBCS,
            0u8,
            0u8,
            0u8,
            Some(Bytes::from_static(&[0x22; 16])),
        ),
    ] {
        let tenc = TrackEncryptionBox {
            full_header: FullBoxHeader::new(u8::from(scheme == FourCC::CBCS), 0),
            default_crypt_byte_block: crypt,
            default_skip_byte_block: skip,
            default_is_protected: 1,
            default_per_sample_iv_size: iv_size,
            default_kid: [0xAB; 16],
            default_constant_iv: const_iv,
        };
        let wrapped = entry.into_encrypted(scheme, 0x0001_0000, tenc).unwrap();
        let stsd_enc = SampleDescriptionBox {
            full_header: FullBoxHeader::new(0, 0),
            entries: vec![wrapped],
        };
        let rep = SampleDescriptionBox::inspect_bytes(stsd_enc.encode_to_bytes().unwrap());
        assert!(rep.is_ok(), "tree:\n{}", rep.tree);
        let decoded = &rep.parsed.unwrap().entries[0];
        assert_eq!(decoded.decrypted_inner().unwrap().as_ref(), Some(entry));
    }

    // 4. SampleEncryptionBox::inspect_bytes_with path check
    let senc = SampleEncryptionBox::from_entries(
        true,
        &[SampleEncryptionEntry {
            iv: Bytes::from_static(&[1, 2, 3, 4, 5, 6, 7, 8]),
            subsamples: vec![SampleEncryptionSubsample {
                bytes_of_clear_data: 5,
                bytes_of_protected_data: 32,
            }],
        }],
    )
    .unwrap();
    let senc_bytes = senc.encode_to_bytes().unwrap();
    let senc_rep = SampleEncryptionBox::inspect_bytes_with(senc_bytes, 8);
    assert!(senc_rep.is_ok(), "tree:\n{}", senc_rep.tree);
    assert_eq!(senc_rep.parsed.unwrap(), senc);
    for (path, domain) in [
        ("payload", ValueDomain::Contextual),
        ("payload.entries[0].iv", ValueDomain::Bytes),
        ("payload.entries[0].subsample_count", ValueDomain::Numeric),
    ] {
        let node = senc_rep.tree.find_by_path(path).unwrap();
        assert_eq!(node.desc.semantics.domain, Some(domain), "{path}");
    }
    assert_eq!(
        senc_rep
            .tree
            .find_by_path("payload.entries[0].iv")
            .unwrap()
            .span
            .byte_range(),
        8..16
    );
    assert_eq!(
        senc_rep
            .tree
            .find_by_path("payload.entries[0].subsamples[0].bytes_of_clear_data")
            .unwrap()
            .value,
        SyntaxValue::UInt(5)
    );
}

#[test]
fn emsg_zero_timescale_schm_strict_utf8_stpp_btrt_and_tkhd_subtitle() {
    use mp4_formats::boxes::EventMessageBox;

    // emsg timescale == 0 rejected on encode and decode (v0 and v1).
    for version in [0u8, 1u8] {
        let bad = EventMessageBox {
            full_header: FullBoxHeader::new(version, 0),
            scheme_id_uri: "urn:test".to_owned(),
            value: "1".to_owned(),
            timescale: 0,
            presentation_time: 0,
            event_duration: 100,
            id: 1,
            message_data: Bytes::from_static(b"hi"),
        };
        assert!(encode_box(FourCC::EMSG, &bad).is_err());

        let mut valid = bad.clone();
        valid.timescale = 1_000;
        let mut raw = valid.encode_to_bytes().unwrap().to_vec();
        if version == 0 {
            // Skip FullBox (4) + "urn:test\0" (9) + "1\0" (2) = 15.
            raw[15..19].copy_from_slice(&0u32.to_be_bytes());
        } else {
            // Skip FullBox (4).
            raw[4..8].copy_from_slice(&0u32.to_be_bytes());
        }
        assert!(EventMessageBox::decode_exact(Bytes::from(raw)).is_err());
    }

    // SchemeTypeBox rejects missing NUL terminator and invalid UTF-8.
    let mut bad_schm = SchemeTypeBox {
        full_header: FullBoxHeader::new(0, 1),
        scheme_type: FourCC::CENC,
        scheme_version: 0x0001_0000,
        scheme_uri: Some("https://ok".to_owned()),
    }
    .encode_to_bytes()
    .unwrap()
    .to_vec();
    bad_schm.pop(); // remove trailing NUL
    assert!(SchemeTypeBox::decode_exact(Bytes::from(bad_schm.clone())).is_err());
    bad_schm.push(0xFF);
    bad_schm.push(0x00);
    assert!(SchemeTypeBox::decode_exact(Bytes::from(bad_schm)).is_err());

    // stpp with empty auxiliary_mime_types followed immediately by a 20-byte btrt box.
    let btrt = BitRateBox {
        buffer_size_db: 100,
        max_bitrate: 5_000,
        avg_bitrate: 4_000,
    };
    let mut stpp_payload = Vec::new();
    stpp_payload.extend_from_slice(&[0u8; 6]); // reserved
    stpp_payload.extend_from_slice(&1u16.to_be_bytes()); // data_ref_idx
    stpp_payload.extend_from_slice(b"http://www.w3.org/ns/ttml\0");
    stpp_payload.extend_from_slice(b"\0");
    stpp_payload.extend_from_slice(&encode_box(FourCC::BTRT, &btrt).unwrap());
    use wire_codec::WireInspectWith;
    let mut reader = wire_codec::ByteReader::new(Bytes::from(stpp_payload));
    let decoded = SampleEntry::decode_wire_with(&mut reader, (FourCC::STPP, 0)).unwrap();
    assert!(matches!(
        decoded,
        SampleEntry::Stpp {
            ref auxiliary_mime_types,
            btrt: Some(_),
            ..
        } if auxiliary_mime_types.is_empty()
    ));

    // TrackHeaderBox::default_subtitle has volume == 0.
    assert_eq!(TrackHeaderBox::default_subtitle(3, 0).volume, 0);
}
