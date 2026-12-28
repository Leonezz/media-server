//! Select an exact display and its bounded decode-order replay from an index.
//! Shared limits apply to attempts with the same configuration. Each backend owns
//! its device, compressed-buffer lifetime and output verification.
use analyzer_core::{
    AnalysisSession, ByteSource, FrameId, FrameKind, MediaFrame, PictureDetails, PictureReferences,
    SampleBinding, SourceId, TrackId, presentation::ActionKind,
};
use analyzer_inputs::{DecoderParameters, codecs};
use analyzer_playback::MAX_ANALYSIS_RECORDS;
use bytes::Bytes;

mod description;
mod framed;
mod h26x;
mod limits;
pub use description::{Description, RequiredOutput};
use description::{InBand, Initialization};
pub use framed::{FrameProfile, FrameSample, Framed420};
pub use h26x::{
    ActiveParameters, FrameScan, H26xLayout, H26xProfile, ParameterSets, prefer_native_cold_still,
};

use limits::MAX_SAMPLE;
pub use limits::{MAX_REPLAY_BYTES, REPLAY_TIMEOUT, ReplayCooldown};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
/// Reuse identity for one indexed source, track, configuration and output.
pub struct Configuration {
    source: SourceId,
    revision: u64,
    track: TrackId,
    binding: SampleBinding,
    initialization: Initialization,
    format: [u8; 4],
    output: RequiredOutput,
}

/// An intact display with a validated description. Plan the replay before submission.
pub struct Request<'a> {
    session: &'a AnalysisSession,
    key: Configuration,
    description: Description,
    anchor: FrameId,
    color: analyzer_playback::ColorConversion,
    prores: Option<description::ProRes>,
    target: FrameId,
}

/// Shared coded bytes, with an optional reconstructed envelope. Times are
/// signed nanoseconds. A container without a decode clock supplies no DTS.
#[non_exhaustive]
pub struct Sample {
    pub id: FrameId,
    pub bytes: Bytes,
    pub prefix: Option<[u8; 8]>,
    pub pts: i64,
    pub dts: Option<i64>,
}

// The byte budget and configuration of both fields must be checked
// before joining even the first record across capture chunks.
struct SamplePlan<'a> {
    source: &'a ByteSource,
    frame: &'a MediaFrame,
    prefix: Option<[u8; 8]>,
    pts: i64,
    dts: Option<i64>,
}

impl SamplePlan<'_> {
    fn read(self) -> Option<Sample> {
        Some(Sample {
            id: self.frame.id,
            bytes: self
                .source
                .slice_bytes(self.frame.payload_range.clone())
                .ok()?,
            prefix: self.prefix,
            pts: self.pts,
            dts: self.dts,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Submission {
    WholeSamples,
    FrameUnits,
}

#[derive(Clone, Copy)]
/// A backend may reuse this position after it has submitted the full replay.
pub struct Position {
    key: Configuration,
    start: FrameId,
    last: FrameId,
}

#[non_exhaustive]
pub struct Replay {
    pub position: Position,
    pub resume: bool,
    pub samples: Vec<Sample>,
    sequence: framed::SequenceStart,
    remaining_records: usize,
    remaining_bytes: usize,
}

// The reference index covers the entire track. A decoder started later
// only has pictures in this replay. It cannot use the current picture
// either (HEVC screen content block copy needs native pre-filter pixels).
fn references_available(picture: &PictureReferences, start: FrameId, id: FrameId) -> bool {
    picture
        .slots()
        .all(|slot| slot.is_some_and(|r| (start..id).contains(&r)))
}

fn intact(frame: &MediaFrame) -> bool {
    !frame.is_corrupted
        && !frame.is_error_propagated
        && matches!(frame.kind, FrameKind::VideoKey | FrameKind::VideoDelta)
}

/// Bound both individual dimensions and the total output allocation.
pub fn valid_size(width: i32, height: i32) -> bool {
    (1..=8192).contains(&width) && (1..=8192).contains(&height) && width * height <= 8192 * 4320
}

impl<'a> Request<'a> {
    pub fn track(&self) -> TrackId {
        self.key.track
    }

    pub fn key(&self) -> Configuration {
        self.key
    }

    pub fn format(&self) -> [u8; 4] {
        self.key.format
    }

    pub fn required_output(&self) -> RequiredOutput {
        self.key.output
    }

    pub fn description(&self) -> &Description {
        &self.description
    }

    pub fn anchor(&self) -> FrameId {
        self.anchor
    }

    pub fn color(&self) -> analyzer_playback::ColorConversion {
        self.color
    }

    fn resolve_color(
        session: &AnalysisSession,
        target: FrameId,
        format: [u8; 4],
        prores: Option<description::ProRes>,
    ) -> Option<analyzer_playback::ColorConversion> {
        use analyzer_playback::{ColorConversion, DefaultMatrix, DisplayMapping};
        let default = match &format {
            b"avc1" | b"avc3" | b"hvc1" | b"hev1" => DefaultMatrix::Bt709,
            _ if prores.is_some() => DefaultMatrix::Bt709,
            _ => DefaultMatrix::Bt601,
        };
        // A device can substitute the container's transfer function even
        // when the coded SPS names a different one. Resolve by record here.
        let coded = prores
            .map(|p| p.color)
            .or_else(|| analyzer_inputs::indexed_video_color(session, target));
        let coded = match (&format, coded) {
            (b"vp09", None) => return None,
            (_, signal) => signal.unwrap_or_default(),
        };
        let color = ColorConversion::new(coded, default)
            .with_container(analyzer_inputs::ingest::video_color(session, target));
        // Neither backend can reproduce an approximate transform. Decline
        // before starting the device or marking the configuration as failed.
        (color.mapping() != DisplayMapping::Approximate).then_some(color)
    }

    pub fn new(session: &'a AnalysisSession, target: FrameId) -> Option<Self> {
        Self::prepare(session, target, InBand::SampleEntry)
    }

    /// Keep stored samples and timestamps, but initialize avc3/hev1 from
    /// the active PPS and its dependencies instead of the original entry.
    pub fn for_active_parameters(session: &'a AnalysisSession, target: FrameId) -> Option<Self> {
        Self::prepare(session, target, InBand::Active)
    }

    fn prepare(session: &'a AnalysisSession, target: FrameId, in_band: InBand) -> Option<Self> {
        let frame = session.frame(target)?;
        if !intact(frame)
            || frame.payload_range.len() > MAX_SAMPLE
            || session.presentation().has_display(target) == Some(false)
        {
            return None;
        }
        let binding = session.sample_binding(frame);
        let anchor = match frame.codec.id()? {
            codecs::AVC_ID => session.nearest_keyframe_before(target)?,
            codecs::HEVC_ID => {
                let PictureDetails::ReferenceSet {
                    decode_start,
                    output: true,
                    timing,
                    ..
                } = &session.picture_references(target)?.details
                else {
                    return None;
                };
                // The hardware display contract requires one whole picture per output.
                if timing.field_sequence {
                    return None;
                }
                (*decode_start)?
            }
            // A device replay submits whole samples. It cannot yet honor
            // an operating point that omitted OBUs from the action graph.
            codecs::AV1_ID
                if analyzer_inputs::ingest::av1::selected_operating_point(
                    session,
                    frame.track_id,
                )
                .is_some() =>
            {
                return None;
            }
            codecs::AV1_ID | codecs::VP8_ID | codecs::VP9_ID | codecs::PRORES_ID => {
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
        let (format, description) = Description::resolve(session, frame, binding, anchor, in_band)?;
        let prores = if frame.codec == codecs::PRORES {
            Some(description.prores(session, frame, format)?)
        } else {
            None
        };
        let color = Self::resolve_color(session, target, format, prores)?;
        let (initialization, output) = description.output(session, frame, color, prores)?;
        let key = Configuration {
            initialization,
            source: session.source_id,
            revision: session.revision,
            track: frame.track_id,
            binding,
            format,
            output,
        };
        Some(Self {
            session,
            key,
            description,
            anchor,
            color,
            prores,
            target,
        })
    }

    /// Extend a cold replay by a bounded number of pictures for backends
    /// that must drain delayed outputs. Never prefetch beyond a new random
    /// access point, a change in binding or the original replay budgets.
    pub fn batch(
        &self,
        following: usize,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Option<Vec<Sample>> {
        let (samples, _) =
            self.batch_with_sequence(Submission::WholeSamples, following, cancelled)?;
        Some(samples)
    }

    fn batch_with_sequence(
        &self,
        submission: Submission,
        following: usize,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Option<(Vec<Sample>, framed::SequenceStart)> {
        let Replay {
            mut samples,
            mut position,
            sequence,
            remaining_records,
            mut remaining_bytes,
            ..
        } = self.plan_with_budget(None, submission, MAX_REPLAY_BYTES, cancelled)?;
        let ids = self.session.track_frames(self.key.track);
        let next = ids.partition_point(|&id| id <= self.target);
        // A skipped leading picture consumed a record but no input bytes.
        let count = following.min(remaining_records);
        let end = next.saturating_add(count).min(ids.len());
        let in_band = match self.description {
            Description::Parameters(_) => InBand::Active,
            _ => InBand::SampleEntry,
        };
        for &id in ids.range(next..end) {
            if cancelled() {
                return None;
            }
            let Some(request) = Self::prepare(self.session, id, in_band) else {
                break;
            };
            if request.key != self.key || request.anchor != self.anchor {
                break;
            }
            let Some(replay) =
                request.plan_with_budget(Some(position), submission, remaining_bytes, cancelled)
            else {
                break;
            };
            if !replay.resume || replay.samples.len() != 1 {
                break;
            }
            remaining_bytes = replay.remaining_bytes;
            position = replay.position;
            samples.extend(replay.samples);
        }
        (!cancelled()).then_some((samples, sequence))
    }

    /// Check the complete replay before submitting its first sample. An
    /// interrupted or incompatible range cannot partially advance a warm cursor.
    pub fn plan(
        &self,
        current: Option<Position>,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Option<Replay> {
        self.plan_with_budget(
            current,
            Submission::WholeSamples,
            MAX_REPLAY_BYTES,
            cancelled,
        )
    }

    /// Every physical record keeps its own byte charge, clock and source.
    fn plan_sample(
        &self,
        frame: &'a MediaFrame,
        (pts, dts): (i64, Option<i64>),
        remaining: &mut usize,
    ) -> Option<SamplePlan<'a>> {
        let session = self.session;
        let id = frame.id;
        let prefix = self.prores.and_then(|p| p.prefix);
        let len = frame
            .payload_range
            .len()
            .checked_add(prefix.as_ref().map_or(0, |p| p.len()))?;
        if !intact(frame)
            || frame.payload_range.is_empty()
            || frame.payload_range.end > session.source.len()
            || len > MAX_SAMPLE
        {
            return None;
        }
        *remaining = remaining.checked_sub(len)?;
        if let Description::Parameters(parameters) = &self.description
            && id != self.target
            && !parameters.covers(session, id)
        {
            return None;
        }
        Some(SamplePlan {
            source: &session.source,
            frame,
            prefix,
            pts,
            dts,
        })
    }

    // Charge a cross-chunk sample before materializing it, even during prefetch.
    fn plan_with_budget(
        &self,
        current: Option<Position>,
        submission: Submission,
        mut remaining: usize,
        cancelled: &mut dyn FnMut() -> bool,
    ) -> Option<Replay> {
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
        if cancelled() {
            return None;
        }
        let sequence = match (self.key.initialization, resume) {
            (Initialization::Av1(config), None) => {
                self.av1_start(config, submission, &mut remaining)?
            }
            (_, None) if &self.key.format == b"vp09" => {
                self.check_vp9_start()?;
                framed::SequenceStart::Original
            }
            _ => framed::SequenceStart::Original,
        };
        let mut samples = Vec::with_capacity(count);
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
                    let picture = session.picture_references(id)?;
                    h26x::check_avc_frame(session, picture)?;
                    if !references_available(picture, start, id) {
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
                    let PictureDetails::ReferenceSet {
                        decode_start,
                        ref timing,
                        ..
                    } = picture.details
                    else {
                        return None;
                    };
                    // A cold CRA skips leading RASLs that require an earlier GOP.
                    if id != self.target
                        && (picture.skipped_rasl() || decode_start.is_some_and(|key| key < start))
                    {
                        continue;
                    }
                    if picture.output_suppressed()
                        || timing.field_sequence
                        || decode_start.is_none()
                        || !references_available(picture, start, id)
                    {
                        return None;
                    }
                }
                b"av01" | b"vp09" => self.check_framed_record(id, cancelled)?,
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
            // A warm cursor and discarded preroll must obey the same
            // output contract as the picture that will be shown.
            if id != self.target
                && matches!(frame.codec.id()?, codecs::AVC_ID | codecs::HEVC_ID)
                && matches!(self.key.output, RequiredOutput::CodedYuv { .. })
                && h26x::yuv_output(session, id)? != self.key.output
            {
                return None;
            }
            samples.push(
                self.plan_sample(frame, (pts, dts), &mut remaining)?
                    .read()?,
            );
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
            sequence,
            samples,
            remaining_records: MAX_ANALYSIS_RECORDS - count,
            remaining_bytes: remaining,
        })
    }
}
