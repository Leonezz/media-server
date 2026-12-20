use analyzer_inputs::Movie;
use std::{
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
    time::{Duration, Instant},
};

use analyzer_inputs::{
    AnalysisSession, AnalyzerError, AnalyzerResult, ByteBacking, EntityAnchor, ExportRange,
    ExportTracks, FrameId, PacketId, SignalingId, TrackId, demo, export_doctor_json,
    export_doctor_markdown, format_syntax_tree_text, inspect_lineage_node,
};
use analyzer_live::{CaptureOptions, LiveCaptureError, LiveCaptureHandle, LiveProtocol};
use clap::{Args, Parser, Subcommand, ValueEnum};
use thiserror::Error;
use tracing_subscriber::{
    EnvFilter, filter::filter_fn, layer::SubscriberExt, util::SubscriberInitExt,
};
use yams_diagnostics::{DiagnosticReport, reason, with_context};

#[derive(Parser)]
#[command(
    name = "yams-probe",
    version,
    about = "YAMS headless multi-layer media stream diagnostic & syntax inspection CLI"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run Stream Doctor anomaly diagnosis on a capture file or built-in demo stream.
    Doctor {
        #[command(flatten)]
        input: InputArgs,
        #[arg(long, value_enum, default_value_t = ReportFormat::Text)]
        format: ReportFormat,
    },
    /// Inspect a frame, track, container packet (including MP4 boxes), or signaling message.
    Inspect {
        #[command(flatten)]
        input: InputArgs,
        /// Zero-based frame number (defaults to 0 when no packet or signaling is selected).
        #[arg(long, group = "anchor")]
        frame: Option<u32>,
        /// Zero-based packet number. Also works on initialization-only and media-only files.
        #[arg(long, group = "anchor", conflicts_with = "sub_unit")]
        packet: Option<u32>,
        /// Zero-based signaling message number.
        #[arg(long, group = "anchor", conflicts_with = "sub_unit")]
        signaling: Option<u32>,
        /// Zero-based selector printed by doctor. The MP4 source track ID can repeat across initializations.
        #[arg(long, group = "anchor", conflicts_with = "sub_unit")]
        track: Option<u32>,
        /// Override the selected layer (0 = outermost, increasing toward codec units).
        #[arg(long)]
        layer: Option<usize>,
        /// Optional sub-unit index inside the frame to build lineage from.
        #[arg(long)]
        sub_unit: Option<usize>,
    },
    /// Extract a media slice, optionally starting at the preceding random access point.
    Extract {
        #[command(flatten)]
        input: InputArgs,
        #[arg(long)]
        start: usize,
        #[arg(long)]
        end: usize,
        #[arg(long, default_value_t = false)]
        no_snap_idr: bool,
        /// Zero-based MP4 video track number from doctor. Omit audio for video only.
        #[arg(long)]
        video_track: Option<u32>,
        /// Zero-based MP4 audio track number from doctor. Omit video for audio only.
        #[arg(long)]
        audio_track: Option<u32>,
        #[arg(short, long)]
        output: PathBuf,
    },
    /// Pull and diagnose HTTP-FLV, HTTP-fMP4, HLS, DASH, RTMP, RTSP or MoQ.
    Capture {
        #[arg(value_name = "URL")]
        url: String,
        /// Media protocol (required for `http://` and `https://` URLs; otherwise derived from scheme).
        #[arg(long, value_parser=parse_protocol)]
        protocol: Option<LiveProtocol>,
        /// Omit HTTP and connection records. Keep FLV tags or MP4 boxes and HLS/DASH manifests.
        #[arg(long)]
        strip_transport: bool,
        /// Maximum capture duration in seconds before stopping cleanly.
        #[arg(long, default_value_t = 5)]
        duration: u64,
        #[arg(long, value_enum, default_value_t = ReportFormat::Text)]
        format: ReportFormat,
    },
}

fn parse_protocol(name: &str) -> Result<LiveProtocol, String> {
    analyzer_live::available_protocols()
        .find(|protocol| protocol.id.as_str() == name)
        .ok_or_else(|| {
            format!(
                "choose a protocol from {}",
                analyzer_live::available_protocols()
                    .map(|p| p.id.to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            )
        })
}

#[derive(Args)]
struct InputArgs {
    /// Recording or bitstream (IVF, AV1 OBU, MP4, fMP4, CMAF, local VOD .m3u8/.mpd, FLV, .h264, .h265).
    #[arg(value_name = "FILE", required_unless_present = "demo")]
    file: Option<PathBuf>,
    /// Matching initialization file for a media-only CMAF/fMP4 segment.
    #[arg(long, value_name = "INIT_MP4", conflicts_with = "demo")]
    init: Option<PathBuf>,
    /// Load built-in self-contained demo FLV stream with intentional anomalies.
    #[arg(long, default_value_t = false)]
    demo: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ReportFormat {
    Text,
    Json,
    Markdown,
}

#[with_context]
#[derive(Debug, Error)]
enum ProbeError {
    #[error("{0}")]
    Analyze(#[from] AnalyzerError),
    #[error("{}", .0.public_message())]
    Capture(#[from] LiveCaptureError),
    #[error("capture duration exceeds the clock range")]
    DurationOverflow,
    #[context(from = tracing_subscriber::util::TryInitError)]
    #[error("could not initialize logging")]
    Logger,
    #[context(from = io::Error, diagnostic)]
    #[error("could not write the report")]
    Output,
}

impl ProbeError {
    fn public_message(&self) -> String {
        match self {
            Self::Analyze(error) => error.public_message(),
            Self::Logger(_) => {
                let report =
                    DiagnosticReport::capture(self).with_fallback(reason!("logger.subscriber"));
                format!("{self} ({report})")
            }
            Self::Output(_) => {
                let report = DiagnosticReport::capture(self).with_fallback(reason!("probe.output"));
                format!("{self} ({report})")
            }
            _ => self.to_string(),
        }
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    if let Err(error) = setup_logger().and_then(|()| run(cli, io::stdout())) {
        let _ = writeln!(io::stderr().lock(), "error: {}", error.public_message());
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn setup_logger() -> Result<(), ProbeError> {
    tracing_subscriber::fmt()
        .with_env_filter(observability::env_filter_or(|| EnvFilter::new("error")))
        .with_writer(io::stderr)
        .log_internal_errors(false)
        .finish()
        .with(filter_fn(observability::allow_transport_log))
        .try_init()?;
    Ok(())
}

fn load_session(input: &InputArgs) -> AnalyzerResult<AnalysisSession> {
    if input.demo {
        return analyzer_inputs::Inputs::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None);
    }
    let path = input
        .file
        .as_ref()
        .ok_or_else(|| AnalyzerError::InvalidRange("missing input path".to_owned()))?;
    if let Some(init) = &input.init {
        return analyzer_inputs::Inputs::try_open_mp4_pair(init, path, &mut ())?
            .filter(|(media, _)| *media == path)
            .map(|(_, session)| session)
            .ok_or_else(|| {
                AnalyzerError::InvalidRange(
                    "expected --init with an initialization file and a separate media fragment"
                        .into(),
                )
            });
    }
    analyzer_live::open_recording(path)
}

fn run(cli: Cli, mut writer: impl Write) -> Result<(), ProbeError> {
    match cli.command {
        Command::Doctor { input, format } => {
            let session = load_session(&input)?;
            let output = render_doctor_report(&session, format)?;
            writeln!(writer, "{output}")?;
        }
        Command::Inspect {
            input,
            frame,
            packet,
            signaling,
            track,
            layer,
            sub_unit,
        } => {
            let session = load_session(&input)?;
            let anchor = if let Some(id) = packet {
                EntityAnchor::Packet(PacketId(id))
            } else if let Some(id) = signaling {
                EntityAnchor::Signaling(SignalingId(id))
            } else if let Some(id) = track {
                EntityAnchor::TrackConfig(TrackId(id))
            } else {
                EntityAnchor::Frame(FrameId(frame.unwrap_or(0)))
            };
            let out = render_inspect_report(&session, anchor, sub_unit, layer)?;
            write!(writer, "{out}")?;
        }
        Command::Extract {
            input,
            start,
            end,
            no_snap_idr,
            video_track,
            audio_track,
            output,
        } => {
            let session = load_session(&input)?;
            let range = ExportRange {
                start_frame: start,
                end_frame: end,
                snap_to_gop_idr: !no_snap_idr,
            };
            let inputs: Vec<_> = input.file.into_iter().chain(input.init).collect();
            let request = if video_track.is_none() && audio_track.is_none() {
                range.into()
            } else {
                range.with_tracks(ExportTracks {
                    video: video_track.map(TrackId),
                    audio: audio_track.map(TrackId),
                })
            };
            let length = analyzer_core::export::write_sample(&session, request, &output, &inputs)?;
            writeln!(
                writer,
                "Extracted {} bytes to {} (snap_to_gop_idr={})",
                length,
                output.display(),
                !no_snap_idr
            )?;
        }
        Command::Capture {
            url,
            protocol,
            strip_transport,
            duration,
            format,
        } => {
            let deadline = Instant::now()
                .checked_add(Duration::from_secs(duration.max(1)))
                .ok_or(ProbeError::DurationOverflow)?;
            let handle = LiveCaptureHandle::start_with_options(
                url,
                CaptureOptions {
                    protocol,
                    strip_transport,
                    ..CaptureOptions::default()
                },
            )?;
            while !handle.status().is_terminal() {
                let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                    break;
                };
                std::thread::sleep(remaining.min(Duration::from_millis(100)));
            }
            handle.stop_and_wait(Duration::from_secs(3))?;
            let session = handle.snapshot()?;
            let output = render_doctor_report(&session, format)?;
            writeln!(writer, "{output}")?;
        }
    }
    writer.flush()?;
    Ok(())
}

fn render_doctor_report(session: &AnalysisSession, format: ReportFormat) -> AnalyzerResult<String> {
    match format {
        ReportFormat::Json => export_doctor_json(session),
        ReportFormat::Markdown => Ok(export_doctor_markdown(session)),
        ReportFormat::Text => {
            let mut out = String::new();
            use std::fmt::Write;
            let _ = writeln!(
                out,
                "Session: {} | Format: {} | Size: {} B | Duration: {} ms | Frames: {} (Key: {})",
                session.name,
                session.summary.format.short_label(),
                session.summary.total_bytes,
                session.summary.duration_ms,
                session.summary.frame_count,
                session.summary.keyframe_count,
            );
            let _ = writeln!(out, "Tracks:");
            for t in &session.tracks {
                let track_num = t.id.0;
                let indexed_samples = session.indexed_samples(t.id);
                if let Some(info) = &t.container_info {
                    let _ = writeln!(
                        out,
                        "  --track {track_num}  {} [{:?} / {}] ({})",
                        t.label,
                        t.kind,
                        t.codec.short_name(),
                        info.describe_details(indexed_samples)
                    );
                } else {
                    let _ = writeln!(
                        out,
                        "  --track {track_num}  {} [{:?} / {}]",
                        t.label,
                        t.kind,
                        t.codec.short_name()
                    );
                }
            }
            let _ = writeln!(
                out,
                "Diagnostics ({} errors, {} warnings):",
                session.summary.error_count, session.summary.warning_count
            );
            for issue in &session.diagnostics {
                let frame_str = issue
                    .frame_id
                    .map(|f| format!("frame #{}", f.0))
                    .unwrap_or_else(|| "global".to_owned());
                let _ = writeln!(
                    out,
                    "  [{}] {} ({}): {}",
                    issue.severity.label(),
                    issue.code,
                    frame_str,
                    issue.title
                );
            }
            Ok(out)
        }
    }
}

fn render_inspect_report(
    session: &AnalysisSession,
    selection: EntityAnchor,
    sub_unit_idx: Option<usize>,
    layer_idx: Option<usize>,
) -> AnalyzerResult<String> {
    if let EntityAnchor::TrackConfig(id) = selection
        && session.track(id).is_none()
    {
        return Err(AnalyzerError::InvalidRange(format!(
            "track index {} out of range ({} tracks)",
            id.0,
            session.tracks.len()
        )));
    }
    let anchor = if let (EntityAnchor::Frame(frame_id), Some(su_idx)) = (selection, sub_unit_idx) {
        let subs = session.sub_units_of(frame_id);
        let sub = subs.get(su_idx).ok_or_else(|| {
            AnalyzerError::InvalidRange(format!(
                "sub-unit index {su_idx} out of range for frame #{} ({} sub-units)",
                frame_id.0,
                subs.len()
            ))
        })?;
        EntityAnchor::SubUnit(sub.id)
    } else {
        selection
    };

    let stack = session.resolve_lineage(anchor);
    if stack.slots.is_empty() {
        return Err(AnalyzerError::InvalidRange(format!(
            "no syntax for {anchor:?} ({} frames, {} packets, {} signaling messages)",
            session.frames.len(),
            session.packets.len(),
            session.signaling.len()
        )));
    }
    let layer_idx = layer_idx.unwrap_or(stack.active_slot);
    let layer = stack
        .slots
        .get(layer_idx)
        .and_then(|slot| slot.active_node())
        .ok_or_else(|| {
            AnalyzerError::InvalidRange(format!(
                "layer index {layer_idx} out of range (available {})",
                stack.slots.len()
            ))
        })?;

    let view = inspect_lineage_node(session, layer)?;
    let location = match &view.backing {
        ByteBacking::StreamSlice { layer_range, .. } => {
            if let Some((file, at)) = session.source.relative_file_position(layer_range.start) {
                let name = file.display();
                format!(
                    "{name} +{at}, media offset {}..{}",
                    layer_range.start, layer_range.end
                )
            } else {
                format!("file offset {}..{}", layer_range.start, layer_range.end)
            }
        }
        ByteBacking::Reassembled { source_ranges, .. } => {
            format!("reassembled from {} fragments", source_ranges.len())
        }
        ByteBacking::Redacted { .. } => "redacted transcript, local offsets".to_owned(),
        ByteBacking::Transport { kind, .. } => {
            format!("{} {}, local offsets", kind.protocol, kind.label)
        }
    };
    let mut out = format!(
        "Layer [{}]: {} ({} bytes @ {location})\n",
        layer.badge,
        view.label,
        view.raw_bytes.len()
    );
    if let Some(err) = &view.error_message {
        out.push_str(&format!("Parse status: ERROR ({err})\n"));
    }
    if let EntityAnchor::Frame(frame_id) = selection {
        append_frame_context(&mut out, session, frame_id);
        append_presentation(&mut out, session, anchor);
    }
    out.push_str(&format_syntax_tree_text(&view.tree));
    Ok(out)
}

fn append_presentation(out: &mut String, session: &AnalysisSession, anchor: EntityAnchor) {
    use analyzer_core::presentation::{ActionKind, DecodeAction};

    let graph = session.presentation();
    let mut describe = |action: &DecodeAction| {
        if let Some(display) = action.display.and_then(|id| graph.display(id)) {
            out.push_str(&format!(
                "Display #{} · trigger record #{} · ",
                display.id.0, action.record.0
            ));
            match display.target {
                Ok(id) => {
                    let picture = graph.picture(id).expect("indexed display target");
                    let origin = graph.action(picture.producer).expect("indexed producer");
                    out.push_str(&format!(
                        "picture #{} from record #{}",
                        id.0, origin.record.0
                    ));
                    if let Some(span) = session.action_spans(origin.id).next() {
                        out.push_str(&format!(" · first unit at byte {}", span.range.start));
                    }
                    out.push('\n');
                }
                Err(reason) => out.push_str(&format!("{reason}\n")),
            }
        } else if let ActionKind::Reconstruct(id) = action.kind {
            out.push_str(&format!(
                "Hidden picture #{} from record #{}\n",
                id.0, action.record.0
            ));
        } else if let ActionKind::Unresolved(reason) = action.kind {
            out.push_str(&format!(
                "Unresolved action in record #{} · {reason}\n",
                action.record.0
            ));
        }
    };
    match anchor {
        EntityAnchor::Frame(id) => graph.actions_for_record(id).for_each(describe),
        EntityAnchor::SubUnit(id) => {
            if let Some(action) = graph.action_for_unit(id) {
                describe(action);
            }
        }
        _ => {}
    }
}

fn append_frame_context(out: &mut String, session: &AnalysisSession, frame_id: FrameId) {
    use std::fmt::Write as _;

    if let Some(rec) = session.mp4_record(frame_id) {
        let _ = writeln!(
            out,
            "Track {} · description {} · initialization packet #{}",
            rec.source.track_id, rec.source.description_index, rec.init.0
        );
        if let Some(clock) = rec.clock() {
            let _ = writeln!(
                out,
                "Source ticks (1/{} s) · DTS {} · PTS {} · duration {} · composition offset {:+}",
                clock.timescale,
                clock.dts,
                clock.pts(),
                clock.duration,
                clock.composition_offset
            );
            let _ = writeln!(
                out,
                "Timeline · DTS {} ns · PTS {} ns",
                rec.dts_ns, rec.pts_ns
            );
        }
    }
    let codec = session
        .frame(frame_id)
        .map_or("Video", |frame| frame.codec.short_name());
    if let Some(picture) = session.picture_references(frame_id) {
        out.push_str(&format!("{codec} picture: {picture}\n"));
        out.push_str(&format!("  {}\n", picture.dpb));
        let dependents = session.reference_dependents(frame_id);
        if !dependents.is_empty() {
            let _ = write!(out, "  Listed as a candidate by ({})", dependents.len());
            for id in dependents {
                let _ = write!(out, " #{}", id.0);
            }
            out.push('\n');
        }
        if let Some(rps) = picture.rps_summary() {
            out.push_str(&format!("  {rps}\n"));
        }
        for (index, slice) in picture.slices.iter().enumerate() {
            let label = if slice.lists.iter().all(Vec::is_empty) {
                ""
            } else {
                " (candidate frames)"
            };
            out.push_str(&format!(
                "  Slice {}/{}{label}: {slice}\n",
                index + 1,
                picture.slices.len()
            ));
        }
    } else if let Some(reason) = session.reference_error(frame_id) {
        out.push_str(&format!("{codec} references unavailable: {reason}\n"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extract_keeps_zero_based_mp4_track_ids_and_omitted_kinds() {
        let args = [
            "yams-probe",
            "extract",
            "movie.mp4",
            "--start",
            "0",
            "--end",
            "12",
            "-o",
            "clip.mp4",
        ];
        for (extra, expected) in [
            (&[][..], (None, None)),
            (&["--video-track", "0"], (Some(0), None)),
            (&["--audio-track", "7"], (None, Some(7))),
            (
                &["--video-track", "2", "--audio-track", "9"],
                (Some(2), Some(9)),
            ),
        ] {
            let cli = Cli::try_parse_from(args.into_iter().chain(extra.iter().copied())).unwrap();
            let Command::Extract {
                video_track,
                audio_track,
                ..
            } = cli.command
            else {
                unreachable!()
            };
            assert_eq!((video_track, audio_track), expected);
        }
        assert!(Cli::try_parse_from(args.into_iter().chain(["--audio-track", "-1"])).is_err());
    }

    #[test]
    fn capture_rejects_clock_overflow_before_parsing_the_url() {
        let cli = Cli::try_parse_from([
            "yams-probe",
            "capture",
            "PRIVATE_URL",
            "--duration",
            &u64::MAX.to_string(),
        ])
        .unwrap();
        let mut output = Vec::new();
        assert!(matches!(
            run(cli, &mut output),
            Err(ProbeError::DurationOverflow)
        ));
        assert!(output.is_empty());
        let cli = Cli::try_parse_from(["yams-probe", "capture", "PRIVATE_URL"]).unwrap();
        let error = run(cli, &mut output).unwrap_err();
        let message = error.public_message();
        assert!(matches!(
            error,
            ProbeError::Capture(LiveCaptureError::InvalidUrl(_))
        ));
        assert!(message.contains("capture.invalid_url") && !message.contains("PRIVATE_"));
        assert!(output.is_empty());
    }

    #[test]
    fn a_failed_report_write_returns_its_io_source() {
        struct Broken;
        impl io::Write for Broken {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::Error::new(io::ErrorKind::BrokenPipe, "PRIVATE_PIPE"))
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let cli = Cli::try_parse_from(["yams-probe", "doctor", "--demo"]).unwrap();
        let error = run(cli, Broken).unwrap_err();
        assert!(matches!(error, ProbeError::Output(_)));
        assert_eq!(DiagnosticReport::capture(&error).code(), "io.broken_pipe");
        let message = error.public_message();
        assert!(message.contains("io.broken_pipe") && !message.contains("PRIVATE_PIPE"));
    }

    #[test]
    fn capture_transport_is_opt_out() {
        for strip in [false, true] {
            let mut args = vec![
                "yams-probe",
                "capture",
                "https://example.test/live.flv",
                "--protocol",
                "httpflv",
            ];
            if strip {
                args.push("--strip-transport");
            }
            let cli = Cli::try_parse_from(args).unwrap();
            assert!(matches!(
                cli.command,
                Command::Capture {
                    protocol: Some(analyzer_inputs::protocols::HTTP_FLV),
                    strip_transport,
                    ..
                } if strip_transport == strip
            ));
        }

        let cli = Cli::try_parse_from([
            "yams-probe",
            "capture",
            "https://user:secret@example.test/PRIVATE/live.flv",
        ])
        .unwrap();
        let error = run(cli, Vec::new()).unwrap_err();
        assert!(matches!(
            error,
            ProbeError::Capture(LiveCaptureError::ProtocolRequired)
        ));
        let message = error.public_message();
        assert!(
            message.contains("capture.protocol_required")
                && !message.contains("secret")
                && !message.contains("PRIVATE"),
            "{message}"
        );

        let cli = Cli::try_parse_from([
            "yams-probe",
            "capture",
            "http://example.test/PRIVATE/live",
            "--protocol",
            "moq",
        ])
        .unwrap();
        let error = run(cli, Vec::new()).unwrap_err();
        assert!(matches!(
            error,
            ProbeError::Capture(LiveCaptureError::ProtocolSchemeMismatch {
                protocol: analyzer_inputs::protocols::MOQ
            })
        ));
        let message = error.public_message();
        assert!(
            message.contains("capture.protocol_mismatch") && !message.contains("PRIVATE"),
            "{message}"
        );
    }

    #[test]
    fn inspect_packet_works_without_frames_and_rejects_conflicting_selectors() {
        for args in [
            ["--frame", "0", "--packet", "0"],
            ["--signaling", "0", "--packet", "0"],
            ["--packet", "0", "--sub-unit", "0"],
        ] {
            assert!(
                Cli::try_parse_from(
                    ["yams-probe", "inspect", "test.m4s"]
                        .into_iter()
                        .chain(args)
                )
                .is_err()
            );
        }
        let cli =
            Cli::try_parse_from(["yams-probe", "inspect", "test.m4s", "--packet", "0"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Inspect {
                packet: Some(0),
                layer: None,
                ..
            }
        ));
        let bytes = b"\0\0\0\x14stypmsdh\0\0\0\x01iso6\0\0\0\x0cmdatdata";
        let session =
            analyzer_inputs::Inputs::from_bytes("part.m4s", bytes.to_vec().into(), None).unwrap();
        assert!(session.frames.is_empty());
        let report =
            render_inspect_report(&session, EntityAnchor::Packet(PacketId(0)), None, None).unwrap();
        assert!(report.contains("major_brand"), "{report}");
    }

    #[test]
    fn inspect_keeps_the_display_trigger_and_hidden_origin_separate() {
        let bytes = vec![
            0x0a, 11, 2, 0, 0, 5, 0x5d, 0xff, 0xe3, 0xc6, 0xaf, 0x98, 4, 0x32, 4, 0x28, 2, 0x90,
            0, // hidden refresh of slot 7
            0x1a, 1, 0xf8, // show slot 7
            0x1a, 1, 0x88, // slot 0 has no picture
        ];
        let session = analyzer_inputs::Inputs::from_bytes(
            "display.obu",
            bytes.into(),
            Some(std::path::Path::new("display.obu")),
        )
        .unwrap();
        let inspect = |id| {
            render_inspect_report(&session, EntityAnchor::Frame(FrameId(id)), None, None).unwrap()
        };
        assert!(inspect(1).contains("Hidden picture #0"));
        let shown = inspect(2);
        assert!(
            shown.contains("Display #0 · trigger record #2 · picture #0 from record #1"),
            "{shown}"
        );
        assert!(shown.contains("frame_to_show_map_idx: 7"), "{shown}");
        let missing = inspect(3);
        assert!(
            missing.contains("Display #1 · trigger record #3 · reference slot 0 is empty"),
            "{missing}"
        );
    }

    #[test]
    fn inspect_rejects_missing_track_even_when_a_container_header_exists() {
        let inspect = |id| {
            let cli =
                Cli::try_parse_from(["yams-probe", "inspect", "--demo", "--track", id]).unwrap();
            let mut out = Vec::new();
            let result = run(cli, &mut out);
            (result, out)
        };
        let (result, out) = inspect("999");
        assert!(matches!(
            result,
            Err(ProbeError::Analyze(AnalyzerError::InvalidRange(_)))
        ));
        assert!(out.is_empty());
        let (result, out) = inspect("1");
        result.unwrap();
        assert!(
            String::from_utf8(out)
                .unwrap()
                .contains("AVCProfileIndication")
        );
    }

    #[test]
    fn inspect_lists_each_later_picture_once_across_multiple_slices() {
        let bytes = vec![
            0, 0, 1, 0x67, 0x42, 0xc0, 0x0a, 0xda, 0x25, 0xb0, 0x11, 0, 0, 3, 0, 1, 0, 0, 3, 0,
            0x3c, 0x0f, 0x12, 0x26, 0xa0, 0, 0, 1, 0x68, 0xce, 0x0f, 0xc8, 0, 0, 1, 0x65, 0x88,
            0x84, 0x3a, 0x26, 0x28, 0, 0, 1, 0x65, 0x62, 0x21, 0x0e, 0x89, 0x8a, 0, 0, 1, 0x41,
            0x9a, 0x20, 0x26, 0x9c, 0, 0, 1, 0x41, 0x66, 0x88, 9, 0xa7,
        ];
        let session = analyzer_inputs::Inputs::from_bytes(
            "two-slices.h264",
            bytes.into(),
            Some(std::path::Path::new("two-slices.h264")),
        )
        .unwrap();
        let key = render_inspect_report(&session, EntityAnchor::Frame(FrameId(2)), None, Some(0))
            .unwrap();
        assert!(key.contains("Reference DPB 0 → 1 · IDR reset · + #2 ST 0"));
        assert!(key.contains("Listed as a candidate by (1) #3\n"));
        let p = render_inspect_report(&session, EntityAnchor::Frame(FrameId(3)), None, Some(0))
            .unwrap();
        assert_eq!(p.matches("L0 [#2]").count(), 2);
        assert!(!p.contains("Listed as a candidate"));
    }

    #[test]
    fn test_cli_parse_and_demo_doctor_inspect() {
        let cli =
            Cli::try_parse_from(["yams-probe", "doctor", "--demo", "--format", "json"]).unwrap();
        let Command::Doctor { input, format } = cli.command else {
            panic!("expected Doctor command");
        };
        assert_eq!(format, ReportFormat::Json);
        let session = load_session(&input).unwrap();
        let json = render_doctor_report(&session, format).unwrap();
        assert!(json.contains("DTS_ROLLBACK"));

        // Inspect frame #1 layer #1 (avcC sequence header) -> verify bit-accurate syntax tree output
        let tree_txt =
            render_inspect_report(&session, EntityAnchor::Frame(FrameId(1)), None, Some(1))
                .unwrap();
        assert!(tree_txt.contains("AVCProfileIndication: 100"));

        // Inspect sub-unit #1 (SPS) of frame #1 -> verify EBSP 0x03 escapes printed
        let sps_txt =
            render_inspect_report(&session, EntityAnchor::Frame(FrameId(1)), Some(1), Some(1))
                .unwrap();
        assert!(sps_txt.contains("EBSP 0x03 escapes at bytes"));

        // Verify capture CLI parsing
        let cap_cli = Cli::try_parse_from([
            "yams-probe",
            "capture",
            "rtsp://127.0.0.1:8554/live",
            "--duration",
            "3",
        ])
        .unwrap();
        assert!(matches!(
            cap_cli.command,
            Command::Capture { duration: 3, .. }
        ));
    }

    #[test]
    fn doctor_and_inspect_track_expose_unindexed_selected_tracks() {
        fn mp4_box(fourcc: &[u8; 4], payload: &[u8]) -> Vec<u8> {
            let mut out = Vec::with_capacity(8 + payload.len());
            out.extend_from_slice(&((8 + payload.len()) as u32).to_be_bytes());
            out.extend_from_slice(fourcc);
            out.extend_from_slice(payload);
            out
        }
        fn full_box(fourcc: &[u8; 4], version: u8, flags: u32, payload: &[u8]) -> Vec<u8> {
            let mut body = Vec::with_capacity(4 + payload.len());
            body.push(version);
            body.extend_from_slice(&flags.to_be_bytes()[1..]);
            body.extend_from_slice(payload);
            mp4_box(fourcc, &body)
        }
        // Minimal audio-only MP4 with unsupported ac-3 sample entry.
        let ftyp = mp4_box(b"ftyp", b"isom\0\0\x02\0isom");
        let mut mvhd = vec![0u8; 96];
        mvhd[8..12].copy_from_slice(&1000u32.to_be_bytes());
        mvhd[16..20].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        mvhd[20..22].copy_from_slice(&0x0100u16.to_be_bytes());
        mvhd[32..36].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        mvhd[48..52].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        mvhd[64..68].copy_from_slice(&0x4000_0000u32.to_be_bytes());
        mvhd[92..96].copy_from_slice(&2u32.to_be_bytes());
        let mut tkhd = vec![0u8; 80];
        tkhd[8..12].copy_from_slice(&3u32.to_be_bytes());
        tkhd[32..34].copy_from_slice(&0x0100u16.to_be_bytes());
        tkhd[36..40].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        tkhd[52..56].copy_from_slice(&0x0001_0000u32.to_be_bytes());
        tkhd[68..72].copy_from_slice(&0x4000_0000u32.to_be_bytes());
        let mut mdhd = vec![0u8; 20];
        mdhd[8..12].copy_from_slice(&48_000u32.to_be_bytes());
        mdhd[16..18].copy_from_slice(&0x55c4u16.to_be_bytes()); // "und"
        let mut hdlr = vec![0u8; 20];
        hdlr[4..8].copy_from_slice(b"soun");
        hdlr.extend_from_slice(b"AC-3\0");
        let mut ac3_body = vec![0u8; 28];
        ac3_body[6..8].copy_from_slice(&1u16.to_be_bytes());
        ac3_body[16..18].copy_from_slice(&6u16.to_be_bytes()); // placeholder channels
        ac3_body[18..20].copy_from_slice(&16u16.to_be_bytes());
        ac3_body[24..28].copy_from_slice(&(48_000u32 << 16).to_be_bytes());
        ac3_body.extend_from_slice(&mp4_box(b"dac3", &[0x08, 0x38, 0x00]));
        let mut stsd = 1u32.to_be_bytes().to_vec();
        stsd.extend_from_slice(&mp4_box(b"ac-3", &ac3_body));
        let stbl = mp4_box(
            b"stbl",
            &[
                full_box(b"stsd", 0, 0, &stsd),
                full_box(b"stts", 0, 0, &0u32.to_be_bytes()),
                full_box(b"stsc", 0, 0, &0u32.to_be_bytes()),
                full_box(b"stsz", 0, 0, &[0u8; 8]),
                full_box(b"stco", 0, 0, &0u32.to_be_bytes()),
            ]
            .concat(),
        );
        let minf = mp4_box(b"minf", &stbl);
        let mdia = mp4_box(
            b"mdia",
            &[
                full_box(b"mdhd", 0, 0, &mdhd),
                full_box(b"hdlr", 0, 0, &hdlr),
                minf,
            ]
            .concat(),
        );
        let trak = mp4_box(b"trak", &[full_box(b"tkhd", 0, 3, &tkhd), mdia].concat());
        let moov = mp4_box(b"moov", &[full_box(b"mvhd", 0, 0, &mvhd), trak].concat());
        let session =
            analyzer_inputs::Inputs::from_bytes("ac3.mp4", [ftyp, moov].concat().into(), None)
                .unwrap();

        let cli =
            Cli::try_parse_from(["yams-probe", "inspect", "ac3.mp4", "--track", "0"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Inspect { track: Some(0), .. }
        ));
        assert!(
            Cli::try_parse_from([
                "yams-probe",
                "inspect",
                "ac3.mp4",
                "--track",
                "0",
                "--frame",
                "0"
            ])
            .is_err()
        );

        let text = render_doctor_report(&session, ReportFormat::Text).unwrap();
        assert!(
            text.contains("--track 0  AC-3 · Track 3 · moov #1")
                && text.contains("handler=soun")
                && text.contains("entry=ac-3"),
            "{text}"
        );
        let md = render_doctor_report(&session, ReportFormat::Markdown).unwrap();
        assert!(
            md.contains("`--track 0` AC-3 · Track 3 · moov #1") && md.contains("entry=ac-3"),
            "{md}"
        );
        let json = render_doctor_report(&session, ReportFormat::Json).unwrap();
        assert!(
            json.contains("\"source_track_id\": 3")
                && json.contains("\"sample_entry_fourcc\": \"ac-3\""),
            "{json}"
        );

        let inspected =
            render_inspect_report(&session, EntityAnchor::TrackConfig(TrackId(0)), None, None)
                .unwrap();
        assert!(inspected.contains("ac-3"), "{inspected}");
    }

    #[test]
    fn doctor_json_accepts_reordered_video_and_reports_genuine_pts_gap() {
        use analyzer_inputs::{
            ByteSource, FrameKind, MediaFrame, MediaTrack, SessionBuilder, SessionOrigin, TrackId,
            TrackKind, ingest::IngestDraft,
        };

        let make_session = |gap_ms: i64| {
            let mut draft = IngestDraft {
                tracks: vec![MediaTrack {
                    id: TrackId(0),
                    kind: TrackKind::Video,
                    codec: analyzer_inputs::codecs::AVC,
                    label: "Video".to_owned(),
                    timescale: 1000,
                    decoder_config: None,
                    width: Some(1280),
                    height: Some(720),
                    sample_rate: None,
                    channels: None,
                    source_track_id: None,
                    init_packet: None,
                    container_info: None,
                }],
                ..Default::default()
            };
            // Decode order jumps forward to frame at PTS 600ms before delivering 33..566ms.
            let pts_order: Vec<i64> = [
                0, 18, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17,
            ]
            .into_iter()
            .map(|idx| idx * 33 + if idx >= 10 { gap_ms } else { 0 })
            .collect();
            for (i, pts_ms) in pts_order.into_iter().enumerate() {
                let dts_ms = i as i64 * 33;
                draft.frames.push(MediaFrame {
                    id: FrameId(i as u32),
                    track_id: TrackId(0),
                    index: i,
                    kind: if i == 0 {
                        FrameKind::VideoKey
                    } else {
                        FrameKind::VideoDelta
                    },
                    codec: analyzer_inputs::codecs::AVC,
                    dts_ms,
                    pts_ms,
                    cts_ms: pts_ms - dts_ms,
                    duration_ms: Some(33),
                    byte_range: 0..0,
                    payload_range: 0..0,
                    gop_index: 1,
                    sub_units: Vec::new(),
                    packet_ids: Vec::new(),
                    is_corrupted: false,
                    is_error_propagated: false,
                    summary: format!("frame {i}"),
                });
            }
            SessionBuilder::new(analyzer_inputs::formats::MP4, SessionOrigin::Recording)
                .finish(
                    ByteSource::from_bytes("reordered.mp4", vec![].into()),
                    draft,
                )
                .unwrap()
        };

        let clean_json = render_doctor_report(&make_session(0), ReportFormat::Json).unwrap();
        assert!(!clean_json.contains("PTS_DISCONTINUITY"), "{clean_json}");

        let gapped_json = render_doctor_report(&make_session(400), ReportFormat::Json).unwrap();
        assert!(gapped_json.contains("PTS_DISCONTINUITY"), "{gapped_json}");
        assert!(gapped_json.contains("330ms to 730ms"), "{gapped_json}");
    }
}
