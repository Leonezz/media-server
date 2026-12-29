//! The application owns all inspection state. The terminal keeps only viewport
//! state and an index of visible rows for the current syntax arena.
use std::sync::{Arc, Weak};

use crossterm::event::KeyCode;
use ratatui::{Frame, layout::Rect, style::Style, text::Line, widgets::Paragraph};

use analyzer_app::{AppCommand, SessionState, SyntaxRow, SyntaxScope};
use analyzer_core::{ByteBacking, InspectView, PayloadKind};
use wire_codec::{BitPos, CoverageMap, NodeId, NodeStatus, SyntaxNode, SyntaxValue};

use crate::ui::{ACCENT, DIM, SELECTED, WARNING, clean, panel};

mod bytes;
mod find;
mod worker;
pub(crate) use find::find_field;
pub(crate) use worker::UnitWorker;
#[cfg(test)]
mod tests;

#[derive(Default)]
pub(crate) struct Syntax {
    tree: Outline,
    bytes: bytes::BytesPane,
}

impl Syntax {
    pub(crate) fn render_tree(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        tab: &SessionState,
        focused: bool,
    ) {
        self.tree.render(frame, area, tab, focused);
    }

    pub(crate) fn render_bytes(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        tab: &SessionState,
        focused: bool,
    ) {
        self.tree.sync(tab);
        self.bytes
            .render(frame, area, tab, focused, &self.tree.coverage);
    }

    pub(crate) fn remember_bit(&mut self, tab: &SessionState, pos: BitPos) {
        self.bytes.remember_bit(tab, pos);
    }

    pub(crate) fn key(
        &mut self,
        key: KeyCode,
        tab: &SessionState,
        bytes: bool,
    ) -> Option<AppCommand> {
        if bytes {
            self.bytes.key(key, tab)
        } else {
            self.tree.key(key, tab)
        }
    }
}

#[derive(Default)]
struct Outline {
    owner: Weak<InspectView>,
    scope: SyntaxScope,
    folded: bool,
    pending: Option<NodeId>,
    rows: Vec<SyntaxRow>,
    cursor: Option<usize>,
    first: usize,
    page: usize,
    coverage: CoverageMap,
    enclosing: CoverageMap,
    attachment: usize,
}

impl Outline {
    fn sync(&mut self, tab: &SessionState) {
        let Some(view) = &tab.inspect_view else {
            *self = Self::default();
            return;
        };
        let selected = tab.selection.selected_node_id;
        let folded = tab.record_folded || tab.source_folded;
        let owner = Arc::downgrade(view);
        let changed = !self.owner.ptr_eq(&owner);
        let moved = self.cursor.map(|i| self.rows[i].id) != selected;
        if moved || changed {
            self.attachment = 0;
        }
        if moved && !changed {
            self.cursor = self.position(selected);
        }
        // A byte pick can open ancestors even when the arena did not change.
        // A failed unit job can also make ordinary children visible again.
        if changed
            || folded != self.folded
            || self.scope != tab.syntax_scope
            || (moved && (tab.syntax_scope.path_only || self.cursor.is_none()))
            || self.pending.is_some_and(|id| !tab.unit_loading(id))
        {
            if changed {
                self.coverage = view.tree.coverage_map();
                self.enclosing = tab
                    .packet_branch
                    .as_ref()
                    .map(|branch| branch.parent.tree.coverage_map())
                    .unwrap_or_default();
            }
            self.owner = owner;
            self.scope = tab.syntax_scope;
            self.folded = folded;
            self.rows = tab.syntax_rows();
            self.cursor = self.position(selected);
        }
        self.pending = selected.filter(|&id| tab.unit_loading(id));
    }

    fn position(&self, selected: Option<NodeId>) -> Option<usize> {
        let id = selected?;
        self.rows.iter().position(|r| !r.enclosing && r.id == id)
    }

    fn key(&mut self, key: KeyCode, tab: &SessionState) -> Option<AppCommand> {
        use AppCommand::*;
        use KeyCode::*;
        let stack = &tab.selection.lineage_stack;
        let slot_idx = stack.active_slot;
        let delta = if matches!(key, Char(',' | '<')) {
            -1
        } else {
            1
        };
        match key {
            Char(',' | '.') => {
                let next = slot_idx.checked_add_signed(delta)?;
                return (next < stack.slots.len()).then_some(SelectLineageSlot(next));
            }
            Char('<' | '>') => {
                return (stack.slots.get(slot_idx)?.siblings.len() > 1)
                    .then_some(StepLineageSibling { slot_idx, delta });
            }
            Char('u') if tab.attachment_depth() > 0 => return Some(LeaveSyntaxAttachment),
            Char('u') if tab.packet_branch.is_some() => return Some(LeavePacket),
            _ => {}
        }
        let view = tab.inspect_view.as_ref()?;
        self.sync(tab);
        let selected = tab.selection.selected_node_id;
        match key {
            Char('a') => {
                let count = view.tree.attachments_for(selected?).count();
                if count > 1 {
                    self.attachment = (self.attachment + 1) % count;
                }
                None
            }
            Char('w') if tab.attachment_depth() == 0 => {
                let node = view.tree.get(selected?)?;
                node.parent?;
                Some(ToggleWatchPath(view.tree.node_path(node.id)))
            }
            Left | Right | Enter => {
                // Disclosure changes the application's fold state in place.
                self.owner = Weak::new();
                if key == Enter
                    && let Some(i) = self.cursor
                {
                    let row = self.rows[i];
                    if view.tree.attachments_for(row.id).next().is_some() {
                        return Some(OpenSyntaxAttachment {
                            node: row.id,
                            index: self.attachment,
                        });
                    }
                    if row.deferred {
                        return Some(ExpandSyntaxNode(row.id));
                    }
                    if row.has_children {
                        return Some(TogglePathCollapsed {
                            target: view.target,
                            path: view.tree.node_path(row.id),
                        });
                    }
                }
                Some(MoveWithinTree {
                    expand: key != Left,
                })
            }
            Up | Down | PageUp | PageDown | Home | End => {
                let last = self.rows.len().checked_sub(1)?;
                let at = self.cursor.unwrap_or(0);
                let next = match key {
                    Home => 0,
                    End => last,
                    _ if self.cursor.is_none() => 0,
                    Up => at.saturating_sub(1),
                    Down => (at + 1).min(last),
                    PageUp => at.saturating_sub(self.page.max(1)),
                    _ => (at + self.page.max(1)).min(last),
                };
                let row = self.rows[next];
                if row.enclosing {
                    // Only the reducer can cross the packet boundary and
                    // select a parent row in the correct node namespace.
                    return Some(StepSyntaxNode { forward: next > at });
                }
                (self.cursor != Some(next)).then_some(SelectSyntaxNode(row.id))
            }
            _ => None,
        }
    }

    fn render(&mut self, frame: &mut Frame<'_>, area: Rect, tab: &SessionState, focused: bool) {
        self.sync(tab);
        let mut title = format!(
            "Syntax {}/{}",
            self.cursor.map_or(0, |i| i + 1),
            self.rows.len()
        );
        if let Some(view) = &tab.inspect_view {
            if tab.inspect_error.is_some() || !view.tree.diagnostics.is_empty() {
                title += " ! damaged";
            }
            if view.tree.output_budget_exhausted || view.expansion_limited() {
                title += " · limited";
            }
            if self.coverage.summary.omitted_entries != 0 {
                title += &format!(" · {} omitted", self.coverage.summary.omitted_entries);
            }
            if self.coverage.summary.opaque_ranges != 0 {
                title += &format!(" · {} opaque", self.coverage.summary.opaque_ranges);
            }
        }
        let area = panel(frame, area, &title, focused);
        if area.is_empty() {
            return;
        }
        if self.rows.is_empty() {
            let message = if self.folded {
                "Folded · Right to open"
            } else if tab.inspect_error.is_some() {
                "Unable to inspect this record"
            } else {
                "No syntax for this selection"
            };
            frame.render_widget(Paragraph::new(message).style(DIM), area);
            return;
        }
        let mut lines = Vec::new();
        if area.height >= 3 {
            let attachments = tab
                .inspect_view
                .as_ref()
                .zip(tab.selection.selected_node_id)
                .map_or(0, |(v, id)| v.tree.attachments_for(id).count());
            lines.push(if attachments > 1 {
                Line::styled(
                    format!(
                        "a decoded {}/{} · Enter open",
                        self.attachment + 1,
                        attachments
                    ),
                    ACCENT,
                )
            } else {
                lineage(tab, area.width as usize)
            });
        }
        if area.height >= 7
            && let Some(view) = &tab.inspect_view
            && let Some(node) = tab
                .selection
                .selected_node_id
                .and_then(|id| view.tree.get(id))
            && !matches!(node.value, SyntaxValue::OmittedRange { .. })
        {
            if area.height >= 9 {
                if let Some(context) = tab.length_context(node.id) {
                    lines.push(Line::styled(clean(&context), DIM));
                }
                // The reader chose its width before attempting to read the prefix.
                if let Some(context) = tab.prefix_context(node.id) {
                    lines.push(Line::styled(clean(&context), DIM));
                }
            }
            if !matches!(node.value, SyntaxValue::Incomplete) {
                let reading = analyzer_core::FieldExplanation::new(node);
                let description = reading.description();
                if !description.is_empty() {
                    lines.push(Line::styled(clean(&description), DIM));
                }
                if let Some(source) = reading.citation() {
                    lines.push(Line::styled(clean(&source), ACCENT));
                }
            }
        }
        self.page = area.height as usize - lines.len();
        let at = self.cursor.unwrap_or(0);
        self.first = self
            .first
            .min(at)
            .max((at + 1).saturating_sub(self.page))
            .min(self.rows.len().saturating_sub(self.page));
        for (index, &row) in self
            .rows
            .iter()
            .enumerate()
            .skip(self.first)
            .take(self.page)
        {
            let coverage = if row.enclosing {
                &self.enclosing
            } else {
                &self.coverage
            };
            if let Some(line) = tree_line(
                tab,
                row,
                self.cursor == Some(index),
                area.width as usize,
                coverage,
            ) {
                lines.push(line);
            }
        }
        frame.render_widget(Paragraph::new(lines), area);
    }
}

fn lineage(tab: &SessionState, width: usize) -> Line<'static> {
    if tab.attachment_depth() != 0 {
        return Line::styled(
            format!("Decoded #{} · u back", tab.attachment_depth()),
            ACCENT,
        );
    }
    if tab.packet_branch.is_some() {
        return Line::styled("Transport > Packet · u back", ACCENT);
    }
    let stack = &tab.selection.lineage_stack;
    let mut labels = Vec::new();
    for (i, slot) in stack.slots.iter().enumerate() {
        let mut label = slot.role.label().to_owned();
        if slot.siblings.len() > 1 {
            label += &format!(" {}/{}", slot.active_idx + 1, slot.siblings.len());
        }
        labels.push(if i == stack.active_slot {
            format!("[{label}]")
        } else {
            label
        });
    }
    let mut label = labels.join(" > ");
    if label.len() > width
        && let Some(active) = labels.get(stack.active_slot)
    {
        label = format!(
            "{active} · layer {}/{}",
            stack.active_slot + 1,
            labels.len()
        );
    }
    Line::styled(label, ACCENT)
}

fn tree_line(
    tab: &SessionState,
    row: SyntaxRow,
    selected: bool,
    width: usize,
    coverage: &CoverageMap,
) -> Option<Line<'static>> {
    let view = if row.enclosing {
        &tab.packet_branch.as_ref()?.parent
    } else {
        tab.inspect_view.as_ref()?
    };
    let node = view.tree.get(row.id)?;
    let path = view.tree.node_path(row.id);
    let loading = !row.enclosing && tab.unit_loading(row.id);
    let problem = !row.enclosing && tab.unit_problem(row.id).is_some();
    let error = problem || node.status != NodeStatus::Ok;
    let attachment = view.tree.attachments_for(row.id).next().is_some();
    let lazy = row.deferred
        || attachment
        || (!row.has_children
            && (view.transport_packet(row.id).is_some() || view.expandable(row.id)));
    let mounted = row.enclosing && tab.packet_branch.as_ref().is_some_and(|b| b.node == row.id);
    let marker = if loading {
        '…'
    } else if lazy {
        '↗'
    } else if mounted {
        '−'
    } else if row.has_children {
        if tab.is_path_collapsed(view.target, &path) {
            '+'
        } else {
            '−'
        }
    } else {
        ' '
    };
    let flag = if error || view.range_blocked(row.id) {
        '!'
    } else if !row.enclosing && tab.watched_fields.contains(&path) {
        '*'
    } else {
        ' '
    };
    let indent = (row.depth * 2).min(width / 3);
    let mut label = format!("{flag}{:indent$}{marker} {}", "", node.display_name());
    if loading {
        label += " · loading";
    } else if attachment {
        label += " · decoded";
    } else if row.deferred {
        label += " · inspect";
    } else if !matches!(node.value, SyntaxValue::Group) {
        label += &format!(" = {}", value(view, node, coverage));
    }
    let style = if error {
        WARNING
    } else if row.enclosing {
        DIM
    } else if lazy {
        ACCENT
    } else {
        Style::new()
    };
    Some(Line::styled(
        label,
        if selected {
            style.patch(SELECTED)
        } else {
            style
        },
    ))
}

fn value(view: &InspectView, node: &SyntaxNode, coverage: &CoverageMap) -> String {
    if coverage.is_opaque(node.id) {
        return format!("{} bits (opaque)", node.span.effective_bits);
    }
    match &node.value {
        SyntaxValue::Text(_)
            if view.payload_kind == PayloadKind::TextUtf8
                || matches!(
                    view.backing,
                    ByteBacking::Transport { .. } | ByteBacking::Redacted { .. }
                ) =>
        {
            "[redacted]".into()
        }
        SyntaxValue::Text(text) => clean(&text.chars().take(128).collect::<String>()),
        SyntaxValue::OmittedRange {
            start_index,
            end_index,
            total,
        } => format!(
            "{} of {total} omitted",
            end_index.saturating_sub(*start_index)
        ),
        SyntaxValue::BytesRange { len, .. } => format!("{len} B"),
        _ => node.formatted_value(),
    }
}
