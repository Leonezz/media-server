use super::{fixtures::build_av_fmp4_fixtures, *};

#[test]
fn live_switch_preserves_partial_progress_on_promoted_full_segment_and_muxed_audio_handoffs() {
    use client_utils::tap::NoopTap;
    use media_core::MediaFrame;
    use std::time::Instant;

    let ((mux_init, mux_frags), (vid_init, vid_frags), (aud_init, aud_frags)) =
        build_av_fmp4_fixtures();
    // Group 6 x 500ms fragments into 3 x 1.0s segments (MSN 10 = frags 0..2, MSN 11 = frags 2..4, MSN 12 = frags 4..6).
    let full_seg = |frags: &[tokio_util::bytes::Bytes], idx: usize| -> Vec<u8> {
        [frags[idx * 2].as_ref(), frags[idx * 2 + 1].as_ref()].concat()
    };

    let now = Instant::now();
    let mut tap = NoopTap;

    // 1. Live `low -> high` mid-segment where `low` consumed `(10, 0)` (0.0..0.5s) and `high`
    //    already promoted MSN 10 to a full segment `10.m4s` (0.0..1.0s): `partial` MUST survive
    //    `switch_variant` + `note_init_fetched` so `0.0..0.5s` is NOT re-emitted!
    {
        let master_url = Url::parse("https://example.org/master.m3u8").unwrap();
        let master = "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=2000\nlayers/high/index.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=500\nlayers/low/index.m3u8\n";
        let low_m3u8 = format!(
            "{PARTS_HEAD}#EXT-X-MEDIA-SEQUENCE:10\n#EXT-X-MAP:URI=\"init.mp4\"\n\
#EXT-X-PART:DURATION=0.5,URI=\"10.0.m4s\",INDEPENDENT=YES\n"
        );
        let high_m3u8 = format!(
            "{PARTS_HEAD}#EXT-X-MEDIA-SEQUENCE:10\n#EXT-X-MAP:URI=\"init.mp4\"\n\
#EXTINF:1.0,\n10.m4s\n#EXTINF:1.0,\n11.m4s\n#EXT-X-ENDLIST\n"
        );
        let mut engine = HlsPullEngine::new(
            HlsPullMode::AutoLowLatency,
            Some("low".into()),
            Default::default(),
        );
        engine
            .schedule_playlist_for(HlsTrackRole::Primary, &master_url, master)
            .unwrap();
        let HlsAction::FetchPlaylist { url: low_url, .. } = engine.next_action() else {
            panic!()
        };
        engine
            .schedule_playlist_for(HlsTrackRole::Primary, &low_url, &low_m3u8)
            .unwrap();

        let mut out = Vec::new();
        let HlsAction::FetchInit { role, init } = engine.next_action() else {
            panic!()
        };
        engine
            .track_input(role, MediaRequest::Init)
            .push(&vid_init, now, &mut tap, &mut out)
            .unwrap();
        engine.note_init_fetched(role, init);

        let HlsAction::FetchPart {
            role,
            msn: 10,
            part: 0,
            ..
        } = engine.next_action()
        else {
            panic!()
        };
        engine
            .track_input(role, MediaRequest::Media(10))
            .push(&vid_frags[0], now, &mut tap, &mut out)
            .unwrap();
        engine.note_part_fetched(role, 10, 0);

        // Switch mid-segment in Live mode to `high` where MSN 10 is already a full segment!
        assert!(engine.set_preferred_layer(Some("high".into())));
        let HlsAction::FetchPlaylist { url: high_url, .. } = engine.next_action() else {
            panic!()
        };
        engine
            .schedule_playlist_for(HlsTrackRole::Primary, &high_url, &high_m3u8)
            .unwrap();
        let HlsAction::FetchInit { role, init } = engine.next_action() else {
            panic!()
        };
        engine
            .track_input(role, MediaRequest::Init)
            .push(&vid_init, now, &mut tap, &mut out)
            .unwrap();
        engine.note_init_fetched(role, init);

        for expected_msn in [10u64, 11u64] {
            let HlsAction::FetchSegment { role, msn, .. } = engine.next_action() else {
                panic!()
            };
            assert_eq!(msn, expected_msn);
            let seg_bytes = full_seg(&vid_frags, (msn - 10) as usize);
            engine
                .track_input(role, MediaRequest::Media(msn))
                .push(&seg_bytes, now, &mut tap, &mut out)
                .unwrap();
            engine.note_segment_fetched(role, msn);
        }
        assert_eq!(engine.next_action(), HlsAction::Finished);

        let v_dts: Vec<u64> = out
            .iter()
            .filter(|f| matches!(f.frame, MediaFrame::Video { .. }))
            .map(|f| f.frame.get_decode_timestamp_ns())
            .collect();
        assert_eq!(
            v_dts.len(),
            100,
            "expected 100 unique video frames across 2.0s"
        );
        assert!(
            v_dts.windows(2).all(|w| w[0] < w[1]),
            "duplicate/backward DTS: {v_dts:?}"
        );
    }

    // 2. Live `muxed -> split` mid-segment (`muxed` consumed `(10, 0)` = 0.0..0.5s, `audio` offers
    //    only whole segments `10.m4s`, `11.m4s`): `audio_track.partial` resumes cleanly at 0.5s!
    {
        let master_url = Url::parse("https://example.org/master.m3u8").unwrap();
        let master = "#EXTM3U\n\
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"main\",DEFAULT=YES,URI=\"audio/index.m3u8\"\n\
#EXT-X-STREAM-INF:BANDWIDTH=2000,AUDIO=\"aud\"\nlayers/split/index.m3u8\n\
#EXT-X-STREAM-INF:BANDWIDTH=500\nlayers/muxed/index.m3u8\n";
        let muxed_m3u8 = format!(
            "{PARTS_HEAD}#EXT-X-MEDIA-SEQUENCE:10\n#EXT-X-MAP:URI=\"init.mp4\"\n\
#EXT-X-PART:DURATION=0.5,URI=\"10.0.m4s\",INDEPENDENT=YES\n"
        );
        let split_m3u8 = format!(
            "{PARTS_HEAD}#EXT-X-MEDIA-SEQUENCE:10\n#EXT-X-MAP:URI=\"init.mp4\"\n\
#EXT-X-PART:DURATION=0.5,URI=\"10.0.m4s\",INDEPENDENT=YES\n\
#EXT-X-PART:DURATION=0.5,URI=\"10.1.m4s\",INDEPENDENT=YES\n\
#EXTINF:1.0,\n10.m4s\n#EXT-X-ENDLIST\n"
        );
        let audio_m3u8 = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n\
#EXT-X-MEDIA-SEQUENCE:10\n#EXT-X-MAP:URI=\"init.mp4\"\n\
#EXTINF:1.0,\n10.m4s\n#EXT-X-ENDLIST\n";

        let mut engine = HlsPullEngine::new(
            HlsPullMode::AutoLowLatency,
            Some("muxed".into()),
            Default::default(),
        );
        engine
            .schedule_playlist_for(HlsTrackRole::Primary, &master_url, master)
            .unwrap();
        let HlsAction::FetchPlaylist { url: mux_url, .. } = engine.next_action() else {
            panic!()
        };
        engine
            .schedule_playlist_for(HlsTrackRole::Primary, &mux_url, &muxed_m3u8)
            .unwrap();

        let mut out = Vec::new();
        let HlsAction::FetchInit { role, init } = engine.next_action() else {
            panic!()
        };
        engine
            .track_input(role, MediaRequest::Init)
            .push(&mux_init, now, &mut tap, &mut out)
            .unwrap();
        engine.note_init_fetched(role, init);

        let HlsAction::FetchPart {
            role,
            msn: 10,
            part: 0,
            ..
        } = engine.next_action()
        else {
            panic!()
        };
        engine
            .track_input(role, MediaRequest::Media(10))
            .push(&mux_frags[0], now, &mut tap, &mut out)
            .unwrap();
        engine.note_part_fetched(role, 10, 0);

        assert!(engine.set_preferred_layer(Some("split".into())));
        loop {
            match engine.next_action() {
                HlsAction::Finished => break,
                HlsAction::FetchPlaylist { role, url } => {
                    let body = if role == HlsTrackRole::Audio {
                        audio_m3u8
                    } else {
                        &split_m3u8
                    };
                    engine.schedule_playlist_for(role, &url, body).unwrap();
                }
                HlsAction::FetchInit { role, init } => {
                    let payload = if role == HlsTrackRole::Audio {
                        &aud_init
                    } else {
                        &vid_init
                    };
                    engine
                        .track_input(role, MediaRequest::Init)
                        .push(payload, now, &mut tap, &mut out)
                        .unwrap();
                    engine.note_init_fetched(role, init);
                }
                HlsAction::FetchPart {
                    role, msn, part, ..
                } => {
                    assert_eq!((role, msn, part), (HlsTrackRole::Primary, 10, 1));
                    engine
                        .track_input(role, MediaRequest::Media(msn))
                        .push(&vid_frags[1], now, &mut tap, &mut out)
                        .unwrap();
                    engine.note_part_fetched(role, msn, part);
                }
                HlsAction::FetchSegment { role, msn, .. } => {
                    assert_eq!((role, msn), (HlsTrackRole::Audio, 10));
                    let seg_bytes = full_seg(&aud_frags, 0);
                    engine
                        .track_input(role, MediaRequest::Media(msn))
                        .push(&seg_bytes, now, &mut tap, &mut out)
                        .unwrap();
                    engine.note_segment_fetched(role, msn);
                }
                other => panic!("unexpected action: {other:?}"),
            }
        }

        let a_dts: Vec<u64> = out
            .iter()
            .filter(|f| matches!(f.frame, MediaFrame::Audio { .. }))
            .map(|f| f.frame.get_decode_timestamp_ns())
            .collect();
        let v_dts: Vec<u64> = out
            .iter()
            .filter(|f| matches!(f.frame, MediaFrame::Video { .. }))
            .map(|f| f.frame.get_decode_timestamp_ns())
            .collect();
        let expected: Vec<u64> = (0..50u64).map(|i| i * 20_000_000).collect();
        assert_eq!(v_dts, expected);
        assert_eq!(a_dts, expected);
    }

    // 3. `split -> muxed` when external `Audio` ALREADY consumed MSN 11 ahead of `Primary` (MSN 10):
    //    `muxed` MSN 11 delivers all video for MSN 11 while suppressing already-delivered MSN 11 audio!
    {
        let master_url = Url::parse("https://example.org/master.m3u8").unwrap();
        let master = "#EXTM3U\n\
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"main\",DEFAULT=YES,URI=\"audio/index.m3u8\"\n\
#EXT-X-STREAM-INF:BANDWIDTH=2000,AUDIO=\"aud\"\nlayers/split/index.m3u8\n\
#EXT-X-STREAM-INF:BANDWIDTH=500\nlayers/muxed/index.m3u8\n";
        let split_early = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n\
#EXT-X-MEDIA-SEQUENCE:10\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:1.0,\n10.m4s\n";
        let audio_ahead = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n\
#EXT-X-MEDIA-SEQUENCE:10\n#EXT-X-MAP:URI=\"init.mp4\"\n\
#EXTINF:1.0,\n10.m4s\n#EXTINF:1.0,\n11.m4s\n";
        let muxed_full = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n\
#EXT-X-MEDIA-SEQUENCE:10\n#EXT-X-MAP:URI=\"init.mp4\"\n\
#EXTINF:1.0,\n10.m4s\n#EXTINF:1.0,\n11.m4s\n#EXTINF:1.0,\n12.m4s\n#EXT-X-ENDLIST\n";

        let mut engine = HlsPullEngine::new(
            HlsPullMode::StandardSegments,
            Some("split".into()),
            Default::default(),
        )
        .with_require_complete(true);
        engine
            .schedule_playlist_for(HlsTrackRole::Primary, &master_url, master)
            .unwrap();
        let HlsAction::FetchPlaylist { url: s_url, .. } = engine.next_action() else {
            panic!()
        };
        let HlsAction::FetchPlaylist { url: a_url, .. } = engine.next_action() else {
            panic!()
        };
        engine
            .schedule_playlist_for(HlsTrackRole::Primary, &s_url, split_early)
            .unwrap();
        engine
            .schedule_playlist_for(HlsTrackRole::Audio, &a_url, audio_ahead)
            .unwrap();

        let mut out = Vec::new();
        // Consume Primary MSN 10 AND Audio MSN 10 + MSN 11 (so Audio is ahead at MSN 11!).
        loop {
            let act = engine.next_action();
            if matches!(act, HlsAction::WaitThenReload { .. }) {
                break;
            }
            match act {
                HlsAction::FetchInit { role, init } => {
                    let payload = if role == HlsTrackRole::Audio {
                        &aud_init
                    } else {
                        &vid_init
                    };
                    engine
                        .track_input(role, MediaRequest::Init)
                        .push(payload, now, &mut tap, &mut out)
                        .unwrap();
                    engine.note_init_fetched(role, init);
                }
                HlsAction::FetchSegment { role, msn, .. } => {
                    let seg = if role == HlsTrackRole::Audio {
                        full_seg(&aud_frags, (msn - 10) as usize)
                    } else {
                        full_seg(&vid_frags, (msn - 10) as usize)
                    };
                    engine
                        .track_input(role, MediaRequest::Media(msn))
                        .push(&seg, now, &mut tap, &mut out)
                        .unwrap();
                    engine.note_segment_fetched(role, msn);
                }
                other => panic!("unexpected action: {other:?}"),
            }
        }
        assert_eq!(engine.primary.last_consumed_msn, Some(10));
        assert_eq!(
            engine.audio.as_ref().and_then(|a| a.last_consumed_msn),
            Some(11)
        );

        // Switch to `muxed` while Audio is ahead at MSN 11!
        assert!(engine.set_preferred_layer(Some("muxed".into())));
        loop {
            match engine.next_action() {
                HlsAction::Finished => break,
                HlsAction::FetchPlaylist { role, url } => {
                    engine
                        .schedule_playlist_for(role, &url, muxed_full)
                        .unwrap();
                }
                HlsAction::FetchInit { role, init } => {
                    engine
                        .track_input(role, MediaRequest::Init)
                        .push(&mux_init, now, &mut tap, &mut out)
                        .unwrap();
                    engine.note_init_fetched(role, init);
                }
                HlsAction::FetchSegment { role, msn, .. } => {
                    let seg = full_seg(&mux_frags, (msn - 10) as usize);
                    engine
                        .track_input(role, MediaRequest::Media(msn))
                        .push(&seg, now, &mut tap, &mut out)
                        .unwrap();
                    engine.note_segment_fetched(role, msn);
                }
                other => panic!("unexpected action: {other:?}"),
            }
        }

        let a_dts: Vec<u64> = out
            .iter()
            .filter(|f| matches!(f.frame, MediaFrame::Audio { .. }))
            .map(|f| f.frame.get_decode_timestamp_ns())
            .collect();
        let v_dts: Vec<u64> = out
            .iter()
            .filter(|f| matches!(f.frame, MediaFrame::Video { .. }))
            .map(|f| f.frame.get_decode_timestamp_ns())
            .collect();
        let expected: Vec<u64> = (0..150u64).map(|i| i * 20_000_000).collect();
        assert_eq!(v_dts, expected);
        assert_eq!(a_dts, expected);
    }
}

#[test]
fn audio_only_ordered_ll_switch_stages_and_zero_frame_fetch_init_switch_rejoins_cleanly() {
    use client_utils::tap::NoopTap;
    use std::time::Instant;

    let (_, _, (aud_init, _)) = build_av_fmp4_fixtures();
    let master_url = Url::parse("https://example.org/master.m3u8").unwrap();
    let master = "#EXTM3U\n\
#EXT-X-STREAM-INF:BANDWIDTH=256000,CODECS=\"opus\"\nlayers/high/index.m3u8\n\
#EXT-X-STREAM-INF:BANDWIDTH=128000,CODECS=\"opus\"\nlayers/low/index.m3u8\n";

    // 1. Audio-only Ordered LL-HLS stream (`!primary.may_have_video()`): stages across GAP/dependent parts!
    let low_audio_ll = format!(
        "{PARTS_HEAD}#EXT-X-MEDIA-SEQUENCE:10\n#EXT-X-MAP:URI=\"init.mp4\"\n\
#EXT-X-PART:DURATION=0.5,URI=\"10.0.m4s\",INDEPENDENT=YES\n\
#EXT-X-PART:DURATION=0.5,URI=\"10.1.m4s\",INDEPENDENT=YES\n\
#EXT-X-PART:DURATION=0.5,URI=\"10.2.m4s\",INDEPENDENT=YES\n#EXT-X-ENDLIST\n"
    );
    let high_audio_ll = format!(
        "{PARTS_HEAD}#EXT-X-MEDIA-SEQUENCE:10\n#EXT-X-MAP:URI=\"init.mp4\"\n\
#EXT-X-PART:DURATION=0.5,URI=\"10.0.m4s\",INDEPENDENT=YES\n\
#EXT-X-PART:DURATION=0.5,URI=\"10.1.m4s\",GAP=YES\n\
#EXT-X-PART:DURATION=0.5,URI=\"10.2.m4s\",INDEPENDENT=YES\n#EXT-X-ENDLIST\n"
    );

    let mut engine = HlsPullEngine::new(
        HlsPullMode::AutoLowLatency,
        Some("low".into()),
        Default::default(),
    )
    .with_require_complete(true);
    engine
        .schedule_playlist_for(HlsTrackRole::Primary, &master_url, master)
        .unwrap();
    let HlsAction::FetchPlaylist { url: low_url, .. } = engine.next_action() else {
        panic!()
    };
    engine
        .schedule_playlist_for(HlsTrackRole::Primary, &low_url, &low_audio_ll)
        .unwrap();
    let HlsAction::FetchInit { role, init } = engine.next_action() else {
        panic!()
    };
    let mut out = Vec::new();
    let mut tap = NoopTap;
    engine
        .track_input(role, MediaRequest::Init)
        .push(&aud_init, Instant::now(), &mut tap, &mut out)
        .unwrap();
    engine.note_init_fetched(role, init);
    assert!(!engine.primary.may_have_video());

    assert!(matches!(
        engine.next_action(),
        HlsAction::FetchPart {
            msn: 10,
            part: 0,
            ..
        }
    ));
    engine.note_part_fetched(HlsTrackRole::Primary, 10, 0);

    // Switch to `high` where `(10, 1)` is `GAP=YES`: pure-audio Ordered MUST stage on `low` for `(10, 1)`!
    assert!(engine.set_preferred_layer(Some("high".into())));
    let mut part_paths = Vec::new();
    loop {
        match engine.next_action() {
            HlsAction::Finished => break,
            HlsAction::FetchPlaylist { role, url } => {
                let body = if url.path().contains("/low/") {
                    &low_audio_ll
                } else {
                    &high_audio_ll
                };
                engine.schedule_playlist_for(role, &url, body).unwrap();
            }
            HlsAction::FetchInit { role, init } => engine.note_init_fetched(role, init),
            HlsAction::FetchPart {
                role,
                url,
                msn,
                part,
                ..
            } => {
                part_paths.push(url.path().to_owned());
                engine.note_part_fetched(role, msn, part);
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }
    assert_eq!(
        part_paths,
        vec!["/layers/low/10.1.m4s", "/layers/high/10.2.m4s"]
    );

    // 2. 0-frame switch during `FetchInit`: switching before any media part/segment is consumed
    //    resets `initial_sync_done = false` and performs a fresh live join on `high`!
    let live_low = format!(
        "{PARTS_HEAD}#EXT-X-MEDIA-SEQUENCE:11\n#EXT-X-MAP:URI=\"init.mp4\"\n\
#EXT-X-PART:DURATION=0.5,URI=\"11.0.m4s\",INDEPENDENT=NO\n\
#EXT-X-PART:DURATION=0.5,URI=\"11.1.m4s\",INDEPENDENT=YES\n"
    );
    let live_high = format!(
        "{PARTS_HEAD}#EXT-X-MEDIA-SEQUENCE:11\n#EXT-X-MAP:URI=\"init.mp4\"\n\
#EXT-X-PART:DURATION=0.5,URI=\"11.0.m4s\",INDEPENDENT=NO\n\
#EXT-X-PART:DURATION=0.5,URI=\"11.1.m4s\",INDEPENDENT=NO\n\
#EXT-X-PART:DURATION=0.5,URI=\"11.2.m4s\",INDEPENDENT=YES\n"
    );
    let mut join_eng = HlsPullEngine::new(
        HlsPullMode::AutoLowLatency,
        Some("low".into()),
        Default::default(),
    )
    .with_require_complete(true);
    join_eng
        .schedule_playlist_for(HlsTrackRole::Primary, &master_url, master)
        .unwrap();
    let HlsAction::FetchPlaylist { url: l_url, .. } = join_eng.next_action() else {
        panic!()
    };
    join_eng
        .schedule_playlist_for(HlsTrackRole::Primary, &l_url, &live_low)
        .unwrap();
    let HlsAction::FetchInit { role, init } = join_eng.next_action() else {
        panic!()
    };
    join_eng.note_init_fetched(role, init);
    // Switch to `high` BEFORE any media part is consumed!
    assert!(join_eng.set_preferred_layer(Some("high".into())));
    let HlsAction::FetchPlaylist { url: h_url, .. } = join_eng.next_action() else {
        panic!()
    };
    join_eng
        .schedule_playlist_for(HlsTrackRole::Primary, &h_url, &live_high)
        .unwrap();
    let HlsAction::FetchInit { role, init: h_init } = join_eng.next_action() else {
        panic!()
    };
    assert!(h_init.url.path().contains("/high/"));
    join_eng.note_init_fetched(role, h_init);
    // Fresh live join on `high` picks newest independent part `(11, 2)`, NOT dependent `(11, 0)` or `(11, 1)`!
    assert!(matches!(
        join_eng.next_action(),
        HlsAction::FetchPart {
            msn: 11,
            part: 2,
            ref url,
            ..
        } if url.path().contains("/high/")
    ));
}
