//! A recording is still private while neither track has published an AU.
//! Keep one short prefix so either origin can move, even if video arrives
//! first and the audio actually started earlier. Never retime a live prefix.
use std::time::{Duration, Instant};

use media_core::{
    MediaFrame,
    delivery::{DeliveryPolicy, QueueLimits},
};
use rtp_adapter::engine::{RtpIngestOutput, RtpIngestTrackEngine};
use rtp_formats::rtcp::compound_packet::RtcpCompoundPacket;
use rtp_session::clock::{RemoteClock, SourceUpdate};
use sdp_formats::session::SDPMediaType;
use yams_diagnostics::FailureCount;

use super::RtspTrackState;

// Unicast senders can report immediately (RFC 6051 §2.1). Do not wait
// several seconds for the periodic report of a legacy sender.
const STARTUP_WAIT: Duration = Duration::from_millis(250);

#[derive(Default)]
pub(super) struct RecordSync(State);

#[derive(Default)]
enum State {
    #[default]
    Direct,
    // A report may arrive between the two successful SETUP requests.
    First(Track, Box<RemoteClock>),
    Pending(Box<Pending>),
    Aligned(Shift),
}

#[derive(Clone, Copy, PartialEq)]
enum Track {
    Audio,
    Video,
}

struct Pending {
    audio: RemoteClock,
    video: RemoteClock,
    deadline: Option<Instant>,
    limits: QueueLimits,
    frames: Vec<MediaFrame>,
    bytes: usize,
}

// This is a translation of the adapter's continuous local timeline, not
// an SSRC binding. A replacement inherits the adapter's latest local PTS.
// Neither BYE nor a replacement can step a published track backwards.
struct Shift {
    track: Track,
    ns: u64,
    rejected: FailureCount,
}

impl Shift {
    fn apply(&mut self, frame: &mut MediaFrame) -> bool {
        if frame.is_video() != (self.track == Track::Video) {
            return true;
        }
        let (Some(pts), Some(dts)) = (
            frame.get_presentation_timestamp_ns().checked_add(self.ns),
            frame.get_decode_timestamp_ns().checked_add(self.ns),
        ) else {
            if let Some(count) = self.rejected.record() {
                tracing::debug!(
                    operation = "rtsp.record",
                    code = "rtp.time_range",
                    count,
                    "Frame outside the recording timeline"
                );
            }
            return false;
        };
        frame.set_presentation_timestamp_ns(pts);
        frame.set_decode_timestamp_ns(dts);
        true
    }
}

impl Pending {
    fn clock(&mut self, track: Track) -> &mut RemoteClock {
        match track {
            Track::Audio => &mut self.audio,
            Track::Video => &mut self.video,
        }
    }

    fn decision(&mut self) -> Option<State> {
        // Each RTSP SETUP owns a separate RTP session (RFC 3550 §3).
        // Withholding both origins lets the earlier one remain at zero.
        let phase = self.audio.phase_at_paired_start_ns(&self.video)?;
        let ns = phase.unsigned_abs();
        if Duration::from_nanos(ns) > self.limits.max_age() {
            return Some(State::Direct);
        }
        // The mixer breaks DTS ties in arrival order. Compare the two AUs
        // after translation: an earlier event can make their common DTS
        // nonzero. Only reorder this private prefix, preserving track order.
        if let Some(key) = self
            .frames
            .iter()
            .position(|f| matches!(f, MediaFrame::Video { .. }))
            && self.frames[key].is_video_key_frame()
            && let Some(audio) = self.frames[..key]
                .iter()
                .find(|f| matches!(f, MediaFrame::Audio { .. }))
            && i128::from(audio.get_decode_timestamp_ns()) + i128::from(phase)
                == i128::from(self.frames[key].get_decode_timestamp_ns())
        {
            self.frames[..=key].sort_by_key(|f| !f.is_video());
        }
        if ns == 0 {
            return Some(State::Direct);
        }
        Some(State::Aligned(Shift {
            track: if phase > 0 {
                Track::Audio
            } else {
                Track::Video
            },
            ns,
            rejected: FailureCount::default(),
        }))
    }
}

impl RecordSync {
    pub(super) fn setup(&mut self, index: usize, track: &RtspTrackState) {
        let prior = std::mem::take(&mut self.0);
        let kind = match track.media_type {
            SDPMediaType::Audio => Track::Audio,
            SDPMediaType::Video => Track::Video,
            _ => return,
        };
        let clock = RemoteClock::new(None, track.rtp_engine.clock_rate());
        self.0 = match (index, prior) {
            (0, _) => State::First(kind, Box::new(clock)),
            (1, State::First(first, previous)) if first != kind => {
                let (audio, video) = match first {
                    Track::Audio => (*previous, clock),
                    Track::Video => (clock, *previous),
                };
                State::Pending(Box::new(Pending {
                    audio,
                    video,
                    deadline: None,
                    limits: DeliveryPolicy::live().limits(),
                    frames: Vec::new(),
                    bytes: 0,
                }))
            }
            _ => State::Direct,
        };
    }

    pub(super) fn start(&mut self) {
        if matches!(self.0, State::First(..)) {
            self.0 = State::Direct;
        }
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        match &self.0 {
            State::First(_, clock) => clock.provisional_deadline(),
            State::Pending(pair) => pair
                .deadline
                .into_iter()
                .chain(pair.audio.provisional_deadline())
                .chain(pair.video.provisional_deadline())
                .min(),
            _ => None,
        }
    }

    pub(super) fn expire(&mut self, now: Instant, ready: &mut Vec<MediaFrame>) {
        match &mut self.0 {
            State::First(_, clock) => clock.expire_provisional(now),
            State::Pending(pair) => {
                pair.audio.expire_provisional(now);
                pair.video.expire_provisional(now);
                if pair.deadline.is_some_and(|d| d <= now) {
                    self.finish(ready);
                }
            }
            _ => {}
        }
    }

    pub(super) fn observe(
        &mut self,
        now: Instant,
        kind: &SDPMediaType,
        report: &RtcpCompoundPacket,
        ready: &mut Vec<MediaFrame>,
    ) {
        self.expire(now, ready);
        let expires = now.checked_add(STARTUP_WAIT).unwrap_or(now);
        match &mut self.0 {
            State::First(_, clock) => {
                clock.observe_startup(report, expires);
            }
            State::Pending(pair) => {
                let clock = match kind {
                    SDPMediaType::Audio => &mut pair.audio,
                    SDPMediaType::Video => &mut pair.video,
                    _ => return,
                };
                if clock.observe_startup(report, expires) != SourceUpdate::Current {
                    self.finish(ready);
                } else if let Some(next) = pair.decision() {
                    self.release(next, ready);
                }
            }
            _ => {}
        }
    }

    pub(super) fn ingest(
        &mut self,
        now: Instant,
        source: Option<u32>,
        out: RtpIngestOutput,
        ready: &mut Vec<MediaFrame>,
    ) {
        self.expire(now, ready);
        yams_diagnostics::log_samples!(out.diagnostics);
        for item in out.frames {
            self.push(now, source.zip(item.rtp_timestamp), item.frame, ready);
        }
        for tone in out.dtmf_events {
            self.push(
                now,
                None,
                RtpIngestTrackEngine::dtmf_event_to_frame(tone.event, tone.timestamp_nano),
                ready,
            );
        }
    }

    fn push(
        &mut self,
        now: Instant,
        sample: Option<(u32, u32)>,
        frame: MediaFrame,
        ready: &mut Vec<MediaFrame>,
    ) {
        let State::Pending(pair) = &mut self.0 else {
            self.emit(frame, ready);
            return;
        };
        // An in-band configuration or RFC 4733 event follows its track
        // but cannot bind a primary clock or start the startup lease.
        let sample =
            sample.filter(|_| matches!(frame, MediaFrame::Audio { .. } | MediaFrame::Video { .. }));
        if pair.frames.is_empty() && sample.is_none() {
            ready.push(frame);
            return;
        }
        let size = frame.retained_bytes();
        if pair.frames.len() >= pair.limits.max_frames()
            || size > pair.limits.max_bytes().saturating_sub(pair.bytes)
        {
            self.finish(ready);
            ready.push(frame);
            return;
        }
        if let Some((ssrc, timestamp)) = sample {
            let clock = pair.clock(if frame.is_video() {
                Track::Video
            } else {
                Track::Audio
            });
            if clock.sampled_ssrc().is_some_and(|old| old != ssrc) {
                self.finish(ready);
                ready.push(frame);
                return;
            }
            clock.sample(ssrc, timestamp, frame.get_presentation_timestamp_ns());
        }
        pair.deadline
            .get_or_insert_with(|| now.checked_add(STARTUP_WAIT).unwrap_or(now));
        pair.bytes += size;
        pair.frames.push(frame);
        if let Some(next) = pair.decision() {
            self.release(next, ready);
        }
    }

    fn emit(&mut self, mut frame: MediaFrame, ready: &mut Vec<MediaFrame>) {
        if let State::Aligned(shift) = &mut self.0
            && !shift.apply(&mut frame)
        {
            return;
        }
        ready.push(frame);
    }

    pub(super) fn finish(&mut self, ready: &mut Vec<MediaFrame>) {
        if matches!(self.0, State::Pending(_)) {
            self.release(State::Direct, ready);
        }
    }

    fn release(&mut self, next: State, ready: &mut Vec<MediaFrame>) {
        if let State::Pending(pair) = std::mem::replace(&mut self.0, next) {
            for frame in pair.frames {
                self.emit(frame, ready);
            }
        }
    }
}
