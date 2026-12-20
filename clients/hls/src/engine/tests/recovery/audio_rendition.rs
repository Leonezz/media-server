use super::*;
use HlsTrackRole::{Audio, Primary};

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
    engine
        .schedule_playlist_for(HlsTrackRole::Primary, &split_url, vod_video)
        .unwrap();
    let HlsAction::FetchPlaylist {
        role: HlsTrackRole::Audio,
        url: audio_url,
    } = engine.next_action()
    else {
        panic!()
    };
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
fn ordered_split_to_muxed_and_audio_group_switch_drain_pending_audio_before_switching() {
    let master_url = Url::parse("https://example.org/master.m3u8").unwrap();
    let master_m3u8 = "#EXTM3U\n\
#EXT-X-VERSION:7\n\
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud1\",NAME=\"En\",DEFAULT=YES,URI=\"audio1/index.m3u8\"\n\
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud2\",NAME=\"Es\",DEFAULT=YES,URI=\"audio2/index.m3u8\"\n\
#EXT-X-STREAM-INF:BANDWIDTH=2500000,AUDIO=\"aud1\"\n\
layers/split1/index.m3u8\n\
#EXT-X-STREAM-INF:BANDWIDTH=1800000,AUDIO=\"aud2\"\n\
layers/split2/index.m3u8\n\
#EXT-X-STREAM-INF:BANDWIDTH=800000\n\
layers/muxed/index.m3u8\n";
    let video_m3u8 = "#EXTM3U\n\
#EXT-X-VERSION:7\n\
#EXT-X-TARGETDURATION:2\n\
#EXT-X-MEDIA-SEQUENCE:10\n\
#EXT-X-MAP:URI=\"init.mp4\"\n\
#EXTINF:2.0,\n\
seg_10.m4s\n\
#EXTINF:2.0,\n\
seg_11.m4s\n\
#EXTINF:2.0,\n\
seg_12.m4s\n\
#EXT-X-ENDLIST\n";
    let audio_m3u8 = "#EXTM3U\n\
#EXT-X-VERSION:7\n\
#EXT-X-TARGETDURATION:2\n\
#EXT-X-MEDIA-SEQUENCE:10\n\
#EXT-X-MAP:URI=\"ainit.mp4\"\n\
#EXTINF:2.0,\n\
aseg_10.m4s\n\
#EXTINF:2.0,\n\
aseg_11.m4s\n\
#EXTINF:2.0,\n\
aseg_12.m4s\n\
#EXT-X-ENDLIST\n";

    for target_layer in ["muxed", "split2"] {
        let mut engine = HlsPullEngine::new(
            HlsPullMode::StandardSegments,
            Some("split1".into()),
            Default::default(),
        )
        .with_require_complete(true);
        engine
            .schedule_playlist_for(HlsTrackRole::Primary, &master_url, master_m3u8)
            .unwrap();
        let HlsAction::FetchPlaylist {
            role: HlsTrackRole::Primary,
            url: p_url,
        } = engine.next_action()
        else {
            panic!()
        };
        let HlsAction::FetchPlaylist {
            role: HlsTrackRole::Audio,
            url: a1_url,
        } = engine.next_action()
        else {
            panic!()
        };
        engine
            .schedule_playlist_for(HlsTrackRole::Primary, &p_url, video_m3u8)
            .unwrap();
        engine
            .schedule_playlist_for(HlsTrackRole::Audio, &a1_url, audio_m3u8)
            .unwrap();

        // Initialize both clocks. Only primary has consumed media at the switch.
        for expected in [HlsTrackRole::Primary, HlsTrackRole::Audio] {
            let HlsAction::FetchInit { role, init } = engine.next_action() else {
                panic!("missing {expected:?} init")
            };
            assert_eq!(role, expected);
            engine.note_init_fetched(role, init);
        }
        let HlsAction::FetchSegment {
            role: HlsTrackRole::Primary,
            msn: 10,
            ..
        } = engine.next_action()
        else {
            panic!()
        };
        engine.note_segment_fetched(HlsTrackRole::Primary, 10);

        // Request switch to `muxed` (`Some(aud1) -> None`) or `split2` (`Some(aud1) -> Some(aud2)`).
        // `aud1` MUST deliver MSN 10 (and NOT advance to MSN 11!) before the switch commits!
        assert!(engine.set_preferred_layer(Some(target_layer.into())));

        let mut delivered = Vec::new();
        loop {
            match engine.next_action() {
                HlsAction::Finished => break,
                HlsAction::FetchPlaylist { role, url } => {
                    let body = if role == HlsTrackRole::Audio {
                        audio_m3u8
                    } else {
                        video_m3u8
                    };
                    engine.schedule_playlist_for(role, &url, body).unwrap();
                }
                HlsAction::FetchInit { role, init } => engine.note_init_fetched(role, init),
                HlsAction::FetchSegment { role, url, msn, .. } => {
                    delivered.push((url.path().to_owned(), msn));
                    engine.note_segment_fetched(role, msn);
                }
                other => panic!("unexpected action: {other:?}"),
            }
        }

        if target_layer == "muxed" {
            assert_eq!(
                delivered,
                vec![
                    ("/audio1/aseg_10.m4s".to_owned(), 10),
                    ("/layers/muxed/seg_11.m4s".to_owned(), 11),
                    ("/layers/muxed/seg_12.m4s".to_owned(), 12),
                ]
            );
        } else {
            assert_eq!(
                delivered,
                vec![
                    ("/audio1/aseg_10.m4s".to_owned(), 10),
                    ("/layers/split2/seg_11.m4s".to_owned(), 11),
                    ("/audio2/aseg_11.m4s".to_owned(), 11),
                    ("/layers/split2/seg_12.m4s".to_owned(), 12),
                    ("/audio2/aseg_12.m4s".to_owned(), 12),
                ]
            );
        }
    }
}

fn split_engine(video: &str, audio: &str) -> HlsPullEngine {
    let master_url = Url::parse("https://example.org/master.m3u8").unwrap();
    let master = "#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"main\",DEFAULT=YES,URI=\"audio/index.m3u8\"
#EXT-X-STREAM-INF:BANDWIDTH=2000,AUDIO=\"aud\"
layers/split/index.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=1000
layers/muxed/index.m3u8
";
    let mut engine = HlsPullEngine::new(
        HlsPullMode::StandardSegments,
        Some("split".into()),
        Default::default(),
    );
    engine
        .schedule_playlist_for(Primary, &master_url, master)
        .unwrap();
    for (expected, body) in [(Primary, video), (Audio, audio)] {
        let HlsAction::FetchPlaylist { role, url } = engine.next_action() else {
            panic!("missing playlist")
        };
        assert_eq!(role, expected);
        engine.schedule_playlist_for(role, &url, body).unwrap();
    }
    engine
}

fn window(msn: u64, entries: &str) -> String {
    format!(
        "#EXTM3U\n#EXT-X-VERSION:9\n#EXT-X-TARGETDURATION:3\n#EXT-X-MEDIA-SEQUENCE:{msn}\n#EXT-X-MAP:URI=\"init.mp4\"\n{entries}"
    )
}

fn expect_init(engine: &mut HlsPullEngine, expected: HlsTrackRole, disc: u64) {
    let HlsAction::FetchInit { role, init } = engine.next_action() else {
        panic!("missing {expected:?} init")
    };
    assert_eq!((role, init.discontinuity_sequence), (expected, disc));
    engine.note_init_fetched(role, init);
}

fn expect_segment(engine: &mut HlsPullEngine, expected: HlsTrackRole, n: u64) {
    let HlsAction::FetchSegment { role, msn, .. } = engine.next_action() else {
        panic!("missing {expected:?} segment {n}")
    };
    assert_eq!((role, msn), (expected, n));
    engine.note_segment_fetched(role, msn);
}

#[test]
fn split_renditions_pair_discontinuity_inits_despite_extinf_drift() {
    let entries = "#EXTINF:2.0,\n0.m4s\n#EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"next.mp4\"\n#EXTINF:2.0,\n1.m4s\n#EXT-X-ENDLIST\n";
    let mut engine = split_engine(
        &window(0, entries),
        &window(100, &entries.replace("2.0,", "2.005333,")),
    )
    .with_require_complete(true);
    for disc in [0, 1] {
        expect_init(&mut engine, Primary, disc);
        expect_init(&mut engine, Audio, disc);
        expect_segment(&mut engine, Primary, disc);
        expect_segment(&mut engine, Audio, 100 + disc);
    }
    assert_eq!(engine.next_action(), HlsAction::Finished);
}

#[test]
fn initial_empty_gap_and_skip_audio_playlists_pair_init_before_primary_media() {
    let video = window(0, "#EXTINF:2,\nv0.m4s\n");
    for entries in ["", "#EXT-X-GAP\n#EXTINF:2,\na0.m4s\n"] {
        let mut engine = split_engine(&video, &window(0, entries));
        expect_init(&mut engine, Primary, 0);
        expect_init(&mut engine, Audio, 0);
        expect_segment(&mut engine, Primary, 0);
    }
    let mut engine = split_engine(
        &video,
        "#EXTM3U\n#EXT-X-VERSION:9\n#EXT-X-TARGETDURATION:3\n#EXT-X-SKIP:SKIPPED-SEGMENTS=2\n#EXTINF:2,\na2.m4s\n",
    );
    let HlsAction::FetchPlaylist { role: Audio, url } = engine.next_action() else {
        panic!("missing full reload")
    };
    engine
        .schedule_playlist_for(Audio, &url, &window(0, "#EXTINF:2,\na0.m4s\n"))
        .unwrap();
    expect_init(&mut engine, Primary, 0);
    expect_init(&mut engine, Audio, 0);
    expect_segment(&mut engine, Primary, 0);
}

#[test]
fn independent_msns_do_not_delay_audio_reload_or_skip_ordered_audio_drain() {
    let video = "#EXTINF:2,\n0.m4s\n#EXTINF:2,\n1.m4s\n#EXTINF:2,\n2.m4s\n#EXT-X-ENDLIST\n";
    let audio = "#EXTINF:2,\na.m4s\n";
    for (v, a) in [(0, 1000), (1000, 0)] {
        for switching in [false, true] {
            let mut engine =
                split_engine(&window(v, video), &window(a, audio)).with_require_complete(true);
            expect_init(&mut engine, Primary, 0);
            expect_init(&mut engine, Audio, 0);
            expect_segment(&mut engine, Primary, v);
            if switching {
                assert!(engine.set_preferred_layer(Some("muxed".into())));
            }
            expect_segment(&mut engine, Audio, a);
            if switching {
                assert!(
                    matches!(engine.next_action(),HlsAction::FetchPlaylist{role:Primary,url} if url.path().contains("muxed"))
                );
            } else {
                assert!(matches!(
                    engine.next_action(),
                    HlsAction::WaitThenReload { role: Audio, .. }
                ));
            }
        }
    }
}

#[test]
fn stale_companion_wait_is_bounded_and_endlist_releases_the_other_track() {
    let video = window(
        0,
        "#EXTINF:2,\n0.m4s\n#EXT-X-DISCONTINUITY\n#EXTINF:2,\n1.m4s\n#EXT-X-ENDLIST\n",
    );
    let audio = window(0, "#EXTINF:2.005333,\na0.m4s\n");
    for ordered in [false, true] {
        for ended in [false, true] {
            let mut engine = split_engine(&video, &audio).with_require_complete(ordered);
            expect_init(&mut engine, Primary, 0);
            expect_init(&mut engine, Audio, 0);
            expect_segment(&mut engine, Primary, 0);
            expect_segment(&mut engine, Audio, 0);
            for attempt in 1..=MAX_STALE_INIT_RELOADS {
                let HlsAction::WaitThenReload {
                    role: Audio,
                    url,
                    delay,
                } = engine.next_action()
                else {
                    panic!("expected audio reload")
                };
                assert!(!delay.is_zero());
                if ended {
                    engine
                        .schedule_playlist_for(Audio, &url, &format!("{audio}#EXT-X-ENDLIST\n"))
                        .unwrap();
                    expect_init(&mut engine, Primary, 1);
                    expect_segment(&mut engine, Primary, 1);
                    assert_eq!(engine.next_action(), HlsAction::Finished);
                    break;
                }
                let result = engine.schedule_playlist_for(Audio, &url, &audio);
                if attempt == MAX_STALE_INIT_RELOADS {
                    assert!(matches!(
                        result,
                        Err(HlsClientError::InvalidPlaylist(
                            PlaylistError::MissingRenditionInit { discontinuity: 1 }
                        ))
                    ));
                } else {
                    result.unwrap();
                }
            }
        }
    }
}

#[test]
fn unrepresentable_media_duration_does_not_install_a_snapshot() {
    let url = Url::parse("https://example.org/live.m3u8").unwrap();
    for entries in [
        "#EXTINF:18446744073709551616,\n0.m4s\n",
        "#EXT-X-PART:DURATION=18446744073709551616,URI=\"0.m4s\"\n",
    ] {
        let mut engine = HlsPullEngine::new(HlsPullMode::AutoLowLatency, None, Default::default());
        assert!(matches!(
            engine.schedule_playlist_for(Primary, &url, &window(0, entries)),
            Err(HlsClientError::InvalidPlaylist(
                PlaylistError::MediaDurationOverflow
            ))
        ));
        assert!(engine.primary.last_media.is_none());
    }
}

#[test]
fn ordered_handoff_does_not_drain_audio_from_the_next_discontinuity_to_cover_rounding() {
    let next =
        "#EXT-X-DISCONTINUITY\n#EXT-X-MAP:URI=\"next.mp4\"\n#EXTINF:2,\n1.m4s\n#EXT-X-ENDLIST\n";
    let mut engine = split_engine(
        &window(10, &format!("#EXTINF:2.005333,\n0.m4s\n{next}")),
        &window(20, &format!("#EXTINF:2,\n0.m4s\n{next}")),
    )
    .with_require_complete(true);
    expect_init(&mut engine, Primary, 0);
    expect_init(&mut engine, Audio, 0);
    expect_segment(&mut engine, Primary, 10);
    expect_segment(&mut engine, Audio, 20);
    assert!(engine.set_preferred_layer(Some("muxed".into())));
    assert!(
        matches!(engine.next_action(),HlsAction::FetchPlaylist {role:Primary,url} if url.path().contains("muxed"))
    );
}
