use crate::{errors::VideoIssue, prediction::Capture};
use analyzer_core::{
    AnalysisSession, ByteBacking, FrameId, FrameKind, InspectView, MediaFrame, SubUnit, TrackKind,
};
pub(crate) use analyzer_playback::DecodePurpose;
use analyzer_playback::{
    ColorConversion, DecodeState, DecodedVideoFrame, DefaultMatrix, FrameError, PredictionError,
};
use tokio_util::bytes::Bytes;
use wire_codec::{InspectFocus, SyntaxTree};

/// A complete picture owns exactly its indexed payload. A codec may
/// refine the tree and annotate a damaged picture, but cannot substitute
/// another byte domain or extend the record to complete a truncated field.
pub(super) fn inspect_sample(
    session: &AnalysisSession,
    unit: &SubUnit,
    focus: Option<InspectFocus>,
    cancelled: &mut dyn FnMut() -> bool,
    expand: impl FnOnce(
        &Bytes,
        Option<usize>,
        &mut dyn FnMut() -> bool,
    ) -> Result<(SyntaxTree, Option<FrameError>), VideoIssue>,
) -> Result<InspectView, VideoIssue> {
    if cancelled() {
        return Err(VideoIssue::Cancelled);
    }
    let owner = session.frame(unit.frame_id).ok_or("Missing picture")?;
    if session.sub_unit(unit.id) != Some(unit)
        || !owner.sub_units.contains(&unit.id)
        || unit.byte_range != owner.payload_range
    {
        return Err("Mismatched picture unit".into());
    }
    let offset = match focus {
        None => None,
        Some(InspectFocus::Byte(n)) if n < unit.byte_range.len() => Some(n),
        _ => return Err("Invalid picture byte focus".into()),
    };
    let bytes = session.source.slice_bytes(unit.byte_range.clone())?;
    let (tree, diagnostic) = expand(&bytes, offset, cancelled)?;
    if cancelled() {
        return Err(VideoIssue::Cancelled);
    }
    Ok(InspectView::new(
        session,
        unit.inspect_target,
        &unit.label,
        ByteBacking::StreamSlice {
            layer_range: unit.byte_range.clone(),
            outer_range: owner.byte_range.clone(),
        },
        bytes,
        tree,
        diagnostic.map(|error| {
            if error.frame_id() == unit.frame_id {
                error.summary().to_owned()
            } else {
                error.to_string()
            }
        }),
    ))
}

pub(super) fn h26x_color(signal: Option<codec_h26x::VideoSignal>) -> ColorConversion {
    ColorConversion::new(
        signal.map(analyzer_inputs::h26x_signal).unwrap_or_default(),
        DefaultMatrix::Bt709,
    )
}

/// Shared replay contract for the built-in sample probes. Other playback
/// providers can implement VideoBackend directly without a block map.
pub(crate) trait PictureDecoder: Send + Default {
    fn decode(
        &mut self,
        session: &AnalysisSession,
        target: &MediaFrame,
        purpose: DecodePurpose,
        capture: Option<&mut Capture>,
        cancelled: impl FnMut() -> bool,
        blocked: &mut Option<FrameId>,
    ) -> Result<DecodedVideoFrame, FrameError>;

    fn repeat_probe(
        &mut self,
        _session: &AnalysisSession,
        _target: &MediaFrame,
        _expected: &DecodedVideoFrame,
        _capture: &mut Capture,
        _cancelled: impl FnMut() -> bool,
    ) -> Result<bool, PredictionError> {
        Ok(false)
    }

    fn scan_pictures(
        &mut self,
        _session: &AnalysisSession,
        _id: FrameId,
        _cancelled: &mut dyn FnMut() -> bool,
    ) -> Option<analyzer_playback::regions::PictureUses> {
        None
    }

    fn supports_thumbnail(&self, _session: &AnalysisSession, _id: FrameId) -> bool {
        true
    }
}

#[derive(Default)]
pub(crate) struct Decoder<T: PictureDecoder>(pub(crate) T);

impl<T: PictureDecoder> Decoder<T> {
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
                missing_prereq: VideoIssue::Invalid("Frame does not exist in session")
                    .at(frame_id, "select"),
                nearest_keyframe: None,
            };
        };

        let track = session.track(frame.track_id);
        let is_video_track = track.map(|t| t.kind == TrackKind::Video).unwrap_or(false);
        if !is_video_track {
            return DecodeState::Undecodable {
                missing_prereq: VideoIssue::Invalid("Selected frame is not a video frame")
                    .at(frame_id, "select"),
                nearest_keyframe: None,
            };
        }

        if !matches!(frame.kind, FrameKind::VideoKey | FrameKind::VideoDelta) {
            return DecodeState::Undecodable {
                missing_prereq: VideoIssue::unsupported(frame).at(frame_id, "select"),
                nearest_keyframe: None,
            };
        }

        if analyzer_inputs::requires_separate_alpha(session, frame.track_id) {
            return DecodeState::Undecodable {
                missing_prereq: VideoIssue::SeparateAlpha.at(frame_id, "select"),
                nearest_keyframe: None,
            };
        }

        let decoded = self
            .0
            .decode(session, frame, purpose, capture, cancelled, blocked)
            .map(|mut picture| {
                let container = analyzer_inputs::ingest::video_color(session, frame.id);
                picture.color = picture.color.with_container(container);
                picture
            });
        match decoded {
            Ok(pixels) if frame.is_corrupted || frame.is_error_propagated => {
                let reason = crate::errors::VideoIssue::damaged(frame);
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

impl<T: PictureDecoder> analyzer_playback::VideoBackend for Decoder<T> {
    fn decode(
        &mut self,
        s: &AnalysisSession,
        id: FrameId,
        purpose: DecodePurpose,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> (DecodeState, Option<FrameId>) {
        if purpose == DecodePurpose::Analysis {
            return self.decode_for_scan(s, id, cancelled);
        }
        (
            self.decode(s, id, purpose, None, cancelled, &mut None),
            None,
        )
    }
    fn scan_pictures(
        &mut self,
        s: &AnalysisSession,
        id: FrameId,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Option<analyzer_playback::regions::PictureUses> {
        self.0.scan_pictures(s, id, cancelled)
    }

    fn supports_thumbnail(&self, s: &AnalysisSession, id: FrameId) -> bool {
        s.frame(id)
            .is_some_and(|f| !analyzer_inputs::requires_separate_alpha(s, f.track_id))
            && self.0.supports_thumbnail(s, id)
    }
    fn trace_prediction(
        &mut self,
        s: &AnalysisSession,
        id: FrameId,
        expected: &crate::DecodedVideoFrame,
        point: analyzer_playback::prediction::TracePoint,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Result<analyzer_playback::prediction::PredictionTrace, crate::PredictionError> {
        self.trace_prediction(s, id, expected, point, cancelled)
    }
}
