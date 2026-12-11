use analyzer_app::TimelineAxisMode;
use gpui::{
    AnyElement, InteractiveElement, IntoElement, ParentElement, Styled, Window, div,
    prelude::FluentBuilder, px,
};

use crate::{
    presenters::timeline::{TimelineLaneContext, TimelineLanePresenter},
    slots::LaneHeightSpec,
    theme::colors,
};

pub struct StatusBandLane;

impl TimelineLanePresenter for StatusBandLane {
    fn key(&self) -> &'static str {
        "status_band"
    }

    fn height(&self) -> LaneHeightSpec {
        LaneHeightSpec::Fixed(px(8.))
    }

    fn is_visible(&self, ctx: &TimelineLaneContext<'_>) -> bool {
        !ctx.tab.timeline_model.video_lane.is_empty()
    }

    fn render(&self, ctx: &TimelineLaneContext<'_>, _window: &mut Window) -> AnyElement {
        let tl = &ctx.tab.timeline_model;

        div()
            .size_full()
            .flex()
            .items_center()
            .gap(px(2.))
            .children(tl.video_lane.iter().enumerate().map(|(v_idx, item)| {
                let is_selected = ctx.tab.selected_frame == Some(item.frame_id);
                let in_mark = ctx
                    .mark_range
                    .is_some_and(|(s, e)| item.index >= s && item.index <= e);
                let flex_grow = match ctx.tab.timeline_axis {
                    TimelineAxisMode::IndexUniform => 1.0f32,
                    TimelineAxisMode::TimeProportional => {
                        (item.duration_ms as f32 / ctx.avg_video_dur).clamp(0.35, 3.5)
                    }
                };
                let band_color = if item.is_corrupted {
                    colors::error_crimson()
                } else if item.is_error_propagated {
                    colors::warn_amber()
                } else if is_selected {
                    colors::text_primary()
                } else if in_mark {
                    colors::accent_blue()
                } else {
                    colors::bg_elevated()
                };

                div()
                    .id(("tl-band", v_idx))
                    .min_w(px(3.))
                    .h(if is_selected { px(6.) } else { px(3.) })
                    .rounded_sm()
                    .bg(band_color)
                    .map(|mut el| {
                        el.style().flex_grow = Some(flex_grow);
                        el.style().flex_shrink = Some(1.0);
                        el.style().flex_basis = Some(px(0.).into());
                        el
                    })
            }))
            .into_any_element()
    }
}
