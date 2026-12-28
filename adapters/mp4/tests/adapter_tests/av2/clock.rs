//! AV2-ISOBMFF §2.1. The output belongs to this TU, even if it refers to
//! an earlier picture or its display will be triggered by another sample.

use super::*;
use codec_av2::assembly::Av2Output;
use mp4_adapter::{
    demux::{Av2AnnexBExtractor, SampleInterpreter},
    mux::{Av2RemuxClock, Av2RemuxEntry},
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
        mux.write_frame(&header)?;
        for &(dts, pts) in points {
            let (dts, pts) = (ns(dts + 1), ns((pts + 1) as u64));
            clock.push(&header, dts, pts)?;
            mux.write_frame(&video(unit.clone(), dts, pts))?;
        }
        let written = mux.finish();
        assert_eq!(clock.finish().is_ok(), written.is_ok(), "{points:?}");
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
