use super::*;
use rust_i18n::t;

impl RecordList {
    pub(super) fn render_packet_row(
        &self,
        position: RowPosition,
        pkt_id: PacketId,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let store = self.services.engine.read(cx);
        let tab = store.active_tab();
        let Some(pkt) = tab.session.packet(pkt_id) else {
            return div().into_any_element();
        };
        let is_expanded = tab.expanded_packet == Some(pkt_id);
        let child_cnt: usize = pkt
            .all_frame_ids()
            .filter_map(|fid| tab.session.frame(fid))
            .map(|frame| 1 + packet_unit_ids(tab.session.format, frame, pkt_id).len())
            .sum();
        let pkt_index = pkt.index;
        let pkt_len = pkt.byte_range.len();
        let narrow = self.columns.get() == ListColumns::Narrow;
        let mono_font = cx.theme().mono_font_family.clone();
        let svc_pkt = self.services.clone();
        let svc_exp = self.services.clone();

        let hint = t!(
            "records_packet",
            packet = pkt_index,
            bytes = pkt_len,
            protocol = pkt.protocol,
            summary = pkt.summary
        )
        .into_owned();
        let left = div()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .flex()
            .items_center()
            .gap(px(3.))
            .child(disclosure(
                position.index,
                child_cnt,
                is_expanded,
                svc_exp,
                AppCommand::ToggleExpandedPacket(pkt_id),
            ))
            .child(
                div()
                    .max_w(crate::design::metrics().small * if narrow { 4. } else { 5.5 })
                    .truncate()
                    .font_family(mono_font.clone())
                    .text_color(colors::text_secondary())
                    .child(format!("#{pkt_index}")),
            )
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_color(colors::config())
                    .child(pkt.protocol.clone()),
            )
            .when(!narrow, |el| {
                el.child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_color(colors::text_secondary())
                        .child(pkt.summary.clone()),
                )
            });
        let right = div()
            .flex_none()
            .font_family(mono_font)
            .text_right()
            .text_color(colors::text_secondary())
            .child(format!("{pkt_len} B"));
        let row = RowSlot::new(("pkt-row", position.index), hint.clone(), left, right)
            .expanded((child_cnt > 0).then_some(is_expanded))
            .selected(position.selected)
            .on_click(move |_ev, window, cx| {
                svc_pkt.dispatch(
                    AppCommand::SelectAnchor(EntityAnchor::Packet(pkt_id)),
                    Some(window),
                    cx,
                );
            });
        div()
            .id(("packet-row-hint", position.index))
            .w_full()
            .tooltip(move |window, cx| Tooltip::new(hint.clone()).build(window, cx))
            .child(row)
            .into_any_element()
    }

    pub(super) fn render_event_row(
        &self,
        position: RowPosition,
        anchor: EntityAnchor,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let tab = self.services.engine.read(cx).active_tab();
        let (protocol, direction, summary, timestamp_us, source, child_cnt, is_expanded, toggle) =
            match anchor {
                EntityAnchor::Transport(id) => {
                    let Some(event) = tab.session.transport_event(id) else {
                        return div().into_any_element();
                    };
                    let source = if event.wire.is_some() {
                        t!("records_http")
                    } else if event.byte_range.is_empty() {
                        t!("metadata_only")
                    } else {
                        t!("records_source")
                    };
                    (
                        &event.protocol,
                        &event.direction,
                        &event.summary,
                        event.timestamp_us,
                        source,
                        tab.session
                            .transport_packet_ranges(id)
                            .map(|r| r.len())
                            .sum::<usize>(),
                        tab.expanded_transport == Some(id),
                        AppCommand::ToggleExpandedTransport(id),
                    )
                }
                EntityAnchor::Signaling(id) => {
                    let Some(sig) = tab.session.signaling_event(id) else {
                        return div().into_any_element();
                    };
                    let source = if sig.redacted_transcript().is_some() {
                        t!("records_redacted")
                    } else if sig.redacted_frame().is_some() {
                        t!("records_redacted_frame")
                    } else if sig.byte_range.is_empty() {
                        t!("metadata_only")
                    } else {
                        t!("records_source")
                    };
                    let lines = signaling_lines(tab.session.signaling_text(id))
                        .count()
                        .max(1);
                    (
                        &sig.protocol,
                        &sig.direction,
                        &sig.summary,
                        sig.timestamp_us,
                        source,
                        lines + usize::from(sig.frame_id.is_some()),
                        tab.expanded_signaling == Some(id),
                        AppCommand::ToggleExpandedSignaling(id),
                    )
                }
                _ => return div().into_any_element(),
            };
        let narrow = self.columns.get() == ListColumns::Narrow;
        let handshake = direction == "HANDSHAKE";
        let direction = if direction == "FILE" {
            t!("records_local")
        } else {
            direction.as_str().into()
        };
        let timestamp = analyzer_app::event_time(&tab.session, timestamp_us);
        let wire_size = match anchor {
            EntityAnchor::Transport(id) => tab
                .session
                .transport_event(id)
                .and_then(analyzer_core::TransportEvent::wire_len)
                .map(|len| format!("{len} B")),
            _ => None,
        };

        let hint = format!(
            "{protocol} · {direction} · {summary} · {source}{}{}",
            wire_size
                .as_ref()
                .map_or_else(String::new, |s| format!(" · {s}")),
            timestamp
                .as_ref()
                .map_or_else(String::new, |s| format!(" · {s}"))
        );
        let measurement = wire_size.or(timestamp).unwrap_or_default();
        let mono_font = cx.theme().mono_font_family.clone();
        let svc_select = self.services.clone();
        let svc_exp = self.services.clone();

        let left = div()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .flex()
            .items_center()
            .gap(px(4.))
            .child(disclosure(
                position.index,
                child_cnt,
                is_expanded,
                svc_exp,
                toggle,
            ))
            .when(self.columns.get() == ListColumns::Wide || handshake, |el| {
                el.child(
                    div()
                        .flex_none()
                        .whitespace_nowrap()
                        .child(StatusBadge::custom(
                            direction.into_owned(),
                            colors::bg_elevated(),
                            colors::text_primary(),
                        )),
                )
            })
            .child(
                div()
                    .min_w(px(22.))
                    .flex_none()
                    .font_family(mono_font.clone())
                    .text_color(colors::config())
                    .truncate()
                    .child(protocol.clone()),
            )
            .when(!narrow || !handshake, |el| {
                el.child(
                    div()
                        .min_w_0()
                        .truncate()
                        .text_color(colors::text_primary())
                        .child(summary.clone()),
                )
            });
        let right = div()
            .max_w(crate::design::metrics().small * 6.5)
            .truncate()
            .flex_none()
            .font_family(mono_font)
            .text_right()
            .text_color(colors::text_muted())
            .when(!narrow || !handshake, |el| el.child(measurement));

        let row = RowSlot::new(("event-row", position.index), hint.clone(), left, right)
            .expanded((child_cnt > 0).then_some(is_expanded))
            .selected(position.selected)
            .on_click(move |_ev, window, cx| {
                svc_select.dispatch(AppCommand::SelectAnchor(anchor), Some(window), cx);
            });
        div()
            .id(("event-row-hint", position.index))
            .w_full()
            .tooltip(move |window, cx| Tooltip::new(hint.clone()).build(window, cx))
            .child(row)
            .into_any_element()
    }
}
