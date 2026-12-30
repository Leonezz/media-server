use std::{
    collections::VecDeque,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use rtp_formats::packet::packetizer::rtp_timestamp_from_pts_ns;
use rtp_formats::rtcp::{RtcpPacket, compound_packet::RtcpCompoundPacket};

/// RFC 7022 §4.2. Share one short-lived CNAME within a synchronization
/// context only. The value is independent of credentials and transport.
pub fn local_cname() -> String {
    let mut id = [0u8; 16];
    utils::random::random_fill(&mut id);
    format!("{:032x}", u128::from_be_bytes(id))
}

/// One media time origin for a single synchronization source. Keep this in
/// the publication/peer, never in a socket shared by unrelated senders.
#[derive(Default)]
pub struct SenderTimeline {
    origin: Option<(Instant, u64)>,
}

impl SenderTimeline {
    /// Bind an actual packetizer timestamp (including any layer splice) to
    /// its AU's PTS. This does not acknowledge an RTP write.
    pub fn sample(&mut self, now: Instant, pts_ns: u64, rtp_timestamp: u32) -> SenderClock {
        let (at, origin_ns) = *self.origin.get_or_insert((now, pts_ns));
        SenderClock {
            at,
            origin_ns,
            pts_ns,
            rtp_timestamp,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct SenderClock {
    at: Instant,
    origin_ns: u64,
    pts_ns: u64,
    rtp_timestamp: u32,
}

impl SenderClock {
    /// Packet timestamps are rounded to integral ticks. While this mapping
    /// still predicts each packet, keep its origin: projecting a report from
    /// the last rounded AU instead would introduce a second rounding error.
    /// A real splice or a different session supplies a new origin.
    pub(crate) fn projects(self, sample: Self, rate: u64) -> bool {
        self.at == sample.at
            && self.origin_ns == sample.origin_ns
            && rtp_timestamp_from_pts_ns(
                sample.pts_ns,
                self.pts_ns,
                u64::from(self.rtp_timestamp),
                rate,
            ) == sample.rtp_timestamp
    }

    /// RFC 3550 §6.4.1: project the same instant as the SR's NTP field,
    /// irrespective of when this SSRC's first datagram reached the socket.
    pub(crate) fn timestamp_at(self, now: Instant, rate: u64) -> u32 {
        let elapsed = now.saturating_duration_since(self.at).as_nanos();
        let projected = self
            .origin_ns
            .saturating_add(u64::try_from(elapsed).unwrap_or(u64::MAX));
        rtp_timestamp_from_pts_ns(projected, self.pts_ns, u64::from(self.rtp_timestamp), rate)
    }
}

// Allow both primaries plus auxiliary sources during startup. Each candidate
// holds one SR timestamp pair, one expiry and at most one CNAME (255 octets).
const MAX_EARLY_SOURCES: usize = 8;

#[derive(Default)]
struct SourceReference {
    ssrc: u32,
    cname: Option<String>,
    report: Option<(u64, u32)>,
    expires_at: Option<Instant>,
}

enum RemoteSource {
    Unbound(VecDeque<SourceReference>),
    Primary(SourceReference),
}

/// Consequence of a startup report for the clock's current source.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceUpdate {
    Current,
    /// An accepted sample belongs to the previous CNAME.
    IdentityChanged,
    /// BYE removed the bound source and its sample.
    Departed,
}

/// A receiver's association for exactly one primary SSRC. The first valid AU
/// and RTCP can arrive in either order. RTX and unrelated BUNDLE sources must
/// not change the mapping, and a new source needs its own SR and CNAME.
pub struct RemoteClock {
    source: RemoteSource,
    rate: u64,
    sample: Option<(u32, u64)>,
}

impl RemoteClock {
    pub fn new(ssrc: Option<u32>, rate: u64) -> Self {
        Self {
            source: match ssrc {
                Some(ssrc) => RemoteSource::Primary(SourceReference {
                    ssrc,
                    ..Default::default()
                }),
                None => RemoteSource::Unbound(VecDeque::new()),
            },
            rate,
            sample: None,
        }
    }

    /// Only a primary AU accepted by the track may select a provisional
    /// reference. Discard the others, including any for a future replacement.
    pub fn sample(&mut self, ssrc: u32, timestamp: u32, local_pts_ns: u64) {
        let reference = match &mut self.source {
            RemoteSource::Primary(current) if current.ssrc == ssrc => {
                current.expires_at = None;
                self.sample.get_or_insert((timestamp, local_pts_ns));
                return;
            }
            RemoteSource::Primary(_) => None,
            RemoteSource::Unbound(early) => early.drain(..).find(|r| r.ssrc == ssrc),
        };
        let mut selected = reference.unwrap_or_else(|| SourceReference {
            ssrc,
            ..Default::default()
        });
        selected.expires_at = None;
        self.source = RemoteSource::Primary(selected);
        self.sample = Some((timestamp, local_pts_ns));
    }

    /// An SR alone does not establish this receiver's media origin.
    pub fn has_sample(&self) -> bool {
        self.sample.is_some()
    }

    /// Only a validated media unit can establish the active generation.
    /// A signaled source or an early SR alone is not a sampled clock.
    pub fn sampled_ssrc(&self) -> Option<u32> {
        let RemoteSource::Primary(reference) = &self.source else {
            return None;
        };
        self.sample.map(|_| reference.ssrc)
    }

    /// Early BUNDLE candidates age independently. An unrelated source must
    /// neither evict a fresh SR at its deadline nor extend an old report.
    pub fn provisional_deadline(&self) -> Option<Instant> {
        match &self.source {
            RemoteSource::Unbound(early) => early.iter().filter_map(|r| r.expires_at).min(),
            RemoteSource::Primary(reference) => reference.expires_at,
        }
    }

    /// Expire provisional control packets without losing the SDP binding.
    pub fn expire_provisional(&mut self, now: Instant) {
        let expired = |r: &SourceReference| r.expires_at.is_some_and(|at| at <= now);
        match &mut self.source {
            RemoteSource::Unbound(early) => early.retain(|r| !expired(r)),
            RemoteSource::Primary(reference) if expired(reference) => {
                *reference = SourceReference {
                    ssrc: reference.ssrc,
                    ..Default::default()
                };
            }
            _ => {}
        }
    }

    fn reference_for(&mut self, ssrc: u32) -> Option<&mut SourceReference> {
        match &mut self.source {
            RemoteSource::Primary(current) => (current.ssrc == ssrc).then_some(current),
            RemoteSource::Unbound(early) => {
                if let Some(index) = early.iter().position(|r| r.ssrc == ssrc) {
                    return early.get_mut(index);
                }
                if early.len() == MAX_EARLY_SOURCES {
                    early.pop_front();
                }
                early.push_back(SourceReference {
                    ssrc,
                    ..Default::default()
                });
                early.back_mut()
            }
        }
    }

    /// During startup, distinguish a retired source from a change of
    /// identity on the same sampled SSRC. Expire provisional candidates
    /// before accepting the next report or media sample.
    pub fn observe_startup(
        &mut self,
        compound: &RtcpCompoundPacket,
        expires_at: Instant,
    ) -> SourceUpdate {
        let sampled = self.has_sample();
        let expires_at = (!sampled).then_some(expires_at);
        let mut update = SourceUpdate::Current;
        // Read source identity first, even when SDES follows SR on the wire.
        for packet in compound.packets() {
            if let RtcpPacket::SourceDescription(sdes) = packet {
                for chunk in sdes.chunks() {
                    if let Some(name) = sdes.get_cname_of(chunk.ssrc).filter(|s| !s.is_empty())
                        && let Some(reference) = self.reference_for(chunk.ssrc)
                    {
                        if reference.cname.as_ref().is_some_and(|old| *old != name) {
                            reference.report = None;
                            if sampled {
                                update = SourceUpdate::IdentityChanged;
                            }
                        }
                        if reference.report.is_none() {
                            reference.expires_at = expires_at;
                        }
                        reference.cname = Some(name);
                    }
                }
            }
        }
        for packet in compound.packets() {
            if let RtcpPacket::SenderReport(sr) = packet {
                let ntp = u64::from(sr.sender_info.ntp_timestamp);
                if ntp != 0
                    && let Some(reference) = self.reference_for(sr.sender_ssrc)
                    && reference
                        .report
                        .is_none_or(|(last, _)| ntp.wrapping_sub(last) as i64 > 0)
                {
                    reference.report = Some((ntp, sr.sender_info.rtp_timestamp));
                    reference.expires_at = expires_at;
                }
            }
        }
        // BYE also invalidates any SR/SDES carried by the same compound.
        for packet in compound.packets() {
            let RtcpPacket::Bye(bye) = packet else {
                continue;
            };
            match &mut self.source {
                RemoteSource::Unbound(early) => early.retain(|r| !bye.ssrc_list.contains(&r.ssrc)),
                RemoteSource::Primary(current) if bye.ssrc_list.contains(&current.ssrc) => {
                    *self = Self::new(None, self.rate);
                    return SourceUpdate::Departed;
                }
                _ => {}
            }
        }
        update
    }

    /// Project this track's local zero relative to its own SR. The signed
    /// modular delta accommodates a reordered AU and an RTP wrap.
    fn origin(&self) -> Option<(&SourceReference, u64, i128)> {
        let RemoteSource::Primary(reference) = &self.source else {
            return None;
        };
        let (ntp, sr_timestamp) = reference.report?;
        let (timestamp, pts_ns) = self.sample?;
        let ticks = i128::from(timestamp.wrapping_sub(sr_timestamp) as i32);
        let ns = (ticks * 1_000_000_000).checked_div(i128::from(self.rate))?;
        Some((reference, ntp, ns - i128::from(pts_ns)))
    }

    /// Signed phase between distinct sources in a shared RTP session.
    pub fn phase_ns(&self, other: &Self) -> Option<i64> {
        if self.sampled_ssrc() == other.sampled_ssrc() {
            return None;
        }
        self.phase_across_sessions_ns(other)
    }

    /// RFC 3550 §3 gives each RTP session its own SSRC space. The caller
    /// must route each report to its own session before comparing clocks.
    /// Separate senders still need matching CNAMEs and independent SRs.
    pub fn phase_across_sessions_ns(&self, other: &Self) -> Option<i64> {
        let (source, ntp, local) = self.origin()?;
        let (peer, ref_ntp, reference) = other.origin()?;
        if source.cname.as_ref()? != peer.cname.as_ref()? {
            return None;
        }
        // Only NTP times are comparable. Subtract in 32.32 fixed point
        // before scaling to accommodate a crossing of the NTP era boundary.
        let difference = i128::from(ntp.wrapping_sub(ref_ntp) as i64);
        let elapsed = (difference * 1_000_000_000) / (1i128 << 32);
        i64::try_from(elapsed + local - reference).ok()
    }

    /// Translation when the peer's zero has already been published. A
    /// sender projecting one instant onto two integer RTP clocks can round
    /// in opposite directions. Choose exactly zero for a simultaneous first
    /// AU within that resolution, once, without clipping individual frames.
    pub fn phase_against_committed_ns(&self, peer: &Self) -> Option<i64> {
        self.at_committed_origin(peer, self.phase_ns(peer)?)
    }

    /// Apply the same first-AU rounding tolerance across distinct sessions.
    pub fn phase_across_sessions_against_committed_ns(&self, peer: &Self) -> Option<i64> {
        self.at_committed_origin(peer, self.phase_across_sessions_ns(peer)?)
    }

    /// Compare the first primary AUs, not just the two local origins. A
    /// same-rate telephone event may have started one timeline before its
    /// first AU. Preserve that interval when the projected AUs coincide.
    pub fn phase_at_paired_start_ns(&self, peer: &Self) -> Option<i64> {
        let phase = self.phase_across_sessions_ns(peer)?;
        let simultaneous = i128::from(peer.sample?.1) - i128::from(self.sample?.1);
        if self.within_resolution(peer, i128::from(phase) - simultaneous) {
            return i64::try_from(simultaneous).ok();
        }
        Some(phase)
    }

    fn at_committed_origin(&self, peer: &Self, phase: i64) -> Option<i64> {
        let (_, peer_pts) = peer.sample?;
        let (_, pts) = self.sample?;
        let origin = i128::from(pts) + i128::from(phase);
        if peer_pts == 0 && self.within_resolution(peer, origin) {
            return i64::try_from(-i128::from(pts)).ok();
        }
        Some(phase)
    }

    fn within_resolution(&self, peer: &Self, delta_ns: i128) -> bool {
        // Both rates are nonzero after projection. Each clock rounds
        // to the nearest tick. Allow one ns each for conversion of two
        // tick deltas and the 32.32 NTP difference to integer ns.
        let half_tick = |rate| 500_000_000u64.div_ceil(rate);
        let uncertainty = half_tick(self.rate) + half_tick(peer.rate) + 3;
        delta_ns.unsigned_abs() <= u128::from(uncertainty)
    }
}

/// Anchors monotonic [`Instant`] timestamps to a wall-clock [`SystemTime`] reference so Sans-I/O
/// RTP/RTCP engines can compute RFC 3550 64-bit NTP timestamps without calling `SystemTime::now()`.
#[derive(Debug, Clone, Copy)]
pub struct ClockAnchor {
    pub mono: Instant,
    pub wall: SystemTime,
}

impl ClockAnchor {
    #[inline]
    pub const fn new(mono: Instant, wall: SystemTime) -> Self {
        Self { mono, wall }
    }

    #[inline]
    pub fn now() -> Self {
        Self {
            mono: Instant::now(),
            wall: SystemTime::now(),
        }
    }

    #[inline]
    pub fn wall_at(&self, now: Instant) -> SystemTime {
        if now >= self.mono {
            self.wall.checked_add(now - self.mono).unwrap_or(self.wall)
        } else {
            self.wall.checked_sub(self.mono - now).unwrap_or(UNIX_EPOCH)
        }
    }

    #[inline]
    pub fn reanchor_at(&self, now: Instant) -> Self {
        Self::new(now, self.wall_at(now))
    }
}

impl Default for ClockAnchor {
    fn default() -> Self {
        Self::now()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rtp_formats::rtcp::{
        bye::RtcpByePacket, sdes::RtcpSourceDescriptionPacket, sender_report::RtcpSenderReport,
    };
    use std::time::Duration;

    const AUDIO: u32 = 11;
    const VIDEO: u32 = 12;
    const RTX: u32 = 13;
    const EPOCH: u64 = 10 << 32;

    fn sr(ssrc: u32, ntp: u64, timestamp: u32) -> RtcpPacket {
        RtcpPacket::SenderReport(
            RtcpSenderReport::builder()
                .ssrc(ssrc)
                .ntp(ntp.into())
                .rtp_timestamp(timestamp)
                .build(),
        )
    }

    fn cname(ssrc: u32, name: &str) -> RtcpPacket {
        RtcpPacket::SourceDescription(
            RtcpSourceDescriptionPacket::builder()
                .cname(ssrc, name.to_owned())
                .unwrap()
                .build()
                .unwrap(),
        )
    }

    fn report(ssrc: u32) -> RtcpCompoundPacket {
        RtcpCompoundPacket::builder()
            .packet(sr(ssrc, EPOCH, 100))
            .packet(cname(ssrc, "source"))
            .build()
            .unwrap()
    }

    fn reduced(packet: RtcpPacket) -> RtcpCompoundPacket {
        RtcpCompoundPacket::builder()
            .packet(packet)
            .build_reduced()
            .unwrap()
    }

    fn bye(ssrc: u32) -> RtcpCompoundPacket {
        reduced(RtcpPacket::Bye(
            RtcpByePacket::builder().ssrc(ssrc).build().unwrap(),
        ))
    }

    fn video() -> RemoteClock {
        let expires = Instant::now() + Duration::from_secs(1);
        let mut clock = RemoteClock::new(Some(VIDEO), 90_000);
        clock.sample(VIDEO, 100, 0);
        clock.observe_startup(&report(VIDEO), expires);
        clock
    }

    #[test]
    fn independent_sessions_allow_equal_ssrc_only_with_two_matching_sender_clocks() {
        let expires = Instant::now() + Duration::from_secs(1);
        let video = video();
        let mut audio = RemoteClock::new(None, 48_000);
        audio.observe_startup(&reduced(sr(VIDEO, EPOCH, 412)), expires);
        audio.observe_startup(&reduced(cname(VIDEO, "another")), expires);
        assert_eq!(audio.phase_across_sessions_ns(&video), None);
        audio.sample(VIDEO, 100, 0);
        assert_eq!(audio.phase_across_sessions_ns(&video), None);
        audio.observe_startup(&reduced(cname(VIDEO, "source")), expires);
        assert_eq!(audio.phase_across_sessions_ns(&video), None);
        audio.observe_startup(&reduced(sr(VIDEO, EPOCH, 412)), expires);
        assert_eq!(audio.phase_across_sessions_ns(&video), Some(-6_500_000));
        assert_eq!(audio.phase_ns(&video), None);
        assert_eq!(audio.phase_against_committed_ns(&video), None);
    }

    #[test]
    fn independent_sessions_retain_raw_phase_but_resolve_indistinguishable_starts() {
        let expires = Instant::now() + Duration::from_secs(1);
        let video = video();
        let mut audio = RemoteClock::new(None, 48_000);
        audio.observe_startup(&report(VIDEO), expires);
        audio.observe_startup(&reduced(sr(VIDEO, EPOCH + (1 << 16), 100)), expires);
        audio.sample(VIDEO, 100, 0);
        assert_eq!(audio.phase_across_sessions_ns(&video), Some(15_258));
        assert_eq!(video.phase_across_sessions_ns(&audio), Some(-15_258));
        assert_eq!(audio.phase_at_paired_start_ns(&video), Some(0));
        assert_eq!(video.phase_at_paired_start_ns(&audio), Some(0));
        assert_eq!(
            audio.phase_across_sessions_against_committed_ns(&video),
            Some(0)
        );
    }

    #[test]
    fn simultaneous_au_rounding_preserves_a_prior_local_interval_on_either_track() {
        let expires = Instant::now() + Duration::from_secs(1);
        let mut audio = RemoteClock::new(Some(AUDIO), 48_000);
        let mut video = RemoteClock::new(Some(VIDEO), 90_000);
        audio.sample(AUDIO, 100, 20_000_000);
        video.sample(VIDEO, 100, 3_000_000);
        audio.observe_startup(&report(AUDIO), expires);
        video.observe_startup(&report(VIDEO), expires);
        audio.observe_startup(&reduced(sr(AUDIO, EPOCH + (1 << 16), 100)), expires);
        assert_eq!(audio.phase_across_sessions_ns(&video), Some(-16_984_742));
        assert_eq!(audio.phase_at_paired_start_ns(&video), Some(-17_000_000));
        assert_eq!(video.phase_at_paired_start_ns(&audio), Some(17_000_000));
        audio.observe_startup(&reduced(sr(AUDIO, EPOCH + (1 << 17), 100)), expires);
        assert_eq!(audio.phase_at_paired_start_ns(&video), Some(-16_969_483));
    }

    #[test]
    fn early_reports_wait_for_a_primary_au_and_discard_other_candidates_on_binding() {
        let expires = Instant::now() + Duration::from_secs(1);
        let mut audio = RemoteClock::new(None, 48_000);
        let video = video();
        audio.observe_startup(&report(RTX), expires);
        audio.observe_startup(&report(AUDIO), expires);
        audio.observe_startup(&reduced(sr(AUDIO, EPOCH - 1, 999)), expires);
        audio.observe_startup(&reduced(sr(AUDIO, 0, 999)), expires);
        assert!(!audio.has_sample());
        assert_eq!(audio.phase_ns(&video), None);
        audio.sample(AUDIO, 100 + 6_000, 0);
        assert_eq!(audio.phase_ns(&video), Some(125_000_000));

        // An unrelated early report cannot be reused by a later generation.
        audio.sample(RTX, 100, 0);
        audio.observe_startup(&report(AUDIO), expires);
        assert_eq!(audio.phase_ns(&video), None);
        audio.observe_startup(&report(RTX), expires);
        assert_eq!(audio.phase_ns(&video), Some(0));
    }

    #[test]
    fn provisional_expiry_preserves_only_the_sdp_binding_or_an_accepted_clock() {
        let video = video();
        let now = Instant::now();
        for announced in [None, Some(AUDIO)] {
            let mut audio = RemoteClock::new(announced, 48_000);
            audio.observe_startup(&report(AUDIO), now);
            assert_eq!(audio.provisional_deadline(), Some(now));
            assert_eq!(audio.sampled_ssrc(), None);
            audio.expire_provisional(now);
            assert_eq!(audio.provisional_deadline(), None);
            audio.sample(AUDIO, 100, 0);
            assert_eq!(audio.sampled_ssrc(), Some(AUDIO));
            assert_eq!(audio.phase_ns(&video), None);
            audio.observe_startup(&report(AUDIO), now);
            audio.expire_provisional(now);
            assert_eq!(audio.phase_ns(&video), Some(0));
            assert_eq!(
                audio.observe_startup(&bye(AUDIO), now),
                SourceUpdate::Departed
            );
            assert_eq!(audio.sampled_ssrc(), None);
        }
        let mut announced = RemoteClock::new(Some(AUDIO), 48_000);
        announced.observe_startup(&report(AUDIO), now);
        announced.expire_provisional(now);
        announced.observe_startup(&report(RTX), now);
        announced.sample(RTX, 100, 0);
        assert_eq!(announced.phase_ns(&video), None);
    }

    #[test]
    fn early_source_limit_evicts_the_oldest_without_binding_or_mixing_identities() {
        let expires = Instant::now() + Duration::from_secs(1);
        let video = video();
        let mut first = RemoteClock::new(None, 48_000);
        let mut last = RemoteClock::new(None, 48_000);
        for ssrc in 0..=MAX_EARLY_SOURCES as u32 {
            let packet = report(ssrc);
            first.observe_startup(&packet, expires);
            last.observe_startup(&packet, expires);
        }
        assert!(
            matches!(&first.source, RemoteSource::Unbound(early) if early.len() == MAX_EARLY_SOURCES)
        );
        first.sample(0, 100, 0);
        assert_eq!(first.phase_ns(&video), None);
        last.sample(MAX_EARLY_SOURCES as u32, 100, 0);
        assert_eq!(last.phase_ns(&video), Some(0));

        let mut split = RemoteClock::new(None, 48_000);
        split.observe_startup(&reduced(cname(RTX, "source")), expires);
        split.observe_startup(&reduced(sr(AUDIO, EPOCH, 100)), expires);
        split.sample(AUDIO, 100, 0);
        assert_eq!(split.phase_ns(&video), None);
        split.observe_startup(&reduced(cname(AUDIO, "source")), expires);
        assert_eq!(split.phase_ns(&video), Some(0));
    }

    #[test]
    fn bye_and_cname_changes_invalidate_only_the_corresponding_reference() {
        let expires = Instant::now() + Duration::from_secs(1);
        let video = video();
        let mut audio = RemoteClock::new(None, 48_000);
        audio.observe_startup(&report(AUDIO), expires);
        audio.observe_startup(&bye(RTX), expires);
        audio.sample(AUDIO, 100, 0);
        assert_eq!(audio.phase_ns(&video), Some(0));
        audio.observe_startup(&bye(AUDIO), expires);
        assert!(!audio.has_sample());
        audio.sample(AUDIO, 100, 0);
        assert_eq!(audio.phase_ns(&video), None);

        let mut audio = RemoteClock::new(None, 48_000);
        audio.observe_startup(&report(AUDIO), expires);
        audio.observe_startup(&bye(AUDIO), expires);
        audio.sample(AUDIO, 100, 0);
        assert_eq!(audio.phase_ns(&video), None);
        audio.observe_startup(&reduced(cname(AUDIO, "source")), expires);
        assert_eq!(audio.phase_ns(&video), None);

        let mut audio = RemoteClock::new(None, 48_000);
        audio.observe_startup(&report(AUDIO), expires);
        audio.observe_startup(&reduced(cname(AUDIO, "replacement")), expires);
        audio.observe_startup(&reduced(cname(AUDIO, "source")), expires);
        audio.sample(AUDIO, 100, 0);
        assert_eq!(audio.phase_ns(&video), None);
        audio.observe_startup(&reduced(sr(AUDIO, EPOCH, 100)), expires);
        assert_eq!(audio.phase_ns(&video), Some(0));
    }
}
