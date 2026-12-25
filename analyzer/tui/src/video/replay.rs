//! Explicit single-point analysis. The worker owns a private replay and
//! never borrows the preview decoder. At most one invocation is in flight,
//! with one replaceable request waiting for cancellation to finish.
use std::{
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
};

use crossterm::event::KeyCode;
use ratatui::{
    Frame,
    layout::Rect,
    text::Line,
    widgets::{Paragraph, Wrap},
};

use analyzer_app::{AnalysisView, AppCommand, DecodeGen, SessionId, SessionState, StageDataKind};
use analyzer_core::{AnalysisSession, FrameId, SourceId, presentation::DecodeActionId};
use analyzer_playback::{
    DecodeState, PredictionError, prediction::UnitOrigin, reconstruction::Component,
};
use analyzer_runtime::decode::DecodedPicture;

use super::Point;
use crate::{
    Error,
    ui::{ACCENT, WARNING, clean},
};

mod report;
use report::Report;

#[derive(Clone, Copy)]
struct Target {
    session: SessionId,
    source: SourceId,
    revision: u64,
    generation: DecodeGen,
    frame: FrameId,
    action: Option<DecodeActionId>,
    point: Point,
    component: Component,
    depth: u8,
}

impl Target {
    fn matches(self, tab: &SessionState, point: Option<Point>, component: Component) -> bool {
        tab.analysis_view == AnalysisView::Video
            && tab.id == self.session
            && tab.session.source_id == self.source
            && (tab.session.revision == self.revision
                || tab.session.extends_revision(self.revision))
            && tab.decode_gen == self.generation
            && tab.decode_action == self.action
            && matches!(tab.stage_data, StageDataKind::Video { frame_id, .. } if frame_id == self.frame)
            && point == Some(self.point)
            && self.component == component
    }
}

struct Request {
    target: Target,
    session: Arc<AnalysisSession>,
    picture: DecodedPicture,
}

type Outcome = Result<Report, PredictionError>;

struct Running {
    stop: Arc<AtomicBool>,
    worker: JoinHandle<Outcome>,
}

impl Running {
    fn start(request: Request) -> Result<Self, Error> {
        let stop = Arc::new(AtomicBool::new(false));
        let cancel = Arc::clone(&stop);
        let worker = thread::Builder::new()
            .name("analyzer-pixel".into())
            .spawn(move || report::read(request, || cancel.load(Ordering::Relaxed)))
            .map_err(Error::StartWorker)?;
        Ok(Self { stop, worker })
    }
}

#[derive(Default)]
pub(super) struct Replay {
    target: Option<Target>,
    pending: Option<Request>,
    running: Option<Running>,
    result: Option<Outcome>,
    visible: bool,
}

impl Replay {
    pub(super) fn busy(&self) -> bool {
        self.pending.is_some() || self.running.is_some()
    }

    pub(super) fn visible(&self) -> bool {
        self.visible
    }

    pub(super) fn origin(&self) -> Option<&UnitOrigin> {
        let Ok(report) = self.result.as_ref()? else {
            return None;
        };
        report.origin.as_ref()
    }

    pub(super) fn toggle(
        &mut self,
        tab: &SessionState,
        picture: &DecodedPicture,
        frame: FrameId,
        point: Point,
        component: Component,
    ) {
        if self.visible {
            if self.result.is_some() {
                self.visible = false;
            } else {
                self.clear();
            }
            return;
        }
        if matches!(self.result, Some(Ok(_))) {
            self.visible = true;
            return;
        }
        let DecodeState::Ready(image) = &*picture.state else {
            return;
        };
        if image.layout().sampling(component).is_none()
            || point.0 >= image.width()
            || point.1 >= image.height()
        {
            return;
        }
        let target = Target {
            session: tab.id,
            source: tab.session.source_id,
            revision: tab.session.revision,
            generation: tab.decode_gen,
            frame,
            action: tab.decode_action,
            point,
            component,
            depth: 0,
        };
        self.target = Some(target);
        self.visible = true;
        self.result = None;
        self.pending = Some(Request {
            target,
            session: Arc::clone(&tab.session),
            picture: picture.clone(),
        });
    }

    pub(super) fn cycle_depth(&mut self, tab: &SessionState, picture: &DecodedPicture) {
        let Some(mut target) = self.target.filter(|_| self.visible) else {
            return;
        };
        if !picture
            .state
            .frame()
            .and_then(|f| f.blocks.as_ref())
            .and_then(|b| b.regions())
            .is_some_and(|probe| probe.dependency_source().is_some())
        {
            return;
        }
        self.clear();
        target.depth = (target.depth + 1) % (analyzer_playback::dependencies::MAX_DEPTH + 1);
        self.visible = true;
        self.target = Some(target);
        self.pending = Some(Request {
            target,
            session: Arc::clone(&tab.session),
            picture: picture.clone(),
        });
    }

    fn clear(&mut self) {
        if let Some(running) = &self.running {
            running.stop.store(true, Ordering::Relaxed);
        }
        self.target = None;
        self.pending = None;
        self.result = None;
        self.visible = false;
    }

    pub(super) fn reconcile(
        &mut self,
        tab: Option<&SessionState>,
        point: Option<Point>,
        component: Component,
    ) -> bool {
        let changed = self
            .target
            .is_some_and(|t| tab.is_none_or(|tab| !t.matches(tab, point, component)));
        if changed {
            self.clear();
        }
        changed
    }

    pub(super) fn poll(
        &mut self,
        tab: Option<&SessionState>,
        point: Option<Point>,
        component: Component,
    ) -> Result<bool, Error> {
        let mut changed = self.reconcile(tab, point, component);
        if self
            .running
            .as_ref()
            .is_some_and(|r| r.worker.is_finished())
        {
            let running = self.running.take().expect("finished worker");
            let result = running.worker.join().map_err(|_| Error::Worker)?;
            // A cancelled worker must not publish even if the user selected
            // the exact same point again before its result was collected.
            if !running.stop.load(Ordering::Relaxed) {
                self.result = Some(result);
            }
            changed = true;
        }
        if self.running.is_none()
            && let Some(request) = self.pending.take()
        {
            self.running = Some(Running::start(request)?);
            changed = true;
        }
        Ok(changed)
    }

    pub(super) fn key(
        &mut self,
        key: KeyCode,
        tab: &SessionState,
        id: FrameId,
    ) -> Option<AppCommand> {
        let Ok(report) = self.result.as_mut()? else {
            return None;
        };
        report.key(key, tab, id)
    }

    pub(super) fn render(&mut self, frame: &mut Frame<'_>, area: Rect, tab: &SessionState) {
        match &mut self.result {
            Some(Ok(report)) => report.render(frame, area, tab),
            Some(Err(error)) => {
                let lines = vec![
                    Line::styled("Replay unavailable", WARNING),
                    Line::from(clean(&error.to_string())),
                    Line::styled("r  Back to references", ACCENT),
                ];
                frame.render_widget(Paragraph::new(lines).wrap(Wrap { trim: true }), area);
            }
            None => frame.render_widget(Line::styled("Replaying… · r cancel", ACCENT), area),
        }
    }

    pub(super) fn close(&mut self) -> Result<(), Error> {
        self.clear();
        if let Some(running) = self.running.take() {
            // The cancelled operation has no remaining UI consumer. A panic
            // still indicates a worker lifecycle failure.
            running
                .worker
                .join()
                .map(|_| ())
                .map_err(|_| Error::Worker)?;
        }
        Ok(())
    }
}

impl Drop for Replay {
    fn drop(&mut self) {
        if let Err(error) = self.close() {
            tracing::error!(%error, "pixel replay worker failed during shutdown");
        }
    }
}
