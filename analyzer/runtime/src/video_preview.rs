//! Pull one display at a time with a separate decoder. Source order is a
//! decoding concern, not the clock used by the frontend to present images.

use std::{
    collections::BTreeMap,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use analyzer_app::VideoStep;
use analyzer_core::{AnalysisSession, FrameId};
use analyzer_playback::{
    ChannelView, DecodeState, FrameError, Playback, VideoCursor, VideoSelection,
    display::DisplayCursor,
};
use image::RgbaImage;
use yams_diagnostics::{Diagnostic, Reason, reason};

/// At most 12 BGRA pictures of 1920 × 1080 (under 95 MiB), irrespective of
/// source resolution or GOP length. Wider reordering can require a cold seek.
pub const WINDOW: usize = 12;

#[derive(Debug, thiserror::Error)]
pub enum PreviewError {
    #[error(transparent)]
    Decode(#[from] FrameError),
    #[error("Invalid preview surface")]
    Surface,
    #[error("Video preview cancelled")]
    Cancelled,
}

impl Diagnostic for PreviewError {
    fn diagnostic(&self) -> Option<Reason> {
        match self {
            Self::Decode(error) => error.diagnostic(),
            Self::Surface => Some(reason!("video.preview.surface")),
            Self::Cancelled => Some(reason!("video.preview.cancelled")),
        }
    }
}

pub struct PreviewCursor {
    session: Arc<AnalysisSession>,
    decoder: VideoCursor,
    display: DisplayCursor,
    pending: BTreeMap<(FrameId, VideoSelection), Result<RgbaImage, PreviewError>>,
}

impl PreviewCursor {
    pub fn new(playback: Playback, session: Arc<AnalysisSession>) -> Self {
        Self {
            session,
            decoder: playback.video(),
            display: playback.display(),
            pending: BTreeMap::new(),
        }
    }

    /// Earlier producers that display *after* the requested one need to be
    /// retained before crossing them. Never decode through an entire
    /// track in advance. A future error is reported at its own display time.
    pub fn picture(
        &mut self,
        current: VideoStep,
        following: &[VideoStep],
        cancel: &AtomicBool,
    ) -> Result<RgbaImage, PreviewError> {
        let stopped = || cancel.load(Ordering::Relaxed);
        if stopped() {
            return Err(PreviewError::Cancelled);
        }
        let following = &following[..following.len().min(WINDOW - 1)];
        let key = |step: &VideoStep| (step.id, step.selection);
        let ready = self.pending.remove(&key(&current));
        self.pending
            .retain(|id, _| following.iter().any(|p| key(p) == *id));
        if let Some(picture) = ready {
            return picture;
        }
        // A later trigger can release an earlier reconstruction. In a
        // bundled sample the two producers can even have the same record.
        let order = |step: &VideoStep| {
            step.selection
                .producer(&self.session, step.id)
                .map_or((step.id, None), |action| (action.record, Some(action.id)))
        };
        let current_order = order(&current);
        let mut prior: Vec<_> = following
            .iter()
            .copied()
            .filter(|p| order(p) < current_order && !self.pending.contains_key(&key(p)))
            .collect();
        prior.sort_unstable_by_key(order);
        for step in prior {
            let picture = self.decode(step, stopped);
            if stopped() {
                return Err(PreviewError::Cancelled);
            }
            self.pending.insert(key(&step), picture);
        }
        self.decode(current, stopped)
    }

    fn decode(
        &mut self,
        step: VideoStep,
        stopped: impl Fn() -> bool,
    ) -> Result<RgbaImage, PreviewError> {
        let id = step.id;
        // Both the platform backend and the cheap native thumbnail API
        // accept only a record. Use them only when that uniquely identifies
        // the requested output, never for a deferred sibling or a producer.
        let by_record = step.selection.is_record_preview(&self.session, id);
        if by_record
            && let Some(image) = crate::display::render(
                &mut self.display,
                &self.session,
                id,
                crate::display::PREVIEW,
                &stopped,
            )
        {
            return Ok(image);
        }
        if stopped() {
            return Err(PreviewError::Cancelled);
        }
        let state = if by_record {
            self.decoder.decode_thumbnail(&self.session, id, &stopped)
        } else {
            self.decoder
                .decode_selection(&self.session, id, step.selection, &stopped)
        };
        if stopped() {
            return Err(PreviewError::Cancelled);
        }
        let frame = match state {
            DecodeState::Ready(frame) => frame,
            DecodeState::CorruptedBestEffort { reason, .. }
            | DecodeState::Undecodable {
                missing_prereq: reason,
                ..
            } => return Err(reason.into()),
        };
        let (w, h) = (frame.width(), frame.height());
        let size = crate::display::PREVIEW
            .fit(w, h)
            .ok_or(PreviewError::Surface)?;
        let image = if size == (w, h) {
            frame
                .to_bgra(ChannelView::Rgb)
                .and_then(|data| RgbaImage::from_raw(w, h, data))
        } else {
            super::thumbnails::sample_picture(&frame, size.0, size.1, &stopped)
        };
        if stopped() {
            Err(PreviewError::Cancelled)
        } else {
            image.ok_or(PreviewError::Surface)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_app::{SessionId, SessionState};
    use analyzer_inputs::Inputs;

    #[test]
    fn display_only_frames_survive_reordering_and_declined_frames_use_native_pixels() {
        use crate::display::tests::display;
        let bytes = include_bytes!("../../decode/tests/vp8.ivf");
        let session = Arc::new(Inputs::from_bytes("v.ivf", bytes.as_slice().into(), None).unwrap());
        let stop = AtomicBool::new(false);
        let step = |id| VideoStep::at_record(&session, FrameId(id));
        let mut preview = PreviewCursor::new(display(Playback::default()), session.clone());
        let third = preview.picture(step(2), &[step(1)], &stop).unwrap();
        let second = preview.picture(step(1), &[], &stop).unwrap();
        assert_eq!(third.get_pixel(0, 0).0, [2, 0, 0, 255]);
        assert_eq!(second.get_pixel(0, 0).0, [1, 0, 0, 255]);
        let software = analyzer_decode::playback();
        let mut mixed = PreviewCursor::new(display(software), session.clone());
        let mut reference = PreviewCursor::new(software, session.clone());
        assert_eq!(
            mixed.picture(step(0), &[], &stop).unwrap(),
            reference.picture(step(0), &[], &stop).unwrap(),
        );
        assert_eq!(mixed.picture(step(1), &[], &stop).unwrap(), second);
        stop.store(true, Ordering::Relaxed);
        assert!(matches!(
            mixed.picture(step(2), &[], &stop),
            Err(PreviewError::Cancelled)
        ));
    }

    #[test]
    fn reordered_surfaces_are_reused_and_cancelled_work_cannot_publish() {
        let bytes = include_bytes!("../../decode/tests/vp8.ivf");
        let session = Arc::new(Inputs::from_bytes("v.ivf", bytes.as_slice().into(), None).unwrap());
        let mut preview = PreviewCursor::new(analyzer_decode::playback(), session.clone());
        let stop = AtomicBool::new(false);
        let step = |id| VideoStep::at_record(&session, FrameId(id));
        let first = preview.picture(step(0), &[], &stop).unwrap();
        let third = preview.picture(step(2), &[step(1)], &stop).unwrap();
        assert_eq!(preview.pending.len(), 1);
        let second = preview.picture(step(1), &[], &stop).unwrap();
        assert!(preview.pending.is_empty());
        let mut reference = analyzer_decode::playback().video();
        for (id, image) in [first, second, third].into_iter().enumerate() {
            let state = reference.decode_thumbnail(&session, FrameId(id as u32), || false);
            assert_eq!(
                image.as_raw(),
                &state.frame().unwrap().to_bgra(ChannelView::Rgb).unwrap()
            );
        }
        stop.store(true, Ordering::Relaxed);
        assert!(matches!(
            preview.picture(step(2), &[], &stop),
            Err(PreviewError::Cancelled)
        ));
    }

    #[test]
    fn av2_continuous_playback_does_not_coalesce_outputs_of_the_same_action() {
        let session = Inputs::from_bytes(
            "svt.ivf",
            include_bytes!("../../inputs/tests/svt-av2.ivf")
                .as_slice()
                .into(),
            None,
        )
        .unwrap();
        let track = session.frames[0].track_id;
        let tab = SessionState::new(SessionId(7), "svt".into(), None, false, session).0;
        let steps: Vec<_> = tab.video_steps(track, None).collect();
        assert_eq!(steps.len(), 3);
        assert!(!VideoSelection::Default.is_record_preview(&tab.session, FrameId(1)));
        let software = analyzer_decode::playback();
        // The mock platform renders any record after #0 as its ID. Neither
        // sibling can be served by a renderer which only knows record #1.
        let mut preview = PreviewCursor::new(
            crate::display::tests::display(software),
            tab.session.clone(),
        );
        let mut reference = software.video();
        let stop = AtomicBool::new(false);
        for (index, (step, expected)) in steps.iter().zip([16, 44, 72]).enumerate() {
            let image = preview.picture(*step, &steps[index + 1..], &stop).unwrap();
            if index == 1 {
                assert!(
                    preview
                        .pending
                        .contains_key(&(steps[2].id, steps[2].selection))
                );
            } else {
                assert!(preview.pending.is_empty());
            }
            let state = reference.decode_selection(&tab.session, step.id, step.selection, || false);
            let frame = state.frame().unwrap();
            assert_eq!(frame.probe_pixel(0, 0).unwrap().luma_y, expected);
            assert_eq!(image.as_raw(), &frame.to_bgra(ChannelView::Rgb).unwrap());
        }
        let foreign = VideoStep {
            selection: steps[0].selection,
            ..steps[1]
        };
        assert!(matches!(
            preview.picture(foreign, &[], &stop),
            Err(PreviewError::Decode(_))
        ));
    }

    #[test]
    fn hidden_updates_stay_in_the_decoder_and_out_of_the_sequence() {
        let mut bytes = include_bytes!("../../decode/tests/vp8.ivf").to_vec();
        let original = Inputs::from_bytes("v.ivf", bytes.clone().into(), None).unwrap();
        bytes[original.frames[1].payload_range.start] &= !0x10;
        let session = Inputs::from_bytes("v.ivf", bytes.into(), None).unwrap();
        assert!(
            crate::display::tests::display(Playback::default())
                .display()
                .render(&session, FrameId(1), crate::display::PREVIEW, || false)
                .is_none()
        );
        let track = session.frames[0].track_id;
        let tab = SessionState::new(SessionId(4), "v".into(), None, false, session).0;
        let steps: Vec<_> = tab.video_steps(track, None).take(2).collect();
        assert_eq!([steps[0].id, steps[1].id], [FrameId(0), FrameId(2)]);
        assert_eq!(
            tab.video_steps(track, Some(steps[0])).next(),
            Some(steps[1])
        );
        let mut preview = PreviewCursor::new(analyzer_decode::playback(), tab.session.clone());
        assert!(
            preview
                .picture(steps[1], &[], &AtomicBool::new(false))
                .is_ok()
        );
    }
}
