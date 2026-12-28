//! VVC observations are rectangular luma leaves, not a fixed motion grid.
//! Only a uniform spatial MvLX has a single arrow per reference list.
use super::*;
use crate::widgets::inspector::value;
use analyzer_core::ReferenceSource;
use analyzer_playback::{
    CodingUnits,
    model::{CodingMode, CodingUnit, SpatialMotion, SpatialSubblock, SpatialTranslation},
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

pub(super) fn paint(
    window: &mut Window,
    bounds: Bounds<Pixels>,
    video: &VideoViewport,
    image: &VideoGeometry,
    units: &dyn CodingUnits,
    depth: u8,
) {
    paint_leaves(
        window,
        bounds,
        video,
        image,
        |x, y| {
            let cu = units.at(x, y)?;
            Some((cu.rect, cu.ctu, cu))
        },
        |cu| {
            if video.blocks == BlockOverlay::Qp {
                qp_color(cu.qp_y, depth)
            } else {
                mode_color(cu.mode)
            }
        },
        |cu| match cu.motion {
            SpatialMotion::Translational(vectors) => {
                vectors.map(|v| v.map(|mv| delta(mv, image.scale)))
            }
            _ => [None; 2],
        },
    );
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

pub(in crate::views::video) fn inspect(cu: CodingUnit, cell: Option<SpatialSubblock>) -> gpui::Div {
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
        ))
        .child(value(
            "ACT / mts_idx",
            format!("{} / {}", u8::from(cu.cu_act_enabled_flag), cu.mts_idx),
        ));
    if let Some(mode) = cu.intra_mode {
        panel = panel.child(value("IntraPredModeY", mode.to_string()));
    }
    let vectors = match cu.motion {
        SpatialMotion::NotInter => return panel,
        SpatialMotion::Geometric => return panel.child(note(t!("video_cu_geometric"))),
        SpatialMotion::Subblock => {
            let Some(cell) = cell else {
                return panel.child(note(t!("video_cu_subblock")));
            };
            panel = panel.child(value(t!("video_cu_subblock_cell"), rectangle(cell.rect)));
            cell.vectors
        }
        SpatialMotion::Translational(vectors) => vectors,
    };
    panel = panel.child(note(t!("video_cu_motion")));
    for (list, mv) in vectors.into_iter().enumerate() {
        if let Some(mv) = mv {
            panel = panel.child(value(format!("L{list}[{}]", mv.slot), translation(mv)));
        } else if cell.is_some() {
            panel = panel.child(value(format!("L{list}"), t!("mv_unused")));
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
