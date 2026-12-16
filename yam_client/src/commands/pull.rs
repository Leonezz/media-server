use tokio_util::sync::CancellationToken;

use crate::{
    cli::{GlobalOpts, OutputFormat, PullArgs},
    commands::spawn_ctrl_c_cancel,
    errors::{ClientError, ClientResult},
    pipeline::{
        PipelineReport, run_with_tap,
        sinks::{
            recording::{FileOutput, prepare_outputs},
            stats::{evaluate_assertions, spawn_stats_sink},
        },
        sources::protocol::{ProtocolPullConfig, spawn_protocol_pull_source},
    },
    target::{Direction, detect_protocol},
};

pub async fn execute(global: GlobalOpts, args: PullArgs) -> ClientResult<PipelineReport> {
    let protocol = detect_protocol(&args.source, args.protocol, Direction::Pull)?;
    let file = args
        .output
        .as_deref()
        .map(|path| FileOutput::plan(path, args.out_format))
        .transpose()?;
    let tap = prepare_outputs(
        None,
        file.iter().map(FileOutput::path),
        global.tap_out.as_deref(),
    )?;
    let cancel = CancellationToken::new();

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
        ordered: args.output.is_some(),
    };

    let source = spawn_protocol_pull_source(pull_cfg, tap.clone(), cancel.clone())?;
    let mut sinks = vec![spawn_stats_sink(if args.discard {
        "discard"
    } else {
        "stats"
    })];
    if let Some(file) = file {
        sinks.push(file.spawn(args.flv_mode, cancel.clone()));
    }
    let ctrl_c = spawn_ctrl_c_cancel(cancel.clone());
    let timed_out = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let timeout_guard = args.timeout.map(|t| {
        let c = cancel.clone();
        let flag = timed_out.clone();
        tokio::spawn(async move {
            tokio::time::sleep(t).await;
            flag.store(true, std::sync::atomic::Ordering::Release);
            c.cancel();
        })
    });

    let report = run_with_tap(source, sinks, args.duration, args.max_frames, cancel, tap).await;
    ctrl_c.abort();
    if let Some(t) = timeout_guard {
        t.abort();
    }
    if timed_out.load(std::sync::atomic::Ordering::Acquire)
        && (report.is_ok() || report.as_ref().is_err_and(ClientError::is_cancelled))
    {
        return Err(ClientError::Timeout("overall pull"));
    }
    report
}

pub async fn run(global: GlobalOpts, args: PullArgs) -> ClientResult<()> {
    let format = global.format;
    let assertions = args.assertions.clone();
    let writes_to_stdout = args.output.as_deref() == Some(std::path::Path::new("-"));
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
            let json = serde_json::to_string_pretty(&out)?;
            if writes_to_stdout {
                eprintln!("{json}");
            } else {
                println!("{json}");
            }
        }
        OutputFormat::Text => {
            if let Some(s) = stats {
                let summary = format!(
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
                if writes_to_stdout {
                    eprintln!("{summary}");
                } else {
                    println!("{summary}");
                }
            }
            if let Some(capture_sink) = report.sinks.get(1) {
                let capture_line = format!(
                    "{} capture: target={} frames={} bytes={}",
                    capture_sink.kind,
                    capture_sink.target.as_deref().unwrap_or("-"),
                    capture_sink.frames_consumed,
                    capture_sink.bytes_sent,
                );
                if writes_to_stdout {
                    eprintln!("{capture_line}");
                } else {
                    println!("{capture_line}");
                }
            }
        }
    }

    assertion_res.map_err(ClientError::AssertionFailed)
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::cli::{
        FlvOutputMode, IcePolicyChoice, MoqUnderlayChoice, PullAssertions, RtspTransportMode,
        WhepModeChoice,
    };

    #[tokio::test(start_paused = true)]
    async fn pull_overall_timeout_returns_err_timeout_instead_of_cancelled_or_ok() {
        // Use a non-routable / unlistening TCP endpoint with long connect_timeout so the overall
        // --timeout fires first inside the sandbox (or fails immediately if socket creation is
        // denied; verify timeout promotion directly via execute with a longer connect_timeout).
        let global = GlobalOpts {
            connect_timeout: Duration::from_secs(30),
            idle_timeout: Duration::from_secs(30),
            ..Default::default()
        };
        let args = PullArgs {
            source: "rtmp://localhost:19359/live/timeout_check".to_owned(),
            protocol: None,
            output: None,
            out_format: None,
            flv_mode: FlvOutputMode::Enhanced,
            discard: true,
            duration: None,
            max_frames: None,
            timeout: Some(Duration::from_millis(50)),
            rtsp_transport: RtspTransportMode::Tcp,
            whep_mode: WhepModeChoice::ClientOffer,
            ice_policy: IcePolicyChoice::TcpOnly,
            ice_servers: Vec::new(),
            layer: None,
            switch_layer_after: Vec::new(),
            auto_layer_after: None,
            request_keyframe_after: None,
            ice_restart_after: None,
            ice_restart_rebind: false,
            moq_underlay: MoqUnderlayChoice::Auto,
            moq_fetch: None,
            assertions: PullAssertions::default(),
        };
        // Note: inside the sandbox without network, Dialer may fail synchronously with PermissionDenied
        // before 50ms, OR if DNS/connect blocks for >=50ms (e.g. timeout=0ms!), let's test timeout=0ms so
        // the timer fires on the very first poll before any socket connect error!
        let args_zero = PullArgs {
            timeout: Some(Duration::ZERO),
            ..args
        };
        let err = execute(global, args_zero)
            .await
            .expect_err("pull --timeout 0ms must fail with Timeout");
        assert!(
            matches!(err, ClientError::Timeout("overall pull")),
            "expected Timeout(\"overall pull\"), got {err:?}"
        );
    }
}
