use std::ops::Range;

use mp4_adapter::timeline::{IndexedSample, MediaEditError, VideoEdit};
use mp4_formats::boxes::{HandlerType, MovieBox, TrackBox};

use super::{
    FrameId, IngestDraft, MediaFrame, Mp4Record, Mp4Records, Mp4VideoEdit, PacketId, inventory,
};

pub(super) type VideoEdits = imbl::HashMap<(PacketId, u32), Result<VideoEdit, MediaEditError>>;

fn issue(draft: &mut IngestDraft, init: PacketId, track: u32, error: MediaEditError) {
    inventory::issue(
        draft,
        init,
        None,
        "MP4_UNSUPPORTED_VIDEO_EDIT",
        format!("Track {track}. {error}"),
    );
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
    if let Err(error) = edit {
        issue(draft, init, id, error);
    }
    draft
        .container_configs
        .mp4
        .video_edits
        .insert((init, id), edit);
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
    if let Ok(edit) = entry
        && let Err(error) = edit.bind_samples(samples)
    {
        *entry = Err(error);
        issue(draft, init, id, error);
    }
}

/// Report a per-sample limitation only when the edit itself was valid. A
/// malformed list already has a single diagnostic anchored to its moov.
pub(super) fn index_video(draft: &mut IngestDraft, record: &Mp4Record, frame: &mut MediaFrame) {
    let mp4 = &draft.container_configs.mp4;
    if let Some(reason) = mp4.project_video(record, frame)
        && matches!(
            mp4.video_edits.get(&(record.init, record.source.track_id)),
            Some(Ok(_))
        )
    {
        inventory::issue(
            draft,
            record.init,
            Some(frame.id),
            "MP4_UNSUPPORTED_VIDEO_EDIT",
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
    /// An intact VFR picture can outlast its decoding interval, or finish
    /// earlier. The next composition timestamp may be outside a later cut.
    pub(crate) fn needs_retiming(&self, record: &Mp4Record) -> bool {
        let Some(clock) = record.clock() else {
            return false;
        };
        self.video_edits
            .get(&(record.init, record.source.track_id))
            .and_then(|entry| entry.as_ref().ok())
            .and_then(|edit| edit.composition_end(clock))
            .is_some_and(|end| end - clock.pts() != i128::from(clock.duration))
    }

    /// The source edit precedes any alignment by a segmented client.
    pub(crate) fn video_edit(&self, record: &Mp4Record) -> Option<Mp4VideoEdit> {
        let clock = record.clock()?;
        Some(
            match self
                .video_edits
                .get(&(record.init, record.source.track_id))?
            {
                Ok(edit) => edit.sample(clock),
                Err(error) => Mp4VideoEdit::Unsupported(error.reason()),
            },
        )
    }

    pub(super) fn aligned_video_edit(
        &self,
        id: FrameId,
        record: &Mp4Record,
    ) -> Option<Mp4VideoEdit> {
        let edit = self.video_edit(record)?;
        Some(match self.video_alignment.get(&id) {
            Some(&shift) => align(edit, shift),
            None => edit,
        })
    }

    /// Transport timestamps are normalized to accommodate negative decoder
    /// pre-roll. Never use that artificial shift as the movie's time origin.
    pub(crate) fn presentation_ns(&self, id: FrameId, record: &Mp4Record) -> Option<u64> {
        match self.aligned_video_edit(id, record) {
            Some(Mp4VideoEdit::Visible { start_ns, .. }) => Some(start_ns),
            Some(_) => None,
            None if record.clock().is_none()
                && self
                    .video_edits
                    .contains_key(&(record.init, record.source.track_id)) =>
            {
                None
            }
            None => Some(record.pts_ns),
        }
    }

    pub(crate) fn duration_us(&self, id: FrameId, record: &Mp4Record) -> Option<u64> {
        match self.aligned_video_edit(id, record) {
            Some(Mp4VideoEdit::Visible {
                start_ns, end_ns, ..
            }) => Some((end_ns? - start_ns).div_ceil(1_000)),
            Some(_) => None,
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
            None => record.presentation_span(rate),
        }
    }

    pub(super) fn project_video(
        &self,
        record: &Mp4Record,
        frame: &mut MediaFrame,
    ) -> Option<&'static str> {
        match self.aligned_video_edit(frame.id, record)? {
            Mp4VideoEdit::Visible {
                start_ns, end_ns, ..
            } => {
                frame.pts_ms = (start_ns / 1_000_000) as i64;
                frame.duration_ms = end_ns.map(|end| ((end - start_ns) / 1_000_000) as i64);
            }
            Mp4VideoEdit::Excluded => frame.duration_ms = None,
            Mp4VideoEdit::Unsupported(reason) => {
                frame.duration_ms = None;
                return Some(reason);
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
