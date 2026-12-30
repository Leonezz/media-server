//! Link delivered decoder declarations to their original datagrams. The
//! decoder still reads the reconstructed record in its own byte domain.
use std::sync::Arc;

use super::{
    BoundaryKind, ParameterDeclaration, ParameterEffect, ParameterPhase, ParameterSnapshot,
    ParameterTimeline, Position, VideoParameters, is_parameter_unit,
};
use crate::{ConfigurationUpdate, RecordContext, SubUnit, SubUnitKind};
use crate::{FrameId, MediaFrame, PacketId, TrackAnalyzers, ingest::ContainerConfigs};
use codec_common::video::ParameterPhase as Phase;
use codec_h264::nalu::NalUnit;
use codec_hevc::nalu::HevcNalUnit;
use serde::Serialize;
use wire_codec::WireDecode;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RtpRecordKind {
    Negotiated,
    Configuration,
    Picture {
        inserted_prefix: usize,
        incomplete: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RtpParameterSource {
    /// Declared in SDP. No RTP payload supplied these bytes.
    Negotiated,
    /// The required observation is absent or was omitted.
    NotCaptured,
    /// A decoder may reuse the cached value beyond a loss boundary. Its
    /// previous observation cannot establish a new wire declaration.
    BeforeGap,
    /// A repair was observed without a unique source datagram.
    NoUniquePacket,
    /// Ordinal within the original aggregate, zero for a single NAL or FU.
    /// Retained fragments stay in assembly order even when capture is partial.
    Packets {
        packet_nal: usize,
        packets: Vec<PacketId>,
        incomplete: bool,
    },
}

impl RtpParameterSource {
    pub fn is_complete(&self) -> bool {
        match self {
            Self::Negotiated => true,
            Self::Packets {
                packets,
                incomplete,
                ..
            } => !incomplete && !packets.is_empty(),
            _ => false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RtpParameterRecord {
    pub table: u64,
    pub epoch: u64,
    pub revision: u64,
    pub binding: u64,
    /// Half-open interval of producer decisions, including omitted entries.
    pub commits: std::ops::Range<u64>,
    /// Number of decisions preceding the last newly selected decoder snapshot.
    /// Zero promotes the previous tail, while None keeps the current binding.
    pub selected_after: Option<u64>,
    pub changes: Vec<codec_h26x::ParameterCommit<RtpParameterSource>>,
    pub kind: RtpRecordKind,
    /// Decoder record order or original AU order, independent of offsets.
    pub parameters: Vec<(usize, RtpParameterSource)>,
    pub omitted: bool,
}

impl RtpParameterRecord {
    /// Source of a decision projected from this record. Only a seeded
    /// configuration can be read directly without a producer journal entry.
    pub fn change_source(&self, change: &super::ParameterChange) -> &RtpParameterSource {
        if let Some(index) = change.rtp_commit {
            return self
                .changes
                .get(index as usize)
                .map_or(&RtpParameterSource::NotCaptured, |commit| &commit.source);
        }
        if self.publication() && change.phase == ParameterPhase::Configuration {
            return self.source(change.ordinal as usize);
        }
        &RtpParameterSource::NotCaptured
    }

    fn declaration_source(&self, declaration: ParameterDeclaration) -> Option<&RtpParameterSource> {
        // A stripped or superseded installation has no physical unit. Its
        // ordinal indexes the journal, even when reported on a publication.
        if declaration.unit.is_none() {
            return self
                .changes
                .get(declaration.ordinal)
                .map(|change| &change.source);
        }
        self.publication().then(|| self.source(declaration.ordinal))
    }

    fn source(&self, ordinal: usize) -> &RtpParameterSource {
        if self.kind == RtpRecordKind::Negotiated {
            return &RtpParameterSource::Negotiated;
        }
        self.parameters
            .binary_search_by_key(&ordinal, |(i, _)| *i)
            .map_or(&RtpParameterSource::NotCaptured, |i| &self.parameters[i].1)
    }
}

/// A replay is a second delivery of the same receiver output. Its sole
/// FrameLineage can arrive before or after either delivery.
#[derive(Clone, Debug)]
enum Delivery {
    Awaiting,
    Observed(Arc<RtpParameterRecord>),
    Replay(FrameId),
}

/// A decoder record can arrive before its source, or replay a previous
/// publication. Only the original observation contributes new decisions.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum RtpParameterDelivery {
    Awaiting,
    Observed {
        /// Exact membership in this snapshot's incomplete records. A
        /// provider without a parameter timeline cannot assess completeness.
        incomplete: Option<bool>,
    },
    Replay {
        original: FrameId,
    },
}

impl RtpParameterDelivery {
    /// Only a positive assessment of the original observation establishes
    /// completeness. A replay points directly to its observation, never to
    /// another replay. Missing timelines and dangling references stay unknown.
    pub fn has_complete_evidence(self, lookup: impl FnOnce(FrameId) -> Option<Self>) -> bool {
        let observation = match self {
            Self::Replay { original } => lookup(original),
            delivery => Some(delivery),
        };
        matches!(
            observation,
            Some(Self::Observed {
                incomplete: Some(false)
            })
        )
    }
}

#[derive(Clone, Debug, Default)]
pub(crate) struct RtpRecords(imbl::HashMap<FrameId, Delivery>);

impl ContainerConfigs {
    pub fn record_rtp_parameters(&mut self, id: FrameId, record: Option<RtpParameterRecord>) {
        let delivery = record.map_or(Delivery::Awaiting, |r| Delivery::Observed(Arc::new(r)));
        self.rtp_parameters.0.insert(id, delivery);
    }

    /// The sink redelivered the original configuration with the same producer sequence.
    pub fn record_rtp_replay(&mut self, id: FrameId, original: FrameId) {
        self.rtp_parameters.0.insert(id, Delivery::Replay(original));
    }
}

impl RtpRecords {
    pub(crate) fn delivery(
        &self,
        id: FrameId,
        incomplete: impl FnOnce() -> Option<bool>,
    ) -> Option<RtpParameterDelivery> {
        Some(match self.0.get(&id)? {
            Delivery::Awaiting => RtpParameterDelivery::Awaiting,
            Delivery::Observed(_) => RtpParameterDelivery::Observed {
                incomplete: incomplete(),
            },
            Delivery::Replay(original) => RtpParameterDelivery::Replay {
                original: *original,
            },
        })
    }

    pub(crate) fn record(&self, frame: FrameId) -> Option<&RtpParameterRecord> {
        let original = match self.0.get(&frame)? {
            Delivery::Replay(id) => self.0.get(id)?,
            delivery => delivery,
        };
        match original {
            Delivery::Observed(record) => Some(record),
            _ => None,
        }
    }

    pub(crate) fn contains(&self, id: FrameId) -> bool {
        self.0.contains_key(&id)
    }

    pub(crate) fn bind(&self, analyzers: &mut TrackAnalyzers) {
        if self.0.is_empty() {
            return;
        }
        for codec in [crate::codecs::AVC_ID, crate::codecs::HEVC_ID] {
            if let Some(video) = super::nal_video_mut(analyzers, codec) {
                video.bind_rtp(self.clone());
            }
        }
    }

    pub(crate) fn source(
        &self,
        frame: &MediaFrame,
        declaration: ParameterDeclaration,
    ) -> Option<&RtpParameterSource> {
        let Delivery::Observed(record) = self.0.get(&frame.id)? else {
            return Some(&RtpParameterSource::NotCaptured);
        };
        if record.publication() || declaration.unit.is_none() {
            return record.declaration_source(declaration);
        }
        // A failed serialization can shift all following NAL ordinals.
        let Some(index) = declaration
            .unit
            .and_then(|unit| frame.sub_units.iter().position(|id| *id == unit))
        else {
            return Some(&RtpParameterSource::NotCaptured);
        };
        if frame.is_corrupted
            || matches!(record.kind, RtpRecordKind::Picture { inserted_prefix, .. } if index < inserted_prefix)
        {
            return Some(&RtpParameterSource::NotCaptured);
        }
        Some(record.source(index))
    }

    fn negotiated(&self, declaration: ParameterDeclaration) -> bool {
        self.record(declaration.frame)
            .and_then(|record| record.declaration_source(declaration))
            == Some(&RtpParameterSource::Negotiated)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Boundary {
    Continuous,
    Gap,
    /// The previous publication no longer describes the delivered media.
    Reset,
}

/// The receiver may keep accepting individual declarations while decoding
/// with an older complete prefix. Only a producer selection freezes a new
/// set of owners. Publications independently supply the actual decoder bytes.
#[derive(Debug, Clone, Default)]
pub(super) struct RtpTrack {
    last: Option<FrameId>,
    /// Complete configuration frames delivered since the last observed revision.
    /// Their bytes are usable even when their individual numbers are unknown.
    unobserved_publications: u64,
    candidate: ParameterSnapshot,
    active: Option<ParameterSnapshot>,
}

impl RtpParameterRecord {
    fn publication(&self) -> bool {
        !matches!(self.kind, RtpRecordKind::Picture { .. })
    }

    /// Some committed decisions were omitted from this producer journal.
    pub fn clipped(&self) -> bool {
        self.commits.start.checked_add(self.changes.len() as u64) != Some(self.commits.end)
    }
}

impl RtpTrack {
    fn detach(&mut self, keep: impl Fn(ParameterDeclaration) -> bool) -> bool {
        let mut detached = false;
        for snapshot in std::iter::once(&mut self.candidate).chain(self.active.as_mut()) {
            let before = snapshot.slots.len();
            snapshot.slots.retain(|_, owner| keep(*owner));
            detached |= snapshot.slots.len() != before;
        }
        detached
    }

    fn select(&mut self) {
        if let Some(active) = &mut self.active {
            // The selected bytes match the publication even if an intervening
            // tail temporarily held a different value under the same ID.
            self.candidate.sets = active.sets.clone();
            active.slots = self.candidate.slots.clone();
        }
    }
}

impl ParameterTimeline {
    pub(crate) fn observe_rtp(
        &mut self,
        input: RecordContext<'_>,
        records: &RtpRecords,
    ) -> Boundary {
        // Only RTP timelines need a candidate table separate from the decoder.
        let mut track = self.rtp.take().unwrap_or_default();
        let boundary = track.observe(self, input, records);
        self.rtp = Some(track);
        boundary
    }
}

impl RtpTrack {
    /// SDP and unobserved publications both supply a complete decoder record.
    /// Only the former has an established origin for its declarations.
    fn delivered_configuration(
        &mut self,
        timeline: &mut ParameterTimeline,
        input: RecordContext<'_>,
        update: ConfigurationUpdate,
    ) {
        let frame = input.frame;
        if let Some(unit) = input.children().find(|unit| is_parameter_unit(&unit.kind)) {
            timeline.observe(update, input.source, unit);
            self.active = timeline
                .snapshot(frame.id, frame.payload_range.start)
                .cloned();
        } else {
            timeline.discontinuity(frame.id);
            self.active = None;
        }
        self.candidate = self.active.clone().unwrap_or_default();
    }

    fn unobserved(&mut self, timeline: &mut ParameterTimeline, input: RecordContext<'_>) {
        let frame = input.frame;
        timeline.awaiting_sources.insert(frame.id);
        self.detach(|_| false);
        if frame.kind == crate::FrameKind::Config {
            self.unobserved_publications += 1;
            self.delivered_configuration(timeline, input, ConfigurationUpdate::Replace);
            return;
        }
        // The last boundary in the timeline can be a pending tail. Without
        // a selection, only the last delivered decoder bytes are established.
        timeline.record_frame(frame.id, 0, self.visible().clone());
        for unit in input
            .children()
            .filter(|unit| is_parameter_unit(&unit.kind))
        {
            timeline.observe(ConfigurationUpdate::Merge, input.source, unit);
        }
        self.candidate = timeline
            .snapshot(frame.id, frame.payload_range.end)
            .cloned()
            .unwrap_or_default();
    }

    fn observe(
        &mut self,
        timeline: &mut ParameterTimeline,
        input: RecordContext<'_>,
        records: &RtpRecords,
    ) -> Boundary {
        let frame = input.frame;
        let record = match records.0.get(&frame.id) {
            Some(Delivery::Observed(record)) => record.as_ref(),
            Some(Delivery::Replay(_)) => {
                // Expose the decoder snapshot without installing the header
                // or applying the producer's decisions a second time.
                timeline.record_frame(frame.id, 0, self.visible().clone());
                return Boundary::Continuous;
            }
            _ => {
                // Preserve the table identity to detect a later replacement.
                self.unobserved(timeline, input);
                return Boundary::Continuous;
            }
        };
        let previous = self.last.and_then(|id| records.record(id));
        let mut boundary = match previous {
            Some(last) if last.table != record.table => Boundary::Reset,
            Some(last) if last.epoch != record.epoch => Boundary::Gap,
            None if record.publication() => Boundary::Reset,
            _ => Boundary::Continuous,
        };
        let previous = previous.filter(|_| boundary != Boundary::Reset);
        let revision = previous.map_or(0, |p| p.revision);
        let delivered =
            std::mem::take(&mut self.unobserved_publications) + u64::from(record.publication());
        let missing_publication = revision.checked_add(delivered) != Some(record.revision);
        let missed = missing_publication
            || previous.map_or(0, |p| p.commits.end) != record.commits.start
            || (record.selected_after.is_none()
                && previous.map_or(0, |p| p.binding) != record.binding);
        let mut incomplete = missed
            || record.omitted
            || record.clipped()
            || record
                .parameters
                .iter()
                .any(|(_, source)| !source.is_complete())
            || record
                .changes
                .iter()
                .any(|change| !change.source.is_complete());
        if missing_publication {
            boundary = Boundary::Reset;
        }
        if boundary == Boundary::Reset {
            // A picture cannot vouch for the bytes of a skipped publication.
            *self = Self::default();
            timeline.discontinuity(frame.id);
        } else if missed || boundary == Boundary::Gap {
            incomplete |= self.detach(|owner| !missed && records.negotiated(owner));
        }
        self.last = Some(frame.id);
        if record.publication() && record.commits.end == 0 && !record.omitted {
            // The first emitted decoder record can repeat the SDP seed.
            // Preserve its owners when no in-band installation intervened.
            self.delivered_configuration(timeline, input, ConfigurationUpdate::Merge);
        } else {
            incomplete |= !self.project(timeline, input, record);
        }
        if incomplete {
            timeline.awaiting_sources.insert(frame.id);
        }
        boundary
    }

    /// A full publication replaces the decoder record. Re-encoding it
    /// cannot establish a second set of declarations.
    fn decoder(
        &mut self,
        timeline: &mut ParameterTimeline,
        input: RecordContext<'_>,
        record: &RtpParameterRecord,
    ) -> bool {
        match record.kind {
            RtpRecordKind::Configuration | RtpRecordKind::Negotiated => {
                let Some(sets) = input.children().next().and_then(|unit| {
                    let bytes = input.source.slice_bytes(unit.byte_range.clone()).ok()?;
                    VideoParameters::Missing.configuration(unit.kind, bytes, |_, _| {})
                }) else {
                    self.active = None;
                    self.candidate.sets = VideoParameters::Missing;
                    return false;
                };
                self.candidate.sets = sets.clone();
                self.active = Some(ParameterSnapshot {
                    sets,
                    ..Default::default()
                });
            }
            RtpRecordKind::Picture {
                inserted_prefix, ..
            } if self.active.is_none() && inserted_prefix != 0 => {
                // A copied prefix restores bytes after a missing publication.
                // Materialize the entire prefix before publishing a boundary.
                // A captured selection supplies its own installation history.
                if input.frame.is_corrupted || inserted_prefix > input.frame.sub_units.len() {
                    return false;
                }
                let mut decoded = ParameterSnapshot::default();
                let mut sets = VideoParameters::Missing;
                for unit in input.children().take(inserted_prefix) {
                    let at = Position {
                        frame: input.frame.id,
                        unit: Some(unit.id),
                        ordinal: 0,
                        before: unit.byte_range.start,
                        after: unit.byte_range.end,
                    };
                    if !sets.install_sample(input, unit, |effect| {
                        if record.selected_after.is_none() {
                            timeline.apply(&mut decoded, at, ParameterPhase::Prefix, effect);
                        }
                    }) {
                        return false;
                    }
                }
                self.candidate.sets = sets.clone();
                decoded.sets = sets;
                self.active = Some(decoded);
                return false;
            }
            _ => {}
        }
        true
    }

    fn visible(&self) -> &ParameterSnapshot {
        self.active.as_ref().unwrap_or(&self.candidate)
    }

    fn project(
        &mut self,
        timeline: &mut ParameterTimeline,
        input: RecordContext<'_>,
        record: &RtpParameterRecord,
    ) -> bool {
        let frame = input.frame;
        let start = frame.payload_range.start;
        let end = frame.payload_range.end;
        let mut complete = self.decoder(timeline, input, record) && !frame.is_corrupted;
        let mut tail = None;
        if record.selected_after == Some(0) {
            self.select();
        }
        for (index, change) in record.changes.iter().enumerate() {
            let phase = match change.phase {
                Phase::Description => ParameterPhase::Description,
                Phase::Prefix => ParameterPhase::Prefix,
                Phase::Tail => ParameterPhase::Tail,
            };
            if phase == ParameterPhase::Tail {
                if tail.is_none() {
                    timeline.record_boundary(
                        frame.id,
                        start,
                        self.visible().clone(),
                        BoundaryKind::Picture,
                    );
                }
                // The codec can process SPS before a physically earlier PPS.
                let ordinal = change.sample_ordinal.unwrap_or(frame.sub_units.len());
                tail = Some(tail.map_or(ordinal, |first: usize| first.min(ordinal)));
            }
            let position = if record.publication() {
                change
                    .config_ordinal
                    .map(|ordinal| (frame.sub_units.first().copied(), ordinal))
            } else {
                change
                    .sample_ordinal
                    .map(|ordinal| (frame.sub_units.get(ordinal).copied(), ordinal))
            };
            // An ordinal only identifies a physical NAL while that unit is
            // present. A missing projection and an intentionally stripped
            // input both use the journal index, but only the former is a gap.
            let (unit, ordinal) = match position {
                Some((Some(unit), ordinal)) => (Some(unit), ordinal),
                Some((None, _)) => {
                    complete = false;
                    (None, index)
                }
                None => (None, index),
            };
            let at = Position {
                frame: frame.id,
                unit,
                ordinal,
                before: start,
                after: end,
            };
            timeline.apply_decision(
                &mut self.candidate,
                at,
                phase,
                change.effect,
                u32::try_from(index).ok(),
            );
            if record.selected_after == Some(index as u64 + 1) {
                self.select();
            }
            if !record.publication()
                && (self.active.is_none() || phase == ParameterPhase::Tail)
                && matches!(change.effect, ParameterEffect::Installed(_))
                && let Some(id) = unit
            {
                // Only partial records and tail inspection need sample bytes.
                // The journal has already supplied their original decisions.
                if !input
                    .units
                    .get(id.0 as usize)
                    .is_some_and(|unit| self.candidate.sets.install_sample(input, unit, |_| {}))
                {
                    complete = false;
                }
            }
        }
        if record.clipped() {
            self.candidate.slots.clear();
            if record
                .selected_after
                .is_some_and(|cut| cut > record.changes.len() as u64)
            {
                self.select();
            }
        }
        if let Some(first) = tail {
            timeline.record_boundary(
                frame.id,
                end,
                self.candidate.clone(),
                BoundaryKind::Tail(first),
            );
        } else {
            timeline.record_boundary(
                frame.id,
                start,
                self.visible().clone(),
                BoundaryKind::Picture,
            );
        }
        complete
    }
}

impl VideoParameters {
    fn install_sample(
        &mut self,
        input: RecordContext<'_>,
        unit: &SubUnit,
        emit: impl FnMut(ParameterEffect),
    ) -> bool {
        let Ok(bytes) = input.source.slice_bytes(unit.byte_range.clone()) else {
            return false;
        };
        if !is_parameter_unit(&unit.kind) {
            return false;
        }
        match unit.kind {
            SubUnitKind::Tagged {
                schema: crate::units::H264_NALU,
                ..
            } => {
                let Ok(nal) = NalUnit::decode_exact(bytes) else {
                    return false;
                };
                let mut sets = self.avc().clone();
                if sets.try_observe_with(&nal, emit).is_err() {
                    return false;
                }
                *self = Self::Avc(Arc::new(sets));
            }
            SubUnitKind::Tagged {
                schema: crate::units::HEVC_NALU,
                ..
            } => {
                let Ok(nal) = HevcNalUnit::decode_exact(bytes) else {
                    return false;
                };
                let mut sets = self.hevc().clone();
                sets.observe_with(&nal, emit);
                *self = Self::Hevc(Arc::new(sets));
            }
            _ => return false,
        }
        true
    }
}
