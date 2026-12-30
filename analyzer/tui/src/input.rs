//! Modal, single-line editing. Pasted text never reaches the shortcut dispatcher.
use analyzer_app::{AppCommand, Location, SessionState, TimeMatch};
use analyzer_core::{DiagnosticId, EntityAnchor, FrameId, PacketId, SignalingId, TransportId};
use crossterm::event::KeyCode;
use ratatui::{
    Frame,
    layout::Rect,
    text::{Line, Span},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::{
    export::{Kind, safe_path_input},
    ui::{ACCENT, clean},
};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Locate,
    Filter,
    Actions,
    Open,
    Save(Kind),
}

pub(super) struct Editor {
    pub mode: Mode,
    pub source: analyzer_app::SessionId,
    text: String,
    cursor: usize,
    choice: usize,
}

const ACTIONS: &[(&str, KeyCode)] = &[
    ("Overview", KeyCode::Char('1')),
    ("Timing", KeyCode::Char('2')),
    ("Bitstream", KeyCode::Char('3')),
    ("Video pixels and references", KeyCode::Char('4')),
    ("Audio samples and spectrum", KeyCode::Char('5')),
    ("Go to record or timestamp", KeyCode::Char('g')),
    ("Issues", KeyCode::Char('i')),
    ("Filter records", KeyCode::Char(':')),
    ("Toggle filter / highlight", KeyCode::Char('h')),
    ("Next filter match", KeyCode::Char('n')),
    ("Mark current position", KeyCode::Char('m')),
    ("Recall next mark", KeyCode::Char('M')),
    ("Back in history", KeyCode::Backspace),
    ("Forward in history", KeyCode::Char('F')),
    ("Open another recording", KeyCode::Char('o')),
    ("Compare with another recording", KeyCode::Char('C')),
    ("Mark range start", KeyCode::Char('I')),
    ("Mark range end", KeyCode::Char('O')),
    ("Clear marked range", KeyCode::Char('R')),
    ("Export a clip", KeyCode::Char('e')),
    ("Save diagnostic report", KeyCode::Char('D')),
    ("Reproduce as CLI command or JSON plan", KeyCode::Char('y')),
    ("Pause or resume live updates", KeyCode::Char('P')),
    ("Follow live tail / pin selection", KeyCode::Char('L')),
    ("Stop live capture", KeyCode::Char('S')),
    ("Toggle full panel", KeyCode::Char('f')),
    ("Show keyboard help", KeyCode::Char('?')),
];

impl Editor {
    pub fn new(mode: Mode, text: String, source: analyzer_app::SessionId) -> Self {
        Self {
            mode,
            source,
            cursor: text.len(),
            text,
            choice: 0,
        }
    }

    pub fn value(&self) -> &str {
        &self.text
    }

    pub fn stale(&self, active: analyzer_app::SessionId) -> bool {
        self.mode != Mode::Open && self.source != active
    }

    pub fn accepts_path(&self) -> bool {
        !matches!(self.mode, Mode::Open | Mode::Save(_)) || safe_path_input(&self.text)
    }

    fn left(&self) -> usize {
        self.text[..self.cursor]
            .grapheme_indices(true)
            .next_back()
            .map_or(0, |(start, _)| start)
    }

    fn right(&self) -> usize {
        self.cursor
            + self.text[self.cursor..]
                .graphemes(true)
                .next()
                .map_or(0, str::len)
    }

    pub fn insert(&mut self, text: &str) -> bool {
        if self.text.len().saturating_add(text.len()) > 4096 || clean(text) != text {
            return false;
        }
        self.text.insert_str(self.cursor, text);
        self.cursor += text.len();
        self.choice = 0;
        true
    }

    pub fn edit(&mut self, key: KeyCode) -> bool {
        match key {
            KeyCode::Char(c) => return self.insert(c.encode_utf8(&mut [0; 4])),
            KeyCode::Left => self.cursor = self.left(),
            KeyCode::Right => self.cursor = self.right(),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.text.len(),
            KeyCode::Backspace => {
                let start = self.left();
                self.text.drain(start..self.cursor);
                self.cursor = start;
                self.choice = 0;
            }
            KeyCode::Delete => {
                self.text.drain(self.cursor..self.right());
                self.choice = 0;
            }
            KeyCode::Down if self.mode == Mode::Actions => {
                self.choice = (self.choice + 1).min(self.matches().count().saturating_sub(1));
            }
            KeyCode::Up if self.mode == Mode::Actions => {
                self.choice = self.choice.saturating_sub(1)
            }
            _ => {}
        }
        true
    }

    fn matches(&self) -> impl Iterator<Item = &'static (&'static str, KeyCode)> {
        let query = self.text.to_ascii_lowercase();
        ACTIONS
            .iter()
            .filter(move |(name, _)| name.to_ascii_lowercase().contains(&query))
    }

    pub fn action(&self) -> Option<KeyCode> {
        self.matches().nth(self.choice).map(|(_, key)| *key)
    }

    pub fn hint(&self) -> String {
        match self.mode {
            Mode::Locate => {
                "#11   90ms   picture:1   display:2   0x2E7BEB.1   slice_type   pixel:326,325   sample:912,0"
                    .into()
            }
            Mode::Filter => r#"frame.type == "key"   ·   empty clears the query"#.into(),
            Mode::Open => "Local path   ·   Enter open in new tab   Esc cancel".into(),
            Mode::Save(Kind::Clip) => {
                "New clip path   ·   Enter review before writing   Esc cancel".into()
            }
            Mode::Save(Kind::Report) => {
                "New report path (.md or .json)   ·   Enter review   Esc cancel".into()
            }
            Mode::Actions => {
                let total = self.matches().count();
                self.matches().nth(self.choice).map_or_else(
                    || "No matching action".into(),
                    |(name, key)| {
                        let shortcut = match key {
                            KeyCode::Char(c) => c.to_string(),
                            _ => "Backspace".into(),
                        };
                        format!(
                            "↑↓  {}/{}   {name}   [{shortcut}]   Enter run",
                            self.choice + 1,
                            total
                        )
                    },
                )
            }
        }
    }

    pub fn render(&self, frame: &mut Frame<'_>, area: Rect) {
        let prompt = match self.mode {
            Mode::Locate => "Go to  ",
            Mode::Filter => "Filter  ",
            Mode::Actions => "Action  ",
            Mode::Open => "Open  ",
            Mode::Save(Kind::Clip) => "Clip  ",
            Mode::Save(Kind::Report) => "Report  ",
        };
        if !self.accepts_path() {
            frame.render_widget(
                Line::styled("Local path required · Esc cancel", ACCENT),
                area,
            );
            return;
        }
        let mut start = self.cursor;
        let mut x = prompt.width();
        for (i, cluster) in self.text[..self.cursor].grapheme_indices(true).rev() {
            if x + cluster.width() >= area.width as usize {
                break;
            }
            x += cluster.width();
            start = i;
        }
        frame.render_widget(
            Line::from(vec![
                Span::styled(prompt, ACCENT),
                Span::raw(&self.text[start..]),
            ]),
            area,
        );
        if x < area.width as usize {
            frame.set_cursor_position((area.x + x as u16, area.y));
        }
    }
}

pub(super) enum ProbePoint {
    Pixel(u32, u32),
    Sample(usize, Option<usize>),
}

impl ProbePoint {
    pub fn parse(text: &str) -> Result<Option<Self>, &'static str> {
        if let Some(coords) = text.strip_prefix("pixel:") {
            const USAGE: &str = "Use pixel:x,y with two non-negative coordinates";
            let (x, y) = coords.split_once(',').ok_or(USAGE)?;
            return Ok(Some(Self::Pixel(
                x.trim().parse().map_err(|_| USAGE)?,
                y.trim().parse().map_err(|_| USAGE)?,
            )));
        }
        if let Some(coords) = text.strip_prefix("sample:") {
            const USAGE: &str = "Use sample:index or sample:index,channel (zero-based)";
            let (sample, channel) = match coords.split_once(',') {
                Some((sample, channel)) => {
                    (sample, Some(channel.trim().parse().map_err(|_| USAGE)?))
                }
                None => (coords, None),
            };
            return Ok(Some(Self::Sample(
                sample.trim().parse().map_err(|_| USAGE)?,
                channel,
            )));
        }
        Ok(None)
    }
}

pub(super) fn locate(tab: &SessionState, query: &str) -> Result<AppCommand, String> {
    let query = query.trim();
    if let Some(value) = query
        .strip_prefix("0x")
        .or_else(|| query.strip_prefix("0X"))
    {
        let (byte, bit) = match value.split_once('.') {
            Some((hex, bit)) => {
                let bit = bit
                    .parse::<u8>()
                    .ok()
                    .filter(|b| *b < 8)
                    .ok_or("Expected bit 0 through 7")?;
                (hex, Some(bit))
            }
            None => (value, None),
        };
        let offset = usize::from_str_radix(byte, 16).map_err(|_| "Invalid hex address")?;
        let location = tab
            .address_location(offset, bit)
            .ok_or("Unmapped address in the displayed byte domain")?;
        return Ok(AppCommand::Locate(location));
    }
    if query.contains(':')
        || query.starts_with(['#', '+', '-'])
        || query.starts_with(|c: char| c.is_ascii_digit())
    {
        entity(tab, query).map_err(str::to_owned)
    } else {
        crate::syntax::find_field(tab, query)
    }
}

fn entity(tab: &SessionState, query: &str) -> Result<AppCommand, &'static str> {
    let query = query.trim();
    let session = &tab.session;
    if let Some((location, _)) = tab.video_location(query) {
        return Ok(AppCommand::Locate(location));
    }
    if let Some(ms) = query
        .strip_suffix("ms")
        .or_else(|| query.strip_prefix("pts:"))
    {
        let pts = ms
            .trim()
            .parse()
            .map_err(|_| "Expected an integer presentation time in ms")?;
        let target = tab
            .time_target(pts)
            .ok_or("No presentation clock for this track")?;
        return match tab.resolve_time(target) {
            TimeMatch::NoClock => Err("No presentation clock for this track"),
            TimeMatch::Outside => Err("Outside this track's presentation time"),
            TimeMatch::Gap => Err("In a presentation gap on this track"),
            TimeMatch::Nearest(_) | TimeMatch::Indexing => {
                Ok(AppCommand::Locate(Location::Time(target)))
            }
        };
    }
    let (kind, value) = query.split_once(':').unwrap_or(("record", query));
    let id = value
        .trim()
        .strip_prefix('#')
        .unwrap_or(value.trim())
        .parse::<u32>()
        .map_err(|_| "Expected a non-negative ID or a timestamp such as 90ms")?;
    let anchor = match kind {
        "record" if session.frame(FrameId(id)).is_some() => {
            return Ok(AppCommand::Locate(Location::Record(FrameId(id))));
        }
        "packet" if session.packet(PacketId(id)).is_some() => EntityAnchor::Packet(PacketId(id)),
        "transport" if session.transport_event(TransportId(id)).is_some() => {
            EntityAnchor::Transport(TransportId(id))
        }
        "signal" if session.signaling_event(SignalingId(id)).is_some() => {
            EntityAnchor::Signaling(SignalingId(id))
        }
        "issue"
            if session
                .diagnostics
                .get(id as usize)
                .is_some_and(|issue| issue.id == DiagnosticId(id)) =>
        {
            EntityAnchor::Issue(DiagnosticId(id))
        }
        _ => return Err("No such entity in the indexed data"),
    };
    Ok(AppCommand::SelectAnchor(anchor))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn video_destinations_select_the_producer_or_the_exact_output() {
        use analyzer_core::presentation::{DisplayEventId, PictureId};
        use analyzer_playback::VideoSelection;
        let ivf = include_bytes!("../../inputs/tests/svt-av2.ivf");
        let raw = [&ivf[44..286], &ivf[298..]].concat();
        let session = analyzer_inputs::Inputs::from_bytes("sample.av2", raw.into(), None).unwrap();
        let (mut engine, _) =
            analyzer_app::WorkspaceEngine::new(vec![("svt".into(), None, session)]);
        for (query, record, expected) in [
            ("picture:1", 4, VideoSelection::Picture(PictureId(1))),
            ("display:1", 6, VideoSelection::Display(DisplayEventId(1))),
            ("display:2", 6, VideoSelection::Display(DisplayEventId(2))),
        ] {
            let command = locate(engine.active_tab(), query).unwrap();
            engine.reduce(command);
            let tab = engine.active_tab();
            assert_eq!(tab.analysis_view, analyzer_app::AnalysisView::Video);
            assert_eq!(tab.selection.selected_frame, Some(FrameId(record)));
            assert_eq!(tab.decode_selection, expected);
        }
        for query in ["0ms", "display:3", "picture:99", "display:##0"] {
            assert!(locate(engine.active_tab(), query).is_err(), "{query}");
        }
    }

    #[test]
    fn edits_whole_graphemes_and_rejects_oversize_or_multiline_paste() {
        let mut editor = Editor::new(
            Mode::Locate,
            "中a\u{301}🙂".into(),
            analyzer_app::SessionId(0),
        );
        editor.edit(KeyCode::Left);
        editor.edit(KeyCode::Backspace);
        assert_eq!(editor.value(), "中🙂");
        assert!(!editor.insert("\nq"));
        assert!(!editor.insert(&"a".repeat(4096)));
        editor.edit(KeyCode::Delete);
        assert_eq!(editor.value(), "中");
    }
}
