//! RFC 9328 §§4.1, 4.4 and 6. The transport has already ordered packets
//! and repaired or abandoned gaps. Only complete NALs enter this window.

use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Bound::{Excluded, Unbounded},
};

use codec_vvc::VvcNalUnit;

use super::{
    MAX_NALUS, VvcDonMode, VvcInterleaving,
    transport::{Fragments, Picture},
};
use crate::{
    codec::don::don_diff,
    errors::{ReassemblyError, RtpError, RtpResult},
    header::RtpHeader,
    packet::{RtpTrivialPacket, sequencer::ReassemblyBudget},
    payload_types::RTP_ENCODING_H266,
};

struct Nal {
    unit: VvcNalUnit,
    picture_end: bool,
}

/// The marker closes a transmission group, not necessarily the last
/// NAL in decoding order. Multiple groups can be open at the same time.
struct Group {
    first: RtpHeader,
    last_sequence: u16,
    sources: Option<Vec<u16>>,
    packets: usize,
    wire_bytes: usize,
    marked: bool,
    count: usize,
    ordered: Vec<Nal>,
    released: Option<(i64, i64)>,
}

impl Group {
    fn new(first: RtpHeader, capture: bool) -> Self {
        Self {
            last_sequence: first.sequence_number,
            first,
            sources: capture.then(Vec::new),
            packets: 0,
            wire_bytes: 0,
            marked: false,
            count: 0,
            ordered: Vec::new(),
            released: None,
        }
    }
}

pub(super) struct DecodedGroup {
    pub first: RtpHeader,
    pub sources: Option<Vec<u16>>,
    pub units: RtpResult<Vec<VvcNalUnit>>,
}

#[derive(Default)]
struct Window {
    previous: Option<i64>,
    // Stable ties by AU and then by transmission order within the AU.
    early: BTreeMap<(i64, u64, usize), Nal>,
    early_bytes: usize,
    groups: BTreeMap<u64, Group>,
    open: BTreeMap<u32, u64>,
    next_group: u64,
    // Sort equal starts by end DON before falling back to transmission
    // order. E.g. an AU at DON 3 may precede an AU spanning 3..=6.
    decode_order: BTreeSet<(i64, i64, u64)>,
    // Independent local limits also cover incomplete FUs, released NALs
    // awaiting a marker, and packet headers retained for source attribution.
    packets: usize,
    wire_bytes: usize,
    nalus: usize,
    eof: bool,
}

impl Window {
    fn admit(&mut self, packet: &RtpTrivialPacket, capture: bool) -> RtpResult<u64> {
        if self.eof {
            return Err(RtpError::VvcConfiguration(
                "RTP packet during end-of-stream drain",
            ));
        }
        let bytes = packet.encoded_len();
        if self.packets >= ReassemblyBudget::MAX_PACKETS
            || self.wire_bytes.saturating_add(bytes) > ReassemblyBudget::MAX_BYTES
        {
            return Err(RtpError::ReorderCapacity);
        }
        let h = &packet.header;
        let id = match self.open.get(&h.timestamp) {
            Some(&id) => id,
            None => {
                let id = self.next_group;
                self.next_group = id.checked_add(1).ok_or(RtpError::ReorderCapacity)?;
                self.open.insert(h.timestamp, id);
                self.groups.insert(id, Group::new(h.clone(), capture));
                id
            }
        };
        let group = self.groups.get_mut(&id).expect("open transmission group");
        if group.first.payload_type() != h.payload_type() {
            return Err(RtpError::UnexpectedPayloadType {
                expected: group.first.payload_type(),
                received: h.payload_type(),
            });
        }
        group.last_sequence = h.sequence_number;
        if let Some(sources) = &mut group.sources {
            sources.push(h.sequence_number);
        }
        group.packets += 1;
        group.wire_bytes += bytes;
        self.packets += 1;
        self.wire_bytes += bytes;
        if h.marker {
            self.open.remove(&h.timestamp);
            group.marked = true;
        }
        Ok(id)
    }

    fn insert(&mut self, limits: VvcInterleaving, id: u64, don: u16, nal: Nal) -> RtpResult<()> {
        let absolute = match self.previous {
            None => i64::from(don),
            Some(last) => last
                .checked_add(don_diff(last as u16, don))
                .ok_or(RtpError::ReorderCapacity)?,
        };
        let distance = i64::from(limits.max_don_diff());
        // Only backward displacement is constrained. Forward skips and
        // equal DONs are allowed. Compare with the greatest earlier DON,
        // not just the immediately preceding one.
        if let Some((&(greatest, ..), _)) = self.early.last_key_value()
            && greatest - absolute > distance
        {
            return Err(RtpError::payload_field(
                "vvc.don_diff",
                (greatest - absolute) as usize,
                0,
                distance as usize,
            ));
        }
        // Section 6 stores and removes NALs individually, even inside an
        // AP. Count the restored two-byte NAL header but no RTP overhead.
        let bytes = self.early_bytes.saturating_add(nal.unit.encoded_len());
        if bytes > limits.depack_buf_bytes() || self.nalus >= MAX_NALUS {
            return Err(RtpError::ReorderCapacity);
        }
        let group = self
            .groups
            .get_mut(&id)
            .expect("admitted transmission group");
        self.early.insert((absolute, id, group.count), nal);
        group.count += 1;
        self.nalus += 1;
        self.early_bytes = bytes;
        self.previous = Some(absolute);
        self.release(distance);
        Ok(())
    }

    fn release(&mut self, distance: i64) {
        let Some((&(greatest, ..), _)) = self.early.last_key_value() else {
            return;
        };
        while let Some(entry) = self.early.first_entry() {
            let &(absolute, id, _) = entry.key();
            if greatest - absolute < distance {
                break;
            }
            let nal = entry.remove();
            self.early_bytes -= nal.unit.encoded_len();
            let group = self
                .groups
                .get_mut(&id)
                .expect("buffered transmission group");
            let first = if let Some((first, last)) = group.released {
                self.decode_order.remove(&(first, last, id));
                first
            } else {
                absolute
            };
            group.released = Some((first, absolute));
            self.decode_order.insert((first, absolute, id));
            group.ordered.push(nal);
        }
    }

    fn ready(&self, limits: VvcInterleaving) -> bool {
        if self.eof {
            return !self.groups.is_empty();
        }
        let Some(&(first, _, id)) = self.decode_order.first() else {
            return false;
        };
        let group = &self.groups[&id];
        if group.ordered.len() != group.count {
            return false;
        }
        if group.marked {
            return true;
        }
        // A marker may be on a later transmitted packet. Only give up
        // when even the lowest legal future DON would overlap the next
        // AU. Equality at the boundary still permits a final suffix.
        let after_ties = (Excluded((first, i64::MAX, u64::MAX)), Unbounded);
        let Some(&(next, _, _)) = self.decode_order.range(after_ties).next() else {
            return false;
        };
        self.early
            .last_key_value()
            .is_some_and(|(&(high, ..), _)| high - next > i64::from(limits.max_don_diff()))
    }

    fn pop_ready(&mut self, fragment: Option<u32>) -> Option<DecodedGroup> {
        // A final unfinished FU can be an AU's only packet. It has no
        // complete NAL and is rejected after all ordered units at EOF.
        let id = self
            .decode_order
            .pop_first()
            .map(|(_, _, id)| id)
            .or_else(|| self.groups.first_key_value().map(|(&id, _)| id))?;
        let group = self.groups.remove(&id).expect("indexed group");
        self.wire_bytes -= group.wire_bytes;
        self.packets -= group.packets;
        self.nalus -= group.count;
        let units = if !group.marked {
            self.open.remove(&group.first.timestamp);
            let sequence = group.last_sequence;
            let codec = RTP_ENCODING_H266;
            let error = if fragment == Some(group.first.timestamp) {
                ReassemblyError::UnfinishedFragment { codec, sequence }
            } else {
                ReassemblyError::MissingMarker { codec, sequence }
            };
            Err(error.into())
        } else if let Some((_, last)) = group.released
            && let Some(&(first, _, _)) = self.decode_order.first()
            && last > first
        {
            Err(RtpError::VvcConfiguration(
                "overlapping access units in decoding order",
            ))
        } else {
            // Check P and VCL membership in decoding order, independently of M.
            let mut picture = Picture::default();
            group
                .ordered
                .into_iter()
                .map(|nal| {
                    let header = nal.unit.header();
                    if header.nal_unit_type.is_vcl() {
                        picture.accept(header, nal.picture_end)?;
                    }
                    Ok(nal.unit)
                })
                .collect()
        };
        Some(DecodedGroup {
            first: group.first,
            sources: group.sources,
            units,
        })
    }
}

pub(super) enum Reception {
    Accepted,
    /// Report the original loss without breaking a newer, recovered sequence.
    DiscardedSuffix(ReassemblyError),
}

pub(super) struct Interleaved {
    limits: VvcInterleaving,
    fragments: Fragments,
    window: Box<Window>,
    // A gap can cut several open AUs. A later suffix, even an IDR, is
    // not a fresh AU until we see M for that timestamp. Retain no payload.
    rejected: BTreeMap<u32, (usize, ReassemblyError)>,
    dropped: Option<(RtpHeader, ReassemblyError)>,
    ordinal: usize,
    capture: bool,
}

impl Interleaved {
    pub(super) fn new(limits: VvcInterleaving) -> Self {
        Self {
            limits,
            fragments: Fragments::default(),
            window: Box::default(),
            rejected: BTreeMap::new(),
            dropped: None,
            ordinal: 0,
            capture: false,
        }
    }

    pub(super) fn enable_lineage(&mut self) {
        self.capture = true;
    }

    pub(super) fn reset(&mut self) {
        self.fragments = Fragments::default();
        *self.window = Window::default();
        self.rejected.clear();
        self.dropped = None;
    }

    pub(super) fn packet_gap(&mut self, reason: ReassemblyError) {
        // A self-contained refresh can follow the gap immediately. Still
        // report the first buffered AU we lost, with its original header.
        if let Some((_, group)) = self.window.groups.first_key_value() {
            self.dropped
                .get_or_insert_with(|| (group.first.clone(), reason));
        }
        self.interrupt(reason);
    }

    fn interrupt(&mut self, reason: ReassemblyError) {
        // A missing prefix may have supplied a new parameter set for any
        // buffered AU, including one already marked in transmission order.
        for ts in self.window.open.keys() {
            self.rejected.insert(*ts, (self.ordinal, reason));
        }
        self.fragments = Fragments::default();
        *self.window = Window::default();
    }

    pub(super) fn receive(&mut self, packet: &RtpTrivialPacket) -> RtpResult<Reception> {
        self.ordinal = self.ordinal.wrapping_add(1);
        // A marker itself can be lost. Age out orphaned timestamps in
        // batches so the discard history is bounded even across many gaps.
        if self.ordinal.is_multiple_of(ReassemblyBudget::MAX_PACKETS) {
            self.rejected.retain(|_, (at, _)| {
                self.ordinal.wrapping_sub(*at) <= ReassemblyBudget::MAX_PACKETS
            });
        }
        let h = &packet.header;
        if let Some(&(_, reason)) = self.rejected.get(&h.timestamp) {
            if h.marker {
                self.rejected.remove(&h.timestamp);
            }
            if self.fragments.pending_timestamp().is_some() {
                self.interrupt(reason);
                return Err(reason.into());
            }
            return Ok(Reception::DiscardedSuffix(reason));
        }
        self.accept(packet).inspect_err(|_| {
            let reason = ReassemblyError::RejectedPrefix {
                sequence: h.sequence_number,
            };
            self.interrupt(reason);
            if h.marker {
                self.rejected.remove(&h.timestamp);
            } else {
                self.rejected.insert(h.timestamp, (self.ordinal, reason));
            }
        })?;
        Ok(Reception::Accepted)
    }

    fn accept(&mut self, packet: &RtpTrivialPacket) -> RtpResult<()> {
        let id = self.window.admit(packet, self.capture)?;
        let available = self.limits.depack_buf_bytes() - self.window.early_bytes;
        self.fragments.receive(
            packet,
            VvcDonMode::Donl,
            available,
            |unit, don, picture_end| {
                let don = don.ok_or(RtpError::MissingDecodeOrderNumber)?;
                self.window
                    .insert(self.limits, id, don, Nal { unit, picture_end })
            },
        )
    }

    pub(super) fn visit_pending(&self, visit: &mut dyn FnMut(u32)) {
        for group in self.window.groups.values() {
            visit(group.first.timestamp);
        }
    }

    pub(super) fn ready(&self) -> bool {
        self.dropped.is_some() || self.window.ready(self.limits)
    }

    pub(super) fn pop(&mut self) -> Option<DecodedGroup> {
        if let Some((first, reason)) = self.dropped.take() {
            return Some(DecodedGroup {
                first,
                sources: None,
                units: Err(reason.into()),
            });
        }
        if !self.window.ready(self.limits) {
            return None;
        }
        let group = self.window.pop_ready(self.fragments.pending_timestamp())?;
        if !self.window.eof
            && let Err(RtpError::IncompleteAccessUnit(reason)) = &group.units
        {
            let ts = group.first.timestamp;
            self.rejected.insert(ts, (self.ordinal, *reason));
            if self.fragments.pending_timestamp() == Some(ts) {
                self.fragments = Fragments::default();
            }
        }
        Some(group)
    }

    pub(super) fn finish(&mut self) {
        let w = &mut self.window;
        if !w.eof {
            w.release(0);
            w.eof = true;
        }
    }
}
