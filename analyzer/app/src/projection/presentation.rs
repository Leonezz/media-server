//! Continuous presentation-time lanes. A point is a timed display occurrence
//! or a media record without a distinct presentation index.
//! Source order is retained separately for the record strip and for export.
use std::{collections::BTreeMap, ops::Range};

use analyzer_core::{
    AnalysisEntity, AnalysisKey, AnalysisSession, ClockDomain, FrameId, FrameKind, FrameTime,
    MediaFrame, SliceKind, TrackId, TrackKind, ViewKind,
    presentation::{ActionKind, DisplayEventId, PictureOutput},
};
use analyzer_playback::VideoSelection;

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
    let last = session.picture_continuation(frame.id)?;
    let next = session.frame(last)?;
    let second = session.frame_time(last)?;
    let offset = second
        .checked_micros()?
        .checked_sub(start.checked_micros()?)?;
    if start.domain != second.domain || !(0..=first_us).contains(&offset) {
        return None;
    }
    let end = offset.checked_add(declared_duration(session, next)?)?;
    Some(first_us.max(end))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresentationPoint {
    pub at: i64,
    /// The timed sample owns the source duration and byte count.
    pub id: FrameId,
    pub display: Option<DisplayEventId>,
    /// Measured or declared duration, in microseconds. Zero means unavailable.
    pub duration: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoStep {
    /// The trigger record for a display, or the producer of a reconstruction.
    pub id: FrameId,
    pub selection: VideoSelection,
    /// Absent for elementary streams without a media clock.
    pub at: Option<i64>,
}

impl VideoStep {
    pub fn at_record(session: &AnalysisSession, id: FrameId) -> Self {
        Self::at_selection(session, id, VideoSelection::Default)
    }

    /// Starting from an implicit picture resumes at its signalled output.
    /// A reconstruction with unknown output keeps its own identity.
    pub fn at_selection(session: &AnalysisSession, id: FrameId, selection: VideoSelection) -> Self {
        if !selection.belongs_to(session, id) {
            return Self {
                id,
                selection,
                at: None,
            };
        }
        let graph = session.presentation();
        let selection = if selection == VideoSelection::Default {
            graph
                .sole_reconstruction(id)
                .map_or(selection, VideoSelection::Picture)
        } else {
            selection
        };
        let event = match selection {
            VideoSelection::Default => graph.displays_for_record(id).last(),
            VideoSelection::Display(event) => graph.display(event),
            VideoSelection::Picture(picture) => graph.reconstruction_display(picture),
            VideoSelection::Action(action) => {
                graph.action(action).and_then(|a| graph.display(a.display?))
            }
        };
        if let Some(event) = event
            && let Some(trigger) = graph.action(event.trigger)
        {
            return Self {
                id: trigger.record,
                selection: VideoSelection::Display(event.id),
                at: session
                    .display_time(event.id)
                    .and_then(FrameTime::checked_micros),
            };
        }
        Self {
            id,
            selection,
            at: (selection == VideoSelection::Default && graph.uses_record_presentation(id))
                .then(|| session.frame_time(id)?.checked_micros())
                .flatten(),
        }
    }

    fn unclocked(session: &AnalysisSession, id: FrameId) -> impl Iterator<Item = Self> + '_ {
        let graph = session.presentation();
        let video = session
            .frame(id)
            .is_some_and(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
            && graph.has_display(id) != Some(false);
        let no_events = video && graph.displays_for_record(id).next().is_none();
        let fallback = no_events && graph.uses_record_presentation(id);
        let displays = graph
            .displays_for_record(id)
            .filter(move |_| video)
            .map(|e| VideoSelection::Display(e.id));
        let pictures = graph
            .actions_for_record(id)
            .filter_map(move |a| match a.kind {
                ActionKind::Reconstruct(p)
                    if no_events && graph.picture(p)?.output == PictureOutput::Unknown =>
                {
                    Some(VideoSelection::Picture(p))
                }
                _ => None,
            });
        displays
            .chain(pictures)
            .chain(fallback.then_some(VideoSelection::Default))
            .map(move |selection| Self {
                id,
                selection,
                at: None,
            })
    }

    pub fn display(self) -> Option<DisplayEventId> {
        if let VideoSelection::Display(id) = self.selection {
            Some(id)
        } else {
            None
        }
    }

    pub(super) fn clock_record(self, session: &AnalysisSession) -> FrameId {
        self.display()
            .and_then(|event| session.display_clock_record(event))
            .unwrap_or(self.id)
    }

    /// Preserve the exact occurrence across pause, seek and stepping.
    pub fn analysis_key(self, session: &AnalysisSession) -> Option<AnalysisKey> {
        if !self.selection.belongs_to(session, self.id) {
            return None;
        }
        let entity = match self.selection {
            VideoSelection::Display(id) => AnalysisEntity::Display(id),
            VideoSelection::Picture(id) => AnalysisEntity::Picture(id),
            VideoSelection::Action(id) => AnalysisEntity::Action(id),
            VideoSelection::Default => return None,
        };
        let frame = session.frame(self.id)?;
        let view = session
            .queries()
            .analyzers()?
            .views(frame.codec.id()?)
            .iter()
            .find(|view| view.kind == ViewKind::Presentation)?;
        session.analysis_key(view.key, entity)
    }

    pub(crate) fn destination(
        self,
        session: &AnalysisSession,
    ) -> Option<(FrameId, Option<AnalysisKey>)> {
        let analysis = self.analysis_key(session);
        (analysis.is_some() || self.selection.is_record_preview(session, self.id))
            .then_some((self.id, analysis))
    }

    pub fn command(self, session: &AnalysisSession) -> Option<crate::AppCommand> {
        let (id, analysis) = self.destination(session)?;
        Some(match analysis {
            Some(key) => crate::AppCommand::SelectAnalysis(key),
            None => crate::AppCommand::SelectAnchor(analyzer_core::EntityAnchor::Frame(id)),
        })
    }
}
impl PresentationPoint {
    pub fn end(self) -> i64 {
        self.at.saturating_add(i64::from(self.duration))
    }
    fn key(&self) -> (i64, FrameId, Option<DisplayEventId>) {
        (self.at, self.id, self.display)
    }

    pub fn video_step(self, session: &AnalysisSession) -> Option<VideoStep> {
        let graph = session.presentation();
        let (id, selection) = match self.display {
            Some(event) => (
                graph.action(graph.display(event)?.trigger)?.record,
                VideoSelection::Display(event),
            ),
            None => (self.id, VideoSelection::Default),
        };
        Some(VideoStep {
            id,
            selection,
            at: Some(self.at),
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct PresentationTrack {
    pub id: TrackId,
    pub kind: TrackKind,
    /// Without a common sender clock, RTP tracks have independent time origins.
    pub local_clock: bool,
    points: Vec<PresentationPoint>,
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
        let i = self.points.partition_point(|p| p.at < at);
        let left = i.checked_sub(1).and_then(|j| self.points.get(j));
        let right = self.points.get(i);
        left.into_iter()
            .chain(right)
            .min_by_key(|p| (p.at.abs_diff(at), p.id))
            .copied()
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

    /// Keep the track's physical record clock separate from its displays.
    pub(super) fn push(
        &mut self,
        session: &AnalysisSession,
        frame: &MediaFrame,
        time: Option<FrameTime>,
        duration_us: Option<i64>,
    ) {
        let graph = session.presentation();
        if graph.has_display(frame.id) == Some(false) {
            return;
        }
        let mut events = graph.displays_for_record(frame.id).peekable();
        if events.peek().is_some() {
            for event in events {
                if let Some(at) = session.display_time(event.id)
                    && let Some(sample) = session
                        .display_clock_record(event.id)
                        .and_then(|record| session.frame(record))
                {
                    self.push_point(
                        session,
                        sample,
                        at,
                        declared_duration(session, sample),
                        Some(event.id),
                    );
                }
            }
        } else if let Some(at) = time
            && graph.uses_record_presentation(frame.id)
        {
            self.push_point(session, frame, at, duration_us, None);
        }
    }

    fn push_point(
        &mut self,
        session: &AnalysisSession,
        frame: &MediaFrame,
        time: FrameTime,
        duration_us: Option<i64>,
        display: Option<DisplayEventId>,
    ) {
        let point = PresentationPoint {
            at: time.micros(),
            id: frame.id,
            display,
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
        track.points.push(point);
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
    /// covering all matching samples and the records that release them.
    pub(crate) fn records(
        &self,
        first: i64,
        last: i64,
        end_record: impl Fn(FrameId) -> Option<FrameId>,
    ) -> Option<(usize, usize)> {
        let (lo, hi) = (first.min(last), first.max(last));
        self.video
            .into_iter()
            .chain(self.audio.iter().copied())
            .flat_map(|track| track.visible(lo..hi))
            // Durations can differ across a configuration boundary. A short
            // audio frame can have ended even if an earlier one overlaps.
            .filter(|p| p.at >= lo || p.end() > lo)
            .filter_map(|p| end_record(p.id).map(|last| (p.id.0 as usize, last.0 as usize)))
            .reduce(|a, b| (a.0.min(b.0), a.1.max(b.1)))
    }
}

impl SessionState {
    /// Both keyboard directions use the same occurrence order as continuous
    /// playback. Untimed sources only have to revisit the boundary record.
    pub(crate) fn relative_video_step(
        &self,
        track: TrackId,
        current: VideoStep,
        delta: isize,
    ) -> Option<VideoStep> {
        let mut skip = delta.unsigned_abs().checked_sub(1)?;
        if delta > 0 {
            return self
                .video_steps(track, Some(current))
                .filter(|step| self.frame_visible(step.id))
                .nth(skip);
        }
        if let Some(at) = current.at
            && let Some(lane) = self.timeline_model.presentation.track(track)
        {
            let key = (at, current.clock_record(&self.session), current.display());
            let end = lane.points.partition_point(|p| p.key() < key);
            return lane.points[..end]
                .iter()
                .rev()
                .filter_map(|p| p.video_step(&self.session))
                .filter(|step| self.frame_visible(step.id))
                .nth(skip);
        }
        let frames = self.session.track_frames(track);
        let end = frames.partition_point(|&id| id <= current.id);
        for &id in frames
            .range(..end)
            .rev()
            .filter(|&&id| self.frame_visible(id))
        {
            let earlier = || {
                VideoStep::unclocked(&self.session, id)
                    .filter(|step| id < current.id || step.selection < current.selection)
            };
            let count = earlier().count();
            if count > skip {
                return earlier().nth(count - skip - 1);
            }
            skip -= count;
        }
        None
    }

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
            .and_then(|p| {
                p.at.map(|at| (at, p.clock_record(&self.session), p.display()))
            })
            .map_or(0, |key| points.partition_point(|p| p.key() <= key));
        let frames = self.session.track_frames(track);
        let raw = if source_order {
            after.map_or(0, |p| frames.partition_point(|&id| id < p.id))
        } else {
            frames.len()
        };
        points[start..]
            .iter()
            .filter_map(|p| p.video_step(&self.session))
            .chain(
                frames
                    .range(raw..frames.len())
                    .flat_map(|&id| VideoStep::unclocked(&self.session, id))
                    .filter(move |p| {
                        after.is_none_or(|prev| (p.id, p.selection) > (prev.id, prev.selection))
                    }),
            )
    }

    pub fn presentation_position(&self) -> Option<(TrackId, i64)> {
        if let analyzer_core::EntityAnchor::TrackTime { track, pts_us } = self.selection.anchor {
            return Some((track, pts_us));
        }
        let id = self.inspected_frame()?;
        if let crate::StageDataKind::Video { frame_id, .. } = self.stage_data {
            let step = VideoStep::at_selection(&self.session, frame_id, self.decode_selection);
            return Some((self.session.frame(frame_id)?.track_id, step.at?));
        }
        Some((
            self.session.frame(id)?.track_id,
            self.session.frame_time(id)?.micros(),
        ))
    }

    /// A previous display and its trigger record can have different PTS.
    /// Use the original selection when reporting cross-track alignment.
    pub fn alignment_origin(&self) -> Option<(FrameId, i64)> {
        let id = self.aligned_from?;
        let entry = self.navigation.history.previous_frame(id)?;
        let selection = Self::video_selection(&self.session, entry.analysis, entry.anchor, id);
        Some((
            id,
            VideoStep::at_selection(&self.session, id, selection).at?,
        ))
    }

    pub fn presentation_lanes(&self) -> PresentationLanes<'_> {
        let index = &self.timeline_model.presentation;
        let selected = self.presentation_position().map(|(track, _)| track);
        let visible = |lane: &PresentationTrack| {
            !self.filter.hidden_tracks.contains(&lane.id)
                && !self.session.is_paired_auxiliary(lane.id)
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
    use crate::{AnalysisView, AppCommand, WorkspaceEngine};
    use analyzer_core::presentation::PictureId;
    use analyzer_inputs::demo;

    #[test]
    fn untimed_video_view_requires_an_actual_picture() {
        let vtm = include_bytes!("../../../inputs/tests/vtm.vvc").as_slice();
        // The first five NAL units are the AUD, SPS, PPS and two APSs.
        for (bytes, playable) in [(&vtm[..187], false), (vtm, true)] {
            let session = analyzer_inputs::Inputs::from_bytes(
                "sample.vvc",
                bytes.into(),
                Some(std::path::Path::new("sample.vvc")),
            )
            .unwrap();
            let (mut engine, _) = WorkspaceEngine::new(vec![("vtm".into(), None, session)]);
            let tab = engine.active_tab();
            assert_eq!(tab.view_available(AnalysisView::Video), playable);
            assert_eq!(tab.media_track(TrackKind::Video).is_some(), playable);
            assert!(tab.timeline_model.presentation.is_empty());
            engine.reduce(AppCommand::SetAnalysisView(AnalysisView::Video));
            let tab = engine.active_tab();
            assert_eq!(tab.analysis_view == AnalysisView::Video, playable);
            if playable {
                assert_eq!(tab.video_producer(), Some(FrameId(5)));
                assert!(tab.presentation_position().is_none());
            }
        }
    }

    #[test]
    fn av2_ivf_steps_preserve_sibling_outputs_without_using_the_record_clock() {
        let session = analyzer_inputs::Inputs::from_bytes(
            "svt.ivf",
            include_bytes!("../../../inputs/tests/svt-av2.ivf")
                .as_slice()
                .into(),
            None,
        )
        .unwrap();
        let track = session.frames[0].track_id;
        let (mut engine, _) = WorkspaceEngine::new(vec![("svt.ivf".into(), None, session)]);
        engine.reduce(AppCommand::SetAnalysisView(AnalysisView::Video));
        let tab = engine.active_tab();
        let steps: Vec<_> = tab.video_steps(track, None).collect();
        assert_eq!(steps.len(), 3);
        assert_eq!(steps.iter().map(|p| p.id.0).collect::<Vec<_>>(), [0, 1, 1]);
        assert!(tab.timeline_model.presentation.track(track).is_none());
        assert!(tab.presentation_position().is_none());
        for (index, step) in steps.iter().copied().enumerate() {
            let event = DisplayEventId(index as u32);
            assert_eq!(step.selection, VideoSelection::Display(event));
            assert_eq!(step.at, None);
            assert_eq!(tab.session.display_clock_record(event), Some(step.id));
            assert!(
                tab.video_steps(track, Some(step))
                    .eq(steps[index + 1..].iter().copied())
            );
        }
        assert_eq!(VideoStep::at_record(&tab.session, FrameId(1)), steps[2]);
        assert_eq!(
            VideoStep::at_selection(
                &tab.session,
                FrameId(1),
                VideoSelection::Picture(PictureId(2))
            ),
            steps[1]
        );
        for foreign in [
            VideoSelection::Display(DisplayEventId(0)),
            VideoSelection::Picture(PictureId(0)),
        ] {
            let invalid = VideoStep::at_selection(&tab.session, FrameId(1), foreign);
            assert_eq!(invalid.id, FrameId(1));
            assert!(invalid.command(&tab.session).is_none());
        }
        for (delta, event) in [(1, 1), (1, 2), (-1, 1), (-1, 0)] {
            engine.reduce(AppCommand::StepFrame(delta));
            let tab = engine.active_tab();
            let id = tab.current_video_pin().unwrap().frame;
            assert_eq!(crate::TimingPoint::for_preview(tab, id).unwrap().pts, None);
            assert_eq!(
                engine.active_tab().decode_selection,
                VideoSelection::Display(DisplayEventId(event))
            );
        }
        engine.reduce(AppCommand::StepFrame(1));
        let first = engine.active_tab().current_video_pin().unwrap();
        let pin = crate::VideoComparison::Pinned(first);
        let saved = serde_json::to_string(&pin).unwrap();
        assert_eq!(
            serde_json::from_str::<crate::VideoComparison>(&saved).unwrap(),
            pin
        );
        engine.reduce(AppCommand::SetVideoComparison(Some(pin)));
        engine.reduce(AppCommand::StepFrame(1));
        let second = engine.active_tab().current_video_pin().unwrap();
        assert_eq!(first.frame, second.frame);
        assert_ne!(first.selection, second.selection);
        for (from, pinned) in [(second, first), (first, second)] {
            engine.reduce(AppCommand::SwapPinnedFrame { from, pinned });
            assert_eq!(engine.active_tab().current_video_pin(), Some(pinned));
            assert_eq!(
                engine.active_tab().video_focus.comparison,
                Some(crate::VideoComparison::Pinned(from))
            );
        }
    }

    #[test]
    fn alignment_origin_preserves_the_reordered_picture_selected_by_its_slice() {
        use analyzer_core::EntityAnchor;
        let session = analyzer_inputs::Inputs::from_bytes(
            "reordered.ts",
            demo::build_reordered_vvc_ts(0, true),
            None,
        )
        .unwrap();
        let (mut engine, _) = WorkspaceEngine::new(vec![("reordered".into(), None, session)]);
        engine.reduce(AppCommand::SetAnalysisView(AnalysisView::Video));
        let session = &engine.active_tab().session;
        let graph = session.presentation();
        let trigger = graph
            .action(graph.display(DisplayEventId(0)).unwrap().trigger)
            .unwrap()
            .record;
        let slice = session.picture_references(trigger).unwrap().slices[0].sub_unit_id;
        let display = engine.active_tab().video_location("display:0").unwrap().0;
        let cases = [
            (
                AppCommand::SelectAnchor(EntityAnchor::SubUnit(slice)),
                434_866,
            ),
            (
                AppCommand::SelectAnchor(EntityAnchor::Frame(trigger)),
                268_033,
            ),
            (AppCommand::Locate(display), 268_033),
        ];
        for (command, pts) in cases {
            engine.reduce(command);
            let position = engine.active_tab().presentation_position().unwrap();
            assert_eq!(position.1, pts);
            engine.reduce(AppCommand::SetAnalysisView(AnalysisView::Audio));
            let tab = engine.active_tab();
            assert_eq!(tab.analysis_view, AnalysisView::Audio);
            assert_eq!(tab.alignment_origin(), Some((trigger, pts)));
            let audio = tab.presentation_position().unwrap();
            assert_ne!(audio.0, position.0);
            if pts == 434_866 {
                assert_eq!(audio.1 - pts, -4_300);
            }
            engine.reduce(AppCommand::SetAnalysisView(AnalysisView::Video));
            assert_eq!(engine.active_tab().presentation_position(), Some(position));
        }
    }

    #[test]
    fn vvc_b_pictures_step_by_actual_outputs_without_flushing_the_capture_tail() {
        let data = include_bytes!("../../../../codec/vvc/tests/vvenc-b.vvc");
        let session = analyzer_inputs::Inputs::from_bytes(
            "vvenc-b.vvc",
            data.as_slice().into(),
            Some(std::path::Path::new("vvenc-b.vvc")),
        )
        .unwrap();
        let track = session.tracks[0].id;
        let (mut engine, _) = WorkspaceEngine::new(vec![("vvenc".into(), None, session)]);
        let tab = engine.active_tab();
        let steps: Vec<_> = tab.video_steps(track, None).collect();
        // VVenC coded order starts with POC 7. Without EOB only 0..=6 have been released.
        assert_eq!(steps.len(), 7);
        for (index, picture) in [3, 2, 4, 1, 6, 5, 7].into_iter().enumerate() {
            let tab = engine.active_tab();
            let graph = tab.session.presentation();
            let event = graph.display(DisplayEventId(index as u32)).unwrap();
            let producer = graph
                .action(graph.picture(PictureId(picture)).unwrap().producer)
                .unwrap();
            let source = producer.record;
            assert_eq!(event.target, Ok(PictureId(picture)));
            assert_eq!(steps[index].id, graph.action(event.trigger).unwrap().record);
            assert_eq!(steps[index].at, None);
            let selection = VideoSelection::Picture(PictureId(picture));
            assert_eq!(
                VideoStep::at_selection(&tab.session, producer.record, selection),
                steps[index]
            );
            let command = if index == 0 {
                AppCommand::Locate(tab.video_location("display:0").unwrap().0)
            } else {
                AppCommand::StepFrame(1)
            };
            engine.reduce(command);
            assert_eq!(engine.active_tab().decode_selection, steps[index].selection);
            assert_eq!(engine.active_tab().video_producer(), Some(source));
            assert_eq!(
                engine
                    .active_tab()
                    .session
                    .picture_references(source)
                    .unwrap()
                    .poc,
                index as i64
            );
        }
        engine.reduce(AppCommand::StepFrame(1));
        assert_eq!(engine.active_tab().decode_selection, steps[6].selection);
        let tab = engine.active_tab();
        assert!(tab.video_location("display:7").is_none());
        let (location, producer) = tab.video_location("picture:0").unwrap();
        // POC 3 references the still-pending IDR at POC 7 in both lists.
        let delayed = tab.video_location("display:3").unwrap().0;
        engine.reduce(AppCommand::Locate(delayed));
        let slot = crate::ReferenceSlot {
            slice: 0,
            list: 0,
            index: 0,
        };
        let mode = crate::VideoComparison::Reference(slot);
        let from = engine.active_tab().video_producer().unwrap();
        assert_eq!(engine.active_tab().comparison_target(mode), Some(producer));
        engine.reduce(AppCommand::SetVideoComparison(Some(mode)));
        engine.reduce(AppCommand::FollowReference {
            from,
            slot,
            sample: None,
        });
        assert_eq!(engine.active_tab().current_video_pin(), Some(producer));
        engine.reduce(AppCommand::NavigateBack);
        assert_eq!(engine.active_tab().decode_selection, steps[3].selection);
        assert_eq!(engine.active_tab().video_focus.comparison, Some(mode));
        let tab = engine.active_tab();
        let trigger = tab.current_video_pin().unwrap().frame;
        let slice = tab.session.picture_references(trigger).unwrap().slices[0].sub_unit_id;
        engine.reduce(AppCommand::SelectAnchor(
            analyzer_core::EntityAnchor::SubUnit(slice),
        ));
        assert_eq!(engine.active_tab().video_producer(), Some(trigger));
        assert_eq!(engine.active_tab().video_focus.comparison, None);
        engine.reduce(AppCommand::Locate(location));
        let tab = engine.active_tab();
        assert_eq!(tab.current_video_pin(), Some(producer));
        assert_eq!(tab.presentation_position(), None);
        assert_eq!(tab.video_steps(track, None).count(), 7);
    }

    #[test]
    fn av2_show_existing_keeps_both_display_steps_for_one_picture() {
        let ivf = include_bytes!("../../../inputs/tests/svt-av2.ivf");
        let bytes = [&ivf[44..286], &[1, 8, 3, 0x30, 0xc0, 0x0c]].concat();
        let session = analyzer_inputs::Inputs::from_bytes(
            "repeat.av2",
            bytes.into(),
            Some(std::path::Path::new("repeat.av2")),
        )
        .unwrap();
        let graph = session.presentation();
        assert_eq!(graph.pictures().len(), 1);
        assert_eq!(graph.displays().len(), 2);
        let producer = graph.action(graph.pictures()[0].producer).unwrap();
        let (origin, track) = (producer.record, producer.track);
        let (mut engine, _) = WorkspaceEngine::new(vec![("repeat.av2".into(), None, session)]);
        assert!(engine.active_tab().view_available(AnalysisView::Video));
        engine.reduce(AppCommand::SetAnalysisView(AnalysisView::Video));
        assert_eq!(engine.active_tab().video_producer(), Some(origin));
        let (location, _) = engine.active_tab().video_location("display:0").unwrap();
        engine.reduce(AppCommand::Locate(location));
        let steps: Vec<_> = engine.active_tab().video_steps(track, None).collect();
        assert_eq!(steps.len(), 2);
        assert_ne!(steps[0].id, steps[1].id);
        for (delta, event) in [(1, 1), (-1, 0)] {
            engine.reduce(AppCommand::StepFrame(delta));
            let tab = engine.active_tab();
            assert_eq!(
                tab.decode_selection,
                VideoSelection::Display(DisplayEventId(event))
            );
            assert_eq!(tab.video_producer(), Some(origin));
            assert_eq!(
                tab.current_video_pin().unwrap().frame,
                steps[event as usize].id
            );
            assert_eq!(tab.presentation_position(), None);
        }
    }

    #[test]
    fn implicit_timed_steps_use_the_original_sample_and_keep_the_trigger_for_decoding() {
        let open = |entry, fragmented| {
            let data = demo::build_av2_mp4(entry, fragmented);
            analyzer_inputs::Inputs::from_bytes("svt.mp4", data, None).unwrap()
        };
        let session = open(demo::Av2SampleEntryKind::Av02, false);
        let secondary = open(demo::Av2SampleEntryKind::Au02, true);
        let graph = session.presentation();
        let [first, earlier, release] = [0, 1, 2].map(|index| {
            let picture = graph.picture(PictureId(index)).unwrap();
            graph.action(picture.producer).unwrap().record
        });
        assert!(first < earlier && earlier < release);
        // au02 has a separate activation after its declaration. Only the
        // picture timeline, not the physical record numbers, matches av02.
        let graph = secondary.presentation();
        let trigger = graph.display(DisplayEventId(2)).unwrap().trigger;
        let second_release = graph.action(trigger).unwrap().record;
        assert_ne!(second_release, release);
        let track = session.frame(first).unwrap().track_id;
        let (mut engine, _) = WorkspaceEngine::new(vec![
            ("svt.mp4".into(), None, session),
            ("comparison.mp4".into(), None, secondary),
        ]);
        engine.reduce(AppCommand::SetAnalysisView(AnalysisView::Video));
        engine.reduce(AppCommand::SetSecondaryTab(Some(engine.tabs[1].id)));
        engine.reduce(AppCommand::SetSyncLink(crate::SyncLink {
            mode: crate::SyncMode::Pts,
            locked: true,
        }));
        // The last interval is timed by the earlier sample, but its
        // picture becomes available only at the next sample.
        let tab = engine.active_tab_mut();
        tab.select_time_range(80_000, 119_999);
        assert_eq!(
            tab.frame_range(),
            Some((earlier.0 as usize, release.0 as usize))
        );
        tab.clear_range();
        let tab = engine.active_tab();
        let steps: Vec<_> = tab.video_steps(track, None).collect();
        assert_eq!(steps.len(), 3);
        for (index, (record, clock)) in [(first, first), (release, release), (release, earlier)]
            .into_iter()
            .enumerate()
        {
            let event = DisplayEventId(index as u32);
            let step = steps[index];
            assert_eq!(step.id, record);
            assert_eq!(step.at, Some(index as i64 * 40_000));
            assert_eq!(step.display(), Some(event));
            assert_eq!(tab.session.display_clock_record(event), Some(clock));
            assert!(
                tab.video_steps(track, Some(step))
                    .eq(steps[index + 1..].iter().copied())
            );
        }
        assert_eq!(
            VideoStep::at_selection(&tab.session, earlier, VideoSelection::Picture(PictureId(1))),
            steps[2]
        );
        for event in [2, 1] {
            let target = crate::TimeTarget {
                track,
                pts_ms: i64::from(event) * 40,
            };
            assert_eq!(
                engine.active_tab().resolve_time(target),
                crate::TimeMatch::Nearest(release)
            );
            engine.reduce(AppCommand::Locate(crate::Location::Time(target)));
            assert_eq!(
                engine.active_tab().decode_selection,
                VideoSelection::Display(DisplayEventId(event))
            );
            assert_eq!(
                engine.active_tab().presentation_position(),
                Some((track, i64::from(event) * 40_000))
            );
            let point = crate::TimingPoint::for_preview(engine.active_tab(), release).unwrap();
            assert_eq!(point.id, if event == 2 { earlier } else { release });
            assert_eq!(point.pts, Some(i64::from(event) * 40_000));
            let secondary = engine.secondary_tab().unwrap();
            assert_eq!(secondary.selection.selected_frame, Some(second_release));
            assert_eq!(
                secondary.decode_selection,
                engine.active_tab().decode_selection
            );
            let matched = engine.comparison_match().unwrap();
            assert!(matched.is_selected(secondary));
            assert_eq!(matched.delta, 0);
        }
    }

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
            selection: VideoStep::at_record(&tab.session, FrameId(7)).selection,
            at: None,
        };
        let next = tab.video_steps(video, Some(start)).next().unwrap();
        assert_eq!(
            next,
            VideoStep {
                id: FrameId(9),
                selection: VideoStep::at_record(&tab.session, FrameId(9)).selection,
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
        let lanes = PresentationLanes {
            video: Some(video),
            audio: vec![track],
        };
        // Audio #6 starts before the drag but still plays at 54 ms.
        assert_eq!(track.hit(54_000).unwrap().id, FrameId(6));
        assert_eq!(lanes.records(66_000, 54_000, Some), Some((6, 9)));
        assert_eq!(
            PresentationLanes {
                video: Some(video),
                audio: Vec::new()
            }
            .records(66_000, 54_000, Some),
            Some((7, 9))
        );
        assert_eq!(
            lanes.records(66_000, 54_000, |id| (id == FrameId(9)).then_some(id)),
            Some((9, 9))
        );
        assert_eq!(lanes.records(1_000, 4_000, Some), Some((4, 4)));
        assert_eq!(lanes.records(1_000, 4_000, |_| None), None);
        assert_eq!(lanes.records(126_000, 140_000, Some), None);
    }
}
