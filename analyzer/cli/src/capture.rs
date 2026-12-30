//! Capture has exactly one owner, including during interruption and output
//! failures. Follow events describe snapshots. Only the final immutable
//! snapshot is used for potentially expensive plans.
use std::{
    io::{self, Write},
    num::NonZeroUsize,
    path::PathBuf,
    time::{Duration, Instant},
};

use analyzer_core::{AnalysisSession, SnapshotRef};
use analyzer_live::{
    CaptureDelivery, CaptureFailure, CaptureLimits, CaptureOptions, LiveCaptureError,
    LiveCaptureHandle, LiveProtocol,
};
use clap::{Args, ValueEnum};
use serde_json::{Value, json};
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::{ProbeError, ReportFormat, doctor, plan::Plan, render_doctor_report, selection::Time};

#[derive(Args, Default)]
pub(super) struct CaptureArgs {
    /// Required for HTTP(S). Other protocols can be derived from the scheme.
    #[arg(long, value_parser = parse_protocol)]
    pub protocol: Option<LiveProtocol>,
    /// Preserve the ordered prefix (default), or recover after loss with live delivery (RTSP/WHEP).
    #[arg(long, value_name = "ordered|live", value_parser = parse_delivery)]
    delivery: Option<CaptureDelivery>,
    /// Pin a MoQ leaf certificate (64 hex digits). Repeat for rotation. Defaults to system roots.
    #[arg(long = "cert-sha256", value_name = "HEX")]
    cert_sha256: Vec<String>,
    /// ICE STUN/TURN server URI for WHEP capture (repeatable).
    #[arg(long = "ice-server", value_name = "URI")]
    ice_servers: Vec<String>,
    /// Omit connection records while keeping media and manifest records.
    #[arg(long)]
    pub strip_transport: bool,
    /// Stop at this capture budget in bytes (default 64 MiB).
    #[arg(long)]
    max_bytes: Option<NonZeroUsize>,
    /// Stop at this capture record budget (default 200000).
    #[arg(long)]
    max_records: Option<NonZeroUsize>,
}

impl CaptureArgs {
    #[cfg(feature = "tui")]
    pub(super) fn specified(&self) -> bool {
        self.protocol.is_some()
            || self.delivery.is_some()
            || self.strip_transport
            || !self.cert_sha256.is_empty()
            || !self.ice_servers.is_empty()
            || self.max_bytes.is_some()
            || self.max_records.is_some()
    }

    pub(super) fn options(self) -> CaptureOptions {
        let mut limits = CaptureLimits::default();
        if let Some(n) = self.max_bytes {
            limits.max_bytes = n.get();
        }
        if let Some(n) = self.max_records {
            limits.max_records = n.get();
        }
        CaptureOptions {
            protocol: self.protocol,
            delivery: self.delivery.unwrap_or_default(),
            strip_transport: self.strip_transport,
            moq_cert_sha256: self.cert_sha256,
            ice_servers: self.ice_servers,
            limits,
        }
    }
}

#[derive(Args)]
pub struct Request {
    #[arg(value_name = "URL")]
    url: String,
    #[command(flatten)]
    pub(super) connection: CaptureArgs,
    /// Stop after this interval (5s, 250ms or a whole number of seconds).
    #[arg(long, value_parser = parse_duration, default_value = "5s")]
    pub duration: Duration,
    /// Flush NDJSON revision summaries during capture.
    #[arg(long)]
    follow: bool,
    /// Run a validated read-only analysis plan on the final snapshot.
    #[arg(long)]
    plan: Option<PathBuf>,
    #[arg(long, value_enum)]
    format: Option<Format>,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum Format {
    Text,
    Json,
    Markdown,
    Ndjson,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stop {
    Eof,
    Duration,
    Interrupted,
    Limit,
    Failed,
}

impl Stop {
    fn label(self) -> &'static str {
        match self {
            Self::Eof => "eof",
            Self::Duration => "duration",
            Self::Interrupted => "interrupted",
            Self::Limit => "limit",
            Self::Failed => "failed",
        }
    }
}

fn parse_delivery(value: &str) -> Result<CaptureDelivery, &'static str> {
    match value {
        "ordered" => Ok(CaptureDelivery::Ordered),
        "live" => Ok(CaptureDelivery::Live),
        _ => Err("expected ordered or live"),
    }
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

fn parse_duration(text: &str) -> Result<Duration, &'static str> {
    let invalid = "expected a positive capture duration";
    let duration = match text.parse::<u64>() {
        Ok(seconds) => Duration::from_secs(seconds),
        Err(_) => Duration::from_micros(text.parse::<Time>()?.0.try_into().map_err(|_| invalid)?),
    };
    (!duration.is_zero()).then_some(duration).ok_or(invalid)
}

fn monitor_error(error: &io::Error) -> yams_diagnostics::ContextFrame {
    frame!("probe.capture_monitor").with_reason(error.diagnostic())
}

impl Request {
    pub fn run(self, out: &mut impl Write, strict: bool) -> Result<(), ProbeError> {
        let format = self.format.unwrap_or(if self.follow {
            Format::Ndjson
        } else if self.plan.is_some() {
            Format::Json
        } else {
            Format::Text
        });
        if self.follow && format != Format::Ndjson {
            return Err(ProbeError::Usage("--follow requires NDJSON output"));
        }
        if self.plan.is_some() && matches!(format, Format::Text | Format::Markdown) {
            return Err(ProbeError::Usage("--plan requires JSON or NDJSON output"));
        }
        let plan = self.plan.as_deref().map(Plan::open).transpose()?;
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .ctx(ProbeError::CaptureMonitor, monitor_error)?;
        let deadline = Instant::now()
            .checked_add(self.duration)
            .ok_or(ProbeError::DurationOverflow)?;
        let handle = LiveCaptureHandle::start_with_options(self.url, self.connection.options())?;
        let mut monitor = Monitor {
            handle: &handle,
            out,
            last: None,
            format,
        };
        let result = runtime.block_on(monitor.observe(deadline, self.follow));
        // The live worker runs on the capture service's own runtime. Wait
        // outside the local executor, even if the consumer closed its pipe.
        let stopped = handle.stop_and_wait(Duration::from_secs(3));
        let reason = match result {
            Ok(reason) => reason,
            Err(first) => {
                if let Err(error) = stopped {
                    tracing::warn!(reason = %error.public_message(), "capture also failed while stopping");
                }
                return Err(first);
            }
        };
        let (reason, error) = match stopped {
            Ok(()) if reason == Stop::Interrupted => (reason, Some(ProbeError::Interrupted)),
            Ok(()) => (reason, None),
            Err(LiveCaptureError::Session(failure))
                if matches!(failure.as_ref(), CaptureFailure::Limit { .. }) =>
            {
                (Stop::Limit, strict.then_some(ProbeError::Incomplete))
            }
            Err(error @ LiveCaptureError::Session(_)) => (Stop::Failed, Some(error.into())),
            Err(error) => return Err(error.into()),
        };
        monitor.finish(reason, error, plan.as_ref(), strict)
    }
}

struct Monitor<'a, W> {
    handle: &'a LiveCaptureHandle,
    out: &'a mut W,
    last: Option<SnapshotRef>,
    format: Format,
}

impl<W: Write> Monitor<'_, W> {
    fn emit(&mut self, mut event: Value) -> Result<(), ProbeError> {
        event["schema"] = "yams.capture.v1".into();
        writeln!(self.out, "{event}")?;
        self.out.flush()?;
        Ok(())
    }

    fn snapshot(&mut self, s: &AnalysisSession) -> Result<(), ProbeError> {
        if self.last == Some(s.snapshot_ref()) {
            return Ok(());
        }
        let (mode, base) = match self.last {
            None => ("initial", None),
            Some(last) if last.source_id == s.source_id && s.extends_revision(last.revision) => {
                ("append", Some(last.revision))
            }
            Some(_) => ("replace", None),
        };
        self.emit(
            json!({"event":"snapshot","revision":s.revision,"base_revision":base,
            "mode":mode,"summary":s.summary,"usage":s.capture.map(|b| b.usage),
            "snapshot":s.snapshot_ref(),"boundary":s.capture}),
        )?;
        self.last = Some(s.snapshot_ref());
        Ok(())
    }

    async fn observe(&mut self, deadline: Instant, follow: bool) -> Result<Stop, ProbeError> {
        let interrupt = tokio::signal::ctrl_c();
        tokio::pin!(interrupt);
        let mut first = true;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let wait = if first {
                Duration::ZERO
            } else {
                remaining.min(Duration::from_millis(100))
            };
            tokio::select! {
                biased;
                signal = &mut interrupt => {
                    signal.ctx(ProbeError::CaptureMonitor, monitor_error)?;
                    return Ok(Stop::Interrupted);
                }
                _ = tokio::time::sleep(wait) => {}
            }
            if first && self.format == Format::Ndjson {
                self.emit(json!({"event":"start","source":self.handle.display_name(),
                    "protocol":self.handle.protocol.id,"usage":self.handle.usage()}))?;
            }
            first = false;
            if self.handle.status().is_terminal() {
                return Ok(Stop::Eof);
            }
            if Instant::now() >= deadline {
                return Ok(Stop::Duration);
            }
            if follow
                && let Some((_, session)) = self
                    .handle
                    .snapshot_if_changed(self.last.map_or(0, |last| last.revision))?
            {
                self.snapshot(&session)?;
            }
        }
    }

    fn finish(
        &mut self,
        reason: Stop,
        mut error: Option<ProbeError>,
        plan: Option<&Plan>,
        strict: bool,
    ) -> Result<(), ProbeError> {
        let session = self.handle.snapshot()?;
        let mut complete = matches!(reason, Stop::Eof | Stop::Duration);
        let mut data = if let Some(plan) = plan {
            let (report, failed) = plan.evaluate(&session, strict)?;
            complete &= report.status == "ok";
            error = error.or(failed);
            serde_json::to_value(report)?
        } else if matches!(self.format, Format::Json | Format::Ndjson) {
            doctor::Request::default().evaluate(&session)?.json()?
        } else {
            Value::Null
        };
        let status = if reason == Stop::Failed {
            "error"
        } else if complete {
            "ok"
        } else {
            "partial"
        };
        let mut end = json!({"revision":session.revision,"reason":reason.label(),"status":status,
            "exit_code":error.as_ref().map_or(0,ProbeError::status),"usage":session.capture.map(|b| b.usage),
            "snapshot":session.snapshot_ref(),"boundary":session.capture,
            "coverage":{"complete":complete}});
        if let Some(error) = &error {
            end["error"] = error.public_message().into();
        }
        match self.format {
            Format::Ndjson => {
                self.snapshot(&session)?;
                let mut report = json!({"event":"report","revision":session.revision});
                report["data"] = data;
                self.emit(report)?;
                end["event"] = "end".into();
                self.emit(end)?;
            }
            Format::Json => {
                data["capture"] = end;
                writeln!(self.out, "{}", serde_json::to_string_pretty(&data)?)?;
            }
            Format::Text | Format::Markdown => {
                let format = if self.format == Format::Text {
                    ReportFormat::Text
                } else {
                    ReportFormat::Markdown
                };
                writeln!(
                    self.out,
                    "{}",
                    render_doctor_report(&session, format, false)?
                )?;
                if !complete {
                    writeln!(
                        self.out,
                        "\nCapture incomplete ({}). Retained the captured prefix.",
                        reason.label()
                    )?;
                }
            }
        }
        self.out.flush()?;
        error.map_or(Ok(()), Err)
    }
}
