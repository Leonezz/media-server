use std::fmt::Write;

use serde::Serialize;
use tokio_util::bytes::{BufMut, Bytes, BytesMut};

use crate::{
    detect::InputFormat,
    errors::{AnalyzerError, AnalyzerResult},
    model::{AnalysisSession, FrameKind},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExportRange {
    pub start_frame: usize,
    pub end_frame: usize,
    pub snap_to_gop_idr: bool,
}

/// Extract a playable media slice covering `[start_frame..=end_frame]`.
///
/// When `snap_to_gop_idr` is enabled, rewinds `start_frame` to the nearest preceding clean
/// [`FrameKind::VideoKey`] and automatically prepends required [`FrameKind::Config`] headers.
pub fn export_sample_bytes(session: &AnalysisSession, range: ExportRange) -> AnalyzerResult<Bytes> {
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

    let snapped_start = if range.snap_to_gop_idr {
        session.frames[..=range.start_frame]
            .iter()
            .rposition(|f| f.kind == FrameKind::VideoKey && !f.is_corrupted)
            .unwrap_or(range.start_frame)
    } else {
        range.start_frame
    };

    let raw = session.source.as_slice();
    let mut out = BytesMut::new();

    match session.format {
        InputFormat::Flv => {
            if raw.len() < 13 {
                return Err(AnalyzerError::InvalidRange(
                    "FLV source missing header".to_owned(),
                ));
            }
            // FLV header + PreviousTagSize0
            out.extend_from_slice(&raw[..13]);

            // Include antecedent Config frames that fall before snapped_start so decoders can initialize.
            for frame in &session.frames[..snapped_start] {
                if frame.kind == FrameKind::Config {
                    append_flv_tag_with_prev_size(&mut out, raw, frame.byte_range.clone());
                }
            }
            for frame in &session.frames[snapped_start..=range.end_frame] {
                append_flv_tag_with_prev_size(&mut out, raw, frame.byte_range.clone());
            }
        }
        InputFormat::AnnexBH264 | InputFormat::AnnexBHevc | InputFormat::Av1Obu => {
            for frame in &session.frames[..snapped_start] {
                if frame.kind == FrameKind::Config {
                    out.extend_from_slice(&raw[frame.byte_range.clone()]);
                }
            }
            for frame in &session.frames[snapped_start..=range.end_frame] {
                out.extend_from_slice(&raw[frame.byte_range.clone()]);
            }
        }
        InputFormat::Ivf => {
            if raw.len() < 32 {
                return Err(AnalyzerError::InvalidRange(
                    "IVF source missing 32-byte header".to_owned(),
                ));
            }
            out.extend_from_slice(&raw[..32]);
            for frame in &session.frames[snapped_start..=range.end_frame] {
                if frame.byte_range.end <= raw.len() {
                    out.extend_from_slice(&raw[frame.byte_range.clone()]);
                }
            }
        }
        InputFormat::AacAdts => {
            for frame in &session.frames[range.start_frame..=range.end_frame] {
                if frame.byte_range.end <= raw.len() {
                    out.extend_from_slice(&raw[frame.byte_range.clone()]);
                }
            }
        }
        other => {
            return Err(AnalyzerError::UnsupportedFormat(format!(
                "export not implemented for {}",
                other.short_label()
            )));
        }
    }

    Ok(out.freeze())
}

fn append_flv_tag_with_prev_size(out: &mut BytesMut, raw: &[u8], range: std::ops::Range<usize>) {
    if range.end <= raw.len() {
        let tag_slice = &raw[range];
        out.extend_from_slice(tag_slice);
        out.put_u32(tag_slice.len() as u32);
    }
}

#[derive(Serialize)]
struct DoctorJsonReport<'a> {
    session: &'a str,
    summary: &'a crate::model::SessionSummary,
    tracks: &'a [crate::model::MediaTrack],
    diagnostics: &'a [crate::doctor::DiagnosticIssue],
}

pub fn export_doctor_json(session: &AnalysisSession) -> AnalyzerResult<String> {
    let report = DoctorJsonReport {
        session: &session.name,
        summary: &session.summary,
        tracks: &session.tracks,
        diagnostics: &session.diagnostics,
    };
    serde_json::to_string_pretty(&report).map_err(|e| AnalyzerError::ParseFailed {
        context: "JSON report serialization".to_owned(),
        detail: e.to_string(),
    })
}

pub fn export_doctor_markdown(session: &AnalysisSession) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "# YAMS Stream Doctor Report: `{}`\n", session.name);
    let _ = writeln!(
        out,
        "- **Format**: {}\n- **Size**: {} bytes\n- **Duration**: {} ms\n- **Frames**: {} ({} keyframes)\n- **Issues**: {} errors, {} warnings\n",
        session.summary.format.short_label(),
        session.summary.total_bytes,
        session.summary.duration_ms,
        session.summary.frame_count,
        session.summary.keyframe_count,
        session.summary.error_count,
        session.summary.warning_count,
    );

    let _ = writeln!(out, "## Tracks");
    for track in &session.tracks {
        let _ = writeln!(
            out,
            "- Track #{}: {} ({:?}, {})",
            track.id.0,
            track.label,
            track.kind,
            track.codec.short_name()
        );
    }

    let _ = writeln!(out, "\n## Diagnostics ({})", session.diagnostics.len());
    if session.diagnostics.is_empty() {
        let _ = writeln!(out, "_No anomalies detected._");
    } else {
        for issue in &session.diagnostics {
            let frame_ref = issue
                .frame_id
                .map(|id| format!("frame #{}", id.0))
                .unwrap_or_else(|| "session".to_owned());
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
