use analyzer_app::AppCommand;
use analyzer_app::{StageDataKind, VideoMetaSummary};
use analyzer_core::EntityAnchor;
use analyzer_decode::{ChannelView, DecodeState};
use gpui::{
    AnyElement, App, Bounds, Corners, InteractiveElement, IntoElement, MouseButton, ParentElement,
    PinchEvent, ScrollDelta, Styled, Window, assets::IconName, canvas, div, point,
    prelude::FluentBuilder, px, rgb, size,
};
use gpui_kit::component::{
    Selectable as _, Sizable as _,
    button::{Button, ButtonGroup, ButtonVariants as _},
    separator::Separator,
};

use crate::{
    actions::{ResetZoom, ToggleHistogram, ZoomIn, ZoomOut},
    components::StatusBadge,
    presenters::{
        registry::{StagePresenter, StageRenderContext},
        stage::render_entity_diagnostics,
    },
    slots::{StageShell, StageSlotContribution},
    stores::AppServices,
    theme::colors,
};

pub struct VideoStagePresenter;

impl StagePresenter for VideoStagePresenter {
    fn key(&self) -> &'static str {
        "video"
    }

    fn render(
        &self,
        ctx: &StageRenderContext<'_>,
        contributions: Vec<StageSlotContribution>,
        _window: &mut Window,
        cx: &mut App,
    ) -> AnyElement {
        let StageDataKind::Video { meta, .. } = ctx.stage else {
            return div().into_any_element();
        };
        render_video_stage(ctx.services, meta, contributions, cx).into_any_element()
    }
}

fn channel_btn(
    services: &AppServices,
    label: &'static str,
    target: ChannelView,
    current: ChannelView,
) -> Button {
    let services = services.clone();
    let is_sel = target == current;
    let btn = Button::new(("chan-btn", target as u8 as usize))
        .label(label)
        .tooltip(match target {
            ChannelView::Rgb => "RGB preview assuming BT.709 limited range",
            ChannelView::LumaY => "Luma (Y)",
            ChannelView::ChromaU => "Blue-difference chroma (Cb), false color",
            ChannelView::ChromaV => "Red-difference chroma (Cr), false color",
        })
        .selected(is_sel)
        .on_click(move |_ev, window, cx| {
            services.engine.update(cx, |store, cx| {
                store.refresh_channel_view(target, Some(window), cx);
            });
        });
    if is_sel { btn.primary() } else { btn.outline() }
}

fn zoom_btn(
    services: &AppServices,
    icon: IconName,
    id: &'static str,
    factor: f32,
    tooltip: &'static str,
    action: &'static dyn gpui::Action,
) -> Button {
    let viewport = services.viewport.clone();
    Button::new(id)
        .icon(icon)
        .tooltip_with_action(tooltip, action, Some("AnalyzerWorkbench"))
        .on_click(move |_ev, _w, cx| {
            viewport.update(cx, |state, cx| {
                state.adjust_zoom(factor);
                cx.notify();
            });
        })
}

fn render_video_stage(
    services: &AppServices,
    meta: &VideoMetaSummary,
    contributions: Vec<StageSlotContribution>,
    cx: &App,
) -> AnyElement {
    let vp = services.viewport.read(cx);
    let active_channel = services.engine.read(cx).active_channel_view();
    let show_hist = vp.show_histogram;
    let zoom = vp.canvas_zoom;

    let decoded = services
        .engine
        .read(cx)
        .active_decode_state()
        .and_then(DecodeState::frame);
    let dim_str = decoded
        .map(|f| (f.width, f.height))
        .or(meta.dimensions)
        .map(|(w, h)| format!("{w}×{h}"))
        .unwrap_or_else(|| "—".to_owned());
    let right_info = format!(
        "{} · {} · {} · GOP #{}",
        meta.kind_badge, meta.codec, dim_str, meta.gop_index
    );

    let vp_hist = services.viewport.clone();
    let vp_reset = services.viewport.clone();

    let StageDataKind::Video { frame_id, .. } = services.engine.read(cx).active_tab().stage_data
    else {
        return div().into_any_element();
    };
    let (track_id, nalu_chips) = {
        let store = services.engine.read(cx);
        let tab = store.active_tab();
        let track_id = tab.session.frame(frame_id).map(|f| f.track_id);
        let chips: Vec<_> = tab
            .session
            .sub_units_of(frame_id)
            .into_iter()
            .take(6)
            .map(|su| (su.id, su.label.clone()))
            .collect();
        (track_id, chips)
    };
    let diag_card = render_entity_diagnostics(services, cx);
    let has_nalu_strip = !nalu_chips.is_empty() || track_id.is_some();

    let mut body = div()
        .flex_1()
        .min_h_0()
        .w_full()
        .p_3()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap_2();

    if has_nalu_strip {
        let svc_cfg = services.clone();
        body = body.child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .flex_wrap()
                .gap_1()
                .child(div().flex().items_center().flex_wrap().gap_1().children(
                    nalu_chips.into_iter().enumerate().map(|(i, (su_id, lbl))| {
                        let svc_su = services.clone();
                        Button::new(("vid-nalu-chip", i))
                            .label(lbl)
                            .xsmall()
                            .outline()
                            .on_click(move |_ev, window, cx| {
                                svc_su.dispatch(
                                    AppCommand::SelectAnchor(EntityAnchor::SubUnit(su_id)),
                                    Some(window),
                                    cx,
                                );
                            })
                    }),
                ))
                .when_some(track_id, |el, tid| {
                    el.child(
                        Button::new("vid-track-cfg")
                            .icon(IconName::FileCode)
                            .label("Track Config")
                            .xsmall()
                            .ghost()
                            .on_click(move |_ev, window, cx| {
                                svc_cfg.dispatch(
                                    AppCommand::SelectAnchor(EntityAnchor::TrackConfig(tid)),
                                    Some(window),
                                    cx,
                                );
                            }),
                    )
                }),
        );
    }
    if let Some(diag) = diag_card {
        body = body.child(diag);
    }
    let body = body.child(render_viewport_content(services, cx));

    let shell = StageShell::new(body)
        .header_left(
            ButtonGroup::new("video-channel-group")
                .xsmall()
                .child(channel_btn(
                    services,
                    "RGB",
                    ChannelView::Rgb,
                    active_channel,
                ))
                .child(channel_btn(
                    services,
                    "Y",
                    ChannelView::LumaY,
                    active_channel,
                ))
                .child(channel_btn(
                    services,
                    "U",
                    ChannelView::ChromaU,
                    active_channel,
                ))
                .child(channel_btn(
                    services,
                    "V",
                    ChannelView::ChromaV,
                    active_channel,
                )),
        )
        .header_left(Separator::vertical().h(px(14.)))
        .header_left({
            let btn = Button::new("hist-toggle")
                .icon(IconName::ChartColumn)
                .label("Hist")
                .xsmall()
                .tooltip_with_action(
                    "Toggle histogram",
                    &ToggleHistogram,
                    Some("AnalyzerWorkbench"),
                )
                .on_click(move |_ev, _w, cx| {
                    vp_hist.update(cx, |state, cx| {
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
        .header_left(
            ButtonGroup::new("video-zoom-group")
                .xsmall()
                .outline()
                .child(zoom_btn(
                    services,
                    IconName::Minus,
                    "zoom-out",
                    1.0 / 1.25,
                    "Zoom out",
                    &ZoomOut,
                ))
                .child(
                    Button::new("zoom-reset")
                        .label(format!("{:.0}%", zoom * 100.0))
                        .tooltip_with_action("Reset zoom", &ResetZoom, Some("AnalyzerWorkbench"))
                        .on_click(move |_ev, _w, cx| {
                            vp_reset.update(cx, |state, cx| {
                                state.set_zoom(1.0);
                                cx.notify();
                            });
                        }),
                )
                .child(zoom_btn(
                    services,
                    IconName::Plus,
                    "zoom-in",
                    1.25,
                    "Zoom in",
                    &ZoomIn,
                )),
        )
        .header_right(
            div()
                .text_xs()
                .text_color(colors::text_secondary())
                .child(right_info),
        )
        .with_contributions(contributions);
    if decoded.is_some() {
        shell.footer(render_probe_and_histogram(services, cx))
    } else {
        shell
    }
    .into_any_element()
}

fn render_viewport_content(services: &AppServices, cx: &App) -> AnyElement {
    let store = services.engine.read(cx);
    match store.active_decode_state() {
        Some(DecodeState::Undecodable {
            missing_prereq,
            nearest_keyframe,
        }) => {
            let key_opt = *nearest_keyframe;
            let msg = missing_prereq.clone();
            let svc = services.clone();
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
                        .child("Picture unavailable"),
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
                                svc.dispatch(
                                    AppCommand::SelectAnchor(EntityAnchor::Frame(key_id)),
                                    Some(window),
                                    cx,
                                );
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
                .child(StatusBadge::new(reason_txt).warn())
                .child(render_image_frame(services, cx))
                .into_any_element()
        }
        Some(DecodeState::Ready(_)) => render_image_frame(services, cx).into_any_element(),
        None => div()
            .text_xs()
            .text_color(colors::text_muted())
            .child("Decoding video frame...")
            .into_any_element(),
    }
}

fn render_image_frame(services: &AppServices, cx: &App) -> impl IntoElement {
    let store = services.engine.read(cx);
    let dims = store.active_tab().decoded_dimensions();
    let cached_image = store.active_render_image();

    let vp = services.viewport.read(cx);
    let bounds_cell_prepaint = vp.viewport_bounds.clone();
    let bounds_cell_paint = vp.viewport_bounds.clone();
    let crosshair = dims.and_then(|d| vp.probe_normalized_viewport_pos(d));
    let locked = vp.probe_locked;
    let zoom = vp.canvas_zoom;
    let bounds_now = vp.viewport_bounds.get();
    let vw: f32 = bounds_now.size.width.into();
    let vh: f32 = bounds_now.size.height.into();

    let svc_move = services.clone();
    let svc_click = services.clone();
    let vp_scroll = services.viewport.clone();
    let vp_pinch = services.viewport.clone();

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
        .on_pinch(move |ev: &PinchEvent, _w, cx| {
            let factor = (ev.delta * 1.4).exp().clamp(0.5, 2.0);
            vp_pinch.update(cx, |state, cx| {
                state.adjust_zoom(factor);
                cx.notify();
            });
        })
        .on_mouse_move(move |ev: &gpui::MouseMoveEvent, _w, cx| {
            let Some(dims) = svc_move.engine.read(cx).active_tab().decoded_dimensions() else {
                return;
            };
            svc_move.viewport.update(cx, |state, cx| {
                if !state.probe_locked
                    && let Some(coord) = state.map_window_pos_to_pixel(dims, ev.position)
                    && state.probe_coord != coord
                {
                    state.probe_coord = coord;
                    cx.notify();
                }
            });
        })
        .on_mouse_down(
            MouseButton::Left,
            move |ev: &gpui::MouseDownEvent, _w, cx| {
                let Some(dims) = svc_click.engine.read(cx).active_tab().decoded_dimensions() else {
                    return;
                };
                svc_click.viewport.update(cx, |state, cx| {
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
                vp_scroll.update(cx, |state, cx| {
                    state.adjust_zoom(factor);
                    cx.notify();
                });
            }
        })
        .child(
            canvas(
                move |bounds, _, _| {
                    bounds_cell_prepaint.set(bounds);
                },
                move |bounds, _, window, _cx| {
                    bounds_cell_paint.set(bounds);
                    let Some(render_img) = cached_image.clone() else {
                        return;
                    };
                    let vw_px: f32 = bounds.size.width.into();
                    let vh_px: f32 = bounds.size.height.into();
                    if vw_px <= 1.0 || vh_px <= 1.0 {
                        return;
                    }
                    let (fw, fh) = dims
                        .map(|(w, h)| (w.max(1) as f32, h.max(1) as f32))
                        .unwrap_or_else(|| {
                            let s = render_img.size(0);
                            ((s.width.0).max(1) as f32, (s.height.0).max(1) as f32)
                        });
                    let ox: f32 = bounds.origin.x.into();
                    let oy: f32 = bounds.origin.y.into();
                    let base_scale = (vw_px / fw).min(vh_px / fh);
                    let disp_w = fw * base_scale * zoom;
                    let disp_h = fh * base_scale * zoom;
                    let img_bounds = Bounds::new(
                        point(
                            px(ox + (vw_px - disp_w) * 0.5),
                            px(oy + (vh_px - disp_h) * 0.5),
                        ),
                        size(px(disp_w), px(disp_h)),
                    );
                    let _ = window.paint_image(
                        bounds,
                        img_bounds,
                        Corners::all(px(4.0)),
                        render_img,
                        0,
                        false,
                    );
                },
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

fn render_probe_and_histogram(services: &AppServices, cx: &App) -> impl IntoElement {
    let store = services.engine.read(cx);
    let decoded = store.active_decode_state().and_then(DecodeState::frame);

    let vp = services.viewport.read(cx);
    let sample = decoded.and_then(|f| f.probe_pixel(vp.probe_coord.0, vp.probe_coord.1));
    let hist = if vp.show_histogram {
        store.active_histogram()
    } else {
        None
    };
    let probe_locked = vp.probe_locked;
    let vp_lock = services.viewport.clone();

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
                                "Probe ({}, {}) · Y={} U={} V={} · RGB ≈ ({}, {}, {})",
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
                            "Unlock probe"
                        } else {
                            "Lock probe"
                        })
                        .xsmall()
                        .on_click(move |_ev, _w, cx| {
                            vp_lock.update(cx, |state, cx| {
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
            let (label, bins) = match store.active_channel_view() {
                ChannelView::Rgb | ChannelView::LumaY => ("Y", &h.y_bins),
                ChannelView::ChromaU => ("U", &h.u_bins),
                ChannelView::ChromaV => ("V", &h.v_bins),
            };
            let peak = bins.iter().copied().max().unwrap_or(1).max(1);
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
                    .child(
                        div()
                            .text_xs()
                            .mr_1()
                            .text_color(colors::text_secondary())
                            .child(label),
                    )
                    .children(bins.iter().map(|&count| {
                        let frac = count as f32 / peak as f32;
                        div().flex_1().h(px(frac * 32.0)).bg(colors::accent_blue())
                    })),
            )
        })
}
