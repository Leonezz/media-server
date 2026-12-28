//! A live tab has one collector and one snapshot worker. Each new projection
//! starts from the tab the user actually saw, even after a pause or skipped tick.
use std::{
    sync::{
        Arc,
        mpsc::{self, Receiver, SyncSender, TryRecvError},
    },
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

use analyzer_app::{
    AnalysisView, AppCommand, AppEffect, AppEvent, LiveSnapshotBase, PreparedSession, SessionId,
    SessionState, TaskId, WorkspaceEngine,
};
use analyzer_core::{AnalysisSession, AnalyzerResult};
use analyzer_live::{
    CaptureFailure, CaptureIssue, CaptureOptions, CaptureUsage, LiveCaptureError,
    LiveCaptureHandle, LiveStatus,
};

use crate::Error;

const REFRESH: Duration = Duration::from_millis(200);
const STOP_TIMEOUT: Duration = Duration::from_secs(3);

pub(crate) struct Live {
    task: TaskId,
    session: SessionId,
    protocol: &'static str,
    status: String,
    pub(crate) initial_view: Option<AnalysisView>,
    pub(crate) partial: bool,
    worker: Option<Worker>,
}

struct Worker {
    handle: Arc<LiveCaptureHandle>,
    requests: SyncSender<LiveSnapshotBase>,
    replies: Receiver<AnalyzerResult<Publication>>,
    thread: JoinHandle<()>,
    // None while a request, including the initial publication, is in flight.
    next: Option<Instant>,
    stopping: bool,
}

enum Publication {
    Started(PreparedSession),
    Snapshot(Option<PreparedSession>),
    Ended {
        session: Option<PreparedSession>,
        retained: bool,
    },
}

impl Live {
    pub(crate) fn open(
        engine: &mut WorkspaceEngine,
        url: String,
        options: CaptureOptions,
        view: Option<AnalysisView>,
    ) -> Result<Self, Error> {
        let mut effects = engine.reduce(AppCommand::StartLiveCapture {
            url,
            protocol: options.protocol,
            strip_transport: options.strip_transport,
        });
        let Some(AppEffect::StartLiveCapture { task_id, url, .. }) = effects.pop() else {
            return Err(Error::Invalid("expected a live source URL"));
        };
        if !effects.is_empty() {
            return Err(Error::Invalid("unexpected live start action"));
        }
        let session = engine.pending_live_session(task_id).ok_or(Error::Worker)?;
        let mut live = Self::start(task_id, session, url, options)?;
        live.initial_view = view;
        Ok(live)
    }

    pub(crate) fn start(
        task: TaskId,
        session: SessionId,
        url: String,
        options: CaptureOptions,
    ) -> Result<Self, Error> {
        let handle = LiveCaptureHandle::start_with_options(url, options)?;
        let protocol = handle.protocol.label();
        let (requests, bases) = mpsc::sync_channel(1);
        let (updates, replies) = mpsc::sync_channel(1);
        let reader = Arc::clone(&handle);
        let thread = thread::Builder::new()
            .name("analyzer-live-index".into())
            .spawn(move || publish(&reader, bases, updates))
            .inspect_err(|_| {
                if let Err(error) = handle.stop_and_wait(STOP_TIMEOUT) {
                    tracing::warn!(reason = %error.public_message(), "capture also failed during startup rollback");
                }
            }).map_err(Error::StartWorker)?;
        Ok(Self {
            task,
            session,
            initial_view: None,
            partial: false,
            protocol,
            status: describe(protocol, "Connecting", handle.usage()),
            worker: Some(Worker {
                handle,
                requests,
                replies,
                thread,
                next: None,
                stopping: false,
            }),
        })
    }

    pub(crate) fn session_id(&self) -> SessionId {
        self.session
    }

    pub(crate) fn status(&self) -> &str {
        &self.status
    }

    pub(crate) fn done(&self) -> bool {
        self.worker.is_none()
    }

    pub(crate) fn pause(&mut self, value: bool) {
        if let Some(worker) = &self.worker
            && !worker.stopping
        {
            // The collector continues to enforce both budgets while publication is frozen.
            worker.handle.set_paused(value);
        }
    }

    pub(crate) fn stop(&mut self) {
        if let Some(worker) = &mut self.worker
            && !worker.stopping
        {
            worker.stopping = true;
            worker.handle.stop();
            self.status = describe(self.protocol, "Stopping", worker.handle.usage());
        }
    }

    pub(crate) fn poll(&mut self, tab: Option<&SessionState>) -> Result<Option<AppEvent>, Error> {
        let Some(worker) = &mut self.worker else {
            return Ok(None);
        };
        let tab = tab.filter(|tab| tab.id == self.session);
        let state = worker.handle.status();
        let usage = worker.handle.usage();
        let phase = match state {
            _ if worker.stopping => "Stopping",
            LiveStatus::Connecting => "Connecting",
            LiveStatus::Streaming { .. } => "Live",
            LiveStatus::Paused { .. } => "Paused",
            LiveStatus::Stopped { .. } | LiveStatus::Failed(_) => "Finalizing",
        };
        self.status = describe(self.protocol, phase, usage);
        let frozen =
            worker.stopping || worker.handle.is_paused() || tab.is_some_and(|t| t.live.paused);
        if let Some(next) = worker.next {
            if let Some(tab) = tab
                && (state.is_terminal() || (!frozen && Instant::now() >= next))
            {
                worker
                    .requests
                    .try_send(tab.live_snapshot_base())
                    .map_err(|_| Error::Worker)?;
                worker.next = None;
            }
            return Ok(None);
        }
        let reply = match worker.replies.try_recv() {
            Ok(reply) => reply,
            Err(TryRecvError::Empty) => return Ok(None),
            Err(TryRecvError::Disconnected) => return Err(Error::Worker),
        };
        worker.next = Some(Instant::now() + REFRESH);
        match reply {
            Ok(Publication::Started(session)) => Ok(Some(AppEvent::LiveSessionStarted {
                task_id: self.task,
                title: format!("{} capture", self.protocol),
                session,
            })),
            Ok(Publication::Snapshot(session)) => {
                // An update prepared before the pause may have just arrived.
                Ok(session
                    .filter(|_| !frozen)
                    .map(|session| AppEvent::LiveSnapshot {
                        session_id: self.session,
                        session,
                    }))
            }
            Ok(Publication::Ended { session, retained }) => {
                let stopped = worker.stopping;
                let usage = worker.handle.usage();
                let retained = retained || tab.is_some_and(|tab| has_data(&tab.session));
                let outcome = self.close();
                self.partial = outcome.is_err();
                let reason = match outcome {
                    Ok(()) if stopped => "Stopped".to_owned(),
                    Ok(()) => "Ended".to_owned(),
                    Err(Error::Capture(LiveCaptureError::Session(failure)))
                        if matches!(*failure, CaptureFailure::Limit { .. }) =>
                    {
                        "Limit reached · partial".into()
                    }
                    Err(Error::Capture(LiveCaptureError::Session(failure))) if retained => {
                        format!("Failed · {} · partial", failure.issue())
                    }
                    Err(error) => return Err(error),
                };
                self.status = describe(self.protocol, &reason, usage);
                let session = session.or_else(|| tab.map(accepted)).ok_or(Error::Worker)?;
                Ok(Some(AppEvent::LiveEnded {
                    session_id: self.session,
                    session,
                }))
            }
            Err(error) => {
                // A failed projection must never replace a previously usable prefix.
                let error = LiveCaptureError::from(error);
                if let Err(secondary) = self.close() {
                    tracing::warn!(session_id = self.session.0, %secondary, "capture also failed while stopping after an indexing error");
                }
                let Some(tab) = tab.filter(|tab| has_data(&tab.session)) else {
                    return Err(Error::Capture(error));
                };
                tracing::error!(session_id = self.session.0, reason = %error.public_message(), "capture indexing failed");
                self.partial = true;
                let reason = format!("Failed · {} · partial", CaptureIssue::Indexing);
                self.status = describe(self.protocol, &reason, usage);
                Ok(Some(AppEvent::LiveEnded {
                    session_id: self.session,
                    session: accepted(tab),
                }))
            }
        }
    }

    pub(crate) fn close(&mut self) -> Result<(), Error> {
        let Some(worker) = self.worker.take() else {
            return Ok(());
        };
        // Release both channel ends before joining, including during early exit.
        drop(worker.requests);
        drop(worker.replies);
        let stopped = worker.handle.stop_and_wait(STOP_TIMEOUT);
        if worker.thread.join().is_err() {
            if let Err(error) = stopped {
                tracing::warn!(reason = %error.public_message(), "capture also failed after worker panic");
            }
            return Err(Error::Worker);
        }
        stopped.map_err(Error::Capture)
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        if let Err(error) = self.close() {
            tracing::error!(session_id = self.session.0, %error, "could not close live capture");
        }
    }
}

fn describe(protocol: &str, phase: &str, usage: CaptureUsage) -> String {
    format!(
        "{phase} · {protocol} · {}/{} B · {}/{} records",
        usage.bytes, usage.limits.max_bytes, usage.records, usage.limits.max_records,
    )
}

fn has_data(session: &AnalysisSession) -> bool {
    // An FLV preamble may be synthesized before the peer sends any media.
    !session.frames.is_empty() || !session.packets.is_empty()
}

fn accepted(tab: &SessionState) -> PreparedSession {
    // Same revision, so this just shares the tab's immutable session.
    tab.live_snapshot_base().prepare(Arc::clone(&tab.session))
}

fn publish(
    handle: &LiveCaptureHandle,
    bases: Receiver<LiveSnapshotBase>,
    updates: SyncSender<AnalyzerResult<Publication>>,
) {
    let first = handle
        .snapshot()
        .map(PreparedSession::new)
        .map(Publication::Started);
    if updates.send(first).is_err() {
        return; // Owner closed before startup completed.
    }
    for base in bases {
        // Sample termination before draining. If the pull finishes during this
        // projection, the next request must still publish a terminal snapshot.
        let terminal = handle.status().is_terminal();
        let mut retained = false;
        let update = analyzer_runtime::poll_capture(
            |since| {
                let next = handle.snapshot_if_changed(since)?;
                retained = next.as_ref().is_some_and(|(_, session)| has_data(session));
                Ok(next)
            },
            base,
            terminal,
        )
        .map(|session| {
            if terminal {
                Publication::Ended { session, retained }
            } else {
                Publication::Snapshot(session)
            }
        });
        if updates.send(update).is_err() || terminal {
            return; // A closed receiver means that shutdown owns the last result.
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{
        io::{BufRead, BufReader, ErrorKind, Write},
        net::{TcpListener, TcpStream},
    };

    use analyzer_core::FrameId;
    use analyzer_inputs::{ExportRange, Inputs, demo, export_sample_bytes, protocols::HTTP_FLV};
    use analyzer_live::CaptureLimits;
    use crossterm::event::KeyCode::{Char, Enter, Up};

    use super::*;
    use crate::{Source, workspace::Workspace};

    const DEADLINE: Duration = Duration::from_secs(6);

    fn next(live: &mut Live, engine: &WorkspaceEngine) -> Result<AppEvent, Error> {
        let deadline = Instant::now() + DEADLINE;
        loop {
            if let Some(event) = live.poll(engine.tab_by_id(live.session_id()))? {
                return Ok(event);
            }
            assert!(
                Instant::now() < deadline,
                "capture stalled: {}",
                live.status()
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn workspace(
        strip_transport: bool,
        limits: CaptureLimits,
        view: Option<AnalysisView>,
    ) -> (Workspace, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let url = format!(
            "http://{}/PRIVATE.flv?sign=PRIVATE",
            listener.local_addr().unwrap()
        );
        let source = Source::Live {
            url,
            options: CaptureOptions {
                protocol: Some(HTTP_FLV),
                strip_transport,
                limits,
                ..Default::default()
            },
        };
        let app = Workspace::new(source, None, view, Default::default()).unwrap();
        let deadline = Instant::now() + DEADLINE;
        let socket = loop {
            match listener.accept() {
                Ok((socket, _)) => break socket,
                Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(error) => panic!("capture connection failed: {error}"),
            }
        };
        socket.set_nonblocking(false).unwrap();
        socket.set_read_timeout(Some(DEADLINE)).unwrap();
        socket.set_write_timeout(Some(DEADLINE)).unwrap();
        let mut reader = BufReader::new(&socket);
        let mut line = String::new();
        while line != "\r\n" {
            line.clear();
            assert_ne!(reader.read_line(&mut line).unwrap(), 0);
        }
        (app, socket)
    }

    fn connect(strip_transport: bool, limits: CaptureLimits) -> (Live, WorkspaceEngine, TcpStream) {
        let (mut app, socket) = workspace(strip_transport, limits, None);
        let mut live = app.live.take().unwrap();
        let id = live.session_id();
        let mut engine = app.engine;
        let event = next(&mut live, &engine).unwrap();
        assert!(matches!(&event, AppEvent::LiveSessionStarted { title, .. }
            if !title.contains("PRIVATE") && !title.contains("://")));
        engine.apply_event(event);
        assert_eq!(engine.active_tab().id, id);
        assert!(!live.status().contains("PRIVATE"));
        (live, engine, socket)
    }

    fn poll_until(app: &mut Workspace, ready: impl Fn(&Workspace) -> bool) {
        let deadline = Instant::now() + DEADLINE;
        loop {
            if app.poll().unwrap()
                && let Some(tab) = app.engine.try_active_tab()
            {
                // A redraw reconciles the preview against the latest rows.
                app.browser.sync(tab);
            }
            if ready(app) {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "workspace stalled: {:?}",
                app.live.as_ref().map(Live::status)
            );
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn open_recording(app: &mut Workspace) -> tempfile::NamedTempFile {
        poll_until(app, |a| a.engine.try_active_tab().is_some());
        let mut file = tempfile::Builder::new().suffix(".flv").tempfile().unwrap();
        file.write_all(&demo::build_demo_flv_bytes()).unwrap();
        assert!(app.key(Char('o')).unwrap());
        assert!(app.paste(file.path().to_str().unwrap()));
        assert!(app.key(Enter).unwrap());
        poll_until(app, |a| a.opening.is_none());
        assert_eq!(app.engine.tabs.len(), 2);
        assert_ne!(
            app.engine.active_tab,
            app.live.as_ref().unwrap().session_id()
        );
        file
    }

    fn handle(app: &Workspace) -> &Arc<LiveCaptureHandle> {
        &app.live.as_ref().unwrap().worker.as_ref().unwrap().handle
    }

    fn media() -> Vec<u8> {
        let input = Inputs::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None).unwrap();
        export_sample_bytes(
            &input,
            ExportRange {
                start_frame: 0,
                end_frame: 9,
                snap_to_gop_idr: false,
            },
        )
        .unwrap()
        .to_vec()
    }

    fn write_head(socket: &mut TcpStream, length: usize) {
        write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: video/x-flv\r\nContent-Length: {length}\r\nConnection: close\r\n\r\n").unwrap();
    }

    #[test]
    fn workspace_preview_pins_follow_and_frozen_stop_drains_the_tail() {
        let (mut app, mut socket) = workspace(true, CaptureLimits::default(), None);
        let bytes = media();
        let expected = Inputs::from_bytes("sample.flv", bytes.clone().into(), None).unwrap();
        let [first, second, third] = [3usize, 5, 7].map(|i| expected.packets[i].byte_range.end + 4);
        // Leave the connection open so only S can end the capture.
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Type: video/x-flv\r\nConnection: close\r\n\r\n")
            .unwrap();
        socket.write_all(&bytes[..first]).unwrap();
        poll_until(&mut app, |a| {
            a.engine
                .try_active_tab()
                .is_some_and(|t| t.session.frames.len() == 4)
        });
        let tab = app.engine.active_tab();
        assert!(tab.live.following);
        assert_eq!(tab.selection.selected_frame, Some(FrameId(3)));
        assert!(app.key(Up).unwrap());
        assert!(!app.engine.active_tab().live.following);
        socket.write_all(&bytes[first..second]).unwrap();
        poll_until(&mut app, |a| {
            a.engine.active_tab().session.frames.len() == 6
        });
        assert!(app.browser.has_preview());
        assert_eq!(
            app.engine.active_tab().selection.selected_frame,
            Some(FrameId(3))
        );
        assert!(app.key(Enter).unwrap());
        assert_eq!(
            app.engine.active_tab().selection.selected_frame,
            Some(FrameId(2))
        );

        assert!(app.key(Char('L')).unwrap());
        assert!(app.engine.active_tab().live.following);
        assert_eq!(
            app.engine.active_tab().selection.selected_frame,
            Some(FrameId(5))
        );
        assert!(app.key(Char('P')).unwrap());
        let state = &app.engine.active_tab().live;
        assert!(state.paused && state.following);
        socket.write_all(&bytes[second..third]).unwrap();
        poll_until(&mut app, |a| {
            matches!(handle(a).status(), LiveStatus::Paused { frames: 8, .. })
        });
        assert_eq!(app.engine.active_tab().session.frames.len(), 6);
        assert!(app.key(Char('P')).unwrap());
        poll_until(&mut app, |a| {
            a.engine.active_tab().session.frames.len() == 8
        });
        assert!(app.key(Char('P')).unwrap());
        assert!(app.key(Char('L')).unwrap());
        let state = &app.engine.active_tab().live;
        assert!(state.paused && !state.following);
        let pinned = app.engine.active_tab().selection.anchor;
        socket.write_all(&bytes[third..]).unwrap();
        poll_until(&mut app, |a| {
            matches!(handle(a).status(), LiveStatus::Paused { frames: 10, .. })
        });
        assert!(app.key(Char('S')).unwrap());
        assert!(app.busy());
        poll_until(&mut app, |a| a.live.as_ref().unwrap().done());
        let tab = app.engine.active_tab();
        assert_eq!(tab.session.source.as_slice(), &bytes);
        assert_eq!(tab.session.frames.len(), 10);
        assert_eq!(tab.selection.anchor, pinned);
        assert!(!tab.live.is_live && !tab.live.paused);
        assert!(app.live.as_ref().unwrap().status().starts_with("Stopped"));
        app.close().unwrap();
    }

    #[test]
    fn workspace_applies_initial_media_view_after_background_eof() {
        let bytes = media();
        for view in [AnalysisView::Video, AnalysisView::Audio] {
            let (mut app, mut socket) = workspace(true, CaptureLimits::default(), Some(view));
            let id = app.live.as_ref().unwrap().session_id();
            let _file = open_recording(&mut app);
            let other = app.engine.active_tab;
            assert!(!app.engine.tab_by_id(id).unwrap().view_available(view));
            write_head(&mut socket, bytes.len());
            socket.write_all(&bytes).unwrap();
            drop(socket);
            poll_until(&mut app, |a| a.live.as_ref().unwrap().done());
            assert_eq!(app.engine.active_tab, other);
            assert_eq!(
                app.engine.active_tab().analysis_view,
                AnalysisView::Overview
            );
            assert!(app.key(Char('T')).unwrap());
            assert!(app.poll().unwrap());
            let tab = app.engine.active_tab();
            assert_eq!(tab.id, id);
            assert!(!tab.live.is_live);
            assert_eq!(tab.session.frames.len(), 10);
            assert_eq!(tab.analysis_view, view);
            app.close().unwrap();
        }
    }

    #[test]
    fn workspace_closing_a_failed_or_limited_capture_keeps_the_recording() {
        let bytes = media();
        for limited in [false, true] {
            let mut limits = CaptureLimits::default();
            if limited {
                limits.max_records = 3;
            }
            let (mut app, mut socket) = workspace(true, limits, None);
            let _file = open_recording(&mut app);
            let other = app.engine.active_tab;
            let position = app.engine.active_tab().current_position();
            assert!(app.key(Char('T')).unwrap());
            let weak = Arc::downgrade(handle(&app));
            write_head(&mut socket, bytes.len() + usize::from(!limited));
            socket.write_all(&bytes).unwrap();
            if !limited {
                // Confirm the prefix before triggering a short HTTP body.
                poll_until(&mut app, |a| {
                    a.engine.active_tab().session.frames.len() == 10
                });
            }
            drop(socket);
            if limited {
                // S then x before the workspace consumes the pending terminal update.
                let deadline = Instant::now() + DEADLINE;
                while !handle(&app).status().is_terminal() {
                    assert!(Instant::now() < deadline);
                    thread::sleep(Duration::from_millis(5));
                }
                assert!(matches!(
                    handle(&app).failure().as_deref(),
                    Some(CaptureFailure::Limit { .. })
                ));
                assert!(app.key(Char('S')).unwrap());
                assert!(!app.engine.active_tab().live.is_live);
            } else {
                poll_until(&mut app, |a| a.live.as_ref().unwrap().done());
                assert!(app.live.as_ref().unwrap().partial);
                assert_eq!(app.engine.active_tab().session.source.as_slice(), &bytes);
            }
            assert!(app.key(Char('x')).unwrap());
            app.poll().unwrap();
            assert!(app.live.is_none() && weak.upgrade().is_none());
            assert_eq!(app.engine.tabs.len(), 1);
            assert_eq!(app.engine.active_tab, other);
            assert_eq!(app.engine.active_tab().current_position(), position);
            app.close().unwrap();
        }
    }

    #[test]
    fn frozen_publication_still_drains_every_record_at_eof() {
        let (mut live, mut engine, mut socket) = connect(true, CaptureLimits::default());
        let bytes = media();
        let expected = Inputs::from_bytes("sample.flv", bytes.clone().into(), None).unwrap();
        let split = expected.packets[3].byte_range.end + 4;
        write_head(&mut socket, bytes.len());
        socket.write_all(&bytes[..split]).unwrap();
        while engine.active_tab().session.frames.len() < 4 {
            let update = next(&mut live, &engine).unwrap();
            assert!(matches!(update, AppEvent::LiveSnapshot { .. }));
            engine.apply_event(update);
        }
        assert_eq!(engine.active_tab().session.frames.len(), 4);
        engine.reduce(AppCommand::SetLiveFollow(false));
        engine.reduce(AppCommand::ToggleLivePause);
        live.pause(true);
        assert!(!engine.active_tab().live.following);
        let anchor = engine.active_tab().selection.anchor;
        socket.write_all(&bytes[split..]).unwrap();
        drop(socket);
        let end = next(&mut live, &engine).unwrap();
        assert!(matches!(end, AppEvent::LiveEnded { .. }));
        engine.apply_event(end);
        let tab = engine.active_tab();
        assert_eq!(tab.session.frames.len(), 10);
        assert_eq!(tab.selection.anchor, anchor);
        assert!(!tab.live.is_live && !tab.live.paused);
        assert!(live.done() && live.status().contains("Ended"));
        assert!(live.poll(Some(tab)).unwrap().is_none());
        live.close().unwrap();
    }

    #[test]
    fn explicit_stop_publishes_the_terminal_boundary_even_when_idle() {
        let (mut live, mut engine, _socket) = connect(true, CaptureLimits::default());
        let handle = Arc::downgrade(&live.worker.as_ref().unwrap().handle);
        let prefix = engine.active_tab().session.clone();
        engine.reduce(AppCommand::StopLiveCapture);
        live.stop();
        assert!(!live.done());
        let event = next(&mut live, &engine).unwrap();
        assert!(matches!(event, AppEvent::LiveEnded { .. }));
        engine.apply_event(event);
        let stopped = &engine.active_tab().session;
        assert_eq!(stopped.revision, prefix.revision + 1);
        assert_eq!(prefix.capture.unwrap().end, None);
        assert_eq!(
            stopped.capture.unwrap().end,
            Some(analyzer_core::CaptureEnd::StopRequested)
        );
        assert_eq!(
            prefix.capture.unwrap().usage,
            stopped.capture.unwrap().usage
        );
        assert!(!engine.active_tab().live.is_live);
        assert!(live.done() && live.status().contains("Stopped"));
        assert!(handle.upgrade().is_none());
    }

    #[test]
    fn failed_http_body_preserves_the_last_media_prefix() {
        let (mut live, mut engine, mut socket) = connect(true, CaptureLimits::default());
        let bytes = media();
        write_head(&mut socket, bytes.len() + 1);
        socket.write_all(&bytes).unwrap();
        let event = next(&mut live, &engine).unwrap();
        assert!(matches!(event, AppEvent::LiveSnapshot { .. }));
        engine.apply_event(event);
        let previous = engine.active_tab().session.clone();
        assert!(!previous.frames.is_empty());
        // Closing before the declared end of the HTTP body is a transfer failure.
        drop(socket);
        while !live.done() {
            let event = next(&mut live, &engine).unwrap();
            engine.apply_event(event);
        }
        let tab = engine.active_tab();
        assert!(!tab.live.is_live);
        assert_eq!(tab.session.source_id, previous.source_id);
        assert_eq!(tab.session.source.as_slice(), &bytes);
        let status = live.status();
        assert!(
            status.contains("Failed") && status.contains("partial"),
            "{status}"
        );
        assert!(!status.contains("PRIVATE") && !status.contains("://"));
        live.close().unwrap();
    }

    #[test]
    fn limits_keep_a_bounded_prefix_and_the_stop_reason() {
        let limits = CaptureLimits {
            max_records: 3,
            ..Default::default()
        };
        let (mut live, mut engine, mut socket) = connect(true, limits);
        let bytes = media();
        write_head(&mut socket, bytes.len());
        socket.write_all(&bytes).unwrap();
        drop(socket);
        while !live.done() {
            let event = next(&mut live, &engine).unwrap();
            engine.apply_event(event);
        }
        assert_eq!(engine.active_tab().session.packets.len(), 3);
        assert!(live.status().contains("Limit reached"));
        assert!(live.status().contains("3/3 records"));
        live.close().unwrap();
    }

    #[test]
    fn a_rejected_handshake_is_an_error_even_when_transport_was_retained() {
        let (mut live, mut engine, mut socket) = connect(false, CaptureLimits::default());
        socket
            .write_all(b"HTTP/1.1 404 PRIVATE\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .unwrap();
        drop(socket);
        let error = loop {
            match next(&mut live, &engine) {
                Ok(update @ AppEvent::LiveSnapshot { .. }) => {
                    engine.apply_event(update);
                }
                Err(Error::Capture(error)) => break error,
                _ => panic!("HTTP failure should propagate to the host"),
            }
        };
        assert!(matches!(&error, LiveCaptureError::Session(failure)
            if failure.issue() == CaptureIssue::HttpStatus(404)));
        assert!(!error.public_message().contains("PRIVATE"));
        live.close().unwrap();
    }
}
