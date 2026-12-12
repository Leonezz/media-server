use super::RtpTrivialPacket;
use crate::errors::RtpError;
use std::{
    cmp,
    collections::{BTreeMap, VecDeque},
};

#[cfg(feature = "codecs")]
pub use media::*;
#[cfg(feature = "codecs")]
mod media {
    use crate::packet::RtpTrivialPacket;
    use crate::{
        codec::{
            av1::RtpAv1BufferItem, h264::packet::sequencer::RtpH264BufferItem,
            hevc::RtpHevcBufferItem, mpeg4_generic::packet::sequencer::RtpMpeg4GenericBufferItem,
            opus::RtpOpusBufferItem, vp8::RtpVp8BufferItem, vp9::RtpVp9BufferItem,
        },
        errors::RtpError,
    };
    #[derive(Debug)]
    pub enum RtpBufferVideoItem {
        H264(RtpH264BufferItem),
        Hevc(RtpHevcBufferItem),
        Av1(RtpAv1BufferItem),
        Vp8(RtpVp8BufferItem),
        Vp9(RtpVp9BufferItem),
    }

    #[derive(Debug)]
    pub enum RtpBufferAudioItem {
        AAC(RtpMpeg4GenericBufferItem),
        Opus(RtpOpusBufferItem),
    }

    #[derive(Debug)]
    pub enum RtpBufferItem {
        Video(RtpBufferVideoItem),
        Audio(RtpBufferAudioItem),
    }

    impl RtpBufferItem {
        pub fn get_presentation_timestamp_ms(&self) -> u32 {
            match self {
                Self::Audio(audio) => match audio {
                    RtpBufferAudioItem::AAC(aac) => aac.access_unit.presentation_timestamp_ms,
                    RtpBufferAudioItem::Opus(opus) => opus.rtp_header.timestamp,
                },
                Self::Video(video) => match video {
                    RtpBufferVideoItem::H264(h264) => h264
                        .rtp_header
                        .timestamp
                        .wrapping_add(h264.timestamp_offset.unwrap_or(0)),
                    RtpBufferVideoItem::Hevc(hevc) => hevc.rtp_header.timestamp,
                    RtpBufferVideoItem::Av1(av1) => av1.rtp_header.timestamp,
                    RtpBufferVideoItem::Vp8(vp8) => vp8.rtp_header.timestamp,
                    RtpBufferVideoItem::Vp9(vp9) => vp9.rtp_header.timestamp,
                },
            }
        }
        pub fn get_sequence_number(&self) -> u16 {
            match self {
                Self::Audio(audio) => match audio {
                    RtpBufferAudioItem::AAC(aac) => aac.rtp_header.sequence_number,
                    RtpBufferAudioItem::Opus(opus) => opus.rtp_header.sequence_number,
                },
                Self::Video(video) => match video {
                    RtpBufferVideoItem::H264(h264) => h264.rtp_header.sequence_number,
                    RtpBufferVideoItem::Hevc(hevc) => hevc.rtp_header.sequence_number,
                    RtpBufferVideoItem::Av1(av1) => av1.rtp_header.sequence_number,
                    RtpBufferVideoItem::Vp8(vp8) => vp8.rtp_header.sequence_number,
                    RtpBufferVideoItem::Vp9(vp9) => vp9.rtp_header.sequence_number,
                },
            }
        }

        pub fn is_video(&self) -> bool {
            matches!(self, Self::Video(_))
        }

        pub fn is_audio(&self) -> bool {
            matches!(self, Self::Audio(_))
        }

        pub fn get_packet_type(&self) -> String {
            match self {
                Self::Audio(_) => "audio".to_owned(),
                Self::Video(_) => "video".to_owned(),
            }
        }
    }

    pub trait RtpBufferedSequencer {
        fn enqueue(&mut self, packet: RtpTrivialPacket) -> Result<(), RtpError>;
        fn try_dump(&mut self) -> Vec<RtpBufferItem>;
    }

    #[test]
    fn h264_offsets_wrap_at_the_rtp_timestamp_boundary() {
        let header = crate::header::RtpHeaderBuilder::new(Default::default())
            .timestamp(u32::MAX - 1)
            .build();
        let frame = RtpH264BufferItem::new(Vec::new(), header, None, Some(3), None, None);
        let item = RtpBufferItem::Video(RtpBufferVideoItem::H264(frame));
        assert_eq!(item.get_presentation_timestamp_ms(), 1);
    }
}

#[derive(Debug)]
enum SequencerSlot {
    Packet(RtpTrivialPacket),
    /// Sequence number explicitly abandoned by an upper-layer retransmission controller.
    Skipped,
}

/// Pure RFC 3550 modular `u16` sequence-space RTP packet sequencer (time-free).
///
/// Orders incoming primary and unwrapped RFC 4588 RTX packets into contiguous sequence order
/// across `65535 -> 0` wraparound, suppresses duplicates/late arrivals, and exposes time-free
/// gap inspection (`pending_gap`) and abandonment primitives (`mark_abandoned`, `skip_next_gap`)
/// for upper-layer NACK/RTX controllers.
#[derive(Debug)]
pub struct RtpTrivialSequencer {
    capacity: usize,
    initial_buffer_packets: usize,
    gap_hold_limit: usize,
    initialized: bool,
    initial_buffering: bool,
    expected_seq: u16,
    /// Keyed by modular offset `seq.wrapping_sub(expected_seq)` in `0..32768`.
    pending: BTreeMap<u16, SequencerSlot>,
    overflow_ready: VecDeque<RtpTrivialPacket>,
}

impl RtpTrivialSequencer {
    pub fn new(capacity: usize, initial_buffer_packets: usize) -> Self {
        let capacity = capacity.max(4);
        Self {
            capacity,
            initial_buffer_packets,
            gap_hold_limit: (capacity / 4).max(1),
            initialized: false,
            initial_buffering: initial_buffer_packets > 1,
            expected_seq: 0,
            pending: BTreeMap::new(),
            overflow_ready: VecDeque::new(),
        }
    }

    /// Create a zero-initial-delay sequencer whose gap advancement is driven by upper-layer
    /// NACK/RTX abandonment (only auto-skipping on full `capacity` saturation).
    pub fn new_realtime(capacity: usize) -> Self {
        let capacity = capacity.max(8);
        Self {
            capacity,
            initial_buffer_packets: 0,
            gap_hold_limit: capacity,
            initialized: false,
            initial_buffering: false,
            expected_seq: 0,
            pending: BTreeMap::new(),
            overflow_ready: VecDeque::new(),
        }
    }

    /// Create a pass-through sequencer for depacketizers seated behind an outer reorder buffer
    /// (suppresses duplicates `seq < expected_seq` while immediately advancing across upstream-skipped gaps).
    pub fn new_passthru() -> Self {
        Self {
            capacity: 64,
            initial_buffer_packets: 0,
            gap_hold_limit: 1,
            initialized: false,
            initial_buffering: false,
            expected_seq: 0,
            pending: BTreeMap::new(),
            overflow_ready: VecDeque::new(),
        }
    }

    pub fn timestamp_minmax(&self) -> Option<(u32, u32)> {
        let mut iter = self.pending.values().filter_map(|slot| match slot {
            SequencerSlot::Packet(pkt) => Some(pkt.header.timestamp),
            SequencerSlot::Skipped => None,
        });
        let first = iter.next()?;
        Some(iter.fold((first, first), |(min, max), ts| {
            (cmp::min(min, ts), cmp::max(max, ts))
        }))
    }

    /// Returns the missing head-of-line `expected_seq` if at least one subsequent packet is
    /// currently buffered behind it.
    pub fn pending_gap(&self) -> Option<u16> {
        if !self.initialized || self.initial_buffering || self.pending.contains_key(&0) {
            return None;
        }
        self.pending
            .values()
            .any(|slot| matches!(slot, SequencerSlot::Packet(_)))
            .then_some(self.expected_seq)
    }

    /// Mark missing sequence numbers as permanently abandoned (e.g. NACK retries exhausted)
    /// and immediately drain any packets unblocked as a result.
    pub fn mark_abandoned(&mut self, abandoned_seqs: &[u16]) -> Vec<RtpTrivialPacket> {
        if !self.initialized || self.initial_buffering || abandoned_seqs.is_empty() {
            return Vec::new();
        }
        let max_offset = self.capacity.saturating_mul(4);
        for &seq in abandoned_seqs {
            let delta = seq.wrapping_sub(self.expected_seq) as i16;
            if delta >= 0 && (delta as usize) <= max_offset {
                self.pending
                    .entry(delta as u16)
                    .or_insert(SequencerSlot::Skipped);
            }
        }
        let mut out = Vec::new();
        self.drain_contiguous(&mut out);
        out
    }

    /// Explicitly advance `expected_seq` across the current head-of-line missing gap to the
    /// earliest buffered packet and drain all contiguous packets from there.
    pub fn skip_next_gap(&mut self) -> Vec<RtpTrivialPacket> {
        let mut out = Vec::new();
        if !self.initialized || self.initial_buffering {
            return out;
        }
        self.drain_contiguous(&mut out);
        self.skip_next_gap_into(&mut out);
        out
    }

    fn packet_count(&self) -> usize {
        self.pending
            .values()
            .filter(|slot| matches!(slot, SequencerSlot::Packet(_)))
            .count()
    }

    fn drain_contiguous(&mut self, out: &mut Vec<RtpTrivialPacket>) {
        if !self.pending.contains_key(&0) {
            return;
        }
        let mut step = 0u16;
        while let Some(slot) = self.pending.remove(&step) {
            if let SequencerSlot::Packet(pkt) = slot {
                out.push(pkt);
            }
            step = step.saturating_add(1);
        }
        self.expected_seq = self.expected_seq.wrapping_add(step);
        if !self.pending.is_empty() {
            let old = std::mem::take(&mut self.pending);
            for (k, v) in old {
                self.pending.insert(k - step, v);
            }
        }
    }

    fn skip_next_gap_into(&mut self, out: &mut Vec<RtpTrivialPacket>) {
        let Some(first_pkt_offset) = self
            .pending
            .iter()
            .find_map(|(&k, v)| matches!(v, SequencerSlot::Packet(_)).then_some(k))
        else {
            self.pending.clear();
            return;
        };
        let old = std::mem::take(&mut self.pending);
        self.expected_seq = self.expected_seq.wrapping_add(first_pkt_offset);
        for (k, v) in old {
            if k >= first_pkt_offset {
                self.pending.insert(k - first_pkt_offset, v);
            }
        }
        self.drain_contiguous(out);
    }

    fn flush_all_on_reset(&mut self) {
        let old = std::mem::take(&mut self.pending);
        for slot in old.into_values() {
            if let SequencerSlot::Packet(pkt) = slot {
                self.overflow_ready.push_back(pkt);
            }
        }
    }
}

#[cfg(feature = "codecs")]
impl utils::traits::buffer::GenericSequencer for RtpTrivialSequencer {
    type In = RtpTrivialPacket;
    type Out = RtpTrivialPacket;
    type Error = RtpError;

    fn enqueue(&mut self, packet: Self::In) -> Result<(), Self::Error> {
        self.enqueue(packet)
    }

    fn try_dump(&mut self) -> Vec<Self::Out> {
        self.try_dump()
    }
}

impl RtpTrivialSequencer {
    pub fn enqueue(&mut self, packet: RtpTrivialPacket) -> Result<(), RtpError> {
        let seq = packet.header.sequence_number;
        if !self.initialized {
            self.initialized = true;
            self.expected_seq = seq;
            self.pending.insert(0, SequencerSlot::Packet(packet));
            return Ok(());
        }

        let delta = seq.wrapping_sub(self.expected_seq) as i16;
        let max_window = self.capacity.saturating_mul(4);

        if self.initial_buffering && delta < 0 && (delta.unsigned_abs() as usize) <= max_window {
            let shift = delta.unsigned_abs();
            let old = std::mem::take(&mut self.pending);
            self.expected_seq = seq;
            for (k, v) in old {
                self.pending.insert(k.saturating_add(shift), v);
            }
            self.pending.insert(0, SequencerSlot::Packet(packet));
            return Ok(());
        }

        if (delta.unsigned_abs() as usize) > max_window {
            // Stream reset / sequence discontinuity: flush buffered packets and resynchronize.
            self.flush_all_on_reset();
            self.expected_seq = seq;
            self.pending.insert(0, SequencerSlot::Packet(packet));
            return Ok(());
        }

        if delta < 0 {
            // Duplicate or late packet behind `expected_seq`; ignore to preserve downstream order.
            return Ok(());
        }

        let offset = delta as u16;
        if !matches!(self.pending.get(&offset), Some(SequencerSlot::Packet(_))) {
            self.pending.insert(offset, SequencerSlot::Packet(packet));
        }
        Ok(())
    }

    pub fn try_dump(&mut self) -> Vec<RtpTrivialPacket> {
        let mut result: Vec<RtpTrivialPacket> = self.overflow_ready.drain(..).collect();
        if self.pending.is_empty() {
            return result;
        }
        if self.initial_buffering {
            if self.packet_count() < self.initial_buffer_packets {
                return result;
            }
            self.initial_buffering = false;
        }

        self.drain_contiguous(&mut result);
        while self.packet_count() >= self.gap_hold_limit {
            self.skip_next_gap_into(&mut result);
        }
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::header::RtpHeaderBuilder;
    use tokio_util::bytes::Bytes;

    fn pkt(seq: u16) -> RtpTrivialPacket {
        let hdr = RtpHeaderBuilder::new(Default::default())
            .sequence_number(seq)
            .timestamp(seq as u32 * 3000)
            .build();
        RtpTrivialPacket::new(hdr, Bytes::from_static(&[0xAA]))
    }

    #[test]
    fn test_realtime_sequencer_zero_delay_and_wraparound_rtx_gap_fill() {
        let mut seq = RtpTrivialSequencer::new_realtime(64);

        // 1. In-order pass-through with zero initial buffering delay
        seq.enqueue(pkt(65534)).unwrap();
        let out = seq.try_dump();
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].header.sequence_number, 65534);
        assert_eq!(seq.pending_gap(), None);

        // 2. Drop 65535 and 0; receive 1, 2, and duplicate 1
        seq.enqueue(pkt(1)).unwrap();
        seq.enqueue(pkt(2)).unwrap();
        seq.enqueue(pkt(1)).unwrap();
        assert!(seq.try_dump().is_empty());
        assert_eq!(seq.pending_gap(), Some(65535));

        // 3. RTX recovers 65535 -> drains 65535, head-of-line gap advances to 0
        seq.enqueue(pkt(65535)).unwrap();
        let out = seq.try_dump();
        assert_eq!(
            out.iter()
                .map(|p| p.header.sequence_number)
                .collect::<Vec<_>>(),
            vec![65535]
        );
        assert_eq!(seq.pending_gap(), Some(0));

        // 4. RTX recovers 0 -> drains [0, 1, 2] contiguously across wraparound
        seq.enqueue(pkt(0)).unwrap();
        let out = seq.try_dump();
        assert_eq!(
            out.iter()
                .map(|p| p.header.sequence_number)
                .collect::<Vec<_>>(),
            vec![0, 1, 2]
        );
        assert_eq!(seq.pending_gap(), None);
    }

    #[test]
    fn test_mark_abandoned_and_initial_buffering_across_wraparound() {
        let mut seq = RtpTrivialSequencer::new_realtime(64);
        seq.enqueue(pkt(10)).unwrap();
        assert_eq!(seq.try_dump().len(), 1);

        // 11 and 13 missing; 12 and 14 arrive
        seq.enqueue(pkt(12)).unwrap();
        seq.enqueue(pkt(14)).unwrap();
        assert!(seq.try_dump().is_empty());
        assert_eq!(seq.pending_gap(), Some(11));

        // Abandoning 11 releases 12 while keeping 14 waiting on 13
        let out = seq.mark_abandoned(&[11]);
        assert_eq!(
            out.iter()
                .map(|p| p.header.sequence_number)
                .collect::<Vec<_>>(),
            vec![12]
        );
        assert_eq!(seq.pending_gap(), Some(13));

        // Skipping next gap releases 14
        let out = seq.skip_next_gap();
        assert_eq!(
            out.iter()
                .map(|p| p.header.sequence_number)
                .collect::<Vec<_>>(),
            vec![14]
        );
        assert_eq!(seq.pending_gap(), None);

        // Initial buffering with out-of-order arrival across wraparound (0 arrives before 65535)
        let mut buffered = RtpTrivialSequencer::new(32, 3);
        buffered.enqueue(pkt(0)).unwrap();
        assert!(buffered.try_dump().is_empty());
        buffered.enqueue(pkt(65535)).unwrap();
        assert!(buffered.try_dump().is_empty());
        buffered.enqueue(pkt(1)).unwrap();
        let out = buffered.try_dump();
        assert_eq!(
            out.iter()
                .map(|p| p.header.sequence_number)
                .collect::<Vec<_>>(),
            vec![65535, 0, 1]
        );
    }
}
