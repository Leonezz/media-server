use std::sync::Arc;

use analyzer_core::{AnalysisSession, EntityAnchor};

use super::{FilterState, PreparedSession, SelectionState, SessionState};
use crate::{AppEffect, StageDataKind, project_stage_data};

// Bound the number of records projected on the UI thread, even after a long pause.
const MAX_INLINE_RECORDS: usize = 1024;

/// A second late loss in a damaged GOP can leave the selected frame's
/// propagated flag and immediate lists unchanged. Compare the replay inputs
/// only when prefix stability was lost, bounding work on the UI thread.
fn replay_damage_changed(
    previous: &AnalysisSession,
    current: &AnalysisSession,
    id: analyzer_core::FrameId,
) -> bool {
    let Some(frame) = current.frame(id) else {
        return false;
    };
    let start = match current.reference_lists(id) {
        Some(lists) if lists.picture(id).is_some() => lists.replay_start(current, id),
        // A damaged picture can have no lists at all. Check the enclosing GOP
        // for late loss even though the sample cannot be replayed from lists.
        _ => current.nearest_restart_before(id),
    };
    let Some(start) = start else { return false };
    let ids = current.track_frames(frame.track_id);
    let range = ids.partition_point(|&f| f < start)..ids.partition_point(|&f| f < id);
    range.len() > MAX_INLINE_RECORDS
        || ids.range(range).any(|&f| {
            previous.frame(f).map(|f| f.is_corrupted) != current.frame(f).map(|f| f.is_corrupted)
        })
}

/// The last snapshot actually applied to a particular tab, plus its current predicate.
/// Neither timeline rows nor filter results cross back to the worker.
pub struct LiveSnapshotBase {
    previous: Arc<AnalysisSession>,
    filter: FilterState,
}

impl LiveSnapshotBase {
    pub fn revision(&self) -> u64 {
        self.previous.revision
    }

    /// Run on a worker. A skipped revision or late change requires a full replacement.
    pub fn prepare(self, session: Arc<AnalysisSession>) -> PreparedSession {
        let old = &self.previous;
        let added = session.frames.len().saturating_sub(old.frames.len())
            + session.packets.len().saturating_sub(old.packets.len())
            + session.sub_units.len().saturating_sub(old.sub_units.len())
            + session.transport.len().saturating_sub(old.transport.len())
            + session.signaling.len().saturating_sub(old.signaling.len())
            + session
                .diagnostics
                .len()
                .saturating_sub(old.diagnostics.len());
        if session.source_id == old.source_id
            && (session.revision <= old.revision
                || (session.append_base_revision() == Some(old.revision)
                    && added <= MAX_INLINE_RECORDS))
        {
            PreparedSession {
                session,
                projection: None,
            }
        } else {
            PreparedSession::full(session, self.filter)
        }
    }
}

/// Freezing snapshot publication and pinning a position are independent.
/// Neither action suspends the receiver.
#[derive(Default)]
pub struct LiveState {
    pub is_live: bool,
    pub paused: bool,
    pub following: bool,
    // A linked reference promoted to primary must stay on the displayed
    // pair. Only an explicit seek should discard its follow preference.
    follow_after_comparison: bool,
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

    pub(crate) fn hold_comparison(&mut self) {
        self.follow_after_comparison = std::mem::take(&mut self.following);
    }

    pub(crate) fn pin(&mut self) {
        self.following = false;
        self.follow_after_comparison = false;
    }

    pub(crate) fn stop(&mut self) {
        self.awaiting_final = self.is_live;
        self.is_live = false;
        self.paused = false;
        self.pin();
    }
}

impl SessionState {
    pub fn live_snapshot_base(&self) -> LiveSnapshotBase {
        LiveSnapshotBase {
            previous: self.session.clone(),
            filter: self.filter.query_only(),
        }
    }

    pub fn set_live_follow(&mut self, following: bool) -> Vec<AppEffect> {
        if !self.live.is_live {
            return Vec::new();
        }
        self.live.follow_after_comparison = false;
        self.live.following = following;
        self.follow_live_tail()
    }

    pub(crate) fn release_comparison(&mut self, still_linked: bool) -> Vec<AppEffect> {
        if !std::mem::take(&mut self.live.follow_after_comparison) {
            return Vec::new();
        }
        self.live.following = true;
        if still_linked {
            Vec::new()
        } else {
            self.follow_live_tail()
        }
    }

    fn follow_live_tail(&mut self) -> Vec<AppEffect> {
        if self.live.following
            && let Some(fid) = self.tail_for(self.analysis_view)
            && self.selection.anchor != EntityAnchor::Frame(fid)
        {
            return self.select_anchor(EntityAnchor::Frame(fid), false);
        }
        Vec::new()
    }

    /// Progressively indexed recordings never follow the tail. A revision
    /// cannot change the selected anchor or disrupt the user's history.
    pub(crate) fn extend_recording(
        &mut self,
        prepared: PreparedSession,
        complete: bool,
    ) -> Vec<AppEffect> {
        if self.coverage.is_none()
            || self.session.source_id != prepared.session.source_id
            || prepared.projection.is_none()
            || prepared.session.source.len() < self.session.source.len()
            || prepared.session.origin != analyzer_core::SessionOrigin::Recording
        {
            return Vec::new();
        }
        let previous = self.session.clone();
        if !self.replace_snapshot(prepared) {
            return Vec::new();
        }
        if complete {
            self.coverage = None;
        }
        self.refresh_snapshot_selection(&previous)
    }

    pub(crate) fn apply_live_snapshot(
        &mut self,
        prepared: PreparedSession,
        terminal: bool,
        locked_to_primary: bool,
    ) -> Vec<AppEffect> {
        if prepared.session.source_id != self.session.source_id
            || prepared.session.revision < self.session.revision
            || (prepared.projection.is_none()
                && prepared.session.revision != self.session.revision
                && prepared.session.append_base_revision() != Some(self.session.revision))
        {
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
        if self.replace_snapshot(prepared) {
            let anchor = self.selection.anchor;
            if !locked_to_primary {
                effects = self.follow_live_tail();
            }
            if self.selection.anchor == anchor {
                effects = self.refresh_snapshot_selection(&previous);
            }
        }
        if terminal {
            self.live = LiveState::default();
        }
        effects
    }

    /// Payload bytes are immutable, but a late transport event can attach a frame to an
    /// existing packet, add packet siblings or mark the current GOP as damaged.
    fn refresh_snapshot_selection(&mut self, previous: &AnalysisSession) -> Vec<AppEffect> {
        let current = &self.session;
        let selection = &self.selection;
        // Even ordinary fields can depend on earlier declarations. Retain
        // their tree only across a certified append. A replay must resolve
        // the field and any mounted pages against the new history.
        let stable_prefix = current.extends_revision(previous.revision);
        // A chunk may be published before its last tag or box is complete. Attach
        // just the new spans, preserving mounted fields, the byte cursor and folds.
        if stable_prefix && let EntityAnchor::Transport(id) = selection.anchor {
            if current
                .transport_packet_ranges(id)
                .ne(previous.transport_packet_ranges(id))
                && let Some(view) = self
                    .packet_branch
                    .as_mut()
                    .map(|branch| &mut branch.parent)
                    .or(self.inspect_view.as_mut())
            {
                Arc::make_mut(view).append_transport_packets(current, previous.packets.len());
                if self.packet_branch.is_none() {
                    self.rebind_unit_request();
                }
            }
            return Vec::new();
        }
        let frame_changed = selection.selected_frame.is_some_and(|id| {
            previous.frame(id) != current.frame(id)
                || previous.nearest_restart_before(id) != current.nearest_restart_before(id)
                // Loss in the preceding GOP can turn a pinned HEVC RASL
                // into a skipped picture even when the CRA is unchanged.
                || (!stable_prefix
                    && (previous.picture_references(id) != current.picture_references(id)
                        || previous.reference_error(id) != current.reference_error(id)
                        || replay_damage_changed(previous, current, id)))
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
        let header_changed = selection.anchor == EntityAnchor::ContainerHeader
            && (previous.container_header_range != current.container_header_range
                || current
                    .container_header_range
                    .as_ref()
                    .is_some_and(|range| {
                        previous.source.slice_bytes(range.clone()).ok()
                            != current.source.slice_bytes(range.clone()).ok()
                    }));
        let config_changed = matches!(selection.anchor, EntityAnchor::TrackConfig(id)
            if previous.track(id) != current.track(id)
                || previous.track_configs(id).first() != current.track_configs(id).first());
        if stable_prefix
            && !frame_changed
            && !packet_changed
            && !issue_changed
            && !header_changed
            && !config_changed
        {
            // New video samples can change the A/V offset for pinned audio.
            // The container summary also describes the entire capture so far.
            if selection.anchor == EntityAnchor::ContainerHeader
                || matches!(self.stage_data, StageDataKind::Audio { .. })
            {
                self.stage_data =
                    project_stage_data(self.playback, current, selection.stage_anchor());
            }
            return Vec::new();
        }

        let mut updated = SelectionState::resolve_for(
            current,
            selection.anchor,
            selection.preferred_role,
            selection.selected_frame,
        );
        updated.restore_layer(selection, current);
        let keep_inspector = stable_prefix
            && !header_changed
            && !(packet_changed && current.format.layout() == analyzer_core::RecordLayout::Samples)
            && updated
                .inspect_root(current)
                .zip(self.inspect_view.as_ref())
                .is_some_and(|(root, view)| {
                    root.target == view.target && root.backing == view.backing
                });
        if keep_inspector {
            updated.selected_node_id = selection.selected_node_id;
            updated.set_cursor(selection.selected_byte_offset, selection.bit_offset);
        }
        self.stage_data = project_stage_data(self.playback, current, updated.stage_anchor());
        let pin = (!keep_inspector)
            .then(|| self.current_position().field)
            .flatten();
        self.selection = updated;
        self.filter.update_cursor(self.selection.selected_frame);
        if !keep_inspector {
            self.refresh_inspect_view();
            if let Some(field) = pin {
                // Restoring a field is not a new user navigation. Keep
                // follow and any suspended A/B follow preference intact.
                let live = std::mem::take(&mut self.live);
                self.restore_field(&field);
                self.live = live;
            }
        }
        if frame_changed
            && matches!(
                self.stage_data,
                StageDataKind::Video { .. } | StageDataKind::Audio { .. }
            )
        {
            // Even a decode already in flight must not publish a pre-loss result.
            self.pending_decode_frame = None;
            self.decode_summary = None;
            self.decoded_audio_frame = None;
        }
        self.request_selected_decode()
    }

    fn replace_snapshot(&mut self, prepared: PreparedSession) -> bool {
        let PreparedSession {
            session,
            projection,
        } = prepared;
        if session.revision <= self.session.revision
            || session.frames.len() < self.session.frames.len()
            || session.packets.len() < self.session.packets.len()
            || session.transport.len() < self.session.transport.len()
            || session.signaling.len() < self.session.signaling.len()
        {
            return false;
        }
        let selected = self.selection.selected_frame;
        if let Some(prepared) = projection {
            self.timeline_model = prepared.timeline;
            self.filter.install(&session, prepared.filter, selected);
        } else {
            self.timeline_model.append(&session);
            self.filter
                .append(&session, self.session.frames.len(), selected);
        }
        self.selection.analysis = self.selection.analysis.and_then(|key| {
            (session.source_id == key.source && session.extends_revision(key.revision))
                .then(|| session.analysis_key(key.view, key.entity))
                .flatten()
                .filter(|new| new.track == key.track)
        });
        self.session = session;
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_inputs::{
        ByteSource, FrameId, FrameKind, PacketId, SessionBuilder, SessionOrigin, demo,
        ingest::{self, IngestDraft},
    };

    use crate::{
        AnalysisView, AppCommand, AppEvent, FilterPreset, SessionId, WorkspaceEngine,
        build_timeline_model,
    };

    /// Real FLV records with independently controlled capture and presentation clocks.
    struct Capture {
        source: ByteSource,
        samples: IngestDraft,
        draft: IngestDraft,
        builder: SessionBuilder,
    }

    impl Capture {
        fn new() -> Self {
            let source = ByteSource::from_bytes("capture.flv", demo::build_demo_flv_bytes());
            let samples = ingest::flv::ingest_flv(&source).unwrap();
            let draft = IngestDraft {
                tracks: samples.tracks.clone(),
                container_header_range: Some(0..9),
                ..Default::default()
            };
            Self {
                source,
                samples,
                draft,
                builder: SessionBuilder::new(
                    analyzer_inputs::formats::FLV,
                    SessionOrigin::Reconstructed,
                ),
            }
        }

        fn push(&mut self, kind: FrameKind, dts: i64, duration: Option<i64>, arrival: i64) {
            let mut frame = self
                .samples
                .frames
                .iter()
                .find(|f| f.kind == kind && !f.packet_ids.is_empty())
                .unwrap()
                .clone();
            let mut packet = self.samples.packets[frame.packet_ids[0].0 as usize].clone();
            frame.index = self.draft.frames.len();
            frame.id = FrameId(frame.index as u32);
            frame.dts_ms = dts;
            frame.pts_ms = dts + frame.cts_ms;
            frame.duration_ms = duration;
            frame.sub_units.clear();
            packet.index = self.draft.packets.len();
            packet.id = PacketId(packet.index as u32);
            packet.frame_id = Some(frame.id);
            packet.arrival_us = arrival;
            frame.packet_ids = vec![packet.id];
            self.draft.frames.push(frame);
            self.draft.packets.push(packet);
        }

        fn snapshot(&mut self) -> AnalysisSession {
            self.builder
                .snapshot_appended(self.source.clone(), &mut self.draft)
                .unwrap()
        }

        fn open(&mut self) -> SessionState {
            SessionState::new(SessionId(1), "capture".into(), None, true, self.snapshot()).0
        }

        fn append_to(&mut self, tab: &mut SessionState) {
            let previous = tab.filter.revision;
            let update = tab.live_snapshot_base().prepare(Arc::new(self.snapshot()));
            assert!(update.projection.is_none(), "unexpected full rebuild");
            tab.apply_live_snapshot(update, false, false);
            assert_eq!(tab.filter.append_base_revision(), Some(previous));
            assert_equivalent(tab);
        }
    }

    #[test]
    fn pinned_explanations_survive_an_append_and_a_stop_without_new_media() {
        use analyzer_core::{CaptureBoundary, CaptureEnd, CaptureUsage, SourceId};

        let mut live = Capture::new();
        let frame = FrameId(11);
        let end = live.samples.frames[frame.0 as usize + 1].byte_range.start;
        let prefix =
            ByteSource::from_bytes("capture.flv", live.source.slice_bytes(0..end).unwrap());
        let mut initial = ingest::flv::ingest_flv(&prefix).unwrap();
        let first = live
            .builder
            .snapshot_appended(prefix, &mut initial)
            .unwrap();
        let mut tab = SessionState::new(SessionId(1), "capture".into(), None, true, first).0;
        tab.trace_frame(frame, false);
        let (field, lengths) = tab.damaged_length().unwrap();
        assert_eq!(lengths.missing_bytes.value, 60);
        let original = tab.inspect_view.clone().unwrap();
        let context = tab.prefix_context(field).unwrap();
        let clock = |tab: &SessionState| {
            let view = tab.inspect_view.as_ref().unwrap();
            view.tree
                .nodes
                .iter()
                .find_map(|n| view.composition_clock(&tab.session, frame, n.id))
                .unwrap()
        };
        let initial_clock = clock(&tab);
        let byte = original.tree.get(field).unwrap().span.byte_range().start;
        assert_eq!(tab.select_local_position(byte, Some(3)), Some(field));
        let pin = tab.current_position();
        let verify = |tab: &SessionState| {
            assert_eq!(tab.current_position(), pin);
            assert_eq!(tab.damaged_length(), Some((field, lengths)));
            assert_eq!(tab.prefix_context(field).unwrap(), context);
            assert_eq!(clock(tab), initial_clock);
        };

        live.draft = live.samples.clone();
        let records = live.draft.packets.len();
        live.draft.capture = Some(CaptureBoundary {
            usage: CaptureUsage {
                bytes: live.source.len(),
                records,
                limits: Default::default(),
            },
            accepted_inputs: records,
            first_rejected: None,
            end: None,
        });
        let appended = live.snapshot();
        assert!(appended.extends_revision(tab.session.revision));
        let mut uncertified = tab.session.as_ref().clone();
        uncertified.revision = appended.revision;
        assert!(original.damaged_length(&uncertified, frame).is_none());
        // Foreign sessions may certify exactly the same revision numbers.
        let mut foreign = appended.clone();
        foreign.source_id = SourceId::allocate();
        assert!(original.damaged_length(&foreign, frame).is_none());
        assert!(original.prefix_context(&foreign, frame, field).is_none());
        tab.apply_live_snapshot(PreparedSession::new(foreign), true, false);
        assert!(tab.live.is_live);
        assert!(original.belongs_to(&tab.session));

        let prepared = tab.live_snapshot_base().prepare(Arc::new(appended));
        tab.apply_live_snapshot(prepared, false, false);
        assert!(Arc::ptr_eq(&original, tab.inspect_view.as_ref().unwrap()));
        assert!(!original.belongs_to(&tab.session));
        verify(&tab);

        tab.live.stop();
        live.draft.capture.as_mut().unwrap().end = Some(CaptureEnd::StopRequested);
        let last = live
            .builder
            .snapshot_final(live.source, &mut live.draft)
            .unwrap();
        let prepared = tab.live_snapshot_base().prepare(Arc::new(last));
        tab.apply_live_snapshot(prepared, true, false);
        assert_eq!(
            tab.session.capture.unwrap().end,
            Some(CaptureEnd::StopRequested)
        );
        verify(&tab);
    }

    #[test]
    fn pinned_http_tree_keeps_mounted_amf_and_hex_selection_as_more_packets_arrive() {
        use analyzer_inputs::{HttpPartKind, TransportEvent, TransportId, WireRecord};
        let mut live = Capture::new();
        let media = 13..live.source.len();
        let id = TransportId(0);
        live.draft.transport.push(TransportEvent {
            id,
            index: 0,
            timestamp_us: 0,
            direction: "Rx".into(),
            protocol: "HTTP".into(),
            summary: "Body".into(),
            byte_range: 0..0,
            inspect_target: HttpPartKind::Body.wire().target,
            wire: Some(WireRecord {
                kind: HttpPartKind::Body.wire(),
                chunk_number: None,
                bytes: live.source.slice_bytes(media.clone()).unwrap(),
                data_range: 0..media.len(),
                media: vec![analyzer_core::WireMediaMapping {
                    wire_start: 0,
                    source: media,
                }],
            }),
        });
        live.push(FrameKind::Script, 0, None, 0);
        let mut tab = live.open();
        tab.select_anchor(EntityAnchor::Transport(id), true);
        let view = tab.inspect_view.clone().unwrap();
        let packet = view.tree.find_by_path("body.packet[0]").unwrap().id;
        assert!(!tab.visible_syntax_nodes().contains(&packet));
        tab.toggle_path_collapsed(view.target, "body".into());
        assert!(tab.visible_syntax_nodes().contains(&packet));
        assert!(tab.expand_syntax_node(packet));
        let view = tab.inspect_view.clone().unwrap();
        let text = view
            .tree
            .find_by_path("script_data.value[0].string")
            .unwrap();
        let byte = text.span.byte_range().start + 1;
        assert_eq!(tab.select_byte_offset(byte), Some(text.id));
        live.push(FrameKind::VideoKey, 0, None, 1);
        live.append_to(&mut tab);
        let updated = tab.inspect_view.as_ref().unwrap();
        assert!(view.tree.find_by_path("body.packet[1]").is_none());
        assert!(updated.tree.find_by_path("body.packet[1]").is_some());
        assert_eq!(updated.tree.get(text.id), Some(text));
        assert_eq!(tab.selection.selected_node_id, Some(text.id));
        assert_eq!(tab.selection.selected_byte_offset, Some(byte));
        assert!(tab.visible_syntax_nodes().contains(&text.id));
        tab.set_analysis_view(AnalysisView::Bitstream);
        let pinned = tab.current_position();
        tab.open_in_view(AnalysisView::Video, EntityAnchor::Frame(FrameId(1)));
        tab.navigate_back();
        assert_eq!(tab.current_position(), pinned);
        assert_eq!(tab.selection.selected_byte_offset, Some(byte));
        live.builder.mark_prefix_changed();
        let replay = tab.live_snapshot_base().prepare(Arc::new(live.snapshot()));
        tab.apply_live_snapshot(replay, false, false);
        assert!(tab.inspect_view.as_ref().unwrap().belongs_to(&tab.session));
        assert_eq!(tab.current_position(), pinned);
        tab.toggle_path_collapsed(view.target, "body".into());
        assert_eq!(tab.selection.selected_node_id, view.transport_payload());
        assert!(!tab.visible_syntax_nodes().contains(&text.id));
    }

    #[test]
    fn media_views_follow_their_own_tail_until_navigation_pins_the_capture() {
        let mut live = Capture::new();
        live.push(FrameKind::VideoKey, 0, Some(33), 0);
        live.push(FrameKind::Audio, 5, Some(21), 1);
        let mut tab = live.open();
        tab.set_analysis_view(AnalysisView::Audio);
        assert!(tab.live.following);
        assert_eq!(tab.selection.selected_frame, Some(FrameId(1)));
        live.push(FrameKind::VideoDelta, 33, Some(33), 2);
        live.append_to(&mut tab);
        assert_eq!(tab.selection.selected_frame, Some(FrameId(1)));
        live.push(FrameKind::Audio, 26, Some(21), 3);
        live.append_to(&mut tab);
        assert_eq!(tab.selection.selected_frame, Some(FrameId(3)));
        tab.step_frame(-1);
        assert!(!tab.live.following);
        assert_eq!(tab.selection.selected_frame, Some(FrameId(1)));
        live.push(FrameKind::Audio, 47, Some(21), 4);
        live.append_to(&mut tab);
        assert_eq!(tab.selection.selected_frame, Some(FrameId(1)));
        tab.set_live_follow(true);
        assert_eq!(tab.selection.selected_frame, Some(FrameId(4)));
        tab.set_analysis_view(AnalysisView::Video);
        assert_eq!(tab.selection.selected_frame, Some(FrameId(2)));
    }

    #[test]
    fn media_gap_keeps_the_requested_instant_and_never_decodes_a_neighbor_implicitly() {
        let mut live = Capture::new();
        live.push(FrameKind::VideoKey, 0, Some(33), 0);
        live.push(FrameKind::Audio, 5, Some(21), 1);
        live.push(FrameKind::VideoDelta, 33, Some(33), 2);
        live.push(FrameKind::Audio, 38, Some(21), 3);
        // The synthetic video tags carry a 33 ms composition delay. Isolate
        // gaps at presentation instants 0 and 33 ms in this fixture.
        for frame in &mut live.draft.frames {
            frame.pts_ms = frame.dts_ms;
            frame.cts_ms = 0;
        }
        let mut tab = live.open();
        tab.set_live_follow(false);
        for (index, nearest) in [(0, 1), (2, 3)] {
            tab.select_anchor(EntityAnchor::Frame(FrameId(index)), true);
            tab.set_analysis_view(AnalysisView::Video);
            let saved = tab.current_position();
            let before = tab.decode_gen;
            assert!(tab.set_analysis_view(AnalysisView::Audio).is_empty());
            assert!(tab.media_gap());
            assert_eq!(tab.selection.selected_frame, Some(FrameId(index)));
            assert_eq!(
                tab.gap_neighbors(),
                [(index == 2).then_some(FrameId(1)), Some(FrameId(nearest))]
            );
            assert_eq!(tab.decode_gen, before);
            tab.navigate_back();
            assert_eq!(tab.current_position(), saved);
        }
    }

    fn assert_equivalent(tab: &SessionState) {
        assert_eq!(tab.timeline_model, build_timeline_model(&tab.session));
        let mut expected = tab.filter.query_only();
        expected.fill_rows(&tab.session, 0);
        expected.update_cursor(tab.selection.selected_frame);
        assert_eq!(tab.filter.visible_frame_ids, expected.visible_frame_ids);
        assert_eq!(tab.filter.filter_matches, expected.filter_matches);
        assert_eq!(tab.filter.filter_match_cursor, expected.filter_match_cursor);
        assert_eq!(tab.filter.tail(), expected.tail());
    }

    #[test]
    fn append_finalizes_positive_clock_intervals_and_preserves_diagnostics() {
        let mut live = Capture::new();
        let mut tab = live.open();
        assert!(tab.timeline_model.presentation.is_empty());
        live.push(FrameKind::VideoKey, 0, None, 1000);
        live.push(FrameKind::Audio, 7, None, 7000);
        live.append_to(&mut tab);
        assert_eq!(tab.timeline_model.frame_items[0].duration_us, None);
        assert_eq!(tab.timeline_model.packet_items[0].duration_us, Some(6000));
        assert_eq!(tab.timeline_model.packet_items[1].duration_us, None);
        // Capacity for the incoming batch lets us check that appending
        // keeps the previous allocation instead of rebuilding the list.
        tab.timeline_model.frame_items.reserve(2);
        let original_items = tab.timeline_model.frame_items.as_ptr();
        tab.set_filter_preset(FilterPreset::Errors);
        tab.toggle_filter_mode();
        let cached = tab.filter.revision;

        live.push(FrameKind::VideoDelta, 5, Some(2), 7300);
        live.draft.frames.last_mut().unwrap().is_corrupted = true;
        live.push(FrameKind::Audio, 8, Some(2), 7350);
        live.append_to(&mut tab);
        let tl = &tab.timeline_model;
        assert_eq!(tl.frame_items.as_ptr(), original_items);
        assert_eq!(tl.frame_items[0].duration_us, Some(5000));
        assert_eq!(tl.frame_items[1].duration_us, Some(1000));
        assert_eq!(
            tl.frame_items[0].bitrate_kbps(),
            Some(tl.frame_items[0].byte_len as f32 * 8.0 / 5.0)
        );
        assert_eq!(tl.packet_items[1].duration_us, Some(300));
        assert_eq!(tl.packet_items[2].duration_us, Some(50));
        assert!(tl.frame_items[2].is_corrupted);
        assert!(tl.frame_items[2].severity.is_some());
        assert!(tab.filter.filter_matches.contains(&FrameId(2)));

        live.push(FrameKind::VideoDelta, 9, None, 7400);
        live.push(FrameKind::Config, 10, None, 7500);
        live.push(FrameKind::VideoKey, 11, None, 7600);
        live.append_to(&mut tab);
        assert!(tab.timeline_model.frame_items[4].is_error_propagated);
        assert_eq!(tab.timeline_model.frame_items[2].duration_us, Some(2000));
        assert_eq!(tab.timeline_model.frame_items[4].duration_us, Some(2000));
        assert_eq!(
            tab.timeline_model.frame_items[5].category,
            crate::TimelineItemCategory::Config
        );
        assert!(tab.filter.has_stable_prefix_since(cached));
        assert!(!tab.filter.has_stable_prefix_since(cached - 1));
        tab.toggle_track_filter(tab.session.frames[1].track_id);
        assert!(!tab.filter.has_stable_prefix_since(cached));
        tab.toggle_filter_mode();
        tab.filter.quick_filter.only_keyframes = true;
        tab.recompute_visible_frames();
        live.push(FrameKind::VideoDelta, 8, None, 7200);
        live.push(FrameKind::Audio, 13, None, 7900);
        live.append_to(&mut tab);
        assert_eq!(tab.timeline_model.frame_items[6].duration_us, None);
        assert!(
            tab.filter
                .visible_frame_ids
                .iter()
                .all(|(id, _)| tab.session.frames[id.0 as usize].kind != FrameKind::Audio)
        );
    }

    #[test]
    fn packet_clock_rollback_cannot_create_a_positive_bitrate_or_touch_media() {
        let mut live = Capture::new();
        live.push(FrameKind::VideoKey, 0, None, 20_000);
        let mut tab = live.open();
        let selection = tab.selection.anchor;
        let decode_gen = tab.decode_gen;
        tab.timeline_model.packet_items.reserve(1);
        let original_items = tab.timeline_model.packet_items.as_ptr();
        let mut packet = live.draft.packets[0].clone();
        packet.index = 1;
        packet.id = PacketId(1);
        packet.frame_id = None;
        packet.arrival_us = 1_000;
        live.draft.packets.push(packet);
        live.append_to(&mut tab);
        let timeline = &tab.timeline_model;
        assert_eq!(timeline.packet_items[0].bitrate_kbps(), None);
        assert_eq!(timeline.packet_items.as_ptr(), original_items);
        assert_eq!(tab.selection.anchor, selection);
        assert_eq!(tab.decode_gen, decode_gen);
    }

    #[test]
    fn skipped_and_stale_revisions_are_isolated_between_live_tabs() {
        let (mut engine, _) = WorkspaceEngine::new(vec![]);
        let mut open = |live: &mut Capture| {
            let effects = engine.reduce(AppCommand::StartLiveCapture {
                url: "https://example.test/live".into(),
                protocol: Some(analyzer_inputs::protocols::HTTP_FLV),
                strip_transport: false,
            });
            let AppEffect::StartLiveCapture { task_id, .. } = effects[0] else {
                panic!()
            };
            engine.apply_event(AppEvent::LiveSessionStarted {
                task_id,
                title: "live".into(),
                session: PreparedSession::new(live.snapshot()),
            });
            engine.active_tab
        };
        let mut a = Capture::new();
        let mut b = Capture::new();
        let first = open(&mut a);
        let other = open(&mut b);
        engine.reduce(AppCommand::SwitchTab(first));
        engine.reduce(AppCommand::ToggleQuickVideo);
        engine.reduce(AppCommand::ToggleFilterMode);
        let base = engine.active_tab().live_snapshot_base();
        a.push(FrameKind::VideoKey, 0, None, 100);
        let late = base.prepare(Arc::new(a.snapshot()));
        assert!(late.projection.is_none());
        engine.reduce(AppCommand::ToggleLivePause);
        engine.apply_event(AppEvent::LiveSnapshot {
            session_id: first,
            session: late.clone(),
        });
        assert!(engine.active_tab().timeline_model.frame_items.is_empty());
        engine.reduce(AppCommand::ToggleLivePause);
        a.push(FrameKind::Audio, 10, None, 110);
        let replacement = engine
            .active_tab()
            .live_snapshot_base()
            .prepare(Arc::new(a.snapshot()));
        assert_eq!(
            replacement
                .projection
                .as_ref()
                .unwrap()
                .filter
                .visible_frame_ids
                .len(),
            1
        );
        // A user edit after scheduling a full replacement must win over its prepared rows.
        engine.reduce(AppCommand::ClearFilter);
        engine.reduce(AppCommand::SwitchTab(other));
        engine.apply_event(AppEvent::LiveSnapshot {
            session_id: first,
            session: replacement,
        });
        engine.apply_event(AppEvent::LiveSnapshot {
            session_id: first,
            session: late.clone(),
        });
        engine.apply_event(AppEvent::LiveSnapshot {
            session_id: other,
            session: late,
        });
        let tab = engine.tab_by_id(first).unwrap();
        assert_eq!(tab.filter.append_base_revision(), None);
        assert_eq!(tab.filter.visible_frame_ids.len(), 2);
        assert_equivalent(tab);
        assert_eq!(engine.active_tab, other);
        assert!(engine.active_tab().session.frames.is_empty());

        b.push(FrameKind::Audio, 45, None, 10);
        let update = engine
            .active_tab()
            .live_snapshot_base()
            .prepare(Arc::new(b.snapshot()));
        engine.apply_event(AppEvent::LiveSnapshot {
            session_id: other,
            session: update,
        });
        assert_eq!(engine.active_tab().session.frames.len(), 1);
        assert_equivalent(engine.active_tab());
        let terminal = engine
            .active_tab()
            .live_snapshot_base()
            .prepare(engine.active_tab().session.clone());
        assert!(terminal.projection.is_none());
        engine.apply_event(AppEvent::LiveEnded {
            session_id: other,
            session: terminal,
        });
        assert!(!engine.active_tab().live.is_live);
    }

    #[test]
    fn large_batch_and_late_loss_use_prepared_replacements() {
        let mut live = Capture::new();
        live.push(FrameKind::VideoKey, 0, None, 0);
        let mut tab = live.open();
        for i in 1..=MAX_INLINE_RECORDS {
            live.push(FrameKind::Audio, i as i64, None, i as i64 * 1000);
        }
        let batch = tab.live_snapshot_base().prepare(Arc::new(live.snapshot()));
        assert!(batch.projection.is_some());
        tab.apply_live_snapshot(batch, false, false);
        assert_equivalent(&tab);
        live.draft.frames[0].is_corrupted = true;
        live.builder.reset_diagnostics();
        let replay = tab.live_snapshot_base().prepare(Arc::new(live.snapshot()));
        assert!(replay.projection.is_some());
        tab.apply_live_snapshot(replay, false, false);
        assert!(tab.timeline_model.frame_items[0].is_corrupted);
        assert!(tab.live.following);
        assert_eq!(tab.filter.append_base_revision(), None);
        assert_equivalent(&tab);
    }

    #[test]
    fn a_second_loss_refreshes_a_pinned_frame_even_if_already_damaged() {
        let mut live = Capture::new();
        live.push(FrameKind::VideoKey, 0, None, 0);
        for i in 1..=3 {
            live.push(FrameKind::VideoDelta, i * 33, None, i * 33_000);
        }
        live.draft.frames[1].is_corrupted = true;
        let mut tab = live.open();
        tab.select_anchor(EntityAnchor::Frame(FrameId(3)), true);
        let generation = tab.decode_gen;
        live.draft.frames[2].is_corrupted = true;
        live.builder.reset_diagnostics();
        let next = live.snapshot();
        assert_eq!(tab.session.frames[3], next.frames[3]);
        let prepared = tab.live_snapshot_base().prepare(Arc::new(next));
        tab.apply_live_snapshot(prepared, false, false);
        assert_ne!(tab.decode_gen, generation);
    }

    #[test]
    fn loss_before_a_cra_invalidates_a_pinned_leading_picture() {
        let stream = include_bytes!("../../../decode/tests/open_gop.h265");
        let source = ByteSource::from_bytes("live.h265", stream.as_slice().into());
        let mut draft = ingest::annexb::ingest_annexb(&source, true).unwrap();
        let mut builder = SessionBuilder::new(
            analyzer_inputs::formats::HEVC_ANNEX_B,
            SessionOrigin::LiveTransport,
        );
        let first = builder
            .snapshot_appended(source.clone(), &mut draft)
            .unwrap();
        let rasl = FrameId(12);
        assert!(!first.picture_references(rasl).unwrap().skipped_rasl());
        let mut tab = SessionState::new(SessionId(1), "live".into(), None, true, first).0;
        tab.set_live_follow(false);
        tab.select_anchor(EntityAnchor::Frame(rasl), true);
        let generation = tab.decode_gen;

        draft.frames[4].is_corrupted = true;
        builder.reset_diagnostics();
        let next = builder.snapshot_appended(source, &mut draft).unwrap();
        assert_eq!(tab.session.frame(rasl), next.frame(rasl));
        assert_eq!(
            tab.session.nearest_keyframe_before(rasl),
            next.nearest_keyframe_before(rasl)
        );
        assert!(next.picture_references(rasl).unwrap().skipped_rasl());
        let replay = tab.live_snapshot_base().prepare(Arc::new(next));
        tab.apply_live_snapshot(replay, false, false);
        assert_eq!(tab.selection.selected_frame, Some(rasl));
        assert_ne!(tab.decode_gen, generation);
    }

    #[test]
    fn pinned_header_and_audio_stage_refresh_across_appends() {
        let mut live = Capture::new();
        let mut bytes = demo::build_demo_flv_bytes().to_vec();
        bytes[4] = 1;
        live.source = ByteSource::from_bytes("one-track.flv", bytes.clone().into());
        let mut tab = live.open();
        tab.set_live_follow(false);
        let before = tab.inspect_view.clone().unwrap();
        assert_eq!(before.raw_bytes[4], 1);
        bytes[4] = 5;
        live.source = ByteSource::from_bytes("two-tracks.flv", bytes.into());
        live.push(FrameKind::Audio, 2, None, 2000);
        live.append_to(&mut tab);
        let after = tab.inspect_view.as_ref().unwrap();
        assert_eq!(after.raw_bytes[4], 5);
        assert!(!Arc::ptr_eq(&before, after));
        assert_eq!(
            tab.stage_data,
            project_stage_data(
                Default::default(),
                &tab.session,
                EntityAnchor::ContainerHeader
            )
        );

        tab.select_anchor(EntityAnchor::Frame(FrameId(0)), true);
        let generation = tab.decode_gen;
        tab.apply_audio_decoded(FrameId(0), generation);
        let view = tab.inspect_view.clone().unwrap();
        live.push(FrameKind::Audio, 20, None, 20_000);
        live.push(FrameKind::VideoKey, 17, None, 21_000);
        live.append_to(&mut tab);
        assert!(Arc::ptr_eq(&view, tab.inspect_view.as_ref().unwrap()));
        assert_eq!(
            tab.stage_data,
            project_stage_data(Default::default(), &tab.session, tab.selection.anchor)
        );
        let StageDataKind::Audio {
            av_offset_ms,
            nearest_video,
            ..
        } = &tab.stage_data
        else {
            panic!()
        };
        assert_eq!(tab.decode_gen, generation);
        assert_eq!(tab.decoded_audio_frame, Some(FrameId(0)));
        assert!(tab.pending_decode_frame.is_none());
        assert_eq!(*nearest_video, Some(FrameId(2)));
        assert_eq!(
            *av_offset_ms,
            Some(tab.session.frames[0].pts_ms - tab.session.frames[2].pts_ms)
        );
    }
}
