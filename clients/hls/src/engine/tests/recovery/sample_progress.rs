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
            .track_input(role, MediaRequest::Init(init.discontinuity_sequence))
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
            .track_input(role, MediaRequest::Init(init.discontinuity_sequence))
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
            .track_input(role, MediaRequest::Init(init.discontinuity_sequence))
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
                        .track_input(role, MediaRequest::Init(init.discontinuity_sequence))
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
                        .track_input(role, MediaRequest::Init(init.discontinuity_sequence))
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
                        .track_input(role, MediaRequest::Init(init.discontinuity_sequence))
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
        .track_input(role, MediaRequest::Init(init.discontinuity_sequence))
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

#[test]
fn continuous_variant_switch_preserves_preroll_shift_and_discontinuity_resets_it() {
    use client_utils::tap::NoopTap;
    use codec_common::{
        FrameType, MediaFrameTimestamp,
        audio::{
            AudioCodecCommon, AudioConfig, AudioFrameInfo, ChannelLayout, OpusConfig, SampleFormat,
            SampleRate,
        },
        video::{VideoCodecCommon, VideoConfig, VideoFrameInfo, VideoFrameUnit},
    };
    use codec_h264::{
        avc_decoder_configuration_record::AvcDecoderConfigurationRecord,
        nalu::NalUnit,
        pps::Pps,
        sps::{Sps, chroma_format_idc::ChromaFormatIdc},
    };
    use media_core::MediaFrame;
    use mp4_adapter::live::{Fmp4StreamMuxConfig, Fmp4StreamMuxEngine, FragmentMode};
    use std::time::Instant;
    use tokio_util::bytes::Bytes;
    use wire_codec::WireDecode;

    const SPS: &[u8] = &[
        0x67, 0x42, 0xC0, 0x1E, 0xD9, 0x01, 0x01, 0xFB, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10,
        0x00, 0x00, 0x03, 0x03, 0xC0, 0xF1, 0x42, 0x99, 0x60,
    ];
    const PPS: &[u8] = &[0x68, 0xCB, 0x83, 0xCB, 0x20];
    const IDR: &[u8] = &[0x65, 0x88, 0x84, 0x00, 0x10];
    const NON_IDR: &[u8] = &[0x41, 0x9A, 0x24, 0x6C];

    let sps = NalUnit::decode_exact(Bytes::from_static(SPS)).unwrap();
    let pps = NalUnit::decode_exact(Bytes::from_static(PPS)).unwrap();
    let avcc = AvcDecoderConfigurationRecord::try_from((
        &Sps::try_from(&sps).unwrap(),
        &Pps::try_from((ChromaFormatIdc::Chroma420, &pps)).unwrap(),
    ))
    .unwrap();
    let idr = NalUnit::decode_exact(Bytes::from_static(IDR)).unwrap();
    let bframe = NalUnit::decode_exact(Bytes::from_static(NON_IDR)).unwrap();
    let acfg = AudioConfig::Opus(OpusConfig::default());
    let afmt = acfg.audio_format().unwrap();

    let mux_primed = |video: bool, audio: bool| -> (Bytes, Vec<Bytes>) {
        let mut mux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
            expect_video: video,
            expect_audio: audio,
            fragment_mode: FragmentMode::EveryKeyframe,
            max_fragment_duration_ns: 1_000_000_000,
            ..Default::default()
        })
        .unwrap();
        let mut chunks = Vec::new();
        if video {
            chunks.extend(
                mux.push_frame_traced(&MediaFrame::VideoConfig {
                    timestamp_nano: 0,
                    config: Box::new(VideoConfig::from(avcc.clone())),
                    layer_id: None,
                })
                .unwrap()
                .into_chunks(),
            );
        }
        if audio {
            chunks.extend(
                mux.push_frame_traced(&MediaFrame::AudioConfig {
                    timestamp_nano: 0,
                    audio_format: afmt,
                    config: Box::new(acfg.clone()),
                })
                .unwrap()
                .into_chunks(),
            );
        }
        for seg in 0..2u64 {
            let base = 200_000_000 + seg * 1_000_000_000;
            if video {
                // Negative CTS on the B-frame produces an elst preroll (~33.33ms).
                chunks.extend(
                    mux.push_frame_traced(&MediaFrame::Video {
                        frame_info: VideoFrameInfo::new(
                            VideoCodecCommon::AVC,
                            FrameType::KeyFrame,
                            MediaFrameTimestamp::new(base + 66_666_667, base),
                        ),
                        payload: VideoFrameUnit::H264 {
                            nal_units: vec![idr.clone()],
                        },
                    })
                    .unwrap()
                    .into_chunks(),
                );
                chunks.extend(
                    mux.push_frame_traced(&MediaFrame::Video {
                        frame_info: VideoFrameInfo::new(
                            VideoCodecCommon::AVC,
                            FrameType::CodedFrames,
                            MediaFrameTimestamp::new(base - 33_333_333, base + 33_333_333),
                        ),
                        payload: VideoFrameUnit::H264 {
                            nal_units: vec![bframe.clone()],
                        },
                    })
                    .unwrap()
                    .into_chunks(),
                );
            }
            if audio {
                for i in 0..2u64 {
                    chunks.extend(
                        mux.push_frame_traced(&MediaFrame::Audio {
                            frame_info: AudioFrameInfo::new(
                                AudioCodecCommon::OPUS,
                                FrameType::KeyFrame,
                                SampleRate::Hz48000,
                                SampleFormat::S16,
                                ChannelLayout::Stereo,
                                base + i * 20_000_000,
                            ),
                            payload: Bytes::from_static(&[0xF8, 0xFF, 0xFE, 0x01]),
                        })
                        .unwrap()
                        .into_chunks(),
                    );
                }
            }
        }
        chunks.extend(mux.flush_traced().unwrap());
        let init = chunks.iter().find(|c| c.is_init).unwrap().bytes.clone();
        let segs: Vec<Bytes> = chunks
            .into_iter()
            .filter(|c| !c.is_init)
            .map(|c| c.bytes)
            .collect();
        (init, segs)
    };

    let (mux_init, mux_segs) = mux_primed(true, true);
    let (aud_init, aud_segs) = mux_primed(false, true);
    // Inject a single-entry edts/elst (media_time=6000 @ 90kHz => -66.67ms edit_shift_ns) into
    // track 1 of mux_init so primary establishes a genuine non-zero timeline_shift_ns (~33.33ms).
    let mux_init = {
        let mut out = mux_init.to_vec();
        let moov_pos = out.windows(4).position(|w| w == b"moov").unwrap() - 4;
        let trak_pos = out[moov_pos + 8..]
            .windows(4)
            .position(|w| w == b"trak")
            .unwrap()
            + moov_pos
            + 8
            - 4;
        let tkhd_pos = out[trak_pos + 8..]
            .windows(4)
            .position(|w| w == b"tkhd")
            .unwrap()
            + trak_pos
            + 8
            - 4;
        let tkhd_size =
            u32::from_be_bytes(out[tkhd_pos..tkhd_pos + 4].try_into().unwrap()) as usize;
        let insert_at = tkhd_pos + tkhd_size;
        let mut edts = Vec::with_capacity(36);
        edts.extend_from_slice(&36u32.to_be_bytes());
        edts.extend_from_slice(b"edts");
        edts.extend_from_slice(&28u32.to_be_bytes());
        edts.extend_from_slice(b"elst");
        edts.extend_from_slice(&0u32.to_be_bytes()); // v0, flags=0
        edts.extend_from_slice(&1u32.to_be_bytes()); // entry_count=1
        edts.extend_from_slice(&0u32.to_be_bytes()); // segment_duration=0
        edts.extend_from_slice(&6_000i32.to_be_bytes());
        edts.extend_from_slice(&1i16.to_be_bytes()); // media_rate_integer=1
        edts.extend_from_slice(&0i16.to_be_bytes()); // media_rate_fraction=0
        out.splice(insert_at..insert_at, edts);
        let moov_size = u32::from_be_bytes(out[moov_pos..moov_pos + 4].try_into().unwrap()) + 36;
        out[moov_pos..moov_pos + 4].copy_from_slice(&moov_size.to_be_bytes());
        let trak_size = u32::from_be_bytes(out[trak_pos..trak_pos + 4].try_into().unwrap()) + 36;
        out[trak_pos..trak_pos + 4].copy_from_slice(&trak_size.to_be_bytes());
        Bytes::from(out)
    };
    assert!(mux_segs.len() >= 2 && aud_segs.len() >= 2);
    let now = Instant::now();
    let mut tap = NoopTap;
    let master_url = Url::parse("https://example.org/master.m3u8").unwrap();
    let master = "#EXTM3U\n\
#EXT-X-VERSION:7\n\
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"main\",DEFAULT=YES,URI=\"audio/index.m3u8\"\n\
#EXT-X-STREAM-INF:BANDWIDTH=1000\nlayers/low/index.m3u8\n\
#EXT-X-STREAM-INF:BANDWIDTH=2000\nlayers/high/index.m3u8\n\
#EXT-X-STREAM-INF:BANDWIDTH=3000,AUDIO=\"aud\"\nlayers/split/index.m3u8\n";
    let vod = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n\
#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:1.0,\n0.m4s\n#EXTINF:1.0,\n1.m4s\n#EXT-X-ENDLIST\n";

    // 1. muxed -> muxed switch keeps timeline_shift_ns so post-switch IDR at 1.0s is NOT dropped.
    for target_layer in ["high", "split"] {
        let mut engine = HlsPullEngine::new(
            HlsPullMode::StandardSegments,
            Some("low".into()),
            Default::default(),
        )
        .with_require_complete(true);
        engine
            .schedule_playlist_for(HlsTrackRole::Primary, &master_url, master)
            .unwrap();
        let HlsAction::FetchPlaylist { url: l_url, .. } = engine.next_action() else {
            panic!()
        };
        engine
            .schedule_playlist_for(HlsTrackRole::Primary, &l_url, vod)
            .unwrap();
        let mut out = Vec::new();
        let HlsAction::FetchInit { role, init } = engine.next_action() else {
            panic!()
        };
        engine
            .track_input(role, MediaRequest::Init(init.discontinuity_sequence))
            .push(&mux_init, now, &mut tap, &mut out)
            .unwrap();
        engine.note_init_fetched(role, init);

        let HlsAction::FetchSegment { role, msn: 0, .. } = engine.next_action() else {
            panic!()
        };
        engine
            .track_input(role, MediaRequest::Media(0))
            .push(&mux_segs[0], now, &mut tap, &mut out)
            .unwrap();
        engine.note_segment_fetched(role, 0);

        assert!(engine.set_preferred_layer(Some(target_layer.into())));
        let mut saw_seg1_video_key = false;
        let mut seg1_audio_dts = None;
        let mut seg1_video_dts = None;
        loop {
            match engine.next_action() {
                HlsAction::Finished => break,
                HlsAction::FetchPlaylist { role, url } => {
                    engine.schedule_playlist_for(role, &url, vod).unwrap();
                }
                HlsAction::FetchInit { role, init } => {
                    let bytes = if role == HlsTrackRole::Audio {
                        &aud_init
                    } else {
                        &mux_init
                    };
                    engine
                        .track_input(role, MediaRequest::Init(init.discontinuity_sequence))
                        .push(bytes, now, &mut tap, &mut out)
                        .unwrap();
                    engine.note_init_fetched(role, init);
                }
                HlsAction::FetchSegment { role, msn: 1, .. } => {
                    let bytes = if role == HlsTrackRole::Audio {
                        &aud_segs[1]
                    } else {
                        &mux_segs[1]
                    };
                    let start = out.len();
                    engine
                        .track_input(role, MediaRequest::Media(1))
                        .push(bytes, now, &mut tap, &mut out)
                        .unwrap();
                    engine.note_segment_fetched(role, 1);
                    for item in &out[start..] {
                        match &item.frame {
                            MediaFrame::Video { frame_info, .. }
                                if frame_info.frame_type == FrameType::KeyFrame =>
                            {
                                saw_seg1_video_key = true;
                                seg1_video_dts = Some(frame_info.timestamp.dts());
                            }
                            MediaFrame::Audio { frame_info, .. } if role == HlsTrackRole::Audio => {
                                seg1_audio_dts.get_or_insert(frame_info.timestamp_nano);
                            }
                            _ => {}
                        }
                    }
                }
                other => panic!("unexpected action: {other:?}"),
            }
        }
        assert!(
            saw_seg1_video_key,
            "post-switch IDR dropped on muxed -> {target_layer}"
        );
        assert!(
            seg1_video_dts.unwrap() > 1_000_000_000,
            "expected preserved preroll shift on muxed -> {target_layer}, got {seg1_video_dts:?}"
        );
        if target_layer == "split" {
            assert!(
                seg1_audio_dts.unwrap() > 1_000_000_000,
                "new split audio demuxer failed to inherit primary timeline_shift_ns: {seg1_audio_dts:?}"
            );
        }
    }

    // 2. #EXT-X-DISCONTINUITY resets timeline_shift_ns before pushing post-discontinuity moov.
    let disc_vod = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:0\n\
#EXT-X-MAP:URI=\"init1.mp4\"\n#EXTINF:1.0,\n0.m4s\n#EXT-X-DISCONTINUITY\n\
#EXT-X-MAP:URI=\"init2.mp4\"\n#EXTINF:1.0,\n1.m4s\n#EXT-X-ENDLIST\n";
    let mut disc_eng = HlsPullEngine::new(HlsPullMode::StandardSegments, None, Default::default());
    let disc_url = Url::parse("https://example.org/disc.m3u8").unwrap();
    disc_eng
        .schedule_playlist_for(HlsTrackRole::Primary, &disc_url, disc_vod)
        .unwrap();
    let mut out = Vec::new();
    let mut seg1_dts = None;
    loop {
        match disc_eng.next_action() {
            HlsAction::Finished => break,
            HlsAction::FetchInit { role, init } => {
                disc_eng
                    .track_input(role, MediaRequest::Init(init.discontinuity_sequence))
                    .push(&mux_init, now, &mut tap, &mut out)
                    .unwrap();
                disc_eng.note_init_fetched(role, init);
            }
            HlsAction::FetchSegment { role, msn, .. } => {
                let start = out.len();
                disc_eng
                    .track_input(role, MediaRequest::Media(msn))
                    .push(&mux_segs[msn as usize], now, &mut tap, &mut out)
                    .unwrap();
                disc_eng.note_segment_fetched(role, msn);
                if msn == 1 {
                    seg1_dts = out[start..].iter().find_map(|item| match &item.frame {
                        MediaFrame::Video { frame_info, .. } => Some(frame_info.timestamp.dts()),
                        _ => None,
                    });
                }
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }
    assert!(
        seg1_dts.unwrap() < 1_000_000_000,
        "expected discontinuity reset to drop the old preroll shift (seg1_dts={seg1_dts:?})"
    );
}
