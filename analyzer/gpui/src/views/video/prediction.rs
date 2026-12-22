//! A locked probe can request one verified partition without changing selection.

use analyzer_app::{
    AnalysisView, AppCommand, DecisionGroup, DecisionLink, PredictionReport, project_prediction,
};
use analyzer_core::{EntityAnchor, FrameId};
use analyzer_decode::DecodeState;
use analyzer_playback::prediction::PredictionTrace;
use gpui::{
    AnyElement, App, BorderStyle, Bounds, Corners, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement as _, Styled, assets::IconName, canvas, div, outline,
    prelude::FluentBuilder, px, size,
};
use gpui_kit::component::{Disableable as _, Sizable as _, button::Button};
use rust_i18n::t;

use crate::{
    components::slots::{StageShell, StageSlotContribution},
    design::colors,
    stores::{
        AppServices, EngineStore,
        engine_store::{PredictionView, TracePage},
        viewport::VideoGeometry,
    },
};

fn detail_image(store: &EngineStore, trace: &PredictionTrace) -> Option<AnyElement> {
    let image = store.active_render_image()?;
    let frame = store.active_decode_state().and_then(DecodeState::frame)?;
    let dims = (frame.width, frame.height);
    let parent = trace.block.unit;
    let part = trace.visible_partition();
    let sample = trace.visible;
    Some(
        div()
            .w(px(144.))
            .h(px(100.))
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
                            window.paint_quad(outline(
                                geometry.block_bounds(area),
                                color,
                                BorderStyle::Solid,
                            ));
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
                    store.close_prediction(cx);
                    store.compare_reference(slot, cx);
                });
            }),
        DecisionLink::Collocated(target) => Button::new(("prediction-source", index))
            .label(t!("prediction_open", frame = target.0).into_owned())
            .tooltip(t!("prediction_open_hint"))
            .on_click(move |_, window, cx| {
                svc.engine
                    .update(cx, |store, cx| store.close_prediction(cx));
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
                .gap_2()
                .when(row.selected, |el| el.bg(colors::field_dim()))
                .child(
                    div()
                        .w(px(105.))
                        .flex_none()
                        .text_color(if row.selected {
                            colors::config()
                        } else {
                            colors::text_secondary()
                        })
                        .child(row.label),
                )
                .child(div().flex_1().min_w_0().child(row.value))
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

fn detail(
    services: &AppServices,
    store: &EngineStore,
    trace: &PredictionTrace,
    report: PredictionReport,
) -> AnyElement {
    let (x, y) = trace.visible;
    let (u, v) = trace.coded;
    let probe = if trace.visible == trace.coded {
        t!("filter_view_pixel", x = x, y = y).into_owned()
    } else {
        t!(
            "prediction_coordinates",
            x = x,
            y = y,
            coded_x = u,
            coded_y = v
        )
        .into_owned()
    };
    let summary = div()
        .flex_1()
        .flex_basis(px(396.))
        .flex()
        .items_center()
        .gap_3()
        .when_some(detail_image(store, trace), |el, image| el.child(image))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap_1()
                .child(div().text_sm().child(report.title))
                .child(
                    div()
                        .text_color(colors::text_secondary())
                        .child(report.coding_unit),
                )
                .child(div().text_color(colors::config()).child(report.partition))
                .child(div().text_color(colors::warning()).child(probe)),
        );
    div()
        .id("prediction-detail")
        .size_full()
        .overflow_scroll()
        .child(
            div()
                .w_full()
                .min_w(px(450.))
                .p_3()
                .flex()
                .flex_col()
                .gap_2()
                .text_xs()
                .child(
                    div()
                        .w_full()
                        .flex_none()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_3()
                        .child(summary)
                        .when_some(report.motion, |el, motion| {
                            el.child(
                                div()
                                    .flex_1()
                                    .flex_basis(px(348.))
                                    .child(group(services, motion)),
                            )
                        }),
                )
                .when(trace.unit.motion != [None; 2], |el| {
                    el.child(
                        div()
                            .text_color(colors::text_secondary())
                            .child(t!("prediction_hint")),
                    )
                })
                .child(
                    div()
                        .w_full()
                        .flex_none()
                        .flex()
                        .flex_wrap()
                        .items_start()
                        .gap_2()
                        .children(report.groups.into_iter().map(|data| {
                            div()
                                .flex_1()
                                .flex_basis(px(395.))
                                .child(group(services, data))
                        })),
                ),
        )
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

pub(super) fn render(
    services: &AppServices,
    view: &PredictionView,
    contributions: Vec<StageSlotContribution>,
    cx: &App,
) -> AnyElement {
    let store = services.engine.read(cx);
    let message = |text: String| {
        div()
            .p_3()
            .text_xs()
            .text_color(colors::text_secondary())
            .child(text)
            .into_any_element()
    };
    let body = match &view.result {
        None => {
            message(t!("prediction_replaying", x = view.point.0, y = view.point.1).into_owned())
        }
        Some(Err(error)) => message(error.to_string()),
        Some(Ok(trace)) => match view.page {
            TracePage::Prediction => match project_prediction(&store.active_tab().session, trace) {
                Some(report) => detail(services, store, trace, report),
                None => message(t!("prediction_missing").into()),
            },
            TracePage::Reconstruction => {
                super::reconstruction::render(services, trace, view.selection)
            }
            TracePage::Filters => super::filters::render(services, trace, view.selection),
            TracePage::Dependencies => super::dependencies::render(services, view),
        },
    };
    let engine = services.engine.clone();
    let mut shell = StageShell::new(body).header_left(
        Button::new("exit-prediction")
            .icon(IconName::ChevronLeft)
            .label(t!("prediction_back"))
            .xsmall()
            .outline()
            .on_click(move |_, _, cx| engine.update(cx, |store, cx| store.close_prediction(cx))),
    );
    if let Some(Ok(trace)) = &view.result {
        let engine = services.engine.clone();
        shell = shell.header_left(crate::components::segmented(
            "trace-page",
            t!("prediction_evidence"),
            view.page,
            &[
                (t!("video_prediction"), TracePage::Prediction),
                (t!("prediction_residual"), TracePage::Reconstruction),
                (t!("prediction_filters"), TracePage::Filters),
                (t!("prediction_dependencies"), TracePage::Dependencies),
            ],
            move |page, _, cx| {
                engine.update(cx, |store, cx| {
                    store.update_trace_view(cx, |active, _| *active = page)
                })
            },
        ));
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
        let valid = session.sub_unit(unit).is_some_and(|s| s.frame_id == frame);
        shell = shell.header_right(
            Button::new("prediction-slice")
                .label(slice_label(trace.frame, frame, index))
                .disabled(!valid)
                .tooltip(t!("prediction_inspect"))
                .xsmall()
                .outline()
                .on_click(move |_, window, cx| {
                    svc.engine
                        .update(cx, |store, cx| store.close_prediction(cx));
                    svc.dispatch(
                        match &origin {
                            Some(link) => AppCommand::RevealUnitSource(link.clone()),
                            None => AppCommand::OpenInView {
                                view: AnalysisView::Bitstream,
                                anchor: target,
                            },
                        },
                        Some(window),
                        cx,
                    );
                }),
        );
    }
    shell.with_contributions(contributions).into_any_element()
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
