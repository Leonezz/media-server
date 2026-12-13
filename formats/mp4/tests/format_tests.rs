use std::{io::Cursor, num::NonZeroU32};

use bytes::Bytes;
use mp4_formats::{
    boxes::{
        AudioSampleEntryHeader, AvcSampleEntryKind, BitRateBox, ChunkOffsetBox,
        CompactSampleSizeBox, CompositionOffsetBox, CttsEntries, CttsEntryV0, CttsEntryV1, EditBox,
        EditListBox, EditListEntry, FileTypeBox, HandlerBox, HandlerType, HevcSampleEntryKind,
        MediaBox, MediaHeaderBox, MediaInformationBox, MovieBox, MovieHeaderBox,
        PixelAspectRatioBox, SampleDescriptionBox, SampleEntry, SampleSizeBox, SampleSizeMode,
        SampleTableBox, SampleToChunkBox, StscEntry, SttsEntry, SyncSampleBox, TimeToSampleBox,
        TrackBox, TrackHeaderBox, VisualSampleEntryHeader,
    },
    descriptors::{
        DecoderConfigDescriptor, DescriptorTag, EsDescriptor, EsdsBox, ObjectTypeIndication,
        StreamType, read_expandable_size, write_expandable_size,
    },
    errors::Mp4FormatError,
    fourcc::FourCC,
    header::{BoxHeader, FullBoxHeader, encode_box, encode_raw_box, parse_child_boxes},
};
use wire_codec::{ByteReader, ByteWriter, WireDecode, WireEncode};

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
                    },
                },
            },
        }],
        has_mvex: false,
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
    assert!(!parsed_moov.has_mvex);
}
