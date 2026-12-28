//! AV2 luma leaves and local references captured at decode time. A buffer
//! slot identifies a producer even when there is no single displacement.
use super::*;
use crate::widgets::inspector::value;
use analyzer_app::AnalysisView;
use analyzer_core::SubUnitId;
use analyzer_playback::{
    Av2Blocks,
    model::{Av2Block, Av2BlockReference, Av2Prediction},
};

// AV2 Table 6.3, MaxQ for 8- and 10-bit pictures. Keep the scale fixed
// across frames of the same depth, including segment-adjusted indices.
fn qindex_stops(depth: u8) -> &'static [u16] {
    if depth > 8 {
        &[0, 64, 128, 192, 255, 303]
    } else {
        &[0, 64, 128, 192, 255]
    }
}

fn qindex_color(q: u16, depth: u8) -> Hsla {
    let max = *qindex_stops(depth).last().unwrap();
    let t = f32::from(q.min(max)) / f32::from(max);
    hsla((1. - t) * 0.63, 0.87, 0.54, 1.)
}

fn mode_color(mode: Av2Prediction) -> Hsla {
    match mode {
        Av2Prediction::Intra => colors::audio(),
        Av2Prediction::Palette => colors::config(),
        Av2Prediction::IntraBlockCopy => colors::escape(),
        Av2Prediction::Inter => colors::field(),
        Av2Prediction::InterIntra => colors::bidirectional(),
        Av2Prediction::Warp => colors::keyframe(),
        Av2Prediction::Refined => colors::good(),
        Av2Prediction::Masked => colors::danger(),
        Av2Prediction::Tip => colors::text_primary(),
        Av2Prediction::BruCopy => colors::text_muted(),
    }
}

fn deltas(refs: [Option<Av2BlockReference>; 2], scale: f32) -> [Option<Point<Pixels>>; 2] {
    let k = scale / 8.;
    refs.map(|reference| {
        let reference = reference?;
        if reference.scaled {
            return None;
        }
        let mv = reference.translation?;
        Some(point(px(mv.dx_8 as f32 * k), px(mv.dy_8 as f32 * k)))
    })
}

pub(super) fn paint(
    window: &mut Window,
    bounds: Bounds<Pixels>,
    video: &VideoViewport,
    image: &VideoGeometry,
    blocks: &dyn Av2Blocks,
    depth: u8,
) {
    paint_leaves(
        window,
        bounds,
        video,
        image,
        |x, y| {
            let b = blocks.at(x, y)?;
            Some((b.rect, b.superblock, b))
        },
        |b| {
            if video.blocks == BlockOverlay::Qp {
                qindex_color(b.q_index, depth)
            } else {
                mode_color(b.prediction)
            }
        },
        |b| deltas(b.references, image.scale),
    );
}

fn source(services: &AppServices, store: &EngineStore, index: usize, id: SubUnitId) -> AnyElement {
    let Some(unit) = store.active_tab().session.sub_unit(id) else {
        return note(format!("OBU #{}", id.0)).into_any_element();
    };
    let svc = services.clone();
    Button::new(("av2-source", index))
        .xsmall()
        .outline()
        .label(format!(
            "OBU #{} · #{} · {}",
            id.0, unit.frame_id.0, unit.label
        ))
        .on_click(move |_, w, cx| {
            svc.dispatch(
                AppCommand::OpenInView {
                    view: AnalysisView::Bitstream,
                    anchor: EntityAnchor::SubUnit(id),
                },
                Some(w),
                cx,
            )
        })
        .into_any_element()
}

fn reference_text(reference: Av2BlockReference) -> String {
    let motion = match reference.translation {
        Some(mv) => {
            let raw = format!("({:+},{:+})/8", mv.dx_8, mv.dy_8);
            if reference.scaled {
                t!("video_av2_pre_scale", mv = raw).into_owned()
            } else {
                raw
            }
        }
        None if reference.scaled => t!("video_av2_scaled_no_translation").into_owned(),
        None => t!("video_av2_no_translation").into_owned(),
    };
    format!(
        "ref_idx {} · slot {} · {motion}",
        reference.ref_idx, reference.slot
    )
}

pub(in crate::views::video) fn inspect(
    services: &AppServices,
    store: &EngineStore,
    b: Av2Block,
) -> gpui::Div {
    let mut panel = group()
        .child(heading(format!("AV2 · Tile {}", b.tile)))
        .child(source(services, store, 0, b.unit_id))
        .child(value(t!("video_av2_visible"), rectangle(b.rect)))
        .child(value(t!("video_av2_coded"), rectangle(b.coded_rect)))
        .child(value("Superblock", rectangle(b.superblock)))
        .child(value(t!("pixel_prediction"), b.prediction.label()))
        .child(value(
            "QIndex / Segment",
            format!("{} / {}", b.q_index, b.segment_id),
        ))
        .child(value(
            "skip_mode / skip_txfm",
            format!("{} / {}", u8::from(b.skip_mode), u8::from(b.skip_txfm)),
        ));
    if let Some(mode) = b.intra_mode {
        panel = panel.child(value(t!("video_av2_intra"), mode.to_string()));
    }
    if let Some(mode) = b.inter_mode {
        panel = panel.child(value(t!("video_av2_inter_base"), mode.to_string()));
    }
    if matches!(b.prediction, Av2Prediction::Tip) {
        panel = panel.child(note(t!("video_av2_tip_sources")));
    }
    for (index, reference) in b.references.into_iter().enumerate() {
        if let Some(reference) = reference {
            panel = panel
                .child(value(format!("Ref {index}"), reference_text(reference)))
                .child(source(services, store, index + 1, reference.source));
        }
    }
    panel
}

pub(super) fn readout(
    mut row: gpui::Stateful<gpui::Div>,
    video: &VideoViewport,
    blocks: &dyn Av2Blocks,
    depth: u8,
) -> Option<AnyElement> {
    match video.blocks {
        BlockOverlay::Off | BlockOverlay::References => return None,
        BlockOverlay::Motion => {
            row = row
                .child(swatch("Ref 0", motion_color(0)))
                .child(swatch("Ref 1", motion_color(1)))
                .child(t!("video_av2_motion"));
        }
        BlockOverlay::Qp => {
            row = row.child("QIndex");
            for &q in qindex_stops(depth) {
                row = row.child(swatch(q.to_string(), qindex_color(q, depth)));
            }
        }
        BlockOverlay::Prediction => {
            use Av2Prediction::*;
            for mode in [
                Intra,
                Palette,
                IntraBlockCopy,
                Inter,
                InterIntra,
                Warp,
                Refined,
                Masked,
                Tip,
                BruCopy,
            ] {
                row = row.child(swatch(mode.label(), mode_color(mode)));
            }
        }
        BlockOverlay::Grid => {}
    }
    if let Some(b) = video.probe().and_then(|(x, y)| blocks.at(x, y)) {
        row = row.child(format!(
            "Tile {} · {} · {} · QIndex {} · Segment {}",
            b.tile,
            rectangle(b.rect),
            b.prediction.label(),
            b.q_index,
            b.segment_id
        ));
    } else {
        row = row.child(t!("video_blocks_help"));
    }
    Some(row.into_any_element())
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_playback::model::Av2Translation;

    #[test]
    fn av2_motion_preserves_ordinal_zero_and_no_translation() {
        let warp = Av2BlockReference {
            ref_idx: 2,
            slot: 5,
            source: SubUnitId(7),
            scaled: false,
            translation: None,
        };
        let moving = Av2BlockReference {
            translation: Some(Av2Translation { dx_8: -9, dy_8: 21 }),
            ..warp
        };
        let zero = Av2BlockReference {
            translation: Some(Av2Translation { dx_8: 0, dy_8: 0 }),
            ..warp
        };
        assert_eq!(
            deltas([Some(warp), Some(moving)], 2.),
            [None, Some(point(px(-2.25), px(5.25)))]
        );
        assert_eq!(
            deltas([Some(zero), None], 2.),
            [Some(point(px(0.), px(0.))), None]
        );
        let scaled = Av2BlockReference {
            scaled: true,
            ..moving
        };
        let scaled_zero = Av2BlockReference {
            scaled: true,
            ..zero
        };
        assert_eq!(deltas([Some(scaled), Some(scaled_zero)], 1.), [None, None]);
        assert!(reference_text(scaled).contains("(-9,+21)/8"));
        assert_ne!(reference_text(scaled), reference_text(moving));
        assert_eq!(reference_text(moving), "ref_idx 2 · slot 5 · (-9,+21)/8");
        assert!(!reference_text(warp).contains("/8"));
    }

    #[test]
    fn av2_picture_exposes_luma_leaves_without_sample_or_coverage_tools() {
        use analyzer_core::FrameId;
        use analyzer_decode::VideoDecoder;
        let ivf = include_bytes!("../../../../../inputs/tests/svt-av2.ivf");
        let session =
            analyzer_inputs::Inputs::from_bytes("svt.ivf", ivf.as_slice().into(), None).unwrap();
        let state = analyzer_decode::playback()
            .video()
            .decode_frame(&session, FrameId(0));
        let map = state.frame().unwrap().blocks.as_ref().unwrap();
        assert_eq!(overlay_probe(map), Some(VideoProbes::Av2Blocks));
        assert!(!map.supports_sample_trace());
        assert!(!crate::stores::engine_store::can_scan_references(
            &session,
            FrameId(0)
        ));
        let leaves = map.av2_blocks().unwrap();
        let block = leaves.at(0, 0).unwrap();
        assert_eq!(
            (block.rect.width, block.rect.height, block.q_index),
            (16, 16, 58)
        );
        assert_eq!(leaves.at(64, 0).unwrap().q_index, 67);
    }

    #[test]
    fn av2_qindex_and_capabilities_do_not_assume_slice_lists() {
        assert_ne!(qindex_color(255, 10), qindex_color(303, 10));
        assert_eq!(qindex_color(255, 8), qindex_color(303, 10));
        for mode in [
            BlockOverlay::Grid,
            BlockOverlay::Motion,
            BlockOverlay::Qp,
            BlockOverlay::Prediction,
        ] {
            assert!(overlay_available(VideoProbes::Av2Blocks, mode));
        }
        assert!(!overlay_available(
            VideoProbes::Av2Blocks,
            BlockOverlay::References
        ));
        assert!(!overlay_available(
            VideoProbes::CodingUnits,
            BlockOverlay::References
        ));
        assert!(overlay_available(
            VideoProbes::MotionGrid,
            BlockOverlay::References
        ));
    }
}
