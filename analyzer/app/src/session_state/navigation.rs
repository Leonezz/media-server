use std::collections::HashSet;

use analyzer_core::{
    AnalysisSession, EntityAnchor, ExportCapability, ExportRange, FilterExpr, FilterMode, FrameId,
    FrameKind, QuickFilter, TrackId,
};

use super::SessionState;
use crate::{AppEffect, FilterPreset, NavHistory, TimelineItem};

pub struct NavigationState {
    pub history: NavHistory,
    pub mark_in: Option<usize>,
    pub mark_out: Option<usize>,
}

impl Default for NavigationState {
    fn default() -> Self {
        Self {
            history: NavHistory::new(64),
            mark_in: None,
            mark_out: None,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct FilterState {
    pub revision: u64,
    stable_since: u64,
    last_video: Option<FrameId>,
    pub filter_mode: FilterMode,
    pub hidden_tracks: HashSet<TrackId>,
    pub quick_filter: QuickFilter,
    pub filter_preset: FilterPreset,
    pub filter_input: String,
    pub filter_error: Option<String>,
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
                if matches!(frame.kind, FrameKind::VideoKey | FrameKind::VideoDelta) {
                    self.last_video = Some(frame.id);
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
            return self.session.frame(id).is_some();
        }
        self.filter
            .visible_frame_ids
            .binary_search_by_key(&id, |&(fid, _)| fid)
            .is_ok()
    }

    pub fn timeline_item_visible(&self, item: &TimelineItem) -> bool {
        if !self.timeline_type_filter.matches(item.category) {
            return false;
        }
        if let EntityAnchor::Packet(id) = item.anchor
            && let Some(packet) = self.session.packet(id)
            && packet.frame_id.is_some()
        {
            return packet.all_frame_ids().any(|fid| self.frame_visible(fid));
        }
        !item
            .track_id
            .is_some_and(|tid| self.filter.hidden_tracks.contains(&tid))
            && item.frame_id.is_none_or(|fid| self.frame_visible(fid))
    }

    pub fn navigate_back(&mut self) -> Vec<AppEffect> {
        let Some(prev) = self
            .navigation
            .history
            .step_back(self.selection.nav_entry())
        else {
            return Vec::new();
        };
        self.live.following = false;
        self.selection.preferred_role = prev.role;
        let from = self.selection.anchor;
        let effects = self.select_anchor(prev.anchor, false);
        // Returning from a full tag should reveal its fragment in the HTTP tree.
        if let (EntityAnchor::Packet(packet), EntityAnchor::Transport(_)) = (from, prev.anchor)
            && let Some(node) = self.inspect_view.as_ref().and_then(|view| {
                view.transport_packet_nodes()
                    .find_map(|(id, pid)| (pid == packet).then_some(id))
            })
        {
            self.select_syntax_node(node);
        }
        effects
    }

    pub fn navigate_forward(&mut self) -> Vec<AppEffect> {
        let Some(next) = self
            .navigation
            .history
            .step_forward(self.selection.nav_entry())
        else {
            return Vec::new();
        };
        self.live.following = false;
        self.selection.preferred_role = next.role;
        self.select_anchor(next.anchor, false)
    }

    pub fn toggle_track_filter(&mut self, track_id: TrackId) {
        if !self.filter.hidden_tracks.remove(&track_id) {
            self.filter.hidden_tracks.insert(track_id);
        }
        self.recompute_visible_frames();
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
                self.filter.filter_error = Some(err.to_string());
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

    pub fn step_frame(&mut self, delta: isize) -> Vec<AppEffect> {
        let Some(id) = self.filter.step(self.selection.selected_frame, delta) else {
            return Vec::new();
        };
        self.select_anchor(EntityAnchor::Frame(id), true)
    }

    pub fn step_keyframe(&mut self, forward: bool) -> Vec<AppEffect> {
        let current = self.selection.selected_frame;
        let rows = &self.filter.visible_frame_ids;
        let is_key = |&&(id, _): &&(FrameId, bool)| {
            self.session
                .frame(id)
                .is_some_and(|f| f.kind == FrameKind::VideoKey)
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

    pub fn step_problem(&mut self, forward: bool) -> Vec<AppEffect> {
        let current = self.selection.selected_frame;
        let issues = &self.session.diagnostics;
        let is_visible = |issue: &&analyzer_core::DiagnosticIssue| {
            issue.frame_id.is_none_or(|id| self.frame_visible(id))
        };
        let mut visible = issues.iter().filter(is_visible);
        // An issue is a distinct destination even when it shares a frame with
        // another issue or only has a packet. Follow the order in Problems.
        let target = if let Some(id) = self.selection.selected_issue {
            let at = (id.0 as usize).min(issues.len());
            if forward {
                let start = (at + 1).min(issues.len());
                issues
                    .range(start..)
                    .chain(issues.range(..start))
                    .find(is_visible)
            } else {
                issues
                    .range(at..)
                    .chain(issues.range(..at))
                    .rfind(is_visible)
            }
        } else if forward {
            visible
                .clone()
                .find(|d| d.frame_id > current)
                .or_else(|| visible.next())
        } else {
            visible
                .clone()
                .rfind(|d| d.frame_id < current)
                .or_else(|| visible.next_back())
        }
        .map(|issue| issue.id);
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
        let current = self.selection.selected_frame;
        let pos = if forward {
            matches.partition_point(|&id| current.is_some_and(|cur| id <= cur)) % matches.len()
        } else {
            let end = matches.partition_point(|&id| current.is_none_or(|cur| id < cur));
            end.checked_sub(1).unwrap_or(matches.len() - 1)
        };
        self.select_anchor(EntityAnchor::Frame(matches[pos]), true)
    }

    pub fn set_mark_in(&mut self) {
        if let Some(fid) = self.selection.selected_frame {
            self.set_mark_in_at(fid.0 as usize);
        }
    }

    pub fn set_mark_out(&mut self) {
        if let Some(fid) = self.selection.selected_frame {
            self.set_mark_out_at(fid.0 as usize);
        }
    }

    // Crossing the other endpoint swaps their roles, just like a reverse drag.
    // The next edit always moves the endpoint displayed under the same name.
    pub fn set_mark_in_at(&mut self, frame_idx: usize) {
        if let Some(end) = self.navigation.mark_out {
            self.set_mark_range(Some((frame_idx, end)));
        } else if let Some(max_idx) = self.session.frames.len().checked_sub(1) {
            self.navigation.mark_in = Some(frame_idx.min(max_idx));
        }
    }

    pub fn set_mark_out_at(&mut self, frame_idx: usize) {
        if let Some(start) = self.navigation.mark_in {
            self.set_mark_range(Some((start, frame_idx)));
        } else if let Some(max_idx) = self.session.frames.len().checked_sub(1) {
            self.navigation.mark_out = Some(frame_idx.min(max_idx));
        }
    }

    pub fn set_mark_range(&mut self, range: Option<(usize, usize)>) {
        match range {
            Some((a, b)) if !self.session.frames.is_empty() => {
                let max_idx = self.session.frames.len() - 1;
                let lo = a.min(b).min(max_idx);
                let hi = a.max(b).min(max_idx);
                self.navigation.mark_in = Some(lo);
                self.navigation.mark_out = Some(hi);
            }
            _ => {
                self.clear_marks();
            }
        }
    }

    pub fn clear_marks(&mut self) {
        self.navigation.mark_in = None;
        self.navigation.mark_out = None;
    }

    pub fn normalized_mark_range(&self) -> Option<(usize, usize)> {
        if self.session.frames.is_empty() {
            return None;
        }
        let max_idx = self.session.frames.len() - 1;
        match (self.navigation.mark_in, self.navigation.mark_out) {
            (Some(a), Some(b)) => Some((a.min(b).min(max_idx), a.max(b).min(max_idx))),
            (Some(a), None) => Some((a.min(max_idx), max_idx)),
            (None, Some(b)) => Some((0, b.min(max_idx))),
            (None, None) => None,
        }
    }

    /// The actual media span for the current snapshot. Preserve the user's
    /// marks, but resolve the preceding keyframe once for both preview and save.
    pub fn effective_export_range(&self) -> Option<ExportRange> {
        if self.session.export_capability() == ExportCapability::Unavailable {
            return None;
        }
        let (start, end_frame) = self.normalized_mark_range().or_else(|| {
            let selected = self.selection.selected_frame?;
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
    use analyzer_core::{AnalysisSession, demo};

    use super::*;
    use crate::{AppCommand, FrontendCapabilities, WorkspaceEngine};

    fn demo_engine() -> WorkspaceEngine {
        let session =
            AnalysisSession::from_bytes("test.flv", demo::build_demo_flv_bytes(), None).unwrap();
        WorkspaceEngine::new(
            vec![("test.flv".into(), None, session)],
            FrontendCapabilities::gpui(),
        )
        .0
    }

    #[test]
    fn open_marks_use_source_bounds_and_crossed_marks_keep_sorted_roles() {
        let mut engine = demo_engine();
        let tab = engine.active_tab_mut();
        let last = tab.session.frames.len() - 1;
        tab.set_mark_in_at(5);
        assert_eq!(tab.normalized_mark_range(), Some((5, last)));
        assert_eq!(tab.navigation.mark_out, None);
        tab.set_mark_out_at(2);
        assert_eq!(
            (tab.navigation.mark_in, tab.navigation.mark_out),
            (Some(2), Some(5))
        );
        tab.set_mark_in_at(4);
        assert_eq!(tab.normalized_mark_range(), Some((4, 5)));
        tab.set_mark_in_at(8);
        assert_eq!(
            (tab.navigation.mark_in, tab.navigation.mark_out),
            (Some(5), Some(8))
        );
        tab.set_mark_out_at(5);
        assert_eq!(tab.normalized_mark_range(), Some((5, 5)));
        tab.clear_marks();
        tab.set_mark_out_at(2);
        assert_eq!(tab.normalized_mark_range(), Some((0, 2)));
        assert_eq!(tab.navigation.mark_in, None);
        tab.clear_marks();
        assert_eq!(tab.normalized_mark_range(), None);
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
        tab.set_mark_range(Some((start, end)));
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
        assert_eq!(tab.normalized_mark_range(), Some((start, end)));
        tab.clear_marks();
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
        tab.set_mark_in();
        assert!(tab.normalized_mark_range().is_some());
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
        assert!(tab.filter.filter_error.is_some());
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
