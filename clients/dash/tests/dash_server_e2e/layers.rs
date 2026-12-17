use super::*;

#[tokio::test]
async fn e2e_dash_select_layer_during_inflight_segment_does_not_skip_new_layer_init() {
    pull_during_switch("static", "layers/high/", "high").await;
}

#[tokio::test]
async fn e2e_dash_rejected_live_layer_keeps_the_playable_queue() {
    pull_during_switch("dynamic", "http://[/", "low").await;
    pull_during_switch("dynamic", "http://outside.invalid/", "low").await;
}

async fn pull_during_switch(kind: &'static str, candidate: &'static str, expected: &str) {
    use std::sync::{Arc, Mutex};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        sync::Notify,
    };

    let (init_mp4, segs) = build_video_only_dash_segments(&[(5, 30), (5, 30)]);
    let seg_1 = segs[0].clone();
    let seg_2 = segs[1].clone();

    let low_seg_started = Arc::new(Notify::new());
    let release_low_seg = Arc::new(Notify::new());
    let request_log: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let started_srv = low_seg_started.clone();
    let release_srv = release_low_seg.clone();
    let log_srv = request_log.clone();

    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let init = init_mp4.clone();
            let s1 = seg_1.clone();
            let s2 = seg_2.clone();
            let started = started_srv.clone();
            let release = release_srv.clone();
            let log = log_srv.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                while let Ok(n) = sock.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("")
                        .to_owned();
                    log.lock().unwrap().push(path.clone());

                    if path == "/manifest.mpd" {
                        let mpd = format!(
                            r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="{kind}" profiles="urn:mpeg:dash:profile:isoff-on-demand:2011" minBufferTime="PT1S" mediaPresentationDuration="PT2S">
  <Period id="0" duration="PT2S">
    <AdaptationSet id="0" contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" startNumber="1" initialization="init.mp4" media="seg_$Number$.m4s">
        <SegmentTimeline><S t="0" d="1000" r="1"/></SegmentTimeline>
      </SegmentTemplate>
      <Representation id="high" bandwidth="2000000" codecs="avc1.42c01e"><BaseURL>{candidate}</BaseURL></Representation>
      <Representation id="low" bandwidth="500000" codecs="avc1.42c01e"><BaseURL>layers/low/</BaseURL></Representation>
    </AdaptationSet>
  </Period>
</MPD>"#
                        );
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/dash+xml\r\nContent-Length: {}\r\n\r\n{mpd}",
                            mpd.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                    } else if path.ends_with("/init.mp4") {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\n\r\n",
                            init.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(&init).await;
                    } else if path == "/layers/low/seg_1.m4s" {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\n\r\n",
                            s1.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(&s1[..16]).await;
                        started.notify_one();
                        release.notified().await;
                        let _ = sock.write_all(&s1[16..]).await;
                    } else if path.ends_with("/seg_1.m4s") {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\n\r\n",
                            s1.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(&s1).await;
                    } else if path.ends_with("/seg_2.m4s") {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\n\r\n",
                            s2.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(&s2).await;
                    }
                }
            });
        }
    });

    let url = Url::parse(&format!("http://{addr}/manifest.mpd")).unwrap();
    let cfg = DashClientConfig {
        preferred_layer: Some("low".into()),
        session: SessionOptions::ordered(),
        ..Default::default()
    };
    let (mut sink, mut rx) = frame_channel(64);
    let (ctrl_tx, mut ctrl_rx) = mpsc::channel(4);

    let pull_task = tokio::spawn(async move {
        let res = DashClient::<NativeHttp1Backend>::new(cfg)
            .pull(&url, &mut sink, Some(&mut ctrl_rx))
            .await;
        drop(sink);
        res
    });

    low_seg_started.notified().await;
    ctrl_tx
        .send(ClientControl::SelectLayer("high".into()))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(25)).await;
    release_low_seg.notify_one();

    let (rep, video_frames) = tokio::time::timeout(Duration::from_secs(4), async {
        let mut video_frames = 0usize;
        while let Some(item) = rx.next().await {
            if matches!(item.frame, MediaFrame::Video { .. }) {
                video_frames += 1;
                if kind == "dynamic" && video_frames == 10 {
                    ctrl_tx.send(ClientControl::Stop).await.unwrap();
                }
            }
        }
        (pull_task.await.unwrap().unwrap(), video_frames)
    })
    .await
    .unwrap();
    assert_eq!(video_frames, 10);
    assert_eq!(rep.segments_fetched, 2);

    let observed = request_log.lock().unwrap().clone();
    let mut requests = vec![
        "/manifest.mpd",
        "/layers/low/init.mp4",
        "/layers/low/seg_1.m4s",
    ];
    if expected == "high" {
        requests.push("/layers/high/init.mp4");
    }
    let second = format!("/layers/{expected}/seg_2.m4s");
    requests.push(&second);
    assert_eq!(observed, requests);
}

#[tokio::test]
async fn e2e_ended_simulcast_shared_pto_and_different_start_numbers_switch_cleanly() {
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
        let first_0 = tpl_0.timeline.first().unwrap().t.unwrap();
        let first_1 = tpl_1.timeline.first().unwrap().t.unwrap();
        assert_ne!(first_0, first_1, "layers must have divergent first_t");
        let expected_pto = first_0.min(first_1);
        assert!(expected_pto > 0);
        assert_eq!(tpl_0.presentation_time_offset, Some(expected_pto));
        assert_eq!(tpl_1.presentation_time_offset, Some(expected_pto));
        let end_0 = tpl_0.timeline.last().map(|e| e.t.unwrap() + e.d).unwrap();
        let end_1 = tpl_1.timeline.last().map(|e| e.t.unwrap() + e.d).unwrap();
        let expected_dur_secs = (end_0.max(end_1) - expected_pto) as f64 / 1000.0;
        assert_eq!(
            mpd.media_presentation_duration.map(|d| d.as_secs_f64()),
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
