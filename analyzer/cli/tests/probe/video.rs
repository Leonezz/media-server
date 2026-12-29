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
fn avc_block_and_pixel_probes_change_units_at_the_slice_boundary() {
    let file = "../decode/tests/avc_cavlc.h264";
    let session = analyzer_inputs::Inputs::open_file(file).unwrap();
    let id = session
        .frames
        .iter()
        .rfind(|f| f.kind == analyzer_inputs::FrameKind::VideoKey)
        .unwrap()
        .id
        .0
        .to_string();
    let blocks = report(&["video", "blocks", file, "--record", &id]);
    let rows = blocks["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 16);
    let mut units = Vec::new();
    for (xy, address, slice, y) in [("63,31", 7, 0, 80), ("63,32", 11, 1, 160)] {
        let query = |op| report(&["video", op, file, "--record", &id, "--xy", xy]);
        let selected = query("blocks");
        let row = &selected["data"]["rows"][0];
        assert_eq!(row["address"], address);
        assert_eq!(row["slice"], slice);
        let unit = row["unit_id"].as_u64().unwrap();
        assert_eq!(rows[address]["unit_id"], unit);
        assert!(!units.contains(&unit));
        units.push(unit);
        let pixel = query("pixel");
        assert_eq!(pixel["data"]["unit_id"], unit);
        assert_eq!(pixel["data"]["samples"]["value"], y);
        let trace = query("trace");
        assert_eq!(trace["data"]["unit_id"], unit);
        let node = &trace["data"]["graph"]["nodes"][0];
        let native = &pixel["data"]["native"];
        assert_eq!(node["value"], y);
        assert_eq!(native["slice"], unit);
        assert_eq!(node["slice"], unit);
        assert_eq!(native["origin"]["unit"], unit);
        assert_eq!(native["origin"]["bits"], node["origin"]["bits"]);
        assert_eq!(native["slice_bytes"], node["slice_bytes"]);
        let syntax = report(&[
            "inspect",
            file,
            "--record",
            &id,
            "--layer",
            "unit",
            "--sub-unit",
            &slice.to_string(),
            "--deep",
            "--path",
            &format!("macroblock[{address}]"),
            "--depth",
            "0",
        ]);
        assert_eq!(syntax["data"]["layers"][0]["unit_id"], unit);
        let span = &syntax["data"]["rows"][0]["span"];
        let base = 8 * native["slice_bytes"]["start"].as_u64().unwrap();
        for (index, bound) in ["start", "end"].into_iter().enumerate() {
            let bit = native["origin"]["bits"][bound].as_u64().unwrap();
            assert_eq!(span["bits"][index], bit);
            assert_eq!(span["media_bits"][index], base + bit);
        }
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

#[test]
fn av1_operating_points_are_indexed_and_validated_without_a_decoder() {
    let catalog = report(&["capabilities", "--codec", "av1"]);
    assert_eq!(
        catalog["data"]["codecs"][0]["video"]["operating_points"],
        "available"
    );
    let points = report(&["video", "operating-points", AV1_SVC]);
    assert_eq!(points["schema"], "yams.video.operating_points.v1");
    let rows = points["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 4);
    for (i, idc) in [0x303, 0x301, 0x103, 0x101].into_iter().enumerate() {
        let row = &rows[i];
        assert_eq!(row["idc"], idc);
        assert_eq!(row["index"], i);
        assert_eq!(row["track"], 0);
        assert_eq!(row["configuration"], 0);
        assert_eq!(row["record"], 0);
        assert_eq!(row["all_layers"], false);
        assert_eq!(
            row["temporal_ids"],
            if i % 2 == 0 {
                json!([0, 1])
            } else {
                json!([0])
            }
        );
        assert_eq!(
            row["spatial_ids"],
            if i < 2 { json!([0, 1]) } else { json!([0]) }
        );
    }
    let page = report(&[
        "video",
        "operating-points",
        AV1_SVC,
        "--track",
        "0",
        "--cursor",
        "1",
        "--limit",
        "1",
    ]);
    assert_eq!(page["data"]["rows"], json!([rows[1]]));
    assert_eq!(page["data"]["next_cursor"], 2);
    let end = report(&["video", "operating-points", AV1_SVC, "--cursor", "4"]);
    assert_eq!(end["data"]["rows"], json!([]));
    let all = report(&["video", "operating-points", "../decode/tests/av1-tiles.ivf"]);
    let first = &all["data"]["rows"][0];
    assert_eq!(first["all_layers"], true);
    assert_eq!(first["temporal_ids"], json!([0, 1, 2, 3, 4, 5, 6, 7]));
    assert_eq!(first["spatial_ids"], json!([0, 1, 2, 3]));
    probe(&["video", "operating-points", VP9], 4);
    probe(&["video", "operating-points", AV1_SVC, "--track", "99"], 2);
    probe(
        &[
            "video",
            "refs",
            AV1_SVC,
            "--record",
            "5",
            "--track",
            "0",
            "--av1-operating-point",
            "3",
        ],
        4,
    );
    probe(&["video", "operating-points", AV1_SVC, "--record", "0"], 2);
    probe(
        &[
            "video",
            "operating-points",
            AV1_SVC,
            "--track",
            "0",
            "--av1-operating-point",
            "0",
        ],
        2,
    );
    probe(
        &[
            "video",
            "refs",
            AV1_SVC,
            "--record",
            "0",
            "--av1-operating-point",
            "0",
        ],
        2,
    );
    for (input, track, index) in [
        (AV1_SVC, "0", "4"),
        (AV1_SVC, "0", "32"),
        (AV1_SVC, "1", "0"),
        (VP9, "0", "0"),
    ] {
        probe(
            &[
                "video",
                "refs",
                input,
                "--record",
                "0",
                "--track",
                track,
                "--av1-operating-point",
                index,
            ],
            2,
        );
    }
}

// FFmpeg 9.1 remux of AV1_SVC, -c copy -an -movflags
// +empty_moov+frag_keyframe+default_base_moof. The moof begins at byte 759.
#[cfg(feature = "deep-analysis")]
#[test]
fn av1_operating_point_applies_to_init_pairs_and_local_playlists() {
    let root = tempfile::tempdir().unwrap();
    let source = include_bytes!("av1-svc.mp4");
    let (init, part) = source.split_at(759);
    let init_path = root.path().join("init.mp4");
    let media = root.path().join("media.m4s");
    let manifest = root.path().join("media.m3u8");
    std::fs::write(&init_path, init).unwrap();
    std::fs::write(&media, part).unwrap();
    std::fs::write(
        &manifest,
        concat!(
            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:0\n",
            "#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:0.333,\nmedia.m4s\n#EXT-X-ENDLIST\n",
        ),
    )
    .unwrap();
    for input in [
        &[
            media.to_str().unwrap(),
            "--init",
            init_path.to_str().unwrap(),
        ][..],
        &[manifest.to_str().unwrap()],
    ] {
        for (point, record, value) in [("0", 2, 55), ("3", 7, 50)] {
            let mut args = vec![
                "video",
                "pixel",
                "--display",
                "3",
                "--track",
                "0",
                "--av1-operating-point",
                point,
                "--xy",
                "16,16",
            ];
            args.extend_from_slice(input);
            let pixel = report(&args);
            assert_eq!(pixel["selection"]["record"], record);
            assert_eq!(pixel["data"]["samples"]["value"], value);
        }
    }
}

#[cfg(feature = "deep-analysis")]
#[test]
fn av1_trace_resolves_the_selected_layers_before_the_target() {
    // Luma at (16,16) in temporal unit 6, decoded in all-layers mode by
    // both dav1d and aomdec at the indicated operating point.
    for (point, spatial, luma, picture, reference) in [
        ("0", 1, 56, 13, 9),
        ("1", 1, 56, 7, 5),
        ("2", 0, 50, 6, 4),
        ("3", 0, 50, 3, 2),
    ] {
        let trace = report(&[
            "video",
            "trace",
            AV1_SVC,
            "--record",
            "6",
            "--track",
            "0",
            "--av1-operating-point",
            point,
            "--xy",
            "16,16",
            "--depth",
            "1",
        ]);
        let selection = &trace["selection"];
        assert_eq!(
            selection["av1_operating_point"],
            point.parse::<u8>().unwrap()
        );
        assert_eq!(selection["producer_configuration"], 0);
        assert_eq!(
            selection["producer_layer"],
            json!({"temporal_id":0,"spatial_id":spatial})
        );
        let nodes = trace["data"]["graph"]["nodes"].as_array().unwrap();
        assert_eq!(nodes.len(), 2);
        assert_eq!(nodes[0]["value"], luma);
        assert_eq!(nodes[0]["record"], 6);
        assert_eq!(nodes[0]["address"]["picture"], picture);
        assert_eq!(nodes[1]["record"], 4);
        assert_eq!(nodes[1]["address"]["picture"], reference);
        assert_eq!(nodes[1]["value"], if spatial == 0 { 50 } else { 58 });
        assert_eq!(nodes[0]["origin"]["unit"], 21 + spatial);
        assert_eq!(nodes[1]["origin"]["unit"], 15 + spatial);
    }
    // Display and picture numbers are local to the filtered graph.
    // The same display ID resolves to distinct temporal units and geometry.
    for (point, record, edge) in [("0", 1, 64), ("3", 6, 32)] {
        let display = report(&[
            "video",
            "frame",
            AV1_SVC,
            "--track",
            "0",
            "--av1-operating-point",
            point,
            "--display",
            "3",
        ]);
        assert_eq!(display["selection"]["record"], record);
        assert_eq!(display["data"]["frame"]["width"], edge);
        assert_eq!(display["data"]["frame"]["height"], edge);
    }
    probe(
        &[
            "video",
            "frame",
            AV1_SVC,
            "--record",
            "5",
            "--track",
            "0",
            "--av1-operating-point",
            "3",
        ],
        4,
    );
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
