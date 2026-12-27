//! Receive-side RTP evidence shared by RTSP and WHEP. The transport window
//! owns admission. The payload reader owns access-unit membership.
use std::time::Instant;

use rtp_adapter::{
    engine::{RtpAdmission, RtpIngestFrame, RtpIngestOutput, RtpIngestTrackEngine},
    errors::RtpAdapterResult,
};
use rtp_formats::packet::{
    RtpTrivialPacket,
    sequencer::{PacketOrigins, ReorderDecision},
};

use crate::tap::{TapEvent, TapQosEvent, TapRtpAdmission, TapRtpSource, TapUnitId, WireTap};

#[derive(Debug)]
struct Window {
    ssrc: u32,
    generation: TapUnitId,
    highest: u16,
}

/// Per-receiver high-water mark. Packet and frame identities travel with
/// their owners, so there is no lookup cache keyed by wrapping RTP fields.
#[derive(Debug)]
pub struct RtpReceiveTap {
    track_key: u64,
    window: Option<Window>,
}

impl RtpReceiveTap {
    pub fn new(track_key: u64) -> Self {
        Self {
            track_key,
            window: None,
        }
    }

    pub fn source(&self, unit: TapUnitId, media_ssrc: Option<u32>) -> TapRtpSource {
        TapRtpSource {
            unit,
            track_key: self.track_key,
            media_ssrc,
            generation: self
                .window
                .as_ref()
                .filter(|window| Some(window.ssrc) == media_ssrc)
                .map(|window| window.generation),
        }
    }

    /// Tag the actual input before moving it into the reorder window. Only
    /// accepted inputs can reach a payload reader, including during a poll.
    #[inline]
    pub fn push_rtp<T: WireTap>(
        &mut self,
        now: Instant,
        unit: Option<TapUnitId>,
        packet: RtpTrivialPacket,
        ingest: &mut RtpIngestTrackEngine,
        tap: &mut T,
    ) -> RtpAdapterResult<RtpIngestOutput> {
        self.push_rtp_with(now, unit, packet, ingest, tap, |_, _| {})
    }

    /// Ingest determines the window identity. Publish an earlier action
    /// (e.g. RTX decapsulation) with that identity immediately before its
    /// admission event. Even a failed ingest can report an observed input.
    #[inline]
    pub fn push_rtp_with<T: WireTap>(
        &mut self,
        now: Instant,
        unit: Option<TapUnitId>,
        mut packet: RtpTrivialPacket,
        ingest: &mut RtpIngestTrackEngine,
        tap: &mut T,
        before_admission_event: impl FnOnce(&mut T, TapRtpSource),
    ) -> RtpAdapterResult<RtpIngestOutput> {
        if !T::ENABLED {
            return ingest.push_rtp(now, packet);
        }
        let ssrc = packet.header.ssrc;
        let seq = packet.header.sequence_number;
        packet.header.origins = unit
            .map(|id| PacketOrigins::single(id.0))
            .unwrap_or_default();
        let result = ingest.push_rtp(now, packet);
        let admission = result.as_ref().ok().and_then(|out| out.admission);
        let mut gap = None;
        if let Some(RtpAdmission::Reorder { decision, .. }) = admission
            && decision.accepted()
        {
            match &mut self.window {
                Some(window)
                    if window.ssrc == ssrc && decision != ReorderDecision::Resynchronized =>
                {
                    let delta = seq.wrapping_sub(window.highest) as i16;
                    if delta > 0 {
                        gap = (delta > 1).then(|| window.highest.wrapping_add(1));
                        window.highest = seq;
                    }
                }
                _ => {
                    self.window = unit.map(|generation| Window {
                        ssrc,
                        generation,
                        highest: seq,
                    });
                }
            }
        }
        let Some(unit) = unit else {
            // FEC can advance an existing window but cannot supply a single
            // observed input for an event, a new generation or a frame.
            return result;
        };
        let decision = match admission {
            Some(RtpAdmission::Reorder { decision, .. }) => match decision {
                ReorderDecision::Accepted => TapRtpAdmission::Accepted,
                ReorderDecision::Resynchronized => TapRtpAdmission::Resynchronized,
                ReorderDecision::AlreadyBuffered => TapRtpAdmission::AlreadyBuffered,
                ReorderDecision::BehindWindow => TapRtpAdmission::BehindWindow,
            },
            Some(RtpAdmission::RetiredSource) => TapRtpAdmission::RetiredSource,
            Some(RtpAdmission::UnexpectedPayloadType) => TapRtpAdmission::UnexpectedPayloadType,
            None => TapRtpAdmission::IngestFailed,
        };
        let source = self.source(unit, Some(ssrc));
        before_admission_event(tap, source);
        tap.on_event(
            now,
            TapEvent::Qos(TapQosEvent::RtpAdmission {
                source,
                seq,
                decision,
            }),
        );
        if let Some(expected_seq) = gap {
            tap.on_event(
                now,
                TapEvent::Qos(TapQosEvent::SequenceGap {
                    source,
                    expected_seq,
                    actual_seq: seq,
                }),
            );
        }
        result
    }
}

/// No lookup by timestamp or sequence number. Unknown contributors are
/// distinct from confirmed loss and never mark a decoded frame as corrupt.
#[inline]
pub fn frame_lineage<T: WireTap>(now: Instant, frame_seq: u64, item: &RtpIngestFrame, tap: &mut T) {
    if T::ENABLED {
        tap.on_event(
            now,
            TapEvent::Qos(TapQosEvent::FrameLineage {
                source: None,
                frame_seq,
                units: item
                    .origins
                    .units()
                    .iter()
                    .copied()
                    .map(TapUnitId)
                    .collect(),
                missing_fragments: 0,
                is_keyframe: item.frame.is_video_key_frame(),
            }),
        );
    }
}
