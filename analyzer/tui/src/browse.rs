//! Keyboard navigation is provisional. Only Enter submits an anchor to the workspace.
use std::ops::Range;

use crossterm::event::KeyCode;
use ratatui::{Frame, layout::Rect, style::Style, text::Line};

use analyzer_app::{
    AnalysisView, AppCommand, ListViewTab, SessionId, SessionState, TimelineAxisMode as Axis,
    TimingMode, TransportView, frame_badge,
};
use analyzer_core::{DiagnosticGroupKey, DiagnosticId, EntityAnchor as Anchor, PacketId, SourceId};

use crate::ui::{ACCENT, DIM, SELECTED, WARNING, clean, panel};

#[cfg(test)]
mod tests;
mod timing;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
enum List {
    #[default]
    Records,
    Packets,
    Transport,
    Signaling,
    Issues,
}

impl From<ListViewTab> for List {
    fn from(tab: ListViewTab) -> Self {
        match tab {
            ListViewTab::MediaFrames => Self::Records,
            ListViewTab::Packets => Self::Packets,
            ListViewTab::Transport => Self::Transport,
            ListViewTab::Signaling => Self::Signaling,
        }
    }
}

impl List {
    fn next(self, forward: bool, transport: TransportView) -> Self {
        use List::*;
        match (self, forward) {
            (Records, true) | (Transport, false) => Packets,
            (Packets, true) | (Signaling, false) if transport == TransportView::Full => Transport,
            (Packets | Transport, true) | (Issues, false) => Signaling,
            (Signaling, true) | (Records, false) => Issues,
            (Issues, true) | (Packets, false) => Records,
            (Signaling, false) => Packets,
        }
    }
}

/// Only filtered auxiliary lists need their own index. Unfiltered packets and
/// events use dense IDs directly, and issue order comes from the session.
#[derive(Default)]
struct Index {
    revision: Option<(u64, u64, List)>,
    group: Option<DiagnosticGroupKey>,
    packets: Option<Vec<PacketId>>,
    issues: Option<Vec<DiagnosticId>>,
    current_issue: Option<usize>,
}

impl Index {
    fn update(&mut self, tab: &SessionState, list: List, selection_changed: bool) {
        let s = &tab.session;
        let revision = (s.revision, tab.filter.revision, list);
        let changed = self.revision != Some(revision) || self.group != tab.problem_group_filter;
        if changed {
            let filtered = tab.filter.visible_frame_ids.len() != s.frames.len();
            self.revision = Some(revision);
            self.group.clone_from(&tab.problem_group_filter);
            self.packets = (list == List::Packets && filtered).then(|| {
                s.packets
                    .iter()
                    .filter(|p| {
                        p.frame_id.is_none() || p.all_frame_ids().any(|f| tab.frame_visible(f))
                    })
                    .map(|p| p.id)
                    .collect()
            });
            self.issues = (list == List::Issues && (filtered || self.group.is_some())).then(|| {
                let ids = tab
                    .active_problem_group()
                    .map_or_else(|| s.prioritized_diagnostics(), |g| g.issue_ids.as_slice());
                ids.iter()
                    .copied()
                    .filter(|id| {
                        s.diagnostics
                            .get(id.0 as usize)
                            .is_some_and(|d| d.frame_id.is_none_or(|f| tab.frame_visible(f)))
                    })
                    .collect()
            });
        }
        if list == List::Issues && (changed || selection_changed) {
            self.current_issue = tab
                .selection
                .selected_issue
                .and_then(|id| self.issue_ids(tab).iter().position(|&item| item == id));
        }
    }

    fn issue_ids<'a>(&'a self, tab: &'a SessionState) -> &'a [DiagnosticId] {
        self.issues
            .as_deref()
            .unwrap_or_else(|| tab.session.prioritized_diagnostics())
    }

    fn len(&self, tab: &SessionState, list: List) -> usize {
        let s = &tab.session;
        match list {
            List::Records => tab.filter.visible_frame_ids.len(),
            List::Packets => {
                self.packets.as_ref().map_or(s.packets.len(), Vec::len)
                    + usize::from(s.container_header_range.is_some())
            }
            List::Transport => s.transport.len(),
            List::Signaling => s.signaling.len(),
            List::Issues => self.issue_ids(tab).len(),
        }
    }

    fn anchor(&self, tab: &SessionState, list: List, row: usize) -> Option<Anchor> {
        let s = &tab.session;
        Some(match list {
            List::Records => Anchor::Frame(tab.filter.visible_frame_ids.get(row)?.0),
            List::Packets => {
                let header = usize::from(s.container_header_range.is_some());
                if row < header {
                    return Some(Anchor::ContainerHeader);
                }
                Anchor::Packet(match &self.packets {
                    Some(ids) => *ids.get(row - header)?,
                    None => s.packets.get(row - header)?.id,
                })
            }
            List::Transport => Anchor::Transport(s.transport.get(row)?.id),
            List::Signaling => Anchor::Signaling(s.signaling.get(row)?.id),
            List::Issues => Anchor::Issue(*self.issue_ids(tab).get(row)?),
        })
    }

    fn current(&self, tab: &SessionState, list: List) -> Option<usize> {
        let s = &tab.session;
        let anchor = tab.selection.anchor;
        match list {
            List::Records => {
                let id = tab.inspected_frame()?;
                let rows = tab.timing_rows(TimingMode::Interleave);
                let row = rows.rank(id);
                (rows.get(row) == Some(id)).then_some(row)
            }
            List::Packets if anchor == Anchor::ContainerHeader => {
                s.container_header_range.as_ref().map(|_| 0)
            }
            List::Packets => {
                let id = tab
                    .inspected_packet()
                    .or_else(|| s.frame(tab.inspected_frame()?)?.packet_ids.first().copied())?;
                let row = match &self.packets {
                    None => id.0 as usize,
                    Some(ids) => {
                        let row = ids.partition_point(|&candidate| candidate < id);
                        (ids.get(row) == Some(&id)).then_some(row)?
                    }
                };
                Some(row + usize::from(s.container_header_range.is_some()))
            }
            List::Transport => match anchor {
                Anchor::Transport(id) => Some(id.0 as usize),
                _ => None,
            },
            List::Signaling => tab.selection.selected_signaling.map(|id| id.0 as usize),
            List::Issues => self.current_issue,
        }
    }
}

#[derive(Default)]
pub(crate) struct Browser {
    source: Option<(SessionId, SourceId)>,
    selected: Option<Anchor>,
    list: List,
    index: Index,
    preview: Option<(List, usize, Anchor)>,
    list_page: usize,
    timing_page: usize,
    list_start: usize,
    timing_start: usize,
    detail_start: usize,
    detail_page: usize,
}

impl Browser {
    pub(crate) fn label(&self) -> &'static str {
        match self.list {
            List::Records => "Records",
            List::Packets => "Packets",
            List::Transport => "Transport",
            List::Signaling => "Signaling",
            List::Issues => "Issues",
        }
    }

    pub(crate) fn show_issues(&mut self) {
        self.reset();
        self.list = List::Issues;
        self.list_start = 0;
    }

    pub(crate) fn has_preview(&self) -> bool {
        self.preview.is_some()
    }

    pub(crate) fn reset(&mut self) {
        self.preview = None;
    }

    pub(crate) fn sync(&mut self, tab: &SessionState) {
        let source = (tab.id, tab.session.source_id);
        if self.source.is_some_and(|old| old != source) {
            *self = Self::default();
        }
        self.source = Some(source);
        if self.list != List::Issues && self.list != tab.list_tab.into() {
            self.list = tab.list_tab.into();
            self.list_start = 0;
            self.reset();
        }
        let changed = self.selected != Some(tab.selection.anchor);
        if changed {
            self.detail_start = 0;
        }
        self.selected = Some(tab.selection.anchor);
        self.index.update(tab, self.list, changed);
        if changed
            || self.preview.is_some_and(|(list, row, anchor)| {
                self.index.anchor(tab, list, row) != Some(anchor)
            })
        {
            self.reset();
        }
    }

    fn preview_row(&self, list: List) -> Option<usize> {
        self.preview.filter(|p| p.0 == list).map(|p| p.1)
    }

    pub(crate) fn key(
        &mut self,
        key: KeyCode,
        tab: &SessionState,
        timing_focused: bool,
    ) -> Option<AppCommand> {
        self.sync(tab);
        match key {
            KeyCode::Esc => {
                self.reset();
                return None;
            }
            KeyCode::Left | KeyCode::Right => {
                self.reset();
                self.list_start = 0;
                self.list = self.list.next(key == KeyCode::Right, tab.transport_view);
                return Some(AppCommand::SetListTab(match self.list {
                    List::Records => ListViewTab::MediaFrames,
                    List::Packets => ListViewTab::Packets,
                    List::Transport => ListViewTab::Transport,
                    List::Signaling => ListViewTab::Signaling,
                    List::Issues => return None,
                }));
            }
            KeyCode::Char('t') if tab.analysis_view == AnalysisView::Timing => {
                return Some(AppCommand::SetTimelineAxis(match tab.timeline_axis {
                    Axis::Source => Axis::Decode,
                    Axis::Decode => Axis::Presentation,
                    Axis::Presentation => Axis::Arrival,
                    Axis::Arrival => Axis::PictureOrder,
                    Axis::PictureOrder => Axis::Source,
                }));
            }
            _ => {}
        }
        let (list, page) = if timing_focused {
            (List::Records, self.timing_page.max(1))
        } else {
            (self.list, self.list_page.max(1))
        };
        let last = self.index.len(tab, list).checked_sub(1)?;
        let cursor = self
            .preview_row(list)
            .or_else(|| self.index.current(tab, list));
        if key == KeyCode::Enter {
            if cursor.is_none() && list == List::Records && hidden(tab) {
                return None;
            }
            let mut anchor = self.index.anchor(tab, list, cursor.unwrap_or(0))?;
            if !self.has_preview() && anchor == tab.selection.anchor {
                let Anchor::Issue(id) = anchor else {
                    return None;
                };
                let issue = tab.session.diagnostics.get(id.0 as usize)?;
                anchor = issue
                    .frame_id
                    .map(Anchor::Frame)
                    .or_else(|| issue.packet_id.map(Anchor::Packet))?;
                self.list = tab.list_tab.into();
            }
            self.reset();
            return Some(AppCommand::SelectAnchor(anchor));
        }
        let row = match key {
            KeyCode::Home => 0,
            KeyCode::End => last,
            KeyCode::Up | KeyCode::Down | KeyCode::PageUp | KeyCode::PageDown => {
                let forward = matches!(key, KeyCode::Down | KeyCode::PageDown);
                let step = if matches!(key, KeyCode::Up | KeyCode::Down) {
                    1
                } else {
                    page
                };
                let insertion = (list == List::Records)
                    .then(|| tab.inspected_frame())
                    .flatten()
                    .map(|id| tab.timing_rows(TimingMode::Interleave).rank(id));
                if forward {
                    cursor
                        .map_or_else(|| insertion.unwrap_or(0), |r| r.saturating_add(step))
                        .min(last)
                } else {
                    cursor
                        .or(insertion)
                        .map_or(last, |r| r.saturating_sub(step))
                }
            }
            _ => return None,
        };
        self.preview = Some((list, row, self.index.anchor(tab, list, row)?));
        None
    }

    pub(crate) fn render_list(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        tab: &SessionState,
        focused: bool,
    ) {
        self.sync(tab);
        let len = self.index.len(tab, self.list);
        let current = self.index.current(tab, self.list);
        let preview = self.preview_row(self.list);
        let title = if hidden(tab) {
            format!("{} · hidden · {len}", self.label())
        } else {
            format!("{} · {len}", self.label())
        };
        let inner = panel(frame, area, &title, focused);
        self.list_page = inner.height.into();
        if len == 0 {
            let message = match self.list {
                List::Records if !tab.session.frames.is_empty() => "No records match",
                List::Issues if !tab.session.diagnostics.is_empty() => "No issues match",
                List::Transport => "No transport captured",
                List::Signaling => "No signaling captured",
                _ => "No entries",
            };
            frame.render_widget(Line::styled(message, DIM), inner);
            return;
        }
        let rows = viewport(&mut self.list_start, preview.or(current), len, inner.height);
        for (y, row) in rows.enumerate() {
            let Some(anchor) = self.index.anchor(tab, self.list, row) else {
                continue;
            };
            let Some((text, style)) = list_text(tab, anchor, row) else {
                continue;
            };
            let (marker, style) = row_style(row, preview, current, style);
            frame.render_widget(
                Line::styled(format!("{marker} {text}"), style),
                line_at(inner, y),
            );
        }
    }
}

fn list_text(tab: &SessionState, anchor: Anchor, row: usize) -> Option<(String, Style)> {
    let s = &tab.session;
    let mut style = Style::default();
    let text = match anchor {
        Anchor::Frame(id) => {
            let record = s.frame(id)?;
            let problem = record.is_corrupted || s.has_actionable_frame_issue(id);
            if problem {
                style = WARNING;
            } else if !tab.filter.visible_frame_ids.get(row)?.1 {
                style = DIM;
            }
            let flag = if problem { "!" } else { " " };
            format!(
                "#{:<4} T{} {flag}{:<4} {}",
                id.0,
                record.track_id.0,
                frame_badge(s, record),
                clean(record.codec.short_name())
            )
        }
        Anchor::ContainerHeader => "Container header".to_owned(),
        Anchor::Packet(id) => {
            let packet = s.packet(id)?;
            format!(
                "#{} {}  {} B",
                id.0,
                clean(&packet.protocol),
                packet.byte_range.len()
            )
        }
        Anchor::Transport(id) => {
            let event = s.transport_event(id)?;
            format!(
                "#{} {} {}",
                id.0,
                clean(&event.protocol),
                clean(&event.direction)
            )
        }
        Anchor::Signaling(id) => {
            let event = s.signaling_event(id)?;
            format!(
                "#{} {} {}",
                id.0,
                clean(&event.protocol),
                clean(&event.direction)
            )
        }
        Anchor::Issue(id) => {
            let issue = s.diagnostics.get(id.0 as usize)?;
            style = WARNING;
            format!(
                "#{} {} {}",
                id.0,
                issue.severity.label(),
                clean(&issue.code)
            )
        }
        _ => return None,
    };
    Some((text, style))
}

fn viewport(first: &mut usize, focus: Option<usize>, len: usize, height: u16) -> Range<usize> {
    let count = usize::from(height).min(len);
    if let Some(row) = focus {
        *first = (*first).min(row).max((row + 1).saturating_sub(count));
    }
    *first = (*first).min(len - count);
    *first..*first + count
}

fn line_at(area: Rect, row: usize) -> Rect {
    Rect::new(area.x, area.y.saturating_add(row as u16), area.width, 1)
}

fn hidden(tab: &SessionState) -> bool {
    tab.inspected_frame()
        .is_some_and(|id| !tab.frame_visible(id))
}

fn row_style(
    row: usize,
    preview: Option<usize>,
    current: Option<usize>,
    base: Style,
) -> (&'static str, Style) {
    match (Some(row) == preview, Some(row) == current) {
        (true, true) => ("◆", SELECTED),
        (true, false) => ("›", SELECTED),
        (false, true) => ("●", ACCENT),
        (false, false) => (" ", base),
    }
}
