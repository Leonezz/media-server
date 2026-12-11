use analyzer_core::FrameKind;
use gpui::{
    Context, Entity, InteractiveElement, IntoElement, ParentElement, Render,
    StatefulInteractiveElement as _, Styled, Subscription, Window, div, prelude::FluentBuilder, px,
};
use gpui_kit::component::{
    Sizable as _,
    button::{Button, ButtonVariants as _},
};

use crate::{
    components::StatusBadge,
    state::{TimelineAxisMode, WorkspaceState},
    theme::colors,
};

pub struct TimelinePanel {
    store: Entity<WorkspaceState>,
    _subscriptions: Vec<Subscription>,
}

impl TimelinePanel {
    pub fn new(store: Entity<WorkspaceState>, cx: &mut Context<Self>) -> Self {
        let sub = cx.observe(&store, |_, _, cx| cx.notify());
        Self {
            store,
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
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let store_ref = self.store.read(cx);
        let tab = store_ref.active_tab();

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
        let has_marks = tab.mark_in.is_some() || tab.mark_out.is_some();
        let frame_count = tab.session.frames.len();
        let summary_txt = format!(
            "{} frames · {} ms · {} B",
            tab.session.summary.frame_count,
            tab.session.summary.duration_ms,
            tab.session.summary.total_bytes
        );
        let avg_delta = if frame_count > 1 {
            let first_dts = tab.session.frames.first().map(|f| f.dts_ms).unwrap_or(0);
            let last_dts = tab.session.frames.last().map(|f| f.dts_ms).unwrap_or(0);
            ((last_dts - first_dts).max(1) as f32 / (frame_count - 1) as f32).max(1.0)
        } else {
            33.0
        };

        struct FrameBarInfo {
            idx: usize,
            fid: analyzer_core::FrameId,
            is_selected: bool,
            in_mark: bool,
            bar_h: gpui::Pixels,
            flex_grow: f32,
            bar_color: gpui::Hsla,
            band_color: gpui::Hsla,
        }

        let bars: Vec<FrameBarInfo> = tab
            .session
            .frames
            .iter()
            .enumerate()
            .map(|(idx, frame)| {
                let is_selected = tab.selected_frame == Some(frame.id);
                let in_mark = mark_range.is_some_and(|(s, e)| idx >= s && idx <= e);
                let ratio = (frame.byte_range.len() as f32 / max_size as f32).clamp(0.18, 1.0);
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
                let bar_color =
                    if frame.is_corrupted || !tab.session.issues_for_frame(frame.id).is_empty() {
                        colors::error_crimson()
                    } else if frame.is_error_propagated {
                        colors::warn_amber()
                    } else {
                        match frame.kind {
                            FrameKind::VideoKey => colors::keyframe_indigo(),
                            FrameKind::VideoDelta => colors::delta_slate(),
                            FrameKind::Audio => colors::audio_emerald(),
                            FrameKind::Config => colors::config_cyan(),
                            FrameKind::Script | FrameKind::Signaling => colors::text_muted(),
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
                FrameBarInfo {
                    idx,
                    fid: frame.id,
                    is_selected,
                    in_mark,
                    bar_h,
                    flex_grow,
                    bar_color,
                    band_color,
                }
            })
            .collect();

        let store_in = self.store.clone();
        let store_out = self.store.clone();
        let store_clr = self.store.clone();
        let store_slice = self.store.clone();
        let store_doc = self.store.clone();
        let store_axis = self.store.clone();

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
                                    .on_click(move |_ev, _w, cx| {
                                        store_in.update(cx, |s, cx| {
                                            s.active_tab_mut().set_mark_in();
                                            cx.notify();
                                        });
                                    }),
                            )
                            .child(
                                Button::new("tl-mark-out")
                                    .label("Out (O)")
                                    .xsmall()
                                    .outline()
                                    .on_click(move |_ev, _w, cx| {
                                        store_out.update(cx, |s, cx| {
                                            s.active_tab_mut().set_mark_out();
                                            cx.notify();
                                        });
                                    }),
                            )
                            .when(has_marks, |el| {
                                el.child(
                                    Button::new("tl-mark-clr")
                                        .label("Clear")
                                        .xsmall()
                                        .ghost()
                                        .on_click(move |_ev, _w, cx| {
                                            store_clr.update(cx, |s, cx| {
                                                s.active_tab_mut().clear_marks();
                                                cx.notify();
                                            });
                                        }),
                                )
                            })
                            .child(
                                Button::new("tl-export-slice")
                                    .label("Export Slice")
                                    .xsmall()
                                    .outline()
                                    .on_click(move |_ev, _w, cx| {
                                        store_slice.update(cx, |s, cx| s.prompt_export_slice(cx));
                                    }),
                            )
                            .child(
                                Button::new("tl-export-doc")
                                    .label("Doctor Report")
                                    .xsmall()
                                    .outline()
                                    .on_click(move |_ev, _w, cx| {
                                        store_doc.update(cx, |s, cx| s.prompt_export_report(cx));
                                    }),
                            )
                            .child(
                                Button::new("timeline-axis-toggle")
                                    .label(format!("Axis: {axis_label}"))
                                    .xsmall()
                                    .outline()
                                    .on_click(move |_ev, _w, cx| {
                                        store_axis.update(cx, |s, cx| {
                                            let tab = s.active_tab_mut();
                                            tab.timeline_axis = match tab.timeline_axis {
                                                TimelineAxisMode::IndexUniform => {
                                                    TimelineAxisMode::TimeProportional
                                                }
                                                TimelineAxisMode::TimeProportional => {
                                                    TimelineAxisMode::IndexUniform
                                                }
                                            };
                                            cx.notify();
                                        });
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
                    .child(
                        div()
                            .flex_1()
                            .w_full()
                            .flex()
                            .items_end()
                            .gap(px(2.))
                            .children(bars.iter().map(|b| {
                                let store_sel = self.store.clone();
                                let fid = b.fid;
                                div()
                                    .id(("tl-bar", b.idx))
                                    .h_full()
                                    .min_w(px(3.))
                                    .flex_col()
                                    .justify_end()
                                    .cursor_pointer()
                                    .bg(if b.in_mark {
                                        colors::accent_blue_dim()
                                    } else {
                                        colors::bg_surface()
                                    })
                                    .map(|mut el| {
                                        el.style().flex_grow = Some(b.flex_grow);
                                        el.style().flex_shrink = Some(1.0);
                                        el.style().flex_basis = Some(px(0.).into());
                                        el.style().display = Some(gpui::Display::Flex);
                                        el
                                    })
                                    .on_click(move |_ev, window, cx| {
                                        store_sel.update(cx, |s, cx| {
                                            s.active_tab_mut().select_frame(fid, window);
                                            cx.notify();
                                        });
                                    })
                                    .child(
                                        div()
                                            .w_full()
                                            .h(b.bar_h)
                                            .rounded_t(px(2.))
                                            .bg(b.bar_color)
                                            .when(b.is_selected, |el| {
                                                el.border_1().border_color(colors::text_primary())
                                            }),
                                    )
                            })),
                    )
                    .child(
                        div()
                            .h(px(12.))
                            .w_full()
                            .mt_1()
                            .flex()
                            .items_center()
                            .gap(px(2.))
                            .children(bars.iter().map(|b| {
                                div()
                                    .id(("tl-band", b.idx))
                                    .min_w(px(3.))
                                    .h(if b.is_selected { px(7.) } else { px(4.) })
                                    .rounded_sm()
                                    .bg(b.band_color)
                                    .map(|mut el| {
                                        el.style().flex_grow = Some(b.flex_grow);
                                        el.style().flex_shrink = Some(1.0);
                                        el.style().flex_basis = Some(px(0.).into());
                                        el
                                    })
                            })),
                    ),
            )
    }
}
