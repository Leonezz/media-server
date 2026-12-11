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

    let mark_range = tab.normalized_mark_range();
    let frame_count = tab.session.frames.len();
    let avg_delta = if frame_count > 1 {
        let first_dts = tab.session.frames.first().map(|f| f.dts_ms).unwrap_or(0);
        let last_dts = tab.session.frames.last().map(|f| f.dts_ms).unwrap_or(0);
        ((last_dts - first_dts).max(1) as f32 / (frame_count - 1) as f32).max(1.0)
    } else {
        33.0
    };

    div()
        .w_full()
        .h(px(130.))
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
                        )))
                        .when_some(mark_range, |el, (s, e)| {
                            el.child(
                                div()
                                    .px_1()
                                    .rounded_sm()
                                    .bg(colors::accent_blue_dim())
                                    .text_color(colors::accent_blue())
                                    .child(format!("[I:#{s} .. O:#{e}]")),
                            )
                        }),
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
                        .child(tl_btn(
                            "In (I)",
                            "tl-mark-in",
                            cx.listener(|this, _ev, _w, cx| {
                                this.active_tab_mut().set_mark_in();
                                cx.notify();
                            }),
                        ))
                        .child(tl_btn(
                            "Out (O)",
                            "tl-mark-out",
                            cx.listener(|this, _ev, _w, cx| {
                                this.active_tab_mut().set_mark_out();
                                cx.notify();
                            }),
                        ))
                        .when(tab.mark_in.is_some() || tab.mark_out.is_some(), |el| {
                            el.child(tl_btn(
                                "Clear",
                                "tl-mark-clr",
                                cx.listener(|this, _ev, _w, cx| {
                                    this.active_tab_mut().clear_marks();
                                    cx.notify();
                                }),
                            ))
                        })
                        .child(tl_btn(
                            "Export Slice",
                            "tl-export-slice",
                            cx.listener(|this, _ev, _w, cx| {
                                this.prompt_export_slice(cx);
                            }),
                        ))
                        .child(tl_btn(
                            "Doctor Report",
                            "tl-export-doc",
                            cx.listener(|this, _ev, _w, cx| {
                                this.prompt_export_report(cx);
                            }),
                        ))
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
        // Frame bars + Error propagation band + [I..=O] range overlay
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
                            let in_mark = mark_range.is_some_and(|(s, e)| idx >= s && idx <= e);
                            let ratio =
                                (frame.byte_range.len() as f32 / max_size as f32).clamp(0.18, 1.0);
                            let bar_h = px(12.0 + ratio * 38.0);
                            let flex_grow = match tab.timeline_axis {
                                TimelineAxisMode::IndexUniform => 1.0f32,
                                TimelineAxisMode::TimeProportional => {
                                    let next_dts = tab
                                        .session
                                        .frames
                                        .get(idx + 1)
                                        .map(|f| f.dts_ms)
                                        .unwrap_or(frame.dts_ms + avg_delta as i64);
                                    let dt = (next_dts - frame.dts_ms).max(1) as f32;
                                    (dt / avg_delta).clamp(0.35, 3.5)
                                }
                            };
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
                // Error propagation + selected cursor + [I..=O] indicator band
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
                            let in_mark = mark_range.is_some_and(|(s, e)| idx >= s && idx <= e);
                            let flex_grow = match tab.timeline_axis {
                                TimelineAxisMode::IndexUniform => 1.0f32,
                                TimelineAxisMode::TimeProportional => {
                                    let next_dts = tab
                                        .session
                                        .frames
                                        .get(idx + 1)
                                        .map(|f| f.dts_ms)
                                        .unwrap_or(frame.dts_ms + avg_delta as i64);
                                    let dt = (next_dts - frame.dts_ms).max(1) as f32;
                                    (dt / avg_delta).clamp(0.35, 3.5)
                                }
                            };
                            let band_color = if frame.is_corrupted {
                                colors::error_crimson()
                            } else if frame.is_error_propagated {
                                colors::warn_amber()
                            } else if is_selected {
                                colors::text_primary()
                            } else if in_mark {
                                colors::accent_blue()
                            } else {
                                colors::bg_elevated()
                            };
                            div()
                                .id(("tl-band", idx))
                                .min_w(px(3.))
                                .h(if is_selected { px(7.) } else { px(4.) })
                                .rounded_sm()
                                .bg(band_color)
                                .map(|mut el| {
                                    el.style().flex_grow = Some(flex_grow);
                                    el.style().flex_shrink = Some(1.0);
                                    el.style().flex_basis = Some(px(0.).into());
                                    el
                                })
                        })),
                ),
        )
}

fn tl_btn(
    label: &'static str,
    id: &'static str,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .px_2()
        .py(px(2.))
        .rounded_sm()
        .bg(colors::bg_elevated())
        .border_1()
        .border_color(colors::border())
        .text_color(colors::text_secondary())
        .cursor_pointer()
        .on_click(on_click)
        .child(label)
}

fn legend_pill(label: &'static str, color: gpui::Hsla) -> impl IntoElement {
    div()
        .flex()
        .items_center()
        .gap_1()
        .child(div().w(px(8.)).h(px(8.)).rounded_sm().bg(color))
        .child(div().text_color(colors::text_muted()).child(label))
}
