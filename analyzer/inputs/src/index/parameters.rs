//! Slice context in decoding order. Ordinary NALs change state at the end
//! of their bytes. For interpreted MP4 samples the codec supplies both
//! the processing order and the current/deferred boundaries.

pub(crate) mod mp4;
pub(crate) mod mpegts;
pub(crate) mod rtp;

use crate::index::BuiltinSession;
use std::sync::{Arc, LazyLock};

use codec_common::video::{ParameterEffect, ParameterKey, ParameterKind as SlotKind};
use codec_h264::{
    avc_decoder_configuration_record::AvcDecoderConfigurationRecord, nalu::NalUnit,
    nalu_type::NALUType, slice::AvcParameterSets,
};
use codec_hevc::{
    hvcc::HevcDecoderConfigurationRecord,
    nalu::{HevcNalUnit, HevcNaluType},
    slice::HevcParameterSets,
};
use serde::Serialize;
use tokio_util::bytes::Bytes;
use wire_codec::WireDecode;

use crate::{
    AnalysisSession, ByteSource, ConfigurationUpdate, FrameId, MediaFrame, SnapshotVec, SubUnit,
    SubUnitId, SubUnitKind, TrackId,
};

// A caller can install its own provider for the same codec. Only the built-in
// NAL provider consumes our persistent parameter tables.
fn nal_video_mut(
    analyzers: &mut crate::TrackAnalyzers,
    codec: crate::CodecId,
) -> Option<&mut super::video::NalVideo> {
    (analyzers.video_mut(codec)? as &mut dyn std::any::Any).downcast_mut()
}

/// Container transactions keep a single ordered history. The same history
/// serves the reference index and field queries, including live snapshots.
#[derive(Debug, Clone, Default)]
pub(crate) struct ContainerParameters {
    avc: imbl::HashMap<TrackId, ParameterTimeline>,
    hevc: imbl::HashMap<TrackId, ParameterTimeline>,
    publications: imbl::HashMap<FrameId, crate::ingest::presentation::InBandConfiguration>,
}

impl ContainerParameters {
    /// Share persistent tables with the installed providers. A frozen or
    /// incremental index never sees changes from a later ingest.
    pub(crate) fn bind(&self, analyzers: &mut crate::TrackAnalyzers) {
        for (codec, timelines) in [
            (crate::codecs::AVC_ID, &self.avc),
            (crate::codecs::HEVC_ID, &self.hevc),
        ] {
            if !timelines.is_empty()
                && let Some(video) = nal_video_mut(analyzers, codec)
            {
                video.bind_container(timelines.clone(), self.publications.clone());
            }
        }
    }
}

#[derive(Debug, Clone, Default)]
pub(crate) enum VideoParameters {
    #[default]
    Missing,
    Avc(Arc<AvcParameterSets>),
    Hevc(Arc<HevcParameterSets>),
}

impl VideoParameters {
    /// Materialize the delivered decoder record. A transport that has the
    /// original commits can consume them separately from these byte-level effects.
    fn configuration(
        &self,
        kind: SubUnitKind,
        bytes: Bytes,
        emit: impl FnMut(usize, ParameterEffect),
    ) -> Option<Self> {
        match kind {
            crate::units::AVC_DECODER_CONFIG => {
                let cfg = AvcDecoderConfigurationRecord::decode_exact(bytes).ok()?;
                let mut sets = self.avc().clone();
                sets.update_from_avcc_with(&cfg, emit);
                Some(Self::Avc(Arc::new(sets)))
            }
            crate::units::HEVC_DECODER_CONFIG => {
                let cfg = HevcDecoderConfigurationRecord::decode_exact(bytes).ok()?;
                let mut sets = self.hevc().clone();
                sets.update_from_hvcc_with(&cfg, emit);
                Some(Self::Hevc(Arc::new(sets)))
            }
            _ => None,
        }
    }

    pub(crate) fn avc(&self) -> &AvcParameterSets {
        static EMPTY: LazyLock<AvcParameterSets> = LazyLock::new(AvcParameterSets::default);
        match self {
            Self::Avc(sets) => sets,
            _ => &EMPTY,
        }
    }

    pub(crate) fn hevc(&self) -> &HevcParameterSets {
        static EMPTY: LazyLock<HevcParameterSets> = LazyLock::new(HevcParameterSets::default);
        match self {
            Self::Hevc(sets) => sets,
            _ => &EMPTY,
        }
    }
}

pub(crate) fn is_parameter_unit(kind: &SubUnitKind) -> bool {
    match *kind {
        crate::units::AVC_DECODER_CONFIG | crate::units::HEVC_DECODER_CONFIG => true,
        SubUnitKind::Tagged {
            schema: crate::units::H264_NALU,
            code: nal_type,
        } => NALUType::try_from(nal_type).is_ok_and(|kind| kind.parameter_kind().is_some()),
        SubUnitKind::Tagged {
            schema: crate::units::HEVC_NALU,
            code: nal_type,
        } => HevcNaluType::try_from_u8(nal_type).is_ok_and(HevcNaluType::is_parameter_set),
        _ => false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ParameterKind {
    Vps,
    Sps,
    Pps,
}

impl From<SlotKind> for ParameterKind {
    fn from(kind: SlotKind) -> Self {
        match kind {
            SlotKind::Vps => Self::Vps,
            SlotKind::Sps => Self::Sps,
            SlotKind::Pps => Self::Pps,
        }
    }
}

/// The owner determines when an attempted change can affect a picture.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ParameterPhase {
    Configuration,
    Description,
    /// An individual NAL, effective after its bytes.
    InBand,
    /// A batch applied before the current picture.
    Prefix,
    /// A batch applied after the current picture.
    Tail,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ParameterOutcome {
    Installed,
    Unchanged,
    /// A dependency became incompatible. Keep the original declaration.
    Suspended,
    /// The same declaration can be selected again.
    Resumed,
    Invalidated,
    Rejected,
    Ignored,
}

/// One decision in processing order. An invalidation names the slot it
/// removed and the ordinal of the input that caused the removal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct ParameterChange {
    pub unit: Option<SubUnitId>,
    pub ordinal: u32,
    /// Index of the producer decision in this RTP record. A config or
    /// sample ordinal can denote several decisions or no surviving NAL.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rtp_commit: Option<u32>,
    pub phase: ParameterPhase,
    pub kind: ParameterKind,
    pub id: Option<u8>,
    pub outcome: ParameterOutcome,
}

/// A successful parameter installation within one session. A projected
/// declaration can lack a physical sub-unit. Its ordinal still distinguishes
/// it from other updates in the same record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
pub struct ParameterDeclaration {
    pub frame: FrameId,
    pub unit: Option<SubUnitId>,
    pub kind: ParameterKind,
    pub id: u8,
    /// Zero for an individual NAL, otherwise its original position in the
    /// sample, projected list or configuration (SPS then PPS for avcC).
    /// A transport-only decision without a unit uses its commit-list index.
    pub ordinal: usize,
}

/// Only the chain selected by this VCL. Never infer a VPS from an SPS ID.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
pub struct ParameterActivation {
    pub pps: Option<ParameterDeclaration>,
    pub sps: Option<ParameterDeclaration>,
    pub vps: Option<ParameterDeclaration>,
}

type Owners = imbl::HashMap<ParameterKey, ParameterDeclaration>;

#[derive(Clone, Debug, Default)]
pub(super) struct ParameterSnapshot {
    pub(super) sets: VideoParameters,
    // Copy-on-write slots travel with the codec snapshot. A selection may
    // only request IDs resolved by the parser using this exact snapshot.
    slots: Owners,
}

impl ParameterSnapshot {
    pub(super) fn activation(&self, pps: u8, sps: u8, vps: Option<u8>) -> ParameterActivation {
        let owner = |kind, id| self.slots.get(&ParameterKey::new(kind, id)).copied();
        ParameterActivation {
            pps: owner(SlotKind::Pps, pps),
            sps: owner(SlotKind::Sps, sps),
            vps: vps.and_then(|id| owner(SlotKind::Vps, id)),
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Position {
    frame: FrameId,
    unit: Option<SubUnitId>,
    ordinal: usize,
    before: usize,
    after: usize,
}

/// The phase boundary belongs to this record only. A following sample
/// inherits the decoder state without inheriting an earlier NAL ordinal.
#[derive(Clone, Copy, Debug)]
enum BoundaryKind {
    Sequential,
    Picture,
    Tail(usize),
}

#[derive(Clone, Debug)]
struct ParameterBoundary {
    snapshot: ParameterSnapshot,
    kind: BoundaryKind,
}

/// One entry per change, shared by recording, packet and HTTP inspection.
#[derive(Clone, Debug, Default)]
pub(crate) struct ParameterTimeline {
    rtp: Option<Box<rtp::RtpTrack>>,
    changes: imbl::OrdMap<(FrameId, usize), ParameterBoundary>,
    declarations: imbl::HashMap<FrameId, SnapshotVec<ParameterDeclaration>>,
    attempts: imbl::HashMap<FrameId, Arc<Vec<ParameterChange>>>,
    retained: usize,
    omitted: usize,
    first_omitted: Option<FrameId>,
    pub(super) unobserved: usize,
    pub(super) first_unobserved: Option<FrameId>,
    pub(super) awaiting_sources: imbl::OrdSet<FrameId>,
}

// Independent of the essential decoder snapshots. After exhaustion a
// replaced slot loses its owner, never inheriting the previous version.
const MAX_PARAMETER_CHANGES: usize = 65_536;

impl ParameterTimeline {
    pub(super) fn changes_for(&self, frame: FrameId) -> &[ParameterChange] {
        self.attempts.get(&frame).map_or(&[], |v| v.as_slice())
    }

    pub(super) fn omitted(&self) -> usize {
        self.omitted
    }

    pub(super) fn first_omitted(&self) -> Option<FrameId> {
        self.first_omitted
    }

    fn omit(&mut self, frame: FrameId, count: usize) {
        if count > 0 {
            self.omitted = self.omitted.saturating_add(count);
            self.first_omitted = Some(self.first_omitted.map_or(frame, |id| id.min(frame)));
        }
    }

    pub(super) fn declarations(
        &self,
        frame: FrameId,
    ) -> Option<&SnapshotVec<ParameterDeclaration>> {
        self.declarations.get(&frame)
    }

    #[cfg(test)]
    fn at(&self, start: usize) -> &VideoParameters {
        self.at_frame(FrameId(0), start)
    }

    // Byte position alone cannot order a file with mdat before moov, or
    // two changes that select the same sample description again.
    pub(super) fn snapshot(&self, frame: FrameId, start: usize) -> Option<&ParameterSnapshot> {
        self.changes
            .get_prev(&(frame, start))
            .map(|(_, boundary)| &boundary.snapshot)
    }

    pub(crate) fn at_frame(&self, frame: FrameId, start: usize) -> &VideoParameters {
        self.snapshot(frame, start)
            .map_or(&VideoParameters::Missing, |snapshot| &snapshot.sets)
    }

    #[cfg(test)]
    fn record(&mut self, offset: usize, next: &VideoParameters) {
        self.record_frame(
            FrameId(0),
            offset,
            ParameterSnapshot {
                sets: next.clone(),
                ..Default::default()
            },
        );
    }

    fn record_frame(&mut self, frame: FrameId, offset: usize, next: ParameterSnapshot) {
        self.record_boundary(frame, offset, next, BoundaryKind::Sequential);
    }

    fn record_boundary(
        &mut self,
        frame: FrameId,
        offset: usize,
        next: ParameterSnapshot,
        kind: BoundaryKind,
    ) {
        // An in-band NAL can end at the start of a configuration record.
        // The later snapshot owns that offset. Late inserts stay in wire order.
        let previous = self.at_frame(frame, offset);
        let unchanged = match (previous, &next.sets) {
            (VideoParameters::Missing, VideoParameters::Missing) => true,
            (VideoParameters::Avc(a), VideoParameters::Avc(b)) => Arc::ptr_eq(a, b),
            (VideoParameters::Hevc(a), VideoParameters::Hevc(b)) => Arc::ptr_eq(a, b),
            _ => false,
        };
        let same_owners = self
            .snapshot(frame, offset)
            .map_or_else(|| next.slots.is_empty(), |old| old.slots == next.slots);
        if !unchanged || !same_owners {
            self.changes.insert(
                (frame, offset),
                ParameterBoundary {
                    snapshot: next,
                    kind,
                },
            );
        }
    }

    pub(super) fn discontinuity(&mut self, frame: FrameId) {
        self.record_frame(frame, 0, ParameterSnapshot::default());
    }

    fn apply(
        &mut self,
        snapshot: &mut ParameterSnapshot,
        at: Position,
        phase: ParameterPhase,
        effect: ParameterEffect,
    ) {
        self.apply_decision(snapshot, at, phase, effect, None);
    }

    fn apply_decision(
        &mut self,
        snapshot: &mut ParameterSnapshot,
        at: Position,
        phase: ParameterPhase,
        effect: ParameterEffect,
        rtp_commit: Option<u32>,
    ) {
        use ParameterEffect as E;
        use ParameterOutcome as O;
        let (kind, id, outcome) = match effect {
            E::Installed(k) => (k.kind, Some(k.id), O::Installed),
            E::Unchanged(k) => (k.kind, Some(k.id), O::Unchanged),
            E::Suspended(k) => (k.kind, Some(k.id), O::Suspended),
            E::Resumed(k) => (k.kind, Some(k.id), O::Resumed),
            E::Invalidated(k) => (k.kind, Some(k.id), O::Invalidated),
            E::Rejected { kind, id } => (kind, id, O::Rejected),
            E::Ignored(kind) => (kind, None, O::Ignored),
        };
        let kind = ParameterKind::from(kind);
        let ordinal = u32::try_from(at.ordinal).ok();
        if let Some(ordinal) = ordinal.filter(|_| self.retained < MAX_PARAMETER_CHANGES) {
            let changes = self.attempts.entry(at.frame).or_default();
            Arc::make_mut(changes).push(ParameterChange {
                unit: at.unit,
                ordinal,
                rtp_commit,
                phase,
                kind,
                id,
                outcome,
            });
            self.retained += 1;
            if let E::Installed(key) = effect {
                let declaration = ParameterDeclaration {
                    frame: at.frame,
                    unit: at.unit,
                    ordinal: at.ordinal,
                    kind,
                    id: key.id,
                };
                snapshot.slots.insert(key, declaration);
                self.declarations
                    .entry(at.frame)
                    .or_default()
                    .push(declaration);
                return;
            }
        } else {
            self.omit(at.frame, 1);
        }
        if let E::Invalidated(key) | E::Installed(key) = effect {
            snapshot.slots.remove(&key);
        }
    }

    // The first byte identifies the parameter kind even if the complete
    // header is invalid. Once decoded, only the table reports body failures.
    fn decode_in_band<N: WireDecode>(
        &mut self,
        at: Position,
        kind: SlotKind,
        bytes: Bytes,
    ) -> Result<(N, ParameterSnapshot), N::Error>
    where
        N::Error: From<wire_codec::WireCodecError>,
    {
        let mut next = self
            .snapshot(at.frame, at.before)
            .cloned()
            .unwrap_or_default();
        let nalu = N::decode_exact(bytes).inspect_err(|_| {
            self.apply(
                &mut next,
                at,
                ParameterPhase::InBand,
                ParameterEffect::Rejected { kind, id: None },
            );
        })?;
        Ok((nalu, next))
    }

    fn observe_avc(
        &mut self,
        at: Position,
        bytes: Bytes,
    ) -> codec_h264::errors::H264CodecResult<()> {
        let Some(kind) = bytes
            .first()
            .and_then(|&b| NALUType::from_header_byte(b).parameter_kind())
        else {
            return Ok(());
        };
        let (nalu, mut next) = self.decode_in_band::<NalUnit>(at, kind, bytes)?;
        let mut sets = next.sets.avc().clone();
        if sets.try_observe_with(&nalu, |effect| {
            self.apply(&mut next, at, ParameterPhase::InBand, effect);
        })? {
            next.sets = VideoParameters::Avc(Arc::new(sets));
            self.record_frame(at.frame, at.after, next);
        }
        Ok(())
    }

    fn observe_hevc(&mut self, at: Position, bytes: Bytes) {
        let Some(kind) = bytes
            .first()
            .and_then(|&b| HevcNaluType::from_header_byte(b).parameter_kind())
        else {
            return;
        };
        let Ok((nalu, mut next)) = self.decode_in_band::<HevcNalUnit>(at, kind, bytes) else {
            return;
        };
        let mut sets = next.sets.hevc().clone();
        if sets.observe_with(&nalu, |effect| {
            self.apply(&mut next, at, ParameterPhase::InBand, effect);
        }) {
            next.sets = VideoParameters::Hevc(Arc::new(sets));
            self.record_frame(at.frame, at.after, next);
        }
    }

    /// Do not publish part of a failed parameter update or reuse the old
    /// snapshot when a packet may have replaced a parameter set.
    pub(super) fn observe_projected(
        &mut self,
        record: crate::RecordContext<'_>,
        units: &[crate::SourceUnit],
    ) -> Result<(), crate::ReferenceError> {
        use crate::ReferenceError;
        let frame = record.frame;
        let mut trial = self.clone();
        for (ordinal, unit) in units.iter().enumerate() {
            let at = Position {
                frame: frame.id,
                unit: unit.unit,
                ordinal,
                before: unit.before,
                after: unit.after,
            };
            let is_avc = matches!(
                unit.target,
                crate::targets::H264_NALU | crate::targets::H264_SPS | crate::targets::H264_PPS
            );
            let is_hevc = unit.target == crate::targets::HEVC_NALU;
            if !is_avc && !is_hevc {
                continue;
            }
            let bytes = unit.backing.source_bytes(record.source).map_err(|error| {
                ReferenceError::at(
                    frame,
                    "references.read",
                    unit.unit,
                    "Parameter set unavailable",
                    error,
                )
            })?;
            if is_avc {
                trial.observe_avc(at, bytes).map_err(|error| {
                    ReferenceError::at(
                        frame,
                        "references.avc_parameter",
                        unit.unit,
                        "Invalid AVC parameter set",
                        error,
                    )
                })?;
            } else {
                trial.observe_hevc(at, bytes);
            }
        }
        *self = trial;
        Ok(())
    }

    pub(super) fn observe(
        &mut self,
        update: ConfigurationUpdate,
        source: &ByteSource,
        unit: &SubUnit,
    ) {
        let Ok(bytes) = source.slice_bytes(unit.byte_range.clone()) else {
            return;
        };
        let at = Position {
            frame: unit.frame_id,
            unit: Some(unit.id),
            ordinal: 0,
            before: unit.byte_range.start,
            after: unit.byte_range.end,
        };
        match unit.kind {
            SubUnitKind::Tagged {
                schema: crate::units::H264_NALU,
                ..
            } => {
                // Best effort for an individual NAL. Streams reconstructed
                // from projected units instead commit the entire trial above.
                let _ = self.observe_avc(at, bytes);
                return;
            }
            SubUnitKind::Tagged {
                schema: crate::units::HEVC_NALU,
                ..
            } => {
                self.observe_hevc(at, bytes);
                return;
            }
            _ => {}
        }
        // A full sequence header owns a fresh set of slots. Incremental
        // announcements keep absent IDs and the owners of unchanged sets.
        let mut next = match update {
            ConfigurationUpdate::Merge => self
                .snapshot(at.frame, at.before)
                .cloned()
                .unwrap_or_default(),
            ConfigurationUpdate::Replace => ParameterSnapshot::default(),
        };
        let previous = std::mem::take(&mut next.sets);
        next.sets = match previous.configuration(unit.kind, bytes, |ordinal, effect| {
            self.apply(
                &mut next,
                Position { ordinal, ..at },
                ParameterPhase::Configuration,
                effect,
            );
        }) {
            Some(sets) => sets,
            None => {
                next.slots.clear();
                VideoParameters::Missing
            }
        };
        // Nested PPS inspection must see the SPS of its own configuration.
        self.record_frame(at.frame, at.before, next);
    }
}

/// A sample's picture state and, when present, its deferred parameter batch.
/// An individual unit only carries the table used to interpret that unit.
#[derive(Clone, Copy)]
pub(crate) enum SampleContext<'a> {
    Sequential(&'a VideoParameters),
    Committed {
        picture: &'a VideoParameters,
        deferred: Option<(usize, &'a VideoParameters)>,
    },
}

impl<'a> SampleContext<'a> {
    pub(crate) fn current(self) -> &'a VideoParameters {
        match self {
            Self::Sequential(sets) => sets,
            Self::Committed { picture, .. } => picture,
        }
    }
}

impl<'a> From<&'a VideoParameters> for SampleContext<'a> {
    fn from(current: &'a VideoParameters) -> Self {
        Self::Sequential(current)
    }
}

pub(crate) trait ParameterQuery {
    fn video_parameters(&self, frame: Option<FrameId>, start: usize) -> &VideoParameters;
    fn physical_parameters(
        &self,
        frame: Option<&MediaFrame>,
        range: &std::ops::Range<usize>,
    ) -> SampleContext<'_>;
    fn unit_parameters(&self, unit: &SubUnit) -> &VideoParameters;
}

impl ParameterQuery for AnalysisSession {
    fn video_parameters(&self, frame: Option<FrameId>, start: usize) -> &VideoParameters {
        let Some(frame) = frame.and_then(|id| self.frame(id)) else {
            return &VideoParameters::Missing;
        };
        self.builtin()
            .and_then(|s| s.video(frame.codec.id()?)?.parameters(frame.track_id))
            .map_or(&VideoParameters::Missing, |changes| {
                changes.at_frame(frame.id, start)
            })
    }

    fn physical_parameters(
        &self,
        frame: Option<&MediaFrame>,
        range: &std::ops::Range<usize>,
    ) -> SampleContext<'_> {
        let Some(frame) = frame else {
            return (&VideoParameters::Missing).into();
        };
        let Some(timeline) = self
            .builtin()
            .and_then(|s| s.video(frame.codec.id()?)?.parameters(frame.track_id))
        else {
            return (&VideoParameters::Missing).into();
        };
        let current = timeline.at_frame(frame.id, range.start);
        // Only exact boundaries on this sample establish batching. A failed
        // transaction cannot inherit the preceding sample's physical order.
        let deferred = timeline
            .changes
            .get(&(frame.id, frame.payload_range.end))
            .and_then(|boundary| match boundary.kind {
                BoundaryKind::Tail(first) => Some((first, &boundary.snapshot.sets)),
                _ => None,
            });
        if *range == frame.payload_range {
            // Even without a tail, replaying an earlier SPS in physical
            // order can undo the last SPS chosen by the prefix batch.
            if deferred.is_some()
                || timeline
                    .changes
                    .get(&(frame.id, range.start))
                    .is_some_and(|boundary| matches!(boundary.kind, BoundaryKind::Picture))
            {
                return SampleContext::Committed {
                    picture: current,
                    deferred,
                };
            }
            return current.into();
        }
        // Only an exact match in the physical tail can use its SPS table.
        // The inspector receives a byte range, without the sub-unit ID.
        if let Some((first, tail)) = deferred
            && let Some(ids) = frame.sub_units.get(first..)
            && let Ok(i) = ids.binary_search_by_key(&range.start, |&id| {
                self.sub_unit(id).map_or(usize::MAX, |u| u.byte_range.start)
            })
            && let Some(unit) = self.sub_unit(ids[i])
            && unit.byte_range == *range
            && unit.inspect_target == crate::targets::H264_PPS
        {
            return tail.into();
        }
        current.into()
    }

    fn unit_parameters(&self, unit: &SubUnit) -> &VideoParameters {
        // AVC batches process all SPSs before any PPS, including those
        // earlier on the wire. VCLs always retain the picture's snapshot.
        if unit.inspect_target == crate::targets::H264_PPS {
            return self
                .physical_parameters(self.frame(unit.frame_id), &unit.byte_range)
                .current();
        }
        self.video_parameters(Some(unit.frame_id), unit.byte_range.start)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replay_requires_a_complete_original_observation() {
        use rtp::RtpParameterDelivery::{Awaiting, Observed, Replay};
        let replay = Replay {
            original: FrameId(7),
        };
        for original in [
            None,
            Some(Awaiting),
            Some(replay),
            Some(Observed { incomplete: None }),
            Some(Observed {
                incomplete: Some(true),
            }),
            Some(Observed {
                incomplete: Some(false),
            }),
        ] {
            let expected = matches!(
                original,
                Some(Observed {
                    incomplete: Some(false)
                })
            );
            assert_eq!(
                replay.has_complete_evidence(|id| {
                    assert_eq!(id, FrameId(7));
                    original
                }),
                expected
            );
            if let Some(delivery @ (Observed { .. } | Awaiting)) = original {
                assert_eq!(delivery.has_complete_evidence(|_| unreachable!()), expected);
            }
        }
    }

    #[test]
    fn rtsp_updates_only_announced_ids_while_flv_replaces_all_sets() {
        use std::num::NonZeroU32;

        use codec_hevc::params::{HevcPps, HevcPpsId, HevcSps};
        use tokio_util::bytes::Bytes;
        use wire_codec::WireEncode;

        use crate::SubUnitId;

        let avcc = |pps: &[u8]| {
            // Baseline SPS 0 and one of two PPSs referencing it.
            let header = [
                1, 0x42, 0, 0x1e, 0xff, 0xe1, 0, 8, 0x67, 0x42, 0, 0x1e, 0xda, 5, 7, 0xe4, 1, 0, 4,
            ];
            Bytes::from([&header[..], pps].concat())
        };
        let hvcc = |id| {
            let dim = NonZeroU32::new(192).unwrap();
            let sps = HevcSps::minimal_main(dim, dim, Default::default());
            let pps = HevcPps {
                pps_id: HevcPpsId::try_new(id).unwrap(),
                ..Default::default()
            };
            HevcDecoderConfigurationRecord::try_from_parameter_sets(
                vec![],
                vec![sps.to_nalu().encode_to_bytes().unwrap()],
                vec![pps.to_nalu().encode_to_bytes().unwrap()],
                &sps,
            )
            .unwrap()
            .encode_to_bytes()
            .unwrap()
        };
        let active = |params: &VideoParameters| {
            [0, 1].map(|id| match params {
                VideoParameters::Avc(sets) => sets.decoder_ebsp(id).is_some(),
                VideoParameters::Hevc(sets) => sets.decoder_parameters(id).is_some(),
                VideoParameters::Missing => false,
            })
        };
        for (kind, inspect_target, records) in [
            (
                crate::units::AVC_DECODER_CONFIG,
                crate::targets::H264_AVCC_CONFIG,
                [
                    avcc(&[0x68, 0xce, 0x3c, 0x80]),
                    avcc(&[0x68, 0x53, 0x8f, 0x20]),
                ],
            ),
            (
                crate::units::HEVC_DECODER_CONFIG,
                crate::targets::HEVC_HVCC_CONFIG,
                [hvcc(0), hvcc(1)],
            ),
        ] {
            let source = ByteSource::from_bytes("configs", records.concat().into());
            let split = records[0].len();
            for format in [crate::formats::RTSP, crate::formats::FLV] {
                let mut timeline = ParameterTimeline::default();
                for (i, byte_range) in [0..split, split..source.len()].into_iter().enumerate() {
                    let unit = SubUnit {
                        id: SubUnitId(i as u32),
                        frame_id: FrameId(i as u32),
                        kind,
                        label: String::new(),
                        byte_range,
                        inspect_target,
                    };
                    timeline.observe(format.profile.configuration_update, &source, &unit);
                }
                assert_eq!(active(timeline.at(0)), [true, false]);
                assert_eq!(
                    active(timeline.at_frame(FrameId(1), split)),
                    [format == crate::formats::RTSP, true]
                );
                let merged = format == crate::formats::RTSP;
                let committed = timeline.declarations(FrameId(1)).unwrap();
                assert_eq!(committed.len(), if merged { 1 } else { 2 });
                let chain = timeline
                    .snapshot(FrameId(1), split)
                    .unwrap()
                    .activation(1, 0, None);
                assert_eq!(chain.sps.unwrap().frame, FrameId(u32::from(!merged)));
                assert_eq!(chain.pps.unwrap().frame, FrameId(1));
                assert_eq!(chain.pps.unwrap().ordinal, 1);
                assert!(chain.vps.is_none());
            }
        }
    }

    #[test]
    fn avc_resume_preserves_the_original_pps_and_its_users() {
        use crate::{DecoderParameters, Inputs, formats};
        use wire_codec::nalu::find_annexb_nalu_ranges;

        let main = include_bytes!("../../../decode/tests/avc_cabac.h264");
        let baseline = include_bytes!("../../../decode/tests/avc_cavlc.h264");
        let mut units = find_annexb_nalu_ranges(main);
        let sps = units.next().unwrap().0;
        let first_slice = units.nth(1).unwrap().0.start;
        let temporary = &baseline[find_annexb_nalu_ranges(baseline).next().unwrap().0];
        let inspect = |replacement: &[u8]| {
            let data = [&main[..], temporary, replacement, &main[first_slice..]].concat();
            Inputs::from_source(
                ByteSource::from_bytes("resume.h264", data.into()),
                formats::AVC_ANNEX_B,
            )
            .unwrap()
        };
        let suspended = inspect(&[]);
        let blocked = suspended
            .sub_units
            .iter()
            .filter(|unit| unit.byte_range.start >= main.len() + temporary.len())
            .collect::<Vec<_>>();
        assert_eq!(blocked.len(), 3);
        for unit in blocked {
            assert!(suspended.parameter_selection(unit.id).is_none());
            assert!(suspended.parameter_activation(unit.id).is_none());
        }

        let session = inspect(&main[sps]);
        let pictures = session
            .sub_units
            .iter()
            .filter_map(|unit| session.parameter_activation(unit.id))
            .collect::<Vec<_>>();
        assert_eq!(pictures.len(), 6);
        let owner = pictures[0].pps.unwrap();
        assert!(pictures.iter().all(|chain| chain.pps == Some(owner)));
        assert_ne!(pictures[0].sps, pictures[3].sps);
        assert_eq!(session.parameter_users(owner).unwrap().len(), 6);
        let effects = session
            .frames
            .iter()
            .flat_map(|frame| session.parameter_changes(frame.id))
            .filter(|change| change.kind == ParameterKind::Pps)
            .map(|change| change.outcome)
            .collect::<Vec<_>>();
        assert_eq!(
            effects,
            [
                ParameterOutcome::Installed,
                ParameterOutcome::Suspended,
                ParameterOutcome::Resumed,
            ]
        );
    }

    #[test]
    fn exhausted_history_keeps_decoder_state_and_never_reuses_a_replaced_owner() {
        let sps = [0x67, 0x42, 0, 0x1e, 0xda, 5, 7, 0xe4];
        let pps = [0x68, 0xce, 0x3c, 0x80];
        let mut timeline = ParameterTimeline {
            retained: MAX_PARAMETER_CHANGES - 2,
            ..Default::default()
        };
        let position = |id| Position {
            frame: FrameId(id),
            unit: Some(SubUnitId(id)),
            ordinal: 0,
            before: 0,
            after: 1,
        };
        for (id, bytes) in [(0, &sps[..]), (1, &pps[..]), (2, &pps[..])] {
            timeline
                .observe_avc(position(id), Bytes::copy_from_slice(bytes))
                .unwrap();
        }
        let prefix = timeline.clone();
        let unchanged = prefix
            .snapshot(FrameId(2), 1)
            .unwrap()
            .activation(0, 0, None);
        assert_eq!(unchanged.pps.unwrap().frame, FrameId(1));
        assert_eq!(unchanged.sps.unwrap().frame, FrameId(0));
        let mut replacement = sps;
        replacement[3] += 1;
        timeline
            .observe_avc(position(3), Bytes::copy_from_slice(&replacement))
            .unwrap();
        let current = timeline.snapshot(FrameId(3), 1).unwrap();
        let chain = current.activation(0, 0, None);
        assert_eq!(chain.pps, unchanged.pps);
        assert_eq!(chain.sps, None);
        assert_eq!(
            current.sets.avc().decoder_ebsp(0).unwrap().0,
            &replacement[1..]
        );
        assert_eq!(
            prefix
                .at_frame(FrameId(3), 1)
                .avc()
                .decoder_ebsp(0)
                .unwrap()
                .0,
            &sps[1..]
        );
        assert_eq!(timeline.first_omitted(), Some(FrameId(2)));
        assert_eq!(timeline.omitted(), 2);
        assert_eq!(prefix.omitted(), 1);
        assert!(timeline.declarations(FrameId(3)).is_none());
        assert!(timeline.changes_for(FrameId(3)).is_empty());
    }

    #[test]
    fn same_offset_has_one_effective_snapshot() {
        let mut timeline = ParameterTimeline::default();
        let initial = VideoParameters::Avc(Arc::default());
        let update = VideoParameters::Hevc(Arc::default());
        timeline.record(7, &initial);
        timeline.record(11, &initial);
        timeline.record(11, &update);
        timeline.record(11, &initial);
        timeline.record(11, &update);
        assert_eq!(timeline.changes.len(), 2);
        timeline.record(8, &VideoParameters::Missing);
        timeline.record(10, &initial);
        assert!(matches!(timeline.at(9), VideoParameters::Missing));
        assert!(matches!(timeline.at(6), VideoParameters::Missing));
        assert!(matches!(timeline.at(10), VideoParameters::Avc(_)));
        assert!(matches!(timeline.at(11), VideoParameters::Hevc(_)));
    }
}
