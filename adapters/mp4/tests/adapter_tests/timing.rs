use super::*;

#[test]
fn mp4_does_not_replace_an_unrepresentable_composition_offset_with_zero() {
    let base = build_h264_and_opus_test_frames();
    // The unsigned offset fits v0 in the second case, but the following
    // negative offset requires the entire table to use signed v1 entries.
    for (first_pts, signed) in [(48_000_000_000_000, false), (24_000_000_000_000, true)] {
        let mut output = Cursor::new(Vec::new());
        let mut mux = Mp4Muxer::new(&mut output);
        mux.write_frame(&base[0]).unwrap();
        let mut frame = base[2].clone();
        let MediaFrame::Video { frame_info, .. } = &mut frame else {
            unreachable!()
        };
        frame_info.timestamp = MediaFrameTimestamp::new(first_pts, 0);
        mux.write_frame(&frame).unwrap();
        if signed {
            let mut next = base[5].clone();
            let MediaFrame::Video { frame_info, .. } = &mut next else {
                unreachable!()
            };
            frame_info.timestamp = MediaFrameTimestamp::new(1, 33_333_333);
            mux.write_frame(&next).unwrap();
        }
        assert!(matches!(
            mux.finish(),
            Err(mp4_adapter::errors::Mp4AdapterError::InvalidSampleTable(_))
        ));
    }
}

#[test]
fn zero_aac_timescale_is_rejected_before_any_muxer_accepts_the_config() {
    use codec_aac::mpeg4_configuration::audio_specific_config::{
        AudioSpecificConfig, sampling_frequency_index::SamplingFrequencyIndex,
    };
    let mut asc = AudioSpecificConfig::decode_exact(Bytes::from_static(&[0x11, 0x90])).unwrap();
    asc.sampling_frequency_index = SamplingFrequencyIndex::Escape;
    asc.sampling_frequency = Some(0);
    let config = AudioConfig::from(asc);
    let frame = MediaFrame::AudioConfig {
        timestamp_nano: 0,
        audio_format: config.audio_format().unwrap(),
        config: Box::new(config),
    };
    let mut file = Cursor::new(Vec::new());
    let mut fragmented = Vec::new();
    assert!(Mp4Muxer::new(&mut file).write_frame(&frame).is_err());
    assert!(
        Fmp4Muxer::new(&mut fragmented, Fmp4MuxConfig::default())
            .write_frame(&frame)
            .is_err()
    );
    assert!(file.into_inner().is_empty() && fragmented.is_empty());
}

#[test]
fn delayed_b_frames_are_inside_the_mp4_presentation_edit_through_eos() {
    // 120 fps with two frames of decoder delay. The reference picture with
    // the greatest PTS precedes the last B-frame in decode order.
    let base = build_h264_and_opus_test_frames();
    for order in [&[0, 3, 1, 2][..], &[0, 3, 1, 2, 6, 4, 5, 9, 7, 8, 11, 10]] {
        let mut output = Cursor::new(Vec::new());
        let mut mux = Mp4Muxer::new(&mut output);
        for frame in [&base[0], &base[1], &base[3]] {
            mux.write_frame(frame).unwrap();
        }
        let timestamp = |i: u64| 4_666_667 + i * 1_000_000_000 / 120;
        for (i, &picture) in order.iter().enumerate() {
            let mut frame = base[if i == 0 { 2 } else { 5 }].clone();
            let MediaFrame::Video { frame_info, .. } = &mut frame else {
                unreachable!()
            };
            frame_info.timestamp =
                MediaFrameTimestamp::new(timestamp(picture + 2), timestamp(i as u64));
            mux.write_frame(&frame).unwrap();
        }
        mux.finish().unwrap();
        let boxes = extract_top_level_boxes(output.get_ref());
        let (_, raw) = boxes.into_iter().find(|(t, _)| *t == FourCC::MOOV).unwrap();
        let movie = MovieBox::decode_exact(raw).unwrap();
        let track = &movie.tracks[0];
        let edits = &track.edts.as_ref().unwrap().elst.entries;
        assert_eq!(edits.len(), 2);
        assert!(edits[0].is_empty());
        let media = &edits[1];
        let count = order.len() as u64;
        let end = (count + 2) * 750;
        assert!(
            media.media_time as u64 + media.segment_duration * 90 >= end,
            "an edit ending at the last DTS trims presented pictures"
        );
        assert_eq!(track.mdia.mdhd.duration, count * 750);
        assert_eq!(media.media_time, 1_500);
        assert_eq!(edits[0].segment_duration, 21);
        assert_eq!(media.segment_duration, (count * 1_000).div_ceil(120));
        assert_eq!(track.tkhd.duration, 21 + media.segment_duration);
        assert_eq!(movie.mvhd.duration, track.tkhd.duration);
    }
}

#[test]
fn negative_cts_bframe_and_tkhd_delay_duration_and_esds_es_id_zero() {
    use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;

    let sps_nal = NalUnit::decode_exact(Bytes::from_static(TEST_SPS_NALU)).unwrap();
    let pps_nal = NalUnit::decode_exact(Bytes::from_static(TEST_PPS_NALU)).unwrap();
    let sps = Sps::try_from(&sps_nal).unwrap();
    let pps = Pps::try_from((ChromaFormatIdc::Chroma420, &pps_nal)).unwrap();
    let vcfg = VideoConfig::from(AvcDecoderConfigurationRecord::try_from((&sps, &pps)).unwrap());

    let asc = AudioSpecificConfig::decode_exact(Bytes::from_static(&[0x11, 0x90])).unwrap();
    let acfg = AudioConfig::from(asc);
    let afmt = acfg.audio_format().unwrap();

    let idr = NalUnit::decode_exact(Bytes::from_static(TEST_IDR_NALU)).unwrap();
    let bframe = NalUnit::decode_exact(Bytes::from_static(TEST_NON_IDR_NALU)).unwrap();

    // Audio starts at 0ms; Video starts 200ms later with negative CTS on B-frame (dts=233.333ms, pts=166.667ms < first_dts 200ms!)
    let frames = vec![
        MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(vcfg),
            layer_id: None,
        },
        MediaFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format: afmt,
            config: Box::new(acfg),
        },
        MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::AAC,
                FrameType::KeyFrame,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                0,
            ),
            payload: Bytes::from_static(&[0x21, 0x10, 0x04, 0x60]),
        },
        MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::KeyFrame,
                MediaFrameTimestamp::new(266_666_667, 200_000_000),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![idr],
            },
        },
        MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::CodedFrames,
                // pts = 166.667ms < dts = 233.333ms AND < track_start 200ms => CTS = -6000 ticks
                MediaFrameTimestamp::new(166_666_667, 233_333_333),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![bframe],
            },
        },
    ];

    // 1. Standard Mp4Muxer: ctts v1 negative offset, tkhd.duration covers the displayed tail, esds es_id = 0
    let mut mp4_cur = Cursor::new(Vec::new());
    let mut mp4_mux = Mp4Muxer::new(&mut mp4_cur);
    for f in &frames {
        mp4_mux.write_frame(f).unwrap();
    }
    mp4_mux.finish().unwrap();

    let mp4_boxes = extract_top_level_boxes(&mp4_cur.into_inner());
    let (_, moov_raw) = mp4_boxes.iter().find(|(t, _)| *t == FourCC::MOOV).unwrap();
    let moov = MovieBox::decode_exact(moov_raw.clone()).unwrap();
    let v_trak = &moov.tracks[0];
    let a_trak = &moov.tracks[1];

    // Decode lasts 6,000 ticks, but the first picture is presented at tick
    // 6,000 and lasts another 3,000. The edit must cover it after the 200 ms delay.
    assert_eq!(v_trak.mdia.mdhd.duration, 6_000);
    assert_eq!(v_trak.tkhd.duration, 300);
    let elst_sum: u64 = v_trak
        .edts
        .as_ref()
        .unwrap()
        .elst
        .entries
        .iter()
        .map(|e| e.segment_duration)
        .sum();
    assert_eq!(v_trak.tkhd.duration, elst_sum);

    match &v_trak.mdia.minf.stbl.ctts.as_ref().unwrap().entries {
        CttsEntries::V1(entries) => {
            assert_eq!(entries[0].sample_offset, 6000);
            assert_eq!(entries[1].sample_offset, -6000);
        }
        other => panic!("expected ctts v1, got {other:?}"),
    }

    match &a_trak.mdia.minf.stbl.stsd.entries[0] {
        SampleEntry::Mp4a { esds, .. } => {
            assert_eq!(esds.es_descriptor.es_id, 0);
        }
        other => panic!("expected Mp4a sample entry, got {other:?}"),
    }

    // 2. Fmp4Muxer: trun v1 preserves negative composition_time_offset
    let mut fmp4_out = Vec::new();
    let mut fmp4_mux = Fmp4Muxer::new(&mut fmp4_out, Fmp4MuxConfig::default());
    for f in &frames {
        fmp4_mux.write_frame(f).unwrap();
    }
    fmp4_mux.finish().unwrap();
    let fmp4_boxes = extract_top_level_boxes(&fmp4_out);
    let (_, moof_raw) = fmp4_boxes.iter().find(|(t, _)| *t == FourCC::MOOF).unwrap();
    let moof = MovieFragmentBox::decode_exact(moof_raw.clone()).unwrap();
    let v_trun = &moof.trafs[0].truns[0];
    assert_eq!(v_trun.full_header.version, 1);
    assert_eq!(v_trun.samples[0].composition_time_offset, Some(6000));
    assert_eq!(v_trun.samples[1].composition_time_offset, Some(-6000));
}

#[test]
fn sixty_fps_single_frame_flush_and_aac_1024_tfdt_continuity() {
    use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
    use mp4_adapter::live::FragmentMode;

    let sps_nal = NalUnit::decode_exact(Bytes::from_static(TEST_SPS_NALU)).unwrap();
    let pps_nal = NalUnit::decode_exact(Bytes::from_static(TEST_PPS_NALU)).unwrap();
    let sps = Sps::try_from(&sps_nal).unwrap();
    let pps = Pps::try_from((ChromaFormatIdc::Chroma420, &pps_nal)).unwrap();
    let vcfg = VideoConfig::from(AvcDecoderConfigurationRecord::try_from((&sps, &pps)).unwrap());

    let asc = AudioSpecificConfig::decode_exact(Bytes::from_static(&[0x11, 0x90])).unwrap();
    let acfg = AudioConfig::from(asc);
    let afmt = acfg.audio_format().unwrap();

    let idr = NalUnit::decode_exact(Bytes::from_static(TEST_IDR_NALU)).unwrap();
    let pframe = NalUnit::decode_exact(Bytes::from_static(TEST_NON_IDR_NALU)).unwrap();

    let mut mux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
        expect_video: true,
        expect_audio: true,
        fragment_mode: FragmentMode::LowLatency {
            max_fragment_duration_ns: 200_000_000,
            flush_on_video_frame: true,
        },
        ..Default::default()
    })
    .unwrap();

    let mut wire = Vec::new();
    mux.push_frame(&MediaFrame::VideoConfig {
        timestamp_nano: 0,
        config: Box::new(vcfg),
        layer_id: None,
    })
    .unwrap();
    mux.push_frame(&MediaFrame::AudioConfig {
        timestamp_nano: 0,
        audio_format: afmt,
        config: Box::new(acfg),
    })
    .unwrap();

    // Interleave 6 frames of 60fps video (1500 ticks @ 90kHz) and 5 frames of 48kHz AAC (1024 ticks @ 48kHz).
    for i in 0..6u64 {
        if i < 5 {
            let a_ts = (i * 1_024 * 1_000_000_000 + 24_000) / 48_000;
            if let Some(chunk) = mux
                .push_frame(&MediaFrame::Audio {
                    frame_info: AudioFrameInfo::new(
                        AudioCodecCommon::AAC,
                        FrameType::KeyFrame,
                        SampleRate::Hz48000,
                        SampleFormat::S16,
                        ChannelLayout::Stereo,
                        a_ts,
                    ),
                    payload: Bytes::from_static(&[0x21, 0x10, 0x04, 0x60]),
                })
                .unwrap()
            {
                wire.extend_from_slice(&chunk);
            }
        }
        let v_ts = (i * 1_500 * 1_000_000_000 + 45_000) / 90_000;
        if let Some(chunk) = mux
            .push_frame(&MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AVC,
                    if i == 0 {
                        FrameType::KeyFrame
                    } else {
                        FrameType::CodedFrames
                    },
                    MediaFrameTimestamp::with_timestamp_nano(v_ts),
                ),
                payload: VideoFrameUnit::H264 {
                    nal_units: vec![if i == 0 { idr.clone() } else { pframe.clone() }],
                },
            })
            .unwrap()
        {
            wire.extend_from_slice(&chunk);
        }
    }
    if let Some(tail) = mux.flush().unwrap() {
        wire.extend_from_slice(&tail);
    }

    let boxes = extract_top_level_boxes(&wire);
    let (_, moov_raw) = boxes.iter().find(|(t, _)| *t == FourCC::MOOV).unwrap();
    let moov = MovieBox::decode_exact(moov_raw.clone()).unwrap();
    let audio_trex = moov
        .mvex
        .as_ref()
        .unwrap()
        .trexs
        .iter()
        .find(|t| t.track_id == 2)
        .unwrap();
    assert_eq!(audio_trex.default_sample_duration, 1_024);

    let mut video_tfdts = Vec::new();
    let mut video_durs = Vec::new();
    let mut audio_segments: Vec<(u64, u64)> = Vec::new();

    for (t, payload) in &boxes {
        if *t == FourCC::MOOF {
            let moof = MovieFragmentBox::decode_exact(payload.clone()).unwrap();
            for traf in &moof.trafs {
                let tfdt = traf.tfdt.unwrap().base_media_decode_time;
                let dur_sum: u64 = traf.truns[0]
                    .samples
                    .iter()
                    .map(|s| u64::from(s.duration.unwrap()))
                    .sum();
                if traf.tfhd.track_id == 1 {
                    video_tfdts.push(tfdt);
                    video_durs.extend(traf.truns[0].samples.iter().map(|s| s.duration.unwrap()));
                } else if traf.tfhd.track_id == 2 {
                    audio_segments.push((tfdt, dur_sum));
                }
            }
        }
    }

    // 60fps video tfdts MUST advance by 1500 ticks (0, 1500, 3000, 4500, 6000, 7500), never clamped to 3000!
    assert_eq!(video_tfdts, vec![0, 1_500, 3_000, 4_500, 6_000, 7_500]);
    assert_eq!(video_durs, vec![1_500; 6]);

    // AAC 48kHz audio tfdts MUST be strictly continuous with 1024-tick steps (zero 64-tick gaps)!
    assert_eq!(audio_segments.len(), 5);
    for win in audio_segments.windows(2) {
        assert_eq!(win[0].0 + win[0].1, win[1].0);
    }
    assert!(audio_segments.iter().all(|(_, dur)| *dur == 1_024));
}

#[test]
fn sixty_fps_unbounded_first_frame_flush_recovers_exact_dts_and_pts_without_permanent_drift() {
    use mp4_adapter::live::FragmentMode;

    let base = build_h264_and_opus_test_frames();
    let idr = NalUnit::decode_exact(Bytes::from_static(TEST_IDR_NALU)).unwrap();
    let pframe = NalUnit::decode_exact(Bytes::from_static(TEST_NON_IDR_NALU)).unwrap();

    let mut mux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
        expect_video: true,
        expect_audio: true,
        fragment_mode: FragmentMode::LowLatency {
            max_fragment_duration_ns: 200_000_000,
            flush_on_video_frame: true,
        },
        ..Default::default()
    })
    .unwrap();

    mux.push_frame(&base[0]).unwrap();
    mux.push_frame(&base[1]).unwrap();

    let mut wire = Vec::new();
    // Push Frame 0 (0ms) and Audio 0..=200ms BEFORE Video Frame 1 arrives so Frame 0 flushes
    // without lookahead using DEFAULT_VIDEO_STEP_NS (3000 ticks).
    if let Some(chunk) = mux
        .push_frame(&MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::KeyFrame,
                MediaFrameTimestamp::with_timestamp_nano(0),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![idr],
            },
        })
        .unwrap()
    {
        wire.extend_from_slice(&chunk);
    }
    for ms in (0..=200u64).step_by(20) {
        if let Some(chunk) = mux
            .push_frame(&MediaFrame::Audio {
                frame_info: AudioFrameInfo::new(
                    AudioCodecCommon::OPUS,
                    FrameType::KeyFrame,
                    SampleRate::Hz48000,
                    SampleFormat::S16,
                    ChannelLayout::Stereo,
                    ms * 1_000_000,
                ),
                payload: Bytes::from_static(&[0xF8, 0xFF, 0xFE, 0x01]),
            })
            .unwrap()
        {
            wire.extend_from_slice(&chunk);
        }
    }

    // Now push 60fps Video Frames 1..=6 (1500-tick intervals).
    for i in 1..=6u64 {
        let v_ts = (i * 1_500 * 1_000_000_000 + 45_000) / 90_000;
        if let Some(chunk) = mux
            .push_frame(&MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AVC,
                    FrameType::CodedFrames,
                    MediaFrameTimestamp::with_timestamp_nano(v_ts),
                ),
                payload: VideoFrameUnit::H264 {
                    nal_units: vec![pframe.clone()],
                },
            })
            .unwrap()
        {
            wire.extend_from_slice(&chunk);
        }
    }
    if let Some(tail) = mux.flush().unwrap() {
        wire.extend_from_slice(&tail);
    }

    let mut video_samples = Vec::new();
    for (kind, payload) in extract_top_level_boxes(&wire) {
        if kind == FourCC::MOOF {
            let moof = MovieFragmentBox::decode_exact(payload).unwrap();
            for traf in &moof.trafs {
                if traf.tfhd.track_id != 1 {
                    continue;
                }
                let mut dts = traf.tfdt.unwrap().base_media_decode_time;
                for s in &traf.truns[0].samples {
                    let dur = u64::from(s.duration.unwrap());
                    let cts = s.composition_time_offset.unwrap_or(0);
                    let pts = (dts as i64 + cts) as u64;
                    assert!(dur >= 1);
                    video_samples.push((dts, pts, dur));
                    dts += dur;
                }
            }
        }
    }

    assert_eq!(video_samples.len(), 7);
    for win in video_samples.windows(2) {
        assert_eq!(
            win[0].0 + win[0].2,
            win[1].0,
            "non-overlapping contiguous tfdt"
        );
    }
    // Frame 0: [0, 3000), Frame 1: [3000, 3001), Frame 2: [3001, 4500), Frame 3+: exact 1500*k!
    assert_eq!(video_samples[0], (0, 0, 3_000));
    assert_eq!(video_samples[1], (3_000, 3_000, 1));
    assert_eq!(video_samples[2], (3_001, 3_001, 1_499));
    assert_eq!(video_samples[3], (4_500, 4_500, 1_500));
    assert_eq!(video_samples[4], (6_000, 6_000, 1_500));
    assert_eq!(video_samples[5], (7_500, 7_500, 1_500));
}

#[test]
fn mp4_and_fmp4_steady_1fps_video_preserves_last_frame_and_total_duration() {
    let base = build_h264_and_opus_test_frames();
    let vcfg = base[0].clone();
    let idr = NalUnit::decode_exact(Bytes::from_static(TEST_IDR_NALU)).unwrap();

    let mut frames = vec![vcfg];
    for sec in 0..4u64 {
        frames.push(MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::KeyFrame,
                MediaFrameTimestamp::with_timestamp_nano(sec * 1_000_000_000),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![idr.clone()],
            },
        });
    }

    // 1. Standard MP4: stts must be 4 * 90000 (4.000000s), not 3 * 90000 + 1 * 3000 (3.033333s).
    let mut mp4_cursor = Cursor::new(Vec::new());
    let mut mp4_muxer = Mp4Muxer::new(&mut mp4_cursor);
    for frame in &frames {
        mp4_muxer.write_frame(frame).unwrap();
    }
    let mp4_stats = mp4_muxer.finish().unwrap();
    assert_eq!(mp4_stats.video_frames, 4);
    let mp4_bytes = Bytes::from(mp4_cursor.into_inner());
    let mp4_boxes = extract_top_level_boxes(&mp4_bytes);
    let (_, moov_payload) = mp4_boxes
        .iter()
        .find(|(cc, _)| *cc == FourCC::MOOV)
        .expect("moov present");
    let moov = MovieBox::decode_exact(moov_payload.clone()).unwrap();
    assert_eq!(moov.mvhd.duration, 4_000);
    let trak = &moov.tracks[0];
    assert_eq!(trak.mdia.mdhd.duration, 360_000);
    assert_eq!(
        trak.mdia.minf.stbl.stts.entries,
        vec![SttsEntry {
            sample_count: 4,
            sample_delta: 90_000,
        }]
    );

    // 2. Streaming fMP4 (`-g 1` splits every IDR into its own fragment):
    // each of the 4 fragments must have duration 90000 ticks, totaling 360000 ticks (4.000000s).
    let mut fmp4_vec = Vec::new();
    let mut fmp4_muxer = Fmp4Muxer::new(&mut fmp4_vec, Fmp4MuxConfig::default());
    for frame in &frames {
        fmp4_muxer.write_frame(frame).unwrap();
    }
    let fmp4_stats = fmp4_muxer.finish().unwrap();
    assert_eq!(fmp4_stats.video_frames, 4);
    assert_eq!(fmp4_stats.fragments_written, 4);
    let fmp4_bytes = Bytes::from(fmp4_vec);
    let fmp4_boxes = extract_top_level_boxes(&fmp4_bytes);
    let mut frag_durations = Vec::new();
    for (cc, payload) in &fmp4_boxes {
        if *cc == FourCC::MOOF {
            let moof = MovieFragmentBox::decode_exact(payload.clone()).unwrap();
            for traf in &moof.trafs {
                for trun in &traf.truns {
                    for s in &trun.samples {
                        frag_durations.push(s.duration.expect("explicit sample duration"));
                    }
                }
            }
        }
    }
    assert_eq!(frag_durations, vec![90_000, 90_000, 90_000, 90_000]);
}
