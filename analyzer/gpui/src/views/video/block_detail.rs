//! One probe, with the primary reading chosen by the existing picture overlay.
//! Motion and comparison links always use the owning slice and list slot.
use analyzer_app::{AnalysisView, AppCommand, ReferenceSlot, block_title, project_prediction};
use analyzer_core::{EntityAnchor, FrameId, SubUnitId};
use analyzer_playback::{
    model::{BlockRect, MotionVector, Prediction, VideoBlock},
    prediction::PredictionTrace,
};
use gpui::{
    BorderStyle, Bounds, Div, IntoElement, ParentElement, Styled, canvas, div, fill, outline,
    point, px, size,
};
use gpui_kit::component::{Disableable as _, Sizable as _, button::Button};
use rust_i18n::t;

use super::{blocks, inspector::coverage, prediction};
use crate::{
    components::{heading, readout},
    design::{colors, layout::InspectorLayout},
    stores::{AppServices, EngineStore, viewport::BlockOverlay},
    widgets::inspector::{disclosure, facts, group, headline, note, section_title, stack},
};

pub(super) struct BlockDetail<'a> {
    pub services: &'a AppServices,
    pub store: &'a EngineStore,
    pub id: FrameId,
    pub block: VideoBlock,
    pub point: (u32, u32),
    pub trace: Option<&'a PredictionTrace>,
    pub layout: InspectorLayout,
    pub can_act: bool,
    pub depth: u8,
    pub crop: BlockRect,
}

impl BlockDetail<'_> {
    pub fn render(&self, mode: BlockOverlay, visible_slice: Option<SubUnitId>) -> Div {
        let b = self.block;
        let title = block_title(&b);
        let mut content = div().flex_none().w_full().flex().flex_col();
        let mut fields = vec![
            (t!("pixel_prediction"), format!("{:?}", b.mode)),
            (
                t!("pixel_unit"),
                format!("{} × {}", b.unit_size, b.unit_size),
            ),
            (
                t!("inspector_block_origin"),
                format!("({}, {})", b.unit.x, b.unit.y),
            ),
            (
                t!("inspector_grid_cell"),
                format!("({}, {})", b.cell.x, b.cell.y),
            ),
        ];
        if let Some(trace) = self.trace {
            fields.push((
                t!("inspector_unit_partition"),
                format!("[{}]", trace.unit.index),
            ));
            if let Some(index) = trace.unit.sub_index {
                fields.push((t!("inspector_sub_partition"), format!("[{index}]")));
            }
        }
        if b.mode != Prediction::Pcm {
            fields.push((t!("pixel_qp"), format!("{} / {}", b.qp_y, b.slice_qp_y)));
        }
        let mut info = stack().child(facts(self.layout, fields));
        let session = &self.store.active_tab().session;
        if let Some(slice) = session
            .picture_references(self.id)
            .and_then(|p| p.slices.get(b.slice_index))
            && Some(slice.sub_unit_id) != visible_slice
        {
            let svc = self.services.clone();
            let unit = slice.sub_unit_id;
            info = info.child(
                div().flex().items_center().child(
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
                ),
            );
        }
        match mode {
            BlockOverlay::Grid => {
                return group()
                    .child(section_title(t!("inspector_block_position"), title))
                    .child(self.geometry())
                    .child(info);
            }
            BlockOverlay::Qp => content = content.child(self.quantization()),
            BlockOverlay::Motion => content = content.child(self.vectors()),
            BlockOverlay::References => content = content.child(self.sources(true)),
            BlockOverlay::Prediction => {
                if let Some(trace) = self.trace
                    && let Some(report) = project_prediction(session, trace)
                {
                    content = content.child(group().child(prediction::detail(
                        self.services,
                        self.store,
                        trace,
                        report,
                        trace.block.evidence.colour_plane.unwrap_or_default(),
                        self.layout,
                    )));
                } else {
                    content = content.child(self.sources(false));
                }
            }
            BlockOverlay::Off => {}
        }
        info = stack().child(self.geometry()).child(info);
        // When replay is unavailable the measured block is still useful.
        if mode == BlockOverlay::Off && self.trace.is_none() {
            content = content.child(self.sources(false));
        }
        let summary = if b.mode == Prediction::Pcm {
            format!("{title} · PCM")
        } else {
            format!("{title} · QP {}", b.qp_y)
        };
        content.child(group().child(disclosure(
            "coding-details",
            t!("inspector_coding"),
            summary,
            info,
        )))
    }

    fn geometry(&self) -> Div {
        let b = self.block;
        let (x, y) = self.point;
        let marker = self.trace.map(PredictionTrace::visible_partition);
        let unit = b.unit;
        let mut labels = stack()
            .flex_1()
            .child(heading(format!("{} × {} px", unit.width, unit.height)))
            .child(note(t!(
                "inspector_offset",
                x = x.saturating_sub(unit.x),
                y = y.saturating_sub(unit.y)
            )));
        if let Some(part) = marker {
            labels = labels.child(
                note(t!(
                    "inspector_partition",
                    w = part.width,
                    h = part.height,
                    x = part.x,
                    y = part.y
                ))
                .text_color(colors::config()),
            );
        }
        let image = self
            .trace
            .and_then(|trace| prediction::detail_image(self.store, trace, self.layout));
        let diagram = image.unwrap_or_else(|| {
            let side = px((self.layout.content * 0.32).clamp(56., 108.));
            canvas(
                |_, _, _| (),
                move |bounds, _, window, _| {
                    let k = (bounds.size.width / unit.width.max(1) as f32)
                        .min(bounds.size.height / unit.height.max(1) as f32);
                    let rect = |area: BlockRect| {
                        Bounds::new(
                            bounds.origin
                                + point(
                                    k * area.x.saturating_sub(unit.x) as f32,
                                    k * area.y.saturating_sub(unit.y) as f32,
                                ),
                            size(k * area.width as f32, k * area.height as f32),
                        )
                    };
                    window.paint_quad(fill(rect(unit), colors::bg_canvas()));
                    window.paint_quad(outline(rect(unit), colors::field(), BorderStyle::Solid));
                    window.paint_quad(outline(rect(b.cell), colors::config(), BorderStyle::Solid));
                    let selected = bounds.origin
                        + point(
                            k * (x.saturating_sub(unit.x) as f32 + 0.5),
                            k * (y.saturating_sub(unit.y) as f32 + 0.5),
                        );
                    window.paint_quad(
                        fill(
                            Bounds::centered_at(selected, size(px(5.), px(5.))),
                            colors::warning(),
                        )
                        .corner_radii(px(3.)),
                    );
                },
            )
            .size(side)
            .flex_none()
            .into_any_element()
        });
        div()
            .flex()
            .items_center()
            .gap_3()
            .w_full()
            .child(diagram)
            .child(labels)
    }

    fn quantization(&self) -> Div {
        let b = self.block;
        let title = section_title(t!("inspector_quantization"), format!("{} bit", self.depth));
        if b.mode == Prediction::Palette {
            return group().child(title).child(note(t!("recon_palette_help")));
        }
        if b.mode == Prediction::Pcm {
            return group().child(title).child(note(t!("inspector_raw")));
        }
        let depth = self.depth;
        let (low, high) = blocks::qp_range(depth);
        let delta = i16::from(b.qp_y) - i16::from(b.slice_qp_y);
        let axis = canvas(
            |_, _, _| (),
            move |bounds, _, window, _| {
                let width = bounds.size.width - px(16.);
                let center = bounds.center().y;
                let x = |q| bounds.left() + px(8.) + width * blocks::qp_position(q, depth);
                let base = Bounds::new(
                    point(bounds.left() + px(8.), center - px(2.)),
                    size(width, px(4.)),
                );
                window.paint_quad(fill(base, colors::border()).corner_radii(px(2.)));
                let (a, bx) = (x(b.slice_qp_y), x(b.qp_y));
                window.paint_quad(fill(
                    Bounds::new(point(a.min(bx), base.top()), size((bx - a).abs(), px(4.))),
                    colors::accent(),
                ));
                for (pos, r, ink) in [
                    (a, 7., colors::text_secondary()),
                    (bx, 4.5, blocks::qp_color(b.qp_y, depth)),
                ] {
                    window.paint_quad(
                        fill(
                            Bounds::centered_at(point(pos, center), size(px(r * 2.), px(r * 2.))),
                            ink,
                        )
                        .corner_radii(px(r)),
                    );
                }
            },
        )
        .w_full()
        .h(px(23.))
        .flex_none();
        group()
            .child(title)
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .gap_3()
                    .flex_wrap()
                    .child(headline(b.qp_y.to_string()))
                    .child(note(if delta == 0 {
                        t!("inspector_equal_qp")
                    } else {
                        t!(
                            "inspector_qp_delta",
                            slice = b.slice_qp_y,
                            delta = format!("{delta:+}")
                        )
                    })),
            )
            .child(axis)
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(note(low.to_string()))
                    .child(note(t!("inspector_qp_key")))
                    .child(note(high.to_string())),
            )
            .child(note(t!("inspector_qp_help")))
    }

    fn vectors(&self) -> Div {
        let motion = self.block.motion;
        if motion == [None, None] {
            return self.sources(false);
        }
        let mut section = group().child(section_title(t!("inspector_vectors"), "px"));
        let max = motion
            .iter()
            .flatten()
            .flat_map(|m| m.display_delta().map(i32::unsigned_abs))
            .max()
            .unwrap_or(0);
        if max == 0 {
            section = section.child(heading(t!("inspector_zero_vector")));
        }
        let graph = canvas(
            |_, _, _| (),
            move |area, _, window, _| {
                let c = area.center();
                let radius = area.size.height.min(area.size.width) * 0.5 - px(10.);
                let scale = f32::from(radius) * 4. / max.max(1) as f32;
                for n in -2..=2 {
                    let k = radius * (n as f32 / 2.);
                    let ink = if n == 0 {
                        colors::border_bright()
                    } else {
                        colors::border()
                    };
                    window.paint_quad(fill(
                        Bounds::new(point(c.x + k, c.y - radius), size(px(1.), radius * 2.)),
                        ink,
                    ));
                    window.paint_quad(fill(
                        Bounds::new(point(c.x - radius, c.y + k), size(radius * 2., px(1.))),
                        ink,
                    ));
                }
                for (list, mv) in motion.into_iter().enumerate() {
                    if let Some(mv) = mv {
                        blocks::arrow(
                            window,
                            c,
                            blocks::motion_delta(mv, scale),
                            blocks::motion_color(list),
                        );
                    }
                }
            },
        )
        .w_full()
        .h(px(if max == 0 { 68. } else { 140. }))
        .flex_none();
        section
            .child(
                div()
                    .rounded_md()
                    .w_full()
                    .bg(colors::bg_canvas())
                    .child(graph),
            )
            .child(note(t!(
                "inspector_vector_axis",
                range = max.max(1) as f32 / 4.
            )))
            .child(self.entries(false))
            .child(note(t!("inspector_vector_help")))
    }

    fn sources(&self, usage: bool) -> Div {
        let b = self.block;
        let mut section = group().child(section_title(
            t!("inspector_sources"),
            format!("{:?}", b.mode),
        ));
        if b.motion == [None, None] {
            return section.child(note(match b.mode {
                Prediction::Intra => t!("inspector_intra"),
                Prediction::Pcm => t!("inspector_raw"),
                Prediction::Palette => t!("recon_palette_help"),
                _ => t!("pair_no_motion"),
            }));
        }
        if usage {
            section = section.child(note(t!("inspector_local_usage", slice = b.slice_index + 1)));
        }
        section = section.child(self.entries(usage));
        if usage && b.motion.iter().all(Option::is_some) {
            section = section.child(note(t!("inspector_overlapping")));
        }
        section
    }

    fn entries(&self, usage: bool) -> Div {
        let picture = self.store.active_tab().session.picture_references(self.id);
        let mut list_rows = stack();
        for (list, mv) in self.block.motion.into_iter().enumerate() {
            let Some(mv) = mv else { continue };
            let slot = ReferenceSlot {
                list,
                slice: self.block.slice_index,
                index: mv.slot(),
            };
            let target = picture.and_then(|p| slot.target(p));
            let label = format!("L{list}[{}]", slot.index);
            let mut row = div()
                .w_full()
                .flex()
                .flex_wrap()
                .gap_2()
                .items_center()
                .child(heading(label.clone()).text_color(blocks::motion_color(list)));
            if let Some(target) = target {
                let engine = self.services.engine.clone();
                row = row.child(
                    Button::new(("inspect-slot", list))
                        .xsmall()
                        .outline()
                        .label(t!("pixel_compare", frame = target.0).into_owned())
                        .disabled(!self.can_act)
                        .tooltip(if self.can_act {
                            t!("pixel_motion")
                        } else {
                            t!("pixel_select")
                        })
                        .on_click(move |_, _, cx| {
                            engine.update(cx, |store, cx| store.compare_reference(slot, cx))
                        }),
                );
            } else {
                row = row.child(note(t!("pixel_no_source")));
            }
            let location = coded_location(self.point, self.crop, mv);
            let mut entry = stack().gap_1().child(row);
            if !usage {
                let delta = format!(
                    "({:+}, {:+}) px",
                    mv.display_pixels()[0],
                    mv.display_pixels()[1]
                );
                entry = entry.child(
                    readout(("vector", list), format!("{label} {delta}"))
                        .flex()
                        .items_center()
                        .gap_2()
                        .flex_wrap()
                        .child(heading(delta))
                        .child(note(if let Some(field) = mv.field {
                            let target =
                                if field.target == analyzer_core::model::SampleRows::TopField {
                                    t!("block_top_field")
                                } else {
                                    t!("block_bottom_field")
                                };
                            format!(
                                "ref_idx {} · {} · ({}, {}) × ¼",
                                mv.ref_idx, target, mv.dx, mv.dy
                            )
                        } else {
                            format!("({}, {}) × ¼ px", mv.dx, mv.dy)
                        })),
                );
            }
            entry = entry.child(note(t!("inspector_coordinate", point = location)));
            if usage {
                entry = entry.child(
                    coverage(self.store, slot, self.layout)
                        .unwrap_or_else(|| note(t!("inspector_usage_unknown"))),
                );
            }
            list_rows = list_rows.child(entry);
        }
        list_rows
    }
}

/// The reference's visible crop may differ. Until it is decoded, only the
/// coded luma position is known. Do not round a quarter sample for display.
pub(super) fn coded_location((x, y): (u32, u32), crop: BlockRect, mv: MotionVector) -> String {
    let axis = |value, offset, delta| f64::from(value) + f64::from(offset) + f64::from(delta) / 4.;
    format!(
        "({}, {})",
        axis(x, crop.x, mv.display_delta()[0]),
        axis(y, crop.y, mv.display_delta()[1])
    )
}
