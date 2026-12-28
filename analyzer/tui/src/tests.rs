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

fn settle(app: &mut Workspace) {
    let until = Instant::now() + Duration::from_secs(25);
    loop {
        assert!(Instant::now() < until, "worker did not settle");
        app.poll().unwrap();
        if !app.busy() {
            break;
        }
        thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn a_build_without_decoders_explains_the_missing_feature_but_keeps_evidence_browsable() {
    let mut app = Workspace::new(
        Source::Demo,
        Some(11),
        Some(AnalysisView::Video),
        Default::default(),
    )
    .unwrap();
    settle(&mut app);
    let text = screen(&mut app, 130, 23);
    assert!(text.contains("--features tui,deep-analysis"), "{text}");
    press(&mut app, &[Char('3')]);
    assert_eq!(
        app.engine.active_tab().selection.selected_frame,
        Some(FrameId(11))
    );
    assert!(app.engine.active_tab().inspect_view.is_some());
}

#[test]
fn probes_align_by_presentation_time_and_keep_failed_selections_recoverable() {
    use analyzer_app::{AudioPlot, AudioScope};
    let mut app = Workspace::new(
        Source::Demo,
        Some(11),
        Some(AnalysisView::Video),
        analyzer_decode::playback(),
    )
    .unwrap();
    settle(&mut app);
    let tab = app.engine.active_tab();
    assert_eq!(tab.selection.selected_frame, Some(FrameId(11)));
    let picture = app.media.picture(tab).unwrap();
    assert!(!matches!(
        *picture.state,
        analyzer_playback::DecodeState::Ready(_)
    ));
    press(&mut app, &[Char('r')]);
    assert!(app.focus == Focus::Main);
    assert!(app.notice.as_deref().unwrap().contains("fully decoded"));
    let unavailable = screen(&mut app, 76, 22);
    assert!(!unavailable.contains("r trace"), "{unavailable}");
    press(&mut app, &[Char('5')]);
    settle(&mut app);
    let tab = app.engine.active_tab();
    assert_eq!(tab.analysis_view, AnalysisView::Audio);
    assert_eq!(tab.selection.selected_frame, Some(FrameId(8)));
    assert_eq!(tab.audio_focus.scope, AudioScope::Frame);
    let pcm = app.media.audio(tab).unwrap().analysis.as_ref().unwrap();
    let sample = pcm.sample(0, 912).unwrap();
    press(&mut app, &[Char('g')]);
    app.paste("sample:912,0");
    press(&mut app, &[Enter]);
    assert!(app.editor.is_none());
    assert_eq!(app.engine.active_tab().audio_focus.sample, Some(912));
    let text = screen(&mut app, 150, 32);
    assert!(text.contains(&format!("PCM[912] {sample:+.7}")), "{text}");
    press(&mut app, &[Char('w'), Right]);
    assert_eq!(
        app.engine.active_tab().audio_focus.plot,
        AudioPlot::Spectrum
    );
    let saved = app.engine.active_tab().current_position();
    for query in ["sample:912,2", "sample:999999", "sample:1,2,3", "pixel:0,0"] {
        press(&mut app, &[Char('g')]);
        app.paste(query);
        press(&mut app, &[Enter]);
        assert!(app.editor.is_some() && app.notice.is_some(), "{query}");
        assert_eq!(app.engine.active_tab().current_position(), saved);
        press(&mut app, &[Esc]);
    }
    press(&mut app, &[Backspace]);
    assert_eq!(
        app.engine.active_tab().selection.selected_frame,
        Some(FrameId(11))
    );
    app.close().unwrap();
}

#[test]
fn audio_programme_cycle_redecodes_the_selected_record_and_recovers_from_missing_ids() {
    use analyzer_playback::AudioProgram::{Complete, Independent};
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("programs.eac3");
    let bytes = include_bytes!("../../decode/tests/programs.eac3");
    // The last selected record contains only the first programme.
    std::fs::write(&path, &bytes[..1152 + 512]).unwrap();
    let mut app = Workspace::new(
        Source::File { path, init: None },
        Some(0),
        Some(AnalysisView::Audio),
        analyzer_decode::playback(),
    )
    .unwrap();
    settle(&mut app);
    assert!(screen(&mut app, 150, 32).contains("P0 · p next"));
    for (program, channels) in [(Complete(0), 2), (Independent(1), 1), (Complete(1), 3)] {
        press(&mut app, &[Char('p')]);
        settle(&mut app);
        let tab = app.engine.active_tab();
        let decoded = app.media.audio(tab).unwrap();
        assert_eq!(tab.decode_program, Some(program));
        assert_eq!(decoded.analysis.as_ref().unwrap().layout.len(), channels);
    }
    assert!(screen(&mut app, 150, 32).contains("P1 + dependents"));
    app.engine.reduce(analyzer_app::AppCommand::SelectAnchor(
        analyzer_core::EntityAnchor::Frame(analyzer_core::FrameId(1)),
    ));
    settle(&mut app);
    let tab = app.engine.active_tab();
    assert_eq!(tab.decode_program, Some(Complete(1)));
    assert!(app.media.audio(tab).unwrap().analysis.is_err());
    press(&mut app, &[Char('p')]);
    settle(&mut app);
    let tab = app.engine.active_tab();
    assert_eq!(tab.decode_program, None);
    assert_eq!(
        app.media
            .audio(tab)
            .unwrap()
            .analysis
            .as_ref()
            .unwrap()
            .layout
            .len(),
        1
    );
    app.close().unwrap();
}

#[test]
fn a_position_mark_keeps_its_channel_and_sample_across_source_navigation() {
    let mut app = Workspace::new(
        Source::Demo,
        Some(8),
        Some(AnalysisView::Audio),
        analyzer_decode::playback(),
    )
    .unwrap();
    settle(&mut app);
    press(&mut app, &[Char('g')]);
    assert!(app.paste("sample:912,1"));
    press(&mut app, &[Enter, Char('m'), Up, Char('m')]);
    let tab = app.engine.active_tab();
    assert_eq!(tab.audio_focus.channel, 0);
    assert_eq!(tab.position_count(), 2);
    press(&mut app, &[Char('M')]);
    settle(&mut app);
    let tab = app.engine.active_tab();
    assert_eq!(tab.audio_focus.channel, 1);
    assert_eq!(tab.audio_focus.sample, Some(912));
    assert!(screen(&mut app, 140, 25).contains("ch 1"));
    press(&mut app, &[Enter, Backspace]);
    settle(&mut app);
    let tab = app.engine.active_tab();
    assert_eq!(tab.audio_focus.channel, 1);
    assert_eq!(tab.audio_focus.sample, Some(912));
    app.close().unwrap();
}

#[test]
fn video_only_recording_preserves_pixel_and_anchor_on_invalid_input_or_missing_track() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("clip.ivf");
    std::fs::write(&path, include_bytes!("../../decode/tests/vp8.ivf")).unwrap();
    let mut app = Workspace::new(
        Source::File { path, init: None },
        Some(0),
        Some(AnalysisView::Video),
        analyzer_decode::playback(),
    )
    .unwrap();
    settle(&mut app);
    press(&mut app, &[Char('g')]);
    app.paste("pixel:1,2");
    press(&mut app, &[Enter, Right]);
    assert_eq!(app.video.point(), Some((2, 2)));
    assert_eq!(app.engine.active_tab().video_focus.probe, Some((2, 2)));
    let saved = app.engine.active_tab().current_position();
    press(&mut app, &[Char('5')]);
    assert!(app.notice.is_some());
    assert_eq!(app.engine.active_tab().current_position(), saved);
    for query in ["pixel:999999,0", "pixel:0", "pixel:1,a", "pixel:1,2,3"] {
        press(&mut app, &[Char('g')]);
        app.paste(query);
        press(&mut app, &[Enter]);
        assert!(app.notice.is_some() && app.editor.is_some(), "{query}");
        assert_eq!(app.engine.active_tab().current_position(), saved);
        press(&mut app, &[Esc]);
    }
    press(&mut app, &[Char('s')]);
    assert_eq!(
        app.engine.active_tab().analysis_view,
        AnalysisView::Bitstream
    );
    press(&mut app, &[Backspace]);
    settle(&mut app);
    assert_eq!(app.video.point(), Some((2, 2)));
    use analyzer_playback::reconstruction::Component;
    press(&mut app, &[Char('4'), Char('m'), Char('p'), Char('m')]);
    assert_eq!(app.engine.active_tab().position_count(), 2);
    assert_eq!(app.engine.active_tab().video_focus.component, Component::Cb);
    press(&mut app, &[Char('M')]);
    settle(&mut app);
    assert_eq!(app.engine.active_tab().video_focus.component, Component::Y);
    assert_eq!(app.video.component(), Component::Y);
    press(&mut app, &[Char('M')]);
    settle(&mut app);
    assert_eq!(app.video.component(), Component::Cb);
    app.close().unwrap();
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
        .map(|row| {
            // Ratatui pads wide graphemes with continuation cells. A terminal
            // displays those columns as part of the previous grapheme.
            use unicode_width::UnicodeWidthStr;
            let mut visible = String::new();
            let mut cells = row.iter();
            while let Some(cell) = cells.next() {
                visible.push_str(cell.symbol());
                for _ in 1..cell.symbol().width() {
                    cells.next();
                }
            }
            visible
        })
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
fn comparison_releases_the_link_and_replay_uses_only_the_committed_source() {
    let mut app = demo();
    let first = app.engine.active_tab;
    app.make_recipe = Some(|selection| {
        assert!(selection.init.is_none());
        let name = if selection.demo {
            assert!(selection.tab.source_path.is_none());
            "--demo"
        } else {
            assert!(selection.tab.source_path.is_some());
            "second.flv"
        };
        Ok(crate::Recipe {
            command: format!("yams-probe info {name}"),
            plan: Some("{\"version\":1}".into()),
            run: None,
            note: None,
        })
    });
    press(&mut app, &[Char('C')]);
    assert!(screen(&mut app, 80, 16).contains("two open sources"));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("second.flv");
    std::fs::write(&path, analyzer_inputs::demo::build_demo_flv_bytes()).unwrap();
    press(&mut app, &[Char('o')]);
    assert!(app.paste(path.to_str().unwrap()));
    press(&mut app, &[Enter]);
    settle(&mut app);
    let second = app.engine.active_tab;
    assert_ne!(first, second);
    press(
        &mut app,
        &[Char('g'), Char('#'), Char('5'), Enter, Char('C')],
    );
    assert_eq!(app.engine.secondary_tab, Some(first));
    assert!(app.engine.sync_link.locked);
    for width in [36, 80, 140] {
        assert!(screen(&mut app, width, 20).contains("Compare"));
    }
    press(&mut app, &[Char('t'), Tab, Right, Char('x')]);
    assert_eq!(app.engine.active_tab, first);
    press(&mut app, &[Esc]);
    assert!(app.engine.secondary_tab.is_none() && !app.engine.sync_link.locked);
    press(&mut app, &[Char('y')]);
    assert!(screen(&mut app, 90, 20).contains("info --demo"));
    press(&mut app, &[Esc, Char('T')]);
    assert!(app.print_on_exit.is_none());
    assert_eq!(app.engine.active_tab, second);
    screen(&mut app, 90, 20);
    press(&mut app, &[Down, Char('y')]);
    assert!(app.preview.is_none());
    assert!(app.notice.as_deref().unwrap().contains("preview"));
    press(&mut app, &[Esc, Char('y')]);
    assert!(screen(&mut app, 90, 20).contains("info second.flv"));
    press(&mut app, &[Tab]);
    assert!(screen(&mut app, 40, 10).contains("Analysis plan"));
    assert!(screen(&mut app, 24, 5).contains("Resize"));
    assert!(app.key(Enter).unwrap());
    assert!(app.print_on_exit.is_none());
    assert!(screen(&mut app, 40, 10).contains("Analysis plan"));
    assert!(!app.key(Enter).unwrap());
    assert_eq!(app.print_on_exit.as_deref(), Some("{\"version\":1}"));
    app.close().unwrap();
}

#[test]
fn export_marks_are_inclusive_and_only_a_visible_confirmation_can_write() {
    fn wait_for(app: &mut Workspace, expected: &str) -> String {
        let until = Instant::now() + Duration::from_secs(10);
        loop {
            app.poll().unwrap();
            let output = screen(app, 145, 30);
            if output.contains(expected) {
                return output;
            }
            assert!(Instant::now() < until, "missing {expected}: {output}");
            thread::sleep(Duration::from_millis(4));
        }
    }

    let mut app = demo();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("我的片段.flv");
    press(&mut app, &[Char('e')]);
    assert!(app.editor.is_none() && app.notice.is_some());
    press(
        &mut app,
        &[
            Char('g'),
            Char('#'),
            Char('5'),
            Enter,
            Char('I'),
            Char('g'),
            Char('#'),
            Char('9'),
            Enter,
            Char('O'),
        ],
    );
    assert_eq!(app.engine.active_tab().frame_range(), Some((5, 9)));
    assert!(screen(&mut app, 64, 12).contains("I/O #5..#9"));
    press(&mut app, &[Char('e')]);
    assert!(app.paste(path.to_str().unwrap()));
    press(&mut app, &[Enter]);
    let display = wait_for(&mut app, "Enter save");
    assert!(
        display.contains("Output  #3–#9") && display.contains("我的片段.flv"),
        "{display}"
    );
    screen(&mut app, 23, 5);
    press(&mut app, &[Enter]);
    let display = screen(&mut app, 145, 30);
    assert!(display.contains("Confirm export") && !path.exists());
    press(&mut app, &[Enter]);
    wait_for(&mut app, "Export complete");
    let tab = app.engine.active_tab();
    let expected =
        analyzer_inputs::export_sample_bytes(&tab.session, tab.effective_export_range().unwrap())
            .unwrap();
    assert_eq!(std::fs::read(&path).unwrap().as_slice(), expected.as_ref());
    press(&mut app, &[Esc, Char('R'), Char('D')]);
    assert!(app.engine.active_tab().frame_range().is_none());
    let report = dir.path().join("report.json");
    assert!(app.paste(report.to_str().unwrap()));
    press(&mut app, &[Enter]);
    wait_for(&mut app, "Confirm export");
    press(&mut app, &[Esc]);
    app.close().unwrap();
    assert!(!report.exists());
}

#[test]
fn opening_a_second_source_cannot_redirect_a_prompt_or_strand_comparison() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("other.flv");
    let output = dir.path().join("do-not-create.json");
    std::fs::write(&path, analyzer_inputs::demo::build_demo_flv_bytes()).unwrap();

    for action in [Char('D'), Char('C')] {
        let mut app = demo();
        let first = app.engine.active_tab;
        press(&mut app, &[Char('o')]);
        assert!(app.paste(path.to_str().unwrap()));
        // The worker cannot commit the file until the workspace is polled.
        press(&mut app, &[Enter, action]);
        assert_eq!(app.engine.active_tab, first);
        settle(&mut app);
        assert_ne!(app.engine.active_tab, first);
        if action == Char('D') {
            assert!(app.paste(output.to_str().unwrap()));
            assert!(screen(&mut app, 142, 24).contains("Source changed"));
            press(&mut app, &[Enter]);
            assert!(app.editor.is_none() && !app.export.active() && !app.export.busy());
            assert!(!output.exists());
        } else {
            assert_eq!(app.engine.secondary_tab, Some(first));
            assert!(app.comparison.is_some());
            assert!(!screen(&mut app, 80, 14).contains("two open sources"));
        }
        app.close().unwrap();
    }
}

#[test]
fn path_prompts_hide_rejected_network_locations_before_submit() {
    let mut app = demo();
    for key in [Char('o'), Char('D')] {
        for value in [
            "https://PRIVATE@host/file",
            "//PRIVATE/server/file",
            r"\\PRIVATE\share\file",
        ] {
            press(&mut app, &[key]);
            app.paste(value);
            let display = screen(&mut app, 132, 24);
            assert!(!display.contains("PRIVATE"), "{display}");
            press(&mut app, &[Enter]);
            assert!(app.editor.is_some() && !app.export.active() && app.opening.is_none());
            press(&mut app, &[Esc]);
        }
    }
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
    assert_eq!(app.engine.active_tab().selection.selected_bit(), None);
    press(&mut app, &[Char('F')]);
    assert!(screen(&mut app, 145, 27).contains("Local 0x0:1"));
    press(&mut app, &[Char('g')]);
    app.paste(&name);
    press(&mut app, &[Enter]);
    assert!(app.editor.is_none(), "{:?}", app.notice);
    assert_eq!(
        app.engine.active_tab().selection.selected_node_id,
        Some(target)
    );
    assert_eq!(app.engine.active_tab().selection.selected_bit(), None);
    assert!(!screen(&mut app, 145, 27).contains("Local 0x0:"));
    assert!(app.focus == Focus::Main);
    for width in [36, 81, 131] {
        let tree = screen(&mut app, width, 21);
        assert!(tree.contains("Syntax"), "{tree}");
    }
}

#[test]
fn bit_history_and_marks_distinguish_positions_within_one_field_and_byte() {
    use wire_codec::BitPos;

    let mut app = demo();
    let mut positions = Vec::new();
    for bit in [0, 7] {
        press(&mut app, &[Char('g')]);
        assert!(app.paste(&format!("0x0.{bit}")));
        press(&mut app, &[Enter, Char('m')]);
        let tab = app.engine.active_tab();
        assert_eq!(tab.selection.selected_bit(), Some(BitPos::new(0, bit)));
        positions.push(tab.current_position());
    }
    assert_eq!(app.engine.active_tab().position_count(), 2);
    for (key, expected) in [(Backspace, 0), (Char('F'), 1), (Char('M'), 0)] {
        press(&mut app, &[key]);
        assert_eq!(
            app.engine.active_tab().current_position(),
            positions[expected]
        );
    }
    press(&mut app, &[Char('g')]);
    assert!(app.paste("0x0"));
    press(&mut app, &[Enter]);
    let tab = app.engine.active_tab();
    assert_eq!(tab.selection.selected_byte_offset, Some(0));
    assert_eq!(tab.selection.selected_bit(), None);
    press(&mut app, &[Backspace]);
    assert_eq!(app.engine.active_tab().current_position(), positions[0]);
}

#[test]
fn bit_jumps_restore_plain_bytes_and_cross_record_edges_without_rounding() {
    use wire_codec::BitPos;

    let mut app = demo();
    for query in ["0x9", "0x9.0", "0x9.0"] {
        press(&mut app, &[Char('g')]);
        assert!(app.paste(query));
        press(&mut app, &[Enter]);
    }
    let pointer = app.engine.active_tab().current_position();
    assert_eq!(pointer.anchor, EntityAnchor::SourceBytes(9));
    // Repeating an identical address is a no-op. A byte and bit zero differ.
    press(&mut app, &[Backspace]);
    let tab = app.engine.active_tab();
    assert_eq!(tab.selection.selected_byte_offset, Some(0));
    assert_eq!(tab.selection.selected_bit(), None);
    assert_eq!(tab.adjacent_display_byte(0), Some(9));
    press(&mut app, &[Char('F')]);
    assert_eq!(app.engine.active_tab().current_position(), pointer);
    press(&mut app, &[Left]);
    let tab = app.engine.active_tab();
    assert_eq!(tab.selection.selected_bit(), Some(BitPos::new(8, 7)));
    assert_eq!(tab.adjacent_display_byte(0), Some(8));
    assert!(screen(&mut app, 145, 27).contains("Local 0x8:7"));
    press(&mut app, &[Right]);
    let tab = app.engine.active_tab();
    assert_eq!(tab.selection.selected_bit(), Some(BitPos::new(0, 0)));
    assert_eq!(tab.current_position(), pointer);
}
