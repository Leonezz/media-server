//! Compare two reconstruction stages for a single locked pixel.

use analyzer_app::{BlockMatrix, MatrixStage, ReconstructionSelection, project_reconstruction};
use analyzer_core::prediction::PredictionTrace;
use gpui::{
    AnyElement, InteractiveElement, IntoElement, ParentElement, StatefulInteractiveElement as _,
    Styled, assets::IconName, div, prelude::FluentBuilder, px,
};
use gpui_kit::component::{
    Sizable as _,
    button::{Button, ButtonGroup, ButtonVariants as _},
};

use super::matrix::{Grid, component_picker, select, sign_key, toggle};
use crate::{stores::AppServices, theme::colors};

const GRID: f32 = 160.;

fn stage_tip(stage: MatrixStage) -> &'static str {
    match stage {
        MatrixStage::Prediction => "Native prediction before adding the residual",
        MatrixStage::Inverse => "Values before residual rotation or differential reconstruction",
        MatrixStage::Residual => "Signed output added to the prediction before clipping",
        MatrixStage::PreFilter => "Reconstructed samples before in-loop filtering",
        MatrixStage::Levels => "Signed levels in raster layout · Arrows follow scan order",
        MatrixStage::Dequant => "Scaled coefficients entering the inverse step",
        MatrixStage::DcLevels => "Separately coded AVC DC levels",
        MatrixStage::Hadamard => "DC group after the Hadamard transform",
        MatrixStage::DcOutput => "Scaled DC outputs · The gold cell feeds this block",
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
        (true, true) => "Next sample in raster order",
        (true, false) => "Previous sample in raster order",
        (false, true) if stage.is_dc_output() => "Next DC output in block raster order",
        (false, false) if stage.is_dc_output() => "Previous DC output in block raster order",
        (false, true) => "Next coefficient in scan order",
        (false, false) => "Previous coefficient in scan order",
    };
    Button::new((
        "matrix-step",
        2 * usize::from(stage.is_sample()) + usize::from(forward),
    ))
    .icon(if forward {
        IconName::ChevronRight
    } else {
        IconName::ChevronLeft
    })
    .tooltip(tip)
    .xsmall()
    .outline()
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
    let title = if samples { "Samples" } else { "Coefficients" };
    let mut stages = ButtonGroup::new(("matrix-stage", usize::from(samples))).xsmall();
    for &stage in &matrix.choices {
        let button = Button::new(("matrix-value", stage as usize))
            .label(stage.label())
            .tooltip(stage_tip(stage));
        stages = stages.child(toggle(
            services,
            button,
            stage == matrix.stage,
            selection.stage(stage),
        ));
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
                "Show the whole block"
            } else {
                "Magnify the selected 4×4 region to read exact values"
            };
            let button = Button::new(("matrix-zoom", usize::from(samples)))
                .label("4×4")
                .xsmall()
                .tooltip(tip);
            el.child(toggle(services, button, active, next))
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
        .children(matrix.fields.iter().map(|(key, value)| {
            let active = match matrix.stage {
                MatrixStage::Levels | MatrixStage::DcLevels => *key == "Level",
                MatrixStage::DcOutput => *key == "Dequant",
                _ => *key == matrix.stage.label(),
            };
            div()
                .w_full()
                .flex()
                .justify_between()
                .gap_1()
                .text_color(if active {
                    colors::config_cyan()
                } else {
                    colors::text_secondary()
                })
                .child(*key)
                .child(
                    div()
                        .when(!active, |el| el.text_color(colors::text_primary()))
                        .child(value.clone()),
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
                    "Locked sample"
                } else {
                    "Routed DC"
                };
                el.child(
                    Button::new(("matrix-marker", usize::from(samples)))
                        .icon(IconName::LocateFixed)
                        .label(label)
                        .xsmall()
                        .ghost()
                        .on_click(move |_, _, cx| select(&svc, next, cx)),
                )
            },
        );
    let grid = Grid {
        width: GRID,
        height: GRID,
        side: matrix.side,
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
    let picker = component_picker(services, selection);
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
                .text_color(colors::warn_amber())
                .child(format!("Pixel ({x}, {y})")),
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
                    .child("No coefficients")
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
                        .child("Click for exact values · Arrows follow raster or scan order"),
                );
        }
        Err(reason) => {
            content = content
                .child(controls)
                .child(div().p_2().text_color(colors::warn_amber()).child(reason))
        }
    }
    div()
        .id("reconstruction-detail")
        .size_full()
        .overflow_scroll()
        .child(content)
        .into_any_element()
}
