mod columns;
mod frames;
mod packets;
mod rows;
#[cfg(test)]
mod tests;

use std::{cell::Cell, rc::Rc};

use columns::*;
use rows::*;

use analyzer_app::{AppCommand, ListViewTab, ScrollTarget, SessionState, TransportView};
use analyzer_core::{
    AnalysisSession, DiagnosticSeverity, EntityAnchor, FrameId, InputFormat, MediaFrame, PacketId,
    SessionOrigin, SignalingId, SubUnit, SubUnitId, SubUnitKind, TransportId,
};
use gpui::{
    App, Context, FocusHandle, Focusable, InteractiveElement, IntoElement, ParentElement, Render,
    ScrollStrategy, StatefulInteractiveElement as _, Styled, Subscription, Window, div,
    prelude::FluentBuilder, px, uniform_list,
};
use gpui_kit::component::{
    ElementExt as _,
    menu::{ContextMenuExt as _, DropdownMenu as _, PopupMenuItem},
    scroll::{Scrollbar, ScrollbarMode},
    theme::ActiveTheme as _,
    tooltip::Tooltip,
};
use rust_i18n::t;

use crate::{
    components::slots::{RowScroll, RowSlot},
    components::{PanelHeader, StatusBadge, tool},
    design::colors,
    presenters::{PresenterRegistry, StyleTarget},
    stores::{AppServices, PanelCache, ViewRevision},
};

/// One selected row for keyboard movement, paint and accessibility, even
/// when a child and its parent both refer to the inspected frame.
#[derive(Clone, Copy)]
struct RowPosition {
    index: usize,
    selected: bool,
}

pub struct RecordList {
    services: AppServices,
    scroll_handles: PanelCache<[RowScroll; 4]>,
    columns: Rc<Cell<ListColumns>>,
    rows: PanelCache<Option<Rc<ListRows>>>,
    keyboard_reveal: Option<(analyzer_app::SessionId, ListViewTab)>,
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
            keyboard_reveal: None,
            focus_handle: cx.focus_handle(),
            _subscriptions: vec![sub],
        }
    }

    pub(crate) fn cursor_command(
        &mut self,
        horizontal: bool,
        forward: bool,
        cx: &App,
    ) -> Option<AppCommand> {
        let store = self.services.engine.read(cx);
        let tab = store.active_tab();
        let rows = ListRows::cached(self.rows.active(&store.engine), tab);
        let command = if horizontal {
            rows.branch(tab, forward)
        } else {
            rows.step(tab, forward)
        }?;
        self.keyboard_reveal = Some((tab.id, tab.list_tab));
        Some(command)
    }

    fn render_display_row(
        &self,
        position: RowPosition,
        item: &ListDisplayRow,
        max_bytes: usize,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        match item {
            ListDisplayRow::ContainerHeader => self.render_container_header_row(position, cx),
            ListDisplayRow::Frame { frame_id, matched } => {
                self.render_frame_row(position, *frame_id, *matched, max_bytes, cx)
            }
            ListDisplayRow::Linked {
                target,
                label,
                byte_len,
                is_last,
            } => self.render_linked_row(position, *target, label, *byte_len, *is_last, cx),
            ListDisplayRow::DetailChild {
                label,
                value,
                is_last,
            } => self.render_detail_child_row(position.index, label, value, *is_last),
            ListDisplayRow::Packet { packet_id } => {
                self.render_packet_row(position, *packet_id, cx)
            }
            ListDisplayRow::Transport { transport_id } => {
                self.render_event_row(position, EntityAnchor::Transport(*transport_id), cx)
            }
            ListDisplayRow::Signaling { signaling_id } => {
                self.render_event_row(position, EntityAnchor::Signaling(*signaling_id), cx)
            }
        }
    }
}

impl Render for RecordList {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let store = self.services.engine.read(cx);
        let tab = store.active_tab();
        let display_rows = ListRows::cached(self.rows.active(&store.engine), tab);
        // A live frame list can be at its tail when the user opens Signaling.
        // Preserve each list's place independently, including across sessions.
        let active_tab = tab.list_tab;
        let scroll_idx = match active_tab {
            ListViewTab::MediaFrames => 0,
            ListViewTab::Packets => 1,
            ListViewTab::Transport => 2,
            ListViewTab::Signaling => 3,
        };
        let cursor = display_rows.cursor(tab);
        let scroll_handle = self.scroll_handles.active(&store.engine)[scroll_idx]
            .layout(crate::design::metrics().row, cursor);
        // Resolve after dispatch, since expanding or collapsing rows changes
        // their indices. Keep an already visible cursor still and let other
        // panels independently consume the frame or packet reveal.
        let keyboard = self.keyboard_reveal.take() == Some((tab.id, active_tab));
        let mut jump = None;
        if let Some(req) = &store.last_scroll
            && req.session_id == tab.id
            && self.services.viewport.read(cx).last_consumed_scroll_seq < req.seq
        {
            jump = display_rows.reveal(tab, req.target.clone());
            let seq = req.seq;
            self.services
                .viewport
                .update(cx, |vp, _| vp.last_consumed_scroll_seq = seq);
        }

        let tab = self.services.engine.read(cx).active_tab();
        if keyboard && let Some(row) = cursor {
            scroll_handle.scroll_to_item(row, ScrollStrategy::Nearest);
        } else if let Some(row) = jump {
            scroll_handle.scroll_to_item(row, ScrollStrategy::Center);
        }

        let frames_cnt = tab.filter.visible_frame_ids.len();
        let packets_cnt = display_rows.packets.len();
        let transport_cnt = tab.session.transport.len();
        let signaling_cnt = tab.session.signaling.len();
        let visible_len = display_rows.len();
        let display_rows = Rc::downgrade(&display_rows);

        let svc_tab = self.services.clone();
        let options = [
            (
                ListViewTab::MediaFrames,
                t!("records_frame_type"),
                frames_cnt,
            ),
            (ListViewTab::Packets, t!("interleave_packets"), packets_cnt),
            (ListViewTab::Transport, t!("layer_transport"), transport_cnt),
            (
                ListViewTab::Signaling,
                t!("present_signaling"),
                signaling_cnt,
            ),
        ];
        let (_, ref title, count) = options[scroll_idx];
        let transport = tab.transport_view == TransportView::Full;
        let picker = tool("record-kind")
            .icon(gpui::assets::IconName::List)
            .accessibility_label(t!("records_title", category = title, count = count))
            .label(title.clone())
            .dropdown_caret(true)
            .dropdown_menu(move |menu, _, _| {
                let mut menu = menu.label(t!("records_kind"));
                for (kind, label, total) in options.iter().cloned() {
                    if kind == ListViewTab::Transport && !transport {
                        continue;
                    }
                    let svc = svc_tab.clone();
                    menu = menu.item(
                        PopupMenuItem::new(format!("{label}     {total}"))
                            .checked(kind == active_tab)
                            .on_click(move |_, w, cx| {
                                svc.dispatch(AppCommand::SetListTab(kind), Some(w), cx)
                            }),
                    );
                }
                menu
            });
        let columns = self.columns.get();
        let measured = self.columns.clone();

        div()
            .relative()
            .size_full()
            .min_w_0()
            .bg(colors::deck())
            .border_r_1()
            .border_color(colors::border())
            .flex()
            .flex_col()
            .child(
                PanelHeader::new().left(picker).right(
                    div()
                        .text_size(crate::design::metrics().small)
                        .text_color(colors::text_muted())
                        .child(t!("filter_bar_count", count = count).into_owned()),
                ),
            )
            .when(visible_len == 0, |el| {
                let hint = match active_tab {
                    ListViewTab::Transport => {
                        t!("records_no_transport")
                    }
                    ListViewTab::Signaling => t!("records_no_signal"),
                    _ => t!("records_none"),
                };
                el.child(
                    div()
                        .p_3()
                        .text_xs()
                        .text_color(colors::text_secondary())
                        .child(hint),
                )
            })
            .when(active_tab == ListViewTab::MediaFrames, |el| {
                el.child(
                    div()
                        .pr(Scrollbar::width())
                        .child(columns.frame_header(tab)),
                )
            })
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .pr(Scrollbar::width())
                    .child(
                        uniform_list(
                            "record-list",
                            visible_len,
                            cx.processor(
                                move |this, range: std::ops::Range<usize>, _window, cx| {
                                    let Some(rows) = display_rows.upgrade() else {
                                        return Vec::new();
                                    };
                                    if rows.key
                                        != RowsKey::new(this.services.engine.read(cx).active_tab())
                                    {
                                        return Vec::new();
                                    }
                                    let tab = this.services.engine.read(cx).active_tab();
                                    #[cfg(feature = "diagnostics")]
                            let batch =
                                tracing::trace_span!(target: "analyzer::perf", "Record rows",
                                session = tab.id.0, first = range.start, requested = range.len(),
                                rows = tracing::field::Empty)
                                .entered();
                                    let items = range
                                        .filter_map(|row_idx| {
                                            Some((row_idx, rows.item(tab, row_idx)?))
                                        })
                                        .collect::<Vec<_>>();
                                    #[cfg(feature = "diagnostics")]
                                    batch.record("rows", items.len());
                                    let max_bytes = items
                                        .iter()
                                        .filter_map(|(_, item)| match item {
                                            ListDisplayRow::Frame { frame_id, .. } => {
                                                Some(tab.session.frame_byte_len(*frame_id))
                                            }
                                            _ => None,
                                        })
                                        .max()
                                        .unwrap_or_default();
                                    items
                                        .into_iter()
                                        .map(|(row_idx, item)| {
                                            let position = RowPosition {
                                                index: row_idx,
                                                selected: Some(row_idx) == cursor,
                                            };
                                            this.render_display_row(position, &item, max_bytes, cx)
                                                .into_any_element()
                                        })
                                        .collect()
                                },
                            ),
                        )
                        .track_scroll(scroll_handle)
                        .h_full(),
                    )
                    .child(
                        Scrollbar::vertical(scroll_handle)
                            .id(("records-scroll", scroll_idx))
                            .viewport_from_layout()
                            .mode(ScrollbarMode::Always)
                            .styles(|s| {
                                s.thumb(|t| t.bg(colors::text_muted()).radius(px(5.)))
                                    .thumb_hover(|t| t.bg(colors::accent()).radius(px(5.)))
                                    .thumb_active(|t| t.bg(colors::accent()).radius(px(5.)))
                            }),
                    ),
            )
            .on_prepaint(move |bounds, window, _| {
                let next = ListColumns::for_width((bounds.size.width - Scrollbar::width()).into());
                if measured.replace(next) != next {
                    window.request_animation_frame();
                }
            })
    }
}
