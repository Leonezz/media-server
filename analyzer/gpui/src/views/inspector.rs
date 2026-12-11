use std::collections::{HashMap, HashSet};

use analyzer_core::{DiagnosticSeverity, InspectView};
use gpui::{
    Context, InteractiveElement, IntoElement, ParentElement, StatefulInteractiveElement, Styled,
    Window, div, prelude::FluentBuilder, px,
};
use wire_codec::{BitPos, BitSpan, FieldRole, NodeId, NodeStatus, SyntaxNode, SyntaxTree};

use crate::{
    state::{InspectorTab, SessionTab},
    theme::colors,
    views::workbench::AnalyzerWorkbench,
};

pub fn render_inspector_zone(
    tab: &SessionTab,
    width: f32,
    _window: &mut Window,
    cx: &mut Context<AnalyzerWorkbench>,
) -> impl IntoElement + use<> {
    let active_tab = tab.inspector_tab;
    let issue_count = tab.session.diagnostics.len();

    div()
        .w(px(width))
        .min_w(px(320.))
        .h_full()
        .bg(colors::bg_panel())
        .border_l_1()
        .border_color(colors::border())
        .flex()
        .flex_col()
        // Header tabs: Syntax & Hex | Stream Doctor Problems
        .child(
            div()
                .h(px(34.))
                .px_2()
                .border_b_1()
                .border_color(colors::border())
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1()
                        .child(insp_tab_btn(
                            "Syntax & Hex",
                            active_tab == InspectorTab::SyntaxHex,
                            InspectorTab::SyntaxHex,
                            cx,
                        ))
                        .child(insp_tab_btn(
                            &format!("Problems ({issue_count})"),
                            active_tab == InspectorTab::Problems,
                            InspectorTab::Problems,
                            cx,
                        )),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(colors::text_muted())
                        .child("ZONE 4 · INSPECTOR"),
                ),
        )
        .child(match active_tab {
            InspectorTab::SyntaxHex => render_syntax_and_hex(tab, cx).into_any_element(),
            InspectorTab::Problems => render_problems_tab(tab, cx).into_any_element(),
        })
}

fn insp_tab_btn(
    label: &str,
    active: bool,
    target: InspectorTab,
    cx: &mut Context<AnalyzerWorkbench>,
) -> impl IntoElement {
    div()
        .id(("insp-tab", target as u8 as usize))
        .px_2()
        .py(px(3.))
        .rounded_sm()
        .text_xs()
        .cursor_pointer()
        .bg(if active {
            colors::bg_elevated()
        } else {
            colors::bg_panel()
        })
        .text_color(if active {
            colors::text_primary()
        } else {
            colors::text_muted()
        })
        .on_click(cx.listener(move |this, _ev, _window, cx| {
            this.active_tab_mut().inspector_tab = target;
            cx.notify();
        }))
        .child(label.to_owned())
}

fn render_syntax_and_hex(
    tab: &SessionTab,
    cx: &mut Context<AnalyzerWorkbench>,
) -> impl IntoElement {
    div()
        .flex_1()
        .min_h_0()
        .w_full()
        .flex()
        .flex_col()
        // 1. Lineage Breadcrumb buffer switcher
        .child(render_breadcrumb_bar(tab, cx))
        // 2. Sticky Watch bar
        .child(render_sticky_watch(tab, cx))
        // 3. Syntax Tree + Hex/Bit Magnifier split
        .child(match &tab.inspect_view {
            Some(view) => render_inspect_body(tab, view, cx).into_any_element(),
            None => div()
                .flex_1()
                .p_4()
                .text_xs()
                .text_color(colors::text_muted())
                .child(
                    tab.inspect_error
                        .clone()
                        .unwrap_or_else(|| "No inspectable wire layer selected.".to_owned()),
                )
                .into_any_element(),
        })
}

fn render_breadcrumb_bar(
    tab: &SessionTab,
    cx: &mut Context<AnalyzerWorkbench>,
) -> impl IntoElement {
    div()
        .w_full()
        .px_2()
        .py(px(6.))
        .bg(colors::bg_surface())
        .border_b_1()
        .border_color(colors::border())
        .flex()
        .items_center()
        .flex_wrap()
        .gap_1()
        .child(
            div()
                .text_xs()
                .text_color(colors::text_muted())
                .child("Lineage:"),
        )
        .children(
            tab.breadcrumb
                .layers
                .iter()
                .enumerate()
                .map(|(idx, layer)| {
                    let active = idx == tab.active_layer_idx;
                    div()
                        .id(("crumb", idx))
                        .px_2()
                        .py(px(2.))
                        .rounded_sm()
                        .text_xs()
                        .cursor_pointer()
                        .bg(if active {
                            colors::accent_blue_dim()
                        } else {
                            colors::bg_elevated()
                        })
                        .border_1()
                        .border_color(if active {
                            colors::accent_blue()
                        } else {
                            colors::border()
                        })
                        .text_color(if active {
                            colors::text_primary()
                        } else {
                            colors::text_secondary()
                        })
                        .on_click(cx.listener(move |this, _ev, _window, cx| {
                            this.active_tab_mut().select_layer(idx);
                            cx.notify();
                        }))
                        .child(format!("[{}] {}", layer.badge, layer.label))
                }),
        )
}

fn render_sticky_watch(tab: &SessionTab, cx: &mut Context<AnalyzerWorkbench>) -> impl IntoElement {
    let view_opt = tab.inspect_view.as_ref();
    div()
        .w_full()
        .px_2()
        .py(px(5.))
        .bg(colors::bg_panel())
        .border_b_1()
        .border_color(colors::border())
        .flex()
        .items_center()
        .flex_wrap()
        .gap_1()
        .child(
            div()
                .text_xs()
                .text_color(colors::text_muted())
                .child("Watch:"),
        )
        .children(tab.watched_fields.iter().enumerate().map(|(idx, path)| {
            let val = view_opt
                .and_then(|v| v.tree.find_by_path(path))
                .map(|n| n.formatted_value())
                .unwrap_or_else(|| "—".to_owned());
            let path_clone = path.clone();
            div()
                .id(("watch-chip", idx))
                .px_2()
                .py(px(1.))
                .rounded_sm()
                .bg(colors::bg_surface())
                .border_1()
                .border_color(colors::border())
                .text_xs()
                .cursor_pointer()
                .on_click(cx.listener(move |this, _ev, _window, cx| {
                    this.active_tab_mut().toggle_watch_path(path_clone.clone());
                    cx.notify();
                }))
                .child(format!("{path}={val} ×"))
        }))
}

fn render_inspect_body(
    tab: &SessionTab,
    view: &InspectView,
    cx: &mut Context<AnalyzerWorkbench>,
) -> impl IntoElement {
    let visible_nodes = compute_visible_nodes(&view.tree, &tab.collapsed_nodes);
    let selected_node = tab
        .selected_node_id
        .and_then(|id| view.tree.get(id))
        .or_else(|| view.tree.root());
    let highlight_span = selected_node.map(|n| n.span);
    let ebsp_set: HashSet<u32> = view.tree.ebsp_escapes.iter().copied().collect();

    let children_map = count_children_map(&view.tree);

    div()
        .flex_1()
        .min_h_0()
        .w_full()
        .flex()
        .flex_col()
        // Optional parse error banner (partial tree still shown below!)
        .when_some(view.error_message.clone(), |el, err| {
            el.child(
                div()
                    .w_full()
                    .px_2()
                    .py_1()
                    .bg(colors::error_crimson_dim())
                    .border_b_1()
                    .border_color(colors::error_crimson())
                    .text_xs()
                    .text_color(colors::error_crimson())
                    .child(format!("Partial Inspect Error: {err}")),
            )
        })
        // Top half: SyntaxTree list
        .child(
            div()
                .id("syntax-tree-scroll")
                .flex_1()
                .min_h(px(140.))
                .w_full()
                .overflow_y_scroll()
                .p_2()
                .flex()
                .flex_col()
                .gap(px(2.))
                .children(visible_nodes.into_iter().map(|node| {
                    let is_selected = tab.selected_node_id == Some(node.id);
                    let has_children = children_map.get(&node.id).copied().unwrap_or(0) > 0;
                    let is_collapsed = tab.collapsed_nodes.contains(&node.id);
                    let full_path = view.tree.node_path(node.id);
                    let is_pinned = tab.watched_fields.iter().any(|w| w == &full_path);

                    let indent = px((node.depth as f32) * 12.0);
                    let role_color = match node.role() {
                        FieldRole::Transient => colors::text_muted(),
                        FieldRole::Computed => colors::config_cyan(),
                        FieldRole::Scope => colors::keyframe_indigo(),
                        FieldRole::Stored => colors::text_primary(),
                    };
                    let status_border = match node.status {
                        NodeStatus::Ok => {
                            if is_selected {
                                colors::accent_blue()
                            } else {
                                colors::bg_panel()
                            }
                        }
                        NodeStatus::Truncated | NodeStatus::Invalid => colors::error_crimson(),
                    };

                    let meaning_str = node
                        .meaning
                        .as_ref()
                        .map(|m| format!(" ({m})"))
                        .unwrap_or_default();
                    let span_str = format!(
                        "@{}:{} ({}b)",
                        node.span.start.byte, node.span.start.bit, node.span.effective_bits
                    );
                    let nid = node.id;

                    div()
                        .id(("syn-node", node.id.index()))
                        .w_full()
                        .pl(indent + px(4.))
                        .pr_2()
                        .py(px(3.))
                        .rounded_sm()
                        .bg(if is_selected {
                            colors::accent_blue_dim()
                        } else {
                            colors::bg_panel()
                        })
                        .border_1()
                        .border_color(status_border)
                        .flex()
                        .items_center()
                        .justify_between()
                        .text_xs()
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _ev, _window, cx| {
                            this.active_tab_mut().select_syntax_node(nid);
                            cx.notify();
                        }))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1()
                                .when(has_children, |el| {
                                    el.child(
                                        div()
                                            .id(("syn-toggle", nid.index()))
                                            .px_1()
                                            .text_color(colors::text_muted())
                                            .on_click(cx.listener(move |this, _ev, _window, cx| {
                                                this.active_tab_mut().toggle_node_collapsed(nid);
                                                cx.notify();
                                            }))
                                            .child(if is_collapsed { "▶" } else { "▼" }),
                                    )
                                })
                                .child(
                                    div()
                                        .text_color(role_color)
                                        .child(node.display_name().into_owned()),
                                )
                                .child(
                                    div().text_color(colors::accent_blue()).child(format!(
                                        ": {}{meaning_str}",
                                        node.formatted_value()
                                    )),
                                ),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_2()
                                .child(div().text_color(colors::text_muted()).child(span_str))
                                .child(
                                    div()
                                        .id(("pin-node", nid.index()))
                                        .px_1()
                                        .rounded_sm()
                                        .text_color(if is_pinned {
                                            colors::warn_amber()
                                        } else {
                                            colors::text_muted()
                                        })
                                        .on_click(cx.listener(move |this, _ev, _window, cx| {
                                            this.active_tab_mut()
                                                .toggle_watch_path(full_path.clone());
                                            cx.notify();
                                        }))
                                        .child(if is_pinned { "★" } else { "☆" }),
                                ),
                        )
                })),
        )
        // Bit Magnifier strip for selected node
        .when_some(selected_node, |el, node| {
            el.child(render_bit_magnifier(view, node))
        })
        // Bottom half: Hex Dump grid (click any byte -> node_at_bit reverse highlight)
        .child(render_hex_grid(view, highlight_span, &ebsp_set, cx))
}

fn render_bit_magnifier(view: &InspectView, node: &SyntaxNode) -> impl IntoElement {
    let byte_range = node.span.byte_range();
    let max_bytes = 4usize;
    let slice_end = (byte_range.start + max_bytes)
        .min(byte_range.end)
        .min(view.raw_bytes.len());
    let slice_start = byte_range.start.min(slice_end);
    let bytes = &view.raw_bytes[slice_start..slice_end];

    div()
        .w_full()
        .px_2()
        .py_1()
        .bg(colors::bg_surface())
        .border_t_1()
        .border_color(colors::border())
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .text_xs()
                .child(div().text_color(colors::text_secondary()).child(format!(
                    "Bit Magnifier · {} [{}:{} -> {}:{}] · {} eff bits",
                    node.display_name(),
                    node.span.start.byte,
                    node.span.start.bit,
                    node.span.end.byte,
                    node.span.end.bit,
                    node.span.effective_bits
                )))
                .when(node.span.has_emulation_prevention(), |el| {
                    el.child(
                        div()
                            .px_1()
                            .rounded_sm()
                            .bg(colors::ebsp_purple_dim())
                            .text_color(colors::ebsp_purple())
                            .child("Crosses 0x03 EBSP"),
                    )
                }),
        )
        .child(
            div()
                .flex()
                .flex_wrap()
                .gap_2()
                .children(bytes.iter().enumerate().map(|(rel_idx, &byte_val)| {
                    let abs_byte = (slice_start + rel_idx) as u32;
                    let is_escape = view.tree.ebsp_escapes.binary_search(&abs_byte).is_ok();
                    div()
                        .flex()
                        .items_center()
                        .gap(px(2.))
                        .px_1()
                        .py(px(2.))
                        .rounded_sm()
                        .bg(colors::bg_panel())
                        .border_1()
                        .border_color(if is_escape {
                            colors::ebsp_purple()
                        } else {
                            colors::border()
                        })
                        .child(
                            div()
                                .text_xs()
                                .text_color(colors::text_muted())
                                .mr_1()
                                .child(format!("{abs_byte:02x}:")),
                        )
                        .children((0..8u8).map(|bit_idx| {
                            let bit_val = (byte_val >> (7 - bit_idx)) & 1;
                            let pos = BitPos::new(abs_byte, bit_idx);
                            let in_span = !is_escape && node.span.contains_bit(pos);
                            div()
                                .w(px(14.))
                                .h(px(16.))
                                .rounded_sm()
                                .flex()
                                .items_center()
                                .justify_center()
                                .text_xs()
                                .bg(if is_escape {
                                    colors::ebsp_purple_dim()
                                } else if in_span {
                                    colors::accent_blue()
                                } else {
                                    colors::bg_elevated()
                                })
                                .text_color(if in_span || is_escape {
                                    colors::text_primary()
                                } else {
                                    colors::text_muted()
                                })
                                .child(if bit_val == 1 { "1" } else { "0" })
                        }))
                })),
        )
}

fn render_hex_grid(
    view: &InspectView,
    highlight_span: Option<BitSpan>,
    ebsp_set: &HashSet<u32>,
    cx: &mut Context<AnalyzerWorkbench>,
) -> impl IntoElement {
    let highlight_bytes = highlight_span.map(|s| s.byte_range());
    let total_bytes = view.raw_bytes.len().min(512);
    let rows: Vec<usize> = (0..total_bytes).step_by(16).collect();

    div()
        .id("hex-grid-scroll")
        .h(px(180.))
        .w_full()
        .overflow_y_scroll()
        .bg(colors::bg_canvas())
        .border_t_1()
        .border_color(colors::border())
        .p_2()
        .flex()
        .flex_col()
        .gap(px(2.))
        .children(rows.into_iter().map(|row_start| {
            let row_end = (row_start + 16).min(total_bytes);
            div()
                .flex()
                .items_center()
                .gap_2()
                .text_xs()
                .child(
                    div()
                        .w(px(46.))
                        .text_color(colors::text_muted())
                        .child(format!("{row_start:04x}:")),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(3.))
                        .children((row_start..row_end).map(|b_idx| {
                            let byte = view.raw_bytes[b_idx];
                            let is_ebsp = ebsp_set.contains(&(b_idx as u32));
                            let in_hl = highlight_bytes
                                .as_ref()
                                .is_some_and(|r| b_idx >= r.start && b_idx < r.end);
                            div()
                                .id(("hex-b", b_idx))
                                .px(px(2.))
                                .rounded_sm()
                                .cursor_pointer()
                                .bg(if is_ebsp {
                                    colors::ebsp_purple_dim()
                                } else if in_hl {
                                    colors::accent_blue_dim()
                                } else {
                                    colors::bg_canvas()
                                })
                                .text_color(if is_ebsp {
                                    colors::ebsp_purple()
                                } else if in_hl {
                                    colors::text_primary()
                                } else {
                                    colors::text_secondary()
                                })
                                .on_click(cx.listener(move |this, _ev, _window, cx| {
                                    this.active_tab_mut().select_byte_offset(b_idx);
                                    cx.notify();
                                }))
                                .child(format!("{byte:02x}"))
                        })),
                )
        }))
}

fn render_problems_tab(tab: &SessionTab, cx: &mut Context<AnalyzerWorkbench>) -> impl IntoElement {
    div()
        .id("problems-scroll")
        .flex_1()
        .min_h_0()
        .w_full()
        .overflow_y_scroll()
        .p_2()
        .flex()
        .flex_col()
        .gap_2()
        .children(
            tab.session
                .diagnostics
                .iter()
                .enumerate()
                .map(|(idx, issue)| {
                    let color = match issue.severity {
                        DiagnosticSeverity::Error => colors::error_crimson(),
                        DiagnosticSeverity::Warning => colors::warn_amber(),
                        DiagnosticSeverity::Info => colors::accent_blue(),
                    };
                    let target_frame = issue.frame_id;
                    div()
                        .id(("problem-card", idx))
                        .w_full()
                        .p_2()
                        .rounded_sm()
                        .bg(colors::bg_surface())
                        .border_1()
                        .border_color(color)
                        .flex()
                        .flex_col()
                        .gap_1()
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _ev, window, cx| {
                            let tab = this.active_tab_mut();
                            if let Some(fid) = target_frame {
                                tab.select_frame(fid, window);
                            }
                            cx.notify();
                        }))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .text_xs()
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap_2()
                                        .child(
                                            div()
                                                .px_1()
                                                .rounded_sm()
                                                .bg(color)
                                                .text_color(colors::text_primary())
                                                .child(issue.severity.label()),
                                        )
                                        .child(
                                            div()
                                                .font_weight(gpui::FontWeight::SEMIBOLD)
                                                .text_color(colors::text_primary())
                                                .child(issue.code.clone()),
                                        ),
                                )
                                .when_some(issue.timestamp_ms, |el, ts| {
                                    el.child(
                                        div()
                                            .text_color(colors::text_muted())
                                            .child(format!("{ts} ms")),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(colors::text_primary())
                                .child(issue.title.clone()),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(colors::text_secondary())
                                .child(issue.detail.clone()),
                        )
                }),
        )
}

fn compute_visible_nodes<'a>(
    tree: &'a SyntaxTree,
    collapsed: &HashSet<NodeId>,
) -> Vec<&'a SyntaxNode> {
    let mut visible = Vec::with_capacity(tree.nodes.len());
    let mut hidden_depth: Option<u16> = None;

    for node in &tree.nodes {
        if let Some(hd) = hidden_depth {
            if node.depth > hd {
                continue;
            }
            hidden_depth = None;
        }
        visible.push(node);
        if collapsed.contains(&node.id) {
            hidden_depth = Some(node.depth);
        }
    }
    visible
}

fn count_children_map(tree: &SyntaxTree) -> HashMap<NodeId, usize> {
    let mut map = HashMap::new();
    for node in &tree.nodes {
        if let Some(parent) = node.parent {
            *map.entry(parent).or_insert(0) += 1;
        }
    }
    map
}
