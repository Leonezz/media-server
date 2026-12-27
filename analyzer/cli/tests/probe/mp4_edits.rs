//! Movie-time selection must preserve physical samples without presenting
//! decoder pre-roll or trailing samples outside the edit.
use super::*;
use analyzer_inputs::{FrameId, Inputs, Movie, Mp4VideoEdit, demo::build_edited_av2_mp4};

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
        .filter_map(|f| {
            let record = session.mp4_record(f.id)?;
            Some((f.id, record.clock()?.dts, session.mp4_video_edit(f.id)))
        })
        .collect()
}

fn inspect_edit(path: &str, id: FrameId, expected: &str) {
    let text = probe(&["inspect", path, "--record", &id.0.to_string()], 0);
    assert!(
        text.contains("Decoder transport · DTS") && text.contains(expected),
        "{text}"
    );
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
    inspect_edit(
        &path,
        start,
        "Movie edit · visible · PTS 0 ns · end 40000000 ns (exclusive)",
    );
    assert_eq!(s.frame_time(start).unwrap().checked_micros(), Some(0));
    assert_eq!(
        s.mp4_video_edit(start)
            .unwrap()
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
    refuses_copy(
        &dir,
        &path,
        &["--clock", "pts", "--from", "15ms", "--to", "35ms"],
        records[0].0,
        "trims the sample",
    );
    refuses_copy(
        &dir,
        &path,
        &["--clock", "pts", "--from", "35ms", "--to", "65ms"],
        records[1].0,
        "trims the sample",
    );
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
            stderr.contains(&format!("MP4 video edit at sample #{}", id.0))
                && stderr.contains(reason),
            "{stderr}"
        );
        assert!(!output.exists());
    }
}

#[test]
fn mp4_edit_retains_reordered_dependencies_but_excludes_hidden_preroll_from_copy() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("gop.mp4");
    let path = file.to_str().unwrap();
    std::fs::write(&file, build_edited_av2_mp4(&[(80, 40)], true)).unwrap();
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
    refuses_copy(
        &dir,
        path,
        &["--clock", "pts", "--from", "0ms", "--to", "80ms"],
        records[0].0,
        "excludes the sample",
    );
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
}
