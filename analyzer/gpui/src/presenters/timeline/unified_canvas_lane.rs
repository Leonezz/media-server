use std::{rc::Rc, sync::Arc};

use analyzer_app::{TimelineDimension, TimelineItem, TimelineItemCategory};
use analyzer_core::{AnalysisSession, DiagnosticSeverity, EntityAnchor, FrameId, FrameKind};
use gpui::{
    AnyElement, App, Corners, InteractiveElement, IntoElement, MouseButton, ParentElement,
    PathBuilder, RenderImage, ScrollDelta, StatefulInteractiveElement as _, Styled, Window,
    assets::IconName, canvas, div, fill, point, prelude::FluentBuilder, px, size,
};
use gpui_kit::component::{Icon, Sizable as _, theme::ActiveTheme as _};

use crate::{
    components::slots::LaneHeightSpec,
    design::colors,
    presenters::{
        style::StyleTarget,
        timeline::{TimelineLaneContext, TimelineLanePresenter, severity_color},
    },
};

pub struct UnifiedCanvasLane;

#[derive(Clone)]
struct DrawItem {
    index: usize,
    clock: Option<String>,
    x_span: (f32, f32),
    height_frac: f32,
    category: TimelineItemCategory,
    picture: &'static str,
    severity: Option<DiagnosticSeverity>,
    is_error_propagated: bool,
    is_selected: bool,
    is_hovered: bool,
    in_mark: bool,
    accent: gpui::Hsla,
    curve_val: Option<f32>,
    thumbnail: Option<Arc<RenderImage>>,
    envelope: Option<analyzer_runtime::waveforms::Envelope>,
}

/// Fit whole values. A clipped record number or timestamp is misleading.
fn caption(index: usize, clock: Option<&str>, cells: usize) -> String {
    let id = format!("#{index}");
    if id.len() > cells {
        return String::new();
    }
    if let Some(label) = clock {
        let fits = |s: &str| id.len() + s.chars().count() < cells;
        if fits(label) {
            return format!("{id} {label}");
        }
        if let Some((_, pts)) = label.split_once(" P") {
            let short = format!("P{pts}");
            if fits(&short) {
                return format!("{id} {short}");
            }
        }
    }
    id
}

fn timeline_badge(
    category: TimelineItemCategory,
    picture: &'static str,
    severity: Option<DiagnosticSeverity>,
) -> (IconName, gpui::Hsla, &'static str) {
    if let Some(severity) = severity {
        let (icon, label) = match severity {
            DiagnosticSeverity::Error => (IconName::TriangleAlert, "ERR"),
            DiagnosticSeverity::Warning => (IconName::TriangleAlert, "WARN"),
            DiagnosticSeverity::Info => (IconName::Info, "INFO"),
        };
        return (icon, severity_color(severity), label);
    }
    match category {
        TimelineItemCategory::Video if picture == "KEY" => {
            (IconName::KeyRound, colors::picture(picture), picture)
        }
        TimelineItemCategory::Video => (IconName::Film, colors::picture(picture), picture),
        TimelineItemCategory::Audio => (IconName::AudioLines, colors::audio(), "AUD"),
        TimelineItemCategory::Config => (IconName::FileCode, colors::config(), "CFG"),
        TimelineItemCategory::Signaling => (IconName::Radio, colors::escape(), "META"),
    }
}

fn in_marked_range(
    session: &AnalysisSession,
    item: &TimelineItem,
    (start, end): (usize, usize),
) -> bool {
    let within = |id: FrameId| (start..=end).contains(&(id.0 as usize));
    // A packet can carry several frames. A frame card still represents only itself.
    match item.anchor {
        EntityAnchor::Packet(id) => session
            .packet(id)
            .is_some_and(|packet| packet.all_frame_ids().any(within)),
        _ => item.frame_id.is_some_and(within),
    }
}

impl TimelineLanePresenter for UnifiedCanvasLane {
    fn key(&self) -> &'static str {
        "unified_canvas"
    }

    fn height(&self) -> LaneHeightSpec {
        LaneHeightSpec::Flex { min: px(88.) }
    }

    fn is_visible(&self, _ctx: &TimelineLaneContext<'_>) -> bool {
        true
    }

    fn render(&self, ctx: &TimelineLaneContext<'_>, window: &mut Window, cx: &App) -> AnyElement {
        let tab = ctx.tab;
        let vp = ctx.viewport;
        let layout = ctx.layout;
        let total_width = layout.total_width;
        let max_bytes = layout.max_bytes;
        let dim = tab.timeline_dimension;
        let hover_idx = ctx.hover_idx;
        let mark_range = ctx.mark_range;
        let curve_mode = tab.timeline_curve;

        let known_vw: f32 = vp.timeline_bounds.get().size.width.into();
        let zoom = vp.timeline_zoom;
        let scroll_x = vp.timeline_scroll(total_width);
        let item_count = layout.rows.len();
        let draw_items: Vec<DrawItem> = layout
            .viewport_rows(vp)
            .map(|i| {
                let item = layout.item(tab, i).expect("layout built from this session");
                let (x0, x1) = layout.spans[i];
                let frame_kind = match item.category {
                    TimelineItemCategory::Video if item.is_keyframe => FrameKind::VideoKey,
                    TimelineItemCategory::Video => FrameKind::VideoDelta,
                    TimelineItemCategory::Audio => FrameKind::Audio,
                    TimelineItemCategory::Config => FrameKind::Config,
                    TimelineItemCategory::Signaling => FrameKind::Signaling,
                };
                let picture = item
                    .frame_id
                    .filter(|_| item.category == TimelineItemCategory::Video)
                    .and_then(|id| tab.session.frame(id))
                    .map_or("Δ", |frame| analyzer_app::frame_badge(&tab.session, frame));
                let accent = if item.category == TimelineItemCategory::Video
                    && item.severity.is_none()
                    && !item.is_error_propagated
                {
                    colors::picture(picture)
                } else {
                    ctx.style
                        .resolve(&StyleTarget::Frame {
                            kind: frame_kind,
                            severity: item.severity,
                            is_propagated: item.is_error_propagated,
                        })
                        .accent
                };

                // The locate target also covers an aggregate packet whose first
                // frame differs from the selected one. Keep all sibling fragments lit.
                let is_selected = ctx.selected_idx == Some(i)
                    || (dim == TimelineDimension::Packets
                        && tab.inspected_packet().is_none()
                        && tab
                            .inspected_frame()
                            .and_then(|id| tab.session.frame(id))
                            .is_some_and(|f| {
                                item.packet_id.is_some_and(|p| f.packet_ids.contains(&p))
                            }));
                let in_mark =
                    mark_range.is_some_and(|range| in_marked_range(&tab.session, item, range));

                // Timeline bars represent encoded size. Audio levels come from decoded PCM.
                let height_frac = (item.byte_len as f32 / max_bytes as f32).clamp(0.18, 1.0);

                let timing = item
                    .frame_id
                    .and_then(|fid| analyzer_app::TimingPoint::new(&tab.session, fid));
                let packet_time = item.packet_arrival(&tab.session);
                let clock = if let Some(us) = packet_time {
                    Some(analyzer_app::format_micros(us))
                } else {
                    timing.as_ref().and_then(|p| {
                        p.pts
                            .map(|pts| match p.dts {
                                Some(dts) if dts != pts => {
                                    format!("D{} P{}", dts / 1000, pts / 1000)
                                }
                                _ => analyzer_app::format_micros(pts),
                            })
                            .or_else(|| p.poc.map(|n| format!("POC {n}")))
                    })
                };
                let curve_val = item.curve_value(curve_mode, timing.as_ref());

                let thumbnail = if item.category == TimelineItemCategory::Video {
                    item.frame_id
                        .and_then(|fid| ctx.pictures.get(&fid).and_then(|image| image.clone()))
                } else {
                    None
                };

                DrawItem {
                    index: item.index,
                    clock,
                    x_span: (x0 * zoom, x1 * zoom),
                    height_frac,
                    category: item.category,
                    picture,
                    severity: item.severity,
                    is_error_propagated: item.is_error_propagated,
                    is_selected,
                    is_hovered: hover_idx == Some(i),
                    in_mark,
                    accent,
                    curve_val,
                    thumbnail,
                    envelope: item
                        .frame_id
                        .and_then(|id| ctx.audio.get(&id))
                        .copied()
                        .flatten(),
                }
            })
            .collect();

        let (curve_min, curve_max) = {
            let mut min_v = f32::INFINITY;
            let mut max_v = f32::NEG_INFINITY;
            for d in &draw_items {
                if let Some(v) = d.curve_val {
                    min_v = min_v.min(v);
                    max_v = max_v.max(v);
                }
            }
            if !min_v.is_finite() {
                (0.0, 1.0)
            } else if (max_v - min_v).abs() < f32::EPSILON {
                (min_v - 1.0, max_v + 1.0)
            } else {
                (min_v, max_v)
            }
        };

        let bounds_cell_prepaint = vp.timeline_bounds.clone();
        let mono_font = cx.theme().mono_font_family.clone();
        let mut caption_style = window.text_style();
        caption_style.font_family = mono_font.clone();
        let advance = f32::from(
            window
                .text_system()
                .shape_line("0".into(), px(9.), &[caption_style.to_run(1)], None)
                .width(),
        )
        .max(1.);

        // Build non-interactive Lucide badge & monospace #idx / DTS / PTS footer overlay
        // for visible fixed-width cards.
        let mut overlays: Vec<AnyElement> = Vec::new();
        if known_vw > 4.0 {
            for d in &draw_items {
                let x0 = d.x_span.0 - scroll_x;
                let x1 = d.x_span.1 - scroll_x;
                if x1 < -2.0 || x0 > known_vw + 2.0 {
                    continue;
                }
                let card_w = x1 - x0;
                if card_w < 26. {
                    continue;
                }

                // Use a single icon on compact cards, never spill onto a neighbor.
                let (icon, color, tag) = timeline_badge(d.category, d.picture, d.severity);
                let video = d.category == TimelineItemCategory::Video;
                let top_badge = if card_w < 54. || (video && tag.len() > 3 && card_w < 62.) {
                    Icon::new(icon)
                        .xsmall()
                        .text_color(if d.severity.is_some() {
                            color
                        } else {
                            colors::text_primary()
                        })
                        .into_any_element()
                } else {
                    div()
                        .flex()
                        .items_center()
                        .gap(px(2.0))
                        .when(video, |el| {
                            el.px(px(4.0))
                                .py(px(1.0))
                                .rounded_sm()
                                .bg(colors::bg_panel().opacity(0.94))
                                .border_1()
                                .border_color(if d.is_selected {
                                    colors::field()
                                } else {
                                    colors::border()
                                })
                                .gap(px(3.0))
                        })
                        .child(Icon::new(icon).xsmall().text_color(color))
                        .child(
                            div()
                                .text_size(px(9.0))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(color)
                                .child(tag),
                        )
                        .into_any_element()
                };

                // 2. Bottom #idx + DTS/PTS caption
                let footer_txt = caption(
                    d.index,
                    d.clock.as_deref(),
                    ((card_w - 9.) / advance) as usize,
                );

                overlays.push(
                    div()
                        .absolute()
                        .left(px(x0))
                        .top(px(4.0))
                        .w(px(card_w))
                        .overflow_hidden()
                        .bottom(px(6.0))
                        .px(px(4.0))
                        .py(px(3.0))
                        .flex()
                        .flex_col()
                        .justify_between()
                        .child(
                            div()
                                .w_full()
                                .flex()
                                .items_center()
                                .when(d.category != TimelineItemCategory::Video, |el| {
                                    el.justify_center()
                                })
                                .child(top_badge),
                        )
                        .child(
                            div()
                                .w_full()
                                .font_family(mono_font.clone())
                                .text_size(px(9.0))
                                .text_color(if d.is_selected {
                                    colors::text_primary()
                                } else {
                                    colors::text_secondary()
                                })
                                .truncate()
                                .when(d.category != TimelineItemCategory::Video, |el| {
                                    el.text_center()
                                })
                                .child(footer_txt),
                        )
                        .into_any_element(),
                );
            }
        }

        let move_layout = Rc::downgrade(layout);
        let click_layout = move_layout.clone();
        let svc_move = ctx.services.clone();
        let svc_click = ctx.services.clone();
        let release_layout = click_layout.clone();
        let svc_up = ctx.services.clone();
        let vp_up_out = ctx.services.viewport.clone();
        let vp_scroll = ctx.services.viewport.clone();
        let vp_pinch = ctx.services.viewport.clone();
        let vp_hover = ctx.services.viewport.clone();

        div()
            .id("unified-timeline-canvas")
            .relative()
            .size_full()
            .overflow_hidden()
            .cursor_pointer()
            .on_hover(move |inside, window, cx| {
                let pointer = inside.then(|| window.mouse_position());
                if vp_hover.read(cx).timeline_pointer != pointer {
                    vp_hover.update(cx, |vp, cx| {
                        vp.timeline_pointer = pointer;
                        cx.notify();
                    });
                }
            })
            .on_mouse_move(move |ev: &gpui::MouseMoveEvent, _, cx| {
                let store = svc_move.engine.read(cx);
                let tab = store.active_tab();
                let Some(layout) = move_layout.upgrade().filter(|layout| layout.matches(tab))
                else {
                    return;
                };
                let vp = svc_move.viewport.read(cx);
                let hit = vp.hit_test_timeline_items(&layout.spans, total_width, ev.position);
                let gesture = if ev.pressed_button == Some(MouseButton::Left) {
                    match (vp.timeline_gesture, hit.and_then(|i| layout.item(tab, i))) {
                        (Some(gesture), Some(item)) => gesture.moved(tab, item),
                        (gesture, _) => gesture,
                    }
                } else {
                    None
                };
                svc_move.viewport.update(cx, |vp, cx| {
                    vp.timeline_pointer = Some(ev.position);
                    if hover_idx != hit || vp.timeline_gesture != gesture {
                        vp.timeline_gesture = gesture;
                        cx.notify();
                    }
                });
            })
            .on_mouse_down(
                MouseButton::Left,
                move |ev: &gpui::MouseDownEvent, _, cx| {
                    let store = svc_click.engine.read(cx);
                    let tab = store.active_tab();
                    let Some(layout) = click_layout.upgrade().filter(|l| l.matches(tab)) else {
                        return;
                    };
                    let gesture = svc_click
                        .viewport
                        .read(cx)
                        .hit_test_timeline_items(&layout.spans, total_width, ev.position)
                        .and_then(|i| layout.item(tab, i))
                        .map(|item| {
                            crate::stores::viewport::TimelineGesture::start(
                                tab,
                                item,
                                ev.modifiers.shift,
                            )
                        });
                    svc_click.viewport.update(cx, |vp, cx| {
                        vp.timeline_gesture = gesture;
                        cx.notify();
                    });
                },
            )
            .on_mouse_up(MouseButton::Left, move |ev, w, cx| {
                let Some(gesture) = svc_up.viewport.update(cx, |vp, cx| {
                    let gesture = vp.timeline_gesture.take();
                    if gesture.is_some() {
                        cx.notify()
                    }
                    gesture
                }) else {
                    return;
                };
                let tab = svc_up.engine.read(cx).active_tab();
                let Some(layout) = release_layout.upgrade().filter(|l| l.matches(tab)) else {
                    return;
                };
                let command = svc_up
                    .viewport
                    .read(cx)
                    .hit_test_timeline_items(&layout.spans, total_width, ev.position)
                    .and_then(|i| layout.item(tab, i))
                    .and_then(|item| gesture.finish(tab, item));
                if let Some(command) = command {
                    svc_up.dispatch(command, Some(w), cx);
                }
            })
            .on_mouse_up_out(MouseButton::Left, move |_, _, cx| {
                if vp_up_out.read(cx).timeline_gesture.is_some() {
                    vp_up_out.update(cx, |vp, cx| {
                        vp.timeline_gesture = None;
                        cx.notify();
                    });
                }
            })
            .on_pinch(move |ev, _, cx| {
                vp_pinch.update(cx, |vp, cx| {
                    let x = f32::from(ev.position.x - vp.timeline_bounds.get().origin.x);
                    vp.zoom_timeline_at(vp.timeline_zoom * (1. + ev.delta), x, total_width);
                    cx.notify();
                });
                cx.stop_propagation();
            })
            .on_scroll(move |ev: &gpui::ScrollEvent, _w, cx| {
                let (dx, dy): (f32, f32) = match ev.delta {
                    ScrollDelta::Pixels(p) => (p.x.into(), p.y.into()),
                    ScrollDelta::Lines(l) => (l.x * 36.0, l.y * 36.0),
                };
                let delta = if dx.abs() >= dy.abs() { dx } else { dy };
                if delta.abs() > 0.1 {
                    vp_scroll.update(cx, |vp, cx| {
                        if ev.modifiers.control || ev.modifiers.platform {
                            let x = f32::from(ev.position.x - vp.timeline_bounds.get().origin.x);
                            let factor = (delta / 200.).exp().clamp(0.5, 2.);
                            vp.zoom_timeline_at(vp.timeline_zoom * factor, x, total_width);
                        } else {
                            vp.scroll_timeline_by(-delta, total_width);
                        }
                        cx.notify();
                    });
                    cx.stop_propagation();
                }
            })
            .child(
                canvas(
                    move |bounds, window, _cx| {
                        if bounds_cell_prepaint.replace(bounds) != bounds {
                            window.request_animation_frame();
                        }
                    },
                    move |bounds, _, window, _cx| {
                        let ox: f32 = bounds.origin.x.into();
                        let oy: f32 = bounds.origin.y.into();
                        let vw: f32 = bounds.size.width.into();
                        let vh: f32 = bounds.size.height.into();
                        if vw <= 2.0 || vh <= 2.0 {
                            return;
                        }

                        if item_count == 0 {
                            return;
                        }

                        let card_y = oy + 4.0;
                        let card_h = (vh - 10.0).max(24.0);
                        let footer_h = 16.0f32.min(card_h * 0.35);
                        let media_h = (card_h - footer_h).max(8.0);
                        let mut curve_pts: Vec<gpui::Point<gpui::Pixels>> = Vec::new();

                        for d in &draw_items {
                            let x0 = d.x_span.0 - scroll_x;
                            let x1 = d.x_span.1 - scroll_x;
                            if x1 < -2.0 || x0 > vw + 2.0 {
                                continue;
                            }
                            let card_w = (x1 - x0).max(4.0);
                            let card_x = ox + x0;
                            let cx_px = card_x + card_w * 0.5;

                            // Card backing surface
                            let bg_col = if d.is_selected {
                                colors::field_dim()
                            } else if d.is_hovered {
                                colors::bg_elevated()
                            } else if d.category == TimelineItemCategory::Config
                                || d.category == TimelineItemCategory::Signaling
                            {
                                colors::bg_panel()
                            } else {
                                colors::bg_canvas()
                            };
                            window.paint_quad(fill(
                                gpui::Bounds::new(
                                    point(px(card_x), px(card_y)),
                                    size(px(card_w), px(card_h)),
                                ),
                                bg_col,
                            ));

                            // Keep the range above the card. Audio, config and warning
                            // stripes all use the top of the card itself.
                            if d.in_mark {
                                window.paint_quad(fill(
                                    gpui::Bounds::new(
                                        point(px(card_x), px(card_y)),
                                        size(px(card_w), px(card_h)),
                                    ),
                                    colors::field_dim(),
                                ));
                                window.paint_quad(fill(
                                    gpui::Bounds::new(
                                        point(px(card_x), px(oy)),
                                        size(px(card_w), px(2.5)),
                                    ),
                                    colors::config(),
                                ));
                            }

                            // Media area content (thumbnail or compact meter)
                            match d.category {
                                TimelineItemCategory::Video => {
                                    if let Some(thumb) = d.thumbnail.clone() {
                                        let pad = 2.0f32;
                                        let img_bounds = gpui::Bounds::new(
                                            point(px(card_x + pad), px(card_y + pad)),
                                            size(
                                                px((card_w - pad * 2.0).max(2.0)),
                                                px((media_h - pad).max(2.0)),
                                            ),
                                        );
                                        let _ = window.paint_image(
                                            img_bounds,
                                            gpui::ObjectFit::Contain
                                                .get_bounds(img_bounds, thumb.size(0)),
                                            Corners::all(px(2.5)),
                                            thumb,
                                            0,
                                            false,
                                        );
                                    } else {
                                        let bar_h = (d.height_frac * (media_h - 8.0)).max(6.0);
                                        window.paint_quad(fill(
                                            gpui::Bounds::new(
                                                point(
                                                    px(card_x + 4.0),
                                                    px(card_y + media_h - bar_h - 2.0),
                                                ),
                                                size(px((card_w - 8.0).max(2.0)), px(bar_h)),
                                            ),
                                            d.accent,
                                        ));
                                    }
                                }
                                TimelineItemCategory::Audio => {
                                    window.paint_quad(fill(
                                        gpui::Bounds::new(
                                            point(px(card_x), px(card_y)),
                                            size(px(card_w), px(2.0)),
                                        ),
                                        d.accent,
                                    ));
                                    if dim == TimelineDimension::Packets {
                                        let bar_w = (card_w * 0.42).clamp(6.0, 26.0);
                                        let bar_x = card_x + (card_w - bar_w) * 0.5;
                                        let max_bar_h = (media_h - 22.0).max(6.0);
                                        let bar_h =
                                            (d.height_frac * max_bar_h).clamp(4.0, max_bar_h);
                                        window.paint_quad(fill(
                                            gpui::Bounds::new(
                                                point(
                                                    px(bar_x),
                                                    px(card_y + media_h - bar_h - 2.0),
                                                ),
                                                size(px(bar_w), px(bar_h)),
                                            ),
                                            d.accent,
                                        ));
                                    } else if let Some(peaks) = d.envelope {
                                        // A fixed, linear full-scale envelope. Do not normalize
                                        // individual frames or turn a decode failure into silence.
                                        let width = (card_w - 8.).max(1.);
                                        let max_bins = (width / 1.5).floor().max(1.) as usize;
                                        let bins = max_bins.min(peaks.len());
                                        let pitch = width / bins as f32;
                                        let h = (media_h - 23.).max(1.);
                                        let center = card_y + 19. + h / 2.;
                                        window.paint_quad(fill(
                                            gpui::Bounds::new(
                                                point(px(card_x + 4.), px(center - 0.5)),
                                                size(px(width), px(1.)),
                                            ),
                                            d.accent.opacity(0.55),
                                        ));
                                        for i in 0..bins {
                                            let peak = peaks[i * peaks.len() / bins
                                                ..(i + 1) * peaks.len() / bins]
                                                .iter()
                                                .copied()
                                                .fold(0., f32::max);
                                            let amp = (peak.min(1.) * h / 2.).max(0.5);
                                            window.paint_quad(fill(
                                                gpui::Bounds::new(
                                                    point(
                                                        px(card_x + 4. + i as f32 * pitch),
                                                        px(center - amp),
                                                    ),
                                                    size(px((pitch - 0.5).max(1.)), px(amp * 2.)),
                                                ),
                                                d.accent,
                                            ));
                                        }
                                    }
                                }
                                TimelineItemCategory::Config | TimelineItemCategory::Signaling => {
                                    window.paint_quad(fill(
                                        gpui::Bounds::new(
                                            point(px(card_x), px(card_y)),
                                            size(px(card_w), px(2.5)),
                                        ),
                                        d.accent,
                                    ));
                                }
                            }

                            // Propagated error top amber stripe
                            if d.is_error_propagated {
                                window.paint_quad(fill(
                                    gpui::Bounds::new(
                                        point(px(card_x), px(card_y)),
                                        size(px(card_w), px(3.0)),
                                    ),
                                    colors::warning(),
                                ));
                            }

                            // Card footer band for #idx + DTS/PTS text
                            window.paint_quad(fill(
                                gpui::Bounds::new(
                                    point(px(card_x + 1.0), px(card_y + media_h)),
                                    size(px((card_w - 2.0).max(1.0)), px(footer_h - 1.0)),
                                ),
                                if d.is_selected {
                                    colors::selected()
                                } else {
                                    colors::bg_panel()
                                },
                            ));

                            // Outer border ring (2px accent blue when selected, crimson/amber on fault, subtle border otherwise)
                            let (border_col, bw) = if d.is_selected {
                                (colors::field(), 2.0)
                            } else if d.is_error_propagated
                                && d.severity != Some(DiagnosticSeverity::Error)
                            {
                                (colors::warning(), 1.5)
                            } else if let Some(severity) = d.severity {
                                (severity_color(severity), 1.5)
                            } else if d.is_hovered {
                                (colors::text_secondary(), 1.0)
                            } else {
                                (colors::border(), 1.0)
                            };
                            paint_rect_border(
                                window, card_x, card_y, card_w, card_h, bw, border_col,
                            );

                            if let Some(cv) = d.curve_val {
                                let norm =
                                    ((cv - curve_min) / (curve_max - curve_min)).clamp(0.0, 1.0);
                                let py = card_y + media_h - 3.0 - norm * (media_h - 8.0).max(4.0);
                                curve_pts.push(point(px(cx_px), px(py)));
                            }
                        }

                        if curve_pts.len() >= 2 {
                            let mut pb = PathBuilder::stroke(px(1.5));
                            pb.move_to(curve_pts[0]);
                            for pt in &curve_pts[1..] {
                                pb.line_to(*pt);
                            }
                            if let Ok(path) = pb.build() {
                                window.paint_path(path, colors::config());
                            }
                        }

                        // Subtle horizontal scroll indicator thumb at the very bottom when scrollable
                        let content_width = total_width * zoom;
                        if content_width > vw + 1.0 {
                            let track_y = oy + vh - 3.5;
                            window.paint_quad(fill(
                                gpui::Bounds::new(
                                    point(px(ox), px(track_y)),
                                    size(px(vw), px(2.5)),
                                ),
                                colors::bg_canvas(),
                            ));
                            let thumb_w = ((vw / content_width) * vw).max(28.0).min(vw);
                            let max_scroll = (content_width - vw).max(1.0);
                            let thumb_x = ox + (scroll_x / max_scroll) * (vw - thumb_w);
                            window.paint_quad(fill(
                                gpui::Bounds::new(
                                    point(px(thumb_x), px(track_y)),
                                    size(px(thumb_w), px(2.5)),
                                ),
                                colors::border_bright(),
                            ));
                        }
                    },
                )
                .size_full(),
            )
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .overflow_hidden()
                    .children(overlays),
            )
            .into_any_element()
    }
}

#[allow(clippy::too_many_arguments)]
fn paint_rect_border(
    window: &mut Window,
    x: f32,
    y: f32,
    w: f32,
    h: f32,
    bw: f32,
    color: gpui::Hsla,
) {
    // Top
    window.paint_quad(fill(
        gpui::Bounds::new(point(px(x), px(y)), size(px(w), px(bw))),
        color,
    ));
    // Bottom
    window.paint_quad(fill(
        gpui::Bounds::new(point(px(x), px(y + h - bw)), size(px(w), px(bw))),
        color,
    ));
    // Left
    window.paint_quad(fill(
        gpui::Bounds::new(point(px(x), px(y)), size(px(bw), px(h))),
        color,
    ));
    // Right
    window.paint_quad(fill(
        gpui::Bounds::new(point(px(x + w - bw), px(y)), size(px(bw), px(h))),
        color,
    ));
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_app::{SessionId, SessionState};
    use analyzer_inputs::demo;

    #[test]
    fn filmstrip_fits_whole_values_and_distinguishes_b_frames() {
        let clock = Some("D1794954 P1794988");
        assert_eq!(caption(137861, clock, 26), "#137861 D1794954 P1794988");
        assert_eq!(caption(137861, clock, 18), "#137861 P1794988");
        assert_eq!(caption(137861, clock, 10), "#137861");
        assert_eq!(caption(137861, clock, 5), "");
        let (_, color, tag) = timeline_badge(TimelineItemCategory::Video, "B", None);
        assert_eq!((color, tag), (colors::bidirectional(), "B"));
    }

    #[test]
    fn diagnostic_badges_override_media_kind_without_promoting_warnings() {
        use DiagnosticSeverity::*;
        for category in [
            TimelineItemCategory::Video,
            TimelineItemCategory::Audio,
            TimelineItemCategory::Signaling,
        ] {
            for (level, color, label) in [
                (Error, colors::danger(), "ERR"),
                (Warning, colors::warning(), "WARN"),
                (Info, colors::config(), "INFO"),
            ] {
                let (_, actual_color, actual_label) = timeline_badge(category, "KEY", Some(level));
                assert_eq!((actual_color, actual_label), (color, label));
            }
        }
        assert_eq!(
            timeline_badge(TimelineItemCategory::Video, "KEY", None).2,
            "KEY"
        );
    }

    #[test]
    fn range_highlights_an_aggregate_packet_but_not_its_unmarked_frames() {
        let mut session =
            analyzer_inputs::Inputs::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None)
                .unwrap();
        let packet = session.frames[3].packet_ids[0].0 as usize;
        session.packets[packet].extra_frame_ids.push(FrameId(4));
        let (tab, _) = SessionState::new(SessionId(1), "demo".into(), None, false, session);
        let items = &tab.timeline_model;
        let marked = |item| in_marked_range(&tab.session, item, (4, 4));
        assert!(marked(&items.packet_items[packet]));
        assert!(marked(&items.frame_items[4]));
        assert!(!marked(&items.frame_items[3]));
    }
}
