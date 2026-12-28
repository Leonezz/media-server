use super::*;
use mp4_adapter::cmaf::CmafSegment;

#[path = "gaps/epochs.rs"]
mod epochs;

#[test]
fn repeated_decode_span_keeps_the_fraction_at_both_endpoints() {
    use media_core::sample::{SampleClock, SamplePayload, SampleSource, SourceSpan};
    use mp4_adapter::demux::{Mp4DecodeSpan, Mp4DemuxFrame};

    let mut span = Mp4DecodeSpan::default();
    let base = build_h264_and_opus_test_frames();
    let mut observe = |mut frame: MediaFrame, timescale: u32, dts: u64, duration: u32| {
        frame.set_decode_timestamp_ns(dts * 1_000_000_000 / u64::from(timescale));
        span.observe(&Mp4DemuxFrame {
            source: Some(SampleSource {
                track_id: if frame.is_video() { 1 } else { 2 },
                description_index: 1,
                generation: 0,
                payload: SamplePayload::Data {
                    span: SourceSpan {
                        offset: 0,
                        size: frame.payload_bytes_len() as u32,
                    },
                    clock: SampleClock {
                        timescale: timescale.try_into().unwrap(),
                        dts,
                        duration,
                        composition_offset: 0,
                    },
                },
            }),
            frame,
            init_box: 0,
            media_box: Some(1),
            fragment_box: None,
        })
        .unwrap();
    };
    // The first picture starts one tick into a 90 kHz clock. The last
    // audio frame ends at 20 ms. Rounding the first DTS to ns before
    // subtraction would introduce 10,000 ns of drift over these repeats.
    observe(base[2].clone(), 90_000, 1, 900);
    observe(base[3].clone(), 48_000, 480, 480);
    assert_eq!(span.repeat_offset_ns(90_000).unwrap(), 1_799_000_000_000);
    assert!(span.repeat_offset_ns(u64::MAX).is_err());
}

fn samples(raw: &[u8], track_id: u32) -> Vec<(u64, u64)> {
    let mut samples = vec![];
    for (kind, bytes) in extract_top_level_boxes(raw) {
        if kind != FourCC::MOOF {
            continue;
        }
        for traf in MovieFragmentBox::decode_exact(bytes).unwrap().trafs {
            if traf.tfhd.track_id != track_id {
                continue;
            }
            let mut dts = traf.tfdt.unwrap().base_media_decode_time;
            for sample in traf.truns.into_iter().flat_map(|run| run.samples) {
                let duration = u64::from(
                    sample
                        .duration
                        .or(traf.tfhd.default_sample_duration)
                        .unwrap(),
                );
                samples.push((dts, duration));
                dts += duration;
            }
        }
    }
    samples
}

fn assert_gap(video: bool, count: u64, step_ms: u64, resume_ms: u64) {
    let mut seg = CmafSegmenter::new(CmafSegmenterConfig {
        expect_video: video,
        expect_audio: !video,
        ..Default::default()
    })
    .unwrap();
    let base = build_h264_and_opus_test_frames();
    let mut events = seg.push_frame(&base[usize::from(!video)]).unwrap();
    let origin_ms = 123_000;
    for ms in (0..count)
        .map(|idx| idx * step_ms)
        .chain([resume_ms, resume_ms + step_ms])
    {
        let mut frame = if video {
            base[if ms == 0 || ms == resume_ms { 2 } else { 5 }].clone()
        } else {
            base[3].clone()
        };
        let ns = (origin_ms + ms) * 1_000_000;
        match &mut frame {
            MediaFrame::Video { frame_info, .. } => {
                frame_info.timestamp = MediaFrameTimestamp::with_timestamp_nano(ns)
            }
            MediaFrame::Audio { frame_info, .. } => frame_info.timestamp_nano = ns,
            _ => unreachable!(),
        }
        events.extend(seg.push_frame(&frame).unwrap());
    }
    events.extend(seg.finish().unwrap());
    for event in &events {
        if let CmafEvent::Part(part) = event {
            assert_eq!(part.discontinuity, part.msn == 1 && part.part_index == 0);
            if part.discontinuity {
                assert_eq!(part.start_ns, resume_ms * 1_000_000);
            }
            assert!(part.duration_ns > 0);
        }
    }
    let segments: Vec<CmafSegment> = events
        .into_iter()
        .filter_map(|event| match event {
            CmafEvent::Segment(segment) => Some(segment),
            _ => None,
        })
        .collect();
    assert_eq!(segments.len(), 2);
    let ticks_per_ms = if video { 90 } else { 48 };
    for (segment, start_ms, sample_count) in
        [(&segments[0], 0, count), (&segments[1], resume_ms, 2)]
    {
        assert_eq!(segment.discontinuity, start_ms == resume_ms);
        assert_eq!(segment.start_ns, start_ms * 1_000_000);
        assert_eq!(segment.duration_ns, sample_count * step_ms * 1_000_000);
        let encoded = samples(&segment.bytes, 1);
        assert_eq!(encoded.len() as u64, sample_count);
        for (idx, (dts, duration)) in encoded.into_iter().enumerate() {
            assert_eq!(dts, (start_ms + idx as u64 * step_ms) * ticks_per_ms);
            assert_eq!(duration, step_ms * ticks_per_ms);
        }
        assert_eq!(
            segment.parts.iter().map(|p| p.duration_ns).sum::<u64>(),
            segment.duration_ns
        );
    }
}

#[test]
fn cmaf_missing_660ms_frame_at_ceiling_preserves_gap() {
    assert_gap(true, 15, 660, 10_560);
}

#[test]
fn cmaf_short_vfr_interval_before_idr_preserves_each_part_and_parent_clock() {
    let base = build_h264_and_opus_test_frames();
    let mut mux = CmafSegmenter::new(CmafSegmenterConfig {
        expect_audio: false,
        ..Default::default()
    })
    .unwrap();
    let mut events = mux.push_frame(&base[0]).unwrap();
    // A 15 fps stream with identical pictures and GOPs. Only the intervals
    // before frames 60 and 120 shorten by 512 ticks on a 15360 Hz clock.
    let timestamp = |n: u64| n * 1024 - (n / 60) * 512;
    for n in 0..150 {
        let mut frame = base[if n % 15 == 0 { 2 } else { 5 }].clone();
        let MediaFrame::Video { frame_info, .. } = &mut frame else {
            unreachable!()
        };
        frame_info.timestamp =
            MediaFrameTimestamp::with_timestamp_nano(timestamp(n) * 1_000_000_000 / 15_360);
        events.extend(mux.push_frame(&frame).unwrap());
    }
    events.extend(mux.finish().unwrap());
    let mut from_parts = Vec::new();
    let mut from_parents = Vec::new();
    for event in events {
        match event {
            CmafEvent::Part(part) => {
                assert!(!part.discontinuity);
                if part.part_index == 0 {
                    assert!(part.independent);
                }
                from_parts.extend(samples(&part.bytes, 1));
            }
            CmafEvent::Segment(segment) => {
                assert!(!segment.discontinuity);
                assert!(segment.independent);
                from_parents.extend(samples(&segment.bytes, 1));
            }
            CmafEvent::Init(_) => {}
        }
    }
    let ticks = |n| timestamp(n) * 90_000 / 15_360;
    let expected = (0..150)
        .map(|n| (ticks(n), ticks(n + 1) - ticks(n)))
        .collect::<Vec<_>>();
    assert_eq!(from_parts, expected);
    assert_eq!(from_parents, expected);
}

#[test]
fn cmaf_missing_600ms_at_25fps_preserves_gap() {
    assert_gap(true, 250, 40, 10_600);
}

#[test]
fn cmaf_opus_pause_preserves_packet_duration_and_gap() {
    assert_gap(false, 100, 20, 2_680);
}

#[test]
fn cmaf_small_vfr_overrun_does_not_extend_last_sample() {
    // 60 ms from the previous DTS is less than twice the established cadence,
    // but would still take this segment over its ten-second ceiling.
    assert_gap(true, 250, 40, 10_020);
}

fn at(frame: &MediaFrame, ms: u64) -> MediaFrame {
    let mut frame = frame.clone();
    let ns = ms * 1_000_000;
    match &mut frame {
        MediaFrame::Video { frame_info, .. } => {
            frame_info.timestamp = MediaFrameTimestamp::with_timestamp_nano(ns);
        }
        MediaFrame::Audio { frame_info, .. } => frame_info.timestamp_nano = ns,
        _ => unreachable!(),
    }
    frame
}

fn completed(events: Vec<CmafEvent>) -> Vec<CmafSegment> {
    events
        .into_iter()
        .filter_map(|event| match event {
            CmafEvent::Segment(segment) => {
                assert!(segment.duration_ns > 0);
                assert!(segment.parts.iter().all(|part| part.duration_ns > 0));
                assert_eq!(
                    segment.duration_ns,
                    segment
                        .parts
                        .iter()
                        .map(|part| part.duration_ns)
                        .sum::<u64>()
                );
                Some(segment)
            }
            _ => None,
        })
        .collect()
}

#[test]
fn cmaf_startup_gap_waits_for_both_tracks_and_keeps_packet_times() {
    let mut mux = CmafSegmenter::new(Default::default()).unwrap();
    let base = build_h264_and_opus_test_frames();
    for frame in [&base[1], &at(&base[3], 0), &at(&base[3], 60)] {
        assert!(mux.push_frame(frame).unwrap().is_empty());
        assert!(!mux.init_emitted());
    }
    let mut events = mux.push_frame(&base[0]).unwrap();
    assert!(
        matches!(events.first(), Some(CmafEvent::Init(init)) if init.has_audio && init.has_video)
    );
    events.extend(mux.push_frame(&at(&base[2], 60)).unwrap());
    events.extend(mux.finish().unwrap());
    let segments = completed(events);
    let audio = segments
        .iter()
        .flat_map(|s| samples(&s.bytes, 2))
        .collect::<Vec<_>>();
    assert_eq!(audio, [(0, 960), (60 * 48, 960)]);
    assert_eq!(
        segments.iter().flat_map(|s| samples(&s.bytes, 1)).count(),
        1
    );
}

#[test]
fn cmaf_audio_first_after_a_flushed_part_marks_the_shared_pause() {
    let mut mux = CmafSegmenter::new(Default::default()).unwrap();
    let base = build_h264_and_opus_test_frames();
    let mut events = Vec::new();
    for frame in &base[..3] {
        events.extend(mux.push_frame(frame).unwrap());
    }
    for ms in (0..280).step_by(20) {
        if ms > 0 && ms % 40 == 0 {
            events.extend(mux.push_frame(&at(&base[5], ms)).unwrap());
        }
        events.extend(mux.push_frame(&at(&base[3], ms)).unwrap());
    }
    for (idx, ms) in [(5, 280), (3, 3300), (2, 3300), (3, 3320), (5, 3340)] {
        events.extend(mux.push_frame(&at(&base[idx], ms)).unwrap());
    }
    events.extend(mux.finish().unwrap());
    let segments = completed(events);
    assert_eq!(segments.len(), 2);
    assert_eq!(segments[0].duration_ns, 320_000_000);
    assert!(segments[1].discontinuity);
    assert_eq!(segments[1].start_ns, 3_300_000_000);
    assert_eq!(samples(&segments[1].bytes, 1)[0].0, 3300 * 90);
    assert_eq!(samples(&segments[1].bytes, 2)[0].0, 3300 * 48);
}

#[test]
fn cmaf_local_audio_gap_waits_for_video_lookahead_before_early_idr() {
    let mut mux = CmafSegmenter::new(Default::default()).unwrap();
    let base = build_h264_and_opus_test_frames();
    let mut events = Vec::new();
    for frame in &base[..3] {
        events.extend(mux.push_frame(frame).unwrap());
    }
    for (idx, ms) in [
        (5, 1000),
        (3, 1000),
        (3, 1040),
        (3, 1060),
        (2, 1200),
        (3, 1200),
    ] {
        events.extend(mux.push_frame(&at(&base[idx], ms)).unwrap());
    }
    events.extend(mux.finish().unwrap());
    let segments = completed(events);
    assert_eq!(segments.len(), 2);
    assert!(segments.iter().all(|s| !s.discontinuity));
    assert_eq!(segments[0].duration_ns, 1_200_000_000);
    assert_eq!(segments[1].start_ns, 1_200_000_000);
    assert_eq!(
        samples(&segments[0].bytes, 1),
        [(0, 90_000), (90_000, 18_000)]
    );
    assert_eq!(samples(&segments[1].bytes, 1), [(108_000, 18_000)]);
    assert_eq!(
        samples(&segments[0].bytes, 2),
        [(1000 * 48, 960), (1040 * 48, 960), (1060 * 48, 960)]
    );
    assert_eq!(samples(&segments[1].bytes, 2), [(1200 * 48, 960)]);
}

#[test]
fn startup_holes_do_not_freeze_tracks_or_inflate_part_duration() {
    let base = build_h264_and_opus_test_frames();
    for resume in [5_000, 11_000] {
        let mut mux = CmafSegmenter::new(Default::default()).unwrap();
        for f in [&base[1], &at(&base[3], 0), &at(&base[3], resume)] {
            assert!(mux.push_frame(f).unwrap().is_empty());
        }
        let mut events = mux.push_frame(&base[0]).unwrap();
        assert!(matches!(&events[0], CmafEvent::Init(i) if i.has_video && i.has_audio));
        for (index, offset) in [(2, 0), (5, 40), (5, 280)] {
            events.extend(mux.push_frame(&at(&base[index], resume + offset)).unwrap());
        }
        events.extend(mux.finish().unwrap());
        let segments = completed(events);
        assert_eq!(segments[0].duration_ns, 20_000_000);
        assert_eq!(segments[1].start_ns, resume * 1_000_000);
        assert!(segments[1].discontinuity);
        assert!(
            segments
                .iter()
                .flat_map(|s| &s.parts)
                .all(|p| p.duration_ns < 500_000_000)
        );
        assert_eq!(samples(&segments[1].bytes, 2)[0], (resume * 48, 960));
    }
}

#[test]
fn late_first_video_preserves_frame_spacing_and_signed_cts_after_audio_flush() {
    let base = build_h264_and_opus_test_frames();
    for (first_ms, anchor) in [(900, 19_800), (999, 19_800), (1000, 0), (1240, 21_600)] {
        let mut mux = Fmp4StreamMuxEngine::new(Default::default()).unwrap();
        let mut raw = vec![];
        for frame in &base[..2] {
            mux.push_frame(frame).unwrap();
        }
        for ms in (1000..=1200).step_by(20) {
            if let Some(chunk) = mux.push_frame(&at(&base[3], ms)).unwrap() {
                raw.extend_from_slice(&chunk);
            }
        }
        assert_eq!(samples(&raw, 2).last(), Some(&(9_600, 960)));
        for i in 0..11 {
            let ms = first_ms + i * 40;
            let mut frame = at(&base[if i == 0 { 2 } else { 5 }], ms);
            let MediaFrame::Video { frame_info, .. } = &mut frame else {
                unreachable!()
            };
            frame_info
                .timestamp
                .set_pts_ms(if i % 2 == 0 { ms + 10 } else { ms - 10 });
            if let Some(chunk) = mux.push_frame(&frame).unwrap() {
                raw.extend_from_slice(&chunk);
            }
        }
        if let Some(chunk) = mux.flush().unwrap() {
            raw.extend_from_slice(&chunk);
        }
        assert_eq!(
            samples(&raw, 1),
            (0..11)
                .map(|i| (anchor + i * 3600, 3600))
                .collect::<Vec<_>>()
        );
        let mut offsets = vec![];
        for (kind, bytes) in extract_top_level_boxes(&raw) {
            if kind == FourCC::MOOF {
                for traf in MovieFragmentBox::decode_exact(bytes).unwrap().trafs {
                    if traf.tfhd.track_id == 1 {
                        offsets.extend(
                            traf.truns
                                .into_iter()
                                .flat_map(|run| run.samples)
                                .map(|sample| sample.composition_time_offset.unwrap_or_default()),
                        );
                    }
                }
            }
        }
        assert_eq!(
            offsets,
            [900, -900].into_iter().cycle().take(11).collect::<Vec<_>>()
        );
    }
}

#[test]
fn rejected_late_video_does_not_commit_its_clock() {
    let base = build_h264_and_opus_test_frames();
    let mut mux = Fmp4StreamMuxEngine::new(Default::default()).unwrap();
    for frame in &base[..2] {
        mux.push_frame(frame).unwrap();
    }
    for ms in (1000..=1200).step_by(20) {
        mux.push_frame(&at(&base[3], ms)).unwrap();
    }
    let mut invalid = at(&base[2], 900);
    let MediaFrame::Video { frame_info, .. } = &mut invalid else {
        unreachable!()
    };
    frame_info.timestamp.set_pts(u64::MAX);
    assert!(matches!(
        mux.push_frame(&invalid),
        Err(mp4_adapter::errors::Mp4AdapterError::InvalidFragment(_))
    ));
    let mut video = vec![];
    for (idx, ms) in [(2, 990), (5, 1030)] {
        if let Some(chunk) = mux.push_frame(&at(&base[idx], ms)).unwrap() {
            video.extend(samples(&chunk, 1));
        }
    }
    if let Some(chunk) = mux.flush().unwrap() {
        video.extend(samples(&chunk, 1));
    }
    assert_eq!(video, [(19_800, 3600), (23_400, 3600)]);
}

#[test]
fn late_first_video_keeps_one_clock_across_cmaf_segments() {
    let base = build_h264_and_opus_test_frames();
    let mut mux = CmafSegmenter::new(CmafSegmenterConfig {
        max_segment_duration_ns: 300_000_000,
        target_segment_duration_ns: 300_000_000,
        min_segment_duration_ns: 200_000_000,
        part_target_duration_ns: 100_000_000,
        ..Default::default()
    })
    .unwrap();
    let mut events = vec![];
    for frame in &base[..2] {
        events.extend(mux.push_frame(frame).unwrap());
    }
    for ms in (1000..=1340).step_by(20) {
        events.extend(mux.push_frame(&at(&base[3], ms)).unwrap());
    }
    for i in 0..13 {
        events.extend(
            mux.push_frame(&at(&base[if i == 0 { 2 } else { 5 }], 900 + i * 40))
                .unwrap(),
        );
    }
    events.extend(mux.finish().unwrap());
    let segments = completed(events);
    let video: Vec<_> = segments.iter().flat_map(|s| samples(&s.bytes, 1)).collect();
    assert_eq!(
        video,
        (0..13)
            .map(|i| (27_000 + i * 3600, 3600))
            .collect::<Vec<_>>()
    );
}

#[test]
fn late_tracks_cannot_reopen_published_intervals() {
    let base = build_h264_and_opus_test_frames();
    let delayed_video = [(2, 0), (5, 40)]
        .into_iter()
        .chain((0..=300).step_by(20).map(|ms| (3, ms)))
        .chain([(5, 80), (5, 160)])
        .collect::<Vec<_>>();
    for (case_idx, frames) in [
        delayed_video,
        vec![(2, 1000), (5, 1040), (2, 1300), (3, 500)],
        vec![(2, 1000), (5, 1040), (2, 1300), (3, 1020)],
    ]
    .into_iter()
    .enumerate()
    {
        let mut mux = CmafSegmenter::new(Default::default()).unwrap();
        let mut events = vec![];
        for frame in &base[..2] {
            events.extend(mux.push_frame(frame).unwrap());
        }
        for (idx, ms) in &frames {
            events.extend(mux.push_frame(&at(&base[*idx], *ms)).unwrap());
        }
        events.extend(mux.finish().unwrap());
        let mut end = 0;
        let mut count = 0;
        let mut track_cursors = [0u64; 2];
        let mut video_samples = Vec::new();
        for part in events.iter().filter_map(|e| match e {
            CmafEvent::Part(p) => Some(p),
            _ => None,
        }) {
            assert!(part.start_ns >= end && part.duration_ns > 0);
            for (slot, track) in [(0usize, 1u32), (1usize, 2u32)] {
                for (dts, dur) in samples(&part.bytes, track) {
                    assert!(dur > 0);
                    assert!(
                        dts >= track_cursors[slot],
                        "track {track} tfdt regressed: {dts} < {}",
                        track_cursors[slot]
                    );
                    track_cursors[slot] = dts + dur;
                    if track == 1 {
                        video_samples.push((dts, dur));
                    }
                    count += 1;
                }
            }
            for (kind, raw) in extract_top_level_boxes(&part.bytes) {
                if kind == FourCC::MOOF {
                    let moof = MovieFragmentBox::decode_exact(raw).unwrap();
                    for traf in &moof.trafs {
                        for trun in &traf.truns {
                            assert!(
                                trun.samples
                                    .iter()
                                    .all(|s| s.composition_time_offset.unwrap_or_default() == 0)
                            );
                        }
                    }
                }
            }
            end = part.start_ns + part.duration_ns;
        }
        if case_idx == 0 {
            assert_eq!(
                video_samples,
                vec![(0, 3600), (3600, 3600), (7200, 3600), (14400, 3600)],
                "delayed video frames must preserve continuous tfdt=7200 (80ms) and >=3600-tick durations"
            );
        }
        assert_eq!(count, frames.len());
        completed(events);
    }
}

#[test]
fn startup_gap_run_hitting_byte_or_duration_limit_does_not_inject_false_discontinuity() {
    let base = build_h264_and_opus_test_frames();

    // 1. Run 1 at 0ms, >10s startup gap, then continuous Run 2 at 11_000ms crossing max_segment_bytes
    //    while still waiting for VideoConfig (!mux.ready()).
    let mut by_bytes = CmafSegmenter::new(CmafSegmenterConfig {
        expect_video: true,
        expect_audio: true,
        max_segment_duration_ns: 10_000_000_000,
        max_segment_bytes: 16,
        max_pending_frames: 512,
        ..Default::default()
    })
    .unwrap();
    by_bytes.push_frame(&base[1]).unwrap();
    let mut events = Vec::new();
    for ms in [0, 11_000, 11_020, 11_040, 11_060, 11_080] {
        events.extend(by_bytes.push_frame(&at(&base[3], ms)).unwrap());
    }
    events.extend(by_bytes.finish().unwrap());
    let segs_bytes = completed(events);
    assert!(segs_bytes.len() >= 3);
    assert!(!segs_bytes[0].discontinuity);
    assert!(
        segs_bytes[1].discontinuity,
        "true startup gap between Run 1 (0ms) and Run 2 (11s) must mark discontinuity"
    );
    assert_eq!(segs_bytes[1].start_ns, 11_000_000_000);
    for seg in &segs_bytes[2..] {
        assert!(
            !seg.discontinuity,
            "byte-limit split inside continuous Run 2 must not emit a false discontinuity: {seg:?}"
        );
    }

    // 2. Run 1 at 0ms, >10s startup gap, then continuous Run 2 at 11_000ms..=21_040ms crossing
    //    max_segment_duration_ns (10s) while still waiting for VideoConfig (!mux.ready()).
    let mut by_dur = CmafSegmenter::new(CmafSegmenterConfig {
        expect_video: true,
        expect_audio: true,
        max_segment_duration_ns: 10_000_000_000,
        max_pending_frames: 1_024,
        ..Default::default()
    })
    .unwrap();
    by_dur.push_frame(&base[1]).unwrap();
    let mut dur_events = Vec::new();
    dur_events.extend(by_dur.push_frame(&at(&base[3], 0)).unwrap());
    for ms in (11_000..=21_040).step_by(20) {
        dur_events.extend(by_dur.push_frame(&at(&base[3], ms)).unwrap());
    }
    dur_events.extend(by_dur.finish().unwrap());
    let segs_dur = completed(dur_events);
    assert_eq!(segs_dur.len(), 3);
    assert!(!segs_dur[0].discontinuity);
    assert!(segs_dur[1].discontinuity);
    assert_eq!(segs_dur[1].start_ns, 11_000_000_000);
    assert_eq!(segs_dur[1].duration_ns, 10_000_000_000);
    assert!(
        !segs_dur[2].discontinuity,
        "duration-ceiling split inside continuous Run 2 must not emit a false discontinuity"
    );
    assert_eq!(segs_dur[2].start_ns, 21_000_000_000);
}

#[test]
fn audio_rollback_and_duplicates_preserve_packet_lengths_without_false_gaps() {
    let base = build_h264_and_opus_test_frames();
    for second in [500, 1000] {
        let mut mux = CmafSegmenter::new(CmafSegmenterConfig {
            expect_video: false,
            ..Default::default()
        })
        .unwrap();
        mux.push_frame(&base[1]).unwrap();
        let mut events = vec![];
        for ms in [1000, second, 1040] {
            events.extend(mux.push_frame(&at(&base[3], ms)).unwrap());
        }
        events.extend(mux.finish().unwrap());
        let out = completed(events);
        assert_eq!(out.len(), 1);
        assert_eq!(
            samples(&out[0].bytes, 1),
            [(0, 960), (960, 960), (1920, 960)]
        );
        for (kind, raw) in extract_top_level_boxes(&out[0].bytes) {
            if kind == FourCC::MOOF {
                let moof = MovieFragmentBox::decode_exact(raw).unwrap();
                assert!(
                    moof.trafs[0].truns[0]
                        .samples
                        .iter()
                        .all(|s| s.composition_time_offset.unwrap_or_default() == 0)
                );
            }
        }
    }
}

#[test]
fn frame_flush_uses_real_next_dts_for_quantized_video() {
    let base = build_h264_and_opus_test_frames();
    let mut mux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
        expect_audio: false,
        ..Default::default()
    })
    .unwrap();
    mux.push_frame(&base[0]).unwrap();
    let timestamps = [0, 33, 67, 100, 133, 167, 200];
    let mut encoded = vec![];
    for ms in timestamps {
        if let Some(chunk) = mux
            .push_frame(&at(&base[if ms == 0 { 2 } else { 5 }], ms))
            .unwrap()
        {
            encoded.extend(samples(&chunk, 1));
        }
    }
    if let Some(chunk) = mux.flush().unwrap() {
        encoded.extend(samples(&chunk, 1));
    }
    assert_eq!(encoded.len(), timestamps.len());
    for (pair, ms) in encoded.windows(2).zip(timestamps) {
        assert_eq!(pair[0].0, ms * 90);
        assert_eq!(pair[0].0 + pair[0].1, pair[1].0);
    }
}

#[test]
fn late_joining_audio_preserves_post_join_silence_in_tfdt_and_gap_before() {
    let base = build_h264_and_opus_test_frames();

    // Case 1: Video flushed 1000..1240ms with active buffered video frontier at 1240ms in CmafSegmenter
    let mut cmaf = CmafSegmenter::new(CmafSegmenterConfig {
        part_target_duration_ns: 240_000_000,
        ..Default::default()
    })
    .unwrap();
    let mut events = Vec::new();
    for frame in &base[..2] {
        events.extend(cmaf.push_frame(frame).unwrap());
    }
    for ms in (1000..=1240).step_by(40) {
        let idx = if ms == 1000 { 2 } else { 5 };
        events.extend(cmaf.push_frame(&at(&base[idx], ms)).unwrap());
    }
    assert!(
        events.iter().any(|e| matches!(e, CmafEvent::Part(_))),
        "video 1000..1240ms must flush initial part establishing base_ns=1000ms"
    );

    // Late-joining audio arrives on its own 500ms clock with a 200ms silence after [520ms..540ms) -> 740ms
    for ms in [500, 520, 740] {
        events.extend(cmaf.push_frame(&at(&base[3], ms)).unwrap());
    }
    events.extend(cmaf.finish().unwrap());
    let segs = completed(events);
    let audio_cmaf: Vec<_> = segs.iter().flat_map(|s| samples(&s.bytes, 2)).collect();
    // 1240ms - 1000ms = 240ms (11_520 ticks), 260ms (12_480 ticks), then 200ms silence -> 480ms (23_040 ticks)
    assert_eq!(
        audio_cmaf,
        vec![(11_520, 960), (12_480, 960), (23_040, 960)]
    );

    // Verify the 200ms silence split audio into two separate moof/traf runs (`gap_before = true`)
    let mut audio_tfdt_starts = Vec::new();
    for seg in &segs {
        for (kind, raw) in extract_top_level_boxes(&seg.bytes) {
            if kind == FourCC::MOOF {
                let moof = MovieFragmentBox::decode_exact(raw).unwrap();
                for traf in moof.trafs {
                    if traf.tfhd.track_id == 2 {
                        audio_tfdt_starts.push(traf.tfdt.unwrap().base_media_decode_time);
                    }
                }
            }
        }
    }
    assert_eq!(audio_tfdt_starts, vec![11_520, 23_040]);

    // Case 2: Video flushed 1000..1240ms with `video.samples` drained (`next_dts_ticks = 21_600`) in Fmp4StreamMuxEngine
    let mut live = Fmp4StreamMuxEngine::new(Default::default()).unwrap();
    let mut wire = Vec::new();
    for frame in &base[..2] {
        live.push_frame(frame).unwrap();
    }
    for ms in (1000..1240).step_by(40) {
        let idx = if ms == 1000 { 2 } else { 5 };
        if let Some(chunk) = live.push_frame(&at(&base[idx], ms)).unwrap() {
            wire.extend_from_slice(&chunk);
        }
    }
    if let Some(chunk) = live.flush().unwrap() {
        wire.extend_from_slice(&chunk);
    }
    assert_eq!(live.pending_samples(), 0);
    for ms in [500, 520, 740] {
        if let Some(chunk) = live.push_frame(&at(&base[3], ms)).unwrap() {
            wire.extend_from_slice(&chunk);
        }
    }
    if let Some(chunk) = live.flush().unwrap() {
        wire.extend_from_slice(&chunk);
    }
    assert_eq!(
        samples(&wire, 2),
        vec![(11_520, 960), (12_480, 960), (23_040, 960)]
    );
}

#[test]
fn pre_flush_disjoint_track_epoch_rebases_without_giant_cmaf_segment() {
    let base = build_h264_and_opus_test_frames();
    let max_dur_ns = 2_000_000_000;

    // 1. Audio buffered at 100s waiting for Video IDR arriving on an unsynchronized 0ms clock
    let mut mux = CmafSegmenter::new(CmafSegmenterConfig {
        min_segment_duration_ns: 500_000_000,
        target_segment_duration_ns: 1_000_000_000,
        part_target_duration_ns: 200_000_000,
        max_segment_duration_ns: max_dur_ns,
        ..Default::default()
    })
    .unwrap();
    let mut events = Vec::new();
    for frame in &base[..2] {
        events.extend(mux.push_frame(frame).unwrap());
    }
    for ms in (100_000..100_200).step_by(20) {
        events.extend(mux.push_frame(&at(&base[3], ms)).unwrap());
    }
    assert!(
        !events.iter().any(|e| matches!(e, CmafEvent::Part(_))),
        "pre-IDR audio must still be buffered with base_ns == None"
    );

    for step in 0..120u64 {
        let a_ms = 100_200 + step * 20;
        if step % 2 == 0 {
            let v_ms = 200 + (step / 2) * 40;
            let idx = if step == 0 || v_ms == 1_200 { 2 } else { 5 };
            events.extend(
                mux.push_frame(&at(&base[idx], if step == 0 { 0 } else { v_ms }))
                    .unwrap(),
            );
        }
        events.extend(mux.push_frame(&at(&base[3], a_ms)).unwrap());
    }
    events.extend(mux.finish().unwrap());
    let segments = completed(events);
    assert!(segments.len() >= 2);
    for seg in &segments {
        assert!(
            seg.duration_ns <= max_dur_ns,
            "disjoint pre-flush epoch must rebase instead of producing giant segment: {:?}",
            seg.duration_ns
        );
    }
    assert_eq!(samples(&segments[0].bytes, 1)[0].0, 0);
    assert_eq!(samples(&segments[0].bytes, 2)[0].0, 0);

    // 2. Small pre-flush A/V skew (<= 500ms, e.g. GOP-cache IDR at 0ms and audio starting at 100ms) stays unshifted
    let mut shared_clock = CmafSegmenter::new(Default::default()).unwrap();
    let mut shared_events = Vec::new();
    for frame in &base[..2] {
        shared_events.extend(shared_clock.push_frame(frame).unwrap());
    }
    shared_events.extend(shared_clock.push_frame(&at(&base[3], 100)).unwrap());
    shared_events.extend(shared_clock.push_frame(&at(&base[2], 0)).unwrap());
    shared_events.extend(shared_clock.finish().unwrap());
    let shared_segs = completed(shared_events);
    assert_eq!(samples(&shared_segs[0].bytes, 1)[0].0, 0);
    assert_eq!(samples(&shared_segs[0].bytes, 2)[0].0, 100 * 48);
}

#[test]
fn catching_up_low_dts_video_hitting_byte_limit_flushes_buffered_audio_when_video_empty() {
    let base = build_h264_and_opus_test_frames();
    let max_bytes = 1_100usize;
    let mut mux = CmafSegmenter::new(CmafSegmenterConfig {
        part_target_duration_ns: 100_000_000,
        max_segment_bytes: max_bytes,
        ..Default::default()
    })
    .unwrap();

    for frame in &base[..2] {
        mux.push_frame(frame).unwrap();
    }
    // Establish base_ns = 0 with initial video IDR at 0ms, then advance audio parts up to 220ms
    // so `mux.video.samples` is empty and `floor` is >= 200ms (~420 bytes in open segment).
    mux.push_frame(&at(&base[2], 0)).unwrap();
    for ms in (0..=220).step_by(20) {
        mux.push_frame(&at(&base[3], ms)).unwrap();
    }

    let mk_big_audio = |ms: u64| {
        let mut payload = vec![0xF8, 0xFF, 0xFE];
        payload.resize(150, 0x55);
        MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::OPUS,
                FrameType::KeyFrame,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                ms * 1_000_000,
            ),
            payload: Bytes::from(payload),
        }
    };

    // Buffer 3 large audio frames at 240, 260, 280ms (450 payload bytes buffered, span 40ms < 100ms part target)
    for ms in [240, 260, 280] {
        let evs = mux.push_frame(&mk_big_audio(ms)).unwrap();
        assert!(
            !evs.iter().any(|e| matches!(e, CmafEvent::Segment(_))),
            "450 buffered audio bytes should still fit under max_segment_bytes=1100 before catching-up video arrives"
        );
    }

    let mut big_p = at(&base[5], 40);
    if let MediaFrame::Video {
        payload: VideoFrameUnit::H264 { nal_units },
        ..
    } = &mut big_p
    {
        let mut padded = nal_units[0].encode_to_bytes().unwrap().to_vec();
        padded.resize(400, 0x00);
        nal_units[0] = NalUnit::decode_exact(Bytes::from(padded)).unwrap();
    }

    // Catching-up video frame at 40ms (< floor) crosses `max_segment_bytes` (1100) while `video.samples.is_empty()`!
    // Must drain the buffered 240..280ms audio immediately rather than filtering it out with `audio_before = Some(40ms)`.
    let cut_events = mux.push_frame(&big_p).unwrap();
    let flushed_segs: Vec<_> = cut_events
        .into_iter()
        .filter_map(|e| match e {
            CmafEvent::Segment(s) => Some(s),
            _ => None,
        })
        .collect();
    assert_eq!(
        flushed_segs.len(),
        1,
        "hitting max_segment_bytes must immediately close and emit the segment"
    );
    let flushed_audio = samples(&flushed_segs[0].bytes, 2);
    assert!(
        flushed_audio.iter().any(|&(dts, _)| dts == 280 * 48),
        "buffered audio at 240..280ms must drain on the byte-limit flush: {flushed_audio:?}"
    );
}
