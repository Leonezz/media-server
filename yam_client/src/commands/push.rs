use std::path::Path;

use tokio_util::sync::CancellationToken;

use crate::{
    cli::{FileInputFormat, GlobalOpts, PushArgs, PushSourceKind, SyntheticAudioChoice},
    commands::with_ctrl_c,
    errors::{ClientError, ClientResult},
    pipeline::{
        PipelineReport, run_with_tap,
        sinks::{
            protocol::{ProtocolPushConfig, spawn_protocol_push_sink},
            recording::prepare_outputs,
        },
        sources::{FileSource, IvfInput, synthetic::spawn_synthetic_source},
        validate_timeout,
    },
    target::{Direction, Endpoint, PreparedTarget},
};

pub async fn execute(global: GlobalOpts, args: PushArgs) -> ClientResult<PipelineReport> {
    let cancel = CancellationToken::new();
    with_ctrl_c(&cancel, execute_inner(global, args, cancel.clone())).await
}

async fn execute_inner(
    global: GlobalOpts,
    args: PushArgs,
    cancel: CancellationToken,
) -> ClientResult<PipelineReport> {
    let target =
        PreparedTarget::parse(&args.target, args.protocol.map(Into::into), Direction::Push)?;
    validate_timeout("connect_timeout", global.connect_timeout)?;
    validate_timeout("idle_timeout", global.idle_timeout)?;
    if let Some(d) = args.duration {
        validate_timeout("duration", d)?;
    }
    if let Some(d) = args.ice_restart_after {
        validate_timeout("ice_restart_after", d)?;
    }
    if args.source != PushSourceKind::Mp4
        && (args.video_track.is_some() || args.audio_track.is_some())
    {
        return Err(ClientError::InvalidArgument(
            "--video-track and --audio-track require --source mp4".into(),
        ));
    }
    let format = match args.source {
        PushSourceKind::Synthetic => None,
        PushSourceKind::Flv => Some(FileInputFormat::Flv),
        PushSourceKind::Mp4 => Some(FileInputFormat::Mp4),
        PushSourceKind::Ts => Some(FileInputFormat::Ts),
        PushSourceKind::Ivf => Some(FileInputFormat::Ivf),
    };
    if format.is_none() && args.input.as_deref().is_some_and(IvfInput::has_extension) {
        return Err(ClientError::InvalidArgument(
            "IVF files require --source ivf --ivf-pts-as-dts <LAST_DURATION_TICKS>".into(),
        ));
    }
    if args.ivf_pts_as_dts.is_some() && format != Some(FileInputFormat::Ivf) {
        return Err(ClientError::InvalidArgument(
            "--ivf-pts-as-dts requires --source ivf".into(),
        ));
    }
    if format == Some(FileInputFormat::Ivf) && !matches!(target.endpoint, Endpoint::Cmaf(_)) {
        return Err(ClientError::InvalidArgument(
            "AV2 IVF publishing requires --protocol cmaf".into(),
        ));
    }
    let input = format.and(args.input.as_deref()).map(Path::new);
    let tap = prepare_outputs(input, [], global.tap_out.as_deref())?;
    let setup_guard = cancel.clone().drop_guard();

    let source = if let Some(format) = format {
        FileSource {
            format,
            input: args.input.ok_or_else(|| {
                ClientError::InvalidArgument("file sources require --input <PATH_OR_->".into())
            })?,
            ivf: args.ivf_pts_as_dts.map(|ticks| IvfInput::Cmaf {
                ticks,
                recording: false,
            }),
            loop_input: args.loop_input,
            pace: args.pace,
            video_track: args.video_track,
            audio_track: args.audio_track,
        }
        .spawn(&global, cancel.clone(), false)
        .await?
        .0
    } else {
        let mut synthetic = args.synthetic.clone();
        if synthetic.audio.is_none() && matches!(target.endpoint, Endpoint::Gb28181(_)) {
            synthetic.audio = Some(SyntheticAudioChoice::Pcmu);
        }
        spawn_synthetic_source(synthetic, cancel.clone())?
    };

    let push_cfg = ProtocolPushConfig {
        target,
        global: global.clone(),
        rtsp_transport: args.rtsp_transport,
        ice_policy: args.ice_policy,
        ice_servers: args.ice_servers.clone(),
        ice_restart_after: args.ice_restart_after,
        ice_restart_rebind: args.ice_restart_rebind,
        simulcast: args.synthetic.simulcast.clone(),
        moq_underlay: args.moq_underlay,
        moq_publish_mode: args.moq_publish_mode,
        source: source.capabilities.clone(),
    };

    let sink = spawn_protocol_push_sink(push_cfg, tap.producer(), cancel.clone())?;
    let tap = tap.start()?;
    let _ = setup_guard.disarm();
    run_with_tap(source, vec![sink], args.duration, None, cancel, tap).await
}

pub async fn run(global: GlobalOpts, args: PushArgs) -> ClientResult<()> {
    let format = global.format;
    let report = execute(global, args).await?;
    super::emit_report("push", false, format, &report, |out| {
        write_push_summary(out, &report)
    })
}

fn write_push_summary(
    out: &mut dyn std::io::Write,
    report: &PipelineReport,
) -> std::io::Result<()> {
    let sink = &report.sinks[0];
    let rx_bytes = super::format_optional_bytes(report.source.bytes_received);
    writeln!(
        out,
        "push complete: target={} source={} rx_bytes={} frames_forwarded={} tx_frames={} elapsed_ms={} tx_bytes={}",
        sink.target.as_deref().unwrap_or("-"),
        report.source.kind,
        rx_bytes,
        report.frames_forwarded,
        sink.frames_consumed,
        report.elapsed_ms,
        sink.bytes_sent,
    )?;
    super::write_protocol_detail(out, sink.detail.as_ref())?;
    super::write_track_selection(out, &report.source)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pipeline::{SinkReport, SourceReport};

    #[test]
    fn push_text_summary_reports_rx_bytes_distinctly_and_includes_sink_tx_frames() {
        let synthetic = PipelineReport {
            source: SourceReport {
                kind: "synthetic".into(),
                bytes_received: None,
                frames_emitted: 43,
                ..Default::default()
            },
            sinks: vec![SinkReport {
                kind: "whip-push".into(),
                target: Some("http://127.0.0.1:8000".into()),
                frames_consumed: 38,
                bytes_sent: 12_345,
                ..Default::default()
            }],
            frames_forwarded: 40,
            elapsed_ms: 500,
        };
        let mut buf = Vec::new();
        write_push_summary(&mut buf, &synthetic).unwrap();
        let text = String::from_utf8(buf).unwrap();
        assert!(text.contains("rx_bytes=n/a"), "{text}");
        assert!(text.contains("frames_forwarded=40 tx_frames=38"), "{text}");
        assert!(text.contains("tx_bytes=12345"), "{text}");

        let empty_file = PipelineReport {
            source: SourceReport {
                kind: "flv".into(),
                bytes_received: Some(0),
                ..Default::default()
            },
            sinks: vec![SinkReport {
                kind: "moq-quic-push".into(),
                target: Some("moqt://127.0.0.1:4443".into()),
                frames_consumed: 0,
                bytes_sent: 512,
                ..Default::default()
            }],
            frames_forwarded: 0,
            elapsed_ms: 15,
        };
        let mut buf = Vec::new();
        write_push_summary(&mut buf, &empty_file).unwrap();
        let text = String::from_utf8(buf).unwrap();
        assert!(text.contains("rx_bytes=0"), "{text}");
        assert!(text.contains("frames_forwarded=0 tx_frames=0"), "{text}");
        assert!(text.contains("tx_bytes=512"), "{text}");
    }
}
