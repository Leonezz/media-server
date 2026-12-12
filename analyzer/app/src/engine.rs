use std::{collections::HashMap, path::PathBuf};

use analyzer_core::{AnalysisSession, EntityAnchor};

use crate::{
    ViewTarget,
    command::{AppCommand, AppEffect, AppEvent},
    session_state::{PreparedSession, SessionState},
    types::{
        FilterPreset, FrontendCapabilities, InspectorDataMode, OverlayState, ScrollRequest,
        ScrollTarget, SessionId, SyncLink, SyncMode, TaskId, WorkspaceMode,
    },
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum PendingTask {
    OpenFiles,
    StartLive(SessionId),
    Export(SessionId),
}

/// Pure UI-agnostic multi-session workspace state machine (`Sans-I/O`).
///
/// Frontends (GPUI, future TUI, headless tests) mutate state exclusively through
/// [`Self::reduce`] and [`Self::apply_event`], and execute the returned [`AppEffect`]s.
pub struct WorkspaceEngine {
    pub tabs: Vec<SessionState>,
    pub active_tab: SessionId,
    pub secondary_tab: Option<SessionId>,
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
    pending: HashMap<TaskId, PendingTask>,
    latest_open: Option<TaskId>,
}

impl WorkspaceEngine {
    pub fn new(
        initial_sessions: Vec<(String, Option<PathBuf>, AnalysisSession)>,
        capabilities: FrontendCapabilities,
    ) -> (Self, Vec<AppEffect>) {
        let sessions = initial_sessions
            .into_iter()
            .map(|(name, path, session)| (name, path, PreparedSession::new(session)))
            .collect();
        Self::from_prepared(sessions, capabilities)
    }

    pub fn from_prepared(
        initial_sessions: Vec<(String, Option<PathBuf>, PreparedSession)>,
        capabilities: FrontendCapabilities,
    ) -> (Self, Vec<AppEffect>) {
        let mut engine = Self {
            tabs: Vec::with_capacity(initial_sessions.len().max(1)),
            active_tab: SessionId(1),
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
            pending: HashMap::new(),
            latest_open: None,
        };

        let mut effects = Vec::new();
        for (title, path, session) in initial_sessions {
            let sid = engine.alloc_session_id();
            let (tab, init_effects) = SessionState::from_prepared(sid, title, path, false, session);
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
    fn alloc_task_id(&mut self, task: PendingTask) -> TaskId {
        let id = TaskId(self.next_task_id);
        self.next_task_id += 1;
        if let PendingTask::Export(_) = task {
            // Only the newest export for a session owns its completion message.
            self.pending.retain(|_, pending| *pending != task);
        }
        self.pending.insert(id, task);
        id
    }

    /// A capture owns its destination even if another tab receives focus before startup.
    pub fn pending_live_session(&self, task_id: TaskId) -> Option<SessionId> {
        match self.pending.get(&task_id) {
            Some(PendingTask::StartLive(sid)) => Some(*sid),
            _ => None,
        }
    }

    #[inline]
    pub fn active_tab(&self) -> &SessionState {
        self.tab_by_id(self.active_tab)
            .expect("active session must exist")
    }

    #[inline]
    pub fn active_tab_mut(&mut self) -> &mut SessionState {
        self.tab_by_id_mut(self.active_tab)
            .expect("active session must exist")
    }

    #[inline]
    pub fn secondary_tab(&self) -> Option<&SessionState> {
        self.secondary_tab.and_then(|sid| self.tab_by_id(sid))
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
            session_id: self.active_tab,
            seq: self.scroll_seq,
            target,
        }));
    }

    /// Broadcast one session-scoped reveal. Each panel maps the same ID to its own layout.
    fn scroll_to_selection(&mut self, effects: &mut Vec<AppEffect>) {
        let tab = self.active_tab();
        if let Some(fid) = tab
            .selection
            .selected_frame
            .filter(|id| tab.frame_visible(*id))
        {
            self.push_scroll(ScrollTarget::TimelineFrame(fid), effects);
        } else if let Some(pid) = tab.selection.selected_packet
            && let Some(item) = tab.timeline_model.packet_items.get(pid.0 as usize)
            && tab.timeline_item_visible(item)
        {
            self.push_scroll(ScrollTarget::TimelinePacket(pid), effects);
        }
    }

    fn reveal_selection(&mut self, effects: &mut Vec<AppEffect>) {
        self.scroll_to_selection(effects);
        self.sync_secondary_if_linked(effects);
    }

    fn sync_secondary_if_linked(&mut self, effects: &mut Vec<AppEffect>) {
        if !self.sync_link.locked || self.sync_link.mode == SyncMode::Off {
            return;
        }
        let Some(secondary) = self.secondary_tab() else {
            return;
        };
        let primary = self.active_tab();
        if secondary.id == primary.id {
            return;
        }
        let Some(frame) = primary
            .selection
            .selected_frame
            .and_then(|id| primary.session.frame(id))
        else {
            return;
        };
        let frames = &secondary.session.frames;
        let target = match self.sync_link.mode {
            SyncMode::Off => None,
            SyncMode::FrameIndex => frames
                .get(frame.index)
                .or_else(|| frames.last())
                .map(|f| f.id),
            SyncMode::Pts => secondary
                .session
                .tracks
                .iter()
                .filter_map(|track| {
                    secondary
                        .session
                        .nearest_presentation(track.id, frame.pts_ms)
                })
                .filter_map(|id| secondary.session.frame(id))
                .min_by_key(|f| f.pts_ms.abs_diff(frame.pts_ms))
                .map(|f| f.id),
            SyncMode::Dts => frames
                .iter()
                .min_by_key(|f| f.dts_ms.abs_diff(frame.dts_ms))
                .map(|f| f.id),
            SyncMode::ArrivalUs => {
                let arrival = primary
                    .selection
                    .selected_packet
                    .or_else(|| frame.packet_ids.first().copied())
                    .and_then(|id| primary.session.packet(id))
                    .map(|p| p.arrival_us);
                arrival.and_then(|us| {
                    secondary
                        .session
                        .packets
                        .iter()
                        .filter_map(|p| p.frame_id.map(|fid| (p.arrival_us.abs_diff(us), fid)))
                        .min_by_key(|&(distance, _)| distance)
                        .map(|(_, fid)| fid)
                })
            }
        };
        if let Some(fid) = target
            && secondary.selection.selected_frame != Some(fid)
            && let Some(tab) = self.tab_by_id_mut(secondary.id)
        {
            effects.extend(tab.select_anchor(EntityAnchor::Frame(fid), false));
        }
    }

    fn switch_to(&mut self, sid: SessionId, effects: &mut Vec<AppEffect>) {
        if self.active_tab == sid || self.tab_by_id(sid).is_none() {
            return;
        }
        if self.secondary_tab == Some(sid) {
            self.secondary_tab = self.tab_by_id(self.active_tab).map(|tab| tab.id);
        }
        self.active_tab = sid;
        self.bump_filter_sync();
        effects.extend(self.active_tab_mut().request_selected_decode());
        self.reveal_selection(effects);
    }

    fn close_tab(&mut self, sid: SessionId, effects: &mut Vec<AppEffect>) {
        if self.tabs.len() <= 1 {
            return;
        }
        let Some(index) = self.tabs.iter().position(|tab| tab.id == sid) else {
            return;
        };
        let removed = self.tabs.remove(index);
        if removed.live.is_live {
            effects.push(AppEffect::StopLiveCapture { session_id: sid });
        }
        self.pending
            .retain(|_, job| *job != PendingTask::Export(sid));
        if self.secondary_tab == Some(sid) {
            self.secondary_tab = None;
        }
        if self.active_tab == sid {
            self.latest_open = None;
            let next = self.tabs[index.min(self.tabs.len() - 1)].id;
            self.switch_to(next, effects);
        }
    }

    pub fn reduce(&mut self, cmd: AppCommand) -> Vec<AppEffect> {
        let mut effects = Vec::new();
        let layout = |tab: &SessionState| {
            (
                tab.filter.revision,
                tab.timeline_type_filter,
                tab.timeline_dimension,
                tab.timeline_axis,
                tab.list_tab,
            )
        };
        let active = self.active_tab;
        let before = self.tab_by_id(active).map(layout);
        match cmd {
            AppCommand::SwitchTab(sid) => {
                if self.tab_by_id(sid).is_some() {
                    self.latest_open = None;
                    self.switch_to(sid, &mut effects);
                }
            }
            AppCommand::CloseTab(sid) => self.close_tab(sid, &mut effects),
            AppCommand::OpenPaths(paths) => {
                if !paths.is_empty() {
                    let task_id = self.alloc_task_id(PendingTask::OpenFiles);
                    self.latest_open = Some(task_id);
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
                    let sid = self.alloc_session_id();
                    let task_id = self.alloc_task_id(PendingTask::StartLive(sid));
                    self.latest_open = Some(task_id);
                    effects.push(AppEffect::StartLiveCapture {
                        task_id,
                        url: trimmed,
                    });
                }
            }
            AppCommand::ToggleLivePause => {
                let tab = self.active_tab_mut();
                if tab.live.is_live {
                    tab.live.paused = !tab.live.paused;
                }
            }
            AppCommand::SetLiveFollow(follow) => {
                if self.active_tab().live.is_live {
                    effects.extend(self.active_tab_mut().set_live_follow(follow));
                    if follow {
                        self.reveal_selection(&mut effects);
                    }
                }
            }
            AppCommand::StopLiveCapture => {
                let tab = self.active_tab_mut();
                if tab.live.is_live {
                    tab.live.stop();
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
                    self.secondary_tab = self
                        .tabs
                        .iter()
                        .find(|tab| tab.id != self.active_tab)
                        .map(|tab| tab.id);
                }
                self.sync_secondary_if_linked(&mut effects);
            }
            AppCommand::SetSecondaryTab(sec) => {
                self.secondary_tab =
                    sec.filter(|&sid| sid != self.active_tab && self.tab_by_id(sid).is_some());
                self.sync_secondary_if_linked(&mut effects);
            }
            AppCommand::SetOverlay(overlay) => {
                self.overlay = overlay;
            }
            AppCommand::ClearStatus => {
                self.status_message = None;
            }
            AppCommand::SelectAnchor(anchor)
            | AppCommand::ExecuteSemanticAction(ViewTarget::SelectAnchor(anchor)) => {
                effects.extend(self.active_tab_mut().select_anchor(anchor, true));
                self.reveal_selection(&mut effects);
            }
            AppCommand::StepFrame(delta) => {
                effects.extend(self.active_tab_mut().step_frame(delta));
                self.reveal_selection(&mut effects);
            }
            AppCommand::StepKeyframe { forward } => {
                effects.extend(self.active_tab_mut().step_keyframe(forward));
                self.reveal_selection(&mut effects);
            }
            AppCommand::StepProblem { forward } => {
                effects.extend(self.active_tab_mut().step_problem(forward));
                self.reveal_selection(&mut effects);
            }
            AppCommand::StepFilterMatch { forward } => {
                effects.extend(self.active_tab_mut().step_filter_match(forward));
                self.reveal_selection(&mut effects);
            }
            AppCommand::NavigateBack => {
                effects.extend(self.active_tab_mut().navigate_back());
                self.reveal_selection(&mut effects);
            }
            AppCommand::NavigateForward => {
                effects.extend(self.active_tab_mut().navigate_forward());
                self.reveal_selection(&mut effects);
            }
            AppCommand::ClearSelection => {
                if !matches!(self.overlay, OverlayState::None) {
                    self.overlay = OverlayState::None;
                } else if self.live_bar_open {
                    self.live_bar_open = false;
                } else {
                    self.active_tab_mut().selection.selected_node_id = None;
                }
            }
            AppCommand::SelectLineageSlot(slot_idx) => {
                self.active_tab_mut().select_lineage_slot(slot_idx);
            }
            AppCommand::StepLineageSibling { slot_idx, delta } => {
                self.active_tab_mut().step_lineage_sibling(slot_idx, delta);
            }
            AppCommand::SelectSyntaxNode(node_id) => {
                let tab = self.active_tab_mut();
                if tab
                    .inspect_view
                    .as_ref()
                    .is_none_or(|view| view.tree.get(node_id).is_none())
                {
                    return effects;
                }
                tab.live.following = false;
                tab.selection.selected_node_id = Some(node_id);
                self.push_scroll(ScrollTarget::SyntaxNode(node_id), &mut effects);
            }
            AppCommand::SelectByteOffset(byte_idx) => {
                self.active_tab_mut().select_byte_offset(byte_idx);
                if let Some(node_id) = self.active_tab().selection.selected_node_id {
                    self.push_scroll(ScrollTarget::SyntaxNode(node_id), &mut effects);
                }
            }
            AppCommand::SelectStreamByteOffset(abs_offset) => {
                let eff = self.active_tab_mut().select_stream_byte_offset(abs_offset);
                effects.extend(eff);
                self.reveal_selection(&mut effects);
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
            AppCommand::ExecuteSemanticAction(ViewTarget::SelectLayer(role)) => {
                let tab = self.active_tab_mut();
                tab.selection.preferred_role = role;
                if let Some(slot_idx) = tab
                    .selection
                    .lineage_stack
                    .slots
                    .iter()
                    .position(|s| s.role == role)
                {
                    tab.select_lineage_slot(slot_idx);
                }
            }
            AppCommand::ExecuteSemanticAction(ViewTarget::ApplyFilter(expr_str)) => {
                let tab = self.active_tab_mut();
                tab.filter.filter_preset = FilterPreset::None;
                tab.filter.filter_input = expr_str;
                tab.apply_filter_input();
                self.bump_filter_sync();
            }
            AppCommand::ExecuteSemanticAction(ViewTarget::InspectByteRange(range)) => {
                let tab = self.active_tab_mut();
                tab.inspector_data_mode = InspectorDataMode::ForceHex;
                tab.select_byte_offset(range.start);
                self.push_scroll(ScrollTarget::HexByte(range.start), &mut effects);
            }
            AppCommand::SetFilterInput(text) => {
                let tab = self.active_tab_mut();
                tab.filter.filter_preset = FilterPreset::None;
                tab.filter.filter_input = text;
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
                tab.filter.quick_filter.only_keyframes = !tab.filter.quick_filter.only_keyframes;
                tab.recompute_visible_frames();
            }
            AppCommand::ToggleQuickErrors => {
                let tab = self.active_tab_mut();
                tab.filter.quick_filter.only_errors = !tab.filter.quick_filter.only_errors;
                tab.recompute_visible_frames();
            }
            AppCommand::ToggleQuickVideo => {
                let tab = self.active_tab_mut();
                tab.filter.quick_filter.only_video = !tab.filter.quick_filter.only_video;
                tab.recompute_visible_frames();
            }
            AppCommand::ToggleQuickAudio => {
                let tab = self.active_tab_mut();
                tab.filter.quick_filter.only_audio = !tab.filter.quick_filter.only_audio;
                tab.recompute_visible_frames();
            }
            AppCommand::ClearFilter => {
                let tab = self.active_tab_mut();
                tab.filter.hidden_tracks.clear();
                tab.filter.quick_filter = Default::default();
                tab.filter.filter_preset = FilterPreset::None;
                tab.filter.filter_input.clear();
                tab.filter.compiled_expr = None;
                tab.filter.filter_error = None;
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
                let task_id = self.alloc_task_id(PendingTask::Export(sid));
                effects.push(AppEffect::ExportSlice {
                    task_id,
                    session_id: sid,
                });
            }
            AppCommand::RequestExportReport => {
                let sid = self.active_tab().id;
                let task_id = self.alloc_task_id(PendingTask::Export(sid));
                effects.push(AppEffect::ExportReport {
                    task_id,
                    session_id: sid,
                });
            }
        }
        // Filtering and changing lanes move rows without changing the selection. Keep the
        // original selection in view without resyncing the comparison tab or recording history.
        if active == self.active_tab && before != self.tab_by_id(active).map(layout) {
            self.scroll_to_selection(&mut effects);
        }
        effects
    }

    pub fn apply_event(&mut self, event: AppEvent) -> Vec<AppEffect> {
        let mut effects = Vec::new();
        let final_snapshot = matches!(event, AppEvent::LiveEnded { .. });
        match event {
            AppEvent::FrameDecoded(summary) => {
                if let Some(tab) = self.tab_by_id_mut(summary.session_id) {
                    tab.apply_decode_summary(summary);
                }
            }
            AppEvent::FilesOpened {
                task_id,
                sessions,
                errors,
            } => {
                if self.pending.get(&task_id) != Some(&PendingTask::OpenFiles) {
                    return effects;
                }
                self.pending.remove(&task_id);
                let mut last_id = None;
                for (title, path, session) in sessions {
                    let sid = self.alloc_session_id();
                    let (tab, init) = SessionState::from_prepared(sid, title, path, false, session);
                    self.tabs.push(tab);
                    effects.extend(init);
                    last_id = Some(sid);
                }
                // A slow earlier request may add tabs, but must never take focus from
                // a more recent open or an explicit switch.
                if self.latest_open == Some(task_id) {
                    self.latest_open = None;
                    if let Some(sid) = last_id {
                        self.switch_to(sid, &mut effects);
                    }
                    self.status_message = (!errors.is_empty()).then(|| (errors.join(" | "), true));
                }
            }
            AppEvent::LiveSessionStarted {
                task_id,
                title,
                session,
            } => {
                let Some(sid) = self.pending_live_session(task_id) else {
                    return effects;
                };
                self.pending.remove(&task_id);
                let (tab, init) =
                    SessionState::from_prepared(sid, title.clone(), None, true, session);
                self.tabs.push(tab);
                if self.latest_open == Some(task_id) {
                    self.latest_open = None;
                    self.switch_to(sid, &mut effects);
                    self.live_bar_open = false;
                    self.set_status(format!("Started live capture: {title}"), false);
                }
                effects.extend(init);
            }
            AppEvent::LiveSnapshot {
                session_id,
                session,
            }
            | AppEvent::LiveEnded {
                session_id,
                session,
            } => {
                let active = self.active_tab == session_id;
                let linked = self.secondary_tab == Some(session_id)
                    && self.sync_link.locked
                    && self.sync_link.mode != SyncMode::Off;
                if let Some(tab) = self.tab_by_id_mut(session_id) {
                    let before = (tab.selection.anchor, tab.selection.selected_frame);
                    let revision = tab.session.revision;
                    effects.extend(tab.apply_live_snapshot(session, final_snapshot, linked));
                    if active && (tab.selection.anchor, tab.selection.selected_frame) != before {
                        self.reveal_selection(&mut effects);
                    } else if linked && tab.session.revision != revision {
                        self.sync_secondary_if_linked(&mut effects);
                    }
                }
            }
            AppEvent::LiveCaptureError { task_id, message } => {
                if self.pending_live_session(task_id).is_some() {
                    self.pending.remove(&task_id);
                    if self.latest_open == Some(task_id) {
                        self.latest_open = None;
                        self.set_status(message, true);
                    }
                }
            }
            AppEvent::ExportFinished {
                task_id,
                message,
                is_error,
            } => {
                if let Some(&PendingTask::Export(sid)) = self.pending.get(&task_id) {
                    self.pending.remove(&task_id);
                    if sid == self.active_tab {
                        self.set_status(message, is_error);
                    }
                }
            }
        }
        effects
    }
}
