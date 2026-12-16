use hls_formats::{
    errors::HlsFormatError,
    parser::parse_playlist,
    playlist::{HlsPlaylist, MasterPlaylist, MediaPlaylist},
    types::{
        ByteRange, InitMap, MediaRendition, MediaSegment, MediaType, PartInf, PartialSegment,
        PlaylistType, PreloadHint, PreloadHintType, RenditionReport, Resolution, ServerControl,
        SkipInfo, VariantStream,
    },
};
use wire_codec::{ByteWriter, NodeStatus, TextInspect, WireDecode, WireEncode};

#[test]
fn master_playlist_roundtrip_with_quoted_codecs_and_audio_rendition() {
    let master = MasterPlaylist {
        version: Some(7),
        independent_segments: true,
        media: vec![MediaRendition {
            media_type: MediaType::Audio,
            group_id: "audio-grp".to_owned(),
            name: "Default".to_owned(),
            language: Some("und".to_owned()),
            default: true,
            autoselect: true,
            uri: Some("audio/index.m3u8".to_owned()),
        }],
        variants: vec![
            VariantStream {
                bandwidth: 2_400_000,
                average_bandwidth: Some(2_000_000),
                codecs: Some("avc1.64001f,mp4a.40.2".to_owned()),
                resolution: Some(Resolution {
                    width: 1280,
                    height: 720,
                }),
                frame_rate: Some(30.0),
                audio: Some("audio-grp".to_owned()),
                uri: "layers/high/index.m3u8".to_owned(),
            },
            VariantStream {
                bandwidth: 800_000,
                average_bandwidth: None,
                codecs: Some("avc1.42e01e,mp4a.40.2".to_owned()),
                resolution: Some(Resolution {
                    width: 640,
                    height: 360,
                }),
                frame_rate: None,
                audio: None,
                uri: "layers/low/index.m3u8".to_owned(),
            },
        ],
    };

    let m3u8 = master.to_m3u8();
    let parsed = parse_playlist(&m3u8).unwrap();
    assert_eq!(parsed, HlsPlaylist::Master(master));
}

#[test]
fn ll_hls_media_playlist_roundtrip_with_parts_trailing_hints_and_reports() {
    let init = InitMap {
        uri: "init.mp4".to_owned(),
        byte_range: None,
    };
    let media = MediaPlaylist {
        version: Some(9),
        target_duration: 2,
        media_sequence: 10,
        discontinuity_sequence: Some(1),
        playlist_type: Some(PlaylistType::Event),
        independent_segments: true,
        server_control: Some(ServerControl {
            can_block_reload: true,
            part_hold_back: Some(0.75),
            hold_back: None,
            can_skip_until: Some(12.0),
        }),
        part_inf: Some(PartInf { part_target: 0.25 }),
        skip: None,
        init_map: None,
        segments: vec![
            MediaSegment {
                sequence: 10,
                duration: 2.0,
                title: Some("seg10".to_owned()),
                uri: "seg_10.m4s".to_owned(),
                byte_range: Some(ByteRange {
                    length: 12_345,
                    offset: Some(0),
                }),
                discontinuity: true,
                program_date_time: Some("2026-12-14T16:00:00Z".to_owned()),
                init_map: Some(init.clone()),
                parts: vec![
                    PartialSegment {
                        uri: "part_10_0.m4s".to_owned(),
                        duration: 0.25,
                        independent: true,
                        byte_range: None,
                        gap: false,
                    },
                    PartialSegment {
                        uri: "part_10_1.m4s".to_owned(),
                        duration: 0.25,
                        independent: false,
                        byte_range: None,
                        gap: false,
                    },
                ],
            },
            MediaSegment {
                sequence: 11,
                duration: 2.0,
                title: None,
                uri: "seg_11.m4s".to_owned(),
                byte_range: None,
                discontinuity: false,
                program_date_time: None,
                init_map: None,
                parts: vec![PartialSegment {
                    uri: "part_11_0.m4s".to_owned(),
                    duration: 0.25,
                    independent: true,
                    byte_range: None,
                    gap: true,
                }],
            },
        ],
        trailing_init_map: None,
        trailing_discontinuity: false,
        trailing_parts: vec![PartialSegment {
            uri: "part_12_0.m4s".to_owned(),
            duration: 0.25,
            independent: true,
            byte_range: None,
            gap: false,
        }],
        preload_hints: vec![PreloadHint {
            hint_type: PreloadHintType::Part,
            uri: "part_12_1.m4s".to_owned(),
            byte_range_start: None,
            byte_range_length: None,
        }],
        rendition_reports: vec![RenditionReport {
            uri: "../low/index.m3u8".to_owned(),
            last_msn: Some(12),
            last_part: Some(0),
        }],
        end_list: false,
    };

    let rendered = media.to_m3u8();
    let parsed = parse_playlist(&rendered).unwrap();
    assert_eq!(parsed, HlsPlaylist::Media(media));
}

#[test]
fn vod_media_playlist_with_endlist_and_unknown_comments() {
    let raw = "\u{feff}#EXTM3U\r\n#EXT-X-VERSION:7\r\n#EXT-X-TARGETDURATION:4\r\n#EXT-X-MEDIA-SEQUENCE:0\r\n#EXT-X-PLAYLIST-TYPE:VOD\r\n# custom comment\r\n#EXT-X-MAP:URI=\"init.mp4\"\r\n#EXTINF:4.0,\r\nseg_0.m4s\r\n#EXT-X-ENDLIST\r\n";
    let parsed = parse_playlist(raw).unwrap();
    let HlsPlaylist::Media(media) = parsed else {
        panic!("expected media playlist");
    };
    assert!(media.end_list);
    assert_eq!(media.playlist_type, Some(PlaylistType::Vod));
    assert_eq!(media.segments.len(), 1);
    assert_eq!(media.segments[0].init_map.as_ref().unwrap().uri, "init.mp4");
}

#[test]
fn rejects_missing_header_mixed_tags_and_dangling_extinf() {
    assert!(matches!(
        parse_playlist("#EXT-X-VERSION:7\n"),
        Err(HlsFormatError::MissingHeader)
    ));
    assert!(matches!(
        parse_playlist(
            "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=100\nv.m3u8\n#EXT-X-TARGETDURATION:2\n"
        ),
        Err(HlsFormatError::MixedPlaylistType)
    ));
    assert!(matches!(
        parse_playlist("#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\n"),
        Err(HlsFormatError::UnexpectedEof { tag: "#EXTINF" })
    ));
}

#[test]
fn startup_ll_hls_playlist_preserves_init_map_before_first_completed_segment() {
    let startup = MediaPlaylist {
        version: Some(9),
        target_duration: 2,
        media_sequence: 0,
        discontinuity_sequence: None,
        playlist_type: None,
        independent_segments: true,
        server_control: Some(ServerControl {
            can_block_reload: true,
            part_hold_back: Some(0.75),
            hold_back: None,
            can_skip_until: None,
        }),
        part_inf: Some(PartInf { part_target: 0.25 }),
        skip: None,
        init_map: Some(InitMap {
            uri: "init.mp4".to_owned(),
            byte_range: None,
        }),
        segments: Vec::new(),
        trailing_init_map: None,
        trailing_discontinuity: false,
        trailing_parts: vec![PartialSegment {
            uri: "part_0_0.m4s".to_owned(),
            duration: 0.25,
            independent: true,
            byte_range: None,
            gap: false,
        }],
        preload_hints: vec![PreloadHint {
            hint_type: PreloadHintType::Part,
            uri: "part_0_1.m4s".to_owned(),
            byte_range_start: None,
            byte_range_length: None,
        }],
        rendition_reports: Vec::new(),
        end_list: false,
    };
    let m3u8 = startup.to_m3u8();
    assert!(m3u8.contains("#EXT-X-MAP:URI=\"init.mp4\""));
    let parsed = parse_playlist(&m3u8).unwrap();
    assert_eq!(parsed, HlsPlaylist::Media(startup));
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
    assert_eq!(media_slice("init_map.byte_range.length"), "720");
    assert_eq!(media_slice("init_map.byte_range.offset"), "0");
    assert_eq!(media_slice("partial_segment[0].duration"), "0.25");
    assert_eq!(media_slice("byte_range.length"), "12345");
    assert_eq!(media_slice("byte_range.offset"), "0");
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
fn standalone_substructures_and_wire_codec_roundtrip() {
    let br_report = ByteRange::inspect_text("1024@512");
    assert!(br_report.is_ok());
    assert_eq!(
        br_report.parsed.unwrap(),
        ByteRange {
            length: 1024,
            offset: Some(512)
        }
    );

    let res_report = Resolution::inspect_text("1920x1080");
    assert!(res_report.is_ok());
    assert_eq!(
        res_report.parsed.unwrap(),
        Resolution {
            width: 1920,
            height: 1080
        }
    );

    let part_report =
        PartialSegment::inspect_text("#EXT-X-PART:DURATION=0.5,URI=\"p.m4s\",INDEPENDENT=YES");
    assert!(part_report.is_ok());
    assert_eq!(part_report.parsed.unwrap().uri, "p.m4s");

    let playlist = HlsPlaylist::Master(MasterPlaylist {
        version: Some(7),
        independent_segments: true,
        media: Vec::new(),
        variants: vec![VariantStream {
            bandwidth: 1_200_000,
            average_bandwidth: None,
            codecs: Some("avc1.4d401f".to_owned()),
            resolution: Some(Resolution {
                width: 1280,
                height: 720,
            }),
            frame_rate: None,
            audio: None,
            uri: "stream.m3u8".to_owned(),
        }],
    });

    let mut buf = bytes::BytesMut::new();
    let mut writer = ByteWriter::new(&mut buf);
    playlist.encode(&mut writer).unwrap();
    let decoded = HlsPlaylist::decode_exact(buf.freeze()).unwrap();
    assert_eq!(decoded, playlist);
}

#[test]
fn serializer_rejects_and_sanitizes_quotes_and_control_chars() {
    let malicious_master = MasterPlaylist {
        version: Some(7),
        independent_segments: true,
        media: vec![MediaRendition {
            media_type: MediaType::Audio,
            group_id: "g\"\n#EXT-X-FAKE:1".to_owned(),
            name: "bad\r\nname".to_owned(),
            language: Some("en\"".to_owned()),
            default: false,
            autoselect: false,
            uri: Some("audio\".m3u8\n#EXT".to_owned()),
        }],
        variants: vec![VariantStream {
            bandwidth: 1_000_000,
            average_bandwidth: None,
            codecs: Some("avc1\"\n".to_owned()),
            resolution: None,
            frame_rate: None,
            audio: Some("g\"".to_owned()),
            uri: "sub.m3u8\n#EXT-X-FAKE:2".to_owned(),
        }],
    };
    assert!(matches!(
        malicious_master.validate(),
        Err(HlsFormatError::InvalidAttribute { .. })
    ));
    let mut buf = bytes::BytesMut::new();
    let mut writer = ByteWriter::new(&mut buf);
    assert!(malicious_master.encode(&mut writer).is_err());

    let sanitized_master = malicious_master.to_m3u8();
    assert!(!sanitized_master.contains('\r'));
    assert!(
        !sanitized_master
            .lines()
            .any(|l| l.starts_with("#EXT-X-FAKE"))
    );
    assert!(parse_playlist(&sanitized_master).is_ok());

    let malicious_media = MediaPlaylist {
        version: Some(7),
        target_duration: 2,
        media_sequence: 1,
        discontinuity_sequence: None,
        playlist_type: None,
        independent_segments: false,
        server_control: None,
        part_inf: None,
        skip: None,
        init_map: Some(InitMap {
            uri: "init\".mp4\n#EXT-X-ENDLIST".to_owned(),
            byte_range: None,
        }),
        segments: vec![MediaSegment {
            sequence: 1,
            duration: 2.0,
            title: Some("t\n#EXT-X-FAKE".to_owned()),
            uri: "seg.m4s\r\n#EXT-X-FAKE".to_owned(),
            discontinuity: false,
            byte_range: None,
            program_date_time: None,
            init_map: None,
            parts: Vec::new(),
        }],
        trailing_init_map: None,
        trailing_discontinuity: false,
        trailing_parts: Vec::new(),
        preload_hints: Vec::new(),
        rendition_reports: Vec::new(),
        end_list: false,
    };
    assert!(malicious_media.validate().is_err());
    let sanitized_media = malicious_media.to_m3u8();
    assert!(!sanitized_media.contains('\r'));
    assert!(
        !sanitized_media
            .lines()
            .any(|l| l.starts_with("#EXT-X-ENDLIST") || l.starts_with("#EXT-X-FAKE"))
    );
    assert!(parse_playlist(&sanitized_media).is_ok());
}

#[test]
fn hls_review_regressions_tag_order_skip_trailing_map_attr_list_and_validation() {
    // 1. FFmpeg hlsenc ordering: #EXTINF followed by #EXT-X-BYTERANGE, #EXT-X-PROGRAM-DATE-TIME,
    //    #EXT-X-DISCONTINUITY, #EXT-X-MAP, and comments BEFORE segment URI!
    let ffmpeg_order = "\
#EXTM3U
#EXT-X-VERSION:7
#EXT-X-TARGETDURATION:4
#EXT-X-MEDIA-SEQUENCE:20
#EXTINF:3.5,chunk20
#EXT-X-DISCONTINUITY
#EXT-X-MAP:URI=\"init_a.mp4\"
#EXT-X-PROGRAM-DATE-TIME:2026-12-15T00:00:00Z
#EXT-X-BYTERANGE:4096@128
# comment inside segment block
seg_20.m4s
";
    let parsed_ff = MediaPlaylist::parse(ffmpeg_order).unwrap();
    assert_eq!(parsed_ff.segments.len(), 1);
    let s0 = &parsed_ff.segments[0];
    assert_eq!(s0.sequence, 20);
    assert_eq!(s0.duration, 3.5);
    assert_eq!(s0.title.as_deref(), Some("chunk20"));
    assert!(s0.discontinuity);
    assert_eq!(s0.init_map.as_ref().unwrap().uri, "init_a.mp4");
    assert_eq!(
        s0.program_date_time.as_deref(),
        Some("2026-12-15T00:00:00Z")
    );
    assert_eq!(
        s0.byte_range,
        Some(ByteRange {
            length: 4096,
            offset: Some(128)
        })
    );
    assert_eq!(s0.uri, "seg_20.m4s");
    assert!(HlsPlaylist::inspect_text(ffmpeg_order).is_ok());

    // 2. Comments between #EXT-X-STREAM-INF and variant URI + MasterPlaylist WireDecode
    let master_with_comment = "\
#EXTM3U
#EXT-X-STREAM-INF:BANDWIDTH=1500000,FRAME-RATE=60.0
# encoder comment
720p/index.m3u8
";
    let master = MasterPlaylist::parse(master_with_comment).unwrap();
    assert_eq!(master.variants.len(), 1);
    assert_eq!(master.variants[0].uri, "720p/index.m3u8");
    let mut master_buf = bytes::BytesMut::new();
    master
        .encode(&mut ByteWriter::new(&mut master_buf))
        .unwrap();
    assert_eq!(
        MasterPlaylist::decode_exact(master_buf.freeze()).unwrap(),
        master
    );

    // 3. Reject standalone URI lines & unconsumed pending #EXTINF / #EXT-X-STREAM-INF
    for invalid_m3u8 in [
        "#EXTM3U\norphan.m3u8\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\norphan_seg.m4s\n",
        "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000\n",
        "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000\n#EXT-X-STREAM-INF:BANDWIDTH=2000\nv.m3u8\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\n#EXTINF:2.0,\nseg.m4s\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\n#EXT-X-ENDLIST\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nseg0.m4s\n#EXT-X-MEDIA-SEQUENCE:5\n",
    ] {
        assert!(
            parse_playlist(invalid_m3u8).is_err(),
            "expected failure for:\n{invalid_m3u8}"
        );
        let rep = HlsPlaylist::inspect_text(invalid_m3u8);
        assert!(rep.parsed.is_err());
        assert!(!rep.tree.diagnostics.is_empty());
    }

    // 4. #EXT-X-SKIP delta update + trailing #EXT-X-MAP + ServerControl::default() round-trip
    let delta_media = MediaPlaylist {
        version: Some(9),
        target_duration: 2,
        media_sequence: 100,
        discontinuity_sequence: None,
        playlist_type: None,
        independent_segments: true,
        server_control: Some(ServerControl::default()), // CAN-BLOCK-RELOAD=NO
        part_inf: Some(PartInf { part_target: 0.5 }),
        skip: Some(SkipInfo {
            skipped_segments: 5,
            recently_removed_dateranges: Some("dr1\tdr2".to_owned()),
        }),
        init_map: None,
        segments: vec![MediaSegment {
            sequence: 105,
            duration: 2.0,
            title: None,
            uri: "seg_105.m4s".to_owned(),
            byte_range: None,
            discontinuity: false,
            program_date_time: None,
            init_map: Some(InitMap {
                uri: "init_v1.mp4".to_owned(),
                byte_range: None,
            }),
            parts: Vec::new(),
        }],
        trailing_discontinuity: true,
        trailing_init_map: Some(InitMap {
            uri: "init_v2.mp4".to_owned(),
            byte_range: None,
        }),
        trailing_parts: vec![PartialSegment {
            uri: "part_106_0.m4s".to_owned(),
            duration: 0.5,
            independent: true,
            byte_range: None,
            gap: false,
        }],
        preload_hints: Vec::new(),
        rendition_reports: Vec::new(),
        end_list: false,
    };
    let delta_m3u8 = delta_media.try_to_m3u8().unwrap();
    assert!(delta_m3u8.contains("#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO\n"));
    assert!(
        delta_m3u8
            .contains("#EXT-X-SKIP:SKIPPED-SEGMENTS=5,RECENTLY-REMOVED-DATERANGES=\"dr1\tdr2\"\n")
    );
    assert!(delta_m3u8.contains("#EXT-X-DISCONTINUITY\n#EXT-X-PART:"));
    let reparsed_delta = MediaPlaylist::parse(&delta_m3u8).unwrap();
    assert_eq!(reparsed_delta, delta_media);
    let mut media_buf = bytes::BytesMut::new();
    delta_media
        .encode(&mut ByteWriter::new(&mut media_buf))
        .unwrap();
    assert_eq!(
        MediaPlaylist::decode_exact(media_buf.freeze()).unwrap(),
        delta_media
    );
    assert!(SkipInfo::inspect_text("#EXT-X-SKIP:SKIPPED-SEGMENTS=3").is_ok());

    // 5. Attribute list rejections: interior quotes, empty tokens, duplicate keys, empty URIs
    for bad_attrs in [
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MAP:URI=\"a\"b\"c\"\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,,HOLD-BACK=6.0\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-SERVER-CONTROL:\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MAP:URI=\"a.mp4\",URI=\"b.mp4\"\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MAP:URI=\"\"\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-PART-INF:PART-TARGET=0.0\n",
        "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000,FRAME-RATE=0.0\nv.m3u8\n",
    ] {
        assert!(
            parse_playlist(bad_attrs).is_err(),
            "expected attr parse failure for:\n{bad_attrs}"
        );
    }

    // 6. Writer validation: empty/#-prefixed URIs, empty GROUP-ID/NAME, NaN/negative/0.0 floats
    let mut bad_media = delta_media.clone();
    bad_media.segments[0].uri = "   ".to_owned();
    assert!(bad_media.validate().is_err());
    assert!(parse_playlist(&bad_media.to_m3u8()).is_ok());

    let mut hash_uri_media = delta_media.clone();
    hash_uri_media.segments[0].uri = "#EXT-X-ENDLIST".to_owned();
    assert!(hash_uri_media.validate().is_err());
    assert!(parse_playlist(&hash_uri_media.to_m3u8()).is_ok());

    let mut nan_media = delta_media.clone();
    nan_media.segments[0].duration = f64::NAN;
    assert!(nan_media.validate().is_err());

    let mut zero_part_target = delta_media;
    zero_part_target.part_inf = Some(PartInf { part_target: 0.0 });
    assert!(zero_part_target.validate().is_err());

    let mut empty_group_master = master;
    empty_group_master.media.push(MediaRendition {
        media_type: MediaType::Audio,
        group_id: String::new(),
        name: "Main".to_owned(),
        language: None,
        default: false,
        autoselect: false,
        uri: None,
    });
    assert!(empty_group_master.validate().is_err());
    assert!(parse_playlist(&empty_group_master.to_m3u8()).is_ok());
}
