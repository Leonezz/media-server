use analyzer_decode::{ChannelView, DecodeState};
use gpui::{
    Context, Entity, InteractiveElement, IntoElement, MouseButton, ObjectFit, ParentElement,
    Render, ScrollDelta, Styled, StyledImage, Subscription, Window, canvas, div, img,
    prelude::FluentBuilder, px, rgb,
};
use gpui_kit::component::{
    Sizable as _,
    button::{Button, ButtonVariants as _},
};

use crate::{
    components::{PanelHeader, StatusBadge},
    state::WorkspaceState,
    theme::colors,
};

pub struct CanvasPanel {
    store: Entity<WorkspaceState>,
    _subscriptions: Vec<Subscription>,
}

impl CanvasPanel {
    pub fn new(store: Entity<WorkspaceState>, cx: &mut Context<Self>) -> Self {
        let sub = cx.observe(&store, |_, _, cx| cx.notify());
        Self {
            store,
            _subscriptions: vec![sub],
        }
    }

    fn channel_btn(
        &self,
        label: &'static str,
        target: ChannelView,
        current: ChannelView,
    ) -> Button {
        let store = self.store.clone();
        let btn = Button::new(("chan-btn", target as u8 as usize))
            .label(label)
            .xsmall()
            .on_click(move |_ev, window, cx| {
                store.update(cx, |s, cx| {
                    s.active_tab_mut().set_channel_view(target, window);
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
        let store = self.store.clone();
        Button::new(id)
            .label(label)
            .xsmall()
            .outline()
            .on_click(move |_ev, _w, cx| {
                store.update(cx, |s, cx| {
                    s.active_tab_mut().adjust_zoom(factor);
                    cx.notify();
                });
            })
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
                                    store_jump.update(cx, |s, cx| {
                                        s.active_tab_mut().select_frame(key_id, window);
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
                .child("Select a frame from Zone 1 or Zone 2 to inspect")
                .into_any_element(),
        }
    }

    fn render_image_frame(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let tab = self.store.read(cx).active_tab();
        let bounds_cell = tab.viewport_bounds.clone();
        let crosshair = tab.probe_normalized_viewport_pos();
        let locked = tab.probe_locked;
        let zoom = tab.canvas_zoom;
        let bounds_now = tab.viewport_bounds.get();
        let vw: f32 = bounds_now.size.width.into();
        let vh: f32 = bounds_now.size.height.into();
        let cached_image = tab.cached_render_image.clone();

        let store_move = self.store.clone();
        let store_click = self.store.clone();
        let store_scroll = self.store.clone();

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
                store_move.update(cx, |s, cx| {
                    let tab = s.active_tab_mut();
                    if !tab.probe_locked
                        && let Some(coord) = tab.map_window_pos_to_pixel(ev.position)
                    {
                        tab.probe_coord = coord;
                        cx.notify();
                    }
                });
            })
            .on_mouse_down(
                MouseButton::Left,
                move |ev: &gpui::MouseDownEvent, _w, cx| {
                    store_click.update(cx, |s, cx| {
                        let tab = s.active_tab_mut();
                        if let Some(coord) = tab.map_window_pos_to_pixel(ev.position) {
                            tab.probe_coord = coord;
                            tab.probe_locked = !tab.probe_locked;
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
                    store_scroll.update(cx, |s, cx| {
                        s.active_tab_mut().adjust_zoom(factor);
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

        let sample = decoded.and_then(|f| f.probe_pixel(tab.probe_coord.0, tab.probe_coord.1));
        let hist = if tab.show_histogram {
            decoded.map(|f| f.yuv_histogram())
        } else {
            None
        };
        let probe_locked = tab.probe_locked;
        let store_lock = self.store.clone();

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
                                store_lock.update(cx, |s, cx| {
                                    let tab = s.active_tab_mut();
                                    tab.probe_locked = !tab.probe_locked;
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
}

impl Render for CanvasPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (active_channel, show_hist, zoom, frame_info) = {
            let tab = self.store.read(cx).active_tab();
            let info = tab
                .selected_frame
                .and_then(|id| tab.session.frame(id))
                .map(|f| {
                    format!(
                        "Frame #{} · {} · PTS {}ms · DTS {}ms",
                        f.index,
                        f.kind.short_badge(),
                        f.pts_ms,
                        f.dts_ms
                    )
                })
                .unwrap_or_else(|| "No frame selected".to_owned());
            (tab.channel_view, tab.show_histogram, tab.canvas_zoom, info)
        };

        let store_hist = self.store.clone();
        let store_reset = self.store.clone();

        div()
            .size_full()
            .min_w(px(260.))
            .bg(colors::bg_canvas())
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
                                store_hist.update(cx, |s, cx| {
                                    let tab = s.active_tab_mut();
                                    tab.show_histogram = !tab.show_histogram;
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
                                store_reset.update(cx, |s, cx| {
                                    s.active_tab_mut().set_zoom(1.0);
                                    cx.notify();
                                });
                            }),
                    )
                    .left(self.zoom_btn("+", "zoom-in", 1.25))
                    .right(
                        div()
                            .text_xs()
                            .text_color(colors::text_secondary())
                            .child(frame_info),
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
}
