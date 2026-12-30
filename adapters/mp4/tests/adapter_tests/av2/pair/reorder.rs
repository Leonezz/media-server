//! The two AVM planes have different reconstruction and output schedules.
//! Ranges exclude IVF framing and temporal delimiters. CTS values are in
//! presentation order, as independently established by the AVM decoder.

use super::*;
use mp4_adapter::{
    mux::{VideoClipTiming, VideoPresentation},
    timeline::{VideoEdit, index_track_samples},
    track::{Av2PairTimeline, Av2PlaneMatch, Av2PlaneTime, validate_av2_sample_clock},
};
use mp4_formats::boxes::CttsEntries;

const MASK: &[u8] = include_bytes!("../../../../../../codec/av2/tests/data/avm-alpha-128.obu");
const OVERLAY: &[u8] = include_bytes!("../../../../../../codec/av2/tests/data/avm-overlay.ivf");
const MASK_OVERLAY: &[u8] =
    include_bytes!("../../../../../../codec/av2/tests/data/avm-alpha-overlay.obu");

// Same AVM monochrome source as MASK_OVERLAY, with monotonic output
// disabled. The final decoded frame (POC 10) releases POC 11.
const REORDER_MASK: &[u8] =
    include_bytes!("../../../../../../codec/av2/tests/data/avm-alpha-reordered.obu");
const REORDER_LIMITS: [usize; 13] = [0, 55, 763, 778, 792, 804, 816, 828, 842, 856, 868, 877, 889];

struct Source {
    colour_entry: Av2RemuxEntry,
    alpha_entry: Av2AlphaEntry,
    header: MediaFrame,
    samples: Vec<(&'static [u8], &'static [u8], u64)>,
}

impl Source {
    fn new(
        colour: &'static [u8],
        alpha: &'static [u8],
        ranges: &[(usize, usize, usize, usize, u64)],
    ) -> Self {
        let samples: Vec<_> = ranges
            .iter()
            .map(|&(c, end, a, stop, pts)| (&colour[c..end], &alpha[a..stop], pts))
            .collect();
        let mut body = VisualSampleEntryHeader::new(128, 96)
            .encode_to_vec()
            .unwrap();
        body.extend(encode_raw_box(FourCC::PIXI, &[0, 0, 0, 1, 1, 8, 0xa0]).unwrap());
        body.extend(encode_raw_box(FourCC::AU2C, &[1, 15]).unwrap());
        let unit = Av2TemporalAssembler::default()
            .assemble_external_unit(0, Av2ObuStream::decode_exact(samples[0].0).unwrap().obus)
            .unwrap();
        Self {
            colour_entry: Av2RemuxEntry::decode_exact(remux::source(Au02, false), 1).unwrap(),
            alpha_entry: Av2AlphaEntry::decode_exact(
                encode_raw_box(FourCC::AU02, &body).unwrap(),
                1,
            )
            .unwrap(),
            header: configuration(&unit),
            samples,
        }
    }

    fn svt() -> Self {
        Self::new(
            IVF,
            MASK,
            &[
                (46, 286, 2, 55, 0),
                (300, 530, 57, 74, 2),
                (532, 551, 76, 93, 1),
            ],
        )
    }

    fn avm() -> Self {
        // Colour TU 0 includes a hidden key. Alpha TU 1 has three hidden
        // pictures before its immediate frame. TUs 2, 5, 8 and 11 are SEFs.
        Self::new(
            OVERLAY,
            MASK_OVERLAY,
            &[
                (46, 343, 2, 55, 0),
                (357, 449, 57, 798, 11),
                (451, 508, 800, 803, 5),
                (510, 573, 805, 815, 2),
                (575, 604, 817, 827, 1),
                (618, 631, 829, 832, 3),
                (645, 689, 834, 858, 4),
                (703, 734, 860, 870, 8),
                (736, 765, 872, 875, 6),
                (779, 806, 877, 884, 7),
                (820, 860, 886, 896, 9),
                (874, 905, 898, 901, 10),
            ],
        )
    }

    fn pair(&self, index: usize) -> Av2PairSample<'_> {
        let (c, a, composition) = self.samples[index];
        let i = index as u64;
        let sample = |payload, pts: u64, step: u32| RemuxSample {
            sap_groups: None,
            visual_groups: None,
            payload: Bytes::from_static(payload),
            clock: SampleClock {
                timescale: NonZeroU32::new(25 * step).unwrap(),
                dts: i * u64::from(step),
                composition_offset: (pts as i64 - i as i64) * i64::from(step),
                duration: step,
            },
            dts_ns: i * STEP,
            pts_ns: pts * STEP,
            is_sync: index == 0,
            presentation: None,
        };
        Av2PairSample {
            colour_entry: &self.colour_entry,
            alpha_entry: &self.alpha_entry,
            colour_config: Some(&self.header),
            colour: sample(c, composition, 40),
            alpha: sample(a, i, 3600),
            end_of_bitstream: false,
        }
    }

    fn key(&self, dts_ns: u64, pts_ns: u64, monotonic_mask: bool) -> Av2PairSample<'_> {
        let mut pair = self.pair(0);
        if !monotonic_mask {
            // Independently encoded AVM key with --monotonic-output-order=0.
            // Only this sequence header bit differs from MASK's first TU.
            let mut mask = pair.alpha.payload.to_vec();
            mask[5] = 0x06;
            pair.alpha.payload = mask.into();
        }
        for sample in [&mut pair.colour, &mut pair.alpha] {
            sample.clock = SampleClock {
                timescale: NonZeroU32::new(1_000_000_000).unwrap(),
                dts: dts_ns,
                composition_offset: pts_ns as i64 - dts_ns as i64,
                duration: STEP as u32,
            };
            sample.dts_ns = dts_ns;
            sample.pts_ns = pts_ns;
        }
        pair
    }

    fn delayed(&self, index: usize) -> Av2PairSample<'_> {
        let mut p = self.pair(index);
        p.alpha.payload =
            Bytes::from_static(&REORDER_MASK[REORDER_LIMITS[index] + 2..REORDER_LIMITS[index + 1]]);
        p.alpha.clock = p.colour.clock;
        p.alpha.pts_ns = p.colour.pts_ns;
        p
    }

    fn variable(&self, index: usize) -> Av2PairSample<'_> {
        let mut pair = self.pair(index);
        let dts = [0, 40, 105][index];
        let pts = [0, 105, 40][index];
        for (sample, cts) in [(&mut pair.colour, pts), (&mut pair.alpha, dts)] {
            sample.clock = SampleClock {
                timescale: NonZeroU32::new(1_000).unwrap(),
                dts,
                composition_offset: cts as i64 - dts as i64,
                duration: [40, 65, 20][index],
            };
            sample.dts_ns = dts * 1_000_000;
            sample.pts_ns = cts * 1_000_000;
        }
        pair
    }
}

fn pair_movie<'a>(
    count: usize,
    sample: impl Fn(usize) -> Av2PairSample<'a>,
    edit: Option<VideoPresentation>,
) -> MovieBox {
    let mut preview = Av2PairValidator::default();
    let mut out = Cursor::new(Vec::new());
    let mut mux = Mp4Muxer::new(&mut out);
    if let Some(edit) = edit {
        mux = mux.with_video_presentation(edit);
    }
    for i in 0..count {
        preview.validate(sample(i)).unwrap();
        mux.write_av2_pair(sample(i)).unwrap();
    }
    preview.finish_with_presentation(edit).unwrap();
    mux.finish().unwrap();
    init(&out.into_inner()).1
}

fn clip(movie: &MovieBox, count: usize) -> VideoPresentation {
    let track = &movie.tracks[0];
    let samples = index_track_samples(track, movie.mvhd.timescale).unwrap();
    let mut edit = VideoEdit::from_track(movie, track).unwrap().unwrap();
    edit.bind_samples(&samples).unwrap();
    let mut timing = VideoClipTiming::new(0);
    for sample in &samples[..count] {
        let clock = sample.clock;
        let ns = |ticks| {
            u64::try_from(mp4_adapter::timeline::ticks_to_ns(ticks, clock.timescale)).unwrap()
        };
        timing
            .push(clock, ns(i128::from(clock.dts)), ns(clock.pts()))
            .unwrap();
    }
    timing.finish(&edit, None).unwrap()
}

#[test]
fn reordered_vfr_uses_the_delta_of_the_plane_that_presents_last() {
    let source = Source::svt();
    let movie = pair_movie(3, |i| source.variable(i), None);
    for track in &movie.tracks {
        assert!(track.edts.is_none());
        assert_eq!(track.mdia.mdhd.duration, 11_250);
        assert_eq!(
            track
                .mdia
                .minf
                .stbl
                .stts
                .entries
                .iter()
                .map(|e| e.sample_delta)
                .collect::<Vec<_>>(),
            [3600, 5850, 1800]
        );
    }
}

#[test]
fn half_tick_terminals_are_scaled_from_the_full_source_interval_once() {
    let source = Source::svt();
    let make = |i| {
        let ns = i as u64 * 3_000_000_000 / 180_000;
        let mut p = source.key(ns, ns, true);
        for s in [&mut p.colour, &mut p.alpha] {
            s.clock = SampleClock {
                timescale: NonZeroU32::new(180_000).unwrap(),
                dts: 3 * i as u64,
                composition_offset: 0,
                duration: 3,
            };
        }
        p
    };
    // One picture spans 1.5 ticks, two span exactly 3. Neither flooring
    // through nanoseconds nor summing rounded deltas preserves both ends.
    for (count, end) in [(1, 2), (2, 3), (3, 5)] {
        let movie = pair_movie(count, make, None);
        for t in &movie.tracks {
            assert_eq!(t.mdia.mdhd.duration, end);
            let samples = index_track_samples(t, movie.mvhd.timescale).unwrap();
            let last = samples.last().unwrap().clock;
            assert_eq!(last.dts + u64::from(last.duration), end);
        }
    }
}

#[test]
fn source_composition_end_controls_both_terminal_deltas_and_an_edit_can_end_mid_picture() {
    let source = Source::svt();
    let make = |i| source.variable(i);
    let mut original = pair_movie(
        3,
        make,
        Some(VideoPresentation::try_new(10_000_000, 100_000_000).unwrap()),
    );
    // The final colour sample presents second. Its decode duration says
    // nothing about the last displayed picture, whose end is known here.
    original.tracks[0].mdia.mdhd.duration = 11_700;
    let remuxed = pair_movie(3, make, Some(clip(&original, 3)));
    for track in &remuxed.tracks {
        assert_eq!(track.tkhd.duration, 100);
        assert_eq!(track.mdia.mdhd.duration, 11_700);
        assert_eq!(
            track
                .mdia
                .minf
                .stbl
                .stts
                .entries
                .last()
                .unwrap()
                .sample_delta,
            2250
        );
        assert_eq!(track.edts, original.tracks[0].edts);
    }
    // A prefix ending after just the first key keeps its next CTS bound
    // from the uncut source, then the edit removes the first ten ms.
    let cut = pair_movie(1, make, Some(clip(&original, 1)));
    for t in &cut.tracks {
        assert_eq!(t.mdia.mdhd.duration, 3600);
        assert_eq!(t.tkhd.duration, 30);
    }
    let mut preview = Av2PairValidator::default();
    for i in 0..3 {
        preview.validate(make(i)).unwrap();
    }
    assert!(
        preview
            .finish_with_presentation(Some(VideoPresentation::try_new(0, 126_000_000).unwrap()))
            .is_err()
    );
}

#[test]
fn reordered_colour_and_hidden_alpha_keep_each_physical_sample_and_its_own_cts() {
    for source in [Source::svt(), Source::avm()] {
        let mut preview = Av2PairValidator::default();
        let mut out = Cursor::new(Vec::new());
        let mut mux = Mp4Muxer::new(&mut out);
        for i in 0..source.samples.len() {
            preview.validate(source.pair(i)).unwrap();
            mux.write_av2_pair(source.pair(i)).unwrap();
        }
        preview.finish_with_presentation(None).unwrap();
        assert_eq!(
            mux.finish().unwrap().video_frames as usize,
            source.samples.len()
        );
        let wire = out.into_inner();
        let (_, m) = init(&wire);
        let [colour, alpha] = &m.tracks[..] else {
            panic!()
        };
        assert_eq!(colour.mdia.mdhd, alpha.mdia.mdhd);
        assert_eq!(
            colour.mdia.mdhd.duration,
            3600 * source.samples.len() as u64
        );
        assert_eq!(colour.edts, alpha.edts);
        assert!(alpha.mdia.minf.stbl.ctts.is_none());
        let CttsEntries::V1(entries) = &colour.mdia.minf.stbl.ctts.as_ref().unwrap().entries else {
            panic!("expected signed composition offsets");
        };
        let offsets: Vec<_> = entries
            .iter()
            .flat_map(|e| std::iter::repeat_n(e.sample_offset, e.sample_count as usize))
            .collect();
        assert_eq!(offsets.len(), source.samples.len());
        for (i, &(c, a, pts)) in source.samples.iter().enumerate() {
            assert_eq!(offsets[i], 3600 * (pts as i32 - i as i32));
            for (track, payload) in [(colour, c), (alpha, a)] {
                let table = &track.mdia.minf.stbl;
                let start = table.stco.offsets[i] as usize;
                let len = table.stsz.size_at(i).unwrap() as usize;
                assert_eq!(&wire[start..start + len], payload);
            }
        }
    }
}

#[test]
fn incomplete_implicit_tail_is_never_flushed_at_a_clip_boundary() {
    let f = Source::svt();
    let mut preview = Av2PairValidator::default();
    assert!(preview.finish_with_presentation(None).is_err());
    let mut out = Cursor::new(Vec::new());
    let mut mux = Mp4Muxer::new(&mut out);
    for i in 0..2 {
        preview.validate(f.pair(i)).unwrap();
        mux.write_av2_pair(f.pair(i)).unwrap();
    }
    assert!(preview.finish_with_presentation(None).is_err());
    let edit = clip(&pair_movie(3, |i| f.variable(i), None), 3);
    assert!(preview.finish_with_presentation(Some(edit)).is_err());
    assert!(mux.finish().is_err());
    let wire = out.into_inner();
    assert!(!wire.windows(4).any(|b| b == b"moov"));
    preview.validate(f.pair(2)).unwrap();
    preview.finish_with_presentation(None).unwrap();
}

#[test]
fn only_a_declared_bitstream_end_can_pair_the_implicit_tail() {
    let f = Source::svt();
    let mut preview = Av2PairValidator::default();
    let mut out = Cursor::new(Vec::new());
    let mut mux = Mp4Muxer::new(&mut out);
    preview.validate(f.pair(0)).unwrap();
    mux.write_av2_pair(f.pair(0)).unwrap();
    let last = |aligned| {
        let mut p = f.pair(1);
        p.end_of_bitstream = true;
        if aligned {
            p.colour.clock.composition_offset = 0;
            p.colour.pts_ns = STEP;
        }
        p
    };
    // In the original three-sample recording the deferred colour is
    // presented at 80 ms, so it cannot pair with the mask at 40 ms.
    assert!(preview.validate(last(false)).is_err());
    assert!(mux.write_av2_pair(last(false)).is_err());
    preview.validate(last(true)).unwrap();
    mux.write_av2_pair(last(true)).unwrap();
    assert!(preview.validate(f.pair(2)).is_err());
    assert!(mux.write_av2_pair(f.pair(2)).is_err());
    preview.finish_with_presentation(None).unwrap();
    mux.finish().unwrap();
    let movie = init(&out.into_inner()).1;
    for track in &movie.tracks {
        let samples = index_track_samples(track, movie.mvhd.timescale).unwrap();
        assert_eq!(samples.len(), 2);
        assert_eq!(samples[1].clock.pts(), 3600);
    }
}

#[test]
fn reordered_visual_properties_are_checked_on_release_and_written_in_decode_order() {
    use super::super::visual::group;
    use mp4_adapter::inventory::VisualGroupDefaults;

    let source = Source::svt();
    let ratio = group(FourCC::PASR);
    let crop = group(FourCC::CASG);
    let mut validator = Av2PairValidator::default();
    let mut out = Cursor::new(Vec::new());
    let mut mux = Mp4Muxer::new(&mut out);
    let submit = |index: usize, valid| {
        let mut pair = source.pair(index);
        // The second colour sample is released *after* the third one.
        match index {
            1 => {
                pair.colour.visual_groups = Some(ratio.clone());
                pair.alpha.visual_groups = Some(crop.clone());
            }
            2 => {
                pair.colour.visual_groups = Some(crop.clone());
                pair.alpha.visual_groups = Some(if valid { ratio.clone() } else { crop.clone() });
            }
            _ => {}
        }
        pair
    };
    for (i, valid) in [(0, true), (1, true), (2, false), (2, true)] {
        let check = validator.validate(submit(i, valid));
        let written = mux.write_av2_pair(submit(i, valid));
        for result in [check, written] {
            if valid {
                result.unwrap();
            } else {
                let error = result.unwrap_err().to_string();
                assert!(
                    error.contains("pasr") && error.contains("DTS 40"),
                    "{error}"
                );
            }
        }
    }
    validator.finish_with_presentation(None).unwrap();
    assert_eq!(mux.finish().unwrap().video_frames, 3);
    let movie = init(out.get_ref()).1;
    assert_eq!(movie.tracks.len(), 2);
    for (i, track) in movie.tracks.iter().enumerate() {
        let table = &track.mdia.minf.stbl;
        assert_eq!(table.sgpd.len(), 2);
        let mut groups = VisualGroupDefaults::new(table).samples(table);
        assert!(groups.next_sample().is_none());
        let mut expected = [ratio.clone(), crop.clone()];
        if i == 1 {
            expected.reverse();
        }
        for g in expected {
            assert_eq!(groups.next_sample().unwrap(), g);
        }
    }
}

#[test]
fn a_delayed_mismatch_rolls_back_both_reference_banks_and_output_queues() {
    let f = Source::svt();
    let mut preview = Av2PairValidator::default();
    let mut out = Cursor::new(Vec::new());
    let mut mux = Mp4Muxer::new(&mut out);
    for i in 0..2 {
        preview.validate(f.pair(i)).unwrap();
        mux.write_av2_pair(f.pair(i)).unwrap();
    }
    for source_clock in [true, false] {
        let bad = || {
            let mut p = f.pair(2);
            if source_clock {
                p.colour.clock.composition_offset += 1;
            } else {
                p.colour.pts_ns += 1;
            }
            p
        };
        assert!(preview.validate(bad()).is_err());
        assert!(mux.write_av2_pair(bad()).is_err());
        assert!(preview.finish_with_presentation(None).is_err());
    }
    preview.validate(f.pair(2)).unwrap();
    preview.finish_with_presentation(None).unwrap();
    mux.write_av2_pair(f.pair(2)).unwrap();
    assert_eq!(mux.finish().unwrap().video_frames, 3);
    let (_, m) = init(&out.into_inner());
    assert!(
        m.tracks
            .iter()
            .all(|t| t.mdia.minf.stbl.stsz.sample_count() == 3)
    );
}

#[test]
fn only_a_closed_successor_can_release_an_old_description_before_a_slot_switch() {
    let f = Source::svt();
    let other = Av2RemuxEntry::decode_exact(remux::source(Au02, false), 2).unwrap();
    let mut preview = Av2PairValidator::default();
    preview.validate(f.pair(0)).unwrap();
    let mut pending = f.pair(1);
    pending.colour.clock.composition_offset = 0;
    pending.colour.pts_ns = STEP;
    preview.validate(pending).unwrap();
    let mut bad = f.pair(2);
    bad.colour_entry = &other;
    assert!(preview.validate(bad).is_err());
    assert!(preview.finish_with_presentation(None).is_err());
    let mut successor = f.pair(2);
    successor.colour_entry = &other;
    successor.colour.payload = f.pair(0).colour.payload;
    successor.colour.is_sync = true;
    successor.colour.clock.composition_offset = 0;
    successor.colour.pts_ns = STEP * 2;
    preview.validate(successor).unwrap();
    preview.finish_with_presentation(None).unwrap();
}

#[test]
fn sef_requires_the_original_hidden_producer() {
    let f = Source::avm();
    let mut preview = Av2PairValidator::default();
    preview.validate(f.pair(0)).unwrap();
    let mut missing = f.pair(1);
    missing.alpha.payload = f.pair(2).alpha.payload;
    assert!(preview.validate(missing).is_err());
    for i in 1..f.samples.len() {
        preview.validate(f.pair(i)).unwrap();
    }
    preview.finish_with_presentation(None).unwrap();
}

#[test]
fn output_mode_checks_the_source_ticks_before_retiming() {
    let mono = parse_gray(&MASK[..55]);
    let reordered = parse_gray(&IVF[44..286]);
    let f = Source::svt();
    let mut clock = f.pair(0).alpha.clock;
    validate_av2_sample_clock(&mono, clock).unwrap();
    for delta in [-1, 1] {
        clock.composition_offset = delta;
        validate_av2_sample_clock(&reordered, clock).unwrap();
        let err = validate_av2_sample_clock(&mono, clock).unwrap_err();
        assert!(err.to_string().contains("monotonic"));
        let mut bad = f.pair(0);
        bad.alpha.clock = clock;
        assert!(Av2PairValidator::default().validate(bad).is_err());
    }
    clock.composition_offset = i64::from(i32::MIN);
    for unit in [&mono, &reordered] {
        let err = validate_av2_sample_clock(unit, clock).unwrap_err();
        assert!(err.to_string().contains("non-output"));
    }
    // Both planes must respect their own output modes, even if applying
    // the same illegal shift would keep the two timestamps equal.
    let f = Fixture::new(Au02, Av02);
    for raw in [false, true] {
        let mut p = f.sample(0, 40);
        p.colour.pts_ns += 5_000_000;
        p.alpha.pts_ns += 5_000_000;
        if raw {
            p.colour.clock.composition_offset = 5;
            p.alpha.clock.composition_offset = 450;
        }
        assert!(Av2PairValidator::default().validate(p).is_err());
    }
}

fn time(id: u64, pts: u64) -> Av2PlaneTime<u64> {
    Av2PlaneTime {
        id,
        clock: SampleClock {
            timescale: NonZeroU32::new(1_000_000_000).unwrap(),
            dts: id,
            composition_offset: pts as i64 - id as i64,
            duration: 1,
        },
        dts_ns: id,
        pts_ns: pts,
        dimensions: (128, 96),
        aspect: (1, 1),
        visual_groups: None,
    }
}

#[test]
fn source_pairing_is_exact_and_does_not_assume_the_writer_timescale() {
    let mut timeline = Av2PairTimeline::default();
    let matched = |colour, alpha| Av2PlaneMatch {
        colour,
        alpha,
        visual_issue: None,
    };
    assert_eq!(
        timeline.push(time(0, 0), time(0, 0), [0], [0]).unwrap(),
        [matched(0, 0)]
    );
    assert!(
        timeline
            .push(time(1, 2), time(1, 1), [], [1])
            .unwrap()
            .is_empty()
    );
    for bad in [vec![2, 1, 1], vec![1, 2], vec![0], vec![3]] {
        assert!(timeline.push(time(2, 1), time(2, 2), bad, [2]).is_err());
    }
    let mut mismatch = time(2, 1);
    mismatch.clock.composition_offset = 0;
    assert!(timeline.push(mismatch, time(2, 2), [2, 1], [2]).is_err());
    assert!(timeline.finish().is_err());
    assert_eq!(
        timeline.push(time(2, 1), time(2, 2), [2, 1], [2]).unwrap(),
        [matched(2, 1), matched(1, 2)]
    );
    timeline.finish().unwrap();

    let f = Fixture::new(Au02, Av02);
    let narrow = |id| {
        let mut p = f.sample(0, 40);
        for sample in [&mut p.colour, &mut p.alpha] {
            sample.clock = time(id, id).clock;
            sample.dts_ns = id;
            sample.pts_ns = id;
        }
        p
    };
    let mut preview = Av2PairValidator::default();
    preview.validate(narrow(0)).unwrap();
    assert!(preview.validate(narrow(1)).is_err());
}

#[test]
fn projected_presentations_must_remain_distinct_even_with_well_spaced_dts() {
    let source = Source::svt();
    let mut preview = Av2PairValidator::default();
    preview.validate(source.key(0, 0, false)).unwrap();
    assert!(preview.validate(source.key(STEP, 1, false)).is_err());
    preview.validate(source.key(STEP, STEP, false)).unwrap();
    preview.finish_with_presentation(None).unwrap();
}

#[test]
fn negative_nanosecond_offsets_do_not_alias_the_ctts_sentinel() {
    let source = Source::svt();
    let mut key = source.key(1 << 31, 0, false);
    for sample in [&mut key.colour, &mut key.alpha] {
        sample.clock = SampleClock {
            timescale: NonZeroU32::new(1_953_125).unwrap(),
            dts: 4_194_304,
            composition_offset: -4_194_304,
            duration: 78_125,
        };
    }
    let mut preview = Av2PairValidator::default();
    preview.validate(key).unwrap();
    preview.finish_with_presentation(None).unwrap();
}

#[test]
fn avoiding_a_negative_track_origin_must_not_shift_later_monotonic_samples() {
    let source = Source::svt();
    let mut preview = Av2PairValidator::default();
    preview.validate(source.key(STEP, 0, false)).unwrap();
    let error = preview
        .validate(source.key(2 * STEP, 2 * STEP, true))
        .unwrap_err();
    assert!(error.to_string().contains("monotonic"));
    preview
        .validate(source.key(2 * STEP, 2 * STEP, false))
        .unwrap();
    preview.finish_with_presentation(None).unwrap();
}

#[test]
fn source_offsets_can_overflow_ctts_after_rescaling_to_the_file_clock() {
    let source = Source::svt();
    let bad = || {
        let mut key = source.key(0, 50_000_000_000_000, false);
        for sample in [&mut key.colour, &mut key.alpha] {
            sample.clock = SampleClock {
                timescale: NonZeroU32::new(1000).unwrap(),
                dts: 0,
                composition_offset: 50_000_000,
                duration: 40,
            };
        }
        key
    };
    let mut preview = Av2PairValidator::default();
    preview.validate(bad()).unwrap();
    assert!(
        preview
            .finish_with_presentation(None)
            .unwrap_err()
            .to_string()
            .contains("ctts")
    );
    let mut out = Cursor::new(Vec::new());
    let mut mux = Mp4Muxer::new(&mut out);
    mux.write_av2_pair(bad()).unwrap();
    assert!(mux.finish().is_err());
    assert!(!out.into_inner().windows(4).any(|w| w == b"moov"));
}

#[test]
fn paired_tracks_copy_only_the_shared_display_transform() {
    use mp4_adapter::track::Av2PairLayout;
    use mp4_formats::boxes::{TrackHeaderBox, TrackHeaderFlags};
    let f = Fixture::new(Au02, Av02);
    for ratio in [false, true] {
        let mut source = TrackHeaderBox::default_video(73, 128, 64, 8000);
        source.width_fixed += 0x1234;
        source.height_fixed += 0x5678;
        source.matrix = [0, -(1 << 16), 0, 1 << 16, 0, 0, 0, 128 << 16, 1 << 30];
        source.full_header.flags = if ratio {
            TrackHeaderFlags::SIZE_IS_ASPECT_RATIO
        } else {
            0
        };
        let layout = Av2PairLayout::from(&source);
        let mut out = Cursor::new(Vec::new());
        let mut mux = Mp4Muxer::new(&mut out).with_av2_pair_layout(layout);
        mux.write_av2_pair(f.sample(0, 40)).unwrap();
        mux.finish().unwrap();
        let (_, m) = init(&out.into_inner());
        assert_eq!(m.tracks.len(), 2);
        for (index, t) in m.tracks.iter().enumerate() {
            assert_eq!(Av2PairLayout::from(&t.tkhd), layout);
            assert_eq!(t.tkhd.matrix, source.matrix);
            assert_eq!(t.tkhd.width_fixed, source.width_fixed);
            assert_eq!(t.tkhd.height_fixed, source.height_fixed);
            assert_eq!(
                t.tkhd.full_header.flags & TrackHeaderFlags::SIZE_IS_ASPECT_RATIO,
                source.full_header.flags
            );
            assert!(t.tkhd.is_enabled());
            assert_eq!(t.tkhd.track_id, index as u32 + 1);
            assert_ne!(t.tkhd.duration, source.duration);
        }
    }
}

#[test]
fn two_reordered_tracks_keep_their_proven_fixed_cadence() {
    let src = Source::avm();
    let movie = pair_movie(12, |i| src.delayed(i), None);
    let [c, a] = &movie.tracks[..] else { panic!() };
    assert_eq!(c.mdia.mdhd.duration, 43200);
    assert_eq!(a.mdia.mdhd, c.mdia.mdhd);
    assert_eq!(a.mdia.minf.stbl.stts, c.mdia.minf.stbl.stts);
    assert_eq!(a.mdia.minf.stbl.ctts, c.mdia.minf.stbl.ctts);
}

#[test]
fn a_reordered_mask_does_not_extend_the_colour_track() {
    let keys = Source::svt();
    let src = Source::avm();
    let make = |i| {
        let dts = i as u64 * STEP;
        let mut p = keys.key(dts, dts, true);
        p.alpha_entry = &src.alpha_entry;
        p.alpha = src.delayed(i).alpha;
        if i == 11 {
            p.colour.clock.duration = 20_000_000;
            p.alpha.clock.duration = 20;
        }
        p
    };
    let mut preview = Av2PairValidator::default();
    for i in 0..11 {
        preview.validate(make(i)).unwrap();
    }
    assert!(preview.finish_with_presentation(None).is_err());
    preview.validate(make(11)).unwrap();
    preview.finish_with_presentation(None).unwrap();
    let movie = pair_movie(12, make, None);
    let [c, a] = &movie.tracks[..] else { panic!() };
    assert!(c.mdia.minf.stbl.ctts.is_none());
    assert!(a.mdia.minf.stbl.ctts.is_some());
    assert_eq!(c.mdia.mdhd.duration, 41_400);
    assert_eq!(c.mdia.mdhd, a.mdia.mdhd);
    assert_eq!(c.mdia.minf.stbl.stts, a.mdia.minf.stbl.stts);
}

#[test]
fn two_reordered_vfr_tails_require_a_proven_end() {
    let src = Source::avm();
    let make = |i| {
        let mut p = src.delayed(i);
        if i == 11 {
            p.colour.clock.duration = 17;
            p.alpha.clock.duration = 17;
        }
        p
    };
    let mut preview = Av2PairValidator::default();
    let mut buffer = Cursor::new(Vec::new());
    let mut mux = Mp4Muxer::new(&mut buffer);
    for i in 0..12 {
        preview.validate(make(i)).unwrap();
        mux.write_av2_pair(make(i)).unwrap();
    }
    assert!(preview.finish_with_presentation(None).is_err());
    assert!(
        preview
            .finish_with_presentation(Some(VideoPresentation::try_new(0, 450_000_000).unwrap()))
            .is_err()
    );
    assert!(mux.finish().is_err());
    assert!(!buffer.into_inner().windows(4).any(|w| w == b"moov"));
    let original = pair_movie(12, |i| src.delayed(i), None);
    let edit = clip(&original, 12);
    preview.finish_with_presentation(Some(edit)).unwrap();
    let movie = pair_movie(12, make, Some(edit));
    for t in &movie.tracks {
        assert_eq!(t.mdia.mdhd.duration, 43_200);
        assert_eq!(
            t.mdia.minf.stbl.stts.entries.last().unwrap().sample_delta,
            1530
        );
    }
}

#[test]
fn uniform_decode_deltas_alone_do_not_establish_a_constant_presentation_cadence() {
    let src = Source::avm();
    let mut preview = Av2PairValidator::default();
    for i in 0..12 {
        let mut p = src.delayed(i);
        if i == 1 {
            for s in [&mut p.colour, &mut p.alpha] {
                s.clock.composition_offset += 1;
                s.pts_ns += 1_000_000;
            }
        }
        preview.validate(p).unwrap();
    }
    assert!(preview.finish_with_presentation(None).is_err());
}
