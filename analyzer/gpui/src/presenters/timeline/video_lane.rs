use analyzer_app::{AppCommand, TimelineAxisMode};
use analyzer_core::EntityAnchor;
use gpui::{
    AnyElement, InteractiveElement, IntoElement, ParentElement, StatefulInteractiveElement as _,
    Styled, Window, div, prelude::FluentBuilder, px,
};

use crate::{
    presenters::{
        style::StyleTarget,
        timeline::{TimelineLaneContext, TimelineLanePresenter},
    },
    slots::LaneHeightSpec,
    theme::colors,
};

pub struct VideoBarsLane;

impl TimelineLanePresenter for VideoBarsLane {
    fn key(&self) -> &'static str {
        "video_bars"
    }

    fn height(&self) -> LaneHeightSpec {
        LaneHeightSpec::Flex { min: px(42.) }
    }

    fn is_visible(&self, _ctx: &TimelineLaneContext<'_>) -> bool {
        true
    }

    fn render(&self, ctx: &TimelineLaneContext<'_>, _window: &mut Window) -> AnyElement {
        let tl = &ctx.tab.timeline_model;
        let max_video = tl.max_video_bytes.max(1);
        let style = ctx.style;

        let bars: Vec<_> = tl
            .video_lane
            .iter()
            .enumerate()
            .map(|(v_idx, item)| {
                let is_selected = ctx.tab.selected_frame == Some(item.frame_id);
                let in_mark = ctx
                    .mark_range
                    .is_some_and(|(s, e)| item.index >= s && item.index <= e);
                let ratio = (item.byte_len as f32 / max_video as f32).clamp(0.18, 1.0);
                let bar_h = px(10.0 + ratio * 34.0);
                let flex_grow = match ctx.tab.timeline_axis {
                    TimelineAxisMode::IndexUniform => 1.0f32,
                    TimelineAxisMode::TimeProportional => {
                        (item.duration_ms as f32 / ctx.avg_video_dur).clamp(0.35, 3.5)
                    }
                };
                let bar_color = style
                    .resolve(&StyleTarget::Frame {
                        kind: item.kind,
                        is_corrupted: item.has_issue || item.is_corrupted,
                        is_propagated: item.is_error_propagated,
                    })
                    .accent;
                let fid = item.frame_id;
                let svc_sel = ctx.services.clone();

                div()
                    .id(("tl-bar", v_idx))
                    .h_full()
                    .min_w(px(3.))
                    .flex_col()
                    .justify_end()
                    .cursor_pointer()
                    .bg(if in_mark {
                        colors::accent_blue_dim()
                    } else {
                        colors::bg_surface()
                    })
                    .map(|mut el| {
                        el.style().flex_grow = Some(flex_grow);
                        el.style().flex_shrink = Some(1.0);
                        el.style().flex_basis = Some(px(0.).into());
                        el.style().display = Some(gpui::Display::Flex);
                        el
                    })
                    .on_click(move |_ev, window, cx| {
                        svc_sel.dispatch(
                            AppCommand::SelectAnchor(EntityAnchor::Frame(fid)),
                            Some(window),
                            cx,
                        );
                    })
                    .child(
                        div()
                            .w_full()
                            .h(bar_h)
                            .rounded_t(px(2.))
                            .bg(bar_color)
                            .when(is_selected, |el| {
                                el.border_1().border_color(colors::text_primary())
                            }),
                    )
            })
            .collect();

        div()
            .size_full()
            .flex()
            .items_end()
            .gap(px(2.))
            .children(bars)
            .into_any_element()
    }
}
