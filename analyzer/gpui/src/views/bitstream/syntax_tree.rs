use super::*;
use rust_i18n::t;

fn project_rows(tab: &analyzer_app::SessionState) -> Vec<SyntaxRow> {
    #[cfg(feature = "diagnostics")]
    let span = tracing::trace_span!(target: "analyzer::perf", "Project syntax",
        session = tab.id.0, rows = tracing::field::Empty)
    .entered();
    let rows = tab.syntax_rows();
    #[cfg(feature = "diagnostics")]
    span.record("rows", rows.len());
    rows
}

impl BitstreamView {
    pub(super) fn render_inspect_body(
        &mut self,
        view: &Arc<InspectView>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let store = self.services.engine.read(cx);
        let tab = store.active_tab();
        let data_mode = tab.inspector_data_mode;
        let visible_nodes = project_rows(tab);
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
        let hidden = selected_node.is_some() && row.is_none();
        let scope = tab.syntax_scope;
        let path = self.services.clone();
        let fold = self.services.clone();
        let reveal = self.services.clone();
        let tree_width = self.tree_width;
        let panel = cx.entity().downgrade();
        let tree_pane = div()
            .id("syntax-outline")
            .role(gpui::Role::Tree)
            .aria_label(t!("bitstream_syntax_tree"))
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
                toolbar("syntax-layer-options")
                    .px_2()
                    .bg(colors::deck())
                    .child(
                        div()
                            .flex_none()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(t!("bitstream_tree")),
                    )
                    .when(tree_width > px(554.), |el| {
                        el.child(
                            div().text_color(colors::text_muted()).child(
                                t!("bitstream_rows", count = visible_nodes.len()).into_owned(),
                            ),
                        )
                    })
                    .child(div().flex_1())
                    .when(hidden, |el| {
                        el.child(
                            action("reveal-current")
                                .outline()
                                .label(t!("bitstream_reveal"))
                                .tooltip(t!("bitstream_hidden"))
                                .on_click(move |_, w, cx| {
                                    reveal.dispatch(AppCommand::RevealSyntaxField, Some(w), cx)
                                }),
                        )
                    })
                    .when(tab.can_compare_field(), |el| {
                        el.child(
                            toggle(tool("compare-same-field"), self.comparison.is_some())
                                .label(t!("bitstream_compare"))
                                .tooltip(t!("bitstream_compare_hint"))
                                .on_click(cx.listener(|this, _, _, cx| this.toggle_comparison(cx))),
                        )
                    })
                    .when(selected_node.is_some(), |el| {
                        el.child(
                            toggle(tool("syntax-path-only"), scope.path_only)
                                .label(if scope.path_only {
                                    t!("bitstream_full")
                                } else {
                                    t!("bitstream_path_only")
                                })
                                .tooltip(t!("bitstream_path_hint"))
                                .on_click(move |_, w, cx| {
                                    path.dispatch(
                                        AppCommand::SetSyntaxScope(analyzer_app::SyntaxScope {
                                            path_only: !scope.path_only,
                                            ..scope
                                        }),
                                        Some(w),
                                        cx,
                                    )
                                }),
                        )
                    })
                    .when(!scope.path_only, |el| {
                        el.child(
                            icon_button(
                                "fold-roots",
                                IconName::ChevronUp,
                                t!("bitstream_collapse"),
                            )
                            .on_click(move |_, w, cx| {
                                fold.dispatch(AppCommand::FoldSyntaxRoots, Some(w), cx)
                            }),
                        )
                    }),
            )
            .children(self.comparison.as_ref().map(path::comparison_strip))
            .child(self.outline_rows(view, visible_nodes, cx));

        let right_pane =
            self.render_right_data_pane(view, data_mode, selected_node, reveal_byte, window, cx);
        let tab = self.services.engine.read(cx).active_tab();
        let damage = tab.damaged_length();
        let err_msg = damage
            .map(|(_, declared, available)| {
                t!(
                    "bitstream_nal_short",
                    declared = declared,
                    available = available,
                    missing = declared - available as u64
                )
                .into_owned()
            })
            .or_else(|| tab.inspect_error.clone())
            .or_else(|| view.error_message.clone())
            .filter(|_| damage.is_none() || !tab.record_map_open || !tab.can_map_record());
        // One coverage summary drives every view. A failed parse never claims validation.
        let partial_msg = view.coverage_summary().map(|summary| {
            let entries = summary.coverage.omitted_entries;
            let ranges = summary.coverage.omitted_ranges;
            if view.expansion_limited() {
                return t!(
                    "bitstream_partial_limited",
                    entries = entries,
                    ranges = ranges
                )
                .into_owned();
            }
            let failed = summary.decode == analyzer_core::DecodeState::Failed;
            if ranges > 0 && !summary.coverage.budget_exhausted && !failed && view.has_unit_pages()
            {
                return t!("bitstream_folded_fields").into_owned();
            }
            let coverage = match (ranges > 0, summary.coverage.budget_exhausted, failed) {
                (true, true, false) => {
                    t!("bitstream_partial_both", entries = entries, ranges = ranges)
                }
                (true, true, true) => {
                    t!(
                        "bitstream_partial_both_failed",
                        entries = entries,
                        ranges = ranges
                    )
                }
                (true, false, false) => {
                    t!(
                        "bitstream_partial_omitted",
                        entries = entries,
                        ranges = ranges
                    )
                }
                (true, false, true) => {
                    t!(
                        "bitstream_partial_omitted_failed",
                        entries = entries,
                        ranges = ranges
                    )
                }
                (false, _, false) => t!("bitstream_partial_budget"),
                (false, _, true) => t!("bitstream_partial_budget_failed"),
            };
            coverage.into_owned()
        });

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
            .when_some(partial_msg, |el, msg| {
                el.child(
                    crate::components::readout("syntax-partial-coverage", msg.clone())
                        .w_full()
                        .px_2()
                        .py_1()
                        .bg(colors::bg_surface())
                        .border_b_1()
                        .border_color(colors::border())
                        .text_xs()
                        .text_color(colors::text_secondary())
                        .truncate()
                        .child(msg),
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
                            .when(!self.stacked && self.area_width > px(397.), |panel| {
                                panel.size(
                                    (self.area_width
                                        * crate::design::layout::Workspace::TREE_FRACTION)
                                        .max(px(205.)),
                                )
                            })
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

    fn outline_rows(
        &self,
        view: &Arc<InspectView>,
        visible_nodes: Vec<SyntaxRow>,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        let services = self.services.clone();
        let tree_view = view.clone();
        let tab = services.engine.read(cx).active_tab();
        let enclosing_view = tab.packet_branch.as_ref().map(|b| b.parent.clone());
        let tree_width = self.tree_width;
        let scale = crate::design::current().text_size.factor();
        let logical_width = tree_width / scale;
        let columns = if logical_width >= px(590.) {
            370.
        } else if logical_width >= px(350.) {
            236.
        } else {
            172.
        };
        let deepest = visible_nodes
            .iter()
            .enumerate()
            .max_by_key(|(_, row)| row.depth)
            .map(|(index, _)| index);
        gpui::uniform_list(
            "syntax-tree-scroll",
            visible_nodes.len(),
            move |range, _, cx| {
                #[cfg(feature = "diagnostics")]
                let _batch = tracing::trace_span!(target: "analyzer::perf", "Syntax rows",
                    first = range.start, rows = range.len(), total = visible_nodes.len())
                .entered();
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
                            .h(crate::design::metrics().row)
                            .w(tree_width.max(
                                crate::components::outline::indent_width(row.depth, logical_width)
                                    + px(columns * scale),
                            ))
                            .child(render_syntax_row(
                                &services, tab, owner, node, row, tree_width, cx,
                            ))
                            .into_any_element()
                    })
                    .collect()
            },
        )
        .with_width_from_item(deepest)
        .with_horizontal_sizing_behavior(gpui::ListHorizontalSizingBehavior::Unconstrained)
        .track_scroll(&self.tree_scroll)
        .flex_1()
        .min_h_0()
        .w_full()
    }

    /// Timing mounts the very same virtual outline, with no hex canvas,
    /// duplicate node identities or timing-specific copy of the parse tree.
    pub(super) fn timing_outline(
        &mut self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let store = self.services.engine.read(cx);
        let tab = store.active_tab();
        let panel = cx.weak_entity();
        let width = self.tree_width;
        let shell = div()
            .id("timing-outline")
            .role(gpui::Role::Tree)
            .aria_label(t!("bitstream_syntax"))
            .size_full()
            .flex()
            .flex_col()
            .bg(colors::bg_panel())
            .on_prepaint(move |bounds, w, _| {
                if width != bounds.size.width {
                    w.on_next_frame(move |_, cx| {
                        let _ = panel.update(cx, |this, cx| {
                            this.tree_width = bounds.size.width;
                            cx.notify();
                        });
                    });
                }
            });
        let Some(view) = tab.inspect_view.as_ref() else {
            return shell.child(
                div()
                    .p_3()
                    .text_size(crate::design::metrics().small)
                    .text_color(colors::text_secondary())
                    .child(
                        tab.inspect_error
                            .clone()
                            .unwrap_or_else(|| t!("bitstream_syntax_empty").into()),
                    ),
            );
        };
        let rows = project_rows(tab);
        let selected = tab.selection.selected_node_id;
        let row = rows
            .iter()
            .position(|r| !r.enclosing && Some(r.id) == selected);
        if self
            .reveal
            .update(tab, row, store.last_scroll.as_ref())
            .is_some()
            && let Some(row) = row
        {
            self.tree_scroll.scroll_to_item(row, ScrollStrategy::Center);
        }
        let hidden = selected.is_some() && row.is_none();
        let services = self.services.clone();
        let m = crate::design::metrics();
        let (title, caption) = match selected.and_then(|id| view.tree.get(id)) {
            Some(node) => {
                let value = node.formatted_value();
                let mut title = node.display_name().into_owned();
                if !value.is_empty() {
                    title.push_str("  ·  ");
                    title.push_str(&value);
                }
                let span = crate::components::outline::length(
                    node.span.effective_bits as usize,
                    node.span.start.bit,
                );
                let mut caption = format!(
                    "@{}:{}  ·  {span}",
                    node.span.start.byte, node.span.start.bit
                );
                if let Some(meaning) = node.meaning.as_deref() {
                    caption.push_str("  ·  ");
                    caption.push_str(meaning);
                }
                (title, caption)
            }
            None => (
                t!("bitstream_visible_nodes", count = rows.len()).into_owned(),
                t!("bitstream_select_details").into_owned(),
            ),
        };
        let hint = format!("{title}\n{caption}");
        shell
            .when_some(
                attachments::controls(&self.services, tab),
                |el, controls| el.child(toolbar("timing-attachments").child(controls)),
            )
            .child(
                div()
                    .flex_none()
                    .w_full()
                    .h(m.toolbar)
                    .px_2()
                    .bg(colors::bg_surface())
                    .border_b_1()
                    .border_color(colors::border())
                    .flex()
                    .items_center()
                    .justify_between()
                    .text_size(crate::design::metrics().small)
                    .text_color(colors::text_secondary())
                    .child(div().min_w_0().truncate().child(view.label.clone()))
                    .when(hidden, |bar| {
                        bar.child(
                            crate::components::tool("reveal-timing-field")
                                .label(t!("bitstream_reveal"))
                                .on_click(move |_, w, cx| {
                                    services.dispatch(AppCommand::RevealSyntaxField, Some(w), cx)
                                }),
                        )
                    }),
            )
            .child(self.outline_rows(view, rows, cx))
            .child(
                div()
                    .id("timing-field-readout")
                    .tooltip(move |w, cx| Tooltip::new(hint.clone()).build(w, cx))
                    .flex_none()
                    .h(m.row * 2.2)
                    .border_t_1()
                    .border_color(colors::border())
                    .px_2()
                    .flex()
                    .flex_col()
                    .justify_center()
                    .gap_1()
                    .text_size(m.small)
                    .child(div().truncate().text_color(colors::accent()).child(title))
                    .child(
                        div()
                            .truncate()
                            .text_color(colors::text_secondary())
                            .child(caption),
                    ),
            )
            .when(self.focus_handle.is_focused(window), |el| {
                el.text_color(colors::text_primary())
            })
    }
}
