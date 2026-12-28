//! Slice context in decoding order. Ordinary NALs change state at the end
//! of their bytes. For interpreted MP4 samples the codec supplies both
//! the processing order and the current/deferred boundaries.

pub(crate) mod mp4;

use crate::index::BuiltinSession;
use std::sync::{Arc, LazyLock};

use codec_common::video::{ParameterEffect, ParameterKey, ParameterKind as SlotKind};
use codec_h264::{
    avc_decoder_configuration_record::AvcDecoderConfigurationRecord, nalu::NalUnit,
    nalu_type::NALUType, slice::AvcParameterSets,
};
use codec_hevc::{
    hvcc::HevcDecoderConfigurationRecord,
    nalu::{HevcNalUnit, HevcNaluHeader, HevcNaluType},
    slice::HevcParameterSets,
};
use serde::Serialize;
use tokio_util::bytes::Bytes;
use wire_codec::WireDecode;

use crate::{
    AnalysisSession, ByteSource, ConfigurationUpdate, FrameId, MediaFrame, SnapshotVec, SubUnit,
    SubUnitId, SubUnitKind,
};

#[derive(Debug, Clone, Default)]
pub(crate) enum VideoParameters {
    #[default]
    Missing,
    Avc(Arc<AvcParameterSets>),
    Hevc(Arc<HevcParameterSets>),
}

impl VideoParameters {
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

/// Opaque, track-local identity of a decoder parameter snapshot. Compare only
/// within one source revision. An update inside an AU can precede its first
/// slice even if no complete container configuration was published.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParameterRevision(FrameId, usize);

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
    changes: imbl::OrdMap<(FrameId, usize), ParameterBoundary>,
    // Most readers use the physical offset. Preserve only exceptions, so
    // a later seek never needs to reassemble a packet to select parameters.
    positions: imbl::HashMap<crate::SubUnitId, usize>,
    declarations: imbl::HashMap<FrameId, SnapshotVec<ParameterDeclaration>>,
    attempts: imbl::HashMap<FrameId, Arc<Vec<ParameterChange>>>,
    retained: usize,
    omitted: usize,
    first_omitted: Option<FrameId>,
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

    /// Read the evidence and its revision at the same decode position.
    /// Reassembled units can have a different physical source offset.
    pub(super) fn unit_snapshot(
        &self,
        unit: &SubUnit,
    ) -> Option<(ParameterRevision, &ParameterSnapshot)> {
        let start = self
            .positions
            .get(&unit.id)
            .copied()
            .unwrap_or(unit.byte_range.start);
        self.revision_at(unit.frame_id, start)
    }

    pub(super) fn at_unit(&self, unit: &SubUnit) -> &VideoParameters {
        self.unit_snapshot(unit)
            .map_or(&VideoParameters::Missing, |(_, snapshot)| &snapshot.sets)
    }

    // Byte position alone cannot order a file with mdat before moov, or
    // two changes that select the same sample description again.
    fn revision_at(
        &self,
        frame: FrameId,
        start: usize,
    ) -> Option<(ParameterRevision, &ParameterSnapshot)> {
        let (&(id, offset), boundary) = self.changes.get_prev(&(frame, start))?;
        Some((ParameterRevision(id, offset), &boundary.snapshot))
    }

    pub(super) fn snapshot(&self, frame: FrameId, start: usize) -> Option<&ParameterSnapshot> {
        self.revision_at(frame, start).map(|(_, snapshot)| snapshot)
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
        if !unchanged {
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
        let declaration = self.record_attempt(at, phase, effect);
        if let ParameterEffect::Installed(key) | ParameterEffect::Invalidated(key) = effect {
            if let Some(declaration) = declaration {
                snapshot.slots.insert(key, declaration);
            } else {
                snapshot.slots.remove(&key);
            }
        }
    }

    fn record_attempt(
        &mut self,
        at: Position,
        phase: ParameterPhase,
        effect: ParameterEffect,
    ) -> Option<ParameterDeclaration> {
        use ParameterEffect as E;
        use ParameterOutcome as O;
        let (kind, id, outcome) = match effect {
            E::Installed(k) => (k.kind, Some(k.id), O::Installed),
            E::Unchanged(k) => (k.kind, Some(k.id), O::Unchanged),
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
                self.declarations
                    .entry(at.frame)
                    .or_default()
                    .push(declaration);
                return Some(declaration);
            }
        } else {
            self.omit(at.frame, 1);
        }
        None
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
            if let Some(id) = unit.unit {
                let indexed = crate::IndexedNal::checked_unit(record.units, frame.id, id)
                    .map_err(|error| error.in_frame(frame))?;
                if indexed.byte_range.start != unit.before {
                    trial.positions.insert(id, unit.before);
                }
            }
            let read = |n| {
                unit.backing
                    .source_prefix(record.source, n)
                    .map_err(|error| {
                        ReferenceError::at(
                            frame,
                            "references.read",
                            unit.unit,
                            "Parameter set unavailable",
                            error,
                        )
                    })
            };
            // Keep the layer and length gate on the codec's snapshot
            // boundary, before reading an ineligible parameter set.
            if is_avc {
                if !read(1)?
                    .first()
                    .is_some_and(|&b| NALUType::from_header_byte(b).parameter_kind().is_some())
                {
                    continue;
                }
                let bytes = read(unit.backing.byte_len())?;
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
                let prefix = read(HevcNaluHeader::LEN)?;
                let Some(kind) = prefix
                    .first()
                    .and_then(|&b| HevcNaluType::from_header_byte(b).parameter_kind())
                else {
                    continue;
                };
                let len = unit.backing.byte_len();
                let skipped = match HevcNaluHeader::from_prefix(&prefix) {
                    Ok(header) => HevcParameterSets::skipped_parameter_effect(header, len),
                    Err(_) => Some(ParameterEffect::Rejected { kind, id: None }),
                };
                if let Some(effect) = skipped {
                    trial.record_attempt(at, ParameterPhase::InBand, effect);
                } else {
                    trial.observe_hevc(at, read(len)?);
                }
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
        match unit.kind {
            crate::units::AVC_DECODER_CONFIG => {
                if let Ok(cfg) = AvcDecoderConfigurationRecord::decode_exact(bytes) {
                    let mut sets = next.sets.avc().clone();
                    sets.update_from_avcc_with(&cfg, |ordinal, effect| {
                        self.apply(
                            &mut next,
                            Position { ordinal, ..at },
                            ParameterPhase::Configuration,
                            effect,
                        );
                    });
                    next.sets = VideoParameters::Avc(Arc::new(sets));
                } else {
                    next = ParameterSnapshot::default();
                }
            }
            crate::units::HEVC_DECODER_CONFIG => {
                if let Ok(cfg) = HevcDecoderConfigurationRecord::decode_exact(bytes) {
                    let mut sets = next.sets.hevc().clone();
                    sets.update_from_hvcc_with(&cfg, |ordinal, effect| {
                        self.apply(
                            &mut next,
                            Position { ordinal, ..at },
                            ParameterPhase::Configuration,
                            effect,
                        );
                    });
                    next.sets = VideoParameters::Hevc(Arc::new(sets));
                } else {
                    next = ParameterSnapshot::default();
                }
            }
            _ => return,
        }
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
    fn parameter_timeline(&self, frame: FrameId) -> Option<&ParameterTimeline>;
    fn video_parameters(&self, frame: Option<FrameId>, start: usize) -> &VideoParameters {
        let Some(id) = frame else {
            return &VideoParameters::Missing;
        };
        self.parameter_timeline(id)
            .map_or(&VideoParameters::Missing, |timeline| {
                timeline.at_frame(id, start)
            })
    }
    fn physical_parameters(
        &self,
        frame: Option<&MediaFrame>,
        range: &std::ops::Range<usize>,
    ) -> SampleContext<'_>;
    fn unit_parameters(&self, unit: &SubUnit) -> &VideoParameters;
}

impl ParameterQuery for AnalysisSession {
    fn parameter_timeline(&self, id: FrameId) -> Option<&ParameterTimeline> {
        let frame = self.frame(id)?;
        self.builtin()?
            .video(frame.codec.id()?)?
            .parameters(frame.track_id)
    }

    fn physical_parameters(
        &self,
        frame: Option<&MediaFrame>,
        range: &std::ops::Range<usize>,
    ) -> SampleContext<'_> {
        let Some(frame) = frame else {
            return (&VideoParameters::Missing).into();
        };
        let Some(timeline) = self.parameter_timeline(frame.id) else {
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
        let Some(timeline) = self.parameter_timeline(unit.frame_id) else {
            return &VideoParameters::Missing;
        };
        if unit.inspect_target == crate::targets::H264_PPS
            && !timeline.positions.contains_key(&unit.id)
        {
            return self
                .physical_parameters(self.frame(unit.frame_id), &unit.byte_range)
                .current();
        }
        timeline.at_unit(unit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
