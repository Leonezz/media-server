//! End-to-end `rtsp-client` (`push` + `pull`) <-> `rtsp-server` <-> `StreamCenter` closed-loop tests.
//!
//! Verifies:
//! 1. TCP Interleaved (`$channel`) `H.264 + AAC` with a 9,000-byte IDR keyframe fragmented across
//!    7 RTP FU-A packets (`MTU = 1400`) and exact N-packet-to-1-frame `TapQosEvent::FrameLineage`
//!    (`units.len() >= 6`) on both publisher (`Tx`) and player (`Rx`) `WireTap`s.
//! 2. UDP Unicast (`RTP/AVP;unicast;client_port=...;server_port=...`) multi-codec closed loop across
//!    `HEVC + Opus`, `AV1 + Opus`, `VP9 + Opus`, and `VP8 + Opus`.
//! 3. `401 Unauthorized` RFC 7616 SHA-256 Digest challenge-response authentication on `ANNOUNCE`,
//!    `DESCRIBE`, and `PLAY`, plus `ClientControl::RequestKeyFrame` (RTCP `PLI`) and `ClientControl::Stop` (`TEARDOWN`).
//! 4. `rtsps://` TLS 1.3 encrypted RTSP + interleaved RTP/RTCP push & pull over `RustlsClientStream`.

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    num::NonZeroU32,
    sync::Arc,
    time::Duration,
};

use client_utils::{
    auth::ClientAuth,
    sink::{ClientControl, FuturesMpscMediaSink, SequencedMediaFrame},
    tap::{
        MemoryTap, RtpWireTransport, TapDir, TapEvent, TapHandshakeEvent, TapQosEvent,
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
use codec_vp8::vpcc::VpCodecConfigurationRecord;
use codec_vp9::header::{
    Vp9ColorConfig, Vp9ColorRange, Vp9ColorSpace, Vp9FrameHeader, Vp9FrameHeaderKind,
    Vp9IntraFrameInfo, Vp9Profile,
};
use futures::StreamExt;
use rtsp_client::{
    client::{RtspClient, RtspClientConfig},
    engine::{RtspClientEngineConfig, RtspNegotiatedTransport, RtspTransportPreference},
    errors::RtspClientError,
};
use rtsp_formats::consts::status::RtspStatus;
use rtsp_server::{config::RtspServerConfig, server::RtspServer};
use server_utils::auth::{
    AuthCredential, AuthDecision, AuthFuture, AuthMiddleware, AuthRequest, SharedAuthMiddleware,
};
use stream_center::{gop::MediaFrame, metadata::StreamMetadata, stream_center::StreamCenter};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::mpsc,
};
use tokio_util::bytes::Bytes;
use wire_codec::WireDecode;

struct TestRtspEnv {
    addr: SocketAddr,
}

impl TestRtspEnv {
    async fn start_with_auth(auth: Option<SharedAuthMiddleware>) -> Self {
        let mut stream_center = StreamCenter::new();
        let sc_tx = stream_center.get_event_sender();
        tokio::spawn(async move {
            let _ = stream_center.run().await;
        });

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut srv = RtspServer::new(
            sc_tx,
            RtspServerConfig {
                address: IpAddr::V4(Ipv4Addr::LOCALHOST),
                port: addr.port(),
            },
        );
        if let Some(auth_mw) = auth {
            srv = srv.with_auth(auth_mw);
        }
        tokio::spawn(async move {
            let _ = srv.serve_with_listener(listener).await;
        });

        Self { addr }
    }

    async fn start() -> Self {
        Self::start_with_auth(None).await
    }
}

fn build_h264_aac_fua_sequence() -> Vec<MediaFrame> {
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

    // 9,000-byte IDR NALU (> 6 * 1400 MTU -> spans 7 RTP FU-A fragments!)
    let mut big_idr_bytes = vec![0x65u8; 9_000];
    big_idr_bytes[1] = 0x88;
    big_idr_bytes[2] = 0x84;
    let big_idr = NalUnit::decode_from_bytes(Bytes::from(big_idr_bytes)).unwrap();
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
                MediaFrameTimestamp::with_timestamp_ms(40),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![big_idr],
            },
        },
        MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::AAC,
                FrameType::CodedFrames,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                45_000_000,
            ),
            payload: Bytes::from_static(&[0xDE, 0xAD, 0xBE, 0xEF]),
        },
        MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::CodedFrames,
                MediaFrameTimestamp::with_timestamp_ms(80),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![pframe.clone()],
            },
        },
        MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::AAC,
                FrameType::CodedFrames,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                85_000_000,
            ),
            payload: Bytes::from_static(&[0xCA, 0xFE]),
        },
        MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::CodedFrames,
                MediaFrameTimestamp::with_timestamp_ms(120),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![pframe.clone()],
            },
        },
        MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::AAC,
                FrameType::CodedFrames,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                125_000_000,
            ),
            payload: Bytes::from_static(&[0xBE, 0xEF]),
        },
        MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::CodedFrames,
                MediaFrameTimestamp::with_timestamp_ms(160),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![pframe],
            },
        },
        MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::AAC,
                FrameType::CodedFrames,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                165_000_000,
            ),
            payload: Bytes::from_static(&[0x12, 0x34]),
        },
    ]
}

fn build_codec_opus_sequence(video_codec: VideoCodecCommon) -> Vec<MediaFrame> {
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
            let kf = MediaFrame::Video {
                frame_info: VideoFrameInfo::new(
                    VideoCodecCommon::HEVC,
                    FrameType::KeyFrame,
                    MediaFrameTimestamp::with_timestamp_ms(40),
                ),
                payload: VideoFrameUnit::Hevc {
                    nal_units: vec![HevcNalUnit::new(
                        HevcNaluHeader::new(HevcNaluType::IdrWRadl),
                        Bytes::from_static(&[0x99, 0x88, 0x77, 0x66]),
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
                    MediaFrameTimestamp::with_timestamp_ms(40),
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
                    MediaFrameTimestamp::with_timestamp_ms(40),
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
                    MediaFrameTimestamp::with_timestamp_ms(40),
                ),
                payload: VideoFrameUnit::Vp8 {
                    frame: Bytes::from_static(&[
                        0x50, 0x00, 0x00, 0x9D, 0x01, 0x2A, 0x80, 0x02, 0x68, 0x01, 0x11, 0x22,
                    ]),
                },
            };
            (cfg, kf)
        }
        other => unreachable!("{other:?}"),
    };

    let mut first_kf = vkf.clone();
    first_kf.set_decode_timestamp_ms(0);
    first_kf.set_presentation_timestamp_ms(0);

    let mut second_kf = vkf;
    second_kf.set_decode_timestamp_ms(40);
    second_kf.set_presentation_timestamp_ms(40);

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
        first_kf,
        MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::OPUS,
                FrameType::CodedFrames,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                0,
            ),
            payload: Bytes::from_static(&[0xFC, 0x10, 0x20, 0x30]),
        },
        second_kf,
        MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::OPUS,
                FrameType::CodedFrames,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                40_000_000,
            ),
            payload: Bytes::from_static(&[0xFC, 0x40, 0x50, 0x60]),
        },
    ]
}

// Replay can deliver a keyframe before the audio packet arrives. Only stop the
// clients after the receiver has observed both negotiated tracks.
async fn wait_for_video_and_opus(
    rx: &mut futures::channel::mpsc::Receiver<SequencedMediaFrame>,
    codec: VideoCodecCommon,
) {
    tokio::time::timeout(Duration::from_secs(4), async {
        let (mut video, mut opus) = (false, false);
        while let Some(item) = rx.next().await {
            video |= item.frame.is_video_key_frame() && item.frame.video_codec_id() == Some(codec);
            opus |= item.frame.audio_codec_id() == Some(AudioCodecCommon::OPUS);
            if video && opus {
                return;
            }
        }
        panic!("RTSP session ended before receiving both {codec:?} and Opus");
    })
    .await
    .expect("timed out waiting for RTSP playback");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_rtsp_tcp_interleaved_fua_lineage_and_udp_unicast_multicodec_e2e() {
    let env = TestRtspEnv::start().await;

    // 1. Missing stream returns 404 NotFound on DESCRIBE
    {
        let missing_url = format!("rtsp://{}/live/missing_stream", env.addr);
        let (mut sink, _rx) = FuturesMpscMediaSink::channel(4);
        let err = RtspClient::default()
            .pull_into_sink(&missing_url, &mut sink)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            RtspClientError::UnexpectedStatus {
                method: "DESCRIBE",
                status: RtspStatus::NotFound,
                ..
            }
        ));
    }

    // 2. TCP Interleaved H.264 + AAC with 9,000-byte 7-packet FU-A IDR keyframe & full WireTap lineage
    {
        let url = format!("rtsp://{}/live/tcp_avc_aac_fua", env.addr);
        let pub_tap = MemoryTap::new();
        let play_tap = MemoryTap::new();

        let (pub_tx, mut pub_rx) = mpsc::channel(32);
        let pub_url = url.clone();
        let pub_tap_clone = pub_tap.clone();
        let pub_handle = tokio::spawn(async move {
            RtspClient::default()
                .with_tap(pub_tap_clone)
                .push(&pub_url, &mut pub_rx, None)
                .await
        });

        let mut seq = build_h264_aac_fua_sequence();
        let trailing = seq.split_off(7);
        for f in seq {
            pub_tx.send(f).await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(60)).await;

        let (mut play_sink, mut play_rx) = FuturesMpscMediaSink::channel(32);
        let play_url = url.clone();
        let play_tap_clone = play_tap.clone();
        let play_handle = tokio::spawn(async move {
            RtspClient::default()
                .with_tap(play_tap_clone)
                .pull_into_sink(&play_url, &mut play_sink)
                .await
        });

        tokio::time::sleep(Duration::from_millis(60)).await;
        for f in trailing {
            pub_tx.send(f).await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(60)).await;
        // Drop `pub_tx` -> RtspClient::push sends RTCP BYE + TEARDOWN -> server closes subscriber!
        drop(pub_tx);

        let pub_report = tokio::time::timeout(Duration::from_secs(4), pub_handle)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let play_report = tokio::time::timeout(Duration::from_secs(4), play_handle)
            .await
            .unwrap()
            .unwrap()
            .unwrap();

        assert_eq!(pub_report.negotiated_transports.len(), 2);
        assert!(
            pub_report
                .negotiated_transports
                .iter()
                .all(|t| matches!(t, RtspNegotiatedTransport::TcpInterleaved { .. }))
        );
        assert_eq!(play_report.negotiated_transports.len(), 2);
        assert!(pub_report.frames_published >= 5);
        assert!(play_report.frames_received >= 5);

        let mut received: Vec<SequencedMediaFrame> = Vec::new();
        while let Some(item) = play_rx.next().await {
            received.push(item);
        }
        assert_eq!(received.len() as u64, play_report.frames_received);
        assert!(received.iter().any(|item| {
            item.frame.video_codec_id() == Some(VideoCodecCommon::AVC)
                && item.frame.is_video_key_frame()
                && item.frame.payload_bytes_len() >= 9_000
        }));
        assert!(
            received
                .iter()
                .any(|item| { item.frame.audio_codec_id() == Some(AudioCodecCommon::AAC) })
        );

        for (label, expected_sdp_kind, tap) in [
            ("publisher", "announce", &pub_tap),
            ("player", "describe", &play_tap),
        ] {
            let events = tap.snapshot();
            assert!(
                events.iter().any(|(_, ev)| matches!(
                    ev,
                    TapEvent::Handshake(TapHandshakeEvent::TcpConnected { .. })
                )),
                "{label} missing TcpConnected"
            );
            assert!(
                events.iter().any(|(_, ev)| matches!(
                    ev,
                    TapEvent::Signaling(TapSignalingEvent::RtspControl {
                        direction: TapDir::Tx,
                        ..
                    })
                )),
                "{label} missing Tx RtspControl"
            );
            assert!(
                events.iter().any(|(_, ev)| matches!(
                    ev,
                    TapEvent::Signaling(TapSignalingEvent::RtspControl {
                        direction: TapDir::Rx,
                        ..
                    })
                )),
                "{label} missing Rx RtspControl"
            );
            assert!(
                events.iter().any(|(_, ev)| matches!(
                    ev,
                    TapEvent::Signaling(TapSignalingEvent::Sdp { kind, .. }) if *kind == expected_sdp_kind
                )),
                "{label} missing SDP({expected_sdp_kind})"
            );
            assert!(
                events.iter().any(|(_, ev)| matches!(
                    ev,
                    TapEvent::TransportUnit {
                        kind: TapTransportKind::Rtp {
                            transport: RtpWireTransport::TcpInterleaved { .. },
                            ..
                        },
                        ..
                    }
                )),
                "{label} missing TcpInterleaved RTP tap"
            );
            assert!(
                events.iter().any(|(_, ev)| matches!(
                    ev,
                    TapEvent::Qos(TapQosEvent::FrameLineage {
                        units,
                        missing_fragments: 0,
                        is_keyframe: true,
                        ..
                    }) if units.len() >= 6
                )),
                "{label} missing >=6-RTP-packet FU-A keyframe FrameLineage"
            );
        }
    }

    // 3. UDP Unicast multi-codec matrix (HEVC, AV1, VP9, VP8 + Opus)
    let udp_cfg = RtspClientConfig {
        engine: RtspClientEngineConfig {
            transport: RtspTransportPreference::UdpUnicast,
            ..Default::default()
        },
        ..Default::default()
    };

    for (slug, codec) in [
        ("udp_hevc", VideoCodecCommon::HEVC),
        ("udp_av1", VideoCodecCommon::AV1),
        ("udp_vp9", VideoCodecCommon::VP9),
        ("udp_vp8", VideoCodecCommon::VP8),
    ] {
        let url = format!("rtsp://{}/live/{slug}", env.addr);
        let play_tap = MemoryTap::new();

        let (pub_tx, mut pub_rx) = mpsc::channel(32);
        let pub_url = url.clone();
        let pub_cfg = udp_cfg.clone();
        let pub_handle = tokio::spawn(async move {
            RtspClient::new(pub_cfg)
                .push(&pub_url, &mut pub_rx, None)
                .await
        });

        let mut seq = build_codec_opus_sequence(codec);
        let heartbeat_pair = seq.split_off(4);
        for f in seq {
            pub_tx.send(f).await.unwrap();
        }
        tokio::time::sleep(Duration::from_millis(60)).await;

        let (mut play_sink, mut play_rx) = FuturesMpscMediaSink::channel(64);
        let play_url = url.clone();
        let play_cfg = udp_cfg.clone();
        let play_tap_clone = play_tap.clone();
        let play_handle = tokio::spawn(async move {
            RtspClient::new(play_cfg)
                .with_tap(play_tap_clone)
                .pull_into_sink(&play_url, &mut play_sink)
                .await
        });

        // Pump live A/V frames at 25ms intervals until the UDP player receives both video keyframe & Opus audio,
        // eliminating CPU scheduling races under heavy workspace test concurrency.
        let mut frames = Vec::new();
        let mut next_ts_ms = 40u64;
        tokio::time::timeout(Duration::from_secs(4), async {
            loop {
                let mut v = heartbeat_pair[0].clone();
                v.set_decode_timestamp_ms(next_ts_ms);
                v.set_presentation_timestamp_ms(next_ts_ms);
                let mut a = heartbeat_pair[1].clone();
                a.set_decode_timestamp_ms(next_ts_ms);
                a.set_presentation_timestamp_ms(next_ts_ms);
                next_ts_ms += 40;
                pub_tx.send(v).await.unwrap();
                pub_tx.send(a).await.unwrap();

                let poll_until = tokio::time::Instant::now() + Duration::from_millis(25);
                while let Ok(Some(item)) = tokio::time::timeout_at(poll_until, play_rx.next()).await
                {
                    frames.push(item.frame);
                }

                let has_vkf = frames
                    .iter()
                    .any(|f| f.video_codec_id() == Some(codec) && f.is_video_key_frame());
                let has_opus = frames
                    .iter()
                    .any(|f| f.audio_codec_id() == Some(AudioCodecCommon::OPUS));
                if has_vkf && has_opus {
                    break;
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for UDP {codec:?} + Opus frames"));

        drop(pub_tx);

        let pub_rep = tokio::time::timeout(Duration::from_secs(4), pub_handle)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let play_rep = tokio::time::timeout(Duration::from_secs(4), play_handle)
            .await
            .unwrap()
            .unwrap()
            .unwrap();

        assert_eq!(pub_rep.negotiated_transports.len(), 2, "codec={codec:?}");
        assert!(
            pub_rep
                .negotiated_transports
                .iter()
                .all(|t| matches!(t, RtspNegotiatedTransport::UdpUnicast { .. })),
            "codec={codec:?}"
        );
        assert_eq!(play_rep.negotiated_transports.len(), 2, "codec={codec:?}");
        assert!(
            play_rep
                .negotiated_transports
                .iter()
                .all(|t| matches!(t, RtspNegotiatedTransport::UdpUnicast { .. })),
            "codec={codec:?}"
        );

        while let Some(item) = play_rx.next().await {
            frames.push(item.frame);
        }
        assert!(
            frames
                .iter()
                .any(|f| f.video_codec_id() == Some(codec) && f.is_video_key_frame()),
            "missing UDP video keyframe for {codec:?}"
        );
        assert!(
            frames
                .iter()
                .any(|f| f.audio_codec_id() == Some(AudioCodecCommon::OPUS)),
            "missing UDP Opus audio frame for {codec:?}"
        );
        assert!(
            play_tap.snapshot().iter().any(|(_, ev)| matches!(
                ev,
                TapEvent::TransportUnit {
                    kind: TapTransportKind::Rtp {
                        transport: RtpWireTransport::Udp { .. },
                        ..
                    },
                    ..
                }
            )),
            "missing Udp RtpWireTransport tap for {codec:?}"
        );
    }
}

#[derive(Debug)]
struct DigestChallengeAuthMiddleware;

impl AuthMiddleware for DigestChallengeAuthMiddleware {
    fn authenticate<'a>(&'a self, request: &'a AuthRequest) -> AuthFuture<'a> {
        Box::pin(async move {
            let challenge = Some(
                r#"Digest realm="yams-rtsp", nonce="nonce-e2e-74", algorithm=SHA-256, qop="auth""#
                    .to_owned(),
            );
            match &request.credential {
                AuthCredential::RawAuthorization(hdr)
                    if hdr.starts_with("Digest ")
                        && hdr.contains(r#"username="alice""#)
                        && hdr.contains(r#"realm="yams-rtsp""#)
                        && hdr.contains(r#"nonce="nonce-e2e-74""#)
                        && hdr.contains("algorithm=SHA-256") =>
                {
                    AuthDecision::Allow
                }
                _ => AuthDecision::Unauthorized {
                    reason: "digest required".to_owned(),
                    challenge,
                },
            }
        })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_rtsp_digest_auth_401_challenge_pli_and_teardown_e2e() {
    let auth_mw: SharedAuthMiddleware = Arc::new(DigestChallengeAuthMiddleware);
    let env = TestRtspEnv::start_with_auth(Some(auth_mw)).await;

    // 1. Unauthenticated client is rejected with AuthenticationFailed
    {
        let unauthed_url = format!("rtsp://{}/live/protected", env.addr);
        let (mut sink, _rx) = FuturesMpscMediaSink::channel(4);
        let err = RtspClient::default()
            .pull_into_sink(&unauthed_url, &mut sink)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            RtspClientError::AuthenticationFailed {
                method: "DESCRIBE",
                ..
            }
        ));
    }

    // 2. Wrong username is rejected after 1 challenge retry (never loops infinitely!)
    {
        let wrong_cfg = RtspClientConfig {
            engine: RtspClientEngineConfig {
                auth: Some(ClientAuth::UsernamePassword {
                    username: "mallory".to_owned(),
                    password: "wrong".to_owned(),
                }),
                ..Default::default()
            },
            ..Default::default()
        };
        let url = format!("rtsp://{}/live/protected", env.addr);
        let (mut sink, _rx) = FuturesMpscMediaSink::channel(4);
        let err = RtspClient::new(wrong_cfg)
            .pull_into_sink(&url, &mut sink)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            RtspClientError::AuthenticationFailed {
                method: "DESCRIBE",
                ..
            }
        ));
    }

    // 3. Valid userinfo credentials succeed across ANNOUNCE, DESCRIBE, PLAY, RequestKeyFrame (PLI), and Stop (TEARDOWN)
    let authed_url = format!("rtsp://alice:s3cr3t@{}/live/protected_vp8", env.addr);
    let play_tap = MemoryTap::new();

    let (pub_tx, mut pub_rx) = mpsc::channel(32);
    let (pub_ctrl_tx, mut pub_ctrl_rx) = mpsc::channel(4);
    let pub_url = authed_url.clone();
    let pub_task = tokio::spawn(async move {
        RtspClient::default()
            .push(&pub_url, &mut pub_rx, Some(&mut pub_ctrl_rx))
            .await
    });

    let mut seq = build_codec_opus_sequence(VideoCodecCommon::VP8);
    let trailing = seq.split_off(4);
    for f in seq {
        pub_tx.send(f).await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(60)).await;

    let (mut play_sink, mut play_rx) = FuturesMpscMediaSink::channel(32);
    let (play_ctrl_tx, mut play_ctrl_rx) = mpsc::channel(4);
    let play_url = authed_url.clone();
    let play_tap_clone = play_tap.clone();
    let play_task = tokio::spawn(async move {
        RtspClient::default()
            .with_tap(play_tap_clone)
            .pull(&play_url, &mut play_sink, Some(&mut play_ctrl_rx))
            .await
    });

    tokio::time::sleep(Duration::from_millis(60)).await;
    for f in trailing {
        pub_tx.send(f).await.unwrap();
    }

    wait_for_video_and_opus(&mut play_rx, VideoCodecCommon::VP8).await;

    // Request an immediate keyframe (emits RTCP PLI) and then gracefully Stop (emits RTCP BYE + TEARDOWN)
    play_ctrl_tx
        .send(ClientControl::RequestKeyFrame)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(30)).await;
    play_ctrl_tx.send(ClientControl::Stop).await.unwrap();
    pub_ctrl_tx.send(ClientControl::Stop).await.unwrap();

    let play_rep = tokio::time::timeout(Duration::from_secs(4), play_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let pub_rep = tokio::time::timeout(Duration::from_secs(4), pub_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(play_rep.frames_received >= 3);
    assert!(pub_rep.frames_published >= 4);

    let events = play_tap.snapshot();
    assert!(events.iter().any(|(_, ev)| matches!(
        ev,
        TapEvent::Qos(TapQosEvent::Feedback {
            kind: "PLI",
            direction: TapDir::Tx,
            ..
        })
    )));
    assert!(events.iter().any(|(_, ev)| matches!(
        ev,
        TapEvent::Signaling(TapSignalingEvent::RtspControl {
            direction: TapDir::Tx,
            summary,
            ..
        }) if summary.starts_with("TEARDOWN ")
    )));
}

#[allow(deprecated)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_rtsps_tls13_push_and_pull_e2e() {
    use p256::{
        ecdsa::{Signature, SigningKey as P256SigningKey, signature::Signer as _},
        pkcs8::EncodePrivateKey as _,
    };
    use rand::RngCore as _;
    use rcgen::{
        CertificateParams, PKCS_ECDSA_P256_SHA256, PublicKeyData, SignatureAlgorithm,
        SigningKey as RcgenSigningKey,
    };
    use rustls::{
        ServerConfig, ServerConnection,
        pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer},
    };

    struct EphemeralP256 {
        sk: P256SigningKey,
        pub_sec1: Vec<u8>,
    }
    impl PublicKeyData for EphemeralP256 {
        fn der_bytes(&self) -> &[u8] {
            &self.pub_sec1
        }
        fn algorithm(&self) -> &'static SignatureAlgorithm {
            &PKCS_ECDSA_P256_SHA256
        }
    }
    impl RcgenSigningKey for EphemeralP256 {
        fn sign(&self, msg: &[u8]) -> Result<Vec<u8>, rcgen::Error> {
            let sig: Signature = self.sk.sign(msg);
            Ok(sig.to_der().as_bytes().to_vec())
        }
    }

    let mut raw_sk = [0u8; 32];
    let sk = loop {
        rand::rng().fill_bytes(&mut raw_sk);
        if let Ok(k) = P256SigningKey::from_bytes(&raw_sk.into()) {
            break k;
        }
    };
    let pub_sec1 = sk.verifying_key().to_sec1_point(false).as_bytes().to_vec();
    let pkcs8_der = sk.to_pkcs8_der().unwrap();
    let rcgen_key = EphemeralP256 { sk, pub_sec1 };
    let mut params = CertificateParams::new(vec!["localhost".to_owned()]).unwrap();
    params.serial_number = Some(rcgen::SerialNumber::from_slice(&[7, 4, 0, 4, 1, 2, 3, 4]));
    let cert = params.self_signed(&rcgen_key).unwrap();
    let cert_der = CertificateDer::from(cert.der().to_vec());
    let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(pkcs8_der.as_bytes().to_vec()));

    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let server_tls_cfg = Arc::new(
        ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der], key_der)
            .unwrap(),
    );

    let env = TestRtspEnv::start().await;
    let backend_addr = env.addr;
    let tls_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tls_port = tls_listener.local_addr().unwrap().port();

    // Minimal in-process TLS 1.3 terminator forwarding decrypted RTSPS bytes to `RtspServer`
    tokio::spawn(async move {
        while let Ok((mut tcp, _peer_addr)) = tls_listener.accept().await {
            let cfg = server_tls_cfg.clone();
            tokio::spawn(async move {
                let Ok(mut plain_bridge) = tokio::net::TcpStream::connect(backend_addr).await
                else {
                    return;
                };
                let _ = plain_bridge.set_nodelay(true);

                let mut tls_srv = ServerConnection::new(cfg).unwrap();
                let mut tcp_rx = [0u8; 8192];
                let mut app_rx = [0u8; 8192];
                loop {
                    while tls_srv.wants_write() {
                        let mut out = Vec::new();
                        if tls_srv.write_tls(&mut out).is_err() {
                            return;
                        }
                        if tcp.write_all(&out).await.is_err() {
                            return;
                        }
                    }
                    tokio::select! {
                        res = tcp.read(&mut tcp_rx) => {
                            let Ok(n) = res else { return; };
                            if n == 0 { return; }
                            let mut slice = &tcp_rx[..n];
                            while !slice.is_empty() {
                                let Ok(c) = tls_srv.read_tls(&mut slice) else { return; };
                                if c == 0 { break; }
                                if tls_srv.process_new_packets().is_err() { return; }
                            }
                            let mut plain_tmp = [0u8; 4096];
                            while let Ok(k) = std::io::Read::read(&mut tls_srv.reader(), &mut plain_tmp) {
                                if k == 0 { break; }
                                if plain_bridge.write_all(&plain_tmp[..k]).await.is_err() { return; }
                            }
                        }
                        res = plain_bridge.read(&mut app_rx), if !tls_srv.is_handshaking() => {
                            let Ok(n) = res else { return; };
                            if n == 0 {
                                tls_srv.send_close_notify();
                                while tls_srv.wants_write() {
                                    let mut out = Vec::new();
                                    let _ = tls_srv.write_tls(&mut out);
                                    let _ = tcp.write_all(&out).await;
                                }
                                return;
                            }
                            let _ = std::io::Write::write_all(&mut tls_srv.writer(), &app_rx[..n]);
                        }
                    }
                }
            });
        }
    });

    let rtsps_url = format!("rtsps://localhost:{tls_port}/live/secure_av1");
    let pub_tap = MemoryTap::new();
    let (pub_tx, mut pub_rx) = mpsc::channel(32);
    let (pub_ctrl_tx, mut pub_ctrl_rx) = mpsc::channel(4);

    let pub_url = rtsps_url.clone();
    let pub_tap_clone = pub_tap.clone();
    let pub_task = tokio::spawn(async move {
        RtspClient::default()
            .with_tap(pub_tap_clone)
            .push(&pub_url, &mut pub_rx, Some(&mut pub_ctrl_rx))
            .await
    });

    let mut seq = build_codec_opus_sequence(VideoCodecCommon::AV1);
    let trailing = seq.split_off(4);
    for f in seq {
        pub_tx.send(f).await.unwrap();
    }
    tokio::time::sleep(Duration::from_millis(60)).await;

    let (mut play_sink, mut play_rx) = FuturesMpscMediaSink::channel(16);
    let (play_ctrl_tx, mut play_ctrl_rx) = mpsc::channel(4);
    let play_url = rtsps_url.clone();
    let play_task = tokio::spawn(async move {
        RtspClient::default()
            .pull(&play_url, &mut play_sink, Some(&mut play_ctrl_rx))
            .await
    });

    tokio::time::sleep(Duration::from_millis(60)).await;
    for f in trailing {
        pub_tx.send(f).await.unwrap();
    }

    wait_for_video_and_opus(&mut play_rx, VideoCodecCommon::AV1).await;

    play_ctrl_tx.send(ClientControl::Stop).await.unwrap();
    pub_ctrl_tx.send(ClientControl::Stop).await.unwrap();

    let play_rep = tokio::time::timeout(Duration::from_secs(4), play_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let pub_rep = tokio::time::timeout(Duration::from_secs(4), pub_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(play_rep.frames_received >= 3);
    assert!(pub_rep.frames_published >= 4);

    assert!(pub_tap.snapshot().iter().any(|(_, ev)| matches!(
        ev,
        TapEvent::Handshake(TapHandshakeEvent::TlsEstablished {
            protocol_version: "TLSv1.3",
            ..
        })
    )));
}

#[tokio::test]
async fn test_rtsp_single_track_tcp_fallback_preserves_earlier_udp_track() {
    use tokio::net::UdpSocket;

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let rtsp_port = listener.local_addr().unwrap().port();
    let srv_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let srv_udp_port = srv_udp.local_addr().unwrap().port();

    let server_task = tokio::spawn(async move {
        let (mut tcp, _) = listener.accept().await.unwrap();
        let mut read_buf = vec![0u8; 8192];
        let mut pending = Vec::new();
        let mut track0_client_rtp_port: Option<u16> = None;
        let mut track1_interleaved_ch: u8 = 2;

        loop {
            while pending.first().copied() == Some(b'$') {
                while pending.len() < 4 {
                    let n = tcp.read(&mut read_buf).await.unwrap();
                    assert!(n > 0);
                    pending.extend_from_slice(&read_buf[..n]);
                }
                let frame_len = u16::from_be_bytes([pending[2], pending[3]]) as usize;
                while pending.len() < 4 + frame_len {
                    let n = tcp.read(&mut read_buf).await.unwrap();
                    assert!(n > 0);
                    pending.extend_from_slice(&read_buf[..n]);
                }
                pending.drain(..4 + frame_len);
            }
            while !pending.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = tcp.read(&mut read_buf).await.unwrap();
                assert!(n > 0, "unexpected client EOF during RTSP negotiation");
                pending.extend_from_slice(&read_buf[..n]);
            }
            if pending.first().copied() == Some(b'$') {
                continue;
            }
            let head_end = pending.windows(4).position(|w| w == b"\r\n\r\n").unwrap() + 4;
            let req_text = String::from_utf8(pending.drain(..head_end).collect()).unwrap();
            let first_line = req_text.lines().next().unwrap();
            let cseq = req_text
                .lines()
                .find_map(|l| {
                    l.split_once(':')
                        .and_then(|(k, v)| k.trim().eq_ignore_ascii_case("CSeq").then(|| v.trim()))
                })
                .unwrap();

            if first_line.starts_with("OPTIONS ") {
                let resp = format!(
                    "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nPublic: DESCRIBE, SETUP, PLAY, TEARDOWN\r\n\r\n"
                );
                tcp.write_all(resp.as_bytes()).await.unwrap();
            } else if first_line.starts_with("DESCRIBE ") {
                let sdp = "\
v=0\r\n\
o=- 1 1 IN IP4 127.0.0.1\r\n\
s=mixed\r\n\
t=0 0\r\n\
a=control:*\r\n\
m=video 0 RTP/AVP 96\r\n\
a=rtpmap:96 H264/90000\r\n\
a=fmtp:96 packetization-mode=1\r\n\
a=control:streamid=0\r\n\
m=audio 0 RTP/AVP 111\r\n\
a=rtpmap:111 opus/48000/2\r\n\
a=control:streamid=1\r\n";
                let resp = format!(
                    "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nContent-Type: application/sdp\r\nContent-Length: {}\r\n\r\n{sdp}",
                    sdp.len()
                );
                tcp.write_all(resp.as_bytes()).await.unwrap();
            } else if first_line.starts_with("SETUP ") && first_line.contains("streamid=0") {
                let transport = req_text
                    .lines()
                    .find_map(|l| {
                        l.split_once(':').and_then(|(k, v)| {
                            k.trim().eq_ignore_ascii_case("Transport").then(|| v.trim())
                        })
                    })
                    .unwrap();
                let cp = transport
                    .split(';')
                    .find_map(|part| part.strip_prefix("client_port="))
                    .unwrap();
                let rtp_p: u16 = cp.split('-').next().unwrap().parse().unwrap();
                track0_client_rtp_port = Some(rtp_p);
                let resp = format!(
                    "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: SESS42\r\nTransport: RTP/AVP;unicast;client_port={rtp_p}-{};server_port={srv_udp_port}-{}\r\n\r\n",
                    rtp_p + 1,
                    srv_udp_port + 1
                );
                tcp.write_all(resp.as_bytes()).await.unwrap();
            } else if first_line.starts_with("SETUP ") && first_line.contains("streamid=1") {
                let transport = req_text
                    .lines()
                    .find_map(|l| {
                        l.split_once(':').and_then(|(k, v)| {
                            k.trim().eq_ignore_ascii_case("Transport").then(|| v.trim())
                        })
                    })
                    .unwrap();
                if !transport.contains("interleaved=") {
                    let resp =
                        format!("RTSP/1.0 461 Unsupported Transport\r\nCSeq: {cseq}\r\n\r\n");
                    tcp.write_all(resp.as_bytes()).await.unwrap();
                } else {
                    let il = transport
                        .split(';')
                        .find_map(|part| part.strip_prefix("interleaved="))
                        .unwrap();
                    track1_interleaved_ch = il.split('-').next().unwrap().parse().unwrap();
                    let resp = format!(
                        "RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: SESS42\r\nTransport: RTP/AVP/TCP;unicast;interleaved={il}\r\n\r\n"
                    );
                    tcp.write_all(resp.as_bytes()).await.unwrap();
                }
            } else if first_line.starts_with("PLAY ") {
                let resp = format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: SESS42\r\n\r\n");
                tcp.write_all(resp.as_bytes()).await.unwrap();

                // Send H.264 IDR + P RTP over UDP to track 0 (TimestampGrouper flushes AU 1 on timestamp change)
                let dst = SocketAddr::new(
                    IpAddr::V4(Ipv4Addr::LOCALHOST),
                    track0_client_rtp_port.unwrap(),
                );
                let mut h264_rtp_1 = vec![
                    0x80, 0xE0, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x11, 0x22, 0x33, 0x44,
                ];
                h264_rtp_1.extend_from_slice(&[0x65, 0x88, 0x84, 0x00, 0x10]);
                srv_udp.send_to(&h264_rtp_1, dst).await.unwrap();

                let mut h264_rtp_2 = vec![
                    0x80, 0xE0, 0x00, 0x02, 0x00, 0x00, 0x0B, 0xB8, 0x11, 0x22, 0x33, 0x44,
                ];
                h264_rtp_2.extend_from_slice(&[0x41, 0x9A, 0x24, 0x6C]);
                srv_udp.send_to(&h264_rtp_2, dst).await.unwrap();

                // Send Opus RTP over TCP interleaved on track 1
                let mut opus_rtp = vec![
                    0x80, 0xEF, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x55, 0x66, 0x77, 0x88,
                ];
                opus_rtp.extend_from_slice(b"opus-tcp");
                let mut frame = Vec::with_capacity(4 + opus_rtp.len());
                frame.push(b'$');
                frame.push(track1_interleaved_ch);
                frame.extend_from_slice(&(opus_rtp.len() as u16).to_be_bytes());
                frame.extend_from_slice(&opus_rtp);
                tcp.write_all(&frame).await.unwrap();
            } else if first_line.starts_with("TEARDOWN ") {
                let resp = format!("RTSP/1.0 200 OK\r\nCSeq: {cseq}\r\nSession: SESS42\r\n\r\n");
                tcp.write_all(resp.as_bytes()).await.unwrap();
                break;
            }
        }
    });

    let cfg = RtspClientConfig {
        engine: RtspClientEngineConfig {
            transport: RtspTransportPreference::UdpWithTcpFallback,
            ..Default::default()
        },
        ..Default::default()
    };
    let client = RtspClient::new(cfg);
    let url = format!("rtsp://127.0.0.1:{rtsp_port}/live/mixed");
    let (mut sink, mut rx) = FuturesMpscMediaSink::channel(16);
    let (ctrl_tx, mut ctrl_rx) = mpsc::channel(4);

    let pull_task =
        tokio::spawn(async move { client.pull(&url, &mut sink, Some(&mut ctrl_rx)).await });

    let mut got_udp_video = false;
    let mut got_tcp_audio = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while tokio::time::Instant::now() < deadline && (!got_udp_video || !got_tcp_audio) {
        if let Ok(Some(item)) = tokio::time::timeout(Duration::from_secs(2), rx.next()).await {
            match item.frame {
                MediaFrame::Video { .. } => got_udp_video = true,
                MediaFrame::Audio { .. } => got_tcp_audio = true,
                _ => {}
            }
        }
    }

    assert!(
        got_udp_video,
        "track 0 UDP video must still arrive when track 1 falls back to TCP"
    );
    assert!(got_tcp_audio, "track 1 TCP interleaved audio must arrive");

    ctrl_tx.send(ClientControl::Stop).await.unwrap();
    let rep = tokio::time::timeout(Duration::from_secs(3), pull_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(rep.udp_fell_back_to_tcp);
    assert_eq!(rep.negotiated_transports.len(), 2);
    server_task.await.unwrap();
}
