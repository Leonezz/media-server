//! Mounted only when Guide is on. Pointer motion and animation leave the
//! explanatory text alone. Only a selection or overlay change matters.
use std::borrow::Cow;

use analyzer_app::{AnalysisView, ContextGuide, SyncMode};
use analyzer_decode::DecodeState;
use gpui::{Context, IntoElement, Render, Subscription, Window, div};
use rust_i18n::t;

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

    pub(crate) fn guide(store: &EngineStore, overlay: BlockOverlay) -> Option<ContextGuide> {
        let tab = store.engine.try_active_tab()?;
        if matches!(tab.analysis_view, AnalysisView::Audio | AnalysisView::Video)
            && !tab.media_gap()
        {
            if tab.analysis_view == AnalysisView::Video && store.active_display_only() {
                return Some(note(
                    t!("preview_display_only"),
                    t!("guide_display_only_help"),
                ));
            }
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
                    && let Some(map) = store
                        .active_decode_state()
                        .and_then(DecodeState::frame)
                        .and_then(|f| f.blocks.as_ref())
                {
                    if map.av2_blocks().is_some() {
                        let hint = match overlay {
                            BlockOverlay::Grid => t!("video_av2_grid_hint"),
                            BlockOverlay::Motion => t!("video_av2_motion_hint"),
                            BlockOverlay::Qp => t!("video_av2_qindex_hint"),
                            BlockOverlay::Prediction => t!("video_av2_prediction_hint"),
                            BlockOverlay::Off | BlockOverlay::References => {
                                t!("video_av2_pin_help")
                            }
                        };
                        return Some(note(t!("guide_pixels"), hint));
                    }
                    if map.motion_grid().is_some()
                        && let Some(note) = overlay_note(overlay)
                    {
                        return Some(note);
                    }
                }
            }
        }
        Some(tab.context_guide())
    }
}

impl Render for GuideStrip {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(note) = Self::guide(self.services.engine.read(cx), self.overlay) else {
            return div().into_any_element();
        };
        guide_note(note.title, note.body).into_any_element()
    }
}

fn note(title: Cow<'static, str>, body: Cow<'static, str>) -> ContextGuide {
    ContextGuide {
        title,
        body: body.into(),
    }
}

fn comparison(mode: SyncMode) -> ContextGuide {
    match mode {
        SyncMode::Off => note(t!("help_independent"), t!("help_independent_hint")),
        SyncMode::Pts => note(t!("help_pts"), t!("help_pts_hint")),
        SyncMode::Dts => note(t!("help_dts"), t!("help_dts_hint")),
        SyncMode::ArrivalUs => note(t!("help_arrival"), t!("help_arrival_hint")),
        SyncMode::FrameIndex => note(t!("help_number"), t!("help_number_hint")),
    }
}

fn overlay_note(mode: BlockOverlay) -> Option<ContextGuide> {
    Some(match mode {
        BlockOverlay::Off => return None,
        BlockOverlay::Motion => note(t!("help_motion"), t!("help_motion_hint")),
        BlockOverlay::Grid => note(t!("help_blocks"), t!("help_blocks_hint")),
        BlockOverlay::Qp => note(t!("help_qp"), t!("help_qp_hint")),
        BlockOverlay::References => note(t!("video_lists"), t!("help_lists")),
        BlockOverlay::Prediction => note(t!("pixel_prediction"), t!("help_prediction")),
    })
}

fn trace_note(page: TracePage) -> ContextGuide {
    match page {
        TracePage::Prediction => note(t!("video_prediction"), t!("help_coordinates")),
        TracePage::Reconstruction => {
            note(t!("help_reconstruction"), t!("help_reconstruction_hint"))
        }
        TracePage::Filters => note(t!("prediction_filters"), t!("help_filters")),
        TracePage::Dependencies => note(t!("help_dependencies"), t!("help_dependencies_hint")),
    }
}
