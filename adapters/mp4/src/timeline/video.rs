//! ISO/IEC 14496-12:2026 §§7.4, 8.6.1 and 8.6.6. Edited presentation
//! is independent of the non-negative clock used to deliver decoder input.
use std::{num::NonZeroU32, sync::Arc};

use media_core::sample::SampleClock;
use mp4_formats::boxes::{EditListBox, MovieBox, TrackBox};

use super::{IndexedSample, MediaEditError, MediaInterval};

#[derive(Clone, Copy)]
enum MovieTimeline {
    Flat,
    Fragments,
    Through(u64),
}

/// A physical video sample can still be required for decoding when no
/// portion of it belongs to the movie presentation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoSampleEdit {
    Visible {
        start_ns: u64,
        /// The last sample can have an unknown composition duration.
        end_ns: Option<u64>,
        /// A boundary cut through this sample. Copying the complete sample
        /// requires a corresponding edit in the destination.
        trimmed: bool,
    },
    Excluded,
    Unsupported(&'static str),
}

impl VideoSampleEdit {
    /// Translate an intact sample's normalized transport time to movie time.
    /// This offset cannot describe a partial or non-presented sample.
    pub fn offset_ns(self, normalized_pts_ns: u64) -> Option<i128> {
        match self {
            Self::Visible {
                start_ns,
                trimmed: false,
                ..
            } => Some(i128::from(start_ns) - i128::from(normalized_pts_ns)),
            _ => None,
        }
    }
}

/// One normal-speed media interval following optional empty edits. Keep both
/// timescales until the sample has been intersected with the exact edit.
#[derive(Clone, Debug)]
pub struct VideoEdit {
    movie_scale: NonZeroU32,
    media_scale: NonZeroU32,
    delay: u64,
    start: u64,
    duration: Option<u64>,
    media_end: Option<u64>,
    composition: Arc<[i128]>,
}

// Keep composition and edit boundaries in their common tick domain up
// to the last operation. Movie and media timescales each fit in u32.
struct DisplayInterval {
    start: i128,
    end: Option<i128>,
    unclipped: i128,
    scale: i128,
    trimmed: bool,
}

impl DisplayInterval {
    fn matches(&self, other: &Self) -> bool {
        // The complete cross-product may need more than 128 bits. Compare
        // seconds separately so each remainder is strictly below 2^64.
        let equal = |a: i128, b: i128| {
            a.div_euclid(self.scale) == b.div_euclid(other.scale)
                && a.rem_euclid(self.scale) as u128 * other.scale as u128
                    == b.rem_euclid(other.scale) as u128 * self.scale as u128
        };
        equal(self.start, other.start)
            && equal(self.unclipped, other.unclipped)
            && self.end.zip(other.end).is_some_and(|(a, b)| equal(a, b))
    }
}

impl VideoEdit {
    /// §8.6.1.1. A signed CTTS marks non-output samples with this offset.
    pub const NON_OUTPUT_OFFSET: i64 = i32::MIN as i64;

    /// The known composition end in media ticks, after binding flat samples.
    /// An indefinite media header (§8.4.2.3) supplies no finite end.
    pub fn media_end(&self) -> Option<u64> {
        self.media_end
    }

    pub fn from_track(movie: &MovieBox, track: &TrackBox) -> Result<Option<Self>, MediaEditError> {
        let mdhd = &track.mdia.mdhd;
        // Zero can denote an empty initialization before movie fragments.
        // It cannot establish the final end of a populated flat track.
        let duration_known = (mdhd.duration != 0 || movie.mvex.is_none())
            && mdhd.duration != u64::MAX
            && !(mdhd.full_header.version == 0 && mdhd.duration == u64::from(u32::MAX));
        let media_end = duration_known.then_some(mdhd.duration);
        let Some(list) = track.edts.as_ref().and_then(|e| e.elst.as_ref()) else {
            // §§7.4, 8.3.2.3 and 8.6.1.4. The default presentation runs
            // from media zero. With CTTS, use the original media clock and
            // the sample's composition end, without rounding through tkhd.
            // The flat STBL does not describe later movie fragments.
            let stbl = &track.mdia.minf.stbl;
            return Ok((movie.mvex.is_none()
                && stbl.ctts.is_some()
                && stbl.stsz.sample_count() != 0)
                .then(|| Self {
                    movie_scale: mdhd.timescale,
                    media_scale: mdhd.timescale,
                    delay: 0,
                    start: 0,
                    duration: None,
                    media_end,
                    composition: Arc::default(),
                }));
        };
        let timeline = match &movie.mvex {
            None => MovieTimeline::Flat,
            Some(extends) => match extends.mehd {
                Some(header) => MovieTimeline::Through(header.fragment_duration),
                None => MovieTimeline::Fragments,
            },
        };
        Self::parse(
            list,
            movie.mvhd.timescale,
            mdhd.timescale,
            media_end,
            timeline,
        )
        .map(Some)
    }

    fn parse(
        list: &EditListBox,
        movie_scale: NonZeroU32,
        media_scale: NonZeroU32,
        media_end: Option<u64>,
        timeline: MovieTimeline,
    ) -> Result<Self, MediaEditError> {
        let MediaInterval {
            delay,
            start,
            duration,
        } = MediaInterval::parse(list, Some((movie_scale, media_scale)))?;
        // §8.6.6.1. A zero-duration final edit may extend through future
        // movie fragments. With mehd the final edit ends at its movie duration.
        let last = list
            .entries
            .last()
            .ok_or(MediaEditError("edit list has no media interval"))?;
        let prior = duration - last.segment_duration;
        let duration = match (timeline, last.segment_duration) {
            (MovieTimeline::Fragments, 0) => None,
            (MovieTimeline::Through(end), _) => {
                // Only the last entry can be adjusted to meet mehd.
                Some(
                    end.checked_sub(delay)
                        .filter(|&ticks| ticks > prior)
                        .ok_or(MediaEditError("video edit has no media time within mehd"))?,
                )
            }
            (MovieTimeline::Flat, 0) => {
                return Err(MediaEditError(
                    "an open video edit requires a fragmented movie",
                ));
            }
            _ => Some(duration),
        };
        // Even for an open tail the boundary after the finite prefix must fit.
        let end = delay + duration.unwrap_or(prior);
        if super::ticks_to_ns(end.into(), movie_scale) > i128::from(u64::MAX) {
            return Err(MediaEditError(
                "video edit exceeds the nanosecond presentation clock",
            ));
        }
        Ok(Self {
            movie_scale,
            media_scale,
            delay,
            start,
            duration,
            media_end,
            composition: Arc::default(),
        })
    }

    /// STTS deltas are decode durations. For reordered samples use the next
    /// composition instant, including when an edit enters a picture in progress.
    pub fn bind_samples(&mut self, samples: &[IndexedSample]) -> Result<(), MediaEditError> {
        if samples.iter().all(|s| s.clock.composition_offset == 0) {
            return Ok(());
        }
        let mut times: Vec<_> = samples
            .iter()
            .filter(|s| s.clock.composition_offset != Self::NON_OUTPUT_OFFSET)
            .map(|s| s.clock.pts())
            .collect();
        times.sort_unstable();
        if times.windows(2).any(|w| w[0] == w[1]) {
            return Err(MediaEditError("duplicate video composition timestamps"));
        }
        // Some encoders put the sum of STTS deltas in mdhd even when
        // CTTS delays every picture. Recover the final interval only if
        // the track confirms a constant cadence in both orders. Allow
        // missing intermediate pictures but require a complete final pair.
        let step = samples[0].clock.duration;
        if let (Some(&[penultimate, last]), Some(end)) = (times.last_chunk(), self.media_end)
            && i128::from(end) <= last
            && last - penultimate == i128::from(step)
            && times.len() == samples.len()
            && step != 0
            && u128::from(step) * samples.len() as u128 == u128::from(end)
            && samples.iter().all(|sample| sample.clock.duration == step)
            && times
                .windows(2)
                .all(|pair| (pair[1] - pair[0]) % i128::from(step) == 0)
        {
            self.media_end = u64::try_from(last + i128::from(step)).ok();
        }
        self.composition = times.into();
        Ok(())
    }

    /// Intersect a physical sample range, in this track's composition ticks,
    /// with the edit before converting to nanoseconds. A stream-copy plan
    /// needs exact boundaries, including the movie clock after empty edits.
    /// Returns (skip from the earliest selected CTS, visible duration).
    pub fn clip_ns(&self, first_cts: i128, end_cts: i128) -> Result<(u64, u64), MediaEditError> {
        let overflow = MediaEditError("video clip exceeds the presentation clock");
        let movie = i128::from(self.movie_scale.get());
        let media = i128::from(self.media_scale.get());
        let first = first_cts.checked_mul(movie).ok_or(overflow)?;
        let end = end_cts.checked_mul(movie).ok_or(overflow)?;
        let origin = i128::from(self.start) * movie;
        let left = origin.max(first);
        let right = self
            .duration
            .map_or(end, |d| end.min(origin + i128::from(d) * media));
        if right <= left {
            return Err(MediaEditError(
                "no presented video within the selected range",
            ));
        }
        let exact = |value: i128| {
            let denominator = media * movie;
            let numerator = (value % denominator) * 1_000_000_000;
            if numerator % denominator != 0 {
                return Err(MediaEditError(
                    "video edit boundary falls between nanoseconds",
                ));
            }
            let ns = (value / denominator)
                .checked_mul(1_000_000_000)
                .and_then(|base| base.checked_add(numerator / denominator))
                .ok_or(overflow)?;
            u64::try_from(ns).map_err(|_| overflow)
        };
        let skip = exact(left.checked_sub(first).ok_or(overflow)?)?;
        let span = exact(right - left)?;
        let delay = i128::from(self.delay) * media;
        // The first movie PTS is also an A/V alignment anchor.
        let start = exact((left - origin).checked_add(delay).ok_or(overflow)?)?;
        start.checked_add(span).ok_or(overflow)?;
        skip.checked_add(span).ok_or(overflow)?;
        Ok((skip, span))
    }

    /// Exclusive end on the original media clock, before applying the edit.
    /// A reordered sample needs a bound composition table or a known media end.
    pub fn composition_end(&self, clock: SampleClock) -> Option<i128> {
        if clock.timescale != self.media_scale
            || clock.composition_offset == Self::NON_OUTPUT_OFFSET
        {
            return None;
        }
        let cts = clock.pts();
        match self.composition.binary_search(&cts) {
            Ok(i) => self
                .composition
                .get(i + 1)
                .copied()
                .or_else(|| self.media_end.map(i128::from).filter(|&v| v > cts)),
            // A decode delta is only a composition delta without reordering.
            // For an unbound fragment, keep an unknown end rather than
            // extending a reordered picture across an edit boundary.
            Err(_) if clock.composition_offset != 0 => None,
            Err(_) => (clock.duration != 0).then_some(cts + i128::from(clock.duration)),
        }
    }

    fn interval(&self, clock: SampleClock) -> Result<DisplayInterval, VideoSampleEdit> {
        if clock.timescale != self.media_scale {
            return Err(VideoSampleEdit::Unsupported(
                "video edit and sample use different media clocks",
            ));
        }
        if clock.composition_offset == Self::NON_OUTPUT_OFFSET {
            return Err(VideoSampleEdit::Excluded);
        }
        let cts = clock.pts();
        let end = self.composition_end(clock);
        // Use units of 1 / (media_scale * movie_scale) throughout. Even two
        // u64 timestamps and an i64 offset multiplied by a u32 fit in i128.
        let media = i128::from(self.media_scale.get());
        let movie = i128::from(self.movie_scale.get());
        let relative = |ticks: i128| (ticks - i128::from(self.start)) * movie;
        let left = relative(cts);
        let right = end.map(relative);
        let limit = self.duration.map(|d| i128::from(d) * media);
        if right.is_some_and(|r| r <= 0) || limit.is_some_and(|r| left >= r) {
            return Err(VideoSampleEdit::Excluded);
        }
        if end.is_none() && (left < 0 || limit.is_some()) {
            return Err(VideoSampleEdit::Unsupported(
                "unknown composition end at a video edit boundary",
            ));
        }
        let trimmed = left < 0 || right.zip(limit).is_some_and(|(end, upper)| end > upper);
        let delay = i128::from(self.delay) * media;
        Ok(DisplayInterval {
            start: delay + left.max(0),
            end: right.map(|r| delay + limit.map_or(r, |upper| r.min(upper))),
            unclipped: delay + left,
            scale: media * movie,
            trimmed,
        })
    }

    // §8.6.6. A common edit can retain pictures solely for decoding.
    // Require both original endpoints and the entire finite edit to match.
    // Each time is at most a u64 plus an offset, and scales fit in u32.
    fn same_exclusion(&self, a: SampleClock, other: &Self, b: SampleClock) -> bool {
        let media = |x: i128, y: i128| {
            x * i128::from(other.media_scale.get()) == y * i128::from(self.media_scale.get())
        };
        let movie = |x: u64, y: u64| {
            u128::from(x) * u128::from(other.movie_scale.get())
                == u128::from(y) * u128::from(self.movie_scale.get())
        };
        movie(self.delay, other.delay)
            && self
                .duration
                .zip(other.duration)
                .is_some_and(|(x, y)| movie(x, y))
            && media(self.start.into(), other.start.into())
            && media(a.pts(), b.pts())
            && self
                .composition_end(a)
                .zip(other.composition_end(b))
                .is_some_and(|(x, y)| x > a.pts() && y > b.pts() && media(x, y))
    }

    /// Compare both visible bounds and the sample origin in movie time.
    /// Decode-only samples must have been excluded by the same edit.
    /// Unknown ends and non-output markers cannot establish correspondence.
    pub fn same_presentation(
        left: (Option<&Self>, SampleClock),
        right: (Option<&Self>, SampleClock),
    ) -> bool {
        let resolve = |(edit, clock): (Option<&Self>, SampleClock)| {
            if let Some(edit) = edit {
                return Some(edit.interval(clock));
            }
            (clock.composition_offset == 0 && clock.duration != 0).then(|| {
                Ok(DisplayInterval {
                    start: clock.pts(),
                    end: Some(clock.pts() + i128::from(clock.duration)),
                    unclipped: clock.pts(),
                    scale: i128::from(clock.timescale.get()),
                    trimmed: false,
                })
            })
        };
        match (resolve(left), resolve(right)) {
            (Some(Ok(l)), Some(Ok(r))) => l.matches(&r),
            (Some(Err(VideoSampleEdit::Excluded)), Some(Err(VideoSampleEdit::Excluded))) => left
                .0
                .zip(right.0)
                .is_some_and(|(l, r)| l.same_exclusion(left.1, r, right.1)),
            _ => false,
        }
    }

    pub fn sample(&self, clock: SampleClock) -> VideoSampleEdit {
        let interval = match self.interval(clock) {
            Ok(value) => value,
            Err(other) => return other,
        };
        let ns = |value: i128| {
            let scaled = (value as u128) * 1_000_000_000 / interval.scale as u128;
            u64::try_from(scaled)
        };
        let Ok(start_ns) = ns(interval.start) else {
            return VideoSampleEdit::Unsupported("video edit start exceeds the nanosecond clock");
        };
        let Ok(end_ns) = interval.end.map(ns).transpose() else {
            return VideoSampleEdit::Unsupported("video edit end exceeds the nanosecond clock");
        };
        VideoSampleEdit::Visible {
            start_ns,
            end_ns,
            trimmed: interval.trimmed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use VideoSampleEdit::{Excluded, Unsupported, Visible};
    use mp4_formats::{boxes::EditListEntry, header::FullBoxHeader};

    fn scale(value: u32) -> NonZeroU32 {
        NonZeroU32::new(value).unwrap()
    }

    fn list(entries: &[(u64, i64)]) -> EditListBox {
        EditListBox {
            full_header: FullBoxHeader::new(1, 0),
            entries: entries
                .iter()
                .map(|&(segment_duration, media_time)| EditListEntry {
                    segment_duration,
                    media_time,
                    media_rate_integer: 1,
                    media_rate_fraction: 0,
                })
                .collect(),
        }
    }

    fn sample(dts: u64, offset: i64, duration: u32) -> IndexedSample {
        IndexedSample {
            file_offset: 0,
            size: 1,
            clock: SampleClock {
                timescale: scale(1000),
                dts,
                composition_offset: offset,
                duration,
            },
            dts_ns: i128::from(dts) * 1_000_000,
            pts_ns: (i128::from(dts) + i128::from(offset)) * 1_000_000,
            duration_ns: u64::from(duration) * 1_000_000,
            is_sync: true,
            sample_description_index: 1,
        }
    }

    #[test]
    fn excluded_pictures_require_the_same_edit_and_known_source_bounds() {
        let plan = |rate: u32, delay, length, start| {
            VideoEdit::parse(
                &list(&[(delay, -1), (length, start)]),
                scale(rate),
                scale(rate),
                None,
                MovieTimeline::Flat,
            )
            .unwrap()
        };
        let left = plan(1000, 10, 40, 40);
        let right = plan(2000, 20, 80, 80);
        let a = sample(0, 0, 40).clock;
        let b = SampleClock {
            timescale: scale(2000),
            duration: 80,
            ..a
        };
        let paired = |edit: &VideoEdit, clock| {
            VideoEdit::same_presentation((Some(&left), a), (Some(edit), clock))
        };
        assert_eq!(left.sample(a), Excluded);
        assert_eq!(right.sample(b), Excluded);
        assert!(paired(&right, b));
        assert!(!paired(&plan(2000, 21, 80, 80), b));
        assert!(!paired(&plan(2000, 20, 79, 80), b));
        assert!(!paired(&plan(2000, 20, 80, 81), b));
        assert!(!paired(&right, SampleClock { duration: 79, ..b }));
        assert!(!paired(
            &right,
            SampleClock {
                dts: 1,
                duration: 79,
                ..b
            }
        ));
        assert!(!paired(&right, SampleClock { dts: 80, ..b }));
        for c in [
            sample(120, VideoEdit::NON_OUTPUT_OFFSET, 40).clock,
            sample(120, 1, 40).clock,
            sample(120, 0, 0).clock,
        ] {
            assert_eq!(left.sample(c), Excluded);
            assert!(!VideoEdit::same_presentation(
                (Some(&left), c),
                (Some(&left), c)
            ));
        }
    }

    #[test]
    fn exact_video_clip_intersects_source_ticks_and_keeps_the_movie_phase() {
        let edit = VideoEdit::parse(
            &list(&[(15, -1), (50, 20)]),
            scale(1000),
            scale(1000),
            Some(120),
            MovieTimeline::Flat,
        )
        .unwrap();
        assert_eq!(edit.clip_ns(0, 120), Ok((20_000_000, 50_000_000)));
        assert_eq!(edit.clip_ns(40, 80), Ok((0, 30_000_000)));
        assert_eq!(edit.clip_ns(-10, 40), Ok((30_000_000, 20_000_000)));
        for (first, end) in [(80, 120), (0, 20), (40, 40), (i128::MIN, 0), (0, i128::MAX)] {
            assert!(edit.clip_ns(first, end).is_err());
        }

        // A fractional skip, duration, or initial empty edit cannot be
        // rounded into a supposedly lossless movie-copy plan.
        for (movie, media, entries) in [
            (1000, 7, vec![(1000, 1)]),
            (3, 1000, vec![(1, 0)]),
            (3, 1000, vec![(1, -1), (3, 0)]),
        ] {
            let edit = VideoEdit::parse(
                &list(&entries),
                scale(movie),
                scale(media),
                Some(2000),
                MovieTimeline::Flat,
            )
            .unwrap();
            assert!(edit.clip_ns(0, 2000).is_err());
        }
    }

    #[test]
    fn video_edit_intersects_in_ticks_before_converting_to_nanoseconds() {
        let edit = VideoEdit::parse(
            &list(&[(1, -1), (1, 1)]),
            scale(3),
            scale(6),
            None,
            MovieTimeline::Flat,
        )
        .unwrap();
        let at = |dts, duration| {
            edit.sample(SampleClock {
                timescale: scale(6),
                dts,
                composition_offset: 0,
                duration,
            })
        };
        assert_eq!(at(0, 1), Excluded);
        assert_eq!(
            at(0, 2),
            Visible {
                start_ns: 333_333_333,
                end_ns: Some(500_000_000),
                trimmed: true
            }
        );
        assert_eq!(
            at(2, 1),
            Visible {
                start_ns: 500_000_000,
                end_ns: Some(666_666_666),
                trimmed: false
            }
        );
        assert_eq!(
            at(2, 2),
            Visible {
                start_ns: 500_000_000,
                end_ns: Some(666_666_666),
                trimmed: true
            }
        );
        assert_eq!(at(3, 1), Excluded);
        assert!(matches!(at(1, 0), Unsupported(_)));
    }

    #[test]
    fn video_edit_uses_composition_neighbours_and_excludes_non_output_samples() {
        let mut edit = VideoEdit::parse(
            &list(&[(15, 10)]),
            scale(1000),
            scale(1000),
            Some(40),
            MovieTimeline::Flat,
        )
        .unwrap();
        // Decode order 0, 10, 30, 35. Composition intervals 0..5, 5..30, 30..40.
        let samples = [
            sample(0, 0, 10),
            sample(10, 20, 20),
            sample(30, -25, 5),
            sample(35, i64::from(i32::MIN), 5),
        ];
        edit.bind_samples(&samples).unwrap();
        assert_eq!(
            samples.map(|s| edit.sample(s.clock)),
            [
                Excluded,
                Excluded,
                Visible {
                    start_ns: 0,
                    end_ns: Some(15_000_000),
                    trimmed: true
                },
                Excluded
            ]
        );
        assert!(
            edit.bind_samples(&[sample(0, 0, 5), sample(5, -5, 5)])
                .is_err()
        );
    }

    #[test]
    fn video_edit_accepts_a_constant_rate_decode_length_with_delayed_composition() {
        let mut edit = VideoEdit::parse(
            &list(&[(120, 40)]),
            scale(1000),
            scale(1000),
            Some(120),
            MovieTimeline::Flat,
        )
        .unwrap();
        let samples = [sample(0, 40, 40), sample(40, 80, 40), sample(80, 0, 40)];
        edit.bind_samples(&samples).unwrap();
        assert_eq!(
            edit.sample(samples[1].clock),
            Visible {
                start_ns: 80_000_000,
                end_ns: Some(120_000_000),
                trimmed: false
            }
        );
    }

    #[test]
    fn remux_clips_to_the_next_composition_time_not_the_decode_delta() {
        use crate::mux::{VideoClipTiming, VideoPresentation};
        let mut edit = VideoEdit::parse(
            &list(&[(60, 10)]),
            scale(1000),
            scale(1000),
            Some(120),
            MovieTimeline::Flat,
        )
        .unwrap();
        // Three 40 ms decode deltas but the first display ends at 30 ms.
        let samples = [sample(0, 0, 40), sample(40, 40, 40), sample(80, -50, 40)];
        edit.bind_samples(&samples).unwrap();
        let mut timing = VideoClipTiming::new(0);
        timing.push(samples[0].clock, 0, 0).unwrap();
        let mut expected = VideoPresentation::try_new(10_000_000, 20_000_000).unwrap();
        expected.media_span = std::num::NonZeroU64::new(2700);
        assert_eq!(timing.finish(&edit, None).unwrap(), expected);
    }

    #[test]
    fn video_edit_handles_fragment_extent_without_guessing_a_finite_end() {
        let list = list(&[(20, -1), (0, 10)]);
        let parse = |timeline| VideoEdit::parse(&list, scale(1000), scale(1000), None, timeline);
        assert!(parse(MovieTimeline::Flat).is_err());
        let open = parse(MovieTimeline::Fragments).unwrap();
        assert_eq!(
            open.sample(sample(100, 0, 0).clock),
            Visible {
                start_ns: 110_000_000,
                end_ns: None,
                trimmed: false
            }
        );
        let finite = parse(MovieTimeline::Through(100)).unwrap();
        assert_eq!(finite.sample(sample(90, 0, 40).clock), Excluded);
        assert!(matches!(
            finite.sample(sample(10, 1, 40).clock),
            Unsupported(_)
        ));
        assert!(parse(MovieTimeline::Through(20)).is_err());
    }

    #[test]
    fn adjacent_video_edits_require_exact_media_ticks_and_a_finite_prefix() {
        let parse = |entries: &[(u64, i64)], timeline| {
            VideoEdit::parse(&list(entries), scale(3), scale(6), None, timeline)
        };
        // One movie tick is exactly two media ticks, but is not an
        // integral number of nanoseconds. Compare before any rounding.
        let split = [(1, -1), (2, -1), (1, 2), (2, 4), (1, 8)];
        assert!(MediaInterval::parse(&list(&split), None).is_err());
        assert!(parse(&split, MovieTimeline::Through(6)).is_err());
        let open_tail = [(3, -1), (1, 2), (2, 4), (0, 8)];
        assert!(parse(&open_tail, MovieTimeline::Flat).is_err());
        assert!(parse(&open_tail, MovieTimeline::Through(6)).is_err());
        for timeline in [MovieTimeline::Fragments, MovieTimeline::Through(8)] {
            let open = parse(&open_tail, timeline).unwrap();
            let single = parse(&[(3, -1), (0, 2)], timeline).unwrap();
            for dts in [0, 2, 7, 8, 9, 12, 100] {
                let clock = SampleClock {
                    timescale: scale(6),
                    ..sample(dts, 0, 3).clock
                };
                assert_eq!(open.sample(clock), single.sample(clock));
            }
        }
        for timeline in [
            MovieTimeline::Flat,
            MovieTimeline::Fragments,
            MovieTimeline::Through(8),
        ] {
            let normalized = parse(&split, timeline).unwrap();
            let single = parse(&[(3, -1), (4, 2)], timeline).unwrap();
            for dts in 0..12 {
                let clock = SampleClock {
                    timescale: scale(6),
                    ..sample(dts, 0, 3).clock
                };
                assert_eq!(normalized.sample(clock), single.sample(clock));
            }
            for entries in [
                &[(1, 2), (2, 3)][..],
                &[(1, 2), (2, 5)],
                &[(1, 2), (1, -1), (1, 4)],
                &[(1, 2), (2, -2)],
                &[(0, 2), (1, 2)],
                &[(1, 2), (0, 4), (1, 4)],
                &[(1, 2), (u64::MAX, 4)],
            ] {
                assert!(parse(entries, timeline).is_err(), "{entries:?}");
            }
        }
        // A fractional media tick must not be rounded to the nearest start.
        assert!(
            VideoEdit::parse(
                &list(&[(1, 0), (1, 2)]),
                scale(3),
                scale(5),
                None,
                MovieTimeline::Flat
            )
            .is_err()
        );
    }

    #[test]
    fn video_edit_rejects_repetition_dwell_other_rates_and_overflows() {
        let parse = |list: &EditListBox| {
            VideoEdit::parse(list, scale(1), scale(1), None, MovieTimeline::Flat)
        };
        for flags in [1, 2] {
            let mut edit = list(&[(120, 0)]);
            edit.full_header = FullBoxHeader::new(1, flags);
            assert!(parse(&edit).is_err());
        }
        for (rate, fraction) in [(0, 0), (1, 1), (-1, 0)] {
            let mut edit = list(&[(120, 0)]);
            edit.entries[0].media_rate_integer = rate;
            edit.entries[0].media_rate_fraction = fraction;
            assert!(parse(&edit).is_err());
        }
        for edits in [
            &[][..],
            &[(120, -1)],
            &[(u64::MAX, -1), (10, 0)],
            &[(u64::MAX, 0)],
        ] {
            assert!(parse(&list(edits)).is_err());
        }
    }
}
