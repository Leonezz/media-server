use std::sync::Arc;

use analyzer_core::{
    AnalysisSession, DiagnosticId, EntityAnchor, FrameId, InspectTarget, LayerRole, LineageNode,
    LineageStack, PacketId, SignalingId, SubUnitId, inspect_lineage_node,
};
use wire_codec::{BitHit, BitPos, NodeId};

use super::SessionState;
use crate::{
    AnalysisView, AppEffect, FieldPosition, InspectLayer, InspectorDataMode, InspectorTab,
    ListViewTab, NavEntry, StageDataKind, TransportView,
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
        preferred_role: LayerRole,
    ) -> Self {
        Self::resolve_for(session, anchor, preferred_role, None)
    }

    pub(super) fn resolve_for(
        session: &AnalysisSession,
        anchor: EntityAnchor,
        mut preferred_role: LayerRole,
        frame: Option<FrameId>,
    ) -> Self {
        let mut lineage_stack = session.resolve_lineage_for(anchor, frame);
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
            EntityAnchor::Packet(_) => active.and_then(|node| node.frame_id),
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
    pub(super) fn stage_anchor(&self) -> EntityAnchor {
        match (self.anchor, self.selected_frame) {
            (EntityAnchor::Packet(_), Some(frame)) => EntityAnchor::Frame(frame),
            _ => self.anchor,
        }
    }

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
                .iter()
                .filter_map(|slot| slot.active_node())
                .find(|outer| {
                    outer.target.embeds_sub_units()
                        && outer.byte_range.start <= active.byte_range.start
                        && active.byte_range.end <= outer.byte_range.end
                })
                .unwrap_or(active),
        )
    }

    fn active_layer(&self) -> Option<InspectLayer> {
        self.lineage_stack.active_node().map(InspectLayer::from)
    }

    fn restore_inspect_layer(&mut self, layer: InspectLayer) {
        if self.active_layer() == Some(layer) {
            return;
        }
        for (index, slot) in self.lineage_stack.slots.iter().enumerate() {
            if slot.role == layer.role
                && let Some(sibling) = slot
                    .siblings
                    .iter()
                    .position(|node| InspectLayer::from(node) == layer)
            {
                let delta = sibling as isize - slot.active_idx as isize;
                self.lineage_stack.step_sibling(index, delta);
                self.use_active_layer();
                break;
            }
        }
    }

    fn active_codec_unit(&self) -> Option<SubUnitId> {
        self.lineage_stack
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
            })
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
    /// HTTP field to its corresponding media byte where one exists.
    pub(crate) fn set_strip_transport(&mut self, strip: bool) -> Vec<AppEffect> {
        if !self.session.supports_http_mapping()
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
        self.byte_domain = None;
        if self.list_tab == ListViewTab::Transport {
            self.list_tab = ListViewTab::Packets;
        }
        let EntityAnchor::Transport(id) = self.selection.anchor else {
            return Vec::new();
        };
        if let Some((packet, field)) = self.mounted_packet_field() {
            let effects = self.select_anchor(EntityAnchor::Packet(packet), false);
            self.restore_field(&field);
            self.ensure_field_visible();
            return effects;
        }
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

    /// Resolve the tag root only for fields *below* an HTTP packet row.
    /// Restoring the row itself must not open a split tag.
    pub(super) fn mounted_tag(&self, mut id: NodeId) -> Option<(PacketId, NodeId)> {
        let view = self.inspect_view.as_ref()?;
        if let Some(branch) = &self.packet_branch {
            return Some((branch.packet, view.tree.root()?.id));
        }
        if !matches!(self.selection.anchor, EntityAnchor::Transport(_)) {
            return None;
        }
        loop {
            let parent = view.tree.get(id)?.parent?;
            if let Some((packet, true)) = view.transport_packet(parent) {
                return Some((packet, id));
            }
            id = parent;
        }
    }

    /// Resolve the same field in standalone packet coordinates. A byte offset
    /// alone is ambiguous for adjacent bit fields such as Filter and TagType.
    pub(super) fn mounted_packet_field(&self) -> Option<(PacketId, FieldPosition)> {
        let tree = &self.inspect_view.as_ref()?.tree;
        let id = self.selection.selected_node_id?;
        let (packet, root) = self.mounted_tag(id)?;
        let start = tree.get(root)?.span.byte_range().start;
        let path = tree.node_path(id);
        let path = path
            .strip_prefix(&tree.node_path(root))?
            .trim_start_matches('.')
            .to_owned();
        let byte = self
            .selection
            .selected_byte_offset
            .and_then(|b| b.checked_sub(start));
        Some((
            packet,
            FieldPosition {
                target: self.session.packet(packet)?.inspect_target,
                path,
                byte,
                embedded_packet: None,
            },
        ))
    }

    /// Store semantic identifiers only. A regenerated tree can assign new
    /// node ids, and HTTP packet contents may need to be expanded again.
    pub fn current_position(&self) -> NavEntry {
        let selection = &self.selection;
        let field = self.inspect_view.as_ref().and_then(|view| {
            let id = selection.selected_node_id?;
            let embedded_packet = self.mounted_tag(id).map(|(packet, _)| packet);
            Some(FieldPosition {
                target: view.target,
                path: view.tree.node_path(id),
                byte: selection.selected_byte_offset,
                embedded_packet,
            })
        });
        NavEntry {
            anchor: selection.anchor,
            role: selection.preferred_role,
            codec_unit: selection.active_codec_unit(),
            layer: selection.active_layer(),
            view: self.analysis_view,
            inspector_tab: self.inspector_tab,
            data_mode: self.inspector_data_mode,
            byte_domain: self.byte_domain,
            syntax_scope: self.syntax_scope,
            clock: self.timeline_axis,
            timing_mode: self.timing_mode,
            video: self.video_focus,
            audio: self.audio_focus,
            field,
            aligned_from: self.aligned_from,
            frame: self.selection.selected_frame,
        }
    }

    pub(super) fn restore_position(&mut self, entry: &NavEntry) -> Vec<AppEffect> {
        self.live.pin();
        let effects = if self.selection.anchor == entry.anchor
            && self.selection.selected_frame == entry.frame
            && self.selection.preferred_role == entry.role
            && self.selection.active_codec_unit() == entry.codec_unit
            && self.selection.active_layer() == entry.layer
        {
            Vec::new()
        } else {
            self.resolve_anchor(
                entry.anchor,
                entry.role,
                entry.codec_unit,
                entry.layer,
                entry.frame,
            )
        };
        self.analysis_view = entry.view;
        self.video_focus = entry.video;
        self.audio_focus = entry.audio;
        self.aligned_from = entry.aligned_from;
        self.inspector_tab = entry.inspector_tab;
        self.inspector_data_mode = entry.data_mode;
        self.byte_domain = entry.byte_domain;
        self.syntax_scope = entry.syntax_scope;
        self.timeline_axis = entry.clock;
        self.timing_mode = entry.timing_mode;
        self.leave_packet();
        if let Some(field) = &entry.field {
            self.restore_field(field);
        } else {
            self.selection.selected_node_id = None;
            self.selection.selected_byte_offset = None;
        }
        effects
    }

    // Only the group, omitted table range, or sample containing the chosen byte or field is
    // materialized. HTTP packet expansion must already have resolved its offsets.
    fn reveal_mp4(&mut self, byte: Option<usize>, path: Option<&str>) {
        if self.session.format != analyzer_core::InputFormat::Mp4 {
            return;
        }
        let Some(view) = &mut self.inspect_view else {
            return;
        };
        let result = if let Some(path) = path {
            if !view.can_expand_mp4_path(path) {
                return;
            }
            Arc::make_mut(view).expand_mp4_path(&self.session, path)
        } else if let Some(byte) = byte
            && view.can_expand_mp4_byte(byte)
        {
            Arc::make_mut(view)
                .expand_mp4_byte(&self.session, byte)
                .map(drop)
        } else {
            return;
        };
        if let Err(err) = result {
            super::inspection::report_mp4_expand_failure("inspect.reveal_mp4", &err);
        }
    }

    pub(super) fn restore_field(&mut self, field: &FieldPosition) {
        let Some(view) = self.inspect_view.as_ref() else {
            return;
        };
        let packet_node = field.embedded_packet.and_then(|packet| {
            view.transport_packet_nodes()
                .find_map(|(node, id)| (id == packet).then_some(node))
        });
        if let Some(node) = packet_node {
            self.expand_syntax_node(node);
        }
        self.reveal_mp4(None, Some(&field.path));
        if let Some(view) = &self.inspect_view
            && view.target == field.target
            && let Some(node) = view.tree.find_by_path(&field.path)
            && (view.tree.node_path(node.id) == field.path
                || view.tree.logical_node_path(node.id) == field.path
                || (field.path.contains('[')
                    && view.mp4_path_unambiguous(&field.path)
                    && view
                        .tree
                        .logical_node_path(node.id)
                        .ends_with(&format!(".{}", field.path))))
        {
            let byte = field.byte.filter(|byte| {
                *byte < view.raw_bytes.len() && node.span.byte_range().contains(byte)
            });
            self.select_syntax_node(node.id);
            self.selection.selected_byte_offset = byte;
        }
    }

    /// Opening a child from the expanded transport list has a specific
    /// return row when the tree still points to the generic payload. Record
    /// it at click time. Explicit syntax fields and byte choices take priority.
    fn position_before_anchor(&self, next: EntityAnchor) -> NavEntry {
        let mut position = self.current_position();
        if let (EntityAnchor::Transport(record), EntityAnchor::Packet(packet)) =
            (position.anchor, next)
            && self.list_tab == ListViewTab::Transport
            && self.expanded_transport == Some(record)
            && let Some(field) = &mut position.field
            && field.byte.is_none()
            && let Some(view) = &self.inspect_view
            && view.transport_payload() == self.selection.selected_node_id
            && let Some((node, _)) = view.transport_packet_nodes().find(|&(_, id)| id == packet)
        {
            field.path = view.tree.node_path(node);
        }
        position
    }

    /// Resolve a new anchor atomically. User navigation pins the current live position.
    pub fn select_anchor(&mut self, anchor: EntityAnchor, record_history: bool) -> Vec<AppEffect> {
        let frame = if let EntityAnchor::Packet(packet) = anchor {
            self.packet_frame(packet, self.selection.selected_frame)
        } else {
            None
        };
        self.select_with_frame(anchor, record_history, frame)
    }

    pub fn select_packet_frame(
        &mut self,
        packet: PacketId,
        frame: FrameId,
        record_history: bool,
    ) -> Vec<AppEffect> {
        if !self
            .session
            .packet(packet)
            .is_some_and(|p| p.all_frame_ids().any(|id| id == frame))
        {
            return Vec::new();
        }
        self.select_with_frame(EntityAnchor::Packet(packet), record_history, Some(frame))
    }

    fn select_with_frame(
        &mut self,
        anchor: EntityAnchor,
        record_history: bool,
        frame: Option<FrameId>,
    ) -> Vec<AppEffect> {
        if self.transport_view != TransportView::Full
            && matches!(anchor, EntityAnchor::Transport(_))
        {
            return Vec::new();
        }
        if record_history {
            self.live.pin();
            if self.selection.anchor != anchor
                || frame.is_some_and(|f| Some(f) != self.selection.selected_frame)
            {
                self.navigation
                    .history
                    .push(self.position_before_anchor(anchor));
            }
        }
        self.aligned_from = None;
        let effects = self.resolve_anchor(anchor, self.selection.preferred_role, None, None, frame);
        if self.analysis_view.track_kind().is_some() {
            self.analysis_view = match self.stage_data {
                StageDataKind::Video { .. } => AnalysisView::Video,
                StageDataKind::Audio { .. } => AnalysisView::Audio,
                _ if matches!(anchor, EntityAnchor::TrackTime { .. }) => self.analysis_view,
                _ => AnalysisView::Bitstream,
            };
        }
        effects
    }

    /// Resolve against the selected picture, without assigning reference semantics
    /// to a manual pin. A different track can temporarily hide a pin.
    pub fn comparison_target(
        &self,
        comparison: crate::VideoComparison,
    ) -> Option<analyzer_core::FrameId> {
        let StageDataKind::Video { frame_id, .. } = self.stage_data else {
            return None;
        };
        let target = match comparison {
            crate::VideoComparison::Pinned(id) => id,
            crate::VideoComparison::Reference(slot) => {
                slot.target(self.session.picture_references(frame_id)?)?
            }
        };
        (self.session.frame(target)?.track_id == self.session.frame(frame_id)?.track_id)
            .then_some(target)
    }

    fn resolve_anchor(
        &mut self,
        anchor: EntityAnchor,
        role: LayerRole,
        codec_unit: Option<SubUnitId>,
        layer: Option<InspectLayer>,
        frame: Option<FrameId>,
    ) -> Vec<AppEffect> {
        self.snapshot_current_watches();
        let previous = self.selection.selected_frame;
        self.selection = SelectionState::resolve_for(&self.session, anchor, role, frame);
        if self.selection.selected_frame != previous {
            if matches!(
                self.video_focus.comparison,
                Some(crate::VideoComparison::Reference(_))
            ) {
                self.video_focus.comparison = None;
            }
            let track = |id| self.session.frame(id).map(|f| f.track_id);
            if previous.and_then(track) != self.selection.selected_frame.and_then(track) {
                self.video_focus.probe = None;
            }
        }
        if let Some(id) = codec_unit {
            self.selection.restore_codec_unit(id, role);
        }
        if let Some(layer) = layer {
            self.selection.restore_inspect_layer(layer);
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
        self.refresh_stage_data();
        self.inspector_data_mode = InspectorDataMode::Auto;
        self.refresh_inspect_view();
        self.request_selected_decode()
    }

    pub fn refresh_inspect_view(&mut self) {
        self.packet_branch = None;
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
        self.live.pin();
        self.selection.use_active_layer();
        self.inspector_data_mode = InspectorDataMode::Auto;
        self.refresh_inspect_view();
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
        self.live.pin();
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
        self.reveal_mp4(Some(range.start), None);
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
        self.reveal_mp4(Some(byte_idx), None);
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

    /// Default watches are real fields of the current syntax tree. Explicit pins and
    /// removals survive a visit to another layer without leaking into unrelated protocols.
    pub(super) fn refresh_watches(&mut self) {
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
                    chunk_number: (kind == HttpPartKind::Chunk).then_some(1),
                    bytes: raw.into(),
                    data_range,
                    media: None,
                }),
            });
        }
        let (mut tab, _) = SessionState::new(SessionId(1), "demo".into(), None, false, session);
        tab.select_anchor(EntityAnchor::Transport(response), true);
        assert!(matches!(
            &tab.stage_data,
            StageDataKind::Transport {
                preview: Some((title, text)),
                ..
            } if title == "Raw HTTP" && text == head
        ));
        tab.select_byte_offset(10);
        assert_eq!(tab.selection.anchor, EntityAnchor::Transport(response));
        let view = tab.inspect_view.as_ref().unwrap();
        let node = view
            .tree
            .get(tab.selection.selected_node_id.unwrap())
            .unwrap();
        assert_eq!(&view.raw_bytes[node.span.byte_range()], b"200");
        tab.select_anchor(EntityAnchor::Transport(chunk), true);
        for (pos, field) in [(0, "chunk_size"), (5, "chunk_data"), (7, "chunk_delimiter")] {
            tab.select_byte_offset(pos);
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
            transcript: Some("RTSP/1.0 200\nCSeq: 11".into()),
        });
        let (mut tab, _) = SessionState::new(SessionId(1), "demo".into(), None, false, session);
        tab.select_anchor(EntityAnchor::Signaling(id), true);
        assert!(matches!(
            tab.stage_data,
            StageDataKind::Signaling {
                direction: SignalingDirection::ServerToClient,
                preview: Some((ref title, _)),
                ..
            } if title == "Redacted text · Local offsets only"
        ));
        tab.select_byte_offset(2);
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
                kind: crate::MetadataKind::Container,
                ..
            }
        ));
        let view = tab.inspect_view.as_ref().unwrap();
        assert_eq!(view.target, InspectTarget::FlvTag);
        assert!(matches!(
            view.backing,
            analyzer_core::ByteBacking::StreamSlice { .. }
        ));
    }

    fn build_large_ctts_mp4(ctts_count: usize) -> (Vec<u8>, usize) {
        use mp4_formats::{
            boxes::{
                AudioSampleEntryHeader, AvcSampleEntryKind, ChunkOffsetBox, CompositionOffsetBox,
                CttsEntries, CttsEntryV1, FileTypeBox, HandlerBox, MediaBox, MediaDataBox,
                MediaHeaderBox, MediaInformationBox, MovieBox, MovieHeaderBox,
                SampleDescriptionBox, SampleEntry, SampleSizeBox, SampleSizeMode, SampleTableBox,
                SampleToChunkBox, StscEntry, SttsEntry, TimeToSampleBox, TrackBox, TrackHeaderBox,
                VisualSampleEntryHeader, VisualSampleExtensions,
            },
            descriptors::EsdsBox,
            fourcc::FourCC,
            header::{FullBoxHeader, encode_box},
            mp4_box::Mp4Box,
        };
        use std::num::NonZeroU32;
        use wire_codec::WireInspect;

        let ftyp = encode_box(
            FourCC::FTYP,
            &FileTypeBox {
                major_brand: FourCC::ISOM,
                minor_version: 512,
                compatible_brands: vec![FourCC::ISOM],
            },
        )
        .unwrap();
        let make_audio = |track_id: u32| TrackBox {
            tkhd: TrackHeaderBox::default_audio(track_id, 2000),
            tref: None,
            edts: None,
            mdia: MediaBox {
                mdhd: MediaHeaderBox {
                    timescale: NonZeroU32::new(48_000).unwrap(),
                    duration: 96_000,
                    ..Default::default()
                },
                hdlr: HandlerBox::audio("SoundHandler"),
                minf: MediaInformationBox {
                    media_header: None,
                    dinf: None,
                    stbl: SampleTableBox {
                        stsd: SampleDescriptionBox {
                            full_header: FullBoxHeader::new(0, 0),
                            entries: vec![SampleEntry::Mp4a {
                                audio: AudioSampleEntryHeader::new(2, 48_000),
                                esds: EsdsBox::from_aac_audio_specific_config(
                                    track_id as u16,
                                    vec![0x11, 0x90].into(),
                                    128_000,
                                ),
                                btrt: None,
                                chnl: None,
                            }],
                        },
                        stts: TimeToSampleBox {
                            full_header: FullBoxHeader::new(0, 0),
                            entries: vec![SttsEntry {
                                sample_count: 1,
                                sample_delta: 1024,
                            }],
                        },
                        ctts: None,
                        stsc: SampleToChunkBox {
                            full_header: FullBoxHeader::new(0, 0),
                            entries: vec![StscEntry {
                                first_chunk: NonZeroU32::new(1).unwrap(),
                                samples_per_chunk: 1,
                                sample_description_index: NonZeroU32::new(1).unwrap(),
                            }],
                        },
                        stsz: SampleSizeBox {
                            full_header: FullBoxHeader::new(0, 0),
                            mode: SampleSizeMode::Uniform {
                                sample_size: NonZeroU32::new(4).unwrap(),
                                sample_count: 1,
                            },
                        },
                        stco: ChunkOffsetBox {
                            full_header: FullBoxHeader::new(0, 0),
                            offsets: vec![0],
                        },
                        stss: None,
                        sdtp: None,
                        sbgp: Vec::new(),
                        sgpd: Vec::new(),
                    },
                },
            },
            udta: None,
            meta: None,
        };
        let mut moov = MovieBox {
            mvhd: MovieHeaderBox {
                duration: 2000,
                next_track_id: 4,
                ..Default::default()
            },
            tracks: vec![
                TrackBox {
                    tkhd: TrackHeaderBox::default_video(1, 1280, 720, 2000),
                    tref: None,
                    edts: None,
                    mdia: MediaBox {
                        mdhd: MediaHeaderBox {
                            timescale: NonZeroU32::new(30_000).unwrap(),
                            duration: 60_000,
                            ..Default::default()
                        },
                        hdlr: HandlerBox::video("VideoHandler"),
                        minf: MediaInformationBox {
                            media_header: None,
                            dinf: None,
                            stbl: SampleTableBox {
                                stsd: SampleDescriptionBox {
                                    full_header: FullBoxHeader::new(0, 0),
                                    entries: vec![SampleEntry::Avc {
                                        kind: AvcSampleEntryKind::Avc1,
                                        visual: VisualSampleEntryHeader::new(1280, 720),
                                        avcc: vec![1, 100, 0, 31, 0xff].into(),
                                        pasp: None,
                                        btrt: None,
                                        visual_ext: VisualSampleExtensions::default(),
                                    }],
                                },
                                stts: TimeToSampleBox {
                                    full_header: FullBoxHeader::new(0, 0),
                                    entries: vec![SttsEntry {
                                        sample_count: ctts_count as u32,
                                        sample_delta: 1000,
                                    }],
                                },
                                ctts: Some(CompositionOffsetBox {
                                    full_header: FullBoxHeader::new(1, 0),
                                    entries: CttsEntries::V1(
                                        (0..ctts_count)
                                            .map(|i| CttsEntryV1 {
                                                sample_count: 1,
                                                sample_offset: if i == ctts_count - 1 {
                                                    -777
                                                } else {
                                                    i as i32
                                                },
                                            })
                                            .collect(),
                                    ),
                                }),
                                stsc: SampleToChunkBox {
                                    full_header: FullBoxHeader::new(0, 0),
                                    entries: vec![StscEntry {
                                        first_chunk: NonZeroU32::new(1).unwrap(),
                                        samples_per_chunk: ctts_count as u32,
                                        sample_description_index: NonZeroU32::new(1).unwrap(),
                                    }],
                                },
                                stsz: SampleSizeBox {
                                    full_header: FullBoxHeader::new(0, 0),
                                    mode: SampleSizeMode::Uniform {
                                        sample_size: NonZeroU32::new(4).unwrap(),
                                        sample_count: ctts_count as u32,
                                    },
                                },
                                stco: ChunkOffsetBox {
                                    full_header: FullBoxHeader::new(0, 0),
                                    offsets: vec![0],
                                },
                                stss: None,
                                sdtp: None,
                                sbgp: Vec::new(),
                                sgpd: Vec::new(),
                            },
                        },
                    },
                    udta: None,
                    meta: None,
                },
                make_audio(2),
                make_audio(3),
            ],
            mvex: None,
            udta: None,
            meta: None,
            pssh: Vec::new(),
        };
        let moov_len = encode_box(FourCC::MOOV, &moov).unwrap().len();
        let mdat_payload_offset = (ftyp.len() + moov_len + 8) as u64;
        for track in &mut moov.tracks {
            track.mdia.minf.stbl.stco.offsets = vec![mdat_payload_offset];
        }
        let moov_bytes = encode_box(FourCC::MOOV, &moov).unwrap();
        assert_eq!(moov_bytes.len(), moov_len);
        let probe = Mp4Box::inspect_bytes(moov_bytes.clone());
        let last_offset_byte = probe
            .tree
            .find_by_path(&format!("ctts.entries[64..{ctts_count}]"))
            .unwrap()
            .span
            .byte_range()
            .end
            - 2;
        let mdat = encode_box(
            FourCC::MDAT,
            &MediaDataBox {
                data: vec![0u8; ctts_count * 4].into(),
            },
        )
        .unwrap();
        let mut out = Vec::with_capacity(ftyp.len() + moov_bytes.len() + mdat.len());
        out.extend_from_slice(&ftyp);
        out.extend_from_slice(&moov_bytes);
        out.extend_from_slice(&mdat);
        (out, last_offset_byte)
    }

    #[test]
    fn reveal_mp4_drills_through_nested_omitted_ranges_for_byte_and_path_restore() {
        let (mp4_bytes, last_offset_byte) = build_large_ctts_mp4(16_243);
        let session =
            AnalysisSession::from_bytes("large_ctts.mp4", mp4_bytes.into(), None).unwrap();
        let moov_packet = session
            .packets
            .iter()
            .find(|p| p.summary.contains("moov"))
            .map(|p| p.id)
            .unwrap_or(PacketId(1));
        let (mut tab, _) = SessionState::new(SessionId(1), "mp4".into(), None, false, session);
        tab.select_anchor(EntityAnchor::Packet(moov_packet), true);

        let selected = tab
            .select_byte_offset(last_offset_byte)
            .expect("selected node");
        let view = tab.inspect_view.as_ref().unwrap();
        let node = view.tree.get(selected).unwrap();
        assert_eq!(node.name(), "sample_offset");
        assert_eq!(node.value, wire_codec::SyntaxValue::Int(-777));
        let saved = tab.current_position();
        assert!(
            saved
                .field
                .as_ref()
                .unwrap()
                .path
                .contains("entries[16242]")
        );

        // Navigate away and back -> restores exact field inside nested OmittedRange.
        tab.select_anchor(EntityAnchor::Packet(PacketId(0)), true);
        tab.navigate_back();
        let restored = tab.selection.selected_node_id.unwrap();
        let view = tab.inspect_view.as_ref().unwrap();
        assert_eq!(
            view.tree.get(restored).unwrap().value,
            wire_codec::SyntaxValue::Int(-777)
        );

        // Fresh moov view -> restore using logical path without wrapper segments.
        tab.select_anchor(EntityAnchor::Packet(PacketId(0)), false);
        tab.select_anchor(EntityAnchor::Packet(moov_packet), false);
        let logical_field = crate::FieldPosition {
            target: InspectTarget::IsobmffBox,
            path: "ctts.entries[16242].sample_offset".to_owned(),
            byte: Some(last_offset_byte),
            embedded_packet: None,
        };
        tab.restore_field(&logical_field);
        let view = tab.inspect_view.as_ref().unwrap();
        let node = view
            .tree
            .get(tab.selection.selected_node_id.unwrap())
            .unwrap();
        assert_eq!(node.name(), "sample_offset");
        assert_eq!(node.value, wire_codec::SyntaxValue::Int(-777));
    }
}
