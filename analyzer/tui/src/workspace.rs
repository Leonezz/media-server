use std::path::PathBuf;

use analyzer_app::{
    AnalysisView, AppCommand, AppEffect, AppEvent, AudioPlot, AudioScope, WorkspaceEngine,
};
use analyzer_core::{EntityAnchor, FrameId};
use analyzer_inputs::{Inputs, demo};
use crossterm::event::KeyCode;

use crate::{
    Error, RecipeBuilder, Replay, Source,
    audio::Audio,
    browse::Browser,
    compare::Compare,
    export::{Export, Kind},
    input::{Editor, Mode, ProbePoint, locate},
    live::Live,
    media::Media,
    open::Opening,
    recipe::{self, Launch, Preview},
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
    pub comparison: Option<Compare>,
    pub export: Export,
    pub preview: Option<Preview>,
    pub make_recipe: Option<RecipeBuilder>,
    pub print_on_exit: Option<String>,
    launch: Launch,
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
    pub live: Option<Live>,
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
        let launch = Launch::new(&source);
        let mut paths = vec![];
        let mut capture = None;
        let sessions = match source {
            Source::Live { url, options } => {
                if record.is_some() {
                    return Err(Error::Invalid("--record requires a recording"));
                }
                capture = Some((url, options));
                Vec::new()
            }
            Source::Demo => {
                let session = Inputs::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None)?;
                vec![("demo.flv".to_owned(), None, session)]
            }
            Source::File {
                path,
                init,
                options,
            } => {
                if init.is_some() && options.vvc_operating_point().is_some() {
                    return Err(Error::Invalid(
                        "--vvc-operating-point cannot be used with --init",
                    ));
                }
                if init.is_some() && options.av2_operating_point().is_some() {
                    return Err(Error::Invalid(
                        "--av2-operating-point cannot be used with --init",
                    ));
                }
                if init.is_some() && options.av2_complete_stream() {
                    return Err(Error::Invalid(
                        "--av2-complete-stream cannot be used with --init",
                    ));
                }
                paths.extend(init);
                paths.push(path);
                Vec::new()
            }
        };
        let (engine, effects) = WorkspaceEngine::new(sessions);
        let mut app = Self {
            engine: engine.with_playback(playback),
            browser: Browser::default(),
            comparison: None,
            export: Export::default(),
            preview: None,
            make_recipe: None,
            print_on_exit: None,
            launch,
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
            live: None,
            initial: Some((record, view)),
            monochrome: std::env::var_os("NO_COLOR").is_some_and(|s| !s.is_empty()),
        };
        app.effects(effects)?;
        if let Some((url, options)) = capture {
            app.initial = None;
            app.live = Some(Live::open(&mut app.engine, url, options, view)?);
        } else if paths.is_empty() {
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
        self.launch.session = Some(self.engine.active_tab);
        if let Some(view) = view
            && !self.engine.active_tab().view_available(view)
        {
            return Err(Error::Invalid("no selectable media track for this --view"));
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
        self.opening.is_some()
            || self.export.busy()
            || self.units.busy()
            || self.media.busy()
            || self.video.busy()
            || self.live.as_ref().is_some_and(|l| !l.done())
    }

    pub fn close(&mut self) -> Result<(), Error> {
        let mut first = Ok(());
        for result in [
            self.export.close(),
            self.close_live(),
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

    fn close_live(&mut self) -> Result<(), Error> {
        if let Some(mut live) = self.live.take() {
            live.close()?;
        }
        Ok(())
    }

    fn close_file(&mut self) -> Result<(), Error> {
        if let Some(mut job) = self.opening.take() {
            job.close()?;
        }
        Ok(())
    }

    pub fn poll(&mut self) -> Result<bool, Error> {
        let files = self.poll_file()?;
        let export = self.export.poll()?;
        let live = self.poll_live()?;
        let initialized = self.apply_live_view()?;
        if (files || live)
            && self.engine.tabs.len() >= 2
            && (self.engine.secondary_tab.is_none() || !self.engine.sync_link.locked)
            && let Some(compare) = &mut self.comparison
        {
            for command in compare.open(&self.engine) {
                self.dispatch(command)?;
            }
        }
        let syntax = self.units.poll(&mut self.engine)?;
        let media = self.media.poll(&mut self.engine)?;
        let replay = self.video.poll(
            self.engine
                .try_active_tab()
                .filter(|t| t.analysis_view == AnalysisView::Video),
        )?;
        Ok(files || live || initialized || syntax || media || replay || export)
    }

    fn poll_live(&mut self) -> Result<bool, Error> {
        let Some(live) = self.live.as_mut().filter(|l| !l.done()) else {
            return Ok(false);
        };
        let id = live.session_id();
        let status = live.status().to_owned();
        // A hidden or frozen tab must still consume its final publication.
        let event = match live.poll(self.engine.tab_by_id(id)) {
            Ok(Some(event)) => event,
            Ok(None) => return Ok(status != live.status()),
            Err(Error::Capture(error)) if self.engine.tabs.len() > 1 => {
                self.dispatch(AppCommand::CloseTab(id))?;
                self.notice = Some(error.public_message());
                return Ok(true);
            }
            Err(error) => return Err(error),
        };
        let effects = self.engine.apply_event(event);
        self.effects(effects)?;
        Ok(true)
    }

    // The first timed sample can arrive at EOF while another tab has focus.
    fn apply_live_view(&mut self) -> Result<bool, Error> {
        if let Some(live) = self.live.as_mut()
            && let Some(view) = live.initial_view
            && self
                .engine
                .try_active_tab()
                .is_some_and(|tab| tab.id == live.session_id())
        {
            // Live sources generally publish a header before the first sample.
            if self.engine.active_tab().view_available(view) {
                live.initial_view = None;
                self.focus = Focus::Main;
                self.dispatch(AppCommand::SetAnalysisView(view))?;
                return Ok(true);
            } else if live.done() {
                live.initial_view = None;
                self.notice = Some("Capture ended without a timed track for that view".into());
                return Ok(true);
            }
        }
        Ok(false)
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
                    // Launch flags belong to this file, never a later tab.
                    let options = std::mem::take(&mut self.launch.options);
                    self.opening =
                        Some(Opening::start(task_id, paths, options).map_err(Error::StartWorker)?);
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
                AppEffect::StopLiveCapture { session_id } => {
                    if let Some(live) = self.live.as_mut().filter(|l| l.session_id() == session_id)
                    {
                        live.stop();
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
        if self
            .live
            .as_ref()
            .is_some_and(|l| self.engine.tab_by_id(l.session_id()).is_none())
        {
            match self.close_live() {
                Err(Error::Capture(error @ analyzer_live::LiveCaptureError::Session(_))) => {
                    self.notice = Some(error.public_message());
                }
                result => result?,
            }
        }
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
            self.video
                .commit(&mut self.engine.active_tab_mut().video_focus);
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
            KeyCode::Enter if editor.stale(self.engine.active_tab) => {
                // Keep keystrokes in the editor until Enter or Esc. Closing it
                // during background work would turn typed text into shortcuts.
                self.editor = None;
                self.notice = Some("Source changed · input cancelled".into());
            }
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
                        let bit = matches!(
                            destination,
                            AppCommand::Locate(analyzer_app::Location::Bit { .. })
                        );
                        self.dispatch(destination)?;
                        let tab = self.engine.active_tab();
                        if tab.analysis_view == AnalysisView::Bitstream {
                            self.focus = Focus::Main;
                        }
                        if bit {
                            if let Some(pos) = tab.selection.selected_bit() {
                                self.syntax.remember_bit(tab, pos);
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
                    Mode::Save(kind) => {
                        let path = PathBuf::from(editor.value());
                        let mut protected = self.engine.protected_recordings();
                        if let Some(id) = self.launch.session
                            && self.engine.tab_by_id(id).is_some()
                        {
                            protected.extend(self.launch.init.iter().cloned());
                        }
                        let partial = self
                            .live
                            .as_ref()
                            .is_some_and(|l| l.session_id() == self.engine.active_tab && l.partial);
                        match self.export.prepare(
                            kind,
                            path,
                            self.engine.active_tab(),
                            protected,
                            partial,
                        ) {
                            Ok(()) => self.editor = None,
                            Err(reason) => self.notice = Some(reason),
                        }
                        return Ok(true);
                    }
                    Mode::Open => {
                        if value.is_empty() || !editor.accepts_path() {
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
        self.editor = Some(Editor::new(mode, text, self.engine.active_tab));
    }

    fn show_recipe(&mut self) -> Result<(), &'static str> {
        let tab = self.engine.active_tab();
        let first = self.launch.session == Some(tab.id);
        let recipe = self.make_recipe.ok_or("No CLI binding in this host")?(Replay {
            tab,
            init: self.launch.init.as_deref().filter(|_| first),
            demo: first && self.launch.demo,
            deep: self.deep,
            bit: tab.selection.selected_bit(),
            pixel: if Video::can_replay(self.media.picture(tab)) {
                self.video.point()
            } else {
                None
            },
            component: self.video.component(),
            audio: self.audio.cursor(tab, self.media.audio(tab)),
        })?;
        self.preview = Some(Preview::new(recipe)?);
        Ok(())
    }

    pub fn key(&mut self, key: KeyCode) -> Result<bool, Error> {
        use AppCommand as Cmd;
        use KeyCode::*;
        self.notice = None;
        if self.editor.is_some() {
            return self.edit(key);
        }
        if self.export.active() {
            self.export.key(key)?;
            return Ok(true);
        }
        if let Some(preview) = &mut self.preview {
            match preview.key(key) {
                recipe::Action::Close => self.preview = None,
                recipe::Action::Print(text) => {
                    self.print_on_exit = Some(text);
                    return Ok(false);
                }
                recipe::Action::Stay => {}
            }
            return Ok(true);
        }
        if let Some(compare) = &mut self.comparison {
            if matches!(key, Esc | Char('q' | 'C' | 'o')) {
                self.comparison = None;
                self.dispatch(Cmd::SetSecondaryTab(None))?;
                if key == Char('o') {
                    return self.key(key);
                }
            } else {
                for command in compare.key(key, &self.engine) {
                    self.dispatch(command)?;
                }
            }
            return Ok(true);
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
        if self.engine.try_active_tab().is_none()
            && matches!(key, Char('S') | Esc)
            && let Some(live) = &mut self.live
        {
            live.stop();
            return Ok(true);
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
            Char('I' | 'O' | 'e' | 'y' | 'C') if self.browser.has_preview() => {
                self.notice =
                    Some("Commit the preview with Enter or cancel it with Esc first".into());
                None
            }
            Char('y') => {
                if let Err(reason) = self.show_recipe() {
                    self.notice = Some(reason.into());
                }
                None
            }
            Char('C') => {
                let mut compare = Compare::default();
                for command in compare.open(&self.engine) {
                    self.dispatch(command)?;
                }
                self.comparison = Some(compare);
                None
            }
            Char('I' | 'O') => {
                let Some(index) = tab
                    .inspected_frame()
                    .and_then(|id| tab.session.frame(id))
                    .map(|f| f.index)
                else {
                    self.notice = Some("Select a record before setting a range".into());
                    return Ok(true);
                };
                let start = if key == Char('I') {
                    index
                } else if let Some((start, _)) = tab.frame_range() {
                    start
                } else {
                    self.notice = Some("Press I at the first record before setting O".into());
                    return Ok(true);
                };
                Some(Cmd::SetFrameRange((start, index)))
            }
            Char('R') => Some(Cmd::ClearRange),
            Char('e') if tab.frame_range().is_none() => {
                self.notice = Some("Use I and O to mark the inclusive clip range first".into());
                None
            }
            Char('e') if tab.effective_export_range().is_none() => {
                self.notice = Some("No clip exporter for this recording".into());
                None
            }
            Char('e' | 'D') => {
                self.prompt(Mode::Save(if key == Char('e') {
                    Kind::Clip
                } else {
                    Kind::Report
                }));
                None
            }
            Char('P') if tab.live.is_live => {
                if let Some(live) = self.live.as_mut().filter(|l| l.session_id() == tab.id) {
                    live.pause(!tab.live.paused);
                }
                Some(Cmd::ToggleLivePause)
            }
            Char('L') if tab.live.is_live => Some(Cmd::SetLiveFollow(!tab.live.following)),
            Char('S') if tab.live.is_live => Some(Cmd::StopLiveCapture),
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
                if let Some(live) = self.live.as_mut().filter(|l| l.session_id() == tab.id) {
                    live.initial_view = None;
                }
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
                if key == Char('r') && !Video::can_replay(self.media.picture(tab)) {
                    self.notice = Some("Replay requires a fully decoded picture".into());
                    return Ok(true);
                }
                let command = self.video.key(
                    key,
                    tab,
                    self.media.picture(tab),
                    self.focus == Focus::Detail,
                );
                self.video
                    .commit(&mut self.engine.active_tab_mut().video_focus);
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
                let command = self.browser.key(key, tab, self.focus == Focus::Main);
                // Anchor-changing tail updates must not discard a preselection.
                if command.is_none()
                    && tab.live.is_live
                    && tab.live.following
                    && self.browser.has_preview()
                {
                    Some(Cmd::SetLiveFollow(false))
                } else {
                    command
                }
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
