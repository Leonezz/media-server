use super::*;

#[test]
fn uninterpreted_mp4_samples_limit_empty_queries_and_known_parameter_users() {
    // The generated movie has a truncated avcC and two independent audio tracks.
    let samples = wire_codec::DEFAULT_TABLE_INLINE_LIMIT + 1;
    let (opaque, _) = analyzer_inputs::demo::build_three_track_large_ctts_mp4(samples);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("incomplete.mp4");
    std::fs::write(&path, &opaque).unwrap();
    let file = path.to_str().unwrap();
    let partial = |entity: &str| {
        let result = json_status(
            &["query", entity, file, "--track", "0", "--require-complete"],
            5,
        );
        assert_eq!(result["status"], "partial");
        assert_eq!(result["coverage"]["complete"], false);
        assert_eq!(
            result["coverage"]["parameters"]["uninterpreted_samples"],
            samples
        );
        assert_eq!(
            result["diagnostics"][0]["code"],
            "parameter_evidence_incomplete"
        );
        result
    };
    for entity in ["parameters", "parameter-changes", "units", "configs"] {
        assert_eq!(partial(entity)["data"]["rows"], json!([]));
    }

    // The HEVC fixture has a trailing moov, so put it first. Each generated
    // track has one chunk. Move all three offsets past the clear prefix.
    let clear = include_bytes!("../../../decode/tests/nclx-hevc.mp4");
    let mut joined = [clear.as_slice(), opaque.as_ref()].concat();
    for (pos, _) in opaque.windows(4).enumerate().filter(|(_, v)| *v == b"stco") {
        let count = clear.len() + pos + 8;
        assert_eq!(&joined[count..count + 4], &1_u32.to_be_bytes());
        let chunk = count + 4;
        let offset = u32::from_be_bytes(joined[chunk..chunk + 4].try_into().unwrap());
        joined[chunk..chunk + 4].copy_from_slice(&(offset + clear.len() as u32).to_be_bytes());
    }
    std::fs::write(&path, joined).unwrap();
    // Selecting just the healthy track must not erase a snapshot-wide gap.
    let result = partial("parameters");
    let rows = result["data"]["rows"].as_array().unwrap();
    assert!(!rows.is_empty());
    for row in rows {
        assert_eq!(row.get("users"), Some(&Value::Null));
        assert_eq!(row["known_users"], 1);
    }
}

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
        assert_eq!(probes["max_trace_depth"], 3);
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
fn the_pixel_report_distinguishes_container_colour_from_coded_samples() {
    let input = "../decode/tests/nclx-hevc.mp4";
    let data = &report(&["video", "pixel", input, "--record", "1", "--xy", "32,0"])["data"];
    let color = &data["frame"]["color"];
    assert!(color["coded"]["transfer"].is_null() || color["coded"]["transfer"] == 2);
    assert_eq!(color["container"]["transfer"], 16);
    assert_eq!(color["effective"]["primaries"], 9);
    assert_eq!(color["mapping"], "bt2020_pq");
    assert_eq!(color["conflict"], false);
    assert_eq!(data["samples"]["y"], 509);
    assert_eq!(data["preview"]["rgb"], json!([131, 131, 131]));
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("preview.png");
    report(&[
        "video",
        "frame",
        input,
        "--record",
        "1",
        "-o",
        path.to_str().unwrap(),
    ]);
    let png = image::open(path).unwrap().to_rgba8();
    assert_eq!(data["preview"]["rgb"], json!(&png.get_pixel(32, 0).0[..3]));
}

#[cfg(feature = "deep-analysis")]
#[test]
fn native_pixel_histogram_and_png_share_the_same_visible_picture() {
    let input = "../decode/tests/vp9-10.ivf";
    let data = &report(&[
        "video",
        "pixel",
        input,
        "--record",
        "0",
        "--xy",
        "0,0",
        "--component",
        "cb",
    ])["data"];
    let samples = &data["samples"];
    assert_eq!(samples["bit_depth"], 10);
    assert_eq!(samples["value"], 891);
    assert_eq!(samples["y"], 302);
    assert_eq!(samples["cb"], 891);
    assert_eq!(samples["cr"], 655);
    assert_eq!(data["preview"]["bit_depth"], 8);
    assert_eq!(data["preview"]["value"], 222);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("native.png");
    report(&[
        "video",
        "frame",
        input,
        "--record",
        "0",
        "-o",
        path.to_str().unwrap(),
    ]);
    let png = image::open(path).unwrap().to_rgba8();
    assert_eq!(data["preview"]["rgb"], json!(&png.get_pixel(0, 0).0[..3]));
    let bins = &report(&["video", "histogram", input, "--record", "0"])["data"];
    assert_eq!(bins["bin_width"], 4);
    assert_eq!(bins["native_bin_width"], 16);
    assert_eq!(bins["y"].as_array().unwrap().len(), 64);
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
        0,
    );
    assert_eq!(direct["data"]["native"]["stages"][0]["name"], "CDEF");
    assert_eq!(
        direct["data"]["graph"]["schema"],
        "yams.region-dependencies.v1"
    );
}

#[cfg(feature = "deep-analysis")]
#[test]
fn strict_video_reports_damage_before_publishing_a_png() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("damaged.png");
    let args = [
        "video",
        "frame",
        "../decode/src/demo.flv",
        "--record",
        "10",
        "-o",
        path.to_str().unwrap(),
    ];
    let mut strict = args.to_vec();
    strict.push("--require-complete");
    let result = json_status(&strict, 5);
    assert_eq!(result["diagnostics"][0]["code"], "corrupted");
    assert!(!path.exists());
    assert_eq!(result["data"]["written"], false);
    assert_eq!(result["data"]["frame"]["width"], 320);
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    let preview = report(&args);
    assert_eq!(preview["status"], "partial");
    assert_eq!(preview["data"]["written"], true);
    assert_eq!(
        preview["data"]["png_bytes"],
        std::fs::metadata(path).unwrap().len()
    );
}

#[cfg(feature = "deep-analysis")]
#[test]
fn fmo_capabilities_match_decode_and_explicit_group_membership() {
    let path = "../../codec/h264/tests/fixtures/fmo-6.264";
    let capabilities = report(&["capabilities", path, "--record", "2"]);
    for key in ["decode", "deep_syntax"] {
        assert_eq!(capabilities["data"]["record"][key], "available");
    }
    let doctor = report(&[
        "doctor",
        path,
        "--record",
        "2",
        "--decode",
        "--require-complete",
    ]);
    let decode = &doctor["coverage"]["decode"];
    assert_eq!(decode["checked"], 1);
    assert_eq!(decode["failed"], 0);
    assert_eq!(decode["unavailable"], 0);
    let expected = [0, 0, 1, 2, 0, 2, 2, 2, 2, 0, 2, 1, 0, 0, 1, 2];
    for operation in ["blocks", "motion"] {
        let result = report(&["video", operation, path, "--record", "2", "--limit", "1000"]);
        let rows = result["data"]["rows"].as_array().unwrap();
        let mut counts = [0; 16];
        for row in rows {
            let address = row["address"].as_u64().unwrap() as usize;
            assert_eq!(row["slice_group"], expected[address]);
            assert!(row["tile"].is_null());
            counts[address] += 1;
        }
        assert_eq!(counts, [if operation == "blocks" { 1 } else { 16 }; 16]);
    }
}

#[cfg(feature = "deep-analysis")]
#[test]
fn mbaff_rows_cover_every_line_once_and_report_native_chroma_addresses() {
    let path = "../../codec/h264/tests/fixtures/mbaff-direct-temporal.264";
    for (operation, n) in [("blocks", 36), ("motion", 576)] {
        let result = report(&[
            "video", operation, path, "--record", "4", "--limit", "10000",
        ]);
        let rows = result["data"]["rows"].as_array().unwrap();
        assert_eq!(rows.len(), n);
        let mut covered = vec![0; 96 * 96];
        for row in rows {
            let rect = &row["rect"];
            let axis = |key: &str| rect[key].as_u64().unwrap() as usize;
            let step = match row["sample_rows"].as_str().unwrap() {
                "frame" => 1,
                "top_field" => {
                    assert_eq!(axis("y") % 2, 0);
                    2
                }
                "bottom_field" => {
                    assert_eq!(axis("y") % 2, 1);
                    2
                }
                _ => panic!("unknown sampling grid"),
            };
            for y in (axis("y")..axis("y") + axis("height")).step_by(step) {
                for x in axis("x")..axis("x") + axis("width") {
                    covered[y * 96 + x] += 1;
                }
            }
        }
        assert!(covered.into_iter().all(|c| c == 1));
    }
    for (point, plane_row) in [("34,6", 2), ("34,7", 3)] {
        let data = &report(&[
            "video",
            "pixel",
            path,
            "--record",
            "4",
            "--xy",
            point,
            "--component",
            "cb",
        ])["data"];
        assert_eq!(data["samples"]["component_xy"], json!([17, plane_row]));
        assert_eq!(data["native"]["address"]["at"], json!([17, plane_row]));
        assert_eq!(data["samples"]["value"], data["native"]["value"]);
    }
}

#[cfg(feature = "deep-analysis")]
#[test]
fn independent_colour_plane_selects_the_same_unit_across_video_operations() {
    let path = "../../codec/h264/tests/fixtures/separate-rows.264";
    let mut units = Vec::new();
    for (id, component) in ["y", "cb", "cr"].into_iter().enumerate() {
        let query = |operation| {
            report(&[
                "video",
                operation,
                path,
                "--record",
                "4",
                "--xy",
                "24,37",
                "--component",
                component,
            ])
        };
        let pixel = query("pixel");
        let data = &pixel["data"];
        assert_eq!(data["samples"]["value"], data["native"]["value"]);
        assert_eq!(data["colour_plane_id"], id);
        let unit = data["unit_id"].as_u64().unwrap();
        assert!(!units.contains(&unit));
        units.push(unit);
        for operation in ["blocks", "motion"] {
            let result = query(operation);
            assert_eq!(result["selection"]["component"], component);
            let row = &result["data"]["rows"][0];
            assert_eq!(row["unit_id"], unit);
            assert_eq!(row["colour_plane_id"], id);
        }
        let trace = query("trace");
        assert_eq!(trace["data"]["unit_id"], unit);
        assert_eq!(
            trace["data"]["graph"]["nodes"][0]["value"],
            data["samples"]["value"]
        );
    }
}

#[test]
fn split_fields_list_each_picture_once_and_identify_its_continuation() {
    let path = "../decode/tests/paff-samples.mp4";
    for entity in ["pictures", "displays"] {
        let r = report(&["query", entity, path]);
        let rows = r["data"]["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 7);
        assert_eq!(rows[2]["picture"], 2);
    }
    let caps = report(&["capabilities", path, "--record", "2"]);
    let record = &caps["data"]["record"];
    assert_eq!(record["continuation_of"], 1);
    assert_eq!(record["decode"], "not_applicable");
    #[cfg(feature = "deep-analysis")]
    assert_eq!(record["deep_syntax"], "available");
}

#[cfg(feature = "deep-analysis")]
#[test]
fn split_fields_verify_each_picture_once_and_preserve_slice_usage() {
    let mixed = "../decode/tests/paff-samples.mkv";
    let displays = report(&["query", "displays", mixed]);
    assert_eq!(displays["data"]["rows"].as_array().unwrap().len(), 4);
    let path = "../decode/tests/paff-samples.mp4";
    let r = report(&[
        "doctor",
        path,
        "--decode",
        "--require-complete",
        "--fail-on",
        "error",
    ]);
    let status = &r["coverage"]["decode"];
    assert_eq!(status["checked"], 7);
    assert_eq!(status["failed"], 0);
    assert_eq!(status["unavailable"], 0);
    let users = report(&[
        "video",
        "refs",
        path,
        "--picture",
        "0",
        "--mode",
        "used",
        "--direction",
        "users",
        "--require-complete",
    ]);
    assert_eq!(users["coverage"]["scan"]["count"], 7);
    let rows = users["data"]["rows"].as_array().unwrap();
    assert!(rows.iter().all(|r| r["record"] != 1 && r["reference"] == 1));
    assert!(
        rows.iter()
            .any(|r| r["record"] == 5 && r["coverage"]["used"] == 3456)
    );
    let by_record = report(&["video", "refs", path, "--record", "5", "--mode", "used"]);
    for (flag, id) in [("--picture", "2"), ("--display", "2")] {
        let input = report(&["video", "refs", path, flag, id, "--mode", "used"]);
        assert_eq!(input["data"], by_record["data"]);
    }
    probe(&["video", "frame", path, "--record", "2"], 4);
}

#[cfg(feature = "deep-analysis")]
#[test]
fn a_sample_above_the_full_recording_limit_is_still_verifiable() {
    let result = report(&[
        "video",
        "pixel",
        "../decode/tests/vp9-budget.ivf",
        "--record",
        "0",
        "--xy",
        "3071,1536",
        "--component",
        "cb",
        "--require-complete",
    ]);
    assert_eq!(result["data"]["samples"]["value"], 128);
    let native = &result["data"]["native"];
    assert_eq!(native["pre_filter"], 128);
    assert!(native["stages"].as_array().is_some_and(|s| !s.is_empty()));
}

#[cfg(feature = "deep-analysis")]
#[test]
fn av1_chroma_trace_points_to_the_encoded_chroma_leaf() {
    for component in ["cb", "cr"] {
        let trace = report(&[
            "video",
            "trace",
            "../decode/tests/av1-ref.ivf",
            "--record",
            "2",
            "--xy",
            "48,32",
            "--component",
            component,
            "--depth",
            "1",
        ]);
        let data = &trace["data"];
        assert_eq!(data["origin"]["bits"], json!({"start":351,"end":364}));
        assert_eq!(data["graph"]["nodes"][0]["origin"], data["origin"]);
    }
}

#[cfg(feature = "deep-analysis")]
#[test]
fn region_dependencies_use_hidden_producers_and_preserve_native_values() {
    let trace = report(&[
        "video",
        "trace",
        VP9,
        "--record",
        "1",
        "--xy",
        "80,64",
        "--depth",
        "1",
        "--require-complete",
    ]);
    let graph = &trace["data"]["graph"];
    let nodes = &graph["nodes"];
    assert_eq!(nodes[0]["address"]["picture"], 2);
    assert_eq!(nodes[0]["value"], 88);
    assert_eq!(nodes[0]["predictor"], 114);
    assert_eq!(nodes[0]["residual"], -26);
    for (i, picture, record, at, value) in [(0, 0, 0, [80, 62], 122), (1, 1, 1, [80, 66], 106)] {
        let edge = &nodes[0]["operations"][i]["edges"][0];
        let source = &nodes[edge["link"]["node"].as_u64().unwrap() as usize];
        assert_eq!(source["address"]["picture"], picture);
        assert_eq!(source["record"], record);
        assert_eq!(source["address"]["stage"], "reference");
        assert_eq!(source["address"]["at"], json!(at));
        assert_eq!(source["value"], value);
        assert_eq!(edge["value"], value);
    }
    assert_eq!(nodes[0]["origin"], trace["data"]["origin"]);
}

#[test]
fn hevc_display_point_requires_one_coordinate_space_and_a_record_or_time() {
    let file = "../decode/tests/field-tff.mp4";
    for args in [
        vec![
            "video",
            "pixel",
            file,
            "--record",
            "1",
            "--xy",
            "1,3",
            "--display-xy",
            "1,6",
        ],
        vec![
            "video",
            "trace",
            file,
            "--picture",
            "0",
            "--display-xy",
            "20,4",
        ],
        vec![
            "video",
            "blocks",
            file,
            "--display",
            "0",
            "--display-xy",
            "20,4",
        ],
        vec![
            "video",
            "histogram",
            file,
            "--record",
            "1",
            "--display-xy",
            "20,4",
        ],
    ] {
        probe(&args, 2);
    }
    probe(
        &[
            "video",
            "pixel",
            HEVC,
            "--record",
            "5",
            "--display-xy",
            "5,5",
        ],
        4,
    );
}

#[cfg(feature = "deep-analysis")]
#[test]
fn hevc_display_points_replay_the_physical_field_and_its_chroma_grid() {
    for (file, row, chroma_y, opposite) in [
        ("../decode/tests/field-tff.mp4", 89, 45, 88),
        ("../decode/tests/field-bff.mp4", 88, 44, 89),
    ] {
        let displayed = format!("20,{row}");
        for op in ["pixel", "trace", "blocks", "motion"] {
            let mut direct = vec!["video", op, file, "--record", "4", "--xy", "20,44"];
            let mut from_pair = vec![
                "video",
                op,
                file,
                "--record",
                "1",
                "--display-xy",
                &displayed,
            ];
            if matches!(op, "pixel" | "trace") {
                direct.extend(["--component", "cb"]);
                from_pair.extend(["--component", "cb"]);
            }
            let direct = report(&direct);
            let mapped = report(&from_pair);
            let selection = &mapped["selection"];
            assert_eq!(selection["requested_record"], 1);
            assert_eq!(selection["record"], 4);
            assert_eq!(selection["xy"], json!([20, 44]));
            assert_eq!(selection["display_xy"], json!([20, row]));
            assert_eq!(direct["selection"]["display_xy"], selection["display_xy"]);
            assert_eq!(selection["field_presentation"]["first"], 1);
            assert_eq!(selection["field_presentation"]["second"], 4);
            let data = &mapped["data"];
            assert_eq!(data, &direct["data"]);
            assert_eq!(data["frame"]["height"], 64);
            assert_eq!(data["frame"]["picture_hash"]["status"], "verified");
            if matches!(op, "pixel" | "trace") {
                assert_eq!(data["samples"]["component_xy"], json!([10, 22]));
                assert_eq!(
                    data["samples"]["display_component_xy"],
                    json!([10, chroma_y])
                );
                let root = if op == "trace" {
                    &data["graph"]["nodes"][0]
                } else {
                    &data["native"]
                };
                assert_eq!(root["address"]["at"], json!([10, 22]));
                assert_eq!(root["address"]["frame"], 4);
                assert_eq!(root["value"], data["samples"]["value"]);
            }
        }
        let other = format!("20,{opposite}");
        let first = report(&[
            "video",
            "pixel",
            file,
            "--record",
            "4",
            "--display-xy",
            &other,
        ]);
        assert_eq!(first["selection"]["record"], 1);
        assert_eq!(first["selection"]["xy"], json!([20, 44]));
        let timed = report(&[
            "video",
            "pixel",
            file,
            "--time",
            "125ms",
            "--display-xy",
            &displayed,
        ]);
        assert_eq!(timed["selection"]["record"], 4);
        // POC 3 was decoded before POC 2. Its PTS selects the same owner
        // as POC 2, even when this is closer to the next pair's first PTS.
        let owner = report(&[
            "video", "pixel", file, "--time", "208334us", "--xy", "20,44",
        ]);
        assert_eq!(owner["selection"]["record"], 3);
        let other = report(&[
            "video",
            "pixel",
            file,
            "--time",
            "208334us",
            "--display-xy",
            &displayed,
        ]);
        assert_eq!(other["selection"]["record"], 2);
        for invalid in ["0,128", "128,0", "0,4294967295"] {
            probe(
                &[
                    "video",
                    "pixel",
                    file,
                    "--record",
                    "1",
                    "--display-xy",
                    invalid,
                ],
                2,
            );
        }
    }
}

#[cfg(feature = "deep-analysis")]
#[test]
fn hevc_decode_clock_targets_physical_fields_and_unpaired_records_allow_native_queries() {
    let file = "../decode/tests/field-bff.mp4";
    // The second coded record is the second field of the next output
    // pair. DTS names that input. PTS names its presentation owner.
    for (clock, time, expected) in [("dts", "41667us", 2), ("pts", "208334us", 3)] {
        let syntax = report(&[
            "inspect", file, "--clock", clock, "--time", time, "--layer", "unit",
        ]);
        assert_eq!(syntax["selection"]["anchor"]["Frame"], expected);
        let native = report(&[
            "video", "pixel", file, "--clock", clock, "--time", time, "--xy", "20,45",
        ]);
        assert_eq!(native["selection"]["record"], expected);
    }
    let mapped = report(&[
        "video",
        "pixel",
        file,
        "--clock",
        "dts",
        "--time",
        "41667us",
        "--display-xy",
        "20,90",
        "--component",
        "cb",
    ]);
    assert_eq!(mapped["selection"]["record"], 2);
    assert_eq!(mapped["selection"]["xy"], json!([20, 45]));
    assert_eq!(
        mapped["data"]["samples"]["display_component_xy"],
        json!([10, 44])
    );
    let opposite = report(&[
        "video",
        "pixel",
        file,
        "--clock",
        "dts",
        "--time",
        "41667us",
        "--display-xy",
        "20,91",
    ]);
    assert_eq!(opposite["selection"]["record"], 3);

    // The first field now has an unknown pic_struct, so there is no
    // reliable phase. Its coded pixels remain individually accessible.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("unpaired.mp4");
    let mut bytes = std::fs::read(file).unwrap();
    assert_eq!(bytes[52], 0x21);
    bytes[52] = 0xd1;
    std::fs::write(&path, bytes).unwrap();
    let file = path.to_str().unwrap();
    probe(
        &[
            "video",
            "pixel",
            file,
            "--record",
            "1",
            "--display-xy",
            "20,90",
        ],
        4,
    );
    let raw = report(&["video", "pixel", file, "--record", "1", "--xy", "20,45"]);
    assert_eq!(raw["selection"]["record"], 1);
    assert!(raw["selection"].get("display_xy").is_none());
}
