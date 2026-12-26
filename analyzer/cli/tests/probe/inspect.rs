use super::*;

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
fn ld_mps_keeps_original_bit_coordinates_and_reports_incomplete_smoothing() {
    let file = "../decode/tests/aac-eld-ld-mps.mp4";
    let read = |record: &str| {
        json_status(
            &[
                "inspect",
                file,
                "--record",
                record,
                "--layer",
                "unit",
                "--deep",
                "--require-complete",
            ],
            5,
        )
    };
    let first = read("1");
    assert_eq!(first["diagnostics"][0]["code"], "syntax_diagnostic");
    let tree = &first["data"]["trees"][0];
    assert_eq!(tree["opaque_ranges"], 1);
    assert_eq!(tree["omitted_ranges"], 0);
    let rows = first["data"]["rows"].as_array().unwrap();
    let segment = rows.iter().find(|r| r["name"] == "anc_start_stop").unwrap();
    assert_eq!(segment["value"], 3);
    assert_eq!(segment["span"]["bits"], json!([85, 87]));
    assert_eq!(segment["span"]["media_bits"], json!([32853, 32855]));
    let raw = rows.iter().find(|r| r["opaque"] == true).unwrap();
    assert_eq!(raw["name"], "spatial_payload");
    assert_eq!(raw["span"]["bits"], json!([102, 103]));
    // With zero remaining bits no opaque range can stand in for the diagnostic.
    let empty = read("13");
    assert_eq!(empty["diagnostics"][0]["code"], "syntax_diagnostic");
    assert_eq!(empty["data"]["trees"][0]["opaque_ranges"], 0);
    let modes = rows
        .iter()
        .filter(|r| r["name"] == "bs_data_mode")
        .collect::<Vec<_>>();
    assert_eq!(modes.len(), 2);
    assert_eq!(modes[0]["span"]["bits"], json!([90, 92]));
    assert_eq!(modes[1]["span"]["bits"], json!([92, 94]));
    let variable = json_status(
        &[
            "inspect",
            file,
            "--record",
            "2",
            "--layer",
            "unit",
            "--deep",
            "--path",
            "bs_param_slot",
            "--require-complete",
        ],
        0,
    );
    let slots = variable["data"]["rows"].as_array().unwrap();
    assert_eq!(slots.len(), 2);
    assert_eq!(slots[0]["value"], 1);
    assert_eq!(slots[1]["value"], 15);
    assert_eq!(slots[1]["span"]["media_bits"], json!([36638, 36642]));
    assert!(
        rows.iter()
            .any(|r| r["name"] == "missing_reference" && r["value"] == true)
    );
    let dependent = json_status(
        &[
            "inspect",
            file,
            "--record",
            "3",
            "--layer",
            "unit",
            "--deep",
            "--path",
            "ott_cld.resolved_set[0].band[2].index",
            "--require-complete",
        ],
        0,
    );
    let index = &dependent["data"]["rows"][0];
    assert_eq!(index["value"], -14);
    assert_eq!(index["coding"], "Computed");
    assert_eq!(index["span"]["effective_bits"], 0);
    assert_eq!(index["span"]["bits"], json!([897, 897]));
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
fn hdr_inspection_distinguishes_unknown_content_and_broken_syntax_from_framing() {
    // Insert complete metadata OBUs after the first sequence header of this
    // IVF sample. The last CLL message remains readable in every case.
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
        let mut file = original.to_vec();
        let size = u32::from_le_bytes(file[32..36].try_into().unwrap());
        let added = (prefix.len() + cll.len()) as u32;
        file[32..36].copy_from_slice(&(size + added).to_le_bytes());
        file.splice(58..58, prefix.iter().chain(&cll).copied());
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
