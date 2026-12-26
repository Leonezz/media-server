//! End-to-end verification for Issue #394 WebRTC extensions:
//! 1. High-loss / high-RTT FEC recovery (`RED`, `ULPFEC`, `FlexFEC-03`) + NACK holdoff & live loopback
//! 2. DTLS 1.3 + SCTP/DCEP DataChannel + BUNDLE non-starvation + late-joiner GOP isolation
//! 3. RFC 9605 SFrame E2E encryption passthrough + MoQ MSF catalog metadata
//! 4. `WS-FLV` / `WS-fMP4` live pull, pre-101 auth rejection, permit release, and WebRTC WS signaling

use std::{
    sync::Arc,
    time::{Duration, Instant},
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use client_utils::{
    auth::ClientAuth,
    sink::{ClientControl, frame_channel},
    tap::{MemoryTap, TapEvent, TapHandshakeEvent, TapTransportKind, WireTap},
};
use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
use codec_common::{
    FrameType,
    audio::{
        AudioCodecCommon, AudioConfig, AudioFrameInfo, ChannelLayout, SampleFormat, SampleRate,
    },
};
use futures::StreamExt;
use httpflv_client::client::{HttpFlvClient, HttpFlvClientConfig};
use httpfmp4_client::client::{HttpFmp4Client, HttpFmp4ClientConfig};
use media_core::MediaFrame;
use moq_formats::{
    codec_id::WebCodecsCodec,
    msf::{MsfCatalog, MsfPackaging, MsfSFrameConfig, MsfTrack, MsfTrackRole},
};
use observability::ObservabilityHub;
use rtp_formats::{
    header::{PayloadType, RtpHeaderBuilder},
    packet::RtpTrivialPacket,
};
use rtp_session::{
    fec::{AudioRedSender, FecReceiver, VideoFecMode, VideoFecSender},
    loss_detector::LossDetector,
};
use server_utils::auth::{
    AccessPolicy, AdmissionService, Approval, AuthCredential, AuthError, AuthFuture, AuthRequest,
    Authenticator, Decision, Identity, PolicyInput,
};
use sframe_formats::{SFrameCipherSuite, SFrameError, SFrameKeyContext};
use stream_center::{events::PublishRequest, stream_source::PublishProtocol};
use stream_types::StreamIdentifier;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpStream,
    sync::{mpsc, oneshot},
    time,
};
use tokio_util::bytes::Bytes;
use url::Url;
use webrtc_client::client::{WebRtcClient, WebRtcClientConfig, WebRtcControl};
use webrtc_proto::sctp::{DataChannelMessage, DataChannelPayload};
use ws_formats::{WsAssemblerConfig, WsFrame, WsMessage, WsMessageAssembler, WsOpcode};

#[allow(dead_code)]
#[path = "whip_whep_e2e/http.rs"]
mod http;
#[path = "common/live.rs"]
mod live;
#[path = "whip_whep_e2e/services.rs"]
mod services;

struct ReadyTap {
    events: MemoryTap,
    ready: Option<oneshot::Sender<()>>,
}

impl WireTap for ReadyTap {
    const ENABLED: bool = true;

    fn on_event(&mut self, now: Instant, event: TapEvent) {
        if matches!(
            event,
            TapEvent::Handshake(TapHandshakeEvent::DtlsEstablished { .. })
        ) && let Some(ready) = self.ready.take()
        {
            let _ = ready.send(());
        }
        self.events.on_event(now, event);
    }
}

fn make_opus_frame(ts_ms: u64, payload: &[u8]) -> MediaFrame {
    let mut packet = vec![0xfc];
    packet.extend_from_slice(payload);
    MediaFrame::Audio {
        frame_info: AudioFrameInfo::new(
            AudioCodecCommon::OPUS,
            FrameType::CodedFrames,
            SampleRate::Hz48000,
            SampleFormat::S16,
            ChannelLayout::Stereo,
            ts_ms * 1_000_000,
        ),
        payload: packet.into(),
    }
}

fn make_h264_idr(ts_ms: u64) -> MediaFrame {
    let (_, mut frame) = live::video_frames(None);
    frame.set_decode_timestamp_ms(ts_ms);
    frame.set_presentation_timestamp_ms(ts_ms);
    frame
}

#[tokio::test]
async fn fec_high_loss_high_rtt_recovery_and_nack_holdoff_plus_live_loopback() {
    // 1. Deterministic Sans-I/O 15% loss + 120ms RTT simulation for FlexFEC-03, ULPFEC, and audio/red.
    let base = Instant::now();
    let holdoff = Duration::from_millis(20);
    let rtt = Duration::from_millis(120);

    // Video FlexFEC-03: 15% deterministic drop (drop seq % 7 == 2 inside 3-pkt groups).
    let mut v_tx = VideoFecSender::new(
        VideoFecMode::FlexFec {
            payload_type: PayloadType::try_from(118).unwrap(),
            fec_ssrc: 0x9999_0001,
            next_seq: 1,
        },
        3,
    );
    let mut v_rx = FecReceiver::new(Some(0x1111_0001));
    let mut loss = LossDetector::new(64).with_nack_holdoff(holdoff);
    let mut dropped_seqs = Vec::new();
    let mut seq = 100u16;
    for group in 0..10u32 {
        let ts = 90_000 + group * 3_000;
        let group_start = seq;
        let mut repair = None;
        let mut group_pkts = Vec::new();
        for i in 0..3u16 {
            let hdr = RtpHeaderBuilder::new(PayloadType::try_from(96).unwrap())
                .ssrc(0x1111_0001)
                .sequence_number(seq)
                .timestamp(ts)
                .marker(i == 2)
                .build();
            let pkt = RtpTrivialPacket::new(hdr, Bytes::from(format!("video-{seq}")));
            if let Some(f) = v_tx.on_media_packet(&pkt, || unreachable!()).unwrap() {
                repair = Some(f);
            }
            group_pkts.push(pkt);
            seq = seq.wrapping_add(1);
        }
        let t_group = base + Duration::from_millis(u64::from(group) * 40);
        // Drop exactly one packet per group (~33% in group, or alternate for ~16.7% overall).
        let drop_this_group = group % 2 == 0;
        for (i, pkt) in group_pkts.into_iter().enumerate() {
            if drop_this_group && i == 1 {
                dropped_seqs.push(group_start + 1);
                continue;
            }
            loss.on_packet_received_at(pkt.header.sequence_number, t_group);
            for rec in v_rx.on_media_packet(&pkt) {
                loss.on_fec_repaired(rec.header.sequence_number);
            }
        }
        // Before repair arrives, within holdoff window (10ms < 20ms) and well under 120ms RTT: no NACK emitted.
        if drop_this_group {
            assert!(
                loss.poll_nacks(t_group + Duration::from_millis(10), rtt)
                    .is_empty()
            );
        }
        if let Some(fec) = repair {
            for rec in v_rx.on_flexfec_packet(&fec).unwrap() {
                loss.on_fec_repaired(rec.header.sequence_number);
            }
        }
        assert!(
            loss.poll_nacks(t_group + Duration::from_millis(25), rtt)
                .is_empty()
        );
    }
    assert_eq!(dropped_seqs.len(), 5);
    assert_eq!(v_rx.stats().fec_repaired_pkts, 5);
    assert_eq!(loss.nacks_suppressed(), 5);

    // Audio RFC 2198 RED recovery across dropped packet.
    let mut a_tx = AudioRedSender::new(PayloadType::try_from(63).unwrap(), 1200, 1);
    let mut a_rx = FecReceiver::new(Some(0x2222_0001));
    let mut audio_loss = LossDetector::new(64).with_nack_holdoff(holdoff);
    for i in 0..20u16 {
        let hdr = RtpHeaderBuilder::new(PayloadType::try_from(111).unwrap())
            .ssrc(0x2222_0001)
            .sequence_number(500 + i)
            .timestamp(48_000 + u32::from(i) * 960)
            .build();
        let pkt = RtpTrivialPacket::new(hdr, Bytes::from(format!("opus-{i}")));
        let wrapped = a_tx.wrap(&pkt).unwrap();
        let arrival = base + Duration::from_millis(u64::from(i) * 20);
        // Drop every 6th packet (~16.7% loss).
        if i % 6 == 2 {
            continue;
        }
        let (prim, rec) = a_rx.on_red_packet(&wrapped, None).unwrap();
        if let Some(p) = prim {
            audio_loss.on_packet_received_at(p.header.sequence_number, arrival);
        }
        for r in rec {
            audio_loss.on_fec_repaired(r.header.sequence_number);
        }
        assert!(
            audio_loss
                .poll_nacks(arrival + Duration::from_millis(5), rtt)
                .is_empty()
        );
    }
    assert!(a_rx.stats().fec_repaired_pkts >= 3);
    assert!(audio_loss.nacks_suppressed() >= 3);

    // 2. Live WHIP -> Server -> WHEP loopback with FlexFEC/RED enabled.
    let svc = services::start().await;
    let whip_url = format!("http://127.0.0.1:{}/webrtc/v1/whip/live/fec_e2e", svc.port);
    let whep_url = format!("http://127.0.0.1:{}/webrtc/v1/whep/live/fec_e2e", svc.port);

    let (pub_tx, pub_rx) = mpsc::channel(32);
    let (vcfg_frame, idr_frame) = live::video_frames(None);
    pub_tx.send(vcfg_frame).await.unwrap();
    pub_tx.send(idr_frame).await.unwrap();
    pub_tx
        .send(make_opus_frame(0, b"FEC_AUDIO_SEED"))
        .await
        .unwrap();

    let (pub_ready_tx, pub_ready_rx) = oneshot::channel();
    let (pub_ctrl_tx, pub_ctrl_rx) = mpsc::channel(4);
    let pub_task = tokio::spawn(async move {
        WebRtcClient::new(WebRtcClientConfig {
            enable_video_fec: true,
            enable_audio_red: true,
            ..Default::default()
        })
        .with_tap(ReadyTap {
            events: MemoryTap::new(),
            ready: Some(pub_ready_tx),
        })
        .push(&whip_url, pub_rx, Some(pub_ctrl_rx))
        .await
    });
    time::timeout(Duration::from_secs(5), pub_ready_rx)
        .await
        .expect("WHIP FEC DTLS timeout")
        .unwrap();

    let (mut sink, mut whep_frames) = frame_channel(64);
    let (sub_ready_tx, sub_ready_rx) = oneshot::channel();
    let (sub_ctrl_tx, sub_ctrl_rx) = mpsc::channel(4);
    let sub_task = tokio::spawn(async move {
        WebRtcClient::new(WebRtcClientConfig {
            enable_video_fec: true,
            enable_audio_red: true,
            ..Default::default()
        })
        .with_tap(ReadyTap {
            events: MemoryTap::new(),
            ready: Some(sub_ready_tx),
        })
        .pull_into_sink(&whep_url, &mut sink, Some(sub_ctrl_rx))
        .await
    });
    time::timeout(Duration::from_secs(5), sub_ready_rx)
        .await
        .expect("WHEP FEC DTLS timeout")
        .unwrap();

    let mut saw_audio = false;
    let mut saw_video = false;
    let mut ts = 20u64;
    let mut tick = time::interval(Duration::from_millis(20));
    time::timeout(Duration::from_secs(5), async {
        while !(saw_audio && saw_video) {
            tokio::select! {
                item = whep_frames.next() => {
                    match item.expect("WHEP ended").frame {
                        MediaFrame::Audio { payload, .. } if payload.strip_prefix(&[0xfc]) == Some(b"FEC_LIVE_OK") => {
                            saw_audio = true;
                        }
                        MediaFrame::Video { .. } => {
                            saw_video = true;
                        }
                        _ => {}
                    }
                }
                _ = tick.tick() => {
                    let _ = pub_tx.try_send(make_h264_idr(ts));
                    let _ = pub_tx.try_send(make_opus_frame(ts, b"FEC_LIVE_OK"));
                    ts += 20;
                }
            }
        }
    })
    .await
    .expect("FEC live loopback timed out");

    let _ = sub_ctrl_tx.send(ClientControl::Stop).await;
    let _ = pub_ctrl_tx.send(ClientControl::Stop).await;
    time::timeout(Duration::from_secs(5), sub_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    time::timeout(Duration::from_secs(5), pub_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    svc.tasks.shutdown().await;
}

#[tokio::test]
async fn dtls13_datachannel_bundle_non_starvation_and_late_joiner_gop_isolation() {
    let hub = ObservabilityHub::with_defaults();
    let _telemetry = observability::TelemetryRuntime::start(&hub);
    let svc = services::start_with(hub, services::config(), |http| http).await;
    let whip_url = format!("http://127.0.0.1:{}/webrtc/v1/whip/live/dc_e2e", svc.port);
    let whep_url = format!("http://127.0.0.1:{}/webrtc/v1/whep/live/dc_e2e", svc.port);

    let (pub_tx, pub_rx) = mpsc::channel(64);
    let (vcfg_frame, idr_frame) = live::video_frames(None);
    pub_tx.send(vcfg_frame).await.unwrap();
    pub_tx.send(idr_frame).await.unwrap();

    let (pub_ready_tx, pub_ready_rx) = oneshot::channel();
    let (pub_ctrl_tx, pub_ctrl_rx) = mpsc::channel(16);
    let pub_task = tokio::spawn(async move {
        let spec = webrtc_client::client::WhipPublishSpec {
            video_codec: Some(rtp_formats::payload_types::RtpVideoCodec::H264),
            ..Default::default()
        };
        WebRtcClient::new(WebRtcClientConfig {
            enable_datachannel: true,
            want_audio: false,
            ..Default::default()
        })
        .with_tap(ReadyTap {
            events: MemoryTap::new(),
            ready: Some(pub_ready_tx),
        })
        .push_with_spec(&whip_url, spec, pub_rx, Some(pub_ctrl_rx))
        .await
    });
    time::timeout(Duration::from_secs(5), pub_ready_rx)
        .await
        .expect("WHIP DC DTLS timeout")
        .unwrap();

    // First WHEP subscriber joins and receives video + early DataChannel messages.
    let (dc1_tx, mut dc1_rx) = mpsc::channel::<DataChannelMessage>(32);
    let (mut sink1, mut frames1) = frame_channel(64);
    let (sub1_ready_tx, sub1_ready_rx) = oneshot::channel();
    let (sub1_ctrl_tx, sub1_ctrl_rx) = mpsc::channel(4);
    let whep_url1 = whep_url.clone();
    let sub1_task = tokio::spawn(async move {
        WebRtcClient::new(WebRtcClientConfig {
            enable_datachannel: true,
            want_audio: false,
            data_message_tx: Some(dc1_tx),
            ..Default::default()
        })
        .with_tap(ReadyTap {
            events: MemoryTap::new(),
            ready: Some(sub1_ready_tx),
        })
        .pull_into_sink(&whep_url1, &mut sink1, Some(sub1_ctrl_rx))
        .await
    });
    time::timeout(Duration::from_secs(5), sub1_ready_rx)
        .await
        .expect("WHEP1 DC DTLS timeout")
        .unwrap();

    // Wait briefly for SCTP/DCEP handshake on both sides.
    time::sleep(Duration::from_millis(120)).await;

    pub_ctrl_tx
        .send(WebRtcControl::SendDataChannel {
            label: "meta".into(),
            protocol: "json".into(),
            payload: DataChannelPayload::Text(r#"{"seq":1,"msg":"early"}"#.into()),
        })
        .await
        .unwrap();
    pub_ctrl_tx
        .send(WebRtcControl::SendDataChannel {
            label: "meta".into(),
            protocol: "bin".into(),
            payload: DataChannelPayload::Binary(Bytes::from_static(b"BIN_EARLY")),
        })
        .await
        .unwrap();

    let mut sub1_video = false;
    let mut sub1_early_text = false;
    let mut sub1_early_bin = false;
    let mut ts = 20u64;
    let mut tick = time::interval(Duration::from_millis(20));
    time::timeout(Duration::from_secs(5), async {
        while !(sub1_video && sub1_early_text && sub1_early_bin) {
            tokio::select! {
                f = frames1.next() => {
                    if matches!(f.expect("WHEP1 ended").frame, MediaFrame::Video { .. }) {
                        sub1_video = true;
                    }
                }
                d = dc1_rx.recv() => {
                    if let Some(msg) = d {
                        match msg.payload {
                            DataChannelPayload::Text(t) if t == r#"{"seq":1,"msg":"early"}"# => {
                                sub1_early_text = true;
                            }
                            DataChannelPayload::Binary(b) if b.as_ref() == b"BIN_EARLY" => {
                                sub1_early_bin = true;
                            }
                            _ => {}
                        }
                    }
                }
                _ = tick.tick() => {
                    let _ = pub_tx.try_send(make_h264_idr(ts));
                    ts += 20;
                }
            }
        }
    })
    .await
    .expect("WHEP1 did not receive video + early DataChannel messages");

    // Late-joining WHEP subscriber #2 must get cached GOP video immediately and ZERO stale DC messages.
    let (dc2_tx, mut dc2_rx) = mpsc::channel::<DataChannelMessage>(32);
    let (mut sink2, mut frames2) = frame_channel(64);
    let (sub2_ready_tx, sub2_ready_rx) = oneshot::channel();
    let (sub2_ctrl_tx, sub2_ctrl_rx) = mpsc::channel(4);
    let sub2_task = tokio::spawn(async move {
        WebRtcClient::new(WebRtcClientConfig {
            enable_datachannel: true,
            want_audio: false,
            data_message_tx: Some(dc2_tx),
            ..Default::default()
        })
        .with_tap(ReadyTap {
            events: MemoryTap::new(),
            ready: Some(sub2_ready_tx),
        })
        .pull_into_sink(&whep_url, &mut sink2, Some(sub2_ctrl_rx))
        .await
    });
    time::timeout(Duration::from_secs(5), sub2_ready_rx)
        .await
        .expect("WHEP2 DC DTLS timeout")
        .unwrap();
    time::sleep(Duration::from_millis(120)).await;

    pub_ctrl_tx
        .send(WebRtcControl::SendDataChannel {
            label: "meta".into(),
            protocol: "json".into(),
            payload: DataChannelPayload::Text(r#"{"seq":2,"msg":"late"}"#.into()),
        })
        .await
        .unwrap();

    let mut sub2_video = false;
    let mut sub2_late_text = false;
    time::timeout(Duration::from_secs(5), async {
        while !(sub2_video && sub2_late_text) {
            tokio::select! {
                f = frames2.next() => {
                    if matches!(f.expect("WHEP2 ended").frame, MediaFrame::Video { .. }) {
                        sub2_video = true;
                    }
                }
                d = dc2_rx.recv() => {
                    if let Some(msg) = d {
                        match msg.payload {
                            DataChannelPayload::Text(t) if t == r#"{"seq":1,"msg":"early"}"# => {
                                panic!("late joiner received stale early text DC message!");
                            }
                            DataChannelPayload::Binary(b) if b.as_ref() == b"BIN_EARLY" => {
                                panic!("late joiner received stale early binary DC message!");
                            }
                            DataChannelPayload::Text(t) if t == r#"{"seq":2,"msg":"late"}"# => {
                                sub2_late_text = true;
                            }
                            _ => {}
                        }
                    }
                }
                _ = tick.tick() => {
                    let _ = pub_tx.try_send(make_h264_idr(ts));
                    ts += 20;
                }
            }
        }
    })
    .await
    .expect("WHEP2 did not receive video + late DataChannel message");

    // Verify DTLS 1.3 metric was emitted in ObservabilityHub / Prometheus export.
    let (code, _, prom) = http::send_http_request(svc.port, "GET", "/metrics", None, "").await;
    assert_eq!(code, 200);
    assert!(
        prom.contains("yams_webrtc_dtls_established_total") && prom.contains("DTLS 1.3"),
        "expected DTLS 1.3 metric in Prometheus output:\n{prom}"
    );

    let _ = sub2_ctrl_tx.send(ClientControl::Stop).await;
    let _ = sub1_ctrl_tx.send(ClientControl::Stop).await;
    let _ = pub_ctrl_tx
        .send(WebRtcControl::Client(ClientControl::Stop))
        .await;
    time::timeout(Duration::from_secs(5), sub2_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    time::timeout(Duration::from_secs(5), sub1_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    time::timeout(Duration::from_secs(5), pub_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    svc.tasks.shutdown().await;
}

#[tokio::test]
async fn sframe_rfc9605_e2e_passthrough_and_moq_msf_catalog() {
    let catalog = MsfCatalog {
        version: 1,
        generated_at: Some(1_700_000_000),
        is_complete: Some(true),
        tracks: vec![MsfTrack {
            namespace: Some(vec!["live".into(), "cam".into()]),
            name: "video".into(),
            packaging: MsfPackaging::Loc,
            role: Some(MsfTrackRole::Video),
            is_live: true,
            stream_mapping: None,
            codec: Some("avc1.42c01e".parse::<WebCodecsCodec>().unwrap()),
            width: Some(1280),
            height: Some(720),
            framerate: Some(30.0),
            bitrate: Some(2_000_000),
            timescale: Some(90_000),
            samplerate: None,
            channel_config: None,
            init_data: None,
            sframe: Some(MsfSFrameConfig {
                cipher_suite: 0x0001,
                key_id: 42,
            }),
            render_group: None,
            alt_group: None,
            depends: Vec::new(),
        }],
    };
    catalog.tracks[0].sframe.unwrap().validate().unwrap();
    let json = serde_json::to_string(&catalog).unwrap();
    let decoded: MsfCatalog = serde_json::from_str(&json).unwrap();
    assert_eq!(
        decoded.tracks[0].sframe,
        Some(MsfSFrameConfig {
            cipher_suite: 0x0001,
            key_id: 42
        })
    );

    // Server hub relays opaque ciphertext without ever holding the SFrame key.
    let key = [0xA5u8; 32];
    let mut tx_ctx =
        SFrameKeyContext::from_base_key(SFrameCipherSuite::Aes128GcmSha256_128, 42, &key).unwrap();
    let mut rx_ctx =
        SFrameKeyContext::from_base_key(SFrameCipherSuite::Aes128GcmSha256_128, 42, &key).unwrap();

    let plaintext = b"SECRET_H264_NAL_PAYLOAD_RFC9605";
    let sealed = tx_ctx.protect(plaintext, b"video-track-aad").unwrap();
    assert_ne!(sealed.as_ref(), plaintext);

    let svc = services::start().await;
    let handle = svc.center.clone();
    let stream_id = StreamIdentifier::new("live".into(), "sframe".into()).unwrap();
    let publication = handle
        .publish(PublishRequest::new(PublishProtocol::MoQ, stream_id.clone()))
        .await
        .unwrap();
    let mut subscription = handle
        .subscribe(stream_center::events::SubscribeRequest::current(
            stream_center::stream_source::PlayProtocol::MoQ,
            stream_id,
            Default::default(),
        ))
        .await
        .unwrap();

    let frame = MediaFrame::Audio {
        frame_info: AudioFrameInfo::new(
            AudioCodecCommon::OPUS,
            FrameType::CodedFrames,
            SampleRate::Hz48000,
            SampleFormat::S16,
            ChannelLayout::Stereo,
            0,
        ),
        payload: sealed.clone(),
    };
    publication.send(frame).await.unwrap();

    let relayed = time::timeout(Duration::from_secs(2), subscription.recv())
        .await
        .expect("timed out receiving opaque SFrame payload")
        .expect("subscription ended");
    let Some(MediaFrame::Audio { payload, .. }) = relayed else {
        panic!("unexpected frame variant");
    };
    assert_eq!(payload, sealed);

    // Decrypt bit-exact on receiver.
    let opened = rx_ctx.unprotect(&payload, b"video-track-aad").unwrap();
    assert_eq!(opened.as_ref(), plaintext);

    // Replay must be rejected.
    assert!(matches!(
        rx_ctx.unprotect(&payload, b"video-track-aad"),
        Err(SFrameError::ReplayRejected)
    ));

    // Tampered ciphertext must fail authentication.
    let sealed2 = tx_ctx.protect(plaintext, b"video-track-aad").unwrap();
    let mut tampered = sealed2.to_vec();
    let last = tampered.len() - 1;
    tampered[last] ^= 0x55;
    assert!(matches!(
        rx_ctx.unprotect(&tampered, b"video-track-aad"),
        Err(SFrameError::AuthenticationFailed)
    ));

    subscription.close().await.ok();
    publication.close().await.ok();
    drop(handle);
    svc.tasks.shutdown().await;
}

#[derive(Debug)]
struct StaticBearerAuth;

impl Authenticator for StaticBearerAuth {
    fn authenticate<'a>(&'a self, req: &'a AuthRequest<'_>) -> AuthFuture<'a> {
        Box::pin(async move {
            match req.credential {
                AuthCredential::Bearer(t) if t == "valid-token" => {
                    Ok(Identity::authenticated("test", "user"))
                }
                _ => Err(AuthError::unauthorized("Bearer")),
            }
        })
    }
}

impl AccessPolicy for StaticBearerAuth {
    fn evaluate(&self, _req: PolicyInput<'_>) -> Result<Decision, AuthError> {
        Ok(Decision::Allow(Approval::default()))
    }
}

async fn ws_connect_raw(port: u16, path: &str, bearer: Option<&str>) -> (u16, TcpStream, Vec<u8>) {
    let mut sock = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let key = BASE64.encode([7u8; 16]);
    let mut req = format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n"
    );
    if let Some(tok) = bearer {
        req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
    }
    req.push_str("\r\n");
    sock.write_all(req.as_bytes()).await.unwrap();

    let mut buf = Vec::with_capacity(1024);
    let mut tmp = [0u8; 1024];
    let end = loop {
        let n = time::timeout(Duration::from_secs(2), sock.read(&mut tmp))
            .await
            .expect("WS handshake timeout")
            .unwrap();
        assert!(n > 0, "EOF before HTTP response headers");
        buf.extend_from_slice(&tmp[..n]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
    };
    let head = std::str::from_utf8(&buf[..end]).unwrap();
    let status: u16 = head
        .lines()
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let rest = buf[end..].to_vec();
    (status, sock, rest)
}

#[tokio::test]
async fn ws_flv_ws_fmp4_auth_permit_release_and_webrtc_ws_signaling() {
    let hub = ObservabilityHub::with_defaults();
    let auth = AdmissionService::new(Arc::new(StaticBearerAuth), Arc::new(StaticBearerAuth));
    let mut svc = services::start_authorized(hub, services::config(), auth.clone(), |h| h).await;
    let port = svc.port;

    // Exercise the authenticated media clients through a real TLS upgrade.
    // Keep plain WS for the independent raw server-handshake checks.
    let acceptor =
        server_utils::tls::ServerTlsConfig::new(server_utils::tls::CertificateSource::Ephemeral)
            .with_alpn(vec![b"http/1.1".to_vec()])
            .prepare()
            .await
            .unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots
        .add(
            acceptor
                .resolver()
                .current_dtls_certificate()
                .unwrap()
                .certificate
                .into(),
        )
        .unwrap();
    let tls = client_utils::tls::ClientTlsConfig::with_roots(Arc::new(roots));
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let secure_port = listener.local_addr().unwrap().port();
    let wss = http_server::server::HttpServer::try_new(listener, svc.center.clone(), None, auth)
        .unwrap()
        .with_tls(acceptor);
    svc.tasks.start(|stop| wss.run_until(stop));

    let stream_id = StreamIdentifier::new("live".into(), "cam".into()).unwrap();
    let publisher = svc
        .center
        .publish(PublishRequest::new(PublishProtocol::RTMP, stream_id))
        .await
        .unwrap();
    let audio_cfg = AudioConfig::from(AudioSpecificConfig::parse(&[0x11, 0x90]).unwrap());
    let feed_task = tokio::spawn(async move {
        live::feed(&publisher, audio_cfg).await;
    });

    // 1. Pre-101 auth rejection on WS-FLV and WS-fMP4.
    let (code_flv_unauth, _, _) = ws_connect_raw(port, "/ws/v1/flv/live/cam.flv", None).await;
    assert_eq!(code_flv_unauth, 401);
    let (code_fmp4_unauth, _, _) = ws_connect_raw(port, "/ws/v1/fmp4/live/cam.mp4", None).await;
    assert_eq!(code_fmp4_unauth, 401);

    // 2. Authenticated HttpFlvClient over wss:// + WireTap WebSocketFrame check.
    let mut flv_cfg = HttpFlvClientConfig::default();
    flv_cfg.http.tls = tls.clone();
    flv_cfg.http.auth = Some(ClientAuth::Bearer {
        token: "valid-token".into(),
    });
    let flv_tap = MemoryTap::new();
    let (mut flv_sink, mut flv_frames) = frame_channel(32);
    let (flv_ctrl_tx, mut flv_ctrl_rx) = mpsc::channel(2);
    let flv_url = Url::parse(&format!(
        "wss://127.0.0.1:{secure_port}/ws/v1/flv/live/cam.flv"
    ))
    .unwrap();
    let flv_tap_clone = flv_tap.clone();
    let flv_task = tokio::spawn(async move {
        HttpFlvClient::<client_utils::http::DefaultHttpBackend>::new(flv_cfg)
            .with_tap(flv_tap_clone)
            .pull(&flv_url, &mut flv_sink, Some(&mut flv_ctrl_rx))
            .await
    });
    let frame = time::timeout(Duration::from_secs(4), flv_frames.next())
        .await
        .expect("WS-FLV timed out")
        .expect("WS-FLV ended");
    assert!(matches!(
        frame.frame,
        MediaFrame::VideoConfig { .. } | MediaFrame::Video { .. } | MediaFrame::Metadata { .. }
    ));
    flv_ctrl_tx.send(ClientControl::Stop).await.unwrap();
    time::timeout(Duration::from_secs(4), flv_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        flv_tap.snapshot().into_iter().any(|(_, ev)| matches!(
            ev,
            TapEvent::TransportUnit {
                kind: TapTransportKind::WebSocketFrame { .. },
                ..
            }
        )),
        "expected WebSocketFrame tap event on WS-FLV"
    );

    // 3. Authenticated HttpFmp4Client over wss:// + WireTap WebSocketFrame check.
    let mut fmp4_cfg = HttpFmp4ClientConfig::default();
    fmp4_cfg.http.tls = tls;
    fmp4_cfg.http.auth = Some(ClientAuth::Bearer {
        token: "valid-token".into(),
    });
    let fmp4_tap = MemoryTap::new();
    let (mut fmp4_sink, mut fmp4_frames) = frame_channel(32);
    let (fmp4_ctrl_tx, mut fmp4_ctrl_rx) = mpsc::channel(2);
    let fmp4_url = Url::parse(&format!(
        "wss://127.0.0.1:{secure_port}/ws/v1/fmp4/live/cam.mp4"
    ))
    .unwrap();
    let fmp4_tap_clone = fmp4_tap.clone();
    let fmp4_task = tokio::spawn(async move {
        HttpFmp4Client::<client_utils::http::DefaultHttpBackend>::new(fmp4_cfg)
            .with_tap(fmp4_tap_clone)
            .pull(&fmp4_url, &mut fmp4_sink, Some(&mut fmp4_ctrl_rx))
            .await
    });
    let _f = time::timeout(Duration::from_secs(4), fmp4_frames.next())
        .await
        .expect("WS-fMP4 timed out")
        .expect("WS-fMP4 ended");
    fmp4_ctrl_tx.send(ClientControl::Stop).await.unwrap();
    time::timeout(Duration::from_secs(4), fmp4_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(
        fmp4_tap.snapshot().into_iter().any(|(_, ev)| matches!(
            ev,
            TapEvent::TransportUnit {
                kind: TapTransportKind::WebSocketFrame { .. },
                ..
            }
        )),
        "expected WebSocketFrame tap event on WS-fMP4"
    );

    // 4. WebRTC resource WS control channel: 401 pre-101, then 101 + Ping/Pong + select_layer.
    let sample_offer = "\
v=0\r\n\
o=- 4611731400430051336 2 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
a=group:BUNDLE 0\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 102\r\n\
c=IN IP4 0.0.0.0\r\n\
a=ice-ufrag:e2eUfrag\r\n\
a=ice-pwd:e2ePassword1234567890123\r\n\
a=fingerprint:sha-256 AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99\r\n\
a=setup:actpass\r\n\
a=mid:0\r\n\
a=recvonly\r\n\
a=rtcp-mux\r\n\
a=rtpmap:102 H264/90000\r\n\
a=fmtp:102 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f\r\n";
    let (code_whep, whep_head, _) = http::send_http_request_with_headers(
        port,
        "POST",
        "/webrtc/v1/whep/live/cam",
        Some("application/sdp"),
        &[("Authorization", "Bearer valid-token")],
        sample_offer,
    )
    .await;
    assert_eq!(code_whep, 201);
    let session_id = http::extract_header(&whep_head, "location")
        .unwrap()
        .rsplit('/')
        .next()
        .unwrap()
        .to_owned();
    let ws_path = format!("/webrtc/v1/resource/{session_id}/ws");
    let (code_ws_unauth, _, _) = ws_connect_raw(port, &ws_path, None).await;
    assert_eq!(code_ws_unauth, 401);

    let (code_ws_ok, mut ws_sock, rest) = ws_connect_raw(port, &ws_path, Some("valid-token")).await;
    assert_eq!(code_ws_ok, 101);
    let mut asm = WsMessageAssembler::new(WsAssemblerConfig::client_default());
    if !rest.is_empty() {
        asm.push_bytes(&rest).unwrap();
    }
    let ping = WsFrame::new(
        true,
        WsOpcode::Ping,
        Bytes::from_static(b"hi"),
        Some([1, 2, 3, 4]),
    )
    .unwrap()
    .encode_to_bytes()
    .unwrap();
    ws_sock.write_all(&ping).await.unwrap();
    let sel = WsFrame::new(
        true,
        WsOpcode::Text,
        Bytes::from_static(br#"{"type":"select_layer","encodingId":null}"#),
        Some([5, 6, 7, 8]),
    )
    .unwrap()
    .encode_to_bytes()
    .unwrap();
    ws_sock.write_all(&sel).await.unwrap();

    let mut saw_pong = false;
    let mut saw_reply = false;
    let mut buf = [0u8; 2048];
    time::timeout(Duration::from_secs(3), async {
        while !(saw_pong && saw_reply) {
            let n = ws_sock.read(&mut buf).await.unwrap();
            assert!(n > 0);
            asm.push_bytes(&buf[..n]).unwrap();
            while let Some(msg) = asm.poll_message().unwrap() {
                match msg {
                    WsMessage::Pong(p) if p.as_ref() == b"hi" => saw_pong = true,
                    WsMessage::Text(t)
                        if t.contains("\"layer\"") || t.contains("\"layer_failed\"") =>
                    {
                        saw_reply = true;
                    }
                    _ => {}
                }
            }
        }
    })
    .await
    .expect("WebRTC WS signaling did not reply to Ping + select_layer");
    drop(ws_sock);

    // Confirm raw WS media drop releases connection cleanly so a new WS-FLV pull succeeds.
    let (status_after, ws_drop, _) =
        ws_connect_raw(port, "/ws/v1/flv/live/cam.flv", Some("valid-token")).await;
    assert_eq!(status_after, 101);
    drop(ws_drop);
    let (status_reopen, ws_reopen, _) =
        ws_connect_raw(port, "/ws/v1/flv/live/cam.flv", Some("valid-token")).await;
    assert_eq!(status_reopen, 101);
    drop(ws_reopen);

    feed_task.abort();
    svc.tasks.shutdown().await;
}
