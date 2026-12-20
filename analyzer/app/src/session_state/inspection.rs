use std::sync::Arc;

use analyzer_core::{
    ByteBacking, EntityAnchor, Expansion, InspectTarget, InspectView, PacketId, SubUnitId,
    inspect_lineage_node,
};
use wire_codec::NodeId;

use super::SessionState;

/// A split tag is parsed against the complete media bytes. Keep its enclosing
/// HTTP tree mounted separately, since the two trees have different coordinates.
/// A node ID is meaningful only in its own tree.
pub struct PacketBranch {
    pub parent: Arc<InspectView>,
    pub node: NodeId,
    pub packet: PacketId,
}

use crate::projection::SyntaxLayers;
pub use crate::projection::{SyntaxLayer, SyntaxScope};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SyntaxRow {
    pub id: NodeId,
    pub depth: usize,
    pub enclosing: bool,
    pub has_children: bool,
    pub layer: SyntaxLayer,
}

fn root_layer(view: &InspectView) -> SyntaxLayer {
    use analyzer_core::inspect::SyntaxScope as Layer;
    match view.profile.scope {
        Layer::Transport => SyntaxLayer::Transport,
        Layer::Container => SyntaxLayer::Container,
        Layer::Codec => SyntaxLayer::Codec,
    }
}

fn codec_root(view: &InspectView, node: &wire_codec::SyntaxNode) -> bool {
    view.profile.codec_roots.contains(&node.name())
}

/// Unit trees use local coordinates. Keep the enclosing view and its
/// selection intact for the return trip, even when the packet embeds units.
pub(super) struct UnitBranch {
    unit: SubUnitId,
    focused: Option<usize>,
    parent: Arc<InspectView>,
    node: Option<NodeId>,
    byte: Option<usize>,
    domain: Option<crate::ByteDomain>,
    scope: SyntaxScope,
}

impl SessionState {
    pub fn detailed_unit(&self) -> Option<SubUnitId> {
        self.unit_branch.as_ref().map(|b| b.unit)
    }

    /// A byte or field picked in an enclosing record can belong to a
    /// different unit than the anchor used to navigate to this record.
    pub fn syntax_unit(&self) -> Option<SubUnitId> {
        if let Some(id) = self.detailed_unit() {
            return Some(id);
        }
        let view = self.inspect_view.as_ref()?;
        if self.packet_branch.is_some() {
            return None;
        }
        let frame = self.session.frame(self.inspected_frame()?)?;
        let picture = |id| {
            self.session
                .presentation()
                .action_for_unit(id)
                .is_some_and(|a| {
                    !matches!(
                        a.kind,
                        analyzer_core::presentation::ActionKind::Configure(_)
                    )
                })
        };
        let anchor = self.selection.selected_sub_unit.filter(|&id| {
            self.session
                .sub_unit(id)
                .is_some_and(|u| u.frame_id == frame.id)
        });
        let ByteBacking::StreamSlice { layer_range, .. } = &view.backing else {
            return anchor.filter(|&id| picture(id));
        };
        let selected = self
            .selection
            .selected_byte_offset
            .map(|byte| byte..byte.saturating_add(1))
            .or_else(|| {
                Some(
                    view.tree
                        .get(self.selection.selected_node_id?)?
                        .span
                        .byte_range(),
                )
            });
        let mut sole = None;
        let mut count = 0;
        for &id in &frame.sub_units {
            let range = &self.session.sub_unit(id)?.byte_range;
            if range.start < layer_range.start || range.end > layer_range.end {
                continue;
            }
            let coded = picture(id);
            if let Some(local) = &selected
                && !local.is_empty()
                && local.start >= range.start - layer_range.start
                && local.end <= range.end - layer_range.start
                && (coded || anchor.is_some() || self.selection.selected_byte_offset.is_some())
            {
                return coded.then_some(id);
            }
            if coded {
                count += 1;
                sole = Some(id);
            }
        }
        if self.selection.selected_byte_offset.is_some() {
            return None;
        }
        match anchor {
            Some(id) => picture(id).then_some(id),
            None if count == 1 => sole,
            None => None,
        }
    }

    /// The hex view uses unit-local offsets while the detailed tree is open.
    /// Keep the original parent unchanged through any number of focused reads.
    pub fn unit_focus_byte(&self) -> Option<usize> {
        let branch = self.unit_branch.as_ref()?;
        let view = self.inspect_view.as_ref()?;
        let byte = self.selection.selected_byte_offset?;
        ((view.tree.output_budget_exhausted || branch.focused.is_some())
            && branch.focused != Some(byte)
            && byte < view.raw_bytes.len())
        .then_some(byte)
    }

    pub fn show_unit_syntax(
        &mut self,
        id: SubUnitId,
        view: InspectView,
        focus: Option<usize>,
    ) -> bool {
        if !view.belongs_to(&self.session)
            || self.syntax_unit() != Some(id)
            || self.unit_branch.is_some() != focus.is_some()
            || self.unit_focus_byte() != focus
        {
            return false;
        }
        let Some(unit) = self.session.sub_unit(id) else {
            return false;
        };
        let ByteBacking::StreamSlice { layer_range, .. } = &view.backing else {
            return false;
        };
        if view.target != unit.inspect_target
            || layer_range != &unit.byte_range
            || layer_range.len() != view.raw_bytes.len()
        {
            return false;
        }
        if let Some(branch) = &mut self.unit_branch {
            branch.focused = focus;
        } else {
            let Some(parent) = self.inspect_view.take() else {
                return false;
            };
            self.unit_branch = Some(UnitBranch {
                unit: id,
                focused: None,
                parent,
                node: self.selection.selected_node_id,
                byte: self.selection.selected_byte_offset,
                domain: self.byte_domain,
                scope: self.syntax_scope,
            });
        }
        self.selection.selected_node_id = view.tree.root().map(|n| n.id);
        self.selection.selected_byte_offset = None;
        self.inspect_error = view.error_message.clone();
        self.inspect_view = Some(Arc::new(view));
        self.byte_domain = Some(crate::ByteDomain::Media);
        self.syntax_scope = SyntaxScope::default();
        if let Some(byte) = focus {
            self.select_byte_offset(byte);
        }
        self.refresh_watches();
        true
    }

    pub fn leave_unit_syntax(&mut self) {
        let Some(branch) = self.unit_branch.take() else {
            return;
        };
        self.inspect_error = branch.parent.error_message.clone();
        self.inspect_view = Some(branch.parent);
        self.selection.selected_node_id = branch.node;
        self.selection.selected_byte_offset = branch.byte;
        self.byte_domain = branch.domain;
        self.syntax_scope = branch.scope;
        self.refresh_watches();
    }
}

impl SessionState {
    /// The navigation anchor remains the HTTP record while a nested sample
    /// supplies the frame for timing, playback and diagnostic evidence.
    pub fn inspected_frame(&self) -> Option<analyzer_core::FrameId> {
        self.inspected_media().1
    }

    pub(crate) fn inspected_media(&self) -> (Option<PacketId>, Option<analyzer_core::FrameId>) {
        let packet = self.inspected_packet();
        // One mdat can contain many tracks. A selected nested sample
        // takes precedence over the packet's first (or previously active) frame.
        let nested = self.inspect_view.as_ref().and_then(|view| {
            let mut id = self.selection.selected_node_id?;
            loop {
                if let Some(sample) = view.sample_at(id) {
                    return Some(sample);
                }
                id = view.tree.get(id)?.parent?;
            }
        });
        let frame = self
            .detailed_unit()
            .and_then(|id| self.session.sub_unit(id).map(|unit| unit.frame_id))
            .or(nested)
            .or(self.selection.selected_frame)
            .or_else(|| self.session.packet(packet?)?.frame_id);
        (packet, frame)
    }

    /// A transport field may be inside a mounted tag or box. Keep the
    /// inspectable packet distinct from the outer navigation anchor.
    pub fn inspected_packet(&self) -> Option<PacketId> {
        if !matches!(self.selection.anchor, EntityAnchor::Transport(_)) {
            return self.selection.selected_packet;
        }
        if let Some(branch) = &self.packet_branch {
            return Some(branch.packet);
        }
        let view = self.inspect_view.as_ref()?;
        let mut id = self.selection.selected_node_id?;
        loop {
            if let Some((packet, _)) = view.transport_packet(id) {
                return Some(packet);
            }
            id = view.tree.get(id)?.parent?;
        }
    }

    /// Resolve the parser's actual length field. Do not assume four-byte
    /// prefixes, a fixed FLV header size or a particular fixture frame ID.
    pub fn damaged_length(&self) -> Option<(NodeId, u64, usize)> {
        let view = self.inspect_view.as_ref()?;
        let ByteBacking::StreamSlice { layer_range, .. } = &view.backing else {
            return None;
        };
        let frame = self.session.frame(self.inspected_frame()?)?;
        if !frame.is_corrupted {
            return None;
        }
        view.tree.nodes.iter().find_map(|node| {
            if node.name() != "nalu_length" {
                return None;
            }
            let wire_codec::SyntaxValue::UInt(declared) = node.value else {
                return None;
            };
            let start = layer_range.start.checked_add(node.span.byte_range().end)?;
            let available = frame.payload_range.end.checked_sub(start)?;
            (start >= frame.payload_range.start && declared > available as u64)
                .then_some((node.id, declared, available))
        })
    }

    pub(crate) fn trace_frame(
        &mut self,
        frame: analyzer_core::FrameId,
        http: bool,
    ) -> Vec<crate::AppEffect> {
        if self.session.frame(frame).is_none() {
            return vec![];
        }
        let mut effects =
            self.open_in_view(crate::AnalysisView::Bitstream, EntityAnchor::Frame(frame));
        self.syntax_scope = SyntaxScope::default();
        self.byte_domain = Some(crate::ByteDomain::Media);
        self.inspector_data_mode = crate::InspectorDataMode::ForceHex;
        if let Some((field, ..)) = self.damaged_length() {
            self.select_syntax_node(field);
        }
        if http
            && self.transport_view == crate::TransportView::Full
            && let Some(view) = &self.inspect_view
            && let ByteBacking::StreamSlice { layer_range, .. } = &view.backing
            && let Some(node) = self
                .selection
                .selected_node_id
                .and_then(|id| view.tree.get(id))
        {
            let local = node.span.byte_range();
            let media = layer_range.start + local.start..layer_range.start + local.end;
            if let Some(segment) = self.session.wire_media_spans(media).first()
                && let Some((record, byte)) = self
                    .session
                    .wire_record_at(analyzer_core::WireDirection::Rx, segment.wire.start)
            {
                effects.extend(self.select_anchor(EntityAnchor::Transport(record), false));
                self.byte_domain = Some(crate::ByteDomain::Received);
                self.inspector_data_mode = crate::InspectorDataMode::ForceHex;
                self.inspect_payload_byte(byte);
            }
        }
        effects
    }

    pub(crate) fn reveal_transport_payload(&mut self) {
        self.leave_packet();
        let Some(view) = &self.inspect_view else {
            return;
        };
        let Some(id) = view.transport_payload() else {
            return;
        };
        // This explicit action reveals both the payload and its packet rows.
        self.syntax_scope.path_only = false;
        self.syntax_scope.layers = self
            .syntax_scope
            .layers
            .with(SyntaxLayer::Transport, true)
            .with(SyntaxLayer::Container, true);
        self.collapsed_paths
            .remove(&(view.target, view.tree.node_path(id)));
        self.select_syntax_node(id);
    }

    /// Expand packets and samples inside their original tree. For split packets,
    /// retain the enclosing row and insert a second tree with its own addresses.
    pub(crate) fn expand_syntax_node(&mut self, id: NodeId) -> bool {
        let Some(view) = &mut self.inspect_view else {
            return false;
        };
        if view.expandable(id) {
            match Arc::make_mut(view).expand(&self.session, Expansion::Node(id)) {
                Ok(true) => {}
                Ok(false) => return false,
                Err(err) => {
                    // The tree is unchanged; the row stays an omitted range.
                    report_expand_failure("inspect.expand_syntax_node", &err);
                    return false;
                }
            }
            self.collapsed_paths
                .remove(&(view.target, view.tree.node_path(id)));
            self.select_syntax_node(id);
            self.refresh_watches();
            return true;
        }
        let Some((packet, complete)) = view.transport_packet(id) else {
            return false;
        };
        let selected = if complete {
            if !Arc::make_mut(view).expand_transport_packet(&self.session, id) {
                return false;
            }
            self.collapsed_paths
                .remove(&(view.target, view.tree.node_path(id)));
            id
        } else {
            let stack = self.session.resolve_lineage(EntityAnchor::Packet(packet));
            let Some(layer) = stack.active_node() else {
                return false;
            };
            let Ok(child) = inspect_lineage_node(&self.session, layer) else {
                return false;
            };
            let Some(root) = child.tree.root().map(|node| node.id) else {
                return false;
            };
            if !child.profile.packet_envelope {
                return false;
            }
            self.collapsed_paths
                .remove(&(child.target, child.tree.node_path(root)));
            self.packet_branch = Some(PacketBranch {
                parent: view.clone(),
                node: id,
                packet,
            });
            *view = Arc::new(child);
            self.inspect_error = view.error_message.clone();
            if self.byte_domain.is_none() {
                self.byte_domain = Some(crate::ByteDomain::Received);
            }
            self.unfold_packet_ancestors();
            root
        };
        self.select_syntax_node(selected);
        self.refresh_watches();
        true
    }

    pub(crate) fn leave_packet(&mut self) {
        if let Some(branch) = self.packet_branch.take() {
            self.inspect_error = branch.parent.error_message.clone();
            self.inspect_view = Some(branch.parent);
            self.select_syntax_node(branch.node);
            self.refresh_watches();
        }
    }

    /// A byte within chunk data selects the most specific known packet field.
    /// Keep a plain byte selection for preambles, framing and incomplete data.
    pub(crate) fn inspect_payload_byte(&mut self, local: usize) {
        let Some(view) = &self.inspect_view else {
            return;
        };
        if let ByteBacking::Transport { transport_id, .. } = view.backing
            && let Some(packet) = self.session.transport_packet_at(transport_id, local)
            && let Some(node) = {
                view.transport_packet_nodes()
                    .find_map(|(node, id)| (id == packet.id).then_some(node))
            }
            && let Some(media) = self
                .session
                .transport_event(transport_id)
                .and_then(|e| e.wire.as_ref())
                .and_then(|h| h.media_offset(local))
        {
            let offset = media - packet.byte_range.start;
            let _ = self.expand_syntax_node(node);
            if self.packet_branch.is_some() {
                self.select_byte_offset(offset);
                return;
            }
        }
        self.select_byte_offset(local);
    }

    pub fn is_path_collapsed(&self, target: InspectTarget, path: &str) -> bool {
        !self.collapsed_paths.is_empty()
            && self.collapsed_paths.contains(&(target, path.to_owned()))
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

    /// Include collapsed structures in the picker. An unexpanded packet
    /// exposes its container now and its codec only after a successful parse.
    pub fn syntax_layers(&self) -> SyntaxLayers {
        let mut layers = SyntaxLayers::NONE;
        for view in self
            .inspect_view
            .iter()
            .chain(self.packet_branch.iter().map(|b| &b.parent))
        {
            layers = layers.with(root_layer(view), true);
            if view.transport_payload().is_some() && view.transport_packet_nodes().next().is_some()
            {
                layers = layers.with(SyntaxLayer::Container, true);
            }
            if view.tree.nodes.iter().any(|node| codec_root(view, node)) {
                layers = layers.with(SyntaxLayer::Codec, true);
            }
        }
        layers
    }

    pub(crate) fn selected_syntax_layer(&self) -> Option<SyntaxLayer> {
        let view = self.inspect_view.as_ref()?;
        let id = self.selection.selected_node_id?;
        let mut layer = root_layer(view);
        for id in view.tree.ancestors_and_self(id) {
            if view.transport_packet(id).is_some() {
                layer = SyntaxLayer::Container;
            } else if view.tree.get(id).is_some_and(|node| codec_root(view, node)) {
                layer = SyntaxLayer::Codec;
            }
        }
        Some(layer)
    }

    /// A byte or field destination can belong to a hidden layer. Reveal
    /// that layer alone while keeping unrelated filters and the exact byte.
    pub(crate) fn ensure_field_visible(&mut self) {
        if !self.syntax_scope.path_only
            && self.syntax_scope.layers != SyntaxLayers::ALL
            && let Some(layer) = self.selected_syntax_layer()
        {
            self.syntax_scope.layers = self.syntax_scope.layers.with(layer, true);
        }
        self.unfold_packet_ancestors();
    }

    // Remounting an entry from history must also open the enclosing HTTP
    // root, without changing which layers the saved entry requested.
    fn unfold_packet_ancestors(&mut self) {
        if let Some(branch) = &self.packet_branch
            && !self.collapsed_paths.is_empty()
        {
            let tree = &branch.parent.tree;
            for id in tree.ancestors_and_self(branch.node) {
                self.collapsed_paths
                    .remove(&(branch.parent.target, tree.node_path(id)));
            }
        }
    }

    pub(crate) fn reveal_field(&mut self) {
        if let Some(id) = self.selection.selected_node_id {
            let offset = self.selection.selected_byte_offset;
            self.select_syntax_node(id);
            self.selection.selected_byte_offset = offset;
            self.ensure_field_visible();
        }
    }

    /// Collapse only the roots currently shown by the layer filter. Keep
    /// the byte cursor and all nested expansion choices for Reveal.
    pub(crate) fn fold_syntax_roots(&mut self) {
        if self.syntax_scope.path_only {
            return;
        }
        for row in self
            .syntax_rows()
            .into_iter()
            .filter(|r| r.depth == 0 && r.has_children)
        {
            let owner = if row.enclosing {
                self.packet_branch.as_ref().map(|branch| &branch.parent)
            } else {
                self.inspect_view.as_ref()
            };
            if let Some(view) = owner {
                self.collapsed_paths
                    .insert((view.target, view.tree.node_path(row.id)));
            }
        }
    }

    pub fn syntax_rows(&self) -> Vec<SyntaxRow> {
        let Some(view) = &self.inspect_view else {
            return vec![];
        };
        let mut rows = Vec::new();
        let wanted = self.syntax_scope.layers;
        let visible = if wanted == SyntaxLayers::ALL || self.syntax_scope.path_only {
            SyntaxLayers::ALL
        } else {
            wanted.effective(self.syntax_layers())
        };
        if let Some(branch) = &self.packet_branch {
            self.append_rows(&branch.parent, true, 0, visible, &mut rows);
        } else {
            self.append_rows(view, false, 0, visible, &mut rows);
        }
        rows
    }

    fn append_rows(
        &self,
        view: &InspectView,
        enclosing: bool,
        base: usize,
        visible: SyntaxLayers,
        rows: &mut Vec<SyntaxRow>,
    ) {
        let branch = self.packet_branch.as_ref().filter(|_| enclosing);
        let selected = if enclosing {
            branch.map(|b| b.node)
        } else {
            self.selection.selected_node_id
        };
        let path = if self.syntax_scope.path_only {
            selected
                .map(|id| view.tree.ancestors_and_self(id))
                .unwrap_or_default()
        } else {
            vec![]
        };
        let mut parent = vec![false; view.tree.nodes.len()];
        for node in &view.tree.nodes {
            if let Some(id) = node.parent {
                parent[id.index()] = true;
            }
        }
        let mut folded = None;
        let mut levels: Vec<(SyntaxLayer, usize)> = Vec::new();
        for id in view.tree.preorder_ids() {
            let node = &view.tree.nodes[id.index()];
            if folded.is_some_and(|depth| node.depth > depth) {
                continue;
            }
            folded = None;
            levels.truncate(node.depth as usize);
            let (mut layer, depth) = levels.last().copied().unwrap_or((root_layer(view), base));
            let packet = view.transport_packet(id).is_some();
            if packet {
                layer = SyntaxLayer::Container;
            } else if codec_root(view, node) {
                layer = SyntaxLayer::Codec;
            }
            let mounted = branch.is_some_and(|b| b.node == id);
            let show = (path.is_empty() || path.contains(&id)) && visible.contains(layer);
            levels.push((layer, depth + usize::from(show)));
            if show {
                rows.push(SyntaxRow {
                    id,
                    depth,
                    enclosing,
                    has_children: parent[id.index()] || mounted,
                    layer,
                });
            }
            if mounted {
                if let Some(child) = &self.inspect_view {
                    self.append_rows(child, false, depth + usize::from(show), visible, rows);
                }
            } else if show
                && !self.syntax_scope.path_only
                && parent[id.index()]
                && !self.collapsed_paths.is_empty()
                && self
                    .collapsed_paths
                    .contains(&(view.target, view.tree.node_path(id)))
            {
                folded = Some(node.depth);
            }
        }
    }

    pub fn visible_syntax_nodes(&self) -> Vec<NodeId> {
        self.syntax_rows()
            .into_iter()
            .filter_map(|r| (!r.enclosing).then_some(r.id))
            .collect()
    }

    /// Standard tree keys act on visible rows. A split packet has two node
    /// namespaces, so crossing its root must restore the enclosing tree first.
    pub(crate) fn move_within_tree(&mut self, expand: bool) -> Option<NodeId> {
        let rows = self.syntax_rows();
        let Some(cursor) = rows
            .iter()
            .position(|r| !r.enclosing && self.selection.selected_node_id == Some(r.id))
        else {
            return self.select_syntax_node(rows.iter().find(|r| !r.enclosing)?.id);
        };
        let row = rows[cursor];
        let view = self.inspect_view.as_ref()?;
        let target = view.target;
        let path = view.tree.node_path(row.id);
        if expand
            && !row.has_children
            && (view.transport_packet(row.id).is_some() || view.expandable(row.id))
        {
            self.expand_syntax_node(row.id);
            return self.selection.selected_node_id;
        }
        if row.has_children && self.is_path_collapsed(target, &path) == expand {
            self.toggle_path_collapsed(target, path);
            return Some(row.id);
        }
        let next = if expand {
            rows.get(cursor + 1).filter(|r| r.depth > row.depth)?
        } else {
            rows[..cursor].iter().rev().find(|r| r.depth < row.depth)?
        };
        if next.enclosing {
            self.leave_packet()
        }
        self.select_syntax_node(next.id)
    }

    pub(crate) fn step_syntax_node(&mut self, forward: bool) -> Option<NodeId> {
        let rows = self.syntax_rows();
        let cursor = rows
            .iter()
            .position(|r| !r.enclosing && Some(r.id) == self.selection.selected_node_id);
        let index = match cursor {
            None => 0,
            Some(i) if forward => i + 1,
            Some(i) => i.checked_sub(1)?,
        };
        let row = rows.get(index)?;
        if row.enclosing {
            self.leave_packet();
        }
        self.select_syntax_node(row.id)
    }
}

/// Final handler for user-driven syntax expansion failures: log once, keep the view usable.
pub(super) fn report_expand_failure(operation: &'static str, err: &analyzer_core::ExpansionError) {
    use yams_diagnostics::Diagnostic;

    if tracing::enabled!(tracing::Level::WARN) {
        let report = yams_diagnostics::DiagnosticReport::capture(err)
            .with_fallback(err.diagnostic_or("analyzer.inspect.expand_failed"));
        tracing::warn!(
            operation,
            code = report.code(),
            truncated = report.truncated(),
            error = %report,
            "syntax expansion rejected"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AnalysisView, ByteDomain, SessionId};
    use analyzer_inputs::{
        FrameId, TransportId, WireDirection,
        demo::{build_demo_flv_bytes, http_flv_demo},
    };

    fn fixture() -> (SessionState, usize) {
        let bytes = build_demo_flv_bytes();
        let start = bytes
            .windows(8)
            .position(|p| p == [0, 0, 0, 64, 65, 154, 238, 255])
            .unwrap();
        let session = http_flv_demo(bytes).unwrap();
        let (mut tab, _) =
            SessionState::new(SessionId(12), "generated".into(), None, false, session);
        tab.set_analysis_view(AnalysisView::Bitstream);
        (tab, start)
    }

    #[test]
    fn tree_arrows_fold_descend_and_return_from_split_packets() {
        let (mut tab, start) = fixture();
        let record = tab.session.wire_media_spans(start..start + 4)[0].record;
        tab.select_anchor(EntityAnchor::Transport(record), true);
        let view = tab.inspect_view.clone().unwrap();
        let root = view.tree.root().unwrap().id;
        tab.select_syntax_node(root);
        assert_eq!(tab.move_within_tree(false), Some(root));
        assert_eq!(tab.syntax_rows().len(), 1);
        assert_eq!(tab.move_within_tree(true), Some(root));
        assert!(tab.syntax_rows().len() > 1);
        let first = tab.move_within_tree(true).unwrap();
        assert_eq!(view.tree.get(first).unwrap().parent, Some(root));
        let fragment = view
            .transport_packet_nodes()
            .find_map(|(node, id)| {
                (tab.session.packet(id)?.byte_range.contains(&start)).then_some(node)
            })
            .unwrap();
        tab.select_syntax_node(fragment);
        tab.move_within_tree(true);
        assert!(tab.packet_branch.is_some());
        tab.move_within_tree(false);
        assert!(tab.packet_branch.is_some());
        assert_eq!(tab.move_within_tree(false), Some(fragment));
        assert!(tab.packet_branch.is_none());
        assert_eq!(tab.selection.anchor, EntityAnchor::Transport(record));
    }

    #[test]
    fn hex_arrows_visit_framing_in_wire_order_and_skip_it_in_media_order() {
        let (mut tab, start) = fixture();
        let parts = tab.session.wire_media_spans(start..start + 4);
        tab.select_anchor(EntityAnchor::Transport(parts[0].record), true);
        let end = parts[0].wire.end;
        tab.select_display_byte(end - 1);
        assert_eq!(tab.adjacent_display_byte(1), Some(end));
        tab.byte_domain = Some(ByteDomain::Media);
        assert_eq!(tab.adjacent_display_byte(1), Some(parts[1].media.start));
        assert_eq!(tab.adjacent_display_byte(isize::MIN), None);
        assert_eq!(tab.adjacent_display_byte(isize::MAX), None);
    }

    #[test]
    fn split_packet_keeps_http_path_selection_and_history() {
        let (mut tab, start) = fixture();
        let parts = tab.session.wire_media_spans(start..start + 4);
        let chunk = EntityAnchor::Transport(parts[0].record);
        tab.select_anchor(chunk, true);
        tab.select_display_byte(parts[0].wire.start);
        assert_eq!(tab.selection.anchor, chunk);
        let view = tab.inspect_view.clone().unwrap();
        let field = view
            .tree
            .get(tab.selection.selected_node_id.unwrap())
            .unwrap();
        assert_eq!(field.name(), "nalu_length");
        let range = field.span.byte_range();
        let map = tab.byte_projection(&view);
        assert_eq!(map.domain, ByteDomain::Received);
        assert_eq!(
            map.display_ranges(range.clone()),
            vec![parts[0].wire.clone(), parts[1].wire.clone()]
        );
        assert_eq!(map.to_local(parts[0].wire.end), None);
        assert_eq!(map.to_local(parts[1].wire.start), Some(range.start + 2));
        let rows = tab.syntax_rows();
        let parent = tab.packet_branch.as_ref().unwrap();
        let i = rows
            .iter()
            .position(|row| row.enclosing && row.id == parent.node)
            .unwrap();
        assert!(rows[i].has_children);
        assert!(!rows[i + 1].enclosing);
        assert_eq!(rows[i + 1].depth, rows[i].depth + 1);
        assert!(
            rows.iter()
                .any(|row| !row.enclosing && row.id == field.id && row.layer == SyntaxLayer::Codec)
        );
        tab.select_display_byte(parts[1].wire.start);
        assert_eq!(tab.selection.selected_byte_offset, Some(range.start + 2));
        tab.byte_domain = Some(ByteDomain::Media);
        assert_eq!(
            tab.byte_projection(&view).display_ranges(range.clone()),
            vec![start..start + 4]
        );
        let pos = tab.current_position();
        tab.open_in_view(AnalysisView::Video, EntityAnchor::Frame(FrameId(3)));
        tab.navigate_back();
        assert_eq!(tab.current_position(), pos);
        tab.set_strip_transport(true);
        assert!(tab.packet_branch.is_none());
        assert_eq!(
            tab.current_position().field.unwrap().path,
            pos.field.unwrap().path
        );
        assert!(
            tab.byte_projection(tab.inspect_view.as_ref().unwrap())
                .alternative
                .is_none()
        );
    }

    #[test]
    fn framing_resolves_to_its_own_record_instead_of_a_media_field() {
        let (mut tab, start) = fixture();
        let parts = tab.session.wire_media_spans(start..start + 4);
        tab.select_anchor(EntityAnchor::Transport(parts[1].record), true);
        tab.select_display_byte(parts[1].wire.start);
        tab.select_display_byte(parts[0].wire.end);
        assert!(tab.packet_branch.is_none());
        assert_eq!(
            tab.selection.anchor,
            EntityAnchor::Transport(parts[0].record)
        );
        let view = tab.inspect_view.as_ref().unwrap();
        assert_eq!(
            view.tree
                .get(tab.selection.selected_node_id.unwrap())
                .unwrap()
                .name(),
            "chunk_delimiter"
        );
        tab.select_display_byte(1);
        assert_eq!(
            tab.selection.anchor,
            EntityAnchor::Transport(TransportId(1))
        );
        let tx = tab.session.wire_record_at(WireDirection::Tx, 1).unwrap();
        assert_eq!(tx.0, TransportId(0));
    }
    #[test]
    fn diagnostic_trace_uses_parsed_length_and_one_history_entry() {
        let (mut tab, start) = fixture();
        let frame = split_frame(&tab, start);
        let before = tab.current_position();
        tab.trace_frame(frame, false);
        let (field, declared, left) = tab.damaged_length().unwrap();
        assert_eq!((declared, left), (64, 4));
        assert_eq!(tab.selection.selected_node_id, Some(field));
        tab.navigate_back();
        assert_eq!(tab.current_position(), before);
        tab.trace_frame(frame, true);
        assert!(tab.packet_branch.is_some());
        assert!(
            tab.current_position()
                .field
                .unwrap()
                .path
                .ends_with("nalu_length")
        );
        tab.navigate_back();
        assert_eq!(tab.current_position(), before);
    }

    /// Select only the HTTP row. Expanding the child is a separate action.
    fn lazy_packet(tab: &mut SessionState, frame: FrameId) -> NodeId {
        let f = tab.session.frame(frame).unwrap();
        let packet = f.packet_ids[0];
        let chunk = tab.frame_wire_spans(f)[0].record;
        tab.select_anchor(EntityAnchor::Transport(chunk), true);
        tab.reveal_transport_payload();
        let node = tab
            .inspect_view
            .as_ref()
            .unwrap()
            .transport_packet_nodes()
            .find_map(|(node, id)| (id == packet).then_some(node))
            .unwrap();
        tab.select_syntax_node(node);
        assert_eq!(tab.inspected_frame(), Some(frame));
        node
    }

    fn split_frame(tab: &SessionState, start: usize) -> FrameId {
        tab.session
            .frames
            .iter()
            .find(|f| f.byte_range.contains(&start))
            .unwrap()
            .id
    }

    #[test]
    fn wire_history_restores_a_split_field_after_visiting_its_own_chunk_delimiter() {
        let (mut tab, start) = fixture();
        let fragment = tab.session.wire_media_spans(start..start + 4)[0].clone();
        let initial = tab.current_position();
        tab.select_anchor(EntityAnchor::Transport(fragment.record), true);
        tab.select_display_byte(fragment.wire.start);
        let field = tab.current_position();
        assert!(tab.packet_branch.is_some());
        tab.select_display_byte(fragment.wire.end);
        let delimiter = tab.current_position();
        assert_eq!(field.anchor, delimiter.anchor);
        assert!(
            delimiter
                .field
                .as_ref()
                .unwrap()
                .path
                .ends_with("chunk_delimiter")
        );
        assert!(tab.packet_branch.is_none());

        tab.fold_syntax_roots();
        tab.navigate_back();
        assert_eq!(tab.current_position(), field);
        assert!(tab.packet_branch.is_some());
        assert!(
            tab.visible_syntax_nodes()
                .contains(&tab.selection.selected_node_id.unwrap())
        );
        tab.navigate_forward();
        assert_eq!(tab.current_position(), delimiter);
        assert!(tab.packet_branch.is_none());
        tab.navigate_back();
        tab.navigate_back();
        assert_eq!(tab.current_position(), initial);
    }

    #[test]
    fn mounting_a_split_tag_unfolds_the_root_and_reveal_returns_to_the_http_payload() {
        let (mut tab, start) = fixture();
        let split = split_frame(&tab, start);
        let row = lazy_packet(&mut tab, split);
        let chunk = tab.selection.anchor;
        tab.fold_syntax_roots();
        assert_eq!(tab.syntax_rows().len(), 1);
        assert!(tab.expand_syntax_node(row));
        assert!(
            tab.visible_syntax_nodes()
                .contains(&tab.selection.selected_node_id.unwrap())
        );
        tab.syntax_scope = SyntaxScope {
            layers: SyntaxLayers::NONE.with(SyntaxLayer::Transport, true),
            path_only: true,
        };
        tab.reveal_transport_payload();
        assert_eq!(tab.selection.anchor, chunk);
        assert!(tab.packet_branch.is_none());
        let view = tab.inspect_view.as_ref().unwrap();
        assert_eq!(tab.selection.selected_node_id, view.transport_payload());
        assert!(tab.visible_syntax_nodes().contains(&row));
        assert!(!tab.syntax_scope.layers.contains(SyntaxLayer::Codec));
    }

    #[test]
    fn opening_a_packet_preserves_an_explicit_http_field_in_both_directions() {
        let (mut tab, start) = fixture();
        let fragment = tab.session.wire_media_spans(start..start + 4)[0].clone();
        let chunk = EntityAnchor::Transport(fragment.record);
        tab.select_anchor(chunk, true);
        tab.list_tab = crate::ListViewTab::Transport;
        tab.expanded_transport = Some(fragment.record);
        tab.reveal_transport_payload();
        let packet = tab
            .inspect_view
            .as_ref()
            .unwrap()
            .transport_packet_nodes()
            .next()
            .unwrap()
            .1;
        let delimiter = fragment.wire.end;
        tab.select_display_byte(delimiter);
        let position = tab.current_position();
        let field = position.field.as_ref().unwrap();
        assert!(field.path.ends_with("chunk_delimiter") && field.byte.is_some());
        tab.select_anchor(EntityAnchor::Packet(packet), true);
        let destination = tab.current_position();
        tab.navigate_back();
        assert_eq!(tab.current_position(), position);
        tab.navigate_forward();
        assert_eq!(tab.current_position(), destination);
        tab.navigate_back();
        assert_eq!(tab.current_position(), position);
    }

    #[test]
    fn an_unopened_split_packet_returns_to_the_http_row_not_its_media_root() {
        let (mut tab, start) = fixture();
        let split = split_frame(&tab, start);
        let row = lazy_packet(&mut tab, split);
        assert!(matches!(
            tab.inspect_view.as_ref().unwrap().transport_packet(row),
            Some((_, false))
        ));
        let position = tab.current_position();
        assert!(position.field.as_ref().unwrap().embedded_packet.is_none());
        tab.open_in_view(AnalysisView::Video, EntityAnchor::Frame(FrameId(3)));
        tab.navigate_back();
        assert!(tab.packet_branch.is_none());
        assert_eq!(tab.current_position(), position);
        assert_eq!(tab.selection.selected_node_id, Some(row));
    }

    #[test]
    fn map_opens_a_lazy_packet_before_resolving_the_inner_media_range() {
        for split in [false, true] {
            let (mut tab, start) = fixture();
            let frame = if split {
                split_frame(&tab, start)
            } else {
                FrameId(5)
            };
            lazy_packet(&mut tab, frame);
            let map = tab.record_map().unwrap();
            let nal = map
                .lanes
                .iter()
                .find(|r| r.layer == SyntaxLayer::Codec)
                .unwrap()
                .parts
                .last()
                .unwrap();
            tab.select_timing_field(frame, nal.field);
            let view = tab.inspect_view.as_ref().unwrap();
            let node = view
                .tree
                .get(tab.selection.selected_node_id.unwrap())
                .unwrap();
            assert_ne!(node.name(), "packet");
            let range = tab.record_map().unwrap().field_span.unwrap();
            assert!(
                nal.range.start <= range.start && range.end <= nal.range.end,
                "{range:?} in {:?}",
                nal.range
            );
            assert_eq!(tab.packet_branch.is_some(), split);
        }
    }

    #[test]
    fn hiding_http_preserves_a_bit_field_inside_a_complete_packet() {
        for through_bit in [false, true] {
            let (mut tab, _) = fixture();
            let row = lazy_packet(&mut tab, FrameId(5));
            assert!(tab.expand_syntax_node(row));
            let view = tab.inspect_view.as_ref().unwrap();
            let ty = view.tree.find_by_path("tag_type").unwrap();
            assert_ne!(ty.span.start.bit, 0);
            if through_bit {
                tab.select_bit(ty.span.start);
            } else {
                tab.select_syntax_node(ty.id);
            }
            let original = tab.current_position();
            tab.open_in_view(AnalysisView::Video, EntityAnchor::Frame(FrameId(3)));
            tab.navigate_back();
            assert_eq!(tab.current_position(), original);
            tab.set_strip_transport(true);
            let view = tab.inspect_view.as_ref().unwrap();
            let field = view
                .tree
                .get(tab.selection.selected_node_id.unwrap())
                .unwrap();
            assert_eq!(field.name(), "tag_type");
            assert_eq!(tab.selection.selected_byte_offset, through_bit.then_some(0));
            assert_eq!(tab.inspected_frame(), Some(FrameId(5)));
        }
    }
}
