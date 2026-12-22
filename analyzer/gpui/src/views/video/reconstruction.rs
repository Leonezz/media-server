//! Compare two reconstruction stages for a single locked pixel.

use std::borrow::Cow;

use analyzer_app::{BlockMatrix, MatrixStage, ReconstructionSelection, project_reconstruction};
use analyzer_playback::prediction::PredictionTrace;
use gpui::{
    AnyElement, InteractiveElement, IntoElement, ParentElement, StatefulInteractiveElement as _,
    Styled, assets::IconName, div, prelude::FluentBuilder, px,
};
use gpui_kit::component::button::Button;
use rust_i18n::t;

use super::matrix::{Grid, component_picker, select, sign_key};
use crate::{
    components::{choice, control_group, icon_button, toggle, tool},
    design::colors,
    stores::AppServices,
};

const GRID: f32 = 160.;

fn stage_tip(stage: MatrixStage) -> Cow<'static, str> {
    match stage {
        MatrixStage::Prediction => t!("transform_prediction"),
        MatrixStage::Inverse => t!("transform_inverse"),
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
        .flex_1()
        .flex_basis(px(380.))
        .min_w(px(366.))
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
    let mut stages = control_group().flex_wrap();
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
        .when(matrix.side > 4, |el| {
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
        width: GRID,
        height: GRID,
        columns: matrix.side,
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
                .gap_3()
                .items_start()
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
) -> AnyElement {
    let (x, y) = trace.visible;
    let depth = trace.reconstruction.bit_depth;
    let picker = component_picker(services, selection, trace.reconstruction.layout);
    let report = project_reconstruction(&trace.reconstruction, trace.coded, selection);
    let mut controls = div()
        .w_full()
        .flex()
        .items_center()
        .flex_wrap()
        .gap_2()
        .child(picker)
        .child(
            div()
                .text_color(colors::warning())
                .child(t!("filter_view_pixel", x = x, y = y).into_owned()),
        );
    let mut content = div()
        .w_full()
        .min_w(px(392.))
        .p_2()
        .flex()
        .flex_col()
        .gap_2()
        .text_xs();
    match report {
        Ok(report) => {
            controls = controls.child(
                div()
                    .text_color(colors::text_secondary())
                    .child(report.summary),
            );
            let show_signs = report.coefficients.is_ok()
                || matches!(
                    report.samples.stage,
                    MatrixStage::Residual | MatrixStage::Inverse
                );
            let right = match report.coefficients {
                Ok(m) => matrix_panel(services, selection, m, depth).into_any_element(),
                Err(reason) => panel()
                    .p_3()
                    .gap_2()
                    .justify_center()
                    .child(t!("transform_empty"))
                    .child(div().text_color(colors::text_secondary()).child(reason))
                    .into_any_element(),
            };
            content = content
                .child(controls)
                .child(
                    div()
                        .w_full()
                        .flex()
                        .flex_wrap()
                        .gap_2()
                        .child(matrix_panel(services, selection, report.samples, depth))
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
            content = content
                .child(controls)
                .child(div().p_2().text_color(colors::warning()).child(reason))
        }
    }
    div()
        .id("reconstruction-detail")
        .size_full()
        .overflow_scroll()
        .child(content)
        .into_any_element()
}
