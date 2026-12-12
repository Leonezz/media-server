pub mod unified_canvas_lane;

pub use unified_canvas_lane::{UnifiedCanvasLane, filtered_timeline_items};

use analyzer_app::SessionState;
use gpui::{AnyElement, App, Window};

use crate::{
    presenters::style::VisualStyleResolver,
    slots::LaneHeightSpec,
    stores::{AppServices, EngineStore, ViewportStore},
};

/// Shared read-only context supplied to every registered Zone 1 [`TimelineLanePresenter`].
pub struct TimelineLaneContext<'a> {
    pub services: &'a AppServices,
    pub engine_store: &'a EngineStore,
    pub tab: &'a SessionState,
    pub viewport: &'a ViewportStore,
    pub style: &'a VisualStyleResolver,
    pub mark_range: Option<(usize, usize)>,
}

/// Extensible Zone 1 Timeline lane rendered inside [`crate::slots::LaneSlot`].
pub trait TimelineLanePresenter: Send + Sync {
    #[allow(dead_code)]
    fn key(&self) -> &'static str;
    fn height(&self) -> LaneHeightSpec;
    fn top_divider(&self) -> bool {
        false
    }
    fn is_visible(&self, ctx: &TimelineLaneContext<'_>) -> bool;
    fn render(&self, ctx: &TimelineLaneContext<'_>, window: &mut Window, cx: &App) -> AnyElement;
}
