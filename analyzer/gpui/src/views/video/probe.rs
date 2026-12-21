use super::*;
use crate::components::readout;
use rust_i18n::t;

pub(super) fn sample_values(
    frame: &DecodedVideoFrame,
    pixel: &analyzer_playback::PixelSample,
) -> (&'static str, String) {
    if frame.layout == PlaneLayout::Monochrome {
        ("Y", pixel.luma_y.to_string())
    } else {
        (
            if frame.matrix == YuvMatrix::Identity {
                "G, B, R"
            } else {
                "Y, Cb, Cr"
            },
            format!("{}   {}   {}", pixel.luma_y, pixel.chroma_u, pixel.chroma_v),
        )
    }
}

pub(super) fn render_probe_and_histogram(services: &AppServices, cx: &App) -> impl IntoElement {
    let store = services.engine.read(cx);
    let vp = services.viewport.read(cx);
    let decoded = store.active_decode_state().and_then(DecodeState::frame);
    let sample = decoded.and_then(|frame| {
        let (x, y) = vp.video.probe()?;
        frame.probe_pixel(x, y).map(|p| (frame, p))
    });
    let hist = if vp.show_histogram {
        store.active_histogram()
    } else {
        None
    };
    let locked = vp.video.locked.is_some();
    let trace_point = vp.video.locked.filter(|_| {
        store.engine.secondary_tab().is_none()
            && matches!(store.active_decode_state(), Some(DecodeState::Ready(frame)) if frame.blocks.as_ref().is_some_and(|map| map.motion_grid().is_some()))
    });
    let engine = services.engine.clone();
    let vp_unlock = services.viewport.clone();
    let vp_center = services.viewport.clone();
    let m = crate::design::metrics();

    // Decoding, hovering, switching overlays and opening the histogram must
    // not move the sampled image out from under the pointer.
    div()
        .id("video-probe-bar")
        .w_full()
        .h(m.toolbar)
        .flex_none()
        .overflow_x_scroll()
        .bg(colors::bg_panel())
        .border_t_1()
        .border_color(colors::border())
        .px_3()
        .flex()
        .items_center()
        .gap_2()
        .child(
            div()
                .id("video-probe-controls")
                .flex_1()
                .min_w(m.small * 16.)
                .h(m.control)
                .overflow_x_scroll()
                .flex()
                .items_center()
                .gap_2()
                .whitespace_nowrap()
                .text_size(m.small)
                .when_some(sample, |el, (frame, pixel)| {
                    let swatch = u32::from_be_bytes([0, pixel.r, pixel.g, pixel.b]);
                    let (planes, samples) = sample_values(frame, &pixel);
                    let depth = if frame.source_bit_depth > 8 {
                        " (8 bit)"
                    } else {
                        ""
                    };
                    let values = format!(
                        "#{swatch:06X} · {planes}{depth} {samples} · RGB ≈ {} {} {}",
                        pixel.r, pixel.g, pixel.b
                    );
                    el.child(
                        div()
                            .size(px(14.))
                            .flex_none()
                            .rounded_sm()
                            .border_1()
                            .border_color(colors::border_bright())
                            .bg(rgb(swatch)),
                    )
                    .child(
                        div()
                            .flex_none()
                            .text_color(if locked {
                                colors::warning()
                            } else {
                                colors::text_primary()
                            })
                            .child(format!("({}, {})", pixel.x, pixel.y)),
                    )
                    .child(
                        readout("probe-values", values.clone())
                            .flex_1()
                            .min_w(px(76.))
                            .truncate()
                            .text_color(colors::text_secondary())
                            .child(values.clone())
                            .tooltip(move |window, cx| {
                                Tooltip::new(values.clone()).build(window, cx)
                            }),
                    )
                })
                .when(sample.is_none(), |el| {
                    el.child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(colors::text_muted())
                            .child(if decoded.is_some() {
                                t!("probe_help")
                            } else {
                                t!("probe_waiting")
                            }),
                    )
                })
                .when_some(trace_point, |el, point| {
                    el.child(
                        Button::new("trace-prediction")
                            .flex_none()
                            .label(t!("probe_trace"))
                            .tooltip(t!("probe_trace_hint"))
                            .xsmall()
                            .outline()
                            .disabled(store.prediction_busy())
                            .on_click(move |_, _, cx| {
                                engine.update(cx, |store, cx| store.start_prediction(point, cx));
                            }),
                    )
                })
                .when(locked && vp.video.can_pan(), |el| {
                    el.child(
                        Button::new("probe-center")
                            .flex_none()
                            .label(t!("probe_center"))
                            .tooltip(t!("probe_center_hint"))
                            .xsmall()
                            .ghost()
                            .on_click(move |_ev, _w, cx| {
                                update_video(&vp_center, cx, |video| video.zoom_by(1., None));
                            }),
                    )
                })
                .when(locked, |el| {
                    el.child(
                        Button::new("probe-unlock")
                            .flex_none()
                            .label(t!("probe_unlock"))
                            .tooltip(t!("probe_unlock_hint"))
                            .xsmall()
                            .warning()
                            .on_click(move |_ev, _w, cx| {
                                update_video(&vp_unlock, cx, |video| video.locked = None);
                            }),
                    )
                }),
        )
        .when_some(
            decoded.and_then(|frame| blocks::readout(services, cx, frame)),
            |el, row| el.child(div().flex_1().min_w(m.small * 15.).child(row)),
        )
        .when_some(hist.zip(decoded), |el, (h, frame)| {
            use analyzer_playback::reconstruction::Component;
            let (component, bins) = match frame.effective_channel(store.active_channel_view()) {
                ChannelView::Rgb | ChannelView::LumaY => (Component::Y, &h.y_bins),
                ChannelView::ChromaU => (Component::Cb, &h.u_bins),
                ChannelView::ChromaV => (Component::Cr, &h.v_bins),
            };
            let label = frame.component_name(component);
            let peak = bins.iter().copied().max().unwrap_or(1).max(1);
            el.child(
                div()
                    .w(m.small * 20.)
                    .flex_none()
                    .h(m.control)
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
                        div()
                            .flex_1()
                            .h((m.control - px(10.)) * frac)
                            .bg(colors::field())
                    })),
            )
        })
}
