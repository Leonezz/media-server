use std::{
    fs,
    time::{Duration, Instant},
};

use ratatui::{Terminal, backend::TestBackend};

use analyzer_app::{AppCommand, WorkspaceEngine};
use analyzer_core::{export_doctor_json, export_doctor_markdown, export_sample_bytes};
use analyzer_inputs::{Inputs, demo};

use super::*;

fn engine() -> WorkspaceEngine {
    let s = Inputs::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None).unwrap();
    WorkspaceEngine::new(vec![("demo".into(), None, s)]).0
}

fn settle(export: &mut Export) {
    let end = Instant::now() + Duration::from_secs(5);
    while export.busy() && !matches!(export.phase, Phase::Confirm) {
        assert!(Instant::now() < end, "export worker did not settle");
        if !export.poll().unwrap() {
            thread::sleep(Duration::from_millis(1));
        }
    }
}

fn screen(export: &Export, width: u16, height: u16) -> String {
    let mut term = Terminal::new(TestBackend::new(width, height)).unwrap();
    term.draw(|frame| {
        let area = frame.area();
        export.render(frame, area);
    })
    .unwrap();
    term.backend()
        .buffer()
        .content()
        .chunks(usize::from(width))
        .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn preview_owns_the_exact_marked_and_planned_clip_until_confirmation() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("my clip.flv");
    let mut app = engine();
    let tab = app.active_tab_mut();
    let mut export = Export::default();
    assert!(
        export
            .prepare(Kind::Clip, path.clone(), tab, vec![], false)
            .is_err()
    );
    tab.set_frame_range((9, 5));
    let expected =
        export_sample_bytes(&tab.session, tab.effective_export_range().unwrap()).unwrap();
    export
        .prepare(Kind::Clip, path.clone(), tab, vec![], false)
        .unwrap();
    export.key(KeyCode::Enter).unwrap(); // no approval before a plan is available
    assert!(matches!(export.phase, Phase::Planning));
    assert!(
        export
            .prepare(Kind::Report, path.clone(), tab, vec![], false)
            .is_err()
    );
    tab.set_frame_range((14, 16));
    settle(&mut export);
    export.key(KeyCode::Enter).unwrap(); // the plan arrived but has not been shown
    assert!(matches!(export.phase, Phase::Confirm));
    let preview = screen(&export, 90, 21);
    assert!(preview.contains("Marked  #5–#9"), "{preview}");
    assert!(preview.contains("Output  #3–#9"), "{preview}");
    assert!(preview.contains("2 records earlier"), "{preview}");
    assert!(preview.contains("Enter save"));
    assert!(preview.contains("Destination") && export.destination.ends_with("my clip.flv"));
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
    export.key(KeyCode::Enter).unwrap();
    export.key(KeyCode::Enter).unwrap();
    export.key(KeyCode::Esc).unwrap();
    assert!(matches!(export.phase, Phase::Writing));
    settle(&mut export);
    assert!(matches!(export.phase, Phase::Saved(n) if n == expected.len()));
    assert_eq!(fs::read(path).unwrap().as_slice(), expected.as_ref());
    assert!(screen(&export, 80, 16).contains("Export complete"));
    export.key(KeyCode::Enter).unwrap();
    assert!(!export.active() && !export.busy());
}

#[test]
fn cancelling_either_side_of_the_prompt_or_dropping_never_writes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("report.json");
    let app = engine();
    let mut export = Export::default();
    for ready in [false, true] {
        export
            .prepare(Kind::Report, path.clone(), app.active_tab(), vec![], false)
            .unwrap();
        if ready {
            settle(&mut export);
            assert!(matches!(export.phase, Phase::Confirm));
        }
        export.key(KeyCode::Esc).unwrap();
        assert!(!export.active());
        settle(&mut export);
        assert!(!export.busy());
        assert!(!path.exists());
    }
    export
        .prepare(Kind::Report, path.clone(), app.active_tab(), vec![], false)
        .unwrap();
    settle(&mut export);
    drop(export);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 0);
}

#[test]
fn report_is_the_original_full_snapshot_and_shutdown_waits_for_publication() {
    let dir = tempfile::tempdir().unwrap();
    for (ext, label) in [("JSON", "JSON"), ("md", "Markdown")] {
        let mut app = engine();
        let tab = app.active_tab_mut();
        tab.set_frame_range((3, 3));
        let expected = if ext == "JSON" {
            export_doctor_json(&tab.session).unwrap()
        } else {
            export_doctor_markdown(&tab.session)
        };
        let path = dir.path().join(format!("doctor.{ext}"));
        let mut export = Export::default();
        export
            .prepare(Kind::Report, path.clone(), tab, vec![], false)
            .unwrap();
        Arc::make_mut(&mut tab.session).name = "changed.flv".into();
        settle(&mut export);
        let preview = screen(&export, 80, 15);
        assert!(
            preview.contains(&format!("Stream Doctor · {label}")),
            "{preview}"
        );
        assert!(preview.contains("ignores range and filters"));
        assert!(!path.exists());
        export.key(KeyCode::Enter).unwrap();
        export.close().unwrap();
        assert_eq!(fs::read_to_string(path).unwrap(), expected);
        assert!(!export.busy());
    }
}

#[test]
fn a_partial_report_keeps_its_session_and_revision_across_same_named_tabs() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("report.json");
    let sessions = ["first.flv", "second.flv"]
        .into_iter()
        .map(|name| {
            let session = Inputs::from_bytes(name, demo::build_demo_flv_bytes(), None).unwrap();
            ("capture.flv".into(), None, session)
        })
        .collect();
    let mut app = WorkspaceEngine::new(sessions).0;
    let original = app.active_tab;
    let other = app.tabs.iter().find(|tab| tab.id != original).unwrap().id;
    let revision = app.active_tab().session.revision;
    let expected = export_doctor_json(&app.active_tab().session).unwrap();
    let mut export = Export::default();
    export
        .prepare(Kind::Report, path.clone(), app.active_tab(), vec![], true)
        .unwrap();
    app.reduce(AppCommand::SwitchTab(other));
    let tab = app.tab_by_id_mut(original).unwrap();
    tab.title = "renamed.flv".into();
    let newer = Arc::make_mut(&mut tab.session);
    newer.revision += 1;
    newer.name = "later.flv".into();
    settle(&mut export);
    let confirmed = screen(&export, 110, 20);
    assert!(confirmed.contains(&format!("Session #{} · capture.flv", original.0)));
    assert!(!confirmed.contains(&format!("Session #{} ·", other.0)));
    assert!(confirmed.contains(&format!("Snapshot r{revision} ·")));
    assert!(confirmed.contains("partial capture") && !confirmed.contains("renamed.flv"));
    export.key(KeyCode::Enter).unwrap();
    settle(&mut export);
    let saved = screen(&export, 110, 20);
    assert!(saved.contains("Export complete") && saved.contains("partial capture"));
    assert!(saved.contains(&format!("Session #{} · capture.flv", original.0)));
    assert_eq!(fs::read_to_string(path).unwrap(), expected);
}

#[test]
fn reports_keep_capture_hosts_out_of_both_formats_after_stop() {
    use analyzer_core::{
        CaptureBoundary, CaptureEnd, CaptureInput, CaptureLimit, CaptureLimits, CaptureRejection,
        CaptureUsage,
    };
    let dir = tempfile::tempdir().unwrap();
    for (ext, live) in [("json", true), ("md", true), ("json", false), ("md", false)] {
        let mut app = engine();
        let tab = app.active_tab_mut();
        tab.live.is_live = live;
        tab.title = "HTTP-FLV capture".into();
        // Live handles already omit paths and credentials, but keep the authority.
        // A stopped HTTP-FLV snapshot is reconstructed and no longer marked live.
        let session = Arc::make_mut(&mut tab.session);
        session.name = "http://PRIVATE.example:8181".into();
        session.origin = analyzer_core::SessionOrigin::Reconstructed;
        session.capture = Some(CaptureBoundary {
            usage: CaptureUsage {
                bytes: 1024,
                records: 15,
                limits: CaptureLimits {
                    max_bytes: 4096,
                    max_records: 15,
                },
            },
            accepted_inputs: 10,
            first_rejected: Some(CaptureRejection {
                input: CaptureInput::ChunkDelimiter,
                exceeded: CaptureLimit::Records,
                bytes: 2,
                records: Some(1),
            }),
            end: (!live).then_some(CaptureEnd::Limit),
        });
        let original = tab.session.name.clone();
        let path = dir.path().join(format!("report-{live}.{ext}"));
        let mut export = Export::default();
        export
            .prepare(Kind::Report, path.clone(), tab, vec![], false)
            .unwrap();
        settle(&mut export);
        assert!(screen(&export, 120, 24).contains("HTTP-FLV capture"));
        export.key(KeyCode::Enter).unwrap();
        export.close().unwrap();
        let report = fs::read_to_string(path).unwrap();
        assert!(report.contains("HTTP-FLV capture"));
        assert!(!report.contains("PRIVATE") && !report.contains(":8181"));
        assert!(report.contains("DTS_ROLLBACK"));
        if ext == "json" {
            let report: serde_json::Value = serde_json::from_str(&report).unwrap();
            assert_eq!(
                report["capture"]["boundary"],
                serde_json::to_value(tab.session.capture).unwrap()
            );
            assert_eq!(
                report["capture"]["snapshot"],
                serde_json::to_value(tab.session.snapshot_ref()).unwrap()
            );
        } else {
            assert!(report.contains("retained 10 inputs"));
            assert!(report.contains("ChunkDelimiter"));
            assert_eq!(report.contains("Capture ended"), !live);
        }
        assert_eq!(tab.session.name, original);
    }
}

#[test]
fn clip_confirmation_distinguishes_partial_index_live_and_partial_capture() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("clip.flv");
    let mut app = engine();
    let tab = app.active_tab_mut();
    tab.set_frame_range((3, 9));
    for (indexing, live, partial, label) in [
        (true, false, false, "partial index"),
        (false, true, false, "live"),
        (false, false, true, "partial capture"),
    ] {
        tab.live.is_live = live;
        tab.coverage = indexing.then_some(analyzer_app::FileCoverage {
            task: None,
            total_bytes: tab.session.summary.total_bytes,
        });
        let mut export = Export::default();
        export
            .prepare(Kind::Clip, path.clone(), tab, vec![], partial)
            .unwrap();
        settle(&mut export);
        let preview = screen(&export, 110, 20);
        assert!(
            preview.contains(&format!("indexed records · {label}")),
            "{preview}"
        );
        export.close().unwrap();
    }
    assert!(!path.exists());
}

#[test]
fn export_confirmation_does_not_echo_private_or_unsafe_source_titles() {
    let dir = tempfile::tempdir().unwrap();
    let mut app = engine();
    for title in [
        "https://host/PRIVATE.flv",
        "//server/share/PRIVATE.flv",
        "token=PRIVATE.flv",
        "PRIVATE\x1b[2J",
        "/PRIVATE/local.flv",
    ] {
        let tab = app.active_tab_mut();
        tab.title = title.into();
        let mut export = Export::default();
        export
            .prepare(
                Kind::Report,
                dir.path().join("report.json"),
                tab,
                vec![],
                false,
            )
            .unwrap();
        settle(&mut export);
        let preview = screen(&export, 100, 22);
        assert!(preview.contains(&format!("Session #{} ·", tab.id.0)));
        assert!(
            !preview.contains("PRIVATE") && !preview.contains("://"),
            "{preview}"
        );
        if title.starts_with("/PRIVATE") {
            assert!(preview.contains("local.flv"));
        }
        export.close().unwrap();
    }
}

#[test]
fn existing_protected_and_concurrently_created_files_survive() {
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("PRIVATE-init.mp4");
    let alias = dir.path().join("PRIVATE-alias.mp4");
    let race = dir.path().join("PRIVATE-winner.json");
    fs::write(&input, b"original").unwrap();
    fs::hard_link(&input, &alias).unwrap();
    let mut app = engine();
    let tab = app.active_tab_mut();
    tab.set_frame_range((5, 9));
    for (path, kind) in [
        (&input, Kind::Report),
        (&alias, Kind::Clip),
        (&race, Kind::Clip),
    ] {
        let mut export = Export::default();
        export
            .prepare(kind, path.clone(), tab, vec![input.clone()], false)
            .unwrap();
        settle(&mut export);
        if path == &race {
            assert!(matches!(export.phase, Phase::Confirm));
            assert!(screen(&export, 90, 21).contains("Enter save"));
            fs::write(path, b"winner").unwrap();
            export.key(KeyCode::Enter).unwrap();
            settle(&mut export);
        }
        assert!(matches!(export.phase, Phase::Failed(_)));
        let failure = screen(&export, 80, 15);
        assert!(
            failure.contains("Export failed") && !failure.contains("PRIVATE"),
            "{failure}"
        );
        export.key(KeyCode::Esc).unwrap();
        assert!(!export.active());
    }
    assert_eq!(fs::read(input).unwrap(), b"original");
    assert_eq!(fs::read(alias).unwrap(), b"original");
    assert_eq!(fs::read(race).unwrap(), b"winner");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 3);
}

#[test]
fn unsafe_paths_and_low_level_messages_are_not_shown() {
    let app = engine();
    for path in [
        "",
        "https://user:PRIVATE@test/a",
        " //PRIVATE@host/report.md",
        "//PRIVATE@example.test/media.flv",
        r"\\PRIVATE@host\reports\test.md",
        r"/\PRIVATE@host/reports/test.md",
        r"\/PRIVATE@host/reports/test.md",
        r"\\?\UNC\PRIVATE\files\test.md",
        "s3:PRIVATE/object",
        "rtmp:/PRIVATE/live",
        "token=PRIVATE",
        "fake\nreport",
        "a\u{202e}.md",
        "x\x1b[2J",
    ] {
        let mut export = Export::default();
        let error = export
            .prepare(Kind::Report, path.into(), app.active_tab(), vec![], false)
            .unwrap_err();
        assert!(!error.contains("PRIVATE"));
        assert!(!export.active() && !export.busy());
    }
    assert!(!explain(&AnalyzerError::InvalidRange("PRIVATE".into())).contains("PRIVATE"));
}

#[test]
fn path_input_can_be_incomplete_but_must_be_safe_to_echo() {
    for text in ["", "/", "./", "./local/", "/tmp/目录/", "some 'file'.mp4"] {
        assert!(safe_path_input(text), "{text}");
    }
    for text in [
        "//server",
        r"\\server",
        r"  \\server\share",
        "ssh://user@host/local",
        "file:///PRIVATE/recording",
        "secret=PRIVATE",
        "Bearer PRIVATE",
        "user:PRIVATE@host",
        "foo\nbar",
    ] {
        assert!(!safe_path_input(text));
        assert!(display_local_path(Path::new(text)).is_err());
    }
    assert!(display_local_path(Path::new("./local/")).is_err());
}

#[test]
fn a_clipped_destination_blocks_approval_even_if_all_report_rows_fit() {
    let app = engine();
    let dir = tempfile::tempdir().unwrap();
    let leaf = format!("{}.json", "x".repeat(180));
    let path = dir.path().join(&leaf);
    let mut export = Export::default();
    export
        .prepare(Kind::Report, path.clone(), app.active_tab(), vec![], false)
        .unwrap();
    settle(&mut export);
    let small = screen(&export, 80, 11);
    assert!(small.contains("ignores range and filters") && small.contains("Destination"));
    assert!(small.contains("Resize") && !small.contains("Enter save"));
    export.key(KeyCode::Enter).unwrap();
    assert!(matches!(export.phase, Phase::Confirm));
    assert!(!path.exists());

    // A wide terminal can show a long path without adding any rows.
    let wide = screen(&export, 360, 11);
    assert!(
        wide.contains(&leaf) && wide.contains("Enter save"),
        "{wide}"
    );
    export.key(KeyCode::Esc).unwrap();
    settle(&mut export);
    export
        .prepare(Kind::Report, path.clone(), app.active_tab(), vec![], false)
        .unwrap();
    settle(&mut export);
    export.key(KeyCode::Enter).unwrap();
    assert!(matches!(export.phase, Phase::Confirm));
    export.close().unwrap();
    assert!(!path.exists());
}

#[test]
fn damaged_interval_and_destination_must_both_be_visible_to_confirm() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("long destination with spaces 部分片段.flv");
    let mut app = engine();
    let tab = app.active_tab_mut();
    tab.set_frame_range((3, 13));
    let mut export = Export::default();
    export
        .prepare(Kind::Clip, path.clone(), tab, vec![], false)
        .unwrap();
    settle(&mut export);
    let preview = screen(&export, 86, 17);
    assert!(
        preview.contains("damaged records") && preview.contains("first #11"),
        "{preview}"
    );
    assert!(preview.contains("Enter save"), "{preview}");
    let tiny = screen(&export, 24, 4);
    assert!(tiny.contains("Resize") && !tiny.contains("Enter save"));
    export.key(KeyCode::Enter).unwrap();
    assert!(matches!(export.phase, Phase::Confirm));
    let compact = screen(&export, 32, 8);
    assert!(compact.contains("Resize") && compact.contains("Esc cancel"));
    assert!(!compact.contains("Enter save"));
    export.key(KeyCode::End).unwrap();
    let tail = screen(&export, 32, 8);
    assert!(tail.contains("New file only"), "{tail}");
    export.key(KeyCode::Enter).unwrap();
    assert!(matches!(export.phase, Phase::Confirm));
    export.key(KeyCode::Home).unwrap();
    assert_eq!(screen(&export, 32, 8), compact);
    assert!(!path.exists());
    let restored = screen(&export, 160, 32);
    assert!(restored.contains("Enter save") && restored.contains("New file only"));
    export.key(KeyCode::Enter).unwrap();
    settle(&mut export);
    assert!(matches!(export.phase, Phase::Saved(_)));
    assert!(path.exists());
}

#[test]
fn remux_reports_source_bytes_then_publishes_the_new_mp4_with_both_tracks() {
    let input = PathBuf::from("../../landing/media/analyzer/train-passage.mp4");
    let session = Inputs::open_file(&input).unwrap();
    let mut app = WorkspaceEngine::new(vec![("train".into(), Some(input), session)]).0;
    let tab = app.active_tab_mut();
    tab.set_frame_range((428, 570));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sample.mp4");
    let mut export = Export::default();
    export
        .prepare(Kind::Clip, path.clone(), tab, vec![], false)
        .unwrap();
    settle(&mut export);
    let preview = screen(&export, 84, 17);
    assert!(preview.contains("Output  #310–#570"), "{preview}");
    assert!(
        preview.contains("source sample bytes before remuxing"),
        "{preview}"
    );
    assert!(preview.contains("Remux · video #0 · audio #1"), "{preview}");
    export.key(KeyCode::Enter).unwrap();
    settle(&mut export);
    let written = fs::metadata(&path).unwrap().len();
    assert!(matches!(export.phase, Phase::Saved(bytes) if bytes as u64 == written));
    let saved = Inputs::open_file(path).unwrap();
    assert_eq!(saved.tracks.len(), 2);
    assert_eq!(saved.indexed_samples(saved.tracks[0].id), 102);
    assert_eq!(saved.indexed_samples(saved.tracks[1].id), 159);
}

#[test]
fn shutdown_propagates_a_confirmed_write_failure_and_reaps_once() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("report.json");
    let app = engine();
    let mut export = Export::default();
    export
        .prepare(Kind::Report, path.clone(), app.active_tab(), vec![], false)
        .unwrap();
    settle(&mut export);
    assert!(screen(&export, 80, 15).contains("Enter save"));
    fs::write(&path, b"winner").unwrap();
    export.key(KeyCode::Enter).unwrap();
    assert!(matches!(
        export.close(),
        Err(Error::Export(AnalyzerError::ExportIo(_)))
    ));
    assert!(!export.active() && !export.busy());
    export.close().unwrap();
    assert_eq!(fs::read(path).unwrap(), b"winner");
}
