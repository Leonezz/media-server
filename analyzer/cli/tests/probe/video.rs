use super::*;

#[cfg(feature = "deep-analysis")]
mod av2;
#[cfg(feature = "deep-analysis")]
#[path = "../../../../codec/vvc/tests/support/wpp.rs"]
mod wpp;

#[test]
fn video_clocks_require_time_before_opening_the_input() {
    for (target, clock) in [
        ("--record", "pts"),
        ("--frame", "dts"),
        ("--picture", "arrival"),
        ("--display", "pts"),
    ] {
        let args = [
            "video",
            "blocks",
            "missing.ivf",
            target,
            "1",
            "--clock",
            clock,
        ];
        assert!(probe(&args, 2).is_empty());
    }
}

#[cfg(not(feature = "deep-analysis"))]
#[test]
fn av2_blocks_require_a_decoder_build() {
    let caps = report(&["capabilities", "--codec", "av2"]);
    let video = &caps["data"]["codecs"][0]["video"];
    for op in ["blocks", "motion", "pixel", "trace", "verified_references"] {
        assert_eq!(video[op], "not_built");
    }
    for model in [
        "block_model",
        "motion_model",
        "motion_denominator",
        "trace_model",
        "trace_modes",
        "trace_fractional_filters",
        "trace_fractional_max_luma_leaf_side",
        "trace_scaled_max_luma_leaf_side",
        "trace_wedge_max_luma_leaf_side",
        "trace_difference_mask_max_luma_leaf_side",
        "trace_compound_max_luma_leaf_side",
        "trace_blends",
        "trace_scaled_blends",
        "trace_difference_mask_components",
        "trace_translation_components",
        "trace_translation_bit_depths",
        "trace_chroma_layouts",
    ] {
        assert!(video.get(model).is_none());
    }
    for op in ["blocks", "motion"] {
        probe(
            &["video", op, "../inputs/tests/svt-av2.ivf", "--picture", "0"],
            4,
        );
    }
    for file in ["../inputs/tests/svt-av2.ivf", "../inputs/tests/vtm.vvc"] {
        probe(
            &["video", "refs", file, "--picture", "0", "--mode", "used"],
            4,
        );
    }
}

#[test]
fn av2_depth_and_segmentation_displays_are_explicit_only() {
    use analyzer_core::presentation::AuxiliaryPlane;

    let dir = tempfile::tempdir().unwrap();
    for (plane, label) in [
        (AuxiliaryPlane::Depth, "depth"),
        (AuxiliaryPlane::Segmentation, "segmentation"),
        (AuxiliaryPlane::GainMap, "gain_map"),
        (AuxiliaryPlane::Unspecified(137), "unspecified"),
        (AuxiliaryPlane::Reserved(203), "reserved"),
    ] {
        let path = dir.path().join(format!("{label}.mp4"));
        std::fs::write(&path, analyzer_inputs::demo::build_av2_auxiliary_mp4(plane)).unwrap();
        let file = path.to_str().unwrap();
        let pictures = report(&["query", "pictures", file]);
        let pictures = pictures["data"]["rows"].as_array().unwrap();
        assert_eq!(pictures.len(), 6);
        for [colour, mask] in pictures.as_chunks::<2>().0 {
            assert!(colour.get("auxiliary").is_none());
            assert_eq!(mask["auxiliary"], label);
            if let AuxiliaryPlane::Unspecified(code) | AuxiliaryPlane::Reserved(code) = plane {
                assert_eq!(mask["auxiliary_type"], code);
            }
        }
        let query = report(&["query", "displays", file]);
        let rows = query["data"]["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 6);
        for (i, [colour, auxiliary]) in rows.as_chunks::<2>().0.iter().enumerate() {
            assert!(colour.get("auxiliary").is_none());
            assert!(colour.get("alpha_display").is_none());
            assert_eq!(auxiliary["auxiliary"], label);
            assert_eq!(auxiliary["record"], colour["record"]);
            assert_eq!(colour["pts_us"], i * 40_000);
            assert_eq!(auxiliary["pts_us"], colour["pts_us"]);
        }
        let timing = report(&["compare", "timing", file, file]);
        assert_eq!(timing["data"]["rows"].as_array().unwrap().len(), 3);

        #[cfg(feature = "deep-analysis")]
        {
            let pixel =
                |selector, id| report(&["video", "pixel", file, selector, id, "--xy", "50,32"]);
            let colour = pixel("--display", "2");
            let by_record = pixel("--record", "2");
            let timed = report(&[
                "video", "pixel", file, "--time", "40ms", "--clock", "pts", "--xy", "50,32",
            ]);
            for texture in [&colour, &by_record, &timed] {
                assert_eq!(texture["data"]["samples"]["y"], 168);
                assert!(texture["data"]["samples"]["alpha"].is_null());
                assert_eq!(texture["data"]["av2_block"]["unit_id"], 5);
                assert!(texture["data"]["preview"]["rgb"].is_array());
            }
            for selected in [pixel("--display", "3"), pixel("--picture", "3")] {
                assert_eq!(selected["data"]["samples"]["y"], 166);
                assert!(selected["data"]["samples"]["alpha"].is_null());
                assert_eq!(selected["data"]["av2_block"]["unit_id"], 6);
                if matches!(plane, AuxiliaryPlane::Depth | AuxiliaryPlane::Segmentation) {
                    assert_eq!(selected["data"]["samples"]["cb"], 202);
                    assert_eq!(selected["data"]["samples"]["cr"], 78);
                    assert!(selected["data"]["frame"]["matrix"].is_null());
                    assert_eq!(selected["data"]["preview"]["rgb"], serde_json::Value::Null);
                }
            }
            if matches!(plane, AuxiliaryPlane::Depth | AuxiliaryPlane::Segmentation) {
                let png = dir.path().join(format!("{label}.png"));
                probe(
                    &[
                        "video",
                        "frame",
                        file,
                        "--display",
                        "3",
                        "-o",
                        png.to_str().unwrap(),
                    ],
                    4,
                );
                assert!(!png.exists());
            }
        }
    }
}

#[test]
fn av2_mp4_point_exposes_original_units_and_never_substitutes_an_excluded_mask() {
    let file = "../inputs/tests/av2-alpha-embedded.mp4";
    let options = ["--av2-operating-point", "0:0:0", "--av2-complete-stream"];
    let chosen = |args: &[&str]| report(&[args, &options].concat());
    let pictures = chosen(&["query", "pictures", file]);
    assert_eq!(pictures["source"]["av2_complete_stream"], true);
    let rows = pictures["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    for (i, row) in rows.iter().enumerate() {
        assert_eq!(row["record"], i + 1);
        assert_eq!(row["unit_ids"], serde_json::json!([3 + 2 * i]));
        assert_eq!(
            row["av2_operating_point_set"],
            serde_json::json!({"record":0,"unit_id":1})
        );
    }
    for id in ["0", "3"] {
        let args = ["inspect", file, "--record", id];
        assert_eq!(chosen(&args)["data"], report(&args)["data"]);
    }
    probe(&["info", file, "--av2-operating-point", "0:1:0"], 1);
    #[cfg(feature = "deep-analysis")]
    {
        let texture = chosen(&["video", "pixel", file, "--picture", "1", "--xy", "50,32"]);
        assert_eq!(texture["data"]["samples"]["y"], 168);
        assert!(texture["data"]["samples"]["alpha"].is_null());
        // The container still requires opacity for composed display.
        probe(
            &[&["video", "frame", file, "--display", "1"][..], &options].concat(),
            4,
        );
    }
}

#[test]
fn av2_embedded_alpha_keeps_masks_queryable_but_only_times_colour_presentations() {
    // Three 64×64 AVM texture/opacity pairs in one av02 sample entry. Each
    // physical sample has two coded pictures with the same composition time.
    let file = "../inputs/tests/av2-alpha-embedded.mp4";
    let query = report(&["query", "displays", file]);
    let rows = query["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 6);
    for (i, [colour, mask]) in rows.as_chunks::<2>().0.iter().enumerate() {
        assert_eq!(colour["alpha_display"], 2 * i + 1);
        assert_eq!(mask["auxiliary"], "alpha");
        assert_eq!(colour["record"], mask["record"]);
        assert_eq!(colour["pts_us"], 40_000 * i);
        assert_eq!(mask["pts_us"], colour["pts_us"]);
    }
    let timing = report(&["compare", "timing", file, file]);
    assert_eq!(timing["data"]["rows"].as_array().unwrap().len(), 3);
    #[cfg(feature = "deep-analysis")]
    {
        // Independent AVM 1.0.0 luma samples differ at this point in pair 2.
        let pixel = |selector, id| report(&["video", "pixel", file, selector, id, "--xy", "50,32"]);
        let colour = pixel("--display", "2");
        let timed = report(&[
            "video", "pixel", file, "--time", "40ms", "--clock", "pts", "--xy", "50,32",
        ]);
        assert_eq!(timed, colour);
        let mask = pixel("--picture", "3");
        let samples = &colour["data"]["samples"];
        assert_eq!(samples["y"], 168);
        assert_eq!(samples["alpha"]["bit_depth"], 8);
        assert_eq!(samples["alpha"]["value"], 166);
        assert_eq!(mask["data"]["samples"]["y"], 166);
        assert!(mask["data"]["samples"]["alpha"].is_null());
        let texture_obu = &colour["data"]["av2_block"]["unit_id"];
        let mask_obu = &mask["data"]["av2_block"]["unit_id"];
        assert!(texture_obu.is_number() && mask_obu.is_number());
        assert_ne!(texture_obu, mask_obu);
        // The mask predicts from the current texture. Its alpha association
        // does not create a reference in the opposite direction.
        for (selector, index, source) in [("--display", "2", 0), ("--picture", "3", 2)] {
            let inputs = report(&[
                "video",
                "refs",
                file,
                selector,
                index,
                "--mode",
                "used",
                "--require-complete",
            ]);
            let rows = inputs["data"]["rows"].as_array().unwrap();
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["reference_picture"], source);
        }
    }
}

#[test]
fn av2_paired_video_is_one_timed_track_and_keeps_the_opacity_prerequisites() {
    for (file, count) in [
        ("../inputs/tests/av2-alpha.mp4", 1),
        ("../inputs/tests/av2-alpha-svt.mp4", 3),
        ("../inputs/tests/av2-alpha-late.mp4", 12),
    ] {
        let timing = report(&["compare", "timing", file, file]);
        let rows = timing["data"]["rows"].as_array().unwrap();
        assert_eq!(rows.len(), count, "{file}");
        for row in rows {
            assert_eq!(row["left"]["record"], row["right"]["record"]);
        }
        let plan = report(&[
            "extract",
            file,
            "--clock",
            "pts",
            "--from",
            "0ms",
            "--to",
            "40ms",
            "--dry-run",
        ]);
        assert_eq!(plan["data"]["matched_timed_records"], 1);
        #[cfg(feature = "deep-analysis")]
        {
            let doctor = report(&[
                "doctor",
                file,
                "--decode",
                "--require-complete",
                "--fail-on",
                "error",
            ]);
            assert_eq!(doctor["coverage"]["decode"]["checked"], count);
        }
    }
    let late = "../inputs/tests/av2-alpha-late.mp4";
    let clip = report(&[
        "extract",
        late,
        "--clock",
        "pts",
        "--from",
        "0ms",
        "--to",
        "80ms",
        "--dry-run",
    ]);
    assert_eq!(clip["data"]["matched_timed_records"], 2);
    assert_eq!(clip["data"]["output"]["records"], 12);
    probe(
        &[
            "extract",
            late,
            "--video-track",
            "1",
            "--records",
            "0..10",
            "--dry-run",
        ],
        2,
    );
    let mask = report(&[
        "compare",
        "timing",
        late,
        late,
        "--left-track",
        "1",
        "--right-track",
        "1",
    ]);
    let rows = mask["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 12);
    // Sample 6 owns the final presentation, despite being second in decode order.
    assert_eq!(rows[1]["left"]["record"], 6);
    assert_eq!(rows[1]["left"]["pts_us"], 440_000);
    for row in rows {
        assert_eq!(row["left"], row["right"]);
        assert_eq!(row["left"]["track"], 1);
    }
}

#[test]
fn delayed_vvc_display_queries_the_producers_candidate_lists() {
    let file = "../../codec/vvc/tests/vvenc-b.vvc";
    for (display, picture) in [3, 2, 4, 1, 6, 5, 7].into_iter().enumerate() {
        let from_origin = report(&["video", "refs", file, "--picture", &picture.to_string()]);
        let from_output = report(&["video", "refs", file, "--display", &display.to_string()]);
        assert_eq!(from_output["selection"]["picture"], picture);
        assert_eq!(from_output["data"]["poc"], display);
        assert_eq!(from_output["data"], from_origin["data"]);
        if display == 0 {
            assert_ne!(
                from_output["selection"]["record"],
                from_origin["selection"]["record"]
            );
        }
    }
    probe(&["video", "refs", file, "--display", "7"], 2);
}

#[test]
fn vvc_generated_references_keep_their_slots_without_inventing_records() {
    let file = "../../codec/vvc/tests/vtm-gdr-p.vvc";
    let mut records = Vec::new();
    for picture in 0..7usize {
        let result = report(&[
            "video",
            "refs",
            file,
            "--picture",
            &picture.to_string(),
            "--require-complete",
        ]);
        assert_eq!(result["coverage"]["complete"], true);
        assert_eq!(result["data"]["poc"], picture + 5);
        let rows = result["data"]["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 4);
        for (slot, row) in rows.iter().enumerate() {
            assert_eq!(row["slot"], slot);
            assert_eq!(row["list"], 0);
            assert_eq!(row["missing"], false);
            if slot < picture {
                assert_eq!(row["reference"], records[picture - slot - 1]);
                assert!(row.get("generated_poc").is_none());
            } else {
                assert_eq!(row.get("reference"), Some(&Value::Null));
                assert_eq!(row["generated_poc"], 4 + picture - slot);
            }
        }
        records.push(result["selection"]["record"].clone());
    }
    let users = report(&[
        "video",
        "refs",
        file,
        "--picture",
        "0",
        "--direction",
        "users",
    ]);
    let dependents: Vec<_> = users["data"]["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["record"].clone())
        .collect();
    assert_eq!(dependents, records[1..=4]);
    let doctor = report(&[
        "doctor",
        file,
        "--check",
        "references",
        "--fail-on",
        "warning",
    ]);
    assert_eq!(doctor["diagnostics"], json!([]));
}

#[cfg(feature = "deep-analysis")]
#[test]
fn av2_mp4_time_selects_the_occurrence_and_keeps_its_composition_time() {
    use analyzer_inputs::demo::{Av2SampleEntryKind, build_av2_mp4};

    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("timed.mp4");
    let file = path.to_str().unwrap();
    for (entry, fragmented, key_record) in [
        (Av2SampleEntryKind::Av02, false, 1),
        (Av2SampleEntryKind::Au02, true, 2),
    ] {
        std::fs::write(&path, build_av2_mp4(entry, fragmented)).unwrap();
        let pixel = |selector: &str, id: &str| {
            report(&["video", "pixel", file, selector, id, "--xy", "0,0"])
        };
        let key = pixel("--time", "0ms");
        assert_eq!(key["selection"]["record"], key_record);
        assert_eq!(key["selection"]["display"], 0);
        assert_eq!(key["data"]["samples"]["y"], 16);
        for record in 0..key_record {
            probe(
                &["video", "frame", file, "--record", &record.to_string()],
                4,
            );
        }
        let first = pixel("--time", "40ms");
        let second = pixel("--time", "80ms");
        assert_eq!(first["selection"]["record"], second["selection"]["record"]);
        for (timed, event, picture, y, pts) in
            [(&first, 1, 2, 44, 40_000), (&second, 2, 1, 72, 80_000)]
        {
            assert_eq!(timed["selection"]["display"], event);
            assert_eq!(timed["selection"]["picture"], picture);
            assert_eq!(timed["data"]["samples"]["y"], y);
            assert_eq!(timed["data"]["frame"]["pts_us"], pts);
            let shown = pixel("--display", &event.to_string());
            assert_eq!(shown["selection"], timed["selection"]);
            assert_eq!(shown["data"], timed["data"]);
        }
        let reconstructed = pixel("--picture", "1");
        assert_ne!(
            reconstructed["selection"]["record"],
            second["selection"]["record"]
        );
        assert!(reconstructed["selection"]["display"].is_null());
        assert_eq!(reconstructed["data"]["frame"]["pts_us"], 80_000);
        assert_eq!(reconstructed["data"]["samples"], second["data"]["samples"]);
        assert!(reconstructed["data"]["av2_block"]["unit_id"].is_number());
        assert_eq!(
            reconstructed["data"]["av2_block"],
            second["data"]["av2_block"]
        );
    }
}

#[cfg(feature = "deep-analysis")]
#[test]
fn av2_show_existing_displays_the_same_picture_twice_at_distinct_records() {
    let ivf = include_bytes!("../../../inputs/tests/svt-av2.ivf");
    let bytes = [&ivf[44..286], &[1, 8, 3, 0x30, 0xc0, 0x0c]].concat();
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("repeat.av2");
    std::fs::write(&path, bytes).unwrap();
    let file = path.to_str().unwrap();
    let pixel = |id| report(&["video", "pixel", file, "--display", id, "--xy", "0,0"]);
    let first = pixel("0");
    let second = pixel("1");
    assert_ne!(first["selection"]["record"], second["selection"]["record"]);
    assert_ne!(first["selection"]["action"], second["selection"]["action"]);
    let producer = &first["data"]["av2_block"];
    assert!(producer["unit_id"].is_number());
    assert_eq!(&second["data"]["av2_block"], producer);
    let redisplay = report(&["video", "blocks", file, "--display", "1", "--xy", "0,0"]);
    assert_eq!(&redisplay["data"]["rows"][0], producer);
    let pictures = report(&["query", "pictures", file]);
    assert!(
        pictures["data"]["rows"][0]["unit_ids"]
            .as_array()
            .unwrap()
            .contains(&producer["unit_id"])
    );
    for (event, result) in [first, second].iter().enumerate() {
        assert_eq!(result["selection"]["display"], event);
        assert_eq!(result["selection"]["picture"], 0);
        assert_eq!(result["data"]["samples"]["y"], 16);
        assert!(result["data"]["frame"]["pts_us"].is_null());
    }
    probe(&["video", "frame", file, "--display", "2"], 2);
}

#[cfg(feature = "deep-analysis")]
#[test]
fn an_av2_reconstruction_is_inspectable_before_its_display_and_keeps_the_producer() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("svt.av2");
    let file = path.to_str().unwrap();
    let ivf = include_bytes!("../../../inputs/tests/svt-av2.ivf");
    for end in [530, ivf.len()] {
        std::fs::write(&path, [&ivf[44..286], &ivf[298..end]].concat()).unwrap();
        let origin = report(&["video", "pixel", file, "--picture", "1", "--xy", "0,0"]);
        assert_eq!(origin["selection"]["record"], 4);
        assert!(origin["selection"]["display"].is_null());
        assert_eq!(origin["data"]["frame"]["picture_output"], "implicit");
        assert_eq!(origin["data"]["samples"]["y"], 72);
        let record = report(&["video", "pixel", file, "--record", "4", "--xy", "0,0"]);
        assert_eq!(record["selection"]["picture"], 1);
        assert!(record["selection"]["display"].is_null());
        assert_eq!(record["data"]["samples"], origin["data"]["samples"]);
        if end == 530 {
            probe(&["video", "frame", file, "--display", "2"], 2);
            continue;
        }
        let shown = report(&["video", "pixel", file, "--display", "2", "--xy", "0,0"]);
        assert_eq!(shown["selection"]["record"], 6);
        assert_eq!(shown["data"]["samples"], origin["data"]["samples"]);
    }
}

#[cfg(feature = "deep-analysis")]
#[test]
fn av2_pixel_selection_retains_each_occurrence_and_does_not_invent_ivf_pts() {
    let file = "../inputs/tests/svt-av2.ivf";
    for (selector, id, picture, display, y) in [
        ("--display", "0", 0, Some(0), 16),
        ("--display", "1", 2, Some(1), 44),
        ("--display", "2", 1, Some(2), 72),
        ("--picture", "1", 1, None, 72),
        ("--picture", "2", 2, None, 44),
        ("--record", "1", 1, Some(2), 72),
    ] {
        let result = report(&[
            "video",
            "pixel",
            file,
            selector,
            id,
            "--xy",
            "0,0",
            "--require-complete",
        ]);
        assert_eq!(result["selection"]["picture"], picture);
        assert_eq!(result["selection"]["display"], json!(display));
        assert_eq!(result["data"]["samples"]["y"], y);
        assert!(result["data"]["frame"]["pts_us"].is_null());
        let frame = &result["data"]["frame"];
        assert_eq!(frame["geometry"]["crop"]["width"], frame["width"]);
        assert_eq!(frame["geometry"]["crop"]["height"], frame["height"]);
        assert!(result["data"]["av2_block"]["unit_id"].is_number());
    }
    probe(&["video", "frame", file, "--time", "0ms"], 4);
    probe(&["video", "frame", file, "--display", "3"], 2);
    let histogram =
        |id| report(&["video", "histogram", file, "--display", id])["data"]["y"].clone();
    let first = histogram("1");
    let second = histogram("2");
    assert_ne!(first, second);
    for bins in [first, second] {
        assert_eq!(
            bins.as_array()
                .unwrap()
                .iter()
                .map(|n| n.as_u64().unwrap())
                .sum::<u64>(),
            128 * 96
        );
    }
}

#[cfg(feature = "deep-analysis")]
#[test]
fn vvc_frame_reports_the_preflight_cause_and_its_source_picture() {
    for (file, selector, index, record, detail) in [
        (
            "vtm-wpp-slices-joint128-closed-alf.vvc",
            "--display",
            "0",
            4,
            "VVC reconstruction exceeds the picture or reference buffer limit",
        ),
        (
            "vtm-spatial.vvc",
            "--picture",
            "5",
            12,
            "unsupported VVC reconstruction feature: reference picture resampling",
        ),
    ] {
        let file = format!("../../codec/vvc/tests/{file}");
        let output = Command::new(env!("CARGO_BIN_EXE_yams-probe"))
            .args(["video", "frame", &file, selector, index])
            .output()
            .unwrap();
        let text = String::from_utf8(output.stderr).unwrap();
        assert_eq!(output.status.code(), Some(4), "{text}");
        assert!(output.stdout.is_empty());
        assert!(
            text.contains(&format!(
                "frame #{record} could not be decoded at picture.preflight"
            )),
            "{text}"
        );
        assert!(text.contains(detail), "{text}");
    }
}

#[cfg(feature = "deep-analysis")]
#[test]
fn vvc_layer_selection_decodes_only_its_own_physical_picture() {
    let file = "../../codec/vvc/tests/vtm-ols.vvc";
    for (point, selected, excluded) in [("0:0", 7, "13"), ("1:0", 13, "7")] {
        let result = report(&[
            "video",
            "pixel",
            file,
            "--vvc-operating-point",
            point,
            "--picture",
            "0",
            "--xy",
            "8,8",
            "--require-complete",
        ]);
        assert_eq!(result["selection"]["record"], selected);
        assert!(result["data"]["frame"]["pts_us"].is_null());
        assert_eq!(
            result["data"]["frame"]["picture_hash"]["status"],
            "verified"
        );
        let samples = &result["data"]["samples"];
        assert_eq!(samples["bit_depth"], 10);
        for (name, code) in [("y", 64), ("cb", 196), ("cr", 437)] {
            assert_eq!(samples[name], code);
        }
        probe(
            &[
                "video",
                "frame",
                file,
                "--vvc-operating-point",
                point,
                "--record",
                excluded,
            ],
            4,
        );
    }
}

#[cfg(feature = "deep-analysis")]
#[test]
fn vvc_pixel_and_block_queries_expose_the_actual_colour_and_transform_choices() {
    let file = "../../codec/vvc/tests/vtm-act-palette-inter.vvc";
    for (index, enabled) in [("0", false), ("1", true)] {
        let pixel = report(&[
            "video",
            "pixel",
            file,
            "--picture",
            index,
            "--xy",
            "0,0",
            "--require-complete",
        ]);
        let cu = &pixel["data"]["coding_unit"];
        assert_eq!(cu["cu_act_enabled_flag"], enabled);
        assert_eq!(cu["mts_idx"], 0);
        assert_eq!(pixel["data"]["frame"]["picture_hash"]["status"], "verified");
        let blocks = report(&[
            "video",
            "blocks",
            file,
            "--picture",
            index,
            "--require-complete",
        ]);
        assert_eq!(blocks["data"]["rows"][0], *cu);
    }

    // Four explicit pairs per CTU, with every other CU carrying the inferred index.
    let blocks = report(&[
        "video",
        "blocks",
        "../../codec/vvc/tests/vtm-wpp-inter-mts.vvc",
        "--picture",
        "1",
        "--require-complete",
    ]);
    let rows = blocks["data"]["rows"].as_array().unwrap();
    assert!(rows.iter().all(|row| row["cu_act_enabled_flag"] == false));
    let explicit = rows
        .iter()
        .map(|row| row["mts_idx"].as_u64().unwrap())
        .filter(|&index| index != 0);
    assert!(explicit.eq([1, 2, 3, 4].repeat(4)));
}

#[cfg(feature = "deep-analysis")]
#[test]
fn vvc_native_samples_belong_to_the_selected_producer() {
    let file = "../inputs/tests/vtm.vvc";
    for (picture, record, codes) in [
        ("0", 5, [64, 196, 437]),
        ("1", 8, [174, 271, 512]),
        ("2", 11, [288, 346, 587]),
    ] {
        let result = report(&[
            "video",
            "pixel",
            file,
            "--picture",
            picture,
            "--xy",
            "8,8",
            "--require-complete",
        ]);
        assert_eq!(result["selection"]["record"], record);
        assert!(result["selection"]["display"].is_null());
        assert!(result["data"]["frame"]["pts_us"].is_null());
        assert_eq!(
            result["data"]["frame"]["picture_hash"]["status"],
            "verified"
        );
        let samples = &result["data"]["samples"];
        assert_eq!(samples["bit_depth"], 10);
        for (selector, id) in [
            ("--record", &record.to_string()[..]),
            ("--display", picture),
        ] {
            let selected = report(&["video", "pixel", file, selector, id, "--xy", "8,8"]);
            assert_eq!(&selected["data"]["samples"], samples);
            assert_eq!(
                selected["data"]["frame"]["picture_hash"],
                result["data"]["frame"]["picture_hash"]
            );
            assert_eq!(
                selected["selection"]["display"],
                picture.parse::<u32>().unwrap()
            );
        }
        for (name, code) in ["y", "cb", "cr"].into_iter().zip(codes) {
            assert_eq!(samples[name], code);
        }
        let histogram = report(&["video", "histogram", file, "--picture", picture]);
        assert_eq!(histogram["data"]["native_bin_width"], 16);
    }
}

#[cfg(feature = "deep-analysis")]
#[test]
fn local_block_maps_distinguish_direct_references_from_sample_dependencies() {
    for (codec, file) in [
        ("vvc", "../inputs/tests/vtm.vvc"),
        ("av2", "../inputs/tests/svt-av2.ivf"),
    ] {
        let report = report(&["capabilities", "--codec", codec]);
        let video = &report["data"]["codecs"][0]["video"];
        for operation in ["frame", "pixel", "histogram"] {
            assert_eq!(video[operation], "available");
        }
        if codec == "av2" {
            assert_eq!(video["block_model"], "av2_luma_blocks");
            assert_eq!(video["motion_model"], "av2_reference_slots");
            assert_eq!(video["motion_denominator"], 8);
            assert_eq!(video["coordinate_space"], "visible_luma");
            assert_eq!(video["trace_model"], "av2_unfiltered_translation");
            assert_eq!(
                video["trace_modes"],
                json!([
                    "av2_inactive_copy",
                    "av2_integer_translation",
                    "av2_fractional_translation",
                    "av2_scaled_translation",
                    "av2_affine_prediction",
                    "av2_compound_affine",
                    "av2_compound_translation"
                ])
            );
            assert_eq!(
                video["trace_blends"],
                json!([
                    "single_reference",
                    "equal_average",
                    "implicit_mask",
                    "cwp",
                    "difference_mask",
                    "wedge_mask"
                ])
            );
            assert_eq!(
                video["trace_difference_mask_components"],
                json!(["y", "cb", "cr"])
            );
            assert_eq!(video["trace_compound_max_luma_leaf_side"], 256);
            assert_eq!(video["trace_wedge_max_luma_leaf_side"], 64);
            assert_eq!(video["trace_difference_mask_max_luma_leaf_side"], 256);
            assert_eq!(
                video["trace_fractional_filters"],
                json!(["regular", "smooth", "sharp", "bilinear"])
            );
            assert_eq!(video["trace_fractional_max_luma_leaf_side"], 256);
            assert_eq!(video["trace_scaled_max_luma_leaf_side"], 256);
            assert_eq!(
                video["trace_scaled_blends"],
                json!([
                    "single_reference",
                    "equal_average",
                    "cwp",
                    "difference_mask",
                    "wedge_mask"
                ])
            );
            assert_eq!(
                video["trace_translation_components"],
                json!(["y", "cb", "cr"])
            );
            assert_eq!(video["trace_translation_bit_depths"], json!([8, 10]));
        } else {
            assert_eq!(video["trace_model"], "vvc_unfiltered_translation");
            assert_eq!(
                video["trace_deblocking"],
                json!({
                    "scope": "outside_possible_writes", "luma_margin": 7, "chroma_margin": 3
                })
            );
            assert_eq!(
                video["trace_blends"],
                json!(["single_list", "bidirectional_average"])
            );
            assert_eq!(
                video["trace_modes"],
                json!(["vvc_skip", "vvc_amvp_no_residual"])
            );
            assert_eq!(video["trace_weighted_bit_depths"], json!([8, 10, 12]));
        }
        assert_eq!(
            video["trace_chroma_layouts"],
            json!(["Yuv420", "Yuv422", "Yuv444"])
        );
        assert_eq!(video["trace"], "available");
        assert_eq!(video["max_trace_depth"], 3);
        assert_eq!(video["verified_references"], "available");
        for operation in ["blocks", "motion"] {
            assert_eq!(video[operation], "available");
            probe(
                &["video", operation, file, "--picture", "0", "--xy", "8,8"],
                0,
            );
        }
        probe(
            &["video", "trace", file, "--picture", "0", "--xy", "8,8"],
            4,
        );
        probe(
            &["video", "refs", file, "--picture", "0", "--mode", "used"],
            0,
        );
    }
}

#[cfg(feature = "deep-analysis")]
#[test]
fn vvc_two_list_average_uses_both_unrounded_inputs_and_reports_each_frontier() {
    let file = "../../codec/vvc/tests/vtm-bi-skip.vvc";
    for (component, xy, phase, values, output, count) in [
        ("y", "11,7", [[8, 6], [8, 10]], [5963, 8601], 455, 64),
        ("cb", "18,14", [[8, 22], [24, 10]], [5618, 7800], 419, 16),
        ("cr", "20,14", [[8, 22], [24, 10]], [6651, 8746], 481, 16),
    ] {
        let result = report(&[
            "video",
            "trace",
            file,
            "--picture",
            "2",
            "--xy",
            xy,
            "--component",
            component,
            "--require-complete",
        ]);
        let node = &result["data"]["graph"]["nodes"][0];
        assert_eq!(node["value"], output);
        assert_eq!(node["blend"], "bidirectional_average");
        let ops = node["operations"].as_array().unwrap();
        assert_eq!(ops.len(), 2);
        for (i, op) in ops.iter().enumerate() {
            assert_eq!(op["list"], i);
            assert_eq!(op["picture"], i);
            assert_eq!(op["poc"], 2 * i);
            assert_eq!(op["operation"], "vvc_skip");
            assert_eq!(op["slot"], 0);
            assert_eq!(op["phase"], json!(phase[i]));
            assert_eq!(op["interpolated"], values[i]);
            assert_eq!(op["edges"].as_array().unwrap().len(), count);
        }
    }
    // In the low-delay sequence, POC 2 can recurse into POC 1. Only
    // the L1 source (POC 0, intra) has no supported subgraph at depth 1.
    let file = "../../codec/vvc/tests/vtm-bi-references.vvc";
    let trace = |picture, depth, status| {
        json_status(
            &[
                "video",
                "trace",
                file,
                "--picture",
                picture,
                "--xy",
                "7,9",
                "--depth",
                depth,
                "--require-complete",
            ],
            status,
        )
    };
    let complete = trace("3", "1", 0);
    let nodes = complete["data"]["graph"]["nodes"].as_array().unwrap();
    assert_eq!(nodes.len(), 2);
    for op in nodes[0]["operations"].as_array().unwrap() {
        assert_eq!(op["edges"][0]["link"]["node"], 1);
    }
    let partial = trace("2", "1", 5);
    let inputs = &partial["data"]["graph"]["nodes"][0]["operations"];
    assert_eq!(inputs[0]["edges"][0]["link"]["node"], 1);
    assert_eq!(inputs[1]["edges"][0]["link"], "unverified");
}

#[cfg(feature = "deep-analysis")]
#[test]
fn vvc_bidirectional_amvp_requires_zero_root_cbf_and_no_refinement() {
    let file = "../../codec/vvc/tests/vtm-bi-amvp.vvc";
    for (plane, output, hp) in [
        ("y", 451, [7168, 7248]),
        ("cb", 495, [8048, 7776]),
        ("cr", 548, [8720, 8800]),
    ] {
        let result = report(&[
            "video",
            "trace",
            file,
            "--picture",
            "2",
            "--xy",
            "2,10",
            "--component",
            plane,
            "--require-complete",
        ]);
        let node = &result["data"]["graph"]["nodes"][0];
        assert_eq!(node["value"], output);
        for i in 0..2 {
            let op = &node["operations"][i];
            assert_eq!(op["operation"], "vvc_amvp_no_residual");
            assert_eq!(op["delta"], json!([0, if i == 0 { -64 } else { 64 }]));
            assert_eq!(op["interpolated"], hp[i]);
        }
    }
    for (file, xy) in [
        (file, "2,4"),
        ("../../codec/vvc/tests/vtm-bi-dmvr.vvc", "4,16"),
        ("../../codec/vvc/tests/vtm-bi-bdof.vvc", "0,0"),
    ] {
        probe(&["video", "trace", file, "--picture", "2", "--xy", xy], 4);
    }
}

#[cfg(feature = "deep-analysis")]
#[test]
fn vvc_trace_uses_the_skip_cus_exact_sixteenth_sample_motion() {
    let file = "../../codec/vvc/tests/vtm-affine-prof.vvc";
    let lock = report(&[
        "video",
        "trace",
        file,
        "--picture",
        "1",
        "--xy",
        "12,104",
        "--require-complete",
    ]);
    let node = &lock["data"]["graph"]["nodes"][0];
    assert_eq!(node["address"]["picture"], 1);
    assert_eq!(node["value"], 260);
    assert_eq!(node["value"], lock["data"]["samples"]["y"]);
    let op = &node["operations"][0];
    assert_eq!(op["operation"], "vvc_skip");
    assert_eq!(op["picture"], 0);
    assert_eq!(op["poc"], 0);
    assert_eq!(op["slice"], 0);
    assert_eq!(op["list"], 0);
    assert_eq!(op["slot"], 0);
    assert_eq!(op["delta"], json!([-9, 75]));
    assert_eq!(op["denominator"], 16);
    assert_eq!(op["phase"], json!([7, 11]));
    assert_eq!(op["interpolated"], 4152);
    assert_eq!(op["fractional_bits"], 4);
    let reads = op["edges"].as_array().unwrap();
    assert_eq!(reads.len(), 64);
    for (i, value) in [738, 596, 459, 366, 334, 372, 463, 579]
        .into_iter()
        .enumerate()
    {
        assert_eq!(reads[i]["at"], json!([8 + i, 105]));
        assert_eq!(reads[i]["value"], value);
    }
    assert_eq!(reads[3]["role"]["fir"], json!([45, -1]));
    assert_eq!(reads[63]["at"], json!([15, 112]));
    let deeper = json_status(
        &[
            "video",
            "trace",
            file,
            "--display",
            "1",
            "--xy",
            "12,104",
            "--depth",
            "1",
            "--require-complete",
        ],
        5,
    );
    let reads = deeper["data"]["graph"]["nodes"][0]["operations"][0]["edges"]
        .as_array()
        .unwrap();
    assert_eq!(
        reads.iter().filter(|r| r["link"] == "unverified").count(),
        23
    );
    assert_eq!(
        reads
            .iter()
            .filter(|r| r["link"] == "probe_limit_reached")
            .count(),
        41
    );

    for (input, picture, xy, component) in [
        (file, "1", "8,0", "cb"),
        (file, "1", "8,0", "y"),
        (file, "1", "0,0", "y"),
        (
            "../../codec/vvc/tests/vtm-tmvp-sb-split.vvc",
            "5",
            "31,3",
            "y",
        ),
        ("../../codec/vvc/tests/vtm-row-geo-b.vvc", "1", "72,40", "y"),
        ("../../codec/vvc/tests/vtm-dbf-wpp.vvc", "1", "0,0", "y"),
    ] {
        probe(
            &[
                "video",
                "trace",
                input,
                "--picture",
                picture,
                "--xy",
                xy,
                "--component",
                component,
            ],
            4,
        );
    }
}

#[cfg(feature = "deep-analysis")]
#[test]
fn vvc_skip_trace_respects_the_selected_weight_window_and_half_pel_filter() {
    let trace = |file, picture, xy| {
        report(&[
            "video",
            "trace",
            file,
            "--picture",
            picture,
            "--xy",
            xy,
            "--require-complete",
        ])
    };
    let unweighted = "../../codec/vvc/tests/vtm-skip-default.vvc";
    let alternate = trace(unweighted, "1", "92,16");
    let node = &alternate["data"]["graph"]["nodes"][0];
    assert_eq!(node["value"], 393);
    let op = &node["operations"][0];
    assert_eq!(op["hpel_if_idx"], 1);
    assert!(op.get("weight").is_none());
    assert_eq!(op["phase"], json!([0, 8]));
    assert_eq!(op["interpolated"], 6294);
    assert_eq!(op["edges"].as_array().unwrap().len(), 8);
    assert_eq!(op["edges"][3]["role"]["fir"], json!([64, 20]));
    let edge = trace(unweighted, "1", "104,123");
    let node = &edge["data"]["graph"]["nodes"][0];
    assert_eq!(node["value"], 579);
    let last = &node["operations"][0]["edges"][63];
    assert_eq!(last["extended_from"], json!([112, 128]));
    assert_eq!(last["at"], json!([112, 127]));
    let weighted = "../../codec/vvc/tests/vtm-skip-weighted.vvc";
    let left = trace(weighted, "2", "63,63");
    let node = &left["data"]["graph"]["nodes"][0];
    assert_eq!(node["value"], 633);
    assert_eq!(node["operations"][0]["slot"], 1);
    assert_eq!(node["operations"][0]["picture"], 0);
    assert!(node["operations"][0].get("weight").is_none());
    let right = report(&[
        "video",
        "trace",
        weighted,
        "--picture",
        "2",
        "--xy",
        "64,63",
        "--depth",
        "1",
        "--require-complete",
    ]);
    let nodes = right["data"]["graph"]["nodes"].as_array().unwrap();
    assert_eq!(nodes.len(), 2);
    for (i, prediction, offset, value) in [(0, 13744, -64, 795), (1, 12654, 68, 859)] {
        let op = &nodes[i]["operations"][0];
        assert_eq!(op["picture"], 1 - i);
        assert_eq!(op["slot"], 0);
        assert_eq!(op["interpolated"], prediction);
        assert_eq!(
            op["weight"],
            json!({"signalled":true,"log2_denom":6,"weight":64,"offset":offset})
        );
        assert_eq!(nodes[i]["value"], value);
    }
    let read = &nodes[0]["operations"][0]["edges"][0];
    assert_eq!(read["value"], 859);
    assert_eq!(read["link"], json!({"node":1}));
    for (file, picture, xy) in [
        ("../../codec/vvc/tests/vtm-skip-shift.vvc", "1", "0,0"),
        ("../../codec/vvc/tests/vtm-skip-scale.vvc", "1", "0,0"),
        ("../../codec/vvc/tests/vtm-skip-sao.vvc", "1", "0,0"),
    ] {
        probe(
            &["video", "trace", file, "--picture", picture, "--xy", xy],
            4,
        );
    }
}

#[cfg(feature = "deep-analysis")]
fn skip_query<'a>(file: &'a str, xy: &'a str, component: &'a str) -> [&'a str; 9] {
    [
        "video",
        "trace",
        file,
        "--picture",
        "1",
        "--xy",
        xy,
        "--component",
        component,
    ]
}

#[cfg(feature = "deep-analysis")]
#[test]
fn vvc_trace_records_the_requested_and_actual_subpicture_samples() {
    // VTM 24.0, same motion on both sides of the internal boundary.
    for (fixture, xy, component, requested, at, value) in [
        ("id31", "63,32", "y", [67, 32], [63, 32], 26),
        ("open", "63,32", "y", [67, 32], [67, 32], 150),
        ("id31", "64,32", "cb", [30, 16], [32, 16], 125),
        ("open", "64,32", "cb", [30, 16], [30, 16], 139),
        ("tb", "32,63", "cr", [16, 33], [16, 31], 149),
    ] {
        let file = format!("../../codec/vvc/tests/vtm-subpic-{fixture}.vvc");
        let mut args = skip_query(&file, xy, component).to_vec();
        args.push("--require-complete");
        let trace = report(&args);
        let data = &trace["data"];
        assert_eq!(data["samples"]["value"], value);
        let op = &data["graph"]["nodes"][0]["operations"][0];
        let edges = op["edges"].as_array().unwrap();
        assert_eq!(edges.len(), 1);
        let tap = &edges[0];
        assert_eq!(tap["at"], json!(at));
        assert_eq!(tap["value"], value);
        assert_eq!(tap["role"], "integer_sample");
        if requested == at {
            assert!(tap.get("extended_from").is_none());
        } else {
            assert_eq!(tap["extended_from"], json!(requested));
        }
    }
}

#[cfg(feature = "deep-analysis")]
#[test]
fn vvc_trace_with_deblocking_requires_an_untouched_coded_component_position() {
    for (fixture, probes) in [
        (
            "420-crop",
            [
                ("y", "46,14", "47,14", [56, 20], 400),
                ("cb", "47,14", "48,14", [28, 10], 510),
                ("cr", "47,14", "48,14", [28, 10], 640),
            ],
        ),
        (
            "422-row",
            [
                // Y at row 70 happens to match the reference, but the
                // filter can still write there. Chroma is full height.
                ("y", "20,71", "20,70", [20, 71], 100),
                ("cb", "20,67", "20,66", [10, 67], 127),
                ("cr", "20,67", "20,66", [10, 67], 160),
            ],
        ),
        (
            "444",
            [
                ("y", "56,20", "57,20", [56, 20], 1600),
                ("cb", "60,20", "61,20", [60, 20], 2040),
                ("cr", "60,20", "61,20", [60, 20], 2560),
            ],
        ),
    ] {
        let file = format!("../../codec/vvc/tests/vtm-trace-dbf-{fixture}.vvc");
        for (plane, safe, unsafe_xy, coded, value) in probes {
            let mut query = skip_query(&file, safe, plane).to_vec();
            query.push("--require-complete");
            let trace = report(&query);
            let node = &trace["data"]["graph"]["nodes"][0];
            assert_eq!(node["address"]["at"], json!(coded));
            assert_eq!(node["value"], value);
            let op = &node["operations"][0];
            assert_eq!(op["operation"], "vvc_skip");
            assert_eq!(op["edges"][0]["at"], json!(coded));
            assert_eq!(op["edges"][0]["value"], value);
            probe(&skip_query(&file, unsafe_xy, plane), 4);
        }
    }
}

#[cfg(feature = "deep-analysis")]
#[test]
fn vvc_skip_trace_uses_coded_chroma_positions_and_actual_filter_reads() {
    let file = "../../codec/vvc/tests/vtm-skip-420-crop.vvc";
    for (component, label, internal, value, first) in [
        ("cb", "Cb", 6248, 391, [392, 392, 391, 391]),
        ("cr", "Cr", 9087, 568, [569, 569, 570, 571]),
    ] {
        let trace = report(&skip_query(file, "23,5", component));
        let data = &trace["data"];
        assert_eq!(data["samples"]["component_xy"], json!([11, 2]));
        assert_eq!(data["samples"]["value"], value);
        let node = &data["graph"]["nodes"][0];
        assert_eq!(node["address"]["component"], label);
        assert_eq!(node["address"]["at"], json!([16, 5]));
        assert_eq!(node["value"], value);
        let op = &node["operations"][0];
        assert_eq!(op["component"], label);
        assert_eq!(op["delta"], json!([-56, -24]));
        assert_eq!(op["denominator"], 32);
        assert_eq!(op["phase"], json!([8, 8]));
        assert_eq!(op["interpolated"], internal);
        assert_eq!(op["fractional_bits"], 4);
        assert!(op.get("hpel_if_idx").is_none());
        let reads = op["edges"].as_array().unwrap();
        assert_eq!(reads.len(), 16);
        for (i, sample) in first.into_iter().enumerate() {
            assert_eq!(reads[i]["at"], json!([13 + i, 3]));
            assert_eq!(reads[i]["value"], sample);
        }
        assert_eq!(reads[1]["role"]["fir"], json!([54, -4]));
        assert_eq!(reads[15]["at"], json!([16, 6]));
        // One chroma row higher needs coded row 2, outside the crop.
        probe(&skip_query(file, "23,3", component), 4);
    }
    let odd = report(&skip_query(
        "../../codec/vvc/tests/vtm-affine-prof.vvc",
        "13,105",
        "cb",
    ));
    let op = &odd["data"]["graph"]["nodes"][0]["operations"][0];
    assert_eq!(op["delta"], json!([-9, 75]));
    assert_eq!(op["phase"], json!([23, 11]));
    assert_eq!(op["edges"][0]["at"], json!([4, 53]));
    assert_eq!(op["edges"][15]["at"], json!([7, 56]));

    // An alternative half-pel filter on Y still uses Table 33 on Cb.
    let alt = report(&skip_query(file, "83,11", "cb"));
    let op = &alt["data"]["graph"]["nodes"][0]["operations"][0];
    assert_eq!(op["phase"], json!([0, 8]));
    assert!(op.get("hpel_if_idx").is_none());
    assert_eq!(op["edges"].as_array().unwrap().len(), 4);
    assert_eq!(op["edges"][0]["role"]["fir"], json!([64, -4]));
    let edge = report(&skip_query(
        "../../codec/vvc/tests/vtm-skip-default.vvc",
        "24,0",
        "cr",
    ));
    let taps = &edge["data"]["graph"]["nodes"][0]["operations"][0]["edges"];
    assert_eq!(taps[0]["extended_from"], json!([10, -2]));
    assert_eq!(taps[1]["extended_from"], json!([10, -1]));
    assert_eq!(taps[0]["at"], json!([10, 0]));
    assert_eq!(taps[1]["at"], taps[0]["at"]);
    let weighted = "../../codec/vvc/tests/vtm-skip-420-weight.vvc";
    let y = report(&skip_query(weighted, "63,63", "y"));
    assert!(
        y["data"]["graph"]["nodes"][0]["operations"][0]
            .get("weight")
            .is_none()
    );
    for (component, offset, value) in [("cb", 64, 477), ("cr", -88, 620)] {
        let result = report(&skip_query(weighted, "63,63", component));
        let node = &result["data"]["graph"]["nodes"][0];
        assert_eq!(node["value"], value);
        assert_eq!(node["operations"][0]["weight"]["offset"], offset);
    }
    let inferred = report(&skip_query(
        "../../codec/vvc/tests/vtm-skip-y-weight.vvc",
        "63,63",
        "cr",
    ));
    assert_eq!(
        inferred["data"]["graph"]["nodes"][0]["operations"][0]["weight"],
        json!({"signalled":false,"log2_denom":6,"weight":64,"offset":0})
    );
}

#[cfg(feature = "deep-analysis")]
#[test]
fn vvc_amvp_requires_uncoded_syntax_even_when_one_value_matches() {
    let file = "../../codec/vvc/tests/vtm-skip-420-wp.vvc";
    for (c, first, internal, value) in [
        ("y", 582, 9175, 610),
        ("cb", 381, 5993, 444),
        ("cr", 575, 9289, 488),
    ] {
        let result = report(&[
            "video",
            "trace",
            file,
            "--picture",
            "2",
            "--xy",
            "40,32",
            "--component",
            c,
            "--require-complete",
        ]);
        let node = &result["data"]["graph"]["nodes"][0];
        let op = &node["operations"][0];
        assert_eq!(op["operation"], "vvc_amvp_no_residual");
        assert_eq!(op["list"], 1);
        assert_eq!(op["poc"], 2);
        assert_eq!(op["delta"], json!([-36, -8]));
        assert_eq!(op["edges"][0]["value"], first);
        assert_eq!(op["interpolated"], internal);
        assert_eq!(node["value"], value);
    }
    let file = "../../codec/vvc/tests/vtm-skip-zero-wp.vvc";
    let result = report(&skip_query(file, "8,0", "y"));
    let op = &result["data"]["graph"]["nodes"][0]["operations"][0];
    assert_eq!(op["operation"], "vvc_amvp_no_residual");
    assert!(op.get("weight").is_none());
    assert_eq!(op["interpolated"], 13408);
    for (c, internal) in [("cb", 6621), ("cr", 9473)] {
        let mut query = skip_query(file, "8,0", c).to_vec();
        query.extend(["--depth", "3", "--require-complete"]);
        let result = report(&query);
        let nodes = result["data"]["graph"]["nodes"].as_array().unwrap();
        assert_eq!(nodes.len(), 1);
        let op = &nodes[0]["operations"][0];
        assert_eq!(op["operation"], "vvc_amvp_no_residual");
        assert_eq!(op["weight"]["weight"], 0);
        assert_eq!(op["interpolated"], internal);
        let reads = op["edges"].as_array().unwrap();
        assert_eq!(reads.len(), 16);
        assert!(reads.iter().all(|read| read["link"] == "loaded_only"));
    }
    // RootCbf=1. The Y prediction and output both equal 85 here.
    let file = "../../codec/vvc/tests/vtm-skip-422-wp.vvc";
    for c in ["y", "cb", "cr"] {
        probe(&skip_query(file, "94,4", c), 4);
    }
}

#[cfg(feature = "deep-analysis")]
#[test]
fn vvc_explicit_skip_follows_l1_and_keeps_zero_weight_reads_terminal() {
    // POC 1 (picture 2) selects L1[0] = POC 2 (picture 1).
    let file = "../../codec/vvc/tests/vtm-skip-420-wp.vvc";
    for (c, weight, offset, first, internal, value) in [
        ("y", 56, 108, 446, 4772, 369),
        ("cb", 71, 28, 398, 6347, 468),
        ("cr", 56, -20, 571, 9135, 480),
    ] {
        let result = report(&[
            "video",
            "trace",
            file,
            "--picture",
            "2",
            "--xy",
            "32,8",
            "--component",
            c,
            "--require-complete",
        ]);
        let node = &result["data"]["graph"]["nodes"][0];
        let op = &node["operations"][0];
        assert_eq!(node["value"], value);
        assert_eq!(op["list"], 1);
        assert_eq!(op["slot"], 0);
        assert_eq!(op["poc"], 2);
        assert_eq!(op["picture"], 1);
        assert_eq!(op["edges"][0]["value"], first);
        assert_eq!(op["interpolated"], internal);
        assert_eq!(
            op["weight"],
            json!({"signalled":true,"log2_denom":6,"weight":weight,"offset":offset})
        );
    }
    let file = "../../codec/vvc/tests/vtm-skip-422-wp.vvc";
    for (xy, slice, weight, offset, value) in [("8,8", 0, 71, 6, 117), ("96,56", 1, 57, -16, 70)] {
        let result = report(&skip_query(file, xy, "cb"));
        let node = &result["data"]["graph"]["nodes"][0];
        let op = &node["operations"][0];
        assert_eq!(node["value"], value);
        assert_eq!(op["slice"], slice);
        assert_eq!(op["picture"], 0);
        assert_eq!(op["list"], 0);
        assert_eq!(op["slot"], 0);
        assert_eq!(op["weight"]["weight"], weight);
        assert_eq!(op["weight"]["offset"], offset);
    }
    let file = "../../codec/vvc/tests/vtm-skip-zero-wp.vvc";
    for (c, first, internal) in [("cb", 411, 6543), ("cr", 597, 9432)] {
        let mut query = skip_query(file, "8,8", c).to_vec();
        query.extend(["--depth", "3", "--require-complete"]);
        let result = report(&query);
        let nodes = result["data"]["graph"]["nodes"].as_array().unwrap();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0]["value"], 400);
        let op = &nodes[0]["operations"][0];
        assert_eq!(op["interpolated"], internal);
        assert_eq!(
            op["weight"],
            json!({"signalled":true,"log2_denom":6,"weight":0,"offset":400})
        );
        let reads = op["edges"].as_array().unwrap();
        assert_eq!(reads[0]["value"], first);
        assert_eq!(reads.len(), 16);
        assert!(
            reads
                .iter()
                .all(|e| e["role"] == "loaded_only" && e["link"] == "loaded_only")
        );
    }
}

#[cfg(feature = "deep-analysis")]
#[test]
fn vvc_skip_trace_scales_each_chroma_axis_before_resolving_negative_phases() {
    // The same original MotionBufL0 vector (-52, -20) and visible
    // luma lock select different full-height chroma grids.
    for (layout, depth, x, coded_x, dx, phase, first_x, outside, samples) in [
        (
            422,
            8,
            11,
            16,
            -52,
            12,
            13,
            "1,59",
            [("cb", 6276, 98, 98), ("cr", 9110, 142, 142)],
        ),
        (
            444,
            12,
            23,
            32,
            -104,
            24,
            27,
            "0,27",
            [("cb", 6242, 1561, 1567), ("cr", 9128, 2282, 2280)],
        ),
    ] {
        let file = format!("../../codec/vvc/tests/vtm-skip-{layout}-crop.vvc");
        let blocks = report(&["video", "blocks", &file, "--picture", "1", "--xy", "23,3"]);
        let l0 = &blocks["data"]["rows"][0]["l0"];
        assert_eq!(l0["delta"], json!([-52, -20]));
        assert_eq!(l0["denominator"], 16);
        for (component, internal, value, first) in samples {
            let result = report(&skip_query(&file, "23,3", component));
            let data = &result["data"];
            assert_eq!(data["samples"]["component_xy"], json!([x, 3]));
            assert_eq!(data["samples"]["value"], value);
            let node = &data["graph"]["nodes"][0];
            assert_eq!(node["address"]["at"], json!([coded_x, 8]));
            assert_eq!(node["bit_depth"], depth);
            assert_eq!(node["value"], value);
            let op = &node["operations"][0];
            assert_eq!(op["delta"], json!([dx, -40]));
            assert_eq!(op["denominator"], 32);
            assert_eq!(op["phase"], json!([phase, 24]));
            assert_eq!(op["interpolated"], internal);
            assert_eq!(op["fractional_bits"], 14 - depth);
            assert!(op.get("hpel_if_idx").is_none());
            let taps = op["edges"].as_array().unwrap();
            assert_eq!(taps.len(), 16);
            assert_eq!(taps[0]["at"], json!([first_x, 5]));
            assert_eq!(taps[0]["value"], first);
            assert_eq!(taps[15]["at"], json!([first_x + 3, 8]));
            probe(&skip_query(&file, outside, component), 4);
        }
        let weighted = format!("../../codec/vvc/tests/vtm-skip-{layout}-weight.vvc");
        probe(&skip_query(&weighted, "63,63", "y"), 0);
        let cr = report(&skip_query(&weighted, "63,63", "cr"));
        let op = &cr["data"]["graph"]["nodes"][0]["operations"][0];
        assert_eq!(op["weight"]["offset"], -22 << (depth - 8));
    }
    let gray = "../../codec/vvc/tests/vtm-skip-gray.vvc";
    probe(&skip_query(gray, "63,63", "y"), 0);
    probe(&skip_query(gray, "63,63", "cb"), 4);
}

#[cfg(feature = "deep-analysis")]
#[test]
fn vvc_skip_trace_follows_each_actual_producer_until_the_depth_limit() {
    let file = "../../codec/vvc/tests/vtm-skip-chain.vvc";
    for (component, position, value, denominator) in
        [("y", 63, 336, 16), ("cb", 31, 413, 32), ("cr", 31, 708, 32)]
    {
        let trace = report(&[
            "video",
            "trace",
            file,
            "--display",
            "4",
            "--xy",
            "63,63",
            "--component",
            component,
            "--depth",
            "3",
            "--require-complete",
        ]);
        let nodes = trace["data"]["graph"]["nodes"].as_array().unwrap();
        assert_eq!(nodes.len(), 4);
        for (i, node) in nodes.iter().enumerate() {
            assert_eq!(node["address"]["picture"], 4 - i);
            assert_eq!(
                node["address"]["stage"],
                if i == 0 { "display" } else { "reference" }
            );
            assert_eq!(node["address"]["at"], json!([position, position]));
            assert_eq!(node["value"], value);
            let op = &node["operations"][0];
            assert_eq!(op["denominator"], denominator);
            assert_eq!(op["picture"], 3 - i);
            assert_eq!(op["poc"], 3 - i);
            assert_eq!(op["delta"], json!([0, 0]));
            assert_eq!(op["edges"].as_array().unwrap().len(), 1);
            let read = &op["edges"][0];
            assert_eq!(read["role"], "integer_sample");
            assert_eq!(read["value"], value);
            assert_eq!(read["at"], node["address"]["at"]);
            if i < 3 {
                assert_eq!(read["link"]["node"], i + 1);
                assert_eq!(op["producer"], nodes[i + 1]["producer"]);
                assert_eq!(op["record"], nodes[i + 1]["record"]);
            } else {
                assert_eq!(read["link"], "depth_limit_reached");
            }
        }
    }
}

#[cfg(feature = "deep-analysis")]
#[test]
fn an_unverified_reference_hash_stops_at_the_first_affected_vvc_operation() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("skip.vvc");
    let file = path.to_str().unwrap();
    let input = include_bytes!("../../../../codec/vvc/tests/vtm-skip-chain.vvc");
    // The five pictures carry the same MD5 for Y. Alter only one
    // decoded-picture hash SEI. The samples in the actual DPB stay equal.
    let digest = [
        0x43, 0xdb, 0x33, 0x05, 0xf9, 0x12, 0xe9, 0x43, 0x87, 0xe8, 0x50, 0xc2, 0x06, 0xce, 0xa5,
        0x81,
    ];
    let hashes = input
        .windows(digest.len())
        .enumerate()
        .filter_map(|(i, w)| (w == digest).then_some(i))
        .collect::<Vec<_>>();
    assert_eq!(hashes.len(), 5);
    let damage = |i: usize| {
        let mut bytes = input.to_vec();
        bytes[hashes[i]] ^= 1;
        std::fs::write(&path, bytes).unwrap();
    };
    damage(3);
    let pixel = report(&["video", "pixel", file, "--picture", "4", "--xy", "0,0"]);
    assert_eq!(pixel["data"]["frame"]["picture_hash"]["status"], "verified");
    assert_eq!(pixel["data"]["samples"]["y"], 336);
    probe(
        &["video", "trace", file, "--picture", "4", "--xy", "0,0"],
        4,
    );
    damage(2);
    let partial = json_status(
        &[
            "video",
            "trace",
            file,
            "--picture",
            "4",
            "--xy",
            "0,0",
            "--depth",
            "3",
            "--require-complete",
        ],
        5,
    );
    let nodes = partial["data"]["graph"]["nodes"].as_array().unwrap();
    assert_eq!(nodes.len(), 1);
    assert_eq!(nodes[0]["operations"][0]["edges"][0]["link"], "unverified");
}

#[cfg(feature = "deep-analysis")]
#[test]
fn vvc_leaf_units_are_paged_and_spatial_motion_precedes_dmvr() {
    let file = "../inputs/tests/vtm.vvc";
    let caps = report(&["capabilities", "--codec", "vvc"]);
    let video = &caps["data"]["codecs"][0]["video"];
    assert_eq!(video["block_model"], "luma_coding_units");
    assert_eq!(video["motion_model"], "spatial_pre_dmvr");
    assert_eq!(video["motion_denominator"], 16);
    let first = report(&[
        "video",
        "pixel",
        file,
        "--picture",
        "0",
        "--xy",
        "0,0",
        "--require-complete",
    ]);
    assert_eq!(first["data"]["samples"]["bit_depth"], 10);
    assert!(first["data"]["frame"].get("block_error").is_none());
    let intra = &first["data"]["coding_unit"];
    assert_eq!(intra["mode"], "Intra");
    assert_eq!(intra["rect"], json!({"x":0,"y":0,"width":16,"height":16}));
    assert_eq!(intra["intra_mode"], 0);
    assert_eq!(intra["qp_y"], 36);
    assert_eq!(intra["motion"], "not_inter");
    assert!(intra["l0"].is_null() && intra["l1"].is_null());

    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("wpp.vvc");
    std::fs::write(&path, wpp::compliant_wpp()).unwrap();
    let wpp = report(&[
        "video",
        "pixel",
        path.to_str().unwrap(),
        "--picture",
        "0",
        "--xy",
        "0,0",
    ]);
    assert!(wpp["data"]["coding_unit"].is_object());
    assert!(wpp["data"]["frame"]["block_error"].is_null());

    // Cross-tile filtering uses native reconstruction. IBC copies from
    // the current picture and must not invent an inter-picture reference.
    let tiled = report(&[
        "video",
        "pixel",
        "../../codec/vvc/tests/vvenc-tiles.vvc",
        "--picture",
        "0",
        "--xy",
        "0,32",
        "--require-complete",
    ]);
    let data = &tiled["data"];
    assert!(data["frame"].get("block_error").is_none());
    assert_eq!(data["samples"]["y"], 621);
    let unit = &data["coding_unit"];
    assert_eq!(unit["rect"], json!({"x":0,"y":32,"width":16,"height":16}));
    assert_eq!(unit["mode"], "IBC");
    assert_eq!(unit["motion"], "not_inter");
    assert!(unit["l0"].is_null() && unit["l1"].is_null());

    let all = report(&[
        "video",
        "blocks",
        file,
        "--picture",
        "1",
        "--require-complete",
    ]);
    let rows = all["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 8);
    let cu = &rows[0];
    assert_eq!(cu["mode"], "Inter");
    assert_eq!(cu["rect"], json!({"x":0,"y":0,"width":64,"height":64}));
    assert_eq!(cu["qt_depth"], 1);
    assert_eq!(cu["mtt_depth"], 0);
    assert_eq!(cu["qp_y"], 45);
    assert_eq!(cu["slice_qp_y"], 45);
    assert_eq!(cu["skip"], false);
    assert_eq!(cu["merge"], false);
    assert_eq!(cu["motion_stage"], "spatial_pre_dmvr");
    assert_eq!(
        cu["l0"],
        json!({"slot":0,"reference":5,"poc":0,"delta":[256,0],"denominator":16})
    );
    assert!(cu["l1"].is_null());
    let page = report(&[
        "video",
        "blocks",
        file,
        "--display",
        "1",
        "--limit",
        "3",
        "--cursor",
        "3",
    ]);
    assert_eq!(page["data"]["next_cursor"], 6);
    assert_eq!(page["data"]["rows"], json!(rows[3..6]));
    let pixel = report(&["video", "pixel", file, "--record", "8", "--xy", "0,0"]);
    assert_eq!(&pixel["data"]["coding_unit"], cu);
    let motion = report(&["video", "motion", file, "--display", "1", "--xy", "0,0"]);
    assert_eq!(&motion["data"]["rows"][0], cu);
    probe(
        &["video", "trace", file, "--picture", "1", "--xy", "0,0"],
        4,
    );
    let used = report(&[
        "video",
        "refs",
        file,
        "--picture",
        "1",
        "--mode",
        "used",
        "--require-complete",
    ]);
    let selected = &used["data"]["rows"][0];
    assert_eq!(selected["reference"], cu["l0"]["reference"]);
    assert_eq!(selected["unit_id"], cu["unit_id"]);
    assert_eq!(selected["coverage"]["used"], 128 * 96);

    let file = "../../codec/vvc/tests/vvenc-cu.vvc";
    let b = report(&[
        "video",
        "motion",
        file,
        "--picture",
        "3",
        "--xy",
        "96,32",
        "--require-complete",
    ]);
    let cu = &b["data"]["rows"][0];
    for (list, poc, delta) in [("l0", 1, [18, 42]), ("l1", 3, [-18, -42])] {
        assert_eq!(cu[list]["poc"], poc);
        assert_eq!(cu[list]["delta"], json!(delta));
        assert_eq!(cu[list]["denominator"], 16);
    }
    probe(
        &["video", "blocks", file, "--picture", "3", "--xy", "188,0"],
        2,
    );
}

#[cfg(feature = "deep-analysis")]
#[test]
fn vvc_subblock_motion_pages_preserve_the_cu_and_both_selected_lists() {
    let file = "../../codec/vvc/tests/vtm-tmvp-sb-split.vvc";
    let page = report(&[
        "video",
        "motion",
        file,
        "--picture",
        "5",
        "--cursor",
        "7",
        "--limit",
        "2",
        "--require-complete",
    ]);
    assert_eq!(page["data"]["next_cursor"], 9);
    let rows = page["data"]["rows"].as_array().unwrap();
    // VTM 24.0 MotionBufLX. The first half is L1-only. The right half
    // also selects L0 in this very same CU, and changes L1's displacement.
    for (i, (point, x, dx)) in [("31,3", 28, -24), ("32,0", 32, -16)]
        .into_iter()
        .enumerate()
    {
        let row = &rows[i];
        assert_eq!(row["motion"], "subblock");
        assert_eq!(row["rect"], json!({"x":0,"y":0,"width":64,"height":64}));
        assert_eq!(
            row["motion_rect"],
            json!({"x":x,"y":0,"width":4,"height":4})
        );
        assert_eq!(row["motion_coded_rect"], row["motion_rect"]);
        assert_eq!(row["l1"]["poc"], 2);
        assert_eq!(row["l1"]["slot"], 0);
        assert_eq!(row["l1"]["delta"], json!([dx, 0]));
        let pixel = report(&[
            "video",
            "pixel",
            file,
            "--picture",
            "5",
            "--xy",
            point,
            "--require-complete",
        ]);
        assert_eq!(&pixel["data"]["coding_unit"], row);
    }
    assert!(rows[0]["l0"].is_null());
    assert_eq!(rows[1]["l0"]["poc"], 0);
    assert_eq!(rows[1]["l0"]["slot"], 0);
    assert_eq!(rows[1]["l0"]["delta"], json!([-144, 0]));
    assert_eq!(rows[0]["l1"]["reference"], rows[1]["l1"]["reference"]);
    assert_ne!(rows[1]["l0"]["reference"], rows[1]["l1"]["reference"]);
    let blocks = report(&["video", "blocks", file, "--picture", "5"]);
    let leaves = blocks["data"]["rows"].as_array().unwrap();
    assert_eq!(leaves.len(), 4);
    assert_eq!(leaves[0]["motion"], "subblock");
    assert!(leaves[0].get("motion_rect").is_none());
    assert!(leaves[0]["l0"].is_null() && leaves[0]["l1"].is_null());
    let point = report(&["video", "blocks", file, "--picture", "5", "--xy", "32,0"]);
    assert_eq!(point["data"]["rows"][0], rows[1]);
    probe(
        &["video", "trace", file, "--picture", "5", "--xy", "32,0"],
        4,
    );

    let geo = json_status(
        &[
            "video",
            "motion",
            "../../codec/vvc/tests/vtm-row-geo-b.vvc",
            "--picture",
            "1",
            "--xy",
            "72,40",
            "--require-complete",
        ],
        5,
    );
    let row = &geo["data"]["rows"][0];
    assert_eq!(geo["diagnostics"][0]["code"], "non_uniform_spatial_motion");
    assert_eq!(row["motion"], "geometric");
    assert!(row["l0"].is_null() && row["l1"].is_null());
    assert!(row.get("motion_rect").is_none());
}

#[cfg(feature = "deep-analysis")]
#[test]
fn vvc_subblock_slots_keep_their_non_raster_slices() {
    // VTM 24.0 IndependentSliceIdx and MotionBufLX, POC 4. Both
    // lists select the same source. Count its 828 cells once.
    let file = "../../codec/vvc/tests/vtm-slice-grid.vvc";
    for (xy, slice, unit) in [("104,12", 2, 29), ("80,80", 3, 30)] {
        let point = report(&["video", "motion", file, "--picture", "4", "--xy", xy]);
        let row = &point["data"]["rows"][0];
        assert_eq!(row["slice"], slice);
        assert_eq!(row["unit_id"], unit);
        assert_eq!(row["motion"], "subblock");
        for list in ["l0", "l1"] {
            assert_eq!(row[list]["reference"], 21);
            assert_eq!(row[list]["slot"], 0);
            assert_eq!(row[list]["delta"], json!([32, 16]));
        }
    }
    let measured = report(&["video", "refs", file, "--picture", "4", "--mode", "used"]);
    let rows = measured["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    for (target, area) in [(3, 64), (15, 960), (21, 13248)] {
        let row = rows.iter().find(|r| r["reference"] == target).unwrap();
        assert_eq!(row["coverage"]["used"], area);
    }
}

#[cfg(feature = "deep-analysis")]
#[test]
fn vvc_used_references_follow_the_display_producer_and_visible_crop() {
    let file = "../../codec/vvc/tests/vvenc-cu.vvc";
    // VTM: POC 0 is the third reconstruction, predicting from POCs 3 and 1.
    let used = |flag, index| {
        report(&[
            "video",
            "refs",
            file,
            flag,
            index,
            "--mode",
            "used",
            "--require-complete",
        ])
    };
    let coded = used("--picture", "2");
    let shown = used("--display", "0");
    assert_eq!(shown["selection"]["picture"], 2);
    assert_eq!(shown["data"], coded["data"]);
    let rows = coded["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    // Independent VTM 24.0 RefIdxLX rectangles, unioned by referenced
    // picture per visible luma location (including partially cropped CUs).
    for (row, (reference, area, cells)) in rows.iter().zip([(2, 12368, 790), (4, 12784, 818)]) {
        assert_eq!(row["record"], 6);
        assert_eq!(row["unit_id"], 6);
        assert_eq!(row["reference"], reference);
        assert_eq!(row["coverage"]["used"], area);
        assert_eq!(row["coverage"]["used_cells"], cells);
        assert_eq!(row["coverage"]["total"], 188 * 90);
        assert_eq!(row["coverage"]["total_cells"], 47 * 23);
    }
    // VTM 24.0 MotionBufLX for POC 2. L0[1] and L1[0] resolve to the
    // same picture. Coverage is a union of their selected luma cells.
    let measured = report(&[
        "video",
        "refs",
        "../../codec/vvc/tests/vtm-sbtmvp-a1.vvc",
        "--picture",
        "2",
        "--mode",
        "used",
        "--require-complete",
    ]);
    let mut counts = measured["data"]["rows"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["coverage"]["used"].as_u64().unwrap())
        .collect::<Vec<_>>();
    counts.sort_unstable();
    assert_eq!(counts, [1920, 2816]);
    let native = report(&[
        "video",
        "refs",
        "../../codec/vvc/tests/vvenc-tiles.vvc",
        "--picture",
        "1",
        "--mode",
        "used",
        "--require-complete",
    ]);
    let rows = native["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["reference"], 4);
    assert_eq!(rows[0]["coverage"]["used"], 124416);
    assert_eq!(rows[0]["coverage"]["total"], 512 * 256);

    for (file, picture) in [
        ("../../codec/vvc/tests/vtm-gdr-p.vvc", "0"),
        ("../../codec/vvc/tests/vtm-row-geo-b.vvc", "1"),
    ] {
        let partial = json_status(
            &[
                "video",
                "refs",
                file,
                "--picture",
                picture,
                "--mode",
                "used",
                "--require-complete",
            ],
            5,
        );
        assert_eq!(
            partial["diagnostics"][0]["code"],
            "unverified_reference_usage"
        );
        assert_eq!(partial["data"]["rows"], json!([]));
    }
}

#[cfg(feature = "deep-analysis")]
#[test]
fn vvc_delayed_output_keeps_the_original_slice_and_both_motion_slots() {
    let file = "../../codec/vvc/tests/vvenc-cu.vvc";
    let at = |selector, id| report(&["video", "blocks", file, selector, id, "--xy", "32,0"]);
    let coded = at("--picture", "2");
    let shown = at("--display", "0");
    assert_eq!(shown["selection"]["record"], 12);
    assert_eq!(coded["selection"]["record"], 6);
    assert_eq!(shown["data"]["rows"], coded["data"]["rows"]);
    let row = &shown["data"]["rows"][0];
    assert_eq!(row["unit_id"], 6);
    assert_eq!(row["l0"]["slot"], 1);
    assert_eq!(row["l0"]["reference"], 2);
    assert_eq!(row["l1"]["slot"], 0);
    assert_eq!(row["l1"]["reference"], 4);
    let edge = report(&["video", "blocks", file, "--picture", "0", "--xy", "0,89"]);
    assert_eq!(edge["data"]["rows"][0]["rect"]["height"], 2);
    assert_eq!(edge["data"]["rows"][0]["coded_rect"]["height"], 4);
}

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
    assert!(rows.iter().all(|row| row.get("generated_poc").is_none()));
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
