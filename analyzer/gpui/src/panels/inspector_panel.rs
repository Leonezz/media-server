use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use analyzer_app::{AppCommand, InspectorDataMode, InspectorTab, SessionState};
use analyzer_core::{
    ByteBacking, DiagnosticSeverity, EntityAnchor, InspectTarget, InspectView, PayloadKind,
    actions_for_syntax_node,
};
use gpui::{
    App, Context, EventEmitter, FocusHandle, Focusable, InteractiveElement, IntoElement,
    ParentElement, Render, ScrollStrategy, StatefulInteractiveElement, Styled, Subscription,
    UniformListScrollHandle, Window, assets::IconName, div, prelude::FluentBuilder, px,
};
use gpui_kit::component::{
    Selectable as _, Sizable as _,
    breadcrumb::{Breadcrumb, BreadcrumbItem},
    button::{Button, ButtonGroup, ButtonVariants as _},
    dock::{BasePanel, Panel as DockPanel, PanelEvent},
    resizable::{h_resizable, resizable_panel},
    separator::Separator,
    tab::{Tab, TabBar},
};
use wire_codec::{BitSpan, FieldRole, NodeId, NodeStatus, SyntaxNode, SyntaxTree};

use crate::{
    components::{KeyValueRow, PanelHeader, StatusBadge},
    presenters::{InspectorRenderContext, PresenterRegistry},
    stores::AppServices,
    theme::colors,
};

pub struct InspectorPanel {
    services: AppServices,
    hex_scroll_handle: UniformListScrollHandle,
    last_hex_scroll_key: Option<(InspectTarget, usize, usize)>,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<PanelEvent> for InspectorPanel {}

impl Focusable for InspectorPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl BasePanel for InspectorPanel {
    fn panel_name(&self) -> &'static str {
        "yams.inspector"
    }

    fn closable(&self, _cx: &App) -> bool {
        false
    }
}

impl DockPanel for InspectorPanel {
    fn title(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        "ZONE 4 · INSPECTOR & STREAM DOCTOR"
    }

    fn inner_padding(&self, _cx: &App) -> bool {
        false
    }

    fn title_bar(&self, _cx: &App) -> bool {
        false
    }
}

impl InspectorPanel {
    pub fn new(services: AppServices, cx: &mut Context<Self>) -> Self {
        let sub = cx.observe(&services.engine, |_, _, cx| cx.notify());
        Self {
            services,
            hex_scroll_handle: UniformListScrollHandle::new(),
            last_hex_scroll_key: None,
            focus_handle: cx.focus_handle(),
            _subscriptions: vec![sub],
        }
    }

    fn render_syntax_and_hex(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let (tab_arc, inspect_view_opt, inspect_error) = {
            let store = self.services.engine.read(cx);
            let tab = store.active_tab();
            (
                tab.session.clone(),
                tab.inspect_view.clone(),
                tab.inspect_error.clone(),
            )
        };
        let _ = tab_arc;

        let breadcrumb = {
            let store = self.services.engine.read(cx);
            self.render_breadcrumb_bar(store.active_tab())
                .into_any_element()
        };
        let sticky_watch = {
            let store = self.services.engine.read(cx);
            self.render_sticky_watch(store.active_tab())
                .into_any_element()
        };

        let inspect_body = match inspect_view_opt {
            Some(view) => self
                .render_inspect_body(&view, window, cx)
                .into_any_element(),
            None => div()
                .flex_1()
                .p_4()
                .text_xs()
                .text_color(colors::text_muted())
                .child(
                    inspect_error
                        .unwrap_or_else(|| "No inspectable wire layer selected.".to_owned()),
                )
                .into_any_element(),
        };

        div()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .child(breadcrumb)
            .child(sticky_watch)
            .child(inspect_body)
    }

    fn render_breadcrumb_bar(&self, tab: &SessionState) -> impl IntoElement {
        let stack = &tab.lineage_stack;
        let preferred_lbl = tab.preferred_role.label();

        let active_sib_info = stack
            .slots
            .get(stack.active_slot)
            .filter(|slot| slot.siblings.len() > 1)
            .map(|slot| (stack.active_slot, slot.active_idx, slot.siblings.len()));

        let breadcrumb =
            stack
                .slots
                .iter()
                .enumerate()
                .fold(Breadcrumb::new(), |bc, (slot_idx, slot)| {
                    let active_slot = slot_idx == stack.active_slot;
                    let sib_count = slot.siblings.len();
                    let active_idx = slot.active_idx;
                    let label = match slot.active_node() {
                        Some(n) if sib_count > 1 => {
                            format!("{} ({}/{})", n.label, active_idx + 1, sib_count)
                        }
                        Some(n) => format!("[{}] {}", n.badge, n.label),
                        None => slot.role.label().to_owned(),
                    };
                    let svc_sel = self.services.clone();
                    let mut item = BreadcrumbItem::new(label).on_click(move |_ev, window, cx| {
                        svc_sel.dispatch(AppCommand::SelectLineageSlot(slot_idx), Some(window), cx);
                    });
                    if active_slot {
                        item = item
                            .text_color(colors::accent_blue())
                            .font_weight(gpui::FontWeight::SEMIBOLD);
                    }
                    bc.child(item)
                });

        div()
            .w_full()
            .px_2()
            .py(px(5.))
            .bg(colors::bg_surface())
            .border_b_1()
            .border_color(colors::border())
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .child(
                div()
                    .flex()
                    .items_center()
                    .flex_wrap()
                    .gap_2()
                    .text_xs()
                    .child(breadcrumb)
                    .when_some(active_sib_info, |el, (slot_idx, active_idx, sib_count)| {
                        let svc_prev = self.services.clone();
                        let svc_next = self.services.clone();
                        el.child(Separator::vertical().h(px(14.)))
                            .child(
                                ButtonGroup::new("lineage-sib-step")
                                    .xsmall()
                                    .ghost()
                                    .compact()
                                    .child(
                                        Button::new("sib-prev")
                                            .icon(IconName::ChevronLeft)
                                            .tooltip("Previous sibling")
                                            .on_click(move |_ev, window, cx| {
                                                svc_prev.dispatch(
                                                    AppCommand::StepLineageSibling {
                                                        slot_idx,
                                                        delta: -1,
                                                    },
                                                    Some(window),
                                                    cx,
                                                );
                                            }),
                                    )
                                    .child(
                                        Button::new("sib-next")
                                            .icon(IconName::ChevronRight)
                                            .tooltip("Next sibling")
                                            .on_click(move |_ev, window, cx| {
                                                svc_next.dispatch(
                                                    AppCommand::StepLineageSibling {
                                                        slot_idx,
                                                        delta: 1,
                                                    },
                                                    Some(window),
                                                    cx,
                                                );
                                            }),
                                    ),
                            )
                            .child(
                                div()
                                    .text_color(colors::text_muted())
                                    .child(format!("{}/{sib_count}", active_idx + 1)),
                            )
                    }),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(StatusBadge::new(format!("Depth: {preferred_lbl}")).muted()),
            )
    }

    fn render_sticky_watch(&self, tab: &SessionState) -> impl IntoElement {
        let view_opt = tab.inspect_view.as_ref();
        let items: Vec<_> = tab
            .watched_fields
            .iter()
            .enumerate()
            .map(|(idx, path)| {
                let cur_val = view_opt
                    .and_then(|v| v.tree.find_by_path(path))
                    .map(|n| n.formatted_value());
                let prev_val = tab.prev_watch_values.get(path).cloned();
                let changed = matches!((&cur_val, &prev_val), (Some(c), Some(p)) if c != p);
                let display_val = match (&cur_val, &prev_val, changed) {
                    (Some(c), Some(p), true) => format!("{c} (Δ from {p}) ×"),
                    (Some(c), _, _) => format!("{c} ×"),
                    (None, _, _) => "— ×".to_owned(),
                };
                (idx, path.clone(), display_val, changed)
            })
            .collect();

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
            .children(items.into_iter().map(|(idx, path, val, changed)| {
                let path_clone = path.clone();
                let svc = self.services.clone();
                let row = KeyValueRow::new(format!("{path}="), val).accent(if changed {
                    colors::warn_amber()
                } else {
                    colors::accent_blue()
                });
                div()
                    .id(("watch-chip", idx))
                    .cursor_pointer()
                    .on_click(move |_ev, window, cx| {
                        svc.dispatch(
                            AppCommand::ToggleWatchPath(path_clone.clone()),
                            Some(window),
                            cx,
                        );
                    })
                    .child(row)
            }))
    }

    fn render_inspect_body(
        &mut self,
        view: &InspectView,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        struct NodeRowSpec {
            nid: NodeId,
            depth: u16,
            is_selected: bool,
            has_children: bool,
            is_collapsed: bool,
            full_path: String,
            is_pinned: bool,
            role_color: gpui::Hsla,
            status_border: gpui::Hsla,
            name: String,
            value_str: String,
            span_str: String,
        }

        let (selected_node_id, data_mode, node_rows, highlight_span, semantic_actions) = {
            let store = self.services.engine.read(cx);
            let tab = store.active_tab();
            let visible_nodes = compute_visible_nodes(tab, view);
            let selected_node = tab
                .selected_node_id
                .and_then(|id| view.tree.get(id))
                .or_else(|| view.tree.root());
            let highlight_span = selected_node.map(|n| n.span);
            let semantic_actions = selected_node
                .map(actions_for_syntax_node)
                .unwrap_or_default();
            let children_map = count_children_map(&view.tree);

            let node_rows: Vec<NodeRowSpec> = visible_nodes
                .into_iter()
                .map(|node| {
                    let is_selected = tab.selected_node_id == Some(node.id);
                    let has_children = children_map.get(&node.id).copied().unwrap_or(0) > 0;
                    let full_path = view.tree.node_path(node.id);
                    let is_collapsed = tab.is_path_collapsed(view.target, &full_path);
                    let is_pinned = tab.watched_fields.iter().any(|w| w == &full_path);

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
                    NodeRowSpec {
                        nid: node.id,
                        depth: node.depth,
                        is_selected,
                        has_children,
                        is_collapsed,
                        full_path,
                        is_pinned,
                        role_color,
                        status_border,
                        name: node.display_name().into_owned(),
                        value_str: format!(": {}{meaning_str}", node.formatted_value()),
                        span_str,
                    }
                })
                .collect();

            (
                tab.selected_node_id,
                tab.inspector_data_mode,
                node_rows,
                highlight_span,
                semantic_actions,
            )
        };

        let target = view.target;
        let tree_pane = div()
            .id("syntax-tree-scroll")
            .size_full()
            .overflow_y_scroll()
            .bg(colors::bg_panel())
            .p_2()
            .flex()
            .flex_col()
            .gap(px(2.))
            .children(node_rows.into_iter().map(|spec| {
                let indent = px((spec.depth as f32) * 12.0);
                let nid = spec.nid;
                let svc_sel = self.services.clone();
                let svc_tog = self.services.clone();
                let svc_pin = self.services.clone();
                let tog_path = spec.full_path.clone();
                let pin_path = spec.full_path;

                div()
                    .id(("syn-node", nid.index()))
                    .w_full()
                    .pl(indent + px(4.))
                    .pr_2()
                    .py(px(3.))
                    .rounded_sm()
                    .bg(if spec.is_selected {
                        colors::accent_blue_dim()
                    } else {
                        colors::bg_panel()
                    })
                    .border_1()
                    .border_color(spec.status_border)
                    .flex()
                    .items_center()
                    .justify_between()
                    .text_xs()
                    .cursor_pointer()
                    .on_click(move |_ev, window, cx| {
                        svc_sel.dispatch(AppCommand::SelectSyntaxNode(nid), Some(window), cx);
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_1()
                            .when(spec.has_children, |el| {
                                el.child(
                                    div()
                                        .id(("syn-toggle", nid.index()))
                                        .px_1()
                                        .text_color(colors::text_muted())
                                        .on_click(move |_ev, window, cx| {
                                            cx.stop_propagation();
                                            svc_tog.dispatch(
                                                AppCommand::TogglePathCollapsed {
                                                    target,
                                                    path: tog_path.clone(),
                                                },
                                                Some(window),
                                                cx,
                                            );
                                        })
                                        .child(if spec.is_collapsed { "▶" } else { "▼" }),
                                )
                            })
                            .child(div().text_color(spec.role_color).child(spec.name))
                            .child(
                                div()
                                    .text_color(colors::accent_blue())
                                    .child(spec.value_str),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(div().text_color(colors::text_muted()).child(spec.span_str))
                            .child(
                                div()
                                    .id(("pin-node", nid.index()))
                                    .px_1()
                                    .rounded_sm()
                                    .text_color(if spec.is_pinned {
                                        colors::warn_amber()
                                    } else {
                                        colors::text_muted()
                                    })
                                    .on_click(move |_ev, window, cx| {
                                        cx.stop_propagation();
                                        svc_pin.dispatch(
                                            AppCommand::ToggleWatchPath(pin_path.clone()),
                                            Some(window),
                                            cx,
                                        );
                                    })
                                    .child(if spec.is_pinned { "★" } else { "☆" }),
                            ),
                    )
            }));

        let ebsp_set: HashSet<u32> = view.tree.ebsp_escapes.iter().copied().collect();
        let selected_node = selected_node_id
            .and_then(|id| view.tree.get(id))
            .or_else(|| view.tree.root());
        let right_pane = self.render_right_data_pane(
            view,
            data_mode,
            selected_node,
            highlight_span,
            &ebsp_set,
            window,
            cx,
        );
        let err_msg = view.error_message.clone();

        div()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .when_some(err_msg, |el, err| {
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
            .when(!semantic_actions.is_empty(), |el| {
                el.child(
                    div()
                        .w_full()
                        .px_2()
                        .py(px(3.))
                        .bg(colors::bg_surface())
                        .border_b_1()
                        .border_color(colors::border())
                        .flex()
                        .items_center()
                        .gap_2()
                        .text_xs()
                        .child(
                            div()
                                .text_color(colors::text_muted())
                                .child("Field Actions:"),
                        )
                        .children(semantic_actions.into_iter().enumerate().map(|(i, act)| {
                            let target = act.target;
                            let svc = self.services.clone();
                            Button::new(("sem-act", i))
                                .label(act.label)
                                .xsmall()
                                .outline()
                                .on_click(move |_ev, window, cx| {
                                    svc.dispatch(
                                        AppCommand::ExecuteSemanticAction(target.clone()),
                                        Some(window),
                                        cx,
                                    );
                                })
                        })),
                )
            })
            .child(
                div().flex_1().min_h_0().w_full().child(
                    h_resizable("inspector-tree-hex-split")
                        .child(resizable_panel().child(tree_pane))
                        .child(resizable_panel().child(right_pane)),
                ),
            )
    }

    #[allow(clippy::too_many_arguments)]
    fn render_right_data_pane(
        &mut self,
        view: &InspectView,
        data_mode: InspectorDataMode,
        selected_node: Option<&SyntaxNode>,
        highlight_span: Option<BitSpan>,
        ebsp_set: &HashSet<u32>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let is_text = view.payload_kind == PayloadKind::TextUtf8;
        let show_text = is_text && data_mode == InspectorDataMode::Auto;

        let base_addr = match &view.backing {
            ByteBacking::StreamSlice { layer_range, .. } => layer_range.start,
            ByteBacking::Reassembled { .. } => 0,
        };
        let (display_bytes, display_base, layer_local_range) = match &view.backing {
            ByteBacking::StreamSlice {
                outer_range,
                layer_range,
            } => {
                let slice_opt = self
                    .services
                    .engine
                    .read(cx)
                    .active_tab()
                    .session
                    .source
                    .slice_bytes(outer_range.clone())
                    .ok();
                if let Some(slice) = slice_opt
                    && outer_range.start <= layer_range.start
                    && layer_range.end <= outer_range.end
                    && (layer_range.end - outer_range.start) <= slice.len()
                {
                    let db = outer_range.start;
                    let local = (layer_range.start - db)..(layer_range.end - db);
                    (Arc::from(slice.as_ref()), db, local)
                } else {
                    (
                        Arc::from(view.raw_bytes.as_ref()),
                        layer_range.start,
                        0..view.raw_bytes.len(),
                    )
                }
            }
            ByteBacking::Reassembled { .. } => (
                Arc::from(view.raw_bytes.as_ref()),
                0,
                0..view.raw_bytes.len(),
            ),
        };

        if let Some(node) = selected_node {
            let byte_off = layer_local_range
                .start
                .saturating_add(node.span.byte_range().start);
            let target_row = byte_off / 16;
            let key = (view.target, display_base, target_row);
            if self.last_hex_scroll_key != Some(key) {
                self.last_hex_scroll_key = Some(key);
                self.hex_scroll_handle
                    .scroll_to_item(target_row, ScrollStrategy::Center);
            }
        }

        let backing_label = match &view.backing {
            ByteBacking::StreamSlice {
                outer_range,
                layer_range,
            } => format!(
                "Stream Offset 0x{:06x}..0x{:06x} (Outer 0x{:06x}..0x{:06x})",
                layer_range.start, layer_range.end, outer_range.start, outer_range.end
            ),
            ByteBacking::Reassembled { source_ranges, .. } => format!(
                "Reassembled Buffer ({} fragments · logical 0x000000..)",
                source_ranges.len()
            ),
        };

        let presenter = cx
            .global::<PresenterRegistry>()
            .inspector_for(view, data_mode);
        let body = match presenter {
            Some(p) => {
                let ctx = InspectorRenderContext {
                    services: &self.services,
                    view,
                    base_addr,
                    display_bytes,
                    display_base,
                    layer_local_range,
                    hex_scroll_handle: &self.hex_scroll_handle,
                    selected_node,
                    highlight_span,
                    ebsp_set,
                };
                p.render(&ctx, window, cx)
            }
            None => div().into_any_element(),
        };

        let svc_txt = self.services.clone();
        let svc_hex = self.services.clone();
        let svc_bit = self.services.clone();

        div()
            .size_full()
            .bg(colors::bg_canvas())
            .flex()
            .flex_col()
            .child(
                div()
                    .h(px(26.))
                    .w_full()
                    .px_2()
                    .bg(colors::bg_surface())
                    .border_b_1()
                    .border_color(colors::border())
                    .flex()
                    .items_center()
                    .justify_between()
                    .text_xs()
                    .child(
                        div()
                            .text_color(colors::text_secondary())
                            .child(backing_label),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .when(view.payload_kind == PayloadKind::EbspNal, |el| {
                                el.child(StatusBadge::custom(
                                    "EBSP 0x03 Tracked",
                                    colors::ebsp_purple_dim(),
                                    colors::ebsp_purple(),
                                ))
                            })
                            .child(
                                ButtonGroup::new("inspector-data-mode")
                                    .xsmall()
                                    .outline()
                                    .when(is_text, |grp| {
                                        grp.child(
                                            Button::new("mode-text-btn")
                                                .label("Text")
                                                .selected(show_text)
                                                .on_click(move |_ev, window, cx| {
                                                    svc_txt.dispatch(
                                                        AppCommand::SetInspectorDataMode(
                                                            InspectorDataMode::Auto,
                                                        ),
                                                        Some(window),
                                                        cx,
                                                    );
                                                }),
                                        )
                                    })
                                    .child(
                                        Button::new("mode-hex-btn")
                                            .label("Hex")
                                            .selected(if is_text {
                                                data_mode == InspectorDataMode::ForceHex
                                            } else {
                                                data_mode != InspectorDataMode::BitLens
                                            })
                                            .on_click(move |_ev, window, cx| {
                                                let next = if is_text {
                                                    InspectorDataMode::ForceHex
                                                } else {
                                                    InspectorDataMode::Auto
                                                };
                                                svc_hex.dispatch(
                                                    AppCommand::SetInspectorDataMode(next),
                                                    Some(window),
                                                    cx,
                                                );
                                            }),
                                    )
                                    .child(
                                        Button::new("mode-bit-btn")
                                            .label("Bit Lens")
                                            .selected(data_mode == InspectorDataMode::BitLens)
                                            .on_click(move |_ev, window, cx| {
                                                svc_bit.dispatch(
                                                    AppCommand::SetInspectorDataMode(
                                                        InspectorDataMode::BitLens,
                                                    ),
                                                    Some(window),
                                                    cx,
                                                );
                                            }),
                                    ),
                            ),
                    ),
            )
            .child(body)
    }

    fn render_problems_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let store = self.services.engine.read(cx);
        let tab = store.active_tab();
        let selected_issue = tab.selected_issue;
        let cards: Vec<_> = tab
            .session
            .diagnostics
            .iter()
            .enumerate()
            .map(|(idx, issue)| {
                (
                    idx,
                    issue.id,
                    issue.severity,
                    issue.code.clone(),
                    issue.title.clone(),
                    issue.detail.clone(),
                    issue.timestamp_ms,
                )
            })
            .collect();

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
            .children(cards.into_iter().map(
                |(idx, diag_id, severity, code, title, detail, timestamp_ms)| {
                    let is_sel = selected_issue == Some(diag_id);
                    let (border_col, badge) = match severity {
                        DiagnosticSeverity::Error => (
                            colors::error_crimson(),
                            StatusBadge::new(severity.label()).danger(),
                        ),
                        DiagnosticSeverity::Warning => (
                            colors::warn_amber(),
                            StatusBadge::new(severity.label()).warn(),
                        ),
                        DiagnosticSeverity::Info => (
                            colors::accent_blue(),
                            StatusBadge::new(severity.label()).accent(),
                        ),
                    };
                    let svc = self.services.clone();

                    div()
                        .id(("problem-card", idx))
                        .w_full()
                        .p_2()
                        .rounded_sm()
                        .bg(if is_sel {
                            colors::accent_blue_dim()
                        } else {
                            colors::bg_surface()
                        })
                        .border_1()
                        .border_color(if is_sel {
                            colors::accent_blue()
                        } else {
                            border_col
                        })
                        .flex()
                        .flex_col()
                        .gap_1()
                        .cursor_pointer()
                        .on_click(move |_ev, window, cx| {
                            svc.dispatch(
                                AppCommand::SelectAnchor(EntityAnchor::Issue(diag_id)),
                                Some(window),
                                cx,
                            );
                        })
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .text_xs()
                                .child(
                                    div().flex().items_center().gap_2().child(badge).child(
                                        div()
                                            .font_weight(gpui::FontWeight::SEMIBOLD)
                                            .text_color(colors::text_primary())
                                            .child(code),
                                    ),
                                )
                                .when_some(timestamp_ms, |el, ts| {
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
                                .child(title),
                        )
                        .child(
                            div()
                                .text_xs()
                                .text_color(colors::text_secondary())
                                .child(detail),
                        )
                },
            ))
    }
}

impl Render for InspectorPanel {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (active_tab, issue_count) = {
            let tab = self.services.engine.read(cx).active_tab();
            (tab.inspector_tab, tab.session.diagnostics.len())
        };
        let selected_idx = match active_tab {
            InspectorTab::SyntaxHex => 0,
            InspectorTab::Problems => 1,
        };
        let svc_tab = self.services.clone();

        div()
            .size_full()
            .min_w(px(320.))
            .bg(colors::bg_panel())
            .flex()
            .flex_col()
            .child(
                PanelHeader::new()
                    .left(
                        TabBar::new("inspector-tabs")
                            .segmented()
                            .xsmall()
                            .selected_index(selected_idx)
                            .child(Tab::new().label("Syntax & Hex"))
                            .child(Tab::new().label(format!("Problems ({issue_count})")))
                            .on_click(move |idx, window, cx| {
                                let target = if *idx == 0 {
                                    InspectorTab::SyntaxHex
                                } else {
                                    InspectorTab::Problems
                                };
                                svc_tab.dispatch(
                                    AppCommand::SetInspectorTab(target),
                                    Some(window),
                                    cx,
                                );
                            }),
                    )
                    .right(
                        div()
                            .text_xs()
                            .text_color(colors::text_muted())
                            .child("ZONE 4 · MICROSCOPE"),
                    ),
            )
            .child(match active_tab {
                InspectorTab::SyntaxHex => {
                    self.render_syntax_and_hex(window, cx).into_any_element()
                }
                InspectorTab::Problems => self.render_problems_tab(cx).into_any_element(),
            })
    }
}

fn compute_visible_nodes<'a>(tab: &SessionState, view: &'a InspectView) -> Vec<&'a SyntaxNode> {
    let mut visible = Vec::with_capacity(view.tree.nodes.len());
    let mut hidden_depth: Option<u16> = None;

    for node in &view.tree.nodes {
        if let Some(hd) = hidden_depth {
            if node.depth > hd {
                continue;
            }
            hidden_depth = None;
        }
        visible.push(node);
        let path = view.tree.node_path(node.id);
        if tab.is_path_collapsed(view.target, &path) {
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
