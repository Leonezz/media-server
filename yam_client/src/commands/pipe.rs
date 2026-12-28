use std::path::Path;

use tokio_util::sync::CancellationToken;

use crate::{
    cli::{FileInputFormat, GlobalOpts, PipeArgs},
    commands::with_ctrl_c,
    errors::ClientResult,
    pipeline::{
        PipelineReport, run_with_tap,
        sinks::{
            protocol::{ProtocolPushConfig, spawn_protocol_push_sink},
            recording::{FileOutput, prepare_outputs},
            stats::spawn_stats_sink,
        },
        sources::{
            flv::spawn_flv_source,
            mp4::{Mp4SourceConfig, is_mp4_file_path, spawn_mp4_source},
            protocol::{ProtocolPullConfig, spawn_protocol_pull_source},
            synthetic::spawn_synthetic_source,
        },
        validate_timeout,
    },
    target::{Direction, PreparedTarget},
};

fn is_url(s: &str) -> bool {
    s.contains("://")
}

pub async fn execute(global: GlobalOpts, args: PipeArgs) -> ClientResult<PipelineReport> {
    enum Output {
        Stats(&'static str),
        Push(PreparedTarget),
        Recording(FileOutput),
    }
    let pull_target = is_url(&args.input)
        .then(|| {
            PreparedTarget::parse(
                &args.input,
                args.in_protocol.map(Into::into),
                Direction::Pull,
            )
        })
        .transpose()?;
    let outputs = args
        .outputs
        .iter()
        .map(|s| {
            Ok(match s.as_str() {
                "stats" => Output::Stats("stats"),
                "discard" => Output::Stats("discard"),
                url if is_url(url) => Output::Push(PreparedTarget::parse(
                    url,
                    args.out_protocol.map(Into::into),
                    Direction::Push,
                )?),
                path => Output::Recording(FileOutput::plan(Path::new(path), args.out_format)?),
            })
        })
        .collect::<ClientResult<Vec<_>>>()?;
    validate_timeout("connect_timeout", global.connect_timeout)?;
    validate_timeout("idle_timeout", global.idle_timeout)?;
    if let Some(d) = args.duration {
        validate_timeout("duration", d)?;
    }
    let input =
        (args.input != "synthetic" && pull_target.is_none()).then(|| Path::new(&args.input));
    let tap = prepare_outputs(
        input,
        outputs.iter().filter_map(|output| match output {
            Output::Recording(file) => Some(file.path()),
            _ => None,
        }),
        global.tap_out.as_deref(),
    )?;

    let cancel = CancellationToken::new();
    let setup_guard = cancel.clone().drop_guard();

    let source = if args.input == "synthetic" {
        spawn_synthetic_source(args.synthetic.clone(), cancel.clone())?
    } else if let Some(target) = pull_target {
        let cfg = ProtocolPullConfig {
            target,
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
            moq: Default::default(),
            ordered: outputs.iter().any(|o| matches!(o, Output::Recording(_))),
        };
        spawn_protocol_pull_source(cfg, tap.producer(), cancel.clone())?
    } else {
        let use_mp4 = match args.in_format {
            Some(FileInputFormat::Mp4) => true,
            Some(FileInputFormat::Flv) => false,
            None => args.input != "-" && is_mp4_file_path(&args.input),
        };
        if use_mp4 {
            let mut cenc_keys = mp4_adapter::cenc::CencKeyRing::default();
            for k in &global.cenc_keys {
                cenc_keys.insert(k.clone());
            }
            spawn_mp4_source(
                Mp4SourceConfig {
                    input: args.input.clone(),
                    loop_input: args.loop_input,
                    pace: args.pace,
                    video_track_id: args.video_track,
                    audio_track_id: args.audio_track,
                    cenc_keys,
                    include_subtitles: global.pull_subtitles,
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

    let sinks = outputs
        .into_iter()
        .map(|output| match output {
            Output::Stats(kind) => Ok(spawn_stats_sink(kind)),
            Output::Recording(file) => Ok(file.spawn(args.flv_mode, cancel.clone())),
            Output::Push(target) => {
                let push_cfg = ProtocolPushConfig {
                    target,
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
                spawn_protocol_push_sink(push_cfg, tap.producer(), cancel.clone())
            }
        })
        .collect::<ClientResult<Vec<_>>>()?;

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
    with_ctrl_c(&cancel, pipeline).await
}

pub async fn run(global: GlobalOpts, args: PipeArgs) -> ClientResult<()> {
    let format = global.format;
    let writes_to_stdout = args.outputs.iter().any(|o| o == "-");
    let report = execute(global, args).await?;
    super::emit_report("pipe", writes_to_stdout, format, &report, |out| {
        let rx_bytes = super::format_optional_bytes(report.source.bytes_received);
        writeln!(
            out,
            "pipe complete: source={} rx_bytes={} -> {} sink(s), frames_forwarded={}, elapsed_ms={}",
            report.source.kind,
            rx_bytes,
            report.sinks.len(),
            report.frames_forwarded,
            report.elapsed_ms,
        )?;
        for (idx, sink) in report.sinks.iter().enumerate() {
            writeln!(
                out,
                "  sink[{idx}]: kind={} target={} frames={} bytes={}",
                sink.kind,
                sink.target.as_deref().unwrap_or("-"),
                sink.frames_consumed,
                sink.bytes_sent,
            )?;
        }
        Ok(())
    })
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
        assert!(matches!(
            err,
            crate::errors::ClientError::InvalidArgument(_)
        ));
    }

    #[test]
    fn rx_bytes_text_distinguishes_unavailable_from_zero() {
        assert_eq!(super::super::format_optional_bytes(None), "n/a");
        assert_eq!(super::super::format_optional_bytes(Some(0)), "0");
        assert_eq!(super::super::format_optional_bytes(Some(42)), "42");
    }
}
