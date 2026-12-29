use std::{
    io::{BufRead, BufReader, ErrorKind, Read, Write},
    net::TcpListener,
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

use analyzer_inputs::{ExportRange, Inputs, demo, export_sample_bytes};

use super::*;

#[path = "../../../live/src/tests/rtsp_fixture.rs"]
mod rtsp;

enum Response {
    Flv,
    Wire(Vec<u8>),
    HoldOpen,
    Split(mpsc::Receiver<()>),
    Rejected,
}

fn clean_flv() -> Vec<u8> {
    let input = Inputs::from_bytes("sample.flv", demo::build_demo_flv_bytes(), None).unwrap();
    export_sample_bytes(
        &input,
        ExportRange {
            start_frame: 0,
            end_frame: 9,
            snap_to_gop_idr: false,
        },
    )
    .unwrap()
    .into()
}

fn with_stream<T>(response: Response, run: impl FnOnce(&str) -> T) -> T {
    // Prepare the fixture before the client's capture deadline starts.
    let bytes = match &response {
        Response::Wire(_) | Response::Rejected => Vec::new(),
        Response::Flv | Response::HoldOpen | Response::Split(_) => clean_flv(),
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
        if let Response::Wire(raw) = response {
            stream.write_all(&raw).unwrap();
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
        assert_eq!(
            event["summary"]["live_source"],
            json!({"protocol":"httpflv","transport":"http","delivery":"ordered","container":"Flv"})
        );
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
fn capture_plans_can_correlate_parameter_changes_in_one_snapshot() {
    let body = with_stream(Response::Flv, |url| {
        plan::from_stdin(
            &["capture", url, "--protocol", "httpflv", "--plan", "-"],
            json!({"version":1,"queries":[
                {"id":"declarations","command":"query.parameters"},
                {"id":"changes","command":"query.parameter-changes"},
                {"id":"consumers","command":"query.units"}
            ]})
            .to_string(),
            0,
        )
    });
    let report: Value = serde_json::from_str(&body).unwrap();
    let steps = report["data"]["rows"].as_array().unwrap();
    assert_eq!(steps.len(), 3);
    for step in steps {
        assert_eq!(step["exit_code"], 0);
        let result = &step["result"];
        assert_eq!(result["source"]["snapshot"], report["capture"]["snapshot"]);
        assert!(
            !result["data"]["rows"].as_array().unwrap().is_empty(),
            "{}",
            step["id"]
        );
    }
}

fn rtsp_plan(
    sdp: &'static str,
    send: impl FnOnce(&mut std::net::TcpStream) + Send + 'static,
    delivery: Option<&str>,
    status: i32,
) -> Value {
    let (url, peer) = rtsp::interleaved_peer(sdp, 1, send);
    let mut args = vec!["capture", &url, "--plan", "-"];
    if let Some(mode) = delivery {
        args.extend(["--delivery", mode]);
    }
    let body = plan::from_stdin(
        &args,
        json!({"version":1,"queries":[
            {"id":"frames","command":"query.records"},
            {"id":"parameters","command":"query.parameters"},
            {"id":"consumers","command":"query.parameters","declared_by":0},
            {"id":"changes","command":"query.parameter-changes"},
            {"id":"units","command":"query.units"},
            {"id":"configs","command":"query.configs"},
            {"id":"queue","command":"query.transport","queue_frame_seq":1},
            {"id":"transport","command":"query.transport"},
            {"id":"signaling","command":"query.signaling"},
            {"id":"selected","command":"query.transport","negotiation":1,"track_key":0},
            {"id":"others","command":"query.transport","negotiation":1,"track_key":1},
            {"id":"missing","command":"query.transport","negotiation":2},
            {"id":"packets","command":"query.packets"}
        ]})
        .to_string(),
        status,
    );
    peer.join().unwrap();
    let report: Value = serde_json::from_str(&body).unwrap();
    let mut results = json!({});
    for step in report["data"]["rows"].as_array().unwrap() {
        assert_eq!(step["exit_code"], 0, "{}", step["id"]);
        let result = &step["result"];
        assert_eq!(
            result["source"]["live_source"]["delivery"],
            delivery.unwrap_or("ordered")
        );
        results[step["id"].as_str().unwrap()] = result.clone();
    }
    results
}

#[test]
fn rtsp_capture_plans_distinguish_negotiated_sources_from_datagrams() {
    let results = rtsp_plan(
        rtsp::FULL,
        |socket| {
            rtsp::send(socket, 7, 1, 100, true, rtsp::IDR);
            rtsp::send(socket, 7, 2, 200, true, rtsp::IDR);
        },
        Some("ordered"),
        0,
    );
    let negotiated = json!({"kind":"negotiated"});
    for key in ["parameters", "consumers", "changes"] {
        let rows = results[key]["data"]["rows"].as_array().unwrap();
        assert!(!rows.is_empty());
        assert!(
            rows.iter().all(|r| r["rtp_parameter_source"] == negotiated),
            "{key}: {rows:?}"
        );
    }
    assert_eq!(
        results["frames"]["data"]["rows"][0]["rtp_parameter_record"]["kind"],
        "negotiated"
    );
    assert_eq!(results["queue"]["data"]["rows"], json!([]));
    // This CLI subprocess opened exactly one session and installed its first track.
    let descriptions = results["signaling"]["data"]["rows"].as_array().unwrap();
    let remote = descriptions
        .iter()
        .find(|r| r["rtp_negotiation"] == 1)
        .unwrap();
    let rows = results["selected"]["data"]["rows"].as_array().unwrap();
    let full = results["transport"]["data"]["rows"].as_array().unwrap();
    let selected: Vec<_> = full
        .iter()
        .filter(|r| r.get("rtp_binding").is_some())
        .collect();
    assert_eq!(json!(selected), json!(rows));
    assert_eq!(results["selected"]["selection"]["track_key"], 0);
    assert_eq!(results["selected"]["selection"]["negotiation"], 1);
    assert_eq!(results["others"]["data"]["rows"], json!([]));
    assert_eq!(results["missing"]["data"]["rows"], json!([]));
    let (commit, decisions) = rows.split_first().expect("configuration commit");
    let track = &commit["rtp_track"];
    assert_eq!(track["primary"]["payload_type"], 96);
    assert_eq!(
        track["primary"]["rtpmap"],
        json!({"kind":"attribute","index":0})
    );
    assert_eq!(track["primary"]["fmtp_index"], 1);
    assert_eq!(track["codec"]["name"], "H264");
    assert_eq!(track["clock_rate"], 90_000);
    assert_eq!(decisions.len(), 2);
    for decision in decisions {
        assert_eq!(decision["rtp"]["decision"]["kind"], "admission");
        assert_eq!(
            decision["rtp_binding"],
            json!({
                "configuration": {"state":"unique","id":commit["transport"]},
                "remote_sdp": {"state":"unique","id":remote["signaling"]},
            })
        );
    }
}

#[test]
fn strict_record_queries_only_require_evidence_projected_on_the_page() {
    let (url, peer) = rtsp::interleaved_peer(rtsp::AVC, 1, rtsp::gap);
    let body = plan::from_stdin(
        &[
            "capture",
            &url,
            "--delivery",
            "live",
            "--plan",
            "-",
            "--require-complete",
        ],
        json!({"version":1,"queries":[
            {"id":"prefix","command":"query.records","limit":2},
            {"id":"gap","command":"query.records","record":3},
            {"id":"projected","command":"query.records","record":3,"select":["frame.type"]},
            {"id":"after","command":"query.records","cursor":3,"limit":1}
        ]})
        .to_string(),
        5,
    );
    peer.join().unwrap();
    let report: Value = serde_json::from_str(&body).unwrap();
    let steps = &report["data"]["rows"];
    assert_eq!(steps[0]["result"]["data"]["next_cursor"], 2);
    assert_eq!(
        steps[0]["result"]["coverage"]["rtp_parameter_records"]["incomplete"],
        0
    );
    assert!(
        steps[2]["result"]["coverage"]
            .get("rtp_parameter_records")
            .is_none()
    );
    assert_eq!(steps[0]["exit_code"], 0);
    assert_eq!(steps[2]["exit_code"], 0);
    assert!(
        steps[2]["result"]["data"]["rows"][0]
            .get("rtp_parameter_record")
            .is_none()
    );
    for index in [1, 3] {
        let step = &steps[index];
        assert_eq!(step["exit_code"], 5);
        assert_eq!(step["status"], "partial");
        let result = &step["result"];
        assert_eq!(result["coverage"]["complete"], false);
        assert_eq!(
            result["coverage"]["rtp_parameter_records"],
            json!({
                "scope":"page", "rows":1, "incomplete":1
            })
        );
        assert_eq!(
            result["diagnostics"][0],
            json!({
                "code":"parameter_evidence_incomplete", "scope":"page", "rows":1
            })
        );
        assert_eq!(result["data"]["rows"][0]["record"], 3);
    }
}

#[test]
fn rtsp_capture_plans_keep_exact_source_gaps_across_live_recovery() {
    let ordered = rtsp_plan(rtsp::AVC, rtsp::gap, None, 1);
    assert_eq!(
        ordered["frames"]["data"]["rows"].as_array().unwrap().len(),
        2
    );
    assert_eq!(
        ordered["parameters"]["coverage"]["parameters"]["capture_incomplete"],
        true
    );
    assert_eq!(ordered["queue"]["data"]["rows"], json!([]));
    let live = rtsp_plan(rtsp::AVC, rtsp::gap, Some("live"), 0);
    let frames = live["frames"]["data"]["rows"].as_array().unwrap();
    assert_eq!(frames.len(), 5);
    let coverage = &live["parameters"]["coverage"]["parameters"];
    assert_eq!(coverage["capture_incomplete"], false);
    assert_eq!(coverage["first_unobserved_record"], 2);
    assert_eq!(
        frames[2]["rtp_parameter_record"]["delivery"]["incomplete"],
        true
    );
    let refresh = &frames[3]["rtp_parameter_record"];
    assert_eq!(refresh["epoch"], 1);
    assert_eq!(
        refresh["parameters"][0]["source"],
        json!({"kind":"before_gap"})
    );
    let packet = live["packets"]["data"]["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|p| p["sequence"] == 7)
        .unwrap();
    let source =
        json!({"kind":"packets", "packet_nal":0, "packets":[packet["packet"]], "incomplete":false});
    assert_eq!(refresh["parameters"][1]["source"], source);
    for key in ["parameters", "changes"] {
        let row = live[key]["data"]["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["record"] == 3)
            .unwrap();
        assert_eq!(row["rtp_parameter_source"], source);
    }
    let queue = live["queue"]["data"]["rows"].as_array().unwrap();
    assert!(!queue.is_empty());
    assert!(queue.iter().all(|r| r["queue_role"].is_string()));
}

fn failed_capture(raw: Vec<u8>) -> Value {
    let body = with_stream(Response::Wire(raw), |url| {
        plan::from_stdin(
            &["capture", url, "--protocol", "httpflv", "--plan", "-"],
            json!({"version":1,"queries":[
                {"id":"origin","command":"query.framing","record":11,"declared_by":1},
                {"id":"field","command":"inspect","record":11,"layer":"all","path":"nalu_length","explain":true}
            ]}).to_string(),
            // The tap retained the bytes before the client rejected the sample.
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
    assert!(
        field["data"]["rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(
                |row| row["explanation"]["key"] == framing["binding"]["value"]["field"]
                    && row["explanation"]["quantity"] == "PayloadBytes"
                    && row["explanation"]["length_bound"]["progress"]
                        == json!({"kind":"short_by","bytes":60})
            )
    );
    field["data"]["evidence"].clone()
}

#[test]
fn failed_capture_preserves_the_prefix_across_every_http_partition() {
    let bytes = demo::build_demo_flv_bytes();
    let start = bytes
        .windows(8)
        .position(|w| w == b"\0\0\0\x40\x41\x9a\xee\xff")
        .unwrap();
    let mut fingerprints = None;
    // Each of the three boundaries inside the four-byte length can split
    // an HTTP chunk. Compute the expected RX positions as the server writes.
    for mask in 0..8 {
        let mut raw = b"HTTP/1.1 200 OK\r\nContent-Type: video/x-flv\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n".to_vec();
        let mut expected = Vec::new();
        let mut from = 0;
        let cuts = (0..3)
            .filter(|bit| mask & (1 << bit) != 0)
            .map(|bit| start + bit + 1);
        for to in cuts.chain([bytes.len()]) {
            write!(&mut raw, "{:X}\r\n", to - from).unwrap();
            let media = from.max(start)..to.min(start + 4);
            let wire_start = raw.len() + (media.start - from);
            expected.push((media.clone(), wire_start..wire_start + media.len()));
            raw.extend_from_slice(&bytes[from..to]);
            raw.extend_from_slice(b"\r\n");
            from = to;
        }
        raw.extend_from_slice(b"0\r\n\r\n");
        let evidence = failed_capture(raw);
        let hashes = &evidence["input_records"];
        assert_eq!(hashes.as_array().unwrap().len(), 2);
        assert_eq!(fingerprints.get_or_insert_with(|| hashes.clone()), hashes);
        let prefix = &evidence["framing"]["shortfall"]["prefix"];
        assert_eq!(prefix["wire_coverage"], "exact");
        assert_eq!(prefix["media"], json!(start..start + 4));
        let segments = prefix["wire_rx"].as_array().unwrap();
        assert_eq!(segments.len(), expected.len());
        for (segment, (media, wire)) in segments.iter().zip(expected) {
            assert_eq!(segment["media"], json!(media), "partition {mask:03b}");
            assert_eq!(segment["wire"], json!(wire), "partition {mask:03b}");
        }
    }
}

#[test]
fn the_last_tag_distinguishes_exact_budget_rejection_and_truncation() {
    // With transport stripped, the ten tags and FLV envelope are the
    // entire budget. The last PreviousTagSize excludes its own four bytes.
    let bytes = clean_flv();
    let size = bytes.len();
    let last = u32::from_be_bytes(bytes[size - 4..].try_into().unwrap()) as usize + 4;
    let capture = |response, max_bytes: usize, max_records: usize, exit| {
        with_stream(response, |url| {
            json_status(
                &[
                    "capture",
                    url,
                    "--protocol",
                    "httpflv",
                    "--strip-transport",
                    "--max-bytes",
                    &max_bytes.to_string(),
                    "--max-records",
                    &max_records.to_string(),
                    "--require-complete",
                ],
                exit,
            )
        })
    };
    for (max_bytes, max_records, exceeded) in [
        (size, 10, None),
        (size - 1, 10, Some("bytes")),
        (size, 9, Some("records")),
        (size - 1, 9, Some("both")),
    ] {
        let exit = if exceeded.is_some() { 5 } else { 0 };
        let result = capture(Response::Flv, max_bytes, max_records, exit);
        assert_eq!(result["summary"]["format"], "Flv");
        assert_eq!(
            result["summary"]["live_source"],
            json!({"protocol":"httpflv","transport":"http","delivery":"ordered","container":"Flv"})
        );
        let boundary = &result["capture"]["boundary"];
        let usage = &boundary["usage"];
        assert_eq!(boundary["accepted_inputs"], usage["records"]);
        if let Some(reason) = exceeded {
            assert_eq!(boundary["end"], "limit");
            assert_eq!(usage["records"], 9);
            assert_eq!(usage["bytes"], size - last);
            assert_eq!(
                boundary["first_rejected"],
                json!({"input":"transport","exceeded":reason,"records":1,"bytes":last})
            );
        } else {
            assert_eq!(boundary["end"], "completed");
            assert_eq!(usage["records"], 10);
            assert_eq!(usage["bytes"], size);
            assert!(boundary["first_rejected"].is_null());
        }
    }

    // Deliver a complete HTTP body with the last byte of PreviousTagSize
    // missing. The retained prefix is identical to the limit cases above.
    let mut raw = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: video/x-flv\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        size - 1
    )
    .into_bytes();
    raw.extend_from_slice(&bytes[..size - 1]);
    let result = capture(Response::Wire(raw), size, 10, 1);
    let boundary = &result["capture"]["boundary"];
    assert_eq!(boundary["end"], "failed");
    assert_eq!(boundary["usage"]["records"], 9);
    assert_eq!(boundary["usage"]["bytes"], size - last);
    assert!(boundary["first_rejected"].is_null());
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
        vec!["--delivery", "live"],
        vec!["--delivery", "invalid"],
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
