pub mod command;
pub mod engine;
pub mod session_state;
pub mod types;

pub use command::{AppCommand, AppEffect, AppEvent};
pub use engine::WorkspaceEngine;
pub use session_state::SessionState;
pub use types::{
    DecodeGen, DecodeSummary, FilterPreset, FrontendCapabilities, InspectorDataMode, InspectorTab,
    ListViewTab, NavEntry, NavHistory, OverlayState, ScrollRequest, ScrollTarget, SessionId,
    SessionSlot, SyncLink, SyncMode, TaskId, TimelineAxisMode, TimelineCurveOverlay,
    TimelineDimension, TimelineTypeFilter, WorkspaceMode,
};

#[cfg(test)]
mod tests {
    use analyzer_core::{AnalysisSession, EntityAnchor, FrameKind, LayerRole, ViewTarget, demo};

    use super::*;

    fn make_demo_engine() -> WorkspaceEngine {
        let s1 = AnalysisSession::from_bytes("a.flv", demo::build_demo_flv_bytes(), None)
            .expect("demo a");
        let s2 = AnalysisSession::from_bytes("b.flv", demo::build_demo_flv_bytes(), None)
            .expect("demo b");
        let (engine, _) = WorkspaceEngine::new(
            vec![
                ("a.flv".to_owned(), None, s1),
                ("b.flv".to_owned(), None, s2),
            ],
            FrontendCapabilities::gpui(),
        );
        engine
    }

    #[test]
    fn engine_nav_history_and_step_filter_match() {
        let mut engine = make_demo_engine();

        // Record selection jump -> back -> forward preserves anchor and emits DecodeFrame for video
        let first_frame = engine.active_tab().selected_frame.unwrap();
        let next_key = engine
            .active_tab()
            .session
            .frames
            .iter()
            .rfind(|f| f.kind == FrameKind::VideoKey)
            .unwrap()
            .id;

        if next_key != first_frame {
            let eff = engine.reduce(AppCommand::SelectAnchor(EntityAnchor::Frame(next_key)));
            assert!(eff.iter().any(
                |e| matches!(e, AppEffect::DecodeFrame { frame_id, .. } if *frame_id == next_key)
            ));
            assert!(engine.active_tab().nav_history.can_back());

            engine.reduce(AppCommand::NavigateBack);
            assert_eq!(engine.active_tab().selected_frame, Some(first_frame));
            assert!(engine.active_tab().nav_history.can_forward());

            engine.reduce(AppCommand::NavigateForward);
            assert_eq!(engine.active_tab().selected_frame, Some(next_key));
        }

        // Filter keyframes & step matches with wrap-around
        engine.reduce(AppCommand::ApplyFilterPreset(FilterPreset::Keyframes));
        let match_count = engine.active_tab().filter_matches.len();
        assert!(match_count >= 1);
        engine.reduce(AppCommand::StepFilterMatch { forward: true });
        assert!(engine.active_tab().filter_match_cursor.is_some());
        engine.reduce(AppCommand::StepFilterMatch { forward: false });
        assert!(engine.active_tab().filter_match_cursor.is_some());
    }

    #[test]
    fn engine_sync_link_locksteps_secondary_tab_and_drops_stale_decode() {
        let mut engine = make_demo_engine();

        // Enable SyncLink on FrameIndex
        engine.reduce(AppCommand::SetSecondaryTab(Some(1)));
        engine.reduce(AppCommand::SetSyncLink(SyncLink {
            mode: SyncMode::FrameIndex,
            locked: true,
        }));

        let target_idx = (engine.tabs[0].session.frames.len() - 1).min(3);
        let fid = engine.tabs[0].session.frames[target_idx].id;
        let eff = engine.reduce(AppCommand::SelectAnchor(EntityAnchor::Frame(fid)));
        assert_eq!(engine.tabs[1].selected_frame, Some(fid));

        // Verify stale DecodeGen is ignored while fresh DecodeGen applies
        let cur_gen = engine.tabs[0].decode_gen;
        assert!(cur_gen.0 >= 1);
        let stale = DecodeSummary {
            session_id: engine.tabs[0].id,
            frame_id: fid,
            decode_gen: DecodeGen(cur_gen.0 - 1),
            width: 320,
            height: 240,
            corrupted: false,
            error: None,
        };
        engine.apply_event(AppEvent::FrameDecoded(stale));
        assert!(engine.tabs[0].decode_summary.is_none());

        let fresh = DecodeSummary {
            session_id: engine.tabs[0].id,
            frame_id: fid,
            decode_gen: cur_gen,
            width: 640,
            height: 360,
            corrupted: false,
            error: None,
        };
        engine.apply_event(AppEvent::FrameDecoded(fresh));
        assert_eq!(engine.tabs[0].decoded_dimensions(), Some((640, 360)));
        assert!(eff.iter().any(|e| matches!(e, AppEffect::Scroll(_))));
    }

    #[test]
    fn engine_semantic_action_and_watch_delta() {
        let mut engine = make_demo_engine();
        engine.reduce(AppCommand::ExecuteSemanticAction(ViewTarget::SelectLayer(
            LayerRole::Container,
        )));
        assert_eq!(engine.active_tab().preferred_role, LayerRole::Container);

        engine.reduce(AppCommand::ExecuteSemanticAction(ViewTarget::ApplyFilter(
            "frame.type == \"key\"".to_owned(),
        )));
        assert_eq!(engine.active_tab().filter_input, "frame.type == \"key\"");
        assert!(engine.active_tab().filter_error.is_none());

        // Selecting a config frame then stepping snapshots watched syntax fields
        let cfg_fid = engine
            .active_tab()
            .session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::Config)
            .unwrap()
            .id;
        engine.reduce(AppCommand::SelectAnchor(EntityAnchor::Frame(cfg_fid)));
        engine.reduce(AppCommand::StepFrame(1));
        assert!(!engine.active_tab().prev_watch_values.is_empty());

        // Timeline dimension, category filter, and curve overlay commands
        engine.reduce(AppCommand::SetTimelineDimension(TimelineDimension::Packets));
        assert_eq!(
            engine.active_tab().timeline_dimension,
            TimelineDimension::Packets
        );
        engine.reduce(AppCommand::ToggleTimelineCategory(
            analyzer_core::TimelineItemCategory::Audio,
        ));
        assert!(!engine.active_tab().timeline_type_filter.audio);
        engine.reduce(AppCommand::SetTimelineCurve(
            TimelineCurveOverlay::BitrateKbps,
        ));
        assert_eq!(
            engine.active_tab().timeline_curve,
            TimelineCurveOverlay::BitrateKbps
        );
    }

    #[test]
    fn engine_track_filter_and_mark_range() {
        let mut engine = make_demo_engine();
        let total_frames = engine.active_tab().visible_frame_ids.len();
        let video_tid = engine
            .active_tab()
            .session
            .tracks
            .iter()
            .find(|t| t.kind == analyzer_core::TrackKind::Video)
            .expect("demo has video track")
            .id;

        // Toggling video track hides all frames belonging to that track even in Highlight mode.
        engine.reduce(AppCommand::ToggleTrackFilter(video_tid));
        let hidden_vis = &engine.active_tab().visible_frame_ids;
        assert!(hidden_vis.len() < total_frames);
        assert!(hidden_vis.iter().all(|(fid, _)| {
            engine
                .active_tab()
                .session
                .frame(*fid)
                .is_some_and(|f| f.track_id != video_tid)
        }));

        // ClearFilter restores hidden tracks too.
        engine.reduce(AppCommand::ClearFilter);
        assert!(engine.active_tab().hidden_tracks.is_empty());
        assert_eq!(engine.active_tab().visible_frame_ids.len(), total_frames);

        // Explicit SetMarkIn / SetMarkOut / SetMarkRange normalization
        engine.reduce(AppCommand::SetMarkIn(5));
        engine.reduce(AppCommand::SetMarkOut(2));
        assert_eq!(engine.active_tab().normalized_mark_range(), Some((2, 5)));

        engine.reduce(AppCommand::SetMarkRange(Some((4, 1))));
        assert_eq!(engine.active_tab().normalized_mark_range(), Some((1, 4)));

        engine.reduce(AppCommand::SetMarkRange(None));
        assert_eq!(engine.active_tab().normalized_mark_range(), None);
    }

    #[test]
    fn engine_select_stream_byte_offset_jumps_across_entities() {
        let mut engine = make_demo_engine();

        // Clicking byte 0 inside FLV header switches anchor to ContainerHeader and selects node
        engine.reduce(AppCommand::SelectStreamByteOffset(0));
        assert_eq!(engine.active_tab().anchor, EntityAnchor::ContainerHeader);
        assert!(engine.active_tab().selected_node_id.is_some());

        // Clicking inside a later packet/frame jumps to that entity
        let later_pkt = engine.active_tab().session.packets.last().unwrap().clone();
        let target_byte = later_pkt.byte_range.start;
        engine.reduce(AppCommand::SelectStreamByteOffset(target_byte));
        assert_eq!(engine.active_tab().selected_frame, later_pkt.frame_id);
        assert!(engine.active_tab().selected_node_id.is_some());

        // Packet / Signaling expand toggles
        engine.reduce(AppCommand::ToggleExpandedPacket(later_pkt.id));
        assert_eq!(engine.active_tab().expanded_packet, Some(later_pkt.id));
        engine.reduce(AppCommand::ToggleExpandedPacket(later_pkt.id));
        assert_eq!(engine.active_tab().expanded_packet, None);
    }
}
