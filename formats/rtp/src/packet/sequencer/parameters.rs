//! Packet-level provenance only. Rebuilding a NAL header or serializing a
//! decoder record does not establish byte offsets in the original datagram.
use std::sync::Arc;

use super::PacketOrigins;

#[derive(Clone, Debug)]
pub enum ParameterOrigin {
    /// Provided by the session description, with no RTP packet.
    Negotiated,
    /// The binding was not retained, or predates the capture.
    Unavailable,
    /// A single NAL or FU chain has index zero. An aggregate counts all NALs
    /// in the original packet, before grouping, reordering or prefix insertion.
    Packets {
        epoch: u64,
        packet_nal: usize,
        packets: PacketOrigins,
    },
}

impl ParameterOrigin {
    pub(crate) fn from_packets(epoch: u64, packet_nal: usize, packets: &PacketOrigins) -> Self {
        if packets.observed() {
            Self::Packets {
                epoch,
                packet_nal,
                packets: packets.clone(),
            }
        } else {
            Self::Unavailable
        }
    }

    pub(crate) fn packet_count(&self) -> usize {
        match self {
            Self::Packets { packets, .. } => packets.known_units().len(),
            _ => 0,
        }
    }
}

/// Bound the number of declarations and their packet fan-in independently.
/// Empty when capture is disabled. Completed snapshots are shared across AUs.
#[derive(Clone, Debug, Default)]
pub struct ParameterOrigins(Option<Arc<Entries>>);

#[derive(Clone, Debug, Default)]
struct Entries {
    nals: Vec<(usize, ParameterOrigin)>,
    packets: usize,
    omitted: bool,
}

impl ParameterOrigins {
    pub(crate) const MAX_PACKETS: usize = 32_768;
    const MAX_NALS: usize = 4_096;

    /// Decoder record ordinal (flattened in record order), or AU NAL ordinal
    /// for a parameter carried in an unmodified sample.
    pub fn entries(&self) -> &[(usize, ParameterOrigin)] {
        self.0.as_ref().map_or(&[], |v| &v.nals)
    }

    pub fn omitted(&self) -> bool {
        self.0.as_ref().is_some_and(|v| v.omitted)
    }

    pub(crate) fn at(&self, ordinal: usize) -> ParameterOrigin {
        let entries = self.entries();
        entries
            .binary_search_by_key(&ordinal, |(i, _)| *i)
            .map_or(ParameterOrigin::Unavailable, |i| entries[i].1.clone())
    }

    pub(crate) fn push(&mut self, ordinal: usize, source: ParameterOrigin) {
        let entries = Arc::make_mut(self.0.get_or_insert_with(Arc::default));
        let count = source.packet_count();
        if entries.nals.len() == Self::MAX_NALS || entries.packets + count > Self::MAX_PACKETS {
            entries.omitted = true;
            return;
        }
        entries.packets += count;
        entries.nals.push((ordinal, source));
    }

    pub(crate) fn append(&mut self, start: usize, other: Self) {
        let Some(more) = other.0 else { return };
        for (ordinal, source) in &more.nals {
            self.push(start + ordinal, source.clone());
        }
        if more.omitted {
            Arc::make_mut(self.0.get_or_insert_with(Arc::default)).omitted = true;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipped_evidence_retains_original_ordinals_and_frozen_prefix() {
        let mut origins = ParameterOrigins::default();
        let mut packets = PacketOrigins::single(0);
        for i in 1..super::super::MAX_ACCESS_UNIT_PACKETS {
            packets.append(&PacketOrigins::single(i as u64));
        }
        let count = ParameterOrigins::MAX_PACKETS / packets.units().len();
        for index in 0..count {
            origins.push(index, ParameterOrigin::from_packets(0, 0, &packets));
        }
        let saved = origins.clone();
        origins.push(count, ParameterOrigin::from_packets(0, 0, &packets));
        origins.push(count + 1, ParameterOrigin::Negotiated);
        assert!(origins.omitted());
        assert!(matches!(origins.at(count), ParameterOrigin::Unavailable));
        assert!(matches!(origins.at(count + 1), ParameterOrigin::Negotiated));
        assert_eq!(saved.entries().len(), count);
        assert!(!saved.omitted());

        let mut large = ParameterOrigins::default();
        for i in 0..=ParameterOrigins::MAX_NALS {
            large.push(i, ParameterOrigin::Negotiated);
        }
        assert_eq!(large.entries().len(), ParameterOrigins::MAX_NALS);
        assert!(large.omitted());
    }
}
