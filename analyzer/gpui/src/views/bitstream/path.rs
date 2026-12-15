use super::*;

impl BitstreamView {
    pub(super) fn render_breadcrumb_bar(&self, tab: &SessionState) -> impl IntoElement {
        let mut breadcrumb = Breadcrumb::new();
        let mut span_readout: Option<String> = None;

        if let Some(view) = &tab.inspect_view {
            let projection = tab.byte_projection(view);
            if let Some(branch) = &tab.packet_branch {
                for id in branch.parent.tree.ancestors_and_self(branch.node) {
                    let name = branch.parent.tree.nodes[id.index()]
                        .display_name()
                        .into_owned();
                    let svc = self.services.clone();
                    breadcrumb = breadcrumb.child(BreadcrumbItem::new(name).on_click(
                        move |_, window, cx| {
                            svc.dispatch(AppCommand::LeavePacket, Some(window), cx);
                            svc.dispatch(AppCommand::SelectSyntaxNode(id), Some(window), cx);
                        },
                    ));
                }
            }
            let target_id = tab.selection.selected_node_id;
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
                            .text_color(colors::field())
                            .font_weight(gpui::FontWeight::SEMIBOLD);
                        span_readout = Some(if node.span.effective_bits == 0 {
                            "Derived · no bytes".to_string()
                        } else if let Some(byte) =
                            projection.to_display(node.span.start.byte as usize)
                        {
                            format!(
                                "{} · 0x{byte:06x}:{} · {}b",
                                projection.domain.label(),
                                node.span.start.bit,
                                node.span.effective_bits
                            )
                        } else {
                            format!(
                                "No {} offset · {}b",
                                projection.domain.label(),
                                node.span.effective_bits
                            )
                        });
                    }
                    breadcrumb = breadcrumb.child(item);
                }
            } else {
                breadcrumb = breadcrumb.child(BreadcrumbItem::new("Select a field or byte"));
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
                    .id("inspector-path")
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .items_center()
                    .overflow_x_scroll()
                    .track_scroll(&self.path_scroll)
                    .whitespace_nowrap()
                    .text_xs()
                    .child(breadcrumb.flex_none())
                    // A separate end target keeps the selected leaf in sight
                    // even when the entire breadcrumb exceeds the viewport.
                    .child(div().flex_none().w(px(1.))),
            )
            .when_some(span_readout, |el, txt| {
                el.child(
                    crate::components::readout("breadcrumb-span", txt.clone())
                        .flex_none()
                        .whitespace_nowrap()
                        .text_xs()
                        .text_color(colors::text_muted())
                        .child(txt),
                )
            })
    }

    pub(super) fn render_sticky_watch(&self, tab: &SessionState) -> impl IntoElement + use<> {
        let items = tab.watched_fields.iter().enumerate().map(|(idx, path)| {
            let node = tab
                .inspect_view
                .as_ref()
                .and_then(|v| v.tree.find_by_path(path));
            let current = node.map(|n| n.formatted_value());
            let previous = tab.prev_watch_values.get(path);
            let changed = matches!((&current, previous), (Some(c), Some(p)) if c != p);
            let value = match (current, previous, changed) {
                (Some(c), Some(p), true) => format!("{c} (Δ from {p})"),
                (Some(c), _, _) => c,
                _ => "—".to_owned(),
            };
            let select = self.services.clone();
            let unpin = self.services.clone();
            let path = path.clone();
            let label = node
                .map(|n| n.display_name().into_owned())
                .unwrap_or_else(|| path.clone());
            let tooltip = if node.is_some() {
                format!("Reveal {path}")
            } else {
                format!("{path} is unavailable")
            };
            let row = KeyValueRow::new(format!("{label} ="), value).accent(if changed {
                colors::warning()
            } else {
                colors::field()
            });
            div()
                .flex_none()
                .flex()
                .items_center()
                .child(
                    div()
                        .id(("watch-chip", idx))
                        .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
                        .when_some(node.map(|n| n.id), |el, id| {
                            el.cursor_pointer().on_click(move |_, window, cx| {
                                select.dispatch(AppCommand::SelectSyntaxNode(id), Some(window), cx);
                            })
                        })
                        .child(row),
                )
                .child(
                    Button::new(("watch-remove", idx))
                        .ghost()
                        .xsmall()
                        .icon(IconName::X)
                        .tooltip("Unpin from Watch")
                        .on_click(move |_, window, cx| {
                            unpin.dispatch(
                                AppCommand::ToggleWatchPath(path.clone()),
                                Some(window),
                                cx,
                            );
                        }),
                )
        });
        div()
            .id("inspector-watch")
            .w_full()
            .px_2()
            .py(px(3.))
            .bg(colors::bg_panel())
            .border_b_1()
            .border_color(colors::border())
            .flex()
            .items_center()
            .overflow_x_scroll()
            .gap_1()
            .child(
                div()
                    .text_xs()
                    .text_color(colors::text_muted())
                    .child("Watch"),
            )
            .children(items)
    }
}
