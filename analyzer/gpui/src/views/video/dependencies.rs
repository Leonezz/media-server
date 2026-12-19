//! Inspect the locked sample or follow native inputs without moving the primary
//! decoder cursor. A completed graph stays readable during deeper replays.

use analyzer_app::{DependencyGroup, DependencyReport, project_dependencies};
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
            .tooltip("在该分量的编码坐标中，以锁定点为中心查看方形区域");
        region = region.child(request(button, Limits { side, ..limits }));
    }
    let mut depth = control_group();
    for (n, label) in ["直接输入", "1 层", "2 层", "3 层"].into_iter().enumerate() {
        let tip = if n == 0 {
            "显示选中区域直接读取的输入".to_owned()
        } else {
            format!(
                "继续追踪上游采样，最多测量 {} 个采样点或读取 {} KiB 数据",
                limits.probes,
                limits.bytes / 1024
            )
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
        .child(
            div()
                .text_color(colors::warning())
                .child(format!("可见 Y ({}, {})", view.point.0, view.point.1)),
        );
    if state.graph.as_ref().is_some_and(|g| g.focused) {
        let engine = engine.clone();
        toolbar = toolbar
            .child(
                action("dependency-return")
                    .outline()
                    .label("返回区域结果")
                    .tooltip("回到原始采样点和扫描结果，不重复解码")
                    .disabled(pending.is_some())
                    .on_click(move |_, _, cx| {
                        engine.update(cx, |store, cx| store.restore_dependencies(cx));
                    }),
            )
            .child("单条路径 · 最多 3 层");
    } else {
        toolbar = toolbar
            .child("区域")
            .child(region)
            .child("追踪深度")
            .child(depth);
    }
    toolbar = toolbar.child(div().flex_1());
    if pending.is_some() {
        toolbar = toolbar.child(
            action("stop-dependencies")
                .outline()
                .label(if stopping {
                    "正在停止…"
                } else {
                    "停止重放"
                })
                .disabled(stopping)
                .tooltip("停止后保留上一次的结果")
                .on_click(move |_, _, cx| {
                    engine.update(cx, |store, cx| store.stop_dependencies(cx))
                }),
        );
    } else {
        let export = action("export-dependencies")
            .outline()
            .label("导出 JSON")
            .disabled(state.graph.is_none())
            .tooltip("保存实际读取、帧编号、坐标和追踪上限")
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
                                        .tooltip("检查这个采样点的上游输入")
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
                .child(div().w(px(144.)).flex_none().child("输入坐标"))
                .child(div().w(px(54.)).child("数值"))
                .child(div().flex_1().child("用途 / 权重"))
                .child(div().w(px(104.)).child("来源")),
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
                .label("追踪输入")
                .tooltip(format!(
                    "{} · 仅重放 {} 的输入，保留原结果",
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
                .child("正在重放输入，当前显示上次的结果。"),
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
                .child("原始采样 · 没有预测或滤波输入"),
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
            "选择其他输入可切换路径。两个坐标之间的箭头表示边界延拓。"
        } else {
            "「追踪输入」沿单条路径展开。调整追踪深度会应用到整个区域。读取输入后，输出值也可能不变。"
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
