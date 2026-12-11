use analyzer_core::{EntityAnchor, EventPinKind, FrameKind};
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
    state::{CanvasInteractionState, TimelineAxisMode, WorkspaceState},
    theme::colors,
};

pub struct TimelinePanel {
    store: Entity<WorkspaceState>,
    interaction: Entity<CanvasInteractionState>,
    _subscriptions: Vec<Subscription>,
}

impl TimelinePanel {
    pub fn new(
        store: Entity<WorkspaceState>,
        interaction: Entity<CanvasInteractionState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let sub = cx.observe(&store, |_, _, cx| cx.notify());
        Self {
            store,
            interaction,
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
        let tl = &tab.timeline_model;

        let max_video = tl.max_video_bytes.max(1);
        let max_audio = tl.max_audio_bytes.max(1);
        let has_audio = !tl.audio_lane.is_empty();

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

        let avg_dur = if !tl.video_lane.is_empty() {
            let total_d: i64 = tl.video_lane.iter().map(|v| v.duration_ms).sum();
            ((total_d as f32) / tl.video_lane.len() as f32).max(1.0)
        } else {
            33.0
        };

        struct VideoBarDraw {
            idx: usize,
            fid: analyzer_core::FrameId,
            is_selected: bool,
            in_mark: bool,
            bar_h: gpui::Pixels,
            flex_grow: f32,
            bar_color: gpui::Hsla,
            band_color: gpui::Hsla,
        }

        let video_bars: Vec<VideoBarDraw> = tl
            .video_lane
            .iter()
            .enumerate()
            .map(|(v_idx, item)| {
                let is_selected = tab.selected_frame == Some(item.frame_id);
                let in_mark = mark_range.is_some_and(|(s, e)| item.index >= s && item.index <= e);
                let ratio = (item.byte_len as f32 / max_video as f32).clamp(0.18, 1.0);
                let bar_h = px(10.0 + ratio * 34.0);
                let flex_grow = match tab.timeline_axis {
                    TimelineAxisMode::IndexUniform => 1.0f32,
                    TimelineAxisMode::TimeProportional => {
                        (item.duration_ms as f32 / avg_dur).clamp(0.35, 3.5)
                    }
                };
                let bar_color = if item.has_issue || item.is_corrupted {
                    colors::error_crimson()
                } else if item.is_error_propagated {
                    colors::warn_amber()
                } else {
                    match item.kind {
                        FrameKind::VideoKey => colors::keyframe_indigo(),
                        FrameKind::VideoDelta => colors::delta_slate(),
                        _ => colors::text_muted(),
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
                VideoBarDraw {
                    idx: v_idx,
                    fid: item.frame_id,
                    is_selected,
                    in_mark,
                    bar_h,
                    flex_grow,
                    bar_color,
                    band_color,
                }
            })
            .collect();

        struct AudioBarDraw {
            idx: usize,
            fid: analyzer_core::FrameId,
            is_selected: bool,
            bar_h: gpui::Pixels,
            is_dtx: bool,
            is_corrupted: bool,
        }

        let audio_bars: Vec<AudioBarDraw> = tl
            .audio_lane
            .iter()
            .enumerate()
            .map(|(a_idx, item)| {
                let ratio = (item.byte_len as f32 / max_audio as f32).clamp(0.15, 1.0);
                AudioBarDraw {
                    idx: a_idx,
                    fid: item.frame_id,
                    is_selected: tab.selected_frame == Some(item.frame_id),
                    bar_h: if item.is_dtx {
                        px(2.0)
                    } else {
                        px(4.0 + ratio * 16.0)
                    },
                    is_dtx: item.is_dtx,
                    is_corrupted: item.is_corrupted,
                }
            })
            .collect();

        let event_pins: Vec<(usize, EntityAnchor, String, EventPinKind)> = tl
            .event_markers
            .iter()
            .enumerate()
            .take(16)
            .map(|(idx, p)| (idx, p.anchor, p.label.clone(), p.kind))
            .collect();

        let store_in = self.store.clone();
        let store_out = self.store.clone();
        let store_clr = self.store.clone();
        let store_slice = self.store.clone();
        let store_doc = self.store.clone();
        let store_axis = self.store.clone();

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
                    .gap(px(3.))
                    // Video lane (upper bars: height = frame size, color = IDR/Delta/Error/Propagation)
                    .child(
                        div()
                            .flex_1()
                            .w_full()
                            .flex()
                            .items_end()
                            .gap(px(2.))
                            .children(video_bars.iter().map(|b| {
                                let store_sel = self.store.clone();
                                let inter_sel = self.interaction.clone();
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
                                        let ch = inter_sel.read(cx).channel_view;
                                        store_sel.update(cx, |s, cx| {
                                            s.active_tab_mut().select_anchor(
                                                EntityAnchor::Frame(fid),
                                                ch,
                                                Some(window),
                                            );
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
                    // Error propagation + cursor band
                    .child(
                        div()
                            .h(px(8.))
                            .w_full()
                            .flex()
                            .items_center()
                            .gap(px(2.))
                            .children(video_bars.iter().map(|b| {
                                div()
                                    .id(("tl-band", b.idx))
                                    .min_w(px(3.))
                                    .h(if b.is_selected { px(6.) } else { px(3.) })
                                    .rounded_sm()
                                    .bg(b.band_color)
                                    .map(|mut el| {
                                        el.style().flex_grow = Some(b.flex_grow);
                                        el.style().flex_shrink = Some(1.0);
                                        el.style().flex_basis = Some(px(0.).into());
                                        el
                                    })
                            })),
                    )
                    // Audio lane (lower emerald symmetric envelope pulses; DTX muted hairline)
                    .when(has_audio, |el| {
                        el.child(
                            div()
                                .h(px(20.))
                                .w_full()
                                .border_t_1()
                                .border_color(colors::border())
                                .pt(px(2.))
                                .flex()
                                .items_center()
                                .gap(px(2.))
                                .children(audio_bars.into_iter().map(|a| {
                                    let store_a = self.store.clone();
                                    let inter_a = self.interaction.clone();
                                    let fid = a.fid;
                                    let bar_col = if a.is_corrupted {
                                        colors::error_crimson()
                                    } else if a.is_dtx {
                                        colors::text_muted()
                                    } else {
                                        colors::audio_emerald()
                                    };
                                    div()
                                        .id(("tl-aud", a.idx))
                                        .flex_1()
                                        .h_full()
                                        .min_w(px(3.))
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .cursor_pointer()
                                        .on_click(move |_ev, window, cx| {
                                            let ch = inter_a.read(cx).channel_view;
                                            store_a.update(cx, |s, cx| {
                                                s.active_tab_mut().select_anchor(
                                                    EntityAnchor::Frame(fid),
                                                    ch,
                                                    Some(window),
                                                );
                                                cx.notify();
                                            });
                                        })
                                        .child(
                                            div()
                                                .w_full()
                                                .h(a.bar_h)
                                                .rounded_sm()
                                                .bg(bar_col)
                                                .when(a.is_selected, |el| {
                                                    el.border_1()
                                                        .border_color(colors::text_primary())
                                                }),
                                        )
                                })),
                        )
                    })
                    // Bottom Event / Config / Signaling quick pins
                    .when(!event_pins.is_empty(), |el| {
                        el.child(
                            div()
                                .w_full()
                                .flex()
                                .items_center()
                                .gap_1()
                                .overflow_hidden()
                                .children(event_pins.into_iter().map(
                                    |(idx, anchor, label, kind)| {
                                        let store_p = self.store.clone();
                                        let inter_p = self.interaction.clone();
                                        let badge = match kind {
                                            EventPinKind::Config => {
                                                StatusBadge::new(format!("◆ {label}")).config()
                                            }
                                            EventPinKind::Signaling | EventPinKind::Script => {
                                                StatusBadge::new(format!("◆ {label}")).accent()
                                            }
                                            EventPinKind::Warning => {
                                                StatusBadge::new(format!("▲ {label}")).warn()
                                            }
                                            EventPinKind::Error => {
                                                StatusBadge::new(format!("● {label}")).danger()
                                            }
                                        };
                                        div()
                                            .id(("tl-pin", idx))
                                            .cursor_pointer()
                                            .on_click(move |_ev, window, cx| {
                                                let ch = inter_p.read(cx).channel_view;
                                                store_p.update(cx, |s, cx| {
                                                    s.active_tab_mut().select_anchor(
                                                        anchor,
                                                        ch,
                                                        Some(window),
                                                    );
                                                    cx.notify();
                                                });
                                            })
                                            .child(badge)
                                    },
                                )),
                        )
                    }),
            )
    }
}
