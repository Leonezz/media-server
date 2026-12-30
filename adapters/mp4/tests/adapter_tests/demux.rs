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
        trgr: None,
        edts: Some(EditBox {
            elst: Some(EditListBox {
                full_header: FullBoxHeader::new(0, 0),
                entries: vec![EditListEntry {
                    segment_duration: 200,
                    media_time: 1000,
                    media_rate_integer: 1,
                    media_rate_fraction: 0,
                }],
            }),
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
                    saiz: Vec::new(),
                    saio: Vec::new(),
                    senc: None,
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
        trgr: None,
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
                    saiz: Vec::new(),
                    saio: Vec::new(),
                    senc: None,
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
fn unknown_movie_duration_uses_edited_presentation_end_instead_of_decode_order() {
    let mut file = interleaved_avc_aac_file(1024);
    let (_, moov_bytes) = extract_top_level_boxes(&file).pop().unwrap();
    file.truncate(file.len() - moov_bytes.len() - 8);
    let mut moov = MovieBox::decode_exact(moov_bytes).unwrap();
    let ctts = moov.tracks[0].mdia.minf.stbl.ctts.as_mut().unwrap();
    let CttsEntries::V1(entries) = &mut ctts.entries else {
        unreachable!()
    };
    // After the 1000-tick edit, the first decoded picture presents last.
    // Its end is (3000 - 1000 + 1000) / 30000 = 100 ms before DTS normalization.
    entries[0].sample_offset = 3000;
    entries[1].sample_offset = 0;
    for (version, unknown) in [(0, 0), (0, u64::from(u32::MAX)), (1, u64::MAX)] {
        moov.mvhd.full_header.version = version;
        moov.mvhd.duration = unknown;
        let mut wire = file.clone();
        wire.extend(encode_box(FourCC::MOOV, &moov).unwrap());
        let demux = Mp4Demuxer::open(Cursor::new(wire), Mp4DemuxConfig::default()).unwrap();
        assert_eq!(demux.file_info().duration_ns, 100_000_000);
    }
}

#[test]
fn invalid_video_sample_preserves_track_position_and_nalu_source() {
    use mp4_adapter::errors::Mp4AdapterError;
    use wire_codec::WireCodecError;
    use yams_diagnostics::{DiagnosticReport, find_source};

    let mut file = interleaved_avc_aac_file(1024);
    let start = file.windows(4).position(|b| b == b"mdat").unwrap() + 4;
    file[start..start + 4].copy_from_slice(&64u32.to_be_bytes());
    let mut demux = Mp4Demuxer::open(Cursor::new(file), Mp4DemuxConfig::default()).unwrap();
    let error = loop {
        match demux.next_frame() {
            Ok(Some(_)) => continue,
            Ok(None) => panic!("corrupt sample was accepted"),
            Err(error) => break error,
        }
    };
    assert!(matches!(error, Mp4AdapterError::DecodeVideoSample(_)));
    assert!(matches!(
        find_source::<WireCodecError>(&error),
        Some(WireCodecError::UnexpectedEof { needed: 64, .. })
    ));
    let report = DiagnosticReport::capture(&error);
    assert_eq!(report.code(), "wire.unexpected_eof");
    let report = report.to_string();
    assert!(report.contains("mp4.decode_sample"));
    assert!(report.contains("track_id=1 description_index=1"));
    assert!(report.contains(&format!("file_offset={start}")));
    assert!(report.contains("codec.split_nalus"));
}

#[test]
fn indexed_samples_must_be_inside_mdat_even_if_they_fit_in_the_file() {
    let mut file = interleaved_avc_aac_file(1024);
    let marker = file.windows(4).position(|b| b == b"mdat").unwrap();
    file[marker..marker + 4].copy_from_slice(b"free");
    let mut demux = Mp4Demuxer::open(Cursor::new(&file), Mp4DemuxConfig::default()).unwrap();
    for _ in 0..3 {
        demux.next_frame().unwrap().unwrap();
    }
    assert!(
        demux
            .next_frame()
            .unwrap_err()
            .to_string()
            .contains("outside mdat")
    );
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
                        trgr: None,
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
                        tkhd: TrackHeaderBox::default_audio(2, 100),
                        tref: None,
                        trgr: None,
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
    let mut sources = Vec::new();
    let mut box_events: Vec<(mp4_formats::fourcc::FourCC, usize)> = Vec::new();
    demux
        .push_bytes_with_sources(
            &stream_bytes,
            &mut decoded,
            Some(&mut sources),
            |fourcc, _raw, box_frames| {
                box_events.push((fourcc, box_frames.len()));
            },
        )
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
    assert_eq!(sources.len(), decoded.len());
    assert_eq!(sources[0], None);
    assert!(sources[1..].iter().all(Option::is_some));
    let mut file = Mp4Demuxer::open(Cursor::new(&stream_bytes), Mp4DemuxConfig::default()).unwrap();
    let mut count = 0;
    while let Some(located) = file.next_frame_with_source().unwrap() {
        assert_eq!(located.source, sources[count]);
        count += 1;
        if let Some(source) = located.source {
            use media_core::sample::SamplePayload;
            let (index, span) = match source.payload {
                SamplePayload::Data { span, clock } => {
                    assert_eq!(
                        file.boxes()[located.fragment_box.unwrap()].box_type,
                        FourCC::MOOF
                    );
                    assert!(clock.duration > 0);
                    (located.media_box.unwrap(), span)
                }
                SamplePayload::Description(span) => (located.init_box, span),
                _ => panic!("unexpected in-band update"),
            };
            let b = file.boxes()[index];
            let start = b.start + span.offset;
            let end = start + u64::from(span.size);
            assert!(b.payload_start <= start && start < end && end <= b.end);
            if let MediaFrame::Audio { payload, .. } = located.frame {
                assert_eq!(
                    &stream_bytes[start as usize..end as usize],
                    payload.as_ref()
                );
            }
        }
    }
    assert_eq!(count, decoded.len());
    let info = file.file_info();
    let live_info = demux.file_info().unwrap();
    assert_eq!(
        info.total_audio_samples + info.total_video_samples,
        mdat_frames
    );
    assert_eq!(info.total_audio_samples, live_info.total_audio_samples);
    assert_eq!(info.total_video_samples, live_info.total_video_samples);
    assert!(info.duration_ns > 0);
    assert_eq!(info.duration_ns, live_info.duration_ns);
    file.rewind().unwrap();
    assert_eq!(file.file_info().total_audio_samples, 0);
}

#[test]
fn aac_edit_survives_remux_without_exposing_priming_or_padding_as_media() {
    check_aac_edit(640);
}

#[test]
fn open_ended_aac_edit_preserves_priming_until_the_actual_end_of_recording() {
    check_aac_edit(0);
}

fn check_aac_edit(duration: u64) {
    // Both access units decode to 1024 samples. Only the edit identifies
    // the audible interval, including a tail that is not a whole millisecond.
    let mut file = interleaved_avc_aac_file(1024);
    let (_, payload) = extract_top_level_boxes(&file).pop().unwrap();
    file.truncate(file.len() - payload.len() - 8);
    let mut moov = MovieBox::decode_exact(payload).unwrap();
    moov.tracks.remove(0);
    moov.mvhd.timescale = NonZeroU32::new(48_000).unwrap();
    moov.mvhd.duration = 0; // Unknown. A fallback to the last decoded sample would include padding.
    let audio = &mut moov.tracks[0];
    audio.mdia.mdhd.duration = 2048;
    audio.tkhd.duration = duration;
    audio.edts = Some(EditBox {
        elst: Some(EditListBox {
            full_header: FullBoxHeader::new(0, 0),
            entries: vec![EditListEntry {
                segment_duration: duration,
                media_time: 1024,
                media_rate_integer: 1,
                media_rate_fraction: 0,
            }],
        }),
    });
    file.extend(encode_box(FourCC::MOOV, &moov).unwrap());
    let audible = if duration == 0 { 1024 } else { duration };
    let remux = |wire: Vec<u8>, expected_ticks: u64| {
        let mut source = Mp4Demuxer::open(Cursor::new(wire), Default::default()).unwrap();
        assert_eq!(
            source.file_info().duration_ns,
            expected_ticks * 1_000_000_000 / 48_000
        );
        let mut standard = Cursor::new(Vec::new());
        let mut fragmented = Vec::new();
        let mut mp4 = Mp4Muxer::new(&mut standard);
        let mut fmp4 = Fmp4Muxer::new(&mut fragmented, Default::default());
        while let Some(frame) = source.next_frame().unwrap() {
            if frame.is_audio() {
                mp4.write_frame(&frame).unwrap();
                fmp4.write_frame(&frame).unwrap();
            }
        }
        assert_eq!(mp4.finish().unwrap().audio_frames, 2);
        assert_eq!(fmp4.finish().unwrap().audio_frames, 2);
        (standard.into_inner(), fragmented)
    };
    let check = |wire: &[u8]| {
        let moov = extract_top_level_boxes(wire)
            .into_iter()
            .find(|(kind, _)| *kind == FourCC::MOOV)
            .unwrap()
            .1;
        let movie = MovieBox::decode_exact(moov).unwrap();
        let track = &movie.tracks[0];
        let edit = &track
            .edts
            .as_ref()
            .expect("lost AAC presentation window")
            .elst
            .as_ref()
            .unwrap()
            .entries;
        assert_eq!(edit.len(), 1);
        assert_eq!(edit[0].media_time, 1024);
        assert_eq!(
            edit[0].segment_duration * 48_000,
            (if movie.has_mvex() { duration } else { audible })
                * u64::from(movie.mvhd.timescale.get())
        );
        if !movie.has_mvex() {
            assert_eq!(movie.mvhd.duration, edit[0].segment_duration);
            assert_eq!(track.mdia.mdhd.duration, 2048);
        }
    };
    let (standard, fragmented) = remux(file, audible);
    check(&standard);
    check(&fragmented);
    check(&remux(fragmented, duration).0);
}

#[test]
fn fragmented_recording_keeps_aac_priming_and_video_reordering_on_separate_clocks() {
    use codec_common::audio::AudioPresentation;
    use std::num::NonZeroU64;

    let frames = build_h264_and_opus_test_frames();
    for (video_dts, audio_dts, cts) in [
        (21_333_333, 0, 0_i64),
        (0, 45_333_334, 6_000),
        (33_333_333, 33_333_333, -3_000),
    ] {
        let mut bytes = Vec::new();
        let mut mux = Fmp4Muxer::new(&mut bytes, Fmp4MuxConfig::default());
        mux.write_frame(&frames[0]).unwrap();
        mux.write_frame(&aac_config()).unwrap();
        for i in 0..3 {
            let mut video = frames[2].clone();
            let MediaFrame::Video { frame_info, .. } = &mut video else {
                unreachable!()
            };
            let dts: u64 = video_dts + i * 33_333_333;
            frame_info.timestamp = MediaFrameTimestamp::new(
                dts.checked_add_signed(cts * 1_000_000_000 / 90_000)
                    .unwrap(),
                dts,
            );
            mux.write_frame(&video).unwrap();
            let mut audio = aac_frame(audio_dts + i * 21_333_333, ChannelLayout::Stereo);
            let MediaFrame::Audio { frame_info, .. } = &mut audio else {
                unreachable!()
            };
            if i == 0 {
                frame_info.presentation = Some(AudioPresentation {
                    skip_samples: 1024,
                    play_samples: NonZeroU64::new(1901),
                });
            }
            mux.write_frame(&audio).unwrap();
        }
        assert_eq!(mux.finish().unwrap().fragments_written, 3);
        let boxes = extract_top_level_boxes(&bytes);
        let init = MovieBox::decode_exact(boxes[1].1.clone()).unwrap();
        let video = &init.tracks[0];
        let audio = &init.tracks[1];
        let edits = &audio.edts.as_ref().unwrap().elst.as_ref().unwrap().entries;
        if cts < 0 {
            assert_eq!(edits.len(), 2);
            assert_eq!((edits[0].media_time, edits[0].segment_duration), (-1, 2624));
        } else {
            assert_eq!(edits.len(), 1);
        }
        let trim = edits.last().unwrap();
        assert_eq!((trim.media_time, trim.segment_duration), (1024, 1901));
        if cts <= 0 {
            assert!(video.edts.is_none());
        } else {
            let edits = &video.edts.as_ref().unwrap().elst.as_ref().unwrap().entries;
            assert_eq!(edits.len(), 1);
            assert_eq!((edits[0].media_time, edits[0].segment_duration), (6000, 0));
        }
        for (i, (_, raw)) in boxes
            .into_iter()
            .filter(|(t, _)| *t == FourCC::MOOF)
            .enumerate()
        {
            let moof = MovieFragmentBox::decode_exact(raw).unwrap();
            assert_eq!(moof.trafs.len(), 2);
            let base = |index: usize| moof.trafs[index].tfdt.unwrap().base_media_decode_time;
            assert_eq!(base(0), i as u64 * 3000 + cts.min(0).unsigned_abs());
            assert_eq!(base(1), i as u64 * 1024);
            let offset = moof.trafs[0].truns[0].samples[0].composition_time_offset;
            assert_eq!(offset.unwrap_or_default(), cts);
        }
    }
}

#[test]
fn a_finite_input_edit_cannot_end_a_live_publication() {
    use codec_common::audio::AudioPresentation;
    use std::num::NonZeroU64;

    let mut packet = aac_frame(0, ChannelLayout::Stereo);
    let MediaFrame::Audio { frame_info, .. } = &mut packet else {
        unreachable!()
    };
    frame_info.presentation = Some(AudioPresentation {
        skip_samples: 128,
        play_samples: NonZeroU64::new(768),
    });
    let mut direct = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
        expect_video: false,
        ..Default::default()
    })
    .unwrap();
    let mut cmaf = CmafSegmenter::new(CmafSegmenterConfig {
        expect_video: false,
        ..Default::default()
    })
    .unwrap();
    let mut stream = Vec::new();
    let mut events = Vec::new();
    for frame in [
        aac_config(),
        packet,
        aac_frame(21_333_333, ChannelLayout::Stereo),
    ] {
        if let Some(bytes) = direct.push_frame(&frame).unwrap() {
            stream.extend_from_slice(&bytes);
        }
        events.extend(cmaf.push_frame(&frame).unwrap());
    }
    if let Some(bytes) = direct.flush().unwrap() {
        stream.extend_from_slice(&bytes);
    }
    events.extend(cmaf.finish().unwrap());
    let CmafEvent::Init(init) = &events[0] else {
        panic!("missing CMAF init")
    };
    for wire in [stream.as_slice(), init.bytes.as_ref()] {
        let boxes = extract_top_level_boxes(wire);
        let movie = MovieBox::decode_exact(boxes[1].1.clone()).unwrap();
        assert!(movie.tracks[0].edts.is_none());
    }
    assert_eq!(direct.stats().audio_frames, 2);
    assert_eq!(cmaf.stats().audio_frames, 2);
}

#[test]
fn invalid_audio_edit_is_rejected_before_a_recording_accepts_the_packet() {
    use codec_common::audio::AudioPresentation;
    use std::num::NonZeroU64;

    let mut standard = Cursor::new(Vec::new());
    let mut fragmented = Vec::new();
    let mut mp4 = Mp4Muxer::new(&mut standard);
    let mut fmp4 = Fmp4Muxer::new(&mut fragmented, Default::default());
    mp4.write_frame(&aac_config()).unwrap();
    fmp4.write_frame(&aac_config()).unwrap();
    for (skip_samples, rate) in [(u64::MAX, SampleRate::Hz48000), (1024, SampleRate::Hz44100)] {
        let mut frame = aac_frame(0, ChannelLayout::Stereo);
        let MediaFrame::Audio { frame_info, .. } = &mut frame else {
            unreachable!()
        };
        frame_info.format.sample_rate = rate;
        frame_info.presentation = Some(AudioPresentation {
            skip_samples,
            play_samples: NonZeroU64::new(640),
        });
        assert!(mp4.write_frame(&frame).is_err());
        assert!(fmp4.write_frame(&frame).is_err());
        let mut queued = Cursor::new(Vec::new());
        let mut pending = Mp4Muxer::new(&mut queued);
        pending.write_frame(&frame).unwrap();
        assert!(pending.write_frame(&aac_config()).is_err());
        assert!(pending.finish().is_err());
        assert!(queued.into_inner().is_empty());
    }
    let valid = aac_frame(0, ChannelLayout::Stereo);
    mp4.write_frame(&valid).unwrap();
    fmp4.write_frame(&valid).unwrap();
    assert_eq!(mp4.finish().unwrap().audio_frames, 1);
    assert_eq!(fmp4.finish().unwrap().audio_frames, 1);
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
