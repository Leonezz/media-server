use hls_formats::{
    errors::HlsFormatError,
    parser::parse_playlist,
    playlist::{HlsPlaylist, MasterPlaylist, MediaPlaylist},
    types::{
        ByteRange, InitMap, MediaRendition, MediaSegment, MediaType, PartInf, PartialSegment,
        PlaylistType, PreloadHint, PreloadHintType, RenditionReport, Resolution, ServerControl,
        VariantStream,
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
        init_map: Some(InitMap {
            uri: "init.mp4".to_owned(),
            byte_range: None,
        }),
        segments: Vec::new(),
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
