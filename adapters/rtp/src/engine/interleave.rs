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

use super::{RtpIngestOutput, RtpIngestTrackEngine};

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

impl<M> RtpAvInterleave<M> {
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

    pub fn is_paired(&self) -> bool {
        self.layout == Layout::Paired
    }

    /// Observe admission before clock synchronization can release either
    /// track. A replacement may still be priming its decode-order window.
    pub fn begin_batch(&mut self, track: &RtpIngestTrackEngine, out: &RtpIngestOutput) {
        let lane = lane_of(track);
        let activity = &mut self.activity[lane as usize];
        if out.accepted_ssrc().is_some() && *activity != Activity::Active {
            *activity = Activity::Active;
            self.queue.resume(lane);
        }
    }

    /// Only after the last watchdog batch may the peer stop waiting for
    /// this lane. An audio gap retains the original deadline across BYE.
    pub fn end_batch(
        &mut self,
        track: &RtpIngestTrackEngine,
        more: bool,
        mut emit: impl FnMut(Instant, MediaFrame, M),
    ) {
        let lane = lane_of(track);
        if self.activity[lane as usize] == Activity::Draining
            && !more
            && track.poll_timeout().is_none()
        {
            self.activity[lane as usize] = Activity::Departed;
            self.queue.pause(lane, &mut emit);
        }
    }

    /// Compare translated DTS values. An RTCP alignment decision can release
    /// both lanes in one operation, independently of the last ingress track.
    pub fn push(
        &mut self,
        now: Instant,
        frame: MediaFrame,
        source: M,
        heap: usize,
        mut emit: impl FnMut(Instant, MediaFrame, M),
    ) {
        if !self.is_paired() {
            return emit(now, frame, source);
        }
        let lane = if frame.is_video() {
            Lane::Video
        } else {
            Lane::Audio
        };
        if let Some(blocked) = self.queue.offer(now, lane, frame, source, heap, &mut emit) {
            blocked.pause_peer(&mut emit);
        }
        // RTCP startup may have held a source's final samples past BYE.
        // Their release must not resume the departed lane.
        if self.activity[lane as usize] == Activity::Departed {
            self.queue.pause(lane, &mut emit);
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
