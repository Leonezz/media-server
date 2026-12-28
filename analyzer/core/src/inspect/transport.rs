//! Mount verified packet spans under a transport payload chosen by the
//! inspector. Expansion never alters the source coordinates.
use std::{borrow::Cow, collections::HashSet, ops::Range};

use wire_codec::{BitCoding, BitSpan, FieldSpec, NodeId, NodeStatus, SyntaxNode, SyntaxValue};

use crate::{AnalysisSession, ByteBacking, FrameId, PacketId, WireDirection};

use super::InspectView;

#[derive(Clone, Debug)]
pub struct TransportPayload {
    packet: FieldSpec,
    node: NodeId,
    indexed_end: usize,
    expanded: HashSet<NodeId>,
}

impl TransportPayload {
    pub(super) fn remap(&mut self, ids: &[Option<NodeId>]) {
        // The transport root is always an ancestor of any contextual field.
        self.node = ids[self.node.index()].expect("retained transport payload");
        self.expanded = self
            .expanded
            .iter()
            .filter_map(|id| ids[id.index()])
            .collect();
    }

    pub fn new(node: NodeId, packet: FieldSpec) -> Self {
        Self {
            node,
            packet,
            indexed_end: 0,
            expanded: HashSet::new(),
        }
    }
}

impl InspectView {
    /// Direct payload field even when no media packet has completed yet.
    pub fn transport_payload(&self) -> Option<NodeId> {
        self.transport.as_ref().map(|payload| payload.node)
    }

    /// Append newly completed packet spans without renumbering any previously
    /// selected or expanded nodes. Gaps like PreviousTagSize stay on the data
    /// field, as does the FLV preamble.
    pub fn append_transport_packets(&mut self, session: &AnalysisSession, from: usize) -> bool {
        let Some(payload) = self.transport.as_mut() else {
            return false;
        };
        let ByteBacking::Transport {
            transport_id, kind, ..
        } = self.backing
        else {
            return false;
        };
        if self.snapshot.source_id != session.source_id {
            return false;
        }
        let packets = session.transport_packet_range(transport_id);
        let first = packets.start.max(from).max(payload.indexed_end);
        if first >= packets.end {
            return false;
        }
        let Some(wire) = session
            .transport_event(transport_id)
            .and_then(|e| e.wire.as_ref())
        else {
            return false;
        };
        let data = &self.tree.nodes[payload.node.index()];
        if wire.kind != kind
            || data.span.byte_range() != wire.data_range
            || (!std::ptr::eq(wire.bytes.as_ref(), self.raw_bytes.as_ref())
                && wire.bytes != self.raw_bytes)
        {
            return false;
        }
        let depth = data.depth + 1;
        let before = self.tree.nodes.len();
        self.tree.nodes.reserve(packets.end - first);
        payload.indexed_end = packets.end;
        for packet in session.packets.range(first..packets.end) {
            let Some(local) = session.verified_packet_overlap(wire, packet) else {
                continue;
            };
            // Complete packets use a lazy group. A split tag or box keeps
            // its actual extent here and opens a branch in media coordinates.
            let (coding, value, meaning) = if local.len() == packet.byte_range.len() {
                let protocol = session.packet_label(packet);
                (BitCoding::Group, SyntaxValue::Group, protocol)
            } else {
                (
                    BitCoding::Blob,
                    SyntaxValue::BytesRange {
                        start: local.start as u32,
                        len: local.len() as u32,
                    },
                    Cow::Owned(format!("{} · partial", session.packet_label(packet))),
                )
            };
            self.tree.nodes.push(SyntaxNode {
                id: NodeId(self.tree.nodes.len() as u32),
                parent: Some(payload.node),
                depth,
                desc: payload.packet.descriptor(),
                index: Some(packet.id.0),
                span: BitSpan::from_byte_range(local.start, local.end),
                coding,
                value,
                meaning: Some(meaning),
                status: NodeStatus::Ok,
            });
        }
        self.tree.nodes.len() != before
    }

    /// Packet ID and completeness for a packet node directly under a transport payload.
    /// Completeness stays true after the tag has been expanded.
    pub fn transport_packet(&self, node: NodeId) -> Option<(PacketId, bool)> {
        let packet = self.tree.get(node)?;
        if packet.parent? != self.transport_payload()?
            || packet.desc != self.transport.as_ref()?.packet.descriptor()
        {
            return None;
        }
        Some((PacketId(packet.index?), packet.coding == BitCoding::Group))
    }

    /// Resolve a packet row or a descendant by ancestry, never by a coincident offset.
    pub fn enclosing_transport_packet(&self, mut id: NodeId) -> Option<(NodeId, PacketId)> {
        let payload = self.transport_payload()?;
        for _ in 0..=self.tree.get(id)?.depth {
            let parent = self.tree.get(id)?.parent?;
            if parent == payload {
                return self.transport_packet(id).map(|(packet, _)| (id, packet));
            }
            id = parent;
        }
        None
    }

    /// Only full rows verified by `append_transport_packets` can be expanded.
    /// Reuse that verification instead of comparing packet bytes for every field.
    pub(super) fn mounted_media_range(
        &self,
        session: &AnalysisSession,
        frame: FrameId,
        field: &SyntaxNode,
    ) -> Option<Range<usize>> {
        let ByteBacking::Transport {
            transport_id, kind, ..
        } = self.backing
        else {
            return None;
        };
        let (row, id) = self.enclosing_transport_packet(field.id)?;
        if !session.supports_wire_mapping()
            || !self.transport.as_ref()?.expanded.contains(&row)
            || !session.frame(frame)?.packet_ids.contains(&id)
        {
            return None;
        }
        let packet = session.packet(id)?;
        let wire = session.transport_event(transport_id)?.wire.as_ref()?;
        let local = self.tree.get(row)?.span.byte_range();
        let range = field.span.byte_range();
        if kind.direction != WireDirection::Rx
            || wire.kind != kind
            || wire.packet_overlap(packet)? != local
            || local.len() != packet.byte_range.len()
            || range.start < local.start
            || range.end > local.end
        {
            return None;
        }
        let start = wire.media_offset(range.start)?;
        Some(start..start.checked_add(range.len())?)
    }

    /// Only packets whose bytes were verified against the captured payload.
    pub fn transport_packet_nodes(&self) -> impl Iterator<Item = (NodeId, PacketId)> + '_ {
        self.tree
            .nodes
            .iter()
            .filter_map(|node| self.transport_packet(node.id).map(|(id, _)| (node.id, id)))
    }

    /// Use the same demux and codec context as standalone packet inspection,
    /// then translate the entire tree into this record's wire coordinates.
    pub fn expand_transport_packet(&mut self, session: &AnalysisSession, node: NodeId) -> bool {
        self.append_record_syntax(|view| view.mount_transport_packet(session, node))
    }

    fn mount_transport_packet(&mut self, session: &AnalysisSession, node: NodeId) -> bool {
        let Some((id, true)) = self.transport_packet(node) else {
            return false;
        };
        let Some(payload) = &mut self.transport else {
            return false;
        };
        if self.snapshot.source_id != session.source_id || payload.expanded.contains(&node) {
            return false;
        }
        let Some(packet) = session.packet(id) else {
            return false;
        };
        let span = self.tree.nodes[node.index()].span;
        let backing = ByteBacking::StreamSlice {
            layer_range: packet.byte_range.clone(),
            outer_range: packet.byte_range.clone(),
        };
        let Ok(child) = super::inspect_target_bytes(
            session,
            packet.inspect_target,
            &packet.summary,
            backing,
            packet.frame_id,
        ) else {
            return false;
        };
        if child.raw_bytes.len() != span.byte_range().len()
            || self
                .tree
                .mount_subtree(node, span.start.byte, child.tree)
                .is_none()
        {
            return false;
        }
        payload.expanded.insert(node)
    }
}
