//! Each direction is its own contiguous stream of captured wire bytes.
//! Spans are half-open. Framing and the regenerated FLV preamble never map
//! to the other domain. No socket or TCP offsets are inferred here.
use std::{fmt, ops::Range};

use tokio_util::bytes::Bytes;

use crate::{
    AnalysisSession, ByteSource, SnapshotVec, TransportId, WireRecord, source::ByteSourceBuilder,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WireDirection {
    Rx,
    Tx,
}

impl WireDirection {
    pub fn label(self) -> &'static str {
        match self {
            Self::Rx => "Wire Rx",
            Self::Tx => "Wire Tx",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct WireSegment {
    pub record: TransportId,
    pub wire: Range<usize>,
    pub media: Range<usize>,
}

#[derive(Default, Clone)]
struct Stream {
    source: ByteSourceBuilder,
    records: SnapshotVec<(TransportId, Range<usize>)>,
}

#[derive(Default, Clone)]
pub(super) struct WireIndex {
    protocol: Option<&'static str>,
    rx: Stream,
    tx: Stream,
    segments: SnapshotVec<WireSegment>,
}

// The byte builders can contain credentials. Only log counters.
impl fmt::Debug for WireIndex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WireIndex")
            .field("rx_bytes", &self.rx.source.len())
            .field("tx_bytes", &self.tx.source.len())
            .field("segments", &self.segments.len())
            .finish()
    }
}

impl WireIndex {
    fn stream(&self, direction: WireDirection) -> &Stream {
        match direction {
            WireDirection::Rx => &self.rx,
            WireDirection::Tx => &self.tx,
        }
    }

    pub(super) fn append(
        &mut self,
        record: TransportId,
        wire: &WireRecord,
        added: &mut Vec<WireSegment>,
    ) {
        if wire.bytes.is_empty() {
            return;
        }
        self.protocol = Some(match self.protocol {
            Some(previous) if previous != wire.kind.protocol => "Transport",
            _ => wire.kind.protocol,
        });
        let tx = wire.kind.direction == WireDirection::Tx;
        let stream = if tx { &mut self.tx } else { &mut self.rx };
        let start = stream.source.len();
        stream.source.push(wire.bytes.clone());
        stream.records.push((record, start..stream.source.len()));
        if tx {
            return;
        }
        added.extend(wire.media_spans().map(|(local, media)| WireSegment {
            record,
            wire: start + local.start..start + local.end,
            media,
        }));
    }

    // Wire bytes follow capture order. Concurrent responses can complete
    // boxes in another order, so only their reverse lookup is sorted.
    pub(super) fn link_media(&mut self, mut added: Vec<WireSegment>) {
        added.sort_by_key(|s| s.media.start);
        for segment in added {
            // Reject overlapping offsets, including a restarted response.
            if self
                .segments
                .last()
                .is_none_or(|s| s.media.end <= segment.media.start)
            {
                self.segments.push(segment);
            }
        }
    }
}

impl AnalysisSession {
    pub fn wire_protocol(&self) -> Option<&'static str> {
        self.navigation().wire.protocol
    }

    /// Snapshot shares the captured record buffers. Scrolling never flattens
    /// all records, even when a row straddles a chunk boundary.
    pub fn wire_stream(&self, direction: WireDirection) -> Option<ByteSource> {
        let source = &self.navigation().wire.stream(direction).source;
        (!source.is_empty()).then(|| source.snapshot(direction.label(), Bytes::new()))
    }

    pub fn wire_record_span(&self, record: TransportId) -> Option<(WireDirection, Range<usize>)> {
        let kind = self.transport_event(record)?.wire.as_ref()?.kind;
        let direction = kind.direction;
        let records = &self.navigation().wire.stream(direction).records;
        let (id, span) = records.get(records.partition_point(|(id, _)| id.0 < record.0))?;
        (*id == record).then(|| (direction, span.clone()))
    }

    pub fn wire_record_at(
        &self,
        direction: WireDirection,
        byte: usize,
    ) -> Option<(TransportId, usize)> {
        let records = &self.navigation().wire.stream(direction).records;
        let (id, span) = records.get(records.partition_point(|(_, span)| span.end <= byte))?;
        Some((*id, byte.checked_sub(span.start)?))
    }

    /// Return verified intersections in media order. A live capture can
    /// publish wire bytes before a media record is complete. Check against the current
    /// snapshot, including the rest of each intersecting packet fragment so
    /// that a coincidental match of one byte cannot identify a rejected tag.
    pub fn wire_media_spans(&self, range: Range<usize>) -> Vec<WireSegment> {
        if !self.supports_wire_mapping() || range.is_empty() || range.start >= self.source.len() {
            return vec![];
        }
        let segments = &self.navigation().wire.segments;
        let first = segments.partition_point(|s| s.media.end <= range.start);
        let mut result = vec![];
        for s in segments
            .range(first..)
            .take_while(|s| s.media.start < range.end)
        {
            let media =
                s.media.start.max(range.start)..s.media.end.min(range.end).min(self.source.len());
            if media.is_empty() {
                continue;
            }
            let Some(wire) = self.transport_event(s.record).and_then(|e| e.wire.as_ref()) else {
                continue;
            };
            let mut check = media.clone();
            for offset in [media.start, media.end - 1] {
                let i = self.packets.partition_point(|p| p.byte_range.end <= offset);
                if let Some(p) = self
                    .packets
                    .get(i)
                    .filter(|p| p.byte_range.contains(&offset))
                {
                    check.start = check.start.min(p.byte_range.start.max(s.media.start));
                    check.end = check.end.max(p.byte_range.end.min(s.media.end));
                }
            }
            let Some(local) = wire.local_offset(check.start) else {
                continue;
            };
            if let Some(bytes) = wire.bytes.get(local..local + check.len())
                && self.source.matches_at(check.start, bytes)
            {
                let wire = s.wire.start + (media.start - s.media.start);
                result.push(WireSegment {
                    record: s.record,
                    wire: wire..wire + media.len(),
                    media,
                });
            }
        }
        result
    }
}
