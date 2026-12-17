use super::*;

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

#[test]
fn ext_x_skip_preserves_mid_window_committed_map_and_protects_last_media_on_fallback() {
    let url = Url::parse("https://example.org/index.m3u8").unwrap();
    let role = HlsTrackRole::Primary;
    let mut engine = HlsPullEngine::new(HlsPullMode::AutoLowLatency, None, Default::default())
        .with_require_complete(true);

    // Full playlist: MSN 10 uses `init_v1.mp4`, MSN 11 switches to `init_v2.mp4` WITHOUT discontinuity!
    let full = format!(
        "{PARTS_HEAD}#EXT-X-MEDIA-SEQUENCE:10\n\
#EXT-X-MAP:URI=\"init_v1.mp4\"\n\
#EXTINF:1.0,\n10.m4s\n\
#EXT-X-MAP:URI=\"init_v2.mp4\"\n\
#EXTINF:1.0,\n11.m4s\n"
    );
    engine.schedule_playlist_for(role, &url, &full).unwrap();
    let HlsAction::FetchInit { init: init1, .. } = engine.next_action() else {
        panic!()
    };
    assert_eq!(init1.url.path(), "/init_v1.mp4");
    engine.note_init_fetched(role, init1);
    assert!(matches!(
        engine.next_action(),
        HlsAction::FetchSegment { msn: 10, .. }
    ));
    engine.note_segment_fetched(role, 10);

    let HlsAction::FetchInit { init: init2, .. } = engine.next_action() else {
        panic!()
    };
    assert_eq!(init2.url.path(), "/init_v2.mp4");
    engine.note_init_fetched(role, init2.clone());
    assert!(matches!(
        engine.next_action(),
        HlsAction::FetchSegment { msn: 11, .. }
    ));
    engine.note_segment_fetched(role, 11);

    // 1. `#EXT-X-SKIP` delta playlist skips 10 & 11; its header `#EXT-X-MAP:URI="init_v1.mp4"` applies
    //    to MSN 10 (the start of the skipped range). Engine MUST keep `init_v2.mp4` and NOT regress!
    let delta_ok = format!(
        "{PARTS_HEAD}#EXT-X-MEDIA-SEQUENCE:10\n\
#EXT-X-MAP:URI=\"init_v1.mp4\"\n\
#EXT-X-SKIP:SKIPPED-SEGMENTS=2\n\
#EXTINF:1.0,\n12.m4s\n"
    );
    engine.schedule_playlist_for(role, &url, &delta_ok).unwrap();
    assert!(
        matches!(
            engine.next_action(),
            HlsAction::FetchSegment { msn: 12, .. }
        ),
        "must schedule MSN 12 directly under committed init_v2.mp4 without re-fetching stale init_v1.mp4"
    );
    engine.note_segment_fetched(role, 12);
    assert_eq!(engine.primary.committed_init.as_ref(), Some(&init2));

    // 2. If a subsequent `#EXT-X-SKIP` delta playlist misses unconsumed MSN 13 (triggers full reload
    //    fallback), `track.last_media` MUST NOT be overwritten by the rejected delta playlist!
    let saved_before = engine.primary.last_media.as_ref().unwrap().1.clone();
    let delta_bad = format!(
        "{PARTS_HEAD}#EXT-X-MEDIA-SEQUENCE:10\n\
#EXT-X-MAP:URI=\"init_v1.mp4\"\n\
#EXT-X-SKIP:SKIPPED-SEGMENTS=4\n\
#EXTINF:1.0,\n14.m4s\n"
    );
    engine
        .schedule_playlist_for(role, &url, &delta_bad)
        .unwrap();
    assert_eq!(engine.primary.last_media.as_ref().unwrap().1, saved_before);
    assert!(matches!(
        engine.next_action(),
        HlsAction::FetchPlaylist { .. }
    ));
}
