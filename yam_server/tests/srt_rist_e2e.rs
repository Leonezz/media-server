//! End-to-end SRT & RIST tests: loopback, HaiCrypt AES-128/256, auth, lossy proxy ARQ,
//! real `srt-live-transmit` (`libsrt 1.5.7`) and `ristsender`/`ristreceiver` (`librist 0.2.11`)
//! interop, and `analyzer_live` `WireInspect` verification.

#[path = "srt_rist_e2e/av2.rs"]
mod av2;
#[path = "common/h264.rs"]
mod common_h264;
#[path = "srt_rist_e2e/vvc.rs"]
mod vvc;

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    path::PathBuf,
    process::Stdio,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use analyzer_live::{CaptureOptions, LiveCaptureHandle};
use bytes::{Bytes, BytesMut};
use client_utils::sink::{ClientControl, SessionOptions, TokioMpscMediaSink};
use client_utils::tap::MemoryTap;
use codec_aac::mpeg4_configuration::audio_specific_config::AudioSpecificConfig;
use codec_common::{
    FrameType, MediaFrameTimestamp,
    audio::{
        AudioCodecCommon, AudioConfig, AudioFormat, AudioFrameInfo, ChannelLayout, SampleFormat,
        SampleRate,
    },
    video::{VideoCodecCommon, VideoFrameInfo, VideoFrameUnit},
};
use media_core::MediaFrame;
use mpegts_adapter::{MpegTsMuxConfig, MpegTsMuxer};
use mpegts_formats::{TS_PACKET_LEN, TS_SYNC_BYTE};
use observability::ObservabilityHub;
use rist_client::{RistClient, RistClientConfig, RistPushSession};
use rist_proto::{RistProfile, RistTargetUrl};
use rist_server::{PreparedRistServer, RistServerConfig, RistServerMode};
use server_utils::auth::{
    AccessPolicy, AdmissionService, Approval, AuthError, AuthFuture, AuthRequest, Authenticator,
    Decision, Identity, PolicyInput,
};
use srt_client::{SrtClient, SrtClientConfig, SrtClientError, SrtPushSession};
use srt_formats::{KmKeyLen, SrtRejectReason};
use srt_proto::{Passphrase, SrtTargetUrl};
use srt_server::{PreparedSrtServer, SrtServerConfig};
use stream_center::{
    events::SubscribeRequest,
    stream_center::StreamCenter,
    stream_source::{PlayProtocol, PublishProtocol},
};
use stream_types::{PlaybackOptions, StreamIdentifier};
use tokio::{net::UdpSocket, process::Command, sync::mpsc, time::timeout};
use tokio_util::sync::CancellationToken;

use common_h264::make_test_video_config;

const SAMPLE_FRAME_MS: u64 = 40;

fn sample_frames(count: u64) -> Vec<MediaFrame> {
    let (sps_nal, pps_nal, idr_nal, p_nal, vcfg) = make_test_video_config();
    let asc = AudioSpecificConfig::parse(&[0x11, 0x90]).unwrap();
    let afmt = AudioFormat {
        sample_rate: SampleRate::Hz48000,
        sample_format: SampleFormat::S16,
        channels: ChannelLayout::Stereo,
    };
    let mut frames = Vec::new();
    frames.push(MediaFrame::VideoConfig {
        timestamp_nano: 0,
        config: Box::new(vcfg),
        layer_id: None,
    });
    frames.push(MediaFrame::AudioConfig {
        timestamp_nano: 0,
        audio_format: afmt,
        config: Box::new(AudioConfig::AAC(Box::new(asc))),
    });
    for i in 0..count {
        let is_key = i % 5 == 0;
        let ts_ms = i * SAMPLE_FRAME_MS;
        let nals = if is_key {
            vec![sps_nal.clone(), pps_nal.clone(), idr_nal.clone()]
        } else {
            vec![p_nal.clone()]
        };
        frames.push(MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                if is_key {
                    FrameType::KeyFrame
                } else {
                    FrameType::CodedFrames
                },
                MediaFrameTimestamp::with_timestamp_ms(ts_ms),
            ),
            payload: VideoFrameUnit::H264 { nal_units: nals },
        });
        frames.push(MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::AAC,
                FrameType::CodedFrames,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                ts_ms * 1_000_000,
            ),
            payload: Bytes::from_static(&[0x21, 0x10, 0x05, 0x00]),
        });
    }
    frames
}

fn mux_sample_ts(count: u64) -> Bytes {
    mux_frames(sample_frames(count))
}

fn mux_frames(frames: Vec<MediaFrame>) -> Bytes {
    let mut muxer = MpegTsMuxer::new(MpegTsMuxConfig::default()).unwrap();
    let mut buf = BytesMut::new();
    for frame in frames {
        muxer.push_frame(&frame, &mut buf).unwrap();
    }
    buf.freeze()
}

async fn wait_for_players(
    handle: &stream_center::stream_center::StreamCenterHandle,
    stream: &str,
    players: usize,
) -> stream_center::events::StreamDescription {
    let id = StreamIdentifier::new("live".into(), stream.into()).unwrap();
    // The caller's setup timeout and transport retries precede the media deadline.
    timeout(Duration::from_secs(12), async {
        loop {
            if let Ok(description) = handle.describe(&id).await
                && description.subscriber_count >= players
            {
                return description;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{stream}: expected {players} committed playback subscriptions"))
}

#[derive(Clone, Copy, Debug)]
enum Transport {
    Srt,
    Rist(RistProfile),
}

const TRANSPORTS: [Transport; 3] = [
    Transport::Srt,
    Transport::Rist(RistProfile::Simple),
    Transport::Rist(RistProfile::Main),
];

async fn bind_egress(
    protocol: Transport,
    stream: &'static str,
    mux: Option<mpegts_adapter::MpegTsMuxPlan>,
    handle: stream_center::stream_center::StreamCenterHandle,
    hub: ObservabilityHub,
    cancel: CancellationToken,
) -> (
    String,
    impl Future<Output = ()>,
    Option<tokio_util::sync::DropGuard>,
) {
    use futures::FutureExt;

    let auth = AdmissionService::local_development();
    match protocol {
        Transport::Srt => {
            let server = PreparedSrtServer::bind(
                SrtServerConfig {
                    address: Ipv4Addr::LOCALHOST.into(),
                    port: 0,
                    latency_ms: 60,
                    egress_mux: mux.unwrap_or_default(),
                    ..Default::default()
                },
                handle,
                auth,
                Some(hub),
            )
            .await
            .unwrap();
            let url = format!(
                "srt://{}?mode=caller&streamid=#!::r=live/{stream},m=request&latency=60",
                server.local_addr()
            );
            (
                url,
                async move { server.run_until(cancel).await.unwrap() }.left_future(),
                None,
            )
        }
        Transport::Rist(profile) => {
            let server = PreparedRistServer::bind(
                RistServerConfig {
                    address: Ipv4Addr::LOCALHOST.into(),
                    port: 0,
                    mode: RistServerMode::Egress,
                    profile,
                    stream: stream.into(),
                    egress_mux: mux,
                    ..Default::default()
                },
                handle,
                auth,
                Some(hub),
            )
            .await
            .unwrap();
            let name = match profile {
                RistProfile::Simple => "simple",
                RistProfile::Main => "main",
            };
            // Keep the server-facing socket bound across a Main profile reconnect.
            let (address, proxy) = if profile == RistProfile::Main {
                let (peer, token, _) =
                    spawn_udp_proxy(server.local_addr(), false, false, false).await;
                (peer, Some(token.drop_guard()))
            } else {
                (server.local_addr(), None)
            };
            let url = format!("rist://{address}?profile={name}");
            (
                url,
                async move { server.run_until(cancel).await.unwrap() }.right_future(),
                proxy,
            )
        }
    }
}

async fn verify_same_peer_recovery(
    handle: &stream_center::stream_center::StreamCenterHandle,
    hub: &ObservabilityHub,
    stream: StreamIdentifier,
    url: &str,
) {
    // The old reader is gone. Leave its address quiet for one cooldown.
    tokio::time::sleep(Duration::from_millis(600)).await;
    let source = handle
        .publish(stream_center::events::PublishRequest::new(
            PublishProtocol::SRT,
            stream.clone(),
        ))
        .await
        .unwrap();
    let (tx, mut frames) = mpsc::channel(16);
    let (stop, mut control) = mpsc::channel(1);
    let play = async {
        RistClient::default()
            .pull(url, &mut TokioMpscMediaSink::new(tx), Some(&mut control))
            .await
            .unwrap();
    };
    let publish = async {
        wait_for_players(handle, stream.stream_name(), 1).await;
        let fixture = vvc::Fixture::vtm();
        for frame in fixture.frames() {
            source.send(frame).await.unwrap();
        }
        fixture.expect_gop(&mut frames).await;
        let sessions = hub.list_nodes(Some("rist_session"), true);
        assert_eq!(sessions.len(), 2);
        let peer = |i: usize| sessions[i].snapshot["peer_addr"].as_str().unwrap();
        assert_eq!(peer(0), peer(1));
        stop.send(ClientControl::Stop).await.unwrap();
    };
    tokio::join!(Box::pin(play), publish);
    source.close().await.unwrap();
}

#[tokio::test]
async fn srt_vvc_ts_push_and_pull_preserve_a_complete_gop() {
    srt_vvc_loopback(vvc::Fixture::vtm()).await;
}

#[tokio::test]
async fn srt_vvc_temporal_subsets_remux_to_different_pids() {
    srt_vvc_loopback(vvc::Fixture::vvenc()).await;
}

async fn srt_vvc_loopback(fixture: vvc::Fixture) {
    let mut center = StreamCenter::new();
    let handle = center.handle();
    let stop = CancellationToken::new();
    let srv = PreparedSrtServer::bind(
        SrtServerConfig {
            port: 0,
            latency_ms: 60,
            egress_mux: fixture.playback.clone(),
            ..Default::default()
        },
        handle.clone(),
        AdmissionService::local_development(),
        None,
    )
    .await
    .unwrap();
    let addr = srv.local_addr();
    let clients = async {
        let url = |mode: &str| {
            format!("srt://{addr}?mode=caller&streamid=#!::r=live/vvc,m={mode}&latency=60")
        };
        let push_tap = MemoryTap::new();
        let pull_tap = MemoryTap::new();
        let mut push = SrtPushSession::connect_with_tap(
            SrtTargetUrl::parse(&url("publish")).unwrap(),
            SrtClientConfig {
                mux: fixture.publisher.clone(),
                ..Default::default()
            },
            push_tap.clone(),
        )
        .await
        .unwrap();
        if fixture.publisher.vvc_temporal_plan().is_some() {
            let avc = sample_frames(0).remove(0);
            assert!(matches!(
                push.send_frame(&avc).await,
                Err(SrtClientError::MpegTsAdapter(
                    mpegts_adapter::MpegTsAdapterError::UnsupportedVideoCodec(
                        VideoCodecCommon::AVC
                    )
                ))
            ));
        }
        let (tx, mut rx) = mpsc::channel(64);
        let (stop_tx, mut stop_rx) = mpsc::channel(1);
        let play = async {
            SrtClient::default()
                .with_tap(pull_tap.clone())
                .pull(
                    &url("request"),
                    &mut TokioMpscMediaSink::new(tx),
                    Some(&mut stop_rx),
                )
                .await
                .unwrap()
        };
        let publish = async {
            let before = wait_for_players(&handle, "vvc", 1).await;
            for frame in fixture.frames() {
                push.send_frame(&frame).await.unwrap();
            }
            push.pump_until_acked(Duration::from_millis(500))
                .await
                .unwrap();
            fixture.expect_gop(&mut rx).await;
            fixture
                .check_publication(&handle, &before, PublishProtocol::SRT)
                .await;
            stop_tx.send(ClientControl::Stop).await.unwrap();
        };
        let (report, ()) = tokio::join!(play, publish);
        fixture.check_transport(report.stream_info.unwrap(), &push_tap, &pull_tap);
        assert_eq!(report.peer_addr, addr);
        assert_eq!(report.cc_discontinuities, 0);
        push.finish().await.unwrap();
        stop.cancel();
    };
    let (c, s, ()) = timeout(Duration::from_secs(15), async {
        tokio::join!(
            center.run_until(stop.cancelled()),
            srv.run_until(stop.clone()),
            clients
        )
    })
    .await
    .expect("SRT VVC loopback timed out");
    c.unwrap();
    s.unwrap();
}

#[tokio::test]
async fn rist_simple_and_main_vvc_ts_push_and_pull_preserve_a_complete_gop() {
    rist_vvc_loopback(vvc::Fixture::vtm()).await;
}

#[tokio::test]
async fn rist_simple_and_main_vvc_temporal_subsets_remux_to_different_pids() {
    rist_vvc_loopback(vvc::Fixture::vvenc()).await;
}

#[tokio::test]
async fn rist_vvc_first_pes_survives_split_datagrams_while_admission_holds_the_only_slot() {
    use wire_codec::WireDecode;

    let mut fixture = vvc::Fixture::vvenc();
    fixture.publisher = mpegts_adapter::MpegTsMuxPlan::try_new(
        MpegTsMuxConfig {
            base_timestamp_ticks: (1 << 33) - 2000,
            pcr_interval_ns: 24_000_000,
            ..Default::default()
        },
        None,
    )
    .unwrap();
    fixture.playback = Default::default();
    // Both datagrams carry bytes of the first IDR. Dropping its tail
    // would let an apparently identical GOP reappear one cycle later.
    let mut sender = fixture.publisher.muxer();
    let mut idr = BytesMut::new();
    for frame in fixture.frames().take(2) {
        sender.push_frame(&frame, &mut idr).unwrap();
    }
    const TS_PER_DATAGRAM: usize = 7;
    let (packets, trailing) = idr.as_chunks::<TS_PACKET_LEN>();
    assert!(trailing.is_empty());
    let (first, tail) = packets.split_at(TS_PER_DATAGRAM);
    for (part, starts_pes) in [(first, true), (tail, false)] {
        assert!(part.iter().any(|bytes| {
            let packet = mpegts_formats::TsPacket::decode_exact(bytes.as_slice()).unwrap();
            packet.pid == sender.config().video_pid
                && packet.payload_unit_start_indicator == starts_pes
                && !packet.payload.is_empty()
        }));
    }
    rist_vvc_loopback(fixture).await;
}

#[derive(Debug, Default)]
struct RistAdmissionGate {
    entered: tokio::sync::Notify,
    release: tokio::sync::Notify,
    abandoned: CancellationToken,
    lifetime: Option<Duration>,
}

impl Authenticator for RistAdmissionGate {
    fn authenticate<'a>(&'a self, _: &'a AuthRequest<'_>) -> AuthFuture<'a> {
        Box::pin(async {
            let guard = self.abandoned.clone().drop_guard();
            self.entered.notify_one();
            self.release.notified().await;
            guard.disarm();
            let mut identity = Identity::authenticated("test", "publisher");
            identity.expires_at = self.lifetime.map(|ttl| tokio::time::Instant::now() + ttl);
            Ok(identity)
        })
    }
}

async fn gated_rist_ingest(
    idle_timeout: Duration,
    lifetime: Option<Duration>,
    exercise: impl AsyncFn(
        &RistAdmissionGate,
        &mut RistPushSession,
        &stream_center::stream_center::StreamCenterHandle,
        &StreamIdentifier,
    ),
) {
    for (profile, name) in [(RistProfile::Simple, "simple"), (RistProfile::Main, "main")] {
        let mut center = StreamCenter::new();
        let handle = center.handle();
        let stop = CancellationToken::new();
        let auth = Arc::new(RistAdmissionGate {
            lifetime,
            ..Default::default()
        });
        let server = PreparedRistServer::bind(
            RistServerConfig {
                port: 0,
                profile,
                max_sessions: 1,
                idle_timeout,
                ..Default::default()
            },
            handle.clone(),
            AdmissionService::new(auth.clone(), Arc::new(AllowAllAuth)),
            None,
        )
        .await
        .unwrap();
        let stream = StreamIdentifier::new("live".into(), "rist".into()).unwrap();
        let url = format!("rist://{}?profile={name}", server.local_addr());
        let client = async {
            let mut push = RistPushSession::connect(
                RistTargetUrl::parse(&url).unwrap(),
                RistClientConfig::default(),
            )
            .await
            .unwrap();
            exercise(&auth, &mut push, &handle, &stream).await;
            push.finish().await.unwrap();
            stop.cancel();
        };
        let (c, s, ()) = timeout(Duration::from_secs(5), async {
            tokio::join!(
                center.run_until(stop.cancelled()),
                server.run_until(stop.clone()),
                client
            )
        })
        .await
        .unwrap_or_else(|_| panic!("RIST {profile:?} admission timed out"));
        c.unwrap();
        s.unwrap();
    }
}

#[tokio::test]
async fn rist_queued_media_keeps_ingest_alive_without_extending_the_grant() {
    let idle = Duration::from_millis(350);
    let lifetime = Duration::from_millis(250);
    gated_rist_ingest(idle, Some(lifetime), async |auth, push, handle, stream| {
        let fixture = vvc::Fixture::vvenc();
        let mut frames = fixture.frames();
        for frame in frames.by_ref().take(2) {
            push.send_frame(&frame).await.unwrap();
        }
        auth.entered.notified().await;
        let start = tokio::time::Instant::now();
        // Stay in the first GOP and keep every inter-packet gap below idle.
        for frame in frames.by_ref().take(9) {
            tokio::time::sleep(Duration::from_millis(50)).await;
            push.send_frame(&frame).await.unwrap();
        }
        assert!(start.elapsed() > idle);
        assert!(handle.observe_publication(stream).await.unwrap().is_none());
        let earliest_expiry = tokio::time::Instant::now() + lifetime;
        auth.release.notify_one();
        let mut sub = handle
            .subscribe_when_published(
                SubscribeRequest::current(
                    PlayProtocol::RIST,
                    stream.clone(),
                    PlaybackOptions::default(),
                ),
                &auth.abandoned,
            )
            .await
            .unwrap()
            .expect("admission must stay live");
        assert!(matches!(
            sub.recv().await.unwrap(),
            Some(MediaFrame::VideoConfig { .. })
        ));
        let Some(MediaFrame::Video { frame_info, .. }) = sub.recv().await.unwrap() else {
            panic!("missing queued IDR");
        };
        assert_eq!(frame_info.codec_id, VideoCodecCommon::VVC);
        assert_eq!(frame_info.frame_type, FrameType::KeyFrame);
        assert_eq!(
            frame_info.timestamp,
            MediaFrameTimestamp::new(7_000_000_000 / 30, 0)
        );
        sub.close().await.unwrap();

        // New packets on this same socket must require a new grant at expiry.
        tokio::select! {
            _ = auth.entered.notified() => {
                assert!(tokio::time::Instant::now() >= earliest_expiry);
                assert!(handle.observe_publication(stream).await.unwrap().is_none());
            }
            _ = async {
                for frame in frames {
                    tokio::time::sleep(Duration::from_millis(33)).await;
                    push.send_frame(&frame).await.unwrap();
                }
            } => panic!("traffic extended an expired grant"),
        }
    })
    .await;
}

#[tokio::test]
async fn rist_idle_during_admission_releases_the_slot_without_a_stale_publication() {
    gated_rist_ingest(
        Duration::from_millis(150),
        None,
        async |auth, push, handle, stream| {
            let arrival = handle.publication_arrival(stream).unwrap();
            tokio::pin!(arrival);
            let frames = sample_frames(2);
            for frame in &frames[..4] {
                push.send_frame(frame).await.unwrap();
            }
            auth.entered.notified().await;
            timeout(Duration::from_secs(1), auth.abandoned.cancelled())
                .await
                .expect("silent peer held the pending authorization");

            // Reuse both the source port and the single available permit.
            for frame in &frames[4..] {
                push.send_frame(frame).await.unwrap();
            }
            tokio::select! {
                biased;
                _ = &mut arrival => panic!("a stale first datagram opened a publication"),
                _ = auth.entered.notified() => {}
            }
            auth.release.notify_one();
            arrival.await.unwrap();
        },
    )
    .await;
}

#[tokio::test]
async fn rist_stop_cancels_pending_ingest_and_egress_authorization() {
    use wire_codec::WireEncode;

    let center = StreamCenter::new();
    let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let probe = rist_formats::GrePacket::keepalive(Bytes::from_static(
        rist_formats::DEFAULT_KEEPALIVE_BODY,
    ))
    .encode_to_bytes()
    .unwrap();
    for mode in [RistServerMode::Ingest, RistServerMode::Egress] {
        let auth = Arc::new(RistAdmissionGate::default());
        let server = PreparedRistServer::bind(
            RistServerConfig {
                port: 0,
                profile: RistProfile::Main,
                mode,
                max_sessions: 1,
                ..Default::default()
            },
            center.handle(),
            AdmissionService::new(auth.clone(), Arc::new(AllowAllAuth)),
            None,
        )
        .await
        .unwrap();
        let addr = server.local_addr();
        let stop = CancellationToken::new();
        let client = async {
            peer.send_to(&probe, addr).await.unwrap();
            auth.entered.notified().await;
            peer.send_to(&probe, addr).await.unwrap();
            // Deliberately never release the authenticator.
            stop.cancel();
        };
        let (result, ()) = timeout(Duration::from_secs(1), async {
            tokio::join!(server.run_until(stop.clone()), client)
        })
        .await
        .unwrap_or_else(|_| panic!("{mode:?}: shutdown blocked on pending authorization"));
        result.unwrap();
    }
}

async fn rist_vvc_loopback(fixture: vvc::Fixture) {
    for (profile, name) in [(RistProfile::Simple, "simple"), (RistProfile::Main, "main")] {
        let mut center = StreamCenter::new();
        let handle = center.handle();
        let stop = CancellationToken::new();
        let auth = Arc::new(RistAdmissionGate::default());
        let bind = |mode| {
            PreparedRistServer::bind(
                RistServerConfig {
                    port: 0,
                    profile,
                    mode,
                    max_sessions: 1,
                    egress_mux: (mode == RistServerMode::Egress
                        && fixture.playback.vvc_temporal_plan().is_some())
                    .then(|| fixture.playback.clone()),
                    stream: "vvc".into(),
                    ..Default::default()
                },
                handle.clone(),
                if mode == RistServerMode::Ingest {
                    AdmissionService::new(auth.clone(), Arc::new(AllowAllAuth))
                } else {
                    AdmissionService::local_development()
                },
                None,
            )
        };
        let ingress = bind(RistServerMode::Ingest).await.unwrap();
        let egress = bind(RistServerMode::Egress).await.unwrap();
        let publish_url = format!("rist://{}?profile={name}", ingress.local_addr());
        let play_url = format!("rist://{}?profile={name}", egress.local_addr());
        let clients = async {
            let push_tap = MemoryTap::new();
            let pull_tap = MemoryTap::new();
            let mut push = RistPushSession::connect_with_tap(
                RistTargetUrl::parse(&publish_url).unwrap(),
                RistClientConfig {
                    mux: fixture.publisher.clone(),
                    ..Default::default()
                },
                push_tap.clone(),
            )
            .await
            .unwrap();
            if fixture.publisher.vvc_temporal_plan().is_some() {
                let avc = sample_frames(0).remove(0);
                assert!(matches!(
                    push.send_frame(&avc).await,
                    Err(rist_client::RistClientError::MpegTsAdapter(
                        mpegts_adapter::MpegTsAdapterError::UnsupportedVideoCodec(
                            VideoCodecCommon::AVC
                        )
                    ))
                ));
            }
            let mut frames = fixture.frames();
            // RIST opens the publication on the first media datagram. Its
            // initial PES stays pending until the next picture arrives.
            for frame in frames.by_ref().take(2) {
                push.send_frame(&frame).await.unwrap();
            }
            auth.entered.notified().await;
            let stream = StreamIdentifier::new("live".into(), "vvc".into()).unwrap();
            assert!(matches!(
                handle.describe(&stream).await,
                Err(stream_center::errors::StreamCenterError::StreamNotFound(_))
            ));
            auth.release.notify_one();
            wait_for_players(&handle, "vvc", 0).await;
            let (tx, mut rx) = mpsc::channel(64);
            let (stop_tx, mut stop_rx) = mpsc::channel(1);
            let play = async {
                RistClient::default()
                    .with_tap(pull_tap.clone())
                    .pull(
                        &play_url,
                        &mut TokioMpscMediaSink::new(tx),
                        Some(&mut stop_rx),
                    )
                    .await
                    .unwrap()
            };
            let publish = async {
                let before = wait_for_players(&handle, "vvc", 1).await;
                for frame in frames {
                    push.send_frame(&frame).await.unwrap();
                }
                fixture.expect_gop(&mut rx).await;
                fixture
                    .check_publication(&handle, &before, PublishProtocol::RIST)
                    .await;
                stop_tx.send(ClientControl::Stop).await.unwrap();
            };
            let (report, ()) = tokio::join!(play, publish);
            assert_eq!(report.profile, profile);
            fixture.check_transport(report.stream_info.unwrap(), &push_tap, &pull_tap);
            assert_eq!(report.cc_discontinuities, 0);
            push.finish().await.unwrap();
            stop.cancel();
        };
        let (c, ingest, play, ()) = timeout(Duration::from_secs(15), async {
            tokio::join!(
                center.run_until(stop.cancelled()),
                ingress.run_until(stop.clone()),
                egress.run_until(stop.clone()),
                clients
            )
        })
        .await
        .unwrap_or_else(|_| panic!("RIST {profile:?} VVC loopback timed out"));
        c.unwrap();
        ingest.unwrap();
        play.unwrap();
    }
}

/// Spawn a bidirectional UDP forwarding proxy returning its listening address.
async fn spawn_udp_proxy(
    upstream: SocketAddr,
    drop_once_data: bool,
    reorder_first_pair: bool,
    drop_first_conclusion: bool,
) -> (SocketAddr, CancellationToken, Arc<AtomicUsize>) {
    let sock = Arc::new(
        UdpSocket::bind(SocketAddr::new(upstream.ip(), 0))
            .await
            .unwrap(),
    );
    let local = sock.local_addr().unwrap();
    let cancel = CancellationToken::new();
    let dropped = Arc::new(AtomicUsize::new(0));
    let cancel_bg = cancel.clone();
    let dropped_bg = dropped.clone();
    let sock_bg = sock.clone();

    tokio::spawn(async move {
        let mut client_addr: Option<SocketAddr> = None;
        let mut buf = vec![0u8; 2048];
        let mut data_seen = 0usize;
        let mut lost_conclusion = false;
        let did_drop = AtomicBool::new(false);
        let mut held: Option<Vec<u8>> = None;

        loop {
            tokio::select! {
                _ = cancel_bg.cancelled() => break,
                r = sock_bg.recv_from(&mut buf) => {
                    let Ok((n, from)) = r else { break; };
                    if from != upstream {
                        client_addr = Some(from);
                        let pkt = buf[..n].to_vec();
                        let is_srt_data = n >= 16 && (pkt[0] & 0x80) == 0;
                        let is_rtp_data = n >= 12 && (pkt[0] >> 6) == 2 && !matches!(pkt[1], 200..=207);
                        let is_gre_data = n >= 8
                            && ((pkt[2] == 0x88 && pkt[3] == 0xB6)
                                || (pkt[2] == 0xCC && pkt[3] == 0xE0));
                        if is_srt_data || is_rtp_data || is_gre_data {
                            data_seen += 1;
                            if drop_once_data && data_seen == 3 && !did_drop.swap(true, Ordering::Relaxed) {
                                dropped_bg.fetch_add(1, Ordering::Relaxed);
                                continue;
                            }
                            if reorder_first_pair && data_seen == 4 {
                                held = Some(pkt);
                                continue;
                            }
                            if let Some(prev) = held.take() {
                                let _ = sock_bg.send_to(&pkt, upstream).await;
                                let _ = sock_bg.send_to(&prev, upstream).await;
                                continue;
                            }
                        }
                        let _ = sock_bg.send_to(&pkt, upstream).await;
                    } else if let Some(client) = client_addr {
                        use wire_codec::WireDecode;
                        use srt_formats::{HandshakeType, SrtControlCif, SrtPacket};
                        if drop_first_conclusion && !lost_conclusion
                            && let Ok(SrtPacket::Control(ctrl)) = SrtPacket::decode_exact(&buf[..n])
                            && let SrtControlCif::Handshake(hs) = ctrl.cif
                            && hs.handshake_type == HandshakeType::Conclusion
                        {
                            lost_conclusion = true;
                            dropped_bg.fetch_add(1, Ordering::Relaxed);
                            continue;
                        }
                        let _ = sock_bg.send_to(&buf[..n], client).await;
                    }
                }
            }
        }
    });
    (local, cancel, dropped)
}

#[derive(Debug)]
struct DenyAllAuth;
impl Authenticator for DenyAllAuth {
    fn authenticate<'a>(&'a self, _req: &'a AuthRequest<'_>) -> AuthFuture<'a> {
        Box::pin(async { Err(AuthError::unauthorized("denied")) })
    }
}
impl AccessPolicy for DenyAllAuth {
    fn evaluate(&self, _input: PolicyInput<'_>) -> Result<Decision, AuthError> {
        Ok(Decision::Deny)
    }
}

#[derive(Debug)]
struct AllowAllAuth;
impl Authenticator for AllowAllAuth {
    fn authenticate<'a>(&'a self, _req: &'a AuthRequest<'_>) -> AuthFuture<'a> {
        Box::pin(async { Ok(Identity::authenticated("test", "user")) })
    }
}
impl AccessPolicy for AllowAllAuth {
    fn evaluate(&self, _input: PolicyInput<'_>) -> Result<Decision, AuthError> {
        Ok(Decision::Allow(Approval {
            attributes: stream_types::PublicAttributes::new("test-grant".into()).unwrap(),
            ..Default::default()
        }))
    }
}

/// A slot belongs to exactly one authorized player of the current publication.
struct TestSource {
    center: stream_center::stream_center::StreamCenterHandle,
    slots: Arc<tokio::sync::Semaphore>,
}

impl server_utils::playback::SourceProvider for TestSource {
    fn retain(
        &self,
        _: &stream_types::PublicationKey,
    ) -> stream_center::errors::StreamCenterResult<Option<server_utils::playback::SourceLease>>
    {
        panic!("initial playback must acquire the authorized generation")
    }

    fn acquire<'a>(
        &'a self,
        stream: &'a StreamIdentifier,
        _: stream_types::TrackSelection,
    ) -> server_utils::playback::SourceReply<'a> {
        Box::pin(async move {
            let key = self.center.describe(stream).await?.key();
            Ok(Some(server_utils::playback::SourceLease::new(
                key,
                self.slots.clone().try_acquire_owned().unwrap(),
            )))
        })
    }
}

#[tokio::test]
async fn srt_loopback_plaintext_aes128_aes256_badsecret_auth_and_obs() {
    let v4 = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let v6 = IpAddr::V6(Ipv6Addr::LOCALHOST);
    for (address, label, pass_str, key_len) in [
        (v4, "plain", None, KmKeyLen::Aes128),
        (v6, "plain6", None, KmKeyLen::Aes128),
        (v4, "aes128", Some("secret-aes128-pass"), KmKeyLen::Aes128),
        (v4, "aes256", Some("secret-aes256-pass"), KmKeyLen::Aes256),
    ] {
        let mut center = StreamCenter::new();
        let hub = ObservabilityHub::with_defaults();
        let stop = CancellationToken::new();
        let center_stop = stop.clone();
        let handle = center.handle();
        let center_task =
            tokio::spawn(async move { center.run_until(center_stop.cancelled()).await });

        let mut cfg = SrtServerConfig {
            address,
            port: 0,
            latency_ms: 60,
            key_len,
            ..Default::default()
        };
        if let Some(p) = pass_str {
            cfg = cfg.with_passphrase(Passphrase::try_new(p).unwrap());
        }
        let srv = PreparedSrtServer::bind(
            cfg,
            handle.clone(),
            AdmissionService::local_development(),
            Some(hub.clone()),
        )
        .await
        .unwrap();
        let endpoint = srv.local_addr();
        let srv_task = tokio::spawn(srv.run_until(stop.clone()));

        let query_auth = pass_str
            .map(|p| format!("&passphrase={p}&pbkeylen={}", key_len.as_bytes()))
            .unwrap_or_default();
        let pub_url = format!(
            "srt://{endpoint}?mode=caller&streamid=#!::r=live/{label},m=publish&latency=60&timeout=10000{query_auth}"
        );
        let play_url = format!(
            "srt://{endpoint}?mode=caller&streamid=#!::r=live/{label},m=request&latency=60&timeout=10000{query_auth}"
        );

        let mut push = SrtPushSession::connect(
            SrtTargetUrl::parse(&pub_url).unwrap(),
            SrtClientConfig::default(),
        )
        .await
        .unwrap();
        assert_eq!(push.is_encrypted(), pass_str.is_some());

        // Send frames and pull simultaneously through StreamCenter.
        let frames = sample_frames(8);
        let (start, mut ready) = tokio::sync::oneshot::channel();
        let push_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    result = &mut ready => {
                        if result.is_err() { return; }
                        break;
                    }
                    result = push.wait_io() => {
                        result.unwrap();
                        push.drain_incoming().await.unwrap();
                    }
                }
            }
            for f in &frames {
                push.send_frame(f).await.unwrap();
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            push.pump_until_acked(Duration::from_millis(300))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(200)).await;
            push.finish().await.unwrap();
        });

        let (frame_tx, mut frame_rx) = mpsc::channel(64);
        let mut sink = TokioMpscMediaSink::new(frame_tx);
        let pull_stop = CancellationToken::new();
        let pull_cancel = pull_stop.clone();
        let pull_task = tokio::spawn(async move {
            let pull_cfg = SrtClientConfig {
                session: SessionOptions {
                    cancellation: pull_cancel,
                    ..Default::default()
                },
                ..Default::default()
            };
            SrtClient::new(pull_cfg)
                .pull(&play_url, &mut sink, None)
                .await
        });

        // Measure media delivery separately from cryptographic setup.
        wait_for_players(&handle, label, 1).await;
        start.send(()).unwrap();
        let (mut got_video, mut got_audio, mut got_key) = (0usize, 0usize, false);
        let _ = timeout(Duration::from_secs(3), async {
            while let Some(item) = frame_rx.recv().await {
                match item {
                    MediaFrame::Video { frame_info, .. } => {
                        got_video += 1;
                        if frame_info.frame_type == FrameType::KeyFrame {
                            got_key = true;
                        }
                    }
                    MediaFrame::Audio { .. } => got_audio += 1,
                    _ => {}
                }
                if got_video >= 3 && got_audio >= 2 {
                    break;
                }
            }
        })
        .await;
        assert!(
            got_video >= 3,
            "{label}: expected video frames, got {got_video}"
        );
        assert!(got_key, "{label}: expected H.264 keyframe");

        // Confirm ObservabilityHub recorded both publish and play srt_session nodes.
        let snap = hub.list_nodes(Some("srt_session"), true);
        assert!(
            snap.iter()
                .any(|n| n.meta.labels.get("role").map(String::as_str) == Some("publish")),
            "{label}: missing publish srt_session in ObservabilityHub"
        );
        assert!(
            snap.iter()
                .any(|n| n.meta.labels.get("role").map(String::as_str) == Some("play")),
            "{label}: missing play srt_session in ObservabilityHub"
        );

        pull_stop.cancel();
        let _ = pull_task.await;
        push_task.await.unwrap();

        // Wrong passphrase must fail with BadSecret and never leak secret text.
        if pass_str.is_some() {
            let wrong_secret = "WRONG_SECRET_MARKER_99";
            let bad_url = format!(
                "srt://{endpoint}?mode=caller&streamid=#!::r=live/{label},m=publish&passphrase={wrong_secret}&pbkeylen={}",
                key_len.as_bytes()
            );
            let err = match SrtPushSession::connect(
                SrtTargetUrl::parse(&bad_url).unwrap(),
                SrtClientConfig::default(),
            )
            .await
            {
                Ok(_) => panic!("{label}: expected BadSecret rejection"),
                Err(e) => e,
            };
            assert!(
                matches!(
                    err,
                    SrtClientError::Rejected {
                        reason: SrtRejectReason::BadSecret
                    }
                ),
                "{label}: got {err:?}"
            );
            assert!(!format!("{err:?}").contains(wrong_secret));
        }

        stop.cancel();
        let _ = srv_task.await;
        let _ = center_task.await;
    }

    // Auth rejection test.
    let mut center = StreamCenter::new();
    let stop = CancellationToken::new();
    let c_stop = stop.clone();
    let handle = center.handle();
    let c_task = tokio::spawn(async move { center.run_until(c_stop.cancelled()).await });
    let srv = PreparedSrtServer::bind(
        SrtServerConfig {
            address: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 0,
            ..Default::default()
        },
        handle,
        AdmissionService::new(Arc::new(DenyAllAuth), Arc::new(DenyAllAuth)),
        None,
    )
    .await
    .unwrap();
    let port = srv.bound_port();
    let srv_task = tokio::spawn(srv.run_until(stop.clone()));
    let err = match SrtPushSession::connect(
        SrtTargetUrl::parse(&format!(
            "srt://127.0.0.1:{port}?mode=caller&streamid=#!::r=live/auth,m=publish,s=SECRET_TOK"
        ))
        .unwrap(),
        SrtClientConfig::default(),
    )
    .await
    {
        Ok(_) => panic!("expected auth rejection"),
        Err(e) => e,
    };
    assert!(matches!(err, SrtClientError::Rejected { .. }));
    assert!(!format!("{err:?}").contains("SECRET_TOK"));
    stop.cancel();
    let _ = srv_task.await;
    let _ = c_task.await;
}

#[tokio::test]
async fn datagram_ingress_retains_config_but_drops_samples_and_honors_cancellation() {
    let mut center = StreamCenter::new();
    let stop = CancellationToken::new();
    let center_stop = stop.clone();
    let handle = center.handle();
    let task = tokio::spawn(async move { center.run_until(center_stop.cancelled()).await });
    let id = StreamIdentifier::new("live".into(), "backpressure".into()).unwrap();
    let publisher = handle
        .publish(stream_center::events::PublishRequest::new(
            stream_center::stream_source::PublishProtocol::SRT,
            id.clone(),
        ))
        .await
        .unwrap();
    let mut sub = handle
        .subscribe(SubscribeRequest::current(
            PlayProtocol::HTTPFLV,
            id,
            PlaybackOptions::default(),
        ))
        .await
        .unwrap();
    let cancel = CancellationToken::new();
    let mut ingress = server_utils::ingress::LiveIngress::new(&publisher, &cancel, None, "test");
    let mut frames = sample_frames(1).into_iter();
    let header = frames.next().unwrap();
    let sample = frames
        .find(|frame| matches!(frame, MediaFrame::Video { .. }))
        .unwrap();
    // Hold actual slots until the next reserve stalls, independent of channel size.
    let mut held = Vec::new();
    tokio::task::unconstrained(async {
        while let std::task::Poll::Ready(result) =
            futures::poll!(Box::pin(publisher.reserve(&header)))
        {
            held.push(result.unwrap());
        }
    })
    .await;
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    assert!(ingress.send(sample.clone(), deadline).await.is_continue());
    {
        let mut blocked = Box::pin(ingress.send(header.clone(), deadline));
        assert!(futures::poll!(&mut blocked).is_pending());
        cancel.cancel();
        assert!(blocked.await.is_break());
    }
    let cancel = CancellationToken::new();
    let mut resumed = server_utils::ingress::LiveIngress::new(&publisher, &cancel, None, "test");
    let mut pending = Box::pin(resumed.send(header, deadline));
    assert!(futures::poll!(&mut pending).is_pending());
    held.pop();
    assert!(pending.await.is_continue());
    drop(held);
    assert!(resumed.send(sample, deadline).await.is_continue());
    publisher.close().await.unwrap();
    assert!(sub.recv().await.unwrap().unwrap().is_sequence_header());
    assert!(!sub.recv().await.unwrap().unwrap().is_sequence_header());
    assert!(sub.recv().await.unwrap().is_none());
    stop.cancel();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn srt_replays_a_lost_conclusion_even_when_the_only_slot_is_occupied() {
    let mut center = StreamCenter::new();
    let stop = CancellationToken::new();
    let center_stop = stop.clone();
    let handle = center.handle();
    let task = tokio::spawn(async move { center.run_until(center_stop.cancelled()).await });
    let srv = PreparedSrtServer::bind(
        SrtServerConfig {
            address: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 0,
            max_sessions: 1,
            ..Default::default()
        },
        handle.clone(),
        AdmissionService::new(Arc::new(AllowAllAuth), Arc::new(AllowAllAuth)),
        None,
    )
    .await
    .unwrap();
    let (proxy, cancel, dropped) = spawn_udp_proxy(srv.local_addr(), false, false, true).await;
    let listener = tokio::spawn(srv.run_until(stop.clone()));
    let push = SrtPushSession::connect(
        SrtTargetUrl::parse(&format!(
            "srt://{proxy}?mode=caller&streamid=#!::r=live/conclusion,m=publish"
        ))
        .unwrap(),
        SrtClientConfig::default(),
    )
    .await
    .unwrap();
    assert_eq!(dropped.load(Ordering::Relaxed), 1);
    let sub = handle
        .subscribe(SubscribeRequest::current(
            PlayProtocol::HTTPFLV,
            StreamIdentifier::new("live".into(), "conclusion".into()).unwrap(),
            PlaybackOptions::default(),
        ))
        .await
        .unwrap();
    let description = wait_for_players(&handle, "conclusion", 1).await;
    assert_eq!(description.publisher_attributes.label(), Some("test-grant"));
    sub.close().await.unwrap();
    push.finish().await.unwrap();
    cancel.cancel();
    stop.cancel();
    listener.await.unwrap().unwrap();
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn srt_lossy_proxy_recovers_drop_and_reorder() {
    let mut center = StreamCenter::new();
    let stop = CancellationToken::new();
    let c_stop = stop.clone();
    let handle = center.handle();
    let c_task = tokio::spawn(async move { center.run_until(c_stop.cancelled()).await });
    let srv = PreparedSrtServer::bind(
        SrtServerConfig {
            address: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 0,
            latency_ms: 150,
            ..Default::default()
        },
        handle.clone(),
        AdmissionService::local_development(),
        None,
    )
    .await
    .unwrap();
    let srv_addr = srv.local_addr();
    let srv_task = tokio::spawn(srv.run_until(stop.clone()));
    let (proxy_addr, proxy_stop, dropped) = spawn_udp_proxy(srv_addr, true, true, false).await;

    let mut push = SrtPushSession::connect(
        SrtTargetUrl::parse(&format!(
            "srt://{proxy_addr}?mode=caller&streamid=#!::r=live/lossy,m=publish&latency=150"
        ))
        .unwrap(),
        SrtClientConfig::default(),
    )
    .await
    .unwrap();
    let frames = sample_frames(10);
    for f in &frames {
        push.send_frame(f).await.unwrap();
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    push.pump_until_acked(Duration::from_millis(600))
        .await
        .unwrap();
    assert!(dropped.load(Ordering::Relaxed) >= 1);

    let sub = handle
        .subscribe(SubscribeRequest::current(
            PlayProtocol::HTTPFLV,
            StreamIdentifier::new("live".into(), "lossy".into()).unwrap(),
            PlaybackOptions::default(),
        ))
        .await;
    assert!(
        sub.is_ok(),
        "StreamCenter should have active publication after ARQ recovery"
    );
    if let Ok(s) = sub {
        let _ = s.close().await;
    }

    push.finish().await.unwrap();
    proxy_stop.cancel();
    stop.cancel();
    let _ = srv_task.await;
    let _ = c_task.await;
}

/// A tool can finish by itself, or stay listening after sufficient media
/// arrived. Bound both process reaping and draining its diagnostics here;
/// srt-live-transmit does not implement its own -timeout flag on Windows.
async fn finish_interop_tool(mut child: tokio::process::Child, name: &str) -> std::process::Output {
    // Windows librist tools use a child command to wait for input.
    // Close our private pipe before reaping the tool so the command
    // cannot inherit the harness stdin or keep its output pipe open.
    drop(child.stdin.take());
    if child.try_wait().unwrap().is_none() {
        let _ = child.start_kill();
    }
    timeout(Duration::from_secs(4), child.wait_with_output())
        .await
        .unwrap_or_else(|_| panic!("{name} did not exit or close its pipes"))
        .unwrap_or_else(|err| panic!("failed to reap {name}: {err}"))
}

async fn stop_interop_server<E: std::fmt::Debug>(
    stop: CancellationToken,
    server: tokio::task::JoinHandle<Result<(), E>>,
    center: tokio::task::JoinHandle<stream_center::errors::StreamCenterResult<()>>,
) {
    stop.cancel();
    timeout(Duration::from_secs(8), server)
        .await
        .expect("interop server shutdown deadline")
        .expect("interop server task")
        .expect("interop server shutdown");
    timeout(Duration::from_secs(8), center)
        .await
        .expect("interop stream center shutdown deadline")
        .expect("interop stream center task")
        .expect("interop stream center shutdown");
}

fn interop_tool(name: &str, variable: &str) -> PathBuf {
    if let Some(path) = std::env::var_os(variable) {
        let path = PathBuf::from(path);
        assert!(
            path.is_file(),
            "{variable} must point to the {name} executable"
        );
        return path;
    }
    let binary = format!("{name}{}", std::env::consts::EXE_SUFFIX);
    std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
        .map(|dir| dir.join(&binary))
        .find(|path| path.is_file())
        .unwrap_or_else(|| panic!("missing {name}: install it on PATH or set {variable}"))
}

#[tokio::test]
#[ignore = "external libsrt interop requires srt-live-transmit on PATH or YAMS_SRT_LIVE_TRANSMIT"]
async fn srt_real_libsrt_push_and_pull_interop() {
    let bin = interop_tool("srt-live-transmit", "YAMS_SRT_LIVE_TRANSMIT");
    for (label, pass_opt) in [
        ("plain", None),
        ("aes128", Some(("libsrt-secret-128", KmKeyLen::Aes128))),
        ("aes256", Some(("libsrt-secret-256", KmKeyLen::Aes256))),
    ] {
        let mut center = StreamCenter::new();
        let hub = ObservabilityHub::with_defaults();
        let stop = CancellationToken::new();
        let c_stop = stop.clone();
        let handle = center.handle();
        let c_task = tokio::spawn(async move { center.run_until(c_stop.cancelled()).await });
        let mut cfg = SrtServerConfig {
            address: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 0,
            latency_ms: 120,
            ..Default::default()
        };
        if let Some((p, kl)) = pass_opt {
            cfg.passphrase = Some(Passphrase::try_new(p).unwrap());
            cfg.require_encryption = true;
            cfg.key_len = kl;
        }
        let srv = PreparedSrtServer::bind(
            cfg,
            handle.clone(),
            AdmissionService::local_development(),
            Some(hub.clone()),
        )
        .await
        .unwrap();
        let port = srv.bound_port();
        let srv_task = tokio::spawn(srv.run_until(stop.clone()));

        let enc_q = pass_opt
            .map(|(p, kl)| format!("&passphrase={p}&pbkeylen={}", kl.as_bytes()))
            .unwrap_or_default();
        let push_uri = format!(
            "srt://127.0.0.1:{port}?mode=caller&streamid=#!::r=live/{label},m=publish&latency=120&conntimeo=10000{enc_q}"
        );
        let pull_uri = format!(
            "srt://127.0.0.1:{port}?mode=caller&streamid=#!::r=live/{label},m=request&latency=120&conntimeo=10000{enc_q}"
        );

        // Keep binary MPEG-TS off console streams. In particular a Windows
        // console can translate bytes or wait for a larger read. UDP also
        // preserves the 7 * 188 datagram boundary on both sides.
        let input = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let input_addr = input.local_addr().unwrap();
        let feed_socket = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let output = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let out_addr = output.local_addr().unwrap();
        let ts_data = mux_sample_ts(120);
        drop(input);
        let child = Command::new(&bin)
            .kill_on_drop(true)
            .args([
                "-q",
                "-a:no",
                "-c:1316",
                &format!("udp://{input_addr}"),
                &push_uri,
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        wait_for_players(&handle, label, 0).await;
        let pull_child = Command::new(&bin)
            .kill_on_drop(true)
            .args(["-q", "-a:no", &pull_uri, &format!("udp://{out_addr}")])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        wait_for_players(&handle, label, 1).await;
        let mut rx_buf = Vec::new();
        let feed = async {
            for chunk in ts_data.chunks(7 * TS_PACKET_LEN) {
                feed_socket.send_to(chunk, input_addr).await.unwrap();
                tokio::time::sleep(Duration::from_millis(12)).await;
            }
        };
        let collect = async {
            let mut tmp = [0u8; 2048];
            while rx_buf.len() < TS_PACKET_LEN * 5 {
                let n = output.recv(&mut tmp).await.unwrap();
                rx_buf.extend_from_slice(&tmp[..n]);
            }
        };
        let _ = timeout(Duration::from_secs(4), async {
            tokio::pin!(collect);
            tokio::select! {
                _ = feed => collect.await,
                _ = &mut collect => {}
            }
        })
        .await;
        let counters: Vec<_> = hub
            .list_nodes(Some("srt_session"), true)
            .iter()
            .map(|n| {
                (
                    n.meta.labels.get("role").cloned(),
                    n.snapshot["packets_rx"].as_u64(),
                    n.snapshot["packets_tx"].as_u64(),
                    n.snapshot["dropped_too_late"].as_u64(),
                )
            })
            .collect();
        let (push_out, pull_out) = tokio::join!(
            finish_interop_tool(child, "srt-live-transmit publisher"),
            finish_interop_tool(pull_child, "srt-live-transmit subscriber"),
        );

        let (packets, trailing) = rx_buf.as_chunks::<TS_PACKET_LEN>();
        assert!(
            packets.len() >= 5
                && trailing.is_empty()
                && packets.iter().all(|ts| ts[0] == TS_SYNC_BYTE),
            "{label}: libsrt pull received {} bytes, session counters (role, rx, tx, late) {counters:?}\nPUSH STDERR:\n{}\nPULL STDERR:\n{}",
            rx_buf.len(),
            String::from_utf8_lossy(&push_out.stderr),
            String::from_utf8_lossy(&pull_out.stderr),
        );

        stop_interop_server(stop, srv_task, c_task).await;
    }
}

/// Simple uses two ports at the receiver. The external sender can choose
/// independent local ports for RTP and RTCP. Main keeps the GRE
/// tunnel intact and demultiplexes only a copy for the assertions.
struct RistProxy {
    rtp_or_gre: UdpSocket,
    rtcp: Option<UdpSocket>,
}

impl RistProxy {
    async fn bind(ip: IpAddr, profile: RistProfile) -> Self {
        let (rtp_or_gre, rtcp) = match profile {
            RistProfile::Main => (UdpSocket::bind(SocketAddr::new(ip, 0)).await.unwrap(), None),
            RistProfile::Simple => {
                let (rtp, rtcp) =
                    utils::net::bind_udp_pair(0, |port| UdpSocket::bind(SocketAddr::new(ip, port)))
                        .await
                        .unwrap_or_else(|error| {
                            panic!("Simple proxy bind failed on {ip}: {error:?}")
                        });
                (rtp, Some(rtcp))
            }
        };
        Self { rtp_or_gre, rtcp }
    }

    async fn run(
        self,
        sender: Option<SocketAddr>,
        receiver: SocketAddr,
        forward_feedback: bool,
        mapped_rtcp: Option<UdpSocket>,
        stop: CancellationToken,
    ) -> RistLossTrace {
        use wire_codec::WireDecode;

        let mut trace = RistLossTrace::default();
        let mut media_source = sender;
        let mut control_source = sender.and_then(|addr| {
            addr.port()
                .checked_add(1)
                .map(|port| SocketAddr::new(addr.ip(), port))
        });
        let mut media = [0u8; 2048];
        let mut control = [0u8; 2048];
        let mut mapped = [0u8; 2048];
        loop {
            let (socket, from, raw, separate_rtcp) = tokio::select! {
                _ = stop.cancelled() => return trace,
                received = self.rtp_or_gre.recv_from(&mut media) => {
                    let (n, from) = received.unwrap();
                    (&self.rtp_or_gre, from, Bytes::copy_from_slice(&media[..n]), false)
                }
                received = async {
                    match &self.rtcp {
                        Some(rtcp) => rtcp.recv_from(&mut control).await,
                        None => std::future::pending().await,
                    }
                } => {
                    let (n, from) = received.unwrap();
                    let socket = if let Some(mapped) = &mapped_rtcp {
                        // The old adjacent port is still bound. A reply there proves the
                        // receiver guessed the RTCP source from the media port.
                        if from == SocketAddr::new(receiver.ip(), receiver.port() + 1) {
                            trace.misdirected_rtcp += 1;
                            continue;
                        }
                        mapped
                    } else {
                        self.rtcp.as_ref().unwrap()
                    };
                    (socket, from, Bytes::copy_from_slice(&control[..n]), true)
                }
                received = async {
                    match &mapped_rtcp {
                        Some(socket) => socket.recv_from(&mut mapped).await,
                        None => std::future::pending().await,
                    }
                } => {
                    let (n, from) = received.unwrap();
                    assert_eq!(from, SocketAddr::new(receiver.ip(), receiver.port() + 1));
                    (self.rtcp.as_ref().unwrap(), from, Bytes::copy_from_slice(&mapped[..n]), true)
                }
            };
            let dest = SocketAddr::new(receiver.ip(), receiver.port() + u16::from(separate_rtcp));
            let to_receiver = from != dest;
            let source = if separate_rtcp {
                &mut control_source
            } else {
                &mut media_source
            };
            let to = if to_receiver {
                if from.ip() != receiver.ip() || *source.get_or_insert(from) != from {
                    continue;
                }
                dest
            } else if let Some(peer) = *source {
                peer
            } else {
                continue;
            };
            let (inner, is_rtcp) = if self.rtcp.is_some() {
                (raw.clone(), separate_rtcp)
            } else {
                let gre = rist_formats::GrePacket::decode_exact(raw.clone()).unwrap();
                if gre.is_keepalive() {
                    socket.send_to(&raw, to).await.unwrap();
                    continue;
                }
                let (_, dst, payload) = gre.split_reduced_overhead().unwrap();
                (payload, dst == rist_proto::DEFAULT_RIST_VIRT_DST_PORT + 1)
            };
            if is_rtcp {
                let nack = trace.observe_rtcp(inner, to_receiver);
                if nack && !forward_feedback {
                    continue;
                }
            } else {
                assert!(to_receiver, "ingest server unexpectedly sent RTP");
                if trace.drop_original(inner) {
                    continue;
                }
            }
            assert_eq!(socket.send_to(&raw, to).await.unwrap(), raw.len());
        }
    }
}

// Only the second IDR contains this run. It spans several MP2T datagrams,
// keeping the loss away from stream startup and the end of the PES.
const LOSS_MARKER: [u8; 32] = [0x55; 32];

fn marked_rist_frames(count: u64) -> (Vec<MediaFrame>, codec_h264::nalu::NalUnit) {
    let mut frames = sample_frames(count);
    let Some(MediaFrame::Video {
        payload: VideoFrameUnit::H264 { nal_units },
        ..
    }) = frames.iter_mut().filter(|f| f.is_video_key_frame()).nth(1)
    else {
        panic!("fixture needs a second IDR");
    };
    let idr = nal_units.last_mut().unwrap();
    let mut body = idr.body.to_vec();
    body.resize(2048, 0x33);
    body.resize(4096, LOSS_MARKER[0]);
    body.resize(6144, 0x66);
    idr.body = Bytes::from(body);
    let expected = idr.clone();
    (frames, expected)
}

// A real sender can miss the first UDP datagrams while opening its socket.
// Replaying a TS file then rewinds timestamps and continuity counters. A
// missed IDR can stay before the demuxer's origin forever, or its next copy
// can make a lost packet look repaired. Use one clock, muxer and one-shot IDR.
fn rist_interop_input(
    mut trigger: tokio::sync::oneshot::Receiver<()>,
) -> (codec_h264::nalu::NalUnit, impl Iterator<Item = Bytes>) {
    const FRAMES: u64 = 10;
    let plain = sample_frames(FRAMES);
    let (marked, idr) = marked_rist_frames(FRAMES);
    let mut muxer = MpegTsMuxer::new(MpegTsMuxConfig::default()).unwrap();
    let batches = (0u64..).map(move |batch| {
        let frames = if trigger.try_recv().is_ok() {
            &marked
        } else {
            &plain
        };
        let mut ts = BytesMut::new();
        for frame in frames {
            if frame.is_sequence_header() {
                if batch == 0 {
                    muxer.push_frame(frame, &mut ts).unwrap();
                }
                continue;
            }
            let mut sample = frame.clone();
            // The synthetic source has no reordering.
            let ms = batch * FRAMES * SAMPLE_FRAME_MS + sample.get_decode_timestamp_ms();
            sample.set_decode_timestamp_ms(ms);
            sample.set_presentation_timestamp_ms(ms);
            muxer.push_frame(&sample, &mut ts).unwrap();
        }
        ts.freeze()
    });
    (idr, batches)
}

const RIST_INPUT_BYTES: usize = 7 * TS_PACKET_LEN;

#[test]
fn rist_interop_late_join_never_replays_the_probe_idr() {
    use mpegts_adapter::{MpegTsDemuxConfig, MpegTsStreamDemuxEngine};

    // Losing two input datagrams used to skip the first two PAT/PMT
    // pairs while still allowing the proxy to observe and repair the loss.
    for skipped in [0, 1, 2, 5] {
        for lose_probe in [false, true] {
            let (arm, trigger) = tokio::sync::oneshot::channel();
            let (idr, mut batches) = rist_interop_input(trigger);
            let mut demux = MpegTsStreamDemuxEngine::new(MpegTsDemuxConfig::default());
            let mut out = Vec::new();
            let mut prefix = skipped;
            for ts in batches.by_ref().take(4) {
                for chunk in ts.chunks(RIST_INPUT_BYTES) {
                    if prefix > 0 {
                        prefix -= 1;
                        continue;
                    }
                    demux.push_bytes(chunk, &mut out).unwrap();
                }
            }
            assert!(out.iter().any(MediaFrame::is_video_key_frame));
            arm.send(()).unwrap();
            let mut dropped = false;
            for ts in batches.take(5) {
                for chunk in ts.chunks(RIST_INPUT_BYTES) {
                    if lose_probe
                        && !dropped
                        && chunk.windows(LOSS_MARKER.len()).any(|s| s == LOSS_MARKER)
                    {
                        dropped = true;
                        continue;
                    }
                    demux.push_bytes(chunk, &mut out).unwrap();
                }
            }
            demux.finish_eof(&mut out).unwrap();
            assert_eq!(dropped, lose_probe);
            let mut marked = 0;
            let mut previous = None;
            for frame in out {
                if let MediaFrame::Video {
                    frame_info,
                    payload: VideoFrameUnit::H264 { nal_units },
                    ..
                } = frame
                {
                    let time = frame_info.timestamp.dts();
                    assert!(previous.is_none_or(|last| time > last));
                    previous = Some(time);
                    marked += usize::from(nal_units.contains(&idr));
                }
            }
            assert_eq!(marked, usize::from(!lose_probe), "skipped={skipped}");
            if !lose_probe {
                assert_eq!(demux.cc_discontinuities(), 0);
            }
        }
    }
}

#[derive(Default)]
struct RistLossTrace {
    dropped: Option<rtp_formats::packet::RtpTrivialPacket>,
    sender_rtcp: usize,
    misdirected_rtcp: usize,
    matching_nacks: usize,
    matching_retransmits: usize,
}

impl RistLossTrace {
    fn drop_original(&mut self, raw: Bytes) -> bool {
        use wire_codec::WireDecode;

        let packet = rtp_formats::packet::RtpTrivialPacket::decode_exact(raw).unwrap();
        assert_eq!(packet.header.payload_type(), rist_proto::MP2T_PAYLOAD_TYPE);
        if rist_formats::is_retransmitted_ssrc(packet.header.ssrc) {
            let Some(lost) = &self.dropped else {
                return false;
            };
            if packet.header.sequence_number == lost.header.sequence_number {
                assert!(self.matching_nacks > 0, "repair preceded its NACK");
                assert_eq!(
                    packet.header.ssrc,
                    rist_formats::retransmit_ssrc(lost.header.ssrc)
                );
                assert_eq!(packet.header.timestamp, lost.header.timestamp);
                assert!(
                    packet.payload == lost.payload,
                    "retransmitted TS bytes changed"
                );
                self.matching_retransmits += 1;
            }
        } else if self.dropped.is_none()
            && packet
                .payload
                .windows(LOSS_MARKER.len())
                .any(|chunk| chunk == LOSS_MARKER)
        {
            self.dropped = Some(packet);
            return true;
        }
        false
    }

    fn observe_rtcp(&mut self, raw: Bytes, to_receiver: bool) -> bool {
        use rtp_formats::rtcp::{RtcpPacket, compound_packet::RtcpCompoundPacket};
        use wire_codec::{WireDecode, WireEncode};

        let compound = RtcpCompoundPacket::decode_exact(raw).unwrap();
        if to_receiver {
            self.sender_rtcp += 1;
            return false;
        }
        let mut requested = false;
        for packet in compound.packets() {
            if let RtcpPacket::App(app) = packet
                && app.name == rist_formats::RIST_APP_NAME
                && app.header.count == rist_formats::RIST_APP_SUBTYPE_RANGE_NACK
            {
                let nack =
                    rist_formats::RistRangeNack::decode_exact(app.encode_to_bytes().unwrap())
                        .unwrap();
                requested = true;
                if let Some(lost) = &self.dropped
                    && nack.media_ssrc == lost.header.ssrc
                    && nack
                        .ranges
                        .into_iter()
                        .flat_map(rist_formats::RistSeqRange::iter_seqs)
                        .any(|seq| seq == lost.header.sequence_number)
                {
                    // VSF TR-06-1:2020 §5.3.2.2. Check the independent RTCP
                    // view as well: one gap, no second SSRC after the name.
                    assert_eq!(app.header.length, 3);
                    assert_eq!(app.ssrc, lost.header.ssrc);
                    let [hi, lo] = lost.header.sequence_number.to_be_bytes();
                    assert_eq!(&app.payload[..], &[hi, lo, 0, 0]);
                    self.matching_nacks += 1;
                }
            }
        }
        requested
    }
}

#[tokio::test]
async fn rist_simple_and_main_gre_loopback_with_lossy_proxy() {
    check_rist_loss(true, false).await;
}

#[tokio::test]
async fn rist_simple_and_main_gre_loss_without_nack_forwarding() {
    check_rist_loss(false, false).await;
}

#[tokio::test]
async fn rist_simple_feedback_returns_to_nonadjacent_rtcp_source() {
    check_rist_loss(true, true).await;
    check_rist_loss(false, true).await;
}

async fn check_rist_loss(forward_feedback: bool, remap: bool) {
    let v4 = IpAddr::V4(Ipv4Addr::LOCALHOST);
    let v6 = IpAddr::V6(Ipv6Addr::LOCALHOST);
    for (address, profile) in [
        (v4, RistProfile::Simple),
        (v4, RistProfile::Main),
        (v6, RistProfile::Simple),
        (v6, RistProfile::Main),
    ] {
        if remap && profile == RistProfile::Main {
            continue;
        }
        let mut center = StreamCenter::new();
        let stop = CancellationToken::new();
        let c_stop = stop.clone();
        let handle = center.handle();
        let c_task = tokio::spawn(async move { center.run_until(c_stop.cancelled()).await });
        let srv = PreparedRistServer::bind(
            RistServerConfig {
                address,
                port: 0,
                profile,
                mode: RistServerMode::Ingest,
                app: "live".into(),
                stream: "rist".into(),
                buffer_ms: 300,
                ..Default::default()
            },
            handle.clone(),
            AdmissionService::local_development(),
            None,
        )
        .await
        .unwrap();
        let srv_addr = srv.local_addr();
        let srv_task = tokio::spawn(srv.run_until(stop.clone()));
        let proxy = RistProxy::bind(address, profile).await;
        let proxy_addr = proxy.rtp_or_gre.local_addr().unwrap();

        let p_str = match profile {
            RistProfile::Simple => "0",
            RistProfile::Main => "1",
        };
        let target = RistTargetUrl::parse(&format!(
            "rist://{proxy_addr}/live/rist?profile={p_str}&buffer=300"
        ))
        .unwrap();
        let mut push = RistPushSession::connect(target, RistClientConfig::default())
            .await
            .unwrap_or_else(|error| {
                let report = yams_diagnostics::DiagnosticReport::capture(&error);
                panic!(
                    "RIST push connect failed on {address} {profile:?}, feedback={forward_feedback}, remap={remap}: {report} ({error:?})"
                )
            });
        let sender = SocketAddr::new(address, push.local_addr().port());
        let proxy_stop = CancellationToken::new();
        // The sender still targets P/P+1. Model a NAT that assigns an unrelated
        // source port to RTCP only. Both adjacent sockets are kept open.
        let mapped_rtcp = if remap {
            let socket = UdpSocket::bind(SocketAddr::new(address, 0)).await.unwrap();
            assert_ne!(socket.local_addr().unwrap().port(), proxy_addr.port() + 1);
            Some(socket)
        } else {
            None
        };
        let proxy_task = tokio::spawn(proxy.run(
            Some(sender),
            srv_addr,
            forward_feedback,
            mapped_rtcp,
            proxy_stop.clone(),
        ));
        let (frames, expected) = marked_rist_frames(8);
        for f in &frames {
            push.send_frame(f).await.unwrap();
            tokio::time::sleep(Duration::from_millis(15)).await;
        }
        push.pump(Duration::from_millis(250)).await.unwrap();
        let retransmits = push.rexmit_packets();
        proxy_stop.cancel();
        let trace = proxy_task.await.unwrap();
        let case = format!("{address:?}/{profile:?}, feedback={forward_feedback}, remap={remap}");
        assert_eq!(
            trace.misdirected_rtcp, 0,
            "{case}: receiver sent feedback to RTP + 1 instead of the observed RTCP source"
        );
        // Without repair a TS continuity error can legitimately close the ingest.
        if forward_feedback {
            let mut sub = handle
                .subscribe(SubscribeRequest::current(
                    PlayProtocol::HTTPFLV,
                    StreamIdentifier::new("live".into(), "rist".into()).unwrap(),
                    PlaybackOptions::default(),
                ))
                .await
                .unwrap_or_else(|e| {
                    panic!("{case}: expected active StreamCenter publication: {e}")
                });
            let restored = timeout(Duration::from_secs(1), async {
                while let Some(frame) = sub.recv().await.unwrap() {
                    if let MediaFrame::Video {
                        payload: VideoFrameUnit::H264 { nal_units },
                        ..
                    } = frame
                        && nal_units.contains(&expected)
                    {
                        return true;
                    }
                }
                false
            })
            .await
            .unwrap_or(false);
            sub.close().await.unwrap();
            assert!(
                restored,
                "{case}: StreamCenter did not deliver the complete marked IDR"
            );
        }
        push.finish().await.unwrap();
        stop.cancel();
        srv_task.await.unwrap().unwrap();
        c_task.await.unwrap().unwrap();
        let lost = trace
            .dropped
            .expect("proxy must drop the marked RTP packet");
        assert!(trace.sender_rtcp > 0, "{case}: no sender RTCP");
        assert!(
            trace.matching_nacks > 0,
            "{case}: no Range NACK for {}",
            lost.header.sequence_number
        );
        assert_eq!(
            retransmits > 0,
            forward_feedback,
            "{case}: unexpected sender retransmission count {retransmits}"
        );
        assert_eq!(
            trace.matching_retransmits > 0,
            forward_feedback,
            "{case}: missing or unrequested repair"
        );
    }
}

#[tokio::test]
#[ignore = "external librist interop requires ristsender and ristreceiver on PATH or YAMS_RIST_SENDER and YAMS_RIST_RECEIVER"]
async fn rist_real_librist_sender_and_receiver_interop() {
    let sender_bin = interop_tool("ristsender", "YAMS_RIST_SENDER");
    let receiver_bin = interop_tool("ristreceiver", "YAMS_RIST_RECEIVER");

    for (profile, p_flag) in [(RistProfile::Simple, "0"), (RistProfile::Main, "1")] {
        let mut center = StreamCenter::new();
        let stop = CancellationToken::new();
        let c_stop = stop.clone();
        let handle = center.handle();
        let c_task = tokio::spawn(async move { center.run_until(c_stop.cancelled()).await });
        let srv = PreparedRistServer::bind(
            RistServerConfig {
                address: IpAddr::V4(Ipv4Addr::LOCALHOST),
                port: 0,
                profile,
                mode: RistServerMode::Ingest,
                app: "live".into(),
                stream: "librist".into(),
                buffer_ms: 200,
                ..Default::default()
            },
            handle.clone(),
            AdmissionService::new(Arc::new(AllowAllAuth), Arc::new(AllowAllAuth)),
            None,
        )
        .await
        .unwrap();
        let destination = srv.local_addr();
        let srv_task = tokio::spawn(srv.run_until(stop.clone()));
        let proxy_stop = CancellationToken::new();
        let (rist_port, proxy_task) = if profile == RistProfile::Simple {
            let proxy = RistProxy::bind(destination.ip(), profile).await;
            let port = proxy.rtp_or_gre.local_addr().unwrap().port();
            let mapped = UdpSocket::bind(SocketAddr::new(destination.ip(), 0))
                .await
                .unwrap();
            let task =
                tokio::spawn(proxy.run(None, destination, true, Some(mapped), proxy_stop.clone()));
            (port, Some(task))
        } else {
            (destination.port(), None)
        };

        // Local UDP socket feeding MPEG-TS into ristsender.
        let src_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let src_in_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let in_port = src_in_udp.local_addr().unwrap().port();
        drop(src_in_udp);
        let mut sender = Command::new(&sender_bin)
            .stdin(Stdio::piped())
            .kill_on_drop(true)
            .args([
                "-p",
                p_flag,
                "-v",
                "-1",
                "-i",
                &format!("udp://127.0.0.1:{in_port}"),
                "-o",
                &format!("rist://127.0.0.1:{rist_port}"),
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let (arm, trigger) = tokio::sync::oneshot::channel();
        let (expected, batches) = rist_interop_input(trigger);
        let mut arm = Some(arm);
        let mut video = 0;
        let mut audio = 0;
        let request = SubscribeRequest::current(
            PlayProtocol::HTTPFLV,
            StreamIdentifier::new("live".into(), "librist".into()).unwrap(),
            PlaybackOptions::default(),
        );
        let receive = async {
            let mut sub = timeout(
                Duration::from_secs(12),
                handle.subscribe_when_published(request, &stop),
            )
            .await
            .unwrap_or_else(|_| panic!("{profile:?}: no librist publication"))
            .unwrap()
            .expect("live test server");
            let received = timeout(Duration::from_secs(5), async {
                while let Some(frame) = sub.recv().await.unwrap() {
                    match &frame {
                        MediaFrame::Audio { .. } => audio += 1,
                        MediaFrame::Video { .. } => video += 1,
                        _ => continue,
                    }
                    if profile == RistProfile::Main {
                        return true;
                    }
                    if frame.is_video_key_frame()
                        && let MediaFrame::Video {
                            payload: VideoFrameUnit::H264 { nal_units },
                            ..
                        } = frame
                    {
                        if let Some(send) = arm.take() {
                            // Publication alone does not establish a usable TS clock.
                            send.send(()).expect("live librist input");
                        } else if nal_units.contains(&expected) {
                            return true;
                        }
                    }
                }
                false
            })
            .await;
            sub.close().await.unwrap();
            received
        };
        let target = SocketAddr::from((Ipv4Addr::LOCALHOST, in_port));
        let feed = async {
            for ts in batches {
                for chunk in ts.chunks(RIST_INPUT_BYTES) {
                    assert_eq!(src_udp.send_to(chunk, target).await.unwrap(), chunk.len());
                    tokio::time::sleep(Duration::from_millis(12)).await;
                }
            }
        };
        // Polling Child::wait closes its stdin, even if select! cancels the
        // wait. The Windows librist tools use it to keep the sender alive.
        let sender_stdin = sender.stdin.take().expect("piped ristsender stdin");
        let got_frame = tokio::select! {
            result = sender.wait() => panic!("{profile:?}: ristsender exited early: {result:?}"),
            _ = feed => panic!("empty MPEG-TS input"),
            received = receive => received,
        };
        proxy_stop.cancel();
        let trace = match proxy_task {
            Some(task) => Some(task.await.unwrap()),
            None => None,
        };
        drop(sender_stdin);
        let output = finish_interop_tool(sender, "ristsender").await;
        let stage = match profile {
            RistProfile::Main => "first media",
            RistProfile::Simple if arm.is_some() => "first unmarked H.264 keyframe",
            RistProfile::Simple => "complete repaired IDR",
        };
        let progress = format!(
            "{profile:?}: waiting for {stage}, video={video}, audio={audio}, outcome={got_frame:?}"
        );
        if let Some(trace) = trace {
            assert!(
                trace.dropped.is_some(),
                "{progress}: no marked librist packet dropped"
            );
            assert_eq!(trace.misdirected_rtcp, 0, "{progress}");
            assert!(
                trace.matching_nacks > 0,
                "{progress}: no standard Range NACK sent to librist"
            );
            assert!(
                trace.matching_retransmits > 0,
                "{progress}: librist did not return the missing payload"
            );
        }
        assert!(
            matches!(got_frame, Ok(true)),
            "{progress}: ristsender stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        stop_interop_server(stop, srv_task, c_task).await;
    }

    // Egress: PreparedRistServer (Main GRE) -> ristreceiver -> UDP listener.
    let mut center = StreamCenter::new();
    let stop = CancellationToken::new();
    let c_stop = stop.clone();
    let handle = center.handle();
    let c_task = tokio::spawn(async move { center.run_until(c_stop.cancelled()).await });
    let srv = PreparedRistServer::bind(
        RistServerConfig {
            address: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 0,
            profile: RistProfile::Main,
            mode: RistServerMode::Egress,
            app: "live".into(),
            stream: "egress".into(),
            ..Default::default()
        },
        handle.clone(),
        AdmissionService::local_development(),
        None,
    )
    .await
    .unwrap();
    let egress_port = srv.bound_port();
    let srv_task = tokio::spawn(srv.run_until(stop.clone()));
    let pub_handle = handle
        .publish(stream_center::events::PublishRequest::new(
            stream_center::stream_source::PublishProtocol::SRT,
            StreamIdentifier::new("live".into(), "egress".into()).unwrap(),
        ))
        .await
        .unwrap();
    let out_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let out_port = out_udp.local_addr().unwrap().port();
    let receiver = Command::new(receiver_bin)
        .stdin(Stdio::piped())
        .kill_on_drop(true)
        .args([
            "-p",
            "1",
            "-v",
            "-1",
            "-i",
            &format!("rist://127.0.0.1:{egress_port}"),
            "-o",
            &format!("udp://127.0.0.1:{out_port}"),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    wait_for_players(&handle, "egress", 1).await;
    let mut rbuf = [0u8; 2048];
    let recv_res = timeout(Duration::from_secs(3), async {
        let feed = async {
            for frame in sample_frames(80) {
                pub_handle.send(frame).await.unwrap();
                tokio::time::sleep(Duration::from_millis(12)).await;
            }
        };
        let packet = out_udp.recv_from(&mut rbuf);
        tokio::pin!(packet);
        tokio::select! {
            result = &mut packet => result,
            _ = feed => packet.await,
        }
    })
    .await;
    pub_handle.close().await.unwrap();
    let rx_out = finish_interop_tool(receiver, "ristreceiver").await;
    assert!(
        matches!(recv_res, Ok(Ok((n, _))) if n >= TS_PACKET_LEN && rbuf[0] == TS_SYNC_BYTE),
        "expected ristreceiver to receive MPEG-TS packets from PreparedRistServer\nSTDERR:\n{}",
        String::from_utf8_lossy(&rx_out.stderr),
    );
    stop_interop_server(stop, srv_task, c_task).await;
}

#[tokio::test]
async fn analyzer_live_captures_srt_and_rist_and_inspects_wire_trees() {
    let mut center = StreamCenter::new();
    let stop = CancellationToken::new();
    let c_stop = stop.clone();
    let handle = center.handle();
    let c_task = tokio::spawn(async move { center.run_until(c_stop.cancelled()).await });

    let srt_srv = PreparedSrtServer::bind(
        SrtServerConfig {
            address: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 0,
            latency_ms: 60,
            ..Default::default()
        },
        handle.clone(),
        AdmissionService::local_development(),
        None,
    )
    .await
    .unwrap();
    let srt_port = srt_srv.bound_port();
    let srt_task = tokio::spawn(srt_srv.run_until(stop.clone()));

    let pub_handle = handle
        .publish(stream_center::events::PublishRequest::new(
            stream_center::stream_source::PublishProtocol::SRT,
            StreamIdentifier::new("live".into(), "analyze".into()).unwrap(),
        ))
        .await
        .unwrap();
    let frames = sample_frames(20);
    let feed = tokio::spawn(async move {
        for _ in 0..10 {
            for f in &frames {
                let _ = pub_handle.send(f.clone()).await;
                tokio::time::sleep(Duration::from_millis(12)).await;
            }
        }
        let _ = pub_handle.close().await;
    });

    for strip in [false, true] {
        let cap = LiveCaptureHandle::start_with_options(
            format!("srt://127.0.0.1:{srt_port}?mode=caller&streamid=#!::r=live/analyze,m=request&latency=60"),
            CaptureOptions {
                strip_transport: strip,
                ..Default::default()
            },
        )
        .unwrap();
        let mut snap = None;
        for _ in 0..30 {
            tokio::time::sleep(Duration::from_millis(100)).await;
            if let Ok(s) = cap.snapshot()
                && s.packets.len() >= 2
            {
                snap = Some(s);
                break;
            }
        }
        cap.stop();
        let session = snap.expect("expected captured SRT packets");
        if !strip {
            let srt_pkt = session
                .packets
                .iter()
                .find(|p| p.inspect_target == analyzer_inputs::targets::SRT_PACKET)
                .expect("expected SRT_PACKET record when strip=false");
            let view = analyzer_inputs::inspect::inspect_target_bytes(
                &session,
                srt_pkt.inspect_target,
                "srt",
                analyzer_core::ByteBacking::StreamSlice {
                    outer_range: srt_pkt.byte_range.clone(),
                    layer_range: srt_pkt.byte_range.clone(),
                },
                None,
            )
            .unwrap();
            assert!(!view.tree.nodes.is_empty());
        } else {
            assert!(
                session
                    .packets
                    .iter()
                    .all(|p| p.inspect_target != analyzer_inputs::targets::SRT_PACKET)
            );
        }
    }

    feed.abort();
    stop.cancel();
    let _ = srt_task.await;
    let _ = c_task.await;

    // RIST Main GRE Analyzer capture.
    let mut center2 = StreamCenter::new();
    let stop2 = CancellationToken::new();
    let c2_stop = stop2.clone();
    let handle2 = center2.handle();
    let c2_task = tokio::spawn(async move { center2.run_until(c2_stop.cancelled()).await });
    let rist_srv = PreparedRistServer::bind(
        RistServerConfig {
            address: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 0,
            profile: RistProfile::Main,
            mode: RistServerMode::Egress,
            app: "live".into(),
            stream: "rist_cap".into(),
            ..Default::default()
        },
        handle2.clone(),
        AdmissionService::local_development(),
        None,
    )
    .await
    .unwrap();
    let rist_port = rist_srv.bound_port();
    let rist_task = tokio::spawn(rist_srv.run_until(stop2.clone()));
    let pub2 = handle2
        .publish(stream_center::events::PublishRequest::new(
            stream_center::stream_source::PublishProtocol::RIST,
            StreamIdentifier::new("live".into(), "rist_cap".into()).unwrap(),
        ))
        .await
        .unwrap();
    let frames2 = sample_frames(20);
    let feed2 = tokio::spawn(async move {
        for _ in 0..10 {
            for f in &frames2 {
                let _ = pub2.send(f.clone()).await;
                tokio::time::sleep(Duration::from_millis(12)).await;
            }
        }
        let _ = pub2.close().await;
    });
    let cap = LiveCaptureHandle::start_with_options(
        format!("rist://127.0.0.1:{rist_port}?profile=1"),
        CaptureOptions {
            strip_transport: false,
            ..Default::default()
        },
    )
    .unwrap();
    let mut snap = None;
    for _ in 0..30 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        if let Ok(s) = cap.snapshot()
            && s.packets
                .iter()
                .any(|p| p.inspect_target == analyzer_inputs::targets::RIST_GRE)
        {
            snap = Some(s);
            break;
        }
    }
    cap.stop();
    let session = snap.expect("expected captured RIST GRE packet");
    let gre_pkt = session
        .packets
        .iter()
        .find(|p| {
            p.inspect_target == analyzer_inputs::targets::RIST_GRE
                && analyzer_inputs::inspect::inspect_target_bytes(
                    &session,
                    p.inspect_target,
                    "gre",
                    analyzer_core::ByteBacking::StreamSlice {
                        outer_range: p.byte_range.clone(),
                        layer_range: p.byte_range.clone(),
                    },
                    None,
                )
                .is_ok_and(|v| {
                    v.tree.find_by_path("reduced_overhead.src_port").is_some()
                        || v.tree.find_by_path("vsf_header.vsf_type").is_some()
                })
        })
        .expect("expected captured reduced-overhead RIST GRE packet");
    let view = analyzer_inputs::inspect::inspect_target_bytes(
        &session,
        gre_pkt.inspect_target,
        "gre",
        analyzer_core::ByteBacking::StreamSlice {
            outer_range: gre_pkt.byte_range.clone(),
            layer_range: gre_pkt.byte_range.clone(),
        },
        None,
    )
    .unwrap();
    assert!(!view.tree.nodes.is_empty());
    let src_port_node = view
        .tree
        .find_by_path("reduced_overhead.src_port")
        .or_else(|| view.tree.find_by_path("vsf_header.vsf_type"))
        .expect("expected parsed GRE port or VSF subheader node with no gap");
    assert_eq!(src_port_node.span.byte_range().start, 4);

    feed2.abort();
    stop2.cancel();
    let _ = rist_task.await;
    let _ = c2_task.await;
}

#[tokio::test]
async fn srt_rejects_resource_conflict_backlog_bidirectional_and_survives_spoofed_packet() {
    let mut center = StreamCenter::new();
    let stop = CancellationToken::new();
    let c_stop = stop.clone();
    let handle = center.handle();
    let c_task = tokio::spawn(async move { center.run_until(c_stop.cancelled()).await });

    let srv = PreparedSrtServer::bind(
        SrtServerConfig {
            address: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 0,
            max_sessions: 1,
            latency_ms: 60,
            idle_timeout: Duration::from_secs(3),
            ..Default::default()
        },
        handle.clone(),
        AdmissionService::local_development(),
        None,
    )
    .await
    .unwrap();
    let port = srv.bound_port();
    let srv_task = tokio::spawn(srv.run_until(stop.clone()));

    // 1. Requesting a missing stream rejects with Resource BEFORE Conclusion success.
    let missing_pull = SrtTargetUrl::parse(&format!(
        "srt://127.0.0.1:{port}?mode=caller&streamid=#!::r=live/missing,m=request&timeout=1500"
    ))
    .unwrap();
    let (tx, _rx) = mpsc::channel(16);
    let mut sink = TokioMpscMediaSink::new(tx);
    let err = SrtClient::default()
        .pull_target(missing_pull, &mut sink, None)
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            srt_client::SrtClientError::Rejected {
                reason: srt_formats::SrtRejectReason::Resource
            }
        ),
        "expected Resource rejection for missing stream, got {err:?}"
    );

    // 2. Bidirectional streamid mode is rejected.
    let bidi = SrtTargetUrl::parse(&format!(
        "srt://127.0.0.1:{port}?mode=caller&streamid=#!::r=live/bidi,m=bidirectional&timeout=1500"
    ))
    .unwrap();
    let err = SrtPushSession::connect(bidi, SrtClientConfig::default())
        .await
        .err()
        .expect("expected rejection for bidirectional mode");
    assert!(matches!(err, srt_client::SrtClientError::Rejected { .. }));

    // 3. Partial credential u=alice without s= is rejected.
    let partial_auth = SrtTargetUrl::parse(&format!(
        "srt://127.0.0.1:{port}?mode=caller&streamid=#!::r=live/partial,m=publish,u=alice&timeout=1500"
    ))
    .unwrap();
    let err = SrtPushSession::connect(partial_auth, SrtClientConfig::default())
        .await
        .err()
        .expect("expected rejection for partial credential");
    assert!(matches!(err, srt_client::SrtClientError::Rejected { .. }));

    // 4. First publisher occupies max_sessions=1; second caller gets Backlog.
    let pub_url = SrtTargetUrl::parse(&format!(
        "srt://127.0.0.1:{port}?mode=caller&streamid=#!::r=live/one,m=publish&latency=60&timeout=2000"
    ))
    .unwrap();
    let mut push1 = SrtPushSession::connect(pub_url.clone(), SrtClientConfig::default())
        .await
        .unwrap();
    let frames = sample_frames(6);
    push1.send_frame(&frames[0]).await.unwrap();

    let push2_err = SrtPushSession::connect(pub_url, SrtClientConfig::default())
        .await
        .err()
        .expect("expected Backlog rejection for 2nd session when max_sessions=1");
    assert!(
        matches!(
            push2_err,
            srt_client::SrtClientError::Rejected {
                reason: srt_formats::SrtRejectReason::Backlog
            }
        ),
        "expected Backlog rejection, got {push2_err:?}"
    );

    // 5. Spoofed UDP packet from a different source port must not kill push1.
    let attacker = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let garbage = [0x00u8; 32];
    attacker
        .send_to(
            &garbage,
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    for f in &frames[1..] {
        push1.send_frame(f).await.unwrap();
    }
    push1
        .pump_until_acked(Duration::from_millis(300))
        .await
        .unwrap();
    push1.finish().await.unwrap();

    // 6. Resource conflict on publish (while stream already published) returns Resource.
    let srv2 = PreparedSrtServer::bind(
        SrtServerConfig {
            address: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 0,
            max_sessions: 4,
            latency_ms: 60,
            ..Default::default()
        },
        handle.clone(),
        AdmissionService::local_development(),
        None,
    )
    .await
    .unwrap();
    let port2 = srv2.bound_port();
    let srv2_task = tokio::spawn(srv2.run_until(stop.clone()));
    let conflict_url = SrtTargetUrl::parse(&format!(
        "srt://127.0.0.1:{port2}?mode=caller&streamid=#!::r=live/dup,m=publish&latency=60&timeout=1500"
    ))
    .unwrap();
    let first = SrtPushSession::connect(conflict_url.clone(), SrtClientConfig::default())
        .await
        .unwrap();
    let dup_err = SrtPushSession::connect(conflict_url, SrtClientConfig::default())
        .await
        .err()
        .expect("expected Resource rejection on duplicate publish");
    assert!(
        matches!(
            dup_err,
            srt_client::SrtClientError::Rejected {
                reason: srt_formats::SrtRejectReason::Resource
            }
        ),
        "expected Resource rejection, got {dup_err:?}"
    );
    first.finish().await.unwrap();

    stop.cancel();
    let _ = srv_task.await;
    let _ = srv2_task.await;
    let _ = c_task.await;
}

#[tokio::test]
async fn rist_ingest_conflict_does_not_crash_server_and_egress_handles_multiple_peers() {
    let mut center = StreamCenter::new();
    let stop = CancellationToken::new();
    let c_stop = stop.clone();
    let handle = center.handle();
    let c_task = tokio::spawn(async move { center.run_until(c_stop.cancelled()).await });

    // Ingest server: 2nd peer pushing same app/stream must NOT crash PreparedRistServer!
    let srv = PreparedRistServer::bind(
        RistServerConfig {
            address: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 0,
            profile: RistProfile::Main,
            mode: RistServerMode::Ingest,
            app: "live".into(),
            stream: "rist_conflict".into(),
            max_sessions: 4,
            idle_timeout: Duration::from_secs(2),
            ..Default::default()
        },
        handle.clone(),
        AdmissionService::local_development(),
        None,
    )
    .await
    .unwrap();
    let ingest_addr = srv.local_addr();
    let srv_task = tokio::spawn(srv.run_until(stop.clone()));

    let target = RistTargetUrl::parse(&format!(
        "rist://{ingest_addr}/live/rist_conflict?profile=1"
    ))
    .unwrap();
    let mut p1 = RistPushSession::connect(target.clone(), RistClientConfig::default())
        .await
        .unwrap();
    let mut p2 = RistPushSession::connect(target, RistClientConfig::default())
        .await
        .unwrap();
    let frames = sample_frames(6);
    p1.send_frame(&frames[0]).await.unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    // Conflicting 2nd sender hits center.publish conflict.
    p2.send_frame(&frames[0]).await.unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(
        !srv_task.is_finished(),
        "RIST ingest server must not crash on single-session stream conflict"
    );
    for f in &frames[1..] {
        p1.send_frame(f).await.unwrap();
    }
    p1.finish().await.unwrap();
    p2.finish().await.unwrap();

    // Egress server: garbage packet does not allocate; 2 concurrent peers both connect and receive.
    let slots = Arc::new(tokio::sync::Semaphore::new(2));
    let egress = PreparedRistServer::bind(
        RistServerConfig {
            address: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 0,
            profile: RistProfile::Main,
            mode: RistServerMode::Egress,
            app: "live".into(),
            stream: "rist_multi".into(),
            max_sessions: 2,
            idle_timeout: Duration::from_secs(3),
            ..Default::default()
        },
        handle.clone(),
        AdmissionService::new(Arc::new(AllowAllAuth), Arc::new(AllowAllAuth)),
        None,
    )
    .await
    .unwrap()
    .with_playback(server_utils::playback::Playback::new(TestSource {
        center: handle.clone(),
        slots: slots.clone(),
    }));
    let egress_addr = egress.local_addr();
    let egress_task = tokio::spawn(egress.run_until(stop.clone()));

    let bad_udp = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    bad_udp
        .send_to(b"not-a-gre-packet", egress_addr)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;

    let pub_handle = handle
        .publish(stream_center::events::PublishRequest::new(
            stream_center::stream_source::PublishProtocol::RIST,
            StreamIdentifier::new("live".into(), "rist_multi".into()).unwrap(),
        ))
        .await
        .unwrap();
    let f_vec = sample_frames(20);
    let feed = tokio::spawn(async move {
        for _ in 0..8 {
            for f in &f_vec {
                let _ = pub_handle.send(f.clone()).await;
                tokio::time::sleep(Duration::from_millis(12)).await;
            }
        }
        let _ = pub_handle.close().await;
    });

    let c1_stop = CancellationToken::new();
    let c2_stop = CancellationToken::new();
    let (ctrl1_tx, mut ctrl1_rx) = tokio::sync::mpsc::channel(4);
    let (ctrl2_tx, mut ctrl2_rx) = tokio::sync::mpsc::channel(4);
    let url = format!("rist://{egress_addr}?profile=1");
    let u1 = url.clone();
    let (tx1, mut rx1) = mpsc::channel(128);
    let (tx2, mut rx2) = mpsc::channel(128);
    let t1 = tokio::spawn(async move {
        let mut s = TokioMpscMediaSink::new(tx1);
        RistClient::default()
            .pull(&u1, &mut s, Some(&mut ctrl1_rx))
            .await
    });
    let t2 = tokio::spawn(async move {
        let mut s = TokioMpscMediaSink::new(tx2);
        RistClient::default()
            .pull(&url, &mut s, Some(&mut ctrl2_rx))
            .await
    });
    let description = wait_for_players(&handle, "rist_multi", 2).await;
    assert_eq!(slots.available_permits(), 0);
    assert!(
        description
            .subscribers
            .values()
            .all(|player| player.attributes.label() == Some("test-grant"))
    );
    tokio::time::sleep(Duration::from_millis(450)).await;
    let _ = ctrl1_tx.send(client_utils::sink::ClientControl::Stop).await;
    let _ = ctrl2_tx.send(client_utils::sink::ClientControl::Stop).await;
    c1_stop.cancel();
    c2_stop.cancel();
    let r1 = t1.await.unwrap().unwrap();
    let r2 = t2.await.unwrap().unwrap();
    assert!(r1.packets_received > 0 && r2.packets_received > 0);
    let mut got1 = 0usize;
    while rx1.try_recv().is_ok() {
        got1 += 1;
    }
    let mut got2 = 0usize;
    while rx2.try_recv().is_ok() {
        got2 += 1;
    }
    assert!(
        got1 > 0 && got2 > 0,
        "RIST pull must deliver frames before Stop without relying on EOF drain: got1={got1} got2={got2}"
    );

    // RistPushSession Listener mode enforces connect timeout cleanly.
    let listener_url = RistTargetUrl::parse("rist://@127.0.0.1:0?profile=1").unwrap();
    let cfg = RistClientConfig {
        connect_timeout: Duration::from_millis(150),
        ..Default::default()
    };
    let res = timeout(
        Duration::from_secs(2),
        RistPushSession::connect(listener_url, cfg),
    )
    .await
    .expect("listener connect must time out instead of hanging");
    assert!(matches!(
        res,
        Err(rist_client::RistClientError::Proto(
            rist_proto::RistProtoError::Timeout
        ))
    ));

    feed.abort();
    stop.cancel();
    let _ = srv_task.await;
    egress_task.await.unwrap().unwrap();
    assert_eq!(slots.available_permits(), 2);
    let _ = c_task.await;
}

#[tokio::test]
async fn srt_pull_delivers_frames_before_stop_without_eof_drain() {
    let mut center = StreamCenter::new();
    let stop = CancellationToken::new();
    let c_stop = stop.clone();
    let handle = center.handle();
    let c_task = tokio::spawn(async move { center.run_until(c_stop.cancelled()).await });
    let slots = Arc::new(tokio::sync::Semaphore::new(1));
    let srv = PreparedSrtServer::bind(
        SrtServerConfig {
            address: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 0,
            latency_ms: 40,
            ..Default::default()
        },
        handle.clone(),
        AdmissionService::new(Arc::new(AllowAllAuth), Arc::new(AllowAllAuth)),
        None,
    )
    .await
    .unwrap()
    .with_playback(server_utils::playback::Playback::new(TestSource {
        center: handle.clone(),
        slots: slots.clone(),
    }));
    let port = srv.bound_port();
    let srv_task = tokio::spawn(srv.run_until(stop.clone()));

    let pub_handle = handle
        .publish(stream_center::events::PublishRequest::new(
            stream_center::stream_source::PublishProtocol::SRT,
            StreamIdentifier::new("live".into(), "srt_live_stop".into()).unwrap(),
        ))
        .await
        .unwrap();
    let frames = sample_frames(20);
    let feed = tokio::spawn(async move {
        for _ in 0..8 {
            for f in &frames {
                let _ = pub_handle.send(f.clone()).await;
                tokio::time::sleep(Duration::from_millis(12)).await;
            }
        }
        let _ = pub_handle.close().await;
    });

    let play_url = format!(
        "srt://127.0.0.1:{port}?mode=caller&streamid=#!::r=live/srt_live_stop,m=request&latency=40"
    );
    let (ctrl_tx, mut ctrl_rx) = mpsc::channel(4);
    let (tx, mut rx) = mpsc::channel(128);
    let pull_task = tokio::spawn(async move {
        let mut sink = TokioMpscMediaSink::new(tx);
        SrtClient::new(SrtClientConfig::default())
            .pull(&play_url, &mut sink, Some(&mut ctrl_rx))
            .await
    });

    let mut received = 0usize;
    timeout(Duration::from_secs(3), async {
        while rx.recv().await.is_some() {
            received += 1;
            if received >= 5 {
                break;
            }
        }
    })
    .await
    .expect("SRT pull must emit frames to sink while upstream is still active");

    let description = wait_for_players(&handle, "srt_live_stop", 1).await;
    assert_eq!(slots.available_permits(), 0);
    assert!(
        description
            .subscribers
            .values()
            .all(|player| player.attributes.label() == Some("test-grant"))
    );
    ctrl_tx
        .send(client_utils::sink::ClientControl::Stop)
        .await
        .unwrap();
    let report = timeout(Duration::from_secs(2), pull_task)
        .await
        .expect("SRT pull must stop promptly after ClientControl::Stop")
        .unwrap()
        .unwrap();
    assert!(report.frames_emitted >= 5);
    assert!(received >= 5);

    feed.abort();
    stop.cancel();
    srv_task.await.unwrap().unwrap();
    assert_eq!(slots.available_permits(), 1);
    let _ = c_task.await;
}

// Only count stages of the initial exchange. Never retain or log packet bytes.
#[derive(Debug, Default)]
struct RistHandshakeCounts {
    sent: AtomicUsize,
    received: AtomicUsize,
    requests: AtomicUsize,
    responses: AtomicUsize,
}

struct RistHandshakeTap(Arc<RistHandshakeCounts>);

impl client_utils::tap::WireTap for RistHandshakeTap {
    const ENABLED: bool = true;

    fn on_event(&mut self, _: std::time::Instant, event: client_utils::tap::TapEvent) {
        use client_utils::tap::{TapDir, TapEvent, TapTransportKind};
        use rtp_formats::rtcp::{RtcpPacket, compound_packet::RtcpCompoundPacket};
        use wire_codec::WireDecode;

        let TapEvent::TransportUnit {
            direction,
            kind,
            payload,
            ..
        } = event
        else {
            return;
        };
        let control = match kind {
            TapTransportKind::Rtcp { .. } => payload,
            TapTransportKind::RistGre { .. } => {
                let Some((_, _, inner)) = rist_formats::GrePacket::decode_exact(payload)
                    .ok()
                    .and_then(|gre| gre.split_reduced_overhead())
                else {
                    return;
                };
                inner
            }
            _ => return,
        };
        let Ok(packet) = RtcpCompoundPacket::decode_exact(control) else {
            return;
        };
        match direction {
            TapDir::Rx => &self.0.received,
            TapDir::Tx => &self.0.sent,
        }
        .fetch_add(1, Ordering::Relaxed);
        for part in packet.packets() {
            if let RtcpPacket::App(app) = part
                && app.name == rist_formats::RIST_APP_NAME
            {
                match (direction, app.header.count) {
                    (TapDir::Rx, rist_formats::RIST_APP_SUBTYPE_ECHO_REQUEST) => &self.0.requests,
                    (TapDir::Tx, rist_formats::RIST_APP_SUBTYPE_ECHO_RESPONSE) => &self.0.responses,
                    _ => continue,
                }
                .fetch_add(1, Ordering::Relaxed);
            }
        }
    }
}

#[tokio::test]
async fn rist_egress_delivers_large_initial_hd_keyframe_and_blocks_spoofed_first_packet() {
    for (profile, p_num) in [(RistProfile::Main, 1), (RistProfile::Simple, 0)] {
        let mut center = StreamCenter::new();
        let stop = CancellationToken::new();
        let c_stop = stop.clone();
        let handle = center.handle();
        let c_task = tokio::spawn(async move { center.run_until(c_stop.cancelled()).await });
        let stream_id = StreamIdentifier::new("live".into(), "hd_key".into()).unwrap();

        let srv = PreparedRistServer::bind(
            RistServerConfig {
                address: IpAddr::V4(Ipv4Addr::LOCALHOST),
                port: 0,
                profile,
                mode: RistServerMode::Egress,
                app: "live".into(),
                stream: "hd_key".into(),
                idle_timeout: Duration::from_secs(3),
                ..Default::default()
            },
            handle.clone(),
            AdmissionService::local_development(),
            None,
        )
        .await
        .unwrap();
        let egress_addr = srv.local_addr();
        let egress_rtcp = srv.rtcp_local_addr();
        let srv_task = tokio::spawn(srv.run_until(stop.clone()));

        let pub_handle = handle
            .publish(stream_center::events::PublishRequest::new(
                stream_center::stream_source::PublishProtocol::RIST,
                stream_id.clone(),
            ))
            .await
            .unwrap();

        // Bind a second independent egress server B to test cross-server challenge reflection.
        let srv_b = PreparedRistServer::bind(
            RistServerConfig {
                address: IpAddr::V4(Ipv4Addr::LOCALHOST),
                port: 0,
                profile,
                mode: RistServerMode::Egress,
                app: "live".into(),
                stream: "hd_key".into(),
                idle_timeout: Duration::from_secs(3),
                ..Default::default()
            },
            handle.clone(),
            AdmissionService::local_development(),
            None,
        )
        .await
        .unwrap();
        let egress_b_addr = srv_b.local_addr();
        let egress_b_rtcp = srv_b.rtcp_local_addr();
        let srv_b_task = tokio::spawn(srv_b.run_until(stop.clone()));

        // Helper building a first-packet probe for Main (GRE keepalive) and Simple (RR+SDES).
        let make_first_probe = || -> Bytes {
            use wire_codec::{ByteWriter, WireEncode};
            match profile {
                RistProfile::Main => {
                    let mut ka = BytesMut::new();
                    rist_formats::GrePacket::keepalive(Bytes::from_static(
                        rist_formats::DEFAULT_KEEPALIVE_BODY,
                    ))
                    .encode(&mut ByteWriter::new(&mut ka))
                    .unwrap();
                    ka.freeze()
                }
                RistProfile::Simple => {
                    let mut buf = BytesMut::new();
                    let mut w = ByteWriter::new(&mut buf);
                    let mut rr = rtp_formats::rtcp::receiver_report::RtcpReceiverReport::default();
                    rr.sender_ssrc = 0x1111_2222;
                    rr.encode(&mut w).unwrap();
                    let sdes = rtp_formats::rtcp::sdes::RtcpSourceDescriptionPacket::builder()
                        .cname(0x1111_2222, "spoofer".to_owned())
                        .unwrap()
                        .build()
                        .unwrap();
                    sdes.encode(&mut w).unwrap();
                    buf.freeze()
                }
            }
        };

        let spoofer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let spoof_dst_a = match profile {
            RistProfile::Main => egress_addr,
            RistProfile::Simple => egress_rtcp.unwrap(),
        };
        let spoof_dst_b = match profile {
            RistProfile::Main => egress_b_addr,
            RistProfile::Simple => egress_b_rtcp.unwrap(),
        };
        // 1) First spoofed packet MUST receive only the tiny ECHO_REQUEST challenge, NOT subscribe.
        let first_probe = make_first_probe();
        spoofer.send_to(&first_probe, spoof_dst_a).await.unwrap();
        let mut echo_buf = [0u8; 2048];
        let (echo_n, _) = timeout(Duration::from_secs(1), spoofer.recv_from(&mut echo_buf))
            .await
            .expect("expected echo challenge from server A")
            .unwrap();
        assert!(
            echo_n <= 128,
            "echo challenge must stay tiny, got {echo_n}B"
        );
        let challenge_a = Bytes::copy_from_slice(&echo_buf[..echo_n]);

        // 2) Second blind spoofed keepalive / RTCP packet (and RTP-in-GRE for Main) MUST NOT confirm.
        spoofer.send_to(&first_probe, spoof_dst_a).await.unwrap();
        if profile == RistProfile::Main {
            use wire_codec::{ByteWriter, WireEncode};
            let rtp = rtp_formats::packet::RtpTrivialPacket::new(
                rtp_formats::header::RtpHeaderBuilder::new(
                    rtp_formats::header::PayloadType::try_from(rist_proto::MP2T_PAYLOAD_TYPE)
                        .unwrap(),
                )
                .sequence_number(1)
                .ssrc(0x1111_2222)
                .build(),
                Bytes::from_static(&[TS_SYNC_BYTE; TS_PACKET_LEN]),
            );
            let mut rtp_buf = BytesMut::new();
            rtp.encode(&mut ByteWriter::new(&mut rtp_buf)).unwrap();
            let mut gre_rtp = BytesMut::new();
            rist_formats::GrePacket::reduced_overhead(5000, 1968, &rtp_buf)
                .encode(&mut ByteWriter::new(&mut gre_rtp))
                .unwrap();
            spoofer.send_to(&gre_rtp, spoof_dst_a).await.unwrap();
        }
        // Echoing server A's request back verbatim (subtype=2 instead of subtype=3) MUST NOT confirm.
        spoofer.send_to(&challenge_a, spoof_dst_a).await.unwrap();

        // 3) Simulated cross-server reflection: trigger server B's challenge, synthesize a valid
        // ECHO_RESPONSE to server B's token, and send both to server A -> MUST NOT confirm server A.
        let reflector = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        reflector.send_to(&first_probe, spoof_dst_b).await.unwrap();
        let (echo_b_n, _) = timeout(Duration::from_secs(1), reflector.recv_from(&mut echo_buf))
            .await
            .expect("expected echo challenge from server B")
            .unwrap();
        let challenge_b = Bytes::copy_from_slice(&echo_buf[..echo_b_n]);
        let mut peer_engine = rist_proto::RistSessionEngine::new(
            rist_proto::RistSessionConfig::new(profile, 0x7777_8888),
            1,
            std::time::Instant::now(),
        );
        let resp_b_acts = match profile {
            RistProfile::Main => peer_engine
                .on_gre_datagram(challenge_b.clone(), std::time::Instant::now())
                .unwrap(),
            RistProfile::Simple => peer_engine
                .on_rtcp_datagram(challenge_b.clone(), std::time::Instant::now())
                .unwrap(),
        };
        let resp_b_wire = match resp_b_acts.into_iter().next().unwrap() {
            rist_proto::RistAction::SendGre(b) if profile == RistProfile::Main => b,
            rist_proto::RistAction::SendRtcp(b) if profile == RistProfile::Simple => b,
            other => panic!("unexpected echo response action: {other:?}"),
        };
        spoofer.send_to(&challenge_b, spoof_dst_a).await.unwrap();
        spoofer.send_to(&resp_b_wire, spoof_dst_a).await.unwrap();

        tokio::time::sleep(Duration::from_millis(80)).await;
        assert_eq!(
            handle.describe(&stream_id).await.unwrap().subscriber_count,
            0,
            "{profile:?}: unconfirmed/reflected peer must not subscribe to StreamCenter"
        );

        // Build an initial HD keyframe (~120 KiB, well above the old 64 KiB cap).
        let (sps_nal, pps_nal, idr_nal, _p_nal, vcfg) = make_test_video_config();
        let mut big_idr_body = idr_nal.body.to_vec();
        big_idr_body.resize(120 * 1024, 0x55);
        let big_idr_nal = codec_h264::nalu::NalUnit {
            header: idr_nal.header,
            body: Bytes::from(big_idr_body),
        };
        let cfg_frame = MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(vcfg),
            layer_id: None,
        };
        let key_frame = MediaFrame::Video {
            frame_info: VideoFrameInfo::new(
                VideoCodecCommon::AVC,
                FrameType::KeyFrame,
                MediaFrameTimestamp::with_timestamp_ms(0),
            ),
            payload: VideoFrameUnit::H264 {
                nal_units: vec![sps_nal, pps_nal, big_idr_nal.clone()],
            },
        };

        let mut mux_check = MpegTsMuxer::new(MpegTsMuxConfig::default()).unwrap();
        let mut mux_buf = BytesMut::new();
        mux_check.push_frame(&cfg_frame, &mut mux_buf).unwrap();
        mux_check.push_frame(&key_frame, &mut mux_buf).unwrap();
        assert!(
            mux_buf.len() >= 120 * 1024,
            "muxer produced {} bytes",
            mux_buf.len()
        );

        let (ctrl_tx, mut ctrl_rx) = mpsc::channel(4);
        let (tx, mut rx) = mpsc::channel(64);
        let url = format!("rist://{egress_addr}?profile={p_num}");
        let counts = Arc::new(RistHandshakeCounts::default());
        let tap = RistHandshakeTap(Arc::clone(&counts));
        let mut pull_task = tokio::spawn(async move {
            let mut sink = TokioMpscMediaSink::new(tx);
            RistClient::default()
                .with_tap(tap)
                .pull(&url, &mut sink, Some(&mut ctrl_rx))
                .await
        });

        // Wait for the confirmed client to subscribe, then emit the 120 KiB keyframe immediately.
        tokio::select! {
            result = &mut pull_task => {
                panic!("{profile:?}: RIST pull exited before subscribing: {result:?}, {counts:?}");
            }
            _ = wait_for_players(&handle, stream_id.stream_name(), 1) => {},
        }
        pub_handle.send(cfg_frame).await.unwrap();
        pub_handle.send(key_frame).await.unwrap();
        // The next PES delimits the unbounded video PES. Its RTP packets
        // also let RIST detect and repair a gap at the end of the first burst.
        for ts_ms in [40u64, 80, 120] {
            pub_handle
                .send(MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(
                        VideoCodecCommon::AVC,
                        FrameType::KeyFrame,
                        MediaFrameTimestamp::with_timestamp_ms(ts_ms),
                    ),
                    payload: VideoFrameUnit::H264 {
                        nal_units: vec![idr_nal.clone()],
                    },
                })
                .await
                .unwrap();
        }

        // The video-only mix queue can retain the following PES until its
        // drain deadline. Wait for actual delivery before stopping the pull.
        let first_video = timeout(Duration::from_secs(3), async {
            while let Some(frame) = rx.recv().await {
                if matches!(frame, MediaFrame::Video { .. }) {
                    return Some(frame);
                }
            }
            None
        })
        .await;
        let _ = ctrl_tx.send(client_utils::sink::ClientControl::Stop).await;
        let report = timeout(Duration::from_secs(2), pull_task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let _ = pub_handle.close().await;
        stop.cancel();
        let _ = srv_task.await;
        let _ = srv_b_task.await;
        let _ = c_task.await;

        let Ok(Some(MediaFrame::Video {
            frame_info,
            payload: VideoFrameUnit::H264 { nal_units },
        })) = first_video
        else {
            panic!("{profile:?}: no H.264 video delivered before Stop, got {report:?}");
        };
        assert_eq!(frame_info.frame_type, FrameType::KeyFrame);
        assert!(
            nal_units.contains(&big_idr_nal),
            "{profile:?}: first frame did not contain the complete initial IDR, got {report:?}"
        );
        assert!(
            report.bytes_received >= mux_buf.len() as u64,
            "{profile:?}: {report:?}"
        );
    }
}

#[tokio::test]
async fn rist_egress_unconfirmed_timeout_sets_cooldown() {
    use wire_codec::{ByteWriter, WireEncode};

    for profile in [RistProfile::Main, RistProfile::Simple] {
        let mut center = StreamCenter::new();
        let stop = CancellationToken::new();
        let c_stop = stop.clone();
        let handle = center.handle();
        let c_task = tokio::spawn(async move { center.run_until(c_stop.cancelled()).await });

        let srv = PreparedRistServer::bind(
            RistServerConfig {
                address: IpAddr::V4(Ipv4Addr::LOCALHOST),
                port: 0,
                profile,
                mode: RistServerMode::Egress,
                app: "live".into(),
                stream: "cooldown_test".into(),
                idle_timeout: Duration::from_millis(250),
                ..Default::default()
            },
            handle.clone(),
            AdmissionService::local_development(),
            None,
        )
        .await
        .unwrap();
        let dst = match profile {
            RistProfile::Main => srv.local_addr(),
            RistProfile::Simple => srv.rtcp_local_addr().unwrap(),
        };
        let srv_task = tokio::spawn(srv.run_until(stop.clone()));

        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let probe = match profile {
            RistProfile::Main => {
                let mut ka = BytesMut::new();
                rist_formats::GrePacket::keepalive(Bytes::from_static(
                    rist_formats::DEFAULT_KEEPALIVE_BODY,
                ))
                .encode(&mut ByteWriter::new(&mut ka))
                .unwrap();
                ka.freeze()
            }
            RistProfile::Simple => {
                let mut buf = BytesMut::new();
                let mut w = ByteWriter::new(&mut buf);
                let mut rr = rtp_formats::rtcp::receiver_report::RtcpReceiverReport::default();
                rr.sender_ssrc = 0x2222_3334;
                rr.encode(&mut w).unwrap();
                rtp_formats::rtcp::sdes::RtcpSourceDescriptionPacket::builder()
                    .cname(0x2222_3334, "unconfirmed".to_owned())
                    .unwrap()
                    .build()
                    .unwrap()
                    .encode(&mut w)
                    .unwrap();
                buf.freeze()
            }
        };

        // Initial probe receives a challenge.
        peer.send_to(&probe, dst).await.unwrap();
        let mut buf = [0u8; 2048];
        let (n, _) = timeout(Duration::from_secs(1), peer.recv_from(&mut buf))
            .await
            .expect("expected initial echo challenge")
            .unwrap();
        assert!(n > 0);

        // Let HANDSHAKE_CONFIRM_TIMEOUT (capped by idle_timeout = 250ms) fire without replying.
        tokio::time::sleep(Duration::from_millis(320)).await;

        // Immediately after timeout, the peer must be in cooldown (500ms) and get no challenge.
        peer.send_to(&probe, dst).await.unwrap();
        let cooldown_recv = timeout(Duration::from_millis(200), peer.recv_from(&mut buf)).await;
        assert!(
            cooldown_recv.is_err(),
            "{profile:?}: timed-out unconfirmed peer must be placed on cooldown"
        );

        // After the 500ms cooldown expires, the same peer can initiate a fresh challenge again.
        tokio::time::sleep(Duration::from_millis(400)).await;
        peer.send_to(&probe, dst).await.unwrap();
        let (n2, _) = timeout(Duration::from_secs(1), peer.recv_from(&mut buf))
            .await
            .expect("expected challenge after cooldown expired")
            .unwrap();
        assert!(n2 > 0);

        stop.cancel();
        let _ = srv_task.await;
        let _ = c_task.await;
    }
}

#[tokio::test]
async fn srt_push_wait_io_keeps_idle_session_alive_past_idle_timeout() {
    let mut center = StreamCenter::new();
    let stop = CancellationToken::new();
    let c_stop = stop.clone();
    let handle = center.handle();
    let c_task = tokio::spawn(async move { center.run_until(c_stop.cancelled()).await });

    let srv = PreparedSrtServer::bind(
        SrtServerConfig {
            address: IpAddr::V4(Ipv4Addr::LOCALHOST),
            port: 0,
            idle_timeout: Duration::from_millis(1200),
            latency_ms: 60,
            ..Default::default()
        },
        handle.clone(),
        AdmissionService::local_development(),
        None,
    )
    .await
    .unwrap();
    let port = srv.bound_port();
    let srv_task = tokio::spawn(srv.run_until(stop.clone()));

    let pub_url = SrtTargetUrl::parse(&format!(
        "srt://127.0.0.1:{port}?mode=caller&streamid=#!::r=live/idle_ka,m=publish&latency=60&timeout=2000"
    ))
    .unwrap();
    let mut push = SrtPushSession::connect(pub_url, SrtClientConfig::default())
        .await
        .unwrap();

    // Upstream stays completely idle longer than server idle_timeout (1.2s).
    let idle_end = tokio::time::Instant::now() + Duration::from_millis(1500);
    while tokio::time::Instant::now() < idle_end {
        tokio::select! {
            _ = tokio::time::sleep_until(idle_end) => break,
            ready = push.wait_io() => {
                ready.unwrap();
                push.drain_incoming().await.unwrap();
            }
        }
    }

    // Stream must still be alive in StreamCenter (not dropped by idle timeout).
    let sub = handle
        .subscribe(SubscribeRequest::current(
            PlayProtocol::SRT,
            StreamIdentifier::new("live".into(), "idle_ka".into()).unwrap(),
            PlaybackOptions::default(),
        ))
        .await;
    assert!(
        sub.is_ok(),
        "idle SRT push session must stay alive via keepalives"
    );
    if let Ok(s) = sub {
        let _ = s.close().await;
    }
    push.finish().await.unwrap();
    stop.cancel();
    let _ = srv_task.await;
    let _ = c_task.await;
}

#[tokio::test]
async fn rist_egress_recovers_lost_challenge_and_lost_reply_only_after_heartbeat() {
    use std::time::Instant;

    use rist_proto::{RistAction, RistSessionConfig, RistSessionEngine};
    use stream_center::{events::PublishRequest, stream_source::PublishProtocol};

    fn control(profile: RistProfile, actions: Vec<RistAction>) -> Bytes {
        assert_eq!(actions.len(), 1);
        match (profile, actions.into_iter().next().unwrap()) {
            (RistProfile::Simple, RistAction::SendRtcp(bytes))
            | (RistProfile::Main, RistAction::SendGre(bytes)) => bytes,
            _ => panic!("expected a single control datagram"),
        }
    }

    fn respond(peer: &mut RistSessionEngine, bytes: Bytes) -> Bytes {
        let now = Instant::now();
        let actions = match peer.profile() {
            RistProfile::Simple => peer.on_rtcp_datagram(bytes, now),
            RistProfile::Main => peer.on_gre_datagram(bytes, now),
        };
        control(peer.profile(), actions.unwrap())
    }

    async fn receive(socket: &UdpSocket, expected: SocketAddr) -> Bytes {
        let mut buf = [0; 2048];
        let (n, from) = timeout(Duration::from_secs(1), socket.recv_from(&mut buf))
            .await
            .expect("no egress challenge")
            .unwrap();
        assert_eq!(from, expected);
        Bytes::copy_from_slice(&buf[..n])
    }

    for profile in [RistProfile::Simple, RistProfile::Main] {
        for lose_reply in [false, true] {
            let mut center = StreamCenter::new();
            let handle = center.handle();
            let stop = CancellationToken::new();
            let c_stop = stop.clone();
            let c_task = tokio::spawn(async move { center.run_until(c_stop.cancelled()).await });
            let config = RistServerConfig {
                port: 0,
                profile,
                mode: RistServerMode::Egress,
                ..Default::default()
            };
            let stream = StreamIdentifier::new(config.app.clone(), config.stream.clone()).unwrap();
            let publication = handle
                .publish(PublishRequest::new(PublishProtocol::RIST, stream.clone()))
                .await
                .unwrap();
            let sockets = RistProxy::bind(config.address, profile).await;
            let socket = sockets.rtcp.as_ref().unwrap_or(&sockets.rtp_or_gre);
            let srv = PreparedRistServer::bind(
                config,
                handle.clone(),
                AdmissionService::local_development(),
                None,
            )
            .await
            .unwrap();
            let dst = srv.rtcp_local_addr().unwrap_or(srv.local_addr());
            let srv_task = tokio::spawn(srv.run_until(stop.clone()));

            let now = Instant::now();
            let mut peer = RistSessionEngine::new(RistSessionConfig::new(profile, 12), 1, now);
            let due = peer.next_deadline(now);
            tokio::time::sleep_until(due.into()).await;
            let heartbeat = control(profile, peer.poll(due).unwrap());
            socket.send_to(&heartbeat, dst).await.unwrap();
            let first = receive(socket, dst).await;
            if lose_reply {
                // Deliver the request to the real engine but discard its reply.
                let _lost = respond(&mut peer, first.clone());
            }
            // In the other case the request never reached the engine. No timer
            // may send another challenge or let either peer subscribe.
            let mut buf = [0; 2048];
            assert!(
                timeout(due.duration_since(now), socket.recv_from(&mut buf))
                    .await
                    .is_err()
            );
            assert_eq!(handle.describe(&stream).await.unwrap().subscriber_count, 0);
            let next = peer.next_deadline(Instant::now());
            let heartbeat = control(profile, peer.poll(next).unwrap());
            socket.send_to(&heartbeat, dst).await.unwrap();
            let retry = receive(socket, dst).await;
            assert!(retry == first, "{profile:?}: retry changed the challenge");
            assert_eq!(handle.describe(&stream).await.unwrap().subscriber_count, 0);
            let reply = respond(&mut peer, retry);
            socket.send_to(&reply, dst).await.unwrap();

            timeout(Duration::from_secs(1), async {
                loop {
                    let n = handle.describe(&stream).await.unwrap().subscriber_count;
                    if n > 0 {
                        assert_eq!(n, 1);
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("{profile:?} lose_reply={lose_reply}: no subscriber"));
            publication.close().await.unwrap();
            stop_interop_server(stop, srv_task, c_task).await;
        }
    }
}
