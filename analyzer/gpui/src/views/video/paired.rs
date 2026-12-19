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
    let (x, y) = pixel.ok_or("在左图选择像素")?;
    let map = current.blocks.as_ref().ok_or("缺少运动测量")?;
    let cell = map.prediction_at(x, y).ok_or("缺少运动测量")?;
    if slot.slice != cell.slice_index {
        return Err("不属于同一切片");
    }
    if cell.motion.iter().all(Option::is_none)
        && !matches!(cell.mode, Prediction::Intra | Prediction::Pcm)
    {
        return Err("缺少运动测量");
    }
    let mv = slot.motion(cell).ok_or("该像素未用此槽")?;
    let target = reference.blocks.as_ref().ok_or("参考帧几何信息不可用")?;
    project_reference_point(
        (x, y),
        mv,
        map.picture_geometry(),
        target.picture_geometry(),
    )
    .map(|p| (p, mv))
    .ok_or("画面几何信息无效")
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
        Some((x, y)) => format!("当前 #{} · ({x}, {y})", frame_id.0),
        None => format!("当前 #{} · 单击锁定像素", frame_id.0),
    };
    let message;
    let available = match state {
        Some(DecodeState::Ready(frame)) => Ok(frame),
        Some(
            DecodeState::CorruptedBestEffort { reason, .. }
            | DecodeState::Undecodable {
                missing_prereq: reason,
                ..
            },
        ) => {
            message = reason.to_string();
            Err(message.as_str())
        }
        None => Err("正在解码…"),
    };
    let svc = services.clone();
    let (title, projected, detail, follow) = match pair.comparison {
        VideoComparison::Pinned(pinned) => {
            let point = available.and_then(|frame| {
                let (x, y) = locked.ok_or("在左图选择像素")?;
                let target = frame.probe_pixel(x, y).ok_or("超出固定画面")?;
                let sample = current.probe_pixel(x, y).ok_or("超出当前画面")?;
                Ok((
                    ReferencePoint {
                        x_quarters: i64::from(x) * 4,
                        y_quarters: i64::from(y) * 4,
                        region: ReferenceRegion::Visible,
                    },
                    format!(
                        "Y {} · ΔY {:+} (当前 − 固定)",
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
                .label("交换画面")
                .tooltip("打开固定画面并固定原画面。后退可恢复这组对照。")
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
            (format!("固定 #{}", pinned.0), marker, detail, button)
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
                        ReferenceRegion::Cropped => format!("{p} · 裁剪区外"),
                        ReferenceRegion::Extended => format!("{p} · 边界扩展"),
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
                "追到来源像素"
            } else {
                "查看候选画面"
            };
            let hint = if sample.is_some() {
                "定位到参考帧中最近的可见样本，后退可恢复像素和参考槽。"
            } else {
                "仅打开候选帧，没有已核实的可见来源样本。"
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
                format!("参考 #{} · L{}[{}]", pair.target.0, slot.list, slot.index),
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
                                "单击左侧画面可移动取样点"
                            } else {
                                "点击左图锁定取样点"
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
