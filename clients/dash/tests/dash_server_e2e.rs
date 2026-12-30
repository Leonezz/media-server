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
use mp4_formats::boxes::Av2SampleEntryKind;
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
        Self::start_with_av2_entry(Av2SampleEntryKind::Av02).await
    }

    async fn start_with_av2_entry(av2_entry: Av2SampleEntryKind) -> Self {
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
        .unwrap()
        .with_cmaf_packager_config(
            http_server::sessions::cmaf_packager::CmafPackagerConfig::builder()
                .segmenter(mp4_adapter::cmaf::CmafSegmenterConfig {
                    av2_entry,
                    ..Default::default()
                })
                .build()
                .unwrap(),
        );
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

    // Keep the publication dynamic until the client has actually received
    // its first manifest, even on a heavily loaded executor.
    tokio::time::timeout(Duration::from_secs(6), async {
        while !pull_tap.snapshot().iter().any(|(_, ev)| {
            matches!(
                ev,
                TapEvent::Signaling(TapSignalingEvent::HttpRawHead {
                    direction: TapDir::Rx,
                    status_code: Some(200),
                    ..
                })
            )
        }) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("initial dynamic MPD");
    let mut collected = Vec::new();
    if low_latency {
        // Neither response can reach EOF before we publish the 600 ms IDR.
        // Each rendition must deliver its first part while both remain open.
        tokio::time::timeout(Duration::from_secs(5), async {
            let (mut video, mut audio) = (false, false);
            while !(video && audio) {
                let item = pulled_rx.next().await.expect("both live renditions");
                assert_eq!(item.frame_seq, collected.len() as u64);
                video |= matches!(item.frame, MediaFrame::Video { .. });
                audio |= matches!(item.frame, MediaFrame::Audio { .. });
                collected.push(item.frame);
            }
        })
        .await
        .expect("audio and video before the first LL-DASH segment closes");
    }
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

#[path = "../../httpfmp4/tests/fixtures/av2_manifest.rs"]
mod av2_manifest;

#[tokio::test]
async fn e2e_av2_dash_standard_and_low_latency() {
    av2_dash(Av2SampleEntryKind::Av02).await;
}

#[tokio::test]
async fn e2e_av2_dash_au02_header_change_standard_and_low_latency() {
    av2_dash(Av2SampleEntryKind::Au02).await;
}

async fn av2_dash(entry: Av2SampleEntryKind) {
    for low_latency in [false, true] {
        let report = av2_manifest::round_trip(
            client_utils::tap::ManifestKind::DashMpd,
            entry,
            |url, tap, mut sink| async move {
                DashClient::<NativeHttp1Backend>::new(DashClientConfig {
                    low_latency,
                    session: SessionOptions::ordered(),
                    ..Default::default()
                })
                .with_tap(tap)
                .pull_into_sink(&url, &mut sink)
                .await
                .unwrap()
            },
        )
        .await;
        assert!(report.manifests_fetched >= 1 && report.segments_fetched > 0);
        assert_eq!(report.segments_skipped, 0);
        if low_latency {
            assert!(report.chunks_received > 0);
        }
    }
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

    tokio::time::timeout(Duration::from_secs(3), async {
        let (mut video, mut audio) = (false, false);
        while !(video && audio) {
            let frame = rx.next().await.expect("open live segment").frame;
            video |= matches!(frame, MediaFrame::Video { .. });
            audio |= matches!(frame, MediaFrame::Audio { .. });
        }
    })
    .await
    .expect("both live tracks before Stop");

    ctrl_tx.send(ClientControl::Stop).await.unwrap();
    let rep = tokio::time::timeout(Duration::from_secs(3), pull_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(rep.frames_emitted > 0);
    assert_eq!(
        rep.segments_fetched, 0,
        "Stop must not commit open responses"
    );
    assert!(rep.chunks_received >= 2);
    pub_handle.close().await.unwrap();
}

fn build_video_only_dash_segments(segment_frame_counts: &[(usize, u32)]) -> (Bytes, Vec<Bytes>) {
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

    for &(frame_count, fps) in segment_frame_counts {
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
    (init_bytes.expect("init emitted"), segments)
}

#[path = "dash_server_e2e/delivery.rs"]
mod delivery;

#[path = "dash_server_e2e/layers.rs"]
mod layers;

#[path = "dash_server_e2e/recovery.rs"]
mod recovery;
