use std::{path::PathBuf, time::Duration};

use analyzer_core::{
    AnalysisSession, AnalyzerError, AnalyzerResult, ByteBacking, EntityAnchor, ExportRange,
    FrameId, demo, export_doctor_json, export_doctor_markdown, format_syntax_tree_text,
    inspect_lineage_node,
};
use analyzer_live::{CaptureOptions, LiveCaptureHandle};
use clap::{Args, Parser, Subcommand, ValueEnum};

#[derive(Debug, Parser)]
#[command(
    name = "yams-probe",
    about = "YAMS headless multi-layer media stream diagnostic & syntax inspection CLI"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Run Stream Doctor anomaly diagnosis on a capture file or built-in demo stream.
    Doctor {
        #[command(flatten)]
        input: InputArgs,
        #[arg(long, value_enum, default_value_t = ReportFormat::Text)]
        format: ReportFormat,
    },
    /// Inspect bit-accurate WireInspect syntax tree & EBSP escape offsets for a frame layer.
    Inspect {
        #[command(flatten)]
        input: InputArgs,
        #[arg(long, default_value_t = 0)]
        frame: u32,
        /// Lineage layer index (0 = container tag, 1 = codec sub-unit).
        #[arg(long, default_value_t = 0)]
        layer: usize,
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
    /// Pull and diagnose a live stream URL (http(s) FLV, rtmp(s), rtsp(s), moq(t)).
    Capture {
        #[arg(value_name = "URL")]
        url: String,
        /// Keep only media tags when capturing HTTP(S)-FLV. Omit connection and HTTP records.
        #[arg(long)]
        strip_transport: bool,
        /// Maximum capture duration in seconds before stopping cleanly.
        #[arg(long, default_value_t = 5)]
        duration: u64,
        #[arg(long, value_enum, default_value_t = ReportFormat::Text)]
        format: ReportFormat,
    },
}

#[derive(Debug, Args)]
struct InputArgs {
    /// Path to a recording or bitstream (MP4, fMP4, CMAF segment, FLV, .h264, .h265).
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

fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env())
        .init();

    let cli = Cli::parse();
    if let Err(err) = run(cli) {
        eprintln!("error: {err}");
        std::process::exit(1);
    }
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
    AnalysisSession::open_file(path)
}

fn run(cli: Cli) -> AnalyzerResult<()> {
    match cli.command {
        Command::Doctor { input, format } => {
            let session = load_session(&input)?;
            let output = render_doctor_report(&session, format)?;
            println!("{output}");
        }
        Command::Inspect {
            input,
            frame,
            layer,
            sub_unit,
        } => {
            let session = load_session(&input)?;
            let out = render_inspect_report(&session, FrameId(frame), sub_unit, layer)?;
            print!("{out}");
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
            println!(
                "Extracted {} bytes to {} (snap_to_gop_idr={})",
                length,
                output.display(),
                !no_snap_idr
            );
        }
        Command::Capture {
            url,
            strip_transport,
            duration,
            format,
        } => {
            let handle = LiveCaptureHandle::start_with_options(
                &url,
                CaptureOptions {
                    strip_transport,
                    ..CaptureOptions::default()
                },
            )
            .map_err(|e| AnalyzerError::ParseFailed {
                context: "live capture".to_owned(),
                detail: e.to_string(),
            })?;
            let deadline = std::time::Instant::now() + Duration::from_secs(duration.max(1));
            while std::time::Instant::now() < deadline {
                if handle.status().is_terminal() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            handle
                .stop_and_wait(Duration::from_secs(3))
                .map_err(|err| AnalyzerError::ParseFailed {
                    context: "live capture".to_owned(),
                    detail: err.to_string(),
                })?;
            let session = handle.snapshot();
            let output = render_doctor_report(&session, format)?;
            println!("{output}");
        }
    }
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
    frame_id: FrameId,
    sub_unit_idx: Option<usize>,
    layer_idx: usize,
) -> AnalyzerResult<String> {
    let anchor = if let Some(su_idx) = sub_unit_idx {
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
        EntityAnchor::Frame(frame_id)
    };

    let stack = session.resolve_lineage(anchor);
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
            format!("file offset {}..{}", layer_range.start, layer_range.end)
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
    let codec = session
        .frame(frame_id)
        .map_or("Video", |frame| frame.codec.short_name());
    if let Some(picture) = session.picture_references(frame_id) {
        out.push_str(&format!("{codec} picture: {picture}\n"));
        out.push_str(&format!("  {}\n", picture.dpb));
        let dependents = session.reference_dependents(frame_id);
        if !dependents.is_empty() {
            use std::fmt::Write as _;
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
    out.push_str(&format_syntax_tree_text(&view.tree));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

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
        let key = render_inspect_report(&session, FrameId(2), None, 0).unwrap();
        assert!(key.contains("Reference DPB 0 → 1 · IDR reset · + #2 ST 0"));
        assert!(key.contains("Listed as a candidate by (1) #3\n"));
        let p = render_inspect_report(&session, FrameId(3), None, 0).unwrap();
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
        let tree_txt = render_inspect_report(&session, FrameId(1), None, 1).unwrap();
        assert!(tree_txt.contains("AVCProfileIndication: 100"));

        // Inspect sub-unit #1 (SPS) of frame #1 -> verify EBSP 0x03 escapes printed
        let sps_txt = render_inspect_report(&session, FrameId(1), Some(1), 1).unwrap();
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
}
