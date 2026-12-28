//! Bounded startup for an RTP A/V pair. The RTP adapter owns timestamp
//! extension and reordering. This layer only translates each track's origin,
//! once, before the corresponding prefix becomes visible to the sink.
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use super::SequencedMediaFrame;
use media_core::delivery::{DeliveryPolicy, QueueLimits};
use rtp_formats::rtcp::compound_packet::RtcpCompoundPacket;
use rtp_session::clock::{RemoteClock, SourceUpdate};

/// The default has no paired track and delivers each access unit immediately.
#[derive(Default)]
pub struct RtpPlayout(Option<Pair>);

/// Current association for an audio/video pair. This describes the common
/// media origin derived from RTCP, not decoder priming or sink edits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RtpSync {
    Waiting,
    Aligned { audio_minus_video_ns: i64 },
    Fallback { reason: RtpSyncFallback },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RtpSyncFallback {
    Capacity,
    Deadline,
    SequenceGap,
    SourceChanged,
    BeforeCommittedOrigin,
    End,
}

impl RtpSyncFallback {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Capacity => "capacity",
            Self::Deadline => "deadline",
            Self::SequenceGap => "sequence_gap",
            Self::SourceChanged => "source_changed",
            Self::BeforeCommittedOrigin => "before_committed_origin",
            Self::End => "end",
        }
    }
}

/// One primary SSRC and its negotiated RTP clock rate.
pub struct RtpPlayoutTrack {
    ssrc: Option<u32>,
    rate: u64,
    shift_ns: u64,
}

impl RtpPlayoutTrack {
    pub fn new(ssrc: Option<u32>, rate: u64) -> Self {
        Self {
            ssrc,
            rate,
            shift_ns: 0,
        }
    }
}

struct Pair {
    audio: RtpPlayoutTrack,
    video: RtpPlayoutTrack,
    max_wait: Duration,
    sessions: Sessions,
    phase: Phase,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Sessions {
    Shared,
    Independent,
}

enum Phase {
    Pending(Box<Waiting>),
    Resolved(Result<i64, RtpSyncFallback>),
}

/// Media carried by one dedicated RTP session of the negotiated pair.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RtpPlayoutMedia {
    Audio,
    Video,
}

struct Waiting {
    audio: RemoteClock,
    video: RemoteClock,
    committed: Option<RtpPlayoutMedia>,
    frames: VecDeque<SequencedMediaFrame>,
    bytes: usize,
    limits: QueueLimits,
}

impl Waiting {
    fn new(audio: &RtpPlayoutTrack, video: &RtpPlayoutTrack) -> Box<Self> {
        Box::new(Self {
            audio: RemoteClock::new(audio.ssrc, audio.rate),
            video: RemoteClock::new(video.ssrc, video.rate),
            committed: None,
            frames: VecDeque::new(),
            bytes: 0,
            limits: DeliveryPolicy::live().limits(),
        })
    }

    fn clock(&mut self, media: RtpPlayoutMedia) -> &mut RemoteClock {
        match media {
            RtpPlayoutMedia::Audio => &mut self.audio,
            RtpPlayoutMedia::Video => &mut self.video,
        }
    }

    fn media_deadline(&self, max_wait: Duration) -> Option<Instant> {
        let first = self.frames.front()?.received_at;
        Some(first.checked_add(max_wait).unwrap_or(first))
    }

    fn audio_minus_video_ns(&self, sessions: Sessions) -> Option<i64> {
        // Only a published zero constrains the peer's origin. When both
        // prefixes can still move, preserve the original measured phase.
        let committed = |track: &RemoteClock, peer: &RemoteClock| match sessions {
            Sessions::Shared => track.phase_against_committed_ns(peer),
            Sessions::Independent => track.phase_across_sessions_against_committed_ns(peer),
        };
        match self.committed {
            None => match sessions {
                Sessions::Shared => self.audio.phase_ns(&self.video),
                Sessions::Independent => self.audio.phase_across_sessions_ns(&self.video),
            },
            Some(RtpPlayoutMedia::Video) => committed(&self.audio, &self.video),
            Some(RtpPlayoutMedia::Audio) => committed(&self.video, &self.audio)?.checked_neg(),
        }
    }
}

impl Pair {
    fn track(&mut self, media: RtpPlayoutMedia) -> &mut RtpPlayoutTrack {
        match media {
            RtpPlayoutMedia::Audio => &mut self.audio,
            RtpPlayoutMedia::Video => &mut self.video,
        }
    }

    fn select_primary(
        &mut self,
        origin: RtpPlayoutMedia,
        ssrc: u32,
        events: &mut VecDeque<impl From<SequencedMediaFrame>>,
    ) {
        if self
            .track(origin)
            .ssrc
            .replace(ssrc)
            .is_none_or(|old| old == ssrc)
        {
            return;
        }
        match self.sessions {
            Sessions::Shared => self.restart(events),
            Sessions::Independent => {
                // Once resolved, the translation follows the adapter's
                // continuous timeline, including replacement sources.
                if let Phase::Pending(waiting) = &mut self.phase
                    && waiting.clock(origin).has_sample()
                {
                    self.retire_sample(origin, events);
                }
            }
        }
    }

    /// End one independently sampled generation. The surviving clock must
    /// still describe the prefix we release, so only its peer may move.
    fn retire_sample(
        &mut self,
        media: RtpPlayoutMedia,
        events: &mut VecDeque<impl From<SequencedMediaFrame>>,
    ) {
        let track = self.track(media);
        let next = RemoteClock::new(track.ssrc, track.rate);
        if let Phase::Pending(waiting) = &mut self.phase {
            *waiting.clock(media) = next;
            self.flush_bounded(events, RtpSyncFallback::SourceChanged);
        }
    }

    fn restart(&mut self, events: &mut VecDeque<impl From<SequencedMediaFrame>>) {
        // A replacement must not retime a previously queued prefix or reuse
        // provisional RTCP mappings from the previous generation.
        self.release(events, Err(RtpSyncFallback::SourceChanged));
        self.phase = Phase::Pending(Waiting::new(&self.audio, &self.video));
    }

    fn emit(
        &self,
        mut item: SequencedMediaFrame,
        events: &mut VecDeque<impl From<SequencedMediaFrame>>,
    ) {
        let frame = &mut item.frame;
        let shift = if frame.is_video() {
            self.video.shift_ns
        } else {
            self.audio.shift_ns
        };
        if shift != 0 {
            let pts = frame.get_presentation_timestamp_ns().saturating_add(shift);
            let dts = frame.get_decode_timestamp_ns().saturating_add(shift);
            frame.set_presentation_timestamp_ns(pts);
            frame.set_decode_timestamp_ns(dts);
        }
        events.push_back(item.into());
    }

    fn resolve(&mut self, events: &mut VecDeque<impl From<SequencedMediaFrame>>) {
        if let Phase::Pending(waiting) = &self.phase
            && let Some(phase) = waiting.audio_minus_video_ns(self.sessions)
        {
            // Choose the earlier origin without forcing a negative u64 PTS.
            let later = if phase >= 0 {
                RtpPlayoutMedia::Audio
            } else {
                RtpPlayoutMedia::Video
            };
            if phase != 0 && waiting.committed == Some(later) {
                // The peer precedes the already published zero. A negative
                // origin cannot be represented and retiming the prefix would
                // introduce a discontinuity on the running track.
                self.release(events, Err(RtpSyncFallback::BeforeCommittedOrigin));
                return;
            }
            let later = match later {
                RtpPlayoutMedia::Audio => &mut self.audio,
                RtpPlayoutMedia::Video => &mut self.video,
            };
            later.shift_ns = later.shift_ns.saturating_add(phase.unsigned_abs());
            self.release(events, Ok(phase));
        }
    }

    fn flush_bounded(
        &mut self,
        events: &mut VecDeque<impl From<SequencedMediaFrame>>,
        reason: RtpSyncFallback,
    ) {
        let Phase::Pending(waiting) = &mut self.phase else {
            return;
        };
        // A live-only subscription can be audio-only until the next IDR.
        // Commit the first track on time, keeping only its clock. The peer
        // gets its own bounded wait when its first access unit arrives.
        waiting.committed = match (waiting.audio.has_sample(), waiting.video.has_sample()) {
            // Sequence headers can be delivered before the first valid AU.
            // They cannot establish either track's local media origin.
            (false, false) => None,
            (true, false) => Some(RtpPlayoutMedia::Audio),
            (false, true) => Some(RtpPlayoutMedia::Video),
            (true, true) => {
                self.release(events, Err(reason));
                return;
            }
        };
        waiting.bytes = 0;
        for item in std::mem::take(&mut waiting.frames) {
            self.emit(item, events);
        }
    }

    fn release(
        &mut self,
        events: &mut VecDeque<impl From<SequencedMediaFrame>>,
        result: Result<i64, RtpSyncFallback>,
    ) {
        let Phase::Pending(waiting) = &mut self.phase else {
            return;
        };
        let frames = std::mem::take(&mut waiting.frames);
        self.phase = Phase::Resolved(result);
        if !frames.is_empty()
            && let Err(reason) = result
        {
            tracing::warn!(
                operation = "rtp.playout",
                code = "rtcp.sync_unknown",
                reason = reason.as_str(),
                frames = frames.len(),
                "Releasing media without a shared RTCP time reference"
            );
        }
        for item in frames {
            self.emit(item, events);
        }
    }
}

impl RtpPlayout {
    /// Synchronize a single audio/video pair in a shared RTP session.
    pub fn new(audio: RtpPlayoutTrack, video: RtpPlayoutTrack, max_wait: Duration) -> Self {
        Self::pair(audio, video, max_wait, Sessions::Shared)
    }

    /// Synchronize two dedicated RTP sessions in the same presentation.
    /// Route their RTCP independently with [`Self::on_track_report`].
    pub fn across_sessions(
        audio: RtpPlayoutTrack,
        video: RtpPlayoutTrack,
        max_wait: Duration,
    ) -> Self {
        Self::pair(audio, video, max_wait, Sessions::Independent)
    }

    fn pair(
        audio: RtpPlayoutTrack,
        video: RtpPlayoutTrack,
        max_wait: Duration,
        sessions: Sessions,
    ) -> Self {
        let pair = Pair {
            phase: Phase::Pending(Waiting::new(&audio, &video)),
            audio,
            video,
            max_wait,
            sessions,
        };
        Self(Some(pair))
    }

    /// No value for a single track or a session without a paired receiver.
    pub fn sync(&self) -> Option<RtpSync> {
        Some(match self.0.as_ref()?.phase {
            Phase::Pending(_) => RtpSync::Waiting,
            Phase::Resolved(Ok(audio_minus_video_ns)) => RtpSync::Aligned {
                audio_minus_video_ns,
            },
            Phase::Resolved(Err(reason)) => RtpSync::Fallback { reason },
        })
    }

    /// A complete keyframe held by the bounded audio/video startup queue.
    /// A gap or source replacement releases the previous prefix first.
    pub fn has_pending_video_keyframe(&self) -> bool {
        self.0.as_ref().is_some_and(|pair| {
            matches!(&pair.phase, Phase::Pending(waiting)
                if waiting.frames.iter().any(|item| item.frame.is_video_key_frame()))
        })
    }

    /// A provisional SR expires independently of the queued media prefix.
    /// Neither a fresh report nor a later AU extends that prefix's lease.
    pub fn deadline(&self) -> Option<Instant> {
        let pair = self.0.as_ref()?;
        let Phase::Pending(waiting) = &pair.phase else {
            return None;
        };
        waiting
            .media_deadline(pair.max_wait)
            .into_iter()
            .chain(waiting.audio.provisional_deadline())
            .chain(waiting.video.provisional_deadline())
            .min()
    }

    pub fn expire(&mut self, now: Instant, events: &mut VecDeque<impl From<SequencedMediaFrame>>) {
        if let Some(pair) = &mut self.0
            && let Phase::Pending(waiting) = &mut pair.phase
        {
            waiting.audio.expire_provisional(now);
            waiting.video.expire_provisional(now);
            if waiting
                .media_deadline(pair.max_wait)
                .is_some_and(|deadline| deadline <= now)
            {
                pair.flush_bounded(events, RtpSyncFallback::Deadline);
            }
        }
    }

    /// Preserve the prefix before a delivery discontinuity. Frames held for
    /// synchronization must not satisfy a later keyframe recovery request.
    pub fn before_gap(&mut self, events: &mut VecDeque<impl From<SequencedMediaFrame>>) {
        if let Some(pair) = &mut self.0
            && let Phase::Pending(waiting) = &pair.phase
            && !waiting.frames.is_empty()
        {
            pair.flush_bounded(events, RtpSyncFallback::SequenceGap);
        }
    }

    pub fn finish(&mut self, events: &mut VecDeque<impl From<SequencedMediaFrame>>) {
        if let Some(pair) = &mut self.0 {
            pair.release(events, Err(RtpSyncFallback::End));
        }
    }

    /// Process RTCP from the shared session, including bundled sources.
    pub fn on_report(
        &mut self,
        now: Instant,
        compound: &RtcpCompoundPacket,
        events: &mut VecDeque<impl From<SequencedMediaFrame>>,
    ) {
        self.expire(now, events);
        if let Some(pair) = &mut self.0
            && pair.sessions == Sessions::Shared
            && let Phase::Pending(waiting) = &mut pair.phase
        {
            let expires_at = now.checked_add(pair.max_wait).unwrap_or(now);
            let audio = waiting.audio.observe_startup(compound, expires_at);
            let video = waiting.video.observe_startup(compound, expires_at);
            if audio == SourceUpdate::Departed {
                pair.audio.ssrc = None;
            }
            if video == SourceUpdate::Departed {
                pair.video.ssrc = None;
            }
            if audio == SourceUpdate::Departed || video == SourceUpdate::Departed {
                pair.restart(events);
            } else if audio == SourceUpdate::IdentityChanged
                || video == SourceUpdate::IdentityChanged
            {
                // A reused SSRC cannot transfer a sampled AU to a different
                // sender or restart the prefix's bounded wait.
                pair.release(events, Err(RtpSyncFallback::SourceChanged));
            } else {
                pair.resolve(events);
            }
        }
    }

    /// A dedicated session's reports and BYEs belong only to its own SSRC
    /// space, even when the peer uses the same numeric source identifier.
    pub fn on_track_report(
        &mut self,
        now: Instant,
        origin: RtpPlayoutMedia,
        compound: &RtcpCompoundPacket,
        events: &mut VecDeque<impl From<SequencedMediaFrame>>,
    ) {
        self.expire(now, events);
        if let Some(pair) = &mut self.0
            && pair.sessions == Sessions::Independent
            && let Phase::Pending(waiting) = &mut pair.phase
        {
            let expires_at = now.checked_add(pair.max_wait).unwrap_or(now);
            let clock = waiting.clock(origin);
            let sampled = clock.has_sample();
            match clock.observe_startup(compound, expires_at) {
                SourceUpdate::Current => pair.resolve(events),
                SourceUpdate::IdentityChanged => {
                    // The new sender's SR cannot timestamp an older AU.
                    pair.release(events, Err(RtpSyncFallback::SourceChanged));
                }
                SourceUpdate::Departed => {
                    pair.track(origin).ssrc = None;
                    if sampled {
                        pair.retire_sample(origin, events);
                    }
                }
            }
        }
    }

    /// A dedicated track can confirm a replacement before its first AU.
    /// Release the preceding generation before the caller announces the
    /// decoder boundary and submits the replacement's configuration.
    pub fn on_track_source(
        &mut self,
        now: Instant,
        origin: RtpPlayoutMedia,
        ssrc: u32,
        events: &mut VecDeque<impl From<SequencedMediaFrame>>,
    ) {
        self.expire(now, events);
        if let Some(pair) = &mut self.0
            && pair.sessions == Sessions::Independent
        {
            pair.select_primary(origin, ssrc, events);
        }
    }

    pub fn push(
        &mut self,
        item: SequencedMediaFrame,
        ssrc: Option<u32>,
        timestamp: Option<u32>,
        events: &mut VecDeque<impl From<SequencedMediaFrame>>,
    ) {
        self.expire(item.received_at, events);
        let Some(pair) = &mut self.0 else {
            events.push_back(item.into());
            return;
        };
        let origin = if item.frame.is_video() {
            RtpPlayoutMedia::Video
        } else {
            RtpPlayoutMedia::Audio
        };
        // A sequence header or a telephone event is not a primary AU.
        let sample = ssrc.zip(timestamp).filter(|_| {
            matches!(
                item.frame,
                media_core::MediaFrame::Audio { .. } | media_core::MediaFrame::Video { .. }
            )
        });
        if let Some((ssrc, _)) = sample {
            pair.select_primary(origin, ssrc, events);
        }
        let bytes = item.frame.retained_bytes();
        if let Phase::Pending(waiting) = &pair.phase
            && (waiting.frames.len() >= waiting.limits.max_frames()
                || bytes > waiting.limits.max_bytes().saturating_sub(waiting.bytes))
        {
            pair.flush_bounded(events, RtpSyncFallback::Capacity);
        }
        let Phase::Pending(waiting) = &mut pair.phase else {
            pair.emit(item, events);
            return;
        };
        if waiting.frames.is_empty() && waiting.committed == Some(origin) {
            pair.emit(item, events);
            return;
        }
        if bytes > waiting.limits.max_bytes() {
            pair.release(events, Err(RtpSyncFallback::Capacity));
            pair.emit(item, events);
            return;
        }
        if let Some((ssrc, timestamp)) = sample {
            let track = match origin {
                RtpPlayoutMedia::Video => &pair.video,
                RtpPlayoutMedia::Audio => &pair.audio,
            };
            let pts = item
                .frame
                .get_presentation_timestamp_ns()
                .saturating_add(track.shift_ns);
            waiting.clock(origin).sample(ssrc, timestamp, pts);
        }
        waiting.bytes += bytes;
        waiting.frames.push_back(item);
        pair.resolve(events);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rtp_formats::rtcp::{
        RtcpPacket, bye::RtcpByePacket, sdes::RtcpSourceDescriptionPacket,
        sender_report::RtcpSenderReport,
    };

    #[test]
    fn equal_ssrc_requires_independent_sessions_and_a_live_report_on_each() {
        const SSRC: u32 = 11;
        let report = |timestamp| {
            RtcpCompoundPacket::builder()
                .packet(RtcpPacket::SenderReport(
                    RtcpSenderReport::builder()
                        .ssrc(SSRC)
                        .ntp((10u64 << 32).into())
                        .rtp_timestamp(timestamp)
                        .build(),
                ))
                .packet(RtcpPacket::SourceDescription(
                    RtcpSourceDescriptionPacket::builder()
                        .cname(SSRC, "pair".into())
                        .unwrap()
                        .build()
                        .unwrap(),
                ))
                .build()
                .unwrap()
        };
        let bye = RtcpCompoundPacket::builder()
            .packet(RtcpPacket::Bye(
                RtcpByePacket::builder().ssrc(SSRC).build().unwrap(),
            ))
            .build_reduced()
            .unwrap();
        let audio = || RtpPlayoutTrack::new(Some(SSRC), 48_000);
        let video = || RtpPlayoutTrack::new(Some(SSRC), 90_000);
        let wait = Duration::from_millis(250);
        let mut bundled = RtpPlayout::new(audio(), video(), wait);
        let mut separate = RtpPlayout::across_sessions(audio(), video(), wait);
        let mut events = VecDeque::<SequencedMediaFrame>::new();
        let now = Instant::now();
        bundled.on_report(now, &report(100), &mut events);
        separate.on_track_report(now, RtpPlayoutMedia::Video, &report(100), &mut events);
        separate.on_track_report(now, RtpPlayoutMedia::Audio, &report(100), &mut events);
        separate.on_track_report(now, RtpPlayoutMedia::Audio, &bye, &mut events);
        for playout in [&mut bundled, &mut separate] {
            let pair = playout.0.as_mut().unwrap();
            let Phase::Pending(waiting) = &mut pair.phase else {
                unreachable!()
            };
            waiting.audio.sample(SSRC, 100, 0);
            waiting.video.sample(SSRC, 100, 0);
            pair.resolve(&mut events);
            assert_eq!(playout.sync(), Some(RtpSync::Waiting));
        }
        // The video SR survives the audio BYE. Only the audio SR is missing.
        separate.on_track_report(now, RtpPlayoutMedia::Audio, &report(412), &mut events);
        assert_eq!(
            separate.sync(),
            Some(RtpSync::Aligned {
                audio_minus_video_ns: -6_500_000,
            })
        );
    }

    fn resolve_pair(
        committed: Option<RtpPlayoutMedia>,
        audio_ts: u32,
        video_ts: u32,
    ) -> (RtpSync, u64, u64) {
        const AUDIO: u32 = 11;
        const VIDEO: u32 = 12;
        let mut playout = RtpPlayout::new(
            RtpPlayoutTrack::new(Some(AUDIO), 48_000),
            RtpPlayoutTrack::new(Some(VIDEO), 90_000),
            Duration::from_secs(1),
        );
        let mut events = VecDeque::<SequencedMediaFrame>::new();
        let pair = playout.0.as_mut().unwrap();
        let order = if committed == Some(RtpPlayoutMedia::Video) {
            [RtpPlayoutMedia::Video, RtpPlayoutMedia::Audio]
        } else {
            [RtpPlayoutMedia::Audio, RtpPlayoutMedia::Video]
        };
        for track in order {
            let Phase::Pending(waiting) = &mut pair.phase else {
                unreachable!()
            };
            match track {
                RtpPlayoutMedia::Audio => waiting.audio.sample(AUDIO, 0, 0),
                RtpPlayoutMedia::Video => waiting.video.sample(VIDEO, 0, 0),
            }
            if committed == Some(track) {
                pair.flush_bounded(&mut events, RtpSyncFallback::Deadline);
            }
        }
        let report = |ssrc, timestamp| {
            RtcpPacket::SenderReport(
                RtcpSenderReport::builder()
                    .ssrc(ssrc)
                    .ntp((10u64 << 32).into())
                    .rtp_timestamp(timestamp)
                    .build(),
            )
        };
        let compound = RtcpCompoundPacket::builder()
            .packet(report(AUDIO, audio_ts))
            .packet(report(VIDEO, video_ts))
            .packet(RtcpPacket::SourceDescription(
                RtcpSourceDescriptionPacket::builder()
                    .cname(AUDIO, "pair".into())
                    .unwrap()
                    .cname(VIDEO, "pair".into())
                    .unwrap()
                    .build()
                    .unwrap(),
            ))
            .build()
            .unwrap();
        playout.on_report(Instant::now(), &compound, &mut events);
        let pair = playout.0.as_ref().unwrap();
        (
            playout.sync().unwrap(),
            pair.audio.shift_ns,
            pair.video.shift_ns,
        )
    }

    #[test]
    fn committed_zero_tolerates_only_the_two_rtp_clocks_rounding_error_in_either_direction() {
        let aligned = (
            RtpSync::Aligned {
                audio_minus_video_ns: 0,
            },
            0,
            0,
        );
        assert_eq!(
            resolve_pair(Some(RtpPlayoutMedia::Video), 3_845, 7_209),
            aligned
        );
        assert_eq!(
            resolve_pair(Some(RtpPlayoutMedia::Audio), 3_842, 7_204),
            aligned
        );
        let before = (
            RtpSync::Fallback {
                reason: RtpSyncFallback::BeforeCommittedOrigin,
            },
            0,
            0,
        );
        assert_eq!(
            resolve_pair(Some(RtpPlayoutMedia::Video), 3_841, 7_200),
            before
        );
        assert_eq!(
            resolve_pair(Some(RtpPlayoutMedia::Audio), 3_839, 7_200),
            before
        );
    }

    #[test]
    fn uncommitted_pair_keeps_the_signed_phase_and_translates_only_the_later_track() {
        assert_eq!(
            resolve_pair(None, 3_845, 7_209),
            (
                RtpSync::Aligned {
                    audio_minus_video_ns: -4_166
                },
                0,
                4_166
            )
        );
        assert_eq!(
            resolve_pair(None, 3_842, 7_204),
            (
                RtpSync::Aligned {
                    audio_minus_video_ns: 2_778
                },
                2_778,
                0
            )
        );
    }
}
