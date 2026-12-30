use super::*;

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
    // The headers have comparable scalars, but the coded slice data is still opaque.
    // A path filter cannot turn an incomplete read into proof of absence.
    assert_eq!(r["status"], "partial");
    let unresolved = fields("slice_header.direct_spatial_mv_pred_flag");
    assert_eq!(unresolved["data"]["counts"], json!({"unavailable": 1}));
    let flag = &unresolved["data"]["rows"][0];
    assert_eq!(flag["left"]["value"], true);
    assert!(flag["right"].is_null());
    for side in ["left", "right"] {
        assert!(
            unresolved["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .any(|d| {
                    d["code"] == "incomplete_syntax"
                        && d["side"] == side
                        && d["diagnostics"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .any(|reason| reason["code"] == "opaque_payload")
                })
        );
    }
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
    let missing = json_status(
        &[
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
            "absent",
            "--require-complete",
        ],
        5,
    );
    assert_eq!(missing["status"], "partial");
    assert_eq!(missing["data"]["rows"], json!([]));
    probe(&["compare", "fields", TRAIN, "--left-record", "453"], 2);
}

#[test]
fn complete_parameter_sets_distinguish_one_sided_fields_from_unknown_paths() {
    // An SPS and a PPS, with both RBSPs completely accounted for.
    for (left, right, status, side) in [
        ("0", "1", "left_only", "left"),
        ("1", "0", "right_only", "right"),
    ] {
        let result = report(&[
            "compare",
            "fields",
            RAW,
            "--left-record",
            left,
            "--right-record",
            right,
            "--layer",
            "frame",
            "--path",
            "h264_sps.rbsp.profile_idc",
            "--require-complete",
        ]);
        assert_eq!(result["status"], "ok");
        assert_eq!(result["data"]["counts"][status], 1);
        let row = &result["data"]["rows"][0];
        assert_eq!(row["status"], status);
        assert_eq!(row[side]["value"], 66);
    }
    probe(
        &[
            "compare",
            "fields",
            RAW,
            "--left-record",
            "0",
            "--right-record",
            "1",
            "--layer",
            "frame",
            "--path",
            "absent",
        ],
        2,
    );
}

#[cfg(feature = "deep-analysis")]
#[test]
fn vvc_frame_alignment_compares_the_selected_displays_not_the_trigger_timestamps() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("original.ts");
    let b = dir.path().join("shifted.ts");
    for (path, shift) in [(&a, 0), (&b, 5 * 3_003)] {
        std::fs::write(
            path,
            analyzer_inputs::demo::build_reordered_vvc_ts(shift, false),
        )
        .unwrap();
    }
    let (a, b) = (a.to_str().unwrap(), b.to_str().unwrap());
    let args = |left, right, id, tolerance| {
        [
            "compare",
            "frames",
            left,
            right,
            "--left-record",
            id,
            "--align",
            "pts",
            "--tolerance",
            tolerance,
            "--require-complete",
        ]
    };
    // A6 and B4 have identical PES PTS, but their displayed pictures are five frames apart.
    probe(&args(a, b, "6", "0us"), 4);
    probe(&args(a, b, "6", "166832us"), 4);
    let r = report(&args(a, b, "6", "166833us"));
    assert_eq!(r["selection"]["alignment"]["delta"], 166_833);
    assert_eq!(r["data"]["left_frame"]["pts_us"], 268_033);
    assert_eq!(r["data"]["right_frame"]["pts_us"], 434_866);
    // The EOB on A12 emits six displays. Only one matches this clock, and it is
    // not the last one, which a second lookup by record alone would pick.
    let r = report(&args(b, a, "7", "0us"));
    assert_eq!(r["selection"]["right_record"], 12);
    for (key, display, picture, origin) in [("left_frame", 1, 2, 3), ("right_frame", 6, 7, 8)] {
        let selected = &r["data"][key];
        assert_eq!(selected["display"], display);
        assert_eq!(selected["picture"], picture);
        assert_eq!(selected["origin_record"], origin);
        assert_eq!(selected["pts_us"], 468_233);
    }
    let r = report(&args(a, b, "12", "0us"));
    assert_eq!(r["data"]["left_frame"]["display"], 11);
    assert_eq!(r["data"]["right_frame"]["display"], 6);
    assert_eq!(r["data"]["right_frame"]["pts_us"], 635_066);
    for axis in ["record", "dts"] {
        let r = report(&[
            "compare",
            "frames",
            a,
            b,
            "--left-record",
            "12",
            "--align",
            axis,
        ]);
        assert_eq!(r["selection"]["right_record"], 12);
        assert_eq!(r["data"]["right_frame"]["display"], 11);
    }
}

#[cfg(feature = "deep-analysis")]
#[test]
fn vvc_frame_comparison_preserves_both_hash_results_even_for_identical_pixels() {
    let original = "../../codec/vvc/tests/vtm-mono8-p.vvc";
    let mut bytes = std::fs::read(original).unwrap();
    assert_eq!(bytes[286], 0x80);
    bytes[286] ^= 1;
    let dir = tempfile::tempdir().unwrap();
    let bad = dir.path().join("bad.vvc");
    std::fs::write(&bad, bytes).unwrap();
    let bad = bad.to_str().unwrap();
    for (a, b) in [(original, bad), (bad, original), (bad, bad)] {
        let mut args = vec![
            "compare",
            "frames",
            a,
            b,
            "--left-record",
            "5",
            "--right-record",
            "5",
        ];
        let partial = report(&args);
        args.push("--require-complete");
        let r = json_status(&args, 5);
        assert_eq!(r["data"], partial["data"]);
        assert_eq!(r["data"]["rows"][0]["native_difference"]["changed"], 0);
        let mut failed = Vec::new();
        for (side, key, file) in [("left", "left_frame", a), ("right", "right_frame", b)] {
            let expected = if file == bad {
                failed.push(side);
                "mismatch"
            } else {
                "verified"
            };
            assert_eq!(r["data"][key]["picture_hash"]["status"], expected);
        }
        let diagnostics = r["diagnostics"].as_array().unwrap();
        assert_eq!(diagnostics.len(), failed.len());
        for (d, side) in diagnostics.iter().zip(failed) {
            assert_eq!(d["code"], "picture_hash_mismatch");
            assert_eq!(d["side"], side);
            assert_eq!(d["record"], 5);
        }
    }
}

#[cfg(feature = "deep-analysis")]
#[test]
fn vvc_delayed_hash_failure_identifies_the_producer_and_the_release() {
    let mut bytes = reordered_vvc_ols();
    // Corrupt only the first picture's DPH.
    bytes[342] ^= 1;
    let dir = tempfile::tempdir().unwrap();
    let bad = dir.path().join("delayed.vvc");
    std::fs::write(&bad, bytes).unwrap();
    let file = bad.to_str().unwrap();
    for r in [
        json_status(
            &[
                "video",
                "frame",
                file,
                "--display",
                "0",
                "--require-complete",
            ],
            5,
        ),
        json_status(
            &[
                "compare",
                "frames",
                file,
                file,
                "--left-record",
                "16",
                "--right-record",
                "16",
                "--require-complete",
            ],
            5,
        ),
    ] {
        let d = &r["diagnostics"][0];
        assert_eq!(d["code"], "picture_hash_mismatch");
        assert_eq!(d["record"], 7);
        assert_eq!(d["origin_record"], 7);
        assert_eq!(d["trigger_record"], 16);
        assert_eq!(d["display"], 0);
        assert_eq!(d["picture"], 0);
    }
}

#[cfg(feature = "deep-analysis")]
#[test]
fn native_comparisons_catch_low_bit_changes_and_decline_mixed_units() {
    let ten = "../decode/tests/vp9-10.ivf";
    let twelve = "../decode/tests/vp9-12.ivf";
    let compare = |right| {
        report(&[
            "compare",
            "frames",
            ten,
            right,
            "--left-record",
            "0",
            "--right-record",
            "1",
        ])
    };
    let r = compare(ten);
    assert_eq!(r["data"]["native_comparison"], "sample_codes");
    let y = &r["data"]["rows"][0];
    // First two 66×50 luma planes in the FFmpeg raw yuv420p10le fixture.
    assert_eq!(y["difference"]["changed"], 56);
    assert_eq!(y["native_difference"]["changed"], 97);
    assert_eq!(y["native_difference"]["max_abs"], 23.);
    let mixed = compare(twelve);
    assert_eq!(mixed["data"]["native_comparison"], "bit_depth_mismatch");
    assert!(mixed["data"]["rows"][0]["native_difference"].is_null());
    assert_eq!(mixed["data"]["rows"][0]["difference"]["samples"], 3300);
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

#[cfg(feature = "deep-analysis")]
#[test]
fn alpha_differences_are_measured_in_their_own_units_and_intra_has_no_motion() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("alpha.mkv");
    let mut file = b"\x1a\x45\xdf\xa3\x8b\x42\x82\x88matroska\x18\x53\x80\x67\xff\
        \x16\x54\xae\x6b\x9d\xae\x9b\xd7\x81\x01\x73\xc5\x81\x01\x83\x81\x01\
        \x86\x88V_PRORES\x63\xa2\x84ap4h\x1f\x43\xb6\x75\xff\xe7\x80"
        .to_vec();
    // Four identical 4:4:4 pictures. Change one low alpha bit, switch to
    // eight bits, and then omit the alpha partition entirely.
    for (i, alpha) in [
        &[0xa0, 0, 0, 0x7f, 0x80][..],
        &[0xa0, 0, 0x80, 0x7f, 0x80],
        &[0xa0, 0, 0x7f, 0x80],
        &[],
    ]
    .into_iter()
    .enumerate()
    {
        let depth = [2, 2, 1, 0][i];
        let mut raw = vec![
            0, 20, 0, 1, b't', b'e', b's', b't', 0, 16, 0, 16, 0xc0, 0x13, 1, 1, 1, depth, 0, 0,
            0x40, 0, 0, 0, 0, 0, 1, 0x30, 0, 0,
        ];
        if depth != 0 {
            raw.extend([0x40, 5, 0, 2, 0, 2, 0, 2]);
        } else {
            raw.extend([0x30, 5, 0, 2, 0, 2]);
        }
        raw.extend([0x82, 0x30, 0x82, 0x30, 0x82, 0x30]);
        raw.extend_from_slice(alpha);
        raw[24] = (raw.len() - 20) as u8;
        raw[29] = (raw.len() - 30) as u8;
        file.extend([0xa3, 0x84 + raw.len() as u8, 0x81, 0, 40 * i as u8, 0x80]);
        file.extend(raw);
    }
    std::fs::write(&path, file).unwrap();
    let path = path.to_str().unwrap();
    let doctor = report(&["doctor", path, "--decode", "--require-complete"]);
    let decode = &doctor["coverage"]["decode"];
    assert_eq!(decode["checked"], 4);
    assert_eq!(decode["failed"], 0);
    assert_eq!(decode["unavailable"], 0);
    let compare = |left, right| {
        let r = report(&[
            "compare",
            "frames",
            path,
            path,
            "--left-record",
            left,
            "--right-record",
            right,
        ]);
        for row in &r["data"]["rows"].as_array().unwrap()[..3] {
            assert_eq!(row["native_difference"]["changed"], 0);
        }
        r["data"]["rows"][3].clone()
    };
    let a = compare("0", "1");
    assert_eq!(a["plane"], "A");
    assert_eq!(a["difference"]["changed"], 0);
    assert_eq!(a["native_difference"]["changed"], 256);
    assert_eq!(a["native_difference"]["max_abs"], 1.);
    let mixed = compare("0", "2");
    assert_eq!(mixed["left_bit_depth"], 16);
    assert_eq!(mixed["right_bit_depth"], 8);
    assert_eq!(mixed["difference"]["changed"], 256);
    assert!(mixed["native_difference"].is_null());
    for (l, r, side) in [("0", "3", "left_only"), ("3", "2", "right_only")] {
        let a = compare(l, r);
        assert_eq!(a["status"], side);
        assert!(a["difference"].is_null());
        assert!(a["native_difference"].is_null());
    }
    probe(&["video", "motion", path, "--record", "0"], 4);
    probe(
        &["video", "refs", path, "--record", "0", "--mode", "used"],
        4,
    );
    assert_eq!(
        report(&["video", "blocks", path, "--record", "0"])["status"],
        "ok"
    );
}
