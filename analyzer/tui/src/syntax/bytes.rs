//! Grid addresses belong to the displayed source. The application takes
//! display offsets for bytes and physical, tree-local positions for bits.
use crossterm::event::KeyCode;
use ratatui::{
    Frame,
    layout::Rect,
    style::Style,
    text::{Line, Span},
    widgets::Paragraph,
};
use unicode_width::UnicodeWidthStr;

use analyzer_app::{AppCommand, ByteDomain, ByteProjection, SessionState};
use analyzer_core::{ByteBacking, InspectView, PayloadKind, WireLayout};
use wire_codec::{BitOrder, BitPos, BitSpan, CoverageMap, NodeStatus, SyntaxNode, SyntaxValue};

use super::value;
use crate::ui::{ACCENT, DIM, SELECTED, WARNING, clean, panel, wrap_lines};

#[derive(Default)]
pub(super) struct BytesPane {
    bit_mode: bool,
    columns: usize,
    rows: usize,
}

impl BytesPane {
    pub(super) fn remember_bit(&mut self, tab: &SessionState, pos: BitPos) {
        // The engine owns the address. Only the arrow-key mode is local.
        self.bit_mode = pos.bit < 8
            && tab
                .inspect_view
                .as_ref()
                .is_some_and(|view| (pos.byte as usize) < view.raw_bytes.len());
    }

    fn start_bit(tab: &SessionState, local: usize) -> u8 {
        let Some(view) = &tab.inspect_view else {
            return 0;
        };
        if let Some(pos) = tab.selection.selected_bit()
            && pos.byte as usize == local
        {
            return pos.bit;
        }
        tab.selection
            .selected_node_id
            .and_then(|id| view.tree.get(id))
            .filter(|n| n.span.start.byte as usize == local)
            .map_or(0, |n| n.span.start.bit)
    }

    pub(super) fn key(&mut self, key: KeyCode, tab: &SessionState) -> Option<AppCommand> {
        use KeyCode::*;
        let map = tab.navigation_bytes();
        match key {
            Enter
                if tab
                    .selection
                    .selected_node_id
                    .is_some_and(|id| tab.unit_loading(id)) =>
            {
                return Some(AppCommand::ExpandSyntaxNode(
                    tab.selection.selected_node_id?,
                ));
            }
            Char('b') => return map.alternative.map(AppCommand::SetByteDomain),
            Char(' ') => {
                self.bit_mode = !self.bit_mode;
                return None;
            }
            _ => {}
        }
        let end = map.source.len().checked_sub(1)?;
        let columns = self.columns.max(1);
        let page = self.rows.max(1) * columns;
        let current = tab.adjacent_display_byte(0).unwrap_or(0);
        let mut bit = map
            .to_local(current)
            .map_or(0, |local| Self::start_bit(tab, local));
        let next = match key {
            Home => 0,
            End => end,
            Up => current.saturating_sub(columns),
            Down => current.saturating_add(columns).min(end),
            PageUp => current.saturating_sub(page),
            PageDown => current.saturating_add(page).min(end),
            Left if self.bit_mode && bit > 0 => {
                bit -= 1;
                current
            }
            Right if self.bit_mode && bit < 7 => {
                bit += 1;
                current
            }
            Left => {
                bit = 7;
                current.checked_sub(1)?
            }
            Right if current < end => {
                bit = 0;
                current + 1
            }
            Enter => current,
            _ => return None,
        };
        if self.bit_mode {
            if let Some(local) = map.to_local(next) {
                let pos = BitPos::new(u32::try_from(local).ok()?, bit);
                return Some(AppCommand::SelectBit(pos));
            }
            // Resolve the position against the new owner in a single history
            // step. Moving left across a record boundary lands on bit 7.
            return tab
                .address_location(next, Some(bit))
                .map(AppCommand::Locate);
        }
        Some(AppCommand::SelectDisplayByte(next))
    }

    pub(super) fn render(
        &mut self,
        frame: &mut Frame<'_>,
        area: Rect,
        tab: &SessionState,
        focused: bool,
        coverage: &CoverageMap,
    ) {
        let Some(view) = &tab.inspect_view else {
            let inner = panel(frame, area, "Hex / Bits", focused);
            frame.render_widget(Paragraph::new("No bytes selected").style(DIM), inner);
            return;
        };
        let map = tab.byte_projection(view);
        let mut title = format!(
            "{} · {}",
            if self.bit_mode { "Bits" } else { "Hex" },
            map.domain.label()
        );
        if let Some(alt) = map.alternative {
            title += &format!(" · b {}", alt.label());
        }
        let area = panel(frame, area, &title, focused);
        if area.is_empty() {
            return;
        }
        let node = tab
            .selection
            .selected_node_id
            .and_then(|id| view.tree.get(id));
        let span = node.map(|n| n.span).unwrap_or_default();
        let field = span.byte_range();
        let local = tab
            .selection
            .selected_byte_offset
            .or_else(|| (!field.is_empty()).then_some(field.start));
        let mapped = local.and_then(|i| map.to_display(i));
        let center = mapped
            .or_else(|| map.display_ranges(field.clone()).first().map(|p| p.start))
            .or_else(|| tab.adjacent_display_byte(0))
            .unwrap_or(0);
        let height = area.height as usize;
        let width = area.width as usize;
        let mut lines = Vec::new();
        let private = protected(view);
        if private {
            lines.push(Line::styled("Text bytes redacted", WARNING));
        } else if let ByteBacking::Reassembled { source_ranges, .. } = &view.backing {
            lines.push(Line::styled(
                format!("Reassembled · {} parts", source_ranges.len()),
                DIM,
            ));
        } else if matches!(view.backing, ByteBacking::Decoded { .. }) {
            lines.push(Line::styled("Decoded · local offsets", DIM));
        }
        if let Some(node) = node {
            field_lines(&mut lines, tab, view, node, width, height, coverage);
            if !field.is_empty() && map.domain != ByteDomain::Local && lines.len() + 2 < height {
                let description = map.describe_field(field.clone());
                lines.push(Line::styled(description, DIM));
            }
        }
        if let Some(local) = local {
            let bit = tab.selection.selected_bit().map(|pos| pos.bit);
            let visible = !private && show_byte(tab, view, &map, Some(local));
            let display = match (map.domain, mapped) {
                (ByteDomain::Local, _) => String::new(),
                (_, Some(at)) => format!(" · 0x{at:X}"),
                (_, None) => " · unmapped".into(),
            };
            let suffix = bit.map_or_else(String::new, |bit| format!(":{bit}"));
            lines.push(Line::from(format!("Local 0x{local:X}{suffix}{display}")));
            if visible && let Some(&byte) = view.raw_bytes.get(local) {
                lines.push(bit_line(view, span, local, bit, byte));
            }
        }
        if !private && !map.source.is_empty() {
            let digits = format!("{:X}", map.source.len() - 1).len().max(4);
            self.columns = [16, 8, 4, 2, 1]
                .into_iter()
                .find(|&n| digits + 1 + 3 * n <= width)
                .unwrap_or(1);
            self.rows = height.saturating_sub(lines.len());
            let first = (center / self.columns).saturating_sub(self.rows / 2).min(
                map.source
                    .len()
                    .div_ceil(self.columns)
                    .saturating_sub(self.rows),
            );
            for row in first..first + self.rows {
                let start = row * self.columns;
                if start >= map.source.len() {
                    break;
                }
                let end = start.saturating_add(self.columns).min(map.source.len());
                let Ok(bytes) = map.source.slice_bytes(start..end) else {
                    lines.push(Line::styled("Byte range unavailable", WARNING));
                    break;
                };
                let mut line = vec![Span::styled(format!("{start:0digits$X}  "), DIM)];
                for (i, &byte) in bytes.iter().enumerate() {
                    let at = start + i;
                    let offset = map.to_local(at);
                    let style = if Some(at) == mapped {
                        SELECTED
                    } else if offset.is_some_and(|i| is_escape(view, i)) {
                        WARNING
                    } else if offset.is_some_and(|i| field.contains(&i)) {
                        ACCENT
                    } else if offset.is_some() {
                        Style::new()
                    } else {
                        DIM
                    };
                    let text = if show_byte(tab, view, &map, offset) {
                        format!("{byte:02X}")
                    } else {
                        "**".to_owned()
                    };
                    line.push(Span::styled(text, style));
                    line.push(Span::raw(" "));
                }
                lines.push(Line::from(line));
            }
        }
        frame.render_widget(Paragraph::new(lines), area);
    }
}

// As with CLI reports, keep numeric structure available for textual protocols
// without printing credentials, SDP, raw header bytes or diagnostic text.
fn protected(view: &InspectView) -> bool {
    view.payload_kind == PayloadKind::TextUtf8
        || matches!(view.backing, ByteBacking::Redacted { .. })
        || matches!(view.backing, ByteBacking::Transport { kind, .. } if kind.layout == WireLayout::Text)
}

fn show_byte(
    tab: &SessionState,
    view: &InspectView,
    map: &ByteProjection,
    local: Option<usize>,
) -> bool {
    if let ByteBacking::Transport { transport_id, .. } = view.backing {
        return tab
            .session
            .transport_event(transport_id)
            .and_then(|e| e.wire.as_ref())
            .is_some_and(|record| local.and_then(|i| record.media_offset(i)).is_some());
    }
    // Wire views can include adjacent requests or headers around a split tag.
    map.domain.direction().is_none() || local.is_some()
}

fn is_escape(view: &InspectView, local: usize) -> bool {
    u32::try_from(local).is_ok_and(|i| view.tree.ebsp_escapes.binary_search(&i).is_ok())
}

fn bit_line(
    view: &InspectView,
    span: BitSpan,
    local: usize,
    bit: Option<u8>,
    byte: u8,
) -> Line<'static> {
    let escape = is_escape(view, local);
    let mut cells = Vec::with_capacity(10);
    for i in 0..8 {
        let shift = match span.bit_order {
            BitOrder::Msb0 => 7 - i,
            BitOrder::Lsb0 => i,
        };
        let style = if bit == Some(i) {
            SELECTED
        } else if escape {
            WARNING
        } else if span.contains_bit(BitPos::new(local as u32, i)) {
            ACCENT
        } else {
            DIM
        };
        cells.push(Span::styled(
            if (byte >> shift) & 1 == 1 { "1" } else { "0" },
            style,
        ));
    }
    let order = match span.bit_order {
        BitOrder::Msb0 => "MSB0",
        BitOrder::Lsb0 => "LSB0",
    };
    cells.push(Span::styled(format!(" {order} 0x{byte:02X}"), DIM));
    if escape {
        cells.push(Span::styled(" · escape", WARNING));
    }
    Line::from(cells)
}

fn field_lines(
    lines: &mut Vec<Line<'static>>,
    tab: &SessionState,
    view: &InspectView,
    node: &SyntaxNode,
    width: usize,
    height: usize,
    coverage: &CoverageMap,
) {
    let mut path = view.tree.logical_node_path(node.id);
    if path.is_empty() {
        path = node.display_name().into_owned();
    }
    // Wrap at schema boundaries first. A one-character overflow should
    // move the whole leaf to the next row, keeping its name searchable.
    let max_rows = (height / 6).clamp(1, 4);
    let path = clean(&path);
    let mut rows = Vec::new();
    let mut line = String::new();
    for segment in path.split_inclusive('.') {
        if !line.is_empty() && line.width() + segment.width() > width {
            rows.push(Line::styled(std::mem::take(&mut line), ACCENT));
        }
        line.push_str(segment);
    }
    rows.push(Line::styled(line, ACCENT));
    let mut rows = wrap_lines(rows, width);
    let first = rows.len().saturating_sub(max_rows);
    if first > 0 && rows[first].width() < width {
        rows[first].spans.insert(0, "…".into());
    }
    lines.extend(rows.into_iter().skip(first));
    let state = match node.status {
        NodeStatus::Invalid => "Invalid",
        NodeStatus::Truncated => "Truncated",
        NodeStatus::Ok if view.range_blocked(node.id) => "Limited",
        NodeStatus::Ok if matches!(node.value, SyntaxValue::OmittedRange { .. }) => "Omitted",
        NodeStatus::Ok => "OK",
    };
    let style = if state == "OK" { Style::new() } else { WARNING };
    lines.push(Line::styled(
        format!(
            "{state} · {} · {}",
            value(view, node, coverage),
            node.coding
        ),
        style,
    ));
    if tab.unit_loading(node.id) {
        lines.push(Line::styled("Reading fields · Enter cancels", ACCENT));
    } else if let Some(problem) = tab.unit_problem(node.id) {
        lines.push(Line::styled(clean(problem), WARNING));
    }
    if let Some((id, lengths)) = tab.damaged_length()
        && id == node.id
    {
        lines.push(Line::styled(
            format!(
                "Length {} B · {} available",
                lengths.declared_bytes.value, lengths.available_bytes.value
            ),
            WARNING,
        ));
    }
    if height >= 8 {
        let span = node.span;
        let range = if span.effective_bits == 0 {
            "No physical bits".to_owned()
        } else if span.effective_bits == 1 {
            format!("{}..{} · 1 bit", span.start, span.end)
        } else {
            format!(
                "{}..{} · {} bits",
                span.start, span.end, span.effective_bits
            )
        };
        lines.push(Line::styled(range, DIM));
    }
}
