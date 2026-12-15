//! End-to-end HLS and LL-HLS pull integration tests against `http-server` + `StreamCenter`.

use std::{net::SocketAddr, time::Duration};

use client_utils::{
    http::{HttpClientBackend, native::NativeHttp1Backend},
    sink::{ClientControl, SessionOptions, frame_channel},
    tap::{
        MemoryTap, TapDir, TapEvent, TapHandshakeEvent, TapQosEvent, TapSignalingEvent,
        TapTransportKind,
    },
};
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
use futures::StreamExt;
use hls_client::client::{HlsClient, HlsClientConfig};
use http_server::server::HttpServer;
use media_core::delivery::{DeliveryPolicy, QueueLimits};
use stream_center::{
    events::PublishRequest,
    gop::MediaFrame,
    stream_center::{StreamCenter, StreamCenterHandle},
    stream_source::PublishProtocol,
};
use stream_types::StreamIdentifier;
use tokio::{net::TcpListener, sync::mpsc};
use tokio_util::bytes::Bytes;
use url::Url;
use wire_codec::WireDecode;

const TEST_SPS_NALU: &[u8] = &[
    0x67, 0x42, 0xC0, 0x1E, 0xD9, 0x01, 0x01, 0xFB, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10, 0x00,
    0x00, 0x03, 0x03, 0xC0, 0xF1, 0x42, 0x99, 0x60,
];
const TEST_PPS_NALU: &[u8] = &[0x68, 0xCB, 0x83, 0xCB, 0x20];
const TEST_IDR_NALU: &[u8] = &[0x65, 0x88, 0x84, 0x00, 0x10];
const TEST_NON_IDR_NALU: &[u8] = &[0x41, 0x9A, 0x24, 0x6C];

struct TestHttpEnv {
    addr: SocketAddr,
    center: StreamCenterHandle,
}

impl TestHttpEnv {
    async fn start() -> Self {
        let mut stream_center = StreamCenter::new();
        let center = stream_center.handle();
        tokio::spawn(async move {
            let _ = stream_center.run().await;
        });

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let packager_cfg = http_server::sessions::cmaf_packager::CmafPackagerConfig::builder()
            .segmenter(mp4_adapter::cmaf::CmafSegmenterConfig {
                min_segment_duration_ns: 300_000_000,
                target_segment_duration_ns: 600_000_000,
                part_target_duration_ns: 150_000_000,
                max_segment_duration_ns: 2_000_000_000,
                ..Default::default()
            })
            .build()
            .unwrap();
        let srv = HttpServer::try_new(
            listener,
            center.clone(),
            None,
            server_utils::auth::AdmissionService::local_development(),
        )
        .unwrap()
        .with_cmaf_packager_config(packager_cfg);
        let shutdown = tokio_util::sync::CancellationToken::new();
        tokio::spawn(async move {
            let _ = srv.run_until(shutdown).await;
        });

        Self { addr, center }
    }
}

fn build_frames(count_ms: &[u64]) -> Vec<MediaFrame> {
    let sps = NalUnit::decode_exact(Bytes::from_static(TEST_SPS_NALU)).unwrap();
    let pps = NalUnit::decode_exact(Bytes::from_static(TEST_PPS_NALU)).unwrap();
    let avcc = AvcDecoderConfigurationRecord::try_from((
        &Sps::try_from(&sps).unwrap(),
        &Pps::try_from((ChromaFormatIdc::Chroma420, &pps)).unwrap(),
    ))
    .unwrap();
    let vcfg = VideoConfig::from(avcc);
    let acfg = AudioConfig::Opus(OpusConfig::default());
    let afmt = acfg.audio_format().unwrap();
    let idr = NalUnit::decode_exact(Bytes::from_static(TEST_IDR_NALU)).unwrap();
    let pframe = NalUnit::decode_exact(Bytes::from_static(TEST_NON_IDR_NALU)).unwrap();

    let mut out = vec![
        MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(vcfg),
            layer_id: None,
        },
        MediaFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format: afmt,
            config: Box::new(acfg),
        },
    ];
    for (idx, &ms) in count_ms.iter().enumerate() {
        let ts_ns = ms * 1_000_000;
        let is_key = idx == 0 || ms % 600 == 0;
        out.push(MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                if is_key {
                    FrameType::KeyFrame
                } else {
                    FrameType::CodedFrames
                },
                MediaFrameTimestamp::with_timestamp_nano(ts_ns),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![if is_key { idr.clone() } else { pframe.clone() }],
            },
        });
        out.push(MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::OPUS,
                FrameType::KeyFrame,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                ts_ns,
            ),
            payload: Bytes::from_static(&[0xF8, 0xFF, 0xFE, 0x01]),
        });
    }
    out
}

async fn run_hls_pull_suite<B: HttpClientBackend>(low_latency: bool) {
    let env = TestHttpEnv::start().await;
    let stream_name = if low_latency { "cam_ll" } else { "cam_std" };
    let sid = StreamIdentifier::new("live".into(), stream_name.into()).unwrap();
    let mut pub_handle = env
        .center
        .publish(PublishRequest::new(PublishProtocol::RTMP, sid))
        .await
        .unwrap();
    pub_handle.ignore_control();

    // Seed initial GOP + >250ms part before starting pull, then append more segments + close.
    let initial = build_frames(&[0, 150, 300, 450]);
    for frame in initial {
        pub_handle.send(frame).await.unwrap();
    }

    let pull_url = Url::parse(&format!(
        "http://{}/hls/v1/live/{stream_name}/master.m3u8",
        env.addr
    ))
    .unwrap();
    let pull_tap = MemoryTap::new();
    let (mut sink, mut pulled_rx) = frame_channel(64);
    let pull_cfg = HlsClientConfig {
        low_latency,
        session: SessionOptions {
            delivery: DeliveryPolicy::Ordered {
                limits: QueueLimits::new(256, 8 * 1024 * 1024, Duration::from_secs(5)).unwrap(),
                stall_timeout: Duration::from_secs(5),
            },
            ..Default::default()
        },
        ..Default::default()
    };

    let pull_handle = tokio::spawn({
        let url = pull_url.clone();
        let tap = pull_tap.clone();
        async move {
            HlsClient::<B>::new(pull_cfg)
                .with_tap(tap)
                .pull_into_sink(&url, &mut sink)
                .await
        }
    });

    tokio::time::sleep(Duration::from_millis(80)).await;
    let later = build_frames(&[600, 750, 900, 1200, 1350]);
    for frame in later.into_iter().skip(2) {
        pub_handle.send(frame).await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(80)).await;
    pub_handle.close().await.unwrap();

    let report = tokio::time::timeout(Duration::from_secs(6), pull_handle)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(report.playlists_fetched >= 2);
    if low_latency {
        assert!(report.parts_fetched > 0);
    } else {
        assert!(report.segments_fetched > 0);
    }
    assert!(report.frames_emitted > 0);
    assert!(report.bytes_received > 0);

    let mut collected = Vec::new();
    while let Some(item) = pulled_rx.next().await {
        collected.push(item.frame);
    }
    assert!(
        collected
            .iter()
            .any(|f| matches!(f, MediaFrame::Video { .. }))
    );
    assert!(
        collected
            .iter()
            .any(|f| matches!(f, MediaFrame::Audio { .. }))
    );

    let events = pull_tap.snapshot();
    assert!(events.iter().any(|(_, ev)| matches!(
        ev,
        TapEvent::Handshake(TapHandshakeEvent::TcpConnected { .. })
    )));
    assert!(events.iter().any(|(_, ev)| matches!(
        ev,
        TapEvent::Signaling(TapSignalingEvent::HttpRawHead { .. })
    )));
    assert!(events.iter().any(|(_, ev)| matches!(
        ev,
        TapEvent::TransportUnit {
            direction: TapDir::Rx,
            kind: TapTransportKind::IsobmffBox { .. },
            ..
        }
    )));
    assert!(
        events
            .iter()
            .any(|(_, ev)| matches!(ev, TapEvent::Qos(TapQosEvent::FrameLineage { .. })))
    );
}

#[tokio::test]
async fn e2e_native_ll_hls_pull() {
    run_hls_pull_suite::<NativeHttp1Backend>(true).await;
}

#[cfg(feature = "hyper-client")]
#[tokio::test]
async fn e2e_hyper_ll_hls_pull() {
    run_hls_pull_suite::<client_utils::http::hyper_backend::HyperHttpBackend>(true).await;
}

#[tokio::test]
async fn e2e_standard_hls_segment_pull() {
    run_hls_pull_suite::<NativeHttp1Backend>(false).await;
}

#[tokio::test]
async fn e2e_hls_pull_stop_control() {
    let env = TestHttpEnv::start().await;
    let sid = StreamIdentifier::new("live".into(), "stop_hls".into()).unwrap();
    let mut pub_handle = env
        .center
        .publish(PublishRequest::new(PublishProtocol::RTMP, sid))
        .await
        .unwrap();
    pub_handle.ignore_control();
    for frame in build_frames(&[0, 150, 300, 450, 550]) {
        pub_handle.send(frame).await.unwrap();
    }

    let url_live_pull = Url::parse(&format!(
        "http://{}/hls/v1/live/stop_hls/index.m3u8",
        env.addr
    ))
    .unwrap();
    let (mut sink, mut rx) = frame_channel(32);
    let (ctrl_tx, mut ctrl_rx) = mpsc::channel(4);
    let pull_task = tokio::spawn(async move {
        HlsClient::<NativeHttp1Backend>::default()
            .pull(&url_live_pull, &mut sink, Some(&mut ctrl_rx))
            .await
    });

    let first = tokio::time::timeout(Duration::from_secs(3), rx.next())
        .await
        .unwrap();
    assert!(first.is_some());

    ctrl_tx.send(ClientControl::Stop).await.unwrap();
    let rep = tokio::time::timeout(Duration::from_secs(3), pull_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(rep.frames_emitted > 0);
    pub_handle.close().await.unwrap();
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

    // Also verify truncated segment detection at box boundary!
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
    assert!(matches!(
        err,
        hls_client::errors::HlsClientError::Mp4Adapter(_)
    ));
    trunc_server.await.unwrap();
}

fn build_video_only_fmp4_segments(
    segment_frame_counts: &[(usize, u32, u32)], // (num_frames, width_hint, fps)
) -> (Bytes, Vec<Bytes>) {
    use mp4_adapter::live::{Fmp4StreamMuxConfig, Fmp4StreamMuxEngine, FragmentMode};

    let sps = NalUnit::decode_exact(Bytes::from_static(TEST_SPS_NALU)).unwrap();
    let pps = NalUnit::decode_exact(Bytes::from_static(TEST_PPS_NALU)).unwrap();
    let avcc = AvcDecoderConfigurationRecord::try_from((
        &Sps::try_from(&sps).unwrap(),
        &Pps::try_from((ChromaFormatIdc::Chroma420, &pps)).unwrap(),
    ))
    .unwrap();
    let idr = NalUnit::decode_exact(Bytes::from_static(TEST_IDR_NALU)).unwrap();
    let pframe = NalUnit::decode_exact(Bytes::from_static(TEST_NON_IDR_NALU)).unwrap();

    let mut mux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
        expect_video: true,
        expect_audio: false,
        fragment_mode: FragmentMode::EveryKeyframe,
        max_fragment_duration_ns: 0,
        ..Default::default()
    })
    .unwrap();
    let _ = mux
        .push_frame_traced(&MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::from(avcc)),
            layer_id: None,
        })
        .unwrap();

    let mut init_bytes: Option<Bytes> = None;
    let mut segments = Vec::with_capacity(segment_frame_counts.len());
    let mut ts_ns = 0u64;

    for &(frame_count, _w, fps) in segment_frame_counts {
        let step_ns = 1_000_000_000u64 / u64::from(fps.max(1));
        for idx in 0..frame_count {
            let is_key = idx == 0;
            let chunks = mux
                .push_frame_traced(&MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(
                        VideoCodecCommon::AVC,
                        if is_key {
                            FrameType::KeyFrame
                        } else {
                            FrameType::CodedFrames
                        },
                        MediaFrameTimestamp::with_timestamp_nano(ts_ns),
                    ),
                    payload: VideoFrameUnit::H264 {
                        nal_units: vec![if is_key { idr.clone() } else { pframe.clone() }],
                    },
                })
                .unwrap()
                .into_chunks();
            for ch in chunks {
                if ch.is_init {
                    init_bytes = Some(ch.bytes);
                } else {
                    segments.push(ch.bytes);
                }
            }
            ts_ns += step_ns;
        }
    }
    for ch in mux.flush_traced().unwrap() {
        if ch.is_init {
            init_bytes = Some(ch.bytes);
        } else {
            segments.push(ch.bytes);
        }
    }

    (init_bytes.expect("init segment emitted"), segments)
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

    // 3. VOD missing EXT-X-PART under Ordered vs Live:
    let parts_url = Url::parse(&format!("http://{addr}/parts.m3u8")).unwrap();
    {
        let (mut sink, mut rx) = frame_channel(64);
        let cfg = HlsClientConfig {
            session: SessionOptions::ordered(),
            ..Default::default()
        };
        let err = HlsClient::<NativeHttp1Backend>::new(cfg)
            .pull_into_sink(&parts_url, &mut sink)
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
async fn e2e_hls_select_layer_during_inflight_segment_preserves_new_layer_playlist_and_init_order()
{
    use std::sync::{Arc, Mutex};
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        sync::Notify,
    };

    let (init_mp4, segments) = build_video_only_fmp4_segments(&[(5, 640, 30), (5, 640, 30)]);
    let seg_0 = segments[0].clone();
    let seg_1 = segments[1].clone();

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
                    } else if path == "/layers/low/index.m3u8" || path == "/layers/high/index.m3u8"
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
        session: SessionOptions::ordered(),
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
            video_frames += 1;
        }
    }
    assert_eq!(video_frames, 10);
    assert_eq!(rep.segments_fetched, 2);

    let observed = request_log.lock().unwrap().clone();
    assert_eq!(
        observed,
        vec![
            "/master.m3u8",
            "/layers/low/index.m3u8",
            "/layers/low/init.mp4",
            "/layers/low/seg_0.m4s",
            "/layers/high/index.m3u8",
            "/layers/high/init.mp4",
            "/layers/high/seg_1.m4s",
        ]
    );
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
