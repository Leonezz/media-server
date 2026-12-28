//! End-to-end `moq-client` (`push` + `pull` + `fetch`) <-> `moq-server` + `StreamCenter`
//! closed-loop integration tests.
//!
//! Verifies:
//! 1. All 5 video codecs (`H.264/AVC`, `HEVC`, `AV1`, `VP9`, `VP8`) + both `Opus` and `AAC` audio
//!    across dual QUIC underlays (`Raw QUIC` `moqt://` <-> `WebTransport/H3` `https://`), asserting
//!    W3C `serverCertificateHashes` SHA-256 pinning and full `WireTap` telemetry (`QuicEstablished`,
//!    `MoqtControl`, `MsfCatalog`, `MoqObject`, and 1:1 `FrameLineage`).
//! 2. `MoqPublishMode::PublishNamespace` (`PUBLISH_NAMESPACE` -> server-initiated odd-`RequestId`
//!    `SUBSCRIBE`s) + MSF group-mapped audio subgroups +
//!    subscriber `ClientControl::RequestKeyFrame` (`REQUEST_UPDATE` `NewGroupRequest`).
//! 3. Absolute and latest-group history (`TRACK_STATUS`, `FETCH`, `REQUEST_OK` and `FETCH_HEADER`)
//!    and MOQT `AuthToken` authentication (`RequestErrorCode::Unauthorized` rejection
//!    without token for both `PUBLISH` and `FETCH`, success with `AuthToken::UseValue`).

use std::{
    net::{IpAddr, Ipv4Addr},
    num::NonZeroU32,
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::Duration,
};

use client_utils::{
    errors::{ClientUtilsError, NetworkError},
    sink::{ClientControl, SequencedMediaFrame, frame_channel},
    tap::{
        MemoryTap, TapDir, TapEvent, TapHandshakeEvent, TapMoqDelivery, TapQosEvent,
        TapSignalingEvent, TapTransportKind,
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
use codec_vp8::vpcc::{VpBitDepth, VpCodecConfigurationRecord};
use codec_vp9::header::{
    Vp9ColorConfig, Vp9ColorRange, Vp9ColorSpace, Vp9FrameHeader, Vp9FrameHeaderKind,
    Vp9IntraFrameInfo, Vp9Profile,
};
use futures::{Sink, StreamExt};
use moq_client::{
    client::{MoqCertVerification, MoqClient, MoqClientConfig},
    engine::MoqPublishMode,
    errors::{MoqClientError, TimeoutStage},
};
use moq_formats::transport::{
    error_codes::RequestErrorCode,
    params::{AuthToken, GroupOrder, LocationFilter},
};
use moq_proto::connection_driver::ConnectionClose;
use moq_server::{config::MoqServerConfig, server::MoqServer};
use server_utils::auth::{
    AdmissionService, AuthCredential, AuthError, AuthFuture, AuthRequest, Authenticator,
};
use stream_center::{
    events::{PublishRequest, SubscribeRequest},
    gop::MediaFrame,
    stream_center::{StreamCenter, StreamCenterHandle},
    stream_source::{PlayProtocol, PublishProtocol},
};
use stream_types::{PlaybackOptions, StreamIdentifier};
use tokio::{
    sync::{mpsc, oneshot},
    time::{Instant, interval, timeout},
};
use tokio_util::bytes::Bytes;
use wire_codec::WireDecode;

#[path = "../../../servers/utils/tests/support/services.rs"]
mod services_owner;
use services_owner::ServiceTasks;

struct TestMoqEnv {
    tasks: ServiceTasks,
    port: u16,
    cert_hashes: Vec<String>,
    center: StreamCenterHandle,
}

impl TestMoqEnv {
    async fn start(auth: Option<AdmissionService>) -> Self {
        let stream_center = StreamCenter::new();
        let center = stream_center.handle();
        let mut tasks = ServiceTasks::new(stream_center);

        let moq_srv = MoqServer::new(
            MoqServerConfig {
                address: IpAddr::V4(Ipv4Addr::LOCALHOST),
                port: 0,
                ..Default::default()
            },
            center.clone(),
            auth.unwrap_or_else(AdmissionService::local_development),
        );

        let moq_srv = moq_srv.prepare(tasks.cancellation()).await.unwrap();
        let port = moq_srv.bound_port();
        let cert_hashes = moq_srv.cert_hashes_handle().current_sha256_hashes();
        tasks.start(|stop| moq_srv.run_until(stop));

        Self {
            tasks,
            port,
            cert_hashes,
            center,
        }
    }

    fn raw_quic_url(&self, app: &str, stream: &str) -> String {
        format!("moqt://127.0.0.1:{}/moq/{app}/{stream}", self.port)
    }

    fn webtransport_url(&self, app: &str, stream: &str) -> String {
        format!("https://127.0.0.1:{}/moq/{app}/{stream}", self.port)
    }

    async fn wait_stream_ready(&self, app: &str, stream: &str) {
        let deadline = Instant::now() + Duration::from_secs(4);
        let id = StreamIdentifier::new(app.to_owned(), stream.to_owned()).unwrap();
        loop {
            if let Ok(desc) = self.center.describe(&id).await
                && (desc.video_config.is_some() || desc.audio_config.is_some())
            {
                return;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for '{app}/{stream}' to register in StreamCenter"
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

fn build_h264_sps_pps_320x192() -> (NalUnit, NalUnit, AvcDecoderConfigurationRecord) {
    let sps = NalUnit::decode_exact(Bytes::from_static(&[
        0x67, 0x42, 0xC0, 0x1E, 0xD9, 0x01, 0x41, 0xFB, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10,
        0x00, 0x00, 0x03, 0x03, 0xC0, 0xF1, 0x42, 0x99, 0x60,
    ]))
    .unwrap();
    let pps = NalUnit::decode_exact(Bytes::from_static(&[0x68, 0xCB, 0x83, 0xCB, 0x20])).unwrap();
    let parsed_sps = Sps::try_from(&sps).unwrap();
    let parsed_pps = Pps::try_from((ChromaFormatIdc::Chroma420, &pps)).unwrap();
    let avcc = AvcDecoderConfigurationRecord::try_from((&parsed_sps, &parsed_pps)).unwrap();
    (sps, pps, avcc)
}

fn build_video_generator(
    video_codec: VideoCodecCommon,
) -> (VideoConfig, Box<dyn Fn(u64) -> MediaFrame + Send>) {
    match video_codec {
        VideoCodecCommon::AVC => {
            let (sps, pps, avcc) = build_h264_sps_pps_320x192();
            let idr = NalUnit::decode_exact(Bytes::from_static(&[
                0x65, 0x88, 0x84, 0x00, 0x10, 0xAA, 0xBB, 0xCC,
            ]))
            .unwrap();
            (
                VideoConfig::from(avcc),
                Box::new(move |ts_ms| MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(
                        VideoCodecCommon::AVC,
                        FrameType::KeyFrame,
                        MediaFrameTimestamp::with_timestamp_ms(ts_ms),
                    ),
                    payload: VideoFrameUnit::H264 {
                        nal_units: vec![sps.clone(), pps.clone(), idr.clone()],
                    },
                }),
            )
        }
        VideoCodecCommon::HEVC => {
            let vps = HevcVps::default();
            let sps = HevcSps::minimal_main(
                NonZeroU32::new(640).unwrap(),
                NonZeroU32::new(360).unwrap(),
                HevcProfileTierLevel::default(),
            );
            let pps = HevcPps::default();
            let cfg = VideoConfig::from(HevcVideoConfig {
                vps: Some(vps),
                sps: Some(sps),
                pps: Some(pps),
                hvcc: None,
            });
            (
                cfg,
                Box::new(|ts_ms| MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(
                        VideoCodecCommon::HEVC,
                        FrameType::KeyFrame,
                        MediaFrameTimestamp::with_timestamp_ms(ts_ms),
                    ),
                    payload: VideoFrameUnit::Hevc {
                        nal_units: vec![HevcNalUnit::new(
                            HevcNaluHeader::new(HevcNaluType::IdrWRadl),
                            Bytes::from(vec![0x77; 256]),
                        )],
                    },
                }),
            )
        }
        VideoCodecCommon::AV1 => {
            let seq = Av1SequenceHeader {
                seq_profile: Av1Profile::Main,
                still_picture: false,
                reduced_still_picture_header: false,
                seq_level_idx_0: Av1Level::LEVEL_4_0,
                seq_tier_0: Av1Tier::Main,
                initial_display_delay_minus_1_0: None,
                max_frame_width: NonZeroU32::new(640).unwrap(),
                max_frame_height: NonZeroU32::new(360).unwrap(),
                color_config: Av1ColorConfig::default(),
                film_grain_params_present: false,
                tools: Default::default(),
            };
            let cfg = VideoConfig::from(Av1VideoConfig::from_sequence_header(&seq, None).unwrap());
            let obus = encode_av1_obus(&[
                seq.to_obu().unwrap(),
                // show_existing_frame = 0, frame_type = KEY_FRAME.
                Av1Obu::new(Av1ObuType::Frame, Bytes::from(vec![0x13; 256])),
            ]);
            (
                cfg,
                Box::new(move |ts_ms| MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(
                        VideoCodecCommon::AV1,
                        FrameType::KeyFrame,
                        MediaFrameTimestamp::with_timestamp_ms(ts_ms),
                    ),
                    payload: VideoFrameUnit::Av1 {
                        frame: obus.clone(),
                    },
                }),
            )
        }
        VideoCodecCommon::VP9 => {
            let kf_hdr = Vp9FrameHeader {
                profile: Vp9Profile::Profile0,
                kind: Vp9FrameHeaderKind::KeyFrame {
                    show_frame: true,
                    error_resilient_mode: false,
                    info: Vp9IntraFrameInfo {
                        color_config: Vp9ColorConfig {
                            bit_depth: VpBitDepth::Bit8,
                            color_space: Vp9ColorSpace::Bt709,
                            color_range: Vp9ColorRange::StudioSwing,
                            subsampling_x: true,
                            subsampling_y: true,
                        },
                        width: NonZeroU32::new(640).unwrap(),
                        height: NonZeroU32::new(360).unwrap(),
                        render_width: NonZeroU32::new(640).unwrap(),
                        render_height: NonZeroU32::new(360).unwrap(),
                    },
                },
            };
            let vp9_cfg =
                Vp9VideoConfig::from_intra_info(kf_hdr.profile, kf_hdr.intra_info().unwrap())
                    .unwrap();
            let raw_vp9 = Bytes::from(kf_hdr.encode_prefix_with_tail(&[0x55; 256]).unwrap());
            (
                VideoConfig::Vp9(vp9_cfg),
                Box::new(move |ts_ms| MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(
                        VideoCodecCommon::VP9,
                        FrameType::KeyFrame,
                        MediaFrameTimestamp::with_timestamp_ms(ts_ms),
                    ),
                    payload: VideoFrameUnit::Vp9 {
                        frame: raw_vp9.clone(),
                    },
                }),
            )
        }
        VideoCodecCommon::VP8 => {
            let cfg = VideoConfig::Vp8(Vp8VideoConfig::from_vpcc(
                VpCodecConfigurationRecord::vp8_default(),
            ));
            let mut raw = vec![0x50, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x80, 0x02, 0x68, 0x01];
            raw.resize(256, 0x2A);
            let raw_bytes = Bytes::from(raw);
            (
                cfg,
                Box::new(move |ts_ms| MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(
                        VideoCodecCommon::VP8,
                        FrameType::KeyFrame,
                        MediaFrameTimestamp::with_timestamp_ms(ts_ms),
                    ),
                    payload: VideoFrameUnit::Vp8 {
                        frame: raw_bytes.clone(),
                    },
                }),
            )
        }
        other => unreachable!("{other:?}"),
    }
}

fn build_audio_generator(
    audio_codec: AudioCodecCommon,
) -> (MediaFrame, Box<dyn Fn(u64, u8) -> MediaFrame + Send>) {
    let afmt = AudioFormat {
        sample_rate: SampleRate::Hz48000,
        sample_format: SampleFormat::S16,
        channels: ChannelLayout::Stereo,
    };
    match audio_codec {
        AudioCodecCommon::OPUS => (
            MediaFrame::AudioConfig {
                timestamp_nano: 0,
                audio_format: afmt,
                config: Box::new(AudioConfig::Opus(OpusConfig::default())),
            },
            Box::new(move |ts_ms, tag| MediaFrame::Audio {
                frame_info: AudioFrameInfo::new(
                    AudioCodecCommon::OPUS,
                    FrameType::CodedFrames,
                    SampleRate::Hz48000,
                    SampleFormat::S16,
                    ChannelLayout::Stereo,
                    ts_ms * 1_000_000,
                ),
                payload: Bytes::from(vec![0xFC, tag, tag.wrapping_add(1), tag.wrapping_add(2)]),
            }),
        ),
        AudioCodecCommon::AAC => {
            // AAC-LC 48kHz Stereo AudioSpecificConfig (`0x11, 0x90`)
            let asc = AudioSpecificConfig::parse(&[0x11, 0x90]).unwrap();
            (
                MediaFrame::AudioConfig {
                    timestamp_nano: 0,
                    audio_format: afmt,
                    config: Box::new(AudioConfig::AAC(Box::new(asc))),
                },
                Box::new(move |ts_ms, tag| MediaFrame::Audio {
                    frame_info: AudioFrameInfo::new(
                        AudioCodecCommon::AAC,
                        FrameType::CodedFrames,
                        SampleRate::Hz48000,
                        SampleFormat::S16,
                        ChannelLayout::Stereo,
                        ts_ms * 1_000_000,
                    ),
                    payload: Bytes::from(vec![0x21, 0x10, 0x04, 0x60, tag]),
                }),
            )
        }
        other => unreachable!("{other:?}"),
    }
}

#[tokio::test]
async fn test_moq_multicodec_push_and_pull_dual_underlay_with_wire_tap() {
    let env = TestMoqEnv::start(None).await;

    let cases = [
        (VideoCodecCommon::AVC, AudioCodecCommon::OPUS, true),
        (VideoCodecCommon::HEVC, AudioCodecCommon::AAC, false),
        (VideoCodecCommon::AV1, AudioCodecCommon::OPUS, true),
        (VideoCodecCommon::VP9, AudioCodecCommon::AAC, false),
        (VideoCodecCommon::VP8, AudioCodecCommon::OPUS, true),
    ];

    for (idx, (vcodec, acodec, raw_push_wt_pull)) in cases.into_iter().enumerate() {
        let stream_name = format!("codec_case_{idx}");
        let (push_url, pull_url, expected_pub_underlay, expected_sub_underlay) = if raw_push_wt_pull
        {
            (
                env.raw_quic_url("live", &stream_name),
                env.webtransport_url("live", &stream_name),
                "raw_quic",
                "webtransport",
            )
        } else {
            (
                env.webtransport_url("live", &stream_name),
                env.raw_quic_url("live", &stream_name),
                "webtransport",
                "raw_quic",
            )
        };

        let (vcfg, make_vf) = build_video_generator(vcodec);
        let (acfg_frame, make_af) = build_audio_generator(acodec);

        let pub_tap = MemoryTap::new();
        let pub_client = MoqClient::new(
            MoqClientConfig::default().with_pinned_sha256_hashes(env.cert_hashes.clone()),
        )
        .with_tap(pub_tap.clone());

        let (pub_frame_tx, pub_frame_rx) = mpsc::channel(64);
        let (pub_ctrl_tx, pub_ctrl_rx) = mpsc::channel(8);
        let push_task = tokio::spawn(async move {
            pub_client
                .push(&push_url, pub_frame_rx, Some(pub_ctrl_rx))
                .await
        });

        // Prime initial VideoConfig + AudioConfig + GOP 0 + GOP 1 so StreamCenter registers and caches the stream
        pub_frame_tx
            .send(MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(vcfg),
                layer_id: None,
            })
            .await
            .unwrap();
        pub_frame_tx.send(acfg_frame).await.unwrap();
        pub_frame_tx.send(make_vf(0)).await.unwrap();
        pub_frame_tx.send(make_af(0, 1)).await.unwrap();
        pub_frame_tx.send(make_vf(33)).await.unwrap();
        pub_frame_tx.send(make_af(20, 2)).await.unwrap();
        env.wait_stream_ready("live", &stream_name).await;

        let sub_tap = MemoryTap::new();
        let sub_client = MoqClient::new(
            MoqClientConfig::default().with_pinned_sha256_hashes(env.cert_hashes.clone()),
        )
        .with_tap(sub_tap.clone());
        let (sink, mut sub_rx) = frame_channel(64);
        let (sub_ctrl_tx, sub_ctrl_rx) = mpsc::channel(8);

        let pull_task = tokio::spawn(async move {
            sub_client
                .pull_into_sink(&pull_url, sink, Some(sub_ctrl_rx))
                .await
        });

        let mut got_vcfg = false;
        let mut got_acfg = false;
        let mut got_video: Vec<SequencedMediaFrame> = Vec::new();
        let mut got_audio: Vec<SequencedMediaFrame> = Vec::new();
        let mut ts_ms = 66u64;
        let mut tick = interval(Duration::from_millis(25));
        let deadline = Instant::now() + Duration::from_secs(6);

        while Instant::now() < deadline
            && (!got_vcfg || !got_acfg || got_video.is_empty() || got_audio.is_empty())
        {
            tokio::select! {
                maybe_item = sub_rx.next() => {
                    let Some(item) = maybe_item else { break; };
                    match &item.frame {
                        MediaFrame::VideoConfig { .. } => got_vcfg = true,
                        MediaFrame::AudioConfig { .. } => got_acfg = true,
                        MediaFrame::Video { frame_info, .. } => {
                            assert_eq!(frame_info.codec_id, vcodec);
                            got_video.push(item);
                        }
                        MediaFrame::Audio { frame_info, .. } => {
                            assert_eq!(frame_info.codec_id, acodec);
                            got_audio.push(item);
                        }
                        MediaFrame::Metadata { .. } => {}
                    }
                }
                _ = tick.tick() => {
                    let _ = pub_frame_tx.try_send(make_vf(ts_ms));
                    let _ = pub_frame_tx.try_send(make_af(ts_ms, (ts_ms & 0xFF) as u8));
                    ts_ms += 33;
                }
            }
        }

        assert!(got_vcfg, "missing VideoConfig for {vcodec:?}");
        assert!(got_acfg, "missing AudioConfig for {acodec:?}");
        assert!(!got_video.is_empty(), "missing Video frame for {vcodec:?}");
        assert!(!got_audio.is_empty(), "missing Audio frame for {acodec:?}");
        assert!(
            got_audio[0].frame.get_decode_timestamp_ns()
                <= got_video[0]
                    .frame
                    .get_decode_timestamp_ns()
                    .saturating_add(100_000_000),
            "expected startup audio to arrive with video without a gap for {acodec:?}"
        );

        sub_ctrl_tx.send(ClientControl::Stop).await.unwrap();
        let pull_report = timeout(Duration::from_secs(3), pull_task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(pull_report.frames_delivered > 0);
        assert!(pull_report.bytes_received > 0);
        assert!(pull_report.bytes_sent > 0);
        pub_ctrl_tx.send(ClientControl::Stop).await.unwrap();
        drop(pub_frame_tx);
        let push_report = timeout(Duration::from_secs(3), push_task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(push_report.frames_published > 0);
        assert!(push_report.bytes_sent > 0);
        assert!(push_report.bytes_received > 0);

        // Verify publisher & subscriber WireTap events
        let pub_events = pub_tap.snapshot();
        assert!(pub_events.iter().any(|(_, e)| matches!(
            e,
            TapEvent::Handshake(TapHandshakeEvent::QuicEstablished { underlay, .. })
                if *underlay == expected_pub_underlay
        )));
        assert!(pub_events.iter().any(|(_, e)| matches!(
            e,
            TapEvent::Signaling(TapSignalingEvent::MoqtControl {
                direction: TapDir::Tx,
                msg_kind: "PUBLISH",
                ..
            })
        )));

        let sub_events = sub_tap.snapshot();
        assert!(sub_events.iter().any(|(_, e)| matches!(
            e,
            TapEvent::Handshake(TapHandshakeEvent::QuicEstablished { underlay, .. })
                if *underlay == expected_sub_underlay
        )));
        assert!(sub_events.iter().any(|(_, e)| matches!(
            e,
            TapEvent::Signaling(TapSignalingEvent::MsfCatalog {
                direction: TapDir::Rx,
                ..
            })
        )));
        assert!(sub_events.iter().any(|(_, e)| matches!(
            e,
            TapEvent::TransportUnit {
                direction: TapDir::Rx,
                kind: TapTransportKind::MoqObject {
                    delivery: TapMoqDelivery::Subgroup { subgroup_id: 0, .. }
                        | TapMoqDelivery::Fill {
                            subgroup_id: Some(0),
                            ..
                        },
                    ..
                },
                ..
            }
        )));
        let first_video_seq = got_video[0].frame_seq;
        assert!(sub_events.iter().any(|(_, e)| matches!(
            e,
            TapEvent::Qos(TapQosEvent::FrameLineage { frame_seq, .. })
                if *frame_seq == first_video_seq
        )));
    }
    env.tasks.shutdown().await;
}

#[tokio::test]
async fn queued_audio_above_path_mtu_drains_on_both_transports() {
    let env = TestMoqEnv::start(None).await;
    let config = MoqClientConfig::default().with_pinned_sha256_hashes(env.cert_hashes.clone());
    let client = MoqClient::new(config);
    for (underlay, url) in [
        ("raw_quic", env.raw_quic_url("live", "oversized_quic")),
        ("webtransport", env.webtransport_url("live", "oversized_wt")),
    ] {
        let (config, make_audio) = build_audio_generator(AudioCodecCommon::OPUS);
        let mut audio = make_audio(0, 1);
        let MediaFrame::Audio { payload, .. } = &mut audio else {
            unreachable!()
        };
        *payload = Bytes::from(vec![0x84; 4096]);
        let (tx, rx) = mpsc::channel(2);
        tx.send(config).await.unwrap();
        tx.send(audio).await.unwrap();
        drop(tx);
        // EOF may arrive before REQUEST_OK releases the queued object.
        let report = timeout(Duration::from_secs(10), client.push(&url, rx, None))
            .await
            .expect("publication did not terminate")
            .unwrap();
        assert_eq!(report.frames_published, 1, "{underlay}");
        assert!(report.bytes_sent > 4096, "{underlay}");
    }
    env.tasks.shutdown().await;
}

#[tokio::test]
async fn test_moq_publish_namespace_audio_subgroups_and_keyframe_request() {
    let env = TestMoqEnv::start(None).await;
    let push_url = env.raw_quic_url("live", "pub_ns_subgroup");
    let pull_url = env.webtransport_url("live", "pub_ns_subgroup");

    let (vcfg, make_vf) = build_video_generator(VideoCodecCommon::AVC);
    let (acfg_frame, make_af) = build_audio_generator(AudioCodecCommon::OPUS);

    let pub_tap = MemoryTap::new();
    let mut pub_cfg = MoqClientConfig::default().with_pinned_sha256_hashes(env.cert_hashes.clone());
    pub_cfg.publish_mode = MoqPublishMode::PublishNamespace;
    let pub_client = MoqClient::new(pub_cfg).with_tap(pub_tap.clone());

    let (pub_frame_tx, pub_frame_rx) = mpsc::channel(64);
    let push_task =
        tokio::spawn(async move { pub_client.push(&push_url, pub_frame_rx, None).await });

    pub_frame_tx
        .send(MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(vcfg),
            layer_id: None,
        })
        .await
        .unwrap();
    pub_frame_tx.send(acfg_frame).await.unwrap();
    pub_frame_tx.send(make_vf(0)).await.unwrap();
    pub_frame_tx.send(make_af(0, 10)).await.unwrap();
    env.wait_stream_ready("live", "pub_ns_subgroup").await;

    let sub_tap = MemoryTap::new();
    let sub_client = MoqClient::new(
        MoqClientConfig::default().with_pinned_sha256_hashes(env.cert_hashes.clone()),
    )
    .with_tap(sub_tap.clone());
    let (sink, mut sub_rx) = frame_channel(64);
    let (sub_ctrl_tx, sub_ctrl_rx) = mpsc::channel(8);
    let pull_task = tokio::spawn(async move {
        sub_client
            .pull_into_sink(&pull_url, sink, Some(sub_ctrl_rx))
            .await
    });

    let mut got_video = false;
    let mut got_audio = false;
    let mut ts_ms = 33u64;
    let mut tick = interval(Duration::from_millis(25));
    let deadline = Instant::now() + Duration::from_secs(6);

    while Instant::now() < deadline && (!got_video || !got_audio) {
        tokio::select! {
            maybe_item = sub_rx.next() => {
                let Some(item) = maybe_item else { break; };
                match item.frame {
                    MediaFrame::Video { .. } => got_video = true,
                    MediaFrame::Audio { payload, .. } => {
                        // Wait for an actual live subgroup after any initial Fill.
                        got_audio |= pub_tap.snapshot().iter().any(|(_, event)| matches!(
                            event,
                            TapEvent::TransportUnit {
                                direction: TapDir::Tx,
                                kind: TapTransportKind::MoqObject {
                                    delivery: TapMoqDelivery::Subgroup { subgroup_id: 0, .. }, ..
                                },
                                payload: bytes, ..
                            } if *bytes == payload
                        ));
                    }
                    _ => {}
                }
            }
            _ = tick.tick() => {
                let _ = pub_frame_tx.try_send(make_vf(ts_ms));
                let _ = pub_frame_tx.try_send(make_af(ts_ms, (ts_ms & 0xFF) as u8));
                ts_ms += 33;
            }
        }
    }

    assert!(got_video, "missing video over PUBLISH_NAMESPACE");
    assert!(
        got_audio,
        "missing live audio subgroup over PUBLISH_NAMESPACE"
    );

    // Issue ClientControl::RequestKeyFrame -> verifies subscriber transmits REQUEST_UPDATE(NewGroupRequest)
    sub_ctrl_tx
        .send(ClientControl::RequestKeyFrame)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;

    sub_ctrl_tx.send(ClientControl::Stop).await.unwrap();
    timeout(Duration::from_secs(3), pull_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    drop(pub_frame_tx);
    timeout(Duration::from_secs(3), push_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();

    // Verify publisher emitted PUBLISH_NAMESPACE.
    let pub_events = pub_tap.snapshot();
    assert!(pub_events.iter().any(|(_, e)| matches!(
        e,
        TapEvent::Signaling(TapSignalingEvent::MoqtControl {
            direction: TapDir::Tx,
            msg_kind: "PUBLISH_NAMESPACE",
            ..
        })
    )));

    // Verify subscriber transmitted REQUEST_UPDATE on RequestKeyFrame
    let sub_events = sub_tap.snapshot();
    assert!(sub_events.iter().any(|(_, e)| matches!(
        e,
        TapEvent::Signaling(TapSignalingEvent::MoqtControl {
            direction: TapDir::Tx,
            msg_kind: "REQUEST_UPDATE",
            ..
        })
    )));
    env.tasks.shutdown().await;
}

#[derive(Debug)]
struct StaticMoqAuth {
    expected_token: &'static [u8],
}

impl Authenticator for StaticMoqAuth {
    fn authenticate<'a>(&'a self, request: &'a AuthRequest<'_>) -> AuthFuture<'a> {
        Box::pin(async move {
            match request.credential {
                AuthCredential::Moq {
                    token_type: 37,
                    value,
                } if value == self.expected_token => {
                    Ok(server_utils::auth::Identity::authenticated("test", "owner"))
                }
                _ => Err(AuthError::unauthorized("missing or invalid MOQT token")),
            }
        })
    }
}

fn assert_latest_group_wire(
    tap: &MemoryTap,
    name: &str,
    credential: &AuthToken,
) -> moq_formats::primitives::Location {
    use moq_formats::{
        primitives::{Location, ObjectId},
        transport::{messages::RequestStreamMessage as Message, params::MessageParameter},
    };

    let events = tap.snapshot();
    let controls: Vec<_> = events
        .iter()
        .enumerate()
        .filter_map(|(index, (_, event))| {
            let TapEvent::Signaling(TapSignalingEvent::MoqtControl {
                direction,
                stream_id,
                msg_kind,
                raw_bytes,
            }) = event
            else {
                return None;
            };
            if *msg_kind == "SETUP" {
                return None;
            }
            let message = Message::decode_exact(raw_bytes.clone()).unwrap();
            assert_eq!(message.message_name(), *msg_kind);
            Some((index, *direction, *stream_id, message))
        })
        .collect();
    let [
        (_, TapDir::Tx, sub_stream, Message::Subscribe(sub)),
        (_, TapDir::Rx, sub_reply, Message::SubscribeOk(_)),
        (status_index, TapDir::Tx, status_stream, Message::TrackStatus(status)),
        (_, TapDir::Rx, status_reply, Message::RequestOk(snapshot)),
        (fetch_index, TapDir::Tx, fetch_stream, Message::Fetch(fetch)),
        (_, TapDir::Rx, fetch_reply, Message::RequestOk(_)),
    ] = controls.as_slice()
    else {
        panic!(
            "unexpected request sequence: {:?}",
            controls
                .iter()
                .map(|(_, d, id, m)| (d, id, m.message_name()))
                .collect::<Vec<_>>()
        );
    };
    assert_eq!(
        (sub_stream, status_stream, fetch_stream),
        (sub_reply, status_reply, fetch_reply)
    );
    assert!(sub.request_id != status.request_id && status.request_id != fetch.request_id);
    assert_eq!(sub.track.name_str(), Some("catalog"));
    assert_eq!(sub.track.namespace, status.track.namespace);
    assert_eq!(status.track.name_str(), Some(name));
    assert_eq!(status.track, fetch.track);
    assert_eq!(sub.filter(), LocationFilter::NextObject);
    assert_eq!(sub.fill_parameters().is_none(), name == "catalog");
    for params in [&sub.parameters, &status.parameters, &fetch.parameters] {
        assert!(params.iter().any(
            |p| matches!(p, MessageParameter::AuthorizationToken(token) if token == credential)
        ));
    }
    let catalog_index = events
        .iter()
        .position(|(_, event)| {
            matches!(
                event,
                TapEvent::Signaling(TapSignalingEvent::MsfCatalog {
                    direction: TapDir::Rx,
                    ..
                })
            )
        })
        .expect("decoded MSF catalog");
    if name == "catalog" {
        assert!(catalog_index > *fetch_index);
    } else {
        assert!(catalog_index < *status_index);
    }
    let end = snapshot.largest_object().unwrap();
    assert!(end.group.0 > 0);
    let start = Location {
        group: end.group,
        object: ObjectId(0),
    };
    assert_eq!(fetch.filter(), LocationFilter::AbsoluteRange { start, end });
    assert!(
        events
            .iter()
            .any(|(_, event)| matches!(event, TapEvent::TransportUnit {
        direction: TapDir::Rx,
        kind: TapTransportKind::MoqObject {
            request_id, delivery: TapMoqDelivery::Fetch { .. }, group_id, object_id, ..
        }, payload, ..
    } if *request_id == fetch.request_id.0 && *group_id == end.group.0 && *object_id == end.object.0
        && payload.is_empty() == (name == "catalog")))
    );
    end
}

#[tokio::test]
async fn latest_group_fetch_pins_a_cold_timeline_on_both_transports() {
    use moq_client::{engine::MoqFetchRange, url::MoqTargetUrl};
    use moq_formats::transport::data_streams::FetchObjectRecord;

    let token = b"\xfflatest-group";
    let env = TestMoqEnv::start(Some(AdmissionService::new(
        Arc::new(StaticMoqAuth {
            expected_token: token,
        }),
        Arc::new(server_utils::auth::RequireIdentity),
    )))
    .await;
    let credential = AuthToken::UseValue {
        token_type: 37,
        token_value: Bytes::from_static(token),
    };
    let mut config = MoqClientConfig::default().with_pinned_sha256_hashes(env.cert_hashes.clone());
    config.auth = Some(credential.clone());
    for (stream, name, webtransport) in [
        ("raw_video", "video", false),
        ("wt_video", "video", true),
        ("raw_catalog", "catalog", false),
        ("wt_catalog", "catalog", true),
    ] {
        // Each source has cached media but no existing MoQ reader or object clock.
        let publication = env
            .center
            .publish(PublishRequest::new(
                PublishProtocol::MoQ,
                StreamIdentifier::new("live".into(), stream.into()).unwrap(),
            ))
            .await
            .unwrap();
        let (cfg, make_video) = build_video_generator(VideoCodecCommon::AVC);
        publication
            .send(MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(cfg),
                layer_id: None,
            })
            .await
            .unwrap();
        // Configuration readiness alone does not establish that the first
        // sample has reached the center. Release this observer before dialing.
        let mut observer = env
            .center
            .subscribe(SubscribeRequest::same_publication(
                PlayProtocol::MoQ,
                publication.key().clone(),
                PlaybackOptions::default(),
            ))
            .await
            .unwrap();
        publication.send(make_video(0)).await.unwrap();
        timeout(Duration::from_secs(4), async {
            while !observer.recv().await.unwrap().unwrap().is_video_key_frame() {}
        })
        .await
        .expect("center did not commit the keyframe");
        observer.close().await.unwrap();

        let url = if webtransport {
            env.webtransport_url("live", stream)
        } else {
            env.raw_quic_url("live", stream)
        };
        let tap = MemoryTap::new();
        let client = MoqClient::new(config.clone()).with_tap(tap.clone());
        let batch = timeout(
            Duration::from_secs(4),
            client.fetch_target(
                MoqTargetUrl::parse(&url).unwrap(),
                name,
                MoqFetchRange::LatestGroup,
                GroupOrder::Ascending,
            ),
        )
        .await
        .unwrap_or_else(|_| panic!("{stream}: latest group timed out"))
        .unwrap_or_else(|error| panic!("{stream}: latest group failed: {error:?}"));
        assert!(batch.decode_result.is_ok(), "{:?}", batch.decode_result);
        let end = assert_latest_group_wire(&tap, name, &credential);
        assert!(batch.bytes_received > 0 && batch.bytes_sent > 0);
        assert!(
            batch
                .objects
                .iter()
                .all(|item| item.track_name.name_str() == Some(name))
        );
        let mut objects = batch.objects.iter().filter_map(|item| match &item.record {
            FetchObjectRecord::Object {
                group_id,
                object_id,
                payload,
                ..
            } => Some((*group_id, *object_id, payload)),
            _ => None,
        });
        let (group, object, payload) = objects.next().expect("a retained snapshot or keyframe");
        assert_eq!((group, object), (end.group, end.object));
        assert!(objects.next().is_none());
        if name == "catalog" {
            assert!(batch.frame_prefix.is_empty());
            moq_formats::msf::MsfCatalogDocument::from_json_slice(payload).unwrap();
        } else {
            assert!(
                batch
                    .frame_prefix
                    .iter()
                    .any(|item| matches!(item.frame, MediaFrame::VideoConfig { .. }))
            );
            assert_eq!(
                batch
                    .frame_prefix
                    .iter()
                    .filter(|item| item.frame.is_video_key_frame())
                    .count(),
                1
            );
        }
        publication.close().await.unwrap();
    }
    env.tasks.shutdown().await;
}

#[tokio::test]
async fn test_moq_standalone_fetch_and_binary_token_auth() {
    use moq_client::errors::ObjectFailure;
    use moq_formats::{
        primitives::Location,
        transport::data_streams::{FetchObjectRecord, FetchRangeKind},
    };

    let auth_mw = AdmissionService::new(
        Arc::new(StaticMoqAuth {
            expected_token: b"\xffmoq-secret-2026",
        }),
        std::sync::Arc::new(server_utils::auth::RequireIdentity),
    );
    let env = TestMoqEnv::start(Some(auth_mw)).await;

    let raw_url = env.raw_quic_url("live", "auth_fetch_stream");
    let wt_url = env.webtransport_url("live", "auth_fetch_stream");

    let (vcfg, make_vf) = build_video_generator(VideoCodecCommon::AVC);
    let (acfg_frame, make_af) = build_audio_generator(AudioCodecCommon::OPUS);

    // 1. Unauthenticated publish must fail with `RequestErrorCode::Unauthorized`
    let unauth_pub = MoqClient::new(
        MoqClientConfig::default().with_pinned_sha256_hashes(env.cert_hashes.clone()),
    );
    let (bad_tx, bad_rx) = mpsc::channel(8);
    bad_tx
        .send(MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(vcfg.clone()),
            layer_id: None,
        })
        .await
        .unwrap();
    bad_tx.send(make_vf(0)).await.unwrap();
    let unauth_pub_err = timeout(
        Duration::from_secs(4),
        unauth_pub.push(&raw_url, bad_rx, None),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert!(
        matches!(
            unauth_pub_err,
            MoqClientError::RequestRejected {
                code: RequestErrorCode::Unauthorized,
                retry_after: None,
            }
        ),
        "expected Unauthorized on unauthenticated publish, got {unauth_pub_err:?}"
    );

    // 2. Publish a finite set of keyframes so the requested range cannot age out.
    let mut auth_cfg =
        MoqClientConfig::default().with_pinned_sha256_hashes(env.cert_hashes.clone());
    auth_cfg.auth = Some(AuthToken::UseValue {
        token_type: 37,
        token_value: Bytes::from_static(b"\xffmoq-secret-2026"),
    });
    assert!(!format!("{auth_cfg:?}").contains("moq-secret-2026"));
    let auth_pub = MoqClient::new(auth_cfg.clone());
    let (pub_tx, pub_rx) = mpsc::channel(32);
    let (pub_ctrl_tx, pub_ctrl_rx) = mpsc::channel(4);
    let push_url = raw_url.clone();
    let push_task =
        tokio::spawn(async move { auth_pub.push(&push_url, pub_rx, Some(pub_ctrl_rx)).await });

    pub_tx
        .send(MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(vcfg),
            layer_id: None,
        })
        .await
        .unwrap();
    pub_tx.send(acfg_frame).await.unwrap();
    // The catalog references the LOC initialization on the first object.
    // Send it before waiting for a decoded configuration in StreamCenter.
    pub_tx.send(make_vf(0)).await.unwrap();
    pub_tx.send(make_af(0, 1)).await.unwrap();
    env.wait_stream_ready("live", "auth_fetch_stream").await;

    // Keep the same MoQ timeline alive across independent FETCH sessions.
    // The server can allocate a fresh range of group IDs once its last
    // reader leaves, even when StreamCenter is still serving this source.
    let viewer = MoqClient::new(MoqClientConfig {
        want_audio: false,
        ..auth_cfg.clone()
    });
    let (frames, mut rx) = mpsc::channel(16);
    let (stop, commands) = mpsc::channel(1);
    let live = viewer.pull(&wt_url, frames, Some(commands));
    tokio::pin!(live);
    pub_tx.send(make_vf(40)).await.unwrap();
    pub_tx.send(make_af(20, 2)).await.unwrap();
    pub_tx.send(make_vf(80)).await.unwrap();
    pub_tx.send(make_af(40, 3)).await.unwrap();
    timeout(Duration::from_secs(4), async {
        loop {
            tokio::select! {
                result = &mut live => panic!("authenticated subscription ended early: {result:?}"),
                frame = rx.recv() => if frame.expect("subscription closed").is_video_key_frame() {
                    break;
                },
            }
        }
    })
    .await
    .expect("the subscribed timeline did not deliver a video GOP");

    // 3. Unauthenticated standalone FETCH over WebTransport must be rejected with `Unauthorized`
    let unauth_fetch_client = MoqClient::new(
        MoqClientConfig::default().with_pinned_sha256_hashes(env.cert_hashes.clone()),
    );
    let unauth_fetch_err = timeout(
        Duration::from_secs(4),
        unauth_fetch_client.fetch(
            &wt_url,
            "video",
            LocationFilter::None,
            GroupOrder::Ascending,
        ),
    )
    .await
    .unwrap()
    .unwrap_err();
    assert!(
        matches!(
            unauth_fetch_err,
            MoqClientError::RequestRejected {
                code: RequestErrorCode::Unauthorized,
                retry_after: None,
            }
        ),
        "expected Unauthorized on unauthenticated FETCH, got {unauth_fetch_err:?}"
    );

    // 4. A read from zero starts before the current publication's reserved
    // group IDs. Keep all raw records, but never decode past the first gap.
    let fetch_tap = MemoryTap::new();
    let auth_fetch_client = MoqClient::new(auth_cfg).with_tap(fetch_tap.clone());
    let all = timeout(
        Duration::from_secs(4),
        auth_fetch_client.fetch(
            &wt_url,
            "video",
            LocationFilter::None,
            GroupOrder::Ascending,
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(
        matches!(
            all.decode_result.as_ref().map_err(Arc::as_ref),
            Err(ObjectFailure::IncompleteRange {
                kind: FetchRangeKind::Gone,
                ..
            })
        ),
        "{:?}",
        all.decode_result
    );
    assert!(matches!(
        all.objects.first().map(|item| &item.record),
        Some(FetchObjectRecord::EndOfRange {
            kind: FetchRangeKind::Gone,
            ..
        })
    ));
    assert!(
        !all.frame_prefix
            .iter()
            .any(|item| item.frame.is_video_key_frame())
    );
    let retained = all
        .objects
        .iter()
        .rev()
        .find_map(|item| match &item.record {
            FetchObjectRecord::Object {
                group_id,
                object_id,
                ..
            } => Some(Location {
                group: *group_id,
                object: *object_id,
            }),
            _ => None,
        })
        .expect("the retained GOP must follow the Gone prefix");

    // 5. Request precisely the retained AVC keyframe in this generation.
    let batch = timeout(
        Duration::from_secs(4),
        auth_fetch_client.fetch(
            &wt_url,
            "video",
            LocationFilter::AbsoluteRange {
                start: retained,
                end: retained,
            },
            GroupOrder::Ascending,
        ),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(batch.decode_result.is_ok(), "{:?}", batch.decode_result);
    assert!(matches!(batch.objects.first().map(|item| &item.record),
        Some(FetchObjectRecord::Object { group_id, object_id, .. })
        if *group_id == retained.group && *object_id == retained.object));
    assert!(batch.bytes_received > 0);
    assert!(batch.bytes_sent > 0);
    assert!(
        !batch.objects.is_empty(),
        "expected standalone FETCH to return cached GOP video objects"
    );
    assert!(
        batch
            .frame_prefix
            .iter()
            .any(|f| matches!(f.frame, MediaFrame::VideoConfig { .. })),
        "expected the MSF initialization reference to resolve on the fetched AVC keyframe"
    );
    assert!(
        batch
            .frame_prefix
            .iter()
            .any(|f| matches!(f.frame, MediaFrame::Video { .. })),
        "expected standalone FETCH batch to include depackaged H.264 Video frames"
    );

    stop.send(ClientControl::Stop).await.unwrap();
    timeout(Duration::from_secs(3), live)
        .await
        .unwrap()
        .unwrap();
    let _ = pub_ctrl_tx.send(ClientControl::Stop).await;
    drop(pub_tx);
    timeout(Duration::from_secs(3), push_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    env.tasks.shutdown().await;
}

#[path = "../../utils/tests/support/blocked.rs"]
mod blocked;

#[tokio::test]
async fn loss_of_the_final_quic_ack_is_not_a_successful_short_publication() {
    use tokio::net::UdpSocket;
    let env = TestMoqEnv::start(None).await;
    let relay = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let server = std::net::SocketAddr::from(([127, 0, 0, 1], env.port));
    let url = format!(
        "moqt://{}/moq/live/unconfirmed",
        relay.local_addr().unwrap()
    );
    let cfg = MoqClientConfig {
        idle_timeout: Duration::from_millis(500),
        setup_timeout: Duration::from_secs(6),
        ..MoqClientConfig::default().with_pinned_sha256_hashes(env.cert_hashes.clone())
    };
    let client = MoqClient::new(cfg);
    let (tx, rx) = mpsc::channel(2);
    let (cfg, frame) = build_video_generator(VideoCodecCommon::AVC);
    tx.send(MediaFrame::VideoConfig {
        timestamp_nano: 0,
        config: Box::new(cfg),
        layer_id: None,
    })
    .await
    .unwrap();
    tx.send(frame(0)).await.unwrap();
    let push = client.push(&url, rx, None);
    tokio::pin!(push);
    // The real server accepts the track and sees the first sample. Keep
    // the relay socket bound, but stop forwarding before the FIN at EOF.
    let forward = async {
        let mut buf = vec![0; 65536];
        let mut publisher = None;
        loop {
            let (n, peer) = relay.recv_from(&mut buf).await.unwrap();
            let dest = if peer == server {
                publisher.unwrap()
            } else {
                publisher = Some(peer);
                server
            };
            relay.send_to(&buf[..n], dest).await.unwrap();
        }
    };
    tokio::select! {
        _ = forward => unreachable!(),
        result = &mut push => panic!("published before EOF: {result:?}"),
        _ = env.wait_stream_ready("live","unconfirmed") => {}
    }
    drop(tx);
    let result = timeout(Duration::from_secs(4), push)
        .await
        .expect("retransmissions must not renew the drain timeout");
    assert!(
        matches!(
            result,
            Err(MoqClientError::Timeout(TimeoutStage::PublishDrain))
        ),
        "{result:?}"
    );
    env.tasks.shutdown().await;
}

struct EofSink {
    first_sample: Option<oneshot::Sender<()>>,
    closed: Option<oneshot::Sender<()>>,
    close_error: Option<ClientUtilsError>,
}

impl EofSink {
    fn probe(
        close_error: Option<ClientUtilsError>,
    ) -> (Self, oneshot::Receiver<()>, oneshot::Receiver<()>) {
        let (first_sample, ready) = oneshot::channel();
        let (closed, close_rx) = oneshot::channel();
        let sink = Self {
            first_sample: Some(first_sample),
            closed: Some(closed),
            close_error,
        };
        (sink, ready, close_rx)
    }
}

impl Sink<SequencedMediaFrame> for EofSink {
    type Error = ClientUtilsError;

    fn poll_ready(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn start_send(mut self: Pin<&mut Self>, item: SequencedMediaFrame) -> Result<(), Self::Error> {
        if matches!(item.frame, MediaFrame::Video { .. })
            && let Some(ready) = self.first_sample.take()
        {
            ready.send(()).unwrap();
        }
        Ok(())
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn poll_close(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.closed.take().unwrap().send(()).unwrap();
        Poll::Ready(self.close_error.take().map_or(Ok(()), Err))
    }
}

async fn pull_until_upstream_eof(
    env: &TestMoqEnv,
    stream: &str,
    pull_url: String,
    close_error: Option<ClientUtilsError>,
) -> Result<(), MoqClientError> {
    let push_url = env.raw_quic_url("live", stream);
    let config = MoqClientConfig::default().with_pinned_sha256_hashes(env.cert_hashes.clone());
    let client = MoqClient::new(config.clone());
    let (frames, rx) = mpsc::channel(16);
    let publisher = tokio::spawn(async move { client.push(&push_url, rx, None).await });
    let (cfg, video) = build_video_generator(VideoCodecCommon::AVC);
    frames
        .send(MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(cfg),
            layer_id: None,
        })
        .await
        .unwrap();
    frames.send(video(0)).await.unwrap();
    env.wait_stream_ready("live", stream).await;

    let (sink, mut ready, mut close_rx) = EofSink::probe(close_error);
    let tap = MemoryTap::new();
    let subscriber = MoqClient::new(config).with_tap(tap.clone());
    let pull = subscriber.pull_into_sink(&pull_url, sink, None);
    tokio::pin!(pull);
    let mut tick = interval(Duration::from_millis(33));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut ts = 33;
    timeout(Duration::from_secs(4), async {
        loop {
            tokio::select! {
                result = &mut pull => panic!("subscription ended before publisher EOF: {result:?}"),
                result = &mut ready => break result.unwrap(),
                _ = tick.tick() => {
                    frames.send(video(ts)).await.unwrap();
                    ts += 33;
                }
            }
        }
    })
    .await
    .unwrap();
    // No local Stop: closing only the publisher must deliver the peer's EOF.
    drop(frames);
    let (published, pulled) = timeout(Duration::from_secs(4), async {
        tokio::join!(publisher, pull)
    })
    .await
    .unwrap();
    let pub_report = published.unwrap().unwrap();
    assert!(pub_report.frames_published > 0);
    assert!(pub_report.bytes_sent > 0);
    close_rx
        .try_recv()
        .expect("an owned sink must be closed on EOF");
    let controls: Vec<_> = tap
        .snapshot()
        .into_iter()
        .filter_map(|(_, event)| match event {
            TapEvent::Signaling(TapSignalingEvent::MoqtControl {
                direction,
                stream_id,
                msg_kind,
                ..
            }) => Some((direction, stream_id, msg_kind)),
            _ => None,
        })
        .collect();
    assert!(
        !matches!(pulled, Err(MoqClientError::RequestRejected { .. })),
        "unexpected rejection at EOF for {stream}: {pulled:?}, control sequence {controls:?}"
    );
    let pull_report = pulled?;
    assert!(pull_report.frames_delivered > 0);
    assert!(pull_report.bytes_received > 0);
    Ok(())
}

#[tokio::test]
async fn upstream_eof_closes_the_sink_on_both_transports() {
    let env = TestMoqEnv::start(None).await;
    for (stream, url) in [
        ("eof_quic", env.raw_quic_url("live", "eof_quic")),
        ("eof_wt", env.webtransport_url("live", "eof_wt")),
    ] {
        pull_until_upstream_eof(&env, stream, url, None)
            .await
            .unwrap();
    }
    env.tasks.shutdown().await;
}

#[tokio::test]
async fn upstream_eof_preserves_the_sink_close_error() {
    let env = TestMoqEnv::start(None).await;
    let result = pull_until_upstream_eof(
        &env,
        "eof_error",
        env.raw_quic_url("live", "eof_error"),
        Some(ClientUtilsError::DeliveryTimeout),
    )
    .await;
    env.tasks.shutdown().await;
    assert!(
        matches!(
            result,
            Err(MoqClientError::ClientUtils(
                ClientUtilsError::DeliveryTimeout
            ))
        ),
        "{result:?}"
    );
}

#[tokio::test]
async fn server_shutdown_is_not_upstream_eof_and_preserves_the_primary_error() {
    let logs = yams_diagnostics::testing::LogBuffer::default();
    let subscriber = tracing_subscriber::fmt()
        .without_time()
        .with_ansi(false)
        .with_max_level(tracing::Level::DEBUG)
        .with_writer(logs.writer())
        .finish();
    let _guard = yams_diagnostics::testing::set_default!(subscriber);
    let env = TestMoqEnv::start(None).await;
    let url = env.raw_quic_url("live", "shutdown");
    // Keep the publication independent of the MoQ server so shutdown cannot
    // race with a publisher disconnect and produce a legitimate upstream EOF.
    let publication = env
        .center
        .publish(PublishRequest::new(
            PublishProtocol::MoQ,
            StreamIdentifier::new("live".into(), "shutdown".into()).unwrap(),
        ))
        .await
        .unwrap();
    let (cfg, video) = build_video_generator(VideoCodecCommon::AVC);
    publication
        .send(MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(cfg),
            layer_id: None,
        })
        .await
        .unwrap();
    publication.send(video(0)).await.unwrap();
    env.wait_stream_ready("live", "shutdown").await;
    let client = MoqClient::new(
        MoqClientConfig::default().with_pinned_sha256_hashes(env.cert_hashes.clone()),
    );
    let (sink, ready, mut closed) = EofSink::probe(Some(ClientUtilsError::DeliveryTimeout));
    let pull = client.pull_into_sink(&url, sink, None);
    tokio::pin!(pull);
    tokio::select! {
        result = &mut pull => panic!("unexpected early close: {result:?}"),
        sample = timeout(Duration::from_secs(4), ready) => sample.unwrap().unwrap(),
    }
    env.tasks.cancellation().cancel();
    let result = timeout(Duration::from_secs(4), pull).await.unwrap();
    publication.close().await.unwrap();
    env.tasks.shutdown().await;
    closed
        .try_recv()
        .expect("the accepted prefix must still drain");
    let output = logs.contents();
    assert_eq!(
        output.matches("moq.subscription.drain").count(),
        1,
        "{output}"
    );
    assert!(output.contains("client.delivery_timeout"), "{output}");
    assert!(
        matches!(
            result,
            Err(MoqClientError::ConnectionClosed(
                ConnectionClose::ServerShutdown
            ))
        ),
        "{result:?}"
    );
}

#[tokio::test]
async fn stop_interrupts_a_blocked_media_sink() {
    let env = TestMoqEnv::start(None).await;
    let push_url = env.raw_quic_url("live", "blocked");
    let pull_url = env.webtransport_url("live", "blocked");
    let config = MoqClientConfig::default().with_pinned_sha256_hashes(env.cert_hashes.clone());
    let client = MoqClient::new(config.clone());
    let (frames, rx) = mpsc::channel(16);
    let publisher = tokio::spawn(async move { client.push(&push_url, rx, None).await });
    let (cfg, video) = build_video_generator(VideoCodecCommon::AVC);
    frames
        .send(MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(cfg),
            layer_id: None,
        })
        .await
        .unwrap();
    frames.send(video(0)).await.unwrap();
    env.wait_stream_ready("live", "blocked").await;
    let (sink, started) = blocked::blocked_sink();
    let (stop, commands) = mpsc::channel(1);
    let player = tokio::spawn(async move {
        MoqClient::new(config)
            .pull_into_sink(&pull_url, sink, Some(commands))
            .await
    });
    tokio::time::timeout(Duration::from_secs(4), started)
        .await
        .unwrap()
        .unwrap();
    stop.send(ClientControl::Stop).await.unwrap();
    let play_report = tokio::time::timeout(Duration::from_secs(2), player)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(play_report.frames_delivered, 0);
    assert!(play_report.bytes_received > 0 && play_report.bytes_sent > 0);
    drop(frames);
    let pub_report = tokio::time::timeout(Duration::from_secs(4), publisher)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(pub_report.frames_published, 1);
    assert!(pub_report.bytes_sent > 0 && pub_report.bytes_received > 0);
    env.tasks.shutdown().await;
}

#[tokio::test]
async fn empty_input_push_reports_zero_frames_and_nonzero_quic_bytes_on_both_underlays() {
    let env = TestMoqEnv::start(None).await;
    let config = MoqClientConfig::default().with_pinned_sha256_hashes(env.cert_hashes.clone());
    for url in [
        env.raw_quic_url("live", "empty_quic"),
        env.webtransport_url("live", "empty_wt"),
    ] {
        let (tx, rx) = mpsc::channel(1);
        drop(tx);
        let report = timeout(
            Duration::from_secs(4),
            MoqClient::new(config.clone()).push(&url, rx, None),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(report.frames_published, 0);
        assert_eq!(report.frames_delivered, 0);
        assert!(
            report.bytes_sent > 0,
            "expected QUIC handshake/close tx bytes for {url}"
        );
        assert!(
            report.bytes_received > 0,
            "expected QUIC handshake rx bytes for {url}"
        );
    }

    // Catalog-only publication (0 media samples) + subscriber pull until upstream EOF on both underlays.
    for (idx, (push_url, pull_url)) in [
        (
            env.raw_quic_url("live", "cfg_only_quic"),
            env.raw_quic_url("live", "cfg_only_quic"),
        ),
        (
            env.webtransport_url("live", "cfg_only_wt"),
            env.webtransport_url("live", "cfg_only_wt"),
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let (tx, rx) = mpsc::channel(4);
        let pub_cfg = config.clone();
        let pub_task =
            tokio::spawn(async move { MoqClient::new(pub_cfg).push(&push_url, rx, None).await });
        // No object will carry initialization or supply missing dimensions.
        // A 64x64 VP8 picture uses the default vpcC without any overrides.
        let vcfg = VideoConfig::Vp8(Vp8VideoConfig {
            width: Some(64),
            height: Some(64),
            ..Default::default()
        });
        tx.send(MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(vcfg.clone()),
            layer_id: None,
        })
        .await
        .unwrap();
        let stream = if idx == 0 {
            "cfg_only_quic"
        } else {
            "cfg_only_wt"
        };
        env.wait_stream_ready("live", stream).await;

        let (frame_tx, mut frame_rx) = mpsc::channel(8);
        let sub_cfg = config.clone();
        let pull_task = tokio::spawn(async move {
            MoqClient::new(sub_cfg)
                .pull(&pull_url, frame_tx, None)
                .await
        });
        let mut delivered_count = 0u64;
        let mut got_vcfg = false;
        while !got_vcfg {
            let frame = timeout(Duration::from_secs(4), frame_rx.recv())
                .await
                .unwrap()
                .unwrap();
            delivered_count += 1;
            match frame {
                MediaFrame::VideoConfig { config, .. } => {
                    assert!(config.same_decoder_config(&vcfg));
                    got_vcfg = true;
                }
                MediaFrame::Metadata { .. } => {}
                other => panic!("unexpected media frame on catalog-only stream: {other:?}"),
            }
        }
        drop(tx);
        while let Some(frame) = timeout(Duration::from_secs(4), frame_rx.recv())
            .await
            .unwrap()
        {
            delivered_count += 1;
            assert!(
                matches!(
                    frame,
                    MediaFrame::VideoConfig { .. } | MediaFrame::Metadata { .. }
                ),
                "unexpected media frame on catalog-only stream: {frame:?}"
            );
        }

        let (pub_res, pull_res) = timeout(Duration::from_secs(4), async {
            tokio::join!(pub_task, pull_task)
        })
        .await
        .unwrap();
        let pub_rep = pub_res.unwrap().unwrap();
        let pull_rep = pull_res.unwrap().unwrap();
        assert_eq!(pub_rep.frames_published, 0);
        assert!(pub_rep.bytes_sent > 0 && pub_rep.bytes_received > 0);
        assert_eq!(pull_rep.frames_delivered, delivered_count);
        assert!(pull_rep.bytes_received > 0 && pull_rep.bytes_sent > 0);
    }

    env.tasks.shutdown().await;
}

fn assert_quic_crypto_error(err: &MoqClientError) {
    assert!(
        matches!(
            err,
            MoqClientError::ConnectionClosed(ConnectionClose::Transport(0x0100..=0x01ff))
        ),
        "expected QUIC CRYPTO_ERROR alert, got {err:?}"
    );
}

#[tokio::test]
async fn unrelated_root_rejects_self_signed_cert_on_both_underlays() {
    let env = TestMoqEnv::start(None).await;
    // Use the same provider as ServerTlsConfig::prepare for this test certificate.
    #[allow(deprecated)]
    let provider = rustls::crypto::ring::default_provider();
    let unrelated = server_utils::tls::ValidatedCertBundle::generate_ephemeral(
        &provider,
        "Unrelated MoQ test root",
        &[],
        1,
    )
    .unwrap();
    assert!(!env.cert_hashes.contains(&unrelated.sha256_hex));
    let mut roots = rustls::RootCertStore::empty();
    roots.add(unrelated.leaf_der.into()).unwrap();
    let client = MoqClient::new(MoqClientConfig::default().with_root_store(Arc::new(roots)));

    for url in [
        env.raw_quic_url("live", "tls-unrelated"),
        env.webtransport_url("live", "tls-wt-unrelated"),
    ] {
        let (tx, _rx) = mpsc::channel(1);
        let err = client
            .pull(&url, tx, None)
            .await
            .expect_err("an unrelated root must reject the server's self-signed cert");
        assert_quic_crypto_error(&err);
    }

    env.tasks.shutdown().await;
}

#[tokio::test]
async fn default_moq_client_rejects_self_signed_cert_while_pinned_and_insecure_accept() {
    let env = TestMoqEnv::start(None).await;
    let client = MoqClient::default();
    assert!(matches!(
        client.config().cert_verification,
        MoqCertVerification::SystemRoots
    ));
    let system_roots = client_utils::tls::try_system_root_store();

    for url in [
        env.raw_quic_url("live", "tls-default"),
        env.webtransport_url("live", "tls-wt-default"),
    ] {
        let (tx, _rx) = mpsc::channel(1);
        let err = client
            .pull(&url, tx, None)
            .await
            .expect_err("default MoqClientConfig must reject self-signed cert");
        match &system_roots {
            Ok(roots) => {
                assert!(!roots.is_empty());
                assert_quic_crypto_error(&err);
            }
            Err(NetworkError::EmptySystemRootStore { .. }) => assert!(
                matches!(
                    err,
                    MoqClientError::ClientUtils(ClientUtilsError::Network(
                        NetworkError::EmptySystemRootStore { .. }
                    ))
                ),
                "expected the empty system root store error before dialing, got {err:?}"
            ),
            Err(other) => panic!("unexpected system root store error: {other:?}"),
        }
    }

    for (stream_name, config) in [
        (
            "tls-pinned",
            MoqClientConfig::default().with_pinned_sha256_hashes(env.cert_hashes.clone()),
        ),
        ("tls-insecure", MoqClientConfig::default().insecure()),
    ] {
        let push_url = env.raw_quic_url("live", stream_name);
        let client = MoqClient::new(config);
        let (frames, rx) = mpsc::channel(4);
        let (ctrl_tx, ctrl_rx) = mpsc::channel(1);
        let task = tokio::spawn(async move { client.push(&push_url, rx, Some(ctrl_rx)).await });
        let (cfg, video) = build_video_generator(VideoCodecCommon::AVC);
        frames
            .send(MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(cfg),
                layer_id: None,
            })
            .await
            .unwrap();
        frames.send(video(0)).await.unwrap();
        env.wait_stream_ready("live", stream_name).await;
        ctrl_tx.send(ClientControl::Stop).await.unwrap();
        drop(frames);
        tokio::time::timeout(Duration::from_secs(4), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    env.tasks.shutdown().await;
}

#[tokio::test]
async fn test_moq_incremental_catalog_preserves_initial_audio_without_gap() {
    let env = TestMoqEnv::start(None).await;
    let stream_name = "incremental_catalog_audio";
    let push_url = env.raw_quic_url("live", stream_name);
    let (vcfg, make_vf) = build_video_generator(VideoCodecCommon::AVC);
    let (acfg_frame, make_af) = build_audio_generator(AudioCodecCommon::OPUS);

    let pub_client = MoqClient::new(
        MoqClientConfig::default().with_pinned_sha256_hashes(env.cert_hashes.clone()),
    );
    let (pub_tx, pub_rx) = mpsc::channel(64);
    let push_task = tokio::spawn(async move { pub_client.push(&push_url, pub_rx, None).await });

    // Send only video first so Catalog #0 (video-only) commits on MoqServer.
    pub_tx
        .send(MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(vcfg),
            layer_id: None,
        })
        .await
        .unwrap();
    pub_tx.send(make_vf(0)).await.unwrap();

    let id = StreamIdentifier::new("live".to_owned(), stream_name.to_owned()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(4);
    loop {
        if let Ok(desc) = env.center.describe(&id).await
            && desc.video_config.is_some()
        {
            assert!(desc.audio_config.is_none());
            break;
        }
        assert!(
            Instant::now() < deadline,
            "timed out waiting for video-only catalog"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let mut sub = env
        .center
        .subscribe(SubscribeRequest::current(
            PlayProtocol::MoQ,
            id,
            PlaybackOptions::default(),
        ))
        .await
        .unwrap();
    timeout(Duration::from_secs(4), async {
        while let Some(frame) = sub.recv().await.unwrap() {
            if frame.is_video_key_frame() {
                return;
            }
        }
        panic!("publication ended before initial video keyframe");
    })
    .await
    .unwrap();

    // Now introduce audio incrementally: AudioConfig + 10 Opus frames starting at 0ms.
    pub_tx.send(acfg_frame).await.unwrap();
    for i in 0..10u64 {
        pub_tx.send(make_af(i * 20, i as u8)).await.unwrap();
    }
    pub_tx.send(make_vf(200)).await.unwrap();
    drop(pub_tx);

    let mut got_acfg = false;
    let mut audio_timestamps = Vec::new();
    timeout(Duration::from_secs(6), async {
        while let Some(frame) = sub.recv().await.unwrap() {
            match frame {
                MediaFrame::AudioConfig { .. } => got_acfg = true,
                MediaFrame::Audio { frame_info, .. } => {
                    audio_timestamps.push(frame_info.timestamp_nano);
                }
                _ => {}
            }
        }
    })
    .await
    .unwrap();
    timeout(Duration::from_secs(4), push_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();

    assert!(got_acfg, "missing AudioConfig from incremental catalog");
    assert_eq!(
        audio_timestamps,
        (0..10).map(|i| i * 20_000_000).collect::<Vec<_>>(),
        "expected all 10 startup audio frames starting at timestamp_nano == 0 without gap"
    );
    env.tasks.shutdown().await;
}

#[tokio::test]
async fn test_moq_video_only_stream_push_and_pull_without_audio() {
    let env = TestMoqEnv::start(None).await;
    let stream_name = "video_only_no_audio";
    let push_url = env.raw_quic_url("live", stream_name);
    let pull_url = env.webtransport_url("live", stream_name);
    let (vcfg, make_vf) = build_video_generator(VideoCodecCommon::AVC);

    let pub_client = MoqClient::new(
        MoqClientConfig::default().with_pinned_sha256_hashes(env.cert_hashes.clone()),
    );
    let (pub_tx, pub_rx) = mpsc::channel(16);
    let (pub_ctrl_tx, pub_ctrl_rx) = mpsc::channel(4);
    let push_task =
        tokio::spawn(async move { pub_client.push(&push_url, pub_rx, Some(pub_ctrl_rx)).await });

    pub_tx
        .send(MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(vcfg),
            layer_id: None,
        })
        .await
        .unwrap();
    pub_tx.send(make_vf(0)).await.unwrap();
    pub_tx.send(make_vf(33)).await.unwrap();
    env.wait_stream_ready("live", stream_name).await;

    let sub_client = MoqClient::new(
        MoqClientConfig::default().with_pinned_sha256_hashes(env.cert_hashes.clone()),
    );
    let (sink, mut sub_rx) = frame_channel(32);
    let (sub_ctrl_tx, sub_ctrl_rx) = mpsc::channel(4);
    let pull_task = tokio::spawn(async move {
        sub_client
            .pull_into_sink(&pull_url, sink, Some(sub_ctrl_rx))
            .await
    });

    let mut got_vcfg = false;
    let mut video_frames = 0usize;
    let mut audio_seen = false;
    let mut ts_ms = 66u64;
    let mut tick = interval(Duration::from_millis(25));
    let deadline = Instant::now() + Duration::from_secs(6);

    while Instant::now() < deadline && (!got_vcfg || video_frames < 2) {
        tokio::select! {
            maybe_item = sub_rx.next() => {
                let Some(item) = maybe_item else { break; };
                match item.frame {
                    MediaFrame::VideoConfig { .. } => got_vcfg = true,
                    MediaFrame::Video { .. } => video_frames += 1,
                    MediaFrame::AudioConfig { .. } | MediaFrame::Audio { .. } => audio_seen = true,
                    MediaFrame::Metadata { .. } => {}
                }
            }
            _ = tick.tick() => {
                let _ = pub_tx.try_send(make_vf(ts_ms));
                ts_ms += 33;
            }
        }
    }

    assert!(got_vcfg, "missing VideoConfig on video-only stream");
    assert!(video_frames >= 2, "expected at least 2 video frames");
    assert!(!audio_seen, "unexpected audio on video-only stream");

    sub_ctrl_tx.send(ClientControl::Stop).await.unwrap();
    timeout(Duration::from_secs(3), pull_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    pub_ctrl_tx.send(ClientControl::Stop).await.unwrap();
    drop(pub_tx);
    timeout(Duration::from_secs(3), push_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    env.tasks.shutdown().await;
}

#[tokio::test]
async fn cached_keyframe_over_the_alias_budget_arrives_on_both_transports() {
    let env = TestMoqEnv::start(None).await;
    let stream = "cached_idr";
    let publication = env
        .center
        .publish(PublishRequest::new(
            PublishProtocol::MoQ,
            StreamIdentifier::new("live".into(), stream.into()).unwrap(),
        ))
        .await
        .unwrap();
    let (config, generate) = build_video_generator(VideoCodecCommon::HEVC);
    publication
        .send(MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(config),
            layer_id: None,
        })
        .await
        .unwrap();
    // One cached object exceeds the 256 KiB pre-alias limit. There is no
    // subsequent keyframe that could hide losing the start of this group.
    let payload = Bytes::from(vec![0x77; 320 * 1024]);
    let mut frame = generate(0);
    let MediaFrame::Video {
        payload: VideoFrameUnit::Hevc { nal_units },
        ..
    } = &mut frame
    else {
        panic!("expected HEVC fixture");
    };
    nal_units[0].payload = payload.clone();
    publication.send(frame).await.unwrap();
    env.wait_stream_ready("live", stream).await;

    for url in [
        env.raw_quic_url("live", stream),
        env.webtransport_url("live", stream),
    ] {
        let client = MoqClient::new(
            MoqClientConfig::default().with_pinned_sha256_hashes(env.cert_hashes.clone()),
        );
        let (frames, mut rx) = mpsc::channel(8);
        let (stop, commands) = mpsc::channel(1);
        let pull = client.pull(&url, frames, Some(commands));
        tokio::pin!(pull);
        timeout(Duration::from_secs(5), async {
            let mut configured = false;
            loop {
                tokio::select! {
                    result = &mut pull => panic!("ended before the cached IDR: {result:?}"),
                    frame = rx.recv() => match frame.expect("media sink closed before cached IDR") {
                        MediaFrame::Metadata { .. } => continue,
                        MediaFrame::VideoConfig { .. } => configured = true,
                        MediaFrame::Video { payload: VideoFrameUnit::Hevc { nal_units }, .. } => {
                            assert!(configured);
                            assert!(nal_units.iter().any(|unit| unit.payload == payload));
                            break;
                        }
                        _ => panic!("unexpected media from a video-only stream"),
                    }
                }
            }
            stop.send(ClientControl::Stop).await.unwrap();
            assert!(pull.await.unwrap().frames_delivered >= 2);
        })
        .await
        .expect("timed out receiving the sole cached frame");
    }
    publication.close().await.unwrap();
    env.tasks.shutdown().await;
}
