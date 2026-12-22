//! Inspect the locked sample or follow native inputs without moving the primary
//! decoder cursor. A completed graph stays readable during deeper replays.

use analyzer_app::{DependencyGroup, DependencyReport, project_dependencies};
use analyzer_playback::dependencies::Limits;
use gpui::{
    AnyElement, Div, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement as _, Styled, assets::IconName, div, prelude::FluentBuilder, px,
};
use gpui_kit::component::{Disableable as _, button::Button, tooltip::Tooltip};
use rust_i18n::t;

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
            .tooltip(t!("trace_region"));
        region = region.child(request(button, Limits { side, ..limits }));
    }
    let mut depth = control_group();
    for (n, label) in [
        t!("dep_direct"),
        t!("dep_one_layer"),
        t!("trace_two"),
        t!("trace_three"),
    ]
    .into_iter()
    .enumerate()
    {
        let tip = if n == 0 {
            t!("trace_direct").into_owned()
        } else {
            t!(
                "trace_limit",
                samples = limits.probes,
                kib = limits.bytes / 1024
            )
            .into_owned()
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
        .when_some(
            view.result.as_ref().and_then(|r| r.as_ref().ok()),
            |row, trace| {
                row.child(component_picker(
                    services,
                    view.selection,
                    trace.reconstruction.layout,
                ))
            },
        )
        .child(
            div()
                .text_color(colors::warning())
                .child(t!("trace_visible", x = view.point.0, y = view.point.1).into_owned()),
        );
    if state.graph.as_ref().is_some_and(|g| g.focused) {
        let engine = engine.clone();
        toolbar = toolbar
            .child(
                action("dependency-return")
                    .outline()
                    .label(t!("trace_back"))
                    .tooltip(t!("trace_back_hint"))
                    .disabled(pending.is_some())
                    .on_click(move |_, _, cx| {
                        engine.update(cx, |store, cx| store.restore_dependencies(cx));
                    }),
            )
            .child(t!("trace_single"));
    } else {
        toolbar = toolbar
            .child(t!("dep_region"))
            .child(region)
            .child(t!("trace_depth"))
            .child(depth);
    }
    toolbar = toolbar.child(div().flex_1());
    if pending.is_some() {
        toolbar = toolbar.child(
            action("stop-dependencies")
                .outline()
                .label(if stopping {
                    t!("stopping")
                } else {
                    t!("trace_stop")
                })
                .disabled(stopping)
                .tooltip(t!("trace_stop_hint"))
                .on_click(move |_, _, cx| {
                    engine.update(cx, |store, cx| store.stop_dependencies(cx))
                }),
        );
    } else {
        let export = action("export-dependencies")
            .outline()
            .label(t!("trace_export"))
            .disabled(state.graph.is_none())
            .tooltip(t!("trace_export_hint"))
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
                                        .tooltip(t!("trace_upstream"))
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
                .child(div().w(px(144.)).flex_none().child(t!("trace_coordinates")))
                .child(div().w(px(54.)).child(t!("trace_value")))
                .child(div().flex_1().child(t!("trace_usage")))
                .child(div().w(px(104.)).child(t!("stage_source"))),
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
                .label(t!("trace_inputs"))
                .tooltip(
                    t!("trace_replay", title = read.status, target = read.position).into_owned(),
                )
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
                .child(t!("trace_replaying")),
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
                .child(t!("trace_raw")),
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
            t!("trace_switch")
        } else {
            t!("trace_help")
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
