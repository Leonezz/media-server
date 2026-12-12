use analyzer_app::{AppCommand, ListViewTab, ScrollTarget, SessionState, WorkspaceMode};
use analyzer_core::{EntityAnchor, FrameId, FrameKind, PacketId, SignalingId, SubUnitId};
use gpui::{
    App, Context, EventEmitter, FocusHandle, Focusable, InteractiveElement, IntoElement,
    ParentElement, Render, ScrollStrategy, StatefulInteractiveElement as _, Styled, Subscription,
    UniformListScrollHandle, Window, div, prelude::FluentBuilder, px, uniform_list,
};
use gpui_kit::component::{
    Sizable as _,
    dock::{BasePanel, Panel as DockPanel, PanelEvent},
    menu::{ContextMenuExt as _, PopupMenuItem},
    tab::{Tab, TabBar},
    theme::ActiveTheme as _,
};
use std::rc::Rc;

use crate::{
    components::{PanelHeader, StatusBadge},
    presenters::{PresenterRegistry, StyleTarget},
    slots::RowSlot,
    stores::AppServices,
    theme::colors,
};

pub struct ListPanel {
    services: AppServices,
    scroll_handle: UniformListScrollHandle,
    rows: Option<Rc<ListRows>>,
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

#[derive(Clone)]
enum ListDisplayRow {
    ContainerHeader,
    Frame {
        frame_id: FrameId,
        matched: bool,
    },
    SubUnitChild {
        sub_unit_id: SubUnitId,
        label: String,
        byte_len: usize,
        accent: gpui::Hsla,
        is_last: bool,
    },
    PacketChild {
        packet_id: PacketId,
        label: String,
        byte_len: usize,
        is_last: bool,
    },
    FrameChild {
        frame_id: FrameId,
        label: String,
        byte_len: usize,
        is_last: bool,
    },
    DetailChild {
        label: String,
        value: String,
        is_last: bool,
    },
    Packet {
        packet_id: PacketId,
    },
    Signaling {
        signaling_id: SignalingId,
    },
}

#[derive(PartialEq, Eq)]
struct RowsKey {
    session: analyzer_app::SessionId,
    revision: u64,
    filter_revision: u64,
    list: ListViewTab,
    frame: Option<FrameId>,
    packet: Option<PacketId>,
    signaling: Option<SignalingId>,
}

struct ListRows {
    key: RowsKey,
    rows: Vec<ListDisplayRow>,
    /// Ordered primary entity IDs and their positions, including any preceding children.
    positions: Vec<(u32, usize)>,
}

impl ListRows {
    fn cached(
        cache: &mut Option<Rc<Self>>,
        tab: &SessionState,
        style: &crate::presenters::style::VisualStyleResolver,
    ) -> Rc<Self> {
        let key = RowsKey {
            session: tab.id,
            revision: tab.session.revision,
            filter_revision: tab.filter.revision,
            list: tab.list_tab,
            frame: tab.expanded_frame,
            packet: tab.expanded_packet,
            signaling: tab.expanded_signaling,
        };
        if let Some(existing) = cache
            && existing.key == key
        {
            return existing.clone();
        }
        let rows = build_display_rows(tab, style);
        let positions = rows
            .iter()
            .enumerate()
            .filter_map(|(row, item)| {
                let id = match item {
                    ListDisplayRow::Frame { frame_id, .. } => frame_id.0,
                    ListDisplayRow::Packet { packet_id } => packet_id.0,
                    ListDisplayRow::Signaling { signaling_id } => signaling_id.0,
                    _ => return None,
                };
                Some((id, row))
            })
            .collect();
        let result = Rc::new(Self {
            key,
            rows,
            positions,
        });
        *cache = Some(result.clone());
        result
    }

    fn reveal(&self, tab: &SessionState, target: ScrollTarget) -> Option<usize> {
        let id = match (tab.list_tab, target) {
            (_, ScrollTarget::ListRow(row)) => return (row < self.rows.len()).then_some(row),
            (ListViewTab::MediaFrames, ScrollTarget::TimelineFrame(fid)) => fid.0,
            (ListViewTab::Packets, ScrollTarget::TimelinePacket(pid)) => pid.0,
            (ListViewTab::Packets, ScrollTarget::TimelineFrame(fid)) => {
                tab.selection
                    .selected_packet
                    .or_else(|| tab.session.frame(fid)?.packet_ids.first().copied())?
                    .0
            }
            (ListViewTab::Signaling, ScrollTarget::TimelineFrame(_)) => {
                tab.selection.selected_signaling?.0
            }
            _ => return None,
        };
        let at = self
            .positions
            .binary_search_by_key(&id, |&(entity, _)| entity)
            .ok()?;
        Some(self.positions[at].1)
    }
}

fn build_display_rows(
    tab: &SessionState,
    style: &crate::presenters::style::VisualStyleResolver,
) -> Vec<ListDisplayRow> {
    let mut rows = Vec::new();
    match tab.list_tab {
        ListViewTab::MediaFrames => {
            for &(frame_id, matched) in &tab.filter.visible_frame_ids {
                rows.push(ListDisplayRow::Frame { frame_id, matched });
                if tab.expanded_frame == Some(frame_id) {
                    let mut sub_units = tab.session.sub_units_of(frame_id);
                    let packets = tab.session.packets_of(frame_id);
                    let show_pkts = packets.len() > 1
                        || (tab.session.origin == analyzer_core::SessionOrigin::LiveTransport
                            && !packets.is_empty());
                    if show_pkts {
                        sub_units.retain(|su| {
                            !matches!(su.kind, analyzer_core::SubUnitKind::RtpPacket { .. })
                        });
                    }
                    let su_len = sub_units.len();
                    let pkt_len = if show_pkts { packets.len() } else { 0 };
                    for (idx, su) in sub_units.into_iter().enumerate() {
                        let tok = style.resolve(&StyleTarget::SubUnit(&su.kind));
                        rows.push(ListDisplayRow::SubUnitChild {
                            sub_unit_id: su.id,
                            label: su.label.clone(),
                            byte_len: su.byte_range.len(),
                            accent: tok.accent,
                            is_last: pkt_len == 0 && idx + 1 == su_len,
                        });
                    }
                    if show_pkts {
                        for (idx, pkt) in packets.into_iter().enumerate() {
                            rows.push(ListDisplayRow::PacketChild {
                                packet_id: pkt.id,
                                label: format!("{} #{}", pkt.protocol, pkt.index),
                                byte_len: pkt.byte_range.len(),
                                is_last: idx + 1 == pkt_len,
                            });
                        }
                    }
                }
            }
        }
        ListViewTab::Packets => {
            if tab.session.container_header_range.is_some() {
                rows.push(ListDisplayRow::ContainerHeader);
            }
            for pkt in &tab.session.packets {
                if pkt.frame_id.is_some() && !pkt.all_frame_ids().any(|id| tab.frame_visible(id)) {
                    continue;
                }
                rows.push(ListDisplayRow::Packet { packet_id: pkt.id });
                if tab.expanded_packet == Some(pkt.id) {
                    let frame_ids: Vec<FrameId> = pkt.all_frame_ids().collect();
                    let mut sub_units = Vec::new();
                    for &fid in &frame_ids {
                        for su in tab.session.sub_units_of(fid) {
                            sub_units.push(su);
                        }
                    }
                    let total_children = frame_ids.len() + sub_units.len();
                    let mut emitted = 0usize;
                    for fid in frame_ids {
                        if let Some(frame) = tab.session.frame(fid) {
                            emitted += 1;
                            rows.push(ListDisplayRow::FrameChild {
                                frame_id: fid,
                                label: format!(
                                    "#{} {} {}",
                                    frame.index,
                                    frame.kind.short_badge(),
                                    frame.codec.short_name()
                                ),
                                byte_len: tab.session.frame_byte_len(frame.id),
                                is_last: emitted == total_children,
                            });
                        }
                    }
                    for su in sub_units {
                        emitted += 1;
                        let tok = style.resolve(&StyleTarget::SubUnit(&su.kind));
                        rows.push(ListDisplayRow::SubUnitChild {
                            sub_unit_id: su.id,
                            label: su.label.clone(),
                            byte_len: su.byte_range.len(),
                            accent: tok.accent,
                            is_last: emitted == total_children,
                        });
                    }
                }
            }
        }
        ListViewTab::Signaling => {
            for sig in &tab.session.signaling {
                rows.push(ListDisplayRow::Signaling {
                    signaling_id: sig.id,
                });
                if tab.expanded_signaling == Some(sig.id) {
                    let mut details: Vec<(String, String)> = Vec::new();
                    if let Some(ref raw) = sig.raw_text {
                        for line in raw.lines().take(4) {
                            let trimmed = line.trim();
                            if !trimmed.is_empty() {
                                details.push(("TEXT".to_owned(), trimmed.to_owned()));
                            }
                        }
                    }
                    if details.is_empty() {
                        details.push((
                            "SPAN".to_owned(),
                            format!(
                                "0x{:x}..0x{:x} ({} B)",
                                sig.byte_range.start,
                                sig.byte_range.end,
                                sig.byte_range.len()
                            ),
                        ));
                    }
                    let has_frame = sig.frame_id.is_some();
                    let d_len = details.len();
                    for (idx, (label, value)) in details.into_iter().enumerate() {
                        rows.push(ListDisplayRow::DetailChild {
                            label,
                            value,
                            is_last: !has_frame && idx + 1 == d_len,
                        });
                    }
                    if let Some(fid) = sig.frame_id
                        && let Some(frame) = tab.session.frame(fid)
                    {
                        rows.push(ListDisplayRow::FrameChild {
                            frame_id: fid,
                            label: format!("#{} {}", frame.index, frame.summary),
                            byte_len: tab.session.frame_byte_len(frame.id),
                            is_last: true,
                        });
                    }
                }
            }
        }
    }
    rows
}

impl ListPanel {
    pub fn new(services: AppServices, cx: &mut Context<Self>) -> Self {
        let sub = cx.observe(&services.engine, |_, _, cx| cx.notify());
        Self {
            services,
            scroll_handle: UniformListScrollHandle::new(),
            rows: None,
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
            ListDisplayRow::Signaling { signaling_id } => {
                self.render_signaling_row(row_idx, *signaling_id, cx)
            }
        }
    }

    fn render_container_header_row(
        &self,
        row_idx: usize,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let store = self.services.engine.read(cx);
        let tab = store.active_tab();
        let Some(range) = tab.session.container_header_range.clone() else {
            return div().into_any_element();
        };
        let is_selected = tab.selection.anchor == EntityAnchor::ContainerHeader;
        let fmt_label = tab.session.format.short_label();
        let svc = self.services.clone();

        let mono_font = cx.theme().mono_font_family.clone();
        let left = div()
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .gap_2()
            .child(div().w(px(34.)).flex_none())
            .child(
                div()
                    .w(px(38.))
                    .flex_none()
                    .font_family(mono_font.clone())
                    .text_color(colors::text_muted())
                    .child("#HDR"),
            )
            .child(StatusBadge::new("HDR").config().fixed_w(px(78.)))
            .child(
                div()
                    .text_color(colors::text_primary())
                    .truncate()
                    .child(format!("{fmt_label} Container Header")),
            );
        let right = div()
            .w(px(58.))
            .flex_none()
            .font_family(mono_font)
            .text_right()
            .text_color(colors::text_secondary())
            .child(format!("{} B", range.len()));

        RowSlot::new(("hdr-row", row_idx), left, right)
            .bg(if is_selected {
                colors::accent_blue_dim()
            } else {
                colors::bg_surface()
            })
            .border_color(if is_selected {
                colors::accent_blue()
            } else {
                colors::border()
            })
            .on_click(move |_ev, window, cx| {
                svc.dispatch(
                    AppCommand::SelectAnchor(EntityAnchor::ContainerHeader),
                    Some(window),
                    cx,
                );
            })
            .into_any_element()
    }

    fn render_frame_row(
        &self,
        row_idx: usize,
        frame_id: FrameId,
        matched: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let store = self.services.engine.read(cx);
        let tab = store.active_tab();
        let Some(frame) = tab.session.frame(frame_id) else {
            return div().into_any_element();
        };

        let is_selected = tab.selection.selected_frame == Some(frame_id);
        let is_expanded = tab.expanded_frame == Some(frame_id);
        let has_marks = tab.navigation.mark_in.is_some() || tab.navigation.mark_out.is_some();

        let issues = tab.session.issues_for_frame(frame_id);
        let has_issue = frame.is_corrupted || !issues.is_empty();
        let pkts_len = tab.session.packets_of(frame_id).len();
        let total_drill =
            tab.session.sub_units_of(frame_id).len() + if pkts_len > 1 { pkts_len } else { 0 };

        let frame_tok = cx
            .global::<PresenterRegistry>()
            .style
            .resolve(&StyleTarget::Frame {
                kind: frame.kind,
                is_corrupted: has_issue,
                is_propagated: frame.is_error_propagated,
            });
        let badge = if has_issue {
            StatusBadge::new(frame_tok.badge).danger()
        } else if frame.is_error_propagated {
            StatusBadge::new(frame_tok.badge).warn()
        } else if frame.kind == FrameKind::Config {
            StatusBadge::new(frame_tok.badge).config()
        } else {
            StatusBadge::custom(frame_tok.badge, frame_tok.accent, colors::text_primary())
        }
        .fixed_w(px(40.));

        let row_bg = if is_selected {
            colors::accent_blue_dim()
        } else {
            frame_tok.surface
        };

        let frame_idx = frame.index;
        let codec_name = frame.codec.short_name().to_owned();
        let dts_ms = frame.dts_ms;
        let pts_ms = frame.pts_ms;
        let byte_len = tab.session.frame_byte_len(frame.id);
        let mono_font = cx.theme().mono_font_family.clone();

        let svc_sel = self.services.clone();
        let svc_exp = self.services.clone();
        let svc_in = self.services.clone();
        let svc_out = self.services.clone();
        let svc_export = self.services.clone();
        let svc_clr = self.services.clone();

        let left =
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap_2()
                .child(div().w(px(34.)).flex_none().flex().items_center().when(
                    total_drill > 0,
                    |el| {
                        el.child(
                            div()
                                .id(("expand-su", row_idx))
                                .w_full()
                                .px_1()
                                .rounded_sm()
                                .bg(colors::bg_elevated())
                                .font_family(mono_font.clone())
                                .text_center()
                                .text_color(colors::text_secondary())
                                .cursor_pointer()
                                .on_click(move |_ev, window, cx| {
                                    cx.stop_propagation();
                                    svc_exp.dispatch(
                                        AppCommand::ToggleExpandedFrame(frame_id),
                                        Some(window),
                                        cx,
                                    );
                                })
                                .child(if is_expanded {
                                    format!("▼{total_drill}")
                                } else {
                                    format!("▶{total_drill}")
                                }),
                        )
                    },
                ))
                .child(
                    div()
                        .w(px(38.))
                        .flex_none()
                        .font_family(mono_font.clone())
                        .text_color(colors::text_muted())
                        .child(format!("#{frame_idx:03}")),
                )
                .child(div().flex_none().child(badge))
                .child(
                    div()
                        .w(px(48.))
                        .flex_none()
                        .font_family(mono_font.clone())
                        .text_color(colors::text_primary())
                        .child(codec_name),
                );

        let right = div()
            .flex_none()
            .flex()
            .items_center()
            .gap_2()
            .font_family(mono_font)
            .text_color(colors::text_secondary())
            .child(div().w(px(56.)).text_right().child(format!("D:{dts_ms}")))
            .child(div().w(px(70.)).text_right().child(format!("P:{pts_ms}ms")))
            .child(div().w(px(54.)).text_right().child(format!("{byte_len}B")));

        let row = RowSlot::new(("frame-row", row_idx), left, right)
            .bg(row_bg)
            .border_color(if is_selected {
                colors::accent_blue()
            } else {
                colors::border()
            })
            .opacity(if matched { 1.0 } else { 0.32 })
            .on_click(move |_ev, window, cx| {
                svc_sel.dispatch(
                    AppCommand::SelectAnchor(EntityAnchor::Frame(frame_id)),
                    Some(window),
                    cx,
                );
            });

        div()
            .id(("frame-row-ctx", row_idx))
            .w_full()
            .child(row)
            .context_menu(move |mut menu, _w, _cx| {
                let s_in = svc_in.clone();
                let s_out = svc_out.clone();
                menu = menu
                    .item(PopupMenuItem::new("Set Export Range Start (In)").on_click(
                        move |_, w, cx| {
                            s_in.dispatch(AppCommand::SetMarkIn(frame_idx), Some(w), cx);
                        },
                    ))
                    .item(PopupMenuItem::new("Set Export Range End (Out)").on_click(
                        move |_, w, cx| {
                            s_out.dispatch(AppCommand::SetMarkOut(frame_idx), Some(w), cx);
                        },
                    ));
                if has_marks {
                    let s_exp = svc_export.clone();
                    let s_clr = svc_clr.clone();
                    menu = menu
                        .separator()
                        .item(PopupMenuItem::new("Export Marked Slice…").on_click(
                            move |_, w, cx| {
                                s_exp.dispatch(AppCommand::RequestExportSlice, Some(w), cx);
                            },
                        ))
                        .item(PopupMenuItem::new("Clear Export Range").on_click(
                            move |_, w, cx| {
                                s_clr.dispatch(AppCommand::ClearMarks, Some(w), cx);
                            },
                        ));
                }
                menu
            })
            .into_any_element()
    }

    #[allow(clippy::too_many_arguments)]
    fn render_sub_unit_child_row(
        &self,
        row_idx: usize,
        sub_unit_id: SubUnitId,
        label: &str,
        byte_len: usize,
        accent: gpui::Hsla,
        is_last: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let active = self
            .services
            .engine
            .read(cx)
            .active_tab()
            .selection
            .selected_sub_unit
            == Some(sub_unit_id);
        let mono_font = cx.theme().mono_font_family.clone();
        let branch = if is_last { "└─" } else { "├─" };
        let svc = self.services.clone();

        let left = div()
            .pl(px(38.))
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .gap_1()
            .child(
                div()
                    .h(px(18.))
                    .pl(px(6.))
                    .border_l_2()
                    .border_color(if active {
                        colors::accent_blue()
                    } else {
                        colors::border_bright()
                    })
                    .flex()
                    .items_center()
                    .font_family(mono_font.clone())
                    .text_color(colors::text_muted())
                    .child(branch),
            )
            .child(StatusBadge::custom("UNIT", colors::bg_elevated(), accent).fixed_w(px(42.)))
            .child(
                div()
                    .text_color(if active {
                        colors::text_primary()
                    } else {
                        accent
                    })
                    .truncate()
                    .child(label.to_owned()),
            );
        let right = div()
            .w(px(58.))
            .flex_none()
            .font_family(mono_font)
            .text_right()
            .text_color(colors::text_muted())
            .child(format!("{byte_len}B"));

        RowSlot::new(("su-child-row", row_idx), left, right)
            .bg(if active {
                colors::accent_blue_dim()
            } else {
                colors::bg_canvas()
            })
            .border_color(if active {
                colors::accent_blue()
            } else {
                colors::border()
            })
            .on_click(move |_ev, window, cx| {
                svc.dispatch(
                    AppCommand::SelectAnchor(EntityAnchor::SubUnit(sub_unit_id)),
                    Some(window),
                    cx,
                );
            })
            .into_any_element()
    }

    fn render_packet_child_row(
        &self,
        row_idx: usize,
        packet_id: PacketId,
        label: &str,
        byte_len: usize,
        is_last: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let active = self
            .services
            .engine
            .read(cx)
            .active_tab()
            .selection
            .selected_packet
            == Some(packet_id);
        let mono_font = cx.theme().mono_font_family.clone();
        let branch = if is_last { "└─" } else { "├─" };
        let svc = self.services.clone();

        let left = div()
            .pl(px(38.))
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .gap_1()
            .child(
                div()
                    .h(px(18.))
                    .pl(px(6.))
                    .border_l_2()
                    .border_color(if active {
                        colors::accent_blue()
                    } else {
                        colors::border_bright()
                    })
                    .flex()
                    .items_center()
                    .font_family(mono_font.clone())
                    .text_color(colors::text_muted())
                    .child(branch),
            )
            .child(StatusBadge::new("PKT").config().fixed_w(px(42.)))
            .child(
                div()
                    .text_color(if active {
                        colors::text_primary()
                    } else {
                        colors::config_cyan()
                    })
                    .truncate()
                    .child(label.to_owned()),
            );
        let right = div()
            .w(px(58.))
            .flex_none()
            .font_family(mono_font)
            .text_right()
            .text_color(colors::text_muted())
            .child(format!("{byte_len}B"));

        RowSlot::new(("pkt-child-row", row_idx), left, right)
            .bg(if active {
                colors::accent_blue_dim()
            } else {
                colors::bg_canvas()
            })
            .border_color(if active {
                colors::accent_blue()
            } else {
                colors::border()
            })
            .on_click(move |_ev, window, cx| {
                svc.dispatch(
                    AppCommand::SelectAnchor(EntityAnchor::Packet(packet_id)),
                    Some(window),
                    cx,
                );
            })
            .into_any_element()
    }

    fn render_frame_child_row(
        &self,
        row_idx: usize,
        frame_id: FrameId,
        label: &str,
        byte_len: usize,
        is_last: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let active = self
            .services
            .engine
            .read(cx)
            .active_tab()
            .selection
            .selected_frame
            == Some(frame_id)
            && self.services.engine.read(cx).active_tab().selection.anchor
                == EntityAnchor::Frame(frame_id);
        let mono_font = cx.theme().mono_font_family.clone();
        let branch = if is_last { "└─" } else { "├─" };
        let svc = self.services.clone();

        let left = div()
            .pl(px(38.))
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .gap_1()
            .child(
                div()
                    .h(px(18.))
                    .pl(px(6.))
                    .border_l_2()
                    .border_color(if active {
                        colors::accent_blue()
                    } else {
                        colors::border_bright()
                    })
                    .flex()
                    .items_center()
                    .font_family(mono_font.clone())
                    .text_color(colors::text_muted())
                    .child(branch),
            )
            .child(StatusBadge::new("FRM").accent().fixed_w(px(42.)))
            .child(
                div()
                    .text_color(if active {
                        colors::text_primary()
                    } else {
                        colors::accent_blue()
                    })
                    .truncate()
                    .child(label.to_owned()),
            );
        let right = div()
            .w(px(58.))
            .flex_none()
            .font_family(mono_font)
            .text_right()
            .text_color(colors::text_muted())
            .child(format!("{byte_len}B"));

        RowSlot::new(("frm-child-row", row_idx), left, right)
            .bg(if active {
                colors::accent_blue_dim()
            } else {
                colors::bg_canvas()
            })
            .border_color(if active {
                colors::accent_blue()
            } else {
                colors::border()
            })
            .on_click(move |_ev, window, cx| {
                svc.dispatch(
                    AppCommand::SelectAnchor(EntityAnchor::Frame(frame_id)),
                    Some(window),
                    cx,
                );
            })
            .into_any_element()
    }

    fn render_detail_child_row(
        &self,
        row_idx: usize,
        label: &str,
        value: &str,
        is_last: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let mono_font = cx.theme().mono_font_family.clone();
        let branch = if is_last { "└─" } else { "├─" };
        let left = div()
            .pl(px(38.))
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .gap_1()
            .child(
                div()
                    .h(px(18.))
                    .pl(px(6.))
                    .border_l_2()
                    .border_color(colors::border_bright())
                    .flex()
                    .items_center()
                    .font_family(mono_font.clone())
                    .text_color(colors::text_muted())
                    .child(branch),
            )
            .child(StatusBadge::new(label.to_owned()).muted().fixed_w(px(42.)))
            .child(
                div()
                    .font_family(mono_font)
                    .text_color(colors::text_secondary())
                    .truncate()
                    .child(value.to_owned()),
            );
        let right = div();

        RowSlot::new(("detail-child-row", row_idx), left, right)
            .bg(colors::bg_canvas())
            .border_color(colors::border())
            .into_any_element()
    }

    fn render_packet_row(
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
        let is_selected = tab.selection.selected_packet == Some(pkt_id)
            || (tab.selection.selected_packet.is_none()
                && tab.selection.anchor != EntityAnchor::ContainerHeader
                && pkt
                    .all_frame_ids()
                    .any(|fid| Some(fid) == tab.selection.selected_frame));
        let is_expanded = tab.expanded_packet == Some(pkt_id);
        let child_cnt: usize = pkt
            .all_frame_ids()
            .map(|fid| 1 + tab.session.sub_units_of(fid).len())
            .sum();
        let pkt_index = pkt.index;
        let proto = pkt.protocol.clone();
        let pkt_summary = pkt.summary.clone();
        let pkt_len = pkt.byte_range.len();
        let mono_font = cx.theme().mono_font_family.clone();
        let svc_pkt = self.services.clone();
        let svc_exp = self.services.clone();

        let left =
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap_2()
                .child(div().w(px(34.)).flex_none().flex().items_center().when(
                    child_cnt > 0,
                    |el| {
                        el.child(
                            div()
                                .id(("expand-pkt", row_idx))
                                .w_full()
                                .px_1()
                                .rounded_sm()
                                .bg(colors::bg_elevated())
                                .font_family(mono_font.clone())
                                .text_center()
                                .text_color(colors::text_secondary())
                                .cursor_pointer()
                                .on_click(move |_ev, window, cx| {
                                    cx.stop_propagation();
                                    svc_exp.dispatch(
                                        AppCommand::ToggleExpandedPacket(pkt_id),
                                        Some(window),
                                        cx,
                                    );
                                })
                                .child(if is_expanded {
                                    format!("▼{child_cnt}")
                                } else {
                                    format!("▶{child_cnt}")
                                }),
                        )
                    },
                ))
                .child(
                    div()
                        .w(px(38.))
                        .flex_none()
                        .font_family(mono_font.clone())
                        .text_color(colors::text_muted())
                        .child(format!("#{pkt_index:03}")),
                )
                .child(
                    div()
                        .flex_none()
                        .child(StatusBadge::new(proto).config().fixed_w(px(78.))),
                )
                .child(
                    div()
                        .text_color(colors::text_primary())
                        .truncate()
                        .child(pkt_summary),
                );
        let right = div()
            .w(px(58.))
            .flex_none()
            .font_family(mono_font)
            .text_right()
            .text_color(colors::text_secondary())
            .child(format!("{pkt_len} B"));

        RowSlot::new(("pkt-row", row_idx), left, right)
            .bg(if is_selected {
                colors::accent_blue_dim()
            } else {
                colors::bg_surface()
            })
            .border_color(if is_selected {
                colors::accent_blue()
            } else {
                colors::border()
            })
            .on_click(move |_ev, window, cx| {
                svc_pkt.dispatch(
                    AppCommand::SelectAnchor(EntityAnchor::Packet(pkt_id)),
                    Some(window),
                    cx,
                );
            })
            .into_any_element()
    }

    fn render_signaling_row(
        &self,
        row_idx: usize,
        sig_id: SignalingId,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let store = self.services.engine.read(cx);
        let tab = store.active_tab();
        let Some(sig) = tab.session.signaling_event(sig_id) else {
            return div().into_any_element();
        };
        let is_selected = tab.selection.selected_signaling == Some(sig_id);
        let is_expanded = tab.expanded_signaling == Some(sig_id);
        let raw_line_cnt = sig
            .raw_text
            .as_ref()
            .map(|t| t.lines().filter(|l| !l.trim().is_empty()).take(4).count())
            .unwrap_or(1);
        let child_cnt = raw_line_cnt + usize::from(sig.frame_id.is_some());
        let protocol = sig.protocol.clone();
        let direction = sig.direction.clone();
        let summary = sig.summary.clone();
        let ts_ms = sig.timestamp_us / 1000;
        let mono_font = cx.theme().mono_font_family.clone();
        let svc_sig = self.services.clone();
        let svc_exp = self.services.clone();

        let left =
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .items_center()
                .gap_2()
                .child(div().w(px(34.)).flex_none().flex().items_center().when(
                    child_cnt > 0,
                    |el| {
                        el.child(
                            div()
                                .id(("expand-sig", row_idx))
                                .w_full()
                                .px_1()
                                .rounded_sm()
                                .bg(colors::bg_elevated())
                                .font_family(mono_font.clone())
                                .text_center()
                                .text_color(colors::text_secondary())
                                .cursor_pointer()
                                .on_click(move |_ev, window, cx| {
                                    cx.stop_propagation();
                                    svc_exp.dispatch(
                                        AppCommand::ToggleExpandedSignaling(sig_id),
                                        Some(window),
                                        cx,
                                    );
                                })
                                .child(if is_expanded {
                                    format!("▼{child_cnt}")
                                } else {
                                    format!("▶{child_cnt}")
                                }),
                        )
                    },
                ))
                .child(
                    div()
                        .flex_none()
                        .child(StatusBadge::new(direction).muted().fixed_w(px(64.))),
                )
                .child(
                    div()
                        .w(px(58.))
                        .flex_none()
                        .font_family(mono_font.clone())
                        .text_color(colors::config_cyan())
                        .truncate()
                        .child(protocol),
                )
                .child(
                    div()
                        .text_color(colors::text_primary())
                        .truncate()
                        .child(summary),
                );
        let right = div()
            .w(px(62.))
            .flex_none()
            .font_family(mono_font)
            .text_right()
            .text_color(colors::text_muted())
            .child(format!("{ts_ms} ms"));

        RowSlot::new(("sig-row", row_idx), left, right)
            .bg(if is_selected {
                colors::accent_blue_dim()
            } else {
                colors::bg_surface()
            })
            .border_color(if is_selected {
                colors::accent_blue()
            } else {
                colors::border()
            })
            .on_click(move |_ev, window, cx| {
                svc_sig.dispatch(
                    AppCommand::SelectAnchor(EntityAnchor::Signaling(sig_id)),
                    Some(window),
                    cx,
                );
            })
            .into_any_element()
    }
}

impl Render for ListPanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let display_rows = {
            let store = self.services.engine.read(cx);
            let style = &cx.global::<PresenterRegistry>().style;
            ListRows::cached(&mut self.rows, store.active_tab(), style)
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
        let frames_cnt = tab.filter.visible_frame_ids.len();
        let packets_cnt =
            tab.session.packets.len() + usize::from(tab.session.container_header_range.is_some());
        let signaling_cnt = tab.session.signaling.len();
        let visible_len = display_rows.rows.len();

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
                            range
                                .filter_map(|row_idx| {
                                    display_rows.rows.get(row_idx).map(|item| {
                                        this.render_display_row(row_idx, item, cx)
                                            .into_any_element()
                                    })
                                })
                                .collect()
                        }),
                    )
                    .track_scroll(&self.scroll_handle)
                    .h_full(),
                ),
            )
    }
}
