//! The tree owns the latest selection. Keep one worker slot until cancellation
//! is acknowledged so rapid scrubbing cannot queue a replay for every byte.
use gpui::Context;

use super::EngineStore;

impl EngineStore {
    pub(super) fn drive_unit_syntax(&mut self, cx: &mut Context<Self>) {
        if self.engine.try_active_tab().is_none() {
            return;
        }
        let tab = self.engine.active_tab_mut();
        tab.reconcile_unit_request();
        if self.unit_running {
            return;
        }
        let Some(job) = tab.unit_job() else { return };
        self.unit_running = true;
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { job.run() })
                .await;
            let update = this.update(cx, |store, cx| {
                store.unit_running = false;
                if let Some(result) = result
                    && store.engine.try_active_tab().is_some()
                {
                    store.engine.active_tab_mut().finish_unit(result);
                }
                store.drive_unit_syntax(cx);
                cx.notify();
            });
            if update.is_err() {
                tracing::debug!(
                    operation = "picture.inspect",
                    "inspector closed before delivery"
                );
            }
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_app::{AnalysisView, AppCommand, InspectorTab, PreparedSession};
    use analyzer_core::{EntityAnchor, FrameId};
    use analyzer_inputs::Inputs;
    use wire_codec::{BitCoding, BitPos, NodeId};

    const VIDEO: &[u8] = include_bytes!("../../../../decode/tests/vp8.ivf");
    const LARGE: &[u8] = include_bytes!("../../../../decode/tests/vp8-segments.ivf");

    fn open(bytes: &[u8]) -> EngineStore {
        let session = Inputs::from_bytes("refs.ivf", bytes.to_vec().into(), None).unwrap();
        let mut store =
            EngineStore::new(vec![("test".into(), None, PreparedSession::new(session))]);
        store
            .engine
            .reduce(AppCommand::SetAnalysisView(AnalysisView::Bitstream));
        store
            .engine
            .reduce(AppCommand::SetInspectorTab(InspectorTab::SyntaxHex));
        store
    }

    fn select(store: &mut EngineStore, index: usize) -> NodeId {
        let id = store.active_tab().session.frames[index].sub_units[0];
        store
            .engine
            .reduce(AppCommand::SelectAnchor(EntityAnchor::SubUnit(id)));
        let tab = store.active_tab();
        let view = tab.inspect_view.as_ref().unwrap();
        let branch = view.tree.find_by_path("compressed_partitions").unwrap().id;
        assert!(tab.unit_job().is_none());
        assert!(
            tab.syntax_rows()
                .iter()
                .any(|row| row.id == branch && row.deferred)
        );
        branch
    }

    fn complete(store: &mut EngineStore) {
        let job = store
            .active_tab()
            .unit_job()
            .expect("expected an expansion");
        let result = job.run().expect("cancelled");
        assert!(store.engine.active_tab_mut().finish_unit(result));
        assert!(store.active_tab().unit_job().is_none());
    }

    #[test]
    fn disclosure_enriches_only_the_selected_branch_without_changing_records() {
        let mut store = open(VIDEO);
        let branch = select(&mut store, 0);
        let tab = store.active_tab();
        let parent = tab.inspect_view.clone().unwrap();
        let anchor = tab.selection.anchor;
        let domain = tab.byte_domain;
        let scope = tab.syntax_scope;
        let size = parent
            .tree
            .find_by_path("frame_tag.first_partition_size")
            .unwrap();
        let header = parent.tree.node_path(size.id);
        store.engine.reduce(AppCommand::SelectBit(size.span.start));
        assert!(store.active_tab().unit_job().is_none());
        assert_eq!(store.active_tab().selection.selected_node_id, Some(size.id));
        store.engine.reduce(AppCommand::ExpandSyntaxNode(branch));
        assert!(store.active_tab().unit_loading(branch));
        complete(&mut store);
        let tab = store.active_tab();
        assert_eq!(tab.unit_problem(branch), None);
        let view = tab.inspect_view.as_ref().unwrap();
        assert_eq!(view.raw_bytes, parent.raw_bytes);
        assert_eq!(view.target, parent.target);
        assert_eq!(tab.selection.anchor, anchor);
        assert_eq!(tab.byte_domain, domain);
        assert_eq!(tab.syntax_scope, scope);
        assert_eq!(tab.selection.selected_node_id, Some(branch));
        assert_eq!(tab.selection.selected_byte_offset, None);
        assert_eq!(view.tree.find_by_path(&header).unwrap().span, size.span);
        let level = view
            .tree
            .find_by_path("loop_filter.loop_filter_level")
            .unwrap();
        assert!(tab.visible_syntax_nodes().contains(&level.id));
        assert!(view.tree.find_by_path("macroblock[0].y_mode").is_some());
        let path = view.tree.node_path(branch);
        let target = view.target;
        let id = level.id;
        for visible in [false, true] {
            store.engine.reduce(AppCommand::TogglePathCollapsed {
                target,
                path: path.clone(),
            });
            assert_eq!(
                store.active_tab().visible_syntax_nodes().contains(&id),
                visible
            );
            assert!(store.active_tab().unit_job().is_none());
        }
    }

    #[test]
    fn a_late_bit_opens_the_right_page_in_record_coordinates() {
        let mut store = open(LARGE);
        let branch = select(&mut store, 0);
        let tab = store.active_tab();
        let view = tab.inspect_view.as_ref().unwrap();
        let region = view.unit_region(&tab.session, branch).unwrap();
        let unit = tab.session.sub_unit(region.unit).unwrap();
        let pos = BitPos::new(region.start + unit.byte_range.len() as u32 - 16, 5);
        store.engine.reduce(AppCommand::SelectBit(pos));
        complete(&mut store);
        let tab = store.active_tab();
        assert_eq!(tab.unit_problem(branch), None);
        let tree = &tab.inspect_view.as_ref().unwrap().tree;
        assert!(tree.has_omitted_ranges());
        assert_eq!(tab.selection.selected_byte_offset, Some(pos.byte as usize));
        let field = tree.get(tab.selection.selected_node_id.unwrap()).unwrap();
        assert_eq!(field.coding, BitCoding::Arithmetic);
        assert!(field.span.contains_bit(pos));
        assert!(tab.visible_syntax_nodes().contains(&field.id));
    }

    #[test]
    fn returning_to_the_same_unit_cannot_resurrect_an_old_request() {
        let mut store = open(VIDEO);
        let branch = select(&mut store, 1);
        store.engine.reduce(AppCommand::ExpandSyntaxNode(branch));
        let old = store.active_tab().unit_job().unwrap().run().unwrap();
        store
            .engine
            .reduce(AppCommand::SelectAnchor(EntityAnchor::Frame(FrameId(2))));
        let branch = select(&mut store, 1);
        store.engine.reduce(AppCommand::ExpandSyntaxNode(branch));
        assert!(!store.engine.active_tab_mut().finish_unit(old));
        assert!(store.active_tab().unit_loading(branch));
        complete(&mut store);
        assert_eq!(store.active_tab().unit_problem(branch), None);
    }

    #[test]
    fn arrow_keys_and_folding_cancel_only_the_requested_work() {
        let mut store = open(VIDEO);
        let branch = select(&mut store, 2);
        store.engine.reduce(AppCommand::SelectSyntaxNode(branch));
        let right = || AppCommand::MoveWithinTree { expand: true };
        store.engine.reduce(right());
        let first = store.active_tab().unit_job().unwrap();
        store.engine.reduce(right());
        assert!(!first.cancelled());
        store
            .engine
            .reduce(AppCommand::MoveWithinTree { expand: false });
        assert!(first.cancelled());
        assert!(first.run().is_none());
        assert!(!store.active_tab().unit_loading(branch));
        store.engine.reduce(right());
        let second = store.active_tab().unit_job().unwrap();
        store.engine.reduce(AppCommand::FoldSyntaxRoots);
        store.engine.active_tab_mut().reconcile_unit_request();
        assert!(second.cancelled());
        store.engine.reduce(AppCommand::SelectSyntaxNode(branch));
        store.engine.reduce(right());
        complete(&mut store);
        store.engine.reduce(right());
        let tab = store.active_tab();
        let view = tab.inspect_view.as_ref().unwrap();
        let child = view
            .tree
            .get(tab.selection.selected_node_id.unwrap())
            .unwrap();
        assert_eq!(child.parent, Some(branch));
        assert!(tab.unit_job().is_none());
    }

    #[test]
    fn a_hex_click_reveals_a_folded_range_and_only_the_last_click_wins() {
        let mut store = open(LARGE);
        let branch = select(&mut store, 0);
        store.engine.reduce(AppCommand::ExpandSyntaxNode(branch));
        complete(&mut store);
        let tab = store.active_tab();
        let view = tab.inspect_view.as_ref().unwrap();
        let region = view.unit_region(&tab.session, branch).unwrap();
        let unit = tab.session.sub_unit(region.unit).unwrap();
        let offset = region.start as usize + unit.byte_range.len() - 16;
        let projection = tab.byte_projection(view);
        let display = projection.to_display(offset).unwrap();
        assert_eq!(display, unit.byte_range.end - 16);
        assert!(view.tree.has_omitted_ranges());
        assert!(!view.tree.output_budget_exhausted);
        let last = view
            .tree
            .nodes
            .iter()
            .find(|node| node.name() == "later_symbols" && node.span.byte_range().contains(&offset))
            .unwrap();
        assert!(
            tab.syntax_rows()
                .iter()
                .any(|r| r.id == last.id && r.deferred)
        );
        store
            .engine
            .reduce(AppCommand::SelectDisplayByte(display - 1));
        let stale = store.active_tab().unit_job().unwrap().run().unwrap();
        store.engine.reduce(AppCommand::SelectDisplayByte(display));
        assert!(!store.engine.active_tab_mut().finish_unit(stale));
        complete(&mut store);
        let tab = store.active_tab();
        let view = tab.inspect_view.as_ref().unwrap();
        let field = view
            .tree
            .get(tab.selection.selected_node_id.unwrap())
            .unwrap();
        assert_eq!(field.coding, BitCoding::Arithmetic);
        assert!(field.span.contains_bit(BitPos::from_byte(offset)));
        assert_eq!(tab.selection.selected_byte_offset, Some(offset));
        let earlier = view
            .tree
            .nodes
            .iter()
            .find(|n| n.name() == "earlier_symbols" && n.span.wire_bits() > 0)
            .unwrap();
        let back = earlier.span.start;
        store
            .engine
            .reduce(AppCommand::ExpandSyntaxNode(earlier.id));
        complete(&mut store);
        let tab = store.active_tab();
        let view = tab.inspect_view.as_ref().unwrap();
        let first = view
            .tree
            .get(tab.selection.selected_node_id.unwrap())
            .unwrap();
        assert_eq!(first.coding, BitCoding::Arithmetic);
        assert!(first.span.contains_bit(back));
        let later = view
            .tree
            .nodes
            .iter()
            .find(|n| n.name() == "later_symbols" && n.span.wire_bits() > 0)
            .unwrap();
        let next = later.span.start;
        store.engine.reduce(AppCommand::ExpandSyntaxNode(later.id));
        complete(&mut store);
        let tab = store.active_tab();
        let view = tab.inspect_view.as_ref().unwrap();
        let field = view
            .tree
            .get(tab.selection.selected_node_id.unwrap())
            .unwrap();
        assert_eq!(field.coding, BitCoding::Arithmetic);
        assert!(field.span.contains_bit(next));
    }

    #[test]
    fn history_restores_a_pinned_symbol_without_inventing_a_hex_cursor() {
        let mut store = open(LARGE);
        let branch = select(&mut store, 0);
        let tab = store.active_tab();
        let view = tab.inspect_view.as_ref().unwrap();
        let end = view.tree.get(branch).unwrap().span.byte_range().end;
        store.engine.reduce(AppCommand::SelectByteOffset(end - 16));
        complete(&mut store);
        let id = store.active_tab().selection.selected_node_id.unwrap();
        store.engine.reduce(AppCommand::SelectSyntaxNode(id));
        let before = store.active_tab().current_position();
        let path = before.field.as_ref().unwrap().path.clone();
        store
            .engine
            .reduce(AppCommand::ToggleWatchPath(path.clone()));
        assert!(store.active_tab().watched_fields.contains(&path));
        store
            .engine
            .reduce(AppCommand::SelectAnchor(EntityAnchor::Frame(FrameId(1))));
        store.engine.reduce(AppCommand::NavigateBack);
        complete(&mut store);
        let tab = store.active_tab();
        assert!(tab.watched_fields.contains(&path));
        assert_eq!(tab.selection.selected_byte_offset, None);
        assert_eq!(tab.current_position(), before);
    }

    #[test]
    fn a_damaged_target_keeps_its_prefix_and_a_bad_reference_keeps_the_basic_fields() {
        let clean = open(VIDEO);
        let mut broken = VIDEO.to_vec();
        let range = clean.active_tab().session.frames[1].payload_range.clone();
        let tag = u32::from_le_bytes(broken[range.start..range.start + 4].try_into().unwrap());
        let size = 3 + ((tag & 0xffffff) >> 5);
        broken[range.start - 12..range.start - 8].copy_from_slice(&size.to_le_bytes());
        broken.drain(range.start + size as usize..range.end);
        let mut store = open(&broken);
        let target = select(&mut store, 1);
        store.engine.reduce(AppCommand::ExpandSyntaxNode(target));
        complete(&mut store);
        let tab = store.active_tab();
        let view = tab.inspect_view.as_ref().unwrap();
        let problem = tab.unit_problem(target).unwrap();
        assert!(!problem.contains("picture.inspect"));
        assert!(
            view.tree
                .find_by_path("loop_filter.loop_filter_level")
                .is_some()
        );
        assert!(
            view.tree
                .find_by_path("frame_tag.first_partition_size")
                .is_some()
        );
        assert!(!view.tree.diagnostics.is_empty());

        let next = select(&mut store, 2);
        let previous = store.active_tab().inspect_view.clone().unwrap();
        store.engine.reduce(AppCommand::ExpandSyntaxNode(next));
        complete(&mut store);
        let tab = store.active_tab();
        let view = tab.inspect_view.as_ref().unwrap();
        assert!(std::sync::Arc::ptr_eq(&previous, view));
        let problem = tab.unit_problem(next).unwrap();
        assert!(problem.contains('1'), "{problem}");
        assert!(!problem.contains("picture.inspect"));
        assert_eq!(tab.inspect_error, None);
        let control = view.tree.find_by_path("control_partition").unwrap();
        assert!(tab.visible_syntax_nodes().contains(&control.id));
        assert!(
            tab.visible_syntax_nodes()
                .contains(&view.tree.find_by_path("frame_type").unwrap().id)
        );
    }

    #[test]
    fn a_page_must_belong_to_the_same_source_revision_and_exact_frame() {
        let mut store = open(VIDEO);
        let branch = select(&mut store, 0);
        let tab = store.active_tab();
        let view = tab.inspect_view.as_ref().unwrap();
        let region = view.unit_region(&tab.session, branch).unwrap();
        let inspect = crate::playback()
            .unit_inspector(&tab.session, region.unit)
            .unwrap();
        let read = |s: &analyzer_core::AnalysisSession, index: usize| {
            let unit = s.sub_unit(s.frames[index].sub_units[0]).unwrap();
            inspect(s, unit, None, &mut || false).unwrap()
        };
        let other = open(VIDEO);
        let mut newer = tab.session.as_ref().clone();
        newer.revision += 1;
        for detail in [read(&other.active_tab().session, 0), read(&newer, 0)] {
            assert!(matches!(
                view.with_unit_page(&tab.session, region, detail),
                Err(analyzer_core::ExpansionError::SourceMismatch)
            ));
        }
        assert!(matches!(
            view.with_unit_page(&tab.session, region, read(&tab.session, 1)),
            Err(analyzer_core::ExpansionError::NoMatch)
        ));
        assert!(!view.unit_loaded(region.unit));
        assert_eq!(view.tree.get(branch).unwrap().id, branch);
    }

    #[test]
    fn contextual_fields_follow_complete_and_split_http_tags_in_their_own_coordinates() {
        // Three equal keyframes place the chunk boundary inside the middle tag.
        let ivf = open(VIDEO);
        let payload = &VIDEO[ivf.active_tab().session.frames[0].payload_range.clone()];
        let mut file = b"FLV\x01\x01\0\0\0\x09\0\0\0\0".to_vec();
        let size = (5 + payload.len()) as u32;
        for time in 0..3 {
            file.push(9);
            file.extend_from_slice(&size.to_be_bytes()[1..]);
            file.extend_from_slice(&[0, 0, time, 0, 0, 0, 0]);
            file.extend_from_slice(b"\x91vp08");
            file.extend_from_slice(payload);
            file.extend_from_slice(&(11 + size).to_be_bytes());
        }
        let session = analyzer_inputs::demo::http_flv_demo(file.into()).unwrap();
        let mut store =
            EngineStore::new(vec![("test".into(), None, PreparedSession::new(session))]);
        store
            .engine
            .reduce(AppCommand::SetAnalysisView(AnalysisView::Bitstream));
        let http = EntityAnchor::Transport(analyzer_core::TransportId(2));
        for (index, complete_tag) in [(0, true), (1, false)] {
            store.engine.reduce(AppCommand::SelectAnchor(http));
            let tab = store.active_tab();
            let frame = &tab.session.frames[index];
            let unit = frame.sub_units[0];
            let view = tab.inspect_view.as_ref().unwrap();
            let (tag, _) = view
                .transport_packet_nodes()
                .find(|&(_, p)| tab.session.packet(p).unwrap().frame_id == Some(frame.id))
                .unwrap();
            assert_eq!(view.transport_packet(tag).unwrap().1, complete_tag);
            store.engine.reduce(AppCommand::ExpandSyntaxNode(tag));
            let tab = store.active_tab();
            assert_eq!(tab.packet_branch.is_none(), complete_tag);
            let before = tab.inspect_view.clone().unwrap();
            let branch = before
                .tree
                .find_by_path("compressed_partitions")
                .unwrap()
                .id;
            let region = before.unit_region(&tab.session, branch).unwrap();
            assert_eq!(region.unit, unit);
            let start = region.start as usize;
            assert_eq!(&before.raw_bytes[start..start + payload.len()], payload);
            let local = start + payload.len() - 16;
            let display = tab.byte_projection(&before).to_display(local).unwrap();
            store.engine.reduce(AppCommand::SelectDisplayByte(display));
            complete(&mut store);
            let tab = store.active_tab();
            let view = tab.inspect_view.as_ref().unwrap();
            assert_eq!(tab.unit_problem(branch), None);
            assert_eq!(tab.selection.anchor, http);
            assert_eq!(tab.packet_branch.is_none(), complete_tag);
            assert_eq!(tab.selection.selected_byte_offset, Some(local));
            assert_eq!(view.raw_bytes, before.raw_bytes);
            assert_eq!(view.target, before.target);
            assert_eq!(tab.byte_projection(view).to_display(local), Some(display));
            let field = view
                .tree
                .get(tab.selection.selected_node_id.unwrap())
                .unwrap();
            assert_eq!(field.coding, BitCoding::Arithmetic);
            assert!(field.span.contains_bit(BitPos::from_byte(local)));
            assert_eq!(view.unit_region(&tab.session, branch), Some(region));
            if complete_tag {
                assert_eq!(view.transport_packet(tag), before.transport_packet(tag));
            }
        }
    }

    #[test]
    fn an_uninstalled_reader_and_unrelated_codecs_keep_the_ordinary_tree() {
        let session = Inputs::from_bytes("video.ivf", VIDEO.into(), None).unwrap();
        let unit = session.frames[0].sub_units[0];
        let (mut engine, _) = analyzer_app::WorkspaceEngine::from_prepared(vec![(
            "test".into(),
            None,
            PreparedSession::new(session),
        )]);
        engine.reduce(AppCommand::SetAnalysisView(AnalysisView::Bitstream));
        engine.reduce(AppCommand::SelectAnchor(EntityAnchor::SubUnit(unit)));
        let tab = engine.active_tab();
        let view = tab.inspect_view.as_ref().unwrap();
        let tokens = view.tree.find_by_path("token_partitions").unwrap();
        assert!(tab.visible_syntax_nodes().contains(&tokens.id));
        assert!(!tab.syntax_rows().iter().any(|r| r.deferred));
        let start = tokens.span.start;
        let id = tokens.id;
        engine.reduce(AppCommand::SelectBit(start));
        assert_eq!(engine.active_tab().selection.selected_node_id, Some(id));
        assert!(engine.active_tab().unit_job().is_none());

        for (bytes, frame) in [
            (
                include_bytes!("../../../../decode/tests/av1.ivf").as_slice(),
                0,
            ),
            (
                include_bytes!("../../../../decode/tests/vp9-refs.ivf").as_slice(),
                1,
            ),
        ] {
            let mut store = open(bytes);
            let units = store.active_tab().session.frames[frame].sub_units.clone();
            assert!(units.len() > 1);
            for unit in units {
                store
                    .engine
                    .reduce(AppCommand::SelectAnchor(EntityAnchor::SubUnit(unit)));
                let tab = store.active_tab();
                assert!(!tab.syntax_rows().iter().any(|r| r.deferred));
                assert!(
                    crate::playback()
                        .unit_inspector(&tab.session, unit)
                        .is_none()
                );
                assert!(tab.unit_job().is_none());
            }
        }
    }

    #[test]
    fn switching_tabs_hiding_a_layer_or_replacing_the_snapshot_discards_pending_work() {
        let sessions = ["first", "second"].map(|name| {
            let session = Inputs::from_bytes("video.ivf", VIDEO.into(), None).unwrap();
            (name.to_owned(), None, PreparedSession::new(session))
        });
        let mut store = EngineStore::new(sessions.into());
        let ids = [store.engine.tabs[0].id, store.engine.tabs[1].id];
        store
            .engine
            .reduce(AppCommand::SetAnalysisView(AnalysisView::Bitstream));
        let branch = select(&mut store, 0);
        store.engine.reduce(AppCommand::ExpandSyntaxNode(branch));
        let original = store.active_tab().unit_job().unwrap();
        store.engine.reduce(AppCommand::SwitchTab(ids[1]));
        store.engine.reduce(AppCommand::SwitchTab(ids[0]));
        assert!(original.cancelled());
        store.engine.reduce(AppCommand::ExpandSyntaxNode(branch));
        let hidden = store.active_tab().unit_job().unwrap();
        let mut scope = store.active_tab().syntax_scope;
        scope.layers = scope.layers.with(analyzer_app::SyntaxLayer::Codec, false);
        store.engine.reduce(AppCommand::SetSyntaxScope(scope));
        store.engine.active_tab_mut().reconcile_unit_request();
        assert!(hidden.cancelled());
        store
            .engine
            .reduce(AppCommand::SetSyntaxScope(Default::default()));
        store.engine.reduce(AppCommand::ExpandSyntaxNode(branch));
        let late = store.active_tab().unit_job().unwrap().run().unwrap();
        let tab = store.engine.active_tab_mut();
        std::sync::Arc::make_mut(&mut tab.session).revision += 1;
        assert!(!tab.finish_unit(late));
        tab.reconcile_unit_request();
        assert!(!tab.unit_loading(branch));
    }

    #[test]
    fn locating_an_existing_field_inside_a_folded_partition_reveals_its_exact_path() {
        let mut store = open(VIDEO);
        let branch = select(&mut store, 0);
        let view = store.active_tab().inspect_view.as_ref().unwrap();
        let control = view.tree.find_by_path("control_partition").unwrap();
        let path = view.tree.node_path(control.id);
        let span = control.span;
        let location = analyzer_app::Location::Field {
            target: view.target,
            id: control.id,
        };
        store.engine.reduce(AppCommand::Locate(location));
        assert!(store.active_tab().unit_loading(branch));
        complete(&mut store);
        let tab = store.active_tab();
        let view = tab.inspect_view.as_ref().unwrap();
        let selected = tab.selection.selected_node_id.unwrap();
        assert_eq!(view.tree.node_path(selected), path);
        assert_eq!(view.tree.get(selected).unwrap().span, span);
        assert!(tab.visible_syntax_nodes().contains(&selected));
        assert_eq!(tab.selection.selected_byte_offset, None);
    }
}
