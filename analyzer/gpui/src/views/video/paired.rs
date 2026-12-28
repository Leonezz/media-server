//! Side by side with either a fixed picture or a prediction source. Only the
//! latter may use a motion vector to move the second probe.

use std::borrow::Cow;

use analyzer_app::{
    ReferenceGraph, ReferencePoint, ReferenceProbe, ReferenceRegion, ReferenceSlot,
    VideoComparison, project_reference_point,
};
use analyzer_core::model::MotionVector;
use analyzer_decode::{DecodeState, DecodedVideoFrame};
use gpui::{
    AnyElement, App, BorderStyle, Bounds, Corners, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement as _, Styled, canvas, div, outline, px, rgb, size,
};
use gpui_kit::component::{Sizable as _, button::Button, tooltip::Tooltip};
use rust_i18n::t;

use crate::{design::colors, stores::AppServices};

fn locked_map<'a>(
    services: &'a AppServices,
    cx: &'a App,
) -> Option<(&'a analyzer_playback::BlockMap, u32, u32)> {
    let (x, y) = services.viewport.read(cx).video.locked?;
    let store = services.engine.read(cx);
    let DecodeState::Ready(frame) = store.active_decode_state()? else {
        return None;
    };
    let map = frame
        .blocks
        .as_ref()?
        .for_component(store.prediction_component((x, y)));
    Some((map, x, y))
}

pub(super) fn locked_reference(services: &AppServices, cx: &App) -> Option<ReferenceProbe> {
    let (map, x, y) = locked_map(services, cx)?;
    ReferenceProbe::at(map, x, y)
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
    let probe = locked_reference(services, cx);
    probe.and_then(|p| p.preferred(graph.picture)).or_else(|| {
        let slice = probe.map(|p| p.slice_index()).or(graph.slice_index);
        ReferenceSlot::for_comparison(graph.picture, slice, None)
    })
}

/// A click in a different slice changes the meaning of every slot. Within
/// the same slice keep the user's choice, even for an unused candidate.
pub(super) fn follow_lock(services: &AppServices, cx: &mut App) {
    let store = services.engine.read(cx);
    let tab = store.active_tab();
    let (Some(frame_id), Some(pair), Some(cell)) = (
        tab.video_producer(),
        store.active_pair(),
        // Only the original prediction grid can retarget a projected pair.
        // A VVC MvLX remains a spatial observation, even on a new slice.
        locked_map(services, cx).and_then(|(map, x, y)| map.prediction_at(x, y)),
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
    let Some(picture) = tab.session.picture_references(frame_id) else {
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
) -> Result<(ReferencePoint, MotionVector), Cow<'static, str>> {
    let (x, y) = pixel.ok_or(t!("pair_select"))?;
    let map = current.blocks.as_ref().ok_or(t!("pair_no_motion"))?;
    let cell = map.prediction_at(x, y).ok_or(t!("pair_no_motion"))?;
    // The explicit slot can be pinned while the inspector is displaying
    // a different component. Only the owning slice can supply its vector.
    let cell = if let Some(planes) = map.independent_planes() {
        planes
            .iter()
            .filter_map(|m| m.prediction_at(x, y))
            .find(|c| c.slice_index == slot.slice)
    } else {
        (slot.slice == cell.slice_index).then_some(cell)
    }
    .ok_or(t!("pair_slice"))?;
    if cell.motion.iter().all(Option::is_none) && !cell.mode.is_intra() {
        return Err(t!("pair_no_motion"));
    }
    let mv = slot.motion(cell).ok_or(t!("pair_unused"))?;
    let target = reference.blocks.as_ref().ok_or(t!("pair_no_geometry"))?;
    project_reference_point(
        (x, y),
        mv,
        map.picture_geometry(),
        target.picture_geometry(),
    )
    .map(|p| (p, mv))
    .ok_or(t!("pair_invalid"))
}

pub(super) fn render(
    services: &AppServices,
    current: &DecodedVideoFrame,
    cx: &App,
) -> Option<AnyElement> {
    let store = services.engine.read(cx);
    let pair = store.active_pair()?;
    let state = pair.state;
    let viewport = services.viewport.clone();
    let locked = viewport.read(cx).video.locked;
    let from = store.active_tab().current_video_pin()?;
    let mut source = match locked {
        Some((x, y)) => t!("pair_current", x = x, y = y, frame = from.label()).into_owned(),
        None => t!("pair_pin", frame = from.label()).into_owned(),
    };
    let available = match state {
        Some(DecodeState::Ready(frame)) => Ok(frame),
        Some(
            DecodeState::CorruptedBestEffort { reason, .. }
            | DecodeState::Undecodable {
                missing_prereq: reason,
                ..
            },
        ) => Err(Cow::Owned(reason.to_string())),
        None => Err(t!("pair_decoding")),
    };
    let svc = services.clone();
    let (title, projected, detail, follow) = match pair.comparison {
        VideoComparison::Pinned(pinned) => {
            let point = available.and_then(|frame| {
                let (x, y) = locked.ok_or(t!("pair_select"))?;
                if frame.source_bit_depth() != current.source_bit_depth() || frame.matrix() != current.matrix() {
                    return Err(t!("pair_format_mismatch"));
                }
                let target = frame.probe_pixel(x, y).ok_or(t!("pair_outside_pin"))?;
                let sample = current.probe_pixel(x, y).ok_or(t!("pair_outside_current"))?;
                Ok((
                    ReferencePoint {
 rows: Default::default(),
                        x_quarters: i64::from(x) * 4,
                        y_quarters: i64::from(y) * 4,
                        region: ReferenceRegion::Visible,
                    },
                    t!("pair_delta", plane = frame.component_name(analyzer_playback::reconstruction::Component::Y), luma = target.luma_y, delta = i32::from(sample.luma_y) - i32::from(target.luma_y) : {:+}).into_owned(),
                ))
            });
            let (marker, detail) = match point {
                Ok((point, desc)) => (Some(point), desc),
                Err(reason) => (None, reason.into_owned()),
            };
            let button = Button::new("swap-fixed")
                .xsmall()
                .outline()
                .label(t!("pair_swap"))
                .tooltip(t!("pair_swap_hint"))
                .on_click(move |_, w, cx| {
                    svc.dispatch(
                        analyzer_app::AppCommand::SwapPinnedFrame { from, pinned },
                        Some(w),
                        cx,
                    )
                });
            (
                t!("pair_pinned", frame = pinned.label()).into_owned(),
                marker,
                detail,
                button,
            )
        }
        VideoComparison::Reference(slot) => {
            let frame_id = store.active_tab().video_producer()?;
            let result = available.and_then(|frame| projection(locked, slot, current, frame));
            let (marker, detail) = match result {
                Ok((p, mv)) => {
                    source.push_str(&format!(
                        " · MV ({:+}, {:+}) px",
                        mv.display_pixels()[0],
                        mv.display_pixels()[1]
                    ));
                    let text = match p.region {
                        ReferenceRegion::Visible => format!("→ {p}"),
                        ReferenceRegion::Cropped => t!("pair_crop", point = p).into_owned(),
                        ReferenceRegion::Extended => t!("pair_edge", point = p).into_owned(),
                    };
                    (Some(p), text)
                }
                Err(reason) => (None, reason.into_owned()),
            };
            let sample = marker.and_then(|point| {
                let frame = state?.frame()?;
                point.nearest_sample(frame.width(), frame.height())
            });
            let action = if sample.is_some() {
                t!("pair_source")
            } else {
                t!("pair_candidate")
            };
            let hint = if sample.is_some() {
                t!("pair_source_hint")
            } else {
                t!("pair_candidate_hint")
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
                t!(
                    "pair_reference",
                    frame = pair.target.0,
                    list = slot.list,
                    index = slot.index
                )
                .into_owned(),
                marker,
                detail,
                follow,
            )
        }
    };
    let label = format!("{title} · {detail}");
    let pane = |id: &'static str, label: String, color: gpui::Hsla| {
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
        .bg(colors::screen())
        .border_1()
        .border_color(gpui::white().opacity(0.18))
        .overflow_hidden();
    if let (Some(frame), Some(img)) = (state.and_then(DecodeState::frame), pair.image.cloned()) {
        let dims = (frame.width(), frame.height());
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
            .text_color(gpui::white().opacity(0.80))
            .child(detail);
    }
    let warning = matches!(
        state,
        Some(DecodeState::CorruptedBestEffort { .. } | DecodeState::Undecodable { .. })
    );
    let color = if warning {
        rgb(0xffbc80).into()
    } else {
        rgb(0x97e7dd).into()
    };
    Some(
        div()
            .flex()
            .flex_1()
            .w_full()
            .min_h_0()
            .gap_2()
            .child(
                pane("pair-source", source, rgb(0xfcd895).into())
                    .child(super::render_image_frame(services, cx))
                    .child(
                        div()
                            .h(px(22.))
                            .flex_none()
                            .truncate()
                            .text_xs()
                            .text_color(gpui::white().opacity(0.72))
                            .child(if locked.is_some() {
                                t!("pair_move")
                            } else {
                                t!("pair_pin_help")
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
