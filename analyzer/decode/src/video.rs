use analyzer_core::{AnalysisSession, CodecKind, FrameId, FrameKind, TrackKind};

use crate::{DecodeState, VideoDecoder, hevc::HevcDecoder, openh264_backend::OpenH264Decoder};

/// One prediction context per codec, owned by a single decode worker.
#[derive(Default)]
pub struct HybridVideoDecoder {
    h264: OpenH264Decoder,
    hevc: HevcDecoder,
}

impl HybridVideoDecoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// The caller can supersede a seek between access units, including midway
    /// through replaying a long GOP. A partial replay never advances the cursor.
    pub fn decode_cancellable(
        &mut self,
        session: &AnalysisSession,
        frame_id: FrameId,
        cancelled: impl FnMut() -> bool,
    ) -> DecodeState {
        self.decode(session, frame_id, true, cancelled)
    }

    /// Thumbnails share the reconstruction path but never need a block map.
    pub fn decode_thumbnail(
        &mut self,
        session: &AnalysisSession,
        frame_id: FrameId,
        cancelled: impl FnMut() -> bool,
    ) -> DecodeState {
        self.decode(session, frame_id, false, cancelled)
    }

    fn decode(
        &mut self,
        session: &AnalysisSession,
        frame_id: FrameId,
        inspect_blocks: bool,
        cancelled: impl FnMut() -> bool,
    ) -> DecodeState {
        let Some(frame) = session.frame(frame_id) else {
            return DecodeState::Undecodable {
                missing_prereq: format!("Frame #{} does not exist in session", frame_id.0),
                nearest_keyframe: None,
            };
        };

        let track = session.track(frame.track_id);
        let is_video_track = track.map(|t| t.kind == TrackKind::Video).unwrap_or(false);
        if !is_video_track {
            return DecodeState::Undecodable {
                missing_prereq: format!(
                    "{} frame #{} is not a video frame",
                    frame.kind.short_badge(),
                    frame.index
                ),
                nearest_keyframe: None,
            };
        }

        if !matches!(frame.kind, FrameKind::VideoKey | FrameKind::VideoDelta)
            || !matches!(frame.codec, CodecKind::H264 | CodecKind::Hevc)
        {
            return DecodeState::Undecodable {
                missing_prereq: format!(
                    "No picture decoder for {} {}. Bitstream inspection is available.",
                    frame.codec.short_name(),
                    frame.kind.short_badge()
                ),
                nearest_keyframe: None,
            };
        }

        let decoded = if frame.codec == CodecKind::Hevc {
            self.hevc.decode(session, frame, inspect_blocks, cancelled)
        } else {
            if session
                .issues_for_frame(frame_id)
                .iter()
                .any(|i| i.code == "MISSING_DECODER_CONFIG")
            {
                return DecodeState::Undecodable {
                    missing_prereq: "Missing antecedent Decoder Config / Keyframe (IDR)".to_owned(),
                    nearest_keyframe: None,
                };
            }
            self.h264
                .decode(session, frame_id, inspect_blocks, cancelled)
                .ok_or_else(|| format!("OpenH264 produced no picture for frame #{}.", frame.index))
        };
        match decoded {
            Ok(pixels) if frame.is_corrupted || frame.is_error_propagated => {
                let reason = if frame.is_corrupted {
                    format!(
                        "Corrupted frame #{} decoded best-effort: {}",
                        frame.index, pixels.label
                    )
                } else {
                    format!(
                        "Error-propagated frame #{} in GOP #{} ({})",
                        frame.index,
                        frame.gop_index,
                        frame.codec.short_name()
                    )
                };
                DecodeState::CorruptedBestEffort {
                    frame: pixels,
                    reason,
                }
            }
            Ok(pixels) => DecodeState::Ready(pixels),
            Err(missing_prereq) => DecodeState::Undecodable {
                missing_prereq,
                nearest_keyframe: session
                    .nearest_keyframe_before(frame_id)
                    .filter(|id| *id != frame_id),
            },
        }
    }
}

impl VideoDecoder for HybridVideoDecoder {
    fn decode_frame(&mut self, session: &AnalysisSession, frame_id: FrameId) -> DecodeState {
        self.decode_cancellable(session, frame_id, || false)
    }
}
