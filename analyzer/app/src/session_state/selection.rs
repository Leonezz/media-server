use std::sync::Arc;

use analyzer_core::{
    AnalysisSession, DiagnosticId, EntityAnchor, Expansion, FrameId, LayerRole, LineageNode,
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
    pub analysis: Option<analyzer_core::AnalysisKey>,
    pub selected_frame: Option<FrameId>,
    pub selected_packet: Option<PacketId>,
    pub selected_sub_unit: Option<SubUnitId>,
    pub selected_signaling: Option<SignalingId>,
    pub selected_issue: Option<DiagnosticId>,
    pub selected_node_id: Option<NodeId>,
    /// Byte picked in the current inspection buffer, including within a large field.
    pub selected_byte_offset: Option<usize>,
    pub(super) bit_offset: Option<u8>,
    pub lineage_stack: LineageStack,
    pub preferred_role: LayerRole,
}

impl SelectionState {
    /// Reuse an entity only across an append with a certified stable prefix.
    /// A reused numeric index on another source or track is not the same selection.
    pub(super) fn rebind_analysis(
        session: &AnalysisSession,
        key: analyzer_core::AnalysisKey,
        anchor: EntityAnchor,
    ) -> Option<analyzer_core::AnalysisKey> {
        if key.source != session.source_id
            || (key.revision != session.revision && !session.extends_revision(key.revision))
        {
            return None;
        }
        session
            .analysis_key(key.view, key.entity)
            .filter(|new| new.track == key.track && session.resolve_analysis(*new) == Some(anchor))
    }

    /// Exact local address, independent of the first bit of the selected field.
    pub fn selected_bit(&self) -> Option<BitPos> {
        Some(BitPos::new(
            self.selected_byte_offset?.try_into().ok()?,
            self.bit_offset?,
        ))
    }

    pub(super) fn set_cursor(&mut self, byte: Option<usize>, bit: Option<u8>) {
        self.selected_byte_offset = byte;
        self.bit_offset = bit.filter(|&b| b < 8 && byte.is_some());
    }

    pub(crate) fn clear_field(&mut self) {
        self.selected_node_id = None;
        self.set_cursor(None, None);
    }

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
            analysis: None,
            selected_frame,
            selected_packet: match anchor {
                EntityAnchor::Packet(id) => Some(id),
                EntityAnchor::Transport(_) => active.and_then(|node| node.packet_id),
                EntityAnchor::SubUnit(_) if session.format.uses_start_codes() => {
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
            bit_offset: None,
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

    pub(super) fn restore_layer(&mut self, previous: &Self, session: &AnalysisSession) {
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
                if active.sub_unit_id.is_some()
                    || session.syntax_profile(active.target).paired_units
                {
                    self.selected_sub_unit = previous.selected_sub_unit;
                }
                break;
            }
        }
    }

    pub(super) fn inspect_root(&self, session: &AnalysisSession) -> Option<&LineageNode> {
        let active = self.lineage_stack.active_node()?;
        Some(
            self.lineage_stack
                .slots
                .iter()
                .filter_map(|slot| slot.active_node())
                .find(|outer| {
                    session.syntax_profile(outer.target).embeds_units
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
        if !self.session.supports_wire_mapping()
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
            let http = self.session.transport_event(id)?.wire.as_ref()?;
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
        let bit = self.selection.bit_offset;
        let effects = self.select_anchor(anchor, false);
        if let Some((_, offset)) = mapped {
            self.select_local_position(offset, bit);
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
        let view = self.inspect_view.as_ref()?;
        let tree = &view.tree;
        let id = self.selection.selected_node_id?;
        let (packet, root) = self.mounted_tag(id)?;
        let start = tree.get(root)?.span.byte_range().start;
        let field = self.field_position(view, id);
        let path = field
            .path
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
                bit: field.bit.filter(|_| byte.is_some()),
                context_byte: field.context_byte.and_then(|b| b.checked_sub(start)),
                pending_bit: field.pending_bit,
                embedded_packet: None,
            },
        ))
    }

    /// Store semantic identifiers only. A regenerated tree can assign new
    /// node ids, and HTTP packet contents may need to be expanded again.
    pub fn current_position(&self) -> NavEntry {
        if let Some(parent) = self.attachments.first() {
            return parent.entry.clone();
        }
        let selection = &self.selection;
        let field = self
            .inspect_view
            .as_ref()
            .zip(selection.selected_node_id)
            .map(|(view, id)| self.field_position(view, id));
        NavEntry {
            analysis: selection.analysis,
            audio_track: self.navigation.audio_track,
            video_track: self.navigation.video_track,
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
        self.close_attachments();
        self.live.pin();
        let analysis = entry
            .analysis
            .and_then(|key| SelectionState::rebind_analysis(&self.session, key, entry.anchor));
        let effects = if self.selection.anchor == entry.anchor
            && self.selection.analysis == analysis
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
                analysis,
            )
        };
        self.analysis_view = entry.view;
        self.navigation.audio_track = entry.audio_track;
        self.navigation.video_track = entry.video_track;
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
            self.selection.clear_field();
        }
        effects
    }

    // Resolve transport offsets before asking the reader for nested syntax.
    fn reveal_syntax(&mut self, request: Expansion<'_>) {
        let Some(view) = &mut self.inspect_view else {
            return;
        };
        if !view.can_expand(request) {
            return;
        }
        let result = Arc::make_mut(view).expand(&self.session, request);
        // A drill-down may have committed several groups before a later
        // page hit its budget. Reconcile pins with the tree we actually have.
        self.refresh_watches();
        if let Err(err) = result {
            super::inspection::report_expand_failure("inspect.reveal_syntax", &err);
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
        self.reveal_syntax(Expansion::Restore(&field.path));
        if let Some(byte) = field.context_byte
            && self
                .inspect_view
                .as_ref()
                .is_some_and(|v| v.target == field.target && byte < v.raw_bytes.len())
        {
            if let Some(bit) = field.pending_bit.filter(|bit| *bit < 8)
                && let Ok(local) = u32::try_from(byte)
            {
                self.select_position(BitPos::new(local, bit), field.bit.is_some());
                return;
            }
            self.reveal_syntax(Expansion::Byte(byte));
            let pos = BitPos::from_byte(byte);
            if let Some(view) = &self.inspect_view
                && let BitHit::Node(hit) = view.tree.node_at_bit(pos)
                && self.request_unit_at(hit, pos, Some(field))
            {
                return;
            }
        }
        if let Some(view) = &self.inspect_view
            && view.target == field.target
            && let Some(node) = view.tree.find_by_path(&field.path)
            && (view.tree.node_path(node.id) == field.path
                || view.tree.logical_node_path(node.id) == field.path
                || (field.path.contains('[')
                    && view.path_unambiguous(&field.path)
                    && view
                        .tree
                        .logical_node_path(node.id)
                        .ends_with(&format!(".{}", field.path))))
        {
            let byte = field.byte.filter(|byte| {
                *byte < view.raw_bytes.len() && node.span.byte_range().contains(byte)
            });
            self.select_syntax_node(node.id);
            self.selection.set_cursor(byte, field.bit);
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
        self.select_with_frame(anchor, record_history, frame, None)
    }

    pub(crate) fn select_analysis(
        &mut self,
        key: analyzer_core::AnalysisKey,
        record_history: bool,
    ) -> Vec<AppEffect> {
        let Some(anchor) = self.session.resolve_analysis(key) else {
            return Vec::new();
        };
        self.select_with_frame(anchor, record_history, None, Some(key))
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
        self.select_with_frame(
            EntityAnchor::Packet(packet),
            record_history,
            Some(frame),
            None,
        )
    }

    fn select_with_frame(
        &mut self,
        anchor: EntityAnchor,
        record_history: bool,
        frame: Option<FrameId>,
        analysis: Option<analyzer_core::AnalysisKey>,
    ) -> Vec<AppEffect> {
        if self.transport_view != TransportView::Full
            && matches!(anchor, EntityAnchor::Transport(_))
        {
            return Vec::new();
        }
        if record_history {
            self.live.pin();
            if self.selection.anchor != anchor
                || self.selection.analysis != analysis
                || frame.is_some_and(|f| Some(f) != self.selection.selected_frame)
            {
                self.navigation
                    .history
                    .push(self.position_before_anchor(anchor));
            }
        }
        self.aligned_from = None;
        let effects = self.resolve_anchor(
            anchor,
            self.selection.preferred_role,
            None,
            None,
            frame,
            analysis,
        );
        if self.analysis_view.track_kind().is_some() {
            self.analysis_view = match self.stage_data {
                StageDataKind::Video { .. } => AnalysisView::Video,
                StageDataKind::Audio { .. } => AnalysisView::Audio,
                _ if matches!(anchor, EntityAnchor::TrackTime { .. }) => self.analysis_view,
                _ => AnalysisView::Bitstream,
            };
            self.remember_media_track();
        }
        effects
    }

    pub fn current_video_pin(&self) -> Option<crate::VideoPin> {
        let StageDataKind::Video { frame_id, .. } = self.stage_data else {
            return None;
        };
        Some(crate::VideoPin {
            frame: frame_id,
            selection: self.decode_selection,
        })
    }

    /// The coded picture that supplies the selected pixels, independently
    /// of the record that triggered a delayed or repeated output.
    pub fn video_producer(&self) -> Option<FrameId> {
        let pin = self.current_video_pin()?;
        if let Some(action) = pin.selection.producer(&self.session, pin.frame) {
            return Some(action.record);
        }
        (pin.selection == analyzer_playback::VideoSelection::Default
            && !self.session.presentation().clock_excluded(pin.frame)
            && self
                .session
                .presentation()
                .displays_for_record(pin.frame)
                .next()
                .is_none())
        .then_some(pin.frame)
    }

    /// Resolve against the selected picture, without assigning reference semantics
    /// to a manual pin. A different track can temporarily hide a pin.
    pub fn comparison_target(&self, comparison: crate::VideoComparison) -> Option<crate::VideoPin> {
        let StageDataKind::Video { frame_id, .. } = self.stage_data else {
            return None;
        };
        let target = match comparison {
            crate::VideoComparison::Pinned(pin) => {
                if !pin.selection.belongs_to(&self.session, pin.frame) {
                    return None;
                }
                pin
            }
            crate::VideoComparison::Reference(slot) => {
                let source = self.video_producer()?;
                let frame = slot.target(self.session.picture_references(source)?)?;
                crate::VideoPin::for_reference(&self.session, frame)?
            }
        };
        (self.session.frame(target.frame)?.track_id == self.session.frame(frame_id)?.track_id)
            .then_some(target)
    }

    fn resolve_anchor(
        &mut self,
        anchor: EntityAnchor,
        role: LayerRole,
        codec_unit: Option<SubUnitId>,
        layer: Option<InspectLayer>,
        frame: Option<FrameId>,
        analysis: Option<analyzer_core::AnalysisKey>,
    ) -> Vec<AppEffect> {
        self.snapshot_current_watches();
        let previous = self.selection.selected_frame;
        let previous_selection = self.decode_selection;
        self.selection = SelectionState::resolve_for(&self.session, anchor, role, frame);
        self.selection.analysis = analysis;
        if self.selection.selected_frame != previous {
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
        let effects = self.request_selected_decode();
        if (self.selection.selected_frame != previous
            || self.decode_selection != previous_selection)
            && matches!(
                self.video_focus.comparison,
                Some(crate::VideoComparison::Reference(_))
            )
        {
            self.video_focus.comparison = None;
        }
        effects
    }

    pub fn refresh_inspect_view(&mut self) {
        self.close_attachments();
        self.cancel_unit_request();
        self.unit_failure = None;
        self.packet_branch = None;
        self.expanded_paths.clear();
        self.source_folded = false;
        self.record_folded = false;
        self.watched_fields.clear();
        self.selection.clear_field();
        let Some(active_node) = self.selection.lineage_stack.active_node().cloned() else {
            self.inspect_view = None;
            self.inspect_error = None;
            return;
        };

        let root_node = self
            .selection
            .inspect_root(&self.session)
            .unwrap_or(&active_node);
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
                    // Open only the root and the path to an explicit target.
                    // Newly decoded subtrees follow the same disclosure rule.
                    for anc_id in view.tree.ancestors_and_self(id) {
                        let path = view.tree.node_path(anc_id);
                        self.expanded_paths.insert((view.target, path));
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
                    self.expanded_paths
                        .remove(&(view.target, view.tree.node_path(payload)));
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
        self.source_folded = false;
        self.record_folded = false;
        self.unit_request = None;
        if let Some(failure) = &mut self.unit_failure {
            failure.restore = None;
        }
        if let Some(parent) = node.parent {
            for ancestor in view.tree.ancestors_and_self(parent) {
                self.expanded_paths
                    .insert((view.target, view.tree.node_path(ancestor)));
            }
        }
        self.live.pin();
        self.selection.selected_node_id = Some(id);
        self.selection.set_cursor(None, None);
        Some(id)
    }

    /// A replacement arena or disclosure changes the selected row without
    /// changing the local address that was requested in this buffer.
    pub(super) fn reselect_at_cursor(&mut self, id: NodeId) {
        let byte = self.selection.selected_byte_offset;
        let bit = self.selection.bit_offset;
        if self.select_syntax_node(id).is_some() {
            self.selection.set_cursor(byte, bit);
        }
    }

    pub(crate) fn reveal_unit_source(
        &mut self,
        origin: analyzer_playback::prediction::UnitOrigin,
    ) -> Vec<AppEffect> {
        let Some(frame) = origin
            .resolve(&self.session)
            .and_then(|unit| self.session.frame(unit.frame_id))
        else {
            return Vec::new();
        };
        let Some(current) = self
            .selection
            .selected_frame
            .and_then(|id| self.session.frame(id))
        else {
            return Vec::new();
        };
        if current.track_id != frame.track_id || current.codec != frame.codec {
            return Vec::new();
        }
        let anchor = EntityAnchor::SubUnit(origin.unit);
        let effects = self.open_in_view(AnalysisView::Bitstream, anchor);
        if self.selection.anchor != anchor || self.analysis_view != AnalysisView::Bitstream {
            return effects;
        }
        if let Some(slot) = self.selection.lineage_stack.slots.iter().position(|s| {
            s.role == LayerRole::CodecUnit
                && s.siblings
                    .iter()
                    .any(|n| n.sub_unit_id == Some(origin.unit))
        }) {
            self.selection
                .restore_codec_unit(origin.unit, LayerRole::CodecUnit);
            self.select_lineage_slot(slot);
        }
        // Only a verified mounted unit can convert a local bit coordinate
        // into this view. A fragmented sample can have many physical ranges.
        let Some(byte) = self
            .inspect_view
            .as_ref()
            .and_then(|view| view.region_for_unit(&self.session, origin.unit))
            .and_then(|region| {
                region
                    .start
                    .checked_add(u32::try_from(origin.bits.start / 8).ok()?)
            })
        else {
            return effects;
        };
        self.select_bit(BitPos::new(byte, (origin.bits.start % 8) as u8));
        self.inspector_data_mode = InspectorDataMode::ForceHex;
        self.ensure_field_visible();
        effects
    }

    pub(crate) fn reveal_audio_source(
        &mut self,
        origin: analyzer_playback::AudioOrigin,
    ) -> Vec<AppEffect> {
        let Some(current) = self
            .selection
            .selected_frame
            .and_then(|id| self.session.frame(id))
        else {
            return Vec::new();
        };
        let Some(frame) = self.session.frame(origin.frame_id) else {
            return Vec::new();
        };
        if origin.bits.is_empty()
            || frame.kind != analyzer_core::FrameKind::Audio
            || current.track_id != frame.track_id
            || current.codec != frame.codec
            || self.session.sample_binding(frame) != self.session.sample_binding(current)
            || current.kind != analyzer_core::FrameKind::Audio
            || !self.session.sample_ranges(frame).iter().any(|range| {
                range.start as u64 * 8 <= origin.bits.start
                    && origin.bits.end <= range.end as u64 * 8
            })
        {
            return Vec::new();
        }
        let first = (origin.bits.start / 8) as usize;
        let last = ((origin.bits.end - 1) / 8) as usize;
        let anchor = EntityAnchor::Frame(frame.id);
        let stack = self.session.resolve_lineage(anchor);
        let local = |backing: &analyzer_core::ByteBacking| {
            let offset = backing.local_byte(first)?;
            (backing.local_byte(last)? == offset.checked_add(last - first)?).then_some(offset)
        };
        let Some((slot, sibling)) = stack.slots.iter().enumerate().rev().find_map(|(i, slot)| {
            slot.siblings
                .iter()
                .position(|node| local(&node.backing).is_some())
                .map(|j| (i, j))
        }) else {
            return Vec::new();
        };
        let effects = self.open_in_view(AnalysisView::Bitstream, anchor);
        if self.selection.anchor != anchor || self.analysis_view != AnalysisView::Bitstream {
            return effects;
        }
        if let Some(layer) = self.selection.lineage_stack.slots.get_mut(slot) {
            layer.active_idx = sibling;
            self.select_lineage_slot(slot);
            // A codec subtree may be mounted under a larger record. The hex
            // cursor is relative to the displayed root, even for a sibling AU.
            let Some(byte) = self
                .inspect_view
                .as_ref()
                .and_then(|view| local(&view.backing))
                .and_then(|offset| u32::try_from(offset).ok())
            else {
                return effects;
            };
            self.select_bit(BitPos::new(byte, (origin.bits.start % 8) as u8));
            self.inspector_data_mode = InspectorDataMode::ForceHex;
            self.ensure_field_visible();
        }
        effects
    }

    pub fn select_byte_offset(&mut self, byte_idx: usize) -> Option<NodeId> {
        self.select_local_position(byte_idx, None)
    }

    pub(crate) fn select_local_position(
        &mut self,
        byte_idx: usize,
        bit: Option<u8>,
    ) -> Option<NodeId> {
        self.select_position(
            BitPos::new(byte_idx.try_into().ok()?, bit.unwrap_or(0)),
            bit.is_some(),
        )
    }

    /// A byte-range action can refer to a container with a more specific field
    /// at its first byte. Prefer the whole matching span for this action.
    pub(crate) fn inspect_byte_range(&mut self, range: std::ops::Range<usize>) -> Option<NodeId> {
        self.reveal_syntax(Expansion::Byte(range.start));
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
        self.selection.set_cursor(Some(range.start), None);
        self.inspector_data_mode = InspectorDataMode::ForceHex;
        Some(id)
    }

    pub(crate) fn select_bit(&mut self, pos: BitPos) -> Option<NodeId> {
        self.select_position(pos, true)
    }

    fn select_position(&mut self, pos: BitPos, explicit_bit: bool) -> Option<NodeId> {
        let byte_idx = pos.byte as usize;
        if pos.bit >= 8 || byte_idx >= self.inspect_view.as_ref()?.raw_bytes.len() {
            return None;
        }
        self.reveal_syntax(Expansion::Byte(byte_idx));
        let view = self.inspect_view.as_ref()?;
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
        let hit = hit?;
        let id = if self.request_unit_at(hit, pos, None) {
            self.selection.selected_node_id?
        } else {
            self.select_syntax_node(hit)?
        };
        self.selection
            .set_cursor(Some(byte_idx), explicit_bit.then_some(pos.bit));
        Some(id)
    }

    /// Default watches are real fields of the current syntax tree. Explicit pins and
    /// removals survive a visit to another layer without leaking into unrelated protocols.
    pub(super) fn refresh_watches(&mut self) {
        self.watched_fields.clear();
        let Some(view) = &self.inspect_view else {
            return;
        };
        let names: &[&str] = view.profile.watches;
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
    use analyzer_core::InspectTarget;
    use analyzer_inputs::{
        HttpPartKind, SignalingEvent, TransportEvent, TransportId, WireRecord, demo,
    };

    #[test]
    fn split_fields_keep_the_selected_record_and_show_the_complete_picture() {
        let data = include_bytes!("../../../decode/tests/paff-samples.mp4");
        let session =
            analyzer_inputs::Inputs::from_bytes("fields.mp4", data.as_slice().into(), None)
                .unwrap();
        let first = FrameId(1);
        let second = FrameId(2);
        let slice = session.picture_references(first).unwrap().slices[1].sub_unit_id;
        let mut tab = SessionState::new(SessionId(1), "fields".into(), None, false, session).0;
        for anchor in [EntityAnchor::Frame(second), EntityAnchor::SubUnit(slice)] {
            tab.select_anchor(anchor, true);
            assert_eq!(tab.selection.anchor, anchor);
            assert_eq!(tab.selection.selected_frame, Some(second));
            assert!(
                matches!(tab.stage_data, StageDataKind::Video { frame_id, .. } if frame_id == first)
            );
        }
    }

    #[test]
    fn block_links_are_local_to_the_exact_input_revision_and_coded_unit() {
        use analyzer_playback::prediction::UnitOrigin;
        let session = analyzer_inputs::Inputs::from_bytes(
            "linked.h264",
            include_bytes!("../../../decode/tests/avc_cavlc.h264")
                .as_slice()
                .into(),
            Some(std::path::Path::new("linked.h264")),
        )
        .unwrap();
        let frame = session
            .frames
            .iter()
            .rev()
            .find(|f| f.kind == analyzer_core::FrameKind::VideoKey)
            .unwrap();
        let slices = &session.picture_references(frame.id).unwrap().slices;
        let first = slices[0].sub_unit_id;
        let unit = slices[1].sub_unit_id;
        let link = UnitOrigin {
            source_id: session.source_id,
            revision: session.revision,
            unit,
            bits: 41..47,
        };
        let mut tab = SessionState::new(SessionId(1), "linked".into(), None, false, session).0;
        tab.select_anchor(EntityAnchor::SubUnit(first), true);
        for stale in [
            UnitOrigin {
                source_id: analyzer_core::SourceId::allocate(),
                ..link.clone()
            },
            UnitOrigin {
                revision: u64::MAX,
                ..link.clone()
            },
            UnitOrigin {
                unit: SubUnitId(u32::MAX),
                ..link.clone()
            },
            UnitOrigin {
                bits: 6..6,
                ..link.clone()
            },
            UnitOrigin {
                bits: 41..u64::MAX,
                ..link.clone()
            },
        ] {
            assert!(tab.reveal_unit_source(stale).is_empty());
            assert_eq!(tab.selection.anchor, EntityAnchor::SubUnit(first));
        }
        tab.reveal_unit_source(link);
        assert_eq!(tab.selection.selected_sub_unit, Some(unit));
        let view = tab.inspect_view.as_ref().unwrap();
        let region = view.region_for_unit(&tab.session, unit).unwrap();
        assert_eq!(
            tab.selection.selected_byte_offset,
            Some(region.start as usize + 5)
        );
        let pos = BitPos::new(region.start + 5, 1);
        assert_eq!(tab.selection.selected_bit(), Some(pos));
        assert_eq!(tab.inspector_data_mode, InspectorDataMode::ForceHex);
        tab.navigate_back();
        assert_eq!(tab.selection.selected_sub_unit, Some(first));
        assert_eq!(tab.selection.selected_bit(), None);
        tab.navigate_forward();
        assert_eq!(tab.selection.selected_sub_unit, Some(unit));
        assert_eq!(tab.selection.selected_bit(), Some(pos));
    }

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
        let session = analyzer_inputs::Inputs::from_bytes(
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
            analyzer_inputs::targets::ANNEX_B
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
            restored.restore_layer(&tab.selection, &tab.session);
            assert_eq!(restored.selected_packet, Some(PacketId(expected)));
            assert_eq!(restored.selected_sub_unit, unit);
            assert_eq!(restored.lineage_stack, tab.selection.lineage_stack);
            let root = restored.inspect_root(&tab.session).unwrap();
            assert_eq!(root.target, analyzer_inputs::targets::ANNEX_B);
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
        let session = analyzer_inputs::Inputs::from_bytes(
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
            analyzer_inputs::Inputs::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None)
                .unwrap();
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
                summary: kind.wire().label.into(),
                byte_range: 0..0,
                inspect_target: kind.wire().target,
                wire: Some(WireRecord {
                    kind: kind.wire(),
                    chunk_number: (kind == HttpPartKind::Chunk).then_some(1),
                    bytes: raw.into(),
                    data_range,
                    media: Vec::new(),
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
            analyzer_inputs::Inputs::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None)
                .unwrap();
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
            evidence: analyzer_core::SignalingEvidence::Redacted("RTSP/1.0 200\nCSeq: 11".into()),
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
        assert_eq!(view.target, analyzer_inputs::targets::FLV_TAG);
        assert!(matches!(
            view.backing,
            analyzer_core::ByteBacking::StreamSlice { .. }
        ));
    }

    fn large_ctts_tab() -> (SessionState, PacketId, usize) {
        let (mp4_bytes, last_offset_byte) = demo::build_three_track_large_ctts_mp4(16_243);
        let session =
            analyzer_inputs::Inputs::from_bytes("large_ctts.mp4", mp4_bytes, None).unwrap();
        let moov_packet = session
            .packets
            .iter()
            .find(|p| p.summary.contains("moov"))
            .map(|p| p.id)
            .unwrap_or(PacketId(1));
        let (mut tab, _) = SessionState::new(SessionId(1), "mp4".into(), None, false, session);
        tab.select_anchor(EntityAnchor::Packet(moov_packet), true);

        (tab, moov_packet, last_offset_byte)
    }

    #[test]
    fn history_restores_an_intermediate_group_without_expanding_its_entries() {
        let (mut tab, _, _) = large_ctts_tab();
        let root = tab.inspect_view.as_ref().unwrap().tree.omitted_ranges()[0].id;
        assert!(tab.expand_syntax_node(root));
        let tree = &tab.inspect_view.as_ref().unwrap().tree;
        let group = tree.find_by_path("ctts.entries[64..4160]").unwrap().id;
        let before = tree.coverage();
        tab.select_syntax_node(group);
        let saved = tab.current_position();
        tab.select_anchor(EntityAnchor::Packet(PacketId(0)), true);
        tab.navigate_back();
        assert_eq!(tab.current_position().field, saved.field);
        let tree = &tab.inspect_view.as_ref().unwrap().tree;
        assert_eq!(tree.coverage(), before);
        assert!(tree.find_by_path("ctts.entries[64]").is_none());
    }

    fn full_budget_tab() -> (SessionState, PacketId, usize, NodeId) {
        let (mut tab, moov, last_byte) = large_ctts_tab();
        tab.analysis_view = AnalysisView::Bitstream;
        let view = Arc::make_mut(tab.inspect_view.as_mut().unwrap());
        let range = view.tree.omitted_ranges()[0].id;
        // Fill the node budget without changing which entries are omitted.
        let template = view.tree.nodes[1].clone();
        while view.tree.nodes.len() < wire_codec::SyntaxTree::MAX_NODES {
            let mut n = template.clone();
            n.id = NodeId(view.tree.nodes.len() as u32);
            view.tree.nodes.push(n);
        }
        (tab, moov, last_byte, range)
    }

    #[test]
    fn automatic_reveal_remembers_budget_rejections_for_byte_and_path() {
        let path = "ctts.entries[16242].sample_offset";
        for by_byte in [true, false] {
            let (mut tab, _, last_byte, range) = full_budget_tab();
            let view = tab.inspect_view.as_ref().unwrap();
            assert!(
                view.can_expand(Expansion::Byte(last_byte))
                    && view.can_expand(Expansion::Restore(path))
            );
            let old = view.tree.coverage();
            if by_byte {
                tab.reveal_syntax(Expansion::Byte(last_byte));
            } else {
                tab.reveal_syntax(Expansion::Restore(path));
            }
            let view = tab.inspect_view.as_ref().unwrap();
            assert!(view.range_blocked(range));
            assert_eq!(view.tree.coverage(), old);
            assert!(!view.can_expand(Expansion::Byte(last_byte)));
            assert!(!view.can_expand(Expansion::Restore(path)));
        }
    }

    #[test]
    fn expansion_budget_is_visible_and_rejected_range_is_disabled_until_reopen() {
        let (mut tab, moov, last_byte, range) = full_budget_tab();
        let old = tab.inspect_view.as_ref().unwrap().tree.coverage();
        assert!(!tab.expand_syntax_node(range));
        let view = tab.inspect_view.as_ref().unwrap();
        assert_eq!(view.tree.coverage(), old);
        assert!(view.expansion_limited() && view.range_blocked(range));
        assert!(!view.expandable(range));
        assert!(view.error_message.is_none());
        tab.select_syntax_node(range);
        assert_eq!(
            tab.context_guide().body,
            rust_i18n::t!("bitstream_expand_budget")
        );
        tab.select_anchor(EntityAnchor::Packet(PacketId(0)), false);
        tab.select_anchor(EntityAnchor::Packet(moov), false);
        assert!(!tab.inspect_view.as_ref().unwrap().expansion_limited());
        assert!(tab.select_byte_offset(last_byte).is_some());
    }

    #[test]
    fn reveal_mp4_drills_through_nested_omitted_ranges_for_byte_and_path_restore() {
        let (mut tab, moov_packet, last_offset_byte) = large_ctts_tab();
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

        let pin = saved.field.unwrap().path;
        tab.toggle_watch_path(pin.clone());
        assert!(tab.watched_fields.contains(&pin));

        // Navigate away and back -> restores exact field inside nested OmittedRange.
        tab.select_anchor(EntityAnchor::Packet(PacketId(0)), true);
        tab.navigate_back();
        assert!(tab.watched_fields.contains(&pin));
        let restored = tab.selection.selected_node_id.unwrap();
        let view = tab.inspect_view.as_ref().unwrap();
        assert_eq!(
            view.tree.get(restored).unwrap().value,
            wire_codec::SyntaxValue::Int(-777)
        );

        // Fresh moov view -> restore using logical path without wrapper segments.
        tab.select_anchor(EntityAnchor::Packet(PacketId(0)), false);
        tab.select_anchor(EntityAnchor::Packet(moov_packet), false);
        assert!(!tab.watched_fields.contains(&pin));
        tab.select_byte_offset(last_offset_byte).unwrap();
        assert!(tab.watched_fields.contains(&pin));
        tab.refresh_inspect_view();
        let logical_field = crate::FieldPosition {
            target: analyzer_inputs::targets::ISOBMFF_BOX,
            path: "ctts.entries[16242].sample_offset".to_owned(),
            byte: Some(last_offset_byte),
            bit: None,
            context_byte: None,
            pending_bit: None,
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
