use super::*;

#[test]
fn cmaf_codecs_requires_a_declaration_for_every_present_track() {
    use codec_av1::{
        av1c::Av1CodecConfigurationRecord,
        obu::{Av1ObuType, encode_av1_obus, split_av1_obus},
        seq::Av1SequenceHeader,
    };
    use wire_codec::cicp::CicpColorPrimaries;

    let obus = split_av1_obus(Bytes::from_static(include_bytes!(
        "../../../../codec/av1/tests/data/422-grain-8.obu"
    )))
    .unwrap();
    let obu = |kind| obus.iter().find(|o| o.header.obu_type == kind).unwrap();
    let mut seq = Av1SequenceHeader::try_from(obu(Av1ObuType::SequenceHeader)).unwrap();
    let frame = encode_av1_obus(std::slice::from_ref(obu(Av1ObuType::Frame)));
    for primaries in [1, 100] {
        // Both fit the sequence header. Only the first fits the two-digit av01 field.
        seq.color_config.color_description_present = true;
        seq.color_config.color_primaries = CicpColorPrimaries::try_from_u8(primaries).unwrap();
        let record = Av1CodecConfigurationRecord::try_from(&seq).unwrap();
        let mut mux = CmafSegmenter::new(Default::default()).unwrap();
        let mut events = Vec::new();
        for input in [
            MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(VideoConfig::try_from(record).unwrap()),
                layer_id: None,
            },
            aac_config(),
            MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AV1,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_nano(0),
                ),
                payload: VideoFrameUnit::Av1 {
                    frame: frame.clone(),
                },
            },
            aac_frame(0, ChannelLayout::Stereo),
        ] {
            events.extend(mux.push_frame(&input).unwrap());
        }
        events.extend(mux.finish().unwrap());
        let Some(CmafEvent::Init(init)) = events.first() else {
            panic!("missing CMAF init");
        };
        assert!(init.has_video && init.has_audio);
        let (_, moov) = extract_top_level_boxes(&init.bytes)
            .into_iter()
            .find(|(kind, _)| *kind == FourCC::MOOV)
            .unwrap();
        let movie = MovieBox::decode_exact(moov).unwrap();
        assert_eq!(movie.tracks.len(), 2);
        let mut entries = movie
            .tracks
            .iter()
            .flat_map(|t| &t.mdia.minf.stbl.stsd.entries);
        assert!(
            entries
                .clone()
                .any(|e| matches!(e, SampleEntry::Mp4a { .. }))
        );
        let av1c = entries
            .find_map(|entry| match entry {
                SampleEntry::Av1 { av1c, .. } => Some(av1c.clone()),
                _ => None,
            })
            .unwrap();
        let saved = Av1CodecConfigurationRecord::decode_checked(av1c).unwrap();
        assert_eq!(saved.parse_sequence_header().unwrap().as_ref(), Some(&seq));
        assert_eq!(init.audio_codec_rfc6381.as_deref(), Some("mp4a.40.2"));
        if primaries == 100 {
            assert_eq!(init.video_codec_rfc6381, None);
            assert_eq!(init.codecs_attr(), None);
        } else {
            let codecs = init.codecs_attr().unwrap();
            assert!(codecs.starts_with("av01.") && codecs.ends_with(",mp4a.40.2"));
            let mut missing_audio = init.clone();
            missing_audio.audio_codec_rfc6381 = None;
            assert_eq!(missing_audio.codecs_attr(), None);
        }
    }
}

#[test]
fn cmaf_pre_video_audio_hold_keyframeless_force_cut_and_live_mux_audio_fallback_and_traced() {
    use mp4_adapter::live::FragmentMode;

    let base = build_h264_and_opus_test_frames();
    let vcfg = base[0].clone();
    let acfg = base[1].clone();
    let idr_payload = match &base[2] {
        MediaFrame::Video { payload, .. } => payload.clone(),
        _ => unreachable!(),
    };
    let p_payload = match &base[5] {
        MediaFrame::Video { payload, .. } => payload.clone(),
        _ => unreachable!(),
    };

    // 1. CmafSegmenter holds pre-first-video-sample audio so part_0 of seg_0 starts with IDR (independent=true),
    //    and force-cuts non-independent segment when keyframeless video exceeds max_segment_duration_ns!
    let mut seg = CmafSegmenter::new(CmafSegmenterConfig {
        min_segment_duration_ns: 200_000_000,
        target_segment_duration_ns: 400_000_000,
        part_target_duration_ns: 100_000_000,
        max_segment_duration_ns: 500_000_000,
        ..Default::default()
    })
    .unwrap();

    let mut events = Vec::new();
    events.extend(seg.push_frame(&vcfg).unwrap());
    events.extend(seg.push_frame(&acfg).unwrap());

    // Push 10 audio frames (0..180ms, exceeding part_target_duration_ns=100ms) BEFORE first video IDR!
    for i in 0..10u64 {
        let evs = seg
            .push_frame(&MediaFrame::Audio {
                frame_info: AudioFrameInfo::new(
                    AudioCodecCommon::OPUS,
                    FrameType::KeyFrame,
                    SampleRate::Hz48000,
                    SampleFormat::S16,
                    ChannelLayout::Stereo,
                    i * 20_000_000,
                ),
                payload: Bytes::from_static(&[0xF8, 0xFF, 0xFE, 0x01]),
            })
            .unwrap();
        assert!(
            !evs.iter().any(|e| matches!(e, CmafEvent::Part(_))),
            "must hold pre-video audio until initial video frame arrives"
        );
        events.extend(evs);
    }

    // Now push initial IDR at 200ms, followed ONLY by non-IDR P-frames up to 900ms (> max_segment_duration_ns=500ms)
    for i in 0..8u64 {
        let ts = 200_000_000 + i * 100_000_000;
        let is_idr = i == 0;
        events.extend(
            seg.push_frame(&MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AVC,
                    if is_idr {
                        FrameType::KeyFrame
                    } else {
                        FrameType::CodedFrames
                    },
                    MediaFrameTimestamp::with_timestamp_nano(ts),
                ),
                payload: if is_idr {
                    idr_payload.clone()
                } else {
                    p_payload.clone()
                },
            })
            .unwrap(),
        );
    }
    events.extend(seg.finish().unwrap());

    let cmaf_segments: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            CmafEvent::Segment(s) => Some(s),
            _ => None,
        })
        .collect();
    assert!(cmaf_segments.len() >= 2);
    assert!(
        cmaf_segments[0].independent,
        "seg_0 must start on initial IDR"
    );
    assert!(cmaf_segments[0].parts[0].independent);
    assert!(
        !cmaf_segments[1].independent,
        "keyframeless ceiling force-cut segment must be marked independent=false"
    );

    // 2. Fmp4StreamMuxEngine audio-only fallback when expect_video=true never receives VideoConfig
    let mut fallback_mux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
        expect_video: true,
        expect_audio: true,
        fragment_mode: FragmentMode::EveryKeyframe,
        max_pending_frames: 3,
        ..Default::default()
    })
    .unwrap();
    let cfg_trace = fallback_mux.push_frame_traced(&acfg).unwrap();
    assert!(cfg_trace.accepted);
    let dup_cfg_trace = fallback_mux.push_frame_traced(&acfg).unwrap();
    assert!(!dup_cfg_trace.accepted);

    let mut emitted_chunks = Vec::new();
    for i in 0..4u64 {
        let tr = fallback_mux
            .push_frame_traced(&MediaFrame::Audio {
                frame_info: AudioFrameInfo::new(
                    AudioCodecCommon::OPUS,
                    FrameType::KeyFrame,
                    SampleRate::Hz48000,
                    SampleFormat::S16,
                    ChannelLayout::Stereo,
                    i * 20_000_000,
                ),
                payload: Bytes::from_static(&[0xF8, 0xFF, 0xFE, 0x01]),
            })
            .unwrap();
        assert!(tr.accepted);
        emitted_chunks.extend(tr.into_chunks());
    }
    assert!(fallback_mux.init_emitted());
    assert_eq!(emitted_chunks.len(), 2);
    assert!(emitted_chunks[0].is_init);
    assert!(!emitted_chunks[1].is_init);
    assert_eq!(emitted_chunks[1].video_samples, 0);
    assert_eq!(emitted_chunks[1].audio_samples, 3);

    let tail = fallback_mux.flush_traced().unwrap();
    assert_eq!(tail.len(), 1);
    assert_eq!(tail[0].audio_samples, 1);

    // 3. Fmp4StreamMuxEngine EveryKeyframe separates chunks_before_frame on IDR cut
    let mut gop_mux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
        expect_video: true,
        expect_audio: false,
        fragment_mode: FragmentMode::EveryKeyframe,
        ..Default::default()
    })
    .unwrap();
    // Video frame before VideoConfig is ignored (accepted = false)
    assert!(!gop_mux.push_frame_traced(&base[2]).unwrap().accepted);
    assert!(gop_mux.push_frame_traced(&vcfg).unwrap().accepted);
    let t0 = gop_mux.push_frame_traced(&base[2]).unwrap();
    assert!(t0.accepted && t0.chunks_before_frame.is_empty() && t0.chunks_after_frame.is_empty());
    let t1 = gop_mux.push_frame_traced(&base[5]).unwrap();
    assert!(t1.accepted && t1.chunks_before_frame.is_empty());
    // Next IDR flushes previous 2-sample GOP in chunks_before_frame!
    let t2 = gop_mux.push_frame_traced(&base[6]).unwrap();
    assert!(t2.accepted);
    assert_eq!(t2.chunks_before_frame.len(), 2); // [Init, Fragment(2 video)]
    assert!(t2.chunks_before_frame[0].is_init);
    assert_eq!(t2.chunks_before_frame[1].video_samples, 2);
    assert!(t2.chunks_after_frame.is_empty());
}

#[test]
fn cmaf_silent_video_audio_fallback_cut_pause_resume_and_eos_duration() {
    let base = build_h264_and_opus_test_frames();
    let vcfg = base[0].clone();
    let acfg = base[1].clone();
    let idr = NalUnit::decode_exact(Bytes::from_static(TEST_IDR_NALU)).unwrap();
    let non_idr = NalUnit::decode_exact(Bytes::from_static(TEST_NON_IDR_NALU)).unwrap();

    let mk_video = |ts_ns: u64, is_key: bool| MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::AVC,
            if is_key {
                FrameType::KeyFrame
            } else {
                FrameType::CodedFrames
            },
            MediaFrameTimestamp::with_timestamp_nano(ts_ns),
        ),
        payload: VideoFrameUnit::H264 {
            nal_units: vec![if is_key { idr.clone() } else { non_idr.clone() }],
        },
    };
    let mk_opus_audio = |ts_ns: u64| MediaFrame::Audio {
        frame_info: AudioFrameInfo::new(
            AudioCodecCommon::OPUS,
            FrameType::KeyFrame,
            SampleRate::Hz48000,
            SampleFormat::S16,
            ChannelLayout::Stereo,
            ts_ns,
        ),
        payload: Bytes::from_static(&[0xF8, 0xFF, 0xFE, 0x01]),
    };

    // 1. 1 video IDR at 0 ms + audio every 20 ms up to 1000 ms (0..=50 -> 0..1000 ms DTS, 1020 ms end)
    //    with max_segment_duration_ns = 500 ms -> emits complete segment(s) before EOS including forced
    //    non-independent fallback segment (independent == false), and finish() total duration ~1000..1020 ms!
    let mut seg1 = CmafSegmenter::new(CmafSegmenterConfig {
        expect_video: true,
        expect_audio: true,
        min_segment_duration_ns: 250_000_000,
        target_segment_duration_ns: 500_000_000,
        part_target_duration_ns: 200_000_000,
        max_segment_duration_ns: 500_000_000,
        ..Default::default()
    })
    .unwrap();

    let mut pre_eos_events = Vec::new();
    pre_eos_events.extend(seg1.push_frame(&vcfg).unwrap());
    pre_eos_events.extend(seg1.push_frame(&acfg).unwrap());
    pre_eos_events.extend(seg1.push_frame(&mk_video(0, true)).unwrap());
    for i in 0..50u64 {
        pre_eos_events.extend(seg1.push_frame(&mk_opus_audio(i * 20_000_000)).unwrap());
    }
    let pre_eos_segments: Vec<_> = pre_eos_events
        .iter()
        .filter_map(|e| match e {
            CmafEvent::Segment(s) => Some(s.clone()),
            _ => None,
        })
        .collect();
    assert!(
        !pre_eos_segments.is_empty(),
        "must emit at least one segment around 500 ms before EOS when video goes silent"
    );

    let mut all_events1 = pre_eos_events;
    all_events1.extend(seg1.finish().unwrap());
    let segments1: Vec<_> = all_events1
        .iter()
        .filter_map(|e| match e {
            CmafEvent::Segment(s) => Some(s),
            _ => None,
        })
        .collect();
    assert!(segments1.len() >= 2);
    assert!(segments1[0].independent);
    assert!(
        segments1[1..].iter().any(|s| !s.independent),
        "silent-video fallback segment without IDR must have independent == false"
    );
    let total_dur1: u64 = segments1.iter().map(|s| s.duration_ns).sum();
    assert!(
        (980_000_000..=1_040_000_000).contains(&total_dur1),
        "expected ~1000 ms total duration, got {total_dur1} ns"
    );

    // 2. Video pause then resume: IDR at 0 ms -> audio only for 600 ms -> video IDR resumes at 600..1200 ms.
    let mut seg2 = CmafSegmenter::new(CmafSegmenterConfig {
        expect_video: true,
        expect_audio: true,
        min_segment_duration_ns: 300_000_000,
        target_segment_duration_ns: 500_000_000,
        part_target_duration_ns: 200_000_000,
        max_segment_duration_ns: 500_000_000,
        ..Default::default()
    })
    .unwrap();
    let mut events2 = Vec::new();
    events2.extend(seg2.push_frame(&vcfg).unwrap());
    events2.extend(seg2.push_frame(&acfg).unwrap());
    events2.extend(seg2.push_frame(&mk_video(0, true)).unwrap());
    for i in 0..30u64 {
        // 0..580 ms audio while video is paused
        events2.extend(seg2.push_frame(&mk_opus_audio(i * 20_000_000)).unwrap());
    }
    // Resume video at 600 ms..1200 ms (IDRs at 600 ms and 900 ms) + interleaved audio 600..1180 ms
    for step in 0..30u64 {
        let a_ts = 600_000_000 + step * 20_000_000;
        events2.extend(seg2.push_frame(&mk_opus_audio(a_ts)).unwrap());
        if step % 3 == 0 {
            let v_ts = 600_000_000 + (step / 3) * 60_000_000;
            let is_idr = v_ts == 600_000_000 || v_ts == 900_000_000;
            events2.extend(seg2.push_frame(&mk_video(v_ts, is_idr)).unwrap());
        }
    }
    events2.extend(seg2.finish().unwrap());

    let parts2: Vec<_> = events2
        .iter()
        .filter_map(|e| match e {
            CmafEvent::Part(p) => Some(p),
            _ => None,
        })
        .collect();
    let segments2: Vec<_> = events2
        .iter()
        .filter_map(|e| match e {
            CmafEvent::Segment(s) => Some(s),
            _ => None,
        })
        .collect();
    // Every emitted part and segment must have real duration (no 1 ms clamping glitches!)
    for p in &parts2 {
        assert!(
            p.duration_ns >= 20_000_000,
            "part duration glitch detected: msn={} part={} duration_ns={}",
            p.msn,
            p.part_index,
            p.duration_ns
        );
    }
    assert!(
        segments2
            .windows(2)
            .all(|w| w[1].start_ns == w[0].start_ns + w[0].duration_ns)
    );
    // Resumed segments starting at >= 600 ms must recover video keyframe independence!
    assert!(
        segments2
            .iter()
            .filter(|s| s.start_ns >= 600_000_000)
            .all(|s| s.independent),
        "resumed video segments must be IDR-aligned independent=true: {segments2:?}"
    );
    let total_dur2: u64 = segments2.iter().map(|s| s.duration_ns).sum();
    assert!(
        (1_180_000_000..=1_260_000_000).contains(&total_dur2),
        "expected ~1200 ms total duration, got {total_dur2} ns"
    );

    // 3. Direct EOS after 1 IDR at 0 ms + 400 ms audio (20 frames * 20 ms) -> finish() duration ~400 ms!
    let mut seg3 = CmafSegmenter::new(CmafSegmenterConfig {
        expect_video: true,
        expect_audio: true,
        max_segment_duration_ns: 500_000_000,
        ..Default::default()
    })
    .unwrap();
    let mut events3 = Vec::new();
    events3.extend(seg3.push_frame(&vcfg).unwrap());
    events3.extend(seg3.push_frame(&acfg).unwrap());
    events3.extend(seg3.push_frame(&mk_video(0, true)).unwrap());
    for i in 0..20u64 {
        events3.extend(seg3.push_frame(&mk_opus_audio(i * 20_000_000)).unwrap());
    }
    events3.extend(seg3.finish().unwrap());
    let segments3: Vec<_> = events3
        .iter()
        .filter_map(|e| match e {
            CmafEvent::Segment(s) => Some(s),
            _ => None,
        })
        .collect();
    assert_eq!(segments3.len(), 1);
    assert_eq!(segments3[0].duration_ns, 400_000_000);
}

#[test]
fn cmaf_video_resume_single_keyframe_immediate_eos_matches_moof_timeline() {
    let base = build_h264_and_opus_test_frames();
    let vcfg = base[0].clone();
    let acfg = base[1].clone();
    let idr = NalUnit::decode_exact(Bytes::from_static(TEST_IDR_NALU)).unwrap();
    let non_idr = NalUnit::decode_exact(Bytes::from_static(TEST_NON_IDR_NALU)).unwrap();

    let mk_video = |ts_ms: u64, is_key: bool| MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::AVC,
            if is_key {
                FrameType::KeyFrame
            } else {
                FrameType::CodedFrames
            },
            MediaFrameTimestamp::with_timestamp_nano(ts_ms * 1_000_000),
        ),
        payload: VideoFrameUnit::H264 {
            nal_units: vec![if is_key { idr.clone() } else { non_idr.clone() }],
        },
    };
    let mk_opus_audio = |ts_ms: u64| MediaFrame::Audio {
        frame_info: AudioFrameInfo::new(
            AudioCodecCommon::OPUS,
            FrameType::KeyFrame,
            SampleRate::Hz48000,
            SampleFormat::S16,
            ChannelLayout::Stereo,
            ts_ms * 1_000_000,
        ),
        payload: Bytes::from_static(&[0xF8, 0xFF, 0xFE, 0x01]),
    };

    let mut seg = CmafSegmenter::new(CmafSegmenterConfig {
        expect_video: true,
        expect_audio: true,
        max_segment_duration_ns: 500_000_000,
        ..Default::default()
    })
    .unwrap();

    let mut events = Vec::new();
    events.extend(seg.push_frame(&vcfg).unwrap());
    events.extend(seg.push_frame(&acfg).unwrap());

    // Video DTS at 0, 40, 80 ms; Opus audio every 20 ms from 0..=660 ms;
    // then video resumes with a single IDR at 680 ms followed immediately by EOS.
    for ms in (0..=660u64).step_by(20) {
        if ms == 0 {
            events.extend(seg.push_frame(&mk_video(0, true)).unwrap());
        } else if ms == 40 || ms == 80 {
            events.extend(seg.push_frame(&mk_video(ms, false)).unwrap());
        }
        events.extend(seg.push_frame(&mk_opus_audio(ms)).unwrap());
    }
    events.extend(seg.push_frame(&mk_video(680, true)).unwrap());
    events.extend(seg.finish().unwrap());

    let segments: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            CmafEvent::Segment(s) => Some(s),
            _ => None,
        })
        .collect();
    let last_seg = segments.last().expect("expected final resumed segment");
    assert_eq!(last_seg.start_ns, 680_000_000);
    assert_eq!(last_seg.duration_ns, 40_000_000);
    let playlist_end_ns = last_seg.start_ns + last_seg.duration_ns;
    assert_eq!(playlist_end_ns, 720_000_000);

    let boxes = extract_top_level_boxes(&last_seg.bytes);
    let mut saw_video_traf = false;
    for (box_type, payload) in &boxes {
        if *box_type == FourCC::MOOF {
            let moof = MovieFragmentBox::decode_exact(payload.clone()).unwrap();
            for traf in &moof.trafs {
                if traf.tfhd.track_id == 1 {
                    saw_video_traf = true;
                    let tfdt = traf
                        .tfdt
                        .as_ref()
                        .expect("tfdt present")
                        .base_media_decode_time;
                    assert_eq!(tfdt, 61_200, "680ms at 90kHz must be 61200 ticks");
                    let default_dur = traf.tfhd.default_sample_duration.unwrap_or(0);
                    let trun_sum: u64 = traf
                        .truns
                        .iter()
                        .flat_map(|tr| tr.samples.iter())
                        .map(|s| u64::from(s.duration.unwrap_or(default_dur)))
                        .sum();
                    assert_eq!(
                        trun_sum, 3_600,
                        "single resumed video frame before EOS must preserve 40ms (3600 tick) step, not 600ms pause gap"
                    );
                    let media_end_ns = ((tfdt + trun_sum) * 1_000_000_000) / 90_000;
                    assert_eq!(
                        media_end_ns, playlist_end_ns,
                        "moof tfdt + sum(trun.duration) must match declared playlist segment end"
                    );
                }
            }
        }
    }
    assert!(
        saw_video_traf,
        "expected video traf in final resumed segment"
    );
}

#[test]
fn cmaf_video_resume_followed_by_next_frame_eos_revises_prediction_and_matches_moof() {
    let base = build_h264_and_opus_test_frames();
    let vcfg = base[0].clone();
    let acfg = base[1].clone();
    let idr = NalUnit::decode_exact(Bytes::from_static(TEST_IDR_NALU)).unwrap();
    let non_idr = NalUnit::decode_exact(Bytes::from_static(TEST_NON_IDR_NALU)).unwrap();

    let mk_video = |ts_ms: u64, is_key: bool| MediaFrame::Video {
        frame_info: VideoFrameInfo::new(
            VideoCodecCommon::AVC,
            if is_key {
                FrameType::KeyFrame
            } else {
                FrameType::CodedFrames
            },
            MediaFrameTimestamp::with_timestamp_nano(ts_ms * 1_000_000),
        ),
        payload: VideoFrameUnit::H264 {
            nal_units: vec![if is_key { idr.clone() } else { non_idr.clone() }],
        },
    };
    let mk_opus_audio = |ts_ms: u64| MediaFrame::Audio {
        frame_info: AudioFrameInfo::new(
            AudioCodecCommon::OPUS,
            FrameType::KeyFrame,
            SampleRate::Hz48000,
            SampleFormat::S16,
            ChannelLayout::Stereo,
            ts_ms * 1_000_000,
        ),
        payload: Bytes::from_static(&[0xF8, 0xFF, 0xFE, 0x01]),
    };

    let mut seg = CmafSegmenter::new(CmafSegmenterConfig {
        expect_video: true,
        expect_audio: true,
        max_segment_duration_ns: 500_000_000,
        ..Default::default()
    })
    .unwrap();

    let mut events = Vec::new();
    events.extend(seg.push_frame(&vcfg).unwrap());
    events.extend(seg.push_frame(&acfg).unwrap());

    // Video DTS 0, 40, 80 ms; Opus every 20 ms through 460 ms (covers 0..480 ms);
    // video resumes IDR at 480 ms, followed by another frame at 520 ms, then EOS.
    for ms in (0..=460u64).step_by(20) {
        if ms == 0 {
            events.extend(seg.push_frame(&mk_video(0, true)).unwrap());
        } else if ms == 40 || ms == 80 {
            events.extend(seg.push_frame(&mk_video(ms, false)).unwrap());
        }
        events.extend(seg.push_frame(&mk_opus_audio(ms)).unwrap());
    }
    events.extend(seg.push_frame(&mk_video(480, true)).unwrap());
    events.extend(seg.push_frame(&mk_video(520, false)).unwrap());
    events.extend(seg.finish().unwrap());

    let segments: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            CmafEvent::Segment(s) => Some(s),
            _ => None,
        })
        .collect();
    let last_seg = segments.last().expect("expected final resumed segment");
    assert_eq!(last_seg.start_ns, 480_000_000);
    assert_eq!(last_seg.duration_ns, 80_000_000);
    let playlist_end_ns = last_seg.start_ns + last_seg.duration_ns;
    assert_eq!(playlist_end_ns, 560_000_000);

    let boxes = extract_top_level_boxes(&last_seg.bytes);
    let mut video_tfdt_start: Option<u64> = None;
    let mut video_trun_total: u64 = 0;
    for (box_type, payload) in &boxes {
        if *box_type == FourCC::MOOF {
            let moof = MovieFragmentBox::decode_exact(payload.clone()).unwrap();
            for traf in &moof.trafs {
                if traf.tfhd.track_id == 1 {
                    let tfdt = traf
                        .tfdt
                        .as_ref()
                        .expect("tfdt present")
                        .base_media_decode_time;
                    video_tfdt_start.get_or_insert(tfdt);
                    let default_dur = traf.tfhd.default_sample_duration.unwrap_or(0);
                    let trun_sum: u64 = traf
                        .truns
                        .iter()
                        .flat_map(|tr| tr.samples.iter())
                        .map(|s| u64::from(s.duration.unwrap_or(default_dur)))
                        .sum();
                    video_trun_total += trun_sum;
                }
            }
        }
    }
    let tfdt = video_tfdt_start.expect("expected video traf in final segment");
    assert_eq!(tfdt, 43_200, "480ms at 90kHz must be 43200 ticks");
    assert_eq!(
        video_trun_total, 7_200,
        "two resumed 25fps video frames (480ms, 520ms) must total 80ms (7200 ticks)"
    );
    let media_end_ns = ((tfdt + video_trun_total) * 1_000_000_000) / 90_000;
    assert_eq!(
        media_end_ns, playlist_end_ns,
        "playlist end must match moof tfdt + sum(trun.duration) (560ms, not stale 880ms)"
    );
}

#[test]
fn cmaf_low_fps_660ms_vp8_never_exceeds_max_segment_duration_ceiling() {
    use codec_common::video::{Vp8VideoConfig, reader::parse_nal_units_zero_copy};
    use wire_codec::NaluPackaging;

    let vcfg = MediaFrame::VideoConfig {
        timestamp_nano: 0,
        config: Box::new(VideoConfig::Vp8(Vp8VideoConfig {
            width: Some(320),
            height: Some(180),
            vpcc: Default::default(),
        })),
        layer_id: None,
    };
    // RFC 6386 §9.1: 3-byte frame tag (key=0, ver=0, show=1, part0_size=2 -> [0x50, 0x00, 0x00])
    // + keyframe sync [0x9D, 0x01, 0x2A] + width=320 (0x40, 0x01) + height=180 (0xB4, 0x00) + 2-byte partition0
    let vp8_kf = parse_nal_units_zero_copy(
        Bytes::from_static(&[
            0x50, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x40, 0x01, 0xB4, 0x00, 0x00, 0x00,
        ]),
        VideoCodecCommon::VP8,
        NaluPackaging::LengthPrefixed { len_bytes: 4 },
    )
    .unwrap();
    // RFC 6386 §9.1: interframe (key=1, ver=0, show=1, part0_size=2 -> [0x51, 0x00, 0x00]) + 2-byte partition0
    let vp8_inter = parse_nal_units_zero_copy(
        Bytes::from_static(&[0x51, 0x00, 0x00, 0x55, 0x66]),
        VideoCodecCommon::VP8,
        NaluPackaging::LengthPrefixed { len_bytes: 4 },
    )
    .unwrap();

    let mut seg = CmafSegmenter::new(CmafSegmenterConfig {
        expect_video: true,
        expect_audio: false,
        max_segment_duration_ns: 10_000_000_000,
        ..Default::default()
    })
    .unwrap();

    let mut events = Vec::new();
    events.extend(seg.push_frame(&vcfg).unwrap());
    for idx in 0..=17u64 {
        let is_key = idx == 0 || idx == 16;
        let frame = MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::VP8,
                if is_key {
                    FrameType::KeyFrame
                } else {
                    FrameType::CodedFrames
                },
                MediaFrameTimestamp::with_timestamp_nano(idx * 660_000_000),
            ),
            payload: if is_key {
                vp8_kf.clone()
            } else {
                vp8_inter.clone()
            },
        };
        events.extend(seg.push_frame(&frame).unwrap());
    }
    events.extend(seg.finish().unwrap());

    let segments: Vec<_> = events
        .iter()
        .filter_map(|e| match e {
            CmafEvent::Segment(s) => Some(s),
            _ => None,
        })
        .collect();
    assert_eq!(
        segments.len(),
        3,
        "frames 0..14 (9.90s), frame 15 (0.66s forced), frames 16..17 (1.32s IDR)"
    );
    assert_eq!(segments[0].duration_ns, 9_900_000_000);
    assert!(segments[0].independent);
    assert_eq!(segments[1].duration_ns, 660_000_000);
    assert!(!segments[1].independent);
    assert_eq!(segments[2].duration_ns, 1_320_000_000);
    assert!(segments[2].independent);
    for s in &segments {
        assert!(
            s.duration_ns <= 10_000_000_000,
            "segment {} duration {} exceeded 10s ceiling",
            s.msn,
            s.duration_ns
        );
        let rounded_secs = ((s.duration_ns as f64) / 1_000_000_000.0).round() as u64;
        assert!(
            rounded_secs <= 10,
            "RFC 8216 rounded EXTINF {} exceeded TARGETDURATION 10",
            rounded_secs
        );
    }
}
