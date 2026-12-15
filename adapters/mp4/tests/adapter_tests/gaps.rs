use super::*;
use mp4_adapter::cmaf::CmafSegment;

fn samples(raw: &[u8]) -> Vec<(u64, u64)> {
    let mut samples = vec![];
    for (kind, bytes) in extract_top_level_boxes(raw) {
        if kind != FourCC::MOOF {
            continue;
        }
        for traf in MovieFragmentBox::decode_exact(bytes).unwrap().trafs {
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
        let encoded = samples(&segment.bytes);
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
