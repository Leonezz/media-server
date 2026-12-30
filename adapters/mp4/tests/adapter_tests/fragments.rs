use std::collections::HashMap;

use mp4_adapter::{
    errors::Mp4AdapterError,
    fragment::{
        SampleDuration, TrackFragmentDefaults, index_fragment, index_fragment_with_durations,
        resolve_moof_samples, resolve_moof_samples_with_durations,
    },
};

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
        trgr: None,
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
        trgr: None,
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
        trgr: None,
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
        trgr: None,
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
                    trgr: None,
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

fn duration_track(track_id: u32) -> TrackFragmentDefaults {
    TrackFragmentDefaults {
        track_id,
        timescale: NonZeroU32::new(48_000).unwrap(),
        edit_shift_ns: 0,
        next_dts_ticks: Some(7),
        stsd_entry_count: 1,
        unsupported_essential_group: None,
    }
}

fn duration_moof() -> MovieFragmentBox {
    let wire = make_fmp4_fragment_default_base_moof(1, 2_048, &[(vec![0], 0, true)], 0, &[vec![0]]);
    let (_, payload) = extract_top_level_boxes(&wire).remove(0);
    MovieFragmentBox::decode_exact(payload).unwrap()
}

fn duration_run(offset: Option<i32>, duration: Option<u32>, size: Option<u32>) -> TrackRunBox {
    TrackRunBox {
        full_header: FullBoxHeader::new(0, 0),
        sample_count: 1,
        data_offset: offset,
        first_sample_flags: None,
        samples: vec![TrunSample {
            duration,
            size,
            ..Default::default()
        }],
    }
}

fn duration_defaults(track_id: u32, default_sample_duration: u32) -> TrackExtendsBox {
    TrackExtendsBox {
        full_header: FullBoxHeader::new(0, 0),
        track_id,
        default_sample_description_index: 1,
        default_sample_duration,
        default_sample_size: 0,
        default_sample_flags: SampleFlags::default(),
    }
}

#[test]
fn fragment_group_bindings_precede_row_filtering_and_dts_order() {
    use mp4_adapter::{
        fragment::index_fragment_with_visual_groups, inventory::VisualGroupDefaults,
    };
    use mp4_formats::boxes::{
        CompactSampleToGroupBox, SampleGroupDescriptionBox, SampleGroupMapping,
    };
    let mut moof = duration_moof();
    moof.trafs.truncate(1);
    let video = &mut moof.trafs[0];
    video.tfhd.default_sample_size = None;
    video.truns = vec![
        duration_run(Some(64), Some(5), Some(1)),
        // An unlocatable sample still occupies the middle slot.
        duration_run(None, Some(5), None),
        duration_run(Some(67), Some(5), Some(1)),
    ];
    video.sgpd.push(
        SampleGroupDescriptionBox::decode_exact(
            &b"\x02\0\0\0pasr\0\0\0\x08\0\0\0\0\0\0\0\x01\0\0\0\x04\0\0\0\x03"[..],
        )
        .unwrap(),
    );
    video.sbgp.push(SampleGroupMapping::Compact(
        CompactSampleToGroupBox::decode_exact(&b"\0\0\0\x80pasr\0\0\0\x01\x33\0\x90"[..]).unwrap(),
    ));
    let mut earlier = video.clone();
    earlier.tfdt.as_mut().unwrap().base_media_decode_time = 0;
    earlier.truns = vec![duration_run(Some(99), Some(5), Some(1))];
    earlier.sgpd.clear();
    earlier.sbgp.clear();
    moof.trafs.push(earlier);
    let mut tracks = HashMap::from([(1, duration_track(1))]);
    let (index, bound) = index_fragment_with_visual_groups(
        moof.encode_to_bytes().unwrap(),
        0,
        &mut tracks,
        &[],
        &HashMap::from([(1, VisualGroupDefaults::default())]),
        |_, _| {},
    )
    .unwrap();
    assert_eq!(bound.trafs[0].sbgp, moof.trafs[0].sbgp);
    assert_eq!(index.issues.len(), 1);
    assert_eq!(
        index
            .samples
            .iter()
            .map(|row| (
                row.sample.file_offset,
                row.visual_group.as_ref().map(|g| g.first_kind())
            ))
            .collect::<Vec<_>>(),
        [(99, None), (64, None), (67, Some(FourCC::PASR))]
    );
    let group = index.samples[2].visual_group.as_ref().unwrap();
    assert_eq!((group.unsupported, group.clean_aperture), (None, None));
    let ratio = group.pixel_aspect_ratio.unwrap();
    assert_eq!(
        (
            ratio.fragment_local,
            ratio.index,
            ratio.entry.h_spacing,
            ratio.entry.v_spacing
        ),
        (true, 1, 4, 3)
    );
    assert!(index.samples[2].after_gap);
}

#[test]
fn fragment_duration_binds_the_original_rows_before_dts_sorting() {
    use SampleDuration::{Fragment, Sample, Track};

    let offset = 1u64 << 34;
    let mut moof = duration_moof();
    let video = &mut moof.trafs[0];
    video.tfhd.default_sample_duration = Some(1_024);
    let mut explicit = duration_run(Some(100), Some(0), Some(1));
    explicit.samples.push(TrunSample {
        duration: Some(1_024),
        size: Some(1),
        ..Default::default()
    });
    explicit.sample_count = 2;
    video.truns = vec![explicit, duration_run(None, None, Some(1))];
    let mut later = video.clone();
    later.tfdt = None;
    later.tfhd.default_sample_duration = None;
    later.truns = vec![duration_run(Some(103), None, Some(1))];
    moof.trafs[1].tfhd.default_sample_duration = None;
    moof.trafs.push(later.clone());
    later.tfhd.default_sample_duration = Some(0);
    later.truns[0].data_offset = Some(104);
    moof.trafs.push(later);
    // The supplied table is in a different order than the fragment. Preserve
    // the actual first match even when a later entry has the same value.
    let trex = [
        duration_defaults(2, 0),
        duration_defaults(1, 1_024),
        duration_defaults(1, 1_024),
    ];
    let mut video = duration_track(1);
    let mut audio = duration_track(2);
    let mut tracks = HashMap::from([(1, video.clone()), (2, audio.clone())]);
    let mut observed = Vec::new();
    let strict = resolve_moof_samples_with_durations(
        &moof,
        offset,
        Some(&mut video),
        Some(&mut audio),
        &trex,
        |usage, result| observed.push((usage, result.unwrap().clone())),
    )
    .unwrap();
    let mut indexed = Vec::new();
    let index = index_fragment_with_durations(
        moof.encode_to_bytes().unwrap(),
        offset,
        &mut tracks,
        &trex,
        |usage, result| indexed.push((usage, result.unwrap().clone())),
    )
    .unwrap();
    assert_eq!(observed, indexed);
    assert_eq!(
        observed
            .iter()
            .map(|(d, _)| (d.track_id, d.traf, d.run, d.sample, d.duration))
            .collect::<Vec<_>>(),
        [
            (1, 0, 0, 0, Sample(0)),
            (1, 0, 0, 1, Sample(1_024)),
            (1, 0, 1, 0, Fragment(1_024)),
            (2, 1, 0, 0, Track { trex: 0, ticks: 0 }),
            (
                1,
                2,
                0,
                0,
                Track {
                    trex: 1,
                    ticks: 1_024
                }
            ),
            (1, 3, 0, 0, Fragment(0)),
        ]
    );
    for (usage, row) in &observed {
        assert_eq!(usage.moof_offset, offset);
        assert_eq!(usage.timescale, row.sample.clock.timescale);
        assert_eq!(usage.duration.ticks(), Some(row.sample.clock.duration));
        assert_eq!(usage.dts_ticks, Some(row.sample.clock.dts));
        assert_eq!(usage.file_offset, Some(row.sample.file_offset));
        assert_eq!(usage.size, Some(row.sample.size));
    }
    for (position, source) in [3, 0, 1, 2, 4, 5].into_iter().enumerate() {
        assert_eq!(index.samples[position], observed[source].1);
        assert_eq!(index.samples[position].source_row, source);
        assert_eq!(strict[position].sample, observed[source].1.sample);
    }
    assert_eq!(video.next_dts_ticks, Some(5_120));
    assert_eq!(audio.next_dts_ticks, Some(0));
    assert_eq!(tracks[&1].next_dts_ticks, video.next_dts_ticks);
    assert_eq!(tracks[&2].next_dts_ticks, audio.next_dts_ticks);
}

#[test]
fn fragment_duration_and_offsets_survive_independent_gaps_and_recoveries() {
    use SampleDuration::{Missing, Sample};

    let mut moof = duration_moof();
    moof.trafs.truncate(1);
    let first = &mut moof.trafs[0];
    first.tfhd.default_sample_duration = None;
    first.truns = vec![
        duration_run(Some(100), Some(5), Some(1)),
        duration_run(None, None, Some(1)),
        duration_run(None, Some(0), Some(1)),
    ];
    let mut second = first.clone();
    second.tfdt.as_mut().unwrap().base_media_decode_time = 50;
    second.tfhd.full_header.flags &= !TfhdFlags::DEFAULT_BASE_IS_MOOF;
    second.truns = vec![
        duration_run(None, Some(2), Some(1)),
        duration_run(None, Some(3), None),
        duration_run(None, Some(3), Some(1)),
        duration_run(Some(40), Some(3), Some(1)),
    ];
    moof.trafs.push(second);
    let mut video = duration_track(1);
    let mut tracks = HashMap::from([(1, video.clone())]);
    let mut prefix = Vec::new();
    let err =
        resolve_moof_samples_with_durations(&moof, 0, Some(&mut video), None, &[], |usage, row| {
            prefix.push((usage, row.map_err(|issue| issue.reason).cloned()))
        })
        .unwrap_err();
    assert!(matches!(err, Mp4AdapterError::FragmentLayout(issue)
        if (issue.traf, issue.run, issue.sample, issue.reason) == (0, 1, 0, "missing sample duration")));
    assert_eq!(video.next_dts_ticks, Some(7));
    assert_eq!(prefix.len(), 2);
    let payload = moof.encode_to_bytes().unwrap();
    let mut observed = Vec::new();
    let index =
        index_fragment_with_durations(payload.clone(), 0, &mut tracks, &[], |usage, row| {
            observed.push((usage, row.map_err(|issue| issue.reason).cloned()))
        })
        .unwrap();
    assert_eq!(&observed[..2], &prefix);
    assert_eq!(
        observed
            .iter()
            .map(|(d, row)| (d.file_offset, d.dts_ticks, d.duration, row.is_ok()))
            .collect::<Vec<_>>(),
        [
            (Some(100), Some(2_048), Sample(5), true),
            (Some(101), Some(2_053), Missing, false),
            (Some(102), None, Sample(0), false),
            (Some(103), Some(50), Sample(2), true),
            (Some(104), Some(52), Sample(3), false),
            (None, Some(55), Sample(3), false),
            (Some(143), Some(58), Sample(3), true),
        ]
    );
    assert_eq!(observed[1].0.duration.ticks(), None);
    assert_eq!(observed[4].0.size, None);
    assert_eq!(index.issues.len(), 2);
    assert!(index.trailing_gaps.is_empty());
    assert_eq!(index.samples.len(), 3);
    assert!(index.samples[0].after_gap && index.samples[1].after_gap);
    assert_eq!(
        index
            .samples
            .iter()
            .map(|row| row.source_row)
            .collect::<Vec<_>>(),
        [3, 6, 0],
    );
    assert_eq!(tracks[&1].next_dts_ticks, Some(61));

    // With observation disabled the same rows, bounded issues and advances survive.
    let mut plain = HashMap::from([(1, duration_track(1))]);
    let unobserved = index_fragment(payload, 0, &mut plain, &[]).unwrap();
    assert_eq!(unobserved.samples, index.samples);
    assert_eq!(unobserved.issues.len(), index.issues.len());
    assert_eq!(plain[&1].next_dts_ticks, tracks[&1].next_dts_ticks);
    assert!(matches!(
        resolve_moof_samples(&moof, 0, Some(&mut video), None, &[]),
        Err(Mp4AdapterError::FragmentLayout(issue)) if issue.reason == "missing sample duration"
    ));
    assert_eq!(video.next_dts_ticks, Some(7));
}

#[test]
fn fragment_duration_distinguishes_missing_defaults_from_truncated_input() {
    let mut moof = duration_moof();
    moof.trafs[0].tfhd.default_sample_duration = None;
    let payload = moof.encode_to_bytes().unwrap();
    // Only the unselected audio track has a default. The selected video
    // track cannot borrow it, including when that default is zero.
    let trex = [duration_defaults(2, 0)];
    let mut tracks = HashMap::from([(1, duration_track(1))]);
    let incomplete = payload.slice(..payload.len() - 1);
    assert!(
        index_fragment_with_durations(incomplete, 0, &mut tracks, &trex, |_, _| {
            panic!("an incomplete moof never reached layout");
        })
        .is_err()
    );
    assert_eq!(tracks[&1].next_dts_ticks, Some(7));

    let mut uses = Vec::new();
    let index = index_fragment_with_durations(payload, 0, &mut tracks, &trex, |usage, row| {
        uses.push((usage.track_id, usage.duration, row.unwrap_err().reason));
    })
    .unwrap();
    assert_eq!(
        uses,
        [(1, SampleDuration::Missing, "missing sample duration")]
    );
    assert_eq!(tracks[&1].next_dts_ticks, None);
    assert!(index.samples.is_empty());
    assert_eq!(index.issues.len(), 1);
}
