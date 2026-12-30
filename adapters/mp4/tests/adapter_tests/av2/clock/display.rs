//! AV2 §§5.4.12, 6.4.12 and AV2-ISOBMFF §§3.3.2–4. Pack CI
//! independently of the writer around the original SVT key picture.
use super::*;

// Unspecified scan, timing only, one display tick per picture at 30 Hz.
const FIXED: &[u8] = &[4, 0, 0, 0, 1, 0, 0, 0, 30, 0xd0];
const VARIABLE: &[u8] = &[4, 0, 0, 0, 1, 0, 0, 0, 30, 0x20];
// Two ticks of 1001/48000 s. The second field is uvlc(1).
const FRACTIONAL: &[u8] = &[4, 0, 0, 3, 0xe9, 0, 0, 0xbb, 0x80, 0xa4];

fn live(kind: Av2SampleEntryKind, cmaf: bool) -> Fmp4StreamMuxEngine {
    let config = Fmp4StreamMuxConfig {
        expect_audio: false,
        av2_entry: kind,
        ..Default::default()
    };
    if cmaf {
        Fmp4StreamMuxEngine::new_cmaf(config)
    } else {
        Fmp4StreamMuxEngine::new(config)
    }
    .unwrap()
}

fn segment(kind: Av2SampleEntryKind, frames: &[MediaFrame]) -> Vec<u8> {
    let mut mux = CmafSegmenter::new(CmafSegmenterConfig {
        expect_audio: false,
        av2_entry: kind,
        part_target_duration_ns: 1,
        ..Default::default()
    })
    .unwrap();
    let mut events = Vec::new();
    for frame in frames {
        events.extend(mux.push_frame(frame).unwrap());
    }
    events.extend(mux.finish().unwrap());
    segment_bytes(&events)
}

fn segment_bytes(events: &[CmafEvent]) -> Vec<u8> {
    let mut out = Vec::new();
    for event in events {
        match event {
            CmafEvent::Init(init) => out.extend_from_slice(&init.bytes),
            CmafEvent::Segment(segment) => out.extend_from_slice(&segment.bytes),
            CmafEvent::Part(_) => {}
        }
    }
    out
}

#[test]
fn sample_clocks_replace_ci_without_claiming_its_original_units_or_cadence() {
    for (payload, second, ticks) in [(FIXED, 33_333_333, 3000), (VARIABLE, 37_000_000, 3330)] {
        let key = content::interpreted(payload);
        let mut frames = [
            configuration(&key),
            video(key.clone(), 0, 0),
            video(key, second, second),
        ];
        // Explicit tail is independent of the spacing of consecutive pictures.
        duration(&mut frames[2], 17_000_000);
        for kind in [Av02, Au02] {
            for wire in [
                encoded(kind, false, &frames),
                encoded(kind, true, &frames),
                segment(kind, &frames),
            ] {
                assert_eq!(
                    sample_clocks(&wire),
                    [(0, 0, ticks), (ticks.into(), ticks.into(), 1530)]
                );
                assert_eq!(annex_b::extract(&wire), [&IVF[44..286], &IVF[44..286]]);
                let mut demux = Mp4Demuxer::open(Cursor::new(&wire), Default::default()).unwrap();
                let replay: Vec<_> = std::iter::from_fn(|| demux.next_frame().unwrap()).collect();
                for frame in &replay {
                    if let MediaFrame::Video {
                        payload: VideoFrameUnit::Av2 { unit },
                        ..
                    } = frame
                    {
                        let config = unit.config().unwrap();
                        assert!(config.content_interpretation().is_none());
                        assert!(config.content_obu().is_none());
                    }
                }
                assert_eq!(
                    sample_clocks(&encoded(kind, false, &replay)),
                    sample_clocks(&wire)
                );
            }
        }
    }
}

#[test]
fn fractional_phase_survives_repeated_keys_and_does_not_accumulate_nanosecond_error() {
    let key = content::interpreted(FRACTIONAL);
    let config = configuration(&key);
    // Both ends are truncated independently with a non-integral initial
    // phase. At the second picture this differs from rounding one interval.
    let ns = |i: u64| (1u64 << 58) + (i + 1) * 1_001_000_000_000 / 24_000;
    let tick = |i| ((ns(i) - ns(0)) * 9 + 50_000) / 100_000;
    let mut file = Cursor::new(Vec::new());
    let mut flat = Mp4Muxer::new(&mut file);
    let mut chunks = Vec::new();
    let mut frag = live(Av02, true);
    for i in 0..240 {
        flat.write_frame(&config).unwrap();
        frag.push_frame(&config).unwrap();
        if i == 120 {
            let drift = ns(0) + i * 41_708_333;
            let bad = video(key.clone(), drift, drift);
            assert!(flat.write_frame(&bad).is_err());
            assert!(frag.push_frame(&bad).is_err());
        }
        let frame = video(key.clone(), ns(i), ns(i));
        flat.write_frame(&frame).unwrap();
        chunks.extend(frag.push_frame(&frame).unwrap().unwrap_or_default());
    }
    flat.finish().unwrap();
    chunks.extend(frag.finish_eof().unwrap().unwrap());
    let expected: Vec<_> = (0..240)
        .map(|i| {
            (
                tick(i),
                i128::from(tick(i)),
                u32::try_from(tick(i + 1) - tick(i)).unwrap(),
            )
        })
        .collect();
    assert_eq!(tick(240), 900_900);
    for bytes in [file.get_ref(), &chunks] {
        assert_eq!(sample_clocks(bytes), expected);
    }
}

#[test]
fn timing_switches_conflicts_and_failed_samples_do_not_advance_the_phase() {
    let key = content::interpreted(FIXED);
    let initial = configuration(&key);
    let other = content::interpreted(VARIABLE);
    let plain = parse_gray(&IVF[44..286]);
    let first = video(key.clone(), 0, 0);
    let second = video(key.clone(), 33_333_334, 33_333_334);
    for cmaf in [false, true] {
        let mut mux = live(Au02, cmaf);
        mux.push_frame(&configuration(&other)).unwrap();
        assert!(mux.push_frame_traced(&initial).unwrap().accepted);
        assert!(mux.push_frame(&video(key.clone(), 0, 1)).is_err());
        assert!(mux.push_frame(&video(other.clone(), 0, 0)).is_err());
        assert!(!mux.init_emitted());
        mux.push_frame(&first).unwrap();
        for changed in [&other, &plain] {
            assert!(matches!(
                mux.push_frame(&configuration(changed)),
                Err(Mp4AdapterError::VideoConfigurationChanged)
            ));
        }
        assert!(mux.push_frame(&video(key.clone(), STEP, STEP)).is_err());
        assert_eq!(mux.pending_samples(), 1);
        let mut bytes = mux.poll_timeout().unwrap().unwrap().to_vec();
        assert_eq!(sample_clocks(&bytes), [(0, 0, 3000)]);
        mux.push_frame(&second).unwrap();
        bytes.extend(mux.finish_eof().unwrap().unwrap());
        assert_eq!(sample_clocks(&bytes), [(0, 0, 3000), (3000, 3000, 3000)]);
    }
    let mut flat = Mp4Muxer::new(Cursor::new(Vec::new()));
    flat.write_frame(&initial).unwrap();
    assert!(
        flat.write_sample(&initial, raw(&IVF[68..286], 0, true))
            .is_err()
    );
    flat.write_frame(&first).unwrap();
    assert!(flat.write_frame(&configuration(&other)).is_err());
    assert!(flat.write_frame(&video(key.clone(), STEP, STEP)).is_err());
    flat.write_frame(&second).unwrap();
    assert_eq!(flat.finish().unwrap().video_frames, 2);
}

#[test]
fn an_unspecified_interval_preserves_reordered_cts_while_a_fixed_one_needs_immediate_output() {
    for ci in [VARIABLE, FIXED] {
        let key = content::interpreted(ci);
        let timing = *key.config().unwrap().content_interpretation().unwrap();
        let mut input = av2_frames();
        input.remove(0);
        let mut frames = vec![configuration(&key)];
        for mut frame in input {
            let MediaFrame::Video {
                payload: VideoFrameUnit::Av2 { unit },
                ..
            } = &mut frame
            else {
                panic!()
            };
            **unit = unit.clone().with_external_content(timing).unwrap();
            frames.push(frame);
        }
        if ci == FIXED {
            let mut mux = live(Av02, true);
            mux.push_frame(&frames[0]).unwrap();
            mux.push_frame(&frames[1]).unwrap();
            let implicit = &mut frames[2];
            implicit.set_decode_timestamp_ns(33_333_333);
            implicit.set_presentation_timestamp_ns(33_333_333);
            assert!(matches!(
                mux.push_frame(implicit),
                Err(Mp4AdapterError::UnsupportedCodec(_))
            ));
        } else {
            for fragmented in [false, true] {
                let wire = encoded(Au02, fragmented, &frames);
                assert_eq!(
                    sample_clocks(&wire),
                    [(0, 0, 3600), (3600, 7200, 3600), (7200, 3600, 3600)]
                );
            }
        }
    }
}

#[test]
fn a_timer_cannot_round_a_fractional_prediction_past_the_next_truncated_dts() {
    // At picture 2, 2002 / 24000 s is exactly 7507.5 media ticks, while
    // a source that truncates to whole nanoseconds reports 7507 ticks.
    let key = content::interpreted(FRACTIONAL);
    for rounded in [false, true] {
        let mut mux = live(Av02, false);
        let trace = mux.push_frame_traced(&configuration(&key)).unwrap();
        assert!(trace.accepted && trace.video_config_requires_sample);
        let mut wire = Vec::new();
        let mut starts = Vec::new();
        for i in 0..13 {
            let dts = (i * 1_001_000_000_000 + if rounded { 12_000 } else { 0 }) / 24_000;
            wire.extend(
                mux.push_frame(&video(key.clone(), dts, dts))
                    .unwrap()
                    .unwrap_or_default(),
            );
            wire.extend(mux.poll_timeout().unwrap().unwrap());
            starts.push((dts * 9 + 50_000) / 100_000);
        }
        mux.finish_eof().unwrap();
        let clocks = sample_clocks(&wire);
        assert_eq!(clocks.len(), starts.len());
        for (i, (dts, pts, duration)) in clocks.into_iter().enumerate() {
            assert_eq!((dts, pts), (starts[i], i128::from(starts[i])));
            if let Some(&next) = starts.get(i + 1) {
                assert!((0..=1).contains(&(next - dts - u64::from(duration))));
            }
        }
    }
}

fn extra_record(ci: Av2Obu, raw: &[u8]) -> Av2TemporalUnit {
    Av2TemporalAssembler::default()
        .assemble_external_unit(
            46,
            vec![
                Av2Obu::decode_exact(&IVF[46..68]).unwrap(),
                ci,
                Av2Obu::decode_exact(raw).unwrap(),
                Av2Obu::decode_exact(&IVF[68..286]).unwrap(),
            ],
        )
        .unwrap()
}

#[test]
fn timed_projection_preserves_colour_chroma_aspect_and_registered_metadata() {
    let picture = content::interpreted(&[0x38, 0x56, 0xc3, 0x90]);
    let props = *picture.config().unwrap().content_interpretation().unwrap();
    let timed = content::interpreted(FIXED);
    let mut ci = props;
    ci.timing_info = timed
        .config()
        .unwrap()
        .content_interpretation()
        .unwrap()
        .timing_info;
    let registered = &[6, 0x20, 0x22, 3, 0x41, 9, 0x80];
    let key = extra_record(ci.to_obu(0, None).unwrap(), registered);
    let input = [configuration(&key), video(key.clone(), 0, 0)];
    assert_eq!(key.frames()[0].metadata().len(), 1);
    for kind in [Av02, Au02] {
        for wire in [
            encoded(kind, false, &input),
            encoded(kind, true, &input),
            segment(kind, &input),
        ] {
            assert_eq!(sample_clocks(&wire), [(0, 0, 3000)]);
            let mut reader = Mp4Demuxer::open(Cursor::new(&wire), Default::default()).unwrap();
            let decoded = std::iter::from_fn(|| reader.next_frame().unwrap())
                .find_map(|frame| match frame {
                    MediaFrame::Video {
                        payload: VideoFrameUnit::Av2 { unit },
                        ..
                    } => Some(*unit),
                    _ => None,
                })
                .unwrap();
            let extracted = parse_gray(&annex_b::extract(&wire).concat());
            for unit in [decoded, extracted] {
                let config = unit.config().unwrap();
                let read = config.content_interpretation().unwrap();
                assert_eq!(config.color(), picture.config().unwrap().color());
                assert_eq!(read.chroma_positions, props.chroma_positions);
                assert_eq!(read.aspect_ratio.unwrap().ratio(), Some((4, 3)));
                assert_eq!(read.timing_info, None);
                assert!(key.frames()[0].same_metadata(&unit.frames()[0]));
            }
        }
    }
}

#[test]
fn native_tick_dependents_are_rejected_before_losing_the_clock() {
    let key = content::interpreted(VARIABLE);
    let ci = key.config().unwrap().content_obu().unwrap();
    // SVT sequence with decoder_model_info_present_flag set, one time
    // unit per decoding tick and no sequence-specific buffer parameters.
    let model: &[u8] = &[
        0x1a, 4, 0x80, 0x0a, 0, 0x19, 0xbf, 0xdf, 0x56, 0, 0, 0, 2, 0x20, 0xf1, 0x77, 0x34, 0x98,
        0xc5, 0x95, 0x8b, 0xf7, 0xa6, 0xe6, 0x8a, 0xd0, 0x80,
    ];
    let sequence = Av2TemporalAssembler::default()
        .assemble_external_unit(
            46,
            vec![
                Av2Obu::decode_exact(model).unwrap(),
                ci.clone(),
                Av2Obu::decode_exact(&IVF[68..286]).unwrap(),
            ],
        )
        .unwrap();
    // The same decoder-model dependency may instead be signalled by an
    // operating point carried externally or inside the activating TU.
    let ops =
        Av2Obu::decode_exact(&[0x0a, 0x48, 9, 0, 0, 4, 0x94, 0x90, 8, 0x80, 0x40][..]).unwrap();
    let sh = Av2Obu::decode_exact(&IVF[46..68]).unwrap();
    let frame = Av2Obu::decode_exact(&IVF[68..286]).unwrap();
    let mut assembler = Av2TemporalAssembler::default();
    assembler
        .install_external_parameters(10, &[ops.clone(), sh.clone()])
        .unwrap();
    let external = assembler
        .assemble_external_unit(46, vec![ci.clone(), frame.clone()])
        .unwrap();
    let inline = Av2TemporalAssembler::default()
        .assemble_external_unit(46, vec![ops, sh, ci.clone(), frame])
        .unwrap();
    for kind in [Av02, Au02] {
        let mut mux = live(kind, true);
        mux.push_frame(&configuration(&key)).unwrap();
        for config in [&sequence, &external] {
            assert!(matches!(
                mux.push_frame(&configuration(config)),
                Err(Mp4AdapterError::UnsupportedCodec(_))
            ));
        }
        assert!(matches!(
            mux.push_frame(&video(inline.clone(), 0, 0)),
            Err(Mp4AdapterError::UnsupportedCodec(_))
        ));
        for raw in [
            &[2, 0x3c, 2][..],                        // Buffer removal timing
            &[5, 0x20, 0x22, 9, 0, 0x80],             // Temporal point
            &[9, 0x20, 0x22, 4, 4, 0, 0, 0, 0, 0x80], // Full timestamp at zero
        ] {
            let invalid = extra_record(ci.clone(), raw);
            assert!(
                matches!(
                    mux.push_frame(&video(invalid, 0, 0)),
                    Err(Mp4AdapterError::UnsupportedCodec(_))
                ),
                "{raw:?}"
            );
        }
        assert!(!mux.init_emitted());
        assert_eq!(mux.pending_samples(), 0);
        mux.push_frame(&video(key.clone(), 0, 0)).unwrap();
        mux.finish_eof().unwrap();
    }
}

#[test]
fn show_existing_occupies_one_interval_and_an_overflow_cannot_advance_the_clock() {
    let timing = *content::interpreted(FIXED)
        .config()
        .unwrap()
        .content_interpretation()
        .unwrap();
    let [key, sef] = monotonic().map(|u| u.with_external_content(timing).unwrap());
    let mut file = Cursor::new(Vec::new());
    let mut mux = Mp4Muxer::new(&mut file);
    mux.write_frame(&configuration(&key)).unwrap();
    let start = u64::MAX - 50_000_000;
    let second = start + 33_333_333;
    mux.write_frame(&video(key, start, start)).unwrap();
    let mut frame = video(sef, second, second);
    // This final TU fits, but an inferred next interval or an explicit
    // end beyond u64 does not. A shorter explicit tail fits exactly.
    assert!(mux.write_frame(&frame).is_err());
    duration(&mut frame, 16_666_668);
    assert!(mux.write_frame(&frame).is_err());
    duration(&mut frame, 16_666_667);
    mux.write_frame(&frame).unwrap();
    mux.finish().unwrap();
    assert_eq!(
        sample_clocks(file.get_ref()),
        [(0, 0, 3000), (3000, 3000, 1500)]
    );
}

#[test]
fn fragment_clocks_reject_collapsed_steps_and_overlap_without_retiming() {
    for key in [content::interpreted(VARIABLE), parse_gray(&IVF[44..286])] {
        for cmaf in [false, true] {
            let mut mux = live(Av02, cmaf);
            mux.push_frame(&configuration(&key)).unwrap();
            mux.push_frame(&video(key.clone(), 0, 0)).unwrap();
            for dts in [0, 1] {
                assert!(mux.push_frame(&video(key.clone(), dts, dts)).is_err());
            }
            let mut wire = mux.poll_timeout().unwrap().unwrap().to_vec();
            let first = sample_clocks(&wire)[0];
            assert!(first.2 > 1);
            assert!(mux.push_frame(&video(key.clone(), 12_000, 12_000)).is_err());
            // A new tfdt may cross a hole wider than a single u32 trun step.
            let dts = 50_000_000_000_000;
            mux.push_frame(&video(key.clone(), dts, dts)).unwrap();
            wire.extend(mux.finish_eof().unwrap().unwrap());
            let clocks = sample_clocks(&wire);
            assert_eq!(clocks.len(), 2);
            assert_eq!(clocks[1].0, 4_500_000_000);
        }
    }
}

#[test]
fn reordered_av2_without_ci_rejects_a_collapsed_dts_before_cutting() {
    // SVT declares no CI clock. The second and rejected third DTS both
    // round to 3601, even though the nanosecond timestamps advance.
    let mut frames = av2_frames();
    frames[2].set_decode_timestamp_ns(40_006_000);
    frames[2].set_presentation_timestamp_ns(80_006_000);
    frames[3].set_presentation_timestamp_ns(40_006_000);
    frames[3].set_decode_timestamp_ns(40_016_700);
    duration(&mut frames[3], 120_000_000 - 40_016_700);
    let mut collapsed = frames[3].clone();
    collapsed.set_decode_timestamp_ns(40_015_000);
    for kind in [Av02, Au02] {
        let mut wire = Vec::new();
        let mut file = Fmp4Muxer::new_with_av2_entry(&mut wire, Default::default(), kind);
        let mut segmenter = CmafSegmenter::new(CmafSegmenterConfig {
            expect_audio: false,
            av2_entry: kind,
            part_target_duration_ns: 1,
            ..Default::default()
        })
        .unwrap();
        let mut events = Vec::new();
        for frame in &frames[..3] {
            file.write_frame(frame).unwrap();
            events.extend(segmenter.push_frame(frame).unwrap());
        }
        assert!(matches!(
            file.write_frame(&collapsed),
            Err(Mp4AdapterError::InvalidSampleTable(_))
        ));
        assert!(matches!(
            segmenter.push_frame(&collapsed),
            Err(Mp4AdapterError::InvalidSampleTable(_))
        ));
        file.write_frame(&frames[3]).unwrap();
        events.extend(segmenter.push_frame(&frames[3]).unwrap());
        assert_eq!(file.finish().unwrap().video_frames, 3);
        events.extend(segmenter.finish().unwrap());
        for output in [wire, segment_bytes(&events)] {
            assert_eq!(
                sample_clocks(&output),
                [(0, 0, 3601), (3601, 7201, 1), (3602, 3601, 7198)]
            );
        }
    }
}

#[test]
fn explicit_fractional_boundaries_retain_the_supplied_phase_and_the_short_tail() {
    let key = content::interpreted(FRACTIONAL);
    // At a nonintegral start, independently truncated timestamps can be
    // one ns below the endpoint needed for a single rational rounding.
    let origin = 111_111; // 8/72000 s, then steps of 3003/72000 s
    for (middle, tick) in [(83_416_666, 7507), (83_416_667, 7508)] {
        let mut input = vec![configuration(&key)];
        let times = [0, 41_708_333, middle, 125_125_000, 142_125_000];
        for bounds in times.windows(2) {
            let start = origin + bounds[0];
            let mut frame = video(key.clone(), start, start);
            duration(&mut frame, bounds[1] - bounds[0]);
            input.push(frame);
        }
        let expected = [
            (0, 0, 3754),
            (3754, 3754, tick - 3754),
            (u64::from(tick), i128::from(tick), 11261 - tick),
            (11261, 11261, 1530),
        ];
        for wire in [
            encoded(Av02, false, &input),
            encoded(Au02, true, &input),
            segment(Av02, &input),
        ] {
            assert_eq!(sample_clocks(&wire), expected);
        }
    }
}

#[test]
fn layered_display_clock_advances_once_per_tu_and_rejects_a_missing_instant() {
    // M0 and M1 each output at T0, T1 and T0. §6.4.12, §E.5.7
    // specify 2 display ticks of 1/50 s between successive TUs.
    let body = include_bytes!("../../../../../../codec/av2/tests/data/avm-mlayer-scaled.obu");
    for (flag, last, middle_ticks) in [(0xa4, 2 * STEP, 3600), (0x20, 100_000_000, 5400)] {
        let ci = [11, 0x60, 4, 0, 0, 0, 1, 0, 0, 0, 50, flag];
        let raw = [&body[..42], &ci, &body[42..]].concat();
        let mut input = parameters::texture_stream(&raw);
        input[3].set_decode_timestamp_ns(last);
        input[3].set_presentation_timestamp_ns(last);
        duration(&mut input[3], 17_000_000);
        for kind in [Av02, Au02] {
            if flag == 0xa4 {
                let mut mux = live(kind, true);
                mux.push_frame(&input[0]).unwrap();
                mux.push_frame(&input[1]).unwrap();
                let mut late = input[2].clone();
                late.set_decode_timestamp_ns(2 * STEP);
                late.set_presentation_timestamp_ns(2 * STEP);
                assert!(matches!(
                    mux.push_frame(&late),
                    Err(Mp4AdapterError::InvalidSampleTable(_))
                ));
                mux.push_frame(&input[2]).unwrap();
                mux.push_frame(&input[3]).unwrap();
            }
            let end = u64::from(3600 + middle_ticks);
            for wire in [
                encoded(kind, false, &input),
                encoded(kind, true, &input),
                segment(kind, &input),
            ] {
                assert_eq!(
                    sample_clocks(&wire),
                    [
                        (0, 0, 3600),
                        (3600, 3600, middle_ticks),
                        (end, i128::from(end), 1530)
                    ]
                );
                assert_eq!(annex_b::extract(&wire).concat(), &body[..]);
            }
        }
    }
}

#[test]
fn unrepresentable_fixed_clock_does_not_activate_a_description() {
    let mut mux = live(Av02, false);
    let key = content::interpreted(FIXED);
    mux.push_frame(&configuration(&key)).unwrap();
    // One picture per tick at 90001 Hz.
    let fast = content::interpreted(&[4, 0, 0, 0, 1, 0, 1, 0x5f, 0x91, 0xd0]);
    assert!(matches!(
        mux.push_frame(&configuration(&fast)),
        Err(Mp4AdapterError::InvalidSampleTable(_))
    ));

    mux.push_frame(&video(key, 0, 0)).unwrap();
    assert_eq!(mux.pending_samples(), 1);

    // A missing tail of 2^32 - 1 seconds cannot fit a u32 sample_duration.
    let mut mux = live(Av02, false);
    let slow = content::interpreted(&[4, 0xff, 0xff, 0xff, 0xff, 0, 0, 0, 1, 0xd0]);
    mux.push_frame(&configuration(&slow)).unwrap();
    assert!(matches!(
        mux.push_frame(&video(slow, 0, 0)),
        Err(Mp4AdapterError::InvalidSampleTable(_))
    ));
    assert!(!mux.init_emitted());
    assert_eq!(mux.pending_samples(), 0);
}

#[test]
fn a_final_show_existing_cannot_mask_earlier_implicit_output_in_the_same_tu() {
    // AVM 1.0.0, reordered implicit pictures followed by derived SEFs.
    // The third TU has two different presentation instants. A final SEF
    // alone cannot prove the original fixed interval will survive CI removal.
    let tip = include_bytes!("../../../../../../codec/av2/tests/data/avm-mlayer-tip.obu");
    let raw = [
        &[
            1, 8, 24, 4, 0x88, 0x0a, 1, 0xc5, 0x5f, 0xff, 3, 0xcc, 0, 0, 1, 0xed, 0xdc, 0xd0, 0x13,
            0x57, 0xe7, 0x77, 0xea, 0x4d, 0xcc, 0xad, 0x20,
        ][..],
        &[11, 0x60, 4, 0, 0, 0, 1, 0, 0, 0, 50, 0xa4],
        &tip[42..74],
        &[
            1, 8, 11, 0x1c, 0xf0, 8, 0x99, 0x0d, 0x21, 0xf0, 3, 0, 0x8a, 0x34, 3, 0x30, 0xc0, 0x0c,
        ],
        &[
            1, 8, 0x20, 0x9c, 0x40, 0xe4, 0x0a, 0x86, 0x90, 0xf0, 0x2f, 0x5e, 0x77, 0xf0,
        ],
        &tip[53..74],
        &[3, 0xb0, 0x60, 0xce, 1, 8, 4, 0xb0, 0x40, 0xc8, 0x0c],
    ]
    .concat();
    let input = parameters::texture_stream(&raw);
    assert_eq!(input.len(), 5);
    let MediaFrame::Video {
        payload: VideoFrameUnit::Av2 { unit },
        ..
    } = &input[3]
    else {
        panic!()
    };
    assert_eq!(
        unit.frames().iter().map(|f| f.output()).collect::<Vec<_>>(),
        [Av2Output::Implicit, Av2Output::ShowExisting]
    );
    for kind in [Av02, Au02] {
        let mut mux = live(kind, false);
        for frame in &input[..3] {
            mux.push_frame(frame).unwrap();
        }
        assert!(
            matches!(mux.push_frame(&input[3]), Err(Mp4AdapterError::UnsupportedCodec(reason)) if reason.contains("immediate output"))
        );
    }
}

#[test]
fn a_hidden_key_and_its_immediate_overlay_share_one_display_instant() {
    let movie = include_bytes!("../../../../../../codec/av2/tests/data/avm-overlay.ivf");
    let properties = *content::interpreted(FIXED)
        .config()
        .unwrap()
        .content_interpretation()
        .unwrap();
    let key = parse_gray(&movie[44..343])
        .with_external_content(properties)
        .unwrap();
    let [hidden, visible] = key.frames() else {
        panic!()
    };
    assert_eq!(hidden.output(), Av2Output::NotOutput);
    assert_eq!(visible.output(), Av2Output::Immediate);
    let frames = [
        configuration(&key),
        video(key.clone(), 0, 0),
        video(key, 33_333_333, 33_333_333),
    ];
    for fragmented in [false, true] {
        let wire = encoded(Av02, fragmented, &frames);
        assert_eq!(sample_clocks(&wire), [(0, 0, 3000), (3000, 3000, 3000)]);
        assert_eq!(annex_b::extract(&wire), [&movie[44..343], &movie[44..343]]);
    }
}

#[test]
fn an_earlier_audio_start_cannot_collapse_two_buffered_video_timestamps() {
    // With the first video DTS as origin these round to ticks 0 and 1.
    // After the audio track joins both would be tick 1.
    for key in [content::interpreted(VARIABLE), parse_gray(&IVF[44..286])] {
        let mut mux = Fmp4StreamMuxEngine::new(Default::default()).unwrap();
        for frame in [
            configuration(&key),
            video(key.clone(), 6000, 6000),
            video(key, 12000, 12000),
            aac_config(),
            aac_frame(0, ChannelLayout::Stereo),
        ] {
            assert!(mux.push_frame(&frame).unwrap().is_none());
        }
        assert!(matches!(
            mux.poll_timeout(),
            Err(Mp4AdapterError::InvalidFragment(_))
        ));
        assert_eq!(mux.pending_samples(), 3);
        assert!(!mux.init_emitted());
    }
}

#[test]
fn flat_preflight_rejects_collapsed_ticks_and_preserves_the_clock_on_retry() {
    let variable = content::interpreted(VARIABLE);
    let plain = parse_gray(&IVF[44..286]);
    let other = gray();
    let mut empty = Av2VideoValidator::new(Av02);
    empty.configure(variable.config().unwrap()).unwrap();
    assert!(matches!(
        empty.finish(),
        Err(Mp4AdapterError::InvalidSampleTable(_))
    ));
    for kind in [Av02, Au02] {
        for (first, next) in [(&variable, &variable), (&plain, &other)] {
            let mut check = Av2VideoValidator::new(kind);
            let mut mux = Mp4Muxer::new_with_av2_entry(Cursor::new(Vec::new()), kind);
            for (unit, dts, tail, expected) in [
                (first, 0, 0, true),
                (next, 1, 0, false),
                (next, ns(u64::from(u32::MAX) + 1), 0, false),
                (next, STEP, u64::MAX, false),
                (next, STEP, 17_000_000, true),
            ] {
                check.configure(unit.config().unwrap()).unwrap();
                mux.write_frame(&configuration(unit)).unwrap();
                let mut frame = video(unit.clone(), dts, dts);
                duration(&mut frame, tail);
                let MediaFrame::Video { frame_info, .. } = &frame else {
                    panic!()
                };
                assert_eq!(mux.write_frame(&frame).is_ok(), expected);
                assert_eq!(
                    check.sample(frame_info, unit).is_ok(),
                    expected,
                    "DTS {dts}"
                );
            }
            assert_eq!(mux.finish().unwrap().video_frames, 2);
            check.finish().unwrap();
        }
    }
}

fn short_segments() -> CmafSegmenterConfig {
    CmafSegmenterConfig {
        min_segment_duration_ns: 10_000_000,
        target_segment_duration_ns: 20_000_000,
        part_target_duration_ns: 10_000_000,
        max_segment_duration_ns: 30_000_000,
        ..Default::default()
    }
}

#[test]
fn cmaf_hard_cut_honours_a_known_video_successor_but_preserves_a_real_gap() {
    for (ci, tail, next, tick, next_tick, cfg) in [
        (FIXED, STEP, 33_333_333, 3000, 3000u32, short_segments()),
        // Adjacent source endpoints can differ by one ns across a tick.
        (
            VARIABLE,
            40_005_555,
            40_005_556,
            3601,
            3601,
            short_segments(),
        ),
        (
            VARIABLE,
            12_000_000_000,
            11_000_000_000,
            990_000,
            990_000,
            Default::default(),
        ),
        (
            VARIABLE,
            STEP,
            11_000_000_000,
            3600,
            990_000,
            Default::default(),
        ),
    ] {
        let key = content::interpreted(ci);
        let mut first = video(key.clone(), 0, 0);
        duration(&mut first, tail);
        let mut second = video(key.clone(), next, next);
        duration(&mut second, 17_000_000);
        let mut mux = CmafSegmenter::new(CmafSegmenterConfig {
            expect_audio: false,
            ..cfg
        })
        .unwrap();
        let mut events = Vec::new();
        for frame in [configuration(&key), first, second] {
            events.extend(mux.push_frame(&frame).unwrap());
        }
        assert_eq!(sample_clocks(&segment_bytes(&events)), [(0, 0, tick)]);
        events.extend(mux.finish().unwrap());
        let discontinuities: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                CmafEvent::Segment(segment) => Some(segment.discontinuity),
                _ => None,
            })
            .collect();
        assert_eq!(discontinuities, [false, next_tick != tick]);
        assert_eq!(
            sample_clocks(&segment_bytes(&events)),
            [(0, 0, tick), (next_tick.into(), next_tick.into(), 1530)]
        );
    }
}

#[test]
fn an_audio_cut_cannot_shorten_an_already_published_video_tail() {
    // Once published, a one-ns discrepancy can neither excuse a
    // one-tick overlap nor lengthen a previously emitted duration.
    let variable = content::interpreted(VARIABLE);
    for (key, tail, overlap, next, emitted, tick) in [
        (variable.clone(), STEP, 33_333_333, STEP, 3600, 3600u32),
        (
            variable.clone(),
            40_005_556,
            40_005_555,
            40_005_556,
            3601,
            3601,
        ),
        (variable, 40_005_555, 39_000_000, 40_005_556, 3600, 3601),
        // Without CI or a supplied duration the first cut commits the
        // estimated step. Later samples cannot shorten that interval.
        (
            parse_gray(&IVF[44..286]),
            0,
            30_000_000,
            33_333_333,
            3000,
            3000,
        ),
    ] {
        let mut first = video(key.clone(), 0, 0);
        duration(&mut first, tail);
        let mut mux = CmafSegmenter::new(short_segments()).unwrap();
        let mut events = Vec::new();
        for frame in [
            configuration(&key),
            aac_config(),
            first,
            aac_frame(0, ChannelLayout::Stereo),
            aac_frame(35_000_000, ChannelLayout::Stereo),
        ] {
            events.extend(mux.push_frame(&frame).unwrap());
        }
        assert_eq!(sample_clocks(&segment_bytes(&events)), [(0, 0, emitted)]);
        assert!(matches!(
            mux.push_frame(&video(key.clone(), overlap, overlap)),
            Err(Mp4AdapterError::InvalidFragment(_))
        ));
        let mut retry = video(key, next, next);
        duration(&mut retry, 17_000_000);
        events.extend(mux.push_frame(&retry).unwrap());
        events.extend(mux.finish().unwrap());
        assert_eq!(
            sample_clocks(&segment_bytes(&events)),
            [(0, 0, emitted), (tick.into(), tick.into(), 1530)]
        );
    }
}

#[test]
fn reordered_fragment_pts_round_each_endpoint_from_the_same_origin() {
    for (second, third, a, b) in [
        (40_005_500, 40_016_700, 3600u32, 3602u32),
        (40_006_000, 80_012_000, 3601, 7201),
    ] {
        let mut frames = av2_frames();
        frames[2].set_decode_timestamp_ns(second);
        frames[2].set_presentation_timestamp_ns(third);
        frames[3].set_decode_timestamp_ns(third);
        frames[3].set_presentation_timestamp_ns(second);
        duration(&mut frames[3], 120_000_000 - third);
        for kind in [Av02, Au02] {
            for wire in [
                encoded(kind, false, &frames),
                encoded(kind, true, &frames),
                segment(kind, &frames),
            ] {
                assert_eq!(
                    sample_clocks(&wire),
                    [
                        (0, 0, a),
                        (a.into(), b.into(), b - a),
                        (b.into(), a.into(), 10_800 - b)
                    ]
                );
            }
        }
    }
}
