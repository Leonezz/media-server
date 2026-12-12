use std::sync::Arc;

use analyzer_core::{
    AnalysisSession, ByteBacking, DiagnosticId, EntityAnchor, FrameId, InspectTarget, LayerRole,
    LineageNode, LineageStack, PacketId, SignalingId, SubUnitId, inspect_lineage_node,
};
use wire_codec::{BitHit, BitPos, NodeId};

use super::SessionState;
use crate::{AppEffect, InspectorDataMode, InspectorTab, NavEntry, project_stage_data};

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
        for (idx, slot) in self.lineage_stack.slots.iter_mut().enumerate() {
            if slot.role == active.role
                && let Some(sibling) = slot.siblings.iter().position(|node| {
                    node.packet_id == active.packet_id
                        && node.sub_unit_id == active.sub_unit_id
                        && node.target == active.target
                        && node.backing == active.backing
                })
            {
                slot.active_idx = sibling;
                self.lineage_stack.active_slot = idx;
                self.preferred_role = previous.preferred_role;
                if active.packet_id.is_some() {
                    self.selected_packet = previous.selected_packet;
                }
                if active.sub_unit_id.is_some() {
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
                    matches!(
                        outer.target,
                        InspectTarget::FlvTag
                            | InspectTarget::H264AvccConfig
                            | InspectTarget::H264Nalu
                    ) && outer.byte_range.start <= active.byte_range.start
                        && active.byte_range.end <= outer.byte_range.end
                })
                .unwrap_or(active),
        )
    }

    pub(super) fn nav_entry(&self) -> NavEntry {
        NavEntry {
            anchor: self.anchor,
            role: self.preferred_role,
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

    /// Resolve a new anchor atomically. User navigation pins the current live position.
    pub fn select_anchor(&mut self, anchor: EntityAnchor, record_history: bool) -> Vec<AppEffect> {
        if record_history {
            self.live.following = false;
            if self.selection.anchor != anchor {
                self.navigation.history.push(self.selection.nav_entry());
            }
        }
        self.snapshot_current_watches();
        self.selection =
            SelectionState::resolve(&self.session, anchor, self.selection.preferred_role);
        // Explicit drill-downs reveal their destination. Ordinary frame navigation
        // preserves the inspector the user is working in.
        match anchor {
            EntityAnchor::Issue(_) => self.inspector_tab = InspectorTab::Problems,
            EntityAnchor::SubUnit(_) | EntityAnchor::TrackConfig(_) => {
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

    pub fn is_path_collapsed(&self, target: InspectTarget, path: &str) -> bool {
        self.collapsed_paths
            .iter()
            .any(|(t, p)| *t == target && p == path)
    }

    pub fn toggle_path_collapsed(&mut self, target: InspectTarget, path: String) {
        let key = (target, path);
        if !self.collapsed_paths.remove(&key) {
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
            .is_some_and(|v| matches!(v.backing, ByteBacking::Reassembled { .. }))
        {
            // The hex presenter for a reassembled access unit has a local address space.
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
            InspectTarget::FlvTag => &["tag_type", "effective_timestamp_ms"],
            InspectTarget::H264Nalu | InspectTarget::HevcNalu => &["nal_unit_type"],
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
