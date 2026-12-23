use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::{Line, Span},
    widgets::{Block, BorderType},
};

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub(crate) const SELECTED: Style = Style::new().add_modifier(Modifier::REVERSED);
pub(crate) const ACCENT: Style = Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD);
pub(crate) const DIM: Style = Style::new().add_modifier(Modifier::DIM);
pub(crate) const WARNING: Style = Style::new().fg(Color::Yellow).add_modifier(Modifier::BOLD);

/// Text from a recording, path or clipboard must never become terminal commands.
pub(crate) fn clean(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            '\u{061c}'
            | '\u{200e}'
            | '\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2066}'..='\u{2069}' => '�',
            c if c.is_control() => '�',
            c => c,
        })
        .collect()
}

pub(crate) fn panel(frame: &mut Frame<'_>, area: Rect, title: &str, focused: bool) -> Rect {
    let title = clean(title);
    let block = Block::bordered()
        .border_type(if focused {
            BorderType::Thick
        } else {
            BorderType::Plain
        })
        .border_style(if focused { ACCENT } else { DIM })
        .title(Span::styled(
            format!(" {title} "),
            if focused { ACCENT } else { Style::new() },
        ));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    inner
}

/// Count physical rows for scrolling. A long, unbroken code or track label
/// must remain fully accessible, including on a single-pane terminal.
pub(crate) fn wrap_lines(lines: Vec<Line<'static>>, width: usize) -> Vec<Line<'static>> {
    let mut rows = Vec::with_capacity(lines.len());
    for line in lines {
        if line.width() <= width {
            rows.push(line);
            continue;
        }
        let text = line.to_string();
        let (mut start, mut used) = (0, 0);
        for (offset, grapheme) in text.grapheme_indices(true) {
            let columns = grapheme.width();
            if used > 0 && used + columns > width {
                rows.push(Line::styled(text[start..offset].to_owned(), line.style));
                start = offset;
                used = 0;
            }
            used += columns;
        }
        rows.push(Line::styled(text[start..].to_owned(), line.style));
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn control_sequences_cannot_escape_a_row() {
        assert_eq!(clean("你🍁\x1b[2J\r\n\u{9b}\u{202e}"), "你🍁�[2J����");
    }
}
