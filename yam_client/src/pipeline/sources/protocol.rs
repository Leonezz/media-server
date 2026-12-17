use std::time::{Duration, Instant};

use client_utils::{
    http::{DefaultHttpBackend, redact_url_for_debug},
    sink::{ClientControl, SessionOptions, TokioMpscMediaSink},
};
use dash_client::client::{DashClient, DashClientConfig};
use hls_client::client::{HlsClient, HlsClientConfig};
use httpflv_client::client::{HttpFlvClient, HttpFlvClientConfig};
use httpfmp4_client::client::{HttpFmp4Client, HttpFmp4ClientConfig};
use media_core::delivery::{DeliveryPolicy, QueueLimits};
use moq_client::client::{MoqClient, MoqClientConfig, MoqControl};
use moq_formats::{
    primitives::{GroupId, Location, ObjectId},
    transport::params::SubscriptionFilter,
};
use rtmp_client::client::{RtmpClient, RtmpClientConfig};
use rtsp_client::client::{RtspClient, RtspClientConfig};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use url::Url;
use webrtc_client::client::{WebRtcClient, WebRtcClientConfig, WebRtcControl};

use crate::{
    cli::{
        GlobalOpts, IcePolicyChoice, MoqFetchModeChoice, MoqUnderlayChoice, RtspTransportMode,
        TimedLayerSwitch, WhepModeChoice,
    },
    errors::{ClientError, ClientResult},
    pipeline::{MediaSourceHandle, SourceReport, spawn_cancel_bridge},
    tap::ClientTap,
    target::{
        ProtocolKind, build_http_config, build_moq_cert_verification, build_tls_config,
        discover_moq_hashes, map_ice_policy, map_moq_underlay, map_rtsp_transport, map_whep_mode,
        parse_headers, parse_ice_servers, redact_url_str,
    },
};

#[derive(Debug, Clone)]
pub struct ProtocolPullConfig {
    pub url: String,
    pub protocol: ProtocolKind,
    pub global: GlobalOpts,
    pub rtsp_transport: RtspTransportMode,
    pub whep_mode: WhepModeChoice,
    pub ice_policy: IcePolicyChoice,
    pub ice_servers: Vec<String>,
    pub layer: Option<String>,
    pub switch_layer_after: Vec<TimedLayerSwitch>,
    pub auto_layer_after: Option<Duration>,
    pub request_keyframe_after: Option<Duration>,
    pub ice_restart_after: Option<Duration>,
    pub ice_restart_rebind: bool,
    pub moq_underlay: MoqUnderlayChoice,
    pub moq_fetch: Option<MoqFetchModeChoice>,
    pub ordered: bool,
}

pub fn spawn_protocol_pull_source(
    cfg: ProtocolPullConfig,
    tap: ClientTap,
    cancel: CancellationToken,
) -> ClientResult<MediaSourceHandle> {
    let (frame_tx, frame_rx) = mpsc::channel(128);

    let stop = cancel.child_token();
    let cancel = stop.clone();
    let task = tokio::spawn(async move {
        let started = Instant::now();
        let hard_cancel = CancellationToken::new();
        let session = if cfg.ordered {
            let stall_timeout = cfg.global.idle_timeout.max(Duration::from_secs(5));
            SessionOptions {
                delivery: DeliveryPolicy::Ordered {
                    limits: QueueLimits::new(512, 16 * 1024 * 1024, stall_timeout)
                        .expect("valid ordered queue limits"),
                    stall_timeout,
                },
                cancellation: hard_cancel.clone(),
            }
        } else {
            SessionOptions {
                cancellation: hard_cancel.clone(),
                ..Default::default()
            }
        };

        match cfg.protocol {
            ProtocolKind::HttpFlv => {
                let mut http = build_http_config(&cfg.global)?;
                http.connect_timeout = cfg.global.connect_timeout;
                let client_cfg = HttpFlvClientConfig {
                    session,
                    http,
                    read_idle_timeout: cfg.global.idle_timeout,
                    extra_headers: parse_headers(&cfg.global.headers)?,
                    ..Default::default()
                };
                let url = Url::parse(&cfg.url)?;
                let mut sink = TokioMpscMediaSink::new(frame_tx);
                let (ctrl_tx, mut ctrl_rx) = mpsc::channel(8);
                let _stopper = spawn_cancel_bridge(
                    cancel.clone(),
                    hard_cancel.clone(),
                    ctrl_tx,
                    ClientControl::Stop,
                );
                let report = HttpFlvClient::<DefaultHttpBackend>::new(client_cfg)
                    .with_tap(tap)
                    .pull(&url, &mut sink, Some(&mut ctrl_rx))
                    .await?;
                Ok(SourceReport {
                    kind: "httpflv".into(),
                    target: Some(redact_url_str(&cfg.url)),
                    frames_emitted: report.frames_emitted,
                    bytes_received: report.bytes_received,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    detail: Some(serde_json::json!({
                        "status": report.response_head.status,
                        "tags_received": report.tags_received,
                        "final_url": redact_url_for_debug(&report.final_url),
                    })),
                })
            }
            ProtocolKind::Httpfmp4 => {
                let mut http = build_http_config(&cfg.global)?;
                http.connect_timeout = cfg.global.connect_timeout;
                let client_cfg = HttpFmp4ClientConfig {
                    session,
                    http,
                    read_idle_timeout: cfg.global.idle_timeout,
                    extra_headers: parse_headers(&cfg.global.headers)?,
                    ..Default::default()
                };
                let url = Url::parse(&cfg.url)?;
                let mut sink = TokioMpscMediaSink::new(frame_tx);
                let (ctrl_tx, mut ctrl_rx) = mpsc::channel(8);
                let _stopper = spawn_cancel_bridge(
                    cancel.clone(),
                    hard_cancel.clone(),
                    ctrl_tx,
                    ClientControl::Stop,
                );
                let report = HttpFmp4Client::<DefaultHttpBackend>::new(client_cfg)
                    .with_tap(tap)
                    .pull(&url, &mut sink, Some(&mut ctrl_rx))
                    .await?;
                Ok(SourceReport {
                    kind: "httpfmp4".into(),
                    target: Some(redact_url_str(&cfg.url)),
                    frames_emitted: report.frames_emitted,
                    bytes_received: report.bytes_received,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    detail: Some(serde_json::json!({
                        "status": report.response_head.status,
                        "boxes_received": report.boxes_received,
                        "final_url": redact_url_for_debug(&report.final_url),
                    })),
                })
            }
            ProtocolKind::Hls => {
                let mut http = build_http_config(&cfg.global)?;
                http.connect_timeout = cfg.global.connect_timeout;
                let client_cfg = HlsClientConfig {
                    session,
                    http,
                    read_idle_timeout: cfg.global.idle_timeout,
                    extra_headers: parse_headers(&cfg.global.headers)?,
                    low_latency: !cfg.global.no_low_latency,
                    preferred_layer: cfg.layer.clone(),
                    ..Default::default()
                };
                let url = Url::parse(&cfg.url)?;
                let mut sink = TokioMpscMediaSink::new(frame_tx);
                let (ctrl_tx, mut ctrl_rx) = mpsc::channel(8);
                let _stopper = spawn_cancel_bridge(
                    cancel.clone(),
                    hard_cancel.clone(),
                    ctrl_tx.clone(),
                    ClientControl::Stop,
                );
                let sched = spawn_adaptive_http_controls(&cfg, ctrl_tx);
                let report_res = HlsClient::<DefaultHttpBackend>::new(client_cfg)
                    .with_tap(tap)
                    .pull(&url, &mut sink, Some(&mut ctrl_rx))
                    .await;
                for t in sched {
                    t.abort();
                }
                let report = report_res?;
                Ok(SourceReport {
                    kind: "hls".into(),
                    target: Some(redact_url_str(&cfg.url)),
                    frames_emitted: report.frames_emitted,
                    bytes_received: report.bytes_received,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    detail: Some(serde_json::json!({
                        "playlists_fetched": report.playlists_fetched,
                        "segments_fetched": report.segments_fetched,
                        "parts_fetched": report.parts_fetched,
                        "boxes_received": report.boxes_received,
                        "final_url": redact_url_for_debug(&report.final_url),
                    })),
                })
            }
            ProtocolKind::Dash => {
                let mut http = build_http_config(&cfg.global)?;
                http.connect_timeout = cfg.global.connect_timeout;
                let client_cfg = DashClientConfig {
                    session,
                    http,
                    read_idle_timeout: cfg.global.idle_timeout,
                    extra_headers: parse_headers(&cfg.global.headers)?,
                    low_latency: !cfg.global.no_low_latency,
                    preferred_layer: cfg.layer.clone(),
                    ..Default::default()
                };
                let url = Url::parse(&cfg.url)?;
                let mut sink = TokioMpscMediaSink::new(frame_tx);
                let (ctrl_tx, mut ctrl_rx) = mpsc::channel(8);
                let _stopper = spawn_cancel_bridge(
                    cancel.clone(),
                    hard_cancel.clone(),
                    ctrl_tx.clone(),
                    ClientControl::Stop,
                );
                let sched = spawn_adaptive_http_controls(&cfg, ctrl_tx);
                let report_res = DashClient::<DefaultHttpBackend>::new(client_cfg)
                    .with_tap(tap)
                    .pull(&url, &mut sink, Some(&mut ctrl_rx))
                    .await;
                for t in sched {
                    t.abort();
                }
                let report = report_res?;
                Ok(SourceReport {
                    kind: "dash".into(),
                    target: Some(redact_url_str(&cfg.url)),
                    frames_emitted: report.frames_emitted,
                    bytes_received: report.bytes_received,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    detail: Some(serde_json::json!({
                        "manifests_fetched": report.manifests_fetched,
                        "segments_fetched": report.segments_fetched,
                        "chunks_received": report.chunks_received,
                        "boxes_received": report.boxes_received,
                        "final_url": redact_url_for_debug(&report.final_url),
                    })),
                })
            }
            ProtocolKind::Rtmp => {
                let mut client_cfg = RtmpClientConfig {
                    session,
                    connect_timeout: cfg.global.connect_timeout,
                    tls: build_tls_config(&cfg.global)?,
                    ..Default::default()
                };
                client_cfg.engine.read_timeout = cfg.global.idle_timeout;
                let mut sink = TokioMpscMediaSink::new(frame_tx);
                let (ctrl_tx, mut ctrl_rx) = mpsc::channel(8);
                let _stopper = spawn_cancel_bridge(
                    cancel.clone(),
                    hard_cancel.clone(),
                    ctrl_tx,
                    ClientControl::Stop,
                );
                let report = RtmpClient::new(client_cfg)
                    .with_tap(tap)
                    .pull(&cfg.url, &mut sink, Some(&mut ctrl_rx))
                    .await?;
                Ok(SourceReport {
                    kind: "rtmp".into(),
                    target: Some(redact_url_str(&cfg.url)),
                    frames_emitted: report.frames_received,
                    bytes_received: report.total_rx_bytes,
                    elapsed_ms: started.elapsed().as_millis() as u64,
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
                client_cfg.engine.auth = crate::target::build_client_auth(&cfg.global)?;
                client_cfg.engine.read_timeout = cfg.global.idle_timeout;

                let mut sink = TokioMpscMediaSink::new(frame_tx);
                let (ctrl_tx, mut ctrl_rx) = mpsc::channel(8);
                let _stopper = spawn_cancel_bridge(
                    cancel.clone(),
                    hard_cancel.clone(),
                    ctrl_tx.clone(),
                    ClientControl::Stop,
                );
                let kf_task = cfg.request_keyframe_after.map(|after| {
                    let tx = ctrl_tx.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(after).await;
                        let _ = tx.send(ClientControl::RequestKeyFrame).await;
                    })
                });
                let report = RtspClient::new(client_cfg)
                    .with_tap(tap)
                    .pull(&cfg.url, &mut sink, Some(&mut ctrl_rx))
                    .await?;
                if let Some(t) = kf_task {
                    t.abort();
                }
                Ok(SourceReport {
                    kind: "rtsp".into(),
                    target: Some(redact_url_str(&cfg.url)),
                    frames_emitted: report.frames_received,
                    bytes_received: report.total_rx_bytes,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    detail: Some(serde_json::json!({
                        "peer_addr": report.peer_addr.to_string(),
                        "session_id": report.session_id,
                        "rtp_packets_received": report.rtp_packets_received,
                        "udp_fell_back_to_tcp": report.udp_fell_back_to_tcp,
                    })),
                })
            }
            ProtocolKind::Whep => {
                let http = build_http_config(&cfg.global)?;
                let ice_servers = parse_ice_servers(&cfg.ice_servers)?;
                let client_cfg = WebRtcClientConfig {
                    session,
                    http,
                    ice_servers,
                    transport_policy: map_ice_policy(cfg.ice_policy),
                    whep_mode: map_whep_mode(cfg.whep_mode),
                    ice_timeout: cfg.global.idle_timeout,
                    ..Default::default()
                };
                let mut sink = TokioMpscMediaSink::new(frame_tx);
                let (ctrl_tx, ctrl_rx) = mpsc::channel::<WebRtcControl>(16);
                let _stopper = spawn_cancel_bridge(
                    cancel.clone(),
                    hard_cancel.clone(),
                    ctrl_tx.clone(),
                    WebRtcControl::Client(ClientControl::Stop),
                );
                let sched = spawn_whep_controls(&cfg, ctrl_tx);
                let res = WebRtcClient::<DefaultHttpBackend>::new(client_cfg)
                    .with_tap(tap)
                    .pull_with_webrtc_control(&cfg.url, &mut sink, Some(ctrl_rx))
                    .await;
                for t in sched {
                    t.abort();
                }
                res?;
                Ok(SourceReport {
                    kind: "whep".into(),
                    target: Some(redact_url_str(&cfg.url)),
                    frames_emitted: 0,
                    bytes_received: 0,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    detail: None,
                })
            }
            ProtocolKind::MoqRawQuic | ProtocolKind::MoqWebTransport => {
                let discovered = tokio::select! {
                    _ = cancel.cancelled() => return Err(client_utils::errors::ClientUtilsError::Cancelled.into()),
                    result = tokio::time::timeout(cfg.global.connect_timeout, discover_moq_hashes(&cfg.global)) =>
                        result.map_err(|_| ClientError::Timeout("discovering MoQ certificate"))??,
                };
                let cert_verification = build_moq_cert_verification(&cfg.global, &discovered)?;
                let subscription_filter = match cfg.moq_fetch {
                    Some(MoqFetchModeChoice::Absolute) => SubscriptionFilter::AbsoluteStart {
                        start: Location::ZERO,
                    },
                    _ => SubscriptionFilter::LatestObject,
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
                    subscription_filter,
                    ..Default::default()
                };
                let client = MoqClient::new(client_cfg).with_tap(tap);
                if matches!(cfg.moq_fetch, Some(MoqFetchModeChoice::Standalone)) {
                    let cancel_fetch = cancel.clone();
                    let hard_cancel_fetch = hard_cancel.clone();
                    let stopper =
                        tokio_util::task::AbortOnDropHandle::new(tokio::spawn(async move {
                            cancel_fetch.cancelled().await;
                            hard_cancel_fetch.cancel();
                        }));
                    let batch = client
                        .fetch(
                            &cfg.url,
                            "video",
                            Location::ZERO,
                            Location {
                                group: GroupId(10),
                                object: ObjectId(1000),
                            },
                        )
                        .await?;
                    drop(stopper);
                    let objects_len = batch.objects.len();
                    let frames_len = batch.frames.len() as u64;
                    for seq_frame in batch.frames {
                        tokio::select! {
                            _ = cancel.cancelled() => break,
                            res = frame_tx.send(seq_frame.frame) => {
                                if res.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                    return Ok(SourceReport {
                        kind: "moq-fetch".into(),
                        target: Some(redact_url_str(&cfg.url)),
                        frames_emitted: frames_len,
                        bytes_received: 0,
                        elapsed_ms: started.elapsed().as_millis() as u64,
                        detail: Some(serde_json::json!({ "objects_fetched": objects_len })),
                    });
                }

                let sink = TokioMpscMediaSink::new(frame_tx);
                let (ctrl_tx, ctrl_rx) = mpsc::channel::<MoqControl>(16);
                let _stopper = spawn_cancel_bridge(
                    cancel.clone(),
                    hard_cancel.clone(),
                    ctrl_tx.clone(),
                    MoqControl::Client(ClientControl::Stop),
                );
                let sched = spawn_moq_controls(&cfg, ctrl_tx);
                let res = client
                    .pull_with_moq_control(&cfg.url, sink, Some(ctrl_rx))
                    .await;
                for t in sched {
                    t.abort();
                }
                res?;
                Ok(SourceReport {
                    kind: match cfg.protocol {
                        ProtocolKind::MoqWebTransport => "moq-wt".into(),
                        _ => "moq-quic".into(),
                    },
                    target: Some(redact_url_str(&cfg.url)),
                    frames_emitted: 0,
                    bytes_received: 0,
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    detail: None,
                })
            }
            ProtocolKind::Whip | ProtocolKind::Cmaf => Err(ClientError::InvalidArgument(format!(
                "{:?} is an ingest protocol and cannot be used as a pull source",
                cfg.protocol
            ))),
        }
    });

    Ok(MediaSourceHandle {
        stop,
        rx: frame_rx,
        task,
        keyframe_tx: None,
    })
}

fn spawn_adaptive_http_controls(
    cfg: &ProtocolPullConfig,
    tx: mpsc::Sender<ClientControl>,
) -> Vec<tokio::task::JoinHandle<()>> {
    let mut handles = Vec::new();
    for sw in &cfg.switch_layer_after {
        let tx = tx.clone();
        let after = sw.after;
        let rid = sw.rid.clone();
        handles.push(tokio::spawn(async move {
            tokio::time::sleep(after).await;
            let _ = tx.send(ClientControl::SelectLayer(rid)).await;
        }));
    }
    if let Some(after) = cfg.auto_layer_after {
        let tx = tx.clone();
        handles.push(tokio::spawn(async move {
            tokio::time::sleep(after).await;
            let _ = tx.send(ClientControl::SelectLayer(String::new())).await;
        }));
    }
    handles
}

fn spawn_whep_controls(
    cfg: &ProtocolPullConfig,
    tx: mpsc::Sender<WebRtcControl>,
) -> Vec<tokio::task::JoinHandle<()>> {
    let mut handles = Vec::new();
    if let Some(initial) = &cfg.layer {
        let tx = tx.clone();
        let rid = initial.clone();
        handles.push(tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let _ = tx
                .send(WebRtcControl::Client(ClientControl::SelectLayer(rid)))
                .await;
        }));
    }
    for sw in &cfg.switch_layer_after {
        let tx = tx.clone();
        let after = sw.after;
        let rid = sw.rid.clone();
        handles.push(tokio::spawn(async move {
            tokio::time::sleep(after).await;
            let _ = tx
                .send(WebRtcControl::Client(ClientControl::SelectLayer(rid)))
                .await;
        }));
    }
    if let Some(after) = cfg.auto_layer_after {
        let tx = tx.clone();
        handles.push(tokio::spawn(async move {
            tokio::time::sleep(after).await;
            let _ = tx.send(WebRtcControl::AutoLayer).await;
        }));
    }
    if let Some(after) = cfg.request_keyframe_after {
        let tx = tx.clone();
        handles.push(tokio::spawn(async move {
            tokio::time::sleep(after).await;
            let _ = tx
                .send(WebRtcControl::Client(ClientControl::RequestKeyFrame))
                .await;
        }));
    }
    if let Some(after) = cfg.ice_restart_after {
        let tx = tx.clone();
        let rebind = cfg.ice_restart_rebind;
        handles.push(tokio::spawn(async move {
            tokio::time::sleep(after).await;
            let cmd = if rebind {
                WebRtcControl::RebindUdpAndRestart
            } else {
                WebRtcControl::IceRestart
            };
            let _ = tx.send(cmd).await;
        }));
    }
    handles
}

fn spawn_moq_controls(
    cfg: &ProtocolPullConfig,
    tx: mpsc::Sender<MoqControl>,
) -> Vec<tokio::task::JoinHandle<()>> {
    let mut handles = Vec::new();
    if let Some(initial) = &cfg.layer {
        let tx = tx.clone();
        let rid = initial.clone();
        handles.push(tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let _ = tx
                .send(MoqControl::Client(ClientControl::SelectLayer(rid)))
                .await;
        }));
    }
    for sw in &cfg.switch_layer_after {
        let tx = tx.clone();
        let after = sw.after;
        let rid = sw.rid.clone();
        handles.push(tokio::spawn(async move {
            tokio::time::sleep(after).await;
            let _ = tx
                .send(MoqControl::Client(ClientControl::SelectLayer(rid)))
                .await;
        }));
    }
    if let Some(after) = cfg.request_keyframe_after {
        let tx = tx.clone();
        handles.push(tokio::spawn(async move {
            tokio::time::sleep(after).await;
            let _ = tx
                .send(MoqControl::Client(ClientControl::RequestKeyFrame))
                .await;
        }));
    }
    handles
}
