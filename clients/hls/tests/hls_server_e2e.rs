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
        let srv = HttpServer::try_new(
            listener,
            center.clone(),
            None,
            server_utils::auth::AdmissionService::local_development(),
        )
        .unwrap();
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
