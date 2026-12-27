use super::*;

fn init_at(url: &Url, discontinuity_sequence: u64) -> HlsInit {
    HlsInit {
        url: url.clone(),
        byte_range: None,
        discontinuity_sequence,
    }
}

#[test]
fn av2_hls_uses_only_selected_variant_and_commits_its_declaration_on_switch() {
    let master = "#EXTM3U\n\
        #EXT-X-STREAM-INF:BANDWIDTH=300,CODECS=\"av02.0000X\"\nlayers/bad/index.m3u8\n\
        #EXT-X-STREAM-INF:BANDWIDTH=200,CODECS=\"av02.0000M,mp4a.40.2\"\nlayers/high/index.m3u8\n\
        #EXT-X-STREAM-INF:BANDWIDTH=100\nlayers/low/index.m3u8\n";
    let role = HlsTrackRole::Primary;
    let url = Url::parse("https://example.org/master.m3u8").unwrap();
    let mut engine = HlsPullEngine::new(
        HlsPullMode::StandardSegments,
        Some("low".into()),
        Default::default(),
    );
    engine.schedule_playlist_for(role, &url, master).unwrap();
    assert!(!engine.primary.codecs.declares_av2());
    assert!(!engine.set_preferred_layer(Some("bad".into())));
    assert!(
        matches!(engine.next_action(), HlsAction::FetchPlaylist { url, .. }
        if url.path() == "/layers/low/index.m3u8")
    );
    assert!(engine.set_preferred_layer(Some("high".into())));
    let HlsAction::FetchPlaylist { url: candidate, .. } = engine.next_action() else {
        panic!()
    };
    assert_eq!(candidate.path(), "/layers/high/index.m3u8");
    assert!(!engine.primary.codecs.declares_av2());
    engine.schedule_playlist_for(role, &candidate,
        "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:1\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:1,\ns.m4s\n"
    ).unwrap();
    assert_eq!(
        engine.primary.codecs,
        ManifestCodecs::parse(Some("av02.0000M")).unwrap()
    );
    assert!(
        matches!(engine.next_action(), HlsAction::FetchInit { init, .. }
        if init.url.path() == "/layers/high/init.mp4")
    );

    let mut invalid = HlsPullEngine::new(HlsPullMode::StandardSegments, None, Default::default());
    assert!(matches!(
        invalid.schedule_playlist_for(role, &url, master),
        Err(HlsClientError::Mp4Adapter(
            mp4_adapter::errors::Mp4AdapterError::InvalidAv2Codec { index: 0, .. }
        ))
    ));
    assert!(invalid.primary.media_url.is_none() && invalid.queue.is_empty());
}

#[test]
fn rejected_layer_resolution_keeps_the_queue_and_samples_safe_reasons() {
    let logs = yams_diagnostics::testing::LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(logs.writer())
        .finish();
    let _guard = yams_diagnostics::testing::set_default!(subscriber);
    let mut engine = HlsPullEngine::new(
        HlsPullMode::StandardSegments,
        Some("low".into()),
        Default::default(),
    );
    let url = Url::parse("https://example.org/live/master.m3u8?sig=PRIVATE").unwrap();
    let master = "#EXTM3U\n\
        #EXT-X-STREAM-INF:BANDWIDTH=100\n\
        layers/low/index.m3u8\n\
        #EXT-X-STREAM-INF:BANDWIDTH=200\n\
        https://PRIVATE:invalid/layers/high/index.m3u8?sig=PRIVATE\n";
    engine
        .schedule_playlist_for(HlsTrackRole::Primary, &url, master)
        .unwrap();
    for _ in 0..5 {
        assert!(!engine.set_preferred_layer(Some("high".into())));
    }
    assert!(matches!(engine.next_action(), HlsAction::FetchPlaylist {
        role: HlsTrackRole::Primary, url
    } if url.path() == "/live/layers/low/index.m3u8"));
    let output = logs.contents();
    assert_eq!(
        output.matches("segmented.layer_fallback").count(),
        3,
        "{output}"
    );
    assert!(output.contains("count=4") && output.contains("hls.resolve"));
    assert!(output.contains("hls.invalid_url") && !output.contains("PRIVATE"));
}

#[test]
fn hls_engine_selects_layer_preserves_query_tokens_and_prunes_consumed_window() {
    let mut engine = HlsPullEngine::new(
        HlsPullMode::AutoLowLatency,
        Some("l".to_owned()),
        Fmp4StreamDemuxConfig::default(),
    );
    let master_url =
        Url::parse("http://127.0.0.1:8000/hls/v1/live/s/master.m3u8?token=sec123").unwrap();
    let master_m3u8 = "#EXTM3U\n\
#EXT-X-VERSION:7\n\
#EXT-X-STREAM-INF:BANDWIDTH=2000000,CODECS=\"vp08\"\n\
layers/h/index.m3u8\n\
#EXT-X-STREAM-INF:BANDWIDTH=800000,CODECS=\"vp08\"\n\
layers/l/index.m3u8\n";
    assert_eq!(
        {
            engine
                .schedule_playlist_for(HlsTrackRole::Primary, &master_url, master_m3u8)
                .unwrap();
            engine.next_action()
        },
        HlsAction::FetchPlaylist {
            role: HlsTrackRole::Primary,
            url: Url::parse("http://127.0.0.1:8000/hls/v1/live/s/layers/l/index.m3u8?token=sec123")
                .unwrap(),
        }
    );

    let media_url =
        Url::parse("http://127.0.0.1:8000/hls/v1/live/s/layers/l/index.m3u8?token=sec123").unwrap();
    engine.note_segment_fetched(HlsTrackRole::Primary, 1);
    engine.note_part_fetched(HlsTrackRole::Primary, 2, 0);
    engine.note_segment_fetched(HlsTrackRole::Primary, 10);
    let media_m3u8 = "#EXTM3U\n\
#EXT-X-VERSION:7\n\
#EXT-X-TARGETDURATION:6\n\
#EXT-X-MEDIA-SEQUENCE:10\n\
#EXT-X-MAP:URI=\"init.mp4\"\n\
#EXTINF:6.0,\n\
seg_10.m4s\n\
#EXTINF:6.0,\n\
seg_11.m4s\n";
    let first = {
        engine
            .schedule_playlist_for(HlsTrackRole::Primary, &media_url, media_m3u8)
            .unwrap();
        engine.next_action()
    };
    let expected_init =
        Url::parse("http://127.0.0.1:8000/hls/v1/live/s/layers/l/init.mp4?token=sec123").unwrap();
    assert_eq!(
        first,
        HlsAction::FetchInit {
            role: HlsTrackRole::Primary,
            init: HlsInit {
                url: expected_init.clone(),
                byte_range: None,
                discontinuity_sequence: 0,
            },
        }
    );
    engine.note_init_fetched(HlsTrackRole::Primary, init_at(&expected_init, 0));
    let segment = engine.next_action();
    let debug = format!("{first:?} {first:#?} {segment:?} {segment:#?}");
    assert!(
        !debug.contains("sec123") && !debug.contains("/hls/"),
        "{debug}"
    );
    assert!(debug.contains("msn: 11"));
    assert_eq!(
        segment,
        HlsAction::FetchSegment {
            role: HlsTrackRole::Primary,
            url: Url::parse("http://127.0.0.1:8000/hls/v1/live/s/layers/l/seg_11.m4s?token=sec123")
                .unwrap(),
            msn: 11,
            byte_range: None,
        }
    );
    engine.note_segment_fetched(HlsTrackRole::Primary, 11);
    // RFC 8216 §6.3.4: advanced standard playlist waits full target_duration (6s, NOT clamped to 2s!),
    // while unchanged reload waits target_duration / 2 (3s).
    assert_eq!(
        engine.next_action(),
        HlsAction::WaitThenReload {
            role: HlsTrackRole::Primary,
            delay: Duration::from_secs(6),
            url: media_url.clone(),
        }
    );
    assert_eq!(
        {
            engine
                .schedule_playlist_for(HlsTrackRole::Primary, &media_url, media_m3u8)
                .unwrap();
            engine.next_action()
        },
        HlsAction::WaitThenReload {
            role: HlsTrackRole::Primary,
            delay: Duration::from_secs(3),
            url: media_url.clone(),
        }
    );
    assert!(!engine.primary.consumed_segments.contains(&1));
    assert!(!engine.primary.consumed_parts.contains(&(2, 0)));
    assert!(engine.primary.consumed_segments.contains(&10));

    // SelectLayer switches variant immediately to `h` and re-fetches `layers/h/init.mp4`.
    assert!(engine.set_preferred_layer(Some("h".to_owned())));
    assert_eq!(
        engine.next_action(),
        HlsAction::FetchPlaylist {
            role: HlsTrackRole::Primary,
            url: Url::parse("http://127.0.0.1:8000/hls/v1/live/s/layers/h/index.m3u8?token=sec123")
                .unwrap(),
        }
    );
}

#[test]
fn external_ac3_correction_is_logged_once_and_retained_in_the_combined_report() {
    use client_utils::tap::NoopTap;
    use codec_common::{
        FrameType,
        audio::{AudioCodecCommon, AudioConfig, AudioFrameInfo},
    };
    use mp4_adapter::mux::Fmp4Muxer;
    use std::time::Instant;

    let logs = yams_diagnostics::testing::LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_writer(logs.writer())
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let mut engine = HlsPullEngine::new(HlsPullMode::StandardSegments, None, Default::default());
    let (_, (init, _), _) = fixtures::build_av_fmp4_fixtures();
    let now = Instant::now();
    let mut out = Vec::new();
    engine
        .primary
        .demux
        .push_bytes(&init, now, &mut NoopTap, &mut out)
        .unwrap();
    let payload = Bytes::from_static(include_bytes!("../../../../codec/ac3/tests/surround.ac3"));
    let codec = AudioCodecCommon::AC3;
    let config = AudioConfig::from_inband_frame(codec, payload.clone()).unwrap();
    let format = config.audio_format().unwrap();
    let mut wire = Vec::new();
    let mut mux = Fmp4Muxer::new(&mut wire, Default::default());
    mux.write_frame(&MediaFrame::audio_config(0, config).unwrap())
        .unwrap();
    mux.write_frame(&MediaFrame::Audio {
        frame_info: AudioFrameInfo::new(
            codec,
            FrameType::CodedFrames,
            format.sample_rate,
            format.sample_format,
            format.channels,
            0,
        ),
        payload,
    })
    .unwrap();
    mux.finish().unwrap();
    let dac3 = wire.windows(4).position(|w| w == b"dac3").unwrap() + 4;
    wire[dac3 + 2] = 0;
    let mut audio = HlsTrackState::new(
        HlsTrackRole::Audio,
        HttpFmp4DemuxEngine::new_cmaf(Default::default()),
    );
    for chunk in wire.chunks(41) {
        audio
            .demux
            .push_bytes(chunk, now, &mut NoopTap, &mut out)
            .unwrap();
    }
    let correction = audio
        .demux
        .file_info()
        .unwrap()
        .last_ac3_correction
        .unwrap();
    engine.audio = Some(audio);
    for _ in 0..2 {
        let info = engine.combined_file_info().unwrap();
        assert_eq!(info.audio_codec, Some(codec));
        assert_eq!(info.last_ac3_correction, Some(correction));
    }
    let output = logs.contents();
    assert_eq!(
        output.matches("operation=\"mp4.confirm_audio\"").count(),
        1,
        "{output}"
    );
    assert!(output.contains("actual_bps=96000"));
}

#[test]
fn ac3_rendition_without_uri_uses_the_variant_demux_only() {
    let mut engine = HlsPullEngine::new(HlsPullMode::AutoLowLatency, None, Default::default());
    let url = Url::parse("https://example.org/live/master.m3u8").unwrap();
    let master = r#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="ac3-6",NAME="Main",DEFAULT=YES,AUTOSELECT=YES,CHANNELS="6"
#EXT-X-STREAM-INF:BANDWIDTH=1500000,CODECS="avc1.42c01e,ac-3",AUDIO="ac3-6"
index.m3u8
"#;
    engine
        .schedule_playlist_for(HlsTrackRole::Primary, &url, master)
        .unwrap();
    assert!(engine.audio.is_none());
    assert!(matches!(engine.next_action(), HlsAction::FetchPlaylist {
        role: HlsTrackRole::Primary, url
    } if url.path() == "/live/index.m3u8"));
}

#[test]
fn ll_hls_schedules_older_full_segments_before_tail_parts_and_handles_byterange_map_and_audio() {
    let mut engine = HlsPullEngine::new(
        HlsPullMode::AutoLowLatency,
        None,
        Fmp4StreamDemuxConfig::default(),
    );
    let master_url = Url::parse("http://127.0.0.1:8000/hls/master.m3u8").unwrap();
    let master = "#EXTM3U\n\
#EXT-X-VERSION:7\n\
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"English\",DEFAULT=YES,URI=\"audio/index.m3u8\"\n\
#EXT-X-STREAM-INF:BANDWIDTH=1500000,CODECS=\"avc1.42c01e,mp4a.40.2\",AUDIO=\"aud\"\n\
video/index.m3u8\n";
    assert_eq!(
        {
            engine
                .schedule_playlist_for(HlsTrackRole::Primary, &master_url, master)
                .unwrap();
            engine.next_action()
        },
        HlsAction::FetchPlaylist {
            role: HlsTrackRole::Primary,
            url: Url::parse("http://127.0.0.1:8000/hls/video/index.m3u8").unwrap(),
        }
    );

    // Video playlist: VOD/catch-up with full segment 10 (no parts, byte-range), mid-stream
    // EXT-X-MAP change before segment 11 (which has parts with arbitrary names), plus trailing part 12.0!
    let video_url = Url::parse("http://127.0.0.1:8000/hls/video/index.m3u8").unwrap();
    let video_m3u8 = "#EXTM3U\n\
#EXT-X-VERSION:9\n\
#EXT-X-TARGETDURATION:2\n\
#EXT-X-PART-INF:PART-TARGET=0.5\n\
#EXT-X-MEDIA-SEQUENCE:10\n\
#EXT-X-MAP:URI=\"init1.mp4\",BYTERANGE=\"500@0\"\n\
#EXT-X-BYTERANGE:1000@500\n\
#EXTINF:2.0,\n\
archive.cmfv\n\
#EXT-X-MAP:URI=\"init2.mp4\"\n\
#EXT-X-PART:DURATION=1.0,URI=\"seg11.cmfv\",INDEPENDENT=YES,BYTERANGE=\"400@0\"\n\
#EXT-X-PART:DURATION=1.0,URI=\"seg11.cmfv\",BYTERANGE=\"600\"\n\
#EXTINF:2.0,\n\
seg11.cmfv\n\
#EXT-X-PART:DURATION=0.5,URI=\"tail_0.cmfv\",INDEPENDENT=YES\n\
#EXT-X-ENDLIST\n";

    // Next action right after ingesting Primary is Audio's initial FetchPlaylist!
    let next = {
        engine
            .schedule_playlist_for(HlsTrackRole::Primary, &video_url, video_m3u8)
            .unwrap();
        engine.next_action()
    };
    assert_eq!(
        next,
        HlsAction::FetchPlaylist {
            role: HlsTrackRole::Audio,
            url: Url::parse("http://127.0.0.1:8000/hls/audio/index.m3u8").unwrap(),
        }
    );

    let audio_url = Url::parse("http://127.0.0.1:8000/hls/audio/index.m3u8").unwrap();
    let audio_m3u8 = "#EXTM3U\n\
#EXT-X-VERSION:7\n\
#EXT-X-TARGETDURATION:2\n\
#EXT-X-MEDIA-SEQUENCE:10\n\
#EXT-X-MAP:URI=\"ainit.mp4\"\n\
#EXTINF:2.0,\n\
aseg10.cmfa\n\
#EXT-X-ENDLIST\n";

    let mut actions = Vec::new();
    let mut cur = {
        engine
            .schedule_playlist_for(HlsTrackRole::Audio, &audio_url, audio_m3u8)
            .unwrap();
        engine.next_action()
    };
    while cur != HlsAction::Finished {
        actions.push(cur);
        cur = engine.next_action();
    }

    assert_eq!(
        actions,
        vec![
            HlsAction::FetchInit {
                role: HlsTrackRole::Primary,
                init: HlsInit {
                    url: Url::parse("http://127.0.0.1:8000/hls/video/init1.mp4").unwrap(),
                    byte_range: Some(ByteRange {
                        length: 500,
                        offset: Some(0),
                    }),
                    discontinuity_sequence: 0,
                },
            },
            // Both edit lists must be available before the first media sample.
            HlsAction::FetchInit {
                role: HlsTrackRole::Audio,
                init: HlsInit {
                    url: Url::parse("http://127.0.0.1:8000/hls/audio/ainit.mp4").unwrap(),
                    byte_range: None,
                    discontinuity_sequence: 0,
                },
            },
            HlsAction::FetchSegment {
                role: HlsTrackRole::Primary,
                url: Url::parse("http://127.0.0.1:8000/hls/video/archive.cmfv").unwrap(),
                msn: 10,
                byte_range: Some(ByteRange {
                    length: 1000,
                    offset: Some(500),
                }),
            },
            HlsAction::FetchSegment {
                role: HlsTrackRole::Audio,
                url: Url::parse("http://127.0.0.1:8000/hls/audio/aseg10.cmfa").unwrap(),
                msn: 10,
                byte_range: None,
            },
            HlsAction::FetchInit {
                role: HlsTrackRole::Primary,
                init: HlsInit {
                    url: Url::parse("http://127.0.0.1:8000/hls/video/init2.mp4").unwrap(),
                    byte_range: None,
                    discontinuity_sequence: 0,
                },
            },
            HlsAction::FetchPart {
                role: HlsTrackRole::Primary,
                url: Url::parse("http://127.0.0.1:8000/hls/video/seg11.cmfv").unwrap(),
                msn: 11,
                part: 0,
                byte_range: Some(ByteRange {
                    length: 400,
                    offset: Some(0),
                }),
            },
            HlsAction::FetchPart {
                role: HlsTrackRole::Primary,
                url: Url::parse("http://127.0.0.1:8000/hls/video/seg11.cmfv").unwrap(),
                msn: 11,
                part: 1,
                byte_range: Some(ByteRange {
                    length: 600,
                    offset: Some(400),
                }),
            },
            HlsAction::FetchPart {
                role: HlsTrackRole::Primary,
                url: Url::parse("http://127.0.0.1:8000/hls/video/tail_0.cmfv").unwrap(),
                msn: 12,
                part: 0,
                byte_range: None,
            },
        ]
    );
}

/// Follow the actual media requests across a switch, including any probes of
/// the candidate and reloads of the current rendition before it is safe.
fn ordered_switch_paths(low: &str, high: &str, switch_after: usize) -> Vec<String> {
    let master = Url::parse("https://example.org/master.m3u8").unwrap();
    let role = HlsTrackRole::Primary;
    let mut engine = HlsPullEngine::new(
        HlsPullMode::AutoLowLatency,
        Some("low".into()),
        Default::default(),
    )
    .with_require_complete(true);
    engine
        .schedule_playlist_for(
            role,
            &master,
            "#EXTM3U\n\
#EXT-X-STREAM-INF:BANDWIDTH=2000\nlayers/high/index.m3u8\n\
#EXT-X-STREAM-INF:BANDWIDTH=500\nlayers/low/index.m3u8\n",
        )
        .unwrap();
    let mut paths = Vec::new();
    for _ in 0..32 {
        let url = match engine.next_action() {
            HlsAction::FetchPlaylist { url, .. } => {
                let playlist = if url.path().contains("/low/") {
                    low
                } else {
                    high
                };
                engine.schedule_playlist_for(role, &url, playlist).unwrap();
                continue;
            }
            HlsAction::FetchInit { init, .. } => {
                engine.note_init_fetched(role, init);
                continue;
            }
            HlsAction::FetchSegment { url, msn, .. } => {
                engine.note_segment_fetched(role, msn);
                url
            }
            HlsAction::FetchPart { url, msn, part, .. } => {
                engine.note_part_fetched(role, msn, part);
                url
            }
            HlsAction::Finished => {
                assert_eq!(engine.parts_skipped(), 0);
                return paths;
            }
            action => panic!("unexpected action {action:?} after {paths:?}"),
        };
        paths.push(url.path().strip_prefix("/layers/").unwrap().to_owned());
        if paths.len() == switch_after {
            assert!(engine.set_preferred_layer(Some("high".into())));
        }
    }
    panic!("switch did not converge after {paths:?}")
}

#[test]
fn ordered_switch_uses_the_next_segment_before_a_later_queued_part() {
    let head = "#EXTM3U\n#EXT-X-VERSION:9\n#EXT-X-TARGETDURATION:1\n\
#EXT-X-PART-INF:PART-TARGET=0.5\n#EXT-X-MEDIA-SEQUENCE:10\n\
#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:1,\n10.m4s\n";
    let tail = "#EXTINF:1,\n11.m4s\n\
#EXT-X-PART:DURATION=0.5,URI=\"12.0.m4s\",INDEPENDENT=YES\n\
#EXT-X-PART:DURATION=0.5,URI=\"12.1.m4s\"\n#EXTINF:1,\n12.m4s\n#EXT-X-ENDLIST\n";
    let low = format!("{head}{tail}");
    let high = format!(
        "{head}#EXT-X-PART:DURATION=0.5,URI=\"11.0.m4s\",GAP=YES\n\
#EXT-X-PART:DURATION=0.5,URI=\"11.1.m4s\"\n{tail}"
    );
    assert_eq!(
        ordered_switch_paths(&low, &high, 1),
        ["low/10.m4s", "low/11.m4s", "high/12.0.m4s", "high/12.1.m4s"]
    );
}

#[test]
fn ordered_switch_must_not_close_a_segment_from_the_candidate_part_count() {
    let head = "#EXTM3U\n#EXT-X-VERSION:9\n#EXT-X-TARGETDURATION:1\n\
#EXT-X-PART-INF:PART-TARGET=0.5\n#EXT-X-MEDIA-SEQUENCE:10\n\
#EXT-X-MAP:URI=\"init.mp4\"\n";
    let tail = "#EXTINF:1,\n10.m4s\n\
#EXT-X-PART:DURATION=0.5,URI=\"11.0.m4s\",INDEPENDENT=YES\n\
#EXT-X-PART:DURATION=0.5,URI=\"11.1.m4s\"\n#EXTINF:1,\n11.m4s\n#EXT-X-ENDLIST\n";
    let low = format!(
        "{head}#EXT-X-PART:DURATION=0.44,URI=\"10.0.m4s\",INDEPENDENT=YES\n\
#EXT-X-PART:DURATION=0.44,URI=\"10.1.m4s\"\n\
#EXT-X-PART:DURATION=0.12,URI=\"10.2.m4s\"\n{tail}"
    );
    let high = format!(
        "{head}#EXT-X-PART:DURATION=0.5,URI=\"10.0.m4s\",INDEPENDENT=YES\n\
#EXT-X-PART:DURATION=0.5,URI=\"10.1.m4s\",INDEPENDENT=YES\n{tail}"
    );
    // The first and second candidate boundaries are both later than our cursor.
    for switch_after in [2, 1] {
        assert_eq!(
            ordered_switch_paths(&low, &high, switch_after),
            [
                "low/10.0.m4s",
                "low/10.1.m4s",
                "low/10.2.m4s",
                "high/11.0.m4s",
                "high/11.1.m4s"
            ]
        );
    }
}

#[test]
fn ordered_switch_can_finish_an_open_tail_at_a_rounded_extinf_boundary() {
    let low = "#EXTM3U\n#EXT-X-VERSION:9\n#EXT-X-TARGETDURATION:1\n\
#EXT-X-PART-INF:PART-TARGET=0.333333\n#EXT-X-MEDIA-SEQUENCE:10\n\
#EXT-X-MAP:URI=\"init.mp4\"\n\
#EXT-X-PART:DURATION=0.333333,URI=\"10.0.m4s\",INDEPENDENT=YES\n\
#EXT-X-PART:DURATION=0.333333,URI=\"10.1.m4s\"\n\
#EXT-X-PART:DURATION=0.333333,URI=\"10.2.m4s\"\n";
    let high = format!(
        "{low}#EXTINF:1.0,\n10.m4s\n\
#EXT-X-PART:DURATION=0.333333,URI=\"11.0.m4s\",INDEPENDENT=YES\n#EXT-X-ENDLIST\n"
    );
    assert_eq!(
        ordered_switch_paths(low, &high, 3),
        [
            "low/10.0.m4s",
            "low/10.1.m4s",
            "low/10.2.m4s",
            "high/11.0.m4s"
        ]
    );
}

mod fixtures;
mod recovery;
mod variant_handoff;

#[test]
fn discontinuity_reopens_same_init_for_full_and_partial_segments() {
    let url = Url::parse("http://example.test/index.m3u8").unwrap();
    let role = HlsTrackRole::Primary;
    for tail in [
        "#EXTINF:1,\ns1.m4s\n",
        "#EXT-X-PART:DURATION=0.5,URI=\"s1.0.m4s\",INDEPENDENT=YES\n",
    ] {
        let body = format!(
            "#EXTM3U\n#EXT-X-VERSION:9\n#EXT-X-TARGETDURATION:1\n#EXT-X-PART-INF:PART-TARGET=0.5\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:1,\ns0.m4s\n#EXT-X-DISCONTINUITY\n{tail}#EXT-X-ENDLIST\n"
        );
        let mut engine = HlsPullEngine::new(
            HlsPullMode::AutoLowLatency,
            None,
            Fmp4StreamDemuxConfig::default(),
        );
        engine.schedule_playlist_for(role, &url, &body).unwrap();
        let first = engine.next_action();
        assert!(matches!(first, HlsAction::FetchInit { .. }));
        assert!(matches!(
            engine.next_action(),
            HlsAction::FetchSegment { msn: 0, .. }
        ));
        let HlsAction::FetchInit { mut init, .. } = first else {
            unreachable!()
        };
        assert_eq!(init.discontinuity_sequence, 0);
        init.discontinuity_sequence = 1;
        assert_eq!(engine.next_action(), HlsAction::FetchInit { role, init });
        assert!(matches!(
            engine.next_action(),
            HlsAction::FetchSegment { msn: 1, .. }
                | HlsAction::FetchPart {
                    msn: 1,
                    part: 0,
                    ..
                }
        ));
    }
}

#[test]
fn encrypted_hls_playlists_fail_fast_without_keys_and_deduplicate_scte35_dateranges() {
    use scte35_formats::{SpliceCommand, SpliceInfoSection, SpliceInsert, encode_hex_0x};

    let master_url = Url::parse("http://example.test/master.m3u8").unwrap();
    let media_url = Url::parse("http://example.test/index.m3u8").unwrap();

    let encrypted_master = "#EXTM3U\n#EXT-X-VERSION:7\n\
#EXT-X-SESSION-KEY:METHOD=SAMPLE-AES-CTR,URI=\"skd://key1\"\n\
#EXT-X-STREAM-INF:BANDWIDTH=1000000\nindex.m3u8\n";
    let mut e = HlsPullEngine::new(
        HlsPullMode::StandardSegments,
        None,
        Fmp4StreamDemuxConfig::default(),
    );
    assert!(matches!(
        e.schedule_playlist_for(HlsTrackRole::Primary, &master_url, encrypted_master),
        Err(HlsClientError::EncryptedStream { ref method }) if method == "SAMPLE-AES-CTR"
    ));

    let encrypted_media = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n\
#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"skd://key2\"\n#EXTINF:2.0,\nseg0.m4s\n#EXT-X-ENDLIST\n";
    let mut e = HlsPullEngine::new(
        HlsPullMode::StandardSegments,
        None,
        Fmp4StreamDemuxConfig::default(),
    );
    assert!(matches!(
        e.schedule_playlist_for(HlsTrackRole::Primary, &media_url, encrypted_media),
        Err(HlsClientError::EncryptedStream { ref method }) if method == "SAMPLE-AES"
    ));

    let section = SpliceInfoSection::new(
        0,
        SpliceCommand::SpliceInsert(SpliceInsert {
            splice_event_id: 42,
            splice_event_cancel_indicator: false,
            out_of_network_indicator: true,
            program_splice_flag: true,
            splice_immediate_flag: true,
            splice_time: None,
            components: Vec::new(),
            break_duration: None,
            unique_program_id: 1,
            avail_num: 1,
            avails_expected: 1,
        }),
    );
    let hex = encode_hex_0x(&section.encode_to_bytes().unwrap());
    let media_with_scte35 = format!(
        "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n\
#EXT-X-DATERANGE:ID=\"ad-42\",CLASS=\"scte35\",START-DATE=\"2026-01-01T00:00:00Z\",PLANNED-DURATION=15.0,SCTE35-OUT={hex}\n\
#EXTINF:2.0,\nseg0.m4s\n"
    );
    let mut e = HlsPullEngine::new(
        HlsPullMode::StandardSegments,
        None,
        Fmp4StreamDemuxConfig::default(),
    );
    e.schedule_playlist_for(HlsTrackRole::Primary, &media_url, &media_with_scte35)
        .unwrap();
    let frame = e.take_pending_metadata().expect("expected SCTE-35 event");
    let media_core::MediaFrame::Metadata { metadata, .. } = frame else {
        panic!("expected Metadata frame");
    };
    let ev = metadata.timed_event.expect("expected timed_event");
    assert_eq!(ev.scheme_id_uri, scte35_formats::SCTE35_SCHEME_ID_URI);
    assert_eq!(ev.id, 42);
    assert_eq!(ev.duration_ns, Some(15_000_000_000));
    assert!(e.take_pending_metadata().is_none());

    // Reloading the same playlist must not re-emit `ad-42`.
    e.schedule_playlist_for(HlsTrackRole::Primary, &media_url, &media_with_scte35)
        .unwrap();
    assert!(e.take_pending_metadata().is_none());
}

#[test]
fn hls_rejects_aes128_even_with_cenc_keys_derives_event_timestamps_and_forwards_iv() {
    use scte35_formats::{SpliceInsert, encode_hex_0x};

    let media_url = Url::parse("http://example.com/live/index.m3u8").unwrap();
    let mut cfg = Fmp4StreamDemuxConfig::default();
    cfg.demux
        .cenc_keys
        .insert(mp4_adapter::cenc::CencKey::new([0x11; 16], [0x22; 16]));

    for method in ["AES-128", "UNKNOWN-SCHEME"] {
        let m3u8 = format!(
            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n\
#EXT-X-KEY:METHOD={method},URI=\"https://keys.example/k\"\n\
#EXTINF:2.0,\nseg0.m4s\n"
        );
        let mut e = HlsPullEngine::new(HlsPullMode::StandardSegments, None, cfg.clone());
        assert!(matches!(
            e.schedule_playlist_for(HlsTrackRole::Primary, &media_url, &m3u8),
            Err(HlsClientError::UnsupportedKeyMethod { .. })
        ));
    }

    // PDT + START-DATE offset produces non-zero event timestamp; SCTE-35 PTS fallback also works.
    let section = SpliceInfoSection::new(
        90_000,
        SpliceCommand::SpliceInsert(SpliceInsert {
            splice_event_id: 77,
            splice_event_cancel_indicator: false,
            out_of_network_indicator: true,
            program_splice_flag: true,
            splice_immediate_flag: false,
            splice_time: Some(scte35_formats::SpliceTime {
                pts_time: Some(180_000),
            }),
            components: Vec::new(),
            break_duration: None,
            unique_program_id: 1,
            avail_num: 1,
            avails_expected: 1,
        }),
    );
    let hex = encode_hex_0x(&section.encode_to_bytes().unwrap());
    let with_pdt = format!(
        "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n\
#EXT-X-DATERANGE:ID=\"ad-pdt\",CLASS=\"scte35\",START-DATE=\"2026-01-01T00:00:05.000Z\",SCTE35-OUT={hex}\n\
#EXT-X-PROGRAM-DATE-TIME:2026-01-01T00:00:00.000Z\n\
#EXTINF:2.0,\nseg0.m4s\n"
    );
    let mut e = HlsPullEngine::new(
        HlsPullMode::StandardSegments,
        None,
        Fmp4StreamDemuxConfig::default(),
    );
    e.schedule_playlist_for(HlsTrackRole::Primary, &media_url, &with_pdt)
        .unwrap();
    let media_core::MediaFrame::Metadata { timestamp_nano, .. } =
        e.take_pending_metadata().unwrap()
    else {
        panic!("expected metadata");
    };
    assert_eq!(timestamp_nano, 5_000_000_000);

    let without_pdt = format!(
        "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n\
#EXT-X-DATERANGE:ID=\"ad-pts\",CLASS=\"scte35\",START-DATE=\"2026-01-01T00:00:05.000Z\",SCTE35-OUT={hex}\n\
#EXTINF:2.0,\nseg0.m4s\n"
    );
    let mut e2 = HlsPullEngine::new(
        HlsPullMode::StandardSegments,
        None,
        Fmp4StreamDemuxConfig::default(),
    );
    e2.schedule_playlist_for(HlsTrackRole::Primary, &media_url, &without_pdt)
        .unwrap();
    let media_core::MediaFrame::Metadata { timestamp_nano, .. } =
        e2.take_pending_metadata().unwrap()
    else {
        panic!("expected metadata");
    };
    // (180_000 + 90_000) / 90_000 = 3s
    assert_eq!(timestamp_nano, 3_000_000_000);

    // Forward #EXT-X-KEY IV= into engine demux without error.
    let with_iv = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n\
#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"urn:test\",IV=0x0102030405060708090a0b0c0d0e0f10\n\
#EXTINF:2.0,\nseg0.m4s\n";
    let mut e3 = HlsPullEngine::new(HlsPullMode::StandardSegments, None, cfg);
    e3.schedule_playlist_for(HlsTrackRole::Primary, &media_url, with_iv)
        .unwrap();
}

#[test]
fn hls_binds_key_kid_and_iv_per_segment_across_rotation_and_rejects_encrypted_subtitles() {
    let media_url = Url::parse("https://example.com/live/index.m3u8").unwrap();
    let mut cfg = Fmp4StreamDemuxConfig::default();
    let kid1 = [0x11u8; 16];
    let kid2 = [0x22u8; 16];
    let kid3 = [0x33u8; 16];
    let iv1 = [0xA1u8; 16];
    let iv2 = [0xB2u8; 16];
    let iv3 = [0xC3u8; 16];
    cfg.demux
        .cenc_keys
        .insert(mp4_adapter::cenc::CencKey::new(kid1, [0x01; 16]));
    cfg.demux
        .cenc_keys
        .insert(mp4_adapter::cenc::CencKey::new(kid2, [0x02; 16]));
    cfg.demux
        .cenc_keys
        .insert(mp4_adapter::cenc::CencKey::new(kid3, [0x03; 16]));

    let rotating = format!(
        "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:10\n\
#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"urn:mpeg:cenc:kid:{}\",IV=0x{}\n\
#EXTINF:2.0,\nseg_10.m4s\n\
#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"urn:mpeg:cenc:kid:{}\",IV=0x{}\n\
#EXTINF:2.0,\nseg_11.m4s\n\
#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"urn:mpeg:cenc:kid:{}\"\n\
#EXTINF:2.0,\nseg_12.m4s\n\
#EXT-X-KEY:METHOD=NONE\n\
#EXTINF:2.0,\nseg_13.m4s\n\
#EXT-X-KEY:METHOD=SAMPLE-AES,URI=\"urn:mpeg:cenc:kid:{}\",IV=0x{}\n\
#EXT-X-PART:DURATION=1.0,URI=\"part_14_0.m4s\",INDEPENDENT=YES\n",
        mp4_adapter::cenc::format_kid_uuid(&kid1),
        iv1.iter().map(|b| format!("{b:02x}")).collect::<String>(),
        mp4_adapter::cenc::format_kid_uuid(&kid2),
        iv2.iter().map(|b| format!("{b:02x}")).collect::<String>(),
        mp4_adapter::cenc::format_kid_uuid(&kid2),
        mp4_adapter::cenc::format_kid_uuid(&kid3),
        iv3.iter().map(|b| format!("{b:02x}")).collect::<String>(),
    );
    let mut eng = HlsPullEngine::new(HlsPullMode::StandardSegments, None, cfg.clone());
    eng.schedule_playlist_for(HlsTrackRole::Primary, &media_url, &rotating)
        .unwrap();

    let keys = &eng.primary.segment_keys;
    let k10 = keys.get(&10).expect("seg 10 key");
    assert_eq!(k10.effective_iv(10), Some(iv1));

    let k11 = keys.get(&11).expect("seg 11 key");
    assert_eq!(k11.effective_iv(11), Some(iv2));

    // Omitted IV on SAMPLE-AES (CBCS) MUST return None (no fabricated MSN IV).
    let k12 = keys.get(&12).expect("seg 12 key");
    assert_eq!(k12.effective_iv(12), None);

    // METHOD=NONE clears the active key for seg 13.
    assert!(!keys.contains_key(&13));

    // Trailing key binds to MSN 14 without clobbering seg 10..12.
    let k14 = keys.get(&14).expect("trailing msn 14 key");
    assert_eq!(k14.effective_iv(14), Some(iv3));

    // SAMPLE-AES-CTR (CENC) without IV= also returns None; only AES-128 derives MSN IV.
    let cenc_no_iv = format!(
        "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:20\n\
#EXT-X-KEY:METHOD=SAMPLE-AES-CTR,URI=\"urn:mpeg:cenc:kid:{}\"\n\
#EXTINF:2.0,\nseg_20.m4s\n",
        mp4_adapter::cenc::format_kid_uuid(&kid1),
    );
    let mut cenc_eng = HlsPullEngine::new(HlsPullMode::StandardSegments, None, cfg.clone());
    cenc_eng
        .schedule_playlist_for(HlsTrackRole::Primary, &media_url, &cenc_no_iv)
        .unwrap();
    assert_eq!(
        cenc_eng
            .primary
            .segment_keys
            .get(&20)
            .unwrap()
            .effective_iv(20),
        None
    );
    assert_eq!(
        SegmentKey {
            method: KeyMethod::Aes128,
            explicit_iv: None,
        }
        .effective_iv(20),
        Some(20u128.to_be_bytes())
    );

    // Declared urn:mpeg:cenc:kid: absent from a non-empty keyring fails closed.
    let missing_kid = [0x99u8; 16];
    let unknown_kid_m3u8 = format!(
        "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n\
#EXT-X-KEY:METHOD=SAMPLE-AES-CTR,URI=\"urn:mpeg:cenc:kid:{}\"\n\
#EXTINF:2.0,\nseg_0.m4s\n",
        mp4_adapter::cenc::format_kid_uuid(&missing_kid),
    );
    let mut missing_eng = HlsPullEngine::new(HlsPullMode::StandardSegments, None, cfg.clone());
    assert!(matches!(
        missing_eng.schedule_playlist_for(HlsTrackRole::Primary, &media_url, &unknown_kid_m3u8),
        Err(HlsClientError::EncryptedStream { ref method }) if method == "SAMPLE-AES-CTR"
    ));

    // Encrypted subtitle playlists must fail closed even when CENC keys are supplied.
    let sub_url = Url::parse("https://example.com/live/sub.m3u8").unwrap();
    for (method, expect_encrypted) in [
        ("SAMPLE-AES-CTR", true),
        ("SAMPLE-AES", true),
        ("AES-128", false),
    ] {
        let sub_m3u8 = format!(
            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n\
#EXT-X-KEY:METHOD={method},URI=\"https://keys.example/sub\"\n\
#EXTINF:2.0,\nsub_0.vtt\n#EXT-X-ENDLIST\n"
        );
        let mut sub_eng = HlsPullEngine::new(HlsPullMode::StandardSegments, None, cfg.clone());
        let err = sub_eng
            .schedule_subtitle_playlist(&sub_url, &sub_m3u8)
            .unwrap_err();
        if expect_encrypted {
            assert!(
                matches!(err, HlsClientError::EncryptedStream { method: ref actual } if actual == method),
                "unexpected error for {method}: {err:?}"
            );
        } else {
            assert!(
                matches!(err, HlsClientError::UnsupportedKeyMethod { method: ref actual } if actual == method),
                "unexpected error for {method}: {err:?}"
            );
        }
    }
}

#[test]
fn subtitle_reload_keeps_the_ordered_prefix_beyond_the_cue_cache() {
    let mut engine = HlsPullEngine::new(HlsPullMode::StandardSegments, None, Default::default())
        .with_pull_subtitles(true);
    let url = Url::parse("https://example.org/subtitles.m3u8").unwrap();
    let mut playlist = String::from("#EXTM3U\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:0\n");
    for i in 0..1025 {
        playlist.push_str(&format!("#EXTINF:1,\n{i}.vtt\n"));
    }
    engine.schedule_subtitle_playlist(&url, &playlist).unwrap();
    engine.schedule_subtitle_playlist(&url, &playlist).unwrap();
    for expected in 0..1025 {
        let (seq, _) = engine.take_pending_subtitle_segment().unwrap();
        assert_eq!(seq, expected);
        engine.schedule_subtitle_vtt(seq, "WEBVTT\n\n").unwrap();
    }
    for _ in 0..2 {
        engine.schedule_subtitle_playlist(&url, &playlist).unwrap();
        assert!(engine.take_pending_subtitle_segment().is_none());
    }
    playlist.push_str("#EXTINF:1,\n1025.vtt\n");
    engine.schedule_subtitle_playlist(&url, &playlist).unwrap();
    assert_eq!(engine.take_pending_subtitle_segment().unwrap().0, 1025);
    assert!(engine.take_pending_subtitle_segment().is_none());
}
