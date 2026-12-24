//! The input reader owns all sample description, payload, and dependency
//! decisions. Replay only the indexed records of the requested track.
use analyzer_core::{
    AnalysisSession, FrameId, FrameKind, MediaFrame, PictureDetails, SampleBinding, SourceId,
    TrackId, presentation::ActionKind,
};
use analyzer_inputs::{DecoderParameters, codecs};
use analyzer_playback::MAX_ANALYSIS_RECORDS;

use super::surface::Output;

mod description;
pub(super) use description::Description;

const MAX_SAMPLE: usize = 16 << 20;
const MAX_REPLAY_BYTES: usize = 64 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Configuration {
    source: SourceId,
    revision: u64,
    track: TrackId,
    binding: SampleBinding,
    derived_at: Option<FrameId>,
    pub format: [u8; 4],
    pub output: Output,
}

pub(super) struct Request<'a> {
    session: &'a AnalysisSession,
    pub key: Configuration,
    pub description: Description<'a>,
    pub anchor: FrameId,
    prores: Option<description::ProRes>,
    target: FrameId,
}

pub(super) struct Sample<'a> {
    pub id: FrameId,
    pub bytes: &'a [u8],
    pub prefix: Option<[u8; 8]>,
    pub pts: i64,
    pub dts: Option<i64>,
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

/// An isolated small key picture is typically cheaper to reconstruct than
/// to initialize a decompression session and Metal pipeline for one image.
/// Use the active sequence, since a track can change size during playback.
pub(super) fn small_independent_picture(session: &AnalysisSession, id: FrameId) -> bool {
    const MAX_STILL_PIXELS: u64 = 640 * 360;
    fn dimensions(session: &AnalysisSession, id: FrameId) -> Option<(u64, u64)> {
        let picture = session.picture_references(id)?;
        match session.frame(id)?.codec.id()? {
            codecs::AVC_ID => {
                let first = picture.slices.first()?.sub_unit_id;
                let nal = session
                    .source
                    .as_slice()
                    .get(session.sub_unit(first)?.byte_range.clone())?;
                let (header, sps) = session.avc_parameter_sets(first)?.parse_slice(nal).ok()?;
                header.idr_pic_id?;
                Some((sps.get_video_width(), sps.get_video_height()))
            }
            codecs::HEVC_ID => {
                let PictureDetails::ReferenceSet {
                    decode_start: Some(anchor),
                    ..
                } = picture.details
                else {
                    return None;
                };
                if anchor != id {
                    return None;
                }
                let sps = session.hevc_decoder_parameters(id)?.sequence;
                Some((sps.cropped_width().into(), sps.cropped_height().into()))
            }
            _ => None,
        }
    }
    session
        .frame(id)
        .is_some_and(|frame| frame.kind == FrameKind::VideoKey)
        && dimensions(session, id).is_some_and(|(w, h)| {
            w.checked_mul(h)
                .is_some_and(|area| (1..=MAX_STILL_PIXELS).contains(&area))
        })
}

impl<'a> Request<'a> {
    pub fn color(&self) -> analyzer_playback::ColorConversion {
        use analyzer_playback::{ColorConversion, DefaultMatrix};
        let default = match &self.key.format {
            b"avc1" | b"avc3" | b"hvc1" | b"hev1" => DefaultMatrix::Bt709,
            _ if self.prores.is_some() => DefaultMatrix::Bt709,
            _ => DefaultMatrix::Bt601,
        };
        // Core Video can substitute the container's transfer function even
        // when the coded SPS names a different one. Resolve by record here.
        let coded = self
            .prores
            .map(|p| p.color)
            .or_else(|| self.description.derived().map(|init| init.color))
            .or_else(|| analyzer_inputs::indexed_video_color(self.session, self.target))
            .unwrap_or_default();
        ColorConversion::new(coded, default).with_container(analyzer_inputs::ingest::video_color(
            self.session,
            self.target,
        ))
    }

    pub fn new(session: &'a AnalysisSession, target: FrameId) -> Option<Self> {
        let frame = session.frame(target)?;
        if !intact(frame) || session.presentation().has_display(target) == Some(false) {
            return None;
        }
        let binding = session.sample_binding(frame);
        let anchor = match frame.codec.id()? {
            codecs::AVC_ID => session.nearest_keyframe_before(target)?,
            codecs::HEVC_ID => {
                let PictureDetails::ReferenceSet { decode_start, .. } =
                    session.picture_references(target)?.details
                else {
                    return None;
                };
                decode_start?
            }
            codecs::AV1_ID | codecs::VP9_ID | codecs::PRORES_ID => {
                // Multiple internal actions are fine, multiple outputs are not.
                let index = session.presentation();
                let mut displays = index.displays_for_record(target);
                if displays.next()?.target.is_err() || displays.next().is_some() {
                    return None;
                }
                if frame.codec == codecs::PRORES {
                    (frame.kind == FrameKind::VideoKey).then_some(target)?
                } else {
                    session.nearest_restart_before(target)?
                }
            }
            _ => return None,
        };
        let (format, description) = Description::resolve(session, frame, binding, anchor)?;
        let prores = if frame.codec == codecs::PRORES {
            Some(description.prores(session, frame, format)?)
        } else {
            None
        };
        let key = Configuration {
            derived_at: description.derived().map(|init| init.keyframe),
            source: session.source_id,
            revision: session.revision,
            track: frame.track_id,
            binding,
            format,
            output: prores.map_or(Output::Native, |p| p.output),
        };
        Some(Self {
            session,
            key,
            description,
            anchor,
            prores,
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
            || (self.prores.is_some() && count != 1)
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
            if session.sample_binding(frame) != self.key.binding {
                return None;
            }
            let (pts, dts) = self.description.timestamps(session, id)?;
            match &self.key.format {
                b"avc1" | b"avc3" => {
                    // This backend submits one coded picture per timestamp.
                    // Independent fields need two submissions and weaving.
                    let picture = session.picture_references(id)?;
                    // Each independent plane needs its own prediction state.
                    if picture.field_pair()
                        || picture.missing_slot_count() != 0
                        || picture.slices.iter().any(|s| s.colour_plane_id.is_some())
                    {
                        return None;
                    }
                }
                b"hvc1" | b"hev1" => {
                    // We submit the original sample intact. A layered output
                    // cannot be associated with the base view by timestamp.
                    if !session.hevc_single_layer_sample(id) {
                        return None;
                    }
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
                        // The native decoder retains pre-filter pixels for SCC block copy.
                        || picture.slots().any(|slot| *slot == Some(id))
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
            let prefix = self.prores.and_then(|p| p.prefix);
            let len = frame
                .payload_range
                .len()
                .checked_add(prefix.as_ref().map_or(0, |p| p.len()))?;
            if !intact(frame) || frame.payload_range.is_empty() || len > MAX_SAMPLE {
                return None;
            }
            remaining = remaining.checked_sub(len)?;
            samples.push(Sample {
                id,
                bytes: session.source.as_slice().get(frame.payload_range.clone())?,
                prefix,
                pts,
                dts,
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
