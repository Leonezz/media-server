//! A/B comparison is a view of the engine's current link. A held selection
//! in the secondary session is not by itself evidence of a match.
use crossterm::event::KeyCode;
use ratatui::{Frame, layout::Rect, style::Style, text::Line, widgets::Clear};

use analyzer_app::{
    AppCommand, SessionId, SessionState, SyncLink, SyncMode, TimingPoint, WorkspaceEngine,
    engine::ComparisonMatch, format_micros, frame_badge,
};
use analyzer_core::{EntityAnchor, MediaFrame};

use crate::ui::{ACCENT, DIM, WARNING, clean, panel, wrap_lines};

mod fields;
#[cfg(test)]
mod tests;

const CLOCKS: [SyncMode; 4] = [
    SyncMode::Pts,
    SyncMode::Dts,
    SyncMode::ArrivalUs,
    SyncMode::FrameIndex,
];

#[derive(Default)]
pub(crate) struct Compare {
    start: usize,
    page: usize,
    fields: fields::Fields,
    partial_source: Option<SessionId>,
}

impl Compare {
    // A failed capture can retain a useful final snapshot. Only the host
    // knows how capture ended, and swapping sides must preserve its identity.
    pub(crate) fn set_partial_source(&mut self, source: Option<SessionId>) {
        self.partial_source = source;
    }

    fn status(&self, tab: &SessionState) -> Option<&'static str> {
        if let Some(coverage) = tab.coverage {
            Some(if coverage.task.is_some() {
                "indexing prefix"
            } else {
                "partial index"
            })
        } else if self.partial_source == Some(tab.id) {
            Some("partial capture")
        } else if tab.live.is_live {
            Some(if tab.live.paused {
                "live frozen"
            } else {
                "live"
            })
        } else {
            None
        }
    }

    pub(crate) fn open(&mut self, engine: &WorkspaceEngine) -> Vec<AppCommand> {
        let commands = link(
            engine,
            engine.secondary_tab.unwrap_or(engine.active_tab),
            false,
        );
        // The host retries an unlinked pair as the index or capture grows.
        // Progress notifications alone must not move the user's viewport.
        if !commands.is_empty() {
            self.start = 0;
        }
        commands
    }

    pub(crate) fn key(&mut self, key: KeyCode, engine: &WorkspaceEngine) -> Vec<AppCommand> {
        use KeyCode::*;
        let commands = match key {
            Tab | BackTab => link(
                engine,
                engine.secondary_tab.unwrap_or(engine.active_tab),
                true,
            ),
            Char('t') => engine
                .secondary_tab()
                .and_then(|tab| {
                    let start = CLOCKS
                        .iter()
                        .position(|&m| m == engine.sync_link.mode)
                        .map_or(0, |i| i + 1);
                    let mode = clock(engine, tab.id, start)?;
                    (mode != engine.sync_link.mode || !engine.sync_link.locked)
                        .then_some(AppCommand::SetSyncLink(SyncLink { mode, locked: true }))
                })
                .into_iter()
                .collect(),
            Char('x') => matched(engine)
                .map(|(b, _)| AppCommand::SwapComparison(b.id))
                .into_iter()
                .collect(),
            Left | Right => engine
                .try_active_tab()
                .and_then(|tab| step(tab, key == Right))
                .into_iter()
                .collect(),
            _ => {
                self.start = match key {
                    Up => self.start.saturating_sub(1),
                    Down => self.start.saturating_add(1),
                    PageUp => self.start.saturating_sub(self.page.max(1)),
                    PageDown => self.start.saturating_add(self.page.max(1)),
                    Home => 0,
                    End => usize::MAX,
                    _ => self.start,
                };
                return Vec::new();
            }
        };
        if !commands.is_empty() {
            self.start = 0;
        }
        commands
    }

    pub(crate) fn render(&mut self, frame: &mut Frame<'_>, area: Rect, engine: &WorkspaceEngine) {
        frame.render_widget(Clear, area);
        if area.width <= 2 || area.height <= 2 {
            return;
        }
        let width = usize::from(area.width.saturating_sub(2));
        let rows = wrap_lines(self.rows(engine, width), width);
        self.page = usize::from(area.height.saturating_sub(2));
        self.start = self.start.min(rows.len().saturating_sub(self.page));
        let mut title = format!("Compare · {}", label(engine.sync_link.mode));
        if let (Some(a), Some(b)) = (engine.try_active_tab(), engine.secondary_tab())
            && [a, b].iter().any(|tab| self.status(tab).is_some())
        {
            title.push_str(" · provisional");
        }
        if rows.len() > self.page {
            title.push_str(&format!(" · {}/{}", self.start + 1, rows.len()));
        }
        let inner = panel(frame, area, &title, true);
        for (line, area) in rows.into_iter().skip(self.start).zip(inner.rows()) {
            frame.render_widget(line, area);
        }
    }

    fn rows(&mut self, engine: &WorkspaceEngine, width: usize) -> Vec<Line<'static>> {
        let (Some(a), Some(b)) = (engine.try_active_tab(), engine.secondary_tab()) else {
            return vec![
                Line::styled("o  Open another recording", ACCENT),
                Line::styled("Compare needs two open sources.", DIM),
            ];
        };
        let mut rows = Vec::new();
        let mode = engine.sync_link.mode;
        // A nearest record can be the end of the available prefix. State
        // exactly which source supplied it, including while no match exists.
        for (slot, tab) in [("A", a), ("B", b)] {
            if let Some(state) = self.status(tab) {
                let scope = match tab.coverage {
                    Some(index) => format!("{}/{} B", tab.session.source.len(), index.total_bytes),
                    None => format!("r{}", tab.session.revision),
                };
                rows.push(Line::styled(
                    format!(
                        "{slot} · {state} · {scope} · {} records",
                        tab.session.frames.len()
                    ),
                    WARNING,
                ));
            }
        }
        let Some((ra, rb, pair)) =
            matched(engine).and_then(|(b, pair)| Some((record(a)?, record(b)?, pair)))
        else {
            let reason = if mode == SyncMode::Off {
                "No common clock or record index"
            } else {
                "No match · t change clock or ← → step A"
            };
            rows.push(Line::styled(reason, WARNING));
            if let Some(ra) = record(a) {
                rows.push(source("A", a, ra));
            } else {
                rows.push(format!("A  {} · no selected record", clean(&a.title)).into());
            }
            rows.push(Line::styled(
                format!("B  {} · unavailable", clean(&b.title)),
                DIM,
            ));
            rows.push(Line::styled("Tab choose B · Esc close", DIM));
            return rows;
        };
        let delta = match mode {
            SyncMode::FrameIndex => format!("{:+} records", pair.delta),
            SyncMode::ArrivalUs => format!("{:+} µs · matched packets", pair.delta),
            _ => elapsed(pair.delta),
        };
        rows.push(Line::styled(
            format!("{} · B − A {delta}", label(mode)),
            ACCENT,
        ));
        rows.push(source("A", a, ra));
        rows.push(source("B", b, rb));
        metrics(&mut rows, width, a, b, ra, rb);
        self.fields.append(&mut rows, a, b);
        rows.push(Line::styled(
            "Tab choose B · t clock · x swap · ← → record · ↑ ↓ scroll · Esc close",
            DIM,
        ));
        rows
    }
}

fn label(mode: SyncMode) -> &'static str {
    match mode {
        SyncMode::Pts => "PTS",
        SyncMode::Dts => "DTS",
        SyncMode::ArrivalUs => "Arrival",
        SyncMode::FrameIndex => "Record",
        SyncMode::Off => "Unlinked",
    }
}

fn clock(engine: &WorkspaceEngine, other: SessionId, start: usize) -> Option<SyncMode> {
    engine.try_active_tab()?;
    CLOCKS
        .into_iter()
        .cycle()
        .skip(start)
        .take(CLOCKS.len())
        .find(|&mode| engine.can_sync(other, mode))
}

fn link(engine: &WorkspaceEngine, current: SessionId, next: bool) -> Vec<AppCommand> {
    let Some(a) = engine.try_active_tab() else {
        return Vec::new();
    };
    let start = engine
        .tabs
        .iter()
        .position(|t| t.id == current)
        .unwrap_or(0)
        + usize::from(next);
    let Some(b) = engine
        .tabs
        .iter()
        .cycle()
        .skip(start)
        .take(engine.tabs.len())
        .find(|t| t.id != a.id)
    else {
        return Vec::new();
    };
    let mut commands = Vec::new();
    if engine.secondary_tab != Some(b.id) {
        commands.push(AppCommand::SetSecondaryTab(Some(b.id)));
    }
    if !engine.sync_link.locked || !engine.can_sync(b.id, engine.sync_link.mode) {
        let mode = clock(engine, b.id, 0).unwrap_or(SyncMode::Off);
        let sync = SyncLink {
            mode,
            locked: mode != SyncMode::Off,
        };
        if sync != engine.sync_link {
            commands.push(AppCommand::SetSyncLink(sync));
        }
    }
    commands
}

// Step through the filtered record list, including configuration and other
// tracks, even if the view under the overlay is a playback view.
fn step(tab: &SessionState, forward: bool) -> Option<AppCommand> {
    let selected = tab.inspected_frame();
    let rows = &tab.filter.visible_frame_ids;
    let index = if forward {
        rows.partition_point(|&(id, _)| selected.is_some_and(|s| id <= s))
    } else {
        rows.partition_point(|&(id, _)| selected.is_none_or(|s| id < s))
            .checked_sub(1)?
    };
    Some(AppCommand::SelectAnchor(EntityAnchor::Frame(
        rows.get(index)?.0,
    )))
}

fn matched(engine: &WorkspaceEngine) -> Option<(&SessionState, ComparisonMatch)> {
    engine.try_active_tab()?;
    let b = engine.secondary_tab()?;
    let pair = engine.comparison_match()?;
    if !pair.is_selected(b) {
        return None;
    }
    // A nested sample can override the current frame without replacing its
    // navigation anchor. A different sample is not the linked record.
    match pair.anchor {
        EntityAnchor::Frame(id) if b.inspected_frame() != Some(id) => None,
        EntityAnchor::Packet(id) if b.inspected_packet() != Some(id) => None,
        _ => Some((b, pair)),
    }
}

fn record(tab: &SessionState) -> Option<&MediaFrame> {
    tab.session.frame(tab.inspected_frame()?)
}

fn source(slot: &str, tab: &SessionState, frame: &MediaFrame) -> Line<'static> {
    let damage = match (frame.is_corrupted, frame.is_error_propagated) {
        (true, _) => " · damaged",
        (false, true) => " · propagated error",
        _ => "",
    };
    let pin = tab.current_video_pin().filter(|p| p.frame == frame.id);
    let record = pin.map_or_else(|| frame.id.0.to_string(), analyzer_app::VideoPin::label);
    let badge = match (&tab.stage_data, pin) {
        (analyzer_app::StageDataKind::Video { meta, .. }, Some(_)) => meta.kind_badge,
        _ => frame_badge(&tab.session, frame),
    };
    Line::styled(
        format!(
            "{slot}  #{record} · T{} · {badge} · {}{damage} · {}",
            frame.track_id.0,
            clean(frame.codec.short_name()),
            clean(&tab.title)
        ),
        if damage.is_empty() {
            Style::default()
        } else {
            WARNING
        },
    )
}

fn elapsed(delta: i128) -> String {
    if delta % 1000 == 0 {
        format!("{:+} ms", delta / 1000)
    } else {
        format!("{delta:+} µs")
    }
}

fn metrics(
    rows: &mut Vec<Line<'static>>,
    width: usize,
    a: &SessionState,
    b: &SessionState,
    ra: &MediaFrame,
    rb: &MediaFrame,
) {
    let (Some(pa), Some(pb)) = (
        TimingPoint::for_preview(a, ra.id),
        TimingPoint::for_preview(b, rb.id),
    ) else {
        return;
    };
    let (Some(ra), Some(rb)) = (a.session.frame(pa.id), b.session.frame(pb.id)) else {
        return;
    };
    let local = |tab: &SessionState, frame: &MediaFrame| {
        tab.timeline_model
            .presentation
            .track(frame.track_id)
            .is_some_and(|t| t.local_clock)
    };
    let local_pts = local(a, ra) || local(b, rb);
    let mut table = Vec::new();
    let missing = || "—".to_owned();
    for (label, va, vb, comparable) in [
        (
            if local_pts { "PTS (local)" } else { "PTS" },
            pa.pts,
            pb.pts,
            !local_pts,
        ),
        ("DTS", pa.dts, pb.dts, true),
        ("1st arrival", pa.arrival, pb.arrival, true),
    ] {
        let delta = va
            .zip(vb)
            .filter(|_| comparable)
            .map_or_else(missing, |(a, b)| elapsed(i128::from(b) - i128::from(a)));
        table.push((
            label,
            va.map_or_else(missing, format_micros),
            vb.map_or_else(missing, format_micros),
            delta,
        ));
    }
    for (name, va, vb) in [
        (
            "Bytes",
            a.session.frame_byte_len(ra.id),
            b.session.frame_byte_len(rb.id),
        ),
        ("Packets", pa.packets, pb.packets),
        ("Units", ra.sub_units.len(), rb.sub_units.len()),
    ] {
        table.push((
            name,
            va.to_string(),
            vb.to_string(),
            format!("{:+}", vb as i128 - va as i128),
        ));
    }
    let cell = table
        .iter()
        .map(|(_, a, b, d)| {
            a.chars()
                .count()
                .max(b.chars().count())
                .max(d.chars().count())
        })
        .max()
        .unwrap_or(0)
        .max(7);
    if 12 + (cell + 2) * 3 <= width {
        rows.push(Line::styled(
            format!(
                "{:<12}  {:>cell$}  {:>cell$}  {:>cell$}",
                "Metric", "A", "B", "B − A"
            ),
            DIM,
        ));
        for (name, va, vb, delta) in table {
            rows.push(format!("{name:<12}  {va:>cell$}  {vb:>cell$}  {delta:>cell$}").into());
        }
    } else {
        for (name, va, vb, delta) in table {
            rows.push(format!("{name} · A {va} · B {vb} · Δ {delta}").into());
        }
    }
}
