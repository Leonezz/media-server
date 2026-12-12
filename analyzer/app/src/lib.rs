pub mod projection;
pub use projection::*;
pub mod command;
pub mod engine;
pub mod session_state;
pub mod types;

pub use command::{AppCommand, AppEffect, AppEvent};
pub use engine::WorkspaceEngine;
pub use session_state::{
    FilterState, LiveSnapshotBase, LiveState, NavigationState, PreparedSession, SelectionState,
    SessionState,
};
pub use types::{
    DecodeGen, DecodeSummary, FilterPreset, FrontendCapabilities, InspectorDataMode, InspectorTab,
    ListViewTab, NavEntry, NavHistory, OverlayState, ScrollRequest, ScrollTarget, SessionId,
    SessionSlot, SyncLink, SyncMode, TaskId, TimelineAxisMode, TimelineCurveOverlay,
    TimelineDimension, TimelineTypeFilter, TransportView, WorkspaceMode,
};

#[cfg(test)]
mod tests {
    use analyzer_core::{AnalysisSession, EntityAnchor, FrameKind, LayerRole, demo};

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
        let first_frame = engine.active_tab().selection.selected_frame.unwrap();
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
            assert!(engine.active_tab().navigation.history.can_back());

            engine.reduce(AppCommand::NavigateBack);
            assert_eq!(
                engine.active_tab().selection.selected_frame,
                Some(first_frame)
            );
            assert!(engine.active_tab().navigation.history.can_forward());

            engine.reduce(AppCommand::NavigateForward);
            assert_eq!(engine.active_tab().selection.selected_frame, Some(next_key));
        }

        // Filter keyframes & step matches with wrap-around
        engine.reduce(AppCommand::ApplyFilterPreset(FilterPreset::Keyframes));
        let match_count = engine.active_tab().filter.filter_matches.len();
        assert!(match_count >= 1);
        engine.reduce(AppCommand::StepFilterMatch { forward: true });
        assert!(engine.active_tab().filter.filter_match_cursor.is_some());
        engine.reduce(AppCommand::StepFilterMatch { forward: false });
        assert!(engine.active_tab().filter.filter_match_cursor.is_some());
    }

    #[test]
    fn syntax_navigation_follows_visible_rows_and_reveals_watched_fields() {
        let mut engine = make_demo_engine();
        let view = engine.active_tab().inspect_view.clone().unwrap();
        let field = view.tree.find_by_path("tag_type").unwrap();
        let parent = field.parent.unwrap();
        let fold = AppCommand::TogglePathCollapsed {
            target: view.target,
            path: view.tree.node_path(parent),
        };
        engine.reduce(AppCommand::SelectSyntaxNode(field.id));
        engine.reduce(fold.clone());
        let tab = engine.active_tab();
        assert_eq!(tab.selection.selected_node_id, Some(parent));
        let visible = tab.visible_syntax_nodes();
        assert!(!visible.contains(&field.id));
        let i = visible.iter().position(|&id| id == parent).unwrap();
        engine.reduce(AppCommand::StepSyntaxNode { forward: true });
        assert_eq!(
            engine.active_tab().selection.selected_node_id,
            Some(visible[i + 1])
        );
        engine.reduce(AppCommand::StepSyntaxNode { forward: false });
        assert_eq!(engine.active_tab().selection.selected_node_id, Some(parent));
        assert!(
            !engine
                .active_tab()
                .visible_syntax_nodes()
                .contains(&field.id)
        );
        for _ in 0..2 {
            let effects = engine.reduce(AppCommand::SelectSyntaxNode(field.id));
            assert!(
                matches!(effects.as_slice(), [AppEffect::Scroll(ScrollRequest {
                target: ScrollTarget::SyntaxNode(id), ..
            })] if *id == field.id)
            );
            assert!(
                engine
                    .active_tab()
                    .visible_syntax_nodes()
                    .contains(&field.id)
            );
        }
    }

    #[test]
    fn script_frames_and_packets_reveal_the_same_amf_field_and_bytes() {
        let mut engine = make_demo_engine();
        let session = &engine.active_tab().session;
        assert!(session.signaling.is_empty());
        let script = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::Script)
            .unwrap();
        for anchor in [
            EntityAnchor::Frame(script.id),
            EntityAnchor::Packet(script.packet_ids[0]),
        ] {
            engine.reduce(AppCommand::SelectAnchor(anchor));
            let view = engine.active_tab().inspect_view.clone().unwrap();
            let text = view
                .tree
                .find_by_path("script_data.value[0].string")
                .unwrap();
            let range = text.span.byte_range();
            assert_eq!(&view.raw_bytes[range.clone()], b"onMetaData");
            let script = view.tree.find_by_path("script_data").unwrap();
            engine.reduce(AppCommand::TogglePathCollapsed {
                target: view.target,
                path: view.tree.node_path(script.id),
            });
            assert!(
                !engine
                    .active_tab()
                    .visible_syntax_nodes()
                    .contains(&text.id)
            );
            engine.reduce(AppCommand::SelectByteOffset(range.start));
            let tab = engine.active_tab();
            assert_eq!(tab.selection.selected_node_id, Some(text.id));
            assert!(tab.visible_syntax_nodes().contains(&text.id));
        }
    }

    #[test]
    fn inspect_range_keeps_the_whole_scope_instead_of_its_first_bit() {
        let mut engine = make_demo_engine();
        let view = engine.active_tab().inspect_view.clone().unwrap();
        let range = view.tree.root().unwrap().span.byte_range();
        let inspect =
            |range| AppCommand::ExecuteSemanticAction(ViewTarget::InspectByteRange(range));
        assert!(engine.reduce(inspect(0..0)).is_empty());
        assert!(
            engine
                .reduce(inspect(0..view.raw_bytes.len() + 1))
                .is_empty()
        );
        assert_eq!(
            engine.active_tab().inspector_data_mode,
            InspectorDataMode::Auto
        );
        let effects = engine.reduce(inspect(range.clone()));
        let tab = engine.active_tab();
        assert_eq!(tab.inspector_data_mode, InspectorDataMode::ForceHex);
        let node = view
            .tree
            .get(tab.selection.selected_node_id.unwrap())
            .unwrap();
        assert_eq!(node.span.byte_range(), range);
        assert!(
            matches!(effects.as_slice(), [AppEffect::Scroll(ScrollRequest {
            target: ScrollTarget::HexByte(first), ..
        })] if *first == range.start)
        );
    }

    #[test]
    fn bit_click_selects_a_field_within_a_shared_byte_and_clears_on_navigation() {
        let mut engine = make_demo_engine();
        let view = engine.active_tab().inspect_view.clone().unwrap();
        let field = view.tree.find_by_path("tag_type").unwrap();
        let position = field.span.start;
        let offset = position.byte as usize;
        assert_ne!(position.bit, 0);
        engine.reduce(AppCommand::SelectByteOffset(offset));
        assert_ne!(
            engine.active_tab().selection.selected_node_id,
            Some(field.id)
        );
        engine.reduce(AppCommand::SelectBit(position));
        let selection = &engine.active_tab().selection;
        assert_eq!(selection.selected_node_id, Some(field.id));
        assert_eq!(selection.selected_byte_offset, Some(offset));
        for command in [
            AppCommand::SelectBit(wire_codec::BitPos::new(position.byte, 8)),
            AppCommand::SelectByteOffset(view.raw_bytes.len()),
            AppCommand::SelectSyntaxNode(wire_codec::NodeId(u32::MAX)),
        ] {
            assert!(engine.reduce(command).is_empty());
            assert_eq!(
                engine.active_tab().selection.selected_node_id,
                Some(field.id)
            );
        }
        engine.reduce(AppCommand::ClearSelection);
        assert!(engine.active_tab().selection.selected_node_id.is_none());
        assert!(engine.active_tab().selection.selected_byte_offset.is_none());
        engine.reduce(AppCommand::SelectBit(position));
        engine.reduce(AppCommand::StepFrame(1));
        assert!(engine.active_tab().selection.selected_byte_offset.is_none());
    }

    #[test]
    fn inspector_follows_explicit_drill_downs_and_stays_put_on_frame_steps() {
        let mut engine = make_demo_engine();
        let subunit = engine.active_tab().session.sub_units.first().unwrap().id;
        engine.reduce(AppCommand::StepProblem { forward: true });
        assert!(engine.active_tab().selection.selected_issue.is_some());
        assert_eq!(engine.active_tab().inspector_tab, InspectorTab::Problems);
        engine.reduce(AppCommand::StepFrame(1));
        assert_eq!(engine.active_tab().inspector_tab, InspectorTab::Problems);
        engine.reduce(AppCommand::SelectAnchor(EntityAnchor::SubUnit(subunit)));
        assert_eq!(engine.active_tab().inspector_tab, InspectorTab::SyntaxHex);
    }

    #[test]
    fn problem_navigation_visits_siblings_and_packet_only_issues_in_both_directions() {
        use analyzer_core::{DiagnosticId, DiagnosticIssue, DiagnosticSeverity, PacketId};

        let mut engine = make_demo_engine();
        let tab = engine.active_tab_mut();
        let frame = tab.selection.selected_frame.unwrap();
        let video = tab.session.frame(frame).unwrap().track_id;
        let session = std::sync::Arc::make_mut(&mut tab.session);
        session.diagnostics = Default::default();
        for (index, frame_id) in [Some(frame), Some(frame), None, None]
            .into_iter()
            .enumerate()
        {
            session.diagnostics.push(DiagnosticIssue {
                id: DiagnosticId(index as u32),
                code: format!("test-{index}"),
                severity: DiagnosticSeverity::Warning,
                title: String::new(),
                detail: String::new(),
                frame_id,
                packet_id: Some(PacketId(index as u32)),
                timestamp_ms: None,
            });
        }

        engine.reduce(AppCommand::SelectAnchor(EntityAnchor::Issue(DiagnosticId(
            0,
        ))));
        for (forward, expected) in [
            (true, 1),
            (true, 2),
            (true, 3),
            (true, 0),
            (false, 3),
            (false, 2),
        ] {
            engine.reduce(AppCommand::StepProblem { forward });
            assert_eq!(
                engine.active_tab().selection.selected_issue,
                Some(DiagnosticId(expected))
            );
        }
        engine.reduce(AppCommand::ToggleTrackFilter(video));
        engine.reduce(AppCommand::StepProblem { forward: false });
        assert_eq!(
            engine.active_tab().selection.selected_issue,
            Some(DiagnosticId(3))
        );
    }

    #[test]
    fn comparison_uses_media_clocks_and_retains_the_matching_packet_on_swap() {
        let mut engine = make_demo_engine();
        let first = engine.active_tab;
        let second = engine.tabs[1].id;
        let key = engine
            .active_tab()
            .session
            .frames
            .iter()
            .find(|frame| frame.kind == FrameKind::VideoKey)
            .unwrap();
        let fid = key.id;
        let pid = key.packet_ids[0];
        assert_eq!(key.dts_ms, 0);
        engine.reduce(AppCommand::SelectAnchor(EntityAnchor::Frame(fid)));
        engine.reduce(AppCommand::SetSecondaryTab(Some(second)));
        for mode in [
            SyncMode::Pts,
            SyncMode::Dts,
            SyncMode::FrameIndex,
            SyncMode::ArrivalUs,
        ] {
            engine.reduce(AppCommand::SetSyncLink(SyncLink { mode, locked: true }));
            let matched = engine.comparison_match().unwrap();
            assert_eq!(matched.delta, 0);
            let b = &engine.secondary_tab().unwrap().selection;
            assert_eq!(b.selected_frame, Some(fid), "{mode:?}");
            assert_eq!(b.anchor, matched.anchor);
        }
        assert_eq!(
            engine.secondary_tab().unwrap().selection.selected_packet,
            Some(pid)
        );
        engine.reduce(AppCommand::SwitchTab(second));
        assert_eq!(engine.secondary_tab, Some(first));
        assert_eq!(
            engine.secondary_tab().unwrap().selection.anchor,
            EntityAnchor::Packet(pid)
        );
        engine.reduce(AppCommand::SelectAnchor(EntityAnchor::ContainerHeader));
        assert_eq!(engine.comparison_match(), None);
    }

    #[test]
    fn arrival_sync_uses_the_closest_fragment_for_both_delta_and_reverse_lookup() {
        use analyzer_core::{
            ByteSource, InputFormat, PacketId, SessionBuilder, SessionOrigin, ingest,
        };

        let source = ByteSource::from_bytes("b.flv", demo::build_demo_flv_bytes());
        let mut draft = ingest::flv::ingest_flv(&source).unwrap();
        let frame = draft
            .frames
            .iter_mut()
            .find(|f| f.kind == FrameKind::VideoDelta)
            .unwrap();
        let first = frame.packet_ids[0];
        let mut last = draft.packets[first.0 as usize].clone();
        // A's matching packet is at 33 ms. The first fragment in B arrives
        // closer to A's previous video frame and the second just after 33 ms.
        draft.packets[first.0 as usize].arrival_us = 10_000;
        last.index = draft.packets.len();
        last.id = PacketId(last.index as u32);
        last.arrival_us += 50;
        let fragment = last.id;
        frame.packet_ids.push(fragment);
        draft.packets.push(last);
        let b = SessionBuilder::new(InputFormat::Flv, SessionOrigin::Recording)
            .snapshot(source, &mut draft);
        let a = AnalysisSession::from_bytes("a.flv", demo::build_demo_flv_bytes(), None).unwrap();
        let (mut engine, _) = WorkspaceEngine::new(
            vec![("a".into(), None, a), ("b".into(), None, b)],
            FrontendCapabilities::gpui(),
        );
        engine.reduce(AppCommand::SelectAnchor(EntityAnchor::Packet(first)));
        engine.reduce(AppCommand::SetSyncLink(SyncLink {
            mode: SyncMode::ArrivalUs,
            locked: true,
        }));
        assert_eq!(engine.comparison_match().unwrap().delta, 50);
        let b = engine.secondary_tab().unwrap();
        assert_eq!(b.selection.selected_packet, Some(fragment));
        engine.reduce(AppCommand::SwitchTab(b.id));
        assert_eq!(engine.comparison_match().unwrap().delta, -50);
        assert_eq!(
            engine.secondary_tab().unwrap().selection.selected_packet,
            Some(first)
        );
    }

    #[test]
    fn clock_matching_rejects_config_tags_and_exit_clears_both_roles() {
        for close_primary in [true, false] {
            let mut engine = make_demo_engine();
            let config = engine
                .active_tab()
                .session
                .frames
                .iter()
                .find(|frame| frame.kind == FrameKind::Config)
                .unwrap()
                .id;
            engine.reduce(AppCommand::SelectAnchor(EntityAnchor::Frame(config)));
            let lock = SyncLink {
                mode: SyncMode::Dts,
                locked: true,
            };
            engine.reduce(AppCommand::SetSyncLink(lock));
            assert_eq!(engine.comparison_match(), None);
            engine.reduce(AppCommand::SetSecondaryTab(None));
            assert_eq!(engine.sync_link, SyncLink::default());
            engine.reduce(AppCommand::SetSyncLink(SyncLink::default()));
            assert_eq!(engine.secondary_tab, None);
            engine.reduce(AppCommand::SetSyncLink(lock));
            let close = if close_primary {
                engine.active_tab
            } else {
                engine.secondary_tab.unwrap()
            };
            engine.reduce(AppCommand::CloseTab(close));
            assert_eq!(engine.secondary_tab, None);
            assert_eq!(engine.sync_link, SyncLink::default());
            engine.reduce(AppCommand::SetSyncLink(lock));
            assert_eq!(engine.sync_link, SyncLink::default());
        }
    }

    #[test]
    fn engine_sync_link_locksteps_secondary_tab_and_drops_stale_decode() {
        let mut engine = make_demo_engine();

        // Enable SyncLink on FrameIndex
        engine.reduce(AppCommand::SetSecondaryTab(Some(engine.tabs[1].id)));
        engine.reduce(AppCommand::SetSyncLink(SyncLink {
            mode: SyncMode::FrameIndex,
            locked: true,
        }));

        let target_idx = (engine.tabs[0].session.frames.len() - 1).min(3);
        let fid = engine.tabs[0].session.frames[target_idx].id;
        let eff = engine.reduce(AppCommand::SelectAnchor(EntityAnchor::Frame(fid)));
        assert_eq!(engine.tabs[1].selection.selected_frame, Some(fid));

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
        assert_eq!(
            engine.active_tab().selection.preferred_role,
            LayerRole::Container
        );

        engine.reduce(AppCommand::ExecuteSemanticAction(ViewTarget::ApplyFilter(
            "frame.type == \"key\"".to_owned(),
        )));
        assert_eq!(
            engine.active_tab().filter.filter_input,
            "frame.type == \"key\""
        );
        assert!(engine.active_tab().filter.filter_error.is_none());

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
            crate::TimelineItemCategory::Audio,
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
        let total_frames = engine.active_tab().filter.visible_frame_ids.len();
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
        let hidden_vis = &engine.active_tab().filter.visible_frame_ids;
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
        assert!(engine.active_tab().filter.hidden_tracks.is_empty());
        assert_eq!(
            engine.active_tab().filter.visible_frame_ids.len(),
            total_frames
        );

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
        assert_eq!(
            engine.active_tab().selection.anchor,
            EntityAnchor::ContainerHeader
        );
        assert!(engine.active_tab().selection.selected_node_id.is_some());

        // Clicking inside a later packet/frame jumps to that entity
        let later_pkt = engine.active_tab().session.packets.last().unwrap().clone();
        let target_byte = later_pkt.byte_range.start;
        engine.reduce(AppCommand::SelectStreamByteOffset(target_byte));
        assert_eq!(
            engine.active_tab().selection.selected_frame,
            later_pkt.frame_id
        );
        assert!(engine.active_tab().selection.selected_node_id.is_some());

        // Packet / Signaling expand toggles
        engine.reduce(AppCommand::ToggleExpandedPacket(later_pkt.id));
        assert_eq!(engine.active_tab().expanded_packet, Some(later_pkt.id));
        engine.reduce(AppCommand::ToggleExpandedPacket(later_pkt.id));
        assert_eq!(engine.active_tab().expanded_packet, None);
    }

    #[test]
    fn visible_stepping_emits_one_session_scoped_reveal_for_both_panels() {
        let mut engine = make_demo_engine();
        let tab = engine.active_tab();
        let first = tab.selection.selected_frame.unwrap();
        let audio = tab
            .session
            .tracks
            .iter()
            .find(|t| t.kind == analyzer_core::TrackKind::Audio)
            .unwrap()
            .id;
        let next = tab
            .session
            .frames
            .iter()
            .find(|f| f.id > first && f.kind == FrameKind::VideoDelta)
            .unwrap()
            .id;
        engine.reduce(AppCommand::ToggleTrackFilter(audio));
        let effects = engine.reduce(AppCommand::StepFrame(1));
        assert_eq!(engine.active_tab().selection.selected_frame, Some(next));
        let reveals: Vec<_> = effects
            .iter()
            .filter_map(|e| match e {
                AppEffect::Scroll(req) => Some((req.session_id, &req.target)),
                _ => None,
            })
            .collect();
        assert_eq!(
            reveals,
            [(engine.active_tab, &ScrollTarget::TimelineFrame(next))]
        );
        engine.reduce(AppCommand::StepFrame(-1));
        assert_eq!(engine.active_tab().selection.selected_frame, Some(first));

        engine.reduce(AppCommand::ApplyFilterPreset(FilterPreset::Keyframes));
        engine.reduce(AppCommand::ToggleFilterMode);
        engine.reduce(AppCommand::StepFrame(1));
        let tab = engine.active_tab();
        assert_eq!(
            tab.selection.selected_frame,
            Some(tab.filter.filter_matches[1])
        );
        let visible: Vec<_> = tab
            .timeline_model
            .frame_items
            .iter()
            .filter(|it| tab.timeline_item_visible(it))
            .filter_map(|it| it.frame_id)
            .collect();
        assert_eq!(visible, tab.filter.filter_matches);
        let video = tab.session.frame(first).unwrap().track_id;
        engine.reduce(AppCommand::ToggleTrackFilter(video));
        let before = engine.active_tab().selection.anchor;
        engine.reduce(AppCommand::StepKeyframe { forward: false });
        assert_eq!(engine.active_tab().selection.anchor, before);
    }

    #[test]
    fn background_opens_cannot_steal_focus_or_replay_after_completion() {
        let mut engine = make_demo_engine();
        let mut request = |name: &str| {
            let effects = engine.reduce(AppCommand::OpenPaths(vec![name.into()]));
            let AppEffect::OpenFiles { task_id, .. } = effects[0] else {
                panic!()
            };
            AppEvent::FilesOpened {
                task_id,
                sessions: vec![(
                    name.to_owned(),
                    None,
                    PreparedSession::new(
                        AnalysisSession::from_bytes(name, demo::build_demo_flv_bytes(), None)
                            .unwrap(),
                    ),
                )],
                errors: vec![],
            }
        };
        let earlier = request("slow.flv");
        let recent = request("fast.flv");
        engine.apply_event(recent);
        assert_eq!(engine.active_tab().title, "fast.flv");
        engine.apply_event(earlier.clone());
        assert_eq!(engine.active_tab().title, "fast.flv");
        assert!(engine.apply_event(earlier).is_empty());
        assert_eq!(engine.tabs.len(), 4);

        let other = engine.tabs[3].id;
        let active = engine.active_tab;
        engine.reduce(AppCommand::SetSecondaryTab(Some(other)));
        engine.reduce(AppCommand::CloseTab(engine.tabs[0].id));
        assert_eq!(engine.active_tab, active);
        assert_eq!(engine.secondary_tab().unwrap().id, other);
        engine.reduce(AppCommand::SwitchTab(other));
        assert_eq!(engine.active_tab, other);
        assert_eq!(engine.secondary_tab, Some(active));
    }

    #[test]
    fn strip_transport_is_scoped_to_the_requested_capture_and_survives_stop() {
        let mut engine = make_demo_engine();
        let effects = engine.reduce(AppCommand::StartLiveCapture {
            url: "https://example.test/stream.flv".into(),
            strip_transport: true,
        });
        let AppEffect::StartLiveCapture {
            task_id,
            strip_transport: true,
            ..
        } = effects[0]
        else {
            panic!("missing strip option")
        };
        let session = engine
            .active_tab()
            .session
            .as_ref()
            .clone()
            .with_origin(analyzer_core::SessionOrigin::ReconstructedFlv);
        engine.apply_event(AppEvent::LiveSessionStarted {
            task_id,
            title: "media".into(),
            session: PreparedSession::new(session.clone()),
        });
        let sid = engine.active_tab;
        engine.apply_event(AppEvent::LiveEnded {
            session_id: sid,
            session: PreparedSession::new(session),
        });
        engine.reduce(AppCommand::SetStripTransport(false));
        engine.reduce(AppCommand::SetListTab(ListViewTab::Transport));
        assert_eq!(
            engine.active_tab().transport_view,
            TransportView::NotCaptured
        );
        assert_eq!(engine.active_tab().list_tab, ListViewTab::MediaFrames);
        assert_eq!(engine.tabs[0].transport_view, TransportView::Full);
    }

    #[test]
    fn live_start_keeps_its_destination_after_a_switch_and_rejects_foreign_snapshots() {
        let mut engine = make_demo_engine();
        let effects = engine.reduce(AppCommand::StartLiveCapture {
            url: "https://example.test/live".into(),
            strip_transport: false,
        });
        let AppEffect::StartLiveCapture { task_id, .. } = effects[0] else {
            panic!()
        };
        let sid = engine.pending_live_session(task_id).unwrap();
        assert!(engine.live_start_pending());
        let target = engine.tabs[1].id;
        engine.reduce(AppCommand::SwitchTab(target));
        let source = engine.tabs[0].session.clone();
        let foreign = engine.tabs[1].session.clone();
        let started = AppEvent::LiveSessionStarted {
            task_id,
            title: "background live".into(),
            session: PreparedSession::from_arc(source.clone()),
        };
        engine.apply_event(started.clone());
        assert!(!engine.live_start_pending());
        assert_eq!(engine.active_tab, target);
        assert_eq!(engine.pending_live_session(task_id), None);
        assert!(engine.apply_event(started).is_empty());
        assert_eq!(engine.tabs.len(), 3);
        engine.apply_event(AppEvent::LiveEnded {
            session_id: sid,
            session: PreparedSession::from_arc(foreign),
        });
        let live = engine.tab_by_id(sid).unwrap();
        assert!(live.live.is_live);
        assert_eq!(live.session.source_id, source.source_id);
    }

    #[test]
    fn linked_live_secondary_preserves_sync_until_unlocked() {
        let mut engine = make_demo_engine();
        let primary = engine.active_tab;
        let target = engine.active_tab().selection.selected_frame;
        let effects = engine.reduce(AppCommand::StartLiveCapture {
            url: "https://example.test/live".into(),
            strip_transport: false,
        });
        let AppEffect::StartLiveCapture { task_id, .. } = effects[0] else {
            panic!()
        };
        let mut snapshot = (*engine.tabs[1].session).clone();
        engine.apply_event(AppEvent::LiveSessionStarted {
            task_id,
            title: "live".into(),
            session: PreparedSession::new(snapshot.clone()),
        });
        let live = engine.active_tab;
        let tail = engine.active_tab().selection.selected_frame;
        assert_ne!(tail, target);
        engine.reduce(AppCommand::SwitchTab(primary));
        engine.reduce(AppCommand::SetSecondaryTab(Some(live)));
        engine.reduce(AppCommand::SetSyncLink(SyncLink {
            mode: SyncMode::FrameIndex,
            locked: true,
        }));
        snapshot.revision += 1;
        let effects = engine.apply_event(AppEvent::LiveSnapshot {
            session_id: live,
            session: PreparedSession::new(snapshot.clone()),
        });
        assert!(effects.is_empty());
        assert_eq!(
            engine.secondary_tab().unwrap().selection.selected_frame,
            target
        );
        assert!(engine.secondary_tab().unwrap().live.following);
        engine.reduce(AppCommand::SetSyncLink(SyncLink::default()));
        assert_eq!(
            engine.secondary_tab().unwrap().selection.selected_frame,
            tail
        );
        snapshot.revision += 1;
        engine.apply_event(AppEvent::LiveSnapshot {
            session_id: live,
            session: PreparedSession::new(snapshot),
        });
        assert_eq!(
            engine.secondary_tab().unwrap().selection.selected_frame,
            tail
        );
        assert_eq!(engine.active_tab, primary);
    }

    #[test]
    fn closing_a_session_invalidates_export_and_decode_callbacks() {
        let mut engine = make_demo_engine();
        let sid = engine.active_tab;
        let effects = engine.reduce(AppCommand::RequestExportReport);
        let AppEffect::ExportReport { task_id, .. } = effects[0] else {
            panic!()
        };
        let summary = DecodeSummary {
            session_id: sid,
            frame_id: engine.active_tab().pending_decode_frame.unwrap(),
            decode_gen: engine.active_tab().decode_gen,
            width: 320,
            height: 240,
            corrupted: false,
            error: None,
        };
        engine.reduce(AppCommand::CloseTab(sid));
        engine.set_status("new tab", false);
        engine.apply_event(AppEvent::ExportFinished {
            task_id,
            message: "late export".into(),
            is_error: false,
        });
        engine.apply_event(AppEvent::FrameDecoded(summary));
        assert_eq!(engine.status_message, Some(("new tab".into(), false)));
        assert!(engine.active_tab().decode_summary.is_none());
    }

    #[test]
    fn audio_and_video_share_one_selection_generation_but_not_results() {
        let mut engine = make_demo_engine();
        let tab = engine.active_tab();
        let session_id = tab.id;
        let video = tab.selection.selected_frame.unwrap();
        let audio = tab
            .session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::Audio)
            .unwrap()
            .id;
        let select = |id| AppCommand::SelectAnchor(EntityAnchor::Frame(id));
        let effects = engine.reduce(select(audio));
        let decode_gen = engine.active_tab().decode_gen;
        assert!(effects.contains(&AppEffect::DecodeFrame {
            session_id,
            frame_id: audio,
            decode_gen
        }));
        assert_eq!(engine.active_tab().pending_decode_frame, Some(audio));
        // Even a matching ID and generation cannot attach a video error to audio.
        engine.apply_event(AppEvent::FrameDecoded(DecodeSummary {
            session_id,
            frame_id: audio,
            decode_gen,
            width: 0,
            height: 0,
            corrupted: true,
            error: Some("wrong decoder".into()),
        }));
        assert!(engine.active_tab().decode_summary.is_none());
        assert_eq!(engine.active_tab().pending_decode_frame, Some(audio));

        let ready = |decode_gen| AppEvent::AudioDecoded {
            session_id,
            frame_id: audio,
            decode_gen,
        };
        engine.reduce(select(video));
        engine.apply_event(ready(decode_gen));
        assert_eq!(engine.active_tab().pending_decode_frame, Some(video));
        engine.reduce(select(audio));
        engine.apply_event(ready(decode_gen));
        assert_eq!(engine.active_tab().pending_decode_frame, Some(audio));
        let current = engine.active_tab().decode_gen;
        engine.apply_event(ready(current));
        assert!(engine.active_tab().pending_decode_frame.is_none());
        assert!(
            !engine
                .reduce(select(audio))
                .iter()
                .any(|e| matches!(e, AppEffect::DecodeFrame { .. }))
        );
        assert!(engine.active_tab().decode_summary.is_none());
        assert_eq!(engine.active_tab().decode_gen, current);
    }

    #[test]
    fn header_selection_drops_stale_entity_ids_and_inflight_pixels() {
        let mut engine = make_demo_engine();
        let frame_id = engine.active_tab().pending_decode_frame.unwrap();
        let sub = engine
            .active_tab()
            .session
            .frame(frame_id)
            .unwrap()
            .sub_units[0];
        engine.reduce(AppCommand::SelectAnchor(EntityAnchor::SubUnit(sub)));
        let summary = DecodeSummary {
            session_id: engine.active_tab,
            frame_id,
            decode_gen: engine.active_tab().decode_gen,
            width: 320,
            height: 240,
            corrupted: false,
            error: None,
        };
        engine.reduce(AppCommand::SelectAnchor(EntityAnchor::ContainerHeader));
        engine.apply_event(AppEvent::FrameDecoded(summary));
        let tab = engine.active_tab();
        assert_eq!(tab.selection.selected_frame, None);
        assert_eq!(tab.selection.selected_sub_unit, None);
        assert_eq!(tab.filter.filter_match_cursor, None);
        assert!(tab.decode_summary.is_none());
        assert!(tab.pending_decode_frame.is_none());
    }

    #[test]
    fn watches_are_resolvable_and_unpinning_survives_layer_changes() {
        let mut engine = make_demo_engine();
        let tab = engine.active_tab();
        let frame = tab.selection.anchor;
        let watched = tab.watched_fields.first().unwrap().clone();
        assert!(tab.watched_fields.iter().all(|path| {
            tab.inspect_view
                .as_ref()
                .unwrap()
                .tree
                .find_by_path(path)
                .is_some()
        }));
        engine.reduce(AppCommand::ToggleWatchPath(watched.clone()));
        engine.reduce(AppCommand::SelectAnchor(EntityAnchor::ContainerHeader));
        assert!(engine.active_tab().watched_fields.is_empty());
        engine.reduce(AppCommand::SelectAnchor(frame));
        assert!(!engine.active_tab().watched_fields.contains(&watched));
    }

    #[test]
    fn filtering_reveals_an_existing_selection_only_when_visible() {
        let mut engine = make_demo_engine();
        let tab = engine.active_tab();
        let id = tab.selection.selected_frame.unwrap();
        let video = tab.session.frame(id).unwrap().track_id;
        let audio = tab
            .session
            .tracks
            .iter()
            .find(|t| t.kind == analyzer_core::TrackKind::Audio)
            .unwrap()
            .id;
        let revealed = |effects: &[AppEffect]| {
            matches!(effects,
            [AppEffect::Scroll(ScrollRequest {target: ScrollTarget::TimelineFrame(fid), ..})] if *fid == id)
        };
        assert!(revealed(
            &engine.reduce(AppCommand::ToggleTrackFilter(audio))
        ));
        assert!(
            engine
                .reduce(AppCommand::ToggleTrackFilter(video))
                .is_empty()
        );
        assert_eq!(engine.active_tab().selection.selected_frame, Some(id));
        assert!(revealed(&engine.reduce(AppCommand::ClearFilter)));
        assert!(revealed(
            &engine.reduce(AppCommand::ApplyFilterPreset(FilterPreset::Keyframes))
        ));
        assert!(revealed(&engine.reduce(AppCommand::ToggleFilterMode)));
    }

    #[test]
    fn late_packet_links_update_a_pinned_view_and_loss_invalidates_old_pixels() {
        use analyzer_core::{ByteSource, InputFormat, SessionBuilder, SessionOrigin, ingest};
        let source = ByteSource::from_bytes("live.flv", demo::build_demo_flv_bytes());
        let mut draft = ingest::flv::ingest_flv(&source).unwrap();
        let mut builder = SessionBuilder::new(InputFormat::Flv, SessionOrigin::LiveTransport);
        let key = draft
            .frames
            .iter_mut()
            .find(|f| f.kind == FrameKind::VideoKey && !f.is_corrupted)
            .unwrap();
        let fid = key.id;
        let pid = key.packet_ids.remove(0);
        draft.packets[pid.0 as usize].frame_id = None;
        let mut engine = make_demo_engine();
        let effects = engine.reduce(AppCommand::StartLiveCapture {
            url: "https://example.test/live".into(),
            strip_transport: false,
        });
        let AppEffect::StartLiveCapture { task_id, .. } = effects[0] else {
            panic!()
        };
        engine.apply_event(AppEvent::LiveSessionStarted {
            task_id,
            title: "live".into(),
            session: PreparedSession::new(builder.snapshot(source.clone(), &mut draft)),
        });
        let session_id = engine.active_tab;
        let effects = engine.reduce(AppCommand::SelectAnchor(EntityAnchor::Packet(pid)));
        assert!(
            matches!(effects.as_slice(), [AppEffect::Scroll(ScrollRequest {
            target: ScrollTarget::TimelinePacket(target), ..
        })] if *target == pid)
        );
        let tab = engine.active_tab();
        assert_eq!(tab.selection.selected_frame, None);
        assert!(matches!(
            tab.stage_data,
            StageDataKind::Metadata {
                label: "Packet",
                ..
            }
        ));
        let view = tab.inspect_view.clone().unwrap();
        let node = view.tree.nodes.last().unwrap().id;
        engine.reduce(AppCommand::SelectSyntaxNode(node));

        draft.packets[pid.0 as usize].frame_id = Some(fid);
        draft.frames[fid.0 as usize].packet_ids.push(pid);
        let effects = engine.apply_event(AppEvent::LiveSnapshot {
            session_id,
            session: PreparedSession::new(builder.snapshot(source.clone(), &mut draft)),
        });
        let tab = engine.active_tab();
        assert_eq!(tab.selection.anchor, EntityAnchor::Packet(pid));
        assert_eq!(tab.selection.selected_frame, Some(fid));
        assert_eq!(
            tab.selection.lineage_stack.active_node().unwrap().frame_id,
            Some(fid)
        );
        assert!(matches!(tab.stage_data, StageDataKind::Video { frame_id, .. } if frame_id == fid));
        assert_eq!(tab.selection.selected_node_id, Some(node));
        assert!(std::sync::Arc::ptr_eq(
            tab.inspect_view.as_ref().unwrap(),
            &view
        ));
        assert!(effects.iter().any(|e| matches!(e,
            AppEffect::Scroll(ScrollRequest {target: ScrollTarget::TimelineFrame(target), ..}) if *target == fid)));
        let old = DecodeSummary {
            session_id,
            frame_id: fid,
            decode_gen: tab.decode_gen,
            width: 640,
            height: 360,
            corrupted: false,
            error: None,
        };
        engine.apply_event(AppEvent::FrameDecoded(old.clone()));
        assert_eq!(engine.active_tab().decode_summary, Some(old.clone()));

        draft.frames[fid.0 as usize].is_corrupted = true;
        builder.reset_diagnostics();
        let effects = engine.apply_event(AppEvent::LiveSnapshot {
            session_id,
            session: PreparedSession::new(builder.snapshot(source, &mut draft)),
        });
        assert!(
            matches!(effects.as_slice(), [AppEffect::DecodeFrame {frame_id, decode_gen, ..}]
            if *frame_id == fid && *decode_gen != old.decode_gen)
        );
        engine.apply_event(AppEvent::FrameDecoded(old));
        let tab = engine.active_tab();
        assert!(tab.decode_summary.is_none());
        assert_eq!(tab.pending_decode_frame, Some(fid));
        assert_eq!(tab.selection.selected_node_id, Some(node));
        assert!(!tab.live.following);
    }

    #[test]
    fn live_follow_uses_video_tail_and_pinning_preserves_inspector() {
        use analyzer_core::{ByteSource, InputFormat, SessionBuilder, SessionOrigin, ingest};
        let mut engine = make_demo_engine();
        let raw = demo::build_demo_flv_bytes();
        let mut builder = SessionBuilder::new(InputFormat::Flv, SessionOrigin::ReconstructedFlv);
        let audio_ends: Vec<_> = engine
            .active_tab()
            .session
            .frames
            .iter()
            .filter(|f| f.kind == FrameKind::Audio)
            .map(|f| f.byte_range.end + 4)
            .collect();
        let mut snapshot = |n: usize| {
            let source = ByteSource::from_bytes("live.flv", raw.slice(..audio_ends[n]));
            let mut draft = ingest::flv::ingest_flv(&source).unwrap();
            PreparedSession::new(builder.snapshot(source, &mut draft))
        };
        let effects = engine.reduce(AppCommand::StartLiveCapture {
            url: "http://localhost/live.flv".into(),
            strip_transport: false,
        });
        let AppEffect::StartLiveCapture { task_id, .. } = effects[0] else {
            panic!()
        };
        engine.apply_event(AppEvent::LiveSessionStarted {
            task_id,
            title: "LIVE".into(),
            session: snapshot(0),
        });
        let session_id = engine.active_tab;
        let initial = engine.active_tab().selection.selected_frame.unwrap();
        let newer = AppEvent::LiveSnapshot {
            session_id,
            session: snapshot(1),
        };
        engine.apply_event(newer.clone());
        let tab = engine.active_tab();
        let second = tab.selection.selected_frame.unwrap();
        assert!(second > initial);
        assert_eq!(
            tab.session.frame(second).unwrap().kind,
            FrameKind::VideoDelta
        );

        let node = tab
            .inspect_view
            .as_ref()
            .unwrap()
            .tree
            .nodes
            .last()
            .unwrap()
            .id;
        let generation = tab.decode_gen;
        engine.reduce(AppCommand::SelectSyntaxNode(node));
        assert!(!engine.active_tab().live.following);
        assert!(
            engine
                .apply_event(AppEvent::LiveSnapshot {
                    session_id,
                    session: snapshot(2)
                })
                .is_empty()
        );
        let tab = engine.active_tab();
        assert_eq!(tab.selection.selected_node_id, Some(node));
        assert_eq!(tab.selection.selected_frame, Some(second));
        assert_eq!(tab.decode_gen, generation);
        let revision = tab.session.revision;
        engine.apply_event(newer);
        assert_eq!(engine.active_tab().session.revision, revision);
        engine.reduce(AppCommand::SetLiveFollow(true));
        assert!(engine.active_tab().selection.selected_frame.unwrap() > second);

        let final_event = AppEvent::LiveSnapshot {
            session_id,
            session: snapshot(3),
        };
        engine.reduce(AppCommand::ToggleLivePause);
        engine.apply_event(final_event.clone());
        assert_eq!(engine.active_tab().session.revision, revision);
        engine.reduce(AppCommand::StopLiveCapture);
        engine.apply_event(final_event);
        assert_eq!(engine.active_tab().session.revision, revision);

        engine.apply_event(AppEvent::LiveEnded {
            session_id,
            session: snapshot(3),
        });
        let last = engine.active_tab().session.revision;
        assert!(last > revision);
        assert!(!engine.active_tab().live.is_live);
        engine.apply_event(AppEvent::LiveEnded {
            session_id,
            session: snapshot(3),
        });
        assert_eq!(engine.active_tab().session.revision, last);
    }
}
