use std::path::Path;

use tokio_util::sync::CancellationToken;

use crate::{
    cli::{GlobalOpts, PushArgs, PushSourceKind},
    commands::with_ctrl_c,
    errors::{ClientError, ClientResult},
    pipeline::{
        PipelineReport, run_with_tap,
        sinks::{
            protocol::{ProtocolPushConfig, spawn_protocol_push_sink},
            recording::prepare_outputs,
        },
        sources::{
            flv::spawn_flv_source,
            mp4::{Mp4SourceConfig, spawn_mp4_source},
            synthetic::spawn_synthetic_source,
        },
        validate_timeout,
    },
    target::{Direction, resolve_protocol},
};

pub async fn execute(global: GlobalOpts, args: PushArgs) -> ClientResult<PipelineReport> {
    let protocol = resolve_protocol(&args.target, args.protocol, Direction::Push)?;
    validate_timeout("connect_timeout", global.connect_timeout)?;
    validate_timeout("idle_timeout", global.idle_timeout)?;
    if let Some(d) = args.duration {
        validate_timeout("duration", d)?;
    }
    if let Some(d) = args.ice_restart_after {
        validate_timeout("ice_restart_after", d)?;
    }
    let input = match args.source {
        PushSourceKind::Synthetic => None,
        PushSourceKind::Flv | PushSourceKind::Mp4 => args.input.as_deref().map(Path::new),
    };
    let tap = prepare_outputs(input, [], global.tap_out.as_deref())?;
    let cancel = CancellationToken::new();
    let setup_guard = cancel.clone().drop_guard();

    let source = match args.source {
        PushSourceKind::Synthetic => {
            spawn_synthetic_source(args.synthetic.clone(), cancel.clone())?
        }
        PushSourceKind::Flv => {
            let input = args.input.clone().ok_or_else(|| {
                ClientError::InvalidArgument("--source flv requires --input <PATH_OR_->".into())
            })?;
            spawn_flv_source(input, args.loop_input, args.pace, cancel.clone())?
        }
        PushSourceKind::Mp4 => {
            let input = args.input.clone().ok_or_else(|| {
                ClientError::InvalidArgument("--source mp4 requires --input <PATH>".into())
            })?;
            spawn_mp4_source(
                Mp4SourceConfig {
                    input,
                    loop_input: args.loop_input,
                    pace: args.pace,
                    video_track_id: args.video_track,
                    audio_track_id: args.audio_track,
                },
                cancel.clone(),
            )?
        }
    };

    let push_cfg = ProtocolPushConfig {
        url: args.target.clone(),
        protocol,
        global: global.clone(),
        rtsp_transport: args.rtsp_transport,
        ice_policy: args.ice_policy,
        ice_servers: args.ice_servers.clone(),
        ice_restart_after: args.ice_restart_after,
        ice_restart_rebind: args.ice_restart_rebind,
        simulcast: args.synthetic.simulcast.clone(),
        moq_underlay: args.moq_underlay,
        moq_publish_mode: args.moq_publish_mode,
        keyframe_tx: source.keyframe_tx.clone(),
    };

    let sink = spawn_protocol_push_sink(push_cfg, tap.clone(), cancel.clone())?;
    let _ = setup_guard.disarm();
    let pipeline = run_with_tap(source, vec![sink], args.duration, None, cancel.clone(), tap);
    with_ctrl_c(&cancel, pipeline).await
}

pub async fn run(global: GlobalOpts, args: PushArgs) -> ClientResult<()> {
    let format = global.format;
    let report = execute(global, args).await?;
    super::emit_report("push", false, format, &report, |out| {
        let sink = &report.sinks[0];
        writeln!(
            out,
            "push complete: target={} source={} frames_forwarded={} elapsed_ms={} tx_bytes={}",
            sink.target.as_deref().unwrap_or("-"),
            report.source.kind,
            report.frames_forwarded,
            report.elapsed_ms,
            sink.bytes_sent,
        )?;
        Ok(())
    })
}
