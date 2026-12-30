//! Interactive terminal host for the Analyzer workspace.
//!
//! Only the event loop mutates the engine. Workers return immutable results,
//! and input is restored before a CLI diagnostic is printed.

mod audio;
mod browse;
mod compare;
mod export;
mod input;
mod live;
mod media;
mod open;
mod recipe;
mod screen;
mod syntax;
mod terminal;
mod ui;
mod video;
mod workspace;

#[cfg(test)]
mod tests;

use std::{io, path::PathBuf, time::Duration};

pub use analyzer_app::AnalysisView;
use analyzer_core::AnalyzerError;
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers};
pub use export::display_local_path;
pub use recipe::{AudioCursor, Recipe, RecipeBuilder, Replay};

use terminal::Screen;
use workspace::Workspace;

pub enum Source {
    Demo,
    Live {
        url: String,
        options: analyzer_live::CaptureOptions,
    },
    File {
        path: PathBuf,
        init: Option<PathBuf>,
        options: analyzer_inputs::InputOptions,
    },
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("TUI requires an interactive input and output terminal with cursor addressing")]
    NotInteractive(#[source] io::Error),
    #[error("terminal I/O failed ({:?})", .0.kind())]
    Terminal(#[source] io::Error),
    #[error("interactive session interrupted")]
    Interrupted,
    #[error("could not open the recording")]
    Analyze(#[from] AnalyzerError),
    #[error("could not save export")]
    Export(#[source] AnalyzerError),
    #[error("{}", .0.public_message())]
    Capture(#[from] analyzer_live::LiveCaptureError),
    #[error("{0}")]
    Invalid(&'static str),
    #[error("Analyzer background worker stopped unexpectedly")]
    Worker,
    #[error("could not start an Analyzer worker ({:?})", .0.kind())]
    StartWorker(#[source] io::Error),
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        match error.kind() {
            io::ErrorKind::Interrupted => Self::Interrupted,
            io::ErrorKind::Unsupported => Self::NotInteractive(error),
            _ => Self::Terminal(error),
        }
    }
}

/// Own the terminal and interrupt signals for the lifetime of one CLI invocation.
pub fn run(
    source: Source,
    record: Option<u32>,
    view: Option<AnalysisView>,
    playback: analyzer_playback::Playback,
    make_recipe: RecipeBuilder,
) -> Result<(), Error> {
    let mut screen = Screen::enter()?;
    let mut app = Workspace::new(source, record, view, playback)?;
    app.make_recipe = Some(make_recipe);
    let result = drive(&mut screen, &mut app);
    let restored = screen.restore();
    let closed = app.close();
    if result.is_err()
        && let Err(error) = &restored
    {
        tracing::error!(kind = ?error.kind(), "terminal recovery failed after session error");
    }
    if (result.is_err() || restored.is_err()) && closed.is_err() {
        tracing::error!("background cleanup failed during shutdown");
    }
    result?;
    restored?;
    closed?;
    if let Some(text) = app.print_on_exit {
        use std::io::Write;
        writeln!(io::stdout().lock(), "{text}")?;
    }
    Ok(())
}

fn drive(screen: &mut Screen, app: &mut Workspace) -> Result<(), Error> {
    let mut dirty = true;
    loop {
        dirty |= app.poll()?;
        if dirty {
            screen.draw(|frame| app.draw(frame))?;
            dirty = false;
        }
        let timeout = if app.busy() {
            Duration::from_millis(40)
        } else {
            Duration::from_secs(1)
        };
        match screen.read(timeout)? {
            Some(Event::Key(key)) if key.kind != KeyEventKind::Release => {
                if key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('c') {
                    return Err(Error::Interrupted);
                }
                if key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER)
                {
                    continue;
                }
                if !app.key(key.code)? {
                    return Ok(());
                }
                dirty = true;
            }
            Some(Event::Paste(text)) => dirty |= app.paste(&text),
            Some(Event::Resize(..) | Event::FocusGained) => dirty = true,
            _ => {}
        }
    }
}
