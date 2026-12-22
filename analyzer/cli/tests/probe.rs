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

#[test]
fn physical_bit_hit_and_two_local_paths_refer_to_the_same_field() {
    let hit = report(&["inspect", TRAIN, "--offset", "0x2E7BEB", "--bit", "1"]);
    let node = &hit["data"]["rows"][0];
    assert_eq!(node["path"], "slice_header.slice_type");
    assert_eq!(node["type"], "uint");
    assert_eq!(node["value"], 6);
    assert_eq!(node["span"]["effective_bits"], 5);
    assert_eq!(node["span"]["media_bits"], json!([24371033, 24371038]));
    let rows = report(&[
        "inspect",
        TRAIN,
        "--record",
        "453",
        "--layer",
        "all",
        "--path",
        "slice_header.slice_type",
    ])["data"]["rows"]
        .clone();
    assert_eq!(rows.as_array().unwrap().len(), 2);
    assert_eq!(rows[0]["span"]["media_bits"], rows[1]["span"]["media_bits"]);
    assert_ne!(rows[0]["span"]["bits"], rows[1]["span"]["bits"]);
    let relative = report(&[
        "inspect", TRAIN, "--record", "453", "--layer", "unit", "--byte", "1", "--bit", "1",
    ]);
    assert_eq!(relative["data"]["rows"][0]["span"], node["span"]);
    let by_time = report(&[
        "inspect",
        TRAIN,
        "--track",
        "0",
        "--time",
        "5872.533ms",
        "--path",
        "slice_header.slice_type",
    ]);
    assert_eq!(by_time["selection"]["anchor"]["Frame"], 453);
}

#[test]
fn structured_syntax_selectors_are_scoped_and_validate_before_reading() {
    let args = [
        "inspect", VP9, "--record", "1", "--layer", "unit", "--depth", "0",
    ];
    let all = report(&args);
    assert_eq!(all["data"]["layers"].as_array().unwrap().len(), 3);
    assert_eq!(all["data"]["rows"].as_array().unwrap().len(), 3);
    for (selector, id) in [("--picture", "2"), ("--display", "1")] {
        let selected = report(&[
            "inspect", VP9, selector, id, "--layer", "unit", "--limit", "1",
        ]);
        assert_eq!(selected["data"]["layers"][0]["unit_id"], 2);
        assert_eq!(selected["data"]["layers"].as_array().unwrap().len(), 1);
    }
    assert_eq!(
        report(&["inspect", "--demo", "--issue", "1", "--limit", "1"])["data"]["layers"][0]["record"],
        11
    );
    for pair in [
        &["--bit", "1"][..],
        &["--offset", "0", "--bit", "8"],
        &["--byte", "0", "--offset", "0"],
        &["--layer", "all", "--byte", "2"],
        &["--display", "1", "--record", "1"],
        &["--time", "1s", "--packet", "0"],
        &["--layer", "unknown"],
    ] {
        let mut args = vec!["inspect", "missing.mp4"];
        args.extend(pair);
        probe(&args, 2);
    }
    probe(
        &[
            "inspect",
            VP9,
            "--record",
            "1",
            "--layer",
            "unit",
            "--path",
            "no.such.field",
        ],
        2,
    );
    probe(
        &[
            "inspect", TRAIN, "--record", "453", "--offset", "0", "--layer", "unit",
        ],
        2,
    );
}

#[cfg(not(feature = "deep-analysis"))]
#[test]
fn default_build_does_not_pretend_to_have_contextual_syntax() {
    let build = report(&["capabilities", "--codec", "vp9"]);
    assert_eq!(build["data"]["codecs"][0]["deep_syntax"], "not_built");
    probe(&["inspect", VP9, "--record", "1", "--deep"], 4);
}

#[cfg(feature = "deep-analysis")]
#[test]
fn contextual_reads_follow_all_registered_backends_and_reuse_the_page() {
    let build = report(&["capabilities"]);
    for codec in build["data"]["codecs"].as_array().unwrap() {
        assert_eq!(codec["deep_syntax"], "available", "{codec}");
    }
    for (file, record, expected) in [
        ("../decode/tests/avc_cabac.h264", "2", 1),
        ("../decode/tests/translation.h265", "3", 1),
        ("../decode/tests/vp8.ivf", "0", 1),
        (VP9, "1", 2),
        ("../decode/tests/av1-tiles.ivf", "0", 3),
        (TRAIN, "452", 1),
        ("../decode/src/test_opus.flv", "1", 1),
        ("../decode/tests/audio.mp4", "1", 1),
        ("../decode/tests/audio.mp4", "3", 1),
    ] {
        let output = report(&[
            "inspect", file, "--record", record, "--layer", "all", "--deep", "--limit", "2",
        ]);
        assert_eq!(output["coverage"]["unit_reads"], expected, "{file}");
        assert!(
            output["data"]["layers"]
                .as_array()
                .unwrap()
                .iter()
                .any(|l| l["contextual"] == true),
            "{file}"
        );
        assert!(
            output["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .all(|d| d["code"] == "omitted_ranges"),
            "{file}"
        );
    }
    let page = report(&[
        "inspect",
        "../decode/tests/avc_cabac.h264",
        "--record",
        "2",
        "--deep",
        "--path",
        "cabac_bin",
        "--limit",
        "2",
    ]);
    assert_eq!(page["data"]["rows"][0]["name"], "cabac_bin");
    assert_eq!(page["data"]["next_cursor"], 2);
    let prefix = json_status(
        &[
            "inspect",
            VP9,
            "--record",
            "1",
            "--layer",
            "frame",
            "--deep",
            "--require-complete",
            "--limit",
            "2",
        ],
        5,
    );
    assert_eq!(prefix["diagnostics"][0]["code"], "omitted_ranges");
    assert_eq!(prefix["data"]["rows"].as_array().unwrap().len(), 2);
    probe(
        &["inspect", VP9, "--record", "1", "--sub-unit", "2", "--deep"],
        4,
    );
}

#[cfg(feature = "deep-analysis")]
#[test]
fn mp3_reservoir_attachment_keeps_a_local_coordinate_system() {
    let file = "../decode/tests/audio.mp4";
    let result = report(&[
        "inspect", file, "--record", "1", "--layer", "unit", "--deep", "--limit", "1",
    ]);
    let parent = &result["data"]["trees"][0];
    let child = &result["data"]["trees"][1];
    assert_eq!(child["attachment"]["label"], "Layer III main data");
    assert_eq!(child["attachment"]["domain"], "decoded");
    let rows = report(&[
        "inspect",
        file,
        "--record",
        "1",
        "--layer",
        "unit",
        "--deep",
        "--cursor",
        &parent["nodes"].to_string(),
        "--limit",
        "2",
    ]);
    assert_eq!(rows["data"]["rows"][0]["tree"], 1);
    assert!(rows["data"]["rows"][0]["span"]["media_bits"].is_null());
}

const HEVC: &str = "../decode/tests/translation.h265";

#[test]
fn candidate_slots_are_queryable_without_decoding() {
    let capabilities = report(&["capabilities", "--codec", "hevc"]);
    let video = &capabilities["data"]["codecs"][0]["video"];
    assert_eq!(video["candidate_lists"], "available");
    #[cfg(feature = "deep-analysis")]
    {
        assert_eq!(video["motion_model"], "reference_lists");
        assert_eq!(video["max_trace_depth"], 3);
        let vp9 = report(&["capabilities", "--codec", "vp9"]);
        let probes = &vp9["data"]["codecs"][0]["video"];
        assert_eq!(probes["motion_model"], "picture_slots");
        assert_eq!(probes["max_trace_depth"], 0);
    }
    #[cfg(not(feature = "deep-analysis"))]
    assert_eq!(video["frame"], "not_built");
    let result = report(&[
        "video",
        "refs",
        HEVC,
        "--record",
        "5",
        "--mode",
        "candidates",
    ]);
    let rows = result["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["reference"], 4);
    assert_eq!(rows[1]["reference"], 3);
    assert_eq!(rows[1]["slot"], 1);
    let users = report(&[
        "video",
        "refs",
        HEVC,
        "--record",
        "4",
        "--direction",
        "users",
    ]);
    assert_eq!(users["data"]["rows"][0]["record"], 5);
    probe(
        &[
            "video",
            "refs",
            VP9,
            "--record",
            "1",
            "--mode",
            "candidates",
        ],
        4,
    );
    probe(
        &["video", "frame", VP9, "--picture", "2", "--record", "1"],
        2,
    );
    probe(&["video", "pixel", HEVC, "--record", "5"], 2);
    probe(&["video", "frame", HEVC, "--record", "5", "--xy", "5,5"], 2);
    #[cfg(not(feature = "deep-analysis"))]
    probe(&["video", "pixel", HEVC, "--record", "5", "--xy", "5,5"], 4);
}

#[cfg(feature = "deep-analysis")]
#[test]
fn references_use_measured_coverage_and_keep_hidden_pictures() {
    let actual = report(&["video", "refs", HEVC, "--record", "5", "--mode", "used"]);
    let rows = actual["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["reference"], 3);
    assert_eq!(rows[0]["coverage"]["used"], 4096);
    let unused = report(&[
        "video",
        "refs",
        HEVC,
        "--record",
        "4",
        "--mode",
        "used",
        "--direction",
        "users",
    ]);
    assert_eq!(unused["data"]["rows"], json!([]));
    assert_eq!(unused["coverage"]["complete"], true);
    let users = report(&[
        "video",
        "refs",
        VP9,
        "--picture",
        "1",
        "--mode",
        "used",
        "--direction",
        "users",
    ]);
    assert_eq!(
        users["data"]["rows"][0],
        json!({"record":1,"picture":2,"reference":1,"reference_picture":1})
    );
    let inputs = report(&["video", "refs", VP9, "--display", "1", "--mode", "used"]);
    assert!(
        inputs["data"]["rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["reference_picture"] == 1)
    );
    probe(&["video", "frame", VP9, "--picture", "1"], 4);
}

#[cfg(feature = "deep-analysis")]
#[test]
fn displayed_png_pixels_and_histograms_match_and_writes_do_not_overwrite() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("frame.png");
    let args = [
        "video",
        "frame",
        VP9,
        "--display",
        "1",
        "-o",
        path.to_str().unwrap(),
    ];
    let saved = report(&args);
    assert_eq!(saved["selection"]["picture"], 2);
    let bytes = std::fs::read(&path).unwrap();
    assert_eq!(saved["data"]["png_bytes"], bytes.len());
    let image = image::load_from_memory(&bytes).unwrap().to_rgba8();
    assert_eq!(image.dimensions(), (128, 98));
    let pixel = report(&["video", "pixel", VP9, "--picture", "2", "--xy", "20,30"]);
    assert_eq!(
        pixel["data"]["preview"]["rgb"],
        json!(&image.get_pixel(20, 30).0[..3])
    );
    let counts = report(&["video", "histogram", VP9, "--display", "1"]);
    let sum = |plane: &str| {
        counts["data"][plane]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_u64().unwrap())
            .sum::<u64>()
    };
    assert_eq!(sum("y"), 128 * 98);
    assert_eq!(sum("cb"), 64 * 49);
    std::fs::write(&path, b"existing file").unwrap();
    probe(&args, 1);
    assert_eq!(std::fs::read(&path).unwrap(), b"existing file");
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    probe(
        &["video", "pixel", VP9, "--display", "1", "--xy", "128,98"],
        2,
    );
}

#[cfg(feature = "deep-analysis")]
#[test]
fn native_pixel_trace_and_cropped_partitions_are_bounded() {
    let pixel = report(&["video", "pixel", HEVC, "--record", "5", "--xy", "20,30"]);
    assert_eq!(pixel["data"]["native"]["value"], 179);
    let trace = report(&[
        "video", "trace", HEVC, "--record", "5", "--xy", "20,30", "--depth", "1",
    ]);
    let graph = &trace["data"]["graph"];
    assert_eq!(graph["schema"], "yams.pixel-dependencies.v1");
    assert_eq!(graph["nodes"][0]["value"], 179);
    assert_eq!(graph["nodes"][1]["address"]["frame"], 3);
    let block = report(&["video", "blocks", HEVC, "--record", "5", "--xy", "0,0"]);
    assert_eq!(block["data"]["rows"][0]["l0"]["slot"], 1);
    let grid = report(&[
        "video", "motion", HEVC, "--record", "5", "--limit", "2", "--cursor", "1",
    ]);
    assert_eq!(grid["data"]["rows"][0]["rect"]["x"], 4);
    assert_eq!(grid["data"]["next_cursor"], 3);
    for operation in ["blocks", "motion"] {
        let cells = report(&[
            "video",
            operation,
            VP9,
            "--display",
            "1",
            "--limit",
            "10000",
        ]);
        let mut covered = vec![0; 128 * 98];
        for row in cells["data"]["rows"].as_array().unwrap() {
            let n = |k: &str| row["rect"][k].as_u64().unwrap() as usize;
            for y in n("y")..n("y") + n("height") {
                for x in n("x")..n("x") + n("width") {
                    assert!(x < 128 && y < 98);
                    covered[128 * y + x] += 1;
                }
            }
        }
        assert!(covered.iter().all(|v| *v == 1));
    }
    let direct = json_status(
        &[
            "video",
            "trace",
            "../decode/tests/av1-tiles.ivf",
            "--record",
            "0",
            "--xy",
            "3,3",
            "--depth",
            "1",
            "--require-complete",
        ],
        5,
    );
    assert_eq!(direct["data"]["native"]["stages"][0]["name"], "CDEF");
    assert_eq!(direct["diagnostics"][0]["available_depth"], 0);
}

#[test]
fn audio_options_distinguish_unavailable_from_wrong_arguments() {
    let file = "../decode/tests/audio.mp4";
    probe(&["audio", "sample", file, "--record", "3"], 2);
    probe(
        &["audio", "frame", file, "--record", "3", "--window", "1s"],
        2,
    );
    probe(
        &["audio", "waveform", file, "--time", "1s", "--window", "2s"],
        2,
    );
    probe(
        &[
            "audio", "wav", file, "--from", "0s", "--to", "31s", "-o", "unused",
        ],
        2,
    );
    let capabilities = report(&["capabilities", "--codec", "aac"]);
    let audio = &capabilities["data"]["codecs"][0]["audio"];
    assert_eq!(audio["windows_s"], json!([1, 5, 10, 30]));
    #[cfg(not(feature = "deep-analysis"))]
    {
        assert_eq!(audio["sample"], "not_built");
        probe(&["audio", "frame", file, "--record", "3"], 4);
    }
    #[cfg(feature = "deep-analysis")]
    {
        assert_eq!(audio["sample"], "available");
        probe(&["audio", "frame", file, "--time", "0s"], 2);
        probe(
            &["audio", "sample", file, "--record", "3", "--sample", "1536"],
            2,
        );
        probe(
            &["audio", "frame", file, "--record", "3", "--channel", "255"],
            2,
        );
        probe(&["audio", "frame", HEVC, "--record", "5"], 4);
    }
}

#[cfg(feature = "deep-analysis")]
#[test]
fn native_audio_sample_regions_retain_untrimmed_coordinates_and_bit_ranges() {
    for (file, id, count, codec) in [
        (TRAIN, "452", 1024, "AAC"),
        (
            "../decode/tests/audio.mp4",
            "1",
            1152,
            "MPEG Audio Layer III",
        ),
        ("../decode/tests/audio.mp4", "3", 1536, "AC-3"),
        ("../decode/src/test_opus.flv", "1", 960, "Opus"),
    ] {
        let r = report(&[
            "audio", "sample", file, "--record", id, "--sample", "512", "--series", "--limit", "1",
        ]);
        assert_eq!(r["data"]["probe"]["title"], codec);
        assert_eq!(r["data"]["samples_per_channel"], count);
        assert!(r["data"]["value"].is_number());
        let row = &r["data"]["rows"][0];
        assert!(row["samples"]["start"].as_u64().unwrap() <= 512);
        assert!(row["samples"]["end"].as_u64().unwrap() > 512);
        let bits = &row["sources"][0]["media_bits"];
        assert!(bits["start"].as_u64().unwrap() < bits["end"].as_u64().unwrap());
        assert_eq!(r["data"]["next_cursor"], 1);
        for series in row["series"].as_array().unwrap() {
            assert_eq!(
                series["values"].as_array().unwrap().len() as u64,
                series["count"].as_u64().unwrap()
            );
        }
    }
}

#[cfg(feature = "deep-analysis")]
#[test]
fn spectrum_and_channel_plots_share_the_native_sample_clock() {
    let r = report(&[
        "audio", "spectrum", TRAIN, "--record", "452", "--limit", "3",
    ]);
    assert_eq!(r["data"]["spectrum"]["bins"], 513);
    assert_eq!(r["data"]["rows"][1]["frequency_hz"], 46.875);
    assert!(r["data"]["rows"][1]["amplitude"].is_number());
    let plot = |op: &str, cursor: &str| {
        report(&[
            "audio",
            op,
            TRAIN,
            "--time",
            "6s",
            "--window",
            "1s",
            "--track",
            "1",
            "--channel",
            "1",
            "--cursor",
            cursor,
            "--limit",
            "1",
        ])
    };
    let waveform = plot("waveform", "0");
    let window = &waveform["data"]["window"];
    assert_eq!(window["samples_per_channel"], 48000);
    assert_eq!(window["selected_samples"]["start"], 24000);
    assert_eq!(window["speaker"], "FR");
    assert_eq!(
        waveform["data"]["rows"][0]["samples"],
        json!({"start":0,"end":5})
    );
    let column = plot("spectrogram", "375");
    assert_eq!(column["data"]["window"], *window);
    assert_eq!(column["data"]["rows"][0]["samples"]["start"], 24000);
    assert_eq!(
        column["data"]["rows"][0]["levels"]
            .as_array()
            .unwrap()
            .len(),
        513
    );
    let spectrum = plot("spectrum", "1");
    assert_eq!(
        spectrum["data"]["rows"][0]["level"],
        column["data"]["rows"][0]["levels"][1]
    );
}

#[cfg(feature = "deep-analysis")]
#[test]
fn wav_is_native_float_pcm_and_keeps_the_requested_time_bounds() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("clip.wav");
    let wav = |end: &str, status: i32| {
        probe(
            &[
                "audio",
                "wav",
                TRAIN,
                "--track",
                "1",
                "--from",
                "5s",
                "--to",
                end,
                "-o",
                path.to_str().unwrap(),
                "--format",
                "json",
            ],
            status,
        )
    };
    wav("34s", 4);
    assert!(!path.exists());
    let r: Value = serde_json::from_str(&wav("8s", 0)).unwrap();
    assert_eq!(r["data"]["samples_per_channel"], 144_000);
    let bytes = std::fs::read(&path).unwrap();
    assert_eq!(bytes.len(), 58 + 144_000 * 2 * 4);
    assert_eq!(&bytes[8..12], b"WAVE");
    assert_eq!(&bytes[20..24], &[3, 0, 2, 0]);
    assert_eq!(&bytes[24..28], &48_000u32.to_le_bytes());
    let sample = report(&[
        "audio", "sample", TRAIN, "--record", "452", "--sample", "512",
    ]);
    let sample_clock = (sample["selection"]["pts_us"].as_i64().unwrap() - 5_000_000) as usize;
    let offset = 58 + 8 * ((sample_clock * 48_000 + 500_000) / 1_000_000 + 512);
    let value = f32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap());
    assert_eq!(value, sample["data"]["value"].as_f64().unwrap() as f32);
    wav("6s", 1);
    assert_eq!(bytes, std::fs::read(&path).unwrap());
}

#[test]
fn doctor_check_scope_drives_groups_severity_and_exit_code() {
    let reference = report(&["doctor", "--demo"]);
    assert_eq!(reference["diagnostic_counts"]["error_count"], 2);
    assert!(reference.get("coverage").is_none());
    let timing = json_status(
        &[
            "doctor",
            "--demo",
            "--check",
            "timing",
            "--record",
            "11",
            "--fail-on",
            "error",
        ],
        3,
    );
    assert_eq!(timing["diagnostics"][0]["id"], 1);
    assert_eq!(timing["diagnostic_groups"][0]["issue_ids"], json!([1]));
    assert_eq!(timing["diagnostic_groups"][0]["code"], "DTS_ROLLBACK");
    assert_eq!(timing["summary"]["error_count"], 1);
    assert_eq!(timing["diagnostic_counts"]["total_events"], 1);
    let clean = report(&[
        "doctor",
        "--demo",
        "--check",
        "references",
        "--fail-on",
        "warning",
    ]);
    assert_eq!(clean["diagnostics"], json!([]));
    assert_eq!(clean["diagnostic_groups"], json!([]));
    assert_eq!(clean["summary"]["error_count"], 0);
    for format in ["markdown", "text"] {
        let body = probe(
            &[
                "doctor",
                "--demo",
                "--check",
                "integrity,transport",
                "--format",
                format,
                "--verbose",
            ],
            0,
        );
        assert!(body.contains("CORRUPTED_FRAME"));
        assert!(!body.contains("DTS_ROLLBACK"));
    }
    let empty = report(&[
        "doctor",
        "--demo",
        "--records",
        "1..11",
        "--fail-on",
        "error",
    ]);
    assert_eq!(empty["diagnostic_counts"]["error_count"], 0);
    probe(&["doctor", "--demo", "--check", "timing,all"], 2);
    probe(&["doctor", "--demo", "--check", "timing,timing"], 2);
    probe(&["doctor", "--demo", "--decode-limit", "1"], 2);
    #[cfg(not(feature = "deep-analysis"))]
    probe(&["doctor", "--demo", "--decode"], 4);
}

#[cfg(feature = "deep-analysis")]
#[test]
fn doctor_checks_full_picture_records_and_preserves_real_decode_failure_locations() {
    for (file, record) in [(HEVC, "5"), (VP9, "1"), ("../decode/tests/audio.mp4", "3")] {
        let r = report(&[
            "doctor",
            file,
            "--decode",
            "--record",
            record,
            "--require-complete",
            "--fail-on",
            "error",
        ]);
        assert_eq!(r["coverage"]["decode"]["checked"], 1);
        assert_eq!(r["coverage"]["decode"]["failed"], 0);
    }
    let r = json_status(
        &[
            "doctor",
            "--demo",
            "--decode",
            "--record",
            "11",
            "--check",
            "references",
            "--fail-on",
            "error",
        ],
        3,
    );
    assert_eq!(r["diagnostics"][0]["id"], 2);
    assert_eq!(r["diagnostics"][0]["code"], "DECODE_FAILED");
    assert_eq!(r["diagnostic_groups"][0]["issue_ids"], json!([2]));
    let event = &r["coverage"]["decode"]["exceptions"][0];
    assert_eq!(event["record"], 11);
    assert_eq!(event["failed_record"], 3);
    assert_eq!(event["reason"], "avc.header");
    assert_eq!(r["coverage"]["complete"], true);
    let page = json_status(
        &[
            "doctor",
            HEVC,
            "--decode",
            "--decode-limit",
            "2",
            "--require-complete",
        ],
        5,
    );
    assert_eq!(page["coverage"]["complete"], false);
    assert_eq!(page["coverage"]["decode"]["next_record"], 5);
    assert_eq!(page["coverage"]["decode"]["budget_exceeded"], 1);
    assert_eq!(page["diagnostic_counts"]["total_events"], 0);
    probe(&["doctor", "--demo", "--record", "1", "--decode"], 4);
}

#[test]
fn extract_preview_predicts_the_tracks_and_bytes_of_the_written_clip() {
    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().join("clip.mp4");
    let path = output.to_str().unwrap();
    let planned = report(&[
        "extract",
        TRAIN,
        "--records",
        "428..571",
        "--dry-run",
        "--output",
        path,
    ]);
    assert!(!output.exists());
    let plan = &planned["data"];
    assert_eq!(plan["written"], false);
    assert_eq!(plan["output"]["start"], 310);
    assert_eq!(plan["output"]["end_inclusive"], 570);
    assert_eq!(plan["output"]["tracks"][0]["records"], 102);
    assert_eq!(plan["output"]["tracks"][1]["records"], 159);
    assert_eq!(plan["config_count"], 2);
    assert!(plan["file_bytes"].is_null());
    let written = report(&[
        "extract", TRAIN, "--start", "428", "--end", "570", "-o", path,
    ]);
    assert_eq!(written["data"]["output"], plan["output"]);
    assert_eq!(
        written["data"]["file_bytes"],
        std::fs::metadata(&output).unwrap().len()
    );
    assert!(
        written["data"]["file_bytes"].as_u64().unwrap()
            > plan["source_sample_bytes"].as_u64().unwrap()
    );
    let actual = report(&["info", path]);
    for (i, count) in [(0, 102), (1, 159)] {
        assert_eq!(actual["data"]["tracks"][i]["indexed_samples"], count);
    }
    let before = std::fs::read(&output).unwrap();
    probe(&["extract", TRAIN, "--records", "428..571", "-o", path], 1);
    assert_eq!(std::fs::read(&output).unwrap(), before);
}

#[test]
fn extract_time_bounds_and_damaged_record_policy_are_explicit() {
    let timed = report(&["extract", TRAIN, "--from", "5s", "--to", "6s", "--dry-run"]);
    assert_eq!(timed["selection"]["clock"], "pts");
    assert_eq!(timed["data"]["matched_timed_records"], 77);
    assert_eq!(timed["data"]["additional_records"], 76);
    let audio = report(&[
        "extract",
        TRAIN,
        "--records",
        "428..571",
        "--audio-track",
        "1",
        "--dry-run",
    ]);
    assert_eq!(
        audio["data"]["output"]["tracks"].as_array().unwrap().len(),
        1
    );
    assert_eq!(audio["data"]["output"]["tracks"][0]["records"], 87);
    assert_eq!(audio["data"]["snapped"], false);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("example.flv");
    let args = [
        "extract",
        "--demo",
        "--records",
        "3..12",
        "-o",
        path.to_str().unwrap(),
    ];
    let strict = json_status(&[&args[..], &["--require-complete"]].concat(), 5);
    assert_eq!(strict["data"]["first_damaged"], 11);
    assert_eq!(strict["data"]["written"], false);
    assert!(!path.exists());
    let written = report(&args);
    assert_eq!(written["data"]["written"], true);
    assert_eq!(written["data"]["file_bytes"], strict["data"]["file_bytes"]);
    assert_eq!(
        written["data"]["file_bytes"],
        std::fs::metadata(path).unwrap().len()
    );
    probe(
        &["extract", HEVC, "--from", "0s", "--to", "1s", "--dry-run"],
        4,
    );
    probe(
        &[
            "extract",
            TRAIN,
            "--dry-run",
            "--video-track",
            "1",
            "--records",
            "2..20",
        ],
        2,
    );
    probe(&["extract", TRAIN, "--records", "2..20"], 2);
    probe(
        &[
            "extract",
            TRAIN,
            "--dry-run",
            "--from",
            "0s",
            "--to",
            "1s",
            "--records",
            "2..20",
        ],
        2,
    );
    probe(
        &["extract", TRAIN, "--dry-run", "--start", "9", "--end", "1"],
        2,
    );
}

#[test]
fn compare_preserves_inventory_clocks_record_ids_and_unmatched_rows() {
    let streams = report(&["compare", "streams", TRAIN, HEVC]);
    assert_eq!(streams["source"]["left"]["format"], "Mp4");
    assert_eq!(streams["data"]["rows"][0]["status"], "changed");
    assert_eq!(streams["data"]["rows"][1]["status"], "left_only");
    for axis in ["pts", "dts", "record"] {
        let r = report(&[
            "compare",
            "timing",
            TRAIN,
            TRAIN,
            "--left-track",
            "0",
            "--records",
            "450..457",
            "--align",
            axis,
            "--limit",
            "1",
        ]);
        let row = &r["data"]["rows"][0];
        assert_eq!(row["left"]["record"], 451);
        assert_eq!(row["right"]["record"], 451);
        assert_eq!(row["alignment"]["axis"], axis);
        assert_eq!(row["alignment"]["delta"], 0);
        assert_eq!(r["data"]["next_cursor"], 1);
    }
    let r = json_status(
        &[
            "compare",
            "timing",
            TRAIN,
            "../decode/tests/audio.mp4",
            "--left-track",
            "1",
            "--right-track",
            "0",
            "--records",
            "452..453",
            "--tolerance",
            "100us",
            "--require-complete",
        ],
        5,
    );
    let row = &r["data"]["rows"][0];
    assert!(row["right"].is_null());
    assert_eq!(row["alignment"]["reason"], "outside_tolerance");
    assert!(row["alignment"]["delta"].as_i64().unwrap() < 0);
    probe(
        &["compare", "timing", TRAIN, TRAIN, "--align", "arrival"],
        4,
    );
    probe(&["compare", "timing", HEVC, HEVC, "--align", "pts"], 4);
    probe(
        &[
            "compare",
            "timing",
            TRAIN,
            "../decode/tests/audio.mp4",
            "--track",
            "1",
        ],
        2,
    );
    probe(
        &[
            "compare",
            "timing",
            HEVC,
            HEVC,
            "--align",
            "record",
            "--tolerance",
            "5ms",
        ],
        2,
    );
}

#[test]
fn compare_conditional_syntax_uses_paths_with_independent_origins() {
    let fields = |path: &str| {
        report(&[
            "compare",
            "fields",
            TRAIN,
            "--left-record",
            "453",
            "--right-record",
            "451",
            "--layer",
            "unit",
            "--path",
            path,
        ])
    };
    let r = fields("slice_header.slice_type");
    let row = &r["data"]["rows"][0];
    assert_eq!(row["key"]["layer"], "CodecUnit");
    assert_eq!(row["status"], "changed");
    assert_eq!(row["left"]["value"], 6);
    assert_eq!(row["right"]["value"], 5);
    assert_ne!(
        row["left"]["span"]["media_bits"],
        row["right"]["span"]["media_bits"]
    );
    let only = fields("slice_header.direct_spatial_mv_pred_flag");
    assert_eq!(only["data"]["counts"]["left_only"], 1);
    assert!(only["data"]["rows"][0]["right"].is_null());
    let identical = report(&[
        "compare",
        "fields",
        TRAIN,
        TRAIN,
        "--left-record",
        "453",
        "--layer",
        "unit",
        "--path",
        "slice_type",
        "--changes-only",
    ]);
    assert_eq!(identical["data"]["counts"]["equal"], 1);
    assert_eq!(identical["data"]["rows"], json!([]));
    assert_eq!(identical["selection"]["right_record"], 453);
    probe(
        &[
            "compare",
            "fields",
            TRAIN,
            "--left-record",
            "453",
            "--right-record",
            "451",
            "--path",
            "absent",
        ],
        2,
    );
    probe(&["compare", "fields", TRAIN, "--left-record", "453"], 2);
}

#[cfg(feature = "deep-analysis")]
#[test]
fn decoded_comparisons_measure_each_plane_and_never_resample() {
    let r = report(&[
        "compare",
        "frames",
        HEVC,
        "--left-record",
        "3",
        "--right-record",
        "4",
    ]);
    assert_eq!(r["data"]["measurement"], "preview_u8");
    let plane = &r["data"]["rows"][0];
    assert_eq!(plane["difference"]["samples"], 4096);
    assert_eq!(plane["difference"]["changed"], 1806);
    assert_eq!(r["data"]["rows"][1]["difference"]["changed"], 0);
    let r = report(&[
        "compare", "audio", TRAIN, TRAIN, "--from", "5s", "--to", "5.03s",
    ]);
    assert_eq!(r["data"]["measurement"], "native_f32");
    assert_eq!(r["data"]["rows"][1]["difference"]["samples"], 1440);
    assert_eq!(r["data"]["rows"][1]["difference"]["rms"], 0.);
    probe(
        &[
            "compare",
            "frames",
            HEVC,
            VP9,
            "--left-record",
            "3",
            "--right-record",
            "1",
        ],
        4,
    );
    probe(
        &[
            "compare",
            "audio",
            "../decode/tests/audio.mp4",
            "--left-track",
            "0",
            "--right-track",
            "1",
            "--from",
            "0s",
            "--to",
            "20ms",
        ],
        4,
    );
}

#[cfg(not(feature = "deep-analysis"))]
#[test]
fn compare_respects_decoder_feature() {
    probe(
        &[
            "compare",
            "frames",
            HEVC,
            "--left-record",
            "3",
            "--right-record",
            "4",
        ],
        4,
    );
    probe(
        &[
            "compare", "audio", TRAIN, TRAIN, "--from", "5s", "--to", "5.03s",
        ],
        4,
    );
}
