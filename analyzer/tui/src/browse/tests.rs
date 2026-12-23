use crossterm::event::KeyCode::*;
use ratatui::{Terminal, backend::TestBackend};

use analyzer_app::WorkspaceEngine;
use analyzer_core::{AnalysisSession, FrameId};
use analyzer_inputs::demo;

use super::*;

fn sample() -> AnalysisSession {
    demo::http_flv_demo(demo::build_demo_flv_bytes()).unwrap()
}

fn engine(session: AnalysisSession) -> WorkspaceEngine {
    let (mut engine, _) = WorkspaceEngine::new(vec![("test".into(), None, session)]);
    engine.reduce(AppCommand::SetAnalysisView(AnalysisView::Timing));
    engine
}

type Pane = fn(&mut Browser, &mut Frame<'_>, Rect, &SessionState, bool);

fn screen(browser: &mut Browser, tab: &SessionState, pane: Pane, w: u16, h: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(w, h)).unwrap();
    terminal
        .draw(|frame| {
            let area = frame.area();
            pane(browser, frame, area, tab, true);
        })
        .unwrap();
    terminal
        .backend()
        .buffer()
        .content()
        .chunks(w as usize)
        .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

fn press(browser: &mut Browser, engine: &mut WorkspaceEngine, key: KeyCode) {
    if let Some(command) = browser.key(key, engine.active_tab(), false) {
        engine.reduce(command);
    }
}

#[test]
fn preview_moves_by_viewport_without_changing_the_inspector_or_decoding() {
    let mut app = engine(sample());
    let mut browser = Browser::default();
    app.reduce(AppCommand::SelectAnchor(Anchor::Frame(FrameId(0))));
    let tab = app.active_tab();
    let before = tab.current_position();
    screen(&mut browser, tab, Browser::render_list, 36, 6);
    assert_eq!(browser.key(Down, tab, false), None);
    let list = screen(&mut browser, tab, Browser::render_list, 36, 6);
    assert!(list.contains("● #0") && list.contains("› #1"), "{list}");
    let detail = screen(&mut browser, tab, Browser::render_detail, 38, 20);
    assert!(detail.contains("Record #0"), "{detail}");
    assert_eq!(browser.key(PageDown, tab, false), None);
    assert_eq!(browser.preview_row(List::Records), Some(5));
    assert_eq!(browser.key(PageUp, tab, false), None);
    assert_eq!(browser.preview_row(List::Records), Some(1));
    assert_eq!(browser.key(Esc, tab, false), None);
    assert!(!browser.has_preview());
    assert_eq!(before, tab.current_position());
    assert_eq!(browser.key(End, tab, false), None);
    let end = tab.session.frames.last().unwrap().id;
    assert_eq!(
        browser.key(Enter, tab, false),
        Some(AppCommand::SelectAnchor(Anchor::Frame(end)))
    );
}

#[test]
fn filter_keeps_hidden_selection_and_discards_reused_row_numbers() {
    let mut app = engine(sample());
    let mut browser = Browser::default();
    let id = app.active_tab().inspected_frame().unwrap();
    let track = app.active_tab().session.frame(id).unwrap().track_id;
    press(&mut browser, &mut app, Down);
    assert!(browser.has_preview());
    app.reduce(AppCommand::ToggleTrackFilter(track));
    let tab = app.active_tab();
    let list = screen(&mut browser, tab, Browser::render_list, 37, 8);
    assert!(list.contains("hidden") && !browser.has_preview(), "{list}");
    assert_eq!(browser.key(Enter, tab, false), None);
    let detail = screen(&mut browser, tab, Browser::render_detail, 40, 20);
    assert!(detail.contains(&format!("Record #{}", id.0)), "{detail}");
    assert!(detail.contains("hidden by filter"));
    assert_eq!(browser.key(Down, tab, false), None);
    let next = tab
        .filter
        .visible_frame_ids
        .iter()
        .find(|&&(other, _)| other > id)
        .unwrap()
        .0;
    assert_eq!(
        browser.key(Enter, tab, false),
        Some(AppCommand::SelectAnchor(Anchor::Frame(next)))
    );
    assert_eq!(tab.inspected_frame(), Some(id));
}

#[test]
fn a_new_source_never_inherits_a_preview_even_if_the_ids_match() {
    let first = engine(sample());
    let second = engine(sample());
    let mut browser = Browser::default();
    assert_eq!(browser.key(End, first.active_tab(), false), None);
    assert!(browser.has_preview());
    browser.sync(second.active_tab());
    assert!(!browser.has_preview());
}

#[test]
fn detail_scrolls_by_visible_lines_and_resets_on_commit() {
    let mut app = engine(sample());
    let mut browser = Browser::default();
    let pane = Browser::render_detail;
    let first = screen(&mut browser, app.active_tab(), pane, 23, 6);
    assert!(first.contains("Record #"));
    browser.detail_key(PageDown);
    screen(&mut browser, app.active_tab(), pane, 23, 6);
    assert_eq!(browser.detail_start, 4);
    browser.detail_key(PageUp);
    assert_eq!(browser.detail_start, 0);
    browser.detail_key(End);
    let bottom = screen(&mut browser, app.active_tab(), pane, 23, 6);
    assert_ne!(first, bottom);
    assert!(browser.detail_start > 0);
    app.reduce(AppCommand::SelectAnchor(Anchor::Frame(FrameId(0))));
    let changed = screen(&mut browser, app.active_tab(), pane, 23, 6);
    assert!(changed.contains("Record #0"));
    assert_eq!(browser.detail_start, 0);
}

#[test]
fn packet_header_transport_and_timing_focus_keep_their_own_identity() {
    let mut app = engine(sample());
    let mut browser = Browser::default();
    press(&mut browser, &mut app, Right);
    assert_eq!(browser.label(), "Packets");
    let tab = app.active_tab();
    let list = screen(&mut browser, tab, Browser::render_list, 32, 12);
    assert!(list.contains("Container header"), "{list}");
    assert!(browser.index.packets.is_none());
    assert_eq!(browser.key(Home, tab, false), None);
    assert_eq!(
        browser.key(Enter, tab, false),
        Some(AppCommand::SelectAnchor(Anchor::ContainerHeader))
    );
    press(&mut browser, &mut app, Right);
    press(&mut browser, &mut app, Home);
    press(&mut browser, &mut app, Enter);
    let tab = app.active_tab();
    assert!(matches!(tab.selection.anchor, Anchor::Transport(_)));
    let detail = screen(&mut browser, tab, Browser::render_detail, 42, 12);
    assert!(
        detail.contains("Wire ") && !detail.contains("GET /"),
        "{detail}"
    );
    // Narrow layouts need no intervening repaint when changing pane focus.
    assert_eq!(browser.key(Home, tab, true), None);
    assert_eq!(
        browser.key(Enter, tab, true),
        Some(AppCommand::SelectAnchor(Anchor::Frame(FrameId(0))))
    );
    press(&mut browser, &mut app, Right);
    assert_eq!(browser.label(), "Signaling");
    press(&mut browser, &mut app, Right);
    assert_eq!(browser.label(), "Issues");
    press(&mut browser, &mut app, Right);
    assert_eq!(browser.label(), "Records");
}

#[test]
fn issue_selection_then_follow_uses_each_actual_anchor() {
    for packet_only in [false, true] {
        let mut session = sample();
        let id = session.prioritized_diagnostics()[0];
        let issue = &mut session.diagnostics[id.0 as usize];
        let target = if packet_only {
            issue.frame_id = None;
            Anchor::Packet(issue.packet_id.unwrap())
        } else {
            Anchor::Frame(issue.frame_id.unwrap())
        };
        let mut app = engine(session);
        let mut browser = Browser::default();
        browser.show_issues();
        press(&mut browser, &mut app, Enter);
        let tab = app.active_tab();
        assert_eq!(tab.selection.anchor, Anchor::Issue(id));
        let detail = screen(&mut browser, tab, Browser::render_detail, 42, 18);
        assert!(detail.contains("Enter →"), "{detail}");
        press(&mut browser, &mut app, Enter);
        assert_eq!(app.active_tab().selection.anchor, target);
        app.reduce(AppCommand::NavigateBack);
        assert_eq!(app.active_tab().selection.anchor, Anchor::Issue(id));
    }
}

#[test]
fn clock_fallback_and_rollback_are_explicit_and_small_rectangles_are_safe() {
    let session = sample();
    let id = session
        .diagnostics
        .iter()
        .find(|d| d.code == "DTS_ROLLBACK")
        .unwrap()
        .frame_id
        .unwrap();
    let mut app = engine(session);
    app.reduce(AppCommand::SelectAnchor(Anchor::Frame(id)));
    app.reduce(AppCommand::SetTimelineAxis(Axis::Arrival));
    let tab = app.active_tab();
    let mut browser = Browser::default();
    let timing = screen(&mut browser, tab, Browser::render_timing, 80, 16);
    assert!(
        timing.contains("Arrival → PTS") && timing.contains("DTS ms"),
        "{timing}"
    );
    assert!(
        timing.contains("Source") && timing.contains("Arrival ms"),
        "{timing}"
    );
    let detail = screen(&mut browser, tab, Browser::render_detail, 40, 24);
    assert!(
        detail.contains("Arrival  —") && detail.contains("rollback"),
        "{detail}"
    );
    assert_eq!(
        browser.key(Char('t'), tab, true),
        Some(AppCommand::SetTimelineAxis(Axis::PictureOrder))
    );
    for (width, height) in [(1, 1), (2, 3), (5, 2), (18, 4), (26, 5)] {
        for pane in [
            Browser::render_list as Pane,
            Browser::render_timing,
            Browser::render_detail,
        ] {
            screen(&mut browser, tab, pane, width, height);
        }
    }
    let mut first = 0;
    assert_eq!(
        viewport(&mut first, Some(9_999_999), 10_000_000, 3),
        9_999_997..10_000_000
    );
}
