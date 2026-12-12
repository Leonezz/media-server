use std::{rc::Rc, sync::Arc};

use analyzer_app::{
    AppCommand, TimelineCurveOverlay, TimelineDimension, TimelineItem, TimelineItemCategory,
};
use analyzer_core::{AnalysisSession, EntityAnchor, FrameId, FrameKind};
use gpui::{
    AnyElement, App, Corners, InteractiveElement, IntoElement, MouseButton, ParentElement,
    PathBuilder, RenderImage, ScrollDelta, StatefulInteractiveElement as _, Styled, Window,
    assets::IconName, canvas, div, fill, hsla, point, prelude::FluentBuilder, px, size,
};
use gpui_kit::component::{Icon, Sizable as _, theme::ActiveTheme as _};

use crate::{
    presenters::{
        style::StyleTarget,
        timeline::{TimelineLaneContext, TimelineLanePresenter},
    },
    slots::LaneHeightSpec,
    theme::colors,
};

pub struct UnifiedCanvasLane;

#[derive(Clone)]
struct DrawItem {
    index: usize,
    dts_ms: i64,
    pts_ms: i64,
    x_span: (f32, f32),
    height_frac: f32,
    category: TimelineItemCategory,
    is_keyframe: bool,
    is_dtx: bool,
    is_corrupted: bool,
    is_error_propagated: bool,
    has_issue: bool,
    is_selected: bool,
    is_hovered: bool,
    in_mark: bool,
    accent: gpui::Hsla,
    curve_val: Option<f32>,
    thumbnail: Option<Arc<RenderImage>>,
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

    fn render(&self, ctx: &TimelineLaneContext<'_>, _window: &mut Window, cx: &App) -> AnyElement {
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
                let accent = ctx
                    .style
                    .resolve(&StyleTarget::Frame {
                        kind: frame_kind,
                        is_corrupted: item.has_issue || item.is_corrupted,
                        is_propagated: item.is_error_propagated,
                    })
                    .accent;

                // The locate target also covers an aggregate packet whose first
                // frame differs from the selected one. Keep all sibling fragments lit.
                let is_selected = ctx.selected_idx == Some(i)
                    || (dim == TimelineDimension::Packets
                        && tab.selection.selected_packet.is_none()
                        && item.frame_id.is_some()
                        && item.frame_id == tab.selection.selected_frame);
                let in_mark =
                    mark_range.is_some_and(|range| in_marked_range(&tab.session, item, range));

                let height_frac = if item.is_dtx {
                    0.12
                } else {
                    (item.byte_len as f32 / max_bytes as f32).clamp(0.18, 1.0)
                };

                let curve_val = match curve_mode {
                    TimelineCurveOverlay::None => None,
                    TimelineCurveOverlay::BitrateKbps => {
                        let dur_ms = (item.duration_us as f32 / 1000.0).max(1.0);
                        Some((item.byte_len as f32 * 8.0) / dur_ms)
                    }
                    TimelineCurveOverlay::DeltaPtsMs => item.delta_pts_ms.map(|v| v as f32),
                    TimelineCurveOverlay::CtsMs => (item.category == TimelineItemCategory::Video)
                        .then(|| item.pts_ms.saturating_sub(item.dts_ms) as f32),
                };

                let thumbnail = if item.category == TimelineItemCategory::Video {
                    item.frame_id
                        .and_then(|fid| ctx.engine_store.thumbnail(tab.id, fid))
                } else {
                    None
                };

                DrawItem {
                    index: item.index,
                    dts_ms: item.dts_ms,
                    pts_ms: item.pts_ms,
                    x_span: (x0 * zoom, x1 * zoom),
                    height_frac,
                    category: item.category,
                    is_keyframe: item.is_keyframe,
                    is_dtx: item.is_dtx,
                    is_corrupted: item.is_corrupted,
                    is_error_propagated: item.is_error_propagated,
                    has_issue: item.has_issue,
                    is_selected,
                    is_hovered: hover_idx == Some(i),
                    in_mark,
                    accent,
                    curve_val,
                    thumbnail,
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
                let top_badge = match d.category {
                    category if card_w < 54. => {
                        let icon = match category {
                            _ if d.is_corrupted || d.has_issue => IconName::TriangleAlert,
                            TimelineItemCategory::Video if d.is_keyframe => IconName::KeyRound,
                            TimelineItemCategory::Video => IconName::Film,
                            TimelineItemCategory::Audio => IconName::AudioLines,
                            TimelineItemCategory::Config => IconName::FileCode,
                            TimelineItemCategory::Signaling => IconName::Radio,
                        };
                        Icon::new(icon)
                            .xsmall()
                            .text_color(colors::text_primary())
                            .into_any_element()
                    }
                    TimelineItemCategory::Video => {
                        let (icon, icon_color, tag) = if d.is_corrupted || d.has_issue {
                            (IconName::TriangleAlert, colors::error_crimson(), "ERR")
                        } else if d.is_keyframe {
                            (IconName::KeyRound, colors::text_primary(), "KEY")
                        } else {
                            (IconName::Film, colors::text_secondary(), "Δ")
                        };
                        div()
                            .px(px(4.0))
                            .py(px(1.0))
                            .rounded_sm()
                            .bg(hsla(0.0, 0.0, 0.04, 0.80))
                            .border_1()
                            .border_color(if d.is_selected {
                                colors::accent_blue()
                            } else {
                                colors::border()
                            })
                            .flex()
                            .items_center()
                            .gap(px(3.0))
                            .child(Icon::new(icon).xsmall().text_color(icon_color))
                            .child(
                                div()
                                    .text_size(px(9.0))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(icon_color)
                                    .child(tag),
                            )
                            .into_any_element()
                    }
                    TimelineItemCategory::Audio => {
                        let color = if d.is_corrupted || d.has_issue {
                            colors::error_crimson()
                        } else if d.is_dtx {
                            colors::text_muted()
                        } else {
                            colors::audio_emerald()
                        };
                        div()
                            .flex()
                            .items_center()
                            .gap(px(2.0))
                            .child(Icon::new(IconName::AudioLines).xsmall().text_color(color))
                            .child(
                                div()
                                    .text_size(px(9.0))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(color)
                                    .child(if d.is_dtx { "DTX" } else { "AUD" }),
                            )
                            .into_any_element()
                    }
                    TimelineItemCategory::Config => div()
                        .flex()
                        .items_center()
                        .gap(px(2.0))
                        .child(
                            Icon::new(IconName::FileCode)
                                .xsmall()
                                .text_color(colors::config_cyan()),
                        )
                        .child(
                            div()
                                .text_size(px(9.0))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(colors::config_cyan())
                                .child("CFG"),
                        )
                        .into_any_element(),
                    TimelineItemCategory::Signaling => div()
                        .flex()
                        .items_center()
                        .gap(px(2.0))
                        .child(
                            Icon::new(IconName::Radio)
                                .xsmall()
                                .text_color(colors::ebsp_purple()),
                        )
                        .child(
                            div()
                                .text_size(px(9.0))
                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                .text_color(colors::ebsp_purple())
                                .child("META"),
                        )
                        .into_any_element(),
                };

                // 2. Bottom #idx + DTS/PTS caption
                let footer_txt = match d.category {
                    _ if card_w < 72. => format!("#{}", d.index),
                    TimelineItemCategory::Video => {
                        if d.dts_ms == d.pts_ms {
                            format!("#{} {}ms", d.index, d.dts_ms)
                        } else {
                            format!("#{} D{} P{}", d.index, d.dts_ms, d.pts_ms)
                        }
                    }
                    _ => format!("#{} {}ms", d.index, d.dts_ms),
                };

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
        let vp_up = ctx.services.viewport.clone();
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
            .on_mouse_move(move |ev: &gpui::MouseMoveEvent, window, cx| {
                let (hit, drag_range_update) = {
                    let store = svc_move.engine.read(cx);
                    let tab = store.active_tab();

                    let Some(move_layout) =
                        move_layout.upgrade().filter(|layout| layout.matches(tab))
                    else {
                        return;
                    };
                    let vp = svc_move.viewport.read(cx);
                    let hit =
                        vp.hit_test_timeline_items(&move_layout.spans, total_width, ev.position);
                    let drag_range = if ev.pressed_button == Some(MouseButton::Left)
                        && let Some(start_f) = vp.timeline_drag_start_frame
                        && let Some(hit_idx) = hit
                        && let Some(end_f) = move_layout
                            .item(tab, hit_idx)
                            .and_then(|it| it.frame_id)
                            .map(|id| id.0 as usize)
                    {
                        let next_range = (start_f.min(end_f), start_f.max(end_f));
                        (tab.normalized_mark_range() != Some(next_range)).then_some(next_range)
                    } else {
                        None
                    };
                    (hit, drag_range)
                };
                // Keep the exact pointer for wheel/keyboard scrolling, but repaint only
                // when crossing a card boundary.
                svc_move.viewport.update(cx, |v, cx| {
                    v.timeline_pointer = Some(ev.position);
                    if hover_idx != hit {
                        cx.notify();
                    }
                });
                if let Some(next_range) = drag_range_update {
                    svc_move.dispatch(AppCommand::SetMarkRange(Some(next_range)), Some(window), cx);
                }
            })
            .on_mouse_down(
                MouseButton::Left,
                move |ev: &gpui::MouseDownEvent, window, cx| {
                    let hit_info = {
                        let store = svc_click.engine.read(cx);
                        let tab = store.active_tab();

                        let Some(click_layout) =
                            click_layout.upgrade().filter(|layout| layout.matches(tab))
                        else {
                            return;
                        };
                        svc_click
                            .viewport
                            .read(cx)
                            .hit_test_timeline_items(&click_layout.spans, total_width, ev.position)
                            .and_then(|idx| click_layout.item(tab, idx))
                            .map(|item| (item.anchor, item.frame_id.map(|id| id.0 as usize)))
                    };
                    if let Some((anchor, frame_idx)) = hit_info {
                        svc_click.dispatch(AppCommand::SelectAnchor(anchor), Some(window), cx);
                        if ev.modifiers.shift {
                            svc_click.viewport.update(cx, |vp, _| {
                                vp.timeline_drag_start_frame = frame_idx;
                            });
                            if let Some(f) = frame_idx {
                                svc_click.dispatch(
                                    AppCommand::SetMarkRange(Some((f, f))),
                                    Some(window),
                                    cx,
                                );
                            }
                        } else {
                            svc_click.viewport.update(cx, |vp, _| {
                                vp.timeline_drag_start_frame = None;
                            });
                        }
                    }
                },
            )
            .on_mouse_up(MouseButton::Left, move |_ev, _w, cx| {
                if vp_up.read(cx).timeline_drag_start_frame.is_some() {
                    vp_up.update(cx, |vp, _| {
                        vp.timeline_drag_start_frame = None;
                    });
                }
            })
            .on_mouse_up_out(MouseButton::Left, move |_ev, _w, cx| {
                if vp_up_out.read(cx).timeline_drag_start_frame.is_some() {
                    vp_up_out.update(cx, |vp, _| {
                        vp.timeline_drag_start_frame = None;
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
                                colors::accent_blue_dim()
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
                                    colors::accent_blue_dim(),
                                ));
                                window.paint_quad(fill(
                                    gpui::Bounds::new(
                                        point(px(card_x), px(oy)),
                                        size(px(card_w), px(2.5)),
                                    ),
                                    colors::config_cyan(),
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
                                    let bar_w = (card_w * 0.42).clamp(6.0, 26.0);
                                    let bar_x = card_x + (card_w - bar_w) * 0.5;
                                    let max_bar_h = (media_h - 22.0).max(6.0);
                                    let bar_h = if d.is_dtx {
                                        3.0
                                    } else {
                                        (d.height_frac * max_bar_h).clamp(4.0, max_bar_h)
                                    };
                                    window.paint_quad(fill(
                                        gpui::Bounds::new(
                                            point(px(bar_x), px(card_y + media_h - bar_h - 2.0)),
                                            size(px(bar_w), px(bar_h)),
                                        ),
                                        d.accent,
                                    ));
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
                                    colors::warn_amber(),
                                ));
                            }

                            // Card footer band for #idx + DTS/PTS text
                            window.paint_quad(fill(
                                gpui::Bounds::new(
                                    point(px(card_x + 1.0), px(card_y + media_h)),
                                    size(px((card_w - 2.0).max(1.0)), px(footer_h - 1.0)),
                                ),
                                if d.is_selected {
                                    hsla(217.0 / 360.0, 0.72, 0.22, 0.92)
                                } else {
                                    colors::bg_panel()
                                },
                            ));

                            // Outer border ring (2px accent blue when selected, crimson/amber on fault, subtle border otherwise)
                            let (border_col, bw) = if d.is_selected {
                                (colors::accent_blue(), 2.0)
                            } else if d.is_corrupted || d.has_issue {
                                (colors::error_crimson(), 1.5)
                            } else if d.is_error_propagated {
                                (colors::warn_amber(), 1.5)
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
                                window.paint_path(path, colors::config_cyan());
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
    use analyzer_core::demo;

    #[test]
    fn range_highlights_an_aggregate_packet_but_not_its_unmarked_frames() {
        let mut session =
            AnalysisSession::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None).unwrap();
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
