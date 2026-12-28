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

    // Exercise the same one-level disclosures as the inspector. Expanding
    // a parent must never request replay for a still-folded descendant.
    fn open_parents(engine: &mut analyzer_app::WorkspaceEngine, id: NodeId) {
        let view = engine.active_tab().inspect_view.clone().unwrap();
        for ancestor in view
            .tree
            .ancestors_and_self(id)
            .into_iter()
            .take_while(|&a| a != id)
        {
            let path = view.tree.node_path(ancestor);
            if engine.active_tab().is_path_collapsed(view.target, &path) {
                assert!(
                    engine
                        .active_tab()
                        .visible_syntax_nodes()
                        .contains(&ancestor)
                );
                engine.reduce(AppCommand::TogglePathCollapsed {
                    target: view.target,
                    path,
                });
                assert!(engine.active_tab().unit_job().is_none());
            }
        }
        assert!(engine.active_tab().visible_syntax_nodes().contains(&id));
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
    fn a_locked_avc_pixel_opens_the_producing_macroblock_in_the_second_slice() {
        use analyzer_playback::{DecodeState, VideoDecoder};

        let session = Inputs::from_bytes(
            "multi.h264",
            include_bytes!("../../../../decode/tests/avc_cavlc.h264")
                .as_slice()
                .into(),
            Some(std::path::Path::new("multi.h264")),
        )
        .unwrap();
        let id = session.frames.last().unwrap().id;
        let mut decoder = crate::playback().video();
        let DecodeState::Ready(frame) = decoder.decode_frame(&session, id) else {
            panic!("multi-slice test picture");
        };
        let trace = decoder
            .trace_prediction(&session, id, &frame, (1, 32), || false)
            .unwrap();
        assert_eq!(trace.block.address, 8);
        let origin = trace.origin.unwrap();
        let slices = &session.picture_references(id).unwrap().slices;
        let first = slices[0].sub_unit_id;
        let second = slices[1].sub_unit_id;
        assert_eq!(origin.unit, second);
        let mut store =
            EngineStore::new(vec![("test".into(), None, PreparedSession::new(session))]);
        store
            .engine
            .reduce(AppCommand::SelectAnchor(EntityAnchor::SubUnit(first)));
        let path = reveal_origin(&mut store, origin);
        assert!(
            store
                .active_tab()
                .inspect_view
                .as_ref()
                .unwrap()
                .unit_loaded(second)
        );
        assert!(path.contains("macroblock[8]"), "{path}");
    }

    #[test]
    fn skipped_macroblocks_do_not_fill_the_record_with_empty_token_groups() {
        // First frame of a libvpx 3840x2160 grey clip, -b:v 2M -slices 1.
        // The repeated control bytes describe the uniform block predictions.
        let mut ivf = VIDEO[..32].to_vec();
        ivf[12..16].copy_from_slice(&[0, 15, 0x70, 8]);
        ivf[24..28].copy_from_slice(&1u32.to_le_bytes());
        ivf.extend_from_slice(&13914u32.to_le_bytes());
        ivf.extend_from_slice(&0u64.to_le_bytes());
        ivf.extend_from_slice(&[
            0xd0, 0xc9, 6, 0x9d, 1, 0x2a, 0, 15, 0x70, 8, 9, 7, 8, 0x85, 0x85, 0x88, 0x99, 0x84,
            0x88, 0x31, 2, 0, 6, 0x16, 4, 0xf7, 6, 0x81, 0x64, 0x9f, 0x6b, 0xdb, 0x9b,
        ]);
        ivf.extend_from_slice(&[0x27, 0x38, 0x7b].repeat(4625));
        ivf.extend_from_slice(&[0x27, 0x38, 0x64, 0, 0xe4, 0x40]);
        let mut store = open(&ivf);
        store
            .engine
            .reduce(AppCommand::SelectAnchor(EntityAnchor::Frame(FrameId(0))));
        let branch = store
            .active_tab()
            .inspect_view
            .as_ref()
            .unwrap()
            .tree
            .find_by_path("compressed_partitions")
            .unwrap()
            .id;
        store.engine.reduce(AppCommand::ExpandSyntaxNode(branch));
        complete(&mut store);
        let tab = store.active_tab();
        assert_eq!(tab.unit_problem(branch), None);
        let view = tab.inspect_view.as_ref().unwrap();
        assert!(view.has_unit_pages());
        assert!(!view.tree.output_budget_exhausted);
        assert!(view.tree.diagnostics.is_empty());
        assert!(view.tree.nodes.len() < 4096);
        assert!(
            view.tree
                .find_by_path("control_partition.symbols.macroblock[1].mb_skip_coeff")
                .is_some()
        );
        assert!(
            view.tree
                .find_by_path("token_partition[0].symbols.macroblock[1]")
                .is_none()
        );
        let tail = view
            .tree
            .find_by_path("token_partition[0].symbols.coder_tail")
            .unwrap();
        assert_eq!(tail.span.end, BitPos::from_byte(view.raw_bytes.len()));
    }

    #[test]
    fn a_split_motion_block_opens_its_own_control_partition() {
        use analyzer_playback::{DecodeState, VideoDecoder};
        let mut store = open(include_bytes!("../../../../decode/tests/vp8-motion.ivf"));
        let display = FrameId(3);
        store
            .engine
            .reduce(AppCommand::SelectAnchor(EntityAnchor::Frame(display)));
        let session = &store.active_tab().session;
        let DecodeState::Ready(frame) = crate::playback().video().decode_frame(session, display)
        else {
            panic!("expected a split-motion picture");
        };
        let origin = frame
            .blocks
            .as_ref()
            .unwrap()
            .regions()
            .unwrap()
            .origin((264, 0).into())
            .unwrap();
        assert_eq!(origin.resolve(session).unwrap().frame_id, display);
        let path = reveal_origin(&mut store, origin);
        assert!(
            path.contains("control_partition.symbols.macroblock[16]"),
            "{path}"
        );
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
        assert!(!tab.visible_syntax_nodes().contains(&level.id));
        assert!(
            tab.syntax_rows()
                .iter()
                .filter(|row| { view.tree.ancestors_and_self(row.id).contains(&branch) })
                .all(
                    |row| row.id == branch || view.tree.get(row.id).unwrap().parent == Some(branch)
                )
        );
        assert!(view.tree.find_by_path("macroblock[0].y_mode").is_some());
        let path = view.tree.node_path(branch);
        let target = view.target;
        let id = level.id;
        open_parents(&mut store.engine, id);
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

    fn reveal_origin(
        store: &mut EngineStore,
        origin: analyzer_playback::prediction::UnitOrigin,
    ) -> String {
        store
            .engine
            .reduce(AppCommand::RevealUnitSource(origin.clone()));
        complete(store);
        let tab = store.active_tab();
        let view = tab.inspect_view.as_ref().unwrap();
        let unit = origin.resolve(&tab.session).unwrap();
        let region = view.region_for_unit(&tab.session, unit.id).unwrap();
        let local = (origin.bits.start / 8) as usize;
        let byte = region.start as usize + local;
        assert_eq!(
            view.raw_bytes[byte],
            tab.session.source.as_slice()[unit.byte_range.start + local]
        );
        assert_eq!(tab.selection.selected_byte_offset, Some(byte));
        let selected = tab.selection.selected_node_id.unwrap();
        assert!(tab.visible_syntax_nodes().contains(&selected));
        let pos = BitPos::new(byte as u32, (origin.bits.start % 8) as u8);
        assert!(view.tree.get(selected).unwrap().span.contains_bit(pos));
        view.tree.node_path(selected)
    }

    #[test]
    fn prores_alpha_origins_open_the_exact_unaligned_leaf_in_both_record_shapes() {
        use analyzer_playback::VideoDecoder;
        let bytes = include_bytes!("../../../../decode/tests/prores-alpha.mkv");
        let session = Inputs::from_bytes("alpha.mkv", bytes.as_slice().into(), None).unwrap();
        let mut decoder = crate::playback().video();
        let mut store =
            EngineStore::new(vec![("alpha".into(), None, PreparedSession::new(session))]);
        for (record, point, suffix) in [
            (0, (0, 1), "entry[1].abs_minus_one"),
            (1, (14, 16), "entry[0].delta"),
        ] {
            let id = FrameId(record);
            store
                .engine
                .reduce(AppCommand::SelectAnchor(EntityAnchor::Frame(id)));
            let session = &store.active_tab().session;
            let state = decoder.decode_frame(session, id);
            let frame = state.frame().unwrap();
            let run =
                analyzer_runtime::dependencies::probe_alpha(session, id, frame, point, || false)
                    .unwrap()
                    .unwrap();
            let path = reveal_origin(&mut store, run.difference_origin);
            assert!(path.ends_with(suffix), "{path}");
            let path = reveal_origin(&mut store, run.run_origin);
            assert!(path.ends_with(".long_run"), "{path}");
        }
    }

    #[test]
    fn a_single_sample_run_reveals_just_the_one_bit_flag() {
        use analyzer_playback::VideoDecoder;
        let mut bytes = include_bytes!("../../../../decode/tests/prores-alpha.mkv").to_vec();
        // Same six-byte partition, now one initial sample and 255 repeats
        // of the following value. The first run has no length field.
        bytes[120..126].copy_from_slice(&[0xc0, 0x10, 0xc1, 0x40, 0x3f, 0x80]);
        let session = Inputs::from_bytes("single.mkv", bytes.into(), None).unwrap();
        let id = FrameId(0);
        let state = crate::playback().video().decode_frame(&session, id);
        let frame = state.frame().unwrap();
        let run =
            analyzer_runtime::dependencies::probe_alpha(&session, id, frame, (0, 0), || false)
                .unwrap()
                .unwrap();
        assert_eq!(run.run, 0..1);
        assert_eq!(run.run_origin.bits, 433..434);
        let mut store =
            EngineStore::new(vec![("alpha".into(), None, PreparedSession::new(session))]);
        store
            .engine
            .reduce(AppCommand::SelectAnchor(EntityAnchor::Frame(id)));
        let path = reveal_origin(&mut store, run.run_origin);
        assert!(path.ends_with("entry[0].single"), "{path}");
    }

    #[test]
    fn a_unit_relative_bit_can_open_a_late_page_from_another_record() {
        let mut store = open(LARGE);
        let session = &store.active_tab().session;
        let unit = session.sub_unit(session.frames[0].sub_units[0]).unwrap();
        let bit = ((unit.byte_range.len() - 16) * 8 + 5) as u64;
        let origin = analyzer_playback::prediction::UnitOrigin {
            source_id: session.source_id,
            revision: session.revision,
            unit: unit.id,
            bits: bit..bit + 1,
        };
        select(&mut store, 1);
        let path = reveal_origin(&mut store, origin);
        assert!(path.contains("token_partition"), "{path}");
        assert!(
            store
                .active_tab()
                .inspect_view
                .as_ref()
                .unwrap()
                .tree
                .has_omitted_ranges()
        );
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
        assert!(!tab.visible_syntax_nodes().contains(&last.id));
        // A byte jump still resolves a collapsed, deferred descendant.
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
    fn navigating_away_before_a_bit_or_path_loads_restores_the_original_intent() {
        let mut store = open(LARGE);
        let branch = select(&mut store, 0);
        let view = store.active_tab().inspect_view.as_ref().unwrap();
        let end = view.tree.get(branch).unwrap().span.end.byte;
        let pos = BitPos::new(end - 16, 5);
        store.engine.reduce(AppCommand::SelectBit(pos));
        let away_and_back = |store: &mut EngineStore| {
            let request = store.active_tab().unit_job().unwrap();
            store
                .engine
                .reduce(AppCommand::SelectAnchor(EntityAnchor::Frame(FrameId(1))));
            assert!(request.cancelled());
            store.engine.reduce(AppCommand::NavigateBack);
            complete(store);
        };
        away_and_back(&mut store);
        let tab = store.active_tab();
        let field = tab
            .inspect_view
            .as_ref()
            .unwrap()
            .tree
            .get(tab.selection.selected_node_id.unwrap())
            .unwrap();
        assert_eq!(field.coding, BitCoding::Arithmetic);
        assert!(field.span.contains_bit(pos));
        assert_eq!(tab.selection.selected_byte_offset, Some(pos.byte as usize));
        store.engine.reduce(AppCommand::SelectSyntaxNode(field.id));
        let expected = store.active_tab().current_position();
        store
            .engine
            .reduce(AppCommand::SelectAnchor(EntityAnchor::Frame(FrameId(2))));
        store.engine.reduce(AppCommand::NavigateBack);
        away_and_back(&mut store);
        assert_eq!(store.active_tab().current_position(), expected);
    }

    #[test]
    fn missing_history_or_invalid_control_preserves_the_unread_token_bytes() {
        let clean = open(VIDEO);
        for index in [1, 0] {
            let range = clean.active_tab().session.frames[index]
                .payload_range
                .clone();
            let mut ivf = VIDEO[..32].to_vec();
            ivf[24..28].copy_from_slice(&1u32.to_le_bytes());
            ivf.extend_from_slice(&VIDEO[range.start - 12..range.end]);
            if index == 0 {
                ivf[44 + 10] = 0x80; // Reserved keyframe colour space.
            }
            let mut store = open(&ivf);
            let branch = select(&mut store, 0);
            let before = store.active_tab().inspect_view.clone().unwrap();
            let original = before
                .tree
                .find_by_path("compressed_partitions.token_partitions")
                .unwrap();
            let pos = BitPos::new(original.span.end.byte - 1, 6);
            store.engine.reduce(AppCommand::SelectBit(pos));
            complete(&mut store);
            let tab = store.active_tab();
            assert!(tab.unit_problem(branch).is_some());
            let view = tab.inspect_view.as_ref().unwrap();
            let tree = &view.tree;
            let token = tree
                .find_by_path("compressed_partitions.token_partitions")
                .unwrap();
            assert_eq!(token.span, original.span);
            assert_eq!(token.value, original.value);
            assert_eq!(tree.node_at_bit(pos), wire_codec::BitHit::Node(token.id));
            assert_eq!(tab.selection.selected_node_id, Some(token.id));
            assert_eq!(
                tree.nodes
                    .iter()
                    .filter(|n| n.parent == Some(branch))
                    .count(),
                2
            );
            assert!(!tree.diagnostics.is_empty());
            if index == 0 {
                let color = tree
                    .find_by_path("control_partition.symbols.color_space")
                    .unwrap();
                assert_eq!(tree.diagnostics[0].node_id, color.id);
            }
        }
    }

    #[test]
    fn a_redisplayed_vp9_pixel_opens_the_hidden_producers_block() {
        use analyzer_playback::{DecodeState, VideoDecoder};
        let mut store = open(include_bytes!("../../../../decode/tests/vp9-440-refs.ivf"));
        let display = FrameId(3);
        store
            .engine
            .reduce(AppCommand::SelectAnchor(EntityAnchor::Frame(display)));
        let session = &store.active_tab().session;
        let DecodeState::Ready(frame) = crate::playback().video().decode_frame(session, display)
        else {
            panic!("expected a redisplayed picture");
        };
        let probe = frame.blocks.as_ref().unwrap().regions().unwrap();
        let origin = probe.origin((129, 96).into()).unwrap();
        assert_eq!(origin.bits, 22184..22224);
        assert_eq!(origin.resolve(session).unwrap().frame_id, FrameId(1));
        let path = reveal_origin(&mut store, origin);
        assert_eq!(
            store.active_tab().selection.selected_frame,
            Some(FrameId(1))
        );
        assert!(path.contains("block[220]"), "{path}");
    }

    #[test]
    fn vp9_expansion_and_comparison_replay_the_selected_record_and_its_peers() {
        let mut store = open(include_bytes!("../../../../decode/tests/vp9.ivf"));
        let unit = store.active_tab().session.frames[1].sub_units[0];
        store
            .engine
            .reduce(AppCommand::SelectAnchor(EntityAnchor::SubUnit(unit)));
        let tab = store.active_tab();
        let before = tab.inspect_view.clone().unwrap();
        let branch = before.tree.find_by_path("coded_frame").unwrap().id;
        assert!(
            tab.syntax_rows()
                .iter()
                .any(|r| r.id == branch && r.deferred)
        );
        assert!(tab.unit_job().is_none());
        store.engine.reduce(AppCommand::ExpandSyntaxNode(branch));
        complete(&mut store);
        let tab = store.active_tab();
        let view = tab.inspect_view.clone().unwrap();
        assert_eq!(view.raw_bytes, before.raw_bytes);
        assert_eq!(view.target, before.target);
        assert!(view.unit_loaded(unit));
        assert!(
            view.tree
                .find_by_path("tile[0].symbols.superblock[0]")
                .is_some()
        );
        let level = view
            .tree
            .find_by_path("loop_filter_params.loop_filter_level")
            .unwrap();
        store.engine.reduce(AppCommand::SelectSyntaxNode(level.id));
        let tab = store.active_tab();
        let position = tab.current_position();
        let report = tab.field_query().unwrap().run(|| false).unwrap();
        assert_eq!(report.current, "5");
        assert_eq!(report.readings[0].value.as_deref(), Some("1"));
        assert_eq!(report.readings[1].value.as_deref(), Some("1"));
        assert_eq!(tab.current_position(), position);
        assert!(std::sync::Arc::ptr_eq(
            tab.inspect_view.as_ref().unwrap(),
            &view
        ));
    }

    #[test]
    fn vp9_field_comparison_uses_the_displayed_member_after_a_hidden_update() {
        // FFmpeg trace_headers gives filter levels 2, (4 hidden, 12 shown), 15.
        let mut store = open(include_bytes!("../../../../decode/tests/vp9-refs.ivf"));
        let frames = &store.active_tab().session.frames;
        let first = frames[0].sub_units[0];
        let second = frames[1].sub_units[1];
        for (unit, current, peer) in [(first, "2", "12"), (second, "12", "2")] {
            store
                .engine
                .reduce(AppCommand::SelectAnchor(EntityAnchor::SubUnit(unit)));
            let tab = store.active_tab();
            let branch = tab
                .inspect_view
                .as_ref()
                .unwrap()
                .region_for_unit(&tab.session, unit)
                .unwrap()
                .branch;
            store.engine.reduce(AppCommand::ExpandSyntaxNode(branch));
            complete(&mut store);
            let view = store.active_tab().inspect_view.clone().unwrap();
            let level = view
                .tree
                .find_by_path("loop_filter_params.loop_filter_level")
                .unwrap();
            store.engine.reduce(AppCommand::SelectSyntaxNode(level.id));
            let report = store
                .active_tab()
                .field_query()
                .unwrap()
                .run(|| false)
                .unwrap();
            assert_eq!(report.current, current);
            assert_eq!(report.readings[0].value.as_deref(), Some(peer));
        }
    }

    #[test]
    fn comparing_contextual_fields_uses_each_peers_own_frame() {
        let mut store = open(VIDEO);
        let branch = select(&mut store, 1);
        store.engine.reduce(AppCommand::ExpandSyntaxNode(branch));
        complete(&mut store);
        let original = store.active_tab().inspect_view.clone().unwrap();
        let field = original
            .tree
            .find_by_path("loop_filter.loop_filter_level")
            .unwrap();
        store.engine.reduce(AppCommand::SelectSyntaxNode(field.id));
        let before = store.active_tab().current_position();
        let query = || store.active_tab().field_query().unwrap();
        let mut checks = 0;
        let cancelled = query().run(|| {
            checks += 1;
            checks == 3
        });
        assert!(cancelled.is_none());
        let result = query().run(|| false).unwrap();
        assert_eq!(result.current, "0");
        assert_eq!(result.readings[0].value.as_deref(), Some("7"));
        assert_eq!(result.readings[1].value.as_deref(), Some("4"));
        assert_eq!(store.active_tab().current_position(), before);
        assert!(std::sync::Arc::ptr_eq(
            store.active_tab().inspect_view.as_ref().unwrap(),
            &original
        ));
    }

    #[test]
    fn comparison_follows_a_late_group_when_its_partition_moves() {
        // Two copies of a keyframe with different amounts of control padding.
        // The selected byte in the first record lies beyond the second record.
        let original = &LARGE[open(LARGE).active_tab().session.frames[0]
            .payload_range
            .clone()];
        let mut padded = original.to_vec();
        let tag = u32::from_le_bytes(original[..4].try_into().unwrap()) & 0xff_ffff;
        let end = 10 + (tag >> 5) as usize;
        padded[..3].copy_from_slice(&(tag + (64 << 5)).to_le_bytes()[..3]);
        padded.splice(end..end, [0; 64]);
        let mut ivf = LARGE[..32].to_vec();
        ivf[24..28].copy_from_slice(&2u32.to_le_bytes());
        for (timestamp, payload) in [(0u64, padded.as_slice()), (1, original)] {
            ivf.extend_from_slice(&(payload.len() as u32).to_le_bytes());
            ivf.extend_from_slice(&timestamp.to_le_bytes());
            ivf.extend_from_slice(payload);
        }
        let mut store = open(&ivf);
        let branch = select(&mut store, 0);
        let view = store.active_tab().inspect_view.as_ref().unwrap();
        let pos = BitPos::new(view.tree.get(branch).unwrap().span.end.byte - 16, 5);
        store.engine.reduce(AppCommand::SelectBit(pos));
        complete(&mut store);
        let tab = store.active_tab();
        let report = tab.field_query().unwrap().run(|| false).unwrap();
        assert!(
            report
                .path
                .contains("token_partition[0].symbols.macroblock[")
        );
        assert_eq!(report.readings.len(), 1);
        assert_eq!(report.readings[0].problem, None);
        assert_eq!(report.readings[0].value.as_ref(), Some(&report.current));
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

        let level = view
            .tree
            .find_by_path("loop_filter.loop_filter_level")
            .unwrap()
            .id;
        store.engine.reduce(AppCommand::SelectSyntaxNode(level));
        let report = store
            .active_tab()
            .field_query()
            .unwrap()
            .run(|| false)
            .unwrap();
        assert_eq!(report.readings[0].value.as_deref(), Some("7"));
        assert!(report.readings[1].value.is_none());
        assert!(report.readings[1].problem.as_deref().unwrap().contains('1'));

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
        let frame_type = view.tree.find_by_path("frame_type").unwrap().id;
        open_parents(&mut store.engine, frame_type);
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

    // The first three records of VIDEO are a keyframe and two interframes.
    fn enhanced_flv(ivf: &EngineStore, records: [usize; 3]) -> Vec<u8> {
        let mut file = b"FLV\x01\x01\0\0\0\x09\0\0\0\0".to_vec();
        for (i, record) in records.into_iter().enumerate() {
            let payload = &VIDEO[ivf.active_tab().session.frames[record]
                .payload_range
                .clone()];
            let size = (5 + payload.len()) as u32;
            file.push(9);
            file.extend_from_slice(&size.to_be_bytes()[1..]);
            file.extend_from_slice(&[0, 0, (i * 33) as u8, 0, 0, 0, 0]);
            file.extend_from_slice(if record == 0 {
                b"\x91vp08"
            } else {
                b"\xa1vp08"
            });
            file.extend_from_slice(payload);
            file.extend_from_slice(&(11 + size).to_be_bytes());
        }
        file
    }

    #[test]
    fn contextual_fields_follow_complete_and_split_http_tags_in_their_own_coordinates() {
        // Three equal keyframes place the chunk boundary inside the middle tag.
        let ivf = open(VIDEO);
        let payload = &VIDEO[ivf.active_tab().session.frames[0].payload_range.clone()];
        let file = enhanced_flv(&ivf, [0; 3]);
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
            let report = tab.field_query().unwrap().run(|| false).unwrap();
            assert!(!report.readings.is_empty());
            for peer in report.readings {
                assert_eq!(peer.value.as_ref(), Some(&report.current));
            }
            if complete_tag {
                assert_eq!(view.transport_packet(tag), before.transport_packet(tag));
            }
        }
    }

    #[test]
    fn live_pages_survive_appends_but_not_late_damage_or_recovery() {
        use analyzer_app::{AppEffect, AppEvent};
        use analyzer_inputs::{
            ByteSource, HttpPartKind, SessionBuilder, SessionOrigin, TransportEvent, TransportId,
            WireRecord,
        };

        let file = enhanced_flv(&open(VIDEO), [0, 1, 2]);
        let source = ByteSource::from_bytes("live.flv", file.into());
        for split in [None, Some(false), Some(true)] {
            let mut draft = analyzer_inputs::ingest::flv::ingest_flv(&source).unwrap();
            let transport = TransportId(0);
            if let Some(split) = split {
                let media = 13..source.len() - if split { 12 } else { 0 };
                draft.transport.push(TransportEvent {
                    id: transport,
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
                        bytes: source.slice_bytes(media.clone()).unwrap(),
                        data_range: 0..media.len(),
                        media: Some(analyzer_core::WireMediaMapping {
                            wire_start: 0,
                            source: media,
                        }),
                    }),
                });
            }
            let origin = if split.is_some() {
                SessionOrigin::Reconstructed
            } else {
                SessionOrigin::LiveTransport
            };
            let mut builder = SessionBuilder::new(analyzer_inputs::formats::FLV, origin);
            let first = builder
                .snapshot_appended(source.clone(), &mut draft)
                .unwrap();
            let mut store = EngineStore::new(vec![]);
            let effects = store.engine.reduce(AppCommand::StartLiveCapture {
                url: "https://example.test/live".into(),
                protocol: Some(analyzer_inputs::protocols::HTTP_FLV),
                strip_transport: false,
            });
            let AppEffect::StartLiveCapture { task_id, .. } = effects[0] else {
                panic!()
            };
            store.engine.apply_event(AppEvent::LiveSessionStarted {
                task_id,
                title: "live".into(),
                session: PreparedSession::new(first),
            });
            store
                .engine
                .reduce(AppCommand::SetAnalysisView(AnalysisView::Bitstream));
            store
                .engine
                .reduce(AppCommand::SetInspectorTab(InspectorTab::SyntaxHex));
            let frame = FrameId(2);
            if let Some(split) = split {
                store
                    .engine
                    .reduce(AppCommand::SelectAnchor(EntityAnchor::Transport(transport)));
                let tab = store.active_tab();
                let view = tab.inspect_view.as_ref().unwrap();
                let tag = view
                    .transport_packet_nodes()
                    .find(|&(_, p)| tab.session.packet(p).unwrap().frame_id == Some(frame))
                    .unwrap()
                    .0;
                store.engine.reduce(AppCommand::ExpandSyntaxNode(tag));
                assert_eq!(store.active_tab().packet_branch.is_some(), split);
            } else {
                store
                    .engine
                    .reduce(AppCommand::SelectAnchor(EntityAnchor::Frame(frame)));
            }
            let branch = |s: &EngineStore| {
                s.active_tab()
                    .inspect_view
                    .as_ref()
                    .unwrap()
                    .tree
                    .find_by_path("compressed_partitions")
                    .unwrap()
                    .id
            };
            let apply = |s: &mut EngineStore, session| {
                s.engine.apply_event(AppEvent::LiveSnapshot {
                    session_id: s.engine.active_tab,
                    session: PreparedSession::new(session),
                });
                s.engine.active_tab_mut().reconcile_unit_request();
            };
            store
                .engine
                .reduce(AppCommand::ExpandSyntaxNode(branch(&store)));
            let pending = store.active_tab().unit_job().unwrap().run().unwrap();
            let stable = builder
                .snapshot_appended(source.clone(), &mut draft)
                .unwrap();
            assert!(stable.extends_revision(store.active_tab().session.revision));
            apply(&mut store, stable);
            assert!(store.engine.active_tab_mut().finish_unit(pending));
            let original = store.active_tab().inspect_view.clone().unwrap();
            let field = original
                .tree
                .find_by_path("macroblock[0].subblock[2].sub_mv_ref")
                .unwrap();
            let path = original.tree.node_path(field.id);
            store.engine.reduce(AppCommand::SelectSyntaxNode(field.id));
            apply(
                &mut store,
                builder
                    .snapshot_appended(source.clone(), &mut draft)
                    .unwrap(),
            );
            assert!(std::sync::Arc::ptr_eq(
                &original,
                store.active_tab().inspect_view.as_ref().unwrap()
            ));

            for damaged in [true, false] {
                draft.frames[1].is_corrupted = damaged;
                builder.reset_diagnostics();
                let next = builder
                    .snapshot_appended(source.clone(), &mut draft)
                    .unwrap();
                apply(&mut store, next);
                let tab = store.active_tab();
                let view = tab.inspect_view.as_ref().unwrap();
                assert!(!view.has_unit_pages());
                assert!(view.tree.find_by_path(&path).is_none());
                assert_eq!(tab.packet_branch.is_some(), split == Some(true));
                complete(&mut store);
                let tab = store.active_tab();
                assert_eq!(tab.unit_problem(branch(&store)).is_some(), damaged);
                if !damaged {
                    assert_eq!(tab.current_position().field.unwrap().path, path);
                }
                assert_eq!(
                    tab.inspect_view
                        .as_ref()
                        .unwrap()
                        .tree
                        .find_by_path(&path)
                        .is_some(),
                    !damaged
                );
            }
        }
    }

    #[test]
    fn a_locked_hevc_pixel_opens_the_coding_unit_in_the_second_segment() {
        use analyzer_playback::{DecodeState, VideoDecoder};
        let session = Inputs::from_source(
            analyzer_core::ByteSource::from_bytes(
                "slices.h265",
                include_bytes!("../../../../decode/tests/open_gop.h265")
                    .as_slice()
                    .into(),
            ),
            analyzer_inputs::formats::HEVC_ANNEX_B,
        )
        .unwrap();
        let id = session
            .frames
            .iter()
            .find(|f| f.kind == analyzer_core::FrameKind::VideoKey)
            .unwrap()
            .id;
        let mut decoder = crate::playback().video();
        let DecodeState::Ready(frame) = decoder.decode_frame(&session, id) else {
            panic!("expected the cropped multi-slice IDR");
        };
        let trace = decoder
            .trace_prediction(&session, id, &frame, (1, 32), || false)
            .unwrap();
        let origin = trace.origin.unwrap();
        let slices = &session.picture_references(id).unwrap().slices;
        assert_eq!(origin.unit, slices[1].sub_unit_id);
        let first = slices[0].sub_unit_id;
        let mut store =
            EngineStore::new(vec![("test".into(), None, PreparedSession::new(session))]);
        store
            .engine
            .reduce(AppCommand::SelectAnchor(EntityAnchor::SubUnit(first)));
        let path = reveal_origin(&mut store, origin);
        assert!(path.contains("coding_tree_unit[3].coding_unit["), "{path}");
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
        assert!(!tab.visible_syntax_nodes().contains(&tokens.id));
        let start = tokens.span.start;
        let id = tokens.id;
        open_parents(&mut engine, id);
        assert!(!engine.active_tab().syntax_rows().iter().any(|r| r.deferred));
        engine.reduce(AppCommand::SelectBit(start));
        assert_eq!(engine.active_tab().selection.selected_node_id, Some(id));
        assert!(engine.active_tab().unit_job().is_none());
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
    fn av1_follows_the_same_picture_field_across_configuration_and_delimiter_obus() {
        let mut store = open(include_bytes!("../../../../decode/tests/av1.ivf"));
        let s = &store.active_tab().session;
        let units = s.frames[1].sub_units.clone();
        assert_eq!(units.len(), 2);
        assert!(crate::playback().unit_inspector(s, units[0]).is_none());
        assert!(
            crate::playback()
                .unit_inspector(s, s.frames[0].sub_units[1])
                .is_none()
        );
        let id = units[1];
        store
            .engine
            .reduce(AppCommand::SelectAnchor(EntityAnchor::SubUnit(id)));
        let tab = store.active_tab();
        let before = tab.inspect_view.clone().unwrap();
        let region = before.region_for_unit(&tab.session, id).unwrap();
        assert!(
            tab.syntax_rows()
                .iter()
                .any(|r| r.id == region.branch && r.deferred)
        );
        assert!(tab.unit_job().is_none());
        let order = before
            .tree
            .find_by_path("uncompressed_header.order_hint")
            .unwrap();
        let (path, span) = (before.tree.node_path(order.id), order.span);
        store
            .engine
            .reduce(AppCommand::Locate(analyzer_app::Location::Field {
                target: before.target,
                id: order.id,
            }));
        complete(&mut store);
        let tab = store.active_tab();
        let view = tab.inspect_view.clone().unwrap();
        assert_eq!(tab.unit_problem(region.branch), None);
        assert_eq!(view.raw_bytes, before.raw_bytes);
        assert_eq!(view.target, before.target);
        assert_eq!(
            view.tree.node_path(tab.selection.selected_node_id.unwrap()),
            path
        );
        assert_eq!(view.tree.find_by_path(&path).unwrap().span, span);
        let q = view
            .tree
            .find_by_path("uncompressed_header.quantization_params.base_q_idx")
            .unwrap();
        store.engine.reduce(AppCommand::SelectSyntaxNode(q.id));
        let tab = store.active_tab();
        let position = tab.current_position();
        let result = tab.field_query().unwrap().run(|| false).unwrap();
        // FFmpeg trace_headers. The previous coded OBU is third, the
        // next is second. Both comparisons must use their own references.
        assert_eq!(result.current, "128");
        assert_eq!(result.readings[0].value.as_deref(), Some("15"));
        assert_eq!(result.readings[1].value.as_deref(), Some("128"));
        assert_eq!(tab.current_position(), position);
        assert!(std::sync::Arc::ptr_eq(
            tab.inspect_view.as_ref().unwrap(),
            &view
        ));
    }

    #[test]
    fn av1_source_navigation_selects_the_component_owner() {
        use analyzer_playback::{
            DecodeState, VideoDecoder, prediction::TracePoint, reconstruction::Component,
        };
        let mut store = open(include_bytes!("../../../../decode/tests/av1-ref.ivf"));
        let display = FrameId(2);
        store
            .engine
            .reduce(AppCommand::SelectAnchor(EntityAnchor::Frame(display)));
        let session = &store.active_tab().session;
        let DecodeState::Ready(frame) = crate::playback().video().decode_frame(session, display)
        else {
            panic!("expected the AV1 reference picture");
        };
        let probe = frame.blocks.as_ref().unwrap().regions().unwrap();
        let origin = |component| {
            probe
                .origin(TracePoint {
                    visible: (48, 32),
                    component,
                })
                .unwrap()
        };
        let y = origin(Component::Y);
        let cb = origin(Component::Cb);
        assert_eq!(cb, origin(Component::Cr));
        assert_eq!(cb.bits, 351..364);
        let y_path = reveal_origin(&mut store, y);
        let cb_path = reveal_origin(&mut store, cb);
        assert!(cb_path.contains("block["), "{cb_path}");
        assert_ne!(cb_path, y_path);
    }

    #[test]
    fn an_av1_redisplay_opens_the_one_bit_block_in_the_producing_obu() {
        use analyzer_playback::{DecodeState, VideoDecoder};
        let mut store = open(include_bytes!("../../../../decode/tests/av1-ref.ivf"));
        let display = FrameId(4);
        store
            .engine
            .reduce(AppCommand::SelectAnchor(EntityAnchor::Frame(display)));
        let session = &store.active_tab().session;
        let DecodeState::Ready(frame) = crate::playback().video().decode_frame(session, display)
        else {
            panic!("expected a redisplayed picture");
        };
        let probe = frame.blocks.as_ref().unwrap().regions().unwrap();
        let origin = probe.origin((127, 95).into()).unwrap();
        assert_eq!(origin.bits, 2932..2933);
        let graph = session.presentation();
        let picture = graph.picture(graph.displays()[4].target.unwrap()).unwrap();
        let action = graph.action(picture.producer).unwrap();
        assert!(action.display.is_none());
        assert_eq!(action.record, FrameId(1));
        assert_eq!(origin.unit, action.units[0]);
        let path = reveal_origin(&mut store, origin);
        assert_eq!(
            store.active_tab().selection.selected_frame,
            Some(FrameId(1))
        );
        assert!(path.contains("block[668]"), "{path}");
    }

    #[test]
    fn av1_expands_both_tile_groups_from_their_own_hex_ranges() {
        let mut store = open(include_bytes!("../../../../decode/tests/av1-tiles.ivf"));
        store
            .engine
            .reduce(AppCommand::SelectAnchor(EntityAnchor::Frame(FrameId(0))));
        // The record also indexes the sequence header nested inside the
        // configuration OBU. Only the picture action owns the three coded OBUs.
        let graph = store.active_tab().session.presentation();
        let action = graph.action(graph.displays()[0].trigger).unwrap();
        let [header, left, right]: [_; 3] = action.units.as_slice().try_into().unwrap();
        let original = store.active_tab().inspect_view.clone().unwrap();
        for (tile, unit, byte) in [(1, right, 1496), (0, left, 970)] {
            let tab = store.active_tab();
            let pre = tab.inspect_view.clone().unwrap();
            let region = pre.region_for_unit(&tab.session, unit).unwrap();
            open_parents(&mut store.engine, region.branch);
            assert!(
                store
                    .active_tab()
                    .syntax_rows()
                    .iter()
                    .any(|r| r.id == region.branch && r.deferred)
            );
            let pos = BitPos::new(byte, 4);
            assert!(pre.tree.get(region.branch).unwrap().span.contains_bit(pos));
            store.engine.reduce(AppCommand::SelectBit(pos));
            complete(&mut store);
            let tab = store.active_tab();
            let after = tab.inspect_view.as_ref().unwrap();
            assert_eq!(after.raw_bytes, original.raw_bytes);
            assert!(after.unit_loaded(unit));
            assert_eq!(after.unit_error(unit), None);
            assert!(!after.unit_loaded(header));
            assert_eq!(after.unit_loaded(left), tile == 0);
            let selected = after
                .tree
                .get(tab.selection.selected_node_id.unwrap())
                .unwrap();
            assert_eq!(selected.coding, BitCoding::Arithmetic);
            assert!(selected.span.contains_bit(pos));
            assert!(
                after
                    .tree
                    .node_path(selected.id)
                    .contains(&format!("tile[{tile}].tile_data.symbols"))
            );
        }
        let view = store.active_tab().inspect_view.as_ref().unwrap();
        assert!(view.unit_loaded(left) && view.unit_loaded(right));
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
