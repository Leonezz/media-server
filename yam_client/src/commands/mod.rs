pub mod matrix;
pub mod pipe;
pub mod pull;
pub mod push;
pub mod turn;

use std::io;

use tokio_util::sync::CancellationToken;
use yams_diagnostics::{Diagnostic, ResultExt, frame, log_failure};

use crate::{
    cli::OutputFormat,
    errors::{ClientError, ClientResult},
};

// The media stream owns stdout when it is a pipeline output. Keep reports
// intact under one lock and surface flush failures before the command exits.
fn emit_report(
    command: &'static str,
    media_stdout: bool,
    format: OutputFormat,
    report: &impl serde::Serialize,
    text: impl FnOnce(&mut dyn io::Write) -> io::Result<()>,
) -> ClientResult<()> {
    let json = match format {
        OutputFormat::Json => Some(
            serde_json::to_string_pretty(report).ctx(ClientError::ReportJson, |_| {
                frame!("client.encode_report", command)
            })?,
        ),
        OutputFormat::Text => None,
    };
    let render = |writer: &mut dyn io::Write| match json {
        Some(json) => writeln!(writer, "{json}"),
        None => text(writer),
    };
    if media_stdout {
        write_report(&mut io::stderr().lock(), command, "stderr", render)
    } else {
        write_report(&mut io::stdout().lock(), command, "stdout", render)
    }
}

fn write_track_selection(
    out: &mut dyn io::Write,
    source: &crate::pipeline::SourceReport,
) -> io::Result<()> {
    if let Some(selection) = source
        .detail
        .as_ref()
        .and_then(|d| d.get("track_selection"))
    {
        writeln!(out, "  MP4 track selection {selection}")?;
    }
    Ok(())
}

// Only the fixed media classes and numeric wire positions may reach the
// public matrix or text report. Never forward the nested object wholesale.
fn first_moq_late_object(moq: &serde_json::Value) -> Option<serde_json::Value> {
    let first = moq.get("first_late_object")?;
    let track = first.get("track")?.as_str()?;
    if !matches!(track, "audio" | "video" | "unknown") {
        return None;
    }
    let subgroup = match first.get("subgroup")? {
        serde_json::Value::Null => None,
        value => Some(value.as_u64()?),
    };
    Some(serde_json::json!({
        "track": track,
        "alias": first.get("alias")?.as_u64()?,
        "group": first.get("group")?.as_u64()?,
        "subgroup": subgroup,
        "object": first.get("object")?.as_u64()?,
        "newer_group": first.get("newer_group")?.as_u64()?,
    }))
}

fn write_moq_drops(out: &mut dyn io::Write, detail: Option<&serde_json::Value>) -> io::Result<()> {
    if let Some(moq) = detail.and_then(|d| d.get("moq"))
        && let Some(count) = moq.get("late_objects").and_then(serde_json::Value::as_u64)
        && let Some(first) = first_moq_late_object(moq)
    {
        writeln!(out, "  MoQ late_objects={count} first_late_object={first}")?;
    }
    Ok(())
}

// WHEP reports a session total, RTSP exposes a counter per track. Never
// forward a track object or an endpoint just to report a gap total.
fn confirmed_rtp_gaps(detail: &serde_json::Value) -> Option<u64> {
    if let Some(count) = detail.get("rtp_sequence_gaps") {
        return count.as_u64();
    }
    let tracks = detail.get("tracks")?.as_array()?;
    if tracks.is_empty() {
        return None;
    }
    tracks.iter().try_fold(0u64, |sum, track| {
        Some(sum.saturating_add(track.get("rtp_sequence_gaps")?.as_u64()?))
    })
}

// Rebuild only the bounded public fields. An invalid optional breakdown
// must not suppress the session total or weaken the matrix verdict.
fn webrtc_gap_evidence(detail: &serde_json::Value) -> Option<serde_json::Value> {
    let total = detail.get("rtp_sequence_gaps")?.as_u64()?;
    let gaps = detail.get("webrtc_rtp_gaps")?;
    let track = |kind: &str| {
        let track = gaps.get(kind)?;
        let events = track.get("events")?.as_u64()?;
        let last = track.get("last")?;
        let last = match (events, last.is_null()) {
            (0, true) => serde_json::Value::Null,
            (0, false) | (_, true) => return None,
            (_, false) => {
                let expected = u16::try_from(last.get("expected")?.as_u64()?).ok()?;
                let received = u16::try_from(last.get("received")?.as_u64()?).ok()?;
                if expected == received {
                    return None;
                }
                serde_json::json!({"expected": expected, "received": received})
            }
        };
        Some((events, serde_json::json!({"events": events, "last": last})))
    };
    let (a, audio) = track("audio")?;
    let (v, video) = track("video")?;
    (total > 0 && a.saturating_add(v) == total)
        .then(|| serde_json::json!({"audio": audio, "video": video}))
}

fn write_webrtc_gaps(
    out: &mut dyn io::Write,
    detail: Option<&serde_json::Value>,
) -> io::Result<()> {
    if let Some(gaps) = detail.and_then(webrtc_gap_evidence) {
        writeln!(out, "  WebRTC webrtc_rtp_gaps={gaps}")?;
    }
    Ok(())
}

fn write_protocol_detail(
    out: &mut dyn io::Write,
    detail: Option<&serde_json::Value>,
) -> io::Result<()> {
    if let Some(gaps) = detail.and_then(confirmed_rtp_gaps) {
        writeln!(out, "  RTP rtp_sequence_gaps={gaps}")?;
    }
    write_webrtc_gaps(out, detail)?;
    if let Some(ice) = detail.and_then(|d| d.get("webrtc_ice")) {
        writeln!(out, "  WebRTC ICE {ice}")?;
    }
    if let Some(layers) = detail.and_then(|d| d.get("webrtc_layers")) {
        writeln!(out, "  WebRTC layers {layers}")?;
    }
    if let Some(sync) = detail
        .and_then(|d| d.get("webrtc_sync"))
        .filter(|s| !s.is_null())
    {
        writeln!(out, "  WebRTC RTCP sync {sync}")?;
    }
    if let Some(tracks) = detail.and_then(|d| d.get("webrtc_tracks")) {
        writeln!(out, "  WebRTC tracks {tracks}")?;
    }
    write_moq_drops(out, detail)
}

fn write_report(
    writer: &mut dyn io::Write,
    command: &'static str,
    stream: &'static str,
    render: impl FnOnce(&mut dyn io::Write) -> io::Result<()>,
) -> ClientResult<()> {
    render(writer).ctx(ClientError::ReportWrite, |e| {
        frame!("client.write_report", command, stream).with_reason(e.diagnostic())
    })?;
    writer.flush().ctx(ClientError::ReportFlush, |e| {
        frame!("client.flush_report", command, stream).with_reason(e.diagnostic())
    })
}

fn finish_report(outcome: ClientResult<()>, output: ClientResult<()>) -> ClientResult<()> {
    if let (Err(_), Err(secondary)) = (&outcome, &output) {
        log_failure!(
            WARN,
            "client.report",
            secondary,
            secondary.reason(),
            "Could not emit the failed command's report"
        );
    }
    outcome.and(output)
}

fn format_optional_bytes(value: Option<u64>) -> String {
    value.map_or_else(|| "n/a".to_owned(), |v| v.to_string())
}

async fn with_ctrl_c<T>(cancel: &CancellationToken, work: impl Future<Output = T>) -> T {
    with_signal(cancel, work, tokio::signal::ctrl_c()).await
}

// Keep the listener scoped to this command. Signal delivery initiates
// cancellation but the pipeline still owns teardown and the final result.
async fn with_signal<T>(
    cancel: &CancellationToken,
    work: impl Future<Output = T>,
    signal: impl Future<Output = std::io::Result<()>>,
) -> T {
    tokio::pin!(work);
    tokio::select! {
        biased;
        result = &mut work => return result,
        signal = signal => match signal {
            Ok(()) => cancel.cancel(),
            Err(error) => log_failure!(
                WARN, "client.ctrl_c", &error, error.diagnostic_or("client.signal"),
                "Ctrl-C listener unavailable, continuing without signal cancellation"
            ),
        }
    }
    work.await
}

fn reject_tap_out(global: &crate::cli::GlobalOpts, command: &str) -> ClientResult<()> {
    if global.tap_out.is_some() {
        return Err(ClientError::InvalidArgument(format!(
            "--tap-out is not supported by {command}"
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct BrokenWriter {
        fail_on_flush: bool,
    }

    impl io::Write for BrokenWriter {
        fn write(&mut self, data: &[u8]) -> io::Result<usize> {
            if self.fail_on_flush {
                return Ok(data.len());
            }
            Err(io::Error::new(io::ErrorKind::BrokenPipe, "PRIVATE_PIPE"))
        }
        fn flush(&mut self) -> io::Result<()> {
            assert!(self.fail_on_flush, "must stop at the first error");
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "PRIVATE_FILE",
            ))
        }
    }

    #[test]
    fn report_io_preserves_the_first_failure_and_logs_only_secondary_errors() {
        let logs = yams_diagnostics::testing::LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(logs.writer())
            .finish();
        let _guard = yams_diagnostics::testing::set_default!(subscriber);
        let output = |fail_on_flush| {
            write_report(
                &mut BrokenWriter { fail_on_flush },
                "pull",
                if fail_on_flush { "stderr" } else { "stdout" },
                |writer| writeln!(writer, "PRIVATE_REPORT"),
            )
        };
        let err = finish_report(Ok(()), output(false)).unwrap_err();
        assert!(matches!(err, ClientError::ReportWrite(_)));
        assert_eq!(
            yams_diagnostics::find_source::<io::Error>(&err)
                .unwrap()
                .kind(),
            io::ErrorKind::BrokenPipe
        );
        let message = err.public_message();
        for field in [
            "io.broken_pipe",
            "client.write_report",
            "command=pull",
            "stream=stdout",
        ] {
            assert!(message.contains(field), "{message}");
        }
        assert!(!message.contains("PRIVATE"));
        assert!(matches!(output(true), Err(ClientError::ReportFlush(_))));
        assert!(logs.contents().is_empty());

        let failed = Err(ClientError::AssertionFailed(vec![
            "PRIVATE_ASSERTION".into(),
        ]));
        assert!(matches!(
            finish_report(failed, output(true)),
            Err(ClientError::AssertionFailed(_))
        ));
        let logged = logs.contents();
        assert_eq!(logged.matches("client.report").count(), 1, "{logged}");
        for field in [
            "io.permission_denied",
            "client.flush_report",
            "command=pull",
            "stream=stderr",
        ] {
            assert!(logged.contains(field), "{logged}");
        }
        assert!(!logged.contains("PRIVATE"));
        assert!(matches!(
            finish_report(Err(ClientError::MatrixFailed(2)), Ok(())),
            Err(ClientError::MatrixFailed(2))
        ));
        assert_eq!(logs.contents(), logged);
    }

    #[tokio::test]
    async fn ctrl_c_waits_for_teardown_and_listener_failure_keeps_work_running() {
        let logs = yams_diagnostics::testing::LogBuffer::default();
        let subscriber = tracing_subscriber::fmt()
            .without_time()
            .with_ansi(false)
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(logs.writer())
            .finish();
        let _guard = yams_diagnostics::testing::set_default!(subscriber);
        let cancel = CancellationToken::new();
        let work = async {
            cancel.cancelled().await;
            "cleaned up"
        };
        assert_eq!(
            with_signal(&cancel, work, async { Ok(()) }).await,
            "cleaned up"
        );
        assert!(logs.contents().is_empty());

        let cancel = CancellationToken::new();
        let work = async {
            tokio::task::yield_now().await;
            assert!(!cancel.is_cancelled());
            42
        };
        let failed = async {
            Err(std::io::Error::new(
                std::io::ErrorKind::PermissionDenied,
                "PRIVATE_SIGNAL",
            ))
        };
        assert_eq!(with_signal(&cancel, work, failed).await, 42);
        let output = logs.contents();
        assert_eq!(output.matches("client.ctrl_c").count(), 1, "{output}");
        assert!(output.contains("io.permission_denied") && !output.contains("PRIVATE_"));
    }
}
