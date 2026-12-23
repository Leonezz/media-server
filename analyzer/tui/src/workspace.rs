use std::path::PathBuf;

use analyzer_app::{
    AnalysisView, AppCommand, AppEffect, AppEvent, AudioPlot, AudioScope, WorkspaceEngine,
};
use analyzer_core::{EntityAnchor, FrameId};
use analyzer_inputs::{Inputs, demo};
use crossterm::event::KeyCode;

use crate::{
    Error, Source,
    audio::Audio,
    browse::Browser,
    input::{Editor, Mode, ProbePoint, locate},
    media::Media,
    open::Opening,
    syntax::{Syntax, UnitWorker},
    video::Video,
};

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Focus {
    #[default]
    List,
    Main,
    Detail,
}

impl Focus {
    fn step(self, back: bool) -> Self {
        match (self, back) {
            (Self::List, false) | (Self::Detail, true) => Self::Main,
            (Self::Main, false) | (Self::List, true) => Self::Detail,
            (Self::Detail, false) | (Self::Main, true) => Self::List,
        }
    }
}

pub(super) struct Workspace {
    pub engine: WorkspaceEngine,
    pub browser: Browser,
    pub syntax: Syntax,
    pub units: UnitWorker,
    pub media: Media,
    pub deep: bool,
    pub video: Video,
    pub audio: Audio,
    pub focus: Focus,
    pub full: bool,
    pub help: Option<usize>,
    pub editor: Option<Editor>,
    pub notice: Option<String>,
    pub overview_scroll: usize,
    pub opening: Option<Opening>,
    initial: Option<(Option<u32>, Option<AnalysisView>)>,
    pub monochrome: bool,
}

impl Workspace {
    pub fn new(
        source: Source,
        record: Option<u32>,
        view: Option<AnalysisView>,
        playback: analyzer_playback::Playback,
    ) -> Result<Self, Error> {
        let mut paths = vec![];
        let sessions = match source {
            Source::Demo => {
                let session = Inputs::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None)?;
                vec![("demo.flv".to_owned(), None, session)]
            }
            Source::File { path, init } => {
                paths.extend(init);
                paths.push(path);
                Vec::new()
            }
        };
        let (engine, effects) = WorkspaceEngine::new(sessions);
        let mut app = Self {
            engine: engine.with_playback(playback),
            browser: Browser::default(),
            syntax: Syntax::default(),
            units: UnitWorker::default(),
            media: Media::new(playback),
            deep: !playback.is_empty(),
            video: Video::default(),
            audio: Audio::default(),
            focus: Focus::List,
            full: false,
            help: None,
            editor: None,
            notice: None,
            overview_scroll: 0,
            opening: None,
            initial: Some((record, view)),
            monochrome: std::env::var_os("NO_COLOR").is_some_and(|s| !s.is_empty()),
        };
        app.effects(effects)?;
        if paths.is_empty() {
            app.set_initial()?;
        } else {
            app.dispatch(AppCommand::OpenPaths(paths))?;
        }
        Ok(app)
    }

    fn set_initial(&mut self) -> Result<(), Error> {
        let Some((record, view)) = self.initial.take() else {
            return Ok(());
        };
        if let Some(view) = view
            && !self.engine.active_tab().view_available(view)
        {
            return Err(Error::Invalid("no timed media track for this --view"));
        }
        if matches!(
            view,
            Some(AnalysisView::Bitstream | AnalysisView::Video | AnalysisView::Audio)
        ) {
            self.focus = Focus::Main;
        }
        if let Some(id) = record {
            let id = FrameId(id);
            if self.engine.active_tab().session.frame(id).is_none() {
                return Err(Error::Invalid("no such --record in this input"));
            }
            // Select the requested record first. The normal media view
            // switch then aligns to the other track on the source clock.
            self.dispatch(AppCommand::OpenInView {
                view: view
                    .filter(|v| v.track_kind().is_none())
                    .unwrap_or(AnalysisView::Timing),
                anchor: EntityAnchor::Frame(id),
            })?;
        }
        if let Some(view) = view
            && (record.is_none() || view.track_kind().is_some())
        {
            self.dispatch(AppCommand::SetAnalysisView(view))?;
        }
        Ok(())
    }

    pub fn busy(&self) -> bool {
        self.opening.is_some() || self.units.busy() || self.media.busy() || self.video.busy()
    }

    pub fn close(&mut self) -> Result<(), Error> {
        let mut first = Ok(());
        for result in [
            self.close_file(),
            self.units.close(&mut self.engine),
            self.media.close(),
            self.video.close(),
        ] {
            if let Err(error) = result {
                if first.is_ok() {
                    first = Err(error);
                } else {
                    tracing::error!("additional worker cleanup failure");
                }
            }
        }
        first
    }

    fn close_file(&mut self) -> Result<(), Error> {
        if let Some(mut job) = self.opening.take() {
            job.close()?;
        }
        Ok(())
    }

    pub fn poll(&mut self) -> Result<bool, Error> {
        let files = self.poll_file()?;
        let syntax = self.units.poll(&mut self.engine, &mut self.syntax)?;
        let media = self.media.poll(&mut self.engine)?;
        let replay = self.video.poll(
            self.engine
                .try_active_tab()
                .filter(|t| t.analysis_view == AnalysisView::Video),
        )?;
        Ok(files || syntax || media || replay)
    }

    fn poll_file(&mut self) -> Result<bool, Error> {
        let Some(job) = &mut self.opening else {
            return Ok(false);
        };
        let progress = job.progress();
        let event = match job.poll() {
            Ok(Some(event)) => event,
            Ok(None) => return Ok(progress != job.progress()),
            Err(Error::Analyze(error)) if self.initial.is_none() => {
                let task = job.task_id();
                self.dispatch(AppCommand::CancelOpen(task))?;
                self.notice = Some(error.public_message());
                return Ok(true);
            }
            Err(error) => return Err(error),
        };
        let complete = matches!(event, AppEvent::FilesOpened { .. });
        let effects = self.engine.apply_event(event);
        self.effects(effects)?;
        if complete {
            self.close_file()?;
            self.set_initial()?;
        }
        Ok(true)
    }

    fn effects(&mut self, effects: Vec<AppEffect>) -> Result<(), Error> {
        for effect in effects {
            match effect {
                AppEffect::OpenFiles { task_id, paths } => {
                    self.opening =
                        Some(Opening::start(task_id, paths).map_err(Error::StartWorker)?);
                }
                AppEffect::CancelOpen(id)
                    if self.opening.as_ref().is_some_and(|o| o.task_id() == id) =>
                {
                    self.close_file()?;
                }
                AppEffect::IndexTime { task_id, target } => {
                    if let Some(job) = self.opening.as_ref().filter(|o| o.task_id() == task_id) {
                        job.request_time(target);
                    }
                }
                // The browser projects scroll positions from the committed anchor.
                // Media::poll coalesces decode effects against the committed view.
                AppEffect::Scroll(_) | AppEffect::DecodeFrame { .. } => {}
                _ => return Err(Error::Invalid("unavailable terminal action")),
            }
        }
        Ok(())
    }

    fn dispatch(&mut self, command: AppCommand) -> Result<(), Error> {
        let before = self.engine.active_tab;
        let effects = self.engine.reduce(command);
        if self.engine.active_tab != before {
            self.overview_scroll = 0;
        }
        if self.engine.try_active_tab().is_some_and(|t| {
            t.analysis_view == AnalysisView::Audio && t.audio_focus.scope != AudioScope::Frame
        }) {
            let more = self
                .engine
                .reduce(AppCommand::SetAudioScope(AudioScope::Frame));
            self.effects(more)?;
        }
        self.effects(effects)
    }

    fn probe(&mut self, target: ProbePoint) -> Result<(), Error> {
        let tab = self.engine.active_tab();
        let selected = match target {
            ProbePoint::Pixel(x, y) if tab.analysis_view == AnalysisView::Video => self
                .video
                .locate(tab, self.media.picture(tab), x, y)
                .map(|()| None),
            ProbePoint::Sample(sample, channel) if tab.analysis_view == AnalysisView::Audio => self
                .audio
                .locate(tab, self.media.audio(tab), sample, channel)
                .map(Some),
            ProbePoint::Pixel(..) => Err("Switch to Video (4) before selecting a pixel"),
            ProbePoint::Sample(..) => Err("Switch to Audio (5) before selecting a sample"),
        };
        let command = match selected {
            Err(message) => {
                self.notice = Some(message.into());
                return Ok(());
            }
            Ok(cmd) => cmd,
        };
        self.browser.reset();
        self.editor = None;
        self.focus = Focus::Main;
        if let Some(command) = command {
            self.dispatch(AppCommand::SetAudioPlot(AudioPlot::Waveform))?;
            self.dispatch(command)?;
        } else {
            self.engine.active_tab_mut().video_focus.probe = self.video.point();
        }
        Ok(())
    }

    pub fn paste(&mut self, text: &str) -> bool {
        let Some(editor) = &mut self.editor else {
            return false;
        };
        self.notice =
            (!editor.insert(text)).then(|| "Paste rejected: use one line up to 4096 bytes".into());
        true
    }

    fn edit(&mut self, code: KeyCode) -> Result<bool, Error> {
        let editor = self.editor.as_mut().expect("input mode");
        match code {
            KeyCode::Esc => self.editor = None,
            KeyCode::Enter => {
                let value = editor.value().trim();
                let command = match editor.mode {
                    Mode::Actions => {
                        let Some(action) = editor.action() else {
                            return Ok(true);
                        };
                        self.editor = None;
                        return self.key(action);
                    }
                    Mode::Locate => {
                        match ProbePoint::parse(value) {
                            Ok(Some(point)) => {
                                self.probe(point)?;
                                return Ok(true);
                            }
                            Err(message) => {
                                self.notice = Some(message.into());
                                return Ok(true);
                            }
                            Ok(None) => {}
                        }
                        let destination = match locate(self.engine.active_tab(), value) {
                            Ok(target) => target,
                            Err(message) => {
                                self.notice = Some(message);
                                return Ok(true);
                            }
                        };
                        self.editor = None;
                        self.browser.reset();
                        self.dispatch(destination.command)?;
                        let tab = self.engine.active_tab();
                        if tab.analysis_view == AnalysisView::Bitstream {
                            self.focus = Focus::Main;
                        }
                        if let Some((offset, bit)) = destination.bit {
                            let local = tab
                                .navigation_bytes()
                                .to_local(offset)
                                .and_then(|b| u32::try_from(b).ok());
                            if let Some(byte) = local {
                                let pos = wire_codec::BitPos::new(byte, bit);
                                self.syntax.remember_bit(tab, pos);
                                self.dispatch(AppCommand::SelectBit(pos))?;
                                self.focus = Focus::Detail;
                            } else {
                                self.notice =
                                    Some("Byte selected, no tree-local bit mapping".into());
                            }
                        }
                        return Ok(true);
                    }
                    Mode::Filter => {
                        if value.is_empty() {
                            AppCommand::ClearFilter
                        } else {
                            AppCommand::SetFilterInput(value.to_owned())
                        }
                    }
                    Mode::Open => {
                        if value.is_empty() || value.contains("://") {
                            self.notice = Some("Enter a local recording path".into());
                            return Ok(true);
                        }
                        AppCommand::OpenPaths(vec![PathBuf::from(editor.value())])
                    }
                };
                self.editor = None;
                self.browser.reset();
                self.dispatch(command)?;
            }
            _ => {
                if !editor.edit(code) {
                    self.notice = Some("Input limit is 4096 bytes".into());
                }
            }
        }
        Ok(true)
    }

    fn prompt(&mut self, mode: Mode) {
        let text = if mode == Mode::Filter {
            self.engine.active_tab().filter.filter_input.clone()
        } else {
            String::new()
        };
        self.editor = Some(Editor::new(mode, text));
    }

    pub fn key(&mut self, key: KeyCode) -> Result<bool, Error> {
        use AppCommand as Cmd;
        use KeyCode::*;
        self.notice = None;
        if self.editor.is_some() {
            return self.edit(key);
        }
        if let Some(top) = &mut self.help {
            match key {
                Char('?' | 'q') | Esc | Enter => self.help = None,
                Up => *top = top.saturating_sub(1),
                Down => *top += 1,
                Home => *top = 0,
                PageUp => *top = top.saturating_sub(8),
                PageDown => *top += 8,
                _ => {}
            }
            return Ok(true);
        }
        if key == Char('q') {
            return Ok(false);
        }
        if key == Esc && self.opening.is_some() && !self.browser.has_preview() && !self.full {
            let task_id = self.opening.as_ref().expect("active job").task_id();
            self.dispatch(Cmd::CancelOpen(task_id))?;
            self.initial = None;
            return Ok(self.engine.try_active_tab().is_some());
        }
        let Some(tab) = self.engine.try_active_tab() else {
            return Ok(true);
        };
        let view = tab.analysis_view;
        let command = match key {
            Char('?') => {
                self.help = Some(0);
                None
            }
            Char('f') => {
                self.full = !self.full;
                None
            }
            Tab | BackTab => {
                self.browser.reset();
                self.focus = self.focus.step(key == BackTab);
                None
            }
            Esc => {
                if self.browser.has_preview() {
                    self.browser.reset();
                } else if self.full {
                    self.full = false;
                } else {
                    self.focus = Focus::List;
                }
                Some(Cmd::ClearStatus)
            }
            Char(c @ '1'..='5') => {
                let target = AnalysisView::ALL[(c as u8 - b'1') as usize];
                if !tab.view_available(target) {
                    self.notice = Some(format!(
                        "No timed {} track in this recording",
                        target.label_in("en")
                    ));
                    return Ok(true);
                }
                self.browser.reset();
                self.focus = Focus::Main;
                Some(Cmd::SetAnalysisView(target))
            }
            Char('i') => {
                self.focus = Focus::List;
                self.browser.show_issues();
                None
            }
            Char('g') => {
                self.prompt(Mode::Locate);
                None
            }
            Char(':') => {
                self.prompt(Mode::Filter);
                None
            }
            Char('/') => {
                self.prompt(Mode::Actions);
                None
            }
            Char('o') => {
                if self.opening.is_some() {
                    self.notice = Some("Finish indexing first or press Esc to cancel".into());
                } else {
                    self.prompt(Mode::Open);
                }
                None
            }
            Char('T') if self.engine.tabs.len() > 1 => {
                let current = self
                    .engine
                    .tabs
                    .iter()
                    .position(|t| t.id == tab.id)
                    .expect("active tab");
                Some(Cmd::SwitchTab(
                    self.engine.tabs[(current + 1) % self.engine.tabs.len()].id,
                ))
            }
            Char('x') if self.engine.tabs.len() > 1 => Some(Cmd::CloseTab(tab.id)),
            Char('h') => Some(Cmd::ToggleFilterMode),
            Char('n' | 'N') => Some(Cmd::StepFilterMatch {
                forward: key == Char('n'),
            }),
            Char('m') => Some(Cmd::TogglePositionMark),
            Char('M') => Some(Cmd::NextPositionMark),
            Backspace => Some(Cmd::NavigateBack),
            Char('F') => Some(Cmd::NavigateForward),
            Char('[' | ']') => Some(Cmd::StepFrame(if key == Char('[') { -1 } else { 1 })),
            Char('{' | '}') => Some(Cmd::StepProblem {
                forward: key == Char('}'),
            }),
            Char('(' | ')') => Some(Cmd::StepKeyframe {
                forward: key == Char(')'),
            }),
            _ if self.focus != Focus::List && view == AnalysisView::Bitstream => {
                self.syntax.key(key, tab, self.focus == Focus::Detail)
            }
            _ if self.focus != Focus::List && view == AnalysisView::Video => {
                let command = self.video.key(
                    key,
                    tab,
                    self.media.picture(tab),
                    self.focus == Focus::Detail,
                );
                self.engine.active_tab_mut().video_focus.probe = self.video.point();
                if key == Char('r') {
                    self.focus = Focus::Detail;
                }
                command
            }
            _ if self.focus != Focus::List && view == AnalysisView::Audio => {
                self.audio
                    .key(key, tab, self.media.audio(tab), self.focus == Focus::Detail)
            }
            _ if self.focus == Focus::Main && view == AnalysisView::Overview => {
                match key {
                    Up => self.overview_scroll = self.overview_scroll.saturating_sub(1),
                    Down => self.overview_scroll = self.overview_scroll.saturating_add(1),
                    PageUp => self.overview_scroll = self.overview_scroll.saturating_sub(8),
                    PageDown => self.overview_scroll = self.overview_scroll.saturating_add(8),
                    Home => self.overview_scroll = 0,
                    End => self.overview_scroll = usize::MAX,
                    Enter => return self.key(Char('2')),
                    _ => {}
                }
                None
            }
            _ if self.focus != Focus::Detail => {
                self.browser.key(key, tab, self.focus == Focus::Main)
            }
            _ => {
                self.browser.detail_key(key);
                None
            }
        };
        if let Some(command) = command {
            self.dispatch(command)?;
            if view != AnalysisView::Bitstream
                && self
                    .engine
                    .try_active_tab()
                    .is_some_and(|t| t.analysis_view == AnalysisView::Bitstream)
            {
                self.focus = Focus::Main;
            }
        }
        Ok(true)
    }
}
