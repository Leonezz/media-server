//! One opt-in desktop capture. The app owns its lifetime. Only the writer
//! thread drains GPUI, builds the Firefox profile and touches the filesystem.
mod events;
mod profile;
#[cfg(test)]
mod tests;
mod trace;

use std::borrow::Cow;
use std::{
    io::{self, Write},
    path::PathBuf,
    sync::{
        Arc,
        atomic::Ordering,
        mpsc::{self, Receiver, RecvTimeoutError, SyncSender},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use gpui::{App, Global, profiler::journal::ForegroundJournalCollector};
use rust_i18n::t;
use tracing::{Metadata, Subscriber, subscriber::Interest};
use tracing_subscriber::{Layer, filter::dynamic_filter_fn, registry::LookupSpan};

use yams_diagnostics::{Reason, ResultExt, log_failure, with_context};

use events::{Fields, Mark, Track};
use profile::Capture;
use trace::{Sink, TraceLayer};

const BATCH: usize = 4096;
const MAX_MARKS: usize = 65_536;
const DRAIN_EVERY: Duration = Duration::from_millis(50);
pub(crate) const SECONDS: u64 = 30;

// Never format an AppCommand. It can contain paths, live credentials or user input.
pub(crate) fn command(
    cmd: &analyzer_app::AppCommand,
    session: analyzer_app::SessionId,
) -> tracing::span::EnteredSpan {
    use analyzer_app::AppCommand::*;
    macro_rules! operation {
        ($name:literal) => { tracing::trace_span!(target: "analyzer::perf", $name, session = session.0) };
    }
    match cmd {
        OpenPaths(_) | RetryOpenFiles | OpenExample => operation!("Open source"),
        SetAnalysisView(_) | OpenInView { .. } => operation!("Switch view"),
        SelectAnchor(_) | StepFrame(_) | StepKeyframe { .. } => operation!("Select record"),
        SelectSyntaxNode(_)
        | TogglePathCollapsed { .. }
        | SetSyntaxScope(_)
        | ExpandSyntaxNode(_)
        | FoldSyntaxRoots => operation!("Navigate syntax"),
        SelectDisplayByte(_) | SelectByteOffset(_) | SelectBit(_) => operation!("Select bytes"),
        SetFilterInput(_) | ApplyFilterPreset(_) | ClearFilter => operation!("Update filter"),
        _ => operation!("Workspace command"),
    }
    .entered()
}

pub(crate) fn publish(
    key: analyzer_runtime::decode::DecodeKey,
    reference: bool,
) -> tracing::span::EnteredSpan {
    tracing::trace_span!(target: "analyzer::perf", "Publish decode",
        session = key.session_id.0, frame = key.frame_id.0, generation = key.decode_gen.0,
        reference, accepted = false)
    .entered()
}

type ProfileResult<T> = Result<T, ProfileError>;

#[with_context]
#[derive(Debug, thiserror::Error)]
pub(crate) enum ProfileError {
    #[context(from = std::num::ParseIntError)]
    #[error("YAMS_ANALYZER_PROFILE_SECONDS must be an integer between 1 and 120")]
    InvalidSeconds,
    #[error("Profile duration must be between 1 and 120 seconds")]
    DurationRange,
    #[context]
    #[error("Could not start the profiling worker")]
    Spawn,
    #[error("The profiling worker stopped unexpectedly")]
    Panicked,
    #[context]
    #[error("Could not create the profile directory")]
    Directory,
    #[context]
    #[error("Could not create a temporary profile file")]
    Create,
    #[context]
    #[error("Could not write the profile JSON")]
    Encode,
    #[context]
    #[error("Could not flush the profile file")]
    Flush,
    #[context]
    #[error("Could not publish the profile file")]
    Publish,
}

impl ProfileError {
    pub(crate) fn user_message(&self) -> Cow<'static, str> {
        match self {
            Self::InvalidSeconds(_) => t!("profile_duration_parse"),
            Self::DurationRange => t!("profile_duration_range"),
            Self::Spawn(_) => t!("profile_spawn"),
            Self::Panicked => t!("profile_panic"),
            Self::Directory(_) => t!("profile_directory"),
            Self::Create(_) => t!("profile_create"),
            Self::Encode(_) => t!("profile_encode"),
            Self::Flush(_) => t!("profile_flush"),
            Self::Publish(_) => t!("profile_publish"),
        }
    }

    fn report(&self) {
        let stage = match self {
            Self::InvalidSeconds(_) | Self::DurationRange => "profile.duration",
            Self::Spawn(_) => "profile.spawn",
            Self::Panicked => "profile.worker_panicked",
            Self::Directory(_) => "profile.directory",
            Self::Create(_) => "profile.create",
            Self::Encode(_) => "profile.encode",
            Self::Flush(_) => "profile.flush",
            Self::Publish(_) => "profile.publish",
        };
        log_failure!(
            ERROR,
            "analyzer.profile",
            self,
            Reason::new(stage),
            "Analyzer performance recording failed",
            stage = stage
        );
    }
}

fn profile_seconds(value: &str) -> ProfileResult<u64> {
    let seconds = value.parse()?;
    if !(1..=120).contains(&seconds) {
        return Err(ProfileError::DurationRange);
    }
    Ok(seconds)
}

#[derive(Default)]
pub(crate) struct Recorder {
    layer: TraceLayer,
    recording: Option<Recording>,
    pub last: Option<ProfileResult<Report>>,
}

pub(crate) struct Report {
    pub path: PathBuf,
    pub count: usize,
    pub lost: u64,
}

impl Global for Recorder {}

impl Recorder {
    pub fn layer<S: Subscriber + for<'a> LookupSpan<'a>>(&self) -> impl Layer<S> + use<S> {
        fn ours(m: &Metadata<'_>) -> bool {
            m.is_span() && matches!(m.target(), "analyzer::perf" | "analyzer::wait")
        }
        // Only our private spans need to recheck the recording switch. Keep
        // all other callsites entirely under the normal logger's control.
        let filter = dynamic_filter_fn(|m, _| ours(m)).with_callsite_filter(|m| {
            if ours(m) {
                Interest::sometimes()
            } else {
                Interest::never()
            }
        });
        self.layer.clone().with_filter(filter)
    }

    pub fn install(mut self, cx: &mut App) {
        if let Some(value) = std::env::var_os("YAMS_ANALYZER_PROFILE_SECONDS") {
            match profile_seconds(&value.to_string_lossy()) {
                Ok(seconds) => self.start(cx.foreground_journal().collector(), seconds),
                Err(error) => self.failed(error),
            }
        }
        cx.set_global(self);
        cx.on_window_closed(|cx, _| {
            if cx.windows().is_empty() {
                cx.global_mut::<Self>().stop();
            }
        })
        .detach();
        cx.on_app_quit(|cx| {
            let recorder = cx.global_mut::<Self>();
            recorder.stop();
            let pending = recorder.recording.take();
            let executor = cx.background_executor().clone();
            async move {
                if let Some(recording) = pending {
                    executor
                        .spawn(async move {
                            // No UI remains. finish reports a failed join or save once.
                            drop(recording.finish());
                        })
                        .await;
                }
            }
        })
        .detach();
    }

    pub fn toggle(cx: &mut App) {
        let journal = cx.foreground_journal();
        let recorder = cx.global_mut::<Self>();
        if recorder.recording.is_some() {
            recorder.stop();
            recorder.poll();
        } else {
            recorder.start(journal.collector(), SECONDS);
        }
    }

    fn start(&mut self, journal: ForegroundJournalCollector, seconds: u64) {
        let dir = std::env::var_os("YAMS_ANALYZER_PROFILE_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        match Recording::start(
            self.layer.clone(),
            journal,
            Duration::from_secs(seconds),
            dir,
        ) {
            Ok(recording) => self.recording = Some(recording),
            Err(error) => self.failed(error),
        }
    }

    fn failed(&mut self, error: ProfileError) {
        error.report();
        self.last = Some(Err(error));
    }

    fn stop(&mut self) {
        if let Some(rec) = &mut self.recording
            && let Some(stop) = rec.stop.take()
        {
            let _ = stop.try_send(Instant::now());
        }
    }

    // Called from the existing one-second status sampler. Never wait on the UI.
    pub fn poll(&mut self) {
        if self
            .recording
            .as_ref()
            .is_some_and(|r| r.worker.is_finished())
            && let Some(recording) = self.recording.take()
        {
            self.last = Some(recording.finish());
        }
    }

    pub fn remaining(&self) -> Option<u64> {
        let recording = self.recording.as_ref()?;
        if recording.stop.is_none() || self.layer.0.load().is_none() {
            return Some(0);
        }
        Some(
            recording
                .deadline
                .saturating_duration_since(Instant::now())
                .as_secs_f64()
                .ceil() as u64,
        )
    }
}

// Recorder allows a single in-flight worker. Unregister its sink on a failed
// spawn or unwind too, so subsequent spans do no work between recordings.
struct ActiveCapture {
    layer: TraceLayer,
}

impl Drop for ActiveCapture {
    fn drop(&mut self) {
        self.layer.0.store(None);
    }
}

struct Recording {
    stop: Option<SyncSender<Instant>>,
    worker: JoinHandle<ProfileResult<Report>>,
    deadline: Instant,
}

impl Recording {
    fn start(
        layer: TraceLayer,
        journal: ForegroundJournalCollector,
        duration: Duration,
        dir: PathBuf,
    ) -> ProfileResult<Self> {
        let capture = Capture::new();
        let deadline = capture.origin + duration;
        let (stop, stopped) = mpsc::sync_channel(1);
        let (tx, spans) = mpsc::sync_channel(BATCH);
        let sink = Arc::new(Sink {
            tx,
            lost: Default::default(),
        });
        layer.0.store(Some(sink.clone()));
        let active = ActiveCapture { layer };
        let worker = thread::Builder::new()
            .name("analyzer-profile".into())
            .spawn(move || {
                let mut collect = Collector {
                    capture,
                    journal,
                    spans,
                    lost: 0,
                };
                let end = collect.run(deadline, stopped);
                drop(active);
                collect.drain();
                collect.save(end, sink.lost.load(Ordering::Relaxed), dir)
            })
            .diagnose(ProfileError::Spawn)?;
        Ok(Self {
            stop: Some(stop),
            worker,
            deadline,
        })
    }

    fn finish(self) -> ProfileResult<Report> {
        self.worker
            .join()
            .unwrap_or(Err(ProfileError::Panicked))
            .inspect_err(ProfileError::report)
    }
}

struct Collector {
    capture: Capture,
    journal: ForegroundJournalCollector,
    spans: Receiver<Mark>,
    lost: u64,
}

impl Collector {
    fn run(&mut self, deadline: Instant, stop: Receiver<Instant>) -> Instant {
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            match stop.recv_timeout(DRAIN_EVERY.min(remaining)) {
                Ok(at) => return at.min(deadline),
                Err(RecvTimeoutError::Disconnected) => return Instant::now().min(deadline),
                Err(RecvTimeoutError::Timeout) => {}
            }
            if Instant::now() >= deadline {
                return deadline;
            }
            self.drain();
        }
    }

    fn drain(&mut self) {
        let batch = self.journal.collect_unseen();
        self.lost += batch.lost;
        let events = batch.entries.into_iter().filter_map(Mark::from_gpui);
        for mark in events.chain(self.spans.try_iter().take(BATCH)) {
            if mark.start < self.capture.origin {
                continue;
            }
            if self.capture.marks.len() < MAX_MARKS {
                self.capture.marks.push(mark);
            } else {
                self.lost += 1;
            }
        }
    }

    fn save(mut self, end: Instant, lost_spans: u64, dir: PathBuf) -> ProfileResult<Report> {
        self.capture
            .marks
            .retain(|m| m.end.unwrap_or(m.start) <= end);
        let lost = self.lost + lost_spans;
        if lost > 0 {
            self.capture
                .marks
                .push(Mark::new(Track::Gpui, "Incomplete capture", end).field("lost", lost));
        }
        let count = self.capture.marks.len();
        let path = profile::save(&self.capture.encode(end), &dir)?;
        // The UI retains the full path. The terminal only needs the generated
        // filename, and a closed stderr must not turn a saved file into a failure.
        if let Some(name) = path.file_name() {
            let _ = writeln!(
                io::stderr().lock(),
                "Firefox Profiler: {} ({count} markers, {lost} lost)",
                name.to_string_lossy()
            );
        }
        Ok(Report { path, count, lost })
    }
}
