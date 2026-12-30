//! Walk only complete records of one track and continuity interval. The
//! provider owns its decoder and chooses the action at which to stop.
use analyzer_core::{
    AnalysisSession, ByteBacking, FrameId, InspectView, MediaFrame, SourceId, SubUnit, TrackId,
    presentation::{
        ActionKind, DecodeAction, DecodeActionId, DisplayEventId, PictureId, PictureOutput, Sample,
    },
};
use analyzer_playback::{DecodePurpose, FrameError, MAX_ANALYSIS_RECORDS};

use crate::errors::VideoIssue;
use wire_codec::{InspectFocus, InspectOptions, WireCodecError, WireDecodeWith, WireInspectWith};

pub(super) mod region;

fn same_timeline(a: &Sample, b: &Sample) -> bool {
    a.track == b.track && a.description == b.description && a.epoch == b.epoch
}

// A record can straddle a TU boundary (e.g. padding then delimiter).
// Require coverage by committed groups on the same container timeline.
fn av2_fragment(
    session: &AnalysisSession,
    record: &MediaFrame,
    key: Option<Sample>,
    current: Option<Sample>,
) -> bool {
    if record.codec != analyzer_inputs::codecs::AV2
        || session.format != analyzer_inputs::formats::IVF
        || !matches!((key, current), (Some(a), Some(b)) if b.configuration.is_none() && same_timeline(&a, &b))
        || session
            .presentation()
            .actions_for_record(record.id)
            .next()
            .is_some()
    {
        return false;
    }
    let Some(index) = analyzer_inputs::ingest::elementary::assemblies(session) else {
        return false;
    };
    let mut covered = 0;
    for &unit in &record.sub_units {
        if unit.0 as usize >= covered {
            let Some(group) = index.replay_units(unit) else {
                return false;
            };
            covered = group.end;
        }
    }
    covered != 0
}

pub(super) fn same_stream(a: &Sample, b: &Sample) -> bool {
    same_timeline(a, b) && a.configuration == b.configuration
}

pub(super) fn start(session: &AnalysisSession, id: FrameId) -> Option<FrameId> {
    let key = session.nearest_restart_before(id)?;
    continuous(sample(session, key), sample(session, id)).then_some(key)
}

// A sample starts with the preceding configuration. A sequence header in
// that same sample can replace it before the first picture is decoded.
fn sample(session: &AnalysisSession, id: FrameId) -> Option<Sample> {
    let graph = session.presentation();
    let mut sample = *graph.sample_for_record(id)?;
    if let Some(first) = graph
        .actions_for_record(id)
        .find(|a| !matches!(a.kind, ActionKind::Configure(_)))
    {
        sample.configuration = first.configuration;
    }
    Some(sample)
}

fn video_metadata(session: &AnalysisSession, record: &MediaFrame) -> bool {
    if record.kind != analyzer_core::FrameKind::Signaling
        || record.is_corrupted
        || record.is_error_propagated
    {
        return false;
    }
    let graph = session.presentation();
    graph.sample_for_record(record.id).is_none()
        && graph.actions_for_record(record.id).next().is_none()
        && session
            .queries()
            .container()
            .is_some_and(|c| c.is_video_metadata(record.id))
}

fn continuous(a: Option<Sample>, b: Option<Sample>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => same_stream(&a, &b),
        // Elementary streams have no container samples. Their indexed
        // actions carry the configuration and the provider checks each one.
        (None, None) => true,
        _ => false,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct PictureTarget {
    /// Absent for a reference replay, including a hidden producer.
    pub trigger: Option<DecodeActionId>,
    pub event: Option<DisplayEventId>,
    pub picture: PictureId,
    pub producer: DecodeActionId,
    pub record: FrameId,
}

impl PictureTarget {
    /// An explicit selection never falls through to a neighbouring display.
    /// A record selection presents the last display in bitstream order.
    pub fn display(
        s: &AnalysisSession,
        id: FrameId,
        purpose: DecodePurpose,
    ) -> Result<Self, VideoIssue> {
        let graph = s.presentation();
        let event = match purpose {
            DecodePurpose::Picture(picture) => {
                let target = Self::reconstruction(s, picture)?;
                if target.record != id
                    || graph
                        .picture(picture)
                        .is_none_or(|p| p.output == PictureOutput::Hidden)
                {
                    return Err(
                        "The selected picture is hidden or belongs to another record".into(),
                    );
                }
                // A user-requested reconstruction needs the producer's pixels.
                // Only an internal reference probe has no render action.
                return Ok(Self {
                    trigger: Some(target.producer),
                    ..target
                });
            }
            DecodePurpose::Display(display) => graph
                .display(display)
                .filter(|event| graph.action(event.trigger).is_some_and(|a| a.record == id)),
            DecodePurpose::Preview(Some(action)) => {
                let action = graph
                    .action(action)
                    .filter(|a| a.record == id)
                    .ok_or("The selected action does not belong to this record")?;
                action.display.and_then(|event| graph.display(event))
            }
            _ => graph.default_display(id),
        }
        .ok_or("No display for this selection. Hidden pictures only update decoder state")?;
        let mut target = Self::reconstruction(s, event.target?)?;
        target.trigger = Some(event.trigger);
        target.event = Some(event.id);
        Ok(target)
    }

    pub fn reconstruction(s: &AnalysisSession, picture: PictureId) -> Result<Self, &'static str> {
        let graph = s.presentation();
        let producer = graph
            .picture(picture)
            .ok_or("Missing reconstruction")?
            .producer;
        let record = graph
            .action(producer)
            .filter(|a| a.kind == ActionKind::Reconstruct(picture))
            .ok_or("Missing producer record")?
            .record;
        Ok(Self {
            trigger: None,
            event: None,
            picture,
            producer,
            record,
        })
    }
}

pub(super) struct Replay<D> {
    source: SourceId,
    revision: u64,
    track: TrackId,
    key: FrameId,
    last: FrameId,
    decoder: D,
}

impl<D> Replay<D> {
    /// Original restart and last complete record. Seek still validates the
    /// source, revision, track and continuity before reusing this cursor.
    pub(super) fn record_bounds(&self) -> (FrameId, FrameId) {
        (self.key, self.last)
    }
}

pub(super) enum ReplayGoal {
    Picture(DecodePurpose),
    /// A provider may attempt to display a marked record. It must still
    /// decode each input successfully. No state may escape this cold seek.
    BestEffortPreview,
    /// The last physical input the inspector must read. Some codecs can
    /// stop at the selected unit, others consume the complete picture.
    /// Partial syntax never becomes a playback checkpoint.
    UnitSyntax {
        through: FrameId,
    },
}

pub(super) struct Seek<'a> {
    pub session: &'a AnalysisSession,
    pub target: &'a MediaFrame,
    /// Force replay of a redisplayed picture if it must be inspected.
    pub observe_from: FrameId,
    pub goal: ReplayGoal,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Configuration {
    Fixed,
    PerUnit,
}

impl Configuration {
    fn accepts(self, a: Option<Sample>, b: Option<Sample>) -> bool {
        match (self, a, b) {
            (Self::PerUnit, Some(a), Some(b))
                if a.configuration.is_some() && b.configuration.is_some() =>
            {
                same_timeline(&a, &b)
            }
            _ => continuous(a, b),
        }
    }
}

pub(super) struct ReplayPlan<D> {
    pub configuration: Configuration,
    pub anchor: Option<FrameId>,
    /// Fork the decoder at the target so another point on the same picture
    /// can reuse the verified prefix. Ordinary playback need not be clonable.
    pub fork: Option<fn(&D) -> D>,
}

impl Seek<'_> {
    pub fn run<D: Default>(
        self,
        cursor: &mut Option<Box<Replay<D>>>,
        cancelled: impl FnMut() -> bool,
        blocked: &mut Option<FrameId>,
        push: impl FnMut(&mut D, &MediaFrame, &mut dyn FnMut() -> bool) -> Result<bool, VideoIssue>,
    ) -> Result<(), FrameError> {
        self.run_from(
            ReplayPlan {
                configuration: Configuration::Fixed,
                anchor: None,
                fork: None,
            },
            cursor,
            cancelled,
            blocked,
            push,
        )
    }

    /// A provider resolving parameter sets at every unit can replay a change
    /// from a cold decoder. That decoder verifies compatibility before using
    /// earlier pictures. The sample description and epoch still have to match.
    /// Leading pictures can depend on a validated, earlier restart.
    pub fn run_from<D: Default>(
        self,
        plan: ReplayPlan<D>,
        cursor: &mut Option<Box<Replay<D>>>,
        mut cancelled: impl FnMut() -> bool,
        blocked: &mut Option<FrameId>,
        mut push: impl FnMut(&mut D, &MediaFrame, &mut dyn FnMut() -> bool) -> Result<bool, VideoIssue>,
    ) -> Result<(), FrameError> {
        let Self {
            session,
            target,
            observe_from,
            goal,
        } = self;
        let ReplayPlan {
            configuration,
            anchor,
            fork,
        } = plan;
        if fork.is_some()
            && (observe_from != target.id
                || !matches!(goal, ReplayGoal::Picture(DecodePurpose::Analysis)))
        {
            return Err(
                VideoIssue::Invalid("Probe requires a single analysis target")
                    .at(target.id, "picture.seek"),
            );
        }
        let syntax = matches!(goal, ReplayGoal::UnitSyntax { .. });
        let best_effort = matches!(goal, ReplayGoal::BestEffortPreview);
        let fail = |msg| VideoIssue::Invalid(msg).at(target.id, "picture.seek");
        let target_sample = sample(session, target.id);
        let candidate = session
            .nearest_restart_before(anchor.unwrap_or(target.id))
            .filter(|&id| configuration.accepts(sample(session, id), target_sample));
        if let Some(anchor) = anchor
            && (anchor > observe_from
                || candidate != Some(anchor)
                || session.frame(anchor).is_none_or(|frame| {
                    frame.track_id != target.track_id || frame.codec != target.codec
                }))
        {
            return Err(fail("Invalid picture replay anchor"));
        }
        let key = match candidate {
            Some(id) => id,
            // A cold codec can still read the independent fields of a
            // missing-reference instruction or an incomplete first key.
            None if syntax => target.id,
            None => {
                return Err(fail(
                    "Missing restart point in this configuration and continuity interval",
                ));
            }
        };
        if observe_from < key || observe_from > target.id {
            return Err(fail(
                "Reconstruction is outside the current replay interval",
            ));
        }
        let key_sample = sample(session, key);
        let checkpoint = !syntax && !best_effort && continuous(key_sample, target_sample);
        let track = session.track_frames(target.track_id);
        let first = track.partition_point(|&id| id < key);
        let end = track.partition_point(|&id| id <= target.id);
        // Actions run on their starting record but may consume later units.
        // Use the first excluded record on this track, counting intervening
        // metadata without charging other tracks or walking a long unit list.
        let exceeds_budget = |from: usize| {
            let Some(&limit) = track.get(from.saturating_add(MAX_ANALYSIS_RECORDS)) else {
                return false;
            };
            match goal {
                ReplayGoal::UnitSyntax { through } => target.id.max(through) >= limit,
                ReplayGoal::Picture(DecodePurpose::Analysis) | ReplayGoal::BestEffortPreview => {
                    target.id >= limit
                        || (configuration == Configuration::PerUnit
                            && analyzer_inputs::ingest::elementary::assemblies(session)
                                .is_some_and(|index| {
                                    track
                                        .range(first..end)
                                        .flat_map(|&id| index.for_record(id))
                                        .filter_map(|f| f.group.clone().next_back())
                                        .filter_map(|i| {
                                            session.sub_unit(analyzer_core::SubUnitId(i as u32))
                                        })
                                        .any(|u| u.frame_id >= limit)
                                }))
                        || track
                            .range(first..end)
                            .flat_map(|&id| session.presentation().actions_for_record(id))
                            .filter_map(|action| session.action_last_record(action.id))
                            .any(|id| id >= limit)
                }
                ReplayGoal::Picture(_) => false,
            }
        };
        if exceeds_budget(first) {
            return Err(FrameError::replay_limit(target.id));
        }

        // Never return partially advanced state to the worker. In particular,
        // a stop inside a multi-picture sample is not a record checkpoint.
        let prior = cursor.take().filter(|r| {
            if !checkpoint
                || r.source != session.source_id
                || r.track != target.track_id
                || !(r.revision == session.revision || session.extends_revision(r.revision))
                || r.last >= observe_from
            {
                return false;
            }
            if r.key == key {
                return true;
            }
            // A provider with an explicit restart may need the preceding
            // interval again for leading pictures. Keep a continuous cursor
            // across that restart, retaining its true original anchor. A
            // cursor started later cannot supply the earlier dependencies.
            if anchor.is_none() || r.key > key || !continuous(sample(session, r.last), key_sample) {
                return false;
            }
            let next = track.partition_point(|&id| id <= r.last);
            if next >= first {
                return true;
            }
            // Only metadata may separate the last decoded record from the
            // new restart. Prefer a cold seek to extending the work budget.
            if first - next > MAX_ANALYSIS_RECORDS || exceeds_budget(next) {
                return false;
            }
            track.range(next..first).all(|&id| {
                session.frame(id).is_some_and(|f| {
                    f.codec == target.codec
                        && !f.is_corrupted
                        && !f.is_error_propagated
                        && matches!(
                            f.kind,
                            analyzer_core::FrameKind::Config | analyzer_core::FrameKind::Signaling
                        )
                        && {
                            let current = sample(session, id);
                            video_metadata(session, f)
                                || (f.kind == analyzer_core::FrameKind::Config && current.is_none())
                                || continuous(current, key_sample)
                        }
                })
            })
        });
        let cold = prior.is_none();
        let mut last = prior.as_ref().map(|r| r.last);
        let from = prior
            .as_ref()
            .map_or(first, |r| track.partition_point(|&id| id <= r.last));
        let mut replay = prior.unwrap_or_else(|| {
            Box::new(Replay {
                source: session.source_id,
                revision: session.revision,
                track: target.track_id,
                key,
                last: key,
                decoder: D::default(),
            })
        });
        let mut interrupted = false;
        let mut stop = || {
            interrupted |= cancelled();
            interrupted
        };
        for &id in track.range(from..end) {
            if stop() {
                return Err(VideoIssue::Cancelled.at(id, "picture.replay"));
            }
            let result = (|| {
                let record = session.frame(id).ok_or("Missing picture record")?;
                if (record.is_corrupted || record.is_error_propagated)
                    && !(syntax && id == target.id)
                    && (!best_effort || record.kind == analyzer_core::FrameKind::Config)
                {
                    return Err("Damaged data. A new restart point is required".into());
                }
                // Keep metadata in the physical replay window and poll for
                // cancellation, but never pass it to an access-unit decoder.
                if record.codec == target.codec && video_metadata(session, record) {
                    return Ok(true);
                }
                // A standalone sequence header is a record, not a sample.
                // It still consumes the replay budget. The next coded unit
                // resolves the replacement before the codec can use it.
                let current = sample(session, id);
                let header = configuration == Configuration::PerUnit
                    && record.kind == analyzer_core::FrameKind::Config
                    && current.is_none();
                if record.codec != target.codec
                    || (!header
                        && !configuration.accepts(key_sample, current)
                        && !(configuration == Configuration::PerUnit
                            && av2_fragment(session, record, key_sample, current)))
                {
                    return Err(
                        "Reference crosses a track, configuration or discontinuity boundary".into(),
                    );
                }
                // An excluded MP4 sample is still a physical key or delta.
                // Charge it to the replay window and enforce continuity above.
                // The next selected picture replays its syntax, without pixels.
                if id != target.id
                    && record.codec == analyzer_inputs::codecs::AV2
                    && analyzer_inputs::ingest::elementary::assemblies(session)
                        .is_some_and(|i| i.excluded_av2_sample(session.format, record))
                {
                    return Ok(true);
                }
                if id == target.id
                    && let Some(fork) = fork
                {
                    return push(&mut fork(&replay.decoder), record, &mut stop);
                }
                push(&mut replay.decoder, record, &mut stop)
            })();
            if stop() {
                return Err(VideoIssue::Cancelled.at(id, "picture.replay"));
            }
            match result {
                Ok(true) if id != target.id || fork.is_none() => last = Some(id),
                Ok(true) => {}
                Ok(false) if id == target.id => return Ok(()),
                Ok(false) => return Err(fail("Incomplete prerequisite record")),
                Err(error) => {
                    if cold && !best_effort && id < target.id {
                        *blocked = Some(id);
                    }
                    return Err(error.at(id, "picture.decode"));
                }
            }
        }
        if checkpoint && let Some(last) = last {
            replay.last = last;
            replay.revision = session.revision;
            *cursor = Some(replay);
        }
        Ok(())
    }
}

/// On a cold, bounded replay only the requested unit uses a tracing cursor.
/// A failed target still returns its syntax prefix and precise diagnostics.
/// A failed prerequisite cannot establish the context for that target.
pub(super) struct SyntaxInput<'a> {
    session: &'a AnalysisSession,
    unit: &'a SubUnit,
    selected: bool,
    focus: Option<InspectFocus>,
}

impl SyntaxInput<'_> {
    pub fn read<T, C, E>(self, ctx: C) -> Result<Option<InspectView>, VideoIssue>
    where
        T: WireDecodeWith<C, Error = E> + WireInspectWith<C, Error = E>,
        E: From<WireCodecError> + Into<VideoIssue> + std::fmt::Display,
    {
        let range = self.unit.byte_range.clone();
        let bytes = self.session.source.slice_bytes(range.clone())?;
        if !self.selected {
            T::decode_with_exact(bytes, ctx).map_err(Into::into)?;
            return Ok(None);
        }
        // Leave space for the enclosing record and the other partitions.
        // A later byte can be resolved directly without building earlier pages.
        let options = InspectOptions::new()
            .with_arithmetic_page(self.focus.unwrap_or(InspectFocus::Byte(0)), 2048);
        let report = T::inspect_bytes_with_options(bytes.clone(), ctx, options);
        let error = report.parsed.err().map(|e| {
            e.into()
                .at(self.unit.frame_id, "picture.inspect")
                .summary()
                .to_owned()
        });
        let backing = ByteBacking::StreamSlice {
            outer_range: range.clone(),
            layer_range: range,
        };
        Ok(Some(InspectView::new(
            self.session,
            self.unit.inspect_target,
            &self.unit.label,
            backing,
            bytes,
            report.tree,
            error,
        )))
    }
}

/// Resolve the action owner first. In AV1 a tile can be in a later record,
/// and in a superframe the requested member may be hidden or redisplayed.
pub(super) fn inspect_unit<D: Default>(
    session: &AnalysisSession,
    unit: &SubUnit,
    focus: Option<InspectFocus>,
    cancelled: &mut dyn FnMut() -> bool,
    mut read: impl FnMut(
        &mut D,
        &DecodeAction,
        SyntaxInput<'_>,
        &mut dyn FnMut() -> bool,
    ) -> Result<Option<InspectView>, VideoIssue>,
) -> Result<InspectView, FrameError> {
    let invalid =
        || VideoIssue::Invalid("Missing indexed picture unit").at(unit.frame_id, "picture.inspect");
    let graph = session.presentation();
    let action = graph.action_for_unit(unit.id).ok_or_else(invalid)?;
    let target = session.frame(action.record).ok_or_else(invalid)?;
    if session.sub_unit(unit.id) != Some(unit)
        || target.track_id != action.track
        || matches!(focus, Some(InspectFocus::Byte(byte)) if byte >= unit.byte_range.len())
    {
        return Err(invalid());
    }
    let seek = Seek {
        session,
        target,
        observe_from: target.id,
        goal: ReplayGoal::UnitSyntax {
            through: unit.frame_id,
        },
    };
    let mut selected = None;
    seek.run(&mut None, cancelled, &mut None, |decoder, record, stop| {
        for a in graph.actions_for_record(record.id) {
            if matches!(a.kind, ActionKind::Configure(_)) {
                continue;
            }
            if let ActionKind::Unresolved(reason) = a.kind
                && a.id != action.id
            {
                return Err(reason.into());
            }
            for &id in &a.units {
                if stop() {
                    return Err(VideoIssue::Cancelled);
                }
                let current = session.sub_unit(id).ok_or("Missing prerequisite unit")?;
                let owner = session
                    .frame(current.frame_id)
                    .ok_or("Missing unit owner")?;
                if owner.track_id != target.track_id
                    || owner.codec != target.codec
                    || (id != unit.id && (owner.is_corrupted || owner.is_error_propagated))
                {
                    return Err("Invalid picture unit history".into());
                }
                let input = SyntaxInput {
                    session,
                    unit: current,
                    selected: id == unit.id,
                    focus,
                };
                if let Some(view) = read(decoder, a, input, stop)? {
                    selected = Some(view);
                    return Ok(false);
                }
            }
        }
        Ok(true)
    })?;
    selected.ok_or_else(invalid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use analyzer_core::{
        TrackId,
        presentation::{ConfigurationId, SampleId},
    };

    const COLOR_INFO: &[u8] = b"\x02\x00\x0bonColorInfo\x03\x00\x00\x09";
    const VP9: &[u8] = include_bytes!("../tests/vp9.ivf");

    // Keep a key and its dependent picture on the same video track.
    fn flv(video: &'static [u8], fourcc: &[u8; 4], middle: u8, count: usize) -> AnalysisSession {
        use analyzer_inputs::Inputs;
        use tokio_util::bytes::{BufMut, BytesMut};

        let source = Inputs::from_bytes("source.ivf", video.into(), None).unwrap();
        let mut file = BytesMut::from(&b"FLV\x01\x01\0\0\0\x09\0\0\0\0"[..]);
        let mut tag = |kind, payload: &[u8]| {
            let length = 5 + payload.len();
            file.put_u8(9);
            file.put_uint(length as u64, 3);
            file.put_bytes(0, 7);
            file.put_u8(kind);
            file.extend_from_slice(fourcc);
            file.extend_from_slice(payload);
            file.put_u32((length + 11) as u32);
        };
        tag(0x93, &video[source.frames[0].payload_range.clone()]);
        for _ in 0..count {
            tag(middle, if middle == 0x94 { COLOR_INFO } else { &[] });
        }
        tag(0xa3, &video[source.frames[1].payload_range.clone()]);
        Inputs::from_bytes("metadata.flv", file.freeze(), None).unwrap()
    }

    #[test]
    fn video_metadata_preserves_preview_references_and_lazy_syntax() {
        use crate::{DecodeState, VideoDecoder, playback};
        for (video, fourcc) in [
            (VP9, b"vp09"),
            (include_bytes!("../tests/vp8.ivf").as_slice(), b"vp08"),
            (include_bytes!("../tests/av1.ivf").as_slice(), b"av01"),
        ] {
            let base = flv(video, fourcc, 0x94, 0);
            let s = flv(video, fourcc, 0x94, 1);
            let meta = &s.frames[1];
            assert_eq!(meta.kind, analyzer_core::FrameKind::Signaling);
            assert_eq!(
                s.source.slice(meta.payload_range.clone()).unwrap(),
                COLOR_INFO
            );
            assert!(s.presentation().sample_for_record(meta.id).is_none());
            let id = FrameId(2);
            let mut decoder = playback().video();
            let DecodeState::Ready(expected) = decoder.decode_frame(&base, FrameId(1)) else {
                panic!("missing reference output");
            };
            let preview = decoder.decode_frame(&s, id);
            let DecodeState::Ready(actual) = preview else {
                panic!("metadata interrupted playback for {fourcc:?}: {preview:?}");
            };
            assert_eq!(expected.planes, actual.planes);
            let uses = |s, id| {
                playback()
                    .video()
                    .scan_pictures(s, id, || false)
                    .unwrap()
                    .unwrap()
            };
            assert_eq!(uses(&s, id), uses(&base, FrameId(1)));
            let (unit, inspect) = s
                .sub_units_of(id)
                .into_iter()
                .find_map(|unit| Some((unit, playback().unit_inspector(&s, unit.id)?)))
                .unwrap();
            let view = inspect(&s, unit, None, &mut || false).unwrap();
            assert_eq!(view.error_message, None);
            assert_eq!(
                view.raw_bytes.as_ref(),
                s.source.slice(unit.byte_range.clone()).unwrap()
            );
        }
    }

    #[test]
    fn video_metadata_counts_towards_replay_and_cannot_hide_damage() {
        use crate::{DecodeState, VideoDecoder, playback};
        let mut decoder = playback().video();
        let limit = MAX_ANALYSIS_RECORDS;
        for count in [limit - 2, limit - 1] {
            let session = flv(VP9, b"vp09", 0x94, count);
            let id = session.frames.last().unwrap().id;
            let uses = decoder.scan_pictures(&session, id, || false).unwrap();
            if count == limit - 2 {
                assert_eq!(uses.unwrap().len(), 1);
            } else {
                assert!(uses.unwrap_err().is_replay_limit());
            }
            assert!(matches!(
                decoder.decode_frame(&session, id),
                DecodeState::Ready(_)
            ));
        }

        let mut damaged = flv(VP9, b"vp09", 0x94, 1);
        damaged.frames[1].is_corrupted = true;
        let (state, blocked) = decoder.decode_for_scan(&damaged, FrameId(2), || false);
        assert!(matches!(state, DecodeState::Undecodable { .. }));
        assert_eq!(blocked, Some(FrameId(1)));
    }

    #[test]
    fn video_sequence_end_rejects_a_warm_reference_until_the_next_key() {
        use crate::{DecodeState, VideoDecoder, playback};
        let end = flv(VP9, b"vp09", 0x92, 1);
        // Append the original key, including its PreviousTagSize.
        let mut file = end.source.as_slice().to_vec();
        file.extend_from_within(end.frames[0].byte_range.start..end.frames[1].byte_range.start);
        let s = analyzer_inputs::Inputs::from_bytes("end.flv", file.into(), None).unwrap();
        assert_eq!(s.frames[1].kind, analyzer_core::FrameKind::Signaling);
        let mut decoder = playback().video();
        let DecodeState::Ready(first) = decoder.decode_frame(&s, FrameId(0)) else {
            panic!("missing first key");
        };
        assert_eq!(s.nearest_restart_before(FrameId(2)), None);
        assert!(!decoder.supports_thumbnail(&s, FrameId(2)));
        let (state, blocked) = decoder.decode_for_scan(&s, FrameId(2), || false);
        assert!(matches!(state, DecodeState::Undecodable { .. }));
        assert_eq!(blocked, None);
        let DecodeState::Ready(next) = decoder.decode_frame(&s, FrameId(3)) else {
            panic!("new sequence could not restart");
        };
        assert_eq!(first.planes, next.planes);
    }

    #[test]
    fn cancelling_between_metadata_records_discards_the_partial_cursor() {
        let session = flv(VP9, b"vp09", 0x94, 3);
        let target = session.frames.last().unwrap();
        let mut cursor = None;
        let mut polls = 0;
        let mut visited = vec![];
        let mut blocked = None;
        let error = Seek {
            session: &session,
            target,
            observe_from: target.id,
            goal: ReplayGoal::Picture(DecodePurpose::Analysis),
        }
        .run_from(
            ReplayPlan {
                configuration: Configuration::PerUnit,
                anchor: Some(FrameId(0)),
                fork: None,
            },
            &mut cursor,
            || {
                polls += 1;
                polls == 5
            },
            &mut blocked,
            |_: &mut (), frame, _| {
                visited.push(frame.id);
                Ok(true)
            },
        )
        .unwrap_err();
        assert_eq!(error.frame_id(), FrameId(2));
        assert_eq!(error.stage(), "picture.replay");
        assert_eq!(visited, [FrameId(0)]);
        assert!(cursor.is_none());
        assert_eq!(blocked, None);
    }

    #[test]
    fn probes_fork_whole_records_and_only_cache_the_successful_prefix() {
        use std::cell::Cell;

        let session = analyzer_inputs::Inputs::from_source(
            analyzer_core::ByteSource::from_bytes(
                "probe.h265",
                include_bytes!("../tests/open_gop.h265").as_slice().into(),
            ),
            analyzer_inputs::formats::HEVC_ANNEX_B,
        )
        .unwrap();
        let mut pictures = session
            .frames
            .iter()
            .filter(|f| session.picture_references(f.id).is_some());
        let first = pictures.next().unwrap();
        let second = pictures.next().unwrap();
        assert_eq!(
            session.picture_references(second.id).unwrap().slices.len(),
            2
        );

        #[derive(Clone, Copy, PartialEq)]
        enum End {
            Complete,
            Partial,
            Failed,
            Cancelled,
        }
        let mut cursor: Option<Box<Replay<Vec<FrameId>>>> = None;
        let probe = |cursor: &mut Option<Box<Replay<Vec<FrameId>>>>, target: &MediaFrame, end| {
            let mut visited = Vec::new();
            let cancelled = Cell::new(false);
            let mut blocked = None;
            let result = Seek {
                session: &session,
                target,
                observe_from: target.id,
                goal: ReplayGoal::Picture(DecodePurpose::Analysis),
            }
            .run_from(
                ReplayPlan {
                    configuration: Configuration::PerUnit,
                    anchor: Some(first.id),
                    fork: Some(Clone::clone),
                },
                cursor,
                || cancelled.get(),
                &mut blocked,
                |state, frame, stop| {
                    assert!(!state.contains(&frame.id));
                    visited.push(frame.id);
                    state.push(frame.id);
                    if frame.id == target.id {
                        match end {
                            End::Cancelled => {
                                cancelled.set(true);
                                assert!(stop());
                                cancelled.set(false);
                            }
                            End::Partial => return Ok(false),
                            End::Failed => return Err("target rejected".into()),
                            End::Complete => {}
                        }
                    }
                    Ok(true)
                },
            );
            assert_eq!(result.is_err(), matches!(end, End::Failed | End::Cancelled));
            assert_eq!(blocked, None);
            visited
        };
        // No earlier record belongs to the first picture's interval.
        assert_eq!(probe(&mut cursor, first, End::Complete), [first.id]);
        assert!(cursor.is_none());
        for outcome in [End::Cancelled, End::Partial, End::Failed] {
            assert_eq!(
                probe(&mut cursor, second, End::Complete),
                [first.id, second.id]
            );
            assert_eq!(probe(&mut cursor, second, End::Complete), [second.id]);
            let prior = cursor.as_ref().unwrap();
            assert_eq!(prior.last, first.id);
            assert_eq!(prior.decoder, [first.id]);
            // A replaced prefix at the same source and frame IDs is cold.
            cursor.as_mut().unwrap().revision = u64::MAX;
            assert_eq!(
                probe(&mut cursor, second, End::Complete),
                [first.id, second.id]
            );
            assert_eq!(probe(&mut cursor, second, outcome), [second.id]);
            assert!(cursor.is_none());
        }
    }

    #[test]
    fn an_explicit_anchor_must_be_a_real_restart_even_for_partial_syntax() {
        let session = analyzer_inputs::Inputs::from_bytes(
            "replay.h264",
            include_bytes!("../tests/avc_cabac.h264").as_slice().into(),
            Some(std::path::Path::new("replay.h264")),
        )
        .unwrap();
        let target = session
            .frames
            .iter()
            .rev()
            .find(|f| f.kind == analyzer_core::FrameKind::VideoDelta)
            .unwrap();
        let start = session.nearest_restart_before(target.id).unwrap();
        assert!(start < target.id);
        let mut visited = Vec::new();
        let mut cursor = None;
        let mut blocked = None;
        for anchor in [target.id, FrameId(u32::MAX), start] {
            let result = Seek {
                session: &session,
                target,
                observe_from: target.id,
                goal: ReplayGoal::UnitSyntax { through: target.id },
            }
            .run_from(
                ReplayPlan {
                    configuration: Configuration::PerUnit,
                    anchor: Some(anchor),
                    fork: None,
                },
                &mut cursor,
                || false,
                &mut blocked,
                |_: &mut (), frame, _| {
                    visited.push(frame.id);
                    Ok(true)
                },
            );
            assert!(blocked.is_none());
            assert!(cursor.is_none(), "partial syntax cannot seed a checkpoint");
            if anchor != start {
                assert!(
                    result
                        .unwrap_err()
                        .summary()
                        .contains("Invalid picture replay anchor")
                );
                assert!(visited.is_empty());
            } else {
                result.unwrap();
                assert_eq!(visited.first(), Some(&start));
                assert_eq!(visited.last(), Some(&target.id));
            }
        }
    }

    #[test]
    fn references_require_a_continuous_sample_history() {
        let a = Sample {
            id: SampleId(0),
            record: FrameId(0),
            track: TrackId(1),
            epoch: Some(2),
            description: Some(3),
            configuration: Some(ConfigurationId(4)),
        };
        let b = Sample {
            id: SampleId(1),
            record: FrameId(1),
            ..a
        };
        assert!(same_stream(&a, &b));
        for other in [
            Sample {
                track: TrackId(2),
                ..b
            },
            Sample {
                epoch: Some(3),
                ..b
            },
            Sample {
                description: Some(4),
                ..b
            },
            Sample {
                configuration: None,
                ..b
            },
            Sample {
                configuration: Some(ConfigurationId(5)),
                ..b
            },
        ] {
            assert!(!same_stream(&a, &other));
            assert!(!Configuration::Fixed.accepts(Some(a), Some(other)));
            assert_eq!(
                Configuration::PerUnit.accepts(Some(a), Some(other)),
                other.configuration == Some(ConfigurationId(5))
            );
        }
    }
}
