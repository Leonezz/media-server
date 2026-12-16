use super::*;

const PARTS_HEAD: &str =
    "#EXTM3U\n#EXT-X-VERSION:9\n#EXT-X-TARGETDURATION:2\n#EXT-X-PART-INF:PART-TARGET=0.5\n";

#[test]
fn switching_mid_segment_keeps_random_access_barriers() {
    let master = Url::parse("https://example.org/master.m3u8").unwrap();
    let role = HlsTrackRole::Primary;
    let playlists = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=2000\nlayers/high/index.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=500\nlayers/low/index.m3u8\n";
    let first = format!(
        "{PARTS_HEAD}#EXT-X-MEDIA-SEQUENCE:10\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXT-X-PART:DURATION=0.5,URI=\"0.m4s\",INDEPENDENT=YES\n"
    );
    for ordered in [false, true] {
        let mut engine = HlsPullEngine::new(
            HlsPullMode::AutoLowLatency,
            Some("low".into()),
            Default::default(),
        )
        .with_require_complete(ordered);
        engine
            .schedule_playlist_for(role, &master, playlists)
            .unwrap();
        let HlsAction::FetchPlaylist { url, .. } = engine.next_action() else {
            panic!()
        };
        engine.schedule_playlist_for(role, &url, &first).unwrap();
        let HlsAction::FetchInit { init, .. } = engine.next_action() else {
            panic!()
        };
        engine.note_init_fetched(role, init);
        assert!(matches!(
            engine.next_action(),
            HlsAction::FetchPart {
                msn: 10,
                part: 0,
                ..
            }
        ));
        engine.note_part_fetched(role, 10, 0);
        assert!(engine.set_preferred_layer(Some("high".into())));
        let HlsAction::FetchPlaylist { url, .. } = engine.next_action() else {
            panic!()
        };
        let high = format!(
            "{first}#EXT-X-PART:DURATION=0.5,URI=\"1.m4s\",INDEPENDENT=NO\n#EXT-X-PART:DURATION=0.5,URI=\"2.m4s\",INDEPENDENT=YES\n"
        );
        engine.schedule_playlist_for(role, &url, &high).unwrap();
        if ordered {
            let HlsAction::FetchPlaylist { url: old, .. } = engine.next_action() else {
                panic!("old layer must supply the dependent part")
            };
            assert!(old.path().contains("/low/"));
            engine.schedule_playlist_for(role, &old, &high).unwrap();
            assert!(
                matches!(engine.next_action(), HlsAction::FetchPart{part:1,url,..} if url.path().contains("/low/"))
            );
            engine.note_part_fetched(role, 10, 1);
            let HlsAction::FetchPlaylist { url: candidate, .. } = engine.next_action() else {
                panic!("switch after the previous part commits")
            };
            assert_eq!(candidate, url);
            engine
                .schedule_playlist_for(role, &candidate, &high)
                .unwrap();
            assert!(
                matches!(engine.next_action(), HlsAction::FetchInit{init,..} if init.url.path().contains("/high/"))
            );
            assert!(
                matches!(engine.next_action(), HlsAction::FetchPart{part:2,url,..} if url.path().contains("/high/"))
            );
            assert_eq!(engine.parts_skipped(), 0);
        } else {
            assert!(matches!(engine.next_action(), HlsAction::FetchInit { .. }));
            assert!(matches!(
                engine.next_action(),
                HlsAction::FetchPart {
                    msn: 10,
                    part: 2,
                    ..
                }
            ));
            assert!(engine.primary.awaiting_video_keyframe);
            assert_eq!(engine.parts_skipped(), 1);
        }
    }
}

#[test]
fn partial_segment_promoted_to_full_is_finished_before_the_next_msn() {
    let role = HlsTrackRole::Primary;
    let url = Url::parse("https://example.org/index.m3u8").unwrap();
    let first = format!(
        "{PARTS_HEAD}#EXT-X-MEDIA-SEQUENCE:10\n#EXT-X-PART:DURATION=0.5,URI=\"0.m4s\",INDEPENDENT=YES\n"
    );
    for ordered in [true, false] {
        for trailer in [
            "",
            "#EXT-X-PART:DURATION=0.5,URI=\"12.0.m4s\",INDEPENDENT=YES\n",
        ] {
            let mut engine =
                HlsPullEngine::new(HlsPullMode::AutoLowLatency, None, Default::default())
                    .with_require_complete(ordered);
            engine.schedule_playlist_for(role, &url, &first).unwrap();
            assert!(matches!(
                engine.next_action(),
                HlsAction::FetchPart {
                    msn: 10,
                    part: 0,
                    ..
                }
            ));
            engine.note_part_fetched(role, 10, 0);
            let full = format!(
                "{PARTS_HEAD}#EXT-X-MEDIA-SEQUENCE:10\n#EXTINF:1.5,\n10.m4s\n#EXTINF:1,\n11.m4s\n{trailer}#EXT-X-ENDLIST\n"
            );
            engine.schedule_playlist_for(role, &url, &full).unwrap();
            assert!(matches!(
                engine.next_action(),
                HlsAction::FetchSegment { msn: 10, .. }
            ));
            engine.note_segment_fetched(role, 10);
            assert!(matches!(
                engine.next_action(),
                HlsAction::FetchSegment { msn: 11, .. }
            ));
            assert_eq!(engine.parts_skipped(), 0);
        }
    }
}

#[test]
fn a_retried_trailing_part_is_resolved_once_by_promotion_or_eviction() {
    let role = HlsTrackRole::Primary;
    let url = Url::parse("https://example.org/index.m3u8").unwrap();
    let first = format!(
        "{PARTS_HEAD}#EXT-X-MEDIA-SEQUENCE:10\n#EXT-X-PART:DURATION=0.5,URI=\"10.0.m4s\",INDEPENDENT=YES\n"
    );
    for ordered in [true, false] {
        for promoted in [true, false] {
            let mut engine =
                HlsPullEngine::new(HlsPullMode::AutoLowLatency, None, Default::default())
                    .with_require_complete(ordered);
            engine.schedule_playlist_for(role, &url, &first).unwrap();
            assert!(matches!(
                engine.next_action(),
                HlsAction::FetchPart {
                    msn: 10,
                    part: 0,
                    ..
                }
            ));
            engine.schedule_missing_part(role, 10, 0).unwrap();
            assert!(matches!(
                engine.next_action(),
                HlsAction::WaitThenReload { .. }
            ));
            let next = if promoted {
                "10\n#EXTINF:1,\n10.m4s\n"
            } else {
                "11\n"
            };
            let next = format!(
                "{PARTS_HEAD}#EXT-X-MEDIA-SEQUENCE:{next}#EXTINF:1,\n11.m4s\n#EXT-X-ENDLIST\n"
            );
            let result = engine.schedule_playlist_for(role, &url, &next);
            if ordered && !promoted {
                assert!(matches!(
                    result,
                    Err(HlsClientError::MissingPart { msn: 10, part: 0 })
                ));
                continue;
            }
            result.unwrap();
            if promoted {
                assert!(matches!(
                    engine.next_action(),
                    HlsAction::FetchSegment { msn: 10, .. }
                ));
                engine.note_segment_fetched(role, 10);
            }
            assert!(matches!(
                engine.next_action(),
                HlsAction::FetchSegment { msn: 11, .. }
            ));
            assert_eq!(engine.parts_skipped(), u64::from(!promoted));
            assert_eq!(engine.segments_skipped(), 0);
        }
    }
}

#[test]
fn a_later_gap_does_not_commit_over_an_earlier_part_retry() {
    let role = HlsTrackRole::Primary;
    let url = Url::parse("https://example.org/index.m3u8").unwrap();
    let playlist = format!(
        "{PARTS_HEAD}#EXT-X-MEDIA-SEQUENCE:10\n#EXT-X-PART:DURATION=0.5,URI=\"0.m4s\",INDEPENDENT=YES\n#EXT-X-PART:DURATION=0.5,URI=\"1.m4s\",GAP=YES\n#EXT-X-PART:DURATION=0.5,URI=\"2.m4s\",INDEPENDENT=YES\n#EXTINF:1.5,\n10.m4s\n#EXT-X-ENDLIST\n"
    );
    let mut engine = HlsPullEngine::new(HlsPullMode::AutoLowLatency, None, Default::default());
    for attempt in 0..2 {
        engine.schedule_playlist_for(role, &url, &playlist).unwrap();
        assert!(matches!(
            engine.next_action(),
            HlsAction::FetchPart {
                msn: 10,
                part: 0,
                ..
            }
        ));
        if attempt == 0 {
            engine.schedule_missing_part(role, 10, 0).unwrap();
            assert!(matches!(
                engine.next_action(),
                HlsAction::WaitThenReload { .. }
            ));
        } else {
            engine.note_part_fetched(role, 10, 0);
        }
    }
    assert!(matches!(
        engine.next_action(),
        HlsAction::FetchPart {
            msn: 10,
            part: 2,
            ..
        }
    ));
    engine.note_part_fetched(role, 10, 2);
    assert!(matches!(engine.next_action(), HlsAction::Finished));
    assert_eq!(engine.parts_skipped(), 1);
}

#[test]
fn discontinuity_requires_independent_access_and_ambiguous_delta_reloads_full_once() {
    let role = HlsTrackRole::Primary;
    let url = Url::parse("https://example.org/index.m3u8").unwrap();
    let mut engine = HlsPullEngine::new(HlsPullMode::AutoLowLatency, None, Default::default());
    let head = format!("{PARTS_HEAD}#EXT-X-MEDIA-SEQUENCE:10\n#EXT-X-MAP:URI=\"init.mp4\"\n");
    let initial = format!("{head}#EXTINF:1,\n10.m4s\n");
    engine.schedule_playlist_for(role, &url, &initial).unwrap();
    let HlsAction::FetchInit { init, .. } = engine.next_action() else {
        panic!()
    };
    engine.note_init_fetched(role, init);
    engine.note_segment_fetched(role, 10);
    let next = format!(
        "{initial}#EXT-X-DISCONTINUITY\n#EXT-X-PART:DURATION=0.5,URI=\"11.0.m4s\"\n#EXT-X-PART:DURATION=0.5,URI=\"11.1.m4s\",INDEPENDENT=YES\n#EXTINF:1,\n11.m4s\n"
    );
    engine.schedule_playlist_for(role, &url, &next).unwrap();
    let HlsAction::FetchInit { init, .. } = engine.next_action() else {
        panic!()
    };
    assert_eq!(init.discontinuity_sequence, 1);
    engine.note_init_fetched(role, init);
    assert!(matches!(
        engine.next_action(),
        HlsAction::FetchPart {
            msn: 11,
            part: 1,
            ..
        }
    ));
    assert!(engine.primary.awaiting_video_keyframe);
    engine.note_part_fetched(role, 11, 1);
    let delta = format!("{head}#EXT-X-SKIP:SKIPPED-SEGMENTS=2\n#EXTINF:1,\n12.m4s\n");
    engine.schedule_playlist_for(role, &url, &delta).unwrap();
    assert!(matches!(
        engine.next_action(),
        HlsAction::FetchPlaylist { .. }
    ));
    engine
        .schedule_playlist_for(role, &url, &format!("{next}#EXTINF:1,\n12.m4s\n"))
        .unwrap();
    assert!(matches!(
        engine.next_action(),
        HlsAction::FetchSegment { msn: 12, .. }
    ));
}

#[test]
fn reload_delays_must_fit_a_timer() {
    let role = HlsTrackRole::Primary;
    let url = Url::parse("https://example.org/index.m3u8").unwrap();
    for playlist in [
        "#EXTM3U\n#EXT-X-TARGETDURATION:18446744073709551615\n#EXTINF:1,\n10.m4s\n",
        "#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-PART-INF:PART-TARGET=1e30\n#EXT-X-PART:DURATION=0.5,URI=\"11.0.m4s\",INDEPENDENT=YES\n",
    ] {
        let mut engine = HlsPullEngine::new(HlsPullMode::AutoLowLatency, None, Default::default());
        assert!(engine.schedule_playlist_for(role, &url, playlist).is_err());
    }
}

#[test]
fn discontinuity_survives_a_skipped_first_part_or_sliding_eviction() {
    let url = Url::parse("https://example.org/index.m3u8").unwrap();
    let role = HlsTrackRole::Primary;
    let initial = format!(
        "{PARTS_HEAD}#EXT-X-MEDIA-SEQUENCE:10\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:1,\n10.m4s\n"
    );
    for slid in [false, true] {
        let mut engine = HlsPullEngine::new(HlsPullMode::AutoLowLatency, None, Default::default());
        engine.schedule_playlist_for(role, &url, &initial).unwrap();
        assert!(matches!(engine.next_action(), HlsAction::FetchInit { .. }));
        engine.note_init_fetched(role, init_at(&url.join("init.mp4").unwrap(), 0));
        assert!(matches!(
            engine.next_action(),
            HlsAction::FetchSegment { msn: 10, .. }
        ));
        engine.note_segment_fetched(role, 10);
        let next = if slid {
            format!(
                "{PARTS_HEAD}#EXT-X-MEDIA-SEQUENCE:12\n#EXT-X-DISCONTINUITY-SEQUENCE:1\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:1,\n12.m4s\n"
            )
        } else {
            let gap = format!(
                "{PARTS_HEAD}#EXT-X-MEDIA-SEQUENCE:11\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXT-X-DISCONTINUITY\n#EXT-X-PART:DURATION=0.5,URI=\"11.0.m4s\",GAP=YES\n"
            );
            engine.schedule_playlist_for(role, &url, &gap).unwrap();
            assert!(matches!(
                engine.next_action(),
                HlsAction::WaitThenReload { .. }
            ));
            format!("{gap}#EXT-X-PART:DURATION=0.5,URI=\"11.1.m4s\",INDEPENDENT=YES\n")
        };
        for _ in 0..2 {
            engine.schedule_playlist_for(role, &url, &next).unwrap();
            assert_eq!(
                engine.next_action(),
                HlsAction::FetchInit {
                    role,
                    init: init_at(&url.join("init.mp4").unwrap(), 1),
                },
                "an uncommitted init must be fetched again"
            );
        }
        if slid {
            assert!(matches!(
                engine.next_action(),
                HlsAction::FetchSegment { msn: 12, .. }
            ));
        } else {
            assert!(matches!(
                engine.next_action(),
                HlsAction::FetchPart {
                    msn: 11,
                    part: 1,
                    ..
                }
            ));
        }
    }
}

#[test]
fn ll_hls_blocking_query_omits_part_when_no_parts_and_prevents_spin_loops() {
    let mut engine = HlsPullEngine::new(
        HlsPullMode::AutoLowLatency,
        None,
        Fmp4StreamDemuxConfig::default(),
    );
    let url = Url::parse("http://127.0.0.1:8000/hls/live/index.m3u8?token=t1").unwrap();

    // 1. CAN-BLOCK-RELOAD=YES without #EXT-X-PART-INF -> _HLS_msn only, NO _HLS_part!
    let m3u8_no_parts = "#EXTM3U\n\
#EXT-X-VERSION:9\n\
#EXT-X-TARGETDURATION:2\n\
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES\n\
#EXT-X-MEDIA-SEQUENCE:5\n\
#EXT-X-MAP:URI=\"init.mp4\"\n\
#EXTINF:2.0,\n\
seg_5.m4s\n";
    let _init = {
        engine
            .schedule_playlist_for(HlsTrackRole::Primary, &url, m3u8_no_parts)
            .unwrap();
        engine.next_action()
    };
    let init_url = Url::parse("http://127.0.0.1:8000/hls/live/init.mp4?token=t1").unwrap();
    engine.note_init_fetched(HlsTrackRole::Primary, init_at(&init_url, 0));
    let _seg = engine.next_action();
    engine.note_segment_fetched(HlsTrackRole::Primary, 5);
    let reload = engine.next_action();
    assert_eq!(
        reload,
        HlsAction::FetchPlaylist {
            role: HlsTrackRole::Primary,
            url: Url::parse("http://127.0.0.1:8000/hls/live/index.m3u8?token=t1&_HLS_msn=6")
                .unwrap(),
        }
    );

    // 2. If server returns identical playlist immediately on blocking reload -> MUST emit WaitThenReload!
    let blocking_url =
        Url::parse("http://127.0.0.1:8000/hls/live/index.m3u8?token=t1&_HLS_msn=6").unwrap();
    engine
        .schedule_playlist_for(HlsTrackRole::Primary, &blocking_url, m3u8_no_parts)
        .unwrap();
    match engine.next_action() {
        HlsAction::WaitThenReload { delay, .. } => {
            assert!(delay >= Duration::from_millis(150));
        }
        other => panic!("expected WaitThenReload on unchanged playlist, got {other:?}"),
    }

    // 3. HTTP 400/501 fallback disables blocking reload and strips _HLS_* params.
    engine.schedule_blocking_reload_fallback(HlsTrackRole::Primary);
    let fallback = engine.next_action();
    assert_eq!(
        fallback,
        HlsAction::FetchPlaylist {
            role: HlsTrackRole::Primary,
            url: url.clone(),
        }
    );

    // 4. Repeated 404 on same part/segment backs off and skips on second 404 instead of spinning.
    let m3u8_next = "#EXTM3U\n\
#EXT-X-VERSION:9\n\
#EXT-X-TARGETDURATION:2\n\
#EXT-X-MEDIA-SEQUENCE:5\n\
#EXT-X-MAP:URI=\"init.mp4\"\n\
#EXTINF:2.0,\n\
seg_5.m4s\n\
#EXTINF:2.0,\n\
seg_6.m4s\n";
    let act1 = {
        engine
            .schedule_playlist_for(HlsTrackRole::Primary, &url, m3u8_next)
            .unwrap();
        engine.next_action()
    };
    assert!(matches!(act1, HlsAction::FetchSegment { msn: 6, .. }));
    let retry1 = {
        engine
            .schedule_missing_segment(HlsTrackRole::Primary, 6)
            .unwrap();
        engine.next_action()
    };
    assert!(matches!(retry1, HlsAction::WaitThenReload { .. }));
    // Reload still lists seg_6 -> fetches once more -> second 404 marks seg_6 skipped!
    let act2 = {
        engine
            .schedule_playlist_for(HlsTrackRole::Primary, &url, m3u8_next)
            .unwrap();
        engine.next_action()
    };
    assert!(matches!(act2, HlsAction::FetchSegment { msn: 6, .. }));
    let retry2 = {
        engine
            .schedule_missing_segment(HlsTrackRole::Primary, 6)
            .unwrap();
        engine.next_action()
    };
    assert!(matches!(retry2, HlsAction::WaitThenReload { .. }));
    let act3 = {
        engine
            .schedule_playlist_for(HlsTrackRole::Primary, &url, m3u8_next)
            .unwrap();
        engine.next_action()
    };
    assert!(
        matches!(act3, HlsAction::WaitThenReload { .. }),
        "seg_6 must be skipped after second 404, got {act3:?}"
    );
}

#[test]
fn vod_endlist_missing_middle_segment_and_part_handle_ordered_vs_live_recovery() {
    let url = Url::parse("http://127.0.0.1:8000/vod/index.m3u8").unwrap();
    let vod_m3u8 = "#EXTM3U\n\
#EXT-X-VERSION:7\n\
#EXT-X-TARGETDURATION:1\n\
#EXT-X-MEDIA-SEQUENCE:0\n\
#EXT-X-MAP:URI=\"init.mp4\"\n\
#EXTINF:1.0,\n\
seg_0.m4s\n\
#EXTINF:1.0,\n\
seg_1.m4s\n\
#EXTINF:1.0,\n\
seg_2.m4s\n\
#EXTINF:1.0,\n\
seg_3.m4s\n\
#EXT-X-ENDLIST\n";
    let init_url = Url::parse("http://127.0.0.1:8000/vod/init.mp4").unwrap();

    // 1. Ordered (`require_complete = true`): second 404 on segment #2 (`msn = 1`) explicitly reports MissingSegment!
    let mut ordered = HlsPullEngine::new(
        HlsPullMode::StandardSegments,
        None,
        Fmp4StreamDemuxConfig::default(),
    )
    .with_require_complete(true);
    assert!(matches!(
        {
            ordered
                .schedule_playlist_for(HlsTrackRole::Primary, &url, vod_m3u8)
                .unwrap();
            ordered.next_action()
        },
        HlsAction::FetchInit { .. }
    ));
    ordered.note_init_fetched(HlsTrackRole::Primary, init_at(&init_url, 0));
    assert!(matches!(
        ordered.next_action(),
        HlsAction::FetchSegment { msn: 0, .. }
    ));
    ordered.note_segment_fetched(HlsTrackRole::Primary, 0);
    assert!(matches!(
        ordered.next_action(),
        HlsAction::FetchSegment { msn: 1, .. }
    ));
    assert!(matches!(
        {
            ordered
                .schedule_missing_segment(HlsTrackRole::Primary, 1)
                .unwrap();
            ordered.next_action()
        },
        HlsAction::WaitThenReload { .. }
    ));
    assert!(matches!(
        {
            ordered
                .schedule_playlist_for(HlsTrackRole::Primary, &url, vod_m3u8)
                .unwrap();
            ordered.next_action()
        },
        HlsAction::FetchSegment { msn: 1, .. }
    ));
    let err = ordered
        .schedule_missing_segment(HlsTrackRole::Primary, 1)
        .unwrap_err();
    assert!(matches!(err, HlsClientError::MissingSegment { msn: 1 }));

    // 2. Live (`require_complete = false`): skips missing segment #2 (`msn = 1`) and delivers segments #3 and #4!
    let mut live = HlsPullEngine::new(
        HlsPullMode::StandardSegments,
        None,
        Fmp4StreamDemuxConfig::default(),
    );
    let _ = {
        live.schedule_playlist_for(HlsTrackRole::Primary, &url, vod_m3u8)
            .unwrap();
        live.next_action()
    };
    live.note_init_fetched(HlsTrackRole::Primary, init_at(&init_url, 0));
    assert!(matches!(
        live.next_action(),
        HlsAction::FetchSegment { msn: 0, .. }
    ));
    live.note_segment_fetched(HlsTrackRole::Primary, 0);
    assert!(matches!(
        live.next_action(),
        HlsAction::FetchSegment { msn: 1, .. }
    ));
    assert!(matches!(
        {
            live.schedule_missing_segment(HlsTrackRole::Primary, 1)
                .unwrap();
            live.next_action()
        },
        HlsAction::WaitThenReload { .. }
    ));
    assert!(matches!(
        {
            live.schedule_playlist_for(HlsTrackRole::Primary, &url, vod_m3u8)
                .unwrap();
            live.next_action()
        },
        HlsAction::FetchSegment { msn: 1, .. }
    ));
    let after_skip = {
        live.schedule_missing_segment(HlsTrackRole::Primary, 1)
            .unwrap();
        live.next_action()
    };
    assert!(
        matches!(after_skip, HlsAction::FetchSegment { msn: 2, .. }),
        "expected segment 2 after skipping missing segment 1, got {after_skip:?}"
    );
    live.note_segment_fetched(HlsTrackRole::Primary, 2);
    assert!(matches!(
        live.next_action(),
        HlsAction::FetchSegment { msn: 3, .. }
    ));
    live.note_segment_fetched(HlsTrackRole::Primary, 3);
    assert_eq!(live.next_action(), HlsAction::Finished);
    assert_eq!(live.segments_skipped(), 1);

    // 3. Missing EXT-X-PART in ENDLIST playlist: Ordered fails with MissingPart; Live skips dependent part and recovers at next INDEPENDENT=YES part!
    let ll_vod_m3u8 = "#EXTM3U\n\
#EXT-X-VERSION:9\n\
#EXT-X-TARGETDURATION:2\n\
#EXT-X-PART-INF:PART-TARGET=0.5\n\
#EXT-X-MEDIA-SEQUENCE:0\n\
#EXT-X-MAP:URI=\"init.mp4\"\n\
#EXT-X-PART:DURATION=0.5,URI=\"p0_0.m4s\",INDEPENDENT=YES\n\
#EXT-X-PART:DURATION=0.5,URI=\"p0_1.m4s\"\n\
#EXT-X-PART:DURATION=0.5,URI=\"p0_2.m4s\"\n\
#EXT-X-PART:DURATION=0.5,URI=\"p0_3.m4s\",INDEPENDENT=YES\n\
#EXTINF:2.0,\n\
seg_0.m4s\n\
#EXT-X-ENDLIST\n";

    let mut ll_ordered = HlsPullEngine::new(
        HlsPullMode::AutoLowLatency,
        None,
        Fmp4StreamDemuxConfig::default(),
    )
    .with_require_complete(true);
    let _ = {
        ll_ordered
            .schedule_playlist_for(HlsTrackRole::Primary, &url, ll_vod_m3u8)
            .unwrap();
        ll_ordered.next_action()
    };
    ll_ordered.note_init_fetched(HlsTrackRole::Primary, init_at(&init_url, 0));
    assert!(matches!(
        ll_ordered.next_action(),
        HlsAction::FetchPart {
            msn: 0,
            part: 0,
            ..
        }
    ));
    ll_ordered.note_part_fetched(HlsTrackRole::Primary, 0, 0);
    assert!(matches!(
        ll_ordered.next_action(),
        HlsAction::FetchPart {
            msn: 0,
            part: 1,
            ..
        }
    ));
    let _ = {
        ll_ordered
            .schedule_missing_part(HlsTrackRole::Primary, 0, 1)
            .unwrap();
        ll_ordered.next_action()
    };
    let _ = {
        ll_ordered
            .schedule_playlist_for(HlsTrackRole::Primary, &url, ll_vod_m3u8)
            .unwrap();
        ll_ordered.next_action()
    };
    let part_err = ll_ordered
        .schedule_missing_part(HlsTrackRole::Primary, 0, 1)
        .unwrap_err();
    assert!(matches!(
        part_err,
        HlsClientError::MissingPart { msn: 0, part: 1 }
    ));

    let mut ll_live = HlsPullEngine::new(
        HlsPullMode::AutoLowLatency,
        None,
        Fmp4StreamDemuxConfig::default(),
    );
    let _ = {
        ll_live
            .schedule_playlist_for(HlsTrackRole::Primary, &url, ll_vod_m3u8)
            .unwrap();
        ll_live.next_action()
    };
    ll_live.note_init_fetched(HlsTrackRole::Primary, init_at(&init_url, 0));
    let _ = ll_live.next_action(); // part 0
    ll_live.note_part_fetched(HlsTrackRole::Primary, 0, 0);
    let _ = ll_live.next_action(); // part 1
    let _ = {
        ll_live
            .schedule_missing_part(HlsTrackRole::Primary, 0, 1)
            .unwrap();
        ll_live.next_action()
    };
    let _ = {
        ll_live
            .schedule_playlist_for(HlsTrackRole::Primary, &url, ll_vod_m3u8)
            .unwrap();
        ll_live.next_action()
    };
    // Second 404 on part 1 skips part 1 AND dependent non-independent part 2, recovering at INDEPENDENT=YES part 3!
    let recovered = {
        ll_live
            .schedule_missing_part(HlsTrackRole::Primary, 0, 1)
            .unwrap();
        ll_live.next_action()
    };
    assert!(
        matches!(
            recovered,
            HlsAction::FetchPart {
                msn: 0,
                part: 3,
                ..
            }
        ),
        "expected recovery at independent part (0, 3), got {recovered:?}"
    );
    ll_live.note_part_fetched(HlsTrackRole::Primary, 0, 3);
    assert_eq!(ll_live.next_action(), HlsAction::Finished);
    assert_eq!(ll_live.parts_skipped(), 2);
}

#[test]
fn live_sliding_window_large_sequence_jump_advances_watermark_in_o_window() {
    let url = Url::parse("http://127.0.0.1:8000/hls/live/index.m3u8").unwrap();
    let make_window = |start_msn: u64| -> String {
        format!(
            "#EXTM3U\n\
#EXT-X-VERSION:7\n\
#EXT-X-TARGETDURATION:2\n\
#EXT-X-MEDIA-SEQUENCE:{start_msn}\n\
#EXT-X-MAP:URI=\"init.mp4\"\n\
#EXTINF:2.0,\n\
seg_{}.m4s\n\
#EXTINF:2.0,\n\
seg_{}.m4s\n\
#EXTINF:2.0,\n\
seg_{}.m4s\n",
            start_msn,
            start_msn + 1,
            start_msn + 2
        )
    };
    let init_url = Url::parse("http://127.0.0.1:8000/hls/live/init.mp4").unwrap();

    for gap in [10u64, 10_000_000u64] {
        // 1. Live mode: fixed 3-segment window jumps across `gap` missing MSNs in O(window).
        let mut live = HlsPullEngine::new(
            HlsPullMode::StandardSegments,
            None,
            Fmp4StreamDemuxConfig::default(),
        );
        let w0 = make_window(0);
        assert!(matches!(
            {
                live.schedule_playlist_for(HlsTrackRole::Primary, &url, &w0)
                    .unwrap();
                live.next_action()
            },
            HlsAction::FetchInit { .. }
        ));
        live.note_init_fetched(HlsTrackRole::Primary, init_at(&init_url, 0));
        while let HlsAction::FetchSegment { msn, .. } = live.next_action() {
            live.note_segment_fetched(HlsTrackRole::Primary, msn);
        }
        assert!(live.primary.consumed_segments.len() <= 3);

        // Next expected MSN is 3; reload jumps to `3 + gap`.
        let jumped_start = 3 + gap;
        let w1 = make_window(jumped_start);
        let next = {
            live.schedule_playlist_for(HlsTrackRole::Primary, &url, &w1)
                .unwrap();
            live.next_action()
        };
        assert!(matches!(
            next,
            HlsAction::FetchSegment { msn, .. } if msn == jumped_start
        ));
        assert_eq!(live.segments_skipped(), gap);
        assert!(
            live.primary.consumed_segments.len() <= 3,
            "consumed_segments size ({}) must remain bounded by window size",
            live.primary.consumed_segments.len()
        );

        // 2. Ordered mode: reports the exact earliest missing MSN (`3`) in O(window).
        let mut ordered = HlsPullEngine::new(
            HlsPullMode::StandardSegments,
            None,
            Fmp4StreamDemuxConfig::default(),
        )
        .with_require_complete(true);
        let _ = {
            ordered
                .schedule_playlist_for(HlsTrackRole::Primary, &url, &w0)
                .unwrap();
            ordered.next_action()
        };
        ordered.note_init_fetched(HlsTrackRole::Primary, init_at(&init_url, 0));
        while let HlsAction::FetchSegment { msn, .. } = ordered.next_action() {
            ordered.note_segment_fetched(HlsTrackRole::Primary, msn);
        }
        let err = ordered
            .schedule_playlist_for(HlsTrackRole::Primary, &url, &w1)
            .unwrap_err();
        assert!(
            matches!(err, HlsClientError::MissingSegment { msn: 3 }),
            "expected MissingSegment {{ msn: 3 }}, got {err:?}"
        );
    }
}

#[test]
fn ordered_ll_switch_rolls_over_trailing_segment_boundary_and_live_blocking_reload() {
    let master = Url::parse("https://example.org/master.m3u8").unwrap();
    let role = HlsTrackRole::Primary;
    let master_m3u8 = "#EXTM3U\n\
#EXT-X-STREAM-INF:BANDWIDTH=2000\n\
layers/high/index.m3u8\n\
#EXT-X-STREAM-INF:BANDWIDTH=500\n\
layers/low/index.m3u8\n";
    let trailing_seg10 = format!(
        "{PARTS_HEAD}#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES\n\
#EXT-X-MEDIA-SEQUENCE:10\n\
#EXT-X-MAP:URI=\"init.mp4\"\n\
#EXT-X-PART:DURATION=0.5,URI=\"10.0.m4s\",INDEPENDENT=YES\n\
#EXT-X-PART:DURATION=0.5,URI=\"10.1.m4s\"\n\
#EXT-X-PART:DURATION=0.5,URI=\"10.2.m4s\"\n\
#EXT-X-PART:DURATION=0.5,URI=\"10.3.m4s\"\n"
    );
    let with_seg11_part0 = format!(
        "{PARTS_HEAD}#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES\n\
#EXT-X-MEDIA-SEQUENCE:10\n\
#EXT-X-MAP:URI=\"init.mp4\"\n\
#EXT-X-PART:DURATION=0.5,URI=\"10.0.m4s\",INDEPENDENT=YES\n\
#EXT-X-PART:DURATION=0.5,URI=\"10.1.m4s\"\n\
#EXT-X-PART:DURATION=0.5,URI=\"10.2.m4s\"\n\
#EXT-X-PART:DURATION=0.5,URI=\"10.3.m4s\"\n\
#EXTINF:2.0,\n\
10.m4s\n\
#EXT-X-PART:DURATION=0.5,URI=\"11.0.m4s\",INDEPENDENT=YES\n\
#EXT-X-PART:DURATION=0.5,URI=\"11.1.m4s\"\n"
    );

    // Case 1: `high` already finalized seg 10 and published `(11, 0, INDEPENDENT=YES)` when `(10, 3)` commits.
    // Case 2: real-time live timing where `(11, 0)` does not exist yet at `t = 2.00s` when `(10, 3)` commits,
    //         and appears at `t = 2.25s` when `low`'s blocking reload wakes up!
    for live_blocking_before_part11_0 in [false, true] {
        let mut engine = HlsPullEngine::new(
            HlsPullMode::AutoLowLatency,
            Some("low".into()),
            Default::default(),
        )
        .with_require_complete(true);

        engine
            .schedule_playlist_for(role, &master, master_m3u8)
            .unwrap();
        let HlsAction::FetchPlaylist { url: low_url, .. } = engine.next_action() else {
            panic!()
        };
        engine
            .schedule_playlist_for(role, &low_url, &trailing_seg10)
            .unwrap();
        let HlsAction::FetchInit { init, .. } = engine.next_action() else {
            panic!()
        };
        engine.note_init_fetched(role, init);
        assert!(matches!(
            engine.next_action(),
            HlsAction::FetchPart {
                msn: 10,
                part: 0,
                ..
            }
        ));
        engine.note_part_fetched(role, 10, 0);

        // Request switch to `high` mid-segment after `(10, 0)`.
        assert!(engine.set_preferred_layer(Some("high".into())));
        for part in 1..=3 {
            let HlsAction::FetchPlaylist { url: high_url, .. } = engine.next_action() else {
                panic!("expected candidate check before part {part}");
            };
            assert!(high_url.path().contains("/high/"));
            engine
                .schedule_playlist_for(role, &high_url, &trailing_seg10)
                .unwrap();

            let HlsAction::FetchPlaylist { url: fallback, .. } = engine.next_action() else {
                panic!("expected fallback to low for dependent part {part}");
            };
            assert!(fallback.path().contains("/low/"));
            engine
                .schedule_playlist_for(role, &fallback, &trailing_seg10)
                .unwrap();

            let act = engine.next_action();
            assert!(
                matches!(act, HlsAction::FetchPart { msn: 10, part: p, ref url, .. } if p == part && url.path().contains("/low/")),
                "expected low part {part}, got {act:?}"
            );
            engine.note_part_fetched(role, 10, part);
        }

        // Now `(10, 3)` has committed while `next_expected_part` is `Some((10, 4))`.
        let HlsAction::FetchPlaylist { url: high_url, .. } = engine.next_action() else {
            panic!("expected candidate recheck after (10, 3)");
        };
        assert!(high_url.path().contains("/high/"));

        if !live_blocking_before_part11_0 {
            engine
                .schedule_playlist_for(role, &high_url, &with_seg11_part0)
                .unwrap();
        } else {
            // At t = 2.00s, `(11, 0)` is NOT produced yet on `high` or `low`!
            engine
                .schedule_playlist_for(role, &high_url, &trailing_seg10)
                .unwrap();
            let HlsAction::FetchPlaylist { url: fallback, .. } = engine.next_action() else {
                panic!("expected fallback to low while waiting for (11, 0)");
            };
            assert!(fallback.path().contains("/low/"));
            engine
                .schedule_playlist_for(role, &fallback, &trailing_seg10)
                .unwrap();

            // `low` backs off on unchanged snapshot and prepares blocking reload `_HLS_msn=10&_HLS_part=4`.
            let (HlsAction::FetchPlaylist {
                url: blocking_low, ..
            }
            | HlsAction::WaitThenReload {
                url: blocking_low, ..
            }) = engine.next_action()
            else {
                panic!("expected reload on low");
            };
            assert!(blocking_low.path().contains("/low/"));
            assert_eq!(
                blocking_low.query(),
                Some("_HLS_msn=10&_HLS_part=4"),
                "unexpected blocking query: {blocking_low}"
            );

            // At t = 2.25s, blocking reload wakes with finalized seg 10 + `(11, 0, INDEPENDENT=YES)`.
            // `low` MUST NOT steal `(11, 0)` — it must divert to `FetchPlaylist(high)` first!
            engine
                .schedule_playlist_for(role, &blocking_low, &with_seg11_part0)
                .unwrap();
            let diverted = engine.next_action();
            let HlsAction::FetchPlaylist {
                url: recheck_high, ..
            } = diverted
            else {
                panic!("expected diversion to high before fetching (11, 0), got {diverted:?}");
            };
            assert!(recheck_high.path().contains("/high/"));
            engine
                .schedule_playlist_for(role, &recheck_high, &with_seg11_part0)
                .unwrap();
        }

        // `high` cleanly takes over at `(11, 0)` without skipping or duplicating any part!
        let init_act = engine.next_action();
        assert!(
            matches!(init_act, HlsAction::FetchInit { ref init, .. } if init.url.path().contains("/high/")),
            "expected high FetchInit, got {init_act:?}"
        );
        let part_act = engine.next_action();
        assert!(
            matches!(
                part_act,
                HlsAction::FetchPart { msn: 11, part: 0, ref url, .. } if url.path().contains("/high/")
            ),
            "expected high FetchPart (11, 0), got {part_act:?}"
        );
        assert_eq!(engine.parts_skipped(), 0);
    }
}

#[test]
fn ordered_ll_switch_at_known_segment_end_verifies_next_msn_independence_and_endlist() {
    let master = Url::parse("https://example.org/master.m3u8").unwrap();
    let role = HlsTrackRole::Primary;
    let master_m3u8 = "#EXTM3U\n\
#EXT-X-STREAM-INF:BANDWIDTH=2000\n\
layers/high/index.m3u8\n\
#EXT-X-STREAM-INF:BANDWIDTH=500\n\
layers/low/index.m3u8\n";
    // Segment 10 is already finalized with 2 parts, so finishing `(10, 1)` sets `next_expected_part = None`
    // and `next_expected_msn = Some(11)`. Segment 11's part 0 is dependent (`INDEPENDENT=NO`), part 1 is `INDEPENDENT=YES`.
    let seg10_and_11 = format!(
        "{PARTS_HEAD}#EXT-X-MEDIA-SEQUENCE:10\n\
#EXT-X-MAP:URI=\"init.mp4\"\n\
#EXT-X-PART:DURATION=0.5,URI=\"10.0.m4s\",INDEPENDENT=YES\n\
#EXT-X-PART:DURATION=0.5,URI=\"10.1.m4s\"\n\
#EXTINF:1.0,\n\
10.m4s\n\
#EXT-X-PART:DURATION=0.5,URI=\"11.0.m4s\",INDEPENDENT=NO\n\
#EXT-X-PART:DURATION=0.5,URI=\"11.1.m4s\",INDEPENDENT=YES\n\
#EXTINF:1.0,\n\
11.m4s\n\
#EXT-X-ENDLIST\n"
    );

    for switch_after_seg10_done in [false, true] {
        let mut engine = HlsPullEngine::new(
            HlsPullMode::AutoLowLatency,
            Some("low".into()),
            Default::default(),
        )
        .with_require_complete(true);
        engine
            .schedule_playlist_for(role, &master, master_m3u8)
            .unwrap();
        let HlsAction::FetchPlaylist { url: low_url, .. } = engine.next_action() else {
            panic!()
        };
        engine
            .schedule_playlist_for(role, &low_url, &seg10_and_11)
            .unwrap();
        let HlsAction::FetchInit { init, .. } = engine.next_action() else {
            panic!()
        };
        engine.note_init_fetched(role, init);

        assert!(matches!(
            engine.next_action(),
            HlsAction::FetchPart {
                msn: 10,
                part: 0,
                ..
            }
        ));
        engine.note_part_fetched(role, 10, 0);

        if !switch_after_seg10_done {
            assert!(engine.set_preferred_layer(Some("high".into())));
            let HlsAction::FetchPlaylist { url: high_url, .. } = engine.next_action() else {
                panic!()
            };
            engine
                .schedule_playlist_for(role, &high_url, &seg10_and_11)
                .unwrap();
            let HlsAction::FetchPlaylist { url: fallback, .. } = engine.next_action() else {
                panic!()
            };
            engine
                .schedule_playlist_for(role, &fallback, &seg10_and_11)
                .unwrap();
        }

        assert!(
            matches!(engine.next_action(), HlsAction::FetchPart { msn: 10, part: 1, ref url, .. } if url.path().contains("/low/"))
        );
        engine.note_part_fetched(role, 10, 1);
        assert_eq!(engine.primary.next_expected_part, None);
        assert_eq!(engine.primary.next_expected_msn, Some(11));

        if switch_after_seg10_done {
            assert!(engine.set_preferred_layer(Some("high".into())));
        }

        // Checking `high` at `(11, 0)` MUST reject because `(11, 0)` has `INDEPENDENT=NO`!
        let HlsAction::FetchPlaylist { url: high_url, .. } = engine.next_action() else {
            panic!("expected candidate check at segment 11 boundary");
        };
        assert!(high_url.path().contains("/high/"));
        engine
            .schedule_playlist_for(role, &high_url, &seg10_and_11)
            .unwrap();

        let HlsAction::FetchPlaylist { url: fallback, .. } = engine.next_action() else {
            panic!("expected fallback to low because (11, 0) is dependent");
        };
        assert!(fallback.path().contains("/low/"));
        engine
            .schedule_playlist_for(role, &fallback, &seg10_and_11)
            .unwrap();

        // `low` supplies dependent `(11, 0)`, then `high` takes over at `(11, 1, INDEPENDENT=YES)`.
        assert!(
            matches!(engine.next_action(), HlsAction::FetchPart { msn: 11, part: 0, ref url, .. } if url.path().contains("/low/"))
        );
        engine.note_part_fetched(role, 11, 0);

        let HlsAction::FetchPlaylist { url: high_url2, .. } = engine.next_action() else {
            panic!()
        };
        assert!(high_url2.path().contains("/high/"));
        engine
            .schedule_playlist_for(role, &high_url2, &seg10_and_11)
            .unwrap();
        assert!(
            matches!(engine.next_action(), HlsAction::FetchInit { ref init, .. } if init.url.path().contains("/high/"))
        );
        assert!(
            matches!(engine.next_action(), HlsAction::FetchPart { msn: 11, part: 1, ref url, .. } if url.path().contains("/high/"))
        );
        engine.note_part_fetched(role, 11, 1);
        assert_eq!(engine.next_action(), HlsAction::Finished);
    }

    // Also verify `recheck_variant` does NOT fire once all items of an ENDLIST stream are consumed.
    let endlist_only_10 = format!(
        "{PARTS_HEAD}#EXT-X-MEDIA-SEQUENCE:10\n\
#EXT-X-MAP:URI=\"init.mp4\"\n\
#EXT-X-PART:DURATION=0.5,URI=\"10.0.m4s\",INDEPENDENT=YES\n\
#EXT-X-PART:DURATION=0.5,URI=\"10.1.m4s\"\n\
#EXT-X-ENDLIST\n"
    );
    let mut fin_engine = HlsPullEngine::new(
        HlsPullMode::AutoLowLatency,
        Some("low".into()),
        Default::default(),
    )
    .with_require_complete(true);
    fin_engine
        .schedule_playlist_for(role, &master, master_m3u8)
        .unwrap();
    let HlsAction::FetchPlaylist { url: low_url, .. } = fin_engine.next_action() else {
        panic!()
    };
    fin_engine
        .schedule_playlist_for(role, &low_url, &endlist_only_10)
        .unwrap();
    let HlsAction::FetchInit { init, .. } = fin_engine.next_action() else {
        panic!()
    };
    fin_engine.note_init_fetched(role, init);
    let _ = fin_engine.next_action();
    fin_engine.note_part_fetched(role, 10, 0);
    assert!(fin_engine.set_preferred_layer(Some("high".into())));
    let HlsAction::FetchPlaylist { url: high_url, .. } = fin_engine.next_action() else {
        panic!()
    };
    fin_engine
        .schedule_playlist_for(role, &high_url, &endlist_only_10)
        .unwrap();
    let HlsAction::FetchPlaylist { url: fallback, .. } = fin_engine.next_action() else {
        panic!()
    };
    fin_engine
        .schedule_playlist_for(role, &fallback, &endlist_only_10)
        .unwrap();
    let _ = fin_engine.next_action();
    fin_engine.note_part_fetched(role, 10, 1);
    assert_eq!(fin_engine.next_action(), HlsAction::Finished);
}

#[test]
fn switching_from_muxed_variant_to_external_audio_preserves_playback_position() {
    let master_url = Url::parse("https://example.org/master.m3u8").unwrap();
    let master_m3u8 = "#EXTM3U\n\
#EXT-X-VERSION:7\n\
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"English\",DEFAULT=YES,URI=\"audio/index.m3u8\"\n\
#EXT-X-STREAM-INF:BANDWIDTH=2500000,AUDIO=\"aud\"\n\
layers/split/index.m3u8\n\
#EXT-X-STREAM-INF:BANDWIDTH=800000\n\
layers/muxed/index.m3u8\n";
    let vod_video = "#EXTM3U\n\
#EXT-X-VERSION:7\n\
#EXT-X-TARGETDURATION:2\n\
#EXT-X-MEDIA-SEQUENCE:0\n\
#EXT-X-MAP:URI=\"init.mp4\"\n\
#EXTINF:2.0,\n\
seg_0.m4s\n\
#EXTINF:2.0,\n\
seg_1.m4s\n\
#EXTINF:2.0,\n\
seg_2.m4s\n\
#EXTINF:2.0,\n\
seg_3.m4s\n\
#EXT-X-ENDLIST\n";
    let vod_audio = "#EXTM3U\n\
#EXT-X-VERSION:7\n\
#EXT-X-TARGETDURATION:2\n\
#EXT-X-MEDIA-SEQUENCE:0\n\
#EXT-X-MAP:URI=\"ainit.mp4\"\n\
#EXTINF:2.0,\n\
aseg_0.m4s\n\
#EXTINF:2.0,\n\
aseg_1.m4s\n\
#EXTINF:2.0,\n\
aseg_2.m4s\n\
#EXTINF:2.0,\n\
aseg_3.m4s\n\
#EXT-X-ENDLIST\n";

    let mut engine = HlsPullEngine::new(
        HlsPullMode::StandardSegments,
        Some("muxed".into()),
        Default::default(),
    )
    .with_require_complete(true);
    engine
        .schedule_playlist_for(HlsTrackRole::Primary, &master_url, master_m3u8)
        .unwrap();
    let HlsAction::FetchPlaylist { url: muxed_url, .. } = engine.next_action() else {
        panic!()
    };
    assert!(muxed_url.path().contains("/muxed/"));
    engine
        .schedule_playlist_for(HlsTrackRole::Primary, &muxed_url, vod_video)
        .unwrap();
    let HlsAction::FetchInit { init, .. } = engine.next_action() else {
        panic!()
    };
    engine.note_init_fetched(HlsTrackRole::Primary, init);
    assert!(matches!(
        engine.next_action(),
        HlsAction::FetchSegment {
            role: HlsTrackRole::Primary,
            msn: 0,
            ..
        }
    ));
    engine.note_segment_fetched(HlsTrackRole::Primary, 0);
    assert!(matches!(
        engine.next_action(),
        HlsAction::FetchSegment {
            role: HlsTrackRole::Primary,
            msn: 1,
            ..
        }
    ));
    engine.note_segment_fetched(HlsTrackRole::Primary, 1);

    // Switch mid-VOD from muxed variant to split video + external audio rendition!
    assert!(engine.set_preferred_layer(Some("split".into())));
    let HlsAction::FetchPlaylist {
        role: HlsTrackRole::Primary,
        url: split_url,
    } = engine.next_action()
    else {
        panic!()
    };
    let HlsAction::FetchPlaylist {
        role: HlsTrackRole::Audio,
        url: audio_url,
    } = engine.next_action()
    else {
        panic!()
    };
    engine
        .schedule_playlist_for(HlsTrackRole::Primary, &split_url, vod_video)
        .unwrap();
    engine
        .schedule_playlist_for(HlsTrackRole::Audio, &audio_url, vod_audio)
        .unwrap();

    let mut audio_msns = Vec::new();
    let mut video_msns = Vec::new();
    loop {
        match engine.next_action() {
            HlsAction::Finished => break,
            HlsAction::FetchInit { role, init } => engine.note_init_fetched(role, init),
            HlsAction::FetchSegment { role, msn, .. } => {
                match role {
                    HlsTrackRole::Primary => video_msns.push(msn),
                    HlsTrackRole::Audio => audio_msns.push(msn),
                }
                engine.note_segment_fetched(role, msn);
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }
    assert_eq!(video_msns, vec![2, 3]);
    assert_eq!(
        audio_msns,
        vec![2, 3],
        "external audio must start at MSN 2 instead of re-downloading from MSN 0"
    );
}

#[test]
fn discontinuity_across_all_gap_segment_and_skip_delta_reloads_full_and_requires_random_access() {
    let url = Url::parse("https://example.org/index.m3u8").unwrap();
    let role = HlsTrackRole::Primary;

    // 1. `#EXT-X-DISCONTINUITY` + `#EXT-X-MAP:URI="init_v2.mp4"` on all-GAP MSN 11, followed by
    //    `#EXT-X-SKIP` delta playlist (both before and after MSN 10 slides out of the window).
    for slid_disc_seq in [false, true] {
        let mut engine = HlsPullEngine::new(HlsPullMode::AutoLowLatency, None, Default::default());
        let p0 = format!(
            "{PARTS_HEAD}#EXT-X-MEDIA-SEQUENCE:10\n\
#EXT-X-MAP:URI=\"init_v1.mp4\"\n\
#EXTINF:1.0,\n\
10.m4s\n"
        );
        engine.schedule_playlist_for(role, &url, &p0).unwrap();
        let HlsAction::FetchInit { init, .. } = engine.next_action() else {
            panic!()
        };
        assert_eq!(init.url.path(), "/init_v1.mp4");
        engine.note_init_fetched(role, init);
        assert!(matches!(
            engine.next_action(),
            HlsAction::FetchSegment { msn: 10, .. }
        ));
        engine.note_segment_fetched(role, 10);

        // Reload 1: MSN 11 has `#EXT-X-DISCONTINUITY`, `#EXT-X-MAP:URI="init_v2.mp4"`, and ALL GAP=YES parts!
        let p1 = format!(
            "{p0}#EXT-X-DISCONTINUITY\n\
#EXT-X-MAP:URI=\"init_v2.mp4\"\n\
#EXT-X-PART:DURATION=0.5,URI=\"11.0.m4s\",GAP=YES\n\
#EXT-X-PART:DURATION=0.5,URI=\"11.1.m4s\",GAP=YES\n\
#EXTINF:1.0,\n\
11.m4s\n"
        );
        engine.schedule_playlist_for(role, &url, &p1).unwrap();
        // Both GAP parts are skipped, so `committed_init` is STILL `init_v1.mp4` (`disc_seq = 0`).
        assert!(matches!(
            engine.next_action(),
            HlsAction::WaitThenReload { .. }
        ));
        assert_eq!(
            engine
                .primary
                .committed_init
                .as_ref()
                .map(|i| i.discontinuity_sequence),
            Some(0)
        );

        // Reload 2: `#EXT-X-SKIP` delta playlist hides MSN 11's `#EXT-X-MAP:URI="init_v2.mp4"`.
        let delta = if !slid_disc_seq {
            format!(
                "{PARTS_HEAD}#EXT-X-MEDIA-SEQUENCE:10\n\
#EXT-X-MAP:URI=\"init_v1.mp4\"\n\
#EXT-X-SKIP:SKIPPED-SEGMENTS=2\n\
#EXTINF:1.0,\n\
12.m4s\n"
            )
        } else {
            format!(
                "{PARTS_HEAD}#EXT-X-MEDIA-SEQUENCE:11\n\
#EXT-X-DISCONTINUITY-SEQUENCE:1\n\
#EXT-X-SKIP:SKIPPED-SEGMENTS=1\n\
#EXTINF:1.0,\n\
12.m4s\n"
            )
        };
        engine.schedule_playlist_for(role, &url, &delta).unwrap();
        assert!(
            matches!(engine.next_action(), HlsAction::FetchPlaylist { .. }),
            "must reload full playlist when post-discontinuity EXT-X-MAP was skipped"
        );

        let full = format!("{p1}#EXTINF:1.0,\n12.m4s\n");
        engine.schedule_playlist_for(role, &url, &full).unwrap();
        let HlsAction::FetchInit { init: init2, .. } = engine.next_action() else {
            panic!("expected FetchInit for init_v2.mp4");
        };
        assert_eq!(init2.url.path(), "/init_v2.mp4");
        assert_eq!(init2.discontinuity_sequence, 1);
        engine.note_init_fetched(role, init2);
        assert!(matches!(
            engine.next_action(),
            HlsAction::FetchSegment { msn: 12, .. }
        ));
    }

    // 2. `#EXT-X-DISCONTINUITY` on a stream WITHOUT `#EXT-X-MAP` still enforces random access!
    let mut no_map_engine =
        HlsPullEngine::new(HlsPullMode::AutoLowLatency, None, Default::default());
    let no_map_p0 = format!(
        "{PARTS_HEAD}#EXT-X-MEDIA-SEQUENCE:10\n\
#EXT-X-PART:DURATION=0.5,URI=\"10.0.m4s\",INDEPENDENT=YES\n\
#EXTINF:0.5,\n\
10.m4s\n"
    );
    no_map_engine
        .schedule_playlist_for(role, &url, &no_map_p0)
        .unwrap();
    assert!(matches!(
        no_map_engine.next_action(),
        HlsAction::FetchPart {
            msn: 10,
            part: 0,
            ..
        }
    ));
    no_map_engine.note_part_fetched(role, 10, 0);
    assert!(!no_map_engine.primary.awaiting_independent_part);

    let no_map_p1 = format!(
        "{no_map_p0}#EXT-X-DISCONTINUITY\n\
#EXT-X-PART:DURATION=0.5,URI=\"11.0.m4s\",INDEPENDENT=NO\n\
#EXT-X-PART:DURATION=0.5,URI=\"11.1.m4s\",INDEPENDENT=YES\n"
    );
    no_map_engine
        .schedule_playlist_for(role, &url, &no_map_p1)
        .unwrap();
    // Dependent `(11, 0)` across `#EXT-X-DISCONTINUITY` must be skipped, recovering at `(11, 1)`!
    let recovered = no_map_engine.next_action();
    assert!(
        matches!(
            recovered,
            HlsAction::FetchPart {
                msn: 11,
                part: 1,
                ..
            }
        ),
        "expected skip of dependent part (11, 0) across mapless discontinuity, got {recovered:?}"
    );
    assert!(no_map_engine.primary.awaiting_video_keyframe);
    assert_eq!(no_map_engine.parts_skipped(), 1);
}
