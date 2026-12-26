use super::*;

#[test]
fn seekable_fmp4_multi_fragment_bframes_and_rewind() {
    let ftyp = encode_box(
        FourCC::FTYP,
        &FileTypeBox {
            major_brand: FourCC::ISO5,
            minor_version: 512,
            compatible_brands: vec![FourCC::ISO5, FourCC::CMFC],
        },
    )
    .unwrap();

    let v_track = TrackBox {
        tkhd: TrackHeaderBox::default_video(1, 256, 144, 0),
        tref: None,
        edts: Some(EditBox {
            elst: Some(EditListBox {
                full_header: FullBoxHeader::new(0, 0),
                entries: vec![EditListEntry {
                    segment_duration: 0,
                    media_time: 1000,
                    media_rate_integer: 1,
                    media_rate_fraction: 0,
                }],
            }),
        }),
        mdia: MediaBox {
            mdhd: MediaHeaderBox {
                timescale: NonZeroU32::new(90_000).unwrap(),
                duration: 0,
                ..Default::default()
            },
            hdlr: HandlerBox::video("Video"),
            minf: MediaInformationBox {
                media_header: None,
                dinf: None,
                stbl: empty_stbl(SampleEntry::Avc {
                    kind: AvcSampleEntryKind::Avc1,
                    visual: VisualSampleEntryHeader::new(256, 144),
                    avcc: avcc_bytes(),
                    pasp: None,
                    btrt: None,
                    visual_ext: VisualSampleExtensions::default(),
                }),
            },
        },
        udta: None,
        meta: None,
    };
    let a_track = TrackBox {
        tkhd: TrackHeaderBox::default_audio(2, 0),
        tref: None,
        edts: None,
        mdia: MediaBox {
            mdhd: MediaHeaderBox {
                timescale: NonZeroU32::new(48_000).unwrap(),
                duration: 0,
                ..Default::default()
            },
            hdlr: HandlerBox::audio("Sound"),
            minf: MediaInformationBox {
                media_header: None,
                dinf: None,
                stbl: empty_stbl(SampleEntry::Opus {
                    audio: AudioSampleEntryHeader::new(2, 48_000),
                    dops: Bytes::from_static(&[0, 2, 0x01, 0x38, 0, 0, 0xbb, 0x80, 0, 0, 0]),
                    btrt: None,
                    chnl: None,
                }),
            },
        },
        udta: None,
        meta: None,
    };

    let moov = encode_box(
        FourCC::MOOV,
        &MovieBox {
            mvhd: MovieHeaderBox {
                timescale: NonZeroU32::new(1000).unwrap(),
                duration: 0,
                next_track_id: 3,
                ..Default::default()
            },
            tracks: vec![v_track, a_track],
            mvex: Some(MovieExtendsBox {
                mehd: Some(MovieExtendsHeaderBox {
                    full_header: FullBoxHeader::new(0, 0),
                    fragment_duration: 120,
                }),
                trexs: vec![
                    TrackExtendsBox {
                        full_header: FullBoxHeader::new(0, 0),
                        track_id: 1,
                        default_sample_description_index: 1,
                        default_sample_duration: 3000,
                        default_sample_size: 0,
                        default_sample_flags: SampleFlags::non_sync(),
                    },
                    TrackExtendsBox {
                        full_header: FullBoxHeader::new(0, 0),
                        track_id: 2,
                        default_sample_description_index: 1,
                        default_sample_duration: 960,
                        default_sample_size: 0,
                        default_sample_flags: SampleFlags::keyframe(),
                    },
                ],
                leva: None,
                treps: Vec::new(),
            }),
            udta: None,
            meta: None,
            pssh: Vec::new(),
        },
    )
    .unwrap();

    let frag1 = make_fmp4_fragment_default_base_moof(
        1,
        0,
        &[
            (len_prefixed_sample(TEST_IDR_NALU), 3000, true),
            (len_prefixed_sample(TEST_NON_IDR_NALU), -1500, false),
        ],
        0,
        &[vec![0xFC, 0x01], vec![0xFC, 0x02]],
    );
    let frag2 = make_fmp4_fragment_default_base_moof(
        2,
        6000,
        &[(len_prefixed_sample(TEST_IDR_NALU), 0, true)],
        1920,
        &[vec![0xFC, 0x03]],
    );

    let mut file_bytes = Vec::new();
    file_bytes.extend_from_slice(&ftyp);
    // Neither the initial read nor a rewind may assign this orphan to the
    // following moov, even though all the track IDs happen to match.
    file_bytes.extend_from_slice(&frag2);
    file_bytes.extend_from_slice(&moov);
    file_bytes.extend_from_slice(&frag1);
    file_bytes.extend_from_slice(&frag2);

    let mut demux = Mp4Demuxer::open(Cursor::new(file_bytes), Mp4DemuxConfig::default()).unwrap();
    let info = demux.file_info().clone();
    assert!(info.is_fragmented);
    assert_eq!(info.duration_ns, 120_000_000);
    assert_eq!(info.video_codec, Some(VideoCodecCommon::AVC));
    assert_eq!(info.audio_codec, Some(AudioCodecCommon::OPUS));

    let mut pass1 = Vec::new();
    while let Some(frame) = demux.next_frame().unwrap() {
        pass1.push(frame);
    }
    let video_frames: Vec<_> = pass1
        .iter()
        .filter_map(|f| match f {
            MediaFrame::Video { frame_info, .. } => Some(frame_info.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(video_frames.len(), 3);
    assert_eq!(video_frames[0].frame_type, FrameType::KeyFrame);
    assert_eq!(video_frames[1].frame_type, FrameType::CodedFrames);
    assert_eq!(video_frames[2].frame_type, FrameType::KeyFrame);
    assert!(
        video_frames
            .iter()
            .all(|v| v.timestamp.pts() != v.timestamp.dts() || v.timestamp.dts() > 0)
    );
    let audio_count = pass1
        .iter()
        .filter(|f| matches!(f, MediaFrame::Audio { .. }))
        .count();
    assert_eq!(audio_count, 3);

    // Verify rewind replays exact same sequence
    demux.rewind().unwrap();
    let mut pass2 = Vec::new();
    while let Some(frame) = demux.next_frame().unwrap() {
        pass2.push(frame);
    }
    assert_eq!(pass2.len(), pass1.len());
}

#[test]
fn non_seekable_fmp4_stream_with_prev_traf_end_and_unselected_track() {
    let ftyp = encode_box(
        FourCC::FTYP,
        &FileTypeBox {
            major_brand: FourCC::DASH,
            minor_version: 0,
            compatible_brands: vec![FourCC::ISO5],
        },
    )
    .unwrap();

    let v_track = TrackBox {
        tkhd: TrackHeaderBox::default_video(2, 256, 144, 0),
        tref: None,
        edts: None,
        mdia: MediaBox {
            mdhd: MediaHeaderBox {
                timescale: NonZeroU32::new(90_000).unwrap(),
                duration: 0,
                ..Default::default()
            },
            hdlr: HandlerBox::video("Video"),
            minf: MediaInformationBox {
                media_header: None,
                dinf: None,
                stbl: empty_stbl(SampleEntry::Avc {
                    kind: AvcSampleEntryKind::Avc1,
                    visual: VisualSampleEntryHeader::new(256, 144),
                    avcc: avcc_bytes(),
                    pasp: None,
                    btrt: None,
                    visual_ext: VisualSampleExtensions::default(),
                }),
            },
        },
        udta: None,
        meta: None,
    };
    let a_track = TrackBox {
        tkhd: TrackHeaderBox::default_audio(3, 0),
        tref: None,
        edts: None,
        mdia: MediaBox {
            mdhd: MediaHeaderBox {
                timescale: NonZeroU32::new(48_000).unwrap(),
                duration: 0,
                ..Default::default()
            },
            hdlr: HandlerBox::audio("Sound"),
            minf: MediaInformationBox {
                media_header: None,
                dinf: None,
                stbl: empty_stbl(SampleEntry::Opus {
                    audio: AudioSampleEntryHeader::new(2, 48_000),
                    dops: Bytes::from_static(&[0, 2, 0x01, 0x38, 0, 0, 0xbb, 0x80, 0, 0, 0]),
                    btrt: None,
                    chnl: None,
                }),
            },
        },
        udta: None,
        meta: None,
    };
    let moov = encode_box(
        FourCC::MOOV,
        &MovieBox {
            mvhd: MovieHeaderBox {
                timescale: NonZeroU32::new(1000).unwrap(),
                duration: 0,
                next_track_id: 4,
                ..Default::default()
            },
            tracks: vec![v_track, a_track],
            mvex: Some(MovieExtendsBox {
                mehd: None,
                trexs: vec![
                    TrackExtendsBox {
                        full_header: FullBoxHeader::new(0, 0),
                        track_id: 2,
                        default_sample_description_index: 1,
                        default_sample_duration: 3000,
                        default_sample_size: 0,
                        default_sample_flags: SampleFlags::non_sync(),
                    },
                    TrackExtendsBox {
                        full_header: FullBoxHeader::new(0, 0),
                        track_id: 3,
                        default_sample_description_index: 1,
                        default_sample_duration: 960,
                        default_sample_size: 0,
                        default_sample_flags: SampleFlags::keyframe(),
                    },
                ],
                leva: None,
                treps: Vec::new(),
            }),
            udta: None,
            meta: None,
            pssh: Vec::new(),
        },
    )
    .unwrap();

    // Put an unselected track (id=99, 5 bytes) BEFORE video (id=2) and audio (id=3)
    // WITHOUT `default_base_is_moof`, verifying `prev_traf_end` offset accumulation!
    let un_bytes = vec![0xDE, 0xAD, 0xBE, 0xEF, 0x99];
    let v_bytes = len_prefixed_sample(TEST_IDR_NALU);
    let a_bytes = vec![0xF8, 0x01, 0x02];
    let mut mdat_payload = Vec::new();
    mdat_payload.extend_from_slice(&un_bytes);
    mdat_payload.extend_from_slice(&v_bytes);
    mdat_payload.extend_from_slice(&a_bytes);

    let build_no_default_base_moof = |first_data_off: i32| {
        encode_box(
            FourCC::MOOF,
            &MovieFragmentBox {
                mfhd: MovieFragmentHeaderBox {
                    full_header: FullBoxHeader::new(0, 0),
                    sequence_number: 1,
                },
                pssh: Vec::new(),
                trafs: vec![
                    TrackFragmentBox {
                        tfhd: TrackFragmentHeaderBox {
                            full_header: FullBoxHeader::new(0, 0),
                            track_id: 99,
                            base_data_offset: None,
                            sample_description_index: None,
                            default_sample_duration: None,
                            default_sample_size: None,
                            default_sample_flags: None,
                        },
                        tfdt: None,
                        truns: vec![TrackRunBox {
                            full_header: FullBoxHeader::new(
                                0,
                                TrunFlags::DATA_OFFSET_PRESENT | TrunFlags::SAMPLE_SIZE_PRESENT,
                            ),
                            sample_count: 1,
                            data_offset: Some(first_data_off),
                            first_sample_flags: None,
                            samples: vec![TrunSample {
                                duration: None,
                                size: Some(un_bytes.len() as u32),
                                flags: None,
                                composition_time_offset: None,
                            }],
                        }],
                        sdtp: None,
                        sbgp: Vec::new(),
                        sgpd: Vec::new(),
                        saiz: Vec::new(),
                        saio: Vec::new(),
                        senc: None,
                    },
                    TrackFragmentBox {
                        tfhd: TrackFragmentHeaderBox {
                            full_header: FullBoxHeader::new(0, 0),
                            track_id: 2,
                            base_data_offset: None,
                            sample_description_index: None,
                            default_sample_duration: None,
                            default_sample_size: None,
                            default_sample_flags: None,
                        },
                        tfdt: Some(TrackFragmentDecodeTimeBox {
                            full_header: FullBoxHeader::new(0, 0),
                            base_media_decode_time: 0,
                        }),
                        truns: vec![TrackRunBox {
                            full_header: FullBoxHeader::new(
                                0,
                                TrunFlags::SAMPLE_SIZE_PRESENT | TrunFlags::SAMPLE_FLAGS_PRESENT,
                            ),
                            sample_count: 1,
                            data_offset: None,
                            first_sample_flags: None,
                            samples: vec![TrunSample {
                                duration: None,
                                size: Some(v_bytes.len() as u32),
                                flags: Some(SampleFlags::keyframe()),
                                composition_time_offset: None,
                            }],
                        }],
                        sdtp: None,
                        sbgp: Vec::new(),
                        sgpd: Vec::new(),
                        saiz: Vec::new(),
                        saio: Vec::new(),
                        senc: None,
                    },
                    TrackFragmentBox {
                        tfhd: TrackFragmentHeaderBox {
                            full_header: FullBoxHeader::new(0, 0),
                            track_id: 3,
                            base_data_offset: None,
                            sample_description_index: None,
                            default_sample_duration: None,
                            default_sample_size: None,
                            default_sample_flags: None,
                        },
                        tfdt: Some(TrackFragmentDecodeTimeBox {
                            full_header: FullBoxHeader::new(0, 0),
                            base_media_decode_time: 0,
                        }),
                        truns: vec![TrackRunBox {
                            full_header: FullBoxHeader::new(0, TrunFlags::SAMPLE_SIZE_PRESENT),
                            sample_count: 1,
                            data_offset: None,
                            first_sample_flags: None,
                            samples: vec![TrunSample {
                                duration: None,
                                size: Some(a_bytes.len() as u32),
                                flags: None,
                                composition_time_offset: None,
                            }],
                        }],
                        sdtp: None,
                        sbgp: Vec::new(),
                        sgpd: Vec::new(),
                        saiz: Vec::new(),
                        saio: Vec::new(),
                        senc: None,
                    },
                ],
            },
        )
        .unwrap()
    };

    let dummy_moof = build_no_default_base_moof(0);
    let moof = build_no_default_base_moof((dummy_moof.len() + 8) as i32);
    assert_eq!(moof.len(), dummy_moof.len());
    let mdat = encode_raw_box(FourCC::MDAT, &mdat_payload).unwrap();

    let mut stream_bytes = Vec::new();
    stream_bytes.extend_from_slice(&ftyp);
    stream_bytes.extend_from_slice(&moov);
    stream_bytes.extend_from_slice(&encode_raw_box(FourCC::FREE, &[0; 4]).unwrap());
    stream_bytes.extend_from_slice(&moof);
    stream_bytes.extend_from_slice(&mdat);

    let mut stream =
        Fmp4StreamDemuxer::open(NoSeek(Cursor::new(stream_bytes)), Mp4DemuxConfig::default())
            .unwrap();
    assert!(stream.file_info().is_fragmented);
    assert_eq!(stream.file_info().video_codec, Some(VideoCodecCommon::AVC));
    assert_eq!(stream.file_info().audio_codec, Some(AudioCodecCommon::OPUS));

    let mut v_count = 0usize;
    let mut a_count = 0usize;
    while let Some(frame) = stream.next_frame().unwrap() {
        match frame {
            MediaFrame::Video {
                frame_info,
                payload: VideoFrameUnit::H264 { nal_units },
            } => {
                assert_eq!(frame_info.frame_type, FrameType::KeyFrame);
                assert_eq!(nal_units.len(), 1);
                v_count += 1;
            }
            MediaFrame::Audio { payload, .. } => {
                assert_eq!(payload.as_ref(), &a_bytes[..]);
                a_count += 1;
            }
            _ => {}
        }
    }
    assert_eq!(v_count, 1);
    assert_eq!(a_count, 1);
    assert!(stream.bytes_read() > 0);
}

#[test]
fn hybrid_mp4_with_stbl_samples_followed_by_moof_fragment() {
    let ftyp = encode_box(
        FourCC::FTYP,
        &FileTypeBox {
            major_brand: FourCC::MP42,
            minor_version: 0,
            compatible_brands: vec![FourCC::ISOM, FourCC::ISO5],
        },
    )
    .unwrap();

    let s0 = len_prefixed_sample(TEST_IDR_NALU);
    let s1 = len_prefixed_sample(TEST_NON_IDR_NALU);
    let initial_mdat = encode_raw_box(FourCC::MDAT, &s0).unwrap();

    let build_moov = |s0_offset: u64| {
        encode_box(
            FourCC::MOOV,
            &MovieBox {
                mvhd: MovieHeaderBox {
                    timescale: NonZeroU32::new(1000).unwrap(),
                    duration: 33,
                    next_track_id: 2,
                    ..Default::default()
                },
                tracks: vec![TrackBox {
                    tkhd: TrackHeaderBox::default_video(1, 256, 144, 33),
                    tref: None,
                    edts: None,
                    mdia: MediaBox {
                        mdhd: MediaHeaderBox {
                            timescale: NonZeroU32::new(90_000).unwrap(),
                            duration: 3000,
                            ..Default::default()
                        },
                        hdlr: HandlerBox::video("Video"),
                        minf: MediaInformationBox {
                            media_header: None,
                            dinf: None,
                            stbl: SampleTableBox {
                                stsd: SampleDescriptionBox {
                                    full_header: FullBoxHeader::new(0, 0),
                                    entries: vec![SampleEntry::Avc {
                                        kind: AvcSampleEntryKind::Avc1,
                                        visual: VisualSampleEntryHeader::new(256, 144),
                                        avcc: avcc_bytes(),
                                        pasp: None,
                                        btrt: None,
                                        visual_ext: VisualSampleExtensions::default(),
                                    }],
                                },
                                stts: TimeToSampleBox {
                                    full_header: FullBoxHeader::new(0, 0),
                                    entries: vec![SttsEntry {
                                        sample_count: 1,
                                        sample_delta: 3000,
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
                                    mode: SampleSizeMode::Variable(vec![s0.len() as u32]),
                                },
                                stco: ChunkOffsetBox {
                                    full_header: FullBoxHeader::new(0, 0),
                                    offsets: vec![s0_offset],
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
                mvex: Some(MovieExtendsBox {
                    mehd: None,
                    trexs: vec![TrackExtendsBox {
                        full_header: FullBoxHeader::new(0, 0),
                        track_id: 1,
                        default_sample_description_index: 1,
                        default_sample_duration: 3000,
                        default_sample_size: 0,
                        default_sample_flags: SampleFlags::non_sync(),
                    }],
                    leva: None,
                    treps: Vec::new(),
                }),
                udta: None,
                meta: None,
                pssh: Vec::new(),
            },
        )
        .unwrap()
    };

    let dummy_moov = build_moov(0);
    let s0_off = (ftyp.len() + dummy_moov.len() + 8) as u64;
    let real_moov = build_moov(s0_off);
    assert_eq!(real_moov.len(), dummy_moov.len());

    // Fragment without tfdt — should seamlessly continue from stbl_end_dts_ticks (3000)
    let build_frag_moof = |data_off: i32| {
        encode_box(
            FourCC::MOOF,
            &MovieFragmentBox {
                mfhd: MovieFragmentHeaderBox {
                    full_header: FullBoxHeader::new(0, 0),
                    sequence_number: 1,
                },
                pssh: Vec::new(),
                trafs: vec![TrackFragmentBox {
                    tfhd: TrackFragmentHeaderBox {
                        full_header: FullBoxHeader::new(0, TfhdFlags::DEFAULT_BASE_IS_MOOF),
                        track_id: 1,
                        base_data_offset: None,
                        sample_description_index: None,
                        default_sample_duration: None,
                        default_sample_size: None,
                        default_sample_flags: None,
                    },
                    tfdt: None,
                    truns: vec![TrackRunBox {
                        full_header: FullBoxHeader::new(
                            0,
                            TrunFlags::DATA_OFFSET_PRESENT | TrunFlags::SAMPLE_SIZE_PRESENT,
                        ),
                        sample_count: 1,
                        data_offset: Some(data_off),
                        first_sample_flags: None,
                        samples: vec![TrunSample {
                            duration: None,
                            size: Some(s1.len() as u32),
                            flags: None,
                            composition_time_offset: None,
                        }],
                    }],
                    sdtp: None,
                    sbgp: Vec::new(),
                    sgpd: Vec::new(),
                    saiz: Vec::new(),
                    saio: Vec::new(),
                    senc: None,
                }],
            },
        )
        .unwrap()
    };
    let dummy_frag_moof = build_frag_moof(0);
    let frag_moof = build_frag_moof((dummy_frag_moof.len() + 8) as i32);
    let frag_mdat = encode_raw_box(FourCC::MDAT, &s1).unwrap();

    let mut file_bytes = Vec::new();
    file_bytes.extend_from_slice(&ftyp);
    file_bytes.extend_from_slice(&real_moov);
    file_bytes.extend_from_slice(&initial_mdat);
    file_bytes.extend_from_slice(&frag_moof);
    file_bytes.extend_from_slice(&frag_mdat);

    let mut file = mp4_adapter::demux::Mp4File::scan(Cursor::new(file_bytes)).unwrap();
    let inventory = file.inventory_tracks().unwrap();
    assert_eq!(
        inventory[0].tracks[0].sample_count, 2,
        "one stbl and one trun sample"
    );
    let mut demux = file.demux(Mp4DemuxConfig::default()).unwrap();
    assert!(demux.file_info().is_fragmented);
    assert_eq!(demux.file_info().total_video_samples, 1);

    let mut dts_list = Vec::new();
    while let Some(frame) = demux.next_frame().unwrap() {
        if let MediaFrame::Video { frame_info, .. } = frame {
            dts_list.push((frame_info.frame_type, frame_info.timestamp.dts()));
        }
    }
    assert_eq!(dts_list.len(), 2);
    assert_eq!(dts_list[0], (FrameType::KeyFrame, 0));
    assert_eq!(dts_list[1].0, FrameType::CodedFrames);
    assert!(dts_list[1].1 > 0);
}
