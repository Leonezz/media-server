use super::*;

#[test]
fn flv_integrity_findings_reopen_the_exact_source_even_at_eof() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("framing.flv");
    let path = file.to_str().unwrap();
    let original = include_bytes!("../../../decode/src/test_opus.flv");
    let mut bytes = original.to_vec();
    let last = bytes.len() - 4;
    assert_eq!(&bytes[48..52], &35u32.to_be_bytes());
    for start in [9, 48] {
        bytes[start..start + 4].copy_from_slice(&1u32.to_be_bytes());
    }
    bytes.truncate(last);
    std::fs::write(&file, &bytes).unwrap();
    let doctor = json_status(
        &[
            "doctor",
            path,
            "--check",
            "integrity",
            "--fail-on",
            "error",
            "--require-complete",
        ],
        3,
    );
    let issues = report(&["query", "issues", path]);
    let rows = issues["data"]["rows"].as_array().unwrap();
    assert_eq!(doctor["diagnostic_counts"]["error_count"], 3);
    assert_eq!(rows.len(), 3);
    let clean = report(&["doctor", path, "--record", "0", "--fail-on", "error"]);
    assert_eq!(clean["diagnostics"], json!([]));
    for (i, range) in [9..13, 48..52, last..last].into_iter().enumerate() {
        let row = &rows[i];
        assert!(row["record"].is_null() && row["packet"].is_null());
        let facts = &row["evidence"];
        assert_eq!(facts["kind"], "container");
        assert_eq!(facts["start"], range.start);
        assert_eq!(facts["end"], range.end);
        assert_eq!(*facts, doctor["diagnostics"][i]["evidence"]);
        let view = json_status(
            &[
                "inspect",
                path,
                "--issue",
                &row["issue"].to_string(),
                "--explain",
                "--require-complete",
            ],
            5,
        );
        let data = &view["data"];
        assert_eq!(data["layers"][0]["backing"]["range"], json!(range));
        assert_eq!(data["evidence"]["issue"]["inputs"], *facts);
        assert!(data["evidence"]["issue"]["record"].is_null());
        if range.is_empty() {
            assert_eq!(
                facts["problem"],
                json!({"kind":"truncated", "required_bytes":4})
            );
            continue;
        }
        assert_eq!(
            facts["problem"],
            json!({"kind":"value_mismatch", "expected":([0,35][i]), "actual":1})
        );
        let field = data["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|r| r["name"] == "previous_tag_size")
            .unwrap();
        assert_eq!(field["value"], 1);
        assert!(field["explanation"]["summary"].is_string());
        assert_eq!(field["explanation"]["sources"][0]["clause"], "Annex E.3");
        let offset = json_status(
            &[
                "inspect",
                path,
                "--offset",
                &range.start.to_string(),
                "--explain",
                "--require-complete",
            ],
            5,
        );
        assert_eq!(
            offset["data"]["layers"][0]["backing"]["range"],
            json!(range)
        );
    }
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

#[cfg(feature = "deep-analysis")]
#[test]
fn doctor_retains_the_preroll_record_for_invalid_and_unsupported_audio() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("history.ec3");
    // CRC-valid independent mono syncframes. The first has a reserved
    // snroffststr, the second enables transient processing on channel 0.
    for (strategy, transient, crc, status, reason, cause) in [
        (0xc0, 0, 0xd68cu16, "failed", "ac3.invalid_field", None),
        (
            0x20,
            2,
            0x120f,
            "unavailable",
            "unsupported_configuration",
            Some("eac3.unsupported_tool"),
        ),
    ] {
        let mut frame = [0u8; 64];
        frame[..8].copy_from_slice(&[0x0b, 0x77, 0, 0x1f, 0x32, 0x87, 0xc0, strategy]);
        frame[10] = transient;
        frame[62..].copy_from_slice(&crc.to_be_bytes());
        std::fs::write(&path, frame.repeat(2)).unwrap();
        let r = report(&[
            "doctor",
            path.to_str().unwrap(),
            "--decode",
            "--record",
            "1",
        ]);
        let e = &r["coverage"]["decode"]["exceptions"][0];
        assert_eq!(e["record"], 1);
        assert_eq!(e["failed_record"], 0);
        assert_eq!(e["stage"], "eac3.preroll");
        assert_eq!(e["status"], status);
        assert_eq!(e["reason"], reason);
        assert_eq!(e["cause"], json!(cause));
    }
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
    // AAC starts with one priming packet. Movie PTS selects through
    // sample #465 (5.994708 s), independently of the transport shift.
    assert_eq!(timed["data"]["additional_records"], 79);
    assert_eq!(timed["data"]["output"]["records"], 156);
    assert_eq!(timed["data"]["output"]["end_inclusive"], 465);
    let last = report(&["query", "timing", TRAIN, "--record", "465"]);
    assert_eq!(last["data"]["rows"][0]["pts_us"], 5_994_708);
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

#[cfg(feature = "deep-analysis")]
#[test]
fn pts_clips_include_the_last_displayed_pictures_continuation() {
    let dir = tempfile::tempdir().unwrap();
    for (end, pictures) in [("40ms", 1), ("280ms", 7)] {
        let output = dir.path().join(format!("clip-{end}.mp4"));
        let path = output.to_str().unwrap();
        let clip = report(&[
            "extract",
            "../decode/tests/paff-samples.mp4",
            "--from",
            "0ms",
            "--to",
            end,
            "--require-complete",
            "--output",
            path,
        ]);
        assert_eq!(clip["data"]["matched_timed_records"], pictures);
        assert_eq!(clip["data"]["output"]["tracks"][0]["records"], pictures * 2);
        let checked = report(&["doctor", path, "--decode", "--require-complete"]);
        assert_eq!(checked["coverage"]["decode"]["checked"], pictures);
        assert_eq!(checked["coverage"]["decode"]["failed"], 0);
    }
}

#[cfg(feature = "deep-analysis")]
#[test]
fn split_fields_report_a_clip_ending_after_the_first_field_as_incomplete() {
    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().join("partial.mp4");
    let path = output.to_str().unwrap();
    let clip = report(&[
        "extract",
        "../decode/tests/paff-samples.mp4",
        "--start",
        "1",
        "--end",
        "13",
        "--output",
        path,
    ]);
    assert_eq!(clip["data"]["output"]["tracks"][0]["records"], 13);
    let checked = json_status(&["doctor", path, "--decode", "--require-complete"], 5);
    let decode = &checked["coverage"]["decode"];
    assert_eq!(decode["checked"], 6);
    assert_eq!(decode["unavailable"], 1);
    assert_eq!(decode["exceptions"][0]["record"], 13);
    assert_eq!(decode["exceptions"][0]["reason"], "missing_prerequisite");
}

#[cfg(feature = "deep-analysis")]
#[test]
fn av2_doctor_checks_a_standalone_redisplay_once_in_either_output_order() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("repeat.ivf");
    for hint in [1, 3] {
        std::fs::write(&path, analyzer_inputs::demo::build_av2_repeat_ivf(hint)).unwrap();
        let result = report(&[
            "doctor",
            path.to_str().unwrap(),
            "--decode",
            "--record",
            "2",
            "--require-complete",
        ]);
        let coverage = &result["coverage"]["decode"];
        assert_eq!(coverage["selected"], 1);
        assert_eq!(coverage["checked"], 1);
        assert_eq!(coverage["failed"], 0);
    }
}

fn av2_short_last_tile(keep: usize) -> Vec<u8> {
    let original = include_bytes!("../../../inputs/tests/svt-av2.ivf");
    // The final tile starts at byte 544. Keep the complete header and
    // trailing bit, and repair both the OBU and enclosing IVF lengths.
    let mut ivf = original[..544 + keep].to_vec();
    ivf.push(0x80);
    ivf[532] = u8::try_from(ivf.len() - 533).unwrap();
    let size = u32::try_from(ivf.len() - 298).unwrap();
    ivf[286..290].copy_from_slice(&size.to_le_bytes());
    ivf
}

#[test]
fn av2_doctor_keeps_a_rejected_obu_in_a_record_with_a_valid_picture() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("empty-tile.ivf");
    std::fs::write(&path, av2_short_last_tile(0)).unwrap();
    let file = path.to_str().unwrap();
    // No payload before the trailing bit. Assembly rejects the last OBU,
    // leaving only the preceding, independently inspectable producer.
    let pictures = report(&["query", "pictures", file, "--record", "1"]);
    let rows = pictures["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["picture"], 1);
    assert!(rows[0]["display"].is_null());
    let issues = report(&["query", "issues", file, "--record", "1"]);
    let issue = &issues["data"]["rows"][0];
    assert_eq!(issue["code"], "AV2_ASSEMBLY_INVALID");
    assert_eq!(issue["record"], 1);
    assert_eq!(issue["packet"], 1);
    assert_eq!(issue["severity"], "Error");
    let check = |options: &[&str]| {
        let mut args = vec!["doctor", file, "--fail-on", "error"];
        args.extend_from_slice(options);
        let doc = json_status(&args, 3);
        let findings = doc["diagnostics"].as_array().unwrap();
        assert_eq!(findings.len(), 1);
        let finding = &findings[0];
        assert_eq!(finding["id"], issue["issue"]);
        assert_eq!(finding["code"], issue["code"]);
        assert_eq!(finding["frame_id"], 1);
        if options.contains(&"--decode") {
            let coverage = &doc["coverage"]["decode"];
            assert_eq!(coverage["checked"], 1);
            assert_eq!(coverage["failed"], 0);
        }
    };
    check(&[]);
    check(&["--check", "integrity", "--record", "1"]);
    #[cfg(feature = "deep-analysis")]
    check(&["--decode", "--record", "1"]);
    let clean = report(&["doctor", file, "--record", "0", "--fail-on", "error"]);
    assert_eq!(clean["diagnostics"], json!([]));
}

#[cfg(feature = "deep-analysis")]
#[test]
fn av2_doctor_does_not_skip_a_broken_producer_when_the_final_display_is_good() {
    // One byte of coded tile data passes assembly, but cannot be decoded.
    // Its output precedes the delayed picture, which still reconstructs.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("broken.ivf");
    std::fs::write(&path, av2_short_last_tile(1)).unwrap();
    let file = path.to_str().unwrap();
    let selected = report(&["video", "pixel", file, "--display", "2", "--xy", "0,0"]);
    assert_eq!(selected["selection"]["picture"], 1);
    assert_eq!(selected["data"]["samples"]["y"], 72);
    let doc = json_status(&["doctor", file, "--decode", "--fail-on", "error"], 3);
    let coverage = &doc["coverage"]["decode"];
    assert_eq!(coverage["selected"], 2);
    assert_eq!(coverage["checked"], 2);
    assert_eq!(coverage["failed"], 1);
    assert_eq!(coverage["exceptions"][0]["record"], 1);
    assert_eq!(coverage["exceptions"][0]["picture"], 2);
    assert_eq!(doc["diagnostics"][0]["code"], "DECODE_FAILED");
}

#[cfg(feature = "deep-analysis")]
#[test]
fn av2_high_chroma_pixels_need_no_declaration_and_doctor_reports_only_real_checks() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("chroma.av2");
    let file = path.to_str().unwrap();
    let pixel = || {
        report(&[
            "video",
            "pixel",
            file,
            "--picture",
            "0",
            "--xy",
            "0,0",
            "--require-complete",
        ])
    };
    // AVM 1.0.0 10-bit keys. Remove only the prefix metadata group.
    for (key, hash) in [
        (
            &include_bytes!("../../../../codec/av2/tests/data/avm-422-cdef-edge.obu")[..590],
            27..54,
        ),
        (
            &include_bytes!("../../../../codec/av2/tests/data/avm-444-cdef-edge.obu")[..752],
            26..53,
        ),
    ] {
        std::fs::write(&path, key).unwrap();
        let declared = pixel();
        assert_eq!(
            declared["data"]["frame"]["picture_hash"]["status"],
            "verified"
        );

        let bare = [&key[..hash.start], &key[hash.end..]].concat();
        std::fs::write(&path, bare).unwrap();
        let plain = pixel();
        assert_eq!(plain["data"]["samples"], declared["data"]["samples"]);
        assert!(plain["data"]["frame"].get("picture_hash").is_none());
        let doc = report(&["doctor", file, "--decode", "--require-complete"]);
        let decode = &doc["coverage"]["decode"];
        assert_eq!(decode["checked"], 1);
        assert_eq!(decode["failed"], 0);
        assert!(decode.get("picture_hashes").is_none());

        let mut damaged = key.to_vec();
        damaged[hash.end - 2] ^= 1;
        std::fs::write(&path, damaged).unwrap();
        let doc = json_status(&["doctor", file, "--decode", "--fail-on", "error"], 3);
        let decode = &doc["coverage"]["decode"];
        assert_eq!(decode["failed"], 1);
        assert_eq!(decode["exceptions"][0]["reason"], "picture_hash.mismatch");
        assert!(decode.get("picture_hashes").is_none());
    }
}

#[cfg(feature = "deep-analysis")]
#[test]
fn av2_whole_frame_hash_verifies_pixels_without_assigning_component_results() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hash.av2");
    let file = path.to_str().unwrap();
    let output = dir.path().join("strict.png");
    let mut data = analyzer_inputs::demo::build_hashed_av2().to_vec();
    for (corrupt, status) in [(false, "verified"), (true, "mismatch")] {
        if corrupt {
            let last_digest_byte = data.len() - 2;
            data[last_digest_byte] ^= 1;
        }
        std::fs::write(&path, &data).unwrap();
        for selector in ["--display", "--picture"] {
            let pixel = report(&["video", "pixel", file, selector, "0", "--xy", "0,0"]);
            assert_eq!(pixel["data"]["samples"]["y"], 16);
            assert_eq!(
                pixel["data"]["frame"]["picture_hash"],
                json!({"method":"md5","status":status,"scope":"frame"})
            );
            assert_eq!(pixel["coverage"]["complete"], !corrupt);
        }
        let doc = json_status(
            &["doctor", file, "--decode", "--fail-on", "error"],
            if corrupt { 3 } else { 0 },
        );
        let decode = &doc["coverage"]["decode"];
        assert_eq!(decode["checked"], 1);
        assert_eq!(decode["failed"], u8::from(corrupt));
        assert_eq!(
            decode["picture_hashes"],
            json!([{"record":2,"track":0,"picture":0,"scope":"frame","method":"md5","status":status}])
        );
    }
    let strict = json_status(
        &[
            "video",
            "frame",
            file,
            "--record",
            "2",
            "--require-complete",
            "-o",
            output.to_str().unwrap(),
        ],
        5,
    );
    assert_eq!(strict["diagnostics"][0]["code"], "picture_hash_mismatch");
    assert_eq!(strict["data"]["written"], false);
    assert!(!output.exists());
}

#[cfg(feature = "deep-analysis")]
#[test]
fn av2_plane_mismatch_takes_precedence_over_a_valid_whole_frame_hash() {
    let mut data = analyzer_inputs::demo::build_hashed_av2().to_vec();
    // Same SVT key as codec/av2/tests/decode/hash.rs. Only Cb is altered.
    data.extend_from_slice(&[0x35, 0x20, 0xa2, 5, 8]);
    for digest in [
        0xe4a502c1ce9f7376b2a5eebf2257eca7u128,
        0xbcdb90c03d9e12371308b8dbb0f962fa ^ 1,
        0x4c566ede0edf54157bbbdf708ca8ae2a,
    ] {
        data.extend_from_slice(&digest.to_be_bytes());
    }
    data.push(0x80);
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mixed.av2");
    std::fs::write(&path, data).unwrap();
    let file = path.to_str().unwrap();
    let doc = json_status(&["doctor", file, "--decode", "--fail-on", "error"], 3);
    assert_eq!(doc["diagnostics"][0]["code"], "PICTURE_HASH_MISMATCH");
    let decode = &doc["coverage"]["decode"];
    assert_eq!(decode["checked"], 1);
    assert_eq!(decode["failed"], 1);
    let hashes = decode["picture_hashes"].as_array().unwrap();
    assert_eq!(hashes.len(), 1);
    let frame = report(&["video", "frame", file, "--picture", "0"]);
    let hash = &frame["data"]["frame"]["picture_hash"];
    assert_eq!(hash["method"], "md5");
    assert_eq!(hash["status"], "mismatch");
    assert_eq!(hash["components"], json!({"Y":true,"Cb":false,"Cr":true}));
    assert_eq!(hashes[0]["components"], hash["components"]);
}

#[cfg(feature = "deep-analysis")]
#[test]
fn av2_doctor_keeps_two_hashes_for_a_single_record_with_a_redisplay() {
    // Put the key and its repeat into one IVF record. Only the repeat's
    // declaration is wrong even though both outputs have identical pixels.
    let key = analyzer_inputs::demo::build_hashed_av2();
    let mut ivf = include_bytes!("../../../inputs/tests/svt-av2.ivf")[..44].to_vec();
    ivf.extend_from_slice(&key);
    ivf.extend_from_slice(&[1, 8, 3, 0x30, 0xc0, 0x0c]);
    ivf.extend_from_slice(&key[242..]);
    let last_digest_byte = ivf.len() - 2;
    ivf[last_digest_byte] ^= 1;
    ivf[24..28].copy_from_slice(&1u32.to_le_bytes());
    let size = u32::try_from(ivf.len() - 44).unwrap();
    ivf[32..36].copy_from_slice(&size.to_le_bytes());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bundle.ivf");
    std::fs::write(&path, ivf).unwrap();
    let file = path.to_str().unwrap();
    for (selector, id, status) in [
        ("--picture", "0", "verified"),
        ("--display", "0", "verified"),
        ("--display", "1", "mismatch"),
        ("--record", "0", "mismatch"),
    ] {
        let pixel = report(&["video", "pixel", file, selector, id, "--xy", "0,0"]);
        assert_eq!(pixel["data"]["samples"]["y"], 16);
        assert_eq!(pixel["data"]["frame"]["picture_hash"]["status"], status);
    }
    let doc = json_status(&["doctor", file, "--decode", "--fail-on", "error"], 3);
    let decode = &doc["coverage"]["decode"];
    assert_eq!(decode["selected"], 1);
    assert_eq!(decode["checked"], 1);
    assert_eq!(decode["failed"], 1);
    let hashes = decode["picture_hashes"].as_array().unwrap();
    assert_eq!(hashes.len(), 2);
    assert_eq!(hashes[0]["status"], "verified");
    assert_eq!(hashes[1]["status"], "mismatch");
    assert_eq!(hashes[1]["display"], 1);
    assert_eq!(decode["exceptions"][0]["display"], 1);
    for event in hashes {
        assert_eq!(event["record"], 0);
        assert_eq!(event["picture"], 0);
        assert_eq!(event["scope"], "frame");
        assert!(event.get("components").is_none());
    }
}

#[cfg(feature = "deep-analysis")]
#[test]
fn av2_redisplay_hash_belongs_only_to_the_requested_occurrence() {
    use analyzer_inputs::demo::{build_av2_repeat_ivf, build_hashed_av2};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("repeat.ivf");
    let file = path.to_str().unwrap();
    let key = build_hashed_av2();
    for (hint, explicit, implicit) in [(1, 1, 2), (3, 2, 1)] {
        // Give the SEF a digest for the wrong picture. Its implicit sibling
        // has the same target and trigger, but no declared hash.
        let mut ivf = build_av2_repeat_ivf(hint).to_vec();
        ivf.extend_from_slice(&key[242..]);
        let size = u32::try_from(ivf.len() - 542).unwrap();
        ivf[530..534].copy_from_slice(&size.to_le_bytes());
        std::fs::write(&path, ivf).unwrap();
        let displayed = |id: u32| report(&["video", "frame", file, "--display", &id.to_string()]);
        let ordinary = displayed(implicit);
        let repeat = displayed(explicit);
        assert_eq!(
            repeat["selection"]["action"],
            ordinary["selection"]["action"]
        );
        assert!(ordinary["data"]["frame"].get("picture_hash").is_none());
        assert_eq!(
            repeat["data"]["frame"]["picture_hash"]["status"],
            "mismatch"
        );
        let note = &repeat["diagnostics"][0];
        assert_eq!(note["record"], 2);
        assert_eq!(note["origin_record"], 1);
        assert_eq!(note["display"], explicit);
        // These two displays have no individual timestamps. Do not borrow
        // the IVF record's clock, even when comparing the file to itself.
        probe(&["compare", "frames", file, file, "--left-record", "2"], 4);
        // By record, both sides select the last occurrence and its own hash.
        let check = json_status(
            &[
                "compare",
                "frames",
                file,
                file,
                "--left-record",
                "2",
                "--right-record",
                "2",
                "--require-complete",
            ],
            if explicit == 2 { 5 } else { 0 },
        );
        let expected = if explicit == 2 { &repeat } else { &ordinary };
        for side in ["left_frame", "right_frame"] {
            let selected = &check["data"][side];
            assert_eq!(selected["display"], 2);
            assert_eq!(selected["origin_record"], 1);
            assert_eq!(
                selected["picture_hash"],
                expected["data"]["frame"]["picture_hash"]
            );
        }
        let doc = json_status(
            &[
                "doctor",
                file,
                "--record",
                "2",
                "--decode",
                "--fail-on",
                "error",
            ],
            3,
        );
        let decode = &doc["coverage"]["decode"];
        assert_eq!(decode["checked"], 1);
        assert_eq!(decode["failed"], 1);
        assert_eq!(decode["picture_hashes"].as_array().unwrap().len(), 1);
        for event in [&decode["picture_hashes"][0], &decode["exceptions"][0]] {
            assert_eq!(event["record"], 2);
            assert_eq!(event["picture"], 1);
            assert_eq!(event["display"], explicit);
            assert_eq!(event["action"], repeat["selection"]["action"]);
        }
    }
}

#[cfg(feature = "deep-analysis")]
#[test]
fn vvc_hash_verdicts_follow_the_producer_and_av2_counts_bundles_once() {
    let source = "../inputs/tests/svt-av2.ivf";
    let doc = report(&["doctor", source, "--decode", "--require-complete"]);
    let coverage = &doc["coverage"]["decode"];
    assert_eq!(coverage["selected"], 2);
    assert_eq!(coverage["checked"], 2);
    assert_eq!(coverage["failed"], 0);
    assert!(coverage.get("picture_hashes").is_none());

    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("hash.vvc");
    let output = dir.path().join("frame.png");
    let file = source.to_str().unwrap();
    let mut data = include_bytes!("../../../inputs/tests/vtm.vvc").to_vec();
    // The first suffix SEI carries MD5 for Y, Cb and Cr on the first picture.
    let header = [0, 0xc1, 0x84, 0x32, 0, 0];
    let offset = data
        .windows(header.len())
        .position(|n| n == header)
        .unwrap();
    data[offset + header.len() + 16] ^= 1;
    std::fs::write(&source, data).unwrap();
    let doc = json_status(
        &[
            "doctor",
            file,
            "--decode",
            "--require-complete",
            "--fail-on",
            "error",
        ],
        3,
    );
    let coverage = &doc["coverage"]["decode"];
    assert_eq!(coverage["selected"], 3);
    assert_eq!(coverage["checked"], 3);
    assert_eq!(coverage["failed"], 1);
    assert_eq!(coverage["exceptions"][0]["failed_record"], 5);
    assert_eq!(doc["diagnostics"][0]["code"], "PICTURE_HASH_MISMATCH");
    let hashes = coverage["picture_hashes"].as_array().unwrap();
    assert_eq!(hashes.len(), 3);
    for (i, record) in [5, 8, 11].into_iter().enumerate() {
        assert_eq!(hashes[i]["record"], record);
        assert_eq!(hashes[i]["picture"], i);
        assert_eq!(hashes[i]["method"], "md5");
        assert_eq!(
            hashes[i]["status"],
            if i == 0 { "mismatch" } else { "verified" }
        );
    }
    assert_eq!(
        hashes[0]["components"],
        json!({"Y":true,"Cb":false,"Cr":true})
    );
    for selector in ["--display", "--picture"] {
        let strict = json_status(
            &[
                "video",
                "frame",
                file,
                selector,
                "0",
                "--require-complete",
                "-o",
                output.to_str().unwrap(),
            ],
            5,
        );
        assert_eq!(
            strict["data"]["frame"]["picture_hash"]["components"],
            hashes[0]["components"]
        );
        assert_eq!(strict["diagnostics"][0]["code"], "picture_hash_mismatch");
        assert_eq!(strict["data"]["written"], false);
        assert!(!output.exists());
    }
}

#[cfg(feature = "deep-analysis")]
#[test]
fn picture_hash_evidence_belongs_to_the_base_layer_and_does_not_imply_a_failed_decode() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("layered.h265");
    let png = dir.path().join("strict.png");
    let path = source.to_str().unwrap();
    let original = include_bytes!("../../../../codec/hevc/tests/fixtures/layered-spatial.h265");
    for layer in [1u8, 0] {
        let mut bytes = original.to_vec();
        let offset = bytes
            .windows(5)
            .position(|n| n == [0x50, (layer << 3) | 1, 132, 49, 0])
            .unwrap();
        bytes[offset + 5] ^= 1;
        std::fs::write(&source, bytes).unwrap();
        let doc = json_status(
            &[
                "doctor",
                path,
                "--decode",
                "--require-complete",
                "--fail-on",
                "error",
            ],
            if layer == 0 { 3 } else { 0 },
        );
        let coverage = &doc["coverage"]["decode"];
        assert_eq!(coverage["checked"], 3);
        let results = coverage["picture_hashes"].as_array().unwrap();
        assert_eq!(results.len(), 3);
        assert_eq!(results[0]["record"], 3);
        assert_eq!(results[0]["method"], "md5");
        assert_eq!(
            results[0]["components"],
            json!({"Y":layer == 1,"Cb":true,"Cr":true})
        );
        assert!(results[1..].iter().all(|r| r["status"] == "verified"));
        if layer == 1 {
            assert_eq!(results[0]["status"], "verified");
            assert_eq!(coverage["failed"], 0);
            continue;
        }
        assert_eq!(results[0]["status"], "mismatch");
        assert_eq!(coverage["failed"], 1);
        assert_eq!(doc["diagnostics"][0]["code"], "PICTURE_HASH_MISMATCH");
        let args = [
            "video",
            "frame",
            path,
            "--record",
            "3",
            "-o",
            png.to_str().unwrap(),
        ];
        let strict = json_status(&[&args[..], &["--require-complete"]].concat(), 5);
        assert_eq!(
            strict["data"]["frame"]["picture_hash"]["status"],
            "mismatch"
        );
        assert_eq!(strict["diagnostics"][0]["code"], "picture_hash_mismatch");
        assert_eq!(strict["data"]["written"], false);
        assert!(!png.exists());
        let preview = report(&args);
        assert_eq!(preview["data"]["written"], true);
        assert_eq!(preview["status"], "partial");
        assert!(image::open(&png).is_ok());
    }
}

#[cfg(feature = "deep-analysis")]
fn write_first_suffix(path: &std::path::Path, messages: &[u8]) {
    let original = include_bytes!("../../../../codec/hevc/tests/fixtures/slices.h265");
    // After the second slice of the first picture and before the next VCL.
    let end = original
        .windows(6)
        .position(|b| b == [0, 0, 0, 1, 2, 1])
        .unwrap();
    let data = [
        &original[..end],
        &[0, 0, 1, 0x50, 1],
        messages,
        &[0x80],
        &original[end..],
    ]
    .concat();
    std::fs::write(path, data).unwrap();
}

#[cfg(feature = "deep-analysis")]
#[test]
fn suffix_inspection_limits_do_not_invent_a_picture_hash_or_block_strict_export() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("many.h265");
    let path = source.to_str().unwrap();
    let mut message = vec![5, 16];
    message.extend([0x41; 16]);
    write_first_suffix(&source, &message.repeat(4097));
    let doc = report(&[
        "doctor",
        path,
        "--decode",
        "--fail-on",
        "error",
        "--require-complete",
    ]);
    assert_eq!(doc["coverage"]["decode"]["failed"], 0);
    assert!(doc["coverage"]["decode"].get("picture_hashes").is_none());
    let png = dir.path().join("output.png");
    let result = report(&[
        "video",
        "frame",
        path,
        "--record",
        "3",
        "--require-complete",
        "-o",
        png.to_str().unwrap(),
    ]);
    assert!(result["data"]["frame"].get("picture_hash").is_none());
    assert_eq!(result["data"]["written"], true);
    assert_eq!(image::image_dimensions(&png).unwrap(), (126, 110));
}

#[cfg(feature = "deep-analysis")]
#[test]
fn unrelated_suffix_truncation_is_unverified_even_after_a_valid_hash() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("incomplete.h265");
    let path = source.to_str().unwrap();
    for prefix in [&[][..], &[132, 7, 1, 0x48, 0x2b, 0x2d, 0x92, 0xb8, 0x1f]] {
        write_first_suffix(&source, &[prefix, &[5, 16, 0x41]].concat());
        let args = [
            "doctor",
            path,
            "--record",
            "3",
            "--decode",
            "--fail-on",
            "error",
        ];
        let doc = report(&args);
        let decode = &doc["coverage"]["decode"];
        assert_eq!(decode["failed"], 0);
        assert_eq!(decode["unavailable"], 1);
        assert_eq!(decode["exceptions"][0]["reason"], "unverified_picture_hash");
        assert_eq!(decode["picture_hashes"][0]["status"], "incomplete");
        assert_eq!(decode["picture_hashes"][0]["cause"], "wire.unexpected_eof");
        assert_eq!(doc["diagnostics"], json!([]));
        json_status(&[&args[..], &["--require-complete"]].concat(), 5);
        let preview = report(&["video", "frame", path, "--record", "3"]);
        assert_eq!(
            preview["data"]["frame"]["picture_hash"]["status"],
            "incomplete"
        );
        assert_eq!(preview["diagnostics"][0]["code"], "picture_hash_incomplete");
    }
}

#[cfg(feature = "deep-analysis")]
#[test]
fn reserved_hash_methods_are_unavailable_and_bad_lengths_are_invalid() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("suffix.h265");
    let original = include_bytes!("../../../../codec/hevc/tests/fixtures/layered-spatial.h265");
    for (method, expected, exit) in [(99, "unsupported", 5), (1, "invalid", 3)] {
        let mut bytes = original.to_vec();
        let offset = bytes
            .windows(5)
            .position(|n| n == [0x50, 1, 132, 49, 0])
            .unwrap();
        bytes[offset + 4] = method;
        std::fs::write(&source, bytes).unwrap();
        let doc = json_status(
            &[
                "doctor",
                source.to_str().unwrap(),
                "--decode",
                "--record",
                "3",
                "--require-complete",
                "--fail-on",
                "error",
            ],
            exit,
        );
        let evidence = &doc["coverage"]["decode"]["picture_hashes"][0];
        assert_eq!(evidence["status"], expected);
        if method == 99 {
            assert_eq!(evidence["hash_type"], 99);
            assert_eq!(doc["coverage"]["complete"], false);
            assert_eq!(doc["diagnostics"], json!([]));
        } else {
            assert_eq!(evidence["cause"], "wire.invalid_data");
            assert_eq!(doc["diagnostics"][0]["code"], "PICTURE_HASH_INVALID");
        }
    }
}
