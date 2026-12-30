//! A probe always refers to the visible luma origin, including for cropped pictures.
use super::*;
use crate::{
    components::{heading, readout, toolbar_icon},
    design::{layout::InspectorLayout, metrics},
    stores::viewport::BlockOverlay,
    widgets::inspector::{disclosure, facts, group, headline, note, stack, value},
};
use analyzer_app::{AnalysisView, ReferenceSlot};
use analyzer_playback::PixelSample;
use analyzer_playback::reconstruction::Component;
use gpui::{Div, FontWeight, fill, point};
use rust_i18n::t;

const LENS_SIDE: usize = 9;

/// Coordinates use the visible, cropped picture. Leave cells beyond its
/// edges empty so the lens never invents neighbors for the selected pixel.
fn neighborhood(
    frame: &DecodedVideoFrame,
    pixel: PixelSample,
) -> [Option<u32>; LENS_SIDE * LENS_SIDE] {
    let radius = (LENS_SIDE / 2) as i32;
    std::array::from_fn(|i| {
        let x = pixel
            .x
            .checked_add_signed((i % LENS_SIDE) as i32 - radius)?;
        let y = pixel
            .y
            .checked_add_signed((i / LENS_SIDE) as i32 - radius)?;
        let [r, g, b] = frame.probe_pixel(x, y)?.rgb?;
        Some(u32::from_be_bytes([0, r, g, b]))
    })
}

fn lens(frame: &DecodedVideoFrame, pixel: PixelSample, side: f32) -> impl IntoElement {
    let cells = neighborhood(frame, pixel);
    div()
        .flex_none()
        .size(px(side))
        .overflow_hidden()
        .rounded_md()
        .bg(colors::bg_canvas())
        .child(
            canvas(
                |_, _, _| (),
                move |bounds, _, window, _| {
                    let pitch = bounds.size.width / LENS_SIDE as f32;
                    for (i, color) in cells.iter().enumerate() {
                        let Some(color) = color else { continue };
                        let cell = Bounds::new(
                            bounds.origin
                                + point(
                                    pitch * (i % LENS_SIDE) as f32,
                                    pitch * (i / LENS_SIDE) as f32,
                                ),
                            size(pitch, pitch),
                        );
                        window.paint_quad(fill(cell.inset(px(0.35)), rgb(*color)));
                        if i == cells.len() / 2 {
                            window.paint_quad(outline(cell, rgb(0xffffff), BorderStyle::Solid));
                            window.paint_quad(outline(
                                cell.inset(px(1.)),
                                rgb(0x111827),
                                BorderStyle::Solid,
                            ));
                        }
                    }
                },
            )
            .size_full(),
        )
}

fn picture_format(frame: &DecodedVideoFrame) -> String {
    format!(
        "{} × {} · {} · {} bit",
        frame.width(),
        frame.height(),
        frame.layout().label(),
        frame.source_bit_depth()
    )
}

fn color_conversion(frame: &DecodedVideoFrame) -> String {
    let mut text = if let (Some(matrix), Some(mapping)) = (frame.matrix(), frame.mapping()) {
        let mut text = if matrix.full_range() {
            t!("pixel_rgb_full", matrix = matrix.label())
        } else {
            t!("pixel_rgb", matrix = matrix.label())
        }
        .into_owned();

        match mapping {
            analyzer_playback::DisplayMapping::Matrix => {}
            analyzer_playback::DisplayMapping::Approximate => {
                text.push_str(&t!("pixel_rgb_approximate"))
            }
            _ => {
                text.push_str(" · ");
                text.push_str(mapping.label());
            }
        }
        text
    } else {
        "RGB —".into()
    };
    if frame.color.conflicting() {
        text.push_str(&t!("pixel_rgb_conflict"));
    }
    text
}

fn sample_readout(frame: &DecodedVideoFrame, pixel: PixelSample, layout: InspectorLayout) -> Div {
    let wide = layout.content >= 420.;
    let side = (layout.content * 0.23).clamp(50., 86.);
    let values = [pixel.luma_y, pixel.chroma_u, pixel.chroma_v];
    let planes = div()
        .min_w_0()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_x_3()
        .gap_y_1()
        .children(
            frame
                .layout()
                .components()
                .iter()
                .zip(values)
                .map(|(&component, v)| {
                    let name = frame.component_name(component);
                    readout(name, format!("{name} {v}"))
                        .flex()
                        .flex_col()
                        .child(note(name))
                        .child(
                            headline(v.to_string()).when(component == Component::Y, |el| {
                                el.text_color(colors::accent())
                            }),
                        )
                }),
        )
        .when_some(pixel.alpha, |row, a| {
            let value = format!("{} ({}b)", a.value, a.bit_depth);
            row.child(
                readout("A", format!("A {value}"))
                    .flex()
                    .flex_col()
                    .child(note("A"))
                    .child(headline(value)),
            )
        });
    let Some([r, g, b]) = pixel.rgb else {
        return planes;
    };
    let swatch = u32::from_be_bytes([0, r, g, b]);
    let color = readout("probe-rgb", format!("RGB ≈ #{swatch:06X}"))
        .flex()
        .items_center()
        .gap_1()
        .child(
            div()
                .size(metrics().font + px(1.))
                .border_1()
                .border_color(colors::border_bright())
                .rounded_sm()
                .bg(rgb(swatch)),
        )
        .child(note(format!("≈ #{swatch:06X}")));
    let mut row = div()
        .flex()
        .w_full()
        .items_center()
        .gap_3()
        .child(lens(frame, pixel, side));
    if wide {
        row = row.child(planes.flex_1().gap_x_5()).child(
            div()
                .flex()
                .flex_col()
                .gap_1()
                .child(color)
                .child(note(format!("RGB ≈ {r}, {g}, {b}")))
                .child(note(format!(
                    "{} × {} · {} · {} bit",
                    frame.width(),
                    frame.height(),
                    frame.layout().label(),
                    frame.source_bit_depth()
                ))),
        );
    } else {
        row = row.child(stack().flex_1().gap_1().child(planes).child(color));
    }
    row
}

pub(crate) fn color_details(
    services: &AppServices,
    layout: InspectorLayout,
    cx: &App,
) -> Option<Div> {
    let frame = services.engine.read(cx).active_decode_state()?.frame()?;
    let (x, y) = services.viewport.read(cx).video.probe()?;
    let pixel = frame.probe_pixel(x, y)?;
    let mut fields = vec![(
        t!("stage_resolution"),
        format!("{} × {}", frame.width(), frame.height()),
    )];
    if let Some([r, g, b]) = pixel.rgb {
        fields.push(("RGB ≈".into(), format!("{r}, {g}, {b}")));
    }
    if frame.matrix().is_some_and(|m| !m.is_identity())
        && let Some((u, v)) = frame.component_point(Component::Cb, (x, y))
    {
        fields.push((t!("inspector_chroma_pos"), format!("({u}, {v})")));
    }
    Some(
        group().child(disclosure(
            "color-sampling",
            t!("inspector_color"),
            format!(
                "{} · {} bit",
                frame.layout().label(),
                frame.source_bit_depth()
            ),
            stack()
                .child(facts(layout, fields))
                .child(note(color_conversion(frame))),
        )),
    )
}

pub(crate) fn measurements(services: &AppServices, layout: InspectorLayout, cx: &App) -> Div {
    let store = services.engine.read(cx);
    let state = store.active_decode_state();
    let Some(frame) = state.and_then(DecodeState::frame) else {
        let reason = match state {
            Some(DecodeState::Undecodable { missing_prereq, .. }) => missing_prereq.to_string(),
            _ => t!("pixel_decoding").into_owned(),
        };
        let mut section = group().child(note(reason));
        if let StageDataKind::Video { meta, .. } = &store.active_tab().stage_data {
            let mut fields = vec![(
                t!("stage_codec"),
                format!("{} · {}", meta.codec, meta.kind_badge),
            )];
            if let Some((width, height)) = meta.dimensions {
                fields.push((
                    t!("inspector_track_dimensions"),
                    format!("{width} × {height}"),
                ));
            }
            section = section.child(facts(layout, fields));
        }
        return section;
    };
    let video = &services.viewport.read(cx).video;
    let locked = video.locked.is_some();
    let interactive = store.engine.secondary_tab().is_none();
    let sampled = video.probe().and_then(|(x, y)| frame.probe_pixel(x, y));
    let mut probe = group().child(
        div()
            .flex()
            .items_center()
            .w_full()
            .gap_2()
            .flex_wrap()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_x_2()
                    .flex_wrap()
                    .child(heading(if sampled.is_none() {
                        t!("inspector_whole")
                    } else if locked {
                        t!("pixel_pinned")
                    } else {
                        t!("pixel_probe")
                    }))
                    .when_some(sampled, |row, pixel| {
                        row.child(
                            readout("probe-xy", format!("X {}, Y {}", pixel.x, pixel.y))
                                .text_size(metrics().font)
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(colors::accent())
                                .child(format!("({}, {})", pixel.x, pixel.y)),
                        )
                    }),
            )
            .when(locked && interactive, |row| {
                let vp = services.viewport.clone();
                row.child(
                    Button::new("unlock-inspector")
                        .xsmall()
                        .ghost()
                        .label(t!("probe_unlock"))
                        .tooltip(t!("probe_unlock_hint"))
                        .on_click(move |_, _, cx| {
                            super::update_video(&vp, cx, |v| v.locked = None)
                        }),
                )
            })
            .when(interactive, |row| {
                let svc = services.clone();
                row.child(
                    toolbar_icon(
                        Button::new("edit-coordinates").xsmall().outline(),
                        IconName::LocateFixed,
                        t!("trace_coordinates"),
                        layout.content < 340.,
                    )
                    .tooltip(t!("pixel_pin"))
                    .on_click(move |_, w, cx| super::coordinates::open(svc.clone(), w, cx)),
                )
            }),
    );
    if matches!(state, Some(DecodeState::CorruptedBestEffort { .. })) {
        probe = probe.child(note(t!("pixel_damaged")).text_color(colors::warning()));
    }
    if let Some(check) = &frame.picture_hash {
        let message = note(analyzer_app::picture_hash_label(check));
        probe = probe.child(message.when(!check.is_verified(), |row| {
            row.text_color(colors::warning())
        }));
    }
    probe = if let Some(pixel) = sampled {
        probe.child(sample_readout(frame, pixel, layout))
    } else {
        probe
            .child(headline(picture_format(frame)))
            .child(note(color_conversion(frame)))
            .child(note(if interactive {
                t!("pixel_help")
            } else {
                t!("pixel_current")
            }))
    };
    if sampled.is_some() && frame.source_bit_depth() != 8 {
        let depth = t!("pixel_depth", depth = frame.source_bit_depth()).into_owned();
        probe = probe.child(readout("pixel-depth", depth.clone()).child(note(depth)));
    }
    div().w_full().flex_none().flex().flex_col().child(probe)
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
        let StageDataKind::Video { frame_id, .. } = ctx.stage else {
            return Vec::new();
        };
        let services = ctx.services;
        let store = services.engine.read(cx);
        let Some(frame) = store.active_decode_state().and_then(DecodeState::frame) else {
            return Vec::new();
        };
        let vp = services.viewport.read(cx);
        let item = if let Some(probe) = frame.blocks.as_ref().and_then(blocks::overlay_probe) {
            blocks::buttons(
                services,
                &vp.video,
                vp.stage_size.get().width < crate::design::metrics().small * 69.,
                probe,
            )
            .into_any_element()
        } else if frame.blocks.as_ref().is_some_and(|m| m.regions().is_some()) {
            regions::controls(services, &vp.video, &store.active_tab().session, *frame_id)
                .into_any_element()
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

    fn inspect(
        &self,
        ctx: &StageRenderContext<'_>,
        layout: InspectorLayout,
        cx: &App,
    ) -> Option<AnyElement> {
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
        let video = &services.viewport.read(cx).video;
        let candidates = || {
            if video.blocks == crate::stores::viewport::BlockOverlay::References
                || store.active_tab().video_focus.graph.is_some()
            {
                super::references::candidates(services, store)
            } else {
                None
            }
        };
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
            return Some(content.children(candidates()).into_any_element());
        };
        if let Some(blocks) = map.av2_blocks() {
            let Some((x, y)) = video.probe() else {
                return Some(
                    group()
                        .child(note(t!("video_av2_pin_help")))
                        .into_any_element(),
                );
            };
            frame.probe_pixel(x, y)?;
            let Some(block) = blocks.at(x, y) else {
                return Some(
                    group()
                        .child(note(t!("pixel_no_blocks")))
                        .into_any_element(),
                );
            };
            return Some(blocks::av2::inspect(services, store, block).into_any_element());
        }
        let Some((x, y)) = video.probe() else {
            let overview = match store.active_prediction_stats().filter(|s| s.cells > 0) {
                Some(stats) => Some(blocks::picture_summary(stats, video.blocks, layout)),
                None if map.motion_grid().is_some() => {
                    Some(group().child(note(t!("inspector_incomplete"))))
                }
                None if map.coding_units().is_some() => {
                    Some(group().child(note(t!("video_pin_help"))))
                }
                None => None,
            };
            return Some(
                content
                    .children(overview)
                    .children(candidates())
                    .into_any_element(),
            );
        };
        frame.probe_pixel(x, y)?;
        let view = store
            .active_prediction()
            .filter(|v| Some(v.point) == video.locked);
        let map = map.for_component(store.prediction_component((x, y)));
        let block = map.at(x, y);
        let overlay = if block.is_some() {
            video.blocks
        } else {
            BlockOverlay::Off
        };
        let mut visible_slice = None;
        if overlay == BlockOverlay::Off
            && let Some(view) = view
        {
            let panel = prediction::render(services, view, layout, cx);
            content = content.child(panel.element);
            visible_slice = panel.slice;
        }
        if let Some(block) = block {
            let trace = view.and_then(|v| v.result.as_ref()?.as_ref().ok());
            let can_act = store.engine.secondary_tab().is_none()
                && video.locked.is_some()
                && matches!(state, Some(DecodeState::Ready(_)));
            let detail = super::block_detail::BlockDetail {
                services,
                store,
                id,
                block,
                point: (x, y),
                trace,
                layout,
                can_act,
                depth: frame.source_bit_depth(),
                crop: map.picture_geometry().crop,
            };
            content = content.child(detail.render(overlay, visible_slice));
            if overlay != BlockOverlay::Off && video.locked.is_some() && view.is_some() {
                let vp = services.viewport.clone();
                content = content.child(
                    group().child(
                        Button::new("block-open-probe")
                            .small()
                            .outline()
                            .label(t!("inspector_open_pixel"))
                            .on_click(move |_, _, cx| {
                                super::update_video(&vp, cx, |v| v.blocks = BlockOverlay::Off)
                            }),
                    ),
                );
            }
        } else if map.motion_grid().is_some() {
            content = content.child(group().child(note(t!("inspector_incomplete"))));
        }
        if let Some(units) = map.coding_units()
            && let Some(cu) = units.at(x, y)
        {
            content = content.child(blocks::coding_units::inspect(cu, units.subblock_at(x, y)));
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
            content = content.child(super::regions::inspect(
                services,
                id,
                regions,
                (x, y),
                layout,
                cx,
            ));
        }
        Some(content.children(candidates()).into_any_element())
    }
}

/// Counts are slice-local. The fraction is meaningful only with a measured
/// denominator, and the exact integer counts remain visible at all widths.
pub(super) fn coverage(
    store: &crate::stores::EngineStore,
    slot: ReferenceSlot,
    layout: InspectorLayout,
) -> Option<Div> {
    let usage = store
        .active_reference_usage()?
        .slot(slot.slice, slot.list, slot.index)?;
    let list = slot.list;
    let bars = [
        (
            t!("pixel_cell", list = list),
            usage.used_cells,
            usage.total_cells,
        ),
        (t!("pixel_luma", list = list), usage.used, usage.total),
    ];
    Some(
        div()
            .w_full()
            .grid()
            .grid_cols(layout.columns(239., 2))
            .gap_2()
            .flex_none()
            .children(bars.into_iter().map(|(label, used, total)| {
                let ratio = if total == 0 || used > total {
                    None
                } else {
                    Some(used as f64 / total as f64)
                };
                let count = format!("{used} / {total}");
                readout(
                    gpui::SharedString::from(label.clone()),
                    format!("{label} · {count}"),
                )
                .flex()
                .flex_col()
                .min_w_0()
                .gap_1()
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_wrap()
                        .gap_x_2()
                        .items_center()
                        .child(note(label))
                        .child(div().text_size(metrics().small).child(count))
                        .when_some(ratio, |row, _| {
                            row.child(
                                div()
                                    .text_size(metrics().small)
                                    .text_color(blocks::motion_color(list))
                                    .child(super::references::fraction_label(used, total, 2)),
                            )
                        }),
                )
                .when_some(ratio, |el, fraction| {
                    el.child(
                        div()
                            .w_full()
                            .h(px(4.))
                            .bg(colors::bg_canvas())
                            .rounded_full()
                            .overflow_hidden()
                            .child(
                                div()
                                    .h_full()
                                    .w(gpui::relative(fraction as f32))
                                    .bg(blocks::motion_color(list)),
                            ),
                    )
                })
            })),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lens_matches_visible_rgb_and_leaves_missing_neighbors_empty() {
        let values = [[2u8, 5, 8, 11], [3, 6, 9, 12], [1, 4, 7, 10]];
        let frame = DecodedVideoFrame {
            blocks: None,
            block_error: None,
            picture_hash: None,
            color: analyzer_playback::ColorConversion::new(
                analyzer_core::VideoColor::new(1, 13, 0, true),
                analyzer_playback::DefaultMatrix::Bt601,
            ),
            planes: analyzer_playback::VideoPlanes::try_from_rows(
                (2, 2),
                PlaneLayout::Yuv444,
                8,
                |c| values[c as usize].chunks(2),
                || false,
            )
            .unwrap(),
            pts_ms: 0,
            label: String::new(),
        };
        for (x, y) in [(0, 0), (1, 1)] {
            let cells = neighborhood(&frame, frame.probe_pixel(x, y).unwrap());
            let first = cells.len() / 2 - y as usize * LENS_SIDE - x as usize;
            assert_eq!(cells.iter().flatten().count(), 4);
            assert_eq!(&cells[first..first + 2], &[Some(0x010203), Some(0x040506)]);
            assert_eq!(
                &cells[first + LENS_SIDE..first + LENS_SIDE + 2],
                &[Some(0x070809), Some(0x0a0b0c)]
            );
        }
    }
}
