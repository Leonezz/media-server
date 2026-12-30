use super::*;

fn archive(rows: &[(u64, Value)]) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let mut data = String::new();
    for (i, (session, event)) in rows.iter().enumerate() {
        let mut row = json!({
            "tap_version":1, "event_seq":i+1, "session_id":session,
            "session_role":if *session == 1 { "pull" } else { "push" },
            "unix_ms":0, "elapsed_ms":0
        });
        row.as_object_mut()
            .unwrap()
            .extend(event.as_object().unwrap().clone());
        data.push_str(&row.to_string());
        data.push('\n');
    }
    std::fs::write(dir.path().join("tap.jsonl"), data).unwrap();
    dir
}

#[test]
fn tap_navigates_only_inside_the_selected_session_and_pages_after_filtering() {
    let unit = json!({"event":"TransportUnit","id":0,"kind":"Rtcp","direction":"Rx","bytes":8});
    let dir = archive(&[
        (1, unit.clone()),
        (2, unit),
        (
            2,
            json!({"event":"FrameDelivery","frame_seq":0,"step":"offered"}),
        ),
        (
            1,
            json!({"event":"FrameLineage","frame_seq":0,"units":2,"unit_ids":[0,0],
                   "unit_status":"recorded","missing_fragments":0,"is_keyframe":false}),
        ),
        (
            1,
            json!({"event":"LiveQueue","trigger":{"kind":"offer","frame_seq":7},
                   "effect":{"kind":"frame","frame":0,"action":{"kind":"header_scheduled"}}}),
        ),
    ]);
    let read = |args: &[&str], status| {
        let mut argv = vec!["tap", "tap.jsonl"];
        argv.extend_from_slice(args);
        json_in(Some(dir.path()), &argv, status)
    };
    let all = read(&[], 0);
    assert_eq!(all["schema"], "yams.tap.v1");
    assert_eq!(all["source"]["sessions"], 2);
    assert_eq!(all["source"]["events"], 5);
    assert_eq!(all["source"]["sha256"].as_str().unwrap().len(), 64);
    let page = read(&["--session", "1", "--unit", "0", "--limit", "1"], 0);
    assert_eq!(page["data"]["rows"][0]["event_seq"], 1);
    assert_eq!(page["data"]["rows"][0]["unit_role"], "transport");
    assert_eq!(page["coverage"]["matched_events"], 2);
    assert_eq!(page["data"]["next_cursor"], 1);
    let page = read(&["--session", "1", "--unit", "0", "--cursor", "1"], 0);
    assert_eq!(page["data"]["rows"][0]["unit_role"], "contribution");
    assert_eq!(page["data"]["rows"][0]["unit_ids"], json!([0, 0]));
    assert!(page["data"]["next_cursor"].is_null());
    let frame = read(&["--session", "1", "--frame-seq", "0"], 0);
    assert_eq!(frame["data"]["rows"][0]["event_seq"], 4);
    assert_eq!(frame["data"]["rows"][1]["queue_frame_role"], "subject");
    let sources = &frame["data"]["rows"][1]["frame_sources"];
    assert_eq!(sources[0], json!({"frame_seq":7,"status":"unknown"}));
    assert_eq!(sources[1]["event_seq"], 4);
    let trigger = read(
        &["--session", "1", "--frame-seq", "7", "--require-complete"],
        5,
    );
    assert_eq!(trigger["data"]["rows"][0]["queue_frame_role"], "trigger");
    let other = read(&["--session", "2", "--event", "4", "--require-complete"], 5);
    assert_eq!(other["data"]["rows"], json!([]));
    assert_eq!(other["diagnostics"][0]["code"], "tap.missing_event");
    let ndjson = probe_in(
        Some(dir.path()),
        &[
            "tap",
            "tap.jsonl",
            "--session",
            "2",
            "--event",
            "3",
            "--format",
            "ndjson",
        ],
        0,
    );
    let lines: Vec<Value> = ndjson
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[0]["data"]["session_role"], "push");
    assert_eq!(lines[0]["data"]["frame_sources"][0]["status"], "unknown");
    assert_eq!(lines[1]["event"], "end");
    assert_eq!(lines[1]["status"], "partial");
    assert_eq!(lines[1]["source"]["sha256"], all["source"]["sha256"]);
}

#[test]
fn tap_reports_distinct_gaps_without_guessing_delivery_or_packet_loss() {
    let lineage = |status: &str, units: usize, ids: Vec<u64>| {
        json!({
            "event":"FrameLineage", "frame_seq":units, "unit_status":status, "units":units,
            "unit_ids":ids, "missing_fragments":0, "is_keyframe":false
        })
    };
    let dir = archive(&[
        (1, lineage("unknown", 0, vec![])),
        (1, lineage("partial", 1, vec![91])),
        (1, lineage("budget_exceeded", 4097, vec![91; 4096])),
        (
            1,
            json!({"event":"FrameDelivery","frame_seq":1,"submission":1,"step":"submitted"}),
        ),
        (
            2,
            json!({"event":"FrameDelivery","frame_seq":1,"submission":1,"step":"flushed"}),
        ),
        (
            2,
            json!({"event":"TransportUnit","id":91,"kind":"Rtcp","direction":"Tx","bytes":8}),
        ),
    ]);
    let report = json_in(
        Some(dir.path()),
        &["tap", "tap.jsonl", "--require-complete"],
        5,
    );
    assert_eq!(report["status"], "partial");
    let rows = &report["data"]["rows"];
    assert_eq!(rows[1]["missing_unit_ids"], json!([91]));
    assert_eq!(rows[2]["unit_ids"].as_array().unwrap().len(), 4096);
    assert_eq!(rows[3]["delivery_peer"]["status"], "missing_outcome");
    assert_eq!(rows[4]["delivery_peer"]["status"], "missing_submission");
    let gaps = report["diagnostics"].as_array().unwrap();
    for status in ["partial", "unknown", "budget_exceeded"] {
        assert!(gaps.iter().any(|gap| gap["status"] == status));
    }
    assert!(gaps.iter().any(|gap| gap["code"] == "tap.missing_event"));
}

#[test]
fn tap_rejects_invalid_input_before_reporting_any_prefix_or_untrusted_values() {
    let dir = archive(&[
        (1, json!({"event":"QuicEstablished"})),
        (
            1,
            json!({"event":"PRIVATE_EVENT","payload":"PRIVATE_PAYLOAD"}),
        ),
    ]);
    let out = probe_in(
        Some(dir.path()),
        &["tap", "tap.jsonl", "--format", "ndjson"],
        1,
    );
    assert!(out.is_empty());
    for args in [
        &["--unit", "0"][..],
        &["--session", "0"],
        &["--session", "1", "--event", "0"],
        &["--session", "1", "--frame-seq", "0", "--unit", "0"],
    ] {
        let mut argv = vec!["tap", "tap.jsonl"];
        argv.extend_from_slice(args);
        assert!(probe_in(Some(dir.path()), &argv, 2).is_empty());
    }
}
