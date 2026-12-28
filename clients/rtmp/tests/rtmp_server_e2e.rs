//! End-to-end `rtmp-client` (`push` + `pull`) <-> `rtmp-server` <-> `StreamCenter` closed-loop tests.
//!
//! Verifies:
//! 1. Legacy `AVC + AAC` and Enhanced-RTMP v2 `HEVC`, `AV1`, `VP9`, `VP8` + `Opus` live publish -> play
//!    roundtrips using real `RtmpClient::push` and `RtmpClient::pull`.
//! 2. Multi-chunk (> 8 KiB) keyframe fragmentation across 3 RTMP chunks and exact N-chunk-to-1-frame
//!    `TapQosEvent::FrameLineage` correlation on both publisher (`Tx`) and player (`Rx`) `WireTap`s.
//! 3. Full `WireTap` telemetry (`TcpConnected`, `RtmpHandshake` `C0C1`/`S0S1S2`/`C2`, `RtmpAmfCommand`,
//!    `RtmpChunk`, `FrameLineage`), `ClientControl::Stop`, and `NetStream.Play.StreamNotFound` rejection.
//! 4. `rtmps://` TLS 1.3 publish & play over `RustlsClientStream`.

use std::{net::SocketAddr, num::NonZeroU32, sync::Arc, time::Duration};

use client_utils::{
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
use futures::{StreamExt, channel::mpsc::Receiver};
use rtmp_client::{
    client::{RtmpClient, RtmpClientConfig},
    errors::{RtmpClientError, RtmpCommandStage, RtmpStatusCode},
    handshake::RtmpNegotiatedHandshakeMode,
};
use rtmp_server::{
    config::{ChunkSize, RtmpSessionConfig},
    server::RtmpServer,
};
use stream_center::{gop::MediaFrame, metadata::StreamMetadata, stream_center::StreamCenter};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
    sync::mpsc,
};
use tokio_util::bytes::Bytes;
use wire_codec::WireDecode;

struct TestRtmpEnv {
    addr: SocketAddr,
}

impl TestRtmpEnv {
    async fn start() -> Self {
        let mut stream_center = StreamCenter::new();
        let sc_tx = stream_center.handle();
        tokio::spawn(async move {
            let _ = stream_center.run().await;
        });

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = RtmpServer::new(
            listener,
            RtmpSessionConfig {
                chunk_size: ChunkSize::try_from(4_096).unwrap(),
                write_timeout_ms: 10_000,
                read_timeout_ms: 10_000,
            },
            sc_tx,
            server_utils::auth::AdmissionService::local_development(),
        );
        tokio::spawn(async move {
            let _ = srv.run_until(Default::default()).await;
        });

        Self { addr }
    }
}

async fn send_batch(publisher: &mpsc::Sender<MediaFrame>, frames: Vec<MediaFrame>) {
    for frame in frames {
        publisher.send(frame).await.unwrap();
    }
    // push() only reads frames after NetStream.Publish.Start. Reserving the
    // entire queue waits for that acknowledgement and consumption of the batch.
    let _permits = publisher
        .reserve_many(publisher.max_capacity())
        .await
        .expect("publisher exited before accepting the frames");
}

async fn prime_publication(
    publisher: &mpsc::Sender<MediaFrame>,
    mut frames: Vec<MediaFrame>,
    prefix_len: usize,
) -> Vec<MediaFrame> {
    let tail = frames.split_off(prefix_len);
    tokio::time::timeout(Duration::from_secs(3), send_batch(publisher, frames))
        .await
        .expect("publisher did not accept the initial frames");
    tail
}

async fn play_live_tail(
    publisher: &mpsc::Sender<MediaFrame>,
    player: &mut Receiver<SequencedMediaFrame>,
    tail: Vec<MediaFrame>,
    live_frame: fn(&MediaFrame) -> bool,
) -> Vec<SequencedMediaFrame> {
    tokio::time::timeout(Duration::from_secs(3), async {
        let mut received = Vec::new();
        let mut pending = Some(tail);
        while let Some(item) = player.next().await {
            // Receiving the initial keyframe proves the subscription is active.
            // Only the trailing frames can satisfy the live-frame predicate.
            if pending.is_none() && live_frame(&item.frame) {
                received.push(item);
                return received;
            }
            if item.frame.is_video_key_frame()
                && let Some(frames) = pending.take()
            {
                send_batch(publisher, frames).await;
            }
            received.push(item);
        }
        panic!("playback ended before the live frame");
    })
    .await
    .expect("playback did not reach the live frame")
}

fn is_live_enhanced_keyframe(frame: &MediaFrame) -> bool {
    frame.is_video_key_frame() && frame.get_decode_timestamp_ms() == 80
}

fn build_h264_aac_multichunk_sequence() -> Vec<MediaFrame> {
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

    // Build a 9,000-byte IDR NALU (> 2 * 4096 chunk_size -> spans 3 RTMP chunks!)
    let mut big_idr_bytes = vec![0x65u8; 9_000];
    big_idr_bytes[1] = 0x88;
    big_idr_bytes[2] = 0x84;
    let big_idr = NalUnit::decode_exact(Bytes::from(big_idr_bytes)).unwrap();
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
                21_333_333,
            ),
            payload: Bytes::from_static(&[0xDE, 0xAD, 0xBE, 0xEF]),
        },
        MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::CodedFrames,
                MediaFrameTimestamp::new(31_250_000, 33_250_000),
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
                42_666_666,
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

fn build_enhanced_sequence(video_codec: VideoCodecCommon) -> Vec<MediaFrame> {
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
            let mut ts = MediaFrameTimestamp::with_timestamp_nano(40_000_000);
            ts.apply_offset_ms(16);
            let kf = MediaFrame::Video {
                frame_info: VideoFrameInfo::new(VideoCodecCommon::HEVC, FrameType::KeyFrame, ts),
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
                Vp9VideoConfig::from_intra_info(kf_hdr.profile, kf_hdr.intra_info().unwrap())
                    .unwrap();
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

    let mut second_kf = vkf.clone();
    second_kf.set_decode_timestamp_ms(80);
    second_kf.set_presentation_timestamp_ms(80);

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
        vkf,
        MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::OPUS,
                FrameType::CodedFrames,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                45_000_000,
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
                85_000_000,
            ),
            payload: Bytes::from_static(&[0xFC, 0x40, 0x50, 0x60]),
        },
    ]
}

#[tokio::test]
async fn test_rtmp_client_push_and_pull_multicodec_and_multichunk_wiretap_lineage() {
    let env = TestRtmpEnv::start().await;

    // 1. Non-existent stream play rejection
    {
        let missing_url = format!("rtmp://{}/live/does_not_exist", env.addr);
        let (mut sink, _rx) = frame_channel(4);
        let err = RtmpClient::default()
            .pull_into_sink(&missing_url, &mut sink)
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            RtmpClientError::PlayNotFound {
                stage: RtmpCommandStage::Play
            }
        ));
    }

    // 2. Legacy and negotiated AVC + AAC with a 9,000-byte three-chunk IDR.
    for enhanced in [false, true] {
        let mut player = RtmpClientConfig::default();
        player.engine.enable_enhanced_rtmp = enhanced;
        let publisher = player.clone();
        let url = format!("rtmp://{}/live/avc_aac_multichunk_{enhanced}", env.addr);
        let pub_tap = MemoryTap::new();
        let play_tap = MemoryTap::new();

        let (pub_tx, mut pub_rx) = mpsc::channel(32);
        let pub_url = url.clone();
        let pub_tap_clone = pub_tap.clone();
        let pub_handle = tokio::spawn(async move {
            RtmpClient::new(publisher)
                .with_tap(pub_tap_clone)
                .push(&pub_url, &mut pub_rx, None)
                .await
        });

        let trailing = prime_publication(&pub_tx, build_h264_aac_multichunk_sequence(), 5).await;

        let (mut play_sink, mut play_rx) = frame_channel(32);
        let play_url = url.clone();
        let play_tap_clone = play_tap.clone();
        let play_handle = tokio::spawn(async move {
            RtmpClient::new(player)
                .with_tap(play_tap_clone)
                .pull_into_sink(&play_url, &mut play_sink)
                .await
        });

        let mut received = play_live_tail(&pub_tx, &mut play_rx, trailing, |frame| {
            frame.is_audio() && frame.get_decode_timestamp_ms() == 42
        })
        .await;
        // Drop `pub_tx` -> RtmpClient::push sends FCUnpublish + deleteStream -> RtmpServer closes subscriber!
        drop(pub_tx);

        let pub_report = tokio::time::timeout(Duration::from_secs(3), pub_handle)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let play_report = tokio::time::timeout(Duration::from_secs(3), play_handle)
            .await
            .unwrap()
            .unwrap()
            .unwrap();

        assert_eq!(
            pub_report.handshake_mode,
            Some(RtmpNegotiatedHandshakeMode::Complex)
        );
        assert_eq!(
            play_report.handshake_mode,
            Some(RtmpNegotiatedHandshakeMode::Complex)
        );
        assert_eq!(pub_report.frames_published, 8);
        assert!(play_report.frames_received >= 6);

        while let Some(item) = play_rx.next().await {
            received.push(item);
        }
        assert_eq!(received.len() as u64, play_report.frames_received);

        let audio_ns = if enhanced { 42_666_666 } else { 42_000_000 };
        let video_ns = if enhanced { 33_250_000 } else { 33_000_000 };
        assert!(
            received
                .iter()
                .any(|item| item.frame.is_audio()
                    && item.frame.get_decode_timestamp_ns() == audio_ns)
        );
        assert!(received.iter().any(|item| item.frame.is_video()
            && item.frame.get_decode_timestamp_ns() == video_ns
            && item.frame.get_presentation_timestamp_ns() == video_ns - 2_000_000));

        // Verify the 9,000-byte IDR keyframe arrived intact
        assert!(received.iter().any(|item| {
            item.frame.video_codec_id() == Some(VideoCodecCommon::AVC)
                && item.frame.is_video_key_frame()
                && item.frame.payload_bytes_len() >= 9_000
        }));

        // Verify 3-chunk-to-1-frame FrameLineage on BOTH publisher (Tx) and player (Rx)!
        for (label, tap) in [("publisher", &pub_tap), ("player", &play_tap)] {
            let events = tap.snapshot();
            assert!(
                events.iter().any(|(_, ev)| matches!(
                    ev,
                    TapEvent::Handshake(TapHandshakeEvent::RtmpHandshake { step: "C0C1", .. })
                )),
                "{label} missing C0C1"
            );
            assert!(
                events.iter().any(|(_, ev)| matches!(
                    ev,
                    TapEvent::Handshake(TapHandshakeEvent::RtmpHandshake { step: "S0S1S2", .. })
                )),
                "{label} missing S0S1S2"
            );
            assert!(
                events.iter().any(|(_, ev)| matches!(
                    ev,
                    TapEvent::Signaling(TapSignalingEvent::RtmpAmfCommand {
                        direction: TapDir::Tx,
                        name,
                        ..
                    }) if name.as_ref() == "connect"
                )),
                "{label} missing connect command tap"
            );
            assert!(
                events.iter().any(|(_, ev)| matches!(
                    ev,
                    TapEvent::TransportUnit {
                        kind: TapTransportKind::RtmpChunk { fmt: 3, .. },
                        ..
                    }
                )),
                "{label} missing Type 3 continuation chunk tap"
            );
            assert!(
                events.iter().any(|(_, ev)| matches!(
                    ev,
                    TapEvent::Qos(TapQosEvent::FrameLineage {
                        units,
                        is_keyframe: true,
                        ..
                    }) if units.len() == 3
                )),
                "{label} missing 3-chunk keyframe FrameLineage"
            );
        }
    }

    // 3. Enhanced-RTMP v2 multi-codec closed loop (HEVC, AV1, VP9, VP8 + Opus)
    for (slug, codec) in [
        ("ertmp_hevc", VideoCodecCommon::HEVC),
        ("ertmp_av1", VideoCodecCommon::AV1),
        ("ertmp_vp9", VideoCodecCommon::VP9),
        ("ertmp_vp8", VideoCodecCommon::VP8),
    ] {
        let url = format!("rtmp://{}/live/{slug}", env.addr);
        let (pub_tx, mut pub_rx) = mpsc::channel(32);
        let pub_url = url.clone();
        let pub_handle = tokio::spawn(async move {
            RtmpClient::default()
                .push(&pub_url, &mut pub_rx, None)
                .await
        });

        let trailing = prime_publication(&pub_tx, build_enhanced_sequence(codec), 4).await;

        let (mut play_sink, mut play_rx) = frame_channel(32);
        let play_url = url.clone();
        let play_handle = tokio::spawn(async move {
            RtmpClient::default()
                .pull_into_sink(&play_url, &mut play_sink)
                .await
        });

        let mut received =
            play_live_tail(&pub_tx, &mut play_rx, trailing, is_live_enhanced_keyframe).await;
        drop(pub_tx);

        let pub_rep = tokio::time::timeout(Duration::from_secs(3), pub_handle)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let play_rep = tokio::time::timeout(Duration::from_secs(3), play_handle)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(pub_rep.frames_published, 6, "codec={codec:?}");
        assert!(play_rep.frames_received >= 5, "codec={codec:?}");

        while let Some(item) = play_rx.next().await {
            received.push(item);
        }
        assert_eq!(
            received.len() as u64,
            play_rep.frames_received,
            "codec={codec:?}"
        );
        assert!(
            received.iter().any(|item| {
                item.frame.video_codec_id() == Some(codec) && item.frame.is_video_key_frame()
            }),
            "missing video keyframe for {codec:?}"
        );
        assert!(
            received
                .iter()
                .any(|item| item.frame.audio_codec_id() == Some(AudioCodecCommon::OPUS)),
            "missing Opus audio frame for {codec:?}"
        );
    }
}

#[allow(deprecated)]
#[tokio::test]
async fn test_rtmps_tls13_push_and_pull_with_client_control_stop() {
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
    params.serial_number = Some(rcgen::SerialNumber::from_slice(&[9, 8, 7, 6, 5, 4, 3, 2]));
    let cert = params.self_signed(&rcgen_key).unwrap();
    let cert_der = CertificateDer::from(cert.der().to_vec());
    let key_der = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(pkcs8_der.as_bytes().to_vec()));

    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert_der.clone()).unwrap();
    let client_tls = client_utils::tls::ClientTlsConfig::with_roots(Arc::new(roots));
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let server_tls_cfg = Arc::new(
        ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der], key_der)
            .unwrap(),
    );

    let env = TestRtmpEnv::start().await;
    let backend_addr = env.addr;
    let tls_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tls_port = tls_listener.local_addr().unwrap().port();

    // Minimal in-process TLS 1.3 reverse proxy forwarding decrypted RTMPS bytes to `RtmpServer`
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

    let rtmps_url = format!("rtmps://localhost:{tls_port}/live/secure_vp8");
    let pub_tap = MemoryTap::new();
    let (pub_tx, mut pub_rx) = mpsc::channel(32);
    let (pub_ctrl_tx, mut pub_ctrl_rx) = mpsc::channel(4);

    let pub_url = rtmps_url.clone();
    let pub_tap_clone = pub_tap.clone();
    let pub_tls = client_tls.clone();
    let pub_task = tokio::spawn(async move {
        RtmpClient::new(RtmpClientConfig {
            tls: pub_tls,
            ..RtmpClientConfig::default()
        })
        .with_tap(pub_tap_clone)
        .push(&pub_url, &mut pub_rx, Some(&mut pub_ctrl_rx))
        .await
    });

    let trailing =
        prime_publication(&pub_tx, build_enhanced_sequence(VideoCodecCommon::VP8), 4).await;

    let (mut play_sink, mut play_rx) = frame_channel(16);
    let (play_ctrl_tx, mut play_ctrl_rx) = mpsc::channel(4);
    let play_url = rtmps_url.clone();
    let play_task = tokio::spawn(async move {
        RtmpClient::new(RtmpClientConfig {
            tls: client_tls,
            ..RtmpClientConfig::default()
        })
        .pull(&play_url, &mut play_sink, Some(&mut play_ctrl_rx))
        .await
    });

    play_live_tail(&pub_tx, &mut play_rx, trailing, is_live_enhanced_keyframe).await;

    play_ctrl_tx.send(ClientControl::Stop).await.unwrap();
    pub_ctrl_tx.send(ClientControl::Stop).await.unwrap();

    let play_rep = tokio::time::timeout(Duration::from_secs(3), play_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let pub_rep = tokio::time::timeout(Duration::from_secs(3), pub_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(play_rep.frames_received >= 3);
    assert_eq!(pub_rep.frames_published, 6);

    assert!(pub_tap.snapshot().iter().any(|(_, ev)| matches!(
        ev,
        TapEvent::Handshake(TapHandshakeEvent::TlsEstablished {
            protocol_version: "TLSv1.3",
            ..
        })
    )));
}

#[path = "../../utils/tests/support/blocked.rs"]
mod blocked;

#[tokio::test]
async fn stop_interrupts_a_blocked_rtmp_sink() {
    let env = TestRtmpEnv::start().await;
    let url = format!("rtmp://{}/live/blocked", env.addr);
    let (tx, mut rx) = mpsc::channel(32);
    let publish_url = url.clone();
    let publisher = tokio::spawn(async move {
        RtmpClient::default()
            .push(&publish_url, &mut rx, None)
            .await
    });
    let tail = prime_publication(&tx, build_enhanced_sequence(VideoCodecCommon::VP8), 4).await;
    let (mut sink, started) = blocked::blocked_sink();
    let (stop, mut commands) = mpsc::channel(1);
    let player = tokio::spawn(async move {
        RtmpClient::default()
            .pull(&url, &mut sink, Some(&mut commands))
            .await
    });
    send_batch(&tx, tail).await;
    tokio::time::timeout(Duration::from_secs(4), started)
        .await
        .unwrap()
        .unwrap();
    stop.send(ClientControl::Stop).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), player)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    drop(tx);
    tokio::time::timeout(Duration::from_secs(3), publisher)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
}

#[path = "support/inband.rs"]
mod inband;

#[tokio::test]
async fn inband_audio_push_play_emits_only_coded_messages_and_preserves_first_sample() {
    use inband::Track;
    let env = TestRtmpEnv::start().await;
    for (name, track, enhanced) in [
        ("mp3_legacy", Track::Mp3, false),
        ("mp3_fourcc", Track::Mp3, true),
        ("ac3_surround", Track::Ac3, true),
        ("eac3_mono", Track::Eac3, true),
    ] {
        tokio::time::timeout(Duration::from_secs(6), async {
            let mut cfg = RtmpClientConfig::default();
            cfg.engine.enable_enhanced_rtmp = enhanced;
            let publish_url = format!("rtmp://{}/live/{name}", env.addr);
            let play_url = format!("{publish_url}?tracks=audio");
            let (tx, mut rx) = mpsc::channel(8);
            let tx_tap = MemoryTap::new();
            let publish = RtmpClient::new(cfg.clone()).with_tap(tx_tap.clone());
            let publisher =
                tokio::spawn(async move { publish.push(&publish_url, &mut rx, None).await });
            let live = prime_publication(&tx, track.frames(), 2).await;
            let (mut sink, mut received) = frame_channel(8);
            let tap = MemoryTap::new();
            let play = RtmpClient::new(cfg).with_tap(tap.clone());
            let source = play_url.clone();
            let player = tokio::spawn(async move { play.pull_into_sink(&source, &mut sink).await });

            // Do not publish the second sample until we can hear the first.
            track.expect_first(&mut received).await;
            if matches!(track, Track::Ac3 | Track::Eac3) {
                let mut legacy = RtmpClientConfig::default();
                legacy.engine.enable_enhanced_rtmp = false;
                let (mut sink, mut rejected_rx) = frame_channel(4);
                let rejected = RtmpClient::new(legacy)
                    .pull_into_sink(&play_url, &mut sink)
                    .await;
                drop(sink);
                assert!(rejected_rx.next().await.is_none());
                assert!(
                    matches!(
                        rejected,
                        Err(RtmpClientError::CommandRejected {
                            stage: RtmpCommandStage::Play | RtmpCommandStage::Playing,
                            code: RtmpStatusCode::PlayFailed,
                        })
                    ),
                    "legacy RTMP playback must receive a protocol rejection: {rejected:?}"
                );
            }
            send_batch(&tx, live).await;
            track.expect_sample(&mut received, 1).await;
            drop(tx);
            assert_eq!(publisher.await.unwrap().unwrap().frames_published, 2);
            assert_eq!(player.await.unwrap().unwrap().frames_received, 3);
            assert!(received.next().await.is_none());
            inband::assert_delivery(&tx_tap, track, enhanced, TapDir::Tx);
            inband::assert_delivery(&tap, track, enhanced, TapDir::Rx);
        })
        .await
        .unwrap_or_else(|_| panic!("RTMP audio stalled on {name}"));
    }
}

#[tokio::test]
async fn inband_audio_legacy_rtmp_rejects_ac3_before_writing_media() {
    use flv_adapter::errors::FlvAdapterError;

    let env = TestRtmpEnv::start().await;
    let mut cfg = RtmpClientConfig::default();
    cfg.engine.enable_enhanced_rtmp = false;
    let tap = MemoryTap::new();
    let publish = RtmpClient::new(cfg).with_tap(tap.clone());
    let url = format!("rtmp://{}/live/ac3_legacy", env.addr);
    let (tx, mut rx) = mpsc::channel(4);
    for frame in inband::Track::Ac3.frames() {
        tx.send(frame).await.unwrap();
    }
    drop(tx);
    let error = tokio::time::timeout(Duration::from_secs(3), publish.push(&url, &mut rx, None))
        .await
        .expect("legacy AC-3 publish stalled")
        .unwrap_err();
    assert!(matches!(error, RtmpClientError::FlvAdapter(_)));
    assert!(matches!(
        yams_diagnostics::find_source::<FlvAdapterError>(&error),
        Some(FlvAdapterError::UnsupportedAudioCodec(
            AudioCodecCommon::AC3
        ))
    ));
    assert!(!tap.snapshot().iter().any(|(_, event)| matches!(
        event,
        TapEvent::TransportUnit {
            direction: TapDir::Tx,
            kind: TapTransportKind::RtmpChunk { msg_type_id: 8, .. },
            ..
        } | TapEvent::Qos(TapQosEvent::FrameLineage { .. })
    )));
}
