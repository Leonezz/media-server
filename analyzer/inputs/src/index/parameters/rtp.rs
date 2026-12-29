//! Link delivered decoder declarations to their original datagrams. The
//! decoder still reads the reconstructed record in its own byte domain.
use std::sync::Arc;

use super::{ParameterDeclaration, ParameterTimeline};
use crate::{FrameId, MediaFrame, PacketId, TrackAnalyzers, ingest::ContainerConfigs};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RtpRecordKind {
    Negotiated,
    Configuration,
    Picture { inserted_prefix: usize },
}

#[derive(Clone, Debug, PartialEq, Eq)]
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
    pub kind: RtpRecordKind,
    /// Decoder record order or original AU order, independent of offsets.
    pub parameters: Vec<(usize, RtpParameterSource)>,
    pub omitted: bool,
}

impl RtpParameterRecord {
    fn source(&self, ordinal: usize) -> &RtpParameterSource {
        if self.kind == RtpRecordKind::Negotiated {
            return &RtpParameterSource::Negotiated;
        }
        self.parameters
            .binary_search_by_key(&ordinal, |(i, _)| *i)
            .map_or(&RtpParameterSource::NotCaptured, |i| &self.parameters[i].1)
    }
}

/// None within the map is an RTP delivery awaiting its FrameLineage event.
#[derive(Clone, Debug, Default)]
pub(crate) struct RtpRecords(imbl::HashMap<FrameId, Option<Arc<RtpParameterRecord>>>);

impl ContainerConfigs {
    pub fn record_rtp_parameters(&mut self, id: FrameId, record: Option<RtpParameterRecord>) {
        self.rtp_parameters.0.insert(id, record.map(Arc::new));
    }
}

impl RtpRecords {
    pub(crate) fn record(&self, frame: FrameId) -> Option<&RtpParameterRecord> {
        self.0.get(&frame)?.as_deref()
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
        let Some(record) = self.0.get(&frame.id)? else {
            return Some(&RtpParameterSource::NotCaptured);
        };
        let ordinal = match record.kind {
            RtpRecordKind::Picture { inserted_prefix } => {
                // DemuxedVideo indexes one child per successfully encoded NAL.
                // A failed serialization can shift the rest of the list.
                let Some(index) = declaration
                    .unit
                    .and_then(|unit| frame.sub_units.iter().position(|id| *id == unit))
                else {
                    return Some(&RtpParameterSource::NotCaptured);
                };
                if frame.is_corrupted || index < inserted_prefix {
                    return Some(&RtpParameterSource::NotCaptured);
                }
                index
            }
            _ => declaration.ordinal,
        };
        Some(record.source(ordinal))
    }

    fn negotiated(&self, declaration: ParameterDeclaration) -> bool {
        self.record(declaration.frame).is_some_and(|record| {
            !matches!(record.kind, RtpRecordKind::Picture { .. })
                && record.source(declaration.ordinal) == &RtpParameterSource::Negotiated
        })
    }
}

impl ParameterTimeline {
    /// The receiver rebuilds its codec on a source change. A confirmed gap
    /// instead breaks picture continuity while retaining usable decoder sets.
    pub(crate) fn begin_rtp_record(
        &mut self,
        frame: &MediaFrame,
        records: &RtpRecords,
    ) -> (bool, usize) {
        let previous = self.last_rtp.and_then(|id| records.record(id));
        let record = records.record(frame.id);
        // An absent event cannot erase the identity needed to recognize
        // a later source switch, or prove that the next picture is current.
        if record.is_some() {
            self.last_rtp = Some(frame.id);
        }
        let changed = previous
            .zip(record)
            .is_some_and(|(a, b)| a.table != b.table);
        let gap = previous
            .zip(record)
            .is_some_and(|(a, b)| !changed && a.epoch != b.epoch);
        let revision = previous.filter(|_| !changed).map_or(0, |r| r.revision);
        let missed = record.is_none_or(|r| {
            let config = !matches!(r.kind, RtpRecordKind::Picture { .. });
            revision.checked_add(u64::from(config)) != Some(r.revision)
        });
        let mut incomplete = missed
            || record.is_some_and(|r| {
                r.omitted
                    || (frame.is_corrupted
                        && matches!(r.kind, RtpRecordKind::Picture { .. })
                        && !r.parameters.is_empty())
                    || r.parameters.iter().any(|(_, source)| !source.is_complete())
            });
        if changed {
            self.discontinuity(frame.id);
        } else if (gap || missed)
            && let Some(mut next) = self.snapshot(frame.id, 0).cloned()
        {
            let before = next.slots.len();
            next.slots
                .retain(|_, owner| !missed && records.negotiated(*owner));
            if next.slots.len() != before {
                incomplete = true;
                self.record_frame(frame.id, 0, next);
            }
        }
        // A copied prefix is already in the delivered configuration. If that
        // configuration was filtered out, keep ordinary decoder fallback,
        // but never use the IDR packet as the origin of its inserted NALs.
        let mut copied = 0;
        if let Some(RtpRecordKind::Picture { inserted_prefix }) = record.map(|r| r.kind)
            && inserted_prefix != 0
        {
            if !missed
                && revision != 0
                && !frame.is_corrupted
                && !matches!(self.at_frame(frame.id, 0), super::VideoParameters::Missing)
            {
                copied = inserted_prefix;
            } else {
                incomplete = true;
            }
        }
        if incomplete {
            self.awaiting_sources.insert(frame.id);
        }
        (changed || gap, copied)
    }
}
