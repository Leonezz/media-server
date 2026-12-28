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
use mp4_formats::{
    boxes::{Av2SampleEntryKind, MovieBox},
    fourcc::FourCC,
};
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

const AV2_IVF: &[u8] = include_bytes!("../../../analyzer/inputs/tests/svt-av2.ivf");

fn av2_source() -> Vec<MediaFrame> {
    use codec_av2::{assembly::Av2TemporalAssembler, obu::Av2ObuStream};
    let mut frames = Vec::new();
    // The second IVF record contains two dependent TUs. The source
    // sequence is signalled once, in the first TU.
    let mut assembler = Av2TemporalAssembler::default();
    for (i, (mut offset, end)) in [(44, 286), (298, 530), (530, 551)].into_iter().enumerate() {
        for obu in Av2ObuStream::decode_exact(&AV2_IVF[offset..end])
            .unwrap()
            .obus
        {
            let len = obu.encoded_len();
            assert!(assembler.push(offset, obu).unwrap().is_none());
            offset += len;
        }
        let unit = assembler.finish().unwrap().unwrap();
        if i == 0 {
            frames.push(MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(VideoConfig::from(unit.config().unwrap().clone())),
                layer_id: None,
            });
        }
        frames.push(MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AV2,
                if i == 0 {
                    FrameType::KeyFrame
                } else {
                    FrameType::CodedFrames
                },
                MediaFrameTimestamp::new([0, 80, 40][i] * 1_000_000, i as u64 * 40_000_000)
                    .with_decode_duration_ns(std::num::NonZeroU64::new(
                        [40, 40, 10][i] * 1_000_000,
                    )),
            ),
            payload: VideoFrameUnit::Av2 {
                unit: Box::new(unit),
            },
        });
    }
    frames
}

fn av2_client<B: HttpClientBackend>(entry: Av2SampleEntryKind) -> CmafClient<B> {
    let mut config = CmafClientConfig::default();
    config.mux.expect_audio = false;
    config.mux.av2_entry = entry;
    CmafClient::new(config)
}

fn verify_av2_upload(tap: &MemoryTap, entry: Av2SampleEntryKind) {
    let events = tap.snapshot();
    let first_box = |wanted| {
        events
            .iter()
            .find_map(|(_, event)| match event {
                TapEvent::TransportUnit {
                    id,
                    direction: TapDir::Tx,
                    kind: TapTransportKind::IsobmffBox { box_type, .. },
                    payload,
                } if FourCC::new(*box_type) == wanted => Some((*id, payload.slice(8..))),
                _ => None,
            })
            .unwrap()
    };
    let (moov, bytes) = first_box(FourCC::MOOV);
    let movie = MovieBox::decode_exact(bytes).unwrap();
    let entries = &movie.tracks[0].mdia.minf.stbl.stsd.entries;
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].format(), entry.fourcc());
    let (mdat, payload) = first_box(FourCC::MDAT);
    let mut sources = vec![first_box(FourCC::FTYP).0, moov];
    let expected = match entry {
        Av2SampleEntryKind::Av02 => &AV2_IVF[68..286],
        Av2SampleEntryKind::Au02 => {
            sources.extend([first_box(FourCC::MOOF).0, mdat]);
            &AV2_IVF[46..286]
        }
    };
    assert_eq!(payload.as_ref(), expected);
    assert!(events.iter().any(|(_, event)| matches!(
        event,
        TapEvent::Qos(TapQosEvent::FrameLineage { frame_seq: 0, units, .. })
        if units.as_slice() == sources
    )));
}

async fn av2_ingest_and_pull<B: HttpClientBackend>(entry: Av2SampleEntryKind) {
    use client_utils::tap::TapFrameSource;
    use media_core::sample::SamplePayload;
    use wire_codec::WireEncode;

    let samples = [&AV2_IVF[68..286], &AV2_IVF[300..530], &AV2_IVF[532..551]];
    let env = TestHttpEnv::start().await;
    let ingest = Url::parse(&format!("http://{}/cmaf/v1/live/av2", env.addr)).unwrap();
    let pull = Url::parse(&format!("http://{}/fmp4/v1/live/av2.mp4", env.addr)).unwrap();
    let (tx, mut rx) = mpsc::channel(8);
    let upload_tap = MemoryTap::new();
    let client = av2_client::<B>(entry).with_tap(upload_tap.clone());
    let upload = tokio::spawn(async move { client.push(&ingest, &mut rx, None).await });
    let mut frames = av2_source();
    let last = frames.pop().unwrap();
    for frame in frames {
        tx.send(frame).await.unwrap();
    }
    let mut tail = Some((tx, last));
    let sid = StreamIdentifier::new("live".into(), "av2".into()).unwrap();
    while env.center.describe(&sid).await.is_err() {
        assert!(
            !upload.is_finished(),
            "AV2 upload stopped before publication"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let tap = MemoryTap::new();
    let (mut sink, mut received) = frame_channel(16);
    let download = tokio::spawn({
        let tap = tap.clone();
        async move {
            HttpFmp4Client::<B>::default()
                .with_tap(tap)
                .pull_into_sink(&pull, &mut sink)
                .await
        }
    });
    let mut delivered = Vec::new();
    let mut active = None;
    let mut previous = None;
    while let Some(item) = received.next().await {
        match item.frame {
            MediaFrame::VideoConfig { config, .. } => {
                let VideoConfig::Av2(config) = *config else {
                    panic!()
                };
                assert!(active.is_none() && config.sequence_is_external());
                active = Some(config);
            }
            MediaFrame::Video {
                frame_info,
                payload: VideoFrameUnit::Av2 { unit },
            } => {
                assert!(
                    unit.config()
                        .unwrap()
                        .same_decoder_config(active.as_ref().unwrap())
                );
                assert_eq!(unit.display_size(), Some((128, 96)));
                assert_eq!(unit.is_closed_random_access(), delivered.is_empty());
                assert_eq!(unit.obus().len(), 1);
                assert_eq!(
                    unit.obus()[0].obu.encode_to_bytes().unwrap().as_ref(),
                    samples[delivered.len()]
                );
                if let Some(before) = &previous {
                    assert!(unit.follows(before));
                }
                previous = Some(unit.position());
                delivered.push((
                    frame_info.timestamp.dts(),
                    frame_info.timestamp.pts(),
                    frame_info.timestamp.decode_duration_ns().unwrap().get(),
                ));
                if let Some((tx, last)) = tail.take() {
                    // Close the upstream as soon as the final TU is queued,
                    // while the downstream still has to drain both muxers.
                    tx.send(last).await.unwrap();
                }
            }
            MediaFrame::Metadata { .. } => {}
            _ => panic!("unexpected track"),
        }
    }
    let sent = upload.await.unwrap().unwrap();
    assert_eq!((sent.response_head.status, sent.frames_published), (200, 3));
    verify_av2_upload(&upload_tap, entry);
    // The downstream continuous fMP4 mux has an independent default av02 binding.
    let report = download.await.unwrap().unwrap();
    assert_eq!(report.response_head.status, 200);
    assert_eq!(
        report.file_info.unwrap().video_codec,
        Some(VideoCodecCommon::AV2)
    );
    assert_eq!(
        delivered,
        [
            (0, 0, 40_000_000),
            (40_000_000, 80_000_000, 40_000_000),
            (80_000_000, 40_000_000, 10_000_000)
        ]
    );
    let events = tap.snapshot();
    let sources: Vec<_> = events
        .iter()
        .filter_map(|(_, event)| match event {
            TapEvent::Qos(TapQosEvent::FrameLineage {
                source: Some(TapFrameSource::IsoBmff(source)),
                ..
            }) => Some(&source.sample.payload),
            _ => None,
        })
        .collect();
    assert!(matches!(sources.as_slice(), [
        SamplePayload::Description(span), SamplePayload::Data { .. },
        SamplePayload::Data { .. }, SamplePayload::Data { .. },
    ] if span.size == 24));
}

#[tokio::test]
async fn av2_changed_sequence_finishes_and_releases_the_original_publication() {
    async fn replace<B: HttpClientBackend>() {
        use mp4_adapter::errors::Mp4AdapterError;
        let env = TestHttpEnv::start().await;
        let url = Url::parse(&format!("http://{}/cmaf/v1/live/av2", env.addr)).unwrap();
        let (tx, mut rx) = mpsc::channel(8);
        for frame in av2_source() {
            tx.send(frame).await.unwrap();
        }
        let gray = include_bytes!("../../../codec/av2/tests/data/gray.obu");
        let VideoFrameUnit::Av2 { unit } =
            codec_common::video::reader::parse_to_nal_units(gray, VideoCodecCommon::AV2, None)
                .unwrap()
        else {
            panic!()
        };
        tx.send(MediaFrame::VideoConfig {
            timestamp_nano: 120_000_000,
            config: Box::new(VideoConfig::from(unit.config().unwrap().clone())),
            layer_id: None,
        })
        .await
        .unwrap();
        // Keep the input open. The new configuration must finish the
        // committed prefix and await the server's response before returning.
        let error = av2_client::<B>(Av2SampleEntryKind::Av02)
            .push(&url, &mut rx, None)
            .await
            .unwrap_err();
        assert!(matches!(
            error,
            CmafClientError::Mp4Adapter(Mp4AdapterError::VideoConfigurationChanged)
        ));
        let sid = StreamIdentifier::new("live".into(), "av2".into()).unwrap();
        let next = env
            .center
            .publish(PublishRequest::new(PublishProtocol::RTSP, sid))
            .await
            .unwrap();
        next.close().await.unwrap();
    }

    tokio::time::timeout(Duration::from_secs(10), async {
        replace::<NativeHttp1Backend>().await;
        #[cfg(feature = "hyper-client")]
        replace::<client_utils::http::hyper_backend::HyperHttpBackend>().await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn native_av2_cmaf_push_and_httpfmp4_pull() {
    for entry in [Av2SampleEntryKind::Av02, Av2SampleEntryKind::Au02] {
        tokio::time::timeout(
            Duration::from_secs(10),
            av2_ingest_and_pull::<NativeHttp1Backend>(entry),
        )
        .await
        .unwrap();
    }
}

#[cfg(feature = "hyper-client")]
#[tokio::test]
async fn hyper_av2_cmaf_push_and_httpfmp4_pull() {
    for entry in [Av2SampleEntryKind::Av02, Av2SampleEntryKind::Au02] {
        tokio::time::timeout(
            Duration::from_secs(10),
            av2_ingest_and_pull::<client_utils::http::hyper_backend::HyperHttpBackend>(entry),
        )
        .await
        .unwrap();
    }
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

fn many_sample_frames(video_count: usize) -> Vec<MediaFrame> {
    let mut frames = sample_frames();
    frames.truncate(2); // keep VideoConfig + AudioConfig
    let idr = NalUnit::decode_exact(Bytes::from_static(TEST_IDR_NALU)).unwrap();
    let pframe = NalUnit::decode_exact(Bytes::from_static(TEST_NON_IDR_NALU)).unwrap();
    for i in 0..video_count {
        let is_key = i % 10 == 0;
        frames.push(MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                if is_key {
                    FrameType::KeyFrame
                } else {
                    FrameType::CodedFrames
                },
                MediaFrameTimestamp::with_timestamp_nano((i as u64) * 33_333_333),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![if is_key { idr.clone() } else { pframe.clone() }],
            },
        });
    }
    frames
}

async fn read_http_head(sock: &mut tokio::net::TcpStream) -> (Vec<u8>, Vec<u8>) {
    use tokio::io::AsyncReadExt;
    let mut buf = Vec::new();
    loop {
        let mut tmp = [0u8; 1024];
        let n = sock.read(&mut tmp).await.unwrap();
        assert!(n > 0, "unexpected EOF reading request headers");
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let rem = buf.split_off(pos + 4);
            return (buf, rem);
        }
    }
}

async fn read_one_http_chunk(sock: &mut tokio::net::TcpStream, buf: &mut Vec<u8>) -> Option<usize> {
    use tokio::io::AsyncReadExt;
    loop {
        if let Some(crlf) = buf.windows(2).position(|w| w == b"\r\n") {
            let line = std::str::from_utf8(&buf[..crlf]).unwrap();
            let hex = line.split(';').next().unwrap().trim();
            let size = usize::from_str_radix(hex, 16).unwrap();
            let needed = crlf + 2 + size + 2;
            if buf.len() >= needed {
                assert_eq!(&buf[crlf + 2 + size..needed], b"\r\n");
                buf.drain(..needed);
                return (size > 0).then_some(size);
            }
        }
        let mut tmp = [0u8; 4096];
        let n = sock.read(&mut tmp).await.unwrap();
        assert!(n > 0, "unexpected EOF reading chunked upload body");
        buf.extend_from_slice(&tmp[..n]);
    }
}

async fn stop_interrupts_stalled_upload<B: HttpClientBackend>(block_write: bool) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = Url::parse(&format!(
        "http://{}/cmaf/v1/live/s",
        listener.local_addr().unwrap()
    ))
    .unwrap();
    let (tx, mut rx) = mpsc::channel(16);
    let mut frames = many_sample_frames(8);
    if block_write {
        let sample = Bytes::from(vec![0x55; 3 * 1024 * 1024]);
        for frame in &mut frames {
            if let MediaFrame::Video {
                payload: VideoFrameUnit::H264 { nal_units },
                ..
            } = frame
            {
                nal_units[0].body = sample.clone();
            }
        }
    }
    for frame in frames {
        tx.send(frame).await.unwrap();
    }
    // Keep the source open for the blocked-write case, so EOF cannot
    // start the final response wait before we send Stop.
    let _open_source = block_write.then_some(tx);
    let (ctrl, mut controls) = mpsc::channel(1);
    let task = tokio::spawn(async move {
        CmafClient::<B>::default()
            .push(&url, &mut rx, Some(&mut controls))
            .await
    });
    let (mut socket, _) = listener.accept().await.unwrap();
    let (_, mut buf) = read_http_head(&mut socket).await;
    socket
        .write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
        .await
        .unwrap();
    if block_write {
        // Wait until the first large mdat is in flight, then stop reading.
        socket.read_exact(&mut [0; 16 * 1024]).await.unwrap();
    } else {
        while read_one_http_chunk(&mut socket, &mut buf).await.is_some() {}
    }
    ctrl.send(ClientControl::Stop).await.unwrap();
    let error = tokio::time::timeout(Duration::from_secs(3), task)
        .await
        .expect("Stop should interrupt a stalled upload")
        .unwrap()
        .unwrap_err();
    assert!(
        matches!(
            error,
            CmafClientError::ClientUtils(client_utils::errors::ClientUtilsError::Cancelled)
        ),
        "{error:?}"
    );
}

#[tokio::test]
async fn native_stop_interrupts_write_and_final_response_wait() {
    for blocked in [true, false] {
        stop_interrupts_stalled_upload::<NativeHttp1Backend>(blocked).await;
    }
}

#[cfg(feature = "hyper-client")]
#[tokio::test]
async fn hyper_stop_interrupts_write_and_final_response_wait() {
    for blocked in [true, false] {
        stop_interrupts_stalled_upload::<client_utils::http::hyper_backend::HyperHttpBackend>(
            blocked,
        )
        .await;
    }
}

async fn run_cmaf_early_2xx_and_completion_suite<B: HttpClientBackend>() {
    use std::sync::Arc;
    use tokio::{io::AsyncWriteExt, sync::Notify};

    let all_frames = many_sample_frames(30);

    // Timing A: Server responds 200 OK / 204 No Content immediately on headers (0 body bytes).
    for status in [200u16, 204u16] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let (_head, rem) = read_http_head(&mut sock).await;
            let resp = if status == 204 {
                "HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n"
            } else {
                "HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
            };
            sock.write_all(resp.as_bytes()).await.unwrap();
            let _ = sock.shutdown().await;
            rem.len()
        });

        let (tx, mut rx) = mpsc::channel::<MediaFrame>(64);
        for f in &all_frames {
            tx.send(f.clone()).await.unwrap();
        }
        drop(tx);

        let url = Url::parse(&format!("http://{addr}/cmaf/v1/live/early_{status}")).unwrap();
        let err = CmafClient::<B>::default()
            .push(&url, &mut rx, None)
            .await
            .unwrap_err();
        assert!(
            matches!(
                err,
                CmafClientError::EarlyServerResponse {
                    status: s,
                    bytes_sent: 0
                } if s == status
            ),
            "expected EarlyServerResponse({status}, 0), got {err:?}"
        );
        let body_received = server.await.unwrap();
        assert_eq!(body_received, 0);
        // Stopped before consuming the media source!
        assert_eq!(rx.len(), all_frames.len());
    }

    // Timing B: Server sends 100 Continue, reads chunk #1, then responds 200 OK mid-transfer.
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let replied = Arc::new(Notify::new());
        let replied_srv = replied.clone();
        let server = tokio::spawn(async move {
            use tokio::io::AsyncReadExt;
            let (mut sock, _) = listener.accept().await.unwrap();
            let (_head, mut rem) = read_http_head(&mut sock).await;
            sock.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
                .await
                .unwrap();
            let first_chunk_bytes = read_one_http_chunk(&mut sock, &mut rem)
                .await
                .expect("expected first non-empty media chunk");
            sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            let _ = sock.shutdown().await;
            replied_srv.notify_one();

            // Drain until the client observes the early 200 OK and closes its write half,
            // preventing a kernel TCP RST while counting any chunk already in flight.
            let mut tmp = [0u8; 4096];
            while let Ok(n) = sock.read(&mut tmp).await {
                if n == 0 {
                    break;
                }
                rem.extend_from_slice(&tmp[..n]);
            }
            let mut total_received = first_chunk_bytes as u64;
            while let Some(crlf) = rem.windows(2).position(|w| w == b"\r\n") {
                let Ok(line) = std::str::from_utf8(&rem[..crlf]) else {
                    break;
                };
                let hex = line.split(';').next().unwrap_or("").trim();
                let Ok(size) = usize::from_str_radix(hex, 16) else {
                    break;
                };
                let needed = crlf + 2 + size + 2;
                if rem.len() < needed {
                    break;
                }
                rem.drain(..needed);
                if size == 0 {
                    break;
                }
                total_received += size as u64;
            }
            (first_chunk_bytes as u64, total_received)
        });

        let (tx, mut rx) = mpsc::channel::<MediaFrame>(64);
        // Feed configs + 1st video keyframe so chunk #1 is emitted & flushed.
        for f in &all_frames[..3] {
            tx.send(f.clone()).await.unwrap();
        }
        let url = Url::parse(&format!("http://{addr}/cmaf/v1/live/mid_200")).unwrap();
        let push_task =
            tokio::spawn(async move { CmafClient::<B>::default().push(&url, &mut rx, None).await });

        replied.notified().await;
        // Feed remaining frames if client hasn't already exited via `wait_early_response()`.
        let mut unaccepted_or_unread = 0usize;
        for f in &all_frames[3..] {
            if tx.send(f.clone()).await.is_err() {
                unaccepted_or_unread += 1;
            }
        }

        let err = tokio::time::timeout(Duration::from_secs(3), push_task)
            .await
            .unwrap()
            .unwrap()
            .unwrap_err();
        let (server_chunk1, server_received) = server.await.unwrap();
        match err {
            CmafClientError::EarlyServerResponse {
                status: 200,
                bytes_sent,
            } => {
                assert!(bytes_sent >= server_chunk1);
                assert_eq!(bytes_sent, server_received);
            }
            other => panic!("expected mid-transfer EarlyServerResponse(200), got {other:?}"),
        }
        // Remaining frames were NOT all consumed (either push_task dropped rx immediately via
        // `wait_early_response` or left frames unread before closing).
        assert!(
            unaccepted_or_unread > 0 || tx.is_closed(),
            "client must abort early without consuming full stream to EOF"
        );
    }

    // Timing C: Server sends 100 Continue, reads full chunked body to `0\r\n\r\n`, responds 200 OK.
    {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut sock, _) = listener.accept().await.unwrap();
            let (_head, mut rem) = read_http_head(&mut sock).await;
            sock.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")
                .await
                .unwrap();
            let mut total_payload = 0u64;
            while let Some(sz) = read_one_http_chunk(&mut sock, &mut rem).await {
                total_payload += sz as u64;
            }
            sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            let _ = sock.shutdown().await;
            total_payload
        });

        let (tx, mut rx) = mpsc::channel::<MediaFrame>(64);
        for f in &all_frames {
            tx.send(f.clone()).await.unwrap();
        }
        drop(tx);

        let url = Url::parse(&format!("http://{addr}/cmaf/v1/live/full_200")).unwrap();
        let report = CmafClient::<B>::default()
            .push(&url, &mut rx, None)
            .await
            .unwrap();
        let server_total = server.await.unwrap();
        assert_eq!(report.response_head.status, 200);
        assert_eq!(report.frames_published, 30);
        assert_eq!(report.bytes_sent, server_total);
        assert_eq!(report.bytes_muxed, server_total);
    }
}

#[tokio::test]
async fn e2e_cmaf_early_2xx_and_completion_native() {
    run_cmaf_early_2xx_and_completion_suite::<NativeHttp1Backend>().await;
}

#[cfg(feature = "hyper-client")]
#[tokio::test]
async fn e2e_cmaf_early_2xx_and_completion_hyper() {
    run_cmaf_early_2xx_and_completion_suite::<client_utils::http::hyper_backend::HyperHttpBackend>(
    )
    .await;
}

async fn finish_committed_prefix<B: HttpClientBackend>(
    response: &[u8],
) -> (CmafClientError, usize) {
    use tokio::io::AsyncWriteExt;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let url = Url::parse(&format!("http://{addr}/cmaf/v1/live/change")).unwrap();
    let client = CmafClient::<B>::new(CmafClientConfig {
        mux: mp4_adapter::live::Fmp4StreamMuxConfig {
            max_pending_frames: 1,
            ..Default::default()
        },
        ..Default::default()
    });
    let frames = sample_frames();
    let (tx, mut rx) = mpsc::channel(4);
    // Commit video, then introduce the audio configuration with the input
    // still open. The receiver must observe the terminating chunk first.
    for i in [0, 2, 4, 1] {
        tx.send(frames[i].clone()).await.unwrap();
    }
    let mut task = Box::pin(client.push(&url, &mut rx, None));
    let peer = async {
        let (mut socket, _) = listener.accept().await.unwrap();
        let (_, mut body) = read_http_head(&mut socket).await;
        let mut total = 0;
        while let Some(count) = read_one_http_chunk(&mut socket, &mut body).await {
            total += count;
        }
        assert!(total > 0);
        (socket, total)
    };
    let (mut socket, total) = tokio::select! {
        result = &mut task => panic!("returned before final response: {result:?}"),
        socket = peer => socket,
    };
    socket.write_all(response).await.unwrap();
    (task.await.unwrap_err(), total)
}

async fn reconfiguration_finishes_the_committed_prefix<B: HttpClientBackend>() {
    use mp4_adapter::errors::Mp4AdapterError;
    use yams_diagnostics::{Diagnostic, DiagnosticReport};

    let (accepted, _) =
        finish_committed_prefix::<B>(b"HTTP/1.1 204 No Content\r\nConnection: close\r\n\r\n").await;
    assert!(matches!(
        accepted,
        CmafClientError::Mp4Adapter(Mp4AdapterError::AudioConfigurationChanged)
    ));

    for status in [403, 503] {
        let response =
            format!("HTTP/1.1 {status} Rejected\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        let (error, received) = finish_committed_prefix::<B>(response.as_bytes()).await;
        assert!(matches!(
            &error,
            CmafClientError::FinishAfterChange {
                change: Mp4AdapterError::AudioConfigurationChanged,
                ..
            }
        ));
        assert!(matches!(
            error.upload_failure(),
            CmafClientError::UnexpectedHttpStatus { status: actual } if *actual == status
        ));
        let report =
            DiagnosticReport::capture(&error).with_fallback(error.diagnostic_or("client.cmaf"));
        assert_eq!(report.code(), "http.status");
        let text = report.to_string();
        assert!(text.contains(&format!("status={status}")), "{text}");
        assert!(
            text.contains("trigger=mp4.audio_configuration_changed"),
            "{text}"
        );
        assert!(
            text.contains("cmaf.finish") && text.contains(&format!("bytes_sent={received} ")),
            "{text}"
        );
    }
}

#[tokio::test]
async fn new_track_drains_and_awaits_the_ingest_response() {
    tokio::time::timeout(Duration::from_secs(5), async {
        reconfiguration_finishes_the_committed_prefix::<NativeHttp1Backend>().await;
        #[cfg(feature = "hyper-client")]
        reconfiguration_finishes_the_committed_prefix::<
            client_utils::http::hyper_backend::HyperHttpBackend,
        >()
        .await;
    })
    .await
    .unwrap();
}

#[path = "cmaf_server_e2e/av2_mfh.rs"]
mod av2_mfh;
