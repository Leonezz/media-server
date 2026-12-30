//! End-to-end integration tests for Issue #397:
//! 1. GB/T 28181 (UDP & RFC 4571 TCP PS-RTP) ingest, Digest auth, Catalog, PTZ, reconnect,
//!    clean BYE release, and multi-protocol playback (RTSP, HTTP-fMP4, HLS/CMAF, WHEP).
//! 2. VoIP narrowband/wideband audio (G.711 PCMU/PCMA, G.722 8 kHz RTP / 16 kHz PCM) and
//!    RFC 4733 `telephone-event` DTMF delivery across RTSP and WebRTC.
//! 3. RTSP IPv4 multicast shared broadcaster with two concurrent `SO_REUSEPORT` receivers,
//!    `local-development` denial, and clean TEARDOWN slot release.
//! 4. ONVIF WS-Discovery opt-in + `RelatesTo` validation, WS-Security `UsernameToken`,
//!    same-origin SSRF rejection, PTZ control, and RTSP media pull.

use std::{
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{Arc, Mutex},
    time::Duration,
};

use client_utils::{http::DefaultHttpBackend, sink::frame_channel};
use codec_common::{
    FrameType, MediaFrameTimestamp,
    audio::{
        AudioCodecCommon, AudioConfig, AudioFrameInfo, ChannelLayout, G711Config, G722Config,
        SampleFormat, SampleRate,
    },
    video::{VideoCodecCommon, VideoFrameInfo, VideoFrameUnit},
};
use gb28181_client::{Gb28181ClientConfig, Gb28181DeviceClient, Gb28181TargetUrl};
use gb28181_server::{Gb28181Server, Gb28181ServerConfig, GbMediaTransport};
use hls_client::client::HlsClient;
use http_server::server::HttpServer;
use httpfmp4_client::client::HttpFmp4Client;
use onvif_client::{
    DiscoveryOptions, OnvifClient, OnvifClientConfig, OnvifClientError, discover_onvif_devices,
};
use onvif_formats::{ProbeMatch, ProbeMatchesDocument};
use rtp_formats::codec::telephone_event::{
    DtmfDigit, DtmfToneEvent, RtpDtmfPacketizer, RtpDtmfSequencer,
};
use rtsp_client::{
    client::{RtspClient, RtspClientConfig},
    engine::RtspTransportPreference,
};
use rtsp_server::{multicast::RtspMulticastConfig, server::RtspServer};
use server_utils::auth::{
    AccessPolicy, AdmissionService, Approval, AuthError, AuthFuture, AuthRequest, Authenticator,
    Decision, Identity, PolicyInput, Subject,
};
use sip_formats::{GbDeviceId, GbPtzAction, GbPtzCommand};
use stream_center::{
    events::PublishRequest, gop::MediaFrame, stream_center::StreamCenter,
    stream_source::PublishProtocol,
};
use stream_types::StreamIdentifier;
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, UdpSocket},
    sync::mpsc,
};
use tokio_util::bytes::Bytes;
use tokio_util::sync::CancellationToken;
use url::Url;
use webrtc_client::client::WebRtcClient;
use webrtc_server::{config::WebRtcServerConfig, server::WebRtcServer};

#[path = "../../servers/utils/tests/support/services.rs"]
mod services_owner;
use services_owner::ServiceTasks;

#[path = "common/h264.rs"]
mod h264_fixture;

#[derive(Debug)]
struct TestAllowAll;

impl Authenticator for TestAllowAll {
    fn authenticate<'a>(&'a self, _request: &'a AuthRequest<'_>) -> AuthFuture<'a> {
        Box::pin(async move {
            Ok(Identity {
                subject: Subject::Internal("e2e-test".into()),
                expires_at: None,
            })
        })
    }
}

impl AccessPolicy for TestAllowAll {
    fn evaluate(&self, _input: PolicyInput<'_>) -> Result<Decision, AuthError> {
        Ok(Decision::Allow(Approval::default()))
    }
}

fn allow_all_admission() -> AdmissionService {
    AdmissionService::new(Arc::new(TestAllowAll), Arc::new(TestAllowAll))
}

fn spawn_h264_g711_sender(
    tx: mpsc::Sender<MediaFrame>,
    cancel: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let (_, _, idr, non_idr, vcfg) = h264_fixture::make_test_video_config();
        let _ = tx
            .send(MediaFrame::VideoConfig {
                timestamp_nano: 0,
                config: Box::new(vcfg),
                layer_id: None,
            })
            .await;
        let _ = tx
            .send(MediaFrame::audio_config(0, AudioConfig::G711(G711Config::pcma())).unwrap())
            .await;
        let mut idx = 0u64;
        while !cancel.is_cancelled() {
            let ts_ns = idx * 40_000_000;
            let (ftype, nalu) = if idx.is_multiple_of(5) {
                (FrameType::KeyFrame, idr.clone())
            } else {
                (FrameType::CodedFrames, non_idr.clone())
            };
            if tx
                .send(MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(
                        VideoCodecCommon::AVC,
                        ftype,
                        MediaFrameTimestamp::with_timestamp_nano(ts_ns),
                    ),
                    payload: VideoFrameUnit::H264 {
                        nal_units: vec![nalu],
                    },
                })
                .await
                .is_err()
            {
                break;
            }
            if tx
                .send(MediaFrame::Audio {
                    frame_info: AudioFrameInfo::new(
                        AudioCodecCommon::G711ALawLogarithmicPCM,
                        FrameType::CodedFrames,
                        SampleRate::Hz8000,
                        SampleFormat::U8,
                        ChannelLayout::Mono,
                        ts_ns,
                    ),
                    payload: Bytes::from(vec![0xD5u8; 320]),
                })
                .await
                .is_err()
            {
                break;
            }
            idx += 1;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
}

async fn run_gb28181_scenario(sip_ip: IpAddr, transport: GbMediaTransport, use_tcp_sip: bool) {
    assert!(sip_ip.is_loopback());
    let center = StreamCenter::new();
    let tx = center.handle();
    let mut tasks = ServiceTasks::new(center);
    let auth = allow_all_admission();

    let webrtc = WebRtcServer::new(
        WebRtcServerConfig {
            address: "127.0.0.1".parse().unwrap(),
            port: 0,
            candidate_ips: "127.0.0.1".parse().unwrap(),
            ice_tcp: webrtc_server::config::IceTcp::Disabled,
            ..Default::default()
        },
        tx.clone(),
    )
    .prepare()
    .await
    .unwrap();
    let signaling = webrtc.signaling();
    tasks.start(|stop| webrtc.run_until(stop));

    let http_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let http_port = http_listener.local_addr().unwrap().port();
    let http_srv =
        HttpServer::try_new(http_listener, tx.clone(), Some(signaling), auth.clone()).unwrap();
    tasks.start(|stop| http_srv.run_until(stop));

    let rtsp_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let rtsp_port = rtsp_listener.local_addr().unwrap().port();
    let rtsp_srv = RtspServer::new(rtsp_listener, tx.clone(), auth.clone());
    tasks.start(|stop| rtsp_srv.run_until(stop));

    let server_id = GbDeviceId::try_new("34020000002000000001").unwrap();
    let device_id = GbDeviceId::try_new("34020000001180000001").unwrap();
    let channel_id = GbDeviceId::try_new("34020000001320000001").unwrap();
    let gb_cfg = Gb28181ServerConfig {
        address: sip_ip,
        sip_port: 0,
        server_id: server_id.clone(),
        domain: "3402000000".to_owned(),
        realm: "3402000000".to_owned(),
        shared_password: Some("gb-secret".to_owned()),
        auto_invite_channels: true,
        preferred_media_transport: transport,
        ..Default::default()
    };
    let hub = observability::ObservabilityHub::with_defaults();
    let gb = Gb28181Server::new(gb_cfg, tx.clone(), auth)
        .with_observability(hub.clone())
        .prepare()
        .await
        .unwrap();
    let sip_addr = SocketAddr::new(sip_ip, gb.bound_sip_port());
    let ctrl = gb.control_handle();
    tasks.start(|stop| gb.run_until(stop));

    let sip_proto_str = if use_tcp_sip { "tcp" } else { "udp" };
    let target = Gb28181TargetUrl::parse(&format!(
        "sip://{device_id}:gb-secret@{sip_addr}/{server_id}?transport={sip_proto_str}&channel={channel_id}"
    ))
    .unwrap();
    assert_eq!(target.server_addr, sip_addr);
    let (ptz_tx, mut ptz_rx) = mpsc::channel(4);
    let mut client_cfg = Gb28181ClientConfig::from_target(&target, "gb-secret".to_owned());
    client_cfg.ptz_tx = Some(ptz_tx);

    let (frame_tx, frame_rx) = mpsc::channel(32);
    let sender_stop = CancellationToken::new();
    let _sender = spawn_h264_g711_sender(frame_tx, sender_stop.clone());
    let dev_stop = CancellationToken::new();
    let dev_stop_clone = dev_stop.clone();
    let dev_handle = tokio::spawn(async move {
        Gb28181DeviceClient::new(client_cfg)
            .run(frame_rx, dev_stop_clone)
            .await
    });

    // Wait for registration and auto-invite publication into StreamCenter.
    let stream_name = format!("{device_id}_{channel_id}");
    let stream_id = StreamIdentifier::new("gb28181".to_owned(), stream_name.clone()).unwrap();
    let mut sub = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(devs) = ctrl.list_devices().await
                && !devs.is_empty()
                && let Ok(sub) = tx
                    .subscribe(stream_center::events::SubscribeRequest::current(
                        stream_center::stream_source::PlayProtocol::RTSP,
                        stream_id.clone(),
                        stream_types::PlaybackOptions::default(),
                    ))
                    .await
            {
                break sub;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("GB/T 28181 stream should become live");

    // Verify PTZ command flows end-to-end.
    let expected_ptz = GbPtzCommand::try_new(1, GbPtzAction::PanRight { speed: 16 }).unwrap();
    ctrl.send_ptz(device_id.clone(), channel_id.clone(), expected_ptz)
        .await
        .unwrap();
    let observed_ptz = tokio::time::timeout(Duration::from_secs(3), ptz_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(observed_ptz, expected_ptz);

    // Wait for at least one video frame through StreamCenter.
    let got_video = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(Some(frame)) = sub.recv().await
                && frame.is_video()
            {
                return true;
            }
        }
    })
    .await
    .unwrap();
    let rows = hub.list_nodes(Some("gb28181_session"), false);
    assert_eq!(rows.len(), 1);
    let node = &rows[0];
    assert_eq!(node.snapshot["stream_id"], stream_id.to_string());
    assert_eq!(
        node.snapshot["publication_id"],
        sub.publication().id.to_string()
    );
    assert_eq!(node.snapshot["established"], true);
    assert_eq!(node.snapshot["role"], "publish");
    assert!(!node.meta.key.is_empty());
    let detail = hub
        .get_node(Some("gb28181_session"), &node.meta.key, false)
        .unwrap();
    assert!(
        detail
            .recent_events
            .iter()
            .any(|event| event.kind == "gb28181.dialog_established")
    );
    assert!(!node.snapshot.to_string().contains("gb-secret"));
    assert!(got_video);
    let first_publication = sub.publication().clone();
    sub.close().await.unwrap();

    // Pull via RTSP, HTTP-fMP4, HLS/CMAF, and WHEP.
    let (mut rtsp_sink, mut rtsp_rx) = frame_channel(32);
    let rtsp_url = format!("rtsp://127.0.0.1:{rtsp_port}/gb28181/{stream_name}");
    let rtsp_pull = tokio::spawn(async move {
        if let Err(e) = RtspClient::default()
            .pull(&rtsp_url, &mut rtsp_sink, None)
            .await
        {
            eprintln!("RTSP pull error: {e}");
        }
    });
    let f = tokio::time::timeout(Duration::from_secs(5), rtsp_rx.recv())
        .await
        .unwrap();
    assert!(f.is_ok(), "RTSP pull should receive GB/T 28181 frame");
    rtsp_pull.abort();

    let (mut fmp4_sink, mut fmp4_rx) = frame_channel(32);
    let fmp4_url = Url::parse(&format!(
        "http://127.0.0.1:{http_port}/fmp4/v1/gb28181/{stream_name}.mp4?tracks=video"
    ))
    .unwrap();
    let fmp4_pull = tokio::spawn(async move {
        if let Err(e) = HttpFmp4Client::<DefaultHttpBackend>::default()
            .pull(&fmp4_url, &mut fmp4_sink, None)
            .await
        {
            eprintln!("HTTP-fMP4 pull error: {e}");
        }
    });
    let f2 = tokio::time::timeout(Duration::from_secs(5), fmp4_rx.recv())
        .await
        .unwrap();
    assert!(f2.is_ok(), "HTTP-fMP4 pull should receive GB/T 28181 frame");
    fmp4_pull.abort();

    let (mut hls_sink, mut hls_rx) = frame_channel(32);
    let hls_url = Url::parse(&format!(
        "http://127.0.0.1:{http_port}/hls/v1/gb28181/{stream_name}/index.m3u8?tracks=video"
    ))
    .unwrap();
    let hls_pull = tokio::spawn(async move {
        if let Err(e) = HlsClient::<DefaultHttpBackend>::default()
            .pull(&hls_url, &mut hls_sink, None)
            .await
        {
            eprintln!("HLS pull error: {e}");
        }
    });
    let f3 = tokio::time::timeout(Duration::from_secs(8), hls_rx.recv())
        .await
        .unwrap();
    assert!(f3.is_ok(), "HLS pull should receive GB/T 28181 frame");
    hls_pull.abort();

    let (whep_tx, mut whep_rx) = mpsc::channel(32);
    let whep_url = format!("http://127.0.0.1:{http_port}/webrtc/v1/whep/gb28181/{stream_name}");
    let whep_pull = tokio::spawn(async move {
        if let Err(e) = WebRtcClient::default().pull(&whep_url, whep_tx, None).await {
            eprintln!("WHEP pull error: {e}");
        }
    });
    let f4 = tokio::time::timeout(Duration::from_secs(6), whep_rx.recv())
        .await
        .unwrap();
    assert!(f4.is_some(), "WHEP pull should receive GB/T 28181 frame");
    whep_pull.abort();

    // Reconnect / re-invite same channel replaces prior generation cleanly.
    let re_info = ctrl
        .invite_live(device_id, channel_id, Some(transport))
        .await
        .unwrap();
    let mut renewed = tx
        .subscribe(stream_center::events::SubscribeRequest::current(
            stream_center::stream_source::PlayProtocol::RTSP,
            stream_id,
            stream_types::PlaybackOptions::default(),
        ))
        .await
        .unwrap();
    assert_ne!(renewed.publication(), &first_publication);
    tokio::time::timeout(Duration::from_secs(5), async {
        while let Some(frame) = renewed.recv().await.unwrap() {
            if frame.is_video_key_frame() {
                return;
            }
        }
        panic!("replacement publication closed before delivering a keyframe");
    })
    .await
    .expect("the re-invited device must keep sending video");
    renewed.close().await.unwrap();
    ctrl.stop_live(re_info.call_id).await.unwrap();
    let archived = hub
        .get_node(Some("gb28181_session"), &node.meta.key, true)
        .unwrap();
    assert_eq!(archived.meta.instance_id, node.meta.instance_id);
    assert_eq!(archived.snapshot["established"], true);
    assert!(matches!(
        archived.lifecycle,
        observability::NodeLifecycle::Closed { .. }
    ));

    sender_stop.cancel();
    dev_stop.cancel();
    let _ = tokio::time::timeout(Duration::from_secs(3), dev_handle).await;
    tasks.shutdown().await;
}

#[tokio::test]
async fn gb28181_udp_and_tcp_ps_rtp_ingest_ptz_reconnect_and_multi_protocol_playback() {
    let ip = IpAddr::V4(Ipv4Addr::LOCALHOST);
    run_gb28181_scenario(ip, GbMediaTransport::Udp, false).await;
    run_gb28181_scenario(ip, GbMediaTransport::TcpPassive, true).await;
    run_gb28181_scenario(ip, GbMediaTransport::TcpActive, true).await;
}

#[tokio::test]
async fn gb28181_ipv6_signaling_and_media_reach_ipv4_playback_clients() {
    let ip = IpAddr::V6(Ipv6Addr::LOCALHOST);
    run_gb28181_scenario(ip, GbMediaTransport::Udp, false).await;
    run_gb28181_scenario(ip, GbMediaTransport::TcpPassive, true).await;
    run_gb28181_scenario(ip, GbMediaTransport::TcpActive, true).await;
}

#[tokio::test]
async fn voip_g711_g722_and_rfc4733_dtmf_rtsp_and_webrtc_e2e() {
    let center = StreamCenter::new();
    let tx = center.handle();
    let mut tasks = ServiceTasks::new(center);
    let auth = allow_all_admission();

    let rtsp_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let rtsp_port = rtsp_listener.local_addr().unwrap().port();
    tasks.start(|stop| RtspServer::new(rtsp_listener, tx.clone(), auth.clone()).run_until(stop));

    let webrtc = WebRtcServer::new(
        WebRtcServerConfig {
            address: "127.0.0.1".parse().unwrap(),
            port: 0,
            candidate_ips: "127.0.0.1".parse().unwrap(),
            ice_tcp: webrtc_server::config::IceTcp::Disabled,
            ..Default::default()
        },
        tx.clone(),
    )
    .prepare()
    .await
    .unwrap();
    let signaling = webrtc.signaling();
    tasks.start(|stop| webrtc.run_until(stop));

    let http_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let http_port = http_listener.local_addr().unwrap().port();
    let http = HttpServer::try_new(http_listener, tx.clone(), Some(signaling), auth).unwrap();
    tasks.start(|stop| http.run_until(stop));

    // Publication and the first usable audio frame are separate facts. Do
    // not race DESCRIBE against ANNOUNCE on a loaded machine.
    let audio_subscription = |name: &str, protocol| {
        let center = tx.clone();
        let stream = StreamIdentifier::new("voip".to_owned(), name.to_owned()).unwrap();
        async move {
            tokio::time::timeout(Duration::from_secs(4), async {
                let mut sub = center
                    .subscribe_when_published(
                        stream_center::events::SubscribeRequest::current(
                            protocol,
                            stream,
                            stream_types::PlaybackOptions::default(),
                        ),
                        &CancellationToken::new(),
                    )
                    .await
                    .unwrap()
                    .unwrap();
                loop {
                    match sub.recv().await {
                        Ok(Some(MediaFrame::Audio { .. })) => return sub,
                        Ok(Some(_)) => {}
                        other => panic!("unexpected VoIP audio wait result: {other:?}"),
                    }
                }
            })
            .await
            .expect("VoIP publisher must deliver its first audio sample")
        }
    };

    for (name, cfg, codec_id, sample_rate, payload_bytes) in [
        (
            "pcmu",
            AudioConfig::G711(G711Config::pcmu()),
            AudioCodecCommon::G711MULawLogarithmicPCM,
            SampleRate::Hz8000,
            vec![0xFFu8; 160],
        ),
        (
            "pcma",
            AudioConfig::G711(G711Config::pcma()),
            AudioCodecCommon::G711ALawLogarithmicPCM,
            SampleRate::Hz8000,
            vec![0xD5u8; 160],
        ),
        (
            "g722",
            AudioConfig::G722(G722Config::default()),
            AudioCodecCommon::G722,
            SampleRate::Hz16000,
            vec![0x55u8; 160],
        ),
    ] {
        let rtsp_url = format!("rtsp://127.0.0.1:{rtsp_port}/voip/{name}");
        let (ptx, mut prx) = mpsc::channel(32);
        let push_url = rtsp_url.clone();
        let push_task = tokio::spawn(async move {
            if let Err(e) = RtspClient::default().push(&push_url, &mut prx, None).await {
                eprintln!("VoIP RTSP push error for {name}: {e}");
            }
        });
        let feed_stop = CancellationToken::new();
        let feed_stop_c = feed_stop.clone();
        let feed_tx = ptx.clone();
        let feed_bytes = Bytes::from(payload_bytes);
        let feed_task = tokio::spawn(async move {
            let _ = feed_tx
                .send(MediaFrame::audio_config(0, cfg).unwrap())
                .await;
            let mut i = 0u64;
            while !feed_stop_c.is_cancelled() {
                if feed_tx
                    .send(MediaFrame::Audio {
                        frame_info: AudioFrameInfo::new(
                            codec_id,
                            FrameType::CodedFrames,
                            sample_rate,
                            SampleFormat::S16,
                            ChannelLayout::Mono,
                            i * 20_000_000,
                        ),
                        payload: feed_bytes.clone(),
                    })
                    .await
                    .is_err()
                {
                    break;
                }
                i += 1;
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        });
        audio_subscription(name, stream_center::stream_source::PlayProtocol::RTSP)
            .await
            .close()
            .await
            .unwrap();
        assert!(
            !push_task.is_finished(),
            "RTSP push ended before {name} was ready"
        );

        let (mut rsink, mut rrx) = frame_channel(16);
        let rurl = rtsp_url.clone();
        let rpull = tokio::spawn(async move {
            if let Err(e) = RtspClient::default().pull(&rurl, &mut rsink, None).await {
                eprintln!("VoIP RTSP pull error for {name}: {e}");
            }
        });
        let rtsp_pts = tokio::time::timeout(Duration::from_secs(4), async {
            let mut pts = Vec::new();
            while pts.len() < 12 {
                match rrx.recv().await {
                    Ok(seq_frame) => {
                        if let MediaFrame::Audio { frame_info, .. } = seq_frame.frame {
                            assert_eq!(frame_info.codec_id, codec_id);
                            pts.push(frame_info.timestamp_nano);
                        }
                    }
                    Err(_) => break,
                }
            }
            pts
        })
        .await
        .unwrap();
        assert!(
            rtsp_pts.len() >= 10,
            "RTSP pull expected >= 10 frames for {name}, got {}",
            rtsp_pts.len()
        );
        for w in rtsp_pts.windows(2) {
            assert_eq!(
                w[1].saturating_sub(w[0]),
                20_000_000,
                "RTSP {name} PTS step must be strictly 20 ms, got {rtsp_pts:?}"
            );
        }
        rpull.abort();

        let (wsink, mut wrx) = mpsc::channel(32);
        let wurl = format!("http://127.0.0.1:{http_port}/webrtc/v1/whep/voip/{name}");
        let wpull = tokio::spawn(async move {
            if let Err(e) = WebRtcClient::default().pull(&wurl, wsink, None).await {
                eprintln!("VoIP WHEP pull error for {name}: {e}");
            }
        });
        let whep_pts = tokio::time::timeout(Duration::from_secs(5), async {
            let mut pts = Vec::new();
            while pts.len() < 12 {
                match wrx.recv().await {
                    Some(MediaFrame::Audio { frame_info, .. }) => {
                        assert_eq!(frame_info.codec_id, codec_id);
                        pts.push(frame_info.timestamp_nano);
                    }
                    Some(_) => {}
                    None => break,
                }
            }
            pts
        })
        .await
        .unwrap();
        assert!(
            whep_pts.len() >= 10,
            "WHEP pull expected >= 10 frames for {name}, got {}",
            whep_pts.len()
        );
        for w in whep_pts.windows(2) {
            assert_eq!(
                w[1].saturating_sub(w[0]),
                20_000_000,
                "WHEP {name} PTS step must be strictly 20 ms, got {whep_pts:?}"
            );
        }
        wpull.abort();
        feed_stop.cancel();
        let _ = feed_task.await;
        drop(ptx);
        let _ = tokio::time::timeout(Duration::from_secs(2), push_task).await;
    }

    // Verify RFC 4733 telephone-event DTMF flows end-to-end across WebRTC WHIP -> StreamCenter ->
    // a direct subscriber, RTSP Play and WHEP.
    let (whip_tx, whip_rx) = mpsc::channel(32);
    let whip_url = format!("http://127.0.0.1:{http_port}/webrtc/v1/whip/voip/dtmf");
    let whip_task = tokio::spawn(async move {
        if let Err(e) = WebRtcClient::default().push(&whip_url, whip_rx, None).await {
            eprintln!("DTMF WHIP push error: {e}");
        }
    });
    whip_tx
        .send(MediaFrame::audio_config(0, AudioConfig::G711(G711Config::pcmu())).unwrap())
        .await
        .unwrap();
    for i in 0..5u64 {
        whip_tx
            .send(MediaFrame::Audio {
                frame_info: AudioFrameInfo::new(
                    AudioCodecCommon::G711MULawLogarithmicPCM,
                    FrameType::CodedFrames,
                    SampleRate::Hz8000,
                    SampleFormat::S16,
                    ChannelLayout::Mono,
                    i * 20_000_000,
                ),
                payload: Bytes::from(vec![0xFFu8; 160]),
            })
            .await
            .unwrap();
    }
    // Keep sending live audio until the server receives the first SRTP audio frame (DTLS ready),
    // then emit RFC 4733 DTMF digit 5 metadata and assert it arrives via StreamCenter and RTSP Play.
    let dtmf_feed_stop = CancellationToken::new();
    let dtmf_feed_stop_c = dtmf_feed_stop.clone();
    let dtmf_audio_tx = whip_tx.clone();
    let dtmf_feed = tokio::spawn(async move {
        let mut i = 5u64;
        while !dtmf_feed_stop_c.is_cancelled() {
            if dtmf_audio_tx
                .send(MediaFrame::Audio {
                    frame_info: AudioFrameInfo::new(
                        AudioCodecCommon::G711MULawLogarithmicPCM,
                        FrameType::CodedFrames,
                        SampleRate::Hz8000,
                        SampleFormat::S16,
                        ChannelLayout::Mono,
                        i * 20_000_000,
                    ),
                    payload: Bytes::from(vec![0xFFu8; 160]),
                })
                .await
                .is_err()
            {
                break;
            }
            i += 1;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        i
    });
    let mut sub_dtmf =
        audio_subscription("dtmf", stream_center::stream_source::PlayProtocol::WebRTC).await;

    let (mut rtsp_dtmf_sink, mut rtsp_dtmf_rx) = frame_channel(32);
    let rtsp_dtmf_url = format!("rtsp://127.0.0.1:{rtsp_port}/voip/dtmf");
    let rtsp_dtmf_pull = tokio::spawn(async move {
        if let Err(e) = RtspClient::default()
            .pull(&rtsp_dtmf_url, &mut rtsp_dtmf_sink, None)
            .await
        {
            eprintln!("DTMF RTSP pull error: {e}");
        }
    });
    // Wait until RTSP Play is actively receiving audio so DTMF is not sent before PLAY setup completes.
    tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            match rtsp_dtmf_rx.recv().await {
                Ok(seq) if matches!(seq.frame, MediaFrame::Audio { .. }) => break,
                Ok(_) => {}
                Err(e) => panic!("RTSP DTMF pull closed before audio: {e}"),
            }
        }
    })
    .await
    .expect("RTSP Play must receive audio before sending DTMF");

    let (whep_sink, mut whep_rx) = mpsc::channel(32);
    let whep_url = format!("http://127.0.0.1:{http_port}/webrtc/v1/whep/voip/dtmf");
    let whep_pull = tokio::spawn(async move {
        WebRtcClient::default()
            .pull(&whep_url, whep_sink, None)
            .await
    });
    tokio::time::timeout(Duration::from_secs(4), async {
        while let Some(frame) = whep_rx.recv().await {
            if matches!(frame, MediaFrame::Audio { .. }) {
                return;
            }
        }
        panic!("WHEP closed before audio");
    })
    .await
    .expect("WHEP must receive audio before sending DTMF");

    // Report a completed long tone as one metadata frame, spanning a full
    // RFC 4733 segment plus one more 20 ms report. Start on the current
    // audio timeline, independently of how long the three handshakes took.
    dtmf_feed_stop.cancel();
    let next_audio = dtmf_feed.await.unwrap();
    let expected = stream_center::metadata::DtmfEventInfo {
        event: DtmfDigit::D5.code(),
        volume_dbm0: 10,
        duration_ticks: u32::from(u16::MAX) + 160,
        clock_rate: 8_000,
        end: true,
    };
    whip_tx
        .send(MediaFrame::Metadata {
            timestamp_nano: next_audio * 20_000_000,
            metadata: Box::new(stream_center::metadata::StreamMetadata {
                dtmf: Some(expected),
                ..Default::default()
            }),
        })
        .await
        .unwrap();
    let got_dtmf = tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            match sub_dtmf.recv().await {
                Ok(Some(MediaFrame::Metadata { metadata, .. }))
                    if metadata.dtmf == Some(expected) =>
                {
                    return true;
                }
                Ok(Some(_)) => {}
                _ => return false,
            }
        }
    })
    .await
    .unwrap();
    assert!(
        got_dtmf,
        "expected end-to-end DTMF digit 5 metadata on WHIP ingest"
    );
    let got_rtsp_dtmf = tokio::time::timeout(Duration::from_secs(4), async {
        loop {
            match rtsp_dtmf_rx.recv().await {
                Ok(seq) => {
                    if let MediaFrame::Metadata { metadata, .. } = seq.frame
                        && metadata.dtmf == Some(expected)
                    {
                        return true;
                    }
                }
                Err(_) => return false,
            }
        }
    })
    .await
    .unwrap();
    assert!(
        got_rtsp_dtmf,
        "expected end-to-end DTMF digit 5 metadata over RTSP Play -> rtsp-client"
    );
    tokio::time::timeout(Duration::from_secs(4), async {
        while let Some(frame) = whep_rx.recv().await {
            if let MediaFrame::Metadata { metadata, .. } = frame
                && let Some(tone) = metadata.dtmf
            {
                assert_eq!(tone, expected);
                return;
            }
        }
        panic!("WHEP closed before the tone");
    })
    .await
    .expect("WHEP did not deliver the complete segmented tone");
    whep_pull.abort();
    rtsp_dtmf_pull.abort();
    sub_dtmf.close().await.unwrap();
    drop(whip_tx);
    let _ = tokio::time::timeout(Duration::from_secs(2), whip_task).await;

    // Verify RFC 4733 telephone-event packetization & edge-triggered DTMF metadata emission.
    let mut pktzr = RtpDtmfPacketizer::new(0x1234_5678, 101.try_into().unwrap(), 1);
    let pkts = pktzr
        .packetize_tone(
            DtmfToneEvent {
                rtp_timestamp: 1000,
                clock_rate: 8_000,
                event: DtmfDigit::D5.code(),
                volume_dbm0: 10,
                duration_ticks: 1600,
                end: true,
            },
            160,
            12,
        )
        .unwrap();
    assert!(pkts.len() >= 2);
    let mut seq = RtpDtmfSequencer::new(8_000);
    let mut events = Vec::new();
    for p in pkts {
        if let Some(ev) = seq.push(&p).unwrap() {
            events.push(ev);
        }
    }
    assert!(
        events.iter().any(|e| e.event == 5 && e.end),
        "expected completed DTMF digit 5 event"
    );
    tasks.shutdown().await;
}

#[tokio::test]
async fn rtsp_udp_ip_multicast_shared_broadcaster_auth_and_teardown() {
    let center = StreamCenter::new();
    let tx = center.handle();
    let mut tasks = ServiceTasks::new(center);

    // Verify local-development mode strictly denies multicast output.
    let denied_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let denied_srv = RtspServer::new(
        denied_listener,
        tx.clone(),
        server_utils::auth::AdmissionService::local_development(),
    )
    .with_multicast(RtspMulticastConfig::loopback_test(
        Ipv4Addr::new(239, 255, 44, 1),
        26_000,
    ));
    let denied_err = denied_srv.run_until(CancellationToken::new()).await;
    assert!(
        denied_err.is_err(),
        "local-development must forbid multicast"
    );

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let rtsp_port = listener.local_addr().unwrap().port();
    let srv = RtspServer::new(listener, tx.clone(), allow_all_admission()).with_multicast(
        RtspMulticastConfig::loopback_test(Ipv4Addr::new(239, 255, 44, 1), 26_000),
    );
    tasks.start(|stop| srv.run_until(stop));

    let stream_id = StreamIdentifier::new("live".to_owned(), "mcast".to_owned()).unwrap();
    let publication = tx
        .publish(PublishRequest::new(PublishProtocol::RTMP, stream_id))
        .await
        .unwrap();
    let (_, _, idr, non_idr, vcfg) = h264_fixture::make_test_video_config();
    publication
        .send(MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(vcfg),
            layer_id: None,
        })
        .await
        .unwrap();
    publication
        .send(MediaFrame::audio_config(0, AudioConfig::G711(G711Config::pcma())).unwrap())
        .await
        .unwrap();
    let pub_stop = CancellationToken::new();
    let pub_stop_clone = pub_stop.clone();
    let pub_task = tokio::spawn(async move {
        let mut idx = 0u64;
        while !pub_stop_clone.is_cancelled() {
            let ts_ns = idx * 40_000_000;
            let (ft, nal) = if idx.is_multiple_of(5) {
                (FrameType::KeyFrame, idr.clone())
            } else {
                (FrameType::CodedFrames, non_idr.clone())
            };
            if publication
                .send(MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(
                        VideoCodecCommon::AVC,
                        ft,
                        MediaFrameTimestamp::with_timestamp_nano(ts_ns),
                    ),
                    payload: VideoFrameUnit::H264 {
                        nal_units: vec![nal],
                    },
                })
                .await
                .is_err()
            {
                break;
            }
            if publication
                .send(MediaFrame::Audio {
                    frame_info: AudioFrameInfo::new(
                        AudioCodecCommon::G711ALawLogarithmicPCM,
                        FrameType::CodedFrames,
                        SampleRate::Hz8000,
                        SampleFormat::U8,
                        ChannelLayout::Mono,
                        ts_ns,
                    ),
                    payload: Bytes::from(vec![0xD5u8; 320]),
                })
                .await
                .is_err()
            {
                break;
            }
            idx += 1;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let _ = publication.close().await;
    });

    let make_client = || {
        let mut cfg = RtspClientConfig {
            multicast_interface: Ipv4Addr::LOCALHOST,
            ..Default::default()
        };
        cfg.engine.transport = RtspTransportPreference::UdpMulticast;
        RtspClient::new(cfg)
    };
    let url = format!("rtsp://127.0.0.1:{rtsp_port}/live/mcast");
    let (mut s1, mut r1) = frame_channel(32);
    let (mut s2, mut r2) = frame_channel(32);
    let (c1_tx, mut c1_rx) = mpsc::channel(4);
    let (c2_tx, mut c2_rx) = mpsc::channel(4);
    let u1 = url.clone();
    let u2 = url.clone();
    let t1 = tokio::spawn(async move { make_client().pull(&u1, &mut s1, Some(&mut c1_rx)).await });
    let t2 = tokio::spawn(async move { make_client().pull(&u2, &mut s2, Some(&mut c2_rx)).await });

    let got1 = tokio::time::timeout(Duration::from_secs(5), r1.recv())
        .await
        .unwrap();
    let got2 = tokio::time::timeout(Duration::from_secs(5), r2.recv())
        .await
        .unwrap();
    assert!(
        got1.is_ok() && got2.is_ok(),
        "both multicast clients must receive media"
    );

    c1_tx
        .send(client_utils::sink::ClientControl::Stop)
        .await
        .unwrap();
    c2_tx
        .send(client_utils::sink::ClientControl::Stop)
        .await
        .unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(3), t1).await;
    let _ = tokio::time::timeout(Duration::from_secs(3), t2).await;

    pub_stop.cancel();
    let _ = pub_task.await;
    tasks.shutdown().await;
}

#[tokio::test]
async fn rtsp_multicast_unauthenticated_play_preserves_lease_for_retry() {
    #[derive(Debug)]
    struct RequireTokenOnPlay;

    impl Authenticator for RequireTokenOnPlay {
        fn authenticate<'a>(&'a self, req: &'a AuthRequest<'_>) -> AuthFuture<'a> {
            Box::pin(async move {
                let is_play = req
                    .rtsp
                    .is_some_and(|line| line.method.eq_ignore_ascii_case("PLAY"));
                if is_play {
                    let ok = matches!(
                        req.credential,
                        server_utils::auth::AuthCredential::Bearer(tok) if tok == "valid-token"
                    );
                    if !ok {
                        return Err(AuthError::unauthorized("missing play token"));
                    }
                }
                Ok(Identity {
                    subject: Subject::Internal("mcast-user".into()),
                    expires_at: None,
                })
            })
        }
    }

    impl AccessPolicy for RequireTokenOnPlay {
        fn evaluate(&self, _input: PolicyInput<'_>) -> Result<Decision, AuthError> {
            Ok(Decision::Allow(Approval::default()))
        }
    }

    let center = StreamCenter::new();
    let tx = center.handle();
    let mut tasks = ServiceTasks::new(center);
    let auth = AdmissionService::new(Arc::new(RequireTokenOnPlay), Arc::new(RequireTokenOnPlay));

    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let rtsp_port = listener.local_addr().unwrap().port();
    let group_base = Ipv4Addr::new(239, 255, 46, 1);
    let srv = RtspServer::new(listener, tx.clone(), auth)
        .with_multicast(RtspMulticastConfig::loopback_test(group_base, 28_000));
    tasks.start(|stop| srv.run_until(stop));

    let stream_id = StreamIdentifier::new("live".to_owned(), "mcast_auth".to_owned()).unwrap();
    let publication = tx
        .publish(PublishRequest::new(PublishProtocol::RTMP, stream_id))
        .await
        .unwrap();
    publication
        .send(MediaFrame::audio_config(0, AudioConfig::G711(G711Config::pcma())).unwrap())
        .await
        .unwrap();
    let pub_stop = CancellationToken::new();
    let pub_stop_c = pub_stop.clone();
    let pub_task = tokio::spawn(async move {
        let mut idx = 0u64;
        while !pub_stop_c.is_cancelled() {
            if publication
                .send(MediaFrame::Audio {
                    frame_info: AudioFrameInfo::new(
                        AudioCodecCommon::G711ALawLogarithmicPCM,
                        FrameType::CodedFrames,
                        SampleRate::Hz8000,
                        SampleFormat::U8,
                        ChannelLayout::Mono,
                        idx * 40_000_000,
                    ),
                    payload: Bytes::from(vec![0xD5u8; 320]),
                })
                .await
                .is_err()
            {
                break;
            }
            idx += 1;
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let _ = publication.close().await;
    });

    async fn send_rtsp(stream: &mut tokio::net::TcpStream, req: &str) -> String {
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut buf = vec![0u8; 8192];
        let mut out = Vec::new();
        loop {
            let n = tokio::time::timeout(Duration::from_secs(3), stream.read(&mut buf))
                .await
                .expect("RTSP response timeout")
                .unwrap();
            assert!(n > 0, "RTSP connection closed unexpectedly");
            out.extend_from_slice(&buf[..n]);
            if let Some(pos) = out.windows(4).position(|w| w == b"\r\n\r\n") {
                let head = std::str::from_utf8(&out[..pos]).unwrap();
                let cl = head
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse::<usize>().unwrap())
                    })
                    .unwrap_or(0);
                if out.len() >= pos + 4 + cl {
                    return String::from_utf8(out[..pos + 4 + cl].to_vec()).unwrap();
                }
            }
        }
    }

    let mut tcp = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, rtsp_port))
        .await
        .unwrap();
    let base_url = format!("rtsp://127.0.0.1:{rtsp_port}/live/mcast_auth");
    let desc = send_rtsp(
        &mut tcp,
        &format!("DESCRIBE {base_url} RTSP/1.0\r\nCSeq: 1\r\nAccept: application/sdp\r\n\r\n"),
    )
    .await;
    assert!(desc.starts_with("RTSP/1.0 200 OK"), "{desc}");
    let control = desc
        .lines()
        .find_map(|l| {
            l.strip_prefix("a=control:")
                .filter(|c| !c.is_empty() && *c != "*")
        })
        .expect("track control URI")
        .trim()
        .to_owned();
    let setup_url = if control.starts_with("rtsp://") {
        control
    } else {
        format!("{base_url}/{control}")
    };

    let setup = send_rtsp(
        &mut tcp,
        &format!("SETUP {setup_url} RTSP/1.0\r\nCSeq: 2\r\nTransport: RTP/AVP;multicast\r\n\r\n"),
    )
    .await;
    assert!(setup.starts_with("RTSP/1.0 200 OK"), "{setup}");
    let session = setup
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("session")
                .then(|| v.trim().split(';').next().unwrap().trim().to_owned())
        })
        .expect("Session header");
    let transport = setup
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.eq_ignore_ascii_case("transport").then(|| v.trim())
        })
        .expect("Transport header");
    let group_ip: Ipv4Addr = transport
        .split(';')
        .find_map(|p| p.trim().strip_prefix("destination="))
        .unwrap()
        .parse()
        .unwrap();
    let rtp_port: u16 = transport
        .split(';')
        .find_map(|p| p.trim().strip_prefix("port="))
        .unwrap()
        .split('-')
        .next()
        .unwrap()
        .parse()
        .unwrap();

    let rx_std = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, rtp_port)).unwrap();
    rx_std.set_nonblocking(true).unwrap();
    rx_std
        .join_multicast_v4(&group_ip, &Ipv4Addr::LOCALHOST)
        .unwrap();
    let rx = UdpSocket::from_std(rx_std).unwrap();

    // 1. Unauthenticated PLAY -> 401 Unauthorized (MUST preserve multicast lease!).
    let play_unauth = send_rtsp(
        &mut tcp,
        &format!("PLAY {base_url} RTSP/1.0\r\nCSeq: 3\r\nSession: {session}\r\n\r\n"),
    )
    .await;
    assert!(play_unauth.starts_with("RTSP/1.0 401"), "{play_unauth}");

    // 2. Authenticated PLAY -> 200 OK and MUST still deliver multicast RTP packets.
    let play_auth = send_rtsp(
        &mut tcp,
        &format!(
            "PLAY {base_url} RTSP/1.0\r\nCSeq: 4\r\nSession: {session}\r\nAuthorization: Bearer valid-token\r\n\r\n"
        ),
    )
    .await;
    assert!(play_auth.starts_with("RTSP/1.0 200 OK"), "{play_auth}");

    let mut rtp_buf = [0u8; 2048];
    let (n, _) = tokio::time::timeout(Duration::from_secs(4), rx.recv_from(&mut rtp_buf))
        .await
        .expect("authenticated retry after 401 must still receive multicast RTP")
        .unwrap();
    assert!(n > 12, "expected valid RTP packet, got {n} bytes");

    let _ = send_rtsp(
        &mut tcp,
        &format!("TEARDOWN {base_url} RTSP/1.0\r\nCSeq: 5\r\nSession: {session}\r\n\r\n"),
    )
    .await;
    pub_stop.cancel();
    let _ = pub_task.await;
    tasks.shutdown().await;
}

#[tokio::test]
async fn onvif_ws_discovery_soap_ws_security_ssrf_guard_ptz_and_rtsp_pull() {
    let center = StreamCenter::new();
    let tx = center.handle();
    let mut tasks = ServiceTasks::new(center);

    // Start RTSP server for same-host media pull.
    let rtsp_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let rtsp_port = rtsp_listener.local_addr().unwrap().port();
    tasks.start(|stop| {
        RtspServer::new(rtsp_listener, tx.clone(), allow_all_admission()).run_until(stop)
    });

    let stream_id = StreamIdentifier::new("live".to_owned(), "onvif".to_owned()).unwrap();
    let publication = tx
        .publish(PublishRequest::new(PublishProtocol::RTMP, stream_id))
        .await
        .unwrap();
    let (_, _, idr, _, vcfg) = h264_fixture::make_test_video_config();
    publication
        .send(MediaFrame::VideoConfig {
            timestamp_nano: 0,
            config: Box::new(vcfg),
            layer_id: None,
        })
        .await
        .unwrap();
    let pub_stop = CancellationToken::new();
    let pub_stop_c = pub_stop.clone();
    tokio::spawn(async move {
        let mut idx = 0u64;
        while !pub_stop_c.is_cancelled() {
            if publication
                .send(MediaFrame::Video {
                    frame_info: VideoFrameInfo::new(
                        VideoCodecCommon::AVC,
                        FrameType::KeyFrame,
                        MediaFrameTimestamp::with_timestamp_nano(idx * 40_000_000),
                    ),
                    payload: VideoFrameUnit::H264 {
                        nal_units: vec![idr.clone()],
                    },
                })
                .await
                .is_err()
            {
                break;
            }
            idx += 1;
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        let _ = publication.close().await;
    });

    // Mock WS-Discovery responder (loopback unicast target avoids polluting LAN).
    let disc_sock = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let disc_addr = disc_sock.local_addr().unwrap();
    let http_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let soap_port = http_listener.local_addr().unwrap().port();
    let soap_url = format!("http://127.0.0.1:{soap_port}/onvif/device_service");
    let soap_url_c = soap_url.clone();
    tokio::spawn(async move {
        let mut buf = [0u8; 4096];
        while let Ok((len, peer)) = disc_sock.recv_from(&mut buf).await {
            let text = String::from_utf8_lossy(&buf[..len]);
            let mid = text
                .split("<w:MessageID>")
                .nth(1)
                .and_then(|s| s.split("</w:MessageID>").next())
                .unwrap_or("urn:uuid:unknown");
            // First emit a spoofed RelatesTo response which MUST be ignored.
            let spoof = ProbeMatchesDocument {
                relates_to: Some("urn:uuid:spoofed".to_owned()),
                matches: vec![ProbeMatch {
                    endpoint_address: "urn:uuid:spoof".to_owned(),
                    types: vec!["dn:NetworkVideoTransmitter".to_owned()],
                    scopes: vec![],
                    xaddrs: vec!["http://192.0.2.1/evil".to_owned()],
                }],
            }
            .to_xml("urn:uuid:s1")
            .unwrap();
            let _ = disc_sock.send_to(spoof.as_bytes(), peer).await;

            let valid = ProbeMatchesDocument {
                relates_to: Some(mid.to_owned()),
                matches: vec![ProbeMatch {
                    endpoint_address: "urn:uuid:real-cam".to_owned(),
                    types: vec!["dn:NetworkVideoTransmitter".to_owned()],
                    scopes: vec!["onvif://www.onvif.org/Profile/T".to_owned()],
                    xaddrs: vec![soap_url_c.clone()],
                }],
            }
            .to_xml("urn:uuid:r1")
            .unwrap();
            let _ = disc_sock.send_to(valid.as_bytes(), peer).await;
        }
    });

    // Opt-in safety check.
    let disabled = DiscoveryOptions::default();
    assert!(matches!(
        discover_onvif_devices(&disabled).await,
        Err(OnvifClientError::MulticastDisabled)
    ));
    let discovered = discover_onvif_devices(&DiscoveryOptions {
        allow_lan_multicast: true,
        target: disc_addr,
        interface: Ipv4Addr::LOCALHOST,
        timeout: Duration::from_millis(500),
        max_devices: 8,
    })
    .await
    .unwrap();
    assert_eq!(discovered.len(), 1);
    assert_eq!(discovered[0].endpoint_address, "urn:uuid:real-cam");

    // Mock SOAP 1.2 endpoint serving DeviceInfo, Services, Profile T, StreamUri, and PTZ.
    let ptz_calls = Arc::new(Mutex::new(Vec::<String>::new()));
    let ptz_calls_c = Arc::clone(&ptz_calls);
    let return_evil_uri = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let return_evil_c = Arc::clone(&return_evil_uri);
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = http_listener.accept().await {
            let mut req_buf = vec![0u8; 16 * 1024];
            let Ok(n) = stream.read(&mut req_buf).await else {
                continue;
            };
            if n == 0 {
                continue;
            }
            let req = String::from_utf8_lossy(&req_buf[..n]);
            assert!(
                req.contains("PasswordDigest"),
                "missing WS-Security PasswordDigest"
            );
            let body_xml = if req.contains("GetDeviceInformation") {
                "<tds:GetDeviceInformationResponse><tds:Manufacturer>YAMS</tds:Manufacturer><tds:Model>MockCam</tds:Model><tds:FirmwareVersion>1.0</tds:FirmwareVersion><tds:SerialNumber>SN1</tds:SerialNumber><tds:HardwareId>HW1</tds:HardwareId></tds:GetDeviceInformationResponse>".to_owned()
            } else if req.contains("GetServices") {
                format!(
                    "<tds:GetServicesResponse>\
                     <tds:Service><tds:Namespace>http://www.onvif.org/ver20/media/wsdl</tds:Namespace><tds:XAddr>http://127.0.0.1:{soap_port}/onvif/media2</tds:XAddr></tds:Service>\
                     <tds:Service><tds:Namespace>http://www.onvif.org/ver20/ptz/wsdl</tds:Namespace><tds:XAddr>http://127.0.0.1:{soap_port}/onvif/ptz</tds:XAddr></tds:Service>\
                     </tds:GetServicesResponse>"
                )
            } else if req.contains("GetProfiles") {
                "<tr2:GetProfilesResponse><tr2:Profiles token=\"prof_t\"><tr2:Name>Main</tr2:Name><tr2:Configurations><tr2:VideoEncoder><tr2:Encoding>H264</tr2:Encoding></tr2:VideoEncoder></tr2:Configurations></tr2:Profiles></tr2:GetProfilesResponse>".to_owned()
            } else if req.contains("GetStreamUri") {
                let uri = if return_evil_c.load(std::sync::atomic::Ordering::Acquire) {
                    "rtsp://192.0.2.99:554/evil".to_owned()
                } else {
                    format!("rtsp://127.0.0.1:{rtsp_port}/live/onvif")
                };
                format!(
                    "<tr2:GetStreamUriResponse><tr2:Uri>{uri}</tr2:Uri></tr2:GetStreamUriResponse>"
                )
            } else if req.contains("ContinuousMove") {
                ptz_calls_c
                    .lock()
                    .unwrap()
                    .push("ContinuousMove".to_owned());
                "<tptz:ContinuousMoveResponse/>".to_owned()
            } else if req.contains("Stop") {
                ptz_calls_c.lock().unwrap().push("Stop".to_owned());
                "<tptz:StopResponse/>".to_owned()
            } else {
                "<tds:EmptyResponse/>".to_owned()
            };
            let soap = format!(
                "<?xml version=\"1.0\" encoding=\"UTF-8\"?><s:Envelope xmlns:s=\"http://www.w3.org/2003/05/soap-envelope\" xmlns:tds=\"http://www.onvif.org/ver10/device/wsdl\" xmlns:tr2=\"http://www.onvif.org/ver20/media/wsdl\" xmlns:tptz=\"http://www.onvif.org/ver20/ptz/wsdl\"><s:Body>{body_xml}</s:Body></s:Envelope>"
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/soap+xml; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{soap}",
                soap.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
        }
    });

    let mut cfg = OnvifClientConfig::new(Url::parse(&soap_url).unwrap());
    cfg.username = Some("admin".to_owned());
    cfg.password = Some("pass123".to_owned());
    let mut client = OnvifClient::<DefaultHttpBackend>::try_new(cfg).unwrap();

    // Verify get_profiles() propagates CrossOriginRejected from GetServices instead of swallowing it.
    let evil_svc_listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let evil_svc_port = evil_svc_listener.local_addr().unwrap().port();
    let evil_svc_url = format!("http://127.0.0.1:{evil_svc_port}/onvif/device_service");
    let evil_svc_task = tokio::spawn(async move {
        if let Ok((mut stream, _)) = evil_svc_listener.accept().await {
            let mut req_buf = vec![0u8; 4096];
            let _ = stream.read(&mut req_buf).await;
            let soap = r#"<?xml version="1.0" encoding="UTF-8"?><s:Envelope xmlns:s="http://www.w3.org/2003/05/soap-envelope" xmlns:tds="http://www.onvif.org/ver10/device/wsdl"><s:Body><tds:GetServicesResponse><tds:Service><tds:Namespace>http://www.onvif.org/ver20/media/wsdl</tds:Namespace><tds:XAddr>http://192.0.2.55:80/onvif/media2</tds:XAddr></tds:Service></tds:GetServicesResponse></s:Body></s:Envelope>"#;
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/soap+xml; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{soap}",
                soap.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
        }
    });
    let mut evil_cfg = OnvifClientConfig::new(Url::parse(&evil_svc_url).unwrap());
    evil_cfg.username = Some("admin".to_owned());
    evil_cfg.password = Some("pass123".to_owned());
    let mut evil_client = OnvifClient::<DefaultHttpBackend>::try_new(evil_cfg).unwrap();
    assert!(matches!(
        evil_client.get_profiles().await,
        Err(OnvifClientError::CrossOriginRejected { .. })
    ));
    let _ = evil_svc_task.await;

    let info = client.get_device_information().await.unwrap();
    assert_eq!(info.manufacturer, "YAMS");
    let profiles = client.get_profiles().await.unwrap();
    assert_eq!(profiles[0].token, "prof_t");

    // Cross-host SSRF rejection check.
    return_evil_uri.store(true, std::sync::atomic::Ordering::Release);
    assert!(matches!(
        client.get_stream_uri(&profiles[0]).await,
        Err(OnvifClientError::CrossOriginRejected { .. })
    ));
    return_evil_uri.store(false, std::sync::atomic::Ordering::Release);

    // Same-host RTSP stream URI + PTZ + live media pull.
    let rtsp_uri = client.get_stream_uri(&profiles[0]).await.unwrap();
    client
        .continuous_move("prof_t", 0.5, 0.0, 0.0)
        .await
        .unwrap();
    client.ptz_stop("prof_t", true, true).await.unwrap();
    assert_eq!(*ptz_calls.lock().unwrap(), vec!["ContinuousMove", "Stop"]);

    let (mut sink, mut rx) = frame_channel(16);
    let pull = tokio::spawn(async move {
        let _ = client
            .pull_rtsp(&rtsp_uri, RtspClientConfig::default(), &mut sink, None)
            .await;
    });
    let frame = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap();
    assert!(
        frame.is_ok(),
        "ONVIF -> RTSP pull should deliver video frame"
    );
    pull.abort();
    pub_stop.cancel();
    tasks.shutdown().await;
}
