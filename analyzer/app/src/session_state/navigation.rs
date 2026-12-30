use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use analyzer_core::{
    AnalysisSession, AnalyzerError, EntityAnchor, ExportCapability, ExportRange, FilterExpr,
    FilterMode, FrameId, FrameKind, QuickFilter, TrackId, TrackKind,
};

use super::SessionState;
use crate::{
    AnalysisView, AppEffect, FilterPreset, NavEntry, NavHistory, StageDataKind, TimelineItem,
    TransportView,
};

pub struct NavigationState {
    pub history: NavHistory,
    pub(super) audio_track: Option<TrackId>,
    pub(super) video_track: Option<TrackId>,
    /// User-pinned locations are independent of the export range and field watches.
    positions: Vec<NavEntry>,
    last_position: Option<usize>,
    range: Option<(usize, usize)>,
    pub selected_times: Option<(i64, i64)>,
}

impl Default for NavigationState {
    fn default() -> Self {
        Self {
            history: NavHistory::new(64),
            audio_track: None,
            video_track: None,
            positions: Vec::new(),
            last_position: None,
            range: None,
            selected_times: None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct FilterState {
    pub revision: u64,
    stable_since: u64,
    last_video: Option<FrameId>,
    track_tails: HashMap<TrackId, FrameId>,
    track_rows: HashMap<TrackId, Vec<FrameId>>,
    pub filter_mode: FilterMode,
    pub hidden_tracks: HashSet<TrackId>,
    pub quick_filter: QuickFilter,
    pub filter_preset: FilterPreset,
    pub filter_input: String,
    pub filter_error: Option<Arc<AnalyzerError>>,
    pub compiled_expr: Option<FilterExpr>,
    pub visible_frame_ids: Vec<(FrameId, bool)>,
    pub filter_matches: Vec<FrameId>,
    pub filter_match_cursor: Option<usize>,
}

impl FilterState {
    /// Invalid edits keep the previous rows, but those matches cannot be navigated.
    pub fn has_active_query(&self) -> bool {
        self.filter_error.is_none() && self.compiled_expr.is_some()
    }

    pub(super) fn update_cursor(&mut self, frame: Option<FrameId>) {
        self.filter_match_cursor = frame
            .filter(|_| self.has_active_query())
            .and_then(|id| self.filter_matches.binary_search(&id).ok());
    }

    /// The immediately preceding filter revision, if this update only appended rows.
    pub fn append_base_revision(&self) -> Option<u64> {
        (self.revision != self.stable_since).then_some(self.revision.wrapping_sub(1))
    }

    /// Cached rows from this session remain valid across successive append-only
    /// updates, including those received while its tab was in the background.
    pub fn has_stable_prefix_since(&self, revision: u64) -> bool {
        self.revision.wrapping_sub(revision) <= self.revision.wrapping_sub(self.stable_since)
    }

    /// Copy the active predicate for a worker, never the potentially large result vectors.
    pub(super) fn query_only(&self) -> Self {
        Self {
            hidden_tracks: self.hidden_tracks.clone(),
            quick_filter: self.quick_filter,
            filter_mode: self.filter_mode,
            compiled_expr: self.compiled_expr.clone(),
            ..Self::default()
        }
    }

    pub(crate) fn track_rows(&self, track: TrackId) -> &[FrameId] {
        self.track_rows
            .get(&track)
            .map(Vec::as_slice)
            .unwrap_or_default()
    }

    pub(super) fn fill_rows(&mut self, session: &AnalysisSession, start: usize) {
        for frame in session.frames.range(start..) {
            if self.hidden_tracks.contains(&frame.track_id) {
                continue;
            }
            let matched = self.quick_filter.matches(frame, session)
                && self
                    .compiled_expr
                    .as_ref()
                    .is_none_or(|e| e.matches(frame, session));
            if matched && self.compiled_expr.is_some() {
                self.filter_matches.push(frame.id);
            }
            if self.filter_mode == FilterMode::Highlight || matched {
                self.visible_frame_ids.push((frame.id, matched));
                self.track_rows
                    .entry(frame.track_id)
                    .or_default()
                    .push(frame.id);
                if matches!(frame.kind, FrameKind::VideoKey | FrameKind::VideoDelta) {
                    self.last_video = Some(frame.id);
                }
                if matches!(
                    frame.kind,
                    FrameKind::VideoKey | FrameKind::VideoDelta | FrameKind::Audio
                ) {
                    self.track_tails.insert(frame.track_id, frame.id);
                }
            }
        }
    }

    fn publish(&mut self, selected: Option<FrameId>, append: bool) {
        self.revision = self.revision.wrapping_add(1);
        if !append {
            self.stable_since = self.revision;
        }
        self.update_cursor(selected);
    }

    fn rebuild(&mut self, session: &AnalysisSession, selected: Option<FrameId>) {
        self.visible_frame_ids.clear();
        self.filter_matches.clear();
        self.last_video = None;
        self.track_tails.clear();
        self.track_rows.clear();
        self.fill_rows(session, 0);
        self.publish(selected, false);
    }

    pub(super) fn install(
        &mut self,
        session: &AnalysisSession,
        prepared: Self,
        selected: Option<FrameId>,
    ) {
        if self.filter_mode != prepared.filter_mode
            || self.quick_filter != prepared.quick_filter
            || self.hidden_tracks != prepared.hidden_tracks
            || self.compiled_expr != prepared.compiled_expr
        {
            // The user edited the predicate while a full replacement was being prepared.
            self.rebuild(session, selected);
            return;
        }
        self.visible_frame_ids = prepared.visible_frame_ids;
        self.filter_matches = prepared.filter_matches;
        self.last_video = prepared.last_video;
        self.track_tails = prepared.track_tails;
        self.track_rows = prepared.track_rows;
        self.publish(selected, false);
    }

    pub(super) fn append(
        &mut self,
        session: &AnalysisSession,
        start: usize,
        selected: Option<FrameId>,
    ) {
        self.fill_rows(session, start);
        self.publish(selected, true);
    }

    /// Visible rows are in ascending ingestion order, even with non-monotonic timestamps.
    fn step(&self, selected: Option<FrameId>, delta: isize) -> Option<FrameId> {
        let rows = &self.visible_frame_ids;
        let last = rows.len().checked_sub(1)?;
        if delta == 0 {
            return None;
        }
        let Some(id) = selected else {
            return Some(rows[if delta > 0 { 0 } else { last }].0);
        };
        let idx = match rows.binary_search_by_key(&id, |&(fid, _)| fid) {
            Ok(i) => i.saturating_add_signed(delta),
            Err(i) if delta > 0 => i.saturating_add_signed(delta - 1),
            Err(i) => i.saturating_add_signed(delta),
        };
        Some(rows[idx.min(last)].0)
    }

    pub(super) fn tail(&self) -> Option<FrameId> {
        self.last_video
            .or_else(|| self.visible_frame_ids.last().map(|&(id, _)| id))
    }
}

impl SessionState {
    /// Timeline and list resolve frame visibility against the same filter result.
    pub fn frame_visible(&self, id: FrameId) -> bool {
        if self.filter.visible_frame_ids.len() == self.session.frames.len() {
            // Frame IDs are dense. This fast path also covers the full time
            // plot, where dereferencing every frame would walk the snapshot.
            return (id.0 as usize) < self.session.frames.len();
        }
        self.filter
            .visible_frame_ids
            .binary_search_by_key(&id, |&(fid, _)| fid)
            .is_ok()
    }

    /// Choose one sample for a packet row without mixing a kind match on
    /// one track with a visibility match on another.
    pub(super) fn packet_frame(
        &self,
        packet: analyzer_core::PacketId,
        preferred: Option<FrameId>,
    ) -> Option<FrameId> {
        let packet = self.session.packet(packet)?;
        let matches = |id: FrameId| {
            self.timeline_model
                .frame_items
                .get(id.0 as usize)
                .is_some_and(|item| {
                    self.timeline_type_filter.matches(item.category) && self.frame_visible(id)
                })
        };
        if let Some(id) = preferred
            && self
                .session
                .frame(id)
                .is_some_and(|f| f.packet_ids.contains(&packet.id))
            && matches(id)
        {
            return Some(id);
        }
        packet.all_frame_ids().find(|&f| matches(f))
    }

    pub fn visible_timeline_item<'a>(
        &self,
        item: &'a TimelineItem,
    ) -> Option<std::borrow::Cow<'a, TimelineItem>> {
        use std::borrow::Cow;
        if let EntityAnchor::Packet(id) = item.anchor
            && self
                .session
                .packet(id)
                .is_some_and(|p| !p.extra_frame_ids.is_empty())
        {
            let frame = self.packet_frame(id, None)?;
            if item.frame_id != Some(frame) {
                let f = self.timeline_model.frame_items.get(frame.0 as usize)?;
                return Some(Cow::Owned(TimelineItem {
                    category: f.category,
                    video_group: f.video_group,
                    frame_id: Some(frame),
                    track_id: f.track_id,
                    is_keyframe: f.is_keyframe,
                    is_corrupted: f.is_corrupted,
                    is_error_propagated: f.is_error_propagated,
                    severity: self
                        .session
                        .issues_for_packet(id)
                        .map(|d| d.severity)
                        .chain(f.severity)
                        .min(),
                    delta_pts_us: f.delta_pts_us,
                    ..item.clone()
                }));
            }
        }
        (self.timeline_type_filter.matches(item.category)
            && !item
                .track_id
                .is_some_and(|tid| self.filter.hidden_tracks.contains(&tid))
            && item.frame_id.is_none_or(|fid| self.frame_visible(fid)))
        .then_some(Cow::Borrowed(item))
    }

    pub fn timeline_item_visible(&self, item: &TimelineItem) -> bool {
        self.visible_timeline_item(item).is_some()
    }

    /// Availability is a property of the source, independent of list filters.
    /// Configs alone do not make a track playable.
    pub fn view_available(&self, view: AnalysisView) -> bool {
        view.track_kind().is_none_or(|kind| {
            self.session
                .tracks
                .iter()
                .any(|track| track.kind == kind && self.media_track_available(track.id))
        })
    }

    pub fn media_track_available(&self, id: TrackId) -> bool {
        self.session.nearest_presentation(id, i64::MIN).is_some()
            || self.timeline_model.first_untimed_picture(id).is_some()
    }

    /// An explicit media selection survives visits to other views. A clock
    /// gap belongs to its requested track, even when a sibling has samples.
    pub fn media_track(&self, kind: TrackKind) -> Option<TrackId> {
        let preferred = match kind {
            TrackKind::Video => self.navigation.video_track,
            TrackKind::Audio => self.navigation.audio_track,
            _ => return None,
        };
        let current = match self.selection.anchor {
            EntityAnchor::TrackTime { track, .. } => Some(track),
            _ => self
                .inspected_frame()
                .and_then(|id| self.session.frame(id))
                .map(|f| f.track_id),
        };
        let eligible = |id: TrackId| {
            self.session.track(id).is_some_and(|t| t.kind == kind) && self.media_track_available(id)
        };
        current
            .filter(|&id| eligible(id))
            .or_else(|| preferred.filter(|&id| eligible(id)))
            .or_else(|| {
                self.session
                    .tracks
                    .iter()
                    .map(|t| t.id)
                    .find(|&id| !self.filter.hidden_tracks.contains(&id) && eligible(id))
            })
            .or_else(|| {
                self.session
                    .tracks
                    .iter()
                    .map(|t| t.id)
                    .find(|&id| eligible(id))
            })
    }

    pub(super) fn remember_media_track(&mut self) {
        let Some(kind) = self.analysis_view.track_kind() else {
            return;
        };
        // A single-track view has no choice to remember. Visiting it must
        // not change the identity of a previously bookmarked position.
        if self
            .session
            .tracks
            .iter()
            .filter(|t| t.kind == kind)
            .nth(1)
            .is_none()
        {
            return;
        }
        match self.analysis_view {
            AnalysisView::Audio => self.navigation.audio_track = self.media_track(TrackKind::Audio),
            AnalysisView::Video => self.navigation.video_track = self.media_track(TrackKind::Video),
            _ => {}
        }
    }

    /// Resolve at the same instant only when both tracks share a clock.
    /// Explicitly choosing an unrelated clock opens its first presentation.
    pub(crate) fn media_track_target(
        &self,
        track: TrackId,
    ) -> Option<(EntityAnchor, Option<analyzer_core::AnalysisKey>)> {
        let lanes = &self.timeline_model.presentation;
        if let Some((origin, at)) = self.presentation_position()
            && let Some(lane) = lanes.track(track)
            && (origin == track
                || (!lane.local_clock && !lanes.track(origin).is_some_and(|t| t.local_clock)))
        {
            let Some(point) = lane.covering(at) else {
                return Some((EntityAnchor::TrackTime { track, pts_us: at }, None));
            };
            let (id, key) = point
                .video_step(&self.session)?
                .destination(&self.session)?;
            return Some((EntityAnchor::Frame(id), key));
        }
        let (id, key) = self.first_media_target(track)?;
        Some((EntityAnchor::Frame(id), key))
    }

    fn first_media_target(
        &self,
        track: TrackId,
    ) -> Option<(FrameId, Option<analyzer_core::AnalysisKey>)> {
        if self.session.track(track)?.kind == TrackKind::Video
            && let Some(step) = self.video_steps(track, None).next()
        {
            return step.destination(&self.session);
        }
        let id = self
            .session
            .nearest_presentation(track, i64::MIN)
            .or_else(|| self.timeline_model.first_untimed_picture(track))?;
        Some((id, None))
    }

    pub(super) fn tail_for(&self, view: AnalysisView) -> Option<FrameId> {
        if let Some(kind) = view.track_kind() {
            let id = self.media_track(kind)?;
            self.filter.track_tails.get(&id).copied()
        } else {
            self.filter.tail()
        }
    }

    fn view_frame(
        &self,
        view: AnalysisView,
    ) -> Option<(FrameId, Option<analyzer_core::AnalysisKey>)> {
        let kind = view.track_kind()?;
        if self.live.following {
            return Some((self.tail_for(view)?, None));
        }
        let chosen = self.media_track(kind)?;
        let origin = self
            .aligned_from
            .or_else(|| self.inspected_frame())
            .and_then(|id| self.session.frame(id));
        if let Some(frame) = origin
            && matches!(
                frame.kind,
                FrameKind::VideoKey | FrameKind::VideoDelta | FrameKind::Audio
            )
            && frame.track_id == chosen
        {
            return Some((frame.id, None));
        }
        if let Some((track, pts)) = self.presentation_position() {
            return self.comparable_tracks(track, kind).find_map(|lane| {
                lane.covering(pts)?
                    .video_step(&self.session)?
                    .destination(&self.session)
            });
        }
        // No time is available for matching. An explicit view choice may
        // open the first record without claiming cross-track synchronization.
        self.first_media_target(chosen)
    }

    fn comparable_tracks(
        &self,
        origin: TrackId,
        kind: analyzer_core::TrackKind,
    ) -> impl Iterator<Item = &crate::PresentationTrack> {
        let index = &self.timeline_model.presentation;
        let chosen = self.media_track(kind);
        let local = index.track(origin).is_some_and(|t| t.local_clock);
        index
            .tracks()
            .filter(move |t| Some(t.id) == chosen && (t.id == origin || (!t.local_clock && !local)))
    }

    /// Never present the previous decoded frame as evidence for a known gap.
    pub fn media_gap(&self) -> bool {
        match self.analysis_view {
            AnalysisView::Video => !matches!(self.stage_data, StageDataKind::Video { .. }),
            AnalysisView::Audio => !matches!(self.stage_data, StageDataKind::Audio { .. }),
            _ => false,
        }
    }

    /// Neighbors are offered as explicit destinations, never selected on a gap.
    pub fn gap_neighbors(&self) -> [Option<FrameId>; 2] {
        self.gap_points().map(|point| point.map(|p| p.id))
    }

    pub fn gap_points(&self) -> [Option<crate::PresentationPoint>; 2] {
        let (Some(kind), Some((track, pts))) = (
            self.analysis_view.track_kind(),
            self.presentation_position(),
        ) else {
            return [None; 2];
        };
        let track_only = matches!(self.selection.anchor, EntityAnchor::TrackTime { .. })
            && self.session.track(track).is_some_and(|t| t.kind == kind);
        [0, 1].map(|side| {
            self.comparable_tracks(track, kind)
                .filter(|t| !track_only || t.id == track)
                .filter_map(|lane| lane.neighbors(pts)[side])
                .min_by_key(|p| p.at.abs_diff(pts))
        })
    }

    pub(crate) fn set_analysis_view(&mut self, view: AnalysisView) -> Vec<AppEffect> {
        if self.analysis_view == view || !self.view_available(view) {
            return Vec::new();
        }
        self.close_attachments();
        let target = self.view_frame(view);
        let original = self.current_position();
        self.navigation.history.push(original);
        self.analysis_view = view;
        self.remember_media_track();
        // Preserve the existing tree, byte selection, and in-flight tasks
        // whenever the current entity already supplies the requested data.
        if !self.media_gap() {
            return Vec::new();
        }
        let Some((id, analysis)) = target else {
            return Vec::new();
        };
        if self.aligned_from == Some(id)
            && let Some(mut position) = self.navigation.history.previous_frame(id).cloned()
        {
            position.view = view;
            position.audio_track = self.navigation.audio_track;
            position.video_track = self.navigation.video_track;
            return self.restore_position(&position);
        }
        let from = self.selection.selected_frame.filter(|old| {
            *old != id && !self.live.following && self.presentation_position().is_some()
        });
        let effects = match analysis {
            Some(key) => self.select_analysis(key, false),
            None => self.select_anchor(EntityAnchor::Frame(id), false),
        };
        self.aligned_from = from.filter(|_| self.presentation_position().is_some());
        effects
    }

    pub(crate) fn open_in_view(
        &mut self,
        view: AnalysisView,
        anchor: EntityAnchor,
    ) -> Vec<AppEffect> {
        if !self.view_available(view)
            || (matches!(anchor, EntityAnchor::Transport(_))
                && self.transport_view != TransportView::Full)
        {
            return Vec::new();
        }
        let effects = if self.selection.anchor == anchor {
            self.set_analysis_view(view)
        } else {
            self.navigation.history.push(self.current_position());
            self.live.pin();
            self.analysis_view = view;
            self.select_anchor(anchor, false)
        };
        // An explicit evidence link chooses its destination even when that
        // record is already selected. A plain view switch preserves the tab.
        if view == AnalysisView::Bitstream {
            self.inspector_tab = match anchor {
                EntityAnchor::Issue(_) => crate::InspectorTab::Problems,
                _ => crate::InspectorTab::SyntaxHex,
            };
        }
        effects
    }

    pub fn position_marks(&self) -> impl Iterator<Item = &NavEntry> {
        self.navigation
            .positions
            .iter()
            .filter(|entry| self.navigation.history.visible(entry))
    }

    pub fn position_count(&self) -> usize {
        self.position_marks().count()
    }

    pub fn position_marked(&self) -> bool {
        !self.navigation.positions.is_empty()
            && self.navigation.positions.contains(&self.current_position())
    }

    pub(crate) fn toggle_position_mark(&mut self) {
        let entry = self.current_position();
        let positions = &mut self.navigation.positions;
        if let Some(i) = positions.iter().position(|p| *p == entry) {
            positions.remove(i);
        } else {
            positions.push(entry);
        }
        self.navigation.last_position = None;
    }

    pub(crate) fn next_position_mark(&mut self) -> Vec<AppEffect> {
        let current = self.current_position();
        let nav = &mut self.navigation;
        let start = nav
            .positions
            .iter()
            .position(|p| *p == current)
            .or(nav.last_position)
            .map_or(0, |i| i + 1);
        let len = nav.positions.len();
        let Some(index) = (start..start + len)
            .map(|i| i % len)
            .find(|i| nav.history.visible(&nav.positions[*i]))
        else {
            return Vec::new();
        };
        self.visit_mark(current, index)
    }

    /// Resolve the captured identity again at activation. Closing the source,
    /// hiding Transport or deleting a mark can invalidate an open menu.
    pub(crate) fn recall_mark(&mut self, entry: &NavEntry) -> Option<Vec<AppEffect>> {
        let index = self
            .navigation
            .positions
            .iter()
            .position(|e| e == entry && self.navigation.history.visible(e))?;
        Some(self.visit_mark(self.current_position(), index))
    }

    fn visit_mark(&mut self, current: NavEntry, index: usize) -> Vec<AppEffect> {
        let nav = &mut self.navigation;
        nav.last_position = Some(index);
        let next = nav.positions[index].clone();
        if current == next {
            return Vec::new();
        }
        nav.history.push(current);
        self.restore_position(&next)
    }

    pub fn navigate_back(&mut self) -> Vec<AppEffect> {
        if self.leave_syntax_attachment() {
            return Vec::new();
        }
        let current = self.current_position();
        let Some(prev) = self.navigation.history.step_back(current) else {
            return Vec::new();
        };
        self.restore_position(&prev)
    }

    pub fn navigate_forward(&mut self) -> Vec<AppEffect> {
        let current = self.current_position();
        let Some(next) = self.navigation.history.step_forward(current) else {
            return Vec::new();
        };
        self.restore_position(&next)
    }

    pub fn toggle_track_filter(&mut self, track_id: TrackId) {
        if !self.filter.hidden_tracks.remove(&track_id) {
            self.filter.hidden_tracks.insert(track_id);
        }
        self.recompute_visible_frames();
    }

    /// The single-track picker in a record view also moves the inspector.
    /// A time gap has no syntax of its own, so fall back to the nearest
    /// visible record in file order. Never clear the user's other filters.
    pub(crate) fn filtered_track_target(&self, track: TrackId) -> Option<FrameId> {
        let current = self.inspected_frame();
        if !matches!(
            self.analysis_view,
            AnalysisView::Timing | AnalysisView::Bitstream
        ) || current.is_some_and(|id| self.frame_visible(id))
        {
            return None;
        }
        if let Some((EntityAnchor::Frame(id), _)) = self.media_track_target(track)
            && self.frame_visible(id)
        {
            return Some(id);
        }
        let rows = self.filter.track_rows(track);
        let anchor = current.unwrap_or(FrameId(0));
        let rank = rows.partition_point(|&id| id < anchor);
        rows[rank.saturating_sub(1)..(rank + 1).min(rows.len())]
            .iter()
            .copied()
            .min_by_key(|id| id.0.abs_diff(anchor.0))
    }

    pub fn recompute_visible_frames(&mut self) {
        self.filter
            .rebuild(&self.session, self.selection.selected_frame);
    }

    pub fn set_filter_preset(&mut self, preset: FilterPreset) {
        self.filter.filter_preset = preset;
        self.filter.filter_input = preset.label().to_owned();
        self.apply_filter_input();
    }

    pub fn apply_filter_input(&mut self) {
        match FilterExpr::parse(&self.filter.filter_input) {
            Ok(expr) => {
                self.filter.filter_error = None;
                if expr == self.filter.compiled_expr {
                    self.filter.update_cursor(self.selection.selected_frame);
                } else {
                    self.filter.compiled_expr = expr;
                    self.recompute_visible_frames();
                }
            }
            Err(err) => {
                self.filter.filter_error = Some(Arc::new(err));
                self.filter.filter_match_cursor = None;
            }
        }
    }

    pub fn toggle_filter_mode(&mut self) {
        self.filter.filter_mode = match self.filter.filter_mode {
            FilterMode::Filter => FilterMode::Highlight,
            FilterMode::Highlight => FilterMode::Filter,
        };
        self.recompute_visible_frames();
    }

    fn select_step(&mut self, step: Option<crate::VideoStep>) -> Vec<AppEffect> {
        match step.and_then(|s| s.destination(&self.session)) {
            Some((_, Some(key))) => self.select_analysis(key, true),
            Some((id, None)) => self.select_anchor(EntityAnchor::Frame(id), true),
            None => Vec::new(),
        }
    }

    pub fn step_frame(&mut self, delta: isize) -> Vec<AppEffect> {
        if self.media_gap() && delta.unsigned_abs() == 1 && self.presentation_position().is_some() {
            let step = self.gap_points()[usize::from(delta > 0)]
                .and_then(|point| point.video_step(&self.session));
            return self.select_step(step);
        }
        if self.analysis_view == AnalysisView::Video
            && let StageDataKind::Video { frame_id, .. } = self.stage_data
            && let Some(frame) = self.session.frame(frame_id)
        {
            let current =
                crate::VideoStep::at_selection(&self.session, frame_id, self.decode_selection);
            let step = self.relative_video_step(frame.track_id, current, delta);
            return self.select_step(step);
        }
        let selected = self.inspected_frame();
        let target = if let Some(id) = selected
            && let Some(kind) = self.analysis_view.track_kind()
            && let Some(frame) = self.session.frame(id)
            && self
                .session
                .track(frame.track_id)
                .is_some_and(|t| t.kind == kind)
            && !self.media_gap()
            && self.session.frame_time(id).is_some()
        {
            self.session
                .step_presentation(id, delta, |id| self.frame_visible(id))
        } else if let Some(kind) = self.analysis_view.track_kind() {
            let track = self.media_track(kind);
            let accepts = |&&(id, _): &&(FrameId, bool)| {
                self.session
                    .frame(id)
                    .filter(|f| track.is_none_or(|t| f.track_id == t))
                    .is_some_and(|frame| match kind {
                        analyzer_core::TrackKind::Video => {
                            matches!(frame.kind, FrameKind::VideoKey | FrameKind::VideoDelta)
                        }
                        analyzer_core::TrackKind::Audio => frame.kind == FrameKind::Audio,
                        _ => false,
                    })
            };
            let rows = &self.filter.visible_frame_ids;
            let Some(skip) = delta.unsigned_abs().checked_sub(1) else {
                return Vec::new();
            };
            if delta > 0 {
                let start = rows.partition_point(|&(id, _)| selected.is_some_and(|cur| id <= cur));
                rows[start..].iter().filter(accepts).nth(skip)
            } else {
                let end = rows.partition_point(|&(id, _)| selected.is_none_or(|cur| id < cur));
                rows[..end].iter().rev().filter(accepts).nth(skip)
            }
            .map(|&(id, _)| id)
        } else {
            self.filter.step(selected, delta)
        };
        match target {
            Some(id) if Some(id) != selected => self.select_anchor(EntityAnchor::Frame(id), true),
            _ => Vec::new(),
        }
    }

    pub fn step_keyframe(&mut self, forward: bool) -> Vec<AppEffect> {
        let current = self.inspected_frame();
        let video_track = current
            .and_then(|id| self.session.frame(id))
            .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
            .map(|f| f.track_id);
        let rows = &self.filter.visible_frame_ids;
        let is_key = |&&(id, _): &&(FrameId, bool)| {
            self.session.frame(id).is_some_and(|f| {
                f.kind == FrameKind::VideoKey && video_track.is_none_or(|t| t == f.track_id)
            })
        };
        let target = if forward {
            let start = rows.partition_point(|&(id, _)| current.is_some_and(|cur| id <= cur));
            rows[start..].iter().find(is_key)
        } else {
            let end = rows.partition_point(|&(id, _)| current.is_none_or(|cur| id < cur));
            rows[..end].iter().rfind(is_key)
        };
        match target {
            Some(&(id, _)) => self.select_anchor(EntityAnchor::Frame(id), true),
            None => Vec::new(),
        }
    }

    pub fn active_problem_group(&self) -> Option<&analyzer_core::DiagnosticGroup> {
        let key = self.problem_group_filter.as_ref()?;
        self.session
            .diagnostic_groups()
            .iter()
            .find(|group| group.key() == *key)
    }

    pub fn problem_list(&self) -> Vec<analyzer_core::DiagnosticId> {
        if let Some(group) = self.active_problem_group() {
            return group.issue_ids.clone();
        }
        self.session.prioritized_diagnostics().to_vec()
    }

    pub fn step_problem(&mut self, forward: bool) -> Vec<AppEffect> {
        let ids = self.problem_list();
        let is_visible = |id: &analyzer_core::DiagnosticId| {
            self.session
                .diagnostics
                .get(id.0 as usize)
                .is_some_and(|issue| issue.frame_id.is_none_or(|fid| self.frame_visible(fid)))
        };
        // Follow the prioritized (or group-filtered) order shown in Problems.
        let target = if let Some(selected) = self.selection.selected_issue
            && let Some(pos) = ids.iter().position(|&id| id == selected)
        {
            if forward {
                let start = (pos + 1) % ids.len();
                ids[start..]
                    .iter()
                    .chain(ids[..start].iter())
                    .copied()
                    .find(is_visible)
            } else {
                ids[pos..]
                    .iter()
                    .chain(ids[..pos].iter())
                    .copied()
                    .rfind(is_visible)
            }
        } else if forward {
            ids.iter().copied().find(is_visible)
        } else {
            ids.iter().copied().rfind(is_visible)
        };
        match target {
            Some(id) => self.select_anchor(EntityAnchor::Issue(id), true),
            None => Vec::new(),
        }
    }

    pub fn step_filter_match(&mut self, forward: bool) -> Vec<AppEffect> {
        let matches = &self.filter.filter_matches;
        if !self.filter.has_active_query() || matches.is_empty() {
            return Vec::new();
        }
        let current = self.inspected_frame();
        let pos = if forward {
            matches.partition_point(|&id| current.is_some_and(|cur| id <= cur)) % matches.len()
        } else {
            let end = matches.partition_point(|&id| current.is_none_or(|cur| id < cur));
            end.checked_sub(1).unwrap_or(matches.len() - 1)
        };
        self.select_anchor(EntityAnchor::Frame(matches[pos]), true)
    }

    pub fn set_frame_range(&mut self, (a, b): (usize, usize)) {
        self.navigation.selected_times = None;
        self.navigation.range = self
            .session
            .frames
            .len()
            .checked_sub(1)
            .map(|max| (a.min(b).min(max), a.max(b).min(max)));
    }

    /// Resolve the range once. Arrival of later records does not silently
    /// extend a user's pending export or change its source-order bounds.
    pub fn select_time_range(&mut self, from: i64, to: i64) {
        if let Some(range) = self.presentation_lanes().records(from, to, |id| {
            self.frame_visible(id)
                .then(|| self.session.presentation_clip_end(id))
        }) {
            self.set_frame_range(range);
            self.navigation.selected_times = Some((from.min(to), from.max(to)));
        } else {
            self.clear_range();
        }
    }

    pub fn clear_range(&mut self) {
        self.navigation.range = None;
        self.navigation.selected_times = None;
    }

    pub fn frame_range(&self) -> Option<(usize, usize)> {
        let (start, end) = self.navigation.range?;
        (end < self.session.frames.len()).then_some((start, end))
    }

    /// The actual media span for the current snapshot. Preserve the user's
    /// marks, but resolve the preceding keyframe once for both preview and save.
    pub fn effective_export_range(&self) -> Option<ExportRange> {
        if self.session.export_capability() == ExportCapability::Unavailable {
            return None;
        }
        let (start, end_frame) = self.frame_range().or_else(|| {
            let selected = self.inspected_frame()?;
            self.session.frame(selected)?;
            let index = selected.0 as usize;
            Some((index, index))
        })?;
        Some(ExportRange {
            start_frame: self.session.export_start_frame(start),
            end_frame,
            snap_to_gop_idr: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use analyzer_inputs::demo;

    use super::*;
    use crate::{AppCommand, WorkspaceEngine};

    fn demo_engine() -> WorkspaceEngine {
        let session =
            analyzer_inputs::Inputs::from_bytes("test.flv", demo::build_demo_flv_bytes(), None)
                .unwrap();
        WorkspaceEngine::new(vec![("test.flv".into(), None, session)]).0
    }

    #[test]
    fn ranges_are_complete_and_reverse_drags_are_normalized() {
        let mut engine = demo_engine();
        let tab = engine.active_tab_mut();
        tab.set_frame_range((7, 2));
        assert_eq!(tab.frame_range(), Some((2, 7)));
        tab.set_frame_range((1, usize::MAX));
        assert_eq!(tab.frame_range(), Some((1, tab.session.frames.len() - 1)));
        tab.select_time_range(71_000, 38_000);
        assert!(tab.frame_range().is_some());
        assert_eq!(tab.navigation.selected_times, Some((38_000, 71_000)));
        tab.select_time_range(-10_000, -5_000);
        assert_eq!(tab.frame_range(), None);
        assert_eq!(tab.navigation.selected_times, None);
        tab.set_frame_range((2, 2));
        assert_eq!(tab.navigation.selected_times, None);
        tab.clear_range();
        assert_eq!(tab.frame_range(), None);
    }

    #[test]
    fn export_resolves_the_keyframe_without_moving_the_requested_marks() {
        use analyzer_core::export_sample_bytes;

        let mut engine = demo_engine();
        let tab = engine.active_tab_mut();
        let key = tab
            .session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoKey)
            .unwrap()
            .index;
        let start = key + 1;
        let end = key + 3;
        tab.set_frame_range((start, end));
        tab.select_anchor(EntityAnchor::ContainerHeader, true);
        let actual = tab.effective_export_range().unwrap();
        assert_eq!(
            actual,
            ExportRange {
                start_frame: key,
                end_frame: end,
                snap_to_gop_idr: false
            }
        );
        let requested = ExportRange {
            start_frame: start,
            end_frame: end,
            snap_to_gop_idr: true,
        };
        assert_eq!(
            export_sample_bytes(&tab.session, actual).unwrap(),
            export_sample_bytes(&tab.session, requested).unwrap()
        );
        assert_eq!(tab.frame_range(), Some((start, end)));
        tab.clear_range();
        assert_eq!(tab.effective_export_range(), None);
        tab.select_anchor(EntityAnchor::Frame(FrameId(start as u32)), true);
        let selected = tab.effective_export_range().unwrap();
        assert_eq!((selected.start_frame, selected.end_frame), (key, start));
    }

    #[test]
    fn unsupported_captures_allow_marks_but_never_offer_slice_export() {
        let mut engine = demo_engine();
        let tab = engine.active_tab_mut();
        std::sync::Arc::make_mut(&mut tab.session).origin =
            analyzer_core::SessionOrigin::LiveTransport;
        tab.set_frame_range((3, 3));
        assert!(tab.frame_range().is_some());
        assert_eq!(tab.effective_export_range(), None);
    }

    #[test]
    fn match_navigation_requires_a_valid_query_and_wraps_both_ways() {
        let mut engine = demo_engine();
        let tab = engine.active_tab_mut();
        let first = tab.selection.selected_frame;
        assert!(tab.filter.filter_matches.is_empty());
        assert_eq!(tab.filter.filter_match_cursor, None);
        assert!(tab.step_filter_match(true).is_empty());
        assert_eq!(tab.selection.selected_frame, first);

        tab.set_filter_preset(FilterPreset::Keyframes);
        let revision = tab.filter.revision;
        let last = *tab.filter.filter_matches.last().unwrap();
        assert_ne!(first, Some(last));
        tab.step_filter_match(false);
        assert_eq!(tab.selection.selected_frame, Some(last));

        tab.filter.filter_input = "frame.type == \"".into();
        tab.apply_filter_input();
        assert!(matches!(
            tab.filter.filter_error.as_deref(),
            Some(AnalyzerError::FilterSyntax {
                offset: 14,
                source: analyzer_core::filter::FilterError::UnterminatedString,
                ..
            })
        ));
        assert_eq!(tab.filter.filter_match_cursor, None);
        assert!(tab.step_filter_match(true).is_empty());
        assert_eq!(tab.selection.selected_frame, Some(last));
        tab.set_filter_preset(FilterPreset::Keyframes);
        assert_eq!(tab.filter.revision, revision);
        assert_eq!(
            tab.filter.filter_match_cursor,
            Some(tab.filter.filter_matches.len() - 1)
        );
        tab.step_filter_match(true);
        assert_eq!(tab.selection.selected_frame, first);

        tab.filter.filter_input = "frame.type == \"unknown\"".into();
        tab.apply_filter_input();
        assert!(tab.filter.has_active_query());
        assert!(tab.filter.filter_matches.is_empty());
        assert!(tab.step_filter_match(false).is_empty());
        assert_eq!(tab.selection.selected_frame, first);
    }

    #[test]
    fn clearing_query_keeps_track_and_quick_filters_until_reset() {
        let mut engine = demo_engine();
        let track = engine.active_tab().session.tracks.first().unwrap().id;
        engine.reduce(AppCommand::ToggleTrackFilter(track));
        engine.reduce(AppCommand::ToggleQuickVideo);
        engine.reduce(AppCommand::ApplyFilterPreset(FilterPreset::Keyframes));
        engine.reduce(AppCommand::ApplyFilterPreset(FilterPreset::None));
        let filter = &engine.active_tab().filter;
        assert!(!filter.has_active_query());
        assert!(filter.hidden_tracks.contains(&track));
        assert!(filter.quick_filter.only_video);
        engine.reduce(AppCommand::ClearFilter);
        let tab = engine.active_tab();
        assert!(tab.filter.hidden_tracks.is_empty());
        assert!(tab.filter.quick_filter.is_empty());
        assert_eq!(tab.filter.visible_frame_ids.len(), tab.session.frames.len());
    }
}
