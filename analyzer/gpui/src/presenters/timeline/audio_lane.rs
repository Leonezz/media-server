use analyzer_app::AppCommand;
use analyzer_core::EntityAnchor;
use gpui::{
    AnyElement, InteractiveElement, IntoElement, ParentElement, StatefulInteractiveElement as _,
    Styled, Window, div, prelude::FluentBuilder, px,
};

use crate::{
    presenters::timeline::{TimelineLaneContext, TimelineLanePresenter},
    slots::LaneHeightSpec,
    theme::colors,
};

pub struct AudioPulsesLane;

impl TimelineLanePresenter for AudioPulsesLane {
    fn key(&self) -> &'static str {
        "audio_pulses"
    }

    fn height(&self) -> LaneHeightSpec {
        LaneHeightSpec::Fixed(px(20.))
    }

    fn top_divider(&self) -> bool {
        true
    }

    fn is_visible(&self, ctx: &TimelineLaneContext<'_>) -> bool {
        !ctx.tab.timeline_model.audio_lane.is_empty()
    }

    fn render(&self, ctx: &TimelineLaneContext<'_>, _window: &mut Window) -> AnyElement {
        let tl = &ctx.tab.timeline_model;
        let max_audio = tl.max_audio_bytes.max(1);

        div()
            .size_full()
            .pt(px(2.))
            .flex()
            .items_center()
            .gap(px(2.))
            .children(tl.audio_lane.iter().enumerate().map(|(a_idx, item)| {
                let is_selected = ctx.tab.selected_frame == Some(item.frame_id);
                let ratio = (item.byte_len as f32 / max_audio as f32).clamp(0.15, 1.0);
                let bar_h = if item.is_dtx {
                    px(2.0)
                } else {
                    px(4.0 + ratio * 16.0)
                };
                let bar_col = if item.is_corrupted {
                    colors::error_crimson()
                } else if item.is_dtx {
                    colors::text_muted()
                } else {
                    colors::audio_emerald()
                };
                let fid = item.frame_id;
                let svc = ctx.services.clone();

                div()
                    .id(("tl-aud", a_idx))
                    .flex_1()
                    .h_full()
                    .min_w(px(3.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .on_click(move |_ev, window, cx| {
                        svc.dispatch(
                            AppCommand::SelectAnchor(EntityAnchor::Frame(fid)),
                            Some(window),
                            cx,
                        );
                    })
                    .child(
                        div()
                            .w_full()
                            .h(bar_h)
                            .rounded_sm()
                            .bg(bar_col)
                            .when(is_selected, |el| {
                                el.border_1().border_color(colors::text_primary())
                            }),
                    )
            }))
            .into_any_element()
    }
}
