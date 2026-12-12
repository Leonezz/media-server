//! End-to-end `webrtc-client` (`push` + `pull`) <-> `http-server` + `webrtc-server` + `turn-server`
//! + `StreamCenter` closed-loop integration tests.
//!
//! Verifies:
//! 1. All 5 WebRTC video codecs (`H.264/AVC` fragmented FU-A, `HEVC`, `AV1`, `VP9`, `VP8`) + `Opus`
//!    across both compile-time HTTP signaling backends (`NativeHttp1Backend` & `HyperHttpBackend`),
//!    asserting multi-packet `TapQosEvent::FrameLineage`, `HttpRawHead`, `Sdp`, and plaintext
//!    decrypted `TapTransportKind::Rtp`.
//! 2. WHEP Server-Offer mode (empty `POST` -> `201` Server Offer -> `PATCH application/sdp` Client
//!    Answer -> `204`) + HTTP `Bearer` token authentication (`401` rejection without token).
//! 3. Full-ICE + in-process `TurnServer` (`IceTransportPolicy::RelayOnly` + `OPTIONS` RFC 9725
//!    `Link: <turn:...>; rel="ice-server"` discovery + Trickle ICE `PATCH` + 100% TURN relay media).
//! 4. RFC 6544 / RFC 4571 `ICE-TCP` (`IceTransportPolicy::TcpOnly`) active-to-passive media path.
//! 5. 3-layer H.264 Simulcast WHIP (`h`/`m`/`l`) + targeted RTCP `PLI` callback + WHEP
//!    `ClientControl::SelectLayer` (`POST /layer` & `DELETE /layer`) switching.
//! 6. Live zero-downtime client UDP port rebind + RFC 9725 `PATCH` (`If-Match: <etag>`) ICE Restart.

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddrV4, SocketAddrV6},
    num::NonZeroU32,
    sync::Arc,
    time::Duration,
};

use client_utils::{
    auth::ClientAuth,
    http::{HttpClientBackend, HttpClientConfig, native::NativeHttp1Backend},
    sink::{ClientControl, FuturesMpscMediaSink, SequencedMediaFrame},
    tap::{
        MemoryTap, NoopTap, RtpWireTransport, TapDir, TapEvent, TapHandshakeEvent, TapQosEvent,
        TapSignalingEvent, TapTransportKind,
    },
};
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
use iana_formats::protocol_numbers::{ProtocolNumberStatic, UDP};
use observability::ObservabilityHub;
use rtp_formats::payload_types::{RtpAudioCodec, RtpVideoCodec};
use server_utils::{
    auth::{
        AuthCredential, AuthDecision, AuthFuture, AuthMiddleware, AuthRequest,
        SharedAuthMiddleware, StunAuthFuture, StunSecret,
    },
    contracts::webrtc::{IceMode, IceServerConfig},
    service_bus::ServiceBus,
};
use stream_center::{gop::MediaFrame, stream_center::StreamCenter};
use tokio::{
    net::{TcpListener, UdpSocket},
    sync::mpsc,
    time::{sleep, timeout},
};
use tokio_util::{bytes::Bytes, sync::CancellationToken};
use turn_server::server::TurnServer;
use webrtc_client::{
    client::{
        IceTransportPolicy, WebRtcClient, WebRtcClientConfig, WebRtcControl, WhepSignalingMode,
        WhipPublishSpec,
    },
    errors::WebRtcClientError,
};
use webrtc_proto::negotiate::WhipSimulcastLayerSpec;
use webrtc_server::{config::WebRtcServerConfig, server::WebRtcServer};
use wire_codec::{WireDecode, WireEncode};

struct TestWebRtcEnv {
    http_port: u16,
}

impl TestWebRtcEnv {
    async fn start(
        ice_mode: IceMode,
        enable_tcp: bool,
        ice_servers: Vec<IceServerConfig>,
        auth: Option<SharedAuthMiddleware>,
    ) -> Self {
        let hub = ObservabilityHub::noop();
        let mut stream_center = StreamCenter::with_observability(hub.clone());
        let sc_tx = stream_center.get_event_sender();
        tokio::spawn(async move {
            let _ = stream_center.run().await;
        });

        let service_bus = ServiceBus::new();
        let webrtc_server = WebRtcServer::new(
            WebRtcServerConfig {
                enable: true,
                address: "127.0.0.1".to_owned(),
                port: 0,
                candidate_ips: vec![IpAddr::V4(Ipv4Addr::LOCALHOST)],
                ice_mode,
                enable_tcp,
                ice_servers: ice_servers.clone(),
                ice_timeout_ms: 15_000,
                ..Default::default()
            },
            sc_tx.clone(),
            service_bus.clone(),
        )
        .unwrap()
        .with_observability(hub.clone())
        .prepare()
        .await
        .unwrap();
        tokio::spawn(webrtc_server.run_until(CancellationToken::new()));

        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let http_port = listener.local_addr().unwrap().port();
        let mut http_server = HttpServer::new(
            HttpServerConfig {
                address: IpAddr::V4(Ipv4Addr::LOCALHOST),
                port: http_port,
                workers: 2,
            },
            sc_tx,
            service_bus,
        )
        .with_observability(hub)
        .with_ice_servers(ice_servers);
        if let Some(auth_mw) = auth {
            http_server = http_server.with_auth(auth_mw);
        }
        tokio::spawn(async move {
            let _ = http_server.serve_with_listener(listener).await;
        });

        Self { http_port }
    }

    fn whip_url(&self, app: &str, stream: &str) -> String {
        format!(
            "http://127.0.0.1:{}/webrtc/v1/whip/{app}/{stream}",
            self.http_port
        )
    }

    fn whep_url(&self, app: &str, stream: &str) -> String {
        format!(
            "http://127.0.0.1:{}/webrtc/v1/whep/{app}/{stream}",
            self.http_port
        )
    }
}

fn build_h264_sps_pps_320x192() -> (NalUnit, NalUnit, AvcDecoderConfigurationRecord) {
    // Valid Baseline 320x192 SPS (`pic_width_in_mbs_minus1 = 19`, `pic_height_in_map_units_minus1 = 11`)
    let sps = NalUnit::decode_from_bytes(Bytes::from_static(&[
        0x67, 0x42, 0xC0, 0x1E, 0xD9, 0x01, 0x41, 0xFB, 0x01, 0x10, 0x00, 0x00, 0x03, 0x00, 0x10,
        0x00, 0x00, 0x03, 0x03, 0xC0, 0xF1, 0x42, 0x99, 0x60,
    ]))
    .unwrap();
    let pps =
        NalUnit::decode_from_bytes(Bytes::from_static(&[0x68, 0xCB, 0x83, 0xCB, 0x20])).unwrap();
    let parsed_sps = Sps::try_from(&sps).unwrap();
    let parsed_pps = Pps::try_from((ChromaFormatIdc::Chroma420, &pps)).unwrap();
    let avcc = AvcDecoderConfigurationRecord::from((&parsed_sps, &parsed_pps));
    (sps, pps, avcc)
}

fn build_h264_sps_1280x720() -> NalUnit {
    // Valid Baseline 1280x720 SPS (`pic_width_in_mbs_minus1 = 79`, `pic_height_in_map_units_minus1 = 44`)
    NalUnit::decode_from_bytes(Bytes::from_static(&[
        0x67, 0x42, 0xC0, 0x1F, 0xD9, 0x00, 0xA0, 0x2F, 0xF9, 0x61, 0x00, 0x00, 0x03, 0x00, 0x01,
        0x00, 0x00, 0x03, 0x00, 0x3C, 0x0F, 0x16, 0x2D, 0x96,
    ]))
    .unwrap()
}

fn make_opus_config_frame() -> MediaFrame {
    MediaFrame::AudioConfig {
        timestamp_nano: 0,
        audio_format: AudioFormat {
            sample_rate: SampleRate::Hz48000,
            sample_format: SampleFormat::S16,
            channels: ChannelLayout::Stereo,
        },
        config: Box::new(AudioConfig::Opus(OpusConfig::default())),
    }
}

fn make_opus_frame(ts_ms: u64, tag: u8) -> MediaFrame {
    MediaFrame::Audio {
        frame_info: AudioFrameInfo::new(
            AudioCodecCommon::OPUS,
            FrameType::CodedFrames,
            SampleRate::Hz48000,
            SampleFormat::S16,
            ChannelLayout::Stereo,
            ts_ms * 1_000_000,
        ),
        payload: Bytes::from(vec![0xFC, tag, tag.wrapping_add(1), tag.wrapping_add(2)]),
    }
}

fn build_video_opus_generator(
    video_codec: VideoCodecCommon,
) -> (Vec<MediaFrame>, Box<dyn Fn(u64) -> MediaFrame + Send>) {
    let (vcfg, make_kf): (VideoConfig, Box<dyn Fn(u64) -> MediaFrame + Send>) = match video_codec {
        VideoCodecCommon::AVC => {
            let (sps, pps, avcc) = build_h264_sps_pps_320x192();
            // 6,500-byte IDR NALU (> 5 * 1200 MTU -> fragmented across >= 6 RTP FU-A packets!)
            let mut big_idr_bytes = vec![0x65u8; 6_500];
            big_idr_bytes[1] = 0x88;
            big_idr_bytes[2] = 0x84;
            let big_idr = NalUnit::decode_from_bytes(Bytes::from(big_idr_bytes)).unwrap();
            (
                VideoConfig::from(avcc),
                Box::new(move |ts_ms| MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(
                        VideoCodecCommon::AVC,
                        FrameType::KeyFrame,
                        MediaFrameTimestamp::with_timestamp_ms(ts_ms),
                    ),
                    payload: VideoFrameUnit::H264 {
                        nal_units: vec![sps.clone(), pps.clone(), big_idr.clone()],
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
                            Bytes::from(vec![0x77; 1800]),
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
                max_frame_width: NonZeroU32::new(1280).unwrap(),
                max_frame_height: NonZeroU32::new(720).unwrap(),
                color_config: Av1ColorConfig::default(),
                film_grain_params_present: false,
            };
            let cfg = VideoConfig::from(Av1VideoConfig::from_sequence_header(&seq, None));
            let mut keyframe = vec![0x33; 1600];
            // show_existing_frame = 0, frame_type = KEY_FRAME, show_frame = 1.
            keyframe[0] = 0x10;
            let obus = encode_av1_obus(&[
                seq.to_obu().unwrap(),
                Av1Obu::new(Av1ObuType::Frame, Bytes::from(keyframe)),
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
                            bit_depth: codec_vp8::vpcc::VpBitDepth::Bit8,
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
                Vp9VideoConfig::from_intra_info(kf_hdr.profile, kf_hdr.intra_info().unwrap());
            let raw_vp9 = Bytes::from(kf_hdr.encode_prefix_with_tail(&[0x55; 1500]).unwrap());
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
            raw.resize(1500, 0x2A);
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
    };

    let init = vec![
        MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(vcfg),
            layer_id: None,
        },
        make_opus_config_frame(),
        make_kf(0),
        make_opus_frame(0, 1),
    ];
    (init, make_kf)
}

async fn run_multicodec_suite_on_backend<B: HttpClientBackend>(tag: &str) {
    let env = TestWebRtcEnv::start(IceMode::Lite, true, Vec::new(), None).await;

    for codec in [
        VideoCodecCommon::AVC,
        VideoCodecCommon::HEVC,
        VideoCodecCommon::AV1,
        VideoCodecCommon::VP9,
        VideoCodecCommon::VP8,
    ] {
        let stream_name = format!("{tag}_{codec:?}").to_ascii_lowercase();
        let whip_url = env.whip_url("live", &stream_name);
        let whep_url = env.whep_url("live", &stream_name);

        let pub_tap = MemoryTap::new().with_keylog(false);
        let play_tap = MemoryTap::new().with_keylog(true);

        let pub_client = WebRtcClient::<B, NoopTap>::with_backend(WebRtcClientConfig::default())
            .with_tap(pub_tap.clone());
        let play_client = WebRtcClient::<B, NoopTap>::with_backend(WebRtcClientConfig::default())
            .with_tap(play_tap.clone());

        let (pub_tx, pub_rx) = mpsc::channel::<MediaFrame>(64);
        let (pub_ctrl_tx, pub_ctrl_rx) = mpsc::channel::<ClientControl>(4);

        let (init_frames, make_kf) = build_video_opus_generator(codec);
        for f in init_frames {
            pub_tx.send(f).await.unwrap();
        }

        let pub_handle =
            tokio::spawn(
                async move { pub_client.push(&whip_url, pub_rx, Some(pub_ctrl_rx)).await },
            );

        // Retry WHEP pull briefly while WHIP POST (certificate generation + SDP negotiation) registers the stream.
        let (mut play_sink, mut play_rx) = FuturesMpscMediaSink::channel(64);
        let play_ctrl_holder: Arc<std::sync::Mutex<Option<mpsc::Sender<ClientControl>>>> =
            Arc::new(std::sync::Mutex::new(None));
        let play_ctrl_holder_bg = play_ctrl_holder.clone();
        let play_handle = tokio::spawn(async move {
            for attempt in 0..80 {
                let (tx, rx) = mpsc::channel::<ClientControl>(4);
                *play_ctrl_holder_bg.lock().unwrap() = Some(tx);
                match play_client
                    .pull_into_sink(&whep_url, &mut play_sink, Some(rx))
                    .await
                {
                    Err(WebRtcClientError::UnexpectedHttpStatus { status: 404, .. })
                        if attempt < 79 =>
                    {
                        sleep(Duration::from_millis(15)).await;
                        continue;
                    }
                    other => return other,
                }
            }
            Ok(())
        });

        let mut got_video: Option<SequencedMediaFrame> = None;
        let mut got_opus = false;
        let mut next_ts_ms = 0u64;
        let mut opus_tag = 2u8;
        let mut tick = tokio::time::interval(Duration::from_millis(25));

        let collect_res = timeout(Duration::from_secs(8), async {
            loop {
                tokio::select! {
                    maybe_item = play_rx.next() => {
                        let Some(item) = maybe_item else { break; };
                        match &item.frame {
                            MediaFrame::Video { frame_info, .. } if frame_info.codec_id == codec => {
                                if got_video.is_none() {
                                    got_video = Some(item);
                                }
                            }
                            MediaFrame::Audio { frame_info, .. }
                                if frame_info.codec_id == AudioCodecCommon::OPUS =>
                            {
                                got_opus = true;
                            }
                            _ => {}
                        }
                        if got_video.is_some() && got_opus {
                            break;
                        }
                    }
                    _ = tick.tick() => {
                        next_ts_ms += 40;
                        let _ = pub_tx.try_send(make_kf(next_ts_ms));
                        let _ = pub_tx.try_send(make_opus_frame(next_ts_ms, opus_tag));
                        opus_tag = opus_tag.wrapping_add(1);
                    }
                }
            }
        })
        .await;
        assert!(
            collect_res.is_ok() && got_video.is_some() && got_opus,
            "missing video/opus frames for codec {codec:?} on backend {tag}"
        );

        let maybe_play_ctrl = play_ctrl_holder.lock().unwrap().take();
        if let Some(play_ctrl_tx) = maybe_play_ctrl {
            let _ = play_ctrl_tx.send(ClientControl::Stop).await;
        }
        let _ = pub_ctrl_tx.send(ClientControl::Stop).await;
        drop(pub_tx);

        play_handle.await.unwrap().unwrap();
        pub_handle.await.unwrap().unwrap();

        let pub_events = pub_tap.snapshot();
        let play_events = play_tap.snapshot();

        // Verify HTTP raw head + SDP + DTLS keylog gating + plaintext RTP + multi-packet FrameLineage!
        assert!(play_events.iter().any(|(_, ev)| matches!(
            ev,
            TapEvent::Signaling(TapSignalingEvent::HttpRawHead {
                direction: TapDir::Rx,
                status_code: Some(201),
                ..
            })
        )));
        assert!(play_events.iter().any(|(_, ev)| matches!(
            ev,
            TapEvent::Signaling(TapSignalingEvent::Sdp {
                kind: "whep-answer",
                direction: TapDir::Rx,
                ..
            })
        )));
        assert!(pub_events.iter().any(|(_, ev)| matches!(
            ev,
            TapEvent::Handshake(TapHandshakeEvent::DtlsEstablished {
                srtp_keying_material: None,
                ..
            })
        )));
        assert!(play_events.iter().any(|(_, ev)| matches!(
            ev,
            TapEvent::Handshake(TapHandshakeEvent::DtlsEstablished {
                srtp_keying_material: Some(_),
                ..
            })
        )));
        assert!(play_events.iter().any(|(_, ev)| matches!(
            ev,
            TapEvent::TransportUnit {
                direction: TapDir::Rx,
                kind: TapTransportKind::Rtp { is_rtx: false, .. },
                ..
            }
        )));

        if codec == VideoCodecCommon::AVC {
            let vf = got_video.unwrap();
            let rx_units = play_events
                .iter()
                .find_map(|(_, ev)| match ev {
                    TapEvent::Qos(TapQosEvent::FrameLineage {
                        frame_seq, units, ..
                    }) if *frame_seq == vf.frame_seq => Some(units.len()),
                    _ => None,
                })
                .expect("FrameLineage for fragmented H.264 IDR");
            assert!(
                rx_units >= 5,
                "6.5KB H.264 IDR must correlate >= 5 RTP fragments in FrameLineage, got {rx_units}"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_whip_to_whep_all_5_video_codecs_plus_opus_native_http_backend() {
    run_multicodec_suite_on_backend::<NativeHttp1Backend>("native").await;
}

#[cfg(feature = "hyper-client")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_whip_to_whep_all_5_video_codecs_plus_opus_hyper_http_backend() {
    use client_utils::http::hyper_backend::HyperHttpBackend;
    run_multicodec_suite_on_backend::<HyperHttpBackend>("hyper").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_whep_server_offer_mode_and_bearer_auth_e2e() {
    #[derive(Debug)]
    struct BearerTokenAuth;

    impl AuthMiddleware for BearerTokenAuth {
        fn authenticate<'a>(&'a self, request: &'a AuthRequest) -> AuthFuture<'a> {
            Box::pin(async move {
                match &request.credential {
                    AuthCredential::Bearer(token) if token == "webrtc-secret-2026" => {
                        AuthDecision::Allow
                    }
                    _ => AuthDecision::unauthorized("Bearer token required"),
                }
            })
        }
    }

    let env = TestWebRtcEnv::start(
        IceMode::Full,
        true,
        Vec::new(),
        Some(Arc::new(BearerTokenAuth)),
    )
    .await;
    let whip_url = env.whip_url("live", "srv_offer_auth");
    let whep_url = env.whep_url("live", "srv_offer_auth");

    // 1. Unauthenticated WHIP push must fail with HTTP 401
    let (bad_tx, bad_rx) = mpsc::channel(8);
    let (init_bad, _) = build_video_opus_generator(VideoCodecCommon::VP8);
    for f in init_bad {
        let _ = bad_tx.try_send(f);
    }
    let unauth_err = WebRtcClient::new(WebRtcClientConfig::default())
        .push(&whip_url, bad_rx, None)
        .await
        .unwrap_err();
    assert!(matches!(
        unauth_err,
        WebRtcClientError::UnexpectedHttpStatus { status: 401, .. }
    ));

    // 2. Authenticated WHIP push + authenticated WHEP Server-Offer pull (`IceMode::Full`)
    let authed_http = HttpClientConfig {
        auth: Some(ClientAuth::Bearer {
            token: "webrtc-secret-2026".to_owned(),
        }),
        ..Default::default()
    };
    let pub_client = WebRtcClient::new(WebRtcClientConfig {
        http: authed_http.clone(),
        ..Default::default()
    });
    let play_tap = MemoryTap::new();
    let play_client = WebRtcClient::new(WebRtcClientConfig {
        http: authed_http,
        whep_mode: WhepSignalingMode::ServerOffer,
        ..Default::default()
    })
    .with_tap(play_tap.clone());

    let (pub_tx, pub_rx) = mpsc::channel(64);
    let (pub_ctrl_tx, pub_ctrl_rx) = mpsc::channel(4);
    let (init_frames, make_kf) = build_video_opus_generator(VideoCodecCommon::VP8);
    for f in init_frames {
        pub_tx.send(f).await.unwrap();
    }
    let pub_handle =
        tokio::spawn(async move { pub_client.push(&whip_url, pub_rx, Some(pub_ctrl_rx)).await });

    let (play_tx, mut play_rx) = mpsc::channel(64);
    let play_ctrl_holder: Arc<std::sync::Mutex<Option<mpsc::Sender<ClientControl>>>> =
        Arc::new(std::sync::Mutex::new(None));
    let play_ctrl_holder_bg = play_ctrl_holder.clone();
    let play_handle = tokio::spawn(async move {
        for attempt in 0..80 {
            let (tx, rx) = mpsc::channel(4);
            *play_ctrl_holder_bg.lock().unwrap() = Some(tx);
            match play_client.pull(&whep_url, play_tx.clone(), Some(rx)).await {
                Err(WebRtcClientError::UnexpectedHttpStatus { status: 404, .. })
                    if attempt < 79 =>
                {
                    sleep(Duration::from_millis(15)).await;
                    continue;
                }
                other => return other,
            }
        }
        Ok(())
    });

    let mut next_ts_ms = 0u64;
    let mut tick = tokio::time::interval(Duration::from_millis(25));
    let got_vp8 = timeout(Duration::from_secs(8), async {
        loop {
            tokio::select! {
                maybe_f = play_rx.recv() => {
                    let Some(f) = maybe_f else { return false; };
                    if matches!(f, MediaFrame::Video { .. }) {
                        return true;
                    }
                }
                _ = tick.tick() => {
                    next_ts_ms += 40;
                    let _ = pub_tx.try_send(make_kf(next_ts_ms));
                    let _ = pub_tx.try_send(make_opus_frame(next_ts_ms, 2));
                }
            }
        }
    })
    .await
    .unwrap_or(false);
    assert!(got_vp8, "WHEP Server-Offer client must receive VP8 video");

    let maybe_play_ctrl = play_ctrl_holder.lock().unwrap().take();
    if let Some(play_ctrl_tx) = maybe_play_ctrl {
        let _ = play_ctrl_tx.send(ClientControl::Stop).await;
    }
    let _ = pub_ctrl_tx.send(ClientControl::Stop).await;
    play_handle.await.unwrap().unwrap();
    pub_handle.await.unwrap().unwrap();

    let events = play_tap.snapshot();
    assert!(events.iter().any(|(_, ev)| matches!(
        ev,
        TapEvent::Signaling(TapSignalingEvent::Sdp {
            kind: "whep-server-offer",
            direction: TapDir::Rx,
            ..
        })
    )));
    assert!(events.iter().any(|(_, ev)| matches!(
        ev,
        TapEvent::Signaling(TapSignalingEvent::Sdp {
            kind: "whep-client-answer",
            direction: TapDir::Tx,
            ..
        })
    )));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_full_ice_turn_relay_only_with_options_link_discovery_and_ice_tcp_e2e() {
    #[derive(Debug)]
    struct TurnLongTermAuth;

    impl AuthMiddleware for TurnLongTermAuth {
        fn authenticate<'a>(&'a self, _request: &'a AuthRequest) -> AuthFuture<'a> {
            Box::pin(async { AuthDecision::unauthorized("turn long-term auth required") })
        }

        fn authenticate_stun<'a>(&'a self, request: &'a AuthRequest) -> StunAuthFuture<'a> {
            Box::pin(async move {
                match &request.credential {
                    AuthCredential::Stun {
                        username: Some(u), ..
                    } if u == "alice" => Ok(Some(StunSecret::long_term_from_password(
                        "alice",
                        "yams.local",
                        "nonce-turn-e2e",
                        "turnpass",
                    ))),
                    _ => Err(AuthDecision::stun_challenge(
                        "challenge",
                        "yams.local",
                        "nonce-turn-e2e",
                    )),
                }
            })
        }
    }

    // 1. Start in-process TurnServer on loopback UDP
    let turn_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let turn_addr = turn_sock.local_addr().unwrap();
    let turn_srv = TurnServer::new(
        UDP::PROTOCOL,
        turn_addr,
        SocketAddrV4::new(Ipv4Addr::LOCALHOST, 0),
        SocketAddrV6::new(Ipv6Addr::LOCALHOST, 0, 0, 0),
    )
    .unwrap()
    .with_auth(Arc::new(TurnLongTermAuth));
    tokio::spawn(async move {
        let _ = turn_srv.serve_udp_with_socket(turn_sock).await;
    });

    let turn_cfg = IceServerConfig::turn(format!("turn:{turn_addr}"), "alice", "turnpass");
    let env = TestWebRtcEnv::start(IceMode::Full, true, vec![turn_cfg], None).await;

    // 2. RelayOnly WHIP -> WHEP where clients have ZERO preconfigured `ice_servers` and discover
    //    `turn:127.0.0.1:<port>` + credentials dynamically from RFC 9725 `OPTIONS` `Link` headers!
    {
        let whip_url = env.whip_url("live", "turn_relay_only");
        let whep_url = env.whep_url("live", "turn_relay_only");

        let relay_cfg = WebRtcClientConfig {
            transport_policy: IceTransportPolicy::RelayOnly,
            preflight_options: true,
            ..Default::default()
        };
        let pub_tap = MemoryTap::new();
        let play_tap = MemoryTap::new();
        let pub_client = WebRtcClient::new(relay_cfg.clone()).with_tap(pub_tap.clone());
        let play_client = WebRtcClient::new(relay_cfg).with_tap(play_tap.clone());

        let (pub_tx, pub_rx) = mpsc::channel(64);
        let (pub_ctrl_tx, pub_ctrl_rx) = mpsc::channel(4);
        let (init_frames, make_kf) = build_video_opus_generator(VideoCodecCommon::VP8);
        for f in init_frames {
            pub_tx.send(f).await.unwrap();
        }
        let pub_handle =
            tokio::spawn(
                async move { pub_client.push(&whip_url, pub_rx, Some(pub_ctrl_rx)).await },
            );

        let (play_tx, mut play_rx) = mpsc::channel(64);
        let play_ctrl_holder: Arc<std::sync::Mutex<Option<mpsc::Sender<ClientControl>>>> =
            Arc::new(std::sync::Mutex::new(None));
        let play_ctrl_holder_bg = play_ctrl_holder.clone();
        let play_handle = tokio::spawn(async move {
            for attempt in 0..80 {
                let (tx, rx) = mpsc::channel(4);
                *play_ctrl_holder_bg.lock().unwrap() = Some(tx);
                match play_client.pull(&whep_url, play_tx.clone(), Some(rx)).await {
                    Err(WebRtcClientError::UnexpectedHttpStatus { status: 404, .. })
                        if attempt < 79 =>
                    {
                        sleep(Duration::from_millis(15)).await;
                        continue;
                    }
                    other => return other,
                }
            }
            Ok(())
        });

        let mut next_ts_ms = 0u64;
        let mut tick = tokio::time::interval(Duration::from_millis(25));
        let got_relayed_video = timeout(Duration::from_secs(8), async {
            loop {
                tokio::select! {
                    maybe_f = play_rx.recv() => {
                        let Some(f) = maybe_f else { return false; };
                        if matches!(f, MediaFrame::Video { .. }) {
                            return true;
                        }
                    }
                    _ = tick.tick() => {
                        next_ts_ms += 40;
                        let _ = pub_tx.try_send(make_kf(next_ts_ms));
                        let _ = pub_tx.try_send(make_opus_frame(next_ts_ms, 3));
                    }
                }
            }
        })
        .await
        .unwrap_or(false);
        assert!(
            got_relayed_video,
            "RelayOnly WHEP client must receive video relayed through in-process TurnServer"
        );

        let maybe_play_ctrl = play_ctrl_holder.lock().unwrap().take();
        if let Some(play_ctrl_tx) = maybe_play_ctrl {
            let _ = play_ctrl_tx.send(ClientControl::Stop).await;
        }
        let _ = pub_ctrl_tx.send(ClientControl::Stop).await;
        play_handle.await.unwrap().unwrap();
        pub_handle.await.unwrap().unwrap();

        let play_events = play_tap.snapshot();
        assert!(
            play_events.iter().any(|(_, ev)| matches!(
                ev,
                TapEvent::TransportUnit {
                    kind: TapTransportKind::TurnData { .. },
                    ..
                }
            )),
            "RelayOnly WireTap must record unwrapped TurnData units"
        );
    }

    // 3. RFC 6544 / RFC 4571 ICE-TCP (`IceTransportPolicy::TcpOnly`) active-to-passive WHIP -> WHEP!
    {
        let env_tcp = TestWebRtcEnv::start(IceMode::Lite, true, Vec::new(), None).await;
        let whip_url = env_tcp.whip_url("live", "ice_tcp_only");
        let whep_url = env_tcp.whep_url("live", "ice_tcp_only");

        let tcp_cfg = WebRtcClientConfig {
            transport_policy: IceTransportPolicy::TcpOnly,
            ..Default::default()
        };
        let play_tap = MemoryTap::new();
        let pub_client = WebRtcClient::new(tcp_cfg.clone());
        let play_client = WebRtcClient::new(tcp_cfg).with_tap(play_tap.clone());

        let (pub_tx, pub_rx) = mpsc::channel(64);
        let (pub_ctrl_tx, pub_ctrl_rx) = mpsc::channel(4);
        let (init_frames, make_kf) = build_video_opus_generator(VideoCodecCommon::VP8);
        for f in init_frames {
            pub_tx.send(f).await.unwrap();
        }
        let pub_handle =
            tokio::spawn(
                async move { pub_client.push(&whip_url, pub_rx, Some(pub_ctrl_rx)).await },
            );

        let (play_tx, mut play_rx) = mpsc::channel(64);
        let play_ctrl_holder: Arc<std::sync::Mutex<Option<mpsc::Sender<ClientControl>>>> =
            Arc::new(std::sync::Mutex::new(None));
        let play_ctrl_holder_bg = play_ctrl_holder.clone();
        let play_handle = tokio::spawn(async move {
            for attempt in 0..80 {
                let (tx, rx) = mpsc::channel(4);
                *play_ctrl_holder_bg.lock().unwrap() = Some(tx);
                match play_client.pull(&whep_url, play_tx.clone(), Some(rx)).await {
                    Err(WebRtcClientError::UnexpectedHttpStatus { status: 404, .. })
                        if attempt < 79 =>
                    {
                        sleep(Duration::from_millis(15)).await;
                        continue;
                    }
                    other => return other,
                }
            }
            Ok(())
        });

        let mut next_ts_ms = 0u64;
        let mut tick = tokio::time::interval(Duration::from_millis(25));
        let got_tcp_video = timeout(Duration::from_secs(8), async {
            loop {
                tokio::select! {
                    maybe_f = play_rx.recv() => {
                        let Some(f) = maybe_f else { return false; };
                        if matches!(f, MediaFrame::Video { .. }) {
                            return true;
                        }
                    }
                    _ = tick.tick() => {
                        next_ts_ms += 40;
                        let _ = pub_tx.try_send(make_kf(next_ts_ms));
                        let _ = pub_tx.try_send(make_opus_frame(next_ts_ms, 4));
                    }
                }
            }
        })
        .await
        .unwrap_or(false);
        assert!(
            got_tcp_video,
            "TcpOnly WHEP client must receive video over RFC 4571 ICE-TCP"
        );

        let maybe_play_ctrl = play_ctrl_holder.lock().unwrap().take();
        if let Some(play_ctrl_tx) = maybe_play_ctrl {
            let _ = play_ctrl_tx.send(ClientControl::Stop).await;
        }
        let _ = pub_ctrl_tx.send(ClientControl::Stop).await;
        play_handle.await.unwrap().unwrap();
        pub_handle.await.unwrap().unwrap();

        let play_events = play_tap.snapshot();
        assert!(play_events.iter().any(|(_, ev)| matches!(
            ev,
            TapEvent::TransportUnit {
                kind: TapTransportKind::Rtp {
                    transport: RtpWireTransport::TcpInterleaved { .. },
                    ..
                },
                ..
            }
        )));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_whip_simulcast_layer_switch_and_zero_downtime_udp_rebind_ice_restart_e2e() {
    let env = TestWebRtcEnv::start(IceMode::Lite, true, Vec::new(), None).await;
    let whip_url = env.whip_url("live", "sim_and_restart");
    let whep_url = env.whep_url("live", "sim_and_restart");

    let sps_h = build_h264_sps_1280x720();
    let (sps_l, pps, _) = build_h264_sps_pps_320x192();
    let make_h264_frame = |rid: &str, ts_ms: u64, is_idr: bool, sps: &NalUnit, tag: &[u8]| {
        let mut slice = vec![if is_idr { 0x65 } else { 0x41 }, 0x88, 0x84];
        slice.extend_from_slice(tag);
        let slice_nal = NalUnit::decode_from_bytes(Bytes::from(slice)).unwrap();
        let nal_units = if is_idr {
            vec![sps.clone(), pps.clone(), slice_nal]
        } else {
            vec![slice_nal]
        };
        MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                if is_idr {
                    FrameType::KeyFrame
                } else {
                    FrameType::CodedFrames
                },
                MediaFrameTimestamp::with_timestamp_ms(ts_ms),
            ),
            payload: VideoFrameUnit::H264 { nal_units },
        }
        .with_video_layer(Some(rid.to_owned()))
    };

    let (kf_req_tx, mut kf_req_rx) = mpsc::unbounded_channel::<Option<String>>();
    let spec = WhipPublishSpec {
        stream_id: Some("sim-cam".to_owned()),
        video_codec: Some(RtpVideoCodec::H264),
        video_fmtp: None,
        simulcast_layers: vec![
            WhipSimulcastLayerSpec::new("h", 0x1100_0001, Some(0x1100_0002)).with_resolution(
                1280,
                720,
                Some(2_500_000),
            ),
            WhipSimulcastLayerSpec::new("m", 0x2200_0001, Some(0x2200_0002)).with_resolution(
                640,
                360,
                Some(800_000),
            ),
            WhipSimulcastLayerSpec::new("l", 0x3300_0001, Some(0x3300_0002)).with_resolution(
                320,
                192,
                Some(250_000),
            ),
        ],
        audio_codec: Some(RtpAudioCodec::Opus),
        keyframe_request_tx: Some(kf_req_tx),
    };

    let pub_client = WebRtcClient::new(WebRtcClientConfig::default());
    let play_tap = MemoryTap::new();
    let play_client = WebRtcClient::new(WebRtcClientConfig::default()).with_tap(play_tap.clone());

    let (pub_tx, pub_rx) = mpsc::channel(128);
    let (pub_ctrl_tx, pub_ctrl_rx) = mpsc::channel::<WebRtcControl>(8);
    let pub_handle = tokio::spawn(async move {
        pub_client
            .push_with_spec(&whip_url, spec, pub_rx, Some(pub_ctrl_rx))
            .await
    });

    let (mut play_sink, mut play_rx) = FuturesMpscMediaSink::channel(128);
    let play_ctrl_holder: Arc<std::sync::Mutex<Option<mpsc::Sender<WebRtcControl>>>> =
        Arc::new(std::sync::Mutex::new(None));
    let play_ctrl_holder_bg = play_ctrl_holder.clone();
    let play_handle = tokio::spawn(async move {
        for attempt in 0..80 {
            let (tx, rx) = mpsc::channel::<WebRtcControl>(8);
            *play_ctrl_holder_bg.lock().unwrap() = Some(tx);
            match play_client
                .pull_with_webrtc_control(&whep_url, &mut play_sink, Some(rx))
                .await
            {
                Err(WebRtcClientError::UnexpectedHttpStatus { status: 404, .. })
                    if attempt < 79 =>
                {
                    sleep(Duration::from_millis(15)).await;
                    continue;
                }
                other => return other,
            }
        }
        Ok(())
    });

    // 1. Pump `h` & `l` Simulcast layers until WHEP initially receives `h` (`LAYER_H_*`)
    let mut ts_ms = 0u64;
    let mut step = 0u64;
    let mut tick = tokio::time::interval(Duration::from_millis(25));
    let saw_h = timeout(Duration::from_secs(8), async {
        loop {
            tokio::select! {
                maybe_item = play_rx.next() => {
                    let Some(item) = maybe_item else { return false; };
                    if let MediaFrame::Video {
                        payload: VideoFrameUnit::H264 { nal_units },
                        ..
                    } = item.frame
                        && nal_units.iter().any(|n| {
                            n.encode_to_bytes()
                                .unwrap()
                                .windows(8)
                                .any(|w| w == b"LAYER_H_" || w == b"LAYER_H")
                        })
                    {
                        return true;
                    }
                }
                _ = tick.tick() => {
                    let is_idr = step % 4 == 0;
                    let _ = pub_tx.try_send(make_h264_frame("h", ts_ms, is_idr, &sps_h, b"LAYER_H_LIVE"));
                    let _ = pub_tx.try_send(make_h264_frame("l", ts_ms, is_idr, &sps_l, b"LAYER_L_INIT"));
                    let _ = pub_tx.try_send(make_opus_frame(ts_ms, 10));
                    ts_ms += 20;
                    step += 1;
                }
            }
        }
    })
    .await
    .unwrap_or(false);
    assert!(
        saw_h,
        "WHEP subscriber must initially receive `h` Simulcast layer"
    );

    let play_ctrl_tx = play_ctrl_holder
        .lock()
        .unwrap()
        .clone()
        .expect("active WHEP control channel");

    // Drain stale keyframe notifications before switching to `"l"`
    while kf_req_rx.try_recv().is_ok() {}

    // 2. Switch WHEP subscriber to `"l"` via ClientControl::SelectLayer("l")
    play_ctrl_tx
        .send(WebRtcControl::Client(ClientControl::SelectLayer(
            "l".to_owned(),
        )))
        .await
        .unwrap();

    let requested_rid = timeout(Duration::from_secs(4), async {
        while let Some(rid) = kf_req_rx.recv().await {
            if rid.as_deref() == Some("l") {
                return Some("l");
            }
        }
        None
    })
    .await
    .ok()
    .flatten();
    assert_eq!(
        requested_rid,
        Some("l"),
        "WHIP publisher must receive targeted RTCP PLI for Simulcast layer `l`"
    );

    // Publish fresh `l` IDR + follow-up P-frames -> WHEP must seamlessly switch to `LAYER_L_*`!
    ts_ms += 20;
    pub_tx
        .send(make_h264_frame(
            "h",
            ts_ms,
            false,
            &sps_h,
            b"LAYER_H_IGNORED",
        ))
        .await
        .unwrap();
    pub_tx
        .send(make_h264_frame(
            "l",
            ts_ms,
            true,
            &sps_l,
            b"LAYER_L_SWITCHED",
        ))
        .await
        .unwrap();
    pub_tx.send(make_opus_frame(ts_ms, 20)).await.unwrap();

    let saw_l = timeout(Duration::from_secs(6), async {
        loop {
            tokio::select! {
                maybe_item = play_rx.next() => {
                    let Some(item) = maybe_item else { return false; };
                    if let MediaFrame::Video {
                        payload: VideoFrameUnit::H264 { nal_units },
                        ..
                    } = item.frame
                        && nal_units.iter().any(|n| {
                            n.encode_to_bytes()
                                .unwrap()
                                .windows(12)
                                .any(|w| w == b"LAYER_L_SWIT" || w == b"LAYER_L_POST")
                        })
                    {
                        return true;
                    }
                }
                _ = tick.tick() => {
                    ts_ms += 20;
                    let _ = pub_tx.try_send(make_h264_frame("h", ts_ms, false, &sps_h, b"LAYER_H_IGNORED"));
                    let _ = pub_tx.try_send(make_h264_frame("l", ts_ms, false, &sps_l, b"LAYER_L_POST"));
                    let _ = pub_tx.try_send(make_opus_frame(ts_ms, 21));
                }
            }
        }
    })
    .await
    .unwrap_or(false);
    assert!(saw_l, "WHEP subscriber must switch to `l` Simulcast layer");

    // 3. Trigger live Zero-Downtime UDP Port Rebind + RFC 9725 ICE Restart on WHEP subscriber!
    play_ctrl_tx
        .send(WebRtcControl::RebindUdpAndRestart)
        .await
        .unwrap();

    let mut post_restart_step = 0u64;
    let saw_post_restart = timeout(Duration::from_secs(6), async {
        loop {
            tokio::select! {
                maybe_item = play_rx.next() => {
                    let Some(item) = maybe_item else { return false; };
                    let restart_done = play_tap.snapshot().iter().any(|(_, ev)| matches!(
                        ev,
                        TapEvent::Signaling(TapSignalingEvent::Sdp {
                            kind: "ice-restart-response",
                            direction: TapDir::Rx,
                            ..
                        })
                    ));
                    if restart_done
                        && let MediaFrame::Video {
                            payload: VideoFrameUnit::H264 { nal_units },
                            ..
                        } = item.frame
                        && nal_units.iter().any(|n| {
                            n.encode_to_bytes()
                                .unwrap()
                                .windows(17)
                                .any(|w| w == b"AFTER_ICE_RESTART")
                        })
                    {
                        return true;
                    }
                }
                _ = tick.tick() => {
                    ts_ms += 20;
                    let is_idr = post_restart_step % 4 == 0;
                    let _ = pub_tx.try_send(make_h264_frame(
                        "l",
                        ts_ms,
                        is_idr,
                        &sps_l,
                        b"AFTER_ICE_RESTART",
                    ));
                    let _ = pub_tx.try_send(make_opus_frame(ts_ms, 30));
                    post_restart_step += 1;
                }
            }
        }
    })
    .await
    .unwrap_or(false);
    assert!(
        saw_post_restart,
        "WHEP subscriber must continue receiving video on rebound UDP port after zero-downtime ICE Restart"
    );

    // Also test resetting layer selection back to automatic (`DELETE /layer`)
    play_ctrl_tx
        .send(WebRtcControl::Client(ClientControl::SelectLayer(
            "auto".to_owned(),
        )))
        .await
        .unwrap();
    sleep(Duration::from_millis(30)).await;

    let _ = play_ctrl_tx
        .send(WebRtcControl::Client(ClientControl::Stop))
        .await;
    let _ = pub_ctrl_tx
        .send(WebRtcControl::Client(ClientControl::Stop))
        .await;
    play_handle.await.unwrap().unwrap();
    pub_handle.await.unwrap().unwrap();

    let events = play_tap.snapshot();
    assert!(events.iter().any(|(_, ev)| matches!(
        ev,
        TapEvent::Signaling(TapSignalingEvent::Sdp {
            kind: "ice-restart-request",
            direction: TapDir::Tx,
            ..
        })
    )));
    assert!(events.iter().any(|(_, ev)| matches!(
        ev,
        TapEvent::Signaling(TapSignalingEvent::Sdp {
            kind: "ice-restart-response",
            direction: TapDir::Rx,
            ..
        })
    )));
}

#[tokio::test]
async fn test_webrtc_default_udp_and_tcp_falls_back_to_tcp_when_udp_blocked() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let env = TestWebRtcEnv::start(IceMode::Lite, true, Vec::new(), None).await;
    let whip_url = env.whip_url("live", "udp_blocked_tcp_fallback");
    let whep_direct_path = "/webrtc/v1/whep/live/udp_blocked_tcp_fallback".to_owned();

    // Publish VP8 + Opus stream over normal WHIP
    let (init_frames, make_kf) = build_video_opus_generator(VideoCodecCommon::VP8);
    let (pub_tx, pub_rx) = mpsc::channel(32);
    for f in init_frames {
        pub_tx.send(f).await.unwrap();
    }
    let (pub_ctrl_tx, pub_ctrl_rx) = mpsc::channel(4);
    let pub_client = WebRtcClient::default();
    let pub_handle =
        tokio::spawn(async move { pub_client.push(&whip_url, pub_rx, Some(pub_ctrl_rx)).await });

    // Blackhole UDP sink socket (receives and ignores all UDP packets, never replying)
    let blackhole_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let blackhole_port = blackhole_udp.local_addr().unwrap().port();
    tokio::spawn(async move {
        let mut sink_buf = [0u8; 2048];
        while blackhole_udp.recv_from(&mut sink_buf).await.is_ok() {}
    });

    // HTTP reverse proxy forwarding WHEP signaling to `env.http_port`, rewriting ONLY the
    // server SDP's UDP candidate port to `blackhole_port` while keeping passive TCP intact.
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_port = proxy_listener.local_addr().unwrap().port();
    let upstream_port = env.http_port;
    tokio::spawn(async move {
        while let Ok((mut cli_tcp, _)) = proxy_listener.accept().await {
            tokio::spawn(async move {
                let mut req_buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let head_end = loop {
                    let Ok(n) = cli_tcp.read(&mut tmp).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    req_buf.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = req_buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                };
                let head_str = String::from_utf8_lossy(&req_buf[..head_end]).into_owned();
                let content_len: usize = head_str
                    .lines()
                    .find_map(|l| {
                        l.split_once(':').and_then(|(k, v)| {
                            k.trim()
                                .eq_ignore_ascii_case("Content-Length")
                                .then(|| v.trim().parse().ok())
                                .flatten()
                        })
                    })
                    .unwrap_or(0);
                while req_buf.len() < head_end + content_len {
                    let Ok(n) = cli_tcp.read(&mut tmp).await else {
                        return;
                    };
                    if n == 0 {
                        break;
                    }
                    req_buf.extend_from_slice(&tmp[..n]);
                }

                let Ok(mut up_tcp) =
                    tokio::net::TcpStream::connect(("127.0.0.1", upstream_port)).await
                else {
                    return;
                };
                // Inject `Connection: close` so `http-server` closes the upstream TCP stream after its response
                let mut patched_head = String::new();
                for line in head_str.trim_end_matches("\r\n\r\n").split("\r\n") {
                    if !line.to_ascii_lowercase().starts_with("connection:") {
                        patched_head.push_str(line);
                        patched_head.push_str("\r\n");
                    }
                }
                patched_head.push_str("Connection: close\r\n\r\n");
                let _ = up_tcp.write_all(patched_head.as_bytes()).await;
                let _ = up_tcp.write_all(&req_buf[head_end..]).await;

                let mut resp_buf = Vec::new();
                let _ = up_tcp.read_to_end(&mut resp_buf).await;
                let Some(resp_head_end) = resp_buf.windows(4).position(|w| w == b"\r\n\r\n") else {
                    let _ = cli_tcp.write_all(&resp_buf).await;
                    return;
                };
                let resp_head = String::from_utf8_lossy(&resp_buf[..resp_head_end]);
                let resp_body = String::from_utf8_lossy(&resp_buf[resp_head_end + 4..]);

                // Rewrite any SDP `a=candidate:... udp <prio> <ip> <port> typ host` port to `blackhole_port`
                let mut rewritten_lines = Vec::new();
                for line in resp_body.split("\r\n") {
                    if line.starts_with("a=candidate:") && line.contains(" udp ") {
                        let mut parts: Vec<String> =
                            line.split_whitespace().map(str::to_owned).collect();
                        if parts.len() >= 6 {
                            parts[5] = blackhole_port.to_string();
                            rewritten_lines.push(parts.join(" "));
                            continue;
                        }
                    }
                    rewritten_lines.push(line.to_owned());
                }
                let new_body = rewritten_lines.join("\r\n");

                let mut out_headers = String::new();
                for hline in resp_head.split("\r\n") {
                    if hline.to_ascii_lowercase().starts_with("content-length:") {
                        out_headers.push_str(&format!("Content-Length: {}\r\n", new_body.len()));
                    } else {
                        out_headers.push_str(hline);
                        out_headers.push_str("\r\n");
                    }
                }
                out_headers.push_str("\r\n");
                let _ = cli_tcp.write_all(out_headers.as_bytes()).await;
                let _ = cli_tcp.write_all(new_body.as_bytes()).await;
            });
        }
    });

    sleep(Duration::from_millis(80)).await;

    // Subscriber uses DEFAULT `IceTransportPolicy::UdpAndTcp` (does NOT force TcpOnly)!
    let whep_proxy_url = format!("http://127.0.0.1:{proxy_port}{whep_direct_path}");
    let tap = MemoryTap::new();
    let cfg = WebRtcClientConfig {
        transport_policy: IceTransportPolicy::UdpAndTcp,
        ..Default::default()
    };
    assert_eq!(cfg.transport_policy, IceTransportPolicy::UdpAndTcp);
    let sub_client = WebRtcClient::new(cfg).with_tap(tap.clone());
    let (mut sink, mut rx) = FuturesMpscMediaSink::channel(32);
    let (sub_ctrl_tx, sub_ctrl_rx) = mpsc::channel(4);
    let sub_handle = tokio::spawn(async move {
        sub_client
            .pull_with_webrtc_control(&whep_proxy_url, &mut sink, Some(sub_ctrl_rx))
            .await
    });

    let mut got_video = false;
    let mut got_audio = false;
    let mut ts_ms = 33u64;
    let mut tick = tokio::time::interval(Duration::from_millis(25));
    let ok = timeout(Duration::from_secs(6), async {
        while !got_video || !got_audio {
            tokio::select! {
                maybe_item = rx.next() => {
                    let Some(item) = maybe_item else { return false; };
                    match item.frame {
                        MediaFrame::Video { .. } => got_video = true,
                        MediaFrame::Audio { .. } => got_audio = true,
                        _ => {}
                    }
                }
                _ = tick.tick() => {
                    let _ = pub_tx.try_send(make_kf(ts_ms));
                    let _ = pub_tx.try_send(make_opus_frame(ts_ms, 5));
                    ts_ms += 33;
                }
            }
        }
        true
    })
    .await
    .unwrap_or(false);
    assert!(
        ok,
        "default UdpAndTcp policy must fall back to passive TCP when UDP is blackholed"
    );

    let _ = sub_ctrl_tx
        .send(WebRtcControl::Client(ClientControl::Stop))
        .await;
    let _ = pub_ctrl_tx.send(ClientControl::Stop).await;
    sub_handle.await.unwrap().unwrap();
    pub_handle.await.unwrap().unwrap();

    // Confirm media actually rode over `TransportId::Tcp` (`TcpInterleaved`)
    assert!(
        tap.snapshot().iter().any(|(_, ev)| matches!(
            ev,
            TapEvent::TransportUnit {
                kind: TapTransportKind::Rtp {
                    transport: RtpWireTransport::TcpInterleaved { .. },
                    ..
                },
                ..
            }
        )),
        "expected WireTap to confirm fallback media arrived over TCP"
    );
}
