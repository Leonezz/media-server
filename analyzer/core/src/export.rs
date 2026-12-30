//! Export contract. Providers prepare a validated plan and a private layout.
//! The host alone owns destination protection and atomic publication.
use crate::FrameId;
use crate::TrackId;
use std::{fmt::Write, io::Write as _};

use serde::Serialize;
use tokio_util::bytes::Bytes;
use yams_diagnostics::{Diagnostic, ResultExt, frame};

use crate::{
    errors::{AnalyzerError, AnalyzerResult},
    model::AnalysisSession,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportCapability {
    Original,
    Reconstructed,
    Remux,
    Unavailable,
}

/// A movie contains at most one selected video and one selected audio
/// track. An omitted kind is deliberately excluded from the output.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ExportTracks {
    pub video: Option<TrackId>,
    pub audio: Option<TrackId>,
}

impl ExportTracks {
    pub fn contains(self, id: TrackId) -> bool {
        self.video == Some(id) || self.audio == Some(id)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExportRange {
    pub start_frame: usize,
    pub end_frame: usize,
    pub snap_to_gop_idr: bool,
}

/// Source keeps the original format and lets the provider choose tracks.
/// Explicit outputs use Analyzer track IDs, which distinguish successive
/// initializations even when the file reuses a numeric track ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportTarget {
    Source,
    Mp4(ExportTracks),
    Av2AnnexB(TrackId),
}

impl ExportTarget {
    pub fn tracks(self) -> Option<ExportTracks> {
        match self {
            Self::Source => None,
            Self::Mp4(tracks) => Some(tracks),
            Self::Av2AnnexB(video) => Some(ExportTracks {
                video: Some(video),
                audio: None,
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExportRequest {
    pub range: ExportRange,
    pub target: ExportTarget,
}

impl From<ExportRange> for ExportRequest {
    fn from(range: ExportRange) -> Self {
        Self {
            range,
            target: ExportTarget::Source,
        }
    }
}

impl ExportRange {
    pub fn with_tracks(self, tracks: ExportTracks) -> ExportRequest {
        ExportRequest {
            range: self,
            target: ExportTarget::Mp4(tracks),
        }
    }

    pub fn av2_annex_b(self, video: TrackId) -> ExportRequest {
        ExportRequest {
            range: self,
            target: ExportTarget::Av2AnnexB(video),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportPlan {
    pub requested_start: usize,
    /// Inclusive media records. Headers and addressable prefix units are separate.
    pub output: ExportRange,
    /// Exact file length for copying or elementary extraction, source sample bytes for a remux.
    /// The muxer computes the sizes of the new tables on completion.
    pub total_bytes: usize,
    pub config_count: usize,
    pub prefix_units: usize,
    pub damaged_records: usize,
    /// First affected record within output, excluding injected headers.
    pub first_damaged: Option<FrameId>,
    /// The first displayable video record can follow audio and configuration.
    pub first_picture: Option<FrameId>,

    pub target: ExportTarget,
    pub configurations: Vec<FrameId>,
}

impl ExportPlan {
    pub fn is_remux(&self) -> bool {
        matches!(self.target, ExportTarget::Mp4(_))
    }
    pub fn selected_tracks(&self) -> Option<ExportTracks> {
        self.target.tracks()
    }
    pub fn request(&self) -> ExportRequest {
        ExportRequest {
            range: self.output,
            target: self.target,
        }
    }
    pub fn configurations(&self) -> &[FrameId] {
        &self.configurations
    }
}

pub trait Destination: std::io::Write + std::io::Seek {}
impl<T: std::io::Write + std::io::Seek> Destination for T {}

pub trait ClipWriter {
    fn write(
        &self,
        session: &AnalysisSession,
        plan: &ExportPlan,
        output: &mut dyn Destination,
    ) -> AnalyzerResult<usize>;
}
pub struct PreparedExport {
    pub plan: ExportPlan,
    pub writer: Box<dyn ClipWriter>,
}

pub trait ClipExporter {
    fn capability(&self, session: &AnalysisSession) -> ExportCapability;
    /// Whether a clean keyframe is a valid start for a clip. A reader
    /// that copies individual syntax units may need to preserve the marks.
    fn supports_keyframe_alignment(&self) -> bool {
        true
    }
    fn prepare(
        &self,
        session: &AnalysisSession,
        request: ExportRequest,
        checkpoint: &mut dyn FnMut() -> AnalyzerResult<()>,
    ) -> AnalyzerResult<PreparedExport>;
}

/// Validated against one immutable recording. Inspect the plan, then
/// publish its bytes without re-planning against a different snapshot.
pub struct PlannedClip<'a> {
    session: &'a AnalysisSession,
    prepared: PreparedExport,
}

impl AnalysisSession {
    pub fn export_capability(&self) -> ExportCapability {
        self.queries()
            .exporter()
            .map_or(ExportCapability::Unavailable, |e| e.capability(self))
    }
    pub fn export_plan(&self, request: impl Into<ExportRequest>) -> AnalyzerResult<ExportPlan> {
        Ok(self.prepare_clip(request.into())?.prepared.plan)
    }
    /// An elementary stream preview may have to reconstruct every sample.
    /// Cancellation discards only this plan, leaving the source untouched.
    pub fn export_plan_with_cancel(
        &self,
        request: impl Into<ExportRequest>,
        mut cancelled: impl FnMut() -> bool,
    ) -> AnalyzerResult<ExportPlan> {
        let mut checkpoint = || {
            if cancelled() {
                Err(AnalyzerError::Cancelled)
            } else {
                Ok(())
            }
        };
        let clip = self.prepare_with(request.into(), &mut checkpoint)?;
        Ok(clip.prepared.plan)
    }
    pub fn prepare_clip(&self, request: ExportRequest) -> AnalyzerResult<PlannedClip<'_>> {
        self.prepare_with(request, &mut || Ok(()))
    }
    fn prepare_with(
        &self,
        request: ExportRequest,
        checkpoint: &mut dyn FnMut() -> AnalyzerResult<()>,
    ) -> AnalyzerResult<PlannedClip<'_>> {
        checkpoint()?;
        let Some(provider) = self.queries().exporter() else {
            return Err(AnalyzerError::UnsupportedFormat(
                self.format.short_label().into(),
            ));
        };
        let session = self;
        let range = request.range;
        if session.export_capability() == ExportCapability::Unavailable {
            return Err(AnalyzerError::UnsupportedFormat(format!(
                "no exportable container for {:?} ({})",
                session.origin,
                session.format.short_label()
            )));
        }
        if session.frames.is_empty() {
            return Err(AnalyzerError::InvalidRange(
                "session contains no frames".to_owned(),
            ));
        }
        if range.start_frame > range.end_frame || range.end_frame >= session.frames.len() {
            return Err(AnalyzerError::InvalidRange(format!(
                "frame range {}..={} out of bounds (total {})",
                range.start_frame,
                range.end_frame,
                session.frames.len()
            )));
        }

        Ok(PlannedClip {
            session: self,
            prepared: provider.prepare(self, request, checkpoint)?,
        })
    }
}
/// Materialize a clip in memory. File destinations use write_sample instead.
pub fn export_sample_bytes(
    session: &AnalysisSession,
    range: impl Into<ExportRequest>,
) -> AnalyzerResult<Bytes> {
    let PreparedExport { plan, writer } = session.prepare_clip(range.into())?.prepared;
    let mut out = std::io::Cursor::new(Vec::with_capacity(plan.total_bytes));
    writer.write(session, &plan, &mut out)?;
    Ok(out.into_inner().into())
}

/// The save dialog can confirm replacement. Non-interactive hosts only
/// publish a new file, including if a concurrent writer wins the race.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ExistingFile {
    Reject,
    Replace,
}

pub fn write_sample(
    session: &AnalysisSession,
    range: impl Into<ExportRequest>,
    path: &std::path::Path,
    inputs: &[std::path::PathBuf],
    existing: ExistingFile,
) -> AnalyzerResult<usize> {
    session
        .prepare_clip(range.into())?
        .write(path, inputs, existing)
}

impl PlannedClip<'_> {
    pub fn plan(&self) -> &ExportPlan {
        &self.prepared.plan
    }

    pub fn write(
        self,
        path: &std::path::Path,
        inputs: &[std::path::PathBuf],
        existing: ExistingFile,
    ) -> AnalyzerResult<usize> {
        let session = self.session;
        let PreparedExport { plan, writer } = self.prepared;
        let mut written = 0;
        write_atomic(
            path,
            inputs.iter().chain(session.source.input_files()),
            existing,
            |output| {
                let mut buffered = std::io::BufWriter::with_capacity(128 * 1024, output);
                written = writer.write(session, &plan, &mut buffered)?;
                buffered.flush().ctx(AnalyzerError::ExportIo, |error| {
                    frame!("export.flush", bytes = written).with_reason(error.diagnostic())
                })?;
                Ok(())
            },
        )?;
        Ok(written)
    }
}

#[derive(Serialize)]
struct DoctorDiagnosticCounts {
    total_events: usize,
    group_count: usize,
    error_count: usize,
    warning_count: usize,
    info_count: usize,
}

/// A report can restrict the indexed diagnostics and include observations
/// from an additional check without changing session navigation or issue IDs.
#[derive(Serialize)]
pub struct DoctorReport<'a> {
    #[serde(skip)]
    pub source: &'a AnalysisSession,
    session: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    capture: Option<CaptureReport>,
    pub summary: crate::SessionSummary,
    diagnostic_counts: DoctorDiagnosticCounts,
    tracks: &'a [crate::MediaTrack],
    pub diagnostic_groups: std::borrow::Cow<'a, [crate::DiagnosticGroup]>,
    pub diagnostics: crate::SnapshotVec<crate::DiagnosticIssue>,
}

#[derive(Serialize)]
struct CaptureReport {
    snapshot: crate::SnapshotRef,
    boundary: crate::CaptureBoundary,
}

pub fn export_doctor_json(session: &AnalysisSession) -> AnalyzerResult<String> {
    DoctorReport::new(session).json()
}

pub fn export_doctor_markdown(session: &AnalysisSession) -> String {
    DoctorReport::new(session).markdown()
}

impl<'a> DoctorReport<'a> {
    pub fn new(session: &'a AnalysisSession) -> Self {
        Self {
            source: session,
            session: &session.name,
            capture: session.capture.map(|boundary| CaptureReport {
                snapshot: session.snapshot_ref(),
                boundary,
            }),
            summary: session.summary.clone(),
            diagnostic_counts: DoctorDiagnosticCounts {
                total_events: session.diagnostics.len(),
                group_count: session.diagnostic_groups().len(),
                error_count: session.summary.error_count,
                warning_count: session.summary.warning_count,
                info_count: session.summary.info_count,
            },
            tracks: &session.tracks,
            diagnostic_groups: session.diagnostic_groups().into(),
            diagnostics: session.diagnostics.clone(),
        }
    }

    /// Use the host's public label in JSON and Markdown without changing the
    /// recording used to compute findings and track statistics.
    pub fn with_session_label(mut self, label: &'a str) -> Self {
        self.session = label;
        self
    }

    pub fn with_findings(
        mut self,
        diagnostics: crate::SnapshotVec<crate::DiagnosticIssue>,
        groups: Vec<crate::DiagnosticGroup>,
    ) -> Self {
        use crate::DiagnosticSeverity;
        let mut counts = DoctorDiagnosticCounts {
            total_events: diagnostics.len(),
            group_count: groups.len(),
            error_count: 0,
            warning_count: 0,
            info_count: 0,
        };
        for issue in &diagnostics {
            match issue.severity {
                DiagnosticSeverity::Error => counts.error_count += 1,
                DiagnosticSeverity::Warning => counts.warning_count += 1,
                DiagnosticSeverity::Info => counts.info_count += 1,
            }
        }
        self.summary.error_count = counts.error_count;
        self.summary.warning_count = counts.warning_count;
        self.summary.info_count = counts.info_count;
        self.diagnostics = diagnostics;
        self.diagnostic_groups = groups.into();
        self.diagnostic_counts = counts;
        self
    }

    pub fn json(&self) -> AnalyzerResult<String> {
        serde_json::to_string_pretty(self).ctx(AnalyzerError::DoctorJson, |_| {
            frame!(
                "analyzer.doctor_json",
                tracks = self.tracks.len(),
                issues = self.diagnostics.len()
            )
        })
    }

    pub fn markdown(&self) -> String {
        let session = self.source;
        let mut out = String::new();
        let groups = self.diagnostic_groups.as_ref();
        let total_events = self.diagnostics.len();
        let group_word = if groups.len() == 1 { "group" } else { "groups" };
        let _ = writeln!(out, "# YAMS Stream Doctor Report: `{}`\n", self.session);
        let _ = writeln!(
            out,
            "- **{}**: {}\n- **Size**: {} bytes\n- **Duration**: {} ms\n- **Frames**: {} ({} keyframes)\n- **Diagnostics**: {} errors, {} warnings, {} observations ({total_events} total events across {} {group_word})\n",
            if self.summary.live_source.is_some() {
                "Source"
            } else {
                "Format"
            },
            self.summary.source_label(),
            self.summary.total_bytes,
            self.summary.duration_ms,
            self.summary.frame_count,
            self.summary.keyframe_count,
            self.summary.error_count,
            self.summary.warning_count,
            self.summary.info_count,
            groups.len(),
        );

        if let Some(capture) = &self.capture {
            let boundary = capture.boundary;
            let usage = boundary.usage;
            let _ = writeln!(out, "## Capture\n");
            let _ = writeln!(
                out,
                "Revision {} retained {} inputs. The budget covers {} of {} bytes and {} of {} records.",
                capture.snapshot.revision,
                boundary.accepted_inputs,
                usage.bytes,
                usage.limits.max_bytes,
                usage.records,
                usage.limits.max_records
            );
            if let Some(rejected) = boundary.first_rejected {
                let _ = writeln!(
                    out,
                    "The collector first rejected {:?} at the {:?} limit. Its cost is excluded.",
                    rejected.input, rejected.exceeded
                );
            }
            if let Some(end) = boundary.end {
                let _ = writeln!(out, "Capture ended with status {end:?}.");
            }
            out.push('\n');
        }
        let _ = writeln!(out, "## Tracks");
        for track in &session.tracks {
            let track_num = track.id.0;
            let indexed_samples = session.indexed_samples(track.id);
            let gop_range = session.track_gop_stats(track.id).and_then(|s| {
                crate::format_duration_range_ms(s.min_interval_ms, s.max_interval_ms)
            });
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

        if !self.diagnostics.is_empty() {
            let _ = writeln!(out, "\n## All Diagnostic Events ({total_events})");
            for issue in &self.diagnostics {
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
}

/// Never truncate a memory-mapped input (including through a hard link or symlink).
/// Replacing a temporary file also avoids partial writes if export fails.
pub fn write_export(
    path: &std::path::Path,
    data: &[u8],
    inputs: &[std::path::PathBuf],
    existing: ExistingFile,
) -> AnalyzerResult<()> {
    write_atomic(path, inputs, existing, |output| {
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
    existing: ExistingFile,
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
        if existing == ExistingFile::Reject {
            return Err(std::io::Error::from(std::io::ErrorKind::AlreadyExists))
                .ctx(AnalyzerError::ExportIo, check);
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
    match existing {
        ExistingFile::Reject => output.persist_noclobber(path),
        ExistingFile::Replace => output.persist(path),
    }
    .map_err(|err| err.error)
    .ctx(AnalyzerError::ExportIo, |error| {
        frame!("export.persist").with_reason(error.diagnostic())
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn noninteractive_export_cannot_replace_a_concurrent_writer() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sample");
        let error = write_atomic(&path, &[], ExistingFile::Reject, |staged| {
            staged.write_all(b"staged").unwrap();
            std::fs::write(&path, b"concurrent").unwrap();
            Ok(())
        })
        .unwrap_err();
        assert!(matches!(error, AnalyzerError::ExportIo(_)));
        assert_eq!(std::fs::read(&path).unwrap(), b"concurrent");
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        write_export(&path, b"confirmed", &[], ExistingFile::Replace).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"confirmed");
    }
}
