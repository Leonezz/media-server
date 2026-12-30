use std::{num::NonZeroUsize, ops::Range};

use bytes::BytesMut;
use codec_vvc::{VvcLayerId, VvcNalUnit, VvcNaluHeader, VvcTemporalIdPlus1};
use wire_codec::{WireDecodeWith, WireEncode};

use super::{
    VvcDonMode, VvcFragment, VvcRtpPacket, VvcRtpPayload, VvcSendMode, check_count, check_header,
    interleaving::WindowUsage,
    packet::{DONL_BYTES, FU_OVERHEAD, MIN_AP_UNITS, SIZE_BYTES},
};
use crate::{
    errors::{ReassemblyError, RtpError, RtpResult},
    header::RtpHeader,
    packet::{RtpTrivialPacket, sequencer::ReassemblyBudget},
    payload_types::RTP_ENCODING_H266,
};

// With unique DONs and max-don-diff=1, one subsequent complete NAL
// releases a marked AU. An unmarked AU can still acquire a suffix until
// high - next > 1 in Window::ready. Three later complete NALs suffice
// even when they span several short or partially handed-off AUs.
const UNMARKED_LOOKAHEAD: usize = 3;

#[derive(Debug, Clone, Copy, Default)]
struct SendWindow([WindowUsage; UNMARKED_LOOKAHEAD]);

impl SendWindow {
    fn held_after(&self, completed: usize) -> WindowUsage {
        self.0
            .iter()
            .skip(completed)
            .copied()
            .fold(WindowUsage::default(), WindowUsage::plus)
    }

    fn record(&mut self, usage: WindowUsage, marked: bool) {
        let advance = usage.nalus.min(UNMARKED_LOOKAHEAD);
        self.0.copy_within(advance.., 0);
        self.0[UNMARKED_LOOKAHEAD - advance..].fill(WindowUsage::default());
        // A ready marked group cannot pass an older unmarked one.
        let slot = if marked {
            self.0
                .iter()
                .rposition(|entry| entry.packets != 0)
                .unwrap_or(0)
        } else {
            UNMARKED_LOOKAHEAD - 1
        };
        self.0[slot] = self.0[slot].plus(usage);
    }
}

#[derive(Debug, Clone, Copy)]
struct SendCursor {
    source: (u32, u8),
    next_don: u16,
    retained_bytes: usize,
    window: SendWindow,
    // A partial transport handoff can leave any NAL from the AU buffered.
    cancel_bytes: usize,
}

// Both fields have already passed the local 8 MiB and 16384-NAL
// limits. Do not keep a second copy of the built RTP payloads.
struct PacketPrefix {
    wire_bytes: u32,
    nalus: u16,
}

pub(super) struct BuiltAu {
    cursor: SendCursor,
    prefixes: Vec<PacketPrefix>,
}

/// A mode-checked packetizer for AUs supplied in decoding order. Keep one
/// instance per source to maintain the DON and de-packetization budget.
#[derive(Debug, Default, Clone)]
pub struct VvcPacketizer {
    mode: VvcSendMode,
    initial_don: u16,
    cursor: Option<SendCursor>,
}

impl VvcPacketizer {
    /// The payload grammar alone cannot select an interleaving policy.
    /// Use [`Self::new`] to supply a checked mode and an initial DON.
    pub fn try_new(mode: VvcDonMode) -> RtpResult<Self> {
        mode.require_in_order()?;
        Ok(Self::default())
    }

    pub fn new(mode: VvcSendMode, initial_don: u16) -> Self {
        Self {
            mode,
            initial_don,
            cursor: None,
        }
    }

    pub(super) fn mode(&self) -> VvcSendMode {
        self.mode
    }

    pub(super) fn discard_built(&mut self, aus: Vec<BuiltAu>, handed_off: NonZeroUsize) {
        let mut last = handed_off.get() - 1;
        for au in aus {
            if last >= au.prefixes.len() {
                last -= au.prefixes.len();
                continue;
            }
            let prefix = &au.prefixes[last];
            let handed_off = last + 1;
            let mut cursor = au.cursor;
            let marked = handed_off == au.prefixes.len();
            cursor.window.record(
                WindowUsage {
                    packets: handed_off,
                    wire_bytes: prefix.wire_bytes as usize,
                    nalus: usize::from(prefix.nalus),
                },
                marked,
            );
            if !marked {
                cursor.retained_bytes = cursor.cancel_bytes;
            }
            self.cursor = Some(cursor);
            return;
        }
    }

    fn plan(
        &self,
        header: &RtpHeader,
        units: &[VvcNalUnit],
        first_vcl: Option<usize>,
    ) -> RtpResult<([Range<usize>; 4], Option<SendCursor>)> {
        let count = units.len();
        let ordered = [0..count, 0..0, 0..0, 0..0];
        let Some(limit) = self.mode.depack_buf_bytes() else {
            return Ok((ordered, None));
        };
        let source = (header.ssrc, header.payload_type());
        let previous = self.cursor.filter(|cursor| cursor.source == source);
        // Each range is consecutive in decoding order. APs must never cross
        // a range boundary because subsequent DONs are implicit (§4.3.2).
        let slice = first_vcl.filter(|&i| i > 0);
        let runs = match slice {
            Some(i) => [0..i - 1, i..i + 1, i - 1..i, i + 1..count],
            None if previous.is_some() => ordered,
            None => {
                return Err(RtpError::VvcConfiguration(
                    "slice-first transmission requires a prefix before the first slice",
                ));
            }
        };
        let mut cursor = previous.unwrap_or(SendCursor {
            source,
            next_don: self.initial_don,
            retained_bytes: 0,
            window: SendWindow::default(),
            cancel_bytes: 0,
        });
        cursor.cancel_bytes = cursor.retained_bytes;
        // With max-don-diff=1 and unique DONs, §6 retains just the NAL with
        // the greatest DON. Count each AP member and each reassembled FU
        // once, including its NAL header. The last NAL survives across AUs.
        for i in runs.clone().into_iter().flatten() {
            let size = units[i].encoded_len();
            let required = cursor.retained_bytes.saturating_add(size);
            if required > limit {
                return Err(RtpError::VvcDepackBufferTooSmall {
                    required,
                    declared: limit,
                });
            }
            if Some(i + 1) != slice {
                cursor.retained_bytes = size;
            }
            cursor.cancel_bytes = cursor.cancel_bytes.max(size);
        }
        Ok((runs, Some(cursor)))
    }

    /// The caller supplies the first sequence number and a 90 kHz timestamp.
    /// MTU includes this RTP header (CSRCs and extensions included), excludes
    /// any outer transport or protection overhead. No padding is generated.
    /// The caller retains ownership of its sequence cursor until success.
    pub fn packetize(
        &mut self,
        header: &RtpHeader,
        mtu: usize,
        units: &[VvcNalUnit],
    ) -> RtpResult<Vec<RtpTrivialPacket>> {
        if self.mode.ols_id().is_some() || self.mode.sublayer_id().is_some() {
            // A raw NAL list has no trusted SDP VPS or persistent OPI
            // history. Selected streams use RtpVvcPacketizer::with_binding.
            return Err(RtpError::VvcConfiguration(
                "operating limits require a track binding",
            ));
        }
        self.packetize_with_handoff(header, mtu, units, None)
    }

    pub(super) fn packetize_with_handoff(
        &mut self,
        header: &RtpHeader,
        mtu: usize,
        units: &[VvcNalUnit],
        handoff: Option<&mut Vec<BuiltAu>>,
    ) -> RtpResult<Vec<RtpTrivialPacket>> {
        if units.is_empty() {
            return Err(RtpError::EmptyPayload);
        }
        check_count(units.len())?;
        let capacity = mtu
            .min(u16::MAX as usize)
            .saturating_sub(header.encoded_len());
        // P marks the final VCL fragment, even when a suffix SEI follows.
        let mut first_vcl = None;
        let mut last_vcl = None;
        let mut picture = Picture::default();
        for (index, unit) in units.iter().enumerate() {
            let nal = unit.header();
            check_header(nal)?;
            if nal.nal_unit_type.is_vcl() {
                picture.accept(nal, false)?;
                first_vcl.get_or_insert(index);
                last_vcl = Some(index);
            }
        }

        let (runs, mut cursor) = self.plan(header, units, first_vcl)?;
        let first_don = cursor.map(|cursor| cursor.next_don);
        let overhead = if first_don.is_some() { DONL_BYTES } else { 0 };
        let mut packets = Vec::new();
        let mut budget = ReassemblyBudget::default();
        let mut usage = WindowUsage::default();
        let mut prefixes = Vec::new();
        let mut emit = |donl, payload| -> RtpResult<()> {
            let completed = match &payload {
                VvcRtpPayload::Aggregation(units) => units.len(),
                VvcRtpPayload::Single(_) => 1,
                VvcRtpPayload::Fragment(fu) => usize::from(fu.end),
            };
            let payload = VvcRtpPacket { donl, payload }.encode_to_bytes()?;
            let mut h = header.clone();
            h.sequence_number = h.sequence_number.wrapping_add(packets.len() as u16);
            h.marker = false;
            let packet = RtpTrivialPacket::new(h, payload).with_padding(0);
            budget.admit(&packet)?;
            if let Some(cursor) = &cursor {
                // An AP (all members) or the last packet of an FU train
                // must itself be admitted before it releases any group.
                let held = cursor.window.held_after(usage.nalus);
                usage = usage.plus(WindowUsage {
                    packets: 1,
                    wire_bytes: packet.encoded_len(),
                    nalus: completed,
                });
                held.plus(usage).check()?;
                if handoff.is_some() {
                    prefixes.push(PacketPrefix {
                        wire_bytes: usage.wire_bytes as u32,
                        nalus: usage.nalus as u16,
                    });
                }
            }
            packets.push(packet);
            Ok(())
        };
        for run in runs {
            let mut index = run.start;
            while index < run.end {
                let unit = &units[index];
                let donl = VvcRtpPacket::don_at(first_don, index);
                if unit.encoded_len().saturating_add(overhead) > capacity {
                    if capacity <= FU_OVERHEAD + overhead {
                        return Err(RtpError::MTUTooSmall(mtu));
                    }
                    let nal = unit.header();
                    let last = last_vcl == Some(index);
                    let data = unit.payload();
                    let mut offset = 0;
                    while offset < data.len() {
                        let start = offset == 0;
                        let room = capacity - FU_OVERHEAD - if start { overhead } else { 0 };
                        let next = (offset + room).min(data.len());
                        let end = next == data.len();
                        emit(
                            if start { donl } else { None },
                            VvcRtpPayload::Fragment(VvcFragment {
                                start,
                                end,
                                picture_end: end && last,
                                fu_type: nal.nal_unit_type,
                                layer_id: nal.nuh_layer_id,
                                tid: nal.nuh_temporal_id_plus1,
                                data: data.slice(offset..next),
                            }),
                        )?;
                        offset = next;
                    }
                    index += 1;
                    continue;
                }

                let mut len = VvcNaluHeader::LEN + overhead;
                let mut next = index;
                while let Some(candidate) = units[..run.end].get(next) {
                    len += SIZE_BYTES + candidate.encoded_len();
                    if len > capacity {
                        break;
                    }
                    next += 1;
                }
                if next - index >= MIN_AP_UNITS {
                    emit(
                        donl,
                        VvcRtpPayload::Aggregation(units[index..next].to_vec()),
                    )?;
                    index = next;
                } else {
                    emit(donl, VvcRtpPayload::Single(unit.clone()))?;
                    index += 1;
                }
            }
        }
        if let Some(last) = packets.last_mut() {
            last.header.marker = true;
        }
        if let Some(cursor) = &mut cursor {
            // Always leave space for a following full-size single-NAL
            // packet. A larger first AP or FU train is checked above.
            let mut window = cursor.window;
            window.record(usage, true);
            window
                .held_after(0)
                .plus(WindowUsage {
                    packets: 1,
                    wire_bytes: mtu.min(u16::MAX as usize),
                    nalus: 1,
                })
                .check()?;
            cursor.next_don = cursor.next_don.wrapping_add(units.len() as u16);
            if let Some(handoff) = handoff {
                handoff.push(BuiltAu {
                    cursor: *cursor,
                    prefixes,
                });
            }
            cursor.window = window;
        }
        self.cursor = cursor;
        Ok(packets)
    }
}

#[derive(Default)]
pub(super) struct Picture {
    layer: Option<VvcLayerId>,
    tid: Option<VvcTemporalIdPlus1>,
    ended: bool,
}

impl Picture {
    pub(super) fn accept(&mut self, header: VvcNaluHeader, picture_end: bool) -> RtpResult<()> {
        super::check_vcl_tid(&mut self.tid, header)?;
        if *self.layer.get_or_insert(header.nuh_layer_id) != header.nuh_layer_id {
            return Err(RtpError::VvcConfiguration("multiple VCL layers"));
        }
        if self.ended {
            return Err(RtpError::payload_field(
                "vvc.after_picture_end",
                1usize,
                0,
                0,
            ));
        }
        self.ended = picture_end;
        Ok(())
    }
}

/// Consumes non-interleaved primary packets in transmission order. Use
/// [`super::RtpVvcSequencer::new`] for negotiated decoding-order recovery.
#[derive(Default)]
pub struct VvcDepacketizer {
    budget: ReassemblyBudget,
    current: Option<AccessUnit>,
    fragments: Fragments,
}

struct AccessUnit {
    first: RtpHeader,
    units: Vec<VvcNalUnit>,
    picture: Picture,
}

impl AccessUnit {
    fn push(&mut self, unit: VvcNalUnit, picture_end: bool) -> RtpResult<()> {
        check_count(self.units.len() + 1)?;
        let nal = unit.header();
        if nal.nal_unit_type.is_vcl() {
            self.picture.accept(nal, picture_end)?;
        }
        self.units.push(unit);
        Ok(())
    }
}

struct PartialNal {
    header: VvcNaluHeader,
    first_sequence: u16,
    timestamp: u32,
    donl: Option<u16>,
    data: BytesMut,
}

/// FUs are contiguous in transmission order even when complete NALs
/// are interleaved. Only the first FU can supply the DON (§4.3.3).
#[derive(Default)]
pub(super) struct Fragments(Option<PartialNal>);

impl Fragments {
    pub(super) fn pending_timestamp(&self) -> Option<u32> {
        self.0.as_ref().map(|nal| nal.timestamp)
    }

    pub(super) fn pending_order(&self) -> Option<(u32, u16)> {
        let nal = self.0.as_ref()?;
        Some((nal.timestamp, nal.donl?))
    }

    pub(super) fn pending_sequence(&self) -> Option<u16> {
        self.0.as_ref().map(|nal| nal.first_sequence)
    }

    pub(super) fn receive(
        &mut self,
        packet: &RtpTrivialPacket,
        mode: VvcDonMode,
        available: usize,
        mut emit: impl FnMut(VvcNalUnit, Option<u16>, bool) -> RtpResult<()>,
    ) -> RtpResult<()> {
        let VvcRtpPacket { donl, payload } =
            VvcRtpPacket::decode_with_exact(packet.payload.clone(), mode)?;
        let h = &packet.header;
        let sequence = h.sequence_number;
        let mismatch = ReassemblyError::FragmentMismatch {
            codec: RTP_ENCODING_H266,
            sequence,
        };
        match payload {
            VvcRtpPayload::Fragment(fu) => {
                let header = fu.header();
                if h.marker && !fu.end {
                    return Err(ReassemblyError::UnfinishedFragment {
                        codec: RTP_ENCODING_H266,
                        sequence,
                    }
                    .into());
                }
                // No other NAL may interrupt a fragmented one. The final
                // NAL already needs this much space, including its header.
                let held = self.0.as_ref().map_or(0, |nal| nal.data.len());
                if VvcNaluHeader::LEN + held + fu.data.len() > available {
                    return Err(RtpError::ReorderCapacity);
                }
                if fu.start {
                    if self.0.is_some() {
                        return Err(mismatch.into());
                    }
                    self.0 = Some(PartialNal {
                        header,
                        first_sequence: h.sequence_number,
                        timestamp: h.timestamp,
                        donl,
                        data: BytesMut::from(fu.data.as_ref()),
                    });
                } else {
                    let partial = self.0.as_mut().ok_or(mismatch)?;
                    if header != partial.header || h.timestamp != partial.timestamp {
                        return Err(mismatch.into());
                    }
                    partial.data.extend_from_slice(&fu.data);
                    if fu.end {
                        let complete = self.0.take().ok_or(mismatch)?;
                        emit(
                            VvcNalUnit::try_new(header, complete.data.freeze())?,
                            complete.donl,
                            fu.picture_end,
                        )?;
                    }
                }
            }
            _ if self.0.is_some() => return Err(mismatch.into()),
            VvcRtpPayload::Single(unit) => emit(unit, donl, false)?,
            VvcRtpPayload::Aggregation(units) => {
                for (index, unit) in units.into_iter().enumerate() {
                    emit(unit, VvcRtpPacket::don_at(donl, index), false)?;
                }
            }
        }
        Ok(())
    }
}

impl VvcDepacketizer {
    pub(super) fn pending_timestamp(&self) -> Option<u32> {
        self.current.as_ref().map(|au| au.first.timestamp)
    }

    /// An AU is identified by its first packet. Name the last received
    /// packet in the diagnostic, as for an incomplete DON group.
    pub(super) fn interrupted(
        &self,
        next: Option<&RtpHeader>,
        sequence: u16,
    ) -> Option<(RtpHeader, ReassemblyError)> {
        let first = &self.current.as_ref()?.first;
        if next.is_some_and(|h| (h.ssrc, h.timestamp) == (first.ssrc, first.timestamp)) {
            return None;
        }
        let codec = RTP_ENCODING_H266;
        let reason = if self.fragments.pending_sequence().is_some() {
            ReassemblyError::UnfinishedFragment { codec, sequence }
        } else {
            ReassemblyError::MissingMarker { codec, sequence }
        };
        Some((first.clone(), reason))
    }

    pub fn try_new(mode: VvcDonMode) -> RtpResult<Self> {
        mode.require_in_order()?;
        Ok(Self::default())
    }

    /// An invalid packet rejects the whole AU, including its suffix. A new
    /// SSRC or timestamp drops any incomplete AU before reading the next one.
    pub fn push(&mut self, packet: &RtpTrivialPacket) -> RtpResult<Option<Vec<VvcNalUnit>>> {
        self.push_with_header(packet)
            .map(|au| au.map(|(_, units)| units))
    }

    pub(super) fn account_non_media(&mut self, ssrc: u32, sequence: u16) {
        self.budget.account_non_media(ssrc, sequence);
    }

    pub(super) fn push_with_header(
        &mut self,
        packet: &RtpTrivialPacket,
    ) -> RtpResult<Option<(RtpHeader, Vec<VvcNalUnit>)>> {
        self.receive(packet).inspect_err(|_| {
            self.budget.reject(packet.header.sequence_number);
            self.current = None;
            self.fragments = Fragments::default();
        })
    }

    fn receive(
        &mut self,
        packet: &RtpTrivialPacket,
    ) -> RtpResult<Option<(RtpHeader, Vec<VvcNalUnit>)>> {
        self.budget.admit(packet)?;
        let h = &packet.header;
        if self
            .current
            .as_ref()
            .is_some_and(|au| (au.first.ssrc, au.first.timestamp) != (h.ssrc, h.timestamp))
        {
            self.current = None;
            self.fragments = Fragments::default();
        }
        let continuing = self.current.is_some();
        let au = self.current.get_or_insert_with(|| AccessUnit {
            first: h.clone(),
            units: Vec::new(),
            picture: Picture::default(),
        });
        if au.first.payload_type() != h.payload_type() {
            return Err(RtpError::UnexpectedPayloadType {
                expected: au.first.payload_type(),
                received: h.payload_type(),
            });
        }
        self.fragments.receive(
            packet,
            VvcDonMode::InOrder,
            ReassemblyBudget::MAX_BYTES,
            |unit, _, picture_end| au.push(unit, picture_end),
        )?;
        // The first header already owns the initial contribution. Join
        // subsequent inputs only once their payload has been accepted.
        if continuing {
            au.first.origins.append(&h.origins);
        }
        if !h.marker {
            return Ok(None);
        }
        Ok(self.current.take().map(|au| (au.first, au.units)))
    }
}
