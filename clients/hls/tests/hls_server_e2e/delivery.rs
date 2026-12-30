use super::*;

async fn pull_segment(
    sink: &mut impl client_utils::sink::FrameSink,
    malformed_tail: bool,
) -> Result<(), hls_client::errors::HlsClientError> {
    let (init, segments) = build_video_only_fmp4_segments(&[(6, 640, 6)]);
    let manifest = br#"#EXTM3U
#EXT-X-VERSION:7
#EXT-X-TARGETDURATION:1
#EXT-X-MAP:URI="init.mp4"
#EXTINF:1,
seg-1.m4s
#EXT-X-ENDLIST
"#;
    let mut body = segments[0].to_vec();
    if malformed_tail {
        body.extend_from_slice(b"\0\0\0\x04moof");
    }
    let (result, progress) = pull_responses(
        sink,
        &[
            ("/index.m3u8", manifest),
            ("/init.mp4", &init),
            ("/seg-1.m4s", &body),
        ],
    )
    .await;
    let progress = progress.unwrap();
    assert_eq!(progress.playlists_fetched, 1);
    assert!(progress.first_media_request.is_some());
    assert!(progress.bytes_received > init.len() as u64);
    if malformed_tail {
        // The valid media prefix is real even though this segment never committed.
        assert_eq!(progress.segments_fetched, 0);
        assert_eq!(progress.first_media_complete, None);
        assert_eq!(progress.media_samples_received, 6);
    }
    result
}

async fn pull_responses(
    sink: &mut impl client_utils::sink::FrameSink,
    responses: &[(&str, &[u8])],
) -> (
    Result<(), hls_client::errors::HlsClientError>,
    Option<hls_client::client::HlsPullProgress>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = Url::parse(&format!(
        "http://{}/index.m3u8",
        listener.local_addr().unwrap()
    ))
    .unwrap();
    let (tx, mut progress) = tokio::sync::oneshot::channel();
    let client = HlsClient::<NativeHttp1Backend>::new(HlsClientConfig {
        session: SessionOptions::ordered(),
        ..Default::default()
    })
    .with_progress(tx);
    let ((), result) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(
            client_utils::http::serve_get_responses(listener, responses),
            client.pull_into_sink(&url, sink)
        )
    })
    .await
    .unwrap();
    (result.map(drop), progress.try_recv().ok())
}

#[tokio::test]
async fn av2_descriptor_checks_the_selected_hls_variant_before_media_delivery() {
    use hls_client::errors::HlsClientError;
    use mp4_adapter::errors::Mp4AdapterError;

    let playlist = br#"#EXTM3U
#EXT-X-VERSION:7
#EXT-X-TARGETDURATION:1
#EXT-X-MAP:URI="init.mp4"
#EXTINF:1,
seg-1.m4s
#EXT-X-ENDLIST
"#;
    for (entry, codec) in [
        (Av2SampleEntryKind::Av02, "av02"),
        (Av2SampleEntryKind::Au02, "au02"),
    ] {
        let (init, segment) = av2_manifest::descriptor_segment(entry);
        for attrs in ["colr=9.16.9", "colr=1.13.1", "colr=9.16.9+usecase=valpha"] {
            let master = format!(
                "#EXTM3U\n#EXT-X-STREAM-INF:BANDWIDTH=100,CODECS=\"desc.codec={codec}.0000M+{attrs}\"\nvideo.m3u8\n"
            );
            let mut responses: Vec<(&str, &[u8])> = vec![("/index.m3u8", master.as_bytes())];
            if !attrs.contains("valpha") {
                responses.push(("/video.m3u8", playlist));
                responses.push(("/init.mp4", &init));
            }
            if attrs == "colr=9.16.9" {
                responses.push(("/seg-1.m4s", &segment));
            }
            let (mut sink, mut rx) = frame_channel(8);
            let (result, _) = pull_responses(&mut sink, &responses).await;
            drop(sink);
            match attrs {
                "colr=9.16.9" => {
                    result.unwrap();
                    let frames: Vec<_> = rx.collect().await;
                    assert_eq!(
                        frames
                            .iter()
                            .filter(|f| f.frame.is_video_key_frame())
                            .count(),
                        1
                    );
                }
                _ => {
                    let err = result.unwrap_err();
                    if attrs.contains("valpha") {
                        assert!(
                            matches!(
                                err,
                                HlsClientError::Mp4Adapter(Mp4AdapterError::UnsupportedCodec(_))
                            ),
                            "{err:?}"
                        );
                    } else {
                        assert!(
                            matches!(
                                err,
                                HlsClientError::Mp4Adapter(
                                    Mp4AdapterError::Av2ManifestMismatch { .. }
                                )
                            ),
                            "{err:?}"
                        );
                    }
                    assert!(rx.next().await.is_none());
                }
            }
        }
    }
}

#[tokio::test]
async fn ordered_hls_returns_the_first_flush_error_without_polling_the_sink_again() {
    let mut sink = client_utils::sink::FailVideoFlush::default();
    let result = pull_segment(&mut sink, false).await;
    assert!(
        matches!(result, Err(hls_client::errors::HlsClientError::ClientUtils(
        client_utils::errors::ClientUtilsError::Io(ref error)
    )) if error.kind() == std::io::ErrorKind::BrokenPipe),
        "{result:?}"
    );
}

#[tokio::test]
async fn ordered_hls_drains_a_valid_fragment_before_a_coalesced_invalid_box() {
    let (mut sink, mut rx) = frame_channel(16);
    let result = pull_segment(&mut sink, true).await;
    assert!(
        matches!(
            result,
            Err(hls_client::errors::HlsClientError::Mp4Adapter(
                mp4_adapter::errors::Mp4AdapterError::Format(
                    mp4_formats::errors::Mp4FormatError::InvalidBoxSize {
                        box_type: mp4_formats::fourcc::FourCC::MOOF,
                        size: 4,
                        header_size: 8,
                    }
                )
            ))
        ),
        "{result:?}"
    );
    drop(sink);
    let mut times = Vec::new();
    while let Some(item) = rx.next().await {
        if matches!(item.frame, MediaFrame::Video { .. }) {
            times.push(item.frame.get_decode_timestamp_ns());
        }
    }
    assert_eq!(times.len(), 6);
    assert!(times.windows(2).all(|pair| pair[0] < pair[1]));
}

#[tokio::test]
async fn e2e_hls_separate_audio_rendition_byterange_token_400_fallback_and_truncation() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let frames = build_frames(&[0, 150, 300]);
    let mut vmux =
        mp4_adapter::live::Fmp4StreamMuxEngine::new(mp4_adapter::live::Fmp4StreamMuxConfig {
            expect_video: true,
            expect_audio: false,
            ..Default::default()
        })
        .unwrap();
    let mut amux =
        mp4_adapter::live::Fmp4StreamMuxEngine::new(mp4_adapter::live::Fmp4StreamMuxConfig {
            expect_video: false,
            expect_audio: true,
            ..Default::default()
        })
        .unwrap();
    let mut v_chunks = Vec::new();
    let mut a_chunks = Vec::new();
    for f in &frames {
        let vt = vmux.push_frame_traced(f).unwrap();
        v_chunks.extend(vt.into_chunks());
        let at = amux.push_frame_traced(f).unwrap();
        a_chunks.extend(at.into_chunks());
    }
    v_chunks.extend(vmux.flush_traced().unwrap());
    a_chunks.extend(amux.flush_traced().unwrap());

    let v_init = v_chunks.iter().find(|c| c.is_init).unwrap().bytes.clone();
    let v_frag: Vec<u8> = v_chunks
        .iter()
        .filter(|c| !c.is_init)
        .flat_map(|c| c.bytes.iter().copied())
        .collect();
    let mut v_archive = v_init.to_vec();
    v_archive.extend_from_slice(&v_frag);
    let a_init = a_chunks.iter().find(|c| c.is_init).unwrap().bytes.clone();
    let a_frag: Vec<u8> = a_chunks
        .iter()
        .filter(|c| !c.is_init)
        .flat_map(|c| c.bytes.iter().copied())
        .collect();

    let v_init_len = v_init.len();
    let v_frag_len = v_frag.len();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move {
        let mut video_playlist_hits = 0usize;
        for _ in 0..20 {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let mut raw = Vec::new();
            loop {
                let mut b = [0u8; 1024];
                let n = sock.read(&mut b).await.unwrap_or(0);
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&b[..n]);
                if raw.windows(4).any(|w| w == b"\r\n\r\n") {
                    break;
                }
            }
            if raw.is_empty() {
                continue;
            }
            let head = String::from_utf8_lossy(&raw);
            let req_line = head.lines().next().unwrap_or("");
            let target = req_line.split_whitespace().nth(1).unwrap_or("");
            assert!(
                target.contains("token=secret99"),
                "every sub-request must preserve ?token=secret99, got {target}"
            );

            if target.starts_with("/master.m3u8") {
                let body = "#EXTM3U\n\
#EXT-X-VERSION:7\n\
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID=\"a1\",NAME=\"Main\",DEFAULT=YES,URI=\"audio.m3u8\"\n\
#EXT-X-STREAM-INF:BANDWIDTH=1000000,CODECS=\"avc1.42c01e,Opus\",AUDIO=\"a1\"\n\
video.m3u8\n";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/vnd.apple.mpegurl\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            } else if target.starts_with("/video.m3u8") {
                if target.contains("_HLS_msn=") {
                    // Reject blocking reload with HTTP 400 to test graceful fallback!
                    let _ = sock
                        .write_all(b"HTTP/1.1 400 Bad Request\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await;
                    continue;
                }
                video_playlist_hits += 1;
                let endlist = if video_playlist_hits >= 2 {
                    "#EXT-X-ENDLIST\n"
                } else {
                    ""
                };
                let body = format!(
                    "#EXTM3U\n\
#EXT-X-VERSION:9\n\
#EXT-X-TARGETDURATION:1\n\
#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES\n\
#EXT-X-MEDIA-SEQUENCE:1\n\
#EXT-X-MAP:URI=\"video.cmfv\",BYTERANGE=\"{v_init_len}@0\"\n\
#EXT-X-BYTERANGE:{v_frag_len}@{v_init_len}\n\
#EXTINF:0.45,\n\
video.cmfv\n\
{endlist}"
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            } else if target.starts_with("/video.cmfv") {
                let range_hdr = head
                    .lines()
                    .find(|l| l.to_ascii_lowercase().starts_with("range:"))
                    .expect("expected Range header for BYTERANGE request");
                let range_val = range_hdr.split_once(':').unwrap().1.trim();
                let (s, e) = range_val
                    .strip_prefix("bytes=")
                    .unwrap()
                    .split_once('-')
                    .unwrap();
                let start: usize = s.parse().unwrap();
                let end: usize = e.parse().unwrap();
                let slice = &v_archive[start..=end];
                let hdr = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Type: video/mp4\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    slice.len()
                );
                let _ = sock.write_all(hdr.as_bytes()).await;
                let _ = sock.write_all(slice).await;
            } else if target.starts_with("/audio.m3u8") {
                let body = "#EXTM3U\n\
#EXT-X-VERSION:7\n\
#EXT-X-TARGETDURATION:1\n\
#EXT-X-MEDIA-SEQUENCE:1\n\
#EXT-X-MAP:URI=\"ainit.mp4\"\n\
#EXTINF:0.45,\n\
aseg1.cmfa\n\
#EXT-X-ENDLIST\n";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            } else if target.starts_with("/ainit.mp4") {
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    a_init.len()
                );
                let _ = sock.write_all(hdr.as_bytes()).await;
                let _ = sock.write_all(&a_init).await;
            } else if target.starts_with("/aseg1.cmfa") {
                let hdr = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    a_frag.len()
                );
                let _ = sock.write_all(hdr.as_bytes()).await;
                let _ = sock.write_all(&a_frag).await;
            }
            if video_playlist_hits >= 2 {
                break;
            }
        }
    });

    let master_url = Url::parse(&format!("http://{addr}/master.m3u8?token=secret99")).unwrap();
    let tap = MemoryTap::new();
    let (mut sink, mut rx) = frame_channel(64);
    let cfg = HlsClientConfig {
        session: SessionOptions::ordered(),
        ..Default::default()
    };
    let report = HlsClient::<NativeHttp1Backend>::new(cfg)
        .with_tap(tap.clone())
        .pull_into_sink(&master_url, &mut sink)
        .await
        .unwrap();
    drop(sink);
    server.abort();

    let info = report.file_info.expect("combined file_info");
    assert!(info.video_codec.is_some());
    assert!(info.audio_codec.is_some());

    let mut received_frames = Vec::new();
    let mut seqs = Vec::new();
    while let Some(item) = rx.next().await {
        seqs.push(item.frame_seq);
        received_frames.push(item.frame);
    }
    assert!(
        received_frames
            .iter()
            .any(|f| matches!(f, MediaFrame::Video { .. }))
    );
    assert!(
        received_frames
            .iter()
            .any(|f| matches!(f, MediaFrame::Audio { .. }))
    );
    // Monotonic frame_seq across separate video and audio demuxers!
    for win in seqs.windows(2) {
        assert!(win[0] < win[1], "non-monotonic frame_seq: {seqs:?}");
    }

    // The HTTP body is complete, but the last initialization box is not.
    let trunc_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let trunc_addr = trunc_listener.local_addr().unwrap();
    let trunc_init = v_init[..v_init.len() - 3].to_vec();
    let trunc_server = tokio::spawn(async move {
        for _ in 0..2 {
            let (mut sock, _) = trunc_listener.accept().await.unwrap();
            let mut buf = [0u8; 1024];
            let n = sock.read(&mut buf).await.unwrap();
            let req = String::from_utf8_lossy(&buf[..n]);
            if req.contains("/index.m3u8") {
                let body = "#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:2\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:2.0,\nseg1.m4s\n#EXT-X-ENDLIST\n";
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
            } else {
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    trunc_init.len()
                );
                sock.write_all(resp.as_bytes()).await.unwrap();
                sock.write_all(&trunc_init).await.unwrap();
            }
        }
    });
    let trunc_url = Url::parse(&format!("http://{trunc_addr}/index.m3u8")).unwrap();
    let (mut tsink, _trx) = frame_channel(16);
    let err = HlsClient::<NativeHttp1Backend>::default()
        .pull_into_sink(&trunc_url, &mut tsink)
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            hls_client::errors::HlsClientError::Mp4Adapter(
                mp4_adapter::errors::Mp4AdapterError::TruncatedBox { offset, buffered }
            ) if offset + buffered as u64 == (v_init.len() - 3) as u64 && buffered > 0
        ),
        "{err:?}"
    );
    trunc_server.await.unwrap();
}

#[tokio::test]
async fn e2e_hls_4s_60fps_240_frame_segment_delivers_all_frames_under_default_live_policy() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let (init_mp4, segments) = build_video_only_fmp4_segments(&[(240, 640, 60)]);
    assert_eq!(segments.len(), 1);
    let seg_0 = segments[0].clone();

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let init = init_mp4.clone();
            let seg = seg_0.clone();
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
                    let (ctype, body): (&str, &[u8]) = if target.starts_with("/index.m3u8") {
                        (
                            "application/vnd.apple.mpegurl",
                            b"#EXTM3U\n#EXT-X-VERSION:7\n#EXT-X-TARGETDURATION:4\n#EXT-X-MEDIA-SEQUENCE:0\n#EXT-X-MAP:URI=\"init.mp4\"\n#EXTINF:4.0,\nseg_0.m4s\n#EXT-X-ENDLIST\n",
                        )
                    } else if target.starts_with("/init.mp4") {
                        ("video/mp4", &init)
                    } else if target.starts_with("/seg_0.m4s") {
                        ("video/mp4", &seg)
                    } else {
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

    let (mut sink, mut rx) = frame_channel(16);
    let consumer = tokio::spawn(async move {
        let mut video_count = 0usize;
        while let Some(item) = rx.next().await {
            if matches!(item.frame, MediaFrame::Video { .. }) {
                video_count += 1;
            }
        }
        video_count
    });

    let url = Url::parse(&format!("http://{addr}/index.m3u8")).unwrap();
    // Default config uses DeliveryPolicy::Live (limit = 180 frames)!
    let report = HlsClient::<NativeHttp1Backend>::default()
        .pull_into_sink(&url, &mut sink)
        .await
        .unwrap();
    drop(sink);

    let delivered_video = consumer.await.unwrap();
    assert_eq!(report.segments_fetched, 1);
    assert_eq!(delivered_video, 240);
}

#[tokio::test]
async fn e2e_hls_hard_cancellation_after_setup_returns_err_cancelled() {
    use client_utils::errors::ClientUtilsError;
    use hls_client::errors::HlsClientError;

    let env = TestHttpEnv::start().await;
    let sid = StreamIdentifier::new("live".into(), "cancel_hls".into()).unwrap();
    let mut pub_handle = env
        .center
        .publish(PublishRequest::new(PublishProtocol::RTMP, sid))
        .await
        .unwrap();
    pub_handle.ignore_control();
    for frame in build_frames(&[0, 150, 300, 450, 550]) {
        pub_handle.send(frame).await.unwrap();
    }

    let url = Url::parse(&format!(
        "http://{}/hls/v1/live/cancel_hls/index.m3u8",
        env.addr
    ))
    .unwrap();
    let session = SessionOptions::default();
    let token = session.cancellation.clone();
    let cfg = HlsClientConfig {
        session,
        ..Default::default()
    };
    let (mut sink, mut rx) = frame_channel(32);
    let (tx, mut progress) = tokio::sync::oneshot::channel();
    let pull_task = tokio::spawn(async move {
        HlsClient::<NativeHttp1Backend>::new(cfg)
            .with_progress(tx)
            .pull_into_sink(&url, &mut sink)
            .await
    });

    let first = tokio::time::timeout(Duration::from_secs(3), rx.next())
        .await
        .unwrap();
    assert!(first.is_some());

    token.cancel();
    let res = tokio::time::timeout(Duration::from_secs(3), pull_task)
        .await
        .unwrap()
        .unwrap();
    assert!(
        matches!(
            res,
            Err(HlsClientError::ClientUtils(ClientUtilsError::Cancelled))
        ),
        "expected Err(Cancelled) on hard CancellationToken after setup, got {res:?}"
    );
    let progress = progress.try_recv().unwrap();
    assert!(progress.playlists_fetched > 0);
    assert!(progress.bytes_received > 0);
    assert!(progress.frames_emitted > 0);
    pub_handle.close().await.unwrap();
}
