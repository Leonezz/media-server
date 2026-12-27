use super::*;

async fn pull_ordered_video(
    responses: &[(&str, &[u8])],
    preferred: Option<&str>,
) -> (
    dash_client::errors::DashClientResult<dash_client::client::DashPullReport>,
    Vec<u64>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = Url::parse(&format!(
        "http://{}/manifest.mpd",
        listener.local_addr().unwrap()
    ))
    .unwrap();
    let (mut sink, mut rx) = frame_channel(64);
    let client = DashClient::<NativeHttp1Backend>::new(DashClientConfig {
        preferred_layer: preferred.map(str::to_owned),
        session: SessionOptions::ordered(),
        ..Default::default()
    });
    let ((), result) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(
            client_utils::http::serve_get_responses(listener, responses),
            client.pull_into_sink(&url, &mut sink)
        )
    })
    .await
    .unwrap();
    drop(sink);
    let mut times = Vec::new();
    while let Some(item) = rx.next().await {
        if matches!(item.frame, MediaFrame::Video { .. }) {
            times.push(item.frame.get_decode_timestamp_ns());
        }
    }
    (result, times)
}

#[tokio::test]
async fn av2_descriptor_identifies_dash_video_and_honours_representation_override() {
    use dash_client::errors::DashClientError;
    use mp4_adapter::errors::Mp4AdapterError;

    for (entry, codec) in [
        (Av2SampleEntryKind::Av02, "av02"),
        (Av2SampleEntryKind::Au02, "au02"),
    ] {
        let (init, segment) = av2_manifest::descriptor_segment(entry);
        // No MIME type, dimensions, or contentType to identify the video.
        for override_attrs in [None, Some("colr=1.13.1"), Some("usecase=vstereo")] {
            let declaration = override_attrs
                .map(|attrs| format!(r#"codecs="desc.{attrs}+codec={codec}.0000M""#))
                .unwrap_or_default();
            let mpd = format!(
                r#"<MPD type="static" minBufferTime="PT1S" profiles="live" mediaPresentationDuration="PT1S">
              <Period><AdaptationSet codecs="desc.colr=9.16.9+codec={codec}.0000M">
                <SegmentTemplate initialization="init.mp4" media="seg-$Number$.m4s" duration="1"/>
                <Representation id="main" bandwidth="100" {declaration}/>
              </AdaptationSet></Period></MPD>"#
            );
            let mut responses: Vec<(&str, &[u8])> = vec![("/manifest.mpd", mpd.as_bytes())];
            if override_attrs != Some("usecase=vstereo") {
                responses.push(("/init.mp4", &init));
            }
            if override_attrs.is_none() {
                responses.push(("/seg-1.m4s", &segment));
            }
            let (result, times) = pull_ordered_video(&responses, None).await;
            match override_attrs {
                None => {
                    result.unwrap();
                    assert_eq!(times, [0]);
                }
                Some(attrs) => {
                    let err = result.unwrap_err();
                    if attrs == "usecase=vstereo" {
                        assert!(
                            matches!(
                                err,
                                DashClientError::Mp4Adapter(Mp4AdapterError::UnsupportedCodec(_))
                            ),
                            "{err:?}"
                        );
                    } else {
                        assert!(
                            matches!(
                                err,
                                DashClientError::Mp4Adapter(
                                    Mp4AdapterError::Av2ManifestMismatch { .. }
                                )
                            ),
                            "{err:?}"
                        );
                    }
                    assert!(times.is_empty());
                }
            }
        }
    }
}

#[tokio::test]
async fn ordered_sequence_is_rejected_before_fetch_or_delivers_all_four_regular_segments() {
    use dash_client::errors::DashClientError;
    use dash_formats::errors::DashFormatError;

    let (init, segments) = build_video_only_dash_segments(&[(10, 10); 4]);
    assert_eq!(segments.len(), 4);
    let manifest = br#"<MPD type="static" minBufferTime="PT1S" profiles="live" mediaPresentationDuration="PT4S">
      <Period><AdaptationSet contentType="video">
        <SegmentTemplate initialization="init.mp4" media="$RepresentationID$-$Number$.m4s"/>
        <Representation id="regular" bandwidth="100"><SegmentTemplate duration="1"/></Representation>
        <Representation id="sequence" bandwidth="200"><SegmentTemplate duration="2" k="2"/></Representation>
      </AdaptationSet></Period></MPD>"#;
    for preferred in [Some("sequence"), None] {
        let mut responses: Vec<(&str, &[u8])> = vec![("/manifest.mpd", manifest)];
        if preferred.is_none() {
            responses.extend([
                ("/init.mp4", init.as_ref()),
                ("/regular-1.m4s", segments[0].as_ref()),
                ("/regular-2.m4s", segments[1].as_ref()),
                ("/regular-3.m4s", segments[2].as_ref()),
                ("/regular-4.m4s", segments[3].as_ref()),
            ]);
        }
        let (result, times) = pull_ordered_video(&responses, preferred).await;
        if preferred.is_some() {
            let error = result.unwrap_err();
            assert!(matches!(error, DashClientError::DashFormat(_)));
            assert!(matches!(
                yams_diagnostics::find_source::<DashFormatError>(&error),
                Some(DashFormatError::UnsupportedTimelineAttribute {
                    name: "SegmentTemplate@k",
                    ..
                })
            ));
            assert!(times.is_empty());
        } else {
            result.unwrap();
            assert_eq!(
                times,
                (0..40).map(|i| i * 100_000_000u64).collect::<Vec<_>>()
            );
        }
    }
}

#[tokio::test]
async fn ordered_auto_selection_delivers_four_segments_across_periods_and_final_reload() {
    let (init, segments) = build_video_only_dash_segments(&[(10, 10); 4]);
    let vod = r#"<MPD type="static" minBufferTime="PT1S" profiles="vod" mediaPresentationDuration="PT4S">
      <Period id="p0"><AdaptationSet contentType="video">
        <Representation id="four" bandwidth="300000">
          <SegmentTemplate duration="1" endNumber="4" initialization="init.mp4" media="$RepresentationID$-$Number$.m4s"/>
        </Representation>
        <Representation id="one" bandwidth="200000">
          <SegmentTemplate initialization="init.mp4" media="$RepresentationID$-$Number$.m4s"/>
        </Representation>
        <Representation id="main" bandwidth="100000">
          <SegmentTemplate duration="1" initialization="init.mp4" media="$RepresentationID$-$Number$.m4s"/>
        </Representation>
      </AdaptationSet></Period></MPD>"#;
    let two_periods = vod.replace(r#"endNumber="4""#, r#"endNumber="2""#).replace(
        r#"<Period id="p0">"#,
        r#"<Period id="first" duration="PT2S"><BaseURL>first/</BaseURL>
          <AdaptationSet contentType="video"><Representation id="main" bandwidth="100000">
            <SegmentTemplate duration="1" initialization="init.mp4" media="$RepresentationID$-$Number$.m4s"/>
          </Representation></AdaptationSet>
        </Period><Period id="p0" start="PT2S">"#,
    );
    let live = br#"<MPD type="dynamic" minBufferTime="PT1S" profiles="live" minimumUpdatePeriod="PT0.15S">
      <Period id="p0"><AdaptationSet contentType="video"><Representation id="main" bandwidth="100000">
        <SegmentTemplate initialization="init.mp4" media="$RepresentationID$-$Number$.m4s">
          <SegmentTimeline><S t="0" d="1" r="1"/></SegmentTimeline>
        </SegmentTemplate>
      </Representation></AdaptationSet></Period></MPD>"#;
    let prefix: &[(&str, &[u8])] = &[
        ("/init.mp4", &init),
        ("/main-1.m4s", &segments[0]),
        ("/main-2.m4s", &segments[1]),
    ];
    let tail: &[(&str, &[u8])] = &[("/main-3.m4s", &segments[2]), ("/main-4.m4s", &segments[3])];
    let start = [("/manifest.mpd", vod.as_bytes())];
    let first_period: &[(&str, &[u8])] = &[
        ("/manifest.mpd", two_periods.as_bytes()),
        ("/first/init.mp4", &init),
        ("/first/main-1.m4s", &segments[0]),
        ("/first/main-2.m4s", &segments[1]),
    ];
    let dynamic: &[(&str, &[u8])] = &[("/manifest.mpd", live)];
    for responses in [
        [&start[..], prefix, tail].concat(),
        [first_period, prefix].concat(),
        [dynamic, prefix, &start[..], tail].concat(),
    ] {
        let (result, times) = pull_ordered_video(&responses, None).await;
        let report = result.unwrap();
        assert_eq!(report.segments_fetched, 4);
        assert_eq!(report.segments_skipped, 0);
        assert_eq!(
            times,
            (0..40).map(|i| i * 100_000_000u64).collect::<Vec<_>>()
        );
    }
    let (result, times) = pull_ordered_video(&start, Some("one")).await;
    assert!(matches!(
        result,
        Err(dash_client::errors::DashClientError::UnsupportedSingleSegment)
    ));
    assert!(times.is_empty());
}

async fn pull_segment(
    sink: &mut impl client_utils::sink::FrameSink,
    edit: impl FnOnce(&mut Vec<u8>),
) -> Result<(), dash_client::errors::DashClientError> {
    let (init, segments) = build_video_only_dash_segments(&[(6, 6)]);
    let manifest = br#"<MPD type="static" minBufferTime="PT1S" profiles="live" mediaPresentationDuration="PT1S">
        <Period><AdaptationSet contentType="video"><Representation id="video" bandwidth="100">
        <SegmentTemplate timescale="1" duration="1" startNumber="1" initialization="init.mp4"
          media="seg-$Number$.m4s"/></Representation></AdaptationSet></Period></MPD>"#;
    let mut body = segments[0].to_vec();
    edit(&mut body);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = Url::parse(&format!(
        "http://{}/manifest.mpd",
        listener.local_addr().unwrap()
    ))
    .unwrap();
    let responses: &[(&str, &[u8])] = &[
        ("/manifest.mpd", manifest),
        ("/init.mp4", &init),
        ("/seg-1.m4s", &body),
    ];
    let client = DashClient::<NativeHttp1Backend>::new(DashClientConfig {
        session: SessionOptions::ordered(),
        ..Default::default()
    });
    let ((), result) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(
            client_utils::http::serve_get_responses(listener, responses),
            client.pull_into_sink(&url, sink)
        )
    })
    .await
    .unwrap();
    result.map(drop)
}

#[tokio::test]
async fn ordered_dash_returns_the_first_flush_error_without_polling_the_sink_again() {
    let mut sink = client_utils::sink::FailVideoFlush::default();
    let result = pull_segment(&mut sink, |_| {}).await;
    assert!(
        matches!(result, Err(dash_client::errors::DashClientError::ClientUtils(
        client_utils::errors::ClientUtilsError::Io(ref error)
    )) if error.kind() == std::io::ErrorKind::BrokenPipe),
        "{result:?}"
    );
}

#[tokio::test]
async fn ordered_dash_drains_a_valid_fragment_before_a_coalesced_invalid_box() {
    let (mut sink, mut rx) = frame_channel(16);
    let result = pull_segment(&mut sink, |body| body.extend_from_slice(b"\0\0\0\x04moof")).await;
    assert!(
        matches!(
            result,
            Err(dash_client::errors::DashClientError::Mp4Adapter(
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
async fn dash_response_ending_after_moof_retains_the_missing_mdat_error() {
    let (mut sink, _rx) = frame_channel(16);
    let result = pull_segment(&mut sink, |body| {
        assert_eq!(&body[4..8], b"moof");
        let size = u32::from_be_bytes(body[..4].try_into().unwrap()) as usize;
        assert_eq!(&body[size + 4..size + 8], b"mdat");
        body.truncate(size);
    })
    .await;
    assert!(
        matches!(
            result,
            Err(dash_client::errors::DashClientError::Mp4Adapter(
                mp4_adapter::errors::Mp4AdapterError::TruncatedFragment { offset }
            )) if offset > 0
        ),
        "{result:?}"
    );
}

#[tokio::test]
async fn e2e_dash_multi_adaptation_set_query_token_and_truncation_detection() {
    use mp4_adapter::live::{Fmp4StreamMuxConfig, Fmp4StreamMuxEngine};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let frames = build_frames(&[0, 200]);
    let mut vmux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
        expect_video: true,
        expect_audio: false,
        ..Default::default()
    })
    .unwrap();
    let mut v_chunks = Vec::new();
    for f in &frames {
        if matches!(f, MediaFrame::VideoConfig { .. } | MediaFrame::Video { .. }) {
            v_chunks.extend(vmux.push_frame_traced(f).unwrap().into_chunks());
        }
    }
    v_chunks.extend(vmux.flush_traced().unwrap());
    let v_init = v_chunks.iter().find(|c| c.is_init).unwrap().bytes.clone();
    let v_seg: Bytes = v_chunks
        .iter()
        .filter(|c| !c.is_init)
        .flat_map(|c| c.bytes.iter().copied())
        .collect::<Vec<u8>>()
        .into();

    let mut amux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
        expect_video: false,
        expect_audio: true,
        ..Default::default()
    })
    .unwrap();
    let mut a_chunks = Vec::new();
    for f in &frames {
        if matches!(f, MediaFrame::AudioConfig { .. } | MediaFrame::Audio { .. }) {
            a_chunks.extend(amux.push_frame_traced(f).unwrap().into_chunks());
        }
    }
    a_chunks.extend(amux.flush_traced().unwrap());
    let a_init = a_chunks.iter().find(|c| c.is_init).unwrap().bytes.clone();
    let a_seg: Bytes = a_chunks
        .iter()
        .filter(|c| !c.is_init)
        .flat_map(|c| c.bytes.iter().copied())
        .collect::<Vec<u8>>()
        .into();

    let mpd_xml = r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" profiles="urn:mpeg:dash:profile:isoff-live:2011" minBufferTime="PT1S" mediaPresentationDuration="PT0.4S">
  <Period id="0">
    <AdaptationSet id="0" contentType="video" mimeType="video/mp4">
      <SegmentTemplate timescale="1000" duration="400" startNumber="1" initialization="v_init.mp4" media="v_seg_$Number$.m4s"/>
      <Representation id="v0" bandwidth="1000000" codecs="avc1.42c01e"/>
    </AdaptationSet>
    <AdaptationSet id="1" contentType="audio" mimeType="audio/mp4">
      <SegmentTemplate timescale="1000" duration="400" startNumber="1" initialization="a_init.mp4" media="a_seg_$Number$.m4s"/>
      <Representation id="a0" bandwidth="128000" codecs="opus"/>
    </AdaptationSet>
  </Period>
</MPD>"#;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let v_init_srv = v_init.clone();
    let v_seg_srv = v_seg.clone();
    let a_init_srv = a_init.clone();
    let a_seg_srv = a_seg.clone();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            let v_i = v_init_srv.clone();
            let v_s = v_seg_srv.clone();
            let a_i = a_init_srv.clone();
            let a_s = a_seg_srv.clone();
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                while let Ok(n) = sock.read(&mut buf).await {
                    if n == 0 {
                        break;
                    }
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let first_line = req.lines().next().unwrap_or("");
                    let target = first_line.split_whitespace().nth(1).unwrap_or("");
                    if !target.contains("token=dash_secret") {
                        let resp = b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n";
                        let _ = sock.write_all(resp).await;
                        continue;
                    }
                    let (ctype, body): (&str, &[u8]) = if target.starts_with("/manifest.mpd") {
                        ("application/dash+xml", mpd_xml.as_bytes())
                    } else if target.starts_with("/v_init.mp4") {
                        ("video/mp4", &v_i)
                    } else if target.starts_with("/v_seg_1.m4s") {
                        ("video/mp4", &v_s)
                    } else if target.starts_with("/a_init.mp4") {
                        ("audio/mp4", &a_i)
                    } else if target.starts_with("/a_seg_1.m4s") {
                        ("audio/mp4", &a_s)
                    } else if target.starts_with("/trunc_manifest.mpd") {
                        let trunc_mpd = mpd_xml.replace("v_seg_$Number$.m4s", "trunc_$Number$.m4s");
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/dash+xml\r\nContent-Length: {}\r\n\r\n",
                            trunc_mpd.len()
                        );
                        let _ = sock.write_all(hdr.as_bytes()).await;
                        let _ = sock.write_all(trunc_mpd.as_bytes()).await;
                        continue;
                    } else if target.starts_with("/trunc_1.m4s") {
                        ("video/mp4", &v_s[..v_s.len() - 3])
                    } else {
                        let resp = b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n";
                        let _ = sock.write_all(resp).await;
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

    // 1. Multi-AdaptationSet + query token propagation succeeds and delivers both video and audio!
    let url = Url::parse(&format!("http://{addr}/manifest.mpd?token=dash_secret")).unwrap();
    let (mut sink, mut rx) = frame_channel(32);
    let rep = DashClient::<NativeHttp1Backend>::default()
        .pull_into_sink(&url, &mut sink)
        .await
        .unwrap();
    drop(sink);
    let info = rep.file_info.unwrap();
    assert!(info.video_codec.is_some());
    assert!(info.audio_codec.is_some());

    let mut pulled = Vec::new();
    while let Some(item) = rx.next().await {
        pulled.push(item.frame);
    }
    assert!(pulled.iter().any(|f| matches!(f, MediaFrame::Video { .. })));
    assert!(pulled.iter().any(|f| matches!(f, MediaFrame::Audio { .. })));

    // The HTTP body is complete, but the last media box is not.
    let trunc_url = Url::parse(&format!(
        "http://{addr}/trunc_manifest.mpd?token=dash_secret"
    ))
    .unwrap();
    let (mut sink2, _rx2) = frame_channel(32);
    let err = DashClient::<NativeHttp1Backend>::default()
        .pull_into_sink(&trunc_url, &mut sink2)
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            dash_client::errors::DashClientError::Mp4Adapter(
                mp4_adapter::errors::Mp4AdapterError::TruncatedBox { offset, buffered }
            ) if offset + buffered as u64 == (v_init.len() + v_seg.len() - 3) as u64 && buffered > 0
        ),
        "{err:?}"
    );
}
