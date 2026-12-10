use analyzer_core::FrameKind;
use gpui::{
    Context, InteractiveElement, IntoElement, ParentElement, StatefulInteractiveElement, Styled,
    Window, div, prelude::FluentBuilder, px,
};

use crate::{
    state::{SessionTab, TimelineAxisMode},
    theme::colors,
    views::workbench::AnalyzerWorkbench,
};

pub fn render_timeline_zone(
    tab: &SessionTab,
    _window: &mut Window,
    cx: &mut Context<AnalyzerWorkbench>,
) -> impl IntoElement + use<> {
    let max_size = tab
        .session
        .frames
        .iter()
        .map(|f| f.byte_range.len())
        .max()
        .unwrap_or(1)
        .max(1);

    let axis_label = match tab.timeline_axis {
        TimelineAxisMode::TimeProportional => "Time-Scaled",
        TimelineAxisMode::IndexUniform => "Frame-Uniform",
    };

    div()
        .w_full()
        .h(px(124.))
        .bg(colors::bg_panel())
        .border_b_1()
        .border_color(colors::border())
        .flex()
        .flex_col()
        .px_3()
        .py_1()
        .gap_1()
        // Header strip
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
                                .child("ZONE 1 · TIMELINE & GOP STRIP"),
                        )
                        .child(div().text_color(colors::text_muted()).child(format!(
                            "{} frames · {} ms · {} B",
                            tab.session.summary.frame_count,
                            tab.session.summary.duration_ms,
                            tab.session.summary.total_bytes
                        ))),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(legend_pill("IDR", colors::keyframe_indigo()))
                        .child(legend_pill("P/B", colors::delta_slate()))
                        .child(legend_pill("AUD", colors::audio_emerald()))
                        .child(legend_pill("ERR", colors::error_crimson()))
                        .child(legend_pill("PROP", colors::warn_amber()))
                        .child(
                            div()
                                .id("timeline-axis-toggle")
                                .px_2()
                                .py(px(2.))
                                .rounded_sm()
                                .bg(colors::bg_elevated())
                                .border_1()
                                .border_color(colors::border_bright())
                                .text_color(colors::text_primary())
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _ev, _window, cx| {
                                    let tab = this.active_tab_mut();
                                    tab.timeline_axis = match tab.timeline_axis {
                                        TimelineAxisMode::IndexUniform => {
                                            TimelineAxisMode::TimeProportional
                                        }
                                        TimelineAxisMode::TimeProportional => {
                                            TimelineAxisMode::IndexUniform
                                        }
                                    };
                                    cx.notify();
                                }))
                                .child(format!("Axis: {axis_label}")),
                        ),
                ),
        )
        // Frame bars + Error propagation band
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
                // Upper GOP bars
                .child(
                    div()
                        .flex_1()
                        .w_full()
                        .flex()
                        .items_end()
                        .gap(px(2.))
                        .children(tab.session.frames.iter().enumerate().map(|(idx, frame)| {
                            let is_selected = tab.selected_frame == Some(frame.id);
                            let ratio =
                                (frame.byte_range.len() as f32 / max_size as f32).clamp(0.18, 1.0);
                            let bar_h = px(12.0 + ratio * 38.0);
                            let bar_color = if frame.is_corrupted
                                || !tab.session.issues_for_frame(frame.id).is_empty()
                            {
                                colors::error_crimson()
                            } else if frame.is_error_propagated {
                                colors::warn_amber()
                            } else {
                                match frame.kind {
                                    FrameKind::VideoKey => colors::keyframe_indigo(),
                                    FrameKind::VideoDelta => colors::delta_slate(),
                                    FrameKind::Audio => colors::audio_emerald(),
                                    FrameKind::Config => colors::config_cyan(),
                                    FrameKind::Script | FrameKind::Signaling => {
                                        colors::text_muted()
                                    }
                                }
                            };
                            let fid = frame.id;
                            div()
                                .id(("tl-bar", idx))
                                .flex_1()
                                .h_full()
                                .flex()
                                .flex_col()
                                .justify_end()
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _ev, window, cx| {
                                    this.active_tab_mut().select_frame(fid, window);
                                    cx.notify();
                                }))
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
                        })),
                )
                // Error propagation + selected cursor indicator band
                .child(
                    div()
                        .h(px(12.))
                        .w_full()
                        .mt_1()
                        .flex()
                        .items_center()
                        .gap(px(2.))
                        .children(tab.session.frames.iter().enumerate().map(|(idx, frame)| {
                            let is_selected = tab.selected_frame == Some(frame.id);
                            let band_color = if frame.is_corrupted {
                                colors::error_crimson()
                            } else if frame.is_error_propagated {
                                colors::warn_amber()
                            } else if is_selected {
                                colors::accent_blue()
                            } else {
                                colors::bg_elevated()
                            };
                            div()
                                .id(("tl-band", idx))
                                .flex_1()
                                .h(if is_selected { px(7.) } else { px(4.) })
                                .rounded_sm()
                                .bg(band_color)
                        })),
                ),
        )
}

fn legend_pill(label: &'static str, color: gpui::Hsla) -> impl IntoElement + use<> {
    div()
        .flex()
        .items_center()
        .gap_1()
        .child(div().w(px(8.)).h(px(8.)).rounded_sm().bg(color))
        .child(div().text_color(colors::text_muted()).child(label))
}
