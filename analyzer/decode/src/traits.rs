use analyzer_core::{AnalysisSession, FrameId};

use crate::{
    errors::{DecodeResult, VideoError},
    frame::{DecodedAudioChunk, DecodedVideoFrame},
};

/// 3-state decode outcome driving Zone 3 Canvas visual feedback.
#[derive(Debug, Clone)]
pub enum DecodeState {
    Ready(DecodedVideoFrame),
    CorruptedBestEffort {
        frame: DecodedVideoFrame,
        reason: VideoError,
    },
    Undecodable {
        missing_prereq: VideoError,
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

pub trait AudioDecoder {
    fn decode_audio(
        &mut self,
        session: &AnalysisSession,
        frame_id: FrameId,
    ) -> DecodeResult<DecodedAudioChunk>;
}
