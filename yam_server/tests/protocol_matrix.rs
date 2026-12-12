//! The same live H.264 publication viewed over each public playback protocol.
//! Check both the track advertisement and the frames a player actually receives.
use std::{net::Ipv4Addr, time::Duration};

use client_utils::{
    http::DefaultHttpBackend,
    sink::{ClientControl, FuturesMpscMediaSink},
    tap::{MemoryTap, TapEvent, TapSignalingEvent},
};
use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
use codec_common::{
    FrameType, MediaFrameTimestamp,
    audio::{AudioCodecCommon, AudioConfig, AudioFrameInfo, OpusConfig},
    video::{VideoCodecCommon, VideoFrameInfo, VideoFrameUnit},
};
use futures::{StreamExt, future::join_all};
use http_server::{config::HttpServerConfig, server::HttpServer};
use httpflv_client::client::HttpFlvClient;
use moq_client::client::{MoqClient, MoqClientConfig};
use moq_formats::{codec_id::WebCodecsCodec, msf::MsfCatalogDocument};
use moq_server::{config::MoqServerConfig, server::MoqServer};
use rtsp_client::client::RtspClient;
use rtsp_server::{config::RtspServerConfig, server::RtspServer};
use server_utils::service_bus::ServiceBus;
use stream_center::{
    events::StreamCenterEvent,
    gop::MediaFrame,
    metadata::StreamMetadata,
    stream_center::StreamCenter,
    stream_source::{PublishProtocol, StreamIdentifier},
};
use tokio::{net::TcpListener, sync::mpsc, task::JoinSet, time};
use tokio_util::{bytes::Bytes, sync::CancellationToken};
use webrtc_client::client::WebRtcClient;
use webrtc_server::{config::WebRtcServerConfig, server::WebRtcServer};

#[path = "common/h264.rs"]
mod h264;

const AUDIO_PACKET: &[u8] = &[0xfc, 0x10, 0x20, 0x30];

struct Services {
    http: u16,
    rtsp: u16,
    moq: u16,
    pins: Vec<String>,
}

impl Services {
    async fn start(
        tx: mpsc::UnboundedSender<StreamCenterEvent>,
        tasks: &mut JoinSet<()>,
        shutdown: &CancellationToken,
    ) -> Self {
        let ip = Ipv4Addr::LOCALHOST;
        let bus = ServiceBus::new();
        let server = WebRtcServer::new(
            WebRtcServerConfig {
                address: ip.to_string(),
                port: 0,
                candidate_ips: vec![ip.into()],
                enable_tcp: false,
                ..Default::default()
            },
            tx.clone(),
            bus.clone(),
        )
        .unwrap()
        .prepare()
        .await
        .unwrap();
        let stop = shutdown.clone();
        tasks.spawn(async move { server.run_until(stop).await.unwrap() });

        let listener = TcpListener::bind((ip, 0)).await.unwrap();
        let http = listener.local_addr().unwrap().port();
        let server = HttpServer::new(
            HttpServerConfig {
                address: ip.into(),
                port: http,
                workers: 2,
            },
            tx.clone(),
            bus,
        );
        let stop = shutdown.clone();
        tasks.spawn(async move { server.serve_until(listener, stop).await.unwrap() });

        let listener = TcpListener::bind((ip, 0)).await.unwrap();
        let rtsp = listener.local_addr().unwrap().port();
        let server = RtspServer::new(
            tx.clone(),
            RtspServerConfig {
                address: ip.into(),
                port: rtsp,
            },
        );
        let stop = shutdown.clone();
        tasks.spawn(async move { server.serve_until(listener, stop).await.unwrap() });

        let mut server = MoqServer::new(
            MoqServerConfig {
                enable: true,
                address: ip.into(),
                port: 0,
                ..Default::default()
            },
            tx,
        )
        .unwrap();
        let moq = server.bind().unwrap();
        let pins = server.cert_hashes_handle().current_sha256_hashes();
        let stop = shutdown.clone();
        tasks.spawn(async move { server.run_until(stop).await.unwrap() });
        Self {
            http,
            rtsp,
            moq,
            pins,
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Player {
    Rtsp,
    Flv,
    LegacyFlv,
    Whep,
    Moq,
}

impl Player {
    async fn verify(self, services: &Services, audio: AudioCodecCommon) {
        let expected = match (self, audio) {
            (Self::Whep, AudioCodecCommon::AAC) | (Self::LegacyFlv, AudioCodecCommon::OPUS) => None,
            _ => Some(audio),
        };
        let (mut sink, mut frames) = FuturesMpscMediaSink::channel(32);
        let (stop, mut control) = mpsc::channel(1);
        let tap = MemoryTap::new();
        let pull = async move {
            let http = services.http;
            match self {
                Self::Rtsp => {
                    let url = format!("rtsp://127.0.0.1:{}/live/matrix", services.rtsp);
                    RtspClient::default()
                        .with_tap(tap.clone())
                        .pull(&url, &mut sink, Some(&mut control))
                        .await
                        .unwrap();
                    check_sdp(&tap, "describe", expected);
                }
                Self::Whep => {
                    let url = format!("http://127.0.0.1:{http}/webrtc/v1/whep/live/matrix");
                    WebRtcClient::default()
                        .with_tap(tap.clone())
                        .pull_into_sink(&url, &mut sink, Some(control))
                        .await
                        .unwrap();
                    check_sdp(&tap, "whep-answer", expected);
                }
                Self::Flv | Self::LegacyFlv => {
                    let query = if matches!(self, Self::LegacyFlv) {
                        "?legacy=1"
                    } else {
                        ""
                    };
                    let url =
                        format!("http://127.0.0.1:{http}/live_stream/v1/live/matrix.flv{query}");
                    let report = HttpFlvClient::<DefaultHttpBackend>::default()
                        .pull(&url.parse().unwrap(), &mut sink, Some(&mut control))
                        .await
                        .unwrap();
                    let header = report.flv_header.unwrap();
                    assert!(header.has_video());
                    assert_eq!(header.has_audio(), expected.is_some(), "{self:?}");
                }
                Self::Moq => {
                    let url = format!("moqt://127.0.0.1:{}/moq/live/matrix", services.moq);
                    MoqClient::new(
                        MoqClientConfig::default().with_pinned_sha256_hashes(services.pins.clone()),
                    )
                    .with_tap(tap.clone())
                    .pull_into_sink(&url, sink, Some(control))
                    .await
                    .unwrap();
                    check_catalog(&tap, audio);
                }
            }
        };

        let consume = async {
            let (mut keys, mut received_audio) = (0, None);
            let mut stopped = false;
            let mut video_config = None;
            let mut saw_metadata = false;
            while let Some(item) = frames.next().await {
                if item.frame.is_video_key_frame() {
                    assert_eq!(
                        video_config,
                        Some(VideoCodecCommon::AVC),
                        "{self:?} missing decoder configuration"
                    );
                    assert_eq!(item.frame.video_codec_id(), Some(VideoCodecCommon::AVC));
                    keys += 1;
                }
                match item.frame {
                    MediaFrame::VideoConfig { config, .. } => {
                        video_config = Some(VideoCodecCommon::from(config.as_ref()));
                    }
                    MediaFrame::AudioConfig { config, .. } => {
                        assert_eq!(
                            Some(AudioCodecCommon::from(config.as_ref())),
                            expected,
                            "{self:?}"
                        );
                    }
                    MediaFrame::Audio {
                        frame_info,
                        payload,
                    } => {
                        received_audio = Some(frame_info.codec_id);
                        assert_eq!(received_audio, expected, "{self:?}");
                        assert_eq!(payload.as_ref(), AUDIO_PACKET, "{self:?}");
                    }
                    MediaFrame::Metadata { metadata, .. }
                        if matches!(self, Self::Flv | Self::LegacyFlv) =>
                    {
                        saw_metadata = true;
                        assert_eq!(metadata.audio_codec, expected, "{self:?}");
                        assert_eq!(metadata.video_codec, Some(VideoCodecCommon::AVC));
                    }
                    _ => {}
                }
                // Cross a GOP boundary to observe audio between video frames even
                // when its absence is the property under test.
                if !stopped && keys >= 2 && received_audio == expected {
                    stop.send(ClientControl::Stop).await.unwrap();
                    stopped = true;
                }
            }
            assert!(
                stopped,
                "{self:?} ended after {keys} keyframes with {received_audio:?}"
            );
            if matches!(self, Self::Flv | Self::LegacyFlv) {
                assert!(saw_metadata, "{self:?} missing onMetaData");
            }
        };
        time::timeout(Duration::from_secs(12), async {
            tokio::join!(pull, consume);
        })
        .await
        .unwrap_or_else(|_| panic!("{self:?} did not finish for {audio:?}"));
    }
}

fn check_sdp(tap: &MemoryTap, kind: &str, audio: Option<AudioCodecCommon>) {
    let sdp = tap
        .snapshot()
        .into_iter()
        .find_map(|(_, ev)| match ev {
            TapEvent::Signaling(TapSignalingEvent::Sdp {
                kind: name,
                sdp_text,
                ..
            }) if name == kind => Some(sdp_text.to_ascii_lowercase()),
            _ => None,
        })
        .expect("missing remote SDP");
    assert!(sdp.contains("h264/90000"), "{kind}: {sdp}");
    if kind == "whep-answer" {
        assert!(sdp.contains("m=video 9 "));
        assert_eq!(sdp.contains("m=audio 9 "), audio.is_some());
        assert_eq!(sdp.contains("m=audio 0 "), audio.is_none());
    }
    match audio {
        Some(AudioCodecCommon::AAC) => assert!(sdp.contains("mpeg4-generic/48000/2"), "{sdp}"),
        Some(AudioCodecCommon::OPUS) => assert!(sdp.contains("opus/48000/2"), "{sdp}"),
        None => {}
        other => panic!("unexpected audio {other:?}"),
    }
}

fn check_catalog(tap: &MemoryTap, audio: AudioCodecCommon) {
    let catalog = tap
        .snapshot()
        .into_iter()
        .find_map(|(_, ev)| match ev {
            TapEvent::Signaling(TapSignalingEvent::MsfCatalog { raw_json, .. }) => {
                match MsfCatalogDocument::from_json_slice(&raw_json).unwrap() {
                    MsfCatalogDocument::Snapshot(catalog) => Some(catalog),
                    _ => None,
                }
            }
            _ => None,
        })
        .expect("missing MoQ catalog");
    assert_eq!(catalog.tracks.len(), 2);
    let codec = |name| {
        catalog
            .tracks
            .iter()
            .find(|t| t.name == name && t.is_live)
            .and_then(|t| t.codec.as_ref())
            .unwrap()
    };
    assert!(codec("video").is_h264());
    let expected = match audio {
        AudioCodecCommon::AAC => WebCodecsCodec::aac_lc(),
        AudioCodecCommon::OPUS => WebCodecsCodec::Opus,
        other => panic!("unexpected audio {other:?}"),
    };
    assert_eq!(codec("audio"), &expected);
}

async fn verify_publication(audio_config: AudioConfig) {
    let audio = AudioCodecCommon::from(&audio_config);
    let mut center = StreamCenter::new();
    let tx = center.get_event_sender();
    let shutdown = CancellationToken::new();
    let mut tasks = JoinSet::new();
    let stop = shutdown.clone();
    tasks.spawn(async move { center.run_until(stop.cancelled()).await.unwrap() });
    let services = Services::start(tx.clone(), &mut tasks, &shutdown).await;
    let id = StreamIdentifier {
        app: "live".into(),
        stream_name: "matrix".into(),
    };
    let publisher = StreamCenter::publish(&tx, PublishProtocol::RTMP, &id, &Default::default())
        .await
        .unwrap();
    let (sps, pps, idr, _, video_config) = h264::make_test_video_config();
    let format = audio_config.audio_format().unwrap();
    for frame in [
        MediaFrame::Metadata {
            timestamp_nano: 0,
            metadata: Box::new(StreamMetadata {
                video_codec: Some(VideoCodecCommon::AVC),
                audio_codec: Some(audio),
                ..Default::default()
            }),
        },
        MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(video_config),
            layer_id: None,
        },
        MediaFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format: format,
            config: Box::new(audio_config),
        },
    ] {
        publisher.frame_sender.send(frame).await.unwrap();
    }
    let feed = async {
        let mut tick = time::interval(Duration::from_millis(20));
        let mut ts = 0;
        loop {
            tick.tick().await;
            for frame in [
                MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(
                        VideoCodecCommon::AVC,
                        FrameType::KeyFrame,
                        MediaFrameTimestamp::with_timestamp_ms(ts),
                    ),
                    payload: VideoFrameUnit::H264 {
                        nal_units: vec![sps.clone(), pps.clone(), idr.clone()],
                    },
                },
                MediaFrame::Audio {
                    frame_info: AudioFrameInfo::new(
                        audio,
                        FrameType::CodedFrames,
                        format.sample_rate,
                        format.sample_format,
                        format.channels,
                        ts * 1_000_000,
                    ),
                    payload: Bytes::from_static(AUDIO_PACKET),
                },
            ] {
                publisher.frame_sender.send(frame).await.unwrap();
            }
            ts += 20;
        }
    };
    let verify = async {
        loop {
            let desc = StreamCenter::describe(&tx, &id).await.unwrap();
            if desc.video_config.is_some() && desc.audio_config.is_some() {
                break;
            }
            tokio::task::yield_now().await;
        }
        use Player::*;
        join_all(
            [Rtsp, Flv, LegacyFlv, Whep, Moq]
                .into_iter()
                .map(|player| player.verify(&services, audio)),
        )
        .await;
        loop {
            let desc = StreamCenter::describe(&tx, &id).await.unwrap();
            if desc.subscribers.is_empty() {
                break;
            }
            time::sleep(Duration::from_millis(10)).await;
        }
    };
    tokio::select! {
        _ = feed => unreachable!(),
        _ = time::sleep(Duration::from_secs(18)) => panic!("publisher readiness or subscriber cleanup stalled for {audio:?}"),
        () = verify => {}
    }
    time::timeout(Duration::from_secs(5), async {
        StreamCenter::unpublish(&tx, &id).await.unwrap();
        shutdown.cancel();
        while let Some(result) = tasks.join_next().await {
            result.unwrap();
        }
    })
    .await
    .expect("loopback services did not shut down");
}

#[tokio::test]
async fn h264_aac_keeps_video_when_whep_rejects_audio() {
    verify_publication(AudioSpecificConfig::parse(&[0x11, 0x90]).unwrap().into()).await;
}

#[tokio::test]
async fn h264_opus_keeps_video_when_legacy_flv_filters_audio() {
    verify_publication(OpusConfig::default().into()).await;
}
