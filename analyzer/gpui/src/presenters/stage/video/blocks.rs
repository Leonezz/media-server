//! AVC and HEVC inspection uses source coordinates. Keep the overlay out of the RGB
//! texture so toggling it never changes the sampled values or histogram.

use std::sync::Arc;

use analyzer_app::{AppCommand, StageDataKind, project_video_block};
use analyzer_core::EntityAnchor;
use analyzer_decode::{
    BlockDetails, BlockRect, DecodedVideoFrame, MotionVector, Prediction, VideoBlockMap,
};
use gpui::{
    AnyElement, App, BorderStyle, Bounds, ContentMask, Corners, Hsla, InteractiveElement,
    IntoElement, ParentElement, PathBuilder, Pixels, Point, RenderImage,
    StatefulInteractiveElement as _, Styled, Window, div, fill, hsla, outline, point, px,
};
use gpui_kit::component::{
    Selectable as _, Sizable as _,
    button::{Button, ButtonGroup, ButtonVariants as _},
    tooltip::Tooltip,
};
use image::{Rgba, RgbaImage};

use crate::{
    stores::{
        AppServices, EngineStore,
        viewport::{BlockOverlay, VideoGeometry, VideoViewport},
    },
    theme::colors,
};

pub(super) fn buttons(services: &AppServices, selected: BlockOverlay) -> impl IntoElement {
    let button = |mode, label: &'static str, tooltip: &'static str| {
        let vp = services.viewport.clone();
        let button = Button::new(label)
            .label(label)
            .tooltip(tooltip)
            .selected(mode == selected)
            .on_click(move |_, _, cx| {
                super::update_video(&vp, cx, |v| {
                    v.blocks = if v.blocks == mode {
                        BlockOverlay::Off
                    } else {
                        mode
                    };
                });
            });
        if mode == selected {
            button.primary()
        } else {
            button.outline()
        }
    };
    ButtonGroup::new("video-overlay")
        .xsmall()
        .child(button(
            BlockOverlay::Grid,
            "Blocks",
            "Show coding blocks and motion at the probe",
        ))
        .child(button(
            BlockOverlay::Qp,
            "QP",
            "Map luma QP from blue (low) to red (high) · Probes sample the source",
        ))
}

fn qp_color(qp: i8, depth: u8) -> Hsla {
    let low = -6. * f32::from(depth.saturating_sub(8));
    let t = ((f32::from(qp) - low) / (51. - low)).clamp(0., 1.);
    hsla((1. - t) * 0.63, 0.87, 0.54, 1.)
}

fn motion_color(list: usize) -> Hsla {
    if list == 0 {
        colors::config_cyan()
    } else {
        colors::warn_amber()
    }
}

fn motion_delta(mv: MotionVector, scale: f32) -> Point<Pixels> {
    let offset = |n: i16| px(f32::from(n) * 0.25 * scale);
    point(offset(mv.dx), offset(mv.dy))
}

fn arrow(window: &mut Window, start: Point<Pixels>, delta: Point<Pixels>, color: Hsla) {
    let (x, y) = (f32::from(delta.x), f32::from(delta.y));
    let length = x.hypot(y);
    if length < 0.5 {
        return;
    }
    let end = start + delta;
    let head = length.min(6.) / length;
    let mut path = PathBuilder::stroke(px(2.));
    path.move_to(start);
    path.line_to(end);
    for sign in [-0.55, 0.55] {
        path.move_to(end);
        path.line_to(end - point(px((x + sign * y) * head), px((y - sign * x) * head)));
    }
    if let Ok(path) = path.build() {
        window.paint_path(path, color);
    }
}

// Bound individual fills and outlines. Zoomed-out views use one cached
// texture and still show the exact coding units under the probe.
fn dense(area: BlockRect, details: BlockDetails) -> bool {
    let min_unit = match details {
        BlockDetails::Avc { .. } => 16,
        BlockDetails::Hevc { .. } => 8,
    };
    u64::from(area.width) * u64::from(area.height) > 8_192 * min_unit * min_unit
}

fn overview_size(w: u32, h: u32, details: BlockDetails) -> (u32, u32) {
    let step = if matches!(details, BlockDetails::Avc { .. }) {
        16
    } else {
        8
    };
    let step = step.max(w.max(h).div_ceil(640));
    (w.div_ceil(step), h.div_ceil(step))
}

pub(super) fn qp_overview(
    store: &EngineStore,
    video: &VideoViewport,
    frame: &DecodedVideoFrame,
) -> Option<Arc<RenderImage>> {
    if video.blocks != BlockOverlay::Qp {
        return None;
    }
    let map = frame.blocks.as_ref()?;
    let details = map.at(0, 0)?.details;
    let (w, h) = (frame.width, frame.height);
    if !dense(video.visible_pixels()?, details) {
        return None;
    }
    let (cols, rows) = overview_size(w, h, details);
    store.active_qp_overview(|| {
        // Sample the center of each tile in visible, cropped luma coordinates.
        let center = |i: u32, count: u32, extent: u32| {
            (u64::from(2 * i + 1) * u64::from(extent) / u64::from(2 * count)) as u32
        };
        RgbaImage::from_fn(cols, rows, |x, y| {
            let Some(block) = map.at(center(x, cols, w), center(y, rows, h)) else {
                return Rgba([0; 4]);
            };
            let color = if block.mode == Prediction::Pcm {
                colors::text_muted()
            } else {
                qp_color(block.qp_y, frame.source_bit_depth)
            }
            .to_rgb();
            Rgba([
                (color.b * 255.) as u8,
                (color.g * 255.) as u8,
                (color.r * 255.) as u8,
                255,
            ])
        })
    })
}

// Each interior edge belongs to the CU on its right or below it. A split
// edge can span several smaller neighbours. CTU edges have a separate grid.
fn cu_edges(
    grid: BlockRect,
    unit: BlockRect,
    quad: Bounds<Pixels>,
) -> impl Iterator<Item = (Point<Pixels>, Point<Pixels>)> {
    let visible = quad.size.width >= px(5.) && quad.size.height >= px(5.);
    [
        (visible && unit.x > grid.x).then_some((quad.origin, quad.bottom_left())),
        (visible && unit.y > grid.y).then_some((quad.origin, quad.top_right())),
    ]
    .into_iter()
    .flatten()
}

pub(super) fn paint(
    window: &mut Window,
    bounds: Bounds<Pixels>,
    video: &VideoViewport,
    image: &VideoGeometry,
    map: &VideoBlockMap,
    depth: u8,
    overview: Option<Arc<RenderImage>>,
) {
    if video.blocks == BlockOverlay::Off {
        return;
    }
    let Some(area) = image.visible_pixels(bounds) else {
        return;
    };
    let Some(first) = map.at(area.x, area.y) else {
        return;
    };
    let probe = video
        .probe()
        .and_then(|p| Some((map.at(p.0, p.1)?, image.pixel_center(p)?)));
    let clip = bounds.intersect(&image.bounds);
    window.with_content_mask(Some(ContentMask { bounds: clip }), |window| {
        let detail = if dense(area, first.details) {
            if let Some(texture) = overview {
                let _ = window.paint_image(
                    image.bounds,
                    image.bounds,
                    Corners::all(px(0.)),
                    texture,
                    0,
                    false,
                );
            }
            probe.map(|(b, _)| b.grid)
        } else {
            Some(area)
        };
        if let Some(rect) = detail
            && (video.blocks == BlockOverlay::Qp
                || matches!(first.details, BlockDetails::Hevc { .. }))
        {
            // Adjacent CUs can have different heights. Advance to the nearest
            // lower edge, painting a tall CU only on its first visible row.
            let mut edges = None;
            let mut y = rect.y;
            while y < rect.y + rect.height {
                let mut x = rect.x;
                let mut next_y = rect.y + rect.height;
                while x < rect.x + rect.width {
                    let Some(block) = map.at(x, y) else { return };
                    let unit = block.unit;
                    if y == rect.y || y == unit.y {
                        let quad = image.block_bounds(unit);
                        if video.blocks == BlockOverlay::Qp {
                            // A given QP must have the same hue over every source color.
                            let color = if block.mode == Prediction::Pcm {
                                colors::text_muted()
                            } else {
                                qp_color(block.qp_y, depth)
                            };
                            window.paint_quad(fill(quad, color));
                        }
                        for (start, end) in cu_edges(block.grid, unit, quad) {
                            let path = edges.get_or_insert_with(|| PathBuilder::stroke(px(1.)));
                            path.move_to(start);
                            path.line_to(end);
                        }
                    }
                    x = unit.x + unit.width;
                    next_y = next_y.min(unit.y + unit.height);
                }
                y = next_y;
            }
            if let Some(edges) = edges
                && let Ok(path) = edges.build()
            {
                window.paint_path(path, colors::text_primary().opacity(0.38));
            }
        }

        // Draw shared CTU or macroblock edges just once, including when a crop cuts through
        // the first column or row. The content mask clips any panned edges.
        if first.grid_size as f32 * image.scale >= 4. {
            let mut grid = PathBuilder::stroke(px(1.));
            for x in (first.grid.x + first.grid.width..area.x + area.width)
                .step_by(first.grid_size as usize)
            {
                let edge = image.bounds.left() + px(x as f32 * image.scale);
                grid.move_to(point(edge, clip.top()));
                grid.line_to(point(edge, clip.bottom()));
            }
            for y in (first.grid.y + first.grid.height..area.y + area.height)
                .step_by(first.grid_size as usize)
            {
                let edge = image.bounds.top() + px(y as f32 * image.scale);
                grid.move_to(point(clip.left(), edge));
                grid.line_to(point(clip.right(), edge));
            }
            if let Ok(path) = grid.build() {
                let color = if video.blocks == BlockOverlay::Qp {
                    colors::bg_canvas().opacity(0.55)
                } else {
                    colors::config_cyan().opacity(0.9)
                };
                window.paint_path(path, color);
            }
        }
        if let Some((block, center)) = probe {
            if block.unit != block.grid {
                window.paint_quad(outline(
                    image.block_bounds(block.grid),
                    colors::config_cyan(),
                    BorderStyle::Solid,
                ));
            }
            window.paint_quad(outline(
                image.block_bounds(block.unit),
                colors::warn_amber(),
                BorderStyle::Solid,
            ));
            // The dashed box marks the queried 4×4 cell. Its edges can
            // lie inside a prediction or transform unit.
            if let BlockDetails::Hevc { cell, .. } = block.details {
                let quad = image.block_bounds(cell);
                let threshold = px(14. / window.scale_factor());
                if quad.size.width >= threshold && quad.size.height >= threshold {
                    window.paint_quad(outline(quad, colors::text_primary(), BorderStyle::Dashed));
                }
            }
            for (list, mv) in block.motion.iter().enumerate() {
                if let Some(mv) = mv {
                    arrow(
                        window,
                        center,
                        motion_delta(*mv, image.scale),
                        motion_color(list),
                    );
                }
            }
        }
    });
}

fn target(
    services: &AppServices,
    locked: bool,
    name: &'static str,
    label: String,
    anchor: EntityAnchor,
    tooltip: String,
) -> AnyElement {
    if !locked {
        // The pointer has to leave the canvas to follow a link.
        return div().flex_none().child(label).into_any_element();
    }
    let services = services.clone();
    Button::new(name)
        .label(label)
        .xsmall()
        .outline()
        .flex_none()
        .tooltip(tooltip)
        .on_click(move |_, w, cx| services.dispatch(AppCommand::SelectAnchor(anchor), Some(w), cx))
        .into_any_element()
}

pub(super) fn readout(
    services: &AppServices,
    cx: &App,
    frame: &DecodedVideoFrame,
) -> Option<AnyElement> {
    let video = &services.viewport.read(cx).video;
    if video.blocks == BlockOverlay::Off {
        return None;
    }
    let map = frame.blocks.as_ref()?;
    let mut row = div()
        .id("video-block-probe")
        .w_full()
        .h(px(22.))
        .flex_none()
        .flex()
        .items_center()
        .gap_2()
        .text_xs()
        .whitespace_nowrap()
        .overflow_x_scroll();
    let Some(block) = video.probe().and_then(|(x, y)| map.at(x, y)) else {
        let details = map.at(0, 0)?.details;
        let message = if video
            .visible_pixels()
            .is_some_and(|area| dense(area, details))
        {
            if video.blocks == BlockOverlay::Qp {
                "Sampled overview · Hover for exact QP · Zoom in for individual blocks"
            } else {
                "Hover for block detail · Zoom in for the full map"
            }
        } else {
            "Hover to inspect a block · Lock a pixel to open its slice and references"
        };
        if video.blocks == BlockOverlay::Qp {
            row = row.child("QP");
            let low = -6 * frame.source_bit_depth.saturating_sub(8).min(8) as i8;
            for qp in [low, 12, 24, 36, 51] {
                row = row.child(
                    div()
                        .flex_none()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(
                            div()
                                .size(px(9.))
                                .rounded_sm()
                                .bg(qp_color(qp, frame.source_bit_depth)),
                        )
                        .child(qp.to_string()),
                );
            }
        }
        return Some(
            row.text_color(colors::text_secondary())
                .child(message)
                .into_any_element(),
        );
    };
    let tab = services.engine.read(cx).active_tab();
    let StageDataKind::Video { frame_id, .. } = tab.stage_data else {
        return None;
    };
    let probe = project_video_block(tab.session.picture_references(frame_id)?, block)?;
    let locked = video.locked.is_some();
    let tooltip = probe.tooltip;
    row = row
        .child(
            div()
                .id("video-block-detail")
                .flex_none()
                .child(probe.summary)
                .tooltip(move |w, cx| Tooltip::new(tooltip.clone()).build(w, cx)),
        )
        .child(target(
            services,
            locked,
            "video-slice",
            format!("Slice {}", block.slice_index + 1),
            EntityAnchor::SubUnit(probe.slice),
            format!("Inspect this segment · Slice QP {}", block.slice_qp_y),
        ));
    for (list, motion) in probe.motion.into_iter().enumerate() {
        let Some(motion) = motion else { continue };
        row = row
            .child(
                div()
                    .flex_none()
                    .text_color(motion_color(list))
                    .child(motion.label),
            )
            .child(target(
                services,
                locked,
                if list == 0 { "video-l0" } else { "video-l1" },
                format!("#{}", motion.frame.0),
                EntityAnchor::Frame(motion.frame),
                motion.tooltip,
            ));
    }
    if !locked {
        row = row.child(
            div()
                .text_color(colors::text_muted())
                .child("Click to lock"),
        );
    }
    Some(row.into_any_element())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unequal_cus_share_one_edge_and_skip_the_cropped_grid_border() {
        // A 32x32 CTU cropped by four columns. The 16x16 CU on the left
        // shares its right edge with two stacked 8x8 neighbours.
        let grid = BlockRect {
            x: 0,
            y: 16,
            width: 28,
            height: 32,
        };
        let edges = |unit: BlockRect| {
            let origin = point(px(unit.x as f32), px(unit.y as f32));
            let size = gpui::size(px(unit.width as f32), px(unit.height as f32));
            cu_edges(grid, unit, Bounds::new(origin, size)).collect::<Vec<_>>()
        };
        assert!(
            edges(BlockRect {
                width: 12,
                height: 16,
                ..grid
            })
            .is_empty()
        );
        let top = BlockRect {
            x: 12,
            y: 16,
            width: 8,
            height: 8,
        };
        let bottom = BlockRect { y: 24, ..top };
        let mid = point(px(12.), px(24.));
        assert_eq!(edges(top), [(point(px(12.), px(16.)), mid)]);
        assert_eq!(
            edges(bottom),
            [
                (mid, point(px(12.), px(32.))),
                (mid, point(px(20.), px(24.)))
            ]
        );
        assert!(edges(BlockRect { width: 4, ..bottom }).is_empty());
    }

    #[test]
    fn full_map_budget_tracks_the_smallest_unit() {
        let area = BlockRect {
            x: 0,
            y: 0,
            width: 3840,
            height: 2160,
        };
        assert!(dense(
            area,
            BlockDetails::Avc {
                cabac: true,
                cbp: None,
                transform_8x8: None
            }
        ));
        assert!(dense(
            area,
            BlockDetails::Hevc {
                tile_id: 0,
                cell: BlockRect {
                    width: 4,
                    height: 4,
                    ..area
                },
                intra_mode: None,
                luma_cbf: None,
            }
        ));
        let avc = BlockDetails::Avc {
            cabac: true,
            cbp: None,
            transform_8x8: None,
        };
        assert_eq!(overview_size(3840, 2160, avc), (240, 135));
        assert_eq!(overview_size(16384, 8192, avc), (631, 316));
        assert!(!dense(
            BlockRect {
                width: 800,
                height: 600,
                ..area
            },
            avc
        ));
    }

    #[test]
    fn quarter_sample_displacements_follow_source_zoom() {
        let mv = MotionVector {
            dx: -3,
            dy: 10,
            ref_idx: 1,
        };
        assert_eq!(motion_delta(mv, 2.), point(px(-1.5), px(5.)));
        assert_eq!(motion_delta(mv, 0.5), point(px(-0.375), px(1.25)));
    }

    #[test]
    fn high_bit_depth_qp_uses_the_full_signed_range() {
        assert_eq!(qp_color(-12, 10), qp_color(0, 8));
        assert_eq!(qp_color(51, 12), qp_color(51, 8));
        assert_ne!(qp_color(-12, 10), qp_color(0, 10));
    }
}
