use crossterm::event::KeyCode;
use ratatui::{Frame, layout::Rect, style::Style, text::Line, widgets::Paragraph};

use analyzer_app::{
    SessionState, TimingMode, TimingPoint, event_time, format_micros, frame_badge, timing_window,
};
use analyzer_core::FrameId;

use super::{Anchor, Axis, Browser, List, hidden, line_at, row_style, viewport};
use crate::ui::{ACCENT, DIM, WARNING, clean, panel, wrap_lines};

fn axis_name(axis: Axis) -> &'static str {
    match axis {
        Axis::Source => "Source",
        Axis::Decode => "DTS",
        Axis::Presentation => "PTS",
        Axis::Arrival => "Arrival",
        Axis::PictureOrder => "POC",
    }
}

/// The viewport stays in filtered source order, even on a timestamp rollback.
/// The chosen clock gets the first available column on narrow terminals.
struct Columns {
    source_width: usize,
    track_width: usize,
    show_kind: bool,
    axes: Vec<Axis>,
    width: usize,
}

impl Columns {
    fn new(tab: &SessionState, width: u16, axis: Axis) -> Self {
        let source_width = (tab.session.frames.len().to_string().len() + 1).max(6);
        let track_width = (tab.session.tracks.len().to_string().len() + 1).max(3);
        let show_kind = width >= 38;
        let fixed = 4 + source_width + track_width + if show_kind { 5 } else { 0 };
        let free = usize::from(width).saturating_sub(fixed);
        let mut axes = vec![
            Axis::Decode,
            Axis::Presentation,
            Axis::Arrival,
            Axis::PictureOrder,
        ];
        if axis != Axis::Source {
            axes.sort_by_key(|&a| a != axis);
        }
        axes.truncate(if free < 6 { 0 } else { (free / 13).max(1) });
        let width = (free / axes.len().max(1)).saturating_sub(1).min(22);
        Self {
            source_width,
            track_width,
            show_kind,
            axes,
            width,
        }
    }

    fn render(&self, marker: &str, point: Option<&TimingPoint>, kind: &str) -> String {
        use std::fmt::Write;

        let record = point.map_or_else(|| "Source".into(), |p| format!("#{}", p.id.0));
        let track = point.map_or_else(|| "Trk".into(), |p| format!("T{}", p.track.0));
        let mut line = format!(
            "{marker} {record:<0$} {track:<1$}",
            self.source_width, self.track_width,
        );
        if self.show_kind {
            write!(line, " {kind:<4}").expect("write to string");
        }
        for &axis in &self.axes {
            let cell = match point {
                Some(p) => match p.value(axis) {
                    None => "—".to_owned(),
                    Some(n) if axis == Axis::PictureOrder => n.to_string(),
                    Some(n) => format_micros(n).trim_end_matches(" ms").to_owned(),
                },
                None if axis == Axis::PictureOrder => "POC".to_owned(),
                None if self.width < 10 => match axis {
                    Axis::Arrival => "Arr".to_owned(),
                    _ => axis_name(axis).to_owned(),
                },
                None => format!("{} ms", axis_name(axis)),
            };
            // Never show a truncated number as though it were a measurement.
            let value = if cell.chars().count() > self.width {
                "…"
            } else {
                &cell
            };
            write!(line, " {:>width$}", value, width = self.width).expect("write to string");
        }
        line
    }
}

impl Browser {
    pub(crate) fn detail_key(&mut self, key: KeyCode) {
        self.detail_start = match key {
            KeyCode::Home => 0,
            KeyCode::End => usize::MAX,
            KeyCode::Up => self.detail_start.saturating_sub(1),
            KeyCode::Down => self.detail_start.saturating_add(1),
            KeyCode::PageUp => self.detail_start.saturating_sub(self.detail_page.max(1)),
            KeyCode::PageDown => self.detail_start.saturating_add(self.detail_page.max(1)),
            _ => self.detail_start,
        };
    }

    pub(crate) fn render_timing(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        tab: &SessionState,
        focused: bool,
    ) {
        self.sync(tab);
        let rows = tab.timing_rows(TimingMode::Interleave);
        let axis = timing_window(tab, 1, None).map_or(tab.timeline_axis, |w| w.clock);
        let clock = if axis == tab.timeline_axis {
            axis_name(axis).to_owned()
        } else {
            format!("{} → {}", axis_name(tab.timeline_axis), axis_name(axis))
        };
        let title = format!("Timing · {clock} · source order · ms");
        let inner = panel(frame, area, &title, focused);
        let height = inner.height.saturating_sub(1);
        self.timing_page = height.into();
        if inner.is_empty() {
            return;
        }
        if rows.is_empty() {
            let reason = if tab.session.frames.is_empty() {
                "No media records"
            } else {
                "No records match"
            };
            frame.render_widget(Line::styled(reason, DIM), inner);
            return;
        }
        let current = self.index.current(tab, List::Records);
        let preview = self.preview_row(List::Records);
        let columns = Columns::new(tab, inner.width, axis);
        frame.render_widget(
            Line::styled(columns.render(" ", None, "Kind"), DIM),
            line_at(inner, 0),
        );
        let visible = viewport(
            &mut self.timing_start,
            preview.or(current),
            rows.len(),
            height,
        );
        for (y, row) in visible.enumerate() {
            let Some(id) = rows.get(row) else { continue };
            let Some(point) = TimingPoint::new(&tab.session, id) else {
                continue;
            };
            let Some(record) = tab.session.frame(id) else {
                continue;
            };
            let style = if point.damaged || tab.session.has_actionable_frame_issue(id) {
                WARNING
            } else if !tab.filter.visible_frame_ids[row].1 {
                DIM
            } else {
                Style::default()
            };
            let (marker, style) = row_style(row, preview, current, style);
            let text = columns.render(marker, Some(&point), frame_badge(&tab.session, record));
            frame.render_widget(Line::styled(text, style), line_at(inner, y + 1));
        }
    }

    pub(crate) fn render_detail(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        tab: &SessionState,
        focused: bool,
    ) {
        self.sync(tab);
        let title = if hidden(tab) {
            "Selection · hidden by filter"
        } else {
            "Selection"
        };
        let inner = panel(frame, area, title, focused);
        if inner.is_empty() {
            return;
        }
        let mut lines = Vec::new();
        selection_detail(tab, &mut lines);
        if let Some(id) = tab.inspected_frame() {
            record_detail(tab, id, &mut lines);
        }
        let mut rows = wrap_lines(lines, inner.width.into());
        self.detail_page = inner.height.into();
        self.detail_start = self
            .detail_start
            .min(rows.len().saturating_sub(self.detail_page));
        frame.render_widget(Paragraph::new(rows.split_off(self.detail_start)), inner);
    }
}

fn selection_detail(tab: &SessionState, out: &mut Vec<Line<'static>>) {
    let s = &tab.session;
    match tab.selection.anchor {
        Anchor::Frame(_) => {}
        Anchor::SubUnit(id) => out.push(Line::styled(format!("Unit #{}", id.0), ACCENT)),
        Anchor::ContainerHeader => {
            out.push(Line::styled("Container header", ACCENT));
            if let Some(range) = &s.container_header_range {
                out.push(format!("Source {}..{} B", range.start, range.end).into());
            }
        }
        Anchor::SourceBytes(offset) => out.push(format!("Source byte {offset}").into()),
        Anchor::TrackTime { track, pts_us } => {
            out.push(format!("Track T{} · gap", track.0).into());
            out.push(format!("PTS {}", format_micros(pts_us)).into());
        }
        Anchor::TrackConfig(track) => out.push(format!("Track T{} · config", track.0).into()),
        Anchor::Packet(id) => {
            let Some(p) = s.packet(id) else { return };
            out.push(Line::styled(
                format!("Packet #{} · {}", id.0, clean(&p.protocol)),
                ACCENT,
            ));
            if let Some(seq) = p.seq {
                out.push(format!("Sequence {seq}").into());
            }
            let arrival = if s.has_packet_arrivals {
                format_micros(p.arrival_us)
            } else {
                "—".into()
            };
            out.push(format!("Arrival {arrival}").into());
            out.push(format!("Source {}..{} B", p.byte_range.start, p.byte_range.end).into());
            let records = usize::from(p.frame_id.is_some()) + p.extra_frame_ids.len();
            out.push(format!("Linked records {records}").into());
        }
        Anchor::Transport(id) => {
            let Some(event) = s.transport_event(id) else {
                return;
            };
            out.push(Line::styled(format!("Transport #{}", id.0), ACCENT));
            event_detail(
                tab,
                &event.protocol,
                &event.direction,
                event.timestamp_us,
                out,
            );
            if let Some(size) = event.wire_len() {
                out.push(format!("Wire {size} B").into());
            } else if let Some(reason) = event.no_bytes_reason() {
                out.push(Line::styled(reason, DIM));
            }
            let mut ranges = s.transport_packet_ranges(id);
            if let Some(first) = ranges.next() {
                let label = if let Some(second) = ranges.next() {
                    let count = first.len() + second.len() + ranges.map(|r| r.len()).sum::<usize>();
                    format!("{count} packets in disjoint ranges")
                } else {
                    format!("Packets #{}..#{}", first.start, first.end - 1)
                };
                out.push(label.into());
            }
        }
        Anchor::Signaling(id) => {
            let Some(event) = s.signaling_event(id) else {
                return;
            };
            out.push(Line::styled(format!("Signaling #{}", id.0), ACCENT));
            event_detail(
                tab,
                &event.protocol,
                &event.direction,
                event.timestamp_us,
                out,
            );
            if let Some(reason) = event.no_bytes_reason() {
                out.push(Line::styled(reason, DIM));
            } else if !event.byte_range.is_empty() {
                out.push(
                    format!(
                        "Source {}..{} B",
                        event.byte_range.start, event.byte_range.end
                    )
                    .into(),
                );
            } else {
                out.push("Redacted transcript".into());
            }
        }
        Anchor::Issue(id) => {
            let Some(issue) = s.diagnostics.get(id.0 as usize) else {
                return;
            };
            out.push(Line::styled(
                format!("Issue #{} · {}", id.0, issue.severity.label()),
                WARNING,
            ));
            out.push(Line::styled(clean(&issue.code), WARNING));
            if let Some(analyzer_core::DiagnosticEvidence::Container { start, end, .. }) =
                issue.evidence
            {
                out.push(format!("Source bytes [{start}, {end})").into());
            }
            if let Some(frame) = issue.frame_id {
                out.push(format!("Enter → record #{}", frame.0).into());
            }
            if let Some(packet) = issue.packet_id {
                let prefix = if issue.frame_id.is_none() {
                    "Enter → packet"
                } else {
                    "Packet"
                };
                out.push(format!("{prefix} #{}", packet.0).into());
            }
            if let Some(ms) = issue.timestamp_ms {
                out.push(format!("Time {ms} ms").into());
            }
            if let Some(ms) = issue.measured_ms {
                out.push(format!("Measured {ms} ms").into());
            }
            if let Some(ms) = issue.threshold_ms {
                out.push(format!("Threshold {ms} ms").into());
            }
            if !issue.title.is_empty() {
                out.push(clean(&issue.title).into());
            }
        }
    }
}

fn event_detail(
    tab: &SessionState,
    protocol: &str,
    direction: &str,
    us: i64,
    out: &mut Vec<Line<'static>>,
) {
    out.push(format!("{} {}", clean(protocol), clean(direction)).into());
    let time = event_time(&tab.session, us).unwrap_or_else(|| "—".into());
    out.push(format!("Event time {time}").into());
}

fn record_detail(tab: &SessionState, id: FrameId, out: &mut Vec<Line<'static>>) {
    let s = &tab.session;
    let Some(f) = s.frame(id) else { return };
    let Some(window) = timing_window(tab, 1, None) else {
        return;
    };
    let point = window.selected();
    out.push(Line::styled(
        format!("Record #{} · T{}", id.0, f.track_id.0),
        ACCENT,
    ));
    out.push(format!("{} · {}", frame_badge(s, f), clean(f.codec.short_name())).into());
    if let Some(source_id) = s.track(f.track_id).and_then(|track| track.source_track_id) {
        out.push(format!("Source track ID {source_id}").into());
    }
    for axis in [
        Axis::Decode,
        Axis::Presentation,
        Axis::Arrival,
        Axis::PictureOrder,
    ] {
        let value = if axis == Axis::PictureOrder {
            point.poc.map_or_else(|| "—".into(), |n| n.to_string())
        } else {
            point.readout(axis)
        };
        out.push(format!("{:<8} {value}", axis_name(axis)).into());
    }
    if let Some(previous) = &window.previous {
        out.push(Line::styled(
            format!("Previous media #{}", previous.id.0),
            DIM,
        ));
        for axis in [Axis::Decode, Axis::Presentation] {
            if let Some(delta) = window.delta(axis) {
                let rollback = axis == Axis::Decode && delta < 0;
                let label = if rollback { " rollback" } else { "" };
                let style = if rollback { WARNING } else { Style::default() };
                out.push(Line::styled(
                    format!("Δ{} {}{label}", axis_name(axis), format_micros(delta)),
                    style,
                ));
            }
        }
    }
    if let Some(time) = s.frame_time(id) {
        out.push(format!("Ticks {}", time.ticks).into());
        out.push(format!("Time base {}/{}", time.numerator, time.denominator).into());
    }
    out.push(
        format!(
            "{} B · {} packet{}",
            s.frame_byte_len(id),
            point.packets,
            if point.packets == 1 { "" } else { "s" }
        )
        .into(),
    );
    if let Some(packet) = f.packet_ids.first() {
        out.push(format!("First packet #{}", packet.0).into());
    }
    if tab.selection.selected_issue.is_none() {
        for issue in s.frame_diagnostics(id).take(3) {
            out.push(Line::styled(format!("! {}", clean(&issue.code)), WARNING));
        }
    }
}
