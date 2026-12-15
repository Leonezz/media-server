use super::*;

fn interleaved_avc_aac_file(last_audio_ticks: u32) -> Vec<u8> {
    let v0 = len_prefixed_sample(TEST_IDR_NALU);
    let v1 = len_prefixed_sample(TEST_NON_IDR_NALU);
    let a0 = vec![0x21u8, 0x00, 0x49, 0x90];
    let a1 = vec![0x21u8, 0x00, 0x49, 0x91];

    let ftyp = encode_box(
        FourCC::FTYP,
        &FileTypeBox {
            major_brand: FourCC::ISOM,
            minor_version: 512,
            compatible_brands: vec![FourCC::ISOM, FourCC::ISO2, FourCC::MP41],
        },
    )
    .unwrap();

    // Place mdat BEFORE moov intentionally; layout samples chunk-by-chunk.
    let mut mdat_payload = Vec::new();
    let v_chunk0_off = (ftyp.len() + 8) as u64;
    mdat_payload.extend_from_slice(&v0);
    mdat_payload.extend_from_slice(&v1);
    let a_chunk0_off = (ftyp.len() + 8 + mdat_payload.len()) as u64;
    mdat_payload.extend_from_slice(&a0);
    mdat_payload.extend_from_slice(&a1);
    let mdat = encode_raw_box(FourCC::MDAT, &mdat_payload).unwrap();

    let v_entry = SampleEntry::Avc {
        kind: AvcSampleEntryKind::Avc1,
        visual: VisualSampleEntryHeader::new(640, 360),
        avcc: avcc_bytes(),
        pasp: None,
        btrt: None,
        visual_ext: VisualSampleExtensions::default(),
    };
    let a_entry = SampleEntry::Mp4a {
        audio: AudioSampleEntryHeader::new(2, 48_000),
        esds: EsdsBox::from_aac_audio_specific_config(1, Bytes::from_static(&[0x11, 0x90]), 96_000),
        btrt: None,
        chnl: None,
    };

    // Video: timescale=30_000, step=1000 (33.33ms), ctts v1 sample 0 = -1000, sample 1 = +2000;
    // elst starts at media_time=1000 so sample 0 dts = -33.33ms -> normalized to >= 0!
    let v_track = TrackBox {
        tkhd: TrackHeaderBox::default_video(1, 640, 360, 200),
        tref: None,
        edts: Some(EditBox {
            elst: EditListBox {
                full_header: FullBoxHeader::new(0, 0),
                entries: vec![EditListEntry {
                    segment_duration: 200,
                    media_time: 1000,
                    media_rate_integer: 1,
                    media_rate_fraction: 0,
                }],
            },
        }),
        mdia: MediaBox {
            mdhd: MediaHeaderBox {
                timescale: NonZeroU32::new(30_000).unwrap(),
                duration: 2000,
                ..Default::default()
            },
            hdlr: HandlerBox::video("VideoHandler"),
            minf: MediaInformationBox {
                media_header: None,
                dinf: None,
                stbl: SampleTableBox {
                    stsd: SampleDescriptionBox {
                        full_header: FullBoxHeader::new(0, 0),
                        entries: vec![v_entry],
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
                        entries: CttsEntries::V1(vec![
                            CttsEntryV1 {
                                sample_count: 1,
                                sample_offset: -1000,
                            },
                            CttsEntryV1 {
                                sample_count: 1,
                                sample_offset: 2000,
                            },
                        ]),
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
                        mode: SampleSizeMode::Variable(vec![v0.len() as u32, v1.len() as u32]),
                    },
                    stco: ChunkOffsetBox {
                        full_header: FullBoxHeader::new(0, 0),
                        offsets: vec![v_chunk0_off],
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
    };

    // Two 48 kHz AAC packets. An encoder may trim padding from the final packet.
    let a_track = TrackBox {
        tkhd: TrackHeaderBox::default_audio(2, 200),
        tref: None,
        edts: None,
        mdia: MediaBox {
            mdhd: MediaHeaderBox {
                timescale: NonZeroU32::new(48_000).unwrap(),
                duration: 1024 + u64::from(last_audio_ticks),
                ..Default::default()
            },
            hdlr: HandlerBox::audio("AudioHandler"),
            minf: MediaInformationBox {
                media_header: None,
                dinf: None,
                stbl: SampleTableBox {
                    stsd: SampleDescriptionBox {
                        full_header: FullBoxHeader::new(0, 0),
                        entries: vec![a_entry],
                    },
                    stts: TimeToSampleBox {
                        full_header: FullBoxHeader::new(0, 0),
                        entries: vec![
                            SttsEntry {
                                sample_count: 1,
                                sample_delta: 1024,
                            },
                            SttsEntry {
                                sample_count: 1,
                                sample_delta: last_audio_ticks,
                            },
                        ],
                    },
                    ctts: None,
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
                        mode: SampleSizeMode::Variable(vec![a0.len() as u32, a1.len() as u32]),
                    },
                    stco: ChunkOffsetBox {
                        full_header: FullBoxHeader::new(0, 0),
                        offsets: vec![a_chunk0_off],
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
    };

    let moov = encode_box(
        FourCC::MOOV,
        &MovieBox {
            mvhd: MovieHeaderBox {
                timescale: NonZeroU32::new(1000).unwrap(),
                duration: 200,
                next_track_id: 3,
                ..Default::default()
            },
            tracks: vec![v_track, a_track],
            mvex: None,
            udta: None,
            meta: None,
            pssh: Vec::new(),
        },
    )
    .unwrap();

    let mut file_bytes = Vec::new();
    file_bytes.extend_from_slice(&ftyp);
    file_bytes.extend_from_slice(&mdat);
    file_bytes.extend_from_slice(&moov);
    file_bytes
}

#[test]
fn h264_aac_mdat_before_moov_with_ctts_v1_elst_interleaving_and_rewind() {
    let file_bytes = interleaved_avc_aac_file(1024);
    let mut demux = Mp4Demuxer::open(Cursor::new(file_bytes), Mp4DemuxConfig::default()).unwrap();
    let info = demux.file_info().clone();
    assert_eq!(info.video_codec, Some(VideoCodecCommon::AVC));
    assert_eq!(info.audio_codec, Some(AudioCodecCommon::AAC));
    assert_eq!(info.width, Some(256));
    assert!(info.height.is_some_and(|h| h > 0));
    assert_eq!(info.total_video_samples, 2);
    assert_eq!(info.total_audio_samples, 2);
    assert!(info.has_b_frames);

    let mut frames = Vec::new();
    while let Some(f) = demux.next_frame().unwrap() {
        frames.push(f);
    }
    // Startup: Metadata + VideoConfig + AudioConfig + 4 coded media frames
    assert_eq!(frames.len(), 7);
    assert!(matches!(frames[0], MediaFrame::Metadata { .. }));
    assert!(matches!(
        frames[1],
        MediaFrame::VideoConfig {
            config: ref cfg,
            ..
        } if matches!(cfg.as_ref(), VideoConfig::H264(_))
    ));
    assert!(matches!(
        frames[2],
        MediaFrame::AudioConfig {
            config: ref cfg,
            ..
        } if matches!(cfg.as_ref(), AudioConfig::AAC(_))
    ));

    // Coded frames must be emitted in non-decreasing DTS order, with v0 shifted to DTS=33_333_333, PTS=0.
    let mut prev_dts = 0u64;
    let mut video_keyflags = Vec::new();
    for f in &frames[3..] {
        let dts = match f {
            MediaFrame::Video { frame_info, .. } => frame_info.timestamp.dts(),
            MediaFrame::Audio { frame_info, .. } => frame_info.timestamp_nano,
            _ => unreachable!("unexpected non-media frame"),
        };
        assert!(dts >= prev_dts, "DTS decreased: {prev_dts} -> {dts}");
        prev_dts = dts;
        if let MediaFrame::Video { frame_info, .. } = f {
            video_keyflags.push(frame_info.frame_type);
        }
    }
    assert_eq!(
        video_keyflags,
        vec![FrameType::KeyFrame, FrameType::CodedFrames]
    );

    // Rewind re-queues startup frames and replays identical frame count
    demux.rewind().unwrap();
    let mut replayed = 0usize;
    while demux.next_frame().unwrap().is_some() {
        replayed += 1;
    }
    assert_eq!(replayed, 7);
}

#[test]
fn hevc_and_opus_demux_and_empty_stss_defaults_to_sync() {
    // Valid 4-byte length-prefixed HEVC slice sample (header 0x26 0x01 = IDR_W_RADL + dummy RBSP)
    let v0 = len_prefixed_sample(&[0x26, 0x01, 0xAF, 0x08, 0x80]);
    let a0 = vec![0xF8u8, 0xFF, 0xFE];

    let ftyp = encode_box(
        FourCC::FTYP,
        &FileTypeBox {
            major_brand: FourCC::ISOM,
            minor_version: 512,
            compatible_brands: vec![FourCC::ISOM],
        },
    )
    .unwrap();

    let dops_box = OpusSpecificBox::from(
        &codec_opus::head::OpusHead::with_channels_and_sample_rate(2, 48_000, 312).unwrap(),
    );
    let dops_bytes = dops_box.encode_to_bytes().unwrap();

    // Compute moov size first, then patch chunk offsets cleanly.
    let build_moov = |v_off: u64, a_off: u64| {
        encode_box(
            FourCC::MOOV,
            &MovieBox {
                mvhd: MovieHeaderBox::default(),
                tracks: vec![
                    TrackBox {
                        tkhd: TrackHeaderBox::default_video(1, 640, 360, 100),
                        tref: None,
                        edts: None,
                        mdia: MediaBox {
                            mdhd: MediaHeaderBox::default(),
                            hdlr: HandlerBox::video("Video"),
                            minf: MediaInformationBox {
                                media_header: None,
                                dinf: None,
                                stbl: SampleTableBox {
                                    stsd: SampleDescriptionBox {
                                        full_header: FullBoxHeader::new(0, 0),
                                        entries: vec![SampleEntry::Hevc {
                                            kind: HevcSampleEntryKind::Hvc1,
                                            visual: VisualSampleEntryHeader::new(640, 360),
                                            hvcc: hvcc_bytes(),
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
                                        mode: SampleSizeMode::Variable(vec![v0.len() as u32]),
                                    },
                                    stco: ChunkOffsetBox {
                                        full_header: FullBoxHeader::new(0, 0),
                                        offsets: vec![v_off],
                                    },
                                    stss: None, // absent => sync sample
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
                        tkhd: TrackHeaderBox::default_audio(2, 100),
                        tref: None,
                        edts: None,
                        mdia: MediaBox {
                            mdhd: MediaHeaderBox {
                                timescale: NonZeroU32::new(48_000).unwrap(),
                                ..Default::default()
                            },
                            hdlr: HandlerBox::audio("Audio"),
                            minf: MediaInformationBox {
                                media_header: None,
                                dinf: None,
                                stbl: SampleTableBox {
                                    stsd: SampleDescriptionBox {
                                        full_header: FullBoxHeader::new(0, 0),
                                        entries: vec![SampleEntry::Opus {
                                            audio: AudioSampleEntryHeader::new(2, 48_000),
                                            dops: dops_bytes.clone(),
                                            btrt: None,
                                            chnl: None,
                                        }],
                                    },
                                    stts: TimeToSampleBox {
                                        full_header: FullBoxHeader::new(0, 0),
                                        entries: vec![SttsEntry {
                                            sample_count: 1,
                                            sample_delta: 960,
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
                                        mode: SampleSizeMode::Variable(vec![a0.len() as u32]),
                                    },
                                    stco: ChunkOffsetBox {
                                        full_header: FullBoxHeader::new(0, 0),
                                        offsets: vec![a_off],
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
                pssh: Vec::new(),
            },
        )
        .unwrap()
    };

    let dummy_moov = build_moov(0, 0);
    let mdat_base = (ftyp.len() + dummy_moov.len() + 8) as u64;
    let real_moov = build_moov(mdat_base, mdat_base + v0.len() as u64);
    assert_eq!(real_moov.len(), dummy_moov.len());

    let mut mdat_payload = Vec::new();
    mdat_payload.extend_from_slice(&v0);
    mdat_payload.extend_from_slice(&a0);
    let mdat = encode_raw_box(FourCC::MDAT, &mdat_payload).unwrap();

    let mut file_bytes = Vec::new();
    file_bytes.extend_from_slice(&ftyp);
    file_bytes.extend_from_slice(&real_moov);
    file_bytes.extend_from_slice(&mdat);

    let mut demux = Mp4Demuxer::open(Cursor::new(file_bytes), Mp4DemuxConfig::default()).unwrap();
    let info = demux.file_info().clone();
    assert_eq!(info.video_codec, Some(VideoCodecCommon::HEVC));
    assert_eq!(info.audio_codec, Some(AudioCodecCommon::OPUS));

    let mut seen_hevc_cfg = false;
    let mut seen_opus_cfg = false;
    let mut seen_hevc_frame = false;
    let mut seen_opus_frame = false;
    while let Some(frame) = demux.next_frame().unwrap() {
        match frame {
            MediaFrame::VideoConfig { config, .. }
                if matches!(config.as_ref(), VideoConfig::Hevc(_)) =>
            {
                seen_hevc_cfg = true;
            }
            MediaFrame::AudioConfig { config, .. }
                if matches!(config.as_ref(), AudioConfig::Opus(_)) =>
            {
                seen_opus_cfg = true;
            }
            MediaFrame::Video {
                frame_info,
                payload: VideoFrameUnit::Hevc { .. },
            } => {
                assert_eq!(frame_info.frame_type, FrameType::KeyFrame);
                seen_hevc_frame = true;
            }
            MediaFrame::Audio { frame_info, .. }
                if frame_info.codec_id == AudioCodecCommon::OPUS =>
            {
                seen_opus_frame = true;
            }
            _ => {}
        }
    }
    assert!(seen_hevc_cfg && seen_opus_cfg && seen_hevc_frame && seen_opus_frame);
}

#[test]
fn traced_demux_reports_exact_frames_per_box_and_codec_support_helpers() {
    use codec_common::{audio::AudioCodecCommon, video::VideoCodecCommon};
    use mp4_adapter::track::{supports_audio_codec, supports_video_codec};

    assert!(supports_video_codec(VideoCodecCommon::AVC));
    assert!(supports_video_codec(VideoCodecCommon::HEVC));
    assert!(supports_audio_codec(AudioCodecCommon::AAC));
    assert!(supports_audio_codec(AudioCodecCommon::OPUS));

    let frames = build_h264_and_opus_test_frames();
    let mut mux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig::default()).unwrap();
    let mut stream_bytes = Vec::new();
    for frame in &frames {
        if let Some(out) = mux.push_frame(frame).unwrap() {
            stream_bytes.extend_from_slice(&out);
        }
    }
    if let Some(tail) = mux.flush().unwrap() {
        stream_bytes.extend_from_slice(&tail);
    }

    let mut demux = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig::default());
    let mut decoded = Vec::new();
    let mut box_events: Vec<(mp4_formats::fourcc::FourCC, usize)> = Vec::new();
    demux
        .push_bytes_traced(&stream_bytes, &mut decoded, |fourcc, _raw, box_frames| {
            box_events.push((fourcc, box_frames.len()));
        })
        .unwrap();
    demux.finish_eof().unwrap();

    assert!(
        box_events
            .iter()
            .any(|(cc, count)| *cc == mp4_formats::fourcc::FourCC::MOOV && *count >= 2)
    );
    assert!(
        box_events
            .iter()
            .all(|(cc, count)| *cc != mp4_formats::fourcc::FourCC::MOOF || *count == 0)
    );
    let mdat_frames: usize = box_events
        .iter()
        .filter(|(cc, _)| *cc == mp4_formats::fourcc::FourCC::MDAT)
        .map(|(_, count)| *count)
        .sum();
    let total_box_frames: usize = box_events.iter().map(|(_, count)| *count).sum();
    assert!(mdat_frames > 0);
    assert_eq!(total_box_frames, decoded.len());
}

#[test]
fn trimmed_aac_tail_survives_mp4_and_fragmented_remux() {
    let mut source = Mp4Demuxer::open(
        Cursor::new(interleaved_avc_aac_file(768)),
        Mp4DemuxConfig::default(),
    )
    .unwrap();
    let mut file = Cursor::new(Vec::new());
    let mut live = Vec::new();
    let mut mp4 = Mp4Muxer::new(&mut file);
    let mut fmp4 = Fmp4Muxer::new(&mut live, Fmp4MuxConfig::default());
    while let Some(frame) = source.next_frame().unwrap() {
        if matches!(
            frame,
            MediaFrame::AudioConfig { .. } | MediaFrame::Audio { .. }
        ) {
            mp4.write_frame(&frame).unwrap();
            fmp4.write_frame(&frame).unwrap();
        }
    }
    mp4.finish().unwrap();
    fmp4.finish().unwrap();
    let file = file.into_inner();
    let moov = extract_top_level_boxes(&file)
        .into_iter()
        .find(|(kind, _)| *kind == FourCC::MOOV)
        .unwrap()
        .1;
    let movie = MovieBox::decode_exact(moov).unwrap();
    assert_eq!(movie.tracks[0].mdia.mdhd.duration, 1024 + 768);
    let moof = extract_top_level_boxes(&live)
        .into_iter()
        .find(|(kind, _)| *kind == FourCC::MOOF)
        .unwrap()
        .1;
    let fragment = MovieFragmentBox::decode_exact(moof).unwrap();
    let traf = &fragment.trafs[0];
    assert_eq!(
        traf.truns[0]
            .samples
            .last()
            .unwrap()
            .duration
            .or(traf.tfhd.default_sample_duration),
        Some(768)
    );
}
