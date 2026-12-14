use std::{io::Cursor, num::NonZeroU32};

use bytes::Bytes;
use mp4_formats::{
    box_type::{BoxSpec, BoxType},
    boxes::{
        AudioSampleEntryHeader, AvcSampleEntryKind, BitRateBox, ChunkOffsetBox,
        CompactSampleSizeBox, CompositionOffsetBox, CttsEntries, CttsEntryV0, CttsEntryV1,
        DataEntryUrlBox, DataEntryUrnBox, DataInformationBox, DataReferenceBox, DataReferenceEntry,
        EditBox, EditListBox, EditListEntry, FileTypeBox, FreeSpaceBox, HandlerBox, HandlerType,
        HevcSampleEntryKind, HintMediaHeaderBox, MediaBox, MediaDataBox, MediaHeaderBox,
        MediaHeaderVariant, MediaInformationBox, MetaBox, MovieBox, MovieExtendsBox,
        MovieExtendsHeaderBox, MovieFragmentBox, MovieFragmentHeaderBox, MovieHeaderBox,
        NullMediaHeaderBox, PixelAspectRatioBox, ProgressiveDownloadInfoBox,
        ProgressiveDownloadInfoEntry, SampleDependencyFlags, SampleDependencyTypeBox,
        SampleDescriptionBox, SampleEntry, SampleFlags, SampleGroupDescriptionBox,
        SampleGroupDescriptionEntry, SampleSizeBox, SampleSizeMode, SampleTableBox,
        SampleToChunkBox, SampleToGroupBox, SampleToGroupEntry, SoundMediaHeaderBox, StscEntry,
        SttsEntry, SubtitleMediaHeaderBox, SyncSampleBox, TfhdFlags, TimeToSampleBox, TrackBox,
        TrackExtendsBox, TrackFragmentBox, TrackFragmentDecodeTimeBox, TrackFragmentHeaderBox,
        TrackHeaderBox, TrackReferenceBox, TrackReferenceTypeBox, TrackRunBox, TrunFlags,
        TrunSample, UserDataBox, VideoMediaHeaderBox, VisualSampleEntryHeader,
    },
    descriptors::{
        DecoderConfigDescriptor, DescriptorTag, EsDescriptor, EsdsBox, ObjectTypeIndication,
        StreamType, read_expandable_size, write_expandable_size,
    },
    errors::Mp4FormatError,
    fourcc::FourCC,
    header::{BoxHeader, FullBoxHeader, RawBox, encode_box, encode_raw_box, parse_child_boxes},
};
use wire_codec::{
    ByteReader, ByteWriter, DisplayHint, NodeStatus, SyntaxValue, WireDecode, WireEncode,
    WireInspect,
};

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
        },
        SampleEntry::Avc {
            kind: AvcSampleEntryKind::Avc3,
            visual: visual.clone(),
            avcc: Bytes::from_static(&[1, 0x42, 0xC0, 0x1F, 0xFF, 0xE0, 0x00]),
            pasp: None,
            btrt: None,
        },
        SampleEntry::Hevc {
            kind: HevcSampleEntryKind::Hvc1,
            visual: visual.clone(),
            hvcc: Bytes::from_static(&[1, 2, 3, 4]),
            pasp: None,
            btrt,
        },
        SampleEntry::Av1 {
            visual: visual.clone(),
            av1c: Bytes::from_static(&[0x81, 0x04, 0x0C, 0x00]),
            pasp: None,
            btrt: None,
        },
        SampleEntry::Vp8 {
            visual: visual.clone(),
            vpcc: Bytes::from_static(&[1, 0, 0, 0, 0, 0, 0x08, 0, 0, 0, 0, 0]),
            pasp: None,
            btrt: None,
        },
        SampleEntry::Vp9 {
            visual,
            vpcc: Bytes::from_static(&[1, 0, 0, 0, 0, 10, 0x08, 1, 1, 1, 0, 0]),
            pasp: None,
            btrt: None,
        },
        SampleEntry::Mp4a {
            audio: AudioSampleEntryHeader::new(2, 48_000),
            esds: EsdsBox::from_aac_audio_specific_config(
                1,
                Bytes::from_static(&[0x11, 0x90]),
                128_000,
            ),
            btrt,
        },
        SampleEntry::Opus {
            audio: AudioSampleEntryHeader::new(2, 48_000),
            dops: Bytes::from_static(&[0, 2, 0x01, 0x38, 0, 0, 0xBB, 0x80, 0, 0, 0]),
            btrt: None,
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
            edts: Some(EditBox {
                elst: EditListBox {
                    full_header: FullBoxHeader::new(0, 0),
                    entries: vec![EditListEntry {
                        segment_duration: 1000,
                        media_time: 0,
                        media_rate_integer: 1,
                        media_rate_fraction: 0,
                    }],
                },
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
                    },
                },
            },
            udta: None,
            meta: None,
        }],
        mvex: None,
        udta: None,
        meta: None,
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
fn inspect_esds_descriptors_and_labels() {
    let asc = Bytes::from_static(&[0x11, 0x90]);
    let esds = EsdsBox::from_aac_audio_specific_config(2, asc.clone(), 128_000);
    let wire = esds.encode_to_bytes().unwrap();

    let rep = EsdsBox::inspect_bytes(wire);
    assert!(rep.is_ok());
    assert!(rep.tree.diagnostics.is_empty());

    let oti_node = rep
        .tree
        .nodes
        .iter()
        .find(|n| n.name() == "object_type_indication")
        .unwrap();
    assert_eq!(oti_node.meaning.as_deref(), Some("Mpeg4Audio"));

    let st_node = rep
        .tree
        .nodes
        .iter()
        .find(|n| n.name() == "stream_type")
        .unwrap();
    assert_eq!(st_node.meaning.as_deref(), Some("AudioStream"));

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
    };
    let aac_entry = SampleEntry::Mp4a {
        audio: AudioSampleEntryHeader::new(2, 48_000),
        esds: EsdsBox::from_aac_audio_specific_config(
            2,
            Bytes::from_static(&[0x11, 0x90]),
            128_000,
        ),
        btrt: None,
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
                edts: Some(EditBox {
                    elst: EditListBox {
                        full_header: FullBoxHeader::new(0, 0),
                        entries: vec![EditListEntry {
                            segment_duration: 2000,
                            media_time: 100,
                            media_rate_integer: 1,
                            media_rate_fraction: 0,
                        }],
                    },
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
                        },
                    },
                },
                udta: None,
                meta: None,
            },
            TrackBox {
                tkhd: TrackHeaderBox::default_audio(2, 2000),
                tref: None,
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
                | TrunFlags::FIRST_SAMPLE_FLAGS_PRESENT
                | TrunFlags::SAMPLE_DURATION_PRESENT
                | TrunFlags::SAMPLE_SIZE_PRESENT
                | TrunFlags::SAMPLE_FLAGS_PRESENT
                | TrunFlags::SAMPLE_COMPOSITION_TIME_OFFSETS_PRESENT,
        ),
        sample_count: 2,
        data_offset: Some(256),
        first_sample_flags: Some(SampleFlags::keyframe()),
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
        trafs: vec![TrackFragmentBox {
            tfhd,
            tfdt: Some(tfdt),
            truns: vec![trun_v1],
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
        children: vec![custom_raw.clone()],
    };
    assert_eq!(
        UserDataBox::inspect_bytes(udta.encode_to_bytes().unwrap())
            .parsed
            .unwrap(),
        udta
    );
    let meta = MetaBox {
        full_header: FullBoxHeader::new(0, 0),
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
