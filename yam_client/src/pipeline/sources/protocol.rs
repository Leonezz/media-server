use std::time::{Duration, Instant};

use client_utils::{
    http::{DefaultHttpBackend, redact_url_for_debug},
    sink::{ClientControl, SessionOptions, TokioMpscMediaSink},
    tap::WireTap,
};
use dash_client::client::{DashClient, DashClientConfig};
use hls_client::client::{HlsClient, HlsClientConfig};
use httpflv_client::client::{HttpFlvClient, HttpFlvClientConfig};
use httpfmp4_client::client::{HttpFmp4Client, HttpFmp4ClientConfig};
use media_core::{MediaFrame, delivery::DeliveryPolicy};
use moq_client::{
    client::{MoqClient, MoqClientConfig},
    engine::{JoiningFetch, MoqFetchBatch},
    errors::MoqClientError,
};
use moq_formats::primitives::{GroupId, Location, ObjectId};
use mpegts_client::{HttpTsClient, HttpTsClientConfig, UdpTsClient, UdpTsClientConfig, UdpTsMode};
use rtmp_client::client::{RtmpClient, RtmpClientConfig};
use rtsp_client::client::{RtspClient, RtspClientConfig};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use webrtc_client::client::{WebRtcClient, WebRtcClientConfig, WebRtcControl};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::{
    cli::{
        GlobalOpts, IcePolicyChoice, MoqFetchModeChoice, MoqUnderlayChoice, RtspTransportMode,
        TimedLayerSwitch, WhepModeChoice,
    },
    errors::{ClientError, ClientResult},
    pipeline::{
        MediaSourceHandle, SourceReport, spawn_cancel_bridge, validate_timeout, with_controls,
    },
    tap::ClientTap,
    target::{
        Direction, Endpoint, PreparedTarget, build_http_config, build_moq_cert_verification,
        build_tls_config, discover_moq_hashes, map_ice_policy, map_rtsp_transport, map_whep_mode,
        moq_underlay_and_report_kind, parse_headers, parse_ice_servers,
    },
};

crate::cli::debug_options!(
    ProtocolPullConfig,
    target,
    rtsp_transport,
    whep_mode,
    ice_policy,
    moq_underlay,
    ordered
);

#[derive(Clone)]
pub struct ProtocolPullConfig {
    pub target: PreparedTarget,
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
    match tap {
        ClientTap::Noop(tap) => spawn_pull_source(cfg, tap, cancel),
        ClientTap::Jsonl(tap) => spawn_pull_source(cfg, tap, cancel),
    }
}

fn spawn_pull_source<T: WireTap + Clone + Sync>(
    cfg: ProtocolPullConfig,
    tap: T,
    cancel: CancellationToken,
) -> ClientResult<MediaSourceHandle> {
    validate_timeout("connect_timeout", cfg.global.connect_timeout)?;
    validate_timeout("idle_timeout", cfg.global.idle_timeout)?;
    if let Some(d) = cfg.auto_layer_after {
        validate_timeout("auto_layer_after", d)?;
    }
    if let Some(d) = cfg.request_keyframe_after {
        validate_timeout("request_keyframe_after", d)?;
    }
    if let Some(d) = cfg.ice_restart_after {
        validate_timeout("ice_restart_after", d)?;
    }
    for switch in &cfg.switch_layer_after {
        validate_timeout("switch_layer_after", switch.after)?;
    }
    let delivery = if cfg.ordered {
        let timeout = cfg
            .global
            .idle_timeout
            .max(DeliveryPolicy::DEFAULT_ORDERED_STALL_TIMEOUT);
        DeliveryPolicy::try_ordered(timeout)
            .map_err(client_utils::errors::ClientUtilsError::Limits)?
    } else {
        DeliveryPolicy::live()
    };
    let (frame_tx, frame_rx) = mpsc::channel(128);

    let stop = cancel.child_token();
    let cancel = stop.clone();
    let task = tokio::spawn(async move {
        let started = Instant::now();
        let hard_cancel = CancellationToken::new();
        let session = SessionOptions {
            delivery,
            cancellation: hard_cancel.clone(),
        };

        match cfg.target.endpoint {
            Endpoint::HttpFlv(ref url) => {
                let mut http = build_http_config(&cfg.global)?;
                http.connect_timeout = cfg.global.connect_timeout;
                let client_cfg = HttpFlvClientConfig {
                    session,
                    http,
                    read_idle_timeout: cfg.global.idle_timeout,
                    extra_headers: parse_headers(&cfg.global.headers)?,
                    ..Default::default()
                };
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
                    .pull(url, &mut sink, Some(&mut ctrl_rx))
                    .await?;
                Ok(SourceReport {
                    kind: "httpflv".into(),
                    target: Some(cfg.target.display),
                    frames_emitted: report.frames_emitted,
                    bytes_received: Some(report.bytes_received),
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    detail: Some(serde_json::json!({
                        "status": report.response_head.status,
                        "tags_received": report.tags_received,
                        "final_url": redact_url_for_debug(&report.final_url),
                    })),
                })
            }
            Endpoint::Httpfmp4(ref url) => {
                let mut http = build_http_config(&cfg.global)?;
                http.connect_timeout = cfg.global.connect_timeout;
                let client_cfg = HttpFmp4ClientConfig {
                    session,
                    http,
                    read_idle_timeout: cfg.global.idle_timeout,
                    extra_headers: parse_headers(&cfg.global.headers)?,
                    ..Default::default()
                };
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
                    .pull(url, &mut sink, Some(&mut ctrl_rx))
                    .await?;
                Ok(SourceReport {
                    kind: "httpfmp4".into(),
                    target: Some(cfg.target.display),
                    frames_emitted: report.frames_emitted,
                    bytes_received: Some(report.bytes_received),
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    detail: Some(super::mp4::with_demux_diagnostics(
                        serde_json::json!({
                            "status": report.response_head.status,
                            "boxes_received": report.boxes_received,
                            "final_url": redact_url_for_debug(&report.final_url),
                        }),
                        report.file_info.as_ref(),
                    )),
                })
            }
            Endpoint::HttpTs(ref url) => {
                let mut http = build_http_config(&cfg.global)?;
                http.connect_timeout = cfg.global.connect_timeout;
                let client_cfg = HttpTsClientConfig {
                    session,
                    http,
                    read_idle_timeout: cfg.global.idle_timeout,
                    extra_headers: parse_headers(&cfg.global.headers)?,
                    ..Default::default()
                };
                let mut sink = TokioMpscMediaSink::new(frame_tx);
                let (ctrl_tx, mut ctrl_rx) = mpsc::channel(8);
                let _stopper = spawn_cancel_bridge(
                    cancel.clone(),
                    hard_cancel.clone(),
                    ctrl_tx,
                    ClientControl::Stop,
                );
                let report = HttpTsClient::<DefaultHttpBackend>::new(client_cfg)
                    .with_tap(tap)
                    .pull(url, &mut sink, Some(&mut ctrl_rx))
                    .await?;
                Ok(SourceReport {
                    kind: "httpts".into(),
                    target: Some(cfg.target.display),
                    frames_emitted: report.frames_emitted,
                    bytes_received: Some(report.bytes_received),
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    detail: Some(serde_json::json!({
                        "status": report.response_head.status,
                        "packets_received": report.packets_received,
                        "cc_discontinuities": report.cc_discontinuities,
                        "final_url": redact_url_for_debug(&report.final_url),
                    })),
                })
            }
            Endpoint::UdpTs(ref url) | Endpoint::RtpTs(ref url) => {
                let is_rtp = matches!(cfg.target.endpoint, Endpoint::RtpTs(_));
                let client_cfg = UdpTsClientConfig {
                    session,
                    mode: if is_rtp {
                        UdpTsMode::RtpMp2t
                    } else {
                        UdpTsMode::Auto
                    },
                    read_idle_timeout: cfg.global.idle_timeout,
                    ..Default::default()
                };
                let mut sink = TokioMpscMediaSink::new(frame_tx);
                let (ctrl_tx, mut ctrl_rx) = mpsc::channel(8);
                let _stopper = spawn_cancel_bridge(
                    cancel.clone(),
                    hard_cancel.clone(),
                    ctrl_tx,
                    ClientControl::Stop,
                );
                let report = UdpTsClient::new(client_cfg)
                    .with_tap(tap)
                    .pull(url, &mut sink, Some(&mut ctrl_rx))
                    .await?;
                Ok(SourceReport {
                    kind: if is_rtp { "rtpts" } else { "udpts" }.into(),
                    target: Some(cfg.target.display),
                    frames_emitted: report.frames_emitted,
                    bytes_received: Some(report.bytes_received),
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    detail: Some(serde_json::json!({
                        "datagrams_received": report.datagrams_received,
                        "packets_received": report.packets_received,
                        "cc_discontinuities": report.cc_discontinuities,
                    })),
                })
            }
            Endpoint::Srt(ref target) => {
                let client_cfg = srt_client::SrtClientConfig {
                    session,
                    connect_timeout: cfg.global.connect_timeout,
                    read_idle_timeout: cfg.global.idle_timeout,
                    ..Default::default()
                };
                let mut sink = TokioMpscMediaSink::new(frame_tx);
                let (ctrl_tx, mut ctrl_rx) = mpsc::channel(8);
                let _stopper = spawn_cancel_bridge(
                    cancel.clone(),
                    hard_cancel.clone(),
                    ctrl_tx,
                    ClientControl::Stop,
                );
                let report = srt_client::SrtClient::new(client_cfg)
                    .with_tap(tap)
                    .pull_target(target.clone(), &mut sink, Some(&mut ctrl_rx))
                    .await?;
                Ok(SourceReport {
                    kind: "srt".into(),
                    target: Some(cfg.target.display),
                    frames_emitted: report.frames_emitted,
                    bytes_received: Some(report.bytes_received),
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    detail: Some(serde_json::json!({
                        "encrypted": report.encrypted,
                        "latency_ms": report.latency_ms,
                        "packets_received": report.packets_received,
                        "cc_discontinuities": report.cc_discontinuities,
                    })),
                })
            }
            Endpoint::Rist(ref target) => {
                let client_cfg = rist_client::RistClientConfig {
                    session,
                    connect_timeout: cfg.global.connect_timeout,
                    read_idle_timeout: cfg.global.idle_timeout,
                    ..Default::default()
                };
                let mut sink = TokioMpscMediaSink::new(frame_tx);
                let (ctrl_tx, mut ctrl_rx) = mpsc::channel(8);
                let _stopper = spawn_cancel_bridge(
                    cancel.clone(),
                    hard_cancel.clone(),
                    ctrl_tx,
                    ClientControl::Stop,
                );
                let report = rist_client::RistClient::new(client_cfg)
                    .with_tap(tap)
                    .pull_target(target.clone(), &mut sink, Some(&mut ctrl_rx))
                    .await?;
                Ok(SourceReport {
                    kind: "rist".into(),
                    target: Some(cfg.target.display),
                    frames_emitted: report.frames_emitted,
                    bytes_received: Some(report.bytes_received),
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    detail: Some(serde_json::json!({
                        "packets_received": report.packets_received,
                        "repaired_packets": report.repaired_packets,
                        "cc_discontinuities": report.cc_discontinuities,
                    })),
                })
            }
            Endpoint::Hls(ref url) => {
                let mut http = build_http_config(&cfg.global)?;
                http.connect_timeout = cfg.global.connect_timeout;
                let mut cenc_keys = mp4_adapter::cenc::CencKeyRing::default();
                for k in &cfg.global.cenc_keys {
                    cenc_keys.insert(k.clone());
                }
                let client_cfg = HlsClientConfig {
                    session,
                    http,
                    read_idle_timeout: cfg.global.idle_timeout,
                    extra_headers: parse_headers(&cfg.global.headers)?,
                    low_latency: !cfg.global.no_low_latency,
                    preferred_layer: cfg.layer.clone(),
                    cenc_keys,
                    pull_subtitles: cfg.global.pull_subtitles,
                    ..Default::default()
                };
                let mut sink = TokioMpscMediaSink::new(frame_tx);
                let (ctrl_tx, mut ctrl_rx) = mpsc::channel(8);
                let _stopper = spawn_cancel_bridge(
                    cancel.clone(),
                    hard_cancel.clone(),
                    ctrl_tx.clone(),
                    ClientControl::Stop,
                );
                let client = HlsClient::<DefaultHttpBackend>::new(client_cfg).with_tap(tap);
                let report = with_controls(
                    client.pull(url, &mut sink, Some(&mut ctrl_rx)),
                    ctrl_tx,
                    adaptive_http_controls(&cfg),
                )
                .await?;
                Ok(SourceReport {
                    kind: "hls".into(),
                    target: Some(cfg.target.display),
                    frames_emitted: report.frames_emitted,
                    bytes_received: Some(report.bytes_received),
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    detail: Some(super::mp4::with_demux_diagnostics(
                        serde_json::json!({
                            "playlists_fetched": report.playlists_fetched,
                            "segments_fetched": report.segments_fetched,
                            "parts_fetched": report.parts_fetched,
                            "boxes_received": report.boxes_received,
                            "final_url": redact_url_for_debug(&report.final_url),
                        }),
                        report.file_info.as_ref(),
                    )),
                })
            }
            Endpoint::Dash(ref url) => {
                let mut http = build_http_config(&cfg.global)?;
                http.connect_timeout = cfg.global.connect_timeout;
                let mut cenc_keys = mp4_adapter::cenc::CencKeyRing::default();
                for k in &cfg.global.cenc_keys {
                    cenc_keys.insert(k.clone());
                }
                let client_cfg = DashClientConfig {
                    session,
                    http,
                    read_idle_timeout: cfg.global.idle_timeout,
                    extra_headers: parse_headers(&cfg.global.headers)?,
                    low_latency: !cfg.global.no_low_latency,
                    preferred_layer: cfg.layer.clone(),
                    cenc_keys,
                    pull_subtitles: cfg.global.pull_subtitles,
                    ..Default::default()
                };
                let mut sink = TokioMpscMediaSink::new(frame_tx);
                let (ctrl_tx, mut ctrl_rx) = mpsc::channel(8);
                let _stopper = spawn_cancel_bridge(
                    cancel.clone(),
                    hard_cancel.clone(),
                    ctrl_tx.clone(),
                    ClientControl::Stop,
                );
                let client = DashClient::<DefaultHttpBackend>::new(client_cfg).with_tap(tap);
                let report = with_controls(
                    client.pull(url, &mut sink, Some(&mut ctrl_rx)),
                    ctrl_tx,
                    adaptive_http_controls(&cfg),
                )
                .await?;
                Ok(SourceReport {
                    kind: "dash".into(),
                    target: Some(cfg.target.display),
                    frames_emitted: report.frames_emitted,
                    bytes_received: Some(report.bytes_received),
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    detail: Some(super::mp4::with_demux_diagnostics(
                        serde_json::json!({
                            "manifests_fetched": report.manifests_fetched,
                            "segments_fetched": report.segments_fetched,
                            "chunks_received": report.chunks_received,
                            "boxes_received": report.boxes_received,
                            "final_url": redact_url_for_debug(&report.final_url),
                        }),
                        report.file_info.as_ref(),
                    )),
                })
            }
            Endpoint::Rtmp(ref url) => {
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
                    .pull(url, &mut sink, Some(&mut ctrl_rx))
                    .await?;
                Ok(SourceReport {
                    kind: "rtmp".into(),
                    target: Some(cfg.target.display),
                    frames_emitted: report.frames_received,
                    bytes_received: Some(report.total_rx_bytes),
                    elapsed_ms: started.elapsed().as_millis() as u64,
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
                let controls = cfg
                    .request_keyframe_after
                    .into_iter()
                    .map(|after| (after, ClientControl::RequestKeyFrame))
                    .collect();
                let client = RtspClient::new(client_cfg).with_tap(tap);
                let report = with_controls(
                    client.pull_target(target, &mut sink, Some(&mut ctrl_rx)),
                    ctrl_tx,
                    controls,
                )
                .await?;
                Ok(SourceReport {
                    kind: "rtsp".into(),
                    target: Some(cfg.target.display),
                    frames_emitted: report.frames_received,
                    bytes_received: Some(report.total_rx_bytes),
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    detail: Some(serde_json::json!({
                        "peer_addr": report.peer_addr.to_string(),
                        "session_established": report.session_established,
                        "rtp_packets_received": report.rtp_packets_received,
                        "udp_fell_back_to_tcp": report.udp_fell_back_to_tcp,
                    })),
                })
            }
            Endpoint::Whep(ref url) => {
                let http = build_http_config(&cfg.global)?;
                let ice_servers = parse_ice_servers(&cfg.ice_servers)?;
                let client_cfg = crate::pipeline::configure_webrtc_interfaces(
                    WebRtcClientConfig {
                        session,
                        http,
                        ice_servers,
                        transport_policy: map_ice_policy(cfg.ice_policy),
                        whep_mode: map_whep_mode(cfg.whep_mode),
                        ice_timeout: cfg.global.idle_timeout,
                        ..Default::default()
                    },
                    url,
                );
                let mut sink = TokioMpscMediaSink::new(frame_tx);
                let (ctrl_tx, ctrl_rx) = mpsc::channel::<WebRtcControl>(16);
                let _stopper = spawn_cancel_bridge(
                    cancel.clone(),
                    hard_cancel.clone(),
                    ctrl_tx.clone(),
                    WebRtcControl::Client(ClientControl::Stop),
                );
                let client = WebRtcClient::<DefaultHttpBackend>::new(client_cfg).with_tap(tap);
                let report = with_controls(
                    client.pull_with_webrtc_control(url, &mut sink, Some(ctrl_rx)),
                    ctrl_tx,
                    whep_controls(&cfg),
                )
                .await?;
                Ok(SourceReport {
                    kind: "whep".into(),
                    target: Some(cfg.target.display),
                    frames_emitted: report.frames_delivered,
                    bytes_received: Some(report.bytes_received),
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    detail: None,
                })
            }
            Endpoint::Moq(target) => {
                let discovered = tokio::select! {
                    _ = cancel.cancelled() => return Err(client_utils::errors::ClientUtilsError::Cancelled.into()),
                    result = discover_moq_hashes(&cfg.global) => result?,
                };
                let cert_verification = build_moq_cert_verification(&cfg.global, &discovered)?;
                let joining_fetch = match cfg.moq_fetch {
                    Some(MoqFetchModeChoice::Relative) => {
                        Some(JoiningFetch::Relative { start_offset: 1 })
                    }
                    Some(MoqFetchModeChoice::Absolute) => Some(JoiningFetch::Absolute {
                        start_group: GroupId(0),
                    }),
                    Some(MoqFetchModeChoice::Standalone) | None => None,
                };
                let (underlay, kind) =
                    moq_underlay_and_report_kind(cfg.moq_underlay, &target, Direction::Pull);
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
                    joining_fetch,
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
                    let end = Location {
                        group: GroupId(10),
                        object: ObjectId(1000),
                    };
                    let batch = client
                        .fetch_target(target, "video", Location::ZERO, end)
                        .await
                        .ctx(ClientError::MoqFetch, |e| {
                            frame!(
                                "client.moq_fetch",
                                end_group = end.group.0,
                                end_object = end.object.0
                            )
                            .with_reason(e.diagnostic())
                        })?;
                    drop(stopper);
                    let objects_len = batch.objects.len();
                    let bytes_received = batch.bytes_received;
                    let frames_len = deliver_fetch(batch, &frame_tx, &cancel).await?;
                    return Ok(SourceReport {
                        kind: "moq-fetch".into(),
                        target: Some(cfg.target.display),
                        frames_emitted: frames_len,
                        bytes_received: Some(bytes_received),
                        elapsed_ms: started.elapsed().as_millis() as u64,
                        detail: Some(serde_json::json!({ "objects_fetched": objects_len })),
                    });
                }

                let sink = TokioMpscMediaSink::new(frame_tx);
                let (ctrl_tx, ctrl_rx) = mpsc::channel(16);
                let _stopper = spawn_cancel_bridge(
                    cancel.clone(),
                    hard_cancel.clone(),
                    ctrl_tx.clone(),
                    ClientControl::Stop,
                );
                let report = with_controls(
                    client.pull_target(target, sink, Some(ctrl_rx)),
                    ctrl_tx,
                    live_controls(
                        cfg.layer.as_deref(),
                        &cfg.switch_layer_after,
                        cfg.request_keyframe_after,
                    )
                    .collect(),
                )
                .await?;
                Ok(SourceReport {
                    kind: kind.into(),
                    target: Some(cfg.target.display),
                    frames_emitted: report.frames_delivered,
                    bytes_received: Some(report.bytes_received),
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    detail: None,
                })
            }
            Endpoint::Onvif(url) => {
                let tls = build_tls_config(&cfg.global)?;
                let mut onvif_cfg = onvif_client::OnvifClientConfig::new(url);
                onvif_cfg.connect_timeout = cfg.global.connect_timeout;
                onvif_cfg.soap_timeout = cfg.global.idle_timeout;
                onvif_cfg.tls = tls.clone();
                if let Some(basic) = &cfg.global.basic
                    && let Some((u, p)) = basic.split_once(':')
                {
                    onvif_cfg.username = Some(u.to_owned());
                    onvif_cfg.password = Some(p.to_owned());
                }
                let mut onvif =
                    onvif_client::OnvifClient::<DefaultHttpBackend>::try_new(onvif_cfg)?
                        .with_tap(tap);
                let rtsp_url = onvif.resolve_rtsp_uri(None).await?;
                let mut client_cfg = RtspClientConfig {
                    session,
                    connect_timeout: cfg.global.connect_timeout,
                    tls,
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
                let report = onvif
                    .pull_rtsp(&rtsp_url, client_cfg, &mut sink, Some(&mut ctrl_rx))
                    .await?;
                Ok(SourceReport {
                    kind: "onvif".into(),
                    target: Some(cfg.target.display),
                    frames_emitted: report.frames_received,
                    bytes_received: Some(report.total_rx_bytes),
                    elapsed_ms: started.elapsed().as_millis() as u64,
                    detail: None,
                })
            }
            Endpoint::Whip(_) | Endpoint::Cmaf(_) | Endpoint::Gb28181(_) => {
                Err(ClientError::InvalidArgument(
                    "an ingest protocol cannot be used as a pull source".into(),
                ))
            }
        }
    });

    Ok(MediaSourceHandle {
        stop,
        rx: frame_rx,
        task,
        keyframe_tx: None,
    })
}

async fn deliver_fetch(
    batch: MoqFetchBatch,
    tx: &mpsc::Sender<MediaFrame>,
    cancel: &CancellationToken,
) -> ClientResult<u64> {
    let objects = batch.objects.len();
    drop(batch.objects);
    let mut delivered = 0;
    for item in batch.frame_prefix {
        tokio::select! {
            _ = cancel.cancelled() => break,
            result = tx.send(item.frame) => {
                if result.is_err() {
                    break;
                }
                delivered += 1;
            }
        }
    }
    batch
        .decode_result
        .map_err(MoqClientError::Object)
        .ctx(ClientError::MoqFetch, |e| {
            frame!("client.deliver_moq_fetch", objects, delivered).with_reason(e.diagnostic())
        })?;
    Ok(delivered)
}

fn layer_switches(
    switches: &[TimedLayerSwitch],
) -> impl Iterator<Item = (Duration, ClientControl)> + '_ {
    switches
        .iter()
        .map(|sw| (sw.after, ClientControl::SelectLayer(sw.rid.clone())))
}

fn adaptive_http_controls(cfg: &ProtocolPullConfig) -> Vec<(Duration, ClientControl)> {
    let mut controls: Vec<_> = layer_switches(&cfg.switch_layer_after).collect();
    if let Some(after) = cfg.auto_layer_after {
        controls.push((after, ClientControl::SelectLayer(String::new())));
    }
    controls
}

fn live_controls<'a>(
    layer: Option<&'a str>,
    switches: &'a [TimedLayerSwitch],
    request_keyframe_after: Option<Duration>,
) -> impl Iterator<Item = (Duration, ClientControl)> + 'a {
    let initial = layer.into_iter().map(|rid| {
        (
            Duration::from_millis(200),
            ClientControl::SelectLayer(rid.to_owned()),
        )
    });
    let keyframe = request_keyframe_after.map(|after| (after, ClientControl::RequestKeyFrame));
    initial.chain(layer_switches(switches)).chain(keyframe)
}

fn whep_controls(cfg: &ProtocolPullConfig) -> Vec<(Duration, WebRtcControl)> {
    let mut controls: Vec<_> = live_controls(
        cfg.layer.as_deref(),
        &cfg.switch_layer_after,
        cfg.request_keyframe_after,
    )
    .map(|(after, cmd)| (after, WebRtcControl::Client(cmd)))
    .collect();
    if let Some(after) = cfg.auto_layer_after {
        controls.push((after, WebRtcControl::AutoLayer));
    }
    if let Some(after) = cfg.ice_restart_after {
        let cmd = if cfg.ice_restart_rebind {
            WebRtcControl::RebindUdpAndRestart
        } else {
            WebRtcControl::IceRestart
        };
        controls.push((after, cmd));
    }
    controls
}

#[tokio::test]
async fn standalone_fetch_delivers_the_prefix_and_reports_failed_media() {
    use client_utils::sink::SequencedMediaFrame;
    use moq_client::errors::ObjectFailure;
    use yams_diagnostics::{ContextError, find_source, reason};

    let prefix = || {
        vec![SequencedMediaFrame {
            frame_seq: 1,
            received_at: Instant::now(),
            frame: MediaFrame::Metadata {
                timestamp_nano: 7,
                metadata: Default::default(),
            },
        }]
    };
    let (tx, mut rx) = mpsc::channel(1);
    let error = ContextError::with_frame(
        std::io::Error::other("PRIVATE_CONTENT"),
        frame!("moq.fetch_object", object = 2u64).with_reason(reason!("moq.test_corrupt")),
    )
    .into_variant(ObjectFailure::Fetch);
    let cancel = CancellationToken::new();
    let err = deliver_fetch(
        MoqFetchBatch {
            objects: vec![],
            frame_prefix: prefix(),
            decode_result: Err(error.into()),
            bytes_received: 128,
            bytes_sent: 64,
        },
        &tx,
        &cancel,
    )
    .await
    .unwrap_err();
    assert_eq!(rx.try_recv().unwrap().get_presentation_timestamp_ns(), 7);
    assert!(matches!(err, ClientError::MoqFetch(_)));
    assert!(find_source::<std::io::Error>(&err).is_some());
    let report = err.public_message();
    for part in [
        "client.deliver_moq_fetch",
        "delivered=1",
        "object=2",
        "moq.test_corrupt",
    ] {
        assert!(report.contains(part), "{report}");
    }
    assert!(!report.contains("PRIVATE_CONTENT"));
    drop(rx);
    assert_eq!(
        deliver_fetch(
            MoqFetchBatch {
                objects: vec![],
                frame_prefix: prefix(),
                decode_result: Ok(()),
                bytes_received: 0,
                bytes_sent: 0,
            },
            &tx,
            &cancel
        )
        .await
        .unwrap(),
        0
    );
}
