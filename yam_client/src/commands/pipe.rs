use std::path::PathBuf;

use tokio_util::sync::CancellationToken;

use crate::{
    cli::{FileInputFormat, FileOutputFormat, GlobalOpts, OutputFormat, PipeArgs},
    commands::spawn_ctrl_c_cancel,
    errors::{ClientError, ClientResult},
    pipeline::{
        PipelineReport, run_fanout_pump,
        sinks::{
            flv::spawn_flv_file_sink,
            mp4::{detect_output_format, spawn_fmp4_sink, spawn_mp4_file_sink},
            protocol::{ProtocolPushConfig, spawn_protocol_push_sink},
            stats::spawn_stats_sink,
        },
        sources::{
            flv::spawn_flv_source,
            mp4::{Mp4SourceConfig, is_mp4_file_path, spawn_mp4_source},
            protocol::{ProtocolPullConfig, spawn_protocol_pull_source},
            synthetic::spawn_synthetic_source,
        },
    },
    tap::ClientTap,
    target::{Direction, detect_protocol},
};

fn is_url(s: &str) -> bool {
    s.contains("://")
}

pub async fn execute(global: GlobalOpts, args: PipeArgs) -> ClientResult<PipelineReport> {
    if args.outputs.iter().filter(|o| o.as_str() == "-").count() > 1 {
        return Err(ClientError::InvalidArgument(
            "duplicate stdout output '-o -' is not allowed".to_owned(),
        ));
    }

    let cancel = CancellationToken::new();
    let ctrl_c = spawn_ctrl_c_cancel(cancel.clone());
    let tap = ClientTap::from_path(global.tap_out.as_deref())?;

    let source = if args.input == "synthetic" {
        spawn_synthetic_source(args.synthetic.clone(), cancel.clone())?
    } else if is_url(&args.input) {
        let protocol = detect_protocol(&args.input, args.in_protocol, Direction::Pull)?;
        let cfg = ProtocolPullConfig {
            url: args.input.clone(),
            protocol,
            global: global.clone(),
            rtsp_transport: args.rtsp_transport,
            whep_mode: args.whep_mode,
            ice_policy: args.ice_policy,
            ice_servers: args.ice_servers.clone(),
            layer: None,
            switch_layer_after: Vec::new(),
            auto_layer_after: None,
            request_keyframe_after: None,
            ice_restart_after: None,
            ice_restart_rebind: false,
            moq_underlay: args.moq_underlay,
            moq_fetch: None,
            ordered: args
                .outputs
                .iter()
                .any(|o| o != "stats" && o != "discard" && !is_url(o)),
        };
        spawn_protocol_pull_source(cfg, tap.clone(), cancel.clone())?
    } else {
        let use_mp4 = match args.in_format {
            Some(FileInputFormat::Mp4) => true,
            Some(FileInputFormat::Flv) => false,
            None => args.input != "-" && is_mp4_file_path(&args.input),
        };
        if use_mp4 {
            spawn_mp4_source(
                Mp4SourceConfig {
                    input: args.input.clone(),
                    loop_input: args.loop_input,
                    pace: args.pace,
                    video_track_id: args.video_track,
                    audio_track_id: args.audio_track,
                },
                cancel.clone(),
            )?
        } else {
            spawn_flv_source(
                args.input.clone(),
                args.loop_input,
                args.pace,
                cancel.clone(),
            )?
        }
    };

    let mut sinks = Vec::with_capacity(args.outputs.len());
    for output in &args.outputs {
        if output == "stats" || output == "discard" {
            sinks.push(spawn_stats_sink(if output == "discard" {
                "discard"
            } else {
                "stats"
            }));
        } else if is_url(output) {
            let protocol = detect_protocol(output, args.out_protocol, Direction::Push)?;
            let push_cfg = ProtocolPushConfig {
                url: output.clone(),
                protocol,
                global: global.clone(),
                rtsp_transport: args.rtsp_transport,
                ice_policy: args.ice_policy,
                ice_servers: args.ice_servers.clone(),
                ice_restart_after: None,
                ice_restart_rebind: false,
                simulcast: args.synthetic.simulcast.clone(),
                moq_underlay: args.moq_underlay,
                moq_publish_mode: args.moq_publish_mode,
                keyframe_tx: source.keyframe_tx.clone(),
            };
            sinks.push(spawn_protocol_push_sink(
                push_cfg,
                tap.clone(),
                cancel.clone(),
            ));
        } else {
            let sink = match detect_output_format(output, args.out_format)? {
                FileOutputFormat::Flv => spawn_flv_file_sink(PathBuf::from(output), args.flv_mode),
                FileOutputFormat::Mp4 => spawn_mp4_file_sink(PathBuf::from(output), cancel.clone()),
                FileOutputFormat::Fmp4 => spawn_fmp4_sink(output.clone(), cancel.clone()),
            };
            sinks.push(sink);
        }
    }

    let report = run_fanout_pump(source, sinks, args.duration, args.max_frames, cancel).await;
    ctrl_c.abort();
    report
}

pub async fn run(global: GlobalOpts, args: PipeArgs) -> ClientResult<()> {
    let format = global.format;
    let writes_to_stdout = args.outputs.iter().any(|o| o == "-");
    let report = execute(global, args).await?;
    match format {
        OutputFormat::Json => {
            let json = serde_json::to_string_pretty(&report)?;
            if writes_to_stdout {
                eprintln!("{json}");
            } else {
                println!("{json}");
            }
        }
        OutputFormat::Text => {
            let summary = format!(
                "pipe complete: source={} -> {} sink(s), frames_forwarded={}, elapsed_ms={}",
                report.source.kind,
                report.sinks.len(),
                report.frames_forwarded,
                report.elapsed_ms,
            );
            if writes_to_stdout {
                eprintln!("{summary}");
            } else {
                println!("{summary}");
            }
            for (idx, sink) in report.sinks.iter().enumerate() {
                let sink_line = format!(
                    "  sink[{idx}]: kind={} target={} frames={} bytes={}",
                    sink.kind,
                    sink.target.as_deref().unwrap_or("-"),
                    sink.frames_consumed,
                    sink.bytes_sent,
                );
                if writes_to_stdout {
                    eprintln!("{sink_line}");
                } else {
                    println!("{sink_line}");
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::{
        FlvOutputMode, IcePolicyChoice, MoqPublishModeChoice, MoqUnderlayChoice, PaceMode,
        RtspTransportMode, SyntheticArgs, WhepModeChoice,
    };

    #[tokio::test]
    async fn rejects_duplicate_stdout_outputs_upfront() {
        let err = execute(
            GlobalOpts::default(),
            PipeArgs {
                input: "synthetic".to_owned(),
                outputs: vec!["-".to_owned(), "-".to_owned()],
                in_format: None,
                out_format: None,
                in_protocol: None,
                out_protocol: None,
                loop_input: false,
                pace: PaceMode::Asap,
                video_track: None,
                audio_track: None,
                flv_mode: FlvOutputMode::Enhanced,
                duration: None,
                max_frames: Some(1),
                synthetic: SyntheticArgs::default(),
                rtsp_transport: RtspTransportMode::Tcp,
                whep_mode: WhepModeChoice::ClientOffer,
                ice_policy: IcePolicyChoice::UdpAndTcp,
                ice_servers: Vec::new(),
                moq_underlay: MoqUnderlayChoice::Auto,
                moq_publish_mode: MoqPublishModeChoice::Publish,
            },
        )
        .await
        .unwrap_err();
        assert!(matches!(err, ClientError::InvalidArgument(_)));
    }
}
