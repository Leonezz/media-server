use super::RtpTrivialPacket;
#[cfg(feature = "codecs")]
use crate::errors::ReassemblyError;
use crate::errors::RtpError;
use std::{
    cmp,
    collections::{BTreeMap, VecDeque},
    time::{Duration, Instant},
};

#[cfg(feature = "codecs")]
mod parameters;
#[cfg(feature = "codecs")]
pub use parameters::{ParameterBinding, ParameterChanges, ParameterOrigin, ParameterOrigins};

/// Thin wall-clock watchdog that observes [`RtpTrivialSequencer::pending_gap`] and skips any
/// head-of-line gap remaining unrecovered past `max_wait`, keeping [`RtpTrivialSequencer`]
/// itself pure RFC 3550 sequence-space logic without wall-clock dependencies.
#[derive(Debug, Clone, Copy)]
pub struct SequencerGapWatchdog {
    max_wait: Duration,
    watching: Option<(u16, Instant)>,
}

impl SequencerGapWatchdog {
    pub fn new(max_wait: Duration) -> Self {
        Self {
            max_wait,
            watching: None,
        }
    }

    #[inline]
    pub fn next_timeout(&self) -> Option<Instant> {
        self.watching
            .and_then(|(_, since)| since.checked_add(self.max_wait))
    }

    pub fn observe_and_poll(
        &mut self,
        now: Instant,
        sequencer: &mut RtpTrivialSequencer,
    ) -> Vec<RtpTrivialPacket> {
        let mut out = Vec::new();
        for _ in 0..32 {
            match sequencer.pending_gap() {
                None => {
                    self.watching = None;
                    break;
                }
                Some(gap_seq) => match self.watching {
                    Some((watched_seq, since)) if watched_seq == gap_seq => {
                        if now.saturating_duration_since(since) >= self.max_wait {
                            out.extend(sequencer.skip_next_gap());
                            self.watching = sequencer.pending_gap().map(|next| (next, now));
                        } else {
                            break;
                        }
                    }
                    _ => {
                        self.watching = Some((gap_seq, now));
                        break;
                    }
                },
            }
        }
        out
    }
}

/// Maximum packet count of a supported access unit.
const MAX_ACCESS_UNIT_PACKETS: usize = 8192;

/// Opaque session-local input identities carried through reordering and
/// depacketization. A single input stays inline. Cloned aggregates share their
/// immutable lists. Missing input identities never become guessed references.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PacketOrigins(Origins);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum Origins {
    #[default]
    Unavailable,
    /// Observed recovery with no single wire input, e.g. FEC.
    Unmapped,
    /// The datagram that triggered a recovery can identify the receiver
    /// instance even if the very first ordered input is reconstructed.
    RecoveredBy(u64),
    Single(u64),
    Many {
        units: std::sync::Arc<Vec<u64>>,
        complete: bool,
    },
}

impl PacketOrigins {
    pub fn single(unit: u64) -> Self {
        Self(Origins::Single(unit))
    }

    pub fn unmapped() -> Self {
        Self(Origins::Unmapped)
    }

    pub fn recovered_by(trigger: u64) -> Self {
        Self(Origins::RecoveredBy(trigger))
    }

    /// Only for naming a receiver when it starts. The trigger of a repair
    /// never appears among the packet contributors of the repaired NAL.
    pub fn observation(&self) -> Option<u64> {
        match self.0 {
            Origins::RecoveredBy(trigger) | Origins::Single(trigger) => Some(trigger),
            _ => None,
        }
    }

    /// Heap retained by an aggregate, conservatively charged per owner.
    pub fn retained_bytes(&self) -> usize {
        match &self.0 {
            Origins::Many { units, .. } => {
                size_of::<Vec<u64>>() + units.capacity() * size_of::<u64>()
            }
            _ => 0,
        }
    }

    pub fn observed(&self) -> bool {
        !matches!(self.0, Origins::Unavailable)
    }

    /// Known contributors, including the retained part of an incomplete
    /// assembly. Missing input identities are not missing media fragments.
    pub fn known_units(&self) -> &[u64] {
        match &self.0 {
            Origins::Unavailable | Origins::Unmapped | Origins::RecoveredBy(_) => &[],
            Origins::Single(unit) => std::slice::from_ref(unit),
            Origins::Many { units, .. } => units,
        }
    }

    /// Empty if unobserved, incomplete, or over budget. This has no bearing
    /// on the validity or completeness of the coded frame.
    pub fn units(&self) -> &[u64] {
        match self.0 {
            Origins::Single(_) | Origins::Many { complete: true, .. } => self.known_units(),
            _ => &[],
        }
    }

    /// Join only when the payload reader actually joins the contributions.
    /// Adjacent NALs from an aggregate share the same input unit.
    pub fn append(&mut self, next: &Self) {
        if !self.observed() && !next.observed() {
            return;
        }
        let mut more = next.known_units();
        if !more.is_empty() && self.known_units().last() == more.first() {
            more = &more[1..];
        }
        let room = MAX_ACCESS_UNIT_PACKETS - self.known_units().len();
        let complete = !self.units().is_empty() && !next.units().is_empty() && more.len() <= room;
        more = &more[..more.len().min(room)];
        if more.is_empty() && complete {
            return;
        }
        match &mut self.0 {
            Origins::Many {
                units,
                complete: all,
            } => {
                *all = complete;
                if !more.is_empty() {
                    std::sync::Arc::make_mut(units).extend_from_slice(more);
                }
            }
            Origins::Unavailable | Origins::Unmapped | Origins::RecoveredBy(_)
                if more.is_empty() =>
            {
                self.0 = Origins::Unmapped;
            }
            _ => {
                let mut units = Vec::with_capacity(self.known_units().len() + more.len());
                units.extend_from_slice(self.known_units());
                units.extend_from_slice(more);
                self.0 = Origins::Many {
                    units: std::sync::Arc::new(units),
                    complete,
                };
            }
        }
    }
}

/// Track one access unit in wire order. Count the original payload bytes before
/// any descriptor parsing or fragment expansion. A failed unit stays rejected
/// until a new timestamp or a marker, so a suffix cannot be emitted as a frame.
#[cfg(feature = "codecs")]
#[derive(Debug, Default)]
pub(crate) struct ReassemblyBudget {
    sample: Option<(u32, u32)>,
    next_sequence: u16,
    bytes: usize,
    packets: usize,
    failure: Option<ReassemblyError>,
}

#[cfg(feature = "codecs")]
impl ReassemblyBudget {
    pub(crate) const MAX_BYTES: usize = 8 * 1024 * 1024;
    pub(crate) const MAX_PACKETS: usize = MAX_ACCESS_UNIT_PACKETS;

    /// Advance over an actual padding or parity packet, never over a missing
    /// sequence number. A repair packet's marker and timestamp are unrelated
    /// to the media access unit in progress.
    pub(crate) fn account_non_media(&mut self, ssrc: u32, sequence: u16) -> bool {
        if self.sample.is_some_and(|(source, _)| source == ssrc) && self.next_sequence == sequence {
            self.next_sequence = sequence.wrapping_add(1);
            return true;
        }
        false
    }

    /// An invalid packet before the marker also invalidates later packets
    /// belonging to this unit. The caller returns the original typed error.
    pub(crate) fn reject(&mut self, sequence: u16) {
        if self.sample.is_some() {
            self.failure
                .get_or_insert(ReassemblyError::RejectedPrefix { sequence });
        }
    }

    pub(crate) fn admit(&mut self, pkt: &RtpTrivialPacket) -> Result<(), RtpError> {
        let key = (pkt.header.ssrc, pkt.header.timestamp);
        if self.sample != Some(key) {
            *self = Self {
                sample: Some(key),
                ..Self::default()
            };
        } else if self.next_sequence != pkt.header.sequence_number {
            self.failure.get_or_insert(ReassemblyError::SequenceGap {
                expected: self.next_sequence,
                received: pkt.header.sequence_number,
            });
        }
        self.next_sequence = pkt.header.sequence_number.wrapping_add(1);
        self.bytes = self.bytes.saturating_add(pkt.payload.len());
        self.packets = self.packets.saturating_add(1);
        if self.bytes > Self::MAX_BYTES {
            self.failure.get_or_insert(ReassemblyError::ByteLimit {
                limit: Self::MAX_BYTES,
                bytes: self.bytes,
            });
        } else if self.packets > Self::MAX_PACKETS {
            self.failure.get_or_insert(ReassemblyError::PacketLimit {
                limit: Self::MAX_PACKETS,
                packets: self.packets,
            });
        }
        if pkt.header.marker {
            self.sample = None;
        }
        self.failure.map_or(Ok(()), |error| Err(error.into()))
    }
}

#[cfg(feature = "codecs")]
pub use media::*;
#[cfg(feature = "codecs")]
mod media {
    use super::PacketOrigins;
    use crate::packet::RtpTrivialPacket;
    use crate::{
        codec::{
            av1::RtpAv1BufferItem, h264::packet::sequencer::RtpH264BufferItem,
            hevc::RtpHevcBufferItem, mpeg4_generic::packet::sequencer::RtpMpeg4GenericBufferItem,
            opus::RtpOpusBufferItem, sample_audio::SampleAudioKind, vp8::RtpVp8BufferItem,
            vp9::RtpVp9BufferItem, vvc::RtpVvcBufferItem,
        },
        errors::RtpError,
    };
    #[derive(Debug)]
    pub enum RtpBufferVideoItem {
        H264(RtpH264BufferItem),
        Hevc(RtpHevcBufferItem),
        Vvc(RtpVvcBufferItem),
        Av1(RtpAv1BufferItem),
        Vp8(RtpVp8BufferItem),
        Vp9(RtpVp9BufferItem),
    }

    #[derive(Debug)]
    pub enum RtpBufferAudioItem {
        AAC(RtpMpeg4GenericBufferItem),
        Opus(RtpOpusBufferItem),
        /// A complete access unit whose configuration is carried by the frame itself.
        Inband {
            /// Access-unit position, including the offset within an aggregate.
            timestamp: u32,
            /// Original RTP header timestamp shared by every unit in the packet.
            packet_timestamp: u32,
            sequence_number: u16,
            origins: PacketOrigins,
            config: codec_common::audio::AudioConfig,
            format: codec_common::audio::AudioFormat,
            payload: bytes::Bytes,
        },
        /// Sample-based audio (`PCMU`, `PCMA`, `G722`).
        SampleAudio {
            kind: SampleAudioKind,
            timestamp: u32,
            sequence_number: u16,
            origins: PacketOrigins,
            payload: bytes::Bytes,
        },
    }

    #[derive(Debug)]
    pub enum RtpBufferItem {
        Video(RtpBufferVideoItem),
        Audio(RtpBufferAudioItem),
    }

    impl RtpBufferItem {
        /// Contributors supplied by the payload reader, in assembly order.
        pub fn origins(&self) -> &PacketOrigins {
            match self {
                Self::Audio(RtpBufferAudioItem::AAC(item)) => &item.rtp_header.origins,
                Self::Audio(RtpBufferAudioItem::Opus(item)) => &item.rtp_header.origins,
                Self::Audio(
                    RtpBufferAudioItem::Inband { origins, .. }
                    | RtpBufferAudioItem::SampleAudio { origins, .. },
                ) => origins,
                Self::Video(RtpBufferVideoItem::H264(item)) => &item.rtp_header.origins,
                Self::Video(RtpBufferVideoItem::Hevc(item)) => &item.rtp_header.origins,
                Self::Video(RtpBufferVideoItem::Vvc(item)) => &item.rtp_header.origins,
                Self::Video(RtpBufferVideoItem::Av1(item)) => &item.rtp_header.origins,
                Self::Video(RtpBufferVideoItem::Vp8(item)) => &item.rtp_header.origins,
                Self::Video(RtpBufferVideoItem::Vp9(item)) => &item.rtp_header.origins,
            }
        }

        /// Presentation position in RTP clock ticks.
        pub fn rtp_timestamp(&self) -> u32 {
            match self {
                Self::Audio(RtpBufferAudioItem::AAC(aac)) => aac.access_unit.rtp_timestamp,
                Self::Audio(RtpBufferAudioItem::Inband { timestamp, .. }) => *timestamp,
                Self::Video(RtpBufferVideoItem::H264(h264)) => h264
                    .rtp_header
                    .timestamp
                    .wrapping_add(h264.timestamp_offset.unwrap_or(0)),
                _ => self.packet_timestamp(),
            }
        }

        /// Header timestamp for correlating the unit with its source packets.
        pub fn packet_timestamp(&self) -> u32 {
            match self {
                Self::Audio(audio) => match audio {
                    RtpBufferAudioItem::AAC(aac) => aac.rtp_header.timestamp,
                    RtpBufferAudioItem::Opus(opus) => opus.rtp_header.timestamp,
                    RtpBufferAudioItem::Inband {
                        packet_timestamp, ..
                    } => *packet_timestamp,
                    RtpBufferAudioItem::SampleAudio { timestamp, .. } => *timestamp,
                },
                Self::Video(video) => match video {
                    RtpBufferVideoItem::H264(h264) => h264.rtp_header.timestamp,
                    RtpBufferVideoItem::Hevc(hevc) => hevc.rtp_header.timestamp,
                    RtpBufferVideoItem::Vvc(vvc) => vvc.rtp_header.timestamp,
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
                    RtpBufferAudioItem::Inband {
                        sequence_number, ..
                    } => *sequence_number,
                    RtpBufferAudioItem::SampleAudio {
                        sequence_number, ..
                    } => *sequence_number,
                },
                Self::Video(video) => match video {
                    RtpBufferVideoItem::H264(h264) => h264.rtp_header.sequence_number,
                    RtpBufferVideoItem::Hevc(hevc) => hevc.rtp_header.sequence_number,
                    RtpBufferVideoItem::Vvc(vvc) => vvc.rtp_header.sequence_number,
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

        /// A delayed AU can fail during a drain long after its source
        /// packet was accepted. Take these errors before the next drain.
        fn take_rejections(&mut self) -> Vec<(crate::header::RtpHeader, RtpError)> {
            Vec::new()
        }

        /// Some codecs can release more than one bounded batch without
        /// another input packet. Call try_dump again before feeding more.
        fn has_pending_output(&self) -> bool {
            false
        }

        /// Whether a source departure must release the decode-order window
        /// even when the enclosing transport session remains open.
        fn drain_on_bye(&self) -> bool {
            false
        }

        /// Retain exact packet membership where a timestamp alone is
        /// ambiguous. Disabled unless a caller collects packet lineage.
        fn enable_packet_lineage(&mut self) {}
        /// The reorder owner starts a new evidence interval on the first
        /// observed input and after confirmed loss. This never resets a codec.
        fn begin_parameter_epoch(&mut self, _epoch: u64) {}

        /// Ordered non-media packet using the primary SSRC sequence space.
        /// Readers tracking fragmented units or cross-AU continuity use this
        /// to advance only the exact next slot on the same source.
        fn account_non_media(&mut self, _ssrc: u32, _sequence: u16) {}

        /// A codec with large aggregates can request a drain after each
        /// packet and a yield at the first packet boundary past this many
        /// units. Other codecs own their per-drain budget.
        fn output_batch_limit(&self) -> Option<usize> {
            None
        }

        /// Source packets still retained for media reordering. A packet
        /// contributing several access units may be visited more than once.
        fn visit_pending_packet_timestamps(&self, _visit: &mut dyn FnMut(u32)) {}

        /// End of an ordered input. Release complete units still waiting
        /// for reordering, never an unfinished fragment.
        fn finish(&mut self) -> Vec<RtpBufferItem> {
            self.try_dump()
        }
    }

    /// A single enqueue can release a whole reordered batch. Process every
    /// packet so one invalid frame cannot discard the next complete frame.
    /// Pass-through sequencers release at most one packet per enqueue.
    pub(crate) fn drain_ordered(
        packets: Vec<RtpTrivialPacket>,
        mut process: impl FnMut(RtpTrivialPacket) -> Result<(), RtpError>,
    ) -> Result<(), RtpError> {
        let mut first_error = None;
        for packet in packets {
            if let Err(error) = process(packet) {
                first_error.get_or_insert(error);
            }
        }
        first_error.map_or(Ok(()), Err)
    }

    #[test]
    fn h264_offsets_wrap_at_the_rtp_timestamp_boundary() {
        let header = crate::header::RtpHeaderBuilder::new(Default::default())
            .timestamp(u32::MAX - 1)
            .build();
        let frame = RtpH264BufferItem::new(Vec::new(), header, None, Some(3));
        let item = RtpBufferItem::Video(RtpBufferVideoItem::H264(frame));
        assert_eq!(item.rtp_timestamp(), 1);
    }
}

#[derive(Debug)]
enum SequencerSlot {
    Packet(RtpTrivialPacket),
    /// Sequence number explicitly abandoned by an upper-layer retransmission controller.
    Skipped,
}

/// Outcome at the reorder window. Behind the head we cannot distinguish
/// a late repair from a second copy of an already released packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReorderDecision {
    Accepted,
    Resynchronized,
    AlreadyBuffered,
    BehindWindow,
}

impl ReorderDecision {
    pub fn accepted(self) -> bool {
        matches!(self, Self::Accepted | Self::Resynchronized)
    }
}

/// Position of a recovered packet in the primary RTP sequence space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RepairSlot {
    /// The packet can enter the window, including an early repair.
    Vacant,
    /// Already delivered or explicitly abandoned. Any pending NACK is obsolete.
    Expired,
    /// Another packet already occupies this position.
    Occupied,
    /// Only a primary packet can resynchronize the sequence space.
    OutsideWindow,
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
    retained_bytes: usize,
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
            retained_bytes: 0,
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
            retained_bytes: 0,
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
            retained_bytes: 0,
        }
    }

    const MAX_REORDER_BYTES: usize = 8 * 1024 * 1024;

    fn max_sequence_delta(&self) -> usize {
        self.capacity.saturating_mul(4)
    }

    /// Classify an original sequence number before changing repair or feedback
    /// state. A trusted source can supply a packet before any gap is visible.
    pub fn repair_slot(&self, sequence: u16) -> RepairSlot {
        if !self.initialized {
            return RepairSlot::Vacant;
        }
        let offset = sequence.wrapping_sub(self.expected_seq);
        let delta = offset as i16;
        if delta == i16::MIN || usize::from(delta.unsigned_abs()) > self.max_sequence_delta() {
            return RepairSlot::OutsideWindow;
        }
        if delta < 0 && !self.initial_buffering {
            return RepairSlot::Expired;
        }
        match self.pending.get(&offset) {
            Some(SequencerSlot::Skipped) => RepairSlot::Expired,
            Some(SequencerSlot::Packet(_)) => RepairSlot::Occupied,
            None => RepairSlot::Vacant,
        }
    }

    /// Whether a repair can enter this window without a primary stream reset.
    pub fn can_accept_repair(&self, sequence: u16) -> bool {
        self.repair_slot(sequence) == RepairSlot::Vacant
    }

    pub fn pending_packet_timestamps(&self) -> impl Iterator<Item = u32> + '_ {
        self.pending.values().filter_map(|slot| match slot {
            SequencerSlot::Packet(pkt) => Some(pkt.header.timestamp),
            SequencerSlot::Skipped => None,
        })
    }

    pub fn timestamp_minmax(&self) -> Option<(u32, u32)> {
        let mut iter = self.pending_packet_timestamps();
        let first = iter.next()?;
        Some(iter.fold((first, first), |(min, max), ts| {
            (cmp::min(min, ts), cmp::max(max, ts))
        }))
    }

    /// Is this sequence a real hole in the current reorder window? Already
    /// received, abandoned, past and as-yet unobserved future slots do not count.
    pub fn is_missing_sequence(&self, sequence: u16) -> bool {
        let offset = sequence.wrapping_sub(self.expected_seq);
        self.initialized
            && !self.initial_buffering
            && self.can_accept_repair(sequence)
            && self
                .pending
                .range(offset..)
                .any(|(_, slot)| matches!(slot, SequencerSlot::Packet(_)))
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
        let max_offset = self.max_sequence_delta();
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
                self.retained_bytes -= pkt.encoded_len();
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
        self.enqueue_if_new(packet).map(|_| ())
    }

    /// Report whether this packet was retained for delivery. A late or
    /// duplicate packet must not replace the source of an accepted one.
    pub fn enqueue_if_new(&mut self, packet: RtpTrivialPacket) -> Result<bool, RtpError> {
        self.enqueue_with_reserved_bytes(packet, 0)
            .map(ReorderDecision::accepted)
    }

    /// Return the actual decision taken by this window.
    /// Packets released in order but still waiting to be decoded share
    /// the transport's byte budget with packets waiting for repair.
    pub fn enqueue_with_reserved_bytes(
        &mut self,
        packet: RtpTrivialPacket,
        reserved_bytes: usize,
    ) -> Result<ReorderDecision, RtpError> {
        let seq = packet.header.sequence_number;
        let size = packet.encoded_len();
        if self
            .retained_bytes
            .saturating_add(size)
            .saturating_add(reserved_bytes)
            > Self::MAX_REORDER_BYTES
        {
            // Keep the existing queue drainable even when the first buffering
            // threshold cannot be reached within the byte limit.
            if self.initialized {
                self.initial_buffering = false;
            }
            return Err(RtpError::ReorderCapacity);
        }
        if !self.initialized {
            self.initialized = true;
            self.expected_seq = seq;
            self.retained_bytes += size;
            self.pending.insert(0, SequencerSlot::Packet(packet));
            return Ok(ReorderDecision::Accepted);
        }

        let delta = seq.wrapping_sub(self.expected_seq) as i16;
        let max_window = self.max_sequence_delta();

        if self.initial_buffering && delta < 0 && (delta.unsigned_abs() as usize) <= max_window {
            let shift = delta.unsigned_abs();
            let old = std::mem::take(&mut self.pending);
            self.expected_seq = seq;
            for (k, v) in old {
                self.pending.insert(k.saturating_add(shift), v);
            }
            self.retained_bytes += size;
            self.pending.insert(0, SequencerSlot::Packet(packet));
            return Ok(ReorderDecision::Accepted);
        }

        if (delta.unsigned_abs() as usize) > max_window {
            // Stream reset / sequence discontinuity: flush buffered packets and resynchronize.
            self.flush_all_on_reset();
            self.expected_seq = seq;
            self.retained_bytes += size;
            self.pending.insert(0, SequencerSlot::Packet(packet));
            return Ok(ReorderDecision::Resynchronized);
        }

        if delta < 0 {
            // Duplicate or late packet behind `expected_seq`; ignore to preserve downstream order.
            return Ok(ReorderDecision::BehindWindow);
        }

        let offset = delta as u16;
        if matches!(self.pending.get(&offset), Some(SequencerSlot::Packet(_))) {
            return Ok(ReorderDecision::AlreadyBuffered);
        }
        self.retained_bytes += size;
        self.pending.insert(offset, SequencerSlot::Packet(packet));
        Ok(ReorderDecision::Accepted)
    }

    /// End a finite recording. Emit the initial window and the packets
    /// following unrepaired gaps in sequence order, retaining the gaps in
    /// their header sequence numbers for the payload reader.
    pub fn finish(mut self) -> Vec<RtpTrivialPacket> {
        self.flush_all_on_reset();
        self.try_dump()
    }

    pub fn try_dump(&mut self) -> Vec<RtpTrivialPacket> {
        let mut result: Vec<RtpTrivialPacket> = self.overflow_ready.drain(..).collect();
        for pkt in &result {
            self.retained_bytes -= pkt.encoded_len();
        }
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
    use bytes::Bytes;

    fn pkt(seq: u16) -> RtpTrivialPacket {
        let hdr = RtpHeaderBuilder::new(Default::default())
            .sequence_number(seq)
            .timestamp(seq as u32 * 3000)
            .build();
        RtpTrivialPacket::new(hdr, Bytes::from_static(&[0xAA]))
    }

    #[test]
    fn packet_origins_stay_local_bounded_and_immutable_across_aggregate_clones() {
        use wire_codec::{WireDecode, WireEncode};

        let mut original = pkt(10);
        let raw = original.encode_to_bytes().unwrap();
        original.header.origins = PacketOrigins::single(80);
        assert_eq!(original.encode_to_bytes().unwrap(), raw);
        assert!(
            RtpTrivialPacket::decode_exact(raw)
                .unwrap()
                .header
                .origins
                .units()
                .is_empty()
        );
        let mut joined = original.header.origins.clone();
        joined.append(&original.header.origins);
        joined.append(&PacketOrigins::single(70));
        let frozen = joined.clone();
        joined.append(&PacketOrigins::single(90));
        assert_eq!(frozen.units(), &[80, 70]);
        assert_eq!(joined.units(), &[80, 70, 90]);
        joined.append(&PacketOrigins::default());
        joined.append(&PacketOrigins::single(91));
        assert!(joined.units().is_empty());
        assert_eq!(joined.known_units(), &[80, 70, 90, 91]);
        let mut repair = PacketOrigins::unmapped();
        repair.append(&PacketOrigins::single(50));
        assert!(repair.units().is_empty());
        assert_eq!(repair.known_units(), &[50]);
        let mut bounded = PacketOrigins::single(0);
        for unit in 1..MAX_ACCESS_UNIT_PACKETS {
            bounded.append(&PacketOrigins::single(unit as u64));
        }
        assert_eq!(bounded.units().len(), MAX_ACCESS_UNIT_PACKETS);
        bounded.append(&PacketOrigins::single(u64::MAX));
        assert!(bounded.units().is_empty());
        assert_eq!(bounded.known_units().len(), MAX_ACCESS_UNIT_PACKETS);
    }

    #[test]
    fn rtp_receive_window_reports_the_committed_branch() {
        use ReorderDecision::{Accepted, AlreadyBuffered, BehindWindow, Resynchronized};
        let mut order = RtpTrivialSequencer::new_realtime(16);
        for (seq, expected) in [
            (10, Accepted),
            (12, Accepted),
            (12, AlreadyBuffered),
            (11, Accepted),
            (11, BehindWindow),
            (2000, Resynchronized),
        ] {
            assert_eq!(
                order.enqueue_with_reserved_bytes(pkt(seq), 0).unwrap(),
                expected
            );
            let _ = order.try_dump();
        }
    }

    #[test]
    fn finite_recordings_drain_short_initial_windows_and_preserve_gaps() {
        let mut order = RtpTrivialSequencer::new(64, 4);
        assert!(order.enqueue_if_new(pkt(1)).unwrap());
        assert!(order.enqueue_if_new(pkt(65535)).unwrap());
        assert!(!order.enqueue_if_new(pkt(1)).unwrap());
        assert!(order.enqueue_if_new(pkt(2)).unwrap());
        assert!(order.try_dump().is_empty());
        let seqs = |packets: Vec<RtpTrivialPacket>| {
            packets
                .into_iter()
                .map(|p| p.header.sequence_number)
                .collect::<Vec<_>>()
        };
        assert_eq!(seqs(order.finish()), [65535, 1, 2]);

        let mut order = RtpTrivialSequencer::new_realtime(64);
        order.enqueue(pkt(10)).unwrap();
        assert_eq!(seqs(order.try_dump()), [10]);
        assert!(!order.enqueue_if_new(pkt(10)).unwrap());
        order.enqueue(pkt(12)).unwrap();
        order.enqueue(pkt(14)).unwrap();
        order.enqueue(pkt(1000)).unwrap();
        assert_eq!(seqs(order.finish()), [12, 14, 1000]);
        assert!(RtpTrivialSequencer::new(8, 2).finish().is_empty());
    }

    #[test]
    fn decoding_backlog_shares_the_reorder_byte_limit() {
        let mut seq = RtpTrivialSequencer::new_realtime(8);
        let reserved = RtpTrivialSequencer::MAX_REORDER_BYTES - pkt(1).encoded_len();
        assert_eq!(
            seq.enqueue_with_reserved_bytes(pkt(1), reserved).unwrap(),
            ReorderDecision::Accepted
        );
        assert!(matches!(
            seq.enqueue_with_reserved_bytes(pkt(2), reserved),
            Err(RtpError::ReorderCapacity)
        ));
        assert_eq!(seq.try_dump().len(), 1);
        assert_eq!(
            seq.enqueue_with_reserved_bytes(pkt(2), reserved).unwrap(),
            ReorderDecision::Accepted
        );
        assert_eq!(seq.try_dump()[0].header.sequence_number, 2);
    }

    #[test]
    fn retained_bytes_cover_reset_and_gap_queues() {
        let mut seq = RtpTrivialSequencer::new_realtime(8);
        let mut large = pkt(1);
        large.payload = Bytes::from(vec![0x55; RtpTrivialSequencer::MAX_REORDER_BYTES - 12]);
        seq.enqueue(large).unwrap();
        assert!(matches!(
            seq.enqueue(pkt(2)),
            Err(RtpError::ReorderCapacity)
        ));
        assert_eq!(seq.try_dump().len(), 1);
        seq.enqueue(pkt(3)).unwrap();
        seq.enqueue(pkt(3)).unwrap();
        seq.enqueue(pkt(500)).unwrap();
        assert_eq!(seq.try_dump().len(), 2);
        assert_eq!(seq.retained_bytes, 0);
    }

    #[cfg(feature = "codecs")]
    #[test]
    fn reassembly_rejects_an_oversize_final_packet_and_resets_at_a_boundary() {
        let mut budget = ReassemblyBudget::default();
        let mut packet = pkt(1);
        packet.payload = Bytes::from(vec![0; ReassemblyBudget::MAX_BYTES]);
        budget.admit(&packet).unwrap();
        packet.payload = Bytes::from_static(&[1]);
        packet.header.sequence_number = 2;
        packet.header.marker = true;
        assert!(matches!(
            budget.admit(&packet),
            Err(RtpError::IncompleteAccessUnit(ReassemblyError::ByteLimit { limit, bytes }))
                if limit == ReassemblyBudget::MAX_BYTES && bytes == limit + 1
        ));
        budget.admit(&pkt(3)).unwrap();
        let mut suffix = pkt(3);
        for seq in [5, 6] {
            suffix.header.sequence_number = seq;
            assert!(matches!(
                budget.admit(&suffix),
                Err(RtpError::IncompleteAccessUnit(
                    ReassemblyError::SequenceGap {
                        expected: 4,
                        received: 5
                    }
                ))
            ));
        }
        suffix.header.timestamp += 1;
        budget.admit(&suffix).unwrap();
    }

    #[cfg(feature = "codecs")]
    #[test]
    fn packet_limit_is_distinct_from_the_byte_limit() {
        let mut budget = ReassemblyBudget::default();
        let mut packet = pkt(0);
        for i in 0..ReassemblyBudget::MAX_PACKETS {
            packet.header.sequence_number = i as u16;
            budget.admit(&packet).unwrap();
        }
        packet.header.sequence_number += 1;
        let error = budget.admit(&packet).unwrap_err();
        assert!(
            matches!(error, RtpError::IncompleteAccessUnit(ReassemblyError::PacketLimit { limit, packets })
            if limit == ReassemblyBudget::MAX_PACKETS && packets == limit + 1)
        );
    }

    #[test]
    fn repairs_respect_primary_reset_boundaries_and_skipped_slots_across_wrap() {
        let mut seq = RtpTrivialSequencer::new_realtime(8);
        assert!(seq.can_accept_repair(65534));
        assert!(!seq.is_missing_sequence(65534));
        seq.enqueue(pkt(65534)).unwrap();
        seq.try_dump();
        seq.enqueue(pkt(2)).unwrap();
        seq.mark_abandoned(&[1]);

        // Expected 65535, with 32 positions of maximum displacement.
        for n in [65535, 0, 3, 31] {
            assert!(seq.can_accept_repair(n));
        }
        for n in [65534, 65503, 1] {
            assert_eq!(seq.repair_slot(n), RepairSlot::Expired);
        }
        assert_eq!(seq.repair_slot(2), RepairSlot::Occupied);
        for n in [65502, 32, 32767] {
            assert_eq!(seq.repair_slot(n), RepairSlot::OutsideWindow);
        }
        assert_eq!(seq.pending_gap(), Some(65535));
        // A real primary still has authority to reset and drain the old prefix.
        seq.enqueue(pkt(32)).unwrap();
        let delivered: Vec<_> = seq
            .try_dump()
            .iter()
            .map(|p| p.header.sequence_number)
            .collect();
        assert_eq!(delivered, [2, 32]);
    }

    #[test]
    fn rtx_learning_requires_a_bounded_unfilled_hole_after_rollover() {
        let mut seq = RtpTrivialSequencer::new_realtime(64);
        assert!(!seq.is_missing_sequence(65535));
        seq.enqueue(pkt(65533)).unwrap();
        seq.try_dump();
        for n in [0, 3] {
            seq.enqueue(pkt(n)).unwrap();
        }
        for n in [65534, 65535, 1, 2] {
            assert!(seq.is_missing_sequence(n));
        }
        for n in [65533, 0, 3, 4, 5000] {
            assert!(!seq.is_missing_sequence(n));
        }
        seq.mark_abandoned(&[65535, 2, 8]);
        assert!(!seq.is_missing_sequence(65535));
        assert!(!seq.is_missing_sequence(2));
        assert!(!seq.is_missing_sequence(7));
        assert!(seq.is_missing_sequence(65534));
        assert!(seq.is_missing_sequence(1));
        seq.enqueue(pkt(65534)).unwrap();
        seq.try_dump();
        assert!(!seq.is_missing_sequence(65534));
        assert!(seq.is_missing_sequence(1));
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
