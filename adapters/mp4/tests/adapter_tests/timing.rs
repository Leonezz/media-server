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
        AudioSpecificConfig, sampling_frequency_index::SamplingFrequency,
    };
    use codec_common::{audio::AudioFormat, errors::CodecCommonError};
    use mp4_adapter::errors::Mp4AdapterError;

    let mut asc = AudioSpecificConfig::decode_exact(Bytes::from_static(&[0x11, 0x90])).unwrap();
    let audio_format = AudioFormat::try_from(&asc).unwrap();
    asc.sampling_frequency = SamplingFrequency::explicit(0).unwrap();
    let config = AudioConfig::from(asc);
    assert!(matches!(
        MediaFrame::audio_config(0, config.clone()),
        Err(CodecCommonError::InvalidAacClock { core_index: 15 })
    ));
    // Directly constructed frames can carry a stale, valid format. Both
    // muxers must still derive the timescale from the actual configuration.
    let frame = MediaFrame::AudioConfig {
        timestamp_nano: 0,
        audio_format,
        config: Box::new(config),
    };
    let mut file = Cursor::new(Vec::new());
    let mut fragmented = Vec::new();
    for result in [
        Mp4Muxer::new(&mut file).write_frame(&frame),
        Fmp4Muxer::new(&mut fragmented, Fmp4MuxConfig::default()).write_frame(&frame),
    ] {
        assert!(matches!(
            result,
            Err(Mp4AdapterError::CodecCommon(
                CodecCommonError::InvalidAacClock { core_index: 15 }
            ))
        ));
    }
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
        let edits = &track.edts.as_ref().unwrap().elst.as_ref().unwrap().entries;
        assert_eq!(edits.len(), 2);
        assert!(edits[0].is_empty());
        let media = &edits[1];
        let count = order.len() as u64;
        let end = (count + 2) * 750;
        assert!(
            media.media_time as u64 + media.segment_duration * 90_000 / 48_000 >= end,
            "an edit ending at the last DTS trims presented pictures"
        );
        // mdhd includes the two-frame composition lead. stts still
        // describes just the coded samples on the decode timeline.
        assert_eq!(track.mdia.mdhd.duration, end);
        assert_eq!(
            track
                .mdia
                .minf
                .stbl
                .stts
                .entries
                .iter()
                .map(|e| u64::from(e.sample_count) * u64::from(e.sample_delta))
                .sum::<u64>(),
            count * 750
        );
        assert_eq!(media.media_time, 1_500);
        assert_eq!(movie.mvhd.timescale.get(), 48_000);
        assert_eq!(edits[0].segment_duration, 1_024);
        assert_eq!(media.segment_duration, count * 400);
        assert_eq!(track.tkhd.duration, 1_024 + media.segment_duration);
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

    // Audio starts at 0 ms. Video's B-frame presents at 166.67 ms (before
    // the IDR's 200 ms DTS) and the IDR ends at 300 ms, so ctts shifts by +3000
    // ticks (CT' in [0, 12000)). At 48 kHz the edit takes exactly 8,000 ticks.
    assert_eq!(v_trak.mdia.mdhd.duration, 12_000);
    assert_eq!(moov.mvhd.timescale.get(), 48_000);
    assert_eq!(v_trak.tkhd.duration, 14_400);
    let edits = &v_trak.edts.as_ref().unwrap().elst.as_ref().unwrap().entries;
    assert_eq!(edits.len(), 2);
    assert_eq!(edits[0].media_time, -1);
    assert_eq!(edits[0].segment_duration, 8_000);
    assert_eq!(edits[1].media_time, 0);
    assert_eq!(edits[1].segment_duration, 6_400);
    let elst_sum: u64 = edits.iter().map(|e| e.segment_duration).sum();
    assert_eq!(v_trak.tkhd.duration, elst_sum);

    match &v_trak.mdia.minf.stbl.ctts.as_ref().unwrap().entries {
        CttsEntries::V1(entries) => {
            assert_eq!(entries[0].sample_offset, 9000);
            assert_eq!(entries[1].sample_offset, -3000);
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

#[test]
fn mp4_elst_no_spurious_empty_edit_zero_drift_negative_ct_av_sync_and_stts_overflow() {
    use mp4_adapter::errors::Mp4AdapterError;

    let base = build_h264_and_opus_test_frames();
    let vcfg = base[0].clone();
    let acfg = base[1].clone();
    let idr = NalUnit::decode_exact(Bytes::from_static(TEST_IDR_NALU)).unwrap();
    let non_idr = NalUnit::decode_exact(Bytes::from_static(TEST_NON_IDR_NALU)).unwrap();

    // 1. Single-track B-frame video with positive `first > 0` (I0: DTS=0, PTS=66.67ms;
    //    B1: DTS=33.33ms, PTS=33.33ms; P2: DTS=66.67ms, PTS=100ms -> first = 3000 ticks):
    //    must emit a SINGLE elst entry (no leading empty edit) and roundtrip with zero 1ms drift.
    let single_track_frames = vec![
        vcfg.clone(),
        MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::KeyFrame,
                MediaFrameTimestamp::new(66_666_667, 0),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![idr.clone()],
            },
        },
        MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::CodedFrames,
                MediaFrameTimestamp::new(33_333_333, 33_333_333),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![non_idr.clone()],
            },
        },
        MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::CodedFrames,
                MediaFrameTimestamp::new(100_000_000, 66_666_667),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![non_idr.clone()],
            },
        },
    ];

    let mut cur1 = Cursor::new(Vec::new());
    let mut mux1 = Mp4Muxer::new(&mut cur1);
    for f in &single_track_frames {
        mux1.write_frame(f).unwrap();
    }
    mux1.finish().unwrap();
    let bytes1 = cur1.into_inner();
    let boxes1 = extract_top_level_boxes(&bytes1);
    let (_, moov1_raw) = boxes1.iter().find(|(t, _)| *t == FourCC::MOOV).unwrap();
    let moov1 = MovieBox::decode_exact(moov1_raw.clone()).unwrap();
    let edits1 = &moov1.tracks[0]
        .edts
        .as_ref()
        .unwrap()
        .elst
        .as_ref()
        .unwrap()
        .entries;
    assert_eq!(
        edits1.len(),
        1,
        "single-track positive-CT video must not emit a spurious empty edit"
    );
    assert_eq!(edits1[0].media_time, 3_000);
    assert_eq!(edits1[0].segment_duration, 100);

    let mut demux1 = Mp4Demuxer::open(Cursor::new(&bytes1), Mp4DemuxConfig::default()).unwrap();
    assert_eq!(demux1.file_info().duration_ns, 100_000_000);
    let mut pass1_frames = Vec::new();
    let mut pass1_ts = Vec::new();
    while let Some(f) = demux1.next_frame().unwrap() {
        if let MediaFrame::Video { ref frame_info, .. } = f {
            pass1_ts.push((frame_info.timestamp.dts(), frame_info.timestamp.pts()));
        }
        pass1_frames.push(f);
    }
    assert!(matches!(
        pass1_frames.first(),
        Some(MediaFrame::Metadata { metadata, .. }) if metadata.duration == Some(0.1)
    ));
    assert_eq!(
        pass1_ts,
        vec![
            (0, 66_666_666),
            (33_333_333, 33_333_333),
            // 6000 + 3000 ticks at 90 kHz, rounded once.
            (66_666_666, 100_000_000),
        ]
    );

    // Re-muxing and re-demuxing pass1 output must remain 100% drift-free.
    let mut cur2 = Cursor::new(Vec::new());
    let mut mux2 = Mp4Muxer::new(&mut cur2);
    for f in &pass1_frames {
        mux2.write_frame(f).unwrap();
    }
    mux2.finish().unwrap();
    let mut demux2 =
        Mp4Demuxer::open(Cursor::new(cur2.into_inner()), Mp4DemuxConfig::default()).unwrap();
    let mut pass2_ts = Vec::new();
    while let Some(f) = demux2.next_frame().unwrap() {
        if let MediaFrame::Video { frame_info, .. } = f {
            pass2_ts.push((frame_info.timestamp.dts(), frame_info.timestamp.pts()));
        }
    }
    assert_eq!(pass2_ts, pass1_ts);

    // 2. Multi-track A/V where video has `first < 0` and presents BEFORE audio:
    //    Video I0 (DTS=33.33ms, PTS=100ms), Video B1 (DTS=66.67ms, PTS=0ms), Audio A0 (PTS=50ms).
    let mut av_cur = Cursor::new(Vec::new());
    let mut av_mux = Mp4Muxer::new(&mut av_cur);
    av_mux.write_frame(&vcfg).unwrap();
    av_mux.write_frame(&acfg).unwrap();
    av_mux
        .write_frame(&MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::KeyFrame,
                MediaFrameTimestamp::new(100_000_000, 33_333_333),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![idr.clone()],
            },
        })
        .unwrap();
    av_mux
        .write_frame(&MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::OPUS,
                FrameType::KeyFrame,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                50_000_000,
            ),
            payload: Bytes::from_static(&[0xF8, 0xFF, 0xFE, 0x01]),
        })
        .unwrap();
    av_mux
        .write_frame(&MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::CodedFrames,
                MediaFrameTimestamp::new(0, 66_666_667),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![non_idr.clone()],
            },
        })
        .unwrap();
    av_mux.finish().unwrap();

    let av_bytes = av_cur.into_inner();
    let av_boxes = extract_top_level_boxes(&av_bytes);
    let (_, av_moov_raw) = av_boxes.iter().find(|(t, _)| *t == FourCC::MOOV).unwrap();
    let av_moov = MovieBox::decode_exact(av_moov_raw.clone()).unwrap();
    assert!(
        av_moov.tracks[0].edts.is_none(),
        "earliest track rebased to CT'=0 needs no elst"
    );
    assert_eq!(av_moov.mvhd.timescale.get(), 48_000);
    assert_eq!(av_moov.tracks[0].tkhd.duration, 6_400);
    let a_edits = &av_moov.tracks[1]
        .edts
        .as_ref()
        .unwrap()
        .elst
        .as_ref()
        .unwrap()
        .entries;
    assert_eq!(a_edits.len(), 2);
    assert_eq!(a_edits[0].media_time, -1);
    assert_eq!(a_edits[0].segment_duration, 2_400);
    assert_eq!(a_edits[1].media_time, 0);

    let mut av_demux = Mp4Demuxer::open(Cursor::new(av_bytes), Mp4DemuxConfig::default()).unwrap();
    assert_eq!(av_demux.file_info().duration_ns, 133_333_333);
    let mut v_demux_ts = Vec::new();
    let mut a_demux_ts = Vec::new();
    while let Some(f) = av_demux.next_frame().unwrap() {
        match f {
            MediaFrame::Video { frame_info, .. } => {
                v_demux_ts.push((frame_info.timestamp.dts(), frame_info.timestamp.pts()));
            }
            MediaFrame::Audio { frame_info, .. } => {
                a_demux_ts.push(frame_info.timestamp_nano);
            }
            _ => {}
        }
    }
    assert_eq!(v_demux_ts, vec![(0, 100_000_000), (33_333_333, 0)]);
    assert_eq!(a_demux_ts, vec![50_000_000]);

    // 3. Explicit stts delta > u32::MAX failure instead of silent clamping.
    let mut overflow_cur = Cursor::new(Vec::new());
    let mut overflow_mux = Mp4Muxer::new(&mut overflow_cur);
    overflow_mux.write_frame(&vcfg).unwrap();
    overflow_mux
        .write_frame(&MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::KeyFrame,
                MediaFrameTimestamp::with_timestamp_nano(0),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![idr.clone()],
            },
        })
        .unwrap();
    // 50,000 seconds = 4,500,000,000 ticks @ 90 kHz > u32::MAX (4,294,967,295).
    overflow_mux
        .write_frame(&MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::KeyFrame,
                MediaFrameTimestamp::with_timestamp_nano(50_000_000_000_000),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![idr],
            },
        })
        .unwrap();
    assert!(matches!(
        overflow_mux.finish(),
        Err(Mp4AdapterError::InvalidSampleTable(_))
    ));
}

#[test]
fn fragmented_muxers_reject_unencodable_trun_cts_without_wedging_and_split_v0_v1_runs() {
    use mp4_adapter::{errors::Mp4AdapterError, live::FragmentMode};

    let base = build_h264_and_opus_test_frames();
    let vcfg = base[0].clone();
    let idr = NalUnit::decode_exact(Bytes::from_static(TEST_IDR_NALU)).unwrap();
    let non_idr = NalUnit::decode_exact(Bytes::from_static(TEST_NON_IDR_NALU)).unwrap();

    let mk_video = |dts_ns: u64, pts_ns: u64, is_key: bool| MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::AVC,
            if is_key {
                FrameType::KeyFrame
            } else {
                FrameType::CodedFrames
            },
            MediaFrameTimestamp::new(pts_ns, dts_ns),
        ),
        payload: VideoFrameUnit::H264 {
            nal_units: vec![if is_key { idr.clone() } else { non_idr.clone() }],
        },
    };

    // Out-of-range CTS offsets: > u32::MAX (48,000s = 4.32e9 ticks) and < i32::MIN (-30,000s = -2.7e9 ticks).
    let over_u32 = mk_video(0, 48_000_000_000_000, true);
    let under_i32 = mk_video(30_000_000_000_000, 0, false);

    // 1. Rejection before state/init commit in Fmp4Muxer, Fmp4StreamMuxEngine, and CmafSegmenter.
    let mut fmp4_bytes = Vec::new();
    let mut fmp4_mux = Fmp4Muxer::new(&mut fmp4_bytes, Fmp4MuxConfig::default());
    fmp4_mux.write_frame(&vcfg).unwrap();
    assert!(matches!(
        fmp4_mux.write_frame(&over_u32),
        Err(Mp4AdapterError::InvalidFragment(_))
    ));
    assert!(matches!(
        fmp4_mux.write_frame(&under_i32),
        Err(Mp4AdapterError::InvalidFragment(_))
    ));
    fmp4_mux.write_frame(&mk_video(0, 0, true)).unwrap();
    fmp4_mux
        .write_frame(&mk_video(33_333_333, 33_333_333, false))
        .unwrap();
    assert_eq!(fmp4_mux.finish().unwrap().video_frames, 2);
    assert!(!fmp4_bytes.is_empty());

    let mut live_mux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
        expect_video: true,
        expect_audio: false,
        fragment_mode: FragmentMode::EveryKeyframe,
        ..Default::default()
    })
    .unwrap();
    live_mux.push_frame(&vcfg).unwrap();
    assert!(matches!(
        live_mux.push_frame(&over_u32),
        Err(Mp4AdapterError::InvalidFragment(_))
    ));
    assert!(matches!(
        live_mux.push_frame(&under_i32),
        Err(Mp4AdapterError::InvalidFragment(_))
    ));
    assert!(!live_mux.init_emitted());
    assert_eq!(live_mux.pending_samples(), 0);
    live_mux.push_frame(&mk_video(0, 0, true)).unwrap();
    let flushed_live = live_mux.finish_eof().unwrap().expect("emits init + frag");
    assert!(live_mux.init_emitted());
    let mut check_demux = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig::default());
    let mut decoded_live = Vec::new();
    check_demux
        .push_bytes(&flushed_live, &mut decoded_live)
        .unwrap();
    check_demux.finish_eof().unwrap();
    assert_eq!(
        decoded_live
            .iter()
            .filter(|f| matches!(f, MediaFrame::Video { .. }))
            .count(),
        1
    );

    let mut cmaf = CmafSegmenter::new(CmafSegmenterConfig {
        expect_video: true,
        expect_audio: false,
        ..Default::default()
    })
    .unwrap();
    cmaf.push_frame(&vcfg).unwrap();
    assert!(matches!(
        cmaf.push_frame(&over_u32),
        Err(Mp4AdapterError::InvalidFragment(_))
    ));
    assert!(matches!(
        cmaf.push_frame(&under_i32),
        Err(Mp4AdapterError::InvalidFragment(_))
    ));
    assert!(!cmaf.init_emitted());
    let mut cmaf_evs = cmaf.push_frame(&mk_video(0, 0, true)).unwrap();
    cmaf_evs.extend(cmaf.finish().unwrap());
    assert!(cmaf.init_emitted());
    assert!(cmaf_evs.iter().any(|e| matches!(e, CmafEvent::Init(_))));
    assert!(cmaf_evs.iter().any(|e| matches!(e, CmafEvent::Segment(_))));

    // 2. Mixed trun v0-only (> i32::MAX: 24,000s = 2,160,000,000 ticks) and trun v1-only (< 0: -3,000 ticks)
    //    in both orders must auto-split fragments/parts so every trun encodes cleanly.
    for v0_first in [true, false] {
        let pair = if v0_first {
            vec![
                mk_video(0, 24_000_000_000_000, true),
                mk_video(33_333_333, 0, false),
            ]
        } else {
            vec![
                mk_video(33_333_333, 0, true),
                mk_video(66_666_667, 24_000_066_666_667, false),
            ]
        };

        // Fmp4Muxer
        let mut f_out = Vec::new();
        let mut f_mux = Fmp4Muxer::new(
            &mut f_out,
            Fmp4MuxConfig {
                fragment_duration_ns: Some(10_000_000_000),
                ..Default::default()
            },
        );
        f_mux.write_frame(&vcfg).unwrap();
        for s in &pair {
            f_mux.write_frame(s).unwrap();
        }
        let f_stats = f_mux.finish().unwrap();
        assert_eq!(f_stats.video_frames, 2);
        assert_eq!(f_stats.fragments_written, 2);

        // Fmp4StreamMuxEngine (EveryKeyframe so only the trun version conflict triggers the cut)
        let mut l_mux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
            expect_video: true,
            expect_audio: false,
            fragment_mode: FragmentMode::EveryKeyframe,
            ..Default::default()
        })
        .unwrap();
        let mut l_wire = Vec::new();
        l_mux.push_frame(&vcfg).unwrap();
        for s in &pair {
            if let Some(b) = l_mux.push_frame(s).unwrap() {
                l_wire.extend_from_slice(&b);
            }
        }
        if let Some(b) = l_mux.finish_eof().unwrap() {
            l_wire.extend_from_slice(&b);
        }
        assert_eq!(l_mux.stats().fragments_written, 2);
        let mut l_demux = Fmp4StreamDemuxEngine::new(Fmp4StreamDemuxConfig::default());
        let mut l_frames = Vec::new();
        l_demux.push_bytes(&l_wire, &mut l_frames).unwrap();
        l_demux.finish_eof().unwrap();
        assert_eq!(
            l_frames
                .iter()
                .filter(|f| matches!(f, MediaFrame::Video { .. }))
                .count(),
            2
        );

        // CmafSegmenter (part_target = 1s so only the trun version conflict triggers the part cut)
        let mut c_mux = CmafSegmenter::new(CmafSegmenterConfig {
            expect_video: true,
            expect_audio: false,
            part_target_duration_ns: 1_000_000_000,
            min_segment_duration_ns: 2_000_000_000,
            target_segment_duration_ns: 4_000_000_000,
            ..Default::default()
        })
        .unwrap();
        let mut c_events = c_mux.push_frame(&vcfg).unwrap();
        for s in &pair {
            c_events.extend(c_mux.push_frame(s).unwrap());
        }
        c_events.extend(c_mux.finish().unwrap());
        let part_count = c_events
            .iter()
            .filter(|e| matches!(e, CmafEvent::Part(_)))
            .count();
        assert_eq!(part_count, 2);
    }
}

fn primed_aac_recording(video_ns: u64, fragment_ns: u64) -> Vec<u8> {
    use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
    use codec_common::audio::AudioPresentation;

    let mut frames = build_h264_and_opus_test_frames();
    let mut wire = Vec::new();
    let mut mux = Fmp4Muxer::new(
        &mut wire,
        Fmp4MuxConfig {
            max_fragment_duration_ns: fragment_ns,
            ..Default::default()
        },
    );
    mux.write_frame(&frames[0]).unwrap();
    let aac = AudioConfig::from(
        AudioSpecificConfig::decode_exact(Bytes::from_static(&[0x11, 0x90])).unwrap(),
    );
    mux.write_frame(&MediaFrame::AudioConfig {
        timestamp_nano: 0,
        audio_format: aac.audio_format().unwrap(),
        config: Box::new(aac),
    })
    .unwrap();
    let MediaFrame::Video { frame_info, .. } = &mut frames[2] else {
        unreachable!()
    };
    frame_info.timestamp = MediaFrameTimestamp::with_timestamp_nano(video_ns);
    if video_ns == 0 {
        mux.write_frame(&frames[2]).unwrap();
    }
    for dts in [0, 21_333_333] {
        let mut info = AudioFrameInfo::new(
            AudioCodecCommon::AAC,
            FrameType::KeyFrame,
            SampleRate::Hz48000,
            SampleFormat::S16,
            ChannelLayout::Stereo,
            dts,
        );
        if dts == 0 {
            info.presentation = Some(AudioPresentation {
                skip_samples: 1024,
                play_samples: None,
            });
        }
        mux.write_frame(&MediaFrame::Audio {
            frame_info: info,
            payload: Bytes::from_static(&[0x21, 0x10, 0x04, 0x60]),
        })
        .unwrap();
    }
    if video_ns != 0 {
        mux.write_frame(&frames[2]).unwrap();
    }
    mux.finish().unwrap();
    wire
}

#[test]
fn negative_cts_reserves_decode_lead_with_and_without_untrimmed_audio() {
    let mut inputs = build_h264_and_opus_test_frames();
    for (index, pts, dts) in [(2, 266_666_667, 200_000_000), (5, 166_666_667, 233_333_333)] {
        let MediaFrame::Video { frame_info, .. } = &mut inputs[index] else {
            unreachable!()
        };
        frame_info.timestamp = MediaFrameTimestamp::new(pts, dts);
    }
    let MediaFrame::Audio { frame_info, .. } = &mut inputs[3] else {
        unreachable!()
    };
    frame_info.timestamp_nano = 200_000_000;
    for audio in [false, true] {
        let mut wire = Vec::new();
        let mut mux = Fmp4Muxer::new(&mut wire, Default::default());
        let mut cmaf = CmafSegmenter::new(CmafSegmenterConfig {
            expect_audio: audio,
            ..Default::default()
        })
        .unwrap();
        let mut events = Vec::new();
        for i in [0, 1, 3, 2, 5] {
            if !audio && inputs[i].is_audio() {
                continue;
            }
            mux.write_frame(&inputs[i]).unwrap();
            events.extend(cmaf.push_frame(&inputs[i]).unwrap());
        }
        mux.finish().unwrap();
        events.extend(cmaf.finish().unwrap());
        let [
            CmafEvent::Init(_),
            CmafEvent::Part(part),
            CmafEvent::Segment(seg),
        ] = events.as_slice()
        else {
            panic!("expected one completed CMAF segment");
        };
        assert_eq!(part.tracks, seg.parts[0].tracks);
        let video = part.tracks.video.unwrap();
        // The second picture presents first. Its negative CTS places it at
        // zero while the first picture sets the end at 100 ms + one frame.
        assert_eq!(
            (video.timescale, video.start, video.end),
            (90_000, 0, 12_000)
        );
        // The audio tfdt is zero, but the movie edit delays the Opus packet.
        assert_eq!(
            part.tracks.audio.map(|s| (s.timescale, s.start, s.end)),
            audio.then_some((48_000, 1_600, 2_560))
        );
        let boxes = extract_top_level_boxes(&wire);
        let moof = MovieFragmentBox::decode_exact(boxes[2].1.clone()).unwrap();
        assert_eq!(
            moof.trafs[0].tfdt.as_ref().unwrap().base_media_decode_time,
            3_000
        );
        let mut demux = Fmp4StreamDemuxEngine::new(Default::default());
        let mut frames = Vec::new();
        demux.push_bytes(&wire, &mut frames).unwrap();
        demux.finish_eof().unwrap();
        let pts: Vec<_> = frames
            .iter()
            .filter_map(|f| match f {
                MediaFrame::Video { frame_info, .. } => Some(frame_info.timestamp.pts()),
                _ => None,
            })
            .collect();
        assert_eq!(pts.len(), 2);
        assert!(pts[0].abs_diff(100_000_000) <= 1);
        assert!(pts[1] <= 1);
        let audio_pts = frames.iter().find_map(|f| match f {
            MediaFrame::Audio { frame_info, .. } => Some(frame_info.timestamp_nano),
            _ => None,
        });
        assert_eq!(audio_pts, audio.then_some(33_333_333));
    }
}

#[test]
fn late_video_uses_the_recordings_aac_priming_after_a_hard_cut() {
    let wire = primed_aac_recording(100_000_000, 20_000_000);
    let boxes = extract_top_level_boxes(&wire);
    let moov = MovieBox::decode_exact(boxes[1].1.clone()).unwrap();
    let first = MovieFragmentBox::decode_exact(boxes[2].1.clone()).unwrap();
    assert_eq!(first.trafs.len(), 1);
    assert_eq!(first.trafs[0].tfhd.track_id, moov.tracks[1].tkhd.track_id);
    for (track, skip) in moov.tracks.iter().zip([1920, 1024]) {
        let entries = &track.edts.as_ref().unwrap().elst.as_ref().unwrap().entries;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].media_time, skip);
    }
    let mut demux = Fmp4StreamDemuxEngine::new(Default::default());
    let mut frames = Vec::new();
    demux.push_bytes(&wire, &mut frames).unwrap();
    demux.finish_eof().unwrap();
    let audio: Vec<_> = frames
        .iter()
        .filter_map(|f| match f {
            MediaFrame::Audio { frame_info, .. } => Some(frame_info),
            _ => None,
        })
        .collect();
    assert_eq!(audio.len(), 2);
    assert_eq!(audio[0].presentation.unwrap().skip_samples, 1024);
    assert_eq!(audio[0].timestamp_nano, 0);
    assert_eq!(audio[1].timestamp_nano, 21_333_333);
    let video = frames
        .iter()
        .find_map(|f| match f {
            MediaFrame::Video { frame_info, .. } => Some(frame_info.timestamp.pts()),
            _ => None,
        })
        .unwrap();
    assert_eq!(video, 100_000_000);
}

#[test]
fn hybrid_mp4_includes_empty_stbl_fragmented_audio_preroll() {
    let src_out = primed_aac_recording(0, 1_000_000_000);
    // Move only video sample 0 into moov/stbl while leaving AAC stbl empty and keeping moof/mdat.
    let boxes = extract_top_level_boxes(&src_out);
    let ftyp_bytes = encode_raw_box(FourCC::FTYP, &boxes[0].1).unwrap();
    let mut moov = MovieBox::decode_exact(boxes[1].1.clone()).unwrap();
    let moof = MovieFragmentBox::decode_exact(boxes[2].1.clone()).unwrap();
    let mdat_payload = boxes[3].1.clone();
    let v_traf = &moof.trafs[0];
    let v_size = v_traf.truns[0].samples[0].size.unwrap();
    let v_dur = v_traf.truns[0].samples[0].duration.unwrap();
    let mut moof_audio_only = moof.clone();
    moof_audio_only.trafs.retain(|t| t.tfhd.track_id == 2);
    // Keep audio sample offset valid inside mdat: shift moof_audio_only.data_offset after encoding.
    let v_stbl = &mut moov.tracks[0].mdia.minf.stbl;
    v_stbl.stts.entries = vec![mp4_formats::boxes::SttsEntry {
        sample_count: 1,
        sample_delta: v_dur,
    }];
    v_stbl.stsc.entries = vec![mp4_formats::boxes::StscEntry {
        first_chunk: std::num::NonZeroU32::new(1).unwrap(),
        samples_per_chunk: 1,
        sample_description_index: std::num::NonZeroU32::new(1).unwrap(),
    }];
    v_stbl.stsz.mode = mp4_formats::boxes::SampleSizeMode::Variable(vec![v_size]);
    // Give AAC a single media_time=1024 edit list (no empty delay) so edit_shift_ns = -21.33ms.
    moov.tracks[1].edts = Some(mp4_formats::boxes::EditBox {
        elst: Some(mp4_formats::boxes::EditListBox {
            full_header: FullBoxHeader::new(0, 0),
            entries: vec![mp4_formats::boxes::EditListEntry {
                segment_duration: 0,
                media_time: 1024,
                media_rate_integer: 1,
                media_rate_fraction: 0,
            }],
        }),
    });
    let moof_bytes_placeholder = encode_box(FourCC::MOOF, &moof_audio_only).unwrap();
    let mdat_bytes = encode_raw_box(FourCC::MDAT, &mdat_payload).unwrap();
    // Placeholder offset before computing real mdat payload offset.
    moov.tracks[0].mdia.minf.stbl.stco.offsets = vec![0];
    let moov_bytes_placeholder = encode_box(FourCC::MOOV, &moov).unwrap();
    let mdat_data_start =
        ftyp_bytes.len() + moov_bytes_placeholder.len() + moof_bytes_placeholder.len() + 8;
    moov.tracks[0].mdia.minf.stbl.stco.offsets = vec![mdat_data_start as u64];
    let moov_bytes = encode_box(FourCC::MOOV, &moov).unwrap();
    moof_audio_only.trafs[0].truns[0].data_offset =
        Some((moof_bytes_placeholder.len() + 8 + v_size as usize) as i32);
    let moof_bytes = encode_box(FourCC::MOOF, &moof_audio_only).unwrap();

    let mut hybrid = Vec::new();
    hybrid.extend_from_slice(&ftyp_bytes);
    hybrid.extend_from_slice(&moov_bytes);
    hybrid.extend_from_slice(&moof_bytes);
    hybrid.extend_from_slice(&mdat_bytes);

    let mut demuxer = Mp4Demuxer::open(
        Cursor::new(hybrid),
        mp4_adapter::demux::Mp4DemuxConfig::default(),
    )
    .unwrap();
    let mut audio_dts = Vec::new();
    let mut video_dts = None;
    while let Some(frame) = demuxer.next_frame().unwrap() {
        match frame {
            MediaFrame::Audio { frame_info, .. } => audio_dts.push(frame_info.timestamp_nano),
            MediaFrame::Video { frame_info, .. } => video_dts = Some(frame_info.timestamp.dts()),
            _ => {}
        }
    }
    assert_eq!(audio_dts.len(), 2);
    assert!(
        audio_dts[1] > audio_dts[0],
        "hybrid MP4 fragmented AAC packet 0 and 1 must not collide at DTS 0: {audio_dts:?}"
    );
    assert_eq!(audio_dts[0], 0);
    assert_eq!(video_dts, Some(21_333_333));
    assert_eq!(audio_dts[1], 21_333_333);
}

#[test]
fn video_presentation_uses_the_physical_cts_extent_and_a_common_audio_origin() {
    use mp4_adapter::mux::VideoPresentation;
    let sample_movie = |edit: VideoPresentation, pts: [u64; 3], first_dts: u64, audio: bool| {
        let base = build_h264_and_opus_test_frames();
        let mut output = Cursor::new(Vec::new());
        let mut mux = Mp4Muxer::new(&mut output).with_video_presentation(edit);
        mux.write_frame(&base[0])?;
        if audio {
            mux.write_frame(&base[1])?;
            mux.write_frame(&base[3])?;
        }
        for (i, pts_ms) in pts.into_iter().enumerate() {
            let mut frame = base[if i == 0 { 2 } else { 5 }].clone();
            let MediaFrame::Video { frame_info, .. } = &mut frame else {
                unreachable!()
            };
            frame_info.timestamp = MediaFrameTimestamp::new(
                pts_ms * 1_000_000,
                (first_dts + 40 * i as u64) * 1_000_000,
            );
            mux.write_frame(&frame)?;
        }
        mux.finish()?;
        let boxes = extract_top_level_boxes(output.get_ref());
        let (_, raw) = boxes.into_iter().find(|(t, _)| *t == FourCC::MOOV).unwrap();
        Ok::<_, mp4_adapter::errors::Mp4AdapterError>(MovieBox::decode_exact(raw).unwrap())
    };
    let edit = VideoPresentation::try_new(20_000_000, 50_000_000).unwrap();
    for (pts, first_dts, shift) in [
        ([40, 120, 80], 0, 40),
        ([80, 0, 40], 0, 0),
        ([0, 80, 40], 40, 0),
    ] {
        let movie = sample_movie(edit, pts, first_dts, true).unwrap();
        let scale = movie.mvhd.timescale;
        assert_eq!(
            scale,
            edit.movie_timescale(Some((
                NonZeroU32::new(48_000).unwrap(),
                (shift + 20) * 1_000_000
            )))
            .unwrap()
        );
        assert_eq!(scale.get(), 48_000);
        let track = &movie.tracks[0];
        assert_eq!(track.mdia.mdhd.timescale.get(), 90_000);
        assert_eq!(track.mdia.mdhd.duration, (120 + shift) * 90);
        assert_eq!(track.mdia.minf.stbl.stsz.sample_count(), 3);
        let entries = &track.edts.as_ref().unwrap().elst.as_ref().unwrap().entries;
        assert_eq!(entries.len(), 2);
        assert!(entries[0].is_empty());
        assert_eq!(entries[0].segment_duration, (shift + 20) * 48);
        assert_eq!(entries[1].media_time, ((shift + 20) * 90) as i64);
        assert_eq!(entries[1].segment_duration, 50 * 48);
        assert_eq!(track.tkhd.duration, (shift + 70) * 48);
        assert_eq!(movie.mvhd.duration, track.tkhd.duration);
    }
    // A pure tail cut must still emit an edit even when media_time = 0.
    let tail = VideoPresentation::try_new(0, 49_999_999).unwrap();
    let movie = sample_movie(tail, [0, 80, 40], 0, false).unwrap();
    let track = &movie.tracks[0];
    assert_eq!(movie.mvhd.timescale.get(), 1_000_000_000);
    assert_eq!(movie.mvhd.duration, 49_999_999);
    assert_eq!(track.tkhd.duration, 49_999_999);
    assert_eq!(track.mdia.mdhd.duration, 10_800);
    let entries = &track.edts.as_ref().unwrap().elst.as_ref().unwrap().entries;
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].media_time, 0);
    assert_eq!(entries[0].segment_duration, 49_999_999);
    let beyond = VideoPresentation::try_new(40_000_000, 80_000_001).unwrap();
    assert!(sample_movie(beyond, [0, 80, 40], 0, false).is_err());
}

#[test]
fn video_presentation_rejects_unrepresentable_boundaries_and_an_audio_only_movie() {
    use mp4_adapter::mux::VideoPresentation;
    for (skip, span) in [(0, 0), (1, 1_000_000), (u64::MAX, 1)] {
        assert!(VideoPresentation::try_new(skip, span).is_err());
    }
    let edit = VideoPresentation::try_new(0, 10_000_000).unwrap();
    assert!(
        edit.movie_timescale(Some((NonZeroU32::new(44_100).unwrap(), 1)))
            .is_err()
    );
    assert_eq!(
        edit.movie_timescale(Some((NonZeroU32::new(48_000).unwrap(), 1)))
            .unwrap()
            .get(),
        3_000_000_000
    );
    let base = build_h264_and_opus_test_frames();
    let mut output = Cursor::new(Vec::new());
    let mut mux = Mp4Muxer::new(&mut output).with_video_presentation(edit);
    mux.write_frame(&base[1]).unwrap();
    mux.write_frame(&base[3]).unwrap();
    assert!(mux.finish().is_err());
}
