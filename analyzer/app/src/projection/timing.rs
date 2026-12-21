//! All clock values refer to one track. The window is bounded in record order,
//! including before a timestamp rollback. Sorting changes the lower row only.
use std::borrow::Cow;

use analyzer_core::{AnalysisSession, FrameId, FrameKind, TrackId};
use rust_i18n::t;

use crate::{SessionState, TimelineAxisMode as Axis};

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
    pub fn new(session: &AnalysisSession, id: FrameId) -> Option<Self> {
        let f = session.frame(id)?;
        let pts = session.frame_time(id).map(|t| t.micros());
        // The RTP media clock and IVF timestamps are not DTS. The
        // demuxer's nominal timestamps for elementary streams aren't clocks.
        let dts = session.decode_time_us(id);
        let arrival = if session.has_packet_arrivals {
            f.packet_ids
                .first()
                .and_then(|id| session.packet(*id))
                .map(|p| p.arrival_us)
        } else {
            None
        };
        Some(Self {
            id,
            track: f.track_id,
            dts,
            pts,
            arrival,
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
    pub selected: usize,
    pub clock: Axis,
    pub available: Vec<Axis>,
    pub previous: Option<TimingPoint>,
}

impl TimingWindow {
    pub fn selected(&self) -> &TimingPoint {
        &self.points[self.selected]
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

/// Keep visible records under the pointer. Only recenter on a jump outside
/// the window, and always fill the last window when fewer records remain.
pub(super) fn timing_range(
    len: usize,
    selected: usize,
    count: usize,
    first: Option<usize>,
) -> Option<std::ops::Range<usize>> {
    if selected >= len {
        return None;
    }
    let count = count.clamp(1, 31).min(len);
    let start = first
        .filter(|&start| start <= selected && selected - start < count)
        .unwrap_or_else(|| selected.saturating_sub(count / 2))
        .min(len - count);
    Some(start..start + count)
}

pub fn timing_window(
    tab: &SessionState,
    count: usize,
    first: Option<FrameId>,
) -> Option<TimingWindow> {
    let session = &tab.session;
    let id = tab.inspected_frame()?;
    let current = session.frame(id)?;
    let frames = session.track_frames(current.track_id);
    let index = frames.partition_point(|&fid| fid < id);
    if frames.get(index) != Some(&id) {
        return None;
    }
    let first = first.and_then(|id| {
        let start = frames.partition_point(|&fid| fid < id);
        (frames.get(start) == Some(&id)).then_some(start)
    });
    let range = timing_range(frames.len(), index, count, first)?;
    let points: Vec<_> = frames
        .range(range)
        .filter_map(|&fid| TimingPoint::new(session, fid))
        .collect();
    let selected = points.iter().position(|p| p.id == id)?;
    let available: Vec<_> = [
        Axis::Source,
        Axis::Decode,
        Axis::Presentation,
        Axis::Arrival,
        Axis::PictureOrder,
    ]
    .into_iter()
    .filter(|&a| points[selected].value(a).is_some())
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
        let after = timing_window(&tab, 5, Some(before.points[0].id)).unwrap();
        assert_eq!(after.selected, 4);
        assert!(
            before
                .points
                .iter()
                .map(|p| p.id)
                .eq(after.points.iter().map(|p| p.id))
        );
        tab.select_anchor(EntityAnchor::Frame(ids[7]), true);
        let outside = timing_window(&tab, 5, Some(after.points[0].id)).unwrap();
        assert_eq!(outside.selected().id, ids[7]);
        assert_ne!(outside.points[0].id, ids[0]);

        tab.select_anchor(EntityAnchor::Frame(FrameId(4)), true);
        let grid = tab.interleave_window(5, None).unwrap();
        tab.select_anchor(EntityAnchor::Frame(FrameId(6)), true);
        let next = tab
            .interleave_window(5, Some(grid.records[0].point.id))
            .unwrap();
        assert_eq!(next.selected, 4);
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
        assert_eq!(model.points[model.selected].id, id);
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
