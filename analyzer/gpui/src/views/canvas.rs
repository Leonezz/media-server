use analyzer_decode::{ChannelView, DecodeState};
use gpui::{
    Context, InteractiveElement, IntoElement, ObjectFit, ParentElement, StatefulInteractiveElement,
    Styled, StyledImage, Window, div, img, prelude::FluentBuilder, px, rgb,
};

use crate::{state::SessionTab, theme::colors, views::workbench::AnalyzerWorkbench};

pub fn render_canvas_zone(
    tab: &SessionTab,
    _window: &mut Window,
    cx: &mut Context<AnalyzerWorkbench>,
) -> impl IntoElement + use<> {
    let active_channel = tab.channel_view;
    let show_hist = tab.show_histogram;
    let frame_info = tab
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

    div()
        .flex_1()
        .min_w(px(280.))
        .h_full()
        .bg(colors::bg_canvas())
        .flex()
        .flex_col()
        // Top HUD toolbar
        .child(
            div()
                .h(px(34.))
                .px_3()
                .bg(colors::bg_panel())
                .border_b_1()
                .border_color(colors::border())
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(channel_btn("RGB", ChannelView::Rgb, active_channel, cx))
                        .child(channel_btn("Y", ChannelView::LumaY, active_channel, cx))
                        .child(channel_btn("U", ChannelView::ChromaU, active_channel, cx))
                        .child(channel_btn("V", ChannelView::ChromaV, active_channel, cx))
                        .child(
                            div()
                                .id("hist-toggle")
                                .ml_2()
                                .px_2()
                                .py(px(2.))
                                .rounded_sm()
                                .text_xs()
                                .cursor_pointer()
                                .bg(if show_hist {
                                    colors::accent_blue_dim()
                                } else {
                                    colors::bg_elevated()
                                })
                                .border_1()
                                .border_color(if show_hist {
                                    colors::accent_blue()
                                } else {
                                    colors::border_bright()
                                })
                                .text_color(colors::text_primary())
                                .on_click(cx.listener(|this, _ev, _window, cx| {
                                    let tab = this.active_tab_mut();
                                    tab.show_histogram = !tab.show_histogram;
                                    cx.notify();
                                }))
                                .child("Histogram"),
                        ),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(colors::text_secondary())
                        .child(frame_info),
                ),
        )
        // Main video viewport or 3-state feedback card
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
                .child(render_viewport_content(tab, cx)),
        )
        // Bottom Pixel Probe HUD + optional YUV Histogram
        .child(render_probe_and_histogram(tab, cx))
}

fn channel_btn(
    label: &'static str,
    target: ChannelView,
    current: ChannelView,
    cx: &mut Context<AnalyzerWorkbench>,
) -> impl IntoElement {
    let active = target == current;
    div()
        .id(("chan-btn", target as u8 as usize))
        .px_2()
        .py(px(2.))
        .rounded_sm()
        .text_xs()
        .cursor_pointer()
        .bg(if active {
            colors::accent_blue()
        } else {
            colors::bg_elevated()
        })
        .text_color(colors::text_primary())
        .on_click(cx.listener(move |this, _ev, window, cx| {
            this.active_tab_mut().set_channel_view(target, window);
            cx.notify();
        }))
        .child(label)
}

fn render_viewport_content(
    tab: &SessionTab,
    cx: &mut Context<AnalyzerWorkbench>,
) -> impl IntoElement {
    match &tab.decode_state {
        Some(DecodeState::Undecodable {
            missing_prereq,
            nearest_keyframe,
        }) => {
            let key_opt = *nearest_keyframe;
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
                        .child(missing_prereq.clone()),
                )
                .when_some(key_opt, |el, key_id| {
                    el.child(
                        div()
                            .id("jump-nearest-idr")
                            .mt_2()
                            .px_3()
                            .py_1()
                            .rounded_sm()
                            .bg(colors::keyframe_indigo())
                            .text_xs()
                            .text_color(colors::text_primary())
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _ev, window, cx| {
                                this.active_tab_mut().select_frame(key_id, window);
                                cx.notify();
                            }))
                            .child(format!("Jump to Previous Keyframe (#{})", key_id.0)),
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
                    div()
                        .w_full()
                        .px_3()
                        .py_1()
                        .rounded_sm()
                        .bg(colors::warn_amber_dim())
                        .border_1()
                        .border_color(colors::warn_amber())
                        .text_xs()
                        .text_color(colors::warn_amber())
                        .child(format!("CORRUPTED BEST-EFFORT DECODE · {reason_txt}")),
                )
                .child(render_image_frame(tab))
                .into_any_element()
        }
        Some(DecodeState::Ready(_)) => render_image_frame(tab).into_any_element(),
        None => div()
            .text_xs()
            .text_color(colors::text_muted())
            .child("Select a frame from Zone 1 or Zone 2 to inspect")
            .into_any_element(),
    }
}

fn render_image_frame(tab: &SessionTab) -> impl IntoElement {
    div()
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
        .when_some(tab.cached_render_image.clone(), |el, render_img| {
            el.child(
                img(render_img)
                    .w_full()
                    .h_full()
                    .object_fit(ObjectFit::Contain),
            )
        })
}

fn render_probe_and_histogram(
    tab: &SessionTab,
    cx: &mut Context<AnalyzerWorkbench>,
) -> impl IntoElement {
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
                        .child("Pixel Probe: inactive")
                        .into_any_element(),
                })
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(probe_preset_btn("TopLeft (24,24)", (24, 24), cx))
                        .child(probe_preset_btn("Center (160,90)", (160, 90), cx))
                        .child(probe_preset_btn("Lower (160,140)", (160, 140), cx)),
                ),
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

fn probe_preset_btn(
    label: &'static str,
    coord: (u32, u32),
    cx: &mut Context<AnalyzerWorkbench>,
) -> impl IntoElement {
    div()
        .id(("probe-pt", coord.0 as usize * 1000 + coord.1 as usize))
        .px_2()
        .py(px(2.))
        .rounded_sm()
        .bg(colors::bg_elevated())
        .text_color(colors::text_secondary())
        .cursor_pointer()
        .on_click(cx.listener(move |this, _ev, _window, cx| {
            this.active_tab_mut().probe_coord = coord;
            cx.notify();
        }))
        .child(label)
}
