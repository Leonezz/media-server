use std::path::PathBuf;

use analyzer_core::{AnalysisSession, EntityAnchor, FrameId, LayerRole, ViewTarget};

use crate::{
    command::{AppCommand, AppEffect, AppEvent},
    session_state::SessionState,
    types::{
        FilterPreset, FrontendCapabilities, InspectorDataMode, OverlayState, ScrollRequest,
        ScrollTarget, SessionId, SyncLink, SyncMode, TaskId, WorkspaceMode,
    },
};

/// Pure UI-agnostic multi-session workspace state machine (`Sans-I/O`).
///
/// Frontends (GPUI, future TUI, headless tests) mutate state exclusively through
/// [`Self::reduce`] and [`Self::apply_event`], and execute the returned [`AppEffect`]s.
pub struct WorkspaceEngine {
    pub tabs: Vec<SessionState>,
    pub active_tab: usize,
    pub secondary_tab: Option<usize>,
    pub sync_link: SyncLink,
    pub mode: WorkspaceMode,
    pub live_bar_open: bool,
    pub editing_input: bool,
    pub overlay: OverlayState,
    pub status_message: Option<(String, bool)>,
    pub filter_sync_rev: u64,
    pub scroll_seq: u64,
    pub capabilities: FrontendCapabilities,
    next_session_id: u64,
    next_task_id: u64,
}

impl WorkspaceEngine {
    pub fn new(
        initial_sessions: Vec<(String, Option<PathBuf>, AnalysisSession)>,
        capabilities: FrontendCapabilities,
    ) -> (Self, Vec<AppEffect>) {
        let mut engine = Self {
            tabs: Vec::with_capacity(initial_sessions.len().max(1)),
            active_tab: 0,
            secondary_tab: None,
            sync_link: SyncLink::default(),
            mode: WorkspaceMode::Workbench,
            live_bar_open: false,
            editing_input: false,
            overlay: OverlayState::None,
            status_message: None,
            filter_sync_rev: 1,
            scroll_seq: 0,
            capabilities,
            next_session_id: 1,
            next_task_id: 1,
        };

        let mut effects = Vec::new();
        for (title, path, session) in initial_sessions {
            let sid = engine.alloc_session_id();
            let (tab, init_effects) = SessionState::new(sid, title, path, false, session);
            engine.tabs.push(tab);
            effects.extend(init_effects);
        }
        (engine, effects)
    }

    #[inline]
    fn alloc_session_id(&mut self) -> SessionId {
        let id = SessionId(self.next_session_id);
        self.next_session_id += 1;
        id
    }

    #[inline]
    fn alloc_task_id(&mut self) -> TaskId {
        let id = TaskId(self.next_task_id);
        self.next_task_id += 1;
        id
    }

    #[inline]
    pub fn active_tab(&self) -> &SessionState {
        &self.tabs[self.active_tab]
    }

    #[inline]
    pub fn active_tab_mut(&mut self) -> &mut SessionState {
        &mut self.tabs[self.active_tab]
    }

    #[inline]
    pub fn secondary_tab(&self) -> Option<&SessionState> {
        self.secondary_tab.and_then(|idx| self.tabs.get(idx))
    }

    pub fn tab_by_id(&self, id: SessionId) -> Option<&SessionState> {
        self.tabs.iter().find(|t| t.id == id)
    }

    pub fn tab_by_id_mut(&mut self, id: SessionId) -> Option<&mut SessionState> {
        self.tabs.iter_mut().find(|t| t.id == id)
    }

    pub fn set_status(&mut self, msg: impl Into<String>, is_error: bool) {
        self.status_message = Some((msg.into(), is_error));
    }

    fn bump_filter_sync(&mut self) {
        self.filter_sync_rev = self.filter_sync_rev.wrapping_add(1);
    }

    fn push_scroll(&mut self, target: ScrollTarget, effects: &mut Vec<AppEffect>) {
        self.scroll_seq += 1;
        effects.push(AppEffect::Scroll(ScrollRequest {
            seq: self.scroll_seq,
            target,
        }));
    }

    fn emit_frame_scroll_if_selected(&mut self, effects: &mut Vec<AppEffect>) {
        let selected_frame = self.active_tab().selected_frame;
        if let Some(fid) = selected_frame {
            self.push_scroll(ScrollTarget::TimelineFrame(fid), effects);
            if let Some(row) = self
                .active_tab()
                .visible_frame_ids
                .iter()
                .position(|(id, _)| *id == fid)
            {
                self.push_scroll(ScrollTarget::ListRow(row), effects);
            }
        }
    }

    /// Synchronize [`Self::secondary_tab`] to match the primary tab's selected frame when [`SyncLink`] is locked.
    fn sync_secondary_if_linked(&mut self, effects: &mut Vec<AppEffect>) {
        if !self.sync_link.locked || self.sync_link.mode == SyncMode::Off {
            return;
        }
        let Some(sec_idx) = self.secondary_tab else {
            return;
        };
        if sec_idx == self.active_tab || sec_idx >= self.tabs.len() {
            return;
        }
        let Some(prim_fid) = self.tabs[self.active_tab].selected_frame else {
            return;
        };
        let Some(prim_frame) = self.tabs[self.active_tab].session.frame(prim_fid).cloned() else {
            return;
        };
        let sec_session = &self.tabs[sec_idx].session;
        if sec_session.frames.is_empty() {
            return;
        }

        let target_fid: Option<FrameId> = match self.sync_link.mode {
            SyncMode::Off => None,
            SyncMode::FrameIndex => {
                let idx = prim_frame.index.min(sec_session.frames.len() - 1);
                Some(sec_session.frames[idx].id)
            }
            SyncMode::Pts => sec_session
                .frames
                .iter()
                .min_by_key(|f| (f.pts_ms - prim_frame.pts_ms).abs())
                .map(|f| f.id),
            SyncMode::Dts => sec_session
                .frames
                .iter()
                .min_by_key(|f| (f.dts_ms - prim_frame.dts_ms).abs())
                .map(|f| f.id),
            SyncMode::ArrivalUs => {
                let target_us = prim_frame.dts_ms.saturating_mul(1000);
                sec_session
                    .frames
                    .iter()
                    .min_by_key(|f| (f.dts_ms.saturating_mul(1000) - target_us).abs())
                    .map(|f| f.id)
            }
        };

        if let Some(fid) = target_fid
            && self.tabs[sec_idx].selected_frame != Some(fid)
        {
            let eff = self.tabs[sec_idx].select_anchor(EntityAnchor::Frame(fid), false);
            effects.extend(eff);
        }
    }

    pub fn reduce(&mut self, cmd: AppCommand) -> Vec<AppEffect> {
        let mut effects = Vec::new();
        match cmd {
            AppCommand::SwitchTab(idx) => {
                if idx < self.tabs.len() && self.active_tab != idx {
                    self.active_tab = idx;
                    self.bump_filter_sync();
                    if let Some(fid) = self.active_tab().selected_frame {
                        let need_decode = self.active_tab().decode_summary.is_none()
                            && self.active_tab().session.frame(fid).is_some_and(|f| {
                                matches!(
                                    f.kind,
                                    analyzer_core::FrameKind::VideoKey
                                        | analyzer_core::FrameKind::VideoDelta
                                )
                            });
                        if need_decode {
                            let tab = self.active_tab_mut();
                            tab.decode_gen = tab.decode_gen.next();
                            tab.pending_decode_frame = Some(fid);
                            effects.push(AppEffect::DecodeFrame {
                                session_id: tab.id,
                                frame_id: fid,
                                decode_gen: tab.decode_gen,
                            });
                        }
                    }
                }
            }
            AppCommand::CloseTab(idx) => {
                if self.tabs.len() > 1 && idx < self.tabs.len() {
                    let removed = self.tabs.remove(idx);
                    if removed.is_live {
                        effects.push(AppEffect::StopLiveCapture {
                            session_id: removed.id,
                        });
                    }
                    if self.active_tab >= self.tabs.len() {
                        self.active_tab = self.tabs.len() - 1;
                    } else if idx < self.active_tab {
                        self.active_tab -= 1;
                    }
                    self.secondary_tab = match self.secondary_tab {
                        Some(sec) if sec == idx => None,
                        Some(sec) if sec > idx => Some(sec - 1),
                        other => other,
                    };
                    self.bump_filter_sync();
                }
            }
            AppCommand::OpenPaths(paths) => {
                if !paths.is_empty() {
                    let task_id = self.alloc_task_id();
                    effects.push(AppEffect::OpenFiles { task_id, paths });
                }
            }
            AppCommand::RequestOpenFileDialog => {
                if self.capabilities.supports_file_dialogs {
                    effects.push(AppEffect::OpenFileDialog);
                } else {
                    self.set_status("File dialog is unavailable on this frontend", true);
                }
            }
            AppCommand::ToggleLiveBar => {
                self.live_bar_open = !self.live_bar_open;
            }
            AppCommand::StartLiveCapture(url) => {
                let trimmed = url.trim().to_owned();
                if trimmed.is_empty() {
                    self.set_status("Enter a live stream URL first", true);
                } else {
                    let task_id = self.alloc_task_id();
                    effects.push(AppEffect::StartLiveCapture {
                        task_id,
                        url: trimmed,
                    });
                }
            }
            AppCommand::ToggleLivePause => {
                let tab = self.active_tab_mut();
                if tab.is_live {
                    tab.live_paused = !tab.live_paused;
                }
            }
            AppCommand::StopLiveCapture => {
                let tab = self.active_tab_mut();
                if tab.is_live {
                    tab.is_live = false;
                    tab.live_paused = false;
                    let sid = tab.id;
                    self.set_status("Live capture stopped", false);
                    effects.push(AppEffect::StopLiveCapture { session_id: sid });
                }
            }
            AppCommand::ToggleReviewMode => {
                self.mode = match self.mode {
                    WorkspaceMode::Workbench => WorkspaceMode::Review,
                    WorkspaceMode::Review => WorkspaceMode::Workbench,
                };
            }
            AppCommand::SetEditingInput(editing) => {
                self.editing_input = editing;
            }
            AppCommand::SetListTab(list_tab) => {
                self.active_tab_mut().list_tab = list_tab;
            }
            AppCommand::SetInspectorTab(inspector_tab) => {
                self.active_tab_mut().inspector_tab = inspector_tab;
            }
            AppCommand::SetTimelineAxis(axis) => {
                self.active_tab_mut().timeline_axis = axis;
            }
            AppCommand::SetTimelineDimension(dim) => {
                self.active_tab_mut().timeline_dimension = dim;
            }
            AppCommand::ToggleTimelineCategory(cat) => {
                self.active_tab_mut().timeline_type_filter.toggle(cat);
            }
            AppCommand::SetTimelineCurve(curve) => {
                self.active_tab_mut().timeline_curve = curve;
            }
            AppCommand::SetInspectorDataMode(mode) => {
                self.active_tab_mut().inspector_data_mode = mode;
            }
            AppCommand::SetSyncLink(sync_link) => {
                self.sync_link = sync_link;
                if self.secondary_tab.is_none() && self.tabs.len() > 1 {
                    let sec = if self.active_tab == 0 { 1 } else { 0 };
                    self.secondary_tab = Some(sec);
                }
                self.sync_secondary_if_linked(&mut effects);
            }
            AppCommand::SetSecondaryTab(sec) => {
                self.secondary_tab = sec.filter(|idx| *idx < self.tabs.len());
                self.sync_secondary_if_linked(&mut effects);
            }
            AppCommand::SetOverlay(overlay) => {
                self.overlay = overlay;
            }
            AppCommand::ClearStatus => {
                self.status_message = None;
            }
            AppCommand::SelectAnchor(anchor) => {
                let eff = self.active_tab_mut().select_anchor(anchor, true);
                effects.extend(eff);
                self.emit_frame_scroll_if_selected(&mut effects);
                self.sync_secondary_if_linked(&mut effects);
            }
            AppCommand::StepFrame(delta) => {
                let eff = self.active_tab_mut().step_frame(delta);
                effects.extend(eff);
                self.emit_frame_scroll_if_selected(&mut effects);
                self.sync_secondary_if_linked(&mut effects);
            }
            AppCommand::StepKeyframe { forward } => {
                let eff = self.active_tab_mut().step_keyframe(forward);
                effects.extend(eff);
                self.emit_frame_scroll_if_selected(&mut effects);
                self.sync_secondary_if_linked(&mut effects);
            }
            AppCommand::StepProblem { forward } => {
                let eff = self.active_tab_mut().step_problem(forward);
                effects.extend(eff);
                self.emit_frame_scroll_if_selected(&mut effects);
                self.sync_secondary_if_linked(&mut effects);
            }
            AppCommand::StepFilterMatch { forward } => {
                let eff = self.active_tab_mut().step_filter_match(forward);
                effects.extend(eff);
                self.emit_frame_scroll_if_selected(&mut effects);
                self.sync_secondary_if_linked(&mut effects);
            }
            AppCommand::NavigateBack => {
                let eff = self.active_tab_mut().navigate_back();
                effects.extend(eff);
                self.emit_frame_scroll_if_selected(&mut effects);
                self.sync_secondary_if_linked(&mut effects);
            }
            AppCommand::NavigateForward => {
                let eff = self.active_tab_mut().navigate_forward();
                effects.extend(eff);
                self.emit_frame_scroll_if_selected(&mut effects);
                self.sync_secondary_if_linked(&mut effects);
            }
            AppCommand::ClearSelection => {
                if !matches!(self.overlay, OverlayState::None) {
                    self.overlay = OverlayState::None;
                } else if self.live_bar_open {
                    self.live_bar_open = false;
                } else {
                    self.active_tab_mut().selected_node_id = None;
                }
            }
            AppCommand::SelectLineageSlot(slot_idx) => {
                self.active_tab_mut().select_lineage_slot(slot_idx);
            }
            AppCommand::StepLineageSibling { slot_idx, delta } => {
                self.active_tab_mut().step_lineage_sibling(slot_idx, delta);
            }
            AppCommand::SelectSyntaxNode(node_id) => {
                self.active_tab_mut().selected_node_id = Some(node_id);
                self.push_scroll(ScrollTarget::SyntaxNode(node_id), &mut effects);
            }
            AppCommand::SelectByteOffset(byte_idx) => {
                self.active_tab_mut().select_byte_offset(byte_idx);
                if let Some(node_id) = self.active_tab().selected_node_id {
                    self.push_scroll(ScrollTarget::SyntaxNode(node_id), &mut effects);
                }
            }
            AppCommand::SelectStreamByteOffset(abs_offset) => {
                let eff = self.active_tab_mut().select_stream_byte_offset(abs_offset);
                effects.extend(eff);
                self.sync_secondary_if_linked(&mut effects);
                self.emit_frame_scroll_if_selected(&mut effects);
            }
            AppCommand::TogglePathCollapsed { target, path } => {
                self.active_tab_mut().toggle_path_collapsed(target, path);
            }
            AppCommand::ToggleWatchPath(path) => {
                self.active_tab_mut().toggle_watch_path(path);
            }
            AppCommand::ToggleExpandedFrame(fid) => {
                let tab = self.active_tab_mut();
                tab.expanded_frame = if tab.expanded_frame == Some(fid) {
                    None
                } else {
                    Some(fid)
                };
            }
            AppCommand::ToggleExpandedPacket(pid) => {
                let tab = self.active_tab_mut();
                tab.expanded_packet = if tab.expanded_packet == Some(pid) {
                    None
                } else {
                    Some(pid)
                };
            }
            AppCommand::ToggleExpandedSignaling(sid) => {
                let tab = self.active_tab_mut();
                tab.expanded_signaling = if tab.expanded_signaling == Some(sid) {
                    None
                } else {
                    Some(sid)
                };
            }
            AppCommand::ExecuteSemanticAction(target) => match target {
                ViewTarget::SelectAnchor(anchor) => {
                    let eff = self.active_tab_mut().select_anchor(anchor, true);
                    effects.extend(eff);
                    self.emit_frame_scroll_if_selected(&mut effects);
                    self.sync_secondary_if_linked(&mut effects);
                }
                ViewTarget::SelectLayer(role) => {
                    let tab = self.active_tab_mut();
                    tab.preferred_role = role;
                    if let Some(slot_idx) =
                        tab.lineage_stack.slots.iter().position(|s| s.role == role)
                    {
                        tab.select_lineage_slot(slot_idx);
                    }
                }
                ViewTarget::ApplyFilter(expr_str) => {
                    let tab = self.active_tab_mut();
                    tab.filter_preset = FilterPreset::None;
                    tab.filter_input = expr_str;
                    tab.apply_filter_input();
                    self.bump_filter_sync();
                }
                ViewTarget::InspectByteRange(range) => {
                    let tab = self.active_tab_mut();
                    tab.inspector_data_mode = InspectorDataMode::ForceHex;
                    tab.select_byte_offset(range.start);
                    self.push_scroll(ScrollTarget::HexByte(range.start), &mut effects);
                }
            },
            AppCommand::SetFilterInput(text) => {
                let tab = self.active_tab_mut();
                tab.filter_preset = FilterPreset::None;
                tab.filter_input = text;
                tab.apply_filter_input();
            }
            AppCommand::ApplyFilterPreset(preset) => {
                self.active_tab_mut().set_filter_preset(preset);
                self.bump_filter_sync();
            }
            AppCommand::ToggleFilterMode => {
                self.active_tab_mut().toggle_filter_mode();
            }
            AppCommand::ToggleTrackFilter(track_id) => {
                self.active_tab_mut().toggle_track_filter(track_id);
            }
            AppCommand::ToggleQuickKeyframes => {
                let tab = self.active_tab_mut();
                tab.quick_filter.only_keyframes = !tab.quick_filter.only_keyframes;
                tab.recompute_visible_frames();
            }
            AppCommand::ToggleQuickErrors => {
                let tab = self.active_tab_mut();
                tab.quick_filter.only_errors = !tab.quick_filter.only_errors;
                tab.recompute_visible_frames();
            }
            AppCommand::ToggleQuickVideo => {
                let tab = self.active_tab_mut();
                tab.quick_filter.only_video = !tab.quick_filter.only_video;
                tab.recompute_visible_frames();
            }
            AppCommand::ToggleQuickAudio => {
                let tab = self.active_tab_mut();
                tab.quick_filter.only_audio = !tab.quick_filter.only_audio;
                tab.recompute_visible_frames();
            }
            AppCommand::ClearFilter => {
                let tab = self.active_tab_mut();
                tab.hidden_tracks.clear();
                tab.quick_filter = Default::default();
                tab.filter_preset = FilterPreset::None;
                tab.filter_input.clear();
                tab.compiled_expr = None;
                tab.filter_error = None;
                tab.recompute_visible_frames();
                self.bump_filter_sync();
            }
            AppCommand::MarkIn => {
                self.active_tab_mut().set_mark_in();
            }
            AppCommand::MarkOut => {
                self.active_tab_mut().set_mark_out();
            }
            AppCommand::SetMarkIn(idx) => {
                self.active_tab_mut().set_mark_in_at(idx);
            }
            AppCommand::SetMarkOut(idx) => {
                self.active_tab_mut().set_mark_out_at(idx);
            }
            AppCommand::SetMarkRange(range) => {
                self.active_tab_mut().set_mark_range(range);
            }
            AppCommand::ClearMarks => {
                self.active_tab_mut().clear_marks();
            }
            AppCommand::RequestExportSlice => {
                let sid = self.active_tab().id;
                let task_id = self.alloc_task_id();
                effects.push(AppEffect::ExportSlice {
                    task_id,
                    session_id: sid,
                });
            }
            AppCommand::RequestExportReport => {
                let sid = self.active_tab().id;
                let task_id = self.alloc_task_id();
                effects.push(AppEffect::ExportReport {
                    task_id,
                    session_id: sid,
                });
            }
        }
        let _ = LayerRole::Frame; // keep import clean if needed
        effects
    }

    pub fn apply_event(&mut self, event: AppEvent) -> Vec<AppEffect> {
        let mut effects = Vec::new();
        match event {
            AppEvent::FrameDecoded(summary) => {
                if let Some(tab) = self.tab_by_id_mut(summary.session_id) {
                    tab.apply_decode_summary(summary);
                }
            }
            AppEvent::FilesOpened {
                task_id: _,
                sessions,
                errors,
            } => {
                let mut last_idx = None;
                for (title, path, session) in sessions {
                    let sid = self.alloc_session_id();
                    let (tab, init_eff) = SessionState::new(sid, title, path, false, session);
                    self.tabs.push(tab);
                    effects.extend(init_eff);
                    last_idx = Some(self.tabs.len() - 1);
                }
                if let Some(idx) = last_idx {
                    self.active_tab = idx;
                    self.bump_filter_sync();
                }
                if errors.is_empty() {
                    self.status_message = None;
                } else {
                    self.set_status(errors.join(" | "), true);
                }
            }
            AppEvent::LiveSessionStarted {
                task_id: _,
                title,
                session,
            } => {
                let sid = self.alloc_session_id();
                let (tab, init_eff) = SessionState::new(sid, title.clone(), None, true, session);
                self.tabs.push(tab);
                self.active_tab = self.tabs.len() - 1;
                self.live_bar_open = false;
                self.bump_filter_sync();
                self.set_status(format!("Connected live stream: {title}"), false);
                effects.extend(init_eff);
            }
            AppEvent::LiveSnapshot {
                session_id,
                session,
            } => {
                if let Some(idx) = self.tabs.iter().position(|t| t.id == session_id)
                    && !self.tabs[idx].live_paused
                {
                    let eff = self.tabs[idx].apply_live_snapshot(session);
                    effects.extend(eff);
                    if idx == self.active_tab {
                        self.sync_secondary_if_linked(&mut effects);
                    }
                }
            }
            AppEvent::LiveCaptureError {
                task_id: _,
                message,
            } => {
                self.set_status(message, true);
            }
            AppEvent::ExportFinished {
                task_id: _,
                message,
                is_error,
            } => {
                self.set_status(message, is_error);
            }
        }
        effects
    }
}
