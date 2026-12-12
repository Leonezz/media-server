use analyzer_app::{
    AppCommand, ListViewTab, ScrollTarget, SessionState, TransportView, WorkspaceMode,
};
use analyzer_core::{
    AnalysisSession, DiagnosticSeverity, EntityAnchor, FrameId, InputFormat, MediaFrame, PacketId,
    SessionOrigin, SignalingId, SubUnit, SubUnitId, SubUnitKind, TransportId,
};
use gpui::{
    App, Context, EventEmitter, FocusHandle, Focusable, InteractiveElement, IntoElement,
    ParentElement, Render, ScrollStrategy, StatefulInteractiveElement as _, Styled, Subscription,
    UniformListScrollHandle, Window, div, prelude::FluentBuilder, px, uniform_list,
};
use gpui_kit::component::{
    ElementExt as _, Sizable as _,
    dock::{BasePanel, Panel as DockPanel, PanelEvent},
    menu::{ContextMenuExt as _, PopupMenuItem},
    tab::{Tab, TabBar},
    theme::ActiveTheme as _,
    tooltip::Tooltip,
};
use std::{cell::Cell, rc::Rc};

use crate::{
    components::{PanelHeader, StatusBadge},
    presenters::{PresenterRegistry, StyleTarget},
    slots::RowSlot,
    stores::{AppServices, PanelCache, ViewRevision},
    theme::colors,
};

pub struct ListPanel {
    services: AppServices,
    scroll_handles: PanelCache<[UniformListScrollHandle; 4]>,
    columns: Rc<Cell<ListColumns>>,
    rows: PanelCache<Option<Rc<ListRows>>>,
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
    Transport {
        transport_id: TransportId,
    },
    Signaling {
        signaling_id: SignalingId,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct RowsKey {
    revision: ViewRevision,
    list: ListViewTab,
    expanded: Option<EntityAnchor>,
}

impl RowsKey {
    fn new(tab: &SessionState) -> Self {
        Self {
            revision: ViewRevision::new(tab),
            list: tab.list_tab,
            expanded: match tab.list_tab {
                ListViewTab::MediaFrames => tab.expanded_frame.map(EntityAnchor::Frame),
                ListViewTab::Packets => tab.expanded_packet.map(EntityAnchor::Packet),
                ListViewTab::Transport => tab.expanded_transport.map(EntityAnchor::Transport),
                ListViewTab::Signaling => tab.expanded_signaling.map(EntityAnchor::Signaling),
            },
        }
    }
}

/// Packets have dense, ordered IDs. Only store explicit IDs after the first
/// hidden packet. An unfiltered capture needs no per-packet allocation.
#[derive(Clone, Default)]
struct PacketRows {
    revision: Option<ViewRevision>,
    scanned: usize,
    prefix: usize,
    ids: Vec<PacketId>,
}

impl PacketRows {
    fn update(&mut self, tab: &SessionState) {
        let current = ViewRevision::new(tab);
        if self.revision == Some(current) {
            return;
        }
        let count = tab.session.packets.len();
        if tab.filter.visible_frame_ids.len() == tab.session.frames.len() {
            self.prefix = count;
            self.ids.clear();
        } else {
            if !self.revision.is_some_and(|rev| rev.can_append_to(tab)) || self.scanned > count {
                self.prefix = 0;
                self.scanned = 0;
                self.ids.clear();
            }
            for packet in tab.session.packets.range(self.scanned..) {
                let index = packet.id.0 as usize;
                if packet.frame_id.is_some()
                    && !packet.all_frame_ids().any(|id| tab.frame_visible(id))
                {
                    continue;
                }
                if self.prefix == index {
                    self.prefix += 1;
                } else {
                    self.ids.push(packet.id);
                }
            }
        }
        self.revision = Some(current);
        self.scanned = count;
    }

    fn len(&self) -> usize {
        self.prefix + self.ids.len()
    }

    fn get(&self, row: usize) -> Option<PacketId> {
        if row < self.prefix {
            Some(PacketId(row as u32))
        } else {
            self.ids.get(row - self.prefix).copied()
        }
    }

    fn position(&self, id: PacketId) -> Option<usize> {
        let index = id.0 as usize;
        if index < self.prefix {
            Some(index)
        } else {
            self.ids.binary_search(&id).ok().map(|i| self.prefix + i)
        }
    }
}

/// Packet links in a transport record can span a whole capture. Resolve the
/// visible subset from the dense packet range, like the primary list rows.
#[derive(Clone)]
struct ListRows {
    key: RowsKey,
    packets: PacketRows,
    primary_count: usize,
    children_at: usize,
    children: Vec<ListDisplayRow>,
    transport_packets: std::ops::Range<usize>,
}

impl ListRows {
    fn cached(
        cache: &mut Option<Rc<Self>>,
        tab: &SessionState,
        style: &crate::presenters::style::VisualStyleResolver,
    ) -> Rc<Self> {
        let key = RowsKey::new(tab);
        if let Some(existing) = cache
            && existing.key == key
        {
            return existing.clone();
        }
        let entry = cache.get_or_insert_with(|| {
            Rc::new(Self {
                key,
                packets: PacketRows::default(),
                primary_count: 0,
                children_at: 0,
                children: Vec::new(),
                transport_packets: 0..0,
            })
        });
        let rows = Rc::make_mut(entry);
        let reuse_children = rows.key.revision.can_append_to(tab)
            && rows.key.expanded == key.expanded
            && rows.key.list == key.list;
        rows.key = key;
        // The packet tab counts visible packets, excluding its synthetic header row.
        rows.packets.update(tab);
        rows.primary_count = match tab.list_tab {
            ListViewTab::MediaFrames => tab.filter.visible_frame_ids.len(),
            ListViewTab::Packets => {
                rows.packets.len() + usize::from(tab.session.container_header_range.is_some())
            }
            ListViewTab::Transport => tab.session.transport.len(),
            ListViewTab::Signaling => tab.session.signaling.len(),
        };
        // A packet ending in a later chunk can complete after this row was expanded.
        rows.transport_packets = match key.expanded {
            Some(EntityAnchor::Transport(id)) => tab.session.transport_packet_range(id),
            _ => 0..0,
        };
        let after_parent = key
            .expanded
            .and_then(|anchor| rows.position(tab, anchor))
            .map(|i| i + 1);
        if !reuse_children || after_parent != Some(rows.children_at) {
            rows.children_at = after_parent.unwrap_or(rows.primary_count);
            rows.children = match (key.expanded, after_parent) {
                (Some(anchor), Some(_)) => build_children(tab, anchor, style),
                _ => Vec::new(),
            };
        }
        entry.clone()
    }

    fn len(&self) -> usize {
        self.primary_count + self.child_count()
    }

    fn child_count(&self) -> usize {
        self.children.len() + self.transport_packets.len()
    }

    fn item(&self, tab: &SessionState, row: usize) -> Option<ListDisplayRow> {
        let row = if row < self.children_at {
            row
        } else if let Some(child) = self.children.get(row - self.children_at) {
            return Some(child.clone());
        } else if row - self.children_at < self.transport_packets.len() {
            let EntityAnchor::Transport(id) = self.key.expanded? else {
                return None;
            };
            let record = tab.session.transport_event(id)?.http.as_ref()?;
            let i = self.transport_packets.start + (row - self.children_at);
            let packet = tab.session.packets.get(i)?;
            let overlap = record.packet_overlap(packet)?;
            let partial = if overlap.len() < packet.byte_range.len() {
                " · partial"
            } else {
                ""
            };
            return Some(ListDisplayRow::PacketChild {
                packet_id: packet.id,
                label: format!(
                    "#{} · {}{partial} · @{}",
                    packet.index, packet.protocol, overlap.start
                ),
                byte_len: overlap.len(),
                is_last: i + 1 == self.transport_packets.end,
            });
        } else {
            row - self.child_count()
        };
        match tab.list_tab {
            ListViewTab::MediaFrames => {
                let &(frame_id, matched) = tab.filter.visible_frame_ids.get(row)?;
                Some(ListDisplayRow::Frame { frame_id, matched })
            }
            ListViewTab::Packets => {
                let header = usize::from(tab.session.container_header_range.is_some());
                if row < header {
                    Some(ListDisplayRow::ContainerHeader)
                } else {
                    Some(ListDisplayRow::Packet {
                        packet_id: self.packets.get(row - header)?,
                    })
                }
            }
            ListViewTab::Transport => Some(ListDisplayRow::Transport {
                transport_id: tab.session.transport.get(row)?.id,
            }),
            ListViewTab::Signaling => Some(ListDisplayRow::Signaling {
                signaling_id: tab.session.signaling.get(row)?.id,
            }),
        }
    }

    fn position(&self, tab: &SessionState, anchor: EntityAnchor) -> Option<usize> {
        match anchor {
            EntityAnchor::Frame(id) => tab
                .filter
                .visible_frame_ids
                .binary_search_by_key(&id, |&(fid, _)| fid)
                .ok(),
            EntityAnchor::Packet(id) => Some(
                self.packets.position(id)?
                    + usize::from(tab.session.container_header_range.is_some()),
            ),
            EntityAnchor::Transport(id) => tab.session.transport_event(id).map(|_| id.0 as usize),
            EntityAnchor::Signaling(id) => tab.session.signaling_event(id).map(|_| id.0 as usize),
            _ => None,
        }
    }

    fn reveal(&self, tab: &SessionState, target: ScrollTarget) -> Option<usize> {
        let anchor = match (tab.list_tab, target) {
            (_, ScrollTarget::ListRow(row)) => return (row < self.len()).then_some(row),
            (ListViewTab::MediaFrames, ScrollTarget::TimelineFrame(fid)) => {
                EntityAnchor::Frame(fid)
            }
            (ListViewTab::Packets, ScrollTarget::TimelinePacket(pid)) => EntityAnchor::Packet(pid),
            (ListViewTab::Packets, ScrollTarget::TimelineFrame(fid)) => EntityAnchor::Packet(
                tab.selection
                    .selected_packet
                    .or_else(|| tab.session.frame(fid)?.packet_ids.first().copied())?,
            ),
            (ListViewTab::Signaling, ScrollTarget::TimelineFrame(_)) => {
                EntityAnchor::Signaling(tab.selection.selected_signaling?)
            }
            _ => return None,
        };
        let row = self.position(tab, anchor)?;
        Some(if row >= self.children_at {
            row + self.child_count()
        } else {
            row
        })
    }
}

/// A packet represented as its own row must not also appear as an RTP sub-unit.
/// Inspect only this frame's links, never the session's full packet/sub-unit tables.
struct FrameChildren<'a> {
    session: &'a AnalysisSession,
    frame: &'a MediaFrame,
    packets: &'a [PacketId],
}

impl<'a> FrameChildren<'a> {
    fn new(session: &'a AnalysisSession, frame: &'a MediaFrame) -> Self {
        let packets =
            if frame.packet_ids.len() > 1 || session.origin == SessionOrigin::LiveTransport {
                &frame.packet_ids[..]
            } else {
                &[]
            };
        Self {
            session,
            frame,
            packets,
        }
    }

    fn units(&self) -> impl Iterator<Item = &SubUnit> {
        self.frame
            .sub_units
            .iter()
            .filter_map(|&id| self.session.sub_unit(id))
            .filter(|su| {
                self.packets.is_empty() || !matches!(su.kind, SubUnitKind::RtpPacket { .. })
            })
    }

    fn len(&self) -> usize {
        if self.packets.is_empty() {
            self.frame.sub_units.len()
        } else {
            self.units().count() + self.packets.len()
        }
    }
}

fn packet_unit_ids(format: InputFormat, frame: &MediaFrame, packet: PacketId) -> &[SubUnitId] {
    if !format.is_annex_b() || frame.packet_ids.len() <= 1 {
        return &frame.sub_units;
    }
    // Annex B appends one packet and one NAL in lockstep within an AU.
    // A bare start code can make the global packet and NAL IDs differ.
    frame
        .packet_ids
        .binary_search(&packet)
        .ok()
        .and_then(|index| frame.sub_units.get(index))
        .map(std::slice::from_ref)
        .unwrap_or_default()
}

fn signaling_lines(raw: Option<&str>) -> impl Iterator<Item = &str> {
    raw.unwrap_or_default()
        .lines()
        .take(4)
        .map(str::trim)
        .filter(|line| !line.is_empty())
}

fn build_children(
    tab: &SessionState,
    anchor: EntityAnchor,
    style: &crate::presenters::style::VisualStyleResolver,
) -> Vec<ListDisplayRow> {
    let mut rows = Vec::new();
    match anchor {
        EntityAnchor::Frame(frame_id) => {
            let Some(frame) = tab.session.frame(frame_id) else {
                return rows;
            };
            let children = FrameChildren::new(&tab.session, frame);
            let mut units = children.units().peekable();
            while let Some(su) = units.next() {
                let tok = style.resolve(&StyleTarget::SubUnit(&su.kind));
                rows.push(ListDisplayRow::SubUnitChild {
                    sub_unit_id: su.id,
                    label: su.label.clone(),
                    byte_len: su.byte_range.len(),
                    accent: tok.accent,
                    is_last: children.packets.is_empty() && units.peek().is_none(),
                });
            }
            for (idx, &id) in children.packets.iter().enumerate() {
                if let Some(pkt) = tab.session.packet(id) {
                    rows.push(ListDisplayRow::PacketChild {
                        packet_id: pkt.id,
                        label: format!("{} #{}", pkt.protocol, pkt.index),
                        byte_len: pkt.byte_range.len(),
                        is_last: idx + 1 == children.packets.len(),
                    });
                }
            }
        }
        EntityAnchor::Packet(id) => {
            let Some(pkt) = tab.session.packet(id) else {
                return rows;
            };
            let frames: Vec<_> = pkt
                .all_frame_ids()
                .filter_map(|fid| tab.session.frame(fid))
                .collect();
            let sub_units: Vec<_> = frames
                .iter()
                .flat_map(|frame| packet_unit_ids(tab.session.format, frame, id))
                .filter_map(|&unit| tab.session.sub_unit(unit))
                .collect();
            let total_children = frames.len() + sub_units.len();
            let mut emitted = 0usize;
            for frame in frames {
                emitted += 1;
                rows.push(ListDisplayRow::FrameChild {
                    frame_id: frame.id,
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
        EntityAnchor::Signaling(id) => {
            let Some(sig) = tab.session.signaling_event(id) else {
                return rows;
            };
            let mut details: Vec<(String, String)> = Vec::new();
            for line in signaling_lines(sig.raw_text.as_deref()) {
                details.push(("TEXT".to_owned(), line.to_owned()));
            }
            if let Some(reason) = sig.no_bytes_reason()
                && details.is_empty()
            {
                details.push(("INFO".to_owned(), reason.to_owned()));
            } else if details.is_empty() {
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
        _ => {}
    }
    rows
}

/// The leftmost disclosure, frame number, type and PTS fit even in a 220 px dock.
/// Additional columns depend on the dock itself, not the entire window.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ListColumns {
    Narrow,
    Codec,
    Size,
    Full,
}

impl ListColumns {
    fn for_width(width: f32) -> Self {
        match width {
            w if w >= 464. => Self::Full,
            w if w >= 368. => Self::Size,
            w if w >= 292. => Self::Codec,
            _ => Self::Narrow,
        }
    }

    fn tab(self, title: &'static str, count: usize) -> Tab {
        Tab::new()
            .label(title)
            .aria_label(format!("{title} ({count})"))
            .when(self == Self::Full, |t| {
                t.suffix(
                    div()
                        .text_size(px(11.))
                        .text_color(colors::text_secondary())
                        .child(count.to_string()),
                )
            })
            .tooltip(move |window, cx| Tooltip::new(format!("{count} {title}")).build(window, cx))
    }

    fn identity(
        self,
        disclosure: impl IntoElement,
        index: impl IntoElement,
        kind: impl IntoElement,
        codec: impl IntoElement,
    ) -> gpui::Div {
        div()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .flex()
            .items_center()
            .gap(px(4.))
            .child(disclosure)
            .child(div().w(px(54.)).flex_none().truncate().child(index))
            .child(div().w(px(40.)).flex_none().text_center().child(kind))
            .when(self != Self::Narrow, |el| {
                el.child(div().min_w_0().truncate().child(codec))
            })
    }

    fn metrics(
        self,
        dts: impl IntoElement,
        pts: impl IntoElement,
        bytes: impl IntoElement,
    ) -> gpui::Div {
        let cell = |width| div().w(px(width)).flex_none().text_right().truncate();
        div()
            .flex_none()
            .flex()
            .items_center()
            .gap(px(4.))
            .when(self == Self::Full, |el| el.child(cell(80.).child(dts)))
            .child(cell(76.).child(pts))
            .when(matches!(self, Self::Size | Self::Full), |el| {
                el.child(cell(72.).child(bytes))
            })
    }

    fn frame_header(self) -> impl IntoElement {
        div()
            .flex_none()
            .w_full()
            .h(px(23.))
            .pl(px(6.))
            .pr(px(4.))
            .border_b_1()
            .border_color(colors::border())
            .flex()
            .items_center()
            .gap(px(4.))
            .text_size(px(11.))
            .text_color(colors::text_secondary())
            .whitespace_nowrap()
            .child(self.identity(div().w(px(28.)).flex_none(), "Frame", "Type", "Codec"))
            .child(self.metrics("DTS (ms)", "PTS (ms)", "Bytes"))
    }
}

/// Markers follow original frame IDs, not the filtered row number or the
/// extra keyframe included by the exporter.
fn frame_marker(tab: &SessionState, index: usize) -> Option<&'static str> {
    match (
        tab.navigation.mark_in == Some(index),
        tab.navigation.mark_out == Some(index),
    ) {
        (true, true) => Some("Start + end"),
        (true, false) => Some("Start"),
        (false, true) => Some("End"),
        (false, false) => None,
    }
}

fn disclosure(
    row: usize,
    count: usize,
    expanded: bool,
    services: AppServices,
    command: AppCommand,
) -> impl IntoElement {
    div().w(px(28.)).flex_none().when(count > 0, |el| {
        el.child(
            div()
                .id(("expand", row))
                .w_full()
                .truncate()
                .text_size(px(11.))
                .text_center()
                .text_color(if expanded {
                    colors::text_primary()
                } else {
                    colors::text_secondary()
                })
                .rounded_sm()
                .hover(|s| {
                    s.bg(colors::border_bright())
                        .text_color(colors::text_primary())
                })
                .cursor_pointer()
                .tooltip(move |window, cx| {
                    let action = if expanded { "Collapse" } else { "Expand" };
                    Tooltip::new(format!("{action} {count} items")).build(window, cx)
                })
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    services.dispatch(command.clone(), Some(window), cx);
                })
                .child(format!("{}{count}", if expanded { "▾" } else { "▸" })),
        )
    })
}

impl ListPanel {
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
            .gap(px(4.))
            .child(div().w(px(28.)).flex_none())
            .child(
                div()
                    .w(px(54.))
                    .flex_none()
                    .font_family(mono_font.clone())
                    .text_color(colors::text_muted())
                    .child("#HDR"),
            )
            .child(
                div()
                    .text_color(colors::text_primary())
                    .truncate()
                    .child(format!("{fmt_label} header")),
            );
        let right = div()
            .min_w(px(68.))
            .flex_none()
            .font_family(mono_font)
            .text_right()
            .text_color(colors::text_secondary())
            .child(format!("{} B", range.len()));

        RowSlot::new(("hdr-row", row_idx), left, right)
            .selected(is_selected)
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
        let frame_idx = frame_id.0 as usize;
        let marker = frame_marker(tab, frame_idx);

        let severity = if frame.is_corrupted {
            Some(DiagnosticSeverity::Error)
        } else {
            tab.session.frame_severity(frame_id)
        };
        let total_drill = FrameChildren::new(&tab.session, frame).len();

        let frame_tok = cx
            .global::<PresenterRegistry>()
            .style
            .resolve(&StyleTarget::Frame {
                kind: frame.kind,
                severity,
                is_propagated: frame.is_error_propagated,
            });
        let badge = if severity == Some(DiagnosticSeverity::Error) {
            StatusBadge::new(frame_tok.badge).danger()
        } else if frame.is_error_propagated || severity == Some(DiagnosticSeverity::Warning) {
            StatusBadge::new(frame_tok.badge).warn()
        } else {
            StatusBadge::custom(
                frame_tok.badge,
                frame_tok.accent.opacity(0.24),
                colors::text_primary(),
            )
        }
        .fixed_w(px(40.));

        let columns = self.columns.get();
        let codec_name = frame.codec.short_name().to_owned();
        let dts_ms = frame.dts_ms;
        let pts_ms = frame.pts_ms;
        let byte_len = tab.session.frame_byte_len(frame.id);
        let mono_font = cx.theme().mono_font_family.clone();

        let svc_sel = self.services.clone();
        let svc_exp = self.services.clone();
        let svc_menu = self.services.clone();

        let left = columns.identity(
            disclosure(
                row_idx,
                total_drill,
                is_expanded,
                svc_exp,
                AppCommand::ToggleExpandedFrame(frame_id),
            ),
            div()
                .font_family(mono_font.clone())
                .text_color(if marker.is_some() {
                    colors::config_cyan()
                } else if is_selected {
                    colors::text_primary()
                } else {
                    colors::text_secondary()
                })
                .when(marker.is_some(), |el| {
                    el.flex().flex_col().text_size(px(11.)).line_height(px(12.))
                })
                .child(format!("#{frame_idx:03}"))
                .when_some(marker, |el, tag| {
                    el.child(div().text_size(px(9.)).line_height(px(11.)).child(tag))
                }),
            badge,
            codec_name.clone(),
        );

        let right = columns
            .metrics(dts_ms.to_string(), pts_ms.to_string(), byte_len.to_string())
            .font_family(mono_font)
            .text_color(colors::text_secondary());

        let row = RowSlot::new(("frame-row", row_idx), left, right)
            .bg(frame_tok.surface)
            .selected(is_selected)
            .opacity(if matched || is_selected || marker.is_some() {
                1.0
            } else {
                0.38
            })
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
            .tooltip(move |window, cx| {
                Tooltip::new(format!(
                    "#{frame_idx} · {codec_name} · DTS {dts_ms} ms · PTS {pts_ms} ms · {byte_len} B"
                ))
                .build(window, cx)
            })
            .child(row)
            .context_menu(move |menu, _w, cx| {
                let available =
                    super::export_dialog::available(svc_menu.engine.read(cx).active_tab());
                let svc = svc_menu.clone();
                menu.item(
                    PopupMenuItem::new("Export frame range…")
                        .disabled(!available)
                        .on_click(move |_, w, cx| {
                            svc.dispatch(
                                AppCommand::SelectAnchor(EntityAnchor::Frame(frame_id)),
                                Some(w),
                                cx,
                            );
                            svc.dispatch(AppCommand::RequestExportSlice, Some(w), cx);
                        }),
                )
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
            .pl(px(26.))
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
            .min_w(px(68.))
            .flex_none()
            .font_family(mono_font)
            .text_right()
            .text_color(colors::text_muted())
            .child(format!("{byte_len}B"));

        RowSlot::new(("su-child-row", row_idx), left, right)
            .bg(colors::bg_canvas())
            .selected(active)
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
            .pl(px(26.))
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
            .min_w(px(68.))
            .flex_none()
            .font_family(mono_font)
            .text_right()
            .text_color(colors::text_muted())
            .child(format!("{byte_len}B"));

        RowSlot::new(("pkt-child-row", row_idx), left, right)
            .bg(colors::bg_canvas())
            .selected(active)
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
            .pl(px(26.))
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
            .min_w(px(68.))
            .flex_none()
            .font_family(mono_font)
            .text_right()
            .text_color(colors::text_muted())
            .child(format!("{byte_len}B"));

        RowSlot::new(("frm-child-row", row_idx), left, right)
            .bg(colors::bg_canvas())
            .selected(active)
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
            .pl(px(26.))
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
                    StatusBadge::custom(
                        proto,
                        colors::config_cyan().opacity(0.15),
                        colors::config_cyan(),
                    )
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

        RowSlot::new(("pkt-row", row_idx), left, right)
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

    fn render_event_row(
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
                    .text_color(colors::config_cyan())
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

        let row = RowSlot::new(("event-row", row_idx), left, right)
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

impl Render for ListPanel {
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
                        "zone2-list",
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::presenters::style::VisualStyleResolver;
    use analyzer_app::SessionId;
    use analyzer_core::{TrackKind, demo};

    fn demo_tab() -> SessionState {
        let session =
            AnalysisSession::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None).unwrap();
        SessionState::new(SessionId(1), "demo".into(), None, false, session).0
    }

    #[test]
    fn only_explicit_markers_appear_on_the_original_frame_numbers() {
        let mut tab = demo_tab();
        tab.set_mark_in_at(5);
        assert_eq!(frame_marker(&tab, 5), Some("Start"));
        assert_eq!(frame_marker(&tab, tab.session.frames.len() - 1), None);
        tab.set_mark_out_at(5);
        assert_eq!(frame_marker(&tab, 5), Some("Start + end"));
        tab.set_mark_out_at(9);
        assert_eq!(frame_marker(&tab, 9), Some("End"));
        assert_eq!(frame_marker(&tab, 6), None);
        tab.clear_marks();
        assert_eq!(frame_marker(&tab, 5), None);
        assert_eq!(frame_marker(&tab, 9), None);
    }

    #[test]
    fn list_columns_follow_dock_width() {
        assert_eq!(ListColumns::for_width(220.), ListColumns::Narrow);
        assert_eq!(ListColumns::for_width(320.), ListColumns::Codec);
        assert_eq!(ListColumns::for_width(400.), ListColumns::Size);
        assert_eq!(ListColumns::for_width(540.), ListColumns::Full);
    }

    fn expanded_frame_rows(tab: &SessionState, frame: &MediaFrame) -> Vec<ListDisplayRow> {
        let rows = build_children(
            tab,
            EntityAnchor::Frame(frame.id),
            &VisualStyleResolver::default(),
        );
        assert_eq!(FrameChildren::new(&tab.session, frame).len(), rows.len());
        rows
    }

    #[test]
    fn frame_disclosure_counts_each_rtp_fragment_once() {
        // Classic PCAP, LINKTYPE_RAW. Two FU-A fragments share a timestamp.
        let mut pcap = vec![
            0xd4, 0xc3, 0xb2, 0xa1, 2, 0, 4, 0, 0, 0, 0, 0, 0, 0, 0, 0, 255, 255, 0, 0, 101, 0, 0,
            0,
        ];
        for (seq, pt, fu) in [(10, 0x60, 0x85), (11, 0xe0, 0x45)] {
            pcap.extend_from_slice(&[
                1, 0, 0, 0, seq, 0, 0, 0, 44, 0, 0, 0, 44, 0, 0, 0, 0x45, 0, 0, 44, 0, 1, 0, 0, 64,
                17, 0, 0, 127, 0, 0, 1, 127, 0, 0, 1, 0x13, 0x88, 0x13, 0x8a, 0, 24, 0, 0, 0x80,
                pt, 0, seq, 0, 1, 0x5f, 0x90, 1, 2, 3, 4, 0x7c, fu, 0x88, 0x84,
            ]);
        }
        let session = AnalysisSession::from_bytes("fragments.pcap", pcap.into(), None).unwrap();
        let (tab, _) = SessionState::new(SessionId(1), "rtp".into(), None, false, session);
        let frame = &tab.session.frames[0];
        assert_eq!(frame.sub_units.len(), 2);
        let rows = expanded_frame_rows(&tab, frame);
        assert!(matches!(
            rows.as_slice(),
            [
                ListDisplayRow::PacketChild {
                    packet_id: PacketId(0),
                    is_last: false,
                    ..
                },
                ListDisplayRow::PacketChild {
                    packet_id: PacketId(1),
                    is_last: true,
                    ..
                },
            ]
        ));
    }

    #[test]
    fn annex_b_packet_disclosure_only_shows_its_own_nal() {
        // A bare start code followed by an AUD and IDR in one access unit.
        assert_paired_disclosure("paired.h264", &[9, 0x10], &[0x65, 0x88, 0x84, 0x21]);
        assert_paired_disclosure("paired.h265", &[0x46, 1, 0x10], &[0x28, 1, 0xac, 0x72]);
    }

    fn assert_paired_disclosure(name: &str, aud: &[u8], idr: &[u8]) {
        let prefix = &[0, 0, 1][..];
        let session = AnalysisSession::from_bytes(
            name,
            [prefix, prefix, aud, prefix, idr].concat().into(),
            Some(std::path::Path::new(name)),
        )
        .unwrap();
        let (tab, _) = SessionState::new(SessionId(1), "paired".into(), None, false, session);
        let style = VisualStyleResolver::default();
        let frame = &tab.session.frames[0];
        assert_eq!(frame.packet_ids, [PacketId(1), PacketId(2)]);
        for (packet, unit) in [(PacketId(1), SubUnitId(0)), (PacketId(2), SubUnitId(1))] {
            let rows = build_children(&tab, EntityAnchor::Packet(packet), &style);
            assert_eq!(
                rows.len(),
                1 + packet_unit_ids(tab.session.format, frame, packet).len()
            );
            assert!(matches!(rows.as_slice(), [
                ListDisplayRow::FrameChild { frame_id: FrameId(0), is_last: false, .. },
                ListDisplayRow::SubUnitChild { sub_unit_id, is_last: true, .. },
            ] if *sub_unit_id == unit));
        }
    }

    #[test]
    fn single_packet_is_exposed_for_live_transport_only() {
        let mut tab = demo_tab();
        for frame in &tab.session.frames {
            let rows = expanded_frame_rows(&tab, frame);
            assert_eq!(rows.len(), frame.sub_units.len());
        }
        let session = std::sync::Arc::make_mut(&mut tab.session);
        session.origin = SessionOrigin::LiveTransport;
        let frame = &mut session.frames[0];
        assert_eq!(frame.packet_ids.len(), 1);
        frame.sub_units.clear();
        let rows = expanded_frame_rows(&tab, &tab.session.frames[0]);
        assert!(matches!(
            rows.as_slice(),
            [ListDisplayRow::PacketChild { is_last: true, .. }]
        ));
    }

    #[test]
    fn frame_rows_resolve_visible_indices_around_expanded_children() {
        let mut tab = demo_tab();
        tab.list_tab = ListViewTab::MediaFrames;
        let parent = tab
            .session
            .frames
            .iter()
            .find(|f| !f.sub_units.is_empty())
            .unwrap()
            .id;
        tab.expanded_frame = Some(parent);
        let style = VisualStyleResolver::default();
        let mut cache = None;
        let rows = ListRows::cached(&mut cache, &tab, &style);
        assert!(!rows.children.is_empty());
        assert_eq!(
            rows.len(),
            tab.filter.visible_frame_ids.len() + rows.children.len()
        );
        assert!(rows.item(&tab, rows.len()).is_none());
        for &(frame_id, matched) in &tab.filter.visible_frame_ids {
            let row = rows
                .reveal(&tab, ScrollTarget::TimelineFrame(frame_id))
                .unwrap();
            assert!(
                matches!(rows.item(&tab, row), Some(ListDisplayRow::Frame { frame_id: id, matched: m }) if id == frame_id && m == matched)
            );
        }
        let track = tab.session.frame(parent).unwrap().track_id;
        tab.toggle_track_filter(track);
        let filtered = ListRows::cached(&mut cache, &tab, &style);
        assert!(filtered.children.is_empty());
        assert!(
            filtered
                .reveal(&tab, ScrollTarget::TimelineFrame(parent))
                .is_none()
        );
        assert_eq!(filtered.len(), tab.filter.visible_frame_ids.len());
    }

    #[test]
    fn packet_rows_keep_the_header_and_only_index_filtered_gaps() {
        let mut tab = demo_tab();
        tab.list_tab = ListViewTab::Packets;
        let mut cache = None;
        let style = VisualStyleResolver::default();
        let all = ListRows::cached(&mut cache, &tab, &style);
        assert!(matches!(
            all.item(&tab, 0),
            Some(ListDisplayRow::ContainerHeader)
        ));
        assert_eq!(all.packets.prefix, tab.session.packets.len());
        assert_eq!(all.len(), all.packets.len() + 1);
        assert!(all.packets.ids.is_empty());
        let audio = tab
            .session
            .tracks
            .iter()
            .find(|track| track.kind == TrackKind::Audio)
            .unwrap()
            .id;
        tab.toggle_track_filter(audio);
        tab.expanded_packet = tab
            .session
            .packets
            .iter()
            .find(|pkt| pkt.all_frame_ids().any(|id| tab.frame_visible(id)))
            .map(|pkt| pkt.id);
        let rows = ListRows::cached(&mut cache, &tab, &style);
        assert!(!rows.children.is_empty());
        assert!(rows.packets.len() < all.packets.len());
        for packet in &tab.session.packets {
            let expected =
                packet.frame_id.is_none() || packet.all_frame_ids().any(|id| tab.frame_visible(id));
            let position = rows.reveal(&tab, ScrollTarget::TimelinePacket(packet.id));
            assert_eq!(position.is_some(), expected);
            if let Some(pos) = position {
                assert!(
                    matches!(rows.item(&tab, pos), Some(ListDisplayRow::Packet { packet_id }) if packet_id == packet.id)
                );
            }
        }
        assert!(rows.item(&tab, rows.len()).is_none());
    }

    #[test]
    fn transport_disclosure_resolves_partial_packet_rows_and_preserves_the_chunk_on_back() {
        use analyzer_app::{FrontendCapabilities, WorkspaceEngine};
        use analyzer_core::{HttpPartKind, HttpRecord, InspectTarget, TransportEvent};

        let mut session =
            AnalysisSession::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None).unwrap();
        session.origin = SessionOrigin::ReconstructedFlv;
        let first = &session.packets[0];
        let last = &session.packets[1];
        let media = first.byte_range.end - 3..last.byte_range.start + 2;
        let mut bytes = format!("{:X}\r\n", media.len()).into_bytes();
        let start = bytes.len();
        bytes.extend_from_slice(&session.source.as_slice()[media.clone()]);
        let end = bytes.len();
        bytes.extend_from_slice(b"\r\n");
        let id = TransportId(0);
        session.transport.push(TransportEvent {
            id,
            index: 0,
            timestamp_us: 0,
            direction: "Rx".into(),
            protocol: "HTTP".into(),
            summary: "Chunk #1".into(),
            byte_range: 0..0,
            inspect_target: InspectTarget::Http(HttpPartKind::Chunk),
            http: Some(HttpRecord {
                kind: HttpPartKind::Chunk,
                bytes: bytes.into(),
                data_range: start..end,
                media_range: Some(media),
            }),
        });
        let (mut engine, _) = WorkspaceEngine::new(
            vec![("demo".into(), None, session)],
            FrontendCapabilities::gpui(),
        );
        engine.reduce(AppCommand::SelectAnchor(EntityAnchor::Transport(id)));
        engine.reduce(AppCommand::RevealTransportPackets(id));
        let tab = engine.active_tab();
        assert_eq!(tab.list_tab, ListViewTab::Transport);
        let view = tab.inspect_view.as_ref().unwrap();
        assert_eq!(
            view.tree
                .get(tab.selection.selected_node_id.unwrap())
                .unwrap()
                .name(),
            "chunk_data"
        );
        let rows = ListRows::cached(&mut None, tab, &VisualStyleResolver::default());
        assert_eq!(rows.len(), 3);
        assert!(
            matches!(rows.item(tab,0), Some(ListDisplayRow::Transport{ transport_id }) if transport_id == id)
        );
        assert!(matches!(
            rows.item(tab, 1),
            Some(ListDisplayRow::PacketChild {
                packet_id: PacketId(0),
                byte_len: 3,
                is_last: false,
                ..
            })
        ));
        assert!(matches!(
            rows.item(tab, 2),
            Some(ListDisplayRow::PacketChild {
                packet_id: PacketId(1),
                byte_len: 2,
                is_last: true,
                ..
            })
        ));
        engine.reduce(AppCommand::SelectAnchor(EntityAnchor::Packet(PacketId(1))));
        assert_eq!(
            engine.active_tab().inspect_view.as_ref().unwrap().target,
            InspectTarget::FlvTag
        );
        engine.reduce(AppCommand::NavigateBack);
        assert_eq!(
            engine.active_tab().selection.anchor,
            EntityAnchor::Transport(id)
        );
        assert_eq!(engine.active_tab().expanded_transport, Some(id));
        let tab = engine.active_tab();
        let fragment = tab.selection.selected_node_id.unwrap();
        assert!(tab.visible_syntax_nodes().contains(&fragment));
        assert_eq!(
            tab.inspect_view
                .as_ref()
                .unwrap()
                .transport_packet(fragment),
            Some((PacketId(1), false))
        );

        // The last byte belongs to the second packet, even though only its
        // first two bytes are present in this chunk.
        engine.reduce(AppCommand::SelectStreamByteOffset(end - 1));
        let tab = engine.active_tab();
        let view = tab.inspect_view.as_ref().unwrap();
        assert_eq!(
            view.transport_packet(tab.selection.selected_node_id.unwrap()),
            Some((PacketId(1), false))
        );
        engine.reduce(AppCommand::SetStripTransport(true));
        engine.reduce(AppCommand::SetListTab(ListViewTab::Transport));
        engine.reduce(AppCommand::RevealTransportPackets(id));
        let tab = engine.active_tab();
        assert_eq!(tab.list_tab, ListViewTab::Packets);
        assert_eq!(tab.selection.anchor, EntityAnchor::Packet(PacketId(1)));
        assert_eq!(tab.selection.selected_byte_offset, Some(1));
        assert_eq!(
            tab.inspect_view.as_ref().unwrap().target,
            InspectTarget::FlvTag
        );
        assert_eq!(tab.session.transport.len(), 1);

        engine.reduce(AppCommand::SetStripTransport(false));
        engine.reduce(AppCommand::RevealTransportPackets(id));
        let tab = engine.active_tab();
        assert_eq!(tab.list_tab, ListViewTab::Transport);
        assert_eq!(tab.selection.anchor, EntityAnchor::Transport(id));
        assert_eq!(
            tab.selection.selected_node_id,
            tab.inspect_view.as_ref().unwrap().transport_payload()
        );
    }

    #[test]
    fn signaling_rows_insert_only_the_selected_transcript_details() {
        let raw = b"DESCRIBE rtsp://localhost/test RTSP/1.0\r\nCSeq: 1\r\n\r\nRTSP/1.0 200 OK\r\nCSeq: 1\r\n\r\n";
        let session = AnalysisSession::from_bytes("test.rtsp", raw.to_vec().into(), None).unwrap();
        let (mut tab, _) = SessionState::new(SessionId(1), "rtsp".into(), None, false, session);
        tab.list_tab = ListViewTab::Signaling;
        tab.expanded_signaling = Some(SignalingId(0));
        let rows = ListRows::cached(&mut None, &tab, &VisualStyleResolver::default());
        assert!(!rows.children.is_empty());
        assert!(matches!(
            rows.item(&tab, 1),
            Some(ListDisplayRow::DetailChild { .. })
        ));
        assert!(matches!(
            rows.item(&tab, rows.len() - 1),
            Some(ListDisplayRow::Signaling {
                signaling_id: SignalingId(1)
            })
        ));
    }
}
