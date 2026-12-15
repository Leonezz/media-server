use super::*;

pub(super) fn render_syntax_row(
    services: &AppServices,
    tab: &SessionState,
    view: &InspectView,
    node: &SyntaxNode,
    row: SyntaxRow,
    width: gpui::Pixels,
    cx: &App,
) -> impl IntoElement + use<> {
    let mono_font = cx.theme().mono_font_family.clone();
    let total_bits = view.raw_bytes.len().saturating_mul(8).max(1) as f32;
    let target = view.target;
    let has_children = row.has_children;
    let enclosing = row.enclosing;
    let mounted = enclosing
        && tab
            .packet_branch
            .as_ref()
            .is_some_and(|b| b.node == node.id);
    let is_selected = !enclosing && tab.selection.selected_node_id == Some(node.id);
    let is_scope = matches!(node.value, SyntaxValue::Group);

    let full_path = view.tree.node_path(node.id);
    let packet = view.transport_packet(node.id);
    let lazy_packet = !has_children && packet.is_some();
    let is_collapsed = lazy_packet || tab.is_path_collapsed(view.target, &full_path);
    let is_pinned = tab.watched_fields.iter().any(|w| w == &full_path);

    let role_color = match node.role() {
        FieldRole::Transient => colors::text_muted(),
        FieldRole::Computed => colors::config(),
        FieldRole::Scope => colors::keyframe(),
        FieldRole::Stored => colors::text_primary(),
    };
    let status_border = match node.status {
        NodeStatus::Ok => {
            if is_selected {
                colors::field()
            } else {
                colors::bg_panel()
            }
        }
        NodeStatus::Truncated | NodeStatus::Invalid => colors::danger(),
    };
    let raw_value = node.formatted_value();
    let span_offset_str = if node.span.effective_bits == 0 {
        "derived".to_owned()
    } else {
        format!("@{}:{}", node.span.start.byte, node.span.start.bit)
    };
    let bits_str = format!("{}b", node.span.effective_bits);
    // Reserve columns for the largest @byte:bit and bit count in the view.
    // These are minima: a wider font or a truncated field may need more room.
    let byte_digits = view.raw_bytes.len().max(1).ilog10() + 1;
    let bit_digits = view.raw_bytes.len().saturating_mul(8).max(1).ilog10() + 1;
    let offset_width = rems(((byte_digits + 3) as f32 * 0.5).max(3.125));
    let bits_width = rems(((bit_digits + 1) as f32 * 0.5 + 0.5).max(2.25));
    let start_bit = (node.span.start.byte as f32) * 8.0 + (node.span.start.bit as f32);
    let end_bit = (node.span.end.byte as f32) * 8.0 + (node.span.end.bit as f32);
    let span_start_frac = (start_bit / total_bits).clamp(0.0, 0.96);
    let span_width_frac = (((end_bit - start_bit).max(1.0)) / total_bits).clamp(0.04, 1.0);
    let depth_count = row.depth.min(if width < px(450.) {
        3
    } else if width < px(650.) {
        5
    } else {
        9
    });
    let indent = if width < px(620.) { px(3.) } else { px(8.) };
    let nid = node.id;
    let svc_sel = services.clone();
    let svc_tog = services.clone();
    let svc_pin = services.clone();
    let svc_ctx = services.clone();
    let disclosure = if mounted {
        AppCommand::LeavePacket
    } else if lazy_packet {
        AppCommand::ExpandTransportPacket(nid)
    } else {
        AppCommand::TogglePathCollapsed {
            target,
            path: full_path.clone(),
        }
    };
    let pin_path = full_path.clone();
    let label = if full_path.is_empty() {
        node.display_name().into_owned()
    } else {
        full_path.clone()
    };
    let position = if node.span.effective_bits == 0 {
        "derived".to_owned()
    } else {
        format!(
            "byte {}, bit {} · {} bits",
            node.span.start.byte, node.span.start.bit, node.span.effective_bits
        )
    };
    let hint = format!("{label}  ·  {raw_value}  ·  {position}");
    let ctx_path = full_path;
    let ctx_val = raw_value.clone();
    // The offset already has a dedicated column. Keep the packet number
    // readable alongside the fragment action, even in a narrow inspector.
    let display_value = if packet.is_some() {
        format!("{} B", node.span.byte_range().len())
    } else {
        raw_value
    };
    let ctx_pinned = is_pinned;
    let transport_action = if view.transport_payload() == Some(nid) && has_children {
        let count = view.transport_packet_nodes().count();
        let verb = if is_collapsed { "Expand" } else { "Collapse" };
        let unit = if count == 1 { "packet" } else { "packets" };
        Some((
            format!("{verb} {count} FLV {unit}"),
            "Show or hide the FLV packets inside this field. Partial packets span HTTP records.",
            disclosure.clone(),
        ))
    } else if let Some((_, false)) = packet {
        Some((
            if mounted {
                "Collapse tag"
            } else {
                "Expand tag"
            }
            .to_owned(),
            "This packet spans HTTP chunks. Expand its complete media syntax here.",
            disclosure.clone(),
        ))
    } else {
        None
    };
    let ctx_actions = actions_for_syntax_node(node);

    let bar_w = 44.0f32;
    let seg_x = (span_start_frac * bar_w).min(bar_w - 3.0);
    let seg_w = (span_width_frac * bar_w).clamp(3.0, bar_w - seg_x);

    let row_id = nid.index() * 2 + usize::from(enclosing);
    div()
        .id(("syn-node", row_id))
        .role(gpui::Role::TreeItem)
        .aria_label(hint.clone())
        .aria_selected(is_selected)
        .aria_level(row.depth + 1)
        .when(has_children || lazy_packet || mounted, |el| {
            el.aria_expanded(mounted || (has_children && !is_collapsed))
        })
        .tooltip(move |w, cx| Tooltip::new(hint.clone()).build(w, cx))
        .w_full()
        .h(crate::design::metrics().row)
        .px_2()
        .rounded_sm()
        .bg(if is_selected {
            colors::field_dim()
        } else if is_scope {
            colors::bg_surface()
        } else {
            colors::bg_panel()
        })
        .border_1()
        .border_color(status_border)
        .when(!is_selected, |el| {
            el.hover(|style| style.bg(colors::bg_elevated()))
        })
        .flex()
        .items_center()
        .justify_between()
        .gap_2()
        .text_xs()
        .cursor_pointer()
        .on_click(move |_ev, window, cx| {
            if enclosing {
                svc_sel.dispatch(AppCommand::LeavePacket, Some(window), cx);
            }
            svc_sel.dispatch(AppCommand::SelectSyntaxNode(nid), Some(window), cx);
        })
        .child(
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .flex()
                .items_center()
                .gap_1()
                .when(depth_count > 0, |el| {
                    el.child(
                        div()
                            .w(indent * depth_count as f32)
                            .flex_none()
                            .h(px(15.))
                            .border_r_1()
                            .border_color(colors::border_bright()),
                    )
                })
                .child(
                    div()
                        .w(px(16.))
                        .flex_none()
                        .flex()
                        .items_center()
                        .justify_center()
                        .when(has_children || lazy_packet, |el| {
                            el.child(
                                div()
                                    .id(("syn-toggle", row_id))
                                    .p(px(1.))
                                    .rounded_sm()
                                    .text_color(colors::text_secondary())
                                    .on_click(move |_ev, window, cx| {
                                        cx.stop_propagation();
                                        if enclosing && !mounted {
                                            svc_tog.dispatch(
                                                AppCommand::LeavePacket,
                                                Some(window),
                                                cx,
                                            );
                                        }
                                        svc_tog.dispatch(disclosure.clone(), Some(window), cx);
                                    })
                                    .child(
                                        Icon::new(if is_collapsed {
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
                        .bg(role_color),
                )
                .child(
                    div()
                        .font_family(mono_font.clone())
                        .font_weight(if is_scope {
                            gpui::FontWeight::SEMIBOLD
                        } else {
                            gpui::FontWeight::NORMAL
                        })
                        .text_color(role_color)
                        .truncate()
                        .when(packet.is_some(), |el| el.flex_none())
                        .child(node.display_name().into_owned()),
                )
                .when(!is_scope || packet.is_some(), |el| {
                    el.child(
                        div()
                            .font_family(mono_font.clone())
                            .text_color(colors::field())
                            .truncate()
                            .child(display_value),
                    )
                })
                .when_some(transport_action, |row, (label, tooltip, action)| {
                    let svc = services.clone();
                    row.child(
                        Button::new(("http-packets", row_id))
                            .xsmall()
                            .compact()
                            .outline()
                            .label(label)
                            .tooltip(tooltip)
                            .on_click(move |_, window, cx| {
                                cx.stop_propagation();
                                if enclosing && !mounted {
                                    svc.dispatch(AppCommand::LeavePacket, Some(window), cx);
                                }
                                svc.dispatch(action.clone(), Some(window), cx);
                            }),
                    )
                })
                .when_some(node.meaning.as_deref().map(str::to_owned), |el, meaning| {
                    el.child(StatusBadge::custom(
                        meaning,
                        colors::bg_elevated(),
                        colors::config(),
                    ))
                }),
        )
        .child(
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap_2()
                .when(width >= px(680.), |el| {
                    el.child(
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
                                    .bg(if is_selected {
                                        colors::field()
                                    } else {
                                        role_color
                                    }),
                            ),
                    )
                })
                .when(width >= px(390.), |el| {
                    el.child(
                        div()
                            .flex_none()
                            .min_w(offset_width)
                            .whitespace_nowrap()
                            .font_family(mono_font.clone())
                            .text_right()
                            .text_color(colors::text_muted())
                            .child(span_offset_str),
                    )
                })
                .child(
                    div()
                        .flex_none()
                        .min_w(bits_width)
                        .whitespace_nowrap()
                        .font_family(mono_font)
                        .text_center()
                        .child(StatusBadge::new(bits_str)),
                )
                .child(
                    div()
                        .id(("pin-node", row_id))
                        .tooltip(move |window, cx| {
                            Tooltip::new(if is_pinned {
                                "Unpin from Watch"
                            } else {
                                "Pin to Watch"
                            })
                            .build(window, cx)
                        })
                        .p(px(2.))
                        .rounded_sm()
                        .text_color(if is_pinned {
                            colors::warning()
                        } else {
                            colors::text_muted()
                        })
                        .on_click(move |_ev, window, cx| {
                            cx.stop_propagation();
                            if enclosing {
                                svc_pin.dispatch(AppCommand::LeavePacket, Some(window), cx);
                            }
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
            let svc_w = svc_ctx.clone();
            let watch_path = ctx_path.clone();
            menu = menu.item(
                PopupMenuItem::new(if ctx_pinned {
                    "Unpin from Watch"
                } else {
                    "Pin to Watch"
                })
                .on_click(move |_, w, cx| {
                    svc_w.dispatch(AppCommand::ToggleWatchPath(watch_path.clone()), Some(w), cx);
                }),
            );
            let copy_path = ctx_path.clone();
            let copy_val = ctx_val.clone();
            menu.item(
                PopupMenuItem::new("Copy Field Path").on_click(move |_, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(copy_path.clone()));
                }),
            )
            .item(PopupMenuItem::new("Copy Value").on_click(move |_, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(copy_val.clone()));
            }))
        })
}
