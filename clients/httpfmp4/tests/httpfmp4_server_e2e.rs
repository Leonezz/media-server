//! End-to-end HTTP-fMP4 pull integration tests against `http-server` + `StreamCenter`.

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

async fn run_pull_suite<B: HttpClientBackend>() {
    let env = TestHttpEnv::start().await;
    let sid = StreamIdentifier::new("live".into(), "cam".into()).unwrap();
    let mut pub_handle = env
        .center
        .publish(PublishRequest::new(PublishProtocol::RTMP, sid))
        .await
        .unwrap();
    pub_handle.ignore_control();

    let all_frames = sample_frames();
    for frame in &all_frames[..4] {
        pub_handle.send(frame.clone()).await.unwrap();
    }

    let pull_url = Url::parse(&format!("http://{}/fmp4/v1/live/cam.mp4", env.addr)).unwrap();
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

    tokio::time::sleep(Duration::from_millis(50)).await;
    for frame in &all_frames[4..] {
        pub_handle.send(frame.clone()).await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(80)).await;
    pub_handle.close().await.unwrap();

    let pull_rep = pull_handle.await.unwrap().unwrap();
    assert_eq!(pull_rep.response_head.status, 200);
    assert!(pull_rep.frames_emitted > 0);
    assert!(pull_rep.boxes_received > 0);
    assert!(pull_rep.bytes_received > 0);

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
async fn e2e_native_httpfmp4_pull() {
    run_pull_suite::<NativeHttp1Backend>().await;
}

#[cfg(feature = "hyper-client")]
#[tokio::test]
async fn e2e_hyper_httpfmp4_pull() {
    run_pull_suite::<client_utils::http::hyper_backend::HyperHttpBackend>().await;
}

#[tokio::test]
async fn e2e_httpfmp4_pull_stop_control() {
    let env = TestHttpEnv::start().await;
    let sid = StreamIdentifier::new("live".into(), "stop_test".into()).unwrap();
    let mut pub_handle = env
        .center
        .publish(PublishRequest::new(PublishProtocol::RTMP, sid))
        .await
        .unwrap();
    pub_handle.ignore_control();
    for frame in sample_frames() {
        pub_handle.send(frame).await.unwrap();
    }

    let url_live_pull =
        Url::parse(&format!("http://{}/fmp4/v1/live/stop_test.mp4", env.addr)).unwrap();
    let (mut sink, mut rx) = frame_channel(32);
    let (ctrl_tx, mut ctrl_rx) = mpsc::channel(4);
    let pull_task = tokio::spawn(async move {
        HttpFmp4Client::<NativeHttp1Backend>::default()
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

#[test]
fn demux_engine_reports_box_boundary_across_partial_pushes() {
    use httpfmp4_client::engine::HttpFmp4DemuxEngine;
    use mp4_adapter::live::Fmp4StreamDemuxConfig;

    let mut demux = HttpFmp4DemuxEngine::new(Fmp4StreamDemuxConfig::default());
    assert!(demux.is_at_box_boundary());
    let mut out = Vec::new();
    let mut tap = client_utils::tap::NoopTap;
    // Feed first 6 bytes of a 16-byte `free` box (`00 00 00 10 'f' 'r' 'e' 'e' + 8 zero bytes`)
    let box_bytes = b"\x00\x00\x00\x10free\x00\x00\x00\x00\x00\x00\x00\x00";
    demux
        .push_bytes(
            &box_bytes[..6],
            std::time::Instant::now(),
            &mut tap,
            &mut out,
        )
        .unwrap();
    assert!(!demux.is_at_box_boundary());
    demux
        .push_bytes(
            &box_bytes[6..],
            std::time::Instant::now(),
            &mut tap,
            &mut out,
        )
        .unwrap();
    assert!(demux.is_at_box_boundary());
}

#[tokio::test]
async fn e2e_httpfmp4_hard_cancellation_after_setup_returns_err_cancelled() {
    use client_utils::errors::ClientUtilsError;
    use httpfmp4_client::errors::HttpFmp4ClientError;

    let env = TestHttpEnv::start().await;
    let sid = StreamIdentifier::new("live".into(), "cancel_test".into()).unwrap();
    let mut pub_handle = env
        .center
        .publish(PublishRequest::new(PublishProtocol::RTMP, sid))
        .await
        .unwrap();
    pub_handle.ignore_control();
    for frame in sample_frames() {
        pub_handle.send(frame).await.unwrap();
    }

    let url = Url::parse(&format!("http://{}/fmp4/v1/live/cancel_test.mp4", env.addr)).unwrap();
    let session = SessionOptions::default();
    let token = session.cancellation.clone();
    let cfg = HttpFmp4ClientConfig {
        session,
        ..Default::default()
    };
    let (mut sink, mut rx) = frame_channel(32);
    let pull_task = tokio::spawn(async move {
        HttpFmp4Client::<NativeHttp1Backend>::new(cfg)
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
            Err(HttpFmp4ClientError::ClientUtils(
                ClientUtilsError::Cancelled
            ))
        ),
        "expected Err(Cancelled) on hard CancellationToken after setup, got {res:?}"
    );
    pub_handle.close().await.unwrap();
}

fn six_keyframe_fragments() -> Vec<u8> {
    use mp4_adapter::live::{Fmp4StreamMuxConfig, Fmp4StreamMuxEngine, FragmentMode};

    let sps = NalUnit::decode_exact(Bytes::from_static(TEST_SPS_NALU)).unwrap();
    let pps = NalUnit::decode_exact(Bytes::from_static(TEST_PPS_NALU)).unwrap();
    let avcc = AvcDecoderConfigurationRecord::try_from((
        &Sps::try_from(&sps).unwrap(),
        &Pps::try_from((ChromaFormatIdc::Chroma420, &pps)).unwrap(),
    ))
    .unwrap();
    let idr = NalUnit::decode_exact(Bytes::from_static(TEST_IDR_NALU)).unwrap();

    let mut mux = Fmp4StreamMuxEngine::new(Fmp4StreamMuxConfig {
        expect_video: true,
        expect_audio: false,
        fragment_mode: FragmentMode::EveryKeyframe,
        max_fragment_duration_ns: 0,
        ..Default::default()
    })
    .unwrap();
    let mut valid_wire = Vec::new();
    if let Some(b) = mux
        .push_frame(&MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::from(avcc)),
            layer_id: None,
        })
        .unwrap()
    {
        valid_wire.extend_from_slice(&b);
    }
    for i in 0..6u64 {
        if let Some(b) = mux
            .push_frame(&MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AVC,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_nano(i * 33_333_333),
                ),
                payload: VideoFrameUnit::H264 {
                    nal_units: vec![idr.clone()],
                },
            })
            .unwrap()
        {
            valid_wire.extend_from_slice(&b);
        }
    }
    if let Some(b) = mux.flush().unwrap() {
        valid_wire.extend_from_slice(&b);
    }
    valid_wire
}

#[test]
fn segment_prefix_and_error_are_independent_of_http_chunk_boundaries() {
    use client_utils::tap::{NoopTap, TapSequencer};
    use httpfmp4_client::{
        engine::HttpFmp4DemuxEngine,
        errors::HttpFmp4ClientError,
        segmented::{MediaProgress, SegmentContinuation, TrackInput, TrackResponse},
    };
    use mp4_adapter::errors::Mp4AdapterError;

    let mut wire = six_keyframe_fragments();
    let valid = wire.len();
    wire.extend_from_slice(b"\0\0\0\x04moof");
    let mut baseline = None;
    for step in [wire.len(), valid, valid - 1, valid + 3, 1] {
        let mut demux = HttpFmp4DemuxEngine::new(Default::default());
        let mut progress = MediaProgress::default();
        let mut input = TrackInput {
            track: TrackResponse {
                primary: true,
                require_complete: true,
                continuation: SegmentContinuation::resume(&mut progress),
                demux: &mut demux,
                awaiting_video_keyframe: &mut true,
            },
            sequencer: &mut TapSequencer::new(),
            chunk_counter: None,
        };
        let mut out = Vec::new();
        let result = wire.chunks(step).try_for_each(|bytes| {
            input.push(bytes, std::time::Instant::now(), &mut NoopTap, &mut out)
        });
        assert!(
            matches!(
                result,
                Err(HttpFmp4ClientError::Mp4Adapter(Mp4AdapterError::Format(
                    mp4_formats::errors::Mp4FormatError::InvalidBoxSize {
                        box_type: mp4_formats::fourcc::FourCC::MOOF,
                        size: 4,
                        header_size: 8,
                    }
                )))
            ),
            "step {step}: {result:?}"
        );
        let frames = out
            .iter()
            .map(|item| {
                (
                    item.frame_seq,
                    item.frame.is_sequence_header(),
                    item.frame.get_decode_timestamp_ns(),
                    item.frame.get_presentation_timestamp_ns(),
                )
            })
            .collect::<Vec<_>>();
        assert_eq!(frames.len(), 8);
        assert!(matches!(out[0].frame, MediaFrame::Metadata { .. }));
        assert!(frames[1].1);
        assert!(frames[2..].windows(2).all(|pair| pair[0].2 < pair[1].2));
        assert_eq!(baseline.get_or_insert_with(|| frames.clone()), &frames);
    }
}

#[tokio::test]
async fn e2e_httpfmp4_flushes_accepted_frames_before_eof_truncation_demux_error_or_timeout() {
    use httpfmp4_client::errors::HttpFmp4ClientError;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    // Leave several decoded frames queued behind a slow capacity-1 sink.
    let valid_wire = six_keyframe_fragments();

    #[derive(Clone, Copy, Debug)]
    enum FailureKind {
        EofTruncation,
        MidStreamCorruptBox,
        ReadIdleTimeout,
    }

    for kind in [
        FailureKind::EofTruncation,
        FailureKind::MidStreamCorruptBox,
        FailureKind::ReadIdleTimeout,
    ] {
        let payload = valid_wire.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let mut req = [0u8; 1024];
            let _ = sock.read(&mut req).await.unwrap();
            sock.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: video/mp4\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
            sock.write_all(&payload).await.unwrap();
            match kind {
                FailureKind::EofTruncation => {
                    // 6 bytes of a 32-byte box followed by immediate EOF.
                    sock.write_all(b"\x00\x00\x00\x20mo").await.unwrap();
                }
                FailureKind::MidStreamCorruptBox => {
                    // Invalid ISO BMFF box header with declared size 4 (< 8-byte header).
                    sock.write_all(b"\x00\x00\x00\x04moof\x00\x00\x00\x00")
                        .await
                        .unwrap();
                }
                FailureKind::ReadIdleTimeout => {
                    tokio::time::sleep(Duration::from_millis(300)).await;
                }
            }
        });

        // Capacity-1 channel + slow consumer guarantees remaining accepted frames are still
        // buffered inside DeliveryDriver when EOF truncation / corrupt box / timeout triggers.
        let (mut sink, mut rx) = frame_channel(1);
        let consumer = tokio::spawn(async move {
            let mut video = 0usize;
            while let Some(item) = rx.next().await {
                if matches!(item.frame, MediaFrame::Video { .. }) {
                    video += 1;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            video
        });

        let url = Url::parse(&format!("http://{addr}/live.mp4")).unwrap();
        let cfg = HttpFmp4ClientConfig {
            session: SessionOptions::ordered(),
            read_idle_timeout: Duration::from_millis(80),
            ..Default::default()
        };
        let err = HttpFmp4Client::<NativeHttp1Backend>::new(cfg)
            .pull_into_sink(&url, &mut sink)
            .await
            .unwrap_err();
        drop(sink);
        server.abort();

        match kind {
            FailureKind::EofTruncation => {
                assert!(
                    matches!(err, HttpFmp4ClientError::Mp4Adapter(_)),
                    "expected Mp4Adapter on EOF truncation, got {err:?}"
                );
            }
            FailureKind::MidStreamCorruptBox => {
                assert!(
                    matches!(
                        err,
                        HttpFmp4ClientError::Mp4Adapter(_) | HttpFmp4ClientError::Mp4Format(_)
                    ),
                    "expected MP4 error on corrupt box, got {err:?}"
                );
            }
            FailureKind::ReadIdleTimeout => {
                assert!(
                    matches!(err, HttpFmp4ClientError::ReadIdleTimeout(_)),
                    "expected ReadIdleTimeout, got {err:?}"
                );
            }
        }
        let delivered = consumer.await.unwrap();
        assert_eq!(
            delivered, 6,
            "all 6 accepted video frames must flush before returning {kind:?}"
        );
    }
}
