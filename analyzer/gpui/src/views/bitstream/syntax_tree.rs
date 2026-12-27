use super::*;
use rust_i18n::t;

fn child_error(tree: &wire_codec::SyntaxTree, failure: wire_codec::ChildFailure) -> Option<String> {
    match failure {
        wire_codec::ChildFailure::Node(id) => {
            let node = tree.get(id)?;
            Some(
                t!(
                    "bitstream_child_error",
                    field = tree.logical_node_path(id),
                    bit = node.span.start.to_wire_bits()
                )
                .into_owned(),
            )
        }
        wire_codec::ChildFailure::Diagnostic(position) => {
            Some(t!("bitstream_child_diagnostic", bit = position.to_wire_bits()).into_owned())
        }
        wire_codec::ChildFailure::Omitted => Some(t!("bitstream_omitted_child_error").into_owned()),
    }
}

// A failed child outranks an unsupported tool on a valid parent, even
// when the decoder could not retain a node or a diagnostic for the child.
fn syntax_error(
    view: &InspectView,
    coverage: Option<analyzer_core::CoverageSummary>,
) -> Option<String> {
    let record = view.error_message.as_ref();
    if let Some(analyzer_core::InspectMessage::Invalid(message)) = record {
        return Some(message.clone());
    }
    coverage
        .filter(|s| s.decode == analyzer_core::DecodeState::Failed)
        .and_then(|summary| {
            summary
                .coverage
                .failed_child
                .and_then(|failure| child_error(&view.tree, failure))
                .or_else(|| view.first_invalid_unit().map(str::to_owned))
        })
        .or_else(|| record.map(ToString::to_string))
}

/// The outer list is indexed, not parsed. Only the active branch owns a
/// syntax arena. Keep the arena's ids, byte origin and budgets unchanged.
struct OutlineRows {
    local: Vec<SyntaxRow>,
    source: bool,
    header: bool,
    packets: bool,
    item_count: usize,
    active: Option<usize>,
    only_path: bool,
}

impl OutlineRows {
    fn new(tab: &SessionState, mut local: Vec<SyntaxRow>) -> Self {
        let session = &tab.session;
        let view = tab.inspect_view.as_ref();
        let physical = view.and_then(|v| match &v.backing {
            ByteBacking::StreamSlice { layer_range, .. } if tab.packet_branch.is_none() => {
                Some(layer_range)
            }
            _ => None,
        });
        // A decoded attachment or a separate wire transcript has its own
        // address space. Never synthesize a continuous file range for it.
        let source = physical.is_some();
        let header = session
            .container_header_range
            .as_ref()
            .is_some_and(|r| !r.is_empty());
        let packets = !session.packets.is_empty();
        let active = physical.and_then(|range| {
            let contains =
                |r: &std::ops::Range<usize>| r.start <= range.start && range.end <= r.end;
            if header
                && session
                    .container_header_range
                    .as_ref()
                    .is_some_and(contains)
            {
                return Some(0);
            }
            let frame = tab.inspected_frame().and_then(|id| session.frame(id));
            let index = if packets {
                let owns = |id: &analyzer_core::PacketId| {
                    session.packet(*id).is_some_and(|p| contains(&p.byte_range))
                };
                tab.inspected_packet()
                    .filter(owns)
                    .or_else(|| {
                        session
                            .enclosing_packet(frame?)
                            .map(|(id, _)| id)
                            .filter(owns)
                    })
                    .or_else(|| {
                        tab.selection
                            .lineage_stack
                            .active_node()?
                            .packet_id
                            .filter(owns)
                    })
                    .or_else(|| frame?.packet_ids.iter().copied().find(owns))?
                    .0
            } else {
                frame.filter(|f| contains(&f.byte_range))?.id.0
            };
            Some(index as usize + usize::from(header))
        });
        let only_path = tab.syntax_scope.path_only;
        let item_count = if !source || tab.source_folded {
            0
        } else if only_path {
            usize::from(active.is_some())
        } else {
            usize::from(header)
                + if packets {
                    session.packets.len()
                } else {
                    session.frames.len()
                }
        };
        if source {
            for row in &mut local {
                row.depth += 1 + usize::from(active.is_some());
            }
        }
        Self {
            local,
            source,
            header,
            packets,
            item_count,
            active,
            only_path,
        }
    }

    fn len(&self) -> usize {
        usize::from(self.source) + self.item_count + self.local.len()
    }

    fn start(&self) -> usize {
        if !self.source {
            return 0;
        }
        1 + self
            .active
            .map_or(0, |i| if self.only_path { 1 } else { i + 1 })
    }

    fn position(&self, id: NodeId) -> Option<usize> {
        self.local
            .iter()
            .position(|row| !row.enclosing && row.id == id)
            .map(|i| self.start() + i)
    }

    fn local_row(&self, index: usize) -> Option<SyntaxRow> {
        index
            .checked_sub(self.start())
            .and_then(|i| self.local.get(i).copied())
    }

    fn item_index(&self, index: usize) -> Option<usize> {
        if index == 0 || index >= self.len() || self.local_row(index).is_some() {
            return None;
        }
        if self.only_path {
            return self.active;
        }
        Some(
            index
                - 1
                - if index >= self.start() {
                    self.local.len()
                } else {
                    0
                },
        )
    }

    fn entry(
        &self,
        tab: &SessionState,
        index: usize,
    ) -> Option<(String, std::ops::Range<usize>, EntityAnchor)> {
        let session = &tab.session;
        if index == 0 && self.header {
            return Some((
                t!("syntax_source_header").into_owned(),
                session.container_header_range.clone()?,
                EntityAnchor::ContainerHeader,
            ));
        }
        let at = index.checked_sub(usize::from(self.header))?;
        if self.packets {
            let p = session.packets.get(at)?;
            Some((
                p.summary.clone(),
                p.byte_range.clone(),
                EntityAnchor::Packet(p.id),
            ))
        } else {
            let frame = session.frames.get(at)?;
            Some((
                format!("T{} · #{}  {}", frame.track_id.0, frame.id.0, frame.summary),
                frame.byte_range.clone(),
                EntityAnchor::Frame(frame.id),
            ))
        }
    }

    fn outer_row(
        &self,
        index: usize,
        tab: &SessionState,
        services: &AppServices,
        width: gpui::Pixels,
    ) -> gpui::AnyElement {
        use crate::components::outline;
        let depth = usize::from(index != 0);
        let (label, range, expanded, action, disclosure) = if index == 0 {
            (
                tab.title.clone(),
                0..tab.session.source.len(),
                !tab.source_folded,
                AppCommand::ToggleSyntaxSource,
                AppCommand::ToggleSyntaxSource,
            )
        } else {
            let Some(item) = self.item_index(index) else {
                return div().into_any_element();
            };
            let Some((label, range, anchor)) = self.entry(tab, item) else {
                return div().into_any_element();
            };
            let current = self.active == Some(item);
            let show = AppCommand::SelectAnchor(anchor);
            let toggle = if current {
                AppCommand::ToggleSyntaxRecord
            } else {
                show.clone()
            };
            let action = if current && anchor == tab.selection.anchor {
                toggle.clone()
            } else {
                show
            };
            (label, range, current && !tab.record_folded, action, toggle)
        };
        let size = crate::components::bytes(range.len());
        let hint = format!("{label} · 0x{:X}–0x{:X} · {size}", range.start, range.end);
        let dispatch = |command: AppCommand| {
            let owner = attachments::TreeOwner::new(tab);
            let services = services.clone();
            move |_: &gpui::ClickEvent, w: &mut Window, cx: &mut App| {
                cx.stop_propagation();
                if owner.current(&services, cx) {
                    services.dispatch(command.clone(), Some(w), cx);
                }
            }
        };
        outline::item(("source-item", index), hint, false, depth, Some(expanded))
            .on_click(dispatch(action))
            .child(outline::indent(depth, width))
            .child(
                outline::disclosure(("source-disclosure", index), expanded)
                    .on_click(dispatch(disclosure)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_color(if expanded {
                        colors::accent()
                    } else {
                        colors::text_primary()
                    })
                    .font_weight(gpui::FontWeight::MEDIUM)
                    .child(label),
            )
            .child(
                div()
                    .flex_none()
                    .text_color(colors::text_secondary())
                    .child(size),
            )
            .into_any_element()
    }
}

fn project_rows(tab: &analyzer_app::SessionState) -> OutlineRows {
    #[cfg(feature = "diagnostics")]
    let span = tracing::trace_span!(target: "analyzer::perf", "Project syntax",
        session = tab.id.0, rows = tracing::field::Empty)
    .entered();
    let rows = OutlineRows::new(tab, tab.syntax_rows());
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
        let row = selected_node.and_then(|n| visible_nodes.position(n.id));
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
        let top = self.tree_scroll.clone();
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
                    .when(visible_nodes.source, |el| {
                        el.child(
                            icon_button("tree-top", IconName::ArrowUp, t!("syntax_source_top"))
                                .on_click(move |_, w, _| {
                                    top.scroll_to_item(0, ScrollStrategy::Center);
                                    w.refresh();
                                }),
                        )
                    })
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
            .child(self.outline_rows(view, visible_nodes, None, cx));

        let right_pane =
            self.render_right_data_pane(view, data_mode, selected_node, reveal_byte, window, cx);
        let tab = self.services.engine.read(cx).active_tab();
        let damage = tab.damaged_length();
        let coverage = view.coverage_summary();
        let err_msg = damage
            .map(|(_, lengths)| {
                t!(
                    "bitstream_payload_short",
                    declared = lengths.declared_bytes.value,
                    available = lengths.available_bytes.value,
                    missing = lengths.missing_bytes.value
                )
                .into_owned()
            })
            .or_else(|| tab.inspect_error.clone())
            .or_else(|| syntax_error(view, coverage))
            // Damage may already be displayed on the record map.
            .filter(|_| damage.is_none() || !tab.record_map_open || !tab.can_map_record());
        // The error banner already reports a failed nested parse.
        let ranges = coverage.filter(|s| {
            s.decode == analyzer_core::DecodeState::Unsupported || s.coverage.has_unexpanded_data()
        });
        let partial_msg = ranges.map(|summary| {
            let entries = summary.coverage.omitted_entries;
            if summary.decode == analyzer_core::DecodeState::Unsupported {
                let mut facts = vec![t!("bitstream_partial_unsupported").into_owned()];
                if entries != 0 {
                    facts.push(t!("bitstream_partial_folded", count = entries).into_owned());
                }
                if summary.coverage.opaque_ranges != 0 {
                    facts.push(
                        t!(
                            "bitstream_partial_opaque",
                            count = summary.coverage.opaque_ranges
                        )
                        .into_owned(),
                    );
                }
                if view.expansion_limited() || summary.coverage.budget_exhausted {
                    facts.push(t!("bitstream_partial_limited_output").into_owned());
                }
                return facts.join(" · ");
            }
            let ranges = summary.coverage.omitted_ranges;
            let opaque = summary.coverage.opaque_ranges;
            if opaque > 0 || summary.coverage.failed_child.is_some() {
                // The parent survived. Its folded entries need not precede
                // this error, so do not infer validation from their order.
                let mut facts = Vec::new();
                if opaque > 0 {
                    facts.push(t!("bitstream_partial_opaque", count = opaque).into_owned());
                }
                if ranges > 0 {
                    facts.push(t!("bitstream_partial_folded", count = entries).into_owned());
                }
                if summary.coverage.budget_exhausted || view.expansion_limited() {
                    facts.push(t!("bitstream_partial_limited_output").into_owned());
                }
                return facts.join(" · ");
            }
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
        visible_nodes: OutlineRows,
        keep_visible: Option<usize>,
        cx: &Context<Self>,
    ) -> impl IntoElement + use<> {
        use crate::components::slots::RowScroll;
        use gpui_kit::component::scroll::Scrollbar;
        let services = self.services.clone();
        let tree_view = view.clone();
        let tab = services.engine.read(cx).active_tab();
        let enclosing_view = tab.packet_branch.as_ref().map(|b| b.parent.clone());
        let tree_width = (self.tree_width - Scrollbar::width()).max(px(0.));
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
            .local
            .iter()
            .enumerate()
            .max_by_key(|(_, row)| row.depth)
            .map(|(index, _)| index + visible_nodes.start());
        let list = gpui::uniform_list(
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
                        let Some(row) = visible_nodes.local_row(index) else {
                            return visible_nodes.outer_row(index, tab, &services, logical_width);
                        };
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
        .size_full();
        div()
            .relative()
            .flex_1()
            .min_h_0()
            .w_full()
            .pr(Scrollbar::width())
            .when_some(keep_visible, |el, row| {
                // Opening the time calculation can shrink this list. Check the
                // previous viewport before the list measures the new one, and
                // leave a reader who scrolled away from the selection alone.
                let handle = self.tree_scroll.clone();
                el.on_prepaint(move |bounds, _, _| {
                    let base = handle.0.borrow().base_handle.clone();
                    let height = crate::design::metrics().row;
                    let y = base.offset().y + height * row;
                    if y >= px(0.)
                        && y + height <= base.bounds().size.height
                        && y + height > bounds.size.height
                    {
                        handle.scroll_to_item(row, ScrollStrategy::Nearest);
                    }
                })
            })
            .child(list)
            .child(RowScroll::scrollbar("syntax-vertical", &self.tree_scroll))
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
        let row = selected.and_then(|id| rows.position(id));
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
        let field = selected.and_then(|id| view.tree.get(id));
        let (title, caption) = match field {
            Some(node) => {
                let value = node.formatted_value();
                let mut title = node.display_name().into_owned();
                if !value.is_empty() {
                    title.push_str("  ·  ");
                    title.push_str(&value);
                }
                let mut caption = if node.span.effective_bits == 0 {
                    if node.coding == wire_codec::BitCoding::Arithmetic {
                        t!("bitstream_arithmetic").into_owned()
                    } else {
                        t!("hex_derived").into_owned()
                    }
                } else {
                    let projection = tab.byte_projection(view);
                    let range = projection.describe_field(node.span.byte_range());
                    format!(
                        "{} bit · {} · {} · {}",
                        node.span.effective_bits,
                        projection.domain.label(),
                        range,
                        t!(
                            "inspector_local_position",
                            byte = node.span.start.byte,
                            bit = node.span.start.bit
                        )
                    )
                };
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
        // The ruler represents the active parse buffer. A field's physical
        // source can be fragmented or decoded and is described separately.
        let total = view.raw_bytes.len();
        let local = field
            .filter(|node| node.span.effective_bits > 0)
            .map(|node| node.span.byte_range())
            .filter(|r| !r.is_empty() && r.end <= total && r.len() < total);
        let path = field.and_then(|node| node.parent).map(|id| {
            view.tree
                .ancestors_and_self(id)
                .into_iter()
                .filter_map(|n| view.tree.get(n))
                .map(|n| n.display_name().into_owned())
                .collect::<Vec<_>>()
                .join(" › ")
        });
        let mut hint = path.as_ref().map_or_else(
            || format!("{title}\n{caption}"),
            |p| format!("{p}\n{title}\n{caption}"),
        );
        if let Some(range) = &local {
            hint.push('\n');
            hint.push_str(&t!(
                "inspector_local_range",
                start = range.start,
                end = range.end,
                total = total
            ));
        }
        shell
            .when_some(
                attachments::controls(&self.services, tab),
                |el, controls| el.child(toolbar("timing-attachments").child(controls)),
            )
            .when(hidden, |el| {
                el.child(
                    toolbar("timing-reveal").child(
                        crate::components::tool("reveal-timing-field")
                            .label(t!("bitstream_reveal"))
                            .on_click(move |_, w, cx| {
                                services.dispatch(AppCommand::RevealSyntaxField, Some(w), cx)
                            }),
                    ),
                )
            })
            .child(self.outline_rows(view, rows, row, cx))
            .child(
                div()
                    .id("timing-field-readout")
                    .relative()
                    .tooltip(move |w, cx| Tooltip::new(hint.clone()).build(w, cx))
                    .flex_none()
                    .h(m.row * if path.is_some() { 3. } else { 2.2 })
                    .border_t_1()
                    .border_color(colors::border())
                    .px_2()
                    .flex()
                    .flex_col()
                    .justify_center()
                    .gap_1()
                    .text_size(m.small)
                    .when_some(local, |el, r| {
                        el.child(
                            div()
                                .absolute()
                                .top_0()
                                .left_0()
                                .w_full()
                                .h(px(3.))
                                .overflow_hidden()
                                .bg(colors::border())
                                .child(
                                    div()
                                        .absolute()
                                        .h_full()
                                        .min_w(px(1.))
                                        .bg(colors::accent())
                                        .left(gpui::relative(r.start as f32 / total as f32))
                                        .w(gpui::relative(r.len() as f32 / total as f32)),
                                ),
                        )
                    })
                    .when_some(path, |el, path| {
                        el.child(
                            div()
                                .truncate()
                                .text_color(colors::text_secondary())
                                .child(path),
                        )
                    })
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

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_core::FrameId;

    #[test]
    fn omitted_child_error_does_not_need_a_retained_field() {
        let tree = wire_codec::SyntaxTree::default();
        assert_eq!(
            child_error(&tree, wire_codec::ChildFailure::Node(NodeId(0))),
            None
        );
        assert_eq!(
            child_error(&tree, wire_codec::ChildFailure::Omitted).as_deref(),
            Some(t!("bitstream_omitted_child_error").as_ref())
        );
    }

    #[test]
    fn a_unit_failure_without_a_retained_diagnostic_still_has_a_banner() {
        use analyzer_core::{FrameKind, InspectMessage, inspect_lineage_node};

        let bytes = include_bytes!("../../../../decode/tests/audio.mp4").as_slice();
        let session = analyzer_inputs::Inputs::from_bytes("audio.mp4", bytes.into(), None).unwrap();
        let frame = session
            .frames
            .iter()
            .find(|frame| {
                frame.kind == FrameKind::Audio && frame.codec == analyzer_inputs::codecs::EAC3
            })
            .unwrap();
        let unit = session.sub_unit(frame.sub_units[0]).unwrap();
        let stack = session.resolve_lineage(EntityAnchor::Frame(frame.id));
        let mut parent = inspect_lineage_node(&session, stack.active_node().unwrap()).unwrap();
        let region = parent.region_for_unit(&session, unit.id).unwrap();
        let inspect = crate::playback().unit_inspector(&session, unit.id).unwrap();
        let mut detail = inspect(&session, unit, None, &mut || false).unwrap();
        detail.error_message = Some(InspectMessage::Invalid("bad unit".into()));
        for outer in [
            None,
            Some(InspectMessage::Unsupported {
                summary: "unsupported tool".into(),
                cause: yams_diagnostics::reason!("test.tool"),
            }),
        ] {
            parent.error_message = outer;
            let view = parent
                .with_unit_page(&session, region, detail.clone())
                .unwrap();
            let summary = view.coverage_summary().unwrap();
            assert!(summary.coverage.failed_child.is_none());
            assert_eq!(
                syntax_error(&view, Some(summary)).as_deref(),
                Some("bad unit")
            );
        }
    }

    #[test]
    fn source_outline_mounts_the_active_sample_only_in_its_enclosing_packet() {
        let bytes = include_bytes!("../../../../decode/tests/audio.mp4").as_slice();
        let session = analyzer_inputs::Inputs::from_bytes("audio.mp4", bytes.into(), None).unwrap();
        let (mut engine, _) =
            analyzer_app::WorkspaceEngine::new(vec![("audio".into(), None, session)]);
        let frame = FrameId(3);
        engine.reduce(AppCommand::OpenInView {
            view: analyzer_app::AnalysisView::Bitstream,
            anchor: EntityAnchor::Frame(frame),
        });
        let tab = engine.active_tab();
        let (packet, _) = tab
            .session
            .enclosing_packet(tab.session.frame(frame).unwrap())
            .unwrap();
        let rows = project_rows(tab);
        assert!(rows.source);
        assert!(rows.local.iter().all(|r| (2..=3).contains(&r.depth)));
        assert_eq!(rows.item_count, tab.session.packets.len());
        assert_eq!(rows.len(), rows.local.len() + rows.item_count + 1);
        let at = rows
            .position(tab.selection.selected_node_id.unwrap())
            .unwrap();
        let mut packets = Vec::new();
        for i in 1..rows.len() {
            if let Some(item) = rows.item_index(i) {
                let (_, bytes, anchor) = rows.entry(tab, item).unwrap();
                assert!(!bytes.is_empty());
                if i + 1 == at {
                    assert_eq!(anchor, EntityAnchor::Packet(packet));
                }
                packets.push(anchor);
            } else {
                assert!(rows.local_row(i).is_some());
            }
        }
        assert!(
            packets.iter().copied().eq(tab
                .session
                .packets
                .iter()
                .map(|p| EntityAnchor::Packet(p.id)))
        );
        let before = tab.current_position();
        engine.reduce(AppCommand::ToggleSyntaxRecord);
        assert_eq!(project_rows(engine.active_tab()).len(), 1 + packets.len());
        engine.reduce(AppCommand::ToggleSyntaxSource);
        assert_eq!(project_rows(engine.active_tab()).len(), 1);
        engine.reduce(AppCommand::RevealSyntaxField);
        assert_eq!(engine.active_tab().current_position(), before);
        assert_eq!(project_rows(engine.active_tab()).len(), rows.len());
        engine.reduce(AppCommand::SelectAnchor(packets[0]));
        let tab = engine.active_tab();
        assert_eq!(project_rows(tab).active, Some(0));
        assert!(tab.syntax_rows().iter().all(|r| r.depth <= 1));
    }
}
