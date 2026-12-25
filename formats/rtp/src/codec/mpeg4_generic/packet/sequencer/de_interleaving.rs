use std::collections::{BTreeMap, btree_map::Entry};

use yams_diagnostics::FailureCount;

use crate::{
    codec::mpeg4_generic::{
        errors::{RtpMpeg4Error, RtpMpeg4Result},
        parameters::{mode::Mode, rfc3640::RtpMpeg4Fmtp},
    },
    errors::RtpError,
    packet::sequencer::ReassemblyBudget,
};

use super::RtpMpeg4GenericBufferItem;

/// RFC 3640 §§3.2.3.2–3. The transport sequencer already ordered the
/// packets. Here the key is the extended media timestamp of one complete AU.
pub(super) struct Interleaving {
    duration: i64,
    displacement: i64,
    byte_limit: usize,
    next: Option<i64>,
    expected_sequence: Option<u16>,
    packet_gap: bool,
    loss_through: Option<i64>,
    early: BTreeMap<i64, RtpMpeg4GenericBufferItem>,
    early_bytes: usize,
    gaps: FailureCount,
}

impl Interleaving {
    pub(super) fn negotiate(params: &RtpMpeg4Fmtp) -> RtpMpeg4Result<Option<Self>> {
        params.validate()?;
        let incompatible = |reason| RtpMpeg4Error::IncompatibleFmtp {
            mode: params.mode,
            reason,
        };
        let displacement = params.max_displacement.unwrap_or(0);
        if displacement == 0 {
            if params.de_interleave_buffer_size.is_some_and(|n| n > 0) {
                return Err(incompatible(
                    "de-interleaveBufferSize requires a positive maxDisplacement",
                ));
            }
            return Ok(None);
        }

        // Only these two modes have a supported, fixed-duration AAC layout.
        if !matches!(params.mode, Mode::AAChbr | Mode::AAClbr)
            || params.constant_duration.is_none()
            || params.size_length != params.default_au_size_length()
            || params.index_length != params.default_au_index_size_length()
            || params.index_delta_length != params.default_au_index_size_length()
            || params.cts_delta_length.unwrap_or(0) != 0
            || params.dts_delta_length.unwrap_or(0) != 0
            || params.stream_state_indication.unwrap_or(0) != 0
            || params.random_access_indication.unwrap_or(false)
        {
            return Err(incompatible(
                "unsupported interleaved AAC header layout or duration",
            ));
        }
        let duration = u64::from(params.au_duration()?);
        let periods = displacement / duration;
        if displacement.saturating_add(duration) > i32::MAX as u64
            || periods == 0
            || periods > ReassemblyBudget::MAX_PACKETS as u64
        {
            return Err(incompatible("unsupported AAC displacement window"));
        }
        // Without an explicit size, budget for every possible early AU at
        // the largest size representable by the negotiated 6/13-bit field.
        let max_au = (1u64 << params.size_length.expect("validated AAC size length")) - 1;
        let bytes = params.de_interleave_buffer_size.unwrap_or(periods * max_au);
        if params.de_interleave_buffer_size == Some(0) || bytes > ReassemblyBudget::MAX_BYTES as u64
        {
            return Err(incompatible(
                "invalid or unsupported de-interleaveBufferSize",
            ));
        }
        Ok(Some(Self {
            duration: duration as i64,
            displacement: displacement as i64,
            byte_limit: bytes as usize,
            next: None,
            expected_sequence: None,
            // A receiver may join after an early AU has already been sent.
            // No sequence number before the first packet is observable.
            packet_gap: true,
            loss_through: None,
            early: BTreeMap::new(),
            early_bytes: 0,
            gaps: FailureCount::default(),
        }))
    }

    /// The outer sequencer skips missing packets only after abandoning
    /// repair. Count every physical packet, including individual fragments.
    pub(super) fn observe_sequence(&mut self, sequence: u16) {
        self.packet_gap |= self.expected_sequence.is_some_and(|n| sequence != n);
        self.expected_sequence = Some(sequence.wrapping_add(1));
    }

    pub(super) fn abandon_packet(&mut self) {
        self.packet_gap = true;
    }

    pub(super) fn visit_pending_packet_timestamps(&self, visit: &mut dyn FnMut(u32)) {
        for item in self.early.values() {
            visit(item.rtp_header.timestamp);
        }
    }

    pub(super) fn enqueue(
        &mut self,
        first_timestamp: u32,
        packet: impl ExactSizeIterator<Item = RtpMpeg4GenericBufferItem>,
        ready: &mut Vec<RtpMpeg4GenericBufferItem>,
    ) -> RtpMpeg4Result<()> {
        let reference = self
            .early
            .last_key_value()
            .map(|(&t, _)| t)
            .or_else(|| self.next.map(|next| next - self.duration))
            .unwrap_or_else(|| i64::from(first_timestamp));
        let extend = |raw: u32| reference + i64::from(raw.wrapping_sub(reference as u32) as i32);
        // RFC 3640 §3.2.3.3 bounds an unobserved AU by the timestamp of
        // *every* later AU in transmission order plus maxDisplacement.
        // A later packet with an earlier timestamp tightens that bound.
        let latest_missing = extend(first_timestamp) + self.displacement;
        let loss_through = if self.packet_gap {
            Some(latest_missing)
        } else {
            self.loss_through.map(|end| end.min(latest_missing))
        };
        let mut added = Vec::with_capacity(packet.len());
        let mut bytes = self.early_bytes;
        for item in packet {
            let ts = extend(item.access_unit.rtp_timestamp);
            if self.next.is_some_and(|next| ts < next) {
                continue;
            }
            if let Entry::Vacant(entry) = self.early.entry(ts) {
                added.push(ts);
                bytes += item.access_unit.body.len();
                entry.insert(item);
            }
        }
        let Some((&latest, _)) = self.early.last_key_value() else {
            return Ok(());
        };
        // A missing predecessor of t could still arrive if it is at most
        // maxDisplacement behind the largest timestamp seen. This also
        // selects a safe first AU when a stream begins out of decoding order.
        let mut next = self.next;
        let mut count = 0;
        for (&ts, item) in &self.early {
            // If the predecessor were still coming, every remaining AU
            // would count as early (§3.2.3.3). Byte pressure can therefore
            // establish a start or resolve a gap within the loss window.
            let predecessor = ts - self.duration;
            let missing = bytes > self.byte_limit
                && (next.is_none() || loss_through.is_some_and(|end| predecessor <= end));
            if next != Some(ts) && !missing && latest - predecessor <= self.displacement {
                break;
            }
            bytes -= item.access_unit.body.len();
            count += 1;
            next = Some(ts + self.duration);
        }
        // Only early AUs count against the advertised buffer. A packet
        // closing a gap can release the whole queue without further storage.
        if bytes > self.byte_limit || self.early.len() - count > ReassemblyBudget::MAX_PACKETS {
            for ts in added {
                self.early.remove(&ts);
            }
            return Err(RtpError::ReorderCapacity.into());
        }
        self.packet_gap = false;
        self.loss_through = loss_through.filter(|end| next.is_none_or(|time| time <= *end));
        self.release(count, bytes, ready);
        Ok(())
    }

    fn release(
        &mut self,
        count: usize,
        remaining_bytes: usize,
        ready: &mut Vec<RtpMpeg4GenericBufferItem>,
    ) {
        self.early_bytes = remaining_bytes;
        for _ in 0..count {
            let (ts, item) = self.early.pop_first().expect("validated ready prefix");
            if let Some(expected) = self.next
                && ts > expected
                && let Some(count) = self.gaps.record()
            {
                tracing::warn!(
                    operation = "rtp.mpeg4_deinterleave",
                    code = "rtp.au_gap",
                    expected_timestamp = expected as u32,
                    available_timestamp = ts as u32,
                    count,
                    "Releasing an AAC access unit after a media gap"
                );
            }
            self.next = Some(ts + self.duration);
            ready.push(item);
        }
    }

    pub(super) fn finish(&mut self, ready: &mut Vec<RtpMpeg4GenericBufferItem>) {
        self.release(self.early.len(), 0, ready);
    }
}
