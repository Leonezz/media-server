use super::*;

#[test]
fn vvc_and_av2_expose_source_fields_and_picture_boundaries_without_claiming_preview() {
    for (file, codec, count, units, samples, displays, record, field, value, bits, document) in [
        (
            "../inputs/tests/vtm.vvc",
            "vvc",
            13,
            13,
            3,
            0,
            "1",
            "sps_pic_width_max_in_luma_samples",
            128,
            [155, 170],
            "ITU-T H.266",
        ),
        (
            "../inputs/tests/svt-av2.ivf",
            "av2",
            2,
            7,
            2,
            3,
            "0",
            "max_frame_width_minus_1",
            127,
            [418, 425],
            "AV2",
        ),
    ] {
        let info = report(&["info", file]);
        let data = &info["data"];
        assert_eq!(data["counts"]["records"], count);
        assert_eq!(data["counts"]["units"], units);
        assert_eq!(data["counts"]["pictures"], 3);
        assert_eq!(data["counts"]["displays"], displays);
        assert_eq!(data["tracks"][0]["codec"], codec);
        assert_eq!(data["tracks"][0]["indexed_samples"], samples);
        assert_eq!(data["tracks"][0]["presentation_index"], true);
        assert_eq!(data["tracks"][0]["width"], 128);
        assert_eq!(data["tracks"][0]["height"], 96);
        assert_eq!(data["clocks"]["pts"], codec == "av2");
        assert_eq!(data["clocks"]["dts"], false);
        let caps = report(&["capabilities", file, "--codec", codec, "--record", record]);
        let track = &caps["data"]["tracks"][0];
        assert_eq!(track["capabilities"]["syntax_inspectable"], true);
        assert_eq!(track["capabilities"]["preview_compatible"], false);
        assert_eq!(
            track["decode"],
            if cfg!(feature = "deep-analysis") {
                "not_implemented"
            } else {
                "not_built"
            }
        );
        if codec == "vvc" {
            // The selected record is an SPS, not a picture.
            assert_eq!(caps["data"]["record"]["decode"], "not_applicable");
        } else {
            assert_eq!(caps["data"]["record"]["decode"], track["decode"]);
        }
        let inspect = report(&[
            "inspect",
            file,
            "--record",
            record,
            "--layer",
            "unit",
            "--path",
            field,
            "--explain",
        ]);
        let row = &inspect["data"]["rows"][0];
        assert_eq!(row["value"], value, "{inspect}");
        assert_eq!(row["span"]["media_bits"], json!(bits));
        assert!(
            row["explanation"]["summary"]
                .as_str()
                .is_some_and(|s| !s.is_empty())
        );
        assert!(
            row["explanation"]["sources"]
                .as_array()
                .unwrap()
                .iter()
                .any(|s| s["document"] == document)
        );
    }
}

#[test]
fn av2_ivf_record_clock_is_not_a_frame_or_display_clock() {
    let file = "../inputs/tests/svt-av2.ivf";
    let rows = |kind| report(&["query", kind, file, "--record", "1"])["data"]["rows"].clone();
    let pictures = rows("pictures");
    assert_eq!(pictures.as_array().unwrap().len(), 2);
    assert_eq!(pictures[0]["unit_ids"], json!([4]));
    assert_eq!(pictures[1]["unit_ids"], json!([6]));
    assert_eq!(pictures[0]["output"], "implicit");
    assert_eq!(pictures[1]["output"], "immediate");
    assert_eq!(pictures[0]["display"], 2);
    assert_eq!(pictures[1]["display"], 1);
    let displays = rows("displays");
    assert_eq!(displays.as_array().unwrap().len(), 2);
    for (index, picture) in [2, 1].into_iter().enumerate() {
        let event = &displays[index];
        assert_eq!(event["display"], index + 1);
        assert_eq!(event["picture"], picture);
        assert_eq!(event["action"], pictures[1]["action"]);
        assert_eq!(event["record"], 1);
        assert_eq!(event["origin_record"], 1);
        assert!(event["pts_us"].is_null());
    }
    assert_ne!(pictures[0]["action"], pictures[1]["action"]);
    let timing = rows("timing");
    assert_eq!(timing[0]["clock"]["ticks"], 1);
    assert!(timing[0]["dts_us"].is_null());
    let timed = report(&["query", "displays", file, "--from", "0s"]);
    assert_eq!(timed["data"]["rows"], json!([]));
    let vvc = report(&[
        "query",
        "pictures",
        "../inputs/tests/vtm.vvc",
        "--record",
        "5",
    ]);
    assert_eq!(vvc["data"]["rows"][0]["output"], "unknown");
    let text = probe(&["inspect", file, "--record", "1"], 0);
    let immediate = "Display #1 · trigger record #1 · picture #2";
    let implicit = "Display #2 · trigger record #1 · picture #1";
    assert_eq!(text.matches(immediate).count(), 1, "{text}");
    assert_eq!(text.matches(implicit).count(), 1, "{text}");
    assert!(text.find(immediate) < text.find(implicit));
    assert!(!text.contains("Implicit output pending"), "{text}");
    assert!(!text.contains("Hidden picture"), "{text}");
    for (selector, id, expected, other) in [
        ("--picture", "1", implicit, immediate),
        ("--picture", "2", immediate, implicit),
        ("--display", "1", immediate, implicit),
        ("--display", "2", implicit, immediate),
    ] {
        let text = probe(&["inspect", file, selector, id], 0);
        assert!(text.contains(expected), "{text}");
        assert!(!text.contains(other), "{text}");
        assert!(!text.contains("Implicit output pending"), "{text}");
    }
    probe(&["video", "frame", file, "--picture", "1"], 4);
    probe(&["video", "frame", file, "--display", "2"], 4);
    let text = probe(&["inspect", "../inputs/tests/vtm.vvc", "--record", "5"], 0);
    assert!(
        text.contains("Display unconfirmed for picture #0"),
        "{text}"
    );
    // Inspecting a picture selects its own OBU. Both display events
    // select the OBU that triggered output, while keeping distinct IDs.
    for (selector, id, unit) in [
        ("--picture", "1", 4),
        ("--picture", "2", 6),
        ("--display", "1", 6),
        ("--display", "2", 6),
    ] {
        let selected = report(&[
            "inspect", file, selector, id, "--layer", "unit", "--limit", "1",
        ]);
        let layers = selected["data"]["layers"].as_array().unwrap();
        assert_eq!(layers.len(), 1);
        assert_eq!(layers[0]["unit_id"], unit);
        assert_eq!(
            selected["selection"][&selector[2..]],
            id.parse::<u32>().unwrap()
        );
    }
}

#[test]
fn av2_implicit_output_needs_a_trigger_and_keeps_its_original_record() {
    let dir = tempfile::tempdir().unwrap();
    let raw = dir.path().join("source.av2");
    let path = raw.to_str().unwrap();
    let ivf = include_bytes!("../../../inputs/tests/svt-av2.ivf");
    // First two complete temporal units, with order hints 0 and 2.
    std::fs::write(&raw, [&ivf[44..286], &ivf[298..530]].concat()).unwrap();
    let pictures = report(&["query", "pictures", path, "--record", "4"]);
    assert_eq!(pictures["data"]["rows"][0]["output"], "implicit");
    assert!(pictures["data"]["rows"][0]["display"].is_null());
    let pending = probe(&["inspect", path, "--picture", "1"], 0);
    assert!(
        pending.contains("Implicit output pending for picture #1"),
        "{pending}"
    );
    // The order-hint-1 picture triggers itself and then the waiting picture.
    std::fs::write(&raw, [&ivf[44..286], &ivf[298..]].concat()).unwrap();
    let pictures = report(&["query", "pictures", path, "--record", "4"]);
    assert_eq!(pictures["data"]["rows"][0]["display"], 2);
    let at_origin = report(&["query", "displays", path, "--record", "4"]);
    assert_eq!(at_origin["data"]["rows"], json!([]));
    let displays = report(&["query", "displays", path, "--record", "6"]);
    let events = displays["data"]["rows"].as_array().unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[1]["display"], 2);
    assert_eq!(events[1]["picture"], 1);
    assert_eq!(events[1]["record"], 6);
    assert_eq!(events[1]["origin_record"], 4);
    assert_eq!(events[1]["action"], events[0]["action"]);
    assert!(events[1]["pts_us"].is_null());
    let text = probe(&["inspect", path, "--display", "2"], 0);
    assert!(
        text.contains("Display #2 · trigger record #6 · picture #1 from record #4"),
        "{text}"
    );
}

#[test]
fn av2_pending_picture_can_trigger_earlier_displays() {
    let dir = tempfile::tempdir().unwrap();
    let raw = dir.path().join("overwritten.av2");
    let path = raw.to_str().unwrap();
    let ivf = include_bytes!("../../../inputs/tests/svt-av2.ivf");
    let mut bytes = ivf[44..286].to_vec();
    // Regular intra-only TUs with implicit output. Order hint / refresh
    // slot pairs 2/4, 3/5, 6/4 cause both earlier pictures to be released.
    for prefix in [0xe40b07cb_u32, 0xe40f47cb, 0xe41b07cb] {
        bytes.extend_from_slice(&[1, 8, 5, 0x1c]);
        bytes.extend_from_slice(&prefix.to_be_bytes());
    }
    std::fs::write(&raw, bytes).unwrap();
    let pending = "Implicit output pending for picture #3 from record #8";
    let picture = probe(&["inspect", path, "--picture", "3"], 0);
    assert!(picture.contains(pending), "{picture}");
    assert!(!picture.contains("Display #"), "{picture}");
    let record = probe(&["inspect", path, "--record", "8"], 0);
    assert!(record.contains(pending), "{record}");
    for id in [1, 2] {
        let display = format!("Display #{id} · trigger record #8 · picture #{id}");
        assert_eq!(record.matches(&display).count(), 1, "{record}");
    }
}

#[test]
fn vvc_and_av2_extract_exact_physical_ranges_even_after_a_keyframe() {
    let dir = tempfile::tempdir().unwrap();
    let raw = dir.path().join("source.av2");
    let ivf = std::fs::read("../inputs/tests/svt-av2.ivf").unwrap();
    std::fs::write(&raw, [&ivf[44..286], &ivf[298..]].concat()).unwrap();
    for (source, records, start, expected, name) in [
        ("../inputs/tests/vtm.vvc", "7..10", 7, 364..462, "cut.vvc"),
        (raw.to_str().unwrap(), "3..5", 3, 242..474, "cut.av2"),
    ] {
        let output = dir.path().join(name);
        let path = output.to_str().unwrap();
        let result = report(&["extract", source, "--records", records, "-o", path]);
        assert_eq!(result["data"]["snapped"], false);
        assert_eq!(result["data"]["output"]["start"], start);
        assert_eq!(result["data"]["config_count"], 0);
        assert_eq!(
            std::fs::read(&output).unwrap(),
            &std::fs::read(source).unwrap()[expected]
        );
        let cut = report(&["info", path]);
        assert_eq!(
            cut["data"]["counts"]["records"],
            result["data"]["output"]["records"]
        );
        assert_eq!(cut["data"]["counts"]["pictures"], 0);
    }
}

#[test]
fn explanations_follow_the_declaring_schema_across_mounts_and_pages() {
    let args = [
        "inspect",
        TRAIN,
        "--record",
        "453",
        "--layer",
        "all",
        "--path",
        "slice_header.slice_type",
    ];
    let plain = report(&args);
    let mut args = args.to_vec();
    args.push("--explain");
    let explained = report(&args);
    let rows = explained["data"]["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["explanation"], rows[1]["explanation"]);
    assert_ne!(rows[0]["span"]["bits"], rows[1]["span"]["bits"]);
    assert_eq!(explained["coverage"], plain["coverage"]);
    let definition = &rows[0]["explanation"];
    assert!(definition["key"].as_str().unwrap().ends_with(".slice_type"));
    assert!(definition["owner"].is_string() && definition["summary"].is_string());
    let sources = definition["sources"].as_array().unwrap();
    assert!(sources.iter().any(|s| s["document"] == "ITU-T H.264"
        && s["edition"].is_string()
        && s["clause"].is_string()
        && s["origin"].is_string()));
    for (index, row) in rows.iter().enumerate() {
        let mut stripped = row.clone();
        stripped.as_object_mut().unwrap().remove("explanation");
        assert_eq!(stripped, plain["data"]["rows"][index]);
    }
    args.extend(["--cursor", "1", "--limit", "1", "--format", "ndjson"]);
    let events: Vec<Value> = probe(&args, 0)
        .lines()
        .map(|s| serde_json::from_str(s).unwrap())
        .collect();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["data"], rows[1]);
    assert!(events[1]["next_cursor"].is_null());
    assert_eq!(events[1]["selection"]["explain"], true);
}

#[test]
fn mp4_sample_explanations_keep_media_times_separate_from_session_projections() {
    let result = report(&[
        "inspect",
        "../decode/tests/audio.mp4",
        "--record",
        "1",
        "--layer",
        "all",
        "--explain",
    ]);
    let rows = result["data"]["rows"].as_array().unwrap();
    let field = |name: &str| {
        let key = format!("analyzer-inputs/mp4_sample@1.{name}");
        &rows
            .iter()
            .find(|row| row["explanation"]["key"] == key)
            .unwrap()["explanation"]
    };
    let dts = field("source_dts");
    assert_eq!(dts["citation_policy"], "DirectOnly");
    assert!(
        dts["sources"]
            .as_array()
            .unwrap()
            .iter()
            .any(|source| source["document"] == "ISO/IEC 14496-12"
                && source["edition"] == "2026"
                && source["clause"] == "8.6.1.2.3")
    );
    for name in ["decode_time_ns", "presentation_time_ns", "delivered"] {
        assert_eq!(field(name)["citation_policy"], "Local");
        assert_eq!(field(name)["sources"], json!([]));
        assert!(field(name)["summary"].is_string());
    }
}

#[test]
fn equal_field_names_do_not_transfer_the_sample_width_to_configuration_arrays() {
    let lengths = |record| {
        report(&[
            "inspect",
            "--demo",
            "--record",
            record,
            "--layer",
            "frame",
            "--path",
            "nalu_length",
            "--explain",
        ])
    };
    let config = lengths("1");
    let sample = lengths("11");
    let prefix = &sample["data"]["rows"][0];
    assert_eq!(prefix["span"]["effective_bits"], 32);
    let width = &prefix["explanation"]["prefix_width"];
    assert_eq!(width["value"], 4);
    assert_eq!(width["origin"]["record"], 1);
    let arrays = config["data"]["rows"].as_array().unwrap();
    assert_eq!(arrays.len(), 2);
    for length in arrays {
        assert_eq!(length["name"], prefix["name"]);
        assert_ne!(length["explanation"]["key"], prefix["explanation"]["key"]);
        assert_eq!(length["span"]["effective_bits"], 16);
        assert!(length["explanation"].get("prefix_width").is_none());
    }
}

#[test]
fn nested_text_keeps_citations_and_coordinates_readable() {
    let result = probe(
        &[
            "inspect",
            "--demo",
            "--record",
            "11",
            "--layer",
            "frame",
            "--path",
            "nalu_length",
            "--explain",
        ],
        0,
    );
    assert!(result.lines().any(|line| line.trim() == "explanation"));
    assert!(result.lines().any(|line| line.trim() == "sources"));
    assert!(result.contains("media_bits  [21624,21656]"));
    assert!(!result.contains("explanation={"));
    let users = probe(
        &[
            "query",
            "framing",
            "--demo",
            "--declared-by",
            "1",
            "--limit",
            "1",
        ],
        0,
    );
    assert!(users.lines().any(|line| line.trim() == "framing"));
    assert!(!users.contains("framing={"));
}

#[test]
fn inspection_keeps_the_time_and_integrity_inputs_of_one_record_separate() {
    let issues = report(&["query", "issues", "--demo", "--record", "11"]);
    let explanation = |code| {
        let issue = issues["data"]["rows"]
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["code"] == code)
            .unwrap();
        let id = issue["issue"].to_string();
        let inspected = report(&[
            "inspect",
            "--demo",
            "--issue",
            &id,
            "--explain",
            "--limit",
            "1",
        ]);
        let evidence = &inspected["data"]["evidence"];
        assert_eq!(evidence["issue"]["inputs"], issue["evidence"]);
        assert_eq!(evidence["issue"]["record"], 11);
        evidence.clone()
    };
    let clock = explanation("DTS_ROLLBACK");
    assert_eq!(clock["issue"]["inputs"]["previous_us"], 99_000);
    assert_eq!(clock["issue"]["inputs"]["current_us"], 90_000);
    assert!(clock.get("framing").is_none());
    let fields = clock["fields"].as_array().unwrap();
    assert_eq!(fields.len(), 4);
    for (role, record, ms) in [("previous_clock", 9, 99), ("current_clock", 11, 90)] {
        let parts = fields
            .iter()
            .filter(|f| f["role"] == role)
            .collect::<Vec<_>>();
        assert_eq!(parts.len(), 2);
        assert!(
            parts
                .iter()
                .all(|f| f["record"] == record && f["status"] == "observed")
        );
        assert_eq!(parts[0]["occurrence"]["value"], ms);
        assert_eq!(parts[1]["occurrence"]["value"], 0);
    }
    let damage = explanation("CORRUPTED_FRAME");
    let framing = &damage["framing"];
    let fields = damage["fields"].as_array().unwrap();
    assert_eq!(fields.len(), 3);
    let field = |role: &str| fields.iter().find(|field| field["role"] == role).unwrap();
    let declaration = field("declaration");
    assert_eq!(declaration["record"], 1);
    assert_eq!(declaration["field"], framing["declaration"]["field"]);
    assert_eq!(declaration["occurrence"]["value"], 3);
    assert_eq!(declaration["occurrence"]["media_bits"], json!([494, 496]));
    assert_eq!(field("record_length")["occurrence"]["value"], 13);
    assert_eq!(field("payload_length")["status"], "observed");
    assert_eq!(field("payload_length")["occurrence"]["value"], 64);
    assert_eq!(
        field("payload_length")["occurrence"]["media_bits"],
        json!([21624, 21656])
    );
    assert_eq!(framing["payload_media"], json!(2703..2711));
    assert_eq!(framing["binding"]["value"]["state"]["origin"]["record"], 1);
    assert_eq!(framing["declaration"]["record"], 1);
    let tail = &framing["shortfall"];
    assert_eq!(
        tail["declared_bytes"],
        json!({"basis":"declared","value":64})
    );
    assert_eq!(
        tail["available_bytes"],
        json!({"basis":"observed","value":4})
    );
    assert_eq!(tail["missing_bytes"], json!({"basis":"derived","value":60}));
    assert_eq!(tail["prefix"]["wire_coverage"], "unavailable");
    assert_eq!(tail["prefix"]["wire_rx"], json!([]));
    let report = report(&[
        "inspect",
        "--demo",
        "--record",
        "3",
        "--layer",
        "all",
        "--path",
        "composition_time",
        "--explain",
    ]);
    assert!(
        report["data"]["rows"].as_array().unwrap().iter().any(
            |row| row["explanation"]["clock"] == json!({"dts_ms":0,"offset_ms":33,"pts_ms":33})
        )
    );
}

mod flv_evidence {
    use super::*;

    // Independent wire vectors for single-stream files. The flags and tag
    // type describe the outer FLV envelope, the test supplies each body.
    const VIDEO: (u8, u8) = (0x01, 9);
    const AUDIO: (u8, u8) = (0x04, 8);

    fn explain(
        (flags, kind): (u8, u8),
        tags: &[(u32, &[u8])],
        selector: &[&str],
        expected_exit: i32,
    ) -> Value {
        let mut bytes = b"FLV\x01".to_vec();
        bytes.push(flags);
        bytes.extend_from_slice(b"\0\0\0\x09\0\0\0\0");
        for (ms, body) in tags {
            let len = u32::try_from(body.len()).unwrap();
            assert!(len <= 0xff_ffff);
            bytes.push(kind);
            bytes.extend_from_slice(&len.to_be_bytes()[1..]);
            bytes.extend_from_slice(&ms.rotate_left(8).to_be_bytes());
            bytes.extend_from_slice(&[0; 3]);
            bytes.extend_from_slice(body);
            bytes.extend_from_slice(&(len + 11).to_be_bytes());
        }
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("input.flv");
        std::fs::write(&file, bytes).unwrap();
        let mut args = vec![
            "inspect",
            file.to_str().unwrap(),
            "--explain",
            "--require-complete",
        ];
        args.extend_from_slice(selector);
        let mut result = json_status(&args, expected_exit);
        assert_eq!(result["coverage"]["complete"], expected_exit == 0);
        result["data"].take()
    }

    #[test]
    fn matching_offsets_cannot_bind_an_unselected_track_to_the_aggregate_clock() {
        let selector = [
            "--record",
            "0",
            "--layer",
            "all",
            "--path",
            "composition_time",
        ];
        for second in [0, 33] {
            let mut body = b"\xa6\x11avc1\x01\0\0\x05\0\0\0\x09\xf0\x02\0\0\x05\0\0".to_vec();
            body.extend_from_slice(&[second, 0x09, 0xf0]);
            let data = explain(VIDEO, &[(100, &body)], &selector, 0);
            let rows = data["rows"].as_array().unwrap();
            assert_eq!(rows.len(), 2);
            for (row, offset) in rows.iter().zip([0, second]) {
                assert_eq!(row["value"], offset);
                assert!(row["explanation"]["summary"].is_string());
                assert!(row["explanation"].get("clock").is_none());
            }
        }
        let single = explain(
            VIDEO,
            &[(100, b"\xa1avc1\0\0\0\0\0\0\x02\x09\xf0")],
            &selector,
            0,
        );
        assert_eq!(
            single["rows"][0]["explanation"]["clock"],
            json!({"dts_ms":100,"offset_ms":0,"pts_ms":100})
        );
    }

    #[test]
    fn truncated_prefix_retains_the_reader_width_without_a_declared_length() {
        let data = explain(
            VIDEO,
            &[(100, b"\x27\x01\0\0\0\0\0\x01")],
            &["--record", "0", "--layer", "all", "--path", "nalu_length"],
            5,
        );
        let prefix = &data["rows"][0];
        assert_eq!(prefix["status"], "Truncated");
        assert_eq!(prefix["span"]["effective_bits"], 24);
        assert!(prefix["value"].is_null());
        assert_eq!(prefix["explanation"]["prefix_width"]["value"], 4);
        assert!(data["evidence"]["framing"]["shortfall"].is_null());
    }

    #[test]
    fn identical_prefixes_on_different_pages_bind_only_the_damaged_entry() {
        // Both entries declare two bytes. Only the second is short. The
        // first prefix starts after the file, tag and AVC headers (13+11+5).
        let body = b"\x27\x01\0\0\0\0\0\0\x02\x09\xf0\0\0\0\x02\x09";
        let page = |cursor| {
            explain(
                VIDEO,
                &[(100, body)],
                &[
                    "--record",
                    "0",
                    "--layer",
                    "frame",
                    "--path",
                    "nalu_length",
                    "--limit",
                    "1",
                    "--cursor",
                    cursor,
                ],
                5,
            )
        };
        let first = page("0");
        let last = page("1");
        assert_eq!(first["next_cursor"], 1);
        assert!(last["next_cursor"].is_null());
        for (data, bits) in [(&first, [232, 264]), (&last, [280, 312])] {
            assert_eq!(data["rows"][0]["value"], 2);
            assert_eq!(data["rows"][0]["span"]["media_bits"], json!(bits));
        }
        let evidence = &first["evidence"];
        assert_eq!(*evidence, last["evidence"]);
        let tail = &evidence["framing"]["shortfall"];
        assert_eq!(tail["prefix"]["media"], json!(35..39));
        assert_eq!(tail["missing_bytes"]["value"], 1);
        let prefix = evidence["fields"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["role"] == "payload_length")
            .unwrap();
        assert_eq!(prefix["status"], "observed");
        assert_eq!(
            prefix["occurrence"]["media_bits"],
            last["rows"][0]["span"]["media_bits"]
        );
    }

    #[test]
    fn a_later_shortfall_cannot_borrow_the_only_visible_prefix() {
        // An empty NAL has a known boundary. The framing index can advance
        // even if inspection of the NAL header stops at that entry.
        let data = explain(
            VIDEO,
            &[(100, b"\x27\x01\0\0\0\0\0\0\0\0\0\0\x02\x09")],
            &["--record", "0", "--layer", "frame", "--path", "nalu_length"],
            5,
        );
        let evidence = &data["evidence"];
        let framing = &evidence["framing"];
        assert_eq!(framing["failures"]["empty_count"], 1);
        assert_eq!(framing["shortfall"]["prefix"]["media"], json!(33..37));
        assert_eq!(framing["shortfall"]["missing_bytes"]["value"], 1);
        let field = evidence["fields"]
            .as_array()
            .unwrap()
            .iter()
            .find(|f| f["role"] == "payload_length")
            .unwrap();
        assert_eq!(data["rows"][0]["value"], 0);
        assert_eq!(field["status"], "unavailable");
        assert!(field.get("occurrence").is_none());
    }

    #[test]
    fn declaration_fingerprints_cover_both_sides_of_the_comparison() {
        let config = b"\x17\0\0\0\0\x01\x42\0\x1e\xff\xe1\0\x08\x67\x42\0\x1e\xda\x05\x07\xe4\x01\0\x04\x68\xce\x3c\x80";
        let inspect = |width_byte| {
            let mut first = *config;
            first[9] = width_byte;
            explain(
                VIDEO,
                &[(0, &first), (0, config)],
                &["--record", "1", "--limit", "1"],
                0,
            )["evidence"]
                .take()
        };
        let repeated = inspect(0xff);
        let replaced = inspect(0xfd);
        for (evidence, decision, value) in [(&repeated, "repeated", 3), (&replaced, "replaced", 1)]
        {
            assert_eq!(evidence["framing"]["change"]["decision"], decision);
            let inputs = evidence["input_records"].as_array().unwrap();
            assert_eq!(inputs.len(), 2);
            assert_eq!(inputs[0]["record"], 0);
            assert_eq!(inputs[1]["record"], 1);
            let previous = evidence["fields"]
                .as_array()
                .unwrap()
                .iter()
                .find(|f| f["role"] == "previous_declaration")
                .unwrap();
            assert_eq!(previous["record"], 0);
            assert_eq!(previous["occurrence"]["media_bits"], json!([270, 272]));
            assert_eq!(previous["occurrence"]["value"], value);
        }
        assert_ne!(
            repeated["input_records"][0]["sha256"],
            replaced["input_records"][0]["sha256"]
        );
        assert_eq!(repeated["input_records"][1], replaced["input_records"][1]);
    }

    // One 48 kHz MPEG-1 Layer III frame has 1152 samples (24 ms).
    fn mp3_frame() -> [u8; 480] {
        let mut mp3 = [0; 480];
        mp3[..4].copy_from_slice(b"\xff\xfb\xa4\x44");
        mp3
    }

    #[test]
    fn rollback_includes_intra_tag_samples_and_submillisecond_modifiers() {
        let mp3 = mp3_frame();
        let pair = [b"\x20".as_slice(), &mp3, &mp3].concat();
        let one = [b"\x20".as_slice(), &mp3].concat();
        let selector = ["--issue", "0", "--limit", "1"];
        let data = explain(AUDIO, &[(22, &pair), (32, &one)], &selector, 0);
        let evidence = &data["evidence"];
        assert_eq!(evidence["issue"]["inputs"]["previous_us"], 46_000);
        assert_eq!(evidence["issue"]["inputs"]["current_us"], 32_000);
        assert_eq!(
            evidence["clock_adjustments"],
            json!([{
                "record":1, "base_ms":22, "sample_offset":{
                    "media":25..505, "elapsed_samples":1152, "sample_rate_hz":48000, "offset_ns":24_000_000
                }
            }])
        );

        let enhanced = |ns: u32| {
            [
                b"\x97\x02".as_slice(),
                &ns.to_be_bytes()[1..],
                b"\x01.mp3",
                &mp3,
            ]
            .concat()
        };
        let data = explain(
            AUDIO,
            &[(100, &enhanced(700_000)), (100, &enhanced(100_000))],
            &selector,
            0,
        );
        let evidence = &data["evidence"];
        for (index, role, ns, input) in [
            (0, "previous_clock", 700_000, "previous_us"),
            (1, "current_clock", 100_000, "current_us"),
        ] {
            assert_eq!(evidence["issue"]["inputs"][input], 100_000 + ns / 1000);
            assert_eq!(
                evidence["clock_adjustments"][index],
                json!({"record":index, "base_ms":100, "modifier_ns":ns})
            );
            assert!(
                evidence["fields"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|field| field["record"] == index
                        && field["role"] == role
                        && field["status"] == "observed"
                        && field["occurrence"]["value"] == ns)
            );
        }
    }

    #[test]
    fn rollback_combines_the_signed_tag_clock_modifier_and_sample_offset() {
        // The second frame starts at -2 ms + 500 us + 1152 / 48000 s.
        // Truncating to milliseconds would hide the rollback to 22 ms.
        let mp3 = mp3_frame();
        let pair = [b"\x97\x02\x07\xa1\x20\x01.mp3".as_slice(), &mp3, &mp3].concat();
        let one = [b"\x20".as_slice(), &mp3].concat();
        let data = explain(
            AUDIO,
            &[(0xffff_fffe, &pair), (22, &one)],
            &["--issue", "0", "--limit", "1"],
            0,
        );
        let evidence = &data["evidence"];
        assert_eq!(evidence["issue"]["code"], "DTS_ROLLBACK");
        assert_eq!(evidence["issue"]["record"], 2);
        assert_eq!(
            evidence["issue"]["inputs"],
            json!({"kind":"decode_order","previous":1,"previous_us":22_500,"current_us":22_000})
        );
        assert_eq!(
            evidence["clock_adjustments"],
            json!([{
                "record":1, "base_ms":-2, "modifier_ns":500_000, "sample_offset":{
                    "media":34..514, "elapsed_samples":1152, "sample_rate_hz":48000, "offset_ns":24_000_000
                }
            }])
        );
    }

    #[test]
    fn repeated_clock_inputs_are_ambiguous_even_when_their_values_match() {
        let mp3 = mp3_frame();
        let repeated = [b"\x97\x02\0\0\x01\x07\x02\0\0\x01\x01.mp3".as_slice(), &mp3].concat();
        let single = [b"\x97\x02\0\0\0\x01.mp3".as_slice(), &mp3].concat();
        let data = explain(
            AUDIO,
            &[(21, &repeated), (20, &single)],
            &["--issue", "0", "--limit", "1"],
            5,
        );
        let fields = data["evidence"]["fields"].as_array().unwrap();
        assert!(
            fields
                .iter()
                .any(|field| field["role"] == "previous_clock" && field["status"] == "ambiguous")
        );
        assert_eq!(data["evidence"]["clock_adjustments"][1]["modifier_ns"], 0);
    }
}

#[test]
fn physical_bit_hit_and_two_local_paths_refer_to_the_same_field() {
    let hit = report(&["inspect", TRAIN, "--offset", "0x2E7BEB", "--bit", "1"]);
    let node = &hit["data"]["rows"][0];
    assert_eq!(node["path"], "slice_header.slice_type");
    assert_eq!(node["type"], "uint");
    assert_eq!(node["value"], 6);
    assert_eq!(node["span"]["effective_bits"], 5);
    assert_eq!(node["span"]["media_bits"], json!([24371033, 24371038]));
    let rows = report(&[
        "inspect",
        TRAIN,
        "--record",
        "453",
        "--layer",
        "all",
        "--path",
        "slice_header.slice_type",
    ])["data"]["rows"]
        .clone();
    assert_eq!(rows.as_array().unwrap().len(), 2);
    assert_eq!(rows[0]["span"]["media_bits"], rows[1]["span"]["media_bits"]);
    assert_ne!(rows[0]["span"]["bits"], rows[1]["span"]["bits"]);
    let relative = report(&[
        "inspect", TRAIN, "--record", "453", "--layer", "unit", "--byte", "1", "--bit", "1",
    ]);
    assert_eq!(relative["data"]["rows"][0]["span"], node["span"]);
    let by_time = report(&[
        "inspect",
        TRAIN,
        "--track",
        "0",
        "--time",
        "5872.533ms",
        "--path",
        "slice_header.slice_type",
    ]);
    assert_eq!(by_time["selection"]["anchor"]["Frame"], 453);
}

#[test]
fn structured_syntax_selectors_are_scoped_and_validate_before_reading() {
    let args = [
        "inspect", VP9, "--record", "1", "--layer", "unit", "--depth", "0",
    ];
    let all = report(&args);
    assert_eq!(all["data"]["layers"].as_array().unwrap().len(), 3);
    assert_eq!(all["data"]["rows"].as_array().unwrap().len(), 3);
    for (selector, id) in [("--picture", "2"), ("--display", "1")] {
        let selected = report(&[
            "inspect", VP9, selector, id, "--layer", "unit", "--limit", "1",
        ]);
        assert_eq!(selected["data"]["layers"][0]["unit_id"], 2);
        assert_eq!(selected["data"]["layers"].as_array().unwrap().len(), 1);
    }
    assert_eq!(
        report(&["inspect", "--demo", "--issue", "1", "--limit", "1"])["data"]["layers"][0]["record"],
        11
    );
    for pair in [
        &["--bit", "1"][..],
        &["--offset", "0", "--bit", "8"],
        &["--byte", "0", "--offset", "0"],
        &["--layer", "all", "--byte", "2"],
        &["--display", "1", "--record", "1"],
        &["--time", "1s", "--packet", "0"],
        &["--layer", "unknown"],
    ] {
        let mut args = vec!["inspect", "missing.mp4"];
        args.extend(pair);
        probe(&args, 2);
    }
    probe(
        &[
            "inspect",
            VP9,
            "--record",
            "1",
            "--layer",
            "unit",
            "--path",
            "no.such.field",
        ],
        2,
    );
    probe(
        &[
            "inspect", TRAIN, "--record", "453", "--offset", "0", "--layer", "unit",
        ],
        2,
    );
}

#[cfg(not(feature = "deep-analysis"))]
#[test]
fn default_build_does_not_pretend_to_have_contextual_syntax() {
    let build = report(&["capabilities", "--codec", "vp9"]);
    assert_eq!(build["data"]["codecs"][0]["deep_syntax"], "not_built");
    probe(&["inspect", VP9, "--record", "1", "--deep"], 4);
}

#[cfg(feature = "deep-analysis")]
#[test]
fn contextual_reads_follow_all_registered_backends_and_reuse_the_page() {
    for (file, record, expected) in [
        ("../decode/tests/avc_cabac.h264", "2", 1),
        ("../decode/tests/translation.h265", "3", 1),
        ("../decode/tests/vp8.ivf", "0", 1),
        (VP9, "1", 2),
        ("../decode/tests/av1-tiles.ivf", "0", 3),
        (TRAIN, "452", 1),
        ("../decode/src/test_opus.flv", "1", 1),
        ("../decode/tests/audio.mp4", "1", 1),
        ("../decode/tests/audio.mp4", "3", 1),
    ] {
        let output = report(&[
            "inspect", file, "--record", record, "--layer", "all", "--deep", "--limit", "2",
        ]);
        assert_eq!(output["coverage"]["unit_reads"], expected, "{file}");
        assert!(
            output["data"]["layers"]
                .as_array()
                .unwrap()
                .iter()
                .any(|l| l["contextual"] == true),
            "{file}"
        );
        assert!(
            output["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .all(|d| d["code"] == "omitted_ranges"),
            "{file}"
        );
    }
    let page = report(&[
        "inspect",
        "../decode/tests/avc_cabac.h264",
        "--record",
        "2",
        "--deep",
        "--path",
        "cabac_bin",
        "--limit",
        "2",
    ]);
    assert_eq!(page["data"]["rows"][0]["name"], "cabac_bin");
    assert_eq!(page["data"]["next_cursor"], 2);
    let prefix = json_status(
        &[
            "inspect",
            VP9,
            "--record",
            "1",
            "--layer",
            "frame",
            "--deep",
            "--require-complete",
            "--limit",
            "2",
        ],
        5,
    );
    assert_eq!(prefix["diagnostics"][0]["code"], "omitted_ranges");
    assert_eq!(prefix["data"]["rows"].as_array().unwrap().len(), 2);
    probe(
        &["inspect", VP9, "--record", "1", "--sub-unit", "2", "--deep"],
        4,
    );
}

#[cfg(feature = "deep-analysis")]
#[test]
fn deep_usac_inspection_resolves_a_dependent_spectrum_at_its_original_offset() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("usac-history.m4a");
    let file = path.to_str().unwrap();
    let asc = &[0xf9, 0x46, 0x23, 0x21, 0, 0];
    let first = &[0x94, 0x80, 0x10, 0x49, 0xe3, 0x6c][..];
    let next = &[0x14, 0x80, 0x17, 0xd1, 0x70][..];
    let source = analyzer_inputs::demo::build_mp4a_chunks(&[(asc, &[first, next])], None);
    let at = source.windows(next.len()).position(|w| w == next).unwrap() * 8;
    std::fs::write(file, source).unwrap();
    let mut args = vec![
        "inspect",
        file,
        "--record",
        "2",
        "--layer",
        "unit",
        "--require-complete",
    ];
    let cold = json_status(&args, 5);
    let tail = cold["data"]["rows"]
        .as_array()
        .unwrap()
        .iter()
        .find(|r| r["name"] == "coded_data")
        .unwrap();
    assert_eq!(tail["span"]["media_bits"], json!([at + 21, at + 40]));

    args.push("--deep");
    let result = json_status(&args, 0);
    assert_eq!(result["coverage"]["complete"], true);
    assert!(result["diagnostics"].as_array().unwrap().is_empty());
    let rows = result["data"]["rows"].as_array().unwrap();
    assert!(
        !rows
            .iter()
            .any(|r| r["name"] == "previous_window_missing" || r["name"] == "coded_data")
    );
    let coefficients = rows
        .iter()
        .filter(|r| r["name"] == "x_ac_dec")
        .map(|r| r["value"].as_i64().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(coefficients, [1, -3]);
    let alignment = rows.iter().find(|r| r["name"] == "byte_alignment").unwrap();
    assert_eq!(alignment["span"]["bits"], json!([38, 40]));
    assert_eq!(alignment["span"]["media_bits"], json!([at + 38, at + 40]));

    // A missing predecessor must not acquire a made-up reset model.
    std::fs::write(
        file,
        analyzer_inputs::demo::build_mp4a_chunks(&[(asc, &[&[0xc0], next])], None),
    )
    .unwrap();
    let partial = json_status(&args, 5);
    assert_eq!(partial["data"]["trees"][0]["root_ok"], true);
    assert_eq!(partial["diagnostics"][0]["code"], "opaque_payload");
    let rows = partial["data"]["rows"].as_array().unwrap();
    assert!(rows.iter().any(|r| r["name"] == "previous_window_missing"));
    assert!(!rows.iter().any(|r| r["name"] == "x_ac_dec"));
}

#[cfg(feature = "deep-analysis")]
#[test]
fn deep_usac_inspection_recovers_held_spatial_bands_without_rendering_audio() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("usac-mps.m4a");
    let asc = &[0xf9, 0x46, 0x43, 0x62, 0x04, 0x8b, 0x24, 0x40, 0, 0x80];
    // A direct CLD 30 and coarse ICC 3, followed by two Keep modes.
    let first = &[0x80, 0, 0, 0, 0, 1, 0xa0, 0, 0, 0, 0, 1, 0x9f, 0xdb, 0xf0][..];
    let held = &[0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, 0x80][..];
    let source = analyzer_inputs::demo::build_mp4a_chunks(&[(asc, &[first, held])], None);
    let at = source.windows(held.len()).rposition(|w| w == held).unwrap() * 8;
    std::fs::write(&path, source).unwrap();
    let report = json_status(
        &[
            "inspect",
            path.to_str().unwrap(),
            "--record",
            "2",
            "--layer",
            "unit",
            "--deep",
            "--require-complete",
        ],
        0,
    );
    let rows = report["data"]["rows"].as_array().unwrap();
    let field = |suffix: &str| {
        rows.iter()
            .find(|r| r["path"].as_str().is_some_and(|p| p.ends_with(suffix)))
            .unwrap()
    };
    for (name, value, end) in [("cld", 15, 95), ("icc", 6, 97)] {
        let mode = field(&format!("{name}.set_mode[0].bs_data_mode"));
        assert_eq!(mode["span"]["media_bits"], json!([at + end - 2, at + end]));
        let last = field(&format!("{name}.resolved_set[0].band[27].index"));
        assert_eq!(last["value"], value);
        assert_eq!(last["span"]["bits"], json!([end, end]));
    }
    assert!(!rows.iter().any(|r| r["name"] == "missing_reference"));
}

#[cfg(feature = "deep-analysis")]
#[test]
fn deep_usac_inspection_checks_transitions_even_when_a_cold_read_aligns() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("usac-transition.m4a");
    let file = path.to_str().unwrap();
    let asc = &[0xf9, 0x46, 0x23, 0x21, 0, 0];
    let fd = &[0x94, 0x80, 0x10, 0x49, 0xe3, 0x6c][..];
    // The TCX syntax is complete in isolation. Its predecessor bit claims
    // linear prediction even though the actual preceding channel is FD.
    let tcx = &[0xc6, 0x50, 0x00, 0x30, 0x0f, 0xd8][..];
    let source = analyzer_inputs::demo::build_mp4a_chunks(&[(asc, &[fd, tcx])], None);
    let at = source.windows(tcx.len()).position(|w| w == tcx).unwrap() * 8;
    std::fs::write(file, source).unwrap();
    let mut args = vec![
        "inspect",
        file,
        "--record",
        "2",
        "--layer",
        "unit",
        "--require-complete",
    ];
    let cold = json_status(&args, 0);
    assert_eq!(cold["coverage"]["complete"], true);
    args.push("--deep");
    let result = json_status(&args, 5);
    let rows = result["data"]["rows"].as_array().unwrap();
    let last = rows.iter().find(|r| r["name"] == "core_mode_last").unwrap();
    assert_eq!(last["span"]["media_bits"], json!([at + 11, at + 12]));
    assert_eq!(last["status"], "Invalid");
    assert!(!rows.iter().any(|r| r["name"] == "x_ac_dec"));
    assert!(
        !rows
            .iter()
            .any(|r| r["name"] == "byte_alignment" || r["name"] == "coded_data")
    );
    assert!(
        result["diagnostics"]
            .as_array()
            .unwrap()
            .iter()
            .any(|r| r["code"] == "syntax_diagnostic")
    );
}

#[cfg(feature = "deep-analysis")]
#[test]
fn deep_usac_inspection_can_replace_a_failed_cold_pre_roll() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("usac-cold-pre-roll.m4a");
    let file = path.to_str().unwrap();
    let asc = &[0xf9, 0x46, 0x23, 0x21, 0x1c, 0xc0, 0];
    // The actual predecessor is LPD. The embedded pre-roll contains FD
    // instead, so a cold read cannot validate the outer TCX transition.
    let previous = &[0xa3, 0x20, 0, 0x18, 0x07, 0xed, 0xfd, 0x80][..];
    let packet = &[
        0xc1, 0x20, 0x20, 0, 0xd1, 0x48, 1, 4, 0x9e, 0x36, 0xd1, 0x94, 0, 0x0c, 3, 0xf6,
    ][..];
    let next = &[0x23, 0x28, 0, 1, 0, 0xfd, 0x80][..];
    let source =
        analyzer_inputs::demo::build_mp4a_chunks(&[(asc, &[previous, packet, next])], None);
    let next_at = source.windows(next.len()).position(|w| w == next).unwrap() * 8;
    let at = source
        .windows(packet.len())
        .position(|w| w == packet)
        .unwrap()
        * 8;
    std::fs::write(file, source).unwrap();
    let mut args = vec![
        "inspect",
        file,
        "--record",
        "2",
        "--layer",
        "unit",
        "--require-complete",
    ];
    let cold = json_status(&args, 5);
    let rows = cold["data"]["rows"].as_array().unwrap();
    assert!(
        rows.iter()
            .any(|r| r["name"] == "core_mode_last" && r["status"] == "Invalid")
    );
    args.push("--deep");
    for layer in ["unit", "frame", "all"] {
        args[5] = layer;
        let result = json_status(&args, 0);
        assert_eq!(result["coverage"]["complete"], true);
        assert_eq!(result["data"]["trees"][0]["root_ok"], true);
        assert!(result["diagnostics"].as_array().unwrap().is_empty());
        let rows = result["data"]["rows"].as_array().unwrap();
        let last = rows.iter().find(|r| r["name"] == "core_mode_last").unwrap();
        assert_eq!(last["span"]["media_bits"], json!([at + 93, at + 94]));
        assert_eq!(last["status"], "Ok");
        assert!(rows.iter().any(
            |r| r["name"] == "qn_ext" && r["span"]["media_bits"] == json!([at + 125, at + 128])
        ));
        assert_eq!(result["coverage"]["unit_reads"], 1);
    }
    // A false corruption verdict on record 2 would cut the model here.
    args[3] = "3";
    args[5] = "unit";
    let result = json_status(&args, 0);
    assert_eq!(result["coverage"]["complete"], true);
    let rows = result["data"]["rows"].as_array().unwrap();
    assert!(rows.iter().any(|r| r["name"] == "byte_alignment"
        && r["span"]["media_bits"] == json!([next_at + 50, next_at + 56])));
}

#[test]
fn usac_acelp_pitch_survives_a_partial_fixed_codebook() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("acelp.m4a");
    let asc = &[0xf9, 0x4c, 0x26, 0x21, 0, 0];
    // 24 kHz core. The first subframe has pitch index 200 and a nonzero fixed codebook.
    // Its four sections precede all four ranks. Q0 LPC and long FAC follow.
    let mut au = [0; 171];
    au[..12].copy_from_slice(&[
        0xe8, 0x28, 0xc8, 0x0d, 0xd0, 0x3c, 0xc2, 0x27, 0x29, 0x3a, 0x87, 0x80,
    ]);
    au[162..169].copy_from_slice(&[7, 0xed, 0xfd, 0xbf, 0xb6, 0x11, 0x40]);
    let source = analyzer_inputs::demo::build_mp4a_chunks(&[(asc, &[&au, &au[..11]])], None);
    let at = source.windows(au.len()).position(|w| w == au).unwrap() * 8;
    std::fs::write(&file, source).unwrap();
    let inspect = |record, code| {
        json_status(
            &[
                "inspect",
                file.to_str().unwrap(),
                "--record",
                record,
                "--layer",
                "unit",
                "--limit",
                "4096",
                "--require-complete",
            ],
            code,
        )
    };
    let full = inspect("1", 0);
    assert_eq!(full["coverage"]["complete"], true);
    let rows = full["data"]["rows"].as_array().unwrap();
    let mut fields = rows.iter().filter(|r| {
        matches!(
            r["name"].as_str(),
            Some(
                "acb_index"
                    | "pitch_lag_quarters"
                    | "section"
                    | "rank"
                    | "index_value"
                    | "position"
                    | "amplitude"
            )
        )
    });
    for (name, value, start, end) in [
        ("acb_index", 200, 15, 24),
        ("pitch_lag_quarters", 520, 24, 24),
        ("section", 0, 25, 27),
        ("section", 1, 27, 29),
        ("section", 2, 29, 31),
        ("section", 3, 31, 33),
        ("rank", 10270, 33, 47),
        ("rank", 6212, 47, 61),
        ("rank", 14665, 61, 75),
        ("rank", 13583, 75, 89),
        ("index_value", 0x1ba0_7984_4e52_750f_i64, 89, 89),
        ("position", 44, 89, 89),
        ("amplitude", -1, 89, 89),
    ] {
        let row = fields.next().unwrap();
        assert_eq!(row["name"], name);
        assert_eq!(row["value"], value);
        assert_eq!(row["span"]["bits"], json!([start, end]));
        assert_eq!(row["span"]["media_bits"], json!([at + start, at + end]));
    }
    let second = rows
        .iter()
        .filter(|row| row["name"] == "pitch_lag_quarters")
        .nth(1)
        .unwrap();
    assert_eq!(second["value"], 488);
    assert_eq!(second["span"]["bits"], json!([102, 102]));
    for (key, expected, bit) in [
        ("mean_energy_db", 18.0, 15),
        ("pitch_gain", 0.012445, 96),
        ("innovation_correction", 0.215546, 96),
        ("innovation_gain", 2.670866, 96),
    ] {
        let row = rows.iter().find(|row| row["name"] == key).unwrap();
        assert!((row["value"].as_f64().unwrap() - expected).abs() < 1e-5);
        assert_eq!(row["span"]["bits"], json!([bit, bit]));
        assert_eq!(row["span"]["media_bits"], json!([at + bit, at + bit]));
    }
    let prediction: Vec<_> = rows
        .iter()
        .filter(|row| row["name"] == "lp_coefficient")
        .collect();
    assert_eq!(prediction.len(), 4 * 4 * 17);
    for (division, taps) in prediction.as_chunks::<{ 4 * 17 }>().0.iter().enumerate() {
        let bit = if division < 2 { 1335 } else { 1338 };
        assert_eq!(taps[0]["value"], 1.0);
        assert!((taps[1]["value"].as_f64().unwrap() + 0.557149).abs() < 0.0002);
        for row in taps {
            assert_eq!(row["span"]["bits"], json!([bit, bit]));
            assert_eq!(row["span"]["media_bits"], json!([at + bit, at + bit]));
        }
    }
    let partial = inspect("2", 5);
    let rows = partial["data"]["rows"].as_array().unwrap();
    assert!(
        rows.iter()
            .any(|r| r["name"] == "pitch_lag_quarters" && r["value"] == 520)
    );
    assert!(rows.iter().any(|r| r["name"] == "rank"
        && r["status"] == "Truncated"
        && r["span"]["bits"] == json!([75, 88])));
    assert!(!rows.iter().any(|r| matches!(
        r["name"].as_str(),
        Some(
            "index_value"
                | "pulse"
                | "pitch_gain"
                | "innovation_correction"
                | "innovation_gain"
                | "innovation_gain_unavailable"
        )
    )));
}

#[test]
fn usac_lpc_indices_and_derived_vectors_keep_separate_bit_ranges() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("lpc.m4a");
    let asc = &[0xf9, 0x46, 0x23, 0x21, 0, 0];
    // Independent TCX, LPC4, Q3 rank 467 and Q2 rank 90.
    let tcx = &[0xc6, 0x50, 0, 0x37, 0xd4, 0x1d, 0x35, 0xa0][..];
    let source = analyzer_inputs::demo::build_mp4a_chunks(&[(asc, &[tcx, &tcx[..7]])], None);
    let at = source.windows(tcx.len()).position(|w| w == tcx).unwrap() * 8;
    std::fs::write(&file, source).unwrap();
    let inspect = |record, code| {
        json_status(
            &[
                "inspect",
                file.to_str().unwrap(),
                "--record",
                record,
                "--layer",
                "unit",
                "--require-complete",
            ],
            code,
        )
    };
    let full = inspect("1", 0);
    assert_eq!(full["coverage"]["complete"], true);
    let rows = full["data"]["rows"].as_array().unwrap();
    let ranks: Vec<_> = rows
        .iter()
        .filter(|r| r["name"] == "code_book_index")
        .collect();
    assert_eq!(ranks.len(), 2);
    for (row, (rank, start, end)) in ranks.into_iter().zip([(467, 40, 52), (90, 52, 60)]) {
        assert_eq!(row["value"], rank);
        assert_eq!(row["span"]["bits"], json!([start, end]));
        assert_eq!(row["span"]["media_bits"], json!([at + start, at + end]));
    }
    let values: Vec<_> = rows.iter().filter(|r| r["name"] == "avq_value").collect();
    assert_eq!(values.len(), 16);
    let expected = [0, 2, 2, 2, 0, -2, 0, 0, -1, -1, 1, -1, 1, 1, 1, -1];
    for (i, (row, v)) in values.into_iter().zip(expected).enumerate() {
        let bit = if i < 8 { 52 } else { 60 };
        assert_eq!(row["value"], v);
        assert_eq!(row["span"]["bits"], json!([bit, bit]));
        assert_eq!(row["span"]["media_bits"], json!([at + bit, at + bit]));
    }
    let lines: Vec<_> = rows.iter().filter(|r| r["name"] == "lsf_hz").collect();
    assert_eq!(lines.len(), 16);
    for (line, value) in [(0, 274.7571), (7, 2987.4412), (8, 3194.082), (15, 5846.653)] {
        let row = lines[line];
        assert!((row["value"].as_f64().unwrap() - value).abs() < 0.002);
        assert_eq!(row["span"]["bits"], json!([60, 60]));
        assert_eq!(row["span"]["media_bits"], json!([at + 60, at + 60]));
    }
    let partial = inspect("2", 5);
    let rows = partial["data"]["rows"].as_array().unwrap();
    assert!(!rows.iter().any(|r| r["name"] == "lsf_hz"));
    assert!(
        rows.iter()
            .any(|r| r["name"] == "code_book_index" && r["status"] == "Truncated")
    );
    assert_eq!(rows.iter().filter(|r| r["name"] == "avq_value").count(), 8);
}

#[test]
fn usac_alignment_is_complete_but_unresolved_spectra_stay_partial_without_a_decoder() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("usac.m4a");
    for (first, id) in [(true, "1"), (false, "4")] {
        let source = analyzer_inputs::demo::build_switching_audio_mp4(first);
        let prefix = [
            0xc1, 0xe0, 0x20, 0x01, 0x96, 0x32, 0x80, 0x01, 0x80, 0x7e, 0xc3, 0x28, 0x00, 0x18,
            0x07, 0xec, 0x00, 0xc8, 0x00, 0x01, 0x04, 0x9e, 0x36, 0xcb, 0x60, 0x00, 0x00,
        ];
        let at = source
            .windows(prefix.len())
            .position(|w| w == prefix)
            .unwrap()
            * 8;
        std::fs::write(&file, &source).unwrap();
        let read = |code| {
            json_status(
                &[
                    "inspect",
                    file.to_str().unwrap(),
                    "--record",
                    id,
                    "--layer",
                    "unit",
                    "--require-complete",
                ],
                code,
            )
        };
        let result = read(0);
        assert_eq!(result["coverage"]["complete"], true);
        assert!(result["diagnostics"].as_array().unwrap().is_empty());
        let tree = &result["data"]["trees"][0];
        assert_eq!(tree["root_ok"], true);
        assert_eq!(tree["opaque_ranges"], 0);
        let rows = result["data"]["rows"].as_array().unwrap();
        let alignment: Vec<_> = rows
            .iter()
            .filter(|r| r["name"] == "byte_alignment")
            .map(|r| &r["span"]["bits"])
            .collect();
        assert_eq!(alignment, [&json!([127, 131]), &json!([213, 216])]);
        let count = rows
            .iter()
            .find(|r| r["name"] == "num_pre_roll_frames")
            .unwrap();
        assert_eq!(count["value"], 1);
        let modes: Vec<_> = rows.iter().filter(|r| r["name"] == "core_mode").collect();
        assert_eq!(modes.len(), 4);
        for (row, bit) in modes.into_iter().zip([37, 38, 131, 132]) {
            assert_eq!(row["span"]["bits"], json!([bit, bit + 1]));
            assert_eq!(row["span"]["media_bits"], json!([at + bit, at + bit + 1]));
        }
        let gains = rows
            .iter()
            .filter(|r| r["name"] == "global_gain")
            .collect::<Vec<_>>();
        assert_eq!(gains.len(), 4);
        for (row, (value, start, end)) in
            gains
                .into_iter()
                .zip([(0, 53, 60), (0, 97, 104), (100, 135, 143), (91, 187, 195)])
        {
            assert_eq!(row["value"], value);
            assert_eq!(row["span"]["bits"], json!([start, end]));
            assert_eq!(row["span"]["media_bits"], json!([at + start, at + end]));
        }
        let finishes = rows
            .iter()
            .filter(|r| r["name"] == "arith_finish")
            .collect::<Vec<_>>();
        assert_eq!(finishes.len(), 3);
        for (row, start) in finishes.into_iter().zip([63, 107, 181]) {
            assert_eq!(row["span"]["bits"], json!([start, start + 2]));
            assert_eq!(
                row["span"]["media_bits"],
                json!([at + start, at + start + 2])
            );
        }
        let coefficients: Vec<_> = rows
            .iter()
            .filter(|r| r["name"] == "x_ac_dec")
            .map(|r| r["value"].as_i64().unwrap())
            .collect();
        assert_eq!(coefficients, [-13, 5, 2]);
        for (field, start, end) in [
            ("acelp_core_mode", 39, 42),
            ("lpd_mode", 42, 47),
            ("core_mode_last", 48, 49),
            ("fac_data_present", 49, 50),
            ("lpc_first_approximation_index", 65, 73),
        ] {
            let row = rows.iter().find(|r| r["name"] == field).unwrap();
            assert_eq!(row["span"]["bits"], json!([start, end]));
            assert_eq!(row["span"]["media_bits"], json!([at + start, at + end]));
        }
        // A dependent FD sample without a preceding model is inspectable.
        // Keep the sample size and mdat coordinates fixed.
        let mut cold = source.to_vec();
        let sample = &mut cold[at / 8..at / 8 + prefix.len()];
        sample.fill(0);
        sample[..10].copy_from_slice(&[0x01, 0x90, 0x00, 0x02, 0xfa, 0x2e, 0x32, 0x80, 0x00, 0x00]);
        std::fs::write(&file, cold).unwrap();
        let result = read(5);
        assert_eq!(result["data"]["trees"][0]["root_ok"], true);
        assert_eq!(result["diagnostics"][0]["code"], "opaque_payload");
        let rows = result["data"]["rows"].as_array().unwrap();
        let missing = rows
            .iter()
            .find(|r| r["name"] == "previous_window_missing")
            .unwrap();
        assert_eq!(missing["value"], true);
        assert!(!rows.iter().any(|r| r["name"] == "x_ac_dec"));
        let tail = rows.iter().find(|r| r["name"] == "coded_data").unwrap();
        assert_eq!(tail["span"]["bits"], json!([32, prefix.len() * 8]));
        assert_eq!(
            tail["span"]["media_bits"],
            json!([at + 32, at + prefix.len() * 8])
        );

        // Increase the payload length beyond the containing packet.
        let mut broken = source.to_vec();
        broken[at / 8] |= 0x1f;
        std::fs::write(&file, &broken).unwrap();
        let result = read(5);
        let diagnostics = result["diagnostics"].as_array().unwrap();
        for code in ["parse_error", "syntax_diagnostic"] {
            assert!(diagnostics.iter().any(|d| d["code"] == code), "{result}");
        }
        assert!(!diagnostics.iter().any(|d| d["code"] == "opaque_payload"));
        assert_eq!(result["data"]["trees"][0]["root_ok"], false);
    }
}

#[cfg(feature = "deep-analysis")]
#[test]
fn ld_mps_keeps_original_bit_coordinates_and_reports_incomplete_smoothing() {
    let file = "../decode/tests/aac-eld-ld-mps.mp4";
    let read = |record: &str| {
        json_status(
            &[
                "inspect",
                file,
                "--record",
                record,
                "--layer",
                "unit",
                "--deep",
                "--require-complete",
            ],
            5,
        )
    };
    let first = read("1");
    assert_eq!(first["diagnostics"][0]["code"], "syntax_diagnostic");
    let tree = &first["data"]["trees"][0];
    assert_eq!(tree["opaque_ranges"], 1);
    assert_eq!(tree["omitted_ranges"], 0);
    let rows = first["data"]["rows"].as_array().unwrap();
    let segment = rows.iter().find(|r| r["name"] == "anc_start_stop").unwrap();
    assert_eq!(segment["value"], 3);
    assert_eq!(segment["span"]["bits"], json!([85, 87]));
    assert_eq!(segment["span"]["media_bits"], json!([32853, 32855]));
    let raw = rows.iter().find(|r| r["opaque"] == true).unwrap();
    assert_eq!(raw["name"], "spatial_payload");
    assert_eq!(raw["span"]["bits"], json!([102, 103]));
    // With zero remaining bits no opaque range can stand in for the diagnostic.
    let empty = read("13");
    assert_eq!(empty["diagnostics"][0]["code"], "syntax_diagnostic");
    assert_eq!(empty["data"]["trees"][0]["opaque_ranges"], 0);
    let modes = rows
        .iter()
        .filter(|r| r["name"] == "bs_data_mode")
        .collect::<Vec<_>>();
    assert_eq!(modes.len(), 2);
    assert_eq!(modes[0]["span"]["bits"], json!([90, 92]));
    assert_eq!(modes[1]["span"]["bits"], json!([92, 94]));
    let variable = json_status(
        &[
            "inspect",
            file,
            "--record",
            "2",
            "--layer",
            "unit",
            "--deep",
            "--path",
            "bs_param_slot",
            "--require-complete",
        ],
        0,
    );
    let slots = variable["data"]["rows"].as_array().unwrap();
    assert_eq!(slots.len(), 2);
    assert_eq!(slots[0]["value"], 1);
    assert_eq!(slots[1]["value"], 15);
    assert_eq!(slots[1]["span"]["media_bits"], json!([36638, 36642]));
    assert!(
        rows.iter()
            .any(|r| r["name"] == "missing_reference" && r["value"] == true)
    );
    let dependent = json_status(
        &[
            "inspect",
            file,
            "--record",
            "3",
            "--layer",
            "unit",
            "--deep",
            "--path",
            "ott_cld.resolved_set[0].band[2].index",
            "--require-complete",
        ],
        0,
    );
    let index = &dependent["data"]["rows"][0];
    assert_eq!(index["value"], -14);
    assert_eq!(index["coding"], "Computed");
    assert_eq!(index["span"]["effective_bits"], 0);
    assert_eq!(index["span"]["bits"], json!([897, 897]));
}

#[cfg(feature = "deep-analysis")]
#[test]
fn mp3_reservoir_attachment_keeps_a_local_coordinate_system() {
    let file = "../decode/tests/audio.mp4";
    let result = report(&[
        "inspect", file, "--record", "1", "--layer", "unit", "--deep", "--limit", "1",
    ]);
    let parent = &result["data"]["trees"][0];
    let child = &result["data"]["trees"][1];
    assert_eq!(child["attachment"]["label"], "Layer III main data");
    assert_eq!(child["attachment"]["domain"], "decoded");
    let rows = report(&[
        "inspect",
        file,
        "--record",
        "1",
        "--layer",
        "unit",
        "--deep",
        "--cursor",
        &parent["nodes"].to_string(),
        "--limit",
        "2",
    ]);
    assert_eq!(rows["data"]["rows"][0]["tree"], 1);
    assert!(rows["data"]["rows"][0]["span"]["media_bits"].is_null());
}

#[cfg(feature = "deep-analysis")]
#[test]
fn deep_eac3_paths_resolve_the_selected_programmes_dependent_block() {
    let file = "../decode/tests/programs.eac3";
    let path = "substreams.frame[3].syncframe.body.bits.audblk[1]";
    let out = report(&[
        "inspect", file, "--record", "0", "--layer", "unit", "--deep", "--path", path, "--depth",
        "0",
    ]);
    let row = &out["data"]["rows"][0];
    assert_eq!(row["name"], "audblk");
    assert_eq!(row["span"]["bits"], json!([7422, 7881]));
    assert_eq!(out["coverage"]["unit_reads"], 1);
    let sample = report(&[
        "audio",
        "sample",
        file,
        "--record",
        "0",
        "--program",
        "1",
        "--with-dependents",
        "--channel",
        "2",
        "--sample",
        "398",
    ]);
    let source = &sample["data"]["rows"][0]["sources"][0];
    assert_eq!(source["record"], 0);
    let bits = &source["media_bits"];
    assert_eq!(
        row["span"]["media_bits"],
        json!([bits["start"], bits["end"]])
    );
}

#[cfg(feature = "deep-analysis")]
#[test]
fn flac_rows_can_be_read_by_bit_or_nested_index_in_both_layers() {
    let file = "../decode/tests/flac-rows.mp4";
    for layer in ["frame", "unit"] {
        for (path, start, reads) in [
            ("partitions[0].sample[66].values", 171, 2),
            ("partitions[1].sample[192].values", 329, 2),
            ("partitions[64].sample[8260].values", 10_175, 3),
            ("partitions[127].sample[16383].values", 20_083, 3),
        ] {
            let args = ["inspect", file, "--record", "1", "--layer", layer, "--deep"];
            let read = |extra: &[&str]| report(&[&args[..], extra].concat());
            let by_bit = read(&[
                "--byte",
                &(start / 8).to_string(),
                "--bit",
                &(start % 8).to_string(),
            ]);
            let exact = format!("subframes[0].samples.residual.{path}");
            let by_path = read(&["--path", &exact, "--depth", "0"]);
            for (r, total) in [(&by_bit, 1), (&by_path, reads)] {
                assert_eq!(r["coverage"]["unit_reads"], total, "{layer} {path}");
                let rows = r["data"]["rows"].as_array().unwrap();
                assert_eq!(rows.len(), 1, "{layer} {path}");
                assert!(rows[0]["path"].as_str().unwrap().ends_with(path));
                assert_eq!(rows[0]["span"]["bits"], json!([start, start + 1]));
                assert_eq!(rows[0]["value"], 0);
            }
        }
    }
}

#[cfg(feature = "deep-analysis")]
#[test]
fn flac_rows_follow_both_channels_and_the_selected_track_even_on_crc_failure() {
    let original = "../decode/tests/flac-rows.mp4";
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bad.mp4");
    let mut bytes = std::fs::read(original).unwrap();
    *bytes.last_mut().unwrap() ^= 1;
    std::fs::write(&path, bytes).unwrap();
    for (file, damaged) in [(original, false), (path.to_str().unwrap(), true)] {
        for record in ["1", "3"] {
            let result = report(&[
                "inspect",
                file,
                "--record",
                record,
                "--layer",
                "unit",
                "--deep",
                "--path",
                "partitions[127].sample[16383].values",
                "--depth",
                "0",
            ]);
            assert_eq!(result["coverage"]["unit_reads"], 3);
            let rows = result["data"]["rows"].as_array().unwrap();
            assert_eq!(rows.len(), 2);
            for (ch, bit) in [20_083, 40_119].into_iter().enumerate() {
                assert!(
                    rows[ch]["path"]
                        .as_str()
                        .unwrap()
                        .contains(&format!("subframes[{ch}]."))
                );
                assert_eq!(rows[ch]["span"]["bits"], json!([bit, bit + 1]));
            }
            let diagnostics = result["diagnostics"].as_array().unwrap();
            assert_eq!(
                diagnostics.iter().any(|d| d["code"] == "corrupted"),
                damaged
            );
            assert!(
                !diagnostics
                    .iter()
                    .any(|d| d["code"] == "unit_attach_failed"
                        || d["code"] == "unit_page_incomplete")
            );
        }
    }
}

#[cfg(feature = "deep-analysis")]
#[test]
fn flac_outer_sample_index_does_not_open_a_second_inner_page() {
    for channel in [0, 1] {
        let path = format!(
            "sample[3].mp4_sample.sample_data.flac_frame.encoded.body.subframes[{channel}].samples.residual.partitions[0].sample[120].values"
        );
        let result = report(&[
            "inspect",
            "../decode/tests/flac-rows.mp4",
            "--packet",
            "3",
            "--expand",
            "box_payload.mdat.data.sample[3].mp4_sample",
            "--deep",
            "--path",
            &path,
            "--depth",
            "0",
        ]);
        assert_eq!(result["coverage"]["unit_reads"], 2);
        let rows = result["data"]["rows"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0]["path"].as_str().unwrap().ends_with(&path));
        assert!(
            !result["diagnostics"]
                .as_array()
                .unwrap()
                .iter()
                .any(|d| d["code"] == "unit_page_incomplete")
        );
    }
}

#[cfg(feature = "deep-analysis")]
#[test]
fn indexed_paths_replay_folded_groups_without_guessing_a_byte() {
    let vp8 = "../decode/tests/vp8.ivf";
    let args = ["inspect", vp8, "--record", "0", "--layer", "unit", "--deep"];
    let read = |path: &str, extra: &[&str]| {
        let mut cmd = args.to_vec();
        cmd.extend(["--path", path, "--depth", "0"]);
        cmd.extend_from_slice(extra);
        report(&cmd)
    };
    // The default page contains control data for [8] but only the first
    // token macroblock. A suffix lookup must not lose the second occurrence.
    let both = read("macroblock[8]", &[]);
    let hits = both["data"]["rows"].as_array().unwrap();
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0]["span"]["bits"], json!([1950, 1956]));
    assert_eq!(hits[1]["span"]["bits"], json!([8743, 8764]));
    assert_eq!(both["coverage"]["unit_reads"], 2);
    // A zero-bit arithmetic decision can be found by group, independently
    // of the lookahead byte of the partition.
    let path = "token_partition[0].symbols.macroblock[8].transform[24].more_coefficients";
    let group = read(path, &[]);
    let located = read(path, &["--byte", "1021"]);
    assert_eq!(located["coverage"]["unit_reads"], 1);
    assert_eq!(group["coverage"]["unit_reads"], 2);
    let value = &group["data"]["rows"][0];
    assert_eq!(value["value"], false);
    assert_eq!(value["span"]["media_bits"], json!([9095, 9095]));
    for key in ["path", "value", "span", "coding"] {
        assert_eq!(value[key], located["data"]["rows"][0][key]);
    }
    assert_eq!(read("macroblock[0]", &[])["coverage"]["unit_reads"], 1);
    assert_eq!(
        read("control_partition.symbols.macroblock[8]", &[])["coverage"]["unit_reads"],
        1
    );
    let all = report(&[
        "inspect", vp8, "--record", "0", "--deep", "--layer", "all", "--path", path,
    ]);
    assert_eq!(all["coverage"]["unit_reads"], 2);
    assert!(all["data"]["rows"].as_array().unwrap().len() >= 2);
    // Two VP9 pictures in one record have different partition lengths.
    // Page one is sufficient for only one of the two requested superblocks.
    let vp9 = report(&[
        "inspect",
        VP9,
        "--record",
        "1",
        "--deep",
        "--layer",
        "unit",
        "--path",
        "superblock[3]",
        "--depth",
        "0",
    ]);
    assert_eq!(vp9["coverage"]["unit_reads"], 3);
    assert_eq!(
        vp9["data"]["rows"][0]["span"]["media_bits"],
        json!([30710, 32774])
    );
    assert_eq!(
        vp9["data"]["rows"][1]["span"]["media_bits"],
        json!([34085, 34382])
    );
    let diff = report(&[
        "compare",
        "fields",
        vp8,
        "--left-record",
        "0",
        "--right-record",
        "0",
        "--deep",
        "--layer",
        "unit",
        "--path",
        path,
    ]);
    assert_eq!(diff["data"]["counts"]["equal"], 1);
    assert_eq!(diff["data"]["rows"][0]["left"]["span"], value["span"]);
}

#[test]
fn hdr_inspection_distinguishes_unknown_content_and_broken_syntax_from_framing() {
    // Insert complete metadata OBUs after the first sequence header of this
    // IVF sample. The last CLL message remains readable in every case.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("hdr.ivf");
    let original = include_bytes!("../../../decode/tests/av1-10.ivf");
    let cll = [0x2a, 6, 1, 3, 0xe8, 1, 0x90, 0x80];
    for (prefix, reason) in [
        (&[][..], None),
        (&[0x2a, 1, 5], Some("syntax_diagnostic")),
        (&[0x2a, 2, 5, 0], Some("syntax_diagnostic")),
        (
            &[0x2a, 6, 4, 0xff, 0x42, 0xfc, 0x12, 0x80],
            Some("opaque_payload"),
        ),
        (
            &[0x2a, 8, 4, 0xb5, 0, 0x3c, 0, 1, 4, 0x80],
            Some("syntax_diagnostic"),
        ),
    ] {
        let mut file = original.to_vec();
        let size = u32::from_le_bytes(file[32..36].try_into().unwrap());
        let added = (prefix.len() + cll.len()) as u32;
        file[32..36].copy_from_slice(&(size + added).to_le_bytes());
        file.splice(58..58, prefix.iter().chain(&cll).copied());
        std::fs::write(&path, file).unwrap();
        let result = json_status(
            &[
                "inspect",
                path.to_str().unwrap(),
                "--record",
                "0",
                "--layer",
                "unit",
                "--require-complete",
            ],
            if reason.is_some() { 5 } else { 0 },
        );
        let rows = result["data"]["rows"].as_array().unwrap();
        let node = rows.iter().find(|r| r["name"] == "max_cll").unwrap();
        assert_eq!(node["value"], 1000);
        assert_eq!(node["unit"], "cd/m²");
        let start = (58 + prefix.len() + 3) * 8;
        assert_eq!(node["span"]["media_bits"], json!([start, start + 16]));
        assert_eq!(node["opaque"], false);
        if let Some(reason) = reason {
            assert_eq!(result["diagnostics"][0]["code"], reason);
            if reason == "opaque_payload" {
                let raw = rows.iter().find(|r| r["opaque"] == true).unwrap();
                assert_eq!(raw["span"]["effective_bits"], 16);
                let tree = &result["data"]["trees"][raw["tree"].as_u64().unwrap() as usize];
                assert_eq!(tree["opaque_ranges"], 1);
                assert_eq!(tree["root_ok"], true);
                assert_eq!(tree["omitted_ranges"], 0);
                assert_eq!(tree["budget_exhausted"], false);
            } else {
                let (name, status) = match prefix {
                    [0x2a, 1, 5] => ("trailing_one_bit", "Truncated"),
                    [0x2a, 2, 5, 0] => ("trailing_one_bit", "Invalid"),
                    _ => ("application_version", "Truncated"),
                };
                assert!(
                    rows.iter()
                        .any(|r| r["name"] == name && r["status"] == status)
                );
            }
        } else {
            assert!(result["diagnostics"].as_array().unwrap().is_empty());
        }
    }
}
