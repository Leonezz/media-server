//! A probe always refers to the visible luma origin, including for cropped pictures.
use super::*;
use crate::{
    components::heading,
    widgets::inspector::{group, note, value},
};
use analyzer_app::{AnalysisView, ReferenceSlot, tr};
use analyzer_core::FrameId;
use analyzer_decode::{BlockDetails, VideoBlock};
use gpui::Div;

pub(crate) fn measurements(services: &AppServices, id: FrameId, cx: &App) -> Div {
    let store = services.engine.read(cx);
    let state = store.active_decode_state();
    let Some(frame) = state.and_then(DecodeState::frame) else {
        let reason = match state {
            Some(DecodeState::Undecodable { missing_prereq, .. }) => missing_prereq.to_string(),
            _ => tr!(pixel_decoding).to_owned(),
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
                    tr!(pixel_pinned)
                } else {
                    tr!(pixel_probe)
                }))
                .when(interactive, |row| {
                    let svc = services.clone();
                    row.child(
                        Button::new("edit-coordinates")
                            .xsmall()
                            .outline()
                            .label(tr!(trace_coordinates))
                            .tooltip(tr!(pixel_pin))
                            .on_click(move |_, w, cx| super::coordinates::open(svc.clone(), w, cx)),
                    )
                }),
        )
        .child(value(
            tr!(stage_resolution),
            format!("{} × {}", frame.width, frame.height),
        ));
    if frame.source_bit_depth != 8 {
        probe = probe.child(note(tr!(pixel_depth, frame.source_bit_depth)));
    }
    if matches!(state, Some(DecodeState::CorruptedBestEffort { .. })) {
        probe = probe.child(note(tr!(pixel_damaged)));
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
            .child(note(tr!(pixel_rgb)));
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
            tr!(pixel_help)
        } else {
            tr!(pixel_current)
        })));
    }
    if frame.blocks.is_none() {
        content = content.child(
            group()
                .child(heading(tr!(pixel_blocks_unavailable)))
                .child(note(
                    frame
                        .block_error
                        .as_ref()
                        .map(ToString::to_string)
                        .unwrap_or_else(|| tr!(pixel_no_blocks).to_owned()),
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
        BlockDetails::Avc { .. } => tr!(pixel_macroblock, b.address),
        BlockDetails::Hevc { .. } => format!("CTU #{}", b.address),
    };
    let mut section = group()
        .child(heading(title))
        .child(value(tr!(pixel_prediction), format!("{:?}", b.mode)))
        .child(value(
            tr!(pixel_unit),
            format!("{} × {}", b.unit_size, b.unit_size),
        ))
        .child(value(
            tr!(pixel_qp),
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
                    .label(tr!(pixel_compare, target.0))
                    .disabled(!can_act)
                    .tooltip(if can_act {
                        tr!(pixel_motion)
                    } else {
                        tr!(pixel_select)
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
                        tr!(pixel_cell, list),
                        format!("{} / {}", usage.used_cells, usage.total_cells),
                    ))
                    .child(value(
                        tr!(pixel_luma, list),
                        format!("{} / {}", usage.used, usage.total),
                    ));
            }
        } else {
            section = section.child(note(tr!(pixel_no_source)));
        }
    }
    if can_act && let Some(point) = services.viewport.read(cx).video.locked {
        let engine = services.engine.clone();
        section = section.child(
            crate::components::action("probe-trace-inspector")
                .w_full()
                .outline()
                .label(tr!(pixel_trace))
                .tooltip(tr!(pixel_trace_hint))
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
                .label(tr!(video_slice, b.slice_index + 1))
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
