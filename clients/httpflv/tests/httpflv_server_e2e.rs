//! End-to-end HTTP-FLV live pull & `WireTap` lineage integration tests against `http-server` + `StreamCenter`.
//!
//! Exercises both `NativeHttp1Backend` and `HyperHttpBackend` (when `hyper-client` is enabled) across:
//! - Legacy H.264 (`AVC`) + AAC live stream
//! - Enhanced FLV v2 `HEVC` (`hvc1`), `AV1` (`av01`), `VP9` (`vp09`), `VP8` (`vp08`) + `Opus` with `?flv=enhanced-modex`
//! - `ClientControl::Stop` graceful mid-stream cancellation
//! - HTTP `404` error handling and full `WireTap` (`TcpConnected`, `HttpRawHead`, `FlvTag`, `FrameLineage`) verification.

use std::{net::SocketAddr, num::NonZeroU32, time::Duration};

use client_utils::{
    http::{HttpClientBackend, native::NativeHttp1Backend},
    sink::{ClientControl, SequencedMediaFrame, frame_channel},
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
use http_server::server::HttpServer;
use httpflv_client::{
    client::{HttpFlvClient, HttpFlvClientConfig},
    errors::HttpFlvClientError,
};
use stream_center::{
    control::StreamControl,
    events::{Publication, PublishRequest},
    gop::MediaFrame,
    metadata::StreamMetadata,
    stream_center::{StreamCenter, StreamCenterHandle},
    stream_source::PublishProtocol,
};
use stream_types::{EndpointInfo, StreamIdentifier};
use tokio::{net::TcpListener, sync::mpsc};
use tokio_util::bytes::Bytes;
use url::Url;
use wire_codec::WireDecode;

struct TestHttpFlvEnv {
    addr: SocketAddr,
    center: StreamCenterHandle,
}

impl TestHttpFlvEnv {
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
        tokio::spawn(async move {
            let _ = srv.run_until(Default::default()).await;
        });

        Self { addr, center }
    }

    async fn open_publisher(&self, app: &str, stream_name: &str) -> Publication {
        let stream_id = StreamIdentifier::new(app.to_owned(), stream_name.to_owned()).unwrap();
        self.center
            .publish(PublishRequest {
                endpoint: EndpointInfo::new(Some(format!("pub-{stream_name}")), None),
                ..PublishRequest::new(PublishProtocol::RTMP, stream_id)
            })
            .await
            .unwrap()
    }
}

// The HTTP-FLV body asks for a keyframe after it owns a subscription. Wait for that
// signal before sending the live tail so slow test machines cannot miss the publisher.
async fn send_live_tail(publication: &mut Publication, live: Vec<MediaFrame>) {
    let signal = tokio::time::timeout(Duration::from_secs(3), publication.recv_control())
        .await
        .expect("client failed to subscribe");
    assert!(matches!(signal, Some(StreamControl::RequestKeyFrame)));
    for frame in live {
        publication.send(frame).await.unwrap();
    }
}

fn build_h264_aac_live_sequence() -> Vec<MediaFrame> {
    let sps_nalu = NalUnit::decode_exact(Bytes::from_static(&[
        0x67, 0x42, 0xC0, 0x1E, 0xD9, 0x01, 0x01, 0xFB, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10,
        0x00, 0x00, 0x03, 0x03, 0xC0, 0xF1, 0x42, 0x99, 0x60,
    ]))
    .unwrap();
    let pps_nalu =
        NalUnit::decode_exact(Bytes::from_static(&[0x68, 0xCB, 0x83, 0xCB, 0x20])).unwrap();
    let sps = Sps::try_from(&sps_nalu).unwrap();
    let pps = Pps::try_from((ChromaFormatIdc::Chroma420, &pps_nalu)).unwrap();
    let avcc = AvcDecoderConfigurationRecord::try_from((&sps, &pps)).unwrap();
    let asc = AudioSpecificConfig::parse(&[0x11, 0x90]).unwrap();
    let idr = NalUnit::decode_exact(Bytes::from_static(&[0x65, 0x88, 0x84, 0x00, 0x33])).unwrap();
    let pframe = NalUnit::decode_exact(Bytes::from_static(&[0x41, 0x9A, 0x24, 0x6C])).unwrap();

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
                tools: Default::default(),
            };
            let cfg = VideoConfig::from(Av1VideoConfig::from_sequence_header(&seq, None).unwrap());
            let obus = encode_av1_obus(&[
                seq.to_obu().unwrap(),
                Av1Obu::new(Av1ObuType::Frame, Bytes::from_static(&[0x10, 0x12, 0x34])),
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
                Vp9VideoConfig::from_intra_info(kf_hdr.profile, kf_hdr.intra_info().unwrap())
                    .unwrap();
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
        let mut publication = env.open_publisher("live", "avc_aac").await;
        let mut seq = build_h264_aac_live_sequence();
        let trailing_live = seq.split_off(5);
        for f in seq {
            publication.send(f).await.unwrap();
        }

        let url = Url::parse(&format!(
            "http://{}/live_stream/v1/live/avc_aac.flv",
            env.addr
        ))
        .unwrap();
        let tap = MemoryTap::new();
        let (mut sink, mut rx) = frame_channel(32);

        let publisher = tokio::spawn(async move {
            send_live_tail(&mut publication, trailing_live).await;
            publication.close().await.unwrap();
        });

        let report = HttpFlvClient::<B>::default()
            .with_tap(tap.clone())
            .pull_into_sink(&url, &mut sink)
            .await
            .unwrap();
        publisher.await.unwrap();
        drop(sink);

        assert_eq!(report.response_head.status, 200);
        assert_eq!(
            report.response_head.header("content-type"),
            Some("video/x-flv")
        );
        // Unpublish flushes the last queued frame even without a subsequent A/V pair.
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

    // 2. Enhanced FLV v2 multi-codec matrix (HEVC, AV1, VP9, VP8 + Opus with ?flv=enhanced-modex)
    for (slug, codec) in [
        ("hevc_opus", VideoCodecCommon::HEVC),
        ("av1_opus", VideoCodecCommon::AV1),
        ("vp9_opus", VideoCodecCommon::VP9),
        ("vp8_opus", VideoCodecCommon::VP8),
    ] {
        let mut publication = env.open_publisher("live", slug).await;
        let mut seq = build_enhanced_gop(codec);
        let trailing_live = seq.split_off(4);
        for f in seq {
            publication.send(f).await.unwrap();
        }

        let url = Url::parse(&format!(
            "http://{}/live_stream/v1/live/{slug}.flv?flv=enhanced-modex",
            env.addr
        ))
        .unwrap();
        let (mut sink, mut rx) = frame_channel(16);

        let publisher = tokio::spawn(async move {
            send_live_tail(&mut publication, trailing_live).await;
            publication.close().await.unwrap();
        });

        let report = HttpFlvClient::<B>::default()
            .pull_into_sink(&url, &mut sink)
            .await
            .unwrap();
        publisher.await.unwrap();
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
        // Zero bootstrap headers do not anchor the delivery. The first
        // video sample at 40.6 ms sets one whole-ms origin for both tracks.
        assert_eq!(
            video_kf.get_decode_timestamp_ns(),
            600_000,
            "ModEx sub-ms DTS preserved for {codec:?}"
        );
        assert_eq!(
            video_kf.get_presentation_timestamp_ns(),
            if codec == VideoCodecCommon::HEVC {
                20_600_000
            } else {
                600_000
            },
            "composition offset preserved for {codec:?}"
        );
        let opus_frame = received
            .iter()
            .find(|f| f.audio_codec_id() == Some(AudioCodecCommon::OPUS))
            .unwrap();
        assert_eq!(
            opus_frame.get_presentation_timestamp_ns(),
            5_300_000,
            "ModEx and A/V distance preserved for {codec:?}"
        );
    }

    // 3. ClientControl::Stop graceful cancellation on an active unending live stream + 404 check
    {
        let mut publication = env.open_publisher("live", "ongoing").await;
        let mut seq = build_enhanced_gop(VideoCodecCommon::VP8);
        let trailing_live = seq.split_off(4);
        for f in seq {
            publication.send(f).await.unwrap();
        }

        let url = Url::parse(&format!(
            "http://{}/live_stream/v1/live/ongoing.flv?flv=enhanced",
            env.addr
        ))
        .unwrap();
        let (mut sink, mut rx) = frame_channel(16);
        let (ctrl_tx, mut ctrl_rx) = mpsc::channel(4);

        let pull_task = tokio::spawn(async move {
            HttpFlvClient::<B>::new(HttpFlvClientConfig {
                read_idle_timeout: Duration::from_secs(30),
                ..Default::default()
            })
            .pull(&url, &mut sink, Some(&mut ctrl_rx))
            .await
        });

        send_live_tail(&mut publication, trailing_live).await;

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

        publication.close().await.unwrap();

        // Non-existent stream returns typed 404 UnexpectedHttpStatus
        let missing_url = Url::parse(&format!(
            "http://{}/live_stream/v1/live/not_found_404.flv",
            env.addr
        ))
        .unwrap();
        let (mut sink404, _rx404) = frame_channel(4);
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

#[path = "../../utils/tests/support/blocked.rs"]
mod blocked;

#[tokio::test]
async fn stop_interrupts_a_blocked_http_flv_sink() {
    let env = TestHttpFlvEnv::start().await;
    let mut publication = env.open_publisher("live", "blocked").await;
    let url = Url::parse(&format!(
        "http://{}/live_stream/v1/live/blocked.flv",
        env.addr
    ))
    .unwrap();
    let (mut sink, started) = blocked::blocked_sink();
    let (tx, mut commands) = mpsc::channel(1);
    let client = tokio::spawn(async move {
        HttpFlvClient::<NativeHttp1Backend>::default()
            .pull(&url, &mut sink, Some(&mut commands))
            .await
    });
    send_live_tail(&mut publication, build_h264_aac_live_sequence()).await;
    tokio::time::timeout(Duration::from_secs(3), started)
        .await
        .unwrap()
        .unwrap();
    tx.send(ClientControl::Stop).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), client)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    publication.close().await.unwrap();
}

#[path = "../../rtmp/tests/support/inband.rs"]
mod inband;

// Check the HTTP result, the file header, the actual tag kinds and the first
// decoded samples independently. A config alone is not a delivered track.
async fn assert_flv_selection(
    url: Url,
    video: Option<VideoCodecCommon>,
    audio: Option<AudioCodecCommon>,
) {
    use flv_formats::tag::flv_tag_header::FLVTagType;

    let tap = MemoryTap::new();
    let (mut sink, mut rx) = frame_channel(32);
    let (stop, mut control) = mpsc::channel(1);
    let client = HttpFlvClient::<NativeHttp1Backend>::default().with_tap(tap.clone());
    let pull = async move { client.pull(&url, &mut sink, Some(&mut control)).await };
    let receive = async {
        let (mut got_video, mut got_audio) = (None, None);
        while let Some(item) = rx.next().await {
            match item.frame {
                MediaFrame::Video { frame_info, .. } => got_video = Some(frame_info.codec_id),
                MediaFrame::Audio { frame_info, .. } => got_audio = Some(frame_info.codec_id),
                _ => continue,
            }
            if got_video == video && got_audio == audio {
                stop.send(ClientControl::Stop).await.unwrap();
                break;
            }
        }
        assert_eq!((got_video, got_audio), (video, audio));
    };
    let (result, ()) = tokio::join!(pull, receive);
    let tags: Vec<_> = tap
        .snapshot()
        .iter()
        .filter_map(|(_, event)| match event {
            TapEvent::TransportUnit {
                kind: TapTransportKind::FlvTag { tag_type, .. },
                ..
            } => Some(FLVTagType::try_from(*tag_type).unwrap()),
            _ => None,
        })
        .collect();
    if video.is_none() && audio.is_none() {
        assert!(matches!(
            result,
            Err(HttpFlvClientError::UnexpectedHttpStatus { status: 406 })
        ));
        assert!(tags.is_empty());
        return;
    }
    let report = result.unwrap();
    assert_eq!(report.response_head.status, 200);
    let header = report.flv_header.unwrap();
    assert_eq!(header.has_video(), video.is_some());
    assert_eq!(header.has_audio(), audio.is_some());
    assert_eq!(tags.contains(&FLVTagType::Video), video.is_some());
    assert_eq!(tags.contains(&FLVTagType::Audio), audio.is_some());
    assert_eq!(tags.len() as u64, report.tags_received);
}

#[tokio::test]
async fn standard_flv_preserves_requested_audio_or_rejects_the_whole_request() {
    use AudioCodecCommon::{AAC, AC3, EAC3, OPUS};
    use VideoCodecCommon::{AVC, VP8};

    let env = TestHttpFlvEnv::start().await;
    for (name, audio, frames) in [
        ("avc_aac", AAC, build_h264_aac_live_sequence()),
        ("avc_opus", OPUS, build_enhanced_gop(VP8)),
        ("avc_ac3", AC3, inband::Track::Ac3.frames()),
        ("avc_eac3", EAC3, inband::Track::Eac3.frames()),
    ] {
        let publication = env.open_publisher("live", name).await;
        let video_frames = build_h264_aac_live_sequence()
            .into_iter()
            .filter(MediaFrame::is_video);
        let mut audio_frames = frames.into_iter().filter(MediaFrame::is_audio);
        for frame in video_frames {
            publication.send(frame).await.unwrap();
            if let Some(frame) = audio_frames.next() {
                publication.send(frame).await.unwrap();
            }
        }
        let legacy_audio = (audio == AAC).then_some(AAC);
        let both = legacy_audio.map(|_| AVC);
        for (query, video, audio) in [
            ("flv=standard", both, legacy_audio),
            ("flv=standard&tracks=auto", both, legacy_audio),
            ("flv=standard&tracks=audio", None, legacy_audio),
            ("flv=standard&tracks=video", Some(AVC), None),
            ("flv=enhanced", Some(AVC), Some(audio)),
        ] {
            let url = format!("http://{}/live_stream/v1/live/{name}.flv?{query}", env.addr);
            tokio::time::timeout(
                Duration::from_secs(5),
                assert_flv_selection(url.parse().unwrap(), video, audio),
            )
            .await
            .unwrap_or_else(|_| panic!("HTTP-FLV stalled on {name} {query}"));
        }
        publication.close().await.unwrap();
    }
}

#[tokio::test]
async fn inband_audio_http_flv_preserves_first_sample_and_rejects_legacy_ac3() {
    use inband::Track;
    let env = TestHttpFlvEnv::start().await;
    for (name, track, mode) in [
        ("mp3_legacy", Track::Mp3, "standard"),
        ("mp3_fourcc", Track::Mp3, "enhanced"),
        ("ac3_surround", Track::Ac3, "enhanced-modex"),
        ("eac3_mono", Track::Eac3, "enhanced"),
    ] {
        tokio::time::timeout(Duration::from_secs(5), async {
            let publication = env.open_publisher("live", name).await;
            let mut frames = track.frames();
            let live = frames.pop().unwrap();
            for frame in frames {
                publication.send(frame).await.unwrap();
            }
            let url = |mode| {
                Url::parse(&format!(
                    "http://{}/live_stream/v1/live/{name}.flv?tracks=audio&flv={mode}",
                    env.addr
                ))
                .unwrap()
            };
            if matches!(track, Track::Ac3 | Track::Eac3) {
                let (mut sink, mut rx) = frame_channel(4);
                let result = HttpFlvClient::<NativeHttp1Backend>::default()
                    .pull_into_sink(&url("standard"), &mut sink)
                    .await;
                assert!(matches!(
                    result,
                    Err(HttpFlvClientError::UnexpectedHttpStatus { status: 406 })
                ));
                drop(sink);
                assert!(rx.next().await.is_none());
            }
            let (mut sink, mut rx) = frame_channel(8);
            let tap = MemoryTap::new();
            let client = HttpFlvClient::<NativeHttp1Backend>::default().with_tap(tap.clone());
            let source = url(mode);
            let pull = tokio::spawn(async move { client.pull_into_sink(&source, &mut sink).await });
            track.expect_first(&mut rx).await;
            publication.send(live).await.unwrap();
            publication.close().await.unwrap();
            track.expect_sample(&mut rx, 1).await;
            assert!(rx.next().await.is_none());
            let report = pull.await.unwrap().unwrap();
            assert_eq!(report.response_head.status, 200);
            let header = report.flv_header.unwrap();
            assert!(header.has_audio() && !header.has_video());
            assert_eq!(report.tags_received, 2);
            assert_eq!(report.frames_emitted, 3);
            inband::assert_delivery(&tap, track, mode != "standard", TapDir::Rx);
        })
        .await
        .unwrap_or_else(|_| panic!("HTTP-FLV audio stalled on {name}"));
    }
}
