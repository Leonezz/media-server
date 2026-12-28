use std::sync::Arc;

use crossterm::event::KeyCode::{self, *};
use ratatui::{Terminal, backend::TestBackend};

use analyzer_app::{AnalysisView, AppCommand, ByteDomain, SessionState, WorkspaceEngine};
use analyzer_core::{AnalysisSession, EntityAnchor};
use analyzer_inputs::{Inputs, demo};
use wire_codec::BitPos;

use super::{Syntax, find_field};

fn engine(session: AnalysisSession) -> WorkspaceEngine {
    let (mut engine, _) = WorkspaceEngine::new(vec![("test".into(), None, session)]);
    engine.reduce(AppCommand::SetAnalysisView(AnalysisView::Bitstream));
    engine
}

fn flv() -> WorkspaceEngine {
    engine(Inputs::from_bytes("example.flv", demo::build_demo_flv_bytes(), None).unwrap())
}

fn screen(ui: &mut Syntax, tab: &SessionState, bytes: bool, w: u16, h: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
    terminal
        .draw(|frame| {
            let area = frame.area();
            if bytes {
                ui.render_bytes(frame, area, tab, true);
            } else {
                ui.render_tree(frame, area, tab, true);
            }
        })
        .unwrap();
    terminal
        .backend()
        .buffer()
        .content()
        .chunks(w as usize)
        .map(|row| row.iter().map(|c| c.symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

fn press(ui: &mut Syntax, engine: &mut WorkspaceEngine, key: KeyCode, bytes: bool) {
    if let Some(command) = ui.key(key, engine.active_tab(), bytes) {
        engine.reduce(command);
    }
}

#[test]
fn a_dropped_parse_error_marks_the_tree_as_both_damaged_and_limited() {
    for failed in [false, true] {
        let mut engine = flv();
        let view = Arc::make_mut(engine.active_tab_mut().inspect_view.as_mut().unwrap());
        view.tree.output_budget_exhausted = true;
        view.tree.omitted_child_failure = failed;
        let summary = view.coverage_summary().unwrap();
        assert_eq!(summary.decode == analyzer_core::DecodeState::Failed, failed);
        let screen = screen(&mut Syntax::default(), engine.active_tab(), false, 100, 12);
        let title = screen.lines().next().unwrap();
        assert!(title.contains("limited"), "{title}");
        assert_eq!(title.contains("! damaged"), failed, "{title}");
    }
}

#[test]
fn unsupported_tools_are_not_reported_as_damaged_input() {
    let mut engine = flv();
    let tab = engine.active_tab_mut();
    let view = Arc::make_mut(tab.inspect_view.as_mut().unwrap());
    view.error_message = Some(analyzer_core::InspectMessage::Unsupported {
        summary: "unsupported tool".into(),
        cause: yams_diagnostics::Reason::new("test.unsupported"),
    });
    view.tree.nodes[0].status = wire_codec::NodeStatus::Invalid;
    let text = screen(&mut Syntax::default(), tab, false, 90, 8);
    assert!(
        text.contains("unsupported") && !text.contains("damaged"),
        "{text}"
    );
    let view = Arc::make_mut(tab.inspect_view.as_mut().unwrap());
    view.error_message = None;
    let text = screen(&mut Syntax::default(), tab, false, 90, 8);
    assert!(
        text.contains("damaged") && !text.contains("unsupported"),
        "{text}"
    );
}

#[test]
fn folding_paging_and_external_picks_share_the_apps_visible_rows() {
    let mut engine = flv();
    let mut ui = Syntax::default();
    let view = engine.active_tab().inspect_view.clone().unwrap();
    let field = view.tree.find_by_path("tag_type").unwrap();
    let parent = field.parent.unwrap();
    engine.reduce(AppCommand::SelectSyntaxNode(field.id));
    let was_watched = engine
        .active_tab()
        .watched_fields
        .contains(&view.tree.node_path(field.id));
    press(&mut ui, &mut engine, Char('w'), false);
    assert_ne!(
        engine
            .active_tab()
            .watched_fields
            .contains(&view.tree.node_path(field.id)),
        was_watched
    );
    press(&mut ui, &mut engine, Left, false);
    assert_eq!(engine.active_tab().selection.selected_node_id, Some(parent));
    press(&mut ui, &mut engine, Enter, false);
    screen(&mut ui, engine.active_tab(), false, 32, 6);
    assert_eq!(ui.tree.rows, engine.active_tab().syntax_rows());
    assert!(!ui.tree.rows.iter().any(|r| r.id == field.id));
    engine.reduce(AppCommand::SelectSyntaxNode(field.id));
    let text = screen(&mut ui, engine.active_tab(), false, 32, 6);
    assert!(text.contains("tag_type"), "{text}");
    assert_eq!(ui.tree.rows, engine.active_tab().syntax_rows());
    press(&mut ui, &mut engine, End, false);
    assert_eq!(
        engine.active_tab().selection.selected_node_id,
        ui.tree.rows.last().map(|r| r.id)
    );
    press(&mut ui, &mut engine, Home, false);
    press(&mut ui, &mut engine, PageDown, false);
    assert_eq!(
        engine.active_tab().selection.selected_node_id,
        Some(ui.tree.rows[ui.tree.page].id)
    );
    for bytes in [true, false] {
        for (w, h) in [(1, 1), (3, 3), (13, 5)] {
            screen(&mut ui, engine.active_tab(), bytes, w, h);
        }
    }
}

#[test]
fn individual_bits_reverse_select_two_fields_of_the_same_real_byte() {
    let mut engine = flv();
    let mut ui = Syntax::default();
    let view = engine.active_tab().inspect_view.clone().unwrap();
    let field = view.tree.find_by_path("tag_type").unwrap();
    let pos = field.span.start;
    assert!(pos.bit > 0 && pos.bit < 7);
    engine.reduce(AppCommand::SelectByteOffset(pos.byte as usize));
    assert_ne!(
        engine.active_tab().selection.selected_node_id,
        Some(field.id)
    );
    press(&mut ui, &mut engine, Char(' '), true);
    for _ in 0..pos.bit {
        press(&mut ui, &mut engine, Right, true);
    }
    assert_eq!(
        engine.active_tab().selection.selected_node_id,
        Some(field.id)
    );
    press(&mut ui, &mut engine, Right, true);
    let text = screen(&mut ui, engine.active_tab(), true, 43, 15);
    assert!(text.contains("tag_type") && text.contains("MSB0"), "{text}");
    assert!(
        text.contains(&format!("Local 0x{:X}:{}", pos.byte, pos.bit + 1)),
        "{text}"
    );
    press(&mut ui, &mut engine, Left, true);
    press(&mut ui, &mut engine, Left, true);
    assert_ne!(
        engine.active_tab().selection.selected_node_id,
        Some(field.id)
    );
    assert_eq!(
        engine.active_tab().selection.selected_byte_offset,
        Some(pos.byte as usize)
    );
    let exact = BitPos::new(pos.byte, 7);
    ui.remember_bit(engine.active_tab(), exact);
    engine.reduce(AppCommand::SelectBit(exact));
    assert!(
        screen(&mut ui, engine.active_tab(), true, 43, 15)
            .contains(&format!("Local 0x{:X}:7", pos.byte))
    );
}

#[test]
fn truncated_prefix_shows_the_reader_width_without_a_declared_length() {
    // One FLV AVC tag, with only three bytes of the four-byte NAL length.
    let bytes = b"FLV\x01\x01\0\0\0\x09\0\0\0\0\
                  \x09\0\0\x08\0\0\x64\0\0\0\0\
                  \x27\x01\0\0\0\0\0\x01\0\0\0\x13";
    let session = Inputs::from_bytes("short.flv", bytes.as_slice().into(), None).unwrap();
    let packet = session.packets[0].id;
    let mut engine = engine(session);
    engine.reduce(AppCommand::SelectAnchor(EntityAnchor::Packet(packet)));
    let view = engine.active_tab().inspect_view.clone().unwrap();
    let prefix = view.tree.find_by_path("nalu_length").unwrap();
    assert_eq!(prefix.value, wire_codec::SyntaxValue::Incomplete);
    assert_eq!(prefix.span.effective_bits, 24);
    engine.reduce(AppCommand::SelectSyntaxNode(prefix.id));
    let tab = engine.active_tab();
    let width = tab.prefix_context(prefix.id).unwrap();
    assert!(width.contains("4 B"), "{width}");
    assert!(tab.length_context(prefix.id).is_none());
    let text = screen(&mut Syntax::default(), tab, false, 100, 16);
    assert!(
        text.contains(&width) && text.contains("<truncated>"),
        "{text}"
    );
    assert!(!text.contains("Sample NAL unit length"), "{text}");
}

#[test]
fn split_length_field_keeps_media_and_http_addresses_separate() {
    let bytes = demo::build_demo_flv_bytes();
    let start = bytes
        .windows(8)
        .position(|p| p == [0, 0, 0, 64, 65, 154, 238, 255])
        .unwrap();
    let mut engine = engine(demo::http_flv_demo(bytes).unwrap());
    let mut ui = Syntax::default();
    let parts = engine
        .active_tab()
        .session
        .wire_media_spans(start..start + 4);
    assert_eq!(parts.len(), 2);
    let session = &engine.active_tab().session;
    let record = session
        .frames
        .iter()
        .find(|frame| frame.payload_range.contains(&start))
        .unwrap();
    let observed = session.payload_shortfall(record.id).unwrap();
    assert_eq!(observed.prefix.media, start..start + 4);
    assert_eq!(
        observed.prefix.wire_coverage,
        analyzer_core::MappingCoverage::Exact
    );
    assert_eq!(observed.prefix.wire_rx, parts);
    assert!(parts[0].wire.end < parts[1].wire.start);
    engine.reduce(AppCommand::SelectAnchor(EntityAnchor::Transport(
        parts[0].record,
    )));
    engine.reduce(AppCommand::SelectDisplayByte(parts[0].wire.end - 1));
    let tab = engine.active_tab();
    assert!(tab.packet_branch.is_some());
    let text = screen(&mut ui, tab, true, 68, 18);
    assert!(text.contains("nalu_length"), "{text}");
    assert!(
        text.contains("Wire Rx") && text.contains("Segments: 2"),
        "{text}"
    );
    assert!(text.contains("64 B · 4 available"), "{text}");
    assert!(text.contains("**"), "{text}");
    let text = screen(&mut ui, tab, false, 53, 16);
    assert!(text.contains("Transport > Packet"), "{text}");
    assert!(text.contains("Sample NAL unit length"), "{text}");
    assert!(text.contains("14496-15") && text.contains("2022"), "{text}");
    press(&mut ui, &mut engine, Char('b'), true);
    assert_eq!(
        engine.active_tab().navigation_bytes().domain,
        ByteDomain::Media
    );
    press(&mut ui, &mut engine, Right, true);
    assert_eq!(
        engine.active_tab().adjacent_display_byte(0),
        Some(parts[1].media.start)
    );
    press(&mut ui, &mut engine, Char('b'), true);
    assert_eq!(
        engine.active_tab().adjacent_display_byte(0),
        Some(parts[1].wire.start)
    );
    press(&mut ui, &mut engine, Left, true);
    assert!(engine.active_tab().packet_branch.is_none());
    assert_eq!(
        engine.active_tab().adjacent_display_byte(0),
        Some(parts[1].wire.start - 1)
    );
}

#[test]
fn text_protocol_values_and_raw_credentials_do_not_reach_either_pane() {
    let input =
        b"v=0\r\no=- 7 1 IN IP4 127.0.0.1\r\ns=PRIVATE\r\nt=0 0\r\nm=audio 1234 RTP/AVP 0\r\n";
    let mut engine =
        engine(Inputs::from_bytes("example.sdp", input.as_slice().into(), None).unwrap());
    let mut ui = Syntax::default();
    let view = engine.active_tab().inspect_view.as_ref().unwrap();
    let node = view.tree.find_by_path("session_name").unwrap();
    engine.reduce(AppCommand::SelectSyntaxNode(node.id));
    let text = screen(&mut ui, engine.active_tab(), true, 80, 32);
    assert!(
        text.contains("redacted") && text.contains("session_name"),
        "{text}"
    );
    assert!(!text.contains("PRIVATE") && !text.contains("50 52 49 56"));
    let text = screen(&mut ui, engine.active_tab(), false, 80, 32);
    assert!(
        text.contains("session_name") && !text.contains("PRIVATE"),
        "{text}"
    );
}

#[test]
fn field_search_accepts_rooted_paths_and_rejects_ambiguous_packet_names() {
    let mut engine = engine(demo::http_flv_demo(demo::build_demo_flv_bytes()).unwrap());
    let view = engine.active_tab().inspect_view.clone().unwrap();
    let field = view.tree.find_by_path("tag_type").unwrap();
    let rooted = format!(
        "{}.{}",
        view.tree.root().unwrap().name(),
        view.tree.node_path(field.id)
    );
    for name in ["tag_type", &rooted] {
        engine.reduce(find_field(engine.active_tab(), name).unwrap());
        assert_eq!(
            engine.active_tab().selection.selected_node_id,
            Some(field.id)
        );
    }
    assert!(find_field(engine.active_tab(), "type").is_err());
    assert!(find_field(engine.active_tab(), "tag_type.").is_err());
    let record = engine
        .active_tab()
        .session
        .transport
        .iter()
        .find(|e| engine.active_tab().session.transport_packets(e.id).count() > 1)
        .unwrap()
        .id;
    engine.reduce(AppCommand::SelectAnchor(EntityAnchor::Transport(record)));
    let view = engine.active_tab().inspect_view.clone().unwrap();
    let id = view.transport_packet_nodes().nth(1).unwrap().0;
    let name = view.tree.get(id).unwrap().name();
    let path = view.tree.node_path(id);
    let error = find_field(engine.active_tab(), name).err().unwrap();
    assert!(
        error.contains("Ambiguous") && error.contains(&path),
        "{error}"
    );
    engine.reduce(find_field(engine.active_tab(), &path).unwrap());
    assert_eq!(engine.active_tab().selection.selected_node_id, Some(id));
}

#[test]
fn attachments_have_their_own_bytes_and_restore_the_exact_outer_field() {
    let mut ui = Syntax::default();
    let mut engine = flv();
    let inner = Inputs::from_bytes("inner.aac", demo::DEMO_AAC_ADTS.into(), None).unwrap();
    let (inner, _) = WorkspaceEngine::new(vec![("inner".into(), None, inner)]);
    let child = inner.active_tab().inspect_view.as_ref().unwrap();
    let field = engine
        .active_tab()
        .inspect_view
        .as_ref()
        .unwrap()
        .tree
        .find_by_path("tag_type")
        .unwrap();
    let (id, pos) = (field.id, field.span.start);
    engine.reduce(AppCommand::SelectBit(pos));
    let view = Arc::make_mut(engine.active_tab_mut().inspect_view.as_mut().unwrap());
    for label in ["first", "second"] {
        view.tree
            .attach_decoded(id, label, child.raw_bytes.clone(), child.tree.clone());
    }
    press(&mut ui, &mut engine, Char('a'), false);
    let text = screen(&mut ui, engine.active_tab(), false, 42, 14);
    assert!(text.contains("decoded 2/2"), "{text}");
    press(&mut ui, &mut engine, Enter, false);
    let tab = engine.active_tab();
    assert_eq!(tab.inspect_view.as_ref().unwrap().label, "second");
    assert_eq!(tab.navigation_bytes().domain, ByteDomain::Local);
    assert!(screen(&mut ui, tab, true, 42, 14).contains("Decoded · local"));
    press(&mut ui, &mut engine, Char('u'), false);
    assert_eq!(engine.active_tab().selection.selected_node_id, Some(id));
    assert_eq!(
        engine.active_tab().selection.selected_byte_offset,
        Some(pos.byte as usize)
    );
}
