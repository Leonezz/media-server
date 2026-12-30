use std::sync::Arc;

use analyzer_core::FrameId;
use thiserror::Error;
use yams_diagnostics::{ContextError, Diagnostic, Reason, frame, reason};

/// A decoder can fail while replaying a prerequisite or draining a later
/// output. Keep the actual failure separate from the requested seek target.
#[derive(Debug, Clone, Error)]
#[error("Frame #{} · {stage} · {summary}", .frame.0)]
pub struct FrameError {
    summary: String,
    frame: FrameId,
    stage: &'static str,
    #[source]
    source: Arc<ContextError>,
}

impl FrameError {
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

// Compare what can be observed on a decoded frame, independent of which
// replay allocated the cause.
impl PartialEq for FrameError {
    fn eq(&self, other: &Self) -> bool {
        self.frame == other.frame
            && self.stage == other.stage
            && self.summary == other.summary
            && self.source.context().reason() == other.source.context().reason()
    }
}

impl Eq for FrameError {}

impl Diagnostic for FrameError {
    fn diagnostic(&self) -> Option<Reason> {
        self.source.diagnostic()
    }
}

/// An optional inspection may fail on an earlier reference. Preserve that
/// frame and its typed cause when the preview is cached or probed again.
#[derive(Debug, Clone, Error, PartialEq, Eq)]
#[error(transparent)]
pub struct BlockError(Arc<FrameError>);

impl From<BlockError> for FrameError {
    fn from(error: BlockError) -> Self {
        Arc::unwrap_or_clone(error.0)
    }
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
        Self(Arc::new(FrameError::new(
            frame,
            stage,
            summary.into(),
            ContextError::with_frame(source, context),
        )))
    }

    pub fn frame_id(&self) -> FrameId {
        self.0.frame_id()
    }

    pub fn stage(&self) -> &'static str {
        self.0.stage()
    }
}

impl Diagnostic for BlockError {
    fn diagnostic(&self) -> Option<Reason> {
        self.0.diagnostic()
    }
}

#[derive(Debug, Error)]
pub enum PredictionError {
    #[error("Prediction request cancelled")]
    Cancelled,
    #[error("{0}")]
    Evidence(#[from] crate::regions::EvidenceError),
    #[error("{0}")]
    Blocks(#[from] BlockError),
    #[error("{0}")]
    Unavailable(&'static str),
    #[error("{0}")]
    Replay(#[from] FrameError),
}

impl From<&'static str> for PredictionError {
    fn from(reason: &'static str) -> Self {
        Self::Unavailable(reason)
    }
}

#[derive(Debug, Error)]
pub enum DecodeError {
    #[error("Audio decoding cancelled")]
    Cancelled,

    #[error("frame not found: #{0}")]
    FrameNotFound(u32),

    #[error("unsupported track kind for operation: {0}")]
    UnsupportedTrack(#[source] FrameError),

    #[error("decoder failed: {0}")]
    DecoderFailed(#[source] FrameError),
}

impl Diagnostic for DecodeError {
    fn diagnostic(&self) -> Option<Reason> {
        match self {
            Self::Cancelled => Some(reason!("audio.cancelled")),
            Self::FrameNotFound(id) => Some(reason!("audio.frame_not_found", frame_id = *id)),
            Self::UnsupportedTrack(error) | Self::DecoderFailed(error) => error.diagnostic(),
        }
    }
}

pub type DecodeResult<T> = Result<T, DecodeError>;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::PlaneError;
    use yams_diagnostics::{DiagnosticReport, find_source};

    #[test]
    fn optional_inspections_retain_the_same_frame_context_across_replays() {
        let error = |depth| {
            BlockError::new(
                FrameId(37),
                "probe",
                "Invalid sample depth",
                PlaneError::Depth(depth),
            )
        };
        let first = error(2);
        assert_eq!(first, error(2));
        assert_ne!(first, error(4));
        assert_eq!(first.frame_id(), FrameId(37));
        assert_eq!(first.stage(), "probe");
        assert!(matches!(
            find_source::<PlaneError>(&first),
            Some(PlaneError::Depth(2))
        ));
        let report = DiagnosticReport::capture(&first);
        assert_eq!(report.code(), "video.plane_depth");
        assert_eq!(report.frames()[0].operation(), "decode.blocks");
    }
}
