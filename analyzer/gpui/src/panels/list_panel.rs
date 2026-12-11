use analyzer_app::{AppCommand, ListViewTab, ScrollTarget, WorkspaceMode};
use analyzer_core::{EntityAnchor, FrameKind};
use gpui::{
    App, Context, EventEmitter, FocusHandle, Focusable, InteractiveElement, IntoElement,
    ParentElement, Render, ScrollStrategy, StatefulInteractiveElement, Styled, Subscription,
    UniformListScrollHandle, Window, div, prelude::FluentBuilder, px, uniform_list,
};
use gpui_kit::component::{
    Sizable as _,
    dock::{BasePanel, Panel as DockPanel, PanelEvent},
    tab::{Tab, TabBar},
};

use crate::{
    components::{PanelHeader, StatusBadge},
    stores::AppServices,
    theme::colors,
};

pub struct ListPanel {
    services: AppServices,
    scroll_handle: UniformListScrollHandle,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<PanelEvent> for ListPanel {}

impl Focusable for ListPanel {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl BasePanel for ListPanel {
    fn panel_name(&self) -> &'static str {
        "yams.frame_list"
    }

    fn visible(&self, cx: &App) -> bool {
        self.services.engine.read(cx).engine.mode == WorkspaceMode::Workbench
    }

    fn closable(&self, _cx: &App) -> bool {
        false
    }
}

impl DockPanel for ListPanel {
    fn title(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        "ZONE 2 · MULTIVIEW LIST"
    }

    fn inner_padding(&self, _cx: &App) -> bool {
        false
    }

    fn title_bar(&self, _cx: &App) -> bool {
        false
    }
}

impl ListPanel {
    pub fn new(services: AppServices, cx: &mut Context<Self>) -> Self {
        let sub = cx.observe(&services.engine, |_, _, cx| cx.notify());
        Self {
            services,
            scroll_handle: UniformListScrollHandle::new(),
            focus_handle: cx.focus_handle(),
            _subscriptions: vec![sub],
        }
    }

    fn render_frame_row(&self, row_idx: usize, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let store = self.services.engine.read(cx);
        let tab = store.active_tab();
        let Some(&(frame_id, matched)) = tab.visible_frame_ids.get(row_idx) else {
            return div().into_any_element();
        };
        let Some(frame) = tab.session.frame(frame_id) else {
            return div().into_any_element();
        };

        let is_selected = tab.selected_frame == Some(frame_id);
        let is_expanded = tab.expanded_frame == Some(frame_id);
        let selected_sub = tab.selected_sub_unit;
        let selected_pkt = tab.selected_packet;

        let issues = tab.session.issues_for_frame(frame_id);
        let has_issue = frame.is_corrupted || !issues.is_empty();
        let sub_units = tab.session.sub_units_of(frame_id);
        let packets = tab.session.packets_of(frame_id);

        let badge = if has_issue {
            StatusBadge::new(frame.kind.short_badge()).danger()
        } else if frame.is_error_propagated {
            StatusBadge::new(frame.kind.short_badge()).warn()
        } else {
            match frame.kind {
                FrameKind::VideoKey => StatusBadge::new(frame.kind.short_badge()).keyframe(),
                FrameKind::VideoDelta => StatusBadge::new(frame.kind.short_badge()).muted(),
                FrameKind::Audio => StatusBadge::new(frame.kind.short_badge()).audio(),
                FrameKind::Config => StatusBadge::new(frame.kind.short_badge()).config(),
                FrameKind::Script | FrameKind::Signaling => {
                    StatusBadge::new(frame.kind.short_badge())
                }
            }
        };

        let row_bg = if is_selected {
            colors::accent_blue_dim()
        } else if has_issue {
            colors::error_crimson_dim()
        } else if frame.is_error_propagated {
            colors::warn_amber_dim()
        } else {
            colors::bg_panel()
        };

        let frame_idx = frame.index;
        let codec_name = frame.codec.short_name().to_owned();
        let dts_ms = frame.dts_ms;
        let pts_ms = frame.pts_ms;
        let byte_len = frame.byte_range.len();

        let su_items: Vec<_> = sub_units
            .into_iter()
            .map(|su| (su.id, su.label.clone(), su.byte_range.len()))
            .collect();
        let pkt_items: Vec<_> = packets
            .into_iter()
            .map(|p| {
                (
                    p.id,
                    format!("{}#{}", p.protocol, p.index),
                    p.byte_range.len(),
                )
            })
            .collect();
        let total_drill = su_items.len() + pkt_items.len();

        let svc_sel = self.services.clone();
        let svc_exp = self.services.clone();

        div()
            .id(("frame-row", row_idx))
            .w_full()
            .mb(px(2.))
            .px_2()
            .py(px(5.))
            .rounded_sm()
            .bg(row_bg)
            .border_1()
            .border_color(if is_selected {
                colors::accent_blue()
            } else {
                colors::border()
            })
            .opacity(if matched { 1.0 } else { 0.32 })
            .flex()
            .flex_col()
            .gap_1()
            .cursor_pointer()
            .on_click(move |_ev, window, cx| {
                svc_sel.dispatch(
                    AppCommand::SelectAnchor(EntityAnchor::Frame(frame_id)),
                    Some(window),
                    cx,
                );
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .text_xs()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .text_color(colors::text_muted())
                                    .child(format!("#{frame_idx:03}")),
                            )
                            .child(badge)
                            .child(div().text_color(colors::text_primary()).child(codec_name))
                            .when(total_drill > 0, |el| {
                                el.child(
                                    div()
                                        .id(("expand-su", row_idx))
                                        .px_1()
                                        .rounded_sm()
                                        .bg(colors::bg_elevated())
                                        .text_color(colors::text_secondary())
                                        .on_click(move |_ev, window, cx| {
                                            cx.stop_propagation();
                                            svc_exp.dispatch(
                                                AppCommand::ToggleExpandedFrame(frame_id),
                                                Some(window),
                                                cx,
                                            );
                                        })
                                        .child(if is_expanded {
                                            format!("▼ {total_drill}")
                                        } else {
                                            format!("▶ {total_drill}")
                                        }),
                                )
                            }),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .text_color(colors::text_secondary())
                            .child(format!("D:{dts_ms}"))
                            .child(format!("P:{pts_ms}ms"))
                            .child(format!("{byte_len}B")),
                    ),
            )
            .when(is_expanded && !su_items.is_empty(), |el| {
                el.child(
                    div()
                        .flex()
                        .items_center()
                        .flex_wrap()
                        .gap_1()
                        .pt_1()
                        .child(
                            div()
                                .text_xs()
                                .text_color(colors::text_muted())
                                .child("Units:"),
                        )
                        .children(su_items.into_iter().enumerate().map(
                            |(su_i, (su_id, label, len))| {
                                let active = selected_sub == Some(su_id);
                                let svc_su = self.services.clone();
                                div()
                                    .id(("su-pill", su_i))
                                    .px_2()
                                    .py(px(2.))
                                    .rounded_sm()
                                    .bg(if active {
                                        colors::accent_blue_dim()
                                    } else {
                                        colors::bg_elevated()
                                    })
                                    .border_1()
                                    .border_color(if active {
                                        colors::accent_blue()
                                    } else {
                                        colors::border_bright()
                                    })
                                    .text_xs()
                                    .text_color(if active {
                                        colors::text_primary()
                                    } else {
                                        colors::accent_blue()
                                    })
                                    .cursor_pointer()
                                    .on_click(move |_ev, window, cx| {
                                        cx.stop_propagation();
                                        svc_su.dispatch(
                                            AppCommand::SelectAnchor(EntityAnchor::SubUnit(su_id)),
                                            Some(window),
                                            cx,
                                        );
                                    })
                                    .child(format!("{label} ({len}B)"))
                            },
                        )),
                )
            })
            .when(is_expanded && !pkt_items.is_empty(), |el| {
                el.child(
                    div()
                        .flex()
                        .items_center()
                        .flex_wrap()
                        .gap_1()
                        .child(
                            div()
                                .text_xs()
                                .text_color(colors::text_muted())
                                .child("Pkts:"),
                        )
                        .children(pkt_items.into_iter().enumerate().map(
                            |(p_i, (pkt_id, label, len))| {
                                let active = selected_pkt == Some(pkt_id);
                                let svc_p = self.services.clone();
                                div()
                                    .id(("pkt-pill", p_i))
                                    .px_2()
                                    .py(px(2.))
                                    .rounded_sm()
                                    .bg(if active {
                                        colors::accent_blue_dim()
                                    } else {
                                        colors::bg_surface()
                                    })
                                    .border_1()
                                    .border_color(if active {
                                        colors::accent_blue()
                                    } else {
                                        colors::border()
                                    })
                                    .text_xs()
                                    .text_color(colors::config_cyan())
                                    .cursor_pointer()
                                    .on_click(move |_ev, window, cx| {
                                        cx.stop_propagation();
                                        svc_p.dispatch(
                                            AppCommand::SelectAnchor(EntityAnchor::Packet(pkt_id)),
                                            Some(window),
                                            cx,
                                        );
                                    })
                                    .child(format!("{label} {len}B"))
                            },
                        )),
                )
            })
            .into_any_element()
    }

    fn render_packet_row(&self, row_idx: usize, cx: &mut Context<Self>) -> impl IntoElement {
        let store = self.services.engine.read(cx);
        let tab = store.active_tab();
        let Some(pkt) = tab.session.packets.get(row_idx) else {
            return div().into_any_element();
        };
        let pkt_id = pkt.id;
        let is_selected = tab.selected_packet == Some(pkt_id)
            || (tab.selected_packet.is_none()
                && pkt
                    .all_frame_ids()
                    .any(|fid| Some(fid) == tab.selected_frame));
        let pkt_index = pkt.index;
        let pkt_summary = pkt.summary.clone();
        let pkt_len = pkt.byte_range.len();
        let svc_pkt = self.services.clone();

        div()
            .id(("pkt-row", row_idx))
            .w_full()
            .mb(px(2.))
            .px_2()
            .py(px(4.))
            .rounded_sm()
            .bg(if is_selected {
                colors::accent_blue_dim()
            } else {
                colors::bg_surface()
            })
            .border_1()
            .border_color(if is_selected {
                colors::accent_blue()
            } else {
                colors::border()
            })
            .text_xs()
            .cursor_pointer()
            .on_click(move |_ev, window, cx| {
                svc_pkt.dispatch(
                    AppCommand::SelectAnchor(EntityAnchor::Packet(pkt_id)),
                    Some(window),
                    cx,
                );
            })
            .flex()
            .items_center()
            .justify_between()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_color(colors::text_muted())
                            .child(format!("PKT #{pkt_index}")),
                    )
                    .child(div().text_color(colors::text_primary()).child(pkt_summary)),
            )
            .child(
                div()
                    .text_color(colors::text_secondary())
                    .child(format!("{pkt_len} B")),
            )
            .into_any_element()
    }

    fn render_signaling_row(&self, row_idx: usize, cx: &mut Context<Self>) -> impl IntoElement {
        let store = self.services.engine.read(cx);
        let tab = store.active_tab();
        let Some(sig) = tab.session.signaling.get(row_idx) else {
            return div().into_any_element();
        };
        let sig_id = sig.id;
        let is_selected = tab.selected_signaling == Some(sig_id);
        let protocol = sig.protocol.clone();
        let direction = sig.direction.clone();
        let summary = sig.summary.clone();
        let ts_ms = sig.timestamp_us / 1000;
        let svc_sig = self.services.clone();

        div()
            .id(("sig-row", row_idx))
            .w_full()
            .mb(px(2.))
            .px_2()
            .py(px(5.))
            .rounded_sm()
            .bg(if is_selected {
                colors::accent_blue_dim()
            } else {
                colors::bg_surface()
            })
            .border_1()
            .border_color(if is_selected {
                colors::accent_blue()
            } else {
                colors::border()
            })
            .text_xs()
            .cursor_pointer()
            .on_click(move |_ev, window, cx| {
                svc_sig.dispatch(
                    AppCommand::SelectAnchor(EntityAnchor::Signaling(sig_id)),
                    Some(window),
                    cx,
                );
            })
            .flex()
            .items_center()
            .justify_between()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(StatusBadge::new(direction).muted())
                    .child(div().text_color(colors::config_cyan()).child(protocol))
                    .child(div().text_color(colors::text_primary()).child(summary)),
            )
            .child(
                div()
                    .text_color(colors::text_muted())
                    .child(format!("{ts_ms} ms")),
            )
            .into_any_element()
    }
}

impl Render for ListPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(req) = self.services.engine.read(cx).last_scroll.clone() {
            let consumed = self.services.viewport.read(cx).last_consumed_scroll_seq >= req.seq;
            if !consumed {
                self.services.viewport.update(cx, |vp, _| {
                    vp.last_consumed_scroll_seq = req.seq;
                });
                if let ScrollTarget::ListRow(row) = req.target {
                    self.scroll_handle
                        .scroll_to_item(row, ScrollStrategy::Center);
                }
            }
        }

        let store = self.services.engine.read(cx);
        let tab = store.active_tab();
        let active_tab = tab.list_tab;
        let selected_idx = match active_tab {
            ListViewTab::MediaFrames => 0,
            ListViewTab::Packets => 1,
            ListViewTab::Signaling => 2,
        };
        let frames_cnt = tab.session.frames.len();
        let packets_cnt = tab.session.packets.len();
        let signaling_cnt = tab.session.signaling.len();
        let visible_len = match active_tab {
            ListViewTab::MediaFrames => tab.visible_frame_ids.len(),
            ListViewTab::Packets => packets_cnt,
            ListViewTab::Signaling => signaling_cnt,
        };

        let svc_tab = self.services.clone();

        div()
            .size_full()
            .min_w(px(220.))
            .bg(colors::bg_panel())
            .flex()
            .flex_col()
            .child(
                PanelHeader::new().left(
                    TabBar::new("list-tabs")
                        .segmented()
                        .xsmall()
                        .selected_index(selected_idx)
                        .child(Tab::new().label(format!("Frames ({frames_cnt})")))
                        .child(Tab::new().label(format!("Packets ({packets_cnt})")))
                        .child(Tab::new().label(format!("Signaling ({signaling_cnt})")))
                        .on_click(move |idx, window, cx| {
                            let target = match idx {
                                0 => ListViewTab::MediaFrames,
                                1 => ListViewTab::Packets,
                                _ => ListViewTab::Signaling,
                            };
                            svc_tab.dispatch(AppCommand::SetListTab(target), Some(window), cx);
                        }),
                ),
            )
            .child(
                div().flex_1().min_h_0().w_full().p_1().child(
                    uniform_list(
                        "zone2-list",
                        visible_len,
                        cx.processor(move |this, range: std::ops::Range<usize>, _window, cx| {
                            let mode = this.services.engine.read(cx).active_tab().list_tab;
                            match mode {
                                ListViewTab::MediaFrames => range
                                    .map(|row_idx| {
                                        this.render_frame_row(row_idx, cx).into_any_element()
                                    })
                                    .collect(),
                                ListViewTab::Packets => range
                                    .map(|row_idx| {
                                        this.render_packet_row(row_idx, cx).into_any_element()
                                    })
                                    .collect(),
                                ListViewTab::Signaling => range
                                    .map(|row_idx| {
                                        this.render_signaling_row(row_idx, cx).into_any_element()
                                    })
                                    .collect(),
                            }
                        }),
                    )
                    .track_scroll(&self.scroll_handle)
                    .h_full(),
                ),
            )
    }
}
