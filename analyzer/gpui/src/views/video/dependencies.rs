//! Inspect the locked sample or follow native inputs without moving the primary
//! decoder cursor. A completed graph stays readable during deeper replays.

use analyzer_app::{DependencyGroup, DependencyReport, project_dependencies};
use analyzer_playback::dependencies::{DependencyGraph, InputKind, Limits, Link};
use gpui::{
    AnyElement, Div, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement as _, Styled, assets::IconName, div, prelude::FluentBuilder, px,
};
use gpui_kit::component::{
    Disableable as _, button::Button, scroll::ScrollableElement as _, tooltip::Tooltip,
};
use rust_i18n::t;

use crate::{
    components::{action, choice, control_group, data::action_row, heading, icon_button},
    design::{colors, layout::InspectorLayout, metrics},
    stores::{AppServices, engine_store::PredictionView},
    widgets::inspector::{note, stack},
};

fn row() -> Div {
    div()
        .w_full()
        .flex_none()
        .flex()
        .flex_wrap()
        .items_center()
        .gap_x_2()
        .gap_y_1()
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
    let mut depth = control_group().max_w_full().flex_wrap();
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
        .text_color(colors::text_secondary());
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
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .max_w_full()
                    .child(t!("dep_region"))
                    .child(region),
            )
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .max_w_full()
                    .child(t!("trace_depth"))
                    .child(depth),
            );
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
    graph: &DependencyGraph,
    report: &DependencyReport,
    selected: usize,
) -> Div {
    let header = note(report.summary.clone()).py_1().px_2();
    if report.nodes.len() <= 1 {
        return header;
    }
    let mut nodes = div()
        .id("dependency-nodes")
        .w_full()
        .max_h(metrics().row * 8.);
    for (i, (location, stage)) in report.nodes.iter().enumerate() {
        let engine = services.engine.clone();
        let node = &graph.nodes[i];
        // A region can have several roots. Connect adjacent cards only on
        // a verified replay path, never because two rows happen to be near.
        let connected = graph.focused
            && i > 0
            && graph.nodes[i - 1]
                .operations
                .iter()
                .flat_map(|op| &op.edges)
                .any(|edge| edge.link == Link::Node(i));
        let active = i == selected;
        let ink = if active {
            colors::accent()
        } else {
            colors::text_secondary()
        };
        nodes = nodes.child(
            action_row(
                ("dependency-node", i),
                format!("{location} · {stage} · {}", node.value),
            )
            .py_1()
            .when(active, |el| el.bg(colors::accent_dim()))
            .child(heading(if connected { "↓" } else { "•" }).text_color(ink))
            .child(
                stack()
                    .flex_1()
                    .gap_0()
                    .child(heading(location.clone()).text_color(ink))
                    .child(note(stage.clone())),
            )
            .child(heading(node.value.to_string()))
            .on_click(move |_, _, cx| engine.update(cx, |s, cx| s.select_dependency(i, cx))),
        );
    }
    stack()
        .gap_1()
        .child(header)
        .child(nodes.overflow_y_scrollbar())
}

fn group(services: &AppServices, group: DependencyGroup, index: usize, pending: bool) -> Div {
    let header = div()
        .w_full()
        .flex()
        .flex_col()
        .px_2()
        .py_1()
        .bg(colors::bg_elevated())
        .child(
            div()
                .max_w_full()
                .text_color(colors::config())
                .child(group.title),
        )
        .child(
            div()
                .min_w_0()
                .max_w_full()
                .text_color(colors::text_secondary())
                .child(group.detail),
        );
    let content = div()
        .w_full()
        .flex_none()
        .flex()
        .flex_col()
        .rounded_md()
        .border_1()
        .border_color(colors::border())
        .overflow_hidden()
        .child(header);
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
            icon_button(
                ("dependency-follow", index * 256 + i),
                IconName::ArrowUpRight,
                format!("{} · {}", t!("trace_inputs"), read.position),
            )
            .tooltip(t!("trace_replay", title = read.status, target = read.position).into_owned())
            .disabled(pending)
            .on_click(move |_, _, cx| engine.update(cx, |store, cx| store.follow_input(input, cx)))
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
                    .flex_1()
                    .flex_basis(px(76.))
                    .min_w_0()
                    .truncate()
                    .tooltip(move |window, cx| Tooltip::new(position.clone()).build(window, cx))
                    .when(read.extended, |el| el.text_color(colors::warning()))
                    .child(read.position),
            )
            .child(
                div()
                    .min_w(px(32.))
                    .flex_none()
                    .text_color(colors::config())
                    .child(read.value.to_string()),
            )
            .child(
                div()
                    .flex_1()
                    .flex_basis(px(65.))
                    .min_w_0()
                    .child(read.role),
            )
            .child(link)
    }))
}

fn details(
    services: &AppServices,
    view: &PredictionView,
    report: DependencyReport,
    graph: &DependencyGraph,
    layout: InspectorLayout,
) -> impl IntoElement {
    let state = &view.dependencies;
    let selected = state.selected;
    let mut panel = div()
        .w_full()
        .flex_none()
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
    let node = &graph.nodes[selected];
    for op in &node.operations {
        if let InputKind::Intra { block, .. } = op.kind {
            panel = panel.children(super::prediction::neighbors(
                block,
                node.address.at,
                op.edges.iter().map(|edge| edge.read),
                node.predictor.map(i32::from),
                layout.content,
            ));
        }
    }
    let groups = report.groups;
    let columns = layout.columns(310., groups.len());
    panel.child(
        div()
            .w_full()
            .grid()
            .grid_cols(columns)
            .items_start()
            .gap_2()
            .children(
                groups
                    .into_iter()
                    .enumerate()
                    .map(|(i, g)| group(services, g, i, state.pending().is_some())),
            ),
    )
}

pub(super) fn render(
    services: &AppServices,
    view: &PredictionView,
    layout: InspectorLayout,
) -> AnyElement {
    let state = &view.dependencies;
    let mut body = div()
        .w_full()
        .flex_none()
        .flex()
        .flex_col()
        .text_size(metrics().small)
        .child(controls(services, view));
    if let Some(graph) = state.graph.as_ref()
        && let Some(report) = project_dependencies(graph, state.selected)
    {
        let list = navigation(services, graph, &report, state.selected);
        let hint = if state.graph.as_ref().is_some_and(|g| g.focused) {
            t!("trace_switch")
        } else {
            t!("trace_help")
        };
        let split = report.nodes.len() > 1 && layout.content >= 620.;
        let main = div()
            .w_full()
            .flex_none()
            .flex()
            .when(!split, |el| el.flex_col())
            .child(
                div()
                    .flex_none()
                    .when(split, |el| {
                        el.w(px(230.)).border_r_1().border_color(colors::border())
                    })
                    .child(list),
            )
            .child(div().flex_1().min_w_0().child(details(
                services,
                view,
                report,
                graph,
                InspectorLayout {
                    content: layout.content - if split { 246. } else { 16. },
                },
            )));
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
    body.into_any_element()
}
