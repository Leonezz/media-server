use std::fmt::Write;

use serde::Serialize;
use tokio_util::bytes::{BufMut, Bytes, BytesMut};

use crate::{
    SessionOrigin,
    detect::InputFormat,
    errors::{AnalyzerError, AnalyzerResult},
    model::{AnalysisSession, FrameKind, SubUnitKind},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportCapability {
    Original,
    ReconstructedFlv,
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

/// Extract a playable media slice covering `[start_frame..=end_frame]`.
///
/// When `snap_to_gop_idr` is enabled, rewinds `start_frame` to the nearest preceding clean
/// [`FrameKind::VideoKey`] and automatically prepends required [`FrameKind::Config`] headers.
pub fn export_sample_bytes(session: &AnalysisSession, range: ExportRange) -> AnalyzerResult<Bytes> {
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

    let snapped_start = if range.snap_to_gop_idr {
        session.export_start_frame(range.start_frame)
    } else {
        range.start_frame
    };

    let mut out = BytesMut::new();

    match session.format {
        InputFormat::Flv => {
            let raw = session.source.slice_bytes(0..9)?;
            let header = session
                .container_header_range
                .as_ref()
                .filter(|r| {
                    r.start == 0 && r.end >= 9 && r.end <= session.source.len().saturating_sub(4)
                })
                .filter(|r| {
                    raw.starts_with(b"FLV")
                        && u32::from_be_bytes(raw[5..9].try_into().unwrap()) as usize == r.end
                })
                .ok_or_else(|| {
                    AnalyzerError::InvalidRange("invalid FLV header or data offset".to_owned())
                })?;
            out.extend_from_slice(&session.source.slice_bytes(header.clone())?);
            out.put_u32(0);
            // Only the latest applicable sequence header for each track is needed.
            let mut configs: Vec<_> = session
                .tracks
                .iter()
                .filter_map(|track| {
                    let ids = session.track_configs(track.id);
                    let at = ids.partition_point(|id| (id.0 as usize) < snapped_start);
                    session.frame(*ids.get(at.checked_sub(1)?)?)
                })
                .collect();
            configs.sort_by_key(|f| f.index);
            for frame in configs {
                append_flv_tag_with_prev_size(
                    &mut out,
                    &session.source.slice_bytes(frame.byte_range.clone())?,
                )?;
            }
            for frame in session.frames.range(snapped_start..=range.end_frame) {
                append_flv_tag_with_prev_size(
                    &mut out,
                    &session.source.slice_bytes(frame.byte_range.clone())?,
                )?;
            }
        }
        InputFormat::AnnexBH264 | InputFormat::AnnexBHevc | InputFormat::Av1Obu => {
            let start_frame = if session.format.is_annex_b() {
                annex_b_prefix_start(session, snapped_start)
            } else {
                snapped_start
            };
            for frame in session.frames.range(..start_frame) {
                if frame.kind == FrameKind::Config {
                    out.extend_from_slice(session.source.slice(frame.byte_range.clone())?);
                }
            }
            if session.format.is_annex_b() {
                // The selected access units occupy one contiguous source
                // span. Preserve empty start codes between pictures and at
                // the file edges, even though they have no media frame.
                let start = if start_frame == 0 {
                    0
                } else {
                    session.frames[start_frame].byte_range.start
                };
                let end = if range.end_frame + 1 == session.frames.len() {
                    session.source.len()
                } else {
                    session.frames[range.end_frame].byte_range.end
                };
                out.extend_from_slice(session.source.slice(start..end)?);
            } else {
                for frame in session.frames.range(snapped_start..=range.end_frame) {
                    out.extend_from_slice(session.source.slice(frame.byte_range.clone())?);
                }
            }
        }
        InputFormat::Ivf => {
            let raw = session.source.as_slice();
            if raw.len() < 32 {
                return Err(AnalyzerError::InvalidRange(
                    "IVF source missing 32-byte header".to_owned(),
                ));
            }
            let header_end = session
                .container_header_range
                .as_ref()
                .map_or(32, |r| r.end.max(32));
            out.extend_from_slice(session.source.slice(0..header_end)?);
            let count = (range.end_frame - snapped_start + 1) as u32;
            out[24..28].copy_from_slice(&count.to_le_bytes());
            for frame in session.frames.range(snapped_start..=range.end_frame) {
                out.extend_from_slice(session.source.slice(frame.byte_range.clone())?);
            }
        }
        InputFormat::AacAdts => {
            for frame in session.frames.range(range.start_frame..=range.end_frame) {
                out.extend_from_slice(session.source.slice(frame.byte_range.clone())?);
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

// An AUD or prefix SEI separated from its picture by parameter sets has its
// own index entry. Preserve that prefix in wire order without collecting
// delimiters from older pictures along with the configuration history.
fn annex_b_prefix_start(session: &AnalysisSession, mut start: usize) -> usize {
    if !matches!(
        session.frames[start].kind,
        FrameKind::VideoKey | FrameKind::VideoDelta
    ) {
        return start;
    }
    while start > 0 && session.frames[start - 1].kind == FrameKind::Config {
        start -= 1;
        if start == 0 {
            break;
        }
        let prev = &session.frames[start - 1];
        if prev.kind != FrameKind::Script {
            continue;
        }
        let Some(unit) = prev.sub_units.first().and_then(|id| session.sub_unit(*id)) else {
            break;
        };
        match unit.kind {
            SubUnitKind::H264Nalu { nal_type: 9 } | SubUnitKind::HevcNalu { nal_type: 35 } => {
                start -= 1;
                break;
            }
            SubUnitKind::H264Nalu { nal_type: 6 } | SubUnitKind::HevcNalu { nal_type: 39 } => {
                start -= 1;
            }
            _ => break,
        }
    }
    start
}

fn append_flv_tag_with_prev_size(out: &mut BytesMut, tag: &[u8]) -> AnalyzerResult<()> {
    if tag.len() < 11 || tag.len() != 11 + u32::from_be_bytes([0, tag[1], tag[2], tag[3]]) as usize
    {
        return Err(AnalyzerError::InvalidRange(
            "truncated or invalid FLV tag".to_owned(),
        ));
    }
    out.extend_from_slice(tag);
    out.put_u32(tag.len() as u32);
    Ok(())
}

#[derive(Serialize)]
struct DoctorJsonReport<'a> {
    session: &'a str,
    summary: &'a crate::model::SessionSummary,
    tracks: &'a [crate::model::MediaTrack],
    diagnostics: &'a crate::SnapshotVec<crate::DiagnosticIssue>,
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

/// Never truncate a memory-mapped input (including through a hard link or symlink).
/// Replacing a temporary file also avoids partial writes if export fails.
pub fn write_export(
    path: &std::path::Path,
    data: &[u8],
    inputs: &[std::path::PathBuf],
) -> AnalyzerResult<()> {
    use std::io::{self, Write};

    if path.try_exists()? {
        for input in inputs {
            if input.try_exists()? && same_file::is_same_file(path, input)? {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Choose a destination other than an open recording",
                )
                .into());
            }
        }
    }
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::Path::new("."));
    let mut output = tempfile::NamedTempFile::new_in(dir)?;
    output.write_all(data)?;
    output.persist(path).map_err(|err| err.error)?;
    Ok(())
}
