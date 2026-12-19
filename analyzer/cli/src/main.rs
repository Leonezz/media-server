use std::{
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
    time::{Duration, Instant},
};

use analyzer_core::{
    AnalysisSession, AnalyzerError, AnalyzerResult, ByteBacking, DoctorConfig, DoctorProfile,
    EntityAnchor, ExportRange, FrameId, PacketId, SignalingId, demo, export_doctor_json,
    export_doctor_markdown, format_syntax_tree_text, inspect_lineage_node,
};
use analyzer_live::{CaptureOptions, LiveCaptureError, LiveCaptureHandle};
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

fn parse_positive_i64(raw: &str) -> Result<i64, String> {
    let value: i64 = raw
        .parse()
        .map_err(|_| format!("invalid millisecond threshold: {raw}"))?;
    if value <= 0 {
        return Err("threshold must be a positive integer in milliseconds".to_owned());
    }
    Ok(value)
}

#[derive(Subcommand)]
enum Command {
    /// Run Stream Doctor anomaly diagnosis on a capture file or built-in demo stream.
    Doctor {
        #[command(flatten)]
        input: InputArgs,
        #[arg(long, value_enum, default_value_t = ReportFormat::Text)]
        format: ReportFormat,
        /// Evaluate against live-delivery keyframe interval targets instead of recording seekability notes.
        #[arg(long, default_value_t = false)]
        delivery_target: bool,
        /// Strict maximum keyframe interval target in milliseconds (implies --delivery-target).
        #[arg(long, value_name = "MS", value_parser = parse_positive_i64)]
        max_gop_ms: Option<i64>,
    },
    /// Inspect a frame, container packet (including MP4 boxes), or signaling message.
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
        /// Override the selected layer (0 = outermost, increasing toward codec units).
        #[arg(long)]
        layer: Option<usize>,
        /// Optional sub-unit index inside the frame to build lineage from.
        #[arg(long)]
        sub_unit: Option<usize>,
    },
    /// Extract a playable media slice (optionally snapping start backward to nearest IDR).
    Extract {
        #[command(flatten)]
        input: InputArgs,
        #[arg(long)]
        start: usize,
        #[arg(long)]
        end: usize,
        #[arg(long, default_value_t = false)]
        no_snap_idr: bool,
        #[arg(short, long)]
        output: PathBuf,
    },
    /// Pull and diagnose HTTP-FLV, HTTP-fMP4, HLS, DASH, RTMP, RTSP or MoQ.
    Capture {
        #[arg(value_name = "URL")]
        url: String,
        /// Omit HTTP and connection records. Keep FLV tags or MP4 boxes and HLS/DASH manifests.
        #[arg(long)]
        strip_transport: bool,
        /// Maximum capture duration in seconds before stopping cleanly.
        #[arg(long, default_value_t = 5)]
        duration: u64,
        /// Strict maximum keyframe interval target in milliseconds for live delivery diagnostics.
        #[arg(long, value_name = "MS", value_parser = parse_positive_i64)]
        max_gop_ms: Option<i64>,
        #[arg(long, value_enum, default_value_t = ReportFormat::Text)]
        format: ReportFormat,
    },
}

#[derive(Args)]
struct InputArgs {
    /// Path to a recording or bitstream (MP4, fMP4, CMAF, local VOD .m3u8/.mpd, FLV, .h264, .h265).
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
        return AnalysisSession::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None);
    }
    let path = input
        .file
        .as_ref()
        .ok_or_else(|| AnalyzerError::InvalidRange("missing input path".to_owned()))?;
    if let Some(init) = &input.init {
        return AnalysisSession::try_open_mp4_pair(init, path, &mut ())?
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
        Command::Doctor {
            input,
            format,
            delivery_target,
            max_gop_ms,
        } => {
            let mut session = load_session(&input)?;
            if delivery_target || max_gop_ms.is_some() {
                let mut config = DoctorConfig::for_profile(DoctorProfile::LiveDelivery);
                if let Some(ms) = max_gop_ms {
                    config = config.with_max_gop_ms(ms);
                }
                session = session.reanalyze(config);
            }
            let output = render_doctor_report(&session, format)?;
            writeln!(writer, "{output}")?;
        }
        Command::Inspect {
            input,
            frame,
            packet,
            signaling,
            layer,
            sub_unit,
        } => {
            let session = load_session(&input)?;
            let anchor = if let Some(id) = packet {
                EntityAnchor::Packet(PacketId(id))
            } else if let Some(id) = signaling {
                EntityAnchor::Signaling(SignalingId(id))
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
            output,
        } => {
            let session = load_session(&input)?;
            let range = ExportRange {
                start_frame: start,
                end_frame: end,
                snap_to_gop_idr: !no_snap_idr,
            };
            let inputs: Vec<_> = input.file.into_iter().chain(input.init).collect();
            let length = analyzer_core::export::write_sample(&session, range, &output, &inputs)?;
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
            strip_transport,
            duration,
            max_gop_ms,
            format,
        } => {
            let deadline = Instant::now()
                .checked_add(Duration::from_secs(duration.max(1)))
                .ok_or(ProbeError::DurationOverflow)?;
            let handle = LiveCaptureHandle::start_with_options(
                url,
                CaptureOptions {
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
            let mut session = handle.snapshot();
            if let Some(ms) = max_gop_ms {
                session = session.reanalyze(
                    DoctorConfig::for_profile(DoctorProfile::LiveDelivery).with_max_gop_ms(ms),
                );
            }
            let output = render_doctor_report(&session, format)?;
            writeln!(writer, "{output}")?;
        }
    }
    writer.flush()?;
    Ok(())
}

fn format_ms_range(min_ms: Option<i64>, max_ms: Option<i64>) -> Option<String> {
    match (min_ms, max_ms) {
        (Some(min), Some(max)) if min == max => Some(format!("{max} ms")),
        (Some(min), Some(max)) => Some(format!("{min}–{max} ms")),
        _ => None,
    }
}

fn render_doctor_report(session: &AnalysisSession, format: ReportFormat) -> AnalyzerResult<String> {
    match format {
        ReportFormat::Json => export_doctor_json(session),
        ReportFormat::Markdown => Ok(export_doctor_markdown(session)),
        ReportFormat::Text => {
            let mut out = String::new();
            use std::fmt::Write;
            let groups = session.diagnostic_groups();
            let total_events = session.diagnostics.len();
            let group_word = if groups.len() == 1 { "group" } else { "groups" };
            let _ = writeln!(
                out,
                "Session: {} | Format: {} | Profile: {} | Size: {} B | Duration: {} ms | Frames: {} (Key: {})",
                session.name,
                session.summary.format.short_label(),
                session.doctor_config.profile.label(),
                session.summary.total_bytes,
                session.summary.duration_ms,
                session.summary.frame_count,
                session.summary.keyframe_count,
            );
            let _ = writeln!(out, "Tracks:");
            for t in &session.tracks {
                let _ = writeln!(
                    out,
                    "  #{} {} [{:?} / {}]",
                    t.id.0,
                    t.label,
                    t.kind,
                    t.codec.short_name()
                );
            }
            let _ = writeln!(
                out,
                "Diagnostics: {} errors, {} warnings, {} observations ({total_events} total events across {} {group_word})",
                session.summary.error_count,
                session.summary.warning_count,
                session.summary.info_count,
                groups.len(),
            );
            if groups.is_empty() {
                let _ = writeln!(out, "Grouped summary: none");
            } else {
                let _ = writeln!(out, "Grouped summary:");
                for group in &groups {
                    let scope = group
                        .track_id
                        .map(|id| format!("track #{}", id.0))
                        .unwrap_or_else(|| "session".to_owned());
                    let worst = match (group.worst_frame_id, group.worst_packet_id) {
                        (Some(frame), _) => format!("frame #{}", frame.0),
                        (None, Some(packet)) => format!("packet #{}", packet.0),
                        (None, None) => "session".to_owned(),
                    };
                    let mut details = vec![format!("{} occurrences", group.count)];
                    if let Some(range) =
                        format_ms_range(group.min_measured_ms, group.max_measured_ms)
                    {
                        details.push(format!("range {range}"));
                    }
                    if let Some(threshold) = group.threshold_ms {
                        details.push(format!("threshold {threshold} ms"));
                    }
                    match group.worst_timestamp_ms {
                        Some(ts) => details.push(format!("worst {worst} @ {ts} ms")),
                        None => details.push(format!("worst {worst}")),
                    }
                    let _ = writeln!(
                        out,
                        "  [{}] {} ({}; {}): {} — {}",
                        group.severity.label(),
                        group.code,
                        scope,
                        details.join(", "),
                        group.title,
                        group.summary
                    );
                }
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
        ByteBacking::Http { kind, .. } => format!("HTTP {}, local offsets", kind.label()),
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
    }
    out.push_str(&format_syntax_tree_text(&view.tree));
    Ok(out)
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
            let mut args = vec!["yams-probe", "capture", "https://example.test/live.flv"];
            if strip {
                args.push("--strip-transport");
            }
            let cli = Cli::try_parse_from(args).unwrap();
            assert!(
                matches!(cli.command, Command::Capture { strip_transport, .. } if strip_transport == strip)
            );
        }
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
        let session = AnalysisSession::from_bytes("part.m4s", bytes.to_vec().into(), None).unwrap();
        assert!(session.frames.is_empty());
        let report =
            render_inspect_report(&session, EntityAnchor::Packet(PacketId(0)), None, None).unwrap();
        assert!(report.contains("major_brand"), "{report}");
    }

    #[test]
    fn inspect_lists_each_later_picture_once_across_multiple_slices() {
        let bytes = vec![
            0, 0, 1, 0x67, 0x42, 0xc0, 0x0a, 0xda, 0x25, 0xb0, 0x11, 0, 0, 3, 0, 1, 0, 0, 3, 0,
            0x3c, 0x0f, 0x12, 0x26, 0xa0, 0, 0, 1, 0x68, 0xce, 0x0f, 0xc8, 0, 0, 1, 0x65, 0x88,
            0x84, 0x3a, 0x26, 0x28, 0, 0, 1, 0x65, 0x62, 0x21, 0x0e, 0x89, 0x8a, 0, 0, 1, 0x41,
            0x9a, 0x20, 0x26, 0x9c, 0, 0, 1, 0x41, 0x66, 0x88, 9, 0xa7,
        ];
        let session = AnalysisSession::from_bytes(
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
        let Command::Doctor { input, format, .. } = cli.command else {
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

    fn write_video_flv_tag(out: &mut Vec<u8>, timestamp_ms: u32, body: &[u8]) {
        let size = body.len() as u32;
        out.push(9);
        out.extend_from_slice(&size.to_be_bytes()[1..]);
        out.extend_from_slice(&timestamp_ms.to_be_bytes()[1..]);
        out.push((timestamp_ms >> 24) as u8);
        out.extend_from_slice(&[0, 0, 0]);
        out.extend_from_slice(body);
        out.extend_from_slice(&(11 + size).to_be_bytes());
    }

    fn build_long_gop_flv(late_error: bool) -> Vec<u8> {
        let demo =
            AnalysisSession::from_bytes("demo.flv", demo::build_demo_flv_bytes(), None).unwrap();
        let avcc = demo
            .tracks
            .iter()
            .find(|t| t.codec == analyzer_core::CodecKind::H264)
            .unwrap()
            .decoder_config
            .as_ref()
            .unwrap();
        let mut flv = b"FLV\x01\x01\0\0\0\x09\0\0\0\0".to_vec();
        let mut cfg = vec![0x17, 0x00, 0x00, 0x00, 0x00];
        cfg.extend_from_slice(avcc);
        write_video_flv_tag(&mut flv, 0, &cfg);

        let mut idr = vec![0x17, 0x01, 0x00, 0x00, 0x00];
        for nalu in [b"\x09\xf0".as_slice(), b"\x65\x88\x84\x21\xa0"] {
            idr.extend_from_slice(&(nalu.len() as u32).to_be_bytes());
            idr.extend_from_slice(nalu);
        }
        let mut delta = vec![0x27, 0x01, 0x00, 0x00, 0x00];
        for nalu in [b"\x09\xf0".as_slice(), b"\x41\x9a\x20\x30\x40"] {
            delta.extend_from_slice(&(nalu.len() as u32).to_be_bytes());
            delta.extend_from_slice(nalu);
        }
        let mut ts = 0u32;
        for i in 0..=65usize {
            if i > 0 {
                let interval = match i {
                    1 => 4_033,
                    65 => 8_333,
                    n => 4_033 + ((n - 1) as u32) * 4_300 / 64,
                };
                let target = ts + interval;
                let mut cur = ts + 250;
                while cur < target {
                    write_video_flv_tag(&mut flv, cur, &delta);
                    cur += 250;
                }
                ts = target;
            }
            write_video_flv_tag(&mut flv, ts, &idr);
        }
        if late_error {
            let bad = [
                0x27, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x40, 0x41, 0x9a, 0xee, 0xff,
            ];
            write_video_flv_tag(&mut flv, ts - 50, &bad);
        }
        flv
    }

    #[test]
    fn doctor_cli_reports_long_gop_observations_delivery_target_and_mixed_priority() {
        assert!(
            Cli::try_parse_from(["yams-probe", "doctor", "--demo", "--max-gop-ms", "0"]).is_err()
        );

        let dir = tempfile::tempdir().unwrap();
        let healthy = dir.path().join("long-gop.flv");
        std::fs::write(&healthy, build_long_gop_flv(false)).unwrap();

        let run_cli = |args: &[&str]| -> String {
            let cli = Cli::try_parse_from(args).unwrap();
            let mut out = Vec::new();
            run(cli, &mut out).unwrap();
            String::from_utf8(out).unwrap()
        };

        let path = healthy.to_str().unwrap();
        let text = run_cli(&["yams-probe", "doctor", path]);
        assert!(text.contains("Profile: recording"), "{text}");
        assert!(
            text.contains("0 errors, 0 warnings, 65 observations (65 total events across 1 group)"),
            "{text}"
        );
        assert!(text.contains("[INFO] LONG_GOP"), "{text}");
        assert!(text.contains("4033–8333 ms"), "{text}");
        assert!(!text.to_ascii_lowercase().contains("corrupt"), "{text}");

        let json_str = run_cli(&["yams-probe", "doctor", path, "--format", "json"]);
        let json: serde_json::Value = serde_json::from_str(&json_str).unwrap();
        assert_eq!(json["doctor_profile"], "recording");
        assert_eq!(json["diagnostic_counts"]["total_events"], 65);
        assert_eq!(json["diagnostic_counts"]["group_count"], 1);
        assert_eq!(json["diagnostic_counts"]["error_count"], 0);
        assert_eq!(json["diagnostic_counts"]["warning_count"], 0);
        assert_eq!(json["diagnostic_counts"]["info_count"], 65);
        assert_eq!(json["diagnostic_groups"][0]["severity"], "Info");
        assert_eq!(json["diagnostic_groups"][0]["count"], 65);
        assert_eq!(json["diagnostics"].as_array().unwrap().len(), 65);

        let md = run_cli(&["yams-probe", "doctor", path, "--format", "markdown"]);
        assert!(md.contains("Doctor profile**: recording"), "{md}");
        assert!(
            md.contains("## Diagnostic Groups (1 group, 65 events)"),
            "{md}"
        );
        assert!(md.contains("## Individual Diagnostics (65)"), "{md}");

        let strict_str = run_cli(&[
            "yams-probe",
            "doctor",
            path,
            "--delivery-target",
            "--max-gop-ms",
            "2000",
            "--format",
            "json",
        ]);
        let strict: serde_json::Value = serde_json::from_str(&strict_str).unwrap();
        assert_eq!(strict["doctor_profile"], "live_delivery");
        assert_eq!(strict["diagnostic_counts"]["warning_count"], 65);
        assert_eq!(strict["diagnostic_counts"]["info_count"], 0);
        assert_eq!(strict["diagnostic_groups"][0]["severity"], "Warning");
        assert_eq!(strict["diagnostic_groups"][0]["threshold_ms"], 2000);
        assert!(
            strict["diagnostic_groups"][0]["summary"]
                .as_str()
                .unwrap()
                .contains("live join latency")
        );

        let mixed = dir.path().join("mixed.flv");
        std::fs::write(&mixed, build_long_gop_flv(true)).unwrap();
        let mixed_path = mixed.to_str().unwrap();

        let mixed_text = run_cli(&["yams-probe", "doctor", mixed_path]);
        let err_pos = mixed_text.find("[ERROR] CORRUPTED_FRAME").unwrap();
        let dts_pos = mixed_text.find("[ERROR] DTS_ROLLBACK").unwrap();
        let gop_pos = mixed_text.find("[INFO] LONG_GOP").unwrap();
        assert!(err_pos < gop_pos && dts_pos < gop_pos, "{mixed_text}");

        let mixed_json_str = run_cli(&["yams-probe", "doctor", mixed_path, "--format", "json"]);
        let mixed_json: serde_json::Value = serde_json::from_str(&mixed_json_str).unwrap();
        assert_eq!(mixed_json["diagnostic_counts"]["total_events"], 67);
        assert_eq!(mixed_json["diagnostic_counts"]["group_count"], 3);
        assert_eq!(
            mixed_json["diagnostic_groups"][0]["code"],
            "CORRUPTED_FRAME"
        );
        assert_eq!(mixed_json["diagnostic_groups"][1]["code"], "DTS_ROLLBACK");
        assert_eq!(mixed_json["diagnostic_groups"][2]["code"], "LONG_GOP");
        assert_eq!(mixed_json["diagnostics"].as_array().unwrap().len(), 67);
    }
}
