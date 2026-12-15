use super::*;

impl RecordList {
    pub(super) fn render_packet_row(
        &self,
        row_idx: usize,
        pkt_id: PacketId,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let store = self.services.engine.read(cx);
        let tab = store.active_tab();
        let Some(pkt) = tab.session.packet(pkt_id) else {
            return div().into_any_element();
        };
        let is_selected = tab.inspected_packet() == Some(pkt_id)
            || (tab.inspected_packet().is_none()
                && tab.selection.anchor != EntityAnchor::ContainerHeader
                && pkt
                    .all_frame_ids()
                    .any(|fid| Some(fid) == tab.inspected_frame()));
        let is_expanded = tab.expanded_packet == Some(pkt_id);
        let child_cnt: usize = pkt
            .all_frame_ids()
            .filter_map(|fid| tab.session.frame(fid))
            .map(|frame| 1 + packet_unit_ids(tab.session.format, frame, pkt_id).len())
            .sum();
        let pkt_index = pkt.index;
        let proto = pkt.protocol.clone();
        let pkt_summary = pkt.summary.clone();
        let pkt_len = pkt.byte_range.len();
        let narrow = self.columns.get() == ListColumns::Narrow;
        let mono_font = cx.theme().mono_font_family.clone();
        let svc_pkt = self.services.clone();
        let svc_exp = self.services.clone();

        let left = div()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .flex()
            .items_center()
            .gap(px(4.))
            .child(disclosure(
                row_idx,
                child_cnt,
                is_expanded,
                svc_exp,
                AppCommand::ToggleExpandedPacket(pkt_id),
            ))
            .child(
                div()
                    .w(px(54.))
                    .flex_none()
                    .font_family(mono_font.clone())
                    .text_color(colors::text_muted())
                    .child(format!("#{pkt_index:03}")),
            )
            .child(
                div().flex_none().child(
                    StatusBadge::custom(proto, colors::config().opacity(0.15), colors::config())
                        .fixed_w(px(if narrow { 50. } else { 78. })),
                ),
            )
            .when(!narrow, |el| {
                el.child(
                    div()
                        .text_color(colors::text_primary())
                        .truncate()
                        .child(pkt_summary),
                )
            });
        let right = div()
            .w(px(if narrow { 56. } else { 68. }))
            .truncate()
            .flex_none()
            .font_family(mono_font)
            .text_right()
            .text_color(colors::text_secondary())
            .child(format!("{pkt_len} B"));

        RowSlot::new(
            ("pkt-row", row_idx),
            format!(
                "Packet #{pkt_index} · {} · {} · {pkt_len} bytes",
                pkt.protocol, pkt.summary
            ),
            left,
            right,
        )
        .expanded((child_cnt > 0).then_some(is_expanded))
        .selected(is_selected)
        .on_click(move |_ev, window, cx| {
            svc_pkt.dispatch(
                AppCommand::SelectAnchor(EntityAnchor::Packet(pkt_id)),
                Some(window),
                cx,
            );
        })
        .into_any_element()
    }

    pub(super) fn render_event_row(
        &self,
        row_idx: usize,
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
                    let source = if event.http.is_some() {
                        "Raw HTTP bytes"
                    } else if event.byte_range.is_empty() {
                        "Metadata only"
                    } else {
                        "Source bytes"
                    };
                    (
                        &event.protocol,
                        &event.direction,
                        &event.summary,
                        event.timestamp_us,
                        source,
                        tab.session.transport_packet_range(id).len(),
                        tab.expanded_transport == Some(id),
                        AppCommand::ToggleExpandedTransport(id),
                    )
                }
                EntityAnchor::Signaling(id) => {
                    let Some(sig) = tab.session.signaling_event(id) else {
                        return div().into_any_element();
                    };
                    let source = if sig.redacted_transcript().is_some() {
                        "Redacted transcript"
                    } else if sig.byte_range.is_empty() {
                        "Metadata only"
                    } else {
                        "Source bytes"
                    };
                    let lines = signaling_lines(sig.raw_text.as_deref()).count().max(1);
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
        let is_selected = tab.selection.anchor == anchor;
        let narrow = self.columns.get() == ListColumns::Narrow;
        let handshake = direction == "HANDSHAKE";
        let hint = format!(
            "{protocol} · {direction} · {summary} · {:.2} ms · {source}",
            timestamp_us as f64 / 1000.
        );
        let ts_ms = timestamp_us / 1000;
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
            .child(disclosure(row_idx, child_cnt, is_expanded, svc_exp, toggle))
            .when(!narrow || handshake, |el| {
                el.child(
                    div()
                        .flex_none()
                        .whitespace_nowrap()
                        .child(StatusBadge::custom(
                            direction.clone(),
                            colors::bg_elevated(),
                            colors::text_primary(),
                        )),
                )
            })
            .child(
                div()
                    .min_w(px(if narrow { 26. } else { 48. }))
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
            .w(px(if narrow { 52. } else { 80. }))
            .truncate()
            .flex_none()
            .font_family(mono_font)
            .text_right()
            .text_color(colors::text_muted())
            .child(format!("{ts_ms} ms"));

        let row = RowSlot::new(("event-row", row_idx), hint.clone(), left, right)
            .expanded((child_cnt > 0).then_some(is_expanded))
            .selected(is_selected)
            .on_click(move |_ev, window, cx| {
                svc_select.dispatch(AppCommand::SelectAnchor(anchor), Some(window), cx);
            });
        div()
            .id(("event-row-hint", row_idx))
            .w_full()
            .tooltip(move |window, cx| Tooltip::new(hint.clone()).build(window, cx))
            .child(row)
            .into_any_element()
    }
}
