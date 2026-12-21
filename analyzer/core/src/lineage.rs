use std::ops::Range;

use serde::{Deserialize, Serialize};
use tokio_util::bytes::Bytes;

use crate::model::{
    AnalysisSession, DiagnosticId, FrameId, InspectTarget, PacketId, SignalingId, SubUnitId,
    TrackId, TransportId, WirePart,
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
    /// A codec or field transformation has a distinct local address space.
    Decoded { bytes: Bytes },
    /// UTF-8 bytes of a sanitized control transcript. Offsets are local to this
    /// text and have no mapping to the wire or the exported media source.
    Redacted { bytes: Bytes },
    /// Exact bytes of this part, with offsets relative to the part itself.
    Transport {
        transport_id: TransportId,
        kind: &'static WirePart,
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
            Self::Decoded { bytes } => f
                .debug_struct("Decoded")
                .field("len", &bytes.len())
                .finish(),
            Self::Redacted { bytes } => f
                .debug_struct("Redacted")
                .field("len", &bytes.len())
                .finish(),
            Self::Transport {
                transport_id,
                kind,
                bytes,
            } => f
                .debug_struct("Transport")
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
    pub fn single(node: LineageNode) -> Self {
        Self {
            role: node.role,
            active_idx: 0,
            siblings: vec![node],
        }
    }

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
            self.align_packet_units();
        }
    }

    /// An Annex B packet is exactly one framed NAL. Keep the two views
    /// paired so changing layers preserves the selected bytes within an AU.
    pub fn align_packet_units(&mut self) {
        if let [packets, nalus] = self.slots.as_mut_slice()
            && packets.siblings.len() == nalus.siblings.len()
            && packets.siblings.iter().zip(&nalus.siblings).all(|(p, u)| {
                p.packet_id.is_some() && p.packet_id == u.packet_id && u.sub_unit_id.is_some()
            })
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
        if let Some(provider) = self.queries().lineage() {
            return provider.resolve(self, anchor, frame);
        }
        self.raw_lineage_for(anchor, frame)
    }

    pub fn raw_lineage(&self, anchor: EntityAnchor) -> LineageStack {
        self.raw_lineage_for(anchor, None)
    }
    fn raw_lineage_for(&self, anchor: EntityAnchor, hint: Option<FrameId>) -> LineageStack {
        let selected = match anchor {
            EntityAnchor::Packet(id) => self.packet(id).and_then(|p| {
                hint.filter(|f| p.all_frame_ids().any(|v| v == *f))
                    .or(p.frame_id)
            }),
            EntityAnchor::Frame(id) => Some(id),
            EntityAnchor::SubUnit(id) => self.sub_unit(id).map(|u| u.frame_id),
            _ => None,
        };
        let mut stack = LineageStack::default();
        if let Some(frame) = selected.and_then(|id| self.frame(id)) {
            let mut add = |items: &mut dyn Iterator<Item = EntityAnchor>| {
                let mut active = None;
                let mut nodes = Vec::new();
                for item in items {
                    if let Some(node) = self.raw_node(item) {
                        if item == anchor {
                            active = Some(nodes.len())
                        }
                        nodes.push(node);
                    }
                }
                if let Some(first) = nodes.first() {
                    if active.is_some() {
                        stack.active_slot = stack.slots.len()
                    }
                    stack.slots.push(LineageSlot {
                        role: first.role,
                        active_idx: active.unwrap_or(0),
                        siblings: nodes,
                    });
                }
            };
            add(&mut frame.packet_ids.iter().copied().map(EntityAnchor::Packet));
            add(&mut std::iter::once(EntityAnchor::Frame(frame.id)));
            add(&mut frame.sub_units.iter().copied().map(EntityAnchor::SubUnit));
        }
        if stack.slots.is_empty()
            && let Some(node) = self.raw_node(anchor)
        {
            stack.slots.push(LineageSlot::single(node));
        }
        stack
    }
    fn raw_node(&self, anchor: EntityAnchor) -> Option<LineageNode> {
        let (role, range, frame_id, packet_id, sub_unit_id) = match anchor {
            EntityAnchor::Frame(id) if self.frame(id).is_some() => (
                LayerRole::Frame,
                self.frames[id.0 as usize].byte_range.clone(),
                Some(id),
                None,
                None,
            ),
            EntityAnchor::Packet(id) if self.packet(id).is_some() => (
                LayerRole::Container,
                self.packets[id.0 as usize].byte_range.clone(),
                None,
                Some(id),
                None,
            ),
            EntityAnchor::SubUnit(id) if self.sub_unit(id).is_some() => {
                let unit = &self.sub_units[id.0 as usize];
                (
                    LayerRole::CodecUnit,
                    unit.byte_range.clone(),
                    Some(unit.frame_id),
                    None,
                    Some(id),
                )
            }
            EntityAnchor::ContainerHeader if self.container_header_range.is_some() => (
                LayerRole::Container,
                self.container_header_range.clone().unwrap_or_default(),
                None,
                None,
                None,
            ),
            EntityAnchor::SourceBytes(at) if at < self.source.len() => (
                LayerRole::Container,
                at..at.saturating_add(4096).min(self.source.len()),
                None,
                None,
                None,
            ),
            _ => return None,
        };
        if range.start > range.end || range.end > self.source.len() {
            return None;
        }
        let target = if let Some(id) = sub_unit_id {
            self.sub_unit(id)?.inspect_target
        } else if let Some(id) = packet_id {
            self.packet(id)?.inspect_target
        } else {
            InspectTarget::RawBytes
        };
        let node = LineageNode {
            label: role.label().into(),
            badge: "RAW".into(),
            role,
            byte_range: range.clone(),
            backing: ByteBacking::StreamSlice {
                layer_range: range.clone(),
                outer_range: range,
            },
            target,
            payload_kind: self.syntax_profile(target).payload,
            frame_id,
            packet_id,
            sub_unit_id,
        };
        Some(node)
    }
}

pub trait LineageProvider {
    fn resolve(
        &self,
        session: &AnalysisSession,
        anchor: EntityAnchor,
        frame: Option<FrameId>,
    ) -> LineageStack;
}
