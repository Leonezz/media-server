//! WHIP publishes the first track immediately. Only the other track can
//! still move when the sender's RFC 3550 SR/SDES association becomes known.
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use media_core::{
    MediaFrame,
    delivery::{DeliveryPolicy, QueueLimits},
};
use rtp_formats::rtcp::{RtcpPacket, compound_packet::RtcpCompoundPacket};
use rtp_session::clock::{RemoteClock, SourceUpdate};
use yams_diagnostics::FailureCount;

use super::{
    PeerDiagnostic, PeerDiagnostics, WebRtcPeerEvent, ingress::AUDIO_GAP_WAIT,
    tracks::InboundVideoLayer,
};
use crate::negotiate::NegotiatedSession;

#[derive(Clone, Copy, PartialEq)]
enum Track {
    Audio,
    Video,
}

#[derive(Default)]
pub(super) struct WhipSync(State);

#[derive(Default)]
enum State {
    #[default]
    Immediate,
    Seeking(Box<Pair>),
    Aligned(Projection),
}

// Once published, this translation belongs to the continuing RTP clock.
// A new anchor SSRC or SDES update cannot step an already running track.
struct Projection {
    track: Track,
    ssrc: u32,
    adjustment_ns: i64,
    rejected_time: FailureCount,
}

struct Pair {
    audio: RemoteClock,
    video: RemoteClock,
    limits: QueueLimits,
    startup: Startup,
}

enum Startup {
    // No media is held. Expire provisional reports and the first track's
    // sample even when the peer stays silent through an entire clock wrap.
    Listening(Option<Instant>),
    Holding {
        track: Track,
        deadline: Instant,
        frames: Vec<MediaFrame>,
        bytes: usize,
    },
}

impl Pair {
    fn deadline(&self) -> Option<Instant> {
        match self.startup {
            Startup::Listening(media) => media
                .into_iter()
                .chain(self.audio.provisional_deadline())
                .chain(self.video.provisional_deadline())
                .min(),
            Startup::Holding { deadline, .. } => Some(deadline),
        }
    }

    fn clock(&self, track: Track) -> &RemoteClock {
        match track {
            Track::Audio => &self.audio,
            Track::Video => &self.video,
        }
    }

    fn sample(&mut self, now: Instant, track: Track, ssrc: u32, timestamp: u32, pts: u64) {
        let (clock, peer) = match track {
            Track::Audio => (&mut self.audio, &self.video),
            Track::Video => (&mut self.video, &self.audio),
        };
        if clock.has_sample() {
            return;
        }
        let Startup::Listening(expires) = self.startup else {
            return;
        };
        clock.sample(ssrc, timestamp, pts);
        let expires =
            expires.unwrap_or_else(|| now.checked_add(self.limits.max_age()).unwrap_or(now));
        self.startup = if peer.has_sample() {
            // Keep the additional wait inside this track's ordinary reorder
            // budget. Neither another AU nor an SR extends the prefix lease.
            let wait = match track {
                Track::Audio => AUDIO_GAP_WAIT,
                Track::Video => InboundVideoLayer::GAP_WAIT,
            };
            Startup::Holding {
                track,
                deadline: expires.min(now.checked_add(wait).unwrap_or(now)),
                frames: Vec::new(),
                bytes: 0,
            }
        } else {
            Startup::Listening(Some(expires))
        };
    }
}

impl WhipSync {
    pub(super) fn new(session: &NegotiatedSession, layers: &[InboundVideoLayer]) -> Self {
        // Layers are only registered for WHIP. Audio is shared by all RIDs;
        // aligning it to an arbitrary layer would change the other timelines.
        let (Some(audio), Some(video), [layer]) = (&session.audio, &session.video, layers) else {
            return Self::default();
        };
        Self(State::Seeking(Box::new(Pair {
            audio: RemoteClock::new(audio.remote_ssrc, u64::from(audio.clock_rate)),
            video: RemoteClock::new(layer.primary_ssrc, u64::from(video.clock_rate)),
            limits: DeliveryPolicy::live().limits(),
            startup: Startup::Listening(None),
        })))
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        let State::Seeking(pair) = &self.0 else {
            return None;
        };
        pair.deadline()
    }

    pub(super) fn expire(&mut self, now: Instant, events: &mut VecDeque<WebRtcPeerEvent>) {
        let State::Seeking(pair) = &mut self.0 else {
            return;
        };
        if pair.deadline().is_none_or(|at| now < at) {
            return;
        }
        pair.audio.expire_provisional(now);
        pair.video.expire_provisional(now);
        if pair.deadline().is_some_and(|at| at <= now) {
            self.finish(events);
        }
    }

    pub(super) fn observe(
        &mut self,
        now: Instant,
        compound: &RtcpCompoundPacket,
        events: &mut VecDeque<WebRtcPeerEvent>,
        diagnostics: &mut PeerDiagnostics,
    ) {
        self.expire(now, events);
        match &mut self.0 {
            State::Immediate => {}
            State::Aligned(projection) => {
                if compound
                    .packets()
                    .iter()
                    .any(|p| matches!(p, RtcpPacket::Bye(bye) if bye.ssrc_list.contains(&projection.ssrc)))
                {
                    self.0 = State::Immediate;
                }
            }
            State::Seeking(pair) => {
                let expires = now.checked_add(pair.limits.max_age()).unwrap_or(now);
                if pair.audio.observe_startup(compound, expires) != SourceUpdate::Current
                    || pair.video.observe_startup(compound, expires) != SourceUpdate::Current
                {
                    self.finish(events);
                    return;
                }
                self.resolve(events, diagnostics);
            }
        }
    }

    pub(super) fn push(
        &mut self,
        now: Instant,
        ssrc: Option<u32>,
        timestamp: Option<u32>,
        mut frame: MediaFrame,
        events: &mut VecDeque<WebRtcPeerEvent>,
        diagnostics: &mut PeerDiagnostics,
    ) {
        let track = if frame.is_video() {
            Track::Video
        } else {
            Track::Audio
        };
        // Config and RFC 4733 metadata follow their track's queue but never
        // select a primary or bind a sample to the sender clock.
        let sample = ssrc
            .zip(timestamp)
            .filter(|_| matches!(frame, MediaFrame::Audio { .. } | MediaFrame::Video { .. }));
        self.expire(now, events);
        match &mut self.0 {
            State::Immediate => {}
            State::Aligned(projection) => {
                if track == projection.track {
                    if ssrc == Some(projection.ssrc) {
                        if !projection.apply(&mut frame, diagnostics) {
                            return;
                        }
                    } else if sample.is_some() {
                        self.0 = State::Immediate;
                    }
                }
            }
            State::Seeking(pair) => {
                if let Some((source, ts)) = sample {
                    if pair
                        .clock(track)
                        .sampled_ssrc()
                        .is_some_and(|old| old != source)
                    {
                        self.finish(events);
                        events.push_back(WebRtcPeerEvent::IngressMediaFrame(frame));
                        return;
                    }
                    pair.sample(
                        now,
                        track,
                        source,
                        ts,
                        frame.get_presentation_timestamp_ns(),
                    );
                }
                if let Startup::Holding {
                    track: target,
                    frames,
                    bytes,
                    ..
                } = &mut pair.startup
                    && *target == track
                {
                    let size = frame.retained_bytes();
                    if frames.len() < pair.limits.max_frames()
                        && size <= pair.limits.max_bytes().saturating_sub(*bytes)
                    {
                        *bytes += size;
                        frames.push(frame);
                        if frames.len() == 1 {
                            self.resolve(events, diagnostics);
                        }
                        return;
                    }
                    self.finish(events);
                }
            }
        }
        events.push_back(WebRtcPeerEvent::IngressMediaFrame(frame));
    }

    fn resolve(
        &mut self,
        events: &mut VecDeque<WebRtcPeerEvent>,
        diagnostics: &mut PeerDiagnostics,
    ) {
        let State::Seeking(pair) = &self.0 else {
            return;
        };
        let Startup::Holding { track, frames, .. } = &pair.startup else {
            return;
        };
        // The adapter's PTS already includes a local arrival offset. The
        // phase is the signed correction to that offset, not a new PTS.
        let phase = match track {
            Track::Audio => pair.audio.phase_against_committed_ns(&pair.video),
            Track::Video => pair.video.phase_against_committed_ns(&pair.audio),
        };
        let Some(adjustment_ns) = phase else { return };
        let Some(ssrc) = pair.clock(*track).sampled_ssrc() else {
            return;
        };
        // Reject a stale mapping or an origin before the already delivered
        // zero. Never clamp the first AU to force a guessed synchronization.
        if Duration::from_nanos(adjustment_ns.unsigned_abs()) > pair.limits.max_age()
            || frames.iter().any(|frame| {
                matches!(frame, MediaFrame::Audio { .. } | MediaFrame::Video { .. })
                    && adjusted_timestamps(frame, adjustment_ns).is_none()
            })
        {
            self.finish(events);
            return;
        }
        let mut projection = Projection {
            track: *track,
            ssrc,
            adjustment_ns,
            rejected_time: FailureCount::default(),
        };
        for mut frame in self.take_held() {
            if projection.apply(&mut frame, diagnostics) {
                events.push_back(WebRtcPeerEvent::IngressMediaFrame(frame));
            }
        }
        self.0 = State::Aligned(projection);
    }

    pub(super) fn finish(&mut self, events: &mut VecDeque<WebRtcPeerEvent>) {
        events.extend(
            self.take_held()
                .into_iter()
                .map(WebRtcPeerEvent::IngressMediaFrame),
        );
    }

    fn take_held(&mut self) -> Vec<MediaFrame> {
        if let State::Seeking(pair) = std::mem::take(&mut self.0)
            && let Startup::Holding { frames, .. } = pair.startup
        {
            frames
        } else {
            Vec::new()
        }
    }
}

fn adjusted_timestamps(frame: &MediaFrame, ns: i64) -> Option<(u64, u64)> {
    Some((
        frame
            .get_presentation_timestamp_ns()
            .checked_add_signed(ns)?,
        frame.get_decode_timestamp_ns().checked_add_signed(ns)?,
    ))
}

impl Projection {
    fn apply(&mut self, frame: &mut MediaFrame, diagnostics: &mut PeerDiagnostics) -> bool {
        if self.adjustment_ns == 0 || frame.is_sequence_header() {
            return true;
        }
        let Some((pts, dts)) = adjusted_timestamps(frame, self.adjustment_ns) else {
            // Match RtpMediaClock's treatment of a leading picture before
            // zero. The committed prefix cannot be moved or clamped.
            if let Some(count) = self.rejected_time.record() {
                diagnostics.push(PeerDiagnostic::MediaTimeRange {
                    ssrc: self.ssrc,
                    count,
                });
            }
            return false;
        };
        frame.set_presentation_timestamp_ns(pts);
        frame.set_decode_timestamp_ns(dts);
        true
    }
}
