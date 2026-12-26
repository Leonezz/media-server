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
};
use wire_codec::WireDecode;

const MAX_MEDIA_CACHE: usize = 128;
const MAX_PARITY_WINDOW: usize = 32;
const MAX_SEEN_SEQS: usize = 128;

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

/// Bounded Sans-I/O FEC receiver handling RFC 2198 `RED`, RFC 5109 `ULPFEC`, and RFC 8627 `FlexFEC-03`.
pub struct FecReceiver {
    media_ssrc: Option<u32>,
    expected_media_pt: Option<u8>,
    media_cache: VecDeque<RtpTrivialPacket>,
    pending_ulpfec: VecDeque<UlpFecPacket>,
    pending_flexfec: VecDeque<FlexFecPacket>,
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
            media_cache: VecDeque::with_capacity(MAX_MEDIA_CACHE),
            pending_ulpfec: VecDeque::with_capacity(MAX_PARITY_WINDOW),
            pending_flexfec: VecDeque::with_capacity(MAX_PARITY_WINDOW),
            seen_order: VecDeque::with_capacity(MAX_SEEN_SEQS),
            seen_set: HashSet::with_capacity(MAX_SEEN_SEQS),
            stats: FecRxStats::default(),
        }
    }

    /// Constrain recovered packets to the negotiated primary media payload type.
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
        self.media_ssrc = Some(ssrc);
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
        if self.media_cache.len() >= MAX_MEDIA_CACHE {
            self.media_cache.pop_front();
        }
        self.media_cache.push_back(pkt.clone());
    }

    /// Record an incoming primary media packet and retry pending parity packets for recovery.
    pub fn on_media_packet(&mut self, pkt: &RtpTrivialPacket) -> Vec<RtpTrivialPacket> {
        if let Some(expected_ssrc) = self.media_ssrc
            && pkt.header.ssrc != expected_ssrc
        {
            return Vec::new();
        }
        self.cache_media(pkt);
        self.retry_pending()
    }

    /// Unwrap an incoming RFC 2198 `RED` RTP packet.
    ///
    /// Returns `(optional_primary_media_packet, recovered_packets)`.
    pub fn on_red_packet(
        &mut self,
        red_pkt: &RtpTrivialPacket,
        ulpfec_pt: Option<u8>,
    ) -> Result<(Option<RtpTrivialPacket>, Vec<RtpTrivialPacket>), RtpError> {
        if let Some(expected_ssrc) = self.media_ssrc
            && red_pkt.header.ssrc != expected_ssrc
        {
            return Err(RtpError::FecPacket(
                "RED SSRC does not match expected media SSRC",
            ));
        }
        let (primary, redundant) = unwrap_red_packet(red_pkt)?;
        let mut recovered = Vec::new();
        let primary_pt = primary.header.payload_type();
        let media_ssrc = primary.header.ssrc;
        if self.media_ssrc.is_none() {
            self.media_ssrc = Some(media_ssrc);
        }

        let primary_media = if ulpfec_pt == Some(primary_pt) {
            recovered.extend(self.on_ulpfec_bytes(media_ssrc, primary.payload)?);
            None
        } else {
            recovered.extend(self.on_media_packet(&primary));
            Some(primary)
        };

        // Separate ULPFEC parity blocks before computing media sequence distances.
        let mut media_blocks = Vec::with_capacity(redundant.len());
        for (block_pt, ts_offset, payload) in redundant {
            if ulpfec_pt == Some(block_pt) {
                recovered.extend(self.on_ulpfec_bytes(media_ssrc, payload)?);
            } else {
                media_blocks.push((block_pt, ts_offset, payload));
            }
        }
        if !media_blocks.is_empty() {
            let red_bytes: u64 = media_blocks
                .iter()
                .map(|(_, _, p)| 4u64.saturating_add(p.len() as u64))
                .sum();
            self.stats.fec_packets_rx = self.stats.fec_packets_rx.saturating_add(1);
            self.stats.fec_bytes_rx = self.stats.fec_bytes_rx.saturating_add(red_bytes);
        }
        // Reconstruct any missing redundant media blocks in reverse distance order.
        let red_len = media_blocks.len();
        let mut prev_ts_offset: Option<u16> = None;
        for (idx, (block_pt, ts_offset, payload)) in media_blocks.into_iter().enumerate() {
            if let Some(prev) = prev_ts_offset
                && ts_offset > prev
            {
                return Err(RtpError::FecPacket(
                    "RED redundant block timestamp offsets must decrease",
                ));
            }
            prev_ts_offset = Some(ts_offset);
            if let Some(expected_pt) = self.expected_media_pt
                && block_pt != expected_pt
            {
                continue;
            }
            let dist = (red_len - idx) as u16;
            let seq = red_pkt.header.sequence_number.wrapping_sub(dist);
            let expected_ts = red_pkt.header.timestamp.wrapping_sub(u32::from(ts_offset));
            if let Some(existing) = self
                .media_cache
                .iter()
                .find(|p| p.header.ssrc == media_ssrc && p.header.sequence_number == seq)
            {
                if existing.header.timestamp != expected_ts {
                    return Err(RtpError::FecPacket(
                        "RED timestamp offset inconsistent with cached packet",
                    ));
                }
                continue;
            }
            if self.seen_set.contains(&seq) {
                continue;
            }
            let Ok(pt) = PayloadType::try_from(block_pt) else {
                continue;
            };
            let hdr = RtpHeaderBuilder::new(pt)
                .sequence_number(seq)
                .timestamp(expected_ts)
                .ssrc(media_ssrc)
                .build();
            let rec_pkt = RtpTrivialPacket::new(hdr, payload);
            self.cache_media(&rec_pkt);
            self.stats.fec_repaired_pkts = self.stats.fec_repaired_pkts.saturating_add(1);
            recovered.push(rec_pkt);
        }
        Ok((primary_media, recovered))
    }

    /// Decode and process an RFC 5109 `ULPFEC` payload.
    pub fn on_ulpfec_bytes(
        &mut self,
        media_ssrc: u32,
        bytes: Bytes,
    ) -> Result<Vec<RtpTrivialPacket>, RtpError> {
        let raw_len = bytes.len() as u64;
        let fec = UlpFecPacket::decode_exact(bytes)?;
        self.stats.fec_packets_rx = self.stats.fec_packets_rx.saturating_add(1);
        self.stats.fec_bytes_rx = self.stats.fec_bytes_rx.saturating_add(raw_len);
        Ok(self.on_ulpfec_packet(media_ssrc, fec))
    }

    pub fn on_ulpfec_packet(
        &mut self,
        media_ssrc: u32,
        fec: UlpFecPacket,
    ) -> Vec<RtpTrivialPacket> {
        if let Some(expected_ssrc) = self.media_ssrc
            && media_ssrc != expected_ssrc
        {
            return Vec::new();
        }
        if self.media_ssrc.is_none() {
            self.media_ssrc = Some(media_ssrc);
        }
        let refs: Vec<&RtpTrivialPacket> = self.media_cache.iter().collect();
        if let Ok(Some(pkt)) = recover_ulpfec(&fec, media_ssrc, &refs) {
            return self.accept_recovered(pkt);
        }
        if self.pending_ulpfec.len() >= MAX_PARITY_WINDOW {
            self.pending_ulpfec.pop_front();
        }
        self.pending_ulpfec.push_back(fec);
        Vec::new()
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
        if let Some(expected_ssrc) = self.media_ssrc
            && fec.protected_ssrc != expected_ssrc
        {
            return Err(RtpError::FecPacket(
                "FlexFEC protected_ssrc does not match receiver media SSRC",
            ));
        }
        self.stats.fec_packets_rx = self.stats.fec_packets_rx.saturating_add(1);
        self.stats.fec_bytes_rx = self.stats.fec_bytes_rx.saturating_add(raw_len);
        if self.media_ssrc.is_none() {
            self.media_ssrc = Some(fec.protected_ssrc);
        }
        let refs: Vec<&RtpTrivialPacket> = self.media_cache.iter().collect();
        if let Ok(Some(pkt)) = recover_flexfec(&fec, &refs) {
            return Ok(self.accept_recovered(pkt));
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

    fn accept_recovered(&mut self, pkt: RtpTrivialPacket) -> Vec<RtpTrivialPacket> {
        if !self.matches_expected_pt(&pkt) || self.seen_set.contains(&pkt.header.sequence_number) {
            return Vec::new();
        }
        self.cache_media(&pkt);
        self.stats.fec_repaired_pkts = self.stats.fec_repaired_pkts.saturating_add(1);
        let mut out = vec![pkt];
        out.extend(self.retry_pending());
        out
    }

    fn retry_pending(&mut self) -> Vec<RtpTrivialPacket> {
        let mut recovered = Vec::new();
        let media_ssrc = self.media_ssrc;
        // Iterate at most twice so newly recovered packets can unlock chained groups.
        for _ in 0..2 {
            let mut progressed = false;
            if let Some(ssrc) = media_ssrc {
                let mut still_ulp = VecDeque::with_capacity(self.pending_ulpfec.len());
                while let Some(fec) = self.pending_ulpfec.pop_front() {
                    let refs: Vec<&RtpTrivialPacket> = self.media_cache.iter().collect();
                    match recover_ulpfec(&fec, ssrc, &refs) {
                        Ok(Some(pkt))
                            if self.matches_expected_pt(&pkt)
                                && !self.seen_set.contains(&pkt.header.sequence_number) =>
                        {
                            self.cache_media(&pkt);
                            self.stats.fec_repaired_pkts =
                                self.stats.fec_repaired_pkts.saturating_add(1);
                            recovered.push(pkt);
                            progressed = true;
                        }
                        Ok(Some(_)) | Err(_) => {}
                        Ok(None) => {
                            let all_seen = fec
                                .protected_sequences()
                                .iter()
                                .all(|s| self.seen_set.contains(s));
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
                let refs: Vec<&RtpTrivialPacket> = self.media_cache.iter().collect();
                match recover_flexfec(&fec, &refs) {
                    Ok(Some(pkt))
                        if self.matches_expected_pt(&pkt)
                            && !self.seen_set.contains(&pkt.header.sequence_number) =>
                    {
                        self.cache_media(&pkt);
                        self.stats.fec_repaired_pkts =
                            self.stats.fec_repaired_pkts.saturating_add(1);
                        recovered.push(pkt);
                        progressed = true;
                    }
                    Ok(Some(_)) | Err(_) => {}
                    Ok(None) => {
                        let all_seen = fec
                            .mask
                            .protected_sequences_iter()
                            .all(|s| self.seen_set.contains(&s));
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
        recovered
    }
}

/// Outbound RFC 2198 `audio/red` wrapper caching the previous 1–2 audio packets.
pub struct AudioRedSender {
    red_pt: PayloadType,
    mtu: usize,
    depth: usize,
    history: VecDeque<(u8, u32, Bytes)>,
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
        let mut redundant_owned: Vec<(u8, u16, Bytes)> = Vec::new();
        let mut est_overhead = 1usize; // terminating F=0 byte
        // Iterate newest-to-oldest and stop on the first packet that cannot fit so we
        // never skip a middle packet and create a sequence-distance hole.
        for (pt, ts, payload) in self.history.iter().rev() {
            let ts_off = primary.header.timestamp.wrapping_sub(*ts);
            if ts_off >= (1 << 14) || payload.len() >= (1 << 10) {
                break;
            }
            let next_len = primary
                .header
                .encoded_len()
                .saturating_add(est_overhead)
                .saturating_add(4)
                .saturating_add(payload.len())
                .saturating_add(primary.payload.len());
            if next_len > self.mtu {
                break;
            }
            est_overhead += 4 + payload.len();
            redundant_owned.push((*pt, ts_off as u16, payload.clone()));
        }
        // RFC 2198 wire order is oldest-to-newest.
        redundant_owned.reverse();
        let redundant_refs: Vec<(u8, u16, &[u8])> = redundant_owned
            .iter()
            .map(|(pt, off, b)| (*pt, *off, b.as_ref()))
            .collect();
        let wrapped = wrap_red_packet(primary, self.red_pt, &redundant_refs)?;
        if self.history.len() >= self.depth {
            self.history.pop_front();
        }
        self.history.push_back((
            primary.header.payload_type(),
            primary.header.timestamp,
            primary.payload.clone(),
        ));
        if !redundant_refs.is_empty() {
            self.stats.fec_packets_tx = self.stats.fec_packets_tx.saturating_add(1);
            self.stats.fec_bytes_tx = self.stats.fec_bytes_tx.saturating_add(est_overhead as u64);
        }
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

pub struct VideoFecSender {
    mode: VideoFecMode,
    group_size: usize,
    group: Vec<RtpTrivialPacket>,
    stats: FecTxStats,
}

impl VideoFecSender {
    pub fn new(mode: VideoFecMode, group_size: usize) -> Self {
        let cap = group_size.clamp(1, 12);
        Self {
            mode,
            group_size: cap,
            group: Vec::with_capacity(cap),
            stats: FecTxStats::default(),
        }
    }

    #[inline]
    pub fn stats(&self) -> FecTxStats {
        self.stats
    }

    /// Observe one outgoing primary video RTP packet and optionally emit a repair packet.
    ///
    /// For `VideoFecMode::RedUlpFec`, `alloc_red_seq` must allocate the next wire sequence number
    /// from the media SSRC's single sequence allocator so media and RED+ULPFEC packets never collide.
    pub fn on_media_packet(
        &mut self,
        pkt: &RtpTrivialPacket,
        alloc_red_seq: impl FnOnce() -> u16,
    ) -> Result<Option<RtpTrivialPacket>, RtpError> {
        if let Some(first) = self.group.first() {
            let span = pkt
                .header
                .sequence_number
                .wrapping_sub(first.header.sequence_number);
            if pkt.header.ssrc != first.header.ssrc || span >= 48 {
                self.group.clear();
            }
        }
        self.group.push(pkt.clone());
        let should_flush = self.group.len() >= self.group_size || pkt.header.marker;
        if !should_flush || self.group.is_empty() {
            return Ok(None);
        }
        let refs: Vec<&RtpTrivialPacket> = self.group.iter().collect();
        let last = self.group.last().expect("non-empty group");
        let repair = match &mut self.mode {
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
                RtpTrivialPacket::new(hdr, body)
            }
            VideoFecMode::RedUlpFec { red_pt, ulpfec_pt } => {
                let fec = generate_ulpfec(&refs)?;
                let body = fec.encode_to_bytes()?;
                let hdr = RtpHeaderBuilder::new(*ulpfec_pt)
                    .sequence_number(alloc_red_seq())
                    .timestamp(last.header.timestamp)
                    .ssrc(last.header.ssrc)
                    .build();
                let ulp_pkt = RtpTrivialPacket::new(hdr, body);
                wrap_red_packet(&ulp_pkt, *red_pt, &[])?
            }
        };
        self.group.clear();
        self.stats.fec_packets_tx = self.stats.fec_packets_tx.saturating_add(1);
        self.stats.fec_bytes_tx = self
            .stats
            .fec_bytes_tx
            .saturating_add(repair.encoded_len() as u64);
        Ok(Some(repair))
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
        let p0 = mk(0x1111, 96, 100, 90_000, false, b"pkt-0");
        let p1 = mk(0x1111, 96, 101, 90_000, false, b"pkt-1-lost");
        let p2 = mk(0x1111, 96, 102, 90_000, true, b"pkt-2");
        assert!(
            tx.on_media_packet(&p0, || unreachable!())
                .unwrap()
                .is_none()
        );
        assert!(
            tx.on_media_packet(&p1, || unreachable!())
                .unwrap()
                .is_none()
        );
        let fec = tx.on_media_packet(&p2, || unreachable!()).unwrap().unwrap();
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
        let p0 = mk(0x1111, 96, alloc(), 90_000, false, b"first");
        let p1 = mk(0x1111, 96, alloc(), 90_000, true, b"second");
        assert!(tx.on_media_packet(&p0, &mut alloc).unwrap().is_none());
        let repair = tx.on_media_packet(&p1, &mut alloc).unwrap().unwrap();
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
        let p0 = mk(0x9999, 96, 1, 90_000, false, b"a");
        let p1 = mk(0x9999, 96, 2, 90_000, true, b"b");
        let _ = tx.on_media_packet(&p0, || unreachable!()).unwrap();
        let fec = tx.on_media_packet(&p1, || unreachable!()).unwrap().unwrap();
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
