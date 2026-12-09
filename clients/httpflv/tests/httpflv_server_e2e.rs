//! End-to-end HTTP-FLV live pull & `WireTap` lineage integration tests against `http-server` + `StreamCenter`.
//!
//! Exercises both `NativeHttp1Backend` and `HyperHttpBackend` (when `hyper-client` is enabled) across:
//! - Legacy H.264 (`AVC`) + AAC live stream
//! - Enhanced FLV v2 `HEVC` (`hvc1`), `AV1` (`av01`), `VP9` (`vp09`), `VP8` (`vp08`) + `Opus` with `?modEx=1`
//! - `ClientControl::Stop` graceful mid-stream cancellation
//! - HTTP `404` error handling and full `WireTap` (`TcpConnected`, `HttpRawHead`, `FlvTag`, `FrameLineage`) verification.

use std::{
    collections::HashMap,
    net::{IpAddr, Ipv4Addr, SocketAddr},
    num::NonZeroU32,
    time::Duration,
};

use client_utils::{
    http::{HttpClientBackend, native::NativeHttp1Backend},
    sink::{ClientControl, FuturesMpscMediaSink, SequencedMediaFrame},
    tap::{
        MemoryTap, TapDir, TapEvent, TapHandshakeEvent, TapQosEvent, TapSignalingEvent,
        TapTransportKind,
    },
};
use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
use codec_av1::{
    obu::{Av1Obu, Av1ObuType, encode_av1_obus},
    seq::{Av1ColorConfig, Av1Level, Av1Profile, Av1SequenceHeader, Av1Tier},
};
use codec_common::{
    FrameType, MediaFrameTimestamp,
    audio::{
        AudioCodecCommon, AudioConfig, AudioFormat, AudioFrameInfo, ChannelLayout, OpusConfig,
        SampleFormat, SampleRate,
    },
    video::{
        Av1VideoConfig, HevcVideoConfig, VideoCodecCommon, VideoConfig, VideoFrameInfo,
        VideoFrameUnit, Vp8VideoConfig, Vp9VideoConfig,
    },
};
use codec_h264::{
    avc_decoder_configuration_record::AvcDecoderConfigurationRecord,
    nalu::NalUnit,
    pps::Pps,
    sps::{Sps, chroma_format_idc::ChromaFormatIdc},
};
use codec_hevc::{
    nalu::{HevcNalUnit, HevcNaluHeader, HevcNaluType},
    params::{HevcPps, HevcSps, HevcVps},
    ptl::HevcProfileTierLevel,
};
use codec_vp8::vpcc::VpCodecConfigurationRecord;
use codec_vp9::header::{
    Vp9ColorConfig, Vp9ColorRange, Vp9ColorSpace, Vp9FrameHeader, Vp9FrameHeaderKind,
    Vp9IntraFrameInfo, Vp9Profile,
};
use futures::StreamExt;
use http_server::{config::HttpServerConfig, server::HttpServer};
use httpflv_client::{
    client::{HttpFlvClient, HttpFlvClientConfig},
    errors::HttpFlvClientError,
};
use server_utils::service_bus::ServiceBus;
use stream_center::{
    events::{EndpointInfo, PublishResponse, StreamCenterEvent, StreamTrackIds},
    gop::MediaFrame,
    metadata::StreamMetadata,
    stream_center::StreamCenter,
    stream_source::{PublishProtocol, StreamIdentifier},
};
use tokio::{
    net::TcpListener,
    sync::{mpsc, oneshot},
};
use tokio_util::bytes::Bytes;
use url::Url;
use wire_codec::WireDecode;

struct TestHttpFlvEnv {
    addr: SocketAddr,
    sc_tx: mpsc::UnboundedSender<StreamCenterEvent>,
}

impl TestHttpFlvEnv {
    async fn start() -> Self {
        let mut stream_center = StreamCenter::new();
        let sc_tx = stream_center.get_event_sender();
        tokio::spawn(async move {
            let _ = stream_center.run().await;
        });

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = HttpServer::new(
            HttpServerConfig {
                address: IpAddr::V4(Ipv4Addr::LOCALHOST),
                port: addr.port(),
                workers: 1,
            },
            sc_tx.clone(),
            ServiceBus::default(),
        );
        tokio::spawn(async move {
            let _ = srv.serve_with_listener(listener).await;
        });

        Self { addr, sc_tx }
    }

    async fn open_publisher(
        &self,
        app: &str,
        stream_name: &str,
    ) -> (StreamIdentifier, PublishResponse) {
        let stream_id = StreamIdentifier {
            app: app.to_owned(),
            stream_name: stream_name.to_owned(),
        };
        let (tx, rx) = oneshot::channel();
        self.sc_tx
            .send(StreamCenterEvent::Publish {
                protocol: PublishProtocol::RTMP,
                stream_id: stream_id.clone(),
                endpoint: EndpointInfo::new(Some(format!("pub-{stream_name}")), None),
                track_ids: Box::new(StreamTrackIds::default()),
                context: HashMap::new(),
                result_sender: tx,
            })
            .unwrap();
        let resp = rx.await.unwrap().unwrap();
        (stream_id, resp)
    }

    async fn close_publisher(&self, stream_id: StreamIdentifier, resp: PublishResponse) {
        drop(resp);
        let (tx, rx) = oneshot::channel();
        self.sc_tx
            .send(StreamCenterEvent::Unpublish {
                stream_id,
                result_sender: tx,
            })
            .unwrap();
        let _ = rx.await;
    }
}

fn build_h264_aac_live_sequence() -> Vec<MediaFrame> {
    let sps_nalu = NalUnit::decode_from_bytes(Bytes::from_static(&[
        0x67, 0x42, 0xC0, 0x1E, 0xD9, 0x01, 0x01, 0xFB, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10,
        0x00, 0x00, 0x03, 0x03, 0xC0, 0xF1, 0x42, 0x99, 0x60,
    ]))
    .unwrap();
    let pps_nalu =
        NalUnit::decode_from_bytes(Bytes::from_static(&[0x68, 0xCB, 0x83, 0xCB, 0x20])).unwrap();
    let sps = Sps::try_from(&sps_nalu).unwrap();
    let pps = Pps::try_from((ChromaFormatIdc::Chroma420, &pps_nalu)).unwrap();
    let avcc = AvcDecoderConfigurationRecord::from((&sps, &pps));
    let asc = AudioSpecificConfig::parse(&[0x11, 0x90]).unwrap();
    let idr =
        NalUnit::decode_from_bytes(Bytes::from_static(&[0x65, 0x88, 0x84, 0x00, 0x33])).unwrap();
    let pframe = NalUnit::decode_from_bytes(Bytes::from_static(&[0x41, 0x9A, 0x24, 0x6C])).unwrap();

    vec![
        MediaFrame::Metadata {
            timestamp_nano: 0,
            metadata: Box::new(StreamMetadata {
                video_codec: Some(VideoCodecCommon::AVC),
                audio_codec: Some(AudioCodecCommon::AAC),
                width: Some(320),
                height: Some(240),
                frame_rate: Some(30.0),
                ..Default::default()
            }),
        },
        MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(VideoConfig::from(avcc)),
            layer_id: None,
        },
        MediaFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format: AudioFormat {
                sample_rate: SampleRate::Hz48000,
                sample_format: SampleFormat::S16,
                channels: ChannelLayout::Stereo,
            },
            config: Box::new(AudioConfig::from(asc)),
        },
        MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::KeyFrame,
                MediaFrameTimestamp::with_timestamp_ms(0),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![idr],
            },
        },
        MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::AAC,
                FrameType::CodedFrames,
                SampleRate::Hz44100,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                21_000_000,
            ),
            payload: Bytes::from_static(&[0xDE, 0xAD, 0xBE, 0xEF]),
        },
        MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::CodedFrames,
                MediaFrameTimestamp::with_timestamp_ms(33),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![pframe.clone()],
            },
        },
        // Trailing paired A/V tick so MixQueue flushes both the 21ms AAC and 33ms AVC frames
        MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::AAC,
                FrameType::CodedFrames,
                SampleRate::Hz44100,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                42_000_000,
            ),
            payload: Bytes::from_static(&[0xCA, 0xFE]),
        },
        MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::CodedFrames,
                MediaFrameTimestamp::with_timestamp_ms(66),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![pframe],
            },
        },
    ]
}

fn build_enhanced_gop(video_codec: VideoCodecCommon) -> Vec<MediaFrame> {
    let (vcfg, vkf) = match video_codec {
        VideoCodecCommon::HEVC => {
            let cfg = VideoConfig::from(HevcVideoConfig {
                vps: Some(HevcVps::default()),
                sps: Some(HevcSps::minimal_main(
                    NonZeroU32::new(1920).unwrap(),
                    NonZeroU32::new(1080).unwrap(),
                    HevcProfileTierLevel::default(),
                )),
                pps: Some(HevcPps::default()),
                hvcc: None,
            });
            let mut ts = MediaFrameTimestamp::with_timestamp_nano(40_600_000);
            ts.apply_offset_ms(20);
            let kf = MediaFrame::Video {
                frame_info: VideoFrameInfo::new(VideoCodecCommon::HEVC, FrameType::KeyFrame, ts),
                payload: VideoFrameUnit::Hevc {
                    nal_units: vec![HevcNalUnit::new(
                        HevcNaluHeader::new(HevcNaluType::IdrWRadl),
                        Bytes::from_static(&[0x99, 0x88, 0x77]),
                    )],
                },
            };
            (cfg, kf)
        }
        VideoCodecCommon::AV1 => {
            let seq = Av1SequenceHeader {
                seq_profile: Av1Profile::Main,
                still_picture: false,
                reduced_still_picture_header: false,
                seq_level_idx_0: Av1Level::LEVEL_4_0,
                seq_tier_0: Av1Tier::Main,
                initial_display_delay_minus_1_0: None,
                max_frame_width: NonZeroU32::new(1280).unwrap(),
                max_frame_height: NonZeroU32::new(720).unwrap(),
                color_config: Av1ColorConfig::default(),
                film_grain_params_present: false,
            };
            let cfg = VideoConfig::from(Av1VideoConfig::from_sequence_header(&seq, None));
            let obus = encode_av1_obus(&[
                seq.to_obu().unwrap(),
                Av1Obu::new(Av1ObuType::Frame, Bytes::from_static(&[0x00, 0x12, 0x34])),
            ]);
            let kf = MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::AV1,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_nano(40_600_000),
                ),
                payload: VideoFrameUnit::Av1 { frame: obus },
            };
            (cfg, kf)
        }
        VideoCodecCommon::VP9 => {
            let kf_hdr = Vp9FrameHeader {
                profile: Vp9Profile::Profile0,
                kind: Vp9FrameHeaderKind::KeyFrame {
                    show_frame: true,
                    error_resilient_mode: false,
                    info: Vp9IntraFrameInfo {
                        color_config: Vp9ColorConfig {
                            bit_depth: codec_vp8::vpcc::VpBitDepth::Bit8,
                            color_space: Vp9ColorSpace::Bt709,
                            color_range: Vp9ColorRange::StudioSwing,
                            subsampling_x: true,
                            subsampling_y: true,
                        },
                        width: NonZeroU32::new(1280).unwrap(),
                        height: NonZeroU32::new(720).unwrap(),
                        render_width: NonZeroU32::new(1280).unwrap(),
                        render_height: NonZeroU32::new(720).unwrap(),
                    },
                },
            };
            let vp9_cfg =
                Vp9VideoConfig::from_intra_info(kf_hdr.profile, kf_hdr.intra_info().unwrap());
            let raw_vp9 = Bytes::from(kf_hdr.encode_prefix_with_tail(&[0x55, 0x66]).unwrap());
            let kf = MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::VP9,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_nano(40_600_000),
                ),
                payload: VideoFrameUnit::Vp9 { frame: raw_vp9 },
            };
            (VideoConfig::Vp9(vp9_cfg), kf)
        }
        VideoCodecCommon::VP8 => {
            let cfg = VideoConfig::Vp8(Vp8VideoConfig::from_vpcc(
                VpCodecConfigurationRecord::vp8_default(),
            ));
            let kf = MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::VP8,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_nano(40_600_000),
                ),
                payload: VideoFrameUnit::Vp8 {
                    frame: Bytes::from_static(&[
                        0x50, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x80, 0x02, 0x68, 0x01, 0x11, 0x22,
                    ]),
                },
            };
            (cfg, kf)
        }
        other => unreachable!("unexpected test video codec: {other:?}"),
    };

    vec![
        MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(vcfg),
            layer_id: None,
        },
        MediaFrame::AudioConfig {
            timestamp_nano: 0,
            audio_format: AudioFormat {
                sample_rate: SampleRate::Hz48000,
                sample_format: SampleFormat::S16,
                channels: ChannelLayout::Stereo,
            },
            config: Box::new(AudioConfig::Opus(OpusConfig::default())),
        },
        vkf.clone(),
        MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::OPUS,
                FrameType::CodedFrames,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                45_300_000,
            ),
            payload: Bytes::from_static(&[0xFC, 0x10, 0x20, 0x30]),
        },
        // Second live A/V pair pushed after subscriber joins so MixQueue & StreamSource flush the initial GOP + live frames
        {
            let mut next_kf = vkf;
            next_kf.set_decode_timestamp_ns(80_600_000);
            next_kf.set_presentation_timestamp_ns(80_600_000);
            next_kf
        },
        MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::OPUS,
                FrameType::CodedFrames,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                60_300_000,
            ),
            payload: Bytes::from_static(&[0xFC, 0x40, 0x50, 0x60]),
        },
    ]
}

async fn assert_multicodec_pull_suite<B: HttpClientBackend>() {
    let env = TestHttpFlvEnv::start().await;

    // 1. Legacy AVC + AAC live pull
    {
        let (stream_id, pub_resp) = env.open_publisher("live", "avc_aac").await;
        let mut seq = build_h264_aac_live_sequence();
        let trailing_live = seq.split_off(5);
        for f in seq {
            pub_resp.frame_sender.send(f).await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(20)).await;

        let url = Url::parse(&format!(
            "http://{}/live_stream/v1/live/avc_aac.flv",
            env.addr
        ))
        .unwrap();
        let tap = MemoryTap::new();
        let (mut sink, mut rx) = FuturesMpscMediaSink::channel(32);

        let close_env_addr = env.sc_tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(25)).await;
            for f in trailing_live {
                pub_resp.frame_sender.send(f).await.unwrap();
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
            drop(pub_resp);
            let (tx, rx_done) = oneshot::channel();
            let _ = close_env_addr.send(StreamCenterEvent::Unpublish {
                stream_id,
                result_sender: tx,
            });
            let _ = rx_done.await;
        });

        let report = HttpFlvClient::<B>::default()
            .with_tap(tap.clone())
            .pull_into_sink(&url, &mut sink)
            .await
            .unwrap();
        drop(sink);

        assert_eq!(report.response_head.status, 200);
        assert_eq!(
            report.response_head.header("content-type"),
            Some("video/x-flv")
        );
        // MixQueue holds back the final single-track frame until opposite track arrives -> 7 frames flushed
        assert!(
            report.tags_received >= 6,
            "expected >= 6 tags, got {}",
            report.tags_received
        );
        assert_eq!(report.tags_received, report.frames_emitted);

        let mut received: Vec<SequencedMediaFrame> = Vec::new();
        while let Some(item) = rx.next().await {
            received.push(item);
        }
        assert_eq!(received.len() as u64, report.frames_emitted);
        assert!(received.iter().any(|f| f.frame.is_metadata()));
        assert!(received.iter().any(|f| matches!(
            &f.frame,
            MediaFrame::Video { frame_info, .. }
                if frame_info.codec_id == VideoCodecCommon::AVC && frame_info.frame_type == FrameType::KeyFrame
        )));
        assert!(received.iter().any(|f| matches!(
            &f.frame,
            MediaFrame::Audio { frame_info, .. } if frame_info.codec_id == AudioCodecCommon::AAC
        )));

        // Verify full WireTap lifecycle: TcpConnected + HttpRawHead(Tx & Rx 200) + N FlvTags + N FrameLineages
        let events = tap.snapshot();
        assert!(events.iter().any(|(_, ev)| matches!(
            ev,
            TapEvent::Handshake(TapHandshakeEvent::TcpConnected { .. })
        )));
        assert!(events.iter().any(|(_, ev)| matches!(
            ev,
            TapEvent::Signaling(TapSignalingEvent::HttpRawHead {
                direction: TapDir::Tx,
                status_code: None,
                ..
            })
        )));
        assert!(events.iter().any(|(_, ev)| matches!(
            ev,
            TapEvent::Signaling(TapSignalingEvent::HttpRawHead {
                direction: TapDir::Rx,
                status_code: Some(200),
                ..
            })
        )));
        let flv_tag_units = events
            .iter()
            .filter(|(_, ev)| {
                matches!(
                    ev,
                    TapEvent::TransportUnit {
                        kind: TapTransportKind::FlvTag { .. },
                        ..
                    }
                )
            })
            .count() as u64;
        let lineages = events
            .iter()
            .filter(|(_, ev)| matches!(ev, TapEvent::Qos(TapQosEvent::FrameLineage { .. })))
            .count() as u64;
        assert_eq!(flv_tag_units, report.tags_received);
        assert_eq!(lineages, report.frames_emitted);
    }

    // 2. Enhanced FLV v2 multi-codec matrix (HEVC, AV1, VP9, VP8 + Opus with ?modEx=1)
    for (slug, codec) in [
        ("hevc_opus", VideoCodecCommon::HEVC),
        ("av1_opus", VideoCodecCommon::AV1),
        ("vp9_opus", VideoCodecCommon::VP9),
        ("vp8_opus", VideoCodecCommon::VP8),
    ] {
        let (stream_id, pub_resp) = env.open_publisher("live", slug).await;
        let mut seq = build_enhanced_gop(codec);
        let trailing_live = seq.split_off(4);
        for f in seq {
            pub_resp.frame_sender.send(f).await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(20)).await;

        let url = Url::parse(&format!(
            "http://{}/live_stream/v1/live/{slug}.flv?modEx=1",
            env.addr
        ))
        .unwrap();
        let (mut sink, mut rx) = FuturesMpscMediaSink::channel(16);

        let sc_tx = env.sc_tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(25)).await;
            for f in trailing_live {
                pub_resp.frame_sender.send(f).await.unwrap();
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
            drop(pub_resp);
            let (tx, rx_done) = oneshot::channel();
            let _ = sc_tx.send(StreamCenterEvent::Unpublish {
                stream_id,
                result_sender: tx,
            });
            let _ = rx_done.await;
        });

        let report = HttpFlvClient::<B>::default()
            .pull_into_sink(&url, &mut sink)
            .await
            .unwrap();
        drop(sink);

        assert!(
            report.tags_received >= 5,
            "codec={codec:?}, tags={}",
            report.tags_received
        );
        assert_eq!(
            report.tags_received, report.frames_emitted,
            "codec={codec:?}"
        );

        let mut received = Vec::new();
        while let Some(item) = rx.next().await {
            received.push(item.frame);
        }
        assert!(
            received
                .iter()
                .any(|f| f.video_codec_id() == Some(codec) && f.is_video_key_frame()),
            "missing keyframe for {codec:?}"
        );
        let video_kf = received
            .iter()
            .find(|f| f.video_codec_id() == Some(codec))
            .unwrap();
        assert_eq!(
            video_kf.get_decode_timestamp_ns(),
            40_600_000,
            "ModEx sub-ms DTS preserved for {codec:?}"
        );
        let opus_frame = received
            .iter()
            .find(|f| f.audio_codec_id() == Some(AudioCodecCommon::OPUS))
            .unwrap();
        assert_eq!(
            opus_frame.get_presentation_timestamp_ns(),
            45_300_000,
            "ModEx sub-ms Opus timestamp preserved for {codec:?}"
        );
    }

    // 3. ClientControl::Stop graceful cancellation on an active unending live stream + 404 check
    {
        let (stream_id, pub_resp) = env.open_publisher("live", "ongoing").await;
        let mut seq = build_enhanced_gop(VideoCodecCommon::VP8);
        let trailing_live = seq.split_off(4);
        for f in seq {
            pub_resp.frame_sender.send(f).await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(20)).await;

        let url = Url::parse(&format!(
            "http://{}/live_stream/v1/live/ongoing.flv?enhanced=1",
            env.addr
        ))
        .unwrap();
        let (mut sink, mut rx) = FuturesMpscMediaSink::channel(16);
        let (ctrl_tx, mut ctrl_rx) = mpsc::channel(4);

        let pull_task = tokio::spawn(async move {
            HttpFlvClient::<B>::new(HttpFlvClientConfig {
                read_idle_timeout: Duration::from_secs(30),
                ..Default::default()
            })
            .pull(&url, &mut sink, Some(&mut ctrl_rx))
            .await
        });

        tokio::time::sleep(Duration::from_millis(25)).await;
        for f in trailing_live {
            pub_resp.frame_sender.send(f).await.unwrap();
        }

        // Wait until first keyframe arrives on sink, then send ClientControl::Stop
        let mut saw_video = false;
        while let Some(item) = rx.next().await {
            if item.frame.is_video_key_frame() {
                saw_video = true;
                break;
            }
        }
        assert!(saw_video);
        ctrl_tx.send(ClientControl::Stop).await.unwrap();

        let report = tokio::time::timeout(Duration::from_secs(2), pull_task)
            .await
            .expect("pull must stop promptly on ClientControl::Stop")
            .unwrap()
            .unwrap();
        assert!(report.frames_emitted >= 3);

        env.close_publisher(stream_id, pub_resp).await;

        // Non-existent stream returns typed 404 UnexpectedHttpStatus
        let missing_url = Url::parse(&format!(
            "http://{}/live_stream/v1/live/not_found_404.flv",
            env.addr
        ))
        .unwrap();
        let (mut sink404, _rx404) = FuturesMpscMediaSink::channel(4);
        let err = HttpFlvClient::<B>::default()
            .pull_into_sink(&missing_url, &mut sink404)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            HttpFlvClientError::UnexpectedHttpStatus { status: 404, .. }
        ));
    }
}

#[tokio::test]
async fn test_httpflv_e2e_native_http1_backend() {
    assert_multicodec_pull_suite::<NativeHttp1Backend>().await;
}

#[cfg(feature = "hyper-client")]
#[tokio::test]
async fn test_httpflv_e2e_hyper_http_backend() {
    assert_multicodec_pull_suite::<client_utils::http::hyper_backend::HyperHttpBackend>().await;
}
