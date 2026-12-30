//! RFC 9328 §§4.1, 4.4 and 6. The transport has already ordered packets
//! and repaired or abandoned gaps. Only complete NALs enter this window.

use std::{
    collections::{BTreeMap, BTreeSet},
    ops::Bound::{Excluded, Unbounded},
};

use codec_vvc::{VvcApsType, VvcNalUnit, VvcNaluType, VvcSyntax};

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
    first_sequence: u16,
    last_sequence: u16,
}

/// Physical packets of a suffix APS. A single NAL or AP occupies one
/// sequence number. A fragment train is contiguous even across the wrap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RtpVvcApsSource {
    slot: (VvcApsType, u8),
    pub timestamp: u32,
    pub first_sequence: u16,
    pub last_sequence: u16,
}

impl RtpVvcApsSource {
    pub fn same_slot(&self, other: &Self) -> bool {
        self.slot == other.slot
    }

    pub fn sequences(&self) -> impl Iterator<Item = u16> + '_ {
        (0..=self.last_sequence.wrapping_sub(self.first_sequence))
            .map(|offset| self.first_sequence.wrapping_add(offset))
    }

    pub(super) fn selected_by(&self, unit: &VvcNalUnit) -> bool {
        Self::slot(unit) == Some(self.slot)
    }

    fn slot(unit: &VvcNalUnit) -> Option<(VvcApsType, u8)> {
        if unit.header().nal_unit_type == VvcNaluType::SuffixApsNut
            && let VvcSyntax::Aps(aps) = unit.syntax()
        {
            return Some((aps.aps_params_type, unit.parameter_set_id()?));
        }
        None
    }
}

/// Local retention includes RTP headers, incomplete FUs and AUs waiting
/// for a marker. It is independent of the negotiated §6 NAL byte count.
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct WindowUsage {
    pub packets: usize,
    pub wire_bytes: usize,
    pub nalus: usize,
}

impl WindowUsage {
    pub(super) fn check(self) -> RtpResult<()> {
        if self.packets > ReassemblyBudget::MAX_PACKETS
            || self.wire_bytes > ReassemblyBudget::MAX_BYTES
            || self.nalus > MAX_NALUS
        {
            return Err(RtpError::ReorderCapacity);
        }
        Ok(())
    }

    pub(super) fn plus(self, other: Self) -> Self {
        Self {
            packets: self.packets.saturating_add(other.packets),
            wire_bytes: self.wire_bytes.saturating_add(other.wire_bytes),
            nalus: self.nalus.saturating_add(other.nalus),
        }
    }
}

/// The marker closes a transmission group, not necessarily the last
/// NAL in decoding order. Multiple groups can be open at the same time.
struct Group {
    first: RtpHeader,
    last_sequence: u16,
    sources: Option<Vec<u16>>,
    usage: WindowUsage,
    marked: bool,
    unfinished_don: Option<i64>,
    ordered: Vec<Nal>,
    released: Option<(i64, i64)>,
}

impl Group {
    fn new(first: RtpHeader, capture: bool) -> Self {
        Self {
            last_sequence: first.sequence_number,
            first,
            sources: capture.then(Vec::new),
            usage: WindowUsage::default(),
            marked: false,
            unfinished_don: None,
            ordered: Vec::new(),
            released: None,
        }
    }

    fn index_don(&mut self, index: &mut BTreeSet<(i64, i64, u64)>, id: u64, absolute: i64) {
        let (first, last) = match self.released {
            Some((first, last)) => {
                index.remove(&(first, last, id));
                (first.min(absolute), last.max(absolute))
            }
            None => (absolute, absolute),
        };
        self.released = Some((first, last));
        index.insert((first, last, id));
    }
}

pub(super) struct DecodedGroup {
    pub first: RtpHeader,
    pub sources: Option<Vec<u16>>,
    pub suffixes: Vec<RtpVvcApsSource>,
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
    usage: WindowUsage,
    eof: bool,
}

impl Window {
    fn admit(&mut self, packet: &RtpTrivialPacket, capture: bool) -> RtpResult<u64> {
        if self.eof {
            return Err(RtpError::VvcConfiguration(
                "RTP packet during end-of-stream drain",
            ));
        }
        let cost = WindowUsage {
            packets: 1,
            wire_bytes: packet.encoded_len(),
            nalus: 0,
        };
        let usage = self.usage.plus(cost);
        usage.check()?;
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
        if group.usage.packets != 0 {
            group.first.origins.append(&h.origins);
        }
        group.last_sequence = h.sequence_number;
        if let Some(sources) = &mut group.sources {
            sources.push(h.sequence_number);
        }
        group.usage = group.usage.plus(cost);
        self.usage = usage;
        if h.marker {
            self.open.remove(&h.timestamp);
            group.marked = true;
        }
        Ok(id)
    }

    fn absolute_don(&self, don: u16) -> Option<i64> {
        match self.previous {
            None => Some(i64::from(don)),
            Some(last) => last.checked_add(don_diff(last as u16, don)),
        }
    }

    fn insert(&mut self, limits: VvcInterleaving, id: u64, don: u16, nal: Nal) -> RtpResult<()> {
        let absolute = self.absolute_don(don).ok_or(RtpError::ReorderCapacity)?;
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
        if bytes > limits.depack_buf_bytes() || self.usage.nalus >= MAX_NALUS {
            return Err(RtpError::ReorderCapacity);
        }
        let group = self
            .groups
            .get_mut(&id)
            .expect("admitted transmission group");
        self.early.insert((absolute, id, group.usage.nalus), nal);
        group.usage.nalus += 1;
        self.usage.nalus += 1;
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
            group.index_don(&mut self.decode_order, id, absolute);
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
        if group.ordered.len() != group.usage.nalus {
            return false;
        }
        if group.marked {
            return true;
        }
        if let Some(don) = group.unfinished_don {
            return self.early.last_key_value().is_some_and(|(&(high, ..), _)| {
                high.saturating_sub(don) >= i64::from(limits.max_don_diff())
            });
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

    fn interrupt_fragment(&mut self, ts: u32, don: u16) -> ReassemblyError {
        // A start FU establishes a DON even if the rest never arrives.
        // No intervening NAL is legal (§4.3.3). Keep its absolute DON
        // as the next anchor across a wrap, without inserting a fictitious
        // complete NAL or charging it a second time.
        let id = self.open.remove(&ts).expect("admitted fragment");
        let absolute = self.absolute_don(don).unwrap_or(i64::MIN);
        self.previous = Some(absolute);
        let group = self.groups.get_mut(&id).expect("open fragment group");
        group.index_don(&mut self.decode_order, id, absolute);
        group.unfinished_don = Some(absolute);
        ReassemblyError::UnfinishedFragment {
            codec: RTP_ENCODING_H266,
            sequence: group.last_sequence,
        }
    }

    fn pop_ready(&mut self) -> Option<DecodedGroup> {
        let (_, _, id) = self.decode_order.pop_first()?;
        let group = self.groups.remove(&id).expect("indexed group");
        self.usage.wire_bytes -= group.usage.wire_bytes;
        self.usage.packets -= group.usage.packets;
        self.usage.nalus -= group.usage.nalus;
        let mut suffixes = Vec::new();
        let units = if !group.marked {
            let sequence = group.last_sequence;
            let codec = RTP_ENCODING_H266;
            let error = if group.unfinished_don.is_some() {
                ReassemblyError::UnfinishedFragment { codec, sequence }
            } else {
                self.open.remove(&group.first.timestamp);
                ReassemblyError::MissingMarker { codec, sequence }
            };
            Err(error.into())
        } else if let Some((_, last)) = group.released
            && let Some(&(first, _, next)) = self.decode_order.first()
            && !self.groups[&next].ordered.is_empty()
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
                    if group.sources.is_some()
                        && let Some(slot) = RtpVvcApsSource::slot(&nal.unit)
                    {
                        suffixes.push(RtpVvcApsSource {
                            slot,
                            timestamp: group.first.timestamp,
                            first_sequence: nal.first_sequence,
                            last_sequence: nal.last_sequence,
                        });
                    }
                    Ok(nal.unit)
                })
                .collect()
        };
        Some(DecodedGroup {
            first: group.first,
            sources: group.sources,
            suffixes,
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
        if let Some((ts, don)) = self.fragments.pending_order()
            && ts != h.timestamp
        {
            // A new timestamp can start a valid refresh after a sender
            // cancelled an FU train. Reject the unfinished AU at its DON,
            // then parse this packet as a potential independent start.
            let reason = self.window.interrupt_fragment(ts, don);
            self.rejected.insert(ts, (self.ordinal, reason));
            self.fragments = Fragments::default();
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
        let last_sequence = packet.header.sequence_number;
        let first_sequence = self.fragments.pending_sequence().unwrap_or(last_sequence);
        self.fragments.receive(
            packet,
            VvcDonMode::Donl,
            available,
            |unit, don, picture_end| {
                let don = don.ok_or(RtpError::MissingDecodeOrderNumber)?;
                self.window.insert(
                    self.limits,
                    id,
                    don,
                    Nal {
                        unit,
                        picture_end,
                        first_sequence,
                        last_sequence,
                    },
                )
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
                suffixes: Vec::new(),
                units: Err(reason.into()),
            });
        }
        if !self.window.ready(self.limits) {
            return None;
        }
        let group = self.window.pop_ready()?;
        if !self.window.eof
            && let Err(RtpError::IncompleteAccessUnit(
                reason @ ReassemblyError::MissingMarker { .. },
            )) = &group.units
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
        if !self.window.eof {
            if let Some((ts, don)) = self.fragments.pending_order() {
                self.window.interrupt_fragment(ts, don);
                self.fragments = Fragments::default();
            }
            self.window.release(0);
            self.window.eof = true;
        }
    }
}
