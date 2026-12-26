use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use url::Url;
use yams_diagnostics::{ResultExt, frame};

use crate::{
    cli::{
        AudioCodecExpect, GlobalOpts, IcePolicyChoice, MatrixArgs, MatrixEgress, MatrixIngest,
        MoqPublishModeChoice, MoqPullPlan, MoqUnderlayChoice, PullAssertions, RtspTransportMode,
        SimulcastSpec, SyntheticArgs, TimedLayerSwitch, VideoCodecExpect, WhepModeChoice,
    },
    errors::{ClientError, ClientResult},
    pipeline::{
        MediaSinkHandle, MediaSourceHandle, run_fanout_pump,
        sinks::{
            protocol::{ProtocolPushConfig, spawn_protocol_push_sink},
            stats::{StatsSnapshot, evaluate_assertions, spawn_stats_sink},
        },
        sources::{
            protocol::{ProtocolPullConfig, spawn_protocol_pull_source},
            synthetic::spawn_synthetic_source,
        },
        validate_timeout,
    },
    tap::ClientTap,
    target::{
        Direction, PreparedTarget, ProtocolKind, build_http_config, fetch_server_info,
        http_get_json,
    },
};

#[derive(Debug, Clone, Serialize)]
pub struct MatrixCaseResult {
    pub name: String,
    pub ingest: String,
    pub egress: String,
    pub passed: bool,
    pub introspected: bool,
    pub cleaned_up: bool,
    pub stats: Option<StatsSnapshot>,
    pub error: Option<String>,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct MatrixReport {
    pub http_url: String,
    pub total: usize,
    pub passed: usize,
    pub failed: usize,
    pub cases: Vec<MatrixCaseResult>,
}

pub async fn execute(mut global: GlobalOpts, args: MatrixArgs) -> ClientResult<MatrixReport> {
    super::reject_tap_out(&global, "matrix")?;
    validate_timeout("connect_timeout", global.connect_timeout)?;
    validate_timeout("idle_timeout", global.idle_timeout)?;
    let group_budget = matrix_group_budget(args.case_duration, args.egress.len())?;
    let http_url = Url::parse(&args.http)?;
    let host = http_url
        .host_str()
        .ok_or_else(|| ClientError::InvalidArgument("matrix --http URL missing host".into()))?
        .to_owned();
    let http_scheme = http_url.scheme().to_owned();
    let http_port = http_url.port_or_known_default().unwrap_or(8000);
    let http_base = format!("{http_scheme}://{host}:{http_port}");

    let http_cfg = build_http_config(&global)?;
    let server_info = fetch_server_info(&http_base, &http_cfg).await?;

    let rtmp_port = args.rtmp_port.unwrap_or(server_info.rtmp.port);
    let rtsp_port = args.rtsp_port.unwrap_or(server_info.rtsp.port);
    let moq_port = args.moq_port.unwrap_or(server_info.moq.port);
    for h in &server_info.moq.cert_sha256_hashes {
        if !global.cert_sha256.contains(h) {
            global.cert_sha256.push(h.clone());
        }
    }

    let mut cases = Vec::new();
    let mut seq = 0usize;

    for &ingest in &args.ingest {
        seq += 1;
        let stream = format!("{}_{seq}", args.stream_prefix);
        let ingest_cases = run_ingest_group(
            &global,
            &http_base,
            &host,
            rtmp_port,
            rtsp_port,
            moq_port,
            &server_info.moq.webtransport_path,
            &stream,
            ingest,
            &args.egress,
            args.case_duration,
            group_budget,
        )
        .await;
        cases.extend(ingest_cases);
    }

    if args.include_advanced {
        seq += 1;
        cases.push(
            run_simulcast_case(
                &global,
                &http_base,
                &format!("{}_{seq}_sim", args.stream_prefix),
                args.case_duration,
            )
            .await,
        );
        seq += 1;
        cases.push(
            run_ice_restart_case(
                &global,
                &http_base,
                &format!("{}_{seq}_restart", args.stream_prefix),
                args.case_duration,
            )
            .await,
        );
        seq += 1;
        cases.push(
            run_ice_tcp_case(
                &global,
                &http_base,
                &format!("{}_{seq}_icetcp", args.stream_prefix),
                args.case_duration,
            )
            .await,
        );
        seq += 1;
        cases.push(
            run_moq_fetch_case(
                &global,
                &http_base,
                &host,
                moq_port,
                &server_info.moq.webtransport_path,
                &format!("{}_{seq}_fetch", args.stream_prefix),
            )
            .await,
        );
    }

    let passed = cases.iter().filter(|c| c.passed).count();
    let total = cases.len();
    Ok(MatrixReport {
        http_url: http_base,
        total,
        passed,
        failed: total - passed,
        cases,
    })
}

fn matrix_group_budget(case_duration: Duration, egress_count: usize) -> ClientResult<Duration> {
    validate_timeout("case_duration", case_duration)?;
    let mult = u32::try_from(egress_count)
        .ok()
        .and_then(|n| n.checked_add(2))
        .ok_or_else(|| {
            ClientError::InvalidArgument(
                "case_duration budget overflows representable clock range".into(),
            )
        })?;
    let budget = case_duration
        .checked_mul(mult)
        .and_then(|d| d.checked_add(Duration::from_secs(10)))
        .ok_or_else(|| {
            ClientError::InvalidArgument(
                "case_duration budget overflows representable clock range".into(),
            )
        })?;
    validate_timeout("case_duration", budget)?;
    Ok(budget)
}

fn matrix_synthetic_args() -> SyntheticArgs {
    SyntheticArgs {
        gop: 15,
        ..Default::default()
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_ingest_group(
    global: &GlobalOpts,
    http_base: &str,
    host: &str,
    rtmp_port: u16,
    rtsp_port: u16,
    moq_port: u16,
    moq_wt_path: &str,
    stream: &str,
    ingest: MatrixIngest,
    egresses: &[MatrixEgress],
    case_duration: Duration,
    total_budget: Duration,
) -> Vec<MatrixCaseResult> {
    if egresses.is_empty() {
        return Vec::new();
    }
    let (in_proto, in_url) = ingest_endpoint(
        http_base,
        host,
        rtmp_port,
        rtsp_port,
        moq_port,
        moq_wt_path,
        stream,
        ingest,
    );

    let push_cancel = CancellationToken::new();
    let publisher =
        PreparedTarget::parse(&in_url, Some(in_proto), Direction::Push).and_then(|target| {
            let source = spawn_synthetic_source(matrix_synthetic_args(), push_cancel.clone())?;
            Ok((target, source))
        });
    let (target, push_src) = match publisher {
        Ok(s) => s,
        Err(e) => {
            return egresses
                .iter()
                .map(|&egress| {
                    failed_case(
                        format!("{ingest:?}->{egress:?}"),
                        ingest,
                        egress,
                        Instant::now(),
                        e.public_message(),
                    )
                })
                .collect();
        }
    };
    let push_cfg = ProtocolPushConfig {
        target,
        global: global.clone(),
        rtsp_transport: RtspTransportMode::Tcp,
        ice_policy: IcePolicyChoice::UdpAndTcp,
        ice_servers: Vec::new(),
        ice_restart_after: None,
        ice_restart_rebind: false,
        simulcast: Vec::new(),
        moq_underlay: MoqUnderlayChoice::Auto,
        moq_publish_mode: MoqPublishModeChoice::Publish,
        keyframe_tx: push_src.keyframe_tx.clone(),
    };
    let push_sink =
        match spawn_protocol_push_sink(push_cfg, ClientTap::default(), push_cancel.clone()) {
            Ok(s) => s,
            Err(e) => {
                push_cancel.cancel();
                return egresses
                    .iter()
                    .map(|&egress| {
                        failed_case(
                            format!("{ingest:?}->{egress:?}"),
                            ingest,
                            egress,
                            Instant::now(),
                            e.public_message(),
                        )
                    })
                    .collect();
            }
        };
    let mut push_handle = tokio::spawn(run_fanout_pump(
        push_src,
        vec![push_sink],
        Some(total_budget),
        None,
        push_cancel.clone(),
    ));

    let activation = StreamCheck::Active
        .wait(http_base, stream, global, Duration::from_secs(6))
        .await;

    let mut results = Vec::with_capacity(egresses.len());
    for &egress in egresses {
        let started = Instant::now();
        let name = format!("{ingest:?}->{egress:?}");
        if let Err(error) = &activation {
            results.push(failed_case(
                name,
                ingest,
                egress,
                started,
                error.public_message(),
            ));
            continue;
        }

        let (out_proto, out_url, whep_mode, expect_audio) = egress_endpoint(
            http_base,
            host,
            rtmp_port,
            rtsp_port,
            moq_port,
            moq_wt_path,
            stream,
            egress,
        );
        let target = match PreparedTarget::parse(&out_url, Some(out_proto), Direction::Pull) {
            Ok(target) => target,
            Err(error) => {
                results.push(failed_case(
                    name,
                    ingest,
                    egress,
                    started,
                    error.public_message(),
                ));
                continue;
            }
        };
        let pull_cancel = CancellationToken::new();
        let pull_cfg = ProtocolPullConfig {
            target,
            global: global.clone(),
            rtsp_transport: RtspTransportMode::Tcp,
            whep_mode,
            ice_policy: IcePolicyChoice::UdpAndTcp,
            ice_servers: Vec::new(),
            layer: None,
            switch_layer_after: Vec::new(),
            auto_layer_after: None,
            request_keyframe_after: None,
            ice_restart_after: None,
            ice_restart_rebind: false,
            moq_underlay: MoqUnderlayChoice::Auto,
            moq: Default::default(),
            ordered: false,
        };

        let pull_res =
            match spawn_protocol_pull_source(pull_cfg, ClientTap::default(), pull_cancel.clone()) {
                Ok(src) => {
                    let stats_sink: MediaSinkHandle = spawn_stats_sink("matrix-stats");
                    run_fanout_pump(
                        src,
                        vec![stats_sink],
                        Some(case_duration),
                        None,
                        pull_cancel.clone(),
                    )
                    .await
                }
                Err(e) => Err(e),
            };

        let (stats, err) = match pull_res {
            Ok(pull_rep) => {
                let snap = pull_rep.sinks[0].stats.clone();
                let assertions = PullAssertions {
                    expect_video: Some(VideoCodecExpect::H264),
                    expect_audio: Some(expect_audio),
                    min_video_frames: Some(5),
                    min_audio_frames: if matches!(expect_audio, AudioCodecExpect::None) {
                        None
                    } else {
                        Some(5)
                    },
                    max_ttff_ms: Some(4000),
                    check_monotonic_pts: false,
                };
                match snap.as_ref().map(|s| evaluate_assertions(s, &assertions)) {
                    Some(Ok(())) => (snap, None),
                    Some(Err(failures)) => (snap, Some(failures.join("; "))),
                    None => (None, Some("missing stats snapshot".into())),
                }
            }
            Err(e) => (None, Some(format!("pull error: {}", e.public_message()))),
        };

        results.push(MatrixCaseResult {
            name,
            ingest: format!("{ingest:?}"),
            egress: format!("{egress:?}"),
            passed: err.is_none(),
            introspected: true,
            cleaned_up: false,
            stats,
            error: err,
            elapsed_ms: started.elapsed().as_millis() as u64,
        });
    }

    push_cancel.cancel();
    let push_res = (&mut push_handle).await;
    let cleanup = StreamCheck::Removed
        .wait(http_base, stream, global, Duration::from_secs(4))
        .await;

    let push_err = publisher_error(push_res);

    let cleanup_err = cleanup.err().map(|error| error.public_message());
    for res in &mut results {
        res.cleaned_up = cleanup_err.is_none();
        res.error = case_error([res.error.take(), push_err.clone(), cleanup_err.clone()]);
        res.passed = res.error.is_none();
    }

    results
}

fn spawn_advanced_source(
    (push_kind, push_url): (ProtocolKind, String),
    (pull_kind, pull_url): (ProtocolKind, String),
    synthetic: SyntheticArgs,
    cancel: CancellationToken,
) -> ClientResult<(MediaSourceHandle, PreparedTarget, PreparedTarget)> {
    let push = PreparedTarget::parse(&push_url, Some(push_kind), Direction::Push)?;
    let pull = PreparedTarget::parse(&pull_url, Some(pull_kind), Direction::Pull)?;
    let source = spawn_synthetic_source(synthetic, cancel)?;
    Ok((source, push, pull))
}

fn spawn_webrtc_source(
    http_base: &str,
    stream: &str,
    synthetic: SyntheticArgs,
    cancel: CancellationToken,
) -> ClientResult<(MediaSourceHandle, PreparedTarget, PreparedTarget)> {
    spawn_advanced_source(
        (
            ProtocolKind::Whip,
            format!("{http_base}/webrtc/v1/whip/live/{stream}"),
        ),
        (
            ProtocolKind::Whep,
            format!("{http_base}/webrtc/v1/whep/live/{stream}"),
        ),
        synthetic,
        cancel,
    )
}

async fn run_simulcast_case(
    global: &GlobalOpts,
    http_base: &str,
    stream: &str,
    case_duration: Duration,
) -> MatrixCaseResult {
    let started = Instant::now();
    let push_cancel = CancellationToken::new();
    let layers = vec![
        SimulcastSpec {
            rid: "l".into(),
            width: 160,
            height: 96,
            bitrate_bps: 150_000,
        },
        SimulcastSpec {
            rid: "h".into(),
            width: 320,
            height: 192,
            bitrate_bps: 450_000,
        },
    ];
    let syn_args = SyntheticArgs {
        gop: 15,
        simulcast: layers.clone(),
        ..Default::default()
    };
    let (push_src, push_target, pull_target) =
        match spawn_webrtc_source(http_base, stream, syn_args, push_cancel.clone()) {
            Ok(s) => s,
            Err(e) => {
                return MatrixCaseResult {
                    name: "Advanced:SimulcastSwitch".into(),
                    ingest: "Whip(Simulcast)".into(),
                    egress: "Whep(Switch l->h)".into(),
                    passed: false,
                    introspected: false,
                    cleaned_up: false,
                    stats: None,
                    error: Some(e.public_message()),
                    elapsed_ms: started.elapsed().as_millis() as u64,
                };
            }
        };
    let push_cfg = ProtocolPushConfig {
        target: push_target,
        global: global.clone(),
        rtsp_transport: RtspTransportMode::Tcp,
        ice_policy: IcePolicyChoice::UdpAndTcp,
        ice_servers: Vec::new(),
        ice_restart_after: None,
        ice_restart_rebind: false,
        simulcast: layers,
        moq_underlay: MoqUnderlayChoice::Auto,
        moq_publish_mode: MoqPublishModeChoice::Publish,
        keyframe_tx: push_src.keyframe_tx.clone(),
    };
    let push_sink =
        match spawn_protocol_push_sink(push_cfg, ClientTap::default(), push_cancel.clone()) {
            Ok(s) => s,
            Err(e) => {
                push_cancel.cancel();
                return MatrixCaseResult {
                    name: "Advanced:SimulcastSwitch".into(),
                    ingest: "Whip(Simulcast)".into(),
                    egress: "Whep(Switch l->h)".into(),
                    passed: false,
                    introspected: false,
                    cleaned_up: false,
                    stats: None,
                    error: Some(e.public_message()),
                    elapsed_ms: started.elapsed().as_millis() as u64,
                };
            }
        };
    let push_task = tokio::spawn(run_fanout_pump(
        push_src,
        vec![push_sink],
        Some(case_duration.saturating_add(Duration::from_secs(5))),
        None,
        push_cancel.clone(),
    ));

    let activation = StreamCheck::Active
        .wait(http_base, stream, global, Duration::from_secs(6))
        .await;

    let pull_cancel = CancellationToken::new();
    let pull_cfg = ProtocolPullConfig {
        target: pull_target,
        global: global.clone(),
        rtsp_transport: RtspTransportMode::Tcp,
        whep_mode: WhepModeChoice::ClientOffer,
        ice_policy: IcePolicyChoice::UdpAndTcp,
        ice_servers: Vec::new(),
        layer: Some("l".into()),
        switch_layer_after: vec![TimedLayerSwitch {
            after: Duration::from_millis(1200),
            rid: "h".into(),
        }],
        auto_layer_after: None,
        request_keyframe_after: None,
        ice_restart_after: None,
        ice_restart_rebind: false,
        moq_underlay: MoqUnderlayChoice::Auto,
        moq: Default::default(),
        ordered: false,
    };
    let pull_res =
        match spawn_protocol_pull_source(pull_cfg, ClientTap::default(), pull_cancel.clone()) {
            Ok(src) => {
                let stats = spawn_stats_sink("matrix-sim");
                run_fanout_pump(
                    src,
                    vec![stats],
                    Some(case_duration.max(Duration::from_millis(2600))),
                    None,
                    pull_cancel.clone(),
                )
                .await
            }
            Err(e) => Err(e),
        };
    push_cancel.cancel();
    let push_err = publisher_error(push_task.await);
    let cleanup = StreamCheck::Removed
        .wait(http_base, stream, global, Duration::from_secs(4))
        .await;

    let (stats, err) = match pull_res {
        Ok(rep) => {
            let s = rep.sinks[0].stats.clone();
            let ok = s.as_ref().is_some_and(|st| st.video_frames >= 5);
            (
                s,
                if ok {
                    None
                } else {
                    Some("simulcast switch did not receive expected video frames".into())
                },
            )
        }
        Err(e) => (None, Some(e.public_message())),
    };
    let err = case_error([
        activation.as_ref().err().map(ClientError::public_message),
        err,
        push_err,
        cleanup.as_ref().err().map(ClientError::public_message),
    ]);

    MatrixCaseResult {
        name: "Advanced:SimulcastSwitch".into(),
        ingest: "Whip(Simulcast)".into(),
        egress: "Whep(Switch l->h)".into(),
        passed: err.is_none(),
        introspected: activation.is_ok(),
        cleaned_up: cleanup.is_ok(),
        stats,
        error: err,
        elapsed_ms: started.elapsed().as_millis() as u64,
    }
}

async fn run_ice_restart_case(
    global: &GlobalOpts,
    http_base: &str,
    stream: &str,
    case_duration: Duration,
) -> MatrixCaseResult {
    run_whep_control_advanced_case(
        global,
        http_base,
        stream,
        case_duration.max(Duration::from_millis(2500)),
        "Advanced:IceRestart",
        "Whip",
        "Whep(IceRestart)",
        IcePolicyChoice::UdpAndTcp,
        Some(Duration::from_millis(900)),
        true,
    )
    .await
}

async fn run_ice_tcp_case(
    global: &GlobalOpts,
    http_base: &str,
    stream: &str,
    case_duration: Duration,
) -> MatrixCaseResult {
    run_whep_control_advanced_case(
        global,
        http_base,
        stream,
        case_duration.max(Duration::from_millis(2000)),
        "Advanced:IceTcp",
        "Whip(TcpOnly)",
        "Whep(TcpOnly)",
        IcePolicyChoice::TcpOnly,
        None,
        false,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_whep_control_advanced_case(
    global: &GlobalOpts,
    http_base: &str,
    stream: &str,
    duration: Duration,
    name: &str,
    ingest_label: &str,
    egress_label: &str,
    ice_policy: IcePolicyChoice,
    ice_restart_after: Option<Duration>,
    ice_restart_rebind: bool,
) -> MatrixCaseResult {
    let started = Instant::now();
    let push_cancel = CancellationToken::new();
    let (push_src, push_target, pull_target) = match spawn_webrtc_source(
        http_base,
        stream,
        matrix_synthetic_args(),
        push_cancel.clone(),
    ) {
        Ok(s) => s,
        Err(e) => {
            return MatrixCaseResult {
                name: name.into(),
                ingest: ingest_label.into(),
                egress: egress_label.into(),
                passed: false,
                introspected: false,
                cleaned_up: false,
                stats: None,
                error: Some(e.public_message()),
                elapsed_ms: started.elapsed().as_millis() as u64,
            };
        }
    };
    let push_cfg = ProtocolPushConfig {
        target: push_target,
        global: global.clone(),
        rtsp_transport: RtspTransportMode::Tcp,
        ice_policy,
        ice_servers: Vec::new(),
        ice_restart_after: None,
        ice_restart_rebind: false,
        simulcast: Vec::new(),
        moq_underlay: MoqUnderlayChoice::Auto,
        moq_publish_mode: MoqPublishModeChoice::Publish,
        keyframe_tx: push_src.keyframe_tx.clone(),
    };
    let push_sink =
        match spawn_protocol_push_sink(push_cfg, ClientTap::default(), push_cancel.clone()) {
            Ok(s) => s,
            Err(e) => {
                push_cancel.cancel();
                return MatrixCaseResult {
                    name: name.into(),
                    ingest: ingest_label.into(),
                    egress: egress_label.into(),
                    passed: false,
                    introspected: false,
                    cleaned_up: false,
                    stats: None,
                    error: Some(e.public_message()),
                    elapsed_ms: started.elapsed().as_millis() as u64,
                };
            }
        };
    let push_task = tokio::spawn(run_fanout_pump(
        push_src,
        vec![push_sink],
        Some(duration.saturating_add(Duration::from_secs(5))),
        None,
        push_cancel.clone(),
    ));
    let activation = StreamCheck::Active
        .wait(http_base, stream, global, Duration::from_secs(6))
        .await;

    let pull_cancel = CancellationToken::new();
    let pull_cfg = ProtocolPullConfig {
        target: pull_target,
        global: global.clone(),
        rtsp_transport: RtspTransportMode::Tcp,
        whep_mode: WhepModeChoice::ClientOffer,
        ice_policy,
        ice_servers: Vec::new(),
        layer: None,
        switch_layer_after: Vec::new(),
        auto_layer_after: None,
        request_keyframe_after: None,
        ice_restart_after,
        ice_restart_rebind,
        moq_underlay: MoqUnderlayChoice::Auto,
        moq: Default::default(),
        ordered: false,
    };
    let pull_res =
        match spawn_protocol_pull_source(pull_cfg, ClientTap::default(), pull_cancel.clone()) {
            Ok(src) => {
                let stats = spawn_stats_sink("matrix-adv");
                run_fanout_pump(src, vec![stats], Some(duration), None, pull_cancel.clone()).await
            }
            Err(e) => Err(e),
        };
    push_cancel.cancel();
    let push_err = publisher_error(push_task.await);
    let cleanup = StreamCheck::Removed
        .wait(http_base, stream, global, Duration::from_secs(4))
        .await;

    let (stats, err) = match pull_res {
        Ok(rep) => {
            let s = rep.sinks[0].stats.clone();
            let ok = s
                .as_ref()
                .is_some_and(|st| st.video_frames >= 5 && st.audio_frames >= 5);
            let msg = if ok {
                None
            } else {
                Some(format!(
                    "missing audio or video frames (frames={:?})",
                    s.as_ref().map(|x| (x.video_frames, x.audio_frames))
                ))
            };
            (s, msg)
        }
        Err(e) => (None, Some(e.public_message())),
    };
    let err = case_error([
        activation.as_ref().err().map(ClientError::public_message),
        err,
        push_err,
        cleanup.as_ref().err().map(ClientError::public_message),
    ]);

    MatrixCaseResult {
        name: name.into(),
        ingest: ingest_label.into(),
        egress: egress_label.into(),
        passed: err.is_none(),
        introspected: activation.is_ok(),
        cleaned_up: cleanup.is_ok(),
        stats,
        error: err,
        elapsed_ms: started.elapsed().as_millis() as u64,
    }
}

async fn run_moq_fetch_case(
    global: &GlobalOpts,
    http_base: &str,
    host: &str,
    moq_port: u16,
    moq_wt_path: &str,
    stream: &str,
) -> MatrixCaseResult {
    let started = Instant::now();
    let wt_path = if moq_wt_path.is_empty() {
        "/moq"
    } else {
        moq_wt_path
    };
    let push_cancel = CancellationToken::new();
    let (push_src, push_target, pull_target) = match spawn_advanced_source(
        (
            ProtocolKind::MoqRawQuic,
            format!("moqt://{host}:{moq_port}{wt_path}/live/{stream}"),
        ),
        (
            ProtocolKind::MoqWebTransport,
            format!("https://{host}:{moq_port}{wt_path}/live/{stream}"),
        ),
        matrix_synthetic_args(),
        push_cancel.clone(),
    ) {
        Ok(s) => s,
        Err(e) => {
            return MatrixCaseResult {
                name: "Advanced:MoqFetch".into(),
                ingest: "MoqQuic".into(),
                egress: "MoqWt(StandaloneFetch)".into(),
                passed: false,
                introspected: false,
                cleaned_up: false,
                stats: None,
                error: Some(e.public_message()),
                elapsed_ms: started.elapsed().as_millis() as u64,
            };
        }
    };
    let push_cfg = ProtocolPushConfig {
        target: push_target,
        global: global.clone(),
        rtsp_transport: RtspTransportMode::Tcp,
        ice_policy: IcePolicyChoice::UdpAndTcp,
        ice_servers: Vec::new(),
        ice_restart_after: None,
        ice_restart_rebind: false,
        simulcast: Vec::new(),
        moq_underlay: MoqUnderlayChoice::Quic,
        moq_publish_mode: MoqPublishModeChoice::Publish,
        keyframe_tx: push_src.keyframe_tx.clone(),
    };
    let push_sink =
        match spawn_protocol_push_sink(push_cfg, ClientTap::default(), push_cancel.clone()) {
            Ok(s) => s,
            Err(e) => {
                push_cancel.cancel();
                return MatrixCaseResult {
                    name: "Advanced:MoqFetch".into(),
                    ingest: "MoqQuic".into(),
                    egress: "MoqWt(StandaloneFetch)".into(),
                    passed: false,
                    introspected: false,
                    cleaned_up: false,
                    stats: None,
                    error: Some(e.public_message()),
                    elapsed_ms: started.elapsed().as_millis() as u64,
                };
            }
        };
    let push_task = tokio::spawn(run_fanout_pump(
        push_src,
        vec![push_sink],
        Some(Duration::from_secs(6)),
        None,
        push_cancel.clone(),
    ));
    // TRACK_STATUS reports the retained timeline. Input counters can advance
    // while the first keyframe is still waiting in the source's mix queue.
    let activation = StreamCheck::VideoReplay
        .wait(http_base, stream, global, Duration::from_secs(6))
        .await;

    let pull_cancel = CancellationToken::new();
    let pull_cfg = ProtocolPullConfig {
        target: pull_target,
        global: global.clone(),
        rtsp_transport: RtspTransportMode::Tcp,
        whep_mode: WhepModeChoice::ClientOffer,
        ice_policy: IcePolicyChoice::UdpAndTcp,
        ice_servers: Vec::new(),
        layer: None,
        switch_layer_after: Vec::new(),
        auto_layer_after: None,
        request_keyframe_after: None,
        ice_restart_after: None,
        ice_restart_rebind: false,
        moq_underlay: MoqUnderlayChoice::Webtransport,
        moq: MoqPullPlan::Standalone {
            track: moq_formats::primitives::FullTrackName::VIDEO_TRACK_NAME.into(),
            range: moq_client::engine::MoqFetchRange::LatestGroup,
            order: moq_formats::transport::params::GroupOrder::Ascending,
        },
        ordered: false,
    };
    let pull_res =
        match spawn_protocol_pull_source(pull_cfg, ClientTap::default(), pull_cancel.clone()) {
            Ok(src) => {
                let stats = spawn_stats_sink("matrix-fetch");
                run_fanout_pump(
                    src,
                    vec![stats],
                    Some(Duration::from_secs(3)),
                    None,
                    pull_cancel.clone(),
                )
                .await
            }
            Err(e) => Err(e),
        };
    push_cancel.cancel();
    let push_err = publisher_error(push_task.await);
    let cleanup = StreamCheck::Removed
        .wait(http_base, stream, global, Duration::from_secs(4))
        .await;

    let (stats, err) = match pull_res {
        Ok(rep) => {
            let s = rep.sinks[0].stats.clone();
            let ok = s.as_ref().is_some_and(|st| st.video_frames >= 1);
            (
                s,
                if ok {
                    None
                } else {
                    Some("MoQ FETCH returned zero video frames".into())
                },
            )
        }
        Err(e) => (None, Some(e.public_message())),
    };
    let err = case_error([
        activation.as_ref().err().map(ClientError::public_message),
        err,
        push_err,
        cleanup.as_ref().err().map(ClientError::public_message),
    ]);

    MatrixCaseResult {
        name: "Advanced:MoqFetch".into(),
        ingest: "MoqQuic".into(),
        egress: "MoqWt(StandaloneFetch)".into(),
        passed: err.is_none(),
        introspected: activation.is_ok(),
        cleaned_up: cleanup.is_ok(),
        stats,
        error: err,
        elapsed_ms: started.elapsed().as_millis() as u64,
    }
}

fn case_error<const N: usize>(errors: [Option<String>; N]) -> Option<String> {
    errors
        .into_iter()
        .flatten()
        .reduce(|a, b| format!("{a}. {b}"))
}

#[test]
fn publisher_failures_are_visible_even_when_the_pull_also_failed() {
    let cancelled = client_utils::errors::ClientUtilsError::Cancelled.into();
    assert!(publisher_error::<()>(Ok(Err(cancelled))).is_none());
    let failed = publisher_error::<()>(Ok(Err(ClientError::Timeout("draining"))));
    let message = case_error([Some("pull failed".into()), failed]).unwrap();
    assert!(message.contains("pull failed") && message.contains("draining"));
}

fn publisher_error<T>(result: Result<ClientResult<T>, tokio::task::JoinError>) -> Option<String> {
    let error = match result {
        Ok(Ok(_)) => return None,
        Ok(Err(error)) if error.is_cancelled() => return None,
        Ok(Err(error)) => error,
        Err(join) => ClientError::task_failure(join),
    };
    Some(format!("push error: {}", error.public_message()))
}

fn failed_case(
    name: String,
    ingest: MatrixIngest,
    egress: MatrixEgress,
    started: Instant,
    err: String,
) -> MatrixCaseResult {
    MatrixCaseResult {
        name,
        ingest: format!("{ingest:?}"),
        egress: format!("{egress:?}"),
        passed: false,
        introspected: false,
        cleaned_up: false,
        stats: None,
        error: Some(err),
        elapsed_ms: started.elapsed().as_millis() as u64,
    }
}

#[allow(clippy::too_many_arguments)]
fn ingest_endpoint(
    http_base: &str,
    host: &str,
    rtmp_port: u16,
    rtsp_port: u16,
    moq_port: u16,
    moq_wt_path: &str,
    stream: &str,
    ingest: MatrixIngest,
) -> (ProtocolKind, String) {
    let wt_path = if moq_wt_path.is_empty() {
        "/moq"
    } else {
        moq_wt_path
    };
    match ingest {
        MatrixIngest::Rtmp => (
            ProtocolKind::Rtmp,
            format!("rtmp://{host}:{rtmp_port}/live/{stream}"),
        ),
        MatrixIngest::Rtsp => (
            ProtocolKind::Rtsp,
            format!("rtsp://{host}:{rtsp_port}/live/{stream}"),
        ),
        MatrixIngest::Whip => (
            ProtocolKind::Whip,
            format!("{http_base}/webrtc/v1/whip/live/{stream}"),
        ),
        MatrixIngest::Cmaf => (
            ProtocolKind::Cmaf,
            format!("{http_base}/cmaf/v1/live/{stream}"),
        ),
        MatrixIngest::MoqQuic => (
            ProtocolKind::MoqRawQuic,
            format!("moqt://{host}:{moq_port}{wt_path}/live/{stream}"),
        ),
        MatrixIngest::MoqWt => (
            ProtocolKind::MoqWebTransport,
            format!("https://{host}:{moq_port}{wt_path}/live/{stream}"),
        ),
    }
}

#[allow(clippy::too_many_arguments)]
fn egress_endpoint(
    http_base: &str,
    host: &str,
    rtmp_port: u16,
    rtsp_port: u16,
    moq_port: u16,
    moq_wt_path: &str,
    stream: &str,
    egress: MatrixEgress,
) -> (ProtocolKind, String, WhepModeChoice, AudioCodecExpect) {
    let wt_path = if moq_wt_path.is_empty() {
        "/moq"
    } else {
        moq_wt_path
    };
    match egress {
        MatrixEgress::Httpflv => (
            ProtocolKind::HttpFlv,
            format!("{http_base}/live_stream/v1/live/{stream}.flv?flv=enhanced"),
            WhepModeChoice::ClientOffer,
            AudioCodecExpect::Opus,
        ),
        // The synthetic stream uses Opus. Standard FLV can carry only its video track.
        MatrixEgress::HttpflvStd => (
            ProtocolKind::HttpFlv,
            format!("{http_base}/live_stream/v1/live/{stream}.flv?flv=standard&tracks=video"),
            WhepModeChoice::ClientOffer,
            AudioCodecExpect::None,
        ),
        MatrixEgress::Httpfmp4 => (
            ProtocolKind::Httpfmp4,
            format!("{http_base}/fmp4/v1/live/{stream}.mp4"),
            WhepModeChoice::ClientOffer,
            AudioCodecExpect::Opus,
        ),
        MatrixEgress::Hls => (
            ProtocolKind::Hls,
            format!("{http_base}/hls/v1/live/{stream}/master.m3u8"),
            WhepModeChoice::ClientOffer,
            AudioCodecExpect::Opus,
        ),
        MatrixEgress::Dash => (
            ProtocolKind::Dash,
            format!("{http_base}/dash/v1/live/{stream}/manifest.mpd"),
            WhepModeChoice::ClientOffer,
            AudioCodecExpect::Opus,
        ),
        MatrixEgress::Rtmp => (
            ProtocolKind::Rtmp,
            format!("rtmp://{host}:{rtmp_port}/live/{stream}"),
            WhepModeChoice::ClientOffer,
            AudioCodecExpect::Opus,
        ),
        MatrixEgress::Rtsp => (
            ProtocolKind::Rtsp,
            format!("rtsp://{host}:{rtsp_port}/live/{stream}"),
            WhepModeChoice::ClientOffer,
            AudioCodecExpect::Opus,
        ),
        MatrixEgress::Whep => (
            ProtocolKind::Whep,
            format!("{http_base}/webrtc/v1/whep/live/{stream}"),
            WhepModeChoice::ClientOffer,
            AudioCodecExpect::Opus,
        ),
        MatrixEgress::WhepServerOffer => (
            ProtocolKind::Whep,
            format!("{http_base}/webrtc/v1/whep/live/{stream}"),
            WhepModeChoice::ServerOffer,
            AudioCodecExpect::Opus,
        ),
        MatrixEgress::MoqQuic => (
            ProtocolKind::MoqRawQuic,
            format!("moqt://{host}:{moq_port}{wt_path}/live/{stream}"),
            WhepModeChoice::ClientOffer,
            AudioCodecExpect::Opus,
        ),
        MatrixEgress::MoqWt => (
            ProtocolKind::MoqWebTransport,
            format!("https://{host}:{moq_port}{wt_path}/live/{stream}"),
            WhepModeChoice::ClientOffer,
            AudioCodecExpect::Opus,
        ),
    }
}

#[derive(Clone, Copy)]
enum StreamCheck {
    Active,
    VideoReplay,
    Removed,
}

impl StreamCheck {
    fn satisfied(self, response: ClientResult<serde_json::Value>) -> ClientResult<bool> {
        // The streams collection is paginated. Only a lookup of this key can
        // confirm that it is gone. Other HTTP errors never count as removal.
        let value = match response {
            Err(ClientError::DiscoveryStatus { status: 404 }) if matches!(self, Self::Removed) => {
                return Ok(true);
            }
            result => result?,
        };
        #[derive(Deserialize)]
        struct Stream {
            snapshot: Frames,
        }
        #[derive(Deserialize)]
        struct Frames {
            video_frames_total: u64,
            audio_frames_total: u64,
            gop_and_sync: Option<Gop>,
        }
        #[derive(Deserialize)]
        struct Gop {
            buffered_video_frames: u64,
        }
        let snapshot = serde_json::from_value::<Stream>(value)
            .at(ClientError::DiscoveryJson)?
            .snapshot;
        let active = snapshot.video_frames_total > 0 && snapshot.audio_frames_total > 0;
        Ok(match self {
            Self::Active => active,
            Self::VideoReplay => {
                active
                    && snapshot
                        .gop_and_sync
                        .is_some_and(|gop| gop.buffered_video_frames > 0)
            }
            Self::Removed => false,
        })
    }

    async fn wait(
        self,
        http_base: &str,
        stream: &str,
        global: &GlobalOpts,
        timeout: Duration,
    ) -> ClientResult<()> {
        let mut attempts = 0u32;
        let result = async {
            let cfg = build_http_config(global)?;
            let mut url = Url::parse(http_base)?;
            url.path_segments_mut()
                .map_err(|()| {
                    ClientError::InvalidArgument("matrix requires an HTTP base URL".into())
                })?
                .extend(["rest", "v1", "streams", "live", stream]);
            let deadline = tokio::time::Instant::now() + timeout;
            let mut failure = None;
            while tokio::time::Instant::now() < deadline {
                attempts += 1;
                let request = http_get_json(url.as_str(), &cfg);
                let response = tokio::time::timeout_at(deadline, request)
                    .await
                    .ctx(ClientError::DiscoveryTimeout, |_| {
                        frame!("matrix.request_timeout")
                    })?;
                // A valid pending snapshot supersedes a transient request error.
                failure = match self.satisfied(response) {
                    Ok(true) => return Ok(()),
                    Ok(false) => None,
                    Err(err) => Some(err),
                };
                let retry = tokio::time::Instant::now() + Duration::from_millis(30);
                tokio::time::sleep_until(retry.min(deadline)).await;
            }
            Err(failure.unwrap_or(ClientError::Timeout("checking stream state")))
        }
        .await;
        result.ctx(ClientError::MatrixProbe, |err| {
            let stage = match self {
                Self::Active => "active",
                Self::VideoReplay => "video_replay",
                Self::Removed => "removed",
            };
            frame!(
                "matrix.observe_stream",
                stage,
                attempts,
                timeout_ms = timeout.as_millis() as u64
            )
            .with_reason(err.reason())
        })
    }
}

#[test]
fn matrix_fetch_waits_for_retained_video_after_ingest_starts() {
    let mut response = serde_json::json!({
        "snapshot": {"video_frames_total": 1, "audio_frames_total": 1}
    });
    assert!(StreamCheck::Active.satisfied(Ok(response.clone())).unwrap());
    assert!(
        !StreamCheck::VideoReplay
            .satisfied(Ok(response.clone()))
            .unwrap()
    );
    for buffered in [0, 1] {
        response["snapshot"]["gop_and_sync"] =
            serde_json::json!({"buffered_video_frames": buffered});
        assert_eq!(
            StreamCheck::VideoReplay
                .satisfied(Ok(response.clone()))
                .unwrap(),
            buffered > 0
        );
    }
}

#[test]
fn matrix_cleanup_requires_confirmed_absence_and_preserves_invalid_responses() {
    let active =
        serde_json::json!({"snapshot": {"video_frames_total": 8, "audio_frames_total": 2}});
    assert!(StreamCheck::Active.satisfied(Ok(active.clone())).unwrap());
    assert!(!StreamCheck::Removed.satisfied(Ok(active)).unwrap());
    let status = |status| Err(ClientError::DiscoveryStatus { status });
    assert!(StreamCheck::Removed.satisfied(status(404)).unwrap());
    assert!(StreamCheck::Active.satisfied(status(404)).is_err());
    let denied = StreamCheck::Removed.satisfied(status(403)).unwrap_err();
    assert!(matches!(
        denied,
        ClientError::DiscoveryStatus { status: 403 }
    ));
    let bad = StreamCheck::Removed
        .satisfied(Ok(serde_json::json!({
            "snapshot": { "video_frames_total": "PRIVATE_URL", "audio_frames_total": 0 }
        })))
        .unwrap_err();
    assert!(yams_diagnostics::find_source::<serde_json::Error>(&bad).is_some());
    let combined = case_error([
        Some(bad.public_message()),
        Some("pull failed".into()),
        Some("push failed".into()),
        Some(denied.public_message()),
    ])
    .unwrap();
    for detail in ["client.invalid_json", "pull failed", "push failed", "403"] {
        assert!(combined.contains(detail), "{combined}");
    }
    assert!(!combined.contains("PRIVATE_"));
}

#[tokio::test]
async fn matrix_probe_retries_transient_snapshots_and_bounds_a_stalled_exchange() {
    use client_utils::http::serve_get_responses;
    use tokio::{net::TcpListener, time::timeout};

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let path = "/rest/v1/streams/live/PRIVATE%20STREAM";
    let responses: &[(&str, &[u8])] = &[
        (path, b"bad JSON"),
        (
            path,
            br#"{"snapshot":{"video_frames_total":5,"audio_frames_total":0}}"#,
        ),
        (
            path,
            br#"{"snapshot":{"video_frames_total":5,"audio_frames_total":1}}"#,
        ),
    ];
    let opts = GlobalOpts::default();
    let result = timeout(Duration::from_secs(5), async {
        tokio::join!(
            serve_get_responses(listener, responses),
            StreamCheck::Active.wait(&base, "PRIVATE STREAM", &opts, Duration::from_secs(3))
        )
        .1
    })
    .await
    .unwrap();
    result.unwrap();

    // The listening socket never replies. Its I/O timeouts exceed the check's budget.
    let stalled = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", stalled.local_addr().unwrap());
    let error = timeout(
        Duration::from_secs(2),
        StreamCheck::Removed.wait(&base, "PRIVATE", &opts, Duration::from_millis(50)),
    )
    .await
    .expect("stream probe must bound an in-flight GET")
    .unwrap_err();
    let message = error.public_message();
    for field in [
        "matrix.observe_stream",
        "stage=removed",
        "attempts=1",
        "client.timeout",
        "timeout_ms=50",
    ] {
        assert!(message.contains(field), "{message}");
    }
    assert!(!message.contains("PRIVATE"));
}

pub async fn run(global: GlobalOpts, args: MatrixArgs) -> ClientResult<()> {
    let format = global.format;
    let report = execute(global, args).await?;
    let output = super::emit_report("matrix", false, format, &report, |out| {
        writeln!(
            out,
            "YAMS Matrix Report ({}) : {}/{} passed",
            report.http_url, report.passed, report.total
        )?;
        writeln!(
            out,
            "{:<28} {:<8} {:<7} {:<7} {:<8} {:<8} {:<8}",
            "CASE", "STATUS", "INTRO", "CLEAN", "TTFF(ms)", "VIDEO", "AUDIO"
        )?;
        for case in &report.cases {
            let status = if case.passed { "PASS" } else { "FAIL" };
            let ttff = case
                .stats
                .as_ref()
                .and_then(|s| s.ttff_ms)
                .map_or_else(|| "-".into(), |v| v.to_string());
            let vf = case
                .stats
                .as_ref()
                .map_or_else(|| "-".into(), |s| s.video_frames.to_string());
            let af = case
                .stats
                .as_ref()
                .map_or_else(|| "-".into(), |s| s.audio_frames.to_string());
            writeln!(
                out,
                "{:<28} {:<8} {:<7} {:<7} {:<8} {:<8} {:<8}",
                case.name, status, case.introspected, case.cleaned_up, ttff, vf, af
            )?;
            if let Some(err) = &case.error {
                writeln!(out, "  -> error: {err}")?;
            }
        }
        Ok(())
    });
    let outcome = if report.failed > 0 {
        Err(ClientError::MatrixFailed(report.failed))
    } else {
        Ok(())
    };
    super::finish_report(outcome, output)
}
