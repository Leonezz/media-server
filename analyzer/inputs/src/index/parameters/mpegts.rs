//! Bind demux decisions to physical NALs while both are in scope. A TS
//! parameter table can advance even when the demuxer emits no media.
use std::{collections::HashSet, ops::Range, sync::Arc};

use codec_common::video::{InbandParameterSets, ParameterEvent, VideoConfig};
use codec_h26x::{ParameterEffect, ParameterKey, ParameterKind, ParameterNal, ParameterOmissions};
use codec_h264::{errors::H264CodecError, nalu::NalUnit, slice::AvcParameterSets};
use codec_hevc::nalu::HevcNalUnit;
use imbl::HashMap;
use tokio_util::bytes::Bytes;
use wire_codec::WireDecode;

use super::{
    ContainerParameters, ParameterPhase, ParameterSnapshot, ParameterTimeline, Position,
    VideoParameters,
};
use crate::{
    AnalyzerResult, FrameId, MediaFrame, SubUnitId, TrackId, codecs,
    ingest::{
        mpeg::{MpegUnitSpec, read_ranges},
        presentation::InBandConfiguration,
    },
};

/// Transport facts for one PES, ordered by the same owner as the video
/// demux. Packet numbers are local to a table. Its first packet has a
/// session-wide identity even when an HLS segment restarts numbering.
#[derive(Debug)]
pub struct ParameterPes {
    pub table: u64,
    pub packet_seq: u64,
    pub discontinuity_sequence: Option<u64>,
    pub after_discontinuity: bool,
    pub previous_update: Option<u64>,
    pub changes: Vec<ParameterNal>,
    pub omitted: ParameterOmissions,
    pub omitted_prefix: usize,
    pub missing_prefix: bool,
    pub publication: Option<ParameterPublication>,
}

/// Only declarations present in this decoder record can explain its publication.
/// Unresolved chains and excess avcC entries stay pending in the TS table.
#[derive(Debug)]
pub struct ParameterPublication {
    frame: FrameId,
    included: HashSet<ParameterKey>,
}

impl ParameterPublication {
    pub fn frame(&self) -> FrameId {
        self.frame
    }

    pub fn from_config(frame: FrameId, config: &VideoConfig) -> Option<Self> {
        let mut included = HashSet::new();
        InbandParameterSets::from_config_with(config, |event| {
            let ParameterEvent::Change { effect, .. } = event else {
                return;
            };
            // Record membership is separate from slice decoder support.
            // Never infer a key for a NAL that did not identify its slot.
            match effect {
                ParameterEffect::Installed(key)
                | ParameterEffect::Unchanged(key)
                | ParameterEffect::Invalidated(key) => {
                    included.insert(key);
                }
                ParameterEffect::Rejected { kind, id: Some(id) } => {
                    included.insert(ParameterKey::new(kind, id));
                }
                _ => {}
            }
        })?;
        Some(Self { frame, included })
    }
}

impl ParameterPes {
    /// A delivered picture without its transport-side observations.
    pub fn unobserved() -> Self {
        Self {
            table: 0,
            packet_seq: 0,
            discontinuity_sequence: None,
            after_discontinuity: false,
            previous_update: None,
            changes: Vec::new(),
            omitted: ParameterOmissions::default(),
            omitted_prefix: 0,
            missing_prefix: true,
            publication: None,
        }
    }
}

#[derive(Clone, Debug, Default)]
struct Track {
    table: Option<u64>,
    sequence: Option<u64>,
    epoch: u64,
    last_update: Option<u64>,
    configuration: Option<FrameId>,
    reset: bool,
    pending: HashMap<ParameterKey, SubUnitId>,
    // At most one short body per AVC PPS ID. Never pin its whole source.
    waiting: HashMap<u8, (u8, NalUnit)>,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct TsParameters {
    tracks: HashMap<TrackId, Track>,
    pub(crate) committed: ContainerParameters,
}

impl TsParameters {
    pub(crate) fn await_source(&mut self, config: &MediaFrame) {
        let timelines = match config.codec {
            codecs::AVC => &mut self.committed.avc,
            codecs::HEVC => &mut self.committed.hevc,
            _ => return,
        };
        timelines
            .entry(config.track_id)
            .or_default()
            .awaiting_sources
            .insert(config.id);
    }

    pub(crate) fn record(
        &mut self,
        frame: &MediaFrame,
        pes: ParameterPes,
        units: &[MpegUnitSpec],
        read: &impl Fn(Range<usize>) -> AnalyzerResult<Bytes>,
    ) {
        let timeline = match frame.codec {
            codecs::AVC => self.committed.avc.entry(frame.track_id).or_default(),
            codecs::HEVC => self.committed.hevc.entry(frame.track_id).or_default(),
            _ => return,
        };
        let track = self.tracks.entry(frame.track_id).or_default();
        let new_table = track.table != Some(pes.table);
        let scope_changed =
            track.table.is_some() && (new_table || track.sequence != pes.discontinuity_sequence);
        track.epoch = crate::ingest::mpegts::video_epoch(
            track.table.map(|_| track.epoch),
            pes.discontinuity_sequence,
            pes.after_discontinuity || scope_changed,
        );
        track.sequence = pes.discontinuity_sequence;
        track.table = Some(pes.table);
        if new_table {
            track.last_update = None;
        }
        timeline.omit(frame.id, pes.omitted_prefix);
        let missing = pes.missing_prefix
            || pes.omitted_prefix > 0
            || track.last_update != pes.previous_update;
        let mut unobserved = missing;
        if new_table || missing {
            track.clear();
            timeline.discontinuity(frame.id);
            track.last_update = pes.previous_update;
        }
        if !pes.changes.is_empty() || pes.omitted.count() > 0 {
            track.last_update = Some(pes.packet_seq);
        }
        let mut end = 0;
        for (index, change) in pes.changes.iter().enumerate() {
            // Only the parameter NALs are mounted on a non-media record.
            let position = if frame.kind == crate::FrameKind::Unit {
                index
            } else {
                change.ordinal
            };
            let Some(unit) = units
                .get(position)
                .filter(|u| u.ranges.iter().map(Range::len).sum::<usize>() == change.range.len())
            else {
                unobserved = true;
                track.clear();
                timeline.record_frame(frame.id, end, ParameterSnapshot::default());
                break;
            };
            let at = Position {
                frame: frame.id,
                unit: Some(unit.unit),
                ordinal: change.ordinal,
                before: unit.span.start,
                after: unit.span.end,
            };
            end = at.after;
            let mut next = timeline
                .snapshot(at.frame, at.before)
                .cloned()
                .unwrap_or_default();
            timeline.apply(&mut next, at, ParameterPhase::InBand, change.effect);
            let bytes = || read_ranges(&unit.ranges, read);
            let applied = match change.effect {
                ParameterEffect::Installed(key) => {
                    track.pending.insert(key, unit.unit);
                    bytes().map(|bytes| {
                        track.install(&mut next, frame.codec == codecs::AVC, key, bytes)
                    })
                }
                ParameterEffect::Unchanged(key) => {
                    let Some(sets) = track.retry_picture(&mut next.sets, key) else {
                        continue;
                    };
                    // A repeat may become parseable under the current SPS.
                    // Only an installation can displace the original declaration.
                    bytes().map(|bytes| {
                        sets.observe_bytes(bytes);
                    })
                }
                _ => continue,
            };
            if applied.is_err() {
                unobserved = true;
                track.clear();
                next = ParameterSnapshot::default();
            }
            timeline.record_frame(at.frame, at.after, next);
        }
        if unobserved {
            timeline.unobserved(frame.id);
        }
        if let Some(ordinal) = pes.omitted.first_ordinal() {
            // A slice between the last retained decision and the first
            // omitted one still used the earlier snapshot. Standalone
            // records contain only the retained parameter NALs.
            let cutoff = if frame.kind == crate::FrameKind::Unit {
                end
            } else {
                units.get(ordinal).map_or(end, |unit| unit.span.start)
            };
            timeline.omit(frame.id, pes.omitted.count());
            timeline.record_frame(frame.id, cutoff, ParameterSnapshot::default());
            track.clear();
        }
        if let Some(publication) = pes.publication {
            timeline.awaiting_sources.remove(&publication.frame);
            self.publish(frame.track_id, publication);
        } else if frame.kind != crate::FrameKind::Unit && std::mem::take(&mut track.reset) {
            // A live configuration can be delivered before its physical
            // parameter records. Only a sample can consume a pending reset.
            self.committed.publications.insert(
                frame.id,
                InBandConfiguration {
                    reset: true,
                    units: Arc::default(),
                },
            );
        }
    }

    pub(crate) fn publish(&mut self, id: TrackId, publication: ParameterPublication) {
        let Some(track) = self.tracks.get_mut(&id) else {
            return;
        };
        let mut units = Vec::new();
        track.pending.retain(|key, unit| {
            if !publication.included.contains(key) {
                return true;
            }
            units.push(*unit);
            false
        });
        units.sort_unstable_by_key(|u| u.0);
        track.configuration = Some(publication.frame);
        self.committed.publications.insert(
            publication.frame,
            InBandConfiguration {
                reset: std::mem::take(&mut track.reset),
                units: units.into(),
            },
        );
    }

    pub(crate) fn configuration(&self, track: TrackId) -> Option<FrameId> {
        self.tracks.get(&track)?.configuration
    }

    pub(crate) fn epoch(&self, track: TrackId) -> u64 {
        self.tracks.get(&track).map_or(0, |t| t.epoch)
    }
}

impl ParameterTimeline {
    fn unobserved(&mut self, id: FrameId) {
        if self.first_unobserved.is_none() {
            self.first_unobserved = Some(id);
        }
        self.unobserved = self.unobserved.saturating_add(1);
    }
}

impl Track {
    fn clear(&mut self) {
        self.reset = true;
        self.configuration = None;
        self.pending.clear();
        self.waiting.clear();
    }

    // A deferred PPS already retries on SPS arrival. An installed but
    // suspended PPS may also be retransmitted under a new chroma format.
    fn retry_picture<'a>(
        &self,
        current: &'a mut VideoParameters,
        key: ParameterKey,
    ) -> Option<&'a mut AvcParameterSets> {
        let VideoParameters::Avc(sets) = current else {
            return None;
        };
        (key.kind == ParameterKind::Pps
            && !self.waiting.contains_key(&key.id)
            && sets.decoder_ebsp(key.id).is_none())
        .then(|| Arc::make_mut(sets))
    }

    // The demuxer owns declarations. The codec separately decides if enough
    // syntax is available for parsing a slice. Do not let a failed parse use
    // an older version of the replaced slot.
    fn install(
        &mut self,
        next: &mut ParameterSnapshot,
        avc: bool,
        key: ParameterKey,
        bytes: Bytes,
    ) {
        if avc {
            let mut sets = next.sets.avc().clone();
            let Ok(nal) = NalUnit::decode_exact(bytes) else {
                next.sets = VideoParameters::Missing;
                return;
            };
            self.install_avc(&mut sets, key, nal);
            next.sets = VideoParameters::Avc(Arc::new(sets));
        } else {
            let previous = next.sets.hevc();
            let mut sets = previous.clone();
            let mut applied = false;
            if let Ok(nal) = HevcNalUnit::decode_exact(bytes) {
                sets.observe_with(&nal, |effect| {
                    applied = matches!(effect, ParameterEffect::Installed(k)
                        | ParameterEffect::Unchanged(k)
                        | ParameterEffect::Invalidated(k) if k == key);
                });
            }
            if !applied {
                // An ignored layer or unparseable replacement must not
                // inherit the previous base-layer slot or erase other IDs.
                sets = previous.clone();
                sets.invalidate_slot(key);
            }
            next.sets = VideoParameters::Hevc(Arc::new(sets));
        }
    }

    fn install_avc(&mut self, sets: &mut AvcParameterSets, key: ParameterKey, nal: NalUnit) {
        if key.kind == ParameterKind::Pps {
            self.waiting.remove(&key.id);
            if let Err(error) = sets.try_observe(&nal) {
                sets.remove_picture(key.id);
                if let H264CodecError::MissingSps { id } = error {
                    self.waiting.insert(
                        key.id,
                        (
                            id,
                            NalUnit::new(nal.header, Bytes::copy_from_slice(&nal.body)),
                        ),
                    );
                }
            }
        } else if sets.try_observe(&nal).is_ok() {
            self.waiting.retain(|_, (sps, pps)| {
                if *sps != key.id {
                    return true;
                }
                let _ = sets.try_observe(pps);
                false
            });
        } else {
            *sets = AvcParameterSets::default();
        }
    }
}
