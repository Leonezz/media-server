//! The VVC decode clock can release several pictures at once after collecting
//! enough presentation timestamps. The matching audio has no such latency.
//! Join the two ordered streams here, before assigning delivery sequence IDs.
use std::time::Instant;

use media_core::{
    MediaFrame,
    delivery::interleave::{AvInterleave, Lane},
};
use rtp_formats::{payload_types::RtpVideoCodec, rtcp::compound_packet::RtcpCompoundPacket};
use sdp_formats::session::SDPMediaType;

use super::{RtpIngestFrame, RtpIngestOutput, RtpIngestTrackEngine};

fn lane_of(track: &RtpIngestTrackEngine) -> Lane {
    if track.source_config.media_type == SDPMediaType::Audio {
        Lane::Audio
    } else {
        Lane::Video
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
}

/// Session-local interleaving for one negotiated VVC track and its audio.
pub struct RtpAvInterleave<M> {
    layout: Layout,
    activity: [Activity; 2],
    queue: AvInterleave<M>,
}

impl<M> Default for RtpAvInterleave<M> {
    fn default() -> Self {
        Self {
            layout: Layout::Empty,
            activity: [Activity::Active; 2],
            queue: AvInterleave::default(),
        }
    }
}

impl<M: Default> RtpAvInterleave<M> {
    /// Register only committed SETUPs, before accepting any media. Leave
    /// unpaired, ambiguous and non-VVC sessions on the direct delivery path.
    pub fn add_track(&mut self, track: &RtpIngestTrackEngine) {
        let lane = lane_of(track);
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
        let lane = lane_of(track);
        self.activity[lane as usize] = Activity::Draining;
        self.queue.resume(lane);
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
        let lane = lane_of(track);
        let activity = &mut self.activity[lane as usize];
        if out.accepted_ssrc.is_some()
            && matches!(*activity, Activity::Draining | Activity::Departed)
        {
            // A replacement's first RTP packet may only start priming.
            // Resume waiting before the first decoded picture is available.
            *activity = Activity::Active;
            self.queue.resume(lane);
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
            self.activity[lane as usize] = Activity::Departed;
            self.queue.pause(lane, &mut emit);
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
        if let Some(blocked) = self.queue.offer(now, lane, frame, source, heap, emit) {
            blocked.pause_peer(emit);
        }
    }

    pub fn poll_timeout(&self) -> Option<Instant> {
        self.queue.poll_timeout(None)
    }

    pub fn expire(&mut self, now: Instant, emit: impl FnMut(Instant, MediaFrame, M)) {
        self.queue.expire(now, None, emit);
    }

    /// Drain after all tracks have finished.
    pub fn finish(&mut self, emit: impl FnMut(Instant, MediaFrame, M)) {
        self.queue.finish(emit);
    }
}
