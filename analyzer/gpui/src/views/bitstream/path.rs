use super::*;
use rust_i18n::t;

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
                        span_readout = Some(
                            if node.span.effective_bits == 0
                                && node.coding != wire_codec::BitCoding::Arithmetic
                            {
                                t!("hex_derived").into_owned()
                            } else if let Some(byte) =
                                projection.to_display(node.span.start.byte as usize)
                            {
                                format!(
                                    "{} · 0x{byte:06X}:{} · {} bit",
                                    projection.domain.label(),
                                    node.span.start.bit,
                                    node.span.effective_bits
                                )
                            } else {
                                t!(
                                    "bitstream_no_offset",
                                    domain = projection.domain.label(),
                                    bit = node.span.effective_bits
                                )
                                .into_owned()
                            },
                        );
                    }
                    breadcrumb = breadcrumb.child(item);
                }
            } else {
                breadcrumb = breadcrumb.child(BreadcrumbItem::new(t!("bitstream_select")));
            }
        } else {
            breadcrumb = breadcrumb.child(BreadcrumbItem::new(t!("bitstream_path")));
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
                (Some(c), Some(p), true) => {
                    t!("bitstream_changed", value = c, previous = p).into_owned()
                }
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
                t!("bitstream_locate", target = path).into_owned()
            } else {
                t!("bitstream_missing_path", path = path).into_owned()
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
                        .tooltip(t!("bitstream_unwatch"))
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
                    .child(t!("bitstream_watch")),
            )
            .children(items)
    }
}

impl BitstreamView {
    pub(super) fn toggle_comparison(&mut self, cx: &mut Context<Self>) {
        if self.comparison.take().is_some() {
            cx.notify();
            return;
        }
        let tab = self.services.engine.read(cx).active_tab();
        let (Some(tree), Some(node), Some(query)) = (
            tab.inspect_view.as_ref(),
            tab.selection.selected_node_id,
            tab.field_query(),
        ) else {
            return;
        };
        let session = tab.id;
        let view = Arc::downgrade(tree);
        let owner = Arc::new(());
        let current = Arc::downgrade(&owner);
        let task = cx.spawn(async move |this, cx| {
            let worker = current.clone();
            let Some(report) = cx
                .background_executor()
                .spawn(async move { query.run(|| worker.strong_count() == 0) })
                .await
            else {
                return;
            };
            let update = this.update(cx, |this, cx| {
                if let Some(request) = &mut this.comparison
                    && current.ptr_eq(&Arc::downgrade(&request.owner))
                    && this
                        .services
                        .engine
                        .read(cx)
                        .engine
                        .try_active_tab()
                        .is_some_and(|tab| request.matches(tab))
                {
                    request.result = Some(report);
                    cx.notify();
                }
            });
            if update.is_err() {
                tracing::debug!(
                    operation = "inspect.compare",
                    "inspector closed before delivery"
                );
            }
        });
        self.comparison = Some(ComparedField {
            owner,
            session,
            view,
            node,
            result: None,
            _task: task,
        });
        cx.notify();
    }
}

/// All cells use an exact path. Never infer equality from matching leaf names.
pub(super) fn comparison_strip(job: &ComparedField) -> gpui::Stateful<gpui::Div> {
    use analyzer_app::session_state::FieldPeer;
    let strip = div()
        .id("field-comparison-strip")
        .flex_none()
        .w_full()
        .flex()
        .items_center()
        .gap_3()
        .px_2()
        .py_2()
        .text_size(crate::design::metrics().small)
        .overflow_x_scroll()
        .whitespace_nowrap()
        .border_b_1()
        .border_color(colors::border())
        .bg(colors::bg_panel());
    let Some(report) = &job.result else {
        return strip.child(t!("bitstream_loading"));
    };
    let Some((first, rest)) = report.readings.split_first() else {
        return strip.child(t!("bitstream_no_comparison"));
    };
    let cell = |label: String, value: String, ink: gpui::Hsla| {
        let hint = format!("{}\n{label} · {value}", report.path);
        crate::components::readout(label.clone(), hint.clone())
            .tooltip(move |w, cx| Tooltip::new(hint.clone()).build(w, cx))
            .flex_none()
            .flex()
            .flex_col()
            .gap_1()
            .max_w(px(184.))
            .child(
                div()
                    .truncate()
                    .text_color(colors::text_secondary())
                    .child(label),
            )
            .child(
                div()
                    .truncate()
                    .font_weight(gpui::FontWeight::SEMIBOLD)
                    .text_color(ink)
                    .child(value),
            )
    };
    strip
        .child(cell(
            t!("bitstream_value").into_owned(),
            report.current.clone(),
            colors::accent(),
        ))
        .children(std::iter::once(first).chain(rest).map(|row| {
            let relation = match row.peer {
                FieldPeer::Previous => t!("bitstream_previous"),
                FieldPeer::Next => t!("bitstream_next"),
                FieldPeer::Candidate => t!("bitstream_candidate"),
            };
            let label = match (row.anchor, row.chunk) {
                (EntityAnchor::Frame(id), _) => format!("{relation} #{}", id.0),
                (_, Some(number)) => format!("{relation} Chunk #{number}"),
                _ => relation.into_owned(),
            };
            let Some(value) = row.value.as_deref() else {
                return cell(
                    label,
                    row.problem
                        .clone()
                        .unwrap_or_else(|| t!("bitstream_no_field").into_owned()),
                    colors::text_muted(),
                );
            };
            let changed = value != report.current;
            let bits = row
                .bits
                .filter(|&bits| bits > 0)
                .map(|bits| format!(" · {bits} bit"))
                .unwrap_or_default();
            cell(
                label,
                format!("{value}{bits}"),
                if changed {
                    colors::field()
                } else {
                    colors::text_primary()
                },
            )
        }))
}
