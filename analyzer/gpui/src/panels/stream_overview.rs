use analyzer_app::AppCommand;
use analyzer_core::{EntityAnchor, TrackKind};
use gpui::{
    Context, IntoElement, ParentElement, Render, Styled, Subscription, Window, assets::IconName,
    div, prelude::FluentBuilder, px,
};
use gpui_kit::component::{
    Selectable as _, Sizable as _,
    button::{Button, ButtonVariants as _},
    separator::Separator,
};

use crate::{components::StatusBadge, stores::AppServices, theme::colors};

pub struct StreamOverviewBar {
    services: AppServices,
    _subscriptions: Vec<Subscription>,
}

impl StreamOverviewBar {
    pub fn new(services: AppServices, cx: &mut Context<Self>) -> Self {
        let sub = cx.observe(&services.engine, |_, _, cx| cx.notify());
        Self {
            services,
            _subscriptions: vec![sub],
        }
    }
}

impl Render for StreamOverviewBar {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tab = self.services.engine.read(cx).active_tab();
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

        let svc_hdr = self.services.clone();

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
                    .when(has_container_hdr || !track_specs.is_empty(), |el| {
                        el.child(Separator::vertical().h(px(14.)))
                    })
                    .when(has_container_hdr, |el| {
                        let is_sel = active_anchor == EntityAnchor::ContainerHeader;
                        let btn = Button::new("overview-hdr-btn")
                            .icon(IconName::FileCode)
                            .label("Header")
                            .selected(is_sel)
                            .tooltip("Inspect container header")
                            .xsmall()
                            .on_click(move |_ev, window, cx| {
                                svc_hdr.dispatch(
                                    AppCommand::SelectAnchor(EntityAnchor::ContainerHeader),
                                    Some(window),
                                    cx,
                                );
                            });
                        el.child(if is_sel { btn.primary() } else { btn.outline() })
                    })
                    .children(track_specs.into_iter().map(|(tid, kind, label)| {
                        let anchor = EntityAnchor::TrackConfig(tid);
                        let is_sel = active_anchor == anchor;
                        let svc_t = self.services.clone();
                        let icon = match kind {
                            TrackKind::Video => IconName::Video,
                            TrackKind::Audio => IconName::AudioLines,
                            TrackKind::Script | TrackKind::Signaling => IconName::Layers,
                        };
                        let btn = Button::new(("overview-track", tid.0 as usize))
                            .icon(icon)
                            .label(label)
                            .selected(is_sel)
                            .tooltip("Inspect track decoder config")
                            .xsmall()
                            .on_click(move |_ev, window, cx| {
                                svc_t.dispatch(AppCommand::SelectAnchor(anchor), Some(window), cx);
                            });
                        if is_sel { btn.primary() } else { btn.ghost() }
                    })),
            )
    }
}
