use std::sync::Arc;

use analyzer_core::{
    AnalysisSession, ByteBacking, DiagnosticId, EntityAnchor, FrameId, InspectTarget, LayerRole,
    LineageNode, LineageStack, PacketId, SessionOrigin, SignalingId, SubUnitId,
    inspect_lineage_node,
};
use wire_codec::{BitHit, BitPos, NodeId};

use super::SessionState;
use crate::{
    AppEffect, InspectorDataMode, InspectorTab, ListViewTab, NavEntry, TransportView,
    project_stage_data,
};

/// All entity IDs here are resolved together from the same anchor. Slot changes only
/// adjust the inspected layer within that entity.
pub struct SelectionState {
    pub anchor: EntityAnchor,
    pub selected_frame: Option<FrameId>,
    pub selected_packet: Option<PacketId>,
    pub selected_sub_unit: Option<SubUnitId>,
    pub selected_signaling: Option<SignalingId>,
    pub selected_issue: Option<DiagnosticId>,
    pub selected_node_id: Option<NodeId>,
    /// Byte picked in the current inspection buffer, including within a large field.
    pub selected_byte_offset: Option<usize>,
    pub lineage_stack: LineageStack,
    pub preferred_role: LayerRole,
}

impl SelectionState {
    pub(super) fn resolve(
        session: &AnalysisSession,
        anchor: EntityAnchor,
        mut preferred_role: LayerRole,
    ) -> Self {
        let mut lineage_stack = session.resolve_lineage(anchor);
        if matches!(anchor, EntityAnchor::Frame(_)) {
            lineage_stack.select_preferred_role(preferred_role);
        }
        let active = lineage_stack.active_node();
        if matches!(anchor, EntityAnchor::Packet(_) | EntityAnchor::SubUnit(_))
            && let Some(node) = active
        {
            preferred_role = node.role;
        }
        let selected_issue = match anchor {
            EntityAnchor::Issue(id) => Some(id),
            _ => None,
        };
        let issue = selected_issue.and_then(|id| session.diagnostics.get(id.0 as usize));
        let selected_frame = match anchor {
            EntityAnchor::Frame(id) => Some(id),
            EntityAnchor::ContainerHeader => None,
            EntityAnchor::SubUnit(id) => session.sub_unit(id).map(|unit| unit.frame_id),
            EntityAnchor::Packet(id) => session.packet(id).and_then(|packet| packet.frame_id),
            _ => issue
                .and_then(|d| d.frame_id)
                .or_else(|| active.and_then(|n| n.frame_id)),
        };
        Self {
            anchor,
            selected_frame,
            selected_packet: match anchor {
                EntityAnchor::Packet(id) => Some(id),
                EntityAnchor::SubUnit(_) if session.format.is_annex_b() => {
                    active.and_then(|n| n.packet_id)
                }
                _ => issue.and_then(|d| d.packet_id),
            },
            selected_sub_unit: match anchor {
                EntityAnchor::SubUnit(id) => Some(id),
                _ => None,
            },
            selected_signaling: match anchor {
                EntityAnchor::Signaling(id) => Some(id),
                _ => None,
            },
            selected_issue,
            selected_node_id: None,
            selected_byte_offset: None,
            lineage_stack,
            preferred_role,
        }
    }

    /// Late packet links may prepend a transport slot or change the order of siblings.
    /// Restore the actual entity, not the previous slot or sibling index.
    pub(super) fn restore_layer(&mut self, previous: &Self) {
        let Some(active) = previous.lineage_stack.active_node() else {
            return;
        };
        for (idx, slot) in self.lineage_stack.slots.iter().enumerate() {
            if slot.role == active.role
                && let Some(sibling) = slot.siblings.iter().position(|node| {
                    node.packet_id == active.packet_id
                        && node.sub_unit_id == active.sub_unit_id
                        && node.target == active.target
                        && node.backing == active.backing
                })
            {
                // Use the same navigation as the inspector so a restored
                // Annex B NAL also selects its enclosing packet (and vice versa).
                let delta = sibling as isize - slot.active_idx as isize;
                self.lineage_stack.step_sibling(idx, delta);
                self.preferred_role = previous.preferred_role;
                if active.packet_id.is_some() {
                    self.selected_packet = previous.selected_packet;
                }
                if active.sub_unit_id.is_some() || active.target == InspectTarget::AnnexB {
                    self.selected_sub_unit = previous.selected_sub_unit;
                }
                break;
            }
        }
    }

    pub(super) fn inspect_root(&self) -> Option<&LineageNode> {
        let active = self.lineage_stack.active_node()?;
        Some(
            self.lineage_stack
                .slots
                .first()
                .and_then(|s| s.active_node())
                .filter(|outer| {
                    outer.target.embeds_sub_units()
                        && outer.byte_range.start <= active.byte_range.start
                        && active.byte_range.end <= outer.byte_range.end
                })
                .unwrap_or(active),
        )
    }

    pub(super) fn nav_entry(&self) -> NavEntry {
        let codec_unit = self
            .lineage_stack
            .slots
            .iter()
            .find(|slot| slot.role == LayerRole::CodecUnit && slot.siblings.len() > 1)
            .and_then(|slot| slot.active_node()?.sub_unit_id)
            // An issue can open its packet without changing the user's preferred
            // depth. Only explicit layer choices should override that default.
            .filter(|_| {
                self.lineage_stack
                    .active_node()
                    .is_some_and(|n| n.role == self.preferred_role)
            });
        NavEntry {
            anchor: self.anchor,
            role: self.preferred_role,
            codec_unit,
        }
    }

    fn restore_codec_unit(&mut self, id: SubUnitId, role: LayerRole) {
        let stack = &mut self.lineage_stack;
        for (index, slot) in stack.slots.iter().enumerate() {
            if slot.role == LayerRole::CodecUnit
                && let Some(sibling) = slot.siblings.iter().position(|n| n.sub_unit_id == Some(id))
            {
                let delta = sibling as isize - slot.active_idx as isize;
                if delta != 0 || stack.active_node().is_some_and(|n| n.role != role) {
                    // Align the enclosing Annex B packet even when restoring the outer layer.
                    stack.step_sibling(index, delta);
                    stack.select_preferred_role(role);
                    self.use_active_layer();
                }
                break;
            }
        }
    }

    fn use_active_layer(&mut self) {
        if let Some(node) = self.lineage_stack.active_node() {
            self.preferred_role = node.role;
            self.selected_packet = node.packet_id;
            self.selected_sub_unit = node.sub_unit_id;
        }
    }
}

impl SessionState {
    pub fn snapshot_current_watches(&mut self) {
        self.prev_watch_values.clear();
        let Some(view) = &self.inspect_view else {
            return;
        };
        for path in &self.watched_fields {
            if let Some(node) = view.tree.find_by_path(path) {
                self.prev_watch_values
                    .insert(path.clone(), node.formatted_value());
            }
        }
    }

    /// Hiding a retained HTTP layer changes the view only. Switch an active
    /// HTTP field to its corresponding FLV byte where one exists.
    pub(crate) fn set_strip_transport(&mut self, strip: bool) -> Vec<AppEffect> {
        if self.session.origin != SessionOrigin::ReconstructedFlv
            || self.transport_view == TransportView::NotCaptured
            || self.session.transport.is_empty()
        {
            return Vec::new();
        }
        self.transport_view = if strip {
            TransportView::MediaOnly
        } else {
            TransportView::Full
        };
        self.navigation.history.hide_transport = strip;
        if !strip {
            return Vec::new();
        }
        if self.list_tab == ListViewTab::Transport {
            self.list_tab = ListViewTab::Packets;
        }
        let EntityAnchor::Transport(id) = self.selection.anchor else {
            return Vec::new();
        };
        let local = self.selection.selected_byte_offset.or_else(|| {
            let view = self.inspect_view.as_ref()?;
            let node = view.tree.get(self.selection.selected_node_id?)?;
            Some(node.span.byte_range().start)
        });
        let mapped = local.and_then(|byte| {
            let packet = self.session.transport_packet_at(id, byte)?;
            let http = self.session.transport_event(id)?.http.as_ref()?;
            Some((
                packet.id,
                http.media_offset(byte)? - packet.byte_range.start,
            ))
        });
        let anchor = mapped
            .map(|(pid, _)| pid)
            .or_else(|| {
                let view = self.inspect_view.as_ref()?;
                view.transport_packet_nodes().next().map(|(_, pid)| pid)
            })
            .map_or(EntityAnchor::ContainerHeader, EntityAnchor::Packet);
        self.list_tab = ListViewTab::Packets;
        let effects = self.select_anchor(anchor, false);
        if let Some((_, offset)) = mapped {
            self.select_byte_offset(offset);
        }
        effects
    }

    /// Resolve a new anchor atomically. User navigation pins the current live position.
    pub fn select_anchor(&mut self, anchor: EntityAnchor, record_history: bool) -> Vec<AppEffect> {
        let entry = NavEntry {
            anchor,
            role: self.selection.preferred_role,
            codec_unit: None,
        };
        self.select_entry(&entry, record_history)
    }

    pub(super) fn select_entry(
        &mut self,
        entry: &NavEntry,
        record_history: bool,
    ) -> Vec<AppEffect> {
        let anchor = entry.anchor;
        if self.transport_view != TransportView::Full
            && matches!(anchor, EntityAnchor::Transport(_))
        {
            return Vec::new();
        }
        if record_history {
            self.live.following = false;
            if self.selection.anchor != anchor {
                self.navigation.history.push(self.selection.nav_entry());
            }
        }
        self.snapshot_current_watches();
        self.selection = SelectionState::resolve(&self.session, anchor, entry.role);
        if let Some(id) = entry.codec_unit {
            self.selection.restore_codec_unit(id, entry.role);
        }
        // Explicit drill-downs reveal their destination. Ordinary frame navigation
        // preserves the inspector the user is working in.
        match anchor {
            EntityAnchor::Issue(_) => self.inspector_tab = InspectorTab::Problems,
            EntityAnchor::SubUnit(_)
            | EntityAnchor::TrackConfig(_)
            | EntityAnchor::Transport(_) => {
                self.inspector_tab = InspectorTab::SyntaxHex;
            }
            _ => {}
        }
        self.filter.update_cursor(self.selection.selected_frame);
        self.stage_data = project_stage_data(&self.session, anchor);
        self.inspector_data_mode = InspectorDataMode::Auto;
        self.refresh_inspect_view();
        self.request_selected_decode()
    }

    pub fn refresh_inspect_view(&mut self) {
        self.watched_fields.clear();
        self.selection.selected_node_id = None;
        self.selection.selected_byte_offset = None;
        let Some(active_node) = self.selection.lineage_stack.active_node().cloned() else {
            self.inspect_view = None;
            self.inspect_error = None;
            return;
        };

        let root_node = self.selection.inspect_root().unwrap_or(&active_node);
        match inspect_lineage_node(&self.session, root_node) {
            Ok(view) => {
                let mut picked = view.tree.nodes.first().map(|n| n.id);
                if active_node.byte_range != root_node.byte_range
                    && active_node.byte_range.start >= root_node.byte_range.start
                    && active_node.byte_range.end <= root_node.byte_range.end
                {
                    let rel_start = active_node.byte_range.start - root_node.byte_range.start;
                    let rel_end = active_node.byte_range.end - root_node.byte_range.start;
                    let target_range = rel_start..rel_end;
                    if let Some(exact) = view
                        .tree
                        .nodes
                        .iter()
                        .filter(|n| n.span.byte_range() == target_range)
                        .max_by_key(|n| (n.depth, n.id.0))
                    {
                        picked = Some(exact.id);
                    } else if let Some(hit_id) = match view
                        .tree
                        .node_at_bit(wire_codec::BitPos::from_byte(rel_start))
                    {
                        wire_codec::BitHit::Node(id) => Some(id),
                        wire_codec::BitHit::EmulationPreventionByte { enclosing_node, .. } => {
                            enclosing_node
                        }
                        wire_codec::BitHit::None => None,
                    } {
                        picked = Some(hit_id);
                    }
                }
                if let Some(id) = picked {
                    for anc_id in view.tree.ancestors_and_self(id) {
                        let path = view.tree.node_path(anc_id);
                        self.collapsed_paths.remove(&(view.target, path));
                    }
                }
                self.selection.selected_node_id = picked;
                self.inspect_error = view.error_message.clone();
                if self
                    .inspect_view
                    .as_ref()
                    .is_none_or(|old| old.target != view.target)
                {
                    self.prev_watch_values.clear();
                }
                // Open a new record at its HTTP framing. A byte pick or an explicit
                // disclosure reveals the packet list inside the payload.
                if let Some(payload) = view.transport_payload() {
                    self.collapsed_paths
                        .insert((view.target, view.tree.node_path(payload)));
                }
                self.inspect_view = Some(Arc::new(view));
                self.refresh_watches();
            }
            Err(err) => {
                self.inspect_view = None;
                self.inspect_error = Some(err.to_string());
            }
        }
    }

    pub fn select_lineage_slot(&mut self, slot_idx: usize) {
        self.selection.lineage_stack.select_slot(slot_idx);
        self.inspect_active_layer();
    }

    pub fn step_lineage_sibling(&mut self, slot_idx: usize, delta: isize) {
        self.selection.lineage_stack.step_sibling(slot_idx, delta);
        self.inspect_active_layer();
    }

    fn inspect_active_layer(&mut self) {
        self.snapshot_current_watches();
        self.live.following = false;
        self.selection.use_active_layer();
        self.inspector_data_mode = InspectorDataMode::Auto;
        self.refresh_inspect_view();
    }

    pub(crate) fn reveal_transport_payload(&mut self) {
        let Some(view) = &self.inspect_view else {
            return;
        };
        let Some(id) = view.transport_payload() else {
            return;
        };
        self.collapsed_paths
            .remove(&(view.target, view.tree.node_path(id)));
        self.select_syntax_node(id);
    }

    /// Only parse the chosen complete tag. Its mounted spans and all existing
    /// node IDs remain in the HTTP buffer, so Hex does not switch sources.
    pub(crate) fn expand_transport_packet(&mut self, id: NodeId) -> bool {
        let Some(view) = &mut self.inspect_view else {
            return false;
        };
        if !matches!(view.transport_packet(id), Some((_, true))) {
            return false;
        }
        if !Arc::make_mut(view).expand_transport_packet(id) {
            return false;
        }
        self.collapsed_paths
            .remove(&(view.target, view.tree.node_path(id)));
        self.select_syntax_node(id);
        self.refresh_watches();
        true
    }

    pub fn is_path_collapsed(&self, target: InspectTarget, path: &str) -> bool {
        self.collapsed_paths
            .iter()
            .any(|(t, p)| *t == target && p == path)
    }

    pub fn toggle_path_collapsed(&mut self, target: InspectTarget, path: String) {
        let key = (target, path);
        if self.collapsed_paths.remove(&key) {
            // Bring newly revealed packets into view even when chunk_data
            // was the last visible row of a long HTTP record.
            if let Some(view) = &self.inspect_view
                && view.target == target
                && let Some(payload) = view.transport_payload()
                && view.tree.node_path(payload) == key.1
            {
                self.select_syntax_node(payload);
            }
        } else {
            // Folding the selected field's parent must not leave a hidden cursor.
            if let Some(view) = &self.inspect_view
                && view.target == target
                && let Some(selected) = self.selection.selected_node_id
                && let Some(parent) = view
                    .tree
                    .ancestors_and_self(selected)
                    .into_iter()
                    .find(|&id| id != selected && view.tree.node_path(id) == key.1)
            {
                self.select_syntax_node(parent);
            }
            self.collapsed_paths.insert(key);
        }
    }

    /// The keyboard cursor and the rendered tree share the same pre-order, including
    /// subtrees mounted after the outer parser has finished.
    pub fn visible_syntax_nodes(&self) -> Vec<NodeId> {
        let Some(view) = &self.inspect_view else {
            return Vec::new();
        };
        let mut ids = view.tree.preorder_ids();
        if !self.collapsed_paths.is_empty() {
            let mut folded_depth = None;
            ids.retain(|&id| {
                let node = &view.tree.nodes[id.index()];
                if folded_depth.is_some_and(|depth| node.depth > depth) {
                    return false;
                }
                folded_depth = self
                    .is_path_collapsed(view.target, &view.tree.node_path(id))
                    .then_some(node.depth);
                true
            });
        }
        ids
    }

    pub(crate) fn step_syntax_node(&mut self, forward: bool) -> Option<NodeId> {
        let ids = self.visible_syntax_nodes();
        let cursor = ids
            .iter()
            .position(|id| Some(*id) == self.selection.selected_node_id);
        let index = match cursor {
            None => 0,
            Some(i) if forward => i + 1,
            Some(i) => i.checked_sub(1)?,
        };
        self.select_syntax_node(*ids.get(index)?)
    }

    pub(crate) fn select_syntax_node(&mut self, id: NodeId) -> Option<NodeId> {
        let view = self.inspect_view.as_ref()?;
        let node = view.tree.get(id)?;
        if let Some(parent) = node.parent {
            for ancestor in view.tree.ancestors_and_self(parent) {
                self.collapsed_paths
                    .remove(&(view.target, view.tree.node_path(ancestor)));
            }
        }
        self.live.following = false;
        self.selection.selected_node_id = Some(id);
        self.selection.selected_byte_offset = None;
        Some(id)
    }

    pub fn select_byte_offset(&mut self, byte_idx: usize) -> Option<NodeId> {
        self.select_bit(BitPos::new(byte_idx.try_into().ok()?, 0))
    }

    /// A byte-range action can refer to a container with a more specific field
    /// at its first byte. Prefer the whole matching span for this action.
    pub(crate) fn inspect_byte_range(&mut self, range: std::ops::Range<usize>) -> Option<NodeId> {
        let view = self.inspect_view.as_ref()?;
        if range.is_empty() || range.end > view.raw_bytes.len() {
            return None;
        }
        let exact = view
            .tree
            .nodes
            .iter()
            .filter(|node| node.span.byte_range() == range)
            .max_by_key(|node| {
                (
                    matches!(node.value, wire_codec::SyntaxValue::BytesRange { .. }),
                    node.depth,
                )
            })
            .map(|node| node.id);
        let id = match exact {
            Some(id) => self.select_syntax_node(id)?,
            None => self.select_byte_offset(range.start)?,
        };
        self.selection.selected_byte_offset = Some(range.start);
        self.inspector_data_mode = InspectorDataMode::ForceHex;
        Some(id)
    }

    pub(crate) fn select_bit(&mut self, pos: BitPos) -> Option<NodeId> {
        let byte_idx = pos.byte as usize;
        let view = self.inspect_view.as_ref()?;
        if pos.bit >= 8 || byte_idx >= view.raw_bytes.len() {
            return None;
        }
        let hit = match view.tree.node_at_bit(pos) {
            BitHit::Node(id) => Some(id),
            BitHit::EmulationPreventionByte { enclosing_node, .. } => enclosing_node,
            BitHit::None => view
                .tree
                .nodes
                .iter()
                .filter(|n| n.span.byte_range().contains(&byte_idx))
                .max_by_key(|n| (n.depth, n.id.0))
                .or_else(|| view.tree.root())
                .map(|n| n.id),
        };
        let id = self.select_syntax_node(hit?)?;
        self.selection.selected_byte_offset = Some(byte_idx);
        Some(id)
    }

    /// Resolve a stream-absolute byte offset across the active `InspectView` or surrounding
    /// container header / frame / packet, jumping selection if needed and selecting the node
    /// covering that byte.
    pub fn select_stream_byte_offset(&mut self, abs_offset: usize) -> Vec<AppEffect> {
        if self
            .inspect_view
            .as_ref()
            .is_some_and(|v| !matches!(v.backing, ByteBacking::StreamSlice { .. }))
        {
            // Detached HTTP records, reassembled units and transcripts use local offsets.
            self.select_byte_offset(abs_offset);
            return Vec::new();
        }
        if let Some(view) = &self.inspect_view
            && let ByteBacking::StreamSlice { layer_range, .. } = &view.backing
            && layer_range.contains(&abs_offset)
        {
            self.select_byte_offset(abs_offset - layer_range.start);
            return Vec::new();
        }

        let Some(anchor) = self.session.anchor_at_offset(abs_offset) else {
            return Vec::new();
        };
        let effects = self.select_anchor(anchor, true);
        if let Some(view) = &self.inspect_view
            && let ByteBacking::StreamSlice { layer_range, .. } = &view.backing
            && layer_range.contains(&abs_offset)
        {
            self.select_byte_offset(abs_offset - layer_range.start);
        }
        effects
    }

    /// Default watches are real fields of the current syntax tree. Explicit pins and
    /// removals survive a visit to another layer without leaking into unrelated protocols.
    fn refresh_watches(&mut self) {
        self.watched_fields.clear();
        let Some(view) = &self.inspect_view else {
            return;
        };
        let names: &[&str] = match view.target {
            InspectTarget::FlvTag => &[
                "tag_type",
                "effective_timestamp_ms",
                "slice_type",
                "slice_qp_y",
            ],
            InspectTarget::AacAdtsFrame => &["sampling_frequency_index", "aac_frame_length"],
            InspectTarget::OpusHead => &["output_channel_count", "pre_skip"],
            InspectTarget::OpusPacket => &["config", "c"],
            InspectTarget::AnnexB | InspectTarget::H264Nalu | InspectTarget::HevcNalu => &[
                "nal_unit_type",
                "slice_type",
                "frame_num",
                "slice_qp_y",
                "slice_pic_order_cnt_lsb",
            ],
            InspectTarget::H264AvccConfig => &["AVCProfileIndication"],
            InspectTarget::AacAudioSpecificConfig => {
                &["audio_object_type", "sampling_frequency_index"]
            }
            InspectTarget::RtpPacket | InspectTarget::RtpH264Packet => {
                &["sequence_number", "payload_type"]
            }
            _ => &[],
        };
        for &name in names {
            if let Some(node) = view.tree.nodes.iter().find(|node| node.name() == name) {
                self.watched_fields.push(view.tree.node_path(node.id));
            }
        }
        if let Some(changes) = self.watch_overrides.get(&view.target) {
            for (path, enabled) in changes {
                self.watched_fields.retain(|p| p != path);
                if *enabled && view.tree.find_by_path(path).is_some() {
                    self.watched_fields.push(path.clone());
                }
            }
        }
    }

    pub fn toggle_watch_path(&mut self, path: String) {
        let Some(view) = &self.inspect_view else {
            return;
        };
        let enabled = !self.watched_fields.contains(&path);
        self.prev_watch_values.remove(&path);
        let changes = self.watch_overrides.entry(view.target).or_default();
        changes.retain(|(p, _)| *p != path);
        changes.push((path, enabled));
        self.refresh_watches();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{SessionId, SignalingDirection, StageDataKind};
    use analyzer_core::{
        HttpPartKind, HttpRecord, SignalingEvent, TransportEvent, TransportId, demo,
    };

    #[test]
    fn annex_b_nal_and_packet_selection_stay_paired_after_restoring_a_sibling() {
        // One AU with separate AUD, SEI and IDR packets.
        assert_paired_selection(
            "paired.h264",
            &[9, 0x10],
            &[6, 6, 1, 0xc4, 0x80],
            &[0x65, 0x88, 0x84, 0x21],
        );
        assert_paired_selection(
            "paired.h265",
            &[0x46, 1, 0x10],
            &[0x4e, 1, 6, 1, 0xd0, 0x80],
            &[0x28, 1, 0xac, 0x72],
        );
    }

    fn assert_paired_selection(name: &str, aud: &[u8], sei: &[u8], idr: &[u8]) {
        let prefix = &[0, 0, 1][..];
        let session = AnalysisSession::from_bytes(
            name,
            [prefix, aud, prefix, sei, prefix, idr].concat().into(),
            Some(std::path::Path::new(name)),
        )
        .unwrap();
        let (mut tab, _) = SessionState::new(SessionId(1), "paired".into(), None, false, session);
        tab.select_anchor(EntityAnchor::SubUnit(SubUnitId(1)), true);
        assert_eq!(tab.selection.selected_packet, Some(PacketId(1)));
        assert_eq!(
            tab.inspect_view.as_ref().unwrap().target,
            InspectTarget::AnnexB
        );
        assert_eq!(
            tab.inspect_view.as_ref().unwrap().raw_bytes.as_ref(),
            [prefix, sei].concat()
        );

        // The anchor remains the original SEI during sibling navigation.
        for (slot, expected, unit) in [(1, 2, Some(SubUnitId(2))), (0, 0, None)] {
            tab.step_lineage_sibling(slot, 1);
            let mut restored = SelectionState::resolve(
                &tab.session,
                tab.selection.anchor,
                tab.selection.preferred_role,
            );
            restored.restore_layer(&tab.selection);
            assert_eq!(restored.selected_packet, Some(PacketId(expected)));
            assert_eq!(restored.selected_sub_unit, unit);
            assert_eq!(restored.lineage_stack, tab.selection.lineage_stack);
            let root = restored.inspect_root().unwrap();
            assert_eq!(root.target, InspectTarget::AnnexB);
            assert_eq!(root.packet_id, Some(PacketId(expected)));
        }
    }

    #[test]
    fn reference_history_restores_both_slice_and_packet_without_clearing_filters() {
        // libx264 32x32 IDR and P pictures, each containing two slices.
        let raw = vec![
            0, 0, 1, 0x67, 0x42, 0xc0, 0x0a, 0xda, 0x25, 0xb0, 0x11, 0, 0, 3, 0, 1, 0, 0, 3, 0,
            0x3c, 0x0f, 0x12, 0x26, 0xa0, 0, 0, 1, 0x68, 0xce, 0x0f, 0xc8, 0, 0, 1, 0x65, 0x88,
            0x84, 0x3a, 0x26, 0x28, 0, 0, 1, 0x65, 0x62, 0x21, 0x0e, 0x89, 0x8a, 0, 0, 1, 0x41,
            0x9a, 0x20, 0x26, 0x9c, 0, 0, 1, 0x41, 0x66, 0x88, 9, 0xa7,
        ];
        let session = AnalysisSession::from_bytes(
            "slices.h264",
            raw.into(),
            Some(std::path::Path::new("slices.h264")),
        )
        .unwrap();
        let p = FrameId(3);
        let idr = session.picture_references(p).unwrap().slices[1].lists[0][0].unwrap();
        let (mut tab, _) = SessionState::new(SessionId(1), "slices".into(), None, true, session);
        tab.filter.filter_input = "frame.keyframe == false".into();
        tab.apply_filter_input();
        tab.toggle_filter_mode();
        assert!(tab.frame_visible(p));
        for (anchor, slot) in [
            (EntityAnchor::Frame(p), 1),
            (EntityAnchor::SubUnit(SubUnitId(4)), 0),
            (EntityAnchor::Packet(PacketId(4)), 1),
        ] {
            tab.select_anchor(anchor, true);
            tab.step_lineage_sibling(slot, 1);
            let selected = tab.selection.lineage_stack.clone();
            let inspected = tab.inspect_view.as_ref().unwrap().raw_bytes.clone();
            tab.select_anchor(EntityAnchor::Frame(idr), true);
            assert_eq!(tab.selection.selected_frame, Some(idr));
            assert!(!tab.frame_visible(idr));
            assert!(!tab.live.following);
            tab.step_lineage_sibling(1, 1);
            let target = tab.selection.lineage_stack.clone();
            tab.navigate_back();
            assert_eq!(tab.selection.anchor, anchor);
            assert_eq!(tab.selection.lineage_stack, selected);
            assert_eq!(tab.selection.selected_packet, Some(PacketId(5)));
            assert_eq!(
                tab.selection.selected_sub_unit,
                (slot == 1).then_some(SubUnitId(5))
            );
            assert_eq!(tab.inspect_view.as_ref().unwrap().raw_bytes, inspected);
            tab.navigate_forward();
            assert_eq!(tab.selection.lineage_stack, target);
            assert_eq!(tab.selection.selected_sub_unit, Some(SubUnitId(3)));
            assert!(!tab.frame_visible(idr));
        }
    }

    #[test]
    fn local_http_fields_and_delimiters_are_independent_of_the_flv_stream() {
        let mut session =
            AnalysisSession::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None).unwrap();
        let response = TransportId(0);
        let chunk = TransportId(1);
        let head = "HTTP/1.1 200 OK\r\nX-Sample: exact\r\n\r\n";
        for (id, kind, raw, data_range) in [
            (response, HttpPartKind::Response, head, 0..0),
            (chunk, HttpPartKind::Chunk, "3\r\nFLV\r\n", 3..6),
        ] {
            session.transport.push(TransportEvent {
                id,
                index: id.0 as usize,
                timestamp_us: 0,
                direction: "Rx".into(),
                protocol: "HTTP".into(),
                summary: kind.label().into(),
                byte_range: 0..0,
                inspect_target: InspectTarget::Http(kind),
                http: Some(HttpRecord {
                    kind,
                    bytes: raw.into(),
                    data_range,
                    media_range: None,
                }),
            });
        }
        let (mut tab, _) = SessionState::new(SessionId(1), "demo".into(), None, false, session);
        tab.select_anchor(EntityAnchor::Transport(response), true);
        assert!(matches!(
            &tab.stage_data,
            StageDataKind::Transport {
                preview: Some(("HTTP · raw text", text)),
                ..
            } if text == head
        ));
        tab.select_stream_byte_offset(10);
        assert_eq!(tab.selection.anchor, EntityAnchor::Transport(response));
        let view = tab.inspect_view.as_ref().unwrap();
        let node = view
            .tree
            .get(tab.selection.selected_node_id.unwrap())
            .unwrap();
        assert_eq!(&view.raw_bytes[node.span.byte_range()], b"200");
        tab.select_anchor(EntityAnchor::Transport(chunk), true);
        for (pos, field) in [(0, "chunk_size"), (5, "chunk_data"), (7, "chunk_delimiter")] {
            tab.select_stream_byte_offset(pos);
            assert_eq!(tab.selection.anchor, EntityAnchor::Transport(chunk));
            let view = tab.inspect_view.as_ref().unwrap();
            let node = view
                .tree
                .get(tab.selection.selected_node_id.unwrap())
                .unwrap();
            assert_eq!(node.name(), field);
        }
    }

    #[test]
    fn redacted_offsets_stay_in_the_transcript_instead_of_selecting_the_flv_header() {
        let mut session =
            AnalysisSession::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None).unwrap();
        let metadata = session
            .frames
            .iter()
            .find(|f| f.kind == analyzer_core::FrameKind::Script)
            .unwrap()
            .id;
        let index = session.signaling.len();
        let id = SignalingId(index as u32);
        session.signaling.push(SignalingEvent {
            id,
            index,
            timestamp_us: 0,
            direction: "Rx".into(),
            protocol: "RTSP".into(),
            summary: "RTSP 200".into(),
            byte_range: 0..0,
            frame_id: None,
            inspect_target: InspectTarget::RawBytes,
            raw_text: Some("RTSP/1.0 200\nCSeq: 11".into()),
        });
        let (mut tab, _) = SessionState::new(SessionId(1), "demo".into(), None, false, session);
        tab.select_anchor(EntityAnchor::Signaling(id), true);
        assert!(matches!(
            tab.stage_data,
            StageDataKind::Signaling {
                direction: SignalingDirection::ServerToClient,
                preview: Some(("Redacted transcript · local offsets only", _)),
                ..
            }
        ));
        tab.select_stream_byte_offset(2);
        assert_eq!(tab.selection.anchor, EntityAnchor::Signaling(id));
        assert_eq!(tab.selection.selected_byte_offset, Some(2));
        let view = tab.inspect_view.as_ref().unwrap();
        assert_eq!(
            view.tree
                .get(tab.selection.selected_node_id.unwrap())
                .unwrap()
                .name(),
            "start_line"
        );

        tab.select_anchor(EntityAnchor::Frame(metadata), true);
        assert!(matches!(
            tab.stage_data,
            StageDataKind::Metadata {
                label: "Container Meta",
                ..
            }
        ));
        let view = tab.inspect_view.as_ref().unwrap();
        assert_eq!(view.target, InspectTarget::FlvTag);
        assert!(matches!(view.backing, ByteBacking::StreamSlice { .. }));
    }
}
