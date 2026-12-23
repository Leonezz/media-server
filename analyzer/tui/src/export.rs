//! The worker keeps the exact planned clip, including its non-Send writer,
//! borrowed from the captured session until the user confirms or cancels.
use std::{
    cell::Cell,
    io,
    path::{Path, PathBuf},
    sync::{
        Arc,
        mpsc::{self, Receiver, SyncSender},
    },
    thread::{self, JoinHandle},
};

use crossterm::event::KeyCode;
use ratatui::{
    Frame,
    layout::Rect,
    text::Line,
    widgets::{Clear, Paragraph, Wrap},
};

use analyzer_app::SessionState;
use analyzer_core::{
    AnalysisSession, AnalyzerError, AnalyzerResult, ExportPlan, ExportRange,
    export::{DoctorReport, ExistingFile, write_export},
};

use crate::{
    Error,
    ui::{ACCENT, DIM, WARNING, clean, panel, wrap_lines},
};

#[cfg(test)]
mod tests;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Clip,
    Report,
}

enum Job {
    Clip {
        marked: (usize, usize),
        range: ExportRange,
    },
    Report {
        json: bool,
        label: String,
    },
}

type Preview = Vec<Line<'static>>;

struct Worker {
    handle: JoinHandle<AnalyzerResult<usize>>,
    preview: Receiver<Preview>,
    // This is the only sender. Dropping it releases a worker at the prompt.
    confirm: Option<SyncSender<()>>,
}

impl Worker {
    fn finish(self) -> Result<AnalyzerResult<usize>, Error> {
        drop(self.confirm);
        self.handle.join().map_err(|_| Error::Worker)
    }
}

#[derive(Default)]
enum Phase {
    #[default]
    Closed,
    Planning,
    Confirm,
    Writing,
    Saved(usize),
    Failed(String),
}

#[derive(Default)]
pub(crate) struct Export {
    worker: Option<Worker>,
    phase: Phase,
    destination: String,
    rows: Preview,
    scroll: Cell<usize>,
    // A computed plan is not confirmation. Its complete contents must fit in
    // the most recent frame, including the destination and all warnings.
    confirm_visible: Cell<bool>,
}

impl Export {
    pub(crate) fn active(&self) -> bool {
        !matches!(self.phase, Phase::Closed)
    }

    pub(crate) fn busy(&self) -> bool {
        self.worker.is_some()
    }

    pub(crate) fn prepare(
        &mut self,
        kind: Kind,
        path: PathBuf,
        tab: &SessionState,
        mut protected: Vec<PathBuf>,
        capture_partial: bool,
    ) -> Result<(), String> {
        if self.busy() || self.active() {
            return Err("Finish the current export first".into());
        }
        let destination = display_local_path(&path)?.to_owned();
        let title = local_name(&tab.title).unwrap_or("Recording");
        let job = match kind {
            Kind::Clip => Job::Clip {
                marked: tab
                    .frame_range()
                    .ok_or("Set both I and O marks to export a clip")?,
                range: tab
                    .effective_export_range()
                    .ok_or("No clip exporter for this recording")?,
            },
            Kind::Report => Job::Report {
                // Stopped HTTP-FLV recordings can be reconstructed snapshots.
                // Their internal name still contains the host and port.
                label: local_name(&tab.session.name).unwrap_or(title).to_owned(),
                json: path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("json")),
            },
        };
        let session = Arc::clone(&tab.session);
        protected.extend(tab.source_path.iter().cloned());
        let (publish, preview) = mpsc::sync_channel(1);
        let (confirm, decision) = mpsc::sync_channel(1);
        let handle = thread::Builder::new()
            .name("probe-export".into())
            .spawn(move || {
                let approve = |rows: Preview| {
                    publish.send(rows).map_err(|_| AnalyzerError::Cancelled)?;
                    decision.recv().map_err(|_| AnalyzerError::Cancelled)
                };
                job.run(&session, &path, protected, approve)
            })
            .map_err(|error| Error::StartWorker(error).to_string())?;
        self.worker = Some(Worker {
            handle,
            preview,
            confirm: Some(confirm),
        });
        self.phase = Phase::Planning;
        self.confirm_visible.set(false);
        self.destination = destination;
        self.rows.clear();
        self.rows
            .push(Line::raw(format!("Session #{} · {title}", tab.id.0)));
        let (status, style) = if tab.coverage.is_some() {
            (" · partial index", WARNING)
        } else if capture_partial {
            (" · partial capture", WARNING)
        } else if tab.live.is_live {
            (" · live", DIM)
        } else {
            ("", DIM)
        };
        self.rows.push(Line::styled(
            format!(
                "Snapshot r{} · {} indexed records{status}",
                tab.session.revision,
                tab.session.frames.len(),
            ),
            style,
        ));
        self.scroll.set(0);
        Ok(())
    }

    pub(crate) fn poll(&mut self) -> Result<bool, Error> {
        let Some(worker) = self.worker.as_ref() else {
            return Ok(false);
        };
        if worker.handle.is_finished() {
            let result = self.worker.take().expect("finished worker").finish()?;
            if !self.active() {
                // Escape won the race with planning. No destination was opened.
                return Ok(true);
            }
            self.phase = match result {
                Ok(count) => Phase::Saved(count),
                Err(error) => Phase::Failed(explain(&error)),
            };
            self.scroll.set(0);
            return Ok(true);
        }
        if matches!(self.phase, Phase::Planning)
            && let Ok(rows) = worker.preview.try_recv()
        {
            self.rows.extend(rows);
            self.phase = Phase::Confirm;
            self.scroll.set(0);
            return Ok(true);
        }
        Ok(false)
    }

    pub(crate) fn key(&mut self, key: KeyCode) -> Result<(), Error> {
        use KeyCode::*;
        match (&self.phase, key) {
            (Phase::Confirm, Enter) if self.confirm_visible.get() => {
                let confirm = self
                    .worker
                    .as_mut()
                    .and_then(|w| w.confirm.take())
                    .ok_or(Error::Worker)?;
                // One slot, one producer, one send. This cannot wait for I/O.
                confirm.try_send(()).map_err(|_| Error::Worker)?;
                self.phase = Phase::Writing;
                self.scroll.set(0);
            }
            (Phase::Planning | Phase::Confirm, Esc) => {
                if let Some(worker) = &mut self.worker {
                    worker.confirm = None;
                }
                self.phase = Phase::Closed;
            }
            (Phase::Saved(_) | Phase::Failed(_), Enter | Esc) => self.phase = Phase::Closed,
            (_, Up | PageUp) => {
                self.scroll.set(
                    self.scroll
                        .get()
                        .saturating_sub(if key == Up { 1 } else { 5 }),
                )
            }
            (_, Down | PageDown) => self.scroll.set(
                self.scroll
                    .get()
                    .saturating_add(if key == Down { 1 } else { 5 }),
            ),
            (_, Home) => self.scroll.set(0),
            (_, End) => self.scroll.set(usize::MAX),
            // A confirmed atomic write must run to its actual outcome.
            _ => {}
        }
        Ok(())
    }

    pub(crate) fn close(&mut self) -> Result<(), Error> {
        let writing = matches!(self.phase, Phase::Writing);
        self.phase = Phase::Closed;
        if let Some(worker) = self.worker.take() {
            let result = worker.finish()?;
            if writing {
                result.map_err(Error::Export)?;
            }
        }
        Ok(())
    }

    pub(crate) fn render(&self, frame: &mut Frame<'_>, area: Rect) {
        self.confirm_visible.set(false);
        let area = area.intersection(frame.area());
        if !self.active() || area.is_empty() {
            return;
        }
        if area.width < 32 || area.height < 8 {
            frame.render_widget(Clear, area);
            frame.render_widget(
                Paragraph::new("Resize to review export").wrap(Wrap { trim: true }),
                area,
            );
            return;
        }
        let (title, keys) = match self.phase {
            Phase::Closed => return,
            Phase::Planning => ("Preparing export…", "Esc cancel"),
            Phase::Confirm => ("Confirm export", "Enter save · Esc cancel"),
            Phase::Writing => ("Writing export…", "Waiting for publication"),
            Phase::Saved(_) => ("Export complete", "Enter / Esc close"),
            Phase::Failed(_) => ("Export failed", "Enter / Esc close"),
        };
        let mut rows = Vec::new();
        match &self.phase {
            Phase::Saved(bytes) => rows.push(Line::styled(format!("Saved {bytes} bytes"), ACCENT)),
            Phase::Failed(reason) => rows.push(Line::styled(reason.clone(), WARNING)),
            _ => {}
        }
        rows.extend(self.rows.iter().cloned());
        if !matches!(self.phase, Phase::Failed(_)) {
            rows.push(Line::raw(format!("Destination  {}", self.destination)));
        }
        if matches!(self.phase, Phase::Confirm) {
            rows.push(Line::styled(
                "New file only · existing files are never replaced",
                DIM,
            ));
        }
        // Use extra terminal space for long paths before asking for a resize.
        let longest = rows.iter().map(Line::width).max().unwrap_or_default();
        let width = longest.saturating_add(2).max(84).min(area.width.into()) as u16;
        let rows = wrap_lines(rows, usize::from(width - 2));
        let height = rows.len().saturating_add(3).max(17).min(area.height.into()) as u16;
        let area = Rect::new(
            area.x + (area.width - width) / 2,
            area.y + (area.height - height) / 2,
            width,
            height,
        );
        frame.render_widget(Clear, area);
        let inner = panel(frame, area, title, true);
        let visible = usize::from(inner.height - 1);
        let max_scroll = rows.len().saturating_sub(visible);
        let clipped = max_scroll > 0
            || rows
                .iter()
                .any(|row| row.width() > usize::from(inner.width));
        let confirming = matches!(self.phase, Phase::Confirm);
        self.confirm_visible.set(confirming && !clipped);
        let offset = self.scroll.get().min(max_scroll);
        self.scroll.set(offset);
        let body = Rect::new(inner.x, inner.y, inner.width, inner.height - 1);
        frame.render_widget(Paragraph::new(rows).scroll((offset as u16, 0)), body);
        let hint = if confirming && clipped {
            Line::styled("Resize to save · Esc cancel", WARNING)
        } else if max_scroll > 0 {
            Line::styled(format!("{keys} · ↑↓"), ACCENT)
        } else {
            Line::styled(keys, ACCENT)
        };
        frame.render_widget(hint, Rect::new(inner.x, body.bottom(), inner.width, 1));
    }
}

impl Drop for Export {
    fn drop(&mut self) {
        if let Err(error) = self.close() {
            tracing::error!(%error, "could not close export worker");
        }
    }
}

impl Job {
    fn run(
        self,
        session: &AnalysisSession,
        path: &Path,
        mut protected: Vec<PathBuf>,
        approve: impl FnOnce(Preview) -> AnalyzerResult<()>,
    ) -> AnalyzerResult<usize> {
        if protected.iter().any(|p| p == path) {
            return Err(AnalyzerError::ProtectedRecording);
        }
        // Fail early even for dangling symlinks. Atomic publication also
        // checks at commit, including a competing create after this preview.
        match std::fs::symlink_metadata(path) {
            Ok(_) => return Err(io::Error::from(io::ErrorKind::AlreadyExists).into()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
        match self {
            Self::Clip { marked, range } => {
                let clip = session.prepare_clip(range.into())?;
                approve(clip_rows(clip.plan(), marked))?;
                clip.write(path, &protected, ExistingFile::Reject)
            }
            Self::Report { json, label } => {
                let format = if json { "JSON" } else { "Markdown" };
                approve(vec![
                    Line::styled(format!("Stream Doctor · {format}"), ACCENT),
                    Line::raw("Entire indexed snapshot · ignores range and filters"),
                    Line::raw(format!(
                        "{} tracks · {} diagnostic events",
                        session.tracks.len(),
                        session.diagnostics.len()
                    )),
                    Line::raw(format!(
                        "{} errors · {} warnings",
                        session.summary.error_count, session.summary.warning_count
                    )),
                ])?;
                let doctor = DoctorReport::new(session).with_session_label(&label);
                let report = if json {
                    doctor.json()?
                } else {
                    doctor.markdown()
                };
                protected.extend(session.source.input_files().cloned());
                write_export(path, report.as_bytes(), &protected, ExistingFile::Reject)?;
                Ok(report.len())
            }
        }
    }
}

fn clip_rows(plan: &ExportPlan, (start, end): (usize, usize)) -> Preview {
    let actual = plan.output.start_frame;
    let mut rows = vec![
        Line::raw(format!("Marked  #{start}–#{end} inclusive")),
        Line::styled(
            format!("Output  #{actual}–#{} inclusive", plan.output.end_frame),
            ACCENT,
        ),
    ];
    if actual < start {
        rows.push(Line::styled(
            format!(
                "Keyframe alignment starts {} records earlier",
                start - actual
            ),
            WARNING,
        ));
    }
    if let Some(first) = plan.first_picture {
        rows.push(Line::raw(format!("First video picture  #{}", first.0)));
    }
    if let Some(tracks) = plan.selected_tracks() {
        let id = |track: Option<analyzer_core::TrackId>| {
            track.map_or_else(|| "none".into(), |id| format!("#{}", id.0))
        };
        rows.push(Line::raw(format!(
            "Remux · video {} · audio {}",
            id(tracks.video),
            id(tracks.audio)
        )));
        rows.push(Line::raw(format!(
            "{} source sample bytes before remuxing",
            plan.total_bytes
        )));
    } else {
        rows.push(Line::raw(format!("File size  {} bytes", plan.total_bytes)));
    }
    rows.push(Line::raw(format!(
        "{} configurations · {} prefix units",
        plan.config_count, plan.prefix_units
    )));
    if plan.damaged_records > 0 {
        let first = plan
            .first_damaged
            .map(|id| format!(" · first #{}", id.0))
            .unwrap_or_default();
        rows.push(Line::styled(
            format!("{} damaged records{first}", plan.damaged_records),
            WARNING,
        ));
    }
    rows
}

// Validate the whole input before taking a basename. The last component of
// an otherwise hidden URL may itself be a signed resource.
fn local_name(text: &str) -> Option<&str> {
    display_local_path(Path::new(text))
        .ok()?
        .rsplit(['/', '\\'])
        .next()
        .filter(|s| !s.trim().is_empty())
}

/// Both interactive saves and copyable requests must show a local path
/// verbatim. Unsafe or ambiguous text cannot be displayed reliably.
pub fn display_local_path(path: &Path) -> Result<&str, &'static str> {
    let text = path.to_str().ok_or("Choose a UTF-8 local path")?;
    if path.file_name().is_none()
        || text.trim().is_empty()
        || text.ends_with('/')
        || (cfg!(windows) && text.ends_with('\\'))
        || !safe_path_input(text)
    {
        return Err("Choose a local filename without credentials or control characters");
    }
    Ok(text)
}

/// The editor may contain only a partial directory, but must never echo a
/// pasted network location or credentials while waiting for submission.
pub(crate) fn safe_path_input(text: &str) -> bool {
    let trimmed = text.trim_start();
    let first = trimmed.split(['/', '\\']).next().unwrap_or_default();
    let drive = cfg!(windows) && matches!(first.as_bytes(), [b'A'..=b'Z' | b'a'..=b'z', b':']);
    let lower = trimmed.to_ascii_lowercase();
    !matches!(trimmed.as_bytes(), [b'/' | b'\\', b'/' | b'\\', ..])
        && !text.contains("://")
        && !text.contains('?')
        && clean(text) == text
        && (drive || !first.contains(':'))
        && !(text.contains(':') && text.contains('@'))
        && ![
            "token=",
            "password=",
            "api_key=",
            "api-key=",
            "apikey=",
            "secret=",
            "signature=",
            "sig=",
            "authorization:",
            "bearer ",
        ]
        .iter()
        .any(|key| lower.contains(key))
}

fn explain(error: &AnalyzerError) -> String {
    match error {
        AnalyzerError::Io(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            "Destination already exists. Choose a new file.".into()
        }
        AnalyzerError::ProtectedRecording => {
            "Destination is an open recording. Choose a new file.".into()
        }
        AnalyzerError::AmbiguousTracks { first, second } => format!(
            "Tracks #{first} and #{second} need an explicit selection. Use CLI extract with track IDs."
        ),
        AnalyzerError::InvalidTrackSelection => {
            "No selected media tracks within the marked range.".into()
        }
        AnalyzerError::InvalidRange(_) => {
            "Cannot export these bounds. Choose a complete media interval.".into()
        }
        AnalyzerError::UnsupportedFormat(_) => "No clip exporter for this recording.".into(),
        AnalyzerError::Io(_) | AnalyzerError::ExportIo(_) | AnalyzerError::DoctorJson(_) => {
            clean(&error.public_message())
        }
        _ => "Could not prepare or save this export.".into(),
    }
}
