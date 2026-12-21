//! A probe always refers to the visible luma origin, including for cropped pictures.
use super::*;
use crate::{
    components::{heading, readout},
    widgets::inspector::{group, note, value},
};
use analyzer_app::{AnalysisView, ReferenceSlot};
use analyzer_core::FrameId;
use analyzer_playback::model::VideoBlock;
use gpui::Div;
use rust_i18n::t;

pub(crate) fn measurements(services: &AppServices, cx: &App) -> Div {
    let store = services.engine.read(cx);
    let state = store.active_decode_state();
    let Some(frame) = state.and_then(DecodeState::frame) else {
        let reason = match state {
            Some(DecodeState::Undecodable { missing_prereq, .. }) => missing_prereq.to_string(),
            _ => t!("pixel_decoding").into_owned(),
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
                    t!("pixel_pinned")
                } else {
                    t!("pixel_probe")
                }))
                .when(interactive, |row| {
                    let svc = services.clone();
                    row.child(
                        Button::new("edit-coordinates")
                            .xsmall()
                            .outline()
                            .label(t!("trace_coordinates"))
                            .tooltip(t!("pixel_pin"))
                            .on_click(move |_, w, cx| super::coordinates::open(svc.clone(), w, cx)),
                    )
                }),
        )
        .child(value(
            t!("stage_resolution"),
            format!(
                "{} × {} · {}",
                frame.width,
                frame.height,
                frame.layout.label()
            ),
        ));
    if frame.source_bit_depth != 8 {
        let depth = t!("pixel_depth", depth = frame.source_bit_depth).into_owned();
        probe = probe.child(readout("pixel-depth", depth.clone()).child(note(depth)));
    }
    if matches!(state, Some(DecodeState::CorruptedBestEffort { .. })) {
        probe = probe.child(note(t!("pixel_damaged")));
    }
    let mut content = div().w_full().flex_none().flex().flex_col();
    let sampled = video.probe().and_then(|(x, y)| frame.probe_pixel(x, y));
    if let Some(pixel) = sampled {
        let (planes, values) = super::probe::sample_values(frame, &pixel);
        let swatch = u32::from_be_bytes([0, pixel.r, pixel.g, pixel.b]);
        probe = probe
            .child(value("X, Y", format!("{}, {}", pixel.x, pixel.y)))
            .child(value(planes, values))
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
            .child(note(
                if frame.matrix.full_range() {
                    t!("pixel_rgb_full", matrix = frame.matrix.label())
                } else {
                    t!("pixel_rgb", matrix = frame.matrix.label())
                }
                .into_owned(),
            ));
        content = content.child(probe);
    } else {
        content = content.child(probe.child(note(if interactive {
            t!("pixel_help")
        } else {
            t!("pixel_current")
        })));
    }
    content
}

/// The preview owns both optional views. A provider may supply either
/// the motion grid, the sample pipeline or both on the same picture.
pub struct BlockEvidenceContributor;

impl StageContributor for BlockEvidenceContributor {
    fn id(&self) -> &'static str {
        "video.blocks"
    }

    fn contribute(
        &self,
        ctx: &StageRenderContext<'_>,
        _: &mut Window,
        cx: &mut App,
    ) -> Vec<StageSlotContribution> {
        let StageDataKind::Video { .. } = ctx.stage else {
            return Vec::new();
        };
        let services = ctx.services;
        let store = services.engine.read(cx);
        if store.active_prediction().is_some() {
            return Vec::new();
        }
        let Some(frame) = store.active_decode_state().and_then(DecodeState::frame) else {
            return Vec::new();
        };
        let vp = services.viewport.read(cx);
        let item = if frame
            .blocks
            .as_ref()
            .is_some_and(|m| m.motion_grid().is_some())
        {
            blocks::buttons(
                services,
                &vp.video,
                vp.stage_size.get().width < crate::design::metrics().small * 69.,
            )
            .into_any_element()
        } else if frame.blocks.as_ref().is_some_and(|m| m.regions().is_some()) {
            regions::controls(services, &vp.video).into_any_element()
        } else if let Some(reason) = frame.block_error.as_ref() {
            let reason = reason.to_string();
            readout("video-blocks-unavailable", reason.clone())
                .text_xs()
                .text_color(colors::text_secondary())
                .child(t!("canvas_no_blocks"))
                .tooltip(move |w, cx| Tooltip::new(reason.clone()).build(w, cx))
                .into_any_element()
        } else {
            return Vec::new();
        };
        vec![StageSlotContribution::new(
            StageSlotLocation::HeaderLeft,
            item,
        )]
    }

    fn inspect(&self, ctx: &StageRenderContext<'_>, cx: &App) -> Option<AnyElement> {
        let StageDataKind::Video { frame_id, .. } = ctx.stage else {
            return None;
        };
        let id = *frame_id;
        let services = ctx.services;
        let store = services.engine.read(cx);
        let state = store.active_decode_state();
        let Some(frame) = state.and_then(DecodeState::frame) else {
            return super::regions::hidden(services, id, cx).map(IntoElement::into_any_element);
        };
        let mut content = div().w_full().flex_none().flex().flex_col();
        let Some(map) = frame.blocks.as_ref() else {
            content = content.child(
                group()
                    .child(heading(t!("pixel_blocks_unavailable")))
                    .child(note(
                        frame
                            .block_error
                            .as_ref()
                            .map(|error| {
                                format!(
                                    "{}\n{error}",
                                    t!("ref_block_reason", frame = error.frame_id().0)
                                )
                            })
                            .unwrap_or_else(|| t!("pixel_no_blocks").into_owned()),
                    )),
            );
            return Some(content.into_any_element());
        };
        let video = &services.viewport.read(cx).video;
        let (x, y) = video.probe()?;
        frame.probe_pixel(x, y)?;
        let interactive =
            store.engine.secondary_tab().is_none() && store.active_prediction().is_none();
        let locked = video.locked.is_some();
        if let Some(block) = map.at(x, y) {
            content = content.child(block_details(
                services,
                id,
                block,
                interactive && locked && matches!(state, Some(DecodeState::Ready(_))),
                cx,
            ));
        }
        if let Some(region) = map.region_at(x, y)
            && (map.motion_grid().is_none() || map.regions().is_some())
        {
            let rect = region.rect;
            let mut section = group()
                .child(heading(format!("{} #{}", region.label, region.index)))
                .child(value(
                    t!("pixel_unit"),
                    format!(
                        "{} × {} @ ({}, {})",
                        rect.width, rect.height, rect.x, rect.y
                    ),
                ));
            if let Some(unit) = region
                .unit
                .and_then(|u| store.active_tab().session.sub_unit(u))
            {
                let svc = services.clone();
                let anchor = EntityAnchor::SubUnit(unit.id);
                section = section.child(
                    Button::new("inspect-region-unit")
                        .xsmall()
                        .outline()
                        .label(if unit.frame_id == id {
                            unit.label.clone()
                        } else {
                            format!("#{} · {}", unit.frame_id.0, unit.label)
                        })
                        .on_click(move |_, w, cx| {
                            svc.dispatch(
                                AppCommand::OpenInView {
                                    view: AnalysisView::Bitstream,
                                    anchor,
                                },
                                Some(w),
                                cx,
                            )
                        }),
                );
            }
            content = content.child(section);
        }
        if let Some(regions) = map.regions() {
            content = content.child(super::regions::inspect(services, id, regions, (x, y), cx));
        }
        Some(content.into_any_element())
    }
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
    let title = analyzer_app::block_title(&b);
    let mut section = group()
        .child(heading(title))
        .child(value(t!("pixel_prediction"), format!("{:?}", b.mode)))
        .child(value(
            t!("pixel_unit"),
            format!("{} × {}", b.unit_size, b.unit_size),
        ))
        .child(value(
            t!("pixel_qp"),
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
                    .label(t!("pixel_compare", frame = target.0).into_owned())
                    .disabled(!can_act)
                    .tooltip(if can_act {
                        t!("pixel_motion")
                    } else {
                        t!("pixel_select")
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
                        t!("pixel_cell", list = list).into_owned(),
                        format!("{} / {}", usage.used_cells, usage.total_cells),
                    ))
                    .child(value(
                        t!("pixel_luma", list = list).into_owned(),
                        format!("{} / {}", usage.used, usage.total),
                    ));
            }
        } else {
            section = section.child(note(t!("pixel_no_source")));
        }
    }
    if can_act && let Some(point) = services.viewport.read(cx).video.locked {
        let engine = services.engine.clone();
        section = section.child(
            crate::components::action("probe-trace-inspector")
                .w_full()
                .outline()
                .label(t!("pixel_trace"))
                .tooltip(t!("pixel_trace_hint"))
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
                .label(t!("video_slice", slice = b.slice_index + 1).into_owned())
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
