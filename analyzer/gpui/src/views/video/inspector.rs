//! A probe always refers to the visible luma origin, including for cropped pictures.
use super::*;
use crate::{
    components::heading,
    widgets::inspector::{group, note, value},
};
use analyzer_app::{AnalysisView, ReferenceSlot};
use analyzer_core::FrameId;
use analyzer_decode::{BlockDetails, VideoBlock};
use gpui::Div;

pub(crate) fn measurements(services: &AppServices, id: FrameId, cx: &App) -> Div {
    let store = services.engine.read(cx);
    let state = store.active_decode_state();
    let Some(frame) = state.and_then(DecodeState::frame) else {
        let reason = match state {
            Some(DecodeState::Undecodable { missing_prereq, .. }) => missing_prereq.to_string(),
            _ => "正在解码画面…".to_owned(),
        };
        return group().child(note(reason));
    };
    let video = &services.viewport.read(cx).video;
    let locked = video.locked.is_some();
    let interactive = store.engine.secondary_tab().is_none() && store.active_prediction().is_none();
    let mut probe = group()
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(heading(if locked {
                    "已锁定像素"
                } else {
                    "像素探针"
                }))
                .when(interactive, |row| {
                    let svc = services.clone();
                    row.child(
                        Button::new("edit-coordinates")
                            .xsmall()
                            .outline()
                            .label("输入坐标")
                            .tooltip("按可见画面坐标锁定像素")
                            .on_click(move |_, w, cx| super::coordinates::open(svc.clone(), w, cx)),
                    )
                }),
        )
        .child(value(
            "分辨率",
            format!("{} × {}", frame.width, frame.height),
        ));
    if frame.source_bit_depth != 8 {
        probe = probe.child(note(format!(
            "原始位深 {} bit · 预览取样 8 bit",
            frame.source_bit_depth
        )));
    }
    if matches!(state, Some(DecodeState::CorruptedBestEffort { .. })) {
        probe = probe.child(note("容错预览 · 取样值可能受到码流损坏影响。"));
    }
    let mut content = div().w_full().flex_none().flex().flex_col();
    let sampled = video.probe().and_then(|(x, y)| frame.probe_pixel(x, y));
    if let Some(pixel) = sampled {
        let swatch = u32::from_be_bytes([0, pixel.r, pixel.g, pixel.b]);
        probe = probe
            .child(value("X, Y", format!("{}, {}", pixel.x, pixel.y)))
            .child(value(
                "Y, Cb, Cr",
                format!("{}   {}   {}", pixel.luma_y, pixel.chroma_u, pixel.chroma_v),
            ))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .size(px(13.))
                            .rounded_sm()
                            .border_1()
                            .border_color(colors::border_bright())
                            .bg(rgb(swatch)),
                    )
                    .child(
                        value(
                            "RGB ≈",
                            format!("{}  {}  {}   #{swatch:06X}", pixel.r, pixel.g, pixel.b),
                        )
                        .flex_1(),
                    ),
            )
            .child(note("RGB 预览 · BT.709 有限范围"));
        content = content.child(probe);
        if let Some(block) = frame.blocks.as_ref().and_then(|m| m.at(pixel.x, pixel.y)) {
            content = content.child(block_details(
                services,
                id,
                block,
                interactive && locked && matches!(state, Some(DecodeState::Ready(_))),
                cx,
            ));
        }
    } else {
        content = content.child(probe.child(note(if interactive {
            "悬停取样，点击画面锁定像素。锁定后可查看预测和重建过程。"
        } else {
            "探针对应当前画面。"
        })));
    }
    if frame.blocks.is_none() {
        content = content.child(
            group().child(heading("块数据不可用")).child(note(
                frame
                    .block_error
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_else(|| "没有可核实的解码块数据。".to_owned()),
            )),
        );
    }
    content
}

fn block_details(
    services: &AppServices,
    id: FrameId,
    b: VideoBlock,
    can_act: bool,
    cx: &App,
) -> Div {
    let store = services.engine.read(cx);
    let session = &store.active_tab().session;
    let slice = session
        .picture_references(id)
        .and_then(|p| p.slices.get(b.slice_index));
    let title = match b.details {
        BlockDetails::Avc { .. } => format!("宏块 #{}", b.address),
        BlockDetails::Hevc { .. } => format!("CTU #{}", b.address),
    };
    let mut section = group()
        .child(heading(title))
        .child(value("预测模式", format!("{:?}", b.mode)))
        .child(value(
            "编码单元",
            format!("{} × {}", b.unit_size, b.unit_size),
        ))
        .child(value(
            "QP / 切片 QP",
            format!("{} / {}", b.qp_y, b.slice_qp_y),
        ));
    for (list, mv) in b.motion.into_iter().enumerate() {
        let Some(mv) = mv else { continue };
        let slot = ReferenceSlot {
            list,
            slice: b.slice_index,
            index: usize::from(mv.ref_idx),
        };
        let target = slice.and_then(|s| s.lists[list].get(slot.index).copied().flatten());
        section = section.child(value(
            format!("L{list}[{}]", slot.index),
            format!(
                "({:+}, {:+}) px",
                f32::from(mv.dx) / 4.,
                f32::from(mv.dy) / 4.
            ),
        ));
        if let Some(target) = target {
            let engine = services.engine.clone();
            section = section.child(
                Button::new(("inspect-slot", list))
                    .small()
                    .ghost()
                    .label(format!("对照参考帧 #{}", target.0))
                    .disabled(!can_act)
                    .tooltip(if can_act {
                        "沿运动矢量对照采样位置"
                    } else {
                        "请先锁定像素"
                    })
                    .on_click(move |_, _, cx| {
                        engine.update(cx, |store, cx| store.compare_reference(slot, cx))
                    }),
            );
            if let Some(usage) = store
                .active_reference_usage()
                .and_then(|u| u.slot(slot.slice, slot.list, slot.index))
            {
                section = section
                    .child(value(
                        format!("L{list} · 切片 4×4 单元"),
                        format!("{} / {}", usage.used_cells, usage.total_cells),
                    ))
                    .child(value(
                        format!("L{list} · 亮度样本"),
                        format!("{} / {}", usage.used, usage.total),
                    ));
            }
        } else {
            section = section.child(note("参考来源不可用"));
        }
    }
    if can_act && let Some(point) = services.viewport.read(cx).video.locked {
        let engine = services.engine.clone();
        section = section.child(
            crate::components::action("probe-trace-inspector")
                .w_full()
                .outline()
                .label("追踪像素重建")
                .tooltip("按需解码这个位置的预测、残差、环路滤波与样本依赖")
                .disabled(store.prediction_busy())
                .on_click(move |_, _, cx| {
                    engine.update(cx, |store, cx| store.start_prediction(point, cx))
                }),
        );
    }
    let mut links = div().flex().flex_wrap().items_center().gap_1();
    if let Some(s) = slice {
        let svc = services.clone();
        let unit = s.sub_unit_id;
        links = links.child(
            Button::new("inspect-block-slice")
                .xsmall()
                .outline()
                .label(format!("切片 {}", b.slice_index + 1))
                .on_click(move |_, w, cx| {
                    svc.dispatch(
                        AppCommand::OpenInView {
                            view: AnalysisView::Bitstream,
                            anchor: EntityAnchor::SubUnit(unit),
                        },
                        Some(w),
                        cx,
                    )
                }),
        );
    }
    section.child(links)
}
