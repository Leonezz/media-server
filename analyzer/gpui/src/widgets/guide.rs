//! Mounted only when Guide is on. Pointer motion and animation leave the
//! explanatory text alone. Only a selection or overlay change matters.
use analyzer_app::{AnalysisView, ContextGuide, SyncMode, tr};
use analyzer_decode::DecodeState;
use gpui::{Context, IntoElement, Render, Subscription, Window, div};

use crate::{
    components::guide_note,
    stores::{AppServices, EngineStore, engine_store::TracePage, viewport::BlockOverlay},
};

pub(crate) struct GuideStrip {
    services: AppServices,
    overlay: BlockOverlay,
    _subscriptions: [Subscription; 2],
}

impl GuideStrip {
    pub fn new(services: AppServices, cx: &mut Context<Self>) -> Self {
        let overlay = services.viewport.read(cx).video.blocks;
        let engine = cx.observe(&services.engine, |_, _, cx| cx.notify());
        let viewport = cx.observe(&services.viewport, |this, state, cx| {
            let overlay = state.read(cx).video.blocks;
            if overlay != this.overlay {
                this.overlay = overlay;
                cx.notify();
            }
        });
        Self {
            services,
            overlay,
            _subscriptions: [engine, viewport],
        }
    }

    fn guide(&self, store: &EngineStore) -> Option<ContextGuide> {
        let tab = store.engine.try_active_tab()?;
        if matches!(tab.analysis_view, AnalysisView::Audio | AnalysisView::Video)
            && !tab.media_gap()
        {
            if store.engine.secondary_tab().is_some() {
                let link = store.engine.sync_link;
                let mode = if link.locked {
                    link.mode
                } else {
                    SyncMode::Off
                };
                return Some(comparison(mode));
            }
            if tab.analysis_view == AnalysisView::Video {
                if let Some(trace) = store.active_prediction() {
                    return Some(trace_note(trace.page));
                }
                if tab.video_focus.comparison.is_none()
                    && tab.video_focus.graph.is_none()
                    && store
                        .active_decode_state()
                        .and_then(DecodeState::frame)
                        .is_some_and(|f| f.blocks.is_some())
                    && let Some(note) = overlay_note(self.overlay)
                {
                    return Some(note);
                }
            }
        }
        Some(tab.context_guide())
    }
}

impl Render for GuideStrip {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(note) = self.guide(self.services.engine.read(cx)) else {
            return div().into_any_element();
        };
        guide_note(note.title, note.body).into_any_element()
    }
}

fn note(title: &'static str, body: &'static str) -> ContextGuide {
    ContextGuide {
        title,
        body: body.into(),
    }
}

fn comparison(mode: SyncMode) -> ContextGuide {
    match mode {
        SyncMode::Off => note(tr!(help_independent), tr!(help_independent_hint)),
        SyncMode::Pts => note(tr!(help_pts), tr!(help_pts_hint)),
        SyncMode::Dts => note(tr!(help_dts), tr!(help_dts_hint)),
        SyncMode::ArrivalUs => note(tr!(help_arrival), tr!(help_arrival_hint)),
        SyncMode::FrameIndex => note(tr!(help_number), tr!(help_number_hint)),
    }
}

fn overlay_note(mode: BlockOverlay) -> Option<ContextGuide> {
    Some(match mode {
        BlockOverlay::Off => return None,
        BlockOverlay::Motion => note(tr!(help_motion), tr!(help_motion_hint)),
        BlockOverlay::Grid => note(tr!(help_blocks), tr!(help_blocks_hint)),
        BlockOverlay::Qp => note(tr!(help_qp), tr!(help_qp_hint)),
        BlockOverlay::References => note(tr!(video_lists), tr!(help_lists)),
        BlockOverlay::Prediction => note(tr!(pixel_prediction), tr!(help_prediction)),
    })
}

fn trace_note(page: TracePage) -> ContextGuide {
    match page {
        TracePage::Prediction => note(tr!(video_prediction), tr!(help_coordinates)),
        TracePage::Reconstruction => note(tr!(help_reconstruction), tr!(help_reconstruction_hint)),
        TracePage::Filters => note(tr!(prediction_filters), tr!(help_filters)),
        TracePage::Dependencies => note(tr!(help_dependencies), tr!(help_dependencies_hint)),
    }
}
