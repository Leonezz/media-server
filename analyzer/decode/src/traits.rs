use analyzer_core::{AnalysisSession, FrameId};

use crate::{
    errors::DecodeResult,
    frame::{DecodedAudioChunk, DecodedVideoFrame},
};

/// 3-state decode outcome driving Zone 3 Canvas visual feedback.
#[derive(Debug, Clone)]
pub enum DecodeState {
    Ready(DecodedVideoFrame),
    CorruptedBestEffort {
        frame: DecodedVideoFrame,
        reason: String,
    },
    Undecodable {
        missing_prereq: String,
        nearest_keyframe: Option<FrameId>,
    },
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
