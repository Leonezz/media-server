//! Inspect the locked sample or follow native inputs without moving the primary
//! decoder cursor. A completed graph stays readable during deeper replays.

use analyzer_app::{DependencyGroup, DependencyReport, project_dependencies, tr};
use analyzer_core::dependencies::Limits;
use gpui::{
    AnyElement, Div, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement as _, Styled, assets::IconName, div, prelude::FluentBuilder, px,
};
use gpui_kit::component::{Disableable as _, button::Button, tooltip::Tooltip};

use super::matrix::component_picker;
use crate::{
    components::{action, choice, control_group, toggle, tool},
    design::{colors, metrics},
    stores::{AppServices, engine_store::PredictionView},
};

fn row() -> Div {
    div().w_full().flex_none().flex().items_center().gap_2()
}

fn controls(services: &AppServices, view: &PredictionView) -> Div {
    let state = &view.dependencies;
    let pending = state.pending();
    let stopping = state.stopping();
    let limits = pending
        .filter(|_| !stopping)
        .or_else(|| state.graph.as_ref().map(|g| g.limits))
        .unwrap_or_default();
    let request = |button: Button, next: Limits| {
        let engine = services.engine.clone();
        button
            .disabled(!state.can_replay())
            .on_click(move |_, _, cx| {
                if limits != next {
                    engine.update(cx, |store, cx| store.follow_dependencies(next, cx));
                }
            })
    };
    let mut region = control_group();
    for side in [1, 2, 4] {
        let button = choice(("dependency-side", side as usize), limits.side == side)
            .label(format!("{side}×{side}"))
            .tooltip(tr!(trace_region));
        region = region.child(request(button, Limits { side, ..limits }));
    }
    let mut depth = control_group();
    for (n, label) in [
        tr!(dep_direct),
        tr!(dep_one_layer),
        tr!(trace_two),
        tr!(trace_three),
    ]
    .into_iter()
    .enumerate()
    {
        let tip = if n == 0 {
            tr!(trace_direct).to_owned()
        } else {
            tr!(trace_limit, limits.probes, limits.bytes / 1024)
        };
        let button = choice(("dependency-depth", n), usize::from(limits.depth) == n)
            .label(label)
            .tooltip(tip);
        depth = depth.child(request(
            button,
            Limits {
                depth: n as u8,
                ..limits
            },
        ));
    }
    let engine = services.engine.clone();
    let mut toolbar = row()
        .flex_wrap()
        .px_2()
        .py_1()
        .bg(colors::bg_panel())
        .border_b_1()
        .border_color(colors::border())
        .text_color(colors::text_secondary())
        .child(component_picker(services, view.selection))
        .child(div().text_color(colors::warning()).child(tr!(
            trace_visible,
            view.point.0,
            view.point.1
        )));
    if state.graph.as_ref().is_some_and(|g| g.focused) {
        let engine = engine.clone();
        toolbar = toolbar
            .child(
                action("dependency-return")
                    .outline()
                    .label(tr!(trace_back))
                    .tooltip(tr!(trace_back_hint))
                    .disabled(pending.is_some())
                    .on_click(move |_, _, cx| {
                        engine.update(cx, |store, cx| store.restore_dependencies(cx));
                    }),
            )
            .child(tr!(trace_single));
    } else {
        toolbar = toolbar
            .child(tr!(dep_region))
            .child(region)
            .child(tr!(trace_depth))
            .child(depth);
    }
    toolbar = toolbar.child(div().flex_1());
    if pending.is_some() {
        toolbar = toolbar.child(
            action("stop-dependencies")
                .outline()
                .label(if stopping {
                    tr!(stopping)
                } else {
                    tr!(trace_stop)
                })
                .disabled(stopping)
                .tooltip(tr!(trace_stop_hint))
                .on_click(move |_, _, cx| {
                    engine.update(cx, |store, cx| store.stop_dependencies(cx))
                }),
        );
    } else {
        let export = action("export-dependencies")
            .outline()
            .label(tr!(trace_export))
            .disabled(state.graph.is_none())
            .tooltip(tr!(trace_export_hint))
            .on_click(move |_, _, cx| engine.update(cx, |store, cx| store.export_dependencies(cx)));
        toolbar = toolbar.child(export);
    }
    toolbar
}

fn navigation(
    services: &AppServices,
    report: &DependencyReport,
    selected: usize,
) -> impl IntoElement {
    div()
        .w(px(191.) * crate::design::current().text_size.factor())
        .flex_none()
        .h_full()
        .flex()
        .flex_col()
        .border_r_1()
        .border_color(colors::border())
        .bg(colors::bg_panel())
        .child(
            row()
                .px_2()
                .py_1()
                .text_color(colors::text_secondary())
                .child(report.summary.clone()),
        )
        .child(
            div()
                .id("dependency-nodes")
                .w_full()
                .flex_1()
                .min_h_0()
                .overflow_y_scroll()
                .children(
                    report
                        .nodes
                        .iter()
                        .enumerate()
                        .map(|(i, (location, stage))| {
                            let engine = services.engine.clone();
                            div()
                                .w_full()
                                .py_1()
                                .px_2()
                                .border_l_2()
                                .border_color(if i == selected {
                                    colors::field()
                                } else {
                                    colors::bg_panel()
                                })
                                .when(i == selected, |el| el.bg(colors::field_dim()))
                                .child(
                                    toggle(tool(("dependency-node", i)), i == selected)
                                        .label(location.clone())
                                        .tooltip(tr!(trace_upstream))
                                        .on_click(move |_, _, cx| {
                                            engine.update(cx, |store, cx| {
                                                store.select_dependency(i, cx)
                                            })
                                        }),
                                )
                                .child(
                                    div()
                                        .pl_1()
                                        .text_color(colors::text_secondary())
                                        .child(stage.clone()),
                                )
                        }),
                ),
        )
}

fn group(services: &AppServices, group: DependencyGroup, index: usize, pending: bool) -> Div {
    let header = row()
        .flex_wrap()
        .px_2()
        .py_1()
        .bg(colors::bg_elevated())
        .child(div().text_color(colors::config()).child(group.title))
        .child(
            div()
                .text_color(colors::text_secondary())
                .child(group.detail),
        );
    let mut content = div()
        .w_full()
        .flex_none()
        .flex()
        .flex_col()
        .rounded_md()
        .border_1()
        .border_color(colors::border())
        .overflow_hidden()
        .child(header);
    if !group.rows.is_empty() {
        content = content.child(
            row()
                .px_2()
                .py_1()
                .text_color(colors::text_secondary())
                .child(div().w(px(144.)).flex_none().child(tr!(trace_coordinates)))
                .child(div().w(px(54.)).child(tr!(trace_value)))
                .child(div().flex_1().child(tr!(trace_usage)))
                .child(div().w(px(104.)).child(tr!(stage_source))),
        );
    }
    content.children(group.rows.into_iter().enumerate().map(|(i, read)| {
        let link = if let Some(target) = read.target {
            let engine = services.engine.clone();
            action(("dependency-input", index * 256 + i))
                .outline()
                .label(read.status)
                .icon(IconName::ChevronRight)
                .on_click(move |_, _, cx| {
                    engine.update(cx, |store, cx| store.select_dependency(target, cx))
                })
                .into_any_element()
        } else if let Some(input) = read.follow {
            let engine = services.engine.clone();
            action(("dependency-follow", index * 256 + i))
                .outline()
                .label(tr!(trace_inputs))
                .tooltip(tr!(trace_replay, read.status, read.position))
                .disabled(pending)
                .on_click(move |_, _, cx| {
                    engine.update(cx, |store, cx| store.follow_input(input, cx))
                })
                .into_any_element()
        } else {
            div()
                .text_color(colors::text_secondary())
                .child(read.status)
                .into_any_element()
        };
        let position = read.position.clone();
        row()
            .px_2()
            .min_h(metrics().row)
            .when(i % 2 == 0, |el| el.bg(colors::bg_panel()))
            .child(
                div()
                    .id(("coded-position", index * 256 + i))
                    .w(px(144.))
                    .flex_none()
                    .truncate()
                    .tooltip(move |window, cx| Tooltip::new(position.clone()).build(window, cx))
                    .when(read.extended, |el| el.text_color(colors::warning()))
                    .child(read.position),
            )
            .child(
                div()
                    .w(px(54.))
                    .flex_none()
                    .text_color(colors::config())
                    .child(read.value.to_string()),
            )
            .child(div().flex_1().child(read.role))
            .child(div().w(px(104.)).flex_none().child(link))
    }))
}

fn details(
    services: &AppServices,
    view: &PredictionView,
    report: DependencyReport,
) -> impl IntoElement {
    let state = &view.dependencies;
    let selected = state.selected;
    let mut panel = div()
        .id(("dependency-details", selected))
        .flex_1()
        .min_w_0()
        .h_full()
        .overflow_y_scroll()
        .flex()
        .flex_col()
        .gap_2()
        .p_2()
        .child(
            row()
                .flex_wrap()
                .child(div().text_color(colors::warning()).child(report.title))
                .child(div().text_color(colors::text_primary()).child(report.path)),
        );
    if state.pending().is_some() && !state.stopping() {
        panel = panel.child(
            div()
                .text_color(colors::config())
                .child(tr!(trace_replaying)),
        );
    }
    for notice in report
        .notices
        .into_iter()
        .chain(state.error.as_ref().map(ToString::to_string))
    {
        panel = panel.child(div().text_color(colors::warning()).child(notice));
    }
    if report.groups.is_empty()
        && state.graph.as_ref().is_some_and(|graph| {
            let node = &graph.nodes[selected];
            node.issue.is_none() && node.predictor.is_none()
        })
    {
        panel = panel.child(
            div()
                .text_color(colors::text_secondary())
                .child(tr!(trace_raw)),
        );
    }
    panel.children(
        report
            .groups
            .into_iter()
            .enumerate()
            .map(|(i, g)| group(services, g, i, state.pending().is_some())),
    )
}

pub(super) fn render(services: &AppServices, view: &PredictionView) -> AnyElement {
    let state = &view.dependencies;
    let mut body = div()
        .w_full()
        .h_full()
        .min_w(px(660.) * crate::design::current().text_size.factor())
        .min_h(px(178.))
        .flex()
        .flex_col()
        .text_size(metrics().small)
        .child(controls(services, view));
    if let Some(report) = state
        .graph
        .as_ref()
        .and_then(|graph| project_dependencies(graph, state.selected))
    {
        let list = navigation(services, &report, state.selected);
        let hint = if state.graph.as_ref().is_some_and(|g| g.focused) {
            tr!(trace_switch)
        } else {
            tr!(trace_help)
        };
        let main = div()
            .w_full()
            .flex_1()
            .min_h_0()
            .flex()
            .child(list)
            .child(details(services, view, report));
        body = body.child(main).child(
            row()
                .px_2()
                .py_1()
                .border_t_1()
                .border_color(colors::border())
                .text_color(colors::text_secondary())
                .child(hint),
        );
    } else {
        body = body.child(
            div()
                .p_2()
                .text_color(colors::text_secondary())
                .child(state.empty_message()),
        );
    }
    div()
        .id("dependency-view")
        .size_full()
        .overflow_scroll()
        .child(body)
        .into_any_element()
}
