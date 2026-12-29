//! Packet-level provenance only. Rebuilding a NAL header or serializing a
//! decoder record does not establish byte offsets in the original datagram.
use std::{collections::HashMap, sync::Arc};

use codec_common::video::{ParameterCommit, ParameterEffect, ParameterPhase};

use super::PacketOrigins;

#[derive(Clone, Debug, PartialEq, Eq)]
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
    // Only present on active decoder snapshots. A replaced installation
    // must not appear at the position of its successor with the same ID.
    positions: HashMap<u64, usize>,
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

    pub(crate) fn bind(&mut self, ordinal: usize, version: u64) {
        if version != 0 {
            let entries = Arc::make_mut(self.0.get_or_insert_with(Arc::default));
            entries.positions.entry(version).or_insert(ordinal);
        }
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

/// A bounded prefix of the decisions since the previous delivery. No
/// allocation for an ordinary unchanged picture or a disabled observer.
#[derive(Clone, Debug, Default)]
pub struct ParameterChanges(Option<Box<Changes>>);

#[derive(Clone, Debug, Default)]
struct Changes {
    entries: Vec<ParameterCommit<ParameterOrigin>>,
    packets: usize,
    omitted: u64,
    selected_after: Option<u64>,
}

impl ParameterChanges {
    pub fn entries(&self) -> &[ParameterCommit<ParameterOrigin>] {
        self.0.as_ref().map_or(&[], |c| &c.entries)
    }

    pub fn omitted(&self) -> bool {
        self.0.as_ref().is_some_and(|c| c.omitted != 0)
    }

    /// Number of decisions applied when the reader last adopted a usable
    /// decoder record in this batch. A preceding tail can become active at
    /// zero. None means the earlier record remains active. Like `total`, this
    /// counts omitted decisions, so a clipped prefix cannot move the cut.
    pub fn selected_after(&self) -> Option<u64> {
        self.0.as_ref().and_then(|c| c.selected_after)
    }

    pub(crate) fn select(&mut self) {
        let count = self.total();
        self.0.get_or_insert_with(Box::default).selected_after = Some(count);
    }

    /// Decision count before clipping. Delivery can detect a missing batch
    /// even if that batch never produced a new decoder configuration.
    pub fn total(&self) -> u64 {
        self.0
            .as_ref()
            .map_or(0, |c| c.entries.len() as u64 + c.omitted)
    }

    pub(crate) fn push(&mut self, change: ParameterCommit<ParameterOrigin>) {
        let log = self.0.get_or_insert_with(Box::default);
        let count = change.source.packet_count();
        if log.omitted != 0
            || log.entries.len() == ParameterOrigins::MAX_NALS
            || log.packets + count > ParameterOrigins::MAX_PACKETS
        {
            log.omitted += 1;
            return;
        }
        log.packets += count;
        log.entries.push(change);
    }

    pub fn append(&mut self, other: Self) {
        if self.0.is_none() {
            *self = other;
            return;
        }
        let Some(other) = other.0 else { return };
        let offset = self.total();
        for entry in other.entries {
            self.push(entry);
        }
        let log = self.0.get_or_insert_with(Box::default);
        log.omitted += other.omitted;
        if let Some(cut) = other.selected_after {
            log.selected_after = Some(offset + cut);
        }
    }

    /// The AU did not produce a sample. Its committed state still precedes
    /// the next picture, but no position belongs to that later sample.
    pub fn defer(&mut self, input: ParameterBinding) {
        for mut other in [input.prefix, input.tail] {
            if let Some(log) = &mut other.0 {
                for entry in &mut log.entries {
                    entry.phase = ParameterPhase::Prefix;
                    entry.sample_ordinal = None;
                    entry.config_ordinal = None;
                }
            }
            self.append(other);
        }
    }

    /// Resolve publication positions at delivery, after all intervening
    /// parameter-only access units and any discarded pictures.
    pub fn bind(&mut self, record: &ParameterOrigins, sample: Option<&ParameterOrigins>) {
        if let Some(log) = &mut self.0 {
            for entry in &mut log.entries {
                if sample.is_none() {
                    entry.sample_ordinal = None;
                }
                if matches!(entry.effect, ParameterEffect::Installed(_)) {
                    entry.config_ordinal = record
                        .0
                        .as_ref()
                        .and_then(|r| r.positions.get(&entry.version))
                        .copied();
                    if let Some(sample) = sample.and_then(|s| s.0.as_ref()) {
                        entry.sample_ordinal = entry
                            .sample_ordinal
                            .or_else(|| sample.positions.get(&entry.version).copied());
                    }
                }
            }
        }
    }
}

/// Frozen at the first picture NAL, before delayed updates are applied.
/// A later AU in the same reorder drain can already have a newer binding.
#[derive(Clone, Debug, Default)]
pub struct ParameterBinding {
    pub version: u64,
    pub prefix: ParameterChanges,
    pub tail: ParameterChanges,
    /// Sources in the flattened active decoder record. Shared across AUs.
    pub config: ParameterOrigins,
    /// Original parameter NALs surviving in the delivered sample.
    pub sample: ParameterOrigins,
    /// Leading copies already represented by the decoder record.
    pub inserted_prefix: usize,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_decisions_bound_both_effect_count_and_fragment_fan_in() {
        use codec_common::video::{ParameterKey, ParameterKind};
        let key = ParameterKey::new(ParameterKind::Sps, 0);
        let change = |version, source| ParameterCommit {
            effect: ParameterEffect::Installed(key),
            phase: ParameterPhase::Tail,
            version,
            source,
            sample_ordinal: Some(3),
            config_ordinal: None,
        };
        let mut packets = PacketOrigins::single(0);
        for i in 1..super::super::MAX_ACCESS_UNIT_PACKETS {
            packets.append(&PacketOrigins::single(i as u64));
        }
        for (origin, limit) in [
            (ParameterOrigin::Negotiated, ParameterOrigins::MAX_NALS),
            (
                ParameterOrigin::from_packets(0, 0, &packets),
                ParameterOrigins::MAX_PACKETS / packets.units().len(),
            ),
        ] {
            let mut queued = ParameterChanges::default();
            for version in 1..=limit as u64 + 1 {
                let mut au = ParameterBinding::default();
                au.tail.push(change(version, origin.clone()));
                queued.defer(au);
            }
            queued.push(change(10000, ParameterOrigin::Negotiated));
            assert!(queued.omitted());
            assert_eq!(queued.entries().len(), limit);
            assert_eq!(queued.total(), limit as u64 + 2);
            let mut following = ParameterBinding::default();
            following.prefix.select();
            following
                .tail
                .push(change(10001, ParameterOrigin::Negotiated));
            queued.defer(following);
            assert_eq!(queued.selected_after(), Some(limit as u64 + 2));
            assert_eq!(queued.total(), limit as u64 + 3);
            for (index, c) in queued.entries().iter().enumerate() {
                assert_eq!(c.version, index as u64 + 1);
                assert_eq!(c.phase, ParameterPhase::Prefix);
                assert_eq!(c.sample_ordinal, None);
            }
        }
    }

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
