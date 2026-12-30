use super::*;

#[test]
fn av2_operating_point_exposes_its_carrier_without_rewriting_skipped_records() {
    let file = "../../codec/av2/tests/data/avm-mlayer-tip.obu";
    let flag = "--av2-operating-point";
    let point = "0:0:0";
    let source = serde_json::json!({"xlayer_id":0,"ops_id":0,"op_index":0});
    for kind in ["pictures", "displays"] {
        let q = report(&["query", kind, file, flag, point]);
        assert_eq!(q["source"]["av2_operating_point"], source);
        let rows = q["data"]["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 3);
        for (row, record) in rows.iter().zip([4, 7, 10]) {
            assert_eq!(row["record"], record);
            assert_eq!(
                row["av2_operating_point_set"],
                serde_json::json!({"unit_id":2,"record":2})
            );
        }
    }
    // M1 uses a different reference snapshot. Excluding it from decode must
    // preserve its context when inspecting the original frame header.
    for n in ["8", "11"] {
        let all = report(&["inspect", file, "--record", n]);
        let chosen = report(&["inspect", file, "--record", n, flag, point]);
        assert_eq!(all["data"], chosen["data"]);
        assert!(
            chosen["data"]["rows"]
                .as_array()
                .unwrap()
                .iter()
                .any(|row| row["path"]
                    == "open_bitstream_unit.frame_header_info.resolved_order_hint")
        );
    }
    for (opt, side, other) in [
        ("--right-av2-operating-point", "right", "left"),
        ("--left-av2-operating-point", "left", "right"),
    ] {
        let cmp = report(&["compare", "streams", file, file, opt, point]);
        assert_eq!(cmp["source"][side]["av2_operating_point"], source);
        assert!(cmp["source"][other].get("av2_operating_point").is_none());
    }
    #[cfg(feature = "deep-analysis")]
    {
        let pixel = |idx: &str, opts: &[&str]| {
            report(
                &[
                    &["video", "pixel", file, "--display", idx, "--xy", "5,5"][..],
                    opts,
                ]
                .concat(),
            )
        };
        for (i, j) in [("0", "0"), ("1", "2"), ("2", "4")] {
            assert_eq!(
                pixel(i, &[flag, point])["data"]["samples"],
                pixel(j, &[])["data"]["samples"]
            );
        }
    }
}

#[test]
fn av2_operating_point_distinguishes_bad_requests_from_missing_or_unavailable_points() {
    let file = "../../codec/av2/tests/data/avm-mlayer-tip.obu";
    let flag = "--av2-operating-point";
    for value in [
        "", "0:0", "0:0:", "0:+0:1", "32:1:0", "0:16:0", "0:0:7", "0:0:1:0",
    ] {
        probe(&["info", file, flag, value], 2);
    }

    for args in [
        &["info", "--demo", flag, "0:0:0"][..],
        &["info", file, flag, "0:0:0", flag, "0:0:0"],
        &["info", file, "--init", file, flag, "0:0:0"],
        &["info", file, flag, "0:0:0", "--vvc-operating-point", "0:0"],
        &[
            "compare",
            "streams",
            file,
            "--right-av2-operating-point",
            "0:0:0",
        ],
    ] {
        probe(args, 2);
    }
    for point in ["0:0:1", "1:0:0", "0:1:0"] {
        probe(&["info", file, flag, point], 1);
    }
    probe(
        &["info", "../../codec/vvc/tests/vtm-ols.vvc", flag, "0:0:0"],
        1,
    );
}

#[test]
fn av2_complete_stream_keeps_the_release_separate_from_the_anchor_record() {
    let file = "../../codec/av2/tests/data/avm-order-resize.obu";
    let flag = "--av2-complete-stream";
    let cut = report(&["query", "displays", file]);
    assert!(cut["source"].get("av2_complete_stream").is_none());
    let whole = report(&["query", "displays", file, flag]);
    assert_eq!(whole["source"]["av2_complete_stream"], true);
    let rows = whole["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[..3], *cut["data"]["rows"].as_array().unwrap());
    assert_eq!(rows[3]["release"], "end_of_bitstream");
    assert_eq!(rows[3]["picture"], 2);
    assert_eq!(rows[3]["record"], 9);
    assert_ne!(rows[3]["origin_record"], rows[3]["record"]);
    assert_eq!(rows[3]["explicit_redisplay"], false);
    assert!(rows[3]["pts_us"].is_null());
    let inspect = report(&["inspect", file, flag, "--display", "3"]);
    assert_eq!(inspect["selection"]["release"], "end_of_bitstream");
    let text = probe(&["inspect", file, flag, "--display", "3"], 0);
    assert!(
        text.contains("Display #3 · end of bitstream · anchor record #9"),
        "{text}"
    );
    #[cfg(feature = "deep-analysis")]
    {
        let pixel =
            |pick, value| report(&["video", "pixel", file, flag, pick, value, "--xy", "1,1"]);
        let tail = pixel("--display", "3");
        assert_eq!(tail["selection"]["release"], "end_of_bitstream");
        assert_eq!(
            tail["data"]["samples"],
            pixel("--picture", "2")["data"]["samples"]
        );
    }
    let sides = report(&[
        "compare",
        "streams",
        file,
        file,
        "--right-av2-complete-stream",
    ]);
    assert!(sides["source"]["left"].get("av2_complete_stream").is_none());
    assert_eq!(sides["source"]["right"]["av2_complete_stream"], true);
    for args in [
        &["info", file, flag, flag][..],
        &["info", "--demo", flag],
        &["info", file, flag, "--vvc-operating-point", "0:0"],
        &["info", file, flag, "--init", file],
        &["compare", "streams", file, "--right-av2-complete-stream"],
    ] {
        probe(args, 2);
    }

    probe(&["info", VP9, flag], 1);
}

#[test]
fn complete_av2_mp4_preserves_already_released_displays_and_is_scoped_to_one_side() {
    let file = "../inputs/tests/av2-alpha-svt.mp4";
    let cut = report(&["query", "displays", file]);
    let whole = report(&["query", "displays", file, "--av2-complete-stream"]);
    assert_eq!(whole["source"]["av2_complete_stream"], true);
    assert_eq!(whole["data"]["rows"], cut["data"]["rows"]);
    let comparison = report(&[
        "compare",
        "timing",
        file,
        file,
        "--right-av2-complete-stream",
    ]);
    assert!(
        comparison["source"]["left"]
            .get("av2_complete_stream")
            .is_none()
    );
    assert_eq!(comparison["source"]["right"]["av2_complete_stream"], true);
    assert_eq!(comparison["data"]["rows"].as_array().unwrap().len(), 3);
}

#[test]
fn av2_split_mp4_applies_stream_options_to_the_paired_source_on_each_side() {
    use analyzer_inputs::demo::{Av2SampleEntryKind, build_av2_mp4};
    let dir = tempfile::tempdir().unwrap();
    let init = dir.path().join("init.mp4");
    let media = dir.path().join("media.m4s");
    let (init, media) = (init.to_str().unwrap(), media.to_str().unwrap());
    for kind in [Av2SampleEntryKind::Av02, Av2SampleEntryKind::Au02] {
        let bytes = build_av2_mp4(kind, true);
        let split = bytes.windows(4).position(|w| w == b"moof").unwrap() - 4;
        std::fs::write(init, &bytes[..split]).unwrap();
        std::fs::write(media, &bytes[split..]).unwrap();
        let q = report(&[
            "query",
            "displays",
            media,
            "--init",
            init,
            "--av2-complete-stream",
        ]);
        assert_eq!(q["source"]["av2_complete_stream"], true);
        assert_eq!(q["data"]["rows"].as_array().unwrap().len(), 3);
        for (flag, selected, other) in [
            ("--left-av2-complete-stream", "left", "right"),
            ("--right-av2-complete-stream", "right", "left"),
        ] {
            let q = report(&[
                "compare",
                "timing",
                media,
                media,
                "--left-init",
                init,
                "--right-init",
                init,
                flag,
            ]);
            assert_eq!(q["source"][selected]["av2_complete_stream"], true);
            assert!(q["source"][other].get("av2_complete_stream").is_none());
            assert_eq!(q["data"]["rows"].as_array().unwrap().len(), 3);
        }
        // This stream has no OPS. The request must reach the selected reader.
        probe(
            &[
                "info",
                media,
                "--init",
                init,
                "--av2-operating-point",
                "0:0:0",
            ],
            1,
        );
        probe(&["info", init, "--init", media, "--av2-complete-stream"], 2);
        probe(
            &[
                "info",
                init,
                "--init",
                media,
                "--av2-operating-point",
                "0:0:0",
            ],
            2,
        );
    }
}

#[test]
fn av2_pictures_retain_independent_extended_layers_with_the_same_embedded_id() {
    let file = "../../codec/av2/tests/data/avm-x-restart.obu";
    let pictures = report(&["query", "pictures", file]);
    let rows = pictures["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 8);
    for (row, x) in rows.iter().zip([0, 1, 0, 1, 0, 0, 1, 0]) {
        assert_eq!(row["extended"], x);
        assert_eq!(row["spatial"], 0);
        assert_eq!(row["temporal"], 0);
    }
}

#[test]
fn vvc_operating_point_selects_pictures_without_renumbering_source_records() {
    let file = "../../codec/vvc/tests/vtm-ols.vvc";
    assert!(
        report(&["info", file])["source"]
            .get("vvc_operating_point")
            .is_none()
    );
    let defaults = report(&["query", "pictures", file]);
    let first = &defaults["data"]["rows"][0];
    assert_eq!(first["vvc_operating_point"]["ols_index"], 0);
    assert_eq!(first["poc_lsb"], 0);
    let units = report(&["query", "units", file]);
    let rows = &units["data"]["rows"];
    assert_eq!(rows[1]["vvc_projection"], "rewritten");
    assert_eq!(rows[7]["vvc_projection"], "original");
    assert_eq!(rows[13]["vvc_projection"], "excluded");
    let alt = report(&["query", "units", file, "--vvc-operating-point", "1:0"]);
    let other = &alt["data"]["rows"];
    assert_eq!(other[7]["vvc_projection"], "excluded");
    assert_eq!(other[13]["vvc_projection"], "original");
    for id in [1, 7, 13] {
        assert_eq!(rows[id]["range"], other[id]["range"]);
    }
    for (point, index, layer, records) in [("0:0", 0, 0, [7, 16, 21]), ("1:0", 1, 3, [13, 18, 23])]
    {
        let selected = report(&["query", "pictures", file, "--vvc-operating-point", point]);
        assert_eq!(
            selected["source"]["vvc_operating_point"],
            json!({"ols_index":index, "highest_tid":0})
        );
        let rows = selected["data"]["rows"].as_array().unwrap();
        assert_eq!(rows.len(), records.len());
        for (row, id) in rows.iter().zip(records) {
            assert_eq!(row["record"], id);
            assert_eq!(row["spatial"], layer);
            assert_eq!(row["vvc_htid_plus1"], 1);
            assert_eq!(
                row["vvc_operating_point"],
                selected["source"]["vvc_operating_point"]
            );
        }
    }
    let temporal = report(&[
        "query",
        "pictures",
        "../../codec/vvc/tests/vvenc-b.vvc",
        "--vvc-operating-point=0:3",
    ]);
    let rows = temporal["data"]["rows"].as_array().unwrap();
    assert_eq!(
        rows.iter()
            .map(|p| p["temporal"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        [0, 3, 3]
    );
    let comparison = report(&[
        "compare",
        "streams",
        file,
        file,
        "--left-vvc-operating-point",
        "0:0",
        "--right-vvc-operating-point",
        "1:0",
    ]);
    for (side, index) in [("left", 0), ("right", 1)] {
        assert_eq!(
            comparison["source"][side]["vvc_operating_point"]["ols_index"],
            index
        );
    }
    let text = probe(&["info", file, "--vvc-operating-point", "1:0"], 0);
    assert!(text.contains("[OLS 1 / HTID 0]"), "{text}");
}

#[test]
fn vvc_operating_point_rejects_bad_syntax_unavailable_layers_and_unrelated_inputs() {
    let file = "../../codec/vvc/tests/vtm-ols.vvc";
    for value in ["", "1", "+1:0", "257:0", "0:7", "0:1:2"] {
        probe(&["info", file, "--vvc-operating-point", value], 2);
    }
    for args in [
        &["info", "--demo", "--vvc-operating-point", "1:0"][..],
        &["info", file, "--init", file, "--vvc-operating-point", "1:0"],
        &[
            "info",
            file,
            "--vvc-operating-point",
            "1:0",
            "--vvc-operating-point",
            "0:0",
        ],
        &["capabilities", "--vvc-operating-point", "0:0"],
        &[
            "compare",
            "streams",
            file,
            "--right-vvc-operating-point",
            "1:0",
        ],
    ] {
        probe(args, 2);
    }
    probe(&["info", file, "--vvc-operating-point", "2:0"], 1);
    probe(
        &[
            "info",
            "../../codec/vvc/tests/vvenc-b.vvc",
            "--vvc-operating-point",
            "0:1",
        ],
        1,
    );
    let out = Command::new(env!("CARGO_BIN_EXE_yams-probe"))
        .args([
            "info",
            "../inputs/tests/svt-av2.ivf",
            "--vvc-operating-point",
            "0:0",
        ])
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    assert!(String::from_utf8_lossy(&out.stderr).contains("Annex B VVC"));
}

#[test]
fn vvc_capabilities_distinguish_the_producer_from_the_default_preview() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("switch.vvc");
    let path = file.to_str().unwrap();
    let read = |name: &str| std::fs::read(format!("../../codec/vvc/tests/vtm-{name}.vvc")).unwrap();
    let cases = [
        // A valid producer releases five displays. The last belongs to an unreplayable group.
        (
            [read("spatial"), read("grouped")].concat(),
            "40",
            4,
            3,
            17,
            true,
        ),
        // The hidden producer releases a valid picture from the previous sequence.
        (
            [reordered_vvc_ols(), read("ilrp")].concat(),
            "31",
            2,
            2,
            21,
            false,
        ),
    ];
    for (bytes, id, display, picture, origin, own) in cases {
        std::fs::write(&file, bytes).unwrap();
        let caps = report(&["capabilities", path, "--record", id]);
        let record = &caps["data"]["record"];
        let preview = &record["preview"];
        assert_eq!(preview["display"], display);
        assert_eq!(preview["picture"], picture);
        assert_eq!(preview["origin_record"], origin);
        assert_eq!(preview["record"], record["record"]);
        assert!(preview["pts_us"].is_null());
        let status = |supported| {
            if !cfg!(feature = "deep-analysis") {
                "not_built"
            } else if supported {
                "available"
            } else {
                "unsupported_configuration"
            }
        };
        assert_eq!(record["decode"], status(own));
        assert_eq!(preview["status"], status(!own));
        #[cfg(feature = "deep-analysis")]
        if own {
            probe(&["video", "frame", path, "--record", id], 4);
            let doc = report(&[
                "doctor",
                path,
                "--record",
                id,
                "--decode",
                "--require-complete",
            ]);
            assert_eq!(doc["coverage"]["decode"]["checked"], 1);
        } else {
            let r = report(&["video", "frame", path, "--record", id, "--require-complete"]);
            assert_eq!(r["selection"]["origin_record"], origin);
            assert_eq!(r["data"]["frame"]["picture_hash"]["status"], "verified");
            let doc = report(&["doctor", path, "--record", id, "--decode"]);
            let coverage = &doc["coverage"]["decode"];
            assert_eq!(coverage["unavailable"], 1);
            assert_eq!(coverage["exceptions"][0]["reason"], record["decode"]);
        }
    }
}

#[test]
fn packet_inspection_binds_the_prefix_to_its_enclosing_sample() {
    // The mdat's first frame and the sample at this offset are different.
    for (file, offset, length) in [
        ("../display-source/tests/support/hlg-main10.mp4", 209, 85),
        ("../decode/tests/paff-samples.mp4", 868, 561),
    ] {
        let inspect = |selector| {
            let result = report(&[
                "inspect",
                file,
                selector,
                "2",
                "--layer",
                "container",
                "--offset",
                &offset.to_string(),
                "--explain",
            ]);
            let row = &result["data"]["rows"][0];
            assert_eq!(
                row["span"]["media_bits"],
                json!([offset * 8, (offset + 4) * 8])
            );
            assert_eq!(row["value"], length);
            row["explanation"]["prefix_width"].clone()
        };
        let expected = inspect("--record");
        assert_eq!(expected["value"], 4);
        assert_eq!(expected["origin"]["kind"], "description");
        assert_eq!(expected["origin"]["id"]["entry"], 1);
        assert_eq!(inspect("--packet"), expected);
    }
}

#[test]
fn vvc_default_preview_reports_the_last_display_clock_instead_of_the_release_pts() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("reordered.ts");
    std::fs::write(
        &path,
        analyzer_inputs::demo::build_reordered_vvc_ts(0, false),
    )
    .unwrap();
    let path = path.to_str().unwrap();
    let r = report(&["capabilities", path, "--record", "12"]);
    let record = &r["data"]["record"];
    assert_eq!(record["displays"], 6);
    let preview = &record["preview"];
    assert_eq!(preview["display"], 11);
    assert_eq!(preview["picture"], 8);
    assert_eq!(preview["origin_record"], 9);
    assert_eq!(preview["pts_us"], 635_066);
    #[cfg(feature = "deep-analysis")]
    {
        let frame = report(&[
            "video",
            "frame",
            path,
            "--record",
            "12",
            "--require-complete",
        ]);
        for key in ["record", "track", "picture", "display", "origin_record"] {
            assert_eq!(preview[key], frame["selection"][key]);
        }
    }
}

#[test]
fn vvc_and_av2_expose_source_fields_picture_boundaries_and_linked_preview_status() {
    for (file, codec, count, units, samples, displays, record, field, value, bits, document) in [
        (
            "../inputs/tests/vtm.vvc",
            "vvc",
            13,
            13,
            3,
            3,
            "1",
            "sps_pic_width_max_in_luma_samples",
            128,
            [155, 170],
            "ITU-T H.266",
        ),
        (
            "../inputs/tests/svt-av2.ivf",
            "av2",
            2,
            7,
            2,
            3,
            "0",
            "max_frame_width_minus_1",
            127,
            [418, 425],
            "AV2",
        ),
    ] {
        let info = report(&["info", file]);
        let data = &info["data"];
        assert_eq!(data["counts"]["records"], count);
        assert_eq!(data["counts"]["units"], units);
        assert_eq!(data["counts"]["pictures"], 3);
        assert_eq!(data["counts"]["displays"], displays);
        assert_eq!(data["tracks"][0]["codec"], codec);
        assert_eq!(data["tracks"][0]["indexed_samples"], samples);
        assert_eq!(data["tracks"][0]["presentation_index"], true);
        assert_eq!(data["tracks"][0]["width"], 128);
        assert_eq!(data["tracks"][0]["height"], 96);
        assert_eq!(data["clocks"]["pts"], codec == "av2");
        assert_eq!(data["clocks"]["dts"], false);
        let caps = report(&["capabilities", file, "--codec", codec, "--record", record]);
        let track = &caps["data"]["tracks"][0];
        assert_eq!(track["capabilities"]["syntax_inspectable"], true);
        assert_eq!(track["capabilities"]["preview_compatible"], true);
        assert_eq!(
            track["decode"],
            if cfg!(feature = "deep-analysis") {
                "available"
            } else {
                "not_built"
            }
        );
        if codec == "vvc" {
            // The selected record is an SPS, not a picture.
            assert_eq!(caps["data"]["record"]["decode"], "not_applicable");
        } else {
            assert_eq!(caps["data"]["record"]["decode"], track["decode"]);
        }
        let inspect = report(&[
            "inspect",
            file,
            "--record",
            record,
            "--layer",
            "unit",
            "--path",
            field,
            "--explain",
        ]);
        let row = &inspect["data"]["rows"][0];
        assert_eq!(row["value"], value, "{inspect}");
        assert_eq!(row["span"]["media_bits"], json!(bits));
        assert!(
            row["explanation"]["summary"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
        );
        assert!(
            row["explanation"]["sources"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s["document"] == document)
        );
    }
}

#[test]
fn av2_ivf_record_clock_is_not_a_frame_or_display_clock() {
    let file = "../inputs/tests/svt-av2.ivf";
    let rows = |kind| report(&["query", kind, file, "--record", "1"])["data"]["rows"].clone();
    let pictures = rows("pictures");
    assert_eq!(pictures.as_array().unwrap().len(), 2);
    assert_eq!(pictures[0]["unit_ids"], json!([4]));
    assert_eq!(pictures[1]["unit_ids"], json!([6]));
    assert_eq!(pictures[0]["output"], "implicit");
    assert_eq!(pictures[1]["output"], "immediate");
    assert_eq!(pictures[0]["display"], 2);
    assert_eq!(pictures[1]["display"], 1);
    let displays = rows("displays");
    assert_eq!(displays.as_array().unwrap().len(), 2);
    for (index, picture) in [2, 1].into_iter().enumerate() {
        let event = &displays[index];
        assert_eq!(event["display"], index + 1);
        assert_eq!(event["picture"], picture);
        assert_eq!(event["action"], pictures[1]["action"]);
        assert_eq!(event["record"], 1);
        assert_eq!(event["origin_record"], 1);
        assert!(event["pts_us"].is_null());
    }
    assert_ne!(pictures[0]["action"], pictures[1]["action"]);
    let timing = rows("timing");
    assert_eq!(timing[0]["clock"]["ticks"], 1);
    assert!(timing[0]["dts_us"].is_null());
    let timed = report(&["query", "displays", file, "--from", "0s"]);
    assert_eq!(timed["data"]["rows"], json!([]));
    let vvc = report(&[
        "query",
        "pictures",
        "../inputs/tests/vtm.vvc",
        "--record",
        "5",
    ]);
    assert_eq!(vvc["data"]["rows"][0]["output"], "immediate");
    assert_eq!(vvc["data"]["rows"][0]["display"], 0);
    let text = probe(&["inspect", file, "--record", "1"], 0);
    let immediate = "Display #1 · trigger record #1 · picture #2";
    let implicit = "Display #2 · trigger record #1 · picture #1";
    assert_eq!(text.matches(immediate).count(), 1, "{text}");
    assert_eq!(text.matches(implicit).count(), 1, "{text}");
    assert!(text.find(immediate) < text.find(implicit));
    assert!(!text.contains("Implicit output pending"), "{text}");
    assert!(!text.contains("Hidden picture"), "{text}");
    for (selector, id, expected, other) in [
        ("--picture", "1", implicit, immediate),
        ("--picture", "2", immediate, implicit),
        ("--display", "1", immediate, implicit),
        ("--display", "2", implicit, immediate),
    ] {
        let text = probe(&["inspect", file, selector, id], 0);
        assert!(text.contains(expected), "{text}");
        assert!(!text.contains(other), "{text}");
        assert!(!text.contains("Implicit output pending"), "{text}");
    }
    #[cfg(not(feature = "deep-analysis"))]
    {
        probe(&["video", "frame", file, "--picture", "1"], 4);
        probe(&["video", "frame", file, "--display", "2"], 4);
    }
    let text = probe(&["inspect", "../inputs/tests/vtm.vvc", "--record", "5"], 0);
    assert!(
        text.contains("Display #0 · trigger record #5 · picture #0"),
        "{text}"
    );
    // Inspecting a picture selects its own OBU. Both display events
    // select the OBU that triggered output, while keeping distinct IDs.
    for (selector, id, unit) in [
        ("--picture", "1", 4),
        ("--picture", "2", 6),
        ("--display", "1", 6),
        ("--display", "2", 6),
    ] {
        let selected = report(&[
            "inspect", file, selector, id, "--layer", "unit", "--limit", "1",
        ]);
        let layers = selected["data"]["layers"].as_array().unwrap();
        assert_eq!(layers.len(), 1);
        assert_eq!(layers[0]["unit_id"], unit);
        assert_eq!(
            selected["selection"][&selector[2..]],
            id.parse::<u32>().unwrap()
        );
    }
}

#[test]
fn av2_redisplay_does_not_steal_the_implicit_output_link_of_the_same_picture() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("repeat.ivf");
    let file = path.to_str().unwrap();
    for (hint, explicit, implicit) in [(1, 1, 2), (3, 2, 1)] {
        std::fs::write(&path, analyzer_inputs::demo::build_av2_repeat_ivf(hint)).unwrap();
        let pictures = report(&["query", "pictures", file]);
        assert_eq!(pictures["data"]["rows"][1]["display"], implicit);
        let caps = report(&["capabilities", file, "--record", "2"]);
        let preview = &caps["data"]["record"]["preview"];
        assert_eq!(preview["display"], 2);
        assert_eq!(preview["origin_record"], 1);
        assert!(preview["pts_us"].is_null());
        assert_eq!(
            preview["status"],
            if cfg!(feature = "deep-analysis") {
                "available"
            } else {
                "not_built"
            }
        );
        let events = report(&["query", "displays", file, "--record", "2"]);
        let rows = events["data"]["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        for (i, event) in rows.iter().enumerate() {
            assert_eq!(event["display"], i + 1);
            assert_eq!(event["explicit_redisplay"], i + 1 == explicit);
            assert_eq!(event["action"], rows[0]["action"]);
            assert_eq!(event["picture"], 1);
            assert_eq!(event["origin_record"], 1);
            assert!(event["pts_us"].is_null());
        }
        let producer = probe(&["inspect", file, "--picture", "1"], 0);
        assert!(
            producer.contains(&format!("Display #{implicit} · trigger record #2")),
            "{producer}"
        );
        assert!(
            !producer.contains(&format!("Display #{explicit} · trigger record #2")),
            "{producer}"
        );
        let trigger = probe(&["inspect", file, "--record", "2"], 0);
        for id in 1..=2 {
            assert_eq!(
                trigger
                    .matches(&format!("Display #{id} · trigger record #2"))
                    .count(),
                1,
                "{trigger}"
            );
        }
        #[cfg(feature = "deep-analysis")]
        for (flag, id) in [("--display", "1"), ("--display", "2"), ("--record", "2")] {
            let frame = report(&["video", "pixel", file, flag, id, "--xy", "0,0"]);
            let selection = &frame["selection"];
            assert_eq!(selection["display"], id.parse::<u32>().unwrap());
            assert_eq!(selection["record"], 2);
            assert_eq!(selection["origin_record"], 1);
            if flag == "--display" {
                assert_eq!(selection["action"], rows[0]["action"]);
            } else {
                assert_eq!(selection["display"], preview["display"]);
            }
            assert_eq!(frame["data"]["samples"]["y"], 72);
            assert!(frame["data"]["frame"]["pts_us"].is_null());
        }
    }
}

#[test]
fn av2_implicit_output_needs_a_trigger_and_keeps_its_original_record() {
    let dir = tempfile::tempdir().unwrap();
    let raw = dir.path().join("source.av2");
    let path = raw.to_str().unwrap();
    let ivf = include_bytes!("../../../inputs/tests/svt-av2.ivf");
    // First two complete temporal units, with order hints 0 and 2.
    std::fs::write(&raw, [&ivf[44..286], &ivf[298..530]].concat()).unwrap();
    let pictures = report(&["query", "pictures", path, "--record", "4"]);
    assert_eq!(pictures["data"]["rows"][0]["output"], "implicit");
    assert!(pictures["data"]["rows"][0]["display"].is_null());
    let pending = probe(&["inspect", path, "--picture", "1"], 0);
    assert!(
        pending.contains("Implicit output pending for picture #1"),
        "{pending}"
    );
    // The order-hint-1 picture triggers itself and then the waiting picture.
    std::fs::write(&raw, [&ivf[44..286], &ivf[298..]].concat()).unwrap();
    let pictures = report(&["query", "pictures", path, "--record", "4"]);
    assert_eq!(pictures["data"]["rows"][0]["display"], 2);
    let at_origin = report(&["query", "displays", path, "--record", "4"]);
    assert_eq!(at_origin["data"]["rows"], json!([]));
    let displays = report(&["query", "displays", path, "--record", "6"]);
    let events = displays["data"]["rows"].as_array().unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[1]["display"], 2);
    assert_eq!(events[1]["picture"], 1);
    assert_eq!(events[1]["record"], 6);
    assert_eq!(events[1]["origin_record"], 4);
    assert_eq!(events[1]["action"], events[0]["action"]);
    assert!(events[1]["pts_us"].is_null());
    let text = probe(&["inspect", path, "--display", "2"], 0);
    assert!(
        text.contains("Display #2 · trigger record #6 · picture #1 from record #4"),
        "{text}"
    );
}

#[test]
fn av2_pending_picture_can_trigger_earlier_displays() {
    let dir = tempfile::tempdir().unwrap();
    let raw = dir.path().join("overwritten.av2");
    let path = raw.to_str().unwrap();
    let ivf = include_bytes!("../../../inputs/tests/svt-av2.ivf");
    let mut bytes = ivf[44..286].to_vec();
    // Regular intra-only TUs with implicit output. Order hint / refresh
    // slot pairs 2/4, 3/5, 6/4 cause both earlier pictures to be released.
    // Include the complete intra header (base_q_idx 124) and a short tile.
    for [hint, refresh] in [[0x0b, 0x03], [0x0f, 0x43], [0x1b, 0x03]] {
        bytes.extend_from_slice(&[1, 8, 8, 0x1c, 0xe4, hint, refresh, 0xe0, 0, 0, 0xb0]);
    }
    std::fs::write(&raw, bytes).unwrap();
    let pending = "Implicit output pending for picture #3 from record #8";
    let picture = probe(&["inspect", path, "--picture", "3"], 0);
    assert!(picture.contains(pending), "{picture}");
    assert!(!picture.contains("Display #"), "{picture}");
    let record = probe(&["inspect", path, "--record", "8"], 0);
    assert!(record.contains(pending), "{record}");
    for id in [1, 2] {
        let display = format!("Display #{id} · trigger record #8 · picture #{id}");
        assert_eq!(record.matches(&display).count(), 1, "{record}");
    }
}

#[test]
fn av2_selected_annex_b_preflight_matches_the_stream_and_leaves_source_copy_intact() {
    let temp = tempfile::tempdir().unwrap();
    let input = "../../codec/av2/tests/data/avm-mlayer-tip.obu";
    let original = std::fs::read(input).unwrap();
    let output = temp.path().join("point.obu");
    let path = output.to_str().unwrap();
    let with = |records, destination, extra: &[&'static str]| {
        [
            "extract",
            input,
            "--records",
            records,
            "--av2-operating-point",
            "0:0:0",
            "-o",
            destination,
        ]
        .into_iter()
        .chain(extra.iter().copied())
        .collect::<Vec<_>>()
    };
    let selected = ["--av2-complete-stream", "--av2-annex-b"];
    probe(&with("0..12", path, &["--av2-annex-b"]), 2);
    probe(
        &with(
            "0..12",
            path,
            &[
                "--av2-complete-stream",
                "--av2-annex-b",
                "--video-track",
                "0",
            ],
        ),
        2,
    );
    probe(&with("1..12", path, &selected), 2);
    let mut dry = with("0..12", path, &selected);
    dry.push("--dry-run");
    let plan = report(&dry);
    assert!(!output.exists());
    let data = &plan["data"];
    assert_eq!(data["output"]["format"], "av2-annex-b");
    assert_eq!(data["file_bytes"], 97);
    assert_eq!(data["first_picture"], 4);
    assert_eq!(data["remux"], false);
    let written = report(&with("0..12", path, &selected));
    assert_eq!(written["data"]["output"], data["output"]);
    assert_eq!(written["data"]["file_bytes"], data["file_bytes"]);
    assert_eq!(
        std::fs::read(path).unwrap(),
        [&original[..74], &original[86..100], &original[113..122]].concat()
    );
    let reopened = report(&["query", "displays", path, "--av2-complete-stream"]);
    assert_eq!(reopened["data"]["rows"].as_array().unwrap().len(), 3);
    let copy = temp.path().join("all.obu");
    report(&with(
        "0..12",
        copy.to_str().unwrap(),
        &["--av2-complete-stream"],
    ));
    assert_eq!(std::fs::read(copy).unwrap(), original);
}

#[test]
fn av2_selected_annex_b_accepts_only_independent_intervals_of_complete_units() {
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("restart.obu");
    let output = temp.path().join("point.obu");
    let tip = include_bytes!("../../../../codec/av2/tests/data/avm-mlayer-tip.obu");
    std::fs::write(&input, [&tip[..86], &tip[..]].concat()).unwrap();
    let args = |records| {
        [
            "extract",
            input.to_str().unwrap(),
            "--records",
            records,
            "--av2-operating-point",
            "0:0:0",
            "--av2-complete-stream",
            "-o",
            output.to_str().unwrap(),
        ]
    };
    let selected = |records| [&args(records)[..], &["--av2-annex-b"]].concat();
    // Neither an incomplete final TU nor the middle of an opening TU
    // can be made independent by snapping to an earlier record.
    for range in ["6..14", "7..18", "12..18"] {
        probe(&selected(range), 2);
        probe(&[&selected(range)[..], &["--dry-run"]].concat(), 2);
        assert!(!output.exists());
    }
    let expected = [&tip[..74], &tip[86..100], &tip[113..122]].concat();
    for (range, last, bytes) in [("6..15", 14, 88), ("6..18", 17, 97)] {
        let request = selected(range);
        let plan = report(&[&request[..], &["--dry-run"]].concat());
        assert!(!output.exists());
        let actual = report(&request);
        for result in [&plan, &actual] {
            let data = &result["data"];
            assert_eq!(data["output"]["start"], 6);
            assert_eq!(data["output"]["end_inclusive"], last);
            assert_eq!(data["first_picture"], 10);
            assert_eq!(data["snapped"], false);
            assert_eq!(data["file_bytes"], bytes);
        }
        assert_eq!(std::fs::read(&output).unwrap(), expected[..bytes]);
        std::fs::remove_file(&output).unwrap();
    }
    // Byte-for-byte extraction still requires the complete source.
    probe(&args("6..18"), 2);
    assert!(!output.exists());
}

#[test]
fn av2_selected_annex_b_checks_embedded_opacity_before_creating_a_file() {
    use analyzer_core::presentation::AuxiliaryPlane;
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("depth.mp4");
    let output = dir.path().join("point.obu");
    std::fs::write(
        &input,
        analyzer_inputs::demo::build_av2_auxiliary_mp4(AuxiliaryPlane::Depth),
    )
    .unwrap();
    let args = |file, records| {
        [
            "extract",
            file,
            "--records",
            records,
            "--video-track",
            "0",
            "--av2-operating-point",
            "0:0:0",
            "--av2-complete-stream",
            "--av2-annex-b",
            "-o",
            output.to_str().unwrap(),
        ]
    };
    let alpha = "../inputs/tests/av2-alpha-embedded.mp4";
    probe(&args(alpha, "0..4"), 2);
    let file = input.to_str().unwrap();
    probe(&args(file, "2..4"), 2);
    let full = args(file, "0..4");
    let plan = report(&[&full[..], &["--dry-run"]].concat());
    assert!(!output.exists());
    let written = report(&full);
    assert_eq!(written["data"]["file_bytes"], plan["data"]["file_bytes"]);
    assert_eq!(
        written["data"]["file_bytes"],
        output.metadata().unwrap().len()
    );
    assert_eq!(written["data"]["output"]["records"], 3);
    assert_eq!(written["data"]["output"]["tracks"][0]["track"], 0);
    let reopened = report(&[
        "query",
        "displays",
        output.to_str().unwrap(),
        "--av2-complete-stream",
    ]);
    assert_eq!(reopened["data"]["rows"].as_array().unwrap().len(), 3);
}

#[test]
fn av2_annex_b_preflights_the_selected_track_and_reopens_the_written_stream() {
    use analyzer_inputs::demo::{Av2SampleEntryKind::*, build_av2_mp4};

    let temp = tempfile::tempdir().unwrap();
    let ivf = include_bytes!("../../../inputs/tests/svt-av2.ivf");
    let elementary = [&ivf[44..286], &ivf[298..]].concat();
    for (kind, fragmented) in [(Av02, false), (Au02, true)] {
        let file = temp.path().join("source.mp4");
        std::fs::write(&file, build_av2_mp4(kind, fragmented)).unwrap();
        let out = temp.path().join(format!("{kind:?}.av2"));
        let path = out.to_str().unwrap();
        let input = file.to_str().unwrap();
        let args = [
            "extract",
            input,
            "--av2-annex-b",
            "--from",
            "0ms",
            "--to",
            "120ms",
            "--clock",
            "dts",
            "-o",
            path,
        ];
        let with = |extra: &[&'static str]| {
            args.iter()
                .copied()
                .chain(extra.iter().copied())
                .collect::<Vec<_>>()
        };
        let plan = report(&with(&["--dry-run"]));
        assert!(!out.exists());
        let plan = &plan["data"];
        assert_eq!(plan["remux"], false);
        assert_eq!(plan["file_bytes"], elementary.len());
        assert_eq!(plan["output"]["format"], "av2-annex-b");
        assert_eq!(plan["output"]["records"], 3);
        assert_eq!(plan["output"]["tracks"][0]["records"], 3);
        assert_eq!(plan["output"]["tracks"].as_array().unwrap().len(), 1);
        let stop = (plan["first_picture"].as_u64().unwrap() + 3).to_string();
        let remux = report(&[
            "extract",
            input,
            "--records",
            &format!("0..{stop}"),
            "--video-track",
            "0",
            "--dry-run",
        ]);
        assert_eq!(remux["data"]["output"]["records"], 3);
        assert_eq!(
            remux["data"]["output"]["tracks"][0]["first_record"],
            plan["first_picture"]
        );
        probe(
            &[
                "extract",
                input,
                "--records",
                "0..1",
                "--video-track",
                "0",
                "--dry-run",
            ],
            2,
        );
        probe(&with(&["--audio-track", "0"]), 2);
        probe(&with(&["--video-track", "9"]), 2);
        let first = plan["first_picture"].as_u64().unwrap() + 1;
        let record = first.to_string();
        let exact = [
            "extract",
            input,
            "--av2-annex-b",
            "--start",
            &record,
            "--end",
            &record,
            "--no-snap-idr",
            "-o",
            path,
        ];
        probe(&exact, 2);
        assert!(!out.exists());
        let written = report(&with(&["--video-track", "0"]));
        assert_eq!(written["data"]["output"], plan["output"]);
        assert_eq!(written["data"]["file_bytes"], plan["file_bytes"]);
        assert_eq!(std::fs::read(&out).unwrap(), elementary);
        let readback = report(&["info", path]);
        assert_eq!(readback["data"]["counts"]["pictures"], 3);
        assert_eq!(readback["data"]["clocks"]["pts"], false);
        probe(&args, 1);
        assert_eq!(std::fs::read(&out).unwrap(), elementary);
    }
    probe(
        &[
            "extract",
            "../inputs/tests/svt-av2.ivf",
            "--av2-annex-b",
            "--records",
            "0..1",
            "--dry-run",
        ],
        4,
    );
}

#[test]
fn vvc_and_av2_extract_exact_physical_ranges_even_after_a_keyframe() {
    let dir = tempfile::tempdir().unwrap();
    let raw = dir.path().join("source.av2");
    let ivf = std::fs::read("../inputs/tests/svt-av2.ivf").unwrap();
    std::fs::write(&raw, [&ivf[44..286], &ivf[298..]].concat()).unwrap();
    for (source, records, start, expected, name) in [
        ("../inputs/tests/vtm.vvc", "7..10", 7, 364..462, "cut.vvc"),
        (raw.to_str().unwrap(), "3..5", 3, 242..474, "cut.av2"),
    ] {
        let output = dir.path().join(name);
        let path = output.to_str().unwrap();
        let result = report(&["extract", source, "--records", records, "-o", path]);
        assert_eq!(result["data"]["snapped"], false);
        assert_eq!(result["data"]["output"]["start"], start);
        assert_eq!(result["data"]["config_count"], 0);
        assert_eq!(
            std::fs::read(&output).unwrap(),
            &std::fs::read(source).unwrap()[expected]
        );
        let cut = report(&["info", path]);
        assert_eq!(
            cut["data"]["counts"]["records"],
            result["data"]["output"]["records"]
        );
        assert_eq!(cut["data"]["counts"]["pictures"], 0);
    }
}

#[test]
fn explanations_follow_the_declaring_schema_across_mounts_and_pages() {
    let args = [
        "inspect",
        TRAIN,
        "--record",
        "453",
        "--layer",
        "all",
        "--path",
        "slice_header.slice_type",
    ];
    let plain = report(&args);
    let mut args = args.to_vec();
    args.push("--explain");
    let explained = report(&args);
    let rows = explained["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["explanation"], rows[1]["explanation"]);
    assert_ne!(rows[0]["span"]["bits"], rows[1]["span"]["bits"]);
    assert_eq!(explained["coverage"], plain["coverage"]);
    let definition = &rows[0]["explanation"];
    assert!(definition["key"].as_str().unwrap().ends_with(".slice_type"));
    assert_eq!(definition["value_domain"], "Code");
    assert!(definition["owner"].is_string() && definition["summary"].is_string());
    let sources = definition["sources"].as_array().unwrap();
    assert!(sources.iter().any(|s| s["document"] == "ITU-T H.264"
        && s["edition"].is_string()
        && s["clause"].is_string()
        && s["origin"].is_string()));
    for (index, row) in rows.iter().enumerate() {
        let mut stripped = row.clone();
        stripped.as_object_mut().unwrap().remove("explanation");
        assert_eq!(stripped, plain["data"]["rows"][index]);
    }
    args.extend(["--cursor", "1", "--limit", "1", "--format", "ndjson"]);
    let events: Vec<Value> = probe(&args, 0)
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["data"], rows[1]);
    assert!(events[1]["next_cursor"].is_null());
    assert_eq!(events[1]["selection"]["explain"], true);
}

#[test]
fn mp4_sample_explanations_keep_media_times_separate_from_session_projections() {
    let result = report(&[
        "inspect",
        "../decode/tests/audio.mp4",
        "--record",
        "1",
        "--layer",
        "all",
        "--explain",
    ]);
    let rows = result["data"]["rows"].as_array().unwrap();
    let field = |name: &str| {
        let key = format!("analyzer-inputs/mp4_sample@1.{name}");
        &rows
            .iter()
            .find(|row| row["explanation"]["key"] == key)
            .unwrap()["explanation"]
    };
    let dts = field("source_dts");
    assert_eq!(dts["citation_policy"], "DirectOnly");
    assert!(
        dts["sources"]
            .as_array()
            .unwrap()
            .iter()
            .any(|source| source["document"] == "ISO/IEC 14496-12"
                && source["edition"] == "2026"
                && source["clause"] == "8.6.1.2.3")
    );
    for name in ["decode_time_ns", "presentation_time_ns", "delivered"] {
        assert_eq!(field(name)["citation_policy"], "Local");
        assert_eq!(field(name)["sources"], json!([]));
        assert!(field(name)["summary"].is_string());
    }
}

#[test]
fn equal_field_names_do_not_transfer_the_sample_width_to_configuration_arrays() {
    let lengths = |record| {
        report(&[
            "inspect",
            "--demo",
            "--record",
            record,
            "--layer",
            "frame",
            "--path",
            "nalu_length",
            "--explain",
        ])
    };
    let config = lengths("1");
    let sample = lengths("11");
    let prefix = &sample["data"]["rows"][0];
    assert_eq!(prefix["span"]["effective_bits"], 32);
    assert_eq!(prefix["explanation"]["value_domain"], "Numeric");
    let width = &prefix["explanation"]["prefix_width"];
    assert_eq!(width["value"], 4);
    assert_eq!(width["origin"]["record"], 1);
    let bound = &prefix["explanation"]["length_bound"];
    assert_eq!(bound["prefix"]["node"], prefix["node"]);
    assert_eq!(bound["prefix"]["span"], prefix["span"]);
    assert_eq!(bound["declared_bytes"], 64);
    assert_eq!(bound["available_bytes"], 4);
    assert_eq!(bound["progress"], json!({"kind":"short_by","bytes":60}));
    assert_eq!(bound["payload"]["status"], "Truncated");
    assert_eq!(
        bound["payload"]["span"]["media_bits"],
        json!([21656, 21688])
    );
    let payload = report(&[
        "inspect",
        "--demo",
        "--record",
        "11",
        "--layer",
        "frame",
        "--path",
        "nalu",
        "--limit",
        "1",
        "--explain",
    ]);
    let row = &payload["data"]["rows"][0];
    assert_eq!(row["node"], bound["payload"]["node"]);
    assert_eq!(row["tree"], bound["tree"]);
    assert_eq!(row["explanation"]["length_bound"], *bound);
    assert!(row["explanation"].get("prefix_width").is_none());
    let arrays = config["data"]["rows"].as_array().unwrap();
    assert_eq!(arrays.len(), 2);
    for length in arrays {
        assert_eq!(length["name"], prefix["name"]);
        assert_ne!(length["explanation"]["key"], prefix["explanation"]["key"]);
        assert_eq!(length["span"]["effective_bits"], 16);
        assert!(length["explanation"].get("prefix_width").is_none());
    }
}

#[test]
fn nested_text_keeps_citations_and_coordinates_readable() {
    let result = probe(
        &[
            "inspect",
            "--demo",
            "--record",
            "11",
            "--layer",
            "frame",
            "--path",
            "nalu_length",
            "--explain",
        ],
        0,
    );
    assert!(result.lines().any(|line| line.trim() == "explanation"));
    assert!(result.lines().any(|line| line.trim() == "sources"));
    assert!(result.contains("media_bits  [21624,21656]"));
    assert!(!result.contains("explanation={"));
    let users = probe(
        &[
            "query",
            "framing",
            "--demo",
            "--declared-by",
            "1",
            "--limit",
            "1",
        ],
        0,
    );
    assert!(users.lines().any(|line| line.trim() == "framing"));
    assert!(!users.contains("framing={"));
}

#[test]
fn inspection_keeps_the_time_and_integrity_inputs_of_one_record_separate() {
    let issues = report(&["query", "issues", "--demo", "--record", "11"]);
    let explanation = |code| {
        let issue = issues["data"]["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["code"] == code)
            .unwrap();
        let id = issue["issue"].to_string();
        let inspected = report(&[
            "inspect",
            "--demo",
            "--issue",
            &id,
            "--explain",
            "--limit",
            "1",
        ]);
        let evidence = &inspected["data"]["evidence"];
        assert_eq!(evidence["issue"]["inputs"], issue["evidence"]);
        assert_eq!(evidence["issue"]["record"], 11);
        evidence.clone()
    };
    let clock = explanation("DTS_ROLLBACK");
    assert_eq!(clock["issue"]["inputs"]["previous_us"], 99_000);
    assert_eq!(clock["issue"]["inputs"]["current_us"], 90_000);
    assert!(clock.get("framing").is_none());
    let fields = clock["fields"].as_array().unwrap();
    assert_eq!(fields.len(), 4);
    for (role, record, ms) in [("previous_clock", 9, 99), ("current_clock", 11, 90)] {
        let parts = fields
            .iter()
            .filter(|f| f["role"] == role)
            .collect::<Vec<_>>();
        assert_eq!(parts.len(), 2);
        assert!(
            parts
                .iter()
                .all(|f| f["record"] == record && f["status"] == "observed")
        );
        assert_eq!(parts[0]["occurrence"]["value"], ms);
        assert_eq!(parts[1]["occurrence"]["value"], 0);
    }
    let damage = explanation("CORRUPTED_FRAME");
    let framing = &damage["framing"];
    let fields = damage["fields"].as_array().unwrap();
    assert_eq!(fields.len(), 3);
    let field = |role: &str| fields.iter().find(|field| field["role"] == role).unwrap();
    let declaration = field("declaration");
    assert_eq!(declaration["record"], 1);
    assert_eq!(declaration["field"], framing["declaration"]["field"]);
    assert_eq!(declaration["occurrence"]["value"], 3);
    assert_eq!(declaration["occurrence"]["media_bits"], json!([494, 496]));
    assert_eq!(field("record_length")["occurrence"]["value"], 13);
    assert_eq!(field("payload_length")["status"], "observed");
    assert_eq!(field("payload_length")["occurrence"]["value"], 64);
    assert_eq!(
        field("payload_length")["occurrence"]["media_bits"],
        json!([21624, 21656])
    );
    assert_eq!(framing["payload_media"], json!(2703..2711));
    assert_eq!(framing["binding"]["value"]["state"]["origin"]["record"], 1);
    assert_eq!(framing["declaration"]["record"], 1);
    let tail = &framing["shortfall"];
    assert_eq!(
        tail["declared_bytes"],
        json!({"basis":"declared","value":64})
    );
    assert_eq!(
        tail["available_bytes"],
        json!({"basis":"observed","value":4})
    );
    assert_eq!(tail["missing_bytes"], json!({"basis":"derived","value":60}));
    assert_eq!(tail["prefix"]["wire_coverage"], "unavailable");
    assert_eq!(tail["prefix"]["wire_rx"], json!([]));
    let report = report(&[
        "inspect",
        "--demo",
        "--record",
        "3",
        "--layer",
        "all",
        "--path",
        "composition_time",
        "--explain",
    ]);
    assert!(
        report["data"]["rows"].as_array().unwrap().iter().any(
            |row| row["explanation"]["clock"] == json!({"dts_ms":0,"offset_ms":33,"pts_ms":33})
        )
    );
}

mod flv_evidence {
    use super::*;

    // Independent wire vectors for single-stream files. The flags and tag
    // type describe the outer FLV envelope, the test supplies each body.
    const VIDEO: (u8, u8) = (0x01, 9);
    const AUDIO: (u8, u8) = (0x04, 8);

    fn explain(
        envelope: (u8, u8),
        tags: &[(u32, &[u8])],
        selector: &[&str],
        expected_exit: i32,
    ) -> Value {
        explain_report(envelope, tags, selector, expected_exit)["data"].take()
    }

    fn explain_report(
        (flags, kind): (u8, u8),
        tags: &[(u32, &[u8])],
        selector: &[&str],
        expected_exit: i32,
    ) -> Value {
        let mut bytes = b"FLV\x01".to_vec();
        bytes.push(flags);
        bytes.extend_from_slice(b"\0\0\0\x09\0\0\0\0");
        for (ms, body) in tags {
            let len = u32::try_from(body.len()).unwrap();
            assert!(len <= 0xff_ffff);
            bytes.push(kind);
            bytes.extend_from_slice(&len.to_be_bytes()[1..]);
            bytes.extend_from_slice(&ms.rotate_left(8).to_be_bytes());
            bytes.extend_from_slice(&[0; 3]);
            bytes.extend_from_slice(body);
            bytes.extend_from_slice(&(len + 11).to_be_bytes());
        }
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("input.flv");
        std::fs::write(&file, bytes).unwrap();
        let mut args = vec![
            "inspect",
            file.to_str().unwrap(),
            "--explain",
            "--require-complete",
        ];
        args.extend_from_slice(selector);
        let result = json_status(&args, expected_exit);
        assert_eq!(result["coverage"]["complete"], expected_exit == 0);
        result
    }

    #[test]
    fn matching_offsets_cannot_bind_an_unselected_track_to_the_aggregate_clock() {
        let selector = [
            "--record",
            "0",
            "--layer",
            "all",
            "--path",
            "composition_time",
        ];
        for second in [0, 33] {
            let mut body = b"\xa6\x11avc1\x01\0\0\x05\0\0\0\x09\xf0\x02\0\0\x05\0\0".to_vec();
            body.extend_from_slice(&[second, 0x09, 0xf0]);
            // The FLV header identifies both offsets. Its two nonempty
            // track payloads remain opaque even under a narrower path filter.
            let report = explain_report(VIDEO, &[(100, &body)], &selector, 5);
            assert_eq!(
                report["diagnostics"],
                json!([{"code":"opaque_payload","tree":0}])
            );
            let data = &report["data"];
            assert_eq!(data["trees"][0]["root_ok"], true);
            assert_eq!(data["trees"][0]["opaque_ranges"], 2);
            assert_eq!(data["trees"][0]["diagnostic_count"], 0);
            let rows = data["rows"].as_array().unwrap();
            assert_eq!(rows.len(), 2);
            for (i, (row, offset)) in rows.iter().zip([0, second]).enumerate() {
                assert!(
                    row["path"]
                        .as_str()
                        .unwrap()
                        .ends_with(&format!("track[{i}].track_data.composition_time"))
                );
                assert_eq!(row["opaque"], false);
                assert_eq!(row["span"]["effective_bits"], 24);
                assert_eq!(row["value"], offset);
                assert!(row["explanation"]["summary"].is_string());
                assert!(row["explanation"].get("clock").is_none());
            }
        }
        // Each track contains just its three-byte offset. An empty range
        // contributes no unknown bits and must not cause a partial result.
        let offsets_only = explain(
            VIDEO,
            &[(100, b"\xa6\x11avc1\x01\0\0\x03\0\0\0\x02\0\0\x03\0\0\x21")],
            &selector,
            0,
        );
        assert_eq!(offsets_only["trees"][0]["opaque_ranges"], 0);
        assert_eq!(offsets_only["rows"][1]["value"], 33);
        assert!(
            offsets_only["rows"][1]["explanation"]
                .get("clock")
                .is_none()
        );
        let single = explain(
            VIDEO,
            &[(100, b"\xa1avc1\0\0\0\0\0\0\x02\x09\xf0")],
            &selector,
            0,
        );
        assert_eq!(
            single["rows"][0]["explanation"]["clock"],
            json!({"dts_ms":100,"offset_ms":0,"pts_ms":100})
        );
    }

    #[test]
    fn truncated_prefix_retains_the_reader_width_without_a_declared_length() {
        let data = explain(
            VIDEO,
            &[(100, b"\x27\x01\0\0\0\0\0\x01")],
            &["--record", "0", "--layer", "all", "--path", "nalu_length"],
            5,
        );
        let prefix = &data["rows"][0];
        assert_eq!(prefix["status"], "Truncated");
        assert_eq!(prefix["span"]["effective_bits"], 24);
        assert!(prefix["value"].is_null());
        assert_eq!(prefix["explanation"]["prefix_width"]["value"], 4);
        assert!(data["evidence"]["framing"]["shortfall"].is_null());
    }

    #[test]
    fn identical_prefixes_on_different_pages_bind_only_the_damaged_entry() {
        // Both entries declare two bytes. Only the second is short. The
        // first prefix starts after the file, tag and AVC headers (13+11+5).
        let body = b"\x27\x01\0\0\0\0\0\0\x02\x09\xf0\0\0\0\x02\x09";
        let page = |cursor| {
            explain(
                VIDEO,
                &[(100, body)],
                &[
                    "--record",
                    "0",
                    "--layer",
                    "frame",
                    "--path",
                    "nalu_length",
                    "--limit",
                    "1",
                    "--cursor",
                    cursor,
                ],
                5,
            )
        };
        let first = page("0");
        let last = page("1");
        assert_eq!(first["next_cursor"], 1);
        assert!(last["next_cursor"].is_null());
        for (data, bits) in [(&first, [232, 264]), (&last, [280, 312])] {
            assert_eq!(data["rows"][0]["value"], 2);
            assert_eq!(data["rows"][0]["span"]["media_bits"], json!(bits));
        }
        let evidence = &first["evidence"];
        assert_eq!(*evidence, last["evidence"]);
        let tail = &evidence["framing"]["shortfall"];
        assert_eq!(tail["prefix"]["media"], json!(35..39));
        assert_eq!(tail["missing_bytes"]["value"], 1);
        let prefix = evidence["fields"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["role"] == "payload_length")
            .unwrap();
        assert_eq!(prefix["status"], "observed");
        assert_eq!(
            prefix["occurrence"]["media_bits"],
            last["rows"][0]["span"]["media_bits"]
        );
    }

    #[test]
    fn a_later_shortfall_cannot_borrow_the_only_visible_prefix() {
        // An empty NAL has a known boundary. The framing index can advance
        // even if inspection of the NAL header stops at that entry.
        let data = explain(
            VIDEO,
            &[(100, b"\x27\x01\0\0\0\0\0\0\0\0\0\0\x02\x09")],
            &["--record", "0", "--layer", "frame", "--path", "nalu_length"],
            5,
        );
        let evidence = &data["evidence"];
        let framing = &evidence["framing"];
        assert_eq!(framing["failures"]["empty_count"], 1);
        assert_eq!(framing["shortfall"]["prefix"]["media"], json!(33..37));
        assert_eq!(framing["shortfall"]["missing_bytes"]["value"], 1);
        let field = evidence["fields"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["role"] == "payload_length")
            .unwrap();
        assert_eq!(data["rows"][0]["value"], 0);
        assert_eq!(field["status"], "unavailable");
        assert!(field.get("occurrence").is_none());
    }

    #[test]
    fn declaration_fingerprints_cover_both_sides_of_the_comparison() {
        let config = b"\x17\0\0\0\0\x01\x42\0\x1e\xff\xe1\0\x08\x67\x42\0\x1e\xda\x05\x07\xe4\x01\0\x04\x68\xce\x3c\x80";
        let inspect = |width_byte| {
            let mut first = *config;
            first[9] = width_byte;
            explain(
                VIDEO,
                &[(0, &first), (0, config)],
                &["--record", "1", "--limit", "1"],
                0,
            )["evidence"]
                .take()
        };
        let repeated = inspect(0xff);
        let replaced = inspect(0xfd);
        for (evidence, decision, value) in [(&repeated, "repeated", 3), (&replaced, "replaced", 1)]
        {
            assert_eq!(evidence["framing"]["change"]["decision"], decision);
            let inputs = evidence["input_records"].as_array().unwrap();
            assert_eq!(inputs.len(), 2);
            assert_eq!(inputs[0]["record"], 0);
            assert_eq!(inputs[1]["record"], 1);
            let previous = evidence["fields"]
                .as_array()
                .unwrap()
                .iter()
                .find(|f| f["role"] == "previous_declaration")
                .unwrap();
            assert_eq!(previous["record"], 0);
            assert_eq!(previous["occurrence"]["media_bits"], json!([270, 272]));
            assert_eq!(previous["occurrence"]["value"], value);
        }
        assert_ne!(
            repeated["input_records"][0]["sha256"],
            replaced["input_records"][0]["sha256"]
        );
        assert_eq!(repeated["input_records"][1], replaced["input_records"][1]);
    }

    // One 48 kHz MPEG-1 Layer III frame has 1152 samples (24 ms).
    fn mp3_frame() -> [u8; 480] {
        let mut mp3 = [0; 480];
        mp3[..4].copy_from_slice(b"\xff\xfb\xa4\x44");
        mp3
    }

    #[test]
    fn rollback_includes_intra_tag_samples_and_submillisecond_modifiers() {
        let mp3 = mp3_frame();
        let pair = [b"\x20".as_slice(), &mp3, &mp3].concat();
        let one = [b"\x20".as_slice(), &mp3].concat();
        let selector = ["--issue", "0", "--limit", "1"];
        let data = explain(AUDIO, &[(22, &pair), (32, &one)], &selector, 0);
        let evidence = &data["evidence"];
        assert_eq!(evidence["issue"]["inputs"]["previous_us"], 46_000);
        assert_eq!(evidence["issue"]["inputs"]["current_us"], 32_000);
        assert_eq!(
            evidence["clock_adjustments"],
            json!([{
                "record":1, "base_ms":22, "sample_offset":{
                    "media":25..505, "elapsed_samples":1152, "sample_rate_hz":48000, "offset_ns":24_000_000
                }
            }])
        );

        let enhanced = |ns: u32| {
            [
                b"\x97\x02".as_slice(),
                &ns.to_be_bytes()[1..],
                b"\x01.mp3",
                &mp3,
            ]
            .concat()
        };
        let data = explain(
            AUDIO,
            &[(100, &enhanced(700_000)), (100, &enhanced(100_000))],
            &selector,
            0,
        );
        let evidence = &data["evidence"];
        for (index, role, ns, input) in [
            (0, "previous_clock", 700_000, "previous_us"),
            (1, "current_clock", 100_000, "current_us"),
        ] {
            assert_eq!(evidence["issue"]["inputs"][input], 100_000 + ns / 1000);
            assert_eq!(
                evidence["clock_adjustments"][index],
                json!({"record":index, "base_ms":100, "modifier_ns":ns})
            );
            assert!(
                evidence["fields"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|field| field["record"] == index
                        && field["role"] == role
                        && field["status"] == "observed"
                        && field["occurrence"]["value"] == ns)
            );
        }
    }

    #[test]
    fn rollback_combines_the_signed_tag_clock_modifier_and_sample_offset() {
        // The second frame starts at -2 ms + 500 us + 1152 / 48000 s.
        // Truncating to milliseconds would hide the rollback to 22 ms.
        let mp3 = mp3_frame();
        let pair = [b"\x97\x02\x07\xa1\x20\x01.mp3".as_slice(), &mp3, &mp3].concat();
        let one = [b"\x20".as_slice(), &mp3].concat();
        let data = explain(
            AUDIO,
            &[(0xffff_fffe, &pair), (22, &one)],
            &["--issue", "0", "--limit", "1"],
            0,
        );
        let evidence = &data["evidence"];
        assert_eq!(evidence["issue"]["code"], "DTS_ROLLBACK");
        assert_eq!(evidence["issue"]["record"], 2);
        assert_eq!(
            evidence["issue"]["inputs"],
            json!({"kind":"decode_order","previous":1,"previous_us":22_500,"current_us":22_000})
        );
        assert_eq!(
            evidence["clock_adjustments"],
            json!([{
                "record":1, "base_ms":-2, "modifier_ns":500_000, "sample_offset":{
                    "media":34..514, "elapsed_samples":1152, "sample_rate_hz":48000, "offset_ns":24_000_000
                }
            }])
        );
    }

    #[test]
    fn repeated_clock_inputs_are_ambiguous_even_when_their_values_match() {
        let mp3 = mp3_frame();
        let repeated = [b"\x97\x02\0\0\x01\x07\x02\0\0\x01\x01.mp3".as_slice(), &mp3].concat();
        let single = [b"\x97\x02\0\0\0\x01.mp3".as_slice(), &mp3].concat();
        let data = explain(
            AUDIO,
            &[(21, &repeated), (20, &single)],
            &["--issue", "0", "--limit", "1"],
            5,
        );
        let fields = data["evidence"]["fields"].as_array().unwrap();
        assert!(
            fields
                .iter()
                .any(|field| field["role"] == "previous_clock" && field["status"] == "ambiguous")
        );
        assert_eq!(data["evidence"]["clock_adjustments"][1]["modifier_ns"], 0);
    }
}

#[test]
fn physical_bit_hit_and_two_local_paths_refer_to_the_same_field() {
    let hit = report(&["inspect", TRAIN, "--offset", "0x2E7BEB", "--bit", "1"]);
    let node = &hit["data"]["rows"][0];
    assert_eq!(node["path"], "body.slice_header.slice_type");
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
    for row in rows.as_array().unwrap() {
        assert!(
            row["path"]
                .as_str()
                .unwrap()
                .ends_with("body.slice_header.slice_type")
        );
        assert_eq!(row["span"]["media_bits"], node["span"]["media_bits"]);
    }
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
        "5839.166ms",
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
        &["--clock", "arrival", "--packet", "0"],
        &["--clock", "pts", "--display", "1"],
        &["--layer", "unknown"],
    ] {
        let mut args = vec!["inspect", "missing.mp4"];
        args.extend(pair);
        probe(&args, 2);
    }
    // A complete selection can disprove the path. The first two VP9 units
    // contain undecoded frame data, so they cannot support that conclusion.
    probe(
        &[
            "inspect",
            "--demo",
            "--record",
            "0",
            "--path",
            "no.such.field",
        ],
        2,
    );
    let missing = json_status(
        &[
            "inspect",
            VP9,
            "--record",
            "1",
            "--layer",
            "unit",
            "--path",
            "no.such.field",
            "--require-complete",
        ],
        5,
    );
    assert_eq!(missing["data"]["rows"], json!([]));
    assert_eq!(
        missing["diagnostics"],
        json!([
            {"code":"opaque_payload","tree":0},
            {"code":"opaque_payload","tree":1}
        ])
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

#[cfg(feature = "deep-analysis")]
#[test]
fn indexed_paths_replay_folded_groups_without_guessing_a_byte() {
    let vp8 = "../decode/tests/vp8.ivf";
    let args = ["inspect", vp8, "--record", "0", "--layer", "unit", "--deep"];
    let read = |path: &str, extra: &[&str]| {
        let mut cmd = args.to_vec();
        cmd.extend(["--path", path, "--depth", "0"]);
        cmd.extend_from_slice(extra);
        report(&cmd)
    };
    // The default page contains control data for [8] but only the first
    // token macroblock. A suffix lookup must not lose the second occurrence.
    let both = read("macroblock[8]", &[]);
    let hits = both["data"]["rows"].as_array().unwrap();
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0]["span"]["bits"], json!([1950, 1956]));
    assert_eq!(hits[1]["span"]["bits"], json!([8743, 8764]));
    assert_eq!(both["coverage"]["unit_reads"], 2);
    // A zero-bit arithmetic decision can be found by group, independently
    // of the lookahead byte of the partition.
    let path = "token_partition[0].symbols.macroblock[8].transform[24].more_coefficients";
    let group = read(path, &[]);
    let located = read(path, &["--byte", "1021"]);
    assert_eq!(located["coverage"]["unit_reads"], 1);
    assert_eq!(group["coverage"]["unit_reads"], 2);
    let value = &group["data"]["rows"][0];
    assert_eq!(value["value"], false);
    assert_eq!(value["span"]["media_bits"], json!([9095, 9095]));
    for key in ["path", "value", "span", "coding"] {
        assert_eq!(value[key], located["data"]["rows"][0][key]);
    }
    assert_eq!(read("macroblock[0]", &[])["coverage"]["unit_reads"], 1);
    assert_eq!(
        read("control_partition.symbols.macroblock[8]", &[])["coverage"]["unit_reads"],
        1
    );
    let all = report(&[
        "inspect", vp8, "--record", "0", "--deep", "--layer", "all", "--path", path,
    ]);
    assert_eq!(all["coverage"]["unit_reads"], 2);
    assert!(all["data"]["rows"].as_array().unwrap().len() >= 2);
    // Two VP9 pictures in one record have different partition lengths.
    // Page one is sufficient for only one of the two requested superblocks.
    let vp9 = report(&[
        "inspect",
        VP9,
        "--record",
        "1",
        "--deep",
        "--layer",
        "unit",
        "--path",
        "superblock[3]",
        "--depth",
        "0",
    ]);
    assert_eq!(vp9["coverage"]["unit_reads"], 3);
    assert_eq!(
        vp9["data"]["rows"][0]["span"]["media_bits"],
        json!([30710, 32774])
    );
    assert_eq!(
        vp9["data"]["rows"][1]["span"]["media_bits"],
        json!([34085, 34382])
    );
    let diff = report(&[
        "compare",
        "fields",
        vp8,
        "--left-record",
        "0",
        "--right-record",
        "0",
        "--deep",
        "--layer",
        "unit",
        "--path",
        path,
    ]);
    assert_eq!(diff["data"]["counts"]["equal"], 1);
    assert_eq!(diff["data"]["rows"][0]["left"]["span"], value["span"]);
}

#[test]
fn strict_inspection_reports_even_one_unparsed_frame_header_bit() {
    let result = json_status(
        &[
            "inspect",
            "../decode/tests/av1-10.ivf",
            "--record",
            "0",
            "--layer",
            "unit",
            "--require-complete",
        ],
        5,
    );
    let raw = result["data"]["rows"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|row| row["opaque"] == true)
        .collect::<Vec<_>>();
    assert_eq!(raw.len(), 1);
    assert_eq!(raw[0]["name"], "unparsed_header_bits");
    assert_eq!(raw[0]["span"]["effective_bits"], 1);
    assert_eq!(
        result["diagnostics"],
        json!([{"code":"opaque_payload","tree":raw[0]["tree"]}])
    );
}

#[test]
fn hdr_inspection_distinguishes_unknown_content_and_broken_syntax_from_framing() {
    // Isolate the sequence header and metadata in one IVF record. A coded
    // frame would contribute its own, unrelated opaque header bits.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hdr.ivf");
    let original = include_bytes!("../../../decode/tests/av1-10.ivf");
    let cll = [0x2a, 6, 1, 3, 0xe8, 1, 0x90, 0x80];
    for (prefix, reason) in [
        (&[][..], None),
        (&[0x2a, 1, 5], Some("syntax_diagnostic")),
        (&[0x2a, 2, 5, 0], Some("syntax_diagnostic")),
        (
            &[0x2a, 6, 4, 0xff, 0x42, 0xfc, 0x12, 0x80],
            Some("opaque_payload"),
        ),
        (
            &[0x2a, 8, 4, 0xb5, 0, 0x3c, 0, 1, 4, 0x80],
            Some("syntax_diagnostic"),
        ),
    ] {
        let mut file = original[..58].to_vec();
        file[24..28].copy_from_slice(&1u32.to_le_bytes());
        file.extend_from_slice(prefix);
        file.extend_from_slice(&cll);
        let size = u32::try_from(file.len() - 44).unwrap();
        file[32..36].copy_from_slice(&size.to_le_bytes());
        std::fs::write(&path, file).unwrap();
        let result = json_status(
            &[
                "inspect",
                path.to_str().unwrap(),
                "--record",
                "0",
                "--layer",
                "unit",
                "--require-complete",
            ],
            if reason.is_some() { 5 } else { 0 },
        );
        let rows = result["data"]["rows"].as_array().unwrap();
        let node = rows.iter().find(|r| r["name"] == "max_cll").unwrap();
        assert_eq!(node["value"], 1000);
        assert_eq!(node["unit"], "cd/m²");
        let start = (58 + prefix.len() + 3) * 8;
        assert_eq!(node["span"]["media_bits"], json!([start, start + 16]));
        assert_eq!(node["opaque"], false);
        if let Some(reason) = reason {
            assert_eq!(result["diagnostics"][0]["code"], reason);
            if reason == "opaque_payload" {
                let raw = rows.iter().find(|r| r["opaque"] == true).unwrap();
                assert_eq!(raw["span"]["effective_bits"], 16);
                let tree = &result["data"]["trees"][raw["tree"].as_u64().unwrap() as usize];
                assert_eq!(tree["opaque_ranges"], 1);
                assert_eq!(tree["root_ok"], true);
                assert_eq!(tree["omitted_ranges"], 0);
                assert_eq!(tree["budget_exhausted"], false);
            } else {
                let (name, status) = match prefix {
                    [0x2a, 1, 5] => ("trailing_one_bit", "Truncated"),
                    [0x2a, 2, 5, 0] => ("trailing_one_bit", "Invalid"),
                    _ => ("application_version", "Truncated"),
                };
                assert!(
                    rows.iter()
                        .any(|r| r["name"] == name && r["status"] == status)
                );
            }
        } else {
            assert!(result["diagnostics"].as_array().unwrap().is_empty());
        }
    }
}
