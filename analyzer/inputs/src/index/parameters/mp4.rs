//! Project a successful interpreter transaction while the original sample,
//! selected description and NAL ordinals are still available. Never queue
//! or replay the adapter's journal in the published analysis session.

use super::{
    BoundaryKind, Owners, ParameterEffect, ParameterPhase, ParameterSnapshot, ParameterTimeline,
    Position, VideoParameters,
};
use crate::ingest::presentation::InBandConfiguration;
use crate::{DescriptionId, FrameId, MediaFrame, SubUnitId, TrackId, codecs};
use codec_common::video::{
    InbandParameterSets, ParameterEvent, ParameterKey, ParameterKind, ParameterPhase as Phase,
    ParameterSetsRef, VideoConfig,
};
use imbl::HashMap;
use mp4_adapter::demux::{InbandConfigOutcome, ParameterSnapshot as Committed, SampleParameters};
use std::sync::Arc;

impl From<Committed> for VideoParameters {
    fn from(sets: Committed) -> Self {
        match sets {
            Committed::Avc(sets) => Self::Avc(Arc::new(sets)),
            Committed::Hevc(sets) => Self::Hevc(Arc::new(sets)),
        }
    }
}

#[derive(Clone, Debug, Default)]
struct Track {
    // The original stsd owners survive in-band replacement of the same ID.
    // A retry must start from the description, never the last override.
    description: Option<(DescriptionId, Owners)>,
    // Only the last installed version of each slot can contribute to an
    // eventual publication. Repetitions never become new owners.
    pending: HashMap<ParameterKey, SubUnitId>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct Mp4Parameters {
    tracks: HashMap<TrackId, Track>,
    pub(crate) committed: super::ContainerParameters,
}

impl Mp4Parameters {
    pub(crate) fn resets_description(&self, frame: FrameId) -> bool {
        self.committed
            .publications
            .get(&frame)
            .is_some_and(|commit| commit.reset)
    }

    /// A physical header is already validated by the adapter. Seed from
    /// the same typed decoder record, including any hvcC array ordering,
    /// without re-decoding bytes or replaying its mounted children.
    pub(crate) fn record_description(
        &mut self,
        frame: &MediaFrame,
        description: DescriptionId,
        config: &VideoConfig,
    ) {
        let timeline = match frame.codec {
            codecs::AVC => self.committed.avc.entry(frame.track_id).or_default(),
            codecs::HEVC => self.committed.hevc.entry(frame.track_id).or_default(),
            _ => return,
        };
        let start = frame.payload_range.start;
        let mut base = ParameterSnapshot::default();
        let _ = InbandParameterSets::from_config_with(config, |event| match event {
            ParameterEvent::Change {
                ordinal, effect, ..
            } => timeline.apply(
                &mut base,
                Position {
                    frame: frame.id,
                    unit: frame.sub_units.first().copied(),
                    ordinal,
                    before: start,
                    after: frame.payload_range.end,
                },
                ParameterPhase::Description,
                effect,
            ),
            ParameterEvent::Snapshot { sets, .. } => {
                base.sets = match sets {
                    ParameterSetsRef::Avc(sets) => VideoParameters::Avc(Arc::new(sets.clone())),
                    ParameterSetsRef::Hevc(sets) => VideoParameters::Hevc(Arc::new(sets.clone())),
                };
            }
        });
        self.tracks.insert(
            frame.track_id,
            Track {
                description: Some((description, base.slots.clone())),
                ..Default::default()
            },
        );
        timeline.record_frame(frame.id, start, base);
    }

    pub(crate) fn record_sample(
        &mut self,
        frame: &MediaFrame,
        description: DescriptionId,
        config: Option<FrameId>,
        batch: SampleParameters,
    ) {
        if batch.is_empty() {
            return;
        }
        let timeline = match frame.codec {
            codecs::AVC => self.committed.avc.entry(frame.track_id).or_default(),
            codecs::HEVC => self.committed.hevc.entry(frame.track_id).or_default(),
            _ => return,
        };
        let state = self.tracks.entry(frame.track_id).or_default();
        if let Some(publication) = state.commit(timeline, frame, description, config, batch) {
            self.committed.publications.insert(frame.id, publication);
        }
    }
}

impl Track {
    fn begin(
        &mut self,
        timeline: &mut ParameterTimeline,
        at: Position,
        description: DescriptionId,
        config: Option<FrameId>,
        batch: &mut SampleParameters,
    ) -> ParameterSnapshot {
        let Some(base) = batch.description.take() else {
            if batch.reset {
                *self = Self::default();
                return ParameterSnapshot::default();
            }
            return timeline
                .snapshot(at.frame, at.before)
                .cloned()
                .unwrap_or_default();
        };
        self.pending.clear();
        let mut initial = ParameterSnapshot {
            sets: base.snapshot.into(),
            ..Default::default()
        };
        if let Some((id, owners)) = &self.description
            && *id == description
        {
            initial.slots = owners.clone();
            return initial;
        }
        // A simultaneous description switch and in-band replacement emits
        // just one synthetic configuration. Its init/track/slot and ordinal
        // locate the original record without inventing a physical unit.
        if let Some(frame) = config {
            for change in base.changes {
                timeline.apply(
                    &mut initial,
                    Position {
                        frame,
                        ordinal: change.ordinal,
                        ..at
                    },
                    ParameterPhase::Description,
                    change.effect,
                );
            }
        } else {
            timeline.omit(at.frame, base.changes.len());
        }
        if base.omitted > 0 {
            timeline.omit(config.unwrap_or(at.frame), base.omitted);
            initial.slots.clear();
        }
        self.description = Some((description, initial.slots.clone()));
        initial
    }

    // Even a deduplicated record settles the declarations it includes.
    // A suspended AVC PPS can enter a later avcC without another installation.
    fn finish_prefix(
        &mut self,
        outcome: InbandConfigOutcome,
        reset: bool,
        sets: &VideoParameters,
    ) -> Option<InBandConfiguration> {
        let mut units = match outcome {
            InbandConfigOutcome::NoCandidate => return None,
            InbandConfigOutcome::Unchanged => None,
            InbandConfigOutcome::Published => Some(Vec::new()),
        };
        self.pending.retain(|key, unit| {
            if key.kind == ParameterKind::Pps
                && let VideoParameters::Avc(sets) = sets
                && sets.decoder_ebsp(key.id).is_none()
            {
                return true;
            }
            if let Some(units) = &mut units {
                units.push(*unit);
            }
            false
        });
        let mut units = units?;
        units.sort_unstable_by_key(|id| id.0);
        units.dedup();
        Some(InBandConfiguration {
            reset,
            units: units.into(),
        })
    }

    fn commit(
        &mut self,
        timeline: &mut ParameterTimeline,
        frame: &MediaFrame,
        description: DescriptionId,
        config: Option<FrameId>,
        mut batch: SampleParameters,
    ) -> Option<InBandConfiguration> {
        let start = frame.payload_range.start;
        let end = frame.payload_range.end;
        let position = Position {
            frame: frame.id,
            unit: None,
            ordinal: 0,
            before: start,
            after: end,
        };
        let mut next = self.begin(timeline, position, description, config, &mut batch);
        timeline.omit(frame.id, batch.omitted);
        let mut publication = None;
        for (phase, visibility, boundary, snapshot) in [
            (Phase::Prefix, ParameterPhase::Prefix, start, batch.current),
            (Phase::Tail, ParameterPhase::Tail, end, batch.deferred),
        ] {
            for change in batch.changes.iter().filter(|c| c.phase == phase) {
                let unit = frame.sub_units.get(change.ordinal).copied();
                let at = Position {
                    unit,
                    ordinal: change.ordinal,
                    ..position
                };
                timeline.apply(&mut next, at, visibility, change.effect);
                match change.effect {
                    ParameterEffect::Installed(key) => {
                        self.pending.remove(&key);
                        if let Some(owner) = next.slots.get(&key)
                            && let Some(unit) = owner.unit
                        {
                            self.pending.insert(key, unit);
                        }
                    }
                    ParameterEffect::Invalidated(key) => {
                        self.pending.remove(&key);
                    }
                    _ => {}
                }
            }
            if let Some(sets) = snapshot {
                next.sets = sets.into();
            } else if phase == Phase::Tail {
                break;
            }
            if batch.omitted > 0
                && (phase == Phase::Tail || batch.first_omitted_phase != Some(Phase::Tail))
            {
                // The missing suffix might have overwritten any of these
                // owners. Losing tail evidence cannot affect this picture.
                next.slots.clear();
                self.pending.clear();
            }
            let kind = match (phase, batch.first_tail_ordinal) {
                (Phase::Prefix, _) => BoundaryKind::Picture,
                (Phase::Tail, Some(first)) => BoundaryKind::Tail(first),
                _ => BoundaryKind::Sequential,
            };
            timeline.record_boundary(frame.id, boundary, next.clone(), kind);
            if phase == Phase::Prefix {
                publication = self.finish_prefix(batch.inband_config, batch.reset, &next.sets);
            }
        }
        publication
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Inputs, RecordContext, index::BuiltinSession, presentation::PresentationIndex};

    #[test]
    fn field_pairing_uses_generation_continuity_even_when_no_origins_were_retained() {
        let bytes = include_bytes!("../../../../decode/tests/paff-pps.mp4");
        let session = Inputs::from_bytes("fields.mp4", bytes.as_slice().into(), None).unwrap();
        let configs = &session.builtin().unwrap().container_configs;
        let original = &configs.mp4.parameters;
        assert!(
            original
                .committed
                .publications
                .values()
                .any(|update| !update.units.is_empty())
        );
        let replay = |parameters: &Mp4Parameters| {
            let mut providers = crate::index::analyzers();
            let mut graph = PresentationIndex::default();
            parameters.committed.bind(&mut providers);
            for frame in &session.frames {
                let m = configs.metadata(frame.id);
                providers
                    .observe(
                        RecordContext {
                            format: session.format,
                            frame,
                            source: &session.source,
                            units: &session.sub_units,
                            projected: None,
                            sample: m.sample,
                            epoch: m.binding.and_then(|b| b.discontinuity),
                            description: m.description,
                            exclude_clock: false,
                        },
                        &mut graph,
                    )
                    .unwrap();
            }
            providers.finish(&mut graph);
            graph
        };
        let mut trimmed = original.clone();
        for (_, update) in trimmed.committed.publications.iter_mut() {
            update.units = Arc::from([]);
        }
        let retained = replay(&trimmed);
        assert_eq!(retained.pictures().len(), 2);
        assert!(
            retained
                .pictures()
                .iter()
                .eq(session.presentation().pictures().iter())
        );
        assert!(
            retained
                .displays()
                .iter()
                .eq(session.presentation().displays().iter())
        );
        assert!(
            retained
                .configurations()
                .iter()
                .skip(1)
                .all(|c| c.units.is_empty())
        );
        // An actual reset between fields must not be treated like an
        // omitted origin, even with matching description and generation.
        for (_, update) in trimmed.committed.publications.iter_mut() {
            update.reset = true;
        }
        assert!(replay(&trimmed).pictures().len() < retained.pictures().len());
        assert_eq!(replay(original).pictures().len(), 2);
    }
}
