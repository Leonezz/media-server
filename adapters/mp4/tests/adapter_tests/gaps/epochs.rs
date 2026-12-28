use super::*;

#[test]
fn later_track_clock_can_lead_the_buffered_peer_in_either_direction() {
    for audio_first in [true, false] {
        let base = build_h264_and_opus_test_frames();
        let mut mux = CmafSegmenter::new(CmafSegmenterConfig {
            max_segment_duration_ns: 2_000_000_000,
            ..Default::default()
        })
        .unwrap();
        let mut events = Vec::new();
        for x in &base[..2] {
            events.extend(mux.push_frame(x).unwrap());
        }
        let sequence = if audio_first {
            [
                (3, 0),
                (2, 100_000),
                (3, 20),
                (3, 40),
                (5, 100_040),
                (3, 60),
            ]
        } else {
            [
                (2, 0),
                (3, 100_000),
                (3, 100_020),
                (5, 40),
                (3, 100_040),
                (3, 100_060),
            ]
        };
        for (idx, ms) in sequence {
            let mut frame = at(&base[idx], ms);
            if audio_first && let MediaFrame::Video { frame_info, .. } = &mut frame {
                frame_info.timestamp.set_pts_ms(ms - 10);
            }
            events.extend(mux.push_frame(&frame).unwrap());
        }
        events.extend(mux.finish().unwrap());
        let segments = completed(events);
        assert_eq!(segments.len(), 1, "audio_first={audio_first}");
        let seg = &segments[0];
        assert!(!seg.discontinuity);
        assert_eq!(seg.duration_ns, 80_000_000);
        // The first picture's -10 ms CTS needs a decode lead so that
        // presentation starts at zero. The audio edit preserves its phase.
        let lead = if audio_first { 900 } else { 0 };
        assert_eq!(samples(&seg.bytes, 1), [(lead, 3600), (lead + 3600, 3600)]);
        let video = seg.parts[0].tracks.video.unwrap();
        let audio = seg.parts[0].tracks.audio.unwrap();
        assert_eq!((video.start, video.end), (0, 7200));
        let delay = if audio_first { 480 } else { 0 };
        assert_eq!((audio.start, audio.end), (delay, delay + 3840));
        assert_eq!(
            samples(&seg.bytes, 2),
            [(0, 960), (960, 960), (1920, 960), (2880, 960)]
        );
        if audio_first {
            let offsets: Vec<_> = extract_top_level_boxes(&seg.bytes)
                .into_iter()
                .filter(|(kind, _)| *kind == FourCC::MOOF)
                .flat_map(|(_, bytes)| MovieFragmentBox::decode_exact(bytes).unwrap().trafs)
                .filter(|traf| traf.tfhd.track_id == 1)
                .flat_map(|traf| traf.truns)
                .flat_map(|trun| trun.samples)
                .map(|sample| sample.composition_time_offset)
                .collect();
            assert_eq!(offsets, [Some(-900), Some(-900)]);
        }
    }
}

#[test]
fn buffered_audio_spanning_a_late_idr_is_already_on_the_same_clock() {
    let base = build_h264_and_opus_test_frames();
    let mut mux = CmafSegmenter::new(Default::default()).unwrap();
    let mut events = Vec::new();
    for x in &base[..2] {
        events.extend(mux.push_frame(x).unwrap());
    }
    for ms in (0..=800).step_by(20) {
        events.extend(mux.push_frame(&at(&base[3], ms)).unwrap());
    }
    events.extend(mux.push_frame(&at(&base[2], 800)).unwrap());
    events.extend(mux.finish().unwrap());
    let segments = completed(events);
    assert_eq!(samples(&segments[0].bytes, 1)[0].0, 800 * 90);
}

fn padded_idr(frame: &MediaFrame, ms: u64, bytes: usize) -> MediaFrame {
    let mut frame = at(frame, ms);
    let MediaFrame::Video {
        payload: VideoFrameUnit::H264 { nal_units },
        ..
    } = &mut frame
    else {
        unreachable!()
    };
    let mut payload = nal_units[0].encode_to_bytes().unwrap().to_vec();
    payload.resize(bytes, 0);
    nal_units[0] = NalUnit::decode_exact(Bytes::from(payload)).unwrap();
    frame
}

#[test]
fn byte_cut_cannot_carry_excess_audio_into_the_first_idr() {
    let base = build_h264_and_opus_test_frames();
    for video_ms in [0, 20] {
        let mut mux = CmafSegmenter::new(CmafSegmenterConfig {
            max_segment_bytes: 1000,
            ..Default::default()
        })
        .unwrap();
        let mut events = Vec::new();
        for x in &base[..2] {
            events.extend(mux.push_frame(x).unwrap());
        }
        for ms in [0, 20, 40] {
            let mut audio = at(&base[3], ms);
            let MediaFrame::Audio { payload, .. } = &mut audio else {
                unreachable!()
            };
            let mut packet = vec![0xf8, 0xff, 0xfe];
            packet.resize(250, 0x55);
            *payload = packet.into();
            events.extend(mux.push_frame(&audio).unwrap());
        }
        let cut = mux
            .push_frame(&padded_idr(&base[2], video_ms, 500))
            .unwrap();
        assert!(cut.iter().any(|e| matches!(e, CmafEvent::Segment(_))));
        events.extend(cut);
        events.extend(mux.finish().unwrap());
        let segments = completed(events);
        let sizes = segments
            .iter()
            .map(|s| {
                extract_top_level_boxes(&s.bytes)
                    .into_iter()
                    .filter(|(kind, _)| *kind == FourCC::MDAT)
                    .map(|(_, b)| b.len())
                    .sum::<usize>()
            })
            .collect::<Vec<_>>();
        assert!(sizes.iter().all(|&n| n <= 1000), "{sizes:?}");
        assert_eq!(sizes.iter().sum::<usize>(), 1254);
        assert_eq!(
            segments.iter().flat_map(|s| samples(&s.bytes, 2)).count(),
            3
        );
        assert_eq!(
            segments.iter().flat_map(|s| samples(&s.bytes, 1)).count(),
            1
        );
    }
}

#[test]
fn sample_larger_than_a_whole_segment_fails_before_committing_its_clock() {
    let base = build_h264_and_opus_test_frames();
    let mut mux = CmafSegmenter::new(CmafSegmenterConfig {
        max_segment_bytes: 1000,
        ..Default::default()
    })
    .unwrap();
    let mut events = Vec::new();
    for x in &base[..2] {
        events.extend(mux.push_frame(x).unwrap());
    }
    events.extend(mux.push_frame(&at(&base[3], 0)).unwrap());
    assert!(
        mux.push_frame(&padded_idr(&base[2], 100_000, 1000))
            .is_err()
    );
    events.extend(mux.push_frame(&at(&base[2], 20)).unwrap());
    events.extend(mux.finish().unwrap());
    let segments = completed(events);
    assert_eq!(segments.len(), 1);
    assert_eq!(samples(&segments[0].bytes, 1)[0].0, 20 * 90);
}

#[test]
fn recording_keeps_the_shared_clock_even_if_one_track_arrives_a_second_late() {
    let base = build_h264_and_opus_test_frames();
    for (audio_ms, video_ms) in [(1_200, 0), (0, 1_200)] {
        for audio_first in [true, false] {
            let mut bytes = Vec::new();
            let mut mux = Fmp4Muxer::new(&mut bytes, Default::default());
            for frame in &base[..2] {
                mux.write_frame(frame).unwrap();
            }
            let mut packets = [at(&base[3], audio_ms), at(&base[2], video_ms)];
            if !audio_first {
                packets.reverse();
            }
            for packet in packets {
                mux.write_frame(&packet).unwrap();
            }
            mux.finish().unwrap();
            assert_eq!(samples(&bytes, 1)[0].0, video_ms * 90);
            assert_eq!(samples(&bytes, 2)[0].0, audio_ms * 48);
        }
    }
}

#[test]
fn recording_waits_for_configured_audio_only_until_the_first_hard_cut() {
    let base = build_h264_and_opus_test_frames();
    // A 500-byte NAL with its length prefix takes 504 bytes. Two GOPs fit
    // before each hard limit. Without a limit we can keep waiting until EOF.
    for (max_fragment_bytes, max_fragment_duration_ns, fragments) in [
        (1_008, 100_000_000, 2),
        (2_000, 40_000_000, 2),
        (2_000, 100_000_000, 1),
    ] {
        let mut mux = Fmp4Muxer::new(
            std::io::sink(),
            Fmp4MuxConfig {
                max_fragment_bytes,
                max_fragment_duration_ns,
                ..Default::default()
            },
        );
        for frame in &base[..2] {
            mux.write_frame(frame).unwrap();
        }
        for ms in [0, 20, 40] {
            mux.write_frame(&padded_idr(&base[2], ms, 500)).unwrap();
        }
        let stats = mux.finish().unwrap();
        assert_eq!((stats.video_frames, stats.audio_frames), (3, 0));
        assert_eq!(stats.fragments_written, fragments);
    }
}

#[test]
fn all_fragmented_writers_reject_a_picture_larger_than_their_payload_budget() {
    let base = build_h264_and_opus_test_frames();
    let huge = padded_idr(&base[2], 100_000, 1000);
    let mut bytes = Vec::new();
    let mut file = Fmp4Muxer::new(
        &mut bytes,
        Fmp4MuxConfig {
            max_fragment_bytes: 1000,
            ..Default::default()
        },
    );
    let mut stream = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
        max_fragment_bytes: 1000,
        ..Default::default()
    })
    .unwrap();
    for frame in &base[..2] {
        stream.push_frame(frame).unwrap();
        file.write_frame(frame).unwrap();
    }
    assert!(stream.push_frame(&huge).is_err());
    assert!(file.write_frame(&huge).is_err());
    assert_eq!(stream.pending_samples(), 0);
    stream.push_frame(&base[2]).unwrap();
    file.write_frame(&base[2]).unwrap();
    assert_eq!(file.finish().unwrap().video_frames, 1);
    assert_eq!(samples(&bytes, 1)[0].0, 0);
}

#[test]
fn live_fragment_limit_applies_while_the_audio_configuration_is_pending() {
    let base = build_h264_and_opus_test_frames();
    let mut mux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
        max_fragment_bytes: 1000,
        ..Default::default()
    })
    .unwrap();
    mux.push_frame(&base[0]).unwrap();
    mux.push_frame(&padded_idr(&base[2], 0, 600)).unwrap();
    let trace = mux
        .push_frame_traced(&padded_idr(&base[2], 40, 600))
        .unwrap();
    assert_eq!(
        trace
            .chunks_before_frame
            .iter()
            .map(|c| c.video_samples)
            .sum::<usize>(),
        1
    );
    assert_eq!(mux.pending_samples(), 1);
}
