use std::{
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
    time::{Duration, Instant},
};

use analyzer_core::{
    AnalysisSession, AnalyzerError, AnalyzerResult, ByteBacking, EntityAnchor, ExportRange,
    FrameId, Mp4ExpandError, PacketId, SignalingId, demo, export_doctor_json,
    export_doctor_markdown, format_view_text, inspect_lineage_node,
};
use analyzer_live::{CaptureOptions, LiveCaptureError, LiveCaptureHandle};
use clap::{Args, Parser, Subcommand, ValueEnum};
use thiserror::Error;
use tracing_subscriber::{
    EnvFilter, filter::filter_fn, layer::SubscriberExt, util::SubscriberInitExt,
};
use wire_codec::{BitHit, BitPos, DEFAULT_TABLE_INLINE_LIMIT, SyntaxValue};
use yams_diagnostics::{Diagnostic, DiagnosticReport, reason, with_context};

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
        /// Lazily expand an omitted MP4 table entry or half-open range (e.g. `ctts.entries[16242]` or `ctts.entries[16192..16243]`).
        #[arg(long = "expand", value_name = "PATH")]
        expand: Vec<String>,
        /// Expand and highlight the field covering this relative byte offset inside the inspected box.
        #[arg(long = "byte", value_name = "OFFSET")]
        byte: Option<usize>,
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
            layer,
            sub_unit,
            expand,
            byte,
        } => {
            let session = load_session(&input)?;
            let anchor = if let Some(id) = packet {
                EntityAnchor::Packet(PacketId(id))
            } else if let Some(id) = signaling {
                EntityAnchor::Signaling(SignalingId(id))
            } else {
                EntityAnchor::Frame(FrameId(frame.unwrap_or(0)))
            };
            let out = render_inspect_report(&session, anchor, sub_unit, layer, &expand, byte)?;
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
            let session = handle.snapshot();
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
    expand: &[String],
    byte_offset: Option<usize>,
) -> AnalyzerResult<String> {
    use std::fmt::Write as _;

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

    let mut view = inspect_lineage_node(session, layer)?;
    if let Some(offset) = byte_offset {
        if offset >= view.raw_bytes.len() {
            return Err(AnalyzerError::InvalidRange(format!(
                "byte offset {offset} out of range for {} ({} bytes)",
                view.label,
                view.raw_bytes.len()
            )));
        }
        view.expand_mp4_byte(session, offset)
            .map_err(|err| expand_error(&format!("--byte {offset}"), &err))?;
    }
    for path in expand {
        // Expansion succeeds only once every named entry and trailing field exists.
        view.expand_mp4_path(session, path)
            .map_err(|err| expand_error(&format!("--expand '{path}'"), &err))?;
    }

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
    if let Some(offset) = byte_offset {
        let hit = match view.tree.node_at_bit(BitPos::from_byte(offset)) {
            BitHit::Node(id) => view.tree.get(id),
            BitHit::EmulationPreventionByte { enclosing_node, .. } => {
                enclosing_node.and_then(|id| view.tree.get(id))
            }
            BitHit::None => None,
        };
        if let Some(node) = hit {
            let range = node.span.byte_range();
            let _ = writeln!(
                out,
                "Byte @{offset}: {} = {} [@{}..{}]",
                view.tree.logical_node_path(node.id),
                node.formatted_value(),
                range.start,
                range.end
            );
        }
    }
    if view.coverage_summary().is_some() {
        for hint in navigation_hints(&view) {
            let _ = writeln!(out, "{hint}");
        }
    }
    if let EntityAnchor::Frame(frame_id) = selection {
        append_frame_context(&mut out, session, frame_id);
    }
    out.push_str(&format_view_text(&view));
    Ok(out)
}

/// Render an expansion failure, keeping its typed source chain in the safe report.
fn expand_error(what: &str, err: &Mp4ExpandError) -> AnalyzerError {
    let report = DiagnosticReport::capture(err)
        .with_fallback(err.diagnostic_or("analyzer.mp4.expand_failed"));
    AnalyzerError::InvalidRange(format!("{what}: {err} ({report})"))
}

fn is_box_wrapper_segment(seg: &str) -> bool {
    seg == "box_payload"
        || seg == "child_box"
        || seg
            .strip_prefix("child_box[")
            .and_then(|rest| rest.strip_suffix(']'))
            .is_some_and(|idx| !idx.is_empty() && idx.bytes().all(|b| b.is_ascii_digit()))
}

/// At most this many qualified `--expand` / `--byte` hints are printed.
const MAX_HINTS: usize = 3;

/// One hint per table with omitted entries, using the table's full logical path (with
/// `box_payload` / `child_box[i]` wrappers stripped) so the suggested command is concise
/// and unambiguous when several tracks carry large tables.
fn navigation_hints(view: &analyzer_core::InspectView) -> Vec<String> {
    let tree = &view.tree;
    let mut seen = Vec::new();
    let mut hints = Vec::new();
    for range in tree.omitted_ranges() {
        let SyntaxValue::OmittedRange {
            start_index,
            end_index,
            ..
        } = range.value
        else {
            continue;
        };
        let Some(scope) = view.mp4_table_scope(range.id) else {
            continue;
        };
        if seen.contains(&scope) {
            continue;
        }
        seen.push(scope);
        if hints.len() == MAX_HINTS {
            hints.push(
                "Hint: more tables have omitted entries; see the Coverage line below".to_owned(),
            );
            break;
        }
        let scope_path = tree
            .logical_node_path(scope)
            .split('.')
            .filter(|seg| !seg.is_empty() && !is_box_wrapper_segment(seg))
            .collect::<Vec<_>>()
            .join(".");
        let prefix = if scope_path.is_empty() {
            range.name().to_owned()
        } else {
            format!("{scope_path}.{}", range.name())
        };
        let last = end_index.saturating_sub(1);
        let page_end = end_index.min(start_index.saturating_add(DEFAULT_TABLE_INLINE_LIMIT as u32));
        hints.push(format!(
            "Hint: --expand \"{prefix}[{last}]\", --expand \"{prefix}[{start_index}..{page_end}]\", or --byte {} (offset inside this box)",
            range.span.start.byte
        ));
    }
    hints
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
        let report = render_inspect_report(
            &session,
            EntityAnchor::Packet(PacketId(0)),
            None,
            None,
            &[],
            None,
        )
        .unwrap();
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
        let key = render_inspect_report(
            &session,
            EntityAnchor::Frame(FrameId(2)),
            None,
            Some(0),
            &[],
            None,
        )
        .unwrap();
        assert!(key.contains("Reference DPB 0 → 1 · IDR reset · + #2 ST 0"));
        assert!(key.contains("Listed as a candidate by (1) #3\n"));
        let p = render_inspect_report(
            &session,
            EntityAnchor::Frame(FrameId(3)),
            None,
            Some(0),
            &[],
            None,
        )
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
        let tree_txt = render_inspect_report(
            &session,
            EntityAnchor::Frame(FrameId(1)),
            None,
            Some(1),
            &[],
            None,
        )
        .unwrap();
        assert!(tree_txt.contains("AVCProfileIndication: 100"));

        // Inspect sub-unit #1 (SPS) of frame #1 -> verify EBSP 0x03 escapes printed
        let sps_txt = render_inspect_report(
            &session,
            EntityAnchor::Frame(FrameId(1)),
            Some(1),
            Some(1),
            &[],
            None,
        )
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
    fn inspect_supports_repeatable_expand_and_byte_on_large_ctts_mp4() {
        use std::num::NonZeroU32;

        use mp4_formats::{
            boxes::{
                AudioSampleEntryHeader, AvcSampleEntryKind, ChunkOffsetBox, CompositionOffsetBox,
                CttsEntries, CttsEntryV1, FileTypeBox, HandlerBox, MediaBox, MediaDataBox,
                MediaHeaderBox, MediaInformationBox, MovieBox, MovieHeaderBox,
                SampleDescriptionBox, SampleEntry, SampleSizeBox, SampleSizeMode, SampleTableBox,
                SampleToChunkBox, StscEntry, SttsEntry, TimeToSampleBox, TrackBox, TrackHeaderBox,
                VisualSampleEntryHeader, VisualSampleExtensions,
            },
            descriptors::EsdsBox,
            fourcc::FourCC,
            header::{FullBoxHeader, encode_box},
            mp4_box::Mp4Box,
        };
        use wire_codec::WireInspect;

        let cli = Cli::try_parse_from([
            "yams-probe",
            "inspect",
            "sample.mp4",
            "--packet",
            "1",
            "--expand",
            "ctts.entries[16242]",
            "--expand",
            "ctts.entries[16192..16243]",
            "--byte",
            "123",
        ])
        .unwrap();
        let Command::Inspect { expand, byte, .. } = cli.command else {
            panic!("expected Inspect command");
        };
        assert_eq!(
            expand,
            vec!["ctts.entries[16242]", "ctts.entries[16192..16243]"]
        );
        assert_eq!(byte, Some(123));

        let ctts_count = 16_243usize;
        let ftyp = encode_box(
            FourCC::FTYP,
            &FileTypeBox {
                major_brand: FourCC::ISOM,
                minor_version: 512,
                compatible_brands: vec![FourCC::ISOM],
            },
        )
        .unwrap();
        let make_audio = |track_id: u32| TrackBox {
            tkhd: TrackHeaderBox::default_audio(track_id, 2000),
            tref: None,
            edts: None,
            mdia: MediaBox {
                mdhd: MediaHeaderBox {
                    timescale: NonZeroU32::new(48_000).unwrap(),
                    duration: 96_000,
                    ..Default::default()
                },
                hdlr: HandlerBox::audio("SoundHandler"),
                minf: MediaInformationBox {
                    media_header: None,
                    dinf: None,
                    stbl: SampleTableBox {
                        stsd: SampleDescriptionBox {
                            full_header: FullBoxHeader::new(0, 0),
                            entries: vec![SampleEntry::Mp4a {
                                audio: AudioSampleEntryHeader::new(2, 48_000),
                                esds: EsdsBox::from_aac_audio_specific_config(
                                    track_id as u16,
                                    vec![0x11, 0x90].into(),
                                    128_000,
                                ),
                                btrt: None,
                                chnl: None,
                            }],
                        },
                        stts: TimeToSampleBox {
                            full_header: FullBoxHeader::new(0, 0),
                            entries: vec![SttsEntry {
                                sample_count: 1,
                                sample_delta: 1024,
                            }],
                        },
                        ctts: None,
                        stsc: SampleToChunkBox {
                            full_header: FullBoxHeader::new(0, 0),
                            entries: vec![StscEntry {
                                first_chunk: NonZeroU32::new(1).unwrap(),
                                samples_per_chunk: 1,
                                sample_description_index: NonZeroU32::new(1).unwrap(),
                            }],
                        },
                        stsz: SampleSizeBox {
                            full_header: FullBoxHeader::new(0, 0),
                            mode: SampleSizeMode::Uniform {
                                sample_size: NonZeroU32::new(4).unwrap(),
                                sample_count: 1,
                            },
                        },
                        stco: ChunkOffsetBox {
                            full_header: FullBoxHeader::new(0, 0),
                            offsets: vec![0],
                        },
                        stss: None,
                        sdtp: None,
                        sbgp: Vec::new(),
                        sgpd: Vec::new(),
                    },
                },
            },
            udta: None,
            meta: None,
        };
        let mut moov = MovieBox {
            mvhd: MovieHeaderBox {
                duration: 2000,
                next_track_id: 4,
                ..Default::default()
            },
            tracks: vec![
                TrackBox {
                    tkhd: TrackHeaderBox::default_video(1, 1280, 720, 2000),
                    tref: None,
                    edts: None,
                    mdia: MediaBox {
                        mdhd: MediaHeaderBox {
                            timescale: NonZeroU32::new(30_000).unwrap(),
                            duration: 60_000,
                            ..Default::default()
                        },
                        hdlr: HandlerBox::video("VideoHandler"),
                        minf: MediaInformationBox {
                            media_header: None,
                            dinf: None,
                            stbl: SampleTableBox {
                                stsd: SampleDescriptionBox {
                                    full_header: FullBoxHeader::new(0, 0),
                                    entries: vec![SampleEntry::Avc {
                                        kind: AvcSampleEntryKind::Avc1,
                                        visual: VisualSampleEntryHeader::new(1280, 720),
                                        avcc: vec![1, 100, 0, 31, 0xff].into(),
                                        pasp: None,
                                        btrt: None,
                                        visual_ext: VisualSampleExtensions::default(),
                                    }],
                                },
                                stts: TimeToSampleBox {
                                    full_header: FullBoxHeader::new(0, 0),
                                    entries: vec![SttsEntry {
                                        sample_count: ctts_count as u32,
                                        sample_delta: 1000,
                                    }],
                                },
                                ctts: Some(CompositionOffsetBox {
                                    full_header: FullBoxHeader::new(1, 0),
                                    entries: CttsEntries::V1(
                                        (0..ctts_count)
                                            .map(|i| CttsEntryV1 {
                                                sample_count: 1,
                                                sample_offset: if i == ctts_count - 1 {
                                                    -777
                                                } else {
                                                    i as i32
                                                },
                                            })
                                            .collect(),
                                    ),
                                }),
                                stsc: SampleToChunkBox {
                                    full_header: FullBoxHeader::new(0, 0),
                                    entries: vec![StscEntry {
                                        first_chunk: NonZeroU32::new(1).unwrap(),
                                        samples_per_chunk: ctts_count as u32,
                                        sample_description_index: NonZeroU32::new(1).unwrap(),
                                    }],
                                },
                                stsz: SampleSizeBox {
                                    full_header: FullBoxHeader::new(0, 0),
                                    mode: SampleSizeMode::Uniform {
                                        sample_size: NonZeroU32::new(4).unwrap(),
                                        sample_count: ctts_count as u32,
                                    },
                                },
                                stco: ChunkOffsetBox {
                                    full_header: FullBoxHeader::new(0, 0),
                                    offsets: vec![0],
                                },
                                stss: None,
                                sdtp: None,
                                sbgp: Vec::new(),
                                sgpd: Vec::new(),
                            },
                        },
                    },
                    udta: None,
                    meta: None,
                },
                make_audio(2),
                make_audio(3),
            ],
            mvex: None,
            udta: None,
            meta: None,
            pssh: Vec::new(),
        };
        let moov_len = encode_box(FourCC::MOOV, &moov).unwrap().len();
        let mdat_payload_offset = (ftyp.len() + moov_len + 8) as u64;
        for track in &mut moov.tracks {
            track.mdia.minf.stbl.stco.offsets = vec![mdat_payload_offset];
        }
        let moov_bytes = encode_box(FourCC::MOOV, &moov).unwrap();
        assert_eq!(moov_bytes.len(), moov_len);
        let probe = Mp4Box::inspect_bytes(moov_bytes.clone());
        let last_offset_byte = probe
            .tree
            .find_by_path("ctts.entries[64..16243]")
            .unwrap()
            .span
            .byte_range()
            .end
            - 2;
        let mdat = encode_box(
            FourCC::MDAT,
            &MediaDataBox {
                data: vec![0u8; ctts_count * 4].into(),
            },
        )
        .unwrap();
        let mut mp4 = Vec::with_capacity(ftyp.len() + moov_bytes.len() + mdat.len());
        mp4.extend_from_slice(&ftyp);
        mp4.extend_from_slice(&moov_bytes);
        mp4.extend_from_slice(&mdat);
        let session = AnalysisSession::from_bytes("large_ctts.mp4", mp4.into(), None).unwrap();
        let moov_packet = session
            .packets
            .iter()
            .find(|p| p.summary.contains("moov"))
            .map(|p| p.id)
            .unwrap_or(PacketId(1));

        let default_txt = render_inspect_report(
            &session,
            EntityAnchor::Packet(moov_packet),
            None,
            None,
            &[],
            None,
        )
        .unwrap();
        assert!(
            !default_txt.contains("Parse status: ERROR"),
            "{default_txt}"
        );
        assert!(default_txt.contains("Coverage: partial"), "{default_txt}");
        assert!(default_txt.contains("--expand"), "{default_txt}");
        assert!(default_txt.contains("--byte"), "{default_txt}");
        assert!(default_txt.contains("tracks[0]"));
        assert!(default_txt.contains("tracks[1]"));
        assert!(default_txt.contains("tracks[2]"));

        let expanded_one = render_inspect_report(
            &session,
            EntityAnchor::Packet(moov_packet),
            None,
            None,
            &["ctts.entries[16242]".to_owned()],
            None,
        )
        .unwrap();
        assert!(expanded_one.contains("entries[16242]"));
        assert!(expanded_one.contains("sample_offset: -777"));

        let expanded_range = render_inspect_report(
            &session,
            EntityAnchor::Packet(moov_packet),
            None,
            None,
            &["ctts.entries[16192..16243]".to_owned()],
            None,
        )
        .unwrap();
        assert!(expanded_range.contains("entries[16192]"));
        assert!(expanded_range.contains("entries[16242]"));

        let by_byte = render_inspect_report(
            &session,
            EntityAnchor::Packet(moov_packet),
            None,
            None,
            &[],
            Some(last_offset_byte),
        )
        .unwrap();
        assert!(
            by_byte.contains(&format!("Byte @{last_offset_byte}:"))
                && by_byte.contains("entries[16242].sample_offset = -777"),
            "{by_byte}"
        );

        // Coverage is reported once and hints carry the qualified table path.
        assert_eq!(
            default_txt.matches("Coverage: partial").count(),
            1,
            "{default_txt}"
        );
        assert!(
            default_txt.lines().any(|l| l.starts_with("Hint:")
                && l.contains("tracks[0].mdia.minf.stbl.ctts.entries[")
                && !l.contains("box_payload")),
            "{default_txt}"
        );

        // A nonexistent trailing field or an out-of-range entry is an error with a concrete
        // cause and diagnostic code, never "unclassified".
        for (bad, expected_msg, expected_code) in [
            (
                "ctts.entries[16242].nonexistent",
                "has no field 'nonexistent'",
                "mp4.query.missing_field",
            ),
            (
                "ctts.entries[16243]",
                "exceed the table length 16243",
                "mp4.query.out_of_range",
            ),
            (
                "ctts.entries[0..5000]",
                "at most",
                "mp4.expand.range_too_large",
            ),
        ] {
            let err = render_inspect_report(
                &session,
                EntityAnchor::Packet(moov_packet),
                None,
                None,
                &[bad.to_owned()],
                None,
            )
            .unwrap_err();
            let msg = err.to_string();
            assert!(msg.contains("--expand"), "{bad}: {msg}");
            assert!(msg.contains(expected_msg), "{bad}: {msg}");
            assert!(msg.contains(expected_code), "{bad}: {msg}");
            assert!(!msg.contains("unclassified"), "{bad}: {msg}");
        }
    }
}
