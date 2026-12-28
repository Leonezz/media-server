//! Continuous presentation-time lanes. A point is an indexed media record,
//! never a configuration, synthetic spacing, or packet arrival timestamp.
//! Source order is retained separately for the record strip and for export.
use std::{collections::BTreeMap, ops::Range};

use analyzer_core::{
    AnalysisSession, ClockDomain, FrameId, FrameKind, FrameTime, MediaFrame, SliceKind, TrackId,
    TrackKind,
};

use crate::SessionState;

/// The keyframe flag alone cannot distinguish different inter pictures.
/// Derive the compact timeline group from the same evidence as the full badge.
pub fn frame_badge(session: &AnalysisSession, frame: &MediaFrame) -> &'static str {
    picture_label(session, frame).0
}

pub(super) fn picture_label(
    session: &AnalysisSession,
    frame: &MediaFrame,
) -> (&'static str, Option<super::VideoGroup>) {
    use super::VideoGroup::*;
    if frame.kind != FrameKind::VideoDelta {
        return (
            frame.kind.short_badge(),
            (frame.kind == FrameKind::VideoKey).then_some(IntraOrKey),
        );
    }
    let Some(picture) = session.picture_references(frame.id) else {
        return ("Δ", Some(Other));
    };
    let Some(first) = picture.slices.first() else {
        return ("Δ", Some(Other));
    };
    if picture
        .slices
        .iter()
        .any(|s| s.slice_type != first.slice_type)
    {
        return ("Mix", Some(Other));
    }
    match first.slice_type {
        SliceKind::I => ("I", Some(IntraOrKey)),
        SliceKind::P => ("P", Some(Predicted)),
        SliceKind::B => ("B", Some(Bidirectional)),
        SliceKind::SP => ("SP", Some(Predicted)),
        SliceKind::SI => ("SI", Some(IntraOrKey)),
    }
}

pub(super) fn declared_duration(session: &AnalysisSession, frame: &MediaFrame) -> Option<i64> {
    if let Some(us) = session
        .queries()
        .container()
        .and_then(|r| r.duration_us(frame.id))
    {
        return i64::try_from(us).ok();
    }
    if frame.kind == FrameKind::Audio
        && let Some(us) = session.audio_duration_us(frame.id)
        && us > 0
    {
        return i64::try_from(us).ok();
    }
    frame.duration_ms.filter(|&ms| ms > 0)?.checked_mul(1000)
}

/// A picture may span two samples. Preserve both source durations and
/// combine only the portion covered continuously from the display PTS.
fn display_duration(
    session: &AnalysisSession,
    frame: &MediaFrame,
    start: FrameTime,
    first_us: i64,
) -> Option<i64> {
    if first_us <= 0 || frame.kind == FrameKind::Audio {
        return None;
    }
    let (companion, second) = session.timed_presentation_companion(frame.id)?;
    let next = session.frame(companion.record())?;
    let offset = second
        .checked_micros()?
        .checked_sub(start.checked_micros()?)?;
    let continuous = if matches!(
        companion,
        analyzer_core::presentation::PresentationCompanion::PairedField(_)
    ) {
        analyzer_core::presentation::FieldPair::adjacent_starts(
            u64::try_from(offset).ok()?,
            first_us as u64,
        )
    } else {
        (0..=first_us).contains(&offset)
    };
    if !continuous {
        return None;
    }
    let end = offset.checked_add(declared_duration(session, next)?)?;
    Some(first_us.max(end))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresentationPoint {
    pub at: i64,
    pub id: FrameId,
    /// Measured or declared duration, in microseconds. Zero means unavailable.
    pub duration: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoStep {
    pub id: FrameId,
    /// Absent for elementary streams without a media clock.
    pub at: Option<i64>,
}

impl VideoStep {
    pub fn at_record(session: &AnalysisSession, id: FrameId) -> Self {
        Self {
            id,
            at: session.frame_time(id).map(|t| t.micros()),
        }
    }
}
impl PresentationPoint {
    pub fn end(self) -> i64 {
        self.at.saturating_add(i64::from(self.duration))
    }
    fn key(&self) -> (i64, FrameId) {
        (self.at, self.id)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PresentationTrack {
    pub id: TrackId,
    pub kind: TrackKind,
    /// Without a common sender clock, RTP tracks have independent time origins.
    pub local_clock: bool,
    points: Vec<PresentationPoint>,
    /// Additional seek times for displays spanning multiple records. Keep
    /// the canonical display key without adding duplicate timeline points.
    companion_starts: BTreeMap<i64, (i64, FrameId)>,
    /// A future B picture can move this boundary back into the prior batch.
    ordered: usize,
    end: i64,
    longest: u32,
}

impl PresentationTrack {
    pub fn points(&self) -> &[PresentationPoint] {
        &self.points
    }
    pub fn extent(&self) -> Range<i64> {
        let first = self.points[0].at;
        first..self.end.max(first.saturating_add(1))
    }
    /// Ordered insertion points, including duplicate timestamps at either end.
    pub fn interval(&self, lo: i64, hi: i64) -> &[PresentationPoint] {
        if hi < lo {
            return &[];
        }
        let start = self.points.partition_point(|p| p.at < lo);
        let end = self.points.partition_point(|p| p.at <= hi);
        &self.points[start..end]
    }
    pub fn visible(&self, window: Range<i64>) -> &[PresentationPoint] {
        if window.end < window.start {
            return &[];
        }
        let lo = if self.kind == TrackKind::Audio {
            window.start.saturating_sub(self.longest.into())
        } else {
            window.start
        };
        let points = self.interval(lo, window.end);
        // A leading frame may straddle the left edge. Never stretch an
        // audio frame all the way to the next timestamp after a dropout.
        let first = points
            .iter()
            .position(|p| p.at >= window.start || p.end() > window.start)
            .unwrap_or(points.len());
        &points[first..]
    }
    pub fn nearest(&self, at: i64) -> Option<PresentationPoint> {
        let starts = self.neighbors(at).into_iter().flatten().map(|p| (p.at, p));
        let others = self
            .companion_starts
            .range(..at)
            .next_back()
            .into_iter()
            .chain(self.companion_starts.range(at..).next())
            .filter_map(|(&time, key)| {
                let i = self
                    .points
                    .binary_search_by_key(key, PresentationPoint::key)
                    .ok()?;
                Some((time, self.points[i]))
            });
        starts
            .chain(others)
            .min_by_key(|(time, point)| (time.abs_diff(at), *time, point.id))
            .map(|(_, point)| point)
    }
    pub fn neighbors(&self, at: i64) -> [Option<PresentationPoint>; 2] {
        let next = self.points.partition_point(|p| p.at < at);
        [
            next.checked_sub(1)
                .and_then(|i| self.points.get(i))
                .copied(),
            self.points.get(next).copied(),
        ]
    }

    /// An unknown video duration may be bounded by the following picture.
    /// Audio never stretches to fill a missing interval.
    pub(crate) fn covering(&self, at: i64) -> Option<PresentationPoint> {
        if self.kind == TrackKind::Audio {
            return self.hit(at);
        }
        let [left, right] = self.neighbors(at);
        if let Some(p) = right
            && p.at == at
        {
            return Some(p);
        }
        left.filter(|p| p.end() > at || (p.duration == 0 && right.is_some()))
    }

    pub fn hit(&self, at: i64) -> Option<PresentationPoint> {
        if self.kind != TrackKind::Audio {
            return self.nearest(at);
        }
        let end = self.points.partition_point(|p| p.at <= at);
        self.points[..end]
            .iter()
            .rev()
            .take_while(|p| p.at.abs_diff(at) <= u64::from(self.longest))
            .find(|p| p.at == at || p.end() > at)
            .copied()
    }
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct PresentationIndex {
    tracks: BTreeMap<TrackId, PresentationTrack>,
}

impl PresentationIndex {
    pub fn is_empty(&self) -> bool {
        self.tracks.is_empty()
    }
    pub fn track(&self, id: TrackId) -> Option<&PresentationTrack> {
        self.tracks.get(&id)
    }
    pub fn tracks(&self) -> impl Iterator<Item = &PresentationTrack> {
        self.tracks.values()
    }

    /// The frame projection calls this only for media with a real timestamp.
    pub(super) fn push(
        &mut self,
        session: &AnalysisSession,
        frame: &MediaFrame,
        time: FrameTime,
        duration_us: Option<i64>,
    ) -> i64 {
        let point = PresentationPoint {
            at: time.micros(),
            id: frame.id,
            duration: duration_us
                .map(|us| display_duration(session, frame, time, us).unwrap_or(us))
                .and_then(|us| u32::try_from(us).ok())
                .unwrap_or(0),
        };
        let track = self
            .tracks
            .entry(frame.track_id)
            .or_insert_with(|| PresentationTrack {
                id: frame.track_id,
                kind: if frame.kind == FrameKind::Audio {
                    TrackKind::Audio
                } else {
                    TrackKind::Video
                },
                local_clock: matches!(time.domain, ClockDomain::RtpClock { .. }),
                points: Vec::new(),
                companion_starts: BTreeMap::new(),
                ordered: 0,
                end: i64::MIN,
                longest: 0,
            });
        let sorted = &track.points[..track.ordered];
        if sorted.last().is_some_and(|last| last.key() > point.key()) {
            track.ordered = sorted.partition_point(|p| p.key() <= point.key());
        } else if track.ordered == track.points.len() {
            track.ordered += 1;
        }
        track.longest = track.longest.max(point.duration);
        track.end = track.end.max(point.end());
        if let Some((_, other)) = session.timed_presentation_companion(frame.id)
            && let Some(at) = other.checked_micros()
            && at != point.at
        {
            track
                .companion_starts
                .entry(at)
                .and_modify(|key| {
                    if point.id < key.1 {
                        *key = point.key();
                    }
                })
                .or_insert_with(|| point.key());
        }
        track.points.push(point);
        point.at
    }

    pub(super) fn finish_append(&mut self) {
        for track in self.tracks.values_mut() {
            track.points[track.ordered..].sort_unstable_by_key(PresentationPoint::key);
            track.ordered = track.points.len();
        }
    }
}

#[derive(Clone)]
pub struct PresentationLanes<'a> {
    pub video: Option<&'a PresentationTrack>,
    pub audio: Vec<&'a PresentationTrack>,
}

impl PresentationLanes<'_> {
    pub fn extent(&self) -> Option<Range<i64>> {
        self.video
            .into_iter()
            .chain(self.audio.iter().copied())
            .map(|track| track.extent())
            .reduce(|l, r| l.start.min(r.start)..l.end.max(r.end))
    }
    /// A time selection maps to the smallest continuous source interval
    /// covering all matching records, including reordered B frames.
    pub(crate) fn records(
        &self,
        session: &AnalysisSession,
        first: i64,
        last: i64,
        visible: impl Fn(FrameId) -> bool,
    ) -> Option<(usize, usize)> {
        let (lo, hi) = (first.min(last), first.max(last));
        self.video
            .into_iter()
            .chain(self.audio.iter().copied())
            .flat_map(|track| track.visible(lo..hi))
            // Durations can differ across a configuration boundary. A short
            // audio frame can have ended even if an earlier one overlaps.
            .filter(|p| (p.at >= lo || p.end() > lo) && visible(p.id))
            .map(|p| session.presentation_bounds(p.id))
            .map(|(a, b)| (a.0 as usize, b.0 as usize))
            .reduce(|a, b| (a.0.min(b.0), a.1.max(b.1)))
    }
}

impl SessionState {
    /// Use the same order as the time axis, including the record tie-breaker.
    /// Untimed streams have only a source order. Never invent a timestamp or
    /// turn a configuration or hidden reconstruction into a visible frame.
    pub fn video_steps(
        &self,
        track: TrackId,
        after: Option<VideoStep>,
    ) -> impl Iterator<Item = VideoStep> + '_ {
        let clock = self.timeline_model.presentation.track(track);
        // With a partially timestamped stream an unclocked starting record
        // has no rank on the presentation axis. Stay in source order for
        // that run instead of silently jumping back to the first timestamp.
        let source_order = clock.is_none() || after.is_some_and(|p| p.at.is_none());
        let points = clock
            .filter(|t| t.kind == TrackKind::Video && !source_order)
            .map_or(&[][..], PresentationTrack::points);
        let start = after
            .and_then(|p| p.at.map(|at| (at, p.id)))
            .map_or(0, |key| points.partition_point(|p| p.key() <= key));
        let frames = self.session.track_frames(track);
        let raw = if source_order {
            after.map_or(0, |p| frames.partition_point(|&id| id <= p.id))
        } else {
            frames.len()
        };
        points[start..]
            .iter()
            .map(|p| VideoStep {
                id: p.id,
                at: Some(p.at),
            })
            .chain(frames.range(raw..frames.len()).filter_map(|&id| {
                let frame = self.session.frame(id)?;
                matches!(frame.kind, FrameKind::VideoKey | FrameKind::VideoDelta)
                    .then_some(VideoStep { id, at: None })
            }))
            .filter(|p| self.session.presentation().has_display(p.id) != Some(false))
    }

    pub fn presentation_position(&self) -> Option<(TrackId, i64)> {
        if let analyzer_core::EntityAnchor::TrackTime { track, pts_us } = self.selection.anchor {
            return Some((track, pts_us));
        }
        let id = self.inspected_frame()?;
        Some((
            self.session.frame(id)?.track_id,
            self.session.frame_time(id)?.micros(),
        ))
    }

    pub fn presentation_lanes(&self) -> PresentationLanes<'_> {
        let index = &self.timeline_model.presentation;
        let selected = self.presentation_position().map(|(track, _)| track);
        let visible = |lane: &PresentationTrack| {
            !self.filter.hidden_tracks.contains(&lane.id)
                && match lane.kind {
                    TrackKind::Video => self.timeline_type_filter.video,
                    TrackKind::Audio => self.timeline_type_filter.audio,
                    _ => false,
                }
        };
        let main = selected
            .and_then(|id| index.track(id))
            .filter(|t| visible(t))
            .or_else(|| index.tracks().find(|t| visible(t)));
        let comparable = |t: &PresentationTrack| {
            visible(t) && main.is_some_and(|m| m.id == t.id || (!m.local_clock && !t.local_clock))
        };
        let video = self
            .media_track(TrackKind::Video)
            .and_then(|id| index.track(id))
            .filter(|t| comparable(t))
            .or_else(|| {
                index
                    .tracks()
                    .find(|t| t.kind == TrackKind::Video && comparable(t))
            });
        let audio = index
            .tracks()
            .filter(|t| t.kind == TrackKind::Audio && comparable(t))
            .collect();
        PresentationLanes { video, audio }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_inputs::demo;

    #[test]
    fn split_fields_share_the_display_interval_without_retiming_either_sample() {
        let data = include_bytes!("../../../decode/tests/paff-samples.mp4");
        let session =
            analyzer_inputs::Inputs::from_bytes("fields.mp4", data.as_slice().into(), None)
                .unwrap();
        let model = super::super::build_timeline_model(&session);
        let first = session.frame(FrameId(1)).unwrap();
        let lane = model.presentation.track(first.track_id).unwrap();
        assert_eq!(model.frame_items[1].duration_us, Some(20_000));
        assert_eq!(model.frame_items[2].duration_us, Some(20_000));
        assert_eq!(lane.points().len(), 7);
        assert_eq!(lane.covering(25_000).unwrap().id, first.id);
        assert_eq!(lane.hit(25_000).unwrap().id, first.id);
        assert_eq!(lane.hit(30_000).unwrap().id, first.id);
        assert_eq!(lane.hit(31_000).unwrap().id, FrameId(3));
        assert_eq!(
            session.nearest_presentation(first.track_id, 25),
            Some(first.id)
        );
        assert_eq!(
            session.nearest_presentation(first.track_id, 30),
            Some(first.id)
        );
        assert_eq!(
            session.nearest_presentation(first.track_id, 31),
            Some(FrameId(3))
        );
        assert_eq!(session.step_presentation(FrameId(2), -1, |_| true), None);
        assert_eq!(
            session.step_presentation(FrameId(2), 1, |_| true),
            Some(FrameId(3))
        );
        assert_eq!(lane.covering(40_000).unwrap().id, FrameId(3));
        assert_eq!(lane.extent(), 0..280_000);
        assert_eq!(lane.covering(279_999).unwrap().id, FrameId(13));
        assert_eq!(lane.covering(280_000), None);
        let time = session.frame_time(first.id).unwrap();
        // A shorter first field leaves a real gap. Overlap counts only once.
        assert_eq!(display_duration(&session, first, time, 15_000), None);
        assert_eq!(
            display_duration(&session, first, time, 25_000),
            Some(40_000)
        );
    }

    #[test]
    fn reordered_hevc_fields_share_one_display_with_both_source_times() {
        for data in [
            include_bytes!("../../../decode/tests/field-tff.mp4").as_slice(),
            include_bytes!("../../../decode/tests/field-bff.mp4").as_slice(),
        ] {
            let session =
                analyzer_inputs::Inputs::from_bytes("fields.mp4", data.into(), None).unwrap();
            let model = super::super::build_timeline_model(&session);
            let track = session.frame(FrameId(1)).unwrap().track_id;
            let lane = model.presentation.track(track).unwrap();
            for (at, id) in [
                (125_000, 1),
                (145_833, 1),
                (145_834, 3),
                (375_000, 5),
                (395_833, 5),
            ] {
                assert_eq!(lane.hit(at).unwrap().id, FrameId(id), "hit at {at}");
            }
            let pairs = [(1, 4), (3, 2), (7, 6), (5, 10), (9, 8), (12, 11)];
            assert_eq!(lane.points().len(), pairs.len(), "{:?}", lane.points());
            for (i, (first, second)) in pairs.into_iter().enumerate() {
                let (first, second) = (FrameId(first), FrameId(second));
                let pair = session.presentation().field_pair(second).unwrap();
                assert_eq!(pair.first(), first);
                assert_eq!(pair.second(), second);
                for row in [0, 1, 15, 32, 127] {
                    let (source, local) = pair.source(row);
                    assert_eq!(pair.display_point(source, (20, local)), Some((20, row)));
                    let label = crate::field_probe_label(&session, source, (20, local)).unwrap();
                    assert!(label.contains(&format!("(20, {row})")), "{label}");
                }
                assert_eq!(pair.display_point(FrameId(0), (20, 0)), None);
                assert_eq!(pair.display_point(first, (20, u32::MAX)), None);
                let at = (2 * i as i64 + 2) * 1_000_000 / 24;
                let other = (2 * i as i64 + 3) * 1_000_000 / 24;
                assert_eq!(session.presentation_time_us(first), Some(at));
                assert_eq!(session.presentation_time_us(second), Some(other));
                assert_eq!(
                    session.presentation_at_or_before(track, session.frame(second).unwrap().pts_ms),
                    Some(first)
                );
                assert_eq!(
                    session.nearest_presentation(track, session.frame(second).unwrap().pts_ms),
                    Some(first)
                );
                for step in [-1, 1] {
                    let expected = i
                        .checked_add_signed(step)
                        .and_then(|index| pairs.get(index))
                        .map(|p| FrameId(p.0));
                    for id in [first, second] {
                        assert_eq!(session.step_presentation(id, step, |_| true), expected);
                    }
                }
                assert_eq!(lane.hit(other).unwrap().id, first);
                assert_eq!(lane.covering(at).unwrap().id, first);
                assert_eq!(lane.covering(other).unwrap().id, first);
                // A nanosecond clock can truncate a field duration to 41666
                // while the two separately truncated starts are 41667 apart.
                let frame = session.frame(first).unwrap();
                let time = session.frame_time(first).unwrap();
                let duration = declared_duration(&session, session.frame(second).unwrap()).unwrap();
                assert_eq!(
                    display_duration(&session, frame, time, 41_666),
                    Some(other - at + duration)
                );
                assert_eq!(display_duration(&session, frame, time, 41_664), None);
                assert_eq!(
                    lane.covering((2 * i as i64 + 4) * 1_000_000 / 24 - 1)
                        .unwrap()
                        .id,
                    first
                );
            }
        }
    }

    #[test]
    fn video_preview_keeps_display_order_and_can_resume_an_unclocked_sequence() {
        let mut session = demo::http_flv_demo(demo::build_demo_flv_bytes()).unwrap();
        session.frames[7].pts_ms = 66;
        session.frames[9].pts_ms = 54;
        let video = session.frames[7].track_id;
        let audio = session.frames[4].track_id;
        let tab = SessionState::new(crate::SessionId(1), "demo".into(), None, false, session).0;
        let steps = tab.video_steps(video, None).collect::<Vec<_>>();
        assert!(
            steps
                .windows(2)
                .all(|pair| (pair[0].at, pair[0].id) < (pair[1].at, pair[1].id))
        );
        let seek = steps.iter().position(|p| p.id == FrameId(9)).unwrap();
        assert!(steps[seek + 1..].iter().any(|p| p.id == FrameId(7)));
        assert!(
            tab.video_steps(video, Some(steps[seek]))
                .eq(steps[seek + 1..].iter().copied())
        );
        assert!(tab.video_steps(audio, None).next().is_none());
        let start = VideoStep {
            id: FrameId(7),
            at: None,
        };
        let next = tab.video_steps(video, Some(start)).next().unwrap();
        assert_eq!(
            next,
            VideoStep {
                id: FrameId(9),
                at: None
            }
        );
    }

    #[test]
    fn real_gaps_remain_unselectable_and_exact_boundaries_choose_the_next_frame() {
        let mut session =
            analyzer_inputs::Inputs::from_bytes("a.flv", demo::build_demo_flv_bytes(), None)
                .unwrap();
        session.frames[5].pts_ms = 33;
        session.frames[9].pts_ms = 54;
        session.frames[7].pts_ms = 66;
        let index = crate::build_timeline_model(&session).presentation;
        let track = index.tracks().find(|t| t.kind == TrackKind::Audio).unwrap();
        assert_eq!(track.hit(132_000), None);
        assert_eq!(track.hit(0).unwrap().id, FrameId(4));
        let at = track.points()[0].at + 3;
        assert!(track.visible(at..at - 2).is_empty());
        assert_eq!(track.visible(at..at), &track.points()[..1]);
        assert_eq!(
            track.hit(track.points()[1].at).unwrap().id,
            track.points()[1].id
        );
        assert!(track.visible(126_000..140_000).is_empty());
        let video = index.tracks().find(|t| t.kind == TrackKind::Video).unwrap();
        let ids = video
            .interval(53_000, 67_000)
            .iter()
            .map(|p| p.id.0)
            .collect::<Vec<_>>();
        assert_eq!(ids, [9, 7]);
        assert_eq!(video.nearest(60_000).unwrap().id, FrameId(9));
        let lanes = PresentationLanes {
            video: Some(video),
            audio: vec![track],
        };
        // Audio #6 starts before the drag but still plays at 54 ms.
        assert_eq!(track.hit(54_000).unwrap().id, FrameId(6));
        assert_eq!(
            lanes.records(&session, 66_000, 54_000, |_| true),
            Some((6, 9))
        );
        assert_eq!(
            PresentationLanes {
                video: Some(video),
                audio: Vec::new()
            }
            .records(&session, 66_000, 54_000, |_| true),
            Some((7, 9))
        );
        assert_eq!(
            lanes.records(&session, 66_000, 54_000, |id| id == FrameId(9)),
            Some((9, 9))
        );
        assert_eq!(
            lanes.records(&session, 1_000, 4_000, |_| true),
            Some((4, 4))
        );
        assert_eq!(lanes.records(&session, 1_000, 4_000, |_| false), None);
        assert_eq!(lanes.records(&session, 126_000, 140_000, |_| true), None);
    }
}
