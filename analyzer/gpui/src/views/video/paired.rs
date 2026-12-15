//! Side by side with either a fixed picture or a prediction source. Only the
//! latter may use a motion vector to move the second probe.

use analyzer_app::{
    ReferenceGraph, ReferencePoint, ReferenceRegion, ReferenceSlot, StageDataKind, VideoComparison,
    project_reference_point,
};
use analyzer_core::model::{MotionVector, Prediction, PredictionCell};
use analyzer_decode::{DecodeState, DecodedVideoFrame};
use gpui::{
    AnyElement, App, BorderStyle, Bounds, Corners, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement as _, Styled, canvas, div, outline, px, rgb, size,
};
use gpui_kit::component::{Sizable as _, button::Button, tooltip::Tooltip};

use crate::{design::colors, stores::AppServices};

pub(super) fn locked_cell(services: &AppServices, cx: &App) -> Option<PredictionCell> {
    let (x, y) = services.viewport.read(cx).video.locked?;
    let DecodeState::Ready(frame) = services.engine.read(cx).active_decode_state()? else {
        return None;
    };
    frame.blocks.as_ref()?.prediction_at(x, y)
}

pub(super) fn initial_slot(
    services: &AppServices,
    graph: &ReferenceGraph<'_>,
    cx: &App,
) -> Option<ReferenceSlot> {
    if !matches!(
        services.engine.read(cx).active_decode_state(),
        Some(DecodeState::Ready(_))
    ) {
        return None;
    }
    ReferenceSlot::for_comparison(graph.picture, graph.slice_index, locked_cell(services, cx))
}

/// A click in a different slice changes the meaning of every slot. Within
/// the same slice keep the user's choice, even for an unused candidate.
pub(super) fn follow_lock(services: &AppServices, cx: &mut App) {
    let store = services.engine.read(cx);
    let tab = store.active_tab();
    let (StageDataKind::Video { frame_id, .. }, Some(pair), Some(cell)) = (
        &tab.stage_data,
        store.active_pair(),
        locked_cell(services, cx),
    ) else {
        return;
    };
    if pair
        .comparison
        .reference()
        .is_none_or(|slot| slot.slice == cell.slice_index)
    {
        return;
    }
    let Some(picture) = tab.session.picture_references(*frame_id) else {
        return;
    };
    if let Some(selected) = ReferenceSlot::for_comparison(picture, None, Some(cell)) {
        services
            .engine
            .update(cx, |store, cx| store.compare_reference(selected, cx));
    }
}

fn projection(
    pixel: Option<(u32, u32)>,
    slot: ReferenceSlot,
    current: &DecodedVideoFrame,
    reference: &DecodedVideoFrame,
) -> Result<(ReferencePoint, MotionVector), &'static str> {
    let (x, y) = pixel.ok_or("Select a pixel on the left")?;
    let map = current.blocks.as_ref().ok_or("Motion unavailable")?;
    let cell = map.prediction_at(x, y).ok_or("Motion unavailable")?;
    if slot.slice != cell.slice_index {
        return Err("Different slice");
    }
    if cell.motion.iter().all(Option::is_none)
        && !matches!(cell.mode, Prediction::Intra | Prediction::Pcm)
    {
        return Err("Motion unavailable");
    }
    let mv = slot.motion(cell).ok_or("Unused at this pixel")?;
    let target = reference
        .blocks
        .as_ref()
        .ok_or("Reference geometry unavailable")?;
    project_reference_point(
        (x, y),
        mv,
        map.picture_geometry(),
        target.picture_geometry(),
    )
    .map(|p| (p, mv))
    .ok_or("Invalid picture geometry")
}

pub(super) fn render(
    services: &AppServices,
    current: &DecodedVideoFrame,
    cx: &App,
) -> Option<AnyElement> {
    let store = services.engine.read(cx);
    let pair = store.active_pair()?;
    let state = pair.state;
    let StageDataKind::Video { frame_id, .. } = store.active_tab().stage_data else {
        return None;
    };
    let viewport = services.viewport.clone();
    let locked = viewport.read(cx).video.locked;
    let mut source = match locked {
        Some((x, y)) => format!("Current #{} · ({x}, {y})", frame_id.0),
        None => format!("Current #{} · Click to lock a pixel", frame_id.0),
    };
    let available = match state {
        Some(DecodeState::Ready(frame)) => Ok(frame),
        Some(DecodeState::CorruptedBestEffort { reason, .. }) => Err(reason.as_str()),
        Some(DecodeState::Undecodable { missing_prereq, .. }) => Err(missing_prereq.as_str()),
        None => Err("Decoding…"),
    };
    let svc = services.clone();
    let (title, projected, detail, follow) = match pair.comparison {
        VideoComparison::Pinned(pinned) => {
            let point = available.and_then(|frame| {
                let (x, y) = locked.ok_or("Select a pixel on the left")?;
                let target = frame
                    .probe_pixel(x, y)
                    .ok_or("Outside the pinned picture")?;
                let sample = current
                    .probe_pixel(x, y)
                    .ok_or("Outside the current picture")?;
                Ok((
                    ReferencePoint {
                        x_quarters: i64::from(x) * 4,
                        y_quarters: i64::from(y) * 4,
                        region: ReferenceRegion::Visible,
                    },
                    format!(
                        "Y {} · ΔY {:+} (current − pin)",
                        target.luma_y,
                        i16::from(sample.luma_y) - i16::from(target.luma_y)
                    ),
                ))
            });
            let (marker, detail) = match point {
                Ok((point, desc)) => (Some(point), desc),
                Err(reason) => (None, reason.to_owned()),
            };
            let button = Button::new("swap-fixed")
                .xsmall()
                .outline()
                .label("Swap pictures")
                .tooltip(
                    "Open this pinned picture and pin the current one. Back restores this pair.",
                )
                .on_click(move |_, w, cx| {
                    svc.dispatch(
                        analyzer_app::AppCommand::SwapPinnedFrame {
                            from: frame_id,
                            pinned,
                        },
                        Some(w),
                        cx,
                    )
                });
            (format!("Pinned #{}", pinned.0), marker, detail, button)
        }
        VideoComparison::Reference(slot) => {
            let result = available.and_then(|frame| projection(locked, slot, current, frame));
            let (marker, detail) = match result {
                Ok((p, mv)) => {
                    source.push_str(&format!(
                        " · MV ({:+}, {:+}) px",
                        f32::from(mv.dx) / 4.,
                        f32::from(mv.dy) / 4.
                    ));
                    let text = match p.region {
                        ReferenceRegion::Visible => format!("→ {p}"),
                        ReferenceRegion::Cropped => format!("{p} · Outside crop"),
                        ReferenceRegion::Extended => format!("{p} · Boundary extension"),
                    };
                    (Some(p), text)
                }
                Err(reason) => (None, reason.to_owned()),
            };
            let sample = marker.and_then(|point| {
                let frame = state?.frame()?;
                point.nearest_sample(frame.width, frame.height)
            });
            let action = if sample.is_some() {
                "Follow sample"
            } else {
                "Open picture"
            };
            let hint = if sample.is_some() {
                "Inspect the nearest visible sample in the reference. Back restores the probe and slot."
            } else {
                "Open this candidate. There is no verified visible sample to follow."
            };
            let follow = Button::new("follow-reference")
                .xsmall()
                .outline()
                .label(action)
                .tooltip(hint)
                .on_click(move |_, w, cx| {
                    let command = analyzer_app::AppCommand::FollowReference {
                        from: frame_id,
                        slot,
                        sample,
                    };
                    svc.dispatch(command, Some(w), cx)
                });
            (
                format!(
                    "Reference #{} · L{}[{}]",
                    pair.target.0, slot.list, slot.index
                ),
                marker,
                detail,
                follow,
            )
        }
    };
    let label = format!("{title} · {detail}");
    let pane = |id: &'static str, label: String, color| {
        div()
            .flex_1()
            .min_w_0()
            .min_h_0()
            .h_full()
            .flex()
            .flex_col()
            .gap_1()
            .child(
                div()
                    .id(id)
                    .flex_none()
                    .truncate()
                    .text_xs()
                    .text_color(color)
                    .child(label.clone())
                    .tooltip(move |w, cx| Tooltip::new(label.clone()).build(w, cx)),
            )
    };
    let mut right = div()
        .relative()
        .w_full()
        .flex_1()
        .min_h_0()
        .rounded_md()
        .bg(colors::bg_panel())
        .border_1()
        .border_color(colors::border())
        .overflow_hidden();
    if let (Some(frame), Some(img)) = (state.and_then(DecodeState::frame), pair.image.cloned()) {
        let dims = (frame.width, frame.height);
        let marker = projected;
        right = right.child(
            canvas(
                move |bounds, window, cx| {
                    viewport.read(cx).video.reference_geometry(
                        bounds,
                        dims,
                        window.scale_factor(),
                        marker,
                    )
                },
                move |bounds, image, window, _| {
                    let Some(image) = image else { return };
                    let _ = window.paint_image(
                        image.bounds,
                        image.bounds,
                        Corners::all(px(0.)),
                        img,
                        0,
                        false,
                    );
                    if let Some(center) = marker.and_then(|p| image.reference_center(p))
                        && bounds.contains(&center)
                    {
                        for (diameter, color) in
                            [(16., rgb(0x171717).into()), (14., colors::config())]
                        {
                            let ring =
                                Bounds::centered_at(center, size(px(diameter), px(diameter)));
                            window.paint_quad(
                                outline(ring, color, BorderStyle::Solid)
                                    .corner_radii(px(diameter / 2.)),
                            );
                        }
                    }
                },
            )
            .absolute()
            .size_full(),
        );
    } else {
        right = right
            .flex()
            .items_center()
            .justify_center()
            .p_3()
            .text_xs()
            .text_color(colors::text_secondary())
            .child(detail);
    }
    let warning = matches!(
        state,
        Some(DecodeState::CorruptedBestEffort { .. } | DecodeState::Undecodable { .. })
    );
    let color = if warning {
        colors::warning()
    } else {
        colors::config()
    };
    Some(
        div()
            .flex()
            .flex_1()
            .w_full()
            .min_h_0()
            .gap_2()
            .child(
                pane("pair-source", source, colors::warning())
                    .child(super::render_image_frame(services, cx))
                    .child(
                        div()
                            .h(px(22.))
                            .flex_none()
                            .truncate()
                            .text_xs()
                            .text_color(colors::text_muted())
                            .child(if locked.is_some() {
                                "Click to move the locked sample"
                            } else {
                                "Click the picture to lock a sample"
                            }),
                    ),
            )
            .child(
                pane("pair-target", label, color)
                    .child(right)
                    .child(div().h(px(22.)).flex_none().child(follow)),
            )
            .into_any_element(),
    )
}
