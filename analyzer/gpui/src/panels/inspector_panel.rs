use std::collections::{HashMap, HashSet};

use analyzer_app::{AppCommand, InspectorDataMode, InspectorTab, SessionState};
use analyzer_app::{SemanticAction, actions_for_syntax_node};
use analyzer_core::{
    ByteBacking, ByteSource, DiagnosticSeverity, EntityAnchor, InspectTarget, InspectView,
    PayloadKind,
};
use gpui::{
    App, ClipboardItem, Context, EventEmitter, FocusHandle, Focusable, InteractiveElement,
    IntoElement, ParentElement, Render, ScrollStrategy, StatefulInteractiveElement, Styled,
    Subscription, UniformListScrollHandle, Window, assets::IconName, div, prelude::FluentBuilder,
    px,
};
use gpui_kit::component::{
    Icon, Selectable as _, Sizable as _,
    breadcrumb::{Breadcrumb, BreadcrumbItem},
    button::{Button, ButtonGroup, ButtonVariants as _},
    dock::{BasePanel, Panel as DockPanel, PanelEvent},
    menu::{ContextMenuExt as _, PopupMenuItem},
    resizable::{h_resizable, resizable_panel},
    tab::{Tab, TabBar},
    theme::ActiveTheme as _,
};
use wire_codec::{BitSpan, FieldRole, NodeId, NodeStatus, SyntaxNode, SyntaxTree, SyntaxValue};

use crate::{
    components::{KeyValueRow, PanelHeader, StatusBadge},
    presenters::{InspectorRenderContext, PresenterRegistry},
    stores::AppServices,
    theme::colors,
};

pub struct InspectorPanel {
    services: AppServices,
    hex_scroll_handle: UniformListScrollHandle,
    last_hex_scroll_key: Option<(analyzer_app::SessionId, InspectTarget, usize, usize)>,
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
        let (inspect_view_opt, inspect_error) = {
            let store = self.services.engine.read(cx);
            let tab = store.active_tab();
            (tab.inspect_view.clone(), tab.inspect_error.clone())
        };

        let breadcrumb = {
            let store = self.services.engine.read(cx);
            self.render_breadcrumb_bar(store.active_tab())
                .into_any_element()
        };
        let sticky_watch = {
            let store = self.services.engine.read(cx);
            (!store.active_tab().watched_fields.is_empty()).then(|| {
                self.render_sticky_watch(store.active_tab())
                    .into_any_element()
            })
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
            .when_some(sticky_watch, |el, watch| el.child(watch))
            .child(inspect_body)
    }

    fn render_breadcrumb_bar(&self, tab: &SessionState) -> impl IntoElement {
        let mut breadcrumb = Breadcrumb::new();
        let mut span_readout: Option<String> = None;

        if let Some(view) = &tab.inspect_view {
            let base_offset = match &view.backing {
                ByteBacking::StreamSlice { layer_range, .. } => layer_range.start,
                ByteBacking::Reassembled { .. } => 0,
            };
            let target_id = tab
                .selection
                .selected_node_id
                .or_else(|| view.tree.root().map(|r| r.id));
            if let Some(sel_id) = target_id {
                let chain = view.tree.ancestors_and_self(sel_id);
                let last_idx = chain.len().saturating_sub(1);
                for (i, nid) in chain.into_iter().enumerate() {
                    let Some(node) = view.tree.get(nid) else {
                        continue;
                    };
                    let svc_sel = self.services.clone();
                    let mut item = BreadcrumbItem::new(node.display_name()).on_click(
                        move |_ev, window, cx| {
                            svc_sel.dispatch(AppCommand::SelectSyntaxNode(nid), Some(window), cx);
                        },
                    );
                    if i == last_idx {
                        item = item
                            .text_color(colors::accent_blue())
                            .font_weight(gpui::FontWeight::SEMIBOLD);
                        let abs_byte = base_offset + node.span.start.byte as usize;
                        span_readout = Some(format!(
                            "0x{abs_byte:06x}:{} · {}b",
                            node.span.start.bit, node.span.effective_bits
                        ));
                    }
                    breadcrumb = breadcrumb.child(item);
                }
            }
        } else {
            breadcrumb = breadcrumb.child(BreadcrumbItem::new("Syntax Path"));
        }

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
                    .child(breadcrumb),
            )
            .when_some(span_readout, |el, txt| {
                el.child(div().text_xs().text_color(colors::text_muted()).child(txt))
            })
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
            is_scope: bool,
            has_children: bool,
            is_collapsed: bool,
            full_path: String,
            is_pinned: bool,
            role_color: gpui::Hsla,
            status_border: gpui::Hsla,
            name: String,
            raw_value: String,
            meaning: Option<String>,
            span_offset_str: String,
            bits_str: String,
            span_start_frac: f32,
            span_width_frac: f32,
            actions: Vec<SemanticAction>,
        }

        let mono_font = cx.theme().mono_font_family.clone();
        let total_bits = view.raw_bytes.len().saturating_mul(8).max(1) as f32;

        let (selected_node_id, data_mode, node_rows, highlight_span, bit_layout_blocks) = {
            let store = self.services.engine.read(cx);
            let tab = store.active_tab();
            let visible_nodes = compute_visible_nodes(tab, view);
            let selected_node = tab
                .selection
                .selected_node_id
                .and_then(|id| view.tree.get(id))
                .or_else(|| view.tree.root());
            let highlight_span = selected_node.map(|n| n.span);
            let children_map = count_children_map(&view.tree);

            // Build RFC-style bit-layout bar for active scope (direct children of selected node or its parent)
            let scope_id = selected_node.and_then(|n| {
                if children_map.get(&n.id).copied().unwrap_or(0) > 0 {
                    Some(n.id)
                } else {
                    n.parent.or(Some(n.id))
                }
            });
            let bit_layout_blocks: Vec<_> = scope_id
                .map(|sid| {
                    view.tree
                        .nodes
                        .iter()
                        .filter(|n| n.parent == Some(sid) && n.span.effective_bits > 0)
                        .take(10)
                        .map(|n| {
                            let color = match n.role() {
                                FieldRole::Transient => colors::text_muted(),
                                FieldRole::Computed => colors::config_cyan(),
                                FieldRole::Scope => colors::keyframe_indigo(),
                                FieldRole::Stored => colors::accent_blue(),
                            };
                            (
                                n.id,
                                n.display_name().into_owned(),
                                n.span.effective_bits,
                                tab.selection.selected_node_id == Some(n.id),
                                color,
                            )
                        })
                        .collect()
                })
                .unwrap_or_default();

            let node_rows: Vec<NodeRowSpec> = visible_nodes
                .into_iter()
                .map(|node| {
                    let is_selected = tab.selection.selected_node_id == Some(node.id);
                    let is_scope = matches!(node.value, SyntaxValue::Group);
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
                    let raw_value = node.formatted_value();
                    let span_offset_str =
                        format!("@{}:{}", node.span.start.byte, node.span.start.bit);
                    let bits_str = format!("{}b", node.span.effective_bits);
                    let start_bit =
                        (node.span.start.byte as f32) * 8.0 + (node.span.start.bit as f32);
                    let end_bit = (node.span.end.byte as f32) * 8.0 + (node.span.end.bit as f32);
                    let span_start_frac = (start_bit / total_bits).clamp(0.0, 0.96);
                    let span_width_frac =
                        (((end_bit - start_bit).max(1.0)) / total_bits).clamp(0.04, 1.0);
                    let actions = actions_for_syntax_node(node);
                    NodeRowSpec {
                        nid: node.id,
                        depth: node.depth,
                        is_selected,
                        is_scope,
                        has_children,
                        is_collapsed,
                        full_path,
                        is_pinned,
                        role_color,
                        status_border,
                        name: node.display_name().into_owned(),
                        raw_value,
                        meaning: node.meaning.as_deref().map(str::to_owned),
                        span_offset_str,
                        bits_str,
                        span_start_frac,
                        span_width_frac,
                        actions,
                    }
                })
                .collect();

            (
                tab.selection.selected_node_id,
                tab.inspector_data_mode,
                node_rows,
                highlight_span,
                bit_layout_blocks,
            )
        };

        let target = view.target;
        let has_layout_blocks = !bit_layout_blocks.is_empty();
        let tree_pane = div()
            .size_full()
            .flex()
            .flex_col()
            .bg(colors::bg_panel())
            .when(has_layout_blocks, |el| {
                el.child(
                    div()
                        .w_full()
                        .px_2()
                        .py_1()
                        .bg(colors::bg_surface())
                        .border_b_1()
                        .border_color(colors::border())
                        .flex()
                        .items_center()
                        .gap(px(3.))
                        .overflow_hidden()
                        .children(bit_layout_blocks.into_iter().map(
                            |(nid, label, bits, is_sel, col)| {
                                let svc = self.services.clone();
                                let weight = (bits as f32).clamp(2.0, 64.0);
                                div()
                                    .id(("bit-block", nid.index()))
                                    .flex_grow(weight)
                                    .flex_basis(px(weight * 2.5))
                                    .min_w(px(40.))
                                    .h(px(22.))
                                    .px(px(5.))
                                    .rounded_sm()
                                    .bg(if is_sel {
                                        colors::accent_blue_dim()
                                    } else {
                                        colors::bg_panel()
                                    })
                                    .border_1()
                                    .border_color(if is_sel { colors::accent_blue() } else { col })
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap_1()
                                    .cursor_pointer()
                                    .on_click(move |_ev, window, cx| {
                                        svc.dispatch(
                                            AppCommand::SelectSyntaxNode(nid),
                                            Some(window),
                                            cx,
                                        );
                                    })
                                    .child(
                                        div()
                                            .font_family(mono_font.clone())
                                            .text_size(px(10.))
                                            .text_color(colors::text_primary())
                                            .truncate()
                                            .child(label),
                                    )
                                    .child(
                                        div()
                                            .flex_none()
                                            .font_family(mono_font.clone())
                                            .text_size(px(9.))
                                            .text_color(colors::text_muted())
                                            .child(format!("{bits}b")),
                                    )
                            },
                        )),
                )
            })
            .child(
                div()
                    .id("syntax-tree-scroll")
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_y_scroll()
                    .p_2()
                    .flex()
                    .flex_col()
                    .gap(px(2.))
                    .children(node_rows.into_iter().map(|spec| {
                        let depth_count = spec.depth as usize;
                        let nid = spec.nid;
                        let svc_sel = self.services.clone();
                        let svc_tog = self.services.clone();
                        let svc_pin = self.services.clone();
                        let svc_ctx = self.services.clone();
                        let tog_path = spec.full_path.clone();
                        let pin_path = spec.full_path.clone();
                        let ctx_path = spec.full_path;
                        let ctx_val = spec.raw_value.clone();
                        let ctx_pinned = spec.is_pinned;
                        let ctx_actions = spec.actions;

                        let bar_w = 44.0f32;
                        let seg_x = (spec.span_start_frac * bar_w).min(bar_w - 3.0);
                        let seg_w = (spec.span_width_frac * bar_w).clamp(3.0, bar_w - seg_x);

                        div()
                            .id(("syn-node", nid.index()))
                            .w_full()
                            .h(px(24.))
                            .px_2()
                            .rounded_sm()
                            .bg(if spec.is_selected {
                                colors::accent_blue_dim()
                            } else if spec.is_scope {
                                colors::bg_surface()
                            } else {
                                colors::bg_panel()
                            })
                            .border_1()
                            .border_color(spec.status_border)
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .text_xs()
                            .cursor_pointer()
                            .on_click(move |_ev, window, cx| {
                                svc_sel.dispatch(
                                    AppCommand::SelectSyntaxNode(nid),
                                    Some(window),
                                    cx,
                                );
                            })
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .children((0..depth_count).map(|_| {
                                        div()
                                            .w(px(12.))
                                            .h(px(18.))
                                            .flex_none()
                                            .border_l_1()
                                            .border_color(colors::border_bright())
                                    }))
                                    .child(
                                        div()
                                            .w(px(16.))
                                            .flex_none()
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .when(spec.has_children, |el| {
                                                el.child(
                                                    div()
                                                        .id(("syn-toggle", nid.index()))
                                                        .p(px(1.))
                                                        .rounded_sm()
                                                        .text_color(colors::text_secondary())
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
                                                        .child(
                                                            Icon::new(if spec.is_collapsed {
                                                                IconName::ChevronRight
                                                            } else {
                                                                IconName::ChevronDown
                                                            })
                                                            .xsmall(),
                                                        ),
                                                )
                                            }),
                                    )
                                    .child(
                                        div()
                                            .w(px(6.))
                                            .h(px(6.))
                                            .rounded_full()
                                            .flex_none()
                                            .bg(spec.role_color),
                                    )
                                    .child(
                                        div()
                                            .font_family(mono_font.clone())
                                            .font_weight(if spec.is_scope {
                                                gpui::FontWeight::SEMIBOLD
                                            } else {
                                                gpui::FontWeight::NORMAL
                                            })
                                            .text_color(spec.role_color)
                                            .child(spec.name),
                                    )
                                    .when(!spec.is_scope, |el| {
                                        el.child(
                                            div()
                                                .font_family(mono_font.clone())
                                                .text_color(colors::accent_blue())
                                                .truncate()
                                                .child(spec.raw_value),
                                        )
                                    })
                                    .when_some(spec.meaning, |el, meaning| {
                                        el.child(StatusBadge::custom(
                                            meaning,
                                            colors::bg_elevated(),
                                            colors::config_cyan(),
                                        ))
                                    }),
                            )
                            .child(
                                div()
                                    .flex_none()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .relative()
                                            .w(px(bar_w))
                                            .h(px(5.))
                                            .rounded_sm()
                                            .bg(colors::bg_canvas())
                                            .border_1()
                                            .border_color(colors::border())
                                            .child(
                                                div()
                                                    .absolute()
                                                    .left(px(seg_x))
                                                    .top(px(0.))
                                                    .w(px(seg_w))
                                                    .h(px(3.))
                                                    .bg(if spec.is_selected {
                                                        colors::accent_blue()
                                                    } else {
                                                        spec.role_color
                                                    }),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .w(px(50.))
                                            .font_family(mono_font.clone())
                                            .text_right()
                                            .text_color(colors::text_muted())
                                            .child(spec.span_offset_str),
                                    )
                                    .child(StatusBadge::new(spec.bits_str).fixed_w(px(36.)))
                                    .child(
                                        div()
                                            .id(("pin-node", nid.index()))
                                            .p(px(2.))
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
                                            .child(Icon::new(IconName::Star).xsmall()),
                                    ),
                            )
                            .context_menu(move |mut menu, _window, _cx| {
                                if !ctx_actions.is_empty() {
                                    for act in &ctx_actions {
                                        let svc = svc_ctx.clone();
                                        let action_target = act.target.clone();
                                        menu = menu.item(
                                            PopupMenuItem::new(act.label.clone()).on_click(
                                                move |_, w, cx| {
                                                    svc.dispatch(
                                                        AppCommand::ExecuteSemanticAction(
                                                            action_target.clone(),
                                                        ),
                                                        Some(w),
                                                        cx,
                                                    );
                                                },
                                            ),
                                        );
                                    }
                                    menu = menu.separator();
                                }
                                let svc_w = svc_ctx.clone();
                                let watch_path = ctx_path.clone();
                                menu = menu.item(
                                    PopupMenuItem::new(if ctx_pinned {
                                        "Unpin from Watch"
                                    } else {
                                        "Pin to Watch"
                                    })
                                    .on_click(
                                        move |_, w, cx| {
                                            svc_w.dispatch(
                                                AppCommand::ToggleWatchPath(watch_path.clone()),
                                                Some(w),
                                                cx,
                                            );
                                        },
                                    ),
                                );
                                let copy_path = ctx_path.clone();
                                let copy_val = ctx_val.clone();
                                menu.item(PopupMenuItem::new("Copy Field Path").on_click(
                                    move |_, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            copy_path.clone(),
                                        ));
                                    },
                                ))
                                .item(
                                    PopupMenuItem::new("Copy Value").on_click(move |_, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            copy_val.clone(),
                                        ));
                                    }),
                                )
                            })
                    })),
            );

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
        let (display_source, display_base, layer_local_range) = match &view.backing {
            ByteBacking::StreamSlice { layer_range, .. } => {
                let source = self
                    .services
                    .engine
                    .read(cx)
                    .active_tab()
                    .session
                    .source
                    .clone();
                let clamped_end = layer_range.end.min(source.len());
                let clamped_start = layer_range.start.min(clamped_end);
                (source, 0usize, clamped_start..clamped_end)
            }
            ByteBacking::Reassembled { bytes, .. } => (
                ByteSource::from_bytes("reassembled", bytes.clone()),
                0,
                0..bytes.len(),
            ),
        };

        if let Some(node) = selected_node {
            let byte_off = layer_local_range
                .start
                .saturating_add(node.span.byte_range().start);
            let target_row = byte_off / 16;
            let key = (
                self.services.engine.read(cx).active_tab().id,
                view.target,
                base_addr,
                target_row,
            );
            if self.last_hex_scroll_key != Some(key) {
                self.last_hex_scroll_key = Some(key);
                self.hex_scroll_handle
                    .scroll_to_item(target_row, ScrollStrategy::Center);
            }
        }

        let backing_label = match &view.backing {
            ByteBacking::StreamSlice { layer_range, .. } => format!(
                "Stream Range 0x{:06x}..0x{:06x} ({} B)",
                layer_range.start,
                layer_range.end,
                layer_range.len()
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
                    display_source,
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
                            .when(is_text, |el| {
                                el.child(
                                    ButtonGroup::new("inspector-data-mode")
                                        .xsmall()
                                        .child({
                                            let btn = Button::new("mode-text-btn")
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
                                                });
                                            if show_text {
                                                btn.primary()
                                            } else {
                                                btn.outline()
                                            }
                                        })
                                        .child({
                                            let is_hex = data_mode == InspectorDataMode::ForceHex;
                                            let btn = Button::new("mode-hex-btn")
                                                .label("Hex")
                                                .selected(is_hex)
                                                .on_click(move |_ev, window, cx| {
                                                    svc_hex.dispatch(
                                                        AppCommand::SetInspectorDataMode(
                                                            InspectorDataMode::ForceHex,
                                                        ),
                                                        Some(window),
                                                        cx,
                                                    );
                                                });
                                            if is_hex { btn.primary() } else { btn.outline() }
                                        }),
                                )
                            }),
                    ),
            )
            .child(body)
    }

    fn render_problems_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let store = self.services.engine.read(cx);
        let tab = store.active_tab();
        let selected_issue = tab.selection.selected_issue;
        let session = tab.session.clone();
        let services = self.services.clone();
        let list_id = ("problems", tab.id.0);
        gpui::uniform_list(list_id, session.diagnostics.len(), move |range, _, _| {
            range
                .map(|idx| {
                    let issue = &session.diagnostics[idx];
                    let diag_id = issue.id;
                    let severity = issue.severity;
                    let timestamp_ms = issue.timestamp_ms;
                    let code = issue.code.clone();
                    let title = issue.title.clone();
                    let detail = issue.detail.clone();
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
                    let svc = services.clone();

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
                })
                .collect()
        })
        .flex_1()
        .min_h_0()
        .w_full()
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
    let preorder = view.tree.preorder_ids();
    let mut visible = Vec::with_capacity(preorder.len());
    let mut hidden_depth: Option<u16> = None;

    for nid in preorder {
        let Some(node) = view.tree.get(nid) else {
            continue;
        };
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
