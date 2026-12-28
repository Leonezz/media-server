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
fn hevc_paired_fields_expand_both_ends_of_a_pts_clip_in_decode_order() {
    for path in [
        "../decode/tests/field-tff.mp4",
        "../decode/tests/field-bff.mp4",
    ] {
        // A display occupies two records. In the second pair, picture 2
        // precedes its display owner 3 in the container.
        for (from, to, start, end, matches) in [
            ("83ms", "130ms", 1, 4, 1),
            ("166666us", "166667us", 2, 3, 1),
            ("166ms", "220ms", 2, 3, 1),
            ("0ms", "350ms", 1, 10, 4),
        ] {
            let clip = report(&[
                "extract",
                path,
                "--from",
                from,
                "--to",
                to,
                "--clock",
                "pts",
                "--no-snap-idr",
                "--dry-run",
            ]);
            let data = &clip["data"];
            assert_eq!(data["matched_timed_records"], matches);
            assert_eq!(data["output"]["start"], start);
            assert_eq!(data["output"]["end_inclusive"], end);
            assert_eq!(data["additional_records"], end - start + 1 - matches);
        }
        // The second source timestamp is a seek target, not another display start.
        probe(
            &[
                "extract",
                path,
                "--from",
                "120ms",
                "--to",
                "130ms",
                "--clock",
                "pts",
                "--no-snap-idr",
                "--dry-run",
            ],
            4,
        );
        let coded = report(&[
            "extract",
            path,
            "--from",
            "83ms",
            "--to",
            "84ms",
            "--clock",
            "dts",
            "--no-snap-idr",
            "--dry-run",
        ]);
        assert_eq!(coded["data"]["output"]["start"], 3);
        assert_eq!(coded["data"]["output"]["end_inclusive"], 3);
    }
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
