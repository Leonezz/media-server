use analyzer_core::{AnalysisSession, EntityAnchor};

use super::{PreparedSession, SelectionState, SessionState};
use crate::{AppEffect, StageDataKind, project_stage_data};

/// Pausing capture and pinning a position while capture continues are independent.
#[derive(Default)]
pub struct LiveState {
    pub is_live: bool,
    pub paused: bool,
    pub following: bool,
    awaiting_final: bool,
}

impl LiveState {
    pub(super) fn new(is_live: bool) -> Self {
        Self {
            is_live,
            following: is_live,
            ..Default::default()
        }
    }

    pub(crate) fn stop(&mut self) {
        self.awaiting_final = self.is_live;
        self.is_live = false;
        self.paused = false;
        self.following = false;
    }
}

impl SessionState {
    pub fn set_live_follow(&mut self, following: bool) -> Vec<AppEffect> {
        if !self.live.is_live {
            return Vec::new();
        }
        self.live.following = following;
        self.follow_live_tail()
    }

    fn follow_live_tail(&mut self) -> Vec<AppEffect> {
        if self.live.following
            && let Some(fid) = self.filter.tail(&self.session)
            && self.selection.anchor != EntityAnchor::Frame(fid)
        {
            return self.select_anchor(EntityAnchor::Frame(fid), false);
        }
        Vec::new()
    }

    pub(crate) fn apply_live_snapshot(
        &mut self,
        prepared: PreparedSession,
        terminal: bool,
        locked_to_primary: bool,
    ) -> Vec<AppEffect> {
        if prepared.session.source_id != self.session.source_id {
            return Vec::new();
        }
        if terminal {
            if !self.live.is_live && !self.live.awaiting_final {
                return Vec::new();
            }
        } else if !self.live.is_live || self.live.paused {
            return Vec::new();
        }

        // A/B lock temporarily takes precedence over follow without erasing the preference.
        let previous = self.session.clone();
        let mut effects = Vec::new();
        if self.replace_live_snapshot(prepared) {
            let anchor = self.selection.anchor;
            if !locked_to_primary {
                effects = self.follow_live_tail();
            }
            if self.selection.anchor == anchor {
                effects = self.refresh_live_selection(&previous);
            }
        }
        if terminal {
            self.live = LiveState::default();
        }
        effects
    }

    /// Payload bytes are immutable, but a late transport event can attach a frame to an
    /// existing packet, add packet siblings or mark the current GOP as damaged.
    fn refresh_live_selection(&mut self, previous: &AnalysisSession) -> Vec<AppEffect> {
        let current = &self.session;
        let selection = &self.selection;
        let frame_changed = selection.selected_frame.is_some_and(|id| {
            previous.frame(id) != current.frame(id)
                || previous.nearest_keyframe_before(id) != current.nearest_keyframe_before(id)
                || current.frame(id).is_some_and(|frame| {
                    previous.track(frame.track_id) != current.track(frame.track_id)
                })
        });
        let packet_changed = selection
            .selected_packet
            .is_some_and(|id| previous.packet(id) != current.packet(id));
        let issue_changed = selection.selected_issue.is_some_and(|id| {
            previous.diagnostics.get(id.0 as usize) != current.diagnostics.get(id.0 as usize)
        });
        if !frame_changed && !packet_changed && !issue_changed {
            return Vec::new();
        }

        let mut updated =
            SelectionState::resolve(current, selection.anchor, selection.preferred_role);
        updated.restore_layer(selection);
        let keep_inspector = updated
            .inspect_root()
            .zip(self.inspect_view.as_ref())
            .is_some_and(|(root, view)| root.target == view.target && root.backing == view.backing);
        if keep_inspector {
            updated.selected_node_id = selection.selected_node_id;
        }
        self.stage_data = project_stage_data(current, selection.anchor);
        self.selection = updated;
        self.filter.update_cursor(self.selection.selected_frame);
        if !keep_inspector {
            self.refresh_inspect_view();
        }
        if frame_changed && matches!(self.stage_data, StageDataKind::Video { .. }) {
            // Even a decode already in flight must not publish a pre-loss Ready result.
            self.pending_decode_frame = None;
            self.decode_summary = None;
        }
        self.request_selected_decode()
    }

    fn replace_live_snapshot(&mut self, prepared: PreparedSession) -> bool {
        let PreparedSession {
            session,
            timeline_model,
            visible_rows,
            matches,
        } = prepared;
        // An append-only capture keeps the same source identity and stable entity IDs.
        if session.revision <= self.session.revision
            || session.frames.len() < self.session.frames.len()
            || session.packets.len() < self.session.packets.len()
            || session.signaling.len() < self.session.signaling.len()
        {
            return false;
        }
        self.timeline_model = timeline_model;
        self.session = session;
        if self.filter.hidden_tracks.is_empty()
            && self.filter.quick_filter.is_empty()
            && self.filter.compiled_expr.is_none()
        {
            self.filter.revision = self.filter.revision.wrapping_add(1);
            self.filter.visible_frame_ids = visible_rows;
            self.filter.filter_matches = matches;
            self.filter.update_cursor(self.selection.selected_frame);
        } else {
            self.recompute_visible_frames();
        }
        true
    }
}
