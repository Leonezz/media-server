use std::io;

use thiserror::Error;
use yams_diagnostics::{ContextError, Diagnostic, DiagnosticReport, Reason, reason, with_context};

/// Unified error type for `analyzer-core` stream ingestion, inspection, filtering, and export.
#[with_context]
#[derive(Debug, Error)]
pub enum AnalyzerError {
    #[error("Indexing cancelled")]
    Cancelled,
    #[error("io error: {0}")]
    Io(#[from] io::Error),

    #[context]
    #[error("could not start the recording reader")]
    RecordingRuntime,

    #[context]
    #[error("local HLS recording failed ({})", recording_hint(.0))]
    LocalHls,
    #[context]
    #[error("local DASH recording failed ({})", recording_hint(.0))]
    LocalDash,

    #[error("ISO BMFF: {0}")]
    Mp4(#[from] mp4_adapter::errors::Mp4AdapterError),

    #[error("unsupported or unrecognized input format: {0}")]
    UnsupportedFormat(String),

    #[context]
    #[error("invalid FLV header")]
    FlvHeader,
    #[context]
    #[error("invalid FLV tag")]
    FlvTag,
    #[context]
    #[error("invalid AAC ADTS header")]
    AdtsHeader,
    #[error("invalid IVF header: {0}")]
    IvfHeader(#[from] crate::ingest::ivf::IvfHeaderError),
    #[context]
    #[error("invalid SDP text encoding")]
    SdpEncoding,
    #[context]
    #[error("cannot encode Stream Doctor report")]
    DoctorJson,
    #[context]
    #[error("cannot encode dependency graph")]
    DependencyJson,

    #[error("empty {0} input")]
    EmptyInput(&'static str),
    #[error("truncated {format} header (need {needed} bytes, got {available})")]
    ShortHeader {
        format: &'static str,
        needed: usize,
        available: usize,
    },
    #[error("invalid {0} magic")]
    InvalidMagic(&'static str),
    #[error("invalid FLV DataOffset {offset} for {bytes} bytes")]
    FlvDataOffset { offset: usize, bytes: usize },
    #[error("no NAL units found in {bytes} bytes of Annex-B input")]
    MissingNalUnits { bytes: usize },

    #[error("invalid byte or frame range: {0}")]
    InvalidRange(String),

    #[error("invalid filter expression: {0}")]
    FilterSyntax(String),

    #[error("inspection unavailable: {0}")]
    InspectionUnavailable(String),
}

pub type AnalyzerResult<T> = Result<T, AnalyzerError>;

impl Diagnostic for AnalyzerError {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Cancelled => reason!("analyzer.cancelled"),
            Self::Io(error) => return error.diagnostic(),
            Self::Mp4(error) => return error.diagnostic(),
            Self::RecordingRuntime(_) => reason!("analyzer.runtime"),
            Self::LocalHls(source) | Self::LocalDash(source) => source
                .context()
                .reason()
                .cloned()
                .unwrap_or_else(|| reason!("analyzer.recording")),
            Self::UnsupportedFormat(_) => reason!("analyzer.unsupported_format"),
            Self::FlvHeader(source) => source
                .context()
                .reason()
                .cloned()
                .unwrap_or_else(|| reason!("flv.header")),
            Self::FlvTag(source) => source
                .context()
                .reason()
                .cloned()
                .unwrap_or_else(|| reason!("flv.tag")),
            Self::AdtsHeader(source) => source
                .context()
                .reason()
                .cloned()
                .unwrap_or_else(|| reason!("aac.header")),
            Self::IvfHeader(error) => return error.diagnostic(),
            Self::SdpEncoding(source) => source
                .context()
                .reason()
                .cloned()
                .unwrap_or_else(|| reason!("sdp.invalid_utf8")),
            Self::DoctorJson(source) => source
                .context()
                .reason()
                .cloned()
                .unwrap_or_else(|| reason!("analyzer.doctor_json")),
            Self::DependencyJson(source) => source
                .context()
                .reason()
                .cloned()
                .unwrap_or_else(|| reason!("analyzer.dependency_json")),
            Self::EmptyInput(format) => reason!("analyzer.empty", format = *format),
            Self::ShortHeader {
                format,
                needed,
                available,
            } => reason!(
                "analyzer.short_header",
                format = *format,
                needed = *needed,
                available = *available
            ),
            Self::InvalidMagic(format) => reason!("analyzer.invalid_magic", format = *format),
            Self::FlvDataOffset { offset, bytes } => {
                reason!("flv.header_offset", offset = *offset, bytes = *bytes)
            }
            Self::MissingNalUnits { bytes } => reason!("annexb.missing_units", bytes = *bytes),
            Self::InvalidRange(_) => reason!("analyzer.invalid_range"),
            Self::FilterSyntax(_) => reason!("analyzer.filter"),
            Self::InspectionUnavailable(_) => reason!("analyzer.inspection"),
        })
    }
}

impl AnalyzerError {
    /// Render operator guidance separately from untrusted file and peer text.
    pub fn public_message(&self) -> String {
        let report =
            DiagnosticReport::capture(self).with_fallback(self.diagnostic_or("analyzer.failed"));
        match self {
            Self::Io(_) => format!("file operation failed ({report})"),
            Self::Mp4(_) => format!("ISO BMFF operation failed ({report})"),
            Self::FilterSyntax(_) => format!("invalid filter expression ({report})"),
            _ => format!("{self} ({report})"),
        }
    }
}

fn recording_hint(source: &ContextError) -> &'static str {
    match source.context().reason().map(Reason::code) {
        Some("hls.missing_end_list") => "missing EXT-X-ENDLIST, open the live URL instead",
        Some("dash.dynamic_recording") => "a dynamic MPD requires a live URL",
        Some("recording.external") => "local manifests require local files",
        Some("recording.outside_root") => "resource is outside the selected manifest directory",
        Some("recording.invalid_uri") => "invalid local file URI",
        Some("recording.not_file") => "expected a regular file",
        Some("recording.cycle") => "cyclic or repeated local playlist",
        Some("recording.range") => "byte range exceeds the local resource",
        Some("recording.empty") => "empty local resource",
        Some("recording.byte_limit") => "recording exceeds the local byte limit",
        Some("io.not_found") => "cannot open a referenced resource",
        Some("io.permission_denied") => "permission denied opening a referenced resource",
        _ => "check the manifest and its media resources",
    }
}
