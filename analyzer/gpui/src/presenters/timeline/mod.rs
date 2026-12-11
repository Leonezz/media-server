pub mod audio_lane;
pub mod band_lane;
pub mod event_lane;
pub mod video_lane;

pub use audio_lane::AudioPulsesLane;
pub use band_lane::StatusBandLane;
pub use event_lane::EventPinsLane;
pub use video_lane::VideoBarsLane;

use analyzer_app::SessionState;
use gpui::{AnyElement, Window};

use crate::{presenters::style::VisualStyleResolver, slots::LaneHeightSpec, stores::AppServices};

/// Shared read-only context supplied to every registered Zone 1 [`TimelineLanePresenter`].
pub struct TimelineLaneContext<'a> {
    pub services: &'a AppServices,
    pub tab: &'a SessionState,
    pub style: &'a VisualStyleResolver,
    pub avg_video_dur: f32,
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
    fn render(&self, ctx: &TimelineLaneContext<'_>, window: &mut Window) -> AnyElement;
}
