use std::collections::HashSet;

use analyzer_core::{
    AnalysisSession, EntityAnchor, ExportRange, FilterExpr, FilterMode, FrameId, FrameKind,
    QuickFilter, TrackId,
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

#[derive(Default)]
pub struct FilterState {
    pub revision: u64,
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
    pub(super) fn update_cursor(&mut self, frame: Option<FrameId>) {
        self.filter_match_cursor = frame.and_then(|id| self.filter_matches.binary_search(&id).ok());
    }

    fn rebuild(&mut self, session: &AnalysisSession, selected: Option<FrameId>) {
        self.revision = self.revision.wrapping_add(1);
        self.visible_frame_ids.clear();
        self.filter_matches.clear();
        for frame in &session.frames {
            if self.hidden_tracks.contains(&frame.track_id) {
                continue;
            }
            let matched = self.quick_filter.matches(frame, session)
                && self
                    .compiled_expr
                    .as_ref()
                    .is_none_or(|e| e.matches(frame, session));
            if matched {
                self.filter_matches.push(frame.id);
            }
            if self.filter_mode == FilterMode::Highlight || matched {
                self.visible_frame_ids.push((frame.id, matched));
            }
        }
        self.update_cursor(selected);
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

    pub(super) fn tail(&self, session: &AnalysisSession) -> Option<FrameId> {
        self.visible_frame_ids
            .iter()
            .rev()
            .find(|(id, _)| {
                session
                    .frame(*id)
                    .is_some_and(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
            })
            .or_else(|| self.visible_frame_ids.last())
            .map(|&(id, _)| id)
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
        self.select_anchor(prev.anchor, false)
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
                self.filter.compiled_expr = expr;
                self.filter.filter_error = None;
                self.recompute_visible_frames();
            }
            Err(err) => {
                self.filter.filter_error = Some(err.to_string());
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
        let mut visible = self
            .session
            .diagnostics
            .iter()
            .filter(|issue| issue.frame_id.is_none_or(|id| self.frame_visible(id)));
        let target = if forward {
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
        if matches.is_empty() {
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

    pub fn set_mark_in_at(&mut self, frame_idx: usize) {
        if let Some(max_idx) = self.session.frames.len().checked_sub(1) {
            self.navigation.mark_in = Some(frame_idx.min(max_idx));
        }
    }

    pub fn set_mark_out_at(&mut self, frame_idx: usize) {
        if let Some(max_idx) = self.session.frames.len().checked_sub(1) {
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

    pub fn effective_export_range(&self) -> Option<ExportRange> {
        if let Some((start_frame, end_frame)) = self.normalized_mark_range() {
            return Some(ExportRange {
                start_frame,
                end_frame,
                snap_to_gop_idr: true,
            });
        }
        let cur = self
            .selection
            .selected_frame
            .map(|id| id.0 as usize)
            .unwrap_or(0);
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
}
