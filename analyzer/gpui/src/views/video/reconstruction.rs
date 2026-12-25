//! Compare two reconstruction stages for a single locked pixel.

use std::borrow::Cow;

use analyzer_app::{BlockMatrix, MatrixStage, ReconstructionSelection, project_reconstruction};
use analyzer_playback::prediction::PredictionTrace;
use gpui::{
    AnyElement, IntoElement, ParentElement, Styled, assets::IconName, div, prelude::FluentBuilder,
    px,
};
use gpui_kit::component::button::Button;
use rust_i18n::t;

use super::matrix::{Grid, select, sign_key};
use crate::{
    components::{choice, control_group, icon_button, toggle, tool},
    design::colors,
    stores::AppServices,
};

fn stage_tip(stage: MatrixStage) -> Cow<'static, str> {
    match stage {
        MatrixStage::Prediction => t!("transform_prediction"),
        MatrixStage::Inverse => t!("transform_inverse"),
        MatrixStage::BeforeColour => t!("transform_before_colour"),
        MatrixStage::Residual => t!("transform_residual"),
        MatrixStage::PreFilter => t!("transform_sample"),
        MatrixStage::Levels => t!("transform_coefficients"),
        MatrixStage::Dequant => t!("transform_dequantized"),
        MatrixStage::DcLevels => t!("transform_avc_dc"),
        MatrixStage::Hadamard => t!("transform_hadamard"),
        MatrixStage::DcOutput => t!("transform_scaled"),
    }
}

fn step(
    services: &AppServices,
    selection: ReconstructionSelection,
    matrix: &BlockMatrix,
    forward: bool,
) -> Button {
    let stage = matrix.stage;
    let next = selection.cell(stage, matrix.adjacent[usize::from(forward)]);
    let svc = services.clone();
    let tip = match (stage.is_sample(), forward) {
        (true, true) => t!("transform_next_sample"),
        (true, false) => t!("transform_prev_sample"),
        (false, true) if stage.is_dc_output() => t!("transform_next_dc"),
        (false, false) if stage.is_dc_output() => t!("transform_prev_dc"),
        (false, true) => t!("transform_next_coeff"),
        (false, false) => t!("transform_prev_coeff"),
    };
    icon_button(
        (
            "matrix-step",
            2 * usize::from(stage.is_sample()) + usize::from(forward),
        ),
        if forward {
            IconName::ChevronRight
        } else {
            IconName::ChevronLeft
        },
        tip,
    )
    .on_click(move |_, _, cx| select(&svc, next, cx))
}

fn panel() -> gpui::Div {
    div()
        .min_w_0()
        .border_1()
        .border_color(colors::border())
        .rounded_md()
        .overflow_hidden()
        .flex()
        .flex_col()
}

fn matrix_panel(
    services: &AppServices,
    selection: ReconstructionSelection,
    matrix: BlockMatrix,
    depth: u8,
    extent: f32,
) -> impl IntoElement {
    let samples = matrix.stage.is_sample();
    let signed = !matches!(
        matrix.stage,
        MatrixStage::Prediction | MatrixStage::PreFilter
    );
    let title = if samples {
        t!("transform_samples")
    } else {
        t!("transform_coeffs")
    };
    let can_zoom = matrix.columns > 4 || matrix.values.len() > 4 * matrix.columns;
    let mut stages = control_group().max_w_full().flex_wrap();
    for &stage in &matrix.choices {
        let svc = services.clone();
        let button = choice(("matrix-value", stage as usize), stage == matrix.stage)
            .label(stage.label())
            .tooltip(stage_tip(stage))
            .on_click(move |_, _, cx| select(&svc, selection.stage(stage), cx));
        stages = stages.child(button);
    }
    let heading = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_1()
        .child(div().flex_1().min_w_0().child(matrix.heading.clone()))
        .when(can_zoom, |el| {
            let mut next = selection;
            let zoom = if samples {
                &mut next.zoom_samples
            } else {
                &mut next.zoom_coefficients
            };
            let active = *zoom;
            *zoom = !active;
            let tip = if active {
                t!("transform_full")
            } else {
                t!("transform_zoom")
            };
            let svc = services.clone();
            el.child(
                toggle(tool(("matrix-zoom", usize::from(samples))), active)
                    .label("4×4")
                    .tooltip(tip)
                    .on_click(move |_, _, cx| select(&svc, next, cx)),
            )
        })
        .child(step(services, selection, &matrix, false))
        .child(step(services, selection, &matrix, true));
    let info = div()
        .flex_1()
        .flex_basis(px(150.))
        .min_w_0()
        .flex()
        .flex_col()
        .gap_1()
        .child(heading)
        .children(matrix.fields.iter().map(|field| {
            let active = field.stage == Some(matrix.stage);
            div()
                .w_full()
                .flex()
                .justify_between()
                .flex_wrap()
                .gap_1()
                .text_color(if active {
                    colors::config()
                } else {
                    colors::text_secondary()
                })
                .child(field.label.clone())
                .child(
                    div()
                        .when(!active, |el| el.text_color(colors::text_primary()))
                        .child(field.value.clone()),
                )
        }))
        .child(
            div()
                .text_color(colors::text_secondary())
                .child(matrix.note.clone()),
        )
        .when_some(
            matrix.marker.filter(|&i| i != matrix.selected),
            |el, marker| {
                let svc = services.clone();
                let next = selection.cell(matrix.stage, marker);
                let label = if samples {
                    t!("dep_pinned")
                } else {
                    t!("transform_current_dc")
                };
                el.child(
                    tool(("matrix-marker", usize::from(samples)))
                        .icon(IconName::LocateFixed)
                        .label(label)
                        .on_click(move |_, _, cx| select(&svc, next, cx)),
                )
            },
        );
    let grid = Grid {
        side: extent,
        columns: matrix.columns,
        values: matrix.values,
        selected: matrix.selected,
        marker: matrix.marker,
        separate_dc: matrix.separate_dc,
        zoom: if samples {
            selection.zoom_samples
        } else {
            selection.zoom_coefficients
        },
    };
    let svc = services.clone();
    panel()
        .child(
            div()
                .w_full()
                .px_2()
                .py_1()
                .bg(colors::bg_surface())
                .flex()
                .items_center()
                .flex_wrap()
                .gap_1()
                .justify_between()
                .child(div().text_color(colors::text_secondary()).child(title))
                .child(stages),
        )
        .child(
            div()
                .w_full()
                .flex()
                .p_2()
                .gap_2()
                .flex_wrap()
                .items_start()
                .justify_center()
                .child(grid.render(signed, depth, move |index, cx| {
                    select(&svc, selection.cell(matrix.stage, index), cx)
                }))
                .child(info),
        )
}

pub(super) fn render(
    services: &AppServices,
    trace: &PredictionTrace,
    selection: ReconstructionSelection,
    layout: crate::design::layout::InspectorLayout,
) -> AnyElement {
    let depth = trace.reconstruction.bit_depth;
    let report = project_reconstruction(&trace.reconstruction, trace.coded, selection);
    let mut content = div()
        .w_full()
        .flex_none()
        .flex()
        .flex_col()
        .gap_2()
        .text_xs();
    match report {
        Ok(report) => {
            let show_signs = report.coefficients.is_ok()
                || matches!(
                    report.samples.stage,
                    MatrixStage::Residual | MatrixStage::Inverse | MatrixStage::BeforeColour
                );
            let columns = layout.columns(256., 1 + usize::from(report.coefficients.is_ok()));
            let width = layout.column_width(columns, 8.);
            // At a medium width the readings fit alongside the matrix. At a
            // smaller width they wrap beneath it and the grid gets the full row.
            let extent = (if width >= 352. {
                width - 185.
            } else {
                width - 20.
            })
            .clamp(64., 238.);
            let right = match report.coefficients {
                Ok(m) => matrix_panel(services, selection, m, depth, extent).into_any_element(),
                Err(reason) => {
                    crate::widgets::inspector::note(format!("{} · {reason}", t!("transform_empty")))
                        .into_any_element()
                }
            };
            content = content
                .child(
                    div()
                        .text_color(colors::text_secondary())
                        .child(report.summary),
                )
                .child(
                    div()
                        .w_full()
                        .grid()
                        .grid_cols(columns)
                        .gap_2()
                        .child(matrix_panel(
                            services,
                            selection,
                            report.samples,
                            depth,
                            extent,
                        ))
                        .child(right),
                )
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_wrap()
                        .items_center()
                        .gap_3()
                        .text_color(colors::text_secondary())
                        .when(show_signs, |el| el.child(sign_key()))
                        .child(t!("transform_help")),
                );
        }
        Err(reason) => {
            content = content.child(div().p_2().text_color(colors::warning()).child(reason))
        }
    }
    content.into_any_element()
}
