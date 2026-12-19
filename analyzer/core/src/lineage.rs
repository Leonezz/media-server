use std::ops::Range;

use crate::model::sub_unit_badge;
use serde::{Deserialize, Serialize};
use tokio_util::bytes::Bytes;

use crate::{
    detect::InputFormat,
    model::{
        AnalysisSession, DiagnosticId, FrameId, FrameKind, HttpPartKind, InspectTarget, PacketId,
        SignalingId, SubUnitId, SubUnitKind, TrackId, TransportId,
    },
};

/// Unified selection anchor across Timeline, Multi-View List, Stage, and Inspector.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EntityAnchor {
    ContainerHeader,
    /// Start of a bounded media-source interval without an indexed owner.
    SourceBytes(usize),
    /// An uncovered position on a media clock. It has no syntax or decoded frame.
    TrackTime {
        track: TrackId,
        pts_us: i64,
    },
    TrackConfig(TrackId),
    Transport(TransportId),
    Packet(PacketId),
    Frame(FrameId),
    SubUnit(SubUnitId),
    Signaling(SignalingId),
    Issue(DiagnosticId),
}

/// Semantic layer depth within a cross-layer lineage chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LayerRole {
    Container,
    Transport,
    Frame,
    CodecConfig,
    CodecUnit,
    Signaling,
}

impl LayerRole {
    #[inline]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Container => "Container",
            Self::Transport => "Transport",
            Self::Frame => "Frame",
            Self::CodecConfig => "Config",
            Self::CodecUnit => "CodecUnit",
            Self::Signaling => "Signaling",
        }
    }
}

/// An inspected node addresses either the session source (with its enclosing
/// frame/packet bounds) or a self-contained buffer with local byte offsets.
#[derive(Clone, PartialEq, Eq)]
pub enum ByteBacking {
    StreamSlice {
        outer_range: Range<usize>,
        layer_range: Range<usize>,
    },
    Reassembled {
        bytes: Bytes,
        source_ranges: Vec<Range<usize>>,
    },
    /// UTF-8 bytes of a sanitized control transcript. Offsets are local to this
    /// text and have no mapping to the wire or the exported media source.
    Redacted { bytes: Bytes },
    /// Exact bytes of this part, with offsets relative to the part itself.
    Http {
        transport_id: TransportId,
        kind: HttpPartKind,
        bytes: Bytes,
    },
}

impl std::fmt::Debug for ByteBacking {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::StreamSlice {
                outer_range,
                layer_range,
            } => f
                .debug_struct("StreamSlice")
                .field("outer_range", outer_range)
                .field("layer_range", layer_range)
                .finish(),
            Self::Reassembled {
                bytes,
                source_ranges,
            } => f
                .debug_struct("Reassembled")
                .field("len", &bytes.len())
                .field("source_ranges", source_ranges)
                .finish(),
            Self::Redacted { bytes } => f
                .debug_struct("Redacted")
                .field("len", &bytes.len())
                .finish(),
            Self::Http {
                transport_id,
                kind,
                bytes,
            } => f
                .debug_struct("Http")
                .field("transport_id", transport_id)
                .field("kind", kind)
                .field("len", &bytes.len())
                .finish(),
        }
    }
}

/// How the bitstream view should present the inspected payload by default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PayloadKind {
    Binary,
    EbspNal,
    TextUtf8,
}

impl PayloadKind {
    pub const fn for_target(target: InspectTarget) -> Self {
        match target {
            InspectTarget::H264Nalu
            | InspectTarget::H264Sps
            | InspectTarget::H264Pps
            | InspectTarget::HevcNalu => Self::EbspNal,
            InspectTarget::RtspRequest
            | InspectTarget::RtspResponse
            | InspectTarget::SdpSession
            | InspectTarget::HlsPlaylist
            | InspectTarget::DashMpd => Self::TextUtf8,
            InspectTarget::Http(kind) if kind.is_text() => Self::TextUtf8,
            _ => Self::Binary,
        }
    }
}

/// Concrete inspectable item inside a [`LineageSlot`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineageNode {
    pub label: String,
    pub badge: String,
    pub role: LayerRole,
    pub byte_range: Range<usize>,
    pub backing: ByteBacking,
    pub target: InspectTarget,
    pub payload_kind: PayloadKind,
    pub frame_id: Option<FrameId>,
    pub packet_id: Option<PacketId>,
    pub sub_unit_id: Option<SubUnitId>,
}

/// A single depth level in [`LineageStack`] holding 1..=N sibling nodes (e.g., all RTP packets
/// or all NALUs belonging to the same frame).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LineageSlot {
    pub role: LayerRole,
    pub active_idx: usize,
    pub siblings: Vec<LineageNode>,
}

impl LineageSlot {
    #[inline]
    pub fn active_node(&self) -> Option<&LineageNode> {
        self.siblings.get(self.active_idx)
    }

    pub fn step_sibling(&mut self, delta: isize) {
        if self.siblings.is_empty() {
            return;
        }
        let len = self.siblings.len() as isize;
        let next = (self.active_idx as isize + delta).rem_euclid(len) as usize;
        self.active_idx = next;
    }
}

/// Ordered outer-to-inner lineage chain with 1:N sibling switching and role preference memory.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LineageStack {
    pub slots: Vec<LineageSlot>,
    pub active_slot: usize,
}

impl LineageStack {
    #[inline]
    pub fn active_node(&self) -> Option<&LineageNode> {
        self.slots
            .get(self.active_slot)
            .and_then(|s| s.active_node())
    }

    pub fn select_slot(&mut self, slot_idx: usize) {
        if slot_idx < self.slots.len() {
            self.active_slot = slot_idx;
        }
    }

    pub fn step_sibling(&mut self, slot_idx: usize, delta: isize) {
        if let Some(slot) = self.slots.get_mut(slot_idx) {
            slot.step_sibling(delta);
            self.active_slot = slot_idx;
            self.align_annexb();
        }
    }

    /// An Annex B packet is exactly one framed NAL. Keep the two views
    /// paired so changing layers preserves the selected bytes within an AU.
    fn align_annexb(&mut self) {
        if let [packets, nalus] = self.slots.as_mut_slice()
            && packets.siblings.len() == nalus.siblings.len()
            && packets
                .active_node()
                .is_some_and(|n| n.target == InspectTarget::AnnexB)
        {
            if self.active_slot == 0 {
                nalus.active_idx = packets.active_idx;
            } else {
                packets.active_idx = nalus.active_idx;
            }
        }
    }

    pub fn select_preferred_role(&mut self, preferred: LayerRole) {
        if self.slots.is_empty() {
            self.active_slot = 0;
            return;
        }
        if let Some(pos) = self.slots.iter().position(|s| s.role == preferred) {
            self.active_slot = pos;
            return;
        }
        // Equivalent coarse mappings across container/frame/codec boundaries
        let fallback_pos = match preferred {
            LayerRole::CodecUnit | LayerRole::CodecConfig => self.slots.iter().rposition(|s| {
                matches!(
                    s.role,
                    LayerRole::CodecUnit | LayerRole::CodecConfig | LayerRole::Signaling
                )
            }),
            LayerRole::Container | LayerRole::Transport | LayerRole::Frame => {
                self.slots.iter().position(|s| {
                    matches!(
                        s.role,
                        LayerRole::Frame | LayerRole::Transport | LayerRole::Container
                    )
                })
            }
            LayerRole::Signaling => self
                .slots
                .iter()
                .position(|s| s.role == LayerRole::Signaling),
        };
        self.active_slot = fallback_pos.unwrap_or_else(|| self.slots.len().saturating_sub(1));
    }
}

impl AnalysisSession {
    /// Resolve any [`EntityAnchor`] into a full outer-to-inner [`LineageStack`] with 1:N siblings.
    pub fn resolve_lineage(&self, anchor: EntityAnchor) -> LineageStack {
        self.resolve_lineage_for(anchor, None)
    }

    /// A container packet can carry multiple samples on different tracks.
    /// Only accept a frame hint that is actually linked to this packet.
    pub fn resolve_lineage_for(
        &self,
        anchor: EntityAnchor,
        frame: Option<FrameId>,
    ) -> LineageStack {
        match anchor {
            EntityAnchor::ContainerHeader => self.resolve_container_header_lineage(),
            EntityAnchor::TrackTime { .. } => LineageStack::default(),
            EntityAnchor::SourceBytes(start) => {
                let Some((range, expected)) = self.source_gap(start) else {
                    return LineageStack::default();
                };
                if expected.is_some() {
                    Self::container_bytes(
                        range,
                        InspectTarget::FlvPreviousTagSize,
                        "FLV".into(),
                        "FLV PreviousTagSize".into(),
                    )
                } else {
                    Self::container_bytes(
                        range,
                        InspectTarget::RawBytes,
                        "RAW".into(),
                        "Unparsed source bytes".into(),
                    )
                }
            }
            EntityAnchor::TrackConfig(tid) => {
                if let Some(cfg) = self
                    .track_configs(tid)
                    .first()
                    .or_else(|| self.track_frames(tid).first())
                {
                    let mut stack = self.resolve_frame_lineage(*cfg);
                    stack.select_preferred_role(LayerRole::CodecConfig);
                    stack
                } else if let Some(stack) = self.resolve_unindexed_track_lineage(tid) {
                    stack
                } else {
                    self.resolve_container_header_lineage()
                }
            }
            EntityAnchor::Frame(fid) => self.resolve_frame_lineage(fid),
            EntityAnchor::SubUnit(su_id) => {
                let Some(sub) = self.sub_unit(su_id) else {
                    return LineageStack::default();
                };
                let mut stack = self.resolve_frame_lineage(sub.frame_id);
                if matches!(sub.kind, SubUnitKind::RtpPacket { .. })
                    && let Some(slot) = stack
                        .slots
                        .iter_mut()
                        .find(|s| s.role == LayerRole::Transport)
                    && let Some(n) = slot
                        .siblings
                        .iter_mut()
                        .find(|n| n.byte_range == sub.byte_range)
                {
                    n.sub_unit_id = Some(sub.id);
                }
                for (slot_idx, slot) in stack.slots.iter_mut().enumerate() {
                    if let Some(sib_idx) = slot
                        .siblings
                        .iter()
                        .position(|n| n.sub_unit_id == Some(su_id))
                    {
                        slot.active_idx = sib_idx;
                        stack.active_slot = slot_idx;
                        break;
                    }
                }
                stack.align_annexb();
                stack
            }
            EntityAnchor::Packet(pkt_id) => {
                let Some(pkt) = self.packet(pkt_id) else {
                    return LineageStack::default();
                };
                if let Some(fid) = frame
                    .filter(|&f| pkt.all_frame_ids().any(|id| id == f))
                    .or(pkt.frame_id)
                {
                    let mut stack = self.resolve_frame_lineage(fid);
                    for (slot_idx, slot) in stack.slots.iter_mut().enumerate() {
                        if let Some(sib_idx) = slot
                            .siblings
                            .iter()
                            .position(|n| n.packet_id == Some(pkt_id))
                        {
                            slot.active_idx = sib_idx;
                            stack.active_slot = slot_idx;
                            stack.align_annexb();
                            return stack;
                        }
                    }
                    // Prepend standalone packet slot if frame didn't include packets
                    let pkt_node = make_packet_node(pkt, pkt.byte_range.clone(), Some(fid));
                    stack.slots.insert(
                        0,
                        LineageSlot {
                            role: pkt_node.role,
                            active_idx: 0,
                            siblings: vec![pkt_node],
                        },
                    );
                    stack.active_slot = 0;
                    stack
                } else {
                    let pkt_node = make_packet_node(pkt, pkt.byte_range.clone(), None);
                    LineageStack {
                        slots: vec![LineageSlot {
                            role: pkt_node.role,
                            active_idx: 0,
                            siblings: vec![pkt_node],
                        }],
                        active_slot: 0,
                    }
                }
            }
            EntityAnchor::Transport(id) => {
                let Some(event) = self.transport_event(id) else {
                    return LineageStack::default();
                };
                let (byte_range, backing, target, payload_kind) = if let Some(http) = &event.http {
                    (
                        0..http.bytes.len(),
                        ByteBacking::Http {
                            transport_id: id,
                            kind: http.kind,
                            bytes: http.bytes.clone(),
                        },
                        InspectTarget::Http(http.kind),
                        http.kind.payload_kind(&http.bytes),
                    )
                } else if !event.byte_range.is_empty() {
                    (
                        event.byte_range.clone(),
                        ByteBacking::StreamSlice {
                            outer_range: event.byte_range.clone(),
                            layer_range: event.byte_range.clone(),
                        },
                        event.inspect_target,
                        PayloadKind::for_target(event.inspect_target),
                    )
                } else {
                    return LineageStack::default();
                };
                LineageStack {
                    slots: vec![LineageSlot {
                        role: LayerRole::Transport,
                        active_idx: 0,
                        siblings: vec![LineageNode {
                            label: event.summary.clone(),
                            badge: event.protocol.clone(),
                            role: LayerRole::Transport,
                            byte_range,
                            backing,
                            target,
                            payload_kind,
                            frame_id: None,
                            packet_id: None,
                            sub_unit_id: None,
                        }],
                    }],
                    active_slot: 0,
                }
            }
            EntityAnchor::Signaling(sig_id) => {
                let Some(sig) = self.signaling_event(sig_id) else {
                    return LineageStack::default();
                };
                let outer = sig.byte_range.clone();
                let (byte_range, backing, payload_kind) = if !outer.is_empty() {
                    (
                        outer.clone(),
                        ByteBacking::StreamSlice {
                            outer_range: outer.clone(),
                            layer_range: outer.clone(),
                        },
                        PayloadKind::for_target(sig.inspect_target),
                    )
                } else if let Some(text) = sig.redacted_transcript() {
                    (
                        0..text.len(),
                        ByteBacking::Redacted {
                            bytes: Bytes::copy_from_slice(text.as_bytes()),
                        },
                        PayloadKind::TextUtf8,
                    )
                } else {
                    return LineageStack::default();
                };
                let mut slots = vec![LineageSlot {
                    role: LayerRole::Signaling,
                    active_idx: 0,
                    siblings: vec![LineageNode {
                        label: sig.summary.clone(),
                        badge: sig.protocol.clone(),
                        role: LayerRole::Signaling,
                        byte_range,
                        backing,
                        target: sig.inspect_target,
                        payload_kind,
                        frame_id: sig.frame_id,
                        packet_id: None,
                        sub_unit_id: None,
                    }],
                }];
                if let Some(fid) = sig.frame_id {
                    let sub_nodes: Vec<LineageNode> = self
                        .sub_units_of(fid)
                        .into_iter()
                        .filter(|s| s.byte_range != sig.byte_range)
                        .map(|sub| LineageNode {
                            label: sub.label.clone(),
                            badge: sub_unit_badge(&sub.kind).to_owned(),
                            role: LayerRole::CodecUnit,
                            byte_range: sub.byte_range.clone(),
                            backing: ByteBacking::StreamSlice {
                                outer_range: outer.clone(),
                                layer_range: sub.byte_range.clone(),
                            },
                            target: sub.inspect_target,
                            payload_kind: PayloadKind::for_target(sub.inspect_target),
                            frame_id: Some(fid),
                            packet_id: None,
                            sub_unit_id: Some(sub.id),
                        })
                        .collect();
                    if !sub_nodes.is_empty() {
                        slots.push(LineageSlot {
                            role: LayerRole::CodecUnit,
                            active_idx: 0,
                            siblings: sub_nodes,
                        });
                    }
                }
                LineageStack {
                    slots,
                    active_slot: 0,
                }
            }
            EntityAnchor::Issue(diag_id) => {
                let Some(issue) = self.diagnostics.get(diag_id.0 as usize) else {
                    return LineageStack::default();
                };
                if let Some(pkt_id) = issue.packet_id {
                    self.resolve_lineage(EntityAnchor::Packet(pkt_id))
                } else if let Some(fid) = issue.frame_id {
                    self.resolve_lineage(EntityAnchor::Frame(fid))
                } else {
                    self.resolve_container_header_lineage()
                }
            }
        }
    }

    /// Navigate an unindexed track directly to its own `moov`/`trak`/`stsd` bytes without
    /// following `moov.frame_id` into another track's configuration frame.
    fn resolve_unindexed_track_lineage(&self, tid: TrackId) -> Option<LineageStack> {
        let track = self.track(tid)?;
        let init_pkt = track.init_packet?;
        let pkt = self.packet(init_pkt)?;
        let outer = pkt.byte_range.clone();
        let mut container_siblings = vec![make_packet_node(pkt, outer.clone(), None)];
        let mut slots = Vec::new();
        if let Some(info) = &track.container_info {
            if let Some(trak_range) = info
                .trak_byte_range
                .clone()
                .filter(|r| outer.start <= r.start && r.start < r.end && r.end <= outer.end)
            {
                container_siblings.push(LineageNode {
                    label: format!("{} · trak ({}B)", track.label, trak_range.len()),
                    badge: "TRAK".to_owned(),
                    role: LayerRole::Container,
                    byte_range: trak_range.clone(),
                    backing: ByteBacking::StreamSlice {
                        outer_range: outer.clone(),
                        layer_range: trak_range,
                    },
                    target: InspectTarget::IsobmffBox,
                    payload_kind: PayloadKind::Binary,
                    frame_id: None,
                    packet_id: Some(init_pkt),
                    sub_unit_id: None,
                });
            }
            slots.push(LineageSlot {
                role: LayerRole::Container,
                active_idx: container_siblings.len().saturating_sub(1),
                siblings: container_siblings,
            });
            if let Some(stsd_range) = info
                .stsd_byte_range
                .clone()
                .filter(|r| outer.start <= r.start && r.start < r.end && r.end <= outer.end)
            {
                slots.push(LineageSlot {
                    role: LayerRole::CodecConfig,
                    active_idx: 0,
                    siblings: vec![LineageNode {
                        label: format!("{} · stsd ({}B)", track.label, stsd_range.len()),
                        badge: "STSD".to_owned(),
                        role: LayerRole::CodecConfig,
                        byte_range: stsd_range.clone(),
                        backing: ByteBacking::StreamSlice {
                            outer_range: outer,
                            layer_range: stsd_range,
                        },
                        target: InspectTarget::IsobmffBox,
                        payload_kind: PayloadKind::Binary,
                        frame_id: None,
                        packet_id: Some(init_pkt),
                        sub_unit_id: None,
                    }],
                });
            }
        } else {
            slots.push(LineageSlot {
                role: LayerRole::Container,
                active_idx: 0,
                siblings: container_siblings,
            });
        }
        let active_slot = slots.len().saturating_sub(1);
        Some(LineageStack { slots, active_slot })
    }

    fn resolve_container_header_lineage(&self) -> LineageStack {
        let Some(range) = self.container_header_range.clone() else {
            return LineageStack::default();
        };
        let (target, badge, label) = match self.format {
            InputFormat::Ivf => (
                InspectTarget::IvfHeader,
                "IVF".to_owned(),
                "IVF Header".to_owned(),
            ),
            InputFormat::Flv => (
                InspectTarget::FlvHeader,
                "HDR".to_owned(),
                "FLV Header".to_owned(),
            ),
            other => (
                InspectTarget::RawBytes,
                other.short_label().to_owned(),
                format!("{} Header", other.short_label()),
            ),
        };
        Self::container_bytes(range, target, badge, label)
    }

    fn container_bytes(
        range: Range<usize>,
        target: InspectTarget,
        badge: String,
        label: String,
    ) -> LineageStack {
        LineageStack {
            slots: vec![LineageSlot {
                role: LayerRole::Container,
                active_idx: 0,
                siblings: vec![LineageNode {
                    label,
                    badge,
                    role: LayerRole::Container,
                    byte_range: range.clone(),
                    backing: ByteBacking::StreamSlice {
                        outer_range: range.clone(),
                        layer_range: range,
                    },
                    target,
                    payload_kind: PayloadKind::for_target(target),
                    frame_id: None,
                    packet_id: None,
                    sub_unit_id: None,
                }],
            }],
            active_slot: 0,
        }
    }

    fn resolve_frame_lineage(&self, frame_id: FrameId) -> LineageStack {
        let Some(frame) = self.frame(frame_id) else {
            return LineageStack::default();
        };

        let outer = frame.byte_range.clone();
        let mut slots = Vec::new();
        let grouped_annex_b = self.format.is_annex_b() && frame.packet_ids.len() > 1;

        // Slot 0: outer Container Frame or 1:N Transport Packets
        match self.format {
            _ if grouped_annex_b => {
                // The Annex B reader consumes one start code and one NAL.
                // Passing the whole AU would make all later NALs slice data.
                let siblings = self
                    .packets_of(frame_id)
                    .into_iter()
                    .map(|p| {
                        let mut node = make_packet_node(p, outer.clone(), Some(frame_id));
                        node.role = LayerRole::Frame;
                        node
                    })
                    .collect();
                // Start on the slice or parameter set, not a leading AUD/SEI.
                let active_idx = frame
                    .sub_units
                    .iter()
                    .position(|id| {
                        self.sub_unit(*id).is_some_and(|unit| {
                            !matches!(
                                unit.kind,
                                SubUnitKind::H264Nalu { nal_type: 6 | 9 }
                                    | SubUnitKind::HevcNalu { nal_type: 35..=63 }
                            )
                        })
                    })
                    .unwrap_or(0);
                slots.push(LineageSlot {
                    role: LayerRole::Frame,
                    active_idx,
                    siblings,
                });
            }
            InputFormat::Flv if self.origin != crate::SessionOrigin::LiveTransport => {
                slots.push(LineageSlot {
                    role: LayerRole::Frame,
                    active_idx: 0,
                    siblings: vec![LineageNode {
                        label: format!("FLV Tag #{}", frame.index),
                        badge: "FLV".to_owned(),
                        role: LayerRole::Frame,
                        byte_range: outer.clone(),
                        backing: ByteBacking::StreamSlice {
                            outer_range: outer.clone(),
                            layer_range: outer.clone(),
                        },
                        target: InspectTarget::FlvTag,
                        payload_kind: PayloadKind::Binary,
                        frame_id: Some(frame_id),
                        packet_id: None,
                        sub_unit_id: None,
                    }],
                });
            }
            InputFormat::Pcap | InputFormat::PcapNg => {
                let pkts = self.packets_of(frame_id);
                if !pkts.is_empty() {
                    let siblings: Vec<LineageNode> = pkts
                        .into_iter()
                        .map(|pkt| make_packet_node(pkt, pkt.byte_range.clone(), Some(frame_id)))
                        .collect();
                    slots.push(LineageSlot {
                        role: LayerRole::Transport,
                        active_idx: 0,
                        siblings,
                    });
                } else {
                    slots.push(default_frame_slot(self, frame));
                }
            }
            _ => {
                slots.push(default_frame_slot(self, frame));
            }
        }

        // A grouped Annex B frame already has one packet node per NAL.
        // A duplicate transport slot would break the packet/codec pairing.
        if !grouped_annex_b
            && (self.origin == crate::SessionOrigin::LiveTransport
                || self.format == InputFormat::Mp4)
            && !frame.packet_ids.is_empty()
        {
            let siblings = self
                .packets_of(frame_id)
                .into_iter()
                .map(|pkt| make_packet_node(pkt, pkt.byte_range.clone(), Some(frame_id)))
                .collect::<Vec<_>>();
            if let Some(first) = siblings.first()
                && !slots.iter().any(|slot| slot.role == first.role)
            {
                slots.insert(
                    0,
                    LineageSlot {
                        role: first.role,
                        active_idx: if self.format == InputFormat::Mp4 {
                            siblings.len() - 1
                        } else {
                            0
                        },
                        siblings,
                    },
                );
            }
        }
        if let Some(units) = crate::ingest::pcap::h264_units(self, frame_id) {
            let siblings = units
                .into_iter()
                .enumerate()
                .map(|(i, backing)| {
                    let byte_range = match &backing {
                        ByteBacking::StreamSlice { layer_range, .. } => layer_range.clone(),
                        ByteBacking::Reassembled { bytes, .. }
                        | ByteBacking::Redacted { bytes }
                        | ByteBacking::Http { bytes, .. } => 0..bytes.len(),
                    };
                    LineageNode {
                        label: format!("H.264 NAL #{} ({}B)", i, byte_range.len()),
                        badge: "AVC".into(),
                        role: LayerRole::CodecUnit,
                        byte_range,
                        backing,
                        target: InspectTarget::H264Nalu,
                        payload_kind: PayloadKind::EbspNal,
                        frame_id: Some(frame_id),
                        packet_id: None,
                        sub_unit_id: None,
                    }
                })
                .collect();
            slots.push(LineageSlot {
                role: LayerRole::CodecUnit,
                active_idx: 0,
                siblings,
            });
        }
        // Packet records already appear in the transport slot.

        let inner_subs: Vec<_> = self
            .sub_units_of(frame_id)
            .into_iter()
            .filter(|s| {
                s.inspect_target != InspectTarget::FlvTag
                    && !matches!(s.kind, SubUnitKind::RtpPacket { .. })
            })
            .collect();
        // An ADTS frame and its sole indexed unit describe the same bytes.
        // Keep both navigation IDs on one layer.
        if let [sub] = inner_subs.as_slice()
            && let Some(slot) = slots.last_mut()
            && slot.role == LayerRole::Frame
            && let [node] = slot.siblings.as_mut_slice()
            && node.target == sub.inspect_target
            && node.byte_range == sub.byte_range
            && node.target != InspectTarget::RawBytes
        {
            node.sub_unit_id = Some(sub.id);
            node.badge = sub_unit_badge(&sub.kind).to_owned();
            node.label.clone_from(&sub.label);
        } else if !inner_subs.is_empty() {
            let role = match frame.kind {
                FrameKind::Config => LayerRole::CodecConfig,
                FrameKind::Script if self.format.is_annex_b() => LayerRole::CodecUnit,
                FrameKind::Signaling | FrameKind::Script => LayerRole::Signaling,
                _ => LayerRole::CodecUnit,
            };
            // Keep explicit sub-unit navigation intact. For a frame selection,
            // start on the indexed slice even when AUD/SEI or SPS/PPS precede it.
            let active_idx = if grouped_annex_b {
                slots[0].active_idx
            } else {
                self.picture_references(frame_id)
                    .and_then(|picture| picture.slices.first())
                    .and_then(|slice| inner_subs.iter().position(|s| s.id == slice.sub_unit_id))
                    .unwrap_or(0)
            };
            let siblings = inner_subs
                .into_iter()
                .enumerate()
                .map(|(i, sub)| LineageNode {
                    label: sub.label.clone(),
                    badge: sub_unit_badge(&sub.kind).to_owned(),
                    role,
                    byte_range: sub.byte_range.clone(),
                    backing: ByteBacking::StreamSlice {
                        outer_range: outer.clone(),
                        layer_range: sub.byte_range.clone(),
                    },
                    target: sub.inspect_target,
                    payload_kind: PayloadKind::for_target(sub.inspect_target),
                    frame_id: Some(frame_id),
                    packet_id: if grouped_annex_b {
                        frame.packet_ids.get(i).copied()
                    } else {
                        None
                    },
                    sub_unit_id: Some(sub.id),
                })
                .collect();
            slots.push(LineageSlot {
                role,
                active_idx,
                siblings,
            });
        }

        // Framed elementary streams already contain the nested codec tree.
        // Start at the complete frame unless the caller selected a sub-unit.
        let active_slot = if self.format == InputFormat::Mp4 {
            slots
                .iter()
                .position(|slot| slot.role == LayerRole::Frame)
                .unwrap_or(0)
        } else if self.format.is_annex_b() || self.format == InputFormat::Ivf {
            0
        } else {
            slots.len().saturating_sub(1)
        };
        LineageStack { slots, active_slot }
    }
}

fn make_packet_node(
    pkt: &crate::model::PacketRecord,
    outer: Range<usize>,
    frame_id: Option<FrameId>,
) -> LineageNode {
    let outer_range = if outer.is_empty() {
        pkt.byte_range.clone()
    } else {
        outer
    };
    LineageNode {
        label: if pkt.inspect_target == InspectTarget::IsobmffBox {
            pkt.summary.clone()
        } else {
            format!("{} #{}", pkt.protocol, pkt.index)
        },
        badge: pkt.protocol.clone(),
        role: if pkt.inspect_target == InspectTarget::IsobmffBox {
            LayerRole::Container
        } else {
            LayerRole::Transport
        },
        byte_range: pkt.byte_range.clone(),
        backing: ByteBacking::StreamSlice {
            outer_range,
            layer_range: pkt.byte_range.clone(),
        },
        target: pkt.inspect_target,
        payload_kind: PayloadKind::for_target(pkt.inspect_target),
        frame_id,
        packet_id: Some(pkt.id),
        sub_unit_id: None,
    }
}

fn default_frame_slot(session: &AnalysisSession, frame: &crate::model::MediaFrame) -> LineageSlot {
    let packet = match frame.packet_ids.as_slice() {
        [id] => session.packet(*id).filter(|p| {
            p.byte_range == frame.byte_range
                && matches!(
                    p.inspect_target,
                    InspectTarget::AnnexB | InspectTarget::IvfFrame | InspectTarget::AacAdtsFrame
                )
        }),
        _ => None,
    };
    LineageSlot {
        role: LayerRole::Frame,
        active_idx: 0,
        siblings: vec![LineageNode {
            label: format!("Frame #{}", frame.index),
            badge: frame.codec.short_name().to_owned(),
            role: LayerRole::Frame,
            byte_range: frame.byte_range.clone(),
            backing: ByteBacking::StreamSlice {
                outer_range: frame.byte_range.clone(),
                layer_range: frame.byte_range.clone(),
            },
            target: if session.format == InputFormat::Mp4 {
                session.mp4_inspect_target(frame)
            } else {
                packet.map_or(InspectTarget::RawBytes, |p| p.inspect_target)
            },
            payload_kind: PayloadKind::Binary,
            frame_id: Some(frame.id),
            packet_id: packet.map(|p| p.id),
            sub_unit_id: None,
        }],
    }
}
