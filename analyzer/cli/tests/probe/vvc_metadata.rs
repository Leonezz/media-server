use super::*;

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
