//! One opt-in desktop capture. The app owns its lifetime. Only the writer
//! thread drains GPUI, builds the Firefox profile and touches the filesystem.
mod events;
mod profile;
#[cfg(test)]
mod tests;
mod trace;

use std::{
    io,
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
use tracing::{Metadata, Subscriber, subscriber::Interest};
use tracing_subscriber::{Layer, filter::dynamic_filter_fn, registry::LookupSpan};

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
        OpenPaths(_) | OpenExample => operation!("Open source"),
        SetAnalysisView(_) | OpenInView { .. } => operation!("Switch view"),
        SelectAnchor(_) | StepFrame(_) | StepKeyframe { .. } => operation!("Select record"),
        SelectSyntaxNode(_)
        | TogglePathCollapsed { .. }
        | SetSyntaxScope(_)
        | ExpandTransportPacket(_)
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

#[derive(Default)]
pub(crate) struct Recorder {
    layer: TraceLayer,
    recording: Option<Recording>,
    pub last: Option<Result<Report, String>>,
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
        if let Ok(value) = std::env::var("YAMS_ANALYZER_PROFILE_SECONDS") {
            match value.parse::<u64>() {
                Ok(seconds @ 1..=120) => self.start(cx.foreground_journal().collector(), seconds),
                _ => eprintln!("YAMS_ANALYZER_PROFILE_SECONDS must be between 1 and 120"),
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
                            let _ = recording.finish();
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
            Err(e) => {
                eprintln!("Could not start Analyzer profile: {e}");
                self.last = Some(Err(e.to_string()));
            }
        }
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

struct Recording {
    stop: Option<SyncSender<Instant>>,
    worker: JoinHandle<io::Result<Report>>,
    deadline: Instant,
}

impl Recording {
    fn start(
        layer: TraceLayer,
        journal: ForegroundJournalCollector,
        duration: Duration,
        dir: PathBuf,
    ) -> io::Result<Self> {
        let capture = Capture::new();
        let deadline = capture.origin + duration;
        let (stop, stopped) = mpsc::sync_channel(1);
        let (tx, spans) = mpsc::sync_channel(BATCH);
        let sink = Arc::new(Sink {
            tx,
            lost: Default::default(),
        });
        layer.0.store(Some(sink.clone()));
        let active = layer.clone();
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
                active.0.store(None);
                collect.drain();
                collect.save(end, sink.lost.load(Ordering::Relaxed), dir)
            })
            .inspect_err(|_| layer.0.store(None))?;
        Ok(Self {
            stop: Some(stop),
            worker,
            deadline,
        })
    }

    fn finish(self) -> Result<Report, String> {
        self.worker
            .join()
            .unwrap_or_else(|_| Err(io::Error::other("性能记录线程意外退出")))
            .inspect_err(|e| eprintln!("Could not save Analyzer profile: {e}"))
            .map_err(|e| e.to_string())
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

    fn save(mut self, end: Instant, lost_spans: u64, dir: PathBuf) -> io::Result<Report> {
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
        eprintln!(
            "Firefox Profiler: {} ({count} markers, {lost} lost)",
            path.display()
        );
        Ok(Report { path, count, lost })
    }
}
