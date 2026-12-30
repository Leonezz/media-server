mod audio;
mod capture;
mod catalog;
mod compare;
mod doctor;
mod extract;
mod inspect;
mod output;
mod plan;
mod query;
mod selection;
mod tap;
#[cfg(feature = "tui")]
mod tui;
mod video;

use analyzer_inputs::{InputOptions, Movie, VvcOperatingPoint};
use std::{
    io::{self, Write},
    path::PathBuf,
    process::ExitCode,
};

use analyzer_inputs::{
    AnalysisSession, AnalyzerError, AnalyzerResult, ByteBacking, EntityAnchor, Expansion,
    ExpansionError, FrameId, demo, format_view_text, inspect_lineage_node,
};
use analyzer_live::LiveCaptureError;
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
    /// Exit with code 5 when the requested analysis is only partially available.
    #[arg(long, global = true)]
    require_complete: bool,
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Open a local recording, demo or live URL in the interactive Analyzer.
    #[cfg(feature = "tui")]
    #[command(mut_arg("file", |arg| arg.value_name("FILE_OR_URL").help("Local recording, manifest, bitstream or live URL. HTTP(S) requires --protocol.")))]
    Tui(tui::Request),
    /// Describe the input, inventory, clocks and indexed tracks.
    Info {
        #[command(flatten)]
        input: InputArgs,
        #[arg(long)]
        track: Option<u32>,
        #[arg(long)]
        verbose: bool,
        #[arg(long, value_enum, default_value_t)]
        format: output::Format,
    },
    /// Discover registered readers, protocols and analyzers. Optionally check a source.
    Capabilities {
        #[command(flatten)]
        input: InputArgs,
        /// Limit to a codec reported by this build (case-insensitive).
        #[arg(long)]
        codec: Option<String>,
        #[arg(long)]
        track: Option<u32>,
        #[arg(long, visible_alias = "frame")]
        record: Option<u32>,
        #[arg(long, value_enum, default_value_t)]
        format: output::Format,
    },
    /// List indexed entities or discover filter fields with "query fields".
    Query(query::Query),
    /// Read a versioned, payload-free WireTap JSONL archive.
    Tap(tap::Request),
    /// Run a versioned read-only plan or process JSON lines on one indexed recording.
    Run {
        #[command(flatten)]
        input: InputArgs,
        /// JSON plan file, or - for stdin.
        #[arg(long, required_unless_present = "stdio", conflicts_with = "stdio")]
        plan: Option<PathBuf>,
        /// One JSON request per line on stdin, one JSON reply per line on stdout.
        #[arg(long)]
        stdio: bool,
        #[arg(long, value_enum)]
        format: Option<output::Format>,
    },
    /// Compare stream inventories, timing, syntax, video previews or native audio.
    Compare(compare::Compare),
    /// Analyze audio frames, samples, spectra and time windows, or save native PCM.
    Audio {
        #[command(flatten)]
        request: audio::Request,
        #[command(flatten)]
        input: InputArgs,
        #[arg(long, value_enum, default_value_t)]
        format: output::Format,
    },
    /// Analyze decoded video or inspect indexed reference candidates.
    Video {
        #[command(flatten)]
        request: video::Request,
        #[command(flatten)]
        input: InputArgs,
        #[arg(long, value_enum, default_value_t)]
        format: output::Format,
    },
    /// Run Stream Doctor anomaly diagnosis on a capture file or built-in demo stream.
    Doctor {
        #[command(flatten)]
        input: InputArgs,
        #[arg(long, value_enum, default_value_t = ReportFormat::Text)]
        format: ReportFormat,
        /// Include every individual diagnostic event in text output.
        #[arg(long)]
        verbose: bool,
        #[command(flatten)]
        request: doctor::Request,
        /// Return code 3 after reporting any diagnostic at or above this severity.
        #[arg(long, value_enum)]
        fail_on: Option<Threshold>,
    },
    /// Inspect a frame, track, container packet (including MP4 boxes), or signaling message.
    Inspect {
        #[command(flatten)]
        input: InputArgs,
        #[command(flatten)]
        request: inspect::Request,
        #[arg(long, value_enum, default_value_t)]
        format: output::Format,
    },
    /// Extract a media slice, optionally starting at the preceding random access point.
    Extract {
        #[command(flatten)]
        input: InputArgs,
        #[command(flatten)]
        request: extract::Request,
        #[arg(long, value_enum, default_value_t)]
        format: output::Format,
    },
    /// Pull a live stream, follow revisions or analyze its final snapshot.
    Capture(capture::Request),
}

#[derive(Args, Default)]
struct InputArgs {
    /// Local recording, manifest or bitstream. See "capabilities" for supported readers.
    #[arg(value_name = "FILE", conflicts_with = "demo")]
    file: Option<PathBuf>,
    /// Matching initialization file for a media-only CMAF/fMP4 segment.
    #[arg(
        long,
        value_name = "INIT_MP4",
        conflicts_with = "demo",
        requires = "file"
    )]
    init: Option<PathBuf>,
    /// Select a VVC Annex B output layer set and highest TemporalId (e.g. 0:3).
    #[arg(
        long,
        value_name = "OLS:HTID",
        requires = "file",
        conflicts_with_all = ["demo", "init"],
        value_parser = InputOptions::parse_vvc_operating_point
    )]
    vvc_operating_point: Option<VvcOperatingPoint>,
    /// Select an AV2 operating point in OBU, AV02 IVF or AV2 MP4. X=31 selects a global set. INDEX is zero-based.
    #[arg(long, value_name = "X:OPS:INDEX", requires = "file", conflicts_with_all = ["demo", "vvc_operating_point"],
        value_parser = InputOptions::parse_av2_operating_point)]
    av2_operating_point: Option<analyzer_inputs::Av2OperatingPoint>,
    /// Release pending pictures in a complete AV2 Annex B, AV02 IVF or AV2 MP4 recording. With --init this declares the supplied segment complete.
    #[arg(long, requires = "file", conflicts_with_all = ["demo", "vvc_operating_point"])]
    av2_complete_stream: bool,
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

impl InputArgs {
    fn options(&self) -> InputOptions {
        let mut options = InputOptions::default();
        if let Some(point) = self.av2_operating_point {
            options = options.with_av2_operating_point(point);
        }
        if self.av2_complete_stream {
            options = options.with_av2_complete_stream();
        }
        self.vvc_operating_point
            .map_or(options, |point| options.with_vvc_operating_point(point))
    }

    fn paths(&self) -> Vec<PathBuf> {
        self.file.iter().chain(&self.init).cloned().collect()
    }
    fn present(&self) -> bool {
        self.file.is_some() || self.demo
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum Threshold {
    Warning,
    Error,
}

#[with_context]
#[derive(Debug, Error)]
enum ProbeError {
    #[cfg(feature = "tui")]
    #[error("{0}")]
    Terminal(#[source] analyzer_tui::Error),
    #[error("{0}")]
    Usage(&'static str),
    #[error("{0}")]
    Unavailable(&'static str),
    #[error("diagnostics reached the configured --fail-on severity")]
    Gate,
    #[error("could not resolve --expand or --byte in this syntax")]
    Expand(#[from] ExpansionError),
    #[cfg(feature = "deep-analysis")]
    #[error("frame #{} could not be decoded at {} · {}", .0.frame_id().0, .0.stage(), .0.summary())]
    Frame(#[from] analyzer_playback::FrameError),
    #[cfg(feature = "deep-analysis")]
    #[error("could not inspect coding blocks for record #{} at {}", .0.frame_id().0, .0.stage())]
    Blocks(#[from] analyzer_playback::BlockError),
    #[cfg(feature = "deep-analysis")]
    #[error("could not verify prediction inputs")]
    Prediction(#[from] analyzer_playback::PredictionError),
    #[cfg(feature = "deep-analysis")]
    #[error("could not build the requested pixel dependency graph")]
    Graph(#[from] analyzer_playback::dependencies::DependencyError),
    #[cfg(feature = "deep-analysis")]
    #[error("could not decode the selected audio record")]
    Audio(#[from] analyzer_playback::DecodeError),
    #[cfg(feature = "deep-analysis")]
    #[error("could not decode the requested audio interval")]
    AudioContext(#[from] analyzer_runtime::context::AudioContextError),
    #[cfg(feature = "deep-analysis")]
    #[error("could not encode the PNG")]
    Png(#[from] image::ImageError),
    #[error("invalid analysis plan at line {}, column {}",.0.line(),.0.column())]
    PlanJson(#[source] serde_json::Error),
    #[error("invalid options in analysis request {number} ({kind:?})")]
    PlanOptions {
        number: usize,
        kind: clap::error::ErrorKind,
        #[source]
        source: clap::Error,
    },
    #[context]
    #[error("could not read analysis requests")]
    PlanRead,
    #[error("analysis is incomplete")]
    Incomplete,
    #[error("could not serialize the report")]
    Json(#[from] serde_json::Error),
    #[error("{0}")]
    Analyze(#[from] AnalyzerError),
    #[error("{0}")]
    Tap(#[from] analyzer_core::tap_archive::TapArchiveError),
    #[error("{}", .0.public_message())]
    Capture(#[from] LiveCaptureError),
    #[context]
    #[error("could not monitor the live capture")]
    CaptureMonitor,
    #[error("capture interrupted")]
    Interrupted,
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
    fn exit_code(&self) -> ExitCode {
        ExitCode::from(self.status())
    }

    fn status(&self) -> u8 {
        match self {
            #[cfg(feature = "tui")]
            Self::Terminal(analyzer_tui::Error::Interrupted) => 130,
            Self::PlanJson(_)
            | Self::PlanOptions { .. }
            | Self::Usage(_)
            | Self::Expand(_)
            | Self::DurationOverflow
            | Self::Capture(
                LiveCaptureError::CertificatePinsUnsupported
                | LiveCaptureError::LiveDeliveryUnsupported { .. }
                | LiveCaptureError::HeaderTooLarge { .. }
                | LiveCaptureError::IceServersUnsupported
                | LiveCaptureError::InvalidCertificatePin { .. }
                | LiveCaptureError::InvalidIceServer(_),
            )
            | Self::Analyze(
                AnalyzerError::InvalidRange(_)
                | AnalyzerError::FilterSyntax { .. }
                | AnalyzerError::AmbiguousTracks { .. }
                | AnalyzerError::InvalidTrackSelection,
            ) => 2,
            Self::Gate => 3,
            Self::Unavailable(_) => 4,
            #[cfg(feature = "deep-analysis")]
            Self::Frame(_)
            | Self::Blocks(_)
            | Self::Prediction(_)
            | Self::Graph(_)
            | Self::Audio(_)
            | Self::AudioContext(_) => 4,
            Self::Incomplete => 5,
            Self::Interrupted => 130,
            _ => 1,
        }
    }

    fn public_message(&self) -> String {
        match self {
            Self::Analyze(error) => error.public_message(),
            #[cfg(feature = "deep-analysis")]
            Self::Audio(error) => {
                let report = DiagnosticReport::capture(error)
                    .with_fallback(error.diagnostic_or("probe.audio"));
                format!("{self} ({report})")
            }
            #[cfg(feature = "deep-analysis")]
            Self::AudioContext(error) => {
                let report = DiagnosticReport::capture(error)
                    .with_fallback(error.diagnostic_or("probe.audio_context"));
                format!("{self} ({report})")
            }
            #[cfg(feature = "deep-analysis")]
            Self::Frame(error) => {
                let report = DiagnosticReport::capture(error)
                    .with_fallback(error.diagnostic_or("probe.video"));
                format!("{self} ({report})")
            }
            #[cfg(feature = "deep-analysis")]
            Self::Blocks(error) => {
                let report = DiagnosticReport::capture(error)
                    .with_fallback(error.diagnostic_or("probe.blocks"));
                format!("{self} ({report})")
            }
            Self::Expand(error) => {
                let report = DiagnosticReport::capture(error)
                    .with_fallback(error.diagnostic_or("analyzer.inspect.expand_failed"));
                format!("{self} ({report})")
            }
            Self::Logger(_) => {
                let report =
                    DiagnosticReport::capture(self).with_fallback(reason!("logger.subscriber"));
                format!("{self} ({report})")
            }
            Self::CaptureMonitor(_) => {
                let report =
                    DiagnosticReport::capture(self).with_fallback(reason!("probe.capture_monitor"));
                format!("{self} ({report})")
            }
            Self::PlanRead(_) => {
                let report =
                    DiagnosticReport::capture(self).with_fallback(reason!("probe.read_plan"));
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
    // The interactive host owns the entire terminal, including stderr when it
    // shares the tty. Print failures only after restoring the previous screen.
    #[cfg(feature = "tui")]
    let interactive = matches!(cli.command, Command::Tui(_));
    #[cfg(not(feature = "tui"))]
    let interactive = false;
    let logger = if interactive { Ok(()) } else { setup_logger() };
    if let Err(error) = logger.and_then(|()| run(cli, io::stdout())) {
        let _ = writeln!(io::stderr().lock(), "error: {}", error.public_message());
        return error.exit_code();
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
        return analyzer_live::Recordings::with_options(&input.options())
            .pair(
                init,
                path,
                &mut analyzer_core::PairSelection::Explicit(path),
            )?
            .map(|(_, session)| session)
            .ok_or_else(analyzer_core::PairSelection::invalid);
    }
    analyzer_live::Recordings::with_options(&input.options()).open(path, &mut ())
}

fn run(cli: Cli, mut writer: impl Write) -> Result<(), ProbeError> {
    let report = |writer: &mut _, format, report: output::Report| {
        report.write(writer, format, cli.require_complete)
    };
    match cli.command {
        #[cfg(feature = "tui")]
        Command::Tui(request) => request.run(cli.require_complete)?,
        Command::Tap(request) => report(&mut writer, request.format, request.run()?)?,
        Command::Info {
            input,
            track,
            verbose,
            format,
        } => {
            let session = load_session(&input)?;
            report(
                &mut writer,
                format,
                catalog::info(&session, track, verbose)?,
            )?;
        }
        Command::Capabilities {
            input,
            codec,
            track,
            record,
            format,
        } => {
            let session = input.present().then(|| load_session(&input)).transpose()?;
            report(
                &mut writer,
                format,
                catalog::capabilities(session.as_ref(), codec.as_deref(), track, record, format)?,
            )?;
        }
        Command::Run {
            input,
            plan,
            stdio,
            format,
        } => {
            let format = format.unwrap_or(if stdio {
                output::Format::Ndjson
            } else {
                output::Format::Json
            });
            if stdio && format != output::Format::Ndjson {
                return Err(ProbeError::Usage("--stdio requires ndjson output"));
            }
            let batch = plan.as_deref().map(plan::Plan::open).transpose()?;
            let session = load_session(&input)?;
            if let Some(batch) = batch {
                batch.write(&session, &mut writer, format, cli.require_complete)?;
            } else {
                plan::serve(
                    &session,
                    io::stdin().lock(),
                    &mut writer,
                    cli.require_complete,
                )?;
            }
        }
        Command::Compare(compare) => {
            report(&mut writer, compare.format, compare.run()?)?;
        }
        Command::Audio {
            request,
            input,
            format,
        } => {
            request.validate()?;
            let session = load_session(&input)?;
            report(&mut writer, format, request.run(&session, &input)?)?;
        }
        Command::Video {
            request,
            input,
            format,
        } => {
            request.validate()?;
            let session = load_session(&input)?;
            report(
                &mut writer,
                format,
                request.run(&session, &input, cli.require_complete)?,
            )?;
        }
        Command::Query(query) => {
            let query_plan = query.prepare()?;
            let session = query
                .input
                .present()
                .then(|| load_session(&query.input))
                .transpose()?;
            report(
                &mut writer,
                query.format,
                query_plan.execute(session.as_ref())?,
            )?;
        }
        Command::Doctor {
            input,
            format,
            verbose,
            fail_on,
            request,
        } => {
            request.validate()?;
            let session = load_session(&input)?;
            let result = request.evaluate(&session)?;
            let output = result.render(format, verbose)?;
            writeln!(writer, "{output}")?;
            writer.flush()?;
            result.check_exit(fail_on, cli.require_complete)?;
        }
        Command::Inspect {
            input,
            request,
            format,
        } => {
            request.validate()?;
            let session = load_session(&input)?;
            if format == output::Format::Text && !cli.require_complete && request.classic() {
                let out = render_inspect_report(
                    &session,
                    request.anchor(&session)?,
                    request.focus(),
                    request.layer_index(),
                    &request.expand,
                    request.byte,
                )?;
                write!(writer, "{out}")?;
            } else {
                report(&mut writer, format, request.inspect(&session)?)?;
            }
        }
        Command::Extract {
            input,
            request,
            format,
        } => {
            request.validate()?;
            let session = load_session(&input)?;
            report(
                &mut writer,
                format,
                request.run(&session, &input, cli.require_complete)?,
            )?;
        }
        Command::Capture(request) => request.run(&mut writer, cli.require_complete)?,
    }
    writer.flush()?;
    Ok(())
}

fn render_doctor_report(
    session: &AnalysisSession,
    format: ReportFormat,
    verbose: bool,
) -> AnalyzerResult<String> {
    render_findings(
        &analyzer_core::export::DoctorReport::new(session),
        format,
        verbose,
    )
}

fn render_findings(
    report: &analyzer_core::export::DoctorReport<'_>,
    format: ReportFormat,
    verbose: bool,
) -> AnalyzerResult<String> {
    let session = report.source;
    match format {
        ReportFormat::Json => report.json(),
        ReportFormat::Markdown => Ok(report.markdown()),
        ReportFormat::Text => {
            let mut out = String::new();
            use std::fmt::Write;
            let _ = writeln!(
                out,
                "Session: {} | {}: {} | Size: {} B | Duration: {} ms | Frames: {} (Key: {})",
                session.name,
                if report.summary.live_source.is_some() {
                    "Source"
                } else {
                    "Format"
                },
                report.summary.source_label(),
                report.summary.total_bytes,
                report.summary.duration_ms,
                report.summary.frame_count,
                report.summary.keyframe_count,
            );
            let _ = writeln!(out, "Tracks:");
            for t in &session.tracks {
                let track_num = t.id.0;
                let indexed_samples = session.indexed_samples(t.id);
                let gop_range = session.track_gop_stats(t.id).and_then(|s| {
                    analyzer_core::format_duration_range_ms(s.min_interval_ms, s.max_interval_ms)
                });
                if let Some(info) = &t.container_info {
                    let mut details = info.describe_details(indexed_samples);
                    if let Some(range) = gop_range {
                        let _ = write!(details, ", GOP {range}");
                    }
                    let _ = writeln!(
                        out,
                        "  --track {track_num}  {} [{:?} / {}] ({details})",
                        t.label,
                        t.kind,
                        t.codec.short_name(),
                    );
                } else if let Some(range) = gop_range {
                    let _ = writeln!(
                        out,
                        "  --track {track_num}  {} [{:?} / {}] (GOP {range})",
                        t.label,
                        t.kind,
                        t.codec.short_name(),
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
            let groups = report.diagnostic_groups.as_ref();
            let total_events = report.diagnostics.len();
            let group_word = if groups.len() == 1 { "group" } else { "groups" };
            let _ = writeln!(
                out,
                "Diagnostics ({} errors, {} warnings, {} notes; {total_events} events across {} {group_word}):",
                report.summary.error_count,
                report.summary.warning_count,
                report.summary.info_count,
                groups.len(),
            );
            for group in groups {
                let scope = group
                    .track_id
                    .map(|id| format!("track #{}", id.0))
                    .or_else(|| group.stream_label.clone())
                    .unwrap_or_else(|| "global".to_owned());
                let worst = match (group.worst_frame_id, group.worst_packet_id) {
                    (Some(f), _) => format!("frame #{}", f.0),
                    (None, Some(p)) => format!("packet #{}", p.0),
                    (None, None) => "global".to_owned(),
                };
                let mut meta = vec![format!("{}×", group.count)];
                if let Some(range) = analyzer_core::format_duration_range_ms(
                    group.min_measured_ms,
                    group.max_measured_ms,
                ) {
                    meta.push(range);
                }
                if let Some(threshold) = group.threshold_ms {
                    meta.push(format!("threshold {threshold} ms"));
                }
                meta.push(format!("worst {worst}"));
                let _ = writeln!(
                    out,
                    "  [{}] {} ({}; {}): {}",
                    group.severity.label(),
                    group.code,
                    scope,
                    meta.join(", "),
                    group.title,
                );
            }
            if verbose && !report.diagnostics.is_empty() {
                let _ = writeln!(out, "Events ({total_events}):");
                for issue in &report.diagnostics {
                    let frame_str = match (issue.frame_id, issue.packet_id) {
                        (Some(f), _) => format!("frame #{}", f.0),
                        (None, Some(p)) => format!("packet #{}", p.0),
                        (None, None) => "global".to_owned(),
                    };
                    let _ = writeln!(
                        out,
                        "  [{}] {} ({}): {}",
                        issue.severity.label(),
                        issue.code,
                        frame_str,
                        issue.title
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
    focus: Option<inspect::Focus>,
    layer_idx: Option<usize>,
    expand: &[String],
    byte_offset: Option<usize>,
) -> Result<String, ProbeError> {
    use std::fmt::Write as _;

    if let EntityAnchor::TrackConfig(id) = selection
        && session.track(id).is_none()
    {
        return Err(AnalyzerError::InvalidRange(format!(
            "track index {} out of range ({} tracks)",
            id.0,
            session.tracks.len()
        ))
        .into());
    }
    let anchor = if let (EntityAnchor::Frame(frame_id), Some(inspect::Focus::SubUnit(su_idx))) =
        (selection, focus)
    {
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
        ))
        .into());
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
                view.profile.badge,
                view.raw_bytes.len()
            ))
            .into());
        }
        view.expand(session, Expansion::Byte(offset))?;
    }
    for path in expand {
        // Expansion succeeds only once every named entry and trailing field exists.
        view.expand(session, Expansion::Path(path))?;
    }

    inspect::protect_text(&mut view);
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
        ByteBacking::Decoded { .. } => "decoded data, local offsets".to_owned(),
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
    if let Some(groups) = inspect::visual_groups(session, anchor, focus) {
        let _ = writeln!(out, "MP4 visual groups {groups}");
    }
    append_presentation(&mut out, session, anchor, focus);
    out.push_str(&format_view_text(&view));
    Ok(out)
}

fn append_presentation(
    out: &mut String,
    session: &AnalysisSession,
    anchor: EntityAnchor,
    focus: Option<inspect::Focus>,
) {
    use analyzer_core::{
        AnalysisEntity,
        presentation::{ActionKind, DecodeAction, DisplayEvent, DisplayRelease, PictureOutput},
    };

    let graph = session.presentation();
    let describe_event = |out: &mut String, display: &DisplayEvent| {
        let trigger = graph
            .action(display.trigger)
            .expect("indexed display trigger");
        let anchor = match display.release {
            DisplayRelease::Instruction => "trigger",
            DisplayRelease::EndOfBitstream => "end of bitstream · anchor",
        };
        out.push_str(&format!(
            "Display #{} · {anchor} record #{} · ",
            display.id.0, trigger.record.0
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
    };
    let describe_picture = |out: &mut String, id, listing: Option<FrameId>| {
        let picture = graph.picture(id).expect("indexed picture");
        let producer = graph.action(picture.producer).expect("indexed producer");
        if let Some(event) = graph.reconstruction_display(id) {
            // A record lists its trigger's events once, in output order.
            if listing != graph.action(event.trigger).map(|a| a.record) {
                describe_event(out, event);
            }
            return;
        }
        use analyzer_inputs::{
            Mp4VideoEdit::{Excluded, Unsupported},
            Mp4VideoProjection::{Default, EditList},
        };
        let status = match (
            picture.output,
            session.mp4_video_projection(producer.record),
        ) {
            (_, Some(EditList(Excluded))) => "Movie edit excludes picture",
            (_, Some(EditList(Unsupported(_)))) => "Unsupported movie edit for picture",
            (_, Some(Default(Excluded))) => "Composition timeline excludes picture",
            (_, Some(Default(Unsupported(_)))) => "Unsupported composition timeline for picture",
            (PictureOutput::Hidden, _) => "Hidden picture",
            (PictureOutput::Implicit, _) => "Implicit output pending for picture",
            _ => "Display unconfirmed for picture",
        };
        out.push_str(&format!(
            "{status} #{} from record #{}\n",
            id.0, producer.record.0
        ));
    };
    match focus {
        Some(inspect::Focus::Presentation(AnalysisEntity::Picture(id))) => {
            return describe_picture(out, id, None);
        }
        Some(inspect::Focus::Presentation(AnalysisEntity::Display(id))) => {
            return describe_event(out, graph.display(id).expect("indexed display"));
        }
        _ => {}
    }
    let mut describe = |action: &DecodeAction| {
        for event in graph.displays_for_action(action.id) {
            describe_event(out, event);
        }
        // A reconstruction can release earlier pictures while still awaiting
        // its own display. Only a primary display accounts for the action itself.
        if action.display.is_some() {
            return;
        }
        if let ActionKind::Reconstruct(id) = action.kind {
            let listing = match anchor {
                EntityAnchor::Frame(record) => Some(record),
                _ => None,
            };
            describe_picture(out, id, listing);
        } else if let ActionKind::ShowExisting { slot } = action.kind {
            out.push_str(&format!(
                "Display request for slot {slot} in record #{} · reference unconfirmed\n",
                action.record.0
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

/// Render an expansion failure, keeping its typed source chain in the safe report.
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
        let Some(scope) = view.table_scope(range.id) else {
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
            use analyzer_inputs::{Mp4VideoEdit, Mp4VideoProjection};
            let projection = session.mp4_video_projection(frame_id);
            let packet_pts = session
                .frame_time(frame_id)
                .map(|t| t.elapsed_ticks)
                .filter(|&pts| projection.is_none() && pts != i128::from(rec.pts_ns));
            let label = if projection.is_some() || packet_pts.is_some() {
                "Decoder transport"
            } else {
                "Timeline"
            };
            let _ = writeln!(
                out,
                "{label} · DTS {} ns · PTS {} ns",
                rec.dts_ns, rec.pts_ns
            );
            if let Some(pts) = packet_pts {
                let _ = writeln!(out, "Movie timeline · packet PTS {pts} ns");
            }
            if let Some(projection) = projection {
                let origin = match projection {
                    Mp4VideoProjection::EditList(_) => "Movie edit",
                    Mp4VideoProjection::Default(_) => "Composition timeline",
                };
                match projection.sample() {
                    Mp4VideoEdit::Visible {
                        start_ns,
                        end_ns,
                        trimmed,
                    } => {
                        let status = if trimmed { "trimmed" } else { "visible" };
                        let _ = write!(out, "{origin} · {status} · PTS {start_ns} ns");
                        if let Some(end) = end_ns {
                            let _ = write!(out, " · end {end} ns (exclusive)");
                        }
                        out.push('\n');
                    }
                    Mp4VideoEdit::Excluded => {
                        let _ = writeln!(out, "{origin} · excluded from presentation");
                    }
                    Mp4VideoEdit::Unsupported(reason) => {
                        let _ = writeln!(out, "{origin} · unsupported · {reason}");
                    }
                }
            }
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
    use analyzer_core::{PacketId, TrackId};

    #[test]
    fn transport_query_preserves_a_queue_decision_without_a_delivered_record() {
        use analyzer_core::{
            ByteSource, InspectTarget, LiveQueueDecision, QueueEffect, QueueFrameAction,
            QueueTrigger, RecoveryCause, SessionOrigin, TransportEvent, TransportId,
        };
        use analyzer_inputs::{
            SessionBuilder,
            formats::RTSP,
            ingest::{IngestDraft, LocalDelivery},
        };

        let mut draft = IngestDraft::default();
        let id = TransportId(0);
        draft.transport.push(TransportEvent {
            id,
            index: 0,
            timestamp_us: 27,
            direction: "Local".into(),
            protocol: "Delivery".into(),
            summary: String::new(),
            byte_range: 0..0,
            inspect_target: InspectTarget::RawBytes,
            wire: None,
        });
        let decision = LiveQueueDecision {
            trigger: QueueTrigger::Offer { frame_seq: 22 },
            effect: QueueEffect::Frame {
                frame: 11,
                action: QueueFrameAction::Trimmed {
                    cause: RecoveryCause::ByteLimit,
                },
            },
        };
        draft
            .container_configs
            .record_local_delivery(id, LocalDelivery::Queue(decision))
            .unwrap();
        let same = LiveQueueDecision {
            trigger: QueueTrigger::Offer { frame_seq: 11 },
            effect: QueueEffect::Frame {
                frame: 11,
                action: QueueFrameAction::KeyframeResumed,
            },
        };
        let id = TransportId(1);
        draft.transport.push(TransportEvent {
            id,
            index: 1,
            ..draft.transport[0].clone()
        });
        draft
            .container_configs
            .record_local_delivery(id, LocalDelivery::Queue(same))
            .unwrap();
        let source = ByteSource::from_bytes("live", Default::default());
        let session = SessionBuilder::new(RTSP, SessionOrigin::LiveTransport)
            .finish(source, draft)
            .unwrap();
        let cli = Cli::try_parse_from(["yams-probe", "query", "transport"]).unwrap();
        let Command::Query(q) = cli.command else {
            unreachable!()
        };
        let report = q
            .prepare_indexed()
            .unwrap()
            .execute(Some(&session))
            .unwrap();
        let row = &report.data["rows"][0];
        assert_eq!(
            row["live_queue"],
            serde_json::json!({
                "trigger": {"kind":"offer", "frame_seq":22},
                "effect": {"kind":"frame", "frame":11, "action":{"kind":"trimmed", "cause":"byte_limit"}},
            })
        );
        assert!(row.get("delivery").is_none());
        assert!(row.get("records").is_none());
        let lookup = |seq: &str, cursor: &str| {
            let cli = Cli::try_parse_from([
                "yams-probe",
                "query",
                "transport",
                "--queue-frame-seq",
                seq,
                "--limit",
                "1",
                "--cursor",
                cursor,
            ])
            .unwrap();
            let Command::Query(query) = cli.command else {
                unreachable!()
            };
            query
                .prepare_indexed()
                .unwrap()
                .execute(Some(&session))
                .unwrap()
        };
        let subject = lookup("11", "0");
        assert_eq!(subject.selection["queue_frame_seq"], 11);
        assert_eq!(subject.data["rows"][0]["queue_role"], "subject");
        assert_eq!(subject.data["next_cursor"], 1);
        let both = lookup("11", "1");
        assert_eq!(both.data["rows"][0]["transport"], 1);
        assert_eq!(both.data["rows"][0]["queue_role"], "trigger_and_subject");
        assert!(both.data["next_cursor"].is_null());
        let trigger = lookup("22", "0");
        assert_eq!(trigger.data["rows"][0]["queue_role"], "trigger");
        assert!(trigger.data["next_cursor"].is_null());
        assert_eq!(lookup("33", "0").data["rows"], serde_json::json!([]));
    }

    #[test]
    fn av2_display_query_filters_composition_time_but_keeps_trigger_identity() {
        use analyzer_inputs::{
            ByteSource, ClockDomain, Clocks, FormatProfile, FrameTime, InputFormat, SessionBuilder,
            SessionOrigin, formats::AV2_OBU, ingest::ingest_source,
        };
        // Give the real SVT coded pictures the composition times from the
        // reordered MP4 test, keeping the raw stream's distinct record IDs.
        static PROFILE: FormatProfile = FormatProfile {
            clocks: Clocks::Presentation,
            ..*AV2_OBU.profile
        };
        const TIMED: InputFormat = InputFormat::new("TimedAv2", &PROFILE);
        let ivf = include_bytes!("../../inputs/tests/svt-av2.ivf");
        let source =
            ByteSource::from_bytes("sample.av2", [&ivf[44..286], &ivf[298..]].concat().into());
        let mut draft = ingest_source(&source, AV2_OBU).unwrap();
        for (record, ticks) in [(2, 0), (4, 80), (6, 40)] {
            draft.frame_times.insert(
                FrameId(record),
                FrameTime {
                    domain: ClockDomain::MediaPts { timescale: 1000 },
                    ticks,
                    elapsed_ticks: ticks.into(),
                    numerator: 1,
                    denominator: 1000,
                },
            );
        }
        let session = SessionBuilder::new(TIMED, SessionOrigin::Recording)
            .finish(source, draft)
            .unwrap();
        let rows = |record: &str, from: &str, to: &str| {
            let cli = Cli::try_parse_from([
                "yams-probe",
                "query",
                "displays",
                "--track",
                "0",
                "--record",
                record,
                "--from",
                from,
                "--to",
                to,
            ])
            .unwrap();
            let Command::Query(q) = cli.command else {
                unreachable!()
            };
            q.prepare_indexed()
                .unwrap()
                .execute(Some(&session))
                .unwrap()
                .data["rows"]
                .clone()
        };
        for (from, to, picture, pts) in [("40ms", "41ms", 2, 40_000), ("80ms", "81ms", 1, 80_000)] {
            let matched = rows("6", from, to);
            assert_eq!(matched.as_array().unwrap().len(), 1, "{matched}");
            assert_eq!(matched[0]["picture"], picture);
            assert_eq!(matched[0]["pts_us"], pts);
            assert_eq!(matched[0]["record"], 6);
            let selected = video::Target::resolve(
                &session,
                None,
                None,
                None,
                Some(0),
                Some(selection::Time(pts)),
                selection::Clock::Pts,
            )
            .unwrap();
            assert_eq!(selected.record, FrameId(6));
            assert_eq!(selected.picture.unwrap().0, picture);
            let event = selected.display.unwrap();
            assert_eq!(
                session.display_time(event).unwrap().checked_micros(),
                Some(pts)
            );
            assert_eq!(
                session.display_clock_record(event),
                Some(FrameId(if picture == 2 { 6 } else { 4 }))
            );
        }
        assert!(rows("4", "80ms", "81ms").as_array().unwrap().is_empty());
    }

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
                request:
                    extract::Request {
                        video_track,
                        audio_track,
                        ..
                    },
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
                Command::Capture(capture::Request {
                    connection: capture::CaptureArgs {
                        protocol: Some(analyzer_inputs::protocols::HTTP_FLV),
                        strip_transport,
                        ..
                    },
                    ..
                }) if strip_transport == strip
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
                request: inspect::Request {
                    packet: Some(0),
                    layer: None,
                    ..
                },
                ..
            }
        ));
        let bytes = b"\0\0\0\x14stypmsdh\0\0\0\x01iso6\0\0\0\x0cmdatdata";
        let session =
            analyzer_inputs::Inputs::from_bytes("part.m4s", bytes.to_vec().into(), None).unwrap();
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
            render_inspect_report(
                &session,
                EntityAnchor::Frame(FrameId(id)),
                None,
                None,
                &[],
                None,
            )
            .unwrap()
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
        let Command::Doctor {
            input,
            format,
            verbose,
            ..
        } = cli.command
        else {
            panic!("expected Doctor command");
        };
        assert_eq!(format, ReportFormat::Json);
        let session = load_session(&input).unwrap();
        let json = render_doctor_report(&session, format, verbose).unwrap();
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
            Some(inspect::Focus::SubUnit(1)),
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
            Command::Capture(capture::Request { duration, .. }) if duration==std::time::Duration::from_secs(3)
        ));
    }

    #[test]
    fn inspect_supports_repeatable_expand_and_byte_on_large_ctts_mp4() {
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
        let Command::Inspect {
            request: inspect::Request { expand, byte, .. },
            ..
        } = cli.command
        else {
            panic!("expected Inspect command");
        };
        assert_eq!(
            expand,
            vec!["ctts.entries[16242]", "ctts.entries[16192..16243]"]
        );
        assert_eq!(byte, Some(123));

        let (mp4, last_offset_byte) = demo::build_three_track_large_ctts_mp4(16_243);
        let session = analyzer_inputs::Inputs::from_bytes("large_ctts.mp4", mp4, None).unwrap();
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
                "ctts.entries[0..4294967295]",
                "exceed the table length 16243",
                "mp4.query.out_of_range",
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
            let msg = err.public_message();
            let ProbeError::Expand(source) = &err else {
                panic!("unexpected type: {msg}");
            };
            assert!(source.to_string().contains(expected_msg));
            assert!(msg.contains("--expand"), "{bad}: {msg}");
            assert!(!msg.contains("nonexistent"), "{bad}: {msg}");
            assert!(msg.contains(expected_code), "{bad}: {msg}");
            assert!(!msg.contains("unclassified"), "{bad}: {msg}");
        }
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
        // Minimal audio-only MP4 with unsupported ec-3 sample entry.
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
        hdlr.extend_from_slice(b"E-AC-3\0");
        let mut eac3_body = vec![0u8; 28];
        eac3_body[6..8].copy_from_slice(&1u16.to_be_bytes());
        eac3_body[16..18].copy_from_slice(&6u16.to_be_bytes()); // placeholder channels
        eac3_body[18..20].copy_from_slice(&16u16.to_be_bytes());
        eac3_body[24..28].copy_from_slice(&(48_000u32 << 16).to_be_bytes());
        eac3_body.extend_from_slice(&mp4_box(b"dec3", &[0x0c, 0x00, 0x20, 0x0f, 0x00]));
        let mut stsd = 1u32.to_be_bytes().to_vec();
        stsd.extend_from_slice(&mp4_box(b"ec-3", &eac3_body));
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
            analyzer_inputs::Inputs::from_bytes("eac3.mp4", [ftyp, moov].concat().into(), None)
                .unwrap();

        let cli =
            Cli::try_parse_from(["yams-probe", "inspect", "eac3.mp4", "--track", "0"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Inspect {
                request: inspect::Request { track: Some(0), .. },
                ..
            }
        ));
        assert!(
            Cli::try_parse_from([
                "yams-probe",
                "inspect",
                "eac3.mp4",
                "--track",
                "0",
                "--frame",
                "0"
            ])
            .is_err()
        );

        let text = render_doctor_report(&session, ReportFormat::Text, false).unwrap();
        assert!(
            text.contains("--track 0  E-AC-3 · Track 3 · moov #1")
                && text.contains("handler=soun")
                && text.contains("entry=ec-3"),
            "{text}"
        );
        let md = render_doctor_report(&session, ReportFormat::Markdown, false).unwrap();
        assert!(
            md.contains("`--track 0` E-AC-3 · Track 3 · moov #1") && md.contains("entry=ec-3"),
            "{md}"
        );
        let json = render_doctor_report(&session, ReportFormat::Json, false).unwrap();
        assert!(
            json.contains("\"source_track_id\": 3")
                && json.contains("\"sample_entry_fourcc\": \"ec-3\""),
            "{json}"
        );

        let inspected = render_inspect_report(
            &session,
            EntityAnchor::TrackConfig(TrackId(0)),
            None,
            None,
            &[],
            None,
        )
        .unwrap();
        assert!(inspected.contains("ec-3"), "{inspected}");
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

        let clean_json = render_doctor_report(&make_session(0), ReportFormat::Json, false).unwrap();
        assert!(!clean_json.contains("PTS_DISCONTINUITY"), "{clean_json}");

        let gapped_json =
            render_doctor_report(&make_session(400), ReportFormat::Json, false).unwrap();
        assert!(gapped_json.contains("PTS_DISCONTINUITY"), "{gapped_json}");
        assert!(gapped_json.contains("330ms to 730ms"), "{gapped_json}");
    }

    #[test]
    fn doctor_reports_neutral_gop_stats_for_healthy_long_gop_and_groups_mixed_issues() {
        use analyzer_inputs::{
            ByteSource, FrameKind, MediaFrame, MediaTrack, SessionBuilder, SessionOrigin, TrackId,
            TrackKind, ingest::IngestDraft,
        };

        let make_track = || MediaTrack {
            id: TrackId(0),
            kind: TrackKind::Video,
            codec: analyzer_inputs::codecs::AVC,
            label: "Video".to_owned(),
            timescale: 1000,
            decoder_config: None,
            width: Some(1920),
            height: Some(1080),
            sample_rate: None,
            channels: None,
            source_track_id: None,
            init_packet: None,
            container_info: None,
        };
        let mk = |id: usize, ts: i64, kind: FrameKind, corrupted: bool| MediaFrame {
            id: FrameId(id as u32),
            track_id: TrackId(0),
            index: id,
            kind,
            codec: analyzer_inputs::codecs::AVC,
            dts_ms: ts,
            pts_ms: ts,
            cts_ms: 0,
            duration_ms: Some(250),
            byte_range: 0..0,
            payload_range: 0..0,
            gop_index: 0,
            sub_units: Vec::new(),
            packet_ids: Vec::new(),
            is_corrupted: corrupted,
            is_error_propagated: false,
            summary: format!("frame {id}"),
        };

        // Healthy long GOP (4033 ms and 8333 ms intervals) -> zero diagnostics, neutral GOP range.
        let mut healthy_draft = IngestDraft {
            tracks: vec![make_track()],
            ..Default::default()
        };
        let mut ts = 0i64;
        for interval in [0i64, 4_033, 8_333] {
            if interval > 0 {
                let target = ts + interval;
                let mut cur = ts + 250;
                while cur < target {
                    let id = healthy_draft.frames.len();
                    healthy_draft
                        .frames
                        .push(mk(id, cur, FrameKind::VideoDelta, false));
                    cur += 250;
                }
                ts = target;
            }
            let id = healthy_draft.frames.len();
            healthy_draft
                .frames
                .push(mk(id, ts, FrameKind::VideoKey, false));
        }
        let healthy = SessionBuilder::new(analyzer_inputs::formats::FLV, SessionOrigin::Recording)
            .finish(
                ByteSource::from_bytes("healthy.flv", vec![].into()),
                healthy_draft,
            )
            .unwrap();
        let json: serde_json::Value = serde_json::from_str(
            &render_doctor_report(&healthy, ReportFormat::Json, false).unwrap(),
        )
        .unwrap();
        assert_eq!(json["diagnostic_counts"]["total_events"], 0);
        assert_eq!(json["diagnostic_counts"]["group_count"], 0);
        assert!(json["diagnostics"].as_array().unwrap().is_empty());
        assert!(json["diagnostic_groups"].as_array().unwrap().is_empty());

        let text = render_doctor_report(&healthy, ReportFormat::Text, false).unwrap();
        assert!(text.contains("GOP 4033–8333 ms"), "{text}");
        let md = render_doctor_report(&healthy, ReportFormat::Markdown, false).unwrap();
        assert!(md.contains("GOP 4033–8333 ms"), "{md}");

        // Mixed stream: 12 repeated PTS_DISCONTINUITY warnings before a late CORRUPTED_FRAME error.
        let mut mixed_draft = IngestDraft {
            tracks: vec![make_track()],
            ..Default::default()
        };
        mixed_draft
            .frames
            .push(mk(0, 0, FrameKind::VideoKey, false));
        let mut m_ts = 0i64;
        for i in 1..=12usize {
            m_ts += 250 + 500;
            mixed_draft
                .frames
                .push(mk(i, m_ts, FrameKind::VideoDelta, false));
        }
        let late_id = mixed_draft.frames.len();
        mixed_draft
            .frames
            .push(mk(late_id, m_ts + 250, FrameKind::VideoDelta, true));
        let mixed = SessionBuilder::new(analyzer_inputs::formats::FLV, SessionOrigin::Recording)
            .finish(
                ByteSource::from_bytes("mixed.flv", vec![].into()),
                mixed_draft,
            )
            .unwrap();
        let mixed_json: serde_json::Value =
            serde_json::from_str(&render_doctor_report(&mixed, ReportFormat::Json, false).unwrap())
                .unwrap();
        assert_eq!(mixed_json["diagnostic_counts"]["total_events"], 13);
        assert_eq!(mixed_json["diagnostic_counts"]["group_count"], 2);
        assert_eq!(
            mixed_json["diagnostic_groups"][0]["code"],
            "CORRUPTED_FRAME"
        );
        assert_eq!(
            mixed_json["diagnostic_groups"][1]["code"],
            "PTS_DISCONTINUITY"
        );

        let compact = render_doctor_report(&mixed, ReportFormat::Text, false).unwrap();
        assert!(compact.contains("13 events across 2 groups"), "{compact}");
        let err_pos = compact.find("CORRUPTED_FRAME").unwrap();
        let warn_pos = compact.find("PTS_DISCONTINUITY").unwrap();
        assert!(err_pos < warn_pos, "{compact}");
        assert!(!compact.contains("Events (13):"), "{compact}");

        let verbose = render_doctor_report(&mixed, ReportFormat::Text, true).unwrap();
        assert!(verbose.contains("Events (13):"), "{verbose}");
    }
}
