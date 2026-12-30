//! All clock values refer to one track. The window is bounded in record order,
//! including before a timestamp rollback. Sorting changes the lower row only.
use std::borrow::Cow;

use analyzer_core::{AnalysisSession, FrameId, FrameKind, TrackId};
use rust_i18n::t;

use crate::{SessionState, TimelineAxisMode as Axis, TimingMode};

impl Axis {
    pub fn label(self) -> Cow<'static, str> {
        match self {
            Self::Source => t!("timing_index"),
            Self::Decode => "DTS".into(),
            Self::Presentation => "PTS".into(),
            Self::Arrival => t!("timing_arrival"),
            Self::PictureOrder => "POC".into(),
        }
    }
}

/// A captured first event can legitimately arrive at zero. For imported
/// events without an arrival clock the default zero is unmeasured.
pub fn event_time(session: &AnalysisSession, timestamp_us: i64) -> Option<String> {
    (session.has_packet_arrivals || timestamp_us != 0).then(|| format_micros(timestamp_us))
}

pub fn format_micros(us: i64) -> String {
    if us % 1000 == 0 {
        format!("{} ms", us / 1000)
    } else {
        format!(
            "{}{}.{:03} ms",
            if us < 0 { "−" } else { "" },
            us.unsigned_abs() / 1000,
            us.unsigned_abs() % 1000
        )
    }
}

#[derive(Clone, Debug)]
pub struct TimingPoint {
    pub id: FrameId,
    pub track: TrackId,
    pub dts: Option<i64>,
    pub pts: Option<i64>,
    pub arrival: Option<i64>,
    pub poc: Option<i64>,
    pub gop: u32,
    pub key: bool,
    pub damaged: bool,
    pub propagated: bool,
    pub packets: usize,
}

impl TimingPoint {
    /// Use the sample that timestamps the selected display. A group clock
    /// without a bound display time cannot supply a picture PTS.
    pub fn for_preview(tab: &SessionState, id: FrameId) -> Option<Self> {
        let Some(pin) = tab.current_video_pin().filter(|pin| pin.frame == id) else {
            return Self::new(&tab.session, id);
        };
        let step = crate::VideoStep::at_selection(&tab.session, id, pin.selection);
        let mut point = Self::new(&tab.session, step.clock_record(&tab.session))?;
        point.pts = point.pts.and(step.at);
        Some(point)
    }

    pub fn new(session: &AnalysisSession, id: FrameId) -> Option<Self> {
        let f = session.frame(id)?;
        Some(Self {
            id,
            track: f.track_id,
            dts: session.decode_time_us(id),
            pts: session.presentation_time_us(id),
            arrival: session.earliest_arrival_us(id),
            poc: session.picture_references(id).map(|pic| pic.poc),
            gop: f.gop_index,
            key: f.kind == FrameKind::VideoKey,
            damaged: f.is_corrupted,
            propagated: f.is_error_propagated,
            packets: f.packet_ids.len(),
        })
    }

    pub fn value(&self, clock: Axis) -> Option<i64> {
        match clock {
            Axis::Source => Some(self.id.0 as i64),
            Axis::Decode => self.dts,
            Axis::Presentation => self.pts,
            Axis::Arrival => self.arrival,
            Axis::PictureOrder => self.poc,
        }
    }

    pub fn readout(&self, clock: Axis) -> String {
        let Some(value) = self.value(clock) else {
            return "—".into();
        };
        match clock {
            Axis::Source => format!("#{value}"),
            Axis::PictureOrder => format!("POC {value}"),
            _ => format_micros(value),
        }
    }
}

#[derive(Clone, Debug)]
pub struct TimingWindow {
    pub points: Vec<TimingPoint>,
    pub order: Vec<usize>,
    focus: TimingPoint,
    pub selected: Option<usize>,
    pub clock: Axis,
    pub available: Vec<Axis>,
    pub previous: Option<TimingPoint>,
}

impl TimingWindow {
    pub fn selected(&self) -> &TimingPoint {
        &self.focus
    }
    pub fn delta(&self, clock: Axis) -> Option<i64> {
        self.selected()
            .value(clock)?
            .checked_sub(self.previous.as_ref()?.value(clock)?)
    }
}

/// The previous media record is determined in source order and never
/// crosses a track boundary. Shared by issue summaries and the timing view.
pub fn previous_media(session: &AnalysisSession, id: FrameId) -> Option<TimingPoint> {
    let frames = session.track_frames(session.frame(id)?.track_id);
    let index = frames.partition_point(|&fid| fid < id);
    frames
        .range(..index)
        .rev()
        .find(|&&fid| {
            session.frame(fid).is_some_and(|f| {
                matches!(
                    f.kind,
                    FrameKind::VideoKey | FrameKind::VideoDelta | FrameKind::Audio
                )
            })
        })
        .and_then(|&fid| TimingPoint::new(session, fid))
}

/// A rank in these rows is a viewport coordinate, never a frame id.
/// Both axes share the filtered source order, even when time goes backwards.
#[derive(Clone, Copy)]
pub enum TimingRows<'a> {
    Interleaved(&'a [(FrameId, bool)]),
    Track(&'a [FrameId]),
}

impl SessionState {
    pub fn timing_rows(&self, mode: TimingMode) -> TimingRows<'_> {
        if mode == TimingMode::Track {
            let ids = self
                .inspected_frame()
                .and_then(|id| self.session.frame(id))
                .map(|f| self.filter.track_rows(f.track_id))
                .unwrap_or_default();
            TimingRows::Track(ids)
        } else {
            TimingRows::Interleaved(&self.filter.visible_frame_ids)
        }
    }
}

impl TimingRows<'_> {
    pub fn len(self) -> usize {
        match self {
            Self::Interleaved(rows) => rows.len(),
            Self::Track(ids) => ids.len(),
        }
    }

    pub fn is_empty(self) -> bool {
        self.len() == 0
    }

    pub fn get(self, row: usize) -> Option<FrameId> {
        match self {
            Self::Interleaved(rows) => rows.get(row).map(|&(id, _)| id),
            Self::Track(ids) => ids.get(row).copied(),
        }
    }

    pub fn rank(self, id: FrameId) -> usize {
        match self {
            Self::Interleaved(rows) => rows.partition_point(|&(f, _)| f < id),
            Self::Track(ids) => ids.partition_point(|&f| f < id),
        }
    }

    pub(super) fn window(
        self,
        selected: Option<FrameId>,
        count: usize,
        first: Option<usize>,
    ) -> std::ops::Range<usize> {
        let count = count.clamp(1, 31).min(self.len());
        let start = first
            .unwrap_or_else(|| selected.map_or(0, |id| self.rank(id).saturating_sub(count / 2)))
            .min(self.len() - count);
        start..start + count
    }
}

pub fn timing_window(
    tab: &SessionState,
    count: usize,
    first: Option<usize>,
) -> Option<TimingWindow> {
    let session = &tab.session;
    let id = tab.inspected_frame()?;
    let current = session.frame(id)?;
    let focus = TimingPoint::new(session, id)?;
    let rows = tab.timing_rows(TimingMode::Track);
    let points: Vec<_> = rows
        .window(Some(id), count, first)
        .filter_map(|row| TimingPoint::new(session, rows.get(row)?))
        .collect();
    let selected = points.iter().position(|p| p.id == id);
    let available: Vec<_> = [
        Axis::Source,
        Axis::Decode,
        Axis::Presentation,
        Axis::Arrival,
        Axis::PictureOrder,
    ]
    .into_iter()
    .filter(|&a| focus.value(a).is_some())
    .collect();
    let clock = if available.contains(&tab.timeline_axis) {
        tab.timeline_axis
    } else if available.contains(&Axis::Presentation) {
        Axis::Presentation
    } else if available.contains(&Axis::PictureOrder) {
        Axis::PictureOrder
    } else {
        Axis::Source
    };
    let mut order: Vec<_> = (0..points.len())
        .filter(|&i| points[i].value(clock).is_some())
        .collect();
    order.sort_by_key(|&i| {
        (
            if clock == Axis::PictureOrder {
                points[i].gop
            } else {
                0
            },
            points[i].value(clock),
            points[i].id,
        )
    });
    // Skip configuration records. Use adjacent media on this track even if
    // the record list is filtered or the predecessor is outside the viewport.
    let previous = match current.kind {
        FrameKind::VideoKey | FrameKind::VideoDelta | FrameKind::Audio => {
            previous_media(session, id)
        }
        _ => None,
    };
    Some(TimingWindow {
        points,
        order,
        selected,
        focus,
        clock,
        available,
        previous,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::SessionId;
    use analyzer_inputs::{EntityAnchor, demo};

    #[test]
    fn arrival_uses_the_earliest_captured_fragment_even_at_zero() {
        use analyzer_core::PacketId;

        let mut session = demo::http_flv_demo(demo::build_demo_flv_bytes()).unwrap();
        let id = session.frames[0].id;
        session.frames[0].packet_ids = vec![PacketId(1), PacketId(0)];
        session.packets[1].arrival_us = 50;
        session.packets[0].arrival_us = 0;
        assert_eq!(TimingPoint::new(&session, id).unwrap().arrival, None);
        session.has_packet_arrivals = true;
        assert_eq!(TimingPoint::new(&session, id).unwrap().arrival, Some(0));
        session.frames[0].packet_ids.clear();
        assert_eq!(TimingPoint::new(&session, id).unwrap().arrival, None);
    }

    #[test]
    fn presentation_requires_a_supported_clock_and_a_representable_timestamp() {
        let mut session = demo::http_flv_demo(demo::build_demo_flv_bytes()).unwrap();
        let id = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoKey)
            .unwrap()
            .id;
        let index = id.0 as usize;
        let pts = session.frames[index].pts_ms;
        assert_eq!(
            TimingPoint::new(&session, id).unwrap().pts,
            Some(pts * 1000)
        );
        session.frames[index].pts_ms = i64::MAX;
        assert_eq!(TimingPoint::new(&session, id).unwrap().pts, None);
        session.frames[index].pts_ms = pts;
        session.format = analyzer_inputs::formats::AV1_OBU;
        assert!(session.frame_time(id).is_some());
        assert_eq!(TimingPoint::new(&session, id).unwrap().pts, None);
    }

    #[test]
    fn selecting_a_visible_record_keeps_the_same_track_and_interleave_columns() {
        let session = demo::http_flv_demo(demo::build_demo_flv_bytes()).unwrap();
        let track = session
            .tracks
            .iter()
            .map(|t| session.track_frames(t.id))
            .max_by_key(|frames| frames.len())
            .unwrap();
        let ids: Vec<_> = track.range(..8).copied().collect();
        let (mut tab, _) = SessionState::new(SessionId(7), "demo".into(), None, false, session);
        tab.select_anchor(EntityAnchor::Frame(ids[2]), true);
        let before = timing_window(&tab, 5, None).unwrap();
        tab.select_anchor(EntityAnchor::Frame(ids[4]), true);
        let after = timing_window(&tab, 5, Some(0)).unwrap();
        assert_eq!(after.selected, Some(4));
        assert!(
            before
                .points
                .iter()
                .map(|p| p.id)
                .eq(after.points.iter().map(|p| p.id))
        );
        tab.select_anchor(EntityAnchor::Frame(ids[7]), true);
        let scrolled = timing_window(&tab, 5, Some(0)).unwrap();
        assert!(scrolled.selected.is_none());
        assert_eq!(scrolled.selected().id, ids[7]);
        let outside = timing_window(&tab, 5, None).unwrap();
        assert_eq!(outside.selected().id, ids[7]);
        assert_ne!(outside.points[0].id, ids[0]);

        tab.select_anchor(EntityAnchor::Frame(FrameId(4)), true);
        let grid = tab.interleave_window(5, None).unwrap();
        tab.select_anchor(EntityAnchor::Frame(FrameId(6)), true);
        let next = tab.interleave_window(5, Some(2)).unwrap();
        assert_eq!(next.selected, Some(4));
        assert!(
            grid.records
                .iter()
                .map(|r| r.point.id)
                .eq(next.records.iter().map(|r| r.point.id))
        );
    }

    #[test]
    fn repeated_sequence_header_does_not_report_a_decode_clock_rollback() {
        let bytes = demo::build_demo_flv_bytes();
        let original =
            analyzer_inputs::Inputs::from_bytes("demo.flv", bytes.clone(), None).unwrap();
        // Include the sequence header's trailing PreviousTagSize.
        let mut repeated = bytes.to_vec();
        repeated.extend_from_slice(
            &bytes[original.frames[1].byte_range.start..original.frames[2].byte_range.start],
        );
        let session =
            analyzer_inputs::Inputs::from_bytes("repeat.flv", repeated.into(), None).unwrap();
        let config = session.frames.last().unwrap();
        assert_eq!(config.kind, FrameKind::Config);
        let id = config.id;
        assert!(previous_media(&session, id).unwrap().dts.unwrap() > 0);
        let (mut tab, _) = SessionState::new(SessionId(1), "repeat".into(), None, false, session);
        tab.analysis_view = crate::AnalysisView::Timing;
        tab.select_anchor(EntityAnchor::Frame(id), true);
        let window = timing_window(&tab, 1, None).unwrap();
        assert_eq!(window.selected().dts, Some(0));
        assert!(window.previous.is_none());
        assert_eq!(window.delta(Axis::Decode), None);
        assert_ne!(tab.context_guide().title, "DTS regression");
    }

    #[test]
    fn rollback_reorders_the_clock_row_without_changing_identity_or_crossing_tracks() {
        let session = demo::http_flv_demo(demo::build_demo_flv_bytes()).unwrap();
        let id = session
            .diagnostics
            .iter()
            .find(|d| d.code == "DTS_ROLLBACK")
            .unwrap()
            .frame_id
            .unwrap();
        let (mut tab, _) = SessionState::new(SessionId(10), "demo".into(), None, false, session);
        tab.select_anchor(EntityAnchor::Frame(id), true);
        let model = timing_window(&tab, 7, None).unwrap();
        assert_eq!(model.clock, Axis::Decode);
        assert!(model.delta(Axis::Decode).unwrap() < 0);
        assert!(!model.available.contains(&Axis::Arrival));
        assert!(
            model
                .points
                .iter()
                .all(|p| p.track == model.selected().track)
        );
        assert_ne!(model.order, (0..model.points.len()).collect::<Vec<_>>());
        assert_eq!(model.points[model.selected.unwrap()].id, id);
        assert!(tab.session.next_clean_keyframe(id).is_some());
        tab.timeline_axis = Axis::Source;
        let plain = timing_window(&tab, 1000, None).unwrap();
        assert!(plain.order.is_sorted());
        assert_eq!(tab.selection.selected_frame, Some(id));
        assert!(plain.points.len() <= 31);
        assert_eq!(format_micros(-450), "−0.450 ms");
    }
    #[test]
    fn presentation_steps_keep_the_track_and_have_a_stable_tie_break() {
        let session = demo::http_flv_demo(demo::build_demo_flv_bytes()).unwrap();
        let id = session
            .diagnostics
            .iter()
            .find(|d| d.code == "DTS_ROLLBACK")
            .unwrap()
            .frame_id
            .unwrap();
        let here = session.frame(id).unwrap();
        let later = session.step_presentation(id, 1, |_| true).unwrap();
        let prev = session.step_presentation(later, -1, |_| true);
        assert_eq!(prev, Some(id));
        assert!(later < id);
        assert!(session.frame(later).unwrap().pts_ms > here.pts_ms);
        assert_eq!(session.frame(later).unwrap().track_id, here.track_id);
        assert_ne!(
            session.step_presentation(id, 1, |f| f != later),
            Some(later)
        );
        assert!(session.step_presentation(id, 0, |_| true).is_none());
    }
}
