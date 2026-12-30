//! Movie-time selection must preserve physical samples without presenting
//! decoder pre-roll or trailing samples outside the edit.
use super::*;
use analyzer_inputs::{
    FrameId, FrameKind, Inputs, Movie, Mp4VideoEdit, Mp4VideoProjection,
    demo::{
        build_av2_mp4_with_aac_edits, build_edited_av2_mp4, build_edited_av2_mp4_with_aac,
        build_vfr_av2_mp4, build_vfr_av2_mp4_with_aac,
    },
};

fn source(dir: &tempfile::TempDir, edits: &[(u64, i64)]) -> String {
    let path = dir.path().join("edited.mp4");
    std::fs::write(&path, build_edited_av2_mp4(edits, false)).unwrap();
    path.to_str().unwrap().to_owned()
}

fn displays(path: &str) -> Vec<(u32, i64)> {
    let query = report(&["query", "displays", path]);
    query["data"]["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            (
                row["record"].as_u64().unwrap() as u32,
                row["pts_us"].as_i64().unwrap(),
            )
        })
        .collect()
}

fn samples(path: &str) -> Vec<(FrameId, u64, Option<Mp4VideoEdit>)> {
    let session = Inputs::open_file(path).unwrap();
    session
        .frames
        .iter()
        .filter(|f| f.kind != FrameKind::Audio)
        .filter_map(|f| {
            let record = session.mp4_record(f.id)?;
            Some((
                f.id,
                record.clock()?.dts,
                session
                    .mp4_video_projection(f.id)
                    .map(Mp4VideoProjection::sample),
            ))
        })
        .collect()
}

fn copy_movie(dir: &tempfile::TempDir, name: &str, path: &str, selection: &[&str]) -> String {
    let output = dir.path().join(name);
    let out = output.to_str().unwrap();
    report(&[&["extract", path][..], selection, &["-o", out]].concat());
    out.to_owned()
}

fn inspect_edit(path: &str, id: FrameId, expected: &str) {
    let text = probe(&["inspect", path, "--record", &id.0.to_string()], 0);
    assert!(
        text.contains("Decoder transport · DTS") && text.contains(expected),
        "{text}"
    );
}

#[test]
fn mp4_visual_groups_follow_the_display_instruction_not_the_releasing_record() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("grouped.mp4");
    std::fs::write(&file, analyzer_inputs::demo::build_grouped_av2_mp4()).unwrap();
    let path = file.to_str().unwrap();
    let records = samples(path);
    let origin = records[1].0.0;
    let trigger = records[2].0.0;
    let expected = serde_json::json!({
        "record":origin,
        "pasr":{"fragment_local":false,"index":1,"h_spacing":4,"v_spacing":3},
        "casg":{"fragment_local":false,"index":1,"width":[120,1],"height":[92,1],
             "horizontal_offset":[-1,2],"vertical_offset":[2,4]}
    });
    for kind in ["records", "pictures"] {
        let query = report(&["query", kind, path]);
        let rows = query["data"]["rows"].as_array().unwrap();
        let grouped: Vec<_> = rows
            .iter()
            .filter(|r| r.get("mp4_visual_groups").is_some())
            .collect();
        assert_eq!(grouped.len(), 1, "{query}");
        assert_eq!(grouped[0]["record"], origin);
        assert_eq!(grouped[0]["mp4_visual_groups"], expected);
    }
    let query = report(&["query", "displays", path]);
    let rows = query["data"]["rows"].as_array().unwrap();
    let delayed = rows.iter().find(|d| d["origin_record"] == origin).unwrap();
    assert_eq!(delayed["record"], trigger);
    assert_eq!(delayed["mp4_visual_groups"], expected);
    assert!(
        rows.iter()
            .filter(|d| d["origin_record"] != origin)
            .all(|d| d.get("mp4_visual_groups").is_none())
    );
    for (selector, id) in [
        ("--record", origin.to_string()),
        ("--picture", delayed["picture"].to_string()),
        ("--display", delayed["display"].to_string()),
    ] {
        let args = ["inspect", path, selector, &id];
        assert_eq!(report(&args)["selection"]["mp4_visual_groups"], expected);
        let text = probe(&args, 0);
        assert!(
            text.contains("MP4 visual groups") && text.contains("horizontal_offset"),
            "{text}"
        );
    }
    #[cfg(feature = "deep-analysis")]
    for (selector, id) in [
        ("--record", trigger.to_string()),
        ("--picture", delayed["picture"].to_string()),
        ("--display", delayed["display"].to_string()),
    ] {
        let pixel = report(&["video", "pixel", path, selector, &id, "--xy", "0,0"]);
        assert_eq!(pixel["selection"]["mp4_visual_groups"], expected);
    }
    let released = report(&["inspect", path, "--record", &trigger.to_string()]);
    assert!(released["selection"].get("mp4_visual_groups").is_none());
}

#[test]
fn mp4_edit_excludes_the_tail_from_display_queries_and_both_extract_targets() {
    let dir = tempfile::tempdir().unwrap();
    let path = source(&dir, &[(40, 0)]);
    let records = samples(&path);
    assert_eq!(records.len(), 3);
    assert_eq!(records[2].1, 80);
    assert_eq!(records[2].2, Some(Mp4VideoEdit::Excluded));
    assert_eq!(displays(&path), [(records[0].0.0, 0)]);
    assert_eq!(
        report(&["query", "pictures", &path])["data"]["rows"]
            .as_array()
            .unwrap()
            .len(),
        3
    );
    refuses_copy(
        &dir,
        &path,
        &[
            "--records",
            &format!("{}..{}", records[2].0.0, records[2].0.0 + 1),
        ],
        records[2].0,
        "excludes the sample",
    );
    let output = dir.path().join("tail.mp4");
    for target in [&[][..], &["--av2-annex-b"]] {
        let args = [
            "extract",
            &path,
            "--clock",
            "pts",
            "--from",
            "80ms",
            "--to",
            "120ms",
            "-o",
            output.to_str().unwrap(),
        ];
        probe(&[&args[..], target].concat(), 4);
        assert!(!output.exists());
    }
}

#[test]
fn mp4_edit_selects_the_second_physical_key_at_movie_zero() {
    let dir = tempfile::tempdir().unwrap();
    let path = source(&dir, &[(80, 40)]);
    let records = samples(&path);
    assert_eq!(records.len(), 3);
    assert_eq!(records[0].2, Some(Mp4VideoEdit::Excluded));
    assert_eq!(records[1].1, 40);
    assert_eq!(
        displays(&path),
        [(records[1].0.0, 0), (records[2].0.0, 40_000)]
    );
    let s = Inputs::open_file(&path).unwrap();
    assert!(s.frame_time(records[0].0).is_none());
    inspect_edit(
        &path,
        records[0].0,
        "Movie edit · excluded from presentation",
    );
    let start = records[1].0;
    assert!(matches!(
        s.mp4_video_projection(start),
        Some(Mp4VideoProjection::EditList(_))
    ));
    inspect_edit(
        &path,
        start,
        "Movie edit · visible · PTS 0 ns · end 40000000 ns (exclusive)",
    );
    assert_eq!(s.frame_time(start).unwrap().checked_micros(), Some(0));
    assert_eq!(
        s.mp4_video_projection(start)
            .unwrap()
            .sample()
            .offset_ns(s.mp4_record(start).unwrap().pts_ns),
        Some(-40_000_000)
    );
    let output = dir.path().join("visible.mp4");
    let out = output.to_str().unwrap();
    let clip = report(&[
        "extract", &path, "--clock", "pts", "--from", "0ms", "--to", "40ms", "-o", out,
    ]);
    assert_eq!(clip["data"]["matched_timed_records"], 1);
    assert_eq!(clip["data"]["first_picture"], start.0);
    assert_eq!(samples(out).len(), 1);
    assert_eq!(displays(out)[0].1, 0);
}

#[test]
fn mp4_edit_intersects_both_sides_of_an_edit_after_empty_time() {
    let dir = tempfile::tempdir().unwrap();
    let path = source(&dir, &[(15, -1), (50, 20)]);
    let records = samples(&path);
    assert_eq!(records.len(), 3);
    assert_eq!(
        displays(&path),
        [(records[0].0.0, 15_000), (records[1].0.0, 35_000)]
    );
    for (record, start_ns, end_ns) in [(0, 15_000_000, 35_000_000), (1, 35_000_000, 65_000_000)] {
        let visible = Mp4VideoEdit::Visible {
            start_ns,
            end_ns: Some(end_ns),
            trimmed: true,
        };
        assert_eq!(records[record].2, Some(visible));
        assert_eq!(visible.offset_ns(0), None);
    }
    assert_eq!(records[2].2, Some(Mp4VideoEdit::Excluded));
    inspect_edit(
        &path,
        records[0].0,
        "Movie edit · trimmed · PTS 15000000 ns · end 35000000 ns (exclusive)",
    );
    let timing = report(&[
        "query", "timing", &path, "--clock", "pts", "--from", "15ms", "--to", "65ms",
    ]);
    let rows = timing["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["duration_ms"], 20);
    assert_eq!(rows[1]["duration_ms"], 30);
    // A stream without timestamps cannot preserve a partial picture. An
    // MP4 can explicitly carry either cut, or both, rebased to movie zero.
    for (n, from, to, duration) in [
        (0, "15ms", "35ms", 20_000_000),
        (1, "35ms", "65ms", 30_000_000),
    ] {
        let selection = ["--clock", "pts", "--from", from, "--to", to];
        refuses_target(
            &dir,
            &path,
            &selection,
            records[n].0,
            "trims the sample",
            &["--av2-annex-b"],
        );
        let out = copy_movie(&dir, &format!("cut{n}.mp4"), &path, &selection);
        let copied = samples(&out);
        assert_eq!(copied.len(), 1);
        assert_eq!(
            copied[0].2,
            Some(Mp4VideoEdit::Visible {
                start_ns: 0,
                end_ns: Some(duration),
                trimmed: true
            })
        );
        assert_eq!(displays(&out), [(copied[0].0.0, 0)]);
    }
    let out = copy_movie(
        &dir,
        "middle.mp4",
        &path,
        &["--clock", "pts", "--from", "15ms", "--to", "65ms"],
    );
    let copied = samples(&out);
    assert_eq!(copied.len(), 2);
    assert_eq!(
        displays(&out),
        [(copied[0].0.0, 0), (copied[1].0.0, 20_000)]
    );
    for (n, start_ns, end) in [(0, 0, 20_000_000), (1, 20_000_000, 50_000_000)] {
        assert_eq!(
            copied[n].2,
            Some(Mp4VideoEdit::Visible {
                start_ns,
                end_ns: Some(end),
                trimmed: true
            })
        );
    }
}

#[test]
fn mp4_edit_rejects_multiple_cuts_without_dropping_samples_or_inventing_times() {
    let dir = tempfile::tempdir().unwrap();
    let path = source(&dir, &[(40, 80), (40, 0)]);
    let records = samples(&path);
    assert_eq!(records.len(), 3);
    assert!(
        records
            .iter()
            .all(|r| matches!(r.2, Some(Mp4VideoEdit::Unsupported(_))))
    );
    assert!(displays(&path).is_empty());
    inspect_edit(
        &path,
        records[0].0,
        "Movie edit · unsupported · multiple media edits are not supported",
    );
    refuses_copy(
        &dir,
        &path,
        &[
            "--records",
            &format!("{}..{}", records[0].0.0, records[0].0.0 + 1),
        ],
        records[0].0,
        "multiple media edits are not supported",
    );
    let issues = report(&["query", "issues", &path]);
    assert!(
        issues["data"]["rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|issue| issue["code"] == "MP4_UNSUPPORTED_VIDEO_EDIT")
    );
}

fn refuses_copy(
    dir: &tempfile::TempDir,
    path: &str,
    selection: &[&str],
    id: FrameId,
    reason: &str,
) {
    for target in [&[][..], &["--av2-annex-b"]] {
        refuses_target(dir, path, selection, id, reason, target);
    }
}

fn refuses_target(
    dir: &tempfile::TempDir,
    path: &str,
    selection: &[&str],
    id: FrameId,
    reason: &str,
    target: &[&str],
) {
    let output = dir.path().join("refused.mp4");
    let result = Command::new(env!("CARGO_BIN_EXE_yams-probe"))
        .args(["extract", path])
        .args(selection)
        .args(target)
        .arg("-o")
        .arg(&output)
        .output()
        .unwrap();
    let stderr = String::from_utf8(result.stderr).unwrap();
    assert_eq!(
        result.status.code(),
        Some(2),
        "{selection:?} {target:?} {stderr}"
    );
    assert!(
        stderr.contains(&format!("MP4 video edit at sample #{}", id.0)) && stderr.contains(reason),
        "{stderr}"
    );
    assert!(!output.exists());
}

#[test]
fn mp4_edit_keeps_reordered_preroll_in_a_movie_and_rejects_it_in_annex_b() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("gop.mp4");
    let path = file.to_str().unwrap();
    std::fs::write(&file, build_edited_av2_mp4(&[(80, 40)], true)).unwrap();
    let selection = ["--clock", "pts", "--from", "0ms", "--to", "80ms"];
    check_reordered_preroll(path);
    refuses_target(
        &dir,
        path,
        &selection,
        samples(path)[0].0,
        "excludes the sample",
        &["--av2-annex-b"],
    );
    let out = copy_movie(&dir, "gop-out.mp4", path, &selection);
    check_reordered_preroll(&out);
    let payloads = |path: &str| {
        let session = Inputs::open_file(path).unwrap();
        session
            .frames
            .iter()
            .filter(|f| matches!(f.kind, FrameKind::VideoKey | FrameKind::VideoDelta))
            .map(|frame| {
                session
                    .source
                    .slice_bytes(frame.payload_range.clone())
                    .unwrap()
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(payloads(path), payloads(&out));
}

#[test]
fn a_later_output_trigger_extends_only_the_pts_selection() {
    use analyzer_inputs::demo::{Av2SampleEntryKind, build_av2_mp4};
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("deferred.mp4");
    let path = file.to_str().unwrap();
    std::fs::write(&file, build_av2_mp4(Av2SampleEntryKind::Au02, false)).unwrap();
    let records = samples(path);
    let session = Inputs::open_file(path).unwrap();
    assert_eq!(session.picture_continuation(records[1].0), None);
    assert_eq!(session.presentation_end_record(records[1].0), records[2].0);
    assert_eq!(session.presentation_end_record(records[0].0), records[0].0);
    for (clock, from, to, last) in [("pts", "80ms", "120ms", 2), ("dts", "40ms", "80ms", 1)] {
        let clip = report(&[
            "extract",
            path,
            "--clock",
            clock,
            "--from",
            from,
            "--to",
            to,
            "--dry-run",
        ]);
        assert_eq!(clip["data"]["matched_timed_records"], 1);
        assert_eq!(
            clip["data"]["output"]["tracks"][0]["last_record"],
            records[last].0.0
        );
        assert_eq!(clip["data"]["output"]["records"], last + 1);
    }
}

fn check_reordered_preroll(path: &str) {
    let records = samples(path);
    assert_eq!(records.len(), 3);
    assert_eq!(records[0].2, Some(Mp4VideoEdit::Excluded));
    // Both displays are emitted by the third physical sample. The second
    // occurrence uses the second sample's time and picture.
    let query = report(&["query", "displays", path]);
    let events = query["data"]["rows"].as_array().unwrap();
    assert_eq!(events.len(), 2);
    for (row, origin, pts) in [(&events[0], 2, 0), (&events[1], 1, 40_000)] {
        assert_eq!(row["record"], records[2].0.0);
        assert_eq!(row["origin_record"], records[origin].0.0);
        assert_eq!(row["pts_us"], pts);
    }
    #[cfg(feature = "deep-analysis")]
    for (id, y) in [("0", 44), ("1", 72)] {
        let frame = report(&["video", "pixel", path, "--display", id, "--xy", "0,0"]);
        assert_eq!(frame["data"]["samples"]["y"], y);
    }
}

fn check_excluded_trigger(path: &str, trigger: FrameId, display: &serde_json::Value) {
    let id = trigger.0.to_string();
    let caps = report(&["capabilities", path, "--record", &id]);
    let row = &caps["data"]["record"];
    assert_eq!(row["displays"], 1);
    let preview = &row["preview"];
    assert_eq!(preview["status"], "not_applicable");
    assert!(
        preview["display"].is_null() && preview["picture"].is_null() && preview["pts_us"].is_null()
    );
    assert!(preview.get("origin_record").is_none());
    #[cfg(feature = "deep-analysis")]
    {
        let event = display["display"].to_string();
        assert!(
            probe(
                &["video", "refs", path, "--record", &id, "--mode", "used"],
                4
            )
            .is_empty()
        );
        assert!(probe(&["video", "pixel", path, "--record", &id, "--xy", "0,0"], 4).is_empty());
        let refs = report(&["video", "refs", path, "--display", &event, "--mode", "used"]);
        assert_eq!(refs["selection"]["origin_record"], display["origin_record"]);
    }
    assert_eq!(display["record"], trigger.0);
}

#[test]
fn mp4_edit_keeps_a_visible_delayed_output_even_when_its_trigger_is_excluded() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("delayed.mp4");
    let path = file.to_str().unwrap();
    std::fs::write(&file, build_edited_av2_mp4(&[(40, 80)], true)).unwrap();
    let records = samples(path);
    assert_eq!(records[2].2, Some(Mp4VideoEdit::Excluded));
    assert_eq!(displays(path), [(records[2].0.0, 0)]);
    let query = report(&[
        "query", "displays", path, "--from", "0ms", "--to", "40ms", "--clock", "pts",
    ]);
    assert_eq!(query["data"]["rows"][0]["origin_record"], records[1].0.0);
    check_excluded_trigger(path, records[2].0, &query["data"]["rows"][0]);
    let out = copy_movie(
        &dir,
        "delayed-out.mp4",
        path,
        &["--clock", "pts", "--from", "0ms", "--to", "40ms"],
    );
    let copied = samples(&out);
    assert_eq!(copied.len(), 3);
    for n in [0, 2] {
        assert_eq!(copied[n].2, Some(Mp4VideoEdit::Excluded));
    }
    assert_eq!(displays(&out), [(copied[2].0.0, 0)]);
    let query = report(&["query", "displays", &out]);
    assert_eq!(query["data"]["rows"][0]["origin_record"], copied[1].0.0);
}

#[test]
#[cfg(feature = "deep-analysis")]
fn mp4_doctor_checks_the_record_even_when_it_releases_a_different_last_display() {
    use analyzer_inputs::demo::edited_pair::pair_with_aspect_mismatch;

    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("paired.mp4");
    let path = file.to_str().unwrap();
    for delayed in [false, true] {
        std::fs::write(&file, pair_with_aspect_mismatch(delayed)).unwrap();
        // Record 7 directly reconstructs picture 4, then releases record 5.
        // Exactly one of the two samples has an incompatible opacity plane.
        let doctor = report(&["doctor", path, "--decode", "--record", "7"]);
        let coverage = &doctor["coverage"]["decode"];
        assert_eq!(coverage["selected"], 1);
        assert_eq!(coverage["failed"], 0, "{coverage}");
        assert_eq!(coverage["checked"], u8::from(delayed));
        assert_eq!(coverage["unavailable"], u8::from(!delayed));
        if !delayed {
            assert_eq!(
                coverage["exceptions"][0]["reason"],
                "unsupported_configuration"
            );
        }
        for (flag, id, available, alpha) in [
            ("--record", "7", !delayed, 170),
            ("--picture", "4", delayed, 85),
        ] {
            let args = ["video", "pixel", path, flag, id, "--xy", "0,0"];
            if available {
                assert_eq!(report(&args)["data"]["samples"]["alpha"]["value"], alpha);
            } else {
                assert!(probe(&args, 4).is_empty());
            }
        }
    }
}

#[test]
#[cfg(feature = "deep-analysis")]
fn mp4_an_excluded_record_only_releases_the_visible_pair_by_explicit_display() {
    use analyzer_inputs::demo::edited_pair::edited_pair;

    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("edit.mp4");
    let path = file.to_str().unwrap();
    std::fs::write(&file, edited_pair([(40, 7200); 2], 10_800)).unwrap();
    let query = report(&["query", "displays", path]);
    let colour = query["data"]["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["track"] == 0)
        .unwrap();
    assert_eq!(colour["record"], 7);
    assert_eq!(colour["origin_record"], 5);
    assert_eq!(colour["pts_us"], 0);
    let pixel = report(&[
        "video",
        "pixel",
        path,
        "--display",
        &colour["display"].to_string(),
        "--xy",
        "0,0",
    ]);
    assert_eq!(pixel["data"]["samples"]["alpha"]["value"], 170);
    check_excluded_trigger(path, FrameId(7), colour);
}

#[test]
fn mp4_edit_rebases_the_audible_head_and_visible_interval_together() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("audio.mp4");
    let path = file.to_str().unwrap();
    std::fs::write(
        &file,
        build_edited_av2_mp4_with_aac(&[(15, -1), (50, 20)], false),
    )
    .unwrap();
    let check = |input: &str| {
        let session = Inputs::open_file(input).unwrap();
        let audio = session
            .frames
            .iter()
            .filter(|f| f.kind == FrameKind::Audio)
            .map(|f| session.mp4_record(f.id).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(audio.len(), 3);
        assert_eq!(audio[0].edited_ns, Some((-10_000_000, -10_000_000)));
        for (packet, window) in audio.iter().zip([480..1024, 0..1024, 0..1024]) {
            assert_eq!(packet.audible_samples.as_ref(), Some(&window));
        }
        let video = samples(input);
        assert_eq!(video.len(), 3);
        assert_eq!(video[2].2, Some(Mp4VideoEdit::Excluded));
        assert_eq!(
            displays(input),
            [(video[0].0.0, 15_000), (video[1].0.0, 35_000)]
        );
        for (n, start_ns, end) in [(0, 15_000_000, 35_000_000), (1, 35_000_000, 65_000_000)] {
            assert_eq!(
                video[n].2,
                Some(Mp4VideoEdit::Visible {
                    start_ns,
                    end_ns: Some(end),
                    trimmed: true
                })
            );
        }
        session.frames.len()
    };
    let count = check(path);
    let out = copy_movie(
        &dir,
        "audio-out.mp4",
        path,
        &["--records", &format!("0..{count}")],
    );
    check(&out);
}

fn check_vfr_clip(
    cts: [i32; 3],
    media_end: u64,
    edit: (u64, i64),
    duration_ms: u64,
    reordered: bool,
) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("variable.mp4");
    let path = file.to_str().unwrap();
    std::fs::write(&file, build_vfr_av2_mp4(&[edit], reordered, cts, media_end)).unwrap();
    let visible = |input: &str| {
        let query = report(&[
            "query",
            "displays",
            input,
            "--clock",
            "pts",
            "--from",
            "0ms",
            "--to",
            &format!("{duration_ms}ms"),
        ]);
        let rows = query["data"]["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 1, "{input}");
        assert_eq!(rows[0]["pts_us"], 0);
        let producer = FrameId(rows[0]["origin_record"].as_u64().unwrap() as u32);
        let recording = Inputs::open_file(input).unwrap();
        let cut = edit.1 > i64::from(cts[usize::from(reordered)]);
        let projected = recording
            .mp4_video_projection(producer)
            .map(Mp4VideoProjection::sample);
        // An intact, rebased key can also be represented directly in STTS.
        if input == path || cut || projected.is_some() {
            let Some(Mp4VideoEdit::Visible {
                start_ns,
                end_ns,
                trimmed,
            }) = projected
            else {
                panic!("{input} CTS {cts:?} {projected:?}");
            };
            assert_eq!(
                (start_ns, end_ns),
                (0, Some(duration_ms * 1_000_000)),
                "{input} CTS {cts:?}"
            );
            if input == path {
                assert_eq!(trimmed, cut);
            }
        }
        let timing = report(&["query", "timing", input]);
        let row = timing["data"]["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["record"] == producer.0)
            .unwrap();
        assert_eq!(row["duration_ms"], duration_ms, "{input} CTS {cts:?}");
    };
    visible(path);
    let out = copy_movie(
        &dir,
        "cut.mp4",
        path,
        &[
            "--clock",
            "pts",
            "--from",
            "0ms",
            "--to",
            &format!("{duration_ms}ms"),
        ],
    );
    let copied = samples(&out);
    assert_eq!(copied.len(), if reordered { 3 } else { 1 });
    assert_eq!(displays(&out), [(copied.last().unwrap().0.0, 0)]);
    visible(&out);
}

#[test]
fn mp4_edit_uses_the_next_composition_instant_for_a_partial_vfr_selection() {
    // The same 40 ms STTS delta covers 20 ms or 60 ms on the movie timeline.
    // A 10 ms head trim must leave exactly 10 ms or 50 ms of the first key.
    check_vfr_clip([0, 20, 80], 120, (50, 10), 10, false);
    check_vfr_clip([0, 60, 80], 120, (60, 10), 50, false);
    check_vfr_clip([40, 100, 120], 160, (60, 50), 50, false);
}

#[test]
fn mp4_edit_keeps_the_last_vfr_picture_until_the_media_end_after_reordering() {
    // The second decoded sample is the last to be shown. The third one
    // releases it, but its own decode delta cannot determine the end.
    check_vfr_clip([0, 90, 40], 160, (60, 100), 60, true);
}

#[test]
fn mp4_edit_preserves_an_intact_vfr_picture_without_copying_the_next_sample() {
    // No cut goes through the selected key. Omitting the source edit must
    // not substitute its 40 ms decoding interval for its display duration.
    check_vfr_clip([0, 20, 80], 120, (50, 0), 20, false);
    check_vfr_clip([0, 60, 80], 120, (100, 0), 60, false);
    check_vfr_clip([40, 100, 120], 160, (100, 40), 60, false);
}

#[test]
fn mp4_edit_retains_a_full_key_when_every_sample_has_the_same_positive_ctts() {
    // Even when STTS gives the exact display duration, mdhd must include
    // the interval before the first sample's composition timestamp.
    check_vfr_clip([5, 45, 85], 125, (120, 5), 40, false);
    check_vfr_clip([40, 80, 120], 160, (120, 40), 40, false);
}

fn default_timeline(dir: &tempfile::TempDir, cts: [i32; 3], end: u64, reordered: bool) -> String {
    let file = dir.path().join("composition.mp4");
    std::fs::write(&file, build_vfr_av2_mp4(&[], reordered, cts, end)).unwrap();
    file.to_str().unwrap().to_owned()
}

fn video_durations(path: &str) -> Vec<Option<u64>> {
    let rows = report(&["query", "timing", path]);
    let rows = rows["data"]["rows"].as_array().unwrap();
    samples(path)
        .iter()
        .map(|(id, ..)| {
            let row = rows.iter().find(|r| r["record"] == id.0).unwrap();
            row["duration_ms"].as_u64()
        })
        .collect()
}

#[test]
fn mp4_default_composition_uses_actual_vfr_boundaries_without_an_elst() {
    for (cts, end, first, duration) in [
        ([0, 20, 80], 120, 0, 20),
        ([0, 60, 80], 120, 0, 60),
        ([40, 60, 120], 160, 40, 20),
        ([40, 100, 120], 160, 40, 60),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = default_timeline(&dir, cts, end, false);
        let records = samples(&path);
        let id = records[0].0;
        let input = Inputs::open_file(&path).unwrap();
        let clock = input.mp4_record(id).unwrap().clock().unwrap();
        assert_eq!((clock.pts(), clock.duration), (i128::from(first), 40));
        assert_eq!(
            input.mp4_video_projection(id),
            Some(Mp4VideoProjection::Default(Mp4VideoEdit::Visible {
                start_ns: first * 1_000_000,
                end_ns: Some((first + duration) * 1_000_000),
                trimmed: false,
            }))
        );
        assert_eq!(video_durations(&path)[0], Some(duration));
        let info = probe(&["inspect", &path, "--record", &id.0.to_string()], 0);
        assert!(info.contains("Composition timeline · visible"), "{info}");
        assert!(!info.contains("Movie edit"), "{info}");
        let out = copy_movie(
            &dir,
            "key.mp4",
            &path,
            &[
                "--clock",
                "pts",
                "--from",
                &format!("{first}ms"),
                "--to",
                &format!("{}ms", first + duration),
            ],
        );
        assert_eq!(video_durations(&out), [Some(duration)]);
        assert_eq!(displays(&out)[0].1, 0);
    }
}

#[test]
fn mp4_default_composition_keeps_the_decode_order_and_the_last_display_duration() {
    for (cts, end, durations) in [
        ([0, 80, 40], 120, [40, 40, 40]),
        ([0, 90, 40], 160, [40, 70, 50]),
        ([40, 130, 80], 200, [40, 70, 50]),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = default_timeline(&dir, cts, end, true);
        let records = samples(&path);
        assert_eq!(video_durations(&path), durations.map(Some));
        let trigger = records[2].0.0;
        assert_eq!(
            displays(&path),
            [
                (records[0].0.0, i64::from(cts[0]) * 1000),
                (trigger, i64::from(cts[2]) * 1000),
                (trigger, i64::from(cts[1]) * 1000),
            ]
        );
        let out = copy_movie(
            &dir,
            "reordered.mp4",
            &path,
            &[
                "--clock",
                "pts",
                "--from",
                &format!("{}ms", cts[1]),
                "--to",
                &format!("{end}ms"),
            ],
        );
        assert_eq!(video_durations(&out), durations.map(Some));
        assert_eq!(
            displays(&out).last().unwrap().1,
            i64::from(cts[1] - cts[0]) * 1000
        );
    }
    // Without either CTTS or an edit, a linear track uses its native clock.
    let dir = tempfile::tempdir().unwrap();
    let path = default_timeline(&dir, [0, 40, 80], 120, false);
    assert!(
        samples(&path)
            .iter()
            .all(|(_, _, projection)| projection.is_none())
    );
    assert_eq!(video_durations(&path), [Some(40); 3]);
}

#[test]
fn mp4_default_composition_clips_at_zero_and_keeps_non_output_samples_inspectable() {
    let dir = tempfile::tempdir().unwrap();
    let path = default_timeline(&dir, [-20, 20, 60], 100, false);
    let records = samples(&path);
    let first = records[0].0;
    let input = Inputs::open_file(&path).unwrap();
    assert_eq!(
        input.mp4_record(first).unwrap().edited_ns,
        Some((0, -20_000_000))
    );
    assert_eq!(
        input.mp4_video_projection(first),
        Some(Mp4VideoProjection::Default(Mp4VideoEdit::Visible {
            start_ns: 0,
            end_ns: Some(20_000_000),
            trimmed: true
        }))
    );
    assert_eq!(video_durations(&path), [Some(20), Some(40), Some(40)]);
    assert_eq!(
        displays(&path)
            .into_iter()
            .map(|(_, pts)| pts)
            .collect::<Vec<_>>(),
        [0, 20_000, 60_000]
    );
    let out = copy_movie(
        &dir,
        "zero.mp4",
        &path,
        &["--clock", "pts", "--from", "0ms", "--to", "20ms"],
    );
    assert_eq!(video_durations(&out), [Some(20)]);
    refuses_target(
        &dir,
        &path,
        &["--clock", "pts", "--from", "0ms", "--to", "20ms"],
        first,
        "trims the sample",
        &["--av2-annex-b"],
    );
    for first_cts in [-40, i32::MIN] {
        let dir = tempfile::tempdir().unwrap();
        let path = default_timeline(&dir, [first_cts, 0, 40], 80, false);
        let records = samples(&path);
        let input = Inputs::open_file(&path).unwrap();
        let first = records[0].0;
        assert_eq!(records.len(), 3);
        assert_eq!(
            input.mp4_record(first).unwrap().clock().unwrap().pts(),
            i128::from(first_cts)
        );
        assert_eq!(
            input.mp4_video_projection(first),
            Some(Mp4VideoProjection::Default(Mp4VideoEdit::Excluded))
        );
        assert!(input.frame_time(first).is_none());
        let issues = report(&["query", "issues", &path]);
        assert_eq!(
            issues["data"]["rows"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["code"] == "MP4_MISSING_NON_OUTPUT_EDIT"),
            first_cts == i32::MIN
        );
        assert_eq!(
            displays(&path),
            [(records[1].0.0, 0), (records[2].0.0, 40_000)]
        );
        let info = probe(&["inspect", &path, "--record", &first.0.to_string()], 0);
        assert!(
            info.contains("Composition timeline · excluded from presentation"),
            "{info}"
        );
        assert!(!info.contains("Movie edit"), "{info}");
    }
}

#[test]
fn mp4_default_composition_diagnoses_duplicate_cts_once_and_keeps_raw_samples() {
    let dir = tempfile::tempdir().unwrap();
    let path = default_timeline(&dir, [0, 40, 40], 120, false);
    let records = samples(&path);
    assert_eq!(records.len(), 3);
    assert!(
        records
            .iter()
            .all(|r| matches!(r.2, Some(Mp4VideoEdit::Unsupported(_))))
    );
    assert!(displays(&path).is_empty());
    inspect_edit(
        &path,
        records[0].0,
        "Composition timeline · unsupported · duplicate video composition timestamps",
    );
    let issues = report(&["query", "issues", &path]);
    assert_eq!(
        issues["data"]["rows"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["code"] == "MP4_INVALID_VIDEO_COMPOSITION")
            .count(),
        1
    );
}

#[test]
fn mp4_default_composition_keeps_indefinite_media_duration_distinct_from_damage() {
    let dir = tempfile::tempdir().unwrap();
    let path = default_timeline(&dir, [0, 20, 80], u64::from(u32::MAX), false);
    assert_eq!(video_durations(&path), [Some(20), Some(60), None]);
    assert_eq!(displays(&path).last().unwrap().1, 80_000);
    let issues = report(&["query", "issues", &path]);
    assert!(
        !issues["data"]["rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["code"] == "MP4_UNKNOWN_COMPOSITION_END")
    );
}

#[test]
fn mp4_default_composition_does_not_repair_a_broken_media_end_with_stts() {
    for end in [0, 50] {
        let dir = tempfile::tempdir().unwrap();
        let path = default_timeline(&dir, [0, 20, 80], end, false);
        let records = samples(&path);
        assert_eq!(video_durations(&path), [Some(20), Some(60), None]);
        assert_eq!(
            records[2].2,
            Some(Mp4VideoEdit::Visible {
                start_ns: 80_000_000,
                end_ns: None,
                trimmed: false
            })
        );
        let issues = report(&["query", "issues", &path]);
        assert!(
            issues["data"]["rows"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["code"] == "MP4_UNKNOWN_COMPOSITION_END")
        );
        let out = dir.path().join("broken.mp4");
        probe(
            &[
                "extract",
                &path,
                "--clock",
                "pts",
                "--from",
                "80ms",
                "--to",
                "120ms",
                "-o",
                out.to_str().unwrap(),
            ],
            1,
        );
        assert!(!out.exists());
    }
}

fn check_aac_clock(path: &str, trim_ms: u32) -> [FrameId; 3] {
    let session = Inputs::open_file(path).unwrap();
    let audio = session
        .frames
        .iter()
        .filter(|f| f.kind == FrameKind::Audio)
        .collect::<Vec<_>>();
    assert_eq!(audio.len(), 3);
    let timing = report(&["query", "timing", path]);
    let rows = timing["data"]["rows"].as_array().unwrap();
    for (i, frame) in audio.iter().enumerate() {
        let packet = session.mp4_record(frame.id).unwrap();
        let clock = packet.clock().unwrap();
        assert_eq!(
            (clock.timescale.get(), clock.dts, clock.duration),
            (48_000, i as u64 * 1024, 1024)
        );
        let pts = (i as i128 * 1024 - i128::from(trim_ms) * 48) * 1_000_000_000 / 48_000;
        assert_eq!(packet.edited_ns, Some((pts, pts)));
        assert_eq!(session.frame_time(frame.id).unwrap().elapsed_ticks, pts);
        assert_eq!(frame.pts_ms, (pts / 1_000_000) as i64);
        assert_eq!(
            session.nearest_presentation(frame.track_id, frame.pts_ms),
            Some(frame.id)
        );
        let row = rows.iter().find(|v| v["record"] == frame.id.0).unwrap();
        assert_eq!(row["pts_us"], (pts / 1000) as i64);
        assert_eq!(row["dts_us"], packet.dts_ns / 1000);
        assert_eq!(row["clock"]["elapsed_ticks"], pts.to_string());
    }
    std::array::from_fn(|i| audio[i].id)
}

#[test]
fn mp4_negative_video_cts_does_not_move_audio_or_apply_priming_twice() {
    for edits in [&[][..], &[(120, 0)]] {
        for trim in [0, 10, 30] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("negative.mp4");
            std::fs::write(&path, build_vfr_av2_mp4_with_aac(edits, -20, 0, trim)).unwrap();
            let path = path.to_str().unwrap();
            let ids = check_aac_clock(path, trim);
            let session = Inputs::open_file(path).unwrap();
            let first = session.mp4_record(ids[0]).unwrap();
            assert_eq!(
                first.pts_ns,
                u64::from(20_u32.saturating_sub(trim)) * 1_000_000
            );
            let lead = usize::from(trim == 30);
            assert_eq!(session.mp4_audio_start(ids[lead]), Some((ids[0], 0)));
            let record = ids[0].0.to_string();
            let inspection = report(&[
                "inspect",
                path,
                "--record",
                &record,
                "--layer",
                "all",
                "--path",
                "presentation_time_ns",
            ]);
            assert_eq!(
                inspection["data"]["rows"][0]["value"],
                -i64::from(trim) * 1_000_000
            );
            let text = probe(&["inspect", path, "--record", &record], 0);
            assert!(
                text.contains(&format!(
                    "Movie timeline · packet PTS {} ns",
                    -i64::from(trim) * 1_000_000
                )),
                "{text}"
            );
            let out = copy_movie(
                &dir,
                "both.mp4",
                path,
                &["--clock", "pts", "--from", "0ms", "--to", "120ms"],
            );
            check_aac_clock(&out, trim);
            assert_eq!(
                displays(&out)
                    .into_iter()
                    .map(|(_, t)| t)
                    .collect::<Vec<_>>(),
                [0, 40_000, 80_000]
            );
        }
    }
}

#[test]
fn mp4_query_subtracts_projected_pts_and_decode_ns_before_rounding_once() {
    // #4 has 100.100 - 33.366... ms, and #8 has 42.666... - 76.033... ms.
    // Subtracting the individually truncated fields would give 67 and -34.
    let session = Inputs::open_file(TRAIN).unwrap();
    for (id, pts, dts, cts, source) in [
        (3, -21, 12, -33, 0),
        (4, 100, 33, 66, 3003),
        (8, 42, 76, -33, 0),
    ] {
        let name = id.to_string();
        let row = report(&[
            "query",
            "records",
            TRAIN,
            "--record",
            &name,
            "--select",
            "frame.pts,frame.dts,frame.cts",
        ]);
        let row = &row["data"]["rows"][0];
        assert_eq!(row["frame.pts"], pts);
        assert_eq!(row["frame.dts"], dts);
        assert_eq!(row["frame.cts"], cts);
        let physical = session.mp4_record(FrameId(id)).unwrap().clock().unwrap();
        assert_eq!(physical.composition_offset, source);
        let inspection = report(&[
            "inspect",
            TRAIN,
            "--record",
            &name,
            "--layer",
            "all",
            "--path",
            "composition_offset",
        ]);
        assert_eq!(inspection["data"]["rows"][0]["value"], source);
    }
}

#[test]
fn mp4_decode_clock_still_selects_the_physical_priming_packet() {
    let audio = |clock, end| {
        report(&[
            "extract",
            TRAIN,
            "--audio-track",
            "1",
            "--clock",
            clock,
            "--from",
            "0ms",
            "--to",
            end,
            "--dry-run",
        ])
    };
    let dts = audio("dts", "34ms");
    let pts = audio("pts", "1ms");
    for plan in [&pts, &dts] {
        assert_eq!(plan["selection"]["start"], 3);
        assert_eq!(plan["selection"]["end_inclusive"], 5);
        assert_eq!(plan["data"]["output"]["records"], 2);
    }
    assert_eq!(dts["data"]["matched_timed_records"], 2);
    assert_eq!(pts["data"]["matched_timed_records"], 1);
    let dir = tempfile::tempdir().unwrap();
    rejected_audio_clip(
        &dir,
        TRAIN,
        &["--clock", "dts", "--from", "0ms", "--to", "21ms"],
    );
}

fn rejected_audio_clip(dir: &tempfile::TempDir, path: &str, selection: &[&str]) {
    let out = dir.path().join("invalid.mp4");
    let args = [&["extract", path, "--audio-track", "1"][..], selection].concat();
    probe(&[args.as_slice(), &["--dry-run"]].concat(), 2);
    probe(
        &[args.as_slice(), &["-o", out.to_str().unwrap()]].concat(),
        2,
    );
    assert!(!out.exists());
}

#[test]
fn mp4_aac_movie_delay_and_packet_time_round_only_after_addition() {
    // Each delay is exactly 2/48000 s. Together with 1024/48000 s it lands
    // on a microsecond boundary, even with a different movie timescale.
    for (scale, delay, play) in [(48_000, 2, 10_240), (24_000, 1, 5_120)] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("delayed.mp4");
        std::fs::write(
            &path,
            build_av2_mp4_with_aac_edits(scale, 1024, &[(delay, -1), (play, 0)]),
        )
        .unwrap();
        let path = path.to_str().unwrap();
        let source = Inputs::open_file(path).unwrap();
        let second = source
            .frames
            .iter()
            .filter(|f| f.kind == FrameKind::Audio)
            .nth(1)
            .unwrap();
        let packet = source.mp4_record(second.id).unwrap();
        assert_eq!(packet.clock().unwrap().dts, 1024);
        assert_eq!(packet.edited_ns, Some((21_375_000, 21_375_000)));
        assert_eq!(
            source.frame_time(second.id).unwrap().elapsed_ticks,
            21_375_000
        );
        assert_eq!(
            source.mp4_audio_start(second.id),
            Some((second.id, 21_375_000))
        );
        let select = |from, to| {
            [
                "--audio-track",
                "1",
                "--clock",
                "pts",
                "--from",
                from,
                "--to",
                to,
            ]
        };
        probe(
            &[
                &["extract", path][..],
                &select("21374us", "21375us"),
                &["--dry-run"],
            ]
            .concat(),
            4,
        );
        let out = copy_movie(&dir, "second.mp4", path, &select("21375us", "21376us"));
        let copied = Inputs::open_file(out).unwrap();
        let mut packets = copied.frames.iter().filter(|f| f.kind == FrameKind::Audio);
        let only = packets.next().unwrap();
        assert!(packets.next().is_none());
        assert_eq!(
            source
                .source
                .slice_bytes(second.payload_range.clone())
                .unwrap(),
            copied
                .source
                .slice_bytes(only.payload_range.clone())
                .unwrap()
        );
    }
}

#[test]
fn mp4_aac_multiple_media_edits_keep_physical_packets_without_unedited_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cuts.mp4");
    std::fs::write(
        &path,
        build_av2_mp4_with_aac_edits(48_000, 1024, &[(1024, 4096), (1024, 8192)]),
    )
    .unwrap();
    let path = path.to_str().unwrap();
    let session = Inputs::open_file(path).unwrap();
    let packets = session
        .frames
        .iter()
        .filter(|f| f.kind == FrameKind::Audio)
        .collect::<Vec<_>>();
    assert_eq!(packets.len(), 10);
    for (i, f) in packets.iter().enumerate() {
        let record = session.mp4_record(f.id).unwrap();
        assert_eq!(record.clock().unwrap().dts, 1024 * i as u64);
        assert!(record.edited_ns.is_none());
        assert!(session.frame_time(f.id).is_none());
        assert_eq!(session.mp4_audio_start(f.id), None);
    }
    let issues = report(&["query", "issues", path]);
    assert_eq!(
        issues["data"]["rows"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|r| r["code"] == "MP4_UNSUPPORTED_AUDIO_EDIT")
            .count(),
        1
    );
    probe(
        &[
            "extract",
            path,
            "--audio-track",
            "1",
            "--clock",
            "pts",
            "--from",
            "64000us",
            "--to",
            "64001us",
            "--dry-run",
        ],
        4,
    );
    rejected_audio_clip(
        &dir,
        path,
        &["--clock", "dts", "--from", "64000us", "--to", "64001us"],
    );
    let records = format!("{}..{}", packets[3].id.0, packets[4].id.0);
    rejected_audio_clip(&dir, path, &["--records", &records]);
    let out = copy_movie(
        &dir,
        "keys.mp4",
        path,
        &[
            "--video-track",
            "0",
            "--clock",
            "pts",
            "--from",
            "0ms",
            "--to",
            "120ms",
        ],
    );
    assert_eq!(samples(&out).len(), 3);
}

#[test]
fn mp4_aac_priming_only_fails_before_output_but_preroll_with_audio_is_preserved() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("priming.mp4");
    std::fs::write(
        &path,
        build_av2_mp4_with_aac_edits(48_000, 1024, &[(8192, 2048)]),
    )
    .unwrap();
    let path = path.to_str().unwrap();
    for end in ["1ms", "42ms"] {
        rejected_audio_clip(
            &dir,
            path,
            &["--clock", "dts", "--from", "0ms", "--to", end],
        );
    }
    let out = copy_movie(
        &dir,
        "audible.mp4",
        path,
        &[
            "--audio-track",
            "1",
            "--clock",
            "pts",
            "--from",
            "0ms",
            "--to",
            "1ms",
        ],
    );
    let copied = Inputs::open_file(out).unwrap();
    let packets = copied
        .frames
        .iter()
        .filter(|f| f.kind == FrameKind::Audio)
        .map(|f| f.id)
        .collect::<Vec<_>>();
    assert_eq!(packets.len(), 3);
    assert_eq!(copied.mp4_audio_start(packets[0]), None);
    assert_eq!(copied.mp4_audio_start(packets[1]), None);
    assert_eq!(copied.mp4_audio_start(packets[2]), Some((packets[0], 0)));
}

#[test]
fn mp4_aac_preflight_caps_the_last_packet_and_allows_padding_after_audible_pcm() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("duration.mp4");
    let path = path.to_str().unwrap();
    let first = ["--clock", "dts", "--from", "0ms", "--to", "1ms"];
    // The first stts delta includes a gap, but one AAC-LC packet still
    // decodes only 1024 samples. Neither plan nor writer can fill the gap.
    std::fs::write(
        path,
        build_av2_mp4_with_aac_edits(48_000, 3072, &[(8192, 2048)]),
    )
    .unwrap();
    rejected_audio_clip(&dir, path, &first);
    // Only the fifth packet contributes PCM. A range enclosing it can
    // include both leading priming and trailing padding.
    std::fs::write(
        path,
        build_av2_mp4_with_aac_edits(48_000, 1024, &[(1024, 4096)]),
    )
    .unwrap();
    rejected_audio_clip(
        &dir,
        path,
        &["--clock", "dts", "--from", "120ms", "--to", "200ms"],
    );
    let out = copy_movie(
        &dir,
        "padded.mp4",
        path,
        &[
            "--audio-track",
            "1",
            "--clock",
            "dts",
            "--from",
            "0ms",
            "--to",
            "200ms",
        ],
    );
    let copied = Inputs::open_file(out).unwrap();
    assert_eq!(
        copied
            .frames
            .iter()
            .filter(|f| copied.mp4_audio_start(f.id).is_some())
            .count(),
        1
    );
}

#[test]
fn mp4_delayed_audio_edit_does_not_lose_a_nanosecond_between_packets() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("delayed-audio.mp4");
    std::fs::write(&path, build_vfr_av2_mp4_with_aac(&[], 0, 15, 30)).unwrap();
    let path = path.to_str().unwrap();
    let session = Inputs::open_file(path).unwrap();
    let mut audio = session.frames.iter().filter(|f| f.kind == FrameKind::Audio);
    let priming = audio.next().unwrap().id;
    let packet = audio.next().unwrap().id;
    assert_eq!(session.frame_time(packet).unwrap().elapsed_ticks, 6_333_333);
    // 1024 decoded samples + 416 skipped samples is exactly 30 ms.
    assert_eq!(session.mp4_audio_start(packet), Some((priming, 15_000_000)));
    let select = |start, end| {
        [
            "extract",
            path,
            "--audio-track",
            "1",
            "--clock",
            "pts",
            "--from",
            start,
            "--to",
            end,
            "--dry-run",
        ]
    };
    probe(&select("14999us", "15ms"), 4);
    let clip = report(&select("15ms", "15001us"));
    assert_eq!(clip["data"]["matched_timed_records"], 1);
    assert_eq!(clip["data"]["output"]["records"], 2);
}

#[test]
fn mp4_audio_selection_counts_only_the_audible_packet_and_includes_whole_priming_packets() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("primed.mp4");
    std::fs::write(&path, build_vfr_av2_mp4_with_aac(&[], i32::MIN, 0, 30)).unwrap();
    let path = path.to_str().unwrap();
    let ids = check_aac_clock(path, 30);
    let session = Inputs::open_file(path).unwrap();
    assert_eq!(session.mp4_audio_start(ids[0]), None);
    assert_eq!(session.mp4_audio_start(ids[1]), Some((ids[0], 0)));
    let output = dir.path().join("audio.mp4");
    let out = output.to_str().unwrap();
    let clip = report(&[
        "extract",
        path,
        "--audio-track",
        "1",
        "--clock",
        "pts",
        "--from",
        "0ms",
        "--to",
        "1ms",
        "-o",
        out,
    ]);
    assert_eq!(clip["data"]["matched_timed_records"], 1);
    assert_eq!(clip["data"]["output"]["records"], 2);
    let copied = Inputs::open_file(out).unwrap();
    let packets = copied
        .frames
        .iter()
        .filter(|f| f.kind == FrameKind::Audio)
        .map(|f| f.id)
        .collect::<Vec<_>>();
    assert_eq!(packets.len(), 2);
    assert_eq!(copied.mp4_audio_start(packets[0]), None);
    assert_eq!(copied.mp4_audio_start(packets[1]), Some((packets[0], 0)));
    for (&original, &copy) in ids.iter().zip(packets.iter()) {
        assert_eq!(
            session.frame_time(original).unwrap().elapsed_ticks,
            copied.frame_time(copy).unwrap().elapsed_ticks
        );
        assert_eq!(
            session.mp4_record(original).unwrap().audible_samples,
            copied.mp4_record(copy).unwrap().audible_samples
        );
    }
}
