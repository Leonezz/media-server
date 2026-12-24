//! Image placement, hit testing and pointer gestures share the same viewport.
use super::*;
use rust_i18n::t;

pub(super) fn render_viewport_content(services: &AppServices, cx: &App) -> AnyElement {
    let store = services.engine.read(cx);
    match store.active_decode_state() {
        Some(DecodeState::Undecodable {
            missing_prereq,
            nearest_keyframe,
        }) => {
            let tab = store.active_tab();
            if let Some(image) = store.active_render_image() {
                return div()
                    .size_full()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .w_full()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(StatusBadge::new(t!("preview_display_only")).config())
                            .child(
                                div()
                                    .flex_1()
                                    .text_xs()
                                    .text_color(colors::text_secondary())
                                    .child(t!(
                                        "preview_analysis_unavailable",
                                        reason = missing_prereq.to_string()
                                    )),
                            )
                            .when_some(tab.selection.selected_frame, |el, frame| {
                                el.child(crate::widgets::evidence::frame_actions(
                                    services, tab, frame,
                                ))
                            }),
                    )
                    .child(
                        div().w_full().flex_1().min_h_0().relative().child(
                            gpui::img(image)
                                .size_full()
                                .absolute()
                                .object_fit(gpui::ObjectFit::Contain),
                        ),
                    )
                    .into_any_element();
            }
            let capability = tab
                .selection
                .selected_frame
                .and_then(|id| tab.session.frame(id))
                .and_then(|frame| tab.session.track(frame.track_id))
                .and_then(|track| track.container_info.as_ref())
                .map(|info| &info.capabilities)
                .filter(|caps| !caps.preview_compatible)
                .and_then(|caps| caps.reason.as_ref())
                .filter(|reason| {
                    matches!(
                        reason,
                        analyzer_core::TrackCapabilityReason::PreviewLimit(_)
                    )
                });
            if let Some(reason) = missing_prereq
                .unavailable_codec()
                .map(|codec| t!("overview_track_reason_no_decoder", codec = codec).into_owned())
                .or_else(|| capability.map(analyzer_app::format_track_capability_reason))
            {
                return div()
                    .max_w(px(440.))
                    .p_4()
                    .rounded_md()
                    .bg(colors::bg_panel())
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .text_sm()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(colors::text_primary())
                            .child(reason),
                    )
                    .when(capability.is_some(), |el| {
                        el.child(
                            div()
                                .text_xs()
                                .text_color(colors::text_secondary())
                                .child(missing_prereq.to_string()),
                        )
                    })
                    .child(
                        div()
                            .text_xs()
                            .text_color(colors::text_secondary())
                            .child(t!("present_syntax")),
                    )
                    .when_some(tab.selection.selected_frame, |el, frame| {
                        el.child(crate::widgets::evidence::frame_actions(
                            services, tab, frame,
                        ))
                    })
                    .into_any_element();
            }
            let key_opt = nearest_keyframe.filter(|id| Some(*id) != tab.selection.selected_frame);
            let msg = missing_prereq.to_string();
            let svc = services.clone();
            div()
                .max_w(px(420.))
                .p_4()
                .rounded_md()
                .bg(colors::bg_panel())
                .border_1()
                .border_color(colors::danger())
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .text_sm()
                        .font_weight(gpui::FontWeight::SEMIBOLD)
                        .text_color(colors::danger())
                        .child(t!("pair_failed")),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(colors::text_secondary())
                        .child(msg),
                )
                .when_some(tab.selection.selected_frame, |el, frame| {
                    el.child(crate::widgets::evidence::frame_actions(
                        services, tab, frame,
                    ))
                })
                .when_some(key_opt, |el, key_id| {
                    el.child(
                        Button::new("jump-nearest-idr")
                            .label(t!("pair_keyframe", frame = key_id.0).into_owned())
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
            let reason_txt = reason.to_string();
            div()
                .w_full()
                .flex_1()
                .min_h_0()
                .flex()
                .flex_col()
                .gap_2()
                .child(StatusBadge::new(reason_txt).warn())
                .when_some(store.active_tab().selection.selected_frame, |el, frame| {
                    el.child(crate::widgets::evidence::frame_actions(
                        services,
                        store.active_tab(),
                        frame,
                    ))
                })
                .child(render_image_frame(services, cx))
                .into_any_element()
        }
        Some(DecodeState::Ready(frame)) => paired::render(services, frame, cx)
            .unwrap_or_else(|| render_image_frame(services, cx).into_any_element()),
        None => div()
            .text_xs()
            .text_color(colors::text_muted())
            .child(t!("pair_loading"))
            .into_any_element(),
    }
}

pub(super) fn update_video(
    viewport: &Entity<ViewportStore>,
    cx: &mut App,
    change: impl FnOnce(&mut VideoViewport),
) {
    viewport.update(cx, |state, cx| {
        let before = state.video;
        change(&mut state.video);
        if state.video.needs_repaint(before) {
            cx.notify();
        }
    });
}

pub(super) fn render_image_frame(services: &AppServices, cx: &App) -> impl IntoElement {
    let store = services.engine.read(cx);
    let cached_image = store.active_render_image();
    let decoded = store.active_decode_state().and_then(DecodeState::frame);
    let dims = decoded.map(|f| (f.width(), f.height())).unwrap_or_default();
    let blocks = decoded.and_then(|frame| Some((frame.blocks.clone()?, frame.source_bit_depth())));
    let paired = store.active_pair().is_some();
    let svc_release = services.clone();
    let vp = &services.viewport;
    let engine = services.engine.clone();
    let vp_layout = vp.clone();
    let vp_move = vp.clone();
    let vp_press = vp.clone();
    let vp_release = vp.clone();
    let vp_out = vp.clone();
    let vp_hover = vp.clone();
    let vp_scroll = vp.clone();
    let vp_pinch = vp.clone();

    div()
        .id("video-viewport")
        .relative()
        .w_full()
        .flex_1()
        .min_h_0()
        .rounded_md()
        .bg(colors::screen())
        .overflow_hidden()
        .cursor_crosshair()
        .when(vp.read(cx).video.panning(), |el| el.cursor_grabbing())
        .on_pinch(move |ev: &PinchEvent, _w, cx| {
            update_video(&vp_pinch, cx, |video| {
                video.zoom_by((1. + ev.delta).clamp(0.5, 2.), Some(ev.position));
            });
            cx.stop_propagation();
        })
        .on_scroll(move |ev: &gpui::ScrollEvent, _w, cx| {
            let delta = ev.delta.pixel_delta(px(20.));
            if cfg!(target_os = "macos") || ev.delta.precise() {
                let mut moved = false;
                update_video(&vp_scroll, cx, |video| moved = video.scroll_by(delta));
                if moved {
                    cx.stop_propagation();
                }
            } else if delta.y.abs() > px(0.1) {
                let dy = f32::from(delta.y);
                update_video(&vp_scroll, cx, |video| {
                    video.zoom_by((dy / 180.).exp().clamp(0.5, 2.), Some(ev.position));
                });
                cx.stop_propagation();
            }
        })
        .on_hover(move |inside, window, cx| {
            update_video(&vp_hover, cx, |video| {
                video.hover(inside.then(|| window.mouse_position()));
            });
        })
        .on_mouse_down(MouseButton::Left, move |ev, _w, cx| {
            update_video(&vp_press, cx, |video| video.press(ev.position));
        })
        .on_mouse_move(move |ev, _w, cx| {
            let pressed = ev.pressed_button == Some(MouseButton::Left);
            if pressed || vp_move.read(cx).video.locked.is_none() {
                update_video(&vp_move, cx, |video| {
                    if pressed {
                        video.drag_to(ev.position);
                    } else {
                        video.hover(Some(ev.position));
                    }
                });
            }
        })
        .on_mouse_up(MouseButton::Left, move |ev, _w, cx| {
            let previous = vp_release.read(cx).video.locked;
            update_video(&vp_release, cx, |video| {
                video.release_probe(Some(ev.position), paired)
            });
            if paired && previous != vp_release.read(cx).video.locked {
                paired::follow_lock(&svc_release, cx);
            }
        })
        .on_mouse_up_out(MouseButton::Left, move |_ev, _w, cx| {
            update_video(&vp_out, cx, |video| video.release(None));
        })
        .child(
            canvas(
                move |bounds, window, cx| {
                    let scale = window.scale_factor();
                    let mut video = vp_layout.read(cx).video;
                    video.layout(bounds, dims, scale);
                    if video != vp_layout.read(cx).video {
                        // Notify the readout after drawing. During prepaint GPUI
                        // records invalidations without scheduling another frame.
                        window.defer(cx, move |_, cx| {
                            update_video(&vp_layout, cx, |state| state.layout(bounds, dims, scale));
                        });
                    }
                    // Use the actual visible area after layout. At high zoom
                    // there is no need to rasterize the rest of the picture.
                    let store = engine.read(cx);
                    let overview = store
                        .active_decode_state()
                        .and_then(DecodeState::frame)
                        .and_then(|frame| blocks::overview(store, &video, frame));
                    (video, overview)
                },
                move |bounds, (video, overview), window, _cx| {
                    let (Some(img), Some(image)) = (cached_image, video.geometry()) else {
                        return;
                    };
                    // Clip via the viewport's content mask. Cropping the source texture
                    // in paint_image rounds to whole texels and shifts a magnified probe.
                    let _ = window.paint_image(
                        image.bounds,
                        image.bounds,
                        Corners::all(px(0.)),
                        img,
                        0,
                        false,
                    );
                    if let Some((map, depth)) = blocks {
                        blocks::paint(window, bounds, &video, &image, &map, depth, overview);
                        if paired
                            && let Some((x, y)) = video.locked
                            && let Some(cell) = map.prediction_at(x, y)
                        {
                            window.paint_quad(outline(
                                image.block_bounds(cell.cell),
                                colors::warning(),
                                BorderStyle::Solid,
                            ));
                        }
                    }
                    if let Some(center) = video.probe().and_then(|p| image.pixel_center(p))
                        && bounds.contains(&center)
                    {
                        let ring = Bounds::centered_at(center, size(px(12.), px(12.)));
                        let color = if video.locked.is_some() {
                            colors::warning()
                        } else {
                            colors::field()
                        };
                        let border = Bounds::centered_at(center, size(px(14.), px(14.)));
                        window.paint_quad(
                            outline(border, rgb(0x171717), BorderStyle::Solid).corner_radii(px(7.)),
                        );
                        window.paint_quad(
                            outline(ring, color, BorderStyle::Solid).corner_radii(px(6.)),
                        );
                    }
                },
            )
            .absolute()
            .size_full(),
        )
}
