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
