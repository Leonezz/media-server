rust_i18n::i18n!("resources", fallback = "en");

// Track changes to the files read by the procedural macro in incremental builds.
const _: &str = include_str!("../resources/en.json");
const _: &str = include_str!("../resources/zh-CN.json");

pub mod projection;
pub use projection::*;
pub mod command;
pub mod engine;
pub mod messages;
pub mod session_state;
pub mod types;

pub use command::{AppCommand, AppEffect, AppEvent};
pub use engine::WorkspaceEngine;
pub use session_state::{
    FileCoverage, FilterState, LiveSnapshotBase, LiveState, Location, NavigationState,
    PreparedSession, SelectionState, SessionState, SyntaxLayer, SyntaxRow, SyntaxScope, TimeMatch,
    TimeTarget,
};
pub use types::{
    AnalysisView, AudioFocus, AudioPlot, AudioScope, AudioTrackProgram, DecodeGen, DecodeSummary,
    FieldPosition, FilterPreset, InspectLayer, InspectorDataMode, InspectorTab, ListViewTab,
    NavEntry, NavHistory, OverlayState, ReferenceScope, ScrollRequest, ScrollTarget, SessionId,
    SessionSlot, SyncLink, SyncMode, TaskId, TimelineAxisMode, TimelineCurveOverlay,
    TimelineDimension, TimelineTypeFilter, TransportView, VideoComparison, VideoFocus,
};

#[cfg(test)]
mod tests {
    use analyzer_inputs::{AnalysisSession, EntityAnchor, FrameKind, LayerRole, demo};

    use super::*;

    fn make_demo_engine() -> WorkspaceEngine {
        let s1 = analyzer_inputs::Inputs::from_bytes("a.flv", demo::build_demo_flv_bytes(), None)
            .expect("demo a");
        let s2 = analyzer_inputs::Inputs::from_bytes("b.flv", demo::build_demo_flv_bytes(), None)
            .expect("demo b");
        let (engine, _) = WorkspaceEngine::new(vec![
            ("a.flv".to_owned(), None, s1),
            ("b.flv".to_owned(), None, s2),
        ]);
        engine
    }

    #[test]
    fn choosing_a_mark_restores_exact_evidence_and_rejects_stale_menus() {
        let mut engine = make_demo_engine();
        let session = engine.active_tab;
        let recall = |position: &NavEntry| AppCommand::RecallPositionMark {
            session,
            position: Box::new(position.clone()),
        };
        engine.reduce(AppCommand::SetAnalysisView(AnalysisView::Bitstream));
        engine.reduce(AppCommand::SelectByteOffset(1));
        let marked = engine.active_tab().current_position();
        engine.reduce(AppCommand::TogglePositionMark);
        engine.reduce(AppCommand::SetAnalysisView(AnalysisView::Timing));
        engine.reduce(AppCommand::TogglePositionMark);
        let origin = engine.active_tab().current_position();
        assert_eq!(
            engine.active_tab().position_marks().collect::<Vec<_>>(),
            [&marked, &origin]
        );
        engine.reduce(recall(&marked));
        assert_eq!(engine.active_tab().current_position(), marked);
        engine.reduce(AppCommand::TogglePositionMark);
        engine.reduce(AppCommand::NavigateBack);
        assert_eq!(engine.active_tab().current_position(), origin);
        assert!(engine.reduce(recall(&marked)).is_empty());
        assert_eq!(engine.active_tab().current_position(), origin);
        engine.reduce(AppCommand::SwitchTab(engine.tabs[1].id));
        let other = engine.active_tab().current_position();
        assert!(engine.reduce(recall(&origin)).is_empty());
        assert_eq!(engine.active_tab().current_position(), other);
    }

    #[test]
    fn views_keep_one_selection_and_each_source_has_its_own_history() {
        let mut engine = make_demo_engine();
        let first = engine.active_tab;
        let second = engine.tabs[1].id;
        engine.reduce(AppCommand::SelectByteOffset(1));
        let original = engine.active_tab().current_position();
        assert_eq!(original.field.as_ref().unwrap().byte, Some(1));
        let generation = engine.active_tab().decode_gen;
        let tree = engine.active_tab().inspect_view.clone().unwrap();
        for view in [
            AnalysisView::Timing,
            AnalysisView::Bitstream,
            AnalysisView::Video,
        ] {
            engine.reduce(AppCommand::SetAnalysisView(view));
            let tab = engine.active_tab();
            assert_eq!(tab.analysis_view, view);
            assert_eq!(tab.selection.anchor, original.anchor);
            assert_eq!(tab.current_position().field, original.field);
            assert_eq!(tab.decode_gen, generation);
            assert!(std::sync::Arc::ptr_eq(
                &tree,
                tab.inspect_view.as_ref().unwrap()
            ));
            assert!(engine.reduce(AppCommand::SetAnalysisView(view)).is_empty());
        }
        engine.active_tab_mut().video_focus = VideoFocus {
            graph: Some(ReferenceScope::Block),
            probe: Some((264, 136)),
            component: analyzer_playback::reconstruction::Component::Cb,
            comparison: Some(VideoComparison::Reference(ReferenceSlot {
                slice: 0,
                list: 1,
                index: 0,
            })),
        };
        let picture = engine.active_tab().current_position();
        engine.reduce(AppCommand::SwitchTab(second));
        assert_eq!(engine.active_tab().analysis_view, AnalysisView::Overview);
        assert!(!engine.active_tab().navigation.history.can_back());
        assert_eq!(engine.active_tab().video_focus, VideoFocus::default());
        engine.reduce(AppCommand::SwitchTab(first));
        assert_eq!(engine.active_tab().current_position(), picture);
        engine.reduce(AppCommand::NavigateBack);
        assert_eq!(engine.active_tab().analysis_view, AnalysisView::Bitstream);
        engine.reduce(AppCommand::NavigateForward);
        assert_eq!(engine.active_tab().current_position(), picture);
    }

    #[test]
    fn history_restores_an_explicit_packet_layer_and_its_byte() {
        let mut engine = make_demo_engine();
        let frame = engine.active_tab().selection.selected_frame.unwrap();
        let packet = engine.active_tab().session.frame(frame).unwrap().packet_ids[0];
        engine.reduce(AppCommand::OpenInView {
            view: AnalysisView::Bitstream,
            anchor: EntityAnchor::Packet(packet),
        });
        let stack = &engine.active_tab().selection.lineage_stack;
        let slot = stack
            .slots
            .iter()
            .position(|s| s.role == LayerRole::CodecUnit)
            .unwrap();
        engine.reduce(AppCommand::SelectLineageSlot(slot));
        engine.reduce(AppCommand::SelectByteOffset(2));
        let saved = engine.active_tab().current_position();
        assert!(saved.field.as_ref().unwrap().byte.is_some());
        engine.reduce(AppCommand::SelectAnchor(EntityAnchor::ContainerHeader));
        engine.reduce(AppCommand::NavigateBack);
        assert_eq!(engine.active_tab().current_position(), saved);
    }

    #[test]
    fn audio_gaps_and_frequency_marks_use_the_source_clock() {
        use analyzer_core::FrameId;
        let mut engine = make_demo_engine();
        let id = engine.active_tab;
        engine.reduce(AppCommand::OpenInView {
            view: AnalysisView::Video,
            anchor: EntityAnchor::Frame(FrameId(3)),
        });
        let before = engine.active_tab().current_position();
        engine.reduce(AppCommand::SetAnalysisView(AnalysisView::Audio));
        let tab = engine.active_tab();
        assert_eq!(tab.session.audio_duration_us(FrameId(4)), Some(21_334));
        assert!(tab.media_gap());
        assert_eq!(tab.gap_neighbors(), [Some(FrameId(4)), Some(FrameId(6))]);
        assert_eq!(tab.selection.selected_frame, Some(FrameId(3)));
        engine.reduce(AppCommand::NavigateBack);
        assert_eq!(engine.active_tab().current_position(), before);
        engine.reduce(AppCommand::OpenInView {
            view: AnalysisView::Audio,
            anchor: EntityAnchor::Frame(FrameId(6)),
        });
        engine.reduce(AppCommand::SetAudioWindow(10));
        engine.reduce(AppCommand::SetAudioWindow(0));
        engine.reduce(AppCommand::SetAudioScope(AudioScope::Frame));
        engine.reduce(AppCommand::SetAudioSample(Some(513)));
        engine.reduce(AppCommand::SetAudioPlot(AudioPlot::Spectrum));
        engine.reduce(AppCommand::SetSpectrumBin(Some(3)));
        engine.reduce(AppCommand::TogglePositionMark);
        let at_bin = engine.active_tab().current_position();
        assert_eq!(at_bin.audio.seconds, 10);
        assert_eq!(at_bin.audio.bin, Some(3));
        assert_eq!(at_bin.audio.sample, Some(513));
        engine.reduce(AppCommand::SetAudioSample(None));
        engine.reduce(AppCommand::SetAnalysisView(AnalysisView::Timing));
        engine.reduce(AppCommand::SetSpectrumBin(None));
        engine.reduce(AppCommand::NextPositionMark);
        assert_eq!(engine.active_tab().current_position(), at_bin);
        engine.reduce(AppCommand::SwitchTab(SessionId(id.0 + 1)));
        assert_eq!(engine.active_tab().audio_focus, AudioFocus::default());
        engine.reduce(AppCommand::SwitchTab(id));
        assert_eq!(engine.active_tab().current_position(), at_bin);
    }

    #[test]
    fn media_switches_and_marks_restore_a_picture_without_editing_the_export_range() {
        let mut engine = make_demo_engine();
        // The initial IDR is in the 21.333–38 ms audio gap. Use a video
        // frame whose presentation instant actually belongs to an AAC unit.
        engine.reduce(AppCommand::SelectAnchor(EntityAnchor::Frame(
            analyzer_core::FrameId(11),
        )));
        engine.reduce(AppCommand::SetAnalysisView(AnalysisView::Video));
        engine.reduce(AppCommand::SelectByteOffset(2));
        engine.active_tab_mut().video_focus.probe = Some((18, 23));
        let position = engine.active_tab().current_position();
        engine.reduce(AppCommand::TogglePositionMark);
        engine.reduce(AppCommand::SetAnalysisView(AnalysisView::Audio));
        let audio = engine.active_tab();
        assert!(matches!(audio.stage_data, StageDataKind::Audio { .. }));
        assert_eq!(audio.video_focus, VideoFocus::default());
        let aligned = audio.current_position();
        engine.reduce(AppCommand::SetAnalysisView(AnalysisView::Video));
        assert_eq!(engine.active_tab().current_position(), position);
        engine.reduce(AppCommand::NavigateBack);
        assert_eq!(engine.active_tab().current_position(), aligned);
        engine.reduce(AppCommand::SetFrameRange((3, 8)));
        let start = engine.active_tab().frame_range();
        engine.reduce(AppCommand::NextPositionMark);
        assert_eq!(engine.active_tab().current_position(), position);
        assert_eq!(engine.active_tab().frame_range(), start);
        assert_eq!(engine.active_tab().position_count(), 1);
        engine.reduce(AppCommand::TogglePositionMark);
        assert_eq!(engine.active_tab().position_count(), 0);
        engine.reduce(AppCommand::NavigateBack);
        assert_eq!(engine.active_tab().current_position(), aligned);
    }

    #[test]
    fn unavailable_media_and_cross_view_drill_down_are_atomic() {
        use analyzer_inputs::{ByteSource, SessionBuilder, SessionOrigin, ingest};
        let source = ByteSource::from_bytes("only.flv", demo::build_demo_flv_bytes());
        let mut draft = ingest::flv::ingest_flv(&source).unwrap();
        for frame in &mut draft.frames {
            if frame.kind == FrameKind::Audio {
                frame.kind = FrameKind::Config;
            }
        }
        let session =
            SessionBuilder::new(analyzer_inputs::formats::FLV, SessionOrigin::Reconstructed)
                .snapshot(source, &mut draft)
                .unwrap();
        let (mut engine, _) = WorkspaceEngine::new(vec![("only.flv".to_owned(), None, session)]);
        assert!(!engine.active_tab().view_available(AnalysisView::Audio));
        assert!(
            engine
                .reduce(AppCommand::SetAnalysisView(AnalysisView::Audio))
                .is_empty()
        );
        assert!(!engine.active_tab().navigation.history.can_back());
        let original = engine.active_tab().current_position();
        engine.reduce(AppCommand::OpenInView {
            view: AnalysisView::Bitstream,
            anchor: EntityAnchor::ContainerHeader,
        });
        assert_eq!(engine.active_tab().analysis_view, AnalysisView::Bitstream);
        assert_eq!(
            engine.active_tab().selection.anchor,
            EntityAnchor::ContainerHeader
        );
        engine.reduce(AppCommand::NavigateBack);
        assert_eq!(engine.active_tab().current_position(), original);
        assert!(!engine.active_tab().navigation.history.can_back());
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
        assert_eq!(engine.active_tab().selection.selected_bit(), None);
        assert_ne!(
            engine.active_tab().selection.selected_node_id,
            Some(field.id)
        );
        engine.reduce(AppCommand::SelectBit(position));
        let selection = &engine.active_tab().selection;
        assert_eq!(selection.selected_node_id, Some(field.id));
        assert_eq!(selection.selected_byte_offset, Some(offset));
        assert_eq!(selection.selected_bit(), Some(position));
        for command in [
            AppCommand::SelectBit(wire_codec::BitPos::new(position.byte, 8)),
            AppCommand::SelectByteOffset(view.raw_bytes.len()),
            AppCommand::SelectSyntaxNode(wire_codec::NodeId(u32::MAX)),
        ] {
            assert!(engine.reduce(command).is_empty());
            assert_eq!(engine.active_tab().selection.selected_bit(), Some(position));
            assert_eq!(
                engine.active_tab().selection.selected_node_id,
                Some(field.id)
            );
        }
        engine.reduce(AppCommand::ClearSelection);
        assert!(engine.active_tab().selection.selected_node_id.is_none());
        assert!(engine.active_tab().selection.selected_byte_offset.is_none());
        assert_eq!(engine.active_tab().selection.selected_bit(), None);
        engine.reduce(AppCommand::SelectBit(position));
        engine.reduce(AppCommand::StepFrame(1));
        assert!(engine.active_tab().selection.selected_byte_offset.is_none());
        assert_eq!(engine.active_tab().selection.selected_bit(), None);
    }

    #[test]
    fn history_and_marks_restore_the_inspector_evidence_for_the_same_anchor() {
        let mut engine = make_demo_engine();
        let start = engine.active_tab().current_position();
        let issue = engine
            .active_tab()
            .session
            .diagnostics
            .iter()
            .next()
            .unwrap()
            .id;
        engine.reduce(AppCommand::OpenInView {
            view: AnalysisView::Bitstream,
            anchor: EntityAnchor::Issue(issue),
        });
        assert_eq!(engine.active_tab().inspector_tab, InspectorTab::Problems);
        engine.reduce(AppCommand::NavigateBack);
        assert_eq!(engine.active_tab().current_position(), start);
        engine.reduce(AppCommand::NavigateForward);
        assert_eq!(engine.active_tab().inspector_tab, InspectorTab::Problems);

        engine.reduce(AppCommand::SetInspectorTab(InspectorTab::SyntaxHex));
        engine.reduce(AppCommand::SetInspectorDataMode(
            InspectorDataMode::ForceHex,
        ));
        let bytes = engine.active_tab().current_position();
        engine.reduce(AppCommand::TogglePositionMark);
        engine.reduce(AppCommand::SetInspectorTab(InspectorTab::Problems));
        engine.reduce(AppCommand::SetInspectorDataMode(InspectorDataMode::Auto));
        assert!(!engine.active_tab().position_marked());
        engine.reduce(AppCommand::NextPositionMark);
        assert_eq!(engine.active_tab().current_position(), bytes);
        engine.reduce(AppCommand::NavigateBack);
        assert_eq!(engine.active_tab().inspector_tab, InspectorTab::Problems);
        assert_eq!(
            engine.active_tab().inspector_data_mode,
            InspectorDataMode::Auto
        );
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

        use analyzer_inputs::{ByteSource, SessionBuilder, SessionOrigin, ingest};

        let source = ByteSource::from_bytes("issues.flv", demo::build_demo_flv_bytes());
        let draft = ingest::flv::ingest_flv(&source).unwrap();
        let video_frame = draft
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoKey)
            .unwrap();
        let (frame, video) = (video_frame.id, video_frame.track_id);
        let mut diagnostics = analyzer_core::SnapshotVec::default();
        for (index, frame_id) in [Some(frame), Some(frame), None, None]
            .into_iter()
            .enumerate()
        {
            diagnostics.push(DiagnosticIssue {
                evidence: None,
                id: DiagnosticId(index as u32),
                code: format!("test-{index}"),
                severity: DiagnosticSeverity::Warning,
                title: String::new(),
                detail: String::new(),
                frame_id,
                packet_id: Some(PacketId(index as u32)),
                timestamp_ms: None,
                measured_ms: None,
                threshold_ms: None,
            });
        }
        let session = SessionBuilder::new(analyzer_inputs::formats::FLV, SessionOrigin::Recording)
            .finish_with_diagnostics(source, draft, diagnostics)
            .unwrap();
        let (mut engine, _) = WorkspaceEngine::new(vec![("issues.flv".into(), None, session)]);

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
    fn comparison_uses_media_clocks_and_rejects_synthetic_arrivals() {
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
        assert_eq!(key.dts_ms, 0);
        engine.reduce(AppCommand::SelectAnchor(EntityAnchor::Frame(fid)));
        engine.reduce(AppCommand::SetSecondaryTab(Some(second)));
        for mode in [SyncMode::Pts, SyncMode::Dts, SyncMode::FrameIndex] {
            engine.reduce(AppCommand::SetSyncLink(SyncLink { mode, locked: true }));
            let matched = engine.comparison_match().unwrap();
            assert_eq!(matched.delta, 0);
            let b = &engine.secondary_tab().unwrap().selection;
            assert_eq!(b.selected_frame, Some(fid), "{mode:?}");
            assert_eq!(b.anchor, matched.anchor);
        }
        assert!(!engine.can_sync(second, SyncMode::ArrivalUs));
        engine.reduce(AppCommand::SetSyncLink(SyncLink {
            mode: SyncMode::ArrivalUs,
            locked: true,
        }));
        assert_eq!(engine.comparison_match(), None);
        engine.reduce(AppCommand::SetSyncLink(SyncLink {
            mode: SyncMode::Pts,
            locked: true,
        }));
        engine.reduce(AppCommand::SwitchTab(second));
        assert_eq!(engine.secondary_tab, Some(first));
        assert_eq!(
            engine.secondary_tab().unwrap().selection.anchor,
            EntityAnchor::Frame(fid)
        );
        engine.reduce(AppCommand::SelectAnchor(EntityAnchor::ContainerHeader));
        assert_eq!(engine.comparison_match(), None);
    }

    #[test]
    fn elementary_streams_offer_index_comparison_without_inventing_clocks() {
        let open = || {
            analyzer_inputs::Inputs::from_bytes(
                "translation.h265",
                include_bytes!("../../decode/tests/translation.h265")
                    .as_slice()
                    .into(),
                Some(std::path::Path::new("translation.h265")),
            )
            .unwrap()
        };
        let (mut engine, _) =
            WorkspaceEngine::new(vec![("a".into(), None, open()), ("b".into(), None, open())]);
        let b = engine.tabs[1].id;
        engine.reduce(AppCommand::SelectAnchor(EntityAnchor::Frame(
            analyzer_core::FrameId(5),
        )));
        for mode in [SyncMode::Pts, SyncMode::Dts, SyncMode::ArrivalUs] {
            assert!(!engine.can_sync(b, mode));
            engine.reduce(AppCommand::SetSyncLink(SyncLink { mode, locked: true }));
            assert!(engine.comparison_match().is_none());
        }
        assert!(engine.can_sync(b, SyncMode::FrameIndex));
        engine.reduce(AppCommand::SetSyncLink(SyncLink {
            mode: SyncMode::FrameIndex,
            locked: true,
        }));
        assert_eq!(engine.comparison_match().unwrap().delta, 0);
    }

    #[test]
    fn multi_sample_packet_preserves_the_visible_sample_in_lineage_and_arrival_search() {
        use analyzer_inputs::{ByteSource, SessionBuilder, SessionOrigin, ingest};

        let source = ByteSource::from_bytes("mixed.flv", demo::build_demo_flv_bytes());
        let mut draft = ingest::flv::ingest_flv(&source).unwrap();
        let video = draft
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::VideoKey)
            .unwrap()
            .id;
        let audio = draft
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::Audio)
            .unwrap()
            .id;
        let pid = draft.frames[video.0 as usize].packet_ids[0];
        let packet = &mut draft.packets[pid.0 as usize];
        packet.arrival_us = 137;
        packet.extra_frame_ids.push(audio);
        draft.frames[audio.0 as usize].packet_ids.insert(0, pid);
        let session =
            SessionBuilder::new(analyzer_inputs::formats::FLV, SessionOrigin::LiveTransport)
                .finish(source, draft)
                .unwrap();
        assert_eq!(
            session.nearest_arrival_match(137, Some(FrameKind::Audio)),
            Some((pid, audio))
        );
        let (mut engine, _) = WorkspaceEngine::new(vec![("mixed".into(), None, session)]);
        let tab = engine.active_tab_mut();
        tab.timeline_type_filter.video = false;
        let row = &tab.timeline_model.packet_items[pid.0 as usize];
        let visible = tab.visible_timeline_item(row).unwrap();
        assert_eq!(visible.frame_id, Some(audio));
        assert_eq!(
            visible.track_id,
            tab.session.frame(audio).map(|f| f.track_id)
        );
        tab.select_anchor(EntityAnchor::Packet(pid), true);
        assert_eq!(tab.selection.selected_frame, Some(audio));
        assert_eq!(
            tab.selection.lineage_stack.active_node().unwrap().frame_id,
            Some(audio)
        );
        tab.timeline_type_filter.video = true;
        tab.select_packet_frame(pid, video, true);
        assert_eq!(tab.selection.selected_frame, Some(video));
        engine.reduce(AppCommand::SelectPacketFrame {
            packet: pid,
            frame: audio,
        });
        let tab = engine.active_tab();
        assert_eq!(tab.selection.selected_frame, Some(audio));
        assert_eq!(tab.selection.anchor, EntityAnchor::Packet(pid));
        engine.reduce(AppCommand::NavigateBack);
        assert_eq!(engine.active_tab().selection.selected_frame, Some(video));
        engine.reduce(AppCommand::NavigateForward);
        assert_eq!(engine.active_tab().selection.selected_frame, Some(audio));
    }

    #[test]
    fn arrival_sync_uses_the_closest_fragment_for_both_delta_and_reverse_lookup() {
        use analyzer_inputs::{ByteSource, PacketId, SessionBuilder, SessionOrigin, ingest};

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
        let b = SessionBuilder::new(analyzer_inputs::formats::FLV, SessionOrigin::LiveTransport)
            .snapshot(source, &mut draft)
            .unwrap();
        // This fixture defines explicit receive times for both captures.
        let source = ByteSource::from_bytes("a.flv", demo::build_demo_flv_bytes());
        let draft = ingest::flv::ingest_flv(&source).unwrap();
        let a = SessionBuilder::new(analyzer_inputs::formats::FLV, SessionOrigin::LiveTransport)
            .finish(source, draft)
            .unwrap();
        let (mut engine, _) =
            WorkspaceEngine::new(vec![("a".into(), None, a), ("b".into(), None, b)]);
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

        engine.reduce(AppCommand::SetFrameRange((5, 2)));
        assert_eq!(engine.active_tab().frame_range(), Some((2, 5)));
        engine.reduce(AppCommand::ClearRange);
        assert_eq!(engine.active_tab().frame_range(), None);
    }

    #[test]
    fn engine_select_display_byte_jumps_across_entities() {
        let mut engine = make_demo_engine();

        // Clicking byte 0 inside FLV header switches anchor to ContainerHeader and selects node
        engine.reduce(AppCommand::SelectDisplayByte(0));
        assert_eq!(
            engine.active_tab().selection.anchor,
            EntityAnchor::ContainerHeader
        );
        assert!(engine.active_tab().selection.selected_node_id.is_some());

        // Clicking inside a later packet/frame jumps to that entity
        let later_pkt = engine.active_tab().session.packets.last().unwrap().clone();
        let target_byte = later_pkt.byte_range.start;
        engine.reduce(AppCommand::SelectDisplayByte(target_byte));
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
    fn progressive_updates_preserve_navigation_and_cancellation_retires_the_task() {
        use analyzer_inputs::{ByteSource, FrameId, SessionBuilder, SessionOrigin, ingest};
        let mut engine = make_demo_engine();
        let original = engine.active_tab;
        let path = std::path::PathBuf::from("recording.flv");
        let start = |engine: &mut WorkspaceEngine| {
            let effects = engine.reduce(AppCommand::OpenPaths(vec![path.clone()]));
            let AppEffect::OpenFiles { task_id, .. } = effects[0] else {
                unreachable!()
            };
            task_id
        };
        let raw = demo::build_demo_flv_bytes();
        let mut builder =
            SessionBuilder::new(analyzer_inputs::formats::FLV, SessionOrigin::Recording);
        let mut prepare = |bytes| {
            let source = ByteSource::from_bytes("recording.flv", bytes);
            let mut draft = ingest::ingest_source(&source, analyzer_inputs::formats::FLV).unwrap();
            PreparedSession::new(builder.snapshot_appended(source, &mut draft).unwrap())
        };
        let prefix = prepare(raw.slice(..engine.active_tab().session.frames[7].byte_range.end + 4));
        let all = prepare(raw.clone());
        let first = |task_id| AppEvent::FilePrefix {
            task_id,
            title: "recording".into(),
            path: path.clone(),
            total_bytes: raw.len(),
            session: prefix.clone(),
        };
        let last = |task_id| AppEvent::FilesOpened {
            task_id,
            sessions: vec![("recording".into(), Some(path.clone()), all.clone())],
            errors: vec![],
        };
        let task = start(&mut engine);
        engine.apply_event(first(task));
        let tab = engine.active_tab;
        engine.reduce(AppCommand::OpenInView {
            view: AnalysisView::Bitstream,
            anchor: EntityAnchor::Frame(FrameId(5)),
        });
        engine.reduce(AppCommand::SelectByteOffset(2));
        let at = engine.active_tab().current_position();
        let target = engine.active_tab().time_target(180).unwrap();
        let ask = AppCommand::Locate(Location::Time(target));
        assert_eq!(
            engine.reduce(ask.clone()),
            vec![AppEffect::IndexTime {
                task_id: task,
                target: Some(target)
            }]
        );
        assert_eq!(at, engine.active_tab().current_position());
        assert_eq!(engine.active_tab().requested_time, Some(target));
        engine.reduce(AppCommand::SwitchTab(original));
        engine.apply_event(last(task));
        assert_eq!(engine.active_tab, original);
        assert_eq!(engine.tabs.len(), 3);
        let after = engine.tab_by_id(tab).unwrap();
        assert_eq!(after.current_position(), at);
        assert!(after.coverage.is_none());
        assert_eq!(after.session.source.len(), raw.len());
        let TimeMatch::Nearest(expected) = after.resolve_time(target) else {
            panic!()
        };
        engine.reduce(AppCommand::SwitchTab(tab));
        engine.reduce(ask);
        assert_eq!(engine.active_tab().selection.selected_frame, Some(expected));
        engine.reduce(AppCommand::NavigateBack);
        assert_eq!(engine.active_tab().current_position(), at);
        assert_eq!(engine.active_tab().requested_time, Some(target));
        engine.reduce(AppCommand::DismissTimeRequest);
        assert!(engine.active_tab().requested_time.is_none());
        let task = start(&mut engine);
        engine.apply_event(first(task));
        engine.reduce(AppCommand::CancelOpen(task));
        engine.apply_event(last(task));
        engine.apply_event(first(task));
        assert_eq!(engine.tabs.len(), 4);
        assert_eq!(engine.active_tab().session.frames.len(), 8);
        assert!(engine.active_tab().coverage.unwrap().task.is_none());
        let task = start(&mut engine);
        engine.apply_event(first(task));
        engine.reduce(AppCommand::CloseTab(engine.active_tab));
        engine.apply_event(last(task));
        assert_eq!(engine.tabs.len(), 4);
    }

    #[test]
    fn last_close_releases_selection_and_in_flight_opens_still_get_a_valid_source() {
        let mut engine = make_demo_engine();
        let closed = engine.active_tab;
        let weak = std::sync::Arc::downgrade(&engine.active_tab().session);
        engine.reduce(AppCommand::CloseTab(engine.tabs[1].id));
        let mut open = |name: &str| {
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
                        analyzer_inputs::Inputs::from_bytes(
                            name,
                            demo::build_demo_flv_bytes(),
                            None,
                        )
                        .unwrap(),
                    ),
                )],
                errors: Vec::new(),
            }
        };
        let first = open("first.flv");
        let second = open("second.flv");
        engine.reduce(AppCommand::SetEditingInput(true));
        engine.reduce(AppCommand::CloseTab(closed));
        assert!(engine.try_active_tab().is_none() && !engine.editing_input);
        assert!(weak.upgrade().is_none());
        assert!(engine.reduce(AppCommand::RequestExportSlice).is_empty());
        assert!(engine.reduce(AppCommand::CloseTab(closed)).is_empty());
        engine.apply_event(first);
        assert_eq!(engine.active_tab().title, "first.flv");
        assert_ne!(engine.active_tab, closed);
        engine.apply_event(second);
        assert_eq!(engine.active_tab().title, "second.flv");
        assert_eq!(engine.tabs.len(), 2);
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
                        analyzer_inputs::Inputs::from_bytes(
                            name,
                            demo::build_demo_flv_bytes(),
                            None,
                        )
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
            protocol: Some(analyzer_inputs::protocols::HTTP_FLV),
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
            .with_origin(analyzer_core::SessionOrigin::Reconstructed);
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
            protocol: Some(analyzer_inputs::protocols::HTTP_FLV),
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

    fn linked_live_pair() -> (WorkspaceEngine, AnalysisSession) {
        let mut engine = make_demo_engine();
        let primary = engine.active_tab;
        let target = engine.active_tab().selection.selected_frame;
        let effects = engine.reduce(AppCommand::StartLiveCapture {
            url: "https://example.test/live".into(),
            protocol: Some(analyzer_inputs::protocols::HTTP_FLV),
            strip_transport: false,
        });
        let AppEffect::StartLiveCapture { task_id, .. } = effects[0] else {
            panic!()
        };
        let snapshot = (*engine.tabs[1].session).clone();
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
        (engine, snapshot)
    }

    #[test]
    fn linked_live_secondary_preserves_sync_until_unlocked() {
        let (mut engine, mut snapshot) = linked_live_pair();
        let primary = engine.active_tab;
        let live = engine.secondary_tab.unwrap();
        let target = engine.active_tab().selection.selected_frame;
        let tail = snapshot.frames.last().map(|f| f.id);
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
    fn switching_to_a_live_reference_holds_the_pair_until_unlock() {
        for switch in [AppCommand::SwapComparison, AppCommand::SwitchTab] {
            let (mut engine, mut snapshot) = linked_live_pair();
            let primary = engine.active_tab;
            let live = engine.secondary_tab.unwrap();
            let target = engine.active_tab().inspected_frame();
            let tail = snapshot.frames.last().map(|f| f.id);
            engine.reduce(switch(live));
            assert_eq!(engine.active_tab, live);
            assert!(!engine.active_tab().live.following);
            assert_eq!(engine.active_tab().inspected_frame(), target);
            snapshot.revision += 1;
            engine.apply_event(AppEvent::LiveSnapshot {
                session_id: live,
                session: PreparedSession::new(snapshot),
            });
            assert_eq!(engine.active_tab().inspected_frame(), target);
            assert_eq!(engine.secondary_tab().unwrap().inspected_frame(), target);
            assert_eq!(engine.secondary_tab, Some(primary));
            engine.reduce(AppCommand::SetSecondaryTab(None));
            assert!(engine.active_tab().live.following);
            assert_eq!(engine.active_tab().inspected_frame(), tail);
        }
    }

    #[test]
    fn reversing_a_swap_restores_follow_unless_the_user_pinned_a_position() {
        for manual in [false, true] {
            let (mut engine, snapshot) = linked_live_pair();
            let primary = engine.active_tab;
            let live = engine.secondary_tab.unwrap();
            engine.reduce(AppCommand::SwapComparison(live));
            if manual {
                engine.reduce(AppCommand::SelectAnchor(EntityAnchor::Frame(
                    snapshot.frames[5].id,
                )));
            }
            let aligned = engine.active_tab().inspected_frame();
            engine.reduce(AppCommand::SwapComparison(primary));
            assert_eq!(engine.secondary_tab().unwrap().inspected_frame(), aligned);
            assert_eq!(engine.secondary_tab().unwrap().live.following, !manual);
            engine.reduce(AppCommand::CloseTab(primary));
            assert_eq!(
                engine.tab_by_id(live).unwrap().inspected_frame(),
                if manual {
                    aligned
                } else {
                    snapshot.frames.last().map(|f| f.id)
                }
            );
        }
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
    fn audio_programme_changes_invalidate_same_frame_decodes_and_survive_history() {
        use analyzer_core::FrameId;
        use analyzer_playback::AudioProgram::{Complete, Independent};
        let bytes: &[u8] = include_bytes!("../../decode/tests/programs.eac3");
        let session =
            analyzer_inputs::Inputs::from_bytes("programs.eac3", bytes.into(), None).unwrap();
        let (mut engine, _) = WorkspaceEngine::new(vec![("programmes".into(), None, session)]);
        engine.reduce(AppCommand::OpenInView {
            view: AnalysisView::Audio,
            anchor: EntityAnchor::Frame(FrameId(0)),
        });
        let tab = engine.active_tab();
        let StageDataKind::Audio { ref params, .. } = tab.stage_data else {
            panic!("expected an audio stage");
        };
        assert_eq!(
            params.program_choices().collect::<Vec<_>>(),
            [Independent(0), Complete(0), Independent(1), Complete(1)]
        );
        assert_eq!(params.declared_channels(Some(Independent(1))), Some(1));
        assert_eq!(params.declared_channels(Some(Complete(1))), None);
        assert_eq!(params.declared_channels(Some(Independent(7))), None);

        let session_id = tab.id;
        let primary = tab.decode_gen;
        let choose = |p| AppCommand::SetAudioProgram(Some(p));
        engine.reduce(choose(Independent(0)));
        engine.reduce(choose(Complete(7)));
        assert_eq!(engine.active_tab().decode_gen, primary);
        let effects = engine.reduce(choose(Complete(1)));
        let selected = engine.active_tab().decode_gen;
        assert_ne!(selected, primary);
        assert!(effects.iter().any(|e| matches!(e, AppEffect::DecodeFrame {
            frame_id: FrameId(0), decode_gen, ..
        } if *decode_gen == selected)));
        let ready = |decode_gen| AppEvent::AudioDecoded {
            session_id,
            frame_id: FrameId(0),
            decode_gen,
        };
        engine.apply_event(ready(primary));
        assert_eq!(engine.active_tab().pending_decode_frame, Some(FrameId(0)));
        engine.apply_event(ready(selected));
        assert_eq!(engine.active_tab().pending_decode_frame, None);

        engine.reduce(AppCommand::SetAudioCursor {
            channel: 2,
            sample: Some(398),
        });
        engine.reduce(AppCommand::SetSpectrumBin(Some(8)));
        engine.reduce(AppCommand::TogglePositionMark);
        engine.reduce(choose(Complete(1)));
        assert_eq!(engine.active_tab().decode_gen, selected);
        engine.reduce(choose(Independent(1)));
        let tab = engine.active_tab();
        assert_eq!(tab.audio_focus.channel, 0);
        assert_eq!((tab.audio_focus.sample, tab.audio_focus.bin), (None, None));
        let other = tab.decode_gen;
        engine.reduce(AppCommand::NextPositionMark);
        let tab = engine.active_tab();
        assert_ne!(tab.decode_gen, other);
        assert_eq!(tab.decode_program, Some(Complete(1)));
        assert_eq!(tab.audio_focus.channel, 2);
        assert_eq!(
            (tab.audio_focus.sample, tab.audio_focus.bin),
            (Some(398), Some(8))
        );
        engine.reduce(AppCommand::SelectAnchor(EntityAnchor::Frame(FrameId(1))));
        assert_eq!(engine.active_tab().decode_program, Some(Complete(1)));
        engine.reduce(AppCommand::SetAudioProgram(None));
        assert_eq!(engine.active_tab().decode_program, None);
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
            action: None,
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
        use analyzer_inputs::{ByteSource, SessionBuilder, SessionOrigin, ingest};
        let source = ByteSource::from_bytes("live.flv", demo::build_demo_flv_bytes());
        let mut draft = ingest::flv::ingest_flv(&source).unwrap();
        let mut builder =
            SessionBuilder::new(analyzer_inputs::formats::FLV, SessionOrigin::LiveTransport);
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
            protocol: Some(analyzer_inputs::protocols::HTTP_FLV),
            strip_transport: false,
        });
        let AppEffect::StartLiveCapture { task_id, .. } = effects[0] else {
            panic!()
        };
        engine.apply_event(AppEvent::LiveSessionStarted {
            task_id,
            title: "live".into(),
            session: PreparedSession::new(builder.snapshot(source.clone(), &mut draft).unwrap()),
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
                kind: crate::MetadataKind::Packet,
                ..
            }
        ));
        let view = tab.inspect_view.clone().unwrap();
        let field = tab
            .session
            .framing()
            .unwrap()
            .widths
            .binding(fid)
            .unwrap()
            .field;
        let prefix = view
            .tree
            .nodes
            .iter()
            .find(|n| n.desc.key == field)
            .unwrap();
        engine.reduce(AppCommand::SelectBit(wire_codec::BitPos::new(
            prefix.span.start.byte,
            3,
        )));
        let pin = engine.active_tab().current_position().field.unwrap();
        assert_eq!(pin.bit, Some(3));
        assert!(engine.active_tab().prefix_context(prefix.id).is_none());

        draft.packets[pid.0 as usize].frame_id = Some(fid);
        draft.frames[fid.0 as usize].packet_ids.push(pid);
        let effects = engine.apply_event(AppEvent::LiveSnapshot {
            session_id,
            session: PreparedSession::new(builder.snapshot(source.clone(), &mut draft).unwrap()),
        });
        let tab = engine.active_tab();
        assert_eq!(tab.selection.anchor, EntityAnchor::Packet(pid));
        assert_eq!(tab.selection.selected_frame, Some(fid));
        assert_eq!(
            tab.selection.lineage_stack.active_node().unwrap().frame_id,
            Some(fid)
        );
        assert!(matches!(tab.stage_data, StageDataKind::Video { frame_id, .. } if frame_id == fid));
        let refreshed = tab.inspect_view.as_ref().unwrap();
        assert!(refreshed.belongs_to(&tab.session));
        assert!(view.prefix_context(&tab.session, fid, prefix.id).is_none());
        assert_eq!(tab.current_position().field.as_ref(), Some(&pin));
        assert!(
            tab.prefix_context(tab.selection.selected_node_id.unwrap())
                .is_some()
        );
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
            session: PreparedSession::new(builder.snapshot(source, &mut draft).unwrap()),
        });
        assert!(
            matches!(effects.as_slice(), [AppEffect::DecodeFrame {frame_id, decode_gen, ..}]
            if *frame_id == fid && *decode_gen != old.decode_gen)
        );
        engine.apply_event(AppEvent::FrameDecoded(old));
        let tab = engine.active_tab();
        assert!(tab.decode_summary.is_none());
        assert_eq!(tab.pending_decode_frame, Some(fid));
        assert_eq!(tab.current_position().field.as_ref(), Some(&pin));
        assert!(!tab.live.following);
    }

    #[test]
    fn live_follow_uses_video_tail_and_pinning_preserves_inspector() {
        use analyzer_inputs::{ByteSource, SessionBuilder, SessionOrigin, ingest};
        let mut engine = make_demo_engine();
        let raw = demo::build_demo_flv_bytes();
        let mut builder =
            SessionBuilder::new(analyzer_inputs::formats::FLV, SessionOrigin::Reconstructed);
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
            PreparedSession::new(builder.snapshot(source, &mut draft).unwrap())
        };
        let effects = engine.reduce(AppCommand::StartLiveCapture {
            url: "http://localhost/live.flv".into(),
            protocol: Some(analyzer_inputs::protocols::HTTP_FLV),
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
    #[test]
    fn a_pin_follows_navigation_and_never_acts_as_a_prediction() {
        use analyzer_core::FrameId;
        let name = "translation.h265";
        let s = analyzer_inputs::Inputs::from_bytes(
            name,
            include_bytes!("../../decode/tests/translation.h265")
                .as_slice()
                .into(),
            Some(std::path::Path::new(name)),
        )
        .unwrap();
        let (mut engine, _) = WorkspaceEngine::new(vec![(name.into(), None, s)]);
        let select = |id| AppCommand::OpenInView {
            view: AnalysisView::Video,
            anchor: EntityAnchor::Frame(FrameId(id)),
        };
        engine.reduce(select(3));
        let pin = Some(VideoComparison::Pinned(FrameId(3)));
        engine.reduce(AppCommand::SetVideoComparison(pin));
        engine.reduce(select(5));
        let before = engine.active_tab().current_position();
        assert_eq!(before.video.comparison, pin);
        let slot = ReferenceSlot {
            slice: 0,
            list: 0,
            index: 1,
        };
        engine.reduce(AppCommand::FollowReference {
            from: FrameId(5),
            slot,
            sample: None,
        });
        engine.reduce(AppCommand::SwapPinnedFrame {
            from: FrameId(4),
            pinned: FrameId(3),
        });
        assert_eq!(engine.active_tab().current_position(), before);
        engine.reduce(AppCommand::SwapPinnedFrame {
            from: FrameId(5),
            pinned: FrameId(3),
        });
        assert_eq!(
            engine.active_tab().selection.selected_frame,
            Some(FrameId(3))
        );
        assert_eq!(
            engine.active_tab().video_focus.comparison,
            Some(VideoComparison::Pinned(FrameId(5)))
        );
        engine.reduce(AppCommand::NavigateBack);
        assert_eq!(engine.active_tab().current_position(), before);
        engine.reduce(AppCommand::SetVideoComparison(Some(
            VideoComparison::Reference(slot),
        )));
        assert_eq!(
            engine.active_tab().video_focus.comparison,
            Some(VideoComparison::Reference(slot))
        );
        engine.reduce(select(4));
        assert_eq!(engine.active_tab().video_focus.comparison, None);
    }

    #[test]
    fn following_a_real_hevc_slot_restores_the_exact_original_inspection() {
        let data = include_bytes!("../../decode/tests/translation.h265");
        let s = analyzer_inputs::Inputs::from_bytes(
            "translation.h265",
            data.as_slice().into(),
            Some(std::path::Path::new("translation.h265")),
        )
        .unwrap();
        let (mut engine, _) = WorkspaceEngine::new(vec![("translation.h265".into(), None, s)]);
        let from = analyzer_core::FrameId(5);
        engine.reduce(AppCommand::OpenInView {
            view: AnalysisView::Video,
            anchor: EntityAnchor::Frame(from),
        });
        let slot = ReferenceSlot {
            slice: 0,
            list: 0,
            index: 1,
        };
        let focus = VideoFocus {
            probe: Some((32, 32)),
            component: analyzer_playback::reconstruction::Component::Cr,
            comparison: Some(VideoComparison::Reference(slot)),
            graph: Some(ReferenceScope::Block),
        };
        engine.active_tab_mut().video_focus = focus;
        let before = engine.active_tab().current_position();
        engine.reduce(AppCommand::FollowReference {
            from,
            slot,
            sample: Some((32, 32)),
        });
        assert_eq!(
            engine.active_tab().selection.selected_frame,
            Some(analyzer_core::FrameId(3))
        );
        assert_eq!(engine.active_tab().video_focus.probe, Some((32, 32)));
        assert!(engine.active_tab().video_focus.comparison.is_none());
        engine.reduce(AppCommand::NavigateBack);
        assert_eq!(engine.active_tab().current_position(), before);
        engine.reduce(AppCommand::FollowReference {
            from,
            slot: ReferenceSlot { index: 0, ..slot },
            sample: None,
        });
        assert_eq!(engine.active_tab().current_position(), before);
    }
}
