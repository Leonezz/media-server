//! The CLI owns argument and plan syntax. The terminal only snapshots the
//! committed selection and returns the explicitly chosen text after teardown.
use std::path::{Path, PathBuf};

use analyzer_app::{SessionId, SessionState};
use analyzer_playback::reconstruction::Component;
use crossterm::event::KeyCode;
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    text::Line,
    widgets::{Clear, Paragraph},
};
use wire_codec::BitPos;

use crate::{
    Source,
    ui::{ACCENT, DIM, clean, panel, wrap_lines},
};

/// Cursors checked against the current decode. A shorter access unit can
/// legitimately leave a remembered sample or FFT bin outside the current view.
#[derive(Clone, Copy)]
pub struct AudioCursor {
    pub channel: usize,
    pub sample: Option<usize>,
    pub bin: Option<usize>,
}

/// All coordinates refer to the selected tab, never a list preview.
pub struct Replay<'a> {
    pub tab: &'a SessionState,
    pub init: Option<&'a Path>,
    pub pixel: Option<(u32, u32)>,
    pub component: Component,
    pub audio: Option<AudioCursor>,
    pub bit: Option<BitPos>,
    pub demo: bool,
    pub deep: bool,
}

pub struct Recipe {
    pub command: String,
    pub plan: Option<String>,
    /// Host invocation for the displayed plan, using the same source arguments.
    pub run: Option<String>,
    pub note: Option<String>,
}

pub type RecipeBuilder = for<'a> fn(Replay<'a>) -> Result<Recipe, &'static str>;

/// Only the first tab can be a built-in demo or a CLI-specified file pair.
/// Other tabs may have identical display names but never inherit its flags.
pub(super) struct Launch {
    pub session: Option<SessionId>,
    pub init: Option<PathBuf>,
    pub options: analyzer_inputs::InputOptions,
    pub demo: bool,
}

impl Launch {
    pub fn new(source: &Source) -> Self {
        Self {
            session: None,
            init: match source {
                Source::File { init, .. } => init.clone(),
                _ => None,
            },
            options: match source {
                Source::File { options, .. } => *options,
                _ => Default::default(),
            },
            demo: matches!(source, Source::Demo),
        }
    }
}

pub(super) struct Preview {
    recipe: Recipe,
    plan: bool,
    visible: bool,
    offset: usize,
    page: usize,
}

pub(super) enum Action {
    Close,
    Print(String),
    Stay,
}

impl Preview {
    pub fn new(recipe: Recipe) -> Result<Self, &'static str> {
        if std::iter::once(&recipe.command)
            .chain(&recipe.plan)
            .chain(&recipe.run)
            .any(|s| s.is_empty() || clean(s) != *s)
        {
            return Err("Cannot display control characters in a command or plan");
        }
        Ok(Self {
            recipe,
            plan: false,
            visible: false,
            offset: 0,
            page: 1,
        })
    }

    fn text(&self) -> &str {
        if self.plan
            && let Some(plan) = &self.recipe.plan
        {
            return plan;
        }
        &self.recipe.command
    }

    pub fn key(&mut self, key: KeyCode) -> Action {
        use KeyCode::*;
        match key {
            Esc | Char('q' | 'y') => return Action::Close,
            Enter if self.visible => return Action::Print(self.text().to_owned()),
            Tab | BackTab if self.recipe.plan.is_some() => {
                self.plan = !self.plan;
                self.visible = false;
                self.offset = 0;
            }
            Up => self.offset = self.offset.saturating_sub(1),
            Down => self.offset = self.offset.saturating_add(1),
            PageUp => self.offset = self.offset.saturating_sub(self.page),
            PageDown => self.offset = self.offset.saturating_add(self.page),
            Home => self.offset = 0,
            End => self.offset = usize::MAX,
            _ => {}
        }
        Action::Stay
    }

    pub fn render(&mut self, frame: &mut Frame<'_>, screen: Rect) {
        frame.render_widget(Clear, screen);
        self.visible = screen.width >= 32 && screen.height >= 8;
        if !self.visible {
            frame.render_widget(Line::styled("Resize to review · Esc", DIM), screen);
            return;
        }
        let [body, keys, exit] = Layout::vertical([
            Constraint::Min(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .areas(screen);
        let title = if self.plan {
            "Analysis plan · v1"
        } else {
            "CLI command · POSIX shell"
        };
        let inner = panel(frame, body, title, true);
        let mut rows = vec![Line::styled(self.text().to_owned(), ACCENT)];
        if let Some(note) = &self.recipe.note {
            rows.push(Line::from(""));
            rows.push(Line::from(clean(note)));
        }
        if self.plan
            && let Some(run) = &self.recipe.run
        {
            rows.push(Line::from(""));
            rows.push(Line::styled(
                "After saving this plan as query.json, run",
                DIM,
            ));
            rows.push(Line::from(run.clone()));
        }
        let rows = wrap_lines(rows, inner.width.max(1) as usize);
        self.page = inner.height.max(1) as usize;
        self.offset = self.offset.min(rows.len().saturating_sub(self.page));
        frame.render_widget(
            Paragraph::new(
                rows.into_iter()
                    .skip(self.offset)
                    .take(self.page)
                    .collect::<Vec<_>>(),
            ),
            inner,
        );
        let toggle = match (&self.recipe.plan, self.plan) {
            (Some(_), true) => "Tab command",
            (Some(_), false) => "Tab JSON plan",
            _ => "",
        };
        frame.render_widget(
            Line::styled(format!(" Esc return   {toggle}   ↑↓ scroll"), DIM),
            keys,
        );
        frame.render_widget(Line::styled(" Enter print text and exit", ACCENT), exit);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyCode::*;

    #[test]
    fn preview_keeps_output_unwrapped_and_never_prints_on_cancel() {
        let command = "yams-probe info 'two words.flv' --format json".to_owned();
        let mut preview = Preview::new(Recipe {
            command: command.clone(),
            plan: Some("{}".into()),
            run: Some("yams-probe run 'two words.flv' --plan query.json".into()),
            note: None,
        })
        .unwrap();
        assert!(matches!(preview.key(Esc), Action::Close));
        assert!(matches!(preview.key(End), Action::Stay));
        assert!(matches!(preview.key(Down), Action::Stay));
        assert!(matches!(preview.key(Enter), Action::Stay));
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(90, 10)).unwrap();
        term.draw(|frame| preview.render(frame, frame.area()))
            .unwrap();
        assert!(matches!(preview.key(Enter), Action::Print(s) if s == command));
        assert!(matches!(preview.key(Tab), Action::Stay));
        assert!(matches!(preview.key(Enter), Action::Stay));
        term.draw(|frame| {
            let area = frame.area();
            preview.render(frame, area);
        })
        .unwrap();
        let text = term
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|cell| cell.symbol())
            .collect::<String>();
        assert!(text.contains("yams-probe run 'two words.flv' --plan query.json"));
        assert!(matches!(preview.key(Enter), Action::Print(s) if s == "{}"));
        assert!(
            Preview::new(Recipe {
                command: "x\x1b[2J".into(),
                plan: None,
                run: None,
                note: None
            })
            .is_err()
        );
        assert!(
            Preview::new(Recipe {
                command: command.clone(),
                plan: Some("{}".into()),
                run: Some("run\nPRIVATE".into()),
                note: None,
            })
            .is_err()
        );
    }
}
