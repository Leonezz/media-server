use analyzer_app::{AppCommand, TimelineAxisMode};
use gpui::{
    Context, IntoElement, ParentElement, Render, Styled, Subscription, Window, div,
    prelude::FluentBuilder, px,
};
use gpui_kit::component::{
    Sizable as _,
    button::{Button, ButtonVariants as _},
};

use crate::{
    components::StatusBadge,
    presenters::{PresenterRegistry, TimelineLaneContext},
    slots::LaneSlot,
    stores::AppServices,
    theme::colors,
};

pub struct TimelinePanel {
    services: AppServices,
    _subscriptions: Vec<Subscription>,
}

impl TimelinePanel {
    pub fn new(services: AppServices, cx: &mut Context<Self>) -> Self {
        let sub = cx.observe(&services.engine, |_, _, cx| cx.notify());
        Self {
            services,
            _subscriptions: vec![sub],
        }
    }
}

fn legend_pill(label: &'static str, color: gpui::Hsla) -> impl IntoElement {
    div()
        .flex()
        .items_center()
        .gap_1()
        .child(div().w(px(8.)).h(px(8.)).rounded_sm().bg(color))
        .child(div().text_color(colors::text_muted()).child(label))
}

impl Render for TimelinePanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (next_axis, axis_label, mark_range, has_marks, summary_txt, avg_video_dur) = {
            let store = self.services.engine.read(cx);
            let tab = store.active_tab();
            let tl = &tab.timeline_model;
            let next_axis = match tab.timeline_axis {
                TimelineAxisMode::TimeProportional => TimelineAxisMode::IndexUniform,
                TimelineAxisMode::IndexUniform => TimelineAxisMode::TimeProportional,
            };
            let axis_label = match tab.timeline_axis {
                TimelineAxisMode::TimeProportional => "Time-Scaled",
                TimelineAxisMode::IndexUniform => "Frame-Uniform",
            };
            let mark_range = tab.normalized_mark_range();
            let has_marks = tab.mark_in.is_some() || tab.mark_out.is_some();
            let summary_txt = format!(
                "{} frames (V:{} A:{}) · {} ms · {} B",
                tab.session.summary.frame_count,
                tl.video_lane.len(),
                tl.audio_lane.len(),
                tab.session.summary.duration_ms,
                tab.session.summary.total_bytes
            );
            let avg_video_dur = if !tl.video_lane.is_empty() {
                let total_d: i64 = tl.video_lane.iter().map(|v| v.duration_ms).sum();
                ((total_d as f32) / tl.video_lane.len() as f32).max(1.0)
            } else {
                33.0
            };
            (
                next_axis,
                axis_label,
                mark_range,
                has_marks,
                summary_txt,
                avg_video_dur,
            )
        };

        let rendered_lanes: Vec<_> = {
            let store = self.services.engine.read(cx);
            let tab = store.active_tab();
            let reg = cx.global::<PresenterRegistry>();
            let ctx = TimelineLaneContext {
                services: &self.services,
                tab,
                style: &reg.style,
                avg_video_dur,
                mark_range,
            };
            reg.timeline_lanes()
                .into_iter()
                .filter(|lane| lane.is_visible(&ctx))
                .map(|lane| {
                    LaneSlot::new(lane.height(), lane.render(&ctx, window))
                        .top_divider(lane.top_divider())
                })
                .collect()
        };

        let svc_in = self.services.clone();
        let svc_out = self.services.clone();
        let svc_clr = self.services.clone();
        let svc_slice = self.services.clone();
        let svc_doc = self.services.clone();
        let svc_axis = self.services.clone();

        div()
            .w_full()
            .h(px(148.))
            .bg(colors::bg_panel())
            .border_b_1()
            .border_color(colors::border())
            .flex()
            .flex_col()
            .px_3()
            .py_1()
            .gap_1()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .text_xs()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(
                                div()
                                    .text_color(colors::text_secondary())
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .child("ZONE 1 · MULTI-LANE TIMELINE"),
                            )
                            .child(div().text_color(colors::text_muted()).child(summary_txt))
                            .when_some(mark_range, |el, (s, e)| {
                                el.child(StatusBadge::new(format!("[I:#{s} .. O:#{e}]")).accent())
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .child(legend_pill("IDR", colors::keyframe_indigo()))
                            .child(legend_pill("P/B", colors::delta_slate()))
                            .child(legend_pill("AUD", colors::audio_emerald()))
                            .child(legend_pill("ERR", colors::error_crimson()))
                            .child(legend_pill("PROP", colors::warn_amber()))
                            .child(
                                Button::new("tl-mark-in")
                                    .label("In (I)")
                                    .xsmall()
                                    .outline()
                                    .on_click(move |_ev, window, cx| {
                                        svc_in.dispatch(AppCommand::MarkIn, Some(window), cx);
                                    }),
                            )
                            .child(
                                Button::new("tl-mark-out")
                                    .label("Out (O)")
                                    .xsmall()
                                    .outline()
                                    .on_click(move |_ev, window, cx| {
                                        svc_out.dispatch(AppCommand::MarkOut, Some(window), cx);
                                    }),
                            )
                            .when(has_marks, |el| {
                                el.child(
                                    Button::new("tl-mark-clr")
                                        .label("Clear")
                                        .xsmall()
                                        .ghost()
                                        .on_click(move |_ev, window, cx| {
                                            svc_clr.dispatch(
                                                AppCommand::ClearMarks,
                                                Some(window),
                                                cx,
                                            );
                                        }),
                                )
                            })
                            .child(
                                Button::new("tl-export-slice")
                                    .label("Export Slice")
                                    .xsmall()
                                    .outline()
                                    .on_click(move |_ev, window, cx| {
                                        svc_slice.dispatch(
                                            AppCommand::RequestExportSlice,
                                            Some(window),
                                            cx,
                                        );
                                    }),
                            )
                            .child(
                                Button::new("tl-export-doc")
                                    .label("Doctor Report")
                                    .xsmall()
                                    .outline()
                                    .on_click(move |_ev, window, cx| {
                                        svc_doc.dispatch(
                                            AppCommand::RequestExportReport,
                                            Some(window),
                                            cx,
                                        );
                                    }),
                            )
                            .child(
                                Button::new("timeline-axis-toggle")
                                    .label(format!("Axis: {axis_label}"))
                                    .xsmall()
                                    .outline()
                                    .on_click(move |_ev, window, cx| {
                                        svc_axis.dispatch(
                                            AppCommand::SetTimelineAxis(next_axis),
                                            Some(window),
                                            cx,
                                        );
                                    }),
                            ),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .w_full()
                    .bg(colors::bg_surface())
                    .border_1()
                    .border_color(colors::border())
                    .rounded_sm()
                    .px_2()
                    .py_1()
                    .flex()
                    .flex_col()
                    .justify_between()
                    .gap(px(3.))
                    .children(rendered_lanes),
            )
    }
}
