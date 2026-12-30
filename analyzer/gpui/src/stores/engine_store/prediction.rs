//! One locked-probe decision trace, bounded to a single displayed frame and point.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use analyzer_app::{ReconstructionSelection, SessionState};
use analyzer_core::SourceId;
use analyzer_decode::{DecodeState, PredictionError};
use analyzer_playback::{
    dependencies::{DependencyError, DependencyGraph, DependencyResult, InputIndex, Limits},
    prediction::{PredictionTrace, TracePoint},
};
use analyzer_runtime::{
    Export,
    decode::DecodeKey,
    dependencies::{trace_dependencies, trace_input},
};
use gpui::Context;
use rust_i18n::t;

use super::{EngineStore, matches_target};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum TracePage {
    Prediction,
    Reconstruction,
    Filters,
    Dependencies,
}

#[derive(Default)]
pub(crate) struct DependencyView {
    pub graph: Option<Arc<DependencyGraph>>,
    pub selected: usize,
    pub error: Option<DependencyError>,
    // One return point for the entire path, independent of the number of hops.
    previous: Option<(Arc<DependencyGraph>, usize)>,
    pending: Option<(Limits, Arc<AtomicBool>)>,
}

impl DependencyView {
    pub fn can_replay(&self) -> bool {
        self.graph.is_some() && self.pending.is_none()
    }

    pub fn empty_message(&self) -> String {
        if self.stopping() {
            t!("stopping").into()
        } else if self.pending.is_some() {
            t!("replaying").into()
        } else {
            self.error
                .as_ref()
                .map_or_else(|| t!("no_input").into(), ToString::to_string)
        }
    }

    pub fn pending(&self) -> Option<Limits> {
        self.pending.as_ref().map(|(limits, _)| *limits)
    }

    pub fn stopping(&self) -> bool {
        self.pending
            .as_ref()
            .is_some_and(|(_, stop)| stop.load(Ordering::Relaxed))
    }

    fn stop(&self) {
        if let Some((_, token)) = &self.pending {
            token.store(true, Ordering::Relaxed);
        }
    }

    fn publish(&mut self, result: DependencyResult<DependencyGraph>) {
        match result {
            Ok(graph) => {
                if graph.focused {
                    if self.previous.is_none() {
                        self.previous = self.graph.take().map(|old| (old, self.selected));
                    }
                    self.selected = graph.nodes.len() - 1;
                } else {
                    self.previous = None;
                    self.selected = 0;
                }
                self.graph = Some(Arc::new(graph));
                self.error = None;
            }
            Err(error) => self.error = Some(error),
        }
    }

    fn restore(&mut self) {
        if self.pending.is_none()
            && let Some((graph, selected)) = self.previous.take()
        {
            self.graph = Some(graph);
            self.selected = selected;
            self.error = None;
        }
    }
}

pub(crate) struct PredictionView {
    key: DecodeKey,
    source: SourceId,
    revision: u64,
    stop: Arc<AtomicBool>,
    pub point: (u32, u32),
    pub result: Option<Result<PredictionTrace, PredictionError>>,
    pub page: TracePage,
    pub selection: ReconstructionSelection,
    pub dependencies: DependencyView,
}

impl PredictionView {
    fn new(tab: &SessionState, key: DecodeKey, point: (u32, u32)) -> Self {
        Self {
            key,
            source: tab.session.source_id,
            revision: tab.session.revision,
            stop: Arc::new(AtomicBool::new(false)),
            point,
            result: None,
            page: TracePage::Prediction,
            selection: ReconstructionSelection::default(),
            dependencies: DependencyView::default(),
        }
    }

    /// A joint trace already owns every component. Independent coding
    /// needs a new pass through the selected plane's slice and field grid.
    fn select_component(&mut self) -> bool {
        self.dependencies.stop();
        self.dependencies.graph = None;
        self.dependencies.previous = None;
        self.dependencies.selected = 0;
        self.dependencies.error = None;
        if self
            .result
            .as_ref()
            .and_then(|r| r.as_ref().ok())
            .and_then(|trace| trace.block.evidence.colour_plane)
            .is_some_and(|c| c != self.selection.component)
        {
            self.result = None;
            return true;
        }
        false
    }

    fn current(&self, tab: &SessionState) -> bool {
        !self.stop.load(Ordering::Relaxed)
            && matches_target(tab, self.key)
            && self.source == tab.session.source_id
            && (self.revision == tab.session.revision
                || tab.session.extends_revision(self.revision))
    }
}

impl Drop for PredictionView {
    fn drop(&mut self) {
        self.dependencies.stop();
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl EngineStore {
    pub(crate) fn active_prediction(&self) -> Option<&PredictionView> {
        if self.engine.secondary_tab().is_some() {
            return None;
        }
        let tab = self.engine.try_active_tab()?;
        self.prediction.as_ref().filter(|v| v.current(tab))
    }

    pub(crate) fn prediction_component(
        &self,
        point: (u32, u32),
    ) -> analyzer_playback::reconstruction::Component {
        self.active_prediction()
            .filter(|v| v.point == point)
            .map(|v| v.selection.component)
            .unwrap_or_default()
    }

    fn active_prediction_mut(&mut self) -> Option<&mut PredictionView> {
        self.active_prediction()?;
        self.prediction.as_mut()
    }

    pub(crate) fn prediction_busy(&self) -> bool {
        self.prediction
            .as_ref()
            .is_some_and(|v| v.result.is_none() || v.dependencies.pending.is_some())
    }

    /// Direct inputs come from the same immutable replay as the matrices.
    /// Only a region or an explicit request for more hops starts a worker.
    pub(crate) fn update_trace_view(
        &mut self,
        cx: &mut Context<Self>,
        update: impl FnOnce(&mut TracePage, &mut ReconstructionSelection),
    ) {
        let session = self.active_tab().session.clone();
        let Some(view) = self.active_prediction_mut() else {
            return;
        };
        if !matches!(view.result, Some(Ok(_))) {
            return;
        }
        let previous = view.selection.component;
        update(&mut view.page, &mut view.selection);
        let component = view.selection.component;
        if previous != component && view.select_component() {
            // A cancelled dependency walk releases its slot on completion.
            if view.dependencies.pending.is_none() {
                self.start_prediction(cx);
            }
        } else if view.page == TracePage::Dependencies
            && view.dependencies.graph.is_none()
            && let Some(Ok(trace)) = view.result.as_ref()
        {
            view.dependencies.publish(DependencyGraph::start(
                &session,
                trace,
                component,
                Limits::default(),
            ));
        }
        cx.notify();
    }

    pub(super) fn cancel_prediction(&mut self) {
        if let Some(view) = self.prediction.as_ref() {
            view.stop.store(true, Ordering::Relaxed);
            view.dependencies.stop();
            // A running request retains its slot until the worker acknowledges
            // cancellation, preventing repeated clicks from spawning replays.
            if view.result.is_some() && view.dependencies.pending.is_none() {
                self.prediction = None;
            }
        }
    }

    pub(super) fn reconcile_prediction(&mut self) {
        if self.prediction_replay.as_ref().is_some_and(|(key, _)| {
            self.engine.secondary_tab().is_some() || !matches_target(self.active_tab(), *key)
        }) {
            self.prediction_replay = None;
        }
        if self.active_prediction().is_none() {
            self.cancel_prediction();
        }
    }

    pub(crate) fn select_dependency(&mut self, node: usize, cx: &mut Context<Self>) {
        if let Some(view) = self.active_prediction_mut()
            && view
                .dependencies
                .graph
                .as_ref()
                .is_some_and(|g| node < g.nodes.len())
        {
            view.dependencies.selected = node;
            cx.notify();
        }
    }

    pub(crate) fn stop_dependencies(&mut self, cx: &mut Context<Self>) {
        if let Some(view) = self.active_prediction() {
            view.dependencies.stop();
            cx.notify();
        }
    }

    pub(crate) fn restore_dependencies(&mut self, cx: &mut Context<Self>) {
        if let Some(view) = self.active_prediction_mut() {
            view.dependencies.restore();
            cx.notify();
        }
    }

    pub(crate) fn follow_input(&mut self, input: InputIndex, cx: &mut Context<Self>) {
        let Some(view) = self.active_prediction() else {
            return;
        };
        let Some(graph) = view.dependencies.graph.clone() else {
            return;
        };
        if input.node != view.dependencies.selected || view.dependencies.pending.is_some() {
            return;
        }
        let session = self.active_tab().session.clone();
        self.run_dependencies(
            graph.limits,
            move |stop| {
                trace_input(crate::playback(), &session, &graph, input, || {
                    stop.load(Ordering::Relaxed)
                })
            },
            cx,
        );
    }

    pub(crate) fn follow_dependencies(&mut self, limits: Limits, cx: &mut Context<Self>) {
        let session = self.active_tab().session.clone();
        let Some(view) = self.active_prediction_mut() else {
            return;
        };
        let Some(Ok(trace)) = view.result.as_ref() else {
            return;
        };
        if !view.dependencies.can_replay() {
            return;
        }
        let component = view.selection.component;
        if limits.side == 1 && limits.depth == 0 {
            view.dependencies
                .publish(DependencyGraph::start(&session, trace, component, limits));
            cx.notify();
            return;
        }
        let trace = trace.clone();
        self.run_dependencies(
            limits,
            move |stop| {
                trace_dependencies(
                    crate::playback(),
                    &session,
                    &trace,
                    component,
                    limits,
                    || stop.load(Ordering::Relaxed),
                )
            },
            cx,
        );
    }

    fn run_dependencies(
        &mut self,
        limits: Limits,
        task: impl FnOnce(&AtomicBool) -> DependencyResult<DependencyGraph> + Send + 'static,
        cx: &mut Context<Self>,
    ) {
        let Some(view) = self.active_prediction_mut() else {
            return;
        };
        if !view.dependencies.can_replay() {
            return;
        }
        let token = Arc::new(AtomicBool::new(false));
        view.dependencies.pending = Some((limits, token.clone()));
        view.dependencies.error = None;
        cx.spawn(async move |this, cx| {
            let stop = token.clone();
            let result = cx
                .background_executor()
                .spawn(async move { task(&stop) })
                .await;
            let _ = this.update(cx, |store, cx| {
                if store.finish_dependencies(&token, result) {
                    store.start_prediction(cx);
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn finish_dependencies(
        &mut self,
        token: &Arc<AtomicBool>,
        result: DependencyResult<DependencyGraph>,
    ) -> bool {
        let Some(view) = self.prediction.as_ref() else {
            return false;
        };
        if !view
            .dependencies
            .pending
            .as_ref()
            .is_some_and(|(_, t)| Arc::ptr_eq(token, t))
        {
            return false;
        }
        if self.active_prediction().is_none() {
            self.prediction = None;
            return false;
        }
        let view = self.prediction.as_mut().unwrap();
        view.dependencies.pending = None;
        if !token.load(Ordering::Relaxed) {
            view.dependencies.publish(result);
        }
        view.result.is_none()
    }

    pub(crate) fn export_dependencies(&mut self, cx: &mut Context<Self>) {
        let Some(graph) = self
            .active_prediction()
            .and_then(|v| v.dependencies.graph.clone())
        else {
            return;
        };
        let task_id = self.engine.begin_export();
        let tab = self.active_tab();
        self.prompt_export(
            task_id,
            tab.id,
            tab.session.clone(),
            Export::Dependencies(graph),
            cx,
        );
    }

    fn finish_prediction(&mut self, result: Result<PredictionTrace, PredictionError>) {
        let Some(mut view) = self.prediction.take() else {
            return;
        };
        if self
            .engine
            .try_active_tab()
            .is_some_and(|tab| view.current(tab))
            && self.engine.secondary_tab().is_none()
            && result.as_ref().ok().is_none_or(|trace| {
                trace.frame == view.key.frame_id
                    && trace.visible == view.point
                    && trace
                        .block
                        .evidence
                        .colour_plane
                        .is_none_or(|c| c == view.selection.component)
            })
        {
            if view.page == TracePage::Dependencies
                && let Ok(trace) = &result
            {
                view.dependencies.publish(DependencyGraph::start(
                    &self.active_tab().session,
                    trace,
                    view.selection.component,
                    Limits::default(),
                ));
            }
            view.result = Some(result);
            self.prediction = Some(view);
        }
    }

    /// A pending replay owns its slot through cancellation. The caller observes
    /// completion and resubmits only the latest lock, never a queue of clicks.
    fn change_probe(&mut self, point: Option<(u32, u32)>) -> Option<(u32, u32)> {
        if let Some(view) = self.active_prediction()
            && Some(view.point) == point
        {
            return None;
        }
        self.cancel_prediction();
        point.filter(|_| !self.prediction_busy())
    }

    pub(crate) fn sync_prediction(&mut self, lock: Option<(u32, u32)>, cx: &mut Context<Self>) {
        let target = lock.filter(|_| {
            self.engine.try_active_tab().is_some_and(|tab| {
                tab.analysis_view == analyzer_app::AnalysisView::Video && !tab.media_gap()
            }) && self.engine.secondary_tab().is_none()
        });
        let Some(point) = self.change_probe(target) else {
            return;
        };
        let tab = self.active_tab();
        let Some(frame) = self.frame_for(tab) else {
            return;
        };
        let DecodeState::Ready(preview) = &*frame.picture.state else {
            return;
        };
        if preview
            .blocks
            .as_ref()
            .and_then(|map| map.at(point.0, point.1))
            .is_none()
        {
            return;
        }
        self.prediction = Some(PredictionView::new(tab, frame.key, point));
        self.start_prediction(cx);
    }

    fn start_prediction(&mut self, cx: &mut Context<Self>) {
        let tab = self.active_tab();
        let Some(view) = self.active_prediction() else {
            return;
        };
        let Some(frame) = self.frame_for(tab).filter(|f| f.key == view.key) else {
            self.prediction = None;
            return;
        };
        let point = TracePoint {
            visible: view.point,
            component: view.selection.component,
        };
        let stop = view.stop.clone();
        let picture = frame.picture.clone();
        let session = tab.session.clone();
        let mut decoder = self
            .prediction_replay
            .take()
            .map(|(_, decoder)| decoder)
            .unwrap_or_else(|| crate::playback().video());
        cx.spawn(async move |this, cx| {
            let (result, decoder) = cx
                .background_executor()
                .spawn(async move {
                    let result =
                        picture.trace_prediction_with(&mut decoder, &session, point, || {
                            stop.load(Ordering::Relaxed)
                        });
                    (result, decoder)
                })
                .await;
            let _ = this.update(cx, |store, cx| {
                store.finish_prediction(result);
                if let Some(view) = store.active_prediction()
                    && matches!(view.result, Some(Ok(_)))
                {
                    store.prediction_replay = Some((view.key, decoder));
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use analyzer_app::{AppCommand, PreparedSession};
    use analyzer_decode::{ChannelView, VideoDecoder};
    use analyzer_inputs::{
        ByteSource, EntityAnchor, FrameId, SessionBuilder, SessionOrigin, ingest,
    };
    use analyzer_runtime::decode::DecodeMode;

    use super::*;

    fn begin(store: &mut EngineStore) {
        let tab = store.active_tab();
        let key = DecodeKey {
            selection: Default::default(),
            session_id: tab.id,
            frame_id: FrameId(4),
            decode_gen: tab.decode_gen,
            mode: DecodeMode::Video(ChannelView::Rgb),
        };
        store.prediction = Some(PredictionView::new(tab, key, (32, 32)));
    }

    #[test]
    fn a_failed_initial_graph_preserves_the_error_and_cannot_trigger_replay() {
        let mut state = DependencyView::default();
        state.publish(Err(DependencyError::Reconstruction {
            frame: FrameId(4),
            detail: "No chroma inputs",
        }));
        assert!(!state.can_replay());
        assert_eq!(state.empty_message(), "No chroma inputs");
        state.pending = Some((Limits::default(), Arc::new(AtomicBool::new(false))));
        assert_eq!(state.empty_message(), t!("replaying"));
        state.stop();
        assert_eq!(state.empty_message(), t!("stopping"));
        state.pending = None;
        assert_eq!(state.empty_message(), "No chroma inputs");
    }

    #[test]
    fn an_independent_plane_change_drops_the_old_trace_until_replayed() {
        use analyzer_playback::reconstruction::Component;
        let bytes = include_bytes!("../../../../../codec/h264/tests/fixtures/separate-rows.264");
        let input =
            analyzer_inputs::Inputs::from_bytes("independent.h264", bytes.as_slice().into(), None)
                .unwrap();
        let mut store =
            EngineStore::new(vec![("planes".into(), None, PreparedSession::new(input))]);
        store
            .engine
            .reduce(AppCommand::SelectAnchor(EntityAnchor::Frame(FrameId(4))));
        begin(&mut store);
        let session = store.active_tab().session.clone();
        let view = store.active_prediction().unwrap();
        let id = view.key.frame_id;
        let visible = view.point;
        let mut decoder = analyzer_decode::playback().video();
        let state = decoder.decode_frame(&session, id);
        let mut trace = |component| {
            decoder
                .trace_prediction(
                    &session,
                    id,
                    state.frame().unwrap(),
                    TracePoint { visible, component },
                    || false,
                )
                .unwrap()
        };
        let y = trace(Component::Y);
        let y_slice = y.slice;
        store.finish_prediction(Ok(y));
        let token = Arc::new(AtomicBool::new(false));
        let view = store.active_prediction_mut().unwrap();
        view.dependencies.pending = Some((Limits::default(), token.clone()));
        view.selection.component = Component::Cb;
        view.page = TracePage::Dependencies;
        assert!(view.select_component());
        assert!(view.result.is_none() && view.dependencies.stopping());
        assert!(store.finish_dependencies(
            &token,
            Err(DependencyError::Reconstruction {
                frame: id,
                detail: "cancelled"
            })
        ));
        let cb = trace(Component::Cb);
        assert_ne!(cb.slice, y_slice);
        store.finish_prediction(Ok(cb));
        let view = store.active_prediction().unwrap();
        assert_eq!(
            view.dependencies.graph.as_ref().unwrap().component,
            Component::Cb
        );
        assert_eq!(
            view.result
                .as_ref()
                .unwrap()
                .as_ref()
                .unwrap()
                .block
                .evidence
                .colour_plane,
            Some(Component::Cb)
        );
    }

    #[test]
    fn stopped_and_stale_dependency_workers_cannot_replace_the_visible_graph() {
        let bytes = include_bytes!("../../../../decode/tests/translation.h265");
        let source = ByteSource::from_bytes("translation.h265", bytes.as_slice().into());
        let mut draft = ingest::annexb::ingest_annexb(&source, true).unwrap();
        let mut builder = SessionBuilder::new(
            analyzer_inputs::formats::HEVC_ANNEX_B,
            SessionOrigin::LiveTransport,
        );
        let input = builder
            .snapshot_appended(source.clone(), &mut draft)
            .unwrap();
        let mut store = EngineStore::new(vec![("live".into(), None, PreparedSession::new(input))]);
        store
            .engine
            .reduce(AppCommand::SelectAnchor(EntityAnchor::Frame(FrameId(4))));
        begin(&mut store);
        let session = store.active_tab().session.clone();
        let view = store.active_prediction().unwrap();
        let id = view.key.frame_id;
        let state = analyzer_decode::playback()
            .video()
            .decode_frame(&session, id);
        let trace = analyzer_decode::playback()
            .video()
            .trace_prediction(&session, id, state.frame().unwrap(), view.point, || false)
            .unwrap();
        let component = view.selection.component;
        let direct =
            DependencyGraph::start(&session, &trace, component, Limits::default()).unwrap();
        let limits = Limits {
            depth: 1,
            ..Limits::default()
        };
        let deeper = trace_dependencies(
            crate::playback(),
            &session,
            &trace,
            component,
            limits,
            || false,
        )
        .unwrap();
        store.finish_prediction(Ok(trace));
        store
            .prediction
            .as_mut()
            .unwrap()
            .dependencies
            .publish(Ok(direct));
        let pending = |store: &mut EngineStore| {
            let token = Arc::new(AtomicBool::new(false));
            store.prediction.as_mut().unwrap().dependencies.pending = Some((limits, token.clone()));
            token
        };
        let depth = |store: &EngineStore| {
            store
                .active_prediction()
                .unwrap()
                .dependencies
                .graph
                .as_ref()
                .unwrap()
                .limits
                .depth
        };
        assert!(store.active_prediction().unwrap().dependencies.can_replay());
        let cancelled = pending(&mut store);
        assert!(!store.active_prediction().unwrap().dependencies.can_replay());
        store.active_prediction().unwrap().dependencies.stop();
        assert!(store.prediction_busy());
        store.finish_dependencies(&cancelled, Ok(deeper.clone()));
        assert_eq!(depth(&store), 0);
        assert!(!store.prediction_busy());
        let next = pending(&mut store);
        store.finish_dependencies(&cancelled, Err(DependencyError::Cancelled));
        assert!(store.prediction_busy());
        assert!(
            store
                .active_prediction()
                .unwrap()
                .dependencies
                .error
                .is_none()
        );
        store.engine.active_tab_mut().session = Arc::new(
            builder
                .snapshot_appended(source.clone(), &mut draft)
                .unwrap(),
        );
        store.finish_dependencies(&next, Ok(deeper.clone()));
        assert_eq!(depth(&store), 1);
        let original = store
            .active_prediction()
            .unwrap()
            .dependencies
            .graph
            .clone()
            .unwrap();
        let chosen = InputIndex {
            node: 1,
            operation: 0,
            edge: 0,
        };
        let path = trace_input(crate::playback(), &session, &original, chosen, || false).unwrap();
        let state = &mut store.prediction.as_mut().unwrap().dependencies;
        state.selected = 1;
        state.publish(Ok(path));
        assert_eq!(state.selected, 2);
        assert!(state.graph.as_ref().unwrap().focused);
        state.restore();
        assert_eq!(state.selected, 1);
        assert!(Arc::ptr_eq(state.graph.as_ref().unwrap(), &original));
        let damaged = pending(&mut store);
        draft.frames[3].is_corrupted = true;
        builder.reset_diagnostics();
        store.engine.active_tab_mut().session =
            Arc::new(builder.snapshot_appended(source, &mut draft).unwrap());
        store.finish_dependencies(&damaged, Ok(deeper));
        assert!(store.prediction.is_none());
        assert!(damaged.load(Ordering::Relaxed));
    }

    #[test]
    fn a_stopped_or_replaced_prediction_never_reappears_on_return() {
        let bytes = include_bytes!("../../../../decode/tests/translation.h265");
        let source = ByteSource::from_bytes("translation.h265", bytes.as_slice().into());
        let mut draft = ingest::annexb::ingest_annexb(&source, true).unwrap();
        let mut builder = SessionBuilder::new(
            analyzer_inputs::formats::HEVC_ANNEX_B,
            SessionOrigin::LiveTransport,
        );
        let session = builder
            .snapshot_appended(source.clone(), &mut draft)
            .unwrap();
        let mut store =
            EngineStore::new(vec![("live".into(), None, PreparedSession::new(session))]);
        let select = |id| AppCommand::SelectAnchor(EntityAnchor::Frame(FrameId(id)));
        store.engine.reduce(select(4));
        begin(&mut store);
        assert_eq!(store.change_probe(Some((32, 32))), None);
        assert!(store.active_prediction().is_some());
        assert_eq!(store.change_probe(Some((33, 32))), None);
        assert!(store.prediction_busy() && store.active_prediction().is_none());
        assert_eq!(store.change_probe(Some((34, 32))), None);
        store.finish_prediction(Err("Cancelled".into()));
        assert!(store.prediction.is_none());
        assert_eq!(store.change_probe(Some((34, 32))), Some((34, 32)));
        begin(&mut store);
        store.finish_prediction(Err("Unavailable".into()));
        assert_eq!(store.change_probe(Some((32, 32))), None);
        assert!(store.active_prediction().is_some());
        assert_eq!(store.change_probe(None), None);
        assert!(store.prediction.is_none());
        begin(&mut store);
        store.engine.reduce(select(3));
        assert!(store.active_prediction_mut().is_none());
        store.reconcile_prediction();
        store.engine.reduce(select(4));
        store.finish_prediction(Err("Late".into()));
        assert!(store.prediction.is_none());
        begin(&mut store);
        store.engine.active_tab_mut().session = Arc::new(
            builder
                .snapshot_appended(source.clone(), &mut draft)
                .unwrap(),
        );
        store.reconcile_prediction();
        assert!(store.active_prediction().is_some());
        draft.frames[3].is_corrupted = true;
        builder.reset_diagnostics();
        store.engine.active_tab_mut().session =
            Arc::new(builder.snapshot_appended(source, &mut draft).unwrap());
        store.finish_prediction(Err("Invalidated".into()));
        assert!(store.prediction.is_none());
    }
}
