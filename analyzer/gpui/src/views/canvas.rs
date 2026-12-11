use analyzer_core::{
    AudioEnvelopeWindow, AudioMetaSummary, EntityAnchor, SignalingDirection, StageDataKind,
    SummarySection, VideoMetaSummary,
};
use analyzer_decode::{ChannelView, DecodeState};
use gpui::{
    App, Context, Entity, EventEmitter, FocusHandle, Focusable, InteractiveElement, IntoElement,
    MouseButton, ObjectFit, ParentElement, Render, ScrollDelta, StatefulInteractiveElement as _,
    Styled, StyledImage, Subscription, Window, canvas, div, img, prelude::FluentBuilder, px, rgb,
};
use gpui_kit::component::{
    Sizable as _,
    button::{Button, ButtonVariants as _},
    dock::{BasePanel, Panel as DockPanel, PanelEvent},
};

use crate::{
    components::{KeyValueRow, PanelHeader, StatusBadge},
    state::{CanvasInteractionState, WorkspaceState},
    theme::colors,
};

pub struct CanvasPanel {
    store: Entity<WorkspaceState>,
    interaction: Entity<CanvasInteractionState>,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<PanelEvent> for CanvasPanel {}

impl Focusable for CanvasPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl BasePanel for CanvasPanel {
    fn panel_name(&self) -> &'static str {
        "yams.stage"
    }

    fn closable(&self, _cx: &App) -> bool {
        false
    }
}

impl DockPanel for CanvasPanel {
    fn title(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        "ZONE 3 · STAGE & PROBE"
    }

    fn inner_padding(&self, _cx: &App) -> bool {
        false
    }

    fn title_bar(&self, _cx: &App) -> bool {
        false
    }
}

impl CanvasPanel {
    pub fn new(
        store: Entity<WorkspaceState>,
        interaction: Entity<CanvasInteractionState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let sub_store = cx.observe(&store, |_, _, cx| cx.notify());
        let sub_inter = cx.observe(&interaction, |_, _, cx| cx.notify());
        Self {
            store,
            interaction,
            focus_handle: cx.focus_handle(),
            _subscriptions: vec![sub_store, sub_inter],
        }
    }

    fn channel_btn(
        &self,
        label: &'static str,
        target: ChannelView,
        current: ChannelView,
    ) -> Button {
        let store = self.store.clone();
        let interaction = self.interaction.clone();
        let btn = Button::new(("chan-btn", target as u8 as usize))
            .label(label)
            .xsmall()
            .on_click(move |_ev, window, cx| {
                interaction.update(cx, |state, cx| {
                    state.channel_view = target;
                    cx.notify();
                });
                store.update(cx, |s, cx| {
                    s.active_tab_mut().refresh_gpu_image(target, Some(window));
                    cx.notify();
                });
            });
        if target == current {
            btn.primary()
        } else {
            btn.outline()
        }
    }

    fn zoom_btn(&self, label: &'static str, id: &'static str, factor: f32) -> Button {
        let interaction = self.interaction.clone();
        Button::new(id)
            .label(label)
            .xsmall()
            .outline()
            .on_click(move |_ev, _w, cx| {
                interaction.update(cx, |state, cx| {
                    state.adjust_zoom(factor);
                    cx.notify();
                });
            })
    }

    fn render_video_stage(
        &self,
        meta: &VideoMetaSummary,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let inter = self.interaction.read(cx);
        let active_channel = inter.channel_view;
        let show_hist = inter.show_histogram;
        let zoom = inter.canvas_zoom;

        let dim_str = meta
            .dimensions
            .map(|(w, h)| format!("{w}×{h}"))
            .unwrap_or_else(|| "—".to_owned());
        let right_info = format!(
            "{} · {} · {} · PTS {}ms · DTS {}ms · GOP #{} · {} B",
            meta.kind_badge,
            meta.codec,
            dim_str,
            meta.pts_ms,
            meta.dts_ms,
            meta.gop_index,
            meta.byte_len
        );

        let inter_hist = self.interaction.clone();
        let inter_reset = self.interaction.clone();

        div()
            .size_full()
            .flex()
            .flex_col()
            .child(
                PanelHeader::new()
                    .left(self.channel_btn("RGB", ChannelView::Rgb, active_channel))
                    .left(self.channel_btn("Y", ChannelView::LumaY, active_channel))
                    .left(self.channel_btn("U", ChannelView::ChromaU, active_channel))
                    .left(self.channel_btn("V", ChannelView::ChromaV, active_channel))
                    .left({
                        let btn = Button::new("hist-toggle")
                            .label("Histogram")
                            .xsmall()
                            .on_click(move |_ev, _w, cx| {
                                inter_hist.update(cx, |state, cx| {
                                    state.show_histogram = !state.show_histogram;
                                    cx.notify();
                                });
                            });
                        if show_hist {
                            btn.primary()
                        } else {
                            btn.outline()
                        }
                    })
                    .left(self.zoom_btn("-", "zoom-out", 1.0 / 1.25))
                    .left(
                        Button::new("zoom-reset")
                            .label(format!("{:.0}%", zoom * 100.0))
                            .xsmall()
                            .ghost()
                            .on_click(move |_ev, _w, cx| {
                                inter_reset.update(cx, |state, cx| {
                                    state.set_zoom(1.0);
                                    cx.notify();
                                });
                            }),
                    )
                    .left(self.zoom_btn("+", "zoom-in", 1.25))
                    .right(
                        div()
                            .text_xs()
                            .text_color(colors::text_secondary())
                            .child(right_info),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .p_3()
                    .flex()
                    .flex_col()
                    .items_center()
                    .justify_center()
                    .gap_2()
                    .child(self.render_viewport_content(cx)),
            )
            .child(self.render_probe_and_histogram(cx))
    }

    fn render_viewport_content(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let tab = self.store.read(cx).active_tab();
        match &tab.decode_state {
            Some(DecodeState::Undecodable {
                missing_prereq,
                nearest_keyframe,
            }) => {
                let key_opt = *nearest_keyframe;
                let msg = missing_prereq.clone();
                let store_jump = self.store.clone();
                let inter_jump = self.interaction.clone();
                div()
                    .max_w(px(420.))
                    .p_4()
                    .rounded_md()
                    .bg(colors::bg_panel())
                    .border_1()
                    .border_color(colors::error_crimson())
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(colors::error_crimson())
                            .child("UNDECODABLE VIDEO FRAME"),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(colors::text_secondary())
                            .child(msg),
                    )
                    .when_some(key_opt, |el, key_id| {
                        el.child(
                            Button::new("jump-nearest-idr")
                                .label(format!("Jump to Previous Keyframe (#{})", key_id.0))
                                .xsmall()
                                .primary()
                                .on_click(move |_ev, window, cx| {
                                    let ch = inter_jump.read(cx).channel_view;
                                    store_jump.update(cx, |s, cx| {
                                        s.active_tab_mut().select_anchor(
                                            EntityAnchor::Frame(key_id),
                                            ch,
                                            Some(window),
                                        );
                                        cx.notify();
                                    });
                                }),
                        )
                    })
                    .into_any_element()
            }
            Some(DecodeState::CorruptedBestEffort { reason, .. }) => {
                let reason_txt = reason.clone();
                div()
                    .w_full()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        StatusBadge::new(format!("CORRUPTED BEST-EFFORT DECODE · {reason_txt}"))
                            .warn(),
                    )
                    .child(self.render_image_frame(cx))
                    .into_any_element()
            }
            Some(DecodeState::Ready(_)) => self.render_image_frame(cx).into_any_element(),
            None => div()
                .text_xs()
                .text_color(colors::text_muted())
                .child("Decoding video frame...")
                .into_any_element(),
        }
    }

    fn render_image_frame(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let tab = self.store.read(cx).active_tab();
        let dims = tab.decoded_dimensions();
        let cached_image = tab.cached_render_image.clone();

        let inter = self.interaction.read(cx);
        let bounds_cell = inter.viewport_bounds.clone();
        let crosshair = dims.and_then(|d| inter.probe_normalized_viewport_pos(d));
        let locked = inter.probe_locked;
        let zoom = inter.canvas_zoom;
        let bounds_now = inter.viewport_bounds.get();
        let vw: f32 = bounds_now.size.width.into();
        let vh: f32 = bounds_now.size.height.into();

        let store_move = self.store.clone();
        let inter_move = self.interaction.clone();
        let store_click = self.store.clone();
        let inter_click = self.interaction.clone();
        let inter_scroll = self.interaction.clone();

        div()
            .id("video-viewport")
            .relative()
            .w_full()
            .flex_1()
            .min_h_0()
            .rounded_md()
            .bg(colors::bg_panel())
            .border_1()
            .border_color(colors::border())
            .flex()
            .items_center()
            .justify_center()
            .overflow_hidden()
            .cursor_crosshair()
            .on_mouse_move(move |ev: &gpui::MouseMoveEvent, _w, cx| {
                let Some(dims) = store_move.read(cx).active_tab().decoded_dimensions() else {
                    return;
                };
                inter_move.update(cx, |state, cx| {
                    if !state.probe_locked
                        && let Some(coord) = state.map_window_pos_to_pixel(dims, ev.position)
                    {
                        state.probe_coord = coord;
                        cx.notify();
                    }
                });
            })
            .on_mouse_down(
                MouseButton::Left,
                move |ev: &gpui::MouseDownEvent, _w, cx| {
                    let Some(dims) = store_click.read(cx).active_tab().decoded_dimensions() else {
                        return;
                    };
                    inter_click.update(cx, |state, cx| {
                        if let Some(coord) = state.map_window_pos_to_pixel(dims, ev.position) {
                            state.probe_coord = coord;
                            state.probe_locked = !state.probe_locked;
                            cx.notify();
                        }
                    });
                },
            )
            .on_scroll(move |ev: &gpui::ScrollEvent, _w, cx| {
                let dy: f32 = match ev.delta {
                    ScrollDelta::Pixels(p) => p.y.into(),
                    ScrollDelta::Lines(l) => l.y * 20.0,
                };
                if dy.abs() > 0.1 {
                    let factor = if dy > 0.0 { 1.1 } else { 1.0 / 1.1 };
                    inter_scroll.update(cx, |state, cx| {
                        state.adjust_zoom(factor);
                        cx.notify();
                    });
                }
            })
            .when_some(cached_image, |el, render_img| {
                let scaled_el = if zoom > 1.01 && vw > 1.0 && vh > 1.0 {
                    img(render_img)
                        .w(px(vw * zoom))
                        .h(px(vh * zoom))
                        .object_fit(ObjectFit::Contain)
                        .into_any_element()
                } else {
                    img(render_img)
                        .w_full()
                        .h_full()
                        .object_fit(ObjectFit::Contain)
                        .into_any_element()
                };
                el.child(scaled_el)
            })
            .child(
                canvas(
                    move |bounds, _, _| {
                        bounds_cell.set(bounds);
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .when_some(crosshair, |el, (nx, ny)| {
                if vw <= 1.0 || vh <= 1.0 {
                    return el;
                }
                let cx_px = (nx * vw - 6.0).clamp(0.0, (vw - 12.0).max(0.0));
                let cy_px = (ny * vh - 6.0).clamp(0.0, (vh - 12.0).max(0.0));
                el.child(
                    div()
                        .absolute()
                        .left(px(cx_px))
                        .top(px(cy_px))
                        .w(px(12.))
                        .h(px(12.))
                        .rounded_full()
                        .border_1()
                        .border_color(if locked {
                            colors::warn_amber()
                        } else {
                            colors::accent_blue()
                        }),
                )
            })
    }

    fn render_probe_and_histogram(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let tab = self.store.read(cx).active_tab();
        let decoded = match &tab.decode_state {
            Some(DecodeState::Ready(f)) => Some(f),
            Some(DecodeState::CorruptedBestEffort { frame, .. }) => Some(frame),
            _ => None,
        };

        let inter = self.interaction.read(cx);
        let sample = decoded.and_then(|f| f.probe_pixel(inter.probe_coord.0, inter.probe_coord.1));
        let hist = if inter.show_histogram {
            decoded.map(|f| f.yuv_histogram())
        } else {
            None
        };
        let probe_locked = inter.probe_locked;
        let inter_lock = self.interaction.clone();

        div()
            .w_full()
            .bg(colors::bg_panel())
            .border_t_1()
            .border_color(colors::border())
            .px_3()
            .py_2()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .text_xs()
                    .child(match sample {
                        Some(px_s) => {
                            let swatch =
                                ((px_s.r as u32) << 16) | ((px_s.g as u32) << 8) | (px_s.b as u32);
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(
                                    div()
                                        .w(px(14.))
                                        .h(px(14.))
                                        .rounded_sm()
                                        .border_1()
                                        .border_color(colors::border_bright())
                                        .bg(rgb(swatch)),
                                )
                                .child(div().text_color(colors::text_primary()).child(format!(
                                    "Probe ({}, {}) · Y={} U={} V={} · RGB({}, {}, {})",
                                    px_s.x,
                                    px_s.y,
                                    px_s.luma_y,
                                    px_s.chroma_u,
                                    px_s.chroma_v,
                                    px_s.r,
                                    px_s.g,
                                    px_s.b
                                )))
                                .into_any_element()
                        }
                        None => div()
                            .text_color(colors::text_muted())
                            .child("Pixel Probe: move cursor over video viewport")
                            .into_any_element(),
                    })
                    .child({
                        let btn = Button::new("probe-lock-toggle")
                            .label(if probe_locked {
                                "Locked (Click to Unlock)"
                            } else {
                                "Hover Tracking (Click Image to Lock)"
                            })
                            .xsmall()
                            .on_click(move |_ev, _w, cx| {
                                inter_lock.update(cx, |state, cx| {
                                    state.probe_locked = !state.probe_locked;
                                    cx.notify();
                                });
                            });
                        if probe_locked {
                            btn.warning()
                        } else {
                            btn.outline()
                        }
                    }),
            )
            .when_some(hist, |el, h| {
                let max_y = h.y_bins.iter().copied().max().unwrap_or(1).max(1);
                el.child(
                    div()
                        .w_full()
                        .h(px(46.))
                        .bg(colors::bg_surface())
                        .border_1()
                        .border_color(colors::border())
                        .rounded_sm()
                        .px_2()
                        .py_1()
                        .flex()
                        .items_end()
                        .gap(px(1.))
                        .children(h.y_bins.iter().map(|&count| {
                            let frac = (count as f32 / max_y as f32).clamp(0.05, 1.0);
                            div().flex_1().h(px(frac * 32.0)).bg(colors::accent_blue())
                        })),
                )
            })
    }

    fn render_audio_stage(
        &self,
        frame_id: analyzer_core::FrameId,
        params: &AudioMetaSummary,
        av_offset_ms: Option<i64>,
        window_bars: &AudioEnvelopeWindow,
    ) -> impl IntoElement {
        let store_wave = self.store.clone();
        let inter_wave = self.interaction.clone();
        let av_txt = av_offset_ms
            .map(|d| format!("{d:+} ms vs nearest video"))
            .unwrap_or_else(|| "No video track".to_owned());

        div()
            .size_full()
            .flex()
            .flex_col()
            .child(
                PanelHeader::new()
                    .left(StatusBadge::new("AUDIO STAGE").audio())
                    .left(
                        div()
                            .text_xs()
                            .text_color(colors::text_primary())
                            .child(format!("Frame #{} · {}", frame_id.0, params.codec)),
                    )
                    .when(params.is_dtx, |h| {
                        h.right(StatusBadge::new("DTX / SILENCE").muted())
                    })
                    .right(
                        div()
                            .text_xs()
                            .text_color(colors::text_secondary())
                            .child(format!("PTS {}ms · {} B", params.pts_ms, params.byte_len)),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .p_4()
                    .flex()
                    .flex_col()
                    .justify_center()
                    .gap_4()
                    // Symmetric local audio envelope window
                    .child(
                        div()
                            .w_full()
                            .p_3()
                            .rounded_md()
                            .bg(colors::bg_panel())
                            .border_1()
                            .border_color(colors::border())
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .text_xs()
                                    .child(div().text_color(colors::text_secondary()).child(
                                        "Local Audio Frame Energy Window (click bar to step)",
                                    ))
                                    .child(div().text_color(colors::audio_emerald()).child(av_txt)),
                            )
                            .child(
                                div()
                                    .h(px(120.))
                                    .w_full()
                                    .bg(colors::bg_canvas())
                                    .border_1()
                                    .border_color(colors::border())
                                    .rounded_sm()
                                    .px_2()
                                    .py_2()
                                    .flex()
                                    .items_center()
                                    .gap(px(3.))
                                    .children(window_bars.bars.iter().enumerate().map(
                                        |(i, bar)| {
                                            let is_cur = i == window_bars.current_pos;
                                            let h = px(if bar.is_dtx {
                                                3.0
                                            } else {
                                                10.0 + bar.energy * 86.0
                                            });
                                            let fid = bar.frame_id;
                                            let s_cl = store_wave.clone();
                                            let i_cl = inter_wave.clone();
                                            div()
                                                .id(("aud-env-bar", i))
                                                .flex_1()
                                                .h_full()
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .cursor_pointer()
                                                .on_click(move |_ev, window, cx| {
                                                    let ch = i_cl.read(cx).channel_view;
                                                    s_cl.update(cx, |s, cx| {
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
                                                        .h(h)
                                                        .rounded_sm()
                                                        .bg(if bar.is_dtx {
                                                            colors::text_muted()
                                                        } else if is_cur {
                                                            colors::text_primary()
                                                        } else {
                                                            colors::audio_emerald()
                                                        })
                                                        .when(is_cur, |el| {
                                                            el.border_1().border_color(
                                                                colors::audio_emerald(),
                                                            )
                                                        }),
                                                )
                                        },
                                    )),
                            ),
                    )
                    // Metadata summary grid
                    .child(
                        div()
                            .w_full()
                            .p_3()
                            .rounded_md()
                            .bg(colors::bg_panel())
                            .border_1()
                            .border_color(colors::border())
                            .flex()
                            .flex_wrap()
                            .gap_2()
                            .child(KeyValueRow::new("Codec:", params.codec.clone()))
                            .child(KeyValueRow::new(
                                "Sample Rate:",
                                params
                                    .sample_rate
                                    .map(|r| format!("{r} Hz"))
                                    .unwrap_or_else(|| "—".to_owned()),
                            ))
                            .child(KeyValueRow::new(
                                "Channels:",
                                params
                                    .channels
                                    .map(|c| c.to_string())
                                    .unwrap_or_else(|| "—".to_owned()),
                            ))
                            .child(KeyValueRow::new(
                                "Duration:",
                                params
                                    .duration_ms
                                    .map(|d| format!("{d} ms"))
                                    .unwrap_or_else(|| "—".to_owned()),
                            ))
                            .child(KeyValueRow::new(
                                "DTS / PTS:",
                                format!("{} / {} ms", params.dts_ms, params.pts_ms),
                            ))
                            .child(KeyValueRow::new(
                                "Approx Bitrate:",
                                params
                                    .approx_kbps
                                    .map(|k| format!("{k} kbps"))
                                    .unwrap_or_else(|| "—".to_owned()),
                            )),
                    ),
            )
    }

    fn render_config_stage(
        &self,
        title: &str,
        subtitle: &str,
        sections: &[SummarySection],
        sub_units: &[(analyzer_core::SubUnitId, String)],
    ) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(
                PanelHeader::new()
                    .left(StatusBadge::new("CONFIG RECORD").config())
                    .left(div().text_xs().text_color(colors::text_primary()).child(title.to_owned()))
                    .right(
                        div()
                            .text_xs()
                            .text_color(colors::text_secondary())
                            .child(subtitle.to_owned()),
                    ),
            )
            .child(
                div()
                    .id("config-stage-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .p_4()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .children(sections.iter().map(render_summary_section))
                    .when(!sub_units.is_empty(), |el| {
                        el.child(
                            div()
                                .p_3()
                                .rounded_md()
                                .bg(colors::bg_panel())
                                .border_1()
                                .border_color(colors::border())
                                .flex()
                                .flex_col()
                                .gap_2()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(colors::config_cyan())
                                        .child("Embedded Config Sub-Units (click to inspect in Zone 4)"),
                                )
                                .child(
                                    div().flex().flex_wrap().gap_2().children(
                                        sub_units.iter().enumerate().map(|(i, (su_id, label))| {
                                            let su_id = *su_id;
                                            let store_su = self.store.clone();
                                            let inter_su = self.interaction.clone();
                                            Button::new(("cfg-sub", i))
                                                .label(label.clone())
                                                .xsmall()
                                                .outline()
                                                .on_click(move |_ev, window, cx| {
                                                    let ch = inter_su.read(cx).channel_view;
                                                    store_su.update(cx, |s, cx| {
                                                        s.active_tab_mut().select_anchor(
                                                            EntityAnchor::SubUnit(su_id),
                                                            ch,
                                                            Some(window),
                                                        );
                                                        cx.notify();
                                                    });
                                                })
                                        }),
                                    ),
                                ),
                        )
                    }),
            )
    }

    fn render_signaling_stage(
        &self,
        direction: SignalingDirection,
        protocol: &str,
        headline: &str,
        sections: &[SummarySection],
        raw_preview: Option<&str>,
    ) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .flex_col()
            .child(
                PanelHeader::new()
                    .left(StatusBadge::new(direction.badge()).accent())
                    .left(StatusBadge::new(protocol.to_owned()).config())
                    .right(
                        div()
                            .text_xs()
                            .text_color(colors::text_primary())
                            .child(headline.to_owned()),
                    ),
            )
            .child(
                div()
                    .id("sig-stage-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .p_4()
                    .flex()
                    .flex_col()
                    .gap_3()
                    .children(sections.iter().map(render_summary_section))
                    .when_some(raw_preview.map(|s| s.to_owned()), |el, raw| {
                        el.child(
                            div()
                                .p_3()
                                .rounded_md()
                                .bg(colors::bg_panel())
                                .border_1()
                                .border_color(colors::border())
                                .flex()
                                .flex_col()
                                .gap_1()
                                .child(
                                    div()
                                        .text_xs()
                                        .font_weight(gpui::FontWeight::SEMIBOLD)
                                        .text_color(colors::text_secondary())
                                        .child("Raw Protocol Payload Preview"),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(colors::text_primary())
                                        .child(raw),
                                ),
                        )
                    }),
            )
    }
}

fn render_summary_section(sec: &SummarySection) -> impl IntoElement {
    div()
        .p_3()
        .rounded_md()
        .bg(colors::bg_panel())
        .border_1()
        .border_color(colors::border())
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .text_xs()
                .font_weight(gpui::FontWeight::SEMIBOLD)
                .text_color(colors::text_secondary())
                .child(sec.title.clone()),
        )
        .child(
            div().flex().flex_wrap().gap_2().children(
                sec.rows
                    .iter()
                    .map(|r| KeyValueRow::new(format!("{}:", r.key), r.value.clone())),
            ),
        )
}

impl Render for CanvasPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let stage = self.store.read(cx).active_tab().stage_data.clone();
        div()
            .size_full()
            .min_w(px(260.))
            .bg(colors::bg_canvas())
            .child(match &stage {
                StageDataKind::Video { meta, .. } => {
                    self.render_video_stage(meta, cx).into_any_element()
                }
                StageDataKind::Audio {
                    frame_id,
                    params,
                    av_offset_ms,
                    envelope_window,
                } => self
                    .render_audio_stage(*frame_id, params, *av_offset_ms, envelope_window)
                    .into_any_element(),
                StageDataKind::Config {
                    title,
                    subtitle,
                    sections,
                    sub_units,
                } => self
                    .render_config_stage(title, subtitle, sections, sub_units)
                    .into_any_element(),
                StageDataKind::Signaling {
                    direction,
                    protocol,
                    headline,
                    sections,
                    raw_preview,
                } => self
                    .render_signaling_stage(
                        *direction,
                        protocol,
                        headline,
                        sections,
                        raw_preview.as_deref(),
                    )
                    .into_any_element(),
                StageDataKind::Empty { hint } => div()
                    .size_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_xs()
                    .text_color(colors::text_muted())
                    .child(*hint)
                    .into_any_element(),
            })
    }
}
