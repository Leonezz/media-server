use std::io;

use thiserror::Error;
use yams_diagnostics::{
    ContextError, Diagnostic, DiagnosticReport, Reason, SourceLocation, reason, with_context,
};

/// Unified error type for `analyzer-core` stream ingestion, inspection, filtering, and export.
#[with_context]
#[derive(Debug, Error)]
pub enum AnalyzerError {
    #[error("Indexing cancelled")]
    Cancelled,
    #[error("io error: {0}")]
    Io(#[from] io::Error),

    #[context]
    #[error("failed to read recording")]
    RecordingIo,
    #[context]
    #[error("failed to save export")]
    ExportIo,
    #[error("Choose a destination other than an open recording")]
    ProtectedRecording,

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

    #[context]
    #[error("could not index a recorded media sample")]
    RecordingSample,
    #[error(
        "sample outside its ISO BMFF box (packet {packet}, offset {offset}, size {size}, available {available})"
    )]
    SampleRange {
        packet: u32,
        offset: u64,
        size: u32,
        available: usize,
    },
    #[error("missing or inconsistent MP4 source box for track {track_id}")]
    InvalidSampleSource { track_id: u32, init: u32 },
    #[error("sample codec differs from MP4 track {track_id}")]
    SampleCodecMismatch { track_id: u32, init: u32 },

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
    IvfHeader(#[from] ivf_formats::IvfHeaderError),
    #[context]
    #[error("invalid SDP text encoding")]
    SdpEncoding,
    #[context]
    #[error("cannot encode Stream Doctor report")]
    DoctorJson,
    #[context(from = crate::dependencies::DependencyError, diagnostic)]
    #[error("cannot export dependency graph")]
    Dependency,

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
    #[error(
        "MP4 tracks #{first} and #{second} have the same kind. Choose one track of each kind to include"
    )]
    AmbiguousMp4Tracks { first: u32, second: u32 },
    #[error("Select at least one MP4 audio or video track with samples in the range")]
    InvalidMp4Selection,

    #[error("invalid filter expression at byte {offset}: {source}")]
    FilterSyntax {
        offset: usize,
        origin: SourceLocation,
        #[source]
        source: crate::filter::FilterError,
    },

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
            Self::RecordingSample(source) => source.diagnostic_or("recording.sample"),
            Self::SampleRange {
                packet,
                offset,
                size,
                available,
            } => reason!(
                "mp4.sample_range",
                packet = *packet,
                offset = *offset,
                size = *size,
                available = *available
            ),
            Self::InvalidSampleSource { track_id, init } => {
                reason!("mp4.sample_source", track_id = *track_id, init = *init)
            }
            Self::SampleCodecMismatch { track_id, init } => {
                reason!("mp4.sample_codec", track_id = *track_id, init = *init)
            }
            Self::RecordingIo(source) => source.diagnostic_or("recording.io"),
            Self::ExportIo(source) => source.diagnostic_or("export.io"),
            Self::ProtectedRecording => reason!("export.protected_recording"),
            Self::RecordingRuntime(_) => reason!("analyzer.runtime"),
            Self::LocalHls(source) | Self::LocalDash(source) => {
                source.diagnostic_or("analyzer.recording")
            }
            Self::UnsupportedFormat(_) => reason!("analyzer.unsupported_format"),
            Self::FlvHeader(source) => source.diagnostic_or("flv.header"),
            Self::FlvTag(source) => source.diagnostic_or("flv.tag"),
            Self::AdtsHeader(source) => source.diagnostic_or("aac.header"),
            Self::IvfHeader(error) => return error.diagnostic(),
            Self::SdpEncoding(source) => source.diagnostic_or("sdp.invalid_utf8"),
            Self::DoctorJson(source) => source.diagnostic_or("analyzer.doctor_json"),
            Self::Dependency(source) => source.diagnostic_or("analyzer.dependency"),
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
            Self::AmbiguousMp4Tracks { first, second } => reason!(
                "analyzer.ambiguous_mp4_tracks",
                first = *first,
                second = *second
            ),
            Self::InvalidMp4Selection => reason!("analyzer.invalid_mp4_selection"),
            Self::FilterSyntax {
                offset,
                origin,
                source,
            } => reason!("analyzer.filter", offset = *offset, kind = source.label())
                .with_origin(*origin),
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
            Self::FilterSyntax { .. } => format!("invalid filter expression ({report})"),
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
