use super::*;

/// Share the same complete readout between the pointer and accessibility
/// clients. Column widths may hide a clock, and some inputs have no clock.
pub(super) fn frame_description(
    frame: &MediaFrame,
    badge: &str,
    timing: &analyzer_app::TimingPoint,
    bytes: usize,
) -> String {
    use std::fmt::Write;
    let kind = match badge {
        "Δ" => "Non-key video · Slice type unavailable",
        "Mix" => "Mixed slice types",
        "KEY" => "Key picture",
        "CFG" => "Configuration",
        "AUD" => "Audio",
        "META" => "Metadata",
        "SIG" => "Signaling",
        other => other,
    };
    let mut label = format!(
        "Frame #{} · {kind} · {}",
        frame.id.0,
        frame.codec.short_name()
    );
    if let Some(dts) = timing.dts {
        write!(label, " · DTS {}", analyzer_app::format_micros(dts)).unwrap();
    }
    if let Some(pts) = timing.pts {
        write!(label, " · PTS {}", analyzer_app::format_micros(pts)).unwrap();
    } else if timing.dts.is_none() {
        label.push_str(" · No media timestamp");
    }
    if let Some(poc) = timing.poc {
        write!(label, " · POC {poc}").unwrap();
    }
    if timing.damaged {
        label.push_str(" · Damaged");
    } else if timing.propagated {
        label.push_str(" · Affected by earlier damage");
    }
    write!(label, " · {bytes} bytes").unwrap();
    label
}

impl RecordList {
    pub(super) fn render_container_header_row(
        &self,
        row_idx: usize,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let store = self.services.engine.read(cx);
        let tab = store.active_tab();
        let Some(range) = tab.session.container_header_range.clone() else {
            return div().into_any_element();
        };
        let is_selected = tab.selection.anchor == EntityAnchor::ContainerHeader;
        let fmt_label = tab.session.format.short_label();
        let svc = self.services.clone();

        let mono_font = cx.theme().mono_font_family.clone();
        let left = div()
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .gap(px(4.))
            .child(div().w(px(28.)).flex_none())
            .child(
                div()
                    .w(px(54.))
                    .flex_none()
                    .font_family(mono_font.clone())
                    .text_color(colors::text_muted())
                    .child("#HDR"),
            )
            .child(
                div()
                    .text_color(colors::text_primary())
                    .truncate()
                    .child(format!("{fmt_label} header")),
            );
        let right = div()
            .min_w(px(68.))
            .flex_none()
            .font_family(mono_font)
            .text_right()
            .text_color(colors::text_secondary())
            .child(format!("{} B", range.len()));

        RowSlot::new(
            ("hdr-row", row_idx),
            format!("{fmt_label} header · {} bytes", range.len()),
            left,
            right,
        )
        .selected(is_selected)
        .on_click(move |_ev, window, cx| {
            svc.dispatch(
                AppCommand::SelectAnchor(EntityAnchor::ContainerHeader),
                Some(window),
                cx,
            );
        })
        .into_any_element()
    }

    pub(super) fn render_frame_row(
        &self,
        row_idx: usize,
        frame_id: FrameId,
        matched: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let store = self.services.engine.read(cx);
        let tab = store.active_tab();
        let Some(frame) = tab.session.frame(frame_id) else {
            return div().into_any_element();
        };

        let is_selected = tab.inspected_frame() == Some(frame_id);
        let is_expanded = tab.expanded_frame == Some(frame_id);
        let frame_idx = frame_id.0 as usize;
        let marker = frame_marker(tab, frame_idx);

        let severity = if frame.is_corrupted {
            Some(DiagnosticSeverity::Error)
        } else {
            tab.session.frame_severity(frame_id)
        };
        let total_drill = FrameChildren::new(&tab.session, frame).len();

        let frame_tok = cx
            .global::<PresenterRegistry>()
            .style
            .resolve(&StyleTarget::Frame {
                kind: frame.kind,
                severity,
                is_propagated: frame.is_error_propagated,
            });
        let kind_label = analyzer_app::frame_badge(&tab.session, frame);
        let badge = if severity == Some(DiagnosticSeverity::Error) {
            StatusBadge::new(kind_label).danger()
        } else if frame.is_error_propagated || severity == Some(DiagnosticSeverity::Warning) {
            StatusBadge::new(kind_label).warn()
        } else {
            StatusBadge::custom(
                kind_label,
                if matches!(
                    frame.kind,
                    analyzer_core::FrameKind::VideoKey | analyzer_core::FrameKind::VideoDelta
                ) {
                    colors::picture(kind_label)
                } else {
                    frame_tok.accent
                }
                .opacity(0.24),
                colors::text_primary(),
            )
        }
        .fixed_w(badge_width());

        let columns = self.columns.get();
        let Some(timing) = analyzer_app::TimingPoint::new(&tab.session, frame.id) else {
            return div().into_any_element();
        };
        let value = |us: Option<i64>| {
            us.map(|us| {
                analyzer_app::format_micros(us)
                    .trim_end_matches(" ms")
                    .to_owned()
            })
            .unwrap_or_else(|| "—".into())
        };
        let dts_ms = value(timing.dts);
        let pts_ms = value(timing.pts);
        let byte_len = tab.session.frame_byte_len(frame.id);
        let hint =
            gpui::SharedString::from(frame_description(frame, kind_label, &timing, byte_len));
        let mono_font = cx.theme().mono_font_family.clone();

        let svc_sel = self.services.clone();
        let svc_exp = self.services.clone();
        let svc_menu = self.services.clone();

        let left = columns.identity(
            disclosure(
                row_idx,
                total_drill,
                is_expanded,
                svc_exp,
                AppCommand::ToggleExpandedFrame(frame_id),
            ),
            div()
                .font_family(mono_font.clone())
                .text_color(if marker.is_some() {
                    colors::config()
                } else if is_selected {
                    colors::text_primary()
                } else {
                    colors::text_secondary()
                })
                .when(marker.is_some(), |el| {
                    el.flex().flex_col().text_size(px(11.)).line_height(px(12.))
                })
                .child(format!("#{frame_idx:03}"))
                .when_some(marker, |el, tag| {
                    el.child(div().text_size(px(9.)).line_height(px(11.)).child(tag))
                }),
            badge,
            frame.codec.short_name().to_owned(),
        );

        let right = columns
            .metrics(dts_ms, pts_ms, byte_len.to_string())
            .font_family(mono_font)
            .text_color(colors::text_secondary());

        let row = RowSlot::new(("frame-row", row_idx), hint.clone(), left, right)
            .expanded((total_drill > 0).then_some(is_expanded))
            .bg(frame_tok.surface)
            .selected(is_selected)
            .opacity(if matched || is_selected || marker.is_some() {
                1.0
            } else {
                0.38
            })
            .on_click(move |_ev, window, cx| {
                svc_sel.dispatch(
                    AppCommand::SelectAnchor(EntityAnchor::Frame(frame_id)),
                    Some(window),
                    cx,
                );
            });

        div()
            .id(("frame-row-ctx", row_idx))
            .w_full()
            .tooltip(move |window, cx| Tooltip::new(hint.clone()).build(window, cx))
            .child(row)
            .context_menu(move |menu, _w, cx| {
                let available =
                    crate::layout::export_dialog::available(svc_menu.engine.read(cx).active_tab());
                let svc = svc_menu.clone();
                menu.item(
                    PopupMenuItem::new("Export frame range…")
                        .disabled(!available)
                        .on_click(move |_, w, cx| {
                            svc.dispatch(
                                AppCommand::SelectAnchor(EntityAnchor::Frame(frame_id)),
                                Some(w),
                                cx,
                            );
                            svc.dispatch(AppCommand::RequestExportSlice, Some(w), cx);
                        }),
                )
            })
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn render_sub_unit_child_row(
        &self,
        row_idx: usize,
        sub_unit_id: SubUnitId,
        label: &str,
        byte_len: usize,
        accent: gpui::Hsla,
        is_last: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let active = self
            .services
            .engine
            .read(cx)
            .active_tab()
            .selection
            .selected_sub_unit
            == Some(sub_unit_id);
        let mono_font = cx.theme().mono_font_family.clone();
        let branch = if is_last { "└─" } else { "├─" };
        let svc = self.services.clone();

        let left = div()
            .pl(px(26.))
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .gap_1()
            .child(
                div()
                    .h(px(18.))
                    .pl(px(6.))
                    .border_l_2()
                    .border_color(if active {
                        colors::field()
                    } else {
                        colors::border_bright()
                    })
                    .flex()
                    .items_center()
                    .font_family(mono_font.clone())
                    .text_color(colors::text_muted())
                    .child(branch),
            )
            .child(
                StatusBadge::custom("UNIT", colors::bg_elevated(), accent).fixed_w(badge_width()),
            )
            .child(
                div()
                    .text_color(if active {
                        colors::text_primary()
                    } else {
                        accent
                    })
                    .truncate()
                    .child(label.to_owned()),
            );
        let right = div()
            .min_w(px(68.))
            .flex_none()
            .font_family(mono_font)
            .text_right()
            .text_color(colors::text_muted())
            .child(format!("{byte_len}B"));

        RowSlot::new(
            ("su-child-row", row_idx),
            format!("{label} · {byte_len} bytes"),
            left,
            right,
        )
        .bg(colors::bg_canvas())
        .selected(active)
        .on_click(move |_ev, window, cx| {
            svc.dispatch(
                AppCommand::SelectAnchor(EntityAnchor::SubUnit(sub_unit_id)),
                Some(window),
                cx,
            );
        })
        .into_any_element()
    }

    pub(super) fn render_packet_child_row(
        &self,
        row_idx: usize,
        packet_id: PacketId,
        label: &str,
        byte_len: usize,
        is_last: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let active = self
            .services
            .engine
            .read(cx)
            .active_tab()
            .selection
            .selected_packet
            == Some(packet_id);
        let mono_font = cx.theme().mono_font_family.clone();
        let branch = if is_last { "└─" } else { "├─" };
        let svc = self.services.clone();

        let left = div()
            .pl(px(26.))
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .gap_1()
            .child(
                div()
                    .h(px(18.))
                    .pl(px(6.))
                    .border_l_2()
                    .border_color(if active {
                        colors::field()
                    } else {
                        colors::border_bright()
                    })
                    .flex()
                    .items_center()
                    .font_family(mono_font.clone())
                    .text_color(colors::text_muted())
                    .child(branch),
            )
            .child(StatusBadge::new("PKT").config().fixed_w(badge_width()))
            .child(
                div()
                    .text_color(if active {
                        colors::text_primary()
                    } else {
                        colors::config()
                    })
                    .truncate()
                    .child(label.to_owned()),
            );
        let right = div()
            .min_w(px(68.))
            .flex_none()
            .font_family(mono_font)
            .text_right()
            .text_color(colors::text_muted())
            .child(format!("{byte_len}B"));

        RowSlot::new(
            ("pkt-child-row", row_idx),
            format!("Packet #{} · {label} · {byte_len} bytes", packet_id.0),
            left,
            right,
        )
        .bg(colors::bg_canvas())
        .selected(active)
        .on_click(move |_ev, window, cx| {
            svc.dispatch(
                AppCommand::SelectAnchor(EntityAnchor::Packet(packet_id)),
                Some(window),
                cx,
            );
        })
        .into_any_element()
    }

    pub(super) fn render_frame_child_row(
        &self,
        row_idx: usize,
        frame_id: FrameId,
        label: &str,
        byte_len: usize,
        is_last: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let active = self
            .services
            .engine
            .read(cx)
            .active_tab()
            .selection
            .selected_frame
            == Some(frame_id)
            && self.services.engine.read(cx).active_tab().selection.anchor
                == EntityAnchor::Frame(frame_id);
        let mono_font = cx.theme().mono_font_family.clone();
        let branch = if is_last { "└─" } else { "├─" };
        let svc = self.services.clone();

        let left = div()
            .pl(px(26.))
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .gap_1()
            .child(
                div()
                    .h(px(18.))
                    .pl(px(6.))
                    .border_l_2()
                    .border_color(if active {
                        colors::field()
                    } else {
                        colors::border_bright()
                    })
                    .flex()
                    .items_center()
                    .font_family(mono_font.clone())
                    .text_color(colors::text_muted())
                    .child(branch),
            )
            .child(StatusBadge::new("FRM").accent().fixed_w(badge_width()))
            .child(
                div()
                    .text_color(if active {
                        colors::text_primary()
                    } else {
                        colors::field()
                    })
                    .truncate()
                    .child(label.to_owned()),
            );
        let right = div()
            .min_w(px(68.))
            .flex_none()
            .font_family(mono_font)
            .text_right()
            .text_color(colors::text_muted())
            .child(format!("{byte_len}B"));

        RowSlot::new(
            ("frm-child-row", row_idx),
            format!("Frame #{} · {label} · {byte_len} bytes", frame_id.0),
            left,
            right,
        )
        .bg(colors::bg_canvas())
        .selected(active)
        .on_click(move |_ev, window, cx| {
            svc.dispatch(
                AppCommand::SelectAnchor(EntityAnchor::Frame(frame_id)),
                Some(window),
                cx,
            );
        })
        .into_any_element()
    }

    pub(super) fn render_detail_child_row(
        &self,
        row_idx: usize,
        label: &str,
        value: &str,
        is_last: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let mono_font = cx.theme().mono_font_family.clone();
        let branch = if is_last { "└─" } else { "├─" };
        let left = div()
            .pl(px(26.))
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .gap_1()
            .child(
                div()
                    .h(px(18.))
                    .pl(px(6.))
                    .border_l_2()
                    .border_color(colors::border_bright())
                    .flex()
                    .items_center()
                    .font_family(mono_font.clone())
                    .text_color(colors::text_muted())
                    .child(branch),
            )
            .child(
                StatusBadge::new(label.to_owned())
                    .muted()
                    .fixed_w(badge_width()),
            )
            .child(
                div()
                    .font_family(mono_font)
                    .text_color(colors::text_secondary())
                    .truncate()
                    .child(value.to_owned()),
            );
        let right = div();

        RowSlot::new(
            ("detail-child-row", row_idx),
            format!("{label} · {value}"),
            left,
            right,
        )
        .bg(colors::bg_canvas())
        .into_any_element()
    }
}
