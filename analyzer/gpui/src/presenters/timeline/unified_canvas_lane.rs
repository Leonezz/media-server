use std::{ops::Range, sync::Arc};

use analyzer_app::{AppCommand, SessionState, TimelineCurveOverlay, TimelineDimension};
use analyzer_core::{FrameKind, TimelineItem, TimelineItemCategory};
use gpui::{
    AnyElement, Corners, InteractiveElement, IntoElement, MouseButton, ParentElement, PathBuilder,
    PinchEvent, RenderImage, ScrollDelta, Styled, Window, assets::IconName, canvas, div, fill,
    hsla, point, px, size,
};
use gpui_kit::component::{Icon, Sizable as _};

use crate::{
    presenters::{
        style::StyleTarget,
        timeline::{TimelineLaneContext, TimelineLanePresenter},
    },
    slots::LaneHeightSpec,
    theme::colors,
};

pub struct UnifiedCanvasLane;

/// Collect filtered items, max byte size (for bar scaling), and total time span (for TimeProportional).
pub fn filtered_timeline_items(tab: &SessionState) -> (Vec<&TimelineItem>, usize, Range<i64>) {
    let tl = &tab.timeline_model;
    let (raw, span) = match tab.timeline_dimension {
        TimelineDimension::Frames => (&tl.frame_items, tl.frame_span_us.clone()),
        TimelineDimension::Packets => (&tl.packet_items, tl.packet_span_us.clone()),
    };
    let filtered: Vec<&TimelineItem> = raw
        .iter()
        .filter(|item| {
            tab.timeline_type_filter.matches(item.category)
                && !item
                    .track_id
                    .is_some_and(|tid| tab.hidden_tracks.contains(&tid))
        })
        .collect();
    let max_bytes = filtered
        .iter()
        .map(|i| i.byte_len)
        .max()
        .unwrap_or(1)
        .max(1);
    (filtered, max_bytes, span)
}

#[derive(Clone)]
struct DrawItem {
    u_bounds: (f32, f32),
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

impl TimelineLanePresenter for UnifiedCanvasLane {
    fn key(&self) -> &'static str {
        "unified_canvas"
    }

    fn height(&self) -> LaneHeightSpec {
        LaneHeightSpec::Flex { min: px(82.) }
    }

    fn is_visible(&self, _ctx: &TimelineLaneContext<'_>) -> bool {
        true
    }

    fn render(&self, ctx: &TimelineLaneContext<'_>, _window: &mut Window) -> AnyElement {
        let tab = ctx.tab;
        let vp = ctx.viewport;
        let (items, max_bytes, span_us) = filtered_timeline_items(tab);
        let axis = tab.timeline_axis;
        let dim = tab.timeline_dimension;
        let hover_idx = vp.timeline_hover_idx;
        let mark_range = ctx.mark_range;
        let curve_mode = tab.timeline_curve;

        let item_count = items.len();
        let draw_items: Vec<DrawItem> = items
            .iter()
            .enumerate()
            .map(|(i, item)| {
                let (u0, u1) = vp.timeline_item_norm_span(&items, i, axis, &span_us);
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

                let is_selected = match dim {
                    TimelineDimension::Frames => {
                        item.frame_id.is_some() && item.frame_id == tab.selected_frame
                    }
                    TimelineDimension::Packets => {
                        (item.packet_id.is_some() && item.packet_id == tab.selected_packet)
                            || (tab.selected_packet.is_none()
                                && item.frame_id.is_some()
                                && item.frame_id == tab.selected_frame)
                    }
                };
                let in_mark = item.frame_id.is_some_and(|fid| {
                    mark_range.is_some_and(|(s, e)| (fid.0 as usize) >= s && (fid.0 as usize) <= e)
                });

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
                    TimelineCurveOverlay::DeltaPtsMs => {
                        let ts_ms = item.timestamp_us / 1000;
                        tab.timeline_model
                            .overlay_series
                            .delta_pts_ms
                            .iter()
                            .find(|(t, _)| *t == ts_ms)
                            .map(|(_, v)| *v)
                    }
                    TimelineCurveOverlay::CtsMs => {
                        let ts_ms = item.timestamp_us / 1000;
                        tab.timeline_model
                            .overlay_series
                            .cts_ms
                            .iter()
                            .find(|(t, _)| *t == ts_ms)
                            .map(|(_, v)| *v)
                    }
                };

                let thumbnail = if item.category == TimelineItemCategory::Video {
                    item.frame_id
                        .and_then(|fid| ctx.engine_store.thumbnail(tab.id, fid))
                } else {
                    None
                };

                DrawItem {
                    u_bounds: (u0, u1),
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
        let bounds_cell_paint = vp.timeline_bounds.clone();
        let known_vw: f32 = vp.timeline_bounds.get().size.width.into();

        // Build clean Lucide icon badges positioned over visible timeline slots (non-interactive overlay).
        let mut icon_badges: Vec<AnyElement> = Vec::new();
        if known_vw > 4.0 {
            let mut last_badge_x = -100.0f32;
            for d in &draw_items {
                let x0 = d.u_bounds.0 * known_vw;
                let x1 = (d.u_bounds.1 * known_vw).max(x0 + 2.0);
                if x1 < 0.0 || x0 > known_vw {
                    continue;
                }
                let cell_w = x1 - x0;
                if cell_w < 16.0 {
                    continue;
                }
                if x0 - last_badge_x < 18.0 && !d.is_selected && !d.has_issue && !d.is_keyframe {
                    continue;
                }

                match d.category {
                    TimelineItemCategory::Video => {
                        let (icon, icon_color, tag) = if d.is_corrupted || d.has_issue {
                            (IconName::TriangleAlert, colors::error_crimson(), "ERR")
                        } else if d.is_keyframe {
                            (IconName::KeyRound, colors::text_primary(), "IDR")
                        } else {
                            (IconName::Film, colors::text_secondary(), "P")
                        };
                        let badge_x = (x0 + 3.0).clamp(0.0, (known_vw - 24.0).max(0.0));
                        last_badge_x = badge_x;
                        let mut badge = div()
                            .absolute()
                            .left(px(badge_x))
                            .top(px(6.0))
                            .px(px(3.0))
                            .py(px(1.0))
                            .rounded_sm()
                            .bg(hsla(0.0, 0.0, 0.05, 0.78))
                            .border_1()
                            .border_color(if d.is_selected {
                                colors::accent_blue()
                            } else {
                                colors::border()
                            })
                            .flex()
                            .items_center()
                            .gap(px(2.0))
                            .child(Icon::new(icon).xsmall().text_color(icon_color));
                        if cell_w >= 44.0 {
                            badge = badge.child(
                                div()
                                    .text_size(px(9.0))
                                    .font_weight(gpui::FontWeight::SEMIBOLD)
                                    .text_color(icon_color)
                                    .child(tag),
                            );
                        }
                        icon_badges.push(badge.into_any_element());
                    }
                    TimelineItemCategory::Audio => {
                        let icon_cx =
                            (x0 + cell_w * 0.5 - 8.0).clamp(0.0, (known_vw - 16.0).max(0.0));
                        last_badge_x = icon_cx;
                        let color = if d.is_corrupted || d.has_issue {
                            colors::error_crimson()
                        } else if d.is_dtx {
                            colors::text_muted()
                        } else {
                            colors::audio_emerald()
                        };
                        icon_badges.push(
                            div()
                                .absolute()
                                .left(px(icon_cx))
                                .top(px(8.0))
                                .child(Icon::new(IconName::AudioLines).xsmall().text_color(color))
                                .into_any_element(),
                        );
                    }
                    TimelineItemCategory::Config => {
                        let icon_cx =
                            (x0 + cell_w * 0.5 - 8.0).clamp(0.0, (known_vw - 16.0).max(0.0));
                        last_badge_x = icon_cx;
                        icon_badges.push(
                            div()
                                .absolute()
                                .left(px(icon_cx))
                                .top(px(8.0))
                                .child(
                                    Icon::new(IconName::FileCode)
                                        .xsmall()
                                        .text_color(colors::config_cyan()),
                                )
                                .into_any_element(),
                        );
                    }
                    TimelineItemCategory::Signaling => {
                        let icon_cx =
                            (x0 + cell_w * 0.5 - 8.0).clamp(0.0, (known_vw - 16.0).max(0.0));
                        last_badge_x = icon_cx;
                        icon_badges.push(
                            div()
                                .absolute()
                                .left(px(icon_cx))
                                .top(px(8.0))
                                .child(
                                    Icon::new(IconName::Radio)
                                        .xsmall()
                                        .text_color(colors::ebsp_purple()),
                                )
                                .into_any_element(),
                        );
                    }
                }
            }
        }

        let svc_move = ctx.services.clone();
        let svc_click = ctx.services.clone();
        let vp_up = ctx.services.viewport.clone();
        let vp_up_out = ctx.services.viewport.clone();
        let vp_scroll = ctx.services.viewport.clone();
        let vp_pinch = ctx.services.viewport.clone();

        div()
            .id("unified-timeline-canvas")
            .relative()
            .size_full()
            .overflow_hidden()
            .cursor_pointer()
            .on_pinch(move |ev: &PinchEvent, _w, cx| {
                let factor = (ev.delta * 1.4).exp().clamp(0.5, 2.0);
                vp_pinch.update(cx, |state, cx| {
                    state.zoom_timeline_at(factor, ev.position.x);
                    cx.notify();
                });
            })
            .on_mouse_move(move |ev: &gpui::MouseMoveEvent, window, cx| {
                let (hit, drag_range_update) = {
                    let store = svc_move.engine.read(cx);
                    let tab = store.active_tab();
                    let (items, _, span) = filtered_timeline_items(tab);
                    let vp = svc_move.viewport.read(cx);
                    let hit =
                        vp.hit_test_timeline_items(&items, tab.timeline_axis, &span, ev.position);
                    let drag_range = if ev.pressed_button == Some(MouseButton::Left)
                        && let Some(start_f) = vp.timeline_drag_start_frame
                        && let Some(hit_idx) = hit
                        && let Some(end_f) = items
                            .get(hit_idx)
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
                if svc_move.viewport.read(cx).timeline_hover_idx != hit {
                    svc_move.viewport.update(cx, |v, cx| {
                        v.timeline_hover_idx = hit;
                        cx.notify();
                    });
                }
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
                        let (items, _, span) = filtered_timeline_items(tab);
                        svc_click
                            .viewport
                            .read(cx)
                            .hit_test_timeline_items(&items, tab.timeline_axis, &span, ev.position)
                            .map(|idx| {
                                (
                                    items[idx].anchor,
                                    items[idx].frame_id.map(|id| id.0 as usize),
                                )
                            })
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
            .on_scroll(move |ev: &gpui::ScrollEvent, _w, cx| {
                let (dx, dy): (f32, f32) = match ev.delta {
                    ScrollDelta::Pixels(p) => (p.x.into(), p.y.into()),
                    ScrollDelta::Lines(l) => (l.x * 20.0, l.y * 20.0),
                };
                vp_scroll.update(cx, |state, cx| {
                    if (ev.modifiers.platform || ev.modifiers.control) && dy.abs() > 0.1 {
                        let factor = (dy * 0.008).exp().clamp(0.65, 1.5);
                        state.zoom_timeline_at(factor, ev.position.x);
                    } else if dx.abs() > dy.abs() && dx.abs() > 0.25 {
                        state.pan_timeline(-dx * 0.0025);
                    } else if ev.modifiers.shift && dy.abs() > 0.25 {
                        state.pan_timeline(-dy * 0.0025);
                    } else if dy.abs() > 0.1 {
                        let factor = if dy > 0.0 { 1.12 } else { 1.0 / 1.12 };
                        state.zoom_timeline_at(factor, ev.position.x);
                    }
                    cx.notify();
                });
            })
            .child(
                canvas(
                    move |bounds, _w, _cx| {
                        bounds_cell_prepaint.set(bounds);
                    },
                    move |bounds, _, window, _cx| {
                        bounds_cell_paint.set(bounds);
                        let ox: f32 = bounds.origin.x.into();
                        let oy: f32 = bounds.origin.y.into();
                        let vw: f32 = bounds.size.width.into();
                        let vh: f32 = bounds.size.height.into();
                        if vw <= 2.0 || vh <= 2.0 {
                            return;
                        }

                        let base_y = oy + vh - 6.0;
                        let plot_h = (vh - 18.0).max(12.0);

                        // Horizontal timeline baseline
                        window.paint_quad(fill(
                            gpui::Bounds::new(point(px(ox), px(base_y)), size(px(vw), px(1.0))),
                            colors::border_bright(),
                        ));

                        if item_count == 0 {
                            return;
                        }

                        let mut curve_pts: Vec<gpui::Point<gpui::Pixels>> = Vec::new();

                        for d in &draw_items {
                            let x0 = d.u_bounds.0 * vw;
                            let x1 = (d.u_bounds.1 * vw).max(x0 + 2.0);
                            if x1 < 0.0 || x0 > vw {
                                continue;
                            }
                            let cell_w = x1 - x0;
                            let cx_px = ox + (x0 + x1) * 0.5;

                            if d.in_mark {
                                window.paint_quad(fill(
                                    gpui::Bounds::new(
                                        point(px(ox + x0), px(oy + 1.0)),
                                        size(px(cell_w), px(vh - 2.0)),
                                    ),
                                    colors::accent_blue_dim(),
                                ));
                            }

                            if d.is_error_propagated {
                                window.paint_quad(fill(
                                    gpui::Bounds::new(
                                        point(px(ox + x0), px(oy + 1.0)),
                                        size(px(cell_w), px(4.0)),
                                    ),
                                    colors::warn_amber_dim(),
                                ));
                            }

                            if d.is_hovered {
                                window.paint_quad(fill(
                                    gpui::Bounds::new(
                                        point(px(ox + x0), px(oy + 1.0)),
                                        size(px(cell_w.max(3.0)), px(vh - 2.0)),
                                    ),
                                    colors::bg_elevated(),
                                ));
                            }

                            match d.category {
                                TimelineItemCategory::Video => {
                                    let slot_pad = 1.5f32;
                                    let card_x = ox + x0 + slot_pad;
                                    let card_w = (cell_w - slot_pad * 2.0).max(2.0);
                                    let card_y = oy + 5.0;
                                    let card_h = (base_y - card_y - 3.0).max(12.0);

                                    if let Some(thumb) = d.thumbnail.clone()
                                        && card_w >= 18.0
                                    {
                                        let border_col = if d.is_selected {
                                            colors::accent_blue()
                                        } else if d.is_corrupted || d.has_issue {
                                            colors::error_crimson()
                                        } else if d.is_error_propagated {
                                            colors::warn_amber()
                                        } else if d.is_keyframe {
                                            colors::text_secondary()
                                        } else {
                                            colors::border_bright()
                                        };
                                        let bezel = if d.is_selected { 2.0 } else { 1.0 };
                                        window.paint_quad(fill(
                                            gpui::Bounds::new(
                                                point(px(card_x), px(card_y)),
                                                size(px(card_w), px(card_h)),
                                            ),
                                            border_col,
                                        ));
                                        let img_bounds = gpui::Bounds::new(
                                            point(px(card_x + bezel), px(card_y + bezel)),
                                            size(
                                                px((card_w - bezel * 2.0).max(2.0)),
                                                px((card_h - bezel * 2.0).max(2.0)),
                                            ),
                                        );
                                        let _ = window.paint_image(
                                            img_bounds,
                                            img_bounds,
                                            Corners::all(px(2.5)),
                                            thumb,
                                            0,
                                            false,
                                        );
                                    } else {
                                        let bar_w = (cell_w - 1.5).clamp(2.0, 26.0);
                                        let bar_x = ox + x0 + (cell_w - bar_w) * 0.5;
                                        let bar_h = (d.height_frac * plot_h).max(5.0);
                                        window.paint_quad(fill(
                                            gpui::Bounds::new(
                                                point(px(bar_x), px(base_y - bar_h)),
                                                size(px(bar_w), px(bar_h)),
                                            ),
                                            d.accent,
                                        ));
                                    }
                                }
                                TimelineItemCategory::Audio => {
                                    let slot_w = (cell_w - 2.0).clamp(2.0, 22.0);
                                    let slot_x = ox + x0 + (cell_w - slot_w) * 0.5;
                                    // Subtle slot backing + lower amplitude pulse bar (leaving top room for Lucide AudioLines icon).
                                    if slot_w >= 8.0 {
                                        window.paint_quad(fill(
                                            gpui::Bounds::new(
                                                point(px(slot_x), px(oy + 5.0)),
                                                size(px(slot_w), px((base_y - oy - 8.0).max(8.0))),
                                            ),
                                            colors::bg_panel(),
                                        ));
                                    }
                                    let bar_h = if d.is_dtx {
                                        3.0
                                    } else {
                                        (d.height_frac * plot_h * 0.48).max(4.0)
                                    };
                                    window.paint_quad(fill(
                                        gpui::Bounds::new(
                                            point(px(slot_x), px(base_y - bar_h - 1.0)),
                                            size(px(slot_w), px(bar_h)),
                                        ),
                                        d.accent,
                                    ));
                                }
                                TimelineItemCategory::Config | TimelineItemCategory::Signaling => {
                                    let card_w = (cell_w - 2.0).clamp(3.0, 24.0);
                                    let card_x = ox + x0 + (cell_w - card_w) * 0.5;
                                    let card_y = oy + 5.0;
                                    let card_h = (base_y - card_y - 3.0).max(8.0);
                                    window.paint_quad(fill(
                                        gpui::Bounds::new(
                                            point(px(card_x), px(card_y)),
                                            size(px(card_w), px(card_h)),
                                        ),
                                        colors::bg_elevated(),
                                    ));
                                    window.paint_quad(fill(
                                        gpui::Bounds::new(
                                            point(px(card_x), px(card_y)),
                                            size(px(card_w), px(2.5)),
                                        ),
                                        d.accent,
                                    ));
                                }
                            }

                            if d.is_selected {
                                window.paint_quad(fill(
                                    gpui::Bounds::new(
                                        point(px(cx_px - 1.0), px(oy)),
                                        size(px(2.0), px(vh)),
                                    ),
                                    colors::accent_blue(),
                                ));
                            }

                            if let Some(cv) = d.curve_val {
                                let norm =
                                    ((cv - curve_min) / (curve_max - curve_min)).clamp(0.0, 1.0);
                                let py = base_y - 4.0 - norm * (plot_h - 6.0);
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
                    },
                )
                .size_full(),
            )
            .child(
                div()
                    .absolute()
                    .inset_0()
                    .overflow_hidden()
                    .children(icon_badges),
            )
            .into_any_element()
    }
}
