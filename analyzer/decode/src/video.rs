use analyzer_core::{AnalysisSession, CodecKind, FrameId, FrameKind, TrackKind};

use crate::{DecodeState, VideoDecoder, avc::AvcDecoder, hevc::HevcDecoder};

/// Upper bound on track records in a cold reference scan or sample trace,
/// including intervening configuration, metadata and decoder read-ahead.
pub const MAX_ANALYSIS_RECORDS: usize = 512;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum DecodePurpose {
    Thumbnail,
    Preview,
    Analysis,
}

/// One prediction context per codec, owned by a single decode worker.
#[derive(Default)]
pub struct HybridVideoDecoder {
    pub(crate) avc: AvcDecoder,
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
        self.decode(
            session,
            frame_id,
            DecodePurpose::Preview,
            None,
            cancelled,
            &mut None,
        )
    }

    /// Only a deterministic failure while replaying a *prerequisite* from
    /// scratch can stop subsequent cold seeks from this exact start. Failure
    /// to emit the target itself (or build its block map) is insufficient.
    pub fn decode_for_scan(
        &mut self,
        session: &AnalysisSession,
        frame_id: FrameId,
        mut cancelled: impl FnMut() -> bool,
    ) -> (DecodeState, Option<FrameId>) {
        let mut blocked = None;
        let mut stopped = false;
        let state = self.decode(
            session,
            frame_id,
            DecodePurpose::Analysis,
            None,
            || {
                stopped |= cancelled();
                stopped
            },
            &mut blocked,
        );
        (state, blocked.filter(|_| !stopped))
    }

    /// Thumbnails share the reconstruction path but never need a block map.
    pub fn decode_thumbnail(
        &mut self,
        session: &AnalysisSession,
        frame_id: FrameId,
        cancelled: impl FnMut() -> bool,
    ) -> DecodeState {
        self.decode(
            session,
            frame_id,
            DecodePurpose::Thumbnail,
            None,
            cancelled,
            &mut None,
        )
    }

    pub(crate) fn decode(
        &mut self,
        session: &AnalysisSession,
        frame_id: FrameId,
        purpose: DecodePurpose,
        capture: Option<&mut crate::prediction::Capture>,
        cancelled: impl FnMut() -> bool,
        blocked: &mut Option<FrameId>,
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
            self.hevc.decode(
                session,
                frame,
                purpose != DecodePurpose::Thumbnail,
                capture,
                cancelled,
                blocked,
            )
        } else {
            self.avc
                .decode(session, frame, purpose, capture, cancelled, blocked)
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
