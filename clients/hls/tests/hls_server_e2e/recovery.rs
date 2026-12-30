use super::*;

#[tokio::test(start_paused = true)]
async fn cold_live_reload_uses_request_start_and_only_low_latency_consumes_parts() {
    use std::sync::{Arc, Mutex};

    use client_utils::{errors::ClientUtilsResult, tap::NoopTap};
    use httpfmp4_client::segmented::{
        ResourceBody, ResourceRequest, ResourceResponse, SegmentSource,
    };
    use tokio::time::Instant;

    struct Body(Option<Bytes>);
    impl ResourceBody for Body {
        async fn next_chunk(&mut self) -> ClientUtilsResult<Option<Bytes>> {
            Ok(self.0.take())
        }
    }
    struct ColdSource {
        init: Bytes,
        segment: Bytes,
        requests: Arc<Mutex<Vec<Instant>>>,
    }
    impl SegmentSource<NoopTap> for ColdSource {
        type Body = Body;
        async fn fetch(
            &self,
            req: ResourceRequest<'_>,
            _: Arc<Mutex<NoopTap>>,
        ) -> ClientUtilsResult<ResourceResponse<Body>> {
            let bytes = match req.url.path() {
                "/index.m3u8" => {
                    let index = {
                        let mut requests = self.requests.lock().unwrap();
                        requests.push(Instant::now());
                        requests.len()
                    };
                    tokio::time::advance(Duration::from_millis(500)).await;
                    let media = match index {
                        1 => "",
                        2 | 3 => "#EXT-X-PART:DURATION=0.2,URI=\"part.m4s\",INDEPENDENT=YES\n",
                        4 => "#EXTINF:0.2,\nfull.m4s\n",
                        5 => "#EXTINF:0.2,\nfull.m4s\n#EXT-X-ENDLIST\n",
                        _ => panic!("unexpected reload after ENDLIST"),
                    };
                    Bytes::from(format!(
                        "#EXTM3U\n#EXT-X-VERSION:9\n#EXT-X-TARGETDURATION:10\n#EXT-X-PART-INF:PART-TARGET=0.2\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-MAP:URI=\"init.mp4\"\n{media}"
                    ))
                }
                "/init.mp4" => self.init.clone(),
                "/part.m4s" | "/full.m4s" => {
                    tokio::time::advance(Duration::from_secs(2)).await;
                    self.segment.clone()
                }
                other => panic!("unexpected path {other}"),
            };
            Ok(ResourceResponse::Complete {
                final_url: req.url.clone(),
                body: Body(Some(bytes)),
            })
        }
    }

    for low_latency in [false, true] {
        let (init, mut segments) = build_video_only_fmp4_segments(&[(6, 640, 30)]);
        let requests = Arc::new(Mutex::new(Vec::new()));
        let source = ColdSource {
            init,
            segment: segments.pop().unwrap(),
            requests: requests.clone(),
        };
        let (mut sink, mut rx) = frame_channel(32);
        let url = Url::parse("https://example.org/index.m3u8").unwrap();
        let client = HlsClient::<NativeHttp1Backend>::new(HlsClientConfig {
            low_latency,
            session: SessionOptions::ordered(),
            ..Default::default()
        });
        let (tx, mut progress) = tokio::sync::oneshot::channel();
        let report = client
            .with_progress(tx)
            .pull_with_source(&url, source, &mut sink, None)
            .await
            .unwrap();
        drop(sink);
        let mut delivered = Vec::new();
        while let Some(frame) = rx.next().await {
            if matches!(frame.frame, MediaFrame::Video { .. }) {
                delivered.push(frame.frame.get_decode_timestamp_ns());
            }
        }
        assert_eq!(delivered.len(), 6);
        assert!(delivered.windows(2).all(|pair| pair[0] < pair[1]));
        let progress = progress.try_recv().unwrap();
        assert_eq!(progress.playlists_fetched, report.playlists_fetched);
        assert_eq!(progress.segments_fetched, report.segments_fetched);
        assert_eq!(progress.parts_fetched, report.parts_fetched);
        assert_eq!(progress.bytes_received, report.bytes_received);
        assert_eq!(progress.frames_emitted, report.frames_emitted);
        // Both URLs return the same six samples. LL-HLS demuxes the part
        // and then the full segment before the overlap filter runs.
        assert_eq!(
            progress.media_samples_received,
            if low_latency { 12 } else { 6 }
        );
        assert_eq!(progress.first_playlist, Some(Duration::from_millis(500)));
        let request = progress.first_media_request.unwrap();
        assert!(request > progress.first_playlist.unwrap());
        assert_eq!(
            progress.first_media_complete.unwrap() - request,
            Duration::from_secs(2)
        );
        let requests = requests.lock().unwrap();
        assert_eq!(requests.len(), 5);
        if low_latency {
            assert_eq!((report.parts_fetched, report.segments_fetched), (1, 1));
            assert!(requests[2] - requests[1] < Duration::from_secs(10));
        } else {
            assert_eq!((report.parts_fetched, report.segments_fetched), (0, 1));
            for (pair, interval) in requests.windows(2).zip([10, 10, 5, 10]) {
                let elapsed = pair[1] - pair[0];
                let expected = Duration::from_secs(interval);
                assert!(
                    elapsed >= expected && elapsed <= expected + Duration::from_millis(1),
                    "{elapsed:?}"
                );
            }
        }
    }
}

#[tokio::test]
async fn promoted_segment_delivers_only_the_unseen_tail() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (init, parts) = build_video_only_fmp4_segments(&[(3, 640, 30), (4, 640, 30), (2, 640, 30)]);
    let full = [parts[0].as_ref(), parts[1].as_ref()].concat();
    for session in [SessionOptions::ordered(), SessionOptions::default()] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let url = Url::parse(&format!("http://{addr}/index.m3u8")).unwrap();
        let server = async {
            let mut reload = false;
            loop {
                let (mut sock, _) = listener.accept().await.unwrap();
                let mut request = [0; 4096];
                let mut len = 0;
                while !request[..len].ends_with(b"\r\n\r\n") {
                    let count = sock.read(&mut request[len..]).await.unwrap();
                    assert!(count > 0);
                    len += count;
                }
                let target = std::str::from_utf8(&request[..len])
                    .unwrap()
                    .split_whitespace()
                    .nth(1)
                    .unwrap();
                let body: &[u8]=match target {
                    "/index.m3u8" if !reload => {
                        reload=true;
                        b"#EXTM3U\n#EXT-X-VERSION:9\n#EXT-X-TARGETDURATION:1\n#EXT-X-PART-INF:PART-TARGET=0.1\n#EXT-X-MEDIA-SEQUENCE:10\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXT-X-PART:DURATION=0.1,URI=\"part.m4s\",INDEPENDENT=YES\n"
                    }
                    "/index.m3u8" => b"#EXTM3U\n#EXT-X-VERSION:9\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:10\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:0.233,\nfull.m4s\n#EXTINF:0.067,\nnext.m4s\n#EXT-X-ENDLIST\n",
                    "/init.mp4"=> &init,
                    "/part.m4s"=> &parts[0],
                    "/full.m4s"=> &full,
                    "/next.m4s"=> &parts[2],
                    _=>panic!("unexpected request {target}"),
                };
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                sock.write_all(head.as_bytes()).await.unwrap();
                sock.write_all(body).await.unwrap();
                if target == "/next.m4s" {
                    break;
                }
            }
        };
        let pull = async {
            let (mut sink, mut rx) = frame_channel(32);
            let client = HlsClient::<NativeHttp1Backend>::new(HlsClientConfig {
                session,
                ..Default::default()
            });
            let report = client.pull_into_sink(&url, &mut sink).await.unwrap();
            drop(sink);
            assert_eq!((report.parts_fetched, report.segments_fetched), (1, 2));
            let mut times = Vec::new();
            while let Some(item) = rx.next().await {
                if matches!(item.frame, MediaFrame::Video { .. }) {
                    times.push(item.frame.get_decode_timestamp_ns());
                }
            }
            assert_eq!(times.len(), 9, "{times:?}");
            assert!(times.windows(2).all(|pair| pair[0] < pair[1]), "{times:?}");
        };
        tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(server, pull);
        })
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn e2e_hls_endlist_missing_middle_segment_and_missing_part_ordered_vs_live() {
    use hls_client::errors::HlsClientError;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // 4 x 1s 30fps segments (30 video frames each = 120 frames total); seg_1 persistently returns 404!
    let (init_mp4, segments) = build_video_only_fmp4_segments(&[
        (30, 640, 30),
        (30, 640, 30),
        (30, 640, 30),
        (30, 640, 30),
    ]);
    assert_eq!(segments.len(), 4);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let init = init_mp4.clone();
            let segs = segments.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                while let Ok(n) = sock.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let target = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("");
                    let (ctype, body): (&str, &[u8]) = if target.starts_with("/vod.m3u8") {
                        (
                            "application/vnd.apple.mpegurl",
                            b"#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:1.0,\nseg_0.m4s\n#EXTINF:1.0,\nseg_1.m4s\n#EXTINF:1.0,\nseg_2.m4s\n#EXTINF:1.0,\nseg_3.m4s\n#EXT-X-ENDLIST\n",
                        )
                    } else if target.starts_with("/gap.m3u8") {
                        (
                            "application/vnd.apple.mpegurl",
                            b"#EXTM3U\n#EXT-X-VERSION:9\n#EXT-X-TARGETDURATION:2\n#EXT-X-PART-INF:PART-TARGET=1\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXT-X-PART:DURATION=1,URI=\"p0.m4s\",INDEPENDENT=YES\n#EXT-X-PART:DURATION=1,URI=\"p1_missing.m4s\",GAP=YES\n#EXTINF:2,\nfull_unused.m4s\n#EXT-X-ENDLIST\n",
                        )
                    } else if target.starts_with("/parts.m3u8") {
                        (
                            "application/vnd.apple.mpegurl",
                            b"#EXTM3U\n#EXT-X-VERSION:9\n#EXT-X-TARGETDURATION:4\n#EXT-X-PART-INF:PART-TARGET=1.0\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXT-X-PART:DURATION=1.0,URI=\"p0.m4s\",INDEPENDENT=YES\n#EXT-X-PART:DURATION=1.0,URI=\"p1_missing.m4s\"\n#EXT-X-PART:DURATION=1.0,URI=\"p2.m4s\",INDEPENDENT=YES\n#EXT-X-PART:DURATION=1.0,URI=\"p3.m4s\"\n#EXTINF:4.0,\nfull_unused.m4s\n#EXT-X-ENDLIST\n",
                        )
                    } else if target.starts_with("/init.mp4") {
                        ("video/mp4", &init)
                    } else if target.starts_with("/seg_0.m4s") || target.starts_with("/p0.m4s") {
                        ("video/mp4", &segs[0])
                    } else if target.starts_with("/seg_2.m4s") || target.starts_with("/p2.m4s") {
                        ("video/mp4", &segs[2])
                    } else if target.starts_with("/seg_3.m4s") || target.starts_with("/p3.m4s") {
                        ("video/mp4", &segs[3])
                    } else {
                        // seg_1.m4s and p1_missing.m4s persistently return 404!
                        let _ = sock
                            .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
                            .await;
                        continue;
                    };
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(hdr.as_bytes()).await;
                    let _ = sock.write_all(body).await;
                }
            });
        }
    });

    // 1. VOD missing segment #2 under Ordered: delivers segment #1 (30 frames) and fails with MissingSegment!
    let vod_url = Url::parse(&format!("http://{addr}/vod.m3u8")).unwrap();
    {
        let (mut sink, mut rx) = frame_channel(64);
        let cfg = HlsClientConfig {
            session: SessionOptions::ordered(),
            ..Default::default()
        };
        let err = HlsClient::<NativeHttp1Backend>::new(cfg)
            .pull_into_sink(&vod_url, &mut sink)
            .await
            .unwrap_err();
        drop(sink);
        assert!(
            matches!(err, HlsClientError::MissingSegment { msn: 1 }),
            "expected MissingSegment(1), got {err:?}"
        );
        let mut video_count = 0usize;
        while let Some(item) = rx.next().await {
            if matches!(item.frame, MediaFrame::Video { .. }) {
                video_count += 1;
            }
        }
        assert_eq!(video_count, 30);
    }

    // 2. VOD missing segment #2 under Live: skips segment #2 and delivers segments #1, #3, and #4 (90 frames)!
    {
        let (mut sink, mut rx) = frame_channel(128);
        let consumer = tokio::spawn(async move {
            let mut video_count = 0usize;
            while let Some(item) = rx.next().await {
                if matches!(item.frame, MediaFrame::Video { .. }) {
                    video_count += 1;
                }
            }
            video_count
        });
        let rep = HlsClient::<NativeHttp1Backend>::default()
            .pull_into_sink(&vod_url, &mut sink)
            .await
            .unwrap();
        drop(sink);
        assert_eq!(rep.segments_fetched, 3);
        assert_eq!(rep.segments_skipped, 1);
        assert_eq!(consumer.await.unwrap(), 90);
    }

    // Ordered delivers the valid prefix before either a declared gap or a persistent 404.
    let parts_url = Url::parse(&format!("http://{addr}/parts.m3u8")).unwrap();
    for ordered_url in [parts_url.clone(), parts_url.join("gap.m3u8").unwrap()] {
        let (mut sink, mut rx) = frame_channel(64);
        let cfg = HlsClientConfig {
            session: SessionOptions::ordered(),
            ..Default::default()
        };
        let err = HlsClient::<NativeHttp1Backend>::new(cfg)
            .pull_into_sink(&ordered_url, &mut sink)
            .await
            .unwrap_err();
        drop(sink);
        assert!(
            matches!(err, HlsClientError::MissingPart { msn: 0, part: 1 }),
            "expected MissingPart(0, 1), got {err:?}"
        );
        let mut video_count = 0usize;
        while let Some(item) = rx.next().await {
            if matches!(item.frame, MediaFrame::Video { .. }) {
                video_count += 1;
            }
        }
        assert_eq!(video_count, 30);
    }
    {
        let (mut sink, mut rx) = frame_channel(128);
        let consumer = tokio::spawn(async move {
            let mut video_count = 0usize;
            while let Some(item) = rx.next().await {
                if matches!(item.frame, MediaFrame::Video { .. }) {
                    video_count += 1;
                }
            }
            video_count
        });
        let rep = HlsClient::<NativeHttp1Backend>::default()
            .pull_into_sink(&parts_url, &mut sink)
            .await
            .unwrap();
        drop(sink);
        assert_eq!(rep.parts_fetched, 3);
        assert_eq!(rep.parts_skipped, 1);
        assert_eq!(consumer.await.unwrap(), 90);
    }
}

#[tokio::test]
async fn e2e_hls_empty_200_and_window_evicted_404_error_in_ordered_and_recover_in_live() {
    use hls_client::errors::HlsClientError;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (init_mp4, segments) = build_video_only_fmp4_segments(&[
        (30, 640, 30),
        (30, 640, 30),
        (30, 640, 30),
        (30, 640, 30),
    ]);

    // Case 1: 4 x 30-frame VOD playlist where segment #1 (`seg_1.m4s`) returns HTTP 200 + empty body.
    {
        let init_c = init_mp4.clone();
        let segs_c = segments.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let init = init_c.clone();
                let segs = segs_c.clone();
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
                            .unwrap_or("");
                        if path == "/index.m3u8" {
                            let body = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:1.0,\nseg_0.m4s\n#EXTINF:1.0,\nseg_1.m4s\n#EXTINF:1.0,\nseg_2.m4s\n#EXTINF:1.0,\nseg_3.m4s\n#EXT-X-ENDLIST\n";
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = sock.write_all(hdr.as_bytes()).await;
                        } else if path == "/init.mp4" {
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\n\r\n",
                                init.len()
                            );
                            let _ = sock.write_all(hdr.as_bytes()).await;
                            let _ = sock.write_all(&init).await;
                        } else if path == "/seg_1.m4s" {
                            let _ = sock
                                .write_all(
                                    b"HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: 0\r\n\r\n",
                                )
                                .await;
                        } else if let Some(idx_str) = path
                            .strip_prefix("/seg_")
                            .and_then(|s| s.strip_suffix(".m4s"))
                            && let Ok(idx) = idx_str.parse::<usize>()
                            && idx < 4
                        {
                            let b = &segs[idx];
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\n\r\n",
                                b.len()
                            );
                            let _ = sock.write_all(hdr.as_bytes()).await;
                            let _ = sock.write_all(b).await;
                        }
                    }
                });
            }
        });

        let url = Url::parse(&format!("http://{addr}/index.m3u8")).unwrap();

        // Ordered: delivers 30-frame prefix (seg_0) and errors with MissingSegment { msn: 1 }.
        let (mut sink_ord, mut rx_ord) = frame_channel(128);
        let cons_ord = tokio::spawn(async move {
            let mut n = 0usize;
            while let Some(it) = rx_ord.next().await {
                if matches!(it.frame, MediaFrame::Video { .. }) {
                    n += 1;
                }
            }
            n
        });
        let err = HlsClient::<NativeHttp1Backend>::new(HlsClientConfig {
            session: SessionOptions::ordered(),
            ..Default::default()
        })
        .pull_into_sink(&url, &mut sink_ord)
        .await
        .unwrap_err();
        drop(sink_ord);
        assert!(
            matches!(err, HlsClientError::MissingSegment { msn: 1 }),
            "Ordered must reject empty 200 seg_1, got {err:?}"
        );
        assert_eq!(cons_ord.await.unwrap(), 30);

        // Live: skips empty seg_1 (`segments_skipped == 1`) and delivers 90 frames!
        let (mut sink_live, mut rx_live) = frame_channel(128);
        let cons_live = tokio::spawn(async move {
            let mut n = 0usize;
            while let Some(it) = rx_live.next().await {
                if matches!(it.frame, MediaFrame::Video { .. }) {
                    n += 1;
                }
            }
            n
        });
        let rep = HlsClient::<NativeHttp1Backend>::new(HlsClientConfig::default())
            .pull_into_sink(&url, &mut sink_live)
            .await
            .unwrap();
        drop(sink_live);
        assert_eq!(rep.segments_fetched, 3);
        assert_eq!(rep.segments_skipped, 1);
        assert_eq!(cons_live.await.unwrap(), 90);
    }

    // Case 2: Initial playlist has MSN 0, 1; seg_1 returns 404; reloaded playlist starts at MSN 2
    //         (`2, 3 + ENDLIST`) so MSN 1 slid out of the window after only 1 failed attempt!
    for ordered in [true, false] {
        let playlist_fetches = Arc::new(AtomicUsize::new(0));
        let pf_srv = playlist_fetches.clone();
        let init_c = init_mp4.clone();
        let segs_c = segments.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let init = init_c.clone();
                let segs = segs_c.clone();
                let pf = pf_srv.clone();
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
                            .unwrap_or("");
                        if path == "/index.m3u8" {
                            let call = pf.fetch_add(1, Ordering::SeqCst);
                            let body = if call == 0 {
                                "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:1.0,\nseg_0.m4s\n#EXTINF:1.0,\nseg_1.m4s\n"
                            } else {
                                "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:2\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:1.0,\nseg_2.m4s\n#EXTINF:1.0,\nseg_3.m4s\n#EXT-X-ENDLIST\n"
                            };
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\n\r\n{body}",
                                body.len()
                            );
                            let _ = sock.write_all(hdr.as_bytes()).await;
                        } else if path == "/init.mp4" {
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\n\r\n",
                                init.len()
                            );
                            let _ = sock.write_all(hdr.as_bytes()).await;
                            let _ = sock.write_all(&init).await;
                        } else if path == "/seg_1.m4s" {
                            let _ = sock
                                .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
                                .await;
                        } else if let Some(idx_str) = path
                            .strip_prefix("/seg_")
                            .and_then(|s| s.strip_suffix(".m4s"))
                            && let Ok(idx) = idx_str.parse::<usize>()
                            && idx < 4
                        {
                            let b = &segs[idx];
                            let hdr = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\n\r\n",
                                b.len()
                            );
                            let _ = sock.write_all(hdr.as_bytes()).await;
                            let _ = sock.write_all(b).await;
                        }
                    }
                });
            }
        });

        let url = Url::parse(&format!("http://{addr}/index.m3u8")).unwrap();
        let (mut sink, mut rx) = frame_channel(128);
        let cons = tokio::spawn(async move {
            let mut n = 0usize;
            while let Some(it) = rx.next().await {
                if matches!(it.frame, MediaFrame::Video { .. }) {
                    n += 1;
                }
            }
            n
        });
        let cfg = if ordered {
            HlsClientConfig {
                session: SessionOptions::ordered(),
                ..Default::default()
            }
        } else {
            HlsClientConfig::default()
        };
        let res = HlsClient::<NativeHttp1Backend>::new(cfg)
            .pull_into_sink(&url, &mut sink)
            .await;
        drop(sink);
        let delivered = cons.await.unwrap();
        if ordered {
            let err = res.unwrap_err();
            assert!(
                matches!(err, HlsClientError::MissingSegment { msn: 1 }),
                "Ordered must detect evicted 404 MSN 1 on reload, got {err:?}"
            );
            assert_eq!(delivered, 30);
        } else {
            let rep = res.unwrap();
            assert_eq!(rep.segments_fetched, 3);
            assert_eq!(rep.segments_skipped, 1);
            assert_eq!(delivered, 90);
        }
    }
}

#[tokio::test]
async fn e2e_hls_ext_x_gap_full_segment_never_fetches_gap_uri_in_ordered_or_live() {
    use hls_client::errors::HlsClientError;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (init_mp4, segments) =
        build_video_only_fmp4_segments(&[(30, 640, 30), (30, 640, 30), (30, 640, 30)]);
    let gap_hits = Arc::new(AtomicUsize::new(0));
    let gap_hits_srv = gap_hits.clone();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let init = init_mp4.clone();
            let segs = segments.clone();
            let gh = gap_hits_srv.clone();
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
                        .unwrap_or("");
                    let (ctype, body): (&str, &[u8]) = match path {
                        "/gap_seg.m3u8" => (
                            "application/vnd.apple.mpegurl",
                            b"#EXTM3U\n#EXT-X-VERSION:8\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:1.0,\nseg_0.m4s\n#EXT-X-GAP\n#EXTINF:1.0,\nseg_1_gap.m4s\n#EXTINF:1.0,\nseg_2.m4s\n#EXT-X-ENDLIST\n",
                        ),
                        "/init.mp4" => ("video/mp4", &init),
                        "/seg_0.m4s" => ("video/mp4", &segs[0]),
                        "/seg_2.m4s" => ("video/mp4", &segs[2]),
                        "/seg_1_gap.m4s" => {
                            gh.fetch_add(1, Ordering::SeqCst);
                            let _ = sock
                                .write_all(b"HTTP/1.1 500 Gap Fetched\r\nContent-Length: 0\r\n\r\n")
                                .await;
                            continue;
                        }
                        _ => {
                            let _ = sock
                                .write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n")
                                .await;
                            continue;
                        }
                    };
                    let hdr = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\n\r\n",
                        body.len()
                    );
                    let _ = sock.write_all(hdr.as_bytes()).await;
                    let _ = sock.write_all(body).await;
                }
            });
        }
    });

    let url = Url::parse(&format!("http://{addr}/gap_seg.m3u8")).unwrap();

    // 1. Ordered: flushes 30 frames from seg_0, fails with MissingSegment { msn: 1 }, zero HTTP GETs to seg_1_gap.m4s!
    {
        let (mut sink, mut rx) = frame_channel(64);
        let err = HlsClient::<NativeHttp1Backend>::new(HlsClientConfig {
            session: SessionOptions::ordered(),
            ..Default::default()
        })
        .pull_into_sink(&url, &mut sink)
        .await
        .unwrap_err();
        drop(sink);
        assert!(
            matches!(err, HlsClientError::MissingSegment { msn: 1 }),
            "expected MissingSegment(1), got {err:?}"
        );
        let mut video = 0usize;
        while let Some(item) = rx.next().await {
            if matches!(item.frame, MediaFrame::Video { .. }) {
                video += 1;
            }
        }
        assert_eq!(video, 30);
        assert_eq!(gap_hits.load(Ordering::SeqCst), 0);
    }

    // 2. Live: skips seg_1_gap without HTTP GET and delivers 60 frames (seg_0 + seg_2)!
    {
        let (mut sink, mut rx) = frame_channel(128);
        let rep = HlsClient::<NativeHttp1Backend>::default()
            .pull_into_sink(&url, &mut sink)
            .await
            .unwrap();
        drop(sink);
        let mut video = 0usize;
        while let Some(item) = rx.next().await {
            if matches!(item.frame, MediaFrame::Video { .. }) {
                video += 1;
            }
        }
        assert_eq!(rep.segments_fetched, 2);
        assert_eq!(rep.segments_skipped, 1);
        assert_eq!(video, 60);
        assert_eq!(gap_hits.load(Ordering::SeqCst), 0);
    }
}
