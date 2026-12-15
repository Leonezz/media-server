mod columns;
mod frames;
mod packets;
mod rows;
#[cfg(test)]
mod tests;

use columns::*;
use rows::*;

use analyzer_app::{AppCommand, ListViewTab, ScrollTarget, SessionState, TransportView};
use analyzer_core::{
    AnalysisSession, DiagnosticSeverity, EntityAnchor, FrameId, InputFormat, MediaFrame, PacketId,
    SessionOrigin, SignalingId, SubUnit, SubUnitId, SubUnitKind, TransportId,
};
use gpui::{
    App, Context, FocusHandle, Focusable, InteractiveElement, IntoElement, ParentElement, Render,
    ScrollStrategy, StatefulInteractiveElement as _, Styled, Subscription, UniformListScrollHandle,
    Window, div, prelude::FluentBuilder, px, uniform_list,
};
use gpui_kit::component::{
    ElementExt as _, Sizable as _,
    menu::{ContextMenuExt as _, PopupMenuItem},
    tab::{Tab, TabBar},
    theme::ActiveTheme as _,
    tooltip::Tooltip,
};
use std::{cell::Cell, rc::Rc};

use crate::{
    components::slots::RowSlot,
    components::{PanelHeader, StatusBadge},
    design::colors,
    presenters::{PresenterRegistry, StyleTarget},
    stores::{AppServices, PanelCache, ViewRevision},
};

pub struct RecordList {
    services: AppServices,
    scroll_handles: PanelCache<[UniformListScrollHandle; 4]>,
    columns: Rc<Cell<ListColumns>>,
    rows: PanelCache<Option<Rc<ListRows>>>,
    focus_handle: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl Focusable for RecordList {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl RecordList {
    pub fn new(services: AppServices, cx: &mut Context<Self>) -> Self {
        let sub = cx.observe(&services.engine, |_, _, cx| cx.notify());
        Self {
            services,
            scroll_handles: PanelCache::default(),
            columns: Rc::new(Cell::new(ListColumns::Narrow)),
            rows: PanelCache::default(),
            focus_handle: cx.focus_handle(),
            _subscriptions: vec![sub],
        }
    }

    fn render_display_row(
        &self,
        row_idx: usize,
        item: &ListDisplayRow,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        match item {
            ListDisplayRow::ContainerHeader => self.render_container_header_row(row_idx, cx),
            ListDisplayRow::Frame { frame_id, matched } => {
                self.render_frame_row(row_idx, *frame_id, *matched, cx)
            }
            ListDisplayRow::SubUnitChild {
                sub_unit_id,
                label,
                byte_len,
                accent,
                is_last,
            } => self.render_sub_unit_child_row(
                row_idx,
                *sub_unit_id,
                label,
                *byte_len,
                *accent,
                *is_last,
                cx,
            ),
            ListDisplayRow::PacketChild {
                packet_id,
                label,
                byte_len,
                is_last,
            } => self.render_packet_child_row(row_idx, *packet_id, label, *byte_len, *is_last, cx),
            ListDisplayRow::FrameChild {
                frame_id,
                label,
                byte_len,
                is_last,
            } => self.render_frame_child_row(row_idx, *frame_id, label, *byte_len, *is_last, cx),
            ListDisplayRow::DetailChild {
                label,
                value,
                is_last,
            } => self.render_detail_child_row(row_idx, label, value, *is_last, cx),
            ListDisplayRow::Packet { packet_id } => self.render_packet_row(row_idx, *packet_id, cx),
            ListDisplayRow::Transport { transport_id } => {
                self.render_event_row(row_idx, EntityAnchor::Transport(*transport_id), cx)
            }
            ListDisplayRow::Signaling { signaling_id } => {
                self.render_event_row(row_idx, EntityAnchor::Signaling(*signaling_id), cx)
            }
        }
    }
}

impl Render for RecordList {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let store = self.services.engine.read(cx);
        let tab = store.active_tab();
        let style = &cx.global::<PresenterRegistry>().style;
        let display_rows = ListRows::cached(self.rows.active(&store.engine), tab, style);
        // A live frame list can be at its tail when the user opens Signaling.
        // Preserve each list's place independently, including across sessions.
        let active_tab = tab.list_tab;
        let scroll_idx = match active_tab {
            ListViewTab::MediaFrames => 0,
            ListViewTab::Packets => 1,
            ListViewTab::Transport => 2,
            ListViewTab::Signaling => 3,
        };
        let scroll_handle = &self.scroll_handles.active(&store.engine)[scroll_idx];
        // Scroll slots stay stable when the Transport tab is omitted.
        let show_transport = tab.transport_view == TransportView::Full;
        let selected_idx = if !show_transport && active_tab == ListViewTab::Signaling {
            2
        } else {
            scroll_idx
        };

        if let Some(req) = self.services.engine.read(cx).last_scroll.clone() {
            let consumed = self.services.viewport.read(cx).last_consumed_scroll_seq >= req.seq;
            if !consumed && req.session_id == self.services.engine.read(cx).active_tab().id {
                self.services.viewport.update(cx, |vp, _| {
                    vp.last_consumed_scroll_seq = req.seq;
                });
                let tab = self.services.engine.read(cx).active_tab();
                let target = display_rows.reveal(tab, req.target);
                if let Some(row) = target {
                    scroll_handle.scroll_to_item(row, ScrollStrategy::Center);
                }
            }
        }

        let store = self.services.engine.read(cx);
        let tab = store.active_tab();
        let frames_cnt = tab.filter.visible_frame_ids.len();
        let packets_cnt = display_rows.packets.len();
        let transport_cnt = tab.session.transport.len();
        let signaling_cnt = tab.session.signaling.len();
        let visible_len = display_rows.len();
        let display_rows = Rc::downgrade(&display_rows);

        let svc_tab = self.services.clone();
        let columns = self.columns.get();
        let measured = self.columns.clone();

        div()
            .relative()
            .size_full()
            .min_w(px(220.))
            .bg(colors::bg_panel())
            .flex()
            .flex_col()
            .child(
                PanelHeader::new().left(
                    TabBar::new("list-tabs")
                        .underline()
                        .xsmall()
                        .selected_index(selected_idx)
                        .child(columns.tab("Frames", frames_cnt))
                        .child(columns.tab("Packets", packets_cnt))
                        .when(show_transport, |tabs| tabs.child(columns.tab("Transport", transport_cnt)))
                        .child(columns.tab("Signaling", signaling_cnt))
                        .on_click(move |idx, window, cx| {
                            let target = match idx {
                                0 => ListViewTab::MediaFrames,
                                1 => ListViewTab::Packets,
                                2 if show_transport => ListViewTab::Transport,
                                _ => ListViewTab::Signaling,
                            };
                            svc_tab.dispatch(AppCommand::SetListTab(target), Some(window), cx);
                        }),
                ),
            )
            .when(visible_len == 0, |el| {
                let hint = match active_tab {
                    ListViewTab::Transport => "No transport records. Open a live HTTP-FLV stream to inspect requests, responses and chunks.",
                    ListViewTab::Signaling => "No protocol control messages. FLV metadata is available under Frames and Packets.",
                    _ => return el,
                };
                el.child(div().p_3().text_xs().text_color(colors::text_secondary()).child(hint))
            })
            .when(active_tab == ListViewTab::MediaFrames, |el| {
                el.child(columns.frame_header())
            })
            .child(
                div().flex_1().min_h_0().w_full().child(
                    uniform_list(
                        "record-list",
                        visible_len,
                        cx.processor(move |this, range: std::ops::Range<usize>, _window, cx| {
                            let Some(rows) = display_rows.upgrade() else {
                                return Vec::new();
                            };
                            if rows.key != RowsKey::new(this.services.engine.read(cx).active_tab())
                            {
                                return Vec::new();
                            }
                            range
                                .filter_map(|row_idx| {
                                    let tab = this.services.engine.read(cx).active_tab();
                                    let item = rows.item(tab, row_idx)?;
                                    Some(
                                        this.render_display_row(row_idx, &item, cx)
                                            .into_any_element(),
                                    )
                                })
                                .collect()
                        }),
                    )
                    .track_scroll(scroll_handle)
                    .h_full(),
                ),
            )
            .on_prepaint(move |bounds, window, _| {
                let next = ListColumns::for_width(bounds.size.width.into());
                if measured.replace(next) != next {
                    window.request_animation_frame();
                }
            })
    }
}
