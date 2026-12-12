use gpui::{Context, IntoElement, ParentElement, Render, Styled, Subscription, Window, div, px};

use crate::{stores::AppServices, theme::colors};

pub struct StatusBar {
    services: AppServices,
    _subscriptions: Vec<Subscription>,
}

impl StatusBar {
    pub fn new(services: AppServices, cx: &mut Context<Self>) -> Self {
        let sub_engine = cx.observe(&services.engine, |_, _, cx| cx.notify());
        let sub_vp = cx.observe(&services.viewport, |_, _, cx| cx.notify());
        Self {
            services,
            _subscriptions: vec![sub_engine, sub_vp],
        }
    }
}

impl Render for StatusBar {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let store = self.services.engine.read(cx);
        let tab = store.active_tab();
        let format_lbl = tab.session.format.short_label();
        let role_lbl = tab
            .selection
            .lineage_stack
            .active_node()
            .map_or("—", |node| node.role.label());
        let zoom_pct = self.services.viewport.read(cx).canvas_zoom * 100.0;
        let issue_cnt = tab.session.diagnostics.len();
        let range_txt = match tab.normalized_mark_range() {
            Some((s, e)) => format!("Range [I:#{s}..O:#{e}]"),
            None => "Range: current frame".to_owned(),
        };
        let match_txt = match (
            tab.filter.filter_match_cursor,
            tab.filter.filter_matches.len(),
        ) {
            (Some(c), n) if n > 0 => format!("Filter: {}/{n}", c + 1),
            (_, n) => format!("Matches: {n}"),
        };
        let status_message = store.engine.status_message.clone();

        div()
            .h(px(24.))
            .w_full()
            .px_3()
            .bg(colors::bg_panel())
            .border_t_1()
            .border_color(colors::border())
            .flex()
            .items_center()
            .justify_between()
            .text_xs()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .text_color(colors::text_muted())
                    .child(format!("Format: {format_lbl}"))
                    .child(format!("Inspect Depth: {role_lbl}"))
                    .child(format!("Issues: {issue_cnt}"))
                    .child(match_txt)
                    .child(range_txt)
                    .child(format!("Zoom: {zoom_pct:.0}%")),
            )
            .child(match status_message {
                Some((msg, is_err)) => div()
                    .text_color(if is_err {
                        colors::error_crimson()
                    } else {
                        colors::audio_emerald()
                    })
                    .child(msg),
                None => div()
                    .text_color(colors::text_muted())
                    .child("Drop FLV / H.264 / HEVC / IVF / OBU / AAC / PCAP / RTSP / SDP files anywhere to inspect"),
            })
    }
}
