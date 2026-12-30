use super::*;

#[test]
fn compatibility_versions_share_the_same_thresholds_for_both_playlist_types() {
    use wire_codec::{ValueKey, ValueStatus};

    let master = MasterPlaylist::F
        .version
        .descriptor()
        .semantics
        .values
        .unwrap();
    let media = MediaPlaylist::F
        .version
        .descriptor()
        .semantics
        .values
        .unwrap();
    assert_eq!(master, media);
    assert_eq!(master.entries().len(), 13);
    for version in 1..=13 {
        let row = master.lookup(version).unwrap();
        assert_eq!(row.key, ValueKey::Exact(version));
        assert_eq!(row.status, ValueStatus::Assigned);
    }
    for (raw, body, expected) in [
        ("07", "#EXT-X-STREAM-INF:BANDWIDTH=1\nv.m3u8", Some(7)),
        ("13", "#EXT-X-TARGETDURATION:1", Some(13)),
        ("14", "#EXT-X-TARGETDURATION:1", None),
    ] {
        let source = format!("#EXTM3U\n#EXT-X-VERSION:{raw}\n{body}\n");
        let report = HlsPlaylist::inspect_text(&source);
        assert_eq!(report.parsed.unwrap(), parse_playlist(&source).unwrap());
        let node = report.tree.find_by_path("version").unwrap();
        assert_eq!(&source[node.span.byte_range()], raw);
        assert_eq!(
            node.value_info().map(|row| row.key),
            expected.map(ValueKey::Exact)
        );
    }
}

#[test]
fn method_assignments_are_independent_of_key_support_and_extension_tokens() {
    use hls_formats::types::{EncryptionKey, KeyMethod};
    use wire_codec::{InspectLabel, ValueDomain, ValueKey, ValueStatus};

    for (token, expected) in [
        ("NONE", KeyMethod::None),
        ("AES-128", KeyMethod::Aes128),
        ("SAMPLE-AES", KeyMethod::SampleAes),
        ("SAMPLE-AES-CTR", KeyMethod::SampleAesCtr),
        ("AES-256-GCM", KeyMethod::Other("AES-256-GCM".into())),
    ] {
        let uri = if token == "NONE" { "" } else { ",URI=\"key\"" };
        let input = format!("#EXT-X-KEY:METHOD={token}{uri}");
        let report = EncryptionKey::inspect_text(&input);
        assert_eq!(report.parsed.unwrap().method, expected);
        let node = report.tree.find_by_path("method").unwrap();
        assert_eq!(&input[node.span.byte_range()], token);
        assert_eq!(node.desc.semantics.domain, Some(ValueDomain::Code));
        let row = node.value_info().unwrap();
        assert_eq!(row.key, ValueKey::Text(token));
        assert_eq!(row.status, ValueStatus::Assigned);
        assert_eq!(expected.value_info(), Some(row));
        assert!(
            node.semantics()
                .refs()
                .any(|r| { r.spec == &media_standards::HLS_2ND_22 && r.clause == Some("4.4.4.4") })
        );
    }

    let input = r#"#EXT-X-KEY:METHOD=SAMPLE-AES-C,URI="key",KEYFORMAT="identity",IV=0x01,X-NEW=7"#;
    let report = EncryptionKey::inspect_text(input);
    let key = report.parsed.unwrap();
    assert_eq!(key.method, KeyMethod::Other("SAMPLE-AES-C".into()));
    assert!(key.method.value_info().is_none());
    assert!(
        report
            .tree
            .find_by_path("method")
            .unwrap()
            .value_info()
            .is_none()
    );
    let format = report.tree.find_by_path("keyformat").unwrap();
    assert_eq!(&input[format.span.byte_range()], "\"identity\"");
    assert_eq!(format.value_info().unwrap().label, "identity");
    let iv = report.tree.find_by_path("iv").unwrap();
    assert_eq!(iv.desc.semantics.domain, Some(ValueDomain::Bytes));
    assert!(
        report
            .tree
            .find_by_path("unknown_attribute[0]")
            .unwrap()
            .is_opaque()
    );
    assert_eq!(report.tree.coverage().opaque_ranges, 1);

    let bad = EncryptionKey::inspect_text("METHOD=AES-128,URI=\"k\",KEYFORMAT=identity");
    assert!(bad.parsed.is_err());
    let format = bad.tree.find_by_path("keyformat").unwrap();
    assert_eq!(format.status, NodeStatus::Invalid);
    assert!(format.value_info().is_none());
}

#[test]
fn audio_channels_remain_quoted_and_traceable_on_muxed_renditions() {
    use wire_codec::BitHit;

    let input = "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"主音轨\",CHANNELS=\"6\"\n\
        #EXT-X-STREAM-INF:BANDWIDTH=320000,CODECS=\"ac-3\",AUDIO=\"a\"\nmain.m3u8\n";
    for value in ["6", "16/JOC"] {
        let text = input.replace("\"6\"", &format!("\"{value}\""));
        let master = MasterPlaylist::parse(&text).unwrap();
        assert_eq!(master.media[0].channels.as_deref(), Some(value));
        assert!(master.media[0].uri.is_none());
        for wire in [text, master.try_to_m3u8().unwrap()] {
            let report = HlsPlaylist::inspect_text(&wire);
            assert_eq!(report.parsed.unwrap(), HlsPlaylist::Master(master.clone()));
            let node = report
                .tree
                .find_by_path("media_rendition[0].channels")
                .unwrap();
            assert_eq!(&wire[node.span.byte_range()], format!("\"{value}\""));
            assert_eq!(
                report.tree.node_at_bit(node.span.start),
                BitHit::Node(node.id)
            );
        }
    }
    for token in ["6", "\"0\"", "\"bad/JOC\"", "\"\""] {
        let bad = input.replace("\"6\"", token);
        let report = HlsPlaylist::inspect_text(&bad);
        let node = report
            .tree
            .find_by_path("media_rendition[0].channels")
            .unwrap();
        assert_eq!(node.status, NodeStatus::Invalid);
        assert_eq!(&bad[node.span.byte_range()], token);
        for error in [
            report.parsed.unwrap_err(),
            parse_playlist(&bad).unwrap_err(),
        ] {
            let offset = match error {
                HlsFormatError::InvalidAttribute { byte_offset, .. } if token == "6" => byte_offset,
                HlsFormatError::InvalidNumber {
                    context: "CHANNELS",
                    byte_offset,
                    ..
                } if token != "6" => byte_offset,
                other => panic!("unexpected CHANNELS error: {other:?}"),
            };
            assert_eq!(offset, Some(node.span.byte_range().start));
        }
    }
}

#[test]
fn text_inspect_master_and_ll_hls_media_playlists_record_exact_spans() {
    let master_m3u8 = "\
#EXTM3U
#EXT-X-VERSION:7
#EXT-X-INDEPENDENT-SEGMENTS
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"audio\",NAME=\"Main\",URI=\"audio/index.m3u8\"
#EXT-X-STREAM-INF:BANDWIDTH=2400000,RESOLUTION=1280x720,CODECS=\"avc1.64001f,mp4a.40.2\"
layers/high/index.m3u8
";
    let report = HlsPlaylist::inspect_text(master_m3u8);
    assert!(report.is_ok(), "tree:\n{}", report.tree);
    assert_eq!(report.parsed.unwrap(), parse_playlist(master_m3u8).unwrap());

    let span_slice = |path: &str| -> &str {
        let node = report
            .tree
            .find_by_path(path)
            .unwrap_or_else(|| panic!("missing syntax path `{path}` in:\n{}", report.tree));
        &master_m3u8[node.span.byte_range()]
    };

    assert_eq!(span_slice("header"), "#EXTM3U");
    assert_eq!(span_slice("media_rendition[0].media_type"), "AUDIO");
    assert_eq!(span_slice("variant[0].bandwidth"), "2400000");
    assert_eq!(span_slice("variant[0].resolution.width"), "1280");
    assert_eq!(span_slice("variant[0].resolution.height"), "720");
    assert_eq!(span_slice("variant[0].uri"), "layers/high/index.m3u8");

    let media_m3u8 = "\
#EXTM3U
#EXT-X-VERSION:9
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:10
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=0.75
#EXT-X-PART-INF:PART-TARGET=0.25
#EXT-X-MAP:URI=\"init.mp4\",BYTERANGE=\"720@0\"
#EXT-X-PART:DURATION=0.25,URI=\"part_10_0.m4s\",INDEPENDENT=YES
#EXT-X-BYTERANGE:12345@0
#EXTINF:2.0,seg10
seg_10.m4s
#EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"part_11_0.m4s\"
#EXT-X-RENDITION-REPORT:URI=\"../low/index.m3u8\",LAST-MSN=10,LAST-PART=0
";
    let media_report = HlsPlaylist::inspect_text(media_m3u8);
    assert!(media_report.is_ok(), "tree:\n{}", media_report.tree);
    assert_eq!(
        media_report.parsed.unwrap(),
        parse_playlist(media_m3u8).unwrap()
    );

    let media_slice = |path: &str| -> &str {
        let node = media_report
            .tree
            .find_by_path(path)
            .unwrap_or_else(|| panic!("missing syntax path `{path}` in:\n{}", media_report.tree));
        &media_m3u8[node.span.byte_range()]
    };

    assert_eq!(media_slice("part_inf.part_target"), "0.25");
    assert_eq!(media_slice("segment[0].init_map.byte_range.length"), "720");
    assert_eq!(media_slice("segment[0].init_map.byte_range.offset"), "0");
    assert_eq!(
        media_slice("segment[0].partial_segment[0].duration"),
        "0.25"
    );
    assert_eq!(media_slice("segment[0].byte_range.length"), "12345");
    assert_eq!(media_slice("segment[0].byte_range.offset"), "0");
    assert_eq!(media_slice("segment[0].duration"), "2.0");
    assert_eq!(media_slice("segment[0].title"), "seg10");
    assert_eq!(media_slice("segment[0].uri"), "seg_10.m4s");
    assert_eq!(media_slice("rendition_report[0].last_msn"), "10");
}

#[test]
fn playlist_nodes_use_their_owning_model_descriptors() {
    let master = HlsPlaylist::inspect_text(
        "#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"main\"\n#EXT-X-STREAM-INF:BANDWIDTH=1\nv\n",
    );
    for (path, field) in [
        ("media_rendition[0]", MasterPlaylist::F.media),
        ("variant[0]", MasterPlaylist::F.variants),
    ] {
        assert!(std::ptr::eq(
            master.tree.find_by_path(path).unwrap().desc,
            field.descriptor()
        ));
    }
    let media = HlsPlaylist::inspect_text(
        "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-DISCONTINUITY\n#EXT-X-PART:DURATION=1,URI=\"p\"\n#EXTINF:1,\ns\n#EXT-X-ENDLIST\n",
    );
    for (path, field) in [
        ("target_duration", MediaPlaylist::F.target_duration),
        ("discontinuity", MediaSegment::F.discontinuity),
        ("partial_segment[0]", MediaSegment::F.parts),
        ("segment[0]", MediaPlaylist::F.segments),
        ("end_list", MediaPlaylist::F.end_list),
    ] {
        assert!(std::ptr::eq(
            media.tree.find_by_path(path).unwrap().desc,
            field.descriptor()
        ));
    }
    assert_eq!(
        MediaPlaylist::F.target_duration.descriptor().unit,
        Some("s")
    );
}

#[test]
fn uri_records_keep_their_spans_and_clear_only_committed_segment_state() {
    let input = concat!(
        "\u{feff}#EXTM3U\r\n#EXT-X-VERSION:9\r\n#EXT-X-TARGETDURATION:2\r\n",
        "#EXT-X-MEDIA-SEQUENCE:7\r\n#EXT-X-SKIP:SKIPPED-SEGMENTS=2\r\n",
        "#EXT-X-PART:URI=\"片,一\",DURATION=0.25,X-ONE=\"a,b\",X-TWO=2\r\n",
        "#EXTINF:2,片名\r\n#EXT-X-BYTERANGE:8@0\r\n# encoder\r\n",
        "#EXT-X-DISCONTINUITY\r\n#EXT-X-MAP:URI=\"a\"\r\n片段.m4s\r\n",
        "#EXTINF:1,\r\nnext.m4s\r\n#EXT-X-DISCONTINUITY\r\n#EXT-X-MAP:URI=\"b\"",
    );
    let report = HlsPlaylist::inspect_text(input);
    let plain = parse_playlist(input).unwrap();
    assert_eq!(report.parsed.unwrap(), plain);
    let HlsPlaylist::Media(media) = plain else {
        panic!("expected media")
    };
    let [a, b] = media.segments.as_slice() else {
        panic!("expected two segments")
    };
    assert_eq!((a.sequence, b.sequence), (9, 10));
    assert_eq!(a.parts[0].uri, "片,一");
    assert!(a.discontinuity && a.byte_range.is_some());
    assert_eq!(a.init_map.as_ref().unwrap().uri, "a");
    assert!(
        b.parts.is_empty() && b.init_map.is_none() && !b.discontinuity && b.byte_range.is_none()
    );
    assert_eq!(media.trailing_init_map.as_ref().unwrap().uri, "b");
    assert!(media.trailing_discontinuity);
    for (path, raw) in [
        ("segment[0].title", "片名"),
        ("segment[0].uri", "片段.m4s"),
        ("segment[1].uri", "next.m4s"),
        ("partial_segment[0].unknown_attribute[0]", "X-ONE=\"a,b\""),
        ("partial_segment[0].unknown_attribute[1]", "X-TWO=2"),
        ("byte_range.length", "8"),
        ("comment[0]", "# encoder"),
    ] {
        let node = report
            .tree
            .find_by_path(path)
            .unwrap_or_else(|| panic!("{path}"));
        assert_eq!(&input[node.span.byte_range()], raw);
    }
}

#[test]
fn incomplete_uri_records_report_the_original_tag_or_invalid_value() {
    for (raw, path, expected) in [
        (
            "#EXT-X-STREAM-INF:BANDWIDTH=bad\n# encoder\n",
            "variant[0].bandwidth",
            "bad",
        ),
        (
            "#EXT-X-STREAM-INF:BANDWIDTH=1\n#EXT-X-VERSION:8\nv",
            "variant[0]",
            "#EXT-X-STREAM-INF:BANDWIDTH=1",
        ),
        ("#EXTINF:bad,\n#EXT-X-ENDLIST", "segment[0].duration", "bad"),
        (
            "#EXTINF:1,\n#EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"p\"",
            "segment[0]",
            "#EXTINF:1,",
        ),
        (
            "#EXTINF:1,\n#EXT-X-RENDITION-REPORT:URI=\"r\"",
            "segment[0]",
            "#EXTINF:1,",
        ),
        (
            "#EXT-X-MAP:URI=\"a\",URI=\"b\"",
            "init_map.unknown_attribute",
            "URI=\"b\"",
        ),
    ] {
        let input = format!("#EXTM3U\n{raw}");
        let report = HlsPlaylist::inspect_text(&input);
        assert_eq!(
            report.parsed.unwrap_err().to_string(),
            parse_playlist(&input).unwrap_err().to_string()
        );
        let node = report
            .tree
            .find_by_path(path)
            .unwrap_or_else(|| panic!("{path}"));
        assert_eq!(&input[node.span.byte_range()], expected);
        assert!(!report.tree.diagnostics.is_empty());
    }
}

#[test]
fn private_playlist_tokens_stay_in_the_input_and_out_of_errors() {
    use yams_diagnostics::Diagnostic;

    for record in [
        "https://user:PRIVATE@example.org/a.ts?sig=PRIVATE",
        "#EXT-X-MAP:URI=\"https://example.org/?sig=PRIVATE",
        "#EXT-X-MAP:URI=PRIVATE",
        "#EXT-X-MAP:PRIVATE",
        "#EXT-X-MAP:PRIVATE=x,PRIVATE=y",
        "#EXT-X-MAP:URI=\"PRIVATE\"\"x\"",
        "#EXT-X-PLAYLIST-TYPE:PRIVATE",
        "#EXT-X-MEDIA:TYPE=PRIVATE",
        "#EXT-X-PRELOAD-HINT:TYPE=PRIVATE",
        "#EXT-X-STREAM-INF:BANDWIDTH=PRIVATE\nv.m3u8",
        "#EXT-X-STREAM-INF:BANDWIDTH=1,RESOLUTION=PRIVATE\nv.m3u8",
        "#EXTINF:PRIVATE,\nv.m4s",
    ] {
        let text = format!("#EXTM3U\n{record}\n");
        let plain = parse_playlist(&text).unwrap_err();
        let inspected = HlsPlaylist::inspect_text(&text);
        let error = inspected.parsed.unwrap_err();
        assert_eq!(plain.diagnostic(), error.diagnostic(), "{record}");
        assert!(!inspected.tree.diagnostics.is_empty());
        let rendered = format!(
            "{plain} {plain:?} {error} {error:?} {:?}",
            inspected.tree.diagnostics
        );
        assert!(!rendered.contains("PRIVATE"), "{rendered}");
        let reason = plain.diagnostic().unwrap();
        assert!(!reason.truncated(), "{record} {reason:?}");
        assert!(
            reason.fields().iter().any(|f| f.key == "byte_offset"),
            "{record} {reason:?}"
        );
    }
}

#[test]
fn numeric_overflow_retains_the_parse_error_and_the_original_byte_offset() {
    use std::num::{IntErrorKind, ParseIntError};
    use yams_diagnostics::{Diagnostic, Value, find_source};

    let text = "#EXTM3U\r\n# \u{2603}\u{2606}\r\n#EXT-X-STREAM-INF:BANDWIDTH=99999999999999999999999999\r\nv.m3u8\r\n";
    let inspected = HlsPlaylist::inspect_text(text);
    let offset = text.find("999").unwrap();
    for error in [
        parse_playlist(text).unwrap_err(),
        inspected.parsed.unwrap_err(),
    ] {
        assert_eq!(
            find_source::<ParseIntError>(&error).unwrap().kind(),
            &IntErrorKind::PosOverflow
        );
        let reason = error.diagnostic().unwrap();
        assert_eq!(reason.code(), "hls.invalid_number");
        assert!(
            reason
                .fields()
                .iter()
                .any(|f| f.key == "byte_offset" && f.value == Value::from(offset))
        );
        assert!(
            reason
                .fields()
                .iter()
                .any(|f| f.key == "field" && f.value == Value::Label("BANDWIDTH"))
        );
    }
    let field = inspected.tree.find_by_path("variant[0].bandwidth").unwrap();
    assert_eq!(field.status, NodeStatus::Invalid);
    assert_eq!(field.span.byte_range().start, offset);
}

#[test]
fn text_inspect_diagnostics_pin_exact_invalid_nodes() {
    let missing_header = HlsPlaylist::inspect_text("#EXT-X-VERSION:7\n");
    assert!(matches!(
        missing_header.parsed,
        Err(HlsFormatError::MissingHeader)
    ));
    assert!(!missing_header.tree.diagnostics.is_empty());
    let header_node = missing_header.tree.find_by_path("header").unwrap();
    assert_eq!(header_node.status, NodeStatus::Invalid);

    let mixed = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=100\nv.m3u8\n#EXT-X-TARGETDURATION:2\n";
    let mixed_report = HlsPlaylist::inspect_text(mixed);
    assert!(matches!(
        mixed_report.parsed,
        Err(HlsFormatError::MixedPlaylistType)
    ));
    assert!(!mixed_report.tree.diagnostics.is_empty());
    let tag_node = mixed_report.tree.find_by_path("tag").unwrap();
    assert_eq!(tag_node.status, NodeStatus::Invalid);
    assert_eq!(
        &mixed[tag_node.span.byte_range()],
        "#EXT-X-TARGETDURATION:2"
    );

    let bad_bw = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=not_a_num\nv.m3u8\n";
    let bad_bw_report = HlsPlaylist::inspect_text(bad_bw);
    assert!(matches!(
        bad_bw_report.parsed,
        Err(HlsFormatError::InvalidNumber {
            context: "BANDWIDTH",
            ..
        })
    ));
    assert!(!bad_bw_report.tree.diagnostics.is_empty());
    let bw_node = bad_bw_report
        .tree
        .find_by_path("variant[0].bandwidth")
        .unwrap();
    assert_eq!(bw_node.status, NodeStatus::Invalid);
    assert_eq!(&bad_bw[bw_node.span.byte_range()], "not_a_num");

    let unterminated = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MAP:URI=\"init.mp4\n";
    let unterminated_report = HlsPlaylist::inspect_text(unterminated);
    assert!(matches!(
        unterminated_report.parsed,
        Err(HlsFormatError::InvalidAttribute { .. })
    ));
    assert!(!unterminated_report.tree.diagnostics.is_empty());

    let dangling = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\n";
    let dangling_report = HlsPlaylist::inspect_text(dangling);
    assert!(matches!(
        dangling_report.parsed,
        Err(HlsFormatError::UnexpectedEof { tag: "#EXTINF" })
    ));
    assert!(!dangling_report.tree.diagnostics.is_empty());
}

#[test]
fn syntax_tree_preorder_nesting_hit_testing_part_indices_descriptors_and_dup_version() {
    use wire_codec::{BitHit, BitPos};

    // 1. Master playlist: owning descriptors for version & independent_segments + variant comment at depth=2
    let master_input = "\
#EXTM3U
#EXT-X-VERSION:7
# preamble comment
#EXT-X-INDEPENDENT-SEGMENTS
#EXT-X-STREAM-INF:BANDWIDTH=1500000
# inside variant comment
720p/index.m3u8
";
    let master_rep = HlsPlaylist::inspect_text(master_input);
    assert!(master_rep.is_ok(), "tree:\n{}", master_rep.tree);
    assert_eq!(
        master_rep.tree.preorder_ids(),
        (0..master_rep.tree.nodes.len() as u32)
            .map(wire_codec::NodeId)
            .collect::<Vec<_>>()
    );
    assert!(std::ptr::eq(
        master_rep.tree.find_by_path("version").unwrap().desc,
        MasterPlaylist::F.version.descriptor()
    ));
    assert!(std::ptr::eq(
        master_rep
            .tree
            .find_by_path("independent_segments")
            .unwrap()
            .desc,
        MasterPlaylist::F.independent_segments.descriptor()
    ));
    let variant_comment = master_rep
        .tree
        .find_by_path("variant[0].comment[1]")
        .unwrap();
    assert_eq!(variant_comment.depth, 2);
    let comment_offset = master_input.find("# inside variant comment").unwrap();
    assert_eq!(
        master_rep
            .tree
            .node_at_bit(BitPos::from_byte(comment_offset + 2)),
        BitHit::Node(variant_comment.id)
    );

    // 2. Media playlist: owning descriptors, in-segment modifiers & comments at depth>=2, and per-segment part index reset
    let media_input = "\
#EXTM3U
#EXT-X-VERSION:9
#EXT-X-INDEPENDENT-SEGMENTS
#EXT-X-TARGETDURATION:2
#EXT-X-PART:DURATION=0.5,URI=\"p0_0.m4s\"
#EXT-X-PART:DURATION=0.5,URI=\"p0_1.m4s\"
#EXTINF:2.0,seg0
#EXT-X-DISCONTINUITY
#EXT-X-MAP:URI=\"init_a.mp4\"
#EXT-X-PROGRAM-DATE-TIME:2026-12-16T00:00:00Z
#EXT-X-BYTERANGE:4096@128
# inside segment comment
seg0.m4s
#EXT-X-PART:DURATION=0.5,URI=\"p1_0.m4s\"
#EXTINF:2.0,
seg1.m4s
#EXT-X-PART:DURATION=0.5,URI=\"p2_0.m4s\"
";
    let media_rep = HlsPlaylist::inspect_text(media_input);
    assert!(media_rep.is_ok(), "tree:\n{}", media_rep.tree);
    assert_eq!(
        media_rep.tree.preorder_ids(),
        (0..media_rep.tree.nodes.len() as u32)
            .map(wire_codec::NodeId)
            .collect::<Vec<_>>()
    );
    assert!(std::ptr::eq(
        media_rep.tree.find_by_path("version").unwrap().desc,
        MediaPlaylist::F.version.descriptor()
    ));
    assert!(std::ptr::eq(
        media_rep
            .tree
            .find_by_path("independent_segments")
            .unwrap()
            .desc,
        MediaPlaylist::F.independent_segments.descriptor()
    ));

    // Sibling nodes under every parent must have non-overlapping monotonic byte spans
    for parent in &media_rep.tree.nodes {
        let mut prev_end = parent.span.start.byte;
        for child in media_rep
            .tree
            .nodes
            .iter()
            .filter(|n| n.parent == Some(parent.id))
        {
            assert_eq!(child.depth, parent.depth + 1);
            assert!(
                child.span.start.byte >= prev_end,
                "overlapping or out-of-order sibling {:?} after byte {prev_end} in:\n{}",
                child,
                media_rep.tree
            );
            assert!(child.span.end.byte <= parent.span.end.byte);
            prev_end = child.span.end.byte;
        }
    }

    let seg0_node = media_rep.tree.find_by_path("segment[0]").unwrap();
    for (needle, expected_depth) in [
        ("#EXT-X-DISCONTINUITY", 2u16),
        ("init_a.mp4", 3u16),
        ("2026-12-16T00:00:00Z", 2u16),
        ("4096", 3u16),
        ("# inside segment comment", 2u16),
        ("seg0.m4s", 2u16),
    ] {
        let byte_pos = media_input.find(needle).unwrap();
        let BitHit::Node(hit_id) = media_rep.tree.node_at_bit(BitPos::from_byte(byte_pos)) else {
            panic!("expected node hit at `{needle}`");
        };
        assert_ne!(
            hit_id, seg0_node.id,
            "`node_at_bit` on `{needle}` must hit deep child, not outer segment[0]"
        );
        assert_eq!(media_rep.tree.get(hit_id).unwrap().depth, expected_depth);
    }

    // Part indices are local to their owner, including the open playlist tail.
    let part_indices: Vec<Option<u32>> = media_rep
        .tree
        .nodes
        .iter()
        .filter(|n| std::ptr::eq(n.desc, MediaSegment::F.parts.descriptor()))
        .map(|n| n.index)
        .collect();
    assert_eq!(part_indices, vec![Some(0), Some(1), Some(0)]);
    let tail = media_rep.tree.find_by_path("trailing_parts[0]").unwrap();
    assert!(std::ptr::eq(
        tail.desc,
        MediaPlaylist::F.trailing_parts.descriptor()
    ));
    assert_eq!(tail.index, Some(0));
    assert_eq!(tail.depth, 1);

    // 3. Duplicate #EXT-X-VERSION rejected anywhere in Master or Media playlists
    for dup_ver in [
        "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-VERSION:7\n",
        "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-STREAM-INF:BANDWIDTH=1000\nv.m3u8\n#EXT-X-VERSION:7\n",
        "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n#EXT-X-VERSION:8\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-VERSION:7\n#EXT-X-VERSION:7\n",
    ] {
        assert!(matches!(
            parse_playlist(dup_ver),
            Err(HlsFormatError::InvalidTag {
                tag: "#EXT-X-VERSION",
                ..
            })
        ));
        assert!(matches!(
            HlsPlaylist::inspect_text(dup_ver).parsed,
            Err(HlsFormatError::InvalidTag {
                tag: "#EXT-X-VERSION",
                ..
            })
        ));
    }
}

#[test]
fn partial_segment_paths_belong_to_their_segment_or_the_trailing_playlist() {
    use wire_codec::{BitHit, BitPos};
    let input = "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:10\n\
        #EXT-X-PART:DURATION=1,URI=\"10.0\"\n# first part\n#EXT-X-INDEPENDENT-SEGMENTS\n#EXTINF:1,\n10.m4s\n\
        #EXT-X-PART:DURATION=1,URI=\"11.0\"\n#EXTINF:1,\n11.m4s\n\
        #EXT-X-PART:DURATION=1,URI=\"12.0\"\n";
    let report = HlsPlaylist::inspect_text(input);
    assert_eq!(report.parsed.unwrap(), parse_playlist(input).unwrap());
    for (path, value) in [
        ("segment[0].partial_segment[0].uri", "10.0"),
        ("segment[1].partial_segment[0].uri", "11.0"),
        ("trailing_parts[0].uri", "12.0"),
    ] {
        let BitHit::Node(id) = report
            .tree
            .node_at_bit(BitPos::from_byte(input.find(value).unwrap()))
        else {
            panic!()
        };
        assert_eq!(report.tree.node_path(id), path);
        assert_eq!(report.tree.find_by_path(path).unwrap().id, id);
    }
}

#[test]
fn pre_header_init_map_keeps_playlist_headers_at_root_playlist_depth() {
    let input = "\
#EXTM3U
#EXT-X-MAP:URI=\"init.mp4\"
# comment before headers
#EXT-X-VERSION:9
#EXT-X-INDEPENDENT-SEGMENTS
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:10
#EXT-X-DISCONTINUITY-SEQUENCE:3
#EXT-X-PLAYLIST-TYPE:EVENT
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES
#EXT-X-PART-INF:PART-TARGET=0.5
#EXT-X-GAP
#EXTINF:2.0,
seg_10.m4s
";
    let report = HlsPlaylist::inspect_text(input);
    assert!(report.is_ok(), "tree:\n{}", report.tree);
    let plain = parse_playlist(input).unwrap();
    assert_eq!(report.parsed.unwrap(), plain);

    for root_path in [
        "init_map",
        "version",
        "independent_segments",
        "target_duration",
        "media_sequence",
        "discontinuity_sequence",
        "playlist_type",
        "server_control",
        "part_inf",
        "segment[0]",
    ] {
        let node = report
            .tree
            .find_by_path(root_path)
            .unwrap_or_else(|| panic!("missing root path `{root_path}` in:\n{}", report.tree));
        assert_eq!(
            node.depth, 1,
            "`{root_path}` must be at root Playlist depth 1, got {} in:\n{}",
            node.depth, report.tree
        );
    }

    let gap_node = report.tree.find_by_path("segment[0].gap").unwrap();
    assert_eq!(gap_node.depth, 2);
    assert_eq!(&input[gap_node.span.byte_range()], "#EXT-X-GAP");

    for parent in &report.tree.nodes {
        let mut prev_end = parent.span.start.byte;
        for child in report
            .tree
            .nodes
            .iter()
            .filter(|n| n.parent == Some(parent.id))
        {
            assert_eq!(child.depth, parent.depth + 1);
            assert!(child.span.start.byte >= prev_end);
            assert!(child.span.end.byte <= parent.span.end.byte);
            prev_end = child.span.end.byte;
        }
    }
}

#[test]
fn inspect_report_distinguishes_rfc8216_and_ll_hls_sources_units_and_spans() {
    use wire_codec::{BitHit, InspectLabel, RefOrigin};

    let master_input = "\
#EXTM3U
#EXT-X-VERSION:7
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"Main\",CHANNELS=\"6\"
#EXT-X-STREAM-INF:BANDWIDTH=2400000,RESOLUTION=1280x720,FRAME-RATE=30.0,CODECS=\"avc1.64001f\",AUDIO=\"a\"
720p/index.m3u8
";
    let master_report = HlsPlaylist::inspect_text(master_input);
    assert!(master_report.is_ok(), "tree:\n{}", master_report.tree);

    let media_type = master_report
        .tree
        .find_by_path("media_rendition[0].media_type")
        .unwrap();
    assert_eq!(&master_input[media_type.span.byte_range()], "AUDIO");
    assert_eq!(
        master_report.tree.node_at_bit(media_type.span.start),
        BitHit::Node(media_type.id)
    );
    assert_eq!(media_type.value_info(), MediaType::Audio.value_info());
    assert!(
        media_type
            .semantics()
            .refs()
            .all(|r| r.spec == &media_standards::RFC8216)
    );

    let width = master_report
        .tree
        .find_by_path("variant[0].resolution.width")
        .unwrap();
    assert_eq!(&master_input[width.span.byte_range()], "1280");
    assert_eq!(width.desc.unit, Some("px"));
    assert!(
        width
            .semantics()
            .refs()
            .all(|r| r.spec == &media_standards::RFC8216)
    );

    let bandwidth = master_report
        .tree
        .find_by_path("variant[0].bandwidth")
        .unwrap();
    assert_eq!(bandwidth.desc.unit, Some("bps"));
    assert!(
        bandwidth
            .semantics()
            .refs()
            .any(|r| r.spec == &media_standards::RFC8216 && r.clause == Some("4.3.4.2"))
    );

    let media_input = "\
#EXTM3U
#EXT-X-VERSION:9
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:10
#EXT-X-PLAYLIST-TYPE:EVENT
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,PART-HOLD-BACK=0.75,HOLD-BACK=6.0,CAN-SKIP-UNTIL=12.0
#EXT-X-PART-INF:PART-TARGET=0.25
#EXT-X-SKIP:SKIPPED-SEGMENTS=2
#EXT-X-MAP:URI=\"init.mp4\",BYTERANGE=\"720@0\"
#EXT-X-PART:DURATION=0.25,URI=\"part_12_0.m4s\",INDEPENDENT=YES
#EXT-X-GAP
#EXT-X-BYTERANGE:4096@128
#EXTINF:2.0,seg12
seg_12.m4s
#EXT-X-PART:DURATION=0.25,URI=\"part_13_0.m4s\"
#EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"part_13_1.m4s\",BYTERANGE-START=0,BYTERANGE-LENGTH=512
#EXT-X-RENDITION-REPORT:URI=\"../low/index.m3u8\",LAST-MSN=13,LAST-PART=0
";
    let media_report = HlsPlaylist::inspect_text(media_input);
    assert!(media_report.is_ok(), "tree:\n{}", media_report.tree);

    // Regular RFC 8216 fields inside mixed MediaPlaylist / MediaSegment carry direct RFC8216 Field refs.
    for (path, raw, expected_unit, expected_clause) in [
        ("target_duration", "2", Some("s"), "4.3.3.1"),
        ("media_sequence", "10", None, "4.3.3.2"),
        ("playlist_type", "EVENT", None, "4.3.3.5"),
        ("segment[0].duration", "2.0", Some("s"), "4.3.2.1"),
    ] {
        let node = media_report
            .tree
            .find_by_path(path)
            .unwrap_or_else(|| panic!("missing `{path}`"));
        assert_eq!(&media_input[node.span.byte_range()], raw);
        assert_eq!(node.desc.unit, expected_unit, "{path}");
        assert!(
            node.semantics().sources().any(|(origin, r)| {
                origin == RefOrigin::Field
                    && r.spec == &media_standards::RFC8216
                    && r.clause == Some(expected_clause)
            }),
            "{path} must cite RFC 8216 §{expected_clause} directly"
        );
    }
    let pt = media_report.tree.find_by_path("playlist_type").unwrap();
    assert_eq!(pt.value_info(), PlaylistType::Event.value_info());

    let br_len = media_report
        .tree
        .find_by_path("segment[0].byte_range.length")
        .unwrap();
    assert_eq!(&media_input[br_len.span.byte_range()], "4096");
    assert_eq!(br_len.desc.unit, Some("bytes"));
    assert!(
        br_len
            .semantics()
            .refs()
            .all(|r| r.spec == &media_standards::RFC8216)
    );

    // LL-HLS / HLS 2nd Edition-only fields must cite HLS_2ND_22 and NEVER inherit RFC8216.
    for (path, raw, expected_unit, expected_clause) in [
        (
            "server_control.part_hold_back",
            "0.75",
            Some("s"),
            "4.4.3.8",
        ),
        ("part_inf.part_target", "0.25", Some("s"), "4.4.3.7"),
        ("skip.skipped_segments", "2", Some("segments"), "4.4.5.2"),
        ("segment[0].gap", "#EXT-X-GAP", None, "4.4.4.7"),
        (
            "segment[0].partial_segment[0].duration",
            "0.25",
            Some("s"),
            "4.4.4.9",
        ),
        ("trailing_parts[0].duration", "0.25", Some("s"), "4.4.4.9"),
        ("preload_hint[0].hint_type", "PART", None, "4.4.5.3"),
        (
            "preload_hint[0].byte_range_start",
            "0",
            Some("bytes"),
            "4.4.5.3",
        ),
        (
            "preload_hint[0].byte_range_length",
            "512",
            Some("bytes"),
            "4.4.5.3",
        ),
        ("rendition_report[0].last_msn", "13", None, "4.4.5.4"),
    ] {
        let node = media_report
            .tree
            .find_by_path(path)
            .unwrap_or_else(|| panic!("missing `{path}`"));
        assert_eq!(&media_input[node.span.byte_range()], raw);
        assert_eq!(
            media_report.tree.node_at_bit(node.span.start),
            BitHit::Node(node.id),
            "hit test failed for `{path}`"
        );
        assert_eq!(node.desc.unit, expected_unit, "{path}");
        let sem = node.semantics();
        assert!(
            sem.refs().any(
                |r| r.spec == &media_standards::HLS_2ND_22 && r.clause == Some(expected_clause)
            ),
            "{path} must cite HLS_2ND_22 §{expected_clause}"
        );
        assert!(
            !sem.refs().any(|r| r.spec == &media_standards::RFC8216),
            "{path} must NOT inherit or cite RFC 8216"
        );
    }

    // Mixed-container LL-HLS field handles themselves also must not inherit RFC 8216.
    for ll_scope_path in [
        "server_control",
        "part_inf",
        "skip",
        "segment[0].partial_segment[0]",
        "trailing_parts[0]",
        "preload_hint[0]",
        "rendition_report[0]",
    ] {
        let node = media_report
            .tree
            .find_by_path(ll_scope_path)
            .unwrap_or_else(|| panic!("missing `{ll_scope_path}`"));
        assert!(
            !node
                .semantics()
                .refs()
                .any(|r| r.spec == &media_standards::RFC8216),
            "{ll_scope_path} must NOT inherit RFC 8216"
        );
    }

    let hint_type = media_report
        .tree
        .find_by_path("preload_hint[0].hint_type")
        .unwrap();
    assert_eq!(hint_type.value_info(), PreloadHintType::Part.value_info());
}
