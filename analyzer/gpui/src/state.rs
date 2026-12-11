use std::{
    cell::Cell,
    collections::{HashMap, HashSet},
    path::PathBuf,
    rc::Rc,
    sync::Arc,
    time::Duration,
};

use analyzer_core::{
    AnalysisSession, DiagnosticId, EntityAnchor, ExportRange, FilterExpr, FilterMode, FrameId,
    FrameKind, InputFormat, InspectTarget, InspectView, LayerRole, LineageStack, PacketId,
    QuickFilter, SignalingId, StageDataKind, SubUnitId, TimelineModel, build_timeline_model,
    export_doctor_json, export_doctor_markdown, export_sample_bytes, inspect_lineage_node,
    project_stage_data,
};
use analyzer_decode::{ChannelView, DecodeState, HybridVideoDecoder, VideoDecoder};
use analyzer_live::LiveCaptureHandle;
use gpui::{Bounds, Context, PathPromptOptions, Pixels, Point, RenderImage, Window};
use image::{Frame as ImageFrame, RgbaImage};
use smallvec::SmallVec;
use wire_codec::NodeId;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WorkspaceMode {
    Workbench,
    Review,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListViewTab {
    MediaFrames,
    Packets,
    Signaling,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InspectorTab {
    SyntaxHex,
    Problems,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimelineAxisMode {
    TimeProportional,
    IndexUniform,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InspectorDataMode {
    Auto,
    ForceHex,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FilterPreset {
    None,
    Keyframes,
    Errors,
    VideoOnly,
    NonZeroCts,
}

impl FilterPreset {
    pub const fn label(self) -> &'static str {
        match self {
            Self::None => "",
            Self::Keyframes => "frame.type == \"key\"",
            Self::Errors => "frame.has_issue == true",
            Self::VideoOnly => "track.kind == \"video\"",
            Self::NonZeroCts => "frame.cts != 0",
        }
    }
}

/// High-frequency (60Hz) canvas interaction state isolated into its own entity so mouse move
/// pixel probing and zoom changes only repaint `CanvasPanel` rather than Timeline/List/Inspector.
pub struct CanvasInteractionState {
    pub channel_view: ChannelView,
    pub probe_coord: (u32, u32),
    pub probe_locked: bool,
    pub canvas_zoom: f32,
    pub viewport_bounds: Rc<Cell<Bounds<Pixels>>>,
    pub show_histogram: bool,
}

impl Default for CanvasInteractionState {
    fn default() -> Self {
        Self {
            channel_view: ChannelView::Rgb,
            probe_coord: (96, 64),
            probe_locked: false,
            canvas_zoom: 1.0,
            viewport_bounds: Rc::new(Cell::new(Bounds::default())),
            show_histogram: false,
        }
    }
}

impl CanvasInteractionState {
    pub fn set_zoom(&mut self, zoom: f32) {
        self.canvas_zoom = zoom.clamp(1.0, 8.0);
    }

    pub fn adjust_zoom(&mut self, factor: f32) {
        self.set_zoom(self.canvas_zoom * factor);
    }

    /// Map a window mouse position inside Zone 3's viewport onto exact decoded video pixel `(x, y)`,
    /// accounting for `ObjectFit::Contain` letterbox/pillarbox margins and `canvas_zoom`.
    pub fn map_window_pos_to_pixel(
        &self,
        dims: (u32, u32),
        pos: Point<Pixels>,
    ) -> Option<(u32, u32)> {
        let (frame_w, frame_h) = dims;
        if frame_w == 0 || frame_h == 0 {
            return None;
        }
        let bounds = self.viewport_bounds.get();
        let vw: f32 = bounds.size.width.into();
        let vh: f32 = bounds.size.height.into();
        if vw <= 1.0 || vh <= 1.0 {
            return None;
        }

        let origin_x: f32 = bounds.origin.x.into();
        let origin_y: f32 = bounds.origin.y.into();
        let mx: f32 = pos.x.into();
        let my: f32 = pos.y.into();

        if mx < origin_x || mx > origin_x + vw || my < origin_y || my > origin_y + vh {
            return None;
        }

        let base_scale = (vw / frame_w as f32).min(vh / frame_h as f32);
        let disp_w = frame_w as f32 * base_scale * self.canvas_zoom;
        let disp_h = frame_h as f32 * base_scale * self.canvas_zoom;
        let img_left = origin_x + (vw - disp_w) * 0.5;
        let img_top = origin_y + (vh - disp_h) * 0.5;

        let rel_x = ((mx - img_left) / disp_w).clamp(0.0, 0.999_99);
        let rel_y = ((my - img_top) / disp_h).clamp(0.0, 0.999_99);
        Some((
            (rel_x * frame_w as f32).floor() as u32,
            (rel_y * frame_h as f32).floor() as u32,
        ))
    }

    /// Convert `probe_coord` back into normalized `(u, v)` `[0.0..1.0]` inside the rendered viewport box.
    pub fn probe_normalized_viewport_pos(&self, dims: (u32, u32)) -> Option<(f32, f32)> {
        let (frame_w, frame_h) = dims;
        let bounds = self.viewport_bounds.get();
        let vw: f32 = bounds.size.width.into();
        let vh: f32 = bounds.size.height.into();
        if vw <= 1.0 || vh <= 1.0 || frame_w == 0 || frame_h == 0 {
            return None;
        }
        let base_scale = (vw / frame_w as f32).min(vh / frame_h as f32);
        let disp_w = frame_w as f32 * base_scale * self.canvas_zoom;
        let disp_h = frame_h as f32 * base_scale * self.canvas_zoom;
        let img_left = (vw - disp_w) * 0.5;
        let img_top = (vh - disp_h) * 0.5;

        let px_x = (self.probe_coord.0.min(frame_w - 1) as f32 + 0.5) / frame_w as f32;
        let px_y = (self.probe_coord.1.min(frame_h - 1) as f32 + 0.5) / frame_h as f32;
        let vx = (img_left + px_x * disp_w) / vw;
        let vy = (img_top + px_y * disp_h) / vh;
        if (0.0..=1.0).contains(&vx) && (0.0..=1.0).contains(&vy) {
            Some((vx, vy))
        } else {
            None
        }
    }
}

pub struct SessionTab {
    pub title: String,
    pub source_path: Option<PathBuf>,
    pub live_handle: Option<Arc<LiveCaptureHandle>>,
    pub live_paused: bool,
    pub session: Arc<AnalysisSession>,
    pub decoder: HybridVideoDecoder,

    pub anchor: EntityAnchor,
    pub selected_frame: Option<FrameId>,
    pub selected_packet: Option<PacketId>,
    pub selected_sub_unit: Option<SubUnitId>,
    pub selected_signaling: Option<SignalingId>,
    pub selected_issue: Option<DiagnosticId>,
    pub expanded_frame: Option<FrameId>,

    pub lineage_stack: LineageStack,
    pub preferred_role: LayerRole,
    pub timeline_model: TimelineModel,
    pub stage_data: StageDataKind,

    pub inspect_view: Option<InspectView>,
    pub inspect_error: Option<String>,
    pub inspector_data_mode: InspectorDataMode,
    pub selected_node_id: Option<NodeId>,
    /// Persistent fold memory keyed by `(InspectTarget, node_path)` so collapse state survives
    /// frame stepping across frames.
    pub collapsed_paths: HashSet<(InspectTarget, String)>,
    pub watched_fields: Vec<String>,
    pub prev_watch_values: HashMap<String, String>,

    pub decode_state: Option<DecodeState>,
    pub cached_render_image: Option<Arc<RenderImage>>,

    pub filter_mode: FilterMode,
    pub quick_filter: QuickFilter,
    pub filter_preset: FilterPreset,
    pub filter_input: String,
    pub filter_error: Option<String>,
    pub compiled_expr: Option<FilterExpr>,
    pub list_tab: ListViewTab,
    pub inspector_tab: InspectorTab,
    pub timeline_axis: TimelineAxisMode,

    pub mark_in: Option<usize>,
    pub mark_out: Option<usize>,

    /// Filtered frame IDs (or all frame IDs in Highlight mode) for Zone 2 `uniform_list`.
    pub visible_frame_ids: Vec<(FrameId, bool)>,
}

impl SessionTab {
    pub fn new(title: String, source_path: Option<PathBuf>, session: AnalysisSession) -> Self {
        let initial_anchor = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoKey)
            .or_else(|| session.frames.first())
            .map(|f| EntityAnchor::Frame(f.id))
            .unwrap_or(EntityAnchor::ContainerHeader);

        let timeline_model = build_timeline_model(&session);

        let mut tab = Self {
            title,
            source_path,
            live_handle: None,
            live_paused: false,
            session: Arc::new(session),
            decoder: HybridVideoDecoder::new(),
            anchor: initial_anchor,
            selected_frame: None,
            selected_packet: None,
            selected_sub_unit: None,
            selected_signaling: None,
            selected_issue: None,
            expanded_frame: None,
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
            decode_state: None,
            cached_render_image: None,
            filter_mode: FilterMode::Highlight,
            quick_filter: QuickFilter::default(),
            filter_preset: FilterPreset::None,
            filter_input: String::new(),
            filter_error: None,
            compiled_expr: None,
            list_tab: ListViewTab::MediaFrames,
            inspector_tab: InspectorTab::SyntaxHex,
            timeline_axis: TimelineAxisMode::IndexUniform,
            mark_in: None,
            mark_out: None,
            visible_frame_ids: Vec::new(),
        };

        tab.recompute_visible_frames();
        tab.select_anchor(initial_anchor, ChannelView::Rgb, None);
        tab
    }

    pub fn apply_live_snapshot(&mut self, session: AnalysisSession, channel_view: ChannelView) {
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
                self.select_anchor(EntityAnchor::Frame(fid), channel_view, None);
            }
        }
    }

    pub fn recompute_visible_frames(&mut self) {
        self.visible_frame_ids.clear();
        for frame in &self.session.frames {
            let quick_ok = self.quick_filter.matches(frame, &self.session);
            let expr_ok = self
                .compiled_expr
                .as_ref()
                .map(|e| e.matches(frame, &self.session))
                .unwrap_or(true);
            let matched = quick_ok && expr_ok;
            if self.filter_mode == FilterMode::Highlight || matched {
                self.visible_frame_ids.push((frame.id, matched));
            }
        }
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

    pub fn set_mark_in(&mut self) {
        if let Some(fid) = self.selected_frame {
            self.mark_in = Some(fid.0 as usize);
        }
    }

    pub fn set_mark_out(&mut self) {
        if let Some(fid) = self.selected_frame {
            self.mark_out = Some(fid.0 as usize);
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
        match &self.decode_state {
            Some(DecodeState::Ready(f)) => Some((f.width, f.height)),
            Some(DecodeState::CorruptedBestEffort { frame, .. }) => {
                Some((frame.width, frame.height))
            }
            _ => None,
        }
    }

    fn snapshot_current_watches(&mut self) {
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

    /// Unified cross-layer selection respecting `LayerRole` preference memory, 1:N sibling
    /// preservation, and anti-jump canvas rules.
    pub fn select_anchor(
        &mut self,
        anchor: EntityAnchor,
        channel_view: ChannelView,
        mut window: Option<&mut Window>,
    ) {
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
            EntityAnchor::TrackConfig(_tid) => {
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
        self.stage_data = project_stage_data(&self.session, anchor);
        self.inspector_data_mode = InspectorDataMode::Auto;
        self.refresh_inspect_view();

        if decode_needed && let Some(fid) = next_frame {
            let state = self.decoder.decode_frame(&self.session, fid);
            self.decode_state = Some(state);
            self.refresh_gpu_image(channel_view, window.as_deref_mut());
        } else if matches!(self.stage_data, StageDataKind::Video { .. })
            && self.decode_state.is_none()
            && let Some(fid) = next_frame
        {
            let state = self.decoder.decode_frame(&self.session, fid);
            self.decode_state = Some(state);
            self.refresh_gpu_image(channel_view, window);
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

    pub fn refresh_inspect_view(&mut self) {
        self.selected_node_id = None;
        let Some(node) = self.lineage_stack.active_node() else {
            self.inspect_view = None;
            self.inspect_error = None;
            return;
        };
        match inspect_lineage_node(&self.session, node) {
            Ok(view) => {
                self.selected_node_id = view.tree.nodes.first().map(|n| n.id);
                self.inspect_error = view.error_message.clone();
                self.inspect_view = Some(view);
            }
            Err(err) => {
                self.inspect_view = None;
                self.inspect_error = Some(err.to_string());
            }
        }
    }

    pub fn select_syntax_node(&mut self, node_id: NodeId) {
        self.selected_node_id = Some(node_id);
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
        if let Some(hit_id) = match view
            .tree
            .node_at_bit(wire_codec::BitPos::from_byte(byte_idx))
        {
            wire_codec::BitHit::Node(id) => Some(id),
            wire_codec::BitHit::EmulationPreventionByte { enclosing_node, .. } => enclosing_node,
            wire_codec::BitHit::None => None,
        } {
            self.selected_node_id = Some(hit_id);
        }
    }

    pub fn toggle_watch_path(&mut self, path: String) {
        if let Some(pos) = self.watched_fields.iter().position(|p| p == &path) {
            self.watched_fields.remove(pos);
            self.prev_watch_values.remove(&path);
        } else {
            self.watched_fields.push(path);
        }
    }

    pub fn refresh_gpu_image(&mut self, channel_view: ChannelView, window: Option<&mut Window>) {
        if let Some(w) = window
            && let Some(old) = self.cached_render_image.take()
        {
            let _ = w.drop_image(old);
        }
        self.rebuild_cpu_render_image_only(channel_view);
    }

    fn rebuild_cpu_render_image_only(&mut self, channel_view: ChannelView) {
        let decoded = match &self.decode_state {
            Some(DecodeState::Ready(f)) => Some(f),
            Some(DecodeState::CorruptedBestEffort { frame, .. }) => Some(frame),
            Some(DecodeState::Undecodable { .. }) | None => None,
        };

        self.cached_render_image = decoded.and_then(|frame| {
            let bgra = frame.to_bgra(channel_view);
            let rgba_img = RgbaImage::from_raw(frame.width, frame.height, bgra)?;
            let img_frame = ImageFrame::new(rgba_img);
            Some(Arc::new(RenderImage::new(SmallVec::from_buf([img_frame]))))
        });
    }

    pub fn step_frame(&mut self, delta: isize, channel_view: ChannelView, window: &mut Window) {
        if self.session.frames.is_empty() {
            return;
        }
        let cur = self.selected_frame.map(|id| id.0 as isize).unwrap_or(0);
        let next = (cur + delta).clamp(0, (self.session.frames.len() - 1) as isize) as u32;
        self.select_anchor(
            EntityAnchor::Frame(FrameId(next)),
            channel_view,
            Some(window),
        );
    }

    pub fn step_keyframe(&mut self, forward: bool, channel_view: ChannelView, window: &mut Window) {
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
        if let Some(id) = target {
            self.select_anchor(EntityAnchor::Frame(id), channel_view, Some(window));
        }
    }

    pub fn step_problem(&mut self, forward: bool, channel_view: ChannelView, window: &mut Window) {
        if self.session.diagnostics.is_empty() {
            return;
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
        if let Some(diag_id) = target {
            self.select_anchor(EntityAnchor::Issue(diag_id), channel_view, Some(window));
        }
    }
}

/// Shared reactive application store observed by independent panel entities.
pub struct WorkspaceState {
    pub tabs: Vec<SessionTab>,
    pub active_tab: usize,
    pub mode: WorkspaceMode,
    pub live_bar_open: bool,
    pub editing_input: bool,
    pub live_poller_running: bool,
    pub status_message: Option<(String, bool)>,
    /// Bumped whenever the active filter string changes programmatically (tab switch,
    /// preset click, clear) so `FilterBar` updates its `InputState` without fighting user edits.
    pub filter_sync_rev: u64,
}

impl WorkspaceState {
    pub fn new(initial_sessions: Vec<(String, Option<PathBuf>, AnalysisSession)>) -> Self {
        let tabs = initial_sessions
            .into_iter()
            .map(|(title, path, session)| SessionTab::new(title, path, session))
            .collect();
        Self {
            tabs,
            active_tab: 0,
            mode: WorkspaceMode::Workbench,
            live_bar_open: false,
            editing_input: false,
            live_poller_running: false,
            status_message: None,
            filter_sync_rev: 1,
        }
    }

    #[inline]
    pub fn active_tab(&self) -> &SessionTab {
        &self.tabs[self.active_tab]
    }

    #[inline]
    pub fn active_tab_mut(&mut self) -> &mut SessionTab {
        &mut self.tabs[self.active_tab]
    }

    pub fn set_status(&mut self, msg: impl Into<String>, is_error: bool) {
        self.status_message = Some((msg.into(), is_error));
    }

    pub fn bump_filter_sync(&mut self) {
        self.filter_sync_rev = self.filter_sync_rev.wrapping_add(1);
    }

    pub fn toggle_mode(&mut self) {
        self.mode = match self.mode {
            WorkspaceMode::Workbench => WorkspaceMode::Review,
            WorkspaceMode::Review => WorkspaceMode::Workbench,
        };
    }

    pub fn switch_tab(
        &mut self,
        idx: usize,
        channel_view: ChannelView,
        window: Option<&mut Window>,
    ) {
        if idx < self.tabs.len() && self.active_tab != idx {
            self.active_tab = idx;
            self.active_tab_mut()
                .refresh_gpu_image(channel_view, window);
            self.bump_filter_sync();
        }
    }

    pub fn open_paths(
        &mut self,
        paths: Vec<PathBuf>,
        channel_view: ChannelView,
        window: Option<&mut Window>,
    ) {
        let mut last_opened = None;
        let mut errors = Vec::new();

        for path in paths {
            match AnalysisSession::open_file(&path) {
                Ok(session) => {
                    let title = session.name.clone();
                    let tab = SessionTab::new(title, Some(path), session);
                    self.tabs.push(tab);
                    last_opened = Some(self.tabs.len() - 1);
                }
                Err(err) => {
                    errors.push(format!("{}: {err}", path.display()));
                }
            }
        }

        if let Some(idx) = last_opened {
            self.active_tab = idx;
            self.active_tab_mut()
                .refresh_gpu_image(channel_view, window);
            self.bump_filter_sync();
            let name = self.active_tab().title.clone();
            self.set_status(format!("Opened {name}"), false);
        }
        if !errors.is_empty() {
            self.set_status(errors.join("; "), true);
        }
    }

    pub fn close_tab(
        &mut self,
        idx: usize,
        channel_view: ChannelView,
        mut window: Option<&mut Window>,
    ) {
        if self.tabs.len() <= 1 || idx >= self.tabs.len() {
            return;
        }
        let mut removed = self.tabs.remove(idx);
        if let Some(handle) = removed.live_handle.take() {
            handle.stop();
        }
        if let Some(w) = window.as_deref_mut()
            && let Some(img) = removed.cached_render_image.take()
        {
            let _ = w.drop_image(img);
        }
        if self.active_tab >= self.tabs.len() {
            self.active_tab = self.tabs.len() - 1;
        }
        self.active_tab_mut()
            .refresh_gpu_image(channel_view, window);
        self.bump_filter_sync();
    }

    pub fn start_live_capture(&mut self, raw_url: &str, cx: &mut Context<Self>) -> bool {
        let trimmed = raw_url.trim();
        if trimmed.is_empty() {
            self.set_status(
                "Enter a valid stream URL (http://, rtmp://, rtsp://, moq://)",
                true,
            );
            cx.notify();
            return false;
        }
        match LiveCaptureHandle::start(trimmed) {
            Ok(handle) => {
                let initial = handle.snapshot();
                let mut tab = SessionTab::new(format!("LIVE: {trimmed}"), None, initial);
                tab.live_handle = Some(handle);
                self.tabs.push(tab);
                self.active_tab = self.tabs.len() - 1;
                self.live_bar_open = false;
                self.editing_input = false;
                self.bump_filter_sync();
                self.set_status(format!("Connected live capture: {trimmed}"), false);
                self.ensure_live_poller(cx);
                cx.notify();
                true
            }
            Err(err) => {
                self.set_status(format!("Live pull error: {err}"), true);
                cx.notify();
                false
            }
        }
    }

    fn ensure_live_poller(&mut self, cx: &mut Context<Self>) {
        if self.live_poller_running {
            return;
        }
        self.live_poller_running = true;
        cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(250))
                    .await;
                let keep_going = this
                    .update(cx, |store, cx| {
                        let mut any_active = false;
                        for tab in &mut store.tabs {
                            if let Some(handle) = tab.live_handle.clone() {
                                let status = handle.status();
                                if !status.is_terminal() {
                                    any_active = true;
                                }
                                if !tab.live_paused {
                                    tab.apply_live_snapshot(handle.snapshot(), ChannelView::Rgb);
                                }
                            }
                        }
                        if !any_active {
                            store.live_poller_running = false;
                        }
                        cx.notify();
                        any_active
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        })
        .detach();
    }

    pub fn toggle_live_pause(&mut self) {
        let tab = self.active_tab_mut();
        tab.live_paused = !tab.live_paused;
        if let Some(h) = &tab.live_handle {
            h.set_paused(tab.live_paused);
        }
    }

    pub fn request_live_idr(&mut self) {
        if let Some(h) = &self.active_tab().live_handle {
            h.request_keyframe();
            self.set_status("Sent RequestKeyFrame", false);
        }
    }

    pub fn stop_live_capture(&mut self) {
        if let Some(h) = &self.active_tab().live_handle {
            h.stop();
            self.set_status("Stopping live capture", false);
        }
    }

    pub fn prompt_open_file(&mut self, channel_view: ChannelView, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Open Media Stream or Capture".into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                return;
            };
            let _ = this.update(cx, |store, cx| {
                store.open_paths(paths, channel_view, None);
                cx.notify();
            });
        })
        .detach();
    }

    pub fn prompt_export_slice(&mut self, cx: &mut Context<Self>) {
        let tab = self.active_tab();
        let Some(range) = tab.effective_export_range() else {
            self.set_status("No frame range available to export", true);
            cx.notify();
            return;
        };
        let format = tab.session.format;
        let ext = match format {
            InputFormat::Flv => "flv",
            InputFormat::AnnexBH264 => "h264",
            InputFormat::AnnexBHevc => "h265",
            InputFormat::Av1Obu => "obu",
            InputFormat::Ivf => "ivf",
            InputFormat::AacAdts => "aac",
            other => {
                self.set_status(
                    format!("Sample export not supported for {}", other.short_label()),
                    true,
                );
                cx.notify();
                return;
            }
        };
        let default_dir = tab
            .source_path
            .as_ref()
            .and_then(|p| p.parent())
            .map(PathBuf::from)
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."));
        let suggested = format!("slice_{}_{}.{}", range.start_frame, range.end_frame, ext);
        let rx = cx.prompt_for_new_path(&default_dir, Some(&suggested));

        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(dest))) = rx.await else {
                return;
            };
            let _ = this.update(cx, |store, cx| {
                let res = export_sample_bytes(&store.active_tab().session, range)
                    .and_then(|bytes| std::fs::write(&dest, &bytes).map_err(Into::into));
                match res {
                    Ok(()) => {
                        store
                            .set_status(format!("Exported GOP slice to {}", dest.display()), false);
                    }
                    Err(err) => {
                        store.set_status(format!("Export failed: {err}"), true);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    pub fn prompt_export_report(&mut self, cx: &mut Context<Self>) {
        let tab = self.active_tab();
        let default_dir = tab
            .source_path
            .as_ref()
            .and_then(|p| p.parent())
            .map(PathBuf::from)
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."));
        let suggested = format!("{}_doctor.md", tab.title.replace(' ', "_"));
        let rx = cx.prompt_for_new_path(&default_dir, Some(&suggested));

        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(dest))) = rx.await else {
                return;
            };
            let _ = this.update(cx, |store, cx| {
                let session = &store.active_tab().session;
                let content_res = if dest
                    .extension()
                    .and_then(|e| e.to_str())
                    .is_some_and(|e| e.eq_ignore_ascii_case("json"))
                {
                    export_doctor_json(session)
                } else {
                    Ok(export_doctor_markdown(session))
                };
                match content_res.and_then(|txt| std::fs::write(&dest, txt).map_err(Into::into)) {
                    Ok(()) => {
                        store.set_status(
                            format!("Saved Stream Doctor report to {}", dest.display()),
                            false,
                        );
                    }
                    Err(err) => {
                        store.set_status(format!("Report save failed: {err}"), true);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use analyzer_core::demo;
    use gpui::{point, px};

    use super::*;

    #[test]
    fn test_pixel_mapping_filter_and_mark_range() {
        let session =
            AnalysisSession::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None).unwrap();
        let mut tab = SessionTab::new("demo.flv".to_owned(), None, session);
        let canvas = CanvasInteractionState::default();

        // Decoded diagnostic frame is 320x180 (16:9). Place it in a 640x480 box -> 640x360 with 60px top/bottom letterbox.
        canvas.viewport_bounds.set(Bounds {
            origin: point(px(100.0), px(50.0)),
            size: gpui::size(px(640.0), px(480.0)),
        });
        let dims = tab.decoded_dimensions().unwrap();
        // Center of box -> pixel (160, 90)
        assert_eq!(
            canvas.map_window_pos_to_pixel(dims, point(px(420.0), px(290.0))),
            Some((160, 90))
        );
        // Outside box -> None
        assert_eq!(
            canvas.map_window_pos_to_pixel(dims, point(px(10.0), px(290.0))),
            None
        );

        // Live filter input validation
        tab.filter_input = "frame.type == \"key\"".to_owned();
        tab.apply_filter_input();
        assert!(tab.filter_error.is_none());
        let key_matches = tab.visible_frame_ids.iter().filter(|(_, m)| *m).count();
        assert_eq!(key_matches, tab.session.summary.keyframe_count);

        tab.filter_input = "frame.type == \"unterminated".to_owned();
        tab.apply_filter_input();
        assert!(tab.filter_error.is_some());

        // [mark_in..=mark_out] normalization
        tab.mark_in = Some(6);
        tab.mark_out = Some(2);
        assert_eq!(tab.normalized_mark_range(), Some((2, 6)));
        assert_eq!(
            tab.effective_export_range(),
            Some(ExportRange {
                start_frame: 2,
                end_frame: 6,
                snap_to_gop_idr: true
            })
        );
    }

    #[test]
    fn test_workspace_state_tab_and_filter_sync() {
        let s1 = AnalysisSession::from_bytes("a.flv", demo::build_demo_flv_bytes(), None).unwrap();
        let s2 = AnalysisSession::from_bytes("b.flv", demo::build_demo_flv_bytes(), None).unwrap();
        let mut store = WorkspaceState::new(vec![
            ("a.flv".to_owned(), None, s1),
            ("b.flv".to_owned(), None, s2),
        ]);
        let rev0 = store.filter_sync_rev;
        assert_eq!(store.active_tab, 0);
        store.switch_tab(1, ChannelView::Rgb, None);
        assert_eq!(store.active_tab, 1);
        assert_eq!(store.filter_sync_rev, rev0 + 1);

        assert_eq!(store.mode, WorkspaceMode::Workbench);
        store.toggle_mode();
        assert_eq!(store.mode, WorkspaceMode::Review);

        store.close_tab(1, ChannelView::Rgb, None);
        assert_eq!(store.tabs.len(), 1);
        assert_eq!(store.active_tab, 0);
    }
}
