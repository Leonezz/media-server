use super::*;
use rust_i18n::t;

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
        "Δ" => t!("records_non_key"),
        "Mix" => t!("records_mixed"),
        "KEY" => t!("filter_bar_keyframes"),
        "CFG" => t!("map_config"),
        "AUD" => t!("action_audio"),
        "META" => t!("records_metadata"),
        "SIG" => t!("present_signaling"),
        other => other.into(),
    };
    let mut label = t!(
        "records_frame",
        kind = kind,
        frame = frame.id.0,
        details = frame.codec.short_name()
    )
    .into_owned();
    if let Some(dts) = timing.dts {
        write!(label, " · DTS {}", analyzer_app::format_micros(dts)).unwrap();
    }
    if let Some(pts) = timing.pts {
        write!(label, " · PTS {}", analyzer_app::format_micros(pts)).unwrap();
    } else if timing.dts.is_none() {
        label.push_str(&t!("records_no_pts"));
    }
    if let Some(poc) = timing.poc {
        write!(label, " · POC {poc}").unwrap();
    }
    if timing.damaged {
        label.push_str(&t!("timing_damaged"));
    } else if timing.propagated {
        label.push_str(&t!("records_affected"));
    }
    write!(label, " · {bytes} B").unwrap();
    label
}

impl RecordList {
    pub(super) fn render_container_header_row(
        &self,
        position: RowPosition,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let store = self.services.engine.read(cx);
        let tab = store.active_tab();
        let Some(range) = tab.session.container_header_range.clone() else {
            return div().into_any_element();
        };
        let fmt_label = tab.session.format.short_label();
        let svc = self.services.clone();

        let mono_font = cx.theme().mono_font_family.clone();
        let left = div()
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .gap(px(4.))
            .child(div().w(px(18.)).flex_none())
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
                    .child(t!("records_header", format = fmt_label).into_owned()),
            );
        let right = div()
            .min_w(px(44.))
            .flex_none()
            .font_family(mono_font)
            .text_right()
            .text_color(colors::text_secondary())
            .child(format!("{} B", range.len()));

        RowSlot::new(
            ("hdr-row", position.index),
            t!(
                "records_header_bytes",
                format = fmt_label,
                bytes = range.len()
            )
            .into_owned(),
            left,
            right,
        )
        .selected(position.selected)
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
        position: RowPosition,
        frame_id: FrameId,
        matched: bool,
        max_bytes: usize,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let store = self.services.engine.read(cx);
        let tab = store.active_tab();
        let Some(frame) = tab.session.frame(frame_id) else {
            return div().into_any_element();
        };

        let is_expanded = tab.expanded_frame == Some(frame_id);
        let frame_idx = frame_id.0 as usize;
        let marker = frame_marker(tab, frame_idx);
        let marked = marker.is_some();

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
        let tag = crate::components::compact_badge(kind_label);
        let badge = if severity == Some(DiagnosticSeverity::Error) {
            StatusBadge::new(tag).danger()
        } else if frame.is_error_propagated || severity == Some(DiagnosticSeverity::Warning) {
            StatusBadge::new(tag).warn()
        } else {
            StatusBadge::custom(
                tag,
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
        };

        let columns = self.columns.get();
        let Some(timing) = analyzer_app::TimingPoint::new(&tab.session, frame.id) else {
            return div().into_any_element();
        };
        let clock = RecordClock::for_tab(tab).read(&timing);
        let byte_len = tab.session.frame_byte_len(frame.id);
        let mut hint = frame_description(frame, kind_label, &timing, byte_len);
        if let Some(tag) = &marker {
            hint.push_str(&t!("records_export", range = tag));
        }
        let hint = gpui::SharedString::from(hint);
        let metrics = crate::design::metrics();
        let mono_font = cx.theme().mono_font_family.clone();

        let svc_sel = self.services.clone();
        let svc_exp = self.services.clone();
        let svc_menu = self.services.clone();

        let left = columns.identity(
            disclosure(
                position.index,
                total_drill,
                is_expanded,
                svc_exp,
                AppCommand::ToggleExpandedFrame(frame_id),
            ),
            div()
                .font_family(mono_font.clone())
                .text_color(if marked {
                    colors::config()
                } else if position.selected {
                    colors::text_primary()
                } else {
                    colors::text_secondary()
                })
                .when(marked, |el| {
                    el.flex()
                        .flex_col()
                        .text_size(metrics.small)
                        .line_height(metrics.row * 0.5)
                })
                .truncate()
                .child(format!("#{frame_idx}"))
                .when_some(marker, |el, tag| {
                    el.child(
                        div()
                            .text_size(metrics.small - px(1.))
                            .line_height(metrics.row * 0.46)
                            .child(tag),
                    )
                }),
            badge,
        );

        let size = div()
            .relative()
            .w_full()
            .text_right()
            .when(max_bytes > 0, |el| {
                el.child(
                    div()
                        .absolute()
                        .left_0()
                        .top_0()
                        .h_full()
                        .w(gpui::relative(byte_len as f32 / max_bytes as f32))
                        .rounded(px(2.))
                        .bg(frame_tok.accent.opacity(0.14)),
                )
            })
            .child(byte_len.to_string());
        let right = columns
            .metrics(clock, size)
            .font_family(mono_font)
            .text_color(colors::text_secondary());

        let row = RowSlot::new(("frame-row", position.index), hint.clone(), left, right)
            .expanded((total_drill > 0).then_some(is_expanded))
            .bg(frame_tok.surface)
            .selected(position.selected)
            .opacity(if matched || position.selected || marked {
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
            .id(("frame-row-ctx", position.index))
            .w_full()
            .tooltip(move |window, cx| Tooltip::new(hint.clone()).build(window, cx))
            .child(row)
            .context_menu(move |menu, _w, cx| {
                let available =
                    crate::layout::export_dialog::available(svc_menu.engine.read(cx).active_tab());
                let svc = svc_menu.clone();
                menu.item(
                    PopupMenuItem::new(t!("action_export"))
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

    pub(super) fn render_linked_row(
        &self,
        position: RowPosition,
        target: RecordLink,
        label: &str,
        byte_len: usize,
        is_last: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let tab = self.services.engine.read(cx).active_tab();
        let (kind, ink) = match target {
            RecordLink::Frame(_) => (t!("records_frame_type"), colors::field()),
            RecordLink::Packet(_) | RecordLink::SamplePacket(..) => {
                (t!("present_packet"), colors::config())
            }
            RecordLink::Unit(id) => {
                let Some(unit) = tab.session.sub_unit(id) else {
                    return div().into_any_element();
                };
                let token = cx
                    .global::<PresenterRegistry>()
                    .style
                    .resolve(&StyleTarget::SubUnit(
                        &unit.kind,
                        tab.session.unit_profile(unit.kind),
                    ));
                (t!("records_unit"), token.accent)
            }
        };
        let hint = format!("{kind} · {label} · {byte_len} B");
        let left = child_label(is_last, position.selected, &kind, label, ink, hint.clone());
        let right = div()
            .flex_none()
            .font_family(cx.theme().mono_font_family.clone())
            .text_right()
            .text_color(colors::text_secondary())
            .child(format!("{byte_len} B"));
        let svc = self.services.clone();
        RowSlot::new(("linked-row", position.index), hint, left, right)
            .bg(colors::bg_canvas())
            .selected(position.selected)
            .on_click(move |_, w, cx| {
                svc.dispatch(target.command(), Some(w), cx);
            })
            .into_any_element()
    }

    pub(super) fn render_detail_child_row(
        &self,
        row_idx: usize,
        label: &str,
        value: &str,
        is_last: bool,
    ) -> gpui::AnyElement {
        let hint = format!("{label} · {value}");
        let left = child_label(
            is_last,
            false,
            label,
            value,
            colors::text_secondary(),
            hint.clone(),
        );
        RowSlot::new(("detail-child-row", row_idx), hint, left, div())
            .bg(colors::bg_canvas())
            .into_any_element()
    }
}

fn child_label(
    is_last: bool,
    active: bool,
    kind: &str,
    label: &str,
    ink: gpui::Hsla,
    hint: String,
) -> gpui::Div {
    div()
        .h_full()
        .flex_1()
        .min_w_0()
        .flex()
        .items_center()
        .gap(px(4.))
        .child(crate::components::outline::branch(is_last))
        .child(
            StatusBadge::new(kind.to_owned())
                .tint(ink)
                .fixed_w(badge_width()),
        )
        .child(
            div()
                .id("linked-record-label")
                .min_w_0()
                .text_color(if active { colors::text_primary() } else { ink })
                .truncate()
                .child(label.to_owned())
                .tooltip(move |w, cx| Tooltip::new(hint.clone()).build(w, cx)),
        )
}
