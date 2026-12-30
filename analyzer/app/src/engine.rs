use std::{collections::HashMap, path::PathBuf};

use analyzer_core::{AnalysisSession, EntityAnchor};
use rust_i18n::t;

use crate::{
    TransportView, ViewTarget,
    command::{AppCommand, AppEffect, AppEvent},
    messages::Notice,
    session_state::{PreparedSession, SessionState},
    types::{
        FilterPreset, OverlayState, ScrollRequest, ScrollTarget, SessionId, SyncLink, SyncMode,
        TaskId,
    },
};

#[derive(PartialEq, Eq)]
enum PendingTask {
    OpenFiles {
        paths: Vec<PathBuf>,
        preview: Option<SessionId>,
    },
    StartLive {
        session_id: SessionId,
        strip_transport: bool,
    },
    Export(SessionId),
}

mod comparison;
mod files;
pub use comparison::ComparisonMatch;
use comparison::SwappedPair;

/// Pure UI-agnostic multi-session workspace state machine (`Sans-I/O`).
///
/// GPUI and headless tests mutate state exclusively through
/// [`Self::reduce`] and [`Self::apply_event`], and execute the returned [`AppEffect`]s.
pub struct WorkspaceEngine {
    pub tabs: Vec<SessionState>,
    pub active_tab: SessionId,
    pub secondary_tab: Option<SessionId>,
    pub sync_link: SyncLink,
    swapped: Option<SwappedPair>,
    pub live_bar_open: bool,
    pub editing_input: bool,
    pub overlay: OverlayState,
    pub status_message: Option<(Notice, bool)>,
    pub filter_sync_rev: u64,
    pub scroll_seq: u64,
    playback: analyzer_playback::Playback,
    next_session_id: u64,
    next_task_id: u64,
    pending: HashMap<TaskId, PendingTask>,
    latest_open: Option<TaskId>,
    retry_paths: Vec<PathBuf>,
}

impl WorkspaceEngine {
    pub fn new(
        initial_sessions: Vec<(String, Option<PathBuf>, AnalysisSession)>,
    ) -> (Self, Vec<AppEffect>) {
        let sessions = initial_sessions
            .into_iter()
            .map(|(name, path, session)| (name, path, PreparedSession::new(session)))
            .collect();
        Self::from_prepared(sessions)
    }

    pub fn from_prepared(
        initial_sessions: Vec<(String, Option<PathBuf>, PreparedSession)>,
    ) -> (Self, Vec<AppEffect>) {
        let mut engine = Self {
            tabs: Vec::with_capacity(initial_sessions.len().max(1)),
            active_tab: SessionId(if initial_sessions.is_empty() { 0 } else { 1 }),
            secondary_tab: None,
            sync_link: SyncLink::default(),
            swapped: None,
            live_bar_open: false,
            editing_input: false,
            overlay: OverlayState::None,
            status_message: None,
            filter_sync_rev: 1,
            scroll_seq: 0,
            playback: Default::default(),
            next_session_id: 1,
            next_task_id: 1,
            pending: HashMap::new(),
            latest_open: None,
            retry_paths: vec![],
        };

        let mut effects = Vec::new();
        for (title, path, session) in initial_sessions {
            let sid = engine.alloc_session_id();
            let (tab, init_effects) = SessionState::from_prepared(sid, title, path, false, session);
            engine.push_tab(tab);
            effects.extend(init_effects);
        }
        (engine, effects)
    }

    /// One installed set supplies contextual readers and preview availability.
    /// Parser-only hosts keep the ordinary tree and track metadata available.
    pub fn with_playback(mut self, playback: analyzer_playback::Playback) -> Self {
        self.playback = playback;
        for tab in &mut self.tabs {
            tab.playback = playback;
            tab.refresh_stage_data();
        }
        self
    }

    fn push_tab(&mut self, mut tab: SessionState) {
        tab.playback = self.playback;
        tab.refresh_stage_data();
        self.tabs.push(tab);
    }

    fn alloc_session_id(&mut self) -> SessionId {
        let id = SessionId(self.next_session_id);
        self.next_session_id += 1;
        id
    }

    #[inline]
    fn alloc_task_id(&mut self, task: PendingTask) -> TaskId {
        let id = TaskId(self.next_task_id);
        self.next_task_id += 1;
        if let PendingTask::Export(sid) = task {
            if let Some(tab) = self.tab_by_id_mut(sid) {
                tab.export_status = None;
            }
            // Only the newest export for a session owns its completion message.
            self.pending.retain(|_, pending| *pending != task);
        }
        self.pending.insert(id, task);
        id
    }

    /// Reserve the active tab's export before opening a platform save dialog.
    /// Frontend-owned snapshots (e.g. selected PCM) share the same task lifetime.
    pub fn begin_export(&mut self) -> TaskId {
        self.alloc_task_id(PendingTask::Export(self.active_tab))
    }

    /// A platform save panel can outlive the tab or a newer export.
    pub fn pending_export_session(&self, task_id: TaskId) -> Option<SessionId> {
        match self.pending.get(&task_id) {
            Some(PendingTask::Export(sid)) => Some(*sid),
            _ => None,
        }
    }

    /// A capture owns its destination even if another tab receives focus before startup.
    pub fn pending_live_session(&self, task_id: TaskId) -> Option<SessionId> {
        match self.pending.get(&task_id) {
            Some(PendingTask::StartLive { session_id, .. }) => Some(*session_id),
            _ => None,
        }
    }

    pub fn live_start_pending(&self) -> bool {
        self.pending
            .values()
            .any(|job| matches!(job, PendingTask::StartLive { .. }))
    }

    #[inline]
    pub fn try_active_tab(&self) -> Option<&SessionState> {
        self.tab_by_id(self.active_tab)
    }

    /// Only mounted analysis views can assume a source. Window observers
    /// and asynchronous callbacks must allow the empty source picker.
    #[inline]
    pub fn active_tab(&self) -> &SessionState {
        self.try_active_tab().expect("active session must exist")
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

    pub fn set_status(&mut self, msg: impl Into<Notice>, is_error: bool) {
        self.retry_paths.clear();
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
        if let Some(fid) = tab.inspected_frame().filter(|id| tab.frame_visible(*id)) {
            self.push_scroll(ScrollTarget::TimelineFrame(fid), effects);
        } else if let Some(pid) = tab.inspected_packet()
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

    fn switch_to(&mut self, sid: SessionId, effects: &mut Vec<AppEffect>) {
        if self.active_tab == sid || self.tab_by_id(sid).is_none() {
            return;
        }
        self.swapped = self.swapped_pair(sid);
        if self.secondary_tab == Some(sid) {
            self.secondary_tab = self.tab_by_id(self.active_tab).map(|tab| tab.id);
        }
        let still_linked = self.linked_secondary() == Some(self.active_tab);
        if let Some(previous) = self.tab_by_id_mut(self.active_tab) {
            previous.cancel_unit_request();
            effects.extend(previous.release_comparison(still_linked));
        }
        self.active_tab = sid;
        if self.swapped.is_some() {
            self.active_tab_mut().live.hold_comparison();
        }
        self.bump_filter_sync();
        effects.extend(self.active_tab_mut().request_selected_decode());
        self.reveal_selection(effects);
    }

    fn close_tab(&mut self, sid: SessionId, effects: &mut Vec<AppEffect>) {
        let Some(index) = self.tabs.iter().position(|tab| tab.id == sid) else {
            return;
        };
        let removed = self.tabs.remove(index);
        if let Some(task) = removed.coverage.and_then(|c| c.task) {
            self.pending.remove(&task);
            if self.latest_open == Some(task) {
                self.latest_open = None;
            }
            effects.push(AppEffect::CancelOpen(task));
        }
        if removed.live.is_live {
            effects.push(AppEffect::StopLiveCapture { session_id: sid });
        }
        self.pending
            .retain(|_, job| *job != PendingTask::Export(sid));
        if self.secondary_tab == Some(sid) || self.active_tab == sid {
            self.swapped = None;
            self.secondary_tab = None;
            self.sync_link = SyncLink::default();
        }
        if self.tabs.is_empty() {
            // IDs start at one. Do not reuse the closed ID, including for
            // callbacks from a worker which still has a snapshot in flight.
            self.active_tab = SessionId(0);
            self.live_bar_open = false;
            self.editing_input = false;
            self.overlay = OverlayState::None;
            if self.retry_paths.is_empty() {
                self.status_message = None;
            }
            self.bump_filter_sync();
        } else if self.active_tab == sid {
            self.latest_open = None;
            let next = self.tabs[index.min(self.tabs.len() - 1)].id;
            self.switch_to(next, effects);
        }
    }

    pub fn reduce(&mut self, cmd: AppCommand) -> Vec<AppEffect> {
        let mut effects = Vec::new();
        // A shortcut queued before the last tab closed can still be delivered.
        if self.tabs.is_empty()
            && !matches!(
                cmd,
                AppCommand::OpenPaths(_)
                    | AppCommand::RetryOpenFiles
                    | AppCommand::OpenExample
                    | AppCommand::CancelOpen(_)
                    | AppCommand::RequestOpenFileDialog
                    | AppCommand::ToggleLiveBar
                    | AppCommand::StartLiveCapture { .. }
                    | AppCommand::SetEditingInput(_)
                    | AppCommand::ClearStatus
            )
        {
            return effects;
        }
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
        let comparison = self
            .linked_secondary()
            .map(|secondary| (self.active_tab().into(), secondary));
        match cmd {
            AppCommand::SwitchTab(sid) => {
                if self.tab_by_id(sid).is_some() {
                    self.latest_open = None;
                    self.switch_to(sid, &mut effects);
                }
            }
            AppCommand::SwapComparison(id) if self.secondary_tab == Some(id) => {
                self.latest_open = None;
                let view = self.active_tab().analysis_view;
                self.switch_to(id, &mut effects);
                let current = self.active_tab_mut();
                let target = if view == crate::AnalysisView::Timing {
                    view
                } else {
                    current.comparison_view()
                };
                effects.extend(current.set_analysis_view(target));
            }
            AppCommand::SwapComparison(_) => {}
            AppCommand::CloseTab(sid) => self.close_tab(sid, &mut effects),
            AppCommand::OpenPaths(paths) => {
                if !paths.is_empty() {
                    effects.push(self.open_files(paths));
                }
            }
            AppCommand::RetryOpenFiles => {
                if !self.retry_paths.is_empty() {
                    let paths = std::mem::take(&mut self.retry_paths);
                    effects.push(self.open_files(paths));
                }
            }
            AppCommand::OpenExample => effects.push(self.open_files(Vec::new())),
            AppCommand::CancelOpen(task_id) => self.cancel_file_open(task_id, &mut effects),
            AppCommand::RequestOpenFileDialog => effects.push(AppEffect::OpenFileDialog),
            AppCommand::ToggleLiveBar => {
                self.live_bar_open = !self.live_bar_open;
            }
            AppCommand::StartLiveCapture {
                url,
                protocol,
                strip_transport,
            } => {
                let trimmed = url.trim().to_owned();
                if trimmed.is_empty() {
                    self.set_status(
                        Notice::new(|locale| t!("prompt_url", locale = locale)),
                        true,
                    );
                } else {
                    let sid = self.alloc_session_id();
                    self.clear_status();
                    let task_id = self.alloc_task_id(PendingTask::StartLive {
                        session_id: sid,
                        strip_transport,
                    });
                    self.latest_open = Some(task_id);
                    effects.push(AppEffect::StartLiveCapture {
                        task_id,
                        url: trimmed,
                        protocol,
                        strip_transport,
                    });
                }
            }
            AppCommand::SetStripTransport(enabled) => {
                effects.extend(self.active_tab_mut().set_strip_transport(enabled));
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
                        self.scroll_to_selection(&mut effects);
                    }
                }
            }
            AppCommand::StopLiveCapture => {
                let tab = self.active_tab_mut();
                if tab.live.is_live {
                    tab.live.stop();
                    let sid = tab.id;
                    self.clear_status();
                    effects.push(AppEffect::StopLiveCapture { session_id: sid });
                }
            }
            AppCommand::SetEditingInput(editing) => {
                self.editing_input = editing;
            }
            AppCommand::SetAnalysisView(view) => {
                if self.active_tab().analysis_view != view && self.active_tab().view_available(view)
                {
                    effects.extend(self.active_tab_mut().set_analysis_view(view));
                    self.scroll_to_selection(&mut effects);
                }
            }
            AppCommand::SelectMediaTrack(id) => {
                let tab = self.active_tab_mut();
                let view = tab.analysis_view;
                if let Some(kind) = view.track_kind()
                    && tab.session.track(id).is_some_and(|t| t.kind == kind)
                    && let Some((anchor, analysis)) = tab.media_track_target(id)
                {
                    if tab.filter.hidden_tracks.remove(&id) {
                        tab.recompute_visible_frames();
                    }
                    if tab.media_track(kind) != Some(id) || tab.media_gap() {
                        effects.extend(match analysis {
                            Some(key) => tab.locate(crate::Location::Video(key)),
                            None => tab.open_in_view(view, anchor),
                        });
                    }
                }
            }
            AppCommand::OpenInView { view, anchor } => {
                effects.extend(self.active_tab_mut().open_in_view(view, anchor));
                self.scroll_to_selection(&mut effects);
            }
            AppCommand::RevealUnitSource(origin) => {
                effects.extend(self.active_tab_mut().reveal_unit_source(origin));
                self.scroll_to_selection(&mut effects);
            }
            AppCommand::RevealAudioSource(origin) => {
                effects.extend(self.active_tab_mut().reveal_audio_source(origin));
                self.scroll_to_selection(&mut effects);
            }
            AppCommand::Locate(location) => {
                effects.extend(self.active_tab_mut().locate(location));
                if !effects
                    .iter()
                    .any(|e| matches!(e, AppEffect::IndexTime { .. }))
                {
                    self.scroll_to_selection(&mut effects);
                }
            }
            AppCommand::DismissTimeRequest => {
                let tab = self.active_tab_mut();
                tab.requested_time = None;
                if let Some(task_id) = tab.coverage.and_then(|c| c.task) {
                    effects.push(AppEffect::IndexTime {
                        task_id,
                        target: None,
                    });
                }
            }
            AppCommand::TogglePositionMark => self.active_tab_mut().toggle_position_mark(),
            AppCommand::NextPositionMark => {
                effects.extend(self.active_tab_mut().next_position_mark());
                self.scroll_to_selection(&mut effects);
            }
            AppCommand::RecallPositionMark { session, position } => {
                if session == self.active_tab
                    && let Some(next) = self.active_tab_mut().recall_mark(&position)
                {
                    effects.extend(next);
                    self.scroll_to_selection(&mut effects);
                }
            }
            AppCommand::BrowseRecords(list) => {
                let tab = self.active_tab_mut();
                if tab.can_browse(list) {
                    if list == crate::ListViewTab::Transport {
                        effects.extend(tab.set_strip_transport(false));
                    }
                    effects.extend(tab.set_analysis_view(crate::AnalysisView::Timing));
                    tab.list_tab = list;
                    if before == Some(layout(tab)) {
                        self.scroll_to_selection(&mut effects);
                    }
                }
            }
            AppCommand::SetListTab(list_tab) => {
                if list_tab != crate::ListViewTab::Transport
                    || self.active_tab().transport_view == TransportView::Full
                {
                    self.active_tab_mut().list_tab = list_tab;
                }
            }
            AppCommand::SetInspectorTab(inspector_tab) => {
                self.active_tab_mut().inspector_tab = inspector_tab;
            }
            AppCommand::SetAudioScope(scope) => self.active_tab_mut().audio_focus.scope = scope,
            AppCommand::SetAudioPlot(plot) => self.active_tab_mut().audio_focus.plot = plot,
            AppCommand::SetAudioWindow(seconds) => {
                if matches!(seconds, 1 | 5 | 10 | 30) {
                    self.active_tab_mut().audio_focus.seconds = seconds;
                }
            }
            AppCommand::SetAudioSample(sample) => {
                let tab = self.active_tab_mut();
                if matches!(tab.stage_data, crate::StageDataKind::Audio { .. }) {
                    tab.audio_focus.sample = sample;
                }
            }
            AppCommand::SetAudioCursor { channel, sample } => {
                let tab = self.active_tab_mut();
                if matches!(tab.stage_data, crate::StageDataKind::Audio { .. }) {
                    tab.audio_focus.channel = channel;
                    tab.audio_focus.sample = sample;
                }
            }
            AppCommand::SetSpectrumBin(bin) => {
                let tab = self.active_tab_mut();
                if matches!(tab.stage_data, crate::StageDataKind::Audio { .. }) {
                    tab.audio_focus.bin = bin;
                }
            }
            AppCommand::SetVideoComparison(comparison) => {
                if self.secondary_tab.is_none() {
                    let tab = self.active_tab_mut();
                    if comparison.is_none_or(|mode| match mode {
                        crate::VideoComparison::Pinned(pin) => tab.current_video_pin() == Some(pin),
                        crate::VideoComparison::Reference(_) => {
                            tab.comparison_target(mode).is_some()
                        }
                    }) {
                        tab.video_focus.comparison = comparison;
                    }
                }
            }
            AppCommand::SwapPinnedFrame { from, pinned } => {
                let mode = crate::VideoComparison::Pinned(pinned);
                let unpaired = self.secondary_tab.is_none();
                let tab = self.active_tab_mut();
                if unpaired
                    && from != pinned
                    && tab.current_video_pin() == Some(from)
                    && tab.video_focus.comparison == Some(mode)
                    && tab.comparison_target(mode) == Some(pinned)
                {
                    if pinned.selection == analyzer_playback::VideoSelection::Default {
                        effects.extend(
                            tab.select_anchor(
                                analyzer_core::EntityAnchor::Frame(pinned.frame),
                                true,
                            ),
                        );
                    } else if let Some(key) = pinned.analysis_key(&tab.session) {
                        effects.extend(tab.select_analysis(key, true));
                    }
                    if tab.current_video_pin() == Some(pinned) {
                        tab.video_focus.comparison = Some(crate::VideoComparison::Pinned(from));
                        self.scroll_to_selection(&mut effects);
                    }
                }
            }
            AppCommand::SetReferenceScope(scope) => {
                self.active_tab_mut().video_focus.graph = scope;
            }
            AppCommand::FollowReference { from, slot, sample } => {
                let tab = self.active_tab_mut();
                if tab.video_producer() == Some(from)
                    && tab.video_focus.comparison == Some(crate::VideoComparison::Reference(slot))
                    && let Some(target) =
                        tab.comparison_target(crate::VideoComparison::Reference(slot))
                    && target.frame != from
                {
                    if let Some(key) = target.analysis_key(&tab.session) {
                        effects.extend(tab.locate(crate::Location::Video(key)));
                    } else if target.selection == analyzer_playback::VideoSelection::Default {
                        effects.extend(tab.open_in_view(
                            crate::AnalysisView::Video,
                            analyzer_core::EntityAnchor::Frame(target.frame),
                        ));
                    }
                    if tab.video_producer() == Some(target.frame) {
                        tab.video_focus.probe = sample;
                        tab.video_focus.comparison = None;
                        self.scroll_to_selection(&mut effects);
                    }
                }
            }
            AppCommand::SelectTimingField { frame, field } => {
                effects.extend(self.active_tab_mut().select_timing_field(frame, field));
                self.scroll_to_selection(&mut effects);
            }
            AppCommand::ToggleRecordMap => {
                let tab = self.active_tab_mut();
                tab.record_map_open = !tab.record_map_open;
            }
            AppCommand::SetTimingMode(mode) => self.active_tab_mut().timing_mode = mode,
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
                self.swapped = None;
                if sync_link.mode != SyncMode::Off && self.secondary_tab.is_none() {
                    self.secondary_tab = self
                        .tabs
                        .iter()
                        .find(|tab| tab.id != self.active_tab)
                        .map(|tab| tab.id);
                }
                self.sync_link = if self.secondary_tab.is_some() && sync_link.mode != SyncMode::Off
                {
                    sync_link
                } else {
                    SyncLink::default()
                };
                self.sync_secondary_if_linked(&mut effects);
            }
            AppCommand::SetSecondaryTab(sec) => {
                self.swapped = None;
                self.secondary_tab =
                    sec.filter(|&sid| sid != self.active_tab && self.tab_by_id(sid).is_some());
                if self.secondary_tab.is_none() {
                    self.sync_link = SyncLink::default();
                }
                self.sync_secondary_if_linked(&mut effects);
            }
            AppCommand::SetOverlay(overlay) => {
                self.overlay = overlay;
            }
            AppCommand::ClearStatus => {
                let has_status = self.status_message.is_some();
                self.clear_status();
                if !has_status && !self.tabs.is_empty() {
                    self.active_tab_mut().export_status = None;
                }
            }
            AppCommand::SelectAnalysis(key) => {
                if self.active_tab().session.resolve_analysis(key).is_some() {
                    effects.extend(self.active_tab_mut().select_analysis(key, true));
                    self.scroll_to_selection(&mut effects);
                }
            }
            AppCommand::SelectAnchor(anchor)
            | AppCommand::ExecuteSemanticAction(ViewTarget::SelectAnchor(anchor)) => {
                effects.extend(self.active_tab_mut().select_anchor(anchor, true));
                self.scroll_to_selection(&mut effects);
            }
            AppCommand::SelectPacketFrame { packet, frame } => {
                effects.extend(
                    self.active_tab_mut()
                        .select_packet_frame(packet, frame, true),
                );
                self.scroll_to_selection(&mut effects);
            }
            AppCommand::StepFrame(delta) => {
                effects.extend(self.active_tab_mut().step_frame(delta));
                self.scroll_to_selection(&mut effects);
            }
            AppCommand::StepKeyframe { forward } => {
                effects.extend(self.active_tab_mut().step_keyframe(forward));
                self.scroll_to_selection(&mut effects);
            }
            AppCommand::StepProblem { forward } => {
                effects.extend(self.active_tab_mut().step_problem(forward));
                self.scroll_to_selection(&mut effects);
            }
            AppCommand::OpenProblemGroup { key, issue } => {
                let tab = self.active_tab_mut();
                let target = {
                    let group = tab
                        .session
                        .diagnostic_groups()
                        .iter()
                        .find(|group| group.key() == key);
                    if group.is_some() {
                        tab.problem_group_filter = Some(key);
                        issue.or_else(|| group.map(|g| g.worst_issue_id))
                    } else {
                        tab.problem_group_filter = None;
                        issue
                    }
                };
                if let Some(id) = target {
                    effects.extend(tab.open_in_view(
                        crate::AnalysisView::Bitstream,
                        analyzer_core::EntityAnchor::Issue(id),
                    ));
                    self.scroll_to_selection(&mut effects);
                } else {
                    effects.extend(tab.set_analysis_view(crate::AnalysisView::Bitstream));
                    tab.inspector_tab = crate::InspectorTab::Problems;
                }
            }
            AppCommand::ClearProblemGroupFilter => {
                self.active_tab_mut().problem_group_filter = None;
            }
            AppCommand::StepFilterMatch { forward } => {
                effects.extend(self.active_tab_mut().step_filter_match(forward));
                self.scroll_to_selection(&mut effects);
            }
            AppCommand::NavigateBack => {
                effects.extend(self.active_tab_mut().navigate_back());
                self.scroll_to_selection(&mut effects);
            }
            AppCommand::NavigateForward => {
                effects.extend(self.active_tab_mut().navigate_forward());
                self.scroll_to_selection(&mut effects);
            }
            AppCommand::ClearSelection => {
                if !matches!(self.overlay, OverlayState::None) {
                    self.overlay = OverlayState::None;
                } else if self.live_bar_open {
                    self.live_bar_open = false;
                } else {
                    self.active_tab_mut().selection.clear_field();
                }
            }
            AppCommand::SelectLineageSlot(slot_idx) => {
                self.active_tab_mut().select_lineage_slot(slot_idx);
            }
            AppCommand::StepLineageSibling { slot_idx, delta } => {
                self.active_tab_mut().step_lineage_sibling(slot_idx, delta);
            }
            AppCommand::SelectSyntaxNode(id) => {
                if let Some(id) = self.active_tab_mut().select_syntax_node(id) {
                    self.active_tab_mut().ensure_field_visible();
                    self.push_scroll(ScrollTarget::SyntaxNode(id), &mut effects);
                }
            }
            AppCommand::TraceDecodeTime(frame) => {
                effects.extend(self.active_tab_mut().trace_decode_time(frame));
                self.scroll_to_selection(&mut effects);
            }
            AppCommand::TraceFrame { frame, http } => {
                effects.extend(self.active_tab_mut().trace_frame(frame, http));
                self.scroll_to_selection(&mut effects);
            }
            AppCommand::FoldSyntaxRoots => {
                self.active_tab_mut().fold_syntax_roots();
            }
            AppCommand::ToggleSyntaxSource => {
                let tab = self.active_tab_mut();
                tab.source_folded = !tab.source_folded;
            }
            AppCommand::ToggleSyntaxRecord => {
                let tab = self.active_tab_mut();
                tab.record_folded = !tab.record_folded;
            }
            AppCommand::RevealSyntaxField => {
                self.active_tab_mut().reveal_field();
                self.scroll_to_selection(&mut effects);
            }
            AppCommand::SetSyntaxScope(scope) => {
                self.active_tab_mut().syntax_scope = scope;
                self.scroll_to_selection(&mut effects);
            }
            AppCommand::LeavePacket => self.active_tab_mut().leave_packet(),
            AppCommand::OpenSyntaxAttachment { node, index } => {
                if self.active_tab_mut().open_syntax_attachment(node, index) {
                    self.scroll_to_selection(&mut effects);
                }
            }
            AppCommand::LeaveSyntaxAttachment => {
                if self.active_tab_mut().leave_syntax_attachment() {
                    self.scroll_to_selection(&mut effects);
                }
            }
            AppCommand::ExpandSyntaxNode(id) => {
                if self.active_tab_mut().expand_syntax_node(id) {
                    self.scroll_to_selection(&mut effects);
                }
            }
            AppCommand::MoveWithinTree { expand } => {
                if let Some(id) = self.active_tab_mut().move_within_tree(expand) {
                    self.push_scroll(ScrollTarget::SyntaxNode(id), &mut effects);
                }
            }
            AppCommand::StepSyntaxNode { forward } => {
                if let Some(id) = self.active_tab_mut().step_syntax_node(forward) {
                    self.push_scroll(ScrollTarget::SyntaxNode(id), &mut effects);
                }
            }
            AppCommand::SelectBit(pos) => {
                if let Some(id) = self.active_tab_mut().select_bit(pos) {
                    self.active_tab_mut().ensure_field_visible();
                    self.push_scroll(ScrollTarget::SyntaxNode(id), &mut effects);
                }
            }
            AppCommand::SelectByteOffset(byte_idx) => {
                if let Some(node_id) = self.active_tab_mut().select_byte_offset(byte_idx) {
                    self.active_tab_mut().ensure_field_visible();
                    self.push_scroll(ScrollTarget::SyntaxNode(node_id), &mut effects);
                }
            }
            AppCommand::SetByteDomain(domain) => {
                let tab = self.active_tab_mut();
                if let Some(view) = &tab.inspect_view {
                    let projection = tab.byte_projection(view);
                    if projection.alternative == Some(domain) || projection.domain == domain {
                        tab.byte_domain = Some(domain);
                        tab.inspector_data_mode = crate::InspectorDataMode::ForceHex;
                        self.scroll_to_selection(&mut effects);
                    }
                }
            }
            AppCommand::SelectDisplayByte(offset) => {
                effects.extend(self.active_tab_mut().select_display_byte(offset));
                self.active_tab_mut().ensure_field_visible();
                self.active_tab_mut().inspector_data_mode = crate::InspectorDataMode::ForceHex;
                self.scroll_to_selection(&mut effects);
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
            AppCommand::ToggleExpandedTransport(id) => {
                let tab = self.active_tab_mut();
                if tab.transport_view == TransportView::Full {
                    tab.expanded_transport = (tab.expanded_transport != Some(id)).then_some(id);
                }
            }
            AppCommand::RevealTransportPackets(id) => {
                let tab = self.active_tab_mut();
                if tab.transport_view == TransportView::Full
                    && tab.session.transport_packet_ranges(id).next().is_some()
                {
                    if tab.selection.anchor != EntityAnchor::Transport(id) {
                        effects.extend(tab.select_anchor(EntityAnchor::Transport(id), true));
                    }
                    tab.list_tab = crate::ListViewTab::Transport;
                    tab.expanded_transport = Some(id);
                    tab.inspector_tab = crate::InspectorTab::SyntaxHex;
                    tab.reveal_transport_payload();
                    self.push_scroll(ScrollTarget::ListRow(id.0 as usize), &mut effects);
                }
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
                let start = range.start;
                if self.active_tab_mut().inspect_byte_range(range).is_some() {
                    self.active_tab_mut().ensure_field_visible();
                    self.push_scroll(ScrollTarget::HexByte(start), &mut effects);
                }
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
            AppCommand::FilterToTrack(only) => {
                let tab = self.active_tab_mut();
                if only.is_none_or(|id| tab.session.track(id).is_some()) {
                    tab.filter.hidden_tracks = tab
                        .session
                        .tracks
                        .iter()
                        .filter(|t| only.is_some_and(|id| t.id != id))
                        .map(|t| t.id)
                        .collect();
                    tab.recompute_visible_frames();
                    if let Some(id) = only
                        && let Some(frame) = tab.filtered_track_target(id)
                    {
                        effects.extend(tab.select_anchor(EntityAnchor::Frame(frame), true));
                        self.scroll_to_selection(&mut effects);
                    }
                }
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
            AppCommand::SetFrameRange(range) => self.active_tab_mut().set_frame_range(range),
            AppCommand::SelectTimeRange(from, to) => {
                self.active_tab_mut().select_time_range(from, to)
            }
            AppCommand::ClearRange => {
                self.active_tab_mut().clear_range();
            }
            AppCommand::RequestExportSlice => {
                let sid = self.active_tab().id;
                let task_id = self.begin_export();
                effects.push(AppEffect::ExportSlice {
                    task_id,
                    session_id: sid,
                });
            }
            AppCommand::RequestExportReport => {
                let sid = self.active_tab().id;
                let task_id = self.begin_export();
                effects.push(AppEffect::ExportReport {
                    task_id,
                    session_id: sid,
                });
            }
        }
        if let Some((primary, secondary)) = comparison {
            self.update_comparison(primary, secondary, &mut effects);
        }
        // Filtering and changing lanes move rows without changing the selection. Keep the
        // original selection in view without resyncing the comparison tab or recording history.
        if active == self.active_tab && self.try_active_tab().map(layout) != before {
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
            AppEvent::AudioDecoded {
                session_id,
                frame_id,
                decode_gen,
            } => {
                if let Some(tab) = self.tab_by_id_mut(session_id) {
                    tab.apply_audio_decoded(frame_id, decode_gen);
                }
            }
            AppEvent::FilePrefix {
                task_id,
                title,
                path,
                total_bytes,
                session,
            } => {
                self.publish_file_prefix(task_id, title, path, total_bytes, session, &mut effects);
            }
            AppEvent::FilesOpened {
                task_id,
                sessions,
                errors,
            } => {
                self.finish_file_open(task_id, sessions, errors, &mut effects);
            }
            AppEvent::LiveSessionStarted {
                task_id,
                title,
                session,
            } => {
                let Some(&PendingTask::StartLive {
                    session_id: sid,
                    strip_transport,
                }) = self.pending.get(&task_id)
                else {
                    return effects;
                };
                self.pending.remove(&task_id);
                let (mut tab, init) = SessionState::from_prepared(sid, title, None, true, session);
                if strip_transport {
                    tab.transport_view = TransportView::NotCaptured;
                }
                self.push_tab(tab);
                if self.latest_open == Some(task_id) {
                    self.latest_open = None;
                    self.switch_to(sid, &mut effects);
                    self.live_bar_open = false;
                    self.clear_status();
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
                let linked = self.linked_secondary() == Some(session_id);
                if let Some(tab) = self.tab_by_id_mut(session_id) {
                    let before = (tab.selection.anchor, tab.selection.selected_frame);
                    let revision = tab.session.revision;
                    effects.extend(tab.apply_live_snapshot(session, final_snapshot, linked));
                    if active && (tab.selection.anchor, tab.selection.selected_frame) != before {
                        self.reveal_selection(&mut effects);
                    } else if (active || linked) && tab.session.revision != revision {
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
                if let Some(sid) = self.pending_export_session(task_id) {
                    self.pending.remove(&task_id);
                    if let Some(tab) = self.tab_by_id_mut(sid) {
                        tab.export_status = Some((message, is_error));
                    }
                }
            }
        }
        // A background job may complete first after the last tab closed.
        // Give its content a valid home without superseding a newer open.
        if self.try_active_tab().is_none()
            && let Some(tab) = self.tabs.first()
        {
            self.switch_to(tab.id, &mut effects);
        }
        effects
    }
}
