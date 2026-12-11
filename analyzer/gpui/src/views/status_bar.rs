use gpui::{
    Context, Entity, IntoElement, ParentElement, Render, Styled, Subscription, Window, div, px,
};

use crate::{state::WorkspaceState, theme::colors};

pub struct StatusBar {
    store: Entity<WorkspaceState>,
    _subscriptions: Vec<Subscription>,
}

impl StatusBar {
    pub fn new(store: Entity<WorkspaceState>, cx: &mut Context<Self>) -> Self {
        let sub = cx.observe(&store, |_, _, cx| cx.notify());
        Self {
            store,
            _subscriptions: vec![sub],
        }
    }
}

impl Render for StatusBar {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let store = self.store.read(cx);
        let tab = store.active_tab();
        let format_lbl = tab.session.format.short_label();
        let zoom_pct = tab.canvas_zoom * 100.0;
        let issue_cnt = tab.session.diagnostics.len();
        let range_txt = match tab.normalized_mark_range() {
            Some((s, e)) => format!("Range [I:#{s}..O:#{e}]"),
            None => "Range: current frame".to_owned(),
        };
        let status_message = store.status_message.clone();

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
                    .child(format!("Issues: {issue_cnt}"))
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
