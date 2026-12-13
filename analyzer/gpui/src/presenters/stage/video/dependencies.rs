//! Inspect the locked sample or follow native inputs without moving the primary
//! decoder cursor. A completed graph stays readable during deeper replays.

use analyzer_app::{DependencyGroup, DependencyReport, project_dependencies};
use analyzer_core::dependencies::Limits;
use gpui::{
    AnyElement, Div, InteractiveElement, IntoElement, ParentElement,
    StatefulInteractiveElement as _, Styled, assets::IconName, div, prelude::FluentBuilder, px,
};
use gpui_kit::component::{
    Disableable as _, Selectable as _, Sizable as _,
    button::{Button, ButtonGroup, ButtonVariants as _},
    tooltip::Tooltip,
};

use super::matrix::component_picker;
use crate::{
    stores::{AppServices, engine_store::PredictionView},
    theme::colors,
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
    let choice = |button: Button, next: Limits| {
        let engine = services.engine.clone();
        let button = button
            .selected(limits == next)
            .disabled(!state.can_replay())
            .on_click(move |_, _, cx| {
                if limits != next {
                    engine.update(cx, |store, cx| store.follow_dependencies(next, cx));
                }
            });
        if next == limits {
            button.primary()
        } else {
            button.outline()
        }
    };
    let mut region = ButtonGroup::new("dependency-area").xsmall();
    for side in [1, 2, 4] {
        let button = Button::new(("dependency-side", side as usize))
            .label(format!("{side}×{side}"))
            .tooltip("Inspect a square around the locked sample on this component's coded grid");
        region = region.child(choice(button, Limits { side, ..limits }));
    }
    let mut depth = ButtonGroup::new("dependency-depth").xsmall();
    for (n, label) in ["Direct", "1 hop", "2 hops", "3 hops"]
        .into_iter()
        .enumerate()
    {
        let tip = if n == 0 {
            "Show the inputs read by the selected region".to_owned()
        } else {
            format!(
                "Replay upstream inputs. Stop after {} sample probes or {} KiB of exported data",
                limits.probes,
                limits.bytes / 1024
            )
        };
        let button = Button::new(("dependency-depth", n))
            .label(label)
            .tooltip(tip);
        depth = depth.child(choice(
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
        .child(
            div()
                .text_color(colors::warn_amber())
                .child(format!("Visible Y ({}, {})", view.point.0, view.point.1)),
        );
    if state.graph.as_ref().is_some_and(|g| g.focused) {
        let engine = engine.clone();
        toolbar = toolbar
            .child(
                Button::new("dependency-return")
                    .xsmall()
                    .outline()
                    .label("Back to results")
                    .tooltip("Return to the original sample and scan without replaying")
                    .disabled(pending.is_some())
                    .on_click(move |_, _, cx| {
                        engine.update(cx, |store, cx| store.restore_dependencies(cx));
                    }),
            )
            .child("Single path · Up to 3 hops");
    } else {
        toolbar = toolbar
            .child("Area")
            .child(region)
            .child("Follow")
            .child(depth);
    }
    toolbar = toolbar.child(div().flex_1());
    if pending.is_some() {
        toolbar = toolbar.child(
            Button::new("stop-dependencies")
                .xsmall()
                .outline()
                .label(if stopping {
                    "Stopping…"
                } else {
                    "Stop replay"
                })
                .disabled(stopping)
                .tooltip("Keep the previous graph")
                .on_click(move |_, _, cx| {
                    engine.update(cx, |store, cx| store.stop_dependencies(cx))
                }),
        );
    } else {
        let export = Button::new("export-dependencies")
            .xsmall()
            .outline()
            .label("Export JSON")
            .disabled(state.graph.is_none())
            .tooltip(
                "Save this graph with native reads, frame IDs, coordinates and traversal limits",
            )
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
        .w(px(191.))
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
                                    colors::accent_blue()
                                } else {
                                    colors::bg_panel()
                                })
                                .when(i == selected, |el| el.bg(colors::accent_blue_dim()))
                                .child(
                                    Button::new(("dependency-node", i))
                                        .xsmall()
                                        .ghost()
                                        .selected(i == selected)
                                        .label(location.clone())
                                        .tooltip("Inspect this sample's upstream inputs")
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
        .child(div().text_color(colors::config_cyan()).child(group.title))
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
                .child(div().w(px(144.)).flex_none().child("Coded input"))
                .child(div().w(px(54.)).child("Value"))
                .child(div().flex_1().child("Role / weights"))
                .child(div().w(px(104.)).child("Source")),
        );
    }
    content.children(group.rows.into_iter().enumerate().map(|(i, read)| {
        let link = if let Some(target) = read.target {
            let engine = services.engine.clone();
            Button::new(("dependency-input", index * 256 + i))
                .xsmall()
                .outline()
                .label(read.status)
                .icon(IconName::ChevronRight)
                .on_click(move |_, _, cx| {
                    engine.update(cx, |store, cx| store.select_dependency(target, cx))
                })
                .into_any_element()
        } else if let Some(input) = read.follow {
            let engine = services.engine.clone();
            Button::new(("dependency-follow", index * 256 + i))
                .xsmall()
                .outline()
                .label("Trace input")
                .tooltip(format!(
                    "{} · Replay only the input at {} and keep the original results",
                    read.status, read.position
                ))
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
            .min_h(px(24.))
            .when(i % 2 == 0, |el| el.bg(colors::bg_panel()))
            .child(
                div()
                    .id(("coded-position", index * 256 + i))
                    .w(px(144.))
                    .flex_none()
                    .truncate()
                    .tooltip(move |window, cx| Tooltip::new(position.clone()).build(window, cx))
                    .when(read.extended, |el| el.text_color(colors::warn_amber()))
                    .child(read.position),
            )
            .child(
                div()
                    .w(px(54.))
                    .flex_none()
                    .text_color(colors::config_cyan())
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
                .child(div().text_color(colors::warn_amber()).child(report.title))
                .child(div().text_color(colors::text_primary()).child(report.path)),
        );
    if state.pending().is_some() && !state.stopping() {
        panel = panel.child(
            div()
                .text_color(colors::config_cyan())
                .child("Replaying inputs… Showing the previous graph."),
        );
    }
    for notice in report.notices.into_iter().chain(state.error.clone()) {
        panel = panel.child(div().text_color(colors::warn_amber()).child(notice));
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
                .child("Raw sample · No prediction or filter inputs"),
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
        .min_w(px(660.))
        .min_h(px(178.))
        .flex()
        .flex_col()
        .text_xs()
        .child(controls(services, view));
    if let Some(report) = state
        .graph
        .as_ref()
        .and_then(|graph| project_dependencies(graph, state.selected))
    {
        let list = navigation(services, &report, state.selected);
        let hint = if state.graph.as_ref().is_some_and(|g| g.focused) {
            "Trace another input to change the path. An arrow between coordinates shows edge extension."
        } else {
            "Trace input follows one row. Follow expands the area. A read can leave the output unchanged."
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
                .child(state.empty_message().to_owned()),
        );
    }
    div()
        .id("dependency-view")
        .size_full()
        .overflow_scroll()
        .child(body)
        .into_any_element()
}
