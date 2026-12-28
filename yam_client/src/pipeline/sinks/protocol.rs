use std::time::{Duration, Instant};

use client_utils::{
    http::{DefaultHttpBackend, redact_url_for_debug},
    sink::{ClientControl, SessionOptions},
    tap::WireTap,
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
use webrtc_client::client::{
    WebRtcClient, WebRtcClientConfig, WebRtcControl, WhipProbe, WhipPublishSpec,
};
use webrtc_proto::negotiate::WhipSimulcastLayerSpec;

use crate::{
    cli::{
        GlobalOpts, IcePolicyChoice, MoqPublishModeChoice, MoqUnderlayChoice, RtspTransportMode,
        SimulcastSpec,
    },
    errors::{ClientError, ClientResult},
    pipeline::{
        MediaSinkHandle, SingleTrack, SinkCompletion, SinkKind, SinkReport, SourceCapabilities,
        spawn_cancel_bridge, validate_timeout, with_controls,
    },
    tap::ClientTap,
    target::{
        Direction, Endpoint, PreparedTarget, build_client_auth, build_http_config,
        build_moq_cert_verification, build_tls_config, discover_moq_hashes, map_ice_policy,
        map_rtsp_transport, moq_underlay_and_report_kind, parse_headers, parse_ice_servers,
    },
};

crate::cli::debug_options!(
    ProtocolPushConfig,
    target,
    rtsp_transport,
    ice_policy,
    moq_underlay,
    moq_publish_mode
);

#[derive(Clone)]
pub struct ProtocolPushConfig {
    pub target: PreparedTarget,
    pub global: GlobalOpts,
    pub rtsp_transport: RtspTransportMode,
    pub ice_policy: IcePolicyChoice,
    pub ice_servers: Vec<String>,
    pub ice_restart_after: Option<Duration>,
    pub ice_restart_rebind: bool,
    pub simulcast: Vec<SimulcastSpec>,
    pub moq_underlay: MoqUnderlayChoice,
    pub moq_publish_mode: MoqPublishModeChoice,
    pub source: SourceCapabilities,
}

pub fn spawn_protocol_push_sink(
    cfg: ProtocolPushConfig,
    tap: ClientTap,
    cancel: CancellationToken,
) -> ClientResult<MediaSinkHandle> {
    match tap {
        ClientTap::Noop(tap) => spawn_push_sink(cfg, tap, cancel),
        ClientTap::Jsonl(tap) => spawn_push_sink(cfg, tap, cancel),
    }
}

fn spawn_push_sink<T: WireTap + Clone + Sync>(
    cfg: ProtocolPushConfig,
    tap: T,
    cancel: CancellationToken,
) -> ClientResult<MediaSinkHandle> {
    validate_timeout("connect_timeout", cfg.global.connect_timeout)?;
    validate_timeout("idle_timeout", cfg.global.idle_timeout)?;
    if let Some(d) = cfg.ice_restart_after {
        validate_timeout("ice_restart_after", d)?;
    }
    let (frame_tx, mut frame_rx) = mpsc::channel::<MediaFrame>(128);
    let hard_cancel = CancellationToken::new();
    let abort_handle = hard_cancel.clone();
    let task = tokio::spawn(async move {
        let started = Instant::now();
        let session = SessionOptions {
            cancellation: hard_cancel.clone(),
            ..Default::default()
        };

        match cfg.target.endpoint {
            Endpoint::Rtmp(ref url) => {
                let mut client_cfg = RtmpClientConfig {
                    session,
                    connect_timeout: cfg.global.connect_timeout,
                    tls: build_tls_config(&cfg.global)?,
                    ..Default::default()
                };
                client_cfg.engine.read_timeout = cfg.global.connect_timeout;
                client_cfg.engine.write_timeout = cfg.global.idle_timeout;
                let (ctrl_tx, mut ctrl_rx) = mpsc::channel(4);
                let _stopper =
                    spawn_cancel_bridge(cancel, hard_cancel, ctrl_tx, ClientControl::Stop);
                let report = RtmpClient::new(client_cfg)
                    .with_tap(tap)
                    .push(url, &mut frame_rx, Some(&mut ctrl_rx))
                    .await?;
                Ok(SinkReport {
                    kind: "rtmp-push".into(),
                    target: Some(cfg.target.display),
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
            Endpoint::Rtsp(target) => {
                let mut client_cfg = RtspClientConfig {
                    session,
                    connect_timeout: cfg.global.connect_timeout,
                    tls: build_tls_config(&cfg.global)?,
                    ..Default::default()
                };
                client_cfg.engine.transport = map_rtsp_transport(cfg.rtsp_transport);
                client_cfg.engine.auth = build_client_auth(&cfg.global)?;
                client_cfg.engine.read_timeout = cfg.global.connect_timeout;
                client_cfg.engine.write_timeout = cfg.global.idle_timeout;
                let (ctrl_tx, mut ctrl_rx) = mpsc::channel(4);
                let _stopper =
                    spawn_cancel_bridge(cancel, hard_cancel, ctrl_tx, ClientControl::Stop);
                let report = RtspClient::new(client_cfg)
                    .with_tap(tap)
                    .push_target(target, &mut frame_rx, Some(&mut ctrl_rx), cfg.source.keyframe_tx)
                    .await?;
                Ok(SinkReport {
                    kind: "rtsp-push".into(),
                    target: Some(cfg.target.display),
                    frames_consumed: report.frames_published,
                    bytes_sent: report.total_tx_bytes,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    stats: None,
                    detail: Some(serde_json::json!({
                        "peer_addr": report.peer_addr.to_string(),
                        "session_established": report.session_established,
                        "rtp_packets_sent": report.rtp_packets_sent,
                    })),
                })
            }
            Endpoint::Whip(ref url) => {
                let http = build_http_config(&cfg.global)?;
                let ice_servers = parse_ice_servers(&cfg.ice_servers)?;
                let client_cfg = crate::pipeline::configure_webrtc_interfaces(
                    WebRtcClientConfig {
                        session,
                        http,
                        ice_servers,
                        transport_policy: map_ice_policy(cfg.ice_policy),
                        ice_timeout: cfg.global.connect_timeout,
                        write_timeout: cfg.global.idle_timeout,
                        ..Default::default()
                    },
                    url,
                );
                let client = WebRtcClient::<DefaultHttpBackend>::new(client_cfg).with_tap(tap);
                let report = if cfg.simulcast.is_empty() && cfg.ice_restart_after.is_none() {
                    let (ctrl_tx, ctrl_rx) = mpsc::channel(4);
                    let _stopper = spawn_cancel_bridge(cancel, hard_cancel, ctrl_tx, ClientControl::Stop);
                    client.push_with_probe(url, frame_rx, Some(ctrl_rx), WhipProbe {
                        keyframe_request_tx: cfg.source.keyframe_tx,
                        ..Default::default()
                    }).await?
                } else {
                    let (ctrl_tx, ctrl_rx) = mpsc::channel(8);
                    let _stopper = spawn_cancel_bridge(
                        cancel, hard_cancel, ctrl_tx.clone(),
                        WebRtcControl::Client(ClientControl::Stop),
                    );
                    let controls = cfg.ice_restart_after.into_iter().map(|after| {
                        let cmd = if cfg.ice_restart_rebind {
                            WebRtcControl::RebindUdpAndRestart
                        } else {
                            WebRtcControl::IceRestart
                        };
                        (after, cmd)
                    }).collect();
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
                        keyframe_request_tx: cfg.source.keyframe_tx.clone(),
                        ..Default::default()
                    };
                    with_controls(
                        client.push_with_spec(url, spec, frame_rx, Some(ctrl_rx)),
                        ctrl_tx, controls,
                    ).await?
                };
                Ok(SinkReport {
                    kind: "whip-push".into(),
                    target: Some(cfg.target.display),
                    frames_consumed: report.frames_published,
                    bytes_sent: report.bytes_sent,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    stats: None,
                    detail: None,
                })
            }
            Endpoint::Moq(target) => {
                let discovered = tokio::select! {
                    _ = cancel.cancelled() => return Err(client_utils::errors::ClientUtilsError::Cancelled.into()),
                    result = discover_moq_hashes(&cfg.global) => result?,
                };
                let cert_verification = build_moq_cert_verification(&cfg.global, &discovered)?;
                let publish_mode = match cfg.moq_publish_mode {
                    MoqPublishModeChoice::Publish => MoqPublishMode::PublishTracks,
                    MoqPublishModeChoice::Announce => MoqPublishMode::PublishNamespace,
                };
                let (underlay, kind) = moq_underlay_and_report_kind(
                    cfg.moq_underlay, &target, Direction::Push,
                );
                let client_cfg = MoqClientConfig {
                    session,
                    underlay,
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
                let _stopper =
                    spawn_cancel_bridge(cancel, hard_cancel, ctrl_tx, ClientControl::Stop);
                let client = MoqClient::new(client_cfg).with_tap(tap);
                let report = client.push_target(
                    target, frame_rx, Some(ctrl_rx), cfg.source.keyframe_tx,
                ).await?;
                Ok(SinkReport {
                    kind: kind.into(),
                    target: Some(cfg.target.display),
                    frames_consumed: report.frames_published,
                    bytes_sent: report.bytes_sent,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    stats: None,
                    detail: None,
                })
            }
            Endpoint::Cmaf(ref url) => {
                let mut http = build_http_config(&cfg.global)?;
                http.connect_timeout = cfg.global.connect_timeout;
                let mut client_cfg = CmafClientConfig {
                    session,
                    http,
                    write_stall_timeout: cfg.global.idle_timeout,
                    extra_headers: parse_headers(&cfg.global.headers)?,
                    ..Default::default()
                };
                // Waiting for an absent config can buffer an entire short file.
                match cfg.source.single_track {
                    Some(SingleTrack::Video) => client_cfg.mux.expect_audio = false,
                    Some(SingleTrack::Audio) => client_cfg.mux.expect_video = false,
                    None => {}
                }
                let (ctrl_tx, mut ctrl_rx) = mpsc::channel(4);
                let _stopper =
                    spawn_cancel_bridge(cancel, hard_cancel, ctrl_tx, ClientControl::Stop);
                let report = CmafClient::<DefaultHttpBackend>::new(client_cfg)
                    .with_tap(tap)
                    .push(url, &mut frame_rx, Some(&mut ctrl_rx))
                    .await?;
                Ok(SinkReport {
                    kind: "cmaf-push".into(),
                    target: Some(cfg.target.display),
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
            Endpoint::Srt(ref target) => {
                let connect = srt_client::SrtPushSession::connect_with_tap(
                    target.clone(),
                    srt_client::SrtClientConfig {
                        session,
                        connect_timeout: cfg.global.connect_timeout,
                    read_idle_timeout: cfg.global.idle_timeout,
                        ..Default::default()
                    },
                    tap,
                );
                let mut push = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(client_utils::errors::ClientUtilsError::Cancelled.into()),
                    result = connect => result?,
                };
                let mut frames_consumed = 0u64;
                let mut bytes_sent = 0u64;
                loop {
                    tokio::select! {
                        _ = cancel.cancelled() => break,
                        _ = hard_cancel.cancelled() => return Err(client_utils::errors::ClientUtilsError::Cancelled.into()),
                        maybe = frame_rx.recv() => {
                            let Some(frame) = maybe else { break; };
                            bytes_sent += frame.payload_bytes_len() as u64;
                            push.send_frame(&frame).await?;
                            frames_consumed += 1;
                        }
                        ready = push.wait_io() => {
                            ready?;
                            push.drain_incoming().await?;
                        }
                    }
                }
                let encrypted = push.is_encrypted();
                push.finish().await?;
                Ok(SinkReport {
                    kind: "srt-push".into(),
                    target: Some(cfg.target.display),
                    frames_consumed,
                    bytes_sent,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    stats: None,
                    detail: Some(serde_json::json!({ "encrypted": encrypted })),
                })
            }
            Endpoint::Rist(ref target) => {
                let connect = rist_client::RistPushSession::connect_with_tap(
                    target.clone(),
                    rist_client::RistClientConfig {
                        session,
                        connect_timeout: cfg.global.connect_timeout,
                    read_idle_timeout: cfg.global.idle_timeout,
                        ..Default::default()
                    },
                    tap,
                );
                let mut push = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return Err(client_utils::errors::ClientUtilsError::Cancelled.into()),
                    result = connect => result?,
                };
                let mut frames_consumed = 0u64;
                let mut bytes_sent = 0u64;
                loop {
                    tokio::select! {
                        _ = cancel.cancelled() => break,
                        _ = hard_cancel.cancelled() => return Err(client_utils::errors::ClientUtilsError::Cancelled.into()),
                        maybe = frame_rx.recv() => {
                            let Some(frame) = maybe else { break; };
                            bytes_sent += frame.payload_bytes_len() as u64;
                            push.send_frame(&frame).await?;
                            frames_consumed += 1;
                        }
                        ready = push.wait_io() => {
                            ready?;
                            push.drain_incoming().await?;
                        }
                    }
                }
                let rexmit = push.rexmit_packets();
                push.finish().await?;
                Ok(SinkReport {
                    kind: "rist-push".into(),
                    target: Some(cfg.target.display),
                    frames_consumed,
                    bytes_sent,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    stats: None,
                    detail: Some(serde_json::json!({ "rexmit_packets": rexmit })),
                })
            }
            Endpoint::Gb28181(target) => {
                let password = target.password.clone().unwrap_or_default();
                let client_cfg = gb28181_client::Gb28181ClientConfig::from_target(&target, password);
                let report = gb28181_client::Gb28181DeviceClient::new(client_cfg)
                    .with_tap(tap)
                    .run(frame_rx, cancel)
                    .await?;
                Ok(SinkReport {
                    kind: "gb28181-push".into(),
                    target: Some(cfg.target.display),
                    frames_consumed: report.frames_sent,
                    bytes_sent: report.bytes_sent,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    stats: None,
                    detail: Some(serde_json::json!({
                        "packets_sent": report.packets_sent,
                    })),
                })
            }
            Endpoint::HttpFlv(_)
            | Endpoint::Httpfmp4(_)
            | Endpoint::HttpTs(_)
            | Endpoint::UdpTs(_)
            | Endpoint::RtpTs(_)
            | Endpoint::Hls(_)
            | Endpoint::Dash(_)
            | Endpoint::Whep(_)
            | Endpoint::Onvif(_) => Err(ClientError::InvalidArgument(
                "a playback protocol cannot be used as a push sink".into(),
            )),
        }
        .map(SinkCompletion::Complete)
    });

    Ok(MediaSinkHandle {
        tx: frame_tx.into(),
        task,
        kind: SinkKind::Network {
            abort: abort_handle,
        },
    })
}
