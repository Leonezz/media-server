use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use crossterm::event::KeyCode;
use ratatui::{Terminal, backend::TestBackend};

use analyzer_app::{AnalysisView, AppCommand, WorkspaceEngine};
use analyzer_core::{AnalysisSession, ByteSource, EntityAnchor, FrameId, FrameKind, SessionOrigin};
use analyzer_inputs::{Inputs, SessionBuilder, formats, ingest};
use analyzer_playback::{ChannelView, DecodeState, Playback};
use analyzer_runtime::decode::{DecodeKey, DecodeMode, DecodeOutput, DecodeQueue, DecodedPicture};

use super::Video;

fn selected(session: AnalysisSession, id: FrameId) -> WorkspaceEngine {
    let (engine, _) = WorkspaceEngine::new(vec![("test".into(), None, session)]);
    let mut engine = engine.with_playback(analyzer_decode::playback());
    engine.reduce(AppCommand::OpenInView {
        view: AnalysisView::Video,
        anchor: EntityAnchor::Frame(id),
    });
    assert_eq!(engine.active_tab().selection.selected_frame, Some(id));
    engine
}

fn vp8() -> WorkspaceEngine {
    let bytes = include_bytes!("../../../decode/tests/vp8.ivf");
    selected(
        Inputs::from_bytes("sample.ivf", bytes.as_slice().into(), None).unwrap(),
        FrameId(0),
    )
}

fn hevc() -> WorkspaceEngine {
    let bytes = include_bytes!("../../../decode/tests/translation.h265");
    let source = ByteSource::from_bytes("sample.h265", bytes.as_slice().into());
    selected(
        Inputs::from_source(source, formats::HEVC_ANNEX_B).unwrap(),
        FrameId(5),
    )
}

fn decode(engine: &WorkspaceEngine, providers: Playback) -> DecodedPicture {
    let tab = engine.active_tab();
    let mut queue = DecodeQueue::new(providers);
    let key = DecodeKey {
        action: tab.decode_action,
        session_id: tab.id,
        decode_gen: tab.decode_gen,
        frame_id: tab.selection.selected_frame.unwrap(),
        mode: DecodeMode::Video(ChannelView::Rgb),
    };
    queue.enqueue(key, tab.session.clone(), None);
    let done = queue.next_job(tab.id).unwrap().run();
    let Some(DecodeOutput::Video(result)) = queue.finish(done) else {
        panic!("expected video result")
    };
    result.picture
}

fn draw(
    video: &mut Video,
    engine: &WorkspaceEngine,
    picture: Option<&DecodedPicture>,
    detail: bool,
    width: u16,
    height: u16,
) -> String {
    let mut terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    terminal
        .draw(|frame| {
            let area = frame.area();
            if detail {
                video.render_detail(frame, area, engine.active_tab(), picture, true);
            } else {
                video.render_main(frame, area, engine.active_tab(), picture, true);
            }
        })
        .unwrap();
    terminal
        .backend()
        .buffer()
        .content()
        .chunks(width as usize)
        .map(|row| row.iter().map(|c| c.symbol()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn vp8_pixels_match_independent_visible_planes_and_link_to_source_bits() {
    let engine = vp8();
    let picture = decode(&engine, analyzer_decode::playback());
    let tab = engine.active_tab();
    let mut video = Video::default();
    let expected = include_bytes!("../../../decode/tests/vp8.yuv");
    video.locate(tab, Some(&picture), 49, 33).unwrap();
    let text = draw(&mut video, &engine, Some(&picture), true, 55, 25);
    let values = format!(
        "Y {}  Cb {}  Cr {}",
        expected[1699], expected[2124], expected[2549]
    );
    assert!(
        text.contains(&values) && text.contains("Native 8b"),
        "{text}"
    );
    assert!(video.locate(tab, Some(&picture), 50, 33).is_err());
    assert_eq!(video.point(), Some((49, 33)));
    video.key(KeyCode::Char('p'), tab, Some(&picture), false);
    assert!(draw(&mut video, &engine, Some(&picture), true, 55, 25).contains("Cb (24,16)"));
    video.locate(tab, Some(&picture), 0, 0).unwrap();
    let Some(AppCommand::RevealUnitSource(origin)) =
        video.key(KeyCode::Char('s'), tab, Some(&picture), false)
    else {
        panic!("expected a measured syntax position");
    };
    assert_eq!(origin.resolve(&tab.session).unwrap().frame_id, FrameId(0));
}

#[test]
fn preview_is_responsive_and_pending_decode_keeps_a_saved_probe() {
    let mut engine = vp8();
    engine.active_tab_mut().video_focus.probe = Some((9, 10));
    let mut video = Video::default();
    let tab = engine.active_tab();
    video.key(KeyCode::Right, tab, None, false);
    assert_eq!(video.point(), Some((9, 10)));
    let picture = decode(&engine, analyzer_decode::playback());
    let text = draw(&mut video, &engine, Some(&picture), false, 50, 20);
    assert!(text.contains("50×34") && text.contains("(9,10)"), "{text}");
    video.key(KeyCode::Right, tab, Some(&picture), false);
    assert_eq!(video.point(), Some((10, 10)));
    video.key(KeyCode::End, tab, Some(&picture), false);
    assert_eq!(video.point(), Some((49, 10)));
    for (w, h) in [(1, 1), (3, 3), (7, 4), (35, 5)] {
        draw(&mut video, &engine, Some(&picture), false, w, h);
        draw(&mut video, &engine, Some(&picture), true, w, h);
    }
}

#[test]
fn hevc_picture_hash_shows_the_failed_component_and_keeps_the_picture() {
    let mut data =
        include_bytes!("../../../../codec/hevc/tests/fixtures/layered-spatial.h265").to_vec();
    let hash = data
        .windows(5)
        .position(|n| n == [0x50, 1, 132, 49, 0])
        .unwrap();
    data[hash + 5 + 16] ^= 1;
    let source = ByteSource::from_bytes("hash.h265", data.into());
    let engine = selected(
        Inputs::from_source(source, formats::HEVC_ANNEX_B).unwrap(),
        FrameId(3),
    );
    let picture = decode(&engine, analyzer_decode::playback());
    let mut video = Video::default();
    let text = draw(&mut video, &engine, Some(&picture), false, 80, 20);
    assert!(
        text.lines()
            .any(|l| l.contains("MD5") && l.contains("Cb") && !l.contains("Cr")),
        "{text}"
    );
    assert!(text.contains("64×48"), "{text}");
    video
        .locate(engine.active_tab(), Some(&picture), 1, 2)
        .unwrap();
    draw(&mut video, &engine, Some(&picture), false, 8, 4);
}

#[test]
fn hevc_keeps_the_unused_slot_and_follows_the_verified_second_slot() {
    let mut engine = hevc();
    let picture = decode(&engine, analyzer_decode::playback());
    let mut video = Video::default();
    let text = draw(&mut video, &engine, Some(&picture), true, 54, 22);
    assert!(text.contains("L0[0] #4  no  0/4096"), "{text}");
    assert!(text.contains("L0[1] #3  used  4096/4096"), "{text}");
    let select = video
        .key(KeyCode::Enter, engine.active_tab(), Some(&picture), true)
        .unwrap();
    assert!(matches!(select, AppCommand::SetVideoComparison(Some(_))));
    engine.reduce(select);
    let follow = video
        .key(KeyCode::Enter, engine.active_tab(), Some(&picture), true)
        .unwrap();
    assert!(matches!(
        follow,
        AppCommand::FollowReference { sample: None, .. }
    ));
    engine.reduce(follow);
    assert_eq!(
        engine.active_tab().selection.selected_frame,
        Some(FrameId(3))
    );
}

#[test]
fn unverified_and_best_effort_surfaces_do_not_report_zero_usage() {
    let engine = hevc();
    let mut video = Video::default();
    let no_decoder = decode(&engine, Playback::default());
    let text = draw(&mut video, &engine, Some(&no_decoder), false, 54, 14);
    assert!(text.contains("Cannot decode"), "{text}");
    let text = draw(&mut video, &engine, Some(&no_decoder), true, 54, 20);
    assert!(text.contains("L0[0] #4  ?  ?"), "{text}");
    let mut picture = decode(&engine, analyzer_decode::playback());
    let DecodeState::Undecodable { missing_prereq, .. } = &*no_decoder.state else {
        panic!("expected missing provider")
    };
    picture.state = Arc::new(DecodeState::CorruptedBestEffort {
        frame: picture.state.frame().unwrap().clone(),
        reason: missing_prereq.clone(),
    });
    let text = draw(&mut video, &engine, Some(&picture), true, 54, 20);
    assert!(
        text.contains("Damaged") && text.contains("L0[1] #3  ?  ?"),
        "{text}"
    );
    assert!(!text.contains("4096"), "{text}");
}

fn collect(video: &mut Video, engine: &WorkspaceEngine) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while video.busy() {
        video.poll(Some(engine.active_tab())).unwrap();
        assert!(Instant::now() < deadline, "pixel replay did not finish");
        std::thread::sleep(Duration::from_millis(1));
    }
}

#[test]
fn preview_reads_native_alpha_at_the_final_field_row_without_replay() {
    let bytes = include_bytes!("../../../decode/tests/prores-alpha.mkv");
    let engine = selected(
        Inputs::from_bytes("alpha.mkv", bytes.as_slice().into(), None).unwrap(),
        FrameId(1),
    );
    let picture = decode(&engine, analyzer_decode::playback());
    let mut video = Video::default();
    video
        .locate(engine.active_tab(), Some(&picture), 14, 16)
        .unwrap();
    let text = draw(&mut video, &engine, Some(&picture), true, 74, 25);
    assert!(text.contains("A 127 (8b)"), "{text}");
    assert!(!video.busy());
}

#[test]
fn prores_alpha_rows_link_to_the_difference_and_run_length() {
    let bytes = include_bytes!("../../../decode/tests/prores-alpha.mkv");
    let engine = selected(
        Inputs::from_bytes("alpha.mkv", bytes.as_slice().into(), None).unwrap(),
        FrameId(0),
    );
    let tab = engine.active_tab();
    let picture = decode(&engine, analyzer_decode::playback());
    let mut video = Video::default();
    video.locate(tab, Some(&picture), 0, 1).unwrap();
    let text = draw(&mut video, &engine, Some(&picture), true, 74, 25);
    assert!(text.contains("A 32797 (16b)"), "{text}");
    video.key(KeyCode::Char('r'), tab, Some(&picture), false);
    collect(&mut video, &engine);
    let text = draw(&mut video, &engine, Some(&picture), true, 74, 25);
    for label in [
        "Alpha 16b · 32797",
        "index 1 · length 241",
        "Base 32800 · signed -3",
    ] {
        assert!(text.contains(label), "{text}");
    }
    let mut links = Vec::new();
    for _ in 0..8 {
        if let Some(AppCommand::RevealUnitSource(origin)) =
            video.key(KeyCode::Enter, tab, Some(&picture), true)
        {
            assert_eq!(origin.resolve(&tab.session).unwrap().frame_id, FrameId(0));
            links.push(origin.bits);
        }
        video.key(KeyCode::Down, tab, Some(&picture), true);
    }
    assert_eq!(links, [439..445, 451..462]);
    video.locate(tab, Some(&picture), 1, 0).unwrap();
    assert!(video.replay.origin().is_none());
}

#[test]
fn explicit_avc_replay_restores_the_requested_sample_and_coded_origin() {
    let bytes = include_bytes!("../../../decode/tests/avc_cabac.h264");
    let source = ByteSource::from_bytes("test.h264", bytes.as_slice().into());
    let session = Inputs::from_source(source, formats::AVC_ANNEX_B).unwrap();
    let id = session
        .frames
        .iter()
        .find(|f| f.kind == FrameKind::VideoKey)
        .unwrap()
        .id;
    let engine = selected(session, id);
    let tab = engine.active_tab();
    let picture = decode(&engine, analyzer_decode::playback());
    let mut video = Video::default();
    video.locate(tab, Some(&picture), 16, 8).unwrap();
    draw(&mut video, &engine, Some(&picture), true, 52, 19);
    assert!(!video.busy());
    video.key(KeyCode::Char('r'), tab, Some(&picture), false);
    assert!(video.busy());
    collect(&mut video, &engine);
    let text = draw(&mut video, &engine, Some(&picture), true, 52, 19);
    assert!(
        text.contains("Y (16,8)") && text.contains("Output 16"),
        "{text}"
    );
    let Some(AppCommand::RevealUnitSource(origin)) =
        video.key(KeyCode::Char('s'), tab, Some(&picture), true)
    else {
        panic!("expected a source link after replay");
    };
    assert_eq!(origin.resolve(&tab.session).unwrap().frame_id, id);
    video.key(KeyCode::Char('r'), tab, Some(&picture), true);
    assert!(!video.replay.visible());
    video.key(KeyCode::Char('r'), tab, Some(&picture), true);
    assert!(video.replay.visible() && !video.busy());
}

#[test]
fn hevc_chroma_replay_links_the_measured_reference_and_discards_a_cancelled_lock() {
    let mut engine = hevc();
    engine.reduce(AppCommand::SelectAnchor(EntityAnchor::Frame(FrameId(4))));
    let tab = engine.active_tab();
    let picture = decode(&engine, analyzer_decode::playback());
    let mut video = Video::default();
    video.locate(tab, Some(&picture), 32, 32).unwrap();
    video.key(KeyCode::Char('r'), tab, Some(&picture), true);
    video.poll(Some(tab)).unwrap();
    // The old thread may have finished, but its result has not been delivered.
    video.key(KeyCode::Char('p'), tab, Some(&picture), true);
    assert!(!video.replay.visible());
    video.key(KeyCode::Char('r'), tab, Some(&picture), true);
    collect(&mut video, &engine);
    let text = draw(&mut video, &engine, Some(&picture), true, 60, 30);
    assert!(
        text.contains("Cb (16,16)") && text.contains("Output "),
        "{text}"
    );
    assert!(text.contains("↗ #3 · L0[0]"), "{text}");
    let command = (0..24)
        .find_map(|_| {
            let cmd = video.key(KeyCode::Enter, tab, Some(&picture), true);
            if cmd.is_none() {
                video.key(KeyCode::Down, tab, Some(&picture), true);
            }
            cmd
        })
        .unwrap();
    engine.reduce(command);
    assert!(matches!(
        video.key(KeyCode::Enter, engine.active_tab(), Some(&picture), true),
        Some(AppCommand::FollowReference {
            from: FrameId(4),
            ..
        })
    ));
}

#[test]
fn repeated_request_cancels_and_leaving_video_or_changing_point_retires_old_work() {
    let engine = vp8();
    let picture = decode(&engine, analyzer_decode::playback());
    let tab = engine.active_tab();
    let mut video = Video::default();
    let request = |v: &mut Video| {
        v.key(KeyCode::Char('r'), tab, Some(&picture), true);
    };
    request(&mut video);
    request(&mut video);
    assert!(!video.busy());
    request(&mut video);
    video.poll(Some(tab)).unwrap();
    video.key(KeyCode::Right, tab, Some(&picture), false);
    collect(&mut video, &engine);
    assert!(!video.replay.visible() && video.replay.origin().is_none());
    request(&mut video);
    video.poll(Some(tab)).unwrap();
    video.poll(None).unwrap();
    video.close().unwrap();
    assert!(!video.busy() && !video.replay.visible());
}

#[test]
fn replay_accepts_a_proven_append_and_invalidates_on_repair_or_new_source() {
    let bytes = include_bytes!("../../../decode/tests/open_gop.h265");
    let source = ByteSource::from_bytes("live.h265", bytes.as_slice().into());
    let mut draft = ingest::annexb::ingest_annexb(&source, true).unwrap();
    let mut builder = SessionBuilder::new(formats::HEVC_ANNEX_B, SessionOrigin::LiveTransport);
    let initial = builder
        .snapshot_appended(source.clone(), &mut draft)
        .unwrap();
    let mut engine = selected(initial, FrameId(4));
    let picture = decode(&engine, analyzer_decode::playback());
    let mut video = Video::default();
    video.key(
        KeyCode::Char('r'),
        engine.active_tab(),
        Some(&picture),
        false,
    );
    video.poll(Some(engine.active_tab())).unwrap();
    let next = builder
        .snapshot_appended(source.clone(), &mut draft)
        .unwrap();
    assert!(next.extends_revision(engine.active_tab().session.revision));
    engine.active_tab_mut().session = Arc::new(next);
    collect(&mut video, &engine);
    assert!(video.replay.visible());
    builder.reset_diagnostics();
    draft.frames[3].is_corrupted = true;
    let repair = builder.snapshot_appended(source, &mut draft).unwrap();
    engine.active_tab_mut().session = Arc::new(repair);
    video.poll(Some(engine.active_tab())).unwrap();
    assert!(!video.replay.visible());

    let first = hevc();
    let picture = decode(&first, analyzer_decode::playback());
    video.key(
        KeyCode::Char('r'),
        first.active_tab(),
        Some(&picture),
        false,
    );
    video.poll(Some(first.active_tab())).unwrap();
    let other = hevc();
    assert_eq!(first.active_tab().decode_gen, other.active_tab().decode_gen);
    assert_ne!(
        first.active_tab().session.source_id,
        other.active_tab().session.source_id
    );
    collect(&mut video, &other);
    assert!(!video.replay.visible() && video.replay.origin().is_none());
}

#[test]
fn independent_colour_plane_switches_the_visible_block_and_slice_before_replay() {
    use analyzer_playback::reconstruction::Component;
    let bytes = include_bytes!("../../../../codec/h264/tests/fixtures/separate-rows.264");
    let input = Inputs::from_bytes("planes.h264", bytes.as_slice().into(), None).unwrap();
    let id = FrameId(4);
    let engine = selected(input, id);
    let tab = engine.active_tab();
    let picture = decode(&engine, analyzer_decode::playback());
    let maps = picture.state.frame().unwrap().blocks.as_ref().unwrap();
    let mut video = Video::default();
    video.locate(tab, Some(&picture), 24, 37).unwrap();
    let mut units = Vec::new();
    for component in Component::ALL {
        assert_eq!(video.inspect(tab, Some(&picture)), Some(id));
        assert_eq!(video.component(), component);
        let unit = video.probe.unit(tab, id).unwrap();
        assert!(!units.contains(&unit));
        units.push(unit);
        let block = maps.for_component(component).at(24, 37).unwrap();
        assert_eq!(video.probe.cell.unwrap().slice_index, block.slice_index);
        assert_eq!(
            unit,
            tab.session.picture_references(id).unwrap().slices[block.slice_index].sub_unit_id
        );
        assert!(
            video
                .probe
                .lines
                .iter()
                .any(|line| line.to_string().ends_with(&format!("QP {}", block.qp_y)))
        );
        video.key(KeyCode::Char('p'), tab, Some(&picture), true);
    }
}

#[test]
fn av1_chroma_source_link_agrees_before_and_after_replay() {
    let bytes = include_bytes!("../../../decode/tests/av1-ref.ivf");
    let session = Inputs::from_bytes("test.ivf", bytes.as_slice().into(), None).unwrap();
    let engine = selected(session, FrameId(2));
    let tab = engine.active_tab();
    let picture = decode(&engine, analyzer_decode::playback());
    let mut video = Video::default();
    video.locate(tab, Some(&picture), 48, 32).unwrap();
    video.key(KeyCode::Char('p'), tab, Some(&picture), true);
    for replay in [false, true] {
        if replay {
            video.key(KeyCode::Char('r'), tab, Some(&picture), true);
            collect(&mut video, &engine);
        }
        let Some(AppCommand::RevealUnitSource(origin)) =
            video.key(KeyCode::Char('s'), tab, Some(&picture), true)
        else {
            panic!("missing chroma origin");
        };
        assert_eq!(origin.bits, 351..364);
    }
}

#[test]
fn region_replay_changes_depth_only_when_requested_and_shows_hidden_inputs() {
    let bytes = include_bytes!("../../../decode/tests/vp9-refs.ivf");
    let session = Inputs::from_bytes("test.ivf", bytes.as_slice().into(), None).unwrap();
    let engine = selected(session, FrameId(1));
    let tab = engine.active_tab();
    let picture = decode(&engine, analyzer_decode::playback());
    let mut video = Video::default();
    video.locate(tab, Some(&picture), 80, 64).unwrap();
    video.key(KeyCode::Char('r'), tab, Some(&picture), true);
    collect(&mut video, &engine);
    let direct = draw(&mut video, &engine, Some(&picture), true, 90, 20);
    assert!(direct.contains("Trace depth 0"), "{direct}");
    video.key(KeyCode::Char('d'), tab, Some(&picture), true);
    collect(&mut video, &engine);
    let trace = draw(&mut video, &engine, Some(&picture), true, 90, 20);
    assert!(
        trace.contains("Trace depth 1") && trace.contains("P1 · 3 · Y (80,66) = 106"),
        "{trace}"
    );
}
