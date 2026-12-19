use super::*;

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
            gap: false,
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
    assert!(
        delta_m3u8.contains("#EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"init_v2.mp4\"\n#EXT-X-PART:")
    );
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
        channels: None,
        uri: None,
    });
    assert!(empty_group_master.validate().is_err());
    assert!(parse_playlist(&empty_group_master.to_m3u8()).is_ok());
}

#[test]
fn pending_extinf_byterange_skip_and_segmentless_discontinuity_map_lifecycle() {
    // 1. Open #EXTINF fails on #EXT-X-PART, #EXT-X-SKIP, or playlist-level header tags
    for interrupted_extinf in [
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\n#EXT-X-PART:DURATION=0.5,URI=\"p.m4s\"\nseg.m4s\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\n#EXT-X-SKIP:SKIPPED-SEGMENTS=2\nseg.m4s\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\n#EXT-X-PLAYLIST-TYPE:VOD\nseg.m4s\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\n#EXT-X-VERSION:7\nseg.m4s\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\n#EXT-X-INDEPENDENT-SEGMENTS\nseg.m4s\n",
    ] {
        assert!(
            matches!(
                MediaPlaylist::parse(interrupted_extinf),
                Err(HlsFormatError::UnexpectedEof { tag: "#EXTINF" })
            ),
            "expected UnexpectedEof(#EXTINF) for:\n{interrupted_extinf}"
        );
        let rep = HlsPlaylist::inspect_text(interrupted_extinf);
        assert!(matches!(
            rep.parsed,
            Err(HlsFormatError::UnexpectedEof { tag: "#EXTINF" })
        ));
    }

    // 2. Dangling #EXT-X-BYTERANGE without a segment URI is rejected across all non-segment boundaries and EOF
    for dangling_br in [
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-BYTERANGE:100@0\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-BYTERANGE:100@0\n#EXT-X-ENDLIST\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-BYTERANGE:100@0\n#EXT-X-PART:DURATION=0.5,URI=\"p.m4s\"\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-BYTERANGE:100@0\n#EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"h.m4s\"\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-BYTERANGE:100@0\n#EXT-X-RENDITION-REPORT:URI=\"r.m3u8\",LAST-MSN=1\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-BYTERANGE:100@0\n#EXT-X-SKIP:SKIPPED-SEGMENTS=1\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-BYTERANGE:100@0\n#EXT-X-BYTERANGE:200@100\n#EXTINF:2.0,\nseg.m4s\n",
    ] {
        assert!(
            matches!(
                MediaPlaylist::parse(dangling_br),
                Err(HlsFormatError::UnexpectedEof {
                    tag: "#EXT-X-BYTERANGE"
                })
            ),
            "expected dangling BYTERANGE failure for:\n{dangling_br}"
        );
        assert!(HlsPlaylist::inspect_text(dangling_br).parsed.is_err());
    }

    // 3. Pre-#EXT-X-SKIP #EXT-X-MAP commits to MediaPlaylist.init_map (never overwritten by or leaked into segments[0]),
    //    and segment modifiers / segments before #EXT-X-SKIP are rejected.
    let pre_skip_map_m3u8 = "\
#EXTM3U
#EXT-X-VERSION:9
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:50
#EXT-X-MAP:URI=\"init_base.mp4\"
#EXT-X-SKIP:SKIPPED-SEGMENTS=3
#EXTINF:2.0,
seg_53.m4s
";
    let parsed_skip = MediaPlaylist::parse(pre_skip_map_m3u8).unwrap();
    assert_eq!(
        parsed_skip.init_map,
        Some(InitMap {
            uri: "init_base.mp4".to_owned(),
            byte_range: None
        })
    );
    assert_eq!(parsed_skip.segments.len(), 1);
    assert_eq!(parsed_skip.segments[0].sequence, 53);
    assert_eq!(parsed_skip.segments[0].init_map, None);
    let rendered_skip = parsed_skip.try_to_m3u8().unwrap();
    assert!(
        rendered_skip.find("#EXT-X-MAP:URI=\"init_base.mp4\"")
            < rendered_skip.find("#EXT-X-SKIP:SKIPPED-SEGMENTS=3")
    );
    assert_eq!(MediaPlaylist::parse(&rendered_skip).unwrap(), parsed_skip);

    let mut both_maps_skip = parsed_skip;
    both_maps_skip.segments[0].init_map = Some(InitMap {
        uri: "init_post_skip.mp4".to_owned(),
        byte_range: None,
    });
    let rendered_both = both_maps_skip.try_to_m3u8().unwrap();
    assert_eq!(
        MediaPlaylist::parse(&rendered_both).unwrap(),
        both_maps_skip
    );

    for bad_before_skip in [
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-DISCONTINUITY\n#EXT-X-SKIP:SKIPPED-SEGMENTS=1\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-PART:DURATION=0.5,URI=\"p.m4s\"\n#EXT-X-SKIP:SKIPPED-SEGMENTS=1\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-PROGRAM-DATE-TIME:2026-12-16T00:00:00Z\n#EXT-X-SKIP:SKIPPED-SEGMENTS=1\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nseg0.m4s\n#EXT-X-SKIP:SKIPPED-SEGMENTS=1\n",
    ] {
        assert!(
            matches!(
                MediaPlaylist::parse(bad_before_skip),
                Err(HlsFormatError::InvalidTag {
                    tag: "#EXT-X-SKIP",
                    ..
                })
            ),
            "expected #EXT-X-SKIP rejection for:\n{bad_before_skip}"
        );
    }

    // 4. Segmentless #EXT-X-DISCONTINUITY separates pre-discontinuity init_map from post-discontinuity trailing_init_map
    let segmentless_disc_only_post = "\
#EXTM3U
#EXT-X-VERSION:9
#EXT-X-TARGETDURATION:2
#EXT-X-DISCONTINUITY
#EXT-X-MAP:URI=\"post_disc.mp4\"
";
    let parsed_post = MediaPlaylist::parse(segmentless_disc_only_post).unwrap();
    assert_eq!(parsed_post.init_map, None);
    assert!(parsed_post.trailing_discontinuity);
    assert_eq!(
        parsed_post.trailing_init_map,
        Some(InitMap {
            uri: "post_disc.mp4".to_owned(),
            byte_range: None
        })
    );
    let rendered_post = parsed_post.try_to_m3u8().unwrap();
    assert!(
        rendered_post.find("#EXT-X-DISCONTINUITY")
            < rendered_post.find("#EXT-X-MAP:URI=\"post_disc.mp4\"")
    );
    assert_eq!(MediaPlaylist::parse(&rendered_post).unwrap(), parsed_post);

    let segmentless_both_maps = "\
#EXTM3U
#EXT-X-VERSION:9
#EXT-X-TARGETDURATION:2
#EXT-X-MAP:URI=\"pre_disc.mp4\"
#EXT-X-DISCONTINUITY
#EXT-X-MAP:URI=\"post_disc.mp4\"
#EXT-X-PART:DURATION=0.5,URI=\"part_0.m4s\",INDEPENDENT=YES
";
    let parsed_both = MediaPlaylist::parse(segmentless_both_maps).unwrap();
    assert_eq!(
        parsed_both.init_map,
        Some(InitMap {
            uri: "pre_disc.mp4".to_owned(),
            byte_range: None
        })
    );
    assert!(parsed_both.trailing_discontinuity);
    assert_eq!(
        parsed_both.trailing_init_map,
        Some(InitMap {
            uri: "post_disc.mp4".to_owned(),
            byte_range: None
        })
    );
    assert_eq!(
        MediaPlaylist::parse(&parsed_both.try_to_m3u8().unwrap()).unwrap(),
        parsed_both
    );
}

#[test]
fn rfc8216bis_unsigned_numeric_grammar_and_negative_zero_normalization() {
    for invalid_num in [
        "#EXTM3U\n#EXT-X-VERSION:+7\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:+2\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:+1\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:-0.0,\nseg.m4s\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:+1.0,\nseg.m4s\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:1e2,\nseg.m4s\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:.,\nseg.m4s\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-PART:DURATION=-0.0,URI=\"p.m4s\"\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-PART-INF:PART-TARGET=+0.5\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-BYTERANGE:+100@0\n#EXTINF:2.0,\nseg.m4s\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-BYTERANGE:100@+0\n#EXTINF:2.0,\nseg.m4s\n",
        "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=+1000\nv.m3u8\n",
        "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000,RESOLUTION=+1920x1080\nv.m3u8\n",
        "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000,RESOLUTION=1920x+1080\nv.m3u8\n",
        "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=1000,FRAME-RATE=6e1\nv.m3u8\n",
    ] {
        assert!(
            matches!(
                parse_playlist(invalid_num),
                Err(HlsFormatError::InvalidNumber { .. })
            ),
            "expected InvalidNumber for:\n{invalid_num}"
        );
        assert!(HlsPlaylist::inspect_text(invalid_num).parsed.is_err());
    }

    // Valid unsigned 0.0 parses cleanly with positive zero sign bit
    let zero_seg =
        MediaPlaylist::parse("#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:0.0,\nseg.m4s\n").unwrap();
    assert_eq!(zero_seg.segments[0].duration, 0.0);
    assert!(!zero_seg.segments[0].duration.is_sign_negative());

    // Writer normalizes `-0.0` so `#EXTINF:-0.0,` can never be emitted
    let mut neg_zero_media = zero_seg;
    neg_zero_media.segments[0].duration = -0.0;
    let rendered = neg_zero_media.try_to_m3u8().unwrap();
    assert!(rendered.contains("#EXTINF:0.0,\n"));
    assert!(!rendered.contains("-0.0"));
    let reparsed = MediaPlaylist::parse(&rendered).unwrap();
    assert!(!reparsed.segments[0].duration.is_sign_negative());
}

#[test]
fn post_skip_tail_map_is_distinct_from_the_skipped_header_map() {
    for header in ["", "#EXT-X-MAP:URI=\"a.mp4\"\n"] {
        let input = format!(
            "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:10\n\
             {header}#EXT-X-SKIP:SKIPPED-SEGMENTS=2\n#EXT-X-MAP:URI=\"c.mp4\"\n\
             #EXT-X-PART:DURATION=0.5,URI=\"12.0\",INDEPENDENT=YES\n"
        );
        let media = MediaPlaylist::parse(&input).unwrap();
        let report = HlsPlaylist::inspect_text(&input);
        assert_eq!(report.parsed.unwrap(), HlsPlaylist::Media(media.clone()));
        assert_eq!(
            media.init_map.as_ref().map(|m| m.uri.as_str()),
            (!header.is_empty()).then_some("a.mp4")
        );
        assert_eq!(media.trailing_init_map.as_ref().unwrap().uri, "c.mp4");
        let rendered = media.try_to_m3u8().unwrap();
        assert!(rendered.find("#EXT-X-SKIP").unwrap() < rendered.find("c.mp4").unwrap());
        assert_eq!(MediaPlaylist::parse(&rendered).unwrap(), media);
        let map = report.tree.find_by_path("trailing_init_map.uri").unwrap();
        assert_eq!(&input[map.span.byte_range()], "\"c.mp4\"");
    }
}

#[test]
fn ext_x_gap_discontinuity_map_roundtrip_and_singleton_header_validation() {
    // 1. #EXT-X-GAP on full MediaSegment (both before #EXTINF and between #EXTINF and URI) + roundtrip
    let gap_m3u8 = "\
#EXTM3U
#EXT-X-VERSION:8
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:10
#EXT-X-MAP:URI=\"init.mp4\"
#EXTINF:2.0,
seg_10.m4s
#EXT-X-GAP
#EXTINF:2.0,
seg_11.m4s
#EXTINF:2.0,
#EXT-X-GAP
seg_12.m4s
#EXTINF:2.0,
seg_13.m4s
#EXT-X-ENDLIST
";
    let parsed_gap = MediaPlaylist::parse(gap_m3u8).unwrap();
    let inspect_gap = HlsPlaylist::inspect_text(gap_m3u8);
    assert_eq!(
        inspect_gap.parsed.unwrap(),
        HlsPlaylist::Media(parsed_gap.clone())
    );
    assert_eq!(
        parsed_gap
            .segments
            .iter()
            .map(|s| s.gap)
            .collect::<Vec<_>>(),
        vec![false, true, true, false]
    );
    let rendered_gap = parsed_gap.try_to_m3u8().unwrap();
    assert_eq!(rendered_gap.matches("#EXT-X-GAP\n").count(), 2);
    assert_eq!(MediaPlaylist::parse(&rendered_gap).unwrap(), parsed_gap);

    // Reject #EXT-X-GAP with arguments, duplicate #EXT-X-GAP on same segment, or dangling #EXT-X-GAP
    for bad_gap in [
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-GAP:YES\n#EXTINF:2.0,\nseg.m4s\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-GAP\n#EXT-X-GAP\n#EXTINF:2.0,\nseg.m4s\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-GAP\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-GAP\n#EXT-X-ENDLIST\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-GAP\n#EXT-X-PRELOAD-HINT:TYPE=PART,URI=\"h.m4s\"\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-GAP\n#EXT-X-RENDITION-REPORT:URI=\"r.m3u8\",LAST-MSN=1\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-GAP\n#EXT-X-SKIP:SKIPPED-SEGMENTS=1\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-GAP\n#EXT-X-PART:DURATION=0.5,URI=\"p.m4s\",GAP=YES\n",
    ] {
        let plain_err = parse_playlist(bad_gap).unwrap_err();
        let inspect_rep = HlsPlaylist::inspect_text(bad_gap);
        let inspect_err = inspect_rep.parsed.unwrap_err();
        assert_eq!(plain_err.to_string(), inspect_err.to_string());
        assert!(!inspect_rep.tree.diagnostics.is_empty());
    }

    // 2. #EXT-X-DISCONTINUITY emitted BEFORE #EXT-X-MAP and resets active_map so identical URI roundtrips
    let disc_same_map = "\
#EXTM3U
#EXT-X-VERSION:7
#EXT-X-TARGETDURATION:2
#EXT-X-MEDIA-SEQUENCE:0
#EXT-X-MAP:URI=\"init.mp4\"
#EXTINF:2.0,
seg_0.m4s
#EXT-X-DISCONTINUITY
#EXT-X-MAP:URI=\"init.mp4\"
#EXTINF:2.0,
seg_1.m4s
#EXT-X-DISCONTINUITY
#EXT-X-MAP:URI=\"init.mp4\"
#EXT-X-PART:DURATION=0.5,URI=\"part_2_0.m4s\",INDEPENDENT=YES
";
    let parsed_disc = MediaPlaylist::parse(disc_same_map).unwrap();
    assert_eq!(
        parsed_disc.segments[0].init_map,
        Some(InitMap {
            uri: "init.mp4".to_owned(),
            byte_range: None
        })
    );
    assert!(parsed_disc.segments[1].discontinuity);
    assert_eq!(
        parsed_disc.segments[1].init_map,
        Some(InitMap {
            uri: "init.mp4".to_owned(),
            byte_range: None
        })
    );
    assert!(parsed_disc.trailing_discontinuity);
    assert_eq!(
        parsed_disc.trailing_init_map,
        Some(InitMap {
            uri: "init.mp4".to_owned(),
            byte_range: None
        })
    );
    let rendered_disc = parsed_disc.try_to_m3u8().unwrap();
    assert!(rendered_disc.contains(
        "seg_0.m4s\n#EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:2.0,\nseg_1.m4s"
    ));
    assert!(
        rendered_disc
            .contains("seg_1.m4s\n#EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXT-X-PART:")
    );
    assert_eq!(MediaPlaylist::parse(&rendered_disc).unwrap(), parsed_disc);

    // Also test when header `media.init_map` matches post-discontinuity `seg.init_map`!
    let mut header_map_disc = parsed_disc;
    header_map_disc.init_map = header_map_disc.segments[0].init_map.take();
    let rendered_hdr_disc = header_map_disc.try_to_m3u8().unwrap();
    assert!(rendered_hdr_disc.contains(
        "seg_0.m4s\n#EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:2.0,\nseg_1.m4s"
    ));
    assert_eq!(
        MediaPlaylist::parse(&rendered_hdr_disc).unwrap().segments[1].init_map,
        header_map_disc.init_map
    );

    // 3. Reject duplicate singleton playlist headers and misplaced #EXT-X-DISCONTINUITY-SEQUENCE / #EXT-X-MEDIA-SEQUENCE
    for bad_headers in [
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-ENDLIST\n#EXT-X-ENDLIST\n",
        "#EXTM3U\n#EXT-X-INDEPENDENT-SEGMENTS\n#EXT-X-INDEPENDENT-SEGMENTS\n#EXT-X-TARGETDURATION:2\n",
        "#EXTM3U\n#EXT-X-INDEPENDENT-SEGMENTS\n#EXT-X-TARGETDURATION:2\n#EXT-X-INDEPENDENT-SEGMENTS\n",
        "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=100\nv.m3u8\n#EXT-X-INDEPENDENT-SEGMENTS\n#EXT-X-INDEPENDENT-SEGMENTS\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-TARGETDURATION:4\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-DISCONTINUITY-SEQUENCE:1\n#EXT-X-DISCONTINUITY-SEQUENCE:2\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXT-X-PLAYLIST-TYPE:EVENT\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES\n#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=NO\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-PART-INF:PART-TARGET=0.5\n#EXT-X-PART-INF:PART-TARGET=1.0\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXTINF:2.0,\nseg0.m4s\n#EXT-X-DISCONTINUITY-SEQUENCE:1\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-PART:DURATION=0.5,URI=\"p0.m4s\"\n#EXT-X-DISCONTINUITY-SEQUENCE:1\n#EXTINF:2.0,\nseg0.m4s\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-DISCONTINUITY\n#EXT-X-DISCONTINUITY-SEQUENCE:1\n#EXTINF:2.0,\nseg0.m4s\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-SKIP:SKIPPED-SEGMENTS=1\n#EXT-X-DISCONTINUITY-SEQUENCE:1\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-PART:DURATION=0.5,URI=\"p0.m4s\"\n#EXT-X-MEDIA-SEQUENCE:5\n#EXTINF:2.0,\nseg0.m4s\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-DISCONTINUITY\n#EXT-X-MEDIA-SEQUENCE:5\n#EXTINF:2.0,\nseg0.m4s\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-SKIP:SKIPPED-SEGMENTS=1\n#EXT-X-MEDIA-SEQUENCE:5\n",
    ] {
        let plain_err = parse_playlist(bad_headers).unwrap_err();
        let inspect_rep = HlsPlaylist::inspect_text(bad_headers);
        let inspect_err = inspect_rep.parsed.unwrap_err();
        assert_eq!(
            plain_err.to_string(),
            inspect_err.to_string(),
            "Plain vs Inspect mismatch on:\n{bad_headers}"
        );
        assert!(!inspect_rep.tree.diagnostics.is_empty());
    }
}
