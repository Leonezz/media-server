//! HEVC inspection uses source coordinates. Keep the overlay out of the RGB
//! texture so toggling it never changes the sampled values or histogram.

use analyzer_app::{AppCommand, StageDataKind};
use analyzer_core::EntityAnchor;
use analyzer_decode::{BlockRect, DecodedVideoFrame, HevcBlockMap, MotionVector};
use gpui::{
    AnyElement, App, BorderStyle, Bounds, ContentMask, Hsla, InteractiveElement, IntoElement,
    ParentElement, PathBuilder, Pixels, Point, StatefulInteractiveElement as _, Styled, Window,
    div, fill, hsla, outline, point, px,
};
use gpui_kit::component::{
    Selectable as _, Sizable as _,
    button::{Button, ButtonGroup, ButtonVariants as _},
    tooltip::Tooltip,
};

use crate::{
    stores::{
        AppServices,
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
    ButtonGroup::new("hevc-overlay")
        .xsmall()
        .child(button(
            BlockOverlay::Grid,
            "Blocks",
            "Show HEVC coding units and motion at the probe",
        ))
        .child(button(
            BlockOverlay::Qp,
            "QP",
            "Map luma QP from blue (low) to red (high)",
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

// At most 32K minimum-size CUs in a full pass. On dense overviews, keep
// the exact CTU grid and reveal CU detail in the CTU under the probe.
fn dense(area: BlockRect) -> bool {
    u64::from(area.width) * u64::from(area.height) > 32_768 * 8 * 8
}

pub(super) fn paint(
    window: &mut Window,
    bounds: Bounds<Pixels>,
    video: &VideoViewport,
    image: &VideoGeometry,
    map: &HevcBlockMap,
    depth: u8,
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
        let detail = if dense(area) {
            probe.map(|(b, _)| b.ctu)
        } else {
            Some(area)
        };
        if let Some(rect) = detail {
            // Adjacent CUs can have different heights. Advance to the nearest
            // lower edge, painting a tall CU only on its first visible row.
            let mut y = rect.y;
            while y < rect.y + rect.height {
                let mut x = rect.x;
                let mut next_y = rect.y + rect.height;
                while x < rect.x + rect.width {
                    let Some(block) = map.at(x, y) else { return };
                    let cu = block.cu;
                    if y == rect.y || y == cu.y {
                        let quad = image.block_bounds(cu);
                        if video.blocks == BlockOverlay::Qp {
                            window
                                .paint_quad(fill(quad, qp_color(block.qp_y, depth).opacity(0.62)));
                        }
                        if block.cu_size < block.ctu_size
                            && quad.size.width >= px(5.)
                            && quad.size.height >= px(5.)
                        {
                            window.paint_quad(outline(
                                quad,
                                colors::text_primary().opacity(0.38),
                                BorderStyle::Solid,
                            ));
                        }
                    }
                    x = cu.x + cu.width;
                    next_y = next_y.min(cu.y + cu.height);
                }
                y = next_y;
            }
        }

        // Draw shared CTU edges just once, including when a crop cuts through
        // the first column or row. The content mask clips any panned edges.
        if first.ctu_size as f32 * image.scale >= 4. {
            let mut grid = PathBuilder::stroke(px(1.));
            for x in (first.ctu.x + first.ctu.width..area.x + area.width)
                .step_by(first.ctu_size as usize)
            {
                let edge = image.bounds.left() + px(x as f32 * image.scale);
                grid.move_to(point(edge, clip.top()));
                grid.line_to(point(edge, clip.bottom()));
            }
            for y in (first.ctu.y + first.ctu.height..area.y + area.height)
                .step_by(first.ctu_size as usize)
            {
                let edge = image.bounds.top() + px(y as f32 * image.scale);
                grid.move_to(point(clip.left(), edge));
                grid.line_to(point(clip.right(), edge));
            }
            if let Ok(path) = grid.build() {
                window.paint_path(path, colors::config_cyan().opacity(0.9));
            }
        }
        if let Some((block, center)) = probe {
            window.paint_quad(outline(
                image.block_bounds(block.ctu),
                colors::config_cyan(),
                BorderStyle::Solid,
            ));
            window.paint_quad(outline(
                image.block_bounds(block.cu),
                colors::warn_amber(),
                BorderStyle::Solid,
            ));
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
    let map = frame.hevc_blocks.as_ref()?;
    let mut row = div()
        .id("hevc-block-probe")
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
        let message = if video.visible_pixels().is_some_and(dense) {
            "Hover for CU detail · Zoom in for the full map"
        } else {
            "Hover to inspect a CU · Lock a pixel to open its slice and references"
        };
        if video.blocks == BlockOverlay::Qp {
            row = row.child("QP");
            let low = -6 * (frame.source_bit_depth as i8 - 8);
            for qp in [low, 12, 24, 36, 51] {
                row = row.child(
                    div()
                        .text_color(qp_color(qp, frame.source_bit_depth))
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
    let slice = tab
        .session
        .picture_references(frame_id)?
        .slices
        .get(block.slice_index)?;
    let locked = video.locked.is_some();
    let tooltip = format!(
        "Tile {} · CTU {}×{} · CU origin ({}, {}) · Slice QP {} · CU QP {}",
        block.tile_id,
        block.ctu_size,
        block.ctu_size,
        block.cu.x,
        block.cu.y,
        block.slice_qp_y,
        block.qp_y
    );
    row = row
        .child(
            div()
                .id("hevc-block-detail")
                .flex_none()
                .child(format!(
                    "CTU #{} · CU {}×{} · {:?} · QP {}",
                    block.ctu_address, block.cu_size, block.cu_size, block.mode, block.qp_y
                ))
                .tooltip(move |w, cx| Tooltip::new(tooltip.clone()).build(w, cx)),
        )
        .child(target(
            services,
            locked,
            "hevc-slice",
            format!("Slice {}", block.slice_index + 1),
            EntityAnchor::SubUnit(slice.sub_unit_id),
            format!("Inspect this segment · Slice QP {}", block.slice_qp_y),
        ));
    for (list, vector) in block.motion.into_iter().enumerate() {
        let Some(mv) = vector else { continue };
        let Some(&Some(id)) = slice.lists[list].get(usize::from(mv.ref_idx)) else {
            continue;
        };
        let displacement = format!(
            "({:+}, {:+}) px",
            f32::from(mv.dx) / 4.,
            f32::from(mv.dy) / 4.
        );
        row = row
            .child(
                div()
                    .flex_none()
                    .text_color(motion_color(list))
                    .child(format!("L{list}[{}] {displacement}", mv.ref_idx)),
            )
            .child(target(
                services,
                locked,
                if list == 0 { "hevc-l0" } else { "hevc-l1" },
                format!("#{}", id.0),
                EntityAnchor::Frame(id),
                format!(
                    "Open actual L{list} reference · MV ({}, {}) in quarter pixels",
                    mv.dx, mv.dy
                ),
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
