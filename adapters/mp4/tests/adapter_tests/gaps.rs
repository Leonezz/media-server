use super::*;
use mp4_adapter::cmaf::CmafSegment;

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
