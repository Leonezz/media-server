use super::*;

#[test]
fn durations_resolve_one_real_default_before_selection_and_pagination() {
    // This recording stores the moov last. Append one mvex and two equal
    // tfhd defaults, without changing any pre-existing chunk offsets.
    let mut bytes = include_bytes!("../../../decode/tests/audio.mp4").to_vec();
    let moov = bytes.windows(4).position(|w| w == b"moov").unwrap() - 4;
    let size = u32::from_be_bytes(bytes[moov..moov + 4].try_into().unwrap());
    assert_eq!(moov + size as usize, bytes.len());
    let mut append_box = |kind: &[u8; 4], words: &[u32]| {
        bytes.extend((8 + words.len() as u32 * 4).to_be_bytes());
        bytes.extend(kind);
        for word in words {
            bytes.extend(word.to_be_bytes());
        }
    };
    append_box(
        b"mvex",
        &[32, u32::from_be_bytes(*b"trex"), 0, 1, 1, 1024, 4, 0],
    );
    bytes[moov..moov + 4].copy_from_slice(&(size + 40).to_be_bytes());
    for sequence in 1_u32..=2 {
        // Three boxes in traf, default-base-is-moof and a two-sample trun.
        let mut words = |words: &[u32]| {
            for word in words {
                bytes.extend(word.to_be_bytes());
            }
        };
        words(&[
            96,
            u32::from_be_bytes(*b"moof"),
            16,
            u32::from_be_bytes(*b"mfhd"),
            0,
            sequence,
        ]);
        words(&[
            72,
            u32::from_be_bytes(*b"traf"),
            28,
            u32::from_be_bytes(*b"tfhd"),
            0x02001a,
            1,
            1,
            1024,
            4,
        ]);
        words(&[
            16,
            u32::from_be_bytes(*b"tfdt"),
            0,
            19_584 + 2_048 * (sequence - 1),
        ]);
        words(&[20, u32::from_be_bytes(*b"trun"), 1, 2, 104]);
        words(&[16, u32::from_be_bytes(*b"mdat"), 0x21100460, 0x21100460]);
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fragments.mp4");
    std::fs::write(&path, bytes).unwrap();
    let file = path.to_str().unwrap();
    let all = report(&["query", "durations", file]);
    let rows = all["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 4);
    assert_eq!(rows[0]["source"]["kind"], "tfhd");
    assert_eq!(rows[0]["ticks"], 1024);
    assert_eq!(rows[0]["timescale"], 48_000);
    assert_eq!(rows[0]["source"], rows[1]["source"]);
    assert_ne!(rows[0]["source"], rows[2]["source"]);
    let frame = rows[0]["frame"].as_u64().unwrap().to_string();
    let moof = rows[0]["moof"].as_u64().unwrap().to_string();
    let second = report(&[
        "query",
        "durations",
        file,
        "--same-source-as",
        &frame,
        "--cursor",
        "1",
        "--limit",
        "1",
    ]);
    assert_eq!(second["data"]["rows"], json!([rows[1]]));
    assert!(second["data"]["next_cursor"].is_null());
    let one = report(&["query", "durations", file, "--record", &frame]);
    assert_eq!(one["data"]["rows"], json!([rows[0]]));
    let fragment = report(&["query", "durations", file, "--moof", &moof]);
    assert_eq!(fragment["data"]["rows"], json!(&rows[..2]));
    let request = json!({"version":1,"queries":[
        {"id":"related","command":"query.durations","same_source_as":rows[0]["frame"],"moof":rows[0]["moof"]}
    ]});
    let plan: Value = serde_json::from_str(&plan::from_stdin(
        &["run", file, "--plan", "-"],
        request.to_string(),
        0,
    ))
    .unwrap();
    assert_eq!(plan["data"]["rows"][0]["result"]["data"], fragment["data"]);
    // The original flat recording remains outside the fragment layout.
    probe(&["query", "durations", file, "--same-source-as", "0"], 4);
    probe(&["query", "durations", file, "--moof", "0"], 2);
    probe(&["query", "durations", "--demo"], 4);
    probe(&["query", "timing", "--demo", "--same-source-as", "0"], 2);
}

#[test]
fn mp4_framing_can_reverse_the_exact_sample_description() {
    let file = "../decode/tests/nclx-hevc.mp4";
    let first = report(&["query", "framing", file, "--limit", "1"]);
    let row = &first["data"]["rows"][0];
    let origin = &row["framing"]["binding"]["value"]["state"]["origin"];
    let description = &row["framing"]["description"];
    assert_eq!(origin["kind"], "description");
    assert_eq!(origin["id"], description["id"]);
    let id = &description["id"];
    assert_eq!(id["track"], row["track"]);
    assert_eq!(id["entry"], 1);
    assert!(
        description["media"]["end"].as_u64().unwrap()
            > description["media"]["start"].as_u64().unwrap()
    );
    let key = format!("{},{},{}", id["packet"], id["track"], id["entry"]);
    let record = row["record"].as_u64().unwrap().to_string();
    let users = report(&[
        "query",
        "framing",
        file,
        "--description",
        &key,
        "--record",
        &record,
    ]);
    assert_eq!(users["data"]["rows"], json!([row]));
    probe(&["query", "framing", file, "--description", "0,0,0"], 2);
    probe(&["query", "framing", file, "--description", "0,0,999"], 2);
    probe(
        &[
            "query",
            "framing",
            file,
            "--description",
            &key,
            "--declared-by",
            "0",
        ],
        2,
    );
    probe(&["query", "records", file, "--description", &key], 2);
}

#[test]
fn framing_users_page_by_actual_declaration_before_filtering_and_projection() {
    let all = report(&["query", "framing", "--demo", "--declared-by", "1"]);
    let rows = all["data"]["rows"].as_array().unwrap();
    assert!(rows.len() >= 2);
    assert!(
        rows.iter()
            .all(|row| row["framing"]["binding"]["value"]["state"]["origin"]["record"] == 1)
    );
    let declaration = report(&["query", "framing", "--demo", "--record", "1"]);
    let declaration = &declaration["data"]["rows"][0]["framing"];
    assert_eq!(declaration["change"]["decision"], "declared");
    assert_eq!(declaration["users"], rows.len());
    let second = report(&[
        "query",
        "framing",
        "--demo",
        "--declared-by",
        "1",
        "--cursor",
        "1",
        "--limit",
        "1",
    ]);
    assert_eq!(second["data"]["rows"][0], rows[1]);
    let selected = report(&[
        "query",
        "framing",
        "--demo",
        "--declared-by",
        "1",
        "--record",
        "11",
    ]);
    assert_eq!(selected["data"]["rows"].as_array().unwrap().len(), 1);
    assert_eq!(selected["data"]["rows"][0]["record"], 11);
    probe(&["query", "framing", "--demo", "--declared-by", "11"], 2);
    probe(&["query", "records", "--demo", "--declared-by", "1"], 2);
    probe(&["query", "framing", VP9], 4);
}

#[test]
fn units_report_only_the_source_bytes_of_a_split_ogg_packet() {
    // OpusHead, OpusTags, then one 258-byte packet split 255 + 3.
    // Fixed page checksums include the zero padding below.
    let mut bytes = b"OggS\0\x02\0\0\0\0\0\0\0\0\x01\0\0\0\0\0\0\0\x02b\x85\x5c\x01\x13OpusHead\x01\x028\x01\x80\xbb\0\0\0\0\0".to_vec();
    bytes.extend(b"OggS\0\0\0\0\0\0\0\0\0\0\x01\0\0\0\x01\0\0\0\xd1\xb67D\x01\x11OpusTags\x01\0\0\0v\0\0\0\0");
    bytes.extend(b"OggS\0\0\xff\xff\xff\xff\xff\xff\xff\xff\x01\0\0\0\x02\0\0\0\xff\xfd\xbe\x9f\x01\xff\xf8\xff\xfe");
    bytes.resize(375, 0);
    bytes.extend(b"OggS\0\x05\xc0\x03\0\0\0\0\0\0\x01\0\0\0\x03\0\0\0DA\xa9\x9c\x01\x03\0\0\0");
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("split.ogg");
    std::fs::write(&path, bytes).unwrap();
    let units = report(&["query", "units", path.to_str().unwrap()]);
    let rows = &units["data"]["rows"];
    assert_eq!(rows[0]["range"], json!(28..47));
    assert!(rows[2]["range"].is_null());
    assert_eq!(rows[2]["source_ranges"], json!([120..375, 403..406]));
}

#[test]
fn info_exposes_opaque_ogg_packets_and_their_logical_stream() {
    // One logical stream, one page (BOS and EOS), one Vorbis signature.
    let raw = [
        b"OggS\0\x06".as_slice(),
        &[0; 8],
        &37u32.to_le_bytes(),
        &[0; 4],
        b"\xc4\xf7\x78\x8c\x01\x07\x01vorbis",
    ]
    .concat();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("capture");
    std::fs::write(&path, raw).unwrap();
    let info = report(&["info", path.to_str().unwrap(), "--verbose"]);
    assert_eq!(info["data"]["summary"]["format"], "Ogg");
    let row = &info["data"]["tracks"][0];
    assert_eq!(row["records"], 1);
    assert_eq!(row["ogg"]["serial"], 37);
    assert_eq!(row["ogg"]["link"], 0);
    assert_eq!(row["ogg"]["codec"], "Vorbis");
    assert_eq!(row["ogg"]["bos_page"], 0);
    assert_eq!(row["ogg"]["eos_page"], 0);
    assert_eq!(row["capabilities"]["indexed"], true);
    assert_eq!(row["capabilities"]["preview_compatible"], false);
}

#[test]
fn info_exposes_matroska_track_identity_without_a_codec_provider() {
    // A single UTF-8 subtitle in a Block carried by track number 7, UID 42.
    let bytes = [
        b"\x1a\x45\xdf\xa3\x8b\x42\x82\x88matroska\x18\x53\x80\x67\xff".as_slice(),
        b"\x16\x54\xae\x6b\x99\xae\x97\xd7\x81\x07\x73\xc5\x81\x2a\x83\x81\x11\x86\x8bS_TEXT/UTF8",
        b"\x1f\x43\xb6\x75\xff\xe7\x81\0\xa3\x86\x87\0\0\x80Hi",
    ]
    .concat();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("captured");
    std::fs::write(&path, bytes).unwrap();
    let info = report(&["info", path.to_str().unwrap(), "--verbose"]);
    assert_eq!(info["data"]["summary"]["format"], "Matroska");
    let row = &info["data"]["tracks"][0];
    assert_eq!(row["records"], 1);
    assert_eq!(row["source_track_id"], 7);
    assert_eq!(row["matroska"]["uid"], 42);
    assert_eq!(row["matroska"]["codec_id"], "S_TEXT/UTF8");
    assert_eq!(row["matroska"]["track_entry_packet"], 3);
    assert_eq!(row["capabilities"]["indexed"], true);
    assert_eq!(row["capabilities"]["preview_compatible"], false);
    assert_eq!(row["capabilities"]["reason"]["kind"], "no_preview_decoder");
}

#[test]
fn discovery_checks_the_parameter_sets_used_by_each_avc_slice() {
    // Header prefixes from the H.264 FM2_SVA_C and SVA_Base_B streams.
    // Deliberately enable CABAC in the first PPS. FMO alone is valid,
    // but CABAC with FMO is outside the supported profiles.
    let grouped = [
        0, 0, 0, 1, 0x67, 0x42, 0xa0, 0x15, 0xa4, 0xd1, 0x0c, 0x16, 0x26, 0x20, 0, 0, 0, 1, 0x68,
        0xe7, 0x0c, 0x85, 0x45, 0x94, 0xa3, 0x88, 0, 0, 0, 1, 0x65, 0x88, 0x83, 0x06, 0x62, 0x0e,
        0x22,
    ];
    let simple = [
        0, 0, 0, 1, 0x67, 0x42, 0xe0, 0x15, 0x95, 0x98, 0x2c, 0x4e, 0x40, 0, 0, 0, 1, 0x68, 0xce,
        0x38, 0x80, 0, 0, 0, 1, 0x65, 0x88, 0x80, 0x41, 0x98, 0xd2, 0x2f,
    ];
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("switch.264");
    std::fs::write(&input, [grouped.as_slice(), simple.as_slice()].concat()).unwrap();
    let file = input.to_str().unwrap();
    let first = report(&["capabilities", file, "--record", "2"]);
    let second = report(&["capabilities", file, "--record", "5"]);
    for field in ["decode", "deep_syntax"] {
        if cfg!(feature = "deep-analysis") {
            assert_eq!(first["data"]["tracks"][0][field], "available");
            assert_eq!(first["data"]["record"][field], "unsupported_configuration");
            assert_eq!(second["data"]["record"][field], "available");
        } else {
            assert_eq!(first["data"]["record"][field], "not_built");
            assert_eq!(second["data"]["record"][field], "not_built");
        }
    }
    #[cfg(feature = "deep-analysis")]
    {
        let session = analyzer_inputs::Inputs::open_file(file).unwrap();
        let mut cursor = analyzer_decode::playback().video();
        assert!(!cursor.supports_thumbnail(&session, analyzer_core::FrameId(2)));
        assert!(cursor.supports_thumbnail(&session, analyzer_core::FrameId(5)));
        let doctor = report(&["doctor", file, "--decode", "--record", "2"]);
        let decode = &doctor["coverage"]["decode"];
        assert_eq!(decode["unavailable"], 1);
        assert_eq!(decode["failed"], 0);
        assert_eq!(
            decode["exceptions"][0]["reason"],
            "unsupported_configuration"
        );
    }
}

#[test]
fn hevc_discovery_uses_the_selected_vps_even_on_a_mixed_track() {
    let base = include_bytes!("../../../decode/tests/pq-hevc.h265").as_slice();
    let mut external = base.to_vec();
    assert_eq!(&external[..7], &[0, 0, 0, 1, 0x40, 1, 0x0c]);
    external[6] &= !8; // vps_base_layer_internal_flag
    let dir = tempfile::tempdir().unwrap();
    let input = dir.path().join("switch.h265");
    let file = input.to_str().unwrap();
    for (a, b, valid, unsupported) in [
        (base, external.as_slice(), "3", "7"),
        (external.as_slice(), base, "7", "3"),
    ] {
        std::fs::write(&input, [a, b].concat()).unwrap();
        let info = report(&["info", file, "--verbose"]);
        assert_eq!(
            info["data"]["tracks"][0]["capabilities"]["preview_compatible"],
            false
        );
        let active = report(&["capabilities", file, "--record", valid]);
        let missing = report(&["capabilities", file, "--record", unsupported]);
        if cfg!(feature = "deep-analysis") {
            assert_eq!(
                active["data"]["tracks"][0]["decode"],
                "unsupported_configuration"
            );
            assert_eq!(active["data"]["record"]["decode"], "available");
            assert_eq!(
                missing["data"]["record"]["decode"],
                "unsupported_configuration"
            );
            let doctor = report(&["doctor", file, "--decode", "--record", valid]);
            assert_eq!(doctor["coverage"]["decode"]["checked"], 1);
            assert_eq!(doctor["coverage"]["decode"]["failed"], 0);
            report(&["video", "frame", file, "--record", valid]);
        } else {
            assert_eq!(active["data"]["record"]["decode"], "not_built");
            assert_eq!(missing["data"]["record"]["decode"], "not_built");
        }
    }
}

#[test]
fn discovery_matches_the_installed_registries_and_source_inventory() {
    let build = report(&["capabilities"]);
    let data = &build["data"];
    let readers = analyzer_inputs::detect::readers()
        .formats()
        .map(|f| json!(f.id))
        .collect::<Vec<_>>();
    let protocols = analyzer_live::available_protocols()
        .map(|p| json!(p.id))
        .collect::<Vec<_>>();
    for (name, expected) in [("readers", readers), ("protocols", protocols)] {
        assert_eq!(
            data[name]
                .as_array()
                .unwrap()
                .iter()
                .map(|c| c["id"].clone())
                .collect::<Vec<_>>(),
            expected
        );
    }
    for entry in data["protocols"].as_array().unwrap() {
        assert_eq!(entry["cert_sha256"], entry["id"] == "moq");
    }
    let installed: Vec<_> = analyzer_inputs::codecs::available().collect();
    let entries = data["codecs"].as_array().unwrap();
    assert_eq!(entries.len(), installed.len());
    for (entry, (kind, codec)) in entries.iter().zip(installed) {
        let id = codec.id().unwrap();
        assert_eq!(entry["id"], id.0.as_str().to_ascii_lowercase());
        assert_eq!(entry["kind"], json!(kind));
        #[cfg(feature = "deep-analysis")]
        {
            // New readers do not have to implement a decoder or unit inspector.
            let playback = analyzer_decode::playback();
            let inspector = match kind {
                analyzer_core::TrackKind::Video => playback
                    .video_provider(id)
                    .map(|p| p.inspect_unit.is_some()),
                analyzer_core::TrackKind::Audio => playback
                    .audio_provider(id)
                    .map(|p| p.inspect_unit.is_some()),
                _ => None,
            };
            assert_eq!(
                entry["decode"],
                if inspector.is_some() {
                    "available"
                } else {
                    "not_implemented"
                }
            );
            assert_eq!(
                entry["deep_syntax"],
                if inspector == Some(true) {
                    "available"
                } else {
                    "not_implemented"
                }
            );
        }
        #[cfg(not(feature = "deep-analysis"))]
        {
            assert_eq!(entry["decode"], "not_built");
            assert_eq!(entry["deep_syntax"], "not_built");
        }
    }
    assert_eq!(
        data["local_manifests"],
        json!(analyzer_live::capture::recording_manifest_extensions().collect::<Vec<_>>())
    );
    let av1 = report(&["capabilities", "--codec", "AV1"]);
    assert_eq!(av1["data"]["codecs"][0]["views"][0]["key"], "av1-pictures");
    let file = report(&["capabilities", TRAIN, "--record", "453"]);
    assert_eq!(file["data"]["tracks"].as_array().unwrap().len(), 1);
    assert_eq!(file["data"]["tracks"][0]["source_track_id"], 1);
    assert_eq!(file["data"]["record"]["track"], 0);
    assert_eq!(file["data"]["record"]["has_candidate_lists"], true);
    assert_eq!(
        report(&["capabilities", VP9, "--record", "1"])["data"]["record"]["has_candidate_lists"],
        false
    );
    let info = report(&["info", TRAIN, "--verbose", "--track", "1"]);
    assert_eq!(info["data"]["counts"]["records"], 927);
    assert_eq!(info["data"]["tracks"][0]["sample_rate"], 48000);
    assert_eq!(info["data"]["tracks"][0]["track"], 1);
    assert_eq!(info["data"]["tracks"][0]["source_track_id"], 2);
    probe(
        &["capabilities", TRAIN, "--record", "453", "--track", "1"],
        2,
    );
    probe(&["capabilities", "--codec", "unknown"], 4);
}

#[test]
fn predicates_projection_and_cursor_compose_on_matching_rows() {
    let args = [
        "query",
        "records",
        "--demo",
        "--where",
        r#"frame.type == "key" && frame.has_issue == false"#,
        "--select",
        "frame.type,frame.dts,packet.count",
        "--limit",
        "1",
    ];
    let first = report(&args);
    assert_eq!(first["schema"], "yams.query.v1");
    assert_eq!(first["data"]["next_cursor"], 1);
    assert_eq!(
        first["data"]["rows"],
        json!([{"record":3,"frame.type":"key","frame.dts":0,"packet.count":1}])
    );
    let mut args = args.to_vec();
    args.extend(["--cursor", "1", "--format", "ndjson"]);
    let events: Vec<Value> = probe(&args, 0)
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["data"]["record"], 14);
    assert_eq!(events[1]["event"], "end");
    assert!(events[1]["next_cursor"].is_null());
    let fields = report(&["query", "fields"]);
    assert!(
        fields["data"]["rows"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["key"] == "packet.count")
    );
}

#[test]
fn syntax_values_and_unavailable_fields_are_distinguishable() {
    let result = report(&[
        "query",
        "records",
        TRAIN,
        "--record",
        "453",
        "--select",
        "syntax.unit[0].nal_unit_type,syntax.slice_header.slice_type",
    ]);
    assert_eq!(result["data"]["rows"][0]["syntax.unit[0].nal_unit_type"], 1);
    assert_eq!(
        result["data"]["rows"][0]["syntax.slice_header.slice_type"],
        6
    );
    let missing = json_status(
        &[
            "query",
            "records",
            "--demo",
            "--record",
            "1",
            "--select",
            "syntax.unit[500].missing",
            "--require-complete",
        ],
        5,
    );
    assert_eq!(missing["coverage"]["complete"], false);
    assert_eq!(
        missing["data"]["rows"][0]["field_status"]["syntax.unit[500].missing"],
        "missing"
    );
    for flag in ["--record", "--frame"] {
        assert!(
            probe(&["inspect", "--demo", flag, "1", "--layer", "1"], 0)
                .contains("AVCProfileIndication")
        );
    }
}

#[test]
fn no_synthetic_clocks_and_half_open_windows() {
    let raw = report(&[
        "query",
        "records",
        RAW,
        "--record",
        "0",
        "--select",
        "frame.pts,frame.dts,frame.cts",
    ]);
    for key in ["frame.pts", "frame.dts", "frame.cts"] {
        assert!(raw["data"]["rows"][0][key].is_null());
    }
    let no_clock = report(&["query", "records", RAW, "--where", "frame.dts == 0"]);
    assert_eq!(no_clock["data"]["rows"], json!([]));
    probe(&["query", "timing", RAW, "--from", "1s"], 4);
    probe(
        &[
            "query", "timing", TRAIN, "--from", "0s", "--clock", "arrival",
        ],
        4,
    );
    let timed = report(&[
        "query",
        "timing",
        TRAIN,
        "--records",
        "450..454",
        "--track",
        "0",
        "--from",
        "5.872533s",
        "--to",
        "5872534us",
    ]);
    let rows = timed["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["record"], 453);
    assert_eq!(rows[0]["pts_us"], 5_872_533);
    assert_eq!(rows[0]["clock"]["denominator"], 1_000_000_000);
    assert!(rows[0]["arrival_us"].is_null());
    let end = report(&[
        "query",
        "timing",
        TRAIN,
        "--records",
        "452..453",
        "--track",
        "0",
    ]);
    assert_eq!(end["data"]["rows"], json!([]));
}

#[test]
fn hidden_picture_display_and_unit_ids_keep_their_own_namespaces() {
    let rows = |kind| report(&["query", kind, VP9, "--record", "1"])["data"]["rows"].clone();
    let pictures = rows("pictures");
    assert_eq!(pictures.as_array().unwrap().len(), 2);
    assert!(pictures[0]["display"].is_null());
    assert_eq!(pictures[1]["display"], 1);
    assert_eq!(rows("displays")[0]["picture"], pictures[1]["picture"]);
    assert_eq!(rows("units")[0]["sub_unit"], 0);
    assert_eq!(rows("units")[0]["unit_id"], 1);
    probe(&["query", "pictures", TRAIN], 4);
    assert_eq!(
        report(&["query", "gops", TRAIN])["data"]["rows"]
            .as_array()
            .unwrap()
            .len(),
        6
    );
    assert_eq!(
        report(&["query", "configs", TRAIN])["data"]["rows"][1]["track"],
        1
    );
    for entity in ["tracks", "packets", "transport", "signaling"] {
        assert!(report(&["query", entity, "--demo"])["data"]["rows"].is_array());
    }
}

#[test]
fn quality_gate_preserves_the_doctor_schema_and_report() {
    let old = report(&["doctor", "--demo"]);
    let gated = json_status(&["doctor", "--demo", "--fail-on", "error"], 3);
    assert_eq!(old, gated);
    assert!(
        gated["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["code"] == "DTS_ROLLBACK")
    );
    report(&["doctor", TRAIN, "--fail-on", "warning"]);
    let issues = report(&["query", "issues", "--demo", "--code", "DTS_ROLLBACK"]);
    assert_eq!(issues["data"]["rows"][0]["record"], 11);
}

#[test]
fn invalid_selectors_are_rejected_before_opening_the_input() {
    for extra in [
        &["--record", "0", "--records", "1..2"][..],
        &["--records", "2..2"],
        &["--clock", "dts"],
        &["--to", "1s", "--from", "1s"],
        &["--from", "1.1234567s"],
        &["--from", "9999999999999999999999s"],
        &["--select", "frame.nope"],
        &["--select", "frame.type,frame.type"],
        &["--limit", "0"],
        &["--where", "frame.typo == true"],
        &["--where", r#"frame.type == "PRIVATE"#],
        &["--demo"],
        &["--code", "DTS_ROLLBACK"],
    ] {
        let mut args = vec!["query", "records", "missing.mp4"];
        args.extend(extra);
        assert!(probe(&args, 2).is_empty());
    }
}

#[test]
fn discovery_distinguishes_an_installed_provider_from_a_decodable_record() {
    let file = "../decode/tests/audio.mp4";
    let config = report(&["capabilities", file, "--record", "0"]);
    let sample = report(&["capabilities", file, "--record", "1"]);
    let availability = if cfg!(feature = "deep-analysis") {
        "available"
    } else {
        "not_built"
    };
    for field in ["decode", "deep_syntax"] {
        assert_eq!(config["data"]["tracks"][0][field], availability);
        assert_eq!(config["data"]["record"][field], "not_applicable");
        assert_eq!(sample["data"]["record"][field], availability);
    }
    assert_eq!(sample["data"]["record"]["codec"], "mp3");
    let damaged = report(&["capabilities", "../decode/src/demo.flv", "--record", "10"]);
    assert_eq!(damaged["data"]["record"]["error_propagated"], true);
    assert_eq!(damaged["data"]["record"]["corrupted"], false);
    let short = probe(&["capabilities", "--codec", "vp9"], 0);
    assert!(short.contains("VP9"));
    assert!(!short.contains("httpflv"));
    let source = probe(&["capabilities", file, "--record", "0"], 0);
    assert!(source.contains("not_applicable"));
    assert!(!source.contains("vp9"));
}

#[test]
fn hevc_field_timing_preserves_the_prefix_location_and_output_flag() {
    for (path, parity) in [
        ("../decode/tests/field-tff.mp4", "top"),
        ("../decode/tests/field-bff.mp4", "bottom"),
    ] {
        let capabilities = report(&["capabilities", path, "--record", "1"]);
        let record = &capabilities["data"]["record"];
        assert_eq!(record["pic_output_flag"], true);
        let timing = &record["picture_timing"];
        assert_eq!(timing["status"], "signalled");
        assert_eq!(timing["field_sequence"], true);
        assert_eq!(timing["source_scan"], "interlaced");
        assert_eq!(timing["duplicate"], false);
        assert_eq!(timing["structure"]["kind"], "field");
        assert_eq!(timing["structure"]["parity"], parity);
        assert_eq!(timing["structure"]["association"], "unspecified");
        assert!(timing["unit_id"].is_u64());
        let pair = &record["field_presentation"];
        assert_eq!(
            pair,
            &json!({
                "status":"paired", "basis":"consecutive",
                "first":1, "first_parity":parity, "first_pts_us":83333,
                "second":4, "second_pts_us":125000
            })
        );
        let second = report(&["capabilities", path, "--record", "4"]);
        assert_eq!(second["data"]["record"]["field_presentation"], *pair);
        assert_eq!(timing["unit_bits"], serde_json::json!([32, 39]));
    }
}

#[test]
fn hevc_output_suppression_keeps_the_invisible_idr_as_a_reference() {
    // Annex B, first two coded pictures of field-tff. Set the PPS flag
    // and insert pic_output_flag after slice_type, consuming one alignment
    // zero. CABAC bytes and both suffix checksums stay unchanged. FFprobe
    // emits just the 128x64 P picture, which needs the suppressed IDR.
    let source = include_bytes!("../../../decode/tests/field-tff.mp4");
    let mut stream = Vec::new();
    for range in [
        7709..7733,
        7738..7779,
        7784..7791,
        48..54,
        7796..7802,
        58..1313,
        1317..1335,
        1339..1342,
        1346..1352,
        1356..2334,
        2338..2356,
    ] {
        stream.extend_from_slice(&[0, 0, 0, 1]);
        let mut nalu = source[range].to_vec();
        match nalu[..2] {
            [0x44, 1] => {
                assert_eq!(nalu[2], 0xc1);
                nalu[2] = 0xd1;
            }
            [0x28, 1] => {
                assert_eq!(&nalu[2..5], &[0xaf, 0x1d, 0x80]);
                nalu[2..5].copy_from_slice(&[0xad, 0x8e, 0xc0]);
            }
            [0x02, 1] => {
                assert_eq!(&nalu[2..9], &[0xd0, 0x19, 0x5f, 0x84, 0x30, 0x83, 0x90]);
                nalu[2..9].copy_from_slice(&[0xd4, 0x0c, 0xaf, 0xc2, 0x18, 0x41, 0xc8]);
            }
            _ => {}
        }
        stream.extend(nalu);
    }
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("reference-only.h265");
    std::fs::write(&path, stream).unwrap();
    let file = path.to_str().unwrap();
    let first = report(&["capabilities", file, "--record", "3"]);
    let first = &first["data"]["record"];
    assert_eq!(first["pic_output_flag"], false, "{first}");
    assert_eq!(first["decode"], "not_applicable");
    assert_eq!(first["picture_timing"]["structure"]["parity"], "top");
    let second = report(&["capabilities", file, "--record", "4"]);
    assert_eq!(second["data"]["record"]["pic_output_flag"], true);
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
        assert_eq!(doctor["coverage"]["decode"]["checked"], 1);
        assert_eq!(doctor["coverage"]["decode"]["failed"], 0);
        let frame = report(&["video", "frame", file, "--record", "4"]);
        assert_eq!(
            frame["data"]["frame"]["picture_hash"]["status"], "verified",
            "{frame}"
        );
    }
}
