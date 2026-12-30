use std::path::Path;

use stream_types::tap_archive::SessionRole;
use tokio_util::sync::CancellationToken;

use crate::{
    cli::{FileInputFormat, GlobalOpts, PipeArgs},
    commands::with_ctrl_c,
    errors::{ClientError, ClientResult},
    pipeline::{
        PipelineReport, run_with_tap,
        sinks::{
            protocol::{ProtocolPushConfig, spawn_protocol_push_sink},
            recording::{FileOutput, prepare_outputs},
            stats::spawn_stats_sink,
        },
        sources::{
            Destination, FileInput, FileSource,
            mp4::is_mp4_file_path,
            protocol::{ProtocolPullConfig, PullPurpose, spawn_pull_with_selection},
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
    let cancel = CancellationToken::new();
    with_ctrl_c(&cancel, execute_inner(global, args, cancel.clone())).await
}

async fn execute_inner(
    global: GlobalOpts,
    args: PipeArgs,
    cancel: CancellationToken,
) -> ClientResult<PipelineReport> {
    enum Output {
        Stats(&'static str),
        Push(PreparedTarget),
        Recording(FileOutput),
    }
    let local_path =
        (!is_url(&args.input) && args.input != "synthetic").then_some(args.input.as_str());
    FileInput::check_options(
        "--in-format",
        args.in_format,
        local_path,
        args.input_rate,
        args.ivf_pts_as_dts,
    )?;
    if matches!(
        args.in_format,
        Some(FileInputFormat::Ivf | FileInputFormat::Vvc | FileInputFormat::Av2)
    ) && args.in_protocol.is_some()
    {
        return Err(ClientError::InvalidArgument(
            "IVF, VVC and AV2 inputs require a local regular file".into(),
        ));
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
    if args.in_format == Some(FileInputFormat::Ts)
        && (pull_target.is_some() || args.input == "synthetic")
    {
        return Err(ClientError::InvalidArgument(
            "--in-format ts requires a local file or stdin ('-')".into(),
        ));
    }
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
    let format = args.in_format.unwrap_or_else(|| {
        if Path::new(&args.input)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("ts"))
        {
            FileInputFormat::Ts
        } else if input.is_some() && args.input != "-" && is_mp4_file_path(&args.input) {
            FileInputFormat::Mp4
        } else {
            FileInputFormat::Flv
        }
    });
    let use_mp4 = input.is_some() && format == FileInputFormat::Mp4;
    if !use_mp4 && (args.video_track.is_some() || args.audio_track.is_some()) {
        return Err(ClientError::InvalidArgument(
            "--video-track and --audio-track require MP4 input (use --in-format mp4 for stdin)"
                .into(),
        ));
    }
    let plan = FileInput::plan(
        format,
        args.input_rate,
        args.ivf_pts_as_dts,
        outputs.iter().filter_map(|output| match output {
            Output::Stats(_) => None,
            Output::Recording(file) => Some(Destination::File(file.format())),
            Output::Push(t) => Some(Destination::Push(&t.endpoint)),
        }),
    )?;
    let tap = prepare_outputs(
        input,
        outputs.iter().filter_map(|output| match output {
            Output::Recording(file) => Some(file.path()),
            _ => None,
        }),
        global.tap_out.as_deref(),
    )?;

    let setup_guard = cancel.clone().drop_guard();
    let needs_selection = outputs
        .iter()
        .any(|o| matches!(o, Output::Recording(file) if file.needs_track_selection()));

    let (source, track_selection) = if args.input == "synthetic" {
        (
            spawn_synthetic_source(args.synthetic.clone(), cancel.clone())?,
            None,
        )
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
        let purpose = if needs_selection {
            PullPurpose::RecordWithSelection
        } else {
            PullPurpose::Playback
        };
        spawn_pull_with_selection(
            cfg,
            tap.producer(SessionRole::Pull)?,
            cancel.clone(),
            purpose,
        )?
    } else {
        FileSource {
            plan,
            input: args.input,
            loop_input: args.loop_input,
            pace: args.pace,
            video_track: args.video_track,
            audio_track: args.audio_track,
        }
        .spawn(&global, cancel.clone(), needs_selection)
        .await?
    };

    let sinks = outputs
        .into_iter()
        .map(|output| match output {
            Output::Stats(kind) => Ok(spawn_stats_sink(kind)),
            Output::Recording(file) => {
                Ok(file.spawn(args.flv_mode, cancel.clone(), track_selection.clone()))
            }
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
                    source: source.capabilities.clone(),
                };
                spawn_protocol_push_sink(push_cfg, tap.producer(SessionRole::Push)?, cancel.clone())
            }
        })
        .collect::<ClientResult<Vec<_>>>()?;

    let tap = tap.start()?;
    let _ = setup_guard.disarm();
    run_with_tap(source, sinks, args.duration, args.max_frames, cancel, tap).await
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
        super::write_track_selection(out, &report.source)?;
        super::write_protocol_detail(out, report.source.detail.as_ref())?;
        for (idx, sink) in report.sinks.iter().enumerate() {
            writeln!(
                out,
                "  sink[{idx}]: kind={} target={} frames={} bytes={}",
                sink.kind,
                sink.target.as_deref().unwrap_or("-"),
                sink.frames_consumed,
                sink.bytes_sent,
            )?;
            super::write_protocol_detail(out, sink.detail.as_ref())?;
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
                ivf_pts_as_dts: None,
                input_rate: None,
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
