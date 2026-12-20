use std::sync::Arc;

use analyzer_core::FrameId;
use thiserror::Error;
use yams_diagnostics::{ContextError, Diagnostic, Reason, frame, reason};

/// A decoder can fail while replaying a prerequisite or draining a later
/// output. Keep the actual failure separate from the requested seek target.
#[derive(Debug, Clone, Error)]
#[error("Frame #{} · {stage} · {summary}", .frame.0)]
pub struct VideoError {
    summary: String,
    frame: FrameId,
    stage: &'static str,
    #[source]
    source: Arc<ContextError>,
}

impl VideoError {
    pub fn summary(&self) -> &str {
        &self.summary
    }

    pub fn frame_id(&self) -> FrameId {
        self.frame
    }

    pub fn stage(&self) -> &'static str {
        self.stage
    }

    /// The summary is reviewed UI text. Retain the typed backend error for diagnostics.
    pub fn new(frame: FrameId, stage: &'static str, summary: String, source: ContextError) -> Self {
        Self {
            frame,
            stage,
            summary,
            source: Arc::new(source),
        }
    }
}

impl Diagnostic for VideoError {
    fn diagnostic(&self) -> Option<Reason> {
        self.source.diagnostic()
    }
}

/// An optional inspection may fail on an earlier reference. Preserve that
/// frame and its typed cause when the preview is cached or probed again.
#[derive(Debug, Clone, Error)]
#[error("Frame #{} · {stage} · {summary}", .frame.0)]
pub struct BlockError {
    frame: FrameId,
    stage: &'static str,
    summary: &'static str,
    #[source]
    source: Arc<ContextError>,
}

impl BlockError {
    #[track_caller]
    pub fn new(
        frame: FrameId,
        stage: &'static str,
        summary: &'static str,
        source: impl std::error::Error + Diagnostic + Send + Sync + 'static,
    ) -> Self {
        let context =
            frame!("decode.blocks", frame_id = frame.0, stage).with_reason(source.diagnostic());
        Self {
            frame,
            stage,
            summary,
            source: Arc::new(ContextError::with_frame(source, context)),
        }
    }

    pub fn frame_id(&self) -> FrameId {
        self.frame
    }

    pub fn stage(&self) -> &'static str {
        self.stage
    }
}

impl Diagnostic for BlockError {
    fn diagnostic(&self) -> Option<Reason> {
        self.source.diagnostic()
    }
}

// Compare what can be observed on a decoded frame, independent of which
// replay allocated the cause.
impl PartialEq for BlockError {
    fn eq(&self, other: &Self) -> bool {
        self.frame == other.frame
            && self.stage == other.stage
            && self.summary == other.summary
            && self.source.context().reason() == other.source.context().reason()
    }
}

impl Eq for BlockError {}

#[derive(Debug, Error)]
pub enum PredictionError {
    #[error("{0}")]
    Blocks(#[from] BlockError),
    #[error("{0}")]
    Unavailable(&'static str),
    #[error("{0}")]
    Replay(#[from] VideoError),
}

impl From<&'static str> for PredictionError {
    fn from(reason: &'static str) -> Self {
        Self::Unavailable(reason)
    }
}

#[derive(Debug, Error)]
pub enum DecodeError {
    #[error("frame not found: #{0}")]
    FrameNotFound(u32),

    #[error("unsupported track kind for operation: {0}")]
    UnsupportedTrack(#[source] AudioError),

    #[error("decoder failed: {0}")]
    DecoderFailed(#[source] AudioError),
}

impl Diagnostic for DecodeError {
    fn diagnostic(&self) -> Option<Reason> {
        match self {
            Self::FrameNotFound(id) => Some(reason!("audio.frame_not_found", frame_id = *id)),
            Self::UnsupportedTrack(error) | Self::DecoderFailed(error) => error.diagnostic(),
        }
    }
}

/// Retain the selected sample and the reviewed explanation across the worker/UI boundary.
#[derive(Debug, Error)]
#[error("Frame #{} · {stage} · {summary}", .frame.0)]
pub struct AudioError {
    summary: String,
    frame: FrameId,
    stage: &'static str,
    #[source]
    source: ContextError,
}

impl AudioError {
    pub fn frame_id(&self) -> FrameId {
        self.frame
    }

    pub fn stage(&self) -> &'static str {
        self.stage
    }

    /// The summary is reviewed UI text. Retain the typed backend error for diagnostics.
    pub fn new(frame: FrameId, stage: &'static str, summary: String, source: ContextError) -> Self {
        Self {
            frame,
            stage,
            summary,
            source,
        }
    }
}

impl Diagnostic for AudioError {
    fn diagnostic(&self) -> Option<Reason> {
        self.source.diagnostic()
    }
}

pub type DecodeResult<T> = Result<T, DecodeError>;
