//! Each direction is its own contiguous stream of captured HTTP bytes.
//! Spans are half-open. Framing and the regenerated FLV preamble never map
//! to the other domain. No socket or TCP offsets are inferred here.
use std::{fmt, ops::Range};

use tokio_util::bytes::Bytes;

use crate::{
    AnalysisSession, ByteSource, HttpPartKind, HttpRecord, InputFormat, SessionOrigin, SnapshotVec,
    TransportId, source::ByteSourceBuilder,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HttpDirection {
    Rx,
    Tx,
}

impl HttpDirection {
    pub fn label(self) -> &'static str {
        match self {
            Self::Rx => "HTTP Rx",
            Self::Tx => "HTTP Tx",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpSegment {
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
pub(super) struct HttpIndex {
    rx: Stream,
    tx: Stream,
    segments: SnapshotVec<HttpSegment>,
}

// The byte builders can contain credentials. Only log counters.
impl fmt::Debug for HttpIndex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("HttpIndex")
            .field("rx_bytes", &self.rx.source.len())
            .field("tx_bytes", &self.tx.source.len())
            .field("segments", &self.segments.len())
            .finish()
    }
}

impl HttpIndex {
    fn stream(&self, direction: HttpDirection) -> &Stream {
        match direction {
            HttpDirection::Rx => &self.rx,
            HttpDirection::Tx => &self.tx,
        }
    }

    pub(super) fn append(&mut self, record: TransportId, http: &HttpRecord) {
        if http.bytes.is_empty() {
            return;
        }
        let tx = http.kind == HttpPartKind::Request;
        let stream = if tx { &mut self.tx } else { &mut self.rx };
        let start = stream.source.len();
        stream.source.push(http.bytes.clone());
        stream.records.push((record, start..stream.source.len()));
        let Some(media) = http.media_range.as_ref() else {
            return;
        };
        // A rejected/restarted response may reuse offsets. Don't attach
        // ambiguous spans or break binary search on an existing snapshot.
        if tx
            || media.is_empty()
            || media.len() > http.data_range.len()
            || http.data_range.end > http.bytes.len()
            || self
                .segments
                .last()
                .is_some_and(|s| s.media.end > media.start)
        {
            return;
        }
        let end = start + http.data_range.end;
        self.segments.push(HttpSegment {
            record,
            wire: end - media.len()..end,
            media: media.clone(),
        });
    }
}

impl AnalysisSession {
    /// Snapshot shares the captured record buffers. Scrolling never flattens
    /// all records, even when a row straddles a chunk boundary.
    pub fn http_stream(&self, direction: HttpDirection) -> Option<ByteSource> {
        let source = &self.index.http.stream(direction).source;
        (!source.is_empty()).then(|| source.snapshot(direction.label(), Bytes::new()))
    }

    pub fn http_record_span(&self, record: TransportId) -> Option<(HttpDirection, Range<usize>)> {
        let kind = self.transport_event(record)?.http.as_ref()?.kind;
        let direction = if kind == HttpPartKind::Request {
            HttpDirection::Tx
        } else {
            HttpDirection::Rx
        };
        let records = &self.index.http.stream(direction).records;
        let (id, span) = records.get(records.partition_point(|(id, _)| id.0 < record.0))?;
        (*id == record).then(|| (direction, span.clone()))
    }

    pub fn http_record_at(
        &self,
        direction: HttpDirection,
        byte: usize,
    ) -> Option<(TransportId, usize)> {
        let records = &self.index.http.stream(direction).records;
        let (id, span) = records.get(records.partition_point(|(_, span)| span.end <= byte))?;
        Some((*id, byte.checked_sub(span.start)?))
    }

    /// Return verified intersections in media order. A live capture can
    /// publish HTTP before an FLV tag is complete. Check against the current
    /// snapshot, including the rest of each intersecting packet fragment so
    /// that a coincidental match of one byte cannot identify a rejected tag.
    pub fn http_media_spans(&self, range: Range<usize>) -> Vec<HttpSegment> {
        if self.origin != SessionOrigin::ReconstructedFlv
            || self.format != InputFormat::Flv
            || range.is_empty()
            || range.start >= self.source.len()
        {
            return vec![];
        }
        let segments = &self.index.http.segments;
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
            let Some(http) = self.transport_event(s.record).and_then(|e| e.http.as_ref()) else {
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
            let local = http.data_range.end - (s.media.end - check.start);
            if let Some(bytes) = http.bytes.get(local..local + check.len())
                && self.source.matches_at(check.start, bytes)
            {
                let wire = s.wire.start + (media.start - s.media.start);
                result.push(HttpSegment {
                    record: s.record,
                    wire: wire..wire + media.len(),
                    media,
                });
            }
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::demo::{build_demo_flv_bytes, http_flv_demo};

    #[test]
    fn captured_directions_and_split_length_are_reversible() {
        let bytes = build_demo_flv_bytes();
        let start = bytes
            .windows(8)
            .position(|p| p == [0, 0, 0, 64, 65, 154, 238, 255])
            .unwrap();
        let session = http_flv_demo(bytes.clone()).unwrap();
        let rx = session.http_stream(HttpDirection::Rx).unwrap();
        let tx = session.http_stream(HttpDirection::Tx).unwrap();
        assert_eq!(tx.slice(0..3).unwrap(), b"GET");
        assert_eq!(rx.slice(0..4).unwrap(), b"HTTP");
        assert!(
            session
                .http_record_at(HttpDirection::Tx, tx.len())
                .is_none()
        );
        assert!(
            session
                .http_record_at(HttpDirection::Rx, rx.len())
                .is_none()
        );
        let parts = session.http_media_spans(start..start + 4);
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[0].media, start..start + 2);
        assert_eq!(parts[1].media, start + 2..start + 4);
        assert!(parts[0].wire.end < parts[1].wire.start);
        assert!(session.http_media_spans(0..13).is_empty());
        for part in parts {
            let (dir, record) = session.http_record_span(part.record).unwrap();
            assert_eq!(dir, HttpDirection::Rx);
            assert_eq!(
                rx.slice_bytes(part.wire.clone()).unwrap(),
                bytes.slice(part.media.clone())
            );
            let (id, local) = session.http_record_at(dir, part.wire.start).unwrap();
            assert_eq!(id, part.record);
            assert_eq!(record.start + local, part.wire.start);
            assert!(session.transport_packet_at(id, local).is_some());
            assert!(session.transport_packet_at(id, 0).is_none());
        }
        assert!(!format!("{:?}", session.index.http).contains("example.invalid"));
    }

    #[test]
    fn mismatched_packet_cannot_be_identified_by_a_coincidental_byte() {
        let mut session = http_flv_demo(build_demo_flv_bytes()).unwrap();
        let tag = session.packets[0].byte_range.clone();
        let mut data = session.source.as_slice().to_vec();
        data[tag.start + 1] ^= 1;
        session.source = ByteSource::from_bytes("rejected", data.into());
        assert!(
            session
                .http_media_spans(tag.start..tag.start + 1)
                .is_empty()
        );
    }
}
