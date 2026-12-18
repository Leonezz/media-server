//! Preserve the framework's own clock. A journal drain may be many frames
//! later, and nested views finish before their containing draw.
use std::{
    thread::ThreadId,
    time::{Duration, Instant},
};

use gpui::profiler::{
    ViewPhase,
    journal::{
        ForegroundEvent as Event, ForegroundJournalEntry as Entry, FrameSkipReason,
        IntervalBoundary,
    },
};
use smallvec::SmallVec;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) enum Track {
    Gpui,
    Thread(ThreadId),
    Wait,
}

#[derive(Default)]
pub(super) struct Fields(pub SmallVec<[(&'static str, u64); 6]>);

impl Fields {
    pub fn set(&mut self, key: &'static str, value: u64) {
        if let Some(field) = self.0.iter_mut().find(|(k, _)| *k == key) {
            field.1 = value;
        } else {
            self.0.push((key, value));
        }
    }
}

pub(super) struct Mark {
    pub track: Track,
    pub name: &'static str,
    pub start: Instant,
    pub end: Option<Instant>,
    pub fields: Fields,
}

impl Mark {
    pub fn new(track: Track, name: &'static str, start: Instant) -> Self {
        Self {
            track,
            name,
            start,
            end: None,
            fields: Fields::default(),
        }
    }

    pub fn field(mut self, name: &'static str, value: u64) -> Self {
        self.fields.set(name, value);
        self
    }

    fn duration(self, name: &'static str, duration: Duration) -> Self {
        self.field(name, duration.as_nanos() as u64)
    }

    fn interval(name: &'static str, start: Instant, end: Instant) -> Self {
        Self {
            end: Some(end),
            ..Self::new(Track::Gpui, name, start)
        }
    }

    pub fn from_gpui(entry: Entry) -> Option<Self> {
        Some(match entry {
            Entry::Event(event) => {
                let interval = |name| Self::interval(name, event.start_time(), event.end_time());
                match event {
                    Event::Input(t) => {
                        interval(t.kind).field("invalidated", t.caused_invalidation.into())
                    }
                    Event::Action(t) => interval(t.name),
                    Event::View(t) => interval(t.name).duration(
                        match t.phase {
                            ViewPhase::RequestLayout => "self_layout_ns",
                            ViewPhase::Prepaint => "self_prepaint_ns",
                            ViewPhase::Paint => "self_paint_ns",
                        },
                        t.self_duration,
                    ),
                    // GPUI records durations only. Do not manufacture phase timestamps.
                    Event::Draw(t) => interval("Draw")
                        .field("window", t.window_id.as_u64())
                        .field("invalidations", t.invalidations)
                        .duration("request_layout_ns", t.phases.request_layout)
                        .duration("prepaint_ns", t.phases.prepaint)
                        .duration("paint_ns", t.phases.paint),
                    Event::Present(t) => interval("Submit").field("window", t.window_id.as_u64()),
                    Event::TaskPoll(_) => interval("Foreground task"),
                    // The enclosing time range may contain gaps between individual polls.
                    Event::SmallPolls(t) => {
                        Self::new(Track::Gpui, "Short foreground tasks", t.until)
                            .field("polls", t.summary.count)
                            .duration("work_ns", t.summary.total)
                    }
                }
            }
            Entry::Boundary(IntervalBoundary::Presented(t)) => {
                let submitted = t.presentation.present_start;
                let mut mark = Self::interval("Submit", submitted, t.presentation.present_end)
                    .field("window", t.frame.window_id.as_u64());
                if let Some(latency) = t.dirty_to_present_duration() {
                    mark = mark.duration("dirty_to_submit_ns", latency);
                }
                if let Some(refresh) = t.frame.refresh_interval.filter(|d| !d.is_zero()) {
                    mark = mark.duration("refresh_ns", refresh);
                    if let Some(missed) = t.frame.missed_refreshes(submitted) {
                        mark = mark.field("missed_refreshes", missed);
                    }
                }
                mark
            }
            Entry::Boundary(IntervalBoundary::FrameSkipped(t)) => {
                let name = match t.reason {
                    FrameSkipReason::NoRenderNeeded => return None,
                    FrameSkipReason::InactiveFrameRateLimit => "Inactive window",
                    FrameSkipReason::ThermalFrameRateLimit => "Thermal throttle",
                    FrameSkipReason::LowPowerFrameRateLimit => "Low power throttle",
                    FrameSkipReason::AnimationFrameRateLimit => "Animation throttle",
                };
                Self::new(Track::Gpui, name, t.at).field("window", t.window_id.as_u64())
            }
            Entry::Boundary(IntervalBoundary::PowerTransition { ended_at }) => {
                Self::new(Track::Gpui, "Power transition", ended_at)
            }
            Entry::ReentrantFrameSkipped { window_id, at } => {
                Self::new(Track::Gpui, "Deferred frame", at).field("window", window_id.as_u64())
            }
            Entry::PlatformSignal(t) => {
                Self::interval("Frame callback delay", t.signal_at?, t.handled_at)
                    .field("window", t.window_id.as_u64())
            }
            Entry::FrameState(_)
            | Entry::Boundary(IntervalBoundary::Idle { .. })
            | Entry::Discontinuity { .. } => return None,
        })
    }
}
