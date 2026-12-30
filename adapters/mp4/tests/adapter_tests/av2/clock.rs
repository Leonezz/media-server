//! AV2-ISOBMFF §2.1. The output belongs to this TU, even if it refers to
//! an earlier picture or its display will be triggered by another sample.

#[path = "clock/display.rs"]
mod display;

use super::*;
use codec_av2::assembly::Av2Output;
use mp4_adapter::{
    demux::{Av2AnnexBExtractor, SampleInterpreter},
    mux::{Av2RemuxClock, Av2RemuxEntry, Av2VideoValidator},
    timeline::index_track_samples,
};
use wire_codec::{SyntaxValue, WireInspect};

const FAST: u32 = 2_000_000_000;
const REPEAT: &[u8] = &[3, 0x30, 0xc0, 0x0c]; // SEF, slot 0, explicit hint 1

fn monotonic() -> [Av2TemporalUnit; 2] {
    // The SVT key is immediate in either mode. Select the actual field,
    // leaving all of its encoding parameters and picture bytes intact.
    let mut sequence = IVF[46..68].to_vec();
    let trace = Av2Obu::inspect_slice(&sequence);
    let flag = trace
        .tree
        .nodes
        .iter()
        .find(|n| n.name() == "monotonic_output_order_flag")
        .unwrap();
    assert_eq!(flag.value, SyntaxValue::Bool(false));
    let bit = flag.span.start.to_wire_bits() as usize;
    sequence[bit / 8] |= 1 << (7 - bit % 8);
    let mut assembler = Av2TemporalAssembler::default();
    let key = assembler
        .assemble_external_unit(
            46,
            vec![
                Av2Obu::decode_exact(&sequence[..]).unwrap(),
                Av2Obu::decode_exact(&IVF[68..286]).unwrap(),
            ],
        )
        .unwrap();
    let sef = assembler
        .assemble_external_unit(286, vec![Av2Obu::decode_exact(REPEAT).unwrap()])
        .unwrap();
    assert!(
        key.config()
            .unwrap()
            .syntax()
            .prefix
            .monotonic_output_order_flag
    );
    assert_eq!(key.frames()[0].output(), Av2Output::Immediate);
    assert_eq!(sef.frames()[0].output(), Av2Output::ShowExisting);
    [key, sef]
}

#[test]
fn typed_writers_check_nanoseconds_before_quantizing_or_committing_the_tu() {
    let [key, sef] = monotonic();
    let header = configuration(&key);
    // Both nonzero offsets would round to zero on the 90 kHz track.
    let bad_key = video(key.clone(), 0, 1);
    let bad_sef = video(sef.clone(), STEP, STEP - 1);
    let key = video(key, 0, 0);
    let sef = video(sef, STEP, STEP);
    for kind in [Av02, Au02] {
        let mut file = Cursor::new(Vec::new());
        let mut flat = Mp4Muxer::new_with_av2_entry(&mut file, kind);
        let mut fragment = Fmp4Muxer::new_with_av2_entry(Vec::new(), Default::default(), kind);
        for (frame, valid) in [
            (&header, true),
            (&bad_key, false),
            (&key, true),
            (&bad_sef, false),
            (&sef, true),
        ] {
            assert_eq!(flat.write_frame(frame).is_ok(), valid);
            assert_eq!(fragment.write_frame(frame).is_ok(), valid);
        }
        assert_eq!(flat.finish().unwrap().video_frames, 2);
        assert_eq!(fragment.finish().unwrap().video_frames, 2);
        assert!(
            init(file.get_ref()).1.tracks[0]
                .mdia
                .minf
                .stbl
                .ctts
                .is_none()
        );
        assert_eq!(
            annex_b::extract(file.get_ref())[1],
            [&[1, 8][..], REPEAT].concat()
        );
    }

    for cmaf in [false, true] {
        let config = Fmp4StreamMuxConfig {
            expect_audio: false,
            ..Default::default()
        };
        let mut mux = if cmaf {
            Fmp4StreamMuxEngine::new_cmaf(config)
        } else {
            Fmp4StreamMuxEngine::new(config)
        }
        .unwrap();
        mux.push_frame(&header).unwrap();
        assert!(mux.push_frame(&bad_key).is_err());
        assert!(!mux.init_emitted());
        assert_eq!(mux.pending_samples(), 0);
        mux.push_frame(&key).unwrap();
        assert!(mux.push_frame(&bad_sef).is_err());
        mux.push_frame(&sef).unwrap();
        mux.finish_eof().unwrap();
        assert_eq!(mux.stats().video_frames, 2);
    }
}

#[test]
fn original_ticks_and_retimed_input_are_both_checked_before_copy_or_extraction() {
    let [key, sef] = monotonic();
    let frames = [
        configuration(&key),
        video(key, 0, 0),
        video(sef, STEP, STEP),
    ];
    for kind in [Av02, Au02] {
        let wire = encoded(kind, false, &frames);
        let [entry] = remux::extents(&wire).try_into().unwrap();
        let mut annex = Av2AnnexBExtractor::decode_exact(entry.clone()).unwrap();
        let source = Av2RemuxEntry::decode_exact(entry, 1).unwrap();
        let mut reader = Mp4Demuxer::open(Cursor::new(&wire), Default::default()).unwrap();
        let mut copied = Cursor::new(Vec::new());
        let mut mux = Mp4Muxer::new(&mut copied);
        reader.next_frame().unwrap().unwrap();
        let config = reader.next_frame().unwrap().unwrap();
        mux.write_av2_remux_config(&source, &config).unwrap();
        for index in 0..2 {
            let record = reader.next_frame_with_source().unwrap().unwrap();
            let SamplePayload::Data { span, .. } = record.source.unwrap().payload else {
                panic!()
            };
            let at = reader.boxes()[record.media_box.unwrap()].start + span.offset;
            let payload = Bytes::copy_from_slice(&wire[at as usize..][..span.size as usize]);
            let ns = index * STEP;
            let clock = SampleClock {
                timescale: NonZeroU32::new(FAST).unwrap(),
                dts: ns * 2,
                duration: (STEP * 2) as u32,
                composition_offset: 0,
            };
            let bad = SampleClock {
                composition_offset: 1,
                ..clock
            };
            let sample = |clock, pts_ns| RemuxSample {
                sap_groups: None,
                visual_groups: None,
                payload: payload.clone(),
                clock,
                dts_ns: ns,
                pts_ns,
                is_sync: index == 0,
                presentation: None,
            };
            assert!(mux.write_sample(&config, sample(bad, ns)).is_err());
            assert!(mux.write_sample(&config, sample(clock, ns + 1)).is_err());
            mux.write_sample(&config, sample(clock, ns)).unwrap();
            assert!(
                annex
                    .extract_sample(&config, at, bad, payload.clone())
                    .is_err()
            );
            let elementary = annex.extract_sample(&config, at, clock, payload).unwrap();
            assert_eq!(elementary, annex_b::extract(&wire)[index as usize]);
        }
        assert_eq!(mux.finish().unwrap().video_frames, 2);
        assert_eq!(annex_b::extract(copied.get_ref()), annex_b::extract(&wire));
    }
}

// Signal one positive tick independently of the production clock checks.
// At this timescale both timestamps become zero nanoseconds.
fn offset_recording(kind: Av2SampleEntryKind, fragmented: bool) -> Vec<u8> {
    let [key, _] = monotonic();
    let mut wire = encoded(kind, fragmented, &[configuration(&key), video(key, 0, 0)]);
    let boxes = Mp4Demuxer::open(Cursor::new(&wire), Default::default())
        .unwrap()
        .boxes()
        .to_vec();
    for at in boxes.iter().rev() {
        let payload = &wire[at.payload_start as usize..at.end as usize];
        let new = match at.box_type {
            FourCC::MOOV => {
                let mut movie = MovieBox::decode_exact(payload).unwrap();
                let media = &mut movie.tracks[0].mdia;
                media.mdhd.timescale = NonZeroU32::new(FAST).unwrap();
                if !fragmented {
                    media.minf.stbl.ctts = Some(CompositionOffsetBox {
                        full_header: FullBoxHeader::new(1, 0),
                        entries: CttsEntries::V1(vec![CttsEntryV1 {
                            sample_count: 1,
                            sample_offset: 1,
                        }]),
                    });
                }
                encode_box(FourCC::MOOV, &movie).unwrap()
            }
            FourCC::MOOF => {
                let mut moof = MovieFragmentBox::decode_exact(payload).unwrap();
                let run = &mut moof.trafs[0].truns[0];
                run.samples[0].composition_time_offset = Some(1);
                *run.data_offset.as_mut().unwrap() += 4;
                encode_box(FourCC::MOOF, &moof).unwrap()
            }
            _ => continue,
        };
        wire.splice(at.start as usize..at.end as usize, new);
    }
    wire
}

#[test]
fn ctts_and_trun_disagreement_prevents_delivery_but_preserves_inventory_evidence() {
    for kind in [Av02, Au02] {
        for fragmented in [false, true] {
            let wire = offset_recording(kind, fragmented);
            let mut reader = Mp4Demuxer::open(Cursor::new(&wire), Default::default()).unwrap();
            assert!(matches!(
                reader.next_frame().unwrap(),
                Some(MediaFrame::Metadata { .. })
            ));
            assert!(matches!(
                reader.next_frame(),
                Err(Mp4AdapterError::DecodeVideoSample(_))
            ));
            if fragmented {
                let mut pipe =
                    Fmp4StreamDemuxer::open(NoSeek(Cursor::new(&wire)), Default::default())
                        .unwrap();
                assert!(matches!(
                    pipe.next_frame().unwrap(),
                    Some(MediaFrame::Metadata { .. })
                ));
                assert!(matches!(
                    pipe.next_frame(),
                    Err(Mp4AdapterError::DecodeVideoSample(_))
                ));
                let mut live = Fmp4StreamDemuxEngine::new(Default::default());
                let mut frames = Vec::new();
                let mut sources = Vec::new();
                let mut failed_mdat = false;
                let error = live
                    .push_bytes_with_sources(
                        &wire,
                        &mut frames,
                        Some(&mut sources),
                        |name, _, published| {
                            if name == FourCC::MDAT {
                                failed_mdat = true;
                                assert!(published.is_empty());
                            }
                        },
                    )
                    .unwrap_err();
                assert!(matches!(error, Mp4AdapterError::DecodeVideoSample(_)));
                assert!(failed_mdat);
                assert_eq!(frames.len(), 1);
                assert_eq!(sources.len(), 1);
                assert_eq!(live.file_info().unwrap().total_video_samples, 0);
            } else {
                let at = reader
                    .boxes()
                    .iter()
                    .find(|loc| loc.box_type == FourCC::MOOV)
                    .unwrap();
                let payload =
                    Bytes::copy_from_slice(&wire[at.payload_start as usize..at.end as usize]);
                let movie = MovieBox::decode_exact(payload.clone()).unwrap();
                let track = &movie.tracks[0];
                let [row] = index_track_samples(track, movie.mvhd.timescale)
                    .unwrap()
                    .try_into()
                    .unwrap();
                assert_eq!(
                    (row.dts_ns, row.pts_ns, row.clock.composition_offset),
                    (0, 0, 1)
                );
                let (mut inventory, _) = SampleInterpreter::new(
                    &movie,
                    track,
                    &payload,
                    at.payload_start - at.start,
                    at.start,
                );
                let raw =
                    Bytes::copy_from_slice(&wire[row.file_offset as usize..][..row.size as usize]);
                let media = reader
                    .boxes()
                    .iter()
                    .find(|b| b.box_type == FourCC::MDAT)
                    .unwrap();
                let span = media_core::sample::SourceSpan {
                    offset: row.file_offset - media.start,
                    size: row.size,
                };
                let actual = inventory.interpret(raw, row, span, 0).unwrap();
                assert_eq!(
                    actual.source.payload,
                    SamplePayload::Data {
                        span,
                        clock: row.clock
                    }
                );
                let MediaFrame::Video {
                    payload: VideoFrameUnit::Av2 { unit },
                    ..
                } = actual.frame
                else {
                    panic!()
                };
                assert_eq!(unit.obus()[0].offset, row.file_offset as usize);
                assert!(mp4_adapter::track::validate_av2_sample_clock(&unit, row.clock).is_err());
            }
        }
    }
}

#[test]
fn a_flat_track_cannot_shift_monotonic_samples_to_cover_an_earlier_cts() {
    // A flat movie starts decoding at zero. Normalizing negative relative
    // CTS by shifting every composition offset is only possible when no
    // sequence in the track requires an unchanged composition origin.
    let [fixed, _] = monotonic();
    let free = parse_gray(&IVF[44..286]);
    for kind in [Av02, Au02] {
        for negative_first in [false, true] {
            let mut file = Cursor::new(Vec::new());
            let mut mux = Mp4Muxer::new_with_av2_entry(&mut file, kind);
            let (a, b, first_pts, second_pts) = if negative_first {
                (&free, &fixed, 0, 2 * STEP)
            } else {
                (&fixed, &free, STEP, 0)
            };
            mux.write_frame(&configuration(a)).unwrap();
            mux.write_frame(&video(a.clone(), STEP, first_pts)).unwrap();
            mux.write_frame(&configuration(b)).unwrap();
            assert!(
                mux.write_frame(&video(b.clone(), 2 * STEP, second_pts))
                    .is_err()
            );
            mux.write_frame(&configuration(&free)).unwrap();
            let retry_pts = if negative_first { STEP } else { 3 * STEP };
            mux.write_frame(&video(free.clone(), 2 * STEP, retry_pts))
                .unwrap();
            assert_eq!(mux.finish().unwrap().video_frames, 2);
            let movie = init(file.get_ref()).1;
            let rows = index_track_samples(&movie.tracks[0], movie.mvhd.timescale).unwrap();
            assert_eq!(rows[0].clock.composition_offset, 0);
            assert_eq!(
                rows[1].clock.composition_offset,
                if negative_first { 0 } else { 3600 }
            );
            let mut reader =
                Mp4Demuxer::open(Cursor::new(file.get_ref()), Default::default()).unwrap();
            assert_eq!(
                std::iter::from_fn(|| reader.next_frame().unwrap())
                    .filter(|f| matches!(f, MediaFrame::Video { .. }))
                    .count(),
                2
            );
        }
    }
}

#[test]
fn flat_decode_clock_cannot_silently_change_a_zero_composition_offset() {
    let [key, _] = monotonic();
    let mut mux = Mp4Muxer::new(Cursor::new(Vec::new()));
    let header = configuration(&key);
    let mut clock = Av2RemuxClock::default();
    mux.write_frame(&header).unwrap();
    clock.push(&header, STEP, STEP).unwrap();
    mux.write_frame(&video(key.clone(), STEP, STEP)).unwrap();
    for time in [0, STEP, STEP + 1, STEP + ns(u64::from(u32::MAX) + 1)] {
        assert!(Av2RemuxClock::needs_check(STEP, Some(STEP), time, time));
        assert!(clock.push(&header, time, time).is_err());
        assert!(mux.write_frame(&video(key.clone(), time, time)).is_err());
    }
    assert!(!Av2RemuxClock::needs_check(
        STEP,
        Some(STEP),
        2 * STEP,
        STEP
    ));
    clock.push(&header, 2 * STEP, 2 * STEP).unwrap();
    clock.finish().unwrap();
    mux.write_frame(&video(key, 2 * STEP, 2 * STEP)).unwrap();
    assert_eq!(mux.finish().unwrap().video_frames, 2);
}

#[test]
fn hidden_and_pending_reconstructions_dont_change_the_outputs_clock_mode() {
    let avm = include_bytes!("../../../../../codec/av2/tests/data/avm-overlay.ivf");
    let overlay = parse_gray(&avm[44..343]);
    let [hidden, output] = overlay.frames() else {
        panic!()
    };
    assert_eq!(hidden.output(), Av2Output::NotOutput);
    assert_eq!(output.output(), Av2Output::Immediate);
    let frames = av2_frames();
    let MediaFrame::Video {
        payload: VideoFrameUnit::Av2 { unit: pending },
        ..
    } = &frames[2]
    else {
        panic!()
    };
    assert_eq!(pending.frames()[0].output(), Av2Output::Implicit);
    for unit in [&overlay, pending.as_ref()] {
        assert!(
            !unit
                .config()
                .unwrap()
                .syntax()
                .prefix
                .monotonic_output_order_flag
        );
        for offset in [0, 1, -1, i64::from(i32::MIN)] {
            let clock = SampleClock {
                composition_offset: offset,
                ..sample_clock(1)
            };
            assert_eq!(
                mp4_adapter::track::validate_av2_sample_clock(unit, clock).is_ok(),
                offset != i64::from(i32::MIN)
            );
        }
    }
    // -2^31 as a nanosecond difference is an ordinary timestamp, unlike
    // the identically numbered ctts marker in the track's own timescale.
    let delta = 1u64 << 31;
    for fragmented in [false, true] {
        let wire = encoded(
            Au02,
            fragmented,
            &[configuration(&overlay), video(overlay.clone(), delta, 0)],
        );
        assert_eq!(annex_b::extract(&wire), [&avm[44..343]]);
    }
}

// These positions are in the muxer's 90 kHz video clock. Input values
// are translated by one tick so even a relative CTS of -1 is representable.
fn ns(ticks: u64) -> u64 {
    ticks * 1_000_000_000 / 90_000
}

#[test]
fn flat_ctts_bounds_apply_after_the_final_origin_and_version_are_known() {
    let unit = parse_gray(&IVF[44..286]);
    let file = |points: &[(u64, i64)]| {
        let mut data = Cursor::new(Vec::new());
        let mut mux = Mp4Muxer::new(&mut data);
        let header = configuration(&unit);
        let mut clock = Av2RemuxClock::default();
        let mut check = Av2VideoValidator::new(Av02);
        check.configure(unit.config().unwrap())?;
        mux.write_frame(&header)?;
        for &(dts, pts) in points {
            let (dts, pts) = (ns(dts + 1), ns((pts + 1) as u64));
            clock.push(&header, dts, pts)?;
            let frame = video(unit.clone(), dts, pts);
            let MediaFrame::Video { frame_info, .. } = &frame else {
                panic!()
            };
            check.sample(frame_info, &unit)?;
            mux.write_frame(&frame)?;
        }
        let written = mux.finish();
        assert_eq!(clock.finish().is_ok(), written.is_ok(), "{points:?}");
        assert_eq!(check.finish().is_ok(), written.is_ok(), "{points:?}");
        written?;
        let movie = init(data.get_ref()).1;
        Ok::<_, Mp4AdapterError>(movie.tracks[0].mdia.minf.stbl.ctts.clone().unwrap().entries)
    };

    let high = i64::from(u32::MAX);
    let signed = i64::from(i32::MAX);
    let negative = 1u64 << 31;
    // The same minimum before normalization is either a reserved marker
    // or the smallest usable negative offset, depending on the first CTS.
    assert!(file(&[(0, 0), (negative + 1, 1)]).is_err());
    assert!(file(&[(0, 0), (negative + 2, 1)]).is_err());
    let CttsEntries::V1(rows) = file(&[(0, -1), (negative + 1, 1)]).unwrap() else {
        panic!()
    };
    assert_eq!(rows[1].sample_offset, i32::MIN + 1);
    let CttsEntries::V0(rows) = file(&[(0, -1), (1, high)]).unwrap() else {
        panic!()
    };
    assert_eq!(rows[1].sample_offset, u32::MAX);
    assert!(file(&[(0, -1), (1, high + 1)]).is_err());
    let CttsEntries::V1(rows) = file(&[(0, -1), (1, signed), (4, 2)]).unwrap() else {
        panic!()
    };
    assert_eq!(rows[1].sample_offset, i32::MAX);
    assert!(file(&[(0, -1), (1, signed + 1), (4, 2)]).is_err());
}

#[test]
fn a_fragment_offset_must_not_quantize_to_the_non_output_marker() {
    let key = parse_gray(&IVF[44..286]);
    let header = configuration(&key);
    let at = ns(1u64 << 31);
    let mut mux = Fmp4Muxer::new(Vec::new(), Default::default());
    mux.write_frame(&header).unwrap();
    assert!(mux.write_frame(&video(key.clone(), at, 0)).is_err());
    mux.write_frame(&video(key, at, ns(1))).unwrap();
    assert_eq!(mux.finish().unwrap().video_frames, 1);
}

// Decode clocks are in the muxer's 90 kHz track timebase. The last TU
// decoded is not necessarily the last one shown.
fn sample_clocks(bytes: &[u8]) -> Vec<(u64, i128, u32)> {
    let mut demux = Mp4Demuxer::open(Cursor::new(bytes), Default::default()).unwrap();
    let mut clocks = Vec::new();
    while let Some(item) = demux.next_frame_with_source().unwrap() {
        if let MediaFrame::Video { .. } = item.frame {
            let SamplePayload::Data { clock, .. } = item.source.unwrap().payload else {
                panic!()
            };
            assert_eq!(clock.timescale.get(), 90_000);
            clocks.push((clock.dts, clock.pts(), clock.duration));
        }
    }
    clocks
}

#[test]
fn a_declared_svt_tail_survives_playback_recording_and_fragment_delivery() {
    for (count, ticks) in [(1, 9000), (3, 900), (3, 9000)] {
        // Give the last sample an independent duration. Earlier DTS gaps
        // are 40 ms. With one sample there is no cadence to infer at all.
        let mut input = encoded(Av02, true, &av2_frames()[..=count]);
        let demux = Mp4Demuxer::open(Cursor::new(&input), Default::default()).unwrap();
        let moof = *demux
            .boxes()
            .iter()
            .rfind(|b| b.box_type == FourCC::MOOF)
            .unwrap();
        let mut movie =
            MovieFragmentBox::decode_exact(&input[moof.payload_start as usize..moof.end as usize])
                .unwrap();
        movie.trafs[0]
            .truns
            .last_mut()
            .unwrap()
            .samples
            .last_mut()
            .unwrap()
            .duration = Some(ticks);
        input[moof.start as usize..moof.end as usize]
            .copy_from_slice(&encode_box(FourCC::MOOF, &movie).unwrap());
        let expected = sample_clocks(&input);
        assert_eq!(expected.len(), count);
        assert_eq!(expected.last().unwrap().2, ticks);
        let mut demux = Mp4Demuxer::open(Cursor::new(&input), Default::default()).unwrap();
        let frames: Vec<_> = std::iter::from_fn(|| demux.next_frame().unwrap()).collect();
        let mut segmenter = CmafSegmenter::new(CmafSegmenterConfig {
            expect_audio: false,
            ..Default::default()
        })
        .unwrap();
        let mut events = Vec::new();
        for frame in &frames {
            events.extend(segmenter.push_frame(frame).unwrap());
        }
        events.extend(segmenter.finish().unwrap());
        let mut cmaf = Vec::new();
        for event in events {
            match event {
                CmafEvent::Init(init) => cmaf.extend_from_slice(&init.bytes),
                CmafEvent::Segment(segment) => {
                    assert_eq!(
                        segment.duration_ns,
                        (count as u64 - 1) * STEP + ns(ticks.into())
                    );
                    cmaf.extend_from_slice(&segment.bytes);
                }
                CmafEvent::Part(_) => {}
            }
        }
        let flat = encoded(Av02, false, &frames);
        let mut reader = Mp4Demuxer::open(Cursor::new(&flat), Default::default()).unwrap();
        let replay: Vec<_> = std::iter::from_fn(|| reader.next_frame().unwrap()).collect();
        for output in [flat, encoded(Au02, true, &replay), cmaf] {
            assert_eq!(sample_clocks(&output), expected);
            assert_eq!(annex_b::extract(&output), annex_b::extract(&input));
        }
    }
}

fn duration(frame: &mut MediaFrame, ns: u64) {
    let MediaFrame::Video { frame_info, .. } = frame else {
        panic!()
    };
    frame_info.timestamp = frame_info
        .timestamp
        .with_decode_duration_ns(std::num::NonZeroU64::new(ns));
}

#[test]
fn source_clock_end_is_converted_before_quantizing_a_terminal_delta() {
    let [key, sef] = monotonic();
    let mut frames = [
        configuration(&key),
        video(key, 0, 0),
        video(sef, ns(2), ns(2)),
    ];
    duration(&mut frames[2], ns(1));
    let mut input = encoded(Av02, false, &frames);
    assert_eq!(sample_clocks(&input), [(0, 0, 2), (2, 2, 1)]);
    let moov = *Mp4Demuxer::open(Cursor::new(&input), Default::default())
        .unwrap()
        .boxes()
        .iter()
        .find(|b| b.box_type == FourCC::MOOV)
        .unwrap();
    let mut movie = init(&input).1;
    movie.tracks[0].mdia.mdhd.timescale = NonZeroU32::new(60_000).unwrap();
    input[moov.start as usize..moov.end as usize]
        .copy_from_slice(&encode_box(FourCC::MOOV, &movie).unwrap());
    // End = 3 / 60000 = 50000 ns. Truncating 2 and 1 independently
    // gives 49999 ns, turning the fifth target tick into the fourth.
    let mut demux = Mp4Demuxer::open(Cursor::new(input), Default::default()).unwrap();
    let frames: Vec<_> = std::iter::from_fn(|| demux.next_frame().unwrap()).collect();
    for fragmented in [false, true] {
        assert_eq!(
            sample_clocks(&encoded(Av02, fragmented, &frames)),
            [(0, 0, 3), (3, 3, 2)]
        );
    }
}

#[test]
fn successor_wins_before_a_cut_and_the_tail_rounds_against_the_track_origin() {
    let mut frames = av2_frames();
    duration(&mut frames[1], 100_000_000);
    // 1.5 ticks from 3600 rounds to 3602. Its 1.5 tick duration
    // ends at 3603, so the last delta is one tick, not two.
    frames[3].set_decode_timestamp_ns(STEP + 16_668);
    duration(&mut frames[3], 16_668);
    for fragmented in [false, true] {
        let output = encoded(Av02, fragmented, &frames);
        assert_eq!(
            sample_clocks(&output),
            [(0, 0, 3600), (3600, 7200, 2), (3602, 3600, 1)]
        );
        duration(&mut frames[3], 1);
        assert_eq!(sample_clocks(&encoded(Av02, fragmented, &frames))[2].2, 1);
        duration(&mut frames[3], 16_668);
        let mut single = av2_frames();
        duration(&mut single[1], 0);
        assert_eq!(
            sample_clocks(&encoded(Av02, fragmented, &single[..2])),
            [(0, 0, 3000)]
        );
    }
}

#[test]
fn a_timer_committed_tail_rejects_overlap_without_consuming_the_retried_tu() {
    let mut frames = av2_frames();
    duration(&mut frames[1], 100_000_000);
    let mut mux = Fmp4StreamMuxEngine::new_cmaf(Fmp4StreamMuxConfig {
        expect_audio: false,
        ..Default::default()
    })
    .unwrap();
    let mut output = Vec::new();
    for frame in &frames[..2] {
        output.extend(mux.push_frame(frame).unwrap().unwrap_or_default());
    }
    output.extend(mux.poll_timeout().unwrap().unwrap());
    assert_eq!(sample_clocks(&output), [(0, 0, 9000)]);
    assert!(mux.push_frame(&frames[2]).is_err());
    frames[2].set_decode_timestamp_ns(100_000_000);
    frames[2].set_presentation_timestamp_ns(140_000_000);
    for invalid in [u64::MAX, ns(u64::from(u32::MAX) + 1)] {
        let mut bad = frames[2].clone();
        duration(&mut bad, invalid);
        assert!(mux.push_frame(&bad).is_err());
    }
    frames[3].set_decode_timestamp_ns(140_000_000);
    frames[3].set_presentation_timestamp_ns(100_000_000);
    duration(&mut frames[3], 10_000_000);
    for frame in &frames[2..] {
        output.extend(mux.push_frame(frame).unwrap().unwrap_or_default());
    }
    output.extend(mux.finish_eof().unwrap().unwrap());
    assert!(mux.finish_eof().unwrap().is_none());
    assert_eq!(
        sample_clocks(&output),
        [(0, 0, 9000), (9000, 12600, 3600), (12600, 9000, 900)]
    );
    assert_eq!(
        annex_b::extract(&output),
        [&IVF[44..286], &IVF[298..530], &IVF[530..551]]
    );
}

#[test]
fn av2_trun_limits_use_the_quantized_endpoints_before_accepting_a_sample() {
    let key = parse_gray(&IVF[44..286]);
    let neg = ns(1u64 << 31) + STEP;
    let pos = ns(u64::from(u32::MAX)) + STEP;
    // Directly rounding the difference reverses both verdicts in each row.
    for (bad, good, expected) in [
        (
            (neg + 6000, STEP + 12000),
            (neg + 1000, STEP + 6000),
            i64::from(i32::MIN) + 1,
        ),
        (
            (STEP + 1000, pos + 6000),
            (STEP + 6000, pos + 12000),
            i64::from(u32::MAX),
        ),
    ] {
        let mut wire = Vec::new();
        let mut mux = Fmp4Muxer::new(&mut wire, Default::default());
        mux.write_frame(&configuration(&key)).unwrap();
        mux.write_frame(&video(key.clone(), 0, 0)).unwrap();
        assert!(matches!(
            mux.write_frame(&video(key.clone(), bad.0, bad.1)),
            Err(Mp4AdapterError::InvalidFragment(_))
        ));
        mux.write_frame(&video(key.clone(), good.0, good.1))
            .unwrap();
        assert_eq!(mux.finish().unwrap().video_frames, 2);
        let (_, raw) = extract_top_level_boxes(&wire)
            .into_iter()
            .rfind(|(kind, _)| *kind == FourCC::MOOF)
            .unwrap();
        let moof = MovieFragmentBox::decode_exact(raw).unwrap();
        let run = &moof.trafs[0].truns[0];
        assert_eq!(run.full_header.version, u8::from(expected < 0));
        assert_eq!(run.samples[0].composition_time_offset, Some(expected));
    }
}

#[test]
fn av2_trun_split_uses_the_same_signed_boundary_as_the_encoded_offsets() {
    let upper = ns(i32::MAX as u64);
    let mut frames = av2_frames();
    for (phase, offset, count) in [(1000, 6000, 2), (6000, 12000, 1)] {
        frames[2].set_decode_timestamp_ns(STEP + phase);
        frames[2].set_presentation_timestamp_ns(STEP + upper + offset);
        let mut mux = Fmp4Muxer::new(Vec::new(), Default::default());
        for frame in &frames {
            mux.write_frame(frame).unwrap();
        }
        assert_eq!(mux.finish().unwrap().fragments_written, count);
    }
}

#[test]
fn an_earlier_audio_origin_cannot_turn_an_av2_output_into_a_trun_marker() {
    let key = parse_gray(&IVF[44..286]);
    let dts = ns(1u64 << 31) + STEP;
    let mut mux = Fmp4StreamMuxEngine::new(Default::default()).unwrap();
    for frame in [
        configuration(&key),
        video(key, dts, STEP + 5600),
        aac_config(),
        aac_frame(dts - 6000, ChannelLayout::Stereo),
    ] {
        assert!(mux.push_frame(&frame).unwrap().is_none());
    }
    assert!(matches!(
        mux.poll_timeout(),
        Err(Mp4AdapterError::InvalidFragment(_))
    ));
    assert_eq!(mux.pending_samples(), 2);
    assert!(!mux.init_emitted());
}

#[test]
fn an_earlier_audio_origin_can_require_two_av2_trun_versions_after_buffering() {
    let mut frames = av2_frames();
    // At the first video DTS the second offset fits signed 32 bits.
    // At the audio origin it increases by one while the third stays negative.
    frames[1].set_decode_timestamp_ns(6000);
    frames[1].set_presentation_timestamp_ns(6000);
    frames[2].set_decode_timestamp_ns(STEP + 1000);
    frames[2].set_presentation_timestamp_ns(STEP + ns(i32::MAX as u64) + 6000);
    let mut wire = Vec::new();
    let mut mux = Fmp4Muxer::new(&mut wire, Default::default());
    mux.write_frame(&aac_config()).unwrap();
    for frame in &frames {
        mux.write_frame(frame).unwrap();
    }
    mux.write_frame(&aac_frame(0, ChannelLayout::Stereo))
        .unwrap();
    let stats = mux.finish().unwrap();
    assert_eq!(stats.fragments_written, 2);
    assert_eq!(
        sample_clocks(&wire),
        [
            (1, 1, 3599),
            (3600, (1i128 << 31) + 3600, 3600),
            (7200, 3600, 3600)
        ]
    );
}

#[test]
fn av2_edit_preserves_the_first_pts_when_audio_precedes_the_first_video_dts() {
    let key = parse_gray(&IVF[44..286]);
    let mut wire = Vec::new();
    let mut mux = Fmp4Muxer::new(&mut wire, Default::default());
    for frame in [
        configuration(&key),
        aac_config(),
        video(key, 12000, 0),
        aac_frame(6000, ChannelLayout::Stereo),
    ] {
        mux.write_frame(&frame).unwrap();
    }
    mux.finish().unwrap();
    let (_, raw) = extract_top_level_boxes(&wire)
        .into_iter()
        .find(|(kind, _)| *kind == FourCC::MOOF)
        .unwrap();
    let moof = MovieFragmentBox::decode_exact(raw).unwrap();
    let video = &moof.trafs[0];
    // Relative to audio these are +0.54 and -0.54 ticks. The first
    // presentation must be at zero after the track-local decode lead.
    assert_eq!(video.tfdt.as_ref().unwrap().base_media_decode_time, 2);
    assert_eq!(video.truns[0].samples[0].composition_time_offset, Some(-2));
}
