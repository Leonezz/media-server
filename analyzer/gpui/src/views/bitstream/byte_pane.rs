use super::*;

impl BitstreamView {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn render_right_data_pane(
        &mut self,
        view: &InspectView,
        data_mode: InspectorDataMode,
        selected_node: Option<&SyntaxNode>,
        reveal_byte: Option<usize>,
        ebsp_set: &HashSet<u32>,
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
            ByteBacking::Reassembled { source_ranges, .. } => {
                format!("Reassembled · {} fragments · local", source_ranges.len())
            }
            ByteBacking::Redacted { .. } => "Control transcript · local".into(),
            ByteBacking::Http { kind, .. } if show_text => format!(
                "{} · {} · {} B",
                domain.label(),
                kind.label(),
                view.raw_bytes.len()
            ),
            _ => format!("{} · {} B", domain.label(), bytes.source.len()),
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
                    ebsp_set,
                };
                p.render(&ctx, window, cx)
            }
            None => div().into_any_element(),
        };

        let svc_txt = self.services.clone();
        let svc_hex = self.services.clone();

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
            .bg(colors::bg_canvas())
            .flex()
            .flex_col()
            .child(
                div()
                    .h(px(36.))
                    .flex_none()
                    .w_full()
                    .px_2()
                    .bg(colors::bg_surface())
                    .border_b_1()
                    .border_color(colors::border())
                    .flex()
                    .items_center()
                    .justify_between()
                    .text_xs()
                    .id("byte-source-options")
                    .overflow_x_scroll()
                    .child(if alt.is_some() {
                        crate::components::segmented(
                            "byte-domain",
                            "Hex source",
                            domain,
                            &[
                                ("Media", ByteDomain::Media),
                                ("HTTP Rx", ByteDomain::Received),
                            ],
                            move |source, w, cx| {
                                source_service.dispatch(
                                    AppCommand::SetByteDomain(source),
                                    Some(w),
                                    cx,
                                )
                            },
                        )
                        .flex_none()
                    } else {
                        div()
                            .min_w_0()
                            .truncate()
                            .text_color(colors::text_secondary())
                            .child(backing_label)
                    })
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .when(view.payload_kind == PayloadKind::EbspNal, |el| {
                                el.child(StatusBadge::custom(
                                    "EBSP 0x03 Tracked",
                                    colors::escape_dim(),
                                    colors::escape(),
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
}
