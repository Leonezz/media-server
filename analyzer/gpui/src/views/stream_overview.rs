use analyzer_core::{EntityAnchor, TrackKind};
use gpui::{
    Context, Entity, IntoElement, ParentElement, Render, Styled, Subscription, Window, div,
    prelude::FluentBuilder, px,
};
use gpui_kit::component::{
    Sizable as _,
    button::{Button, ButtonVariants as _},
};

use crate::{
    components::StatusBadge,
    state::{CanvasInteractionState, WorkspaceState},
    theme::colors,
};

pub struct StreamOverviewBar {
    store: Entity<WorkspaceState>,
    interaction: Entity<CanvasInteractionState>,
    _subscriptions: Vec<Subscription>,
}

impl StreamOverviewBar {
    pub fn new(
        store: Entity<WorkspaceState>,
        interaction: Entity<CanvasInteractionState>,
        cx: &mut Context<Self>,
    ) -> Self {
        let sub = cx.observe(&store, |_, _, cx| cx.notify());
        Self {
            store,
            interaction,
            _subscriptions: vec![sub],
        }
    }
}

impl Render for StreamOverviewBar {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let store_ref = self.store.read(cx);
        let tab = store_ref.active_tab();
        let active_anchor = tab.anchor;
        let has_container_hdr = tab.session.container_header_range.is_some();
        let summary = &tab.session.summary;
        let overview_txt = format!(
            "{} · {} B · {} frames · {} ms · {} pkts",
            summary.format.short_label(),
            summary.total_bytes,
            summary.frame_count,
            summary.duration_ms,
            summary.packet_count
        );

        let track_specs: Vec<_> = tab
            .session
            .tracks
            .iter()
            .map(|t| {
                let prefix = match t.kind {
                    TrackKind::Video => "V",
                    TrackKind::Audio => "A",
                    TrackKind::Script => "M",
                    TrackKind::Signaling => "S",
                };
                let extra = match (t.width, t.height, t.sample_rate, t.channels) {
                    (Some(w), Some(h), _, _) => format!(" {w}×{h}"),
                    (_, _, Some(sr), Some(ch)) => format!(" {sr}Hz/{ch}ch"),
                    (_, _, Some(sr), None) => format!(" {sr}Hz"),
                    _ => String::new(),
                };
                let label = format!("{prefix}#{} {}{extra}", t.id.0, t.codec.short_name());
                (t.id, t.kind, label)
            })
            .collect();

        let store_hdr = self.store.clone();
        let inter_hdr = self.interaction.clone();

        div()
            .h(px(28.))
            .w_full()
            .px_3()
            .bg(colors::bg_surface())
            .border_b_1()
            .border_color(colors::border())
            .flex()
            .items_center()
            .justify_between()
            .gap_2()
            .text_xs()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(StatusBadge::new(overview_txt))
                    .when(has_container_hdr, |el| {
                        let is_sel = active_anchor == EntityAnchor::ContainerHeader;
                        let btn = Button::new("overview-hdr-btn")
                            .label("Container Header ↗")
                            .xsmall()
                            .on_click(move |_ev, window, cx| {
                                let ch = inter_hdr.read(cx).channel_view;
                                store_hdr.update(cx, |s, cx| {
                                    s.active_tab_mut().select_anchor(
                                        EntityAnchor::ContainerHeader,
                                        ch,
                                        Some(window),
                                    );
                                    cx.notify();
                                });
                            });
                        el.child(if is_sel { btn.primary() } else { btn.outline() })
                    })
                    .children(track_specs.into_iter().map(|(tid, kind, label)| {
                        let anchor = EntityAnchor::TrackConfig(tid);
                        let is_sel = active_anchor == anchor;
                        let store_t = self.store.clone();
                        let inter_t = self.interaction.clone();
                        let suffix = if matches!(kind, TrackKind::Video | TrackKind::Audio) {
                            format!("{label} ↗")
                        } else {
                            label
                        };
                        let btn = Button::new(("overview-track", tid.0 as usize))
                            .label(suffix)
                            .xsmall()
                            .on_click(move |_ev, window, cx| {
                                let ch = inter_t.read(cx).channel_view;
                                store_t.update(cx, |s, cx| {
                                    s.active_tab_mut().select_anchor(anchor, ch, Some(window));
                                    cx.notify();
                                });
                            });
                        if is_sel { btn.primary() } else { btn.ghost() }
                    })),
            )
            .child(
                div()
                    .text_color(colors::text_muted())
                    .child("Click Container or Track chips to inspect decoder/header config"),
            )
    }
}
