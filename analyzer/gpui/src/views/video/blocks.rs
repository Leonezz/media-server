//! Motion grid inspection uses source coordinates. Keep the overlay out of the RGB
//! texture so toggling it never changes the sampled values or histogram.

use std::borrow::Cow;
use std::sync::Arc;

use analyzer_app::{AppCommand, PredictionStats, StageDataKind, project_video_block};
use analyzer_core::EntityAnchor;
use analyzer_playback::{
    BlockMap, DecodedVideoFrame, GridSampling, VideoProbes,
    model::{BlockRect, MotionVector, Prediction, SampleRows, VideoBlock},
};
use gpui::{
    Anchor, AnyElement, App, BorderStyle, Bounds, ContentMask, Corners, Hsla, InteractiveElement,
    IntoElement, ParentElement, PathBuilder, Pixels, Point, RenderImage,
    StatefulInteractiveElement as _, Styled, Window, div, fill, hsla, outline, point, px,
};
use gpui_kit::component::{
    Sizable as _,
    button::Button,
    chart::PieChart,
    menu::{DropdownMenu as _, PopupMenuItem},
    tooltip::Tooltip,
};
use image::{Rgba, RgbaImage};
use rust_i18n::t;

pub(super) mod av2;
pub(super) mod coding_units;

use crate::{
    components::heading,
    design::{colors, layout::InspectorLayout, metrics},
    stores::{
        AppServices, EngineStore,
        viewport::{BlockOverlay, VideoGeometry, VideoViewport},
    },
    widgets::inspector::{group, note, section_title, stack},
};

pub(super) fn overlay_probe(map: &BlockMap) -> Option<VideoProbes> {
    if map.av2_blocks().is_some() {
        Some(VideoProbes::Av2Blocks)
    } else if map.coding_units().is_some() {
        Some(VideoProbes::CodingUnits)
    } else {
        map.motion_grid().map(|_| VideoProbes::MotionGrid)
    }
}

fn overlay_available(probe: VideoProbes, mode: BlockOverlay) -> bool {
    mode != BlockOverlay::References || probe.supports_references()
}

pub(super) fn buttons(
    services: &AppServices,
    video: &VideoViewport,
    compact: bool,
    probe: VideoProbes,
) -> AnyElement {
    let modes = [
        (
            BlockOverlay::Off,
            t!("video_picture"),
            t!("video_picture_hint"),
        ),
        (
            BlockOverlay::Grid,
            t!("video_blocks"),
            match probe {
                VideoProbes::Av2Blocks => t!("video_av2_grid_hint"),
                VideoProbes::CodingUnits => t!("video_cu_grid_hint"),
                _ => t!("video_blocks_hint"),
            },
        ),
        if probe == VideoProbes::Av2Blocks {
            (
                BlockOverlay::Qp,
                "QIndex".into(),
                t!("video_av2_qindex_hint"),
            )
        } else {
            (BlockOverlay::Qp, "QP".into(), t!("video_qp_hint"))
        },
        (
            BlockOverlay::Motion,
            t!("video_motion"),
            match probe {
                VideoProbes::Av2Blocks => t!("video_av2_motion_hint"),
                VideoProbes::CodingUnits => t!("video_cu_motion_hint"),
                _ => t!("video_motion_hint"),
            },
        ),
        (
            BlockOverlay::References,
            t!("video_lists"),
            t!("video_lists_hint"),
        ),
        (
            BlockOverlay::Prediction,
            t!("video_prediction"),
            match probe {
                VideoProbes::Av2Blocks => t!("video_av2_prediction_hint"),
                VideoProbes::CodingUnits => t!("video_cu_prediction_hint"),
                _ => t!("video_prediction_hint"),
            },
        ),
    ];
    let available = move |mode| overlay_available(probe, mode);
    let selected = if available(video.blocks) {
        video.blocks
    } else {
        BlockOverlay::Off
    };
    if compact {
        let viewport = services.viewport.clone();
        let label = modes
            .iter()
            .find(|(mode, ..)| *mode == selected)
            .map_or(t!("video_picture"), |(_, label, _)| label.clone());
        return crate::components::action("video-overlay-menu")
            .label(label)
            .dropdown_caret(true)
            .outline()
            .tooltip(t!("video_layers"))
            .dropdown_menu_with_anchor(Anchor::TopRight, move |mut menu, _, _| {
                for (mode, name, _) in modes.iter().filter(|(mode, ..)| available(*mode)).cloned() {
                    let vp = viewport.clone();
                    menu = menu.item(PopupMenuItem::new(name).checked(mode == selected).on_click(
                        move |_, _, cx| super::update_video(&vp, cx, |v| v.blocks = mode),
                    ));
                }
                menu
            })
            .into_any_element();
    }
    crate::components::control_group()
        .children(
            modes
                .into_iter()
                .filter(|(mode, ..)| available(*mode))
                .enumerate()
                .map(|(i, (mode, label, tooltip))| {
                    let vp = services.viewport.clone();
                    crate::components::choice(("video-overlay", i), selected == mode)
                        .label(label)
                        .tooltip(tooltip)
                        .on_click(move |_, _, cx| super::update_video(&vp, cx, |v| v.blocks = mode))
                }),
        )
        .into_any_element()
}

pub(super) fn qp_range(depth: u8) -> (i16, i16) {
    (-6 * i16::from(depth.saturating_sub(8)), 51)
}

pub(super) fn qp_position(qp: i8, depth: u8) -> f32 {
    let (low, high) = qp_range(depth);
    (f32::from(i16::from(qp) - low) / f32::from(high - low)).clamp(0., 1.)
}

pub(super) fn qp_color(qp: i8, depth: u8) -> Hsla {
    let t = qp_position(qp, depth);
    hsla((1. - t) * 0.63, 0.87, 0.54, 1.)
}

pub(super) fn motion_color(list: usize) -> Hsla {
    if list == 0 {
        colors::config()
    } else {
        colors::warning()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Band {
    L0,
    L1,
    Both,
    NoRef,
    Unknown,
    Mode(Prediction),
}

impl Band {
    fn at(
        overlay: BlockOverlay,
        mode: Prediction,
        motion: [Option<MotionVector>; 2],
    ) -> Option<Self> {
        match overlay {
            BlockOverlay::Prediction => Some(Self::Mode(mode)),
            BlockOverlay::References => {
                // A zero vector is still a real reference. Missing vectors on
                // an inter cell cannot prove that no reference was used.
                let intra = mode.is_intra();
                Some(match (intra, motion) {
                    (true, [None, None]) => Self::NoRef,
                    (false, [Some(_), None]) => Self::L0,
                    (false, [None, Some(_)]) => Self::L1,
                    (false, [Some(_), Some(_)]) => Self::Both,
                    _ => Self::Unknown,
                })
            }
            _ => None,
        }
    }

    fn legend(overlay: BlockOverlay) -> &'static [Self] {
        match overlay {
            BlockOverlay::References => {
                &[Self::L0, Self::L1, Self::Both, Self::NoRef, Self::Unknown]
            }
            BlockOverlay::Prediction => &[
                Self::Mode(Prediction::Intra),
                Self::Mode(Prediction::Inter),
                Self::Mode(Prediction::Skip),
                Self::Mode(Prediction::Direct),
                Self::Mode(Prediction::Pcm),
                Self::Mode(Prediction::Palette),
            ],
            _ => &[],
        }
    }

    fn swatch(self) -> (Cow<'static, str>, Hsla) {
        match self {
            Self::L0 => ("L0".into(), motion_color(0)),
            Self::L1 => ("L1".into(), motion_color(1)),
            Self::Both => ("Bi".into(), colors::escape()),
            Self::NoRef => (t!("video_no_ref"), colors::delta()),
            Self::Unknown => (t!("video_unknown"), colors::danger()),
            Self::Mode(Prediction::Intra) => ("Intra".into(), colors::audio()),
            Self::Mode(Prediction::Inter) => ("Inter".into(), colors::field()),
            Self::Mode(Prediction::Skip) => ("Skip".into(), colors::warning()),
            Self::Mode(Prediction::Direct) => ("Direct".into(), colors::escape()),
            Self::Mode(Prediction::Pcm) => ("PCM".into(), colors::text_muted()),
            Self::Mode(Prediction::Palette) => (t!("mv_palette"), colors::config()),
        }
    }

    fn cells(self, stats: PredictionStats) -> u64 {
        match self {
            Self::L0 => stats.l0_only,
            Self::L1 => stats.l1_only,
            Self::Both => stats.both,
            Self::NoRef => stats.cells - stats.referenced(),
            // A partial grid never supplies a whole-picture measurement.
            Self::Unknown => 0,
            Self::Mode(Prediction::Intra) => stats.intra,
            Self::Mode(Prediction::Inter) => stats.inter,
            Self::Mode(Prediction::Skip) => stats.skip,
            Self::Mode(Prediction::Direct) => stats.direct,
            Self::Mode(Prediction::Pcm) => stats.pcm,
            Self::Mode(Prediction::Palette) => stats.palette,
        }
    }
}

fn tint(overlay: BlockOverlay, color: Hsla) -> Hsla {
    match overlay {
        BlockOverlay::References | BlockOverlay::Prediction => color.opacity(0.54),
        _ => color,
    }
}

fn block_color(overlay: BlockOverlay, block: VideoBlock, depth: u8) -> Option<Hsla> {
    if overlay == BlockOverlay::Qp {
        return Some(if block.mode == Prediction::Pcm {
            colors::text_muted()
        } else {
            qp_color(block.qp_y, depth)
        });
    }
    Band::at(overlay, block.mode, block.motion).map(|band| band.swatch().1)
}

pub(super) fn motion_delta(mv: MotionVector, scale: f32) -> Point<Pixels> {
    let [x, y] = mv.display_pixels();
    point(px(x * scale), px(y * scale))
}

pub(super) fn arrow(window: &mut Window, start: Point<Pixels>, delta: Point<Pixels>, color: Hsla) {
    let (x, y) = (f32::from(delta.x), f32::from(delta.y));
    let length = x.hypot(y);
    if length == 0. {
        window.paint_quad(
            fill(
                Bounds::centered_at(start, gpui::size(px(4.), px(4.))),
                color,
            )
            .corner_radii(px(2.)),
        );
        return;
    }
    if length < 0.5 {
        return;
    }
    let end = start + delta;
    let head = length.min(6.) / length;
    // In the reference map an L0/L1 arrow has the same hue as its cell.
    for (width, ink) in [(4., colors::bg_canvas()), (2., color)] {
        let mut path = PathBuilder::stroke(px(width));
        path.move_to(start);
        path.line_to(end);
        for sign in [-0.55, 0.55] {
            path.move_to(end);
            path.line_to(end - point(px((x + sign * y) * head), px((y - sign * x) * head)));
        }
        if let Ok(path) = path.build() {
            window.paint_path(path, ink);
        }
    }
}

// Bound individual fills and outlines. Zoomed-out views use one cached
// texture and still show the exact coding units under the probe.
fn sample_step(overlay: BlockOverlay, sampling: GridSampling) -> u32 {
    match overlay {
        BlockOverlay::References | BlockOverlay::Prediction => 4,
        _ => sampling.unit_step.get(),
    }
}

/// A deterministic source-space grid. The step is a multiple of four
/// so panning does not change samples, and large canvases stay bounded.
fn motion_step(area: BlockRect, scale: f32) -> u32 {
    let visual = (24. / scale.max(0.001)).ceil() as u32;
    let budget = area.width.max(area.height).div_ceil(36);
    visual.max(budget).max(4).next_multiple_of(4)
}

fn motion_samples(start: u32, length: u32, extent: u32, step: u32) -> impl Iterator<Item = u32> {
    let end = start.saturating_add(length).min(extent);
    let origin = (start / step) * step;
    (origin..end).step_by(step as usize).filter_map(move |p| {
        // Clip the final partial grid cell to the picture, not the viewport.
        // Moving the viewport by one pixel cannot change a sample.
        let coordinate = p + step.min(extent - p) / 2;
        (start..end).contains(&coordinate).then_some(coordinate)
    })
}

fn paint_motion_field(
    window: &mut Window,
    image: &VideoGeometry,
    map: &analyzer_playback::BlockMap,
    area: BlockRect,
) {
    let step = motion_step(area, image.scale);
    let crop = map.picture_geometry().crop;
    for y in motion_samples(area.y, area.height, crop.height, step) {
        for x in motion_samples(area.x, area.width, crop.width, step) {
            let Some(cell) = map.prediction_at(x, y) else {
                continue;
            };
            let second = (cell.rows != SampleRows::Frame).then_some(y ^ 1);
            for line in [Some(y), second].into_iter().flatten() {
                let Some(at) = image.pixel_center((x, line)) else {
                    continue;
                };
                let mv = if line == y {
                    cell.motion
                } else {
                    let Some(other) = map.prediction_at(x, line) else {
                        continue;
                    };
                    other.motion
                };
                for (list, motion) in mv.into_iter().enumerate() {
                    if let Some(motion) = motion {
                        arrow(
                            window,
                            at,
                            motion_delta(motion, image.scale),
                            motion_color(list),
                        );
                    }
                }
            }
        }
    }
}

fn dense(area: BlockRect, step: u32) -> bool {
    // Either viewport edge can cut through a cell in a cropped or panned image.
    let count = |n: u32| u64::from(n.saturating_sub(1).div_ceil(step)) + 1;
    count(area.width) * count(area.height) > 8_192
}

fn dense_grid(area: BlockRect, step: u32, fields: bool) -> bool {
    dense(area, step)
        || (fields && u64::from(area.width.div_ceil(step) + 1) * u64::from(area.height) > 8192)
}

fn overview_size(w: u32, h: u32, step: u32) -> (u32, u32) {
    let step = step.max(w.max(h).div_ceil(640));
    (w.div_ceil(step), h.div_ceil(step))
}

pub(super) fn overview(
    store: &EngineStore,
    video: &VideoViewport,
    frame: &DecodedVideoFrame,
) -> Option<Arc<RenderImage>> {
    if matches!(
        video.blocks,
        BlockOverlay::Off | BlockOverlay::Grid | BlockOverlay::Motion
    ) {
        return None;
    }
    let map = frame.blocks.as_ref()?.motion_grid()?;
    let step = sample_step(video.blocks, map.sampling());
    let (w, h) = (frame.width(), frame.height());
    if !dense_grid(video.visible_pixels()?, step, map.interleaved_fields()) {
        return None;
    }
    let (cols, rows) = overview_size(w, h, step);
    store.active_block_overview(video.blocks, || {
        // Sample the center of each tile in visible, cropped luma coordinates.
        let center = |i: u32, count: u32, extent: u32| {
            (u64::from(2 * i + 1) * u64::from(extent) / u64::from(2 * count)) as u32
        };
        RgbaImage::from_fn(cols, rows, |x, y| {
            let (x, y) = (center(x, cols, w), center(y, rows, h));
            let sample = |line| {
                let (rows, color) = if video.blocks == BlockOverlay::Qp {
                    let b = map.at(x, line)?;
                    (
                        b.evidence.rows,
                        block_color(video.blocks, b, frame.source_bit_depth())?,
                    )
                } else {
                    let c = map.prediction_at(x, line)?;
                    (c.rows, Band::at(video.blocks, c.mode, c.motion)?.swatch().1)
                };
                let c = tint(video.blocks, color).to_rgb();
                Some((rows, [c.b, c.g, c.r, c.a]))
            };
            let Some((rows, mut color)) = sample(y) else {
                return Rgba([0; 4]);
            };
            // A zoomed-out tile represents both fields. Preserve both
            // contributions even when every tile centre is on an even line.
            if rows != SampleRows::Frame
                && let Some((_, other)) = sample(y ^ 1)
            {
                color = std::array::from_fn(|i| (color[i] + other[i]) * 0.5);
            }
            Rgba(color.map(|v| (v * 255.) as u8))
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

/// Bound both axes uniformly. A hard stop in raster order makes the
/// bottom half of a large picture look as though no blocks were decoded.
fn region_step(area: BlockRect, scale: f32) -> u32 {
    let visual = (5. / scale.max(0.001)).ceil() as u32;
    let budget = area.width.max(area.height).div_ceil(256);
    visual.max(budget).max(4).next_power_of_two()
}

/// Field partitions are one visible row high. At a scale where a row
/// can carry an outline, visit both parities and spend the remaining
/// sampling budget horizontally. Never outline the intervening field.
fn grid_steps(area: BlockRect, scale: f32, fields: bool) -> Option<(u32, u32)> {
    if !fields {
        let step = region_step(area, scale);
        return Some((step, step));
    }
    if scale < 3. || area.height == 0 {
        return None;
    }
    // region_samples includes the clipped right edge even when it
    // misses the sampling lattice. Reserve one visit per row for it.
    let columns = (256u32 * 256 / area.height).checked_sub(1)?;
    if columns == 0 {
        return None;
    }
    let step = area
        .width
        .div_ceil(columns)
        .max(4)
        .checked_next_power_of_two()?;
    Some((step, 1))
}

/// Visit both clipped edges of the viewport. The previous sample lets a
/// variable-size region draw only once, even with an unaligned crop.
fn region_samples(start: u32, length: u32, step: u32) -> impl Iterator<Item = (u32, u32)> {
    let last = start.saturating_add(length.saturating_sub(1));
    (start..last)
        .step_by(step as usize)
        .chain((length > 0).then_some(last))
        .scan(start, |first, point| {
            let interval = (*first, point);
            *first = point.saturating_add(1);
            Some(interval)
        })
}

/// Rectangular luma leaves share viewport sampling and pinning. Their
/// prediction, quantizer and motion units stay with the respective codec.
fn paint_leaves<L>(
    window: &mut Window,
    bounds: Bounds<Pixels>,
    video: &VideoViewport,
    image: &VideoGeometry,
    at: impl Fn(u32, u32) -> Option<(BlockRect, BlockRect, L)>,
    color: impl Fn(L) -> Hsla,
    motion: impl Fn(L) -> [Option<Point<Pixels>>; 2],
) {
    if matches!(video.blocks, BlockOverlay::Off | BlockOverlay::References) {
        return;
    }
    let Some(area) = image.visible_pixels(bounds) else {
        return;
    };
    let step = if video.blocks == BlockOverlay::Motion {
        motion_step(area, image.scale)
    } else {
        region_step(area, image.scale)
    };
    let vectors = |window: &mut Window, start, leaf| {
        for (index, delta) in motion(leaf).into_iter().enumerate() {
            if let Some(delta) = delta {
                arrow(window, start, delta, motion_color(index));
            }
        }
    };
    let mask = ContentMask {
        bounds: bounds.intersect(&image.bounds),
    };
    window.with_content_mask(Some(mask), |window| {
        for (top, y) in region_samples(area.y, area.height, step) {
            for (left, x) in region_samples(area.x, area.width, step) {
                let Some((r, _, leaf)) = at(x, y) else {
                    continue;
                };
                // A large leaf may cover several sampled points.
                if r.x.max(area.x) < left || r.y.max(area.y) < top {
                    continue;
                }
                let rect = image.block_bounds(r);
                match video.blocks {
                    BlockOverlay::Grid => {
                        window.paint_quad(outline(rect, colors::field(), BorderStyle::Solid))
                    }
                    BlockOverlay::Motion => vectors(window, rect.center(), leaf),
                    BlockOverlay::Qp | BlockOverlay::Prediction => {
                        window.paint_quad(fill(rect, color(leaf).opacity(0.54)))
                    }
                    BlockOverlay::Off | BlockOverlay::References => {}
                }
            }
        }
        // A pinned or hovered leaf is exact even on a sampled overview.
        if let Some(p) = video.probe()
            && let Some((rect, parent, leaf)) = at(p.0, p.1)
        {
            window.paint_quad(outline(
                image.block_bounds(parent),
                colors::accent(),
                BorderStyle::Solid,
            ));
            window.paint_quad(outline(
                image.block_bounds(rect),
                colors::warning(),
                BorderStyle::Solid,
            ));
            if video.blocks == BlockOverlay::Motion
                && let Some(center) = image.pixel_center(p)
            {
                vectors(window, center, leaf);
            }
        }
    });
}

fn rectangle(r: BlockRect) -> String {
    format!("{} × {} @ ({}, {})", r.width, r.height, r.x, r.y)
}

fn paint_regions(
    window: &mut Window,
    bounds: Bounds<Pixels>,
    video: &VideoViewport,
    image: &VideoGeometry,
    map: &analyzer_playback::BlockMap,
    probe: &dyn analyzer_playback::regions::RegionProbe,
) {
    let Some(area) = image.visible_pixels(bounds) else {
        return;
    };
    let clip = bounds.intersect(&image.bounds);
    window.with_content_mask(Some(ContentMask { bounds: clip }), |window| {
        let draw_motion = |window: &mut Window, p| {
            let Some(center) = image.pixel_center(p) else {
                return;
            };
            probe.visit_motion(p, &mut |mv| {
                let k = image.scale / f32::from(mv.denominator.get());
                arrow(
                    window,
                    center,
                    point(px(mv.delta[0] as f32 * k), px(mv.delta[1] as f32 * k)),
                    colors::warning(),
                );
            });
        };
        if video.blocks == BlockOverlay::Motion {
            let step = motion_step(area, image.scale);
            let crop = map.picture_geometry().crop;
            for y in motion_samples(area.y, area.height, crop.height, step) {
                for x in motion_samples(area.x, area.width, crop.width, step) {
                    draw_motion(window, (x, y));
                }
            }
        }
        if video.blocks == BlockOverlay::Grid
            && let Some((sx, sy)) = grid_steps(area, image.scale, probe.interleaved_fields())
        {
            for (top, y) in region_samples(area.y, area.height, sy) {
                for (left, x) in region_samples(area.x, area.width, sx) {
                    let draw = |window: &mut Window, rect: BlockRect, color: Hsla| {
                        if rect.x.max(area.x) >= left
                            && rect.y.max(area.y) >= top
                            && rect.width >= sx
                            && rect.height >= sy
                        {
                            window.paint_quad(outline(
                                image.block_bounds(rect),
                                color,
                                BorderStyle::Solid,
                            ));
                        }
                    };
                    if image.scale >= 1.5
                        && let Some(layout) = probe.layout((x, y))
                    {
                        if image.scale >= 3. {
                            draw(
                                window,
                                layout.transform,
                                colors::text_secondary().opacity(0.32),
                            );
                        }
                        draw(window, layout.prediction, colors::field().opacity(0.6));
                    }
                    if let Some(unit) = map.region_at(x, y) {
                        draw(window, unit.rect, colors::accent().opacity(0.8));
                    }
                }
            }
        }
        let Some(p) = video.probe() else {
            return;
        };
        if let Some(region) = map.region_at(p.0, p.1) {
            window.paint_quad(outline(
                image.block_bounds(region.rect),
                colors::accent(),
                BorderStyle::Solid,
            ));
        }
        if let Some(layout) = probe.layout(p) {
            window.paint_quad(outline(
                image.block_bounds(layout.prediction),
                colors::field(),
                BorderStyle::Solid,
            ));
            window.paint_quad(outline(
                image.block_bounds(layout.transform),
                colors::warning(),
                BorderStyle::Solid,
            ));
            if video.blocks == BlockOverlay::Motion {
                draw_motion(window, p);
            }
        }
    });
}

/// At a readable zoom, outline only the selected field's display rows.
pub(super) fn outline_grid(
    window: &mut Window,
    image: &VideoGeometry,
    area: BlockRect,
    rows: SampleRows,
    color: Hsla,
    style: BorderStyle,
) {
    if rows == SampleRows::Frame || image.scale * window.scale_factor() < 2. {
        window.paint_quad(outline(image.block_bounds(area), color, style));
    } else {
        for y in (area.y..area.y + area.height).step_by(rows.step() as usize) {
            window.paint_quad(outline(
                image.block_bounds(BlockRect {
                    y,
                    height: 1,
                    ..area
                }),
                color,
                style,
            ));
        }
    }
}

// Draw only the parts of this line that start a new coding region.
// Adjacent columns may have different vertical sampling. A crop can
// cut through either edge of the first or last visible region.
fn horizontal_runs(
    span: std::ops::Range<u32>,
    mut block: impl FnMut(u32) -> Option<(u32, bool)>,
    mut draw: impl FnMut(u32, u32),
) {
    let mut x = span.start;
    let mut run = None;
    while x < span.end {
        let Some((end, starts)) = block(x) else {
            return;
        };
        let end = end.min(span.end);
        if end <= x {
            return;
        }
        if starts && run.is_none() {
            run = Some(x);
        }
        if (!starts || end == span.end)
            && let Some(left) = run.take()
        {
            draw(left, if starts { end } else { x });
        }
        x = end;
    }
}

pub(super) fn paint(
    window: &mut Window,
    bounds: Bounds<Pixels>,
    video: &VideoViewport,
    image: &VideoGeometry,
    map: &analyzer_playback::BlockMap,
    depth: u8,
    overview: Option<Arc<RenderImage>>,
) {
    if let Some(blocks) = map.av2_blocks() {
        return av2::paint(window, bounds, video, image, blocks, depth);
    }
    if let Some(units) = map.coding_units() {
        return coding_units::paint(window, bounds, video, image, units, depth);
    }
    // The detailed partition grid can coexist with native motion, QP,
    // reference and prediction overlays on the same picture.
    if let Some(probe) = map.regions()
        && (map.motion_grid().is_none() || video.blocks == BlockOverlay::Grid)
    {
        return paint_regions(window, bounds, video, image, map, probe);
    }
    if video.blocks == BlockOverlay::Off {
        return;
    }
    let Some(area) = image.visible_pixels(bounds) else {
        return;
    };
    let Some(grid) = map.motion_grid() else {
        return;
    };
    let sampling = grid.sampling();
    let Some(first) = grid.at(area.x, area.y) else {
        return;
    };
    let probe = video
        .probe()
        .and_then(|p| Some((map.at(p.0, p.1)?, image.pixel_center(p)?)));
    let clip = bounds.intersect(&image.bounds);
    window.with_content_mask(Some(ContentMask { bounds: clip }), |window| {
        if video.blocks == BlockOverlay::Motion {
            paint_motion_field(window, image, map, area);
            if let Some((block, center)) = probe {
                outline_grid(
                    window,
                    image,
                    block.cell,
                    block.evidence.rows,
                    colors::warning(),
                    BorderStyle::Solid,
                );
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
            return;
        }
        let step = sample_step(video.blocks, sampling);
        let detail = if dense_grid(area, step, grid.interleaved_fields()) {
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
            && (video.blocks != BlockOverlay::Grid || sampling.subdivides)
        {
            // Adjacent CUs can have different heights. Advance to the nearest
            // lower edge, painting a tall CU only on its first visible row.
            let mut edges = None;
            let mut y = rect.y;
            while y < rect.y + rect.height {
                let mut x = rect.x;
                let mut next_y = rect.y + rect.height;
                while x < rect.x + rect.width {
                    let Some(block) = grid.at(x, y) else { return };
                    // A single MB or CU can select several reference lists.
                    // Keep the actual CU edges independent of the color grid.
                    let tile = if step == 4 { block.cell } else { block.unit };
                    let field = block.evidence.rows != SampleRows::Frame;
                    if (field || y == rect.y || y == tile.y)
                        && let Some(color) = block_color(video.blocks, block, depth)
                    {
                        let stripe = if field {
                            BlockRect {
                                y,
                                height: 1,
                                ..tile
                            }
                        } else {
                            tile
                        };
                        window.paint_quad(fill(
                            image.block_bounds(stripe),
                            tint(video.blocks, color),
                        ));
                    }
                    if (x == rect.x || x == block.unit.x) && (y == rect.y || y == block.unit.y) {
                        let quad = image.block_bounds(block.unit);
                        for (start, end) in cu_edges(block.grid, block.unit, quad) {
                            let path = edges.get_or_insert_with(|| PathBuilder::stroke(px(1.)));
                            path.move_to(start);
                            path.line_to(end);
                        }
                    }
                    x = tile.x + tile.width;
                    next_y = next_y.min(if field { y + 1 } else { tile.y + tile.height });
                }
                y = next_y;
            }
            if let Some(edges) = edges
                && let Ok(path) = edges.build()
            {
                let opacity = if step == 4 { 0.15 } else { 0.38 };
                window.paint_path(path, colors::text_primary().opacity(opacity));
            }
        }

        // Draw shared CTU or macroblock edges just once, including when a crop cuts through
        // the first column or row. The content mask clips any panned edges.
        if first.grid_size as f32 * image.scale >= 4. {
            let interleaved = grid.interleaved_fields();
            let mut grid = PathBuilder::stroke(px(1.));
            for x in (first.grid.x + first.grid.width..area.x + area.width)
                .step_by(first.grid_size as usize)
            {
                let edge = image.bounds.left() + px(x as f32 * image.scale);
                grid.move_to(point(edge, clip.top()));
                grid.line_to(point(edge, clip.bottom()));
            }
            let crop = map.picture_geometry().crop;
            let n = first.grid_size;
            let start = area.y + n - (area.y + crop.y) % n;
            for y in (start..area.y + area.height).step_by(n as usize) {
                let edge = image.bounds.top() + px(y as f32 * image.scale);
                if !interleaved {
                    grid.move_to(point(clip.left(), edge));
                    grid.line_to(point(clip.right(), edge));
                    continue;
                }
                horizontal_runs(
                    area.x..area.x + area.width,
                    |x| {
                        let b = map.at(x, y)?;
                        Some((b.grid.x + b.grid.width, b.grid.y == y))
                    },
                    |from, to| {
                        let at =
                            |x: u32| point(image.bounds.left() + px(x as f32 * image.scale), edge);
                        grid.move_to(at(from));
                        grid.line_to(at(to));
                    },
                );
            }
            if let Ok(path) = grid.build() {
                let color = if video.blocks != BlockOverlay::Grid {
                    colors::bg_canvas().opacity(0.55)
                } else {
                    colors::config().opacity(0.9)
                };
                window.paint_path(path, color);
            }
        }
        if let Some((block, center)) = probe {
            if block.unit != block.grid {
                window.paint_quad(outline(
                    image.block_bounds(block.grid),
                    colors::config(),
                    BorderStyle::Solid,
                ));
            }
            outline_grid(
                window,
                image,
                block.unit,
                block.evidence.rows,
                colors::warning(),
                BorderStyle::Solid,
            );
            // The dashed box marks the queried 4×4 cell. Its edges can
            // lie inside a prediction or transform unit.
            let quad = image.block_bounds(block.cell);
            let threshold = px(14. / window.scale_factor());
            if quad.size.width >= threshold && quad.size.height >= threshold {
                outline_grid(
                    window,
                    image,
                    block.cell,
                    block.evidence.rows,
                    colors::text_primary(),
                    BorderStyle::Dashed,
                );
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

fn swatch(label: impl IntoElement, color: Hsla) -> impl IntoElement {
    div()
        .flex_none()
        .flex()
        .items_center()
        .gap_1()
        .child(div().size(px(9.)).rounded_sm().bg(color))
        .child(label)
}

fn distribution_summary(mode: BlockOverlay, stats: PredictionStats) -> Cow<'static, str> {
    let used = stats.referenced();
    if stats.intra == stats.cells {
        t!("video_all_intra", count = stats.cells)
    } else if used == 0 {
        t!("video_no_motion", count = stats.cells)
    } else if mode == BlockOverlay::Motion && stats.displaced == 0 {
        t!("video_all_static", count = used)
    } else if mode == BlockOverlay::Motion {
        t!("video_displaced", moving = stats.displaced, count = used)
    } else {
        t!("video_grid_total", count = stats.cells)
    }
}

/// The overlay legend and the sidebar describe the same visible grid. A
/// bidirectional cell occupies one segment, even if both vectors are zero.
fn distribution_bar(mode: BlockOverlay, stats: PredictionStats) -> (gpui::Div, gpui::Div) {
    let mut bar = div().flex().h(px(7.)).rounded_sm().overflow_hidden();
    let mut legend = div().flex().items_center().gap_2();
    for band in Band::legend(mode) {
        let count = band.cells(stats);
        if count == 0 {
            continue;
        }
        let (label, color) = band.swatch();
        bar = bar.child(
            div()
                .h_full()
                .w(gpui::relative(count as f32 / stats.cells as f32))
                .bg(color),
        );
        legend = legend.child(swatch(format!("{label} {count}"), color));
    }
    (bar, legend)
}

/// One entry per visible cell, never one per motion vector. The on-picture
/// legend and the chart share both classification and colour.
fn breakdown(mode: BlockOverlay, stats: PredictionStats, width: f32) -> gpui::Div {
    let prediction = mode == BlockOverlay::Prediction;
    let id = if prediction {
        "picture-modes"
    } else {
        "picture-lists"
    };
    let title = if prediction {
        t!("inspector_prediction_modes")
    } else {
        t!("inspector_lists")
    };
    let rows: Vec<_> = Band::legend(mode)
        .iter()
        .copied()
        .filter_map(|band| {
            let count = band.cells(stats);
            let (name, color) = band.swatch();
            (count > 0).then(|| (name.into_owned(), color, count))
        })
        .collect();
    let percentage = move |n: u64| super::references::fraction_label(n, stats.cells, 2);
    let legend =
        stack()
            .flex_1()
            .min_w_0()
            .gap_1()
            .children(rows.iter().map(|(name, color, count)| {
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap_2()
                    .flex_wrap()
                    .text_size(metrics().small)
                    .child(swatch(name.clone(), *color))
                    .child(div().flex_1())
                    .child(div().child(count.to_string()))
                    .child(
                        note(percentage(*count))
                            .min_w(metrics().small * 4.6)
                            .text_right(),
                    )
            }));
    let mut body = stack().child(heading(title.clone()));
    if width < 246. {
        let (bar, _) = distribution_bar(mode, stats);
        body = body.child(bar.w_full()).child(legend);
    } else {
        let chart = PieChart::new(rows)
            .id(id)
            .accessibility_label(title.into_owned())
            .value(|row| row.2 as f32)
            .color(|row| row.1)
            .inner_radius_ratio(0.68)
            .tooltip_name(|row| row.0.clone().into())
            .tooltip_value(move |row, _, _| format!("{} · {}", row.2, percentage(row.2)).into())
            .appear(false);
        let side =
            px((width * 0.31).clamp(72., 116.) * crate::design::current().text_size.factor());
        body = body.child(
            div()
                .w_full()
                .flex()
                .items_center()
                .gap_3()
                .child(div().size(side).flex_none().child(chart))
                .child(legend),
        );
    }
    body
}

pub(super) fn picture_summary(
    stats: PredictionStats,
    overlay: BlockOverlay,
    layout: InspectorLayout,
) -> gpui::Div {
    let mut charts = [BlockOverlay::Prediction, BlockOverlay::References];
    if matches!(overlay, BlockOverlay::References | BlockOverlay::Motion) {
        charts.swap(0, 1);
    }
    let columns = layout.columns(263., charts.len());
    let width = (layout.content + 12.) / f32::from(columns) - 12.;
    let used = stats.referenced();
    let mut section = group()
        .child(section_title(
            t!("video_grid_total", count = stats.cells),
            "4 × 4 px",
        ))
        .child(note(distribution_summary(BlockOverlay::Motion, stats)));
    if used != 0 {
        let ratio = stats.displaced as f64 / used as f64;
        section = section
            .child(section_title(
                t!("inspector_displaced"),
                super::references::fraction_label(stats.displaced, used, 2),
            ))
            .child(
                div()
                    .w_full()
                    .h(px(6.))
                    .rounded_sm()
                    .overflow_hidden()
                    .bg(colors::bg_canvas())
                    .child(
                        div()
                            .h_full()
                            .w(gpui::relative(ratio as f32))
                            .bg(colors::accent()),
                    ),
            );
    }
    section
        .child(
            div()
                .w_full()
                .grid()
                .grid_cols(columns)
                .gap_3()
                .children(charts.map(|mode| breakdown(mode, stats, width))),
        )
        .child(note(t!("inspector_count_once")))
}

fn distribution(mode: BlockOverlay, stats: Option<PredictionStats>) -> Option<AnyElement> {
    if !matches!(
        mode,
        BlockOverlay::Motion | BlockOverlay::References | BlockOverlay::Prediction
    ) {
        return None;
    }
    let mut row = div().flex_none().flex().items_center().gap_2();
    let Some(stats) = stats.filter(|s| s.cells > 0) else {
        return Some(row.child(t!("video_grid_unmeasured")).into_any_element());
    };
    row = row.child(distribution_summary(mode, stats));
    if mode != BlockOverlay::Motion {
        let (bar, legend) = distribution_bar(mode, stats);
        row = row.child(legend).child(bar.w(px(88.)));
    }
    Some(row.into_any_element())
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
    let blocks = frame.blocks.as_ref()?;
    let mut row = div()
        .id("video-block-probe")
        .w_full()
        .h(crate::design::metrics().control)
        .flex_none()
        .flex()
        .items_center()
        .gap_2()
        .text_xs()
        .whitespace_nowrap()
        .overflow_x_scroll();
    if let Some(av2) = blocks.av2_blocks() {
        return av2::readout(row, video, av2, frame.source_bit_depth());
    }
    if let Some(units) = blocks.coding_units() {
        return coding_units::readout(row, video, units, frame.source_bit_depth());
    }
    let map = blocks.motion_grid()?;
    let stats = services.engine.read(cx).active_prediction_stats();
    row = row.children(distribution(video.blocks, stats));
    let Some(block) = video.probe().and_then(|(x, y)| map.at(x, y)) else {
        let details = map.sampling();
        let message = if video.blocks == BlockOverlay::Motion {
            t!("video_motion_help")
        } else if video
            .visible_pixels()
            .is_some_and(|area| dense(area, sample_step(video.blocks, details)))
        {
            match video.blocks {
                BlockOverlay::Grid => t!("video_blocks_help"),
                BlockOverlay::Qp => t!("video_qp_help"),
                _ => t!("video_cells_help"),
            }
        } else {
            t!("video_pin_help")
        };
        if video.blocks == BlockOverlay::Qp {
            row = row.child("QP");
            let low = -6 * frame.source_bit_depth().saturating_sub(8).min(8) as i8;
            for qp in [low, 12, 24, 36, 51] {
                row = row.child(swatch(
                    qp.to_string(),
                    qp_color(qp, frame.source_bit_depth()),
                ));
            }
        }
        if video.blocks == BlockOverlay::Motion {
            row = row
                .child(swatch("L0", motion_color(0)))
                .child(swatch("L1", motion_color(1)));
        }
        if stats.is_none() {
            for band in Band::legend(video.blocks) {
                let (label, color) = band.swatch();
                row = row.child(swatch(label, color));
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
    if let Some(band) = Band::at(video.blocks, block.mode, block.motion) {
        let (label, color) = band.swatch();
        row = row.child(swatch(label, color));
    }
    let Some(probe) = tab
        .session
        .picture_references(frame_id)
        .and_then(|picture| project_video_block(picture, block))
    else {
        return Some(row.child(t!("video_missing_slice")).into_any_element());
    };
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
            t!("video_slice", slice = block.slice_index + 1).into_owned(),
            EntityAnchor::SubUnit(probe.slice),
            t!("video_slice_hint", qp = block.slice_qp_y).into_owned(),
        ));
    for (list, motion) in probe.motion.into_iter().enumerate() {
        let Some(motion) = motion else {
            if let Some(mv) = block.motion[list] {
                row =
                    row.child(t!("video_unresolved", list = list, index = mv.slot()).into_owned());
            }
            continue;
        };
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
                .child(t!("video_hover")),
        );
    }
    Some(row.into_any_element())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_distributions_cover_the_picture_without_double_counting_lists() {
        let stats = PredictionStats {
            cells: 11,
            intra: 2,
            skip: 3,
            direct: 1,
            pcm: 1,
            palette: 1,
            inter: 3,
            l0_only: 3,
            l1_only: 2,
            both: 2,
            displaced: 0,
        };
        for mode in [BlockOverlay::Prediction, BlockOverlay::References] {
            assert_eq!(
                Band::legend(mode)
                    .iter()
                    .map(|band| band.cells(stats))
                    .sum::<u64>(),
                stats.cells
            );
        }
        assert_eq!(Band::Both.cells(stats), 2);
        assert_eq!(Band::NoRef.cells(stats), 4);
        assert_eq!(Band::Mode(Prediction::Palette).cells(stats), 1);
        assert_eq!(
            distribution_summary(BlockOverlay::Motion, stats),
            t!("video_all_static", count = 7)
        );
    }

    #[test]
    fn field_grid_preserves_both_parities_and_clipped_rows_without_a_full_image_scan() {
        let area = BlockRect {
            x: 17,
            y: 9,
            width: 603,
            height: 359,
        };
        let (sx, sy) = grid_steps(area, 4., true).unwrap();
        assert_eq!((sx, sy), (4, 1));
        let rows = region_samples(area.y, area.height, sy);
        assert!(rows.eq((9..368).map(|y| (y, y))));
        assert_eq!(grid_steps(area, 1., true), None);
        assert_eq!(grid_steps(area, 4., false), Some((4, 4)));
        let large = BlockRect {
            x: 0,
            y: 0,
            width: 3840,
            height: 2160,
        };
        let (sx, sy) = grid_steps(large, 3., true).unwrap();
        assert_eq!(sy, 1);
        assert!(region_samples(0, large.width, sx).count() * large.height as usize <= 65_536);
    }

    #[test]
    fn zoomed_out_region_overlay_reaches_the_last_row_and_column() {
        let area = BlockRect {
            x: 13,
            y: 11,
            width: 3827,
            height: 2149,
        };
        let step = region_step(area, 0.35);
        assert_eq!(step, 16);
        for (start, length) in [(area.x, area.width), (area.y, area.height)] {
            let mut next = start;
            let mut count = 0;
            for (first, sample) in region_samples(start, length, step) {
                assert_eq!(first, next);
                assert!((first..first + step).contains(&sample));
                next = sample + 1;
                count += 1;
            }
            assert!(count <= 257);
            assert_eq!(next, start + length);
        }
        assert_eq!(region_samples(0, 0, step).count(), 0);
    }

    #[test]
    fn horizontal_runs_stop_at_columns_with_no_boundary_on_this_line() {
        let mut lines = Vec::new();
        horizontal_runs(
            5..73,
            |x| Some(((x / 16 + 1) * 16, x / 16 != 2)),
            |a, b| lines.push((a, b)),
        );
        assert_eq!(lines, [(5, 32), (48, 73)]);
    }

    #[test]
    fn sampled_motion_is_bounded_and_uses_cell_aligned_steps() {
        for (size, scale) in [
            (64u32, 10.),
            (1920, 0.5),
            (3840, 1.),
            (7680, 0.12),
            (65535, 0.025),
        ] {
            let area = BlockRect {
                x: 0,
                y: 0,
                width: size,
                height: size,
            };
            let step = motion_step(area, scale);
            assert!(step.is_multiple_of(4));
            assert!(size.div_ceil(step) <= 36);
        }
    }
    #[test]
    fn panning_crops_the_motion_grid_without_moving_its_samples() {
        let all = motion_samples(0, 101, 101, 24).collect::<Vec<_>>();
        assert_eq!(all, [12, 36, 60, 84, 98]);
        for start in 0..101 {
            assert!(
                motion_samples(start, 32, 101, 24).eq(all
                    .iter()
                    .copied()
                    .filter(|n| (start..start + 32).contains(n)))
            );
        }
    }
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
        let small_units = GridSampling {
            unit_step: std::num::NonZeroU32::new(8).unwrap(),
            subdivides: true,
        };
        let large_units = GridSampling {
            unit_step: std::num::NonZeroU32::new(16).unwrap(),
            subdivides: false,
        };
        let step = sample_step(BlockOverlay::Qp, large_units);
        assert!(dense(area, step));
        assert!(dense(area, sample_step(BlockOverlay::Grid, small_units)));
        assert_eq!(overview_size(3840, 2160, step), (240, 135));
        assert_eq!(overview_size(16384, 8192, step), (631, 316));
        let small = BlockRect {
            width: 800,
            height: 600,
            ..area
        };
        assert!(!dense(small, step));
        for mode in [BlockOverlay::References, BlockOverlay::Prediction] {
            for details in [large_units, small_units] {
                let step = sample_step(mode, details);
                assert_eq!(step, 4);
                assert!(dense(small, step));
                assert!(!dense(
                    BlockRect {
                        width: 320,
                        height: 240,
                        ..area
                    },
                    step
                ));
                assert_eq!(overview_size(3840, 2160, step), (640, 360));
            }
        }
    }

    #[test]
    fn reference_colors_use_real_slots_even_at_zero_motion() {
        let mv = Some(MotionVector {
            field: None,
            dx: 0,
            dy: 0,
            ref_idx: 1,
        });
        let band = |mode, motion| Band::at(BlockOverlay::References, mode, motion).unwrap();
        assert_eq!(band(Prediction::Inter, [mv, None]), Band::L0);
        assert_eq!(band(Prediction::Inter, [None, mv]), Band::L1);
        assert_eq!(band(Prediction::Skip, [mv, mv]), Band::Both);
        assert_eq!(band(Prediction::Direct, [None, None]), Band::Unknown);
        assert_eq!(band(Prediction::Intra, [None, None]), Band::NoRef);
        assert_eq!(band(Prediction::Pcm, [None, None]), Band::NoRef);
        assert_eq!(band(Prediction::Palette, [None, None]), Band::NoRef);
        assert_eq!(band(Prediction::Intra, [mv, None]), Band::Unknown);
        for mode in [BlockOverlay::References, BlockOverlay::Prediction] {
            for (i, band) in Band::legend(mode).iter().enumerate() {
                for previous in &Band::legend(mode)[..i] {
                    assert_ne!(band.swatch().1, previous.swatch().1);
                }
            }
        }
    }

    #[test]
    fn decoded_probe_and_overview_agree_on_reference_and_prediction_colors() {
        use analyzer_core::{ByteSource, FrameId};
        use analyzer_decode::VideoDecoder;

        for (input, format, expected) in [
            (
                include_bytes!("../../../../decode/tests/avc_cabac.h264").as_slice(),
                analyzer_inputs::formats::AVC_ANNEX_B,
                Band::Both,
            ),
            (
                include_bytes!("../../../../decode/tests/translation.h265").as_slice(),
                analyzer_inputs::formats::HEVC_ANNEX_B,
                Band::L0,
            ),
        ] {
            let source = ByteSource::from_bytes("fixture", input.into());
            let session = analyzer_inputs::Inputs::from_source(source, format).unwrap();
            let state = analyzer_decode::playback()
                .video()
                .decode_frame(&session, FrameId(4));
            let frame = state.frame().unwrap();
            let map = frame.blocks.as_ref().unwrap();
            let cell = map.prediction_at(32, 32).unwrap();
            let block = map.at(32, 32).unwrap();
            for (overlay, band) in [
                (BlockOverlay::References, expected),
                (BlockOverlay::Prediction, Band::Mode(block.mode)),
            ] {
                let sampled = Band::at(overlay, cell.mode, cell.motion).unwrap();
                assert_eq!(sampled, band);
                assert_eq!(
                    block_color(overlay, block, frame.source_bit_depth()),
                    Some(sampled.swatch().1)
                );
            }
        }
    }

    #[test]
    fn quarter_sample_displacements_follow_source_zoom() {
        let mv = MotionVector {
            field: None,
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
