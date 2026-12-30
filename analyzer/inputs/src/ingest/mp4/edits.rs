use std::ops::Range;

use mp4_adapter::timeline::{IndexedSample, MediaEditError, VideoEdit};
use mp4_formats::boxes::{HandlerType, MovieBox, TrackBox};

use super::{
    FrameId, IngestDraft, MediaFrame, Mp4Record, Mp4Records, Mp4VideoEdit, PacketId, inventory,
};

/// The visible interval is independent of whether the file has an elst box.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mp4VideoProjection {
    EditList(Mp4VideoEdit),
    Default(Mp4VideoEdit),
}

impl Mp4VideoProjection {
    pub(super) fn has_visible_interval(self) -> bool {
        matches!(
            self.sample(),
            Mp4VideoEdit::Visible {
                end_ns: Some(_),
                ..
            }
        )
    }

    pub fn sample(self) -> Mp4VideoEdit {
        match self {
            Self::EditList(sample) | Self::Default(sample) => sample,
        }
    }
}

#[derive(Clone, Debug)]
pub(super) struct VideoTimeline {
    pub(super) plan: Result<VideoEdit, MediaEditError>,
    explicit: bool,
}

impl VideoTimeline {
    fn code(&self) -> &'static str {
        if self.explicit {
            "MP4_UNSUPPORTED_VIDEO_EDIT"
        } else {
            "MP4_INVALID_VIDEO_COMPOSITION"
        }
    }

    fn sample(&self, clock: media_core::sample::SampleClock) -> Mp4VideoEdit {
        match &self.plan {
            Ok(edit) => edit.sample(clock),
            Err(error) => Mp4VideoEdit::Unsupported(error.reason()),
        }
    }
}

pub(super) type VideoEdits = imbl::HashMap<(PacketId, u32), VideoTimeline>;

fn issue(
    draft: &mut IngestDraft,
    init: PacketId,
    track: u32,
    code: &'static str,
    error: MediaEditError,
) {
    inventory::issue(draft, init, None, code, format!("Track {track}. {error}"));
}

pub(super) fn register_audio_edit(
    draft: &mut IngestDraft,
    init: PacketId,
    track: u32,
    plan: Result<Option<mp4_adapter::timeline::PresentationEdit>, MediaEditError>,
) {
    let mp4 = &mut draft.container_configs.mp4;
    match plan {
        Ok(Some(edit)) => {
            mp4.edits.insert((init, track), edit);
        }
        Ok(None) => {}
        Err(error) => {
            mp4.unsupported_audio_edits.insert((init, track), error);
            issue(draft, init, track, "MP4_UNSUPPORTED_AUDIO_EDIT", error);
        }
    }
}

pub(super) fn register_video_edit(
    draft: &mut IngestDraft,
    init: PacketId,
    movie: &MovieBox,
    track: &TrackBox,
) {
    if !matches!(
        track.mdia.hdlr.handler_type,
        HandlerType::Video | HandlerType::AuxiliaryVideo
    ) {
        return;
    }
    let id = track.tkhd.track_id;
    let Some(edit) = VideoEdit::from_track(movie, track).transpose() else {
        return;
    };
    let timeline = VideoTimeline {
        explicit: track.edts.as_ref().is_some_and(|e| e.elst.is_some()),
        plan: edit,
    };
    if let Err(error) = timeline.plan {
        issue(draft, init, id, timeline.code(), error);
    }
    draft
        .container_configs
        .mp4
        .video_edits
        .insert((init, id), timeline);
}

pub(super) fn bind_samples(
    draft: &mut IngestDraft,
    init: PacketId,
    id: u32,
    samples: &[IndexedSample],
) {
    let Some(entry) = draft.container_configs.mp4.video_edits.get_mut(&(init, id)) else {
        return;
    };
    if let Ok(edit) = &mut entry.plan
        && let Err(error) = edit.bind_samples(samples)
    {
        entry.plan = Err(error);
        let code = entry.code();
        issue(draft, init, id, code, error);
    }
}

/// Report a per-sample limitation only when the edit itself was valid. A
/// malformed list already has a single diagnostic anchored to its moov.
pub(super) fn index_timing(draft: &mut IngestDraft, record: &Mp4Record, frame: &mut MediaFrame) {
    let mp4 = &draft.container_configs.mp4;
    if let Some((code, reason)) = mp4.project_timing(record, frame) {
        inventory::issue(
            draft,
            record.init,
            Some(frame.id),
            code,
            format!(
                "Track {} sample #{}. {reason}",
                record.source.track_id, frame.id.0
            ),
        );
    }
}

/// A client may align captured HLS or DASH samples to its own session
/// clock. Only the observed difference is applied, never the decoder's
/// normalization. In particular a hidden sample cannot become visible.
fn align(edit: Mp4VideoEdit, delta: i128) -> Mp4VideoEdit {
    let Mp4VideoEdit::Visible {
        start_ns,
        end_ns,
        trimmed,
    } = edit
    else {
        return edit;
    };
    let shifted = |time: u64| u64::try_from(i128::from(time) + delta);
    let (Ok(start_ns), Ok(end_ns)) = (shifted(start_ns), end_ns.map(shifted).transpose()) else {
        return Mp4VideoEdit::Unsupported("aligned video edit exceeds the session clock");
    };
    Mp4VideoEdit::Visible {
        start_ns,
        end_ns,
        trimmed,
    }
}

impl Mp4Records {
    pub(super) fn same_presentation(&self, a: FrameId, b: FrameId) -> bool {
        let resolve = |id| {
            let record = self.frames.get(&id)?;
            let edit = self
                .video_edits
                .get(&(record.init, record.source.track_id))
                .map(|entry| entry.plan.as_ref())
                .transpose()
                .ok()?;
            Some((edit, record.clock()?))
        };
        self.clock_alignment.get(&a).copied().unwrap_or_default()
            == self.clock_alignment.get(&b).copied().unwrap_or_default()
            && resolve(a)
                .zip(resolve(b))
                .is_some_and(|(a, b)| VideoEdit::same_presentation(a, b))
    }

    /// An intact VFR picture can outlast its decoding interval, or finish
    /// earlier. The next composition timestamp may be outside a later cut.
    pub(crate) fn needs_retiming(&self, record: &Mp4Record) -> bool {
        let Some(clock) = record.clock() else {
            return false;
        };
        self.video_edits
            .get(&(record.init, record.source.track_id))
            .is_some_and(|entry| {
                entry
                    .plan
                    .as_ref()
                    .is_ok_and(|edit| match edit.composition_end(clock) {
                        Some(end) => end - clock.pts() != i128::from(clock.duration),
                        // An unknown end cannot be replaced by a decode delta on copy.
                        None => !entry.explicit,
                    })
            })
    }

    /// The source edit precedes any alignment by a segmented client.
    pub(crate) fn video_edit(&self, record: &Mp4Record) -> Option<Mp4VideoEdit> {
        let clock = record.clock()?;
        Some(
            self.video_edits
                .get(&(record.init, record.source.track_id))?
                .sample(clock),
        )
    }

    pub(super) fn aligned_video_edit(
        &self,
        id: FrameId,
        record: &Mp4Record,
    ) -> Option<Mp4VideoEdit> {
        self.video_projection(id, record)
            .map(Mp4VideoProjection::sample)
    }

    pub(super) fn video_projection(
        &self,
        id: FrameId,
        record: &Mp4Record,
    ) -> Option<Mp4VideoProjection> {
        let clock = record.clock()?;
        let entry = self
            .video_edits
            .get(&(record.init, record.source.track_id))?;
        let mut sample = entry.sample(clock);
        if let Some(&shift) = self.clock_alignment.get(&id) {
            sample = align(sample, shift);
        }
        Some(if entry.explicit {
            Mp4VideoProjection::EditList(sample)
        } else {
            Mp4VideoProjection::Default(sample)
        })
    }

    pub(crate) fn audio_edit_error(&self, record: &Mp4Record) -> Option<MediaEditError> {
        self.unsupported_audio_edits
            .get(&(record.init, record.source.track_id))
            .copied()
    }

    /// The decoder transport clock has a common non-negative origin. A
    /// negative video CTS must not move audio, and an audio packet can start
    /// before movie zero even when its first audible sample is at zero.
    fn packet_ns(&self, id: FrameId, record: &Mp4Record) -> i128 {
        match record.edited_ns {
            Some((_, pts)) => pts + self.clock_alignment.get(&id).copied().unwrap_or_default(),
            None => i128::from(record.pts_ns),
        }
    }

    pub(crate) fn presentation_ns(&self, id: FrameId, record: &Mp4Record) -> Option<i128> {
        match self.aligned_video_edit(id, record) {
            Some(Mp4VideoEdit::Visible { start_ns, .. }) => Some(start_ns.into()),
            Some(_) => None,
            None if self.audio_edit_error(record).is_some() => None,
            None if record.clock().is_none()
                && self
                    .video_edits
                    .contains_key(&(record.init, record.source.track_id)) =>
            {
                None
            }
            None => Some(self.packet_ns(id, record)),
        }
    }

    pub(crate) fn duration_us(&self, id: FrameId, record: &Mp4Record) -> Option<u64> {
        match self.aligned_video_edit(id, record) {
            Some(Mp4VideoEdit::Visible {
                start_ns, end_ns, ..
            }) => Some((end_ns? - start_ns).div_ceil(1_000)),
            Some(_) => None,
            None if self.audio_edit_error(record).is_some() => None,
            None => record.duration_us(),
        }
    }

    pub(super) fn presentation_span(
        &self,
        id: FrameId,
        record: &Mp4Record,
        rate: Option<u32>,
    ) -> Option<Range<u64>> {
        match self.aligned_video_edit(id, record) {
            Some(Mp4VideoEdit::Visible {
                start_ns, end_ns, ..
            }) => Some(start_ns..end_ns.unwrap_or(start_ns)),
            Some(_) => None,
            None if self.audio_edit_error(record).is_some() => None,
            None => record.presentation_span(
                self.packet_ns(id, record),
                rate,
                self.edits
                    .get(&(record.init, record.source.track_id))
                    .copied(),
            ),
        }
    }

    pub(super) fn project_timing(
        &self,
        record: &Mp4Record,
        frame: &mut MediaFrame,
    ) -> Option<(&'static str, &'static str)> {
        // The query fields describe session clocks. The source CTTS remains
        // in SampleClock. Subtract before converting either clock to ms.
        let project = |frame: &mut MediaFrame, pts_ns: i128| {
            let ms = |ns: i128| (ns / 1_000_000).clamp(i64::MIN.into(), i64::MAX.into()) as i64;
            frame.pts_ms = ms(pts_ns);
            frame.cts_ms = ms(pts_ns - i128::from(record.dts_ns));
        };
        if self.audio_edit_error(record).is_some() {
            frame.duration_ms = None;
            return None;
        }
        let Some(projection) = self.video_projection(frame.id, record) else {
            project(frame, self.packet_ns(frame.id, record));
            return None;
        };
        match projection.sample() {
            Mp4VideoEdit::Visible {
                start_ns, end_ns, ..
            } => {
                project(frame, start_ns.into());
                frame.duration_ms = end_ns.map(|end| ((end - start_ns) / 1_000_000) as i64);
                if end_ns.is_none()
                    && matches!(projection, Mp4VideoProjection::Default(_))
                    && self
                        .video_edits
                        .get(&(record.init, record.source.track_id))?
                        .plan
                        .as_ref()
                        .ok()?
                        .media_end()
                        .is_some()
                {
                    return Some((
                        "MP4_UNKNOWN_COMPOSITION_END",
                        "the media header does not establish a final composition end",
                    ));
                }
            }
            Mp4VideoEdit::Excluded => {
                frame.duration_ms = None;
                if matches!(projection, Mp4VideoProjection::Default(_))
                    && record.clock()?.composition_offset == VideoEdit::NON_OUTPUT_OFFSET
                {
                    return Some((
                        "MP4_MISSING_NON_OUTPUT_EDIT",
                        "a non-output sample requires an edit list to exclude its composition time",
                    ));
                }
            }
            Mp4VideoEdit::Unsupported(reason) => {
                frame.duration_ms = None;
                let entry = self
                    .video_edits
                    .get(&(record.init, record.source.track_id))?;
                return entry.plan.is_ok().then_some((entry.code(), reason));
            }
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use Mp4VideoEdit::{Excluded, Unsupported, Visible};

    #[test]
    fn client_alignment_moves_the_signed_audio_packet_and_its_audible_window_once() {
        use crate::{FrameKind, Inputs, demo::build_vfr_av2_mp4_with_aac, index::BuiltinSession};

        let bytes = build_vfr_av2_mp4_with_aac(&[], -20, 0, 10);
        let session = Inputs::from_bytes("aligned.mp4", bytes, None).unwrap();
        let mut records = session.builtin().unwrap().container_configs.mp4.clone();
        let mut frame = session
            .frames
            .iter()
            .find(|f| f.kind == FrameKind::Audio)
            .unwrap()
            .clone();
        let id = frame.id;
        let record = records.frames.get_mut(&id).unwrap();
        assert_eq!(record.pts_ns, 10_000_000);
        assert_eq!(record.edited_ns, Some((-10_000_000, -10_000_000)));
        // Simulate a client moving the same delivered packet forward by 15 ms.
        record.pts_ns += 15_000_000;
        records.clock_alignment.insert(id, 15_000_000);
        let record = &records.frames[&id];
        assert_eq!(records.presentation_ns(id, record), Some(5_000_000));
        assert_eq!(
            records.presentation_span(id, record, Some(48_000)),
            Some(15_000_000..26_333_334)
        );
        assert_eq!(records.project_timing(record, &mut frame), None);
        assert_eq!((frame.pts_ms, frame.cts_ms), (5, -5));
    }

    #[test]
    fn late_client_alignment_moves_both_boundaries_without_restoring_video_preroll() {
        let partial = Visible {
            start_ns: 200,
            end_ns: Some(400),
            trimmed: true,
        };
        assert_eq!(
            align(partial, 50),
            Visible {
                start_ns: 250,
                end_ns: Some(450),
                trimmed: true
            }
        );
        assert_eq!(
            align(partial, -200),
            Visible {
                start_ns: 0,
                end_ns: Some(200),
                trimmed: true
            }
        );
        assert!(matches!(align(partial, -201), Unsupported(_)));
        assert!(matches!(
            align(partial, i128::from(u64::MAX)),
            Unsupported(_)
        ));
        assert_eq!(align(Excluded, 200), Excluded);
    }
}
