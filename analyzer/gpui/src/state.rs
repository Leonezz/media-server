use std::{collections::HashSet, sync::Arc};

use analyzer_core::{
    AnalysisSession, FilterExpr, FilterMode, FrameId, FrameKind, InspectView, LineageBreadcrumb,
    PacketId, QuickFilter, SignalingId, SubUnitId, inspect_layer,
};
use analyzer_decode::{ChannelView, DecodeState, DiagnosticSoftwareDecoder, VideoDecoder};
use gpui::{RenderImage, Window};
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
            Self::None => "All Frames",
            Self::Keyframes => "frame.type == \"key\"",
            Self::Errors => "frame.has_issue == true",
            Self::VideoOnly => "track.kind == \"video\"",
            Self::NonZeroCts => "frame.cts != 0",
        }
    }
}

pub struct SessionTab {
    pub title: String,
    pub session: Arc<AnalysisSession>,
    pub decoder: DiagnosticSoftwareDecoder,

    pub selected_frame: Option<FrameId>,
    pub expanded_frame: Option<FrameId>,
    pub breadcrumb: LineageBreadcrumb,
    pub active_layer_idx: usize,

    pub inspect_view: Option<InspectView>,
    pub inspect_error: Option<String>,
    pub selected_node_id: Option<NodeId>,
    pub collapsed_nodes: HashSet<NodeId>,
    pub watched_fields: Vec<String>,

    pub decode_state: Option<DecodeState>,
    pub cached_render_image: Option<Arc<RenderImage>>,
    pub channel_view: ChannelView,
    pub probe_coord: (u32, u32),
    pub show_histogram: bool,

    pub filter_mode: FilterMode,
    pub quick_filter: QuickFilter,
    pub filter_preset: FilterPreset,
    pub compiled_expr: Option<FilterExpr>,
    pub list_tab: ListViewTab,
    pub inspector_tab: InspectorTab,
    pub timeline_axis: TimelineAxisMode,

    /// Filtered frame IDs (or all frame IDs in Highlight mode) for Zone 2 `uniform_list`.
    pub visible_frame_ids: Vec<(FrameId, bool)>,
}

impl SessionTab {
    pub fn new(title: String, session: AnalysisSession) -> Self {
        let initial_frame = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoKey)
            .or_else(|| session.frames.first())
            .map(|f| f.id);

        let mut tab = Self {
            title,
            session: Arc::new(session),
            decoder: DiagnosticSoftwareDecoder::new(),
            selected_frame: None,
            expanded_frame: None,
            breadcrumb: LineageBreadcrumb::default(),
            active_layer_idx: 0,
            inspect_view: None,
            inspect_error: None,
            selected_node_id: None,
            collapsed_nodes: HashSet::new(),
            watched_fields: vec![
                "tag_header.tag_flags.tag_type".to_owned(),
                "tag_header.effective_timestamp_ms".to_owned(),
                "AVCProfileIndication".to_owned(),
                "nal_unit_type".to_owned(),
            ],
            decode_state: None,
            cached_render_image: None,
            channel_view: ChannelView::Rgb,
            probe_coord: (96, 64),
            show_histogram: false,
            filter_mode: FilterMode::Highlight,
            quick_filter: QuickFilter::default(),
            filter_preset: FilterPreset::None,
            compiled_expr: None,
            list_tab: ListViewTab::MediaFrames,
            inspector_tab: InspectorTab::SyntaxHex,
            timeline_axis: TimelineAxisMode::IndexUniform,
            visible_frame_ids: Vec::new(),
        };

        tab.recompute_visible_frames();
        if let Some(fid) = initial_frame {
            tab.select_frame_without_window(fid);
        }
        tab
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
        self.compiled_expr = match preset {
            FilterPreset::None => None,
            _ => FilterExpr::parse(preset.label()).ok().flatten(),
        };
        self.recompute_visible_frames();
    }

    pub fn toggle_filter_mode(&mut self) {
        self.filter_mode = match self.filter_mode {
            FilterMode::Filter => FilterMode::Highlight,
            FilterMode::Highlight => FilterMode::Filter,
        };
        self.recompute_visible_frames();
    }

    /// Update selection across Timeline, List, Canvas decode, and Zone 4 Inspector.
    pub fn select_frame(&mut self, frame_id: FrameId, window: &mut Window) {
        self.select_frame_without_window(frame_id);
        self.refresh_gpu_image(Some(window));
    }

    pub fn select_frame_without_window(&mut self, frame_id: FrameId) {
        self.selected_frame = Some(frame_id);
        self.breadcrumb = self.session.lineage_for_frame(frame_id);
        self.active_layer_idx = 0;
        self.refresh_inspect_view();

        let state = self.decoder.decode_frame(&self.session, frame_id);
        self.decode_state = Some(state);
        self.rebuild_cpu_render_image_only();
    }

    pub fn select_sub_unit(&mut self, sub_unit_id: SubUnitId, window: &mut Window) {
        if let Some(sub) = self.session.sub_unit(sub_unit_id).cloned() {
            if self.selected_frame != Some(sub.frame_id) {
                self.selected_frame = Some(sub.frame_id);
                let state = self.decoder.decode_frame(&self.session, sub.frame_id);
                self.decode_state = Some(state);
                self.refresh_gpu_image(Some(window));
            }
            self.breadcrumb = self.session.lineage_for_sub_unit(sub_unit_id);
            self.active_layer_idx = self.breadcrumb.layers.len().saturating_sub(1);
            self.refresh_inspect_view();
        }
    }

    pub fn select_layer(&mut self, idx: usize) {
        if idx < self.breadcrumb.layers.len() {
            self.active_layer_idx = idx;
            self.refresh_inspect_view();
        }
    }

    pub fn select_packet(&mut self, packet_id: PacketId, window: &mut Window) {
        if let Some(pkt) = self.session.packet(packet_id).cloned() {
            if let Some(fid) = pkt.frame_id {
                self.selected_frame = Some(fid);
                let state = self.decoder.decode_frame(&self.session, fid);
                self.decode_state = Some(state);
                self.refresh_gpu_image(Some(window));
            }
            self.breadcrumb = self.session.lineage_for_packet(packet_id);
            self.active_layer_idx = 0;
            self.refresh_inspect_view();
        }
    }

    pub fn select_signaling(&mut self, sig_id: SignalingId, window: &mut Window) {
        if let Some(sig) = self.session.signaling_event(sig_id).cloned() {
            if let Some(fid) = sig.frame_id {
                self.selected_frame = Some(fid);
                let state = self.decoder.decode_frame(&self.session, fid);
                self.decode_state = Some(state);
                self.refresh_gpu_image(Some(window));
            }
            self.breadcrumb = self.session.lineage_for_signaling(sig_id);
            self.active_layer_idx = 0;
            self.refresh_inspect_view();
        }
    }

    pub fn refresh_inspect_view(&mut self) {
        self.selected_node_id = None;
        self.collapsed_nodes.clear();
        let Some(layer) = self.breadcrumb.layers.get(self.active_layer_idx) else {
            self.inspect_view = None;
            self.inspect_error = None;
            return;
        };
        match inspect_layer(&self.session, layer) {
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

    pub fn toggle_node_collapsed(&mut self, node_id: NodeId) {
        if !self.collapsed_nodes.remove(&node_id) {
            self.collapsed_nodes.insert(node_id);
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
        } else {
            self.watched_fields.push(path);
        }
    }

    pub fn set_channel_view(&mut self, channel: ChannelView, window: &mut Window) {
        if self.channel_view != channel {
            self.channel_view = channel;
            self.refresh_gpu_image(Some(window));
        }
    }

    pub fn refresh_gpu_image(&mut self, window: Option<&mut Window>) {
        if let Some(w) = window
            && let Some(old) = self.cached_render_image.take()
        {
            let _ = w.drop_image(old);
        }
        self.rebuild_cpu_render_image_only();
    }

    fn rebuild_cpu_render_image_only(&mut self) {
        let decoded = match &self.decode_state {
            Some(DecodeState::Ready(f)) => Some(f),
            Some(DecodeState::CorruptedBestEffort { frame, .. }) => Some(frame),
            Some(DecodeState::Undecodable { .. }) | None => None,
        };

        self.cached_render_image = decoded.and_then(|frame| {
            let bgra = frame.to_bgra(self.channel_view);
            let rgba_img = RgbaImage::from_raw(frame.width, frame.height, bgra)?;
            let img_frame = ImageFrame::new(rgba_img);
            Some(Arc::new(RenderImage::new(SmallVec::from_buf([img_frame]))))
        });
    }

    pub fn step_frame(&mut self, delta: isize, window: &mut Window) {
        if self.session.frames.is_empty() {
            return;
        }
        let cur = self.selected_frame.map(|id| id.0 as isize).unwrap_or(0);
        let next = (cur + delta).clamp(0, (self.session.frames.len() - 1) as isize) as u32;
        self.select_frame(FrameId(next), window);
    }

    pub fn step_keyframe(&mut self, forward: bool, window: &mut Window) {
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
            self.select_frame(id, window);
        }
    }

    pub fn step_problem(&mut self, forward: bool, window: &mut Window) {
        if self.session.diagnostics.is_empty() {
            return;
        }
        let cur_idx = self.selected_frame.map(|f| f.0).unwrap_or(0);
        let target = if forward {
            self.session
                .diagnostics
                .iter()
                .find_map(|d| d.frame_id.filter(|fid| fid.0 > cur_idx))
                .or_else(|| self.session.diagnostics.iter().find_map(|d| d.frame_id))
        } else {
            self.session
                .diagnostics
                .iter()
                .rev()
                .find_map(|d| d.frame_id.filter(|fid| fid.0 < cur_idx))
                .or_else(|| {
                    self.session
                        .diagnostics
                        .iter()
                        .rev()
                        .find_map(|d| d.frame_id)
                })
        };
        if let Some(fid) = target {
            self.select_frame(fid, window);
        }
    }
}
