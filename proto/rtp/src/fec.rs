//! Bounded Sans-I/O RTP FEC receiver and sender engines (`RED`, `ULPFEC`, `FlexFEC-03`).

use std::collections::{HashSet, VecDeque};

use bytes::Bytes;
use rtp_formats::{
    codec::{
        flexfec::{FlexFecPacket, generate_flexfec, recover_flexfec},
        red::{unwrap_red_packet, wrap_red_packet},
        ulpfec::{UlpFecPacket, generate_ulpfec, recover_ulpfec},
    },
    errors::RtpError,
    header::{PayloadType, RtpHeaderBuilder},
    packet::RtpTrivialPacket,
    payload_types::RtpVideoCodec,
};
use wire_codec::WireDecode;

const MAX_MEDIA_CACHE: usize = 128;
const MAX_PARITY_WINDOW: usize = 32;
const MAX_SEEN_SEQS: usize = 128;

// Send-time extension values can change in transit. Only the parity input
// and receiver's repair cache use this projection, never the wire packet.
fn protection_input(
    media: &RtpTrivialPacket,
    mutable_ids: &[u8],
) -> Result<RtpTrivialPacket, RtpError> {
    let mut input = media.clone();
    if !mutable_ids.is_empty()
        && let Some(ext) = media.header.extension()
    {
        input.header.set_extension(ext.zeroed_values(mutable_ids)?);
    }
    Ok(input)
}

fn relative_to(seq: u16) -> impl Fn(&RtpTrivialPacket) -> i16 + Copy {
    move |packet| packet.header.sequence_number.wrapping_sub(seq) as i16
}

/// An overlapping parity group can reconstruct an older packet after a
/// newer one. Without a wire primary, use the first candidate as the local
/// origin for the same bounded, modular order as a mixed batch.
fn order_parity_batch(recovered: &mut [RtpTrivialPacket]) {
    if let Some(first) = recovered.first() {
        let relative = relative_to(first.header.sequence_number);
        recovered.sort_unstable_by_key(relative);
    }
}

/// A just-arrived primary can complete an earlier or a later packet.
/// Preserve sequence order on the first delivery to an empty reorder window,
/// including across rollover. The boolean identifies the wire primary.
pub fn ordered_with_primary(
    primary: RtpTrivialPacket,
    mut recovered: Vec<RtpTrivialPacket>,
) -> impl Iterator<Item = (bool, RtpTrivialPacket)> {
    let seq = primary.header.sequence_number;
    let relative = relative_to(seq);
    recovered.sort_unstable_by_key(relative);
    let mut recovered = recovered.into_iter().peekable();
    let mut primary = Some(primary);
    std::iter::from_fn(move || {
        if recovered.peek().is_some_and(|p| relative(p) < 0) {
            return recovered.next().map(|p| (false, p));
        }
        primary.take().map(|p| (true, p)).or_else(|| {
            recovered
                .find(|p| p.header.sequence_number != seq)
                .map(|p| (false, p))
        })
    })
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FecRxStats {
    pub fec_packets_rx: u64,
    pub fec_bytes_rx: u64,
    pub fec_repaired_pkts: u64,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FecTxStats {
    pub fec_packets_tx: u64,
    pub fec_bytes_tx: u64,
}

/// A structurally valid RED input. Decode every repair and validate block
/// distances before assigning a source, advancing a window, or counting bytes.
pub struct PreparedRed {
    ssrc: u32,
    primary: Option<RtpTrivialPacket>,
    parity: Vec<(u64, UlpFecPacket)>,
    media: Vec<RtpTrivialPacket>,
    redundant_bytes: u64,
}

impl PreparedRed {
    /// An RFC 2198 audio input needs a non-empty negotiated primary before
    /// any of its redundant media can contribute to a source's history.
    pub fn audio(packet: &RtpTrivialPacket, media_pt: u8) -> Result<Self, RtpError> {
        let input = Self::decode(packet, None)?;
        if input
            .primary
            .as_ref()
            .is_none_or(|p| p.header.payload_type() != media_pt || p.payload.is_empty())
        {
            return Err(RtpError::FecPacket("invalid RED primary audio block"));
        }
        Ok(input)
    }

    /// An unknown video source can only be bound by a negotiated media block.
    pub fn video(packet: &RtpTrivialPacket, media_pt: u8, ulpfec_pt: u8) -> Result<Self, RtpError> {
        let input = Self::decode(packet, Some(ulpfec_pt))?;
        if input
            .primary
            .as_ref()
            .is_some_and(|p| p.header.payload_type() != media_pt)
        {
            return Err(RtpError::FecPacket("invalid RED primary video block"));
        }
        Ok(input)
    }

    pub fn has_primary(&self) -> bool {
        self.primary.is_some()
    }

    fn decode(packet: &RtpTrivialPacket, ulpfec_pt: Option<u8>) -> Result<Self, RtpError> {
        let (primary, redundant) = unwrap_red_packet(packet)?;
        if ulpfec_pt.is_some() && primary.payload.is_empty() {
            return Err(RtpError::FecPacket("empty RED primary video block"));
        }
        let ssrc = primary.header.ssrc;
        let mut parity = Vec::new();
        let primary = if ulpfec_pt == Some(primary.header.payload_type()) {
            parity.push((
                primary.payload.len() as u64,
                UlpFecPacket::decode_exact(primary.payload)?,
            ));
            None
        } else {
            Some(primary)
        };

        // Only media blocks count toward sequence distance. An unsupported
        // encoding or empty block still has a position in that sequence.
        let mut distance = redundant
            .iter()
            .filter(|(pt, _, _)| Some(*pt) != ulpfec_pt)
            .count() as u16;
        let mut media = Vec::with_capacity(usize::from(distance));
        let mut redundant_bytes = 0u64;
        let mut previous = None;
        for (pt, offset, payload) in redundant {
            if ulpfec_pt == Some(pt) {
                parity.push((payload.len() as u64, UlpFecPacket::decode_exact(payload)?));
                continue;
            }
            if previous.is_some_and(|prev| offset > prev) {
                return Err(RtpError::FecPacket(
                    "RED redundant block timestamp offsets must decrease",
                ));
            }
            previous = Some(offset);
            let seq = packet.header.sequence_number.wrapping_sub(distance);
            distance -= 1;
            redundant_bytes += 4 + payload.len() as u64;
            if !payload.is_empty() {
                let pt = PayloadType::try_from(pt)
                    .map_err(|_| RtpError::FecPacket("invalid RED redundant payload type"))?;
                let header = RtpHeaderBuilder::new(pt)
                    .sequence_number(seq)
                    .timestamp(packet.header.timestamp.wrapping_sub(u32::from(offset)))
                    .ssrc(ssrc)
                    .build();
                media.push(RtpTrivialPacket::new(header, payload));
            }
        }
        Ok(Self {
            ssrc,
            primary,
            parity,
            media,
            redundant_bytes,
        })
    }
}

/// Bounded Sans-I/O FEC receiver handling RFC 2198 `RED`, RFC 5109 `ULPFEC`, and RFC 8627 `FlexFEC-03`.
pub struct FecReceiver {
    media_ssrc: Option<u32>,
    expected_media_pt: Option<u8>,
    mutable_ids: Vec<u8>,
    media_cache: VecDeque<RtpTrivialPacket>,
    pending_ulpfec: VecDeque<UlpFecPacket>,
    pending_flexfec: VecDeque<FlexFecPacket>,
    deferred_parity: VecDeque<RtpTrivialPacket>,
    seen_order: VecDeque<u16>,
    seen_set: HashSet<u16>,
    stats: FecRxStats,
}

impl Default for FecReceiver {
    fn default() -> Self {
        Self::new(None)
    }
}

impl FecReceiver {
    pub fn new(media_ssrc: Option<u32>) -> Self {
        Self {
            media_ssrc,
            expected_media_pt: None,
            mutable_ids: Vec::new(),
            media_cache: VecDeque::with_capacity(MAX_MEDIA_CACHE),
            pending_ulpfec: VecDeque::with_capacity(MAX_PARITY_WINDOW),
            pending_flexfec: VecDeque::with_capacity(MAX_PARITY_WINDOW),
            deferred_parity: VecDeque::new(),
            seen_order: VecDeque::with_capacity(MAX_SEEN_SEQS),
            seen_set: HashSet::with_capacity(MAX_SEEN_SEQS),
            stats: FecRxStats::default(),
        }
    }

    /// RFC 8285 extension values to clear in the FEC input, as agreed
    /// by the transport. Other RTP applications retain their original bytes.
    pub fn with_mutable_extensions(mut self, ids: Vec<u8>) -> Self {
        self.mutable_ids = ids;
        self
    }

    /// Constrain RED primary and recovered packets to the negotiated media payload type.
    #[inline]
    pub fn with_media_pt(mut self, pt: u8) -> Self {
        self.expected_media_pt = Some(pt);
        self
    }

    #[inline]
    pub fn set_media_pt(&mut self, pt: u8) {
        self.expected_media_pt = Some(pt);
    }

    #[inline]
    pub fn stats(&self) -> FecRxStats {
        self.stats
    }

    #[inline]
    pub fn set_media_ssrc(&mut self, ssrc: u32) {
        if self.media_ssrc != Some(ssrc) {
            self.media_cache.clear();
            self.pending_ulpfec.clear();
            self.pending_flexfec.clear();
            self.deferred_parity.clear();
            self.seen_order.clear();
            self.seen_set.clear();
        }
        self.media_ssrc = Some(ssrc);
    }

    /// A validated RED repair may arrive before the first media sequence.
    /// Keep only a bounded sequence marker, never its payload or extensions.
    pub fn defer_parity(&mut self, packet: RtpTrivialPacket) {
        let mut header = packet.header;
        if self.media_ssrc != Some(header.ssrc)
            || self
                .deferred_parity
                .iter()
                .any(|p| p.header.sequence_number == header.sequence_number)
        {
            return;
        }
        if self.deferred_parity.len() >= MAX_PARITY_WINDOW {
            self.deferred_parity.pop_front();
        }
        header.clear_extension();
        self.deferred_parity
            .push_back(RtpTrivialPacket::new(header, Bytes::new()).with_padding(1));
    }

    /// Insert after the first primary anchors the media reorder window.
    pub fn take_deferred_parity(&mut self) -> impl Iterator<Item = RtpTrivialPacket> + use<> {
        std::mem::take(&mut self.deferred_parity).into_iter()
    }

    fn mark_seen(&mut self, seq: u16) -> bool {
        if !self.seen_set.insert(seq) {
            return false;
        }
        if self.seen_order.len() >= MAX_SEEN_SEQS
            && let Some(old) = self.seen_order.pop_front()
        {
            self.seen_set.remove(&old);
        }
        self.seen_order.push_back(seq);
        true
    }

    fn cache_media(&mut self, pkt: &RtpTrivialPacket) {
        if self.media_ssrc.is_none() {
            self.media_ssrc = Some(pkt.header.ssrc);
        }
        let seq = pkt.header.sequence_number;
        self.mark_seen(seq);
        if self
            .media_cache
            .iter()
            .any(|p| p.header.sequence_number == seq && p.header.ssrc == pkt.header.ssrc)
        {
            return;
        }
        // An invalid extension layout cannot contribute to parity. Keep
        // receipt and delivery of the actual media independent of recovery.
        let Ok(input) = protection_input(pkt, &self.mutable_ids) else {
            return;
        };
        if self.media_cache.len() >= MAX_MEDIA_CACHE {
            self.media_cache.pop_front();
        }
        self.media_cache.push_back(input);
    }

    /// Record an incoming primary media packet and retry pending parity packets for recovery.
    pub fn on_media_packet(&mut self, pkt: &RtpTrivialPacket) -> Vec<RtpTrivialPacket> {
        let recovered = self.stage_media_packet(pkt);
        self.commit_all(&recovered);
        recovered
    }

    /// Save a wire primary and reconstruct candidates for a separate reorder
    /// window. Only packets admitted by that window may be committed.
    pub fn stage_media_packet(&mut self, pkt: &RtpTrivialPacket) -> Vec<RtpTrivialPacket> {
        if let Some(expected_ssrc) = self.media_ssrc
            && pkt.header.ssrc != expected_ssrc
        {
            return Vec::new();
        }
        self.cache_media(pkt);
        let mut recovered = Vec::new();
        self.retry_pending(&mut recovered);
        recovered
    }

    /// Unwrap an incoming RFC 2198 `RED` RTP packet.
    ///
    /// Returns `(optional_primary_media_packet, recovered_packets)`.
    pub fn on_red_packet(
        &mut self,
        red_pkt: &RtpTrivialPacket,
        ulpfec_pt: Option<u8>,
    ) -> Result<(Option<RtpTrivialPacket>, Vec<RtpTrivialPacket>), RtpError> {
        let input = PreparedRed::decode(red_pkt, ulpfec_pt)?;
        self.on_prepared_red(input)
    }

    /// Commit a validated input only after checking this receiver's generation
    /// and all cached timestamps. No fallible parsing follows the first write.
    pub fn on_prepared_red(
        &mut self,
        input: PreparedRed,
    ) -> Result<(Option<RtpTrivialPacket>, Vec<RtpTrivialPacket>), RtpError> {
        let (primary, recovered) = self.stage_red(input)?;
        self.commit_all(&recovered);
        Ok((primary, recovered))
    }

    /// Count validated RED protection on receipt. Reconstructed packets can
    /// unlock other groups in this batch without entering durable history.
    pub fn stage_red(
        &mut self,
        input: PreparedRed,
    ) -> Result<(Option<RtpTrivialPacket>, Vec<RtpTrivialPacket>), RtpError> {
        if self.media_ssrc.is_some_and(|ssrc| ssrc != input.ssrc) {
            return Err(RtpError::FecPacket(
                "RED SSRC does not match expected media SSRC",
            ));
        }
        if input
            .primary
            .as_ref()
            .is_some_and(|p| !self.matches_expected_pt(p))
        {
            return Err(RtpError::FecPacket(
                "RED primary payload type does not match media",
            ));
        }
        for p in &input.media {
            if self.matches_expected_pt(p)
                && self.media_cache.iter().any(|cached| {
                    cached.header.sequence_number == p.header.sequence_number
                        && cached.header.timestamp != p.header.timestamp
                })
            {
                return Err(RtpError::FecPacket(
                    "RED timestamp offset inconsistent with cached packet",
                ));
            }
        }

        let mut recovered = input
            .primary
            .as_ref()
            .map(|primary| self.stage_media_packet(primary))
            .unwrap_or_default();
        for (len, parity) in input.parity {
            self.record_parity(len);
            self.stage_ulpfec(input.ssrc, parity, &mut recovered);
        }
        if input.redundant_bytes != 0 {
            self.record_parity(input.redundant_bytes);
        }
        for p in input.media {
            if self.stage_candidate(p, &mut recovered) {
                self.retry_pending(&mut recovered);
            }
        }
        if input.primary.is_none() {
            order_parity_batch(&mut recovered);
        }
        Ok((input.primary, recovered))
    }

    /// Decode and process an RFC 5109 `ULPFEC` payload.
    pub fn on_ulpfec_bytes(
        &mut self,
        media_ssrc: u32,
        bytes: Bytes,
    ) -> Result<Vec<RtpTrivialPacket>, RtpError> {
        let raw_len = bytes.len() as u64;
        let fec = UlpFecPacket::decode_exact(bytes)?;
        self.record_parity(raw_len);
        Ok(self.on_ulpfec_packet(media_ssrc, fec))
    }

    fn record_parity(&mut self, raw_len: u64) {
        self.stats.fec_packets_rx = self.stats.fec_packets_rx.saturating_add(1);
        self.stats.fec_bytes_rx = self.stats.fec_bytes_rx.saturating_add(raw_len);
    }

    pub fn on_ulpfec_packet(
        &mut self,
        media_ssrc: u32,
        fec: UlpFecPacket,
    ) -> Vec<RtpTrivialPacket> {
        let mut recovered = Vec::new();
        self.stage_ulpfec(media_ssrc, fec, &mut recovered);
        order_parity_batch(&mut recovered);
        self.commit_all(&recovered);
        recovered
    }

    fn stage_ulpfec(
        &mut self,
        media_ssrc: u32,
        fec: UlpFecPacket,
        recovered: &mut Vec<RtpTrivialPacket>,
    ) {
        if let Some(expected_ssrc) = self.media_ssrc
            && media_ssrc != expected_ssrc
        {
            return;
        }
        if self.media_ssrc.is_none() {
            self.media_ssrc = Some(media_ssrc);
        }
        let refs = self.protection_group(recovered);
        if let Ok(Some(pkt)) = recover_ulpfec(&fec, media_ssrc, &refs) {
            if self.stage_candidate(pkt, recovered) {
                self.retry_pending(recovered);
            }
            return;
        }
        if self.pending_ulpfec.len() >= MAX_PARITY_WINDOW {
            self.pending_ulpfec.pop_front();
        }
        self.pending_ulpfec.push_back(fec);
    }

    /// Decode and process an RFC 8627 `FlexFEC-03` RTP packet.
    ///
    /// When `allowed_ssrcs` is non-empty, `fec.protected_ssrc` must match one of them.
    pub fn on_flexfec_packet(
        &mut self,
        rtp_pkt: &RtpTrivialPacket,
    ) -> Result<Vec<RtpTrivialPacket>, RtpError> {
        let allowed = self.media_ssrc;
        self.on_flexfec_packet_for(rtp_pkt, allowed.as_slice())
    }

    /// Decode and process an RFC 8627 `FlexFEC-03` RTP packet restricted to `allowed_ssrcs`.
    pub fn on_flexfec_packet_for(
        &mut self,
        rtp_pkt: &RtpTrivialPacket,
        allowed_ssrcs: &[u32],
    ) -> Result<Vec<RtpTrivialPacket>, RtpError> {
        let raw_len = rtp_pkt.encoded_len() as u64;
        let fec = FlexFecPacket::decode_exact(rtp_pkt.payload.clone())?;
        if !allowed_ssrcs.is_empty() && !allowed_ssrcs.contains(&fec.protected_ssrc) {
            return Err(RtpError::FecPacket(
                "FlexFEC protected_ssrc does not match any known media layer",
            ));
        }
        self.on_flexfec_decoded(fec, raw_len)
    }

    /// Process an already-decoded RFC 8627 `FlexFEC-03` packet bound to this receiver's media SSRC.
    pub fn on_flexfec_decoded(
        &mut self,
        fec: FlexFecPacket,
        raw_len: u64,
    ) -> Result<Vec<RtpTrivialPacket>, RtpError> {
        let recovered = self.stage_flexfec(fec, raw_len)?;
        self.commit_all(&recovered);
        Ok(recovered)
    }

    /// A decoded FlexFEC group has its own wire sequence space. The returned
    /// candidates still require admission in the protected media sequence space.
    pub fn stage_flexfec(
        &mut self,
        fec: FlexFecPacket,
        raw_len: u64,
    ) -> Result<Vec<RtpTrivialPacket>, RtpError> {
        if let Some(expected_ssrc) = self.media_ssrc
            && fec.protected_ssrc != expected_ssrc
        {
            return Err(RtpError::FecPacket(
                "FlexFEC protected_ssrc does not match receiver media SSRC",
            ));
        }
        self.record_parity(raw_len);
        if self.media_ssrc.is_none() {
            self.media_ssrc = Some(fec.protected_ssrc);
        }
        let refs: Vec<&RtpTrivialPacket> = self.media_cache.iter().collect();
        if let Ok(Some(pkt)) = recover_flexfec(&fec, &refs) {
            let mut recovered = Vec::new();
            if self.stage_candidate(pkt, &mut recovered) {
                self.retry_pending(&mut recovered);
            }
            order_parity_batch(&mut recovered);
            return Ok(recovered);
        }
        if self.pending_flexfec.len() >= MAX_PARITY_WINDOW {
            self.pending_flexfec.pop_front();
        }
        self.pending_flexfec.push_back(fec);
        Ok(Vec::new())
    }

    fn matches_expected_pt(&self, pkt: &RtpTrivialPacket) -> bool {
        self.expected_media_pt
            .is_none_or(|pt| pkt.header.payload_type() == pt)
    }

    /// Commit one candidate only after the primary reorder window accepted it.
    pub fn commit_recovery(&mut self, pkt: &RtpTrivialPacket) {
        if self.media_ssrc != Some(pkt.header.ssrc)
            || !self.matches_expected_pt(pkt)
            || self.seen_set.contains(&pkt.header.sequence_number)
        {
            return;
        }
        self.cache_media(pkt);
        self.stats.fec_repaired_pkts = self.stats.fec_repaired_pkts.saturating_add(1);
    }

    // Standalone decoders have no downstream reorder window.
    fn commit_all(&mut self, recovered: &[RtpTrivialPacket]) {
        for packet in recovered {
            self.commit_recovery(packet);
        }
    }

    fn protection_group<'a>(
        &'a self,
        recovered: &'a [RtpTrivialPacket],
    ) -> Vec<&'a RtpTrivialPacket> {
        self.media_cache.iter().chain(recovered).collect()
    }

    fn known(&self, seq: u16, recovered: &[RtpTrivialPacket]) -> bool {
        self.seen_set.contains(&seq) || recovered.iter().any(|p| p.header.sequence_number == seq)
    }

    fn stage_candidate(
        &self,
        pkt: RtpTrivialPacket,
        recovered: &mut Vec<RtpTrivialPacket>,
    ) -> bool {
        if !self.matches_expected_pt(&pkt) || self.known(pkt.header.sequence_number, recovered) {
            return false;
        }
        recovered.push(pkt);
        true
    }

    fn retry_pending(&mut self, recovered: &mut Vec<RtpTrivialPacket>) {
        let media_ssrc = self.media_ssrc;
        // Iterate at most twice so newly recovered packets can unlock chained groups.
        for _ in 0..2 {
            let mut progressed = false;
            if let Some(ssrc) = media_ssrc {
                let mut still_ulp = VecDeque::with_capacity(self.pending_ulpfec.len());
                while let Some(fec) = self.pending_ulpfec.pop_front() {
                    let refs = self.protection_group(recovered);
                    match recover_ulpfec(&fec, ssrc, &refs) {
                        Ok(Some(pkt)) => {
                            progressed |= self.stage_candidate(pkt, recovered);
                        }
                        Err(_) => {}
                        Ok(None) => {
                            let all_seen = fec
                                .protected_sequences()
                                .iter()
                                .all(|&s| self.known(s, recovered));
                            if !all_seen {
                                still_ulp.push_back(fec);
                            }
                        }
                    }
                }
                self.pending_ulpfec = still_ulp;
            }
            let mut still_flex = VecDeque::with_capacity(self.pending_flexfec.len());
            while let Some(fec) = self.pending_flexfec.pop_front() {
                let refs = self.protection_group(recovered);
                match recover_flexfec(&fec, &refs) {
                    Ok(Some(pkt)) => {
                        progressed |= self.stage_candidate(pkt, recovered);
                    }
                    Err(_) => {}
                    Ok(None) => {
                        let all_seen = fec
                            .mask
                            .protected_sequences_iter()
                            .all(|s| self.known(s, recovered));
                        if !all_seen {
                            still_flex.push_back(fec);
                        }
                    }
                }
            }
            self.pending_flexfec = still_flex;
            if !progressed {
                break;
            }
        }
    }
}

struct AudioRedHistoryEntry {
    ssrc: u32,
    pt: u8,
    seq: u16,
    timestamp: u32,
    payload: Bytes,
}

/// Outbound RFC 2198 `audio/red` wrapper caching the previous 1–2 audio packets.
pub struct AudioRedSender {
    red_pt: PayloadType,
    mtu: usize,
    depth: usize,
    history: VecDeque<AudioRedHistoryEntry>,
    stats: FecTxStats,
}

impl AudioRedSender {
    pub fn new(red_pt: PayloadType, mtu: usize, depth: usize) -> Self {
        Self {
            red_pt,
            mtu,
            depth: depth.clamp(1, 2),
            history: VecDeque::with_capacity(2),
            stats: FecTxStats::default(),
        }
    }

    #[inline]
    pub fn stats(&self) -> FecTxStats {
        self.stats
    }

    /// Wrap `primary` with cached prior audio packets if within RFC 2198 and MTU budgets.
    pub fn wrap(&mut self, primary: &RtpTrivialPacket) -> Result<RtpTrivialPacket, RtpError> {
        let mut redundant = Vec::new();
        let wire_len = primary.encoded_len();
        let mut est_overhead = 1usize; // terminating F=0 byte
        if wire_len.saturating_add(est_overhead) > self.mtu {
            return Err(RtpError::MTUTooSmall(self.mtu));
        }
        // RED carries timestamp offsets, not sequence numbers. Both endpoints
        // infer the latter by counting backwards, so DTMF or a bare fallback
        // bypassing this sender must break the chain at the first missing slot.
        let mut newer_seq = primary.header.sequence_number;
        let mut newer_offset = 0;
        let mut keep = self.history.len();
        for previous in self.history.iter().rev() {
            let offset = primary.header.timestamp.wrapping_sub(previous.timestamp);
            if previous.ssrc != primary.header.ssrc
                || previous.pt != primary.header.payload_type()
                || previous.seq.wrapping_add(1) != newer_seq
                || offset <= newer_offset
                || offset >= (1 << 14)
            {
                keep = redundant.len();
                break;
            }
            if previous.payload.len() >= (1 << 10) {
                break;
            }
            let next_len = wire_len
                .saturating_add(est_overhead)
                .saturating_add(4)
                .saturating_add(previous.payload.len());
            if next_len > self.mtu {
                break;
            }
            est_overhead += 4 + previous.payload.len();
            redundant.push((previous.pt, offset as u16, previous.payload.as_ref()));
            newer_seq = previous.seq;
            newer_offset = offset;
        }
        // RFC 2198 wire order is oldest-to-newest.
        redundant.reverse();
        let wrapped = wrap_red_packet(primary, self.red_pt, &redundant)?;
        if !redundant.is_empty() {
            self.stats.fec_packets_tx = self.stats.fec_packets_tx.saturating_add(1);
            self.stats.fec_bytes_tx = self.stats.fec_bytes_tx.saturating_add(est_overhead as u64);
        }
        // Commit only after encoding. A failed attempt may be retried at
        // the same sequence number, even if its SSRC or timestamp differed.
        while self.history.len() > keep.min(self.depth - 1) {
            self.history.pop_front();
        }
        self.history.push_back(AudioRedHistoryEntry {
            ssrc: primary.header.ssrc,
            pt: primary.header.payload_type(),
            seq: primary.header.sequence_number,
            timestamp: primary.header.timestamp,
            payload: primary.payload.clone(),
        });
        Ok(wrapped)
    }
}

/// Outbound video parity generator for `FlexFEC-03` or `RED+ULPFEC`.
pub enum VideoFecMode {
    FlexFec {
        payload_type: PayloadType,
        fec_ssrc: u32,
        next_seq: u16,
    },
    RedUlpFec {
        red_pt: PayloadType,
        ulpfec_pt: PayloadType,
    },
}

/// A single access unit owns its incomplete group and any unsent parity.
/// Dropping a cancelled frame releases both without consuming sequence numbers.
pub struct VideoFecFrame {
    codec: RtpVideoCodec,
    source: Option<(u32, u32)>,
    group: Vec<RtpTrivialPacket>,
    deferred: VecDeque<RtpTrivialPacket>,
    bytes: usize,
    ended: bool,
}

impl VideoFecFrame {
    // Bound parity independently of the packetizer's input limits. Even very
    // small groups may not accumulate unbounded headers or payload storage.
    const MAX_REPAIRS: usize = 8192;
    const MAX_BYTES: usize = 8 * 1024 * 1024;

    pub fn new(codec: RtpVideoCodec) -> Self {
        Self {
            codec,
            source: None,
            group: Vec::new(),
            deferred: VecDeque::new(),
            bytes: 0,
            ended: false,
        }
    }

    pub fn has_ready_repairs(&self) -> bool {
        self.ended && !self.deferred.is_empty()
    }

    fn defer(&mut self, repair: RtpTrivialPacket) -> Result<(), RtpError> {
        let bytes = self.bytes.saturating_add(repair.encoded_len());
        if self.deferred.len() >= Self::MAX_REPAIRS || bytes > Self::MAX_BYTES {
            return Err(RtpError::FecPacket(
                "deferred RED access unit exceeds repair budget",
            ));
        }
        self.bytes = bytes;
        self.deferred.push_back(repair);
        Ok(())
    }
}

pub struct VideoFecSender {
    mode: VideoFecMode,
    mutable_ids: Vec<u8>,
    group_size: usize,
    stats: FecTxStats,
}

impl VideoFecSender {
    pub fn new(mode: VideoFecMode, group_size: usize) -> Self {
        Self {
            mode,
            mutable_ids: Vec::new(),
            group_size: group_size.clamp(1, 12),
            stats: FecTxStats::default(),
        }
    }

    pub fn with_mutable_extensions(mut self, ids: Vec<u8>) -> Self {
        self.mutable_ids = ids;
        self
    }

    /// The WebRTC RED receiver takes its FEC inputs from RED packets.
    /// The media block and the parity block each use a single RED header.
    /// FlexFEC uses the original media and a separate repair stream.
    pub fn wrap_media(
        &self,
        primary: &RtpTrivialPacket,
    ) -> Result<Option<RtpTrivialPacket>, RtpError> {
        match self.mode {
            VideoFecMode::RedUlpFec { red_pt, .. } => {
                wrap_red_packet(primary, red_pt, &[]).map(Some)
            }
            VideoFecMode::FlexFec { .. } => Ok(None),
        }
    }

    #[inline]
    pub fn stats(&self) -> FecTxStats {
        self.stats
    }

    /// Protect each group using the actual media sequence numbers. RED uses
    /// the primary sequence space. RFC 6184 §5.8 and RFC 7798 §4.4.3 prohibit
    /// inserting another packet there inside a fragmented NAL. The AU marker
    /// is a safe release boundary, including when a FU crosses a driver turn.
    pub fn on_media_packet(
        &mut self,
        frame: &mut VideoFecFrame,
        pkt: &RtpTrivialPacket,
        alloc_red_seq: impl FnOnce() -> u16,
    ) -> Result<Option<RtpTrivialPacket>, RtpError> {
        let source = (pkt.header.ssrc, pkt.header.timestamp);
        if frame.ended || frame.source.is_some_and(|active| active != source) {
            return Err(RtpError::FecPacket(
                "packet does not belong to the current access unit",
            ));
        }
        let input = protection_input(pkt, &self.mutable_ids)?;
        frame.source = Some(source);
        frame.ended = pkt.header.marker;
        if let Some(first) = frame.group.first()
            && pkt
                .header
                .sequence_number
                .wrapping_sub(first.header.sequence_number)
                >= 48
        {
            frame.group.clear();
        }
        frame.group.push(input);
        if frame.group.len() < self.group_size && !frame.ended {
            return Ok(None);
        }
        let result = self.encode_group(&frame.group);
        frame.group.clear();
        let mut repair = result?;
        if self.is_red_ulpfec() {
            if matches!(frame.codec, RtpVideoCodec::H264 | RtpVideoCodec::H265) {
                frame.defer(repair)?;
                return Ok(None);
            }
            repair.header.sequence_number = alloc_red_seq();
        }
        self.record_repair(&repair);
        Ok(Some(repair))
    }

    /// Called only after the last media packet. Reserve each primary sequence
    /// number once, as the driver takes the packet, not at parity generation.
    pub fn next_repair(
        &mut self,
        frame: &mut VideoFecFrame,
        alloc_red_seq: impl FnOnce() -> u16,
    ) -> Option<RtpTrivialPacket> {
        if !frame.has_ready_repairs() || !self.is_red_ulpfec() {
            return None;
        }
        let mut repair = frame.deferred.pop_front()?;
        frame.bytes -= repair.encoded_len();
        repair.header.sequence_number = alloc_red_seq();
        self.record_repair(&repair);
        Some(repair)
    }

    fn encode_group(&mut self, group: &[RtpTrivialPacket]) -> Result<RtpTrivialPacket, RtpError> {
        let refs: Vec<_> = group.iter().collect();
        let last = group.last().expect("non-empty group");
        match &mut self.mode {
            VideoFecMode::FlexFec {
                payload_type,
                fec_ssrc,
                next_seq,
            } => {
                let fec = generate_flexfec(last.header.ssrc, &refs)?;
                let body = fec.encode_to_bytes()?;
                let seq = *next_seq;
                *next_seq = seq.wrapping_add(1);
                let hdr = RtpHeaderBuilder::new(*payload_type)
                    .sequence_number(seq)
                    .timestamp(last.header.timestamp)
                    .ssrc(*fec_ssrc)
                    .build();
                Ok(RtpTrivialPacket::new(hdr, body))
            }
            VideoFecMode::RedUlpFec { red_pt, ulpfec_pt } => {
                let fec = generate_ulpfec(&refs)?;
                let body = fec.encode_to_bytes()?;
                let hdr = RtpHeaderBuilder::new(*ulpfec_pt)
                    .timestamp(last.header.timestamp)
                    .ssrc(last.header.ssrc)
                    .build();
                let ulp_pkt = RtpTrivialPacket::new(hdr, body);
                wrap_red_packet(&ulp_pkt, *red_pt, &[])
            }
        }
    }

    fn record_repair(&mut self, repair: &RtpTrivialPacket) {
        self.stats.fec_packets_tx = self.stats.fec_packets_tx.saturating_add(1);
        self.stats.fec_bytes_tx = self
            .stats
            .fec_bytes_tx
            .saturating_add(repair.encoded_len() as u64);
    }

    pub fn is_red_ulpfec(&self) -> bool {
        matches!(self.mode, VideoFecMode::RedUlpFec { .. })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk(ssrc: u32, pt: u8, seq: u16, ts: u32, marker: bool, data: &[u8]) -> RtpTrivialPacket {
        let hdr = RtpHeaderBuilder::new(PayloadType::try_from(pt).unwrap())
            .ssrc(ssrc)
            .sequence_number(seq)
            .timestamp(ts)
            .marker(marker)
            .build();
        RtpTrivialPacket::new(hdr, Bytes::copy_from_slice(data))
    }

    #[test]
    fn red_orders_repairs_around_one_authoritative_primary_across_wrap() {
        let packet = |seq| mk(7, 96, seq, 42, false, b"input");
        let repairs = vec![
            packet(2),
            packet(65535),
            packet(0),
            packet(65534),
            packet(1),
        ];
        let order: Vec<_> = ordered_with_primary(packet(0), repairs)
            .map(|(primary, p)| (primary, p.header.sequence_number))
            .collect();
        assert_eq!(
            order,
            [
                (false, 65534),
                (false, 65535),
                (true, 0),
                (false, 1),
                (false, 2)
            ]
        );
    }

    #[test]
    fn fec_staged_chain_only_commits_admitted_candidates() {
        let mut rx = FecReceiver::new(Some(7)).with_media_pt(96);
        let first = mk(7, 96, u16::MAX, 0, true, b"first");
        let next = mk(7, 96, 0, 90, true, b"next");
        let third = mk(7, 96, 1, 180, true, b"third");
        // A pending group can use a candidate from the same batch before
        // the caller has had a chance to check either sequence position.
        for group in [[&next, &third], [&first, &next]] {
            let fec = generate_flexfec(7, &group).unwrap();
            assert!(rx.stage_flexfec(fec, 42).unwrap().is_empty());
        }
        let recovered = rx.stage_media_packet(&first);
        assert_eq!(recovered.len(), 2);
        assert_eq!(recovered[0].header.sequence_number, 0);
        assert_eq!(recovered[0].payload, next.payload);
        assert_eq!(recovered[1].header.sequence_number, 1);
        assert_eq!(recovered[1].payload, third.payload);
        assert_eq!(rx.stats().fec_packets_rx, 2);
        assert_eq!(rx.stats().fec_repaired_pkts, 0);
        assert_eq!(rx.media_cache.len(), 1);
        rx.commit_recovery(&third);
        rx.commit_recovery(&third);
        assert_eq!(rx.stats().fec_repaired_pkts, 1);
        assert!(!rx.seen_set.contains(&0));
        // Rejecting a candidate must not make a later admissible copy a duplicate.
        let retry = generate_flexfec(7, &[&next]).unwrap();
        let retried = rx.stage_flexfec(retry, 42).unwrap();
        assert_eq!(retried.len(), 1);
        assert_eq!(retried[0].header.sequence_number, 0);
        assert_eq!(retried[0].payload, next.payload);
        rx.set_media_ssrc(8);
        rx.commit_recovery(&third);
        assert!(rx.media_cache.is_empty());
        assert_eq!(rx.stats().fec_repaired_pkts, 1);
    }

    #[test]
    fn deferred_parity_only_keeps_distinct_bounded_markers_for_this_source() {
        use rtp_formats::header::{ONE_BYTE_EXTENSION_PROFILE, RtpHeaderExtension};
        let mut rx = FecReceiver::new(Some(3));
        let ext = RtpHeaderExtension::try_new(
            ONE_BYTE_EXTENSION_PROFILE,
            Bytes::from_static(&[0x10, b'v', 0, 0]),
        )
        .unwrap();
        for seq in 0..=MAX_PARITY_WINDOW as u16 {
            let mut pkt = mk(3, 116, seq, 11, false, b"parity");
            pkt.header.set_extension(ext.clone());
            rx.defer_parity(pkt);
        }
        rx.defer_parity(mk(3, 116, 1, 11, false, b"duplicate"));
        rx.defer_parity(mk(4, 116, 33, 11, false, b"other"));
        rx.set_media_ssrc(3);
        let markers: Vec<_> = rx.take_deferred_parity().collect();
        assert_eq!(markers.len(), MAX_PARITY_WINDOW);
        for (i, p) in markers.into_iter().enumerate() {
            assert_eq!(usize::from(p.header.sequence_number), i + 1);
            assert!(p.is_padding_only());
            assert!(p.header.extension().is_none());
        }
        assert!(rx.take_deferred_parity().next().is_none());
        rx.defer_parity(mk(3, 116, 33, 11, false, b"late"));
        rx.set_media_ssrc(4);
        assert!(rx.take_deferred_parity().next().is_none());
    }

    #[test]
    fn switching_ssrc_cannot_apply_old_parity_or_suppress_reused_sequences() {
        let mut rx = FecReceiver::new(Some(7)).with_media_pt(96);
        let old0 = mk(7, 96, 0, 50, false, b"old0");
        let old1 = mk(7, 96, 1, 50, true, b"old1");
        let old_fec = generate_ulpfec(&[&old0, &old1]).unwrap();
        assert!(rx.on_ulpfec_packet(7, old_fec).is_empty());
        assert!(
            rx.on_media_packet(&mk(7, 96, 2, 80, false, b"old2"))
                .is_empty()
        );
        rx.set_media_ssrc(8);
        let new0 = mk(8, 96, 0, 50, false, b"new0");
        let new2 = mk(8, 96, 2, 80, true, b"new2");
        assert!(rx.on_media_packet(&new0).is_empty());
        let new_fec = generate_ulpfec(&[&new0, &new2]).unwrap();
        let recovered = rx.on_ulpfec_packet(8, new_fec);
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].payload.as_ref(), b"new2");
        assert_eq!(recovered[0].header.ssrc, 8);
    }

    #[test]
    fn red_video_rejects_nested_wrong_or_empty_primary_before_learning_the_source() {
        let mut rx = FecReceiver::default().with_media_pt(96);
        for payload in [&[116, 96, 1][..], &[97, 1], &[96], &[117], &[117, 0]] {
            let bad = mk(10, 116, 9, 123, true, payload);
            assert!(rx.on_red_packet(&bad, Some(117)).is_err());
            assert!(rx.media_ssrc.is_none());
            assert!(rx.seen_set.is_empty());
            assert!(rx.media_cache.is_empty());
            assert_eq!(rx.stats(), FecRxStats::default());
        }
        let good = mk(11, 116, 9, 123, true, &[96, 1]);
        let (primary, recovered) = rx.on_red_packet(&good, Some(117)).unwrap();
        assert_eq!(primary.unwrap().header.ssrc, 11);
        assert!(recovered.is_empty());
    }

    #[test]
    fn red_ulpfec_wire_vector_normalizes_only_mutable_extension_values() {
        use rtp_formats::header::{ONE_BYTE_EXTENSION_PROFILE, RtpHeaderExtension};
        use wire_codec::WireEncode;
        let mut tx = VideoFecSender::new(
            VideoFecMode::RedUlpFec {
                red_pt: PayloadType::try_from(116).unwrap(),
                ulpfec_pt: PayloadType::try_from(117).unwrap(),
            },
            2,
        )
        .with_mutable_extensions(vec![3, 5]);
        let mut frame = VideoFecFrame::new(RtpVideoCodec::H264);
        let mut first = mk(7, 96, 65535, 123, false, b"ab").with_padding(2);
        let values = Bytes::from_static(&[0x10, b'v', 0x32, 1, 2, 3, 0x51, 4, 5, 0, 0, 0]);
        first.header.set_extension(
            RtpHeaderExtension::try_new(ONE_BYTE_EXTENSION_PROFILE, values.clone()).unwrap(),
        );
        let last = mk(7, 96, 0, 123, true, b"wxyz").with_padding(0);
        for p in [&first, &last] {
            assert!(
                tx.on_media_packet(&mut frame, p, || unreachable!())
                    .unwrap()
                    .is_none()
            );
        }
        let red = tx.wrap_media(&first).unwrap().unwrap();
        assert_eq!(red.header.extension().unwrap().bytes(), &values);
        assert_eq!(red.padding_len(), 2);
        assert_eq!(red.payload.as_ref(), &[96, b'a', b'b']);
        let repair = tx.next_repair(&mut frame, || 1).unwrap();
        // Independently XOR the 20 post-fixed-header bytes with "wxyz".
        // The BEDE header's first four bytes become c9 a6 79 79. MID, the
        // extension layout, payload and padding trailer survive verbatim.
        let vector = [
            117, 0x30, 0x80, 0xff, 0xff, 0, 0, 0, 0, 0, 16, 0, 20, 0xc0, 0, 0xc9, 0xa6, 0x79, 0x79,
            0x10, b'v', 0x32, 0, 0, 0, 0x51, 0, 0, 0, 0, 0, b'a', b'b', 0, 2,
        ];
        assert_eq!(repair.payload.as_ref(), &vector);
        let mut rx = FecReceiver::new(Some(7))
            .with_media_pt(96)
            .with_mutable_extensions(vec![3, 5]);
        let (primary, recovered) = rx.on_red_packet(&red, Some(117)).unwrap();
        assert_eq!(
            primary.unwrap().header.extension().unwrap().bytes(),
            &values
        );
        assert!(recovered.is_empty());
        let (primary, recovered) = rx.on_red_packet(&repair, Some(117)).unwrap();
        assert!(primary.is_none());
        assert_eq!(recovered.len(), 1);
        assert_eq!(
            recovered[0].encode_to_bytes().unwrap(),
            last.encode_to_bytes().unwrap()
        );
    }

    #[test]
    fn audio_red_662_dtmf_gap_cannot_turn_old_audio_into_a_synthetic_packet() {
        let mut tx = AudioRedSender::new(PayloadType::try_from(63).unwrap(), 1200, 2);
        let mut rx = FecReceiver::new(Some(7)).with_media_pt(111);
        tx.wrap(&mk(7, 111, 10, 48_000, false, b"before")).unwrap();
        // WHIP and WHEP send telephone-event 11..=13 outside AudioRedSender.
        let next = tx.wrap(&mk(7, 111, 14, 51_840, false, b"after")).unwrap();
        let (primary, recovered) = rx.on_red_packet(&next, None).unwrap();
        assert_eq!(primary.unwrap().header.sequence_number, 14);
        assert!(recovered.is_empty(), "sequence 13 was DTMF, not Opus 10");
        assert_eq!(tx.stats().fec_packets_tx, 0);

        // With depth two, the older discontinuity remains a boundary even
        // after the most recent pair of media packets is consecutive again.
        let last = tx.wrap(&mk(7, 111, 15, 52_800, false, b"last")).unwrap();
        let blocks = unwrap_red_packet(&last).unwrap().1;
        assert_eq!(blocks, [(111, 960, Bytes::from_static(b"after"))]);
        assert_eq!(tx.stats().fec_packets_tx, 1);
    }

    #[test]
    fn audio_red_662_failed_wrap_allows_retry_but_not_repair_across_bare_fallback() {
        let previous = mk(7, 111, 10, 0, false, b"10");
        let too_large = mk(7, 111, 11, 960, false, b"bare").with_padding(16);
        let mtu = too_large.encoded_len();
        for retry in [true, false] {
            let mut tx = AudioRedSender::new(PayloadType::try_from(63).unwrap(), mtu, 2);
            tx.wrap(&previous).unwrap();
            assert!(matches!(tx.wrap(&too_large), Err(RtpError::MTUTooSmall(_))));
            assert_eq!(tx.stats().fec_bytes_tx, 0);
            // Retrying 11 still has access to 10. Sending 11 bare and then
            // wrapping 12 must never relabel 10 as the missing 11.
            let seq = if retry { 11 } else { 12 };
            let ts = if retry { 960 } else { 1920 };
            let packet = mk(7, 111, seq, ts, false, b"ok").with_padding(11);
            let wrapped = tx.wrap(&packet).unwrap();
            assert_eq!(wrapped.padding_len(), 11);
            let (primary, blocks) = unwrap_red_packet(&wrapped).unwrap();
            assert_eq!(primary.header.sequence_number, seq);
            if retry {
                assert_eq!(wrapped.encoded_len(), mtu);
                assert_eq!(blocks, [(111, 960, previous.payload.clone())]);
            } else {
                assert!(blocks.is_empty());
                assert_eq!(wrapped.encoded_len(), packet.encoded_len() + 1);
                assert_eq!(tx.stats().fec_bytes_tx, 0);
            }
        }
    }

    #[test]
    fn audio_red_662_restarts_at_source_pt_sequence_or_timestamp_breaks() {
        for (ssrc, pt, seq, ts) in [
            (8, 111, 11, 1960), // SSRC changed
            (7, 112, 11, 1960), // media PT changed
            (7, 111, 10, 1000), // duplicate
            (7, 111, 9, 1960),  // backwards sequence
            (7, 111, 11, 1000), // same sampling instant
            (7, 111, 11, 900),  // backwards timestamp
        ] {
            let mut tx = AudioRedSender::new(PayloadType::try_from(63).unwrap(), 1200, 2);
            tx.wrap(&mk(7, 111, 10, 1000, false, b"old")).unwrap();
            let restart = tx.wrap(&mk(ssrc, pt, seq, ts, false, b"new")).unwrap();
            assert!(
                unwrap_red_packet(&restart).unwrap().1.is_empty(),
                "ssrc={ssrc} pt={pt} seq={seq} ts={ts}"
            );
            let next = tx
                .wrap(&mk(ssrc, pt, seq + 1, ts + 960, false, b"next"))
                .unwrap();
            assert_eq!(
                unwrap_red_packet(&next).unwrap().1,
                [(pt, 960, Bytes::from_static(b"new"))]
            );
        }
    }

    #[test]
    fn audio_red_662_sequence_and_timestamp_rollover_keep_both_precursors() {
        let mut tx = AudioRedSender::new(PayloadType::try_from(63).unwrap(), 1200, 2);
        let first = mk(7, 111, u16::MAX - 1, u32::MAX - 1919, false, b"one");
        let second = mk(7, 111, u16::MAX, u32::MAX - 959, false, b"two");
        tx.wrap(&first).unwrap();
        tx.wrap(&second).unwrap();
        let wire = tx.wrap(&mk(7, 111, 0, 0, false, b"three")).unwrap();
        let mut rx = FecReceiver::new(Some(7)).with_media_pt(111);
        let (primary, recovered) = rx.on_red_packet(&wire, None).unwrap();
        assert_eq!(primary.unwrap().header.sequence_number, 0);
        assert_eq!(recovered.len(), 2);
        for (actual, expected) in recovered.iter().zip([&first, &second]) {
            assert_eq!(
                actual.header.sequence_number,
                expected.header.sequence_number
            );
            assert_eq!(actual.header.timestamp, expected.header.timestamp);
            assert_eq!(actual.payload, expected.payload);
        }
    }

    #[test]
    fn audio_red_charges_explicit_padding_before_changing_history() {
        let red_pt = PayloadType::try_from(63).unwrap();
        for pad in 1..=3 {
            let p = mk(7, 111, 0, 0, false, b"data").with_padding(pad);
            let minimum = p.encoded_len() + 1;
            let mut short = AudioRedSender::new(red_pt, minimum - 1, 1);
            assert!(matches!(short.wrap(&p), Err(RtpError::MTUTooSmall(_))));
            assert!(short.history.is_empty());
            let mut exact = AudioRedSender::new(red_pt, minimum, 1);
            let wrapped = exact.wrap(&p).unwrap();
            assert_eq!(wrapped.encoded_len(), minimum);
            assert_eq!(wrapped.padding_len(), pad);
            let next = mk(7, 111, 1, 960, false, b"next").with_padding(pad);
            let mut one_short = AudioRedSender::new(red_pt, minimum + 4 + p.payload.len() - 1, 1);
            one_short.wrap(&p).unwrap();
            let wrapped = one_short.wrap(&next).unwrap();
            assert!(unwrap_red_packet(&wrapped).unwrap().1.is_empty());
        }
    }

    #[test]
    fn audio_red_sender_and_receiver_recover_dropped_packet() {
        let mut tx = AudioRedSender::new(PayloadType::try_from(63).unwrap(), 1200, 1);
        let mut rx = FecReceiver::new(Some(0x1111));
        let p0 = mk(0x1111, 111, 10, 48_000, false, b"frame0");
        let p1 = mk(0x1111, 111, 11, 48_960, false, b"frame1");
        let _w0 = tx.wrap(&p0).unwrap();
        let w1 = tx.wrap(&p1).unwrap();
        assert_eq!(tx.stats().fec_packets_tx, 1);

        // Drop w0; w1 arrives and recovers p0!
        let (prim, rec) = rx.on_red_packet(&w1, None).unwrap();
        assert_eq!(prim.unwrap().header.sequence_number, 11);
        assert_eq!(rec.len(), 1);
        assert_eq!(rec[0].header.sequence_number, 10);
        assert_eq!(rec[0].header.timestamp, 48_000);
        assert_eq!(rec[0].payload.as_ref(), b"frame0");
        assert_eq!(rx.stats().fec_repaired_pkts, 1);
    }

    #[test]
    fn video_flexfec_sender_and_receiver_recover_late_arrival_out_of_order() {
        let mut tx = VideoFecSender::new(
            VideoFecMode::FlexFec {
                payload_type: PayloadType::try_from(118).unwrap(),
                fec_ssrc: 0x2222,
                next_seq: 1,
            },
            3,
        );
        let mut rx = FecReceiver::new(Some(0x1111));
        let mut frame = VideoFecFrame::new(RtpVideoCodec::Vp8);
        let p0 = mk(0x1111, 96, 100, 90_000, false, b"pkt-0");
        let p1 = mk(0x1111, 96, 101, 90_000, false, b"pkt-1-lost");
        let p2 = mk(0x1111, 96, 102, 90_000, true, b"pkt-2");
        assert!(
            tx.on_media_packet(&mut frame, &p0, || unreachable!())
                .unwrap()
                .is_none()
        );
        assert!(
            tx.on_media_packet(&mut frame, &p1, || unreachable!())
                .unwrap()
                .is_none()
        );
        let fec = tx
            .on_media_packet(&mut frame, &p2, || unreachable!())
            .unwrap()
            .unwrap();
        assert_eq!(tx.stats().fec_packets_tx, 1);

        // Receive p0, then FEC arrives before p2 -> queued, then p2 unlocks p1!
        assert!(rx.on_media_packet(&p0).is_empty());
        assert!(rx.on_flexfec_packet(&fec).unwrap().is_empty());
        let rec = rx.on_media_packet(&p2);
        assert_eq!(rec.len(), 1);
        assert_eq!(rec[0].header.sequence_number, 101);
        assert_eq!(rec[0].payload.as_ref(), b"pkt-1-lost");
        assert_eq!(rx.stats().fec_repaired_pkts, 1);
    }

    #[test]
    fn red_h26x_reserves_only_drained_repairs_across_wrap_and_cancellation() {
        use wire_codec::WireEncode;
        let mut sender = VideoFecSender::new(
            VideoFecMode::RedUlpFec {
                red_pt: PayloadType::try_from(116).unwrap(),
                ulpfec_pt: PayloadType::try_from(117).unwrap(),
            },
            2,
        );
        let mut next = u16::MAX - 7;
        let mut alloc = || {
            let seq = next;
            next = next.wrapping_add(1);
            seq
        };
        // Cancel one full and one partial group without emitting parity.
        let mut abandoned = VideoFecFrame::new(RtpVideoCodec::H264);
        for _ in 0..3 {
            let p = mk(99, 96, alloc(), 100, false, b"old");
            assert!(
                sender
                    .on_media_packet(&mut abandoned, &p, || unreachable!())
                    .unwrap()
                    .is_none()
            );
        }
        assert!(
            sender
                .next_repair(&mut abandoned, || unreachable!())
                .is_none()
        );
        assert_eq!(abandoned.deferred.len(), 1);
        drop(abandoned);
        let mut frame = VideoFecFrame::new(RtpVideoCodec::H265);
        let mut media = Vec::new();
        for i in 0..5u16 {
            let pkt = mk(99, 96, alloc(), 200, i == 4, b"new");
            assert_eq!(pkt.header.sequence_number, u16::MAX - 4 + i);
            assert!(
                sender
                    .on_media_packet(&mut frame, &pkt, || unreachable!())
                    .unwrap()
                    .is_none()
            );
            assert_eq!(frame.has_ready_repairs(), i == 4);
            media.push(pkt);
        }
        assert_eq!(sender.stats().fec_packets_tx, 0);
        assert!(
            sender
                .on_media_packet(&mut frame, &media[0], || unreachable!())
                .is_err()
        );
        let mut rx = FecReceiver::new(Some(99)).with_media_pt(96);
        for packet in media.iter().skip(1).step_by(2) {
            assert!(rx.on_media_packet(packet).is_empty());
        }
        for seq in 0..3 {
            let repair = sender.next_repair(&mut frame, &mut alloc).unwrap();
            assert_eq!(repair.header.sequence_number, seq);
            assert_eq!(repair.header.timestamp, 200);
            let (primary, recovered) = rx.on_red_packet(&repair, Some(117)).unwrap();
            assert!(primary.is_none());
            assert_eq!(recovered.len(), 1);
            assert_eq!(
                recovered[0].encode_to_bytes().unwrap(),
                media[usize::from(seq) * 2].encode_to_bytes().unwrap()
            );
        }
        assert!(sender.next_repair(&mut frame, || unreachable!()).is_none());
        assert_eq!(frame.bytes, 0);
        assert_eq!(sender.stats().fec_packets_tx, 3);
        assert_eq!(alloc(), 3);
    }

    #[test]
    fn deferred_red_capacity_rejects_before_mutating_the_pending_prefix() {
        let mut frame = VideoFecFrame::new(RtpVideoCodec::H264);
        let packet = mk(99, 116, 1, 100, false, b"parity");
        frame.bytes = VideoFecFrame::MAX_BYTES - packet.encoded_len();
        frame.defer(packet.clone()).unwrap();
        assert!(frame.defer(packet.clone()).is_err());
        assert_eq!(frame.deferred.len(), 1);
        assert_eq!(frame.bytes, VideoFecFrame::MAX_BYTES);
        let mut frame = VideoFecFrame::new(RtpVideoCodec::H265);
        for _ in 0..VideoFecFrame::MAX_REPAIRS {
            frame.defer(packet.clone()).unwrap();
        }
        assert!(frame.defer(packet).is_err());
        assert_eq!(frame.deferred.len(), VideoFecFrame::MAX_REPAIRS);
    }

    #[test]
    fn red_ulpfec_uses_caller_sequence_allocator_and_recovers_only_matching_pt() {
        let mut next_seq = 50u16;
        let mut alloc = || {
            let s = next_seq;
            next_seq = next_seq.wrapping_add(1);
            s
        };
        let mut tx = VideoFecSender::new(
            VideoFecMode::RedUlpFec {
                red_pt: PayloadType::try_from(116).unwrap(),
                ulpfec_pt: PayloadType::try_from(117).unwrap(),
            },
            2,
        );
        let mut frame = VideoFecFrame::new(RtpVideoCodec::Vp8);
        let p0 = mk(0x1111, 96, alloc(), 90_000, false, b"first");
        let p1 = mk(0x1111, 96, alloc(), 90_000, true, b"second");
        assert!(
            tx.on_media_packet(&mut frame, &p0, &mut alloc)
                .unwrap()
                .is_none()
        );
        let repair = tx
            .on_media_packet(&mut frame, &p1, &mut alloc)
            .unwrap()
            .unwrap();
        assert_eq!(repair.header.sequence_number, 52);
        let p2 = mk(0x1111, 96, alloc(), 93_000, true, b"third");
        assert_eq!(p2.header.sequence_number, 53);

        // Wrong expected PT drops recovered packet.
        let mut rx_wrong_pt = FecReceiver::new(Some(0x1111)).with_media_pt(97);
        assert!(rx_wrong_pt.on_media_packet(&p0).is_empty());
        let (_, rec) = rx_wrong_pt.on_red_packet(&repair, Some(117)).unwrap();
        assert!(rec.is_empty());

        // Matching expected PT recovers p1.
        let mut rx_ok = FecReceiver::new(Some(0x1111)).with_media_pt(96);
        assert!(rx_ok.on_media_packet(&p0).is_empty());
        let (_, rec) = rx_ok.on_red_packet(&repair, Some(117)).unwrap();
        assert_eq!(rec.len(), 1);
        assert_eq!(rec[0].header.sequence_number, 51);
        assert_eq!(rec[0].payload.as_ref(), b"second");
    }

    #[test]
    fn audio_red_sender_stops_at_first_mtu_hole() {
        let mut tx = AudioRedSender::new(PayloadType::try_from(63).unwrap(), 59, 2);
        let p0 = mk(0x1111, 111, 1, 0, false, b"tiny");
        let p1 = mk(0x1111, 111, 2, 960, false, &[0xAA; 40]); // 12+1+4+40+3 = 60 > 59
        let p2 = mk(0x1111, 111, 3, 1920, false, b"cur");
        let _ = tx.wrap(&p0).unwrap();
        let _ = tx.wrap(&p1).unwrap();
        let w2 = tx.wrap(&p2).unwrap();
        let mut rx = FecReceiver::new(Some(0x1111)).with_media_pt(111);
        let (prim, rec) = rx.on_red_packet(&w2, None).unwrap();
        assert_eq!(prim.unwrap().header.sequence_number, 3);
        // Must NOT skip p1 and attach p0 as distance 1!
        assert!(rec.is_empty());
    }

    #[test]
    fn flexfec_rejects_unknown_protected_ssrc() {
        let mut tx = VideoFecSender::new(
            VideoFecMode::FlexFec {
                payload_type: PayloadType::try_from(118).unwrap(),
                fec_ssrc: 0x2222,
                next_seq: 1,
            },
            2,
        );
        let mut frame = VideoFecFrame::new(RtpVideoCodec::Vp8);
        let p0 = mk(0x9999, 96, 1, 90_000, false, b"a");
        let p1 = mk(0x9999, 96, 2, 90_000, true, b"b");
        let _ = tx
            .on_media_packet(&mut frame, &p0, || unreachable!())
            .unwrap();
        let fec = tx
            .on_media_packet(&mut frame, &p1, || unreachable!())
            .unwrap()
            .unwrap();
        let mut rx = FecReceiver::new(Some(0x1111)).with_media_pt(96);
        assert!(rx.on_flexfec_packet(&fec).is_err());
    }

    #[test]
    fn red_filters_ulpfec_before_distance_and_checks_ts_offset_consistency() {
        let mut rx = FecReceiver::new(Some(0x1111)).with_media_pt(96);
        let p0 = mk(0x1111, 96, 10, 90_000, false, b"m0");
        let p1 = mk(0x1111, 96, 11, 93_000, false, b"m1");
        let fec = generate_ulpfec(&[&p0, &p1])
            .unwrap()
            .encode_to_bytes()
            .unwrap();
        let red_payload = rtp_formats::codec::red::RedPacket::encode_blocks(
            &[(96, 3_000, b"m0"), (117, 0, &fec)],
            96,
            b"m1",
        )
        .unwrap();
        let red_pkt = mk(0x1111, 116, 11, 93_000, false, &red_payload);
        let (prim, rec) = rx.on_red_packet(&red_pkt, Some(117)).unwrap();
        assert_eq!(prim.unwrap().header.sequence_number, 11);
        assert_eq!(rec.len(), 1);
        // Because ULPFEC block (117) is excluded before distance calculation, m0 maps to seq 10 (not 9).
        assert_eq!(rec[0].header.sequence_number, 10);
        assert_eq!(rec[0].header.timestamp, 90_000);

        // Inconsistent ts_offset for cached seq 10 must be rejected.
        let bad_payload =
            rtp_formats::codec::red::RedPacket::encode_blocks(&[(96, 1_000, b"m0")], 96, b"m1")
                .unwrap();
        let bad_pkt = mk(0x1111, 116, 11, 93_000, false, &bad_payload);
        assert!(rx.on_red_packet(&bad_pkt, Some(117)).is_err());
    }

    #[test]
    fn fec_receiver_isolates_ssrc_and_distinguishes_parity_vs_repaired_stats() {
        let mut rx = FecReceiver::new(Some(0x1111)).with_media_pt(96);
        let a0 = mk(0x1111, 96, 10, 90_000, false, b"a0");
        let a1 = mk(0x1111, 96, 11, 90_000, true, b"a1");
        let b0 = mk(0x2222, 96, 10, 12_000, false, b"b0");
        let b_red_payload =
            rtp_formats::codec::red::RedPacket::encode_blocks(&[(96, 3_000, b"b0")], 96, b"b1")
                .unwrap();
        let b_red = mk(0x2222, 116, 11, 15_000, false, &b_red_payload);

        assert!(rx.on_media_packet(&b0).is_empty());
        assert!(rx.on_red_packet(&b_red, None).is_err());
        assert!(rx.on_media_packet(&a0).is_empty());
        let fec_a = generate_flexfec(0x1111, &[&a0, &a1]).unwrap();
        let rec = rx.on_flexfec_decoded(fec_a, 42).unwrap();
        assert_eq!(rec.len(), 1);
        assert_eq!(rec[0].header.ssrc, 0x1111);
        assert_eq!(rec[0].payload.as_ref(), b"a1");
        assert_eq!(rx.stats().fec_packets_rx, 1);
        assert_eq!(rx.stats().fec_bytes_rx, 42);
        assert_eq!(rx.stats().fec_repaired_pkts, 1);

        // Audio RED carrying 2 redundant blocks counts 1 parity packet when repairing 2 packets.
        let mut arx = FecReceiver::new(Some(0x3333)).with_media_pt(111);
        let red_payload = rtp_formats::codec::red::RedPacket::encode_blocks(
            &[(111, 1920, b"f0"), (111, 960, b"f1")],
            111,
            b"f2",
        )
        .unwrap();
        let red_pkt = mk(0x3333, 63, 12, 49_920, false, &red_payload);
        let (_, rec_audio) = arx.on_red_packet(&red_pkt, None).unwrap();
        assert_eq!(rec_audio.len(), 2);
        assert_eq!(arx.stats().fec_packets_rx, 1);
        assert_eq!(arx.stats().fec_repaired_pkts, 2);
    }
}
