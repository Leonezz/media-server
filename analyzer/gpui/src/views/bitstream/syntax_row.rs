use super::*;
use rust_i18n::t;

pub(super) fn render_syntax_row(
    services: &AppServices,
    tab: &SessionState,
    view: &InspectView,
    node: &SyntaxNode,
    row: SyntaxRow,
    width: gpui::Pixels,
    cx: &App,
) -> impl IntoElement + use<> {
    use crate::components::outline;
    let mono = cx.theme().mono_font_family.clone();
    let m = crate::design::metrics();
    let width = width / crate::design::current().text_size.factor();
    let compact = width < px(350.);
    let nid = node.id;
    let enclosing = row.enclosing;
    let mounted = enclosing && tab.packet_branch.as_ref().is_some_and(|b| b.node == nid);
    let is_selected = !enclosing && tab.selection.selected_node_id == Some(nid);
    let is_scope = matches!(node.value, SyntaxValue::Group);
    let omitted_range = match node.value {
        SyntaxValue::OmittedRange {
            start_index,
            end_index,
            total,
        } => Some((start_index, end_index, total)),
        _ => None,
    };
    let is_omitted_range = omitted_range.is_some();
    let path = view.tree.node_path(nid);
    let name = if is_omitted_range && row.deferred {
        t!("guide_omitted_symbols").into_owned()
    } else {
        node.display_name().into_owned()
    };
    let packet = view.transport_packet(nid);
    let lazy_node =
        row.deferred || (!row.has_children && (packet.is_some() || view.expandable(nid)));
    let loading = !enclosing && tab.unit_loading(nid);
    let problem = if enclosing {
        None
    } else {
        tab.unit_problem(nid)
    };
    let expanded = if mounted {
        Some(true)
    } else if lazy_node {
        Some(loading)
    } else if row.has_children {
        Some(!tab.is_path_collapsed(view.target, &path))
    } else {
        None
    };
    let physical = tab.attachment_depth() == 0;
    let ctx_pinned = physical && tab.watched_fields.iter().any(|w| w == &path);
    let attachment = view.tree.attachments_for(nid).next();
    let disclosure = if mounted {
        AppCommand::LeavePacket
    } else if lazy_node {
        AppCommand::ExpandSyntaxNode(nid)
    } else {
        AppCommand::TogglePathCollapsed {
            target: view.target,
            path: path.clone(),
        }
    };
    let ctx_val = node.formatted_value();
    let bits = node.span.effective_bits;
    let length = outline::length(bits as usize, node.span.start.bit);
    let offset = format!("@{}:{}", node.span.start.byte, node.span.start.bit);
    let is_payload = view.transport_payload() == Some(nid) && row.has_children;
    let value = if is_payload {
        let unit = if tab.session.format.layout() == analyzer_core::RecordLayout::Samples {
            "MP4 box".into()
        } else {
            t!("bitstream_flv")
        };
        t!(
            "bitstream_units",
            unit = unit,
            count = view.transport_packet_nodes().count()
        )
        .into_owned()
    } else if let Some((_, false)) = packet {
        t!("bitstream_spans").into_owned()
    } else if let Some((start_index, end_index, total)) = omitted_range {
        let count = end_index.saturating_sub(start_index);
        if row.deferred {
            t!("bitstream_symbol_count", count = count).into_owned()
        } else if row.has_children {
            t!("bitstream_omitted_expanded", count = count, total = total).into_owned()
        } else {
            t!("bitstream_omitted_entries", count = count, total = total).into_owned()
        }
    } else if is_scope {
        String::new()
    } else {
        ctx_val.clone()
    };
    let meaning = if loading {
        t!("bitstream_loading_fields").into_owned()
    } else if let Some(message) = problem {
        message.to_owned()
    } else if is_omitted_range {
        if view.range_blocked(nid) {
            t!("bitstream_expand_blocked").into_owned()
        } else if lazy_node {
            t!("bitstream_expand_range").into_owned()
        } else {
            String::new()
        }
    } else {
        node.meaning.as_deref().unwrap_or("").to_owned()
    };
    let pos = if bits == 0 && node.coding == wire_codec::BitCoding::Arithmetic {
        t!("bitstream_arithmetic").into_owned()
    } else if bits == 0 {
        t!("bitstream_derived").into()
    } else {
        format!("{offset} · {length} · {bits} bits")
    };
    let mut hint = format!("{path}  {ctx_val}  {meaning}\n{pos}");
    let reading = analyzer_core::FieldExplanation::new(node);
    let description = reading.description();
    if !description.is_empty() {
        hint.push('\n');
        hint.push_str(&description);
    }
    if let Some(source) = reading.citation() {
        hint.push('\n');
        hint.push_str(&source);
    }
    if let Some(child) = attachment {
        hint.push('\n');
        hint.push_str(&t!(
            "bitstream_attachment_open",
            name = child.label,
            size = child.bytes.len()
        ));
    }
    let role_color = match node.role() {
        FieldRole::Opaque => colors::warning(),
        FieldRole::Transient => colors::text_muted(),
        FieldRole::Computed => colors::config(),
        _ => colors::text_primary(),
    };
    let error = problem.is_some() || (!is_omitted_range && node.status != NodeStatus::Ok);
    let svc_sel = services.clone();
    let svc_tog = services.clone();
    let svc_pin = services.clone();
    let svc_ctx = services.clone();
    let pin_path = path.clone();
    let ctx_path = path;
    let unit = tab.selection.lineage_stack.active_node().and_then(|n| {
        let id = n.sub_unit_id?;
        let frame = tab.session.frame(n.frame_id?)?;
        frame.sub_units.iter().position(|u| *u == id)
    });
    let ctx_actions = if physical {
        actions_for_syntax_node(node, &ctx_path, unit)
    } else {
        Vec::new()
    };
    let owner = attachments::TreeOwner::new(tab);
    let toggle_owner = owner.clone();
    let row_id = nid.index() * 2 + usize::from(enclosing);
    let show_len = !compact || value.is_empty();
    // Share only the space left after indentation and byte positions.
    // Short values need no more than their text, long ones can use the
    // extra room when the inspector is widened.
    let fields = div()
        .min_w_0()
        .flex_1()
        .flex()
        .items_center()
        .gap(px(4.))
        .child(
            div()
                .min_w_0()
                .flex_1()
                .flex()
                .items_center()
                .gap_2()
                .overflow_hidden()
                .when(attachment.is_some(), |el| {
                    el.child(
                        Icon::new(IconName::FileCode)
                            .xsmall()
                            .text_color(colors::field()),
                    )
                })
                .child(
                    div()
                        .font_family(mono.clone())
                        .min_w_0()
                        .truncate()
                        .when(is_scope || expanded.is_some(), |el| {
                            el.font_weight(gpui::FontWeight::SEMIBOLD)
                        })
                        .text_color(if error {
                            colors::danger()
                        } else if is_selected {
                            colors::accent()
                        } else if is_omitted_range {
                            colors::text_secondary()
                        } else {
                            role_color
                        })
                        .child(name),
                )
                .when(
                    !meaning.is_empty() && (!compact || is_scope || loading || error),
                    |el| {
                        el.child(
                            div()
                                .min_w_0()
                                .truncate()
                                .text_color(colors::text_muted())
                                .child(meaning),
                        )
                    },
                ),
        )
        .when(!value.is_empty(), |el| {
            el.child(
                div()
                    .flex_none()
                    .max_w(gpui::relative(if compact { 0.50 } else { 0.70 }))
                    .font_family(mono.clone())
                    .truncate()
                    .text_color(if error {
                        colors::danger()
                    } else if is_omitted_range {
                        colors::text_muted()
                    } else {
                        colors::field()
                    })
                    .child(value),
            )
        });
    outline::item(("syn-node", row_id), hint, is_selected, row.depth, expanded)
        .when(error, |el| el.border_color(colors::danger()))
        .on_click(move |_, w, cx| {
            if !owner.current(&svc_sel, cx) {
                return;
            }
            if enclosing {
                svc_sel.dispatch(AppCommand::LeavePacket, Some(w), cx);
            }
            svc_sel.dispatch(AppCommand::SelectSyntaxNode(nid), Some(w), cx);
        })
        .child(outline::indent(row.depth, width))
        .when_some(expanded, |el, open| {
            el.child(
                outline::disclosure(("toggle-syn-node", row_id), open).on_click(move |_, w, cx| {
                    cx.stop_propagation();
                    if !toggle_owner.current(&svc_tog, cx) {
                        return;
                    }
                    if enclosing && !mounted {
                        svc_tog.dispatch(AppCommand::LeavePacket, Some(w), cx);
                    }
                    svc_tog.dispatch(disclosure.clone(), Some(w), cx);
                }),
            )
        })
        .when(expanded.is_none(), |el| {
            el.child(div().flex_none().w(m.icon + px(2.)))
        })
        .child(fields)
        .when(width >= px(590.) && bits > 0, |el| {
            el.child(
                div()
                    .flex_none()
                    .min_w(m.small * 5.8)
                    .text_right()
                    .font_family(mono.clone())
                    .text_color(colors::text_muted())
                    .child(offset),
            )
        })
        .when(show_len, |el| {
            el.child(
                div()
                    .flex_none()
                    .min_w(m.small * 3.6)
                    .text_right()
                    .font_family(mono)
                    .text_color(colors::text_secondary())
                    .child(length),
            )
        })
        .when(physical && (!compact || ctx_pinned), |el| {
            el.child(
                div()
                    .id(("pin-node", row_id))
                    .role(gpui::Role::Button)
                    .aria_label(if ctx_pinned {
                        t!("bitstream_unwatch_field")
                    } else {
                        t!("bitstream_watch_field")
                    })
                    .flex_none()
                    .size(m.icon + px(2.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_color(if ctx_pinned {
                        colors::warning()
                    } else {
                        colors::text_muted()
                    })
                    .opacity(
                        if ctx_pinned || is_selected || crate::design::current().high_contrast {
                            1.
                        } else {
                            0.52
                        },
                    )
                    .hover(|el| el.opacity(1.).text_color(colors::accent()))
                    .tooltip(move |w, cx| {
                        Tooltip::new(gpui::SharedString::from(if ctx_pinned {
                            t!("bitstream_unwatch_field")
                        } else {
                            t!("bitstream_watch_field")
                        }))
                        .build(w, cx)
                    })
                    .on_click(move |_, w, cx| {
                        cx.stop_propagation();
                        if enclosing {
                            svc_pin.dispatch(AppCommand::LeavePacket, Some(w), cx);
                        }
                        svc_pin.dispatch(
                            AppCommand::ToggleWatchPath(pin_path.clone()),
                            Some(w),
                            cx,
                        );
                    })
                    .child(
                        Icon::new(if ctx_pinned {
                            IconName::StarOff
                        } else {
                            IconName::Star
                        })
                        .xsmall(),
                    ),
            )
        })
        .context_menu(move |mut menu, _window, _cx| {
            if !ctx_actions.is_empty() {
                for act in &ctx_actions {
                    let svc = svc_ctx.clone();
                    let action_target = act.target.clone();
                    menu = menu.item(PopupMenuItem::new(act.label.clone()).on_click(
                        move |_, w, cx| {
                            svc.dispatch(
                                AppCommand::ExecuteSemanticAction(action_target.clone()),
                                Some(w),
                                cx,
                            );
                        },
                    ));
                }
                menu = menu.separator();
            }
            if physical {
                let svc_w = svc_ctx.clone();
                let watch_path = ctx_path.clone();
                menu = menu.item(
                    PopupMenuItem::new(if ctx_pinned {
                        t!("bitstream_unwatch_field")
                    } else {
                        t!("bitstream_watch_field")
                    })
                    .on_click(move |_, w, cx| {
                        svc_w.dispatch(
                            AppCommand::ToggleWatchPath(watch_path.clone()),
                            Some(w),
                            cx,
                        );
                    }),
                );
            }
            let copy_path = ctx_path.clone();
            let copy_val = ctx_val.clone();
            menu.item(
                PopupMenuItem::new(t!("bitstream_copy_path")).on_click(move |_, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(copy_path.clone()));
                }),
            )
            .item(
                PopupMenuItem::new(t!("bitstream_copy_value")).on_click(move |_, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(copy_val.clone()));
                }),
            )
        })
}
