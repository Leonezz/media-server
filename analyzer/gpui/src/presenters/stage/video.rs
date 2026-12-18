mod blocks;
mod dependencies;
mod filters;
mod matrix;
mod paired;
mod prediction;
mod reconstruction;
mod references;

use analyzer_app::AppCommand;
use analyzer_app::{StageDataKind, VideoMetaSummary, project_reference_graph};
use analyzer_core::EntityAnchor;
use analyzer_decode::{ChannelView, DecodeState};
use gpui::{
    AnyElement, App, BorderStyle, Bounds, Corners, Entity, InteractiveElement, IntoElement,
    MouseButton, ParentElement, PinchEvent, ScrollDelta, StatefulInteractiveElement as _, Styled,
    Window, assets::IconName, canvas, div, outline, prelude::FluentBuilder, px, rgb, size,
};
use gpui_kit::component::{
    Disableable as _, Selectable as _, Sizable as _,
    button::{Button, ButtonGroup, ButtonVariants as _},
    separator::Separator,
    tooltip::Tooltip,
};

use crate::{
    actions::{ResetZoom, ToggleHistogram, ZoomIn, ZoomOut},
    components::StatusBadge,
    presenters::{
        registry::{StagePresenter, StageRenderContext},
        stage::render_entity_diagnostics,
    },
    slots::{StageShell, StageSlotContribution},
    stores::{AppServices, ViewportStore, viewport::VideoViewport},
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
    let store = services.engine.read(cx);
    let active_channel = store.active_channel_view();
    let show_hist = vp.show_histogram;
    let zoom = vp.video.zoom;

    let decoded = store.active_decode_state().and_then(DecodeState::frame);
    let dim_str = decoded
        .map(|f| (f.width, f.height))
        .or(meta.dimensions)
        .map(|(w, h)| format!("{w}×{h}"))
        .unwrap_or_else(|| "—".to_owned());
    let zoom_label = zoom
        .filter(|&z| z != 1.)
        .map_or_else(String::new, |z| format!("{:.0}% · ", z * 100.));
    let conversion = decoded
        .filter(|f| f.source_bit_depth > 8)
        .map_or_else(String::new, |f| format!("{}→8 bit · ", f.source_bit_depth));
    let right_info = format!(
        "{conversion}{zoom_label}{dim_str} · {} · {} · GOP #{}",
        meta.kind_badge, meta.codec, meta.gop_index
    );

    let vp_hist = services.viewport.clone();
    let vp_reset = services.viewport.clone();
    let vp_actual = services.viewport.clone();

    let tab = store.active_tab();
    let StageDataKind::Video { frame_id, .. } = tab.stage_data else {
        return div().into_any_element();
    };
    if let Some(view) = store.active_prediction() {
        return prediction::render(services, view, contributions, cx);
    }
    let graph = project_reference_graph(&tab.session, frame_id, &tab.selection.lineage_stack);
    let usage = store.active_reference_usage();
    if let Some(graph) = &graph
        && let Some(view) = vp
            .video
            .reference_graph
            .filter(|view| view.source == tab.session.source_id)
    {
        return references::render_graph(services, tab, graph, usage, view, contributions, cx);
    }
    let (track_id, nalu_chips) = {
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
    if let Some(graph) = &graph {
        body = body.child(references::render_strip(services, tab, graph, usage, cx));
    } else if let Some(reason) = tab.session.reference_error(frame_id) {
        let label = format!("References unavailable · {reason}");
        body = body.child(
            div()
                .id("video-reference-error")
                .w_full()
                .flex_none()
                .truncate()
                .text_xs()
                .text_color(colors::text_secondary())
                .child(label.clone())
                .tooltip(move |window, cx| Tooltip::new(label.clone()).build(window, cx)),
        );
    }
    if let Some(diag) = diag_card {
        body = body.child(diag);
    }
    let body = body.child(render_viewport_content(services, cx));

    let mut shell = StageShell::new(body)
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
                        .label("Fit")
                        .selected(zoom.is_none())
                        .tooltip_with_action(
                            "Fit and center the picture",
                            &ResetZoom,
                            Some("AnalyzerWorkbench"),
                        )
                        .on_click(move |_ev, _w, cx| {
                            vp_reset.update(cx, |state, cx| {
                                state.video.fit();
                                cx.notify();
                            });
                        }),
                )
                .child(
                    Button::new("zoom-actual")
                        .label("1:1")
                        .selected(zoom == Some(1.))
                        .disabled(decoded.is_none())
                        .tooltip("One screen pixel per video pixel · Center on a locked probe")
                        .on_click(move |_ev, _w, cx| {
                            update_video(&vp_actual, cx, VideoViewport::actual_size);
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
        );
    if let Some(frame) = decoded {
        if frame.blocks.is_some() {
            shell = shell.header_left(blocks::buttons(
                services,
                &vp.video,
                vp.compact_overlay.get(),
            ));
        } else if let Some(reason) = frame.block_error.clone() {
            shell = shell.header_left(
                div()
                    .id("video-blocks-unavailable")
                    .text_xs()
                    .whitespace_nowrap()
                    .text_color(colors::text_secondary())
                    .child("Blocks unavailable")
                    .tooltip(move |window, cx| Tooltip::new(reason.clone()).build(window, cx)),
            );
        }
    }
    let shell = shell
        .header_right(
            div()
                .min_w_0()
                .truncate()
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
        Some(DecodeState::Ready(frame)) => paired::render(services, frame, cx)
            .unwrap_or_else(|| render_image_frame(services, cx).into_any_element()),
        None => div()
            .text_xs()
            .text_color(colors::text_muted())
            .child("Decoding video frame...")
            .into_any_element(),
    }
}

fn update_video(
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

fn render_image_frame(services: &AppServices, cx: &App) -> impl IntoElement {
    let store = services.engine.read(cx);
    let cached_image = store.active_render_image();
    let decoded = store.active_decode_state().and_then(DecodeState::frame);
    let dims = decoded.map(|f| (f.width, f.height)).unwrap_or_default();
    let blocks = decoded.and_then(|frame| Some((frame.blocks.clone()?, frame.source_bit_depth)));
    let paired = store.active_reference().is_some();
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
        .bg(colors::bg_panel())
        .border_1()
        .border_color(colors::border())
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
            let dy = match ev.delta {
                ScrollDelta::Pixels(p) => f32::from(p.y),
                ScrollDelta::Lines(l) => l.y * 20.,
            };
            if dy.abs() > 0.1 {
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
                                colors::warn_amber(),
                                BorderStyle::Solid,
                            ));
                        }
                    }
                    if let Some(center) = video.probe().and_then(|p| image.pixel_center(p))
                        && bounds.contains(&center)
                    {
                        let ring = Bounds::centered_at(center, size(px(12.), px(12.)));
                        let color = if video.locked.is_some() {
                            colors::warn_amber()
                        } else {
                            colors::accent_blue()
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

fn render_probe_and_histogram(services: &AppServices, cx: &App) -> impl IntoElement {
    let store = services.engine.read(cx);
    let vp = services.viewport.read(cx);
    let decoded = store.active_decode_state().and_then(DecodeState::frame);
    let sample = decoded.and_then(|frame| {
        let (x, y) = vp.video.probe()?;
        frame.probe_pixel(x, y)
    });
    let hist = if vp.show_histogram {
        store.active_histogram()
    } else {
        None
    };
    let locked = vp.video.locked.is_some();
    let trace_point = vp.video.locked.filter(|_| {
        store.engine.secondary_tab().is_none()
            && matches!(store.active_decode_state(), Some(DecodeState::Ready(frame)) if frame.blocks.is_some())
    });
    let engine = services.engine.clone();
    let vp_unlock = services.viewport.clone();
    let vp_center = services.viewport.clone();

    div()
        .w_full()
        .bg(colors::bg_panel())
        .border_t_1()
        .border_color(colors::border())
        .px_3()
        .py_1()
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .id("video-probe-controls")
                .w_full()
                .h(px(24.))
                .flex_none()
                .overflow_x_scroll()
                .flex()
                .items_center()
                .gap_2()
                .text_xs()
                .when_some(sample, |el, pixel| {
                    let swatch = u32::from_be_bytes([0, pixel.r, pixel.g, pixel.b]);
                    let values = format!(
                        "#{swatch:06X} · YUV {} {} {} · RGB ≈ {} {} {}",
                        pixel.luma_y, pixel.chroma_u, pixel.chroma_v, pixel.r, pixel.g, pixel.b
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
                                colors::warn_amber()
                            } else {
                                colors::text_primary()
                            })
                            .child(format!("({}, {})", pixel.x, pixel.y)),
                    )
                    .child(
                        div()
                            .id("probe-values")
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
                            .child(
                                "Hover to sample · Click to lock · Scroll to zoom · Drag to pan",
                            ),
                    )
                })
                .when_some(trace_point, |el, point| {
                    el.child(
                        Button::new("trace-prediction")
                            .flex_none()
                            .label("Trace pixel")
                            .tooltip(
                                "Inspect prediction, reconstruction, loop filters and sample dependencies",
                            )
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
                            .label("Center")
                            .tooltip("Bring the locked pixel into view")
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
                            .label("Unlock")
                            .tooltip("Resume sampling under the pointer")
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
            |el, row| el.child(row),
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
