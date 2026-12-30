use std::io::Write;

use analyzer_app::{AppCommand, ByteDomain, FileCoverage, WorkspaceEngine};
#[cfg(feature = "deep-analysis")]
use analyzer_core::AnalysisEntity;
use analyzer_core::DiagnosticId;
use analyzer_inputs::{Inputs, demo};

use super::*;

fn engine() -> WorkspaceEngine {
    let session = Inputs::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None).unwrap();
    WorkspaceEngine::new(vec![("demo.flv".into(), None, session)]).0
}

fn replay(tab: &SessionState) -> Replay<'_> {
    Replay {
        tab,
        init: None,
        pixel: None,
        component: Component::Y,
        audio: None,
        bit: None,
        demo: tab.source_path.is_none(),
        deep: cfg!(feature = "deep-analysis"),
    }
}

// Only the POSIX subset emitted by quote(). Parse the actual displayed text
// without starting a shell, even when the fixture includes shell operators.
fn parse(command: &str) -> Cli {
    let mut args = Vec::new();
    let mut word = String::new();
    let mut quoted = false;
    let mut chars = command.chars();
    while let Some(c) = chars.next() {
        match c {
            '\'' => quoted = !quoted,
            '\\' if !quoted => word.push(chars.next().unwrap()),
            ' ' if !quoted => args.push(std::mem::take(&mut word)),
            _ => word.push(c),
        }
    }
    assert!(!quoted);
    args.push(word);
    Cli::try_parse_from(args).unwrap()
}

fn run_plan(recipe: &Recipe) -> Value {
    let mut file = tempfile::NamedTempFile::new().unwrap();
    file.write_all(recipe.plan.as_ref().unwrap().as_bytes())
        .unwrap();
    let mut cli = parse(recipe.run.as_deref().unwrap());
    let Command::Run {
        plan: Some(path),
        stdio: false,
        ..
    } = &mut cli.command
    else {
        panic!("expected a file-based plan")
    };
    assert_eq!(path.as_path(), Path::new("query.json"));
    // Only redirect the plan itself to a unique test file. The displayed
    // invocation must independently reopen the correct recording.
    *path = file.path().to_owned();
    let mut bytes = Vec::new();
    crate::run(cli, &mut bytes).unwrap();
    serde_json::from_slice(&bytes).unwrap()
}

fn check(input: Replay<'_>) -> (Recipe, Value) {
    let recipe = recipe(input).unwrap();
    let mut bytes = Vec::new();
    crate::run(parse(&recipe.command), &mut bytes).unwrap();
    let direct: Value = serde_json::from_slice(&bytes).unwrap();
    let batch = run_plan(&recipe);
    let rows = batch["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    let result = &rows[0]["result"];
    assert_eq!(result["schema"], direct["schema"]);
    assert_eq!(result["selection"], direct["selection"]);
    // Reopening a recording allocates a fresh source identity. Verify that
    // boundary explicitly and compare every other part of the native probe.
    let mut data = result["data"].clone();
    let origin_id = "/native/origin/source_id";
    if let Some(new) = data.pointer_mut(origin_id) {
        let old = direct["data"].pointer(origin_id).unwrap();
        assert!(old.is_u64() && new.is_u64());
        assert_ne!(old, new);
        *new = old.clone();
    }
    assert_eq!(data, direct["data"]);
    (recipe, direct)
}

#[test]
fn vvc_operating_point_survives_direct_and_plan_replay() {
    use analyzer_inputs::InputOptions;

    let file = Path::new("../../codec/vvc/tests/vtm-ols.vvc").to_owned();
    let session = InputOptions::default()
        .with_vvc_operating_point(InputOptions::parse_vvc_operating_point("1:0").unwrap())
        .open_file(&file)
        .unwrap();
    let mut engine = WorkspaceEngine::new(vec![("both".into(), Some(file), session)]).0;
    engine.reduce(AppCommand::OpenInView {
        view: AnalysisView::Timing,
        anchor: analyzer_core::EntityAnchor::Frame(FrameId(13)),
    });
    let (recipe, direct) = check(replay(engine.active_tab()));
    assert!(recipe.command.contains("--vvc-operating-point 1:0"));
    assert!(recipe.run.unwrap().contains("--vvc-operating-point 1:0"));
    assert_eq!(
        direct["source"]["vvc_operating_point"],
        json!({"ols_index":1, "highest_tid":0})
    );
}

#[test]
fn av2_operating_point_with_complete_stream_survives_direct_and_plan_replay() {
    use analyzer_inputs::InputOptions;
    let file = Path::new("../../codec/av2/tests/data/avm-mlayer-tip.obu").to_owned();
    let session = InputOptions::default()
        .with_av2_complete_stream()
        .with_av2_operating_point(InputOptions::parse_av2_operating_point("0:0:0").unwrap())
        .open_file(&file)
        .unwrap();
    let mut engine = WorkspaceEngine::new(vec![("M0".into(), Some(file), session)]).0;
    engine.reduce(AppCommand::OpenInView {
        view: AnalysisView::Timing,
        anchor: analyzer_core::EntityAnchor::Frame(FrameId(7)),
    });
    let (recipe, direct) = check(replay(engine.active_tab()));
    for cmd in [recipe.command, recipe.run.unwrap()] {
        assert!(cmd.contains("--av2-operating-point 0:0:0"), "{cmd}");
        assert!(cmd.contains("--av2-complete-stream"), "{cmd}");
    }
    assert_eq!(
        direct["source"]["av2_operating_point"],
        json!({"xlayer_id":0,"ops_id":0,"op_index":0})
    );
    assert_eq!(direct["source"]["av2_complete_stream"], true);
}

#[test]
fn complete_av2_survives_direct_and_plan_replay() {
    let file = Path::new("../../codec/av2/tests/data/avm-order-resize.obu").to_owned();
    let session = analyzer_inputs::InputOptions::default()
        .with_av2_complete_stream()
        .open_file(&file)
        .unwrap();
    let mut engine = WorkspaceEngine::new(vec![("resize.obu".into(), Some(file), session)]).0;
    engine.reduce(AppCommand::OpenInView {
        view: AnalysisView::Timing,
        anchor: analyzer_core::EntityAnchor::Frame(FrameId(9)),
    });
    let (recipe, direct) = check(replay(engine.active_tab()));
    assert!(recipe.command.contains("--av2-complete-stream"));
    assert!(recipe.run.unwrap().contains("--av2-complete-stream"));
    assert_eq!(direct["source"]["av2_complete_stream"], true);
}

#[test]
fn an_av2_implicit_picture_and_a_display_in_the_same_record_replay_the_exact_selection() {
    let file = Path::new("../inputs/tests/svt-av2.ivf").to_owned();
    let session = Inputs::open_file(&file).unwrap();
    let mut engine = WorkspaceEngine::new(vec![("sample.ivf".into(), Some(file), session)]).0;
    engine.reduce(AppCommand::SetAnalysisView(AnalysisView::Video));
    let panel =
        analyzer_app::project_presentation(&engine.active_tab().session, FrameId(1)).unwrap();
    engine.reduce(AppCommand::SelectAnalysis(
        panel.rows[0].picture.as_ref().unwrap().key,
    ));
    let (recipe, deferred) = check(Replay {
        pixel: Some((0, 0)),
        ..replay(engine.active_tab())
    });
    if cfg!(feature = "deep-analysis") {
        assert!(recipe.command.contains("--picture 1"));
        assert_eq!(deferred["selection"]["picture"], 1);
        assert!(deferred["selection"]["display"].is_null());
        assert_eq!(deferred["data"]["samples"]["y"], 72);
    } else {
        assert!(recipe.note.unwrap().contains("No preview decoder"));
        assert_eq!(deferred["data"]["rows"][0]["picture"], 1);
        assert_eq!(deferred["data"]["rows"][0]["output"], "implicit");
        assert_eq!(deferred["data"]["rows"][0]["display"], 2);
    }
    for (row, event, picture) in [(1, 1, 2), (0, 2, 1)] {
        let key = panel.rows[row].display.as_ref().unwrap().key;
        engine.reduce(AppCommand::SelectAnalysis(key));
        assert_eq!(engine.active_tab().selection.analysis, Some(key));
        let (recipe, shown) = check(Replay {
            pixel: Some((0, 0)),
            ..replay(engine.active_tab())
        });
        if cfg!(feature = "deep-analysis") {
            assert!(recipe.command.contains(&format!("--display {event}")));
            assert_eq!(shown["selection"]["display"], event);
            assert_eq!(shown["selection"]["picture"], picture);
            assert_eq!(
                shown["data"]["samples"]["y"],
                if event == 1 { 44 } else { 72 }
            );
        } else {
            assert!(recipe.note.unwrap().contains("No preview decoder"));
            assert_eq!(shown["data"]["rows"][0]["display"], event);
            assert_eq!(shown["data"]["rows"][0]["picture"], picture);
        }
    }
}

#[test]
fn an_av2_unconfirmed_display_request_replays_its_own_obu() {
    // Join after the key. Keep only the delimiter and sequence header.
    // This hidden intra refreshes slot 2, while the SEF asks for unknown slot 3.
    let mut ivf = include_bytes!("../../../../inputs/tests/svt-av2.ivf")[..68].to_vec();
    ivf.extend_from_slice(&[
        0x08, 0x1c, 0xe0, 0x12, 0x83, 0xe0, 0, 0, 0xb0, 0x02, 0x30, 0xde,
    ]);
    let size = (ivf.len() - 44) as u32;
    ivf[24..28].copy_from_slice(&1_u32.to_le_bytes());
    ivf[32..36].copy_from_slice(&size.to_le_bytes());
    let mut file = tempfile::Builder::new().suffix(".ivf").tempfile().unwrap();
    file.write_all(&ivf).unwrap();
    let path = file.path().to_owned();
    let session = Inputs::open_file(&path).unwrap();
    let mut engine = WorkspaceEngine::new(vec![("hidden.ivf".into(), Some(path), session)]).0;
    engine.reduce(AppCommand::SetAnalysisView(AnalysisView::Video));
    let panel =
        analyzer_app::project_presentation(&engine.active_tab().session, FrameId(0)).unwrap();
    let hidden = &panel.rows[0];
    let request = &panel.rows[1];
    assert!(hidden.picture.is_some() && hidden.display.is_none());
    assert!(request.picture.is_none() && request.display.is_none());
    assert_ne!(hidden.note, request.note);
    engine.reduce(AppCommand::SelectAnalysis(request.action.key));
    let (recipe, query) = check(replay(engine.active_tab()));
    assert!(recipe.note.unwrap().contains("unconfirmed"));
    assert_eq!(query["data"]["rows"].as_array().unwrap().len(), 1);
    assert_eq!(query["data"]["rows"][0]["unit_id"], 3);
}

#[test]
fn demo_overview_timing_zero_and_issue_match_the_index() {
    let mut engine = engine();
    engine.reduce(AppCommand::SetAnalysisView(AnalysisView::Overview));
    let (overview, _) = check(replay(engine.active_tab()));
    assert!(overview.command.starts_with("yams-probe info --demo "));
    assert_eq!(
        overview.run.as_deref(),
        Some("yams-probe run --demo --plan query.json")
    );
    engine.reduce(AppCommand::OpenInView {
        view: AnalysisView::Timing,
        anchor: Anchor::Frame(FrameId(0)),
    });
    let (timing, report) = check(replay(engine.active_tab()));
    assert!(timing.command.contains("query timing --demo --record 0 "));
    assert_eq!(report["data"]["rows"][0]["record"], 0);
    engine.reduce(AppCommand::SelectAnchor(Anchor::Issue(DiagnosticId(0))));
    let (issue, report) = check(replay(engine.active_tab()));
    assert!(issue.command.contains("query issues"));
    assert_eq!(report["data"]["rows"][0]["issue"], 0);
}

#[test]
fn filter_and_marked_range_are_read_only() {
    let mut engine = engine();
    let tab = engine.active_tab_mut();
    tab.filter.filter_input = r#"frame.type == "key""#.into();
    tab.apply_filter_input();
    let (filtered, report) = check(replay(tab));
    assert!(
        filtered
            .command
            .contains(r#"--where 'frame.type == "key"'"#)
    );
    let rows = report["data"]["rows"].as_array().unwrap();
    assert!(!rows.is_empty() && rows.iter().all(|r| r["type"] == "key"));
    tab.set_frame_range((9, 3));
    let (range, report) = check(replay(tab));
    assert!(range.command.contains("extract --dry-run"));
    assert!(range.command.contains("--start 3 "));
    assert!(range.command.contains("--end 9 "));
    assert_eq!(report["data"]["written"], false);
    assert!(range.note.is_some());
}

#[test]
fn an_elementary_export_preserves_the_workbench_marks_in_both_replays() {
    let path = Path::new("../inputs/tests/vtm.vvc").to_owned();
    let session = Inputs::open_file(&path).unwrap();
    let mut engine = WorkspaceEngine::new(vec![("vtm.vvc".into(), Some(path), session)]).0;
    let tab = engine.active_tab_mut();
    tab.set_frame_range((7, 9));
    let marked = tab.effective_export_range().unwrap();
    assert_eq!((marked.start_frame, marked.end_frame), (7, 9));
    assert_eq!(
        tab.session.nearest_keyframe_before(FrameId(7)),
        Some(FrameId(5))
    );
    let (_, report) = check(replay(tab));
    assert_eq!(report["data"]["output"]["start"], 7);
    assert_eq!(report["data"]["output"]["end_inclusive"], 9);
    assert_eq!(report["data"]["snapped"], false);
    assert_eq!(report["data"]["written"], false);
}

#[test]
fn selected_syntax_and_physical_bits_round_trip() {
    let mut engine = engine();
    engine.reduce(AppCommand::SetAnalysisView(AnalysisView::Bitstream));
    let view = engine.active_tab().inspect_view.clone().unwrap();
    let field = view.tree.find_by_path("tag_type").unwrap();
    engine.reduce(AppCommand::SelectSyntaxNode(field.id));
    let (_, report) = check(replay(engine.active_tab()));
    let path = view.tree.logical_node_path(field.id);
    assert_eq!(report["selection"]["path"], path);
    let bit = field.span.start;
    for domain in [ByteDomain::Local, ByteDomain::Media] {
        engine.active_tab_mut().byte_domain = Some(domain);
        let (_, result) = check(Replay {
            bit: Some(bit),
            ..replay(engine.active_tab())
        });
        let hit = &result["data"]["layers"][0]["hit"];
        assert_eq!(hit["byte"], bit.byte);
        assert_eq!(hit["bit"], bit.bit);
        assert_eq!(hit["path"], path);
        if domain == ByteDomain::Local {
            assert_eq!(result["selection"]["byte"], bit.byte);
        } else {
            assert_eq!(result["selection"]["domain"], "media");
            let offset = result["selection"]["offset"].as_u64().unwrap();
            assert_eq!(
                view.backing.local_byte(offset as usize),
                Some(bit.byte as usize)
            );
        }
    }
}

#[test]
fn shell_quotes_are_lossless_and_the_plan_never_binds_a_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("A kid's $clip; 1.flv");
    std::fs::write(&path, demo::build_demo_flv_bytes()).unwrap();
    let mut engine = engine();
    let tab = engine.active_tab_mut();
    tab.source_path = Some(path.clone());
    tab.analysis_view = AnalysisView::Overview;
    let (file, _) = check(replay(tab));
    assert!(file.command.contains(r#"A kid'\''s $clip; 1.flv'"#));
    assert!(!file.plan.as_deref().unwrap().contains("$clip"));
    let init = Path::new("a second ' init.mp4");
    let pair = recipe(Replay {
        init: Some(init),
        ..replay(tab)
    })
    .unwrap();
    let Command::Info { input, .. } = parse(&pair.command).command else {
        panic!("expected info")
    };
    assert_eq!(input.file.as_ref(), Some(&path));
    assert_eq!(input.init.as_deref(), Some(init));
    let Command::Run {
        input: bound, plan, ..
    } = parse(pair.run.as_deref().unwrap()).command
    else {
        panic!("expected run")
    };
    assert_eq!(bound.file, input.file);
    assert_eq!(bound.init, input.init);
    assert_eq!(plan.as_deref(), Some(Path::new("query.json")));
    assert_eq!(pair.plan, file.plan);
    tab.source_path = Some("-weird.flv".into());
    let Command::Info { input, .. } = parse(&recipe(replay(tab)).unwrap().command).command else {
        panic!("expected info")
    };
    assert_eq!(input.file.as_deref(), Some(Path::new("./-weird.flv")));
}

#[test]
fn private_unsafe_and_unstable_inputs_are_not_rendered() {
    let mut engine = engine();
    let tab = engine.active_tab_mut();
    tab.live.is_live = true;
    assert!(recipe(replay(tab)).is_err());
    tab.live.is_live = false;
    tab.coverage = Some(FileCoverage {
        task: None,
        total_bytes: 5000,
    });
    assert!(recipe(replay(tab)).is_err());
    tab.coverage = None;
    for invalid in [
        "https://user:PRIVATE@example.test/file",
        "token=PRIVATE.flv",
        "local.mp4?sig=PRIVATE",
        "private\nhelp",
        "private\u{202e}.mp4",
    ] {
        tab.source_path = Some(invalid.into());
        let error = recipe(replay(tab))
            .err()
            .expect("should reject unsafe input");
        assert!(!error.contains("PRIVATE"));
        tab.source_path = Some("clip.m4s".into());
        assert!(
            recipe(Replay {
                init: Some(Path::new(invalid)),
                ..replay(tab)
            })
            .is_err()
        );
    }
    #[cfg(unix)]
    {
        use std::{ffi::OsString, os::unix::ffi::OsStringExt};
        tab.source_path = Some(OsString::from_vec(vec![b'a', 0xff]).into());
        assert!(recipe(replay(tab)).is_err());
    }
    tab.source_path = None;
    tab.filter.filter_input = r#"syntax.some_field == "PRIVATE""#.into();
    tab.apply_filter_input();
    assert!(recipe(replay(tab)).is_err());
}

#[test]
fn decoding_unavailable_replays_the_record_with_an_explicit_note() {
    let mut engine = engine();
    engine.reduce(AppCommand::OpenInView {
        view: AnalysisView::Video,
        anchor: Anchor::Frame(FrameId(3)),
    });
    let (recipe, report) = check(Replay {
        deep: false,
        pixel: Some((0, 0)),
        ..replay(engine.active_tab())
    });
    assert!(recipe.note.unwrap().contains("indexed record only"));
    assert_eq!(report["data"]["rows"][0]["record"], 3);
}

#[cfg(feature = "deep-analysis")]
#[test]
fn audio_sample_and_spectrum_bin_are_distinct_channel_scoped_requests() {
    let mut engine = engine().with_playback(analyzer_decode::playback());
    engine.reduce(AppCommand::OpenInView {
        view: AnalysisView::Audio,
        anchor: Anchor::Frame(FrameId(4)),
    });
    engine.reduce(AppCommand::SetAudioScope(analyzer_app::AudioScope::Frame));
    engine.reduce(AppCommand::SetAudioSample(Some(912)));
    let cursor = analyzer_tui::AudioCursor {
        channel: 1,
        sample: Some(912),
        bin: None,
    };
    let (_, sample) = check(Replay {
        audio: Some(cursor),
        ..replay(engine.active_tab())
    });
    assert_eq!(sample["selection"]["sample"], 912);
    assert_eq!(sample["selection"]["channel"], 1);
    engine.reduce(AppCommand::SetAudioPlot(AudioPlot::Spectrum));
    engine.reduce(AppCommand::SetSpectrumBin(Some(5)));
    let (_, spectrum) = check(Replay {
        audio: Some(analyzer_tui::AudioCursor {
            bin: Some(5),
            ..cursor
        }),
        ..replay(engine.active_tab())
    });
    assert_eq!(spectrum["data"]["rows"][0]["bin"], 5);
    assert_eq!(spectrum["data"]["rows"].as_array().unwrap().len(), 1);
}

#[cfg(feature = "deep-analysis")]
#[test]
fn shorter_audio_frames_do_not_reuse_hidden_samples_or_bins() {
    let mut engine = engine().with_playback(analyzer_decode::playback());
    engine.reduce(AppCommand::OpenInView {
        view: AnalysisView::Audio,
        anchor: Anchor::Frame(FrameId(4)),
    });
    engine.reduce(AppCommand::SetAudioSample(Some(usize::MAX)));
    engine.reduce(AppCommand::SetSpectrumBin(Some(usize::MAX)));
    let current = analyzer_tui::AudioCursor {
        channel: 1,
        sample: None,
        bin: None,
    };
    let (frame, report) = check(Replay {
        audio: Some(current),
        ..replay(engine.active_tab())
    });
    assert!(frame.command.contains("audio frame"));
    assert_eq!(report["selection"]["channel"], 1);
    assert!(report["selection"]["sample"].is_null());
    engine.reduce(AppCommand::SetAudioPlot(AudioPlot::Spectrum));
    let (bins, result) = check(Replay {
        audio: Some(current),
        ..replay(engine.active_tab())
    });
    assert!(!bins.command.contains("--cursor"));
    assert_eq!(result["data"]["rows"][0]["bin"], 0);
    let (waiting, result) = check(replay(engine.active_tab()));
    assert!(waiting.note.unwrap().contains("indexed record only"));
    assert_eq!(result["data"]["rows"][0]["record"], 4);
}

#[cfg(feature = "deep-analysis")]
fn recording(path: &str) -> WorkspaceEngine {
    let file = Path::new(path).to_owned();
    let session = analyzer_live::open_recording(&file).unwrap();
    WorkspaceEngine::new(vec![(path.to_owned(), Some(file), session)])
        .0
        .with_playback(analyzer_decode::playback())
}

#[cfg(feature = "deep-analysis")]
#[test]
fn real_hevc_pixel_survives_both_decoding_paths() {
    let mut engine = recording("../decode/tests/translation.h265");
    engine.reduce(AppCommand::OpenInView {
        view: AnalysisView::Video,
        anchor: Anchor::Frame(FrameId(5)),
    });
    let (_, pixel) = check(Replay {
        pixel: Some((20, 30)),
        ..replay(engine.active_tab())
    });
    assert_eq!(pixel["selection"]["xy"], json!([20, 30]));
    assert_eq!(pixel["selection"]["component"], "y");
    assert_eq!(pixel["data"]["native"]["value"], 179);
    let (_, chroma) = check(Replay {
        pixel: Some((20, 30)),
        component: Component::Cb,
        ..replay(engine.active_tab())
    });
    assert_eq!(chroma["selection"]["component"], "cb");
    assert_eq!(chroma["data"]["preview"]["component_xy"], json!([10, 15]));
}

#[cfg(feature = "deep-analysis")]
#[test]
fn a_hidden_vp9_picture_is_not_the_display_from_the_same_record() {
    let mut engine = recording("../decode/tests/vp9-refs.ivf");
    engine.reduce(AppCommand::SetAnalysisView(AnalysisView::Video));
    let panel =
        analyzer_app::project_presentation(&engine.active_tab().session, FrameId(1)).unwrap();
    let hidden = panel
        .rows
        .iter()
        .filter_map(|row| row.picture.as_ref())
        .find(|p| matches!(p.key.entity, AnalysisEntity::Picture(id) if id.0 == 1))
        .unwrap();
    engine.reduce(AppCommand::SelectAnalysis(hidden.key));
    let (recipe, hidden) = check(replay(engine.active_tab()));
    assert!(recipe.note.unwrap().contains("hidden"));
    assert_eq!(hidden["data"]["rows"][0]["picture"], 1);
    let shown = panel
        .rows
        .iter()
        .filter_map(|row| row.display.as_ref())
        .find(|d| matches!(d.key.entity, AnalysisEntity::Display(id) if id.0 == 1))
        .unwrap();
    engine.reduce(AppCommand::SelectAnalysis(shown.key));
    let (_, shown) = check(replay(engine.active_tab()));
    assert_eq!(shown["selection"]["display"], 1);
    assert_eq!(shown["selection"]["picture"], 2);
}
