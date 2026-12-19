use std::{fmt, sync::Arc};

use analyzer_core::{AnalyzerError, CodecKind, FrameId, MediaFrame, ReferenceError};
use thiserror::Error;
use yams_diagnostics::{
    ContextError, Diagnostic, Reason, find_source, frame, reason, with_context,
};

/// A decoder can fail while replaying a prerequisite or draining a later
/// output. Keep the actual failure separate from the requested seek target.
#[derive(Debug, Clone, Error)]
#[error("Frame #{} · {stage} · {}", .frame.0, self.detail())]
pub struct VideoError {
    frame: FrameId,
    stage: &'static str,
    #[source]
    source: Arc<ContextError>,
}

impl VideoError {
    pub fn frame_id(&self) -> FrameId {
        self.frame
    }

    pub fn stage(&self) -> &'static str {
        self.stage
    }

    fn detail(&self) -> &dyn fmt::Display {
        // Only the local, reviewed projection is suitable for the UI.
        match find_source::<VideoIssue>(self) {
            Some(VideoIssue::Index(source)) => match find_source::<ReferenceError>(source) {
                Some(error) => error,
                None => &"Video reference index unavailable",
            },
            Some(VideoIssue::HevcBlocks(source)) => {
                match find_source::<crate::hevc::HevcBlockError>(source) {
                    Some(error) => error,
                    None => &"Invalid HEVC block data",
                }
            }
            Some(issue) => issue,
            None => &"Video decoding failed",
        }
    }

    #[track_caller]
    pub(crate) fn damaged(frame: &MediaFrame) -> Self {
        if frame.is_corrupted {
            VideoIssue::Corrupted.at(frame.id, "preview")
        } else {
            VideoIssue::Propagated(frame.gop_index).at(frame.id, "preview")
        }
    }
}

impl Diagnostic for VideoError {
    fn diagnostic(&self) -> Option<Reason> {
        self.source.diagnostic()
    }
}

#[with_context]
#[derive(Debug, Error)]
pub(crate) enum VideoIssue {
    #[error("{0}")]
    Invalid(&'static str),
    #[error("Video seek cancelled")]
    Cancelled,
    #[error("Corrupted frame decoded best-effort")]
    Corrupted,
    #[error("Error propagated from a damaged reference in GOP #{0}")]
    Propagated(u32),
    #[error("No picture decoder for {codec} {kind}. Bitstream inspection is available.")]
    Unsupported { codec: String, kind: &'static str },
    #[context(from = AnalyzerError, diagnostic)]
    #[error("Video sample data unavailable")]
    Data,
    #[context(from = ReferenceError, diagnostic)]
    #[error("Video reference index unavailable")]
    Index,
    #[context(from = openh264::Error)]
    #[error("Cannot initialize OpenH264")]
    OpenH264Init,
    #[context(from = std::num::TryFromIntError)]
    #[error("AVC access unit exceeds the decoder input limit")]
    InputLimit,
    #[context(from = std::collections::TryReserveError)]
    #[error("AVC preview allocation failed")]
    Allocation,
    #[error("OpenH264 {summary} ({status:#x})")]
    OpenH264 { status: i32, summary: &'static str },
    #[context(from = rusty_h265::Error)]
    #[error("{}", hevc_failure(.0).1)]
    Hevc,
    #[context]
    #[error("Invalid HEVC block data")]
    HevcBlocks,
    #[error("Missing CTU at raster address {0} (incomplete picture)")]
    MissingCtu(u32),
}

impl VideoIssue {
    pub(crate) fn unsupported(frame: &MediaFrame) -> Self {
        let codec = match &frame.codec {
            CodecKind::Unknown(_) => "unknown codec",
            known => known.short_name(),
        };
        Self::Unsupported {
            codec: codec.to_owned(),
            kind: frame.kind.short_badge(),
        }
    }

    #[track_caller]
    pub(crate) fn at(self, frame: FrameId, stage: &'static str) -> VideoError {
        let context =
            frame!("decode.video", frame_id = frame.0, stage).with_reason(self.diagnostic());
        VideoError {
            frame,
            stage,
            source: Arc::new(ContextError::with_frame(self, context)),
        }
    }
}

impl From<&'static str> for VideoIssue {
    fn from(summary: &'static str) -> Self {
        Self::Invalid(summary)
    }
}

impl Diagnostic for VideoIssue {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Invalid(_) => reason!("video.invalid"),
            Self::Cancelled => reason!("video.cancelled"),
            Self::Corrupted => reason!("video.corrupted"),
            Self::Propagated(gop) => reason!("video.propagated", gop = *gop),
            Self::Unsupported { .. } => reason!("video.unsupported"),
            Self::Data(source) => source.diagnostic_or("video.data"),
            Self::Index(source) => source.diagnostic_or("video.index"),
            Self::OpenH264Init(source) => match find_source::<openh264::Error>(source) {
                Some(error) => reason!("avc.decoder_init", native = error.native_code()),
                None => reason!("avc.decoder_init"),
            },
            Self::InputLimit(_) => reason!("avc.input_limit"),
            Self::Allocation(_) => reason!("avc.allocation"),
            Self::OpenH264 { status, .. } => reason!("avc.decoder_status", status = *status),
            Self::Hevc(source) => reason!(hevc_failure(source).0),
            Self::HevcBlocks(source) => source.diagnostic_or("hevc.blocks"),
            Self::MissingCtu(address) => reason!("hevc.missing_ctu", address = *address),
        })
    }
}

fn hevc_failure(source: &ContextError) -> (&'static str, &'static str) {
    use rusty_h265::Error;
    match find_source::<Error>(source) {
        Some(Error::InvalidData(_)) => ("hevc.invalid_data", "Invalid HEVC picture data"),
        Some(Error::Unsupported(_)) => ("hevc.unsupported", "Unsupported HEVC feature"),
        Some(Error::Unimplemented(_)) => ("hevc.unimplemented", "HEVC feature not implemented"),
        Some(Error::Again) => ("hevc.more_input", "HEVC decoder needs more input"),
        Some(Error::Eof) => ("hevc.eof", "HEVC decoder reached end of stream"),
        _ => ("hevc.decoder", "HEVC picture reconstruction failed"),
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
    pub(crate) fn new(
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
#[error("Frame #{} · {stage} · {}", .frame.0, self.detail())]
pub struct AudioError {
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

    fn detail(&self) -> &dyn fmt::Display {
        match find_source::<AudioIssue>(self) {
            Some(issue) => issue,
            None => &"Audio decoding failed",
        }
    }
}

impl Diagnostic for AudioError {
    fn diagnostic(&self) -> Option<Reason> {
        self.source.diagnostic()
    }
}

#[with_context]
#[derive(Debug, Error)]
pub(crate) enum AudioIssue {
    #[error("{0}")]
    Unsupported(&'static str),
    #[error("Damaged or empty audio packet")]
    Damaged,
    #[error("Missing audio sequence header")]
    MissingHeader,
    #[error("Invalid audio sequence header (frame #{0})")]
    InvalidHeader(u32),
    #[error("ADTS payload does not match its header")]
    AdtsRange,
    #[error("Missing AAC channel data")]
    MissingChannels,
    #[error("Invalid PCM returned by AAC decoder")]
    InvalidPcm,
    #[error("Coded frame exceeds the Opus size limit")]
    FrameLimit(usize),
    #[error("Decoded Opus duration does not match the packet")]
    Duration { expected: usize, actual: usize },
    #[context(from = AnalyzerError, diagnostic)]
    #[error("Audio sample data unavailable")]
    Data,
    #[context]
    #[error("Invalid ADTS frame")]
    Adts,
    #[context]
    #[error("Invalid AAC sequence header")]
    AacHeader,
    #[context]
    #[error("Unsupported AAC object type")]
    ObjectType,
    #[context(from = codec_opus::errors::OpusCodecError, diagnostic)]
    #[error("Invalid Opus packet")]
    OpusPacket,
    #[context]
    #[error("Invalid Opus sequence header")]
    OpusHeader,
    #[context(from = symphonia_core::errors::Error)]
    #[error("Cannot open AAC-LC (mono/stereo) · {}", aac_failure(.0).1)]
    AacInit,
    #[context]
    #[error("{}", aac_failure(.0).1)]
    AacBackend,
    #[context]
    #[error("Opus decoder failed")]
    OpusBackend,
}

impl AudioIssue {
    pub(crate) fn opus_reason(error: &::opus::Error) -> Reason {
        reason!("opus.decoder", status = error.code() as i32)
    }

    #[track_caller]
    pub(crate) fn at(self, frame: &MediaFrame, stage: &'static str) -> DecodeError {
        let context = frame!(
            "decode.audio",
            frame_id = frame.id.0,
            track_id = frame.track_id.0,
            stage,
            pts_ms = frame.pts_ms,
            offset = frame.payload_range.start,
            bytes = frame.payload_range.len()
        )
        .with_reason(self.diagnostic());
        let wrap = match self {
            Self::Unsupported(_) | Self::ObjectType(_) => DecodeError::UnsupportedTrack,
            _ => DecodeError::DecoderFailed,
        };
        wrap(AudioError {
            frame: frame.id,
            stage,
            source: ContextError::with_frame(self, context),
        })
    }
}

impl Diagnostic for AudioIssue {
    fn diagnostic(&self) -> Option<Reason> {
        Some(match self {
            Self::Unsupported(_) => reason!("audio.unsupported"),
            Self::Damaged => reason!("audio.damaged"),
            Self::MissingHeader => reason!("audio.missing_header"),
            Self::InvalidHeader(id) => reason!("audio.invalid_header", header_id = *id),
            Self::AdtsRange => reason!("aac.adts_range"),
            Self::MissingChannels => reason!("aac.missing_channels"),
            Self::InvalidPcm => reason!("aac.invalid_pcm"),
            Self::FrameLimit(bytes) => reason!("opus.frame_length", bytes = *bytes),
            Self::Duration { expected, actual } => reason!(
                "opus.decoded_duration",
                expected_samples = *expected,
                actual_samples = *actual
            ),
            Self::Data(source) => source.diagnostic_or("audio.data"),
            Self::Adts(source) => source.diagnostic_or("aac.adts"),
            Self::AacHeader(source) => source.diagnostic_or("aac.header"),
            Self::ObjectType(source) => source.diagnostic_or("aac.object_type"),
            Self::OpusPacket(source) => source.diagnostic_or("opus.packet"),
            Self::OpusHeader(source) => source.diagnostic_or("opus.header"),
            Self::AacInit(source) | Self::AacBackend(source) => aac_failure(source).0,
            Self::OpusBackend(source) => source.diagnostic_or("opus.decoder"),
        })
    }
}

fn aac_failure(source: &ContextError) -> (Reason, &'static str) {
    use symphonia_core::errors::Error;
    match find_source::<Error>(source) {
        Some(Error::IoError(error)) => (error.diagnostic_or("aac.io"), "Cannot read AAC data"),
        Some(Error::DecodeError(_)) => (reason!("aac.invalid_data"), "Invalid AAC data"),
        Some(Error::Unsupported(_)) => (reason!("aac.unsupported"), "Unsupported AAC feature"),
        Some(Error::LimitError(_)) => (reason!("aac.limit"), "AAC decoder limit exceeded"),
        Some(Error::ResetRequired) => (reason!("aac.reset"), "AAC decoder needs a reset"),
        _ => (reason!("aac.decoder"), "AAC decoder failed"),
    }
}

pub type DecodeResult<T> = Result<T, DecodeError>;

#[cfg(test)]
mod tests {
    use super::*;
    use yams_diagnostics::DiagnosticReport;

    #[test]
    fn hevc_replay_keeps_the_backend_cause_and_projects_only_its_category() {
        let error = VideoIssue::from(rusty_h265::Error::unsupported("private-feature"))
            .at(FrameId(9), "hevc.decode");
        let replay = PredictionError::from(error.clone());
        assert!(matches!(
            find_source::<rusty_h265::Error>(&replay),
            Some(rusty_h265::Error::Unsupported(message)) if message == "private-feature"
        ));
        let report = DiagnosticReport::capture(&replay);
        assert_eq!(report.code(), "hevc.unsupported");
        assert_eq!(report, DiagnosticReport::capture(&error));
        assert!(replay.to_string().contains("Unsupported HEVC feature"));
        assert!(!format!("{replay} {replay:?} {report}").contains("private-feature"));
    }
}
