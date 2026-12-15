use std::time::{Duration, Instant};

use client_utils::{
    http::{DefaultHttpBackend, redact_url_for_debug},
    sink::{ClientControl, SessionOptions},
};
use cmaf_client::client::{CmafClient, CmafClientConfig};
use media_core::MediaFrame;
use moq_client::{
    client::{MoqClient, MoqClientConfig},
    engine::MoqPublishMode,
};
use rtmp_client::client::{RtmpClient, RtmpClientConfig};
use rtp_formats::payload_types::{RtpAudioCodec, RtpVideoCodec};
use rtsp_client::client::{RtspClient, RtspClientConfig};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use url::Url;
use webrtc_client::client::{WebRtcClient, WebRtcClientConfig, WebRtcControl, WhipPublishSpec};
use webrtc_proto::negotiate::WhipSimulcastLayerSpec;

use crate::{
    cli::{
        GlobalOpts, IcePolicyChoice, MoqPublishModeChoice, MoqUnderlayChoice, RtspTransportMode,
        SimulcastSpec,
    },
    errors::ClientError,
    pipeline::{MediaSinkHandle, SinkReport},
    tap::ClientTap,
    target::{
        ProtocolKind, build_client_auth, build_http_config, build_moq_cert_verification,
        build_tls_config, discover_moq_hashes, map_ice_policy, map_moq_underlay,
        map_rtsp_transport, parse_headers, parse_ice_servers, redact_url_str,
    },
};

#[derive(Debug, Clone)]
pub struct ProtocolPushConfig {
    pub url: String,
    pub protocol: ProtocolKind,
    pub global: GlobalOpts,
    pub rtsp_transport: RtspTransportMode,
    pub ice_policy: IcePolicyChoice,
    pub ice_servers: Vec<String>,
    pub ice_restart_after: Option<Duration>,
    pub ice_restart_rebind: bool,
    pub simulcast: Vec<SimulcastSpec>,
    pub moq_underlay: MoqUnderlayChoice,
    pub moq_publish_mode: MoqPublishModeChoice,
    pub keyframe_tx: Option<mpsc::UnboundedSender<Option<String>>>,
}

pub fn spawn_protocol_push_sink(
    cfg: ProtocolPushConfig,
    tap: ClientTap,
    cancel: CancellationToken,
) -> MediaSinkHandle {
    let (frame_tx, mut frame_rx) = mpsc::channel::<MediaFrame>(128);
    let task = tokio::spawn(async move {
        let started = Instant::now();
        let hard_cancel = CancellationToken::new();
        let session = SessionOptions {
            cancellation: hard_cancel.clone(),
            ..Default::default()
        };

        match cfg.protocol {
            ProtocolKind::Rtmp => {
                let mut client_cfg = RtmpClientConfig {
                    session,
                    connect_timeout: cfg.global.connect_timeout,
                    tls: build_tls_config(&cfg.global)?,
                    ..Default::default()
                };
                client_cfg.engine.write_timeout = cfg.global.idle_timeout;
                let (ctrl_tx, mut ctrl_rx) = mpsc::channel(4);
                let stopper =
                    spawn_cancel_bridge(cancel, hard_cancel, ctrl_tx, ClientControl::Stop);
                let report = RtmpClient::new(client_cfg)
                    .with_tap(tap.clone())
                    .push(&cfg.url, &mut frame_rx, Some(&mut ctrl_rx))
                    .await?;
                stopper.abort();
                tap.flush();
                Ok(SinkReport {
                    kind: "rtmp-push".into(),
                    target: Some(redact_url_str(&cfg.url)),
                    frames_consumed: report.frames_published,
                    bytes_sent: report.total_tx_bytes,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    stats: None,
                    detail: Some(serde_json::json!({
                        "peer_addr": report.peer_addr.to_string(),
                        "stream_id": report.stream_id,
                    })),
                })
            }
            ProtocolKind::Rtsp => {
                let mut client_cfg = RtspClientConfig {
                    session,
                    connect_timeout: cfg.global.connect_timeout,
                    tls: build_tls_config(&cfg.global)?,
                    ..Default::default()
                };
                client_cfg.engine.transport = map_rtsp_transport(cfg.rtsp_transport);
                client_cfg.engine.auth = build_client_auth(&cfg.global)?;
                client_cfg.engine.write_timeout = cfg.global.idle_timeout;
                let (ctrl_tx, mut ctrl_rx) = mpsc::channel(4);
                let stopper =
                    spawn_cancel_bridge(cancel, hard_cancel, ctrl_tx, ClientControl::Stop);
                let report = RtspClient::new(client_cfg)
                    .with_tap(tap.clone())
                    .push(&cfg.url, &mut frame_rx, Some(&mut ctrl_rx))
                    .await?;
                stopper.abort();
                tap.flush();
                Ok(SinkReport {
                    kind: "rtsp-push".into(),
                    target: Some(redact_url_str(&cfg.url)),
                    frames_consumed: report.frames_published,
                    bytes_sent: report.total_tx_bytes,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    stats: None,
                    detail: Some(serde_json::json!({
                        "peer_addr": report.peer_addr.to_string(),
                        "session_id": report.session_id,
                        "rtp_packets_sent": report.rtp_packets_sent,
                    })),
                })
            }
            ProtocolKind::Whip => {
                let http = build_http_config(&cfg.global)?;
                let ice_servers = parse_ice_servers(&cfg.ice_servers)?;
                let client_cfg = WebRtcClientConfig {
                    session,
                    http,
                    ice_servers,
                    transport_policy: map_ice_policy(cfg.ice_policy),
                    ice_timeout: cfg.global.idle_timeout,
                    ..Default::default()
                };
                let client =
                    WebRtcClient::<DefaultHttpBackend>::new(client_cfg).with_tap(tap.clone());
                let (ctrl_tx, ctrl_rx) = mpsc::channel::<WebRtcControl>(8);
                let stopper = spawn_cancel_bridge(
                    cancel.clone(),
                    hard_cancel,
                    ctrl_tx.clone(),
                    WebRtcControl::Client(ClientControl::Stop),
                );
                let restart_task = cfg.ice_restart_after.map(|after| {
                    let tx = ctrl_tx.clone();
                    let rebind = cfg.ice_restart_rebind;
                    tokio::spawn(async move {
                        tokio::time::sleep(after).await;
                        let cmd = if rebind {
                            WebRtcControl::RebindUdpAndRestart
                        } else {
                            WebRtcControl::IceRestart
                        };
                        let _ = tx.send(cmd).await;
                    })
                });

                if !cfg.simulcast.is_empty() {
                    let layers = cfg
                        .simulcast
                        .iter()
                        .enumerate()
                        .map(|(idx, s)| {
                            let base_ssrc = 0x5150_0000u32.wrapping_add((idx as u32) * 2);
                            WhipSimulcastLayerSpec::new(
                                s.rid.clone(),
                                base_ssrc,
                                Some(base_ssrc + 1),
                            )
                            .with_resolution(
                                s.width,
                                s.height,
                                Some(s.bitrate_bps),
                            )
                        })
                        .collect();
                    let spec = WhipPublishSpec {
                        video_codec: Some(RtpVideoCodec::H264),
                        audio_codec: Some(RtpAudioCodec::Opus),
                        simulcast_layers: layers,
                        keyframe_request_tx: cfg.keyframe_tx.clone(),
                        ..Default::default()
                    };
                    let res = client
                        .push_with_spec(&cfg.url, spec, frame_rx, Some(ctrl_rx))
                        .await;
                    stopper.abort();
                    if let Some(t) = restart_task {
                        t.abort();
                    }
                    tap.flush();
                    res?;
                } else {
                    // Bridge WebRtcControl to ClientControl for single-layer push, or use push_with_spec
                    // if ICE restart is requested so WebRtcControl is preserved.
                    if cfg.ice_restart_after.is_some() {
                        // Probe first frames to auto-detect codecs cleanly via push_with_spec or forward
                        // Wait for first config frames, or run push when no ice restart is requested.
                        let spec = WhipPublishSpec {
                            video_codec: Some(RtpVideoCodec::H264),
                            audio_codec: Some(RtpAudioCodec::Opus),
                            keyframe_request_tx: cfg.keyframe_tx.clone(),
                            ..Default::default()
                        };
                        let res = client
                            .push_with_spec(&cfg.url, spec, frame_rx, Some(ctrl_rx))
                            .await;
                        stopper.abort();
                        if let Some(t) = restart_task {
                            t.abort();
                        }
                        tap.flush();
                        res?;
                    } else {
                        let (c_tx, c_rx) = mpsc::channel::<ClientControl>(4);
                        let forwarder = tokio::spawn(async move {
                            let mut ctrl_rx = ctrl_rx;
                            while let Some(cmd) = ctrl_rx.recv().await {
                                if let WebRtcControl::Client(c) = cmd
                                    && c_tx.send(c).await.is_err()
                                {
                                    break;
                                }
                            }
                        });
                        let res = client.push(&cfg.url, frame_rx, Some(c_rx)).await;
                        stopper.abort();
                        forwarder.abort();
                        tap.flush();
                        res?;
                    }
                }
                Ok(SinkReport {
                    kind: "whip-push".into(),
                    target: Some(redact_url_str(&cfg.url)),
                    frames_consumed: 0,
                    bytes_sent: 0,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    stats: None,
                    detail: None,
                })
            }
            ProtocolKind::MoqRawQuic | ProtocolKind::MoqWebTransport => {
                let discovered = discover_moq_hashes(&cfg.global).await?;
                let cert_verification = build_moq_cert_verification(&cfg.global, &discovered)?;
                let publish_mode = match cfg.moq_publish_mode {
                    MoqPublishModeChoice::Publish => MoqPublishMode::PublishTracks,
                    MoqPublishModeChoice::Announce => MoqPublishMode::PublishNamespace,
                };
                let client_cfg = MoqClientConfig {
                    session,
                    underlay: map_moq_underlay(cfg.moq_underlay, cfg.protocol),
                    cert_verification,
                    auth: cfg.global.bearer.as_ref().map(|t| {
                        moq_formats::transport::params::AuthToken::UseValue {
                            token_type: 0,
                            token_value: bytes::Bytes::from(t.clone()),
                        }
                    }),
                    setup_timeout: cfg.global.connect_timeout,
                    idle_timeout: cfg.global.idle_timeout,
                    publish_mode,
                    ..Default::default()
                };
                let (ctrl_tx, ctrl_rx) = mpsc::channel(4);
                let stopper =
                    spawn_cancel_bridge(cancel, hard_cancel, ctrl_tx, ClientControl::Stop);
                let (kf_notify_tx, mut kf_notify_rx) = mpsc::unbounded_channel();
                let kf_bridge = cfg.keyframe_tx.clone().map(|upstream| {
                    tokio::spawn(async move {
                        while kf_notify_rx.recv().await.is_some() {
                            let _ = upstream.send(None);
                        }
                    })
                });
                let res = MoqClient::new(client_cfg)
                    .with_tap(tap.clone())
                    .push_with_keyframe_notify(
                        &cfg.url,
                        frame_rx,
                        Some(ctrl_rx),
                        Some(kf_notify_tx),
                    )
                    .await;
                stopper.abort();
                if let Some(t) = kf_bridge {
                    t.abort();
                }
                tap.flush();
                res?;
                Ok(SinkReport {
                    kind: match cfg.protocol {
                        ProtocolKind::MoqWebTransport => "moq-wt-push".into(),
                        _ => "moq-quic-push".into(),
                    },
                    target: Some(redact_url_str(&cfg.url)),
                    frames_consumed: 0,
                    bytes_sent: 0,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    stats: None,
                    detail: None,
                })
            }
            ProtocolKind::Cmaf => {
                let mut http = build_http_config(&cfg.global)?;
                http.connect_timeout = cfg.global.connect_timeout;
                let client_cfg = CmafClientConfig {
                    session,
                    http,
                    write_stall_timeout: cfg.global.idle_timeout,
                    extra_headers: parse_headers(&cfg.global.headers)?,
                    ..Default::default()
                };
                let url = Url::parse(&cfg.url)?;
                let (ctrl_tx, mut ctrl_rx) = mpsc::channel(4);
                let stopper =
                    spawn_cancel_bridge(cancel, hard_cancel, ctrl_tx, ClientControl::Stop);
                let report = CmafClient::<DefaultHttpBackend>::new(client_cfg)
                    .with_tap(tap.clone())
                    .push(&url, &mut frame_rx, Some(&mut ctrl_rx))
                    .await?;
                stopper.abort();
                tap.flush();
                Ok(SinkReport {
                    kind: "cmaf-push".into(),
                    target: Some(redact_url_str(&cfg.url)),
                    frames_consumed: report.frames_published,
                    bytes_sent: report.bytes_sent,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    stats: None,
                    detail: Some(serde_json::json!({
                        "status": report.response_head.status,
                        "fragments_sent": report.fragments_sent,
                        "final_url": redact_url_for_debug(&report.final_url),
                    })),
                })
            }
            ProtocolKind::HttpFlv
            | ProtocolKind::Httpfmp4
            | ProtocolKind::Hls
            | ProtocolKind::Dash
            | ProtocolKind::Whep => Err(ClientError::InvalidArgument(format!(
                "{:?} is a playback protocol and cannot be used as a push sink",
                cfg.protocol
            ))),
        }
    });

    MediaSinkHandle {
        tx: frame_tx,
        two_phase: None,
        task,
    }
}

fn spawn_cancel_bridge<C: Send + 'static>(
    cancel: CancellationToken,
    hard_cancel: CancellationToken,
    tx: mpsc::Sender<C>,
    stop_cmd: C,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        cancel.cancelled().await;
        // Let EOF on frame_rx close cleanly first, then escalate to Stop and hard cancel.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let _ = tx.send(stop_cmd).await;
        tokio::time::sleep(Duration::from_secs(2)).await;
        hard_cancel.cancel();
    })
}
