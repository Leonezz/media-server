//! End-to-end MPEG-DASH and LL-DASH CTE pull integration tests against `http-server` + `StreamCenter`.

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
use dash_client::client::{DashClient, DashClientConfig};
use futures::StreamExt;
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

async fn run_dash_pull_suite<B: HttpClientBackend>(low_latency: bool) {
    let env = TestHttpEnv::start().await;
    let stream_name = if low_latency {
        "cam_dash_ll"
    } else {
        "cam_dash_std"
    };
    let sid = StreamIdentifier::new("live".into(), stream_name.into()).unwrap();
    let mut pub_handle = env
        .center
        .publish(PublishRequest::new(PublishProtocol::RTMP, sid))
        .await
        .unwrap();
    pub_handle.ignore_control();

    let initial = build_frames(&[0, 150, 300, 450]);
    for frame in initial {
        pub_handle.send(frame).await.unwrap();
    }

    let pull_url = Url::parse(&format!(
        "http://{}/dash/v1/live/{stream_name}/manifest.mpd",
        env.addr
    ))
    .unwrap();
    let pull_tap = MemoryTap::new();
    let (mut sink, mut pulled_rx) = frame_channel(64);
    let pull_cfg = DashClientConfig {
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
            DashClient::<B>::new(pull_cfg)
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
    assert!(report.manifests_fetched >= 2);
    assert!(report.segments_fetched > 0);
    if low_latency {
        assert!(report.chunks_received > 0);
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
async fn e2e_native_ll_dash_pull() {
    run_dash_pull_suite::<NativeHttp1Backend>(true).await;
}

#[cfg(feature = "hyper-client")]
#[tokio::test]
async fn e2e_hyper_ll_dash_pull() {
    run_dash_pull_suite::<client_utils::http::hyper_backend::HyperHttpBackend>(true).await;
}

#[tokio::test]
async fn e2e_standard_dash_segment_pull() {
    run_dash_pull_suite::<NativeHttp1Backend>(false).await;
}

#[tokio::test]
async fn e2e_dash_pull_stop_control() {
    let env = TestHttpEnv::start().await;
    let sid = StreamIdentifier::new("live".into(), "stop_dash".into()).unwrap();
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
        "http://{}/dash/v1/live/stop_dash/manifest.mpd",
        env.addr
    ))
    .unwrap();
    let (mut sink, mut rx) = frame_channel(32);
    let (ctrl_tx, mut ctrl_rx) = mpsc::channel(4);
    let pull_task = tokio::spawn(async move {
        DashClient::<NativeHttp1Backend>::default()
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

    // 2. Truncated segment box boundary returns explicit error!
    let trunc_url = Url::parse(&format!(
        "http://{addr}/trunc_manifest.mpd?token=dash_secret"
    ))
    .unwrap();
    let (mut sink2, _rx2) = frame_channel(32);
    let err = DashClient::<NativeHttp1Backend>::default()
        .pull_into_sink(&trunc_url, &mut sink2)
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        dash_client::errors::DashClientError::Mp4Adapter(_)
    ));
}
