use tokio_util::sync::CancellationToken;

use crate::{
    cli::{GlobalOpts, OutputFormat, PullArgs},
    commands::spawn_ctrl_c_cancel,
    errors::{ClientError, ClientResult},
    pipeline::{
        PipelineReport, run_fanout_pump,
        sinks::{
            flv::spawn_flv_file_sink,
            stats::{evaluate_assertions, spawn_stats_sink},
        },
        sources::protocol::{ProtocolPullConfig, spawn_protocol_pull_source},
    },
    tap::ClientTap,
    target::{Direction, detect_protocol},
};

pub async fn execute(global: GlobalOpts, args: PullArgs) -> ClientResult<PipelineReport> {
    let protocol = detect_protocol(&args.source, args.protocol, Direction::Pull)?;
    let cancel = CancellationToken::new();
    let ctrl_c = spawn_ctrl_c_cancel(cancel.clone());
    let tap = ClientTap::from_path(global.tap_out.as_deref())?;

    let pull_cfg = ProtocolPullConfig {
        url: args.source.clone(),
        protocol,
        global: global.clone(),
        rtsp_transport: args.rtsp_transport,
        whep_mode: args.whep_mode,
        ice_policy: args.ice_policy,
        ice_servers: args.ice_servers.clone(),
        layer: args.layer.clone(),
        switch_layer_after: args.switch_layer_after.clone(),
        auto_layer_after: args.auto_layer_after,
        request_keyframe_after: args.request_keyframe_after,
        ice_restart_after: args.ice_restart_after,
        ice_restart_rebind: args.ice_restart_rebind,
        moq_underlay: args.moq_underlay,
        moq_fetch: args.moq_fetch,
    };

    let source = spawn_protocol_pull_source(pull_cfg, tap, cancel.clone())?;
    let mut sinks = vec![spawn_stats_sink(if args.discard {
        "discard"
    } else {
        "stats"
    })];
    if let Some(path) = &args.output {
        sinks.push(spawn_flv_file_sink(path.clone(), args.flv_mode));
    }

    let timeout_guard = args.timeout.map(|t| {
        let c = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(t).await;
            c.cancel();
        })
    });

    let report = run_fanout_pump(source, sinks, args.duration, args.max_frames, cancel).await;
    ctrl_c.abort();
    if let Some(t) = timeout_guard {
        t.abort();
    }
    report
}

pub async fn run(global: GlobalOpts, args: PullArgs) -> ClientResult<()> {
    let format = global.format;
    let assertions = args.assertions.clone();
    let report = execute(global, args).await?;
    let stats = report.sinks[0].stats.as_ref();

    let assertion_res = match stats {
        Some(s) => evaluate_assertions(s, &assertions),
        None => Ok(()),
    };

    match format {
        OutputFormat::Json => {
            let out = serde_json::json!({
                "pipeline": report,
                "assertions_passed": assertion_res.is_ok(),
                "assertion_failures": assertion_res.as_ref().err(),
            });
            println!("{}", serde_json::to_string_pretty(&out)?);
        }
        OutputFormat::Text => {
            if let Some(s) = stats {
                println!(
                    "pull complete: source={} ttff_ms={:?} video={:?} ({} frames, {} keyframes) audio={:?} ({} frames) layers={:?} bytes={} elapsed_ms={}",
                    report.source.kind,
                    s.ttff_ms,
                    s.video_codec,
                    s.video_frames,
                    s.video_keyframes,
                    s.audio_codec,
                    s.audio_frames,
                    s.layers_seen,
                    s.bytes_total,
                    report.elapsed_ms,
                );
            }
            if let Some(flv_sink) = report.sinks.get(1) {
                println!(
                    "flv capture: file={} frames={} bytes={}",
                    flv_sink.target.as_deref().unwrap_or("-"),
                    flv_sink.frames_consumed,
                    flv_sink.bytes_sent,
                );
            }
        }
    }

    assertion_res.map_err(ClientError::AssertionFailed)
}
