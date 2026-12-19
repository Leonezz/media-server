use super::*;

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
            let HlsAction::WaitThenReload {
                url: old, delay, ..
            } = engine.next_action()
            else {
                panic!("old layer must preserve its delayed reload to supply the dependent part")
            };
            assert!(!delay.is_zero());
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

        // `low` supplies dependent `(11, 0)` locally from `last_media`, then `high` takes over at `(11, 1, INDEPENDENT=YES)`.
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
    let _ = fin_engine.next_action();
    fin_engine.note_part_fetched(role, 10, 1);
    assert_eq!(fin_engine.next_action(), HlsAction::Finished);
}

#[test]
fn ordered_standard_segments_stages_across_slid_or_ended_candidate_and_promotes_starved_audio_reload()
 {
    let master_url = Url::parse("https://example.org/master.m3u8").unwrap();
    let master = "#EXTM3U\n\
#EXT-X-STREAM-INF:BANDWIDTH=2000\nlayers/high/index.m3u8\n\
#EXT-X-STREAM-INF:BANDWIDTH=500\nlayers/low/index.m3u8\n";
    let low_m3u8 = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n\
#EXT-X-MEDIA-SEQUENCE:10\n#EXT-X-MAP:URI=\"init.mp4\"\n\
#EXTINF:2.0,\n10.m4s\n#EXTINF:2.0,\n11.m4s\n#EXTINF:2.0,\n12.m4s\n#EXT-X-ENDLIST\n";

    // 1. Candidate window already slid past MSN 11 (`first_present_msn = 12 > 11`): stays on `low`
    //    for MSN 11 without `MissingSegment`, then switches to `high` at MSN 12!
    let high_slid = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n\
#EXT-X-MEDIA-SEQUENCE:12\n#EXT-X-MAP:URI=\"init.mp4\"\n\
#EXTINF:2.0,\n12.m4s\n#EXT-X-ENDLIST\n";
    let mut slid_eng = HlsPullEngine::new(
        HlsPullMode::StandardSegments,
        Some("low".into()),
        Default::default(),
    )
    .with_require_complete(true);
    slid_eng
        .schedule_playlist_for(HlsTrackRole::Primary, &master_url, master)
        .unwrap();
    let HlsAction::FetchPlaylist { url: l_url, .. } = slid_eng.next_action() else {
        panic!()
    };
    slid_eng
        .schedule_playlist_for(HlsTrackRole::Primary, &l_url, low_m3u8)
        .unwrap();
    let HlsAction::FetchInit { role, init } = slid_eng.next_action() else {
        panic!()
    };
    slid_eng.note_init_fetched(role, init);
    let HlsAction::FetchSegment { msn: 10, .. } = slid_eng.next_action() else {
        panic!()
    };
    slid_eng.note_segment_fetched(HlsTrackRole::Primary, 10);
    assert!(slid_eng.set_preferred_layer(Some("high".into())));

    let mut seg_paths = Vec::new();
    loop {
        match slid_eng.next_action() {
            HlsAction::Finished => break,
            HlsAction::FetchPlaylist { role, url } => {
                let body = if url.path().contains("/low/") {
                    low_m3u8
                } else {
                    high_slid
                };
                slid_eng.schedule_playlist_for(role, &url, body).unwrap();
            }
            HlsAction::FetchInit { role, init } => slid_eng.note_init_fetched(role, init),
            HlsAction::FetchSegment { role, url, msn, .. } => {
                seg_paths.push(url.path().to_owned());
                slid_eng.note_segment_fetched(role, msn);
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }
    assert_eq!(seg_paths, vec!["/layers/low/11.m4s", "/layers/high/12.m4s"]);

    // 2. Candidate already ended (`end_list = true`) behind `primary`'s cursor (final MSN 10 < 11):
    //    cancels `pending_variant = None` after 1 probe instead of probing `high` on every segment!
    let high_ended_early = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n\
#EXT-X-MEDIA-SEQUENCE:9\n#EXT-X-MAP:URI=\"init.mp4\"\n\
#EXTINF:2.0,\n9.m4s\n#EXTINF:2.0,\n10.m4s\n#EXT-X-ENDLIST\n";
    let mut end_eng = HlsPullEngine::new(
        HlsPullMode::StandardSegments,
        Some("low".into()),
        Default::default(),
    )
    .with_require_complete(true);
    end_eng
        .schedule_playlist_for(HlsTrackRole::Primary, &master_url, master)
        .unwrap();
    let HlsAction::FetchPlaylist { url: l_url, .. } = end_eng.next_action() else {
        panic!()
    };
    end_eng
        .schedule_playlist_for(HlsTrackRole::Primary, &l_url, low_m3u8)
        .unwrap();
    let HlsAction::FetchInit { role, init } = end_eng.next_action() else {
        panic!()
    };
    end_eng.note_init_fetched(role, init);
    let _ = end_eng.next_action();
    end_eng.note_segment_fetched(HlsTrackRole::Primary, 10);
    assert!(end_eng.set_preferred_layer(Some("high".into())));
    let mut high_probes = 0usize;
    loop {
        match end_eng.next_action() {
            HlsAction::Finished => break,
            HlsAction::FetchPlaylist { role, url } => {
                if url.path().contains("/high/") {
                    high_probes += 1;
                }
                end_eng
                    .schedule_playlist_for(role, &url, high_ended_early)
                    .unwrap();
            }
            HlsAction::FetchSegment { role, msn, .. } => end_eng.note_segment_fetched(role, msn),
            other => panic!("unexpected action: {other:?}"),
        }
    }
    assert_eq!(high_probes, 1, "ended candidate must only be probed once");

    // 3. Fair `Audio` reload promotion: live external `Audio` with `pending_reload` and 0 queued
    //    steps is promoted into `self.queue` while `Primary` still has multiple segments queued!
    let split_master = "#EXTM3U\n\
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"main\",DEFAULT=YES,URI=\"audio/index.m3u8\"\n\
#EXT-X-STREAM-INF:BANDWIDTH=2000,AUDIO=\"aud\"\nlayers/low/index.m3u8\n";
    let live_video_many = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n\
#EXT-X-MEDIA-SEQUENCE:10\n#EXT-X-MAP:URI=\"init.mp4\"\n\
#EXTINF:2.0,\n10.m4s\n#EXTINF:2.0,\n11.m4s\n#EXTINF:2.0,\n12.m4s\n#EXTINF:2.0,\n13.m4s\n";
    let live_audio_one = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n\
#EXT-X-MEDIA-SEQUENCE:10\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:2.0,\na10.m4s\n";

    let mut fair_eng = HlsPullEngine::new(HlsPullMode::StandardSegments, None, Default::default())
        .with_require_complete(true);
    fair_eng
        .schedule_playlist_for(HlsTrackRole::Primary, &master_url, split_master)
        .unwrap();
    let HlsAction::FetchPlaylist { url: vp_url, .. } = fair_eng.next_action() else {
        panic!()
    };
    let HlsAction::FetchPlaylist { url: ap_url, .. } = fair_eng.next_action() else {
        panic!()
    };
    // Schedule Audio first (1 segment: MSN 10), consume Audio init + MSN 10, then schedule Primary
    // (live join picks MSN 12, 13 -> 2 segments queued while Audio has 0 steps in queue!).
    fair_eng
        .schedule_playlist_for(HlsTrackRole::Audio, &ap_url, live_audio_one)
        .unwrap();
    let HlsAction::FetchInit { role, init } = fair_eng.next_action() else {
        panic!()
    };
    fair_eng.note_init_fetched(role, init);
    let HlsAction::FetchSegment {
        role: HlsTrackRole::Audio,
        msn: 10,
        ..
    } = fair_eng.next_action()
    else {
        panic!()
    };
    fair_eng.note_segment_fetched(HlsTrackRole::Audio, 10);

    fair_eng
        .schedule_playlist_for(HlsTrackRole::Primary, &vp_url, live_video_many)
        .unwrap();
    // Audio's pending reload MUST be promoted into `self.queue` without waiting for Primary's entire batch to drain!
    let mut saw_audio_reload_before_p13 = false;
    for _ in 0..4 {
        match fair_eng.next_action() {
            HlsAction::WaitThenReload {
                role: HlsTrackRole::Audio,
                ..
            }
            | HlsAction::FetchPlaylist {
                role: HlsTrackRole::Audio,
                ..
            } => {
                saw_audio_reload_before_p13 = true;
                break;
            }
            HlsAction::FetchInit { role, init } => fair_eng.note_init_fetched(role, init),
            HlsAction::FetchSegment { role, msn, .. } => {
                assert!(
                    msn < 13,
                    "Primary MSN 13 ran before Audio reload was promoted"
                );
                fair_eng.note_segment_fetched(role, msn);
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }
    assert!(saw_audio_reload_before_p13);
}

#[test]
fn ordered_audio_only_primary_ll_hls_switches_without_independent_yes_on_parts() {
    use std::time::Instant;

    use client_utils::tap::NoopTap;
    use media_core::MediaFrame;

    use crate::engine::tests::fixtures::build_av_fmp4_fixtures;

    let (_, _, (audio_init, audio_frags)) = build_av_fmp4_fixtures();
    let master_url = Url::parse("https://example.org/master.m3u8").unwrap();
    let master_m3u8 = "#EXTM3U\n\
#EXT-X-VERSION:9\n\
#EXT-X-STREAM-INF:BANDWIDTH=192000,CODECS=\"Opus\"\n\
layers/high/index.m3u8\n\
#EXT-X-STREAM-INF:BANDWIDTH=96000,CODECS=\"Opus\"\n\
layers/low/index.m3u8\n";
    // Every #EXT-X-PART omits INDEPENDENT=YES (as allowed for audio-only streams).
    let audio_ll_m3u8 = format!(
        "{PARTS_HEAD}#EXT-X-MEDIA-SEQUENCE:10\n\
#EXT-X-MAP:URI=\"init.mp4\"\n\
#EXT-X-PART:DURATION=0.5,URI=\"10.0.m4s\"\n\
#EXT-X-PART:DURATION=0.5,URI=\"10.1.m4s\"\n\
#EXTINF:1.0,\n\
10.m4s\n\
#EXT-X-PART:DURATION=0.5,URI=\"11.0.m4s\"\n\
#EXT-X-PART:DURATION=0.5,URI=\"11.1.m4s\"\n\
#EXTINF:1.0,\n\
11.m4s\n\
#EXT-X-ENDLIST\n"
    );

    // Test switching both mid-segment at `(10, 1)` (`switch_after = 1`) and at segment start `(11, 0)` (`switch_after = 2`).
    for switch_after in [1usize, 2usize] {
        let mut engine = HlsPullEngine::new(
            HlsPullMode::AutoLowLatency,
            Some("low".into()),
            Default::default(),
        )
        .with_require_complete(true);
        engine
            .schedule_playlist_for(HlsTrackRole::Primary, &master_url, master_m3u8)
            .unwrap();

        let mut out = Vec::new();
        let mut fetched_parts = Vec::new();
        loop {
            match engine.next_action() {
                HlsAction::Finished => {
                    engine.finish_eof().unwrap();
                    break;
                }
                HlsAction::FetchPlaylist { role, url } => {
                    engine
                        .schedule_playlist_for(role, &url, &audio_ll_m3u8)
                        .unwrap();
                }
                HlsAction::FetchInit { role, init } => {
                    engine
                        .track_input(role, MediaRequest::Init(init.discontinuity_sequence))
                        .push(&audio_init, Instant::now(), &mut NoopTap, &mut out)
                        .unwrap();
                    engine.note_init_fetched(role, init);
                    assert!(!engine.primary.may_have_video());
                }
                HlsAction::FetchPart {
                    role,
                    url,
                    msn,
                    part,
                    ..
                } => {
                    let frag_idx = (msn as usize - 10) * 2 + part as usize;
                    engine
                        .track_input(role, MediaRequest::Media(msn))
                        .push(
                            &audio_frags[frag_idx],
                            Instant::now(),
                            &mut NoopTap,
                            &mut out,
                        )
                        .unwrap();
                    engine.note_part_fetched(role, msn, part);
                    fetched_parts.push(url.path().to_owned());
                    if fetched_parts.len() == switch_after {
                        assert!(engine.set_preferred_layer(Some("high".into())));
                    }
                }
                other => panic!("unexpected action: {other:?}"),
            }
        }

        let expected = if switch_after == 1 {
            vec![
                "/layers/low/10.0.m4s",
                "/layers/high/10.1.m4s",
                "/layers/high/11.0.m4s",
                "/layers/high/11.1.m4s",
            ]
        } else {
            vec![
                "/layers/low/10.0.m4s",
                "/layers/low/10.1.m4s",
                "/layers/high/11.0.m4s",
                "/layers/high/11.1.m4s",
            ]
        };
        assert_eq!(fetched_parts, expected);
        let audio_dts: Vec<u64> = out
            .iter()
            .filter(|f| matches!(f.frame, MediaFrame::Audio { .. }))
            .map(|f| f.frame.get_decode_timestamp_ns())
            .collect();
        let expected_dts: Vec<u64> = (0..100).map(|i| i * 20_000_000).collect();
        assert_eq!(audio_dts, expected_dts);
    }
}
