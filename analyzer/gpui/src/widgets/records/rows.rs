use super::*;

#[derive(Clone)]
pub(super) enum ListDisplayRow {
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
pub(super) struct RowsKey {
    pub(super) revision: ViewRevision,
    list: ListViewTab,
    pub(super) expanded: Option<EntityAnchor>,
}

impl RowsKey {
    pub(super) fn new(tab: &SessionState) -> Self {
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
pub(super) struct PacketRows {
    pub(super) revision: Option<ViewRevision>,
    pub(super) scanned: usize,
    pub(super) prefix: usize,
    pub(super) ids: Vec<PacketId>,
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

    pub(super) fn len(&self) -> usize {
        self.prefix + self.ids.len()
    }

    fn get(&self, row: usize) -> Option<PacketId> {
        if row < self.prefix {
            Some(PacketId(row as u32))
        } else {
            self.ids.get(row - self.prefix).copied()
        }
    }

    pub(super) fn position(&self, id: PacketId) -> Option<usize> {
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
pub(super) struct ListRows {
    pub(super) key: RowsKey,
    pub(super) packets: PacketRows,
    pub(super) primary_count: usize,
    pub(super) children_at: usize,
    pub(super) children: Vec<ListDisplayRow>,
    pub(super) transport_packets: std::ops::Range<usize>,
}

impl ListRows {
    pub(super) fn cached(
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

    pub(super) fn len(&self) -> usize {
        self.primary_count + self.child_count()
    }

    pub(super) fn child_count(&self) -> usize {
        self.children.len() + self.transport_packets.len()
    }

    pub(super) fn item(&self, tab: &SessionState, row: usize) -> Option<ListDisplayRow> {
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

    pub(super) fn position(&self, tab: &SessionState, anchor: EntityAnchor) -> Option<usize> {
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

    pub(super) fn reveal(&self, tab: &SessionState, target: ScrollTarget) -> Option<usize> {
        let anchor = match (tab.list_tab, target) {
            (_, ScrollTarget::ListRow(row)) => return (row < self.len()).then_some(row),
            (ListViewTab::MediaFrames, ScrollTarget::TimelineFrame(fid)) => {
                EntityAnchor::Frame(fid)
            }
            (ListViewTab::Packets, ScrollTarget::TimelinePacket(pid)) => EntityAnchor::Packet(pid),
            (ListViewTab::Packets, ScrollTarget::TimelineFrame(fid)) => EntityAnchor::Packet(
                tab.inspected_packet()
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
pub(super) struct FrameChildren<'a> {
    session: &'a AnalysisSession,
    frame: &'a MediaFrame,
    pub(super) packets: &'a [PacketId],
}

impl<'a> FrameChildren<'a> {
    pub(super) fn new(session: &'a AnalysisSession, frame: &'a MediaFrame) -> Self {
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

    pub(super) fn units(&self) -> impl Iterator<Item = &SubUnit> {
        self.frame
            .sub_units
            .iter()
            .filter_map(|&id| self.session.sub_unit(id))
            .filter(|su| {
                self.packets.is_empty() || !matches!(su.kind, SubUnitKind::RtpPacket { .. })
            })
    }

    pub(super) fn len(&self) -> usize {
        if self.packets.is_empty() {
            self.frame.sub_units.len()
        } else {
            self.units().count() + self.packets.len()
        }
    }
}

pub(super) fn packet_unit_ids(
    format: InputFormat,
    frame: &MediaFrame,
    packet: PacketId,
) -> &[SubUnitId] {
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

pub(super) fn signaling_lines(raw: Option<&str>) -> impl Iterator<Item = &str> {
    raw.unwrap_or_default()
        .lines()
        .take(4)
        .map(str::trim)
        .filter(|line| !line.is_empty())
}

pub(super) fn build_children(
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
                        analyzer_app::frame_badge(&tab.session, frame),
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
