use super::*;
use rust_i18n::t;

impl BitstreamView {
    pub(super) fn render_right_data_pane(
        &mut self,
        view: &Arc<InspectView>,
        data_mode: InspectorDataMode,
        selected_node: Option<&SyntaxNode>,
        reveal_byte: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let is_text = view.payload_kind == PayloadKind::TextUtf8;
        let show_text = is_text && data_mode == InspectorDataMode::Auto;

        let tab = self.services.engine.read(cx).active_tab();
        let bytes = tab.byte_projection(view);
        let domain = bytes.domain;
        let alt = bytes.alternative;
        let backing_label = match &view.backing {
            ByteBacking::Decoded { bytes } => {
                t!("bitstream_attachment_bytes", size = bytes.len()).into_owned()
            }
            ByteBacking::Reassembled { source_ranges, .. } => {
                t!("bitstream_assembled", count = source_ranges.len()).into_owned()
            }
            ByteBacking::Redacted { .. } => t!("bitstream_control").into(),
            ByteBacking::Transport { kind, .. } if show_text => format!(
                "{} · {} · {} B",
                domain.label(),
                kind.label,
                view.raw_bytes.len()
            ),
            _ => format!(
                "{} · {} B",
                match domain {
                    ByteDomain::Media => t!("bitstream_media_stream"),
                    ByteDomain::Local => t!("bitstream_local"),
                    _ => domain.label(),
                },
                bytes.source.len()
            ),
        };
        let local = tab.selection.selected_byte_offset.or_else(|| {
            let node = selected_node?;
            (node.span.effective_bits > 0).then(|| node.span.byte_range().start)
        });
        let backing_label = if let Some((file, at)) = bytes
            .to_display(local.unwrap_or(0))
            .and_then(|offset| bytes.source.relative_file_position(offset))
        {
            let name = file.display();
            t!("bitstream_file", location = name, offset = at : {:X}, size = backing_label)
                .into_owned()
        } else {
            backing_label
        };
        let layout = self.hex_layout;
        let inline_bits = self.inline_bits;
        let height = self.hex_height;
        let panel = cx.entity().downgrade();
        let presenter = cx
            .global::<PresenterRegistry>()
            .inspector_for(view, data_mode);
        let body = match presenter {
            Some(p) => {
                let ctx = InspectorRenderContext {
                    services: &self.services,
                    view,
                    bytes,
                    columns: layout.columns,
                    ascii: layout.ascii,
                    inline_bits: self.inline_bits,
                    pane_height: height,
                    hex_scroll_handle: &self.hex_scroll_handle,
                    selected_node,
                    text_scroll_handle: &self.text_scroll,
                    selected_byte: self
                        .services
                        .engine
                        .read(cx)
                        .active_tab()
                        .selection
                        .selected_byte_offset,
                    reveal_byte,
                };
                p.render(&ctx, window, cx)
            }
            None => div().into_any_element(),
        };

        let svc_mode = self.services.clone();
        let source_service = self.services.clone();
        div()
            .size_full()
            .track_focus(&self.hex_focus)
            .border_1()
            .border_color(if self.hex_focus.is_focused(window) {
                colors::accent()
            } else {
                gpui::transparent_black()
            })
            .on_prepaint(move |bounds, window, _| {
                let fresh = HexLayout::for_width(bounds.size.width);
                let inline = bounds.size.height >= px(152.) + crate::design::metrics().row * 5.;
                if fresh != layout || inline_bits != inline || height != bounds.size.height {
                    window.on_next_frame(move |_, cx| {
                        let _ = panel.update(cx, |panel, cx| {
                            panel.hex_layout = fresh;
                            panel.hex_height = bounds.size.height;
                            panel.inline_bits = inline;
                            panel.reveal = InspectorReveal::default();
                            cx.notify();
                        });
                    });
                }
            })
            .bg(colors::bg_panel())
            .flex()
            .flex_col()
            .child(
                toolbar("byte-options")
                    .px_2()
                    .bg(colors::deck())
                    .child(
                        div()
                            .flex_none()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .child(if show_text {
                                t!("bitstream_raw")
                            } else if domain == ByteDomain::Local {
                                "Hex".into()
                            } else {
                                t!("bitstream_hex")
                            }),
                    )
                    .when(alt.is_some() && !show_text, |el| {
                        let wire = if [Some(domain), alt].contains(&Some(ByteDomain::Sent)) {
                            ByteDomain::Sent
                        } else {
                            ByteDomain::Received
                        };
                        el.child(
                            crate::components::segmented(
                                "byte-domain",
                                t!("bitstream_address"),
                                domain,
                                &[
                                    (t!("bitstream_media"), ByteDomain::Media),
                                    (wire.label(), wire),
                                ],
                                move |source, w, cx| {
                                    source_service.dispatch(
                                        AppCommand::SetByteDomain(source),
                                        Some(w),
                                        cx,
                                    )
                                },
                            )
                            .flex_none(),
                        )
                    })
                    .child(
                        div()
                            .id("inspector-byte-source")
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_color(colors::text_secondary())
                            .when(alt.is_none() || show_text, |el| {
                                el.role(gpui::Role::Label)
                                    .aria_label(backing_label.clone())
                                    .child(backing_label)
                            }),
                    )
                    .when(is_text, |el| {
                        el.child(
                            crate::components::segmented(
                                "inspector-data-mode",
                                t!("bitstream_format"),
                                data_mode,
                                &[
                                    (t!("bitstream_text"), InspectorDataMode::Auto),
                                    ("Hex".into(), InspectorDataMode::ForceHex),
                                ],
                                move |mode, w, cx| {
                                    svc_mode.dispatch(
                                        AppCommand::SetInspectorDataMode(mode),
                                        Some(w),
                                        cx,
                                    )
                                },
                            )
                            .flex_none(),
                        )
                    })
                    .when(!show_text, |el| {
                        el.child(
                            icon_button("byte-locate", IconName::LocateFixed, t!("bitstream_jump"))
                                .on_click(move |_, w, cx| {
                                    w.dispatch_action(Box::new(crate::actions::GoToByte), cx)
                                }),
                        )
                    }),
            )
            .child(body)
    }
}
