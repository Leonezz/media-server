//! The input reader owns all sample description, payload, and dependency
//! decisions. Replay only the indexed records of the requested track.
use analyzer_core::{
    AnalysisSession, FrameId, FrameKind, MediaFrame, PictureDetails, SampleBinding, SourceId,
    TrackId, presentation::ActionKind,
};
use analyzer_inputs::{
    DecoderParameters, Movie, MovieInventory, ingest::mp4::Mp4DescriptionStatus,
};
use analyzer_playback::MAX_ANALYSIS_RECORDS;

const MAX_ENTRY: usize = 1 << 20;
const MAX_SAMPLE: usize = 16 << 20;
const MAX_REPLAY_BYTES: usize = 64 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Configuration {
    source: SourceId,
    revision: u64,
    track: TrackId,
    binding: SampleBinding,
    pub format: [u8; 4],
}

pub(super) struct Request<'a> {
    session: &'a AnalysisSession,
    pub key: Configuration,
    pub entry: &'a [u8],
    pub anchor: FrameId,
    target: FrameId,
}

pub(super) struct Sample<'a> {
    pub id: FrameId,
    pub bytes: &'a [u8],
    pub pts: i64,
    pub dts: i64,
}

#[derive(Clone, Copy)]
pub(super) struct Position {
    pub key: Configuration,
    start: FrameId,
    last: FrameId,
}

pub(super) struct Replay<'a> {
    pub position: Position,
    pub resume: bool,
    pub samples: Vec<Sample<'a>>,
}

fn intact(frame: &MediaFrame) -> bool {
    !frame.is_corrupted
        && !frame.is_error_propagated
        && matches!(frame.kind, FrameKind::VideoKey | FrameKind::VideoDelta)
}

impl<'a> Request<'a> {
    pub fn color(&self) -> analyzer_playback::ColorConversion {
        use analyzer_playback::{ColorConversion, DefaultMatrix};
        let default = match &self.key.format {
            b"avc1" | b"avc3" | b"hvc1" | b"hev1" => DefaultMatrix::Bt709,
            _ => DefaultMatrix::Bt601,
        };
        // Core Video can substitute the container's transfer function even
        // when the coded SPS names a different one. Resolve by record here.
        let coded =
            analyzer_inputs::indexed_video_color(self.session, self.target).unwrap_or_default();
        ColorConversion::new(coded, default).with_container(analyzer_inputs::ingest::video_color(
            self.session,
            self.target,
        ))
    }

    pub fn new(session: &'a AnalysisSession, target: FrameId) -> Option<Self> {
        let frame = session.frame(target)?;
        let description = session.mp4_description(target)?;
        if !intact(frame)
            || description.status != Mp4DescriptionStatus::Supported
            || description.codec != frame.codec
            || !(1..=MAX_ENTRY).contains(&description.range.len())
        {
            return None;
        }
        let binding = session.sample_binding(frame);
        let config = session.frame(binding.configuration?)?;
        if config.track_id != frame.track_id
            || config.is_corrupted
            || description.record.as_ref()? != &config.payload_range
        {
            return None;
        }
        // Supply the complete stsd entry, including colr and clap when present.
        // Never substitute a different track's configuration or rewrite a sample.
        let entry = session.source.as_slice().get(description.range.clone())?;
        let anchor = match &description.format {
            b"avc1" | b"avc3" => session.nearest_keyframe_before(target)?,
            b"hvc1" | b"hev1" => {
                let PictureDetails::ReferenceSet { decode_start, .. } =
                    session.picture_references(target)?.details
                else {
                    return None;
                };
                decode_start?
            }
            b"av01" | b"vp09" => {
                // Multiple internal actions are fine, multiple outputs are not.
                let index = session.presentation();
                let mut displays = index.displays_for_record(target);
                if displays.next()?.target.is_err() || displays.next().is_some() {
                    return None;
                }
                session.nearest_restart_before(target)?
            }
            _ => return None,
        };
        let key = Configuration {
            source: session.source_id,
            revision: session.revision,
            track: frame.track_id,
            binding,
            format: description.format,
        };
        Some(Self {
            session,
            key,
            entry,
            anchor,
            target,
        })
    }

    /// Check the complete replay before submitting its first sample. An
    /// interrupted or incompatible range cannot partially advance a warm cursor.
    pub fn plan(
        &self,
        current: Option<Position>,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Option<Replay<'a>> {
        let session = self.session;
        let ids = session.track_frames(self.key.track);
        let end = ids.partition_point(|&id| id <= self.target);
        // Crossing a random access point in a continuous run does not
        // require a new hardware session. A jump over one is cheaper cold.
        let resume = current.filter(|p| {
            p.key == self.key
                && p.last < self.target
                && p.start <= self.anchor
                && (p.last >= self.anchor
                    || ids.get(ids.partition_point(|&id| id <= p.last)) == Some(&self.anchor))
        });
        let (first, start) = if let Some(p) = resume {
            (ids.partition_point(|&id| id <= p.last), p.start)
        } else {
            (ids.partition_point(|&id| id < self.anchor), self.anchor)
        };
        let count = end.checked_sub(first)?;
        if !(1..=MAX_ANALYSIS_RECORDS).contains(&count)
            || (resume.is_none() && ids.get(first) != Some(&self.anchor))
        {
            return None;
        }
        let mut samples = Vec::with_capacity(count);
        let mut remaining = MAX_REPLAY_BYTES;
        for &id in ids.range(first..end) {
            if cancelled() {
                return None;
            }
            let frame = session.frame(id)?;
            let record = session.mp4_record(id)?;
            if session.sample_binding(frame) != self.key.binding
                || record.status != Mp4DescriptionStatus::Supported
                || record.clock().is_none()
            {
                return None;
            }
            match &self.key.format {
                b"avc1" | b"avc3" => {
                    if session.has_multiple_avc_pictures(id)
                        || session.picture_references(id)?.missing_slot_count() != 0
                    {
                        return None;
                    }
                }
                b"hvc1" | b"hev1" => {
                    let picture = session.picture_references(id)?;
                    let PictureDetails::ReferenceSet { decode_start, .. } = picture.details else {
                        return None;
                    };
                    // A cold CRA skips leading RASLs that require an earlier GOP.
                    if id != self.target
                        && (picture.skipped_rasl() || decode_start.is_some_and(|key| key < start))
                    {
                        continue;
                    }
                    if picture.skipped_rasl()
                        || decode_start.is_none()
                        || picture.missing_slot_count() != 0
                    {
                        return None;
                    }
                }
                _ => {
                    if session
                        .presentation()
                        .actions_for_record(id)
                        .any(|a| matches!(a.kind, ActionKind::Unresolved(_)))
                    {
                        return None;
                    }
                }
            }
            if !intact(frame) || !(1..=MAX_SAMPLE).contains(&frame.payload_range.len()) {
                return None;
            }
            remaining = remaining.checked_sub(frame.payload_range.len())?;
            samples.push(Sample {
                id,
                bytes: session.source.as_slice().get(frame.payload_range.clone())?,
                pts: i64::try_from(record.pts_ns).ok()?,
                dts: i64::try_from(record.dts_ns).ok()?,
            });
        }
        if samples.last()?.id != self.target {
            return None;
        }
        Some(Replay {
            position: Position {
                key: self.key,
                start,
                last: self.target,
            },
            resume: resume.is_some(),
            samples,
        })
    }
}
