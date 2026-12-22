//! Compare two native filter observations and their signed difference.

use std::borrow::Cow;

use super::matrix::{Grid, component_picker, select, sign_key};
use crate::{
    components::{choice, control_group, icon_button, tool},
    design::colors,
    stores::AppServices,
};
use analyzer_app::{FilterReport, FilterStep, ReconstructionSelection, project_filters};
use analyzer_playback::prediction::PredictionTrace;
use gpui::{
    AnyElement, Div, Hsla, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement as _, Styled, assets::IconName, div, px,
};
use gpui_kit::component::button::Button;
use rust_i18n::t;

fn move_to(
    services: &AppServices,
    mut selection: ReconstructionSelection,
    index: Option<usize>,
    button: Button,
) -> Button {
    let svc = services.clone();
    selection.filter_cell = index;
    button.on_click(move |_, _, cx| select(&svc, selection, cx))
}

fn row() -> Div {
    div().w_full().flex().items_center().flex_wrap().gap_2()
}

fn controls(
    services: &AppServices,
    trace: &PredictionTrace,
    selection: ReconstructionSelection,
    report: Option<&FilterReport>,
) -> Div {
    let (x, y) = trace.visible;
    let mut controls = row()
        .child(component_picker(
            services,
            selection,
            trace.reconstruction.layout,
        ))
        .child(
            div()
                .text_color(colors::warning())
                .child(t!("filter_view_pixel", x = x, y = y).into_owned()),
        );
    let Some(report) = report else {
        return controls;
    };
    let side = report.area.width;
    let depth = trace.reconstruction.bit_depth;
    if report.choices.len() > 1 {
        let mut stages = control_group();
        for &step in report.choices {
            let mut next = selection;
            next.filter_step = Some(step);
            let tip = match step {
                FilterStep::Deblock => t!("filter_view_deblocked"),
                FilterStep::Sao => t!("filter_view_sao"),
                FilterStep::Total => t!("filter_view_total"),
            };
            let svc = services.clone();
            let button = choice(("filter-step", step as usize), step == report.step)
                .label(step.label())
                .tooltip(tip);
            stages = stages.child(button.on_click(move |_, _, cx| select(&svc, next, cx)));
        }
        controls = controls.child(stages);
    }
    controls = controls.child(
        t!(
            "filter_view_changes",
            changed = report.changed,
            total = side * side
        )
        .into_owned(),
    );
    if let Some([prev, next]) = report.adjacent_changes {
        controls = controls
            .child(move_to(
                services,
                selection,
                Some(prev),
                icon_button(
                    "prev-filter-change",
                    IconName::ChevronLeft,
                    t!("filter_view_prev"),
                )
                .tooltip(t!("filter_view_prev_hint")),
            ))
            .child(move_to(
                services,
                selection,
                Some(next),
                tool("next-filter-change")
                    .icon(IconName::ChevronRight)
                    .label(t!("filter_view_next"))
                    .tooltip(t!("filter_view_next_hint")),
            ));
    }
    if report.locked != report.selected {
        controls = controls.child(move_to(
            services,
            selection,
            None,
            tool("filter-lock")
                .icon(IconName::LocateFixed)
                .label(t!("filter_view_return"))
                .tooltip(t!("filter_view_return_hint")),
        ));
    }

    controls.child(div().flex_1()).child(
        div().text_color(colors::text_secondary()).child(
            t!(
                "filter_view_matrix",
                depth = depth,
                size = side,
                x = report.area.x,
                y = report.area.y
            )
            .into_owned(),
        ),
    )
}

fn panel(
    services: &AppServices,
    selection: ReconstructionSelection,
    grid: Grid,
    label: Cow<'static, str>,
    signed: bool,
    depth: u8,
    color: Hsla,
) -> Div {
    let value = grid.values[grid.selected];
    let display = if signed {
        format!("{value:+}")
    } else {
        value.to_string()
    };
    let svc = services.clone();
    let width = px(grid.width + 14.);
    div()
        .flex_1()
        .flex_basis(width)
        .min_w(width)
        .border_1()
        .border_color(colors::border())
        .rounded_md()
        .overflow_hidden()
        .flex()
        .flex_col()
        .items_center()
        .child(
            div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .bg(colors::bg_surface())
                .px_2()
                .py_1()
                .child(label)
                .child(div().text_color(color).child(display)),
        )
        .child(
            div()
                .py_1()
                .child(grid.render(signed, depth, move |index, cx| {
                    let mut next = selection;
                    next.filter_cell = Some(index);
                    select(&svc, next, cx);
                })),
        )
}

pub(super) fn render(
    services: &AppServices,
    trace: &PredictionTrace,
    selection: ReconstructionSelection,
) -> AnyElement {
    let depth = trace.reconstruction.bit_depth;
    let content = div()
        .w_full()
        .min_w(px(320.))
        .px_2()
        .py_1()
        .flex()
        .flex_col()
        .gap_1()
        .text_xs();
    let report = project_filters(trace, selection);
    let content = content.child(controls(services, trace, selection, report.as_ref().ok()));
    let content = match report {
        Ok(report) => {
            let side = report.area.width as usize;
            let (locked, selected) = (report.locked, report.selected);
            let color = if selected == locked {
                colors::warning()
            } else {
                colors::config()
            };
            let panels = report.matrices.map(|matrix| {
                // Leave room for four native digits without pushing the
                // filter parameters below the normal workbench viewport.
                let grid = Grid {
                    width: if depth > 8 { 224. } else { 176. },
                    height: 176.,
                    columns: side,
                    values: matrix.values,
                    selected,
                    marker: Some(locked),
                    zoom: false,
                    separate_dc: false,
                };
                panel(
                    services,
                    selection,
                    grid,
                    matrix.label.clone(),
                    matrix.signed,
                    depth,
                    color,
                )
            });
            content
                .child(
                    row()
                        .child(div().text_color(color).child(report.sample))
                        .child(report.path)
                        .child(div().flex_1())
                        .child(
                            div()
                                .text_color(colors::text_secondary())
                                .child(t!("filter_view_inspect")),
                        )
                        .child(div().text_color(colors::text_secondary()).child(sign_key())),
                )
                .child(row().children(panels))
                .child(
                    div()
                        .text_color(colors::text_secondary())
                        .child(report.locked_settings),
                )
        }
        Err(reason) => content.child(div().p_2().text_color(colors::warning()).child(reason)),
    };
    div()
        .id("filter-detail")
        .size_full()
        .overflow_scroll()
        .child(content)
        .into_any_element()
}
