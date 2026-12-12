use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::Arc,
};

use analyzer_core::{
    AnalysisSession, ByteBacking, DiagnosticId, EntityAnchor, ExportRange, FilterExpr, FilterMode,
    FrameId, FrameKind, InspectTarget, InspectView, LayerRole, LineageStack, PacketId, QuickFilter,
    SignalingId, StageDataKind, SubUnitId, TimelineModel, TrackId, build_timeline_model,
    inspect_lineage_node, project_stage_data,
};
use wire_codec::NodeId;

use crate::{
    command::AppEffect,
    types::{
        DecodeGen, DecodeSummary, FilterPreset, InspectorDataMode, InspectorTab, ListViewTab,
        NavEntry, NavHistory, SessionId, TimelineAxisMode, TimelineCurveOverlay, TimelineDimension,
        TimelineTypeFilter,
    },
};

/// Pure headless analysis state for one open media stream or capture tab.
pub struct SessionState {
    pub id: SessionId,
    pub title: String,
    pub source_path: Option<PathBuf>,
    pub is_live: bool,
    pub live_paused: bool,
    pub session: Arc<AnalysisSession>,

    pub anchor: EntityAnchor,
    pub selected_frame: Option<FrameId>,
    pub selected_packet: Option<PacketId>,
    pub selected_sub_unit: Option<SubUnitId>,
    pub selected_signaling: Option<SignalingId>,
    pub selected_issue: Option<DiagnosticId>,
    pub expanded_frame: Option<FrameId>,
    pub expanded_packet: Option<PacketId>,
    pub expanded_signaling: Option<SignalingId>,

    pub lineage_stack: LineageStack,
    pub preferred_role: LayerRole,
    pub timeline_model: TimelineModel,
    pub stage_data: StageDataKind,

    pub inspect_view: Option<InspectView>,
    pub inspect_error: Option<String>,
    pub inspector_data_mode: InspectorDataMode,
    pub selected_node_id: Option<NodeId>,
    pub collapsed_paths: HashSet<(InspectTarget, String)>,
    pub watched_fields: Vec<String>,
    pub prev_watch_values: HashMap<String, String>,

    pub decode_gen: DecodeGen,
    pub pending_decode_frame: Option<FrameId>,
    pub decode_summary: Option<DecodeSummary>,

    pub filter_mode: FilterMode,
    pub hidden_tracks: HashSet<TrackId>,
    pub quick_filter: QuickFilter,
    pub filter_preset: FilterPreset,
    pub filter_input: String,
    pub filter_error: Option<String>,
    pub compiled_expr: Option<FilterExpr>,
    pub list_tab: ListViewTab,
    pub inspector_tab: InspectorTab,
    pub timeline_axis: TimelineAxisMode,
    pub timeline_dimension: TimelineDimension,
    pub timeline_type_filter: TimelineTypeFilter,
    pub timeline_curve: TimelineCurveOverlay,

    pub mark_in: Option<usize>,
    pub mark_out: Option<usize>,

    pub visible_frame_ids: Vec<(FrameId, bool)>,
    pub filter_matches: Vec<FrameId>,
    pub filter_match_cursor: Option<usize>,
    pub nav_history: NavHistory,
}

impl SessionState {
    pub fn new(
        id: SessionId,
        title: String,
        source_path: Option<PathBuf>,
        is_live: bool,
        session: AnalysisSession,
    ) -> (Self, Vec<AppEffect>) {
        let initial_anchor = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoKey)
            .or_else(|| session.frames.first())
            .map(|f| EntityAnchor::Frame(f.id))
            .unwrap_or(EntityAnchor::ContainerHeader);

        let timeline_model = build_timeline_model(&session);

        let mut state = Self {
            id,
            title,
            source_path,
            is_live,
            live_paused: false,
            session: Arc::new(session),
            anchor: initial_anchor,
            selected_frame: None,
            selected_packet: None,
            selected_sub_unit: None,
            selected_signaling: None,
            selected_issue: None,
            expanded_frame: None,
            expanded_packet: None,
            expanded_signaling: None,
            lineage_stack: LineageStack::default(),
            preferred_role: LayerRole::CodecUnit,
            timeline_model,
            stage_data: StageDataKind::Empty {
                hint: "Select a frame, packet, track config, or signaling item",
            },
            inspect_view: None,
            inspect_error: None,
            inspector_data_mode: InspectorDataMode::Auto,
            selected_node_id: None,
            collapsed_paths: HashSet::new(),
            watched_fields: vec![
                "tag_header.tag_flags.tag_type".to_owned(),
                "tag_header.effective_timestamp_ms".to_owned(),
                "AVCProfileIndication".to_owned(),
                "nal_unit_type".to_owned(),
            ],
            prev_watch_values: HashMap::new(),
            decode_gen: DecodeGen(0),
            pending_decode_frame: None,
            decode_summary: None,
            filter_mode: FilterMode::Highlight,
            hidden_tracks: HashSet::new(),
            quick_filter: QuickFilter::default(),
            filter_preset: FilterPreset::None,
            filter_input: String::new(),
            filter_error: None,
            compiled_expr: None,
            list_tab: ListViewTab::MediaFrames,
            inspector_tab: InspectorTab::SyntaxHex,
            timeline_axis: TimelineAxisMode::IndexUniform,
            timeline_dimension: TimelineDimension::Frames,
            timeline_type_filter: TimelineTypeFilter::default(),
            timeline_curve: TimelineCurveOverlay::None,
            mark_in: None,
            mark_out: None,
            visible_frame_ids: Vec::new(),
            filter_matches: Vec::new(),
            filter_match_cursor: None,
            nav_history: NavHistory::new(64),
        };

        state.recompute_visible_frames();
        let effects = state.select_anchor(initial_anchor, false);
        (state, effects)
    }

    pub fn snapshot_current_watches(&mut self) {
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

    /// Unified cross-layer selection respecting [`LayerRole`] memory, 1:N siblings, and generation tokens.
    pub fn select_anchor(&mut self, anchor: EntityAnchor, record_history: bool) -> Vec<AppEffect> {
        if record_history && self.anchor != anchor {
            self.nav_history.push(NavEntry {
                anchor: self.anchor,
                role: self.preferred_role,
            });
        }
        self.snapshot_current_watches();
        self.anchor = anchor;

        let prev_frame = self.selected_frame;
        let mut next_frame = prev_frame;
        let mut decode_needed = false;

        match anchor {
            EntityAnchor::ContainerHeader => {
                self.selected_packet = None;
                self.selected_sub_unit = None;
                self.selected_signaling = None;
                self.selected_issue = None;
                self.lineage_stack = self.session.resolve_lineage(anchor);
            }
            EntityAnchor::TrackConfig(_) => {
                self.selected_packet = None;
                self.selected_sub_unit = None;
                self.selected_signaling = None;
                self.selected_issue = None;
                self.lineage_stack = self.session.resolve_lineage(anchor);
                if let Some(fid) = self.lineage_stack.active_node().and_then(|n| n.frame_id) {
                    next_frame = Some(fid);
                }
            }
            EntityAnchor::Frame(fid) => {
                next_frame = Some(fid);
                self.selected_packet = None;
                self.selected_sub_unit = None;
                self.selected_signaling = None;
                self.selected_issue = None;
                let mut stack = self.session.resolve_lineage(anchor);
                stack.select_preferred_role(self.preferred_role);
                self.lineage_stack = stack;
                decode_needed = self
                    .session
                    .frame(fid)
                    .is_some_and(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta));
            }
            EntityAnchor::SubUnit(su_id) => {
                self.selected_sub_unit = Some(su_id);
                self.selected_issue = None;
                let stack = self.session.resolve_lineage(anchor);
                if let Some(active) = stack.active_node() {
                    self.preferred_role = active.role;
                    if let Some(fid) = active.frame_id {
                        next_frame = Some(fid);
                    }
                }
                self.lineage_stack = stack;
                decode_needed = next_frame != prev_frame
                    && next_frame
                        .and_then(|f| self.session.frame(f))
                        .is_some_and(|f| {
                            matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta)
                        });
            }
            EntityAnchor::Packet(pkt_id) => {
                self.selected_packet = Some(pkt_id);
                self.selected_sub_unit = None;
                self.selected_signaling = None;
                self.selected_issue = None;
                let stack = self.session.resolve_lineage(anchor);
                if let Some(active) = stack.active_node() {
                    self.preferred_role = active.role;
                    if let Some(fid) = active.frame_id {
                        next_frame = Some(fid);
                    }
                }
                self.lineage_stack = stack;
                decode_needed = next_frame != prev_frame
                    && next_frame
                        .and_then(|f| self.session.frame(f))
                        .is_some_and(|f| {
                            matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta)
                        });
            }
            EntityAnchor::Signaling(sig_id) => {
                self.selected_signaling = Some(sig_id);
                self.selected_packet = None;
                self.selected_sub_unit = None;
                self.selected_issue = None;
                let stack = self.session.resolve_lineage(anchor);
                if let Some(fid) = stack.active_node().and_then(|n| n.frame_id) {
                    next_frame = Some(fid);
                }
                self.lineage_stack = stack;
            }
            EntityAnchor::Issue(diag_id) => {
                self.selected_issue = Some(diag_id);
                let issue = self.session.diagnostics.get(diag_id.0 as usize).cloned();
                if let Some(ref is) = issue {
                    self.selected_packet = is.packet_id;
                    if let Some(fid) = is.frame_id {
                        next_frame = Some(fid);
                        decode_needed = self.session.frame(fid).is_some_and(|f| {
                            matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta)
                        });
                    }
                }
                self.lineage_stack = self.session.resolve_lineage(anchor);
            }
        }

        self.selected_frame = next_frame;
        if let Some(fid) = next_frame {
            self.filter_match_cursor = self.filter_matches.iter().position(|id| *id == fid);
        }
        self.stage_data = project_stage_data(&self.session, anchor);
        self.inspector_data_mode = InspectorDataMode::Auto;
        self.refresh_inspect_view();

        let should_decode = decode_needed
            || (matches!(self.stage_data, StageDataKind::Video { .. })
                && self.decode_summary.is_none()
                && self.pending_decode_frame.is_none());

        if should_decode && let Some(frame_id) = next_frame {
            self.decode_gen = self.decode_gen.next();
            self.pending_decode_frame = Some(frame_id);
            vec![AppEffect::DecodeFrame {
                session_id: self.id,
                frame_id,
                decode_gen: self.decode_gen,
            }]
        } else {
            Vec::new()
        }
    }

    pub fn navigate_back(&mut self) -> Vec<AppEffect> {
        let cur = NavEntry {
            anchor: self.anchor,
            role: self.preferred_role,
        };
        let Some(prev) = self.nav_history.step_back(cur) else {
            return Vec::new();
        };
        self.preferred_role = prev.role;
        self.select_anchor(prev.anchor, false)
    }

    pub fn navigate_forward(&mut self) -> Vec<AppEffect> {
        let cur = NavEntry {
            anchor: self.anchor,
            role: self.preferred_role,
        };
        let Some(next) = self.nav_history.step_forward(cur) else {
            return Vec::new();
        };
        self.preferred_role = next.role;
        self.select_anchor(next.anchor, false)
    }

    pub fn apply_live_snapshot(&mut self, session: AnalysisSession) -> Vec<AppEffect> {
        let prev_count = self.session.frames.len();
        let was_at_tail = self
            .selected_frame
            .is_none_or(|fid| (fid.0 as usize) + 1 >= prev_count);
        let new_count = session.frames.len();
        self.timeline_model = build_timeline_model(&session);
        self.session = Arc::new(session);
        self.recompute_visible_frames();

        if new_count > 0 {
            let target_fid = if was_at_tail {
                self.session
                    .frames
                    .iter()
                    .rev()
                    .find(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
                    .or_else(|| self.session.frames.last())
                    .map(|f| f.id)
            } else {
                self.selected_frame
                    .filter(|fid| (fid.0 as usize) < new_count)
                    .or(Some(FrameId(0)))
            };
            if let Some(fid) = target_fid {
                return self.select_anchor(EntityAnchor::Frame(fid), false);
            }
        }
        Vec::new()
    }

    pub fn apply_decode_summary(&mut self, summary: DecodeSummary) -> bool {
        if summary.decode_gen != self.decode_gen {
            return false;
        }
        self.pending_decode_frame = None;
        self.decode_summary = Some(summary);
        true
    }

    pub fn refresh_inspect_view(&mut self) {
        self.selected_node_id = None;
        let Some(active_node) = self.lineage_stack.active_node().cloned() else {
            self.inspect_view = None;
            self.inspect_error = None;
            return;
        };

        let root_node = self
            .lineage_stack
            .slots
            .first()
            .and_then(|s| s.active_node())
            .filter(|outer| {
                matches!(
                    outer.target,
                    InspectTarget::FlvTag | InspectTarget::H264AvccConfig | InspectTarget::H264Nalu
                ) && outer.byte_range.start <= active_node.byte_range.start
                    && active_node.byte_range.end <= outer.byte_range.end
            })
            .cloned()
            .unwrap_or_else(|| active_node.clone());

        match inspect_lineage_node(&self.session, &root_node) {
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
                self.selected_node_id = picked;
                self.inspect_error = view.error_message.clone();
                self.inspect_view = Some(view);
            }
            Err(err) => {
                self.inspect_view = None;
                self.inspect_error = Some(err.to_string());
            }
        }
    }

    pub fn select_lineage_slot(&mut self, slot_idx: usize) {
        self.lineage_stack.select_slot(slot_idx);
        if let Some(node) = self.lineage_stack.active_node() {
            self.preferred_role = node.role;
            self.selected_packet = node.packet_id;
            self.selected_sub_unit = node.sub_unit_id;
        }
        self.inspector_data_mode = InspectorDataMode::Auto;
        self.refresh_inspect_view();
    }

    pub fn step_lineage_sibling(&mut self, slot_idx: usize, delta: isize) {
        self.lineage_stack.step_sibling(slot_idx, delta);
        if let Some(node) = self.lineage_stack.active_node() {
            self.preferred_role = node.role;
            self.selected_packet = node.packet_id;
            self.selected_sub_unit = node.sub_unit_id;
        }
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
            self.collapsed_paths.insert(key);
        }
    }

    pub fn select_byte_offset(&mut self, byte_idx: usize) {
        let Some(view) = &self.inspect_view else {
            return;
        };
        let hit = match view
            .tree
            .node_at_bit(wire_codec::BitPos::from_byte(byte_idx))
        {
            wire_codec::BitHit::Node(id) => Some(id),
            wire_codec::BitHit::EmulationPreventionByte { enclosing_node, .. } => enclosing_node,
            wire_codec::BitHit::None => view
                .tree
                .nodes
                .iter()
                .filter(|n| n.span.byte_range().contains(&byte_idx))
                .max_by_key(|n| (n.depth, n.id.0))
                .or_else(|| view.tree.root())
                .map(|n| n.id),
        };
        if let Some(hit_id) = hit {
            for anc_id in view.tree.ancestors_and_self(hit_id) {
                let path = view.tree.node_path(anc_id);
                self.collapsed_paths.remove(&(view.target, path));
            }
            self.selected_node_id = Some(hit_id);
        }
    }

    /// Resolve a stream-absolute byte offset across the active `InspectView` or surrounding
    /// container header / frame / packet, jumping selection if needed and selecting the node
    /// covering that byte.
    pub fn select_stream_byte_offset(&mut self, abs_offset: usize) -> Vec<AppEffect> {
        if let Some(view) = &self.inspect_view
            && let ByteBacking::StreamSlice { layer_range, .. } = &view.backing
            && layer_range.contains(&abs_offset)
        {
            self.select_byte_offset(abs_offset - layer_range.start);
            return Vec::new();
        }

        let target_anchor = if self
            .session
            .container_header_range
            .as_ref()
            .is_some_and(|r| r.contains(&abs_offset))
        {
            Some(EntityAnchor::ContainerHeader)
        } else if let Some(pkt) = self
            .session
            .packets
            .iter()
            .find(|p| p.byte_range.contains(&abs_offset))
        {
            if let Some(fid) = pkt.frame_id {
                Some(EntityAnchor::Frame(fid))
            } else {
                Some(EntityAnchor::Packet(pkt.id))
            }
        } else if let Some(frame) = self
            .session
            .frames
            .iter()
            .find(|f| f.byte_range.contains(&abs_offset))
        {
            Some(EntityAnchor::Frame(frame.id))
        } else {
            self.session
                .signaling
                .iter()
                .find(|s| s.byte_range.contains(&abs_offset))
                .map(|s| EntityAnchor::Signaling(s.id))
        };

        let Some(anchor) = target_anchor else {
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

    pub fn toggle_watch_path(&mut self, path: String) {
        if let Some(pos) = self.watched_fields.iter().position(|p| p == &path) {
            self.watched_fields.remove(pos);
            self.prev_watch_values.remove(&path);
        } else {
            self.watched_fields.push(path);
        }
    }

    pub fn toggle_track_filter(&mut self, track_id: TrackId) {
        if !self.hidden_tracks.remove(&track_id) {
            self.hidden_tracks.insert(track_id);
        }
        self.recompute_visible_frames();
    }

    pub fn recompute_visible_frames(&mut self) {
        self.visible_frame_ids.clear();
        self.filter_matches.clear();
        for frame in &self.session.frames {
            if self.hidden_tracks.contains(&frame.track_id) {
                continue;
            }
            let quick_ok = self.quick_filter.matches(frame, &self.session);
            let expr_ok = self
                .compiled_expr
                .as_ref()
                .map(|e| e.matches(frame, &self.session))
                .unwrap_or(true);
            let matched = quick_ok && expr_ok;
            if matched {
                self.filter_matches.push(frame.id);
            }
            if self.filter_mode == FilterMode::Highlight || matched {
                self.visible_frame_ids.push((frame.id, matched));
            }
        }
        self.filter_match_cursor = self
            .selected_frame
            .and_then(|fid| self.filter_matches.iter().position(|id| *id == fid));
    }

    pub fn set_filter_preset(&mut self, preset: FilterPreset) {
        self.filter_preset = preset;
        self.filter_input = preset.label().to_owned();
        self.apply_filter_input();
    }

    pub fn apply_filter_input(&mut self) {
        match FilterExpr::parse(&self.filter_input) {
            Ok(expr) => {
                self.compiled_expr = expr;
                self.filter_error = None;
                self.recompute_visible_frames();
            }
            Err(err) => {
                self.filter_error = Some(err.to_string());
            }
        }
    }

    pub fn toggle_filter_mode(&mut self) {
        self.filter_mode = match self.filter_mode {
            FilterMode::Filter => FilterMode::Highlight,
            FilterMode::Highlight => FilterMode::Filter,
        };
        self.recompute_visible_frames();
    }

    pub fn step_frame(&mut self, delta: isize) -> Vec<AppEffect> {
        if self.session.frames.is_empty() {
            return Vec::new();
        }
        let cur = self.selected_frame.map(|id| id.0 as isize).unwrap_or(0);
        let next = (cur + delta).clamp(0, (self.session.frames.len() - 1) as isize) as u32;
        self.select_anchor(EntityAnchor::Frame(FrameId(next)), true)
    }

    pub fn step_keyframe(&mut self, forward: bool) -> Vec<AppEffect> {
        let cur = self.selected_frame.map(|id| id.0 as usize).unwrap_or(0);
        let target = if forward {
            self.session
                .frames
                .get(cur + 1..)
                .and_then(|slice| slice.iter().find(|f| f.kind == FrameKind::VideoKey))
                .map(|f| f.id)
        } else {
            self.session
                .frames
                .get(..cur)
                .and_then(|slice| slice.iter().rev().find(|f| f.kind == FrameKind::VideoKey))
                .map(|f| f.id)
        };
        match target {
            Some(id) => self.select_anchor(EntityAnchor::Frame(id), true),
            None => Vec::new(),
        }
    }

    pub fn step_problem(&mut self, forward: bool) -> Vec<AppEffect> {
        if self.session.diagnostics.is_empty() {
            return Vec::new();
        }
        let cur_idx = self.selected_frame.map(|f| f.0).unwrap_or(0);
        let target = if forward {
            self.session
                .diagnostics
                .iter()
                .find(|d| d.frame_id.is_some_and(|fid| fid.0 > cur_idx))
                .or_else(|| self.session.diagnostics.first())
                .map(|d| d.id)
        } else {
            self.session
                .diagnostics
                .iter()
                .rev()
                .find(|d| d.frame_id.is_some_and(|fid| fid.0 < cur_idx))
                .or_else(|| self.session.diagnostics.last())
                .map(|d| d.id)
        };
        match target {
            Some(diag_id) => self.select_anchor(EntityAnchor::Issue(diag_id), true),
            None => Vec::new(),
        }
    }

    pub fn step_filter_match(&mut self, forward: bool) -> Vec<AppEffect> {
        let len = self.filter_matches.len();
        if len == 0 {
            return Vec::new();
        }
        let cur_pos = self
            .selected_frame
            .and_then(|fid| self.filter_matches.iter().position(|id| *id == fid));
        let next_pos = match cur_pos {
            Some(pos) => {
                if forward {
                    (pos + 1) % len
                } else if pos == 0 {
                    len - 1
                } else {
                    pos - 1
                }
            }
            None => {
                if forward {
                    0
                } else {
                    len - 1
                }
            }
        };
        self.filter_match_cursor = Some(next_pos);
        let fid = self.filter_matches[next_pos];
        self.select_anchor(EntityAnchor::Frame(fid), true)
    }

    pub fn set_mark_in(&mut self) {
        if let Some(fid) = self.selected_frame {
            self.set_mark_in_at(fid.0 as usize);
        }
    }

    pub fn set_mark_out(&mut self) {
        if let Some(fid) = self.selected_frame {
            self.set_mark_out_at(fid.0 as usize);
        }
    }

    pub fn set_mark_in_at(&mut self, frame_idx: usize) {
        if let Some(max_idx) = self.session.frames.len().checked_sub(1) {
            self.mark_in = Some(frame_idx.min(max_idx));
        }
    }

    pub fn set_mark_out_at(&mut self, frame_idx: usize) {
        if let Some(max_idx) = self.session.frames.len().checked_sub(1) {
            self.mark_out = Some(frame_idx.min(max_idx));
        }
    }

    pub fn set_mark_range(&mut self, range: Option<(usize, usize)>) {
        match range {
            Some((a, b)) if !self.session.frames.is_empty() => {
                let max_idx = self.session.frames.len() - 1;
                let lo = a.min(b).min(max_idx);
                let hi = a.max(b).min(max_idx);
                self.mark_in = Some(lo);
                self.mark_out = Some(hi);
            }
            _ => {
                self.clear_marks();
            }
        }
    }

    pub fn clear_marks(&mut self) {
        self.mark_in = None;
        self.mark_out = None;
    }

    pub fn normalized_mark_range(&self) -> Option<(usize, usize)> {
        if self.session.frames.is_empty() {
            return None;
        }
        let max_idx = self.session.frames.len() - 1;
        match (self.mark_in, self.mark_out) {
            (Some(a), Some(b)) => Some((a.min(b).min(max_idx), a.max(b).min(max_idx))),
            (Some(a), None) => Some((a.min(max_idx), max_idx)),
            (None, Some(b)) => Some((0, b.min(max_idx))),
            (None, None) => None,
        }
    }

    pub fn effective_export_range(&self) -> Option<ExportRange> {
        if let Some((start_frame, end_frame)) = self.normalized_mark_range() {
            return Some(ExportRange {
                start_frame,
                end_frame,
                snap_to_gop_idr: true,
            });
        }
        let cur = self.selected_frame.map(|id| id.0 as usize).unwrap_or(0);
        if cur < self.session.frames.len() {
            Some(ExportRange {
                start_frame: cur,
                end_frame: cur,
                snap_to_gop_idr: true,
            })
        } else {
            None
        }
    }

    pub fn decoded_dimensions(&self) -> Option<(u32, u32)> {
        self.decode_summary
            .as_ref()
            .filter(|s| s.width > 0 && s.height > 0)
            .map(|s| (s.width, s.height))
    }
}
