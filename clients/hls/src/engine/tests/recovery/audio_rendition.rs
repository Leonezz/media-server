use super::*;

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

#[test]
fn split_renditions_pair_discontinuity_inits_despite_extinf_drift() {
    let master_url = Url::parse("https://example.org/master.m3u8").unwrap();
    let master = "#EXTM3U\n\
#EXT-X-VERSION:7\n\
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"main\",DEFAULT=YES,URI=\"audio/index.m3u8\"\n\
#EXT-X-STREAM-INF:BANDWIDTH=2000000,AUDIO=\"aud\"\n\
video/index.m3u8\n";
    let video = "#EXTM3U\n\
#EXT-X-VERSION:7\n\
#EXT-X-TARGETDURATION:3\n\
#EXT-X-MEDIA-SEQUENCE:0\n\
#EXT-X-MAP:URI=\"vinit0.mp4\"\n\
#EXTINF:2.000,\n\
v0.m4s\n\
#EXT-X-DISCONTINUITY\n\
#EXT-X-MAP:URI=\"vinit1.mp4\"\n\
#EXTINF:2.000,\n\
v1.m4s\n\
#EXT-X-ENDLIST\n";
    // Audio segment 0 is slightly longer (2.005333s, 94 AAC packets @ 48 kHz).
    let audio = "#EXTM3U\n\
#EXT-X-VERSION:7\n\
#EXT-X-TARGETDURATION:3\n\
#EXT-X-MEDIA-SEQUENCE:0\n\
#EXT-X-MAP:URI=\"ainit0.mp4\"\n\
#EXTINF:2.005333,\n\
a0.m4s\n\
#EXT-X-DISCONTINUITY\n\
#EXT-X-MAP:URI=\"ainit1.mp4\"\n\
#EXTINF:2.005333,\n\
a1.m4s\n\
#EXT-X-ENDLIST\n";

    let mut engine = HlsPullEngine::new(HlsPullMode::StandardSegments, None, Default::default())
        .with_require_complete(true);
    engine
        .schedule_playlist_for(HlsTrackRole::Primary, &master_url, master)
        .unwrap();
    let HlsAction::FetchPlaylist {
        role: HlsTrackRole::Primary,
        url: v_url,
    } = engine.next_action()
    else {
        panic!()
    };
    engine
        .schedule_playlist_for(HlsTrackRole::Primary, &v_url, video)
        .unwrap();
    let HlsAction::FetchPlaylist {
        role: HlsTrackRole::Audio,
        url: a_url,
    } = engine.next_action()
    else {
        panic!()
    };
    engine
        .schedule_playlist_for(HlsTrackRole::Audio, &a_url, audio)
        .unwrap();

    let mut order = Vec::new();
    loop {
        match engine.next_action() {
            HlsAction::Finished => break,
            HlsAction::FetchInit { role, init } => {
                order.push((role, "init", init.discontinuity_sequence));
                engine.note_init_fetched(role, init);
            }
            HlsAction::FetchSegment { role, msn, .. } => {
                order.push((role, "seg", msn));
                engine.note_segment_fetched(role, msn);
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }
    let audio_disc1_init = order
        .iter()
        .position(|&x| x == (HlsTrackRole::Audio, "init", 1))
        .expect("missing audio disc=1 init");
    let primary_disc1_seg = order
        .iter()
        .position(|&x| x == (HlsTrackRole::Primary, "seg", 1))
        .expect("missing primary disc=1 seg");
    assert!(
        audio_disc1_init < primary_disc1_seg,
        "Audio disc=1 init must run before Primary disc=1 segment despite #EXTINF drift: {order:?}"
    );
}

#[test]
fn initial_empty_gap_and_skip_audio_playlists_pair_init_before_primary_media() {
    let master_url = Url::parse("https://example.org/master.m3u8").unwrap();
    let master = "#EXTM3U\n\
#EXT-X-VERSION:7\n\
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"main\",DEFAULT=YES,URI=\"audio/index.m3u8\"\n\
#EXT-X-STREAM-INF:BANDWIDTH=2000000,AUDIO=\"aud\"\n\
video/index.m3u8\n";
    let video = "#EXTM3U\n\
#EXT-X-VERSION:7\n\
#EXT-X-TARGETDURATION:2\n\
#EXT-X-MEDIA-SEQUENCE:0\n\
#EXT-X-MAP:URI=\"vinit.mp4\"\n\
#EXTINF:2.0,\n\
v0.m4s\n";

    // Case 1: initial live Audio playlist is empty with #EXT-X-MAP -> emits Init(Audio) immediately.
    let audio_empty = "#EXTM3U\n\
#EXT-X-VERSION:7\n\
#EXT-X-TARGETDURATION:2\n\
#EXT-X-MEDIA-SEQUENCE:0\n\
#EXT-X-MAP:URI=\"ainit.mp4\"\n";
    // Case 2: initial live Audio playlist starts with #EXT-X-GAP -> still emits Init(Audio).
    let audio_gap = "#EXTM3U\n\
#EXT-X-VERSION:7\n\
#EXT-X-TARGETDURATION:2\n\
#EXT-X-MEDIA-SEQUENCE:0\n\
#EXT-X-MAP:URI=\"ainit.mp4\"\n\
#EXT-X-GAP\n\
#EXTINF:2.0,\n\
a0.m4s\n";
    for audio_body in [audio_empty, audio_gap] {
        let mut engine =
            HlsPullEngine::new(HlsPullMode::StandardSegments, None, Default::default());
        engine
            .schedule_playlist_for(HlsTrackRole::Primary, &master_url, master)
            .unwrap();
        let HlsAction::FetchPlaylist { url: v_url, .. } = engine.next_action() else {
            panic!()
        };
        engine
            .schedule_playlist_for(HlsTrackRole::Primary, &v_url, video)
            .unwrap();
        let HlsAction::FetchPlaylist { url: a_url, .. } = engine.next_action() else {
            panic!()
        };
        engine
            .schedule_playlist_for(HlsTrackRole::Audio, &a_url, audio_body)
            .unwrap();
        let mut saw_audio_init = false;
        let mut saw_primary_seg = false;
        for _ in 0..4 {
            match engine.next_action() {
                HlsAction::FetchInit { role, init } => {
                    if role == HlsTrackRole::Audio {
                        saw_audio_init = true;
                        assert!(
                            !saw_primary_seg,
                            "Primary media dispatched before Audio initial init"
                        );
                    }
                    engine.note_init_fetched(role, init);
                }
                HlsAction::FetchSegment {
                    role: HlsTrackRole::Primary,
                    ..
                } => {
                    assert!(
                        saw_audio_init,
                        "Primary media dispatched before Audio initial init"
                    );
                    saw_primary_seg = true;
                    break;
                }
                other => panic!("unexpected action: {other:?}"),
            }
        }
        assert!(saw_audio_init && saw_primary_seg);
    }

    // Case 3: initial Audio playlist uses #EXT-X-SKIP without MAP -> Primary media waits for reload.
    let audio_skip = "#EXTM3U\n\
#EXT-X-VERSION:9\n\
#EXT-X-TARGETDURATION:2\n\
#EXT-X-MEDIA-SEQUENCE:0\n\
#EXT-X-SKIP:SKIPPED-SEGMENTS=2\n\
#EXTINF:2.0,\n\
a2.m4s\n";
    let mut engine = HlsPullEngine::new(HlsPullMode::StandardSegments, None, Default::default());
    engine
        .schedule_playlist_for(HlsTrackRole::Primary, &master_url, master)
        .unwrap();
    let HlsAction::FetchPlaylist { url: v_url, .. } = engine.next_action() else {
        panic!()
    };
    engine
        .schedule_playlist_for(HlsTrackRole::Primary, &v_url, video)
        .unwrap();
    let HlsAction::FetchPlaylist { url: a_url, .. } = engine.next_action() else {
        panic!()
    };
    engine
        .schedule_playlist_for(HlsTrackRole::Audio, &a_url, audio_skip)
        .unwrap();
    assert!(
        matches!(
            engine.next_action(),
            HlsAction::FetchPlaylist {
                role: HlsTrackRole::Audio,
                ..
            }
        ),
        "expected Audio full-playlist reload ahead of Primary media after #EXT-X-SKIP"
    );
}

#[test]
fn audio_reload_starvation_tracks_consumed_duration_not_raw_msn() {
    let master_url = Url::parse("https://example.org/master.m3u8").unwrap();
    let master = "#EXTM3U\n\
#EXT-X-VERSION:7\n\
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"main\",DEFAULT=YES,URI=\"audio/index.m3u8\"\n\
#EXT-X-STREAM-INF:BANDWIDTH=2000000,AUDIO=\"aud\"\n\
video/index.m3u8\n";
    // Primary EVENT playlist starts at MSN 0..=5 while live Audio sliding window is at 1000..=1001.
    let video = "#EXTM3U\n\
#EXT-X-VERSION:7\n\
#EXT-X-TARGETDURATION:2\n\
#EXT-X-MEDIA-SEQUENCE:0\n\
#EXT-X-MAP:URI=\"vinit.mp4\"\n\
#EXTINF:2.0,\nv0.m4s\n\
#EXTINF:2.0,\nv1.m4s\n\
#EXTINF:2.0,\nv2.m4s\n\
#EXTINF:2.0,\nv3.m4s\n\
#EXTINF:2.0,\nv4.m4s\n\
#EXTINF:2.0,\nv5.m4s\n\
#EXT-X-ENDLIST\n";
    let audio = "#EXTM3U\n\
#EXT-X-VERSION:7\n\
#EXT-X-TARGETDURATION:2\n\
#EXT-X-MEDIA-SEQUENCE:1000\n\
#EXT-X-MAP:URI=\"ainit.mp4\"\n\
#EXTINF:2.0,\na1000.m4s\n\
#EXTINF:2.0,\na1001.m4s\n";

    let mut engine = HlsPullEngine::new(HlsPullMode::StandardSegments, None, Default::default());
    engine
        .schedule_playlist_for(HlsTrackRole::Primary, &master_url, master)
        .unwrap();
    let HlsAction::FetchPlaylist { url: v_url, .. } = engine.next_action() else {
        panic!()
    };
    engine
        .schedule_playlist_for(HlsTrackRole::Primary, &v_url, video)
        .unwrap();
    let HlsAction::FetchPlaylist { url: a_url, .. } = engine.next_action() else {
        panic!()
    };
    engine
        .schedule_playlist_for(HlsTrackRole::Audio, &a_url, audio)
        .unwrap();

    let mut promoted_audio_reload = false;
    let mut primary_after_audio_1001 = 0usize;
    let mut audio_1001_done = false;
    for _ in 0..12 {
        match engine.next_action() {
            HlsAction::FetchInit { role, init } => engine.note_init_fetched(role, init),
            HlsAction::FetchSegment { role, msn, .. } => {
                engine.note_segment_fetched(role, msn);
                if role == HlsTrackRole::Audio && msn == 1001 {
                    audio_1001_done = true;
                } else if role == HlsTrackRole::Primary && audio_1001_done {
                    primary_after_audio_1001 += 1;
                }
            }
            HlsAction::WaitThenReload {
                role: HlsTrackRole::Audio,
                ..
            }
            | HlsAction::FetchPlaylist {
                role: HlsTrackRole::Audio,
                ..
            } => {
                promoted_audio_reload = true;
                break;
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }
    assert!(
        promoted_audio_reload && primary_after_audio_1001 <= 1,
        "expected Audio reload promoted promptly despite MSN 1001 > Primary MSN 1 (promoted={promoted_audio_reload}, primary_after={primary_after_audio_1001})"
    );
}
