use std::{path::Path, sync::Arc};

use crossterm::event::KeyCode::{self, *};
use ratatui::{Terminal, backend::TestBackend};

use analyzer_app::{AppCommand, SyncMode, WorkspaceEngine};
use analyzer_core::{AnalysisSession, EntityAnchor, FrameKind, PacketId};
use analyzer_inputs::{ByteSource, Inputs, SessionBuilder, SessionOrigin, demo, formats, ingest};
use wire_codec::{NodeId, SyntaxValue};

use super::Compare;

fn flv() -> AnalysisSession {
    Inputs::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None).unwrap()
}

fn elementary() -> AnalysisSession {
    Inputs::from_bytes(
        "translation.h265",
        include_bytes!("../../../decode/tests/translation.h265")
            .as_slice()
            .into(),
        Some(Path::new("translation.h265")),
    )
    .unwrap()
}

fn stack(sessions: Vec<AnalysisSession>) -> WorkspaceEngine {
    WorkspaceEngine::new(
        sessions
            .into_iter()
            .enumerate()
            .map(|(i, session)| (format!("capture-{i}"), None, session))
            .collect(),
    )
    .0
}

fn open(engine: &mut WorkspaceEngine) -> Compare {
    let mut ui = Compare::default();
    for cmd in ui.open(engine) {
        engine.reduce(cmd);
    }
    ui
}

fn press(ui: &mut Compare, engine: &mut WorkspaceEngine, key: KeyCode) {
    for cmd in ui.key(key, engine) {
        engine.reduce(cmd);
    }
}

fn screen(ui: &mut Compare, engine: &WorkspaceEngine, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal
        .draw(|frame| {
            let area = frame.area();
            ui.render(frame, area, engine);
        })
        .unwrap();
    terminal
        .backend()
        .buffer()
        .content()
        .chunks(usize::from(width))
        .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn empty_and_single_source_invite_open_instead_of_selecting_self() {
    for mut engine in [stack(vec![]), stack(vec![flv()])] {
        let mut ui = open(&mut engine);
        for key in [Tab, Char('t'), Char('x')] {
            press(&mut ui, &mut engine, key);
        }
        assert!(engine.secondary_tab.is_none());
        assert!(screen(&mut ui, &engine, 32, 8).contains("o  Open another"));
    }
}

#[test]
fn shifted_tag_reports_signed_media_and_same_path_syntax_differences() {
    let a = flv();
    let key = a
        .frames
        .iter()
        .find(|f| f.kind == FrameKind::VideoKey)
        .unwrap();
    let mut bytes = demo::build_demo_flv_bytes().to_vec();
    // Third byte of the FLV timestamp_low24 in this tag's header.
    let low = key.byte_range.start + 6;
    assert_eq!(bytes[low], 0);
    bytes[low] = 7;
    let b = Inputs::from_bytes("shift.flv", bytes.into(), None).unwrap();
    let mut engine = stack(vec![a, b, flv()]);
    let first = engine.active_tab;
    let second = engine.tabs[1].id;
    let mut ui = open(&mut engine);
    assert_eq!(engine.sync_link.mode, SyncMode::Pts);
    assert_eq!(engine.secondary_tab, Some(second));
    let view = screen(&mut ui, &engine, 110, 26);
    assert!(view.contains("B − A +7 ms"), "{view}");
    assert!(
        view.contains("timestamp_low24 · A 0 (24b) · B 7 (24b)"),
        "{view}"
    );
    press(&mut ui, &mut engine, Char('x'));
    assert_eq!(engine.active_tab, second);
    assert_eq!(engine.secondary_tab, Some(first));
    let swapped = screen(&mut ui, &engine, 110, 26);
    assert!(swapped.contains("B − A -7 ms"), "{swapped}");
    press(&mut ui, &mut engine, Char('x'));
    press(&mut ui, &mut engine, Char('t'));
    assert_eq!(engine.sync_link.mode, SyncMode::Dts);
    press(&mut ui, &mut engine, Tab);
    assert_eq!(engine.secondary_tab, Some(engine.tabs[2].id));
    assert_eq!(engine.sync_link.mode, SyncMode::Dts);
    let third = screen(&mut ui, &engine, 110, 26);
    assert!(
        third.contains("capture-2") && third.contains("0 changed"),
        "{third}"
    );
    assert!(!third.contains("timestamp_low24 · A 0 (24b) · B 7"));
    press(&mut ui, &mut engine, Char('t'));
    assert_eq!(engine.sync_link.mode, SyncMode::FrameIndex);
    press(&mut ui, &mut engine, Tab);
    assert_eq!(engine.secondary_tab, Some(second));
}

#[test]
fn selected_field_is_shown_even_when_equal_and_rejected_when_ambiguous() {
    let mut engine = stack(vec![flv(), flv()]);
    let mut ui = open(&mut engine);
    let field = engine
        .active_tab()
        .inspect_view
        .as_ref()
        .unwrap()
        .tree
        .find_by_path("timestamp_low24")
        .unwrap()
        .id;
    engine.reduce(AppCommand::SelectSyntaxNode(field));
    let view = screen(&mut ui, &engine, 110, 26);
    assert!(
        view.contains("Selected ·") && view.contains("timestamp_low24 · A 0 (24b) · B 0 (24b)"),
        "{view}"
    );

    // A new arena can reuse every prior NodeId while adding another
    // occurrence of the exact same logical path.
    let id = engine.secondary_tab.unwrap();
    let right = engine
        .tab_by_id_mut(id)
        .unwrap()
        .inspect_view
        .as_mut()
        .unwrap();
    let tree = &mut Arc::make_mut(right).tree;
    let mut duplicate = tree.find_by_path("timestamp_low24").unwrap().clone();
    duplicate.id = NodeId(tree.nodes.len() as u32);
    duplicate.value = SyntaxValue::UInt(99);
    tree.nodes.push(duplicate);
    let view = screen(&mut ui, &engine, 110, 26);
    assert!(view.contains("Selected field · no unique peer"), "{view}");
    assert!(!view.contains("timestamp_low24 · A"));
}

#[test]
fn prefix_matches_are_provisional_until_the_index_reaches_the_requested_record() {
    use analyzer_app::{AppEffect, AppEvent, PreparedSession, SyncLink};
    use analyzer_core::FrameId;

    for complete in [false, true] {
        let a = flv();
        let end = a.frames[5].byte_range.end + 4;
        let bytes = demo::build_demo_flv_bytes();
        let mut builder = SessionBuilder::new(formats::FLV, SessionOrigin::Recording);
        let mut prepare = |len| {
            let source = ByteSource::from_bytes("b.flv", bytes.slice(..len));
            let mut draft = ingest::ingest_source(&source, formats::FLV).unwrap();
            PreparedSession::new(builder.snapshot_appended(source, &mut draft).unwrap())
        };
        let mut engine = stack(vec![a]);
        let primary = engine.active_tab;
        let effects = engine.reduce(AppCommand::OpenPaths(vec!["b.flv".into()]));
        let AppEffect::OpenFiles { task_id, .. } = effects[0] else {
            panic!("expected a file job");
        };
        engine.apply_event(AppEvent::FilePrefix {
            task_id,
            title: "b.flv".into(),
            path: "b.flv".into(),
            total_bytes: bytes.len(),
            session: prepare(end),
        });
        engine.reduce(AppCommand::SwitchTab(primary));
        engine.reduce(AppCommand::SelectAnchor(EntityAnchor::Frame(FrameId(12))));
        let mut ui = open(&mut engine);
        engine.reduce(AppCommand::SetSyncLink(SyncLink {
            mode: SyncMode::FrameIndex,
            locked: true,
        }));
        let prefix = screen(&mut ui, &engine, 108, 24);
        assert!(
            prefix.contains("provisional") && prefix.contains("B  #5 "),
            "{prefix}"
        );
        assert!(
            prefix.contains(&format!("B · indexing prefix · {end}/{} B", bytes.len())),
            "{prefix}"
        );
        assert!(prefix.contains("capture-0") && prefix.contains("b.flv"));

        if complete {
            engine.apply_event(AppEvent::FilesOpened {
                task_id,
                sessions: vec![("b.flv".into(), Some("b.flv".into()), prepare(bytes.len()))],
                errors: vec![],
            });
            let full = screen(&mut ui, &engine, 108, 24);
            assert!(
                full.contains("B  #12 ") && !full.contains("provisional"),
                "{full}"
            );
            assert!(!full.contains("indexing prefix") && !full.contains("partial index"));
        } else {
            engine.reduce(AppCommand::CancelOpen(task_id));
            let partial = screen(&mut ui, &engine, 108, 24);
            assert!(
                partial.contains("B · partial index") && partial.contains("B  #5 "),
                "{partial}"
            );
            press(&mut ui, &mut engine, Char('x'));
            let narrow = screen(&mut ui, &engine, 32, 8);
            assert!(narrow.contains("A · partial index"), "{narrow}");
            press(&mut ui, &mut engine, End);
            assert!(screen(&mut ui, &engine, 32, 8).contains("Esc close"));
        }
    }
}

#[test]
fn live_and_failed_capture_labels_follow_the_session_even_without_a_match() {
    let mut engine = stack(vec![flv(), flv(), flv()]);
    let mut ui = open(&mut engine);
    let id = engine.secondary_tab.unwrap();
    let tab = engine.tab_by_id_mut(id).unwrap();
    tab.live.is_live = true;
    tab.live.paused = true;
    let frozen = screen(&mut ui, &engine, 100, 22);
    assert!(
        frozen.contains("B · live frozen") && frozen.contains("provisional"),
        "{frozen}"
    );
    engine.tab_by_id_mut(id).unwrap().live = Default::default();
    ui.set_partial_source(Some(id));
    press(&mut ui, &mut engine, Left);
    let missing = screen(&mut ui, &engine, 100, 22);
    assert!(
        missing.contains("B · partial capture") && missing.contains("No match"),
        "{missing}"
    );
    assert!(missing.contains("capture-1") && !missing.contains("B  #"));
    press(&mut ui, &mut engine, Right);
    press(&mut ui, &mut engine, Char('x'));
    assert!(screen(&mut ui, &engine, 100, 22).contains("A · partial capture"));
    press(&mut ui, &mut engine, Char('x'));
    press(&mut ui, &mut engine, Tab);
    let other = screen(&mut ui, &engine, 100, 22);
    assert!(
        other.contains("capture-2") && !other.contains("provisional"),
        "{other}"
    );
    press(&mut ui, &mut engine, Tab);
    ui.set_partial_source(None);
    assert!(!screen(&mut ui, &engine, 100, 22).contains("partial capture"));
}

#[test]
fn configuration_and_desynchronized_selection_never_show_or_swap_old_b() {
    let mut engine = stack(vec![flv(), flv()]);
    let mut ui = open(&mut engine);
    let old = engine.secondary_tab().unwrap().selection.anchor;
    let selected = engine.active_tab().inspected_frame().unwrap();
    press(&mut ui, &mut engine, Left);
    assert_ne!(engine.active_tab().inspected_frame(), Some(selected));
    assert!(engine.comparison_match().is_none());
    assert_eq!(engine.secondary_tab().unwrap().selection.anchor, old);
    let unavailable = screen(&mut ui, &engine, 80, 20);
    assert!(unavailable.contains("No match"), "{unavailable}");
    assert!(!unavailable.contains("B  #") && !unavailable.contains("Syntax"));
    assert!(ui.key(Char('x'), &engine).is_empty());
    press(&mut ui, &mut engine, Right);
    assert_eq!(engine.active_tab().inspected_frame(), Some(selected));
    assert!(screen(&mut ui, &engine, 80, 20).contains("B  #"));
    let secondary = engine.secondary_tab.unwrap();
    engine
        .tab_by_id_mut(secondary)
        .unwrap()
        .select_anchor(EntityAnchor::ContainerHeader, false);
    assert!(engine.comparison_match().is_some());
    let stale = screen(&mut ui, &engine, 80, 20);
    assert!(
        stale.contains("No match") && !stale.contains("B  #"),
        "{stale}"
    );
    assert!(ui.key(Char('x'), &engine).is_empty());
}

#[test]
fn retry_keeps_the_viewport_until_a_live_preamble_gains_a_common_record_axis() {
    use analyzer_app::{AppEffect, AppEvent, PreparedSession};

    let mut engine = stack(vec![elementary()]);
    let file = engine.active_tab;
    let bytes = demo::build_demo_flv_bytes();
    let mut builder = SessionBuilder::new(formats::FLV, SessionOrigin::LiveTransport);
    let mut capture = |end| {
        let source = ByteSource::from_bytes("live.flv", bytes.slice(..end));
        let mut draft = ingest::flv::ingest_flv(&source).unwrap();
        PreparedSession::new(builder.snapshot_appended(source, &mut draft).unwrap())
    };
    let effects = engine.reduce(AppCommand::StartLiveCapture {
        url: "https://example.test/live".into(),
        protocol: Some(analyzer_inputs::protocols::HTTP_FLV),
        strip_transport: false,
    });
    let AppEffect::StartLiveCapture { task_id, .. } = effects[0] else {
        panic!("expected a capture job");
    };
    engine.apply_event(AppEvent::LiveSessionStarted {
        task_id,
        title: "Delayed HTTP-FLV capture".into(),
        session: capture(13),
    });
    let session_id = engine.active_tab;
    engine.reduce(AppCommand::SwitchTab(file));
    let mut ui = open(&mut engine);
    assert_eq!(engine.secondary_tab, Some(session_id));
    assert_eq!(engine.sync_link.mode, SyncMode::Off);
    press(&mut ui, &mut engine, End);
    let before = screen(&mut ui, &engine, 32, 8);
    assert!(ui.start > 0 && before.contains("Esc close"), "{before}");
    assert!(ui.open(&engine).is_empty());
    assert_eq!(screen(&mut ui, &engine, 32, 8), before);

    engine.apply_event(AppEvent::LiveSnapshot {
        session_id,
        session: capture(bytes.len()),
    });
    for command in ui.open(&engine) {
        engine.reduce(command);
    }
    assert_eq!(ui.start, 0);
    assert_eq!(engine.sync_link.mode, SyncMode::FrameIndex);
    assert!(engine.comparison_match().is_some());
    let view = screen(&mut ui, &engine, 97, 22);
    assert!(view.contains("B  #") && view.contains("B · live"), "{view}");
}

#[test]
fn elementary_stream_cycles_only_available_axes_and_all_rows_are_reachable() {
    let mut engine = stack(vec![elementary(), elementary()]);
    let mut ui = open(&mut engine);
    assert_eq!(engine.sync_link.mode, SyncMode::FrameIndex);
    assert!(ui.key(Char('t'), &engine).is_empty());
    for (w, h) in [(1, 1), (3, 3), (32, 8)] {
        screen(&mut ui, &engine, w, h);
    }
    press(&mut ui, &mut engine, End);
    let bottom = screen(&mut ui, &engine, 32, 8);
    assert!(bottom.contains("Esc close"), "{bottom}");
    let end = ui.start;
    press(&mut ui, &mut engine, Up);
    assert!(ui.start < end);
    press(&mut ui, &mut engine, Home);
    assert!(screen(&mut ui, &engine, 32, 8).contains("+0 records"));
}

#[test]
fn matched_fragment_delta_is_distinct_from_earliest_arrival() {
    let source = || ByteSource::from_bytes("capture.flv", demo::build_demo_flv_bytes());
    let session = || SessionBuilder::new(formats::FLV, SessionOrigin::LiveTransport);
    let a = source();
    let draft = ingest::flv::ingest_flv(&a).unwrap();
    let a = session().finish(a, draft).unwrap();
    let b = source();
    let mut draft = ingest::flv::ingest_flv(&b).unwrap();
    let delta = draft
        .frames
        .iter_mut()
        .find(|f| f.kind == FrameKind::VideoDelta)
        .unwrap();
    let packet = delta.packet_ids[0];
    let mut fragment = draft.packets[packet.0 as usize].clone();
    draft.packets[packet.0 as usize].arrival_us = 10_000;
    fragment.index = draft.packets.len();
    fragment.id = PacketId(fragment.index as u32);
    fragment.arrival_us += 50;
    delta.packet_ids.push(fragment.id);
    draft.packets.push(fragment);
    let b = session().snapshot(b, &mut draft).unwrap();
    let mut engine = stack(vec![a, b]);
    engine.reduce(AppCommand::SelectAnchor(EntityAnchor::Packet(packet)));
    let mut ui = open(&mut engine);
    press(&mut ui, &mut engine, Char('t'));
    press(&mut ui, &mut engine, Char('t'));
    assert_eq!(engine.sync_link.mode, SyncMode::ArrivalUs);
    let view = screen(&mut ui, &engine, 90, 24);
    assert!(view.contains("B − A +50 µs · matched packets"), "{view}");
    assert!(
        view.contains("1st arrival") && view.contains("-23 ms"),
        "{view}"
    );
}
