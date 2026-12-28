//! The VVC decode clock can release several pictures at once after collecting
//! enough presentation timestamps. The matching audio has no such latency.
//! Join the two ordered streams here, before assigning delivery sequence IDs.
use std::{
    collections::VecDeque,
    time::{Duration, Instant},
};

use media_core::{MediaFrame, delivery::QueueLimits};
use rtp_formats::{payload_types::RtpVideoCodec, rtcp::compound_packet::RtcpCompoundPacket};
use sdp_formats::session::SDPMediaType;

use super::{RtpIngestFrame, RtpIngestOutput, RtpIngestTrackEngine};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Lane {
    Video,
    Audio,
}

impl Lane {
    fn other(self) -> Self {
        match self {
            Self::Audio => Self::Video,
            Self::Video => Self::Audio,
        }
    }
    fn of(track: &RtpIngestTrackEngine) -> Self {
        if track.source_config.media_type == SDPMediaType::Audio {
            Self::Audio
        } else {
            Self::Video
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Layout {
    Empty,
    One(Lane),
    Paired,
    Bypass,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Activity {
    Active,
    Draining,
    Departed,
    Quiet,
}

struct Pending<M> {
    lane: Lane,
    received_at: Instant,
    frame: MediaFrame,
    source: M,
    bytes: usize,
}

/// Session-local interleaving for one negotiated VVC track and its audio.
/// A single FIFO suffices: at most one track can be ahead of the other.
/// `M` holds any resolved packet provenance needed when a frame is released.
pub struct RtpAvInterleave<M> {
    layout: Layout,
    activity: [Activity; 2],
    through: [Option<u64>; 2],
    pending: VecDeque<Pending<M>>,
    bytes: usize,
    limits: QueueLimits,
}

impl<M> Default for RtpAvInterleave<M> {
    fn default() -> Self {
        Self {
            layout: Layout::Empty,
            activity: [Activity::Active; 2],
            // No sample can precede DTS zero. Lead ties with video so a
            // downstream keyframe gate cannot consume the first audio AU.
            through: [None, Some(0)],
            pending: VecDeque::new(),
            bytes: 0,
            // Allow a 15-picture reordering window at 24 fps and an RTP
            // gap watchdog. A stopped peer cannot stall the session forever.
            limits: QueueLimits::new(128, 32 * 1024 * 1024, Duration::from_secs(1))
                .expect("valid interleave limits"),
        }
    }
}

impl<M: Default> RtpAvInterleave<M> {
    /// Register only committed SETUPs, before accepting any media. Leave
    /// unpaired, ambiguous and non-VVC sessions on the direct delivery path.
    pub fn add_track(&mut self, track: &RtpIngestTrackEngine) {
        let lane = Lane::of(track);
        self.layout = match self.layout {
            _ if lane == Lane::Video
                && !RtpVideoCodec::H266
                    .matches_encoding_name(&track.source_config.rtpmap.encoding_name) =>
            {
                Layout::Bypass
            }
            Layout::Empty => Layout::One(lane),
            Layout::One(first) if first != lane => Layout::Paired,
            _ => Layout::Bypass,
        };
    }

    /// Only a matching BYE removes a wait. Preserve the codec's final
    /// batches, including any required watchdog continuations, before doing so.
    pub fn on_rtcp_bye(
        &mut self,
        track: &mut RtpIngestTrackEngine,
        now: Instant,
        compound: &RtcpCompoundPacket,
    ) -> Option<RtpIngestOutput> {
        if self.layout != Layout::Paired || !track.matches_bye(compound) {
            return track.on_rtcp_bye(now, compound);
        }
        self.activity[Lane::of(track) as usize] = Activity::Draining;
        // An audio track may have no codec-specific BYE processing.
        Some(track.on_rtcp_bye(now, compound).unwrap_or_default())
    }

    /// Resolve provenance while the owning packet window is still live.
    /// Report any out-of-line bytes retained by the resolved value.
    pub fn push(
        &mut self,
        now: Instant,
        track: &RtpIngestTrackEngine,
        out: RtpIngestOutput,
        mut resolve: impl FnMut(&RtpIngestFrame) -> (M, usize),
        mut emit: impl FnMut(Instant, MediaFrame, M),
    ) {
        let lane = Lane::of(track);
        let activity = &mut self.activity[lane as usize];
        if out.accepted_ssrc.is_some()
            && matches!(*activity, Activity::Draining | Activity::Departed)
        {
            // A replacement's first RTP packet may only start priming.
            // Resume waiting before the first decoded picture is available.
            *activity = Activity::Active;
        }
        for item in out.frames {
            let (source, heap) = resolve(&item);
            self.offer(now, lane, item.frame, source, heap, &mut emit);
        }
        for ev in out.dtmf_events {
            let frame = RtpIngestTrackEngine::dtmf_event_to_frame(ev.event, ev.timestamp_nano);
            self.offer(now, lane, frame, M::default(), 0, &mut emit);
        }
        if self.activity[lane as usize] == Activity::Draining
            && !out.more
            && track.poll_timeout().is_none()
        {
            // An audio packet may still be waiting behind an RTP gap. The
            // watchdog owns that original deadline even after a BYE.
            self.idle(lane, Activity::Departed, &mut emit);
        }
    }

    fn offer(
        &mut self,
        now: Instant,
        lane: Lane,
        frame: MediaFrame,
        source: M,
        heap: usize,
        emit: &mut impl FnMut(Instant, MediaFrame, M),
    ) {
        if self.layout != Layout::Paired {
            return emit(now, frame, source);
        }
        // Configurations and DTMF are FIFO barriers within their own
        // track. Neither announces progress of the decode clock.
        let sample = !frame.is_sequence_header() && !frame.is_metadata();
        let dts = frame.get_decode_timestamp_ns();
        let peer = lane.other();
        if sample {
            let progress = &mut self.through[lane as usize];
            *progress = Some(progress.unwrap_or(0).max(dts));
            if self.activity[lane as usize] == Activity::Quiet {
                self.activity[lane as usize] = Activity::Active;
            }
            self.release_peer(peer, |t| t < dts || (t == dts && peer == Lane::Video), emit);
        }
        if self.pending.front().map_or(
            !sample
                || self.through[peer as usize].is_some_and(|through| dts <= through)
                || matches!(
                    self.activity[peer as usize],
                    Activity::Quiet | Activity::Departed
                ),
            |head| head.lane == peer,
        ) {
            emit(now, frame, source);
            if sample && lane == Lane::Video {
                self.release_peer(peer, |t| t == dts, emit);
            }
            return;
        }
        let bytes = frame
            .retained_bytes()
            .saturating_add(size_of::<Pending<M>>() - size_of::<MediaFrame>())
            .saturating_add(heap);
        if self.pending.len() >= self.limits.max_frames()
            || bytes > self.limits.max_bytes() - self.bytes
        {
            // Give up waiting without dropping media or manufacturing a
            // new timestamp. A resumed track can rejoin on its next sample.
            self.idle(peer, Activity::Quiet, emit);
            return emit(now, frame, source);
        }
        self.bytes += bytes;
        self.pending.push_back(Pending {
            lane,
            received_at: now,
            frame,
            source,
            bytes,
        });
    }

    fn release_peer(
        &mut self,
        peer: Lane,
        due: impl Fn(u64) -> bool,
        emit: &mut impl FnMut(Instant, MediaFrame, M),
    ) {
        while let Some(head) = self.pending.front()
            && head.lane == peer
            && (head.frame.is_sequence_header()
                || head.frame.is_metadata()
                || due(head.frame.get_decode_timestamp_ns()))
        {
            self.release(emit);
        }
    }

    fn release(&mut self, emit: &mut impl FnMut(Instant, MediaFrame, M)) {
        let item = self.pending.pop_front().expect("pending interleaved frame");
        self.bytes -= item.bytes;
        emit(item.received_at, item.frame, item.source);
    }

    fn idle(
        &mut self,
        lane: Lane,
        reason: Activity,
        emit: &mut impl FnMut(Instant, MediaFrame, M),
    ) {
        self.activity[lane as usize] = reason;
        // The departed stream itself may be ahead. Its remaining frames
        // still wait for the live stream, its BYE, the age limit or EOF.
        if self.pending.front().is_some_and(|head| head.lane != lane) {
            self.finish(emit);
        }
    }

    pub fn poll_timeout(&self) -> Option<Instant> {
        self.pending
            .front()?
            .received_at
            .checked_add(self.limits.max_age())
    }

    pub fn expire(&mut self, now: Instant, mut emit: impl FnMut(Instant, MediaFrame, M)) {
        if let Some(head) = self.pending.front()
            && now.saturating_duration_since(head.received_at) >= self.limits.max_age()
        {
            let lagging = head.lane.other();
            self.idle(lagging, Activity::Quiet, &mut emit);
        }
    }

    /// Call after draining all tracks at clean EOF, never at a batch boundary.
    pub fn finish(&mut self, mut emit: impl FnMut(Instant, MediaFrame, M)) {
        while !self.pending.is_empty() {
            self.release(&mut emit);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use codec_common::{
        FrameType,
        audio::{AudioCodecCommon, AudioFrameInfo, ChannelLayout, SampleFormat, SampleRate},
    };

    fn audio(dts: u64) -> MediaFrame {
        MediaFrame::Audio {
            frame_info: AudioFrameInfo::new(
                AudioCodecCommon::OPUS,
                FrameType::CodedFrames,
                SampleRate::Hz48000,
                SampleFormat::S16,
                ChannelLayout::Stereo,
                dts,
            ),
            payload: Bytes::from_static(&[0xf8, 0xff, 0xfe]),
        }
    }

    #[test]
    fn exact_byte_and_frame_limits_charge_provenance_and_release_once() {
        let now = Instant::now();
        let extra = 64;
        let cost =
            audio(1).retained_bytes() + size_of::<Pending<u64>>() - size_of::<MediaFrame>() + extra;
        for (frames, bytes) in [(2, usize::MAX), (8, cost * 2)] {
            let mut q = RtpAvInterleave {
                layout: Layout::Paired,
                limits: QueueLimits::new(frames, bytes, Duration::from_secs(1)).unwrap(),
                ..Default::default()
            };
            let mut delivered = Vec::new();
            let mut emit =
                |_, frame: MediaFrame, tag| delivered.push((frame.get_decode_timestamp_ns(), tag));
            for i in 1..=2 {
                q.offer(now, Lane::Audio, audio(i), i + 10, extra, &mut emit);
            }
            assert_eq!(q.bytes, 2 * cost);
            assert_eq!(q.pending.len(), 2);
            for i in 3..=4 {
                q.offer(now, Lane::Audio, audio(i), i + 10, extra, &mut emit);
            }
            assert!(q.poll_timeout().is_none());
            assert_eq!(q.bytes, 0);
            q.finish(emit);
            assert_eq!(delivered, [(1, 11), (2, 12), (3, 13), (4, 14)]);
        }
    }
}
