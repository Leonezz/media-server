use super::*;

#[tokio::test]
async fn ordered_switch_from_muxed_parts_to_external_full_audio_delivers_each_sample_once() {
    use mp4_adapter::live::{Fmp4StreamMuxConfig, Fmp4StreamMuxEngine, FragmentMode};
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    // Two independent 600ms parts in MSN 10 and one in MSN 11. The external
    // audio rendition exposes only whole segments on the same time line.
    let frames = build_frames(&(0..90).map(|i| i * 20).collect::<Vec<_>>());
    let mux = |video, audio| {
        let mut muxer = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
            expect_video: video,
            expect_audio: audio,
            fragment_mode: FragmentMode::EveryKeyframe,
            max_fragment_duration_ns: 1_200_000_000,
            ..Default::default()
        })
        .unwrap();
        let mut chunks = Vec::new();
        for frame in &frames {
            chunks.extend(muxer.push_frame_traced(frame).unwrap().into_chunks());
        }
        chunks.extend(muxer.flush_traced().unwrap());
        assert!(chunks[0].is_init);
        chunks
            .into_iter()
            .map(|chunk| chunk.bytes)
            .collect::<Vec<_>>()
    };
    let muxed = mux(true, true);
    let video = mux(true, false);
    let audio = mux(false, true);
    assert_eq!((muxed.len(), video.len(), audio.len()), (4, 4, 3));

    let master = b"#EXTM3U\n#EXT-X-VERSION:9\n\
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a\",NAME=\"main\",DEFAULT=YES,URI=\"audio/index.m3u8\"\n\
#EXT-X-STREAM-INF:BANDWIDTH=2000,AUDIO=\"a\"\nlayers/split/index.m3u8\n\
#EXT-X-STREAM-INF:BANDWIDTH=500\nlayers/muxed/index.m3u8\n";
    let primary = b"#EXTM3U\n#EXT-X-VERSION:9\n#EXT-X-TARGETDURATION:2\n\
#EXT-X-PART-INF:PART-TARGET=0.6\n#EXT-X-MEDIA-SEQUENCE:10\n#EXT-X-MAP:URI=\"init.mp4\"\n\
#EXT-X-PART:DURATION=0.6,URI=\"10.0.m4s\",INDEPENDENT=YES\n\
#EXT-X-PART:DURATION=0.6,URI=\"10.1.m4s\",INDEPENDENT=YES\n#EXTINF:1.2,\n10.m4s\n\
#EXT-X-PART:DURATION=0.6,URI=\"11.0.m4s\",INDEPENDENT=YES\n#EXTINF:0.6,\n11.m4s\n#EXT-X-ENDLIST\n";
    let rendition = b"#EXTM3U\n#EXT-X-VERSION:9\n#EXT-X-TARGETDURATION:2\n\
#EXT-X-MEDIA-SEQUENCE:10\n#EXT-X-MAP:URI=\"init.mp4\"\n\
#EXTINF:1.2,\n10.m4s\n#EXTINF:0.6,\n11.m4s\n#EXT-X-ENDLIST\n";
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = Url::parse(&format!(
        "http://{}/master.m3u8",
        listener.local_addr().unwrap()
    ))
    .unwrap();
    let (control, mut commands) = mpsc::channel(1);
    let serve = async {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut lines = BufReader::new(&mut socket).lines();
            let request = lines.next_line().await.unwrap().unwrap();
            let path = request.split_whitespace().nth(1).unwrap();
            while !lines.next_line().await.unwrap().unwrap().is_empty() {}
            let body: &[u8] = match path {
                "/master.m3u8" => master,
                "/layers/muxed/index.m3u8" | "/layers/split/index.m3u8" => primary,
                "/audio/index.m3u8" => rendition,
                "/layers/muxed/init.mp4" => &muxed[0],
                "/layers/muxed/10.0.m4s" => {
                    control
                        .send(ClientControl::SelectLayer("split".into()))
                        .await
                        .unwrap();
                    &muxed[1]
                }
                "/layers/muxed/10.1.m4s" => &muxed[2],
                "/layers/split/init.mp4" => &video[0],
                "/layers/split/10.1.m4s" => &video[2],
                "/layers/split/11.0.m4s" => &video[3],
                "/audio/init.mp4" => &audio[0],
                "/audio/10.m4s" => &audio[1],
                "/audio/11.m4s" => &audio[2],
                _ => panic!("unexpected request {path}"),
            };
            let header = format!(
                "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
                body.len()
            );
            socket.write_all(header.as_bytes()).await.unwrap();
            socket.write_all(body).await.unwrap();
        }
    };
    let (mut sink, mut rx) = frame_channel(256);
    let client = HlsClient::<NativeHttp1Backend>::new(HlsClientConfig {
        preferred_layer: Some("muxed".into()),
        session: SessionOptions::ordered(),
        ..Default::default()
    });
    let report = tokio::select! {
        report = client.pull(&url, &mut sink, Some(&mut commands)) => report.unwrap(),
        _ = serve => unreachable!(),
        _ = tokio::time::sleep(Duration::from_secs(10)) => panic!("switch stalled"),
    };
    drop(sink);
    assert_eq!(report.final_url.path(), "/layers/split/index.m3u8");
    let mut audio_ts = Vec::new();
    let mut video_ts = Vec::new();
    while let Some(item) = rx.next().await {
        let ts = item.frame.get_decode_timestamp_ns();
        match item.frame {
            MediaFrame::Audio { .. } => audio_ts.push(ts),
            MediaFrame::Video { .. } => video_ts.push(ts),
            _ => {}
        }
    }
    let expected: Vec<_> = (0..90).map(|i| i * 20_000_000).collect();
    assert_eq!(video_ts, expected);
    assert_eq!(audio_ts, expected);
}

#[tokio::test]
async fn e2e_hls_select_layer_during_inflight_segment_preserves_new_layer_playlist_and_init_order()
{
    check_layer_switch(SwitchCase::Segments).await;
}

#[tokio::test]
async fn e2e_ll_hls_switch_skips_dependent_part_and_resumes_on_new_layer_keyframe() {
    check_layer_switch(SwitchCase::LiveParts).await;
}

#[tokio::test]
async fn e2e_ll_hls_ordered_keeps_old_layer_until_next_independent_part() {
    check_layer_switch(SwitchCase::OrderedParts).await;
}

#[tokio::test]
async fn missing_candidate_playlist_keeps_the_ordered_queue_and_current_init() {
    check_layer_switch(SwitchCase::MissingCandidate).await;
}

#[derive(Clone, Copy)]
enum SwitchCase {
    Segments,
    LiveParts,
    OrderedParts,
    MissingCandidate,
}

async fn check_layer_switch(case: SwitchCase) {
    use std::sync::{Arc, Mutex};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        sync::Notify,
    };

    let partial = matches!(case, SwitchCase::LiveParts | SwitchCase::OrderedParts);
    let ordered = !matches!(case, SwitchCase::LiveParts);
    let missing = matches!(case, SwitchCase::MissingCandidate);
    let (init_mp4, segments) =
        build_video_only_fmp4_segments(&[(5, 640, 30), (5, 640, 30), (5, 640, 30)]);
    let seg_0 = segments[0].clone();
    let dep = segments[1].clone();
    let seg_1 = segments[if partial { 2 } else { 1 }].clone();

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
            let s0 = seg_0.clone();
            let s1 = seg_1.clone();
            let dependent = dep.clone();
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

                    if path == "/master.m3u8" {
                        let body = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-STREAM-INF:BANDWIDTH=2000000\nlayers/high/index.m3u8\n#EXT-X-STREAM-INF:BANDWIDTH=500000\nlayers/low/index.m3u8\n";
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                    } else if missing && path == "/layers/high/index.m3u8" {
                        sock.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
                            .await
                            .unwrap();
                    } else if path == "/layers/low/index.m3u8" || path == "/layers/high/index.m3u8"
                    {
                        let body = if partial {
                            "#EXTM3U\n#EXT-X-VERSION:9\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:10\n#EXT-X-PART-INF:PART-TARGET=0.5\n#EXT-X-MAP:URI=\"init.mp4\"\n\
                             #EXT-X-PART:DURATION=0.5,URI=\"seg_0.m4s\",INDEPENDENT=YES\n\
                             #EXT-X-PART:DURATION=0.5,URI=\"dependent.m4s\"\n\
                             #EXT-X-PART:DURATION=0.5,URI=\"seg_1.m4s\",INDEPENDENT=YES\n#EXT-X-ENDLIST\n"
                        } else {
                            "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:1.0,\nseg_0.m4s\n#EXTINF:1.0,\nseg_1.m4s\n#EXT-X-ENDLIST\n"
                        };
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                    } else if path.ends_with("/init.mp4") {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\n\r\n",
                            init.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(&init).await;
                    } else if path == "/layers/low/seg_0.m4s" {
                        // Hold low seg_0 open while SelectLayer("high") is delivered!
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\n\r\n",
                            s0.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(&s0[..16]).await;
                        started.notify_one();
                        release.notified().await;
                        let _ = sock.write_all(&s0[16..]).await;
                    } else if path.ends_with("/dependent.m4s") {
                        assert!(ordered && path == "/layers/low/dependent.m4s");
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\n\r\n",
                            dependent.len()
                        );
                        sock.write_all(hdr.as_bytes()).await.unwrap();
                        sock.write_all(&dependent).await.unwrap();
                    } else if path.ends_with("/seg_0.m4s") {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\n\r\n",
                            s0.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(&s0).await;
                    } else if path.ends_with("/seg_1.m4s") {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\n\r\n",
                            s1.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(&s1).await;
                    }
                }
            });
        }
    });

    let url = Url::parse(&format!("http://{addr}/master.m3u8")).unwrap();
    let cfg = HlsClientConfig {
        preferred_layer: Some("low".into()),
        session: if !ordered {
            SessionOptions::default()
        } else {
            SessionOptions::ordered()
        },
        ..Default::default()
    };
    let (mut sink, mut rx) = frame_channel(64);
    let (ctrl_tx, mut ctrl_rx) = mpsc::channel(4);

    let pull_task = tokio::spawn(async move {
        let res = HlsClient::<NativeHttp1Backend>::new(cfg)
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
    // Give the in-flight segment reader a moment to dequeue SelectLayer before releasing low seg_0.
    tokio::time::sleep(Duration::from_millis(25)).await;
    release_low_seg.notify_one();

    let rep = tokio::time::timeout(Duration::from_secs(4), pull_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let mut video_frames = 0usize;
    while let Some(item) = rx.next().await {
        if matches!(item.frame, MediaFrame::Video { .. }) {
            if video_frames == 5 {
                assert!(item.frame.is_video_key_frame());
            }
            video_frames += 1;
        }
    }
    assert_eq!(video_frames, if partial && ordered { 15 } else { 10 });
    if partial {
        assert_eq!(rep.parts_fetched, if ordered { 3 } else { 2 });
        assert_eq!(rep.parts_skipped, u64::from(!ordered));
    } else {
        assert_eq!(rep.segments_fetched, 2);
    }

    let observed = request_log.lock().unwrap().clone();
    let mut expected = vec![
        "/master.m3u8",
        "/layers/low/index.m3u8",
        "/layers/low/init.mp4",
        "/layers/low/seg_0.m4s",
        "/layers/high/index.m3u8",
    ];
    if partial && ordered {
        expected.extend(["/layers/low/dependent.m4s", "/layers/high/index.m3u8"]);
    }
    if missing {
        expected.push("/layers/low/seg_1.m4s");
    } else {
        expected.extend(["/layers/high/init.mp4", "/layers/high/seg_1.m4s"]);
    }
    assert_eq!(observed, expected);
}

#[tokio::test]
async fn e2e_hls_shared_separate_audio_rendition_layer_switch_executes_audio_init_once_before_audio_segments()
 {
    use mp4_adapter::cmaf::{CmafEvent, CmafSegmenter, CmafSegmenterConfig};
    use std::sync::{Arc, Mutex};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        sync::Notify,
    };

    let (video_init, video_segs) = build_video_only_fmp4_segments(&[
        (30, 640, 30),
        (30, 640, 30),
        (30, 640, 30),
        (30, 640, 30),
    ]);

    // Build a standalone Opus audio-only CMAF init + 4 audio segments (50 frames each = 200 audio frames).
    let (audio_init, audio_segs) = {
        let mut seg = CmafSegmenter::new(CmafSegmenterConfig {
            expect_video: false,
            expect_audio: true,
            target_segment_duration_ns: 1_000_000_000,
            part_target_duration_ns: 250_000_000,
            max_segment_duration_ns: 2_000_000_000,
            ..Default::default()
        })
        .unwrap();
        let acfg = AudioConfig::Opus(OpusConfig::default());
        let afmt = acfg.audio_format().unwrap();
        let mut evs = seg
            .push_frame(&MediaFrame::AudioConfig {
                timestamp_nano: 0,
                audio_format: afmt,
                config: Box::new(acfg),
            })
            .unwrap();
        for idx in 0..200u64 {
            evs.extend(
                seg.push_frame(&MediaFrame::Audio {
                    frame_info: AudioFrameInfo::new(
                        AudioCodecCommon::OPUS,
                        FrameType::KeyFrame,
                        SampleRate::Hz48000,
                        SampleFormat::S16,
                        ChannelLayout::Stereo,
                        idx * 20_000_000,
                    ),
                    payload: Bytes::from_static(&[0xF8, 0xFF, 0xFE, 0x01]),
                })
                .unwrap(),
            );
        }
        evs.extend(seg.finish().unwrap());
        let mut init = Bytes::new();
        let mut segs = Vec::new();
        for ev in evs {
            match ev {
                CmafEvent::Init(i) => init = i.bytes,
                CmafEvent::Segment(s) => segs.push(s.bytes),
                CmafEvent::Part(_) => {}
            }
        }
        assert_eq!(segs.len(), 4);
        (init, segs)
    };

    // Pause during `low/s3.m4s` (right before `audio/init.mp4` would be popped from the action queue!)
    // and inject `ClientControl::SelectLayer("high")`.
    let low_s3_started = Arc::new(Notify::new());
    let release_low_s3 = Arc::new(Notify::new());
    let request_log: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let started_srv = low_s3_started.clone();
    let release_srv = release_low_s3.clone();
    let log_srv = request_log.clone();

    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let v_init = video_init.clone();
            let v_segs = video_segs.clone();
            let a_init = audio_init.clone();
            let a_segs = audio_segs.clone();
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

                    if path == "/master.m3u8" {
                        let body = "#EXTM3U\n#EXT-X-VERSION:7\n\
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"main\",DEFAULT=YES,AUTOSELECT=YES,URI=\"audio/index.m3u8\"\n\
#EXT-X-STREAM-INF:BANDWIDTH=2000000,AUDIO=\"aud\"\nlayers/high/index.m3u8\n\
#EXT-X-STREAM-INF:BANDWIDTH=500000,AUDIO=\"aud\"\nlayers/low/index.m3u8\n";
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                    } else if matches!(
                        path.as_str(),
                        "/layers/low/index.m3u8" | "/layers/high/index.m3u8" | "/audio/index.m3u8"
                    ) {
                        let body = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:1.0,\ns0.m4s\n#EXTINF:1.0,\ns1.m4s\n#EXTINF:1.0,\ns2.m4s\n#EXTINF:1.0,\ns3.m4s\n#EXT-X-ENDLIST\n";
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\n\r\n{body}",
                            body.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                    } else if path == "/layers/low/init.mp4" || path == "/layers/high/init.mp4" {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\n\r\n",
                            v_init.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(&v_init).await;
                    } else if path == "/audio/init.mp4" {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: audio/mp4\r\nContent-Length: {}\r\n\r\n",
                            a_init.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(&a_init).await;
                    } else if path == "/layers/low/s3.m4s" {
                        let b = &v_segs[3];
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\n\r\n",
                            b.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(&b[..16]).await;
                        started.notify_one();
                        release.notified().await;
                        let _ = sock.write_all(&b[16..]).await;
                    } else if let Some(idx_str) = path
                        .strip_prefix("/layers/low/s")
                        .or_else(|| path.strip_prefix("/layers/high/s"))
                        .and_then(|s| s.strip_suffix(".m4s"))
                        && let Ok(idx) = idx_str.parse::<usize>()
                        && idx < 4
                    {
                        let b = &v_segs[idx];
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\n\r\n",
                            b.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(b).await;
                    } else if let Some(idx_str) = path
                        .strip_prefix("/audio/s")
                        .and_then(|s| s.strip_suffix(".m4s"))
                        && let Ok(idx) = idx_str.parse::<usize>()
                        && idx < 4
                    {
                        let b = &a_segs[idx];
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: audio/mp4\r\nContent-Length: {}\r\n\r\n",
                            b.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(b).await;
                    }
                }
            });
        }
    });

    let url = Url::parse(&format!("http://{addr}/master.m3u8")).unwrap();
    let cfg = HlsClientConfig {
        preferred_layer: Some("low".into()),
        session: SessionOptions::ordered(),
        ..Default::default()
    };
    let (mut sink, mut rx) = frame_channel(256);
    let consumer = tokio::spawn(async move {
        let mut video = 0usize;
        let mut audio = 0usize;
        while let Some(item) = rx.next().await {
            match item.frame {
                MediaFrame::Video { .. } => video += 1,
                MediaFrame::Audio { .. } => audio += 1,
                _ => {}
            }
        }
        (video, audio)
    });

    let (ctrl_tx, mut ctrl_rx) = mpsc::channel(4);
    let pull_task = tokio::spawn(async move {
        let res = HlsClient::<NativeHttp1Backend>::new(cfg)
            .pull(&url, &mut sink, Some(&mut ctrl_rx))
            .await;
        drop(sink);
        res
    });

    low_s3_started.notified().await;
    ctrl_tx
        .send(ClientControl::SelectLayer("high".into()))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(25)).await;
    release_low_s3.notify_one();

    let rep = tokio::time::timeout(Duration::from_secs(5), pull_task)
        .await
        .unwrap()
        .unwrap()
        .expect("layer switch with shared separate audio rendition must not drop audio/init.mp4");
    let (video_frames, audio_frames) = consumer.await.unwrap();
    assert_eq!(video_frames, 120);
    assert_eq!(audio_frames, 200);
    assert_eq!(rep.segments_fetched, 8);

    let observed = request_log.lock().unwrap().clone();
    let audio_init_positions: Vec<usize> = observed
        .iter()
        .enumerate()
        .filter_map(|(i, p)| (p == "/audio/init.mp4").then_some(i))
        .collect();
    let first_audio_seg_pos = observed
        .iter()
        .position(|p| p == "/audio/s0.m4s")
        .expect("expected /audio/s0.m4s request");
    assert_eq!(
        audio_init_positions.len(),
        1,
        "expected /audio/init.mp4 to execute exactly once, observed: {observed:?}"
    );
    assert!(
        audio_init_positions[0] < first_audio_seg_pos,
        "/audio/init.mp4 must execute before /audio/s0.m4s, observed: {observed:?}"
    );
}

#[tokio::test]
async fn e2e_hls_shared_audio_rendition_preserves_404_retry_across_layer_switch() {
    use codec_common::{
        FrameType,
        audio::{
            AudioCodecCommon, AudioConfig, AudioFrameInfo, ChannelLayout, OpusConfig, SampleFormat,
            SampleRate,
        },
    };
    use hls_client::errors::HlsClientError;
    use mp4_adapter::cmaf::{CmafEvent, CmafSegmenter, CmafSegmenterConfig};
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        sync::Notify,
    };

    let (video_init, video_segs) = build_video_only_fmp4_segments(&[
        (30, 640, 30),
        (30, 640, 30),
        (30, 640, 30),
        (30, 640, 30),
    ]);
    let (audio_init, audio_segs) = {
        let mut seg = CmafSegmenter::new(CmafSegmenterConfig {
            expect_video: false,
            expect_audio: true,
            target_segment_duration_ns: 1_000_000_000,
            part_target_duration_ns: 250_000_000,
            max_segment_duration_ns: 2_000_000_000,
            ..Default::default()
        })
        .unwrap();
        let acfg = AudioConfig::Opus(OpusConfig::default());
        let afmt = acfg.audio_format().unwrap();
        let mut evs = seg
            .push_frame(&MediaFrame::AudioConfig {
                timestamp_nano: 0,
                audio_format: afmt,
                config: Box::new(acfg),
            })
            .unwrap();
        for idx in 0..200u64 {
            evs.extend(
                seg.push_frame(&MediaFrame::Audio {
                    frame_info: AudioFrameInfo::new(
                        AudioCodecCommon::OPUS,
                        FrameType::KeyFrame,
                        SampleRate::Hz48000,
                        SampleFormat::S16,
                        ChannelLayout::Stereo,
                        idx * 20_000_000,
                    ),
                    payload: Bytes::from_static(&[0xF8, 0xFF, 0xFE, 0x01]),
                })
                .unwrap(),
            );
        }
        evs.extend(seg.finish().unwrap());
        let mut init = Bytes::new();
        let mut segs = Vec::new();
        for ev in evs {
            match ev {
                CmafEvent::Init(i) => init = i.bytes,
                CmafEvent::Segment(s) => segs.push(s.bytes),
                CmafEvent::Part(_) => {}
            }
        }
        assert_eq!(segs.len(), 4);
        (init, segs)
    };

    async fn run_case(
        video_init: Bytes,
        video_segs: Vec<Bytes>,
        audio_init: Bytes,
        audio_segs: Vec<Bytes>,
        session: SessionOptions,
        fail_attempts_on_a_s1: usize,
    ) -> Result<(usize, usize, usize), HlsClientError> {
        let a_s1_hits = Arc::new(AtomicUsize::new(0));
        let a_s1_first_started = Arc::new(Notify::new());

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let hits_srv = a_s1_hits.clone();
        let started_srv = a_s1_first_started.clone();

        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let v_init = video_init.clone();
                let v_segs = video_segs.clone();
                let a_init = audio_init.clone();
                let a_segs = audio_segs.clone();
                let hits = hits_srv.clone();
                let started = started_srv.clone();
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

                        if path == "/master.m3u8" {
                            let body = "#EXTM3U\n#EXT-X-VERSION:7\n\
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"aud\",NAME=\"main\",DEFAULT=YES,AUTOSELECT=YES,URI=\"audio/index.m3u8\"\n\
#EXT-X-STREAM-INF:BANDWIDTH=2000000,AUDIO=\"aud\"\nlayers/high/index.m3u8\n\
#EXT-X-STREAM-INF:BANDWIDTH=500000,AUDIO=\"aud\"\nlayers/low/index.m3u8\n";
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = sock.write_all(hdr.as_bytes()).await;
                        } else if matches!(
                            path.as_str(),
                            "/layers/low/index.m3u8"
                                | "/layers/high/index.m3u8"
                                | "/audio/index.m3u8"
                        ) {
                            let body = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:1.0,\ns0.m4s\n#EXTINF:1.0,\ns1.m4s\n#EXTINF:1.0,\ns2.m4s\n#EXTINF:1.0,\ns3.m4s\n#EXT-X-ENDLIST\n";
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = sock.write_all(hdr.as_bytes()).await;
                        } else if path == "/layers/low/init.mp4" || path == "/layers/high/init.mp4"
                        {
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\n\r\n",
                                v_init.len()
                            );
                            let _ = sock.write_all(hdr.as_bytes()).await;
                            let _ = sock.write_all(&v_init).await;
                        } else if path == "/audio/init.mp4" {
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: audio/mp4\r\nContent-Length: {}\r\n\r\n",
                                a_init.len()
                            );
                            let _ = sock.write_all(hdr.as_bytes()).await;
                            let _ = sock.write_all(&a_init).await;
                        } else if path == "/audio/s1.m4s" {
                            let prev = hits.fetch_add(1, Ordering::SeqCst);
                            if prev == 0 {
                                started.notify_one();
                                tokio::time::sleep(Duration::from_millis(250)).await;
                            }
                            if prev < fail_attempts_on_a_s1 {
                                let _ = sock
                                    .write_all(
                                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n",
                                    )
                                    .await;
                            } else {
                                let b = &a_segs[1];
                                let hdr = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: audio/mp4\r\nContent-Length: {}\r\n\r\n",
                                    b.len()
                                );
                                let _ = sock.write_all(hdr.as_bytes()).await;
                                let _ = sock.write_all(b).await;
                            }
                        } else if let Some(idx_str) = path
                            .strip_prefix("/layers/low/s")
                            .or_else(|| path.strip_prefix("/layers/high/s"))
                            .and_then(|s| s.strip_suffix(".m4s"))
                            && let Ok(idx) = idx_str.parse::<usize>()
                            && idx < 4
                        {
                            let b = &v_segs[idx];
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\n\r\n",
                                b.len()
                            );
                            let _ = sock.write_all(hdr.as_bytes()).await;
                            let _ = sock.write_all(b).await;
                        } else if let Some(idx_str) = path
                            .strip_prefix("/audio/s")
                            .and_then(|s| s.strip_suffix(".m4s"))
                            && let Ok(idx) = idx_str.parse::<usize>()
                            && idx < 4
                        {
                            let b = &a_segs[idx];
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: audio/mp4\r\nContent-Length: {}\r\n\r\n",
                                b.len()
                            );
                            let _ = sock.write_all(hdr.as_bytes()).await;
                            let _ = sock.write_all(b).await;
                        }
                    }
                });
            }
        });

        let url = Url::parse(&format!("http://{addr}/master.m3u8")).unwrap();
        let cfg = HlsClientConfig {
            preferred_layer: Some("low".into()),
            session,
            ..Default::default()
        };
        let (mut sink, mut rx) = frame_channel(512);
        let consumer = tokio::spawn(async move {
            let mut video = 0usize;
            let mut audio = 0usize;
            while let Some(item) = rx.next().await {
                match item.frame {
                    MediaFrame::Video { .. } => video += 1,
                    MediaFrame::Audio { .. } => audio += 1,
                    _ => {}
                }
            }
            (video, audio)
        });

        let (ctrl_tx, mut ctrl_rx) = mpsc::channel(4);
        let pull_task = tokio::spawn(async move {
            let res = HlsClient::<NativeHttp1Backend>::new(cfg)
                .pull(&url, &mut sink, Some(&mut ctrl_rx))
                .await;
            drop(sink);
            res
        });

        // Switch `low -> high` while `/audio/s1.m4s` is mid-flight before returning its first 404!
        tokio::time::timeout(Duration::from_secs(3), a_s1_first_started.notified())
            .await
            .expect("timed out waiting for first /audio/s1.m4s request");
        tokio::time::sleep(Duration::from_millis(80)).await;
        ctrl_tx
            .send(ClientControl::SelectLayer("high".into()))
            .await
            .unwrap();

        let res = tokio::time::timeout(Duration::from_secs(5), pull_task)
            .await
            .unwrap()
            .unwrap()?;
        let (video, audio) = consumer.await.unwrap();
        let _ = res;
        Ok((video, audio, a_s1_hits.load(Ordering::SeqCst)))
    }

    // 1. Ordered + transient first 404 on shared audio during layer switch: retries A/s1 and delivers full 120v + 200a!
    let (ord_v, ord_a, ord_hits) = run_case(
        video_init.clone(),
        video_segs.clone(),
        audio_init.clone(),
        audio_segs.clone(),
        SessionOptions::ordered(),
        1,
    )
    .await
    .expect("Ordered must retry shared audio 404 across layer switch");
    assert_eq!(ord_v, 120);
    assert_eq!(ord_a, 200);
    assert!(
        ord_hits >= 2,
        "expected retry of /audio/s1.m4s, got {ord_hits} hits"
    );

    // 2. Live + transient first 404 on shared audio during layer switch: retries A/s1 and delivers full 120v + 200a!
    let (live_v, live_a, live_hits) = run_case(
        video_init.clone(),
        video_segs.clone(),
        audio_init.clone(),
        audio_segs.clone(),
        SessionOptions::default(),
        1,
    )
    .await
    .expect("Live must retry shared audio 404 across layer switch");
    assert_eq!(live_v, 120);
    assert_eq!(live_a, 200);
    assert!(
        live_hits >= 2,
        "expected retry of /audio/s1.m4s, got {live_hits} hits"
    );

    // 3. Ordered + persistent 404 on shared audio during layer switch: MUST fail with MissingSegment(1), never exit 0!
    let persistent_err = run_case(
        video_init,
        video_segs,
        audio_init,
        audio_segs,
        SessionOptions::ordered(),
        usize::MAX,
    )
    .await
    .expect_err("Ordered must never exit 0 when shared audio has unresolved missing segment");
    assert!(
        matches!(persistent_err, HlsClientError::MissingSegment { msn: 1 }),
        "expected MissingSegment {{ msn: 1 }}, got {persistent_err:?}"
    );
}

#[tokio::test]
async fn e2e_hls_select_layer_during_inflight_probe_aborts_or_discards_stale_probe() {
    use std::sync::{Arc, Mutex};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        sync::Notify,
    };

    let (init_mp4, segments) = build_video_only_fmp4_segments(&[(5, 640, 30), (5, 640, 30)]);

    // Test both:
    // - `hang_probe = true`: `/layers/mid/index.m3u8` stalls indefinitely until aborted by `LayerSwitchInterrupted`
    // - `hang_probe = false`: server queues `SelectLayer(next_target)` right as it sends 200 OK for `/layers/mid/index.m3u8`
    for hang_probe in [true, false] {
        for next_target in ["low", "high"] {
            let init_c = init_mp4.clone();
            let s0_c = segments[0].clone();
            let s1_c = segments[1].clone();

            let low_s0_started = Arc::new(Notify::new());
            let release_low_s0 = Arc::new(Notify::new());
            let mid_probe_started = Arc::new(Notify::new());
            let request_log: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

            let (ctrl_tx, mut ctrl_rx) = mpsc::channel(8);
            let ctrl_srv = ctrl_tx.clone();
            let target_str = next_target.to_owned();

            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let addr = listener.local_addr().unwrap();
            let started_srv = low_s0_started.clone();
            let release_srv = release_low_s0.clone();
            let mid_started_srv = mid_probe_started.clone();
            let log_srv = request_log.clone();

            tokio::spawn(async move {
                while let Ok((mut sock, _)) = listener.accept().await {
                    let init = init_c.clone();
                    let s0 = s0_c.clone();
                    let s1 = s1_c.clone();
                    let started = started_srv.clone();
                    let release = release_srv.clone();
                    let mid_started = mid_started_srv.clone();
                    let log = log_srv.clone();
                    let ctrl = ctrl_srv.clone();
                    let tgt = target_str.clone();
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

                            if path == "/master.m3u8" {
                                let body = "#EXTM3U\n#EXT-X-VERSION:7\n\
#EXT-X-STREAM-INF:BANDWIDTH=3000000\nlayers/high/index.m3u8\n\
#EXT-X-STREAM-INF:BANDWIDTH=1500000\nlayers/mid/index.m3u8\n\
#EXT-X-STREAM-INF:BANDWIDTH=500000\nlayers/low/index.m3u8\n";
                                let hdr = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\n\r\n{body}",
                                    body.len()
                                );
                                let _ = sock.write_all(hdr.as_bytes()).await;
                            } else if path == "/layers/mid/index.m3u8" {
                                if hang_probe {
                                    mid_started.notify_one();
                                    tokio::time::sleep(Duration::from_secs(30)).await;
                                    return;
                                }
                                // Queue overriding SelectLayer right as the probe HTTP response is sent!
                                let _ = ctrl.send(ClientControl::SelectLayer(tgt.clone())).await;
                                let body = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:1.0,\nseg_0.m4s\n#EXTINF:1.0,\nseg_1.m4s\n#EXT-X-ENDLIST\n";
                                let hdr = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\n\r\n{body}",
                                    body.len()
                                );
                                let _ = sock.write_all(hdr.as_bytes()).await;
                            } else if path == "/layers/low/index.m3u8"
                                || path == "/layers/high/index.m3u8"
                            {
                                let body = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:1.0,\nseg_0.m4s\n#EXTINF:1.0,\nseg_1.m4s\n#EXT-X-ENDLIST\n";
                                let hdr = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\n\r\n{body}",
                                    body.len()
                                );
                                let _ = sock.write_all(hdr.as_bytes()).await;
                            } else if path.ends_with("/init.mp4") {
                                let hdr = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\n\r\n",
                                    init.len()
                                );
                                let _ = sock.write_all(hdr.as_bytes()).await;
                                let _ = sock.write_all(&init).await;
                            } else if path == "/layers/low/seg_0.m4s" {
                                let hdr = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\n\r\n",
                                    s0.len()
                                );
                                let _ = sock.write_all(hdr.as_bytes()).await;
                                let _ = sock.write_all(&s0[..16]).await;
                                started.notify_one();
                                release.notified().await;
                                let _ = sock.write_all(&s0[16..]).await;
                            } else if path.ends_with("/seg_1.m4s") {
                                let hdr = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\n\r\n",
                                    s1.len()
                                );
                                let _ = sock.write_all(hdr.as_bytes()).await;
                                let _ = sock.write_all(&s1).await;
                            }
                        }
                    });
                }
            });

            let url = Url::parse(&format!("http://{addr}/master.m3u8")).unwrap();
            let cfg = HlsClientConfig {
                preferred_layer: Some("low".into()),
                session: SessionOptions::ordered(),
                ..Default::default()
            };
            let (mut sink, mut rx) = frame_channel(64);
            let pull_task = tokio::spawn(async move {
                let res = HlsClient::<NativeHttp1Backend>::new(cfg)
                    .pull(&url, &mut sink, Some(&mut ctrl_rx))
                    .await;
                drop(sink);
                res
            });

            low_s0_started.notified().await;
            ctrl_tx
                .send(ClientControl::SelectLayer("mid".into()))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
            release_low_s0.notify_one();

            if hang_probe {
                mid_probe_started.notified().await;
                ctrl_tx
                    .send(ClientControl::SelectLayer(next_target.into()))
                    .await
                    .unwrap();
            }

            let rep = tokio::time::timeout(Duration::from_secs(3), pull_task)
                .await
                .expect(
                    "stale/hanging probe must abort immediately without waiting 15s idle timeout",
                )
                .unwrap()
                .unwrap();

            let expected_final = format!("/layers/{next_target}/index.m3u8");
            assert_eq!(rep.final_url.path(), expected_final);

            let mut video = 0usize;
            while let Some(item) = rx.next().await {
                if matches!(item.frame, MediaFrame::Video { .. }) {
                    video += 1;
                }
            }
            assert_eq!(video, 10);

            let observed = request_log.lock().unwrap().clone();
            assert!(
                !observed
                    .iter()
                    .any(|p| p == "/layers/mid/init.mp4" || p == "/layers/mid/seg_1.m4s"),
                "cancelled/superseded `mid` probe must never commit or fetch mid media, observed: {observed:?}"
            );
        }
    }
}
