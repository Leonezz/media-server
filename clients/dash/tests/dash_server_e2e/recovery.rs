use super::*;

#[tokio::test]
async fn calendar_duration_stops_pull_at_the_failing_manifest_and_preserves_delivered_media() {
    use dash_client::errors::DashClientError;

    let (init, segments) = build_video_only_dash_segments(&[(5, 5)]);
    let mpd = r#"<MPD type="dynamic" profiles="live" minBufferTime="PT1S" minimumUpdatePeriod="PT0.2S"
      availabilityStartTime="1970-01-01T00:00:00Z" publishTime="1970-01-01T00:00:01Z">
      <Period id="p0" start="PT0S"><AdaptationSet contentType="video">
        <SegmentTemplate timescale="1" initialization="init.mp4" media="s$Number$.m4s" startNumber="1">
          <SegmentTimeline><S t="0" d="1"/></SegmentTimeline>
        </SegmentTemplate>
        <Representation id="v" bandwidth="100"/>
      </AdaptationSet></Period>
    </MPD>"#;
    let invalid = mpd.replace("PT0.2S", "P1M");
    for reload in [false, true] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!(
            "http://{}/manifest.mpd",
            listener.local_addr().unwrap()
        ))
        .unwrap();
        let mut responses: Vec<(&str, &[u8])> = Vec::new();
        if reload {
            responses.extend([
                ("/manifest.mpd", mpd.as_bytes()),
                ("/init.mp4", init.as_ref()),
                ("/s1.m4s", segments[0].as_ref()),
            ]);
        }
        responses.push(("/manifest.mpd", invalid.as_bytes()));
        let (mut sink, mut rx) = frame_channel(16);
        let client = DashClient::<NativeHttp1Backend>::new(DashClientConfig {
            session: SessionOptions::ordered(),
            ..Default::default()
        });
        let ((), result) = tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(
                client_utils::http::serve_get_responses(listener, &responses),
                client.pull_into_sink(&url, &mut sink)
            )
        })
        .await
        .unwrap();
        assert!(
            matches!(
                result,
                Err(DashClientError::CalendarDuration {
                    attribute: "MPD@minimumUpdatePeriod"
                })
            ),
            "{result:?}"
        );
        drop(sink);
        let mut timestamps = Vec::new();
        while let Some(item) = rx.next().await {
            if matches!(item.frame, MediaFrame::Video { .. }) {
                timestamps.push(item.frame.get_decode_timestamp_ns());
            }
        }
        if reload {
            assert_eq!(
                timestamps,
                [0, 200_000_000, 400_000_000, 600_000_000, 800_000_000]
            );
        } else {
            assert!(timestamps.is_empty());
        }
    }
}

#[tokio::test]
async fn e2e_dash_4s_60fps_240_frame_segment_and_missing_middle_segment_ordered_vs_live() {
    use dash_client::errors::DashClientError;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (init_240, segs_240) = build_video_only_dash_segments(&[(240, 60)]);
    let (init_vod, segs_vod) =
        build_video_only_dash_segments(&[(30, 30), (30, 30), (30, 30), (30, 30)]);

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let i240 = init_240.clone();
            let s240 = segs_240[0].clone();
            let ivod = init_vod.clone();
            let svod = segs_vod.clone();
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
                        "/240.mpd" => (
                            "application/dash+xml",
                            br#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" profiles="urn:mpeg:dash:profile:isoff-on-demand:2011" minBufferTime="PT2S" mediaPresentationDuration="PT4S">
  <Period id="0" duration="PT4S">
    <AdaptationSet id="0" contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" duration="4000" startNumber="1" initialization="i240.mp4" media="s240_$Number$.m4s"/>
      <Representation id="v0" bandwidth="2000000" codecs="avc1.42c01e"/>
    </AdaptationSet>
  </Period>
</MPD>"#,
                        ),
                        "/i240.mp4" => ("video/mp4", &i240),
                        "/s240_1.m4s" => ("video/mp4", &s240),
                        "/vod4.mpd" => (
                            "application/dash+xml",
                            br#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" profiles="urn:mpeg:dash:profile:isoff-on-demand:2011" minBufferTime="PT1S" mediaPresentationDuration="PT4S">
  <Period id="0" duration="PT4S">
    <AdaptationSet id="0" contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" duration="1000" startNumber="1" initialization="ivod.mp4" media="svod_$Number$.m4s"/>
      <Representation id="v0" bandwidth="1000000" codecs="avc1.42c01e"/>
    </AdaptationSet>
  </Period>
</MPD>"#,
                        ),
                        "/ivod.mp4" => ("video/mp4", &ivod),
                        "/svod_1.m4s" => ("video/mp4", &svod[0]),
                        "/svod_3.m4s" => ("video/mp4", &svod[2]),
                        "/svod_4.m4s" => ("video/mp4", &svod[3]),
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

    // 1. 4s 60fps single-segment (240 frames) under default Live policy delivers 240/240 frames!
    {
        let (mut sink, mut rx) = frame_channel(16);
        let consumer = tokio::spawn(async move {
            let mut count = 0usize;
            while let Some(item) = rx.next().await {
                if matches!(item.frame, MediaFrame::Video { .. }) {
                    count += 1;
                }
            }
            count
        });
        let url = Url::parse(&format!("http://{addr}/240.mpd")).unwrap();
        let rep = DashClient::<NativeHttp1Backend>::default()
            .pull_into_sink(&url, &mut sink)
            .await
            .unwrap();
        drop(sink);
        assert_eq!(rep.segments_fetched, 1);
        assert_eq!(consumer.await.unwrap(), 240);
    }

    // 2. Missing middle segment #2 under Ordered vs Live:
    let vod_url = Url::parse(&format!("http://{addr}/vod4.mpd")).unwrap();
    {
        let (mut sink, mut rx) = frame_channel(64);
        let cfg = DashClientConfig {
            session: SessionOptions::ordered(),
            ..Default::default()
        };
        let err = DashClient::<NativeHttp1Backend>::new(cfg)
            .pull_into_sink(&vod_url, &mut sink)
            .await
            .unwrap_err();
        drop(sink);
        assert!(matches!(err, DashClientError::MissingSegment { number: 2 }));
        let mut count = 0usize;
        while let Some(item) = rx.next().await {
            if matches!(item.frame, MediaFrame::Video { .. }) {
                count += 1;
            }
        }
        assert_eq!(count, 30);
    }
    {
        let (mut sink, mut rx) = frame_channel(128);
        let consumer = tokio::spawn(async move {
            let mut count = 0usize;
            while let Some(item) = rx.next().await {
                if matches!(item.frame, MediaFrame::Video { .. }) {
                    count += 1;
                }
            }
            count
        });
        let rep = DashClient::<NativeHttp1Backend>::default()
            .pull_into_sink(&vod_url, &mut sink)
            .await
            .unwrap();
        drop(sink);
        assert_eq!(rep.segments_fetched, 3);
        assert_eq!(rep.segments_skipped, 1);
        assert_eq!(consumer.await.unwrap(), 90);
    }
}

#[tokio::test]
async fn e2e_dash_empty_200_segment_errors_in_ordered_and_recovers_in_live() {
    use dash_client::errors::DashClientError;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (init_mp4, segments) =
        build_video_only_dash_segments(&[(30, 30), (30, 30), (30, 30), (30, 30)]);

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
                    let path = req
                        .lines()
                        .next()
                        .and_then(|l| l.split_whitespace().nth(1))
                        .unwrap_or("");
                    if path == "/manifest.mpd" {
                        let mpd = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT4S" profiles="urn:mpeg:dash:profile:isoff-on-demand:2011" minBufferTime="PT1S">
  <Period id="0" duration="PT4S">
    <AdaptationSet id="0" contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" duration="1000" startNumber="1" initialization="init.mp4" media="seg_$Number$.m4s"/>
      <Representation id="v0" bandwidth="1000000" width="640" height="360" codecs="avc1.42c01e"/>
    </AdaptationSet>
  </Period>
</MPD>"#;
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/dash+xml\r\nContent-Length: {}\r\n\r\n{mpd}",
                            mpd.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                    } else if path == "/init.mp4" {
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\n\r\n",
                            init.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(&init).await;
                    } else if path == "/seg_2.m4s" {
                        // Empty 200 OK body on segment #2!
                        let _ = sock
                            .write_all(
                                b"HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: 0\r\n\r\n",
                            )
                            .await;
                    } else if let Some(num_str) = path
                        .strip_prefix("/seg_")
                        .and_then(|s| s.strip_suffix(".m4s"))
                        && let Ok(num) = num_str.parse::<usize>()
                        && (1..=4).contains(&num)
                    {
                        let body = &segs[num - 1];
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\n\r\n",
                            body.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(body).await;
                    }
                }
            });
        }
    });

    let url = Url::parse(&format!("http://{addr}/manifest.mpd")).unwrap();

    // 1. Ordered MUST fail with `MissingSegment { number: 2 }` after draining the 30-frame prefix.
    {
        let (mut sink, mut rx) = frame_channel(128);
        let consumer = tokio::spawn(async move {
            let mut count = 0usize;
            while let Some(item) = rx.next().await {
                if matches!(item.frame, MediaFrame::Video { .. }) {
                    count += 1;
                }
            }
            count
        });
        let cfg = DashClientConfig {
            session: SessionOptions::ordered(),
            ..Default::default()
        };
        let err = DashClient::<NativeHttp1Backend>::new(cfg)
            .pull_into_sink(&url, &mut sink)
            .await
            .unwrap_err();
        drop(sink);
        assert!(
            matches!(err, DashClientError::MissingSegment { number: 2 }),
            "Ordered must reject empty 200 segment #2, got {err:?}"
        );
        assert_eq!(consumer.await.unwrap(), 30);
    }

    // 2. Live skips the empty segment #2 (`segments_skipped == 1`) and recovers at segment #3's keyframe (90 frames).
    {
        let (mut sink, mut rx) = frame_channel(128);
        let consumer = tokio::spawn(async move {
            let mut count = 0usize;
            while let Some(item) = rx.next().await {
                if matches!(item.frame, MediaFrame::Video { .. }) {
                    count += 1;
                }
            }
            count
        });
        let rep = DashClient::<NativeHttp1Backend>::new(DashClientConfig::default())
            .pull_into_sink(&url, &mut sink)
            .await
            .unwrap();
        drop(sink);
        assert_eq!(rep.segments_fetched, 3);
        assert_eq!(rep.segments_skipped, 1);
        assert_eq!(consumer.await.unwrap(), 90);
    }
}

#[tokio::test]
async fn evicted_period_settles_missing_segment_before_entering_next_period() {
    use dash_client::errors::DashClientError;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

    const FIRST: &str = r#"<Period id="p0" start="PT0S" duration="PT2S">
      <AdaptationSet contentType="video" mimeType="video/mp4">
        <SegmentTemplate timescale="1000" duration="1000" startNumber="0" initialization="init.mp4" media="s$Number$.m4s"/>
        <Representation id="v" bandwidth="1000000"/>
      </AdaptationSet>
    </Period>"#;
    const SECOND: &str = r#"<Period id="p1" start="PT2S" duration="PT2S">
      <AdaptationSet contentType="video" mimeType="video/mp4">
        <SegmentTemplate timescale="1000" duration="1000" startNumber="2" initialization="init.mp4" media="s$Number$.m4s"/>
        <Representation id="v" bandwidth="1000000"/>
      </AdaptationSet>
    </Period>"#;

    for ordered in [true, false] {
        let (init, segments) = build_video_only_dash_segments(&[(30, 30); 4]);
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!(
            "http://{}/manifest.mpd",
            listener.local_addr().unwrap()
        ))
        .unwrap();
        let server = tokio::spawn(async move {
            let mut reloads = 0;
            let mut missing_requested = false;
            loop {
                let (sock, _) = listener.accept().await.unwrap();
                let mut conn = BufReader::new(sock);
                let mut line = String::new();
                conn.read_line(&mut line).await.unwrap();
                let path = line.split_whitespace().nth(1).unwrap().to_owned();
                loop {
                    line.clear();
                    if conn.read_line(&mut line).await.unwrap() == 0 || line == "\r\n" {
                        break;
                    }
                }
                let (status, body) = match path.as_str() {
                    "/manifest.mpd" => {
                        assert!(reloads == 0 || missing_requested);
                        let kind = if reloads < 2 { "dynamic" } else { "static" };
                        let period = if reloads == 0 { FIRST } else { SECOND };
                        reloads += 1;
                        (
                            200,
                            Bytes::from(format!(
                                r#"<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="{kind}" availabilityStartTime="2020-01-01T00:00:00Z" mediaPresentationDuration="PT4S" minimumUpdatePeriod="PT0.2S" profiles="urn:mpeg:dash:profile:isoff-live:2011" minBufferTime="PT1S">{period}</MPD>"#
                            )),
                        )
                    }
                    "/init.mp4" => (200, init.clone()),
                    "/s0.m4s" => (200, segments[0].clone()),
                    "/s1.m4s" => {
                        missing_requested = true;
                        (404, Bytes::new())
                    }
                    "/s2.m4s" => (200, segments[2].clone()),
                    "/s3.m4s" => (200, segments[3].clone()),
                    _ => panic!("unexpected path {path}"),
                };
                let header = format!(
                    "HTTP/1.1 {status} test\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
                    body.len()
                );
                conn.write_all(header.as_bytes()).await.unwrap();
                conn.write_all(&body).await.unwrap();
            }
        });
        let (mut sink, mut rx) = frame_channel(256);
        let cfg = DashClientConfig {
            session: if ordered {
                SessionOptions::ordered()
            } else {
                SessionOptions::default()
            },
            ..Default::default()
        };
        let result = tokio::time::timeout(
            Duration::from_secs(6),
            DashClient::<NativeHttp1Backend>::new(cfg).pull_into_sink(&url, &mut sink),
        )
        .await
        .unwrap();
        server.abort();
        let _ = server.await;
        drop(sink);
        let mut videos = 0;
        while let Some(item) = rx.next().await {
            if matches!(item.frame, MediaFrame::Video { .. }) {
                videos += 1;
            }
        }
        if ordered {
            assert!(
                matches!(result, Err(DashClientError::MissingSegment { number: 1 })),
                "{result:?}"
            );
            assert_eq!(videos, 30);
        } else {
            let report = result.unwrap();
            assert_eq!(report.segments_skipped, 1);
            assert_eq!(report.segments_fetched, 3);
            assert_eq!(videos, 90);
        }
    }
}
