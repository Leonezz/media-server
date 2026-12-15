//! End-to-end CMAF ingest push (`cmaf-client`) + HTTP-fMP4 pull (`httpfmp4-client`) integration tests.

use std::{net::SocketAddr, time::Duration};

use client_utils::{
    http::{HttpClientBackend, native::NativeHttp1Backend},
    sink::{ClientControl, SessionOptions, frame_channel},
    tap::{
        MemoryTap, TapDir, TapEvent, TapHandshakeEvent, TapQosEvent, TapSignalingEvent,
        TapTransportKind,
    },
};
use cmaf_client::{
    client::{CmafClient, CmafClientConfig},
    errors::CmafClientError,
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
use http_server::server::HttpServer;
use httpfmp4_client::client::{HttpFmp4Client, HttpFmp4ClientConfig};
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

fn sample_frames() -> Vec<MediaFrame> {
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

    vec![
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
        MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::KeyFrame,
                MediaFrameTimestamp::with_timestamp_nano(0),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![idr.clone()],
            },
        },
        MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::OPUS,
                FrameType::KeyFrame,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                0,
            ),
            payload: Bytes::from_static(&[0xF8, 0xFF, 0xFE, 0x01]),
        },
        MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::CodedFrames,
                MediaFrameTimestamp::with_timestamp_nano(33_333_333),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![pframe],
            },
        },
        MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::KeyFrame,
                MediaFrameTimestamp::with_timestamp_nano(66_666_667),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![idr],
            },
        },
    ]
}

async fn run_cmaf_push_and_httpfmp4_pull_suite<B: HttpClientBackend>() {
    let env = TestHttpEnv::start().await;
    let ingest_url = Url::parse(&format!("http://{}/cmaf/v1/live/cam", env.addr)).unwrap();
    let pull_url = Url::parse(&format!("http://{}/fmp4/v1/live/cam.mp4", env.addr)).unwrap();

    let (frame_tx, mut frame_rx) = mpsc::channel::<MediaFrame>(32);
    let push_tap = MemoryTap::new();
    let push_handle = tokio::spawn({
        let url = ingest_url.clone();
        let tap = push_tap.clone();
        async move {
            CmafClient::<B>::new(CmafClientConfig::default())
                .with_tap(tap)
                .push(&url, &mut frame_rx, None)
                .await
        }
    });

    let all_frames = sample_frames();
    for frame in &all_frames[..4] {
        frame_tx.send(frame.clone()).await.unwrap();
    }

    let sid = StreamIdentifier::new("live".into(), "cam".into()).unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        if env.center.describe(&sid).await.is_ok() {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let pull_tap = MemoryTap::new();
    let (mut sink, mut pulled_rx) = frame_channel(32);
    let pull_cfg = HttpFmp4ClientConfig {
        session: SessionOptions {
            delivery: DeliveryPolicy::Ordered {
                limits: QueueLimits::new(128, 4 * 1024 * 1024, Duration::from_secs(5)).unwrap(),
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
            HttpFmp4Client::<B>::new(pull_cfg)
                .with_tap(tap)
                .pull_into_sink(&url, &mut sink)
                .await
        }
    });

    for frame in &all_frames[4..] {
        frame_tx.send(frame.clone()).await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(80)).await;
    drop(frame_tx);

    let push_rep = push_handle.await.unwrap().unwrap();
    assert_eq!(push_rep.response_head.status, 200);
    assert_eq!(push_rep.frames_published, 4);
    assert!(push_rep.bytes_sent > 0);

    let pull_rep = pull_handle.await.unwrap().unwrap();
    assert_eq!(pull_rep.response_head.status, 200);
    assert!(pull_rep.frames_emitted > 0);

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

    let push_events = push_tap.snapshot();
    assert!(push_events.iter().any(|(_, ev)| matches!(
        ev,
        TapEvent::TransportUnit {
            direction: TapDir::Tx,
            kind: TapTransportKind::IsobmffBox { .. },
            ..
        }
    )));
    let pull_events = pull_tap.snapshot();
    assert!(pull_events.iter().any(|(_, ev)| matches!(
        ev,
        TapEvent::Handshake(TapHandshakeEvent::TcpConnected { .. })
    )));
    assert!(pull_events.iter().any(|(_, ev)| matches!(
        ev,
        TapEvent::Signaling(TapSignalingEvent::HttpRawHead { .. })
    )));
    assert!(pull_events.iter().any(|(_, ev)| matches!(
        ev,
        TapEvent::TransportUnit {
            direction: TapDir::Rx,
            kind: TapTransportKind::IsobmffBox { .. },
            ..
        }
    )));
    assert!(
        pull_events
            .iter()
            .any(|(_, ev)| matches!(ev, TapEvent::Qos(TapQosEvent::FrameLineage { .. })))
    );
}

#[tokio::test]
async fn e2e_native_cmaf_push_and_httpfmp4_pull() {
    run_cmaf_push_and_httpfmp4_pull_suite::<NativeHttp1Backend>().await;
}

#[cfg(feature = "hyper-client")]
#[tokio::test]
async fn e2e_hyper_cmaf_push_and_httpfmp4_pull() {
    run_cmaf_push_and_httpfmp4_pull_suite::<client_utils::http::hyper_backend::HyperHttpBackend>()
        .await;
}

async fn run_cmaf_conflict_409_stop_and_cancel_suite<B: HttpClientBackend>() {
    let env = TestHttpEnv::start().await;
    let sid = StreamIdentifier::new("live".into(), "taken".into()).unwrap();
    let _active = env
        .center
        .publish(PublishRequest::new(PublishProtocol::RTMP, sid))
        .await
        .unwrap();

    let ingest_url = Url::parse(&format!("http://{}/cmaf/v1/live/taken", env.addr)).unwrap();
    let (frame_tx, mut frame_rx) = mpsc::channel::<MediaFrame>(16);
    for frame in sample_frames() {
        frame_tx.send(frame).await.unwrap();
    }
    drop(frame_tx);

    let err = CmafClient::<B>::default()
        .push(&ingest_url, &mut frame_rx, None)
        .await
        .unwrap_err();
    assert!(
        matches!(err, CmafClientError::UnexpectedHttpStatus { status: 409 }),
        "expected HTTP 409 Conflict, got {err:?}"
    );

    // Verify Stop control on active CMAF push terminates promptly with 200 OK.
    let (live_tx, mut live_rx) = mpsc::channel::<MediaFrame>(16);
    let url_live_push = Url::parse(&format!("http://{}/cmaf/v1/live/stop_push", env.addr)).unwrap();
    let (ctrl_tx, mut ctrl_rx) = mpsc::channel(4);
    let push_task = tokio::spawn(async move {
        CmafClient::<B>::default()
            .push(&url_live_push, &mut live_rx, Some(&mut ctrl_rx))
            .await
    });
    for frame in sample_frames() {
        live_tx.send(frame).await.unwrap();
    }
    let stop_sid = StreamIdentifier::new("live".into(), "stop_push".into()).unwrap();
    while env.center.describe(&stop_sid).await.is_err() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    ctrl_tx.send(ClientControl::Stop).await.unwrap();
    let rep = tokio::time::timeout(Duration::from_secs(3), push_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(rep.response_head.status, 200);
    assert!(rep.bytes_sent > 0);

    // Verify hard cancellation (`session.cancellation`) exits immediately with `ClientUtilsError::Cancelled`.
    let (cancel_tx, mut cancel_rx) = mpsc::channel::<MediaFrame>(16);
    let url_cancel = Url::parse(&format!("http://{}/cmaf/v1/live/cancel_push", env.addr)).unwrap();
    let token = tokio_util::sync::CancellationToken::new();
    let cfg = CmafClientConfig {
        session: SessionOptions {
            cancellation: token.clone(),
            ..Default::default()
        },
        ..Default::default()
    };
    let cancel_task = tokio::spawn(async move {
        CmafClient::<B>::new(cfg)
            .push(&url_cancel, &mut cancel_rx, None)
            .await
    });
    for frame in sample_frames() {
        cancel_tx.send(frame).await.unwrap();
    }
    let cancel_sid = StreamIdentifier::new("live".into(), "cancel_push".into()).unwrap();
    while env.center.describe(&cancel_sid).await.is_err() {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    token.cancel();
    let cancel_err = tokio::time::timeout(Duration::from_millis(500), cancel_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(matches!(
        cancel_err,
        CmafClientError::ClientUtils(client_utils::errors::ClientUtilsError::Cancelled)
    ));
}

#[tokio::test]
async fn e2e_cmaf_conflict_409_and_stop_control_native() {
    run_cmaf_conflict_409_stop_and_cancel_suite::<NativeHttp1Backend>().await;
}

#[cfg(feature = "hyper-client")]
#[tokio::test]
async fn e2e_cmaf_conflict_409_and_stop_control_hyper() {
    run_cmaf_conflict_409_stop_and_cancel_suite::<
        client_utils::http::hyper_backend::HyperHttpBackend,
    >()
    .await;
}
