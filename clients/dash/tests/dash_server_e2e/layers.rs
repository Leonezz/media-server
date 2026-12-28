use super::*;

#[tokio::test]
async fn e2e_dash_select_layer_during_inflight_segment_does_not_skip_new_layer_init() {
    pull_during_switch("static", "layers/high/", "high").await;
}

#[tokio::test]
async fn selecting_main_in_flight_prefers_the_exact_id_over_earlier_base_urls() {
    let (init, segments) = build_video_only_dash_segments(&[(10, 10); 2]);
    let mpd = br#"<MPD type="static" profiles="vod" minBufferTime="PT1S" mediaPresentationDuration="PT2S">
      <Period>
        <SegmentTemplate duration="1" initialization="$RepresentationID$.mp4" media="$RepresentationID$-$Number$.m4s"/>
        <AdaptationSet contentType="video"><Representation id="low" bandwidth="100"/></AdaptationSet>
        <AdaptationSet contentType="video">
          <Representation id="other" bandwidth="400"><BaseURL>players/main/</BaseURL></Representation>
          <Representation id="alias" bandwidth="300"><BaseURL>layers/main/</BaseURL></Representation>
        </AdaptationSet>
        <AdaptationSet contentType="video"><Representation id="main" bandwidth="200"/></AdaptationSet>
      </Period></MPD>"#;
    let (report, frames) = pull_layer_script::<NativeHttp1Backend>(
        &[
            ("/manifest.mpd", mpd),
            ("/low.mp4", &init),
            ("/low-1.m4s", &segments[0]),
            ("/main.mp4", &init),
            ("/main-2.m4s", &segments[1]),
        ],
        &[("/low-1.m4s", "main")],
        None,
    )
    .await;
    assert_eq!(report.segments_fetched, 2);
    assert_eq!(report.segments_skipped, 0);
    let timestamps = frames
        .iter()
        .filter(|frame| matches!(frame, MediaFrame::Video { .. }))
        .map(MediaFrame::get_decode_timestamp_ns);
    assert!(timestamps.eq((0..20).map(|i| i * 100_000_000u64)));
}

#[tokio::test]
async fn e2e_dash_rejected_live_layer_keeps_the_playable_queue() {
    let logs = yams_diagnostics::testing::LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(logs.writer())
        .finish();
    let _guard = yams_diagnostics::testing::set_default!(subscriber);
    pull_during_switch("dynamic", "http://[/PRIVATE", "low").await;
    let first = logs.contents();
    assert_eq!(
        first.matches("segmented.layer_fallback").count(),
        1,
        "{first}"
    );
    assert!(first.contains("dash.select") && first.contains("dash.invalid_url"));
    assert!(!first.contains("PRIVATE"));
    pull_during_switch("dynamic", "http://outside.invalid/", "low").await;
    let output = logs.contents();
    assert_eq!(
        output.matches("segmented.layer_fallback").count(),
        2,
        "{output}"
    );
    assert!(!output.contains("outside.invalid"));
}

async fn pull_layer_script<B: HttpClientBackend>(
    responses: &[(&str, &[u8])],
    commands: &[(&str, &str)],
    stop_after_video: Option<usize>,
) -> (dash_client::client::DashPullReport, Vec<MediaFrame>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = Url::parse(&format!(
        "http://{}/manifest.mpd",
        listener.local_addr().unwrap()
    ))
    .unwrap();
    let (mut sink, mut rx) = frame_channel(64);
    let (ctrl_tx, mut ctrl_rx) = mpsc::channel(4);
    let mut commands = commands.iter().peekable();
    let server = client_utils::http::serve_get_responses_with(listener, responses, |path| {
        if let Some((_, layer)) = commands.next_if(|(target, _)| *target == path) {
            ctrl_tx
                .try_send(ClientControl::SelectLayer((*layer).into()))
                .unwrap();
        }
    });
    let pull = async {
        let report = DashClient::<B>::new(DashClientConfig {
            preferred_layer: Some("low".into()),
            session: SessionOptions::ordered(),
            ..Default::default()
        })
        .pull(&url, &mut sink, Some(&mut ctrl_rx))
        .await
        .unwrap();
        drop(sink);
        report
    };
    let collect = async {
        let mut frames = Vec::new();
        let mut video = 0;
        while let Some(item) = rx.next().await {
            if matches!(item.frame, MediaFrame::Video { .. }) {
                video += 1;
                if Some(video) == stop_after_video {
                    ctrl_tx.send(ClientControl::Stop).await.unwrap();
                }
            }
            frames.push(item.frame);
        }
        frames
    };
    let ((), report, frames) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(server, pull, collect)
    })
    .await
    .unwrap();
    assert!(commands.next().is_none());
    (report, frames)
}

async fn pull_during_switch(kind: &str, candidate: &str, expected: &str) {
    let (init, segments) = build_video_only_dash_segments(&[(5, 5), (5, 5)]);
    let mpd = format!(
        r#"<MPD type="{kind}" profiles="vod" minBufferTime="PT1S" mediaPresentationDuration="PT2S">
      <Period id="0" duration="PT2S">
        <AdaptationSet contentType="video">
          <SegmentTemplate timescale="1000" startNumber="1" initialization="init.mp4" media="seg_$Number$.m4s">
            <SegmentTimeline><S t="0" d="1000" r="1"/></SegmentTimeline>
          </SegmentTemplate>
          <Representation id="high" bandwidth="2000"><BaseURL>{candidate}</BaseURL></Representation>
          <Representation id="low" bandwidth="500"><BaseURL>layers/low/</BaseURL></Representation>
        </AdaptationSet>
      </Period>
    </MPD>"#
    );
    let mut responses: Vec<(&str, &[u8])> = vec![
        ("/manifest.mpd", mpd.as_bytes()),
        ("/layers/low/init.mp4", &init),
        ("/layers/low/seg_1.m4s", &segments[0]),
    ];
    if expected == "high" {
        responses.push(("/layers/high/init.mp4", &init));
    }
    let second = format!("/layers/{expected}/seg_2.m4s");
    responses.push((&second, &segments[1]));
    let (report, frames) = pull_layer_script::<NativeHttp1Backend>(
        &responses,
        &[("/layers/low/seg_1.m4s", "high")],
        (kind == "dynamic").then_some(10),
    )
    .await;
    assert_eq!(
        frames
            .iter()
            .filter(|f| matches!(f, MediaFrame::Video { .. }))
            .count(),
        10
    );
    assert_eq!(report.segments_fetched, 2);
}

#[tokio::test]
async fn overlapping_video_switch_commits_only_a_decodable_continuation() {
    exercise_layer_probe::<NativeHttp1Backend>().await;
    #[cfg(feature = "hyper-client")]
    exercise_layer_probe::<client_utils::http::hyper_backend::HyperHttpBackend>().await;
}

async fn exercise_layer_probe<B: HttpClientBackend>() {
    // The first low GOP has slid out. Its 1s raw origin must also be used
    // for the high layer, whose media starts at zero in a different scale.
    let mpd = br#"<MPD type="static" profiles="vod" minBufferTime="PT1S" mediaPresentationDuration="PT0.5S">
      <Period id="0" duration="PT0.5S">
        <AdaptationSet contentType="video" segmentAlignment="false">
          <Representation id="low" bandwidth="500">
            <SegmentTemplate timescale="1000" presentationTimeOffset="1000" initialization="l.mp4" media="l-$Number$.m4s">
              <SegmentTimeline><S t="1000" d="200"/><S d="100"/><S d="200"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation>
          <Representation id="high" bandwidth="2000">
            <SegmentTemplate timescale="90000" startNumber="10" initialization="h.mp4" media="h-$Number$.m4s">
              <SegmentTimeline><S t="0" d="9000"/><S d="18000" r="1"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation>
        </AdaptationSet>
      </Period>
    </MPD>"#;
    let (low_init, low) = build_video_only_dash_segments(&[(20, 20), (4, 20), (2, 20), (4, 20)]);
    let (high_init, high) = build_video_only_dash_segments(&[(2, 20), (4, 20), (4, 20)]);
    let (_, intra) = build_video_only_dash_segments(&[(1, 20); 10]);
    let random_access = intra[2..6].concat();
    let prefix: &[(&str, &[u8])] = &[
        ("/manifest.mpd", mpd),
        ("/l.mp4", &low_init),
        ("/l-1.m4s", &low[1]),
        ("/h.mp4", &high_init),
    ];
    let check_output =
        |report: dash_client::client::DashPullReport, frames: &[MediaFrame], configs| {
            assert_eq!(report.segments_skipped, 0);
            assert_eq!(report.segments_fetched, 3);
            let video: Vec<_> = frames
                .iter()
                .filter(|f| matches!(f, MediaFrame::Video { .. }))
                .collect();
            assert_eq!(video.len(), 10);
            for (n, frame) in video.into_iter().enumerate() {
                let expected = (1000 + n as u64 * 50) * 1_000_000;
                assert_eq!(frame.get_decode_timestamp_ns(), expected);
                assert_eq!(frame.get_presentation_timestamp_ns(), expected);
            }
            assert_eq!(
                frames
                    .iter()
                    .filter(|f| matches!(f, MediaFrame::VideoConfig { .. }))
                    .count(),
                configs
            );
        };
    // If the 100ms IDR was trimmed, resume low for [200, 300) and retry at
    // the next common boundary. Missing or invalid probes take the same path.
    let logs = yams_diagnostics::testing::LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(logs.writer())
        .finish();
    let _guard = yams_diagnostics::testing::set_default!(subscriber);
    let fallbacks = || logs.contents().matches("segmented.layer_fallback").count();
    for (body, immediate, failed_stage) in [
        (Some(random_access.as_slice()), true, None),
        (Some(high[1].as_ref()), false, None),
        (Some(&[][..]), false, None),
        (Some(&b"\0\0\0\x04moof"[..]), false, Some("probe.media")),
        (None, false, Some("probe.init")),
    ] {
        let before = fallbacks();
        let mut responses = prefix.to_vec();
        if let Some(body) = body {
            responses.push(("/h-11.m4s", body));
        } else {
            // An invalid initialization must not leak config or fetch media.
            responses.last_mut().unwrap().1 = &[];
        }
        if !immediate {
            responses.push(("/l-2.m4s", &low[2]));
            responses.push(("/h.mp4", &high_init));
        }
        responses.push(("/h-12.m4s", &high[2]));
        let (report, frames) =
            pull_layer_script::<B>(&responses, &[("/l-1.m4s", "high")], None).await;
        check_output(report, &frames, 2);
        assert_eq!(
            fallbacks() - before,
            usize::from(failed_stage.is_some()),
            "{}",
            logs.contents()
        );
        if let Some(stage) = failed_stage {
            assert!(logs.contents().contains(stage));
        }
    }
    // A newer command cancels either speculative request, even when the
    // response would have contained a decodable continuation.
    for cancelled in ["/h.mp4", "/h-11.m4s"] {
        let mut responses = prefix.to_vec();
        if cancelled == "/h-11.m4s" {
            responses.push((cancelled, &random_access));
        }
        responses.push(("/l-2.m4s", &low[2]));
        responses.push(("/l-3.m4s", &low[3]));
        let (report, frames) = pull_layer_script::<B>(
            &responses,
            &[("/l-1.m4s", "high"), (cancelled, "low")],
            None,
        )
        .await;
        check_output(report, &frames, 1);
        assert_eq!(fallbacks(), 2, "{}", logs.contents());
    }
}

#[tokio::test]
async fn e2e_ended_simulcast_uses_a_shared_pto_across_different_start_numbers() {
    use stream_center::events::StreamTrackIds;

    let env = TestHttpEnv::start().await;
    let sid = StreamIdentifier::new("live".into(), "ended_sim".into()).unwrap();
    let mut req = PublishRequest::new(PublishProtocol::WebRTC, sid);
    req.track_ids = StreamTrackIds {
        simulcast_rids: vec!["h".to_owned(), "l".to_owned()],
        announced_video_codec: Some(VideoCodecCommon::AVC),
        announced_audio_codec: None,
        complete: true,
        ..Default::default()
    };
    let mut pub_handle = env.center.publish(req).await.unwrap();
    pub_handle.ignore_control();

    let sps = NalUnit::decode_exact(Bytes::from_static(TEST_SPS_NALU)).unwrap();
    let pps = NalUnit::decode_exact(Bytes::from_static(TEST_PPS_NALU)).unwrap();
    let avcc = AvcDecoderConfigurationRecord::try_from((
        &Sps::try_from(&sps).unwrap(),
        &Pps::try_from((ChromaFormatIdc::Chroma420, &pps)).unwrap(),
    ))
    .unwrap();
    let idr = NalUnit::decode_exact(Bytes::from_static(TEST_IDR_NALU)).unwrap();
    let pframe = NalUnit::decode_exact(Bytes::from_static(TEST_NON_IDR_NALU)).unwrap();

    for lid in ["l", "h"] {
        pub_handle
            .send(MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(VideoConfig::from(avcc.clone())),
                layer_id: Some(lid.to_owned()),
            })
            .await
            .unwrap();
    }

    // Touch manifest once after initial frames so both layer packagers spin up!
    for &ms in &[0u64, 500] {
        for lid in ["l", "h"] {
            pub_handle
                .send(
                    MediaFrame::Video {
                        frame_info: VideoFrameInfo::new(
                            VideoCodecCommon::AVC,
                            if ms == 0 {
                                FrameType::KeyFrame
                            } else {
                                FrameType::CodedFrames
                            },
                            MediaFrameTimestamp::with_timestamp_nano(ms * 1_000_000),
                        ),
                        payload: VideoFrameUnit::H264 {
                            nal_units: vec![if ms == 0 { idr.clone() } else { pframe.clone() }],
                        },
                    }
                    .with_video_layer(Some(lid.to_owned())),
                )
                .await
                .unwrap();
        }
    }

    let url = Url::parse(&format!(
        "http://{}/dash/v1/live/ended_sim/manifest.mpd",
        env.addr
    ))
    .unwrap();

    {
        let (mut warm_sink, mut warm_rx) = frame_channel(32);
        let (ctrl_tx, mut ctrl_rx) = mpsc::channel(2);
        let u = url.clone();
        let h = tokio::spawn(async move {
            DashClient::<NativeHttp1Backend>::default()
                .pull(&u, &mut warm_sink, Some(&mut ctrl_rx))
                .await
        });
        let _ = tokio::time::timeout(Duration::from_secs(3), warm_rx.next()).await;
        let _ = ctrl_tx.send(ClientControl::Stop).await;
        let _ = h.await;
    }

    // Drive `l` through 8 segments (evicting early segments past t > 0) while `h` cuts fewer,
    // longer GOPs and ends later (`end_h > end_l`), producing divergent `first_t`, `startNumber`,
    // and `last_end_t` across the two ended simulcast representations!
    for seg_idx in 1..=8u64 {
        let kf_ms = seg_idx * 2_000;
        for &(ms, is_key) in &[(kf_ms, true), (kf_ms + 500, false)] {
            if seg_idx <= 7 {
                pub_handle
                    .send(
                        MediaFrame::Video {
                            frame_info: VideoFrameInfo::new(
                                VideoCodecCommon::AVC,
                                if is_key {
                                    FrameType::KeyFrame
                                } else {
                                    FrameType::CodedFrames
                                },
                                MediaFrameTimestamp::with_timestamp_nano(ms * 1_000_000),
                            ),
                            payload: VideoFrameUnit::H264 {
                                nal_units: vec![if is_key { idr.clone() } else { pframe.clone() }],
                            },
                        }
                        .with_video_layer(Some("l".to_owned())),
                    )
                    .await
                    .unwrap();
            }
            let h_key = is_key && seg_idx % 2 == 0;
            pub_handle
                .send(
                    MediaFrame::Video {
                        frame_info: VideoFrameInfo::new(
                            VideoCodecCommon::AVC,
                            if h_key {
                                FrameType::KeyFrame
                            } else {
                                FrameType::CodedFrames
                            },
                            MediaFrameTimestamp::with_timestamp_nano(ms * 1_000_000),
                        ),
                        payload: VideoFrameUnit::H264 {
                            nal_units: vec![if h_key { idr.clone() } else { pframe.clone() }],
                        },
                    }
                    .with_video_layer(Some("h".to_owned())),
                )
                .await
                .unwrap();
        }
    }
    tokio::time::sleep(Duration::from_millis(60)).await;
    pub_handle.close().await.unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;

    // Fetch the ended static simulcast MPD directly and verify both representations share
    // the exact same `presentationTimeOffset` (`min(first_t)`) and full spanning duration!
    {
        use client_utils::{
            http::{HttpClient, HttpClientConfig, HttpClientConnection, HttpMethod},
            tap::NoopTap,
        };
        use std::sync::{Arc, Mutex};
        let http =
            HttpClient::<NativeHttp1Backend>::new(HttpClientConfig::default(), &url).unwrap();
        let (_, head, mut conn) = http
            .execute_with_tap(
                &url,
                HttpMethod::Get,
                Vec::new(),
                Bytes::new(),
                Arc::new(Mutex::new(NoopTap)),
            )
            .await
            .unwrap();
        assert_eq!(head.status, 200);
        let mut body = Vec::new();
        while let Some(chunk) = conn.next_body_chunk().await.unwrap() {
            body.extend_from_slice(&chunk);
        }
        let mpd = dash_formats::parser::parse_mpd(std::str::from_utf8(&body).unwrap()).unwrap();
        assert_eq!(mpd.mpd_type, dash_formats::types::MpdType::Static);
        let reps = &mpd.periods[0].adaptation_sets[0].representations;
        assert_eq!(reps.len(), 2);
        let tpl_0 = reps[0].segment_template.as_ref().unwrap();
        let tpl_1 = reps[1].segment_template.as_ref().unwrap();
        assert_eq!(tpl_0.timescale, 90_000);
        assert_eq!(tpl_1.timescale, tpl_0.timescale);
        let first_0 = tpl_0.timeline.first().unwrap().t.unwrap();
        let first_1 = tpl_1.timeline.first().unwrap().t.unwrap();
        assert_ne!(first_0, first_1, "layers must have divergent first_t");
        let expected_pto = first_0.min(first_1);
        assert!(expected_pto > 0);
        assert_eq!(tpl_0.presentation_time_offset, Some(expected_pto));
        assert_eq!(tpl_1.presentation_time_offset, Some(expected_pto));
        let end_0 = tpl_0
            .timeline
            .last()
            .map(|e| e.t.unwrap() + e.d.unwrap())
            .unwrap();
        let end_1 = tpl_1
            .timeline
            .last()
            .map(|e| e.t.unwrap() + e.d.unwrap())
            .unwrap();
        let expected_dur_secs = (end_0.max(end_1) - expected_pto) as f64 / tpl_0.timescale as f64;
        assert_eq!(
            mpd.media_presentation_duration
                .and_then(|d| d.as_secs_f64()),
            Some(expected_dur_secs)
        );
    }

    // Pull the ended static simulcast MPD cleanly end-to-end!
    let tap = MemoryTap::new();
    let (mut sink, mut rx) = frame_channel(64);
    let rep = DashClient::<NativeHttp1Backend>::new(DashClientConfig {
        preferred_layer: Some("l".into()),
        session: SessionOptions::ordered(),
        ..Default::default()
    })
    .with_tap(tap)
    .pull_into_sink(&url, &mut sink)
    .await
    .unwrap();
    drop(sink);
    assert!(rep.frames_emitted > 0);
    let mut frames = 0usize;
    while rx.next().await.is_some() {
        frames += 1;
    }
    assert!(frames > 0);
}
