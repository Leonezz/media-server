use std::{
    io::{BufRead, BufReader, Write},
    process::Stdio,
};

use super::*;

pub(super) fn from_stdin(args: &[&str], input: String, status: i32) -> String {
    let mut child = Command::new(env!("CARGO_BIN_EXE_yams-probe"))
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let task = std::thread::spawn(move || stdin.write_all(input.as_bytes()));
    let result = child.wait_with_output().unwrap();
    task.join().unwrap().unwrap();
    let stderr = String::from_utf8(result.stderr).unwrap();
    assert_eq!(result.status.code(), Some(status), "{stderr}");
    assert!(!stderr.contains("PRIVATE"), "{stderr}");
    let body = String::from_utf8(result.stdout).unwrap();
    assert!(!body.contains("PRIVATE"), "{body}");
    body
}

#[test]
fn plan_reuses_the_snapshot_and_returns_the_single_command_results_in_order() {
    let plan = json!({"version":1,"queries":[
        {"id":"meta","command":"info"},
        {"id":"read","command":"query.records","record":453,"select":["frame.pts","frame.type"]},
        {"id":"syntax","command":"inspect","record":453,"layer":"unit","path":"slice_type"},
        {"id":"cut","command":"extract.plan","records":[428,571]},
        {"id":"health","command":"doctor","check":["timing","references"]},
        {"id":"build","command":"capabilities","record":453}
    ]});
    let body = from_stdin(&["run", TRAIN, "--plan", "-"], plan.to_string(), 0);
    let result: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(result["schema"], "yams.run.v1");
    let rows = result["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 6);
    assert_eq!(rows[0]["result"], report(&["info", TRAIN]));
    assert_eq!(
        rows[1]["result"],
        report(&[
            "query",
            "records",
            TRAIN,
            "--record",
            "453",
            "--select",
            "frame.pts,frame.type"
        ])
    );
    assert_eq!(rows[2]["result"]["data"]["rows"][0]["value"], 6);
    assert_eq!(rows[3]["result"]["data"]["written"], false);
    assert_eq!(rows[3]["result"]["data"]["output"]["start"], 310);
    assert_eq!(rows[4]["result"]["diagnostic_counts"]["error_count"], 0);
    assert_eq!(rows[5]["result"]["data"]["record"]["record"], 453);
    for row in rows {
        assert_eq!(row["exit_code"], 0);
        if row["command"] != "doctor" {
            assert_eq!(row["result"]["source"], result["source"]);
        }
    }
}

#[test]
fn av1_operating_point_is_bound_to_the_recording_for_all_requests() {
    let list = json!({"id":"points","command":"video.operating_points"});
    let plan = json!({"version":1,"queries":[list]});
    for options in [
        &["--track", "0"][..],
        &["--av1-operating-point", "0"],
        &["--track", "0", "--av1-operating-point", "4"],
    ] {
        let mut args = vec!["run", AV1_SVC, "--stdio"];
        args.extend_from_slice(options);
        probe(&args, 2);
    }
    let body = from_stdin(&["run", AV1_SVC, "--plan", "-"], plan.to_string(), 0);
    let result: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(
        result["data"]["rows"][0]["result"],
        report(&["video", "operating-points", AV1_SVC])
    );

    let change = json!({"id":"change","command":"video.pixel","record":6,"xy":[16,16],"track":0,"av1_operating_point":0});
    let invalid = json!({"version":1,"queries":[list,change]});
    assert!(from_stdin(&["run", AV1_SVC, "--plan", "-"], invalid.to_string(), 2).is_empty());
    let pixel = json!({"id":"pixel","command":"video.pixel","record":6,"xy":[16,16],"track":0});
    let excluded = json!({"id":"excluded","command":"video.frame","record":5,"track":0});
    let body = from_stdin(
        &[
            "run",
            AV1_SVC,
            "--track",
            "0",
            "--av1-operating-point",
            "3",
            "--stdio",
        ],
        format!("{list}\n{change}\n{excluded}\n{pixel}\n"),
        0,
    );
    let lines: Vec<Value> = body
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(lines.len(), 4);
    assert_eq!(
        lines[0]["result"]["data"]["rows"].as_array().unwrap().len(),
        4
    );
    assert_eq!(lines[1]["exit_code"], 2);
    assert!(
        lines[1]["error"]
            .as_str()
            .unwrap()
            .contains("operating point")
    );
    assert_eq!(lines[2]["exit_code"], 4);
    #[cfg(not(feature = "deep-analysis"))]
    assert_eq!(lines[3]["exit_code"], 4);
    #[cfg(feature = "deep-analysis")]
    {
        let single = report(&[
            "video",
            "pixel",
            AV1_SVC,
            "--track",
            "0",
            "--av1-operating-point",
            "3",
            "--record",
            "6",
            "--xy",
            "16,16",
        ]);
        assert_eq!(single["data"]["samples"]["value"], 50);
        assert_eq!(single["data"]["origin"]["unit"], 21);
        assert_eq!(lines[3]["result"], single);
        let plan = json!({"version":1,"queries":[pixel]});
        let body = from_stdin(
            &[
                "run",
                AV1_SVC,
                "--track",
                "0",
                "--av1-operating-point",
                "3",
                "--plan",
                "-",
            ],
            plan.to_string(),
            0,
        );
        let selected: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(selected["data"]["rows"][0]["result"], single);
    }
}

#[test]
fn plan_is_read_only_and_validates_all_parameters_before_opening_media() {
    for invalid in [
        json!({"command":"video.frame","output":"PRIVATE.png","record":1}),
        json!({"command":"audio.wav","output":"PRIVATE.wav","from":"1s","to":"2s"}),
        json!({"command":"capture","url":"PRIVATE"}),
        json!({"command":"run","plan":"PRIVATE"}),
        json!({"command":"query.records","init":"PRIVATE"}),
        json!({"command":"info","demo":true}),
        json!({"command":"inspect","path":"a","file":"PRIVATE"}),
        json!({"command":"query.records","select":["PRIVATE"]}),
        json!({"command":"query.records","limit":10001}),
        json!({"command":"doctor","check":["timing","all"]}),
    ] {
        let mut query = invalid;
        query["id"] = "second".into();
        let plan = json!({"version":1,"queries":[{"id":"first","command":"info"},query]});
        assert!(from_stdin(&["run", "missing.mp4", "--plan", "-"], plan.to_string(), 2).is_empty());
    }
    for plan in [
        r#"{"version":2,"queries":[{"id":"a","command":"info"}]}"#,
        r#"{"version":1,"queries":[{"id":"a","command":"info"},{"id":"a","command":"inspect"}]}"#,
        r#"{"version":1,"queries":[{"id":"a","command":"info","track":0,"track":1}]}"#,
        r#"{"version":1,"queries":[]}"#,
    ] {
        assert!(from_stdin(&["run", "--demo", "--plan", "-"], plan.to_owned(), 2).is_empty());
    }
}

#[test]
fn a_quality_gate_keeps_its_report_and_later_plan_operations() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plan.json");
    std::fs::write(
        &path,
        json!({"version":1,"queries":[
            {"id":"gate","command":"doctor","fail_on":"error"},
            {"id":"next","command":"query","entity":"issues","code":"DTS_ROLLBACK"}
        ]})
        .to_string(),
    )
    .unwrap();
    let lines = probe(
        &[
            "run",
            "--demo",
            "--plan",
            path.to_str().unwrap(),
            "--format",
            "ndjson",
        ],
        3,
    );
    let rows = lines
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(rows[0]["data"]["status"], "gate_failed");
    assert_eq!(rows[0]["data"]["result"]["summary"]["error_count"], 2);
    assert_eq!(
        rows[1]["data"]["result"]["data"]["rows"][0]["code"],
        "DTS_ROLLBACK"
    );
    assert_eq!(rows[2]["event"], "end");
}

#[test]
fn stdio_flushes_before_eof_and_recovers_from_bad_operations() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_yams-probe"))
        .args(["run", HEVC, "--stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut send = |request: &str| {
        writeln!(stdin, "{request}").unwrap();
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        assert!(!line.contains("PRIVATE"));
        serde_json::from_str::<Value>(&line).unwrap()
    };
    assert_eq!(send("{")["exit_code"], 2);
    assert_eq!(
        send(r#"{"id":"bad","command":"capture","url":"PRIVATE"}"#)["id"],
        "bad"
    );
    let measured = send(r#"{"id":"pixel","command":"video.pixel","record":5,"xy":[20,30]}"#);
    #[cfg(feature = "deep-analysis")]
    assert_eq!(measured["result"]["data"]["native"]["value"], 179);
    #[cfg(not(feature = "deep-analysis"))]
    assert_eq!(measured["exit_code"], 4);
    let next = send(r#"{"id":"last","command":"query.records","records":[3,5]}"#);
    assert_eq!(next["result"]["data"]["rows"][0]["record"], 3);
    drop(stdin);
    assert!(child.wait().unwrap().success());
}

#[test]
fn stdio_discards_an_oversized_line_and_reads_the_following_request() {
    let body = from_stdin(
        &["run", "--demo", "--stdio"],
        format!(
            "{}\n{{\"id\":\"next\",\"command\":\"info\"}}\n",
            "x".repeat(1_100_000)
        ),
        0,
    );
    let rows = body
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["exit_code"], 2);
    assert_eq!(rows[1]["id"], "next");
    assert_eq!(rows[1]["status"], "ok");
}
