//! VVC observations are rectangular luma leaves, not a fixed motion grid.
//! Only a uniform spatial MvLX has a single arrow per reference list.
use super::*;
use crate::widgets::inspector::value;
use analyzer_core::ReferenceSource;
use analyzer_playback::{
    CodingUnits,
    model::{CodingMode, CodingUnit, SpatialMotion, SpatialTranslation},
};

fn qp_color(qp: i8, depth: u8) -> Hsla {
    let (low, _) = qp_range(depth);
    let t = (f32::from(i16::from(qp) - low) / f32::from(63 - low)).clamp(0., 1.);
    hsla((1. - t) * 0.63, 0.87, 0.54, 1.)
}

fn mode_color(mode: CodingMode) -> Hsla {
    match mode {
        CodingMode::Intra => colors::audio(),
        CodingMode::Inter => colors::field(),
        CodingMode::Ibc => colors::escape(),
        CodingMode::Palette => colors::config(),
    }
}

fn delta(mv: SpatialTranslation, scale: f32) -> Point<Pixels> {
    let k = scale / 16.;
    point(px(mv.dx_16 as f32 * k), px(mv.dy_16 as f32 * k))
}

fn vectors(window: &mut Window, start: Point<Pixels>, scale: f32, motion: SpatialMotion) {
    if let SpatialMotion::Translational(vectors) = motion {
        for (list, mv) in vectors.into_iter().enumerate() {
            if let Some(mv) = mv {
                arrow(window, start, delta(mv, scale), motion_color(list));
            }
        }
    }
}

pub(super) fn paint(
    window: &mut Window,
    bounds: Bounds<Pixels>,
    video: &VideoViewport,
    image: &VideoGeometry,
    units: &dyn CodingUnits,
    depth: u8,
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
    let mask = ContentMask {
        bounds: bounds.intersect(&image.bounds),
    };
    window.with_content_mask(Some(mask), |window| {
        for (top, y) in region_samples(area.y, area.height, step) {
            for (left, x) in region_samples(area.x, area.width, step) {
                let Some(cu) = units.at(x, y) else {
                    continue;
                };
                let r = cu.rect;
                // A large leaf may cover several sampled points.
                if r.x.max(area.x) < left || r.y.max(area.y) < top {
                    continue;
                }
                let rect = image.block_bounds(r);
                match video.blocks {
                    BlockOverlay::Grid => {
                        window.paint_quad(outline(rect, colors::field(), BorderStyle::Solid))
                    }
                    BlockOverlay::Motion => vectors(window, rect.center(), image.scale, cu.motion),
                    BlockOverlay::Qp => {
                        window.paint_quad(fill(rect, qp_color(cu.qp_y, depth).opacity(0.54)))
                    }
                    BlockOverlay::Prediction => {
                        window.paint_quad(fill(rect, mode_color(cu.mode).opacity(0.54)))
                    }
                    BlockOverlay::Off | BlockOverlay::References => {}
                }
            }
        }
        // A pinned or hovered leaf is exact even on a sampled overview.
        if let Some(p) = video.probe()
            && let Some(cu) = units.at(p.0, p.1)
        {
            window.paint_quad(outline(
                image.block_bounds(cu.ctu),
                colors::accent(),
                BorderStyle::Solid,
            ));
            window.paint_quad(outline(
                image.block_bounds(cu.rect),
                colors::warning(),
                BorderStyle::Solid,
            ));
            if video.blocks == BlockOverlay::Motion
                && let Some(center) = image.pixel_center(p)
            {
                vectors(window, center, image.scale, cu.motion);
            }
        }
    });
}

fn rectangle(r: BlockRect) -> String {
    format!("{} × {} @ ({}, {})", r.width, r.height, r.x, r.y)
}

fn translation(mv: SpatialTranslation) -> String {
    let source = match mv.source {
        ReferenceSource::Generated { .. } => t!("ref_generated").into_owned(),
        _ => mv.source.to_string(),
    };
    format!(
        "{source} · POC {} · ({:+},{:+})/16",
        mv.poc, mv.dx_16, mv.dy_16
    )
}

pub(in crate::views::video) fn inspect(cu: CodingUnit) -> gpui::Div {
    let mut panel = group()
        .child(heading(t!("pixel_unit")))
        .child(value("CU", rectangle(cu.rect)))
        .child(value(t!("video_cu_coded"), rectangle(cu.coded_rect)))
        .child(value(t!("pixel_prediction"), cu.mode.label()))
        .child(value(
            "QpY / SliceQpY",
            format!("{} / {}", cu.qp_y, cu.slice_qp_y),
        ))
        .child(value(
            "QT / MTT",
            format!("{} / {}", cu.qt_depth, cu.mtt_depth),
        ))
        .child(value(
            "Skip / Merge",
            format!("{} / {}", u8::from(cu.skip), u8::from(cu.merge)),
        ));
    if let Some(mode) = cu.intra_mode {
        panel = panel.child(value("IntraPredModeY", mode.to_string()));
    }
    match cu.motion {
        SpatialMotion::NotInter => {}
        SpatialMotion::Geometric => panel = panel.child(note(t!("video_cu_geometric"))),
        SpatialMotion::Subblock => panel = panel.child(note(t!("video_cu_subblock"))),
        SpatialMotion::Translational(vectors) => {
            panel = panel.child(note(t!("video_cu_motion")));
            for (list, mv) in vectors.into_iter().enumerate() {
                if let Some(mv) = mv {
                    panel = panel.child(value(format!("L{list}[{}]", mv.slot), translation(mv)));
                }
            }
        }
    }
    panel
}

pub(super) fn readout(
    mut row: gpui::Stateful<gpui::Div>,
    video: &VideoViewport,
    units: &dyn CodingUnits,
    depth: u8,
) -> Option<AnyElement> {
    match video.blocks {
        BlockOverlay::Off | BlockOverlay::References => return None,
        BlockOverlay::Motion => {
            row = row
                .child(swatch("L0", motion_color(0)))
                .child(swatch("L1", motion_color(1)))
                .child(t!("video_cu_motion"));
        }
        BlockOverlay::Qp => {
            let (low, _) = qp_range(depth);
            for qp in [low as i8, 12, 24, 36, 51, 63] {
                row = row.child(swatch(qp.to_string(), qp_color(qp, depth)));
            }
        }
        BlockOverlay::Prediction => {
            for mode in [
                CodingMode::Intra,
                CodingMode::Inter,
                CodingMode::Ibc,
                CodingMode::Palette,
            ] {
                row = row.child(swatch(mode.label(), mode_color(mode)));
            }
        }
        BlockOverlay::Grid => {}
    }
    if let Some(cu) = video.probe().and_then(|(x, y)| units.at(x, y)) {
        row = row.child(format!(
            "CTU #{} · {} · {} · QP {}",
            cu.ctu_address,
            rectangle(cu.rect),
            cu.mode.label(),
            cu.qp_y
        ));
    } else {
        row = row.child(t!("video_blocks_help"));
    }
    Some(row.into_any_element())
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_core::FrameId;

    #[test]
    fn vvc_spatial_vectors_and_high_qp_survive_projection() {
        let mv = SpatialTranslation {
            slot: 0,
            source: ReferenceSource::Coded(FrameId(5)),
            poc: 3,
            dx_16: -18,
            dy_16: 42,
        };
        assert_eq!(delta(mv, 2.), point(px(-2.25), px(5.25)));
        assert_eq!(translation(mv), "#5 · POC 3 · (-18,+42)/16");
        assert_ne!(super::qp_color(51, 10), super::qp_color(63, 10));
        assert_ne!(super::qp_color(-12, 10), super::qp_color(0, 10));
    }
}
