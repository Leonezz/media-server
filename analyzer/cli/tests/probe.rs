//! Public CLI contract. Invoke the real executable so exit status, stderr,
//! format negotiation and argument conflicts are part of each assertion.
use std::process::Command;

use serde_json::{Value, json};

const TRAIN: &str = "../../landing/media/analyzer/train-passage.mp4";
const VP9: &str = "../decode/tests/vp9-refs.ivf";
const RAW: &str = "../decode/tests/changing.h264";

fn probe(args: &[&str], status: i32) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_yams-probe"))
        .args(args)
        .output()
        .unwrap();
    let stderr = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(status), "{args:?} {stderr}");
    assert!(!stderr.contains("PRIVATE"), "{stderr}");
    if status == 0 {
        assert!(stderr.is_empty(), "{stderr}");
    }
    String::from_utf8(out.stdout).unwrap()
}

fn json_status(args: &[&str], status: i32) -> Value {
    let mut args = args.to_vec();
    args.extend(["--format", "json"]);
    serde_json::from_str(&probe(&args, status)).unwrap()
}

fn report(args: &[&str]) -> Value {
    json_status(args, 0)
}

#[test]
fn discovery_matches_the_installed_registries_and_source_inventory() {
    let build = report(&["capabilities"]);
    let data = &build["data"];
    let readers = analyzer_inputs::detect::readers()
        .formats()
        .map(|f| json!(f.id))
        .collect::<Vec<_>>();
    let protocols = analyzer_live::available_protocols()
        .map(|p| json!(p.id))
        .collect::<Vec<_>>();
    for (name, expected) in [("readers", readers), ("protocols", protocols)] {
        assert_eq!(
            data[name]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| c["id"].clone())
                .collect::<Vec<_>>(),
            expected
        );
    }
    let installed = analyzer_inputs::codecs::available().count();
    assert_eq!(data["codecs"].as_array().unwrap().len(), installed);
    assert_eq!(data["local_manifests"], json!(["m3u8", "mpd"]));
    let av1 = report(&["capabilities", "--codec", "AV1"]);
    assert_eq!(av1["data"]["codecs"][0]["views"][0]["key"], "av1-pictures");
    let file = report(&["capabilities", TRAIN, "--record", "453"]);
    assert_eq!(file["data"]["tracks"].as_array().unwrap().len(), 1);
    assert_eq!(file["data"]["tracks"][0]["source_track_id"], 1);
    assert_eq!(file["data"]["record"]["track"], 0);
    let info = report(&["info", TRAIN, "--verbose", "--track", "1"]);
    assert_eq!(info["data"]["counts"]["records"], 927);
    assert_eq!(info["data"]["tracks"][0]["sample_rate"], 48000);
    assert_eq!(info["data"]["tracks"][0]["track"], 1);
    assert_eq!(info["data"]["tracks"][0]["source_track_id"], 2);
    probe(
        &["capabilities", TRAIN, "--record", "453", "--track", "1"],
        2,
    );
    probe(&["capabilities", "--codec", "unknown"], 4);
}

#[test]
fn predicates_projection_and_cursor_compose_on_matching_rows() {
    let args = [
        "query",
        "records",
        "--demo",
        "--where",
        r#"frame.type == "key" && frame.has_issue == false"#,
        "--select",
        "frame.type,frame.dts,packet.count",
        "--limit",
        "1",
    ];
    let first = report(&args);
    assert_eq!(first["schema"], "yams.query.v1");
    assert_eq!(first["data"]["next_cursor"], 1);
    assert_eq!(
        first["data"]["rows"],
        json!([{"record":3,"frame.type":"key","frame.dts":0,"packet.count":1}])
    );
    let mut args = args.to_vec();
    args.extend(["--cursor", "1", "--format", "ndjson"]);
    let events: Vec<Value> = probe(&args, 0)
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["data"]["record"], 14);
    assert_eq!(events[1]["event"], "end");
    assert!(events[1]["next_cursor"].is_null());
    let fields = report(&["query", "fields"]);
    assert!(
        fields["data"]["rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["key"] == "packet.count")
    );
}

#[test]
fn syntax_values_and_unavailable_fields_are_distinguishable() {
    let result = report(&[
        "query",
        "records",
        TRAIN,
        "--record",
        "453",
        "--select",
        "syntax.unit[0].nal_unit_type,syntax.slice_header.slice_type",
    ]);
    assert_eq!(result["data"]["rows"][0]["syntax.unit[0].nal_unit_type"], 1);
    assert_eq!(
        result["data"]["rows"][0]["syntax.slice_header.slice_type"],
        6
    );
    let missing = json_status(
        &[
            "query",
            "records",
            "--demo",
            "--record",
            "1",
            "--select",
            "syntax.unit[500].missing",
            "--require-complete",
        ],
        5,
    );
    assert_eq!(missing["coverage"]["complete"], false);
    assert_eq!(
        missing["data"]["rows"][0]["field_status"]["syntax.unit[500].missing"],
        "missing"
    );
    for flag in ["--record", "--frame"] {
        assert!(
            probe(&["inspect", "--demo", flag, "1", "--layer", "1"], 0)
                .contains("AVCProfileIndication")
        );
    }
}

#[test]
fn no_synthetic_clocks_and_half_open_windows() {
    let raw = report(&[
        "query",
        "records",
        RAW,
        "--record",
        "0",
        "--select",
        "frame.pts,frame.dts,frame.cts",
    ]);
    for key in ["frame.pts", "frame.dts", "frame.cts"] {
        assert!(raw["data"]["rows"][0][key].is_null());
    }
    let no_clock = report(&["query", "records", RAW, "--where", "frame.dts == 0"]);
    assert_eq!(no_clock["data"]["rows"], json!([]));
    probe(&["query", "timing", RAW, "--from", "1s"], 4);
    probe(
        &[
            "query", "timing", TRAIN, "--from", "0s", "--clock", "arrival",
        ],
        4,
    );
    let timed = report(&[
        "query",
        "timing",
        TRAIN,
        "--records",
        "450..454",
        "--track",
        "0",
        "--from",
        "5.872533s",
        "--to",
        "5872534us",
    ]);
    let rows = timed["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["record"], 453);
    assert_eq!(rows[0]["pts_us"], 5_872_533);
    assert_eq!(rows[0]["clock"]["denominator"], 1_000_000_000);
    assert!(rows[0]["arrival_us"].is_null());
    let end = report(&[
        "query",
        "timing",
        TRAIN,
        "--records",
        "452..453",
        "--track",
        "0",
    ]);
    assert_eq!(end["data"]["rows"], json!([]));
}

#[test]
fn hidden_picture_display_and_unit_ids_keep_their_own_namespaces() {
    let rows = |kind| report(&["query", kind, VP9, "--record", "1"])["data"]["rows"].clone();
    let pictures = rows("pictures");
    assert_eq!(pictures.as_array().unwrap().len(), 2);
    assert!(pictures[0]["display"].is_null());
    assert_eq!(pictures[1]["display"], 1);
    assert_eq!(rows("displays")[0]["picture"], pictures[1]["picture"]);
    assert_eq!(rows("units")[0]["sub_unit"], 0);
    assert_eq!(rows("units")[0]["unit_id"], 1);
    probe(&["query", "pictures", TRAIN], 4);
    assert_eq!(
        report(&["query", "gops", TRAIN])["data"]["rows"]
            .as_array()
            .unwrap()
            .len(),
        6
    );
    assert_eq!(
        report(&["query", "configs", TRAIN])["data"]["rows"][1]["track"],
        1
    );
    for entity in ["tracks", "packets", "transport", "signaling"] {
        assert!(report(&["query", entity, "--demo"])["data"]["rows"].is_array());
    }
}

#[test]
fn quality_gate_preserves_the_doctor_schema_and_report() {
    let old = report(&["doctor", "--demo"]);
    let gated = json_status(&["doctor", "--demo", "--fail-on", "error"], 3);
    assert_eq!(old, gated);
    assert!(
        gated["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["code"] == "DTS_ROLLBACK")
    );
    report(&["doctor", TRAIN, "--fail-on", "warning"]);
    let issues = report(&["query", "issues", "--demo", "--code", "DTS_ROLLBACK"]);
    assert_eq!(issues["data"]["rows"][0]["record"], 11);
}

#[test]
fn invalid_selectors_are_rejected_before_opening_the_input() {
    for extra in [
        &["--record", "0", "--records", "1..2"][..],
        &["--records", "2..2"],
        &["--clock", "dts"],
        &["--to", "1s", "--from", "1s"],
        &["--from", "1.1234567s"],
        &["--from", "9999999999999999999999s"],
        &["--select", "frame.nope"],
        &["--select", "frame.type,frame.type"],
        &["--limit", "0"],
        &["--where", "frame.typo == true"],
        &["--where", r#"frame.type == "PRIVATE"#],
        &["--demo"],
        &["--code", "DTS_ROLLBACK"],
    ] {
        let mut args = vec!["query", "records", "missing.mp4"];
        args.extend(extra);
        assert!(probe(&args, 2).is_empty());
    }
}
