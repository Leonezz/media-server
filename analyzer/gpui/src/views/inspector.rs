use std::collections::{HashMap, HashSet};

use analyzer_core::{ByteBacking, DiagnosticSeverity, EntityAnchor, InspectView, PayloadKind};
use gpui::{
    App, Context, Entity, EventEmitter, FocusHandle, Focusable, InteractiveElement, IntoElement,
    ParentElement, Render, StatefulInteractiveElement, Styled, Subscription, Window, div,
    prelude::FluentBuilder, px,
};
use gpui_kit::component::{
    Sizable as _,
    button::{Button, ButtonVariants as _},
    dock::{BasePanel, Panel as DockPanel, PanelEvent},
    resizable::{h_resizable, resizable_panel},
    tab::{Tab, TabBar},
};
use wire_codec::{BitPos, BitSpan, FieldRole, NodeId, NodeStatus, SyntaxNode, SyntaxTree};

use crate::{
    components::{KeyValueRow, PanelHeader, StatusBadge},
    state::{CanvasInteractionState, InspectorDataMode, InspectorTab, SessionTab, WorkspaceState},
    theme::colors,
};

pub struct InspectorPanel {
    store: Entity<WorkspaceState>,
    interaction: Entity<CanvasInteractionState>,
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
    pub fn new(
        store: Entity<WorkspaceState>,
        interaction: Entity<CanvasInteractionState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let sub = cx.observe(&store, |_, _, cx| cx.notify());
        Self {
            store,
            interaction,
            focus_handle: cx.focus_handle(),
            _subscriptions: vec![sub],
        }
    }

    fn render_syntax_and_hex(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let tab = self.store.read(cx).active_tab();
        let inspect_body = match &tab.inspect_view {
            Some(view) => self.render_inspect_body(tab, view).into_any_element(),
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
        };

        div()
            .flex_1()
            .min_h_0()
            .w_full()
            .flex()
            .flex_col()
            .child(self.render_breadcrumb_bar(tab))
            .child(self.render_sticky_watch(tab))
            .child(inspect_body)
    }

    fn render_breadcrumb_bar(&self, tab: &SessionTab) -> impl IntoElement {
        let stack = &tab.lineage_stack;
        let preferred_lbl = tab.preferred_role.label();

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
                    .gap_1()
                    .child(
                        div()
                            .text_xs()
                            .text_color(colors::text_muted())
                            .child("Lineage:"),
                    )
                    .children(stack.slots.iter().enumerate().map(|(slot_idx, slot)| {
                        let active_slot = slot_idx == stack.active_slot;
                        let sib_count = slot.siblings.len();
                        let active_idx = slot.active_idx;
                        let active_node = slot.active_node();
                        let label = match active_node {
                            Some(n) if sib_count > 1 => {
                                format!(
                                    "[{}] {} ({}/{})",
                                    n.badge,
                                    n.label,
                                    active_idx + 1,
                                    sib_count
                                )
                            }
                            Some(n) => format!("[{}] {}", n.badge, n.label),
                            None => slot.role.label().to_owned(),
                        };
                        let store_sel = self.store.clone();
                        let store_prev = self.store.clone();
                        let store_next = self.store.clone();

                        div()
                            .flex()
                            .items_center()
                            .gap(px(2.))
                            .when(slot_idx > 0, |el| {
                                el.child(
                                    div().text_xs().text_color(colors::text_muted()).child("▸"),
                                )
                            })
                            .child({
                                let btn = Button::new(("crumb", slot_idx))
                                    .label(label)
                                    .xsmall()
                                    .on_click(move |_ev, _w, cx| {
                                        store_sel.update(cx, |s, cx| {
                                            s.active_tab_mut().select_lineage_slot(slot_idx);
                                            cx.notify();
                                        });
                                    });
                                if active_slot {
                                    btn.primary()
                                } else {
                                    btn.outline()
                                }
                            })
                            .when(sib_count > 1, |el| {
                                el.child(
                                    Button::new(("sib-prev", slot_idx))
                                        .label("<")
                                        .xsmall()
                                        .ghost()
                                        .compact()
                                        .on_click(move |_ev, _w, cx| {
                                            store_prev.update(cx, |s, cx| {
                                                s.active_tab_mut()
                                                    .step_lineage_sibling(slot_idx, -1);
                                                cx.notify();
                                            });
                                        }),
                                )
                                .child(
                                    Button::new(("sib-next", slot_idx))
                                        .label(">")
                                        .xsmall()
                                        .ghost()
                                        .compact()
                                        .on_click(move |_ev, _w, cx| {
                                            store_next.update(cx, |s, cx| {
                                                s.active_tab_mut()
                                                    .step_lineage_sibling(slot_idx, 1);
                                                cx.notify();
                                            });
                                        }),
                                )
                            })
                    })),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(StatusBadge::new(format!("Depth Pref: {preferred_lbl}")).muted()),
            )
    }

    fn render_sticky_watch(&self, tab: &SessionTab) -> impl IntoElement {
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
                let store = self.store.clone();
                let row = KeyValueRow::new(format!("{path}="), val).accent(if changed {
                    colors::warn_amber()
                } else {
                    colors::accent_blue()
                });
                div()
                    .id(("watch-chip", idx))
                    .cursor_pointer()
                    .on_click(move |_ev, _w, cx| {
                        store.update(cx, |s, cx| {
                            s.active_tab_mut().toggle_watch_path(path_clone.clone());
                            cx.notify();
                        });
                    })
                    .child(row)
            }))
    }

    fn render_inspect_body(&self, tab: &SessionTab, view: &InspectView) -> impl IntoElement {
        let visible_nodes = compute_visible_nodes(tab, view);
        let selected_node = tab
            .selected_node_id
            .and_then(|id| view.tree.get(id))
            .or_else(|| view.tree.root());
        let highlight_span = selected_node.map(|n| n.span);
        let ebsp_set: HashSet<u32> = view.tree.ebsp_escapes.iter().copied().collect();
        let children_map = count_children_map(&view.tree);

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
                let store_sel = self.store.clone();
                let store_tog = self.store.clone();
                let store_pin = self.store.clone();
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
                    .on_click(move |_ev, _w, cx| {
                        store_sel.update(cx, |s, cx| {
                            s.active_tab_mut().select_syntax_node(nid);
                            cx.notify();
                        });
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
                                        .on_click(move |_ev, _w, cx| {
                                            cx.stop_propagation();
                                            store_tog.update(cx, |s, cx| {
                                                s.active_tab_mut().toggle_path_collapsed(
                                                    target,
                                                    tog_path.clone(),
                                                );
                                                cx.notify();
                                            });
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
                                    .on_click(move |_ev, _w, cx| {
                                        cx.stop_propagation();
                                        store_pin.update(cx, |s, cx| {
                                            s.active_tab_mut().toggle_watch_path(pin_path.clone());
                                            cx.notify();
                                        });
                                    })
                                    .child(if spec.is_pinned { "★" } else { "☆" }),
                            ),
                    )
            }));

        let right_pane =
            self.render_right_data_pane(tab, view, selected_node, highlight_span, &ebsp_set);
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

    fn render_right_data_pane(
        &self,
        tab: &SessionTab,
        view: &InspectView,
        selected_node: Option<&SyntaxNode>,
        highlight_span: Option<BitSpan>,
        ebsp_set: &HashSet<u32>,
    ) -> impl IntoElement {
        let is_text = view.payload_kind == PayloadKind::TextUtf8;
        let show_text = is_text && tab.inspector_data_mode == InspectorDataMode::Auto;
        let store_mode = self.store.clone();

        let base_addr = match &view.backing {
            ByteBacking::StreamSlice { layer_range, .. } => layer_range.start,
            ByteBacking::Reassembled { .. } => 0,
        };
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
                            .gap_1()
                            .when(view.payload_kind == PayloadKind::EbspNal, |el| {
                                el.child(StatusBadge::custom(
                                    "EBSP 0x03 Tracked",
                                    colors::ebsp_purple_dim(),
                                    colors::ebsp_purple(),
                                ))
                            })
                            .when(is_text, |el| {
                                el.child(
                                    Button::new("toggle-text-hex")
                                        .label(if show_text {
                                            "View: Text -> Hex"
                                        } else {
                                            "View: Hex -> Text"
                                        })
                                        .xsmall()
                                        .outline()
                                        .on_click(move |_ev, _w, cx| {
                                            store_mode.update(cx, |s, cx| {
                                                let tab = s.active_tab_mut();
                                                tab.inspector_data_mode =
                                                    match tab.inspector_data_mode {
                                                        InspectorDataMode::Auto => {
                                                            InspectorDataMode::ForceHex
                                                        }
                                                        InspectorDataMode::ForceHex => {
                                                            InspectorDataMode::Auto
                                                        }
                                                    };
                                                cx.notify();
                                            });
                                        }),
                                )
                            }),
                    ),
            )
            .child(if show_text {
                self.render_raw_text_view(view, highlight_span)
                    .into_any_element()
            } else {
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .flex()
                    .flex_col()
                    .child(self.render_hex_ascii_grid(view, base_addr, highlight_span, ebsp_set))
                    .when_some(selected_node, |el, node| {
                        el.child(render_bit_magnifier(view, base_addr, node))
                    })
                    .into_any_element()
            })
    }

    fn render_raw_text_view(
        &self,
        view: &InspectView,
        highlight_span: Option<BitSpan>,
    ) -> impl IntoElement {
        let text = std::str::from_utf8(&view.raw_bytes).unwrap_or("<non-utf8>");
        let hl_range = highlight_span.map(|s| s.byte_range());

        let mut offset = 0usize;
        let mut lines = Vec::new();
        for (line_idx, raw_line) in text.split('\n').enumerate() {
            let line_len_with_nl = raw_line.len() + 1;
            let start = offset;
            let end = start + raw_line.len();
            offset += line_len_with_nl;
            let trimmed = raw_line.trim_end_matches('\r').to_owned();
            let is_hl = hl_range
                .as_ref()
                .is_some_and(|r| r.start < end && r.end > start);
            lines.push((line_idx, start, trimmed, is_hl));
        }

        div()
            .id("raw-text-scroll")
            .flex_1()
            .min_h_0()
            .w_full()
            .overflow_y_scroll()
            .p_2()
            .flex()
            .flex_col()
            .gap(px(2.))
            .children(lines.into_iter().map(|(idx, byte_off, line, is_hl)| {
                let store_click = self.store.clone();
                div()
                    .id(("txt-line", idx))
                    .w_full()
                    .px_2()
                    .py(px(2.))
                    .rounded_sm()
                    .bg(if is_hl {
                        colors::accent_blue_dim()
                    } else {
                        colors::bg_canvas()
                    })
                    .border_1()
                    .border_color(if is_hl {
                        colors::accent_blue()
                    } else {
                        colors::bg_canvas()
                    })
                    .flex()
                    .items_center()
                    .gap_3()
                    .text_xs()
                    .cursor_pointer()
                    .on_click(move |_ev, _w, cx| {
                        store_click.update(cx, |s, cx| {
                            s.active_tab_mut().select_byte_offset(byte_off);
                            cx.notify();
                        });
                    })
                    .child(
                        div()
                            .w(px(32.))
                            .text_color(colors::text_muted())
                            .child(format!("{:02}", idx + 1)),
                    )
                    .child(
                        div()
                            .text_color(if is_hl {
                                colors::text_primary()
                            } else {
                                colors::text_secondary()
                            })
                            .child(line),
                    )
            }))
    }

    fn render_hex_ascii_grid(
        &self,
        view: &InspectView,
        base_addr: usize,
        highlight_span: Option<BitSpan>,
        ebsp_set: &HashSet<u32>,
    ) -> impl IntoElement {
        let highlight_bytes = highlight_span.map(|s| s.byte_range());
        let total_bytes = view.raw_bytes.len().min(1024);
        let rows: Vec<usize> = (0..total_bytes).step_by(16).collect();

        div()
            .id("hex-grid-scroll")
            .flex_1()
            .min_h(px(110.))
            .w_full()
            .overflow_y_scroll()
            .bg(colors::bg_canvas())
            .p_2()
            .flex()
            .flex_col()
            .gap(px(2.))
            .children(rows.into_iter().map(|row_start| {
                let row_end = (row_start + 16).min(total_bytes);
                let abs_row = base_addr + row_start;
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .text_xs()
                    .child(
                        div()
                            .w(px(64.))
                            .text_color(colors::text_muted())
                            .child(format!("{abs_row:08x}:")),
                    )
                    // 16 Hex bytes
                    .child(div().flex().items_center().gap(px(3.)).children(
                        (row_start..row_end).map(|b_idx| {
                            let byte = view.raw_bytes[b_idx];
                            let is_ebsp = ebsp_set.contains(&(b_idx as u32));
                            let in_hl = highlight_bytes
                                .as_ref()
                                .is_some_and(|r| b_idx >= r.start && b_idx < r.end);
                            let store = self.store.clone();
                            div()
                                .id(("hex-b", b_idx))
                                .w(px(18.))
                                .text_center()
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
                                .on_click(move |_ev, _w, cx| {
                                    store.update(cx, |s, cx| {
                                        s.active_tab_mut().select_byte_offset(b_idx);
                                        cx.notify();
                                    });
                                })
                                .child(format!("{byte:02x}"))
                        }),
                    ))
                    // Parallel ASCII view
                    .child(
                        div()
                            .pl_2()
                            .border_l_1()
                            .border_color(colors::border())
                            .flex()
                            .items_center()
                            .children((row_start..row_end).map(|b_idx| {
                                let byte = view.raw_bytes[b_idx];
                                let ch = if byte.is_ascii_graphic() || byte == b' ' {
                                    (byte as char).to_string()
                                } else {
                                    ".".to_owned()
                                };
                                let is_ebsp = ebsp_set.contains(&(b_idx as u32));
                                let in_hl = highlight_bytes
                                    .as_ref()
                                    .is_some_and(|r| b_idx >= r.start && b_idx < r.end);
                                let store = self.store.clone();
                                div()
                                    .id(("asc-b", b_idx))
                                    .w(px(8.))
                                    .text_center()
                                    .cursor_pointer()
                                    .bg(if is_ebsp {
                                        colors::ebsp_purple_dim()
                                    } else if in_hl {
                                        colors::accent_blue_dim()
                                    } else {
                                        colors::bg_canvas()
                                    })
                                    .text_color(if in_hl {
                                        colors::text_primary()
                                    } else {
                                        colors::text_muted()
                                    })
                                    .on_click(move |_ev, _w, cx| {
                                        store.update(cx, |s, cx| {
                                            s.active_tab_mut().select_byte_offset(b_idx);
                                            cx.notify();
                                        });
                                    })
                                    .child(ch)
                            })),
                    )
            }))
    }

    fn render_problems_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let tab = self.store.read(cx).active_tab();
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
                    let store = self.store.clone();
                    let inter = self.interaction.clone();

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
                            let ch = inter.read(cx).channel_view;
                            store.update(cx, |s, cx| {
                                s.active_tab_mut().select_anchor(
                                    EntityAnchor::Issue(diag_id),
                                    ch,
                                    Some(window),
                                );
                                cx.notify();
                            });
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
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (active_tab, issue_count) = {
            let tab = self.store.read(cx).active_tab();
            (tab.inspector_tab, tab.session.diagnostics.len())
        };
        let selected_idx = match active_tab {
            InspectorTab::SyntaxHex => 0,
            InspectorTab::Problems => 1,
        };
        let store_tab = self.store.clone();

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
                            .on_click(move |idx, _w, cx| {
                                let target = if *idx == 0 {
                                    InspectorTab::SyntaxHex
                                } else {
                                    InspectorTab::Problems
                                };
                                store_tab.update(cx, |s, cx| {
                                    s.active_tab_mut().inspector_tab = target;
                                    cx.notify();
                                });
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
                InspectorTab::SyntaxHex => self.render_syntax_and_hex(cx).into_any_element(),
                InspectorTab::Problems => self.render_problems_tab(cx).into_any_element(),
            })
    }
}

fn render_bit_magnifier(
    view: &InspectView,
    base_addr: usize,
    node: &SyntaxNode,
) -> impl IntoElement {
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
                    el.child(StatusBadge::custom(
                        "Crosses 0x03 EBSP",
                        colors::ebsp_purple_dim(),
                        colors::ebsp_purple(),
                    ))
                }),
        )
        .child(
            div()
                .flex()
                .flex_wrap()
                .gap_2()
                .children(bytes.iter().enumerate().map(|(rel_idx, &byte_val)| {
                    let abs_byte = (slice_start + rel_idx) as u32;
                    let stream_byte = base_addr + slice_start + rel_idx;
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
                                .child(format!("{stream_byte:04x}:")),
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

fn compute_visible_nodes<'a>(tab: &SessionTab, view: &'a InspectView) -> Vec<&'a SyntaxNode> {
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
