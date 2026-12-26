use std::{
    io::{BufRead, BufReader, ErrorKind, Read, Write},
    net::TcpListener,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use analyzer_inputs::{ExportRange, Inputs, demo, export_sample_bytes};

use super::*;

enum Response {
    Flv,
    SplitPrefix,
    HoldOpen,
    Split(mpsc::Receiver<()>),
    Rejected,
}

fn with_stream<T>(response: Response, run: impl FnOnce(&str) -> T) -> T {
    let source = demo::build_demo_flv_bytes();
    let input = Inputs::from_bytes("sample.flv", source.clone(), None).unwrap();
    let split_prefix =
        matches!(response, Response::SplitPrefix).then(|| input.frames[11].payload_range.start + 2);
    let bytes = if split_prefix.is_some() {
        source
    } else {
        export_sample_bytes(
            &input,
            ExportRange {
                start_frame: 0,
                end_frame: 9,
                snap_to_gop_idr: false,
            },
        )
        .unwrap()
    };
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!(
        "http://{}/PRIVATE.flv?token=PRIVATE",
        listener.local_addr().unwrap()
    );
    listener.set_nonblocking(true).unwrap();
    let server = thread::spawn(move || {
        // Allow a cold-started probe time to load before accepting. The
        // connected stream and the actual capture keep independent deadlines.
        let deadline = Instant::now() + Duration::from_secs(30);
        let mut stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(e) => panic!("{e}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(8)))
            .unwrap();
        stream
            .set_write_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut reader = BufReader::new(&stream);
        let mut line = String::new();
        while line != "\r\n" {
            line.clear();
            assert!(reader.read_line(&mut line).unwrap() > 0);
        }
        if matches!(response, Response::Rejected) {
            stream
                .write_all(
                    b"HTTP/1.1 404 PRIVATE\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .unwrap();
            return;
        }
        if let Some(split) = split_prefix {
            assert_eq!(&bytes[split - 2..split + 2], &[0, 0, 0, 64]);
            stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: video/x-flv\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n").unwrap();
            for chunk in [&bytes[..split], &bytes[split..]] {
                write!(stream, "{:X}\r\n", chunk.len()).unwrap();
                stream.write_all(chunk).unwrap();
                stream.write_all(b"\r\n").unwrap();
            }
            stream.write_all(b"0\r\n\r\n").unwrap();
            return;
        }
        let hold = matches!(response, Response::HoldOpen);
        write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: video/x-flv\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            bytes.len() + usize::from(hold)).unwrap();
        if let Response::Split(resume) = response {
            let split = bytes.len() / 2;
            stream.write_all(&bytes[..split]).unwrap();
            resume.recv_timeout(Duration::from_secs(7)).unwrap();
            stream.write_all(&bytes[split..]).unwrap();
        } else {
            stream.write_all(&bytes).unwrap();
        }
        if hold {
            match stream.read(&mut [0]) {
                Ok(0) => (),
                Err(e) if e.kind() == ErrorKind::ConnectionReset => (),
                other => panic!("capture failed to close its connection: {other:?}"),
            }
        }
    });
    let result = run(&url);
    server.join().unwrap();
    result
}

fn events(body: &str) -> Vec<Value> {
    assert!(!body.contains("PRIVATE"), "{body}");
    let events: Vec<Value> = body
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(events.iter().all(|e| e["schema"] == "yams.capture.v1"));
    assert_eq!(events[0]["event"], "start");
    assert_eq!(events[0]["protocol"], "httpflv");
    let end = events.last().unwrap();
    assert_eq!(end["event"], "end");
    let report = &events[events.len() - 2];
    assert_eq!(report["event"], "report");
    assert_eq!(report["revision"], end["revision"]);
    assert_eq!(events[1]["mode"], "initial");
    let mut last = None;
    for event in &events[1..events.len() - 2] {
        assert_eq!(event["event"], "snapshot");
        assert_eq!(event["usage"], event["boundary"]["usage"]);
        assert_eq!(event["snapshot"]["revision"], event["revision"]);
        assert_eq!(event["snapshot"]["source_id"], end["snapshot"]["source_id"]);
        let revision = event["revision"].as_u64().unwrap();
        assert!(last.is_none_or(|n| n < revision));
        if event["mode"] == "append" {
            assert_eq!(event["base_revision"], last.unwrap());
        } else {
            assert!(event["base_revision"].is_null());
        }
        last = Some(revision);
    }
    assert_eq!(last, end["revision"].as_u64());
    assert_eq!(events[events.len() - 3]["boundary"], end["boundary"]);
    assert!(end["boundary"]["end"].is_string());
    events
}

#[test]
fn follow_flushes_revisions_and_runs_one_plan_on_the_final_prefix() {
    let body = with_stream(Response::Flv, |url| {
        plan::from_stdin(
            &[
                "capture",
                url,
                "--protocol",
                "httpflv",
                "--follow",
                "--plan",
                "-",
            ],
            json!({"version":1,"queries":[
                {"id":"meta","command":"info"},
                {"id":"rows","command":"query.records"},
                {"id":"wire","command":"inspect","domain":"tx","offset":0,"explain":true},
                {"id":"bindings","command":"query.framing","limit":2}
            ]})
            .to_string(),
            0,
        )
    });
    let events = events(&body);
    let last = events.last().unwrap();
    assert_eq!(last["reason"], "eof");
    assert_eq!(last["boundary"]["end"], "completed");
    assert!(last["boundary"]["first_rejected"].is_null());
    assert_eq!(last["coverage"]["complete"], true);
    let report = &events[events.len() - 2]["data"];
    assert_eq!(report["source"]["revision"], last["revision"]);
    assert_eq!(report["schema"], "yams.run.v1");
    let wire = &report["data"]["rows"][2]["result"];
    assert_eq!(wire["source"]["capture"], last["boundary"]);
    assert_eq!(wire["source"]["snapshot"], last["snapshot"]);
    assert!(wire["data"]["rows"][0]["explanation"]["key"].is_string());
    let framing = &report["data"]["rows"][3]["result"];
    assert_eq!(framing["source"]["snapshot"], last["snapshot"]);
    assert_eq!(framing["data"]["rows"].as_array().unwrap().len(), 2);
    assert_eq!(
        report["data"]["rows"][1]["result"]["data"]["rows"]
            .as_array()
            .unwrap()
            .len(),
        10
    );
}

#[test]
fn failed_capture_retains_a_split_prefix_and_its_declaration() {
    let body = with_stream(Response::SplitPrefix, |url| {
        plan::from_stdin(
            &["capture", url, "--protocol", "httpflv", "--plan", "-"],
            json!({"version":1,"queries":[
                {"id":"origin","command":"query.framing","record":11,"declared_by":1},
                {"id":"field","command":"inspect","record":11,"layer":"all","path":"nalu_length","explain":true}
            ]}).to_string(),
            // The pull client rejects the malformed sample. The tap has
            // already received the two chunks, so the evidence survives.
            1,
        )
    });
    let report: Value = serde_json::from_str(&body).unwrap();
    let rows = &report["data"]["rows"];
    let origin = &rows[0]["result"];
    let field = &rows[1]["result"];
    assert_eq!(report["capture"]["boundary"]["end"], "failed");
    assert!(report["capture"]["boundary"]["first_rejected"].is_null());
    assert_eq!(origin["status"], "ok");
    assert_eq!(field["status"], "partial");
    assert_eq!(origin["source"]["snapshot"], report["capture"]["snapshot"]);
    assert_eq!(field["source"]["capture"], report["capture"]["boundary"]);
    let framing = &origin["data"]["rows"][0]["framing"];
    assert_eq!(field["data"]["evidence"]["framing"], *framing);
    assert_eq!(framing["declaration"]["record"], 1);
    assert_eq!(framing["shortfall"]["missing_bytes"]["value"], 60);
    let prefix = &framing["shortfall"]["prefix"];
    assert_eq!(prefix["wire_coverage"], "exact");
    let segments = prefix["wire_rx"].as_array().unwrap();
    assert_eq!(segments.len(), 2);
    assert_eq!(segments[0]["media"]["start"], prefix["media"]["start"]);
    assert_eq!(segments[0]["media"]["end"], segments[1]["media"]["start"]);
    assert_eq!(segments[1]["media"]["end"], prefix["media"]["end"]);
    for segment in segments {
        let wire = &segment["wire"];
        assert_eq!(
            wire["end"].as_u64().unwrap() - wire["start"].as_u64().unwrap(),
            2
        );
    }
    assert!(
        segments[0]["wire"]["end"].as_u64().unwrap()
            < segments[1]["wire"]["start"].as_u64().unwrap()
    );
    assert!(
        field["data"]["rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(
                |row| row["explanation"]["key"] == framing["binding"]["value"]["field"]
                    && row["explanation"]["quantity"] == "PayloadBytes"
            )
    );
}

#[test]
fn capture_limits_keep_a_partial_report_and_honor_strict_mode() {
    for strict in [false, true] {
        let result = with_stream(Response::Flv, |url| {
            let mut args = vec![
                "capture",
                url,
                "--protocol",
                "httpflv",
                "--strip-transport",
                "--max-records",
                "3",
            ];
            if strict {
                args.push("--require-complete");
            }
            json_status(&args, if strict { 5 } else { 0 })
        });
        assert!(!result.to_string().contains("PRIVATE"));
        assert!(result["diagnostics"].is_array());
        let cap = &result["capture"];
        assert_eq!(cap["reason"], "limit");
        assert_eq!(cap["boundary"]["end"], "limit");
        assert_eq!(cap["boundary"]["first_rejected"]["exceeded"], "records");
        assert_eq!(cap["usage"], cap["boundary"]["usage"]);
        assert_eq!(cap["status"], "partial");
        assert!(cap["usage"]["records"].as_u64().unwrap() <= 3);
        assert_eq!(cap["coverage"]["complete"], false);
    }
}

#[test]
fn deadline_stops_a_live_connection_and_failures_do_not_expose_the_url() {
    let live = with_stream(Response::HoldOpen, |url| {
        probe(
            &[
                "capture",
                url,
                "--protocol",
                "httpflv",
                "--duration",
                "500ms",
                "--follow",
            ],
            0,
        )
    });
    let live = events(&live);
    assert_eq!(live.last().unwrap()["reason"], "duration");
    assert_eq!(live[live.len() - 3]["summary"]["frame_count"], 10);
    let rejected = with_stream(Response::Rejected, |url| {
        probe(
            &[
                "capture",
                url,
                "--protocol",
                "httpflv",
                "--format",
                "ndjson",
            ],
            1,
        )
    });
    let rejected = events(&rejected);
    assert_eq!(rejected.last().unwrap()["reason"], "failed");
    assert_eq!(rejected.last().unwrap()["exit_code"], 1);
}

#[test]
fn malformed_capture_settings_are_rejected_before_dialing() {
    for extra in [
        vec!["--follow", "--format", "json"],
        vec!["--duration", "0s"],
        vec!["--max-bytes", "0"],
    ] {
        let mut args = vec![
            "capture",
            "http://localhost:1/PRIVATE.flv",
            "--protocol",
            "httpflv",
        ];
        args.extend(extra);
        assert!(probe(&args, 2).is_empty());
    }
    assert!(
        plan::from_stdin(
            &[
                "capture",
                "http://localhost:1/PRIVATE.flv",
                "--protocol",
                "httpflv",
                "--plan",
                "-"
            ],
            json!({"version":1,"queries":[{"id":"x","command":"capture"}]}).to_string(),
            2
        )
        .is_empty()
    );
}

// Wait for a nonempty published prefix. The server cannot finish until
// the reader observes the event, so this also verifies flushing on a pipe.
fn on_prefix(url: &str, status: i32, action: impl FnOnce(u32)) -> String {
    use std::process::Stdio;
    let mut child = Command::new(env!("CARGO_BIN_EXE_yams-probe"))
        .args([
            "capture",
            url,
            "--protocol",
            "httpflv",
            "--follow",
            "--duration",
            "5s",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let mut body = String::new();
    loop {
        let start = body.len();
        assert_ne!(reader.read_line(&mut body).unwrap(), 0, "{body}");
        let event: Value = serde_json::from_str(&body[start..]).unwrap();
        if event["summary"]["frame_count"]
            .as_u64()
            .is_some_and(|n| n > 0)
        {
            break;
        }
    }
    action(child.id());
    reader.read_to_string(&mut body).unwrap();
    let result = child.wait_with_output().unwrap();
    let stderr = String::from_utf8(result.stderr).unwrap();
    assert!(!stderr.contains("PRIVATE"), "{stderr}");
    assert_eq!(result.status.code(), Some(status), "{stderr}");
    body
}

#[test]
fn split_body_publishes_a_unique_new_revision_before_final_analysis() {
    let (tx, rx) = mpsc::sync_channel(1);
    let body = with_stream(Response::Split(rx), |url| {
        on_prefix(url, 0, |_| tx.send(()).unwrap())
    });
    let events = events(&body);
    let snapshots = &events[1..events.len() - 2];
    assert!(snapshots.len() >= 2);
    assert_eq!(snapshots.last().unwrap()["summary"]["frame_count"], 10);
    assert_eq!(events.last().unwrap()["reason"], "eof");
}

#[cfg(unix)]
#[test]
fn interrupt_delivers_the_last_snapshot_before_exiting_130() {
    let body = with_stream(Response::HoldOpen, |url| {
        on_prefix(url, 130, |id| {
            assert!(
                Command::new("kill")
                    .args(["-INT", &id.to_string()])
                    .status()
                    .unwrap()
                    .success()
            );
        })
    });
    let events = events(&body);
    let end = events.last().unwrap();
    assert_eq!(end["reason"], "interrupted");
    assert_eq!(end["exit_code"], 130);
    assert_eq!(end["coverage"]["complete"], false);
}

#[test]
fn capture_rejects_invalid_or_unrelated_certificate_pins_before_start() {
    let valid = "Af".repeat(32);
    for (protocol, url, pin, code) in [
        (
            "moq",
            "moqt://127.0.0.1:1/moq/live/PRIVATE",
            "PRIVATE",
            "capture.invalid_certificate_pin",
        ),
        (
            "moq",
            "https://127.0.0.1:1/moq/live/PRIVATE",
            &"Z".repeat(64),
            "capture.invalid_certificate_pin",
        ),
        (
            "httpflv",
            "https://127.0.0.1:1/live/PRIVATE.flv",
            &valid,
            "capture.certificate_pins_unsupported",
        ),
    ] {
        let output = Command::new(env!("CARGO_BIN_EXE_yams-probe"))
            .args([
                "capture",
                url,
                "--protocol",
                protocol,
                "--follow",
                "--cert-sha256",
                &valid,
                "--cert-sha256",
                pin,
            ])
            .output()
            .unwrap();
        let error = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(2));
        assert!(output.stdout.is_empty());
        assert!(error.contains(code), "{error}");
        assert!(!error.contains("PRIVATE") && !error.contains(&valid));
    }
}
