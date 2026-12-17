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
