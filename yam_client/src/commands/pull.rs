use stream_types::tap_archive::SessionRole;
use tokio_util::sync::CancellationToken;

use crate::{
    cli::{GlobalOpts, PullArgs},
    commands::with_ctrl_c,
    errors::{ClientError, ClientResult},
    pipeline::{
        PipelineReport, run_with_tap,
        sinks::{
            recording::{FileOutput, prepare_outputs},
            stats::{evaluate_assertions, spawn_stats_sink},
        },
        sources::protocol::{ProtocolPullConfig, PullPurpose, spawn_pull_with_selection},
        validate_timeout,
    },
    target::{Direction, Endpoint, PreparedTarget},
};

pub async fn execute(global: GlobalOpts, args: PullArgs) -> ClientResult<PipelineReport> {
    let target =
        PreparedTarget::parse(&args.source, args.protocol.map(Into::into), Direction::Pull)?;
    let moq = args.moq.resolve(match &target.endpoint {
        Endpoint::Moq(url) => Some(url.namespace()),
        _ => None,
    })?;
    if matches!(moq, crate::cli::MoqPullPlan::Standalone { .. })
        && args.request_keyframe_after.is_some()
    {
        return Err(ClientError::InvalidArgument(
            "--request-keyframe-after requires a live subscription".into(),
        ));
    }
    validate_timeout("connect_timeout", global.connect_timeout)?;
    validate_timeout("idle_timeout", global.idle_timeout)?;
    if let Some(d) = args.duration {
        validate_timeout("duration", d)?;
    }
    if let Some(d) = args.timeout {
        validate_timeout("timeout", d)?;
    }
    if let Some(d) = args.auto_layer_after {
        validate_timeout("auto_layer_after", d)?;
    }
    if let Some(d) = args.request_keyframe_after {
        validate_timeout("request_keyframe_after", d)?;
    }
    if let Some(d) = args.ice_restart_after {
        validate_timeout("ice_restart_after", d)?;
    }
    for switch in &args.switch_layer_after {
        validate_timeout("switch_layer_after", switch.after)?;
    }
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
    let setup_guard = cancel.clone().drop_guard();

    let pull_cfg = ProtocolPullConfig {
        target,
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
        moq,
        ordered: args.output.is_some(),
    };

    let (source, track_selection) = spawn_pull_with_selection(
        pull_cfg,
        tap.producer(SessionRole::Pull)?,
        cancel.clone(),
        if file.as_ref().is_some_and(FileOutput::needs_track_selection) {
            PullPurpose::RecordWithSelection
        } else {
            PullPurpose::Playback
        },
    )?;
    let mut sinks = vec![spawn_stats_sink(if args.discard {
        "discard"
    } else {
        "stats"
    })];
    if let Some(file) = file {
        sinks.push(file.spawn(args.flv_mode, cancel.clone(), track_selection));
    }
    let tap = tap.start()?;
    let _ = setup_guard.disarm();
    let pipeline = run_with_tap(
        source,
        sinks,
        args.duration,
        args.max_frames,
        cancel.clone(),
        tap,
    );
    with_ctrl_c(&cancel, run_until_deadline(pipeline, args.timeout, &cancel)).await
}

async fn run_until_deadline<T>(
    pipeline: impl Future<Output = ClientResult<T>>,
    limit: Option<std::time::Duration>,
    cancel: &CancellationToken,
) -> ClientResult<T> {
    let Some(limit) = limit else {
        return pipeline.await;
    };
    tokio::pin!(pipeline);
    if let Ok(result) = tokio::time::timeout(limit, &mut pipeline).await {
        return result;
    }
    // Retain ownership through cleanup. Cancellation is expected here, but a
    // failed rollback may be the operator's only route to a retained backup.
    cancel.cancel();
    let phase = "overall pull";
    match pipeline.await {
        Err(cleanup) if !cleanup.is_cancelled() => Err(ClientError::TimeoutWithCleanup {
            phase,
            cleanup: Box::new(cleanup),
        }),
        _ => Err(ClientError::Timeout(phase)),
    }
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

    #[derive(serde::Serialize)]
    struct PullReport<'a> {
        pipeline: &'a PipelineReport,
        assertions_passed: bool,
        assertion_failures: Option<&'a [String]>,
    }

    let result = PullReport {
        pipeline: &report,
        assertions_passed: assertion_res.is_ok(),
        assertion_failures: assertion_res.as_ref().err().map(Vec::as_slice),
    };
    let output = super::emit_report("pull", writes_to_stdout, format, &result, |out| {
        write_pull_summary(out, &report)
    });
    super::finish_report(assertion_res.map_err(ClientError::AssertionFailed), output)
}

fn write_pull_summary(
    out: &mut dyn std::io::Write,
    report: &PipelineReport,
) -> std::io::Result<()> {
    let stats = report.sinks[0].stats.as_ref();
    let rx_bytes = super::format_optional_bytes(report.source.bytes_received);
    if let Some(s) = stats {
        writeln!(
            out,
            "pull complete: source={} rx_frames={} rx_bytes={} ttff_ms={:?} video={:?} ({} frames, {} keyframes) audio={:?} ({} frames) layers={:?} bytes={} elapsed_ms={}",
            report.source.kind,
            report.source.frames_emitted,
            rx_bytes,
            s.ttff_ms,
            s.video_codec,
            s.video_frames,
            s.video_keyframes,
            s.audio_codec,
            s.audio_frames,
            s.layers_seen,
            s.bytes_total,
            report.elapsed_ms,
        )?;
    }
    super::write_protocol_detail(out, report.source.detail.as_ref())?;
    if let Some(capture_sink) = report.sinks.get(1) {
        writeln!(
            out,
            "{} capture: target={} frames={} bytes={}",
            capture_sink.kind,
            capture_sink.target.as_deref().unwrap_or("-"),
            capture_sink.frames_consumed,
            capture_sink.bytes_sent,
        )?;
    }
    Ok(())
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
    async fn pull_deadline_preserves_rollback_failure_and_recovery_path() {
        use crate::errors::RollbackFailure;
        use std::io;

        let cancel = CancellationToken::new();
        let pipeline = async {
            cancel.cancelled().await;
            Err::<(), _>(ClientError::RecordingRollback {
                source: io::Error::other("PRIVATE_INSTALL"),
                failures: vec![RollbackFailure::Retained {
                    backup: "kept/original".into(),
                    source: io::Error::other("PRIVATE_RESTORE"),
                }],
            })
        };
        let error = run_until_deadline(pipeline, Some(Duration::from_secs(1)), &cancel)
            .await
            .unwrap_err();
        assert!(
            matches!(&error, ClientError::TimeoutWithCleanup { phase: "overall pull", cleanup }
            if matches!(cleanup.as_ref(), ClientError::RecordingRollback { failures, .. } if failures.len() == 1))
        );
        assert!(yams_diagnostics::find_source::<io::Error>(&error).is_some());
        let message = error.public_message();
        assert!(
            message.contains("overall pull") && message.contains("kept/original"),
            "{message}"
        );
        assert!(!message.contains("PRIVATE_"));
        assert_eq!(error.reason().code(), "client.timeout");
    }

    #[tokio::test]
    async fn pull_timeout_stops_a_stalled_handshake_and_preserves_recordings() {
        // Keep an actual local endpoint open without replying to the handshake.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("recording.mp4");
        std::fs::write(&path, b"previous").unwrap();
        let global = GlobalOpts {
            connect_timeout: Duration::from_secs(30),
            idle_timeout: Duration::from_secs(30),
            ..Default::default()
        };
        let args = PullArgs {
            source: format!("rtmp://{addr}/live/timeout_check"),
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
            moq: Default::default(),
            assertions: PullAssertions::default(),
        };
        for output in [None, Some("-".into()), Some(path.clone())] {
            let input = PullArgs {
                discard: output.is_none(),
                output,
                ..args.clone()
            };
            let err = execute(global.clone(), input).await.unwrap_err();
            assert!(
                matches!(err, ClientError::Timeout("overall pull")),
                "{err:?}"
            );
        }
        assert_eq!(std::fs::read(&path).unwrap(), b"previous");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn pull_text_summary_reports_rx_frames_and_rx_bytes() {
        use crate::pipeline::{SinkReport, SourceReport, sinks::stats::StatsSnapshot};

        let report = PipelineReport {
            source: SourceReport {
                kind: "whep".into(),
                frames_emitted: 12,
                bytes_received: Some(4096),
                ..Default::default()
            },
            sinks: vec![SinkReport {
                kind: "stats".into(),
                frames_consumed: 10,
                bytes_sent: 2048,
                stats: Some(StatsSnapshot {
                    ttff_ms: Some(45),
                    video_codec: Some("H264".into()),
                    video_frames: 5,
                    video_keyframes: 1,
                    audio_codec: Some("OPUS".into()),
                    audio_frames: 5,
                    bytes_total: 2048,
                    ..Default::default()
                }),
                ..Default::default()
            }],
            frames_forwarded: 10,
            elapsed_ms: 300,
        };
        let mut buf = Vec::new();
        write_pull_summary(&mut buf, &report).unwrap();
        let text = String::from_utf8(buf).unwrap();
        assert!(
            text.contains("source=whep rx_frames=12 rx_bytes=4096"),
            "{text}"
        );
    }
}
