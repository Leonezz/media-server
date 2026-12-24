//! A locked probe can request one verified partition without changing selection.

use analyzer_app::{
    AnalysisView, AppCommand, DecisionGroup, DecisionLink, PredictionReport, project_prediction,
};
use analyzer_core::{EntityAnchor, FrameId, SubUnitId};
use analyzer_decode::DecodeState;
use analyzer_playback::{prediction::PredictionTrace, reconstruction::Component};
use gpui::{
    AnyElement, App, BorderStyle, Bounds, Corners, IntoElement, ParentElement, Styled, canvas, div,
    fill, outline, point, prelude::FluentBuilder, px, size,
};
use gpui_kit::component::{Disableable as _, Sizable as _, button::Button};
use rust_i18n::t;

use crate::{
    components::{choice, heading, toolbar_icon},
    design::{colors, layout::InspectorLayout, metrics},
    stores::{
        AppServices, EngineStore,
        engine_store::{PredictionView, TracePage},
        viewport::VideoGeometry,
    },
    widgets::inspector::{disclosure, group as section, headline, note, section_title, stack},
};

pub(super) fn detail_image(
    store: &EngineStore,
    trace: &PredictionTrace,
    layout: InspectorLayout,
) -> Option<AnyElement> {
    let image = store.active_render_image()?;
    let frame = store.active_decode_state().and_then(DecodeState::frame)?;
    let dims = (frame.width(), frame.height());
    let parent = trace.block.unit;
    let part = trace.visible_partition();
    let rows = trace.block.evidence.rows;
    let sample = trace.visible;
    Some(
        div()
            .size(px((layout.content * 0.28).clamp(64., 104.)))
            .flex_none()
            .bg(colors::bg_canvas())
            .rounded_sm()
            .overflow_hidden()
            .child(
                canvas(
                    move |bounds, _, _| VideoGeometry::fit_block(bounds, dims, parent),
                    move |_, geometry, window, _| {
                        let Some(geometry) = geometry else { return };
                        let bounds = geometry.bounds;
                        let _ = window.paint_image(
                            bounds,
                            bounds,
                            Corners::all(px(0.)),
                            image,
                            0,
                            false,
                        );
                        for (area, color) in [(parent, colors::field()), (part, colors::config())] {
                            if area.width == 0 || area.height == 0 {
                                continue;
                            }
                            super::blocks::outline_grid(
                                window,
                                &geometry,
                                area,
                                rows,
                                color,
                                BorderStyle::Solid,
                            );
                        }
                        if let Some(center) = geometry.pixel_center(sample) {
                            let ring = Bounds::centered_at(center, size(px(9.), px(9.)));
                            window.paint_quad(
                                outline(ring, colors::warning(), BorderStyle::Solid)
                                    .corner_radii(px(5.)),
                            );
                        }
                    },
                )
                .size_full(),
            )
            .into_any_element(),
    )
}

fn link_button(services: &AppServices, link: DecisionLink, index: usize) -> Button {
    let svc = services.clone();
    let button = match link {
        DecisionLink::Pair(slot, target) => Button::new(("pair-prediction", slot.list))
            .label(t!("prediction_compare", frame = target.0).into_owned())
            .tooltip(t!("prediction_compare_hint"))
            .on_click(move |_, _, cx| {
                svc.engine.update(cx, |store, cx| {
                    store.compare_reference(slot, cx);
                });
            }),
        DecisionLink::Collocated(target) => Button::new(("prediction-source", index))
            .label(t!("prediction_open", frame = target.0).into_owned())
            .tooltip(t!("prediction_open_hint"))
            .on_click(move |_, window, cx| {
                svc.dispatch(
                    AppCommand::SelectAnchor(EntityAnchor::Frame(target)),
                    Some(window),
                    cx,
                );
            }),
    };
    button.xsmall().outline()
}

fn group(services: &AppServices, group: DecisionGroup) -> impl IntoElement {
    div()
        .w_full()
        .flex_none()
        .flex()
        .flex_col()
        .border_1()
        .border_color(colors::border())
        .rounded_md()
        .overflow_hidden()
        .child(
            div()
                .w_full()
                .bg(colors::bg_surface())
                .px_2()
                .py_1()
                .text_color(colors::text_secondary())
                .child(group.title),
        )
        .children(group.rows.into_iter().enumerate().map(|(index, row)| {
            div()
                .w_full()
                .min_h(px(26.))
                .px_2()
                .py_1()
                .flex()
                .items_center()
                .flex_wrap()
                .gap_x_2()
                .gap_y_1()
                .when(row.selected, |el| el.bg(colors::field_dim()))
                .child(
                    div()
                        .min_w(if matches!(row.link, Some(DecisionLink::Pair(..))) {
                            px(34.)
                        } else {
                            px(54.)
                        })
                        .max_w_full()
                        .flex_none()
                        .text_color(if row.selected {
                            colors::config()
                        } else {
                            colors::text_secondary()
                        })
                        .child(row.label),
                )
                .child(
                    div()
                        .flex_1()
                        .flex_basis(px(126.))
                        .min_w_0()
                        .child(row.value),
                )
                .when(row.selected, |el| {
                    el.child(
                        div()
                            .text_color(colors::config())
                            .child(t!("prediction_selection")),
                    )
                })
                .when_some(row.link, |el, link| {
                    el.child(link_button(services, link, index))
                })
        }))
}

/// These are the retained reads, not a fabricated full ring around the unit.
/// Their coordinates, like the target, belong to this component's coded plane.
pub(super) fn neighbors(
    area: analyzer_playback::model::BlockRect,
    selected: (u32, u32),
    input: impl Iterator<Item = analyzer_playback::dependencies::SampleRead>,
    value: Option<i32>,
    width: f32,
) -> Option<gpui::Div> {
    let reads: Vec<_> = input.collect();
    if reads.is_empty() || area.width == 0 || area.height == 0 {
        return None;
    }
    let (mut left, mut top) = (area.x, area.y);
    let (mut right, mut bottom) = (
        left.checked_add(area.width - 1)?,
        top.checked_add(area.height - 1)?,
    );
    for read in &reads {
        left = left.min(read.at.0);
        top = top.min(read.at.1);
        right = right.max(read.at.0);
        bottom = bottom.max(read.at.1);
    }
    if !(left..=right).contains(&selected.0) || !(top..=bottom).contains(&selected.1) {
        return None;
    }
    let cols = (right - left) as f32 + 1.;
    let rows = (bottom - top) as f32 + 1.;
    let pitch = (width * crate::design::current().text_size.factor() / cols)
        .min(156. / rows)
        .min(32.);
    if pitch < 2. {
        return None;
    }
    let view = canvas(
        |_, _, _| (),
        move |bounds, _, window, cx| {
            let pitch = (bounds.size.width / cols).min(bounds.size.height / rows);
            let rect = |(x, y): (u32, u32), w: f32, h: f32| {
                Bounds::new(
                    bounds.origin + point(pitch * (x - left) as f32, pitch * (y - top) as f32),
                    size(pitch * w, pitch * h),
                )
            };
            let block = rect((area.x, area.y), area.width as f32, area.height as f32);
            window.paint_quad(fill(block, colors::bg_canvas()));
            window.paint_quad(outline(block, colors::border(), BorderStyle::Solid));
            for read in &reads {
                let cell = rect(read.at, 1., 1.).inset(px(0.5));
                window.paint_quad(fill(cell, colors::accent_dim()));
                if pitch >= px(19.) {
                    super::matrix::draw_label(
                        window,
                        cx,
                        cell,
                        read.value.to_string(),
                        colors::text_primary(),
                    );
                }
            }
            let cell = rect(selected, 1., 1.);
            window.paint_quad(outline(cell, colors::warning(), BorderStyle::Solid));
            if pitch >= px(19.)
                && let Some(v) = value
            {
                super::matrix::draw_label(window, cx, cell, v.to_string(), colors::text_primary());
            }
        },
    )
    .w(px(cols * pitch))
    .max_w_full()
    .h(px(rows * pitch))
    .flex_none();
    Some(
        stack()
            .items_center()
            .child(view)
            .child(note(t!("inspector_neighbor_key"))),
    )
}

fn source_flow(
    services: &AppServices,
    trace: &PredictionTrace,
    report: &PredictionReport,
    component: Component,
    layout: InspectorLayout,
) -> gpui::Div {
    use analyzer_playback::dependencies::InputKind;
    let predict = super::matrix::locked_patch(trace, component)
        .and_then(|patch| patch.prediction?.0.get(patch.locked).copied());
    let mut flow = stack().text_size(metrics().small);
    let Some(motion) = report.motion.as_ref() else {
        if trace.block.mode == analyzer_playback::model::Prediction::Palette {
            return flow.child(note(t!("recon_palette_help")));
        }
        if trace.block.mode == analyzer_playback::model::Prediction::Pcm {
            return flow.child(note(t!("inspector_raw")));
        }
        flow = flow.child(note(t!("inspector_intra")));
        if let Some(at) = trace.component_sample(component) {
            for group in &trace.inputs.planes[component as usize].groups {
                if let InputKind::Intra { block, .. } = group.kind {
                    flow = flow
                        .child(heading(t!("inspector_neighbors")))
                        .children(neighbors(
                            block,
                            at,
                            group.reads.iter().copied(),
                            predict,
                            layout.content,
                        ));
                }
            }
        }
        return flow;
    };
    let count = motion.rows.len();
    let stationary = trace
        .unit
        .motion
        .iter()
        .flatten()
        .all(|mv| mv.display_delta() == [0; 2]);
    flow = flow.child(note(match (count, stationary) {
        (2, true) => t!("inspector_bi_still"),
        (2, _) => t!("inspector_bi"),
        (_, true) => t!("inspector_uni_still"),
        _ => t!("inspector_uni"),
    }));
    let compact = layout.content < 254.;
    let mut sources = stack().flex_1().gap_2();
    for (index, row) in motion.rows.iter().enumerate() {
        let Some(link @ DecisionLink::Pair(slot, target)) = row.link else {
            continue;
        };
        let Some(mv) = trace.unit.motion[slot.list] else {
            continue;
        };
        let pos =
            super::block_detail::coded_location(trace.visible, trace.inputs.geometry.crop, mv);
        let color = super::blocks::motion_color(slot.list);
        // Use the plane observation tied to this exact source. Component
        // predictions can differ even when their luma coordinates coincide.
        let sample = trace.inputs.planes[component as usize]
            .groups
            .iter()
            .find_map(|group| {
                let InputKind::Inter {
                    list,
                    slot: index,
                    frame,
                    phase,
                    interpolated,
                    fractional_bits,
                    ..
                } = group.kind
                else {
                    return None;
                };
                if (list, index, frame) != (slot.list, slot.index, target) {
                    return None;
                }
                let value = if fractional_bits == 0 {
                    interpolated.to_string()
                } else {
                    format!(
                        "{interpolated} / {}",
                        1_u64.checked_shl(u32::from(fractional_bits))?
                    )
                };
                Some(
                    if phase == [0, 0] {
                        t!("inspector_sampled", value = value)
                    } else {
                        t!("inspector_interpolated", value = value)
                    }
                    .into_owned(),
                )
            });
        let mut lane = stack()
            .gap_1()
            .pl_2()
            .py_1()
            .border_l_2()
            .border_color(color)
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .flex_wrap()
                    .gap_2()
                    .child(heading(row.label.clone()).text_color(color))
                    .child(link_button(services, link, index)),
            )
            .child(note(pos));
        if layout.content >= 445. {
            lane = lane.child(note(row.value.clone()));
        }
        let branch = div()
            .flex()
            .w_full()
            .items_center()
            .gap_2()
            .flex_wrap()
            .child(lane.flex_1().min_w_0())
            .when_some(sample, |el, value| el.child(note(value).text_color(color)));
        sources = sources.child(if layout.content >= 335. {
            branch
        } else {
            branch.flex_col().items_start().gap_1()
        });
    }
    let mut body = div()
        .w_full()
        .flex()
        .items_center()
        .gap_1()
        .when(compact, |d| d.flex_col())
        .child(sources.when(compact, |s| s.flex_none()));
    if let Some(v) = predict {
        let mut result = div()
            .flex_none()
            .flex()
            .items_center()
            .rounded_md()
            .bg(colors::accent_dim())
            .gap_1()
            .p_2()
            .when(!compact, |d| d.flex_col())
            .child(note(t!("recon_prediction")))
            .child(headline(format!("{v}")).text_color(colors::accent()));
        if component != Component::Y {
            result = result.child(note(format!("{component:?}")))
        }
        if compact {
            body = body.child(note("↓"));
        } else {
            let link = canvas(
                |_, _, _| (),
                move |area, _, window, _| {
                    let c = area.center();
                    let w = area.size.width;
                    let ink = colors::border_bright();
                    let sep = if count == 2 {
                        area.size.height * 0.25
                    } else {
                        px(0.)
                    };
                    if count == 2 {
                        window.paint_quad(fill(
                            Bounds::new(point(c.x, c.y - sep), size(px(1.), sep * 2.)),
                            ink,
                        ));
                    }
                    for y in [c.y - sep, c.y + sep] {
                        window.paint_quad(fill(
                            Bounds::new(point(area.left(), y), size(w / 2., px(1.))),
                            ink,
                        ));
                    }
                    super::blocks::arrow(window, c, point(w / 2., px(0.)), colors::accent());
                },
            )
            .w(px((layout.content * 0.12).clamp(28., 92.)))
            .h(metrics().row
                * count as f32
                * if layout.content >= 445. || layout.content < 335. {
                    3.
                } else {
                    2.
                })
            .flex_none();
            body = body.child(link);
        }
        body = body.child(result);
    }
    flow.child(body).child(note(t!("inspector_position_key")))
}

pub(super) fn detail(
    services: &AppServices,
    store: &EngineStore,
    trace: &PredictionTrace,
    report: PredictionReport,
    component: Component,
    layout: InspectorLayout,
) -> AnyElement {
    let (x, y) = trace.visible;
    let (u, v) = trace.coded;
    let mut view = stack()
        .text_size(metrics().small)
        .child(section_title(t!("inspector_sources"), report.title.clone()))
        .child(source_flow(services, trace, &report, component, layout));
    let counts: Vec<_> = report
        .motion
        .iter()
        .flat_map(|motion| &motion.rows)
        .filter_map(|row| match row.link {
            Some(DecisionLink::Pair(slot, _)) => super::inspector::coverage(store, slot, layout),
            _ => None,
        })
        .collect();
    if !counts.is_empty() {
        let overlap = counts.len() > 1;
        view = view.child(disclosure(
            "prediction-coverage",
            t!("inspector_inputs"),
            t!("video_slice", slice = trace.block.slice_index + 1).into_owned(),
            stack()
                .children(counts)
                .when(overlap, |s| s.child(note(t!("inspector_overlapping")))),
        ));
    }
    let context = div()
        .w_full()
        .flex()
        .items_center()
        .gap_3()
        .children(detail_image(store, trace, layout))
        .child(
            stack()
                .flex_1()
                .gap_1()
                .child(note(report.partition))
                .child(note(t!(
                    "prediction_coordinates",
                    x = x,
                    y = y,
                    coded_x = u,
                    coded_y = v
                ))),
        );
    let details = stack()
        .child(context)
        .when(report.motion.is_some(), |el| {
            el.child(note(t!("prediction_hint")))
        })
        .child(
            div()
                .w_full()
                .flex_none()
                .flex()
                .flex_wrap()
                .items_start()
                .gap_2()
                .children(report.motion.into_iter().chain(report.groups).map(|data| {
                    div()
                        .flex_1()
                        .flex_basis(px(245.))
                        .min_w_0()
                        .child(group(services, data))
                })),
        );
    view.child(disclosure(
        "prediction-decisions",
        t!("inspector_decisions"),
        report.coding_unit,
        details,
    ))
    .into_any_element()
}

fn slice_label(root: FrameId, target: FrameId, index: Option<usize>) -> String {
    let label = index.map_or_else(
        || t!("prediction_slice").into_owned(),
        |i| t!("video_slice", slice = i + 1).into_owned(),
    );
    if root == target {
        label
    } else {
        format!("#{} · {label}", target.0)
    }
}

fn pages(services: &AppServices, current: TracePage, layout: InspectorLayout) -> gpui::Div {
    let options = [
        (
            TracePage::Prediction,
            t!("video_prediction"),
            t!("pixel_tab_prediction"),
        ),
        (
            TracePage::Reconstruction,
            t!("prediction_residual"),
            t!("pixel_tab_residual"),
        ),
        (
            TracePage::Filters,
            t!("prediction_filters"),
            t!("pixel_tab_filters"),
        ),
        (
            TracePage::Dependencies,
            t!("prediction_dependencies"),
            t!("pixel_tab_dependencies"),
        ),
    ];
    let columns = if layout.content >= 235. { 4 } else { 2 };
    let width = layout.content / columns as f32;
    let compact = options.iter().any(|(_, title, _)| {
        title
            .chars()
            .map(|c| if c.is_ascii() { 7. } else { 13. })
            .sum::<f32>()
            + 14.
            > width
    });
    div()
        .w_full()
        .grid()
        .grid_cols(columns)
        .gap(px(2.))
        .rounded_md()
        .p(px(2.))
        .bg(colors::bg_canvas())
        .children(
            options
                .into_iter()
                .enumerate()
                .map(|(index, (page, label, short))| {
                    let engine = services.engine.clone();
                    choice(("trace-page", index), page == current)
                        .w_full()
                        .px_1()
                        .accessibility_label(format!("{} · {label}", t!("prediction_evidence")))
                        .tooltip(label.clone())
                        .label(if compact { short } else { label })
                        .on_click(move |_, _, cx| {
                            engine.update(cx, |store, cx| {
                                store.update_trace_view(cx, |active, _| *active = page)
                            })
                        })
                }),
        )
}

/// The dependency page can link to another picture. Only suppress details
/// already visible for this block and links to this exact slice.
pub(super) struct PredictionPanel {
    pub element: AnyElement,
    pub slice: Option<SubUnitId>,
}

pub(super) fn render(
    services: &AppServices,
    view: &PredictionView,
    layout: InspectorLayout,
    cx: &App,
) -> PredictionPanel {
    let store = services.engine.read(cx);
    let message = |text: String| {
        div()
            .p_3()
            .text_xs()
            .text_color(colors::text_secondary())
            .child(text)
            .into_any_element()
    };
    let mut slice = None;
    let body = match &view.result {
        None => {
            message(t!("prediction_replaying", x = view.point.0, y = view.point.1).into_owned())
        }
        Some(Err(error)) => message(error.to_string()),
        Some(Ok(trace)) => match view.page {
            TracePage::Prediction => match project_prediction(&store.active_tab().session, trace) {
                Some(report) => detail(
                    services,
                    store,
                    trace,
                    report,
                    view.selection.component,
                    layout,
                ),
                None => message(t!("prediction_missing").into()),
            },
            TracePage::Reconstruction => {
                super::reconstruction::render(services, trace, view.selection, layout)
            }
            TracePage::Filters => super::filters::render(services, trace, view.selection, layout),
            TracePage::Dependencies => super::dependencies::render(services, view, layout),
        },
    };
    let mut shell = section().text_size(metrics().small);
    let mut title = div()
        .w_full()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_2()
        .child(heading(t!("region_samples")));
    if let Some(Ok(trace)) = &view.result {
        title = title
            .child(super::matrix::component_picker(
                services,
                view.selection,
                trace.reconstruction.layout,
            ))
            .child(div().flex_1());
        let svc = services.clone();
        let selected = view
            .dependencies
            .graph
            .as_ref()
            .filter(|_| view.page == TracePage::Dependencies)
            .and_then(|graph| graph.nodes.get(view.dependencies.selected));
        let session = &store.active_tab().session;
        let (frame, unit, index) = if let Some(node) = selected {
            let frame = node.address.frame;
            let index = session.picture_references(frame).and_then(|picture| {
                picture
                    .slices
                    .iter()
                    .position(|s| s.sub_unit_id == node.slice)
            });
            (frame, node.slice, index)
        } else {
            (trace.frame, trace.slice, Some(trace.block.slice_index))
        };
        let target = EntityAnchor::SubUnit(unit);
        let origin = selected.map_or(&trace.origin, |node| &node.origin).clone();
        let valid = session
            .sub_unit(unit)
            .is_some_and(|s| session.presentation().reconstruction_record(s) == frame);
        slice = valid.then_some(unit);
        let mut links = div()
            .max_w_full()
            .flex()
            .flex_wrap()
            .gap_1()
            .items_center()
            .child(
                Button::new("prediction-slice")
                    .label(slice_label(trace.frame, frame, index))
                    .disabled(!valid)
                    .tooltip(t!("prediction_inspect"))
                    .xsmall()
                    .outline()
                    .on_click(move |_, window, cx| {
                        svc.dispatch(
                            AppCommand::OpenInView {
                                view: AnalysisView::Bitstream,
                                anchor: target,
                            },
                            Some(window),
                            cx,
                        );
                    }),
            );
        if let Some(origin) = origin {
            let svc = services.clone();
            links = links.child(
                toolbar_icon(
                    Button::new("prediction-origin")
                        .xsmall()
                        .outline()
                        .disabled(origin.resolve(session).is_none()),
                    gpui::assets::IconName::LocateFixed,
                    t!("pixel_source_field"),
                    (245. ..390.).contains(&layout.content),
                )
                .on_click(move |_, window, cx| {
                    svc.dispatch(
                        AppCommand::RevealUnitSource(origin.clone()),
                        Some(window),
                        cx,
                    );
                }),
            );
        }
        let sample =
            super::matrix::locked_sample(trace, view.selection.component, view.page, layout);
        let (summary, comparison) = sample
            .map(|s| (Some(s.summary), s.comparison))
            .unwrap_or_default();
        shell = shell
            .child(title.child(links))
            .children(summary)
            .child(pages(services, view.page, layout))
            .children(comparison);
    } else {
        shell = shell.child(title);
    }
    PredictionPanel {
        element: shell.child(body).into_any_element(),
        slice,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upstream_slices_identify_their_picture_without_guessing_the_index() {
        assert_eq!(slice_label(FrameId(5), FrameId(5), Some(0)), "Slice 1");
        assert_eq!(slice_label(FrameId(5), FrameId(3), Some(1)), "#3 · Slice 2");
        assert_eq!(slice_label(FrameId(5), FrameId(3), None), "#3 · Slice");
    }
}
