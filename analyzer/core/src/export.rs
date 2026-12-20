mod mp4;
mod plan;
pub use mp4::Mp4TrackSelection;
pub(crate) use plan::ExportIndex;
pub use plan::ExportPlan;
use plan::Layout;
use std::{fmt::Write, io::Write as _};

use serde::Serialize;
use tokio_util::bytes::Bytes;
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::{
    SessionOrigin,
    detect::InputFormat,
    errors::{AnalyzerError, AnalyzerResult},
    model::{AnalysisSession, FrameKind},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportCapability {
    Original,
    ReconstructedFlv,
    RemuxMp4,
    Unavailable,
}

impl AnalysisSession {
    pub fn export_capability(&self) -> ExportCapability {
        use ExportCapability::*;
        use InputFormat::*;
        match (self.origin, self.format) {
            (SessionOrigin::Recording, Flv | AnnexBH264 | AnnexBHevc | Av1Obu | Ivf | AacAdts) => {
                Original
            }
            (SessionOrigin::ReconstructedFlv, Flv) => ReconstructedFlv,
            (_, Mp4) if self.container_configs.mp4.has_samples() => RemuxMp4,
            _ => Unavailable,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExportRange {
    pub start_frame: usize,
    pub end_frame: usize,
    pub snap_to_gop_idr: bool,
}

/// An explicit selection uses Analyzer track IDs, which distinguish
/// successive initializations even if the file reuses a numeric track ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExportRequest {
    pub range: ExportRange,
    pub mp4_tracks: Option<Mp4TrackSelection>,
}

impl From<ExportRange> for ExportRequest {
    fn from(range: ExportRange) -> Self {
        Self {
            range,
            mp4_tracks: None,
        }
    }
}

impl ExportRange {
    pub fn with_mp4_tracks(self, tracks: Mp4TrackSelection) -> ExportRequest {
        ExportRequest {
            range: self,
            mp4_tracks: Some(tracks),
        }
    }
}

/// Materialize a clip in memory. File destinations use write_sample instead.
pub fn export_sample_bytes(
    session: &AnalysisSession,
    range: impl Into<ExportRequest>,
) -> AnalyzerResult<Bytes> {
    let plan = session.export_plan(range)?;
    let mut out = std::io::Cursor::new(Vec::with_capacity(plan.total_bytes));
    emit(session, &plan, &mut out)?;
    Ok(out.into_inner().into())
}

pub fn write_sample(
    session: &AnalysisSession,
    range: impl Into<ExportRequest>,
    path: &std::path::Path,
    inputs: &[std::path::PathBuf],
) -> AnalyzerResult<usize> {
    let plan = session.export_plan(range)?;
    let mut written = 0;
    write_atomic(
        path,
        inputs.iter().chain(session.source.input_files()),
        |output| {
            let mut buffered = std::io::BufWriter::with_capacity(128 * 1024, output);
            written = emit(session, &plan, &mut buffered)?;
            buffered.flush().ctx(AnalyzerError::ExportIo, |error| {
                frame!("export.flush", bytes = written).with_reason(error.diagnostic())
            })?;
            Ok(())
        },
    )?;
    Ok(written)
}

fn emit(
    session: &AnalysisSession,
    plan: &ExportPlan,
    output: &mut (impl std::io::Write + std::io::Seek),
) -> AnalyzerResult<usize> {
    let source = &session.source;
    let start = plan.output.start_frame;
    let end = plan.output.end_frame;
    let media = session.frames.range(start..=end);
    let raw = |output: &mut dyn std::io::Write, frame: &crate::MediaFrame| -> AnalyzerResult<()> {
        output.write_all(&source.slice_bytes(frame.byte_range.clone())?)?;
        Ok(())
    };
    match &plan.layout {
        Layout::Mp4(tracks) => return mp4::emit(session, plan.output, *tracks, output),
        Layout::Flv { header, configs } => {
            output.write_all(&source.slice_bytes(0..*header)?)?;
            output.write_all(&[0; 4])?;
            for frame in configs
                .iter()
                .map(|id| &session.frames[id.0 as usize])
                .chain(media)
            {
                let bytes = source.slice_bytes(frame.byte_range.clone())?;
                if !plan::valid_tag(&bytes, bytes.len()) {
                    return Err(AnalyzerError::InvalidRange(
                        "truncated or invalid FLV tag".into(),
                    ));
                }
                output.write_all(&bytes)?;
                output.write_all(&(bytes.len() as u32).to_be_bytes())?;
            }
        }
        Layout::Ivf { header } => {
            output.write_all(header)?;
            for frame in media {
                raw(output, frame)?;
            }
        }
        Layout::AnnexB { prefix, span } => {
            for frame in session
                .frames
                .range(..*prefix)
                .filter(|frame| frame.kind == FrameKind::Config)
            {
                raw(output, frame)?;
            }
            output.write_all(source.slice(span.clone())?)?;
        }
        Layout::Raw => {
            if plan.config_count > 0 {
                for frame in session
                    .frames
                    .range(..start)
                    .filter(|frame| frame.kind == FrameKind::Config)
                {
                    raw(output, frame)?;
                }
            }
            for frame in media {
                raw(output, frame)?;
            }
        }
    }
    Ok(plan.total_bytes)
}

#[derive(Serialize)]
struct DoctorDiagnosticCounts {
    total_events: usize,
    group_count: usize,
    error_count: usize,
    warning_count: usize,
    info_count: usize,
}

#[derive(Serialize)]
struct DoctorJsonReport<'a> {
    session: &'a str,
    summary: &'a crate::model::SessionSummary,
    diagnostic_counts: DoctorDiagnosticCounts,
    tracks: &'a [crate::model::MediaTrack],
    diagnostic_groups: &'a [crate::DiagnosticGroup],
    diagnostics: &'a crate::SnapshotVec<crate::DiagnosticIssue>,
}

pub fn export_doctor_json(session: &AnalysisSession) -> AnalyzerResult<String> {
    let diagnostic_groups = session.diagnostic_groups();
    let diagnostic_counts = DoctorDiagnosticCounts {
        total_events: session.diagnostics.len(),
        group_count: diagnostic_groups.len(),
        error_count: session.summary.error_count,
        warning_count: session.summary.warning_count,
        info_count: session.summary.info_count,
    };
    let report = DoctorJsonReport {
        session: &session.name,
        summary: &session.summary,
        diagnostic_counts,
        tracks: &session.tracks,
        diagnostic_groups,
        diagnostics: &session.diagnostics,
    };
    serde_json::to_string_pretty(&report).ctx(AnalyzerError::DoctorJson, |_| {
        frame!(
            "analyzer.doctor_json",
            tracks = session.tracks.len(),
            issues = session.diagnostics.len()
        )
    })
}

pub fn export_doctor_markdown(session: &AnalysisSession) -> String {
    let mut out = String::new();
    let groups = session.diagnostic_groups();
    let total_events = session.diagnostics.len();
    let group_word = if groups.len() == 1 { "group" } else { "groups" };
    let _ = writeln!(out, "# YAMS Stream Doctor Report: `{}`\n", session.name);
    let _ = writeln!(
        out,
        "- **Format**: {}\n- **Size**: {} bytes\n- **Duration**: {} ms\n- **Frames**: {} ({} keyframes)\n- **Diagnostics**: {} errors, {} warnings, {} observations ({total_events} total events across {} {group_word})\n",
        session.summary.format.short_label(),
        session.summary.total_bytes,
        session.summary.duration_ms,
        session.summary.frame_count,
        session.summary.keyframe_count,
        session.summary.error_count,
        session.summary.warning_count,
        session.summary.info_count,
        groups.len(),
    );

    let _ = writeln!(out, "## Tracks");
    for track in &session.tracks {
        let track_num = track.id.0;
        let indexed_samples = session.indexed_samples(track.id);
        let gop_range = session
            .track_gop_stats(track.id)
            .and_then(|s| crate::format_duration_range_ms(s.min_interval_ms, s.max_interval_ms));
        if let Some(info) = &track.container_info {
            let mut details = info.describe_details(indexed_samples);
            if let Some(range) = gop_range {
                let _ = write!(details, "; GOP {range}");
            }
            let _ = writeln!(
                out,
                "- `--track {track_num}` {} ({:?}, {}) — {details}",
                track.label,
                track.kind,
                track.codec.short_name(),
            );
        } else if let Some(range) = gop_range {
            let _ = writeln!(
                out,
                "- `--track {track_num}` {} ({:?}, {}) — GOP {range}",
                track.label,
                track.kind,
                track.codec.short_name(),
            );
        } else {
            let _ = writeln!(
                out,
                "- `--track {track_num}` {} ({:?}, {})",
                track.label,
                track.kind,
                track.codec.short_name()
            );
        }
    }

    let _ = writeln!(
        out,
        "\n## Diagnostic Groups ({} {group_word}, {total_events} events)",
        groups.len(),
    );
    if groups.is_empty() {
        let _ = writeln!(out, "_No anomalies or observations detected._");
    } else {
        for group in groups {
            let scope = group
                .track_id
                .map(|id| format!("track #{}", id.0))
                .or_else(|| group.stream_label.clone())
                .unwrap_or_else(|| "session".to_owned());
            let worst = match (group.worst_frame_id, group.worst_packet_id) {
                (Some(frame), _) => format!("frame #{}", frame.0),
                (None, Some(packet)) => format!("packet #{}", packet.0),
                (None, None) => "session".to_owned(),
            };
            let mut details = vec![format!("{} occurrences", group.count)];
            if let Some(range) =
                crate::format_duration_range_ms(group.min_measured_ms, group.max_measured_ms)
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
                "- **[{}] `{}`** ({}; {}): {} — {}",
                group.severity.label(),
                group.code,
                scope,
                details.join("; "),
                group.title,
                group.summary,
            );
        }
    }

    if !session.diagnostics.is_empty() {
        let _ = writeln!(out, "\n## All Diagnostic Events ({total_events})");
        for issue in &session.diagnostics {
            let frame_ref = match (issue.frame_id, issue.packet_id) {
                (Some(id), _) => format!("frame #{}", id.0),
                (None, Some(id)) => format!("packet #{}", id.0),
                (None, None) => "session".to_owned(),
            };
            let _ = writeln!(
                out,
                "- **[{}] `{}`** ({}): {} — {}",
                issue.severity.label(),
                issue.code,
                frame_ref,
                issue.title,
                issue.detail
            );
        }
    }
    out
}

/// Never truncate a memory-mapped input (including through a hard link or symlink).
/// Replacing a temporary file also avoids partial writes if export fails.
pub fn write_export(
    path: &std::path::Path,
    data: &[u8],
    inputs: &[std::path::PathBuf],
) -> AnalyzerResult<()> {
    write_atomic(path, inputs, |output| {
        output
            .write_all(data)
            .ctx(AnalyzerError::ExportIo, |error| {
                frame!("export.write", bytes = data.len()).with_reason(error.diagnostic())
            })
    })
}

fn write_atomic<'a>(
    path: &std::path::Path,
    inputs: impl IntoIterator<Item = &'a std::path::PathBuf>,
    write: impl FnOnce(&mut std::fs::File) -> AnalyzerResult<()>,
) -> AnalyzerResult<()> {
    let check =
        |error: &std::io::Error| frame!("export.check_destination").with_reason(error.diagnostic());
    if path.try_exists().ctx(AnalyzerError::ExportIo, check)? {
        for input in inputs {
            if input.try_exists().ctx(AnalyzerError::ExportIo, check)?
                && same_file::is_same_file(path, input).ctx(AnalyzerError::ExportIo, check)?
            {
                return Err(AnalyzerError::ProtectedRecording);
            }
        }
    }
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let mut output = tempfile::NamedTempFile::new_in(dir)
        .ctx(AnalyzerError::ExportIo, |error| {
            frame!("export.create").with_reason(error.diagnostic())
        })?;
    write(output.as_file_mut())?;
    output
        .persist(path)
        .map_err(|err| err.error)
        .ctx(AnalyzerError::ExportIo, |error| {
            frame!("export.persist").with_reason(error.diagnostic())
        })?;
    Ok(())
}
