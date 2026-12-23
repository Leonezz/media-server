use std::{
    thread,
    time::{Duration, Instant},
};

use analyzer_app::AnalysisView;
use analyzer_core::{EntityAnchor, FrameId};
use crossterm::event::KeyCode::{self, *};
use ratatui::{Terminal, backend::TestBackend, style::Color};

use crate::{
    Error, Source,
    workspace::{Focus, Workspace},
};

fn demo() -> Workspace {
    Workspace::new(Source::Demo, None, None, Default::default()).unwrap()
}

fn press(app: &mut Workspace, keys: &[KeyCode]) {
    for key in keys {
        assert!(app.key(*key).unwrap(), "unexpected exit on {key:?}");
    }
}

fn screen(app: &mut Workspace, width: u16, height: u16) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal.draw(|frame| app.draw(frame)).unwrap();
    let buffer = terminal.backend().buffer();
    if app.monochrome {
        assert!(
            buffer
                .content()
                .iter()
                .all(|cell| (cell.fg, cell.bg) == (Color::Reset, Color::Reset))
        );
    }
    buffer
        .content()
        .chunks(width.into())
        .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn record_selection_history_and_mark_survive_layout_changes() {
    let mut app = demo();
    let first = app.engine.active_tab().current_position();
    press(&mut app, &[Char('m'), Char('g')]);
    assert!(app.paste("#11"));
    press(&mut app, &[Enter]);
    let tab = app.engine.active_tab();
    assert_eq!(tab.selection.anchor, EntityAnchor::Frame(FrameId(11)));
    assert_eq!(tab.analysis_view, AnalysisView::Timing);
    let selected = tab.current_position();
    app.monochrome = true;
    for width in [31, 32, 79, 80, 119, 120, 185] {
        let view = screen(&mut app, width, 27);
        if width >= 32 {
            assert!(view.contains("#11"), "{view}");
            assert_eq!(view.contains("Selection"), width >= 120, "{view}");
        }
        assert_eq!(app.engine.active_tab().current_position(), selected);
    }
    press(&mut app, &[Backspace]);
    assert_eq!(app.engine.active_tab().current_position(), first);
    press(&mut app, &[Char('F')]);
    assert_eq!(app.engine.active_tab().current_position(), selected);
    press(&mut app, &[Char('M')]);
    assert_eq!(app.engine.active_tab().current_position(), first);
}

#[test]
fn editor_captures_shortcuts_paste_and_invalid_locations_without_moving() {
    let mut app = demo();
    let first = app.engine.active_tab().current_position();
    assert!(!app.paste("q"));
    press(
        &mut app,
        &[Char('g'), Char('q'), Char('2'), Char('?'), Enter],
    );
    assert!(app.editor.is_some() && app.notice.is_some());
    // A rejected paste redraws the error, without changing the input buffer.
    assert!(app.paste("\x1b[2J"));
    assert_eq!(app.editor.as_ref().unwrap().value(), "q2?");
    assert!(app.notice.as_ref().unwrap().contains("rejected"));
    press(&mut app, &[Esc, Char('g')]);
    app.paste("#999999");
    press(&mut app, &[Enter]);
    assert!(app.editor.is_some());
    press(&mut app, &[Esc, Char('/')]);
    app.paste("issues");
    press(&mut app, &[Enter]);
    assert_eq!(app.browser.label(), "Issues");
    assert_eq!(app.engine.active_tab().current_position(), first);
    press(&mut app, &[Char('?'), Char('q')]);
    assert!(app.help.is_none());
    assert!(!app.key(Char('q')).unwrap());
}

#[test]
fn invalid_expression_retains_rows_and_disables_navigation() {
    let mut app = demo();
    press(&mut app, &[Char(':')]);
    app.paste(r#"frame.type == "key""#);
    press(&mut app, &[Enter]);
    let filter = &app.engine.active_tab().filter;
    assert_eq!(filter.filter_matches.len(), 2);
    assert_eq!(filter.visible_frame_ids.len(), 17);
    press(&mut app, &[Char('h')]);
    let old = app.engine.active_tab().filter.visible_frame_ids.clone();
    assert_eq!(old.len(), 2);
    press(&mut app, &[Char(':'), Char('!'), Enter]);
    assert!(app.engine.active_tab().filter.filter_error.is_some());
    let before = app.engine.active_tab().current_position();
    press(&mut app, &[Char('n')]);
    assert_eq!(app.engine.active_tab().current_position(), before);
    assert_eq!(app.engine.active_tab().filter.visible_frame_ids, old);
}

#[test]
fn source_switches_keep_independent_positions_and_open_errors_are_recoverable() {
    let mut app = demo();
    press(&mut app, &[Char(']'), Char('m')]);
    let first = app.engine.active_tab().current_position();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("二.flv");
    std::fs::write(&file, analyzer_inputs::demo::build_demo_flv_bytes()).unwrap();
    for path in [dir.path().join("missing.flv"), file] {
        press(&mut app, &[Char('o')]);
        assert!(app.paste(path.to_str().unwrap()));
        press(&mut app, &[Enter]);
        let deadline = Instant::now() + Duration::from_secs(10);
        while app.busy() {
            assert!(Instant::now() < deadline);
            app.poll().unwrap();
            thread::sleep(Duration::from_millis(1));
        }
        if !path.exists() {
            assert!(app.notice.is_some());
            assert_eq!(app.engine.active_tab().current_position(), first);
        }
    }
    assert_eq!(app.engine.tabs.len(), 2);
    assert_eq!(app.engine.active_tab().position_count(), 0);
    press(&mut app, &[Char('T')]);
    assert_eq!(app.engine.active_tab().current_position(), first);
    assert_eq!(app.engine.active_tab().position_count(), 1);
    press(&mut app, &[Char('T'), Char('x')]);
    assert_eq!(app.engine.tabs.len(), 1);
    assert_eq!(app.engine.active_tab().current_position(), first);
}

#[test]
fn tiny_terminal_resize_and_fullscreen_preserve_the_focused_pane() {
    let mut app = demo();
    app.engine.active_tab_mut().title = "任意\x1b[2J\nname".into();
    press(&mut app, &[Tab, End]);
    assert!(screen(&mut app, 22, 5).contains("Resize"));
    press(&mut app, &[Down, PageDown, Char('f')]);
    let view = screen(&mut app, 128, 28);
    assert!(!view.contains('\x1b'));
    assert!(
        view.contains("Tracks") && !view.contains("Selection"),
        "{view}"
    );
    assert!(app.full && app.focus == Focus::Main);
    press(&mut app, &[Esc, Tab]);
    assert!(!app.full && app.focus == Focus::Detail);
    assert!(screen(&mut app, 56, 20).contains("Selection"));
    assert!(matches!(
        Workspace::new(Source::Demo, Some(u32::MAX), None, Default::default()),
        Err(Error::Invalid(_))
    ));
}

#[test]
fn byte_and_field_addresses_open_the_same_real_header_and_preserve_history() {
    let mut app = demo();
    let before = app.engine.active_tab().current_position();
    press(&mut app, &[Char('g')]);
    assert!(app.paste("0x0.8"));
    press(&mut app, &[Enter]);
    assert!(app.editor.is_some() && app.notice.is_some());
    assert_eq!(app.engine.active_tab().current_position(), before);
    press(&mut app, &[Esc, Char('g')]);
    assert!(app.paste("0x0.1"));
    press(&mut app, &[Enter]);
    let tab = app.engine.active_tab();
    assert_eq!(tab.analysis_view, AnalysisView::Bitstream);
    assert_eq!(tab.adjacent_display_byte(0), Some(0));
    assert!(app.focus == Focus::Detail);
    let picture = screen(&mut app, 145, 27);
    assert!(picture.contains("Local 0x0:1"), "{picture}");
    let tab = app.engine.active_tab();
    let view = tab.inspect_view.as_ref().unwrap();
    let field = view
        .tree
        .get(tab.selection.selected_node_id.unwrap())
        .unwrap();
    let name = view.tree.node_path(field.id);
    let target = field.id;
    press(&mut app, &[Backspace]);
    assert_eq!(app.engine.active_tab().current_position(), before);
    press(&mut app, &[Char('F'), Char('g')]);
    app.paste(&name);
    press(&mut app, &[Enter]);
    assert!(app.editor.is_none(), "{:?}", app.notice);
    assert_eq!(
        app.engine.active_tab().selection.selected_node_id,
        Some(target)
    );
    assert!(app.focus == Focus::Main);
    for width in [36, 81, 131] {
        let tree = screen(&mut app, width, 21);
        assert!(tree.contains("Syntax"), "{tree}");
    }
}
