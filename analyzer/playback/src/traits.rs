use analyzer_core::{AnalysisSession, FrameId};

use crate::{
    errors::{DecodeResult, FrameError},
    frame::{DecodedAudioChunk, DecodedVideoFrame},
};

/// 3-state decode outcome driving Zone 3 Canvas visual feedback.
#[derive(Debug, Clone)]
pub enum DecodeState {
    Ready(DecodedVideoFrame),
    CorruptedBestEffort {
        frame: DecodedVideoFrame,
        reason: FrameError,
    },
    Undecodable {
        missing_prereq: FrameError,
        nearest_keyframe: Option<FrameId>,
    },
}

impl DecodeState {
    pub fn frame(&self) -> Option<&DecodedVideoFrame> {
        match self {
            Self::Ready(frame) | Self::CorruptedBestEffort { frame, .. } => Some(frame),
            Self::Undecodable { .. } => None,
        }
    }
}

pub trait VideoDecoder {
    fn decode_frame(&mut self, session: &AnalysisSession, frame_id: FrameId) -> DecodeState;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioPurpose {
    /// No probe allocation for the timeline, listening or context windows.
    Pcm,
    /// Require the complete coded signal, without allocating analysis evidence.
    Verify,
    /// Retain evidence for this single selected access unit.
    Analysis,
}

pub trait AudioDecoder {
    fn decode_request(
        &mut self,
        session: &AnalysisSession,
        frame_id: FrameId,
        purpose: AudioPurpose,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> DecodeResult<DecodedAudioChunk>;

    fn decode_audio(
        &mut self,
        session: &AnalysisSession,
        frame_id: FrameId,
    ) -> DecodeResult<DecodedAudioChunk> {
        self.decode_request(session, frame_id, AudioPurpose::Analysis, &mut || false)
    }
}

/// A decoder dedicated to monitoring. Its return type cannot enter
/// measurement, spectrum analysis, coverage checks or PCM export.
pub trait AudioPlayout: Send {
    fn play_packet(
        &mut self,
        session: &AnalysisSession,
        frame: FrameId,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> DecodeResult<crate::PlayoutChunk>;
}
