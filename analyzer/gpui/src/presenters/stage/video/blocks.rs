//! AVC and HEVC inspection uses source coordinates. Keep the overlay out of the RGB
//! texture so toggling it never changes the sampled values or histogram.

use analyzer_app::{AppCommand, StageDataKind};
use analyzer_core::EntityAnchor;
use analyzer_decode::{
    BlockDetails, BlockRect, DecodedVideoFrame, MotionVector, Prediction, VideoBlock, VideoBlockMap,
};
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

// Budget by the smallest coding unit. A full 4K AVC picture fits the
// same number of 16×16 macroblocks as a 1080p HEVC picture of 8×8 CUs.
fn dense(area: BlockRect, details: BlockDetails) -> bool {
    let min_unit = match details {
        BlockDetails::Avc { .. } => 16,
        BlockDetails::Hevc { .. } => 8,
    };
    u64::from(area.width) * u64::from(area.height) > 32_768 * min_unit * min_unit
}

pub(super) fn paint(
    window: &mut Window,
    bounds: Bounds<Pixels>,
    video: &VideoViewport,
    image: &VideoGeometry,
    map: &VideoBlockMap,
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
        let detail = if dense(area, first.details) {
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
                        if block.unit_size < block.grid_size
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
                    x = unit.x + unit.width;
                    next_y = next_y.min(unit.y + unit.height);
                }
                y = next_y;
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
                if quad.size.width >= px(14.) && quad.size.height >= px(14.) {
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

fn describe(block: VideoBlock) -> (String, String) {
    let origin = format!(
        "Origin ({}, {}) · Slice QP {}",
        block.unit.x, block.unit.y, block.slice_qp_y
    );
    let size = block.unit_size;
    let mode = match block.mode {
        Prediction::Intra => "Intra",
        Prediction::Inter => "Inter",
        Prediction::Skip => "Skip",
        Prediction::Direct => "Direct",
        Prediction::Pcm => "PCM",
    };
    match block.details {
        BlockDetails::Avc {
            transform_8x8,
            cbp,
            cabac,
        } => {
            let entropy = if cabac { "CABAC" } else { "CAVLC" };
            let mut label = format!("MB #{} · {size}×{size} · {mode}", block.address);
            let mut tooltip = format!("{entropy} · {origin}");
            if block.mode != Prediction::Pcm {
                label.push_str(&format!(" · QP {}", block.qp_y));
                if let Some(pattern) = cbp {
                    label.push_str(&format!(" · CBP {pattern:#04x}"));
                    let luma = pattern & 15;
                    tooltip.push_str(&format!(
                        "\nCoded block pattern · Luma {luma:04b} · Chroma {}",
                        pattern >> 4
                    ));
                    if luma != 0
                        && let Some(large) = transform_8x8
                    {
                        label.push_str(if large { " · Y 8×8" } else { " · Y 4×4" });
                        tooltip.push_str("\nY indicates the luma transform size.");
                    }
                }
            }
            (label, tooltip)
        }
        BlockDetails::Hevc {
            tile_id,
            cell,
            intra_mode,
            luma_cbf,
        } => {
            let mut label = format!("CTU #{} · CU {size}×{size} · {mode}", block.address);
            match intra_mode {
                Some(0) => label.push_str(" Planar"),
                Some(1) => label.push_str(" DC"),
                Some(n @ 2..=34) => label.push_str(&format!(" Angular {n}")),
                _ => {}
            }
            let grid_size = block.grid_size;
            let mut tooltip = format!(
                "Tile {tile_id} · CTU {grid_size}×{grid_size} · {origin}\n4×4 sample at ({}, {})",
                cell.x, cell.y
            );
            if block.mode != Prediction::Pcm {
                label.push_str(&format!(" · QP {}", block.qp_y));
            }
            if let Some(coded) = luma_cbf {
                label.push_str(if coded {
                    " · Y coeffs"
                } else {
                    " · No Y coeffs"
                });
                tooltip.push_str(if coded {
                    "\nThe luma transform block at this sample has coded coefficients."
                } else {
                    "\nThe luma transform block at this sample has no coded coefficients."
                });
            }
            (label, tooltip)
        }
    }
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
            "Hover for block detail · Zoom in for the full map"
        } else {
            "Hover to inspect a block · Lock a pixel to open its slice and references"
        };
        if video.blocks == BlockOverlay::Qp {
            row = row.child("QP");
            let low = -6 * (frame.source_bit_depth as i8 - 8);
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
    let slice = tab
        .session
        .picture_references(frame_id)?
        .slices
        .get(block.slice_index)?;
    let locked = video.locked.is_some();
    let (summary, tooltip) = describe(block);
    row = row
        .child(
            div()
                .id("video-block-detail")
                .flex_none()
                .child(summary)
                .tooltip(move |w, cx| Tooltip::new(tooltip.clone()).build(w, cx)),
        )
        .child(target(
            services,
            locked,
            "video-slice",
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
                if list == 0 { "video-l0" } else { "video-l1" },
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

    fn sample(details: BlockDetails) -> VideoBlock {
        let unit = BlockRect {
            x: 0,
            y: 16,
            width: 16,
            height: 16,
        };
        VideoBlock {
            address: 1,
            grid: unit,
            grid_size: 16,
            unit,
            unit_size: 16,
            mode: Prediction::Intra,
            slice_index: 0,
            qp_y: 21,
            slice_qp_y: 26,
            motion: [None; 2],
            details,
        }
    }

    #[test]
    fn avc_transform_size_requires_coded_luma_and_known_flags() {
        let mb = |cbp: Option<u8>, transform_8x8| {
            sample(BlockDetails::Avc {
                cabac: cbp.is_some(),
                transform_8x8,
                cbp,
            })
        };
        let (label, tooltip) = describe(mb(Some(0x23), Some(true)));
        assert_eq!(label, "MB #1 · 16×16 · Intra · QP 21 · CBP 0x23 · Y 8×8");
        assert!(tooltip.contains("Luma 0011 · Chroma 2"));
        assert!(describe(mb(Some(1), Some(false))).0.ends_with("Y 4×4"));
        assert!(!describe(mb(Some(0x20), Some(false))).0.contains(" · Y "));
        assert!(!describe(mb(Some(1), None)).0.contains(" · Y "));
        let (label, tooltip) = describe(mb(None, None));
        assert!(tooltip.contains("CAVLC"));
        assert!(!label.contains("CBP"));
        let mut raw = mb(Some(0x2f), Some(false));
        raw.mode = Prediction::Pcm;
        assert_eq!(describe(raw).0, "MB #1 · 16×16 · PCM");
    }

    #[test]
    fn hevc_probe_distinguishes_unknown_state_from_planar_and_zero_coefficients() {
        let cu = |intra_mode, luma_cbf| {
            sample(BlockDetails::Hevc {
                tile_id: 2,
                cell: BlockRect {
                    x: 8,
                    y: 16,
                    width: 4,
                    height: 4,
                },
                intra_mode,
                luma_cbf,
            })
        };
        let (label, tooltip) = describe(cu(Some(0), Some(false)));
        assert!(label.contains("Intra Planar · QP 21 · No Y coeffs"));
        assert!(tooltip.contains("4×4 sample at (8, 16)"));
        assert!(
            describe(cu(Some(1), Some(true)))
                .0
                .contains("Intra DC · QP 21 · Y coeffs")
        );
        assert!(describe(cu(Some(34), None)).0.contains("Angular 34"));
        assert!(describe(cu(None, None)).0.ends_with("Intra · QP 21"));
    }

    #[test]
    fn full_map_budget_tracks_the_smallest_unit() {
        let area = BlockRect {
            x: 0,
            y: 0,
            width: 3840,
            height: 2160,
        };
        assert!(!dense(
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
