//! Compare two reconstruction stages for a single locked pixel.

use analyzer_app::{BlockMatrix, MatrixStage, ReconstructionSelection, project_reconstruction};
use analyzer_core::prediction::PredictionTrace;
use gpui::{
    AnyElement, InteractiveElement, IntoElement, ParentElement, StatefulInteractiveElement as _,
    Styled, assets::IconName, div, prelude::FluentBuilder, px,
};
use gpui_kit::component::button::Button;

use super::matrix::{Grid, component_picker, select, sign_key};
use crate::{
    components::{choice, control_group, icon_button, toggle, tool},
    design::colors,
    stores::AppServices,
};

const GRID: f32 = 160.;

fn stage_tip(stage: MatrixStage) -> &'static str {
    match stage {
        MatrixStage::Prediction => "加入残差前的预测值",
        MatrixStage::Inverse => "在残差旋转或差分重建前的数值",
        MatrixStage::Residual => "加到预测值上的有符号残差，求和后再限幅",
        MatrixStage::PreFilter => "在环路滤波之前重建的采样值",
        MatrixStage::Levels => "按空间位置展示有符号系数，箭头按扫描顺序移动",
        MatrixStage::Dequant => "反量化后进入逆变换的系数",
        MatrixStage::DcLevels => "AVC 单独编码的直流系数",
        MatrixStage::Hadamard => "Hadamard 变换后的 DC 分组",
        MatrixStage::DcOutput => "缩放后的 DC 输出，高亮格用于当前块",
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
        (true, true) => "按行查看下一采样",
        (true, false) => "按行查看上一采样",
        (false, true) if stage.is_dc_output() => "按块顺序查看下一项 DC 输出",
        (false, false) if stage.is_dc_output() => "按块顺序查看上一项 DC 输出",
        (false, true) => "按扫描顺序查看下一系数",
        (false, false) => "按扫描顺序查看上一系数",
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
    let title = if samples { "采样" } else { "系数" };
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
                "显示完整块"
            } else {
                "放大所选的 4×4 区域，查看精确值"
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
                .child(field.label)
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
                let label = if samples { "锁定点" } else { "当前块 DC" };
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
                .text_color(colors::warning())
                .child(format!("像素 ({x}, {y})")),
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
                    .child("无变换系数")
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
                        .child("点击格子查看数值。箭头按行移动采样点，按扫描顺序移动系数。"),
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
