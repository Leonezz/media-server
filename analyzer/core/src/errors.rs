use std::io;

use thiserror::Error;

/// Unified error type for `analyzer-core` stream ingestion, inspection, filtering, and export.
#[derive(Debug, Error)]
pub enum AnalyzerError {
    #[error("Indexing cancelled")]
    Cancelled,
    #[error("io error: {0}")]
    Io(#[from] io::Error),

    #[error("ISO BMFF: {0}")]
    Mp4(#[from] mp4_adapter::errors::Mp4AdapterError),

    #[error("unsupported or unrecognized input format: {0}")]
    UnsupportedFormat(String),

    #[error("failed to parse {context}: {detail}")]
    ParseFailed { context: String, detail: String },

    #[error("invalid byte or frame range: {0}")]
    InvalidRange(String),

    #[error("invalid filter expression: {0}")]
    FilterSyntax(String),

    #[error("inspection unavailable: {0}")]
    InspectionUnavailable(String),
}

pub type AnalyzerResult<T> = Result<T, AnalyzerError>;
