//! Mounted only when Guide is on. Pointer motion and animation leave the
//! explanatory text alone. Only a selection or overlay change matters.
use analyzer_app::{AnalysisView, ContextGuide, SyncMode};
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
        SyncMode::Off => note(
            "Independent positions",
            "Each tab keeps its own selection. Choose a shared clock to match B to A as you step through records.",
        ),
        SyncMode::Pts => note(
            "Compare presentation times",
            "B shows the nearest presentation timestamp for the same media type. A positive B − A means the matched record starts later in B.",
        ),
        SyncMode::Dts => note(
            "Compare decode times",
            "B follows the nearest decode timestamp of the same media type. Reordering can put these pictures at different display times.",
        ),
        SyncMode::ArrivalUs => note(
            "Compare packet arrivals",
            "B follows the nearest recorded arrival on the receiver clock. The difference is between matched packets, including individual fragments.",
        ),
        SyncMode::FrameIndex => note(
            "Compare record numbers",
            "Match the same record number in each source, stopping at the last record in B. Equal record numbers can represent different times or tracks.",
        ),
    }
}

fn overlay_note(mode: BlockOverlay) -> Option<ContextGuide> {
    Some(match mode {
        BlockOverlay::Off => return None,
        BlockOverlay::Grid => note(
            "Coding blocks",
            "Lock a pixel to inspect its block. Zoom in to resolve individual boundaries. The grid overlays the decoded picture without changing its sample values.",
        ),
        BlockOverlay::Qp => note(
            "Quantization parameter",
            "Higher QP generally means coarser quantization. Blue marks lower luma QP and red marks higher values. Lock a pixel for its block’s exact value.",
        ),
        BlockOverlay::References => note(
            "Reference lists",
            "The overlay shows which prediction lists each measured cell uses. L0 and L1 can contribute to the same cell. Open References to identify the source pictures.",
        ),
        BlockOverlay::Prediction => note(
            "Prediction modes",
            "Intra prediction uses neighbors in this picture. Inter prediction uses reference pictures. A skipped block can still contain predicted detail.",
        ),
    })
}

fn trace_note(page: TracePage) -> ContextGuide {
    match page {
        TracePage::Prediction => note(
            "Prediction",
            "Start at the selected sample. Follow the coding decisions and reference coordinates that produced its predictor. Fractional positions require interpolation.",
        ),
        TracePage::Reconstruction => note(
            "Reconstruction",
            "The decoder adds a signed residual to the predictor, then clips to the sample range. Compare the same matrix position at each stage.",
        ),
        TracePage::Filters => note(
            "In-loop filtering",
            "Compare a sample before and after each recorded filter. A filter can consult neighboring samples and still leave the value unchanged.",
        ),
        TracePage::Dependencies => note(
            "Sample dependencies",
            "Each link represents an observed input to a decoding step. A deferred branch is still unexplored. Replay that input to inspect its own sources.",
        ),
    }
}
