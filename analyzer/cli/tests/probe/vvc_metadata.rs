use super::*;

#[test]
fn vvc_projection_updates_retain_their_own_carrier_through_delayed_output() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("projection.vvc");
    let path = file.to_str().unwrap();
    let stream = include_bytes!("../../../../codec/vvc/tests/vtm-shutter-timing.vvc");
    // Repack VTM 24.0 messages in one prefix. Rotation and both viewports
    // precede the cubemap. Escaping changes file positions, not RBSP offsets.
    let rotation = [154, 13, 64, 0, 1, 0, 0, 255, 255, 0, 0, 0, 2, 0, 0];
    let viewport = [
        156, 42, 0, 81, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 90, 0, 0, 0, 45, 0, 0, 0, 1, 0, 0,
        255, 255, 0, 0, 255, 255, 0, 0, 0, 180, 0, 0, 0, 90, 0, 0,
    ];
    let cube = [153, 5, 81, 64, 65, 132, 66];
    let erp = [150, 1, 68];
    let side = [45, 6, 129, 129, 0, 0, 0, 2];
    let regions = [
        155, 45, 96, 1, 0, 0, 0, 128, 0, 0, 0, 96, 0, 128, 0, 96, 1, 0, 0, 0, 64, 0, 0, 0, 96, 0,
        0, 0, 0, 0, 0, 0, 0, 0, 60, 0, 92, 0, 2, 0, 2, 2, 2, 2, 2, 146, 72,
    ];
    let carrier = |rbsp_byte: u32| json!({"unit_id":3,"record":3,"rbsp_byte":rbsp_byte});
    let write = |messages: &[&[u8]], finish: bool| {
        let mut payload = messages.concat();
        payload.push(0x80);
        let ebsp = wire_codec::ebsp::rbsp_vec_to_ebsp_bytes(payload);
        let eob = [0, 0, 0, 1, 0, 0xb1];
        let end = if finish { &eob[..] } else { &[] };
        std::fs::write(
            &file,
            [
                &stream[..315],
                &[0, 0, 0, 1, 0, 0xb9],
                &ebsp,
                &stream[315..],
                end,
            ]
            .concat(),
        )
        .unwrap();
    };
    let messages: &[&[u8]] = &[&rotation, &viewport, &cube];
    write(messages, false);
    let pending = report(&["query", "pictures", path]);
    let first = &pending["data"]["rows"][0];
    assert_eq!(first["vvc_sphere_rotation_update"], carrier(2));
    assert_eq!(first["vvc_omni_viewport_update"], carrier(17));
    assert_eq!(
        first["vvc_generalized_cubemap_projection_update"],
        carrier(61)
    );
    assert!(first.get("vvc_sphere_rotation").is_none());
    write(messages, true);
    let pictures = report(&["query", "pictures", path]);
    let displays = report(&["query", "displays", path]);
    for (index, picture) in [0, 2, 1].into_iter().enumerate() {
        let row = &displays["data"]["rows"][index];
        assert_eq!(row["picture"], picture);
        let sphere = &row["vvc_sphere_rotation"];
        assert_eq!(
            sphere,
            &pictures["data"]["rows"][picture]["vvc_sphere_rotation"]
        );
        assert_eq!(sphere["state"], "signalled");
        assert_eq!(sphere["source"], carrier(2));
        assert_eq!(sphere["yaw_degrees_q16"], 65536);
        assert_eq!(sphere["pitch_degrees_q16"], -65536);
        assert_eq!(sphere["roll_degrees_q16"], 131072);
        assert_eq!(row.get("vvc_sphere_rotation_update").is_some(), index == 0);
        let view = &row["vvc_omni_viewport"];
        assert_eq!(view["source"], carrier(17));
        assert_eq!(view["id"], 1);
        assert_eq!(view["viewports"][1]["horizontal_degrees_q16"], 180 * 65536);
        let projection = &row["vvc_generalized_cubemap_projection"];
        assert_eq!(projection["source"], carrier(61));
        assert_eq!(projection["faces"].as_array().unwrap().len(), 6);
    }
    write(&[&side, &erp, &regions], true);
    let paired = report(&["query", "displays", path]);
    let last = &paired["data"]["rows"][2];
    assert_eq!(
        last["vvc_equirectangular_projection"]["source"],
        carrier(10)
    );
    let packed = &last["vvc_regionwise_packing"];
    assert_eq!(packed["source"], carrier(13));
    assert_eq!(packed["constituent_picture_matching"], true);
    assert_eq!(packed["projected_width"], 128);
    assert_eq!(packed["packed_height"], 96);
    assert_eq!(packed["region_count"], 1);
}

#[test]
fn vvc_temporal_frame_packing_pairs_output_neighbours_without_changing_the_signalled_phase() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("packing.vvc");
    let path = file.to_str().unwrap();
    let stream = include_bytes!("../../../../codec/vvc/tests/vtm-shutter-timing.vvc");
    // The frame-packing payload from VTM 24.0 (type 5, left then right).
    // Keep the original shutter and source-picture timing in the same AU.
    let packing = [0, 0, 0, 1, 0, 0xb9, 45, 4, 0x82, 0x81, 0, 2, 0x80];
    let source = json!({"unit_id":3,"record":3,"rbsp_byte":2});
    let coded = [&stream[..315], &packing, &stream[315..]].concat();
    std::fs::write(&file, &coded).unwrap();
    let pending = report(&["query", "pictures", path]);
    let rows = pending["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["vvc_frame_packing_update"], source);
    assert!(
        rows.iter()
            .all(|row| row.get("vvc_frame_packing").is_none())
    );
    let eob = [0, 0, 0, 1, 0, 0xb1];
    std::fs::write(&file, [coded.as_slice(), &eob].concat()).unwrap();
    let pictures = report(&["query", "pictures", path]);
    let displays = report(&["query", "displays", path]);
    let output = displays["data"]["rows"].as_array().unwrap();
    assert_eq!(output.len(), 3);
    for (index, (picture, phase)) in [(0usize, 1), (2, 0), (1, 1)].into_iter().enumerate() {
        let row = &output[index];
        let state = &row["vvc_frame_packing"];
        assert_eq!(row["picture"], picture);
        assert_eq!(
            state,
            &pictures["data"]["rows"][picture]["vvc_frame_packing"]
        );
        assert_eq!(state["source"], source);
        assert_eq!(state["type"], 5);
        assert_eq!(state["interpretation"], 1);
        assert_eq!(state["signalled_constituent"], 1);
        assert_eq!(state["constituent"], phase);
        assert_eq!(state["persistent"], true);
        assert_eq!(row.get("vvc_frame_packing_update").is_some(), index == 0);
        assert!(row.get("vvc_source_picture_timing").is_some());
        if index < 2 {
            assert!(state["paired_with_previous"].is_null());
        } else {
            assert_eq!(
                state["paired_with_previous"],
                json!({
                    "picture":2, "record":output[1]["origin_record"], "unit_id":11
                })
            );
        }
    }
    // The cancellation belongs to POC 1, which is released before POC 2.
    let cancel = [0, 0, 0, 1, 0, 0xbe, 45, 1, 0x54, 0x80];
    std::fs::write(
        &file,
        [
            &stream[..315],
            &packing,
            &stream[315..607],
            &cancel,
            &stream[607..],
            &eob,
        ]
        .concat(),
    )
    .unwrap();
    let cancelled = report(&["query", "displays", path]);
    let output = cancelled["data"]["rows"].as_array().unwrap();
    assert_eq!(output.len(), 3);
    assert_eq!(output[1]["vvc_frame_packing"]["state"], "cancelled");
    assert_eq!(
        output[1]["vvc_frame_packing"]["source"],
        output[1]["vvc_frame_packing_update"]
    );
    assert!(output[2].get("vvc_frame_packing").is_none());
    // VTM type 3 uses a zero grid on the wire. The effective sample
    // positions are both [4, 8] and there is no temporal pairing.
    let side_by_side = [0, 0, 0, 1, 0, 0xb9, 45, 6, 0x81, 0x81, 0, 0, 3, 0, 2, 0x80];
    std::fs::write(
        &file,
        [&stream[..315], &side_by_side, &stream[315..], &eob].concat(),
    )
    .unwrap();
    let spatial = report(&["query", "displays", path]);
    let rows = spatial["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    for row in rows {
        let state = &row["vvc_frame_packing"];
        assert_eq!(state["type"], 3);
        assert_eq!(state["grid_position_16ths"], json!([[4, 8], [4, 8]]));
        assert_eq!(state["source"], source);
        assert!(state["constituent"].is_null());
        assert!(state["paired_with_previous"].is_null());
    }
}

#[test]
fn vvc_colour_volume_applicability_uses_the_selected_transfer_and_carrier() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("selected-colour.vvc");
    let path = file.to_str().unwrap();
    let ols = include_bytes!("../../../../codec/vvc/tests/vtm-ols.vvc");
    // Layer 0 carries nested ATC 2 and CCV, both addressing all layers.
    // Extracting layer 3 removes both carriers and its VUI has no transfer.
    let nested = [
        0, 0, 0, 1, 0, 0xb9, 208, 6, 5, 0, 0, 48, 16, 0, 133, 4, 0x30, 147, 1, 2, 133, 4, 0x30,
        149, 1, 0xc0, 0x80,
    ];
    let repeat = [0, 0, 0, 1, 3, 0xb9, 149, 1, 0xc0, 0x80];
    let eob = [0, 0, 0, 1, 0, 0xb1];
    for copy in [&repeat[..], &[]] {
        std::fs::write(
            &file,
            [
                &ols[..210],
                &nested,
                &ols[210..569],
                copy,
                &ols[569..],
                &eob,
            ]
            .concat(),
        )
        .unwrap();
        for point in ["0:0", "1:0"] {
            let query = report(&["query", "pictures", path, "--vvc-operating-point", point]);
            let row = &query["data"]["rows"][0];
            assert_eq!(
                row["vvc_content_colour_volume_update"],
                json!({"unit_id":7,"record":7,"rbsp_byte":19})
            );
            if point == "0:0" {
                assert_eq!(row["vvc_content_colour_volume_status"], "ignored");
            } else if copy.is_empty() {
                assert!(row.get("vvc_content_colour_volume_status").is_none());
            } else {
                assert_eq!(row["vvc_content_colour_volume_status"], "unknown");
            }
        }
    }
}

#[test]
fn vvc_light_level_covers_only_its_selected_clvs_and_keeps_the_actual_carrier() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("lighting.vvc");
    let path = file.to_str().unwrap();
    let base = include_bytes!("../../../../codec/vvc/tests/vtm-shutter-timing.vvc");
    // VTM 24.0 mastering display and viewing environment. Place the light
    // level on the T4 picture, which is decoded second and output last.
    let mut mastering = [
        0, 0, 1, 0, 0xb9, 137, 24, 0x33, 0xc2, 0x86, 0xc4, 0x1d, 0x4c, 0x0b, 0xb8, 0x84, 0xd0,
        0x3e, 0x80, 0x3d, 0x13, 0x40, 0x42, 0, 0x98, 0x96, 0x80, 0, 0, 3, 0, 1, 0x80,
    ];
    let ambient = [
        0, 0, 1, 0, 0xb9, 148, 8, 0, 1, 0x86, 0xa0, 0x3d, 0x13, 0x40, 0x42, 0x80,
    ];
    let mut level = [0, 0, 0, 1, 0, 0xbd, 144, 4, 3, 0xe8, 1, 0x90, 0x80];
    let eob = [0, 0, 0, 1, 0, 0xb1];
    let compose = |display: &[u8], light: &[u8]| {
        [
            &base[..278],
            display,
            &ambient,
            &base[278..515],
            light,
            &base[515..],
        ]
        .concat()
    };
    let stream = compose(&mastering, &level);
    std::fs::write(&file, [stream.as_slice(), &eob].concat()).unwrap();
    let source = json!({"unit_id":10,"record":10,"rbsp_byte":2});
    for kind in ["pictures", "displays"] {
        let query = report(&["query", kind, path]);
        let rows = query["data"]["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 3);
        for row in rows {
            let display = &row["vvc_mastering_display"];
            assert_eq!(display["source"]["record"], 2);
            assert_eq!(
                display["primaries_xy_x50000"],
                json!([[13250, 34500], [7500, 3000], [34000, 16000]])
            );
            assert_eq!(display["white_point_xy_x50000"], json!([15635, 16450]));
            assert_eq!(display["min_luminance_cd_m2_x10000"], 1);
            assert_eq!(display["max_luminance_cd_m2_x10000"], 10_000_000);
            let viewing = &row["vvc_ambient_viewing"];
            assert_eq!(viewing["source"]["record"], 3);
            assert_eq!(viewing["light_xy_x50000"], json!([15635, 16450]));
            assert_eq!(viewing["illuminance_lux_x10000"], 100_000);
            let active = &row["vvc_content_light"];
            assert_eq!(active["source"], source);
            assert_eq!(active["max_cll_cd_m2"], 1000);
            assert_eq!(active["max_fall_cd_m2"], 400);
            assert_eq!(
                row.get("vvc_content_light_update"),
                (row["picture"] == 1).then_some(&source)
            );
            for prop in ["vvc_mastering_display_update", "vvc_ambient_viewing_update"] {
                assert_eq!(row.get(prop).is_some(), row["picture"] == 0);
            }
        }
    }
    for (point, len) in [("0:0", 1), ("0:4", 2)] {
        let query = report(&["query", "pictures", path, "--vvc-operating-point", point]);
        let rows = query["data"]["rows"].as_array().unwrap();
        assert_eq!(rows.len(), len);
        for row in rows {
            assert_eq!(row.get("vvc_content_light").is_some(), len == 2);
            assert_eq!(row["vvc_mastering_display"]["source"]["record"], 2);
        }
    }
    // Unknown components are independent. No maxima can cross either
    // boundary, even within a single input and output layer.
    mastering[7..9].copy_from_slice(&50_000u16.to_be_bytes());
    level[10..12].fill(0);
    let partial = compose(&mastering, &level);
    std::fs::write(&file, [base.as_slice(), &partial, base, &eob].concat()).unwrap();
    let query = report(&["query", "pictures", path]);
    let rows = query["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 9);
    for (index, row) in rows.iter().enumerate() {
        if (3..6).contains(&index) {
            let active = &row["vvc_content_light"];
            assert_eq!(active["source"]["record"], 22);
            assert_eq!(active["max_cll_cd_m2"], 1000);
            assert_eq!(active.get("max_fall_cd_m2"), Some(&Value::Null));
            assert_eq!(
                row["vvc_mastering_display"]["primaries_xy_x50000"][0],
                json!([null, 34500])
            );
        } else {
            assert!(row.get("vvc_content_light").is_none());
            assert!(row.get("vvc_mastering_display").is_none());
            assert!(row.get("vvc_ambient_viewing").is_none());
        }
    }
}

#[test]
fn vvc_sequence_fields_use_copies_that_reach_the_selected_layer() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("selected.vvc");
    let path = file.to_str().unwrap();
    let ols = include_bytes!("../../../../codec/vvc/tests/vtm-ols.vvc");
    // A nested all-layer declaration on the base layer. OLS 1 keeps only
    // layer 3, which may repeat the same value in a separate SEI.
    for (field, payload) in [
        ("vvc_alternative_transfer", &[147, 1, 16][..]),
        ("vvc_content_light", &[144, 4, 3, 0xe8, 1, 0x90][..]),
    ] {
        let update = format!("{field}_update");
        let nested = [
            &[
                0,
                0,
                0,
                1,
                0,
                0xb9,
                208,
                6,
                5,
                0,
                0,
                48,
                16,
                0,
                133,
                1 + payload.len() as u8,
                0x30,
            ][..],
            payload,
            &[0x80],
        ]
        .concat();
        let repeat = [&[0, 0, 0, 1, 3, 0xb9][..], payload, &[0x80]].concat();
        let eob = [0, 0, 0, 1, 0, 0xb1];
        let physical = json!({"unit_id":7,"record":7,"rbsp_byte":13});
        let selected = json!({"unit_id":14,"record":14,"rbsp_byte":2});
        for copy in [&repeat[..], &[]] {
            std::fs::write(
                &file,
                [
                    &ols[..210],
                    &nested,
                    &ols[210..569],
                    copy,
                    &ols[569..],
                    &eob,
                ]
                .concat(),
            )
            .unwrap();
            for point in ["1:0", "0:0"] {
                let query = report(&["query", "pictures", path, "--vvc-operating-point", point]);
                let rows = query["data"]["rows"].as_array().unwrap();
                assert_eq!(rows.len(), 3);
                assert_eq!(rows[0][update.as_str()], physical);
                for (i, row) in rows.iter().enumerate() {
                    assert_eq!(row.get(update.as_str()).is_some(), i == 0);
                    if point == "0:0" {
                        assert_eq!(row[field]["source"], physical);
                    } else if copy.is_empty() {
                        assert!(row.get(field).is_none());
                    } else {
                        assert_eq!(row[field]["source"], selected);
                    }
                }
            }
        }
    }
}

#[test]
fn vvc_imaging_updates_and_effective_values_follow_individual_display_events() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("imaging.vvc");
    let path = file.to_str().unwrap();
    let stream = include_bytes!("../../../../codec/vvc/tests/vtm-shutter-timing.vvc");
    // Two VTM CTI IDs in reverse order. A one-picture transform coexists
    // with a persistent one. The following offsets count unescaped bytes.
    let local = [
        142, 25, 12, 24, 72, 128, 73, 16, 0, 0, 0, 8, 3, 255, 0, 64, 32, 12, 4, 1, 65, 16, 132, 65,
        32, 80, 24,
    ];
    let keep = [
        142, 15, 162, 48, 0, 0, 0, 8, 3, 254, 0, 64, 48, 28, 15, 7, 224,
    ];
    let phase = [212, 4, 1, 1, 255, 255];
    let optimization = [
        215, 14, 0x78, 0, 63, 0, 27, 0x11, 0x93, 0, 255, 0, 191, 0, 13, 7,
    ];
    let infrared = [218, 5, 0x45, 0x33, 0x0c, 0x60, 1];
    let payload = [&local[..], &keep, &phase, &optimization, &infrared, &[0x80]].concat();
    let ebsp = wire_codec::ebsp::rbsp_vec_to_ebsp_bytes(payload);
    let mut bytes = [
        &stream[..315],
        &[0, 0, 0, 1, 0, 0xb9],
        &ebsp,
        &stream[315..],
    ]
    .concat();
    let carrier = |rbsp_byte: u32| json!({"unit_id":3,"record":3,"rbsp_byte":rbsp_byte});
    std::fs::write(&file, &bytes).unwrap();
    let pending = report(&["query", "pictures", path]);
    let first = &pending["data"]["rows"][0];
    assert_eq!(
        first["vvc_colour_transform_updates"][0]["source"],
        carrier(29)
    );
    assert_eq!(
        first["vvc_colour_transform_updates"][1]["source"],
        carrier(2)
    );
    assert_eq!(first["vvc_phase_indication_update"], carrier(46));
    assert_eq!(first["vvc_encoder_optimization_update"], carrier(52));
    assert_eq!(first["vvc_modality_update"], carrier(68));
    for key in [
        "vvc_colour_transforms",
        "vvc_phase_indication",
        "vvc_encoder_optimization",
        "vvc_modality",
    ] {
        assert!(first.get(key).is_none(), "{key}");
    }

    bytes.extend_from_slice(&[0, 0, 0, 1, 0, 0xb1]);
    std::fs::write(&file, bytes).unwrap();
    let pictures = report(&["query", "pictures", path]);
    let displays = report(&["query", "displays", path]);
    for (index, (picture, quant)) in [(0usize, 29), (2, 41), (1, 40)].into_iter().enumerate() {
        let row = &displays["data"]["rows"][index];
        assert_eq!(row["picture"], picture);
        let transforms = row["vvc_colour_transforms"].as_array().unwrap();
        assert_eq!(transforms.len(), if index == 0 { 2 } else { 1 });
        assert_eq!(
            transforms[0],
            json!({"source":carrier(29),"colour_transform_id":0,"state":"signalled","persistent":true})
        );
        if index == 0 {
            assert_eq!(
                transforms[1],
                json!({"source":carrier(2),"colour_transform_id":23,"state":"signalled","persistent":false})
            );
        } else {
            assert!(row.get("vvc_colour_transform_updates").is_none());
            assert!(row.get("vvc_modality_update").is_none());
        }
        assert_eq!(
            row["vvc_phase_indication"],
            json!({"state":"signalled","source":carrier(46),
            "horizontal":{"numerator":1,"denominator":2},"vertical":{"numerator":255,"denominator":256}})
        );
        let eoi = &row["vvc_encoder_optimization"];
        assert_eq!(eoi["source"], carrier(52));
        assert_eq!(eoi["pic_quant"], quant);
        assert_eq!(eoi["source_picture_indicated"], index == 0);
        assert_eq!(eoi["type"], 63);
        assert_eq!(eoi["original_size"], json!([256, 192]));
        assert_eq!(
            row["vvc_modality"],
            json!({"source":carrier(68),"state":"signalled","persistent":true,
            "modality_type":2,"ignores_vui_colour":true,
            "min_wavelength_fm":"780000000","max_wavelength_fm":"1000000000000"})
        );
        for key in [
            "vvc_colour_transforms",
            "vvc_phase_indication",
            "vvc_encoder_optimization",
            "vvc_modality",
        ] {
            assert_eq!(pictures["data"]["rows"][picture][key], row[key]);
        }
    }
}

#[test]
fn vvc_infrared_does_not_infer_colour_volume_from_suppressed_vui_fields() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("infrared.vvc");
    let stream = include_bytes!("../../../../codec/vvc/tests/vtm-atc-ccv.vvc");
    let infrared = [0, 0, 0, 1, 0, 0xb9, 218, 5, 0x45, 0x33, 0x0c, 0x60, 1, 0x80];
    let eob = [0, 0, 0, 1, 0, 0xb1];
    let mut bytes = [&stream[..142], &infrared, &stream[142..], &eob].concat();
    // Unknown primaries/matrix prevent a positive CCV decision. A nominal
    // transfer explicitly excluded by H.274 still rules it out, even with ATC.
    assert_eq!(bytes[119], 0x1c);
    for (vui, status) in [(0x1c, "unknown"), (0x08, "ignored")] {
        bytes[119] = vui;
        std::fs::write(&file, &bytes).unwrap();
        for kind in ["pictures", "displays"] {
            let result = report(&["query", kind, file.to_str().unwrap()]);
            let rows = result["data"]["rows"].as_array().unwrap();
            assert_eq!(rows.len(), 3);
            for (i, row) in rows.iter().enumerate() {
                assert_eq!(row["vvc_modality"]["ignores_vui_colour"], true);
                assert_eq!(
                    row["vvc_alternative_transfer"]["preferred_transfer_characteristics"],
                    16
                );
                assert_eq!(
                    row.get("vvc_content_colour_volume_status"),
                    (i == 0).then_some(&json!(status))
                );
                assert!(row.get("vvc_content_colour_volume").is_none());
            }
        }
    }
}

#[test]
fn vvc_transfer_and_colour_volume_keep_their_own_sources_and_applicability() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("colour.vvc");
    let path = file.to_str().unwrap();
    let stream = include_bytes!("../../../../codec/vvc/tests/vtm-atc-ccv.vvc");
    let transfer = json!({"unit_id":2, "record":2, "rbsp_byte":2});
    let volume = json!({"unit_id":3, "record":3, "rbsp_byte":2});
    let cancel = [0, 0, 0, 1, 0, 0xb9, 149, 1, 0xc0, 0x80];
    // The unmodified VTM 24.0 payload omits the two reserved bits. Read its
    // actual H.274 V4 values, even when they differ from the encoder settings.
    let mut bytes = [&stream[..341], &cancel, &stream[341..]].concat();
    for ignored in [false, true] {
        if ignored {
            // Nominal transfer 4 in the VUI excludes CCV even with ATC 16.
            assert_eq!(bytes[119], 0x1c);
            bytes[119] = 0x08;
        }
        std::fs::write(&file, &bytes).unwrap();
        let pictures = report(&["query", "pictures", path]);
        let displays = report(&["query", "displays", path]);
        for result in [&pictures, &displays] {
            let rows = result["data"]["rows"].as_array().unwrap();
            assert_eq!(rows.len(), 3);
            assert_eq!(rows[0]["vvc_alternative_transfer_update"], transfer);
            for (i, row) in rows.iter().enumerate() {
                assert_eq!(
                    row["vvc_alternative_transfer"],
                    json!({
                        "preferred_transfer_characteristics":16,"source":transfer
                    })
                );
                assert_eq!(row.get("vvc_alternative_transfer_update").is_some(), i == 0);
            }
            assert_eq!(rows[0]["vvc_content_colour_volume_update"], volume);
            let cancellation = json!({"unit_id":7, "record":7, "rbsp_byte":2});
            assert_eq!(rows[1]["vvc_content_colour_volume_update"], cancellation);
            assert!(rows[2].get("vvc_content_colour_volume_update").is_none());
            assert!(rows[2].get("vvc_content_colour_volume_status").is_none());
            assert!(rows[2].get("vvc_content_colour_volume").is_none());
            if ignored {
                assert_eq!(rows[0]["vvc_content_colour_volume_status"], "ignored");
                assert!(rows[0].get("vvc_content_colour_volume").is_none());
            } else {
                assert_eq!(rows[0]["vvc_content_colour_volume_status"], "applicable");
                assert_eq!(
                    rows[0]["vvc_content_colour_volume"],
                    json!({
                        "state":"signalled", "persistent":true,"source":volume,
                        "primaries":[[60000,120000],[30000,12000],[128000,66000]],
                        "min_luminance":0,"max_luminance":4000000,"avg_luminance":400002
                    })
                );
                assert_eq!(
                    rows[1]["vvc_content_colour_volume"],
                    json!({
                        "state":"cancelled","source":cancellation
                    })
                );
            }
        }
    }
}

#[test]
fn vvc_source_timing_follows_output_order_and_shutter_uses_the_producer_sublayer() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("timing.vvc");
    let path = file.to_str().unwrap();
    let stream = include_bytes!("../../../../codec/vvc/tests/vtm-shutter-timing.vvc");
    let shutter = json!({"unit_id":2, "record":2, "rbsp_byte":2});
    let timing = json!({"unit_id":3,"record":3,"rbsp_byte":2});
    std::fs::write(&file, stream).unwrap();
    let pending = report(&["query", "pictures", path]);
    let rows = pending["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["vvc_shutter_interval_update"], shutter);
    assert_eq!(rows[0]["vvc_source_picture_timing_update"], timing);
    for (row, (tid, ticks)) in rows.iter().zip([(0, 562500), (4, 375000), (5, 300000)]) {
        assert_eq!(
            row["vvc_shutter_interval"],
            json!({
                "source":shutter,"time_scale":27000000,"temporal_id":tid,"ticks":ticks
            })
        );
        assert!(row.get("vvc_source_picture_timing").is_none());
        assert!(row["display"].is_null());
    }
    let eob = [0, 0, 0, 1, 0, 0xb1];
    // POC 1 (T5) is decoded last but released before POC 2 (T4).
    let cancel = [0, 0, 0, 1, 0, 0xbe, 216, 1, 0xc0, 0x80];
    for update in [&[][..], &cancel] {
        std::fs::write(
            &file,
            [&stream[..607], update, &stream[607..], &eob].concat(),
        )
        .unwrap();
        let pictures = report(&["query", "pictures", path]);
        let displays = report(&["query", "displays", path]);
        let output = displays["data"]["rows"].as_array().unwrap();
        assert_eq!(output.len(), 3);
        for (i, (picture, tid, scale, signed)) in [
            (0usize, 0, 32, "-32032"),
            (2, 5, 1, "-1001"),
            (1, 4, 2, "-2002"),
        ]
        .into_iter()
        .enumerate()
        {
            let row = &output[i];
            let producer = &pictures["data"]["rows"][picture];
            assert_eq!(row["picture"], picture);
            // The coded EOB is part of the final AU, whose record
            // differs from the producer on both delayed pictures.
            assert_eq!(row["record"], pictures["data"]["rows"][2]["record"]);
            assert_eq!(row["origin_record"], producer["record"]);
            assert_eq!(
                row["vvc_shutter_interval"],
                rows[picture]["vvc_shutter_interval"]
            );
            assert_eq!(
                producer.get("vvc_source_picture_timing"),
                row.get("vvc_source_picture_timing")
            );
            if update.is_empty() || i == 0 {
                assert_eq!(
                    row["vvc_source_picture_timing"],
                    json!({
                        "state":"signalled","persistent":true,"source":timing,"matches_output":false,
                        "interval":{"source_type":17,"effective_source_type":17,"time_scale":24000,
                        "elemental_ticks":1001,"direction":"next","temporal_id":tid,"scale":scale,
                        "synthesized":false,"signed_ticks":signed}
                    })
                );
            } else if i == 1 {
                let origin = json!({"unit_id":10,"record":10,"rbsp_byte":2});
                assert_eq!(row["vvc_source_picture_timing_update"], origin);
                assert_eq!(
                    row["vvc_source_picture_timing"],
                    json!({"state":"cancelled","source":origin})
                );
            } else {
                assert!(row.get("vvc_source_picture_timing").is_none());
            }
        }
    }
}

#[test]
fn vvc_depth_queries_follow_the_producer_and_replace_the_whole_declaration() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("depth.vvc");
    let stream = include_bytes!("../../../inputs/tests/vtm.vvc");
    let sdi = [0, 0, 0, 1, 0, 0xb9, 208, 6, 5, 0, 8, 0, 0x43, 0, 0x80];
    let first = [
        0, 0, 0, 1, 0, 0xb9, 177, 14, 0xf2, 0x47, 0xc1, 0x21, 2, 0x80, 2, 0x21, 0x37, 0x60, 0,
        0x10, 0, 8, 0x80,
    ];
    // Only ZNear is signalled. The payload contains an emulation-prevention byte.
    let near = [
        0, 0, 0, 1, 0, 0xb9, 177, 7, 0x86, 1, 0xf0, 0, 0, 3, 0, 8, 0x80,
    ];
    let bytes = [
        &stream[..187],
        &sdi,
        &stream[187..371],
        &first,
        &stream[371..469],
        &near,
        &stream[469..],
    ]
    .concat();
    std::fs::write(&path, bytes).unwrap();
    let read = |entity: &str| report(&["query", entity, path.to_str().unwrap()]);
    let pictures = read("pictures");
    let rows = pictures["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    for row in rows {
        assert_eq!(row["auxiliary"], "depth");
        assert_eq!(
            row["vvc_sdi"],
            json!({
                "aux_id": 2,
                "source": {"unit_id": 5, "record": 5, "rbsp_byte": 2}
            })
        );
    }
    assert!(rows[0].get("vvc_depth").is_none());
    assert_eq!(
        rows[1]["vvc_depth"],
        json!({
            "source": {"unit_id": 9, "record": 9, "rbsp_byte": 2},
            "type": 3, "disparity_ref_view_id": 0, "nonlinear_points": 3,
            "z_near": 1.5, "z_far": 4.0, "d_min": -2.0, "d_max": 11.0,
        })
    );
    let last = &rows[2]["vvc_depth"];
    assert_eq!(last["source"]["unit_id"], 13);
    assert!(last["z_near"].is_number());
    assert!(last["d_min"].is_null() && last["z_far"].is_null());
    assert_eq!(last["nonlinear_points"], 0);
    let displays = read("displays");
    let events = displays["data"]["rows"].as_array().unwrap();
    assert!(!events.is_empty());
    for event in events {
        let picture = &rows[event["picture"].as_u64().unwrap() as usize];
        assert_eq!(event["origin_record"], picture["record"]);
        assert_eq!(event["auxiliary"], "depth");
        assert_eq!(event["vvc_sdi"], picture["vvc_sdi"]);
        assert_eq!(event.get("vvc_depth"), picture.get("vvc_depth"));
    }
}

#[test]
fn vvc_film_grain_pictures_follow_display_order_and_keep_their_original_messages() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("grain.vvc");
    let stream = include_bytes!("../../../../codec/vvc/tests/vvenc-b.vvc");
    let keep = [0, 0, 0, 1, 0, 0xbe, 19, 6, 1, 32, 0, 0, 255, 88, 0x80];
    let cancel = [0, 0, 0, 1, 0, 0xbe, 19, 1, 0xc0, 0x80];
    let bytes = [
        &stream[..907],
        &keep,
        &stream[907..1047],
        &cancel,
        &stream[1047..],
        &[0, 0, 0, 1, 0, 0xb1],
    ]
    .concat();
    std::fs::write(&path, bytes).unwrap();
    let path = path.to_str().unwrap();
    let pictures = report(&["query", "pictures", path]);
    let rows = pictures["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 12);
    let origin = json!({"unit_id":5,"record":5,"rbsp_byte":2});
    let stop = json!({"unit_id":7,"record":7,"rbsp_byte":2});
    assert_eq!(rows[3]["vvc_film_grain_update"], origin);
    assert_eq!(rows[4]["vvc_film_grain_update"], stop);
    assert!(rows[2].get("vvc_film_grain_update").is_none());
    // Picture 2 was decoded first, but displayed after picture 3.
    assert_eq!(
        rows[2]["vvc_film_grain"],
        json!({"state":"signalled","persistent":true,"source":origin})
    );
    assert_eq!(rows[3]["vvc_film_grain"], rows[2]["vvc_film_grain"]);
    assert_eq!(
        rows[4]["vvc_film_grain"],
        json!({"state":"cancelled","source":stop})
    );
    assert!(rows[1].get("vvc_film_grain").is_none());
    let displays = report(&["query", "displays", path]);
    let events = displays["data"]["rows"].as_array().unwrap();
    assert_eq!(events.len(), 12);
    for event in events {
        let i = event["picture"].as_u64().unwrap() as usize;
        assert_eq!(event.get("vvc_film_grain"), rows[i].get("vvc_film_grain"));
    }
}

#[test]
fn vvc_orientation_and_sample_shape_follow_releases_and_cancel_independently() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("shape.vvc");
    let path = file.to_str().unwrap();
    let clip = include_bytes!("../../../../codec/vvc/tests/vtm-sari.vvc");
    // VTM 24.0: the SPS declares square samples, the first SARI a persistent 4:3.
    // Add a rotation in its own carrier, followed by two updates in the P1 carrier.
    let rotate = [0, 0, 1, 0, 0xb9, 47, 1, 0x68, 0x80];
    for (update, p1_size, p2_size) in [
        (&[][..], json!([4, 3]), json!([4, 3])),
        (&[204, 1, 0xc0], json!([1, 1]), json!([1, 1])),
        (&[204, 2, 0, 0x20], Value::Null, json!([1, 1])),
        (&[204, 2, 0x44, 0x60], Value::Null, Value::Null),
    ] {
        let second = [0, 0, 0, 1, 0, 0xb9, 47, 1, 0xc0];
        std::fs::write(
            &file,
            [
                &clip[..140],
                &rotate,
                &clip[140..296],
                &second,
                update,
                &[0x80],
                &clip[296..],
            ]
            .concat(),
        )
        .unwrap();
        let pictures = report(&["query", "pictures", path]);
        let rows = pictures["data"]["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(
            rows[0]["vvc_display_orientation"],
            json!({
                "state":"signalled","transform_type":5,"anticlockwise_degrees":90,
                "mirror_horizontal":false,"persistent":true,
                "source":{"unit_id":2,"record":2,"rbsp_byte":2}
            })
        );
        assert_eq!(rows[1]["vvc_display_orientation"]["state"], "cancelled");
        assert!(rows[2].get("vvc_display_orientation").is_none());
        let first = json!({"unit_id":3,"record":3,"rbsp_byte":2});
        assert_eq!(rows[0]["vvc_sample_aspect_ratio_update"], first);
        assert_eq!(
            rows[0]["vvc_sample_aspect_ratio"],
            json!({
                "state":"signalled","idc":255,"extended":[4,3],"persistent":true,"source":first
            })
        );
        if update.is_empty() {
            assert_eq!(rows[2]["vvc_sample_aspect_ratio"]["source"], first);
        } else {
            assert_eq!(
                rows[1]["vvc_sample_aspect_ratio_update"],
                json!({"unit_id":7,"record":7,"rbsp_byte":5})
            );
        }
        let displays = report(&["query", "displays", path]);
        let released = displays["data"]["rows"].as_array().unwrap();
        assert_eq!(released.len(), 3);
        for (i, size) in [json!([4, 3]), p1_size, p2_size].into_iter().enumerate() {
            assert_eq!(rows[i].get("vvc_sample_size"), Some(&size));
            assert_eq!(
                rows[i]["vvc_vui_aspect_ratio"],
                json!({
                    "constant":false,"idc":1,"extended":null,"source":{"unit_id":0,"record":0}
                })
            );
            for key in [
                "vvc_sample_size",
                "vvc_sample_aspect_ratio",
                "vvc_vui_aspect_ratio",
                "vvc_display_orientation",
            ] {
                assert_eq!(rows[i].get(key), released[i].get(key));
            }
        }
    }
}

#[test]
fn vvc_shape_and_orientation_distinguish_partial_coverage_and_selected_ols() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("nested.vvc");
    let path = file.to_str().unwrap();
    let eob = [0, 0, 0, 1, 0, 0xb1];
    let stream = include_bytes!("../../../../codec/vvc/tests/vtm-subpic-id31.vvc");
    // Only one subpicture is addressed. A subsequent whole-picture message
    // in the same NAL can independently replace each uncertain declaration.
    let partial = [
        0, 0, 0, 1, 0, 0xb9, 133, 9, 0x5a, 0xd0, 47, 1, 0x68, 204, 2, 0x40, 0x60,
    ];
    for (extra, state, offset, size) in [
        (&[][..], "unknown", 6, Value::Null),
        (
            &[47, 1, 0x68, 204, 2, 0x40, 0x60],
            "signalled",
            13,
            json!([1, 1]),
        ),
    ] {
        std::fs::write(
            &file,
            [
                &stream[..135],
                &partial,
                extra,
                &[0x80],
                &stream[135..],
                &eob,
            ]
            .concat(),
        )
        .unwrap();
        let query = report(&["query", "displays", path]);
        let rows = query["data"]["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        for row in rows {
            assert_eq!(row.get("vvc_sample_size"), Some(&size));
            for (key, pos) in [
                ("vvc_display_orientation", offset),
                ("vvc_sample_aspect_ratio", offset + 3),
            ] {
                assert_eq!(row[key]["state"], state);
                assert_eq!(
                    row[key]["source"],
                    json!({"unit_id":2,"record":2,"rbsp_byte":pos})
                );
            }
        }
    }

    // Two scalable nesting messages are promoted into the selected OLS.
    let stream = include_bytes!("../../../../codec/vvc/tests/vtm-grouped.vvc");
    let prefix = [
        0, 0, 1, 0, 0xb9, 133, 4, 0x30, 47, 1, 0x68, 133, 5, 0x30, 204, 2, 0x40, 0x60, 0x80,
    ];
    std::fs::write(
        &file,
        [&stream[..196], &prefix, &stream[196..642], &eob].concat(),
    )
    .unwrap();
    let query = report(&["query", "displays", path, "--vvc-operating-point", "0:0"]);
    let rows = query["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["vvc_sample_size"], json!([1, 1]));
    for (key, pos) in [
        ("vvc_display_orientation", 5),
        ("vvc_sample_aspect_ratio", 11),
    ] {
        assert_eq!(rows[0][key]["state"], "signalled");
        assert_eq!(
            rows[0][key]["source"],
            json!({"unit_id":6,"record":6,"rbsp_byte":pos})
        );
    }
}

#[test]
fn vvc_display_properties_wait_for_release_and_distinguish_cancellation_from_absence() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("pending.vvc");
    let path = file.to_str().unwrap();
    let prefix = [0, 0, 0, 1, 0, 0xb9, 47, 1, 0x68, 204, 1, 0xc0, 0x80];
    let grouped = include_bytes!("../../../../codec/vvc/tests/vtm-grouped.vvc");
    std::fs::write(
        &file,
        [&grouped[..196], &prefix, &grouped[196..642]].concat(),
    )
    .unwrap();
    let pending = report(&["query", "pictures", path]);
    let first = &pending["data"]["rows"][0];
    assert_eq!(
        first["vvc_display_orientation_update"],
        json!({"unit_id":6,"record":6,"rbsp_byte":2})
    );
    assert_eq!(
        first["vvc_sample_aspect_ratio_update"],
        json!({"unit_id":6,"record":6,"rbsp_byte":5})
    );
    for key in [
        "vvc_display_orientation",
        "vvc_sample_aspect_ratio",
        "vvc_sample_size",
    ] {
        assert!(first.get(key).is_none());
    }
    assert_eq!(
        report(&["query", "displays", path])["data"]["rows"],
        json!([])
    );

    // There is no VUI baseline. The cancellation is observable once, but
    // cannot supply a sample shape for this or any subsequent picture.
    let clip = include_bytes!("../../../../codec/vvc/tests/vtm-subpic-id31.vvc");
    std::fs::write(&file, [&clip[..135], &prefix, &clip[135..]].concat()).unwrap();
    for entity in ["pictures", "displays"] {
        let output = report(&["query", entity, path]);
        let rows = output["data"]["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows[0].get("vvc_vui_aspect_ratio").is_none());
        assert_eq!(rows[0]["vvc_sample_aspect_ratio"]["state"], "cancelled");
        assert_eq!(rows[0].get("vvc_sample_size"), Some(&Value::Null));
        assert!(rows[1].get("vvc_sample_aspect_ratio").is_none());
        assert!(rows[1].get("vvc_sample_size").is_none());
        assert_eq!(
            rows[1]["vvc_display_orientation"]["source"],
            rows[0]["vvc_display_orientation_update"]
        );
    }
}

#[test]
fn vvc_alpha_channel_uses_the_surviving_carrier_and_reports_partial_scope() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("aci.vvc");
    let path = file.to_str().unwrap();
    let eob = [0, 0, 0, 1, 0, 0xb1];
    let ols = include_bytes!("../../../../codec/vvc/tests/vtm-ols.vvc");
    // After C.6, only the copy in layer 3 survives. Original SDI declares
    // layer 3 as alpha, but the selected OLS omits its primary layer 0.
    for (message, state) in [
        (&[165, 4, 4, 0, 32, 5][..], "signalled"),
        (&[165, 1, 0xc0], "cancelled"),
    ] {
        let prefix = [
            0,
            0,
            0,
            1,
            0,
            0xb9,
            208,
            6,
            5,
            0,
            0,
            48,
            16,
            0,
            133,
            1 + message.len() as u8,
            0x30,
        ];
        let repeat = [0, 0, 0, 1, 3, 0xb9];
        std::fs::write(
            &file,
            [
                &ols[..210],
                &prefix,
                message,
                &[0x80],
                &ols[210..569],
                &repeat,
                message,
                &[0x80],
                &ols[569..],
                &eob,
            ]
            .concat(),
        )
        .unwrap();
        let query = report(&["query", "pictures", path, "--vvc-operating-point", "1:0"]);
        let rows = query["data"]["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 3);
        assert_eq!(
            rows[0]["vvc_alpha_channel_update"],
            json!({"unit_id":7,"record":7,"rbsp_byte":13})
        );
        for (i, row) in rows.iter().enumerate() {
            assert!(row.get("vvc_alpha_samples").is_none());
            if i == 0 || state == "signalled" {
                assert_eq!(row["vvc_alpha_channel"]["state"], state);
                assert_eq!(
                    row["vvc_alpha_channel"]["source"],
                    json!({"unit_id":14,"record":14,"rbsp_byte":2})
                );
            } else {
                assert!(row.get("vvc_alpha_channel").is_none());
            }
        }
    }
    let stream = include_bytes!("../../../../codec/vvc/tests/vtm-subpic-id31.vvc");
    // SDI plus scalable nesting limited to one subpicture. Persistence may
    // carry the unknown state, never the payload's whole-picture values.
    let partial = [
        0, 0, 0, 1, 0, 0xb9, 208, 6, 5, 0, 0, 16, 16, 0, 133, 8, 0x5a, 0xe0, 165, 4, 0, 0, 0x80,
        0x78, 0x80,
    ];
    std::fs::write(
        &file,
        [&stream[..135], &partial, &stream[135..], &eob].concat(),
    )
    .unwrap();
    let query = report(&["query", "displays", path]);
    let rows = query["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    for row in rows {
        assert_eq!(
            row["vvc_alpha_channel"],
            json!({
                "state":"unknown","source":{"unit_id":2,"record":2,"rbsp_byte":14}
            })
        );
    }
}

#[test]
fn vvc_alpha_channel_retains_selected_and_delayed_sources_across_two_layers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("aci.vvc");
    let stream = include_bytes!("../../../../codec/vvc/tests/vtm-grouped.vvc");
    // SDI identifies primary layer 0 and alpha layer 1. Nested ACI applies
    // to both. Only layer 0 cancels, before any of the delayed releases.
    let start = [
        0, 0, 0, 1, 0, 0xb9, 208, 6, 5, 0, 0, 16, 16, 0, 133, 7, 0x30, 165, 4, 4, 0, 32, 5, 0x80,
    ];
    let cancel = [0, 0, 0, 1, 0, 0xb9, 165, 1, 0xc0, 0x80];
    let bytes = [
        &stream[..196],
        &start,
        &stream[196..649],
        &cancel,
        &stream[649..],
        &[0, 0, 0, 1, 0, 0xb1],
    ]
    .concat();
    std::fs::write(&path, bytes).unwrap();
    let read = |entity: &str, point: &str| {
        report(&[
            "query",
            entity,
            path.to_str().unwrap(),
            "--vvc-operating-point",
            point,
        ])
    };
    let start = json!({"unit_id":6,"record":6,"rbsp_byte":13});
    let stop = json!({"unit_id":15,"record":15,"rbsp_byte":2});
    let expected = json!({
        "state":"signalled", "use_idc":0,"bit_depth":10,"transparent_value":0,
        "opaque_value":1024,"increment":true,"clip_type":null,"source":start,
    });
    for (point, count) in [("1:0", 6), ("0:0", 3)] {
        let pictures = read("pictures", point);
        let rows = pictures["data"]["rows"].as_array().unwrap();
        assert_eq!(rows.len(), count);
        let cancelled = if count == 6 { 2 } else { 1 };
        for (i, picture) in rows.iter().enumerate() {
            if count == 6 && i % 2 == 1 {
                let end = if let Some(next) = rows.get(i + 2) {
                    json!({"reason":"replaced","record":next["record"],"unit_id":next["record"]})
                } else {
                    json!({"reason":"end_of_bitstream"})
                };
                assert_eq!(
                    picture["vvc_alpha_samples"],
                    json!({
                        "layer_id":1, "associated_primary_layers":[0], "end":end
                    })
                );
            } else {
                assert!(picture.get("vvc_alpha_samples").is_none());
            }
            if i < cancelled {
                assert_eq!(picture["vvc_alpha_channel_update"], start);
            } else if i == cancelled {
                assert_eq!(picture["vvc_alpha_channel_update"], stop);
            } else {
                assert!(picture.get("vvc_alpha_channel_update").is_none());
            }
            if i == cancelled {
                assert_eq!(
                    picture["vvc_alpha_channel"],
                    json!({"state":"cancelled","source":stop})
                );
            } else if i < cancelled || (count == 6 && i % 2 == 1) {
                assert_eq!(picture["vvc_alpha_channel"], expected);
            } else {
                assert!(picture.get("vvc_alpha_channel").is_none());
            }
        }
        let displays = read("displays", point);
        let events = displays["data"]["rows"].as_array().unwrap();
        assert_eq!(events.len(), count);
        for event in events {
            let picture = &rows[event["picture"].as_u64().unwrap() as usize];
            assert_eq!(event["origin_record"], picture["record"]);
            assert_eq!(
                event.get("vvc_alpha_samples"),
                picture.get("vvc_alpha_samples")
            );
            assert_eq!(
                event.get("vvc_alpha_channel"),
                picture.get("vvc_alpha_channel")
            );
        }
    }
}

#[test]
fn vvc_annotations_page_by_producer_and_keep_separate_label_and_box_origins() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("labels.vvc");
    let stream = include_bytes!("../../../../codec/vvc/tests/vvenc-b.vvc");
    // POC 1 follows POC 2 in decoding order. POC 3 replaces the label
    // definition, keeping both the old assignment and the earlier box.
    let first = [
        0, 0, 0, 1, 0, 0xbe, 202, 30, 31, 226, 16, 97, 0, 0, 128, 0, 0, 32, 98, 0, 34, 92, 0, 8, 0,
        6, 0, 10, 0, 13, 192, 0, 0, 128, 32, 16, 2, 72, 0x80,
    ];
    let replace = [
        0, 0, 0, 1, 0, 0xbe, 202, 7, 31, 228, 64, 99, 0, 72, 64, 0x80,
    ];
    let bytes = [
        &stream[..907],
        &first,
        &stream[907..1047],
        &replace,
        &stream[1047..],
        &[0, 0, 0, 1, 0, 0xb1],
    ]
    .concat();
    std::fs::write(&path, bytes).unwrap();
    let path = path.to_str().unwrap();
    let read = |entity: &str| report(&["query", entity, path]);
    let pictures = read("pictures");
    let rows = pictures["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 12);
    let original = json!({"unit_id":5,"record":5,"rbsp_byte":2});
    let fresh = json!({"unit_id":7,"record":7,"rbsp_byte":2});
    assert_eq!(rows[3]["vvc_regions_update"], original);
    assert!(rows[2].get("vvc_regions_update").is_none());
    assert_eq!(rows[2]["vvc_regions"]["source"], original);
    let info = &rows[4]["vvc_regions"];
    assert_eq!(info["state"], "applied");
    assert_eq!(info["source"], fresh);
    assert_eq!(info["confidence_bits"], 16);
    assert_eq!(info["labels"], 2);
    assert_eq!(info["objects"], 2);
    let displays = read("displays");
    let events = displays["data"]["rows"].as_array().unwrap();
    assert_eq!(events.len(), 12);
    for event in events {
        let i = event["picture"].as_u64().unwrap() as usize;
        assert_eq!(event["vvc_regions"], rows[i]["vvc_regions"]);
    }
    let record = rows[4]["record"].to_string();
    let page = |cursor: &str| {
        report(&[
            "query",
            "annotations",
            path,
            "--record",
            &record,
            "--cursor",
            cursor,
            "--limit",
            "2",
        ])
    };
    let labels = page("0");
    assert_eq!(labels["data"]["next_cursor"], 2);
    let label = &labels["data"]["rows"][0];
    assert_eq!(label["kind"], "label");
    assert_eq!(label["label_id"], 3);
    assert_eq!(label["source"], fresh);
    let objects = page("2");
    assert!(objects["data"]["next_cursor"].is_null());
    let object = &objects["data"]["rows"][0];
    assert_eq!(object["picture"], 4);
    assert_eq!(object["object_id"], 1);
    assert_eq!(object["source"], fresh);
    assert_eq!(
        object["label"],
        json!({"label_id":3,"source":original,"update":2})
    );
    assert_eq!(object["box"]["source"], original);
    assert_eq!(object["box"]["update"], 0);
    assert_eq!(object["box"]["partial"], true);
    assert_eq!(object["box"]["confidence"], 49152);
}

#[test]
fn vvc_omi_update_is_visible_before_eob_but_inherited_identity_requires_release() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("masks.vvc");
    let stream = include_bytes!("../../../../codec/vvc/tests/vtm-tmvp-mixed.vvc");
    let sdi = [0, 0, 0, 1, 0, 0xb9, 208, 6, 5, 4, 0, 0, 0x30, 0, 0x80];
    let keep = [0, 0, 0, 1, 1, 0xbc, 217, 4, 0x76, 0x14, 0x80, 0x28, 0x80];
    let one = [0, 0, 0, 1, 1, 0xbd, 217, 4, 0x36, 0x14, 0x80, 0x28, 0x80];
    let mut bytes = [
        &stream[..210],
        &sdi,
        &stream[210..1175],
        &keep,
        &stream[1175..1402],
        &one,
        &stream[1402..],
    ]
    .concat();
    let read = |entity: &str| {
        report(&[
            "query",
            entity,
            path.to_str().unwrap(),
            "--vvc-operating-point",
            "1:4",
        ])
    };
    std::fs::write(&path, &bytes).unwrap();
    let pending = read("pictures");
    assert_eq!(pending["data"]["rows"][5]["vvc_omi_update"]["unit_id"], 22);
    assert!(pending["data"]["rows"][5].get("vvc_omi").is_none());
    assert_eq!(read("annotations")["data"]["rows"], json!([]));
    bytes.extend_from_slice(&[0, 0, 0, 1, 0, 0xb1]);
    std::fs::write(&path, &bytes).unwrap();
    let pictures = read("pictures");
    let earlier = &pictures["data"]["rows"][3];
    let source = json!({"record":22,"unit_id":22,"rbsp_byte":2});
    assert!(earlier.get("vvc_omi_update").is_none());
    assert_eq!(
        earlier["vvc_omi"],
        json!({"state":"applied","planes":1,"source":source})
    );
    let items = read("annotations");
    let rows = items["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 8);
    assert_eq!(rows[0]["kind"], "mask_plane");
    assert_eq!(rows[0]["object_count"], 1);
    assert_eq!(rows[0]["source"], source);
    assert_eq!(rows[1]["kind"], "mask");
    assert_eq!(rows[1]["picture"], 3);
    assert_eq!(rows[1]["record"], earlier["record"]);
    assert_eq!(rows[1]["layer_id"], 0);
    assert_eq!(rows[1]["mask_id"], 0);
    assert_eq!(rows[1]["origin"], source);
    assert_eq!(rows[5]["origin"]["unit_id"], 28);
}

#[test]
fn vvc_text_descriptions_keep_physical_keys_separate_from_the_released_view() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("descriptions.vvc");
    let path = file.to_str().unwrap();
    let stream = include_bytes!("../../../../codec/vvc/tests/vtm-shutter-timing.vvc");
    // Prefixes from VTM 24.0. The TDI purpose is comment and its ID is 91.
    let text = b"\xdb\x0c\x03\x01\x6d\0en\0Blue\0";
    let image = b"\xe3\x1e\x65\x80urn:example:blue%20sky#view\0";
    let request = [225, 7, 0x5a, 0x80, 2, 0x9a, 0x68, 0, 0x46];
    let rbsp = [&text[..], &image[..], &request, &[0x80]].concat();
    let prefix = wire_codec::ebsp::rbsp_vec_to_ebsp_bytes(rbsp);
    let write = |at: usize, tid: u8, suffix: &[u8]| {
        let cancel = [
            0, 0, 0, 1, 0, tid, 219, 3, 3, 1, 0x6f, 227, 1, 0xc0, 225, 1, 0xc0, 0x80,
        ];
        std::fs::write(
            &file,
            [
                &stream[..315],
                &[0, 0, 0, 1, 0, 0xb9],
                &prefix,
                &stream[315..at],
                &cancel,
                &stream[at..],
                suffix,
            ]
            .concat(),
        )
        .unwrap();
    };
    let carrier = |rbsp_byte: u32| json!({"unit_id":3,"record":3,"rbsp_byte":rbsp_byte});
    // The cancellation in POC 2 is decoded before POC 1 but released last.
    write(515, 0xbd, &[]);
    let pending = report(&["query", "pictures", path]);
    let first = &pending["data"]["rows"][0];
    assert_eq!(first["vvc_text_updates"], 1);
    assert_eq!(first["vvc_image_format_update"], carrier(16));
    assert_eq!(first["vvc_ai_usage_update"], carrier(48));
    assert!(first.get("vvc_text_descriptions").is_none());
    let eob = [0, 0, 0, 1, 0, 0xb1];
    write(515, 0xbd, &eob);
    let pictures = report(&["query", "pictures", path]);
    let displays = report(&["query", "displays", path]);
    let rows = &displays["data"]["rows"];
    for (i, p) in [0, 2, 1].into_iter().enumerate() {
        assert_eq!(rows[i]["picture"], p);
        for key in ["vvc_text_descriptions", "vvc_image_format", "vvc_ai_usage"] {
            assert_eq!(rows[i][key], pictures["data"]["rows"][p][key]);
        }
        if i < 2 {
            assert_eq!(
                rows[i]["vvc_text_descriptions"],
                json!({"count":1,"omitted":false})
            );
            assert_eq!(rows[i]["vvc_image_format"]["source"], carrier(16));
            assert_eq!(rows[i]["vvc_image_format"]["count"], 1);
            assert_eq!(rows[i]["vvc_ai_usage"]["source"], carrier(48));
            assert_eq!(rows[i]["vvc_ai_usage"]["count"], 3);
            assert_eq!(rows[i]["vvc_ai_usage"]["has_reserved"], false);
        } else {
            assert_eq!(
                rows[i]["vvc_text_descriptions"],
                json!({"count":0,"omitted":false})
            );
            assert_eq!(rows[i]["vvc_image_format"]["state"], "cancelled");
            assert_eq!(rows[i]["vvc_ai_usage"]["state"], "cancelled");
        }
    }
    let page = |cursor: &str| {
        report(&[
            "query",
            "text-descriptions",
            path,
            "--limit",
            "2",
            "--cursor",
            cursor,
        ])
    };
    let head = page("0");
    assert_eq!(head["data"]["next_cursor"], 2);
    let first = &head["data"]["rows"][0];
    assert_eq!(first["kind"], "update");
    assert_eq!(first["whole_picture"], true);
    assert_eq!(first["source"], carrier(2));
    assert_eq!(head["data"]["rows"][1]["kind"], "effective");
    let tail = page("2");
    assert_eq!(tail["data"]["next_cursor"], Value::Null);
    assert_eq!(tail["data"]["rows"][0]["picture"], 1);
    assert_eq!(tail["data"]["rows"][0]["state"], "cancelled");
    let inherited = &tail["data"]["rows"][1];
    assert_eq!(inherited["picture"], 2);
    assert_eq!(inherited["purpose"], 3);
    assert_eq!(inherited["text_id"], 91);
    assert_eq!(inherited["strings"], 1);
    assert_eq!(inherited["source"], carrier(2));
    assert_eq!(
        page("1")["data"]["rows"],
        json!([head["data"]["rows"][1], tail["data"]["rows"][0]])
    );
    assert_eq!(page("3")["data"]["rows"], json!([inherited]));
    let beyond = page(&usize::MAX.to_string());
    assert_eq!(beyond["data"]["rows"], json!([]));
    assert_eq!(beyond["data"]["next_cursor"], Value::Null);
    let record = inherited["record"].to_string();
    let by_record = report(&["query", "text-descriptions", path, "--record", &record]);
    assert_eq!(by_record["data"]["rows"], json!([inherited]));
    let request =
        json!({"id":"view","command":"query.text-descriptions","record":inherited["record"]});
    let plan = json!({"version":1,"queries":[request,{"id":"head","command":"query","entity":"text-descriptions","limit":2}]});
    let output = super::plan::from_stdin(&["run", path, "--plan", "-"], plan.to_string(), 0);
    let plan: Value = serde_json::from_str(&output).unwrap();
    let results = &plan["data"]["rows"];
    assert_eq!(results[0]["result"], by_record);
    assert_eq!(results[1]["result"], head);
    let output = super::plan::from_stdin(&["run", path, "--stdio"], format!("{request}\n"), 0);
    let response: Value = serde_json::from_str(&output).unwrap();
    assert_eq!(response["result"], by_record);
    // Cancelling in POC 1 instead must remove the later effective entry.
    write(607, 0xbe, &eob);
    let tail = page("2");
    assert_eq!(tail["data"]["rows"].as_array().unwrap().len(), 1);
    assert_eq!(tail["data"]["rows"][0]["picture"], 2);
    assert_eq!(tail["data"]["rows"][0]["state"], "cancelled");
}

#[test]
fn vvc_packed_regions_follow_the_output_picture_and_the_signalling_record() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("packed.vvc");
    let path = file.to_str().unwrap();
    let stream = include_bytes!("../../../../codec/vvc/tests/vtm-shutter-timing.vvc");
    // VTM 24.0, two rectangular regions with distinct resampling ratios.
    let start = [
        0, 0, 0, 1, 0, 0xb9, 226, 20, 0x50, 0x0d, 0x80, 0x3f, 0x80, 0x2f, 0xa5, 0x8a, 0, 1, 0xfd,
        0xf0, 0, 0x0f, 0, 3, 0xeb, 0xf0, 0, 0x40, 0x80,
    ];
    let cancel = [0, 0, 0, 1, 0, 0xbd, 226, 1, 0xc0, 0x80];
    let mut bytes = [
        &stream[..386],
        &start,
        &stream[386..515],
        &cancel,
        &stream[515..],
    ]
    .concat();
    std::fs::write(&file, &bytes).unwrap();
    let pending = report(&["query", "pictures", path]);
    let first = &pending["data"]["rows"][0];
    let source = json!({"unit_id":6,"record":6,"rbsp_byte":2});
    assert_eq!(first["vvc_packed_regions_update"], source);
    assert_eq!(first["vvc_packed_regions_carrier"], source);
    assert!(first.get("vvc_packed_regions").is_none());
    bytes.extend([0, 0, 0, 1, 0, 0xb1]);
    std::fs::write(&file, bytes).unwrap();
    let pictures = report(&["query", "pictures", path]);
    let displays = report(&["query", "displays", path]);
    for (i, p) in [0, 2, 1].into_iter().enumerate() {
        let display = &displays["data"]["rows"][i];
        assert_eq!(display["picture"], p);
        let view = &display["vvc_packed_regions"];
        assert_eq!(*view, pictures["data"]["rows"][p]["vvc_packed_regions"]);
        if p == 1 {
            assert_eq!(
                *view,
                json!({"state":"cancelled","source":{"unit_id":9,"record":9,"rbsp_byte":2}})
            );
        } else {
            assert_eq!(
                *view,
                json!({"state":"signalled","carrier_layer":0,"region_count":2,
                "persistent":true,"associated_layers":[0],"present_layers":[0],"source":source})
            );
        }
    }
}

#[test]
fn vvc_signed_content_reports_associations_in_decode_order_without_checking_signatures() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("signed.vvc");
    let path = file.to_str().unwrap();
    // VTM 24.0 reads DSCI / DSCS / DSCV on the three pictures. The last
    // two are reordered. The three signature octets include a start code
    // in the RBSP, so the EBSP cannot supply their length directly.
    let stream = include_bytes!("../../../../codec/vvc/tests/vtm-shutter-timing.vvc");
    let write = |method: u8, substream: u8| {
        let init = [
            0, 0, 0, 1, 0, 0xb9, 220, 8, 7, method, 0x42, 0xa0, b'x', b':', b'z', 0, 0x80,
        ];
        let sel = [0, 0, 0, 1, 0, 0xbd, 221, 2, 7, substream, 0x80];
        let verify = [
            0, 0, 0, 1, 0, 0xc6, 222, 9, 7, 0, 0, 3, 0, 2, 0, 0, 3, 1, 0xc0, 0x80,
        ];
        std::fs::write(
            &file,
            [&init[..], &stream[..515], &sel, &stream[515..], &verify].concat(),
        )
        .unwrap();
    };
    write(2, 0);
    let pictures = report(&["query", "pictures", path]);
    let page = |offset: &str| {
        report(&[
            "query",
            "signed-content",
            path,
            "--cursor",
            offset,
            "--limit",
            "1",
        ])
    };
    for (i, (kind, unit, nal)) in [
        ("initialization", 0, 0),
        ("selection", 9, 0),
        ("verification", 14, 2),
    ]
    .into_iter()
    .enumerate()
    {
        let result = page(&i.to_string());
        let data = &result["data"];
        let row = &data["rows"][0];
        let pic = &pictures["data"]["rows"][i];
        assert_eq!(pic["vvc_signed_content_updates"], 1);
        assert_eq!(row["picture"], i);
        assert_eq!(row["record"], pic["record"]);
        assert_eq!(row["view"], "both");
        assert_eq!(row["whole_picture"], true);
        assert_eq!(row["kind"], kind);
        assert_eq!(row["system_id"], 7);
        assert_eq!(row["association"], json!({"state":"declared","aus_ago":i}));
        assert_eq!(row["signature_checked"], false);
        assert_eq!(row["nal_index"], nal);
        assert_eq!(
            row["source"],
            json!({"unit_id":unit,"record":unit,"rbsp_byte":2})
        );
        assert!(!row.to_string().contains("x:z"));
        assert_eq!(data["next_cursor"], json!((i < 2).then_some(i + 1)));
    }
    assert_eq!(page("0")["data"]["rows"][0]["substreams"], 2);
    assert_eq!(page("2")["data"]["rows"][0]["signature_bytes"], 3);
    assert_eq!(page(&usize::MAX.to_string())["data"]["rows"], json!([]));

    // A reserved method cannot establish source history. A recognized
    // declaration with an out-of-range selector identifies its own NAL.
    write(255, 0);
    let reserved = report(&["query", "signed-content", path]);
    let rows = &reserved["data"]["rows"];
    assert_eq!(rows[0]["ignored_for"], "hash_method");
    assert_eq!(rows[0]["association"]["state"], "ignored");
    assert_eq!(rows[2]["association"]["state"], "unknown");
    write(2, 2);
    let issues = report(&["query", "issues", path]);
    let bad = &issues["data"]["rows"][0];
    assert_eq!(bad["code"], "VVC_ASSEMBLY_INVALID");
    assert_eq!(bad["record"], 9);
}

#[test]
fn vvc_processing_orders_page_by_picture_without_implying_a_selected_chain() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("processing.vvc");
    let path = file.to_str().unwrap();
    let stream = include_bytes!("../../../../codec/vvc/tests/vtm-shutter-timing.vvc");
    // The child CLLI (400, 200) is inside a PON. It is not an ordinary
    // picture property. These two syntax elements share a single carrier.
    let mut sei = [
        0, 0, 0, 1, 0, 0xb9, 213, 10, 7, 128, 3, 1, 38, 0, 129, 32, 1, 64, 214, 10, 0, 7, 0, 1,
        144, 4, 1, 144, 0, 200, 0x80,
    ];
    let write =
        |sei: &[u8]| std::fs::write(&file, [&stream[..386], sei, &stream[386..]].concat()).unwrap();
    write(&sei);
    let pictures = report(&["query", "pictures", path]);
    let pics = &pictures["data"]["rows"];
    assert_eq!(pics[0]["vvc_processing_updates"], 2);
    assert!(pics[1].get("vvc_processing_updates").is_none());
    let page = |n: &str| {
        report(&[
            "query",
            "processing-orders",
            path,
            "--limit",
            "1",
            "--cursor",
            n,
        ])
    };
    let head = page("0");
    assert_eq!(head["data"]["next_cursor"], 1);
    let first = &head["data"]["rows"][0];
    assert_eq!(first["view"], "both");
    assert_eq!(first["picture"], 0);
    assert_eq!(first["record"], pics[0]["record"]);
    assert_eq!(first["kind"], "order");
    assert_eq!(first["po_id"], 7);
    assert_eq!(first["ignored"], false);
    assert_eq!(first["whole_picture"], true);
    assert_eq!(
        first["source"],
        json!({"unit_id":6,"record":6,"rbsp_byte":2})
    );
    let tail = page("1");
    assert_eq!(tail["data"]["next_cursor"], Value::Null);
    let second = &tail["data"]["rows"][0];
    assert_eq!(second["kind"], "nesting");
    assert_eq!(second["source"]["rbsp_byte"], 14);
    assert!(second.get("po_id").is_none());
    assert_eq!(page(&usize::MAX.to_string())["data"]["rows"], json!([]));
    let request =
        json!({"id":"spo","command":"query.processing-orders","record":pics[0]["record"]});
    let output = super::plan::from_stdin(&["run", path, "--stdio"], format!("{request}\n"), 0);
    let response: Value = serde_json::from_str(&output).unwrap();
    assert_eq!(response["result"]["data"]["rows"], json!([first, second]));
    // VTM 24 writes a different payload-type width. Retain the source,
    // but do not invent a valid order ID from the unreadable declaration.
    sei[8..18].copy_from_slice(&[7, 128, 3, 0, 147, 0, 64, 72, 0, 80]);
    write(&sei);
    let old = page("0");
    let invalid = &old["data"]["rows"][0];
    assert_eq!(invalid["kind"], "invalid_order");
    assert!(invalid.get("po_id").is_none());
    assert_eq!(invalid["source"], first["source"]);
}

#[path = "../../../../codec/vvc/tests/support/neural.rs"]
mod neural_fixture;

// Keep the VTM slices and decoded picture hashes. Change only the filter
// declarations on POC 0, 2 and 1 and append an explicit end of bitstream.
fn timing_with_sei(prefix: &[u8], suffixes: [&[u8]; 3], replacement: &[u8]) -> Vec<u8> {
    let stream = include_bytes!("../../../../codec/vvc/tests/vtm-shutter-timing.vvc");
    let mut wire = Vec::new();
    let mut cursor = 0;
    for (at, kind, msg) in [
        (341, 0xb9, prefix),
        (457, 0xc1, suffixes[0]),
        (549, 0xc5, suffixes[1]),
        (607, 0xbe, replacement),
        (627, 0xc6, suffixes[2]),
    ] {
        wire.extend_from_slice(&stream[cursor..at]);
        if !msg.is_empty() {
            wire.extend_from_slice(&[0, 0, 0, 1, 0, kind]);
            wire.extend_from_slice(msg);
            wire.push(0x80);
        }
        cursor = at;
    }
    wire.extend_from_slice(&stream[cursor..]);
    wire.extend_from_slice(&[0, 0, 0, 1, 0, 0xb1]);
    wire
}

#[test]
fn vvc_neural_filters_page_original_sources_and_follow_display_order() {
    use neural_fixture::{ACTIVE, BASE};
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("filters.vvc");
    let path = file.to_str().unwrap();
    let write = |last: &[u8]| {
        std::fs::write(&file, timing_with_sei(BASE, [ACTIVE, &[], last], &[])).unwrap()
    };
    write(&[]);
    let query = ["query", "neural-filters", path];
    let all = report(&query);
    let rows = all["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 5);
    assert_eq!(rows[0]["kind"], "characteristics");
    assert_eq!(rows[0]["id"], 7);
    assert_eq!(rows[1]["kind"], "activation");
    assert_eq!(rows[1]["before_first_vcl"], false);
    assert_eq!(rows[1]["target_known"], true);
    assert_eq!(rows[1]["view"], "both");
    assert_eq!(
        rows[1]["source"],
        json!({"unit_id":8,"record":8,"rbsp_byte":2})
    );
    assert_eq!(
        rows[0]["source"],
        json!({"unit_id":4,"record":4,"rbsp_byte":2})
    );
    assert!(!all.to_string().contains("example"));
    for (picture, row) in rows[2..].iter().enumerate() {
        assert_eq!(row["picture"], picture);
        assert_eq!(row["state"], "activated");
        assert_eq!(row["source"], rows[1]["source"]);
        assert_eq!(row["base_source"], rows[0]["source"]);
        assert!(row["update_source"].is_null());
    }
    let page = report(&[&query[..], &["--limit", "1", "--cursor", "3"]].concat());
    assert_eq!(page["data"]["rows"], json!([rows[3]]));
    assert_eq!(page["data"]["next_cursor"], 4);
    let request = json!({"id":"nn","command":"query.neural-filters","record":rows[3]["record"]});
    let out = super::plan::from_stdin(&["run", path, "--stdio"], format!("{request}\n"), 0);
    let response: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(response["result"]["data"]["rows"], json!([rows[3]]));
    write(&[211, 1, 0x11]);
    let cancelled = report(&query);
    let rows = &cancelled["data"]["rows"];
    assert_eq!(rows[3]["kind"], "cancel");
    assert_eq!(rows[4]["state"], "cancelled");
    assert_eq!(rows[4]["source"], rows[3]["source"]);
    assert_eq!(rows[4]["picture"], 2);
    assert_eq!(rows[4]["source"]["record"], 13);
    let releases = report(&["query", "displays", path]);
    let views = &releases["data"]["rows"];
    assert_eq!(views[1]["picture"], 2);
    assert_eq!(
        views[1]["vvc_neural_filters"],
        json!({"count":1,"omitted":false})
    );
    assert_eq!(views[2]["picture"], 1);
    assert!(views[2].get("vvc_neural_filters").is_none());
}

#[test]
fn vvc_neural_expired_filter_attributes_the_original_or_queued_activation() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("superseded.vvc");
    let path = file.to_str().unwrap();
    let mut update = neural_fixture::BASE.to_vec();
    update[4] &= !1; // nnpfc_base_flag
    let pair = [neural_fixture::BASE, &update].concat();
    let target = &[211, 3, 0x10, 0x85, 0x10][..];
    for (signals, record) in [
        ([target, &[][..], &[][..]], 8),
        ([&[][..], target, &[][..]], 10),
    ] {
        std::fs::write(&file, timing_with_sei(&pair, signals, &update)).unwrap();
        let issues = report(&["query", "issues", path]);
        let rows = issues["data"]["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["code"], "VVC_ASSEMBLY_INVALID");
        assert_eq!(rows[0]["record"], record);
        let report = report(&["query", "neural-filters", path]);
        let rows = report["data"]["rows"].as_array().unwrap();
        assert_eq!(rows[1]["source"]["rbsp_byte"], 61);
        assert_eq!(rows[2]["source"]["record"], record);
        assert!(rows.iter().all(|r| r["kind"] != "effective"));
    }
}

#[test]
fn vvc_picture_hashes_check_component_counts_without_decoding() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("declarations.vvc");
    let path = file.to_str().unwrap();
    // Keep VTM's three MD5s. The first picture also carries a monochrome
    // CRC on a colour SPS and a reserved method. Neither hides the MD5.
    let extra = [132, 4, 1, 0xff, 0x12, 0x34, 132, 2, 255, 0x80];
    std::fs::write(
        &file,
        timing_with_sei(&[129, 1, 0xc0], [&extra, &[], &[]], &[129, 1, 0x40]),
    )
    .unwrap();
    let query = ["query", "picture-hashes", path];
    let all = report(&query);
    let rows = all["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 5);
    for (i, method, check, single, offset) in [
        (0, "crc", "mismatch", true, 2),
        (1, "reserved", "ignored_reserved_method", true, 8),
        (2, "md5", "matches", false, 2),
    ] {
        let r = &rows[i];
        assert_eq!(r["view"], "both");
        assert_eq!(r["record"], 7);
        assert_eq!(r["method"], method);
        assert_eq!(r["single_component"], single);
        assert_eq!(r["component_check"], check);
        assert_eq!(r["scope"], "picture");
        assert_eq!(r["subpicture_ids"], json!([]));
        assert_eq!(r["pixels_checked"], false);
        assert_eq!(r["rbsp_byte"], offset);
        assert_eq!(r["source"]["rbsp_byte"], offset);
    }
    assert_eq!(rows[1]["reserved_method"], 255);
    let page = report(&[&query[..], &["--limit", "2", "--cursor", "2"]].concat());
    assert_eq!(page["data"]["rows"], json!(rows[2..4]));
    assert_eq!(page["data"]["next_cursor"], 4);
    let request = json!({"id":"hash","command":"query.picture-hashes","record":7});
    let out = super::plan::from_stdin(&["run", path, "--stdio"], format!("{request}\n"), 0);
    let rpc: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(rpc["result"]["data"]["rows"], json!(rows[..3]));

    // A local zero cannot retract a prior assertion in the same CLVS.
    let pictures = report(&["query", "pictures", path]);
    let p = &pictures["data"]["rows"];
    assert_eq!(p[0]["vvc_picture_hash_declarations"], 3);
    for (i, flag, source) in [
        (0, json!(true), json!(4)),
        (1, Value::Null, Value::Null),
        (2, json!(false), json!(12)),
    ] {
        let claim = &p[i]["vvc_parameter_sets_inclusion"];
        assert_eq!(claim, &p[i]["vvc_selected_parameter_sets_inclusion"]);
        assert_eq!(claim["self_contained_signalled"], true);
        assert_eq!(claim["psii_self_contained_clvs_flag"], flag);
        assert_eq!(claim["source"]["record"], source);
    }
    let displays = report(&["query", "displays", path]);
    for (i, picture) in [0, 2, 1].into_iter().enumerate() {
        let displayed = &displays["data"]["rows"][i];
        assert_eq!(displayed["picture"], picture);
        assert_eq!(
            displayed["vvc_parameter_sets_inclusion"],
            p[picture]["vvc_parameter_sets_inclusion"]
        );
    }
}

#[test]
fn vvc_picture_hashes_keep_signalled_subpicture_ids_and_the_original_carrier() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("scope.vvc");
    let path = file.to_str().unwrap();
    let eob = [0, 0, 0, 1, 0, 0xb1];
    let clip = include_bytes!("../../../../codec/vvc/tests/vtm-subpic-id31.vvc");
    // Even when the nesting names both subpictures, this is no CLVS assertion.
    let partial = [0, 0, 0, 1, 0, 0xb9, 133, 5, 0x54, 0xb6, 129, 1, 0xc0, 0x80];
    let suffix = [
        0, 0, 0, 1, 0, 0xc1, 133, 8, 0x5a, 0xe0, 132, 4, 1, 0xff, 0x12, 0x34, 133, 12, 0x54, 0xb6,
        132, 8, 1, 0x7f, 1, 2, 3, 4, 5, 6, 0x80,
    ];
    std::fs::write(
        &file,
        [
            &clip[..135],
            &partial,
            &clip[135..1830],
            &suffix,
            &clip[1830..],
            &eob,
        ]
        .concat(),
    )
    .unwrap();
    let pictures = report(&["query", "pictures", path]);
    let psii = &pictures["data"]["rows"][0]["vvc_parameter_sets_inclusion"];
    assert_eq!(psii["self_contained_signalled"], false);
    assert!(psii["psii_self_contained_clvs_flag"].is_null());
    assert_eq!(
        psii["source"],
        json!({"unit_id":2,"record":2,"rbsp_byte":6})
    );
    let hashes = report(&["query", "picture-hashes", path]);
    let rows = &hashes["data"]["rows"];
    for (i, ids, offset, check) in [
        (1, json!([3]), 6, "mismatch"),
        (2, json!([3, 1]), 16, "matches"),
    ] {
        assert_eq!(rows[i]["scope"], "subpictures");
        assert_eq!(rows[i]["subpicture_ids"], ids);
        assert_eq!(rows[i]["rbsp_byte"], offset);
        assert_eq!(rows[i]["component_check"], check);
    }

    // OLS 1 keeps layer 3. Its direct hash moves into NAL 8, previously
    // occupied by a layer 0 wrapper which applied to both layers.
    let ols = include_bytes!("../../../../codec/vvc/tests/vtm-ols.vvc");
    let nested = [
        0, 0, 0, 1, 0, 0xc1, 133, 8, 0x75, 0xc0, 132, 4, 1, 0xff, 0x12, 0x34, 0x80,
    ];
    std::fs::write(&file, [&ols[..330], &nested, &ols[330..], &eob].concat()).unwrap();
    let query = |entity| {
        report(&[
            "query",
            entity,
            path,
            "--vvc-operating-point",
            "1:0",
            "--record",
            "14",
        ])
    };
    let output = query("pictures");
    assert_eq!(
        output["data"]["rows"][0]["vvc_picture_hash_declarations"],
        2
    );
    assert_eq!(
        output["data"]["rows"][0]["vvc_selected_picture_hash_declarations"],
        1
    );
    let output = query("picture-hashes");
    let rows = output["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["scope"], "only_subpicture");
    assert_eq!(rows[0]["spatial"], 3);
    assert_eq!(rows[0]["source"]["record"], 8);
    assert_eq!(rows[1]["source"]["record"], 15);
    assert_eq!(rows[2]["source"], rows[1]["source"]);
    for (r, (view, nal)) in rows
        .iter()
        .zip([("physical", 8), ("physical", 15), ("selected", 8)])
    {
        assert_eq!(r["view"], view);
        assert_eq!(r["nal_index"], nal);
    }
}

#[test]
fn vvc_inclusion_uses_each_layer_and_maps_surviving_local_indices_to_physical_units() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("inclusion.vvc");
    let clip = include_bytes!("../../../../codec/vvc/tests/vtm-grouped.vvc");
    // One discardable NAL before the base-layer assertion shifts both indices.
    let base = [0, 0, 0, 1, 64, 185, 0, 0, 0, 1, 0, 185, 129, 1, 0xc0, 128];
    let upper = [0, 0, 0, 1, 1, 185, 129, 1, 0x40, 128];
    std::fs::write(
        &file,
        [
            &clip[..196],
            &base,
            &clip[196..482],
            &upper,
            &clip[482..],
            &[0, 0, 0, 1, 0, 0xb1],
        ]
        .concat(),
    )
    .unwrap();
    let pictures = report(&["query", "pictures", file.to_str().unwrap()]);
    for (layer, nal) in [(0, 7), (1, 13)] {
        let row = &pictures["data"]["rows"][layer];
        let raw = &row["vvc_parameter_sets_inclusion"];
        let selected = &row["vvc_selected_parameter_sets_inclusion"];
        assert_eq!(row["spatial"], layer);
        assert_eq!(raw["nal_index"], nal);
        assert_eq!(selected["nal_index"], nal - 1);
        assert_eq!(selected["self_contained_signalled"], layer == 0);
        assert_eq!(selected["source"], raw["source"]);
        assert_eq!(raw["source"]["record"], nal);
    }
}

#[test]
fn vvc_face_video_separates_the_decoding_predictor_from_released_sources() {
    // The decoding order is POC 0, 2, 1. The predicted point uses the
    // dimensions of the first base, but the middle POC supplies the
    // translator and the base actually in force on display.
    const BASE: &[u8] = b"\xdf\x04\x11\xe5\xb0\xaa";
    const PREDICTED: &[u8] = b"\xdf\x03\x11\x19\x74";
    const FUSION: &[u8] = b"\xdf\x03\x11\x56\xd0";
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("face.vvc");
    let path = file.to_str().unwrap();
    let write = |messages| std::fs::write(&file, timing_with_sei(&[], messages, &[])).unwrap();
    let query = ["query", "face-video", path];
    write([BASE, PREDICTED, BASE]);
    let all = report(&query);
    let rows = all["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 6);
    assert_eq!(rows[2]["prediction"], "keypoints");
    assert_eq!(
        rows[2]["decoding_base"],
        json!({"aus_ago":1,"nal_index":7,"rbsp_byte":2})
    );
    assert_eq!(rows[3]["kind"], "effective");
    assert_eq!(rows[3]["role"], "driving");
    assert_eq!(rows[3]["source"], rows[2]["source"]);
    assert_eq!(rows[3]["base_source"], rows[4]["source"]);
    assert_eq!(
        rows[3]["translator_source"],
        json!({"record":13,"unit_id":13,"rbsp_byte":2})
    );
    let page = report(&[&query[..], &["--limit", "1", "--cursor", "3"]].concat());
    assert_eq!(page["data"]["rows"], json!([rows[3]]));
    assert_eq!(page["data"]["next_cursor"], 4);
    let request = json!({"id":"face","command":"query.face-video","record":9});
    let out = super::plan::from_stdin(&["run", path, "--stdio"], format!("{request}\n"), 0);
    let response: Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        response["result"]["data"]["rows"],
        json!([rows[2], rows[3]])
    );
    let displayed = report(&["query", "displays", path]);
    let last = &displayed["data"]["rows"][2];
    assert_eq!(last["picture"], 1);
    assert_eq!(last["vvc_face_video"], json!({"count":1,"omitted":false}));

    // Exact repetitions retain both physical positions and one release.
    let repeated = [BASE, BASE].concat();
    write([&repeated, PREDICTED, FUSION]);
    let all = report(&query);
    let rows = all["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 7);
    assert_eq!(rows[1]["source"]["rbsp_byte"], 8);
    assert_eq!(rows[3]["decoding_base"]["rbsp_byte"], 8);
    assert_eq!(rows[4]["translator_source"], rows[1]["source"]);
    assert_eq!(rows[4]["fusion_source"], rows[5]["source"]);

    // With no base at POC 0, the first released update is a driving
    // picture. The issue belongs to that suffix, even at end of stream.
    write([&[], BASE, b"\xdf\x03\x11\x16\xd0"]);
    let issues = report(&["query", "issues", path]);
    assert_eq!(issues["data"]["rows"][0]["code"], "VVC_ASSEMBLY_INVALID");
    assert_eq!(issues["data"]["rows"][0]["record"], 12);
}

#[test]
fn vvc_face_video_enhancement_points_to_its_base_without_exporting_network_uris() {
    // GFV and GEFV from VTM 24.0, placed in one suffix to distinguish
    // the two RBSP positions while retaining a single physical record.
    let uri = &b"tag:example.org,2026:test\0urn:example:parameters\0"[..];
    let payload = [
        &b"\xdf\x39\x11\xd0"[..],
        uri,
        b"\x26\x94\x72\x2a\x17\x70",
        b"\xe0\x38\x20\x8e\x80",
        uri,
        b"\xae\x86\xd3\x58",
    ]
    .concat();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("enhanced.vvc");
    std::fs::write(&file, timing_with_sei(&[], [&payload, &[], &[]], &[])).unwrap();
    let value = report(&["query", "face-video", file.to_str().unwrap()]);
    let rows = value["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[0]["gfv_id"], 7);
    assert_eq!(rows[1]["kind"], "gefv");
    assert_eq!(rows[1]["gefv_id"], 3);
    assert_eq!(rows[1]["pupil_max"], 1);
    assert_eq!(
        rows[1]["association"],
        json!({"state":"associated","nal_index":7,"rbsp_byte":2})
    );
    assert_eq!(rows[1]["network"], json!({"mode":"uri"}));
    assert_eq!(
        rows[1]["source"],
        json!({"unit_id":7,"record":7,"rbsp_byte":61})
    );
    assert_eq!(rows[2]["source"], rows[0]["source"]);
    assert!(!value.to_string().contains("example"));
}
