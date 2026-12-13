//! One opt-in decision trace, bounded to a single displayed frame and point.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use analyzer_app::{ReconstructionSelection, SessionState};
use analyzer_core::{SourceId, prediction::PredictionTrace};
use analyzer_decode::DecodeState;
use analyzer_runtime::decode::DecodeKey;
use gpui::Context;

use super::{EngineStore, matches_target};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum TracePage {
    Prediction,
    Reconstruction,
    Filters,
}

pub(crate) struct PredictionView {
    key: DecodeKey,
    source: SourceId,
    revision: u64,
    stop: Arc<AtomicBool>,
    pub point: (u32, u32),
    pub result: Option<Result<PredictionTrace, String>>,
    pub page: TracePage,
    pub selection: ReconstructionSelection,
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
        }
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
        self.stop.store(true, Ordering::Relaxed);
    }
}

impl EngineStore {
    pub(crate) fn active_prediction(&self) -> Option<&PredictionView> {
        self.prediction
            .as_ref()
            .filter(|v| v.current(self.active_tab()))
    }

    pub(crate) fn prediction_busy(&self) -> bool {
        self.prediction.as_ref().is_some_and(|v| v.result.is_none())
    }

    /// All three pages inspect one immutable replay. Keep the plane and
    /// independent matrix cursors across page switches.
    pub(crate) fn update_trace_view(
        &mut self,
        cx: &mut Context<Self>,
        update: impl FnOnce(&mut TracePage, &mut ReconstructionSelection),
    ) {
        if let Some(view) = self.prediction.as_mut()
            && matches!(view.result, Some(Ok(_)))
            && !view.stop.load(Ordering::Relaxed)
        {
            update(&mut view.page, &mut view.selection);
            cx.notify();
        }
    }

    fn cancel_prediction(&mut self) {
        if let Some(view) = self.prediction.as_ref() {
            view.stop.store(true, Ordering::Relaxed);
            // A running request retains its slot until the worker acknowledges
            // cancellation, preventing repeated clicks from spawning replays.
            if view.result.is_some() {
                self.prediction = None;
            }
        }
    }

    pub(super) fn reconcile_prediction(&mut self) {
        if self.engine.secondary_tab().is_some() || self.active_prediction().is_none() {
            self.cancel_prediction();
        }
    }

    pub(crate) fn close_prediction(&mut self, cx: &mut Context<Self>) {
        self.cancel_prediction();
        cx.notify();
    }

    fn finish_prediction(&mut self, result: Result<PredictionTrace, String>) {
        let Some(mut view) = self.prediction.take() else {
            return;
        };
        if view.current(self.active_tab())
            && self.engine.secondary_tab().is_none()
            && result
                .as_ref()
                .ok()
                .is_none_or(|trace| trace.frame == view.key.frame_id && trace.visible == view.point)
        {
            view.result = Some(result);
            self.prediction = Some(view);
        }
    }

    pub(crate) fn start_prediction(&mut self, point: (u32, u32), cx: &mut Context<Self>) {
        let tab = self.active_tab();
        if self.prediction.is_some() || self.engine.secondary_tab().is_some() {
            return;
        }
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
        let view = PredictionView::new(tab, frame.key, point);
        let stop = view.stop.clone();
        let picture = frame.picture.clone();
        let session = tab.session.clone();
        self.prediction = Some(view);
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    picture.trace_prediction(&session, point, || stop.load(Ordering::Relaxed))
                })
                .await;
            let _ = this.update(cx, |store, cx| {
                store.finish_prediction(result);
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
    use analyzer_core::{
        ByteSource, EntityAnchor, FrameId, InputFormat, SessionBuilder, SessionOrigin, ingest,
    };
    use analyzer_decode::ChannelView;
    use analyzer_runtime::decode::DecodeMode;

    use super::*;

    #[test]
    fn a_stopped_or_replaced_prediction_never_reappears_on_return() {
        let bytes = include_bytes!("../../../../decode/tests/translation.h265");
        let source = ByteSource::from_bytes("translation.h265", bytes.as_slice().into());
        let mut draft = ingest::annexb::ingest_annexb(&source, true).unwrap();
        let mut builder =
            SessionBuilder::new(InputFormat::AnnexBHevc, SessionOrigin::LiveTransport);
        let session = builder.snapshot_appended(source.clone(), &mut draft);
        let mut store =
            EngineStore::new(vec![("live".into(), None, PreparedSession::new(session))]);
        let select = |id| AppCommand::SelectAnchor(EntityAnchor::Frame(FrameId(id)));
        store.engine.reduce(select(4));
        let begin = |store: &mut EngineStore| {
            let tab = store.active_tab();
            let key = DecodeKey {
                session_id: tab.id,
                frame_id: FrameId(4),
                decode_gen: tab.decode_gen,
                mode: DecodeMode::Video(ChannelView::Rgb),
            };
            store.prediction = Some(PredictionView::new(tab, key, (32, 32)));
        };
        begin(&mut store);
        store.cancel_prediction();
        assert!(store.prediction_busy() && store.active_prediction().is_none());
        store.finish_prediction(Err("Cancelled".into()));
        assert!(store.prediction.is_none());
        begin(&mut store);
        store.engine.reduce(select(3));
        store.reconcile_prediction();
        store.engine.reduce(select(4));
        store.finish_prediction(Err("Late".into()));
        assert!(store.prediction.is_none());
        begin(&mut store);
        store.engine.active_tab_mut().session =
            Arc::new(builder.snapshot_appended(source.clone(), &mut draft));
        store.reconcile_prediction();
        assert!(store.active_prediction().is_some());
        draft.frames[3].is_corrupted = true;
        builder.reset_diagnostics();
        store.engine.active_tab_mut().session =
            Arc::new(builder.snapshot_appended(source, &mut draft));
        store.finish_prediction(Err("Invalidated".into()));
        assert!(store.prediction.is_none());
    }
}
