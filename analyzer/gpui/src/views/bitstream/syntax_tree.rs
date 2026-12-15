use super::*;

impl BitstreamView {
    pub(super) fn render_inspect_body(
        &mut self,
        view: &Arc<InspectView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let mono_font = cx.theme().mono_font_family.clone();
        let store = self.services.engine.read(cx);
        let tab = store.active_tab();
        let data_mode = tab.inspector_data_mode;
        let visible_nodes = tab.syntax_rows();
        let selected_node = tab
            .selection
            .selected_node_id
            .and_then(|id| view.tree.get(id));
        let row = selected_node.and_then(|n| {
            visible_nodes
                .iter()
                .position(|r| !r.enclosing && r.id == n.id)
        });
        let reveal_byte = self.reveal.update(tab, row, store.last_scroll.as_ref());
        if let Some(index) = row.filter(|_| reveal_byte.is_some()) {
            self.path_scroll.scroll_to_item(1);
            self.tree_scroll
                .scroll_to_item(index, ScrollStrategy::Center);
        }
        let parents: HashSet<_> = view.tree.nodes.iter().filter_map(|n| n.parent).collect();
        // Build RFC-style bit-layout bar for active scope (direct children of selected node or its parent)
        let scope_id = selected_node.and_then(|n| {
            if parents.contains(&n.id) {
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
                            FieldRole::Computed => colors::config(),
                            FieldRole::Scope => colors::keyframe(),
                            FieldRole::Stored => colors::field(),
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

        let services = self.services.clone();
        let tree_view = view.clone();
        let enclosing_view = tab.packet_branch.as_ref().map(|b| b.parent.clone());
        let tree_width = self.tree_width;
        let panel = cx.entity().downgrade();
        let scope_picker = crate::widgets::layers::LayerPicker::Tree {
            hidden_selection: selected_node.is_some() && row.is_none(),
        }
        .render(&self.services, tab.syntax_scope, tab.syntax_layers());
        let has_layout_blocks = !bit_layout_blocks.is_empty()
            && !(self.compact && tab.record_map_open && tab.can_map_record());
        let tree_pane =
            div()
                .id("syntax-outline")
                .role(gpui::Role::Tree)
                .aria_label("Bitstream syntax")
                .size_full()
                .border_1()
                .border_color(if self.focus_handle.is_focused(window) {
                    colors::accent()
                } else {
                    gpui::transparent_black()
                })
                .on_prepaint(move |bounds, window, _| {
                    let width = bounds.size.width;
                    if width != tree_width {
                        window.on_next_frame(move |_, cx| {
                            let _ = panel.update(cx, |panel, cx| {
                                panel.tree_width = width;
                                cx.notify();
                            });
                        });
                    }
                })
                .flex()
                .flex_col()
                .bg(colors::bg_panel())
                .child(
                    div()
                        .flex_none()
                        .h(px(36.))
                        .flex()
                        .items_center()
                        .justify_between()
                        .px_2()
                        .border_b_1()
                        .border_color(colors::border())
                        .id("syntax-layer-options")
                        .overflow_x_scroll()
                        .child(scope_picker)
                        .when(
                            tree_width > px(530.) * crate::design::current().text_size.factor(),
                            |el| {
                                el.child(div().text_xs().text_color(colors::text_muted()).child(
                                    format!("{} fields · local offsets", visible_nodes.len()),
                                ))
                            },
                        ),
                )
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
                                            colors::field_dim()
                                        } else {
                                            colors::bg_panel()
                                        })
                                        .border_1()
                                        .border_color(if is_sel { colors::field() } else { col })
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
                    gpui::uniform_list(
                        "syntax-tree-scroll",
                        visible_nodes.len(),
                        move |range, _, cx| {
                            let tab = services.engine.read(cx).active_tab();
                            range
                                .map(|index| {
                                    let row = visible_nodes[index];
                                    let owner = if row.enclosing {
                                        enclosing_view.as_ref().unwrap_or(&tree_view)
                                    } else {
                                        &tree_view
                                    };
                                    let node = &owner.tree.nodes[row.id.index()];
                                    div()
                                        .h(crate::design::metrics().row + px(2.))
                                        .w_full()
                                        .px_2()
                                        .py(px(1.))
                                        .child(render_syntax_row(
                                            &services, tab, owner, node, row, tree_width, cx,
                                        ))
                                        .into_any_element()
                                })
                                .collect()
                        },
                    )
                    .track_scroll(&self.tree_scroll)
                    .flex_1()
                    .min_h_0()
                    .w_full(),
                );

        let ebsp_set: HashSet<u32> = view.tree.ebsp_escapes.iter().copied().collect();
        let right_pane = self.render_right_data_pane(
            view,
            data_mode,
            selected_node,
            reveal_byte,
            &ebsp_set,
            window,
            cx,
        );
        let tab = self.services.engine.read(cx).active_tab();
        let damage = tab.damaged_length();
        let err_msg = damage
            .map(|(_, declared, available)| {
                format!(
                    "NAL length declares {declared} B · {available} B available · {} B missing",
                    declared - available as u64
                )
            })
            .or_else(|| view.error_message.clone())
            .filter(|_| damage.is_none() || !tab.record_map_open || !tab.can_map_record());

        let min_body = if self.compact {
            px(62.) + crate::design::metrics().row * 2.35
        } else {
            px(0.)
        };
        div()
            .flex_1()
            .min_h(min_body)
            .w_full()
            .flex()
            .flex_col()
            .when_some(err_msg, |el, err| {
                el.child(
                    crate::components::readout("syntax-error", err.clone())
                        .w_full()
                        .px_2()
                        .py_1()
                        .bg(colors::danger_dim())
                        .border_b_1()
                        .border_color(colors::danger())
                        .text_xs()
                        .text_color(colors::danger())
                        .truncate()
                        .child(err),
                )
            })
            .child(
                div().flex_1().min_h_0().w_full().child(
                    (if self.stacked {
                        v_resizable("inspector-tree-hex-vertical")
                    } else {
                        h_resizable("inspector-tree-hex-split")
                    })
                    .with_state(&self.splits[usize::from(self.stacked)])
                    .child(
                        resizable_panel()
                            .size_range(px(if self.stacked { 104. } else { 205. })..px(8000.))
                            .child(tree_pane),
                    )
                    .child(
                        resizable_panel()
                            .size_range(px(if self.stacked { 114. } else { 192. })..px(8000.))
                            .child(right_pane),
                    ),
                ),
            )
    }
}
