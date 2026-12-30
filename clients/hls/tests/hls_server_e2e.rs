//! End-to-end HLS and LL-HLS pull integration tests against `http-server` + `StreamCenter`.

#[path = "../../../analyzer/inputs/tests/mpegts/vvc_fixture.rs"]
pub mod vvc_fixture;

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
        let packager_cfg = http_server::sessions::cmaf_packager::CmafPackagerConfig::builder()
            .segmenter(mp4_adapter::cmaf::CmafSegmenterConfig {
                av2_entry,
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

#[path = "../../httpfmp4/tests/fixtures/av2_manifest.rs"]
mod av2_manifest;

#[tokio::test]
async fn e2e_av2_hls_standard_and_low_latency() {
    av2_hls(Av2SampleEntryKind::Av02).await;
}

#[tokio::test]
async fn e2e_av2_hls_au02_header_change_standard_and_low_latency() {
    av2_hls(Av2SampleEntryKind::Au02).await;
}

async fn av2_hls(entry: Av2SampleEntryKind) {
    for low_latency in [false, true] {
        let report = av2_manifest::round_trip(
            client_utils::tap::ManifestKind::HlsPlaylist,
            entry,
            |url, tap, mut sink| async move {
                HlsClient::<NativeHttp1Backend>::new(HlsClientConfig {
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
        assert!(report.playlists_fetched >= 2);
        assert_eq!((report.segments_skipped, report.parts_skipped), (0, 0));
        if low_latency {
            assert!(report.parts_fetched > 0);
        } else {
            assert!(report.segments_fetched > 0);
        }
    }
}

#[tokio::test]
async fn native_client_discovers_mpegts_and_delivers_mp3_from_the_live_server() {
    use codec_common::audio::{Mp3Config, MpegVersion};
    use stream_center::events::StreamTrackIds;

    let env = TestHttpEnv::start().await;
    for (name, selection, low_latency) in [("mp3", "?tracks=audio", false), ("av_mp3", "", true)] {
        let sid = StreamIdentifier::new("live".into(), name.into()).unwrap();
        let mut request = PublishRequest::new(PublishProtocol::RTMP, sid.clone());
        request.track_ids = StreamTrackIds {
            announced_video_codec: Some(VideoCodecCommon::AVC),
            announced_audio_codec: Some(AudioCodecCommon::MP3),
            complete: true,
            ..Default::default()
        };
        let mut publisher = env.center.publish(request).await.unwrap();
        publisher.ignore_control();
        let video = build_frames(&(0..15).map(|n| n * 120).collect::<Vec<_>>());
        publisher.send(video[0].clone()).await.unwrap();
        let audio = Mp3Config::try_new(MpegVersion::Mpeg1, 48_000, 2).unwrap();
        publisher
            .send(MediaFrame::audio_config(0, AudioConfig::Mp3(audio)).unwrap())
            .await
            .unwrap();

        let url = Url::parse(&format!(
            "http://{}/hls/v1/live/{name}/index-ts.m3u8{selection}",
            env.addr
        ))
        .unwrap();
        let tap = MemoryTap::new();
        let (mut sink, mut frames) = frame_channel(128);
        let client = HlsClient::<NativeHttp1Backend>::new(HlsClientConfig {
            session: SessionOptions::ordered(),
            low_latency,
            ..Default::default()
        })
        .with_tap(tap.clone());
        let task = tokio::spawn(async move { client.pull_into_sink(&url, &mut sink).await });

        tokio::time::timeout(Duration::from_secs(2), async {
            while env
                .center
                .describe(&sid)
                .await
                .unwrap()
                .subscribers
                .is_empty()
            {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let mut mp3 = vec![0; 384];
        mp3[..4].copy_from_slice(&[0xff, 0xfb, 0x94, 0x64]);
        let mp3 = Bytes::from(mp3);
        for n in 0..75 {
            if n % 5 == 0 {
                publisher.send(video[2 + n / 5 * 2].clone()).await.unwrap();
            }
            publisher
                .send(MediaFrame::Audio {
                    frame_info: AudioFrameInfo::new(
                        AudioCodecCommon::MP3,
                        FrameType::KeyFrame,
                        SampleRate::Hz48000,
                        SampleFormat::S16,
                        ChannelLayout::Stereo,
                        n as u64 * 24_000_000,
                    ),
                    payload: mp3.clone(),
                })
                .await
                .unwrap();
        }
        publisher.close().await.unwrap();
        let report = tokio::time::timeout(Duration::from_secs(6), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(report.segments_fetched, 3);
        assert_eq!(report.parts_fetched, 0);
        let mut audio_count = 0;
        let mut video_count = 0;
        let mut mp3_config = false;
        while let Some(item) = frames.next().await {
            match item.frame {
                MediaFrame::AudioConfig { config, .. } => {
                    assert!(matches!(*config, AudioConfig::Mp3(_)));
                    mp3_config = true;
                }
                MediaFrame::Audio {
                    frame_info,
                    payload,
                } => {
                    assert!(mp3_config);
                    assert_eq!(frame_info.codec_id, AudioCodecCommon::MP3);
                    assert_eq!(frame_info.timestamp_nano, audio_count * 24_000_000);
                    assert_eq!(payload, mp3);
                    audio_count += 1;
                }
                MediaFrame::Video { frame_info, .. } => {
                    assert_eq!(frame_info.timestamp.dts(), video_count * 120_000_000);
                    video_count += 1;
                }
                _ => {}
            }
        }
        assert_eq!(audio_count, 75);
        assert_eq!(video_count, if selection.is_empty() { 15 } else { 0 });
        assert!(tap.snapshot().iter().any(|(_, event)| matches!(
            event,
            TapEvent::TransportUnit {
                direction: TapDir::Rx,
                kind: TapTransportKind::MpegTsPacket { .. },
                ..
            }
        )));
    }
}

#[tokio::test]
async fn live_hls_ts_preserves_single_layer_vvc_gops_and_rejects_cmaf() {
    use hls_client::errors::HlsClientError;
    use mpegts_adapter::{MpegTsDemuxConfig, MpegTsStreamDemuxEngine};
    use stream_center::events::StreamTrackIds;

    fn demux(bytes: &[u8]) -> Vec<MediaFrame> {
        let mut demux = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig {
            strict_eof: true,
            ..Default::default()
        });
        let mut frames = Vec::new();
        demux.push_bytes(bytes, &mut frames).unwrap();
        demux.finish_eof(&mut frames).unwrap();
        assert_eq!(demux.cc_discontinuities(), 0);
        assert_eq!(demux.sync_losses(), 0);
        let info = demux.stream_info().unwrap();
        assert_eq!(info.video_codec, Some(VideoCodecCommon::VVC));
        assert_eq!(info.audio_codec, None);
        frames
    }

    // The independent VTM Annex B sample has one IDR and two trailing pictures.
    // Assemble the original units across PES boundaries before publishing them.
    let input = demux(&vvc_fixture::crossing());
    let [config @ MediaFrame::VideoConfig { .. }, pictures @ ..] = input.as_slice() else {
        panic!("expected the VTM configuration before the first picture");
    };
    let gop: Vec<_> = pictures
        .iter()
        .map(|frame| match frame {
            MediaFrame::Video {
                payload: VideoFrameUnit::Vvc { unit },
                ..
            } => unit.as_ref(),
            _ => panic!("expected a VVC picture in the VTM fixture"),
        })
        .collect();
    assert_eq!(gop.len(), 3);
    assert_eq!(
        gop.iter()
            .map(|unit| unit.can_start_stream())
            .collect::<Vec<_>>(),
        [true, false, false]
    );
    let env = TestHttpEnv::start().await;
    let sid = StreamIdentifier::new("live".into(), "vvc".into()).unwrap();
    let mut request = PublishRequest::new(PublishProtocol::SRT, sid.clone());
    request.track_ids = StreamTrackIds {
        announced_video_codec: Some(VideoCodecCommon::VVC),
        complete: true,
        ..Default::default()
    };
    let mut publisher = env.center.publish(request).await.unwrap();
    publisher.ignore_control();
    publisher.send(config.clone()).await.unwrap();

    let url = Url::parse(&format!(
        "http://{}/hls/v1/live/vvc/index-ts.m3u8",
        env.addr
    ))
    .unwrap();
    let tap = MemoryTap::new();
    let (mut sink, rx) = frame_channel(32);
    let client = HlsClient::<NativeHttp1Backend>::new(HlsClientConfig {
        session: SessionOptions::ordered(),
        low_latency: false,
        ..Default::default()
    })
    .with_tap(tap.clone());
    // At 30 fps the server's 300 ms minimum cuts two segments of three GOPs each.
    let timestamp =
        |index: usize| MediaFrameTimestamp::with_timestamp_nano(index as u64 * 1_000_000_000 / 30);
    let publish = async {
        while env
            .center
            .describe(&sid)
            .await
            .unwrap()
            .subscribers
            .is_empty()
        {
            tokio::task::yield_now().await;
        }
        // This request must not reuse the active TS window for the same publication.
        let cmaf = url.join("index.m3u8").unwrap();
        let (mut rejected, _rx) = frame_channel(1);
        let result = HlsClient::<NativeHttp1Backend>::new(Default::default())
            .pull_into_sink(&cmaf, &mut rejected)
            .await;
        assert!(
            matches!(
                result,
                Err(HlsClientError::UnexpectedHttpStatus { status: 406 })
            ),
            "{result:?}"
        );
        for (i, unit) in gop.iter().copied().cycle().take(18).enumerate() {
            let kind = if unit.can_start_stream() {
                FrameType::KeyFrame
            } else {
                FrameType::CodedFrames
            };
            publisher
                .send(MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(VideoCodecCommon::VVC, kind, timestamp(i)),
                    payload: VideoFrameUnit::Vvc {
                        unit: Box::new(unit.clone()),
                    },
                })
                .await
                .unwrap();
        }
        publisher.close().await.unwrap();
        Ok::<_, HlsClientError>(())
    };
    let (report, ()) = tokio::time::timeout(Duration::from_secs(8), async {
        tokio::try_join!(client.pull_into_sink(&url, &mut sink), publish)
    })
    .await
    .expect("VVC HLS-TS loopback timed out")
    .expect("VVC HLS-TS pull failed");
    assert_eq!(report.segments_fetched, 2);
    assert_eq!(report.parts_fetched, 0);
    drop(sink);
    let delivered: Vec<_> = rx.map(|item| item.frame).collect().await;

    let check = |frames: &[MediaFrame], count: usize| {
        let [MediaFrame::VideoConfig { config, .. }, pictures @ ..] = frames else {
            panic!("missing VVC configuration before the first picture");
        };
        let VideoConfig::Vvc(cfg) = config.as_ref() else {
            panic!("expected VVC")
        };
        assert_eq!((cfg.width(), cfg.height()), (128, 96));
        assert_eq!(cfg.as_ref(), gop[0].config());
        assert_eq!(pictures.len(), count);
        for (i, frame) in pictures.iter().enumerate() {
            let MediaFrame::Video {
                frame_info,
                payload: VideoFrameUnit::Vvc { unit },
            } = frame
            else {
                panic!("missing VVC picture {i}");
            };
            assert_eq!(frame_info.codec_id, VideoCodecCommon::VVC);
            assert_eq!(frame_info.timestamp, timestamp(i));
            assert_eq!(
                frame_info.frame_type,
                if i % gop.len() == 0 {
                    FrameType::KeyFrame
                } else {
                    FrameType::CodedFrames
                }
            );
            assert_eq!(unit.layer_id().get(), 0);
            assert_eq!(unit.as_ref(), gop[i % gop.len()], "VVC picture {i}");
        }
    };
    check(&delivered, 18);

    // Start a fresh decoder for each HTTP response. The second segment must
    // include its own program tables, parameter sets and random access picture.
    let mut segments = Vec::<Vec<u8>>::new();
    for (_, event) in tap.snapshot() {
        if let TapEvent::TransportUnit {
            direction: TapDir::Rx,
            kind: TapTransportKind::MpegTsPacket { stream_offset, .. },
            payload,
            ..
        } = event
        {
            if stream_offset == 0 {
                segments.push(Vec::new());
            }
            let bytes = segments.last_mut().unwrap();
            assert_eq!(stream_offset, bytes.len() as u64);
            bytes.extend_from_slice(&payload);
        }
    }
    assert_eq!(segments.len(), 2);
    for segment in segments {
        check(&demux(&segment), 9);
    }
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

#[path = "hls_server_e2e/delivery.rs"]
mod delivery;

#[path = "hls_server_e2e/layers.rs"]
mod layers;

#[path = "hls_server_e2e/recovery.rs"]
mod recovery;
